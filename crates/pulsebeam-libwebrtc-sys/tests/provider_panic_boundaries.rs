#[path = "common/panic_payload.rs"]
mod panic_payload;

use native_test_support::{CallbackCount, CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
use std::sync::atomic::Ordering;

#[test]
fn explicit_environment_close_releases_its_leases_but_not_retained_aliases() {
    let lease = RandomnessLease::acquire(0x404).unwrap();
    let mut environment = Environment::builder().randomness(&lease).build().unwrap();
    let mut retained = environment.clone();
    drop(lease);
    environment.close();
    assert!(matches!(
        RandomnessLease::acquire(0x405),
        Err(RandomnessLeaseError::AlreadyAcquired)
    ));
    retained.close();
    let replacement = RandomnessLease::acquire(0x405)
        .expect("closed environment handles must release their own Rust-only leases");
    environment.close();
    retained.close();
    drop(replacement);
}

struct PanicClock {
    read: bool,
    dropped: Shared<CallbackCount>,
}
impl ClockProvider for PanicClock {
    fn current_time(&self) -> FiniteTimestamp {
        if self.read {
            panic_payload::raise();
        }
        FiniteTimestamp::from_microseconds(321).unwrap()
    }
    fn convert_timestamp_to_ntp_time(&self, _: Timestamp) -> NtpTime {
        panic_payload::raise()
    }
}
impl Drop for PanicClock {
    fn drop(&mut self) {
        self.dropped.increment(Ordering::SeqCst);
        panic_payload::raise();
    }
}

#[test]
fn native_clock_callbacks_and_last_retained_owner_contain_hostile_payloads() {
    for read in [true, false] {
        let dropped = Shared::new(CallbackCount::default());
        let clock = Clock::from_provider(PanicClock {
            read,
            dropped: dropped.clone(),
        });
        let mut environment = Environment::builder().clock_handle(&clock).build().unwrap();
        if read {
            assert_eq!(clock.time_in_microseconds(), 0);
        } else {
            assert_eq!(clock.time_in_microseconds(), 321);
            assert!(
                !clock
                    .convert_timestamp_to_ntp_time(Timestamp::from_microseconds(321).unwrap())
                    .unwrap()
                    .is_valid()
            );
        }
        assert!(clock.has_failed());
        let mut retained = environment.clone();
        drop(clock);
        environment.close();
        assert_eq!(dropped.get(Ordering::SeqCst), 0);
        assert_eq!(
            retained.timestamp().microseconds().unwrap(),
            if read { 0 } else { 321 }
        );
        retained.close();
        assert_eq!(dropped.get(Ordering::SeqCst), 1);
    }
}

struct PanicTrials {
    dropped: Shared<CallbackCount>,
    copies: Shared<CallbackCount>,
    fail_copy: bool,
}
impl FieldTrialsView for PanicTrials {
    fn lookup(&self, _: &str) -> String {
        panic_payload::raise()
    }
    #[allow(
        clippy::disallowed_types,
        reason = "FieldTrialsView requires an Arc return"
    )]
    fn create_copy(&self) -> std::sync::Arc<dyn FieldTrialsView> {
        if self.fail_copy {
            panic_payload::raise();
        }
        self.copies.increment(Ordering::SeqCst);
        Shared::new(Self {
            dropped: self.dropped.clone(),
            copies: self.copies.clone(),
            fail_copy: false,
        })
        .into_arc()
    }
}
impl Drop for PanicTrials {
    fn drop(&mut self) {
        self.dropped.increment(Ordering::SeqCst);
        panic_payload::raise();
    }
}

#[test]
fn native_trial_lookup_copy_and_owned_view_teardown_contain_hostile_payloads() {
    for fail_copy in [true, false] {
        let dropped = Shared::new(CallbackCount::default());
        let copies = Shared::new(CallbackCount::default());
        let environment = Environment::builder()
            .field_trials(PanicTrials {
                dropped: dropped.clone(),
                copies: copies.clone(),
                fail_copy,
            })
            .build()
            .unwrap();
        let view = environment.field_trials();
        assert!(view.lookup("Provider-Panic").is_empty());
        drop(environment);
        assert_eq!(dropped.get(Ordering::SeqCst), 1);
        drop(view);
        assert_eq!(copies.get(Ordering::SeqCst), usize::from(!fail_copy));
        assert_eq!(dropped.get(Ordering::SeqCst), 1 + usize::from(!fail_copy));
    }
}

#[derive(Default)]
struct QueueState {
    tasks: CallbackState<Vec<TaskQueueTask>>,
    deleted: CallbackCount,
    queue_dropped: CallbackCount,
    factory_dropped: CallbackCount,
    capture_dropped: CallbackCount,
}
struct Factory(Shared<QueueState>);
struct Queue(Shared<QueueState>);
impl TaskQueueFactoryProvider for Factory {
    fn create_task_queue(&self, _: &[u8], _: QueuePriority) -> Box<dyn TaskQueueProvider> {
        Box::new(Queue(self.0.clone()))
    }
}
impl Drop for Factory {
    fn drop(&mut self) {
        self.0.factory_dropped.increment(Ordering::SeqCst);
        panic_payload::raise();
    }
}
impl TaskQueueProvider for Queue {
    fn queue_name(&self) -> Vec<u8> {
        b"panic-boundary".to_vec()
    }
    fn post_task(&self, task: TaskQueueTask, _: TaskQueueLocation) {
        self.0.tasks.update(|tasks| tasks.push(task));
    }
    fn post_delayed_task(
        &self,
        task: TaskQueueTask,
        _: TimeDelta,
        _: TaskDelayPrecision,
        _: TaskQueueLocation,
    ) {
        self.0.tasks.update(|tasks| tasks.push(task));
    }
    fn delete(&self) {
        self.0.deleted.increment(Ordering::SeqCst);
        panic_payload::raise();
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        self.0.queue_dropped.increment(Ordering::SeqCst);
        panic_payload::raise();
    }
}
struct Capture(Shared<QueueState>);
impl Drop for Capture {
    fn drop(&mut self) {
        self.0.capture_dropped.increment(Ordering::SeqCst);
        panic_payload::raise();
    }
}

#[test]
fn native_queue_execution_cancellation_and_all_provider_drops_contain_hostile_payloads() {
    let state = Shared::new(QueueState::default());
    let factory = TaskQueueFactory::from_provider(Factory(state.clone())).unwrap();
    let mut queue = factory
        .create_queue_bytes(b"panic-boundary", QueuePriority::Normal)
        .unwrap();
    assert!(queue.post(|| panic_payload::raise()));
    state
        .tasks
        .update(|tasks| assert!(tasks.pop().unwrap().execute()));
    let capture = Capture(state.clone());
    assert!(queue.post(move || drop(capture)));
    queue.close();
    assert_eq!(state.deleted.get(Ordering::SeqCst), 1);
    assert_eq!(state.queue_dropped.get(Ordering::SeqCst), 1);
    assert_eq!(state.capture_dropped.get(Ordering::SeqCst), 1);
    assert!(factory.has_failed());
    state.tasks.update(|tasks| {
        for ticket in std::mem::take(tasks) {
            assert!(
                !ticket.execute(),
                "closed queue must retire even retained tickets"
            );
        }
    });
    drop(queue);
    drop(factory);
    assert_eq!(state.factory_dropped.get(Ordering::SeqCst), 1);
}
