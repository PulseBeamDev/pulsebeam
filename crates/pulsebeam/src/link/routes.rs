use std::collections::HashMap;

use pulsebeam_runtime::time::Instant;

use crate::keys::TrackHandle;
use crate::route::RoutePartition;
use crate::route::{LinkRouteAttempt, NodeRouteAddress, PackedRoute, RouteId, SlotAllocator};

#[derive(Debug)]
struct RouteEntry {
    epoch: u16,
    track: TrackHandle,
}

/// A withdrawn route still holds its slot until the output barrier settles.
/// Only the owner that removed the route can issue this capability.
#[must_use = "the slot remains reserved until the output barrier settles"]
pub(crate) struct RouteDrain {
    address: NodeRouteAddress,
}

impl RouteDrain {
    pub(crate) fn address(&self) -> NodeRouteAddress {
        self.address
    }
}

#[derive(Debug)]
pub(crate) struct ReceiveRoutes {
    shard: RoutePartition,
    slots: Vec<Option<RouteEntry>>,
    allocator: SlotAllocator,
    attempts: HashMap<LinkRouteAttempt, NodeRouteAddress>,
    last_attempt: u64,
}

impl ReceiveRoutes {
    pub(crate) fn new(shard: RoutePartition) -> Self {
        Self {
            shard,
            slots: Vec::with_capacity(1 << 14),
            allocator: SlotAllocator::with_max_slots(
                shard,
                PackedRoute::MAX_SLOT.saturating_add(1),
            ),
            attempts: HashMap::new(),
            last_attempt: 0,
        }
    }

    pub(crate) fn open(&mut self, attempt: LinkRouteAttempt, track: TrackHandle, now: Instant) {
        if attempt.shard != self.shard || attempt.serial <= self.last_attempt {
            return;
        }
        self.last_attempt = attempt.serial;
        let Some((slot, epoch)) = self.allocator.try_allocate(now) else {
            return;
        };
        let address = NodeRouteAddress::new(RouteId::new(self.shard, slot), epoch);
        let index = address.route.index();
        if index >= self.slots.len() {
            self.slots.resize_with(index.saturating_add(1), || None);
        }
        let Some(slot @ None) = self.slots.get_mut(index) else {
            debug_assert!(false, "an allocated route slot must be vacant");
            return;
        };
        *slot = Some(RouteEntry { epoch, track });
        self.attempts.insert(attempt, address);
    }

    pub(crate) fn address(&self, attempt: LinkRouteAttempt) -> Option<NodeRouteAddress> {
        self.attempts.get(&attempt).copied()
    }

    pub(crate) fn withdraw(
        &mut self,
        attempt: LinkRouteAttempt,
    ) -> Option<(TrackHandle, RouteDrain)> {
        if attempt.shard != self.shard {
            return None;
        }
        self.last_attempt = self.last_attempt.max(attempt.serial);
        let address = self.address(attempt)?;
        let slot = self.slots.get_mut(address.route.index())?;
        if slot.as_ref()?.epoch != address.epoch {
            return None;
        }
        let entry = slot.take()?;
        self.attempts.remove(&attempt);
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_counter("route_retired");
        Some((entry.track, RouteDrain { address }))
    }

    pub(crate) fn finish_withdrawal(&mut self, drain: RouteDrain, now: Instant) -> bool {
        let address = drain.address;
        if address.partition() != self.shard
            || !matches!(self.slots.get(address.route.index()), Some(None))
        {
            return false;
        }
        self.allocator
            .retire_placement(address.route.slot(), address.epoch, now);
        true
    }

    pub(crate) fn resolve(&self, address: NodeRouteAddress) -> Option<TrackHandle> {
        if address.partition() != self.shard {
            return None;
        }
        let entry = self.slots.get(address.route.index())?.as_ref()?;
        (entry.epoch == address.epoch).then_some(entry.track)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::ROUTE_QUARANTINE;

    #[test]
    fn route_entry_fits_in_one_cache_line() {
        assert!(size_of::<Option<RouteEntry>>() <= 64);
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn withdrawal_keeps_the_slot_until_the_barrier_and_quarantine() {
        let shard = RoutePartition::new(0);
        let mut routes = ReceiveRoutes::new(shard);
        routes.allocator = SlotAllocator::with_max_slots(shard, 1);
        let attempt = |serial| LinkRouteAttempt { shard, serial };
        let mut tracks = slotmap::SlotMap::<TrackHandle, ()>::with_key();
        let track = tracks.insert(());
        routes.open(attempt(1), track, Instant::now());
        let old = routes.address(attempt(1)).unwrap();
        let (withdrawn, drain) = routes.withdraw(attempt(1)).unwrap();
        assert_eq!(withdrawn, track);
        assert!(routes.withdraw(attempt(1)).is_none());
        assert!(routes.resolve(old).is_none());

        pulsebeam_runtime::time::advance(ROUTE_QUARANTINE).await;
        routes.open(attempt(2), track, Instant::now());
        assert!(routes.address(attempt(2)).is_none());
        assert!(routes.finish_withdrawal(drain, Instant::now()));
        routes.open(attempt(3), track, Instant::now());
        assert!(routes.address(attempt(3)).is_none());

        pulsebeam_runtime::time::advance(ROUTE_QUARANTINE).await;
        let successor = tracks.insert(());
        routes.open(attempt(4), successor, Instant::now());
        let new = routes.address(attempt(4)).unwrap();
        assert_eq!(new.route, old.route);
        assert_ne!(new.epoch, old.epoch);
        assert_eq!(routes.resolve(new), Some(successor));
        assert!(routes.resolve(old).is_none());
        assert!(routes.withdraw(attempt(1)).is_none());
        assert_eq!(routes.resolve(new), Some(successor));
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn a_live_attempt_cannot_be_retargeted() {
        let shard = RoutePartition::new(0);
        let mut routes = ReceiveRoutes::new(shard);
        let mut tracks = slotmap::SlotMap::<TrackHandle, ()>::with_key();
        let first = tracks.insert(());
        let second = tracks.insert(());
        let attempt = LinkRouteAttempt { shard, serial: 1 };
        routes.open(attempt, first, Instant::now());
        let address = routes.address(attempt).unwrap();
        routes.open(attempt, second, Instant::now());
        assert_eq!(routes.address(attempt), Some(address));
        assert_eq!(routes.resolve(address), Some(first));
        let foreign = NodeRouteAddress::new(
            RouteId::new(RoutePartition::new(1), address.route.slot()),
            address.epoch,
        );
        assert!(routes.resolve(foreign).is_none());
        assert!(
            routes
                .withdraw(LinkRouteAttempt {
                    shard: foreign.partition(),
                    serial: 1
                })
                .is_none()
        );
        assert_eq!(routes.resolve(address), Some(first));
    }
}
