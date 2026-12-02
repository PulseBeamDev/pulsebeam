use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, Sleep},
};

use super::managed::Transferable;

#[cfg(test)]
mod tests;

/// A bounded, independently owned driver. Accepted inputs and unfinished work
/// belong to the runnable, not to the worker that happens to poll it.
pub trait RunnableService: Unpin + Send + 'static {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Runtime-managed readiness. Only the logical deadline survives a worker move;
/// the timer registration is rebuilt by the destination when it polls.
#[derive(Default)]
pub struct RunnableIo {
    timer: Option<Pin<Box<Sleep>>>,
    deadline: Option<Instant>,
    runnable_since: Option<Instant>,
    scheduling_wait: Duration,
}

impl RunnableIo {
    pub fn poll_deadline(&mut self, cx: &mut Context<'_>, deadline: Option<Instant>) -> Poll<()> {
        if self.deadline != deadline {
            self.timer = None;
            self.deadline = deadline;
        }
        let Some(deadline) = deadline else {
            return Poll::Pending;
        };
        if Instant::now() >= deadline {
            return Poll::Ready(());
        }
        self.timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)))
            .as_mut()
            .poll(cx)
    }

    /// End a budgeted tick and record only runnable-to-poll delay, excluding idle waits.
    pub fn yield_after_tick(&mut self, cx: &mut Context<'_>) {
        self.runnable_since = Some(Instant::now());
        cx.waker().wake_by_ref();
    }

    pub(super) fn start_poll(&mut self) {
        if let Some(since) = self.runnable_since.take() {
            self.scheduling_wait = self.scheduling_wait.saturating_add(since.elapsed());
        }
    }

    pub(super) fn detach(&mut self) {
        self.timer = None;
    }

    pub(super) fn scheduling_wait(&self) -> Duration {
        self.scheduling_wait
    }
}

/// Acknowledges an owner's exit after its state and receive lanes are dropped.
/// Dropping the join handle does not cancel or detach the owner.
#[derive(Debug)]
pub struct RunnableJoin(oneshot::Receiver<io::Result<()>>);

impl RunnableJoin {
    pub async fn join(mut self) -> io::Result<()> {
        self.wait().await
    }

    /// Wait for retirement without taking the handle. Dropping a pending wait
    /// leaves the receipt available to a later wait or synchronous check.
    pub async fn wait(&mut self) -> io::Result<()> {
        (&mut self.0).await.map_err(|_| Self::notice_lost())?
    }

    /// Consume a ready receipt, or retain it if the runnable has not retired.
    pub fn try_join(&mut self) -> Option<io::Result<()>> {
        use oneshot::error::TryRecvError;
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Closed) => Some(Err(Self::notice_lost())),
        }
    }

    fn notice_lost() -> io::Error {
        io::Error::new(
            io::ErrorKind::Interrupted,
            "executor stopped before runnable retirement",
        )
    }
}

/// Receipt for an enqueued runnable. Dropping it does not cancel the runnable.
#[derive(Debug)]
pub struct RunnableRegistration {
    id: usize,
    started: Option<oneshot::Receiver<io::Result<()>>>,
    join: RunnableJoin,
}

impl RunnableRegistration {
    pub(super) fn new(
        id: usize,
        started: oneshot::Receiver<io::Result<()>>,
        join: RunnableJoin,
    ) -> Self {
        Self {
            id,
            started: Some(started),
            join,
        }
    }

    /// Executor-local identity, unchanged by moves and never reused by this executor.
    pub fn id(&self) -> usize {
        self.id
    }

    /// Wait for the coordinator to acknowledge installation before requesting a move.
    /// A canceled wait can be retried, but the acknowledgment can only be taken once.
    pub async fn wait_started(&mut self) -> io::Result<()> {
        let started = self.started.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "start already acknowledged")
        })?;
        let result = started.await;
        self.started = None;
        result.map_err(|_| {
            io::Error::new(
                io::ErrorKind::Interrupted,
                "executor stopped before runnable installation",
            )
        })?
    }

    /// Keep only the joined-retirement acknowledgment.
    pub fn into_join(self) -> RunnableJoin {
        self.join
    }
}

pub(super) struct RunnableTask<R> {
    service: R,
    io: RunnableIo,
    completed: Option<oneshot::Sender<io::Result<()>>>,
}

impl<R> RunnableTask<R> {
    pub(super) fn new(service: R) -> (Self, RunnableJoin) {
        let (completed, joined) = oneshot::channel();
        (
            Self {
                service,
                io: RunnableIo::default(),
                completed: Some(completed),
            },
            RunnableJoin(joined),
        )
    }
}

impl<R: RunnableService> Future for RunnableTask<R> {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io.start_poll();
        this.service.poll_runnable(&mut this.io, cx)
    }
}

impl<R: RunnableService> Transferable for RunnableTask<R> {
    fn take_completion(self: Pin<&mut Self>) -> Option<oneshot::Sender<io::Result<()>>> {
        self.get_mut().completed.take()
    }

    fn detach(self: Pin<&mut Self>) -> io::Result<()> {
        self.get_mut().io.detach();
        Ok(())
    }

    fn attach(self: Pin<&mut Self>) -> io::Result<()> {
        Ok(())
    }

    fn scheduling_wait(&self) -> Duration {
        self.io.scheduling_wait()
    }
}
