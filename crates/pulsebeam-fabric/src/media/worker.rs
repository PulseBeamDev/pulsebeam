use std::{
    cell::{Ref, RefCell, RefMut},
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    num::NonZeroU64,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use pulsebeam_runtime::{
    rt::{
        WorkerSlot, WorkerStartup,
        readiness::{Readiness, Work},
    },
    time::Instant,
};

use crate::distribution::{ChildPort, Id, SourceHandle, SubscriberSpace};

use super::{
    expectation::DataExpectation,
    fanout::{Emission, SourceFanout},
    reliable::{ExpectationError, ExpectationWrite, NoticeWork, PortNotice, ReceiverObligation},
};

mod admission;
mod ingress;
mod reader;
pub use admission::{MediaAdmission, MediaBindingId, MediaOwner};
pub use ingress::{
    FeedbackId, MediaInbox, MediaIngress, MediaMesh, OrderedFeedback, OrderedRepairImage,
    PreparedFeedback, PreparedMediaGroup, PreparedOrderedPort, Replica, RoutingProjection,
};
pub use reader::{LocalReader, ReadPort, ReadReceipt};

const MEDIA: WorkerSlot<WorkerMedia> = WorkerSlot::FABRIC;

#[derive(Clone, Debug)]
pub enum PreparedMediaControl {
    Unsequenced,
    Rtp(PreparedFeedback),
    Ordered(PreparedOrderedPort),
}

type SourceState = Rc<RefCell<SourceFanout>>;

struct InstalledSource {
    installation: Id,
    state: SourceState,
    emission: Emission,
    publisher: bool,
    subscribers: BTreeSet<SubscriberSpace>,
    ordered_ports: BTreeMap<ChildPort, SubscriberSpace>,
    ordered_source: Option<Rc<RefCell<OrderedSourceState>>>,
    feedback: Option<Rc<RefCell<FeedbackState>>>,
}

const ORDERED_FEEDBACK_LIMIT: usize = 64;

struct OrderedSourceState {
    active: BTreeSet<ChildPort>,
    pending: VecDeque<(ChildPort, OrderedFeedback)>,
    wake: ReaderWake,
}

pub struct OrderedSourceRegistration {
    state: Rc<RefCell<OrderedSourceState>>,
    port: ChildPort,
}

impl OrderedSourceRegistration {
    pub fn port(&self) -> ChildPort {
        self.port
    }
}

impl Drop for OrderedSourceRegistration {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        state.active.remove(&self.port);
        state.pending.retain(|(port, _)| *port != self.port);
        state.wake.update(!state.pending.is_empty());
    }
}

struct FeedbackState {
    active: BTreeSet<FeedbackId>,
    pending: BTreeSet<FeedbackId>,
    wake: ReaderWake,
}

pub struct FeedbackRegistration {
    state: Rc<RefCell<FeedbackState>>,
    id: FeedbackId,
}

impl FeedbackRegistration {
    pub fn id(&self) -> FeedbackId {
        self.id
    }
}

impl Drop for FeedbackRegistration {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        state.active.remove(&self.id);
        state.pending.remove(&self.id);
        state.wake.update(!state.pending.is_empty());
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Residence {
    Local(NonZeroU64),
    Remote(Replica),
}

type Sources = BTreeMap<Residence, InstalledSource>;

/// Retained source and replica state resident on a single runtime worker.
#[derive(Clone, Default)]
pub struct WorkerMedia(Rc<RefCell<Sources>>);

impl WorkerMedia {
    pub fn current() -> io::Result<Self> {
        MEDIA.with(|media| media.clone())
    }

    fn attach(startup: &mut WorkerStartup<'_>) -> io::Result<Self> {
        let media = Self::default();
        startup.register(MEDIA, Rc::new(RefCell::new(media.clone())))?;
        Ok(media)
    }

    pub fn insert(&self, fanout: SourceFanout) -> ResidentSource {
        self.install(Residence::Local(Id::allocate().generation()), fanout, None)
    }

    /// A prepared relationship may attach another reader to the same exact
    /// source on this worker. Callers still install and authorize its branch separately.
    pub fn install_replica(
        &self,
        incarnation: NonZeroU64,
        emission: Emission,
        space: SubscriberSpace,
    ) -> Option<ResidentSource> {
        let residence = Residence::Local(incarnation);
        let mut sources = self.0.borrow_mut();
        let installed = sources.get_mut(&residence)?;
        if !installed.publisher {
            return None;
        }
        self.lease(residence, installed, emission, space)
    }

    pub fn bind_remote(
        &self,
        replica: Replica,
        emission: Emission,
        space: SubscriberSpace,
    ) -> Option<ResidentSource> {
        if pulsebeam_runtime::rt::current_worker().is_some_and(|worker| worker != replica.worker())
        {
            return None;
        }
        let residence = Residence::Remote(replica);
        if let Some(installed) = self.0.borrow_mut().get_mut(&residence) {
            return self.lease(residence, installed, emission, space);
        }
        Some(self.install(residence, SourceFanout::new(emission), Some(space)))
    }

    fn project_ordered(
        &self,
        residence: Residence,
        port: ChildPort,
        now: Instant,
        expires: Instant,
        unit: DataExpectation,
        receivers: &[ReceiverObligation],
    ) -> ExpectationWrite {
        let sources = self.0.borrow();
        let Some(installed) = sources.get(&residence) else {
            return ExpectationWrite::Revoked;
        };
        let Some(&space) = installed.ordered_ports.get(&port) else {
            return ExpectationWrite::Revoked;
        };
        match installed
            .state
            .borrow_mut()
            .project_data_expectation(space, now, expires, unit, receivers)
        {
            Ok(_) => ExpectationWrite::Queued,
            Err(ExpectationError::Capacity) => ExpectationWrite::Backpressured,
            Err(_) => ExpectationWrite::Revoked,
        }
    }

    fn receive_ordered_repair(
        &self,
        residence: Residence,
        port: ChildPort,
        now: Instant,
        image: OrderedRepairImage,
    ) {
        let sources = self.0.borrow();
        if let Some(installed) = sources.get(&residence)
            && let Some(&space) = installed.ordered_ports.get(&port)
        {
            installed
                .state
                .borrow_mut()
                .enqueue_projected_repair(space, now, image);
        }
    }

    fn queue_ordered_feedback(
        &self,
        source: NonZeroU64,
        port: ChildPort,
        event: OrderedFeedback,
    ) -> ExpectationWrite {
        let sources = self.0.borrow();
        let Some(state) = sources
            .get(&Residence::Local(source))
            .and_then(|s| s.ordered_source.as_ref())
        else {
            return ExpectationWrite::Revoked;
        };
        let mut state = state.borrow_mut();
        if !state.active.contains(&port) {
            return ExpectationWrite::Revoked;
        }
        if state.pending.contains(&(port, event)) {
            return ExpectationWrite::Queued;
        }
        if state.pending.len() >= ORDERED_FEEDBACK_LIMIT {
            return ExpectationWrite::Backpressured;
        }
        state.pending.push_back((port, event));
        state.wake.update(true);
        ExpectationWrite::Queued
    }

    fn request_refresh(&self, source: NonZeroU64, id: FeedbackId) -> bool {
        let sources = self.0.borrow();
        let Some(state) = sources
            .get(&Residence::Local(source))
            .and_then(|s| s.feedback.as_ref())
        else {
            return false;
        };
        let mut state = state.borrow_mut();
        if !state.active.contains(&id) {
            return false;
        }
        if state.pending.insert(id) {
            state.wake.update(true);
        }
        true
    }

    fn lease(
        &self,
        residence: Residence,
        installed: &mut InstalledSource,
        emission: Emission,
        space: SubscriberSpace,
    ) -> Option<ResidentSource> {
        if installed.emission != emission || !installed.subscribers.insert(space) {
            return None;
        }
        Some(ResidentSource {
            owner: self.clone(),
            residence,
            installation: installed.installation,
            state: installed.state.clone(),
            space: Some(space),
        })
    }

    fn install(
        &self,
        residence: Residence,
        fanout: SourceFanout,
        space: Option<SubscriberSpace>,
    ) -> ResidentSource {
        let emission = fanout.emission();
        let state = Rc::new(RefCell::new(fanout));
        let installation = Id::allocate();
        let replaced = self.0.borrow_mut().insert(
            residence,
            InstalledSource {
                installation,
                state: state.clone(),
                emission,
                publisher: space.is_none(),
                subscribers: space.into_iter().collect(),
                ordered_ports: BTreeMap::new(),
                ordered_source: None,
                feedback: None,
            },
        );
        debug_assert!(
            replaced.is_none(),
            "an installed source keeps its exact state"
        );
        ResidentSource {
            owner: self.clone(),
            residence,
            installation,
            state,
            space,
        }
    }
}

/// The installation's lease on retained state. Packet borrows cannot outlive it.
pub struct ResidentSource {
    owner: WorkerMedia,
    residence: Residence,
    installation: Id,
    state: SourceState,
    space: Option<SubscriberSpace>,
}

impl ResidentSource {
    pub fn incarnation(&self) -> NonZeroU64 {
        match self.residence {
            Residence::Local(incarnation) => incarnation,
            Residence::Remote(replica) => replica.source(),
        }
    }

    pub fn register_ordered(&self, port: &PreparedOrderedPort) -> bool {
        let Some(space) = self.space else {
            return false;
        };
        if self.residence != port.residence
            || pulsebeam_runtime::rt::current_worker().is_some_and(|worker| worker != port.worker)
        {
            return false;
        }
        let mut sources = self.owner.0.borrow_mut();
        let Some(installed) = sources.get_mut(&self.residence) else {
            return false;
        };
        if installed.emission.profile() != pulsebeam_core::fabric::Profile::Data {
            return false;
        }
        if let Some(bound) = installed.ordered_ports.get(&port.id()) {
            return *bound == space;
        }
        if installed
            .ordered_ports
            .values()
            .any(|bound| *bound == space)
        {
            return false;
        }
        installed.ordered_ports.insert(port.id(), space);
        installed
            .state
            .borrow_mut()
            .attach_ordered_projection(space);
        true
    }

    pub fn register_ordered_source(
        &self,
        prepared: &PreparedOrderedPort,
        ready: &ReadyPort,
        source: SourceHandle,
    ) -> Option<OrderedSourceRegistration> {
        if self.space.is_some()
            || self.residence != Residence::Local(prepared.source())
            || pulsebeam_runtime::rt::current_worker()
                .is_some_and(|worker| worker != prepared.origin)
        {
            return None;
        }
        let mut sources = self.owner.0.borrow_mut();
        let installed = sources.get_mut(&self.residence)?;
        if installed.emission.profile() != pulsebeam_core::fabric::Profile::Data {
            return None;
        }
        if installed.ordered_source.is_none() {
            installed.ordered_source = Some(Rc::new(RefCell::new(OrderedSourceState {
                active: BTreeSet::new(),
                pending: VecDeque::new(),
                wake: ready.bind(source)?,
            })));
        }
        let state = installed.ordered_source.as_ref()?;
        let port = prepared.id();
        state
            .borrow_mut()
            .active
            .insert(port)
            .then(|| OrderedSourceRegistration {
                state: state.clone(),
                port,
            })
    }

    pub fn take_ordered_feedback(&self) -> Option<(ChildPort, OrderedFeedback)> {
        if self.space.is_some() {
            return None;
        }
        let sources = self.owner.0.borrow();
        let mut state = sources
            .get(&self.residence)?
            .ordered_source
            .as_ref()?
            .borrow_mut();
        let event = state.pending.pop_front()?;
        state.wake.update(!state.pending.is_empty());
        Some(event)
    }

    pub fn send_ordered_feedback(
        &self,
        port: &PreparedOrderedPort,
        event: OrderedFeedback,
    ) -> ExpectationWrite {
        let Some(space) = self.space.filter(|_| self.residence == port.residence) else {
            return ExpectationWrite::Revoked;
        };
        let active = self
            .owner
            .0
            .borrow()
            .get(&self.residence)
            .is_some_and(|s| s.ordered_ports.get(&port.id()) == Some(&space));
        if active {
            port.feedback(&self.owner, event)
        } else {
            ExpectationWrite::Revoked
        }
    }

    pub fn register_feedback(
        &self,
        feedback: &PreparedFeedback,
        port: &ReadyPort,
        source: SourceHandle,
    ) -> Option<FeedbackRegistration> {
        if self.residence != Residence::Local(feedback.source()) || self.space.is_some() {
            return None;
        }
        let mut sources = self.owner.0.borrow_mut();
        let installed = sources.get_mut(&self.residence)?;
        if installed.feedback.is_none() {
            installed.feedback = Some(Rc::new(RefCell::new(FeedbackState {
                active: BTreeSet::new(),
                pending: BTreeSet::new(),
                wake: port.bind(source)?,
            })));
        }
        let state = installed.feedback.as_ref()?;
        let id = feedback.id();
        state
            .borrow_mut()
            .active
            .insert(id)
            .then(|| FeedbackRegistration {
                state: state.clone(),
                id,
            })
    }

    pub fn take_refresh(&self) -> Option<FeedbackId> {
        let sources = self.owner.0.borrow();
        let mut state = sources
            .get(&self.residence)?
            .feedback
            .as_ref()?
            .borrow_mut();
        let id = state.pending.pop_first()?;
        state.wake.update(!state.pending.is_empty());
        Some(id)
    }

    pub fn send_ordered_repair(
        &self,
        port: &PreparedOrderedPort,
        now: Instant,
        image: OrderedRepairImage,
    ) {
        if self.space.is_none() && self.residence == Residence::Local(port.source()) {
            port.repair(&self.owner, now, image);
        }
    }

    pub fn project_ordered(
        &self,
        port: &PreparedOrderedPort,
        now: Instant,
        notice: PortNotice,
    ) -> ExpectationWrite {
        if self.space.is_some() || self.incarnation() != port.source() {
            return ExpectationWrite::Revoked;
        }
        port.project(&self.owner, now, notice)
    }

    pub fn send_initial_child_notices(
        &self,
        now: Instant,
        unit: DataExpectation,
        mut send: impl FnMut(PortNotice) -> ExpectationWrite,
    ) {
        let notices = self.read().initial_child_notices(now, unit);
        for work in notices {
            self.send_notice(now, work, &mut send);
        }
    }

    pub fn tick_child_notice(
        &self,
        now: Instant,
        send: impl FnOnce(PortNotice) -> ExpectationWrite,
    ) {
        let work = self.read().next_child_notice(now);
        if let Some(work) = work {
            self.send_notice(now, work, send);
        }
    }

    fn send_notice(
        &self,
        now: Instant,
        mut work: NoticeWork,
        send: impl FnOnce(PortNotice) -> ExpectationWrite,
    ) {
        // A local projection can reenter this residence. Do not carry a fanout
        // borrow across its handoff.
        let result = work.notice.take().map_or(ExpectationWrite::Revoked, send);
        self.write().settle_child_notice(now, work, result);
    }

    pub fn read(&self) -> Ref<'_, SourceFanout> {
        self.state.borrow()
    }

    pub fn write(&self) -> RefMut<'_, SourceFanout> {
        self.state.borrow_mut()
    }
}

/// Exact source readiness for one pinned consumer sharing the worker store.
#[derive(Clone, Default)]
pub struct ReadyPort(Rc<RefCell<ReadyState>>);

#[derive(Default)]
struct ReadyState {
    sources: Readiness<SourceHandle>,
    waker: Option<Waker>,
}

impl ReadyPort {
    pub fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut ready = self.0.borrow_mut();
        if ready.sources.next_action(Instant::now()).is_some() {
            ready.waker = None;
            Poll::Ready(())
        } else {
            match &mut ready.waker {
                Some(waker) => waker.clone_from(cx.waker()),
                slot @ None => *slot = Some(cx.waker().clone()),
            }
            Poll::Pending
        }
    }

    pub fn begin_turn(&self) {
        self.0.borrow_mut().waker = None;
    }

    pub fn take(&self, now: Instant) -> Option<SourceHandle> {
        self.0
            .borrow_mut()
            .sources
            .take(now)
            .map(|(source, _)| source)
    }

    pub(super) fn bind(&self, source: SourceHandle) -> Option<ReaderWake> {
        self.0
            .borrow_mut()
            .sources
            .register(source)
            .then(|| ReaderWake {
                port: self.clone(),
                source,
            })
    }
}

pub(super) struct ReaderWake {
    port: ReadyPort,
    source: SourceHandle,
}

impl ReaderWake {
    pub(super) fn update(&self, readable: bool) {
        let wake = {
            let mut state = self.port.0.borrow_mut();
            state.sources.update(
                self.source,
                Work {
                    read: readable,
                    ..Work::default()
                },
            );
            if readable { state.waker.take() } else { None }
        };
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

impl Drop for ReaderWake {
    fn drop(&mut self) {
        self.port.0.borrow_mut().sources.retire(self.source);
    }
}

impl Drop for ResidentSource {
    fn drop(&mut self) {
        let mut sources = self.owner.0.borrow_mut();
        let Some(installed) = sources.get_mut(&self.residence) else {
            debug_assert!(false, "resident source must have an installation");
            return;
        };
        if let Some(space) = self.space {
            installed.subscribers.remove(&space);
            installed.ordered_ports.retain(|_, bound| *bound != space);
            let mut state = self.state.borrow_mut();
            state.detach_ordered_projection(space);
            state.retain_destinations(|subscriber| subscriber.space() != space);
        } else {
            installed.publisher = false;
            installed.ordered_source = None;
            installed.feedback = None;
            self.state.borrow_mut().fence();
        }
        if !installed.publisher && installed.subscribers.is_empty() {
            sources.remove(&self.residence);
        }
    }
}
