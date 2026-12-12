//! The single RTC/media implementation, independent of runtime services.
mod preparation;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::task::{Context, Poll};

use agent_core::{
    ChannelId, DataChannelBinding, DataChannelEffect, DataChannelReliability, DataChannelSpec,
    Generation, HostEvent, MediaSlot, OfferResources, RtcEvent,
};
use pulsebeam_webrtc_sys as rtc;

use crate::native_media::{
    self, MediaConfig, NativeStatistics, ReceiveMode, SourceIdentity, VideoSourceConfig,
};
use crate::native_receiver::NativeReceiver;
use crate::native_source::{NativeProducer, NativeSource, SourceKind};

const EVENTS_PER_TURN: usize = 64;
const PENDING_SENDS: usize = 256;
// Pinned SDK bound, including completed outcomes not yet consumed.
const NATIVE_CHANNEL_SENDS: usize = 64;
const DD: &str =
    "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension";
const BOOTSTRAP_VIDEO_RECEIVERS: [&[u8]; 3] = [b"H264", b"H264", b"AV1"];
const VLA: &str = "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00";

#[derive(Clone, Copy, Debug)]
enum Stage {
    SettingLocal(rtc::OperationId),
    Gathering,
    Offered,
    SettingRemote(rtc::OperationId),
    MediaCreatingOffer(rtc::OperationId),
    MediaSettingLocal(rtc::OperationId),
    MediaSettingRemote(rtc::OperationId),
    Ready,
    Rejected,
}

pub(crate) enum Observation {
    Track {
        slot: MediaSlot,
        track: crate::NativeReceiverInfo,
    },
    TrackRemoved {
        slot: MediaSlot,
    },
    Statistics(NativeStatistics),
    ChannelMessagesDropped {
        channel: ChannelId,
        messages: u64,
        bytes: u64,
    },
}

#[derive(Default)]
pub(crate) struct Progress {
    pub events: Vec<HostEvent>,
    pub observations: Vec<Observation>,
    pub more: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NativeChannel {
    native: rtc::SessionChannelId,
    association: Option<rtc::SessionSctpTransportId>,
}

pub(crate) struct NativePeer<R: rtc::SessionRuntime> {
    pub generation: Generation,
    session: rtc::Session<R>,
    peer: rtc::SessionPeerId,
    stage: Stage,
    gathered: bool,
    bootstrap_capabilities: Option<agent_core::BootstrapCapabilities>,
    sdp: Option<agent_core::client_sdp::Executor>,
    media_config: MediaConfig,
    media_work: Option<preparation::MediaWork>,
    connection: rtc::ConnectionState,
    channels: BTreeMap<ChannelId, NativeChannel>,
    closed_channels: BTreeSet<ChannelId>,
    signaling_channel: ChannelId,
    channel_bindings: Vec<DataChannelBinding>,
    pending_sends: BTreeMap<(ChannelId, u64), agent_core::OperationId>,
    queued_sends: VecDeque<DataChannelEffect>,
    stats: Option<rtc::OperationId>,
    transceivers: BTreeMap<MediaSlot, rtc::SessionTransceiverId>,
    bindings: BTreeMap<MediaSlot, agent_core::SlotBinding>,
    bootstrap_reservations: Vec<MediaSlot>,
    pub sources: BTreeMap<MediaSlot, NativeSource>,
    producers: BTreeMap<u64, NativeProducer>,
    pub receivers: BTreeMap<MediaSlot, NativeReceiver>,
}

fn error(message: impl Into<String>) -> rtc::PeerError {
    rtc::PeerError {
        kind: rtc::PeerErrorKind::Operation,
        message: message.into(),
    }
}

fn retired_producer() -> rtc::PeerError {
    rtc::PeerError {
        kind: rtc::PeerErrorKind::Closed,
        message: "producer identity has been retired".into(),
    }
}

fn create_data_channel<R: rtc::SessionRuntime>(
    session: &mut rtc::Session<R>,
    peer: rtc::SessionPeerId,
    spec: &DataChannelSpec,
) -> Result<rtc::SessionChannelId, rtc::PeerError> {
    let mut settings = rtc::DataChannelConfiguration {
        ordered: spec.ordered,
        negotiated: spec.negotiated_id.is_some(),
        id: spec.negotiated_id.map(i32::from),
        ..rtc::DataChannelConfiguration::default()
    };
    match spec.reliability {
        DataChannelReliability::Reliable => {}
        DataChannelReliability::MaxRetransmits(count) => {
            settings.max_retransmits = Some(i32::from(count));
        }
        DataChannelReliability::MaxPacketLifetime(ms) => {
            settings.max_retransmit_time_ms = Some(i32::from(ms));
        }
    }
    let expected_limits = (settings.max_retransmits, settings.max_retransmit_time_ms);
    let native = session
        .create_channel(peer, &spec.label, settings)
        .map_err(|error_bytes| error(error_bytes.to_string()))?;
    if let Some(id) = spec.negotiated_id {
        let actual = match session.channel_configuration(native) {
            Ok(actual) => actual,
            Err(error) => {
                session.release_channel(native);
                return Err(error);
            }
        };
        if actual.id != Some(i32::from(id))
            || !actual.negotiated
            || actual.ordered != spec.ordered
            || actual.reliable != matches!(spec.reliability, DataChannelReliability::Reliable)
            || (actual.max_retransmits, actual.max_retransmit_time_ms) != expected_limits
        {
            session.release_channel(native);
            return Err(error(
                "native negotiated data channel configuration mismatch",
            ));
        }
    }
    Ok(native)
}

fn codecs_and_extensions<R: rtc::SessionRuntime>(
    session: &mut rtc::Session<R>,
    transceiver: rtc::SessionTransceiverId,
    receiving: bool,
    dependency_descriptor: bool,
) -> Result<(), rtc::PeerError> {
    let kind = session.transceiver_media_type(transceiver)?;
    if receiving {
        let codecs = native_media::directional_codec_preferences(session, kind, true, None)?;
        session
            .set_rtp_codec_preferences(transceiver, &codecs)
            .map_err(|e| error(e.to_string()))?;
    }
    if kind == rtc::MediaType::Video {
        let mut extensions = session.header_extensions_to_negotiate(transceiver)?;
        for uri in [DD, VLA] {
            let extension = extensions
                .iter_mut()
                .find(|extension| extension.uri() == uri)
                .ok_or_else(|| error(format!("native H264 capability lacks {uri}")))?;
            extension.direction = if uri == DD && !dependency_descriptor {
                rtc::RtpHeaderExtensionDirection::Stopped
            } else {
                rtc::RtpHeaderExtensionDirection::SendReceive
            };
        }
        session.set_header_extensions_to_negotiate(transceiver, &extensions)?;
    }
    Ok(())
}

impl<R: rtc::SessionRuntime> NativePeer<R> {
    pub fn new(
        runtime: R,
        config: &MediaConfig,
        generation: Generation,
        slots: &[MediaSlot],
        specs: &[DataChannelSpec],
        bootstrap_av1_receiver: bool,
    ) -> Result<Self, rtc::PeerError> {
        let mut profiles = HashMap::new();
        for profile in &config.video_publications {
            if profiles
                .insert(profile.slot.clone(), profile.source.clone())
                .is_some()
            {
                return Err(error(
                    "video profiles must name distinct publication bindings",
                ));
            }
        }
        let mut session = native_media::session(runtime, config.audio_input, config.video_input)?;
        #[cfg(not(feature = "transport-conformance"))]
        let mut peer_config: rtc::RtcConfiguration = rtc::PeerConfiguration::default().into();
        #[cfg(feature = "transport-conformance")]
        let mut peer_config = {
            session.set_factory_options(rtc::FactoryOptions {
                ignored_network_adapters: rtc::NetworkAdapterMask::NONE,
                ..Default::default()
            })?;
            crate::qualification_network::configuration()
        };
        // Prefer the full GCM tag used by Fabric WAN while preserving stock fallback.
        peer_config.options.crypto_options = rtc::CryptoOptions::prefer_gcm();
        let peer = session.create_peer_with_configuration(peer_config)?;
        // Fund a normal three-rung video start without imposing a bitrate
        // floor. Subsequent native congestion feedback remains authoritative.
        session.set_peer_bitrate(peer, None, Some(1_500_000), None)?;
        let mut channels = BTreeMap::new();
        let mut channel_bindings = Vec::new();
        let mut signaling_channel = None;
        for spec in specs {
            let native = create_data_channel(&mut session, peer, spec)?;
            let channel = ChannelId::new(native.get())
                .ok_or_else(|| error("zero native channel identity"))?;
            channels.insert(
                channel,
                NativeChannel {
                    native,
                    association: None,
                },
            );
            if signaling_channel.is_none() {
                signaling_channel = Some(channel);
            } else {
                channel_bindings.push(DataChannelBinding {
                    label: spec.label.clone(),
                    channel,
                });
            }
        }
        let signaling_channel =
            signaling_channel.ok_or_else(|| error("core did not request a signaling channel"))?;
        let mut transceivers = BTreeMap::new();
        let mut sources = BTreeMap::new();
        let configured_video = config
            .video_publications
            .iter()
            .filter(|_| slots.is_empty())
            .map(|profile| MediaSlot::LocalVideo(profile.slot.clone()));
        for slot in slots.iter().cloned().chain(configured_video) {
            let (kind, receiving) = match &slot {
                MediaSlot::LocalAudio(_) => (rtc::MediaType::Audio, false),
                MediaSlot::LocalVideo(_) => (rtc::MediaType::Video, false),
                MediaSlot::RemoteAudio(_) => (rtc::MediaType::Audio, true),
                MediaSlot::RemoteVideo(_) => (rtc::MediaType::Video, true),
            };
            let transceiver = if receiving {
                let mut init = rtc::RtpTransceiverInit::default();
                init.set_direction(rtc::RtpTransceiverDirectionValue::ReceiveOnly);
                session
                    .add_transceiver(peer, kind, &init)
                    .map_err(|e| error(e.to_string()))?
            } else {
                let (MediaSlot::LocalAudio(name) | MediaSlot::LocalVideo(name)) = &slot else {
                    return Err(error("source has a remote slot"));
                };
                let source_kind = if kind == rtc::MediaType::Audio {
                    SourceKind::Audio(config.audio_input)
                } else {
                    SourceKind::Video(config.video_input)
                };
                let source = NativeSource::create(
                    &mut session,
                    peer,
                    name,
                    source_kind,
                    &profiles
                        .get(name)
                        .cloned()
                        .unwrap_or_else(VideoSourceConfig::default),
                )?;
                let transceiver = source.transceiver;
                sources.insert(slot.clone(), source);
                transceiver
            };
            let dependency_descriptor = match &slot {
                MediaSlot::LocalVideo(name) => profiles
                    .get(name)
                    .is_none_or(|source| source.dependency_descriptor),
                _ => true,
            };
            codecs_and_extensions(&mut session, transceiver, receiving, dependency_descriptor)?;
            transceivers.insert(slot, transceiver);
        }
        let mut bootstrap_reservations = Vec::new();
        if slots.is_empty() {
            for (slot, name) in (u32::MAX - 2..=u32::MAX).zip(BOOTSTRAP_VIDEO_RECEIVERS) {
                if name == b"AV1" && !bootstrap_av1_receiver {
                    continue;
                }
                let codecs = native_media::directional_codec_preferences(
                    &mut session,
                    rtc::MediaType::Video,
                    true,
                    Some(name),
                )?;
                if codecs.is_empty() {
                    continue;
                }
                let mut init = rtc::RtpTransceiverInit::default();
                init.set_direction(rtc::RtpTransceiverDirectionValue::ReceiveOnly);
                let transceiver = session
                    .add_transceiver(peer, rtc::MediaType::Video, &init)
                    .map_err(|failure| error(failure.to_string()))?;
                codecs_and_extensions(&mut session, transceiver, false, true)?;
                session
                    .set_rtp_codec_preferences(transceiver, &codecs)
                    .map_err(|failure| error(failure.to_string()))?;
                let slot = MediaSlot::RemoteVideo(slot);
                transceivers.insert(slot.clone(), transceiver);
                bootstrap_reservations.push(slot);
            }
            if config.video_publications.is_empty() {
                for (name, codec) in [
                    ("bootstrap-h264", b"H264".as_slice()),
                    ("bootstrap-av1", b"AV1".as_slice()),
                ] {
                    let codecs = native_media::directional_codec_preferences(
                        &mut session,
                        rtc::MediaType::Video,
                        false,
                        Some(codec),
                    )?;
                    if codecs.is_empty() {
                        continue;
                    }
                    let source = NativeSource::create_with_codec(
                        &mut session,
                        peer,
                        name,
                        SourceKind::Video(config.video_input),
                        &VideoSourceConfig::default(),
                        Some(codec),
                    )?;
                    codecs_and_extensions(&mut session, source.transceiver, false, true)?;
                    let slot = MediaSlot::LocalVideo(name.into());
                    transceivers.insert(slot.clone(), source.transceiver);
                    sources.insert(slot.clone(), source);
                    bootstrap_reservations.push(slot);
                }
            }
            // Cold audio needs an applied Opus envelope, not a reserved sender or receiver.
            let mut audio = rtc::RtpTransceiverInit::default();
            audio.set_direction(rtc::RtpTransceiverDirectionValue::Inactive);
            session
                .add_transceiver(peer, rtc::MediaType::Audio, &audio)
                .map_err(|failure| error(failure.to_string()))?;
        }
        let operation = session.set_local_description_auto(peer)?;
        let value = Self {
            generation,
            session,
            peer,
            stage: Stage::SettingLocal(operation),
            gathered: false,
            bootstrap_capabilities: None,
            sdp: None,
            media_config: config.clone(),
            media_work: None,
            connection: rtc::ConnectionState::New,
            channels,
            closed_channels: BTreeSet::new(),
            signaling_channel,
            channel_bindings,
            pending_sends: BTreeMap::new(),
            queued_sends: VecDeque::new(),
            stats: None,
            transceivers,
            bindings: BTreeMap::new(),
            bootstrap_reservations,
            sources,
            producers: BTreeMap::new(),
            receivers: BTreeMap::new(),
        };
        #[cfg(debug_assertions)]
        value.assert_slot_ownership();
        Ok(value)
    }

    #[cfg(debug_assertions)]
    fn assert_slot_ownership(&self) {
        for slot in self.transceivers.keys() {
            debug_assert_eq!(
                self.sources.contains_key(slot),
                slot.direction() == agent_core::MediaDirection::SendOnly,
                "local slots own sources; remote slots do not"
            );
        }
        for (slot, source) in &self.sources {
            debug_assert_eq!(self.transceivers.get(slot), Some(&source.transceiver));
            debug_assert!(matches!(
                (slot, source.producer.kind),
                (MediaSlot::LocalAudio(_), SourceKind::Audio(_))
                    | (MediaSlot::LocalVideo(_), SourceKind::Video(_))
            ));
        }
        if !self.bindings.is_empty() {
            debug_assert_eq!(self.bindings.len(), self.transceivers.len());
        }
        for (slot, binding) in &self.bindings {
            debug_assert!(self.transceivers.contains_key(slot));
            debug_assert_eq!(slot, &binding.slot);
            debug_assert_eq!(slot.kind(), binding.kind);
            debug_assert_eq!(slot.direction(), binding.direction);
        }
        for (slot, receiver) in &self.receivers {
            debug_assert_eq!(slot.direction(), agent_core::MediaDirection::ReceiveOnly);
            let Some(binding) = self.bindings.get(slot) else {
                debug_assert!(false, "a receiver must retain its negotiated binding");
                continue;
            };
            debug_assert_eq!(
                receiver.track.generation,
                self.generation.get(),
                "receiver generation must match its owner"
            );
            debug_assert_eq!(receiver.track.receiver, receiver.id.get());
            debug_assert_eq!(receiver.track.mid, binding.mid);
            debug_assert_eq!(receiver.track.media_index, binding.media_index);
            debug_assert_eq!(
                receiver.kind,
                match slot.kind() {
                    agent_core::MediaKind::Audio => rtc::MediaType::Audio,
                    agent_core::MediaKind::Video => rtc::MediaType::Video,
                }
            );
        }
    }

    fn prepared_data_channel(
        &mut self,
        channel: rtc::SessionChannelId,
    ) -> Result<agent_core::PreparedDataChannel, String> {
        let configuration = self
            .session
            .channel_configuration(channel)
            .map_err(|_| "native channel facts unavailable".to_string())?;
        let stream_id = configuration
            .id
            .and_then(|id| u16::try_from(id).ok())
            .ok_or_else(|| "native channel stream ID unavailable".to_string())?;
        let reliability = match (
            configuration.max_retransmits,
            configuration.max_retransmit_time_ms,
        ) {
            (None, None) => DataChannelReliability::Reliable,
            (Some(count), None) => DataChannelReliability::MaxRetransmits(
                u16::try_from(count).map_err(|_| "invalid native retransmit limit".to_string())?,
            ),
            (None, Some(time)) => DataChannelReliability::MaxPacketLifetime(
                u16::try_from(time)
                    .map_err(|_| "invalid native retransmit lifetime".to_string())?,
            ),
            _ => return Err("conflicting native retransmit limits".to_string()),
        };
        if configuration.reliable != matches!(reliability, DataChannelReliability::Reliable) {
            return Err("inconsistent native channel reliability".to_string());
        }
        let transport = self
            .session
            .peer_sctp_transport(self.peer)
            .map_err(|_| "native SCTP transport unavailable".to_string())?;
        let information = transport
            .map(|transport| self.session.sctp_information(transport))
            .transpose()
            .map_err(|_| "native SCTP facts unavailable".to_string())?;
        let association_max_channels = information
            .and_then(|information| information.max_channels)
            .map(u32::try_from)
            .transpose()
            .map_err(|_| "invalid native SCTP capacity".to_string())?;
        Ok(agent_core::PreparedDataChannel {
            stream_id,
            negotiated: configuration.negotiated,
            ordered: configuration.ordered,
            reliability,
            association_max_channels,
        })
    }

    pub fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if matches!(self.stage, Stage::Ready)
            && self
                .sdp
                .as_ref()
                .is_some_and(agent_core::client_sdp::Executor::ready)
        {
            return Poll::Ready(());
        }
        if self
            .queued_sends
            .iter()
            .any(|effect| self.can_dispatch(effect))
        {
            Poll::Ready(())
        } else {
            self.session.poll_ready(cx)
        }
    }

    pub fn answer(
        &mut self,
        answer: String,
        capabilities: agent_core::BootstrapCapabilities,
    ) -> Result<(), rtc::PeerError> {
        if !matches!(self.stage, Stage::Offered) {
            return Err(error("answer is not pending for this native generation"));
        }
        let operation = self.session.set_remote_description(
            self.peer,
            rtc::SessionDescription {
                kind: rtc::SessionDescriptionType::Answer,
                sdp: answer,
            },
        )?;
        self.bootstrap_capabilities = Some(capabilities);
        self.stage = Stage::SettingRemote(operation);
        Ok(())
    }

    fn initialize_sdp(
        &mut self,
    ) -> Result<
        Result<agent_core::client_sdp::Bindings, agent_core::client_sdp::Error>,
        rtc::PeerError,
    > {
        if self.sdp.is_some() {
            return Err(error("bootstrap context is already installed"));
        }
        let capabilities = self
            .bootstrap_capabilities
            .take()
            .ok_or_else(|| error("bootstrap capabilities are absent"))?;
        let descriptions = self.session.descriptions(self.peer)?;
        let offer = descriptions
            .local()
            .ok_or_else(|| error("applied local bootstrap is absent"))?;
        let answer = descriptions
            .remote()
            .ok_or_else(|| error("applied remote bootstrap is absent"))?;
        let mut context = capabilities
            .applied_context(&offer.sdp, &answer.sdp, self.generation)
            .map_err(|_| error("unsupported applied bootstrap SDP"))?;
        let slots = self
            .bindings
            .values()
            .map(|binding| (binding.slot.clone(), binding.mid.clone()))
            .collect::<Vec<_>>();
        let preparation =
            agent_core::adopt_bootstrap_media(&mut context, &slots).and_then(|bindings| {
                let mids = self
                    .bootstrap_reservations
                    .iter()
                    .filter_map(|slot| {
                        let mid = &self.bindings.get(slot)?.mid;
                        bindings
                            .receptions
                            .iter()
                            .chain(&bindings.publications)
                            .any(|binding| &binding.mid == mid)
                            .then(|| mid.clone())
                    })
                    .collect::<Vec<_>>();
                context.reserve_bootstrap_media(&mids)?;
                Ok(bindings)
            });
        self.sdp = Some(agent_core::client_sdp::Executor::new(context));
        Ok(preparation)
    }

    pub(crate) fn create_data_channel(
        &mut self,
        channel: ChannelId,
        specification: &DataChannelSpec,
    ) -> Result<(), rtc::PeerError> {
        if specification
            .negotiated_id
            .is_none_or(|id| id == 0 || id == u16::MAX)
        {
            return Err(error(
                "payload channel requires a negotiated non-control stream",
            ));
        }
        if self.channels.contains_key(&channel) {
            return Err(error("data channel identity is already owned"));
        }
        let association = self.session.peer_sctp_transport(self.peer)?;
        let native = create_data_channel(&mut self.session, self.peer, specification)?;
        self.channels.insert(
            channel,
            NativeChannel {
                native,
                association,
            },
        );
        Ok(())
    }

    pub(crate) fn close_data_channel(&mut self, channel: ChannelId) -> Result<(), rtc::PeerError> {
        if channel == self.signaling_channel {
            return Ok(());
        }
        if let Some(native) = self.channels.get(&channel) {
            self.session.close_channel(native.native)?;
        }
        Ok(())
    }

    pub fn send(&mut self, effect: DataChannelEffect) -> Option<HostEvent> {
        let DataChannelEffect::Send {
            operation,
            generation,
            channel,
            ..
        } = &effect;
        let failure = if *generation != self.generation {
            Some("native generation has been retired")
        } else if !self.channels.contains_key(channel) {
            Some("unknown native data channel")
        } else if self
            .pending_sends
            .len()
            .saturating_add(self.queued_sends.len())
            >= PENDING_SENDS
        {
            Some("native send operation queue is full")
        } else {
            None
        };
        if let Some(message) = failure {
            return Some(HostEvent::DataChannel(
                agent_core::DataChannelEvent::SendFailed {
                    operation: *operation,
                    generation: *generation,
                    channel: *channel,
                    message: message.into(),
                },
            ));
        }
        // Core replay effects can arrive in a burst larger than the SDK's
        // per-channel bound. Stage only host operations within the existing
        // total budget. Native SCTP, reliability and payloads are unchanged.
        self.queued_sends.push_back(effect);
        None
    }

    fn can_dispatch(&self, effect: &DataChannelEffect) -> bool {
        let DataChannelEffect::Send { channel, .. } = effect;
        self.pending_sends
            .keys()
            .filter(|(id, _)| id == channel)
            .count()
            < NATIVE_CHANNEL_SENDS
    }

    fn dispatch_sends(&mut self) -> Vec<HostEvent> {
        let mut failures = Vec::new();
        // The first eligible operation preserves order within each channel
        // without letting one full channel block unrelated channels.
        while let Some(index) = self
            .queued_sends
            .iter()
            .position(|effect| self.can_dispatch(effect))
        {
            let Some(effect) = self.queued_sends.remove(index) else {
                break;
            };
            if let Some(failure) = self.send_now(effect) {
                failures.push(failure);
            }
        }
        failures
    }

    fn send_now(&mut self, effect: DataChannelEffect) -> Option<HostEvent> {
        let DataChannelEffect::Send {
            operation,
            generation,
            channel,
            binary,
            payload,
        } = effect;
        let failed = |message| {
            HostEvent::DataChannel(agent_core::DataChannelEvent::SendFailed {
                operation,
                generation,
                channel,
                message,
            })
        };
        if generation != self.generation {
            return Some(failed("native generation has been retired".into()));
        }
        if self.pending_sends.len() >= PENDING_SENDS {
            return Some(failed("native send completion queue is full".into()));
        }
        let Some(NativeChannel { native, .. }) = self.channels.get(&channel).copied() else {
            return Some(failed("unknown native data channel".into()));
        };
        let message = rtc::DataChannelMessage {
            kind: if binary {
                rtc::DataChannelMessageKind::Binary
            } else {
                rtc::DataChannelMessageKind::Text
            },
            bytes: payload,
        };
        match self.session.send_async(native, message) {
            Ok(id) => {
                self.pending_sends.insert((channel, id.get()), operation);
                None
            }
            Err(e) => {
                let message = e.to_string();
                #[cfg(feature = "sim")]
                let message = format!(
                    "{message}; channel={channel:?} pending_on_channel={} pending_total={} buffered={:?} counters={:?}",
                    self.pending_sends
                        .keys()
                        .filter(|(id, _)| *id == channel)
                        .count(),
                    self.pending_sends.len(),
                    self.session.channel_buffered_amount(native),
                    self.session.channel_counters(native),
                );
                Some(failed(message))
            }
        }
    }

    pub fn request_stats(&mut self) -> Result<(), rtc::PeerError> {
        if matches!(self.stage, Stage::Ready) && self.stats.is_none() {
            self.stats = Some(self.session.request_stats(self.peer)?);
        }
        Ok(())
    }

    pub fn progress(&mut self) -> Result<Progress, rtc::PeerError> {
        let mut progress = Progress::default();
        for index in 0..EVENTS_PER_TURN {
            let Some(event) = self.session.try_peer_event(self.peer)? else {
                break;
            };
            progress.more |= index.saturating_add(1) == EVENTS_PER_TURN;
            match event {
                rtc::SessionEvent::OperationComplete(done) => {
                    if self.stats == Some(done.operation_id) {
                        self.stats = None;
                        done.result?;
                        continue;
                    }
                    let media_operation = match self.stage {
                        Stage::MediaCreatingOffer(operation)
                        | Stage::MediaSettingLocal(operation)
                        | Stage::MediaSettingRemote(operation) => Some(operation),
                        _ => None,
                    };
                    if media_operation == Some(done.operation_id) {
                        self.media_completed(done.result, &mut progress.events)?;
                        continue;
                    }
                    done.result?;
                    match self.stage {
                        Stage::SettingLocal(operation) if operation == done.operation_id => {
                            self.stage = Stage::Gathering;
                        }
                        Stage::SettingRemote(operation) if operation == done.operation_id => {
                            let preparation = match self.initialize_sdp() {
                                Ok(preparation) => preparation,
                                Err(error) => {
                                    self.stage = Stage::Rejected;
                                    progress.events.push(HostEvent::Rtc(
                                        RtcEvent::BootstrapRejected {
                                            generation: self.generation,
                                            message: error.to_string(),
                                        },
                                    ));
                                    continue;
                                }
                            };
                            progress.events.push(HostEvent::Rtc(
                                RtcEvent::BootstrapMediaPrepared {
                                    generation: self.generation,
                                    preparation,
                                },
                            ));
                            self.stage = Stage::Ready;
                            progress
                                .events
                                .push(HostEvent::Rtc(RtcEvent::AnswerApplied {
                                    generation: self.generation,
                                }));
                            self.connection_event(&mut progress.events);
                        }
                        _ => return Err(error("unattributed native signaling completion")),
                    }
                }
                rtc::SessionEvent::IceGatheringStateChanged(rtc::IceGatheringState::Complete) => {
                    self.gathered = true;
                }
                rtc::SessionEvent::ConnectionStateChanged(state) => {
                    self.connection = state;
                    if matches!(
                        self.stage,
                        Stage::Ready
                            | Stage::MediaCreatingOffer(_)
                            | Stage::MediaSettingLocal(_)
                            | Stage::MediaSettingRemote(_)
                    ) {
                        self.connection_event(&mut progress.events);
                    }
                }
                rtc::SessionEvent::Track {
                    transceiver,
                    receiver,
                } => self.refresh_receiver(transceiver, receiver, &mut progress.observations)?,
                rtc::SessionEvent::TrackRemoved { receiver } => {
                    if let Some(slot) = self
                        .receivers
                        .iter()
                        .find(|(_, value)| value.id == receiver)
                        .map(|(slot, _)| slot.clone())
                    {
                        if let Some(mut receiver) = self.receivers.remove(&slot) {
                            receiver.detach(&mut self.session)?;
                        }
                        progress
                            .observations
                            .push(Observation::TrackRemoved { slot });
                    }
                }
                rtc::SessionEvent::Stats(stats) => {
                    if self.stats != Some(stats.operation_id) {
                        return Err(error("unattributed native stats completion"));
                    }
                    self.stats = None;
                    progress
                        .observations
                        .push(Observation::Statistics(NativeStatistics {
                            generation: self.generation.get(),
                            timestamp_us: stats.timestamp_us,
                            report_json: stats
                                .report
                                .to_native_json()
                                .map_err(|e| error(e.to_string()))?,
                        }));
                }
                _ => {}
            }
        }
        if matches!(self.stage, Stage::Gathering) && self.gathered {
            let offer = self
                .session
                .descriptions(self.peer)?
                .local()
                .ok_or_else(|| error("native local description is absent"))?
                .sdp
                .clone();
            let mut mids = Vec::new();
            for (slot, &transceiver) in &self.transceivers {
                let mid = self.session.transceiver_mid(transceiver)?.ok_or_else(|| {
                    error("native transceiver MID is absent after local description")
                })?;
                mids.push((slot.clone(), mid));
            }
            let bindings = agent_core::negotiated_slot_bindings(&offer, mids).map_err(error)?;
            self.bindings = bindings
                .iter()
                .map(|binding| (binding.slot.clone(), binding.clone()))
                .collect();
            // Native receiver/track identity is available before media arrives.
            // A later Track callback refreshes the same receiver's observation.
            let remote: Vec<_> = self
                .transceivers
                .iter()
                .filter(|(slot, _)| {
                    matches!(slot, MediaSlot::RemoteAudio(_) | MediaSlot::RemoteVideo(_))
                })
                .map(|(slot, &id)| (slot.clone(), id))
                .collect();
            for (_, transceiver) in remote {
                let receiver = self.session.receiver(transceiver)?;
                self.refresh_receiver(transceiver, receiver, &mut progress.observations)?;
            }
            #[cfg(debug_assertions)]
            self.assert_slot_ownership();
            progress.events.push(HostEvent::Rtc(RtcEvent::OfferCreated {
                generation: self.generation,
                offer,
                resources: OfferResources {
                    reserved_mids: self
                        .bootstrap_reservations
                        .iter()
                        .filter_map(|slot| {
                            self.bindings.get(slot).map(|binding| binding.mid.clone())
                        })
                        .collect(),
                    slots: bindings,
                    signaling_channel: self.signaling_channel,
                    data_channels: self.channel_bindings.clone(),
                },
            }));
            self.stage = Stage::Offered;
        }
        if matches!(self.stage, Stage::Ready) {
            self.start_media(&mut progress.events)?;
            progress.more |= matches!(self.stage, Stage::Ready)
                && self
                    .sdp
                    .as_ref()
                    .is_some_and(agent_core::client_sdp::Executor::ready);
        }
        let channels: Vec<_> = self
            .channels
            .iter()
            .map(|(&id, native)| (id, native.native))
            .collect();
        let mut drained_closed = Vec::new();
        for (channel, native) in channels {
            let mut drained = false;
            for index in 0..EVENTS_PER_TURN {
                let Some(event) = self.session.try_channel_event(native)? else {
                    drained = true;
                    break;
                };
                progress.more |= index.saturating_add(1) == EVENTS_PER_TURN;
                let event = match event {
                    rtc::DataChannelEvent::StateChanged(rtc::DataChannelState::Open) => {
                        progress.events.push(HostEvent::DataChannel(
                            agent_core::DataChannelEvent::Prepared {
                                generation: self.generation,
                                channel,
                                preparation: self.prepared_data_channel(native),
                            },
                        ));
                        Some(agent_core::DataChannelEvent::Opened {
                            generation: self.generation,
                            channel,
                        })
                    }
                    rtc::DataChannelEvent::StateChanged(rtc::DataChannelState::Closed) => {
                        if channel == self.signaling_channel {
                            Some(agent_core::DataChannelEvent::Closed {
                                generation: self.generation,
                                channel,
                                reset_complete: false,
                            })
                        } else {
                            self.closed_channels.insert(channel);
                            None
                        }
                    }
                    rtc::DataChannelEvent::Message(message) => {
                        Some(agent_core::DataChannelEvent::Message {
                            generation: self.generation,
                            channel,
                            binary: message.kind == rtc::DataChannelMessageKind::Binary,
                            payload: message.bytes,
                        })
                    }
                    rtc::DataChannelEvent::SendComplete(completion) => {
                        let operation = self
                            .pending_sends
                            .remove(&(channel, completion.send_id.get()))
                            .ok_or_else(|| error("unattributed native channel send completion"))?;
                        Some(match completion.result {
                            Ok(()) => agent_core::DataChannelEvent::Sent {
                                generation: self.generation,
                                channel,
                                operation,
                            },
                            Err(e) => agent_core::DataChannelEvent::SendFailed {
                                generation: self.generation,
                                channel,
                                operation,
                                message: e.to_string(),
                            },
                        })
                    }
                    rtc::DataChannelEvent::MessagesDropped { messages, bytes } => {
                        progress
                            .observations
                            .push(Observation::ChannelMessagesDropped {
                                channel,
                                messages,
                                bytes,
                            });
                        None
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    progress.events.push(HostEvent::DataChannel(event));
                }
            }
            if drained && self.closed_channels.contains(&channel) {
                drained_closed.push(channel);
            }
        }
        // Consume terminal native outcomes before admitting the next burst.
        progress.events.extend(self.dispatch_sends());
        self.reclaim_closed_channels(&drained_closed, &mut progress.events);
        Ok(progress)
    }

    fn reclaim_closed_channels(&mut self, drained: &[ChannelId], events: &mut Vec<HostEvent>) {
        for channel in drained {
            if self
                .pending_sends
                .range((*channel, 0)..=(*channel, u64::MAX))
                .next()
                .is_some()
                || self.queued_sends.iter().any(|effect| {
                    let DataChannelEffect::Send {
                        channel: queued, ..
                    } = effect;
                    queued == channel
                })
            {
                continue;
            }
            self.closed_channels.remove(channel);
            if let Some(binding) = self.channels.remove(channel) {
                // An OK abrupt close can belong to a retired association. Only
                // the retained original association can justify graceful reset.
                let reset_complete = matches!(self.session.channel_error(binding.native), Ok(None))
                    && binding.association.is_some_and(|association| {
                        self.session.peer_sctp_transport(self.peer).ok().flatten()
                            == Some(association)
                            && self
                                .session
                                .sctp_information(association)
                                .is_ok_and(|information| {
                                    information.state == rtc::SctpTransportState::Connected
                                })
                    });
                self.session.release_channel(binding.native);
                events.push(HostEvent::DataChannel(
                    agent_core::DataChannelEvent::Closed {
                        generation: self.generation,
                        channel: *channel,
                        reset_complete,
                    },
                ));
            }
        }
    }

    fn connection_event(&self, events: &mut Vec<HostEvent>) {
        let event = match self.connection {
            rtc::ConnectionState::Connected => Some(RtcEvent::Connected {
                generation: self.generation,
            }),
            rtc::ConnectionState::Disconnected => Some(RtcEvent::Disconnected {
                generation: self.generation,
            }),
            rtc::ConnectionState::Failed => Some(RtcEvent::Failed {
                generation: self.generation,
                message: "native ICE/DTLS connection failed".into(),
            }),
            _ => None,
        };
        if let Some(event) = event {
            events.push(HostEvent::Rtc(event));
        }
    }

    fn refresh_receiver(
        &mut self,
        transceiver: rtc::SessionTransceiverId,
        receiver: rtc::SessionReceiverId,
        observations: &mut Vec<Observation>,
    ) -> Result<(), rtc::PeerError> {
        let Some(slot) = self
            .transceivers
            .iter()
            .find(|(_, id)| **id == transceiver)
            .map(|(slot, _)| slot.clone())
        else {
            return Err(error("native track references an unknown transceiver"));
        };
        if !matches!(slot, MediaSlot::RemoteAudio(_) | MediaSlot::RemoteVideo(_)) {
            return Ok(());
        }
        let Some(binding) = self.bindings.get(&slot) else {
            return Ok(());
        };
        let mut value = NativeReceiver::new(
            &mut self.session,
            receiver,
            self.generation.get(),
            binding.mid.clone(),
            binding.media_index,
        )?;
        if self
            .receivers
            .get(&slot)
            .is_some_and(|old| old.id != receiver)
        {
            if let Some(mut old) = self.receivers.remove(&slot) {
                old.detach(&mut self.session)?;
            }
            observations.push(Observation::TrackRemoved { slot: slot.clone() });
        }
        value.mode = self.receivers.get(&slot).and_then(|value| value.mode);
        observations.push(Observation::Track {
            slot: slot.clone(),
            track: value.track.clone(),
        });
        self.receivers.insert(slot, value);
        #[cfg(debug_assertions)]
        self.assert_slot_ownership();
        Ok(())
    }

    pub fn create_producer(
        &mut self,
        kind: SourceKind,
        config: &VideoSourceConfig,
    ) -> Result<SourceIdentity, rtc::PeerError> {
        let supported = match kind {
            SourceKind::Audio(input) => input == self.media_config.audio_input,
            SourceKind::Video(input) => input == self.media_config.video_input,
        };
        if !supported {
            return Err(rtc::PeerError {
                kind: rtc::PeerErrorKind::UnsupportedOperation,
                message: "producer input differs from this native session's media factory".into(),
            });
        }
        let producer = NativeProducer::create(&mut self.session, kind, config)?;
        let identity = SourceIdentity {
            generation: self.generation.get(),
            source: producer.id.get(),
        };
        self.producers.insert(identity.source, producer);
        Ok(identity)
    }

    fn producer(&self, identity: &SourceIdentity) -> Result<&NativeProducer, rtc::PeerError> {
        self.producers
            .get(&identity.source)
            .filter(|producer| {
                identity.generation == self.generation.get() && !producer.is_closed()
            })
            .ok_or_else(retired_producer)
    }

    pub fn producer_is_live(&self, identity: &SourceIdentity) -> bool {
        self.producer(identity).is_ok()
    }

    pub fn bind_producer(
        &mut self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
    ) -> Result<(), rtc::PeerError> {
        self.producer(identity)?;
        let producer = self
            .producers
            .get(&identity.source)
            .ok_or_else(retired_producer)?;
        let (MediaSlot::LocalAudio(name) | MediaSlot::LocalVideo(name)) = slot else {
            return Err(error("not a local source"));
        };
        self.sources
            .get_mut(slot)
            .ok_or_else(|| error("unknown native publication slot"))?
            .borrow(&mut self.session, producer, name)
    }

    pub fn submit_producer(
        &mut self,
        identity: &SourceIdentity,
        frame: crate::InputFrame,
    ) -> Result<(), rtc::PeerError> {
        self.producer(identity)?;
        self.producers
            .get(&identity.source)
            .ok_or_else(retired_producer)?
            .push(&mut self.session, frame)
    }

    pub fn producer_capture_time_us(
        &self,
        identity: &SourceIdentity,
    ) -> Result<i64, rtc::PeerError> {
        self.producer(identity)?;
        self.session
            .clock_timestamp()?
            .microseconds()
            .map_err(|value| error(format!("invalid native capture clock: {value}")))
    }

    pub fn close_producer(&mut self, identity: &SourceIdentity) -> Result<(), rtc::PeerError> {
        if identity.generation != self.generation.get() {
            return Err(retired_producer());
        }
        let producer = self
            .producers
            .remove(&identity.source)
            .ok_or_else(retired_producer)?;
        let mut result = Ok(());
        for source in self
            .sources
            .values_mut()
            .filter(|source| source.active && source.producer.id.get() == identity.source)
        {
            let detached = source.close(&mut self.session);
            source.active = false;
            result = result.and(detached);
        }
        let closed = producer.close(&mut self.session);
        result.and(closed)
    }

    pub fn source_identity(&self, slot: &MediaSlot) -> Option<SourceIdentity> {
        self.sources
            .get(slot)
            .filter(|source| source.active && !source.producer.is_closed())
            .map(|source| SourceIdentity {
                generation: self.generation.get(),
                source: source.producer.id.get(),
            })
    }

    pub fn replace_source(&mut self, slot: &MediaSlot) -> Result<SourceIdentity, rtc::PeerError> {
        let source = self
            .sources
            .get_mut(slot)
            .ok_or_else(|| error("unknown native publication slot"))?;
        let (MediaSlot::LocalAudio(name) | MediaSlot::LocalVideo(name)) = slot else {
            return Err(error("not a local source"));
        };
        source.replace(&mut self.session, name)?;
        Ok(SourceIdentity {
            generation: self.generation.get(),
            source: source.producer.id.get(),
        })
    }

    fn source(
        &self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
    ) -> Result<&NativeSource, rtc::PeerError> {
        self.sources
            .get(slot)
            .filter(|source| {
                source.active
                    && !source.producer.is_closed()
                    && identity.generation == self.generation.get()
                    && identity.source == source.producer.id.get()
            })
            .ok_or_else(|| rtc::PeerError {
                kind: rtc::PeerErrorKind::Closed,
                message: "source identity has been retired".into(),
            })
    }

    #[cfg(test)]
    pub fn submit(
        &mut self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
        frame: crate::InputFrame,
    ) -> Result<(), rtc::PeerError> {
        self.source(slot, identity)?;
        self.sources
            .get(slot)
            .ok_or_else(|| error("unknown source"))?
            .push(&mut self.session, frame)
    }
    pub fn close_source(
        &mut self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
    ) -> Result<(), rtc::PeerError> {
        self.source(slot, identity)?;
        self.sources
            .get_mut(slot)
            .ok_or_else(|| error("unknown source"))?
            .close(&mut self.session)
    }
    pub fn enable(
        &mut self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
        enabled: bool,
    ) -> Result<bool, rtc::PeerError> {
        self.source(slot, identity)?;
        self.sources
            .get(slot)
            .ok_or_else(|| error("unknown source"))?
            .set_enabled(&mut self.session, enabled)
    }
    pub(crate) fn has_clock_evidence(&self) -> bool {
        self.session.has_monotonic_capture_clock()
    }

    pub(crate) fn clock_evidence_nanos(&self) -> Option<i64> {
        if !self.has_clock_evidence() {
            return None;
        }
        self.session
            .clock_timestamp()
            .ok()?
            .microseconds()
            .ok()?
            .checked_mul(1_000)
    }

    #[cfg(test)]
    pub fn capture_time_us(
        &self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
    ) -> Result<i64, rtc::PeerError> {
        self.source(slot, identity)?;
        self.session
            .clock_timestamp()?
            .microseconds()
            .map_err(|value| error(format!("invalid native capture clock: {value}")))
    }
    pub fn set_limits(
        &mut self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
        limits: &[crate::EncodingLimits],
    ) -> Result<Vec<crate::EncodingState>, rtc::PeerError> {
        self.source(slot, identity)?;
        self.sources
            .get(slot)
            .ok_or_else(|| error("unknown source"))?
            .set_limits(&mut self.session, limits)
    }
    pub fn feedback(
        &mut self,
        slot: &MediaSlot,
        identity: &SourceIdentity,
    ) -> Result<crate::ProducerFeedback, rtc::PeerError> {
        self.source(slot, identity)?;
        self.sources
            .get(slot)
            .ok_or_else(|| error("unknown source"))?
            .feedback(&mut self.session)
    }
    pub fn attach(
        &mut self,
        slot: &MediaSlot,
        mode: ReceiveMode,
        observer: Option<&crate::DecodedVideoObserver>,
        encoded: Option<&crate::EncodedVideoObserver>,
    ) -> Result<crate::NativeReceiverInfo, rtc::PeerError> {
        let receiver = self
            .receivers
            .get_mut(slot)
            .ok_or_else(|| error("native remote track is not available"))?;
        receiver.attach(&mut self.session, mode, observer, encoded)?;
        Ok(receiver.track.clone())
    }
    pub fn detach(&mut self, slot: &MediaSlot) -> Result<(), rtc::PeerError> {
        self.receivers
            .get_mut(slot)
            .ok_or_else(|| error("unknown receiver"))?
            .detach(&mut self.session)
    }
    pub fn frame(
        &mut self,
        slot: &MediaSlot,
        playout_due: bool,
    ) -> Result<Option<crate::RemoteFrame>, rtc::PeerError> {
        self.receivers
            .get_mut(slot)
            .ok_or_else(|| error("unknown receiver"))?
            .next(&mut self.session, playout_due)
    }
    pub fn dropped_frames(&mut self, slot: &MediaSlot) -> Result<u64, rtc::PeerError> {
        let receiver = self
            .receivers
            .get(slot)
            .ok_or_else(|| error("unknown receiver"))?;
        if receiver.mode == Some(ReceiveMode::EncodedAndDecoded) {
            self.session.dropped_encoded_video_frames(receiver.id)
        } else {
            self.session.dropped_frames(receiver.id)
        }
    }
    pub fn dropped_decoded_frames(&mut self, slot: &MediaSlot) -> Result<u64, rtc::PeerError> {
        let receiver = self
            .receivers
            .get(slot)
            .ok_or_else(|| error("unknown receiver"))?;
        self.session.dropped_raw_video_frames(receiver.id)
    }
    pub fn request_keyframe(&mut self, slot: &MediaSlot) -> Result<(), rtc::PeerError> {
        let receiver = self
            .receivers
            .get(slot)
            .ok_or_else(|| error("unknown receiver"))?;
        self.session.request_keyframe(receiver.id)
    }
    pub fn shutdown(&mut self) -> Result<Vec<HostEvent>, rtc::PeerError> {
        self.session.shutdown()?;
        let mut retired: Vec<_> = std::mem::take(&mut self.pending_sends)
            .into_iter()
            .map(|((channel, _), operation)| {
                HostEvent::DataChannel(agent_core::DataChannelEvent::SendFailed {
                    generation: self.generation,
                    channel,
                    operation,
                    message: "native generation retired before send completion was observed".into(),
                })
            })
            .collect();
        retired.extend(self.queued_sends.drain(..).map(|effect| {
            let DataChannelEffect::Send {
                operation,
                generation,
                channel,
                ..
            } = effect;
            HostEvent::DataChannel(agent_core::DataChannelEvent::SendFailed {
                generation,
                channel,
                operation,
                message: "native generation retired before send admission".into(),
            })
        }));
        Ok(retired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn offer<R: rtc::SessionRuntime>(runtime: R, config: MediaConfig, mut drive: impl FnMut()) {
        let slots = [
            MediaSlot::LocalVideo("v0".into()),
            MediaSlot::LocalAudio("a0".into()),
            MediaSlot::RemoteVideo(0),
            MediaSlot::RemoteAudio(0),
        ];
        let mut core = agent_core::Agent::new(agent_core::AgentConfig {
            endpoint: "http://pulsebeam.test".into(),
            token: "token".into(),
            retry: agent_core::RetryPolicy::default(),
            log_level: agent_core::LogLevel::default(),
        })
        .unwrap();
        core.command(agent_core::AgentCommand::Join("peer-room".into()))
            .unwrap();
        let (generation, specs) = loop {
            match core.next_effect().expect("core requested an offer") {
                agent_core::Effect::Rtc(agent_core::RtcEffect::CreateOffer {
                    generation,
                    data_channels,
                }) => break (generation, data_channels),
                _ => continue,
            }
        };
        let mut peer = NativePeer::new(runtime, &config, generation, &slots, &specs, true).unwrap();
        let resources = loop {
            let progress = peer.progress().unwrap();
            let mut found = None;
            for event in progress.events {
                if let HostEvent::Rtc(RtcEvent::OfferCreated {
                    generation: observed,
                    offer,
                    resources,
                }) = event
                {
                    assert_eq!(observed, generation);
                    assert!(offer.contains(DD));
                    let local_video = offer
                        .split("m=video ")
                        .nth(1)
                        .unwrap()
                        .split("\r\nm=")
                        .next()
                        .unwrap();
                    let expected_dd = config
                        .video_publications
                        .iter()
                        .find(|value| value.slot == "v0")
                        .is_none_or(|value| value.source.dependency_descriptor);
                    assert_eq!(
                        local_video.contains(DD),
                        expected_dd,
                        "native per-publication DD negotiation"
                    );
                    assert!(offer.contains("H264/90000"));
                    let remote_video = offer
                        .split("m=video ")
                        .nth(2)
                        .unwrap()
                        .split("\r\nm=")
                        .next()
                        .unwrap();
                    assert!(remote_video.contains("AV1/90000"));
                    assert_eq!(
                        local_video.contains("AV1/90000"),
                        config.video_input == crate::VideoInput::I420,
                    );
                    assert!(!offer.contains("VP8/90000"));
                    assert!(offer.contains("opus/48000"));
                    found = Some(resources);
                }
            }
            if let Some(resources) = found {
                break resources;
            }
            drive();
        };
        assert_eq!(resources.slots.len(), 4);
        let bootstrap_channels = peer.channels.clone();
        let control = peer.channels[&peer.signaling_channel].native;
        let state = peer.session.channel_state(control).unwrap();
        peer.close_data_channel(peer.signaling_channel).unwrap();
        assert_eq!(peer.session.channel_state(control).unwrap(), state);
        for (stream, reliability, ordered) in [
            (7, DataChannelReliability::MaxRetransmits(0), false),
            (9, DataChannelReliability::Reliable, true),
        ] {
            let channel = ChannelId::new(1_000_000 + u64::from(stream)).unwrap();
            let specification = DataChannelSpec {
                label: format!("payload-{stream}"),
                negotiated_id: Some(stream),
                ordered,
                reliability,
            };
            peer.create_data_channel(channel, &specification).unwrap();
            let native = peer.channels[&channel].native;
            let actual = peer.session.channel_configuration(native).unwrap();
            assert_eq!(actual.id, Some(i32::from(stream)));
            assert!(actual.negotiated);
            assert_eq!(actual.ordered, ordered);
            assert_eq!(
                actual.reliable,
                reliability == DataChannelReliability::Reliable
            );
            assert!(peer.create_data_channel(channel, &specification).is_err());
            assert_eq!(peer.channels[&channel].native, native);
            assert!(
                peer.create_data_channel(
                    ChannelId::new(channel.get() + 1).unwrap(),
                    &DataChannelSpec {
                        negotiated_id: None,
                        ..specification.clone()
                    },
                )
                .is_err()
            );
            for invalid in [0, u16::MAX] {
                assert!(
                    peer.create_data_channel(
                        ChannelId::new(channel.get() + 1).unwrap(),
                        &DataChannelSpec {
                            negotiated_id: Some(invalid),
                            ..specification.clone()
                        },
                    )
                    .is_err()
                );
            }
            peer.close_data_channel(channel).unwrap();
            assert_eq!(peer.channels[&channel].native, native);
            assert!(!peer.closed_channels.contains(&channel));
        }
        for (channel, native) in bootstrap_channels {
            assert_eq!(peer.channels[&channel], native);
        }
        assert_eq!(peer.sources.len(), 2);
        assert_eq!(peer.receivers.len(), 2);
        #[cfg(debug_assertions)]
        {
            let remote = MediaSlot::RemoteVideo(0);
            let generation = peer.receivers[&remote].track.generation;
            peer.receivers.get_mut(&remote).unwrap().track.generation = 0;
            let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                peer.assert_slot_ownership();
            }));
            peer.receivers.get_mut(&remote).unwrap().track.generation = generation;
            assert!(
                rejected.is_err(),
                "owner must reject a foreign receiver generation"
            );
        }
        let local = MediaSlot::LocalVideo("v0".into());
        let old = peer.source_identity(&local).unwrap();
        let before = peer
            .session
            .clock_timestamp()
            .unwrap()
            .microseconds()
            .unwrap();
        let capture = peer.capture_time_us(&local, &old).unwrap();
        let after = peer
            .session
            .clock_timestamp()
            .unwrap()
            .microseconds()
            .unwrap();
        assert!(before <= capture && capture <= after);
        assert!(
            capture > 0,
            "native capture clock must not be relative PTS zero"
        );
        let current = peer.replace_source(&local).unwrap();
        assert_ne!(old, current);
        assert!(peer.enable(&local, &old, true).is_err());
        assert!(peer.capture_time_us(&local, &old).is_err());
        assert!(peer.capture_time_us(&local, &current).is_ok());
        assert!(!peer.enable(&local, &current, false).unwrap());
        assert!(peer.enable(&local, &current, true).unwrap());
        let remote = MediaSlot::RemoteAudio(0);
        let track = peer
            .attach(&remote, ReceiveMode::Decoded, None, None)
            .unwrap();
        assert_eq!(track.generation, generation.get());
        assert!(!track.publication_id.is_empty());
        assert!(peer.frame(&remote, false).unwrap().is_none());
        assert!(
            peer.attach(&remote, ReceiveMode::Encoded, None, None)
                .is_err()
        );
        peer.detach(&remote).unwrap();
        // Native PCM attachment can precede negotiation. Encoded interception
        // additionally requires Opus in the receiver's actual GetParameters.
        let refused = peer
            .attach(&remote, ReceiveMode::Encoded, None, None)
            .unwrap_err();
        assert_eq!(refused.kind, rtc::PeerErrorKind::InvalidState);
        assert_eq!(peer.receivers.get(&remote).unwrap().mode, None);
        assert!(peer.dropped_frames(&remote).is_err());
        let refused = peer
            .attach(&remote, ReceiveMode::EncodedAndDecoded, None, None)
            .unwrap_err();
        assert_eq!(refused.kind, rtc::PeerErrorKind::UnsupportedParameter);
        assert_eq!(peer.receivers.get(&remote).unwrap().mode, None);
        peer.close_source(&local, &current).unwrap();
        assert!(peer.capture_time_us(&local, &current).is_err());
        assert!(peer.source_identity(&local).is_none());
        let kind = peer.sources[&local].producer.kind;
        let config = VideoSourceConfig {
            encodings: peer.sources[&local].producer.encodings.clone(),
            ..VideoSourceConfig::default()
        };
        let producer = peer.create_producer(kind, &config).unwrap();
        let frame = || crate::InputFrame::I420 {
            frame: crate::I420Frame {
                width: 16,
                height: 16,
                timestamp_us: capture,
                data: vec![16; 384],
                rotation_degrees: 0,
            },
        };
        let raw = kind == SourceKind::Video(crate::VideoInput::I420);
        let foreign = SourceIdentity {
            generation: generation.get() + 1,
            ..producer.clone()
        };
        for error in [
            peer.bind_producer(&local, &foreign).unwrap_err(),
            peer.submit_producer(&foreign, frame()).unwrap_err(),
            peer.close_producer(&foreign).unwrap_err(),
        ] {
            assert_eq!(error.kind, rtc::PeerErrorKind::Closed);
        }
        if raw {
            peer.submit_producer(&producer, frame()).unwrap();
        }
        let sender = peer.sources[&local].sender;
        let transceiver = peer.sources[&local].transceiver;
        peer.bind_producer(&local, &producer).unwrap();
        assert_eq!(peer.source_identity(&local), Some(producer.clone()));
        peer.close_source(&local, &producer).unwrap();
        assert!(peer.source_identity(&local).is_none());
        assert_eq!(peer.producer(&producer).unwrap().id.get(), producer.source);
        if raw {
            peer.submit_producer(&producer, frame()).unwrap();
        }
        peer.bind_producer(&local, &producer).unwrap();
        assert_eq!(peer.sources[&local].sender, sender);
        assert_eq!(peer.sources[&local].transceiver, transceiver);
        assert_eq!(peer.source_identity(&local), Some(producer.clone()));
        let borrowed = peer.sources[&local].producer.clone();
        peer.close_producer(&producer).unwrap();
        assert!(borrowed.is_closed());
        assert!(peer.source_identity(&local).is_none());
        for error in [
            peer.bind_producer(&local, &producer).unwrap_err(),
            peer.submit_producer(&producer, frame()).unwrap_err(),
            peer.submit(&local, &producer, frame()).unwrap_err(),
            borrowed.push(&mut peer.session, frame()).unwrap_err(),
        ] {
            assert_eq!(error.kind, rtc::PeerErrorKind::Closed);
        }
        let next = peer.replace_source(&local).unwrap();
        assert_ne!(next, current);
        assert_eq!(peer.session.transceivers(peer.peer).unwrap().len(), 4);
        let target = peer
            .transceivers
            .remove(&MediaSlot::RemoteVideo(0))
            .unwrap();
        let mid = peer.session.transceiver_mid(target).unwrap().unwrap();
        let untouched = peer.transceivers[&local];
        assert!(
            peer.stop_media(&[mid.clone(), "missing-mid".into()])
                .is_err()
        );
        assert!(!peer.session.transceiver_stopping(target).unwrap());
        assert!(!peer.session.transceiver_stopped(target).unwrap());
        peer.stop_media(&[mid]).unwrap();
        assert!(
            peer.session.transceiver_stopping(target).unwrap()
                || peer.session.transceiver_stopped(target).unwrap()
        );
        assert!(!peer.session.transceiver_stopping(untouched).unwrap());
        assert!(!peer.session.transceiver_stopped(untouched).unwrap());
        assert_eq!(peer.source_identity(&local).unwrap(), next);
        let producer = peer.create_producer(kind, &config).unwrap();
        peer.session
            .close_source(peer.sources[&local].producer.id)
            .unwrap();
        peer.bind_producer(&local, &producer).unwrap();
        assert_eq!(peer.source_identity(&local), Some(producer.clone()));
        assert!(peer.producer_is_live(&producer));
        peer.session.stop_standard(untouched).unwrap();
        peer.close_source(&local, &producer).unwrap();
        assert!(peer.producer(&producer).is_ok());
        peer.close_producer(&producer).unwrap();
        assert!(peer.producer(&producer).is_err());
        peer.session.close_peer(peer.peer).unwrap();
        while peer.session.channel_state(control).unwrap() != rtc::DataChannelState::Closed {
            drive();
        }
        let progress = peer.progress().unwrap();
        assert!(progress.events.iter().any(|event| matches!(event,
            HostEvent::DataChannel(agent_core::DataChannelEvent::Closed {
                generation: observed, channel, reset_complete: false,
            }) if *observed == generation && *channel == peer.signaling_channel)));
        assert_eq!(peer.channels[&peer.signaling_channel].native, control);
        assert!(!peer.closed_channels.contains(&peer.signaling_channel));
        peer.shutdown().unwrap();
    }

    // Native signaling and graph ownership only. Real media and SFU acceptance
    // must additionally prove encode/forward/decode, not just these offers.
    #[test]
    fn same_native_peer_owns_offers_sources_and_receivers_in_both_runtimes() {
        let _guard = native_media::NATIVE_TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for config in [
            MediaConfig::default(),
            MediaConfig {
                audio_input: crate::AudioInput::EncodedOpus { channels: 1 },
                video_input: crate::VideoInput::EncodedH264,
                video_publications: vec![crate::VideoPublicationConfig {
                    slot: "v0".into(),
                    source: VideoSourceConfig {
                        dependency_descriptor: false,
                        ..VideoSourceConfig::default()
                    },
                }],
            },
            MediaConfig {
                audio_input: crate::AudioInput::EncodedOpus { channels: 2 },
                video_input: crate::VideoInput::EncodedH264,
                video_publications: vec![crate::VideoPublicationConfig {
                    slot: "v0".into(),
                    source: VideoSourceConfig {
                        encodings: vec![crate::Encoding {
                            temporal_layers: 3,
                            ..crate::Encoding::default()
                        }],
                        ..VideoSourceConfig::default()
                    },
                }],
            },
        ] {
            let deadline = Instant::now() + Duration::from_secs(15);
            offer(rtc::ThreadedRuntime, config.clone(), || {
                assert!(Instant::now() < deadline, "native gathered offer stalled");
                std::thread::yield_now();
            });
            let world = rtc::ControlledWorld::acquire(17, Duration::from_secs(3)).unwrap();
            let network = world.create_network().unwrap();
            let endpoint = network
                .register_endpoint("192.0.2.1".parse().unwrap())
                .unwrap();
            let runtime = world.runtime().unwrap().with_endpoint(&endpoint).unwrap();
            let mut steps = 0;
            offer(runtime, config, || {
                steps += 1;
                assert!(steps < 4096, "managed gathered offer stalled");
                let progress = world.pump(128);
                assert!(!progress.blocked);
                if progress.dispatched == 0 {
                    let next = world
                        .next_deadline()
                        .expect("managed offer needs scheduled native work");
                    world.advance(next.saturating_sub(world.now())).unwrap();
                }
            });
        }
    }
}
