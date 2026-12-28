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
    },
    identity::{ConnectionId, ProjectId, PublicationId, PublicationKey, RoomId},
};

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
pub struct Binding {
    lease: Lease,
    publication: PublicationKey,
}

impl Binding {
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

pub struct Owner {
    connection: ConnectionId,
    authority: VerifiedAuthorization,
    revision: u64,
    epoch: Lease,
    resources: Vec<(Right, Control)>,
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
            resources: Vec::new(),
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
        self.resources.retain(|(right, lease)| {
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

    fn attach(&mut self, right: Right, publication: PublicationKey) -> Binding {
        let lease = Lease::new(self.authority.expiry);
        if self.resources.len() == self.resources.capacity() {
            self.resources.retain(|(_, control)| control.active());
        }
        self.resources.push((right, lease.control()));
        Binding { lease, publication }
    }

    pub fn publish(
        &mut self,
        address: Address,
        profile: Profile,
        now: u64,
    ) -> Result<Publication, Refusal> {
        self.admission(now)?;
        let right = Right::Publish(address);
        if !right.allowed(&self.authority) {
            return Err(Refusal::Denied);
        }
        let id = PublicationKey::new(address.kind, PublicationId::mint());
        let key = address
            .publication_key(id, profile)
            .ok_or(Refusal::Denied)?;
        Ok(Publication {
            namespace: super::interest::namespace(self.authority.project_id, address.room),
            key,
            binding: self.attach(right, id),
        })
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
        for (_, control) in self.resources.drain(..) {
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
    pub fn current(&self, now: u64) -> bool {
        self.epoch.current(now) && self.resource.current(now)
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
        let right = Right::Subscribe(address);
        if !owner.epoch.owns(&self.guard)
            || owner.authority.project_id != project
            || !self.selector.matches(project, address)
            || publication.kind() != address.kind
            || !right.allowed(&owner.authority)
        {
            return Err(Refusal::Denied);
        }
        owner.admission(now)?;
        let binding = owner.attach(right, publication);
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
