use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::time::Instant;

use super::RunnableIo;

use crate::net::UdpListener;

/// Budgeted application logic. A poll may complete a tick but must not block.
/// Runtime-affine waits live in `ManagedIo`, not in suspended application state.
pub trait Service: Unpin + 'static {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Resources belonging to one logical service across worker placements.
pub struct ManagedIo {
    primary: Option<UdpListener>,
    runnable: RunnableIo,
    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    fail_detach: bool,
    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    fail_activations: usize,
}

impl ManagedIo {
    pub fn new(socket: pulsebeam_udp::UdpSocket) -> Self {
        Self::with_primary(Some(UdpListener::new(socket)))
    }

    fn with_primary(primary: Option<UdpListener>) -> Self {
        Self {
            primary,
            runnable: RunnableIo::default(),
            #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
            fail_detach: false,
            #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
            fail_activations: 0,
        }
    }

    pub fn udp(&mut self) -> Option<&mut UdpListener> {
        self.primary.as_mut()
    }

    pub fn socket(&mut self) -> Option<&mut pulsebeam_udp::UdpSocket> {
        self.udp().map(UdpListener::socket)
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
            let Some(socket) = primary.active() else {
                return Poll::Ready(Err(io::Error::other("waiting on detached service")));
            };
            if let Poll::Ready(result) = socket.poll_readable(cx) {
                return Poll::Ready(result);
            }
            if wait_for_write && let Poll::Ready(result) = socket.poll_writable(cx) {
                return Poll::Ready(result);
            }
            self.runnable.poll_deadline(cx, deadline).map(Ok)
        })
        .await
    }

    pub fn poll_deadline(&mut self, cx: &mut Context<'_>, deadline: Option<Instant>) -> Poll<()> {
        self.runnable.poll_deadline(cx, deadline)
    }

    #[cfg(not(feature = "sim"))]
    fn detach(&mut self) -> io::Result<()> {
        #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
        if std::mem::take(&mut self.fail_detach) {
            return Err(io::Error::other("injected detach failure"));
        }
        #[cfg(all(target_os = "linux", not(feature = "sim")))]
        {
            self.runnable.detach();
            if let Some(primary) = &mut self.primary {
                primary.detach();
            }
            Ok(())
        }
        #[cfg(not(all(target_os = "linux", not(feature = "sim"))))]
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cross-reactor transfer requires native Linux sockets",
        ))
    }

    #[cfg(not(feature = "sim"))]
    fn attach(&mut self) -> io::Result<()> {
        #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
        if self.fail_activations > 0 {
            self.fail_activations = self.fail_activations.saturating_sub(1);
            return Err(io::Error::other("injected registration failure"));
        }
        #[cfg(all(target_os = "linux", not(feature = "sim")))]
        {
            self.primary.as_mut().map_or(Ok(()), UdpListener::attach)
        }
        #[cfg(not(all(target_os = "linux", not(feature = "sim"))))]
        Ok(())
    }
}

/// Created once and pinned once. Handoffs move the owning box, never its contents.
pub struct ManagedService<S> {
    service: S,
    io: ManagedIo,
}

impl<S: Service> ManagedService<S> {
    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(super) fn inject_failures(mut self, detach: bool, activations: usize) -> Self {
        self.io.fail_detach = detach;
        self.io.fail_activations = activations;
        self
    }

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

#[cfg(not(feature = "sim"))]
impl<S: Service + Send> Transferable for ManagedService<S> {
    fn detach(self: Pin<&mut Self>) -> io::Result<()> {
        self.get_mut().io.detach()
    }
    fn attach(self: Pin<&mut Self>) -> io::Result<()> {
        self.get_mut().io.attach()
    }
    fn scheduling_wait(&self) -> std::time::Duration {
        self.io.runnable.scheduling_wait()
    }
}

pub(super) type ServiceFuture = Pin<Box<dyn Transferable>>;

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};

    #[allow(clippy::unwrap_used, clippy::panic)]
    #[tokio::test]
    async fn udp_wakes_a_parked_service_after_wait_future_drop_and_reattachment() {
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
        for reattach in [false, true] {
            if reattach {
                sender
                    .send_to(b"before migration", destination)
                    .await
                    .unwrap();
                io.detach().unwrap();
                io.attach().unwrap();
                assert_eq!(io.socket().unwrap().local_addr(), destination);
                tokio::time::timeout(Duration::from_secs(1), io.udp_ready(None, false))
                    .await
                    .unwrap()
                    .unwrap();
                let batch = io.socket().unwrap().try_recv_batch().unwrap();
                assert_eq!(batch.iter().next().unwrap().payload, b"before migration");
            }
            match io.socket().unwrap().try_recv_batch() {
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
                Ok(_) => panic!("unexpected queued datagram"),
            }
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
                io.socket()
                    .unwrap()
                    .try_recv_batch()
                    .unwrap()
                    .iter()
                    .count(),
                1
            );
        }
    }
}
