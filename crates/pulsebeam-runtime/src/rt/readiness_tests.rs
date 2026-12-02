#![allow(clippy::expect_used, clippy::panic)]

use std::{
    future::Future,
    num::NonZeroUsize,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
};

use pulsebeam_queue::{TrySendError, bounded};

use super::{Readiness, Ready, Wake, Work};
use crate::time::{Duration, Instant, advance};

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl std::task::Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn lane_check_and_arm_never_dequeue_or_miss_the_send() {
    crate::rt::block_on(async {
        let mut driver = Readiness::<u8>::default();
        let (tx, mut rx) = bounded(NonZeroUsize::MIN);
        assert_eq!(driver.take(Instant::now()), None);
        let before_arm = driver.wait(Some(&mut rx));
        tx.try_send(1).expect("empty lane");
        assert_eq!(before_arm.await, Wake::Readable);
        assert_eq!(rx.try_recv(), Ok(1));

        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(wakes.clone());
        {
            let mut cx = Context::from_waker(&waker);
            let mut armed = pin!(driver.wait(Some(&mut rx)));
            assert_eq!(armed.as_mut().poll(&mut cx), Poll::Pending);
            assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
            tx.try_send(2).expect("empty armed lane");
            assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
            assert_eq!(armed.as_mut().poll(&mut cx), Poll::Ready(Wake::Readable));
        }
        assert!(matches!(tx.try_send(3), Err(TrySendError::Full(3))));
        assert_eq!(rx.try_recv(), Ok(2));
        drop(tx);
        assert_eq!(driver.wait(Some(&mut rx)).await, Wake::LaneClosed);
    })
    .expect("local runtime");
}

#[tokio::test(start_paused = true)]
async fn timeout_only_and_remaining_work_are_independent_of_lane_capacity() {
    let mut driver = Readiness::default();
    for owner in [1, 2, 3] {
        assert!(driver.register(owner));
    }
    let start = Instant::now();
    let at = start + Duration::from_millis(5);
    assert!(driver.update(
        1,
        Work {
            remaining: true,
            ..Work::default()
        }
    ));
    assert!(driver.update(
        2,
        Work {
            deadline: Some(at),
            ..Work::default()
        }
    ));
    assert!(driver.update(
        3,
        Work {
            write: true,
            deadline: Some(start),
            ..Work::default()
        }
    ));
    assert!(driver.retire(3));
    assert!(!driver.update(
        3,
        Work {
            read: true,
            ..Work::default()
        }
    ));

    // Bounded local work wins once, then the cross-worker lane wins while
    // both remain ready. The runtime does not consume either lane message.
    let (tx, mut rx) = bounded(NonZeroUsize::MIN);
    tx.try_send(1).expect("empty lane");
    assert_eq!(driver.wait(Some(&mut rx)).await, Wake::Readable);
    assert_eq!(
        driver.wait(Some(&mut rx)).await,
        Wake::Local(
            1,
            Ready {
                remaining: true,
                ..Ready::default()
            }
        )
    );
    assert_eq!(rx.try_recv(), Ok(1));
    assert!(driver.update(
        1,
        Work {
            remaining: true,
            ..Work::default()
        }
    ));
    advance(Duration::from_millis(5)).await;
    assert_eq!(
        driver.wait::<()>(None).await,
        Wake::Local(
            1,
            Ready {
                remaining: true,
                ..Ready::default()
            }
        )
    );
    assert_eq!(
        driver.wait::<()>(None).await,
        Wake::Local(
            2,
            Ready {
                timeout: true,
                ..Ready::default()
            }
        )
    );
    assert_eq!(driver.take(Instant::now()), None);

    let next = Instant::now() + Duration::from_millis(5);
    assert!(driver.update(
        2,
        Work {
            deadline: Some(next),
            ..Work::default()
        }
    ));
    assert_eq!(
        driver.wait::<()>(None).await,
        Wake::Local(
            2,
            Ready {
                timeout: true,
                ..Ready::default()
            }
        )
    );
    assert_eq!(Instant::now(), next);
}
