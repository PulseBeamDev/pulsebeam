use super::native_data::execution_bytes;
use super::*;
use crate::control::native::Preparation;
use crate::control::native::{
    ReceiveTransport as ReceivePlan, ReceiverPolicy, ReceiverPreparation, ResourceExecution,
};
use crate::participant::policy::{ExecutionFailureContext, ExecutionFailureKind};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Bound::{Excluded, Included},
};

mod rtp;
#[derive(Default)]
pub(super) struct NativeReceivers {
    pub(super) receivers: BTreeMap<u64, Receiver>,
    sources: BTreeMap<[u8; 16], Source>,
    source_refs: BTreeSet<([u8; 16], u64)>,
    source_work: VecDeque<[u8; 16]>,
    pub(super) channels: BTreeMap<crate::media::ChannelId, u64>,
    resetting_writers: HashMap<pulsebeam_rtc::DataChannelInstallation, u64>,
    mids: BTreeMap<Mid, u64>,
    pub(super) deadlines: BTreeSet<(Instant, u64)>,
}

pub(crate) struct ReceiverStage {
    pub(crate) source: crate::entity::PublicationKey,
    pub(crate) incarnation: std::num::NonZeroU64,
    pub(crate) installation: pulsebeam_rtc::DataChannelInstallation,
}

pub(super) struct Receiver {
    transport: ReceiveTransport,
    video: Option<crate::participant::policy::VideoPolicy>,
    relay_rtp: Option<pulsebeam_rtc::RtpDataChannel>,
    source: PublicationKey,
    source_room: crate::entity::ProjectRoomKey,
    handle: Option<TrackHandle>,
    direct: BTreeMap<std::num::NonZeroU64, crate::fabric::Match>,
    enabled: bool,
    pub(super) opened: bool,
    pub(super) installation: Option<pulsebeam_rtc::DataChannelInstallation>,
    pub(super) retiring: bool,
    routes_retired: bool,
    preparation: Option<(Preparation, ReceiverPolicy)>,
    storage_sequence: u64,
    deadline: Option<Instant>,
}

impl Receiver {
    fn installed(&self) -> bool {
        self.opened
            && (self.transport.data().is_none()
                || self.relay_rtp.is_some()
                || self.direct.values().any(crate::fabric::Match::is_live))
    }

    fn execution(
        &self,
        enabled: bool,
        ready: bool,
    ) -> crate::participant::policy::ReceiverExecution {
        crate::participant::policy::ReceiverExecution {
            source: self.source,
            enabled,
            ready,
        }
    }
}

enum ReceiveTransport {
    Sctp {
        channel: crate::media::ChannelId,
        binding: Box<crate::control::native::FabricDataReceiver>,
    },
    Rtp(Box<rtp::RtpReceiver>),
}

impl ReceiveTransport {
    fn output(&self) -> VideoOutput {
        match self {
            Self::Rtp(rtp) => VideoOutput::Rtp(rtp.mid()),
            Self::Sctp { channel, .. } => VideoOutput::Sctp(*channel),
        }
    }

    fn data(&self) -> Option<&crate::control::native::FabricDataReceiver> {
        match self {
            Self::Sctp { binding, .. } => Some(binding),
            Self::Rtp(_) => None,
        }
    }
}

struct Source {
    handle: Option<TrackHandle>,
    track: Track,
    bound: bool,
    resident: bool,
    retired: bool,
    queued: bool,
    cursor: u64,
}

impl NativeReceivers {
    pub(super) fn video_source(
        &self,
        output: VideoOutput,
        publication: PublicationKey,
    ) -> Option<&Track> {
        let reference = match output {
            VideoOutput::Rtp(mid) => self.mids.get(&mid)?,
            VideoOutput::Sctp(channel) => self.channels.get(&channel)?,
        };
        let receiver = self.receivers.get(reference)?;
        if receiver.source != publication || receiver.retiring {
            return None;
        }
        let source = self.sources.get(publication.as_bytes())?;
        (!source.retired && !source.track.layers().is_empty()).then_some(&source.track)
    }

    pub(super) fn contains_source(&self, source: PublicationKey) -> bool {
        self.sources.contains_key(source.as_bytes())
    }

    pub(super) fn storage_sequence(&self, binding: u64) -> Option<u64> {
        self.receivers
            .get(&binding)
            .map(|receiver| receiver.storage_sequence)
    }

    pub(super) fn transfer_storage(&mut self, binding: u64, sequence: u64) {
        if let Some(receiver) = self.receivers.get_mut(&binding) {
            receiver.storage_sequence = sequence;
        }
    }

    fn binding(&self, reference: u64) -> Option<crate::participant::policy::ReceiverBinding> {
        self.receivers
            .get(&reference)
            .map(|receiver| crate::participant::policy::ReceiverBinding {
                available: receiver.installed() && !receiver.retiring,
                rtp: match &receiver.transport {
                    ReceiveTransport::Rtp(rtp) => Some(rtp.kind),
                    ReceiveTransport::Sctp { .. } => None,
                },
            })
    }

    pub(super) fn channel_installation(
        &self,
        reference: u64,
    ) -> Option<pulsebeam_rtc::DataChannelInstallation> {
        self.receivers.get(&reference)?.installation
    }

    pub(super) fn fabric_can_write(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> bool {
        self.channels
            .get(&installation.channel())
            .and_then(|reference| self.receivers.get(reference))
            .is_some_and(|receiver| {
                receiver.installation == Some(installation)
                    && receiver.relay_rtp.is_some()
                    && self.receiver_ready(receiver)
            })
    }

    pub(super) fn pending_fabric_room(
        &self,
        reference: u64,
    ) -> Option<crate::entity::ProjectRoomKey> {
        let receiver = self.receivers.get(&reference)?;
        (receiver.transport.data().is_some() && receiver.preparation.is_some() && receiver.opened)
            .then_some(receiver.source_room)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|(deadline, _)| *deadline)
    }

    pub(super) fn owns_mid(&self, mid: Mid) -> bool {
        self.mids.contains_key(&mid)
    }

    pub(super) fn can_write_rtp(
        &self,
        mid: Mid,
        track: PublicationKey,
        ssrc: Ssrc,
        pt: Pt,
    ) -> bool {
        let Some(receiver) = self
            .mids
            .get(&mid)
            .and_then(|reference| self.receivers.get(reference))
        else {
            return false;
        };
        let ReceiveTransport::Rtp(rtp) = &receiver.transport else {
            return false;
        };
        receiver.source == track
            && rtp.ssrc() == ssrc
            && rtp.payload_type() == pt
            && self.receiver_ready(receiver)
    }

    pub(super) fn active_match(&self, reference: u64, authority: &crate::fabric::Match) -> bool {
        self.receivers.get(&reference).is_some_and(|receiver| {
            receiver.direct.contains_key(&authority.id()) && self.receiver_ready(receiver)
        })
    }

    fn receiver_ready(&self, receiver: &Receiver) -> bool {
        receiver.enabled
            && receiver.installed()
            && !receiver.retiring
            && (receiver.direct.values().any(crate::fabric::Match::is_live)
                || self
                    .sources
                    .get(receiver.source.as_bytes())
                    .is_some_and(|source| {
                        !source.retired
                            && source.bound
                            && source.handle.is_some()
                            && source.handle == receiver.handle
                    }))
    }

    fn queue_source(&mut self, id: [u8; 16]) {
        if let Some(source) = self.sources.get_mut(&id) {
            source.cursor = 0;
            if !source.queued {
                source.queued = true;
                self.source_work.push_back(id);
            }
        }
    }

    fn queue_unused_source(&mut self, id: [u8; 16]) {
        let referenced = self
            .source_refs
            .range((Included((id, 0)), Included((id, u64::MAX))))
            .next()
            .is_some();
        if !referenced && self.sources.get(&id).is_some_and(|source| !source.resident) {
            self.queue_source(id);
        }
        debug_assert!(
            self.sources
                .get(&id)
                .is_none_or(|source| source.resident || referenced || source.queued)
        );
    }

    fn remove_receiver(&mut self, reference: u64) -> Option<Receiver> {
        let receiver = self.receivers.remove(&reference)?;
        match &receiver.transport {
            ReceiveTransport::Sctp { channel, .. } => {
                if self.channels.get(channel) == Some(&reference) {
                    self.channels.remove(channel);
                }
            }
            ReceiveTransport::Rtp(rtp) => {
                if self.mids.get(&rtp.mid()) == Some(&reference) {
                    self.mids.remove(&rtp.mid());
                }
            }
        }
        self.source_refs
            .remove(&(*receiver.source.as_bytes(), reference));
        self.queue_unused_source(*receiver.source.as_bytes());
        if let Some(deadline) = receiver.deadline {
            self.deadlines.remove(&(deadline, reference));
        }
        Some(receiver)
    }
}

impl Connection {
    fn record_native_receiver_binding(&mut self, reference: u64) {
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::ReceiverBinding {
                binding: reference,
                state: self.native_receivers.binding(reference),
            },
        );
    }

    pub(crate) fn native_receiver_execution_bytes(
        label: &str,
        source_id: &str,
        rtp_kind: Option<MediaKind>,
        layered: bool,
    ) -> usize {
        execution_bytes(label)
            .saturating_add(source_id.len())
            .saturating_add(
                std::mem::size_of::<Receiver>()
                    .saturating_add(std::mem::size_of::<rtp::RtpReceiver>())
                    .saturating_add(std::mem::size_of::<(
                        pulsebeam_rtc::DataChannelInstallation,
                        u64,
                    )>())
                    .saturating_mul(12),
            )
            .saturating_add(
                match rtp_kind {
                    Some(MediaKind::Audio) => {
                        crate::participant::downstream::DownstreamAudio::owned_slot_bytes()
                    }
                    _ if layered => {
                        crate::participant::downstream::DownstreamVideo::owned_slot_bytes()
                    }
                    _ => 0,
                }
                .saturating_mul(12),
            )
            .saturating_add(4096)
    }

    pub(in crate::participant::core) fn native_source_added(
        &mut self,
        handle: TrackHandle,
        track: &Track,
    ) {
        if track.meta().origin == self.participant_id {
            self.disconnect(DisconnectReason::SignalingInput);
            return;
        }
        let id = *track.id().as_bytes();
        if Some(track.meta().room) != self.scope.joined_room()
            && !self.native_receivers.sources.contains_key(&id)
        {
            return;
        }
        let source = self
            .native_receivers
            .sources
            .entry(id)
            .or_insert_with(|| Source {
                handle: None,
                track: track.clone(),
                bound: false,
                resident: true,
                retired: false,
                queued: false,
                cursor: 0,
            });
        let prior = source.track.meta();
        let current = track.meta();
        if source.retired
            || source.track.kind() != track.kind()
            || prior.room != current.room
            || prior.origin != current.origin
            || prior.connection_id != current.connection_id
            || prior.track_id != current.track_id
        {
            self.disconnect(DisconnectReason::SignalingInput);
            return;
        }
        if source.handle != Some(handle) {
            source.bound = false;
        }
        source.handle = Some(handle);
        source.track = track.clone();
        source.resident = true;
        self.native_receivers.queue_source(id);
    }

    pub(in crate::participant::core) fn native_source_removed(
        &mut self,
        track: PublicationKey,
        reason: crate::participant::effect::TrackRemoval,
    ) {
        let id = *track.as_bytes();
        if let Some(source) = self.native_receivers.sources.get_mut(&id) {
            source.handle = None;
            source.resident = false;
            source.bound = false;
            source.retired |= reason == crate::participant::effect::TrackRemoval::SourceEnded;
            self.native_receivers.queue_source(id);
        }
    }

    pub(in crate::participant::core) fn native_source_binding(
        &mut self,
        track: PublicationKey,
        handle: TrackHandle,
        bound: bool,
    ) {
        let id = *track.as_bytes();
        if let Some(source) = self.native_receivers.sources.get_mut(&id) {
            if source.handle != Some(handle) {
                return;
            }
            source.bound = bound;
            if bound {
                self.downstream.set_bound(handle, track, true);
            } else {
                self.downstream.set_bound(handle, track, false);
            }
            self.native_receivers.queue_source(id);
        }
    }

    pub(in crate::participant::core) fn advance_native_source(
        &mut self,
        events: &mut impl ParticipantSink,
    ) -> bool {
        let Some(id) = self.native_receivers.source_work.pop_front() else {
            return false;
        };
        let Some(source) = self.native_receivers.sources.get_mut(&id) else {
            return true;
        };
        let next = self
            .native_receivers
            .source_refs
            .range((Excluded((id, source.cursor)), Included((id, u64::MAX))))
            .next()
            .copied();
        let Some((_, reference)) = next else {
            source.queued = false;
            if !source.resident
                && self
                    .native_receivers
                    .source_refs
                    .range((Included((id, 0)), Included((id, u64::MAX))))
                    .next()
                    .is_none()
            {
                self.native_receivers.sources.remove(&id);
            }
            if self.native_receivers.source_work.is_empty() {
                self.native_receivers.source_work = Default::default();
            }
            return true;
        };
        source.cursor = reference;
        let (handle, retired, bound) = (source.handle, source.retired, source.bound);
        self.native_receivers.source_work.push_back(id);
        if retired {
            self.native_resource_ended(reference);
            return true;
        }
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            return true;
        };
        if receiver.transport.data().is_some() && !receiver.installed() {
            if receiver.opened
                && bound
                && handle.is_some()
                && let Some((work, policy)) = &receiver.preparation
                && policy.enabled
            {
                events.stage_fabric_receiver(*work);
            }
            return true;
        }
        receiver.handle = handle;
        let Some(receiver) = self.native_receivers.receivers.get(&reference) else {
            return true;
        };
        let ready = self.native_receivers.receiver_ready(receiver);
        let execution = receiver.execution(receiver.enabled, ready);
        if self.apply_native_receiver_gate(reference, ready).is_err() {
            self.disconnect(DisconnectReason::SignalingOutput);
            return true;
        }
        if ready && self.local_rtp_receiver(reference).is_some() {
            events.stage_local_rtp_receiver(reference);
        }
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Receiver {
                binding: reference,
                execution,
            },
        );
        true
    }

    pub(super) fn execute_native_receiver(
        &mut self,
        work: Preparation,
        preparation: ReceiverPreparation,
        events: &mut impl ParticipantSink,
    ) {
        let Some(work) = self.current_native_preparation(work) else {
            return;
        };
        let plan = match preparation {
            ReceiverPreparation::Policy(policy) => {
                if !self
                    .native_receivers
                    .receivers
                    .get(&work.reference)
                    .is_some_and(|receiver| receiver.opened && !receiver.retiring)
                {
                    self.complete_native_preparation(
                        work,
                        Err(ExecutionFailureKind::Conflict.into()),
                    );
                    return;
                }
                self.commit_native_receiver(work, policy, events);
                return;
            }
            ReceiverPreparation::Ready(plan) => *plan,
            ReceiverPreparation::Waiting(_) => {
                self.disconnect(DisconnectReason::SignalingOutput);
                return;
            }
        };
        let crate::control::native::Receiver {
            source_room,
            source,
            source_id: _,
            transport,
            policy,
        } = plan;
        let source_track = source;
        let source = source_track.id();
        let metadata = source_track.meta();
        if metadata.room != source_room
            || metadata.room.project != self.scope.project
            || metadata.origin == self.participant_id
            || self
                .native_receivers
                .sources
                .get(source.as_bytes())
                .is_some_and(|current| {
                    let previous = current.track.meta();
                    current.retired
                        || current.track.kind() != source_track.kind()
                        || previous.room != metadata.room
                        || previous.origin != metadata.origin
                        || previous.connection_id != metadata.connection_id
                        || previous.track_id != metadata.track_id
                })
        {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Retired.into()));
            return;
        }
        let mut transport = match self.prepare_native_receiver_transport(transport) {
            Ok(prepared) => prepared,
            Err(code) => {
                self.complete_native_preparation(
                    work,
                    Err(code.at(ExecutionFailureContext::PrepareReceiver)),
                );
                return;
            }
        };
        let staged_video = policy.video.map(|_| transport.output());
        if let Some(output) = staged_video {
            let (rid, ssrc, pt) = match &transport {
                ReceiveTransport::Rtp(rtp) => (rtp.rid(), rtp.ssrc(), rtp.payload_type()),
                ReceiveTransport::Sctp { binding, .. } => (
                    None,
                    binding.parameters.ssrc.get().into(),
                    binding.parameters.payload_type.into(),
                ),
            };
            if !self
                .downstream
                .video
                .install_owned_slot(output, rid, ssrc, pt)
            {
                self.complete_native_preparation(
                    work,
                    Err(ExecutionFailureKind::Conflict
                        .at(ExecutionFailureContext::ReceiverVideoSlot)),
                );
                return;
            }
        }
        let staged_audio_mid = if let ReceiveTransport::Rtp(rtp) = &transport
            && rtp.kind == MediaKind::Audio
        {
            if !self
                .downstream
                .audio
                .install_owned_slot(rtp.mid(), rtp.ssrc(), rtp.payload_type())
            {
                self.complete_native_preparation(
                    work,
                    Err(ExecutionFailureKind::Conflict
                        .at(ExecutionFailureContext::ReceiverAudioSlot)),
                );
                return;
            }
            Some(rtp.mid())
        } else {
            None
        };
        let opened = match &mut transport {
            ReceiveTransport::Sctp { binding, .. } => self
                .transport
                .install_fabric_data(pulsebeam_rtc::RtpDirection::Send, binding.parameters)
                .map(|installation| (false, Some(installation))),
            ReceiveTransport::Rtp(rtp) => rtp
                .install(
                    &mut self.transport,
                    self.negotiated.media(rtp.mid()).is_some(),
                )
                .map(|()| (true, None))
                .map_err(ExecutionFailureKind::from),
        };
        let (opened, installation) = match opened {
            Ok(state) => state,
            Err(code) => {
                if let Some(output) = staged_video {
                    self.downstream.video.remove_owned_slot(output);
                }
                if let Some(mid) = staged_audio_mid {
                    self.downstream.audio.remove_owned_slot(mid);
                }
                self.complete_native_preparation(
                    work,
                    Err(code.at(ExecutionFailureContext::InstallReceiver)),
                );
                return;
            }
        };
        let reference = work.reference;
        let deadline = if opened {
            None
        } else {
            let now = Instant::now();
            Some(now.checked_add(Duration::from_secs(30)).unwrap_or(now))
        };
        if let Some(deadline) = deadline {
            self.native_receivers
                .deadlines
                .insert((deadline, reference));
        }
        match &transport {
            ReceiveTransport::Sctp { channel, .. } => {
                self.native_receivers.channels.insert(*channel, reference);
            }
            ReceiveTransport::Rtp(rtp) => {
                self.native_receivers.mids.insert(rtp.mid(), reference);
            }
        }
        let existing = self.downstream.candidate_binding(source);
        self.native_receivers
            .sources
            .entry(*source.as_bytes())
            .or_insert_with(|| Source {
                handle: existing.map(|(handle, _)| handle),
                track: source_track,
                bound: existing.is_some_and(|(_, bound)| bound),
                resident: existing.is_some(),
                retired: false,
                queued: false,
                cursor: 0,
            });
        self.native_receivers
            .source_refs
            .insert((*source.as_bytes(), reference));
        self.native_receivers.receivers.insert(
            reference,
            Receiver {
                source,
                source_room,
                handle: None,
                direct: BTreeMap::new(),
                enabled: false,
                transport,
                video: policy.video,
                relay_rtp: None,
                opened,
                installation,
                retiring: false,
                routes_retired: false,
                preparation: Some((work, policy)),
                storage_sequence: work.scope().sequence,
                deadline,
            },
        );
        self.native_receivers.queue_source(*source.as_bytes());
        self.record_native_receiver_binding(reference);
        if opened
            && let Some((work, policy)) = self
                .native_receivers
                .receivers
                .get_mut(&reference)
                .and_then(|receiver| receiver.preparation.take())
        {
            self.commit_native_receiver(work, policy, events);
            if self.native_callback_fenced(reference) {
                self.fail_native_receiver(reference, ExecutionFailureKind::Retired);
            }
        }
    }

    fn prepare_native_receiver_transport(
        &self,
        plan: ReceivePlan,
    ) -> Result<ReceiveTransport, ExecutionFailureKind> {
        match plan {
            ReceivePlan::FabricData(fabric) => {
                let Some(channel) = crate::participant::transport::fabric_data_config(
                    pulsebeam_rtc::RtpDirection::Send,
                    fabric.parameters,
                )
                .and_then(|config| config.id) else {
                    return Err(ExecutionFailureKind::Invalid);
                };
                if self.native_data.channels.contains_key(&channel)
                    || self.native_receivers.channels.contains_key(&channel)
                {
                    return Err(ExecutionFailureKind::Conflict);
                }
                Ok(ReceiveTransport::Sctp {
                    channel,
                    binding: fabric,
                })
            }
            ReceivePlan::Rtp(configuration) => {
                if configuration.kind != MediaKind::Data
                    && configuration.video.is_some() != (configuration.kind == MediaKind::Video)
                {
                    return Err(ExecutionFailureKind::Invalid);
                }
                let receiver = rtp::RtpReceiver::new(*configuration);
                if self.native_receivers.mids.contains_key(&receiver.mid()) {
                    return Err(ExecutionFailureKind::Conflict);
                }
                Ok(ReceiveTransport::Rtp(Box::new(receiver)))
            }
        }
    }

    pub(super) fn native_receiver_opened(
        &mut self,
        reference: u64,
        config: pulsebeam_rtc::DataChannelConfig,
        events: &mut impl ParticipantSink,
    ) {
        if self.native_callback_fenced(reference) {
            self.fail_native_receiver(reference, ExecutionFailureKind::Retired);
            return;
        }
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            return;
        };
        if !receiver.installation.is_some_and(|installation| {
            matches!(
                self.transport.data_channel_installation(installation),
                Some(pulsebeam_rtc::DataChannelInstallationState::Open { .. })
            )
        }) {
            return;
        }
        let ReceiveTransport::Sctp { channel, binding } = &receiver.transport else {
            return;
        };
        let channel = *channel;
        let expected = crate::participant::transport::fabric_data_config(
            pulsebeam_rtc::RtpDirection::Send,
            binding.parameters,
        )
        .filter(|_| {
            receiver.installation.is_some_and(|installation| {
                self.transport
                    .bind_rtp_data(installation, binding.parameters)
                    .is_some()
            })
        });
        if Some(config) != expected {
            if receiver.preparation.is_some() {
                self.fail_native_receiver(reference, ExecutionFailureKind::Conflict);
            } else {
                self.native_data_closed(channel, events);
            }
            return;
        }
        receiver.opened = true;
        let Some((work, policy)) = &receiver.preparation else {
            return;
        };
        let (work, enabled, source, room) =
            (*work, policy.enabled, receiver.source, receiver.source_room);
        if enabled && self.native_preparation_time(work).is_some() {
            events.set_owned_subscription(reference, room, source, true);
            self.native_receivers.queue_source(*source.as_bytes());
        }
    }

    pub(crate) fn wake_fabric_receiver(&mut self, publication: crate::entity::PublicationKey) {
        self.native_receivers.queue_source(*publication.as_bytes());
    }

    pub(crate) fn prepared_native_fabric_receiver(
        &self,
        work: Preparation,
    ) -> Option<ReceiverStage> {
        self.native_preparation_time(work)?;
        let receiver = self.native_receivers.receivers.get(&work.reference)?;
        let (reserved, policy) = receiver.preparation.as_ref()?;
        if *reserved != work
            || !policy.enabled
            || !receiver.opened
            || receiver.retiring
            || receiver.relay_rtp.is_some()
        {
            return None;
        }
        let fabric = receiver.transport.data()?;
        let incarnation = fabric.incarnation?;
        let source = self
            .native_receivers
            .sources
            .get(receiver.source.as_bytes())?;
        if source.retired
            || !source.bound
            || source.handle.is_none()
            || source.track.fabric_data_source() != Some(incarnation)
        {
            return None;
        }
        let installation = receiver.installation?;
        self.transport
            .bind_rtp_data(installation, fabric.parameters)?;
        Some(ReceiverStage {
            source: receiver.source,
            incarnation,
            installation,
        })
    }

    pub(crate) fn complete_native_fabric_receiver(
        &mut self,
        work: Preparation,
        bound: bool,
        events: &mut impl ParticipantSink,
    ) -> bool {
        if self.prepared_native_fabric_receiver(work).is_none() {
            return false;
        }
        let reference = work.reference;
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            return false;
        };
        let room = receiver.source_room;
        if bound {
            receiver.relay_rtp = receiver
                .installation
                .zip(receiver.transport.data())
                .and_then(|(installation, fabric)| {
                    self.transport
                        .bind_rtp_data(installation, fabric.parameters)
                });
        }
        if receiver.relay_rtp.is_none() {
            events.unsubscribe_owned(reference, room);
            self.fail_native_receiver(reference, ExecutionFailureKind::Conflict);
            return false;
        }
        let Some((work, policy)) = receiver.preparation.take() else {
            return false;
        };
        if let Some(deadline) = receiver.deadline.take() {
            self.native_receivers
                .deadlines
                .remove(&(deadline, reference));
        }
        self.record_native_receiver_binding(reference);
        self.commit_native_receiver(work, policy, events);
        if !self
            .native_receivers
            .receivers
            .get(&reference)
            .is_some_and(|receiver| receiver.enabled)
        {
            events.unsubscribe_owned(reference, room);
            self.fail_native_receiver(reference, ExecutionFailureKind::Conflict);
            return false;
        }
        true
    }

    pub(super) fn peer_rtp_writer(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> Option<pulsebeam_rtc::RtpDataChannel> {
        let reference = self
            .native_receivers
            .channels
            .get(&installation.channel())?;
        let receiver = self.native_receivers.receivers.get(reference)?;
        (receiver.installation == Some(installation)).then_some(())?;
        receiver.relay_rtp
    }

    pub(super) fn direct_native_rtp_output(
        &self,
        grant: &crate::route::fabric::subscriber::Subscriber,
        profile: pulsebeam_core::fabric::Profile,
    ) -> Option<(Mid, u32)> {
        let reference = grant.target().receiver?;
        let receiver = self.native_receivers.receivers.get(&reference)?;
        if self.native_callback_fenced(reference)
            || receiver.source != grant.publication()
            || !receiver.opened
            || !receiver.enabled
            || receiver.retiring
            || self
                .native_receivers
                .sources
                .get(receiver.source.as_bytes())?
                .retired
        {
            return None;
        }
        let ReceiveTransport::Rtp(rtp) = &receiver.transport else {
            return None;
        };
        (rtp.fabric_profile == profile).then(|| (rtp.mid(), rtp.ssrc().into()))
    }

    pub(super) fn receive_channel_feedback(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        message: &DataMessage,
    ) {
        let Some(&reference) = self.native_receivers.channels.get(&installation.channel()) else {
            return;
        };
        let Some(receiver) = self.native_receivers.receivers.get(&reference) else {
            return;
        };
        if receiver.installation != Some(installation)
            || self.native_callback_fenced(reference)
            || !self.fabric_io_authorized()
            || !self.native_receivers.receiver_ready(receiver)
        {
            return;
        }
        let Some(writer) = receiver
            .transport
            .data()
            .and_then(|data| self.transport.bind_rtp_data(installation, data.parameters))
        else {
            return;
        };
        let Some(pulsebeam_rtc::ChannelMessage::Control(control)) =
            self.transport.read_rtp_data(writer, installation, message)
        else {
            return;
        };
        if control.refresh {
            let now = native_data::unix_now();
            let mut live = receiver
                .direct
                .values()
                .filter(|authority| authority.is_live_at(now));
            if let Some(authority) = live.next()
                && live.next().is_none()
            {
                authority.request_refresh();
            }
        }
    }

    pub(super) fn direct_native_data_output(
        &self,
        grant: &crate::route::fabric::subscriber::Subscriber,
        source: &crate::fabric::Source,
    ) -> Option<pulsebeam_rtc::RtpDataChannel> {
        let reference = grant.target().receiver?;
        let receiver = self.native_receivers.receivers.get(&reference)?;
        let fabric = receiver.transport.data()?;
        if self.native_callback_fenced(reference)
            || receiver.source != grant.publication()
            || !receiver.opened
            || receiver.retiring
            || receiver.relay_rtp.is_some()
            || source.profile() != pulsebeam_core::fabric::Profile::Opaque
            || source.data_incarnation() != fabric.incarnation
        {
            return None;
        }
        if let Some((work, policy)) = &receiver.preparation {
            if !policy.enabled {
                return None;
            }
            self.native_preparation_time(*work)?;
        } else if !receiver.enabled {
            return None;
        }
        self.transport
            .bind_rtp_data(receiver.installation?, fabric.parameters)
    }

    fn settle_direct_data_receiver(
        &mut self,
        reference: u64,
        authority: &crate::fabric::Match,
    ) -> bool {
        let Some((work, _)) = self
            .native_receivers
            .receivers
            .get(&reference)
            .and_then(|receiver| receiver.preparation.as_ref())
        else {
            return false;
        };
        let Some(work) = self.current_native_preparation(*work) else {
            return true;
        };
        let Some(now) = self.finish_native_preparation(work) else {
            return true;
        };
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            return true;
        };
        receiver.direct.insert(authority.id(), authority.clone());
        receiver.enabled = true;
        receiver.preparation = None;
        if let Some(deadline) = receiver.deadline.take() {
            self.native_receivers
                .deadlines
                .remove(&(deadline, reference));
        }
        let execution = receiver.execution(true, true);
        if receiver.video.is_none() {
            let source = *receiver.source.as_bytes();
            self.native_receivers
                .source_refs
                .remove(&(source, reference));
            self.native_receivers.queue_unused_source(source);
        }
        if let Err(code) = self.apply_native_receiver_gate(reference, true) {
            self.record_native_preparation(work, Err(code.into()), now);
            return true;
        }
        self.record_native_receiver_binding(reference);
        self.record_native_preparation(work, Ok(ResourceExecution::Receiver(execution)), now);
        true
    }

    pub(super) fn fence_direct_data_writer(
        &mut self,
        authority: &crate::fabric::Match,
        writer: pulsebeam_rtc::RtpDataChannel,
    ) {
        let Some(reference) = authority.grant().target().receiver else {
            return;
        };
        let installation = writer.installation();
        if self
            .transport
            .cancel_data_channel_installation(installation)
            .is_err()
        {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        if matches!(
            self.transport.data_channel_installation(installation),
            Some(pulsebeam_rtc::DataChannelInstallationState::Closed)
        ) {
            self.native_receivers
                .resetting_writers
                .insert(installation, reference);
        }
        if self
            .native_receivers
            .receivers
            .get(&reference)
            .is_some_and(|receiver| {
                !receiver.retiring && receiver.installation == Some(installation)
            })
        {
            self.native_resource_ended(reference);
        }
    }

    pub(super) fn update_direct_native_receiver(
        &mut self,
        authority: &crate::fabric::Match,
        installed: bool,
    ) {
        let grant = authority.grant();
        let Some(reference) = grant.target().receiver else {
            return;
        };
        if installed {
            if self
                .direct_native_data_output(grant, authority.source())
                .is_some()
            {
                if self.settle_direct_data_receiver(reference, authority) {
                    return;
                }
            } else if self
                .direct_native_rtp_output(grant, authority.profile())
                .is_none()
            {
                return;
            }
        }
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            return;
        };
        let was_ready = receiver.direct.values().any(crate::fabric::Match::is_live);
        if installed {
            receiver.direct.insert(authority.id(), authority.clone());
            if was_ready {
                return;
            }
        } else if receiver.direct.remove(&authority.id()).is_none()
            || receiver.direct.values().any(crate::fabric::Match::is_live)
        {
            return;
        }
        let Some(receiver) = self
            .native_receivers
            .receivers
            .get(&reference)
            .filter(|receiver| !receiver.retiring)
        else {
            return;
        };
        let ready = self.native_receivers.receiver_ready(receiver);
        let execution = receiver.execution(receiver.enabled, ready);
        if self.apply_native_receiver_gate(reference, ready).is_err() {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Receiver {
                binding: reference,
                execution,
            },
        );
    }

    pub(in crate::participant) fn direct_native_rtp_active(
        &self,
        authority: &crate::fabric::Match,
    ) -> bool {
        let Some(reference) = authority.grant().target().receiver else {
            return true;
        };
        !self.native_callback_fenced(reference)
            && self.native_receivers.active_match(reference, authority)
    }

    pub(crate) fn observe_temporal_structure(
        &self,
        track: TrackHandle,
        publication: PublicationKey,
        facts: crate::rtp::normalize::StreamFacts,
    ) {
        if let Some(source) = self.native_receivers.sources.get(publication.as_bytes())
            && source.handle == Some(track)
            && !source.retired
            && let Some(video) = source.track.as_video()
        {
            video.observe_temporal_structure(facts);
        }
    }

    pub(crate) fn requests_decode_target(&self, mid: Mid) -> bool {
        self.native_receivers
            .mids
            .get(&mid)
            .and_then(|key| self.native_receivers.receivers.get(key))
            .is_some_and(|receiver| {
                receiver
                    .video
                    .is_some_and(|video| video.exact_target.is_some())
            })
    }

    pub(super) fn ready_fabric_receiver_fid(&self, mid: Mid, primary: u32) -> Option<[u32; 2]> {
        let receiver = self
            .native_receivers
            .receivers
            .get(self.native_receivers.mids.get(&mid)?)?;
        let ReceiveTransport::Rtp(rtp) = &receiver.transport else {
            return None;
        };
        if *rtp.ssrc() != primary || !receiver.installed() || receiver.retiring {
            return None;
        }
        // The client selects this exact FID in its Native receive binding.
        rtp.fid()
    }

    pub(super) fn stage_allocated_rtp_receivers(&self, events: &mut impl ParticipantSink) {
        for (&reference, receiver) in &self.native_receivers.receivers {
            if receiver.video.is_some() && self.ready_rtp_binding(receiver).is_some() {
                events.stage_local_rtp_receiver(reference);
            }
        }
    }

    pub(crate) fn local_rtp_receiver(
        &self,
        reference: u64,
    ) -> Option<(TrackHandle, Mid, u32, pulsebeam_core::fabric::Profile)> {
        self.ready_rtp_binding(self.native_receivers.receivers.get(&reference)?)
    }

    pub(crate) fn ready_rtp_bindings_for(
        &self,
        track: TrackHandle,
    ) -> impl Iterator<Item = (Mid, u32, pulsebeam_core::fabric::Profile)> + '_ {
        self.native_receivers
            .receivers
            .values()
            .filter_map(move |receiver| {
                let (current, mid, primary, profile) = self.ready_rtp_binding(receiver)?;
                (current == track).then_some((mid, primary, profile))
            })
    }

    fn ready_rtp_binding(
        &self,
        receiver: &Receiver,
    ) -> Option<(TrackHandle, Mid, u32, pulsebeam_core::fabric::Profile)> {
        if !self.native_receivers.receiver_ready(receiver) {
            return None;
        }
        let ReceiveTransport::Rtp(rtp) = &receiver.transport else {
            return None;
        };
        Some((
            receiver.handle?,
            rtp.mid(),
            rtp.ssrc().into(),
            rtp.fabric_profile,
        ))
    }

    fn apply_native_receiver_gate(
        &mut self,
        reference: u64,
        active: bool,
    ) -> Result<(), ExecutionFailureKind> {
        let Some(receiver) = self.native_receivers.receivers.get(&reference) else {
            return Ok(());
        };
        self.set_receiver_gate(reference, active, receiver.video)
    }

    fn set_receiver_gate(
        &mut self,
        reference: u64,
        active: bool,
        video: Option<crate::participant::policy::VideoPolicy>,
    ) -> Result<(), ExecutionFailureKind> {
        let receiver = self
            .native_receivers
            .receivers
            .get_mut(&reference)
            .ok_or(ExecutionFailureKind::Retired)?;
        if let ReceiveTransport::Rtp(rtp) = &receiver.transport {
            if !active {
                self.stream_writer.discard_mid(rtp.mid());
                if !self.transport.discard_rtp(rtp.mid()) {
                    return Err(ExecutionFailureKind::Internal);
                }
            }
            rtp.set_active(&mut self.transport, active)
                .map_err(ExecutionFailureKind::from)?;
        }
        receiver.video = video;
        if let Some(options) = &receiver.video
            && let Some(source) = self
                .native_receivers
                .sources
                .get(receiver.source.as_bytes())
        {
            self.downstream.video.configure_owned_slot(
                receiver.transport.output(),
                &source.track,
                options,
                active,
            );
            self.downstream.dirty_allocation = true;
        }
        Ok(())
    }

    fn commit_native_receiver(
        &mut self,
        work: Preparation,
        policy: ReceiverPolicy,
        events: &mut impl ParticipantSink,
    ) {
        let Some(work) = self.current_native_preparation(work) else {
            return;
        };
        let reference = work.reference;
        let Some(receiver) = self.native_receivers.receivers.get(&reference) else {
            return;
        };
        if !receiver.installed() || receiver.retiring {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Conflict.into()));
            return;
        }
        let video_options = policy.video;
        let discard = match &receiver.transport {
            ReceiveTransport::Rtp(rtp) if receiver.video != video_options => Some(rtp.mid()),
            _ => None,
        };
        let Some(source) = self
            .native_receivers
            .sources
            .get(receiver.source.as_bytes())
            .filter(|source| !source.retired)
        else {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Retired.into()));
            return;
        };
        if policy.decode_target().is_some() && !source.track.described() {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Unsupported.into()));
            return;
        }
        let enabled = policy.enabled;
        let handle = source.handle;
        let ready = enabled
            && (source.bound && handle.is_some()
                || receiver.direct.values().any(crate::fabric::Match::is_live));
        let execution = receiver.execution(enabled, ready);
        let Some(now) = self.finish_native_preparation(work) else {
            return;
        };
        if let Some(mid) = discard {
            if !self.transport.discard_rtp(mid) {
                self.record_native_preparation(
                    work,
                    Err(ExecutionFailureKind::Internal.into()),
                    now,
                );
                return;
            }
            self.stream_writer.discard_mid(mid);
        }
        if let Err(code) = self.set_receiver_gate(reference, ready, video_options) {
            self.record_native_preparation(work, Err(code.into()), now);
            return;
        }
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        };
        receiver.enabled = enabled;
        receiver.handle = handle;
        events.set_owned_subscription(reference, receiver.source_room, receiver.source, enabled);
        if ready && self.local_rtp_receiver(reference).is_some() {
            events.stage_local_rtp_receiver(reference);
        }
        self.record_native_preparation(work, Ok(ResourceExecution::Receiver(execution)), now);
    }

    pub(super) fn quiesce_native_receivers(&mut self) {
        for receiver in std::mem::take(&mut self.native_receivers)
            .receivers
            .into_values()
        {
            if !receiver.retiring {
                let _ = self.close_native_receiver_transport(&receiver);
            }
        }
    }

    fn close_native_receiver_transport(
        &mut self,
        receiver: &Receiver,
    ) -> Result<Option<pulsebeam_rtc::DataChannelInstallation>, pulsebeam_rtc::WriteError> {
        if receiver.video.is_some() {
            self.downstream
                .video
                .remove_owned_slot(receiver.transport.output());
            self.downstream.dirty_allocation = true;
        }
        match &receiver.transport {
            ReceiveTransport::Sctp { .. } => {
                if let Some(installation) = receiver.installation {
                    self.transport
                        .cancel_data_channel_installation(installation)?;
                    if matches!(
                        self.transport.data_channel_installation(installation),
                        Some(pulsebeam_rtc::DataChannelInstallationState::Closed)
                    ) {
                        return Ok(Some(installation));
                    }
                }
            }
            ReceiveTransport::Rtp(rtp) => {
                self.media_egress.remove(&rtp.mid());
                self.stream_writer.discard_mid(rtp.mid());
                if rtp.kind == MediaKind::Audio {
                    self.downstream.audio.remove_owned_slot(rtp.mid());
                }
                if !self.transport.discard_rtp(rtp.mid())
                    || rtp.remove(&mut self.transport).is_err()
                {
                    self.disconnect(DisconnectReason::SignalingOutput);
                }
            }
        }
        Ok(None)
    }

    pub(super) fn fail_native_receiver(&mut self, reference: u64, code: ExecutionFailureKind) {
        let Some(receiver) = self.native_receivers.remove_receiver(reference) else {
            return;
        };
        self.record_native_receiver_binding(reference);
        let _ = self.close_native_receiver_transport(&receiver);
        let release_in_completion = receiver
            .preparation
            .as_ref()
            .is_some_and(|(work, _)| work.scope().sequence == receiver.storage_sequence);
        if let Some((work, _)) = receiver.preparation {
            self.complete_native_preparation(work, Err(code.into()));
        }
        if !release_in_completion {
            self.record_native_resource_observation(
                crate::participant::policy::ResourceObservation::StorageReleased {
                    binding: reference,
                    sequence: receiver.storage_sequence,
                },
            );
        }
    }

    pub(super) fn fence_native_receiver(&mut self, reference: u64) {
        let Some(receiver) = self.native_receivers.receivers.get_mut(&reference) else {
            return;
        };
        if receiver.retiring {
            return;
        }
        receiver.enabled = false;
        if self.apply_native_receiver_gate(reference, false).is_err() {
            self.disconnect(DisconnectReason::SignalingOutput);
        }
    }

    pub(super) fn retire_native_receiver(
        &mut self,
        reference: u64,
        events: &mut impl ParticipantSink,
    ) {
        if self
            .native_receivers
            .receivers
            .get(&reference)
            .is_some_and(|receiver| receiver.retiring)
        {
            return;
        }
        let Some(mut receiver) = self.native_receivers.remove_receiver(reference) else {
            return;
        };
        match self.close_native_receiver_transport(&receiver) {
            Ok(Some(installation)) => {
                self.native_receivers
                    .resetting_writers
                    .insert(installation, reference);
            }
            Ok(None) => {}
            Err(_) => self.disconnect(DisconnectReason::SignalingOutput),
        }
        receiver.enabled = false;
        receiver.retiring = true;
        receiver.handle = None;
        receiver.deadline = None;
        let preparation = receiver.preparation.take();
        let source_room = receiver.source_room;
        // Keep retirement bookkeeping funded until the route receipt removes it.
        self.native_receivers.receivers.insert(reference, receiver);
        self.record_native_receiver_binding(reference);
        if let Some((work, _)) = preparation {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Retired.into()));
        }
        events.unsubscribe_owned(reference, source_room);
    }

    pub(super) fn complete_native_receiver_cutoff(&mut self, reference: u64, success: bool) {
        let Some(receiver) = self
            .native_receivers
            .receivers
            .get_mut(&reference)
            .filter(|receiver| receiver.retiring)
        else {
            return;
        };
        if !success {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        receiver.routes_retired = true;
        self.release_retired_receiver(reference);
    }

    pub(super) fn native_receiver_reset(
        &mut self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        success: bool,
    ) {
        let Some(reference) = self
            .native_receivers
            .resetting_writers
            .remove(&installation)
        else {
            return;
        };
        if !success {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        self.release_retired_receiver(reference);
    }

    fn release_retired_receiver(&mut self, reference: u64) {
        let Some(receiver) = self.native_receivers.receivers.get(&reference) else {
            return;
        };
        if !receiver.routes_retired
            || self.disconnect_reason.is_some()
            || receiver.installation.is_some_and(|installation| {
                self.native_receivers
                    .resetting_writers
                    .contains_key(&installation)
            })
        {
            return;
        }
        self.native_receivers.remove_receiver(reference);
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Released { binding: reference },
        );
    }

    #[cfg(test)]
    pub(in crate::participant::core) fn native_rtp_delivery(
        &mut self,
        handle: TrackHandle,
        packet: &crate::rtp::RtpPacket,
        cache: Option<&crate::rtp::cache::TrackStreamCache>,
    ) {
        if self.disconnect_reason.is_some()
            || self
                .authorization_expiry
                .is_none_or(|expiry| expiry.is_expired_at(super::native_data::unix_now()))
        {
            return;
        }
        let receivers = &mut self.native_receivers;
        for receiver in receivers.receivers.values_mut() {
            let ready = receiver.enabled
                && receiver.opened
                && !receiver.retiring
                && receivers
                    .sources
                    .get(receiver.source.as_bytes())
                    .is_some_and(|source| {
                        !source.retired
                            && source.bound
                            && source.handle == Some(handle)
                            && receiver.handle == Some(handle)
                    });
            if ready && let ReceiveTransport::Rtp(rtp) = &mut receiver.transport {
                if receiver.video.is_some() {
                    self.downstream.video.on_owned_rtp(
                        rtp.mid(),
                        receiver.source,
                        packet.arrival_ts,
                        cache,
                        &mut self.stream_writer,
                    );
                } else {
                    self.downstream.audio.on_owned_rtp(
                        rtp.mid(),
                        receiver.source,
                        packet,
                        &mut self.stream_writer,
                    );
                }
            }
        }
    }
}
