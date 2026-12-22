use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry};

use crate::{
    cluster::fabric::edge::{OutputCutoff, OutputLifetime},
    entity::{ConnectionId, PublicationKey, TrackKind},
};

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
    kind: TrackKind,
    cutoff: OutputCutoff,
    #[cfg(any(test, feature = "transport-conformance"))]
    _fixture_owner: Option<OutputLifetime>,
}

impl std::fmt::Debug for Interest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Interest")
            .field(&self.target)
            .field(&PublicationKey::new(self.kind, self.cutoff.publication()))
            .finish()
    }
}

impl Subscriber {
    #[cfg(any(test, feature = "transport-conformance"))]
    #[allow(
        clippy::disallowed_types,
        reason = "standalone fixture has no controller to retain its installation"
    )]
    pub(crate) fn new(connection: ConnectionId, publication: PublicationKey) -> Self {
        let owner = OutputLifetime::default();
        Self(std::sync::Arc::new(Interest {
            target: connection.into(),
            kind: publication.kind(),
            cutoff: owner.cutoff(publication.publication_id(), u32::MAX),
            _fixture_owner: Some(owner),
        }))
    }

    #[allow(
        clippy::disallowed_types,
        reason = "the exact immutable grant is shared by all of its encoding matches"
    )]
    pub(crate) fn for_output(target: Target, kind: TrackKind, cutoff: OutputCutoff) -> Self {
        Self(std::sync::Arc::new(Interest {
            target,
            kind,
            cutoff,
            #[cfg(any(test, feature = "transport-conformance"))]
            _fixture_owner: None,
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
        PublicationKey::new(self.0.kind, self.0.cutoff.publication())
    }

    pub(super) fn allows(
        &self,
        selection: Option<pulsebeam_core::fabric::canonical::Selection>,
    ) -> bool {
        self.0.cutoff.allows(selection)
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.cutoff.is_live()
    }
}

struct Installed {
    _lifetime: OutputLifetime,
    subscriber: Subscriber,
}

#[derive(Default)]
pub(crate) struct Interests {
    active: HashMap<PublicationKey, BTreeMap<Target, Installed>>,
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
            .flat_map(|grants| grants.values().map(|entry| &entry.subscriber))
    }

    pub(crate) fn has_viewers(&self, publication: PublicationKey) -> bool {
        self.active.contains_key(&publication)
    }

    #[cfg(test)]
    pub(crate) fn get(&self, publication: PublicationKey, target: Target) -> Option<Subscriber> {
        Some(
            self.active
                .get(&publication)?
                .get(&target)?
                .subscriber
                .clone(),
        )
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
            .map(|(_, installed)| installed.subscriber)
            .collect();
        let opened = authorized
            .iter()
            .filter_map(|&target| match previous.entry(target) {
                Entry::Occupied(_) => None,
                Entry::Vacant(entry) => {
                    let lifetime = OutputLifetime::default();
                    let subscriber = Subscriber::for_output(
                        target,
                        publication.kind(),
                        lifetime.cutoff(publication.publication_id(), u32::MAX),
                    );
                    entry.insert(Installed {
                        _lifetime: lifetime,
                        subscriber: subscriber.clone(),
                    });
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
