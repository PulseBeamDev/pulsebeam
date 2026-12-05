use std::collections::HashMap;

use crate::{
    entity::ConnectionId,
    fabric_node::fabric_owner::worker_media::{OrderedReceiverPermit, ShardDataReady},
    route::RoutePartition,
};

const MAX_ISSUED_PER_RECEIVER: usize = 128;

#[derive(Default)]
struct ReceiverHolds {
    holds: HashMap<(u64, u64), OrderedReceiverPermit>,
    issued: HashMap<u64, u64>,
    retry_desired: bool,
}

#[derive(Default)]
pub(super) struct OrderedReceiverHolds {
    receivers: HashMap<ConnectionId, ReceiverHolds>,
}

impl OrderedReceiverHolds {
    pub(super) fn issue(
        &mut self,
        ready: ShardDataReady,
        generation: u64,
    ) -> Option<OrderedReceiverPermit> {
        let receiver = self.receivers.entry(ready.receiver.connection).or_default();
        if receiver.issued.contains_key(&ready.reference) {
            return None;
        }
        if receiver.holds.len() >= MAX_ISSUED_PER_RECEIVER {
            receiver.retry_desired = true;
            return None;
        }
        receiver.holds.try_reserve(1).ok()?;
        receiver.issued.try_reserve(1).ok()?;
        let proof = OrderedReceiverPermit::new(ready, generation);
        assert!(
            receiver
                .holds
                .insert((ready.reference, generation), proof.clone())
                .is_none()
        );
        receiver.issued.insert(ready.reference, generation);
        Some(proof)
    }

    pub(super) fn withdraw(&mut self, target: ShardDataReady) -> Option<OrderedReceiverPermit> {
        let receiver = self.receivers.get_mut(&target.receiver.connection)?;
        let &generation = receiver.issued.get(&target.reference)?;
        let proof = receiver.holds.get(&(target.reference, generation))?;
        if proof.target() != target {
            return None;
        }
        proof.fence();
        receiver.issued.remove(&target.reference);
        Some(proof.clone())
    }

    pub(super) fn holders(
        &self,
        connection: ConnectionId,
    ) -> Option<&HashMap<(u64, u64), OrderedReceiverPermit>> {
        self.receivers
            .get(&connection)
            .map(|receiver| &receiver.holds)
    }

    pub(super) fn observe(
        &mut self,
        shard: RoutePartition,
        drained: OrderedReceiverPermit,
    ) -> bool {
        let target = drained.target();
        if shard != target.binding.origin || !drained.is_drained() {
            return false;
        }
        let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.receivers.entry(target.receiver.connection)
        else {
            return false;
        };
        let receiver = entry.get_mut();
        let generation = drained.issued_at();
        if receiver.issued.get(&target.reference) == Some(&generation) {
            return false;
        }
        let key = (target.reference, generation);
        if receiver
            .holds
            .get(&key)
            .is_none_or(|proof| proof.target() != target || !proof.is_drained())
        {
            return false;
        }
        receiver.holds.remove(&key);
        let retry = std::mem::take(&mut receiver.retry_desired);
        if receiver.holds.is_empty() {
            entry.remove();
        }
        retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::TrackKind,
        fabric_node::fabric_owner::worker_media::{ShardDataReceiver, WorkerMediaRelation},
    };
    use std::num::NonZeroU64;

    #[test]
    fn withdrawn_ordered_branch_stays_pinned_without_touching_its_successor() {
        let connection = ConnectionId::new();
        let origin = RoutePartition::new(0);
        let destination = RoutePartition::new(1);
        let old = ShardDataReady {
            binding: WorkerMediaRelation {
                origin,
                destination,
                publication: connection.fixture_publication(TrackKind::Data, "ordered"),
                incarnation: NonZeroU64::MIN,
            },
            port: pulsebeam_fabric::distribution::ChildPort::allocate(),
            receiver: ShardDataReceiver {
                connection,
                branch: NonZeroU64::MIN,
            },
            reference: 1,
        };
        let new = ShardDataReady {
            receiver: ShardDataReceiver {
                branch: NonZeroU64::MAX,
                ..old.receiver
            },
            ..old
        };
        let mut ledger = OrderedReceiverHolds::default();
        let installed = ledger.issue(old, 10).unwrap();
        let old_drain = ledger.withdraw(old).unwrap();
        assert!(!installed.is_live());
        assert!(ledger.issue(new, 11).is_some());
        assert!(ledger.withdraw(old).is_none());
        ledger.observe(origin, old_drain.clone());
        assert_eq!(ledger.holders(connection).unwrap().len(), 2);
        assert!(old_drain.confirm_drained());
        ledger.observe(destination, old_drain.clone());
        assert_eq!(ledger.holders(connection).unwrap().len(), 2);
        ledger.observe(origin, old_drain);
        let holds = ledger.holders(connection).unwrap();
        assert_eq!(holds.len(), 1);
        assert!(!holds.get(&(1, 11)).unwrap().is_drained());
    }
}
