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

struct Interest {
    connection: ConnectionId,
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
            .field(&self.connection)
            .field(&self.publication)
            .finish()
    }
}

impl Subscriber {
    #[allow(
        clippy::disallowed_types,
        reason = "allocates one immutable identity and one independent cutoff bit on subscribe"
    )]
    pub(crate) fn new(connection: ConnectionId, publication: PublicationKey) -> Self {
        Self(std::sync::Arc::new(Interest {
            connection,
            publication,
            closed: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    pub(crate) fn connection(&self) -> ConnectionId {
        self.0.connection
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
    active: HashMap<PublicationKey, BTreeMap<ConnectionId, Subscriber>>,
}

pub(crate) struct Change {
    pub(crate) closed: Vec<ConnectionId>,
    pub(crate) opened: Vec<Subscriber>,
}

impl Interests {
    pub(crate) fn get(
        &self,
        publication: PublicationKey,
        connection: ConnectionId,
    ) -> Option<Subscriber> {
        self.active.get(&publication)?.get(&connection).cloned()
    }

    pub(crate) fn replace(
        &mut self,
        publication: PublicationKey,
        authorized: &BTreeSet<ConnectionId>,
    ) -> Change {
        let previous = self.active.entry(publication).or_default();
        let closed = previous
            .extract_if(.., |connection, _| !authorized.contains(connection))
            .map(|(connection, subscriber)| {
                subscriber.close();
                connection
            })
            .collect();
        let opened = authorized
            .iter()
            .filter_map(|&connection| match previous.entry(connection) {
                Entry::Occupied(_) => None,
                Entry::Vacant(entry) => {
                    let subscriber = Subscriber::new(connection, publication);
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
