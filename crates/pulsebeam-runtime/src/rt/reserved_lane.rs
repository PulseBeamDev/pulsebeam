use std::{io, num::NonZeroUsize, sync::Arc};

use pulsebeam_queue::{Receiver, Sender, TrySendError};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

type Entry<T> = (T, OwnedSemaphorePermit);

pub(super) struct LaneTx<T> {
    queue: Sender<Entry<T>>,
    credits: Arc<Semaphore>,
}

impl<T> Clone for LaneTx<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            credits: self.credits.clone(),
        }
    }
}

pub(super) struct LaneRx<T> {
    queue: Receiver<Entry<T>>,
    credits: Arc<Semaphore>,
}

pub(super) fn reserved_lane<T>(capacity: NonZeroUsize) -> (LaneTx<T>, LaneRx<T>) {
    let (send, recv) = pulsebeam_queue::bounded(capacity);
    let credits = Arc::new(Semaphore::new(capacity.get()));
    (
        LaneTx {
            queue: send,
            credits: credits.clone(),
        },
        LaneRx {
            queue: recv,
            credits,
        },
    )
}

impl<T> LaneTx<T> {
    pub(super) fn try_reserve_owned(&self) -> io::Result<LanePermit<T>> {
        let credit = self
            .credits
            .clone()
            .try_acquire_owned()
            .map_err(|error| match error {
                TryAcquireError::Closed => closed(),
                TryAcquireError::NoPermits => {
                    io::Error::new(io::ErrorKind::WouldBlock, "worker control lane is full")
                }
            })?;
        Ok(LanePermit {
            queue: self.queue.clone(),
            credit,
        })
    }

    pub(super) fn try_send(&self, value: T) -> io::Result<()> {
        self.try_reserve_owned()?.send(value)
    }

    pub(super) async fn send(&self, value: T) -> io::Result<()> {
        let credit = self
            .credits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| closed())?;
        LanePermit {
            queue: self.queue.clone(),
            credit,
        }
        .send(value)
    }
}

pub(super) struct LanePermit<T> {
    queue: Sender<Entry<T>>,
    credit: OwnedSemaphorePermit,
}

impl<T> LanePermit<T> {
    pub(super) fn send(self, value: T) -> io::Result<()> {
        // Enqueued values and outstanding reservations both hold a credit, so
        // normal queue saturation cannot reject a reserved delivery or return.
        self.queue
            .try_send((value, self.credit))
            .map_err(|error| match error {
                TrySendError::Closed(_) => closed(),
                TrySendError::Full(_) => io::Error::other("reserved worker control capacity lost"),
            })
    }
}

impl<T> LaneRx<T> {
    pub(super) async fn recv(&mut self) -> Option<T> {
        self.queue.recv().await.map(|(value, _credit)| value)
    }

    pub(super) fn try_recv(&mut self) -> Result<T, pulsebeam_queue::TryRecvError> {
        self.queue.try_recv().map(|(value, _credit)| value)
    }

    pub(super) fn close(&mut self) {
        self.credits.close();
        self.queue.close();
    }
}

impl<T> Drop for LaneRx<T> {
    fn drop(&mut self) {
        self.close();
        while self.try_recv().is_ok() {}
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "worker control lane is closed")
}
