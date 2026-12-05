use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll},
};

use crate::{
    net::{UdpBinding, UdpSubmission, UdpTxBatch},
    sync::{CancellationToken, mpsc, oneshot},
    time::Instant,
};

use super::{ManagedIo, PortTicket, Service, UdpPort};

/// An output capability bound to one physical socket. Co-located producers
/// can submit synchronously; other producers use this socket's bounded lane.
pub struct UdpWritePort<H> {
    socket: UdpPort,
    queue: mpsc::Sender<Turn<H>>,
    max_gso_segments: usize,
}

impl<H> Clone for UdpWritePort<H> {
    fn clone(&self) -> Self {
        Self {
            socket: self.socket,
            queue: self.queue.clone(),
            max_gso_segments: self.max_gso_segments,
        }
    }
}

/// Produced only by the writer after it no longer retains any bytes for the
/// turn. A closed receipt channel is not a drain acknowledgement.
pub struct UdpDrainReceipt<H> {
    pub binding: UdpBinding,
    pub via_lane: bool,
    pub submission: UdpSubmission<H>,
    pub batch: Box<UdpTxBatch<H>>,
}

/// A lifecycle observer cannot consume or forward the owner's write receipt.
#[derive(Clone)]
pub struct UdpDrainObserver {
    cutoff: CancellationToken,
    settlement: Arc<Settlement>,
}

#[derive(Default)]
struct Settlement {
    state: AtomicU8,
    waiter: futures::task::AtomicWaker,
}

const DRAINED: u8 = 1;
const LOST: u8 = 2;

struct WriteDisposition(Arc<Settlement>);

impl WriteDisposition {
    fn drained(&self) {
        self.0.state.store(DRAINED, Ordering::Release);
        self.0.waiter.wake();
    }
}

impl Drop for WriteDisposition {
    fn drop(&mut self) {
        if self
            .0
            .state
            .compare_exchange(0, LOST, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            self.0.waiter.wake();
        }
    }
}

impl UdpDrainObserver {
    pub fn request_cutoff(&self) {
        self.cutoff.cancel();
    }

    pub fn cutoff_requested(&self) -> bool {
        self.cutoff.is_cancelled()
    }

    pub fn is_settled(&self) -> bool {
        self.settlement.state.load(Ordering::Acquire) == DRAINED
    }

    pub fn is_lost(&self) -> bool {
        self.settlement.state.load(Ordering::Acquire) == LOST
    }

    /// A lifecycle wake, not an acknowledgement. Inspect the disposition.
    pub fn poll_disposition(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.is_settled() || self.is_lost() {
            return Poll::Ready(());
        }
        self.settlement.waiter.register(cx.waker());
        if self.is_settled() || self.is_lost() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

pub struct PendingUdpDrain<H> {
    receiver: oneshot::Receiver<UdpDrainReceipt<H>>,
    observer: UdpDrainObserver,
}

impl<H> PendingUdpDrain<H> {
    pub fn observer(&self) -> UdpDrainObserver {
        self.observer.clone()
    }

    pub fn try_receive(&mut self) -> Result<UdpDrainReceipt<H>, oneshot::error::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn request_cutoff(&self) {
        self.observer.request_cutoff();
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
    authorized: Box<dyn FnMut(Option<H>) -> bool + Send>,
    receipt: oneshot::Sender<UdpDrainReceipt<H>>,
    residence_ticket: Option<PortTicket>,
    submission: UdpSubmission<H>,
    wake_at: Option<Instant>,
    blocked: bool,
    disposition: WriteDisposition,
}

impl<H: Copy> Turn<H> {
    fn drive(&mut self, socket: UdpPort, now: Instant) -> io::Result<()> {
        let submitted = socket.with_writer(|writer| {
            self.batch.flush_scoped(writer, now, |permit| {
                !self.cutoff.is_cancelled() && (self.authorized)(permit)
            })
        })?;
        self.accumulate(submitted);
        self.blocked = self.batch.wants_write(now);
        self.wake_at = self.batch.next_deadline(now);
        Ok(())
    }

    fn accumulate(&mut self, submitted: UdpSubmission<H>) {
        self.submission.accepted = self.submission.accepted.saturating_add(submitted.accepted);
        self.submission.completions.extend(submitted.completions);
    }

    fn finish(self, binding: UdpBinding, via_lane: bool) {
        debug_assert!(self.batch.is_empty());
        // Physical disposition, not receipt consumption by the potentially
        // paused owner, advances the old residence's drain frontier.
        drop(self.residence_ticket);
        let _ = self.receipt.send(UdpDrainReceipt {
            binding,
            via_lane,
            batch: self.batch,
            submission: self.submission,
        });
        self.disposition.drained();
    }

    fn abort(mut self, binding: UdpBinding) {
        let submitted = if self.cutoff.is_cancelled() {
            self.batch.cutoff()
        } else {
            self.batch.cancel()
        };
        self.accumulate(submitted);
        self.finish(binding, false);
    }
}

type QueueReservation<H> = Pin<
    Box<dyn Future<Output = Result<mpsc::OwnedPermit<Turn<H>>, mpsc::error::SendError<()>>> + Send>,
>;

/// A single unsettled turn. The output owner drives it from its own residence;
/// the independent drain handle can fence and observe it after that owner joins.
pub struct PreparedUdpWrite<H: Copy> {
    port: UdpWritePort<H>,
    turn: Option<Turn<H>>,
    reservation: Option<QueueReservation<H>>,
}

impl<H: Copy> Drop for PreparedUdpWrite<H> {
    fn drop(&mut self) {
        if let Some(turn) = self.turn.take() {
            turn.abort(self.port.binding());
        }
    }
}

impl<H: Copy + Send + 'static> PreparedUdpWrite<H> {
    /// Ready means the physical writer took the turn or local submission
    /// drained it. Only the separately reserved receipt settles its tickets.
    pub fn poll_submit(
        &mut self,
        io: &mut super::RunnableIo,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(turn) = &mut self.turn else {
            return Poll::Ready(Ok(()));
        };
        if turn.cutoff_wake.as_mut().poll(cx).is_ready() {
            if let Some(turn) = self.turn.take() {
                turn.abort(self.port.binding());
            }
            let _ = io.poll_udp_deadline(cx, None);
            return Poll::Ready(Ok(()));
        }
        if self.port.socket.is_local() {
            self.reservation = None;
            let now = Instant::now();
            turn.drive(self.port.socket, now)?;
            if turn.batch.is_empty() {
                if let Some(turn) = self.turn.take() {
                    turn.finish(self.port.binding(), false);
                }
                let _ = io.poll_udp_deadline(cx, None);
                return Poll::Ready(Ok(()));
            }
            let timed = io.poll_udp_deadline(cx, turn.wake_at).is_ready();
            let writable = if turn.blocked {
                match self.port.socket.poll_writable(cx) {
                    Poll::Ready(result) => {
                        result?;
                        true
                    }
                    Poll::Pending => false,
                }
            } else {
                false
            };
            if timed || writable {
                io.yield_after_tick(cx);
            }
            return Poll::Pending;
        }
        let now = Instant::now();
        if turn.batch.expiry().is_some_and(|expiry| expiry <= now) {
            let expired = turn.batch.expire(now);
            turn.accumulate(expired);
            if turn.batch.is_empty() {
                self.reservation = None;
                if let Some(turn) = self.turn.take() {
                    turn.finish(self.port.binding(), false);
                }
                let _ = io.poll_udp_deadline(cx, None);
                return Poll::Ready(Ok(()));
            }
        }
        if io.poll_udp_deadline(cx, turn.batch.expiry()).is_ready() {
            io.yield_after_tick(cx);
        }
        let reservation = self
            .reservation
            .get_or_insert_with(|| Box::pin(self.port.queue.clone().reserve_owned()));
        let result = std::task::ready!(reservation.as_mut().poll(cx));
        self.reservation = None;
        match result {
            Ok(reservation) => {
                let ticket = match io.admit_udp_write() {
                    Ok(ticket) => ticket,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        // The move owns the admission freeze. Keep the image
                        // with the runnable and release the uncommitted slot.
                        return Poll::Pending;
                    }
                    Err(error) => return Poll::Ready(Err(error)),
                };
                if let Some(mut turn) = self.turn.take() {
                    turn.wake_at = Some(Instant::now());
                    turn.blocked = false;
                    turn.residence_ticket = Some(ticket);
                    reservation.send(turn);
                }
            }
            Err(_) => {
                if let Some(turn) = self.turn.take() {
                    turn.abort(self.port.binding());
                }
            }
        }
        let _ = io.poll_udp_deadline(cx, None);
        Poll::Ready(Ok(()))
    }
}

// One paced turn must not occupy the only physical progress slot. The
// inbox holds at most one more batch while both physical slots are busy.
const WRITER_TURNS: usize = 2;

/// Schedules owned submission turns on the worker that owns the socket.
/// All tickets in a turn share one revocation fence. The producer must close
/// it on any affected authority change and await the exact drain receipt.
pub struct PinnedUdpWriter<H> {
    socket: UdpPort,
    inbox: mpsc::Receiver<Turn<H>>,
    active: arrayvec::ArrayVec<Turn<H>, WRITER_TURNS>,
}

impl<H: Copy + Send + Unpin + 'static> PinnedUdpWriter<H> {
    pub(super) fn lane(socket: UdpPort, max_gso_segments: usize) -> (UdpWritePort<H>, Self) {
        let (queue, inbox) = mpsc::channel(1);
        (
            UdpWritePort {
                socket,
                queue,
                max_gso_segments,
            },
            Self {
                socket,
                inbox,
                active: arrayvec::ArrayVec::new(),
            },
        )
    }
}

pub type UdpWritePreparation<H> =
    Result<(PreparedUdpWrite<H>, PendingUdpDrain<H>), Box<UdpTxBatch<H>>>;

impl<H: Copy> UdpWritePort<H> {
    pub fn binding(&self) -> UdpBinding {
        self.socket.binding()
    }

    /// Batch capacity of the original socket, independent of owner residence.
    pub fn max_gso_segments(&self) -> usize {
        self.max_gso_segments
    }

    pub fn prepare(
        &self,
        batch: Box<UdpTxBatch<H>>,
        mut authorized: impl FnMut(H) -> bool + Send + 'static,
    ) -> UdpWritePreparation<H> {
        self.prepare_scoped(batch, None, move |permit| {
            permit.is_some_and(&mut authorized)
        })
    }

    /// Reserve a drain for a batch whose application packets have exact
    /// permits. Connection-scoped housekeeping uses the separate expiry
    /// and is checked with `None` immediately before physical submission.
    pub fn prepare_scoped(
        &self,
        mut batch: Box<UdpTxBatch<H>>,
        expiry: Option<Instant>,
        authorized: impl FnMut(Option<H>) -> bool + Send + 'static,
    ) -> UdpWritePreparation<H> {
        if !batch.prepare_scoped(self.binding(), expiry) {
            return Err(batch);
        }
        let (turn, receipt) = Self::turn(batch, authorized);
        Ok((
            PreparedUdpWrite {
                port: self.clone(),
                turn: Some(turn),
                reservation: None,
            },
            receipt,
        ))
    }

    fn turn(
        batch: Box<UdpTxBatch<H>>,
        authorized: impl FnMut(Option<H>) -> bool + Send + 'static,
    ) -> (Turn<H>, PendingUdpDrain<H>) {
        let (receipt, receiver) = oneshot::channel();
        let cutoff = CancellationToken::new();
        let cutoff_wake = Box::pin(cutoff.clone().cancelled_owned());
        let settlement = Arc::new(Settlement::default());
        let turn = Turn {
            batch,
            cutoff: cutoff.clone(),
            cutoff_wake,
            authorized: Box::new(authorized),
            receipt,
            residence_ticket: None,
            submission: UdpSubmission::default(),
            wake_at: Some(Instant::now()),
            blocked: false,
            disposition: WriteDisposition(settlement.clone()),
        };
        let observer = UdpDrainObserver { cutoff, settlement };
        (turn, PendingUdpDrain { receiver, observer })
    }
}

impl<H: Copy + Send + Unpin + 'static> Service for PinnedUdpWriter<H> {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.active.is_full() {
            match self.inbox.poll_recv(cx) {
                Poll::Ready(Some(turn)) => self.active.push(turn),
                Poll::Ready(None) if self.active.is_empty() => return Poll::Ready(Ok(())),
                Poll::Ready(None) | Poll::Pending => break,
            }
        }
        let now = Instant::now();
        let writable = if self.active.iter().any(|turn| turn.blocked) {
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
        let mut freed_slot = false;
        let mut needs_write_registration = false;
        let mut i = 0;
        while let Some(turn) = self.active.get_mut(i) {
            let cancelled = turn.cutoff_wake.as_mut().poll(cx).is_ready();
            if cancelled || turn.wake_at.is_some_and(|at| at <= now) || (turn.blocked && writable) {
                turn.drive(self.socket, now)?;
                if turn.batch.is_empty() {
                    self.active.remove(i).finish(self.socket.binding(), true);
                    freed_slot = true;
                    continue;
                }
                needs_write_registration |= turn.blocked;
            }
            i = i.saturating_add(1);
        }
        let deadline = self.active.iter().filter_map(|turn| turn.wake_at).min();
        let timed = io.poll_deadline(cx, deadline).is_ready();
        if freed_slot || needs_write_registration || timed {
            io.yield_after_tick(cx);
        }
        Poll::Pending
    }
}

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests {
    use super::*;
    use crate::{
        net::{ListenerReceive, TxOffer, TxPath, TxTicket, UdpOutcome, UdpPacketQueue, UdpWindow},
        rt::{
            DataExecutor, ExecutionConfig, ManagedService, RunnableIo, RunnablePorts,
            RunnableService, UdpIngress, UdpPump, current_worker,
        },
    };
    use std::{net::SocketAddr, num::NonZeroUsize, time::Duration};

    struct Ignore;

    impl UdpIngress for Ignore {
        fn receive(&mut self, _: ListenerReceive<'_>) {}
    }

    struct Producer(PreparedUdpWrite<u8>, usize, Option<oneshot::Sender<()>>);

    impl RunnableService for Producer {
        fn poll_runnable(
            &mut self,
            io: &mut RunnableIo,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            assert_eq!(current_worker(), Some(self.1));
            let result = self.0.poll_submit(io, cx);
            if result.is_pending()
                && let Some(blocked) = self.2.take()
            {
                let _ = blocked.send(());
            }
            result
        }
    }

    struct MovingProducer {
        write: Option<PreparedUdpWrite<u8>>,
        queued: Option<oneshot::Sender<()>>,
        next: oneshot::Receiver<PreparedUdpWrite<u8>>,
        ports: RunnablePorts,
    }

    impl RunnableService for MovingProducer {
        fn resident_ports(&self) -> Option<RunnablePorts> {
            Some(self.ports.clone())
        }

        fn poll_runnable(
            &mut self,
            io: &mut RunnableIo,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            loop {
                if self.write.is_none() {
                    let turn = std::task::ready!(Pin::new(&mut self.next).poll(cx))
                        .map_err(io::Error::other)?;
                    self.write = Some(turn);
                }
                let Some(write) = self.write.as_mut() else {
                    return Poll::Ready(Err(io::Error::other("missing prepared write")));
                };
                let worker = usize::from(self.queued.is_some());
                assert_eq!(current_worker(), Some(worker));
                std::task::ready!(write.poll_submit(io, cx))?;
                self.write = None;
                let Some(queued) = self.queued.take() else {
                    return Poll::Ready(Ok(()));
                };
                let _ = queued.send(());
            }
        }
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

    async fn fuse(
        executor: &DataExecutor,
        port: &UdpWritePort<u8>,
        batch: Box<UdpTxBatch<u8>>,
        authorized: impl FnMut(u8) -> bool + Send + 'static,
    ) -> io::Result<UdpDrainReceipt<u8>> {
        let (turn, receipt) = port
            .prepare(batch, authorized)
            .map_err(|_| io::Error::other("failed to prepare fused write"))?;
        let mut producer = executor
            .runnable_registrar()
            .try_register_on(0, Producer(turn, 0, None))?
            .into_join();
        tokio::time::timeout(Duration::from_secs(1), producer.wait())
            .await
            .map_err(io::Error::other)??;
        let drain = tokio::time::timeout(Duration::from_secs(1), receipt)
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        assert!(!drain.via_lane);
        Ok(drain)
    }

    #[tokio::test]
    async fn remote_cancel_wakes_physical_writer_and_returns_exact_drain() {
        let mut executor = DataExecutor::new(
            ExecutionConfig::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::new(2).unwrap()),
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
                let socket = socket.activate()?;
                let max_gso_segments = socket.capabilities().max_gso_segments;
                let (pump, port, remote, writer) =
                    UdpPump::attach_with_writer(startup, socket, Ignore)?;
                let _ = ready.send((port, remote, writer, max_gso_segments));
                Ok(ManagedService::new(pump))
            })
            .await
            .unwrap();
        let (socket, remote, writer, max_gso_segments) = port.await.unwrap();
        assert_eq!(remote.clone().max_gso_segments(), max_gso_segments);
        // No writer service has been started. Co-located submission
        // cannot rely on the crossing lane to make progress.
        let (batch, ticket) = stage(
            Box::new(UdpTxBatch::preallocated()),
            source,
            destination,
            Instant::now(),
            false,
        )
        .unwrap();
        let UdpDrainReceipt {
            batch, submission, ..
        } = fuse(&executor, &remote, batch, |permit| permit == 7)
            .await
            .unwrap();
        assert!(batch.is_empty());
        assert_eq!(submission.accepted, 1);
        assert_eq!(submission.completions.len(), 1);
        assert_eq!(submission.completions[0].ticket, Some(ticket));
        assert_eq!(submission.completions[0].outcome, UdpOutcome::Submitted);
        let (batch, ticket) = stage(batch, source, destination, Instant::now(), false).unwrap();
        let UdpDrainReceipt {
            batch, submission, ..
        } = fuse(&executor, &remote, batch, |_| false).await.unwrap();
        assert!(batch.is_empty());
        assert_eq!(submission.accepted, 0);
        assert_eq!(submission.completions.len(), 1);
        assert_eq!(submission.completions[0].ticket, Some(ticket));
        assert_eq!(submission.completions[0].outcome, UdpOutcome::Cutoff);
        let mut bytes = [0; 32];
        let (length, sender) =
            tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut bytes))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(sender, source);
        assert_eq!(bytes.get(..length), Some(b"protected".as_slice()));
        let (batch, ticket) = stage(
            Box::new(UdpTxBatch::preallocated()),
            source,
            destination,
            Instant::now(),
            true,
        )
        .unwrap();
        let (prepared, mut pending) = remote.prepare(batch, |permit| permit == 7).ok().unwrap();
        let ports = RunnablePorts::new(NonZeroUsize::new(2).unwrap());
        let (queued, enqueued) = oneshot::channel();
        let (local_write, next) = oneshot::channel();
        let mut origin = executor
            .runnable_registrar()
            .try_register_on(
                1,
                MovingProducer {
                    write: Some(prepared),
                    queued: Some(queued),
                    next,
                    ports: ports.clone(),
                },
            )
            .unwrap();
        origin.wait_started().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), enqueued)
            .await
            .unwrap()
            .unwrap();
        let migration = executor.migration_handle().unwrap();
        let mut moved = migration.try_move_service(origin.id(), 0).unwrap();
        tokio::time::timeout(Duration::from_millis(500), async {
            while ports.register(NonZeroUsize::MIN).is_ok() {
                assert!(!moved.try_complete().unwrap());
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            pending.receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let (blocked, blocked_ticket) = stage(
            Box::new(UdpTxBatch::preallocated()),
            source,
            destination,
            Instant::now(),
            false,
        )
        .unwrap();
        let (blocked, mut next) = remote.prepare(blocked, |permit| permit == 7).ok().unwrap();
        let (notify, waiting) = oneshot::channel();
        let mut second = executor
            .runnable_registrar()
            .try_register_on(1, Producer(blocked, 1, Some(notify)))
            .unwrap()
            .into_join();
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            next.try_receive(),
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
        tokio::time::timeout(Duration::from_secs(1), second.wait())
            .await
            .unwrap()
            .unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(1), next)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent.submission.accepted, 1);
        let completed = sent.submission.completions.first().unwrap();
        assert_eq!(completed.ticket, Some(blocked_ticket));
        assert_eq!(completed.outcome, UdpOutcome::Submitted);
        let (length, sender) =
            tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut bytes))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(sender, source);
        assert_eq!(bytes.get(..length), Some(b"protected".as_slice()));
        assert!(matches!(
            pending.try_receive(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(!moved.try_complete().unwrap());
        let observer = pending.observer();
        assert!(!observer.is_settled() && !observer.is_lost());
        observer.request_cutoff();
        tokio::time::timeout(
            Duration::from_secs(1),
            std::future::poll_fn(|cx| observer.poll_disposition(cx)),
        )
        .await
        .unwrap();
        assert!(observer.is_settled() && !observer.is_lost());
        tokio::time::timeout(Duration::from_secs(1), moved.wait())
            .await
            .unwrap()
            .unwrap();
        let drained = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(drained.binding, socket.binding());
        assert!(drained.via_lane);
        assert_eq!(drained.submission.accepted, 0);
        let dropped = drained.submission.completions.first().unwrap();
        assert_eq!(dropped.ticket, Some(ticket));
        assert_eq!(dropped.permit, Some(7));
        assert_eq!(dropped.outcome, UdpOutcome::Cutoff);
        assert!(drained.batch.is_empty());
        assert_eq!(
            peer.try_recv_from(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let (batch, local_ticket) =
            stage(drained.batch, source, destination, Instant::now(), false).unwrap();
        let (turn, receipt) = remote.prepare(batch, |permit| permit == 7).ok().unwrap();
        assert!(local_write.send(turn).is_ok());
        let direct = tokio::time::timeout(Duration::from_secs(1), receipt)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(direct.binding, socket.binding());
        assert!(!direct.via_lane);
        assert_eq!(direct.submission.accepted, 1);
        assert!(matches!(direct.submission.completions.as_slice(), [done]
            if done.ticket == Some(local_ticket) && done.outcome == UdpOutcome::Submitted));
        let (length, sender) =
            tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut bytes))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(sender, source);
        assert_eq!(bytes.get(..length), Some(b"protected".as_slice()));
        origin.into_join().join().await.unwrap();

        let (batch, rejected) =
            stage(direct.batch, source, destination, Instant::now(), false).unwrap();
        let (prepared, pending) = remote.prepare(batch, |permit| permit == 8).ok().unwrap();
        let _last = executor
            .runnable_registrar()
            .try_register_on(1, Producer(prepared, 1, None))
            .unwrap()
            .into_join();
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

        executor.finish().await.unwrap();
    }
}
