use super::{
    ExecutionConfig, ManagedService, Profile, Service, ServiceKind,
    managed::ServiceFuture,
    migration_ownership::{
        MoveStamp, Runnable, Transit, accepts_move, matches_move, next_generation,
    },
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    pin::Pin,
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
    pub kind: ServiceKind,
    pub affinity: Option<usize>,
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

    pub async fn wait_for_snapshot<T>(
        &self,
        mut select: impl FnMut(&ExecutionSnapshot) -> Option<T>,
    ) -> io::Result<T> {
        let mut observed = self.observed.clone();
        loop {
            if let Some(value) = observed.borrow_and_update().as_ref().and_then(&mut select) {
                return Ok(value);
            }
            observed.changed().await.map_err(io::Error::other)?;
        }
    }

    /// Reserve both paths before departure. Only the destination may commit
    /// the move, and only while the placement decision is still valid.
    pub fn try_move_service(
        &self,
        id: usize,
        destination: usize,
        adopt_by: Instant,
    ) -> io::Result<Migration> {
        let (reply, completed) = oneshot::channel();
        self.requests
            .try_send(Relocation {
                id,
                destination,
                adopt_by,
                reply,
            })
            .map_err(|_| io::Error::other("runtime relocation control unavailable"))?;
        Ok(Migration { completed })
    }

    pub async fn move_service(
        &self,
        id: usize,
        destination: usize,
        adopt_by: Instant,
    ) -> io::Result<()> {
        let mut observed = self.observed.clone();
        loop {
            observed.borrow_and_update();
            let migration = self.try_move_service(id, destination, adopt_by)?;
            match migration.completed.await.map_err(io::Error::other)? {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    observed.changed().await.map_err(io::Error::other)?;
                }
                result => return result,
            }
        }
    }
}

struct Relocation {
    id: usize,
    adopt_by: Instant,
    destination: usize,
    reply: oneshot::Sender<io::Result<()>>,
}
struct Pending {
    stamp: MoveStamp,
    reply: oneshot::Sender<io::Result<()>>,
}

#[cfg(not(feature = "sim"))]
type Factory = Box<dyn FnOnce() -> io::Result<ServiceFuture> + Send>;
const CONTROL_CAPACITY: usize = 64;
const SCOPED_ID_START: usize = 1 << (usize::BITS - 1);

type LocalFactory = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = io::Result<()>>>> + Send>;
type LocalStart = (LocalFactory, OwnedSemaphorePermit);

/// Bounded launch capability for socketless lifetimes on one data worker.
#[derive(Clone)]
pub struct ServiceLauncher {
    ids: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    slots: std::sync::Arc<Semaphore>,
    target: LaunchTarget,
}

#[derive(Clone)]
enum LaunchTarget {
    Local(usize, mpsc::Sender<LocalStart>),
    #[cfg(not(feature = "sim"))]
    Worker(mpsc::Sender<Command>),
}

impl ServiceLauncher {
    pub fn try_launch<S: Service + Send>(&self, service: S) -> io::Result<usize> {
        Self::try_launch_near(std::slice::from_ref(self), 0, service)
    }

    /// Reserve both the slot and command before consuming the service.
    pub fn try_launch_near<S: Service + Send>(
        workers: &[Self],
        preferred: usize,
        service: S,
    ) -> io::Result<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        if S::KIND == ServiceKind::Pinned {
            return Err(io::Error::other("pinned services require a fixed owner"));
        }
        let (before, after) = workers
            .split_at_checked(preferred)
            .filter(|(_, after)| !after.is_empty())
            .ok_or_else(|| io::Error::other("unknown preferred worker"))?;
        for worker in after.iter().chain(before) {
            let Ok(slot) = worker.slots.clone().try_acquire_owned() else {
                continue;
            };
            let allocate = || {
                worker
                    .ids
                    .try_update(Relaxed, Relaxed, |id| id.checked_add(1))
                    .map_err(|_| io::Error::other("service identity exhausted"))
            };
            match &worker.target {
                LaunchTarget::Local(index, commands) => {
                    let Ok(permit) = commands.try_reserve() else {
                        continue;
                    };
                    let id = allocate()?;
                    let mut service = service;
                    service.placed(id, *index);
                    permit.send((
                        Box::new(move || Box::pin(ManagedService::without_socket(service))),
                        slot,
                    ));
                    return Ok(id);
                }
                #[cfg(not(feature = "sim"))]
                LaunchTarget::Worker(commands) => {
                    let Ok(permit) = commands.try_reserve() else {
                        continue;
                    };
                    let id = allocate()?;
                    permit.send(Command::Start {
                        id,
                        factory: Box::new(move || {
                            Ok(Box::pin(ManagedService::without_socket(service)))
                        }),
                        slot,
                        ready: None,
                    });
                    return Ok(id);
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "service launch unavailable",
        ))
    }
}

async fn run_local_services(
    mut starts: mpsc::Receiver<LocalStart>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let mut tasks = JoinSet::new();
    let mut accepting = true;
    let result = loop {
        if !accepting && tasks.is_empty() {
            break Ok(());
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => match result {
                Ok(Ok(())) => (),
                Ok(Err(error)) => break Err(error),
                Err(error) => break Err(io::Error::other(error)),
            },
            start = starts.recv(), if accepting => match start {
                Some((factory, slot)) => {
                    tasks.spawn_local(async move {
                        let _slot = slot;
                        factory().await
                    });
                }
                None => accepting = false,
            }
        }
    };
    if result.is_err() {
        shutdown.cancel();
    }
    tasks.shutdown().await;
    result
}

struct MoveRequest {
    stamp: MoveStamp,
    adopt_by: Instant,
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
    rollback: Option<(Instant, mpsc::OwnedPermit<Command>)>,
}

enum Command {
    #[cfg(not(feature = "sim"))]
    Start {
        id: usize,
        factory: Factory,
        slot: OwnedSemaphorePermit,
        ready: Option<oneshot::Sender<io::Result<()>>>,
    },
    Arrive(Arrival),
    Move(MoveRequest),
    Snapshot(u64),
}

enum Event {
    Snapshot(WorkerSnapshot),
    Moved(MoveStamp),
    Rejected(MoveStamp),
    RolledBack(MoveStamp),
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
    let (id, worker, generation) = owner.stamp();
    owner.future_mut().as_mut().placed(id, worker);
    let mut busy = Duration::ZERO;
    let (request, result) = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break (None, Ok(())),
            request = requests.recv() => match request {
                Some(Request::Sample(reply)) => {
                    let _ = reply.send(ServiceSnapshot {
                        id,
                        kind: owner.future().kind(),
                        affinity: owner.future().affinity(),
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
    // The coordinator serializes moves. Only the current departure can still
    // have a duplicate request in flight before the destination acknowledges.
    let mut departed = None;
    let mut tasks = JoinSet::<Departure>::new();
    let mut samples = JoinSet::<Option<WorkerSnapshot>>::new();
    let result = loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break Ok(()),
            Some(result) = tasks.join_next() => {
                let departure = match result {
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
                    if let Err(error) = departure.result { break Err(error); }
                    departed = Some(stamp);
                    request.delivery.send(Command::Arrive(Arrival {
                        owner,
                        rollback: Some((request.adopt_by, request.rollback)),
                    }));
                } else {
                    departure.owner.retire();
                    if let Err(error) = departure.result { break Err(error); }
                    if id < SCOPED_ID_START && !shutdown.is_cancelled() {
                        break Err(io::Error::other("managed service exited before node shutdown"));
                    }
                }
            }
            Some(result) = samples.join_next() => {
                match result {
                    Ok(Some(snapshot)) => { if events.send(Event::Snapshot(snapshot)).await.is_err() { break Err(io::Error::other("execution coordinator stopped")); } }
                    Ok(None) => {}
                    Err(error) => break Err(io::Error::other(error)),
                }
            }
            command = commands.recv() => match command {
                #[cfg(not(feature = "sim"))]
                Some(Command::Start {id, factory, slot, ready}) => {
                    if residents.contains_key(&id) {
                        let error = io::Error::other("duplicate service identity");
                        if let Some(ready) = ready {
                            let _ = ready.send(Err(error));
                            continue;
                        }
                        break Err(error);
                    }
                    match factory() {
                        Ok(future) => {
                            install(Runnable::initial(id, worker, future, slot), &mut residents, &mut tasks, &shutdown);
                            if let Some(ready) = ready {
                                let _ = ready.send(Ok(()));
                            }
                        }
                        Err(error) => {
                            if let Some(ready) = ready {
                                let _ = ready.send(Err(error));
                            } else {
                                break Err(error);
                            }
                        }
                    }
                }
                Some(Command::Arrive(arrival)) => {
                    let stamp = arrival.owner.route();
                    let id = stamp.id;
                    let returning = arrival.owner.is_returning();
                    if arrival.owner.target() != worker || returning != arrival.rollback.is_none() {
                        break Err(io::Error::other("invalid service handoff route"));
                    }
                    if residents.contains_key(&id) { break Err(io::Error::other("duplicate service owner at destination")); }
                    if let Some((adopt_by, rollback)) = arrival.rollback
                        && Instant::now() >= adopt_by
                    {
                        let Some(owner) = arrival.owner.rollback() else {
                            break Err(io::Error::other("service cannot roll back twice"));
                        };
                        rollback.send(Command::Arrive(Arrival { owner, rollback: None }));
                        continue;
                    }
                    let Some(owner) = arrival.owner.install(worker, true) else {
                        break Err(io::Error::other("arrived owner does not belong to this worker"));
                    };
                    install(owner, &mut residents, &mut tasks, &shutdown);
                    let event = if returning { Event::RolledBack(stamp) } else { Event::Moved(stamp) };
                    if events.send(event).await.is_err() {
                        break Err(io::Error::other("execution coordinator stopped during handoff"));
                    }
                }
                Some(Command::Move(request)) => {
                    let stamp @ MoveStamp { id, generation, .. } = request.stamp;
                    if departed.is_some_and(|last| matches_move(last, stamp))
                        || residents.get(&id).is_some_and(|resident| resident.moving && resident.generation == generation) { continue; }
                    let valid = residents.get(&id).is_some_and(|resident| {
                        !resident.moving && accepts_move(id, worker, resident.generation, stamp)
                    });
                    if valid {
                        if let Some(resident) = residents.get_mut(&id) {
                            if resident.requests.try_send(Request::Move(request)).is_err() { let _ = events.send(Event::Rejected(stamp)).await; }
                            else {
                                resident.generation = generation;
                                resident.moving = true;
                            }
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
    while commands.try_recv().is_ok() {}
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    samples.abort_all();
    while samples.join_next().await.is_some() {}
    result
}

struct Worker {
    commands: mpsc::Sender<Command>,
    slots: std::sync::Arc<Semaphore>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

/// Owns data workers, service tasks, execution control and their complete joins.
pub struct DataExecutor {
    config: ExecutionConfig,
    started: HashSet<usize>,
    control: Option<MigrationHandle>,
    workers: Vec<Worker>,
    local: JoinSet<io::Result<()>>,
    local_launchers: HashMap<usize, ServiceLauncher>,
    scoped_ids: std::sync::Arc<std::sync::atomic::AtomicUsize>,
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
        Self::with_additional_services(config, shutdown, 0).await
    }

    /// Reserve room for data services in addition to the configured socket
    /// owners, including their possible co-residence on one worker.
    pub async fn with_additional_services(
        config: ExecutionConfig,
        shutdown: CancellationToken,
        additional_services: usize,
    ) -> io::Result<Self> {
        let service_capacity = config
            .shard_count()?
            .checked_add(additional_services)
            .filter(|&count| count <= Semaphore::MAX_PERMITS)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "excess data services"))?;
        #[cfg(feature = "sim")]
        if !config.is_current_runtime() {
            return Err(io::Error::other(
                "a simulated node must use .with_current_runtime()",
            ));
        }
        let mut executor = Self {
            config,
            started: HashSet::new(),
            control: None,
            workers: Vec::new(),
            local: JoinSet::new(),
            local_launchers: HashMap::new(),
            scoped_ids: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(SCOPED_ID_START)),
            coordinator: None,
            shutdown,
        };
        if config.is_current_runtime() {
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
            let slots = std::sync::Arc::new(Semaphore::new(service_capacity));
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
                commands,
                slots,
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
        if cfg!(target_os = "linux") && config.profile == Profile::Adaptive && config.workers > 1 {
            let (requests, relocations) = mpsc::channel(1);
            let (observations, observed) = watch::channel(None);
            executor.control = Some(MigrationHandle { requests, observed });
            let commands = executor
                .workers
                .iter()
                .map(|w| w.commands.clone())
                .collect();
            let slots = executor.workers.iter().map(|w| w.slots.clone()).collect();
            executor.coordinator = Some(tokio::spawn(coordinate_execution(
                commands,
                slots,
                receiver,
                relocations,
                observations,
                executor.shutdown.clone(),
            )));
        } else {
            executor.coordinator = Some(tokio::spawn(async move {
                let mut receiver = receiver;
                while receiver.recv().await.is_some() {}
                Ok(())
            }));
        }
        Ok(executor)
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

    pub fn service_launcher(
        &mut self,
        worker: usize,
        local_capacity: usize,
    ) -> io::Result<ServiceLauncher> {
        self.check_worker(worker)?;
        #[cfg(not(feature = "sim"))]
        if let Some(worker) = self.workers.get(worker) {
            return Ok(ServiceLauncher {
                slots: worker.slots.clone(),
                ids: self.scoped_ids.clone(),
                target: LaunchTarget::Worker(worker.commands.clone()),
            });
        }
        if !(1..=Semaphore::MAX_PERMITS).contains(&local_capacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid service capacity",
            ));
        }
        Ok(self
            .local_launchers
            .entry(worker)
            .or_insert_with(|| {
                let (starts, receiver) = mpsc::channel(CONTROL_CAPACITY);
                self.local
                    .spawn_local(run_local_services(receiver, self.shutdown.clone()));
                ServiceLauncher {
                    slots: std::sync::Arc::new(Semaphore::new(local_capacity)),
                    ids: self.scoped_ids.clone(),
                    target: LaunchTarget::Local(worker, starts),
                }
            })
            .clone())
    }

    fn check_worker(&self, worker: usize) -> io::Result<()> {
        if worker < self.worker_count() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown data worker",
            ))
        }
    }

    fn check_identity(&self, id: usize) -> io::Result<()> {
        // Identity remains reserved when the service leaves its initial worker.
        if id >= SCOPED_ID_START || self.started.contains(&id) {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "duplicate service identity",
            ))
        } else {
            Ok(())
        }
    }

    #[cfg(not(feature = "sim"))]
    async fn spawn_factory(
        &mut self,
        id: usize,
        worker: usize,
        factory: Factory,
    ) -> io::Result<()> {
        let worker = self
            .workers
            .get(worker)
            .ok_or_else(|| io::Error::other("no data worker"))?;
        let slot = worker
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(io::Error::other)?;
        let (ready, started) = oneshot::channel();
        worker
            .commands
            .send(Command::Start {
                id,
                factory,
                slot,
                ready: Some(ready),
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
        if self.config.is_current_runtime() {
            self.config.workers
        } else {
            self.workers.len()
        }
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
    adopt_by: Instant,
    commands: &[mpsc::Sender<Command>],
    slots: &[std::sync::Arc<Semaphore>],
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
        adopt_by,
        slot,
        delivery,
        rollback,
    }))
    .map_err(|_| io::Error::other("source worker control unavailable"))?;
    Ok(())
}

async fn coordinate_execution(
    commands: Vec<mpsc::Sender<Command>>,
    slots: Vec<std::sync::Arc<Semaphore>>,
    mut events: mpsc::Receiver<Event>,
    mut relocations: mpsc::Receiver<Relocation>,
    observations: watch::Sender<Option<ExecutionSnapshot>>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut epoch = 0u64;
    let mut snapshots = HashMap::new();
    let mut pending: Option<Pending> = None;
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            relocation = relocations.recv(), if !relocations.is_closed() => {
                if let Some(Relocation {id, destination, adopt_by, reply}) = relocation {
                    if pending.is_some() {
                        let _ = reply.send(Err(io::Error::other("a service move is already outstanding")));
                        continue;
                    }
                    let observed = observations.borrow();
                    let Some(snapshot) = observed.as_ref().filter(|snapshot| snapshot.epoch == epoch) else {
                        let _ = reply.send(Err(io::ErrorKind::WouldBlock.into()));
                        continue;
                    };
                    let Some((source, service)) = snapshot.workers.iter().find_map(|worker| {
                        worker.services.iter().find(|s| s.id == id).map(|s| (worker.worker, s))
                    }) else {
                        let _ = reply.send(Err(io::ErrorKind::NotFound.into()));
                        continue;
                    };
                    if service.kind == ServiceKind::Pinned {
                        let _ = reply.send(Err(io::Error::other("socket owners cannot move")));
                        continue;
                    }
                    let generation = next_generation(service.generation);
                    drop(observed);
                    let Some(generation) = generation else {
                        let _ = reply.send(Err(io::Error::other("migration generation exhausted")));
                        continue;
                    };
                    match request_move(id, source, destination, generation, adopt_by, &commands, &slots) {
                        Ok(()) => {
                            pending = Some(Pending { stamp: MoveStamp { id, source, destination, generation }, reply });
                            observations.send_replace(None);
                        }
                        Err(error) => { let _ = reply.send(Err(error)); }
                    }
                }
            }
            event = events.recv() => match event {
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
                    snapshots.clear();
                    observations.send_replace(None);
                    let _ = move_request.reply.send(Ok(()));
                    metrics::counter!("runtime_shard_moves").increment(1);
                }
                Some(event @ (Event::Rejected(stamp) | Event::RolledBack(stamp))) => {
                    if !pending.as_ref().is_some_and(|request| matches_move(request.stamp, stamp)) { continue; }
                    if let Some(request) = pending.take() {
                        let error = if matches!(event, Event::RolledBack(_)) {
                            io::Error::new(io::ErrorKind::TimedOut, "service returned to source after adoption deadline")
                        } else { io::Error::other("service relocation rejected") };
                        let _ = request.reply.send(Err(error));
                    }
                    snapshots.clear();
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
