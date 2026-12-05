use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    net::SocketAddr,
    rc::{Rc, Weak},
    task::{Context, Poll},
};

use crate::{
    net::{
        DatagramSubmission, ListenerReceive, TxDatagram, UdpBinding, UdpListener, UdpSubmission,
        UdpTxBatch, UdpTxSlot, UdpWriter,
    },
    time::Instant,
};

use super::{ManagedIo, Service, WorkerSlot, WorkerStartup, current_worker};

/// The classifier is called synchronously with a bounded receive batch. It
/// must publish owned input to its sinks rather than drive their protocols.
pub trait UdpIngress: Unpin + 'static {
    fn receive(&mut self, batch: ListenerReceive<'_>);
}

pub struct UdpPump<I> {
    listener: Rc<RefCell<UdpListener>>,
    ingress: I,
}

type Writers = HashMap<UdpBinding, Weak<RefCell<UdpListener>>>;
const WRITERS: WorkerSlot<Writers> = WorkerSlot::TX;

/// Synchronous access to a prepared writer on its socket worker. This
/// capability cannot read or keep the socket alive after its pump stops.
#[derive(Clone, Copy)]
pub struct UdpPort {
    worker: usize,
    binding: UdpBinding,
}

impl<I: UdpIngress> UdpPump<I> {
    pub fn attach(
        startup: &mut WorkerStartup<'_>,
        socket: pulsebeam_udp::UdpSocket,
        ingress: I,
    ) -> io::Result<(Self, UdpPort)> {
        let worker = current_worker().ok_or_else(|| io::Error::other("missing socket worker"))?;
        let listener = UdpListener::new(socket);
        let binding = listener.binding();
        let listener = Rc::new(RefCell::new(listener));
        let writer = Rc::downgrade(&listener);
        match WRITERS.with(|writers| writers.insert(binding, writer.clone())) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                startup.register(
                    WRITERS,
                    Rc::new(RefCell::new(HashMap::from([(binding, writer)]))),
                )?;
            }
            Err(error) => return Err(error),
        }
        Ok((Self { listener, ingress }, UdpPort { worker, binding }))
    }

    /// Reserve one bounded queued writer lane before the socket begins
    /// serving direct and queued writers. Run the returned writer here too.
    pub fn attach_with_writer<H: Copy + Send + Unpin + 'static>(
        startup: &mut WorkerStartup<'_>,
        socket: pulsebeam_udp::UdpSocket,
        ingress: I,
    ) -> io::Result<(
        Self,
        UdpPort,
        super::UdpWritePort<H>,
        super::PinnedUdpWriter<H>,
    )> {
        let max_gso_segments = socket.capabilities().max_gso_segments;
        let (pump, port) = Self::attach(startup, socket, ingress)?;
        pump.listener.borrow_mut().enable_split_write_readiness();
        let (remote, writer) = super::PinnedUdpWriter::lane(port, max_gso_segments);
        Ok((pump, port, remote, writer))
    }
}

impl UdpPort {
    pub(super) fn binding(self) -> UdpBinding {
        self.binding
    }

    pub(super) fn is_local(self) -> bool {
        current_worker() == Some(self.worker)
    }

    fn with_listener<R>(self, use_socket: impl FnOnce(&mut UdpListener) -> R) -> io::Result<R> {
        if !self.is_local() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "writer is on another worker",
            ));
        }
        let listener = WRITERS
            .with(|writers| writers.get(&self.binding).and_then(Weak::upgrade))?
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "UDP pump retired"))?;
        let mut listener = listener.try_borrow_mut().map_err(io::Error::other)?;
        Ok(use_socket(&mut listener))
    }

    pub fn with_writer<R>(self, write: impl FnOnce(&mut UdpWriter<'_>) -> R) -> io::Result<R> {
        self.with_listener(|listener| write(&mut listener.writer()))
    }

    pub fn submit_bootstrap(
        self,
        source: SocketAddr,
        destination: SocketAddr,
        payload: &[u8],
    ) -> io::Result<DatagramSubmission> {
        self.with_writer(|writer| writer.submit_from(source, destination, payload))?
    }

    /// Fused submission for a socket-local producer with an exclusive borrow
    /// over its authorization state and staged packet image.
    pub fn flush_batch<H: Copy>(
        self,
        batch: &mut UdpTxBatch<H>,
        now: Instant,
        authorized: impl FnMut(H) -> bool,
    ) -> io::Result<UdpSubmission<H>> {
        self.with_writer(|writer| batch.flush_checked(writer, now, authorized))
    }

    pub fn submit_datagram<K: Eq>(
        self,
        slot: &mut UdpTxSlot<K>,
        datagram: TxDatagram<'_, K>,
    ) -> io::Result<DatagramSubmission> {
        self.with_writer(|writer| slot.submit(writer, Instant::now(), datagram))?
    }

    pub(super) fn poll_queued_writable(self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.with_listener(|listener| listener.poll_queued_writable(cx))?
    }

    pub fn poll_writable(self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.with_writer(|writer| writer.poll_writable(cx))?
    }
}

impl<I: UdpIngress> Service for UdpPump<I> {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut listener = self.listener.borrow_mut();
        match listener.try_receive() {
            Ok(batch) => self.ingress.receive(batch),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                std::task::ready!(listener.poll_readable(cx))?;
            }
            Err(error) => return Poll::Ready(Err(error)),
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests {
    use super::*;
    use crate::rt::{DataExecutor, ExecutionConfig, ManagedService};
    use std::{num::NonZeroUsize, time::Duration};
    use tokio::sync::{mpsc, oneshot};

    struct Observe(mpsc::Sender<Vec<u8>>);

    impl UdpIngress for Observe {
        fn receive(&mut self, batch: ListenerReceive<'_>) {
            for packet in batch.datagrams() {
                let _ = self.0.try_send(packet.payload.to_vec());
            }
        }
    }

    #[tokio::test]
    async fn pinned_pump_wakes_for_each_receive_and_exports_only_a_local_writer() {
        let mut executor = DataExecutor::new(
            ExecutionConfig::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            crate::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
            "127.0.0.1:0".parse().unwrap(),
        ))
        .await
        .unwrap();
        let destination = socket.local_addr();
        let (output, mut received) = mpsc::channel(1);
        let (port_tx, port_rx) = oneshot::channel();
        executor
            .spawn_on(0, 0, move |startup| {
                let (pump, port) = UdpPump::attach(startup, socket.activate()?, Observe(output))?;
                let _ = port_tx.send(port);
                Ok(ManagedService::new(pump))
            })
            .await
            .unwrap();
        let port = port_rx.await.unwrap();
        assert!(
            port.with_writer(|_| panic!("foreign worker accessed the socket"))
                .is_err()
        );
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for payload in [b"first", b"again"] {
            sender.send_to(payload, destination).await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), received.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                payload
            );
        }
        executor.finish().await.unwrap();
    }
}
