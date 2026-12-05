use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::time::Instant;

use super::{RunnableIo, migration_ownership::MoveStamp};

/// Budgeted application logic. A poll may complete a tick but must not block.
/// Runtime-affine waits live in `ManagedIo`, not in suspended application state.
pub trait Service: Unpin + 'static {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Scheduling resources for one pinned service.
#[derive(Default)]
pub struct ManagedIo {
    runnable: RunnableIo,
}

impl ManagedIo {
    pub fn yield_after_tick(&mut self, cx: &mut Context<'_>) {
        self.runnable.yield_after_tick(cx);
    }

    pub fn poll_deadline(&mut self, cx: &mut Context<'_>, deadline: Option<Instant>) -> Poll<()> {
        self.runnable.poll_deadline(cx, deadline)
    }
}

/// A service with resources that stay on the worker that starts it.
pub struct ManagedService<S> {
    service: S,
    io: ManagedIo,
}

impl<S: Service> ManagedService<S> {
    pub fn new(service: S) -> Self {
        Self {
            service,
            io: ManagedIo::default(),
        }
    }
}

impl<S: Service> Future for ManagedService<S> {
    type Output = io::Result<()>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io.runnable.start_poll();
        this.service.poll_service(&mut this.io, cx)
    }
}

pub(super) trait Transferable: Future<Output = io::Result<()>> + Send {
    #[cfg(feature = "sim")]
    fn service_type(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    fn take_completion(
        self: Pin<&mut Self>,
    ) -> Option<tokio::sync::oneshot::Sender<io::Result<()>>> {
        None
    }
    fn poll_move(self: Pin<&mut Self>, _: MoveStamp, _: &Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn abort_move(self: Pin<&mut Self>, _: MoveStamp) -> io::Result<()> {
        Ok(())
    }
    fn detach(self: Pin<&mut Self>) -> io::Result<()>;
    fn attach(self: Pin<&mut Self>) -> io::Result<()>;
    fn resume_move(self: Pin<&mut Self>, _: MoveStamp) -> io::Result<()> {
        Ok(())
    }
    fn record_busy(self: Pin<&mut Self>, elapsed: std::time::Duration);
    fn busy(&self) -> std::time::Duration;
    fn scheduling_wait(&self) -> std::time::Duration;
}

pub(super) type ServiceFuture = Pin<Box<dyn Transferable>>;
