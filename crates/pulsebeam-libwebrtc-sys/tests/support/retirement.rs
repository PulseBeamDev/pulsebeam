use native_test_support::{CallbackFlag, poll_native_until};
use pulsebeam_webrtc_sys::ControlledWorld;
use std::{
    sync::atomic::Ordering,
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

pub struct Fence {
    caller: ThreadId,
    dropped: CallbackFlag,
    resume: CallbackFlag,
}

impl Fence {
    pub fn new() -> Self {
        Self {
            caller: thread::current().id(),
            dropped: CallbackFlag::default(),
            resume: CallbackFlag::default(),
        }
    }

    pub fn hold_callback(&self) {
        assert_ne!(thread::current().id(), self.caller);
        self.dropped.set(true, Ordering::Release);
        poll_native_until(Instant::now() + Duration::from_secs(10), || {
            self.resume.get(Ordering::Acquire).then_some(())
        })
        .expect("caller did not release the native callback");
    }

    pub fn verify(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        poll_native_until(deadline, || {
            self.dropped.get(Ordering::Acquire).then_some(())
        })
        .expect("final owner blocked on its own SDK role");
        let acquire = || ControlledWorld::acquire(944, Duration::from_secs(4));
        assert!(
            acquire().is_err(),
            "production lease released while callback was running"
        );
        self.resume.set(true, Ordering::Release);
        let world = poll_native_until(deadline, || acquire().ok())
            .expect("SDK graph retained its production lease after callback return");
        assert_eq!(world.now(), Duration::from_secs(4));
    }
}
