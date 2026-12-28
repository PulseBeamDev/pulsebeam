use super::native_data::execution_bytes;
use super::*;
use crate::participant::direct_rtp::Admission;
use crate::participant::policy::{ExecutionFailureContext, ExecutionFailureKind};
use pulsebeam_endpoint::client::native::Preparation;
use pulsebeam_endpoint::client::native::{
    ReceiveTransport as ReceivePlan, ReceiverPolicy, ReceiverPreparation, ResourceExecution,
};
use std::collections::{BTreeMap, BTreeSet};

mod rtp;
#[derive(Default)]
pub(super) struct NativeReceivers {
    pub(super) receivers: BTreeMap<u64, Receiver>,
    sources: BTreeMap<[u8; 16], Source>,
    source_refs: BTreeSet<([u8; 16], u64)>,
    pub(super) channels: BTreeMap<crate::media::ChannelId, u64>,
    resetting_writers: HashMap<pulsebeam_rtc::DataChannelInstallation, u64>,
    mids: BTreeMap<Mid, u64>,
    pub(super) deadlines: BTreeSet<(Instant, u64)>,
}

pub(super) struct Receiver {
    transport: ReceiveTransport,
    video: Option<crate::participant::policy::VideoPolicy>,
    source: PublicationKey,
    source_room: crate::entity::ProjectRoomKey,
    lifetime: PublicationLifetime,
    admission: Box<Admission>,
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

struct PausedChannel {
    owner: crate::fabric::subscriber::Subscriber,
    writer: pulsebeam_rtc::RtpDataChannel,
    projection: Box<pulsebeam_endpoint::client::egress::Projection>,
}

enum ReceiveTransport {
    Sctp {
        channel: crate::media::ChannelId,
        binding: Box<pulsebeam_endpoint::client::native::FabricDataReceiver>,
        paused: Option<PausedChannel>,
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

    fn data(&self) -> Option<&pulsebeam_endpoint::client::native::FabricDataReceiver> {
        match self {
            Self::Sctp { binding, .. } => Some(binding),
            Self::Rtp(_) => None,
        }
    }
}

struct Source {
    lifetime: PublicationLifetime,
    track: Track,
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
        (!source.track.layers().is_empty()).then_some(&source.track)
    }

    #[cfg(test)]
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

    pub(super) fn active_match(&self, reference: u64, authority: &crate::fabric::Match) -> bool {
        self.receivers.get(&reference).is_some_and(|receiver| {
            receiver.direct.contains_key(&authority.id()) && self.receiver_ready(receiver)
        })
    }

    fn receiver_ready(&self, receiver: &Receiver) -> bool {
        receiver.enabled
            && receiver.installed()
            && !receiver.retiring
            && receiver.direct.values().any(crate::fabric::Match::is_live)
    }

    fn release_source(&mut self, id: [u8; 16], reference: u64) {
        if self.source_refs.remove(&(id, reference))
            && self
                .source_refs
                .range((id, 0)..=(id, u64::MAX))
                .next()
                .is_none()
        {
            self.sources.remove(&id);
        }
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
        self.release_source(*receiver.source.as_bytes(), reference);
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
        layered: bool,
    ) -> usize {
        execution_bytes(label)
            .saturating_add(source_id.len())
            .saturating_add(std::mem::size_of::<Admission>())
            .saturating_add(
                std::mem::size_of::<Receiver>()
                    .saturating_add(std::mem::size_of::<rtp::RtpReceiver>())
                    .saturating_add(std::mem::size_of::<(
                        pulsebeam_rtc::DataChannelInstallation,
                        u64,
                    )>())
                    .saturating_mul(12),
            )
            .saturating_add(if layered {
                crate::participant::downstream::DownstreamVideo::owned_slot_bytes()
                    .saturating_mul(12)
            } else {
                0
            })
            .saturating_add(4096)
    }

    pub(super) fn native_source_removed(
        &mut self,
        reference: u64,
        source: PublicationKey,
        lifetime: PublicationLifetime,
    ) {
        if self
            .native_receivers
            .receivers
            .get(&reference)
            .is_some_and(|receiver| {
                receiver.source == source && receiver.lifetime == lifetime && !receiver.retiring
            })
        {
            self.native_resource_ended(reference);
        }
    }

    pub(super) fn execute_native_receiver(
        &mut self,
        work: Preparation,
        preparation: ReceiverPreparation,
        events: &mut PipelineSinkRef<'_>,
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
        let pulsebeam_endpoint::client::native::Receiver {
            lifetime,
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
                    current.lifetime != lifetime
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
            let rid = match &transport {
                ReceiveTransport::Rtp(rtp) => rtp.rid(),
                ReceiveTransport::Sctp { .. } => None,
            };
            if !self.downstream.video.install_owned_slot(output, rid) {
                self.complete_native_preparation(
                    work,
                    Err(ExecutionFailureKind::Conflict
                        .at(ExecutionFailureContext::ReceiverVideoSlot)),
                );
                return;
            }
        }
        let opened = match &mut transport {
            ReceiveTransport::Sctp { binding, .. } => self
                .transport
                .install_fabric_data(pulsebeam_rtc::RtpDirection::Send, binding.parameters)
                .map(|installation| (false, Some(installation))),
            ReceiveTransport::Rtp(rtp) => rtp
                .install(
                    &mut self.transport,
                    self.client.slots.media(rtp.mid()).is_some(),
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
        self.native_receivers
            .sources
            .entry(*source.as_bytes())
            .or_insert(Source {
                lifetime,
                track: source_track,
            });
        self.native_receivers
            .source_refs
            .insert((*source.as_bytes(), reference));
        self.native_receivers.receivers.insert(
            reference,
            Receiver {
                source,
                source_room,
                lifetime,
                admission: Box::default(),
                direct: BTreeMap::new(),
                enabled: false,
                transport,
                video: policy.video,
                opened,
                installation,
                retiring: false,
                routes_retired: false,
                preparation: Some((work, policy)),
                storage_sequence: work.scope().sequence,
                deadline,
            },
        );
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
                .map(|config| config.id) else {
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
                    paused: None,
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
        events: &mut PipelineSinkRef<'_>,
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
        let ReceiveTransport::Sctp {
            channel, binding, ..
        } = &receiver.transport
        else {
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
        let (work, enabled, source, room, lifetime) = (
            *work,
            policy.enabled,
            receiver.source,
            receiver.source_room,
            receiver.lifetime,
        );
        if enabled && self.native_preparation_time(work).is_some() {
            events.set_owned_subscription(reference, room, source, lifetime, true);
        }
    }

    pub(in crate::participant) fn native_admission(
        &mut self,
        grant: &crate::fabric::subscriber::Subscriber,
    ) -> Option<&mut Admission> {
        let receiver = self
            .native_receivers
            .receivers
            .get_mut(&grant.target().receiver?)?;
        (receiver.source == grant.publication() && !receiver.retiring)
            .then_some(receiver.admission.as_mut())
    }

    pub(super) fn direct_native_rtp_output(
        &self,
        grant: &crate::fabric::subscriber::Subscriber,
        profile: pulsebeam_core::fabric::Profile,
    ) -> Option<(Mid, u32, pulsebeam_rtc::CodecProfile)> {
        let reference = grant.target().receiver?;
        let receiver = self.native_receivers.receivers.get(&reference)?;
        if self.native_callback_fenced(reference)
            || receiver.source != grant.publication()
            || !receiver.opened
            || !receiver.enabled
            || receiver.retiring
            || receiver.admission.stopped()
        {
            return None;
        }
        let ReceiveTransport::Rtp(rtp) = &receiver.transport else {
            return None;
        };
        self.transport
            .direct_rtp_output(rtp.mid(), rtp.ssrc().into(), profile)
    }

    pub(super) fn receive_channel_feedback(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        message: &[u8],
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
        grant: &crate::fabric::subscriber::Subscriber,
        source: &crate::fabric::Source,
    ) -> Option<pulsebeam_rtc::RtpDataChannel> {
        if source.profile() != pulsebeam_core::fabric::Profile::Opaque {
            return None;
        }
        self.ready_channel(grant, |expected| grant.matches_channel(source, expected))
    }

    pub(super) fn ready_channel(
        &self,
        grant: &crate::fabric::subscriber::Subscriber,
        accepts: impl FnOnce(Option<std::num::NonZeroU64>) -> bool,
    ) -> Option<pulsebeam_rtc::RtpDataChannel> {
        let reference = grant.target().receiver?;
        let receiver = self.native_receivers.receivers.get(&reference)?;
        let fabric = receiver.transport.data()?;
        if self.native_callback_fenced(reference)
            || receiver.source != grant.publication()
            || !receiver.opened
            || receiver.retiring
            || !accepts(fabric.incarnation)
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
            self.native_receivers.release_source(source, reference);
        }
        if let Err(code) = self.apply_native_receiver_gate(reference, true) {
            self.record_native_preparation(work, Err(code.into()), now);
            return true;
        }
        self.record_native_receiver_binding(reference);
        self.record_native_preparation(work, Ok(ResourceExecution::Receiver(execution)), now);
        true
    }

    fn paused_channel(
        &mut self,
        grant: &crate::fabric::subscriber::Subscriber,
    ) -> Option<&mut Option<PausedChannel>> {
        let receiver = self
            .native_receivers
            .receivers
            .get_mut(&grant.target().receiver?)?;
        let ReceiveTransport::Sctp { paused, .. } = &mut receiver.transport else {
            return None;
        };
        Some(paused)
    }

    pub(super) fn resume_channel(
        &mut self,
        grant: &crate::fabric::subscriber::Subscriber,
        writer: pulsebeam_rtc::RtpDataChannel,
        projection: &mut Box<pulsebeam_endpoint::client::egress::Projection>,
    ) -> bool {
        let Some(slot) = self.paused_channel(grant) else {
            return false;
        };
        let Some(paused) = slot.as_ref() else {
            return true;
        };
        if paused.writer != writer || !grant.belongs_to(&paused.owner) || !paused.owner.is_live() {
            return false;
        }
        if let Some(paused) = slot.take() {
            *projection = paused.projection;
        }
        true
    }

    pub(super) fn retire_paused_channel(&mut self, grant: &crate::fabric::subscriber::Subscriber) {
        if let Some(paused) = self
            .paused_channel(grant)
            .and_then(|slot| slot.take_if(|p| p.owner.same_grant(grant)))
        {
            self.fence_direct_data_writer(grant, paused.writer);
        }
    }

    pub(super) fn release_channel_supply(
        &mut self,
        grant: &crate::fabric::subscriber::Subscriber,
        writer: pulsebeam_rtc::RtpDataChannel,
        projection: Box<pulsebeam_endpoint::client::egress::Projection>,
    ) {
        // A new supply gets a new Match, but the SCTP stream and client
        // sequence space belong to the continuing controller grant.
        if let Some(owner) = grant.import_owner().filter(|owner| owner.is_live())
            && let Some(slot) = self.paused_channel(grant)
            && slot.is_none()
        {
            *slot = Some(PausedChannel {
                owner: owner.clone(),
                writer,
                projection,
            });
            return;
        }
        self.fence_direct_data_writer(grant, writer);
    }

    fn fence_direct_data_writer(
        &mut self,
        grant: &crate::fabric::subscriber::Subscriber,
        writer: pulsebeam_rtc::RtpDataChannel,
    ) {
        let Some(reference) = grant.target().receiver else {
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
            // Waiting would make the client discard the installed channel's
            // receive state. Its first replacement packet can beat a later
            // Live observation on the independent control stream.
            || matches!(&receiver.transport, ReceiveTransport::Sctp { paused: Some(channel), .. }
                if channel.owner.is_live() && grant.belongs_to(&channel.owner))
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
            && (authority.source().emission().selects_dd_encoding()
                || self.whole_video_allowed(reference))
    }

    pub(super) fn whole_video_allowed(&self, reference: u64) -> bool {
        let Some(receiver) = self.native_receivers.receivers.get(&reference) else {
            return false;
        };
        let Some(ceiling) = receiver.video.and_then(|policy| policy.height_ceiling) else {
            return true;
        };
        // A new VLA can invalidate the selected encoding between allocation and submission.
        let output = receiver.transport.output();
        let Some((encoding, _)) = self
            .downstream
            .video
            .selected_source(output, receiver.source)
        else {
            return false;
        };
        self.native_receivers
            .video_source(output, receiver.source)
            .and_then(Track::as_video)
            .and_then(|video| video.whole_height(encoding))
            .is_some_and(|height| height <= ceiling)
    }

    pub(crate) fn observe_import_structure(
        &self,
        publication: PublicationKey,
        facts: crate::rtp::monitor::StreamFacts,
    ) {
        if let Some(source) = self.native_receivers.sources.get(publication.as_bytes())
            && let Some(video) = source.track.as_video()
        {
            video.observe_import_structure(facts);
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

    #[cfg(test)]
    pub(super) fn local_rtp_receiver(&self, reference: u64) -> Option<PublicationLifetime> {
        let receiver = self.native_receivers.receivers.get(&reference)?;
        if self.native_receivers.receiver_ready(receiver)
            && matches!(receiver.transport, ReceiveTransport::Rtp(_))
        {
            Some(receiver.lifetime)
        } else {
            None
        }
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
            if !active && !self.transport.discard_rtp(rtp.mid()) {
                return Err(ExecutionFailureKind::Internal);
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
        events: &mut PipelineSinkRef<'_>,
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
        else {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Retired.into()));
            return;
        };
        if policy.decode_target().is_some() && !source.track.described() {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Unsupported.into()));
            return;
        }
        let enabled = policy.enabled;
        let ready = enabled && receiver.direct.values().any(crate::fabric::Match::is_live);
        let execution = receiver.execution(enabled, ready);
        let Some(now) = self.finish_native_preparation(work) else {
            return;
        };
        if let Some(mid) = discard
            && !self.transport.discard_rtp(mid)
        {
            self.record_native_preparation(work, Err(ExecutionFailureKind::Internal.into()), now);
            return;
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
        events.set_owned_subscription(
            reference,
            receiver.source_room,
            receiver.source,
            receiver.lifetime,
            enabled,
        );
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
        events: &mut PipelineSinkRef<'_>,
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
            || self.client.reason().is_some()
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
}
