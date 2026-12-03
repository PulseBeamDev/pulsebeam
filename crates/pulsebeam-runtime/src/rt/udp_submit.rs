use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use crate::{
    net::{UdpBinding, UdpSubmission, UdpTxBatch},
    sync::{CancellationToken, mpsc, oneshot},
    time::Instant,
};

use super::{ManagedIo, Service, UdpPort};

/// A bounded admission lane to one writer incarnation. Admission does not
/// imply that a datagram reached the kernel.
pub struct RemoteUdpPort<H> {
    binding: UdpBinding,
    queue: mpsc::Sender<Turn<H>>,
}

/// Produced only by the writer after it no longer retains any bytes for the
/// turn. A closed receipt channel is not a drain acknowledgement.
pub struct UdpDrainReceipt<H> {
    pub binding: UdpBinding,
    pub submission: UdpSubmission<H>,
    pub batch: Box<UdpTxBatch<H>>,
}

pub struct PendingUdpDrain<H> {
    receiver: oneshot::Receiver<UdpDrainReceipt<H>>,
    cutoff: CancellationToken,
}

impl<H> PendingUdpDrain<H> {
    pub fn try_receive(&mut self) -> Result<UdpDrainReceipt<H>, oneshot::error::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn request_cutoff(&self) {
        self.cutoff.cancel();
    }
}

impl<H> Future for PendingUdpDrain<H> {
    type Output = Result<UdpDrainReceipt<H>, oneshot::error::RecvError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.receiver).poll(cx)
    }
}

impl<H> Drop for PendingUdpDrain<H> {
    fn drop(&mut self) {
        self.request_cutoff();
    }
}

struct Turn<H> {
    batch: Box<UdpTxBatch<H>>,
    cutoff: CancellationToken,
    cutoff_wake: Pin<Box<dyn Future<Output = ()> + Send>>,
    authorized: Box<dyn FnMut(H) -> bool + Send>,
    receipt: oneshot::Sender<UdpDrainReceipt<H>>,
    submission: UdpSubmission<H>,
}

/// Schedules owned submission turns on the worker that owns the socket.
/// All tickets in a turn share one revocation fence. The producer must close
/// it on any affected authority change and await the exact drain receipt.
pub struct PinnedUdpWriter<H> {
    socket: UdpPort,
    inbox: mpsc::Receiver<Turn<H>>,
    active: Option<Turn<H>>,
}

impl<H: Copy + Send + Unpin + 'static> PinnedUdpWriter<H> {
    pub(super) fn lane(socket: UdpPort) -> (RemoteUdpPort<H>, Self) {
        let (queue, inbox) = mpsc::channel(1);
        (
            RemoteUdpPort {
                binding: socket.binding(),
                queue,
            },
            Self {
                socket,
                inbox,
                active: None,
            },
        )
    }
}

impl<H: Copy> RemoteUdpPort<H> {
    pub fn binding(&self) -> UdpBinding {
        self.binding
    }

    /// `authorized` checks the ticket's authority on the physical worker,
    /// on every submission attempt, including retries. A topology change not
    /// represented by the check must request cutoff and await the receipt.
    pub fn try_submit(
        &self,
        mut batch: Box<UdpTxBatch<H>>,
        authorized: impl FnMut(H) -> bool + Send + 'static,
    ) -> Result<PendingUdpDrain<H>, Box<UdpTxBatch<H>>> {
        let Ok(reserved) = self.queue.try_reserve() else {
            return Err(batch);
        };
        if !batch.prepare_remote(self.binding) {
            return Err(batch);
        }
        let (receipt, receiver) = oneshot::channel();
        let cutoff = CancellationToken::new();
        let cutoff_wake = Box::pin(cutoff.clone().cancelled_owned());
        reserved.send(Turn {
            batch,
            cutoff: cutoff.clone(),
            cutoff_wake,
            authorized: Box::new(authorized),
            receipt,
            submission: UdpSubmission::default(),
        });
        Ok(PendingUdpDrain { receiver, cutoff })
    }
}

impl<H: Copy + Send + Unpin + 'static> Service for PinnedUdpWriter<H> {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.active.is_none() {
            self.active = std::task::ready!(self.inbox.poll_recv(cx));
        }
        let Some(turn) = &mut self.active else {
            return Poll::Ready(Ok(()));
        };
        let now = Instant::now();
        let submitted = self.socket.with_writer(|writer| {
            turn.batch.flush_checked(writer, now, |permit| {
                !turn.cutoff.is_cancelled() && (turn.authorized)(permit)
            })
        })?;
        turn.submission.accepted = turn.submission.accepted.saturating_add(submitted.accepted);
        turn.submission.completions.extend(submitted.completions);

        if turn.batch.is_empty() {
            if let Some(Turn {
                batch,
                receipt,
                submission,
                ..
            }) = self.active.take()
            {
                let _ = receipt.send(UdpDrainReceipt {
                    binding: self.socket.binding(),
                    batch,
                    submission,
                });
            }
            io.yield_after_tick(cx);
        } else {
            let cancelled = turn.cutoff_wake.as_mut().poll(cx).is_ready();
            let timed = io
                .poll_deadline(cx, turn.batch.next_deadline(now))
                .is_ready();
            let writable = if turn.batch.wants_write(now) {
                match self.socket.poll_queued_writable(cx) {
                    Poll::Ready(result) => {
                        result?;
                        true
                    }
                    Poll::Pending => false,
                }
            } else {
                false
            };
            if cancelled || timed || writable {
                io.yield_after_tick(cx);
            }
        }
        Poll::Pending
    }
}

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests {
    use super::*;
    use crate::{
        net::{ListenerReceive, TxOffer, TxPath, TxTicket, UdpOutcome, UdpPacketQueue, UdpWindow},
        rt::{DataExecutor, ExecutionConfig, ManagedService, UdpIngress, UdpPump},
    };
    use std::{net::SocketAddr, num::NonZeroUsize, time::Duration};

    struct Ignore;

    impl UdpIngress for Ignore {
        fn receive(&mut self, _: ListenerReceive<'_>) {}
    }

    struct ObserveWriter(PinnedUdpWriter<u8>, Option<oneshot::Sender<()>>);

    impl Service for ObserveWriter {
        fn poll_service(
            &mut self,
            io: &mut ManagedIo,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            let result = self.0.poll_service(io, cx);
            if let Some(observed) = self.1.take() {
                let _ = observed.send(());
            }
            result
        }
    }

    fn stage(
        mut batch: Box<UdpTxBatch<u8>>,
        source: SocketAddr,
        destination: SocketAddr,
        now: Instant,
        paced: bool,
    ) -> io::Result<(Box<UdpTxBatch<u8>>, TxTicket)> {
        let mut queue = UdpPacketQueue::with_capacity(1);
        let offered = queue.submit_protected(
            TxPath::from_tuple(source, destination),
            b"protected".to_vec(),
            7,
            UdpWindow {
                send_at: paced.then(|| now + Duration::from_secs(3600)),
                deadline: Some(now + Duration::from_secs(7200)),
            },
        );
        let TxOffer::Queued(ticket) = offered else {
            return Err(io::Error::other("ticket not admitted"));
        };
        assert!(batch.append_from(&mut queue));
        Ok((batch, ticket))
    }

    #[tokio::test]
    async fn remote_cancel_wakes_physical_writer_and_returns_exact_drain() {
        let mut executor = DataExecutor::new(
            ExecutionConfig::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
            "127.0.0.1:0".parse().unwrap(),
        ))
        .await
        .unwrap();
        let source = socket.local_addr();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let destination = peer.local_addr().unwrap();
        let (ready, port) = oneshot::channel();
        executor
            .spawn_on(0, 0, move |startup| {
                let (pump, port, remote, writer) =
                    UdpPump::attach_with_writer(startup, socket.activate()?, Ignore)?;
                let _ = ready.send((port, remote, writer));
                Ok(ManagedService::new(pump))
            })
            .await
            .unwrap();
        let (socket, remote, writer) = port.await.unwrap();
        let (batch, ticket) = stage(
            Box::new(UdpTxBatch::preallocated()),
            source,
            destination,
            Instant::now(),
            true,
        )
        .unwrap();
        let mut pending = remote.try_submit(batch, |permit| permit == 7).ok().unwrap();
        assert!(matches!(
            pending.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let (observation, polled) = oneshot::channel();
        executor
            .spawn_on(1, 0, move |_| {
                Ok(ManagedService::new(ObserveWriter(
                    writer,
                    Some(observation),
                )))
            })
            .await
            .unwrap();
        polled.await.unwrap();
        assert!(matches!(
            pending.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        pending.request_cutoff();
        let drained = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(drained.binding, socket.binding());
        assert_eq!(drained.submission.accepted, 0);
        let dropped = drained.submission.completions.first().unwrap();
        assert_eq!(dropped.ticket, Some(ticket));
        assert_eq!(dropped.permit, Some(7));
        assert_eq!(dropped.outcome, UdpOutcome::Cutoff);
        assert!(drained.batch.is_empty());
        let mut bytes = [0; 32];
        assert_eq!(
            peer.try_recv_from(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let (batch, rejected) =
            stage(drained.batch, source, destination, Instant::now(), false).unwrap();
        let pending = remote.try_submit(batch, |permit| permit == 8).ok().unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refused.submission.accepted, 0);
        let completed = refused.submission.completions.first().unwrap();
        assert_eq!(completed.ticket, Some(rejected));
        assert_eq!(completed.outcome, UdpOutcome::Cutoff);
        assert_eq!(
            peer.try_recv_from(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let (batch, next) =
            stage(refused.batch, source, destination, Instant::now(), false).unwrap();
        let pending = remote.try_submit(batch, |permit| permit == 7).ok().unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent.submission.accepted, 1);
        let completed = sent.submission.completions.first().unwrap();
        assert_eq!(completed.ticket, Some(next));
        assert_eq!(completed.outcome, UdpOutcome::Submitted);
        let (length, sender) =
            tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut bytes))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(sender, source);
        assert_eq!(bytes.get(..length), Some(b"protected".as_slice()));
        executor.finish().await.unwrap();
    }
}
