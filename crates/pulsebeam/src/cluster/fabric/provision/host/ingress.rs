//! Only the member driver mutates routing. An endpoint can offer immutable
//! originals, never choose a router or registration on a per-packet basis.
use super::{Error, Event, Host, Id, Input, NodeId, OwnedPacket, PublicationId, PublisherCutoff};
use crate::cluster::fabric::{
    Budget,
    demand::Installations,
    edge::{Grant, Match, OutputCutoff, OutputLifetime, Target},
    interest,
    routing::{InterestScope, PublisherPicture, PublishingEdge},
};
use pulsebeam_core::fabric::Profile;
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_runtime::{
    sync::{Notify, mpsc},
    time::Instant,
};
use std::{
    cell::Cell,
    num::NonZeroU64,
    sync::{OnceLock, Weak, atomic::Ordering},
};

#[allow(
    clippy::disallowed_types,
    reason = "one immutable grant per publisher and one withdrawal wakeup per member"
)]
type Shared<T> = std::sync::Arc<T>;
type SharedOrigin = Shared<Origin>;

pub const MAX_AGE: std::time::Duration = std::time::Duration::from_millis(120);

/// A publishing endpoint can be assigned once. Neither a closed queue nor a
/// retired registration can redirect its packets into another publication.
#[derive(Default)]
pub struct Worker {
    #[allow(
        clippy::disallowed_types,
        reason = "serialize registration attempts before routing changes"
    )]
    claimed: std::sync::atomic::AtomicBool,
    port: OnceLock<Weak<Ingress>>,
}

impl Worker {
    /// A claimed worker cannot use direct delivery, including while its
    /// controller request is pending or after the member has stopped.
    pub fn claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }

    pub fn assigned(&self) -> Option<&Weak<Ingress>> {
        self.port.get()
    }

    pub fn recheck(&self) {
        if let Some(port) = self.assigned().and_then(Weak::upgrade) {
            port.origin.withdrawals.notify_one();
        }
    }
}

pub trait Endpoint {
    fn worker(&self) -> &Worker;
    /// Reclaim retired branches even if this supply carries no more traffic.
    fn recheck_outputs(&self);
    fn deliver(
        &self,
        image: OwnedPacket,
        arrival: Instant,
        audience: crate::cluster::fabric::edge::Audience,
    );
}

pub trait OriginAuthority: PublishingEdge + Send + Sync + 'static {
    /// The issuing endpoint owns the immutable name as well as the packet grant.
    fn declaration(&self) -> Option<Input<'static>>;
    fn can_publish(&self, publication: PublicationId, profile: Profile) -> bool;
    fn endpoint(&self) -> Option<&dyn Endpoint> {
        None
    }
    fn accepts_image(&self, _: &OwnedPacket) -> bool {
        true
    }
}

struct Origin {
    local: u64,
    publisher: PublisherCutoff,
    profile: Profile,
    #[allow(
        clippy::disallowed_types,
        reason = "last ingress reference can retire on a different worker from demand dispatch"
    )]
    demanded: std::sync::atomic::AtomicBool,
    authority: Shared<dyn OriginAuthority>,
    withdrawals: Shared<Notify>,
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.publisher_activity(false);
        if self.publisher.is_live() {
            self.withdrawals.notify_one();
        }
    }
}

impl PublishingEdge for Origin {
    fn active(&self) -> bool {
        self.authority
            .can_publish(self.publisher.publication(), self.profile)
    }
    fn publisher_activity(&self, active: bool) {
        let active = active && self.publisher.is_live() && self.active();
        if self.demanded.swap(active, Ordering::Relaxed) != active {
            #[cfg(feature = "sim")]
            crate::sim_metrics::publisher_activity(self.publisher.publication(), active);
            self.authority.publisher_activity(active);
        }
    }
    fn publisher_picture(&self, command: PublisherPicture) -> bool {
        command.is_live()
            && self.publisher.is_live()
            && self.publisher.publication() == command.publication()
            && self.active()
            && self.authority.publisher_picture(command)
    }
}

pub(in crate::cluster::fabric::provision) type Completion =
    Box<dyn FnOnce(OwnedPacket, crate::cluster::fabric::edge::Audience) + Send>;
struct Pending {
    complete: Option<Completion>,
    frontier: u64,
    origin: std::sync::Weak<Origin>,
    image: OwnedPacket,
    arrival: Instant,
}

impl Pending {
    fn current(&self, origin: &Origin) -> bool {
        let now = Instant::now();
        now >= self.arrival
            && now.duration_since(self.arrival) < MAX_AGE
            && origin.publisher.is_live()
            && self.image.header().profile == origin.profile
            && origin.active()
            && origin.authority.accepts_image(&self.image)
    }
}

/// Owns the registration. Dropping the port withdraws even a silent publisher.
#[must_use]
pub struct Ingress {
    installations: Installations,
    origin: SharedOrigin,
    budget: Budget,
    sender: mpsc::Sender<Pending>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Refusal {
    Inactive,
    Invalid(pulsebeam_core::fabric::WireError),
    Full,
}

impl Ingress {
    pub fn registration(&self) -> &PublisherCutoff {
        &self.origin.publisher
    }

    /// A complete application datagram, not an inner RTP fragment.
    /// The routing owner stamps its own clock after admission.
    pub fn offer_datagram(
        &self,
        position: pulsebeam_core::fabric::canonical::Position,
        payload: &[u8],
        arrival: Instant,
    ) -> Result<(), Refusal> {
        use pulsebeam_core::fabric::{
            Profile,
            canonical::{Dependencies, Original},
        };
        let packet = Original {
            position,
            profile: Profile::Opaque,
            marker: true,
            timestamp: 0,
            dd: Dependencies::NONE,
            payload,
        };
        self.budget
            .packet_len(packet, false)
            .map_err(Refusal::Invalid)?;
        self.offer(packet.copy_packet().map_err(Refusal::Invalid)?, arrival)
    }

    pub fn offer(&self, image: OwnedPacket, arrival: Instant) -> Result<(), Refusal> {
        self.offer_at(self.frontier(), image, arrival, None)
    }

    pub(crate) fn frontier(&self) -> u64 {
        self.installations.current()
    }

    pub(crate) fn offer_at(
        &self,
        frontier: u64,
        image: OwnedPacket,
        arrival: Instant,
        complete: Option<Completion>,
    ) -> Result<(), Refusal> {
        let pending = Pending {
            complete,
            frontier,
            origin: SharedOrigin::downgrade(&self.origin),
            image,
            arrival,
        };
        if !pending.current(&self.origin) {
            return Err(Refusal::Inactive);
        }
        let original = pending.image.original().map_err(Refusal::Invalid)?;
        self.budget
            .packet_len(original, false)
            .map_err(Refusal::Invalid)?;
        self.sender.try_send(pending).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => Refusal::Full,
            mpsc::error::TrySendError::Closed(_) => Refusal::Inactive,
        })
    }
}

/// The controller owns this lease. The inbox must not keep the publishing
/// source alive or commit a request withdrawn before the member's turn.
#[must_use]
pub struct Registration(Shared<Entry>, Registrar);

struct Entry {
    authority: Shared<dyn OriginAuthority>,
    port: OnceLock<Shared<Ingress>>,
}

impl Entry {
    fn active(&self) -> bool {
        self.port.get().is_some_and(|port| {
            port.registration().is_live() && port.origin.active() && !port.sender.is_closed()
        })
    }
}

/// Only a prepared receiver can commit this request. Neither the endpoint
/// mailbox nor the member queue owns the publisher or subscriber lifetime.
#[must_use]
pub struct LocalSubscription {
    interest: PreparedInterest,
    publisher: Weak<Entry>,
    target: Target,
}

impl LocalSubscription {
    pub fn submit(
        self,
        worker: &Worker,
        install: impl FnOnce(OutputCutoff) -> bool + Send + 'static,
    ) -> Result<(), Refusal> {
        let Some(Input::Publish {
            id,
            namespace,
            key,
            profile,
        }) = self.publisher.upgrade().and_then(|entry| {
            std::ptr::eq(entry.authority.endpoint()?.worker(), worker)
                .then(|| entry.authority.declaration())?
        })
        else {
            return Err(Refusal::Inactive);
        };
        let selector = Selector::new(namespace, key, Some(id)).map_err(|_| Refusal::Inactive)?;
        let owner = self.publisher;
        let local = self.interest.registrar.local;
        self.interest.enqueue(
            Some(owner.clone()),
            Box::new(move |_| {
                Ok(
                    Grant::subscribe(selector, self.target, u32::MAX, move |publication| {
                        publication.origin == local.0.get()
                            && publication.profile == profile
                            && owner.upgrade().is_some_and(|entry| entry.active())
                    })
                    .with_local(install),
                )
            }),
        )
    }
}

impl Registration {
    pub fn prepare_local(
        &self,
        handle: NonZeroU64,
        target: Target,
    ) -> (InterestLease, LocalSubscription) {
        let (lease, interest) = self.1.prepare(handle);
        let subscription = LocalSubscription {
            interest,
            publisher: Shared::downgrade(&self.0),
            target,
        };
        (lease, subscription)
    }

    pub fn active(&self) -> bool {
        self.0.active()
    }
}

type Authorize = Box<dyn FnOnce(InterestScope<'_>) -> Result<Grant, interest::Error> + Send>;

enum Request {
    Publisher {
        local: Id,
        entry: Weak<Entry>,
    },
    Acquire {
        local: Id,
        handle: NonZeroU64,
        lease: Weak<()>,
        authorize: Authorize,
        publisher: Option<Weak<Entry>>,
    },
    Select {
        local: Id,
        lease: Weak<()>,
        ticket: Match,
        selection: u32,
    },
}

/// The controller owns the only strong lifetime. Release must not need
/// capacity on the same queue used to announce new interests.
#[must_use]
pub struct InterestLease {
    handle: NonZeroU64,
    registrar: Registrar,
    lifetime: Option<OutputLifetime>,
}

impl Drop for InterestLease {
    fn drop(&mut self) {
        drop(self.lifetime.take());
        self.registrar.withdrawals.notify_one();
    }
}

impl InterestLease {
    pub fn select(&self, ticket: Match, selection: u32) -> Result<(), Refusal> {
        if ticket.handle != self.handle {
            return Err(Refusal::Inactive);
        }
        self.registrar.enqueue(Request::Select {
            local: self.registrar.local,
            lease: self.lifetime.as_ref().ok_or(Refusal::Inactive)?.weak(),
            ticket,
            selection,
        })
    }
}

pub(crate) struct Directory {
    local: NodeId,
    generation: NonZeroU64,
    origins: std::collections::BTreeMap<NodeId, Id>,
    members: std::collections::BTreeMap<u64, NodeId>,
}

impl Directory {
    // Only the active import identifies the immediate peer. The publication
    // origin can be several hops away, or in a different region.
    pub(crate) fn relay(&self, cutoff: &OutputCutoff) -> Option<(NodeId, NonZeroU64, NodeId, u64)> {
        let (router, epoch) = cutoff.relay()?;
        Some((
            self.local,
            self.generation,
            *self.members.get(&router)?,
            epoch,
        ))
    }
}

#[derive(Clone)]
pub struct Registrar {
    local: Id,
    directory: Shared<Directory>,
    requests: mpsc::Sender<Request>,
    withdrawals: Shared<Notify>,
}

/// A worker can submit only while the controller still owns this lease.
#[must_use]
pub struct PreparedInterest {
    registrar: Registrar,
    handle: NonZeroU64,
    lease: Weak<()>,
}

impl PreparedInterest {
    pub(crate) fn directory(&self) -> Shared<Directory> {
        self.registrar.directory.clone()
    }

    pub fn submit(
        self,
        authorize: impl FnOnce(InterestScope<'_>) -> Result<Grant, interest::Error> + Send + 'static,
    ) -> Result<(), Refusal> {
        self.enqueue(None, Box::new(authorize))
    }

    fn enqueue(self, publisher: Option<Weak<Entry>>, authorize: Authorize) -> Result<(), Refusal> {
        if self.lease.strong_count() == 0 {
            return Err(Refusal::Inactive);
        }
        self.registrar.enqueue(Request::Acquire {
            publisher,
            local: self.registrar.local,
            handle: self.handle,
            lease: self.lease,
            authorize,
        })
    }
}

impl Registrar {
    /// Ownership names members, not their logical routers. Never guess
    /// between the two sides of a gateway.
    pub fn origin(&self, member: pulsebeam_core::identity::NodeId) -> Option<Id> {
        self.directory.origins.get(&member).copied()
    }

    pub fn prepare(&self, handle: NonZeroU64) -> (InterestLease, PreparedInterest) {
        let lifetime = OutputLifetime::default();
        let interest = PreparedInterest {
            registrar: self.clone(),
            handle,
            lease: lifetime.weak(),
        };
        (
            InterestLease {
                handle,
                registrar: self.clone(),
                lifetime: Some(lifetime),
            },
            interest,
        )
    }

    /// Expand endpoint grants on the owning router in registration order.
    /// All selectors share one admission decision, handle and withdrawal.
    pub fn acquire(
        &self,
        handle: NonZeroU64,
        authorize: impl FnOnce(InterestScope<'_>) -> Result<Grant, interest::Error> + Send + 'static,
    ) -> Result<InterestLease, Refusal> {
        let (lease, interest) = self.prepare(handle);
        interest.submit(authorize)?;
        Ok(lease)
    }

    fn enqueue(&self, request: Request) -> Result<(), Refusal> {
        self.requests
            .try_send(request)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => Refusal::Full,
                mpsc::error::TrySendError::Closed(_) => Refusal::Inactive,
            })
    }

    pub fn register(&self, authority: impl OriginAuthority) -> Result<Registration, Refusal> {
        let endpoint = authority.endpoint().ok_or(Refusal::Inactive)?;
        if endpoint.worker().claimed.swap(true, Ordering::AcqRel) {
            return Err(Refusal::Inactive);
        }
        let entry = Shared::new(Entry {
            authority: Shared::new(authority),
            port: OnceLock::new(),
        });
        self.enqueue(Request::Publisher {
            local: self.local,
            entry: Shared::downgrade(&entry),
        })?;
        Ok(Registration(entry, self.clone()))
    }
}

pub(super) struct Queue {
    local_edge: Option<Id>,
    directory: Shared<Directory>,
    requests: mpsc::Sender<Request>,
    registrations: Cell<Option<mpsc::Receiver<Request>>>,
    withdrawals: Shared<Notify>,
    pub(super) installations: Installations,
    budget: Budget,
    sender: mpsc::Sender<Pending>,
    receiver: Cell<Option<mpsc::Receiver<Pending>>>,
}

impl Queue {
    pub(super) fn closed(&self) -> bool {
        self.sender.is_closed()
    }
    pub(super) fn new(plan: &super::Plan, member: NodeId, generation: NonZeroU64) -> Self {
        let declarations = plan.declarations.get();
        let interests = plan.interests.get();
        let mut origins = plan.edges.clone();
        let local_edge = origins.remove(&member);
        let (sender, receiver) = mpsc::channel(declarations.saturating_mul(8).min(4096));
        let (requests, registrations) =
            mpsc::channel(declarations.saturating_add(interests).min(4096));
        Self {
            requests,
            registrations: Cell::new(Some(registrations)),
            installations: Installations::default(),
            withdrawals: Shared::default(),
            budget: plan.budget,
            local_edge,
            directory: Shared::new(Directory {
                local: member,
                generation,
                origins,
                members: plan
                    .routers
                    .iter()
                    .map(|(id, router)| (id.0.get(), router.member))
                    .collect(),
            }),
            sender,
            receiver: Cell::new(Some(receiver)),
        }
    }
}

impl Host {
    /// A transit-only member cannot attach an application controller.
    pub fn registrar(&self) -> Result<Registrar, Error> {
        let local = self.ingress.local_edge.ok_or(Error::PublisherDenied)?;
        Ok(Registrar {
            local,
            directory: self.ingress.directory.clone(),
            requests: self.ingress.requests.clone(),
            withdrawals: self.ingress.withdrawals.clone(),
        })
    }

    /// Capture the exact installation before dispatching callbacks. A nested
    /// withdrawal or republication must not transfer this worker to a new owner.
    pub fn publish(
        &self,
        local: Id,
        authority: impl OriginAuthority,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<Shared<Ingress>, Error> {
        let authority = Shared::new(authority);
        let worker = authority.endpoint().map(Endpoint::worker);
        if worker.is_some_and(|w| w.claimed.swap(true, Ordering::AcqRel)) {
            return Err(Error::PublisherDenied);
        }
        let (port, updates) = self.install(local, authority.clone()).inspect_err(|_| {
            if let Some(worker) = worker {
                worker.claimed.store(false, Ordering::Release);
            }
        })?;
        self.drain(local.0.get(), updates, &mut emit)?;
        Ok(port)
    }

    fn install(
        &self,
        local: Id,
        authority: Shared<dyn OriginAuthority>,
    ) -> Result<(Shared<Ingress>, super::Updates), Error> {
        let input = authority.declaration().ok_or(Error::PublisherDenied)?;
        let Input::Publish { id, profile, .. } = input else {
            return Err(Error::UnexpectedRecord);
        };
        if self.ingress.sender.is_closed() || !authority.can_publish(id, profile) {
            return Err(Error::PublisherDenied);
        }
        let local = local.0.get();
        let worker = authority.endpoint().map(Endpoint::worker);
        let (updates, origin) = {
            let mut router = self.owner(local)?.borrow_mut();
            let updates = router.submit(input)?;
            let declarations = router.declarations();
            let publisher = declarations.publisher(id).ok_or(Error::PublisherDenied)?;
            let origin = SharedOrigin::new(Origin {
                local,
                publisher,
                profile,
                demanded: Default::default(),
                authority: authority.clone(),
                withdrawals: self.ingress.withdrawals.clone(),
            });
            declarations
                .attach_feedback(id, SharedOrigin::downgrade(&origin))
                .ok_or(Error::PublisherDenied)?;
            (updates, origin)
        };
        let ingress = Shared::new(Ingress {
            installations: self.ingress.installations.clone(),
            origin,
            budget: self.ingress.budget,
            sender: self.ingress.sender.clone(),
        });
        if let Some(worker) = worker {
            worker
                .port
                .set(Shared::downgrade(&ingress))
                .map_err(|_| Error::PublisherDenied)?;
            // A concurrent fence before assignment could not wake this member.
            if !ingress.origin.active() {
                worker.recheck();
            }
        }
        Ok((ingress, updates))
    }

    fn register(&self, request: Request, mut emit: impl FnMut(u64, Event<'_>)) {
        match request {
            Request::Publisher { local, entry } => self.register_publisher(local, entry, emit),
            Request::Acquire {
                local,
                handle,
                lease,
                authorize,
                publisher,
            } => {
                if lease.strong_count() == 0 {
                    return;
                }
                // Never announce a local interest for a refused or already
                // withdrawn registration, not even for one routing turn.
                if publisher.as_ref().is_some_and(|request| {
                    !request
                        .upgrade()
                        .is_some_and(|publisher| publisher.active())
                }) {
                    emit(
                        local.0.get(),
                        Event::InterestRefused {
                            handle,
                            error: Error::PublisherDenied,
                        },
                    );
                    return;
                }
                let result = self.owner(local.0.get()).and_then(|router| {
                    authorize(router.borrow().interest_scope()).map_err(Error::Interest)
                });
                let grant = match result {
                    Ok(grant) => grant.leased(lease.clone()),
                    Err(error) => {
                        emit(local.0.get(), Event::InterestRefused { handle, error });
                        return;
                    }
                };
                if lease.strong_count() == 0 {
                    return;
                }
                let local = local.0.get();
                let mut installed = false;
                let result = self.submit(local, Input::Acquire(handle, grant), |owner, event| {
                    if publisher.is_some()
                        && local == owner
                        && let Event::Control(super::Output::Local(super::Change::Install(
                            delivery,
                        ))) = &event
                        && delivery.selected.handle == handle
                    {
                        installed = true;
                    } else {
                        emit(owner, event);
                    }
                });
                if let Err(error) = result {
                    emit(local, Event::InterestRefused { handle, error });
                } else if publisher.is_some()
                    && !installed
                    && self
                        .owner(local)
                        .is_ok_and(|router| router.borrow().edge().owns_lease(handle, &lease))
                {
                    // A local publication must already be present. Never
                    // retain an orphan interest waiting for a replacement.
                    if let Err(error) = self.submit(local, Input::Release(handle), &mut emit) {
                        emit(local, Event::Failure(error));
                    }
                    emit(
                        local,
                        Event::InterestRefused {
                            handle,
                            error: Error::PublisherDenied,
                        },
                    );
                }
            }
            Request::Select {
                local,
                lease,
                ticket,
                selection,
            } => {
                if lease.strong_count() == 0
                    || !self
                        .router(local)
                        .is_some_and(|router| router.edge().owns_selection(ticket, &lease))
                {
                    return;
                }
                let local = local.0.get();
                if let Err(error) = self.submit(local, Input::Select(ticket, selection), &mut emit)
                {
                    emit(local, Event::Failure(error));
                }
            }
        }
    }

    fn register_publisher(
        &self,
        local: Id,
        entry: Weak<Entry>,
        mut emit: impl FnMut(u64, Event<'_>),
    ) {
        let Some(entry) = entry.upgrade() else {
            return;
        };
        let result = self
            .install(local, entry.authority.clone())
            .and_then(|(port, updates)| {
                entry.port.set(port).map_err(|_| Error::PublisherDenied)?;
                drop(entry);
                self.drain(local.0.get(), updates, &mut emit)
            });
        if let Err(error) = result {
            emit(local.0.get(), Event::Failure(error));
        }
    }

    fn withdraw_abandoned(&self, mut emit: impl FnMut(u64, Event<'_>)) {
        // One wake covers all abandoned ports, independently of media
        // capacity. Release the router borrow before reentrant callbacks.
        for (&local, router) in &self.routers {
            let handles = router.borrow().edge().abandoned();
            if !handles.is_empty()
                && let Err(error) = self.submit(local, Input::Revoke(handles), &mut emit)
            {
                emit(local, Event::Failure(error));
            }
            let abandoned: Vec<_> = router.borrow().declarations().abandoned().collect();
            for publisher in abandoned {
                if let Err(error) = self.submit(local, Input::Unpublish(publisher), &mut emit) {
                    emit(local, Event::Failure(error));
                }
            }
        }
    }

    pub(super) fn drive_ingress(
        &self,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<impl Future<Output = anyhow::Result<()>>> {
        let mut receiver = self
            .ingress
            .receiver
            .take()
            .ok_or_else(|| anyhow::anyhow!("Fabric ingress already started"))?;
        let mut registrations = self
            .ingress
            .registrations
            .take()
            .ok_or_else(|| anyhow::anyhow!("Fabric registration already started"))?;
        Ok(async move {
            loop {
                let pending = pulsebeam_runtime::select! {
                    biased;
                    () = self.ingress.withdrawals.notified() => {
                        self.withdraw_abandoned(&mut emit);
                        continue;
                    }
                    request = registrations.recv() => {
                        self.register(request.ok_or_else(|| anyhow::anyhow!("Fabric registration stopped"))?, &mut emit);
                        // A continuous stream of controller requests must
                        // not starve media already waiting on this member.
                        let Ok(packet) = receiver.try_recv() else { continue };
                        packet
                    }
                    packet = receiver.recv() => packet.ok_or_else(||anyhow::anyhow!("Fabric ingress stopped"))?,
                };
                if let Some(origin) = pending.origin.upgrade()
                    && pending.current(&origin)
                    && let Err(error) = self.originate_at(
                        pending.frontier,
                        origin.local,
                        &origin.publisher,
                        &pending.image,
                        origin
                            .authority
                            .endpoint()
                            .map(|endpoint| (endpoint, pending.arrival, pending.complete)),
                        &mut emit,
                    )
                {
                    emit(origin.local, Event::Failure(error));
                }
            }
        })
    }
}
