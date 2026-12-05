use super::{
    ExecutionConfig, ManagedService, RunnableJoin, RunnableRegistration, RunnableService, Service,
    WorkerStartup,
    managed::ServiceFuture,
    migration_ownership::{
        MoveStamp, Runnable, Transit, accepts_move, matches_move, next_generation,
    },
    reserved_lane::{LanePermit, LaneRx, LaneTx, reserved_lane},
    runnable::RunnableTask,
    worker_local::{WorkerLocal, WorkerOccupancy},
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    num::NonZeroUsize,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::JoinSet,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub struct ServiceSnapshot {
    pub id: usize,
    #[cfg(feature = "sim")]
    pub service_type: &'static str,
    pub generation: u64,
    pub at: Instant,
    /// Poll wall time accumulated by this owner, including before handoff.
    pub busy: Duration,
    /// Runnable wait accumulated by the pinned service; survives handoff.
    pub scheduling_wait: Duration,
}

#[derive(Debug)]
pub struct WorkerSnapshot {
    pub worker: usize,
    pub epoch: u64,
    pub services: Vec<ServiceSnapshot>,
    #[cfg(feature = "sim")]
    pinned: Vec<(usize, &'static str)>,
    pub scheduling_wait: Duration,
}

/// Latest cumulative occupancy per worker, in worker index order. Unlike a
/// residency observation, occupancy remains valid across owner changes.
#[derive(Clone)]
pub struct WorkerOccupancies(Vec<watch::Receiver<WorkerOccupancy>>);

impl WorkerOccupancies {
    pub fn iter(&self) -> impl Iterator<Item = WorkerOccupancy> + '_ {
        self.0.iter().map(|worker| *worker.borrow())
    }
}

/// A complete observation, invalidated while a service changes workers.
#[derive(Debug)]
pub struct ExecutionSnapshot {
    pub epoch: u64,
    pub at: Instant,
    pub workers: Vec<WorkerSnapshot>,
}

#[cfg(feature = "sim")]
impl ExecutionSnapshot {
    pub fn pinned_services(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.pinned_service_types()
            .map(|(id, worker, _)| (id, worker))
    }

    /// Concrete types of the pinned services the executor actually started.
    pub fn pinned_service_types(&self) -> impl Iterator<Item = (usize, usize, &'static str)> + '_ {
        self.workers.iter().flat_map(|worker| {
            worker
                .pinned
                .iter()
                .map(|&(id, kind)| (id, worker.worker, kind))
        })
    }
}

/// Bounded execution control without an autonomous placement policy.
#[derive(Clone)]
pub struct MigrationHandle {
    requests: mpsc::Sender<Relocation>,
    observed: watch::Receiver<Option<ExecutionSnapshot>>,
}

pub struct Migration {
    completed: oneshot::Receiver<io::Result<()>>,
}

impl Migration {
    pub async fn wait(self) -> io::Result<()> {
        self.completed.await.map_err(io::Error::other)?
    }

    pub fn try_complete(&mut self) -> io::Result<bool> {
        match self.completed.try_recv() {
            Ok(result) => result.map(|()| true),
            Err(oneshot::error::TryRecvError::Empty) => Ok(false),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

impl MigrationHandle {
    /// Borrow the latest complete observation without maintaining another residency map.
    pub fn with_snapshot<R>(&self, read: impl FnOnce(Option<&ExecutionSnapshot>) -> R) -> R {
        read(self.observed.borrow().as_ref())
    }

    pub fn try_move_service(&self, id: usize, destination: usize) -> io::Result<Migration> {
        self.request_move(
            id,
            destination,
            #[cfg(feature = "sim")]
            SimMove::Normal,
        )
    }

    fn request_move(
        &self,
        id: usize,
        destination: usize,
        #[cfg(feature = "sim")] script: SimMove,
    ) -> io::Result<Migration> {
        let (reply, completed) = oneshot::channel();
        self.requests
            .try_send(Relocation {
                id,
                destination,
                reply,
                #[cfg(feature = "sim")]
                script,
            })
            .map_err(|_| io::Error::other("runtime relocation control unavailable"))?;
        Ok(Migration { completed })
    }

    pub async fn move_service(&self, id: usize, destination: usize) -> io::Result<()> {
        self.try_move_service(id, destination)?.wait().await
    }

    #[cfg(feature = "sim")]
    pub async fn fail_simulated_attach(
        &self,
        id: usize,
        destination: usize,
    ) -> io::Result<SimRejectedMove> {
        let (hit, observed) = oneshot::channel();
        let outcome = self
            .request_move(id, destination, SimMove::FailAttach(hit))?
            .wait()
            .await;
        if outcome.is_ok() {
            return Err(io::Error::other("attach fault did not reject the move"));
        }
        observed
            .await
            .map(SimRejectedMove)
            .map_err(|_| io::Error::other("move never reached destination attach"))
    }

    #[cfg(feature = "sim")]
    pub async fn retry_simulated_attach(
        &self,
        SimRejectedMove(previous): SimRejectedMove,
    ) -> io::Result<()> {
        self.request_move(
            previous.id,
            previous.destination,
            SimMove::ReplayRejection(previous),
        )?
        .wait()
        .await
    }
}

#[cfg(feature = "sim")]
pub struct SimRejectedMove(MoveStamp);

#[cfg(feature = "sim")]
enum SimMove {
    Normal,
    FailAttach(oneshot::Sender<MoveStamp>),
    ReplayRejection(MoveStamp),
}

struct Relocation {
    id: usize,
    destination: usize,
    reply: oneshot::Sender<io::Result<()>>,
    #[cfg(feature = "sim")]
    script: SimMove,
}
struct Pending {
    stamp: MoveStamp,
    phase: MovePhase,
    reply: oneshot::Sender<io::Result<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MovePhase {
    Preparing,
    Committing,
}

impl Pending {
    fn expects(&self, stamp: MoveStamp, phase: MovePhase) -> bool {
        self.phase == phase && matches_move(self.stamp, stamp)
    }
}

type Factory = Box<dyn FnOnce() -> io::Result<ServiceFuture> + Send>;
type PinnedFuture = Pin<Box<dyn Future<Output = io::Result<()>>>>;
#[cfg(not(feature = "sim"))]
type PinnedFactory = Box<dyn FnOnce(&mut WorkerStartup<'_>) -> io::Result<PinnedFuture> + Send>;
#[cfg(feature = "sim")]
type PinnedFactory = Box<dyn FnOnce(&mut WorkerStartup<'_>) -> io::Result<PinnedFuture>>;
const MOVE_DRAIN_LIMIT: Duration = Duration::from_secs(1);
const CONTROL_CAPACITY: usize = 64;
const CONTROL_LANE: NonZeroUsize = NonZeroUsize::new(CONTROL_CAPACITY).unwrap();
const PINNED_CAPACITY: NonZeroUsize = NonZeroUsize::new(64).unwrap();

struct PinnedStart {
    id: usize,
    service_type: &'static str,
    factory: PinnedFactory,
    slot: OwnedSemaphorePermit,
    ready: oneshot::Sender<io::Result<()>>,
}
// Keep runtime-assigned IDs disjoint from caller-assigned bootstrap IDs.
const FIRST_REGISTERED_ID: usize = 1 << (usize::BITS - 1);

struct MoveRequest {
    stamp: MoveStamp,
    slot: OwnedSemaphorePermit,
    delivery: LanePermit<Command>,
    outbound: ArrivalControl,
}

enum Request {
    Move(MoveRequest),
    Sample(oneshot::Sender<ServiceSnapshot>),
}

type ServiceOwner = Runnable<ServiceFuture, OwnedSemaphorePermit>;
type ServiceTransit = Transit<ServiceFuture, OwnedSemaphorePermit>;

struct Arrival {
    owner: ServiceTransit,
    outbound: Option<ArrivalControl>,
}

struct ArrivalControl {
    rollback: LanePermit<Command>,
    commit: LanePermit<Command>,
    #[cfg(feature = "sim")]
    script: SimMove,
}

enum Command {
    Start {
        id: usize,
        factory: Factory,
        slot: OwnedSemaphorePermit,
        ready: oneshot::Sender<io::Result<()>>,
    },
    Arrive(Arrival),
    Commit(MoveStamp),
    Move(MoveRequest),
    Snapshot(u64),
}

enum Event {
    Started {
        id: usize,
        worker: usize,
        movable: bool,
        ready: oneshot::Sender<io::Result<()>>,
    },
    Retired {
        id: usize,
        worker: usize,
        generation: u64,
        joined: oneshot::Sender<io::Result<()>>,
        result: io::Result<()>,
    },
    Snapshot(WorkerSnapshot),
    Prepared(MoveStamp, usize, LanePermit<Command>),
    Moved(MoveStamp, usize),
    Rejected(MoveStamp, usize),
}

struct Resident {
    generation: u64,
    moving: Option<MoveStamp>,
    requests: mpsc::Sender<Request>,
}

enum Departure {
    Move(ServiceOwner, MoveRequest, DetachResult),
    Retired(ServiceOwner, io::Result<()>),
}

enum DetachResult {
    Detached,
    FreezeFailed(io::Error),
    DetachFailed(io::Error),
}

enum MoveProgress {
    Frozen(io::Result<()>),
    Expired,
    Retired(io::Result<()>),
}

struct Measured<'a> {
    local: &'a Rc<WorkerLocal>,
    future: &'a mut ServiceFuture,
}

impl Future for Measured<'_> {
    type Output = io::Result<()>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let local = self.local;
        let (result, elapsed) = local.measure_poll(|| self.future.as_mut().poll(cx));
        self.future.as_mut().record_busy(elapsed);
        result
    }
}

async fn envelope(
    mut owner: ServiceOwner,
    mut requests: mpsc::Receiver<Request>,
    shutdown: CancellationToken,
    local: Rc<WorkerLocal>,
) -> Departure {
    let (id, _, generation) = owner.stamp();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break Departure::Retired(owner, Ok(())),
            request = requests.recv() => match request {
                Some(Request::Sample(reply)) => {
                    let _ = reply.send(ServiceSnapshot {
                        id,
                        #[cfg(feature = "sim")]
                        service_type: owner.future().as_ref().service_type(),
                        generation,
                        at: Instant::now(),
                        busy: owner.future().as_ref().busy(),
                        scheduling_wait: owner.future().as_ref().scheduling_wait(),
                    });
                }
                Some(Request::Move(request)) => {
                    let drain = std::future::poll_fn(|cx| {
                        match local.with(|| owner.future_mut().as_mut().poll_move(request.stamp, cx)) {
                            Poll::Ready(result) => Poll::Ready(MoveProgress::Frozen(result)),
                            Poll::Pending => Pin::new(&mut Measured { local: &local, future: owner.future_mut() })
                                .poll(cx).map(MoveProgress::Retired),
                        }
                    });
                    match tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => MoveProgress::Retired(Ok(())),
                        _ = tokio::time::sleep(MOVE_DRAIN_LIMIT) => MoveProgress::Expired,
                        progress = drain => progress,
                    } {
                        MoveProgress::Frozen(Ok(())) => {
                            let result = match local.with(|| owner.future_mut().as_mut().detach()) {
                                Ok(()) => DetachResult::Detached,
                                Err(error) => DetachResult::DetachFailed(error),
                            };
                            break Departure::Move(owner, request, result);
                        }
                        MoveProgress::Frozen(Err(error)) => break Departure::Move(owner, request, DetachResult::FreezeFailed(error)),
                        MoveProgress::Expired => break Departure::Move(owner, request, DetachResult::FreezeFailed(io::ErrorKind::TimedOut.into())),
                        MoveProgress::Retired(result) => break Departure::Retired(owner, result),
                    }
                }
                None => break Departure::Retired(owner, Err(io::Error::other("service control channel closed"))),
            },
            result = (Measured { local: &local, future: owner.future_mut() }) => break Departure::Retired(owner, result),
        }
    }
}

async fn run_pinned(
    mut future: PinnedFuture,
    stop: CancellationToken,
    _slot: OwnedSemaphorePermit,
    local: Rc<WorkerLocal>,
) -> io::Result<()> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        result = std::future::poll_fn(|cx| local.measure_poll(|| future.as_mut().poll(cx)).0) => {
            result.and_then(|_| Err(io::Error::other("pinned service exited before node shutdown")))
        }
    }
}

fn install(
    owner: ServiceOwner,
    residents: &mut HashMap<usize, Resident>,
    tasks: &mut JoinSet<Departure>,
    shutdown: &CancellationToken,
    local: &Rc<WorkerLocal>,
) {
    let (id, _, generation) = owner.stamp();
    let (requests, receiver) = mpsc::channel(2);
    residents.insert(
        id,
        Resident {
            generation,
            moving: None,
            requests,
        },
    );
    tasks.spawn_local(envelope(owner, receiver, shutdown.clone(), local.clone()));
}

async fn worker_loop(
    worker: usize,
    mut commands: LaneRx<Command>,
    mut pinned: LaneRx<PinnedStart>,
    events: pulsebeam_queue::Sender<Event>,
    occupancy: watch::Sender<WorkerOccupancy>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    struct CancelOnExit(CancellationToken);
    impl Drop for CancelOnExit {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _cancel_on_exit = CancelOnExit(shutdown.clone());
    let local = WorkerLocal::new(worker);
    let mut residents = HashMap::<usize, Resident>::new();
    let mut pinned_ids = HashMap::new();
    let mut pinned_tasks = JoinSet::new();
    let mut pinned_open = true;
    // Only one move can be outstanding. Attempt IDs are monotone across all owners.
    let mut last_attempt = 0;
    let mut prepared: Option<ServiceTransit> = None;
    let mut tasks = JoinSet::<Departure>::new();
    let mut samples = JoinSet::<Option<WorkerSnapshot>>::new();
    let result = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => {
                let (mut source, moving, retirement) = match result {
                    Ok(Departure::Move(owner, request, result)) => (owner, Some((request, result)), None),
                    Ok(Departure::Retired(owner, result)) => (owner, None, Some(result)),
                    Err(error) => break Err(io::Error::other(error)),
                };
                let (id, _, generation) = source.stamp();
                let Some(resident) = residents.remove(&id) else { break Err(io::Error::other("departing service has no resident owner")); };
                if let Some((request, result)) = moving {
                    let stamp = request.stamp;
                    if !resident.moving.is_some_and(|moving| matches_move(moving, stamp)) {
                        break Err(io::Error::other("departing service has no matching move"));
                    }
                    let Some(owner) = source.depart(stamp, request.slot) else {
                        break Err(io::Error::other("departing owner does not match the move"));
                    };
                    let rollback = match result {
                        DetachResult::Detached => None,
                        DetachResult::FreezeFailed(error) => Some((false, error)),
                        DetachResult::DetachFailed(error) => Some((true, error)),
                    };
                    if let Some((reattach, error)) = rollback {
                        let Some(mut owner) = owner.rollback() else {
                            break Err(io::Error::other("invalid source restoration"));
                        };
                        if let Err(restore) = local.with(|| {
                            if reattach {
                                owner.future_mut().as_mut().attach()?;
                                owner.future_mut().as_mut().resume_move(stamp)
                            } else {
                                owner.future_mut().as_mut().abort_move(stamp)
                            }
                        }) {
                            let joined = owner.future_mut().as_mut().take_completion();
                            drop(owner);
                            break Err(failed_restoration(joined, format!("source move failed ({error}) and restoration failed: {restore}")));
                        }
                        let Some(owner) = owner.install(worker, true) else {
                            break Err(io::Error::other("restored owner does not belong to the source"));
                        };
                        install(owner, &mut residents, &mut tasks, &shutdown, &local);
                        let _ = events.send(Event::Rejected(stamp, worker)).await;
                    } else {
                        if request.delivery.send(Command::Arrive(Arrival {
                            owner,
                            outbound: Some(request.outbound),
                        })).is_err() {
                            break coordinator_stopped(&shutdown, "destination stopped during handoff");
                        }
                    }
                } else if let Some(result) = retirement {
                    let joined = source.future_mut().as_mut().take_completion();
                    source.retire();
                    if let Some(joined) = joined {
                        if events.send(Event::Retired { id, worker, generation, joined, result }).await.is_err() {
                            break coordinator_stopped(&shutdown, "execution coordinator stopped during retirement");
                        }
                        continue;
                    }
                    if let Err(error) = result { break Err(error); }
                    if !shutdown.is_cancelled() {
                        break Err(io::Error::other("managed service exited before node shutdown"));
                    }
                }
            }
            Some(result) = samples.join_next() => {
                match result {
                    Ok(Some(snapshot)) => { if events.send(Event::Snapshot(snapshot)).await.is_err() { break coordinator_stopped(&shutdown, "execution coordinator stopped during sampling"); } }
                    Ok(None) => {}
                    Err(error) => break Err(io::Error::other(error)),
                }
            }
            Some(result) = pinned_tasks.join_next() => {
                break result.map_err(io::Error::other).and_then(|result| result);
            }
            start = pinned.recv(), if pinned_open => {
                if let Some(PinnedStart { id, service_type, factory, slot, ready }) = start {
                    if residents.contains_key(&id) || pinned_ids.contains_key(&id) {
                        let _ = ready.send(Err(io::Error::other("duplicate service identity")));
                        continue;
                    }
                    match local.startup(factory) {
                        Ok(future) => {
                            pinned_ids.insert(id, service_type);
                            pinned_tasks.spawn_local(run_pinned(future, shutdown.clone(), slot, local.clone()));
                            if events.send(Event::Started { id, worker, ready, movable: false }).await.is_err() {
                                break coordinator_stopped(&shutdown, "execution coordinator stopped during pinned start");
                            }
                        }
                        Err(error) => { let _ = ready.send(Err(error)); }
                    }
                } else {
                    pinned_open = false;
                }
            }
            command = commands.recv() => match command {
                Some(Command::Start {id, factory, slot, ready}) => {
                    if residents.contains_key(&id) || pinned_ids.contains_key(&id) {
                        let _ = ready.send(Err(io::Error::other("duplicate service identity")));
                        continue;
                    }
                    match local.with(factory) {
                        Ok(future) => {
                            install(Runnable::initial(id, worker, future, slot), &mut residents, &mut tasks, &shutdown, &local);
                            if events.send(Event::Started { id, worker, ready, movable: true }).await.is_err() {
                                break coordinator_stopped(&shutdown, "execution coordinator stopped during start");
                            }
                        }
                        Err(error) => { let _ = ready.send(Err(error)); }
                    }
                }
                Some(Command::Arrive(mut arrival)) => {
                    let stamp = arrival.owner.route();
                    let id = stamp.id;
                    let returning = arrival.owner.is_returning();
                    if arrival.owner.target() != worker || returning != arrival.outbound.is_none() {
                        break Err(io::Error::other("invalid service handoff route"));
                    }
                    if prepared.is_some() || residents.contains_key(&id) || pinned_ids.contains_key(&id) {
                        break Err(io::Error::other("duplicate service owner at destination"));
                    }
                    let attach = || local.with(|| arrival.owner.future_mut().as_mut().attach());
                    #[cfg(not(feature = "sim"))]
                    let attached = { let mut attach = attach; attach() };
                    #[cfg(feature = "sim")]
                    let attached = match arrival.outbound.as_mut().map(|outbound| std::mem::replace(&mut outbound.script, SimMove::Normal)) {
                        Some(SimMove::FailAttach(hit)) => {
                            let _ = hit.send(stamp);
                            Err(io::Error::other("simulated destination attach fault"))
                        }
                        Some(SimMove::ReplayRejection(previous)) => {
                            let mut attach = attach;
                            let result = attach();
                            if result.is_ok() {
                                if previous.id != stamp.id || previous.source != stamp.source
                                    || previous.destination != stamp.destination || previous.previous != stamp.previous
                                    || previous.generation != stamp.generation || previous.attempt >= stamp.attempt
                                {
                                    break Err(io::Error::other("replayed rejection is not for the prior attach attempt"));
                                }
                                // The real coordinator observes the old rejection while the retry is preparing.
                                if events.send(Event::Rejected(previous, previous.source)).await.is_err() {
                                    break coordinator_stopped(&shutdown, "execution coordinator stopped before replay");
                                }
                            }
                            result
                        }
                        _ => { let mut attach = attach; attach() }
                    };
                    match (attached, arrival.outbound) {
                        (Ok(()), Some(outbound)) => {
                            prepared = Some(arrival.owner);
                            if events.send(Event::Prepared(stamp, worker, outbound.commit)).await.is_err() {
                                break coordinator_stopped(&shutdown, "execution coordinator stopped during preparation");
                            }
                        }
                        (Ok(()), None) => {
                            let Some(mut owner) = arrival.owner.install(worker, true) else {
                                break Err(io::Error::other("returning owner does not belong to this worker"));
                            };
                            if let Err(error) = local.with(|| owner.future_mut().as_mut().resume_move(stamp)) {
                                let joined = owner.future_mut().as_mut().take_completion();
                                owner.retire();
                                break Err(failed_restoration(joined, error.to_string()));
                            }
                            install(owner, &mut residents, &mut tasks, &shutdown, &local);
                            if events.send(Event::Rejected(stamp, worker)).await.is_err() {
                                break coordinator_stopped(&shutdown, "execution coordinator stopped during rollback");
                            }
                        }
                        (Err(_), Some(outbound)) => {
                            let Some(owner) = arrival.owner.rollback() else {
                                break Err(io::Error::other("service cannot roll back twice"));
                            };
                            if outbound.rollback.send(Command::Arrive(Arrival { owner, outbound: None })).is_err() {
                                break coordinator_stopped(&shutdown, "source stopped during rollback");
                            }
                        }
                        (Err(error), None) => {
                            let joined = arrival.owner.future_mut().as_mut().take_completion();
                            drop(arrival.owner);
                            break Err(failed_restoration(joined, format!("service registration and rollback failed: {error}")));
                        }
                    }
                }
                Some(Command::Commit(stamp)) => {
                    if !prepared.as_ref().is_some_and(|owner| matches_move(owner.route(), stamp)) {
                        continue;
                    }
                    let Some(mut owner) = prepared.take().and_then(|owner| owner.install(worker, true)) else {
                        break Err(io::Error::other("committed owner not prepared here"));
                    };
                    if let Err(error) = local.with(|| owner.future_mut().as_mut().resume_move(stamp)) {
                        let joined = owner.future_mut().as_mut().take_completion();
                        owner.retire();
                        break Err(failed_restoration(joined, error.to_string()));
                    }
                    install(owner, &mut residents, &mut tasks, &shutdown, &local);
                    if events.send(Event::Moved(stamp, worker)).await.is_err() {
                        break coordinator_stopped(&shutdown, "execution coordinator stopped during commit");
                    }
                }
                Some(Command::Move(request)) => {
                    let stamp = request.stamp;
                    if stamp.attempt <= last_attempt {
                        continue;
                    }
                    last_attempt = stamp.attempt;
                    let accepted = residents.get_mut(&stamp.id).is_some_and(|resident| {
                        if resident.moving.is_some() || !accepts_move(stamp.id, worker, resident.generation, stamp)
                            || resident.requests.try_send(Request::Move(request)).is_err() {
                            return false;
                        }
                        resident.moving = Some(stamp);
                        true
                    });
                    if !accepted { let _ = events.send(Event::Rejected(stamp, worker)).await; }
                }
                Some(Command::Snapshot(epoch)) => {
                    // Publish even if the residency cohort can't be completed.
                    occupancy.send_replace(local.occupancy());
                    if !samples.is_empty() { continue; }
                    let mut replies = Vec::with_capacity(residents.len());
                    let mut complete = true;
                    for resident in residents.values() {
                        let (reply, receiver) = oneshot::channel();
                        if resident.requests.try_send(Request::Sample(reply)).is_ok() { replies.push(receiver); }
                        else { complete = false; break; }
                    }
                    if !complete { continue; }
                    #[cfg(feature = "sim")]
                    let pinned = pinned_ids.iter().map(|(&id, &kind)| (id, kind)).collect();
                    samples.spawn(async move {
                        let mut services = Vec::with_capacity(replies.len());
                        let mut scheduling_wait = Duration::ZERO;
                        for receiver in replies {
                            let Ok(sample) = receiver.await else { return None; };
                            scheduling_wait = scheduling_wait.saturating_add(sample.scheduling_wait);
                            services.push(sample);
                        }
                        Some(WorkerSnapshot { worker, epoch, services, #[cfg(feature = "sim")] pinned, scheduling_wait })
                    });
                }
                None => break Ok(()),
            }
        }
    };
    shutdown.cancel();
    drop(prepared);
    commands.close();
    pinned.close();
    pinned_tasks.abort_all();
    while pinned_tasks.join_next().await.is_some() {}
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    samples.abort_all();
    while samples.join_next().await.is_some() {}
    // A producer may have reserved mailbox space just before close. Drain
    // after aborting the envelopes, which can themselves hold move reservations.
    while commands.recv().await.is_some() {}
    while pinned.recv().await.is_some() {}
    result
}

fn failed_restoration(
    joined: Option<oneshot::Sender<io::Result<()>>>,
    message: String,
) -> io::Error {
    if let Some(joined) = joined {
        let _ = joined.send(Err(io::Error::other(message.clone())));
    }
    io::Error::other(message)
}

fn coordinator_stopped(shutdown: &CancellationToken, message: &'static str) -> io::Result<()> {
    if shutdown.is_cancelled() {
        Ok(())
    } else {
        Err(io::Error::other(message))
    }
}

#[derive(Clone)]
struct WorkerControl {
    commands: LaneTx<Command>,
    slots: Arc<Semaphore>,
}

impl WorkerControl {
    fn reserve_slot(&self) -> io::Result<OwnedSemaphorePermit> {
        self.slots.clone().try_acquire_owned().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "data worker has no service slots",
            )
        })
    }
}

struct Worker {
    control: WorkerControl,
    pinned: LaneTx<PinnedStart>,
    pinned_slots: Arc<Semaphore>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

/// An uninstalled owner and its initial resident capacity. Dropping it rolls
/// back admission; successful registration transfers the slot to the worker.
pub struct ResidentReservation {
    registrar: Arc<[WorkerControl]>,
    worker: usize,
    id: usize,
    slot: OwnedSemaphorePermit,
}

impl ResidentReservation {
    pub fn worker(&self) -> usize {
        self.worker
    }
}

impl std::fmt::Debug for ResidentReservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResidentReservation")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Cloneable admission access to an already running executor. Does not own its lifetime.
#[derive(Clone)]
pub struct RunnableRegistrar {
    workers: Arc<[WorkerControl]>,
    next_id: Arc<AtomicUsize>,
    shutdown: CancellationToken,
}

impl RunnableRegistrar {
    pub fn reserve(&self, worker: usize) -> io::Result<ResidentReservation> {
        if self.shutdown.is_cancelled() {
            return Err(admission_stopped());
        }
        let slot = self
            .workers
            .get(worker)
            .ok_or_else(unknown_worker)?
            .reserve_slot()?;
        let id = self
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| io::Error::other("runnable service IDs exhausted"))?;
        Ok(ResidentReservation {
            registrar: self.workers.clone(),
            worker,
            id,
            slot,
        })
    }

    /// Least occupied among eligible workers. The caller's order breaks ties.
    pub fn reserve_available(&self, eligible: &[usize]) -> io::Result<ResidentReservation> {
        let mut candidates: Vec<_> = eligible
            .iter()
            .copied()
            .filter_map(|index| {
                let permits = self.workers.get(index)?.slots.available_permits();
                (permits > 0).then_some((index, permits))
            })
            .collect();
        candidates.sort_by_key(|&(_, available)| std::cmp::Reverse(available));
        for (worker, _) in candidates {
            match self.reserve(worker) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                result => return result,
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "no eligible data worker has a resident slot",
        ))
    }

    /// Enqueue a runnable on `worker`, reserving its initial resident slot.
    ///
    /// Returns `WouldBlock` if the worker's slots or control mailbox are full.
    /// On error the runnable is dropped. On success the executor owns it, even
    /// if the caller drops the receipt or stops waiting for installation.
    pub fn try_register_on<R: RunnableService>(
        &self,
        worker: usize,
        runnable: R,
    ) -> io::Result<RunnableRegistration> {
        self.try_register_on_with(worker, || runnable)
    }

    /// Reserve the resident slot, mailbox entry and logical ID before taking
    /// the runnable from its current owner. A rejected admission does not call
    /// `take`; an accepted admission calls it synchronously and exactly once.
    pub fn try_register_on_with<R: RunnableService>(
        &self,
        worker: usize,
        take: impl FnOnce() -> R,
    ) -> io::Result<RunnableRegistration> {
        self.try_register_on_prepared(worker, || Ok(take()))
    }

    /// Like reserve-before-take, but a failed preparation releases the reservation
    /// without enqueuing a start. The caller owns any state it did not transfer.
    pub fn try_register_on_prepared<R: RunnableService>(
        &self,
        worker: usize,
        prepare: impl FnOnce() -> io::Result<R>,
    ) -> io::Result<RunnableRegistration> {
        self.try_register_on_prepared_with_output(worker, || Ok((prepare()?, ())))
            .map(|(registration, ())| registration)
    }

    /// Return the old owner's preparation metadata with the registration.
    pub fn try_register_on_prepared_with_output<R: RunnableService, T>(
        &self,
        worker: usize,
        prepare: impl FnOnce() -> io::Result<(R, T)>,
    ) -> io::Result<(RunnableRegistration, T)> {
        self.try_register_reserved(&mut Some(self.reserve(worker)?), prepare)
    }

    /// Transfer a staged owner without acquiring a second resident slot.
    pub fn try_register_reserved<R: RunnableService, T>(
        &self,
        reservation: &mut Option<ResidentReservation>,
        prepare: impl FnOnce() -> io::Result<(R, T)>,
    ) -> io::Result<(RunnableRegistration, T)> {
        let reserved = reservation
            .as_ref()
            .filter(|r| Arc::ptr_eq(&self.workers, &r.registrar))
            .ok_or_else(unknown_worker)?;
        if self.shutdown.is_cancelled() {
            return Err(admission_stopped());
        }
        let worker = self
            .workers
            .get(reserved.worker)
            .ok_or_else(unknown_worker)?;
        let command = worker.commands.try_reserve_owned()?;
        let (runnable, output) = prepare()?;
        let Some(ResidentReservation { id, slot, .. }) = reservation.take() else {
            crate::fatal!("checked reservation disappeared during preparation");
        };
        let (task, join) = RunnableTask::new(runnable);
        let (ready, started) = oneshot::channel();
        if command
            .send(Command::Start {
                id,
                factory: Box::new(move || Ok(Box::pin(task))),
                slot,
                ready,
            })
            .is_err()
        {
            // Preparation already took ownership. Report a lost start on the
            // receipt rather than pretending that the caller still owns it.
            self.shutdown.cancel();
        }
        Ok((RunnableRegistration::new(id, started, join), output))
    }
}

fn unknown_worker() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unknown data worker")
}

fn admission_stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "data executor stopped")
}

/// Owns data workers, service tasks, execution control and their complete joins.
pub struct DataExecutor {
    config: ExecutionConfig,
    started: HashSet<usize>,
    next_runnable_id: Arc<AtomicUsize>,
    control: Option<MigrationHandle>,
    occupancies: WorkerOccupancies,
    workers: Vec<Worker>,
    local: JoinSet<io::Result<()>>,
    coordinator: Option<tokio::task::JoinHandle<io::Result<()>>>,
    shutdown: CancellationToken,
}

impl Drop for DataExecutor {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl DataExecutor {
    pub async fn new(config: ExecutionConfig, shutdown: CancellationToken) -> io::Result<Self> {
        let slots_per_worker = config.resident_capacity.get();
        if slots_per_worker > Semaphore::MAX_PERMITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many resident slots",
            ));
        }
        let mut executor = Self {
            config,
            started: HashSet::new(),
            next_runnable_id: Arc::new(AtomicUsize::new(FIRST_REGISTERED_ID)),
            control: None,
            occupancies: WorkerOccupancies(Vec::with_capacity(config.workers.get())),
            workers: Vec::new(),
            local: JoinSet::new(),
            coordinator: None,
            shutdown,
        };
        let (events, receiver) = pulsebeam_queue::bounded(CONTROL_LANE);
        for index in 0..config.workers.get() {
            let (commands, incoming) = reserved_lane(CONTROL_LANE);
            let (pinned, launches) = reserved_lane(PINNED_CAPACITY);
            let worker = Worker {
                control: WorkerControl {
                    commands,
                    slots: Arc::new(Semaphore::new(slots_per_worker)),
                },
                pinned,
                pinned_slots: Arc::new(Semaphore::new(PINNED_CAPACITY.get())),
                thread: None,
            };
            let (occupancy, observed) = watch::channel(WorkerOccupancy::default());
            executor.occupancies.0.push(observed);
            let stop = executor.shutdown.clone();
            if config.current_runtime {
                let events = events.clone();
                executor.local.spawn_local(async move {
                    tokio::task::LocalSet::new()
                        .run_until(worker_loop(
                            index, incoming, launches, events, occupancy, stop,
                        ))
                        .await
                });
                executor.workers.push(worker);
            } else {
                #[cfg(feature = "sim")]
                return Err(io::Error::other(
                    "simulated workers must stay on their host runtime",
                ));
                #[cfg(not(feature = "sim"))]
                {
                    let mut worker = worker;
                    let result = executor
                        .start_native_worker(
                            index,
                            &mut worker,
                            incoming,
                            launches,
                            events.clone(),
                            occupancy,
                        )
                        .await;
                    executor.workers.push(worker);
                    if let Err(error) = result {
                        executor.finish().await?;
                        return Err(error);
                    }
                }
            }
        }
        executor.start_coordinator(receiver);
        Ok(executor)
    }

    #[cfg(not(feature = "sim"))]
    #[allow(
        clippy::disallowed_methods,
        reason = "worker bootstrap enters its owned runtime once"
    )]
    async fn start_native_worker(
        &self,
        index: usize,
        worker: &mut Worker,
        incoming: LaneRx<Command>,
        launches: LaneRx<PinnedStart>,
        events: pulsebeam_queue::Sender<Event>,
        occupancy: watch::Sender<WorkerOccupancy>,
    ) -> io::Result<()> {
        let cores = core_affinity::get_core_ids().unwrap_or_default();
        let (ready, started) = oneshot::channel();
        let stop = self.shutdown.clone();
        let core = index
            .checked_rem(cores.len())
            .and_then(|i| cores.get(i))
            .copied();
        let thread = std::thread::Builder::new()
            .name(format!("pb-data-{index}"))
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .enable_alt_timer()
                    .build_local(tokio::runtime::LocalOptions::default())
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return Ok(());
                    }
                };
                let realtime = super::process::tune_data_thread(core);
                metrics::gauge!("data_worker_realtime", "worker" => index.to_string())
                    .set(f64::from(realtime));
                if ready.send(Ok(())).is_err() {
                    return Ok(());
                }
                runtime.block_on(worker_loop(
                    index, incoming, launches, events, occupancy, stop,
                ))
            })?;
        worker.thread = Some(thread);
        started.await.map_err(io::Error::other)?
    }

    /// Observe worker poll occupancy on the executor's existing sample cadence.
    pub fn worker_occupancies(&self) -> WorkerOccupancies {
        self.occupancies.clone()
    }

    fn start_coordinator(&mut self, events: pulsebeam_queue::Receiver<Event>) {
        let (requests, relocations) = mpsc::channel(1);
        let (observations, observed) = watch::channel(None);
        self.control = Some(MigrationHandle { requests, observed });
        self.coordinator = Some(tokio::spawn(coordinate_execution(
            self.workers
                .iter()
                .map(|worker| worker.control.commands.clone())
                .collect(),
            self.workers
                .iter()
                .map(|worker| worker.control.slots.clone())
                .collect(),
            events,
            relocations,
            observations,
            self.shutdown.clone(),
        )));
    }

    /// Access bounded runnable admission without borrowing the executor across a start.
    /// Workers share their existing resident slots between registrations and handoffs.
    pub fn runnable_registrar(&self) -> RunnableRegistrar {
        RunnableRegistrar {
            workers: self
                .workers
                .iter()
                .map(|worker| worker.control.clone())
                .collect(),
            next_id: self.next_runnable_id.clone(),
            shutdown: self.shutdown.clone(),
        }
    }

    /// Bootstrap an independently addressed runnable with a caller-assigned ID.
    /// IDs with the high bit set are reserved for `RunnableRegistrar`.
    pub async fn spawn_runnable_on<R: RunnableService>(
        &mut self,
        id: usize,
        worker: usize,
        runnable: R,
    ) -> io::Result<RunnableJoin> {
        self.check_identity(id)?;
        self.check_worker(worker)?;
        let (task, join) = RunnableTask::new(runnable);
        self.spawn_factory(id, worker, Box::new(move || Ok(Box::pin(task))))
            .await?;
        Ok(join)
    }

    #[cfg(not(feature = "sim"))]
    pub async fn spawn_on<S: Service>(
        &mut self,
        id: usize,
        worker: usize,
        launch: impl FnOnce(&mut WorkerStartup<'_>) -> io::Result<ManagedService<S>> + Send + 'static,
    ) -> io::Result<()> {
        self.spawn_pinned::<S>(
            id,
            worker,
            Box::new(move |startup| Ok(Box::pin(launch(startup)?))),
        )
        .await
    }

    #[cfg(feature = "sim")]
    pub async fn spawn_on<S: Service>(
        &mut self,
        id: usize,
        worker: usize,
        launch: impl FnOnce(&mut WorkerStartup<'_>) -> io::Result<ManagedService<S>> + 'static,
    ) -> io::Result<()> {
        self.spawn_pinned::<S>(
            id,
            worker,
            Box::new(move |startup| Ok(Box::pin(launch(startup)?))),
        )
        .await
    }

    async fn spawn_pinned<S: Service>(
        &mut self,
        id: usize,
        worker: usize,
        factory: PinnedFactory,
    ) -> io::Result<()> {
        self.check_identity(id)?;
        let worker = self.workers.get(worker).ok_or_else(unknown_worker)?;
        let slot = worker
            .pinned_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "data worker has no pinned service slots",
                )
            })?;
        let (ready, started) = oneshot::channel();
        worker
            .pinned
            .send(PinnedStart {
                id,
                service_type: std::any::type_name::<S>(),
                factory,
                slot,
                ready,
            })
            .await?;
        self.wait_for_start(id, started).await
    }

    fn check_worker(&self, worker: usize) -> io::Result<()> {
        if worker < self.worker_count() {
            Ok(())
        } else {
            Err(unknown_worker())
        }
    }

    fn check_identity(&self, id: usize) -> io::Result<()> {
        if id >= FIRST_REGISTERED_ID {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "service identity is reserved for runnable admission",
            ));
        }
        // Identity remains reserved when the service leaves its initial worker.
        if self.started.contains(&id) {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "duplicate service identity",
            ))
        } else {
            Ok(())
        }
    }

    async fn spawn_factory(
        &mut self,
        id: usize,
        worker: usize,
        factory: Factory,
    ) -> io::Result<()> {
        let worker = &self.workers.get(worker).ok_or_else(unknown_worker)?.control;
        let slot = worker.reserve_slot()?;
        let (ready, started) = oneshot::channel();
        worker
            .commands
            .send(Command::Start {
                id,
                factory,
                slot,
                ready,
            })
            .await
            .map_err(|_| io::Error::other("data worker stopped"))?;
        self.wait_for_start(id, started).await
    }

    async fn wait_for_start(
        &mut self,
        id: usize,
        started: oneshot::Receiver<io::Result<()>>,
    ) -> io::Result<()> {
        // After enqueue the worker may install the owner even if the caller goes away.
        // Only an explicit launch failure releases this identity for retry.
        self.started.insert(id);
        let launched = started.await.map_err(io::Error::other)?;
        if launched.is_err() {
            self.started.remove(&id);
        }
        launched
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn migration_handle(&self) -> Option<MigrationHandle> {
        self.control.clone()
    }

    pub fn should_tune_control_thread(&self) -> bool {
        !self.config.current_runtime
    }

    /// Joining acknowledges service/socket destruction, including queued transfers.
    pub async fn finish(mut self) -> io::Result<()> {
        self.shutdown.cancel();
        let mut local_error = None;
        while let Some(result) = self.local.join_next().await {
            if let Err(error) = result.map_err(io::Error::other).and_then(|result| result) {
                local_error.get_or_insert(error);
            }
        }
        let threads: Vec<_> = self
            .workers
            .iter_mut()
            .filter_map(|worker| worker.thread.take())
            .collect();
        let joined = tokio::task::spawn_blocking(move || {
            let mut error = None;
            for thread in threads {
                match thread.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        error.get_or_insert(e);
                    }
                    Err(_) => {
                        error.get_or_insert_with(|| io::Error::other("data worker panicked"));
                    }
                }
            }
            error.map_or(Ok(()), Err)
        })
        .await
        .map_err(io::Error::other)?;
        // Workers have closed admission and dropped all remaining owners.
        self.workers.clear();
        if let Some(coordinator) = self.coordinator.take() {
            coordinator.await.map_err(io::Error::other)??;
        }
        joined?;
        local_error.map_or(Ok(()), Err)
    }
}

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
#[path = "executor_tests.rs"]
mod tests;

fn request_move(
    stamp: MoveStamp,
    commands: &[LaneTx<Command>],
    slots: &[Arc<Semaphore>],
    #[cfg(feature = "sim")] script: SimMove,
) -> io::Result<()> {
    let MoveStamp {
        source,
        destination,
        ..
    } = stamp;
    if source == destination {
        return Err(io::Error::other("service already resides on destination"));
    }
    let dest = commands
        .get(destination)
        .ok_or_else(|| io::Error::other("unknown destination worker"))?;
    let src = commands
        .get(source)
        .ok_or_else(|| io::Error::other("unknown source worker"))?;
    let slot = slots
        .get(destination)
        .ok_or_else(|| io::Error::other("unknown destination capacity"))?
        .clone()
        .try_acquire_owned()
        .map_err(io::Error::other)?;
    let delivery = dest.try_reserve_owned()?;
    let commit = dest.try_reserve_owned()?;
    let rollback = src.try_reserve_owned()?;
    src.try_send(Command::Move(MoveRequest {
        stamp,
        slot,
        delivery,
        outbound: ArrivalControl {
            rollback,
            commit,
            #[cfg(feature = "sim")]
            script,
        },
    }))
    .map_err(|_| io::Error::other("source worker control unavailable"))?;
    Ok(())
}

async fn coordinate_execution(
    commands: Vec<LaneTx<Command>>,
    slots: Vec<Arc<Semaphore>>,
    mut events: pulsebeam_queue::Receiver<Event>,
    mut relocations: mpsc::Receiver<Relocation>,
    observations: watch::Sender<Option<ExecutionSnapshot>>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut epoch = 0u64;
    let mut snapshots = HashMap::new();
    // Installed owners, not periodic load samples, authorize a move.
    let mut locations = HashMap::<usize, (usize, u64, bool)>::new();
    let mut pending: Option<Pending> = None;
    let mut last_attempt = 0u64;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            relocation = relocations.recv(), if !relocations.is_closed() => {
                if let Some(Relocation {id, destination, reply, #[cfg(feature = "sim")] script}) = relocation {
                    if pending.is_some() {
                        let _ = reply.send(Err(io::Error::other("a service move is already outstanding")));
                        continue;
                    }
                    let Some(&(source, previous, movable)) = locations.get(&id) else {
                        let _ = reply.send(Err(io::Error::new(io::ErrorKind::NotFound, "unknown service")));
                        continue;
                    };
                    if !movable {
                        let _ = reply.send(Err(io::Error::new(io::ErrorKind::Unsupported, "pinned service cannot move")));
                        continue;
                    }
                    let Some(generation) = next_generation(previous) else {
                        let _ = reply.send(Err(io::Error::other("migration generation exhausted")));
                        continue;
                    };
                    let Some(attempt) = last_attempt.checked_add(1) else {
                        let _ = reply.send(Err(io::Error::other("migration attempts exhausted")));
                        continue;
                    };
                    let stamp = MoveStamp { id, source, destination, previous, generation, attempt };
                    match request_move(stamp, &commands, &slots, #[cfg(feature = "sim")] script) {
                        Ok(()) => {
                            last_attempt = attempt;
                            pending = Some(Pending { stamp, phase: MovePhase::Preparing, reply });
                            epoch = epoch.saturating_add(1);
                            snapshots.clear();
                            observations.send_replace(None);
                        }
                        Err(error) => { let _ = reply.send(Err(error)); }
                    }
                }
            }
            event = events.recv() => match event {
                Some(Event::Started { id, worker, movable, ready }) => {
                    if locations.insert(id, (worker, 0, movable)).is_some() {
                        shutdown.cancel();
                        return Err(io::Error::other("runnable registered twice"));
                    }
                    epoch = epoch.saturating_add(1);
                    snapshots.clear();
                    observations.send_replace(None);
                    let _ = ready.send(Ok(()));
                }
                Some(Event::Retired { id, worker, generation, joined, result }) => {
                    if locations.get(&id).is_none_or(|&(current, installed, _)| current != worker || installed != generation) {
                        shutdown.cancel();
                        return Err(io::Error::other("retiring runnable is not registered on this worker"));
                    }
                    locations.remove(&id);
                    if pending.as_ref().is_some_and(|request| request.stamp.id == id)
                        && let Some(request) = pending.take()
                    {
                        let _ = request.reply.send(Err(io::Error::new(io::ErrorKind::NotFound, "runnable retired before moving")));
                    }
                    epoch = epoch.saturating_add(1);
                    snapshots.clear();
                    observations.send_replace(None);
                    let _ = joined.send(result);
                }
                Some(Event::Snapshot(snapshot)) if snapshot.epoch == epoch && pending.is_none() => {
                    metrics::gauge!("runtime_worker_runnable_wait_seconds", "worker" => snapshot.worker.to_string()).set(snapshot.scheduling_wait.as_secs_f64());
                    snapshots.insert(snapshot.worker, snapshot);
                    if snapshots.len() == commands.len() {
                        let cohort: Vec<_> = (0..commands.len()).filter_map(|i| snapshots.remove(&i)).collect();
                        observations.send_replace(Some(ExecutionSnapshot { epoch, at: Instant::now(), workers: cohort }));
                    }
                }
                Some(Event::Snapshot(_)) => {}
                Some(Event::Prepared(stamp, worker, commit)) => {
                    let Some(request) = pending.as_mut().filter(|request| {
                        worker == stamp.destination && request.expects(stamp, MovePhase::Preparing)
                    }) else { continue; };
                    request.phase = MovePhase::Committing;
                    if commit.send(Command::Commit(stamp)).is_err() {
                        shutdown.cancel();
                        return Err(io::Error::other("destination stopped before committing migration"));
                    }
                }
                Some(Event::Moved(stamp, worker)) => {
                    if worker != stamp.destination || !pending.as_ref().is_some_and(|request| {
                        request.expects(stamp, MovePhase::Committing)
                    }) { continue; }
                    locations.insert(stamp.id, (worker, stamp.generation, true));
                    observations.send_replace(None);
                    if let Some(request) = pending.take() { let _ = request.reply.send(Ok(())); }
                    metrics::counter!("runtime_owner_moves").increment(1);
                }
                Some(Event::Rejected(stamp, worker)) => {
                    if worker != stamp.source || !pending.as_ref().is_some_and(|request| {
                        request.expects(stamp, MovePhase::Preparing)
                    }) { continue; }
                    if let Some(request) = pending.take() {
                        let _ = request.reply.send(Err(io::Error::other("service relocation rejected or rolled back")));
                    }
                    observations.send_replace(None);
                }
                None => { shutdown.cancel(); return Err(io::Error::other("all data worker event channels closed")); }
            },
            _ = interval.tick(), if pending.is_none() => {
                epoch = epoch.saturating_add(1);
                snapshots.clear();
                for sender in &commands {
                    if sender.try_send(Command::Snapshot(epoch)).is_err() { snapshots.clear(); break; }
                }
            }
        }
    }
}
