use native_test_support::Shared;
use pulsebeam_webrtc_sys::Session;
use std::{
    sync::Condvar,
    task::{Context, Wake, Waker},
    time::Instant,
};

#[derive(Default)]
struct Notification {
    #[allow(
        clippy::disallowed_types,
        reason = "the condition variable protects the SDK wake across native and test threads"
    )]
    ready: std::sync::Mutex<bool>,
    changed: Condvar,
}

impl Wake for Notification {
    #[allow(
        clippy::disallowed_types,
        reason = "the standard Wake interface uses Arc for cross-thread wakes"
    )]
    fn wake(self: std::sync::Arc<Self>) {
        *self.ready.lock().unwrap() = true;
        self.changed.notify_one();
    }
}

/// Poll readiness once, parking only on Pending. Evaluate the deadline only
/// then so callers can use an existing outer deadline or start a per-wait one.
pub(super) fn wait_for_readiness(
    session: &mut Session,
    deadline: impl FnOnce() -> Instant,
    timeout_message: &str,
) {
    let notification = Shared::<Notification>::default();
    let waker = Waker::from(notification.clone().into_arc());
    if session
        .poll_ready(&mut Context::from_waker(&waker))
        .is_ready()
    {
        return;
    }
    let deadline = deadline();
    let mut ready = notification.ready.lock().unwrap();
    while !*ready {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "{timeout_message}");
        ready = notification
            .changed
            .wait_timeout(ready, remaining)
            .unwrap()
            .0;
    }
}
