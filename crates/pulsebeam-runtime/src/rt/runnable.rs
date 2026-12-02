use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::time::{Instant, Sleep};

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

pub(super) struct RunnableTask<R> {
    service: R,
    io: RunnableIo,
}

impl<R> RunnableTask<R> {
    pub(super) fn new(service: R) -> Self {
        Self {
            service,
            io: RunnableIo::default(),
        }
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
