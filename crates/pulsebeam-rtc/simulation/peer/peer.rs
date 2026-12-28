//! The single RTC/media implementation, independent of runtime services.
mod preparation;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::task::{Context, Poll};

use agent_core::{
    ChannelId, DataChannelEffect, DataChannelReliability, DataChannelSpec, Generation, HostEvent,
    MediaSlot, OfferResources, RtcEvent,
};
use pulsebeam_webrtc_sys as rtc;

use crate::observation_types::{
    self, MediaConfig, ReceiveMode, SourceIdentity, VideoSourceConfig, WebRtcStatistics,
};
use crate::receiver::WebRtcReceiver;
use crate::source::{SourceKind, WebRtcProducer, WebRtcSource};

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
        track: crate::WebRtcReceiverInfo,
    },
    TrackRemoved {
        slot: MediaSlot,
    },
    Statistics(WebRtcStatistics),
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
struct WebRtcChannel {
    native: rtc::SessionChannelId,
    association: Option<rtc::SessionSctpAssociation>,
}

pub(crate) struct WebRtcPeer<R: rtc::SessionRuntime> {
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
    channels: BTreeMap<ChannelId, WebRtcChannel>,
    closed_channels: BTreeSet<ChannelId>,
    signaling_channel: ChannelId,
    pending_sends: BTreeMap<(ChannelId, u64), agent_core::OperationId>,
    queued_sends: VecDeque<DataChannelEffect>,
    stats: Option<rtc::OperationId>,
    transceivers: BTreeMap<MediaSlot, rtc::SessionTransceiverId>,
    bindings: BTreeMap<MediaSlot, agent_core::SlotBinding>,
    bootstrap_reservations: Vec<MediaSlot>,
    pub sources: BTreeMap<MediaSlot, WebRtcSource>,
    producers: BTreeMap<u64, WebRtcProducer>,
    pub receivers: BTreeMap<MediaSlot, WebRtcReceiver>,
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
                "WebRTC negotiated data channel configuration mismatch",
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
        let codecs = observation_types::directional_codec_preferences(session, kind, true, None)?;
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
                .ok_or_else(|| error(format!("WebRTC H264 capability lacks {uri}")))?;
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

impl<R: rtc::SessionRuntime> WebRtcPeer<R> {
    pub fn new(
        runtime: R,
        config: &MediaConfig,
        generation: Generation,
        slots: &[MediaSlot],
        specs: &[DataChannelSpec],
        bootstrap_av1_receiver: bool,
        options: observation_types::SessionOptions,
    ) -> Result<Self, rtc::PeerError> {
        let [control] = specs else {
            return Err(error("offer must have exactly one control channel"));
        };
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
        let mut session =
            observation_types::session(runtime, config.audio_input, config.video_input, options)?;
        let peer = session.create_peer(rtc::PeerConfiguration {
            enable_ipv6: options.loopback,
            always_negotiate_data_channels: !options.loopback,
            srtp: rtc::SrtpPreference::GcmFirst,
            ..Default::default()
        })?;
        // Fund a normal three-rung video start without imposing a bitrate
        // floor. Subsequent WebRTC congestion feedback remains authoritative.
        session.set_peer_bitrate(peer, None, Some(1_500_000), None)?;
        let native = create_data_channel(&mut session, peer, control)?;
        let signaling_channel =
            ChannelId::new(native.get()).ok_or_else(|| error("zero WebRTC channel identity"))?;
        let channels = BTreeMap::from([(
            signaling_channel,
            WebRtcChannel {
                native,
                association: None,
            },
        )]);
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
                let source = WebRtcSource::create(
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
                let codecs = observation_types::directional_codec_preferences(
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
                    let codecs = observation_types::directional_codec_preferences(
                        &mut session,
                        rtc::MediaType::Video,
                        false,
                        Some(codec),
                    )?;
                    if codecs.is_empty() {
                        continue;
                    }
                    let source = WebRtcSource::create_with_codec(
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
            .map_err(|_| "WebRTC channel facts unavailable".to_string())?;
        let stream_id = configuration
            .id
            .and_then(|id| u16::try_from(id).ok())
            .ok_or_else(|| "WebRTC channel stream ID unavailable".to_string())?;
        let reliability = match (
            configuration.max_retransmits,
            configuration.max_retransmit_time_ms,
        ) {
            (None, None) => DataChannelReliability::Reliable,
            (Some(count), None) => DataChannelReliability::MaxRetransmits(
                u16::try_from(count).map_err(|_| "invalid WebRTC retransmit limit".to_string())?,
            ),
            (None, Some(time)) => DataChannelReliability::MaxPacketLifetime(
                u16::try_from(time)
                    .map_err(|_| "invalid WebRTC retransmit lifetime".to_string())?,
            ),
            _ => return Err("conflicting WebRTC retransmit limits".to_string()),
        };
        if configuration.reliable != matches!(reliability, DataChannelReliability::Reliable) {
            return Err("inconsistent WebRTC channel reliability".to_string());
        }
        let information = self
            .session
            .sctp_status(self.peer)
            .map_err(|_| "WebRTC SCTP facts unavailable".to_string())?;
        let association_max_channels = information
            .and_then(|information| information.max_channels)
            .map(u32::try_from)
            .transpose()
            .map_err(|_| "invalid WebRTC SCTP capacity".to_string())?;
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
            return Err(error("answer is not pending for this WebRTC generation"));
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

    fn initialize_sdp(&mut self) -> Result<RtcEvent, rtc::PeerError> {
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
        let (executor, event) = capabilities
            .applied_answer(
                &offer.sdp,
                &answer.sdp,
                self.generation,
                self.bindings
                    .values()
                    .map(|binding| (&binding.slot, Some(binding.mid.clone()))),
                |slot| self.bootstrap_reservations.contains(slot),
                |mid| {
                    preparation::sender_modes(&mut self.session, &self.bindings, &self.sources, mid)
                },
            )
            .map_err(|_| error("unsupported applied bootstrap SDP"))?;
        self.sdp = Some(executor);
        Ok(event)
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
        let association = self
            .session
            .sctp_status(self.peer)?
            .map(|status| status.association);
        let native = create_data_channel(&mut self.session, self.peer, specification)?;
        self.channels.insert(
            channel,
            WebRtcChannel {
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
            Some("WebRTC generation has been retired")
        } else if !self.channels.contains_key(channel) {
            Some("unknown WebRTC data channel")
        } else if self
            .pending_sends
            .len()
            .saturating_add(self.queued_sends.len())
            >= PENDING_SENDS
        {
            Some("WebRTC send operation queue is full")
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
        // total budget. WebRTC SCTP, reliability and payloads are unchanged.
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
            return Some(failed("WebRTC generation has been retired".into()));
        }
        if self.pending_sends.len() >= PENDING_SENDS {
            return Some(failed("WebRTC send completion queue is full".into()));
        }
        let Some(WebRtcChannel { native, .. }) = self.channels.get(&channel).copied() else {
            return Some(failed("unknown WebRTC data channel".into()));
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
                            let applied = match self.initialize_sdp() {
                                Ok(event) => event,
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
                            self.stage = Stage::Ready;
                            progress.events.push(HostEvent::Rtc(applied));
                            self.connection_event(&mut progress.events);
                        }
                        _ => return Err(error("unattributed WebRTC signaling completion")),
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
                        return Err(error("unattributed WebRTC stats completion"));
                    }
                    self.stats = None;
                    progress
                        .observations
                        .push(Observation::Statistics(WebRtcStatistics {
                            generation: self.generation.get(),
                            timestamp_us: stats.timestamp_us,
                            report_json: stats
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
                .ok_or_else(|| error("WebRTC local description is absent"))?
                .sdp
                .clone();
            let mut mids = Vec::new();
            for (slot, &transceiver) in &self.transceivers {
                let mid = self.session.transceiver_mid(transceiver)?.ok_or_else(|| {
                    error("WebRTC transceiver MID is absent after local description")
                })?;
                mids.push((slot.clone(), mid));
            }
            let bindings = agent_core::negotiated_slot_bindings(&offer, mids).map_err(error)?;
            self.bindings = bindings
                .iter()
                .map(|binding| (binding.slot.clone(), binding.clone()))
                .collect();
            // WebRTC receiver/track identity is available before media arrives.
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
                    data_channels: Vec::new(),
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
                            .ok_or_else(|| error("unattributed WebRTC channel send completion"))?;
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
        // Consume terminal WebRTC outcomes before admitting the next burst.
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
                        self.session
                            .sctp_status(self.peer)
                            .ok()
                            .flatten()
                            .is_some_and(|status| {
                                status.association == association && status.connected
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
                message: "WebRTC ICE/DTLS connection failed".into(),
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
            return Err(error("WebRTC track references an unknown transceiver"));
        };
        if !matches!(slot, MediaSlot::RemoteAudio(_) | MediaSlot::RemoteVideo(_)) {
            return Ok(());
        }
        let Some(binding) = self.bindings.get(&slot) else {
            return Ok(());
        };
        let mut value = WebRtcReceiver::new(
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
                message: "producer input differs from this WebRTC session's media factory".into(),
            });
        }
        let producer = WebRtcProducer::create(&mut self.session, kind, config)?;
        let identity = SourceIdentity {
            generation: self.generation.get(),
            source: producer.id.get(),
        };
        self.producers.insert(identity.source, producer);
        Ok(identity)
    }

    fn producer(&self, identity: &SourceIdentity) -> Result<&WebRtcProducer, rtc::PeerError> {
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
            .ok_or_else(|| error("unknown WebRTC publication slot"))?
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
            .map_err(|value| error(format!("invalid WebRTC capture clock: {value}")))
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
            .ok_or_else(|| error("unknown WebRTC publication slot"))?;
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
    ) -> Result<&WebRtcSource, rtc::PeerError> {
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
    ) -> Result<crate::WebRtcReceiverInfo, rtc::PeerError> {
        let receiver = self
            .receivers
            .get_mut(slot)
            .ok_or_else(|| error("WebRTC remote track is not available"))?;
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
                    message: "WebRTC generation retired before send completion was observed".into(),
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
                message: "WebRTC generation retired before send admission".into(),
            })
        }));
        Ok(retired)
    }
}
