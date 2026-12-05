use std::collections::{HashMap, hash_map::Entry};

use crate::{
    entity::{ConnectionId, PublicationKey},
    route::RoutePartition,
    route::publication::{PublicationHolder, PublicationResidence},
};

pub(super) type Residences = HashMap<(RoutePartition, PublicationKey), PublicationResidence>;

#[derive(Default)]
pub(super) struct PublicationHolders(HashMap<ConnectionId, Residences>);

impl PublicationHolders {
    pub(super) fn issue(&mut self, holder: PublicationHolder, generation: u64) {
        self.0
            .entry(holder.publisher)
            .or_default()
            .entry((holder.shard, holder.publication))
            .and_modify(|residence| residence.issued_at = generation)
            .or_insert_with(|| PublicationResidence::new(holder, generation));
    }

    pub(super) fn holders(&self, publisher: ConnectionId) -> Option<&Residences> {
        self.0.get(&publisher)
    }

    pub(super) fn withdrawal(&self, holder: PublicationHolder) -> Option<PublicationResidence> {
        self.holders(holder.publisher)?
            .get(&(holder.shard, holder.publication))
            .cloned()
    }

    pub(super) fn observe(&mut self, shard: RoutePartition, drained: PublicationResidence) -> bool {
        let holder = drained.holder;
        if shard != holder.shard || !drained.is_drained() {
            return false;
        }
        let Entry::Occupied(mut publisher) = self.0.entry(holder.publisher) else {
            return false;
        };
        let residences = publisher.get_mut();
        let key = (holder.shard, holder.publication);
        if !residences
            .get(&key)
            .is_some_and(|issued| issued.issued_at == drained.issued_at && issued.is_drained())
        {
            return false;
        }
        residences.remove(&key);
        if residences.is_empty() {
            publisher.remove();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_residence_survives_withdrawal_until_its_exact_owner_drains() {
        let publisher = ConnectionId::new();
        let remote = RoutePartition::new(1);
        let local = RoutePartition::new(0);
        let holder = PublicationHolder {
            publisher,
            shard: remote,
            publication: publisher.fixture_publication(crate::entity::TrackKind::Audio, "holder"),
        };
        let mut ledger = PublicationHolders::default();
        assert!(ledger.withdrawal(holder).is_none());
        ledger.issue(holder, 1);
        let prior = ledger.withdrawal(holder).unwrap();
        assert!(!ledger.observe(remote, prior.clone()));
        assert_eq!(ledger.holders(publisher).unwrap().len(), 1);
        ledger.issue(holder, 3);
        let next = ledger.withdrawal(holder).unwrap();
        prior.confirm_drained(2);
        assert!(!ledger.observe(remote, prior));
        assert!(!next.is_drained());
        assert_eq!(ledger.holders(publisher).unwrap().len(), 1);
        next.confirm_drained(4);
        assert!(!ledger.observe(local, next.clone()));
        assert_eq!(ledger.holders(publisher).unwrap().len(), 1);
        assert!(ledger.observe(remote, next.clone()));
        assert!(!ledger.observe(remote, next));
        assert!(ledger.holders(publisher).is_none());
    }
}
