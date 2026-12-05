//! Source-scoped fanout for canonical media.
//! Local branch queues carry positions into one immutable packet store.

use std::collections::{BTreeMap, VecDeque, btree_map::Entry};
use std::num::NonZeroU64;

use crate::distribution::{ChildPort, Cursor, CursorPosition, Retained};
pub use crate::media::dependency::BasePacket;
pub use crate::media::emission::Emission;
use crate::media::{
    dependency::{
        DecodeTargetSample, DependencyEvidence, StreamFacts, dd_structure, qualify_h264_base,
        vp9_projection,
    },
    fate::MediaFate,
    repair::Repairs,
    worker::{ReaderWake, ReadyPort},
};
#[cfg(test)]
use pulsebeam_core::fabric::FabricPacket;
use pulsebeam_core::{
    dd::evidence::{Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus, Qualified},
    fabric::{
        ExtensionKind, Profile, WireError,
        media_source::{IdentityAdmission, Input, MediaIdentity, Position, Rejected},
        wan::OmissionRun,
    },
};
use pulsebeam_runtime::{
    sync::CancellationToken,
    time::{Duration, Instant},
};
use slotmap::SlotMap;

use crate::distribution::{SourceHandle, Subscriber, SubscriberSpace};
use crate::wan::{
    live::{LiveAdmissions, LiveOffer, LiveWork, POSITIONS, Transit},
    relay::OfferReport,
    repair::{Demand, MAX_REPAIR_LIFETIME},
};

use crate::media::reliable::{self, ChildCohort, NoticeWork, ReceiverObligation, ReclaimedCohort};
pub use crate::media::{
    expectation::{DataExpectation, PropagationOutcome},
    reliable::{
        DeliveryOutcome, DeliveryReport, ExpectationAdmission, ExpectationError, ExpectationWrite,
        ReceiptAcceptance,
    },
    repair::{RepairAdmission, RepairFragment, RepairRequest},
};
pub use reliable::PropagationStep;

slotmap::new_key_type! {
    pub struct FabricBranchHandle;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepairTarget {
    pub branch: FabricBranchHandle,
    pub destination: Subscriber,
    pub incarnation: NonZeroU64,
}

#[derive(Clone, Copy)]
pub struct RepairWork {
    pub due: Instant,
    pub expires: Instant,
    pub target: RepairTarget,
    pub request: RepairRequest,
    pub queued: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairQueue {
    Queued,
    Backpressured,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataHandoff {
    pub written: bool,
    pub completed: Option<RepairRequest>,
}

pub use crate::wan::OwnedPacket;
pub enum DataWrite {
    Written,
    Rejected,
    Deferred,
}

impl From<bool> for DataWrite {
    fn from(written: bool) -> Self {
        if written {
            Self::Written
        } else {
            Self::Rejected
        }
    }
}

pub use crate::wan::live::PacketView;

pub struct DataOffer<'a> {
    pub sequence: u64,
    pub packet: PacketView<'a>,
    pub repair: Option<RepairRequest>,
    pub ingress: Option<NonZeroU64>,
    pub expires: Instant,
}

pub struct DataAdmission<'a> {
    branch: &'a mut Branch,
    receipt: DataReceipt,
    at: Instant,
}

pub struct DataReceipt {
    branch: FabricBranchHandle,
    destination: Subscriber,
    position: CursorPosition,
    request: Option<RepairRequest>,
}

impl DataAdmission<'_> {
    pub fn settle(self, result: DataWrite) -> Option<DataHandoff> {
        self.receipt.settle(self.branch, self.at, result)
    }

    pub fn into_receipt(self) -> DataReceipt {
        self.receipt
    }
}

impl DataReceipt {
    fn settle(self, branch: &mut Branch, at: Instant, result: DataWrite) -> Option<DataHandoff> {
        let (position, head) = branch.queue.peek()?;
        if position != self.position {
            return None;
        }
        let sequence = head.sequence;
        let request = self.request;
        let written = match result {
            DataWrite::Written => true,
            DataWrite::Rejected => false,
            DataWrite::Deferred => return None,
        };
        if !written && request.is_some() {
            return Some(DataHandoff {
                written,
                completed: None,
            });
        }
        let completed = request.filter(|&request| {
            branch
                .repairs
                .as_mut()
                .is_some_and(|repairs| repairs.handoff(at, request, sequence, || true))
        });
        branch.discard_front();
        Some(DataHandoff { written, completed })
    }
}

pub struct OutputEvidence {
    pub mode: pulsebeam_core::dd::output::Mode,
    pub entry: bool,
    pub splice_from: Option<SpliceFrom>,
    pub reset_after: Option<u64>,
    pub dd: Option<(u64, Qualified)>,
    pub output_position: u64,
    pub marker: bool,
    pub ingress: Option<NonZeroU64>,
    pub capture: Option<pulsebeam_clock::deadline::Timing>,
    pub sender_ntp: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpliceFrom {
    pub branch: FabricBranchHandle,
    /// Exact forwarded frontier in the predecessor's projected positions.
    pub forwarded_through: u64,
}

pub struct RtpOffer<'a> {
    pub sequence: u64,
    pub packet: PacketView<'a>,
    pub evidence: OutputEvidence,
    pub expires: Instant,
}

pub struct OwnedRtpOffer {
    pub packet: OwnedPacket,
    pub evidence: OutputEvidence,
    pub expires: Instant,
}

impl RtpOffer<'_> {
    pub fn into_owned(self) -> OwnedRtpOffer {
        OwnedRtpOffer {
            packet: self.packet.into_owned(),
            evidence: self.evidence,
            expires: self.expires,
        }
    }
}

/// Only an admitted RTC write consumes the front item. Dropping the
/// reservation leaves both the shared image and the branch position intact.
pub struct RtpAdmission<'a> {
    queue: &'a mut Cursor<Queued>,
    receipt: RtpReceipt,
}

impl RtpAdmission<'_> {
    pub fn accept(self) {
        let accepted = self.receipt.accept(self.queue);
        debug_assert!(
            accepted,
            "prepared RTP offer has no retained branch position"
        );
    }

    pub fn into_receipt(self) -> RtpReceipt {
        self.receipt
    }
}

/// Acknowledges one retained position on this fanout's exact branch incarnation.
pub struct RtpReceipt {
    branch: FabricBranchHandle,
    destination: Subscriber,
    position: CursorPosition,
    capture_arrival: Option<Instant>,
    ready_at: Option<std::time::Instant>,
    at: Instant,
}

impl RtpReceipt {
    fn accept(self, queue: &mut Cursor<Queued>) -> bool {
        let Some(queued) = queue.settle(self.position) else {
            return false;
        };
        if let Some(arrival) = self.capture_arrival {
            let residence = self.at.saturating_duration_since(queued.queued_at);
            let remaining = MAX_AGE.saturating_sub(self.at.saturating_duration_since(arrival));
            metrics::histogram!("fabric_rtp_branch_queue_residence_seconds")
                .record(residence.as_secs_f64());
            metrics::histogram!("fabric_rtp_branch_handoff_remaining_seconds")
                .record(remaining.as_secs_f64());
        }
        if let Some(ready_at) = self.ready_at {
            let enqueued = Instant::now();
            metrics::histogram!("fabric_rtp_local_enqueue_delay_us").record(
                enqueued
                    .into_std()
                    .saturating_duration_since(ready_at)
                    .as_secs_f64()
                    * 1e6,
            );
            metrics::histogram!("fabric_rtp_branch_age_us").record(
                enqueued
                    .saturating_duration_since(queued.queued_at)
                    .as_secs_f64()
                    * 1e6,
            );
        }
        true
    }
}

#[derive(Clone, Copy)]
struct FrameReservation {
    number: u64,
    structure_sequence: u64,
}

const QUEUE_PACKETS: usize = 32;
pub use crate::wan::live::{MAX_AGE, MAX_BRANCHES};
const DD_REORDER_WAIT: Duration = Duration::from_millis(40);
const DD_REORDER_POSITIONS: u64 = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    Binding,
    Oversize,
    InvalidDescriptor,
    Stale,
    Conflict,
    Fenced,
}

#[derive(Default, Debug, Eq, PartialEq)]
pub struct Offers {
    pub enqueued: usize,
    pub full: usize,
    pub duplicates: usize,
    pub omitted: usize,
    pub suspended: usize,
    pub awaiting_entry: usize,
    pub dd_structure: Option<StreamFacts>,
    pub dd_sample: DecodeTargetSample,
    pub admitted_endpoint: Option<(u64, usize)>,
}

impl Offers {
    pub fn record(&mut self, outcome: LiveOffer) {
        let count = match outcome {
            LiveOffer::Enqueued => &mut self.enqueued,
            LiveOffer::Refused => &mut self.full,
            LiveOffer::Duplicate => &mut self.duplicates,
            LiveOffer::Stale | LiveOffer::AheadOfSource => return,
        };
        *count = count.saturating_add(1);
    }
}

impl OfferReport for Offers {
    fn record(&mut self, offer: LiveOffer) {
        Self::record(self, offer);
    }

    fn record_omissions(&mut self, count: usize) {
        self.omitted = self.omitted.saturating_add(count);
    }
}

/// One installed source incarnation. The owning router must discard this
/// object on source retirement; destination retirement removes its branch.
pub struct SourceFanout {
    emission: Emission,
    high: Option<u64>,
    fates: Retained<MediaFate>,
    branches: SlotMap<FabricBranchHandle, Branch>,
    live_readiness: ReadyReaders,
    fenced: bool,
    evidence: Option<Box<SourceEvidence>>,
    media_identity: Option<Box<MediaIdentity>>,
    expectations: Option<Box<reliable::Expectations>>,
    ordered_projections: BTreeMap<SubscriberSpace, reliable::Expectations>,
    ordered_receivers:
        BTreeMap<(SubscriberSpace, ReceiverObligation), (FabricBranchHandle, Subscriber)>,
}

#[derive(Default)]
struct ReadyReaders(BTreeMap<SubscriberSpace, ReadyLane>);

#[derive(Default)]
struct ReadyLane {
    installed: usize,
    pending: VecDeque<FabricBranchHandle>,
    refresh_enabled: bool,
    refresh_pending: bool,
    wake: Option<ReaderWake>,
}

impl ReadyLane {
    fn retain(&mut self, keep: impl FnMut(&FabricBranchHandle) -> bool) {
        if !self.pending.is_empty() {
            self.pending.retain(keep);
            self.clear_if_drained();
        }
    }

    fn clear_if_drained(&self) {
        if self.pending.is_empty()
            && !self.refresh_pending
            && let Some(wake) = &self.wake
        {
            wake.update(false);
        }
    }
}

impl ReadyReaders {
    fn install(&mut self, subscriber: Subscriber) {
        let lane = self.0.entry(subscriber.space()).or_default();
        lane.installed = lane.installed.saturating_add(1);
        lane.pending
            .reserve(lane.installed.saturating_sub(lane.pending.len()));
    }

    fn uninstall(&mut self, subscriber: Subscriber) -> Option<&mut ReadyLane> {
        let Entry::Occupied(mut entry) = self.0.entry(subscriber.space()) else {
            debug_assert!(false, "installed branch must have a ready lane");
            return None;
        };
        if entry.get().installed <= 1 {
            entry.remove();
            return None;
        }
        let lane = entry.get_mut();
        lane.installed = lane.installed.saturating_sub(1);
        Some(entry.into_mut())
    }

    fn remove(&mut self, handle: FabricBranchHandle, branch: &Branch) {
        if let Some(lane) = self.uninstall(branch.destination)
            && branch.live_ready_pending
        {
            lane.retain(|&ready| ready != handle);
        }
    }

    fn signal_refresh(&mut self, subscriber: Subscriber) {
        if let Some(lane) = self.0.get_mut(&subscriber.space())
            && lane.refresh_enabled
            && !std::mem::replace(&mut lane.refresh_pending, true)
            && let Some(wake) = &lane.wake
        {
            wake.update(true);
        }
    }

    fn signal(&mut self, subscriber: Subscriber, handle: FabricBranchHandle) {
        if let Some(lane) = self.0.get_mut(&subscriber.space()) {
            let detached = lane.pending.is_empty();
            lane.pending.push_back(handle);
            if detached && let Some(wake) = &lane.wake {
                wake.update(true);
            }
        } else {
            debug_assert!(false, "installed branch must have a ready lane");
        }
    }
}

pub enum ViewerDemand<Branch> {
    Unauthorized,
    Include,
    Staged {
        replacement: Branch,
        allowed_targets: Option<u32>,
    },
}

#[derive(Default)]
struct SourceEvidence {
    dd: DependencyEvidence,
    ordered_through: Option<u64>,
    protected_omissions: bool,
}

impl SourceEvidence {
    fn replay(&self, queued: &Queued, packet: &OwnedPacket) -> Option<(u64, Qualified)> {
        let frame = queued.frame?;
        let raw = packet
            .extensions()
            .find(|e| e.kind == ExtensionKind::DependencyDescriptor)?
            .value;
        let qualified =
            self.dd
                .replay(queued.sequence, raw, frame.number, frame.structure_sequence)?;
        Some((frame.number, qualified))
    }

    fn qualify_position(
        &mut self,
        sequence: u64,
        image: &OwnedPacket,
        identity: Option<&MediaIdentity>,
        omitted: Option<OmissionRun>,
    ) -> Result<Option<(Qualified, FrameStatus)>, Rejection> {
        let raw = image
            .extensions()
            .find(|extension| extension.kind == ExtensionKind::DependencyDescriptor)
            .map(|extension| extension.value);
        self.dd
            .observe(sequence, raw, |positions| {
                covers_omission(omitted, positions.clone())
                    || identity.is_some_and(|identity| identity.covers_padding(positions))
            })
            .map_err(|_| Rejection::InvalidDescriptor)
    }
}

fn covers_omission(run: Option<OmissionRun>, positions: std::ops::Range<u64>) -> bool {
    run.and_then(|run| run.positions(positions.end))
        .is_some_and(|proof| proof.start <= positions.start)
}

enum OfferOrigin {
    Local(Option<std::time::Instant>),
    Network {
        ingress: NonZeroU64,
        omitted: Option<OmissionRun>,
    },
}

pub struct NetworkOffer {
    pub arrival: Instant,
    pub position: u64,
    pub ingress: NonZeroU64,
    pub omitted: Option<OmissionRun>,
    pub packet: OwnedPacket,
}

/// Read-only authority for an already installed branch. Retiring the branch
/// invalidates every exported copy, including writes held by a physical lane.
#[derive(Clone)]
pub struct BranchAuthority(CancellationToken);

impl BranchAuthority {
    pub fn is_live(&self) -> bool {
        !self.0.is_cancelled()
    }
}

struct BranchFence(CancellationToken);

impl Drop for BranchFence {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct Branch {
    destination: Subscriber,
    output: Option<BranchFence>,
    admissions: LiveAdmissions,
    repairs: Option<Box<Repairs>>,
    ordered_receiver: Option<ReceiverObligation>,
    queue: Cursor<Queued>,
    live_ready_pending: bool,
    entry_waiting_tail: Option<u64>,
    filter: Option<Box<FilteredBranch>>,
    qualified_whole: bool,
    dd_reset: Option<u64>,
    dd_structure: Option<(u64, u64)>,
    downshift_from: Option<SpliceFrom>,
    omitted: u64,
    last_omitted: Option<u64>,
    missing: VecDeque<MissingPosition>,
}

struct MissingPosition {
    source: u64,
    output: u64,
    expires: Instant,
}

struct Queued {
    sequence: u64,
    output_position: u64,
    queued_at: Instant,
    repair_only: Option<RepairRequest>,
    hops: u8,
    ingress: Option<NonZeroU64>,
    selection: pulsebeam_core::dd::output::Mode,
    entry: bool,
    splice_from: Option<SpliceFrom>,
    frame: Option<FrameReservation>,
}

impl Branch {
    fn new(
        destination: Subscriber,
        filter: Option<Box<FilteredBranch>>,
        qualified_whole: bool,
    ) -> Self {
        Self {
            destination,
            output: None,
            admissions: LiveAdmissions::default(),
            repairs: None,
            ordered_receiver: None,
            queue: Cursor::new(QUEUE_PACKETS),
            live_ready_pending: false,
            entry_waiting_tail: None,
            qualified_whole,
            filter,
            dd_reset: None,
            dd_structure: None,
            downshift_from: None,
            omitted: 0,
            last_omitted: None,
            missing: VecDeque::new(),
        }
    }
}

impl SourceFanout {
    pub fn emission(&self) -> Emission {
        self.emission
    }

    pub fn new(emission: Emission) -> Self {
        Self {
            emission,
            high: None,
            fates: Retained::default(),
            media_identity: None,
            branches: SlotMap::with_key(),
            live_readiness: ReadyReaders::default(),
            fenced: false,
            evidence: emission.selects_dd_encoding().then(Box::default),
            expectations: None,
            ordered_projections: BTreeMap::new(),
            ordered_receivers: BTreeMap::new(),
        }
    }

    pub fn install_branch(
        &mut self,
        destination: Subscriber,
        receiver: Emission,
    ) -> Option<FabricBranchHandle> {
        self.install(destination, receiver, None)
    }

    /// Only the receiving edge may install this candidate queue. Its binding
    /// must already qualify decoder initialization and codec unit boundaries.
    pub fn install_filtered_branch(
        &mut self,
        destination: Subscriber,
        receiver: Emission,
        target: DecodeTarget,
    ) -> Option<FabricBranchHandle> {
        if !self.emission.carries_video_dd() {
            return None;
        }
        self.install(
            destination,
            receiver,
            Some(Box::new(FilteredBranch::new(target, true))),
        )
    }

    fn install(
        &mut self,
        destination: Subscriber,
        receiver: Emission,
        filter: Option<Box<FilteredBranch>>,
    ) -> Option<FabricBranchHandle> {
        if self.fenced || !self.emission.fits(receiver) || self.branches.len() >= MAX_BRANCHES {
            return None;
        }
        let qualified_whole = filter.is_none()
            && self.emission.profile() == Profile::Vp9
            && self.emission.carries_video_dd()
            && receiver.carries_video_dd();
        let mut existing = self
            .branches
            .values()
            .filter(|branch| branch.destination == destination);
        if let Some(active) = existing.next() {
            let compatible = match (active.filter.as_deref(), filter.as_deref()) {
                (Some(active), Some(staged)) => {
                    active.selected_target() != staged.selected_target()
                }
                (None, Some(_)) => active.qualified_whole,
                (Some(_), None) => qualified_whole,
                (None, None) => false,
            };
            if !compatible || existing.next().is_some() {
                return None;
            }
        }
        if self.emission.includes(ExtensionKind::DependencyDescriptor) {
            self.evidence.get_or_insert_with(Box::default);
        }
        let handle = self
            .branches
            .insert(Branch::new(destination, filter, qualified_whole));
        self.live_readiness.install(destination);
        Some(handle)
    }

    /// Replace a caller-identified uncommitted WAN VP9 candidate, never the
    /// committed output. The new handle must qualify the prefix for its own target.
    pub fn restage_wan_vp9_branch(
        &mut self,
        now: Instant,
        previous: FabricBranchHandle,
        destination: Subscriber,
        target: DecodeTarget,
        permits: impl FnOnce(NonZeroU64) -> bool,
    ) -> Option<FabricBranchHandle> {
        if self.fenced
            || self.emission.profile() != Profile::Vp9
            || !self.authorizes(previous, destination)
            || self.branch_target(previous)?.index() <= target.index()
        {
            return None;
        }
        let old = self.branches.remove(previous)?;
        self.live_readiness.remove(previous, &old);
        let replacement = self.install_filtered_branch(destination, self.emission, target)?;
        let next = self.branches.get_mut(replacement)?;
        next.dd_reset = old.dd_reset;
        let replayed = (|| {
            let evidence = self.evidence.as_ref()?;
            let first = old.queue.front().filter(|queued| queued.entry)?;
            let ingress = first.ingress.filter(|ingress| permits(*ingress))?;
            let timestamp = self.fates.get(&first.sequence)?.packet.header().timestamp;
            // Only replay the live edge of the source, not a buffered older entry
            // followed by DD decisions the new target has never seen.
            if evidence.ordered_through != old.queue.back().map(|queued| queued.sequence) {
                return None;
            }
            let mut report = Offers::default();
            for (offset, queued) in (0u64..).zip(old.queue.iter()) {
                let frozen = self.fates.get(&queued.sequence)?;
                if queued.sequence != first.sequence.checked_add(offset)?
                    || queued.repair_only.is_some()
                    || queued.ingress != Some(ingress)
                    || frozen.live_ingress != Some(ingress)
                    || !frozen.live(now)
                    || frozen.packet.header().timestamp != timestamp
                {
                    return None;
                }
                let (frame, qualified) = evidence.replay(queued, &frozen.packet)?;
                if qualified.structure_sequence != first.sequence {
                    return None;
                }
                let work = LiveWork::new(
                    self.high?,
                    queued.sequence,
                    frozen.live_arrival?,
                    queued.hops,
                )?;
                next.offer(
                    now,
                    work,
                    Some(ingress),
                    Some(&(qualified, FrameStatus::Resolved(frame))),
                    true,
                    &mut report,
                );
            }
            (next.queue.front().is_some_and(|packet| packet.entry)
                && report.enqueued.checked_add(report.omitted) == Some(old.queue.len()))
            .then_some(())
        })()
        .is_some();
        if !replayed {
            *next = Branch::new(
                destination,
                Some(Box::new(FilteredBranch::new(target, true))),
                false,
            );
            next.dd_reset = old.dd_reset;
        }
        next.signal_live_readiness(replacement, true, &mut self.live_readiness);
        Some(replacement)
    }

    pub fn wan_vp9_downshift_positions(
        &self,
        (previous, next): (FabricBranchHandle, FabricBranchHandle),
        destination: Subscriber,
    ) -> Option<Vec<u64>> {
        if self.fenced || self.emission.profile() != Profile::Vp9 {
            return None;
        }
        let old = self.branches.get(previous)?;
        let new = self.branches.get(next)?;
        if old.destination != destination || new.destination != destination || !new.queue.is_empty()
        {
            return None;
        }
        let old_filter = old.filter.as_ref()?;
        let new_filter = new.filter.as_ref()?;
        (new_filter.selected_target().index() < old_filter.selected_target().index())
            .then(|| old_filter.output_positions().collect())
    }

    /// Seed a fresh WAN target from the exact predecessor's confirmed output.
    /// Neither the predecessor's branch cursor nor its queued work is inherited.
    pub fn stage_wan_vp9_downshift(
        &mut self,
        now: Instant,
        (previous, next): (FabricBranchHandle, FabricBranchHandle),
        destination: Subscriber,
        forwarded: impl Fn(u64) -> bool,
        permits: impl Fn(NonZeroU64) -> bool,
    ) {
        if self.fenced || self.emission.profile() != Profile::Vp9 {
            return;
        }
        let Some([old, new]) = self.branches.get_disjoint_mut([previous, next]) else {
            return;
        };
        if old.destination != destination || new.destination != destination || !new.queue.is_empty()
        {
            return;
        }
        let (Some(old_filter), Some(target), Some(structure)) = (
            &old.filter,
            new.filter.as_ref().map(|filter| filter.selected_target()),
            old.dd_structure,
        ) else {
            return;
        };
        let mut filter = Box::new(FilteredBranch::new(target, true));
        let Some((source_frontier, forwarded_through)) =
            filter.stage_downshift(old_filter, forwarded)
        else {
            return;
        };
        let mut staged = Branch::new(destination, Some(filter), false);
        staged.dd_reset = new.dd_reset;
        staged.dd_structure = Some(structure);
        staged.downshift_from = Some(SpliceFrom {
            branch: previous,
            forwarded_through,
        });
        // A base frame may already be in the old paced queue. Requalify the
        // bounded live suffix at the lower target instead of crediting it as
        // forwarded or draining the now over-budget projection.
        let mut replay = || {
            let evidence = self.evidence.as_ref()?;
            let through = evidence.ordered_through?;
            let mut expected = source_frontier.checked_add(1)?;
            if expected > through {
                return Some(());
            }
            if through.saturating_sub(source_frontier) > u64::try_from(QUEUE_PACKETS).ok()? {
                return None;
            }
            for (&sequence, frozen) in self.fates.range(expected..=through) {
                if frozen.live_arrival.is_none() {
                    continue;
                }
                let ingress = frozen.live_ingress.filter(|&ingress| permits(ingress))?;
                if !frozen.live(now) {
                    return None;
                }
                if expected < sequence {
                    if covers_omission(frozen.omitted, expected..sequence) {
                        staged.omitted = staged
                            .omitted
                            .saturating_add(sequence.saturating_sub(expected));
                    } else if !self
                        .media_identity
                        .as_ref()
                        .is_some_and(|identity| identity.covers_padding(expected..sequence))
                    {
                        return None;
                    }
                }
                let raw = frozen
                    .packet
                    .extensions()
                    .find(|extension| extension.kind == ExtensionKind::DependencyDescriptor)?
                    .value;
                let dd = evidence.dd.replay_live(sequence, raw)?;
                if dd.0.structure_origin != structure.1 {
                    return None;
                }
                let work = LiveWork::new(
                    self.high?,
                    sequence,
                    frozen.live_arrival?,
                    frozen.packet.remaining_hops(),
                )?;
                let mut report = Offers::default();
                staged.offer(now, work, Some(ingress), Some(&dd), true, &mut report);
                if report.enqueued.checked_add(report.omitted) != Some(1) {
                    return None;
                }
                expected = sequence.checked_add(1)?;
            }
            (expected > through).then_some(())
        };
        if replay().is_some() {
            *new = staged;
            new.signal_live_readiness(next, true, &mut self.live_readiness);
        }
    }

    pub fn branch_target(&self, branch: FabricBranchHandle) -> Option<DecodeTarget> {
        Some(
            self.branches
                .get(branch)?
                .filter
                .as_ref()?
                .selected_target(),
        )
    }

    pub fn viewer_projection(
        &self,
        mut viewer: impl FnMut(Subscriber, FabricBranchHandle) -> ViewerDemand<FabricBranchHandle>,
    ) -> Option<crate::media::target_demand::Projection> {
        use crate::media::target_demand::Projection;
        let context = self
            .evidence
            .as_ref()
            .and_then(|evidence| evidence.dd.projection_demand_context());
        self.branches
            .iter()
            .filter_map(|(handle, branch)| {
                match viewer(branch.destination, handle) {
                    ViewerDemand::Unauthorized => return None,
                    ViewerDemand::Staged {
                        replacement,
                        allowed_targets,
                    } => {
                        let previous = branch.filter.as_deref();
                        let next = self
                            .branches
                            .get(replacement)
                            .filter(|next| next.destination == branch.destination)
                            .and_then(|next| next.filter.as_deref());
                        if replacement != handle
                            && let (Some(previous), Some(next)) = (previous, next)
                        {
                            let budget_forces_switch = allowed_targets.is_some_and(|mask| {
                                mask & (1 << previous.selected_target().index()) == 0
                                    && mask & (1 << next.selected_target().index()) != 0
                            });
                            // Keep the RTP leg until the replacement has a qualified entry,
                            // but don't request enhancements that the hop cannot carry.
                            if previous.awaiting_entry() || budget_forces_switch {
                                return None;
                            }
                        }
                    }
                    ViewerDemand::Include => {}
                }
                Some(
                    branch
                        .filter
                        .as_ref()
                        .and_then(|branch| {
                            Projection::targets(context?, branch.requested_targets())
                        })
                        .unwrap_or(Projection::Whole),
                )
            })
            .reduce(Projection::union)
    }

    #[cfg(test)]
    fn accept_data_expectation(
        &mut self,
        now: Instant,
        expectation: DataExpectation,
        mut eligible: impl FnMut(FabricBranchHandle, Subscriber) -> bool,
    ) -> Result<ExpectationAdmission, ExpectationError> {
        self.accept_data_expectation_until(now, None, expectation, |key, destination| {
            eligible(key, destination).then_some(NonZeroU64::MIN)
        })
    }

    pub fn accept_data_expectation_until(
        &mut self,
        now: Instant,
        source_deadline: Option<Instant>,
        expectation: DataExpectation,
        eligible: impl FnMut(FabricBranchHandle, Subscriber) -> Option<NonZeroU64>,
    ) -> Result<ExpectationAdmission, ExpectationError> {
        self.accept_data_cohort(
            now,
            source_deadline,
            expectation,
            eligible,
            Vec::new,
            |_| {},
        )
    }

    pub fn accept_data_cohort(
        &mut self,
        now: Instant,
        source_deadline: Option<Instant>,
        expectation: DataExpectation,
        mut eligible: impl FnMut(FabricBranchHandle, Subscriber) -> Option<NonZeroU64>,
        shards: impl FnOnce() -> Vec<ChildCohort>,
        observe_reclaimed: impl FnMut(ReclaimedCohort),
    ) -> Result<ExpectationAdmission, ExpectationError> {
        if self.fenced || self.emission.profile() != Profile::Data {
            return Err(ExpectationError::Binding);
        }
        let branches = &self.branches;
        self.expectations.get_or_insert_with(Box::default).accept(
            now,
            source_deadline,
            expectation,
            || {
                branches.iter().filter_map(move |(key, branch)| {
                    eligible(key, branch.destination)
                        .map(|incarnation| ((key, branch.destination), incarnation))
                })
            },
            shards,
            observe_reclaimed,
        )
    }

    pub(super) fn attach_ordered_projection(&mut self, space: SubscriberSpace) {
        if self.emission.profile() == Profile::Data {
            self.ordered_projections.entry(space).or_default();
        }
    }

    pub(super) fn detach_ordered_projection(&mut self, space: SubscriberSpace) {
        self.ordered_projections.remove(&space);
        self.ordered_receivers
            .retain(|&(owner, _), _| owner != space);
    }

    pub fn register_ordered_receiver(
        &mut self,
        handle: FabricBranchHandle,
        destination: Subscriber,
        receiver: ReceiverObligation,
    ) -> bool {
        let space = destination.space();
        let key = (space, receiver);
        if !self.ordered_projections.contains_key(&space)
            || !self.authorizes(handle, destination)
            || self
                .ordered_receivers
                .get(&key)
                .is_some_and(|current| *current != (handle, destination))
        {
            return false;
        }
        let Some(branch) = self.branches.get_mut(handle) else {
            return false;
        };
        if branch
            .ordered_receiver
            .is_some_and(|current| current != receiver && current.generation >= receiver.generation)
        {
            return false;
        }
        if let Some(previous) = branch.ordered_receiver.replace(receiver) {
            self.ordered_receivers.remove(&(space, previous));
        }
        self.ordered_receivers.insert(key, (handle, destination));
        true
    }

    /// Install only the currently registered projection of the publisher's
    /// frozen cohort. Endpoint handoff still requires a current lease.
    pub fn project_data_expectation(
        &mut self,
        space: SubscriberSpace,
        now: Instant,
        expires: Instant,
        unit: DataExpectation,
        receivers: &[ReceiverObligation],
    ) -> Result<ExpectationAdmission, ExpectationError> {
        if receivers.is_empty() || receivers.len() > MAX_BRANCHES {
            return Err(ExpectationError::Capacity);
        }
        let projection = self
            .ordered_projections
            .get_mut(&space)
            .filter(|_| !self.fenced)
            .ok_or(ExpectationError::Binding)?;
        let index = &self.ordered_receivers;
        let admission = projection.accept(
            now,
            Some(expires),
            unit,
            || {
                receivers.iter().filter_map(|member| {
                    let &branch = index.get(&(space, *member))?;
                    Some((branch, member.generation))
                })
            },
            Vec::new,
            |_| {},
        )?;
        if admission == ExpectationAdmission::First
            && projection.deadline(space).is_some()
            && let Some(wake) = self
                .live_readiness
                .0
                .get(&space)
                .and_then(|lane| lane.wake.as_ref())
        {
            wake.update(true);
        }
        Ok(admission)
    }

    pub(super) fn enqueue_projected_repair(
        &mut self,
        space: SubscriberSpace,
        now: Instant,
        image: super::worker::OrderedRepairImage,
    ) -> RepairQueue {
        if now >= image.expires {
            return RepairQueue::Unavailable;
        }
        let Some(projection) = self.ordered_projections.get(&space) else {
            return RepairQueue::Unavailable;
        };
        let Some(&(branch, destination)) = self.ordered_receivers.get(&(space, image.receiver))
        else {
            return RepairQueue::Unavailable;
        };
        if projection
            .for_child(now, image.request.fragment.unit_seq, (branch, destination))
            .is_none()
        {
            return RepairQueue::Unavailable;
        }
        let target = RepairTarget {
            branch,
            destination,
            incarnation: image.receiver.generation,
        };
        self.enqueue_repair_image(
            now,
            target,
            image.request,
            image.sequence,
            image.packet,
            None,
        )
    }

    fn ordered(&self, space: SubscriberSpace) -> Option<&reliable::Expectations> {
        self.ordered_projections
            .get(&space)
            .or(self.expectations.as_deref())
    }

    fn ordered_mut(&mut self, space: SubscriberSpace) -> Option<&mut reliable::Expectations> {
        self.ordered_projections
            .get_mut(&space)
            .or(self.expectations.as_deref_mut())
    }

    pub fn permits_child_data(&self, now: Instant, unit: DataExpectation, port: ChildPort) -> bool {
        self.expectations
            .as_ref()
            .is_some_and(|expectations| expectations.permits_child_data(now, unit, port))
    }

    pub fn withdraw_child_receivers(
        &mut self,
        port: ChildPort,
        receiver: Option<ReceiverObligation>,
    ) {
        if let Some(expectations) = &mut self.expectations {
            expectations.withdraw_child_receivers(port, receiver);
        }
    }

    pub fn record_child_receipt(
        &mut self,
        now: Instant,
        port: ChildPort,
        unit: DataExpectation,
        receiver: ReceiverObligation,
    ) -> Option<ReceiptAcceptance> {
        if self.fenced {
            return None;
        }
        self.expectations
            .as_mut()?
            .record_child_port_receipt(now, port, unit, receiver)
    }

    pub fn child_repair_window(
        &self,
        now: Instant,
        port: ChildPort,
        receiver: ReceiverObligation,
        fragment: RepairFragment,
    ) -> Option<u16> {
        if self.fenced {
            return None;
        }
        self.expectations
            .as_ref()?
            .child_port_repair_window(now, port, receiver, fragment)
    }

    pub(super) fn initial_child_notices(
        &self,
        now: Instant,
        unit: DataExpectation,
    ) -> Vec<NoticeWork> {
        self.expectations
            .as_ref()
            .map_or_else(Vec::new, |ledger| ledger.initial_notices(now, unit))
    }

    pub fn child_notice_deadline(&self) -> Option<Instant> {
        self.expectations.as_ref()?.notice_deadline()
    }

    pub fn data_cohort_reclaim_deadline(&self) -> Option<Instant> {
        self.expectations.as_ref()?.cohort_reclaim_deadline()
    }

    pub fn reclaim_data_cohort(&mut self, now: Instant) -> Option<ReclaimedCohort> {
        self.expectations.as_mut()?.reclaim_cohort(now)
    }

    pub(super) fn next_child_notice(&self, now: Instant) -> Option<NoticeWork> {
        self.expectations.as_ref()?.next_notice(now)
    }

    pub(super) fn settle_child_notice(
        &mut self,
        now: Instant,
        work: NoticeWork,
        result: ExpectationWrite,
    ) {
        if let Some(ledger) = &mut self.expectations {
            ledger.settle_notice(now, work, result);
        }
    }

    /// The callback performs the current authorization check and write together.
    #[cfg(test)]
    fn handoff_data_expectation<T>(
        &self,
        now: Instant,
        unit_seq: u64,
        branch: FabricBranchHandle,
        destination: Subscriber,
        write_authorized: impl FnOnce(DataExpectation) -> Option<T>,
    ) -> Option<T> {
        if !self.authorizes(branch, destination) {
            return None;
        }
        let (expected, _) =
            self.expectations
                .as_ref()?
                .for_child(now, unit_seq, (branch, destination))?;
        write_authorized(expected)
    }

    pub fn repair_until(
        &self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
    ) -> Option<Instant> {
        if !self.authorizes(target.branch, target.destination) {
            return None;
        }
        self.ordered(target.destination.space())?.repair_until(
            now,
            request.fragment,
            (target.branch, target.destination),
            target.incarnation,
        )
    }

    pub fn has_media_position(&self, sequence: u64) -> bool {
        !self.fenced
            && self.emission.profile() != Profile::Data
            && self
                .fates
                .get(&sequence)
                .is_some_and(|frozen| frozen.live_arrival.is_some())
    }

    pub fn cached_peer_base(
        &self,
        sequence: u64,
        ingress: Option<NonZeroU64>,
        now: Instant,
    ) -> Option<(&OwnedPacket, Instant)> {
        if self.fates.get(&sequence)?.h264_base != BasePacket::Base {
            return None;
        }
        self.cached_peer_media(sequence, ingress, now)
    }

    pub fn cached_peer_media(
        &self,
        sequence: u64,
        ingress: Option<NonZeroU64>,
        now: Instant,
    ) -> Option<(&OwnedPacket, Instant)> {
        if self.fenced || self.emission.profile() == Profile::Data {
            return None;
        }
        let frozen = self.fates.get(&sequence)?;
        let arrival = frozen.live_arrival?;
        let expires = arrival.checked_add(MAX_REPAIR_LIFETIME)?;
        (now >= arrival
            && now < expires
            && frozen.live_ingress == ingress
            && frozen.packet.remaining_hops() != 0)
            .then_some((&frozen.packet, expires))
    }

    pub fn cached_data_position(
        &self,
        fragment: RepairFragment,
        fragment_count: u16,
        ingress: Option<NonZeroU64>,
        now: Instant,
    ) -> Option<u64> {
        use pulsebeam_proto::data_record::wire_identity;
        if self.fenced || self.emission.profile() != Profile::Data {
            return None;
        }
        let mut matches = self.fates.range(..).filter_map(|(&sequence, frozen)| {
            let arrival = frozen.live_arrival?;
            if now < arrival || now.saturating_duration_since(arrival) >= reliable::LIFETIME {
                return None;
            }
            if frozen.packet.remaining_hops() == 0 || frozen.live_ingress != ingress {
                return None;
            }
            let identity = wire_identity(frozen.packet.payload()).ok()?;
            let header = frozen.packet.header();
            (identity.unit_seq == fragment.unit_seq
                && identity.index == fragment.index
                && identity.count == fragment_count
                && header.marker == identity.final_fragment())
            .then_some(sequence)
        });
        let sequence = matches.next()?;
        matches.next().is_none().then_some(sequence)
    }

    pub fn cached_peer_data(
        &self,
        sequence: u64,
        fragment: RepairFragment,
        count: u16,
        ingress: Option<NonZeroU64>,
        now: Instant,
    ) -> Option<(&OwnedPacket, Instant)> {
        if self.cached_data_position(fragment, count, ingress, now)? != sequence {
            return None;
        }
        let frozen = self.fates.get(&sequence)?;
        Some((
            &frozen.packet,
            frozen.live_arrival?.checked_add(reliable::LIFETIME)?,
        ))
    }

    pub fn pending_repair_until(
        &self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
    ) -> Option<Instant> {
        let expectation = self.repair_until(now, target, request)?;
        let repairs = self.branches.get(target.branch)?.repairs.as_ref()?;
        if repairs.incarnation() != target.incarnation {
            return None;
        }
        let deadline = expectation.min(repairs.pending_until(request)?);
        (now < deadline).then_some(deadline)
    }

    pub fn arm_network_repair(&mut self, target: RepairTarget, request: RepairRequest) -> bool {
        self.data_repairs(target)
            .is_some_and(|repairs| repairs.arm_network_repair(request))
    }

    pub fn request_data_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
    ) -> RepairAdmission {
        let Some(until) = self.repair_until(now, target, request) else {
            return RepairAdmission::Ineligible;
        };
        self.branches
            .get_mut(target.branch)
            .map_or(RepairAdmission::Ineligible, |branch| {
                let repairs = branch
                    .repairs
                    .get_or_insert_with(|| Box::new(Repairs::new(target.incarnation)));
                if repairs.incarnation() != target.incarnation {
                    return RepairAdmission::Ineligible;
                }
                repairs.request(now, request, until)
            })
    }

    fn data_repairs(&mut self, target: RepairTarget) -> Option<&mut Repairs> {
        let branch = self.branches.get_mut(target.branch)?;
        if branch.destination != target.destination {
            return None;
        }
        branch
            .repairs
            .as_deref_mut()
            .filter(|repairs| repairs.incarnation() == target.incarnation)
    }

    pub fn cancel_data_repair(&mut self, target: RepairTarget, request: RepairRequest) -> bool {
        self.data_repairs(target)
            .is_some_and(|repairs| repairs.cancel(request))
    }

    #[cfg(test)]
    fn expire_data_repair(&mut self, now: Instant, target: RepairTarget) -> Option<RepairRequest> {
        let repairs = self.data_repairs(target)?;
        let (expires, request) = repairs.next_expiry()?;
        (now >= expires && repairs.cancel(request)).then_some(request)
    }

    #[cfg(test)]
    fn claim_data_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
        sequence: u64,
    ) -> bool {
        self.repair_until(now, target, request).is_some()
            && self
                .data_repairs(target)
                .is_some_and(|repairs| repairs.claim(now, request, sequence))
    }

    #[cfg(test)]
    fn handoff_data_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
        sequence: u64,
        write_authorized: impl FnOnce() -> bool,
    ) -> bool {
        self.repair_until(now, target, request).is_some()
            && self
                .data_repairs(target)
                .is_some_and(|repairs| repairs.handoff(now, request, sequence, write_authorized))
    }

    pub fn next_data_repair_expiry(
        &self,
        space: SubscriberSpace,
    ) -> Option<(Instant, RepairTarget, RepairRequest)> {
        self.branches
            .iter()
            .filter(|(_, branch)| branch.destination.space() == space)
            .filter_map(|(branch, bound)| {
                let repairs = bound.repairs.as_ref()?;
                let (expires, request) = repairs.next_expiry()?;
                let target = RepairTarget {
                    branch,
                    destination: bound.destination,
                    incarnation: repairs.incarnation(),
                };
                Some((expires, target, request))
            })
            .min_by_key(|(expires, _, request)| (*expires, request.id))
    }

    pub fn next_data_repair(&self, space: SubscriberSpace) -> Option<RepairWork> {
        self.branches
            .iter()
            .filter(|(_, branch)| branch.destination.space() == space)
            .filter_map(|(branch, bound)| {
                let repairs = bound.repairs.as_ref()?;
                let (due, expires, request, queued) = repairs.next()?;
                Some(RepairWork {
                    due,
                    expires,
                    request,
                    queued,
                    target: RepairTarget {
                        branch,
                        destination: bound.destination,
                        incarnation: repairs.incarnation(),
                    },
                })
            })
            .min_by_key(|work| (work.due, work.request.id))
    }

    pub fn defer_data_repair(&mut self, now: Instant, work: RepairWork) {
        if let Some(repairs) = self.data_repairs(work.target) {
            repairs.defer(now, work.request);
        }
    }

    pub fn claim_live_data(&mut self, now: Instant, fragment: RepairFragment, sequence: u64) {
        let root = self.expectations.as_deref();
        let projections = &self.ordered_projections;
        for (handle, branch) in &mut self.branches {
            if let Some(repairs) = &mut branch.repairs
                && let Some(request) = repairs.for_fragment(fragment)
                && branch
                    .queue
                    .iter()
                    .any(|queued| queued.sequence == sequence && queued.repair_only.is_none())
                && projections
                    .get(&branch.destination.space())
                    .or(root)
                    .is_some_and(|expected| {
                        expected
                            .repair_until(
                                now,
                                fragment,
                                (handle, branch.destination),
                                repairs.incarnation(),
                            )
                            .is_some()
                    })
            {
                repairs.claim(now, request, sequence);
            }
        }
    }

    pub fn repair_is_queued(&mut self, target: RepairTarget, request: RepairRequest) -> bool {
        self.data_repairs(target)
            .is_some_and(|repairs| repairs.is_queued(request))
    }

    pub fn claim_live_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
        sequence: u64,
    ) {
        if self.repair_until(now, target, request).is_none() {
            return;
        }
        if let Some(branch) = self.branches.get_mut(target.branch)
            && branch
                .queue
                .iter()
                .any(|queued| queued.sequence == sequence && queued.repair_only.is_none())
            && let Some(repairs) = &mut branch.repairs
        {
            repairs.claim(now, request, sequence);
        }
    }

    pub fn enqueue_data_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
        sequence: u64,
    ) -> RepairQueue {
        let Some(frozen) = self
            .fates
            .get(&sequence)
            .filter(|frozen| frozen.live_arrival.is_some())
        else {
            return RepairQueue::Unavailable;
        };
        if !pulsebeam_proto::data_record::wire_identity(frozen.packet.payload()).is_ok_and(
            |identity| {
                identity.unit_seq == request.fragment.unit_seq
                    && identity.index == request.fragment.index
            },
        ) {
            return RepairQueue::Unavailable;
        }
        let hops = frozen.packet.remaining_hops();
        self.enqueue_known_repair(now, target, request, sequence, hops, None)
    }

    pub fn enqueue_network_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        demand: Demand,
        packet: OwnedPacket,
        parent: NonZeroU64,
    ) -> RepairQueue {
        self.enqueue_repair_image(
            now,
            target,
            demand.request,
            demand.sequence,
            packet,
            Some(parent),
        )
    }

    pub fn enqueue_repair_image(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
        sequence: u64,
        packet: OwnedPacket,
        ingress: Option<NonZeroU64>,
    ) -> RepairQueue {
        let [a, b, c, d, ..] = sequence.to_le_bytes();
        if self.pending_repair_until(now, target, request).is_none()
            || !self.emission.accepts(&packet)
            || packet.header().sequence != u32::from_le_bytes([a, b, c, d])
        {
            return RepairQueue::Unavailable;
        }
        let valid_fragment = pulsebeam_proto::data_record::wire_identity(packet.payload())
            .is_ok_and(|identity| {
                identity.unit_seq == request.fragment.unit_seq
                    && identity.index == request.fragment.index
                    && packet.header().marker == identity.final_fragment()
                    && self
                        .ordered(target.destination.space())
                        .and_then(|expectations| {
                            expectations.for_child(
                                now,
                                identity.unit_seq,
                                (target.branch, target.destination),
                            )
                        })
                        .is_some_and(|(unit, _)| unit.fragment_count == identity.count)
            });
        if !valid_fragment
            || !self
                .branches
                .get(target.branch)
                .and_then(|branch| branch.repairs.as_ref())
                .is_some_and(|repairs| repairs.can_claim(now, request, sequence))
        {
            return RepairQueue::Unavailable;
        }
        let high = self.high.map_or(sequence, |old| old.max(sequence));
        let oldest = high.saturating_sub(POSITIONS - 1);
        if sequence < oldest {
            return RepairQueue::Unavailable;
        }
        let hops = packet.remaining_hops();
        if let Some(original) = self.fates.get(&sequence) {
            if !original.packet.same_content(&packet) {
                return RepairQueue::Unavailable;
            }
        } else {
            self.retire_before(oldest);
            self.fates.insert(
                sequence,
                MediaFate {
                    packet,
                    capture: None,
                    sender_ntp: None,
                    live_arrival: None,
                    ready_at: None,
                    live_ingress: None,
                    omitted: None,
                    projection: None,
                    h264_base: BasePacket::Unknown,
                    endpoint_original: false,
                },
            );
        }
        self.high = Some(high);
        self.enqueue_known_repair(now, target, request, sequence, hops, ingress)
    }

    fn enqueue_known_repair(
        &mut self,
        now: Instant,
        target: RepairTarget,
        request: RepairRequest,
        sequence: u64,
        hops: u8,
        ingress: Option<NonZeroU64>,
    ) -> RepairQueue {
        if self.repair_until(now, target, request).is_none() {
            return RepairQueue::Unavailable;
        }
        let Some(high) = self.high else {
            return RepairQueue::Unavailable;
        };
        let Some(branch) = self.branches.get_mut(target.branch) else {
            return RepairQueue::Unavailable;
        };
        branch.discard_stale(now, &self.fates, |_| true);
        let was_empty = branch.queue.is_empty();
        let Some(repairs) = &mut branch.repairs else {
            return RepairQueue::Unavailable;
        };
        if repairs.incarnation() != target.incarnation || !repairs.can_claim(now, request, sequence)
        {
            return RepairQueue::Unavailable;
        }
        if let Some(queued) = branch
            .queue
            .iter_mut()
            .find(|queued| queued.sequence == sequence)
        {
            if queued.repair_only.is_some() {
                queued.repair_only = Some(request);
                queued.ingress = ingress;
            }
        } else {
            let mut enqueue = || {
                branch
                    .queue
                    .try_push(Queued {
                        sequence,
                        output_position: sequence,
                        queued_at: now,
                        repair_only: Some(request),
                        hops,
                        ingress,
                        selection: pulsebeam_core::dd::output::Mode::Whole,
                        entry: false,
                        splice_from: None,
                        frame: None,
                    })
                    .is_ok()
            };
            match branch.admissions.offer(high, sequence, &mut enqueue) {
                LiveOffer::Enqueued => {}
                LiveOffer::Duplicate => {
                    if !enqueue() {
                        return RepairQueue::Backpressured;
                    }
                }
                LiveOffer::Refused => return RepairQueue::Backpressured,
                LiveOffer::Stale | LiveOffer::AheadOfSource => return RepairQueue::Unavailable,
            }
        }
        if repairs.claim(now, request, sequence) {
            branch.signal_live_readiness(target.branch, was_empty, &mut self.live_readiness);
            RepairQueue::Queued
        } else {
            RepairQueue::Unavailable
        }
    }

    #[cfg(test)]
    pub fn admit_data<W: Into<DataWrite>>(
        &mut self,
        now: Instant,
        handle: FabricBranchHandle,
        destination: Subscriber,
        current_incarnation: Option<NonZeroU64>,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
        write: impl FnOnce(u64, PacketView<'_>, Option<RepairRequest>) -> W,
    ) -> Option<DataHandoff> {
        let (offer, admission) =
            self.prepare_data(now, handle, destination, current_incarnation, permits)?;
        admission.settle(write(offer.sequence, offer.packet, offer.repair).into())
    }

    pub fn prepare_data(
        &mut self,
        now: Instant,
        handle: FabricBranchHandle,
        destination: Subscriber,
        current_incarnation: Option<NonZeroU64>,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
    ) -> Option<(DataOffer<'_>, DataAdmission<'_>)> {
        if self.emission.profile() != Profile::Data || !self.authorizes(handle, destination) {
            return None;
        }
        let expectations = self
            .ordered_projections
            .get(&destination.space())
            .or(self.expectations.as_deref());
        let branch = self.branches.get_mut(handle)?;
        loop {
            branch.discard_stale(now, &self.fates, &permits);
            let (position, front) = branch.queue.peek()?;
            let (sequence, repair_only, hops, ingress) =
                (front.sequence, front.repair_only, front.hops, front.ingress);
            let claim = branch.repairs.as_ref().and_then(|repairs| {
                let request = repairs.queued(now, sequence)?;
                Some((
                    RepairTarget {
                        branch: handle,
                        destination,
                        incarnation: repairs.incarnation(),
                    },
                    request,
                ))
            });
            let repair = claim.and_then(|(target, request)| {
                expectations?
                    .repair_until(
                        now,
                        request.fragment,
                        (target.branch, target.destination),
                        target.incarnation,
                    )
                    .map(|until| (request, until))
            });
            let request = repair.map(|(request, _)| request);
            if repair_only.is_some() && repair_only != request {
                branch.discard_front();
                continue;
            }
            let frozen = self.fates.get(&sequence)?;
            let packet = frozen.packet.arrival_view(hops)?;
            let expires = if repair_only.is_some() {
                repair?.1
            } else {
                let expires = frozen.live_arrival?.checked_add(MAX_AGE)?;
                repair.map_or(expires, |(_, until)| expires.min(until))
            };
            if let Some(current) = current_incarnation
                && !pulsebeam_proto::data_record::wire_identity(packet.payload()).is_ok_and(
                    |identity| {
                        expectations
                            .and_then(|expected| {
                                expected.for_child(now, identity.unit_seq, (handle, destination))
                            })
                            .is_some_and(|(unit, incarnation)| {
                                current == incarnation && unit.fragment_count == identity.count
                            })
                    },
                )
            {
                branch.discard_front();
                continue;
            }
            return Some((
                DataOffer {
                    sequence,
                    packet,
                    repair: request,
                    ingress,
                    expires,
                },
                DataAdmission {
                    branch,
                    receipt: DataReceipt {
                        branch: handle,
                        destination,
                        position,
                        request,
                    },
                    at: now,
                },
            ));
        }
    }

    pub fn settle_data(
        &mut self,
        receipt: DataReceipt,
        at: Instant,
        result: DataWrite,
    ) -> Option<DataHandoff> {
        if !self.authorizes(receipt.branch, receipt.destination) {
            return None;
        }
        let branch = self.branches.get_mut(receipt.branch)?;
        receipt.settle(branch, at, result)
    }

    pub fn data_expectation_written(
        &mut self,
        now: Instant,
        unit: DataExpectation,
        branch: FabricBranchHandle,
        destination: Subscriber,
        incarnation: NonZeroU64,
    ) -> bool {
        self.authorizes(branch, destination)
            && self
                .ordered_projections
                .get_mut(&destination.space())
                .or(self.expectations.as_deref_mut())
                .is_some_and(|ordered| {
                    ordered.expectation_written(now, unit, (branch, destination), incarnation)
                })
    }

    pub fn data_propagation_deadline(&self, space: SubscriberSpace) -> Option<Instant> {
        self.ordered(space)?.deadline(space)
    }

    pub fn tick_data_propagation(
        &mut self,
        space: SubscriberSpace,
        now: Instant,
        write: impl FnOnce(
            FabricBranchHandle,
            Subscriber,
            DataExpectation,
            NonZeroU64,
        ) -> ExpectationWrite,
    ) -> Option<PropagationStep> {
        let branches = &self.branches;
        let fenced = self.fenced;
        self.ordered_projections
            .get_mut(&space)
            .or(self.expectations.as_deref_mut())?
            .tick(space, now, |(branch, destination), unit, incarnation| {
                if fenced
                    || branches
                        .get(branch)
                        .is_none_or(|live| live.destination != destination)
                {
                    ExpectationWrite::Revoked
                } else {
                    write(branch, destination, unit, incarnation)
                }
            })
    }

    pub fn settle_data_propagation(
        &mut self,
        now: Instant,
        unit: DataExpectation,
        branch: FabricBranchHandle,
        destination: Subscriber,
        outcome: PropagationOutcome,
    ) -> bool {
        self.authorizes(branch, destination)
            && self
                .ordered_mut(destination.space())
                .is_some_and(|ledger| ledger.settle(now, unit, (branch, destination), outcome))
    }

    pub fn record_data_receipt(
        &mut self,
        now: Instant,
        unit: DataExpectation,
        branch: FabricBranchHandle,
        destination: Subscriber,
        branch_incarnation: NonZeroU64,
    ) -> Option<ReceiptAcceptance> {
        if !self.authorizes(branch, destination) {
            return None;
        }
        self.ordered_mut(destination.space())?.record_receipt(
            now,
            unit,
            (branch, destination),
            branch_incarnation,
        )
    }

    pub fn data_delivery_deadline(&self, space: SubscriberSpace) -> Option<Instant> {
        self.ordered(space)?.delivery_deadline()
    }

    pub fn tick_data_delivery(
        &mut self,
        space: SubscriberSpace,
        now: Instant,
        write: impl FnOnce(DeliveryReport) -> ExpectationWrite,
    ) -> Option<()> {
        self.ordered_mut(space)?.tick_delivery(now, write)
    }

    pub fn branch_for(&self, destination: Subscriber) -> Option<FabricBranchHandle> {
        self.branches
            .iter()
            .find_map(|(handle, branch)| (branch.destination == destination).then_some(handle))
    }

    pub fn branch_for_target(
        &self,
        destination: Subscriber,
        target: Option<DecodeTarget>,
    ) -> Option<FabricBranchHandle> {
        self.branches.iter().find_map(|(handle, branch)| {
            (branch.destination == destination
                && branch
                    .filter
                    .as_deref()
                    .map(FilteredBranch::selected_target)
                    == target)
                .then_some(handle)
        })
    }

    pub fn retain_destinations(&mut self, mut authorized: impl FnMut(Subscriber) -> bool) {
        self.branches.retain(|_, branch| {
            if authorized(branch.destination) {
                return true;
            }
            if let Some(receiver) = branch.ordered_receiver {
                self.ordered_receivers
                    .remove(&(branch.destination.space(), receiver));
            }
            self.live_readiness.uninstall(branch.destination);
            false
        });
        for lane in self.live_readiness.0.values_mut() {
            lane.retain(|&handle| self.branches.contains_key(handle));
        }
    }

    pub fn branch_authority(
        &mut self,
        handle: FabricBranchHandle,
        destination: Subscriber,
    ) -> Option<BranchAuthority> {
        let branch = self.branches.get_mut(handle)?;
        if branch.destination != destination {
            return None;
        }
        let fence = branch
            .output
            .get_or_insert_with(|| BranchFence(CancellationToken::new()));
        Some(BranchAuthority(fence.0.clone()))
    }

    pub fn authorizes(&self, handle: FabricBranchHandle, destination: Subscriber) -> bool {
        !self.fenced
            && self
                .branches
                .get(handle)
                .is_some_and(|branch| branch.destination == destination)
    }

    pub fn lose_output_context(
        &mut self,
        handle: FabricBranchHandle,
        destination: Subscriber,
    ) -> bool {
        if !self.authorizes(handle, destination) || self.evidence.is_none() {
            return false;
        }
        let Some(branch) = self.branches.get_mut(handle) else {
            return false;
        };
        if branch.dd_reset == self.high {
            return false;
        }
        branch.reset_dd_output(self.high)
    }

    pub fn awaiting_entry(
        &self,
        mut authorized: impl FnMut(FabricBranchHandle, Subscriber) -> bool,
    ) -> Option<(FabricBranchHandle, Subscriber)> {
        if self.fenced {
            return None;
        }
        self.branches.iter().find_map(|(handle, branch)| {
            (branch
                .filter
                .as_ref()
                .is_some_and(|filter| filter.awaiting_entry())
                && authorized(handle, branch.destination))
            .then_some((handle, branch.destination))
        })
    }

    pub fn retire_branch(&mut self, handle: FabricBranchHandle) -> bool {
        let Some(branch) = self.branches.remove(handle) else {
            return false;
        };
        if let Some(receiver) = branch.ordered_receiver {
            self.ordered_receivers
                .remove(&(branch.destination.space(), receiver));
        }
        self.live_readiness.remove(handle, &branch);
        true
    }

    pub fn branch_has_pending(&self, handle: FabricBranchHandle, subscriber: Subscriber) -> bool {
        self.branches
            .get(handle)
            .is_some_and(|branch| branch.destination == subscriber && !branch.queue.is_empty())
    }

    /// Bind readiness to the consumer's alias for this source, independently
    /// of the source handle used by the publisher and by other consumers.
    pub fn bind_ready_port(
        &mut self,
        space: SubscriberSpace,
        port: &ReadyPort,
        alias: SourceHandle,
    ) {
        let Some(lane) = self.live_readiness.0.get_mut(&space) else {
            return;
        };
        if lane.wake.is_none() {
            lane.wake = port.bind(alias);
            if let Some(wake) = &lane.wake
                && !lane.pending.is_empty()
            {
                wake.update(true);
            }
        }
    }

    pub fn enable_worker_refresh(&mut self, space: SubscriberSpace) {
        if let Some(lane) = self.live_readiness.0.get_mut(&space) {
            lane.refresh_enabled = true;
        }
    }

    pub fn take_worker_refresh(&mut self, space: SubscriberSpace) -> bool {
        let Some(lane) = self.live_readiness.0.get_mut(&space) else {
            return false;
        };
        let pending = std::mem::take(&mut lane.refresh_pending);
        lane.clear_if_drained();
        pending
    }

    /// Consume an exact live-input edge, not the queued packet. Entry waits
    /// re-arm on new queued input; transport waits re-arm on writability.
    pub fn pop_live_readiness(
        &mut self,
        space: SubscriberSpace,
    ) -> Option<(FabricBranchHandle, Subscriber)> {
        let lane = self.live_readiness.0.get_mut(&space)?;
        while let Some(handle) = lane.pending.pop_front() {
            let Some(branch) = self.branches.get_mut(handle) else {
                continue;
            };
            branch.live_ready_pending = false;
            if !branch.queue.is_empty() {
                lane.clear_if_drained();
                return Some((handle, branch.destination));
            }
        }
        lane.clear_if_drained();
        None
    }

    /// Accept an owned canonical attempt from the installed source. The
    /// extended source sequence comes from the source owner, not the wire PT
    /// or the destination. A retry cannot refresh the first copy's lifetime.
    #[cfg(test)]
    pub fn offer(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) -> Result<Offers, Rejection> {
        self.publish(now, arrival, sequence, packet, None)
    }

    pub fn publish(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
        ready_at: Option<std::time::Instant>,
    ) -> Result<Offers, Rejection> {
        self.offer_from(
            now,
            arrival,
            sequence,
            Some(packet),
            OfferOrigin::Local(ready_at),
            None,
        )
    }

    pub fn has_media_identity(&self) -> bool {
        self.media_identity.is_some()
    }

    pub fn bind_media_identity(&mut self, identity: MediaIdentity) -> bool {
        if self.fenced
            || self.high.is_some()
            || self.media_identity.is_some()
            || self.emission.profile() != identity.profile()
        {
            return false;
        }
        self.media_identity = Some(Box::new(identity));
        true
    }

    pub fn admit_media_copy(
        &mut self,
        now: Instant,
        arrival: std::time::Instant,
        position: Position,
        media: Input<'_>,
        peer_repair: bool,
    ) -> Result<IdentityAdmission, Rejection> {
        if self.fenced {
            return Err(Rejection::Fenced);
        }
        let identity = self.media_identity.as_mut().ok_or(Rejection::Binding)?;
        let originals = &self.fates;
        let admitted = identity.admit(now.into(), arrival, position, media, |sequence| {
            originals.get(&sequence).map(|frozen| &frozen.packet)
        });
        let admitted = match admitted {
            Ok(admitted) => admitted,
            Err(Rejected::Conflict) => {
                self.fence();
                return Err(Rejection::Conflict);
            }
            Err(Rejected::Wire(WireError::Oversize)) => return Err(Rejection::Oversize),
            Err(_) => return Err(Rejection::Stale),
        };
        // RTP copy recognition and peer repair have independent windows.
        // Advancing the former must not discard an entitled peer original.
        let identity_floor = identity.oldest();
        if !peer_repair {
            self.retire_before(identity_floor);
        }
        Ok(admitted)
    }

    pub fn publish_endpoint_media(
        &mut self,
        now: Instant,
        arrival: Instant,
        ready_at: std::time::Instant,
        sequence: u64,
        original: Option<OwnedPacket>,
    ) -> Result<(u8, Offers), Rejection> {
        let admitted_endpoint = original
            .as_ref()
            .map(|packet| (sequence, packet.payload().len()));
        let mut report = self.offer_from(
            now,
            arrival,
            sequence,
            original,
            OfferOrigin::Local(Some(ready_at)),
            None,
        )?;
        report.admitted_endpoint = admitted_endpoint;
        let hops = self
            .fates
            .get(&sequence)
            .ok_or(Rejection::Stale)?
            .packet
            .remaining_hops();
        Ok((hops, report))
    }

    pub(super) fn fence(&mut self) {
        self.fenced = true;
        self.fates.clear();
        self.branches.clear();
        self.ordered_receivers.clear();
        self.live_readiness.0.clear();
    }

    pub fn retain_endpoint_data(&mut self, sequence: u64, packet: OwnedPacket) {
        debug_assert!(self.emission.accepts(&packet));
        debug_assert!(self.fates.get(&sequence).is_none());
        self.fates.insert(
            sequence,
            MediaFate {
                packet,
                capture: None,
                sender_ntp: None,
                live_arrival: None,
                ready_at: None,
                live_ingress: None,
                omitted: None,
                projection: None,
                h264_base: BasePacket::Unknown,
                endpoint_original: true,
            },
        );
    }

    pub fn endpoint_data(&self, sequence: u64) -> Option<&OwnedPacket> {
        self.fates
            .get(&sequence)
            .filter(|frozen| frozen.endpoint_original)
            .map(|frozen| &frozen.packet)
    }

    pub fn release_endpoint_data(&mut self, sequence: u64) {
        if let Some(frozen) = self.fates.get_mut(&sequence) {
            // Endpoint unit closure revokes live and repair work for this original.
            if frozen.endpoint_original {
                self.fates.remove(&sequence);
            }
        }
    }

    fn retire_before(&mut self, oldest: u64) {
        self.fates
            .retire_before(oldest, |fate| fate.endpoint_original);
    }

    pub fn offer_retained_data(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
    ) -> Result<Offers, Rejection> {
        self.endpoint_data(sequence).ok_or(Rejection::Stale)?;
        self.offer_from(now, arrival, sequence, None, OfferOrigin::Local(None), None)
    }

    fn offer_from(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: Option<OwnedPacket>,
        origin: OfferOrigin,
        observe_first_vp9: Option<fn(u64, Option<u64>)>,
    ) -> Result<Offers, Rejection> {
        let (ingress, omitted, ready_at) = match origin {
            OfferOrigin::Local(ready_at) => (None, None, ready_at),
            OfferOrigin::Network { ingress, omitted } => (Some(ingress), omitted, None),
        };
        if self.fenced {
            return Err(Rejection::Fenced);
        }
        #[allow(
            clippy::cast_possible_truncation,
            reason = "Fabric wire carries only the low 32 bits"
        )]
        let wire_sequence = sequence as u32;
        if packet.as_ref().is_some_and(|packet| {
            packet.header().sequence != wire_sequence || !self.emission.accepts(packet)
        }) {
            return Err(Rejection::Binding);
        }
        if now < arrival || now.saturating_duration_since(arrival) >= MAX_AGE {
            return Err(Rejection::Stale);
        }
        let high = self.high.map_or(sequence, |high| high.max(sequence));
        let oldest = high.saturating_sub(POSITIONS - 1);
        if sequence < oldest {
            return Err(Rejection::Stale);
        }
        let original = self.fates.get(&sequence);
        if let Some(original) = original {
            if original.live_arrival.is_some() && !original.live(now) {
                return Err(Rejection::Stale);
            }
            if packet
                .as_ref()
                .is_some_and(|packet| !original.packet.same_content(packet))
            {
                self.fence();
                return Err(Rejection::Conflict);
            }
        }
        let image = packet
            .as_ref()
            .or_else(|| original.map(|frozen| &frozen.packet))
            .ok_or(Rejection::Stale)?;
        let hops = image.remaining_hops();
        let arrival = original
            .and_then(|frozen| frozen.live_arrival)
            .unwrap_or(arrival);
        let work = LiveWork::new(high, sequence, arrival, hops).ok_or(Rejection::Stale)?;
        // Stock AV1 needs ordered DD even on whole-stream branches. A protected
        // H264 branch also needs ordered output to compact authenticated gaps
        // without changing any RTP positions it has already committed.
        let protected_omissions = self.emission.profile() == Profile::H264 && omitted.is_some();
        if protected_omissions && let Some(evidence) = &mut self.evidence {
            evidence.protected_omissions = true;
        }
        let ordered = self.evidence.as_ref().is_some_and(|evidence| {
            evidence.protected_omissions
                || self.emission.profile() == Profile::Av1
                || (self.emission.selects_dd_encoding() || !self.branches.is_empty())
                    && self.branches.values().all(Branch::requires_dd)
        });
        let qualified = if ordered {
            None
        } else if let Some(evidence) = &mut self.evidence {
            evidence.qualify_position(sequence, image, self.media_identity.as_deref(), omitted)?
        } else {
            None
        };
        let dd_structure = self
            .high
            .is_none_or(|old| old < sequence)
            .then(|| {
                qualified
                    .as_ref()
                    .and_then(|dd| dd_structure(self.emission, dd))
            })
            .flatten();
        let new_live = original.is_none_or(|frozen| frozen.live_arrival.is_none());
        let mut dd_sample = DecodeTargetSample::None;
        if new_live && self.emission.selects_dd_encoding() && !ordered {
            dd_sample.record(
                sequence,
                qualified.as_ref(),
                self.evidence.as_ref().map(|evidence| &evidence.dd),
                self.emission,
                image.payload().len(),
            );
        }
        if new_live {
            let projection = vp9_projection(self.emission.profile(), qualified.as_ref());
            let h264_base = qualify_h264_base(
                self.emission.profile(),
                self.evidence.as_ref().map(|evidence| &evidence.dd),
                qualified.as_ref(),
            );
            self.retire_before(oldest);
            if let Some(frozen) = self.fates.get_mut(&sequence) {
                frozen.live_arrival = Some(arrival);
                frozen.ready_at = ready_at;
                frozen.live_ingress = ingress;
                frozen.omitted = omitted;
                frozen.projection = projection;
                frozen.h264_base = h264_base;
                if !frozen.endpoint_original
                    && let Some(packet) = packet
                {
                    frozen.packet = packet;
                }
            } else {
                self.fates.insert(
                    sequence,
                    MediaFate {
                        packet: packet.ok_or(Rejection::Stale)?,
                        capture: None,
                        sender_ntp: None,
                        live_arrival: Some(arrival),
                        ready_at,
                        live_ingress: ingress,
                        omitted,
                        projection,
                        h264_base,
                        endpoint_original: false,
                    },
                );
            }
        } else if protected_omissions
            && self.evidence.as_ref().is_some_and(|evidence| {
                evidence
                    .ordered_through
                    .is_none_or(|through| through < sequence)
            })
            && let Some(frozen) = self.fates.get_mut(&sequence)
        {
            // The full path may have queued this same carrier first. Only
            // enrich an uncommitted match, after checking its immutable body.
            let start = |run: Option<OmissionRun>| {
                run.and_then(|run| run.positions(sequence))
                    .map_or(sequence, |range| range.start)
            };
            if start(omitted) < start(frozen.omitted) {
                frozen.omitted = omitted;
            }
        }
        self.high = Some(high);
        if let Some(observe) = observe_first_vp9
            && self.emission.profile() == Profile::Vp9
            && new_live
            && ingress.is_some()
        {
            observe(
                sequence,
                self.evidence.as_ref().and_then(|dd| dd.ordered_through),
            );
        }
        if ordered {
            let late_h264 = new_live
                && ingress.is_some()
                && self.evidence.as_ref().is_some_and(|dd| {
                    dd.protected_omissions
                        && dd.ordered_through.is_some_and(|through| sequence < through)
                });
            let mut report = self.offer_ordered_dd(now, high);
            if late_h264 {
                for (handle, branch) in &mut self.branches {
                    branch.discard_stale(now, &self.fates, |_| true);
                    let empty = branch.queue.is_empty();
                    branch.offer_missing(now, work, ingress, &mut report);
                    branch.signal_live_readiness(handle, empty, &mut self.live_readiness);
                }
            }
            return Ok(report);
        }
        if let Some(evidence) = &mut self.evidence {
            evidence.ordered_through = Some(high);
        }
        let mut report = Offers {
            dd_structure,
            dd_sample,
            ..Offers::default()
        };
        let data = (!self.ordered_projections.is_empty())
            .then(|| self.fates.get(&sequence))
            .flatten()
            .and_then(|frozen| {
                pulsebeam_proto::data_record::wire_identity(frozen.packet.payload()).ok()
            });
        for (handle, branch) in &mut self.branches {
            if let Some(projection) = self.ordered_projections.get(&branch.destination.space())
                && !data.is_some_and(|identity| {
                    projection
                        .for_child(now, identity.unit_seq, (handle, branch.destination))
                        .is_some_and(|(unit, generation)| {
                            unit.fragment_count == identity.count
                                && branch
                                    .ordered_receiver
                                    .is_some_and(|token| token.generation == generation)
                        })
                })
            {
                continue;
            }
            branch.discard_stale(now, &self.fates, |_| true);
            let empty = branch.queue.is_empty();
            let needs_refresh = (report.awaiting_entry, report.suspended);
            branch.offer(
                now,
                work,
                ingress,
                qualified.as_ref(),
                sequence == high,
                &mut report,
            );
            if needs_refresh != (report.awaiting_entry, report.suspended) {
                self.live_readiness.signal_refresh(branch.destination);
            }
            branch.signal_live_readiness(handle, empty, &mut self.live_readiness);
        }
        Ok(report)
    }

    fn offer_ordered_dd(&mut self, now: Instant, high: u64) -> Offers {
        let mut report = Offers::default();
        let Some(evidence) = &mut self.evidence else {
            return report;
        };
        for _ in 0..=DD_REORDER_POSITIONS {
            let next = match evidence.ordered_through {
                Some(previous) => match previous.checked_add(1) {
                    Some(next) => next,
                    None => break,
                },
                None => high,
            };
            let Some((&position, frozen)) = self
                .fates
                .range(next..)
                .find(|(_, frozen)| frozen.live_arrival.is_some())
            else {
                break;
            };
            let Some(arrival) = frozen.live_arrival else {
                break;
            };
            let skipped = frozen
                .omitted
                .and_then(|run| run.positions(position))
                .map_or(0, |proof| position.saturating_sub(proof.start.max(next)));
            let omitted = position > next && skipped == position.saturating_sub(next);
            let padding_only = position > next
                && self
                    .media_identity
                    .as_ref()
                    .is_some_and(|identity| identity.covers_padding(next..position));
            if position != next
                && !omitted
                && !padding_only
                && high.saturating_sub(next) < DD_REORDER_POSITIONS
                && now.saturating_duration_since(arrival) < DD_REORDER_WAIT
            {
                break;
            }

            evidence.ordered_through = Some(position);
            if !frozen.live(now) {
                evidence.dd.missing(position);
                continue;
            }
            let qualified = evidence
                .qualify_position(
                    position,
                    &frozen.packet,
                    self.media_identity.as_deref(),
                    frozen.omitted,
                )
                .ok()
                .flatten();
            if self.emission.selects_dd_encoding() {
                report.dd_sample.record(
                    position,
                    qualified.as_ref(),
                    Some(&evidence.dd),
                    self.emission,
                    frozen.packet.payload().len(),
                );
            }
            if let Some(facts) = qualified
                .as_ref()
                .and_then(|dd| dd_structure(self.emission, dd))
            {
                report.dd_structure = Some(facts);
            }
            let Some(work) = LiveWork::new(high, position, arrival, frozen.packet.remaining_hops())
            else {
                continue;
            };
            for (handle, branch) in &mut self.branches {
                branch.discard_stale(now, &self.fates, |_| true);
                let empty = branch.queue.is_empty();
                if evidence.protected_omissions && !padding_only {
                    branch.reserve_missing(now, next..position.saturating_sub(skipped));
                }
                if skipped != 0 && (omitted || evidence.protected_omissions) {
                    branch.omitted = branch.omitted.saturating_add(skipped);
                    branch.last_omitted = position.checked_sub(1);
                }
                let needs_refresh = (report.awaiting_entry, report.suspended);
                branch.offer(
                    now,
                    work,
                    frozen.live_ingress,
                    qualified.as_ref(),
                    true,
                    &mut report,
                );
                if needs_refresh != (report.awaiting_entry, report.suspended) {
                    self.live_readiness.signal_refresh(branch.destination);
                }
                branch.signal_live_readiness(handle, empty, &mut self.live_readiness);
            }
            if let Some(frozen) = self.fates.get_mut(&position) {
                frozen.projection = vp9_projection(self.emission.profile(), qualified.as_ref());
                frozen.h264_base = qualify_h264_base(
                    self.emission.profile(),
                    Some(&evidence.dd),
                    qualified.as_ref(),
                );
            }
        }
        report
    }

    pub fn publish_network(
        &mut self,
        now: Instant,
        offer: NetworkOffer,
        observe_first_vp9: Option<fn(u64, Option<u64>)>,
    ) -> Result<(u64, Offers), Rejection> {
        self.offer_from(
            now,
            offer.arrival,
            offer.position,
            Some(offer.packet),
            OfferOrigin::Network {
                ingress: offer.ingress,
                omitted: offer.omitted,
            },
            observe_first_vp9,
        )
        .map(|offers| (offer.position, offers))
    }

    #[cfg(test)]
    pub fn offer_bound_network(
        &mut self,
        now: Instant,
        arrival: Instant,
        position: u64,
        ingress: NonZeroU64,
        packet: OwnedPacket,
        omitted: Option<OmissionRun>,
    ) -> Result<(u64, Offers), Rejection> {
        self.publish_network(
            now,
            NetworkOffer {
                arrival,
                position,
                ingress,
                omitted,
                packet,
            },
            None,
        )
    }

    pub fn attach_sender_ntp(&mut self, sequence: u64, arrival: Instant, ntp: u64) {
        if let Some(frozen) = self.fates.get_mut(&sequence)
            && frozen.live_arrival == Some(arrival)
            && frozen.live_ingress.is_none()
            && frozen.sender_ntp.is_none()
        {
            frozen.sender_ntp = Some(ntp);
        }
    }

    pub fn attach_network_capture(
        &mut self,
        sequence: u64,
        ingress: NonZeroU64,
        arrival: Instant,
        capture: pulsebeam_clock::deadline::Timing,
    ) {
        if let Some(frozen) = self.fates.get_mut(&sequence)
            && frozen.live_ingress == Some(ingress)
            && frozen.live_arrival == Some(arrival)
            && frozen.capture.is_none()
        {
            frozen.capture = Some(capture);
        }
    }

    #[cfg(test)]
    pub fn offer_network(
        &mut self,
        now: Instant,
        arrival: Instant,
        anchor: u64,
        ingress: NonZeroU64,
        packet: OwnedPacket,
    ) -> Result<(u64, Offers), Rejection> {
        const CYCLE: u64 = 1 << 32;
        const MASK: u64 = CYCLE - 1;
        let high = if self.emission.profile() == Profile::Data {
            self.high.map_or(anchor, |high| high.max(anchor))
        } else {
            self.high.unwrap_or(anchor)
        };
        let ahead = u64::from(packet.header().sequence).wrapping_sub(high & MASK) & MASK;
        let sequence = if ahead < POSITIONS {
            high.checked_add(ahead)
        } else {
            let behind = CYCLE.saturating_sub(ahead);
            if behind >= POSITIONS {
                return Err(Rejection::Stale);
            }
            high.checked_sub(behind)
        }
        .ok_or(Rejection::Stale)?;
        self.offer_bound_network(now, arrival, sequence, ingress, packet, None)
    }

    pub fn live_sequence_anchor(&self, now: Instant) -> Option<u64> {
        let high = self.high?;
        (!self.fenced && self.fates.get(&high).is_some_and(|frozen| frozen.live(now)))
            .then_some(high)
    }

    pub fn transit(&self, sequence: u64, hops: u8) -> Option<Transit<'_>> {
        let frozen = self.fates.get(&sequence)?;
        Some(Transit {
            sender_ntp: frozen.sender_ntp,
            work: LiveWork::new(self.high?, sequence, frozen.live_arrival?, hops)?,
            packet: frozen.packet.arrival_view(hops)?,
            projection: frozen.projection,
            h264_base: frozen.h264_base,
            ready_at: frozen.ready_at,
        })
    }

    /// Last cancellable local handoff: recheck exact branch incarnation, age,
    /// and the currently authorized destination before exposing packet bytes.
    #[cfg(test)]
    pub fn admit<'a, T, E>(
        &'a mut self,
        now: Instant,
        branch: FabricBranchHandle,
        destination: Subscriber,
        write: impl FnOnce(u64, PacketView<'a>) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        self.admit_with_evidence(
            now,
            branch,
            destination,
            |_| true,
            |sequence, packet, _| write(sequence, packet),
        )
    }

    pub fn admit_with_evidence<'a, T, E>(
        &'a mut self,
        now: Instant,
        branch: FabricBranchHandle,
        destination: Subscriber,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
        write: impl FnOnce(u64, PacketView<'a>, OutputEvidence) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let Some((offer, admission)) = self.prepare_rtp(now, branch, destination, permits) else {
            return Ok(None);
        };
        let result = write(offer.sequence, offer.packet, offer.evidence)?;
        admission.accept();
        Ok(Some(result))
    }

    pub fn prepare_rtp(
        &mut self,
        now: Instant,
        handle: FabricBranchHandle,
        destination: Subscriber,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
    ) -> Option<(RtpOffer<'_>, RtpAdmission<'_>)> {
        let branch = self.branches.get_mut(handle)?;
        if branch.destination != destination {
            return None;
        }
        branch.entry_waiting_tail = None;
        branch.discard_stale(now, &self.fates, &permits);
        let (position, queued) = branch
            .queue
            .peek()
            .filter(|(_, queued)| queued.repair_only.is_none())?;
        let frozen = self.fates.get(&queued.sequence)?;
        let packet = frozen.packet.arrival_view(queued.hops)?;
        let qualify = |queued: &Queued, packet: &OwnedPacket| {
            if branch
                .dd_reset
                .is_some_and(|fence| queued.sequence <= fence)
            {
                return None;
            }
            self.evidence.as_ref()?.replay(queued, packet)
        };
        let marker_for = |target, qualified: &Qualified| {
            self.evidence
                .as_ref()?
                .dd
                .spatial_filtered_marker(qualified, target)
        };
        let dd = qualify(queued, &frozen.packet);
        let header = packet.header();
        let mut marker = header.marker;
        if let (
            Profile::Vp9 | Profile::Av1,
            pulsebeam_core::dd::output::Mode::Filtered(target),
            Some((_, qualified)),
        ) = (header.profile, queued.selection, dd.as_ref())
            && let Some(selected_marker) = marker_for(target, qualified)
        {
            marker = selected_marker;
            // A base start can enter several targets, but must not replace the
            // committed branch until this picture reaches the selected layer.
            if !marker && queued.entry && queued.ingress.is_some() {
                let mut complete = false;
                for next in branch.queue.iter().skip(1) {
                    let bound_marker = (|| {
                        let frozen = self.fates.get(&next.sequence)?;
                        let packet = frozen.packet.arrival_view(next.hops)?;
                        if !permits(next.ingress)
                            || !frozen.live(now)
                            || next.repair_only.is_some()
                            || next.selection != queued.selection
                            || packet.header().timestamp != header.timestamp
                        {
                            return None;
                        }
                        let (_, qualified) = qualify(next, &frozen.packet)?;
                        marker_for(target, &qualified)
                    })();
                    match bound_marker {
                        Some(true) => {
                            complete = true;
                            break;
                        }
                        Some(false) => continue,
                        None => {
                            let fence = branch.queue.back().map(|packet| packet.sequence);
                            branch.reset_dd_output(fence);
                            return None;
                        }
                    }
                }
                if !complete {
                    branch.entry_waiting_tail = branch.queue.back().map(|tail| tail.sequence);
                    return None;
                }
            }
        }
        let capture = frozen
            .capture
            .filter(|_| frozen.live_ingress == queued.ingress);
        let projected = OutputEvidence {
            mode: queued.selection,
            marker,
            entry: queued.entry,
            splice_from: queued.splice_from,
            reset_after: branch.dd_reset,
            dd,
            output_position: queued.output_position,
            ingress: queued.ingress,
            capture,
            sender_ntp: frozen.sender_ntp,
        };
        Some((
            RtpOffer {
                sequence: queued.sequence,
                packet,
                evidence: projected,
                expires: frozen.live_arrival?.checked_add(MAX_AGE)?,
            },
            RtpAdmission {
                receipt: RtpReceipt {
                    branch: handle,
                    destination,
                    position,
                    at: now,
                    capture_arrival: capture.and(frozen.live_arrival),
                    ready_at: frozen.ready_at,
                },
                queue: &mut branch.queue,
            },
        ))
    }

    pub fn accept_rtp(&mut self, receipt: RtpReceipt) -> bool {
        self.branches
            .get_mut(receipt.branch)
            .filter(|branch| branch.destination == receipt.destination)
            .is_some_and(|branch| receipt.accept(&mut branch.queue))
    }

    pub fn discard_whole_rtp(&mut self, receipt: RtpReceipt) -> bool {
        self.branches
            .get_mut(receipt.branch)
            .filter(|branch| branch.destination == receipt.destination && !branch.requires_dd())
            .is_some_and(|branch| branch.queue.settle(receipt.position).is_some())
    }

    #[cfg(test)]
    pub fn take(
        &mut self,
        now: Instant,
        branch: FabricBranchHandle,
        destination: Subscriber,
    ) -> Option<PacketView<'_>> {
        self.admit(now, branch, destination, |_, packet| {
            Ok::<_, std::convert::Infallible>(packet)
        })
        .unwrap()
    }
}

impl Branch {
    fn signal_live_readiness(
        &mut self,
        handle: FabricBranchHandle,
        was_empty: bool,
        ready: &mut ReadyReaders,
    ) {
        if self.live_ready_pending {
            return;
        }
        let entry_progress = self.entry_waiting_tail.is_some_and(|previous| {
            self.queue
                .back()
                .is_some_and(|tail| tail.sequence != previous)
        });
        if (was_empty && !self.queue.is_empty()) || entry_progress {
            self.entry_waiting_tail = None;
            self.live_ready_pending = true;
            ready.signal(self.destination, handle);
        }
    }

    fn reserve_missing(&mut self, now: Instant, range: std::ops::Range<u64>) {
        if self.requires_dd()
            || range.is_empty()
            || range.end.saturating_sub(range.start) > DD_REORDER_POSITIONS
        {
            return;
        }
        let Some(expires) = now.checked_add(MAX_REPAIR_LIFETIME) else {
            return;
        };
        self.missing.retain(|gap| now < gap.expires);
        for source in range {
            if let Some(output) = source.checked_sub(self.omitted) {
                if u64::try_from(self.missing.len()).unwrap_or(u64::MAX) >= DD_REORDER_POSITIONS {
                    self.missing.pop_front();
                }
                self.missing.push_back(MissingPosition {
                    source,
                    output,
                    expires,
                });
            }
        }
    }

    fn offer_missing(
        &mut self,
        now: Instant,
        work: LiveWork,
        ingress: Option<NonZeroU64>,
        report: &mut Offers,
    ) {
        if self.requires_dd() {
            return;
        }
        let Some(index) = self
            .missing
            .iter()
            .position(|gap| gap.source == work.sequence() && now < gap.expires)
        else {
            return;
        };
        if let Some(gap) = self.missing.remove(index) {
            self.offer_at(now, work, ingress, None, false, gap.output, report);
        }
    }

    fn offer(
        &mut self,
        now: Instant,
        work: LiveWork,
        ingress: Option<NonZeroU64>,
        evidence: Option<&(Qualified, FrameStatus)>,
        in_order: bool,
        report: &mut Offers,
    ) {
        let sequence = work.sequence();
        if self.last_omitted.is_some_and(|fence| sequence <= fence)
            || self.requires_dd() && self.dd_reset.is_some_and(|fence| sequence <= fence)
        {
            return;
        }
        let Some(output_position) = sequence.checked_sub(self.omitted) else {
            return;
        };
        self.offer_at(
            now,
            work,
            ingress,
            evidence,
            in_order,
            output_position,
            report,
        );
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Offer at an immutable projected sequence"
    )]
    fn offer_at(
        &mut self,
        now: Instant,
        work: LiveWork,
        ingress: Option<NonZeroU64>,
        evidence: Option<&(Qualified, FrameStatus)>,
        in_order: bool,
        output_position: u64,
        report: &mut Offers,
    ) {
        let sequence = work.sequence();
        let hops = work.hops();
        let queue = &mut self.queue;
        let mut filtered = None;
        let frame = evidence.and_then(|(q, status)| match status {
            FrameStatus::Resolved(number) => Some(FrameReservation {
                number: *number,
                structure_sequence: q.structure_sequence,
            }),
            _ => None,
        });
        let outcome = work.enqueue(now, &mut self.admissions, || {
            let mut enqueue = |kind| {
                if queue.is_full() {
                    return false;
                }
                let entry = kind != Enqueue::Continue;
                if entry {
                    queue.clear();
                }
                if queue
                    .try_push(Queued {
                        sequence,
                        output_position,
                        queued_at: Instant::now(),
                        repair_only: None,
                        hops,
                        ingress,
                        selection: pulsebeam_core::dd::output::Mode::Whole,
                        entry,
                        splice_from: (kind == Enqueue::Splice)
                            .then_some(self.downshift_from)
                            .flatten(),
                        frame,
                    })
                    .is_err()
                {
                    return false;
                }
                metrics::histogram!("fabric_branch_depth_packets")
                    .record(f64::from(u32::try_from(queue.len()).unwrap_or(u32::MAX)));
                true
            };
            if let Some(filter) = &mut self.filter {
                let (qualified, frame) =
                    evidence.map_or((None, FrameStatus::Unresolved), |(q, f)| (Some(q), *f));
                let qualified = qualified.filter(|q| {
                    self.dd_structure
                        .is_none_or(|(attachment, _)| q.structure_sequence >= attachment)
                });
                if qualified.is_none() && evidence.is_some() {
                    filtered = Some(Decision::Fenced);
                    return false;
                }
                let changed = qualified.is_some_and(|q| {
                    self.dd_structure.map(|(_, origin)| origin) != Some(q.structure_origin)
                });
                let reset = changed && !filter.awaiting_entry();
                if reset || changed && filter.awaiting_downshift() {
                    filter.lose_context();
                }
                if let Some(q) = qualified {
                    self.dd_structure = Some((q.structure_sequence, q.structure_origin));
                }
                let qualified = qualified.filter(|q| {
                    !filter.awaiting_entry()
                        || filter.awaiting_downshift() && ingress.is_some() && in_order
                        || q.descriptor.attached_structure.is_some()
                });
                let mut decision =
                    filter.offer_projected((sequence, output_position), frame, qualified, enqueue);
                if reset && decision != Decision::Entered || decision == Decision::Refused {
                    filter.lose_context();
                    decision = Decision::Suspended;
                }
                if !filter.awaiting_downshift() {
                    self.downshift_from = None;
                }
                if decision == Decision::Suspended {
                    self.dd_reset = self.dd_reset.max(Some(sequence));
                    queue.clear();
                } else if matches!(decision, Decision::Admitted | Decision::Entered)
                    && let Some(packet) = queue.back_mut()
                {
                    packet.selection = pulsebeam_core::dd::output::Mode::Filtered(
                        filter.selected_target().index(),
                    );
                    if packet.splice_from.is_some() {
                        // The inherited restage fence guarded this uncommitted
                        // queue, not the predecessor's decoder mapping. The
                        // splice has passed it and installed its own frame fence.
                        self.dd_reset = None;
                    }
                }
                filtered = Some(decision);
                matches!(decision, Decision::Admitted | Decision::Entered)
            } else if self.qualified_whole {
                let Some((qualified, _)) = evidence.filter(|_| frame.is_some()) else {
                    filtered = Some(Decision::AwaitingEntry);
                    return false;
                };
                let structure = (qualified.structure_sequence, qualified.structure_origin);
                let entering = self
                    .dd_structure
                    .is_none_or(|(_, origin)| origin != structure.1);
                if entering
                    && !(qualified.descriptor.start_of_frame
                        && qualified.descriptor.attached_structure.is_some()
                        && qualified
                            .descriptor
                            .frame_dependencies
                            .frame_diffs
                            .is_empty())
                {
                    filtered = Some(Decision::AwaitingEntry);
                    return false;
                }
                if enqueue(if entering {
                    Enqueue::Enter
                } else {
                    Enqueue::Continue
                }) {
                    self.dd_structure = Some(structure);
                    true
                } else {
                    false
                }
            } else {
                enqueue(Enqueue::Continue)
            }
        });
        let count = match (outcome, filtered) {
            (LiveOffer::Enqueued, _) => &mut report.enqueued,
            (LiveOffer::Duplicate, _) => &mut report.duplicates,
            (LiveOffer::Refused, Some(Decision::Omitted)) => {
                // Only ordered, qualified omissions are known not to be loss.
                // Freeze the projection when queuing; never renumber admitted work.
                if in_order {
                    self.omitted = self.omitted.saturating_add(1);
                    self.last_omitted = Some(sequence);
                }
                &mut report.omitted
            }
            (LiveOffer::Refused, Some(Decision::Suspended)) => &mut report.suspended,
            (LiveOffer::Refused, Some(Decision::AwaitingEntry)) => &mut report.awaiting_entry,
            (LiveOffer::Refused, Some(Decision::Fenced)) => return,
            (LiveOffer::Refused, _) => {
                metrics::counter!("fabric_branch_dropped_packets", "reason" => "full").increment(1);
                &mut report.full
            }
            _ => return,
        };
        *count = count.saturating_add(1);
    }

    fn requires_dd(&self) -> bool {
        self.filter.is_some() || self.qualified_whole
    }

    fn reset_dd_output(&mut self, fence: Option<u64>) -> bool {
        self.dd_reset = self.dd_reset.max(fence);
        self.entry_waiting_tail = None;
        self.downshift_from = None;
        if !self.requires_dd() {
            return false;
        }
        if let Some(filter) = &mut self.filter {
            filter.lose_context();
        } else {
            self.dd_structure = None;
        }
        self.queue.clear();
        true
    }

    fn discard_stale(
        &mut self,
        now: Instant,
        fates: &Retained<MediaFate>,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
    ) {
        while self.queue.front().is_some_and(|queued| {
            !permits(queued.ingress)
                || fates.get(&queued.sequence).is_none_or(|frozen| {
                    if let Some(request) = queued.repair_only {
                        self.repairs
                            .as_ref()
                            .and_then(|repairs| repairs.queued(now, queued.sequence))
                            != Some(request)
                    } else {
                        !frozen.live(now)
                    }
                })
        }) {
            metrics::counter!("fabric_branch_dropped_packets", "reason" => "stale_or_revoked")
                .increment(1);
            if self.requires_dd() {
                let fence = self.queue.iter().map(|queued| queued.sequence).max();
                self.reset_dd_output(fence);
                return;
            }
            self.discard_front();
        }
    }

    fn discard_front(&mut self) {
        if let Some(queued) = self.queue.pop_front()
            && let Some(repairs) = &mut self.repairs
        {
            repairs.release(queued.sequence);
        }
    }
}

#[cfg(test)]
mod tests;
