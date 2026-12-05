use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, Sleep},
};

use super::{
    PortProducer, PortTicket, RunnablePorts, managed::Transferable, migration_ownership::MoveStamp,
};

#[cfg(test)]
mod tests;

/// A bounded, independently owned driver. Accepted inputs and unfinished work
/// belong to the runnable, not to the worker that happens to poll it.
pub trait RunnableService: Unpin + Send + 'static {
    fn resident_ports(&self) -> Option<RunnablePorts> {
        None
    }

    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Runtime-managed readiness. Only the logical deadline survives a worker move;
/// the timer registration is rebuilt by the destination when it polls.
#[derive(Default)]
pub struct RunnableIo {
    protocol_deadline: Deadline,
    udp_deadline: Deadline,
    runnable_since: Option<Instant>,
    scheduling_wait: Duration,
    ports: Option<RunnablePorts>,
    udp_writer: Option<PortProducer>,
}

#[derive(Default)]
struct Deadline {
    timer: Option<Pin<Box<Sleep>>>,
    deadline: Option<Instant>,
}

impl Deadline {
    fn poll(&mut self, cx: &mut Context<'_>, deadline: Option<Instant>) -> Poll<()> {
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
}

impl RunnableIo {
    /// Publish the runnable's registration handle. The first call establishes
    /// the maximum number of producer lifetimes, including withdrawn producers
    /// with unsettled tickets.
    pub fn ports(&mut self, capacity: NonZeroUsize) -> RunnablePorts {
        self.ports
            .get_or_insert_with(|| RunnablePorts::new(capacity))
            .clone()
    }

    pub(super) fn admit_udp_write(&mut self) -> io::Result<PortTicket> {
        const RESIDENT_PORTS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
        if let Some(writer) = &mut self.udp_writer {
            return writer.admit();
        }
        // An output owner offers the next image only after its current
        // one settles. The physical lane, not the owner, holds this ticket.
        let mut writer = self.ports(RESIDENT_PORTS).register(NonZeroUsize::MIN)?;
        let ticket = writer.admit()?;
        self.udp_writer = Some(writer);
        Ok(ticket)
    }

    pub fn poll_deadline(&mut self, cx: &mut Context<'_>, deadline: Option<Instant>) -> Poll<()> {
        self.protocol_deadline.poll(cx, deadline)
    }

    pub(super) fn poll_udp_deadline(
        &mut self,
        cx: &mut Context<'_>,
        deadline: Option<Instant>,
    ) -> Poll<()> {
        self.udp_deadline.poll(cx, deadline)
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
        self.protocol_deadline.timer = None;
        self.udp_deadline.timer = None;
    }

    pub(super) fn scheduling_wait(&self) -> Duration {
        self.scheduling_wait
    }
}

impl Drop for RunnableIo {
    fn drop(&mut self) {
        if let Some(ports) = &self.ports {
            ports.close();
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
#[allow(clippy::unwrap_used)]
async fn udp_timer_does_not_replace_the_protocol_timer() {
    let mut io = RunnableIo::default();
    let start = Instant::now();
    let protocol = start + Duration::from_millis(10);
    let udp = start + Duration::from_millis(20);
    tokio::time::timeout(Duration::from_millis(40), async {
        std::future::poll_fn(|cx| {
            let ready = io.poll_deadline(cx, Some(protocol));
            let _ = io.poll_udp_deadline(cx, Some(udp));
            ready
        })
        .await;
        assert!((protocol..udp).contains(&Instant::now()));
        io.detach();
        std::future::poll_fn(|cx| {
            let ready = io.poll_udp_deadline(cx, Some(udp));
            let _ = io.poll_deadline(cx, None);
            ready
        })
        .await;
        assert!(Instant::now() >= udp);
    })
    .await
    .unwrap();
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

#[derive(Debug)]
pub enum RunnableRetirement {
    /// The owner and its receive lanes were dropped, even if execution failed.
    Joined(io::Result<()>),
    /// The executor did not acknowledge retirement.
    Lost,
}

/// Routes joined retirement to the logical owner without scanning idle joins.
/// Tags are assigned by the caller and must identify exact incarnations.
pub struct RunnableJoins<K> {
    joins: FuturesUnordered<TaggedJoin<K>>,
    ready: Option<(K, RunnableRetirement)>,
}

impl<K> Default for RunnableJoins<K> {
    fn default() -> Self {
        Self {
            joins: FuturesUnordered::new(),
            ready: None,
        }
    }
}

impl<K: Copy + Unpin> RunnableJoins<K> {
    pub fn track(&mut self, key: K, join: RunnableJoin) {
        self.joins.push(TaggedJoin { key, join });
    }

    /// Wait without consuming the acknowledged owner. Empty sets stay pending.
    pub async fn readable(&mut self) {
        if self.ready.is_none() {
            self.ready = self.joins.next().await;
            if self.ready.is_none() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub fn try_recv(&mut self) -> Option<(K, RunnableRetirement)> {
        self.ready
            .take()
            .or_else(|| self.joins.next().now_or_never().flatten())
    }
}

struct TaggedJoin<K> {
    key: K,
    join: RunnableJoin,
}

impl<K: Copy + Unpin> Future for TaggedJoin<K> {
    type Output = (K, RunnableRetirement);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = std::task::ready!(Pin::new(&mut self.join.0).poll(cx));
        Poll::Ready((
            self.key,
            match result {
                Ok(exit) => RunnableRetirement::Joined(exit),
                Err(_) => RunnableRetirement::Lost,
            },
        ))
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
    busy: Duration,
    completed: Option<oneshot::Sender<io::Result<()>>>,
}

impl<R: RunnableService> RunnableTask<R> {
    pub(super) fn new(service: R) -> (Self, RunnableJoin) {
        let (completed, joined) = oneshot::channel();
        let io = RunnableIo {
            ports: service.resident_ports(),
            protocol_deadline: Deadline::default(),
            udp_deadline: Deadline::default(),
            runnable_since: None,
            scheduling_wait: Duration::ZERO,
            udp_writer: None,
        };
        (
            Self {
                service,
                io,
                busy: Duration::ZERO,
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
    #[cfg(feature = "sim")]
    fn service_type(&self) -> &'static str {
        std::any::type_name::<R>()
    }

    fn take_completion(self: Pin<&mut Self>) -> Option<oneshot::Sender<io::Result<()>>> {
        self.get_mut().completed.take()
    }

    fn poll_move(self: Pin<&mut Self>, stamp: MoveStamp, cx: &Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .io
            .ports
            .as_ref()
            .map_or(Poll::Ready(Ok(())), |ports| ports.poll_freeze(stamp, cx))
    }

    fn abort_move(self: Pin<&mut Self>, stamp: MoveStamp) -> io::Result<()> {
        let this = self.get_mut();
        if let Some(ports) = &this.io.ports {
            ports.abort(stamp)?;
        }
        Ok(())
    }

    fn detach(self: Pin<&mut Self>) -> io::Result<()> {
        self.get_mut().io.detach();
        Ok(())
    }

    fn attach(self: Pin<&mut Self>) -> io::Result<()> {
        Ok(())
    }

    fn resume_move(self: Pin<&mut Self>, stamp: MoveStamp) -> io::Result<()> {
        if let Some(ports) = &self.get_mut().io.ports {
            ports.resume(stamp)?;
        }
        Ok(())
    }

    fn record_busy(self: Pin<&mut Self>, elapsed: Duration) {
        let busy = &mut self.get_mut().busy;
        *busy = busy.saturating_add(elapsed);
    }

    fn busy(&self) -> Duration {
        self.busy
    }

    fn scheduling_wait(&self) -> Duration {
        self.io.scheduling_wait()
    }
}
