use std::num::NonZeroUsize;
use std::sync::atomic::Ordering;
use std::task::{Wake, Waker};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

#[allow(
    clippy::disallowed_types,
    reason = "an independent coalescing bit and one registration permit per endpoint waker"
)]
mod registration {
    pub(super) use std::sync::{Arc, atomic::AtomicBool};
}
use registration::{Arc, AtomicBool};

/// Ready hints for a single data worker. The supplied keys must identify exact
/// endpoint registrations. Delivery authority remains with the endpoint.
pub struct EndpointWakes<K> {
    slots: Arc<Semaphore>,
    send: mpsc::Sender<Arc<Registration<K>>>,
    receive: mpsc::Receiver<Arc<Registration<K>>>,
}

struct Registration<K> {
    key: K,
    queued: AtomicBool,
    send: mpsc::Sender<Arc<Self>>,
    _slot: OwnedSemaphorePermit,
}

impl<K: Send + Sync> Wake for Registration<K> {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.queued.swap(true, Ordering::AcqRel)
            && let Err(mpsc::error::TrySendError::Full(_)) = self.send.try_send(self.clone())
        {
            crate::fatal!("endpoint wake exceeded its reservation");
        }
    }
}

impl<K: Copy + Send + Sync + 'static> EndpointWakes<K> {
    pub fn new(capacity: NonZeroUsize) -> Self {
        let (send, receive) = mpsc::channel(capacity.get());
        Self {
            slots: Arc::new(Semaphore::new(capacity.get())),
            send,
            receive,
        }
    }

    /// A registration reserves room for one coalesced wake. Pending hints
    /// keep that reservation even if the endpoint owner drops its waker.
    pub fn register(&self, key: K) -> Option<Waker> {
        let slot = self.slots.clone().try_acquire_owned().ok()?;
        Some(Waker::from(Arc::new(Registration {
            key,
            queued: AtomicBool::new(false),
            send: self.send.clone(),
            _slot: slot,
        })))
    }

    pub async fn next(&mut self) -> Option<K> {
        self.receive.recv().await.as_deref().map(take_key)
    }

    pub fn try_next(&mut self) -> Option<K> {
        self.receive.try_recv().ok().as_deref().map(take_key)
    }
}

fn take_key<K: Copy>(registration: &Registration<K>) -> K {
    registration.queued.store(false, Ordering::Release);
    registration.key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn coalesces_and_preserves_a_retired_registrations_budget_until_drain() {
        let mut wakes = EndpointWakes::new(NonZeroUsize::MIN);
        let predecessor = wakes.register((4, 1)).unwrap();
        predecessor.wake_by_ref();
        predecessor.wake();
        assert!(wakes.register((4, 2)).is_none());
        assert_eq!(wakes.next().await, Some((4, 1)));
        assert_eq!(wakes.try_next(), None);
        let successor = wakes.register((4, 2)).unwrap();
        successor.wake_by_ref();
        assert_eq!(wakes.next().await, Some((4, 2)));
        successor.wake();
        assert_eq!(wakes.next().await, Some((4, 2)));
    }
}
