use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::time::Instant;

use super::RunnableIo;

use crate::net::{ListenerReceive, UdpListener, UdpWriter};

/// Budgeted application logic. A poll may complete a tick but must not block.
/// Runtime-affine waits live in `ManagedIo`, not in suspended application state.
pub trait Service: Unpin + 'static {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Resources belonging to one logical service across worker placements.
pub struct ManagedIo {
    primary: Option<UdpListener>,
    runnable: RunnableIo,
}

impl ManagedIo {
    pub fn new(socket: pulsebeam_udp::UdpSocket) -> Self {
        Self::with_primary(Some(UdpListener::new(socket)))
    }

    fn with_primary(primary: Option<UdpListener>) -> Self {
        Self {
            primary,
            runnable: RunnableIo::default(),
        }
    }

    pub fn receive_udp(&mut self) -> io::Result<Option<ListenerReceive<'_>>> {
        let Some(primary) = self.primary.as_mut() else {
            return Ok(None);
        };
        match primary.try_receive() {
            Ok(batch) => Ok(Some(batch)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn udp_writer(&mut self) -> Option<UdpWriter<'_>> {
        self.primary.as_mut().map(UdpListener::writer)
    }

    pub fn yield_after_tick(&mut self, cx: &mut Context<'_>) {
        self.runnable.yield_after_tick(cx);
    }

    pub async fn udp_ready(
        &mut self,
        deadline: Option<Instant>,
        wait_for_write: bool,
    ) -> io::Result<()> {
        std::future::poll_fn(|cx| {
            if deadline.is_some_and(|at| at <= Instant::now()) {
                return Poll::Ready(Ok(()));
            }
            let Some(primary) = self.primary.as_mut() else {
                return self.runnable.poll_deadline(cx, deadline).map(Ok);
            };
            if let Poll::Ready(result) = primary.poll_readable(cx) {
                return Poll::Ready(result);
            }
            if wait_for_write && let Poll::Ready(result) = primary.writer().poll_writable(cx) {
                return Poll::Ready(result);
            }
            self.runnable.poll_deadline(cx, deadline).map(Ok)
        })
        .await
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
    pub fn new(service: S, socket: pulsebeam_udp::UdpSocket) -> Self {
        Self {
            service,
            io: ManagedIo::new(socket),
        }
    }

    pub fn without_udp(service: S) -> Self {
        Self {
            service,
            io: ManagedIo::with_primary(None),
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
    fn take_completion(
        self: Pin<&mut Self>,
    ) -> Option<tokio::sync::oneshot::Sender<io::Result<()>>> {
        None
    }
    fn detach(self: Pin<&mut Self>) -> io::Result<()>;
    fn attach(self: Pin<&mut Self>) -> io::Result<()>;
    fn scheduling_wait(&self) -> std::time::Duration;
}

pub(super) type ServiceFuture = Pin<Box<dyn Transferable>>;

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};

    #[allow(clippy::unwrap_used)]
    #[tokio::test]
    async fn udp_wakes_a_parked_service_after_wait_future_drop() {
        struct Signal(tokio::sync::Notify);
        impl std::task::Wake for Signal {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }
        let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
            "127.0.0.1:0".parse().unwrap(),
        ))
        .await
        .unwrap();
        let destination = socket.local_addr();
        let mut io = ManagedIo::new(socket.activate().unwrap());
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let signal = Arc::new(Signal(tokio::sync::Notify::new()));
        let waker = std::task::Waker::from(signal.clone());
        let mut cx = Context::from_waker(&waker);
        for _ in 0..2 {
            assert!(io.receive_udp().unwrap().is_none());
            {
                let wait = io.udp_ready(None, false);
                tokio::pin!(wait);
                assert!(wait.as_mut().poll(&mut cx).is_pending());
            }
            sender.send_to(b"wake", destination).await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), signal.0.notified())
                .await
                .unwrap();
            assert_eq!(
                io.receive_udp()
                    .unwrap()
                    .unwrap()
                    .classify(|_| Some(()))
                    .count(),
                1
            );
        }
    }
}
