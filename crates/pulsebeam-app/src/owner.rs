//! A connection owns its grants, never a participant name or a room.
use super::{
    Address, SubscriptionSelector,
    interest::{Interest, Pattern, TrackRefusal},
};
use pulsebeam_core::{
    auth::{VerifiedAuthorization, grants::Action},
    fabric::{
        Profile,
        cutoff::{Control, Guard, Lease},
        discovery::Snapshot,
    },
    identity::{ConnectionId, ProjectId, PublicationId, PublicationKey, RoomId},
};
use std::cell::RefCell;

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Expired,
    Denied,
    Closed,
    Stale,
    Exhausted,
}

#[derive(Clone, Copy)]
enum Right {
    Publish(Address),
    Subscribe(Address),
}

impl Right {
    fn allowed(self, auth: &VerifiedAuthorization) -> bool {
        match self {
            Self::Publish(address) => {
                address.participant == auth.participant_id
                    && address.permitted(&auth.grants, Action::Publish)
            }
            Self::Subscribe(address) => address.permitted(&auth.grants, Action::Subscribe),
        }
    }
}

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
    resources: RefCell<Vec<(Right, Control)>>,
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
            resources: RefCell::default(),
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
        let revision = expected.checked_add(1).ok_or(Refusal::Exhausted)?;
        self.epoch.revoke();
        self.resources.get_mut().retain(|(right, lease)| {
            if right.allowed(&next) {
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

    fn attach(&self, right: Right, publication: PublicationKey) -> Binding {
        let lease = Lease::new(self.authority.expiry);
        let mut resources = self.resources.borrow_mut();
        if resources.len() == resources.capacity() {
            resources.retain(|(_, control)| control.active());
        }
        resources.push((right, lease.control()));
        Binding { lease, publication }
    }

    /// Bind the exact publication resolved by Fabric, never a name supplied by the peer.
    pub fn delivery(
        &self,
        project: ProjectId,
        address: Address,
        publication: PublicationKey,
        now: u64,
    ) -> Result<Binding, Refusal> {
        self.admission(now)?;
        let right = Right::Subscribe(address);
        if self.authority.project_id != project
            || publication.kind() != address.kind
            || !right.allowed(&self.authority)
        {
            return Err(Refusal::Denied);
        }
        Ok(self.attach(right, publication))
    }

    pub fn publisher(&self, address: Address, now: u64) -> Result<Publisher, Refusal> {
        let epoch = self.admission(now)?;
        if !Right::Publish(address).allowed(&self.authority) {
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
        let right = Right::Publish(address);
        if !right.allowed(&self.authority) {
            return Err(Refusal::Denied);
        }
        Ok(self.attach(
            right,
            PublicationKey::new(address.kind, PublicationId::mint()),
        ))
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
            bindings: Vec::new(),
            selector,
            guard,
            lease: Lease::new(self.authority.expiry),
        })
    }

    pub fn close(&mut self) {
        self.epoch.revoke();
        for (_, control) in self.resources.get_mut().drain(..) {
            control.revoke();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.close();
    }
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
    pub fn interest(&self) -> &Interest {
        &self.interest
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

/// Pending interest is not an authorization to install any particular publication.
pub struct Subscription {
    bindings: Vec<Control>,
    selector: SubscriptionSelector,
    guard: Guard,
    lease: Lease,
}

impl Subscription {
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
        for control in self.bindings.drain(..) {
            control.revoke();
        }
    }
    pub fn resolve(
        &mut self,
        owner: &mut Owner,
        project: ProjectId,
        address: Address,
        publication: PublicationKey,
        now: u64,
    ) -> Result<Binding, Refusal> {
        if !self.current(now) {
            return Err(Refusal::Stale);
        }
        if !owner.epoch.owns(&self.guard) || !self.selector.matches(project, address) {
            return Err(Refusal::Denied);
        }
        let binding = owner.delivery(project, address, publication, now)?;
        if self.bindings.len() == self.bindings.capacity() {
            self.bindings.retain(Control::active);
        }
        self.bindings.push(binding.lease.control());
        Ok(binding)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.release();
    }
}
