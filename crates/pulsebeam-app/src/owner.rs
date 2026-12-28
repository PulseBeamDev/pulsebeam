//! A connection owns its grants, never a participant name or a room.
use super::{
    Address, SubscriptionSelector,
    interest::{Interest, Pattern, TrackRefusal},
    policy::may_publish,
};
use pulsebeam_core::{
    auth::{VerifiedAuthorization, grants::Action},
    fabric::{
        Profile,
        cutoff::{Association, Control, Guard, Lease, Share},
        discovery::Snapshot,
    },
    identity::{ConnectionId, ProjectId, PublicationId, PublicationKey, RoomId},
};
use std::{cell::RefCell, collections::HashMap};

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Expired,
    Denied,
    Closed,
    Stale,
    Exhausted,
    Revoked,
}

/// A receiver is an independent negotiated consumer, not a subscription handle.
type Deliveries = HashMap<(PublicationKey, Option<u64>), (Address, Association)>;

/// The controller retains the binding while Fabric and the worker borrow its guard.
/// A queued guard cannot extend the lifetime of the resource.
#[derive(Debug)]
pub struct Binding {
    lease: Lease,
    publication: PublicationKey,
}

impl Binding {
    pub fn into_lease(self) -> Lease {
        self.lease
    }
    pub fn publication(&self) -> PublicationKey {
        self.publication
    }
    pub fn guard(&self) -> Guard {
        self.lease.guard()
    }
    pub fn release(&self) {
        self.lease.revoke();
    }
}

pub struct Publication {
    binding: Binding,
    namespace: String,
    key: String,
}

impl Publication {
    pub fn binding(&self) -> &Binding {
        &self.binding
    }
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// A negotiated publishing slot. Each transport activation gets a new
/// publication lifetime, never the UUID of an earlier sender on that slot.
#[derive(Debug)]
pub struct Publisher {
    address: Address,
    connection: ConnectionId,
    epoch: Guard,
    expiry: pulsebeam_core::auth::AuthorizationExpiry,
}

pub struct Activation {
    slot: Guard,
    binding: Binding,
}

impl Activation {
    pub fn publication(&self) -> PublicationKey {
        self.binding.publication()
    }
    pub fn current(&self, now: u64) -> bool {
        self.slot.current(now) && self.binding.lease.current(now)
    }
    pub fn guards(&self) -> (Guard, Guard) {
        (self.slot.clone(), self.binding.guard())
    }
}

impl Publisher {
    pub fn activate(
        &self,
        connection: ConnectionId,
        address: Address,
        now: u64,
    ) -> Result<Activation, Refusal> {
        if self.connection != connection || self.address != address {
            return Err(Refusal::Denied);
        }
        if !self.epoch.current(now) {
            return Err(Refusal::Stale);
        }
        Ok(Activation {
            slot: self.epoch.clone(),
            binding: Binding {
                publication: PublicationKey::new(address.kind, PublicationId::mint()),
                lease: Lease::new(self.expiry),
            },
        })
    }
}

pub struct Owner {
    connection: ConnectionId,
    authority: VerifiedAuthorization,
    revision: u64,
    epoch: Lease,
    publications: RefCell<Vec<(Address, Control)>>,
    deliveries: RefCell<Deliveries>,
}

impl Owner {
    pub fn bind(
        connection: ConnectionId,
        authority: VerifiedAuthorization,
        now: u64,
    ) -> Result<Self, Refusal> {
        if authority.expiry.is_expired_at(now) {
            return Err(Refusal::Expired);
        }
        Ok(Self {
            connection,
            epoch: Lease::new(authority.expiry),
            authority,
            revision: 1,
            publications: RefCell::default(),
            deliveries: RefCell::default(),
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn authority(&self) -> &VerifiedAuthorization {
        &self.authority
    }

    /// Admissions and views must be evaluated against the same grant revision
    /// at completion as at preparation, even when the next grant is broader.
    pub fn admission(&self, now: u64) -> Result<Guard, Refusal> {
        let guard = self.epoch.guard();
        if guard.stopped() {
            return Err(Refusal::Closed);
        }
        if !guard.current(now) {
            return Err(Refusal::Expired);
        }
        Ok(guard)
    }

    pub fn renew(
        &mut self,
        connection: ConnectionId,
        expected: u64,
        next: VerifiedAuthorization,
        now: u64,
    ) -> Result<u64, Refusal> {
        self.admission(now)?;
        if connection != self.connection
            || next.project_id != self.authority.project_id
            || next.participant_id != self.authority.participant_id
        {
            return Err(Refusal::Denied);
        }
        if expected != self.revision {
            return Err(Refusal::Stale);
        }
        if next.expiry.is_expired_at(now) {
            return Err(Refusal::Expired);
        }
        if next.grants == Default::default() {
            self.close();
            return Err(Refusal::Revoked);
        }
        let revision = expected.checked_add(1).ok_or(Refusal::Exhausted)?;
        self.epoch.revoke();
        self.deliveries.get_mut().retain(|_, (address, lease)| {
            if address.permitted(&next.grants, Action::Subscribe) {
                lease.renew(next.expiry)
            } else {
                lease.revoke();
                false
            }
        });
        self.publications.get_mut().retain(|(address, lease)| {
            if may_publish(&next, *address) {
                lease.renew(next.expiry)
            } else {
                lease.revoke();
                false
            }
        });
        self.epoch = Lease::new(next.expiry);
        self.authority = next;
        self.revision = revision;
        Ok(revision)
    }

    /// Bind the exact publication resolved by Fabric, never a name supplied by the peer.
    pub fn delivery(
        &self,
        project: ProjectId,
        address: Address,
        publication: PublicationKey,
        receiver: Option<u64>,
        now: u64,
    ) -> Result<Share, Refusal> {
        self.admission(now)?;
        if self.authority.project_id != project
            || publication.kind() != address.kind
            || !address.permitted(&self.authority.grants, Action::Subscribe)
        {
            return Err(Refusal::Denied);
        }
        let mut deliveries = self.deliveries.borrow_mut();
        let key = (publication, receiver);
        if let Some((bound, weak)) = deliveries.get(&key)
            && let Some(lease) = weak.acquire(now)
        {
            if *bound != address {
                return Err(Refusal::Denied);
            }
            return Ok(lease);
        }
        if deliveries.len() == deliveries.capacity() {
            deliveries.retain(|_, (_, lease)| lease.active());
        }
        let (lease, association) = Lease::new(self.authority.expiry).share();
        deliveries.insert(key, (address, association));
        Ok(lease)
    }

    pub fn publisher(&self, address: Address, now: u64) -> Result<Publisher, Refusal> {
        let epoch = self.admission(now)?;
        if !may_publish(&self.authority, address) {
            return Err(Refusal::Denied);
        }
        Ok(Publisher {
            address,
            epoch,
            connection: self.connection,
            expiry: self.authority.expiry,
        })
    }

    /// Reserve the exact local lifetime before installing a negotiated carrier.
    /// Only exportable profiles also have a Fabric wire key.
    pub fn prepare_publication(&self, address: Address, now: u64) -> Result<Binding, Refusal> {
        self.admission(now)?;
        if !may_publish(&self.authority, address) {
            return Err(Refusal::Denied);
        }
        let lease = Lease::new(self.authority.expiry);
        let mut publications = self.publications.borrow_mut();
        if publications.len() == publications.capacity() {
            publications.retain(|(_, control)| control.active());
        }
        publications.push((address, lease.control()));
        Ok(Binding {
            lease,
            publication: PublicationKey::new(address.kind, PublicationId::mint()),
        })
    }

    pub fn publish(
        &self,
        address: Address,
        profile: Profile,
        now: u64,
    ) -> Result<Publication, Refusal> {
        let binding = self.prepare_publication(address, now)?;
        let key = address
            .publication_key(binding.publication(), profile)
            .ok_or(Refusal::Denied)?;
        Ok(Publication {
            namespace: super::interest::namespace(self.authority.project_id, address.room),
            key,
            binding,
        })
    }

    pub fn discover(
        &self,
        project: ProjectId,
        room: RoomId,
        now: u64,
    ) -> Result<Discovery<'_>, Refusal> {
        self.admission(now)?;
        if project != self.authority.project_id
            || !self.authority.grants.may_discover(room.as_str())
        {
            return Err(Refusal::Denied);
        }
        Ok(Discovery { owner: self, room })
    }

    pub fn observe(&self, room: RoomId, pattern: Pattern, now: u64) -> Result<Watch, TrackRefusal> {
        let epoch = self.admission(now).map_err(|_| TrackRefusal::Denied)?;
        let interest = pattern.room(
            self.authority.project_id,
            room,
            None,
            &self.authority.grants,
            Action::Discover,
        )?;
        Ok(Watch {
            epoch,
            interest,
            lease: Lease::new(self.authority.expiry),
        })
    }

    pub fn subscribe(
        &self,
        selector: SubscriptionSelector,
        now: u64,
    ) -> Result<Subscription, Refusal> {
        let guard = self.admission(now)?;
        if !selector.admitted(self.authority.project_id, &self.authority.grants) {
            return Err(Refusal::Denied);
        }
        Ok(Subscription {
            bindings: HashMap::new(),
            selector,
            guard,
            lease: Lease::new(self.authority.expiry),
        })
    }

    pub fn close(&mut self) {
        self.epoch.revoke();
        for (_, (_, weak)) in self.deliveries.get_mut().drain() {
            weak.revoke();
        }
        for (_, control) in self.publications.get_mut().drain(..) {
            control.revoke();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.close();
    }
}

#[test]
fn exhausted_revision_preserves_the_current_authority() {
    let connection = ConnectionId::new();
    let authority = crate::tests::credential(ProjectId::new(), vec![Action::Publish], 10);
    let mut owner = Owner::bind(connection, authority.clone(), 1).unwrap();
    owner.revision = u64::MAX;
    let guard = owner.admission(1).unwrap();
    let next = crate::tests::credential(authority.project_id, vec![Action::Subscribe], 20);
    assert_eq!(
        owner.renew(connection, u64::MAX, next, 2),
        Err(Refusal::Exhausted)
    );
    assert_eq!(owner.authority(), &authority);
    assert!(guard.current(2));
    assert!(!guard.current(10));
}

/// The view can be used across a worker handoff but cannot retain the watch.
/// It has no packet selection or access to a publication's current value.
#[derive(Clone)]
pub struct ViewGuard {
    epoch: Guard,
    resource: Guard,
}

impl ViewGuard {
    pub fn read<'a>(&self, snapshot: &'a Snapshot, now: u64) -> Result<&'a Snapshot, Refusal> {
        self.current(now).then_some(snapshot).ok_or(Refusal::Stale)
    }

    pub fn current(&self, now: u64) -> bool {
        self.epoch.current(now) && self.resource.current(now)
    }
}

pub struct Discovery<'a> {
    owner: &'a Owner,
    room: RoomId,
}

impl Discovery<'_> {
    pub fn allows(&self, address: Address, now: u64) -> bool {
        self.room == address.room
            && self.owner.epoch.current(now)
            && address.permitted(&self.owner.authority.grants, Action::Discover)
    }
}

pub struct Watch {
    epoch: Guard,
    lease: Lease,
    interest: Interest,
}

impl Watch {
    pub fn observation(&self) -> Observation {
        Observation {
            guard: self.guard(),
            interest: self.interest.clone(),
        }
    }
    pub fn guard(&self) -> ViewGuard {
        ViewGuard {
            epoch: self.epoch.clone(),
            resource: self.lease.guard(),
        }
    }
    pub fn release(&self) {
        self.lease.revoke();
    }
}

/// A worker can materialize only the intersection granted at preparation.
/// Neither a pending expansion nor its resulting observation retains the resource.
pub struct Pending {
    project: ProjectId,
    selector: SubscriptionSelector,
    grants: pulsebeam_core::auth::grants::GrantSet,
    guard: ViewGuard,
}

impl Pending {
    pub fn expand<'a>(
        self,
        namespaces: impl Iterator<Item = &'a str>,
        limit: usize,
        now: u64,
    ) -> Result<Observation, TrackRefusal> {
        if !self.guard.current(now) {
            return Err(TrackRefusal::Denied);
        }
        let pattern = self.selector.pattern();
        let interest = match self.selector.room.literal() {
            Some(room) => {
                pattern.room(self.project, room, None, &self.grants, Action::Subscribe)?
            }
            None => pattern.project(
                self.project,
                namespaces,
                limit,
                &self.grants,
                Action::Subscribe,
            )?,
        };
        Ok(Observation {
            interest,
            guard: self.guard,
        })
    }
}

/// Install all selectors as a single no-output Fabric interest. Fabric matches
/// the opaque keys; the guard checks the typed descriptor and local lifetime.
pub struct Observation {
    guard: ViewGuard,
    interest: Interest,
}

impl Observation {
    pub fn into_parts(
        self,
    ) -> (
        std::collections::BTreeSet<pulsebeam_core::fabric::selector::Selector>,
        impl Fn(&pulsebeam_core::fabric::discovery::Publication, u64) -> bool,
    ) {
        let Interest { selectors, rooms } = self.interest;
        (selectors, move |publication, now| {
            self.guard.current(now)
                && rooms
                    .get(&publication.namespace)
                    .and_then(|room| Address::parse(*room, publication.profile, &publication.key))
                    .is_some()
        })
    }
}

/// Pending interest is not an authorization to install any particular publication.
pub struct Subscription {
    bindings: HashMap<PublicationKey, Share>,
    selector: SubscriptionSelector,
    guard: Guard,
    lease: Lease,
}

impl Subscription {
    pub fn pending(&self, owner: &Owner, now: u64) -> Result<Pending, Refusal> {
        if !self.current(now) {
            return Err(Refusal::Stale);
        }
        if !owner.epoch.owns(&self.guard) {
            return Err(Refusal::Denied);
        }
        Ok(Pending {
            project: owner.authority.project_id,
            selector: self.selector,
            guard: self.guard(),
            grants: owner.authority.grants.clone(),
        })
    }

    pub fn current(&self, now: u64) -> bool {
        self.guard.current(now) && self.lease.current(now)
    }
    pub fn guard(&self) -> ViewGuard {
        ViewGuard {
            epoch: self.guard.clone(),
            resource: self.lease.guard(),
        }
    }
    pub fn release(&mut self) {
        self.lease.revoke();
        self.bindings.clear();
    }
    pub fn resolve(
        &mut self,
        owner: &Owner,
        project: ProjectId,
        address: Address,
        publication: PublicationKey,
        now: u64,
    ) -> Result<Guard, Refusal> {
        if !self.current(now) {
            return Err(Refusal::Stale);
        }
        if !owner.epoch.owns(&self.guard) || !self.selector.matches(project, address) {
            return Err(Refusal::Denied);
        }
        let lease = owner.delivery(project, address, publication, None, now)?;
        let guard = lease.guard();
        self.bindings.insert(publication, lease);
        Ok(guard)
    }

    pub fn detach(&mut self, publication: PublicationKey) {
        self.bindings.remove(&publication);
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.release();
    }
}
