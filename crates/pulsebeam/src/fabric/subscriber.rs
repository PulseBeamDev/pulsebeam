use crate::cluster::fabric::{
    edge::{Grant, Publication},
    provision::{InterestLease, LocalSubscription, PreparedInterest, Registrar, Registration},
};
use pulsebeam_core::fabric::{
    cutoff::{Guard, Share},
    selector::Selector,
};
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
    authority: Option<Guard>,
    cutoff: OutputCutoff,
    routed: OnceLock<Admission>,
    #[cfg(any(test, feature = "transport-conformance"))]
    _fixture_owner: Option<OutputLifetime>,
}

enum Admission {
    Installed(OutputCutoff),
    Import(Subscriber, Option<NonZeroU64>),
    Withdrawn,
    Refused,
}

// The queue owns the attempt, not the controller's authorization. A full
// inbox, failed routing transition or canceled driver drops the callback.
pub(crate) struct Attempt {
    pending: Pending,
    subscription: LocalSubscription,
}

impl Attempt {
    pub(crate) fn grant(&self) -> &Subscriber {
        &self.pending.grant
    }

    pub(super) fn submit(self, authority: super::Match) -> bool {
        let Self {
            mut pending,
            subscription,
        } = self;
        pending.reserved = Some(authority.clone());
        subscription
            .submit(authority.source().worker(), move |cutoff| {
                pending.install(cutoff)
            })
            .is_ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImportFormat {
    pub(crate) emission: super::Emission,
    // An authenticated endpoint coordinate, not the replaceable supply generation.
    pub(crate) data_source: Option<NonZeroU64>,
}

struct RemoteOwner {
    grant: Subscriber,
}

impl Drop for RemoteOwner {
    fn drop(&mut self) {
        // A failed replacement can leave a suspended writer to retire.
        let _ = self.grant.0.routed.set(Admission::Withdrawn);
    }
}

// The member drops this actor when its supply or last destination retires.
// Queued endpoint work cannot extend the observed receive interval.
struct RemoteActor {
    import: super::Import,
    relay: OnceCell<crate::log::RelayEvidence>,
}

impl Drop for RemoteActor {
    fn drop(&mut self) {
        if let Some(evidence) = self.relay.get() {
            evidence.record("relay_removed", 0);
        }
    }
}

pub(crate) struct Remote {
    owner: RemoteOwner,
    project: crate::entity::ProjectId,
    interest: PreparedInterest,
    publication: Publication,
    pub(crate) format: ImportFormat,
    stats: Option<crate::track::VideoStats>,
}

impl Remote {
    pub(crate) fn grant(&self) -> &Subscriber {
        &self.owner.grant
    }

    pub(crate) fn submit(
        self,
        control: super::Control,
        sink: super::Sink,
        offer: impl Fn(super::Match) -> bool + Send + 'static,
    ) {
        let Self {
            owner,
            project,
            interest,
            stats,
            publication,
            format:
                ImportFormat {
                    emission,
                    data_source,
                },
        } = self;
        let key = owner.grant.publication();
        let target = owner.grant.target();
        let factory = control.clone();
        let directory = interest.directory();
        let _ = interest.submit(move |_| {
            let selector = Selector::new(
                publication.namespace.clone(),
                publication.key.clone(),
                Some(publication.id),
            )?;
            // The subscription survives supply changes, while each imported
            // writer borrows a separate, non-transferable routing cutoff.
            let grant = owner.grant.clone();
            Grant::subscribe(selector, target, u32::MAX, move |_| owner.grant.is_live())
                .with_import(
                    publication,
                    move |incarnation| {
                        Some(RemoteActor {
                            import: super::Import(
                                factory
                                    .actor(key, None, true)?
                                    .receive_publisher(
                                        emission,
                                        incarnation,
                                        emission.portable_bytes.map(|_|pulsebeam_proto::data_endpoint::SCTP_PUBLISH_INITIAL_SEQUENCE),
                                        stats.clone().map(super::RefreshSignal::Import),
                                    )?
                                    .into(),
                            ),
                            relay: OnceCell::new(),
                        })
                    },
                    move |owner, cutoff| {
                        let source = owner.import.publisher().origin();
                        if source.emission() != emission || !grant.is_live() {
                            return false;
                        }
                        let child = Subscriber::for_output(key.kind(), cutoff);
                        if child
                            .0
                            .routed
                            .set(Admission::Import(grant.clone(), data_source))
                            .is_err()
                        {
                            return false;
                        }
                        let Some(authority) = control.try_install(source, &sink, child) else {
                            return false;
                        };
                        if !offer(authority.clone()) {
                            authority.revoke();
                            return false;
                        }
                        if owner.relay.get().is_none()
                            && let Some((node, generation, peer, epoch)) =
                                directory.relay(authority.grant().cutoff())
                        {
                            let evidence = crate::log::RelayEvidence {
                                local: crate::log::RelayNode {
                                    node,
                                    incarnation: generation.get(),
                                },
                                peer,
                                epoch,
                                label: source.incarnation().get(),
                                project,
                                publication: key,
                            };
                            evidence.record("relay_installed", 1);
                            let _ = owner.relay.set(evidence);
                        }
                        true
                    },
                )
        });
    }
}

struct Pending {
    grant: Subscriber,
    reserved: Option<super::Match>,
}

impl Pending {
    fn install(mut self, cutoff: OutputCutoff) -> bool {
        use super::InstallState;
        let Some(authority) = &self.reserved else {
            return false;
        };
        if authority.install_state() != InstallState::Pending
            || !authority.grants_current(crate::clock::unix_now())
            || !cutoff.is_live()
            || cutoff.target() != self.grant.target()
            || cutoff.publication() != self.grant.publication().publication_id()
            || self
                .grant
                .0
                .routed
                .set(Admission::Installed(cutoff))
                .is_err()
            || !authority.transition(InstallState::Pending, InstallState::Installed)
        {
            return false;
        }
        self.reserved = None;
        true
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.grant.0.routed.get_or_init(|| Admission::Refused);
        if let Some(authority) = &self.reserved {
            authority.refuse_reservation();
        }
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
            authority: None,
            routed: OnceLock::new(),
            cutoff: owner.cutoff(publication.publication_id(), connection.into(), None),
            _fixture_owner: Some(owner),
        }))
    }

    pub(crate) fn for_output(kind: TrackKind, cutoff: OutputCutoff) -> Self {
        Self::install(kind, cutoff, None)
    }

    #[allow(
        clippy::disallowed_types,
        reason = "the exact immutable grant is shared by all of its encoding matches"
    )]
    fn install(kind: TrackKind, cutoff: OutputCutoff, authority: Option<Guard>) -> Self {
        Self(std::sync::Arc::new(Interest {
            kind,
            cutoff,
            authority,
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

    pub(crate) fn belongs_to(&self, owner: &Self) -> bool {
        self.same_grant(owner)
            || self
                .import_owner()
                .is_some_and(|parent| parent.same_grant(owner))
    }

    pub(crate) fn import_owner(&self) -> Option<&Self> {
        match self.0.routed.get() {
            Some(Admission::Import(parent, _)) => Some(parent),
            _ => None,
        }
    }

    pub(crate) fn imported(&self) -> bool {
        self.import_owner().is_some()
    }

    pub(crate) fn matches_channel(
        &self,
        source: &super::Source,
        expected: Option<NonZeroU64>,
    ) -> bool {
        if let Some(Admission::Import(_, data_source)) = self.0.routed.get() {
            return source.is_imported() && expected == *data_source;
        }
        match expected {
            Some(id) => source.incarnation() == id,
            None => !source.is_imported(),
        }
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

    pub(super) fn current(&self, unix_now: u64) -> bool {
        let owner = self.import_owner().unwrap_or(self);
        owner
            .0
            .authority
            .as_ref()
            .is_none_or(|guard| guard.current(unix_now))
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0
            .authority
            .as_ref()
            .is_none_or(|grant| !grant.stopped())
            && self.0.cutoff.is_live()
            && match self.0.routed.get() {
                None => true,
                Some(Admission::Installed(cutoff)) => cutoff.is_live(),
                Some(Admission::Import(parent, _)) => parent.is_live(),
                Some(Admission::Refused | Admission::Withdrawn) => false,
            }
    }

    fn refused(&self) -> bool {
        matches!(self.0.routed.get(), Some(Admission::Refused))
    }
}

struct Installed {
    _authority: Share,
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
    pub(crate) fn next_handle(&self) -> Option<NonZeroU64> {
        let handle = NonZeroU64::new(self.next_handle.get().checked_add(1)?)?;
        self.next_handle.set(handle.get());
        Some(handle)
    }

    fn reserve<T>(
        &self,
        grant: &Subscriber,
        prepare: impl FnOnce(NonZeroU64) -> (InterestLease, T),
    ) -> Option<T> {
        let entry = self
            .active
            .get(&grant.publication())?
            .get(&grant.target())?;
        if !entry.subscriber.same_grant(grant) || entry.member.get().is_some() {
            return None;
        }
        let (lease, subscription) = prepare(self.next_handle()?);
        entry.member.set(lease).ok()?;
        Some(subscription)
    }

    pub(crate) fn route_remote(
        &self,
        registrar: &Registrar,
        track: &crate::track::Track,
        grant: &Subscriber,
        publication: &Publication,
        format: ImportFormat,
    ) -> Option<Remote> {
        if publication.id != grant.publication().publication_id()
            || format.emission.profile() != publication.profile
            || !format.emission.fits(grant.publication().kind())
        {
            return None;
        }
        Some(Remote {
            project: track.meta().room.project,
            stats: track.stats().filter(|_| format.emission.spatial_targets()),
            interest: self.reserve(grant, |handle| registrar.prepare(handle))?,
            owner: RemoteOwner {
                grant: grant.clone(),
            },
            publication: publication.clone(),
            format,
        })
    }

    pub(crate) fn route_local(
        &self,
        registration: &Registration,
        grant: &Subscriber,
    ) -> Option<Attempt> {
        let subscription = self.reserve(grant, |handle| {
            registration.prepare_local(handle, grant.target())
        })?;
        Some(Attempt {
            pending: Pending {
                grant: grant.clone(),
                reserved: None,
            },
            subscription,
        })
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

    #[cfg(test)]
    pub(crate) fn fixture_targets(
        &mut self,
        publication: PublicationKey,
        targets: &BTreeSet<Target>,
    ) -> Change {
        self.replace_range(publication, .., targets, |_| {
            Some(
                pulsebeam_core::fabric::cutoff::Lease::new(
                    crate::entity::fixture_authorization_expiry(),
                )
                .share()
                .0,
            )
        })
    }

    pub(crate) fn withdraw(&mut self, publication: PublicationKey) -> Change {
        self.replace_range(publication, .., &BTreeSet::new(), |_| None)
    }

    pub(crate) fn replace_range(
        &mut self,
        publication: PublicationKey,
        range: impl std::ops::RangeBounds<Target>,
        authorized: &BTreeSet<Target>,
        mut bind: impl FnMut(Target) -> Option<Share>,
    ) -> Change {
        debug_assert!(authorized.iter().all(|target| range.contains(target)));
        let previous = self.active.entry(publication).or_default();
        let closed = previous
            .extract_if(range, |connection, entry| {
                !authorized.contains(connection) || !entry.subscriber.is_live()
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
                    let authority = bind(target)?;
                    let lifetime = OutputLifetime::default();
                    let subscriber = Subscriber::install(
                        publication.kind(),
                        lifetime.cutoff(publication.publication_id(), target, None),
                        Some(authority.guard()),
                    );
                    entry.insert(Installed {
                        _authority: authority,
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
