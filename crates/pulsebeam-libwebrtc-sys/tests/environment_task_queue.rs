#[path = "support/isolated.rs"]
mod isolated;

use native_test_support::{CallbackFlag, CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
use std::{sync::atomic::Ordering, time::Duration};

#[allow(
    clippy::disallowed_types,
    reason = "serialize tests that exercise process-wide runtime admission and randomness"
)]
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn cooperative_utility_keeps_original_creator_scheduler_deadlines_and_identity() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let manual = ManualClock::new(Duration::from_secs(1)).unwrap();
    let source = TaskQueueFactory::cooperative(&manual).unwrap();
    let mut environment = Environment::builder()
        .task_queue_factory(&source)
        .build()
        .unwrap();
    let moved = environment.clone();
    let utility = std::thread::spawn(move || {
        let utility = moved.task_queue_factory().unwrap();
        assert!(utility.is_cooperative());
        assert_eq!(utility.pump(1), Err(BuildEnvironmentError::WrongThread));
        assert!(matches!(
            utility.create_queue("foreign", QueuePriority::Normal),
            Err(BuildEnvironmentError::WrongThread)
        ));
        utility
    })
    .join()
    .unwrap();
    let mut rebound = Environment::builder()
        .task_queue_factory(&utility)
        .build()
        .unwrap();
    let second = rebound.task_queue_factory().unwrap();
    let queue = second
        .create_queue_bytes(b"cooperative\0\xff", QueuePriority::High)
        .unwrap();
    assert_eq!(queue.name_bytes(), b"cooperative\0\xff");
    let observed = Shared::<CallbackState<Vec<_>>>::default();
    let result = observed.clone();
    assert!(
        queue
            .post_delayed(Duration::from_millis(10), move || {
                result.update(|values| values.push(1));
            })
            .unwrap()
    );
    assert_eq!(source.next_deadline(), Some(Duration::from_millis(1010)));
    assert_eq!(utility.next_deadline(), source.next_deadline());
    assert_eq!(second.pump(1).unwrap().dispatched, 0);
    assert_eq!(manual.now(), Duration::from_secs(1));
    environment.close();
    rebound.close();
    manual.advance(Duration::from_millis(10)).unwrap();
    assert_eq!(source.pump(1).unwrap().dispatched, 1);
    observed.read(|values| assert_eq!(values, &[1]));
    assert_eq!(second.next_deadline(), None);
    assert_eq!(manual.now(), Duration::from_millis(1010));
}

#[test]
fn public_cooperative_queue_is_not_run_by_native_lifecycle_yields() {
    if isolated::run_in_child("public_cooperative_queue_is_not_run_by_native_lifecycle_yields") {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let world = ControlledWorld::acquire(0x7401, Duration::from_secs(1)).unwrap();
    let runtime = world.runtime().unwrap();
    let environment = runtime
        .create_environment(&runtime.environment_factory().unwrap())
        .unwrap();
    let utility = environment.task_queue_factory().unwrap();
    let queue = utility
        .create_queue("caller-owned", QueuePriority::Normal)
        .unwrap();
    let completed = Shared::<CallbackFlag>::default();
    let result = completed.clone();
    assert!(queue.post(move || result.set(true, Ordering::SeqCst)));
    let network = world.create_network().unwrap();
    let endpoint = network
        .register_endpoint(std::net::Ipv4Addr::new(10, 74, 0, 1).into())
        .unwrap();
    #[cfg(target_os = "linux")]
    let before = std::fs::read_dir("/proc/self/task").unwrap().count();
    let session = Session::with_runtime(
        runtime.with_endpoint(&endpoint).unwrap(),
        SessionConfig::default(),
    )
    .task_queue_factory(&utility)
    .build()
    .unwrap();
    drop(session);
    // Native construction/retirement may yield to engine lifecycle queues, but
    // never to public queues, including ones returned through an SDK utility.
    assert!(!completed.get(Ordering::SeqCst));
    assert_eq!(world.now(), Duration::from_secs(1));
    #[cfg(target_os = "linux")]
    assert_eq!(
        std::fs::read_dir("/proc/self/task").unwrap().count(),
        before
    );
    assert_eq!(world.pump(1).dispatched, 1);
    assert!(completed.get(Ordering::SeqCst));
}

#[test]
fn default_utility_retains_system_clock_admission_and_executes_real_queues() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let mut environment = Environment::builder().build().unwrap();
    let utility = environment.task_queue_factory().unwrap();
    assert!(!utility.is_cooperative());
    assert!(ControlledWorld::acquire(0x7402, Duration::from_secs(1)).is_err());
    let mut queue = utility
        .create_queue("native-default", QueuePriority::Normal)
        .unwrap();
    environment.close();
    drop(utility);
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(queue.post(move || tx.send(()).unwrap()));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(ControlledWorld::acquire(0x7402, Duration::from_secs(1)).is_err());
    queue.close();
    drop(queue);
    drop(ControlledWorld::acquire(0x7402, Duration::from_secs(1)).unwrap());
}

#[test]
fn controlled_world_rejects_production_utilities_and_public_queue_creation() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let world = ControlledWorld::acquire(0x7405, Duration::from_secs(1)).unwrap();
    let manual = ManualClock::new(Duration::from_secs(1)).unwrap();
    let environment = Environment::builder().clock(&manual).build().unwrap();
    assert!(matches!(
        environment.task_queue_factory(),
        Err(BuildEnvironmentError::ProductionRuntimeUnavailable)
    ));
    let stock = TaskQueueFactory::default_threaded().unwrap();
    assert!(matches!(
        stock.create_queue("forbidden", QueuePriority::Normal),
        Err(BuildEnvironmentError::NativeConstructionFailed)
    ));
    assert_eq!(world.now(), Duration::from_secs(1));
}

#[test]
fn standalone_production_queue_reserves_execution_through_native_deletion() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let factory = TaskQueueFactory::default_threaded().unwrap();
    let mut queue = factory
        .create_queue("production-admission", QueuePriority::Normal)
        .unwrap();
    assert!(ControlledWorld::acquire(0x7406, Duration::from_secs(1)).is_err());
    queue.close();
    // Unlike an environment utility, the bare factory does not retain an SDK
    // environment or reserve production before any queue is actually created.
    drop(ControlledWorld::acquire(0x7406, Duration::from_secs(1)).unwrap());
}

struct Capture(Shared<CallbackState<Vec<TaskQueueFactory>>>);
struct Logger;
impl RtcEventLogFactory for Capture {
    fn create(&self, context: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        assert_eq!(
            context.field_trials().lookup("Queue-Context"),
            "EnabledPeer"
        );
        self.0
            .update(|contexts| contexts.push(context.environment().task_queue_factory().unwrap()));
        Box::new(Logger)
    }
}
impl RtcEventLogger for Logger {
    fn log(&self, _: RtcEvent) {}
}
#[test]
fn actual_peer_creation_utility_outlives_native_peer_factory_and_context() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let lease = RandomnessLease::acquire(0x7403).unwrap();
    let contexts = Shared::<CallbackState<Vec<TaskQueueFactory>>>::default();
    let mut session = Session::builder(SessionConfig::default())
        .randomness(&lease)
        .event_log_factory(Capture(contexts.clone()))
        .build()
        .unwrap();
    let peer = session
        .create_peer(PeerConfiguration {
            field_trials: Some(FieldTrials::parse("Queue-Context/EnabledPeer/").unwrap()),
            ..Default::default()
        })
        .unwrap();
    let utility = contexts
        .update(Vec::pop)
        .expect("selected native event log factory was not called");
    session.close_peer(peer).unwrap();
    drop(session);
    drop(lease);
    let mut queue = utility
        .create_queue("retained-context", QueuePriority::Normal)
        .unwrap();
    drop(utility);
    let (tx, rx) = std::sync::mpsc::channel();
    assert!(queue.post(move || tx.send(()).unwrap()));
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        RandomnessLease::acquire(0x7404),
        Err(RandomnessLeaseError::AlreadyAcquired)
    ));
    queue.close();
    drop(queue);
    drop(RandomnessLease::acquire(0x7404).unwrap());
}
