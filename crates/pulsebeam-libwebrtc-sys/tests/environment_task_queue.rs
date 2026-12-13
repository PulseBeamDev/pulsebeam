#[path = "support/isolated.rs"]
mod isolated;

use native_test_support::{CallbackFlag, Shared};
use pulsebeam_webrtc_sys::*;
use std::{sync::atomic::Ordering, time::Duration};

#[allow(
    clippy::disallowed_types,
    reason = "serialize tests that exercise process-wide runtime admission and randomness"
)]
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn public_cooperative_queue_is_not_run_by_native_lifecycle_yields() {
    if isolated::run_in_child("public_cooperative_queue_is_not_run_by_native_lifecycle_yields") {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let world = ControlledWorld::acquire(0x7401, Duration::from_secs(1)).unwrap();
    let runtime = world.runtime().unwrap();
    let queue = world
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
    .build()
    .unwrap();
    drop(session);
    // Native construction/retirement may yield to engine lifecycle queues, but
    // never to queues that belong to the caller.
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
fn controlled_world_rejects_threaded_queue_creation() {
    let _serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
    let world = ControlledWorld::acquire(0x7405, Duration::from_secs(1)).unwrap();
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
    drop(ControlledWorld::acquire(0x7406, Duration::from_secs(1)).unwrap());
}
