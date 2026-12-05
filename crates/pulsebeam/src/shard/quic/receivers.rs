use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use std::time::Duration;

use pulsebeam_agent_quic::{
    data_bindings::{
        BindingId, Bindings, DataBinding, FabricBinding, FabricOffer, InstallError, PayloadBinding,
        rtp_profile,
    },
    records::RtcpSenderReport,
    transport::{
        DatagramAdmission,
        framing::{SendError, SendProgress, Sender},
    },
};
use pulsebeam_core::{
    dd::{evidence::DecodeTarget, output},
    fabric::{
        ExtensionKind, MAJOR, Profile,
        packet::{Agreement, MAX_PACKET_BYTES},
    },
};
use pulsebeam_proto::{
    data_control::SubscriberBinding,
    data_endpoint::Delivery,
    state::{DataV1CaptureClock, QuicVideoDd, TrackKind, validation::QuicRtpBinding},
};
use pulsebeam_runtime::time::Instant;

use super::{
    ApplicationOutput, Fact, Feedback, FeedbackOffer, Installed, OutputAuthority, OutputResource,
    ResourceGeneration, ShardEvent,
};
use crate::{
    control::native::{Preparation, ReceiveTransport, ReceiverPreparation, ResourceExecution},
    entity::ProjectRoomKey,
    native_quic::fabric::ReaderGrant,
    participant::{
        data_fabric::project_record,
        media_authority::MediaAuthority,
        policy::{
            ExecutionFailure, ExecutionFailureKind, ReceiverBinding, ReceiverExecution,
            ResourceObservation,
        },
    },
    route::fabric::local::{
        DataWrite, Emission, OutputEvidence, OwnedPacket, OwnedRtpOffer, PacketView, RepairRequest,
    },
    rtp::fabric_egress::timeline,
    shard::{
        core::{QuicDataReceipt, QuicRead, ShardCore},
        participants::{ParticipantHandle, QuicFabricChanges},
        router::{FabricLocalBranch, FabricRtpReceipt},
    },
    track::Track,
};

const MAX_SUBSCRIBERS: usize = 64;
const RECEIVER_OUTPUT_BUDGET: usize = 16;

pub(super) struct Subscribers {
    bindings: Bindings<PayloadBinding, u64>,
    owned: BTreeMap<u64, Subscriber>,
    by_branch: BTreeMap<FabricLocalBranch, u64>,
    changes: Vec<ReceiverChange>,
}

pub(super) struct RefreshGrant {
    pub ssrc: NonZeroU32,
    pub branch: FabricLocalBranch,
    pub generation: MediaAuthority,
}

pub(super) enum ReceiverRetirement {
    Stale,
    Removed,
}

struct Subscriber {
    owned: u64,
    binding: PayloadBinding,
    source_room: ProjectRoomKey,
    target: Option<DecodeTarget>,
    payload: SubscriberPayload,
    emission: Emission,
    reader: Option<ReaderGrant>,
    execution: ReceiverExecution,
    sequence: u64,
    wire_generation: ResourceGeneration,
    reset: bool,
    deferred: Option<DeferredReceiver>,
}

impl Subscriber {
    fn branch(&self) -> Option<FabricLocalBranch> {
        self.reader.as_ref().map(|reader| reader.branch)
    }

    fn withdraw_branch(
        &mut self,
        by_branch: &mut BTreeMap<FabricLocalBranch, u64>,
        receiver: Option<ParticipantHandle>,
        core: &mut ShardCore,
    ) {
        self.wire_generation.fence();
        self.reset = true;
        self.deferred = None;
        if let Some(grant) = self.reader.take() {
            by_branch.remove(&grant.branch);
            if let Some(receiver) = receiver {
                core.retire_quic_receiver_branch(grant.branch, receiver);
            }
        }
        self.execution.ready = false;
    }

    fn reconcile_branch(
        &mut self,
        reference: u64,
        by_branch: &mut BTreeMap<FabricLocalBranch, u64>,
        receiver: ParticipantHandle,
        core: &mut ShardCore,
    ) {
        if let Some(branch) = self.branch() {
            if self.execution.enabled && core.quic_rtp_branch_live(branch, receiver) {
                return;
            }
            self.withdraw_branch(by_branch, Some(receiver), core);
        }
        if !self.execution.enabled {
            return;
        }
        let branch = match (&self.payload, self.binding) {
            (SubscriberPayload::Data { endpoint, .. }, PayloadBinding::Data(binding)) => core
                .install_quic_data_branch(
                    receiver,
                    self.execution.source,
                    *endpoint,
                    (binding.format.delivery() == Delivery::Reliable)
                        .then_some((reference, self.owned)),
                    self.emission,
                ),
            (SubscriberPayload::Rtp(_), PayloadBinding::Rtp { .. }) => core
                .install_quic_rtp_branch(
                    receiver,
                    self.execution.source,
                    self.emission,
                    self.target,
                ),
            _ => None,
        };
        if let Some(branch) = branch
            && let std::collections::btree_map::Entry::Vacant(entry) = by_branch.entry(branch)
        {
            let Some(grant) = core.register_quic_fabric_reader(receiver, branch) else {
                core.retire_quic_receiver_branch(branch, receiver);
                return;
            };
            entry.insert(reference);
            self.reader = Some(grant);
            self.wire_generation = ResourceGeneration::default();
            if matches!(&self.payload, SubscriberPayload::Rtp(media)
                if media.profile == Profile::H264 || self.target.is_some() || media.await_whole_entry)
            {
                core.request_quic_receiver_refresh(receiver, branch);
            }
            self.execution.ready = true;
        }
    }
}

enum SubscriberPayload {
    Data { endpoint: SubscriberBinding },
    Rtp(RtpBinding),
}

struct RtpBinding {
    profile: Profile,
    ssrc: NonZeroU32,
    requires_source_dd: bool,
    await_whole_entry: bool,
}

enum Projector {
    Data {
        capture_clock: Option<DataV1CaptureClock>,
        wire: Box<FramedOutput<()>>,
    },
    Rtp(Box<RtpOutput>),
}

pub(crate) struct ReceiverChange(Change);

enum Change {
    Install(u64, NonZeroU16, Projector),
    Reset {
        reference: u64,
        await_whole_entry: bool,
    },
    Invalidate {
        reference: u64,
        offer: DeferredReceiver,
    },
    Remove(u64),
}

#[derive(Clone, Copy)]
pub(super) struct DeferredReceiver {
    key: OutputKey,
    expires: Instant,
}

struct RtpOutput {
    profile: Profile,
    ssrc: NonZeroU32,
    wire: FramedOutput<RtpCommit>,
    dd: output::OutputMapper<FabricLocalBranch>,
    dd_reset: Option<(FabricLocalBranch, u64)>,
    requires_source_dd: bool,
    await_whole_entry: bool,
    timeline: timeline::Timeline<FabricLocalBranch>,
    admitted: Option<u64>,
    last_branch: Option<FabricLocalBranch>,
    packets: u32,
    octets: u32,
    pending_report: Option<(Instant, RtcpSenderReport, OutputAuthority)>,
    last_report: Option<Instant>,
}

struct RtpCommit {
    projected: timeline::Projected,
    timeline: timeline::Timeline<FabricLocalBranch>,
    dd: Option<output::Prepared<FabricLocalBranch>>,
    sender_ntp: Option<u64>,
    payload_bytes: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RtpEvidenceKey {
    sequence: u64,
    mode: output::Mode,
    entry: bool,
    reset: Option<u64>,
    dd: Option<(u64, u64, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct OutputKey {
    authority: OutputAuthority,
    branch: FabricLocalBranch,
    position: u64,
    repair: Option<RepairRequest>,
    rtp: Option<RtpEvidenceKey>,
}

struct FramedOutput<T> {
    agreement: Agreement,
    sender: Sender,
    pending: Option<(OutputKey, T)>,
}

enum OutputError {
    Deferred { runnable: bool },
    Rejected,
    Cutoff,
}

pub(crate) struct ReceiverWrite {
    authority: OutputAuthority,
    read: ReceiverRead,
    result: Option<ReceiverResult>,
}

impl ReceiverWrite {
    pub(crate) fn authority(&self) -> OutputAuthority {
        self.authority
    }
}

struct ReceiverResult {
    at: Instant,
    result: Result<(), OutputError>,
    deferred: Option<DeferredReceiver>,
}

#[allow(
    clippy::large_enum_variant,
    reason = "keep owned RTP offers and receipts inline rather than allocating per packet"
)]
enum ReceiverRead {
    Rtp {
        read: QuicRead<FabricRtpReceipt>,
        sequence: u64,
        offer: Option<OwnedRtpOffer>,
    },
    Data {
        read: QuicRead<QuicDataReceipt>,
        offer: Option<DataImage>,
    },
}

struct DataImage {
    sequence: u64,
    packet: OwnedPacket,
    repair: Option<RepairRequest>,
    expires: Instant,
}

impl<T> FramedOutput<T> {
    fn data(peer: FabricOffer, binding: DataBinding) -> Result<(Self, Emission), ExecutionFailure> {
        let wire = FabricOffer::CURRENT
            .with_data_record_dd()
            .bind_data(peer, binding.record_dd)
            .map_err(|_| ExecutionFailureKind::Unsupported)?;
        Self::with_binding(wire, binding.id)
    }

    fn with_reception(
        peer: FabricOffer,
        profile: Profile,
        binding: NonZeroU16,
        reception: Option<QuicVideoDd>,
    ) -> Result<(Self, Emission), ExecutionFailure> {
        let wire = FabricOffer::CURRENT
            .bind_rtp_receiver(peer, profile, reception)
            .map_err(|_| ExecutionFailureKind::Unsupported)?;
        Self::with_binding(wire, binding)
    }

    fn with_binding(
        wire: FabricBinding,
        binding: NonZeroU16,
    ) -> Result<(Self, Emission), ExecutionFailure> {
        let emission = Emission::from_wire_profile(
            wire.agreement.profile() as u8,
            wire.agreement.extension_mask(),
            MAJOR,
            wire.agreement.revision(),
        )
        .ok_or(ExecutionFailureKind::Invalid)?;
        Ok((
            Self {
                agreement: wire.agreement,
                sender: Sender::new(wire.framing, binding),
                pending: None,
            },
            emission,
        ))
    }

    fn discard(&mut self) {
        self.pending = None;
        self.sender.discard_pending();
    }

    fn stage(
        &mut self,
        key: OutputKey,
        now: Instant,
        prepare: impl FnOnce(Agreement, &mut [u8]) -> Option<(usize, T)>,
    ) -> Result<(), OutputError> {
        if let Some((previous, _)) = &self.pending
            && *previous != key
        {
            if previous.authority != key.authority
                && previous.branch == key.branch
                && previous.position == key.position
            {
                // The same staged packet may already have slices in quiche
                // and at the peer. Do not reframe it under a new grant.
                return Err(OutputError::Cutoff);
            }
            self.discard();
        }
        if self.pending.is_none() {
            let mut bytes = [0; MAX_PACKET_BYTES];
            let (len, commit) = prepare(self.agreement, &mut bytes).ok_or(OutputError::Rejected)?;
            let bytes = bytes.get(..len).ok_or(OutputError::Rejected)?;
            self.sender
                .start(now.into_std(), Box::from(bytes))
                .map_err(|_| OutputError::Rejected)?;
            self.pending = Some((key, commit));
        }
        Ok(())
    }

    fn admit(
        &mut self,
        authority: OutputAuthority,
        offer: impl FnOnce(&mut Sender, OutputAuthority) -> Result<SendProgress, SendError>,
    ) -> Result<(), OutputError> {
        match offer(&mut self.sender, authority) {
            Ok(SendProgress::Admitted) => Ok(()),
            Ok(SendProgress::Partial) => Err(OutputError::Deferred { runnable: true }),
            Ok(SendProgress::Deferred(reason)) => Err(OutputError::Deferred {
                runnable: reason == DatagramAdmission::ControlTurn,
            }),
            Ok(SendProgress::Idle) | Err(_) => Err(OutputError::Rejected),
        }
    }

    fn commit(&mut self, key: OutputKey) -> Result<T, OutputError> {
        if self
            .pending
            .as_ref()
            .is_some_and(|(pending, _)| *pending == key)
        {
            return self
                .pending
                .take()
                .map(|(_, commit)| commit)
                .ok_or(OutputError::Rejected);
        }
        Err(OutputError::Rejected)
    }
}

impl RtpOutput {
    fn stage(
        &mut self,
        (branch, authority): (FabricLocalBranch, OutputAuthority),
        now: Instant,
        packet: PacketView<'_>,
        sequence: u64,
        evidence: OutputEvidence,
    ) -> Result<(), OutputError> {
        if let Some(fence) = evidence.reset_after
            && self.dd_reset != Some((branch, fence))
        {
            self.wire.discard();
            self.dd.lose_context();
            self.dd_reset = Some((branch, fence));
        }
        if self.await_whole_entry
            && evidence.mode == output::Mode::Whole
            && !evidence.dd.as_ref().is_some_and(|(_, q)| {
                let dd = &q.descriptor;
                dd.start_of_frame
                    && dd.attached_structure.is_some()
                    && dd.frame_dependencies.frame_diffs.is_empty()
            })
        {
            return Err(OutputError::Rejected);
        }
        let position = evidence.output_position;
        let key = OutputKey {
            authority,
            branch,
            position,
            repair: None,
            rtp: Some(RtpEvidenceKey {
                sequence,
                mode: evidence.mode,
                entry: evidence.entry,
                reset: evidence.reset_after,
                dd: evidence
                    .dd
                    .as_ref()
                    .map(|(frame, q)| (*frame, q.structure_sequence, q.active_targets)),
            }),
        };
        let payload_bytes = u32::try_from(packet.payload().len()).unwrap_or(0);
        self.wire.stage(key, now, |agreement, bytes| {
            let header = packet.header();
            if header.profile != self.profile {
                return None;
            }
            let (projected, next) = self
                .timeline
                .prepare(
                    branch,
                    timeline::Input {
                        sequence: position,
                        timestamp: header.timestamp,
                    },
                    now.into_std(),
                    timeline::Transmitted {
                        primary: self.admitted,
                        sender_report: None,
                    },
                    self.last_branch.is_some_and(|previous| previous != branch),
                )
                .ok()?;
            let [.., a, b, c, d] = projected.sequence.to_be_bytes();
            let wire_sequence = u32::from_be_bytes([a, b, c, d]);
            let packet = packet.with_receiver_media_position(
                wire_sequence,
                projected.timestamp,
                evidence.marker,
            );
            let kind = ExtensionKind::DependencyDescriptor;
            let (len, dd) =
                if header.profile.is_video() && agreement.extension_mask() & kind.bit() != 0 {
                    let proposal = self
                        .dd
                        .prepare(
                            now.into_std(),
                            output::Retention::SenderLifetime,
                            output::Packet {
                                source: branch,
                                output_sequence: projected.sequence,
                                mode: evidence.mode,
                                entry: evidence.entry,
                                dd: evidence.dd.as_ref().map(|(frame, qualified)| {
                                    output::Evidence {
                                        frame: *frame,
                                        qualified,
                                    }
                                }),
                            },
                        )
                        .ok()?;
                    let mapped_dd = proposal.descriptor();
                    if self.requires_source_dd && mapped_dd.is_none() {
                        return None;
                    }
                    (
                        agreement.write_mapped_dd(&packet, mapped_dd, bytes).ok()?,
                        Some(proposal),
                    )
                } else if evidence.mode == output::Mode::Whole && !self.requires_source_dd {
                    (agreement.write(&packet, bytes).ok()?, None)
                } else {
                    return None;
                };
            Some((
                len,
                RtpCommit {
                    projected,
                    timeline: next,
                    dd,
                    sender_ntp: evidence.sender_ntp,
                    payload_bytes,
                },
            ))
        })
    }

    fn commit(&mut self, key: OutputKey, now: Instant) -> Result<(), OutputError> {
        let (branch, authority) = (key.branch, key.authority);
        let RtpCommit {
            projected,
            timeline: next,
            dd,
            sender_ntp,
            payload_bytes,
        } = self.wire.commit(key)?;
        if let Some(dd) = dd {
            self.dd.commit(dd).map_err(|_| OutputError::Rejected)?;
        }
        self.await_whole_entry = false;
        self.timeline = next;
        if self.last_branch != Some(branch) {
            self.pending_report = None;
            self.last_report = None;
        }
        self.last_branch = Some(branch);
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(payload_bytes);
        if let Some(ntp) = sender_ntp
            && self
                .last_report
                .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(1))
        {
            self.pending_report = Some((
                now,
                RtcpSenderReport {
                    ssrc: self.ssrc,
                    ntp,
                    rtp_timestamp: projected.timestamp,
                    packets: self.packets,
                    octets: self.octets,
                },
                authority,
            ));
        }
        self.admitted = Some(
            self.admitted
                .map_or(projected.sequence, |high| high.max(projected.sequence)),
        );
        Ok(())
    }

    fn stage_report(
        &mut self,
        binding: NonZeroU16,
        now: Instant,
        current: OutputAuthority,
    ) -> Option<FeedbackOffer> {
        let (sampled, report, authority) = self.pending_report?;
        let deadline = sampled
            .checked_add(Duration::from_secs(1))
            .unwrap_or(sampled);
        if authority != current || now >= deadline {
            self.pending_report = None;
            return None;
        }
        Some(FeedbackOffer {
            binding,
            authority,
            body: Feedback::SenderReport(report),
            deadline,
        })
    }
}

#[derive(Default)]
pub(crate) struct ResidentEgress {
    installed: BTreeMap<u64, (NonZeroU16, Projector)>,
    reports: BTreeSet<u64>,
}

impl ResidentEgress {
    pub(crate) fn apply(&mut self, change: ReceiverChange) {
        match change.0 {
            Change::Install(reference, binding, projector) => {
                self.installed.insert(reference, (binding, projector));
            }
            Change::Remove(reference) => {
                self.reports.remove(&reference);
                self.installed.remove(&reference);
            }
            Change::Reset {
                reference,
                await_whole_entry,
            } => {
                self.reports.remove(&reference);
                match self.installed.get_mut(&reference) {
                    Some((_, Projector::Data { wire, .. })) => wire.discard(),
                    Some((_, Projector::Rtp(output))) => {
                        output.wire.discard();
                        output.dd.lose_context();
                        output.pending_report = None;
                        output.await_whole_entry |= await_whole_entry;
                    }
                    None => {}
                }
            }
            Change::Invalidate { reference, offer } => match self.installed.get_mut(&reference) {
                Some((_, Projector::Data { wire, .. }))
                    if wire
                        .pending
                        .as_ref()
                        .is_some_and(|(key, _)| *key == offer.key) =>
                {
                    wire.discard();
                }
                Some((_, Projector::Rtp(output)))
                    if output
                        .wire
                        .pending
                        .as_ref()
                        .is_some_and(|(key, _)| *key == offer.key) =>
                {
                    output.wire.discard();
                    if offer.filtered() {
                        output.dd.lose_context();
                    }
                }
                _ => {}
            },
        }
    }

    pub(crate) fn report_authorities(&self, mut visit: impl FnMut(OutputAuthority)) {
        for reference in &self.reports {
            if let Some((_, Projector::Rtp(output))) = self.installed.get(reference)
                && let Some((_, _, tag)) = output.pending_report
            {
                visit(tag);
            }
        }
    }

    pub(crate) fn poll_report(
        &mut self,
        now: Instant,
        mut offer: impl FnMut(FeedbackOffer) -> Result<(), DatagramAdmission>,
    ) -> bool {
        while let Some(&reference) = self.reports.first() {
            let Some((binding, Projector::Rtp(output))) = self.installed.get_mut(&reference) else {
                self.reports.remove(&reference);
                continue;
            };
            let Some((_, _, authority)) = output.pending_report else {
                self.reports.remove(&reference);
                continue;
            };
            let Some(report) = output.stage_report(*binding, now, authority) else {
                self.reports.remove(&reference);
                continue;
            };
            match offer(report) {
                Err(DatagramAdmission::ControlTurn) => return true,
                Err(DatagramAdmission::Full) => return false,
                result => {
                    if result.is_ok() {
                        output.last_report = Some(now);
                    }
                    output.pending_report = None;
                    self.reports.remove(&reference);
                    if result.is_ok() {
                        return false;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn admit(
        &mut self,
        write: &mut ReceiverWrite,
        now: Instant,
        send: impl FnOnce(&mut Sender, OutputAuthority) -> Result<SendProgress, SendError>,
    ) -> bool {
        let tag = write.authority;
        let OutputResource::Subscriber {
            reference, branch, ..
        } = tag.resource
        else {
            return false;
        };
        let Some((_, output)) = self.installed.get_mut(&reference) else {
            return false;
        };
        let mut deferred = None;
        let result = match (&mut write.read, output) {
            (
                ReceiverRead::Rtp {
                    read,
                    sequence,
                    offer,
                },
                Projector::Rtp(output),
            ) if read.is_live(now) => {
                let Some(OwnedRtpOffer {
                    packet,
                    evidence,
                    expires,
                }) = offer.take()
                else {
                    return false;
                };
                let result = packet
                    .arrival_view(packet.remaining_hops())
                    .ok_or(OutputError::Rejected)
                    .and_then(|packet| {
                        output.stage((branch, tag), now, packet, *sequence, evidence)
                    })
                    .and_then(|()| output.wire.admit(tag, send));
                match result {
                    Ok(()) => {
                        let result = output
                            .wire
                            .pending
                            .as_ref()
                            .map(|(key, _)| *key)
                            .ok_or(OutputError::Rejected)
                            .and_then(|key| output.commit(key, now));
                        if result.is_ok() && output.pending_report.is_some() {
                            self.reports.insert(reference);
                        }
                        result
                    }
                    Err(OutputError::Deferred { .. }) => {
                        deferred = output
                            .wire
                            .pending
                            .as_ref()
                            .map(|(key, _)| DeferredReceiver { key: *key, expires });
                        result
                    }
                    Err(_) => {
                        output.wire.discard();
                        output.dd.lose_context();
                        result
                    }
                }
            }
            (
                ReceiverRead::Data {
                    read,
                    offer: Some(image),
                },
                Projector::Data {
                    capture_clock,
                    wire,
                },
            ) if read.is_live(now) => {
                let clock =
                    capture_clock
                        .as_ref()
                        .map(|clock| pulsebeam_proto::data_record::Clock {
                            id: &clock.id,
                            epoch: clock.epoch,
                        });
                let key = OutputKey {
                    authority: tag,
                    branch,
                    position: image.sequence,
                    repair: image.repair,
                    rtp: None,
                };
                let result = wire
                    .stage(key, now, |agreement, bytes| {
                        let packet = image.packet.arrival_view(image.packet.remaining_hops())?;
                        project_record(&packet, clock, image.repair.map(|repair| repair.fragment))
                            .ok()?;
                        Some((agreement.write(&packet, bytes).ok()?, ()))
                    })
                    .and_then(|()| wire.admit(tag, send));
                match result {
                    Ok(()) => wire.commit(key),
                    Err(OutputError::Deferred { .. }) => {
                        deferred = Some(DeferredReceiver {
                            key,
                            expires: image.expires,
                        });
                        result
                    }
                    Err(_) => {
                        wire.discard();
                        result
                    }
                }
            }
            _ => Err(OutputError::Rejected),
        };
        let cutoff = matches!(result, Err(OutputError::Cutoff));
        write.result = Some(ReceiverResult {
            at: now,
            result,
            deferred,
        });
        cutoff
    }
}

impl DeferredReceiver {
    fn filtered(self) -> bool {
        self.key
            .rtp
            .is_some_and(|key| matches!(key.mode, output::Mode::Filtered(_)))
    }
}

impl Default for Subscribers {
    fn default() -> Self {
        Self {
            bindings: Bindings::new(MAX_SUBSCRIBERS),
            owned: BTreeMap::new(),
            by_branch: BTreeMap::new(),
            changes: Vec::new(),
        }
    }
}

impl Installed {
    pub(super) fn receiver_sequence(&self, owned: u64) -> Option<u64> {
        self.subscribers
            .owned
            .get(&owned)
            .map(|subscriber| subscriber.sequence)
    }

    pub(super) fn prepare_receiver(
        &mut self,
        work: Preparation,
        plan: ReceiverPreparation,
        core: &mut ShardCore,
        events: &mut VecDeque<ShardEvent>,
    ) -> Result<ResourceExecution, ExecutionFailure> {
        let reference = work.reference;
        let sequence = work.scope().sequence;
        match plan {
            ReceiverPreparation::Ready(plan) => {
                let peer = self.peer_fabric.ok_or(ExecutionFailureKind::Retired)?;
                let (binding, payload, projector, emission) = match plan.transport {
                    ReceiveTransport::QuicData(fabric) => {
                        let binding = DataBinding::from_parameters(fabric.parameters)
                            .ok_or(ExecutionFailureKind::Invalid)?;
                        let (wire, emission) = FramedOutput::data(peer, binding)?;
                        (
                            PayloadBinding::Data(binding),
                            SubscriberPayload::Data {
                                endpoint: fabric.endpoint,
                            },
                            Projector::Data {
                                capture_clock: fabric.capture_clock,
                                wire: Box::new(wire),
                            },
                            emission,
                        )
                    }
                    ReceiveTransport::QuicRtp(parameters) => {
                        let (kind, guarantees_dd) = match &plan.source {
                            Track::Audio(_) => (TrackKind::Audio, false),
                            Track::Video(video) => (TrackKind::Video, video.guarantees_video_dd),
                            _ => return Err(ExecutionFailureKind::Unsupported.into()),
                        };
                        let binding = QuicRtpBinding::compile(&parameters, kind)
                            .map_err(|_| ExecutionFailureKind::Invalid)?;
                        binding
                            .validate_video_dd_direction(false)
                            .map_err(|_| ExecutionFailureKind::Invalid)?;
                        if !guarantees_dd
                            && (binding.video_dd() == Some(QuicVideoDd::Require)
                                || plan.policy.decode_target.is_some())
                        {
                            return Err(ExecutionFailureKind::Unsupported.into());
                        }
                        let profile = rtp_profile(&binding.format().mime_type)
                            .ok_or(ExecutionFailureKind::Unsupported)?;
                        let [.., a, b, c, d, e, f] = *self.connection.as_bytes();
                        let timeline = timeline::Timeline::new(
                            u16::from_be_bytes([a, b]),
                            u32::from_be_bytes([c, d, e, f]),
                            binding.format().clock_rate,
                            64,
                        )
                        .ok_or(ExecutionFailureKind::Invalid)?;
                        let binding_id = binding.id();
                        let (wire, emission) = FramedOutput::with_reception(
                            peer,
                            profile,
                            binding_id,
                            binding.video_dd(),
                        )?;
                        if guarantees_dd && !emission.carries_video_dd() {
                            return Err(ExecutionFailureKind::Unsupported.into());
                        }
                        (
                            PayloadBinding::from(binding),
                            SubscriberPayload::Rtp(RtpBinding {
                                profile,
                                ssrc: binding.ssrc(),
                                requires_source_dd: guarantees_dd,
                                await_whole_entry: false,
                            }),
                            Projector::Rtp(Box::new(RtpOutput {
                                profile,
                                ssrc: binding.ssrc(),
                                wire,
                                dd: output::OutputMapper::new(u16::from_be_bytes([a, b])),
                                dd_reset: None,
                                requires_source_dd: guarantees_dd,
                                await_whole_entry: false,
                                timeline,
                                admitted: None,
                                last_branch: None,
                                packets: 0,
                                octets: 0,
                                pending_report: None,
                                last_report: None,
                            })),
                            emission,
                        )
                    }
                    _ => return Err(ExecutionFailureKind::Unsupported.into()),
                };
                if self.subscribers.owned.contains_key(&reference) {
                    return Err(ExecutionFailureKind::Conflict.into());
                }
                self.subscribers
                    .bindings
                    .install(binding, reference)
                    .map_err(|error| match error {
                        InstallError::Capacity => ExecutionFailureKind::Capacity,
                        InstallError::Reused => ExecutionFailureKind::Conflict,
                    })?;
                let execution = ReceiverExecution {
                    source: plan.source.id(),
                    enabled: plan.policy.enabled,
                    ready: false,
                    failed: false,
                };
                self.subscribers.owned.insert(
                    reference,
                    Subscriber {
                        owned: work.owned(),
                        binding,
                        source_room: plan.source_room,
                        target: plan.policy.decode_target,
                        payload,
                        emission,
                        reader: None,
                        execution,
                        sequence,
                        wire_generation: ResourceGeneration::default(),
                        reset: false,
                        deferred: None,
                    },
                );
                self.subscribers
                    .changes
                    .push(ReceiverChange(Change::Install(
                        reference,
                        binding.binding_id(),
                        projector,
                    )));
                if !self
                    .handoff
                    .fact(Fact::Resource(ResourceObservation::ReceiverBinding {
                        binding: reference,
                        state: Some(ReceiverBinding {
                            available: true,
                            rtp: None,
                        }),
                    }))
                {
                    self.failed = true;
                    return Err(ExecutionFailureKind::Retired.into());
                }
            }
            ReceiverPreparation::Policy(policy) => {
                let subscriber = self
                    .subscribers
                    .owned
                    .get_mut(&reference)
                    .ok_or(ExecutionFailureKind::Retired)?;
                if subscriber.sequence >= sequence {
                    return Err(ExecutionFailureKind::Conflict.into());
                }
                let target_changed = subscriber.target != policy.decode_target;
                if policy.decode_target.is_some()
                    && !matches!(&subscriber.payload, SubscriberPayload::Rtp(output) if output.requires_source_dd)
                {
                    return Err(ExecutionFailureKind::Unsupported.into());
                }
                let leaving_filtered =
                    subscriber.target.is_some() && policy.decode_target.is_none();
                subscriber.target = policy.decode_target;
                subscriber.sequence = sequence;
                subscriber.wire_generation = ResourceGeneration::default();
                subscriber.execution.enabled = policy.enabled;
                if !policy.enabled || target_changed {
                    if let SubscriberPayload::Rtp(output) = &mut subscriber.payload {
                        output.await_whole_entry |= leaving_filtered;
                    }
                    let receiver = core.quic_owner_handle(self.transport);
                    let had_branch = subscriber.branch().is_some();
                    subscriber.withdraw_branch(&mut self.subscribers.by_branch, receiver, core);
                    if had_branch && let Some(receiver) = receiver {
                        core.quic_receiver_interest_changed(receiver, subscriber.execution.source);
                    }
                }
            }
            ReceiverPreparation::Waiting(_) => return Err(ExecutionFailureKind::Unsupported.into()),
        }
        let subscriber = self
            .subscribers
            .owned
            .get_mut(&reference)
            .ok_or(ExecutionFailureKind::Internal)?;
        if let Some(receiver) = core.quic_owner_handle(self.transport) {
            subscriber.reconcile_branch(reference, &mut self.subscribers.by_branch, receiver, core);
        }
        events.push_back(ShardEvent::OwnedSubscriptionSet {
            connection_id: self.connection,
            request: crate::control::topology::OwnedSubscription {
                source_room: subscriber.source_room,
                subscriber: self.participant,
                reference,
                track: subscriber.execution.source,
                enabled: subscriber.execution.enabled,
            },
        });
        Ok(ResourceExecution::Receiver(subscriber.execution))
    }

    pub(super) fn retire_receiver(
        &mut self,
        scope: crate::participant::policy::ExecutionScope,
        core: &mut ShardCore,
        events: &mut VecDeque<ShardEvent>,
    ) -> Option<ReceiverRetirement> {
        let subscriber = self.subscribers.owned.get(&scope.binding)?;
        if subscriber.sequence > scope.sequence {
            return Some(ReceiverRetirement::Stale);
        }
        let subscriber = self.subscribers.owned.remove(&scope.binding)?;
        self.subscribers.bindings.retire(subscriber.binding);
        self.subscribers
            .changes
            .push(ReceiverChange(Change::Remove(scope.binding)));
        if let Some(branch) = subscriber.branch() {
            self.subscribers.by_branch.remove(&branch);
            if let Some(receiver) = core.quic_owner_handle(self.transport) {
                core.retire_quic_receiver_branch(branch, receiver);
                core.quic_receiver_interest_changed(receiver, subscriber.execution.source);
            }
        }
        events.push_back(ShardEvent::OwnedSubscriptionRemoved {
            source_room: subscriber.source_room,
            subscriber: self.participant,
            connection_id: self.connection,
            reference: scope.binding,
        });
        Some(ReceiverRetirement::Removed)
    }

    pub(super) fn retire_receivers(&self, core: &mut ShardCore) {
        if let Some(receiver) = core.quic_owner_handle(self.transport) {
            for branch in self
                .subscribers
                .owned
                .values()
                .filter_map(Subscriber::branch)
            {
                core.retire_quic_receiver_branch(branch, receiver);
            }
        }
    }

    pub(super) fn take_receiver_changes(&mut self, lifecycle_changed: bool) -> Vec<ReceiverChange> {
        let mut changes = std::mem::take(&mut self.subscribers.changes);
        if lifecycle_changed {
            for (&reference, subscriber) in &mut self.subscribers.owned {
                if std::mem::take(&mut subscriber.reset) {
                    let await_whole_entry = matches!(&subscriber.payload, SubscriberPayload::Rtp(media) if media.await_whole_entry);
                    changes.push(ReceiverChange(Change::Reset {
                        reference,
                        await_whole_entry,
                    }));
                }
            }
        }
        changes
    }

    pub(super) fn receiver_refresh_grants(&self) -> BTreeMap<NonZeroU16, RefreshGrant> {
        self.subscribers
            .owned
            .values()
            .filter_map(|subscriber| {
                let SubscriberPayload::Rtp(output) = &subscriber.payload else {
                    return None;
                };
                if !subscriber.execution.enabled || output.profile != Profile::H264 {
                    return None;
                }
                Some((
                    subscriber.binding.binding_id(),
                    RefreshGrant {
                        ssrc: output.ssrc,
                        branch: subscriber.branch()?,
                        generation: subscriber.wire_generation.authority.clone(),
                    },
                ))
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn subscriber_output_live(
        &self,
        reference: u64,
        sequence: u64,
        branch: FabricLocalBranch,
    ) -> bool {
        self.subscriber_wire_authority(branch, Some((reference, sequence)))
            .is_some()
    }

    pub(super) fn subscriber_wire_authority(
        &self,
        branch: FabricLocalBranch,
        expected: Option<(u64, u64)>,
    ) -> Option<&crate::participant::media_authority::MediaAuthority> {
        let &reference = self.subscribers.by_branch.get(&branch)?;
        let subscriber = self.subscribers.owned.get(&reference)?;
        (subscriber.execution.enabled
            && subscriber.branch() == Some(branch)
            && expected.is_none_or(|expected| expected == (reference, subscriber.sequence)))
        .then_some(&subscriber.wire_generation.authority)
    }

    pub(super) fn apply_fabric_receiver_changes(
        &mut self,
        association: NonZeroU64,
        core: &mut ShardCore,
    ) -> bool {
        let Some(receiver) = core.quic_owner_handle(self.transport) else {
            return false;
        };
        let changes = core.take_quic_fabric_changes(receiver);
        if matches!(changes, QuicFabricChanges::Idle) {
            return true;
        }
        if self.output_revision(association, core).is_none() {
            return false;
        }
        self.ingress_changed = true;
        for (&reference, subscriber) in &mut self.subscribers.owned {
            if !changes.includes(subscriber.execution.source) {
                continue;
            }
            let ready = subscriber.execution.ready;
            subscriber.reconcile_branch(reference, &mut self.subscribers.by_branch, receiver, core);
            if ready != subscriber.execution.ready
                && !self
                    .handoff
                    .fact(Fact::Resource(ResourceObservation::Receiver {
                        binding: reference,
                        execution: subscriber.execution,
                    }))
            {
                self.failed = true;
                return false;
            }
        }
        true
    }

    /// Fabric accepts only a receipt for the still-installed branch.
    pub(super) fn settle_receiver_write(
        &mut self,
        write: ReceiverWrite,
        core: &mut ShardCore,
        now: Instant,
    ) -> bool {
        let OutputResource::Subscriber {
            reference,
            sequence,
            branch,
            ..
        } = write.authority.resource
        else {
            return false;
        };
        let Some(receiver) = core.quic_owner_handle(self.transport) else {
            return false;
        };
        let Some(subscriber) = self.subscribers.owned.get_mut(&reference) else {
            return false;
        };
        if subscriber.sequence != sequence || subscriber.branch() != Some(branch) {
            return false;
        }
        let Some(ReceiverResult {
            at,
            result,
            deferred,
        }) = write.result
        else {
            core.rearm_quic_fabric_reader(receiver, branch, false);
            return false;
        };
        subscriber.deferred = deferred;
        if let Err(OutputError::Deferred { runnable }) = result {
            core.rearm_quic_fabric_reader(receiver, branch, true);
            return runnable;
        }
        match (write.read, &mut subscriber.payload) {
            (ReceiverRead::Rtp { read, .. }, SubscriberPayload::Rtp(media)) => {
                if result.is_ok() {
                    media.await_whole_entry = false;
                    core.quic_execution().settle_quic_rtp(read);
                } else {
                    core.reject_quic_rtp(read, receiver, now);
                }
                core.rearm_quic_fabric_reader(receiver, branch, false);
            }
            (ReceiverRead::Data { read, .. }, SubscriberPayload::Data { .. }) => {
                let disposition = if result.is_ok() {
                    DataWrite::Written
                } else {
                    DataWrite::Rejected
                };
                if core.settle_quic_data(read, at, disposition) {
                    core.rearm_quic_fabric_reader(receiver, branch, false);
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn stage_receiver_output(
        &mut self,
        association: NonZeroU64,
        core: &mut ShardCore,
        now: Instant,
        outgoing: &mut ApplicationOutput,
    ) -> bool {
        let Some(revision) = self.output_revision(association, core) else {
            return false;
        };
        let Some(receiver) = core.quic_owner_handle(self.transport) else {
            return false;
        };
        let subscribers = &mut self.subscribers;
        for _ in 0..RECEIVER_OUTPUT_BUDGET {
            let Some(branch) = core.pop_quic_fabric_reader(receiver, now) else {
                return false;
            };
            let Some(&reference) = subscribers.by_branch.get(&branch) else {
                continue;
            };
            let Some(subscriber) = subscribers.owned.get_mut(&reference) else {
                continue;
            };
            let Some(grant) = subscriber
                .reader
                .as_ref()
                .filter(|grant| grant.branch == branch)
            else {
                continue;
            };
            if !subscriber.execution.enabled {
                continue;
            }
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_counter("fabric_quic_reader_visits");
            let sequence = subscriber.sequence;
            let reliable = matches!(subscriber.binding, PayloadBinding::Data(binding) if binding.format.delivery() == Delivery::Reliable);
            let authority = |ingress| OutputAuthority {
                revision,
                resource: OutputResource::Subscriber {
                    reference,
                    sequence,
                    branch,
                    ingress,
                    reliable,
                },
            };
            let read = match subscriber.payload {
                SubscriberPayload::Rtp(_) => core
                    .quic_execution()
                    .prepare_quic_rtp(grant, receiver, now, |offer| {
                        (offer.sequence, offer.into_owned())
                    })
                    .map(|((sequence, offer), read)| {
                        (
                            authority(offer.evidence.ingress),
                            ReceiverRead::Rtp {
                                read,
                                sequence,
                                offer: Some(offer),
                            },
                        )
                    }),
                SubscriberPayload::Data { .. } => core
                    .prepare_quic_data(grant, receiver, now, reliable, |offer| DataImage {
                        sequence: offer.sequence,
                        packet: offer.packet.into_owned(),
                        repair: offer.repair,
                        expires: offer.expires,
                    })
                    .map(|(offer, read)| {
                        (
                            authority(read.route.key().1),
                            ReceiverRead::Data { read, offer },
                        )
                    }),
            };
            if let Some((authority, read)) = read {
                outgoing.receiver = Some(ReceiverWrite {
                    authority,
                    read,
                    result: None,
                });
                return false;
            }
            if let Some(offer) = subscriber.deferred
                && now >= offer.expires
                && let OutputResource::Subscriber { ingress, .. } = offer.key.authority.resource
                && offer.key.authority == authority(ingress)
            {
                subscriber.deferred = None;
                subscribers
                    .changes
                    .push(ReceiverChange(Change::Invalidate { reference, offer }));
                if offer.filtered() {
                    core.reject_filtered_quic_rtp(branch, receiver, now);
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clock::WallAnchor,
        control::native::handoff,
        entity::{ConnectionId, ParticipantId, TrackKind as PublicationKind},
        id::ShardId,
        participant::data_fabric::{QuicInstallation, SubscriberLease},
        route::fabric::membership::ReceiverUpdate,
        route::{NodeTransportAddress, TransportRoute},
        shard::participants::QuicGrant,
        shard_update::new_shard_update,
    };
    use pulsebeam_core::{auth::AuthorizationExpiry, identity::RoomId};
    use pulsebeam_proto::data_endpoint::{DATA_V1, Format};
    use pulsebeam_queue as mailbox;
    use std::{num::NonZeroUsize, time::SystemTime};

    #[test]
    fn data_subscription_follows_plan_lifecycle_without_polling_output() {
        let shard = ShardId::new(0);
        let now = Instant::now();
        let (_updates, reader) = new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            8,
            1,
            WallAnchor::new(SystemTime::UNIX_EPOCH, now),
            reader,
        );
        let publisher = ConnectionId::from_bytes([1; 16]);
        let receiver = ConnectionId::from_bytes([2; 16]);
        let publisher_transport = NodeTransportAddress::new(TransportRoute::new(shard, 0), 1);
        let receiver_transport = NodeTransportAddress::new(TransportRoute::new(shard, 1), 1);
        let publisher_serial = NonZeroU64::MIN;
        let receiver_serial = NonZeroU64::new(2).unwrap();
        let grant = QuicGrant {
            expiry: AuthorizationExpiry::from_unix_seconds(100),
            revision: 1,
        };
        assert!(core.register_quic_owner(publisher, publisher_transport, publisher_serial, grant));
        assert!(core.register_quic_owner(receiver, receiver_transport, receiver_serial, grant));
        let publisher_handle = core.quic_owner_handle(publisher_transport).unwrap();
        let receiver_handle = core.quic_owner_handle(receiver_transport).unwrap();
        let publication = publisher.fixture_publication(PublicationKind::Data, "records");
        let binding = DataBinding {
            id: NonZeroU16::MIN,
            incarnation: NonZeroU64::MIN,
            format: Format::negotiate(Some(DATA_V1), Delivery::Reliable).unwrap(),
            record_dd: false,
        };
        let (_, source) = core
            .install_quic_data_source(
                publisher_handle,
                publication,
                QuicInstallation {
                    association: publisher_serial,
                    binding,
                },
                None,
                Emission::DATA,
            )
            .unwrap();
        let (_, emission) = FramedOutput::<()>::data(FabricOffer::CURRENT, binding).unwrap();
        let endpoint = SubscriberBinding {
            source,
            branch: binding.incarnation,
        };
        let room = ProjectRoomKey::fixture(RoomId::new("stage").unwrap());
        let (wakes, _woken) = mailbox::bounded(NonZeroUsize::MIN);
        let (mut controller, endpoint_handoff) = handoff::pair(receiver, wakes);
        let mut installed = Installed::new(
            receiver,
            ParticipantId::new("reader").unwrap(),
            receiver_transport,
            room.into(),
            Box::new(endpoint_handoff),
        );
        let reference = 7;
        let mut resource = Subscriber {
            owned: reference,
            binding: PayloadBinding::Data(binding),
            source_room: room,
            target: None,
            payload: SubscriberPayload::Data { endpoint },
            emission,
            reader: None,
            execution: ReceiverExecution {
                source: publication,
                enabled: true,
                ready: false,
                failed: false,
            },
            sequence: 1,
            wire_generation: ResourceGeneration::default(),
            reset: false,
            deferred: None,
        };
        resource.reconcile_branch(
            reference,
            &mut installed.subscribers.by_branch,
            receiver_handle,
            &mut core,
        );
        assert!(resource.branch().is_none());
        assert!(installed.subscribers.by_branch.is_empty());
        installed.subscribers.owned.insert(reference, resource);

        let plan = ReceiverUpdate::install(
            crate::route::fabric::PublicationSource {
                publication,
                publisher,
            },
            [receiver],
        );
        assert_eq!(core.quic_execution().apply_receiver_update(&plan), 1);
        assert!(installed.apply_fabric_receiver_changes(receiver_serial, &mut core));
        let branch = installed.subscribers.owned[&reference].branch().unwrap();
        assert!(installed.subscriber_output_live(reference, 1, branch));
        assert!(!installed.subscriber_output_live(reference + 1, 1, branch));
        assert!(!installed.subscriber_output_live(reference, 2, branch));
        let wire = installed
            .subscriber_wire_authority(branch, Some((reference, 1)))
            .unwrap()
            .clone();
        assert!(wire.authorizes(1));
        core.rearm_quic_fabric_reader(receiver_handle, branch, false);
        assert!(core.pop_quic_fabric_reader(receiver_handle, now).is_none());
        for _ in 0..2 {
            core.rearm_quic_fabric_reader(receiver_handle, branch, true);
        }
        assert_eq!(
            core.pop_quic_fabric_reader(receiver_handle, now),
            Some(branch)
        );
        assert!(core.pop_quic_fabric_reader(receiver_handle, now).is_none());
        let lease = SubscriberLease {
            owned: reference,
            branch,
            endpoint,
        };
        assert!(core.quic_execution().quic_receiver_output_live(
            receiver_handle,
            branch,
            Some(lease)
        ));
        assert!(
            matches!(controller.fact(), Some(Fact::Resource(ResourceObservation::Receiver { binding, execution })) if binding == reference && execution.ready)
        );

        core.quic_execution().apply_receiver_update(&plan);
        assert!(installed.apply_fabric_receiver_changes(receiver_serial, &mut core));
        assert_eq!(
            installed.subscribers.owned[&reference].branch(),
            Some(branch)
        );
        assert!(controller.fact().is_none());

        core.rearm_quic_fabric_reader(receiver_handle, branch, true);
        core.quic_execution()
            .apply_receiver_update(&ReceiverUpdate::withdraw(plan.source, [receiver]));
        assert!(installed.apply_fabric_receiver_changes(receiver_serial, &mut core));
        assert!(installed.subscribers.owned[&reference].branch().is_none());
        assert!(core.pop_quic_fabric_reader(receiver_handle, now).is_none());
        assert!(!installed.subscriber_output_live(reference, 1, branch));
        assert!(!wire.authorizes(1));
        assert!(!core.quic_execution().quic_receiver_output_live(
            receiver_handle,
            branch,
            Some(lease)
        ));
        assert!(
            matches!(controller.fact(), Some(Fact::Resource(ResourceObservation::Receiver { binding, execution })) if binding == reference && !execution.ready)
        );

        core.quic_execution().apply_receiver_update(&plan);
        assert!(installed.apply_fabric_receiver_changes(receiver_serial, &mut core));
        let replacement = installed.subscribers.owned[&reference].branch().unwrap();
        assert_ne!(branch, replacement);
        core.rearm_quic_fabric_reader(receiver_handle, branch, true);
        assert!(core.pop_quic_fabric_reader(receiver_handle, now).is_none());
        assert!(!installed.subscriber_output_live(reference, 1, branch));
        assert!(installed.subscriber_output_live(reference, 1, replacement));
        assert!(!wire.authorizes(1));
    }
}
