//! Exact DATA delivery and propagation for a frozen receiver cohort.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use pulsebeam_runtime::time::{Duration, Instant};

use crate::distribution::{ChildPort, Subscriber, SubscriberSpace};
use crate::wan::live::MAX_BRANCHES;
use pulsebeam_proto::data_record::MAX_FRAGMENTS;

use super::{
    expectation::{DataExpectation, PropagationOutcome},
    fanout::FabricBranchHandle,
    repair::RepairFragment,
};

const UNIT_LIMIT: usize = 64;
const WINDOW: u64 = 512;
pub const LIFETIME: Duration = Duration::from_secs(2);
pub const RETRY: Duration = Duration::from_millis(100);

type Child = (FabricBranchHandle, Subscriber);
type Schedule = BTreeSet<(Instant, u64, usize)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectationAdmission {
    First,
    Replay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectationError {
    Binding,
    InvalidCount,
    Retired,
    Capacity,
    Conflict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectationWrite {
    Queued,
    Backpressured,
    Revoked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PropagationStep {
    Attempted,
    Settled {
        unit: DataExpectation,
        branch: FabricBranchHandle,
        destination: Subscriber,
        outcome: PropagationOutcome,
    },
}

#[derive(Clone, Copy)]
enum Propagation {
    Pending { retry_at: Instant },
    Settled(PropagationOutcome),
    Reported(PropagationOutcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiptAcceptance {
    First,
    Replay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryOutcome {
    Confirmed,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryReport {
    pub unit: DataExpectation,
    pub branch_incarnation: NonZeroU64,
    pub outcome: DeliveryOutcome,
}

#[derive(Clone, Copy)]
enum Delivery {
    Awaiting,
    Ready(DeliveryOutcome),
    Reported(DeliveryOutcome),
}

struct ChildState {
    binding: Child,
    branch_incarnation: NonZeroU64,
    propagation: Propagation,
    delivery: Delivery,
    sent: bool,
}

/// An immutable wire member coordinate, materialized by the edge for notices.
/// It is not an in-process subscriber capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WireReceiverToken(pub [u8; 16]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReceiverObligation {
    pub receiver: WireReceiverToken,
    pub generation: NonZeroU64,
}

pub struct ChildCohort {
    pub port: ChildPort,
    pub receivers: Box<[ReceiverObligation]>,
}

#[derive(Clone, Debug)]
pub struct PortNotice {
    pub port: ChildPort,
    pub unit: DataExpectation,
    pub expires: Instant,
    pub receivers: Box<[ReceiverObligation]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReclaimedCohort {
    pub unit: DataExpectation,
    pub expires: Instant,
}

pub(super) struct NoticeWork {
    key: (Instant, u64, usize),
    pub(super) notice: Option<PortNotice>,
}

struct ShardMember {
    receiver: ReceiverObligation,
    delivery: Delivery,
    withdrawn: bool,
}

struct ShardState {
    port: ChildPort,
    members: Box<[ShardMember]>,
    notice_at: Option<Instant>,
    projected: bool,
}

impl ShardState {
    fn has_receiver(&self) -> bool {
        self.members.iter().any(|member| !member.withdrawn)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DeliverySlot {
    Local(usize),
    Shard(usize, usize),
}

struct Open {
    expires: Instant,
    fragment_count: u16,
    children: Box<[ChildState]>,
    shards: Box<[ShardState]>,
    pending_shards: usize,
}

impl Open {
    fn has_work(&self) -> bool {
        self.pending_shards != 0
            || self.shards.iter().any(|shard| {
                shard
                    .members
                    .iter()
                    .any(|member| !matches!(member.delivery, Delivery::Reported(_)))
            })
            || self.children.iter().any(|child| {
                !matches!(child.propagation, Propagation::Reported(_))
                    || !matches!(child.delivery, Delivery::Reported(_))
            })
    }
}

#[derive(Default)]
pub struct Expectations {
    high: Option<u64>,
    entries: BTreeMap<u64, Option<Open>>,
    scheduled: BTreeMap<SubscriberSpace, Schedule>,
    deliveries: BTreeSet<(Instant, u64, DeliverySlot)>,
    notices: Schedule,
    // Source cohorts become reclaimable only after their last control obligation.
    completed_cohorts: BTreeSet<(Instant, u64)>,
}

impl Expectations {
    fn queue_cohort_reclamation(completed: &mut BTreeSet<(Instant, u64)>, seq: u64, open: &Open) {
        if !open.shards.is_empty() && !open.has_work() {
            completed.insert((open.expires, seq));
        }
    }

    pub(super) fn cohort_reclaim_deadline(&self) -> Option<Instant> {
        self.completed_cohorts.first().map(|&(expires, _)| expires)
    }

    pub(super) fn reclaim_cohort(&mut self, now: Instant) -> Option<ReclaimedCohort> {
        let &(expires, seq) = self.completed_cohorts.first()?;
        if now < expires {
            return None;
        }
        self.completed_cohorts.pop_first();
        // Keep the window tombstone, not the cohort. A replay cannot reopen it.
        let open = self.entries.get_mut(&seq)?.take()?;
        debug_assert!(open.expires == expires && !open.has_work());
        Some(ReclaimedCohort {
            unit: DataExpectation {
                unit_seq: seq,
                fragment_count: open.fragment_count,
            },
            expires,
        })
    }

    pub fn accept<I: IntoIterator<Item = (Child, NonZeroU64)>>(
        &mut self,
        now: Instant,
        source_deadline: Option<Instant>,
        expectation: DataExpectation,
        snapshot: impl FnOnce() -> I,
        shards: impl FnOnce() -> Vec<ChildCohort>,
        mut observe_reclaimed: impl FnMut(ReclaimedCohort),
    ) -> Result<ExpectationAdmission, ExpectationError> {
        let DataExpectation {
            unit_seq,
            fragment_count,
        } = expectation;
        if !(1..=MAX_FRAGMENTS).contains(&fragment_count) {
            return Err(ExpectationError::InvalidCount);
        }
        if source_deadline.is_some_and(|deadline| now >= deadline) {
            return Err(ExpectationError::Retired);
        }
        let high = self.high.map_or(unit_seq, |high| high.max(unit_seq));
        let floor = high.saturating_sub(WINDOW.saturating_sub(1));
        if unit_seq < floor {
            return Err(ExpectationError::Retired);
        }
        if let Some(entry) = self.entries.get(&unit_seq) {
            let open = entry
                .as_ref()
                .filter(|open| now < open.expires)
                .ok_or(ExpectationError::Retired)?;
            return if open.fragment_count == fragment_count {
                Ok(ExpectationAdmission::Replay)
            } else {
                Err(ExpectationError::Conflict)
            };
        }
        let expires = now
            .checked_add(LIFETIME)
            .ok_or(ExpectationError::Capacity)?;
        let expires = source_deadline.map_or(expires, |deadline| deadline.min(expires));
        if self
            .entries
            .range(..floor)
            .any(|(_, entry)| entry.as_ref().is_some_and(Open::has_work))
        {
            return Err(ExpectationError::Capacity);
        }
        while let Some(reclaimed) = self.reclaim_cohort(now) {
            observe_reclaimed(reclaimed);
        }
        let mut live = 0_usize;
        for (_, entry) in self.entries.range_mut(floor..) {
            if let Some(open) = entry {
                if open.shards.is_empty() && now >= open.expires && !open.has_work() {
                    *entry = None;
                } else {
                    live = live.saturating_add(1);
                }
            }
        }
        if live >= UNIT_LIMIT {
            return Err(ExpectationError::Capacity);
        }
        let children: Box<[_]> = snapshot()
            .into_iter()
            .take(MAX_BRANCHES.saturating_add(1))
            .map(|(binding, branch_incarnation)| ChildState {
                binding,
                branch_incarnation,
                propagation: Propagation::Pending { retry_at: now },
                delivery: Delivery::Awaiting,
                sent: false,
            })
            .collect();
        let shards = shards();
        let leaves = shards.iter().fold(children.len(), |count, shard| {
            count.saturating_add(shard.receivers.len())
        });
        if leaves > MAX_BRANCHES || shards.iter().any(|shard| shard.receivers.is_empty()) {
            return Err(ExpectationError::Capacity);
        }
        while self
            .entries
            .first_key_value()
            .is_some_and(|(&seq, _)| seq < floor)
        {
            if let Some((seq, Some(open))) = self.entries.pop_first() {
                self.completed_cohorts.remove(&(open.expires, seq));
            }
        }
        self.high = Some(high);
        for (index, child) in children.iter().enumerate() {
            self.scheduled
                .entry(child.binding.1.space())
                .or_default()
                .insert((now, unit_seq, index));
            self.deliveries
                .insert((expires, unit_seq, DeliverySlot::Local(index)));
        }
        let shards: Box<[_]> = shards
            .into_iter()
            .enumerate()
            .map(|(index, cohort)| {
                self.notices.insert((now, unit_seq, index));
                for member in 0..cohort.receivers.len() {
                    self.deliveries
                        .insert((expires, unit_seq, DeliverySlot::Shard(index, member)));
                }
                ShardState {
                    port: cohort.port,
                    members: cohort
                        .receivers
                        .into_vec()
                        .into_iter()
                        .map(|receiver| ShardMember {
                            receiver,
                            delivery: Delivery::Awaiting,
                            withdrawn: false,
                        })
                        .collect(),
                    notice_at: Some(now),
                    projected: false,
                }
            })
            .collect();
        self.entries.insert(
            unit_seq,
            Some(Open {
                expires,
                fragment_count,
                children,
                pending_shards: shards.len(),
                shards,
            }),
        );
        Ok(ExpectationAdmission::First)
    }

    pub fn permits_child_data(&self, now: Instant, unit: DataExpectation, port: ChildPort) -> bool {
        self.entries
            .get(&unit.unit_seq)
            .and_then(Option::as_ref)
            .is_some_and(|open| {
                now < open.expires
                    && open.fragment_count == unit.fragment_count
                    && open
                        .shards
                        .iter()
                        .any(|shard| shard.port == port && shard.projected)
            })
    }

    pub fn child_port_repair_window(
        &self,
        now: Instant,
        port: ChildPort,
        receiver: ReceiverObligation,
        fragment: RepairFragment,
    ) -> Option<u16> {
        let open = self.entries.get(&fragment.unit_seq)?.as_ref()?;
        if now >= open.expires || fragment.index >= open.fragment_count {
            return None;
        }
        let shard = open
            .shards
            .iter()
            .find(|shard| shard.port == port && shard.projected)?;
        shard
            .members
            .iter()
            .any(|member| {
                member.receiver == receiver
                    && !member.withdrawn
                    && matches!(member.delivery, Delivery::Awaiting)
            })
            .then_some(open.fragment_count)
    }

    pub(super) fn withdraw_child_receivers(
        &mut self,
        port: ChildPort,
        receiver: Option<ReceiverObligation>,
    ) {
        for (&seq, open) in &mut self.entries {
            let Some(open) = open else { continue };
            let Some((index, shard)) = open
                .shards
                .iter_mut()
                .enumerate()
                .find(|(_, shard)| shard.port == port)
            else {
                continue;
            };
            for member in &mut shard.members {
                if receiver.is_none_or(|receiver| receiver == member.receiver) {
                    member.withdrawn = true;
                }
            }
            // A queued projection may already have delivered. Keep its observation
            // deadline, but remove this cohort's authority to write or repair.
            if !shard.has_receiver() {
                shard.projected = false;
                if let Some(at) = shard.notice_at.take() {
                    self.notices.remove(&(at, seq, index));
                    open.pending_shards = open.pending_shards.saturating_sub(1);
                    Self::queue_cohort_reclamation(&mut self.completed_cohorts, seq, open);
                }
            }
        }
    }

    pub fn notice_deadline(&self) -> Option<Instant> {
        self.notices.first().map(|&(at, _, _)| at)
    }

    pub(super) fn next_notice(&self, now: Instant) -> Option<NoticeWork> {
        let &key = self.notices.first()?;
        (now >= key.0)
            .then(|| self.projection_work(now, key))
            .flatten()
    }

    pub(super) fn initial_notices(&self, now: Instant, unit: DataExpectation) -> Vec<NoticeWork> {
        self.notices
            .range((now, unit.unit_seq, 0)..=(now, unit.unit_seq, usize::MAX))
            .filter_map(|&key| self.projection_work(now, key))
            .collect()
    }

    fn projection_work(&self, now: Instant, key: (Instant, u64, usize)) -> Option<NoticeWork> {
        let (_, seq, index) = key;
        let open = self.entries.get(&seq)?.as_ref()?;
        let shard = open.shards.get(index)?;
        Some(NoticeWork {
            key,
            notice: (now < open.expires).then(|| PortNotice {
                port: shard.port,
                unit: DataExpectation {
                    unit_seq: seq,
                    fragment_count: open.fragment_count,
                },
                expires: open.expires,
                receivers: shard
                    .members
                    .iter()
                    .filter(|member| !member.withdrawn)
                    .map(|member| member.receiver)
                    .collect(),
            }),
        })
    }

    pub(super) fn settle_notice(
        &mut self,
        now: Instant,
        work: NoticeWork,
        result: ExpectationWrite,
    ) {
        if !self.notices.remove(&work.key) {
            return;
        }
        let (_, seq, index) = work.key;
        let Some(open) = self.entries.get_mut(&seq).and_then(Option::as_mut) else {
            return;
        };
        let Some(shard) = open.shards.get_mut(index) else {
            return;
        };
        if result == ExpectationWrite::Revoked {
            shard.notice_at = None;
            open.pending_shards = open.pending_shards.saturating_sub(1);
            Self::queue_cohort_reclamation(&mut self.completed_cohorts, seq, open);
        } else {
            shard.projected |= result == ExpectationWrite::Queued;
            let retry_at = now
                .checked_add(RETRY)
                .map_or(open.expires, |retry| retry.min(open.expires));
            shard.notice_at = Some(retry_at);
            self.notices.insert((retry_at, seq, index));
        }
    }

    pub fn for_child(
        &self,
        now: Instant,
        unit_seq: u64,
        child: Child,
    ) -> Option<(DataExpectation, NonZeroU64)> {
        let open = self
            .entries
            .get(&unit_seq)?
            .as_ref()
            .filter(|open| now < open.expires)?;
        let leaf = open.children.iter().find(|state| state.binding == child)?;
        Some((
            DataExpectation {
                unit_seq,
                fragment_count: open.fragment_count,
            },
            leaf.branch_incarnation,
        ))
    }

    pub fn repair_until(
        &self,
        now: Instant,
        fragment: RepairFragment,
        binding: Child,
        incarnation: NonZeroU64,
    ) -> Option<Instant> {
        let open = self.entries.get(&fragment.unit_seq)?.as_ref()?;
        if now >= open.expires || fragment.index >= open.fragment_count {
            return None;
        }
        open.children
            .iter()
            .any(|child| {
                child.binding == binding
                    && child.branch_incarnation == incarnation
                    && child.sent
                    && matches!(child.delivery, Delivery::Awaiting)
                    && matches!(
                        child.propagation,
                        Propagation::Settled(PropagationOutcome::Confirmed)
                            | Propagation::Reported(PropagationOutcome::Confirmed)
                    )
            })
            .then_some(open.expires)
    }

    pub fn deadline(&self, space: SubscriberSpace) -> Option<Instant> {
        self.scheduled
            .get(&space)?
            .first()
            .map(|&(deadline, _, _)| deadline)
    }

    pub fn tick(
        &mut self,
        space: SubscriberSpace,
        now: Instant,
        write: impl FnOnce(Child, DataExpectation, NonZeroU64) -> ExpectationWrite,
    ) -> Option<PropagationStep> {
        let std::collections::btree_map::Entry::Occupied(mut entry) = self.scheduled.entry(space)
        else {
            return None;
        };
        let schedule = entry.get_mut();
        let &(deadline, unit_seq, index) = schedule.first()?;
        if now < deadline {
            return None;
        }
        schedule.pop_first();
        let open = self.entries.get_mut(&unit_seq)?.as_mut()?;
        let unit = DataExpectation {
            unit_seq,
            fragment_count: open.fragment_count,
        };
        let child = open.children.get_mut(index)?;
        let outcome = match child.propagation {
            Propagation::Settled(outcome) => outcome,
            Propagation::Pending { .. } if now >= open.expires => PropagationOutcome::Unknown,
            Propagation::Pending { .. } => {
                match write(child.binding, unit, child.branch_incarnation) {
                    ExpectationWrite::Revoked => PropagationOutcome::Failed,
                    result => {
                        let retry_at = now
                            .checked_add(RETRY)
                            .map_or(open.expires, |retry| retry.min(open.expires));
                        child.sent |= result == ExpectationWrite::Queued;
                        child.propagation = Propagation::Pending { retry_at };
                        schedule.insert((retry_at, unit_seq, index));
                        return Some(PropagationStep::Attempted);
                    }
                }
            }
            Propagation::Reported(_) => return None,
        };
        if schedule.is_empty() {
            entry.remove();
        }
        child.propagation = Propagation::Reported(outcome);
        if outcome == PropagationOutcome::Failed && matches!(child.delivery, Delivery::Awaiting) {
            let slot = DeliverySlot::Local(index);
            self.deliveries.remove(&(open.expires, unit_seq, slot));
            child.delivery = Delivery::Ready(DeliveryOutcome::Failed);
            self.deliveries.insert((now, unit_seq, slot));
        }
        let (branch, destination) = child.binding;
        Self::queue_cohort_reclamation(&mut self.completed_cohorts, unit_seq, open);
        Some(PropagationStep::Settled {
            unit,
            branch,
            destination,
            outcome,
        })
    }

    pub fn expectation_written(
        &mut self,
        now: Instant,
        unit: DataExpectation,
        binding: Child,
        incarnation: NonZeroU64,
    ) -> bool {
        let Some(open) = self
            .entries
            .get_mut(&unit.unit_seq)
            .and_then(Option::as_mut)
        else {
            return false;
        };
        if now >= open.expires || open.fragment_count != unit.fragment_count {
            return false;
        }
        let Some(child) = open
            .children
            .iter_mut()
            .find(|child| child.binding == binding && child.branch_incarnation == incarnation)
        else {
            return false;
        };
        if !matches!(child.propagation, Propagation::Pending { .. }) {
            return false;
        }
        child.sent = true;
        true
    }

    pub fn settle(
        &mut self,
        now: Instant,
        unit: DataExpectation,
        binding: Child,
        outcome: PropagationOutcome,
    ) -> bool {
        let Some(open) = self
            .entries
            .get_mut(&unit.unit_seq)
            .and_then(Option::as_mut)
        else {
            return false;
        };
        if open.fragment_count != unit.fragment_count || now >= open.expires {
            return false;
        }
        let Some((index, child)) = open
            .children
            .iter_mut()
            .enumerate()
            .find(|(_, child)| child.binding == binding)
        else {
            return false;
        };
        let Propagation::Pending { retry_at } = child.propagation else {
            return false;
        };
        let Some(schedule) = self.scheduled.get_mut(&binding.1.space()) else {
            return false;
        };
        if !child.sent || !schedule.remove(&(retry_at, unit.unit_seq, index)) {
            return false;
        }
        child.propagation = Propagation::Settled(outcome);
        schedule.insert((now, unit.unit_seq, index));
        true
    }

    pub fn record_receipt(
        &mut self,
        now: Instant,
        unit: DataExpectation,
        binding: Child,
        branch_incarnation: NonZeroU64,
    ) -> Option<ReceiptAcceptance> {
        let open = self.entries.get_mut(&unit.unit_seq)?.as_mut()?;
        if now >= open.expires || open.fragment_count != unit.fragment_count {
            return None;
        }
        let (index, child) = open.children.iter_mut().enumerate().find(|(_, child)| {
            child.binding == binding && child.branch_incarnation == branch_incarnation && child.sent
        })?;
        Self::confirm_delivery(
            &mut self.deliveries,
            now,
            open.expires,
            unit.unit_seq,
            DeliverySlot::Local(index),
            &mut child.delivery,
        )
    }

    pub fn record_child_port_receipt(
        &mut self,
        now: Instant,
        port: ChildPort,
        unit: DataExpectation,
        receiver: ReceiverObligation,
    ) -> Option<ReceiptAcceptance> {
        let open = self.entries.get_mut(&unit.unit_seq)?.as_mut()?;
        if now >= open.expires || open.fragment_count != unit.fragment_count {
            return None;
        }
        let (index, shard) = open
            .shards
            .iter_mut()
            .enumerate()
            .find(|(_, shard)| shard.port == port && shard.projected)?;
        let (member_index, member) = shard
            .members
            .iter_mut()
            .enumerate()
            .find(|(_, member)| member.receiver == receiver && !member.withdrawn)?;
        Self::confirm_delivery(
            &mut self.deliveries,
            now,
            open.expires,
            unit.unit_seq,
            DeliverySlot::Shard(index, member_index),
            &mut member.delivery,
        )
    }

    fn confirm_delivery(
        deliveries: &mut BTreeSet<(Instant, u64, DeliverySlot)>,
        now: Instant,
        expires: Instant,
        seq: u64,
        slot: DeliverySlot,
        delivery: &mut Delivery,
    ) -> Option<ReceiptAcceptance> {
        match *delivery {
            Delivery::Awaiting => {
                deliveries.remove(&(expires, seq, slot));
                *delivery = Delivery::Ready(DeliveryOutcome::Confirmed);
                deliveries.insert((now, seq, slot));
                Some(ReceiptAcceptance::First)
            }
            Delivery::Ready(DeliveryOutcome::Confirmed)
            | Delivery::Reported(DeliveryOutcome::Confirmed) => Some(ReceiptAcceptance::Replay),
            _ => None,
        }
    }

    pub fn delivery_deadline(&self) -> Option<Instant> {
        self.deliveries.first().map(|&(deadline, _, _)| deadline)
    }

    pub fn tick_delivery(
        &mut self,
        now: Instant,
        write: impl FnOnce(DeliveryReport) -> ExpectationWrite,
    ) -> Option<()> {
        let &(scheduled, unit_seq, slot) = self.deliveries.first()?;
        if now < scheduled {
            return None;
        }
        self.deliveries.pop_first();
        let open = self.entries.get_mut(&unit_seq)?.as_mut()?;
        let (incarnation, delivery) = match slot {
            DeliverySlot::Local(index) => {
                let child = open.children.get_mut(index)?;
                (child.branch_incarnation, &mut child.delivery)
            }
            DeliverySlot::Shard(index, member) => {
                let member = open.shards.get_mut(index)?.members.get_mut(member)?;
                (member.receiver.generation, &mut member.delivery)
            }
        };
        let outcome = match *delivery {
            Delivery::Awaiting => DeliveryOutcome::Unknown,
            Delivery::Ready(outcome) => outcome,
            Delivery::Reported(_) => return None,
        };
        let end = open.expires.checked_add(RETRY).unwrap_or(open.expires);
        let report = DeliveryReport {
            unit: DataExpectation {
                unit_seq,
                fragment_count: open.fragment_count,
            },
            branch_incarnation: incarnation,
            outcome,
        };
        if now <= end && write(report) == ExpectationWrite::Backpressured && now < end {
            let retry_at = now.checked_add(RETRY).map_or(end, |retry| retry.min(end));
            *delivery = Delivery::Ready(outcome);
            self.deliveries.insert((retry_at, unit_seq, slot));
        } else {
            *delivery = Delivery::Reported(outcome);
            Self::queue_cohort_reclamation(&mut self.completed_cohorts, unit_seq, open);
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_cohort_reclaims_after_its_last_report_without_another_admission() {
        let mut ledger = Expectations::default();
        let now = Instant::now();
        let expires = now + RETRY;
        let port = ChildPort::allocate();
        let receiver = ReceiverObligation {
            receiver: WireReceiverToken([1; 16]),
            generation: NonZeroU64::MIN,
        };
        let cohort = || {
            vec![ChildCohort {
                port,
                receivers: Box::new([receiver]),
            }]
        };
        let expired = DataExpectation {
            unit_seq: 3,
            fragment_count: 2,
        };
        let later = DataExpectation {
            unit_seq: 4,
            fragment_count: 2,
        };
        assert_eq!(
            ledger.accept(
                now,
                Some(expires),
                expired,
                || [],
                cohort,
                |_| panic!("new cohort must not reclaim a live entry"),
            ),
            Ok(ExpectationAdmission::First)
        );
        let notice = ledger.next_notice(now).unwrap();
        ledger.settle_notice(now, notice, ExpectationWrite::Queued);
        assert!(ledger.permits_child_data(now, expired, port));

        let notice = ledger.next_notice(expires).unwrap();
        assert!(notice.notice.is_none());
        ledger.settle_notice(expires, notice, ExpectationWrite::Revoked);
        let blocked = |report: DeliveryReport| {
            assert_eq!(report.unit, expired);
            assert_eq!(report.branch_incarnation, receiver.generation);
            assert_eq!(report.outcome, DeliveryOutcome::Unknown);
            ExpectationWrite::Backpressured
        };
        assert_eq!(ledger.tick_delivery(expires, blocked), Some(()));
        let grace_end = expires + RETRY;
        assert_eq!(ledger.delivery_deadline(), Some(grace_end));
        assert_eq!(ledger.cohort_reclaim_deadline(), None);
        assert_eq!(
            ledger.record_child_port_receipt(expires, port, expired, receiver),
            None
        );
        assert_eq!(
            ledger.accept(
                expires,
                Some(grace_end + RETRY),
                later,
                || [],
                cohort,
                |_| panic!("new cohort must not reclaim a live entry"),
            ),
            Ok(ExpectationAdmission::First)
        );
        let notice = ledger.next_notice(expires).unwrap();
        ledger.settle_notice(expires, notice, ExpectationWrite::Queued);
        assert_eq!(ledger.reclaim_cohort(expires), None);
        assert!(ledger.entries[&expired.unit_seq].is_some());

        assert_eq!(ledger.tick_delivery(grace_end, blocked), Some(()));
        assert_eq!(ledger.cohort_reclaim_deadline(), Some(expires));
        assert_eq!(
            ledger.reclaim_cohort(grace_end),
            Some(ReclaimedCohort {
                unit: expired,
                expires,
            })
        );
        assert!(ledger.entries[&expired.unit_seq].is_none());
        assert!(
            ledger
                .notices
                .iter()
                .all(|&(_, seq, _)| seq != expired.unit_seq)
        );
        assert!(
            ledger
                .deliveries
                .iter()
                .all(|&(_, seq, _)| seq != expired.unit_seq)
        );
        assert_eq!(ledger.cohort_reclaim_deadline(), None);
        assert_eq!(
            ledger.record_child_port_receipt(grace_end, port, expired, receiver),
            None
        );
        assert_eq!(
            ledger.accept(
                grace_end,
                None,
                expired,
                || [],
                cohort,
                |_| panic!("retired cohort must not reclaim a live entry")
            ),
            Err(ExpectationError::Retired)
        );
        assert_eq!(
            ledger.record_child_port_receipt(grace_end, port, later, receiver),
            Some(ReceiptAcceptance::First)
        );
    }
}
