//! Reservation failure, ordinary Drop and nested retirement.
use super::*;
use crate::{ControlledWorld, PeerConfiguration, RtcEvent, RtcEventLogFactory, RtcEventLogger};
use native_test_support::poll_native_until;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

struct Marker {
    released: Arc<AtomicBool>,
}
impl Drop for Marker {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
    }
}
struct Quiet;
impl RtcEventLogger for Quiet {
    fn log(&self, _: RtcEvent) {}
}
impl RtcEventLogFactory for Marker {
    fn create(&self, _: crate::EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        Box::new(Quiet)
    }
}
fn new_marker() -> (Arc<Marker>, Arc<AtomicBool>) {
    let released = Arc::new(AtomicBool::new(false));
    (
        Arc::new(Marker {
            released: released.clone(),
        }),
        released,
    )
}
fn await_release(released: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    poll_native_until(deadline, || released.load(Ordering::SeqCst).then_some(()))
        .expect("retired graph retained its creation environment");
    poll_native_until(deadline, || {
        ControlledWorld::acquire(947, Duration::from_secs(3))
            .ok()
            .map(drop)
    })
    .expect("graph role/production lease outlived retirement");
}

#[test]
fn reservation_failure_releases_constructed_factory_and_ordinary_drop_joins_unused_worker() {
    let (marker, released) = new_marker();
    let weak = Arc::downgrade(&marker);
    FAIL_NEXT_RESERVATION.with(|flag| flag.set(true));
    let error = Session::builder(Default::default())
        .event_log_factory(marker)
        .build()
        .err()
        .expect("injected reservation failure must reject the actor");
    assert_eq!(error.kind, PeerErrorKind::ResourceExhausted);
    assert!(error.message.contains("retirement worker admission"));
    assert!(
        released.load(Ordering::SeqCst) && weak.upgrade().is_none(),
        "construction error leaked the already-created native factory/environment"
    );
    await_release(&released);
    for closed in [false, true] {
        let (marker, released) = new_marker();
        let weak = Arc::downgrade(&marker);
        let mut actor = Session::builder(Default::default())
            .event_log_factory(marker)
            .build()
            .unwrap();
        let retirement = actor.retirement.as_ref().unwrap();
        let worker = Arc::downgrade(&retirement.state);
        let handoff_used = retirement.state.handoff_used.clone();
        // An ordinary binding error must not consume or detach the reserved
        // one-shot worker. It remains idle until normal owner destruction.
        let invalid = PeerConfiguration {
            ice_servers: vec![crate::IceServer {
                urls: vec!["not-an-ice-url".into()],
                username: String::new(),
                password: String::new(),
            }],
            ..PeerConfiguration::default()
        };
        assert!(actor.create_peer(invalid).is_err());
        if closed {
            actor.shutdown().unwrap();
        }
        drop(actor);
        assert!(released.load(Ordering::SeqCst) && weak.upgrade().is_none());
        assert!(
            !handoff_used.load(Ordering::SeqCst),
            "ordinary caller destruction must not use the retirement handoff"
        );
        assert!(
            worker.upgrade().is_none(),
            "unused reservation worker/state did not exit and join before ordinary Drop returned"
        );
        await_release(&released);
    }
}

struct NestedOwner {
    child: Mutex<Option<Session>>,
    callback_finished: Arc<AtomicBool>,
}
impl Drop for NestedOwner {
    fn drop(&mut self) {
        // This is the native logging factory's actual final
        // destruction, not a synthetic callback-scope probe. It must safely
        // drop a different actor even when inside the outer teardown loan.
        drop(self.child.get_mut().unwrap().take());
        self.callback_finished.store(true, Ordering::SeqCst);
    }
}
impl RtcEventLogFactory for NestedOwner {
    fn create(&self, _: crate::EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        Box::new(Quiet)
    }
}

#[test]
fn selected_native_provider_final_drop_can_retire_a_nested_migrated_actor() {
    let (marker, released) = new_marker();
    let weak = Arc::downgrade(&marker);
    let child = Session::builder(Default::default())
        .event_log_factory(marker)
        .build()
        .unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let nested = Arc::new(NestedOwner {
        child: Mutex::new(Some(child)),
        callback_finished: finished.clone(),
    });
    let nested_weak = Arc::downgrade(&nested);
    let parent = Session::builder(Default::default())
        .event_log_factory(nested)
        .build()
        .unwrap();
    let unused_worker = Arc::downgrade(&parent.retirement.as_ref().unwrap().state);
    let parent = std::thread::spawn(move || parent).join().unwrap();
    drop(parent);
    assert!(finished.load(Ordering::SeqCst) && nested_weak.upgrade().is_none());
    assert!(unused_worker.upgrade().is_none());
    await_release(&released);
    assert!(weak.upgrade().is_none());
}
