#![forbid(unsafe_code)]

//! Bounded, executor-independent ownership handoff for many producers and one
//! logical receiver. Scheduling, saturation policy and payloads belong to callers.

use core::num::NonZeroUsize;

pub use tachyonix::{SendError, TryRecvError, TrySendError};

/// A cloneable producer. Acceptance does not imply delivery or processing.
pub struct Sender<T> {
    inner: tachyonix::Sender<T>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Sender<T> {
    /// Rejects further admission and wakes the receiver. Accepted values remain
    /// available to drain; every sender clone observes the closure.
    pub fn close(&self) {
        self.inner.close();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Immediately accepts the value or returns ownership as Full/Closed.
    ///
    /// Does not wait for receiver progress. Use this on realtime paths.
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        self.inner.try_send(value)
    }

    /// Waits for space on explicitly asynchronous control paths.
    ///
    /// Cancelling a pending send drops its unaccepted value, without enqueuing
    /// it. A closed queue returns ownership in SendError.
    pub async fn send(&self, value: T) -> Result<(), SendError<T>> {
        self.inner.send(value).await
    }
}

/// The sole receive owner. May move between workers, but cannot be cloned or
/// driven concurrently. All receive operations require exclusive access.
pub struct Receiver<T> {
    inner: tachyonix::Receiver<T>,
    prefetched: Option<T>,
}

impl<T> Receiver<T> {
    /// Stops producer admission without discarding already accepted values.
    pub fn close(&mut self) {
        self.inner.close();
    }

    /// Returns the next value, Empty, or Closed after closure and draining.
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        self.prefetched
            .take()
            .map_or_else(|| self.inner.try_recv(), Ok)
    }

    /// Appends at most max values to out, returning the number appended.
    ///
    /// max == 0 does nothing. Reserve output storage beforehand to avoid caller
    /// allocations. The queue allocates no storage for batching.
    pub fn try_recv_batch(&mut self, out: &mut Vec<T>, max: usize) -> usize {
        let mut received = 0;
        while received < max {
            let Ok(value) = self.try_recv() else {
                break;
            };
            out.push(value);
            received = received.saturating_add(1);
        }
        received
    }

    /// Waits for data, moving at most one item from the ring into the receiver.
    ///
    /// Prefetch frees a ring entry but preserves FIFO order. Safe to cancel and
    /// restart in select loops: the prefetched item stays with the receiver and
    /// keeps readiness true until received. Returns false only once closed and
    /// drained.
    pub async fn readable(&mut self) -> bool {
        if self.prefetched.is_none() {
            self.prefetched = self.inner.recv().await.ok();
        }
        self.prefetched.is_some()
    }

    /// Receives the next value, or None once closed and drained.
    ///
    /// Cancelling a pending receive does not consume a value.
    pub async fn recv(&mut self) -> Option<T> {
        match self.prefetched.take() {
            Some(value) => Some(value),
            None => self.inner.recv().await.ok(),
        }
    }
}

/// Constructs a queue with `ring_size` entries and one receiver prefetch slot.
/// Budget `ring_size + 1` accepted values, plus any value held by the caller
/// after receiving.
///
/// Like the backend, ring sizes larger than `usize::MAX / 2 + 1` panic.
pub fn bounded<T>(ring_size: NonZeroUsize) -> (Sender<T>, Receiver<T>) {
    let (sender, receiver) = tachyonix::channel(ring_size.get());
    (
        Sender { inner: sender },
        Receiver {
            inner: receiver,
            prefetched: None,
        },
    )
}

#[cfg(test)]
mod tests;
