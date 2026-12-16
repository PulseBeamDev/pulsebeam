use std::{
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry},
    sync::atomic::Ordering,
};

use crate::entity::{ConnectionId, PublicationKey};

/// The exact lifetime of one authorized interest. A resident match may borrow
/// this authority, but it cannot extend it or grant it to a successor.
#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "only interest installation clones this handle; packet paths read a one-way fence"
)]
pub(crate) struct Subscriber(std::sync::Arc<Interest>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Target {
    pub(crate) connection: ConnectionId,
    pub(crate) receiver: Option<u64>,
}

impl From<ConnectionId> for Target {
    fn from(connection: ConnectionId) -> Self {
        Self {
            connection,
            receiver: None,
        }
    }
}

struct Interest {
    target: Target,
    publication: PublicationKey,
    #[allow(
        clippy::disallowed_types,
        reason = "one independent, irreversible bit; no packet-path writes"
    )]
    closed: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for Interest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Interest")
            .field(&self.target)
            .field(&self.publication)
            .finish()
    }
}

impl Subscriber {
    #[cfg(any(test, feature = "transport-conformance"))]
    pub(crate) fn new(connection: ConnectionId, publication: PublicationKey) -> Self {
        Self::for_target(connection.into(), publication)
    }

    #[allow(
        clippy::disallowed_types,
        reason = "allocates one immutable identity and one independent cutoff bit on subscribe"
    )]
    fn for_target(target: Target, publication: PublicationKey) -> Self {
        Self(std::sync::Arc::new(Interest {
            target,
            publication,
            closed: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    pub(crate) fn target(&self) -> Target {
        self.0.target
    }

    pub(crate) fn connection(&self) -> ConnectionId {
        self.target().connection
    }

    #[allow(
        clippy::disallowed_types,
        reason = "compares the exact control grant, not its public coordinates"
    )]
    pub(crate) fn same_grant(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn publication(&self) -> PublicationKey {
        self.0.publication
    }

    fn close(&self) {
        self.0.closed.store(true, Ordering::Release);
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.0.closed.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(crate) struct Interests {
    active: HashMap<PublicationKey, BTreeMap<Target, Subscriber>>,
}

pub(crate) struct Change {
    pub(crate) closed: Vec<Subscriber>,
    pub(crate) opened: Vec<Subscriber>,
}

impl Interests {
    pub(crate) fn viewers(&self, publication: PublicationKey) -> impl Iterator<Item = &Subscriber> {
        self.active
            .get(&publication)
            .into_iter()
            .flat_map(|grants| grants.values())
    }

    pub(crate) fn has_viewers(&self, publication: PublicationKey) -> bool {
        self.active.contains_key(&publication)
    }

    #[cfg(test)]
    pub(crate) fn get(&self, publication: PublicationKey, target: Target) -> Option<Subscriber> {
        self.active.get(&publication)?.get(&target).cloned()
    }

    pub(crate) fn replace(
        &mut self,
        publication: PublicationKey,
        authorized: &BTreeSet<Target>,
    ) -> Change {
        self.replace_range(publication, .., authorized)
    }

    pub(crate) fn replace_range(
        &mut self,
        publication: PublicationKey,
        range: impl std::ops::RangeBounds<Target>,
        authorized: &BTreeSet<Target>,
    ) -> Change {
        debug_assert!(authorized.iter().all(|target| range.contains(target)));
        let previous = self.active.entry(publication).or_default();
        let closed = previous
            .extract_if(range, |connection, _| !authorized.contains(connection))
            .map(|(_, subscriber)| {
                subscriber.close();
                subscriber
            })
            .collect();
        let opened = authorized
            .iter()
            .filter_map(|&target| match previous.entry(target) {
                Entry::Occupied(_) => None,
                Entry::Vacant(entry) => {
                    let subscriber = Subscriber::for_target(target, publication);
                    entry.insert(subscriber.clone());
                    Some(subscriber)
                }
            })
            .collect();
        if previous.is_empty() {
            self.active.remove(&publication);
        }
        Change { closed, opened }
    }
}
