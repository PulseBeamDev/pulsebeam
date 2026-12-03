use super::{
    ExecutionConfig, ManagedService, Profile, RunnableJoin, RunnableRegistration, RunnableService,
    Service,
    managed::ServiceFuture,
    migration_ownership::{
        MoveStamp, Runnable, Transit, accepts_move, matches_move, next_generation,
    },
    runnable::RunnableTask,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    pin::Pin,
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
    pub generation: u64,
    pub at: Instant,
    /// Poll wall time accumulated by this envelope; restarts after handoff or rollback.
    pub busy: Duration,
    /// Runnable wait accumulated by the pinned service; survives handoff.
    pub scheduling_wait: Duration,
}

#[derive(Debug)]
pub struct WorkerSnapshot {
    pub worker: usize,
    pub epoch: u64,
    pub services: Vec<ServiceSnapshot>,
    pub scheduling_wait: Duration,
}

/// A complete observation, invalidated while a service changes workers.
#[derive(Debug)]
pub struct ExecutionSnapshot {
    pub epoch: u64,
    pub at: Instant,
    pub workers: Vec<WorkerSnapshot>,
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
        let (reply, completed) = oneshot::channel();
        self.requests
            .try_send(Relocation {
                id,
                destination,
                reply,
            })
            .map_err(|_| io::Error::other("runtime relocation control unavailable"))?;
        Ok(Migration { completed })
    }

    pub async fn move_service(&self, id: usize, destination: usize) -> io::Result<()> {
        self.try_move_service(id, destination)?
            .completed
            .await
            .map_err(io::Error::other)?
    }
}

struct Relocation {
    id: usize,
    destination: usize,
    reply: oneshot::Sender<io::Result<()>>,
}
struct Pending {
    stamp: MoveStamp,
    reply: oneshot::Sender<io::Result<()>>,
}

type Factory = Box<dyn FnOnce() -> io::Result<ServiceFuture> + Send>;
const CONTROL_CAPACITY: usize = 64;
// Keep runtime-assigned IDs disjoint from caller-assigned bootstrap IDs.
const FIRST_REGISTERED_ID: usize = 1 << (usize::BITS - 1);

struct MoveRequest {
    stamp: MoveStamp,
    slot: OwnedSemaphorePermit,
    delivery: mpsc::OwnedPermit<Command>,
    rollback: mpsc::OwnedPermit<Command>,
}

enum Request {
    Move(MoveRequest),
    Sample(oneshot::Sender<ServiceSnapshot>),
}

type ServiceOwner = Runnable<ServiceFuture, OwnedSemaphorePermit>;
type ServiceTransit = Transit<ServiceFuture, OwnedSemaphorePermit>;

struct Arrival {
    owner: ServiceTransit,
    rollback: Option<mpsc::OwnedPermit<Command>>,
}

enum Command {
    Start {
        id: usize,
        factory: Factory,
        slot: OwnedSemaphorePermit,
        ready: oneshot::Sender<io::Result<()>>,
    },
    Arrive(Arrival),
    Move(MoveRequest),
    Snapshot(u64),
}

enum Event {
    Started {
        id: usize,
        worker: usize,
        ready: oneshot::Sender<io::Result<()>>,
    },
    Retired {
        id: usize,
        worker: usize,
        joined: oneshot::Sender<io::Result<()>>,
        result: io::Result<()>,
    },
    Snapshot(WorkerSnapshot),
    Moved(MoveStamp),
    Rejected(MoveStamp),
}

struct Resident {
    generation: u64,
    moving: bool,
    requests: mpsc::Sender<Request>,
}

struct Departure {
    owner: ServiceOwner,
    request: Option<MoveRequest>,
    result: io::Result<()>,
}

struct Measured<'a> {
    future: &'a mut ServiceFuture,
    busy: &'a mut Duration,
}

impl Future for Measured<'_> {
    type Output = io::Result<()>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let start = Instant::now();
        let result = self.future.as_mut().poll(cx);
        *self.busy = self.busy.saturating_add(start.elapsed());
        result
    }
}

async fn envelope(
    mut owner: ServiceOwner,
    mut requests: mpsc::Receiver<Request>,
    shutdown: CancellationToken,
) -> Departure {
    let (id, _, generation) = owner.stamp();
    let mut busy = Duration::ZERO;
    let (request, result) = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break (None, Ok(())),
            request = requests.recv() => match request {
                Some(Request::Sample(reply)) => {
                    let _ = reply.send(ServiceSnapshot {
                        id,
                        generation,
                        at: Instant::now(),
                        busy,
                        scheduling_wait: owner.future().as_ref().scheduling_wait(),
                    });
                }
                Some(Request::Move(request)) => {
                    let result = owner.future_mut().as_mut().detach();
                    break (Some(request), result);
                }
                None => break (None, Err(io::Error::other("service control channel closed"))),
            },
            result = (Measured { future: owner.future_mut(), busy: &mut busy }) => break (None, result),
        }
    };
    Departure {
        owner,
        request,
        result,
    }
}

async fn run_current(
    future: impl Future<Output = io::Result<()>>,
    stop: CancellationToken,
) -> io::Result<()> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        result = future => {
            stop.cancel();
            result.and_then(|_| Err(io::Error::other("managed service exited before node shutdown")))
        }
    }
}

fn install(
    owner: ServiceOwner,
    residents: &mut HashMap<usize, Resident>,
    tasks: &mut JoinSet<Departure>,
    shutdown: &CancellationToken,
) {
    let (id, _, generation) = owner.stamp();
    let (requests, receiver) = mpsc::channel(2);
    residents.insert(
        id,
        Resident {
            generation,
            moving: false,
            requests,
        },
    );
    tasks.spawn(envelope(owner, receiver, shutdown.clone()));
}

async fn worker_loop(
    worker: usize,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    struct CancelOnExit(CancellationToken);
    impl Drop for CancelOnExit {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _cancel_on_exit = CancelOnExit(shutdown.clone());
    let mut residents = HashMap::<usize, Resident>::new();
    // Only one move can be outstanding. Fence a duplicate of the outgoing move
    // without keeping a tombstone for every runnable this worker ever hosted.
    let mut last_departure: Option<MoveStamp> = None;
    let mut tasks = JoinSet::<Departure>::new();
    let mut samples = JoinSet::<Option<WorkerSnapshot>>::new();
    let result = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => {
                let mut departure = match result {
                    Ok(departure) => departure,
                    Err(error) => break Err(io::Error::other(error)),
                };
                let (id, _, _) = departure.owner.stamp();
                let Some(resident) = residents.remove(&id) else { break Err(io::Error::other("departing service has no resident owner")); };
                if let Some(request) = departure.request {
                    let stamp = request.stamp;
                    if resident.generation != stamp.generation || !resident.moving {
                        break Err(io::Error::other("departing service has no matching move"));
                    }
                    let Some(owner) = departure.owner.depart(stamp, request.slot) else {
                        break Err(io::Error::other("departing owner does not match the move"));
                    };
                    if let Err(error) = departure.result {
                        let Some(mut owner) = owner.rollback() else {
                            break Err(io::Error::other("invalid source restoration"));
                        };
                        if let Err(restore) = owner.future_mut().as_mut().attach() {
                            break Err(io::Error::other(format!("source detach failed ({error}) and restoration failed: {restore}")));
                        }
                        let Some(owner) = owner.install(worker, true) else {
                            break Err(io::Error::other("restored owner does not belong to the source"));
                        };
                        install(owner, &mut residents, &mut tasks, &shutdown);
                        let _ = events.send(Event::Rejected(stamp)).await;
                    } else {
                        last_departure = Some(stamp);
                        request.delivery.send(Command::Arrive(Arrival {
                            owner,
                            rollback: Some(request.rollback),
                        }));
                    }
                } else {
                    let joined = departure.owner.future_mut().as_mut().take_completion();
                    departure.owner.retire();
                    if let Some(joined) = joined {
                        if events.send(Event::Retired { id, worker, joined, result: departure.result }).await.is_err() {
                            break coordinator_stopped(&shutdown, "execution coordinator stopped during retirement");
                        }
                        continue;
                    }
                    if let Err(error) = departure.result { break Err(error); }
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
            command = commands.recv() => match command {
                Some(Command::Start {id, factory, slot, ready}) => {
                    if residents.contains_key(&id) {
                        let _ = ready.send(Err(io::Error::other("duplicate service identity")));
                        continue;
                    }
                    match factory() {
                        Ok(future) => {
                            install(Runnable::initial(id, worker, future, slot), &mut residents, &mut tasks, &shutdown);
                            if events.send(Event::Started { id, worker, ready }).await.is_err() {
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
                    if arrival.owner.target() != worker || returning != arrival.rollback.is_none() {
                        break Err(io::Error::other("invalid service handoff route"));
                    }
                    if residents.contains_key(&id) { break Err(io::Error::other("duplicate service owner at destination")); }
                    match arrival.owner.future_mut().as_mut().attach() {
                        Ok(()) => {
                            let Some(owner) = arrival.owner.install(worker, true) else {
                                break Err(io::Error::other("arrived owner does not belong to this worker"));
                            };
                            let event = if returning { Event::Rejected(stamp) } else { Event::Moved(stamp) };
                            if last_departure.is_some_and(|previous| previous.id == id) {
                                last_departure = None;
                            }
                            drop(arrival.rollback);
                            install(owner, &mut residents, &mut tasks, &shutdown);
                            if events.send(event).await.is_err() {
                                break coordinator_stopped(&shutdown, "execution coordinator stopped during handoff");
                            }
                        }
                        Err(error) => {
                            if let Some(rollback) = arrival.rollback {
                                let Some(owner) = arrival.owner.rollback() else {
                                    break Err(io::Error::other("service cannot roll back twice"));
                                };
                                rollback.send(Command::Arrive(Arrival { owner, rollback: None }));
                            } else { break Err(io::Error::other(format!("service registration and rollback failed: {error}"))); }
                        }
                    }
                }
                Some(Command::Move(request)) => {
                    let stamp @ MoveStamp { id, generation, .. } = request.stamp;
                    if last_departure.is_some_and(|previous| previous.id == id && generation <= previous.generation)
                        || residents.get(&id).is_some_and(|resident| resident.moving && resident.generation == generation) { continue; }
                    let valid = residents.get(&id).is_some_and(|resident| {
                        !resident.moving && accepts_move(id, worker, resident.generation, stamp)
                    });
                    if valid {
                        if let Some(resident) = residents.get_mut(&id) {
                            // The control sequence consumes a generation even if the mailbox
                            // rejects it. The still-running owner retains its installed generation.
                            resident.generation = generation;
                            if resident.requests.try_send(Request::Move(request)).is_err() { let _ = events.send(Event::Rejected(stamp)).await; }
                            else { resident.moving = true; }
                        }
                    } else { let _ = events.send(Event::Rejected(stamp)).await; }
                }
                Some(Command::Snapshot(epoch)) => {
                    if !samples.is_empty() { continue; }
                    let mut replies = Vec::with_capacity(residents.len());
                    let mut complete = true;
                    for resident in residents.values() {
                        let (reply, receiver) = oneshot::channel();
                        if resident.requests.try_send(Request::Sample(reply)).is_ok() { replies.push(receiver); }
                        else { complete = false; break; }
                    }
                    if !complete { continue; }
                    samples.spawn(async move {
                        let mut services = Vec::with_capacity(replies.len());
                        let mut scheduling_wait = Duration::ZERO;
                        for receiver in replies {
                            let Ok(sample) = receiver.await else { return None; };
                            scheduling_wait = scheduling_wait.saturating_add(sample.scheduling_wait);
                            services.push(sample);
                        }
                        Some(WorkerSnapshot { worker, epoch, services, scheduling_wait })
                    });
                }
                None => break Ok(()),
            }
        }
    };
    shutdown.cancel();
    commands.close();
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    samples.abort_all();
    while samples.join_next().await.is_some() {}
    // A producer may have reserved mailbox space just before close. Drain
    // after aborting the envelopes, which can themselves hold move reservations.
    while commands.recv().await.is_some() {}
    result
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
    commands: mpsc::Sender<Command>,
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
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

/// Cloneable admission access to an already running executor. Does not own its lifetime.
#[derive(Clone)]
pub struct RunnableRegistrar {
    workers: Arc<[WorkerControl]>,
    next_id: Arc<AtomicUsize>,
    shutdown: CancellationToken,
}

impl RunnableRegistrar {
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
        let worker = self.workers.get(worker).ok_or_else(unknown_worker)?;
        if self.shutdown.is_cancelled() {
            return Err(admission_stopped());
        }
        let slot = worker.reserve_slot()?;
        let command = worker.commands.try_reserve().map_err(|error| match error {
            mpsc::error::TrySendError::Full(()) => {
                io::Error::new(io::ErrorKind::WouldBlock, "data worker mailbox is full")
            }
            mpsc::error::TrySendError::Closed(()) => admission_stopped(),
        })?;
        let id = self
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| io::Error::other("runnable service IDs exhausted"))?;
        let (runnable, output) = prepare()?;
        let (task, join) = RunnableTask::new(runnable);
        let (ready, started) = oneshot::channel();
        command.send(Command::Start {
            id,
            factory: Box::new(move || Ok(Box::pin(task))),
            slot,
            ready,
        });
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
        Self::new_with_extra_slots(config, shutdown, 0).await
    }

    /// Add resident capacity per logical worker without increasing the shard count.
    /// The added slots share the existing pool used by starts, moves and rollback.
    pub async fn new_with_extra_slots(
        config: ExecutionConfig,
        shutdown: CancellationToken,
        extra_slots_per_worker: usize,
    ) -> io::Result<Self> {
        let slots_per_worker = config
            .shard_count()?
            .checked_add(extra_slots_per_worker)
            .filter(|slots| *slots <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "too many service slots"))?;
        #[cfg(feature = "sim")]
        if !config.is_current_runtime() {
            return Err(io::Error::other(
                "a simulated node must use .with_current_runtime()",
            ));
        }
        let mut executor = Self {
            config,
            started: HashSet::new(),
            next_runnable_id: Arc::new(AtomicUsize::new(FIRST_REGISTERED_ID)),
            control: None,
            workers: Vec::new(),
            local: JoinSet::new(),
            coordinator: None,
            shutdown,
        };
        if config.is_current_runtime() {
            executor.start_local_workers(slots_per_worker);
            return Ok(executor);
        }
        let count = if config.profile == Profile::WorkStealing {
            1
        } else {
            config.workers
        };
        let (events, receiver) = mpsc::channel(CONTROL_CAPACITY);
        let cores = core_affinity::get_core_ids().unwrap_or_default();
        for index in 0..count {
            let (commands, incoming) = mpsc::channel(CONTROL_CAPACITY);
            let slots = Arc::new(Semaphore::new(slots_per_worker));
            let (ready, started) = oneshot::channel();
            let stop = executor.shutdown.clone();
            let events = events.clone();
            let core = index
                .checked_rem(cores.len())
                .and_then(|i| cores.get(i))
                .copied();
            let core_ids = cores.clone();
            let thread = std::thread::Builder::new()
                .name(format!("pb-data-{index}"))
                .spawn(move || {
                    let mut builder = if config.profile == Profile::WorkStealing {
                        let mut builder = tokio::runtime::Builder::new_multi_thread();
                        builder.worker_threads(config.workers).thread_name("pb-data").disable_lifo_slot();
                        let next = std::sync::atomic::AtomicUsize::new(0);
                        builder.on_thread_start(move || {
                            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if index < config.workers {
                                let core = index.checked_rem(core_ids.len()).and_then(|i| core_ids.get(i)).copied();
                                let realtime = super::process::tune_data_thread(core);
                                metrics::gauge!("data_worker_realtime", "worker" => index.to_string()).set(f64::from(realtime));
                            }
                        });
                        builder
                    } else {
                        tokio::runtime::Builder::new_current_thread()
                    };
                    let runtime = match builder.enable_all().enable_alt_timer().build() {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return Ok(());
                        }
                    };
                    if config.profile != Profile::WorkStealing {
                        let realtime = super::process::tune_data_thread(core);
                        metrics::gauge!("data_worker_realtime", "worker" => index.to_string()).set(f64::from(realtime));
                    }
                    if ready.send(Ok(())).is_err() {
                        return Ok(());
                    }
                    runtime.block_on(worker_loop(index, incoming, events, stop))
                });
            let thread = match thread {
                Ok(thread) => thread,
                Err(error) => {
                    executor.finish().await?;
                    return Err(error);
                }
            };
            executor.workers.push(Worker {
                control: WorkerControl { commands, slots },
                thread: Some(thread),
            });
            match started.await {
                Ok(Ok(())) => {}
                result => {
                    let error = match result {
                        Ok(Err(error)) => error,
                        _ => io::Error::other("data worker failed at startup"),
                    };
                    executor.finish().await?;
                    return Err(error);
                }
            }
        }
        executor.start_coordinator(
            receiver,
            cfg!(target_os = "linux") && config.profile == Profile::Adaptive && config.workers > 1,
        );
        Ok(executor)
    }

    fn start_coordinator(&mut self, events: mpsc::Receiver<Event>, migratable: bool) {
        if migratable {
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
        } else {
            self.coordinator = Some(tokio::spawn(async move {
                let mut events = events;
                while let Some(event) = events.recv().await {
                    match event {
                        Event::Started { ready, .. } => {
                            let _ = ready.send(Ok(()));
                        }
                        Event::Retired { joined, result, .. } => {
                            let _ = joined.send(result);
                        }
                        _ => {}
                    }
                }
                Ok(())
            }));
        }
    }

    fn start_local_workers(&mut self, slots: usize) {
        let (events, receiver) = mpsc::channel(CONTROL_CAPACITY);
        for worker in 0..self.config.workers {
            let (commands, incoming) = mpsc::channel(CONTROL_CAPACITY);
            self.workers.push(Worker {
                control: WorkerControl {
                    commands,
                    slots: Arc::new(Semaphore::new(slots)),
                },
                thread: None,
            });
            self.local.spawn(worker_loop(
                worker,
                incoming,
                events.clone(),
                self.shutdown.clone(),
            ));
        }
        self.start_coordinator(receiver, self.workers.len() > 1);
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
    pub async fn spawn_on<S: Service + Send>(
        &mut self,
        id: usize,
        worker: usize,
        launch: impl FnOnce() -> io::Result<ManagedService<S>> + Send + 'static,
    ) -> io::Result<()> {
        self.check_identity(id)?;
        self.check_worker(worker)?;
        if self.config.is_current_runtime() {
            let future = launch()?;
            let stop = self.shutdown.clone();
            self.local.spawn_local(run_current(future, stop));
            self.started.insert(id);
            Ok(())
        } else {
            self.spawn_factory(id, worker, Box::new(move || Ok(Box::pin(launch()?))))
                .await
        }
    }

    #[cfg(feature = "sim")]
    pub async fn spawn_on<S: Service>(
        &mut self,
        id: usize,
        worker: usize,
        launch: impl FnOnce() -> io::Result<ManagedService<S>> + 'static,
    ) -> io::Result<()> {
        self.check_identity(id)?;
        self.check_worker(worker)?;
        let future = launch()?;
        let stop = self.shutdown.clone();
        self.local.spawn_local(run_current(future, stop));
        self.started.insert(id);
        Ok(())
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
        !self.config.is_current_runtime()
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
        // Close command channels before joining the non-adaptive event drain.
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
    id: usize,
    source: usize,
    destination: usize,
    generation: u64,
    commands: &[mpsc::Sender<Command>],
    slots: &[Arc<Semaphore>],
) -> io::Result<()> {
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
    let delivery = dest.clone().try_reserve_owned().map_err(io::Error::other)?;
    let rollback = src.clone().try_reserve_owned().map_err(io::Error::other)?;
    src.try_send(Command::Move(MoveRequest {
        stamp: MoveStamp {
            id,
            source,
            destination,
            generation,
        },
        slot,
        delivery,
        rollback,
    }))
    .map_err(|_| io::Error::other("source worker control unavailable"))?;
    Ok(())
}

async fn coordinate_execution(
    commands: Vec<mpsc::Sender<Command>>,
    slots: Vec<Arc<Semaphore>>,
    mut events: mpsc::Receiver<Event>,
    mut relocations: mpsc::Receiver<Relocation>,
    observations: watch::Sender<Option<ExecutionSnapshot>>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut epoch = 0u64;
    let mut snapshots = HashMap::new();
    // Installed owners, not periodic load samples, authorize a move.
    let mut locations = HashMap::<usize, (usize, u64)>::new();
    let mut pending: Option<Pending> = None;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            relocation = relocations.recv(), if !relocations.is_closed() => {
                if let Some(Relocation {id, destination, reply}) = relocation {
                    if pending.is_some() {
                        let _ = reply.send(Err(io::Error::other("a service move is already outstanding")));
                        continue;
                    }
                    let Some(&mut (source, ref mut previous)) = locations.get_mut(&id) else {
                        let _ = reply.send(Err(io::Error::new(io::ErrorKind::NotFound, "unknown runnable")));
                        continue;
                    };
                    let Some(generation) = next_generation(*previous) else {
                        let _ = reply.send(Err(io::Error::other("migration generation exhausted")));
                        continue;
                    };
                    match request_move(id, source, destination, generation, &commands, &slots) {
                        Ok(()) => {
                            *previous = generation;
                            pending = Some(Pending { stamp: MoveStamp { id, source, destination, generation }, reply });
                            epoch = epoch.saturating_add(1);
                            snapshots.clear();
                            observations.send_replace(None);
                        }
                        Err(error) => { let _ = reply.send(Err(error)); }
                    }
                }
            }
            event = events.recv() => match event {
                Some(Event::Started { id, worker, ready }) => {
                    if locations.insert(id, (worker, 0)).is_some() {
                        shutdown.cancel();
                        return Err(io::Error::other("runnable registered twice"));
                    }
                    epoch = epoch.saturating_add(1);
                    snapshots.clear();
                    observations.send_replace(None);
                    let _ = ready.send(Ok(()));
                }
                Some(Event::Retired { id, worker, joined, result }) => {
                    if locations.remove(&id).is_none_or(|(current, _)| current != worker) {
                        shutdown.cancel();
                        return Err(io::Error::other("retiring runnable is not registered on this worker"));
                    }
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
                Some(Event::Moved(stamp)) => {
                    let Some(move_request) = pending.take() else {
                        shutdown.cancel();
                        return Err(io::Error::other("migration completed without a request"));
                    };
                    if !matches_move(move_request.stamp, stamp) {
                        shutdown.cancel();
                        return Err(io::Error::other("stale or conflicting migration completion"));
                    }
                    locations.insert(stamp.id, (stamp.destination, stamp.generation));
                    observations.send_replace(None);
                    let _ = move_request.reply.send(Ok(()));
                    metrics::counter!("runtime_shard_moves").increment(1);
                }
                Some(Event::Rejected(stamp)) => {
                    if !pending.as_ref().is_some_and(|request| matches_move(request.stamp, stamp)) { continue; }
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
