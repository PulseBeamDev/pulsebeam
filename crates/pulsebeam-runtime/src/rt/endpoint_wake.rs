use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use futures::task::AtomicWaker;

/// One stable producer waker per endpoint lifetime. The current executor
/// registers anew after every move; producers never learn a worker address.
pub struct EndpointWake(Arc<Signal>);

#[derive(Default)]
struct Signal {
    pending: AtomicBool,
    task: AtomicWaker,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            self.task.wake();
        }
    }
}

impl EndpointWake {
    pub fn pair() -> (Self, Waker) {
        let signal = Arc::new(Signal::default());
        let waker = Waker::from(signal.clone());
        (Self(signal), waker)
    }

    pub fn take(&mut self) -> bool {
        self.0.pending.swap(false, Ordering::AcqRel)
    }

    pub fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.0.task.register(cx.waker());
        if self.take() {
            self.0.task.take();
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for EndpointWake {
    fn drop(&mut self) {
        self.0.task.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_wakes_and_rebinds_only_the_live_task() {
        let (mut endpoint, input) = EndpointWake::pair();
        let (mut old, old_task) = EndpointWake::pair();
        let (mut new, new_task) = EndpointWake::pair();
        assert!(
            endpoint
                .poll(&mut Context::from_waker(&old_task))
                .is_pending()
        );
        assert!(
            endpoint
                .poll(&mut Context::from_waker(&new_task))
                .is_pending()
        );
        input.wake_by_ref();
        input.wake_by_ref();
        assert!(!old.take());
        assert!(new.take());
        let mut cx = Context::from_waker(&new_task);
        assert!(endpoint.poll(&mut cx).is_ready());
        assert!(endpoint.poll(&mut cx).is_pending());
        drop(endpoint);
        input.wake();
        assert!(!new.take());
    }
}
