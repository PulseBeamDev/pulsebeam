//! Socket dispatch coordinates for ICE and the associated transport.
#![deny(clippy::arithmetic_side_effects)]

use pulsebeam_runtime::time::{Duration, Instant};
use std::collections::VecDeque;

use crate::id::ShardId;

pub mod fabric;

/// Delay slot reuse so even an epoch wrap cannot alias an in-flight datagram.
pub const ROUTE_QUARANTINE: Duration = Duration::from_secs(2);

/// A delayed duplicate cannot outlive a TCP-style maximum segment lifetime;
/// this is that bound, and what the const assertion below checks the
/// quarantine against.
const ASSUMED_MAX_SEGMENT_LIFETIME_SECS: u64 = 120;

/// Ties [`ROUTE_QUARANTINE`] to the epoch's 16-bit width so tuning one can't
/// silently break the safety margin the other depends on: a slot must
/// complete `u16::MAX` recycles before quarantine could let a stale
/// datagram land on the incarnation that replaced it, and this asserts that
/// takes orders of magnitude longer than any datagram could stay in flight.
const _: () = assert!(
    ROUTE_QUARANTINE.as_secs() * (u16::MAX as u64)
        >= ASSUMED_MAX_SEGMENT_LIFETIME_SECS.saturating_mul(500)
);

/// ICE username fragment coordinate: 12 socket-owner bits and a 20-bit slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TransportRoute(u32);

pub const ROUTE_SLOT_BITS: u32 = 20;
pub const ROUTE_SHARD_BITS: u32 = 12;
const ROUTE_SLOT_MASK: u32 = (1 << ROUTE_SLOT_BITS) - 1;
const ROUTE_SHARD_MASK: u32 = (1 << ROUTE_SHARD_BITS) - 1;

const _: () = assert!(ROUTE_SLOT_BITS + ROUTE_SHARD_BITS == u32::BITS);

impl TransportRoute {
    pub const MAX_SLOT: u32 = ROUTE_SLOT_MASK;
    pub const MAX_SHARD: u32 = ROUTE_SHARD_MASK;

    /// Packs a shard and its local slot. Invalid values are a programming or
    /// configuration error: truncating either one would address a different
    /// worker or slot.
    pub const fn new(shard: ShardId, slot: u32) -> Self {
        assert!(slot <= Self::MAX_SLOT, "route slot overflows 20 bits");
        assert!(
            shard.index() <= Self::MAX_SHARD as usize,
            "shard id overflows 12 bits"
        );
        #[allow(clippy::cast_possible_truncation)]
        let shard_bits = shard.index() as u32;
        Self((shard_bits << ROUTE_SLOT_BITS) | slot)
    }

    /// The checked constructor, for anywhere the shard or slot is derived
    /// from configuration or arithmetic rather than from an allocator that
    /// already bounds them.
    pub const fn try_new(shard: ShardId, slot: u32) -> Option<Self> {
        if slot > Self::MAX_SLOT {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let shard_bits = shard.index() as u32;
        if shard_bits > Self::MAX_SHARD {
            return None;
        }
        Some(Self((shard_bits << ROUTE_SLOT_BITS) | slot))
    }

    /// Reconstructs from a wire representation. Unlike `new`, this trusts the
    /// bits as given — the network handed them to us already packed, and
    /// re-deriving shard/slot from them is exactly `shard()`/`slot()`. Every
    /// bit pattern is a syntactically valid packed route; whether that shard
    /// exists and that slot is live is the receiver's check, not this one's.
    pub const fn from_raw(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn shard(self) -> ShardId {
        ShardId::new((self.0 >> ROUTE_SLOT_BITS) as usize)
    }

    pub const fn slot(self) -> u32 {
        self.0 & ROUTE_SLOT_MASK
    }

    pub const fn index(self) -> usize {
        self.slot() as usize
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl std::fmt::Display for TransportRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tr{}", self.0)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeTransportAddress {
    pub route: TransportRoute,
    pub epoch: u16,
}

impl NodeTransportAddress {
    pub const fn new(route: TransportRoute, epoch: u16) -> Self {
        Self { route, epoch }
    }

    pub const fn shard(self) -> ShardId {
        self.route.shard()
    }
}

impl std::fmt::Display for NodeTransportAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}e{}", self.route, self.epoch)
    }
}

/// Allocates and quarantines socket slots for one writer.
#[derive(Debug)]
pub(crate) struct SlotAllocator {
    shard_id: ShardId,
    /// One entry per slot ever handed out; its length *is* the slot high-water
    /// mark, which is what makes a fresh allocation a push.
    epochs: Vec<u16>,
    /// Retired slots, oldest first, with the instant they were retired.
    quarantine: VecDeque<(u32, Instant)>,
    /// Whether each slot is currently in `quarantine`, so a double retire is
    /// an O(1) refusal rather than a scan of the queue.
    quarantined: Vec<bool>,
    max_slots: u32,
}

impl SlotAllocator {
    pub(crate) fn with_max_slots(shard_id: ShardId, max_slots: u32) -> Self {
        let prealloc = usize::try_from(max_slots)
            .unwrap_or(usize::MAX)
            .min(1 << 14);
        Self {
            shard_id,
            epochs: Vec::with_capacity(prealloc),
            quarantine: VecDeque::new(),
            quarantined: Vec::with_capacity(prealloc),
            max_slots,
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "a quarantined slot is allocated from the route table that owns its metadata"
    )]
    pub(crate) fn allocate(&mut self, now: Instant) -> (u32, u16) {
        // FIFO from the oldest retirement, so a slot is only reused once no
        // datagram addressed to its previous incarnation could still arrive.
        if let Some(&(slot, retired_at)) = self.quarantine.front()
            && now.saturating_duration_since(retired_at) >= ROUTE_QUARANTINE
        {
            let removed = self.quarantine.pop_front();
            debug_assert_eq!(removed, Some((slot, retired_at)));
            *self
                .quarantined
                .get_mut(slot as usize)
                .expect("quarantined route slot must be inside route table") = false;
            let epoch = self
                .epochs
                .get_mut(slot as usize)
                .expect("quarantined route slot must be inside route table");
            if *epoch == u16::MAX {
                tracing::warn!(slot, "route epoch wrapped");
            }
            *epoch = epoch.wrapping_add(1);
            return (slot, *epoch);
        }

        let slot = u32::try_from(self.epochs.len()).unwrap_or(u32::MAX);
        assert!(
            slot < self.max_slots && slot <= TransportRoute::MAX_SLOT,
            "route table exhausted"
        );
        if self.epochs.len() == self.epochs.capacity() {
            let new_capacity = self.epochs.capacity().saturating_mul(2).max(1);
            tracing::warn!(
                shard_id = %self.shard_id,
                new_capacity,
                "route table working set exceeded, growing"
            );
        }
        self.epochs.push(0);
        self.quarantined.push(false);
        debug_assert_eq!(self.epochs.len(), self.quarantined.len());
        (slot, 0)
    }

    /// Quarantines a slot. Takes the *slot*, never the packed route: the
    /// quarantine queue indexes this shard's namespace, and a packed route
    /// carries shard bits that would land it far outside it on any shard but 0.
    pub(crate) fn retire(&mut self, slot: u32, now: Instant) {
        debug_assert!(
            (slot as usize) < self.epochs.len(),
            "retired a slot that was never allocated"
        );
        // A slot quarantined twice is handed out twice, at two different
        // epochs. Both incarnations install into the same `RouteImage` index,
        // so the second silently overwrites the first and the first
        // participant's route stops resolving with no error anywhere — the one
        // place in this model where a control-plane bug becomes silent media
        // loss instead of a visible failure. Refuse the duplicate.
        match self.quarantined.get_mut(slot as usize) {
            Some(flag) if !*flag => *flag = true,
            Some(_) => {
                debug_assert!(false, "slot {slot} was retired while already quarantined");
                metrics::counter!("route_double_retire").increment(1);
                return;
            }
            None => {
                debug_assert!(false, "retired a slot outside the namespace");
                return;
            }
        }
        self.quarantine.push_back((slot, now));
    }
}

#[cfg(test)]
mod tests {

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    #[should_panic(expected = "already quarantined")]
    async fn a_double_retire_is_refused() {
        let mut alloc = SlotAllocator::with_max_slots(ShardId::new(0), 8);
        let now = Instant::now();
        let (slot, _) = alloc.allocate(now);
        alloc.retire(slot, now);
        alloc.retire(slot, now);
    }

    /// The ordinary path the guard must not disturb: retire, wait out the
    /// quarantine, and the slot comes back exactly once with a fresh epoch.
    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn a_retired_slot_returns_once_with_a_new_epoch() {
        let mut alloc = SlotAllocator::with_max_slots(ShardId::new(0), 8);
        let (slot, first_epoch) = alloc.allocate(Instant::now());
        alloc.retire(slot, Instant::now());

        pulsebeam_runtime::time::advance(ROUTE_QUARANTINE).await;
        let (reused, second_epoch) = alloc.allocate(Instant::now());
        assert_eq!(reused, slot);
        assert_ne!(first_epoch, second_epoch);

        // And it is not still queued: the next allocation is a fresh slot.
        let (next, _) = alloc.allocate(Instant::now());
        assert_ne!(next, slot, "a reused slot must leave the quarantine queue");

        // Retiring it again is legal once it is live again.
        alloc.retire(slot, Instant::now());
    }
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    fn alloc(shard: usize) -> SlotAllocator {
        SlotAllocator::with_max_slots(
            ShardId::new(shard),
            TransportRoute::MAX_SLOT.saturating_add(1),
        )
    }

    /// An address handed out for a shard must carry that shard, so a
    /// misdelivered packet is recognised by reading its high bits alone.
    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn an_allocated_route_carries_the_shard_it_was_allocated_for() {
        let mut allocator = alloc(41);
        let (slot, _) = allocator.allocate(Instant::now());
        assert_eq!(
            TransportRoute::new(ShardId::new(41), slot).shard(),
            ShardId::new(41)
        );
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    #[should_panic(expected = "route table exhausted")]
    async fn an_allocator_at_its_cap_crashes() {
        let mut allocator = SlotAllocator::with_max_slots(ShardId::new(0), 2);
        let now = Instant::now();

        for _ in 0..2 {
            allocator.allocate(now);
        }
        allocator.allocate(now);
    }

    /// A slot only comes back once no datagram addressed to its previous
    /// incarnation could still be in flight, and it comes back as a new
    /// epoch so the old address cannot reach the new tenant.
    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn a_recycled_slot_comes_back_under_a_new_epoch() {
        let mut allocator = alloc(0);
        let now = Instant::now();
        let (slot, epoch) = allocator.allocate(now);
        allocator.retire(slot, now);

        pulsebeam_runtime::time::advance(ROUTE_QUARANTINE).await;
        let (reused, reused_epoch) = allocator.allocate(Instant::now());

        assert_eq!(reused, slot, "the slot should be reused after quarantine");
        assert_ne!(reused_epoch, epoch, "but as a new incarnation");
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn a_slot_is_not_reused_inside_its_quarantine() {
        let mut allocator = alloc(0);
        let now = Instant::now();
        let (slot, _) = allocator.allocate(now);
        allocator.retire(slot, now);

        let (next, _) = allocator.allocate(now);
        assert_ne!(next, slot, "must not reuse a slot still in quarantine");
    }

    #[test]
    fn a_transport_coordinate_round_trips_every_corner_of_its_two_fields() {
        let corners = [
            (0usize, 0u32),
            (0, TransportRoute::MAX_SLOT),
            (TransportRoute::MAX_SHARD as usize, 0),
            (TransportRoute::MAX_SHARD as usize, TransportRoute::MAX_SLOT),
            (0xa5c, 0x5_a5a5),
            (1, 1),
        ];
        for (shard, slot) in corners {
            let packed = TransportRoute::new(ShardId::new(shard), slot);
            assert_eq!(
                packed.shard(),
                ShardId::new(shard),
                "shard {shard} slot {slot}"
            );
            assert_eq!(packed.slot(), slot, "shard {shard} slot {slot}");
            assert_eq!(
                TransportRoute::from_raw(packed.get()),
                packed,
                "raw round trip for shard {shard} slot {slot}"
            );
        }
    }

    /// The two fields must partition the u32 exactly: no bit belongs to both
    /// and none to neither, or a route would decode as a different one.
    #[test]
    fn the_two_fields_partition_the_whole_word() {
        let all_slot = TransportRoute::new(ShardId::new(0), TransportRoute::MAX_SLOT);
        let all_shard = TransportRoute::new(ShardId::new(TransportRoute::MAX_SHARD as usize), 0);
        assert_eq!(
            all_slot.get() & all_shard.get(),
            0,
            "fields must not overlap"
        );
        assert_eq!(
            all_slot.get() | all_shard.get(),
            u32::MAX,
            "fields must cover the word"
        );
    }

    #[test]
    fn try_new_rejects_out_of_range_rather_than_truncating() {
        assert!(TransportRoute::try_new(ShardId::new(0), TransportRoute::MAX_SLOT).is_some());
        assert!(
            TransportRoute::try_new(ShardId::new(0), TransportRoute::MAX_SLOT.saturating_add(1))
                .is_none(),
            "a slot one past the field must fail, not wrap into the shard bits"
        );
        let max_shard = TransportRoute::MAX_SHARD as usize;
        assert!(TransportRoute::try_new(ShardId::new(max_shard), 0).is_some());
        assert!(
            TransportRoute::try_new(ShardId::new(max_shard.saturating_add(1)), 0).is_none(),
            "a shard one past the field must fail, not truncate"
        );
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn a_slot_returns_from_quarantine_on_a_shard_other_than_zero() {
        for shard in [0usize, 1, 41] {
            let mut allocator = alloc(shard);
            let now = Instant::now();
            let (slot, epoch) = allocator.allocate(now);
            allocator.retire(slot, now);

            pulsebeam_runtime::time::advance(ROUTE_QUARANTINE).await;
            let (reused, reused_epoch) = allocator.allocate(Instant::now());

            assert_eq!(reused, slot, "shard {shard}: the slot must come back");
            assert_ne!(
                reused_epoch, epoch,
                "shard {shard}: reuse must bump the epoch"
            );
            assert_eq!(
                TransportRoute::new(ShardId::new(shard), reused).shard(),
                ShardId::new(shard),
                "shard {shard}: a reused route still carries its owner"
            );
        }
    }
}
