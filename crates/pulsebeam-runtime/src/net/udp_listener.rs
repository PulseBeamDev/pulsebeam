use std::{
    io,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    task::{Context, Poll, Wake, Waker},
};

use futures::task::AtomicWaker;
use pulsebeam_udp::{ReceivedDatagram, RecvBatch, SendDatagram, SendReport, SendStop, UdpSocket};

use super::UdpMode;

/// The incarnation of a bound listener, independent of which worker polls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct UdpBinding(u64);

impl UdpBinding {
    #[allow(
        clippy::disallowed_types,
        reason = "listener identity is allocated only at setup"
    )]
    pub(super) fn allocate() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        #[allow(
            clippy::expect_used,
            reason = "exhausted listener identities must never be reused"
        )]
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("UDP listener identities exhausted");
        Self(id)
    }
}

#[derive(Default)]
struct WriteWaiters {
    direct: AtomicWaker,
    queued: AtomicWaker,
}

impl Wake for WriteWaiters {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.direct.wake();
        self.queued.wake();
    }
}

struct SplitWriteReadiness {
    #[allow(
        clippy::disallowed_types,
        reason = "one shared wake handle per socket with separate direct and queued write services"
    )]
    waiters: Arc<WriteWaiters>,
    waker: Waker,
}

impl SplitWriteReadiness {
    fn new() -> Self {
        let waiters = Arc::new(WriteWaiters::default());
        let waker = Waker::from(waiters.clone());
        Self { waiters, waker }
    }

    fn poll(
        &self,
        waiter: &AtomicWaker,
        cx: &mut Context<'_>,
        poll_socket: impl FnOnce(&mut Context<'_>) -> Poll<io::Result<()>>,
    ) -> Poll<io::Result<()>> {
        // The socket backend retains only the last write waker. Both services
        // register the same backend waker, without replacing each other.
        waiter.register(cx.waker());
        let result = poll_socket(&mut Context::from_waker(&self.waker));
        if result.is_ready() {
            let _ = waiter.take();
        }
        result
    }
}

/// Physical socket ownership. Classification observes receive bytes without
/// borrowing a runnable's state; only dispatch decides which owner to drive.
pub struct UdpListener {
    binding: UdpBinding,
    local: SocketAddr,
    mode: UdpMode,
    socket: UdpSocket,
    split_write: Option<SplitWriteReadiness>,
}

impl UdpListener {
    pub fn new(socket: UdpSocket) -> Self {
        let mode = if socket.capabilities().max_batch_messages > 1 {
            UdpMode::Batch
        } else {
            UdpMode::Scalar
        };
        Self {
            binding: UdpBinding::allocate(),
            local: socket.local_addr(),
            mode,
            socket,
            split_write: None,
        }
    }

    pub fn binding(&self) -> UdpBinding {
        self.binding
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    pub fn nonfragmenting_max_datagram_bytes(&self) -> Option<std::num::NonZeroU16> {
        self.socket.nonfragmenting_max_datagram_bytes()
    }

    pub fn try_receive(&mut self) -> io::Result<ListenerReceive<'_>> {
        let mode = self.mode;
        let binding = self.binding;
        self.socket.try_recv_batch().map(|batch| ListenerReceive {
            mode,
            binding,
            batch,
        })
    }

    pub(crate) fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.socket.poll_readable(cx)
    }

    pub(crate) fn enable_split_write_readiness(&mut self) {
        self.split_write
            .get_or_insert_with(SplitWriteReadiness::new);
    }

    pub(crate) fn poll_queued_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(readiness) = &self.split_write else {
            return Poll::Ready(Err(io::Error::other("missing queued UDP writer readiness")));
        };
        readiness.poll(&readiness.waiters.queued, cx, |cx| {
            self.socket.poll_writable(cx)
        })
    }

    pub fn writer(&mut self) -> UdpWriter<'_> {
        UdpWriter {
            binding: self.binding,
            socket: &mut self.socket,
            split_write: self.split_write.as_ref(),
        }
    }
}

/// Borrowed physical writer, without access to the receive arena or socket.
pub struct UdpWriter<'a> {
    binding: UdpBinding,
    socket: &'a mut UdpSocket,
    split_write: Option<&'a SplitWriteReadiness>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatagramSubmission {
    Submitted,
    Blocked,
    PathMtu,
}

impl UdpWriter<'_> {
    pub(super) fn binding(&self) -> UdpBinding {
        self.binding
    }

    pub fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(readiness) = self.split_write {
            readiness.poll(&readiness.waiters.direct, cx, |cx| {
                self.socket.poll_writable(cx)
            })
        } else {
            self.socket.poll_writable(cx)
        }
    }

    pub(super) fn submit_batch(
        &mut self,
        source: Option<SocketAddr>,
        datagrams: &[SendDatagram<'_>],
    ) -> SendReport {
        match source {
            Some(source) => self.socket.try_send_batch_from(datagrams, source),
            None => self.socket.try_send_batch(datagrams),
        }
    }

    /// Submit one protected datagram with its original local address. The
    /// protocol still owns its output until this returns `Submitted`.
    pub fn submit_from(
        &mut self,
        source: SocketAddr,
        destination: SocketAddr,
        payload: &[u8],
    ) -> io::Result<DatagramSubmission> {
        let report = self.submit_batch(
            Some(source),
            &[SendDatagram {
                destination,
                payload,
                gso_segment_size: None,
            }],
        );
        match (report.accepted, report.stop) {
            (1, _) => Ok(DatagramSubmission::Submitted),
            (0, Some(SendStop::Blocked)) => Ok(DatagramSubmission::Blocked),
            (0, Some(ref stop)) if stop.is_path_mtu_error() => Ok(DatagramSubmission::PathMtu),
            (0, Some(SendStop::Error(error))) => Err(error),
            _ => Err(io::Error::other(
                "UDP backend did not account for protected output",
            )),
        }
    }
}

pub struct ListenerReceive<'a> {
    mode: UdpMode,
    binding: UdpBinding,
    batch: RecvBatch<'a>,
}

impl ListenerReceive<'_> {
    pub fn mode(&self) -> UdpMode {
        self.mode
    }

    pub fn binding(&self) -> UdpBinding {
        self.binding
    }

    pub fn datagrams(&self) -> impl Iterator<Item = ReceivedDatagram<'_>> {
        self.batch.iter()
    }
}

#[cfg(test)]
mod write_readiness_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn last_backend_write_registration_wakes_both_services() {
        let readiness = SplitWriteReadiness::new();
        let direct = Arc::new(WakeCount::default());
        let queued = Arc::new(WakeCount::default());
        let mut backend = Waker::noop().clone();
        for (waiter, count) in [
            (&readiness.waiters.direct, &direct),
            (&readiness.waiters.queued, &queued),
        ] {
            let waker = Waker::from(count.clone());
            let result = readiness.poll(waiter, &mut Context::from_waker(&waker), |cx| {
                backend.clone_from(cx.waker());
                Poll::Pending
            });
            assert!(result.is_pending());
        }
        backend.wake_by_ref();
        assert_eq!(direct.0.load(Ordering::Relaxed), 1);
        assert_eq!(queued.0.load(Ordering::Relaxed), 1);
    }
}

#[cfg(all(test, not(feature = "sim")))]
mod tests {
    use super::*;

    #[allow(clippy::unwrap_used)]
    #[tokio::test]
    async fn writer_refuses_wrong_source_before_submitting_protected_bytes() {
        let options = pulsebeam_udp::BindOptions::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        let socket = pulsebeam_udp::bind(options)
            .await
            .unwrap()
            .activate()
            .unwrap();
        let mut listener = UdpListener::new(socket);
        let source = listener.local_addr();
        let receiver = tokio::net::UdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let destination = receiver.local_addr().unwrap();
        let mut writer = listener.writer();
        for incompatible in [
            SocketAddr::new(source.ip(), 0),
            SocketAddr::from(([127, 0, 0, 2], source.port())),
        ] {
            assert_eq!(
                writer
                    .submit_from(incompatible, destination, b"invalid")
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
        std::future::poll_fn(|cx| writer.poll_writable(cx))
            .await
            .unwrap();
        assert_eq!(
            writer
                .submit_from(source, destination, b"qualified")
                .unwrap(),
            DatagramSubmission::Submitted
        );
        let mut packet = [0; 32];
        let (size, from) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            receiver.recv_from(&mut packet),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(from, source);
        assert_eq!(packet.get(..size), Some(b"qualified".as_slice()));
    }
}
