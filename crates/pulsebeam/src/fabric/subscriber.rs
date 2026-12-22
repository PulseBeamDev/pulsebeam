use crate::cluster::fabric::provision::{InterestLease, Registration};
use std::{
    cell::{Cell, OnceCell},
    collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry},
    num::NonZeroU64,
    sync::OnceLock,
};

pub(crate) use crate::cluster::fabric::edge::Target;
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

struct Interest {
    kind: TrackKind,
    cutoff: OutputCutoff,
    routed: OnceLock<Admission>,
    #[cfg(any(test, feature = "transport-conformance"))]
    _fixture_owner: Option<OutputLifetime>,
}

enum Admission {
    Installed(OutputCutoff),
    Refused,
}

// The queue owns the attempt, not the controller's authorization. A full
// inbox, failed routing transition or canceled driver drops the callback.
struct Attempt {
    grant: Subscriber,
}

impl Attempt {
    fn install(self, cutoff: OutputCutoff, install: impl FnOnce(Subscriber)) {
        let grant = &self.grant;
        if grant.is_live()
            && cutoff.is_live()
            && cutoff.target() == grant.target()
            && cutoff.publication() == grant.publication().publication_id()
            && grant.0.routed.set(Admission::Installed(cutoff)).is_ok()
        {
            install(grant.clone());
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.grant.0.routed.get_or_init(|| Admission::Refused);
    }
}

impl std::fmt::Debug for Interest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Interest")
            .field(&self.cutoff.target())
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
            kind: publication.kind(),
            routed: OnceLock::new(),
            cutoff: owner.cutoff(publication.publication_id(), connection.into(), None),
            _fixture_owner: Some(owner),
        }))
    }

    #[allow(
        clippy::disallowed_types,
        reason = "the exact immutable grant is shared by all of its encoding matches"
    )]
    pub(crate) fn for_output(kind: TrackKind, cutoff: OutputCutoff) -> Self {
        Self(std::sync::Arc::new(Interest {
            kind,
            cutoff,
            routed: OnceLock::new(),
            #[cfg(any(test, feature = "transport-conformance"))]
            _fixture_owner: None,
        }))
    }

    pub(crate) fn target(&self) -> Target {
        self.0.cutoff.target()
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

    pub(crate) fn cutoff(&self) -> &OutputCutoff {
        match self.0.routed.get() {
            Some(Admission::Installed(cutoff)) => cutoff,
            _ => &self.0.cutoff,
        }
    }

    pub(super) fn allows(
        &self,
        selection: Option<pulsebeam_core::fabric::canonical::Selection>,
    ) -> bool {
        self.cutoff().allows(selection)
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.cutoff.is_live()
            && match self.0.routed.get() {
                None => true,
                Some(Admission::Installed(cutoff)) => cutoff.is_live(),
                Some(Admission::Refused) => false,
            }
    }

    fn refused(&self) -> bool {
        matches!(self.0.routed.get(), Some(Admission::Refused))
    }
}

struct Installed {
    _lifetime: OutputLifetime,
    member: OnceCell<InterestLease>,
    subscriber: Subscriber,
}

#[derive(Default)]
pub(crate) struct Interests {
    next_handle: Cell<u64>,
    active: HashMap<PublicationKey, BTreeMap<Target, Installed>>,
}

pub(crate) struct Change {
    pub(crate) closed: Vec<Subscriber>,
    pub(crate) opened: Vec<Subscriber>,
}

impl Interests {
    pub(crate) fn route_local(
        &self,
        registration: &Registration,
        grant: &Subscriber,
        install: impl FnOnce(Subscriber) + Send + 'static,
    ) -> Option<()> {
        let entry = self
            .active
            .get(&grant.publication())?
            .get(&grant.target())?;
        if !entry.subscriber.same_grant(grant) || entry.member.get().is_some() {
            return None;
        }
        let attempt = Attempt {
            grant: grant.clone(),
        };
        let handle = NonZeroU64::new(self.next_handle.get().checked_add(1)?)?;
        self.next_handle.set(handle.get());
        let lease = registration
            .subscribe_local(handle, grant.target(), move |cutoff| {
                attempt.install(cutoff, install);
            })
            .ok()?;
        entry.member.set(lease).ok()
    }

    pub(crate) fn viewers(&self, publication: PublicationKey) -> impl Iterator<Item = &Subscriber> {
        self.active
            .get(&publication)
            .into_iter()
            .flat_map(|grants| grants.values().map(|entry| &entry.subscriber))
            .filter(|grant| grant.is_live())
    }

    pub(crate) fn has_viewers(&self, publication: PublicationKey) -> bool {
        self.viewers(publication).next().is_some()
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
            .extract_if(range, |connection, entry| {
                !authorized.contains(connection) || entry.subscriber.refused()
            })
            // A refused output never reached the writer and needs no receipt.
            .filter_map(|(_, installed)| {
                (!installed.subscriber.refused()).then_some(installed.subscriber)
            })
            .collect();
        let opened = authorized
            .iter()
            .filter_map(|&target| match previous.entry(target) {
                Entry::Occupied(_) => None,
                Entry::Vacant(entry) => {
                    let lifetime = OutputLifetime::default();
                    let subscriber = Subscriber::for_output(
                        publication.kind(),
                        lifetime.cutoff(publication.publication_id(), target, None),
                    );
                    entry.insert(Installed {
                        _lifetime: lifetime,
                        member: OnceCell::new(),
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
