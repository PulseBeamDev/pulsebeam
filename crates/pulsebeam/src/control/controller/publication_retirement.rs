use std::collections::{HashMap, hash_map::Entry};

use crate::{
    entity::{ConnectionId, PublicationKey},
    id::ShardId,
    shard_update::{PublicationHolder, PublicationResidence},
};

pub(super) type Residences = HashMap<(ShardId, PublicationKey), PublicationResidence>;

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

    pub(super) fn observe(&mut self, shard: ShardId, drained: PublicationResidence) {
        let holder = drained.holder;
        if shard != holder.shard || !drained.is_drained() {
            return;
        }
        let Entry::Occupied(mut publisher) = self.0.entry(holder.publisher) else {
            return;
        };
        let residences = publisher.get_mut();
        let key = (holder.shard, holder.publication);
        if residences
            .get(&key)
            .is_some_and(|issued| issued.issued_at == drained.issued_at && issued.is_drained())
        {
            residences.remove(&key);
        }
        if residences.is_empty() {
            publisher.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_residence_survives_withdrawal_until_its_exact_owner_drains() {
        let publisher = ConnectionId::new();
        let remote = ShardId::new(1);
        let local = ShardId::new(0);
        let holder = PublicationHolder {
            publisher,
            shard: remote,
            publication: publisher.fixture_publication(crate::entity::TrackKind::Audio, "holder"),
        };
        let mut ledger = PublicationHolders::default();
        assert!(ledger.withdrawal(holder).is_none());
        ledger.issue(holder, 1);
        let prior = ledger.withdrawal(holder).unwrap();
        ledger.observe(remote, prior.clone());
        assert_eq!(ledger.holders(publisher).unwrap().len(), 1);
        ledger.issue(holder, 3);
        let next = ledger.withdrawal(holder).unwrap();
        prior.confirm_drained(2);
        ledger.observe(remote, prior);
        assert!(!next.is_drained());
        assert_eq!(ledger.holders(publisher).unwrap().len(), 1);
        next.confirm_drained(4);
        ledger.observe(local, next.clone());
        assert_eq!(ledger.holders(publisher).unwrap().len(), 1);
        ledger.observe(remote, next);
        assert!(ledger.holders(publisher).is_none());
    }
}
