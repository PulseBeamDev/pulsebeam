//! Low-priority passive ICE-TCP I/O. Only owned messages cross into shards.

#[cfg(test)]
mod tests;

use crate::{
    entity::ConnectionId, ice_aliases::IceAliases, participant::batcher::Handoff,
    route::NodeTransportAddress,
};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net::{
        ReceiveTime,
        tcp::{self, TcpListener, TcpStream, WriteCompletion, WriteFrame},
    },
    role::{self, IdleRole},
    sync::{self, CancellationToken, Semaphore, mpsc, oneshot},
    task::{self, JoinSet},
    time,
};
use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

/// Finite resource limits for the optional passive fallback.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Sockets holding an active flow permit, independent of the node's admitted connections.
    pub max_connections: usize,
    /// Accepted sockets awaiting promotion to an active flow.
    pub max_pending: usize,
    /// Live sockets from one IP across both phases, excluding queued terminal notices.
    pub max_per_ip: usize,
    pub max_frame_bytes: usize,
    pub inbox_capacity: usize,
    pub outbound_capacity: usize,
    pub first_stun_timeout: Duration,
    pub stalled_io_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 256,
            max_pending: 64,
            max_per_ip: 16,
            max_frame_bytes: 1500,
            inbox_capacity: 32,
            outbound_capacity: 32,
            first_stun_timeout: Duration::from_secs(2),
            stalled_io_timeout: Duration::from_secs(2),
        }
    }
}

impl Limits {
    fn task_capacity(&self) -> Option<usize> {
        self.max_connections
            .checked_add(self.max_pending)
            .filter(|tasks| *tasks <= Semaphore::MAX_PERMITS)
    }

    pub(crate) fn validate(&self, shards: usize) -> io::Result<()> {
        let invalid = self.max_connections == 0
            || self.max_pending == 0
            || self.max_per_ip == 0
            || self.max_frame_bytes < 20
            || self.max_frame_bytes > usize::from(u16::MAX)
            || self.inbox_capacity == 0
            || self.outbound_capacity == 0
            || self.first_stun_timeout.is_zero()
            || self.stalled_io_timeout.is_zero();
        let bounds = self
            .task_capacity()
            .and_then(|_| self.outbound_capacity.checked_mul(self.max_connections))
            .and_then(|outbound| {
                self.inbox_capacity
                    .checked_mul(shards)?
                    .checked_add(outbound)
            })
            .and_then(|frames| frames.checked_mul(self.max_frame_bytes));
        if invalid
            || bounds.is_none()
            || self.max_pending > Semaphore::MAX_PERMITS
            || self.inbox_capacity > Semaphore::MAX_PERMITS
            || self.outbound_capacity > Semaphore::MAX_PERMITS
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid ICE-TCP resource limits",
            ));
        }
        Ok(())
    }
}

struct AdmissionPermit {
    _permit: sync::OwnedSemaphorePermit,
    gauge: metrics::Gauge,
}

impl AdmissionPermit {
    fn new(permit: sync::OwnedSemaphorePermit, metric: &'static str) -> Self {
        let gauge = metrics::gauge!(metric);
        gauge.increment(1.0);
        Self {
            _permit: permit,
            gauge,
        }
    }
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        self.gauge.decrement(1.0);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct TcpFlowId(u64);

#[allow(
    clippy::disallowed_types,
    reason = "process-wide flow generation is touched only on TCP admission, never on a packet path"
)]
fn next_flow_id() -> Option<TcpFlowId> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .ok()
        .map(TcpFlowId)
}

fn canonical(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_some() => {
            SocketAddr::new(v6.ip().to_canonical(), v6.port())
        }
        address => address,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FlowRoute {
    pub address: NodeTransportAddress,
    pub connection: Option<ConnectionId>,
    pub id: TcpFlowId,
    pub local: SocketAddr,
    pub remote: SocketAddr,
}

#[derive(Debug)]
pub(crate) struct TcpFlow {
    pub route: FlowRoute,
    outbound: mpsc::Sender<WriteFrame<Handoff>>,
    cancel: CancellationToken,
    retired: CancellationToken,
    max_frame_bytes: usize,
}

pub(crate) struct PreparedTcpWrite {
    pub(crate) route: FlowRoute,
    pub(crate) ticket: Handoff,
    frame: WriteFrame<Handoff>,
    outbound: mpsc::Sender<WriteFrame<Handoff>>,
    retirement: WriterRetirement,
}

impl PreparedTcpWrite {
    pub(crate) fn submit(self) -> Option<WriterRetirement> {
        submit_frame(&self.outbound, &self.retirement.cancel, self.frame).then_some(self.retirement)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WriterRetirement {
    cancel: CancellationToken,
    retired: CancellationToken,
}

impl WriterRetirement {
    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired.is_cancelled()
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> (Self, CancellationToken) {
        let retired = CancellationToken::new();
        (
            Self {
                cancel: CancellationToken::new(),
                retired: retired.clone(),
            },
            retired,
        )
    }
}

/// Holds the registered waiter even when the shard drops its readiness future
/// after a single poll. Each retirement gate follows its first live writer.
#[derive(Default)]
pub(crate) struct WriterRetirementWake(Option<Pin<Box<dyn Future<Output = ()> + Send>>>);

impl WriterRetirementWake {
    pub(crate) fn poll(
        &mut self,
        cx: &mut Context<'_>,
        writer: Option<&WriterRetirement>,
    ) -> Poll<()> {
        let Some(writer) = writer else {
            self.0 = None;
            return Poll::Ready(());
        };
        let wait = self
            .0
            .get_or_insert_with(|| Box::pin(writer.retired.clone().cancelled_owned()));
        let result = wait.as_mut().poll(cx);
        if result.is_ready() {
            self.0 = None;
        }
        result
    }
}

impl TcpFlow {
    pub(crate) fn retirement(&self) -> WriterRetirement {
        WriterRetirement {
            cancel: self.cancel.clone(),
            retired: self.retired.clone(),
        }
    }
    pub(crate) fn is_open(&self) -> bool {
        !self.cancel.is_cancelled() && !self.outbound.is_closed()
    }

    #[cfg(test)]
    pub(crate) fn try_send(&self, packet: &[u8]) -> bool {
        self.try_send_frame(packet, None)
    }

    pub(crate) fn prepare_write(&self, packet: &[u8], ticket: Handoff) -> Option<PreparedTcpWrite> {
        if ticket.destination != self.route.address || !self.is_open() {
            return None;
        }
        if packet.len() > self.max_frame_bytes {
            self.cancel.cancel();
            metrics::counter!("ice_tcp_egress_close", "reason" => "frame_too_large").increment(1);
            return None;
        }
        Some(PreparedTcpWrite {
            route: self.route,
            ticket,
            frame: WriteFrame::new(packet.to_vec(), Some(ticket)),
            outbound: self.outbound.clone(),
            retirement: self.retirement(),
        })
    }

    pub(crate) fn try_send_frame(&self, packet: &[u8], ticket: Option<Handoff>) -> bool {
        if packet.len() > self.max_frame_bytes {
            self.cancel.cancel();
            metrics::counter!("ice_tcp_egress_close", "reason" => "frame_too_large").increment(1);
            return false;
        }
        submit_frame(
            &self.outbound,
            &self.cancel,
            WriteFrame::new(packet.to_vec(), ticket),
        )
    }
}

fn submit_frame(
    outbound: &mpsc::Sender<WriteFrame<Handoff>>,
    cancel: &CancellationToken,
    frame: WriteFrame<Handoff>,
) -> bool {
    if cancel.is_cancelled() || outbound.try_send(frame).is_err() {
        cancel.cancel();
        metrics::counter!("ice_tcp_egress_close", "reason" => "full_or_closed").increment(1);
        return false;
    }
    true
}

impl Drop for TcpFlow {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
pub(crate) fn fixture(
    address: NodeTransportAddress,
    local: SocketAddr,
    remote: SocketAddr,
    capacity: usize,
) -> (TcpFlow, mpsc::Receiver<WriteFrame<Handoff>>) {
    let (outbound, receiver) = mpsc::channel(capacity);
    (
        TcpFlow {
            route: FlowRoute {
                address,
                connection: None,
                id: next_flow_id().unwrap(),
                local,
                remote,
            },
            outbound,
            cancel: CancellationToken::new(),
            retired: CancellationToken::new(),
            max_frame_bytes: usize::from(u16::MAX),
        },
        receiver,
    )
}

pub(crate) struct TcpPacket {
    pub route: FlowRoute,
    pub packet: Vec<u8>,
    pub received_at: ReceiveTime,
    // The quota follows the allocation through inbox and deferred RTC input.
    _slot: sync::OwnedSemaphorePermit,
}

#[cfg(test)]
impl TcpPacket {
    pub(crate) fn fixture(route: FlowRoute, packet: &[u8]) -> Self {
        let (sender, _) = inbox(1, usize::from(u16::MAX)).unwrap();
        sender.packet(route, packet, ReceiveTime::now()).unwrap()
    }
}

pub(crate) enum TcpIngress {
    Adopt {
        flow: TcpFlow,
        first_stun: TcpPacket,
        reply: oneshot::Sender<bool>,
    },
    Frame(TcpPacket),
    WriteCompleted {
        route: FlowRoute,
        completion: WriteCompletion<Handoff>,
    },
    Closed {
        route: FlowRoute,
        completions: Vec<WriteCompletion<Handoff>>,
    },
}

impl TcpIngress {
    pub(crate) fn route(&self) -> FlowRoute {
        match self {
            Self::Adopt { flow, .. } => flow.route,
            Self::Frame(packet) => packet.route,
            Self::WriteCompleted { route, .. } | Self::Closed { route, .. } => *route,
        }
    }
}

struct TerminalFlow {
    route: FlowRoute,
    sender: InboxSender,
    completions: Vec<WriteCompletion<Handoff>>,
}

#[derive(Clone)]
pub(crate) struct InboxSender {
    channel: mailbox::Sender<TcpIngress>,
    #[allow(
        clippy::disallowed_types,
        reason = "TCP-only frame quota spans the I/O executor and owning shard; UDP never touches it"
    )]
    frames: std::sync::Arc<Semaphore>,
}

impl InboxSender {
    #[allow(
        clippy::disallowed_types,
        reason = "the owned TCP-only quota permit moves with each frame until RTC consumes or drops it"
    )]
    fn packet(
        &self,
        route: FlowRoute,
        packet: &[u8],
        received_at: ReceiveTime,
    ) -> io::Result<TcpPacket> {
        let slot = self
            .frames
            .clone()
            .try_acquire_owned()
            .map_err(|_| io::Error::other("ICE-TCP ingress frame quota full"))?;
        Ok(TcpPacket {
            route,
            packet: packet.to_vec(),
            received_at,
            _slot: slot,
        })
    }
}

pub(crate) struct Inbox {
    pub receiver: mailbox::Receiver<TcpIngress>,
    pub max_frame_bytes: usize,
}

#[allow(
    clippy::disallowed_types,
    reason = "create the TCP-only frame quota once per enabled shard at startup"
)]
pub(crate) fn inbox(capacity: usize, max_frame_bytes: usize) -> io::Result<(InboxSender, Inbox)> {
    let slots = core::num::NonZeroUsize::new(capacity).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "zero ICE-TCP inbox capacity")
    })?;
    let (channel, receiver) = mailbox::bounded(slots);
    Ok((
        InboxSender {
            channel,
            frames: std::sync::Arc::new(Semaphore::new(capacity)),
        },
        Inbox {
            receiver,
            max_frame_bytes,
        },
    ))
}

#[derive(Clone)]
pub(crate) struct Routing {
    pub cluster_id: u16,
    pub node_id: u16,
    pub shard_count: usize,
    pub aliases: Option<IceAliases>,
}

impl Routing {
    fn candidate(&self, packet: &[u8]) -> Option<(NodeTransportAddress, Option<ConnectionId>)> {
        let (address, connection) = if let Some(aliases) = &self.aliases {
            let target = aliases
                .resolve(self.cluster_id, self.node_id, packet)
                .ok()??;
            (target.address, Some(target.connection))
        } else {
            #[cfg(test)]
            {
                let bytes = pulsebeam_steer::stun::server_ufrag(packet)?;
                let ufrag = pulsebeam_steer::IceUfrag::decode_ascii(bytes)?;
                if ufrag.cluster_id() != self.cluster_id || ufrag.node_id() != self.node_id {
                    return None;
                }
                (
                    NodeTransportAddress::new(
                        crate::route::TransportRoute::from_raw(ufrag.token().get()),
                        ufrag.epoch(),
                    ),
                    None,
                )
            }
            #[cfg(not(test))]
            return None;
        };
        (address.shard().index() < self.shard_count).then_some((address, connection))
    }
}

pub(crate) struct Service {
    role: IdleRole,
}

impl Service {
    #[allow(
        clippy::too_many_arguments,
        reason = "startup transfers distinct immutable configuration and channel endpoints once"
    )]
    pub(crate) async fn start(
        bind: SocketAddr,
        advertised: Vec<SocketAddr>,
        routing: Routing,
        limits: Limits,
        inboxes: Vec<InboxSender>,
        spare_core: Option<usize>,
        shutdown: CancellationToken,
    ) -> io::Result<(Self, SocketAddr)> {
        limits.validate(routing.shard_count)?;
        let stop = shutdown.clone();
        let (role, bound) =
            IdleRole::start("pb-ice-tcp", spare_core, shutdown, move || async move {
                let listener = tcp::bind(bind).await?;
                let bound = listener.local_addr()?;
                Ok((
                    bound,
                    accept_loop(listener, advertised, routing, limits, inboxes, stop),
                ))
            })
            .await?;
        Ok((Self { role }, bound))
    }

    pub(crate) async fn finish(self) -> io::Result<()> {
        self.role.finish().await
    }
}

fn observe_cpu(previous: &mut u64) {
    let next = role::thread_cpu_nanos();
    metrics::counter!("ice_tcp_thread_cpu_ns").increment(next.saturating_sub(*previous));
    *previous = next;
}

#[allow(
    clippy::disallowed_types,
    reason = "semaphores are confined to the low-priority TCP executor and cloned at admission, not on UDP/shard packet paths"
)]
async fn accept_loop(
    listener: TcpListener,
    advertised: Vec<SocketAddr>,
    routing: Routing,
    limits: Limits,
    inboxes: Vec<InboxSender>,
    shutdown: CancellationToken,
) {
    use std::sync::Arc;
    // Service startup validates these exact bounds before spawning the acceptor.
    let Some(task_capacity) = limits.task_capacity() else {
        pulsebeam_runtime::fatal!("ICE-TCP acceptor started without valid task capacity");
    };
    let tasks = Arc::new(Semaphore::new(task_capacity));
    let pending = Arc::new(Semaphore::new(limits.max_pending));
    let active = Arc::new(Semaphore::new(limits.max_connections));
    let (done_tx, mut done_rx) = mpsc::channel::<IpAddr>(task_capacity);
    let mut ips = HashMap::<IpAddr, usize>::new();
    let mut connections = JoinSet::new();
    let mut cpu_due = time::interval(Duration::from_secs(1));
    cpu_due.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut cpu_sample = role::thread_cpu_nanos();
    loop {
        pulsebeam_runtime::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = cpu_due.tick() => observe_cpu(&mut cpu_sample),
            Some(ip) = done_rx.recv() => {
                if let Some(count) = ips.get_mut(&ip) {
                    *count = count.saturating_sub(1);
                    if *count == 0 { ips.remove(&ip); }
                }
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result { tracing::error!(?error, "ICE-TCP connection task failed"); }
            }
            accepted = listener.accept() => {
                let Ok((stream, remote)) = accepted else {
                    metrics::counter!("ice_tcp_rejected", "reason" => "accept_error").increment(1);
                    task::yield_now().await;
                    continue;
                };
                let remote = canonical(remote);
                let ip = remote.ip();
                let permits = tasks.clone().try_acquire_owned().ok()
                    .zip(pending.clone().try_acquire_owned().ok());
                let Some((task_permit, pending_permit)) = permits.filter(|_| ips.get(&ip).copied().unwrap_or(0) < limits.max_per_ip) else {
                    metrics::counter!("ice_tcp_rejected", "reason" => "admission").increment(1);
                    continue;
                };
                let Some(id) = next_flow_id() else { continue; };
                let pending_permit = AdmissionPermit::new(pending_permit, "ice_tcp_pending");
                let count = ips.entry(ip).or_default();
                *count = count.saturating_add(1);
                let active = active.clone();
                let done = done_tx.clone();
                let limits = limits.clone();
                let inboxes = inboxes.clone();
                let advertised = advertised.clone();
                let routing = routing.clone();
                let stop = shutdown.clone();
                connections.spawn(async move {
                    let mut terminal = None;
                    // This scope releases all I/O and socket admission before waiting for the terminal inbox slot.
                    {
                        let _pending = pending_permit;
                        if let Err(error) = flow(stream, remote, id, &advertised, routing, &limits, &inboxes, active, _pending, &stop, &mut terminal).await {
                            metrics::counter!("ice_tcp_flow_close", "reason" => "io_or_policy").increment(1);
                            tracing::debug!(?error, %remote, "ICE-TCP flow closed");
                        }
                    }
                    let _ = done.try_send(ip);
                    if let Some(TerminalFlow { route, sender, completions }) = terminal {
                        pulsebeam_runtime::select! {
                            biased;
                            _ = stop.cancelled() => {},
                            _ = sender.channel.send(TcpIngress::Closed { route, completions }) => {},
                        }
                    }
                    // Keep the task slot while Closed waits, bounding terminal notices even when sockets release admission.
                    drop(task_permit);
                });
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    observe_cpu(&mut cpu_sample);
}

#[allow(
    clippy::too_many_arguments,
    clippy::disallowed_types,
    reason = "one connection task owns its configuration, I/O and admission; the active semaphore stays on the TCP executor"
)]
async fn flow(
    stream: TcpStream,
    remote: SocketAddr,
    id: TcpFlowId,
    advertised: &[SocketAddr],
    routing: Routing,
    limits: &Limits,
    inboxes: &[InboxSender],
    active: std::sync::Arc<Semaphore>,
    pending: AdmissionPermit,
    shutdown: &CancellationToken,
    terminal: &mut Option<TerminalFlow>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let socket_local = canonical(stream.local_addr()?);
    let local = advertised
        .iter()
        .copied()
        .find(|addr| addr.is_ipv4() == remote.ip().to_canonical().is_ipv4())
        .unwrap_or(socket_local);
    let retired = CancellationToken::new();
    // Declared before either socket half so abort also closes I/O before signalling.
    let _retirement = retired.clone().drop_guard();
    let (mut reader, writer) = tcp::split(stream, limits.max_frame_bytes)?;
    let cancel = shutdown.child_token();
    let handshake = async {
        let mut nulls = 0usize;
        let first = loop {
            let packet = reader.recv().await?.ok_or(io::ErrorKind::UnexpectedEof)?;
            if !packet.is_empty() {
                break packet;
            }
            nulls = nulls.saturating_add(1);
            if nulls > 8 {
                return Err(io::Error::other("too many pre-auth null frames"));
            }
        };
        let received_at = ReceiveTime::now();
        let (address, connection) = routing
            .candidate(&first)
            .ok_or_else(|| io::Error::other("invalid first STUN route candidate"))?;
        let active = AdmissionPermit::new(
            active
                .try_acquire_owned()
                .map_err(|_| io::Error::other("ICE-TCP active limit"))?,
            "ice_tcp_active",
        );
        drop(pending);
        let sender = inboxes
            .get(address.shard().index())
            .ok_or(io::ErrorKind::InvalidInput)?
            .clone();
        let route = FlowRoute {
            address,
            connection,
            id,
            local,
            remote,
        };
        let (outbound, outgoing) = mpsc::channel(limits.outbound_capacity);
        let (reply, adopted) = oneshot::channel();
        let handle = TcpFlow {
            route,
            outbound,
            cancel: cancel.clone(),
            retired: retired.clone(),
            max_frame_bytes: limits.max_frame_bytes,
        };
        let first_stun = sender.packet(route, &first, received_at)?;
        sender
            .channel
            .try_send(TcpIngress::Adopt {
                flow: handle,
                first_stun,
                reply,
            })
            .map_err(|_| io::Error::other("ICE-TCP adoption inbox full or closed"))?;
        *terminal = Some(TerminalFlow {
            route,
            sender: sender.clone(),
            completions: Vec::new(),
        });
        if !adopted.await.unwrap_or(false) {
            return Err(io::Error::other("ICE-TCP adoption rejected"));
        }
        Ok((route, sender, outgoing, active))
    };
    let adopted = pulsebeam_runtime::select! {
        biased;
        _ = shutdown.cancelled() => return Ok(()),
        result = time::timeout(limits.first_stun_timeout, handshake) => result??,
    };
    let (route, sender, outgoing, _active) = adopted;
    let writer_inbox = sender.clone();
    let read = async move {
        let mut nulls = 0usize;
        loop {
            let packet = match time::timeout(limits.stalled_io_timeout, reader.recv()).await {
                Ok(result) => result?,
                Err(_) if !reader.is_partial() => continue,
                Err(error) => return Err(io::Error::other(error)),
            };
            let Some(packet) = packet else {
                return Ok::<(), io::Error>(());
            };
            if packet.is_empty() {
                nulls = nulls.saturating_add(1);
                if nulls > 8 {
                    return Err(io::Error::other("too many null frames"));
                }
                continue;
            }
            nulls = 0;
            let packet = sender.packet(route, &packet, ReceiveTime::now());
            if packet
                .and_then(|packet| {
                    sender
                        .channel
                        .try_send(TcpIngress::Frame(packet))
                        .map_err(|_| io::Error::other("ICE-TCP ingress full or closed"))
                })
                .is_err()
            {
                metrics::counter!("ice_tcp_ingress_close", "reason" => "full_or_closed")
                    .increment(1);
                return Err(io::Error::other("ICE-TCP ingress full or closed"));
            }
        }
    };
    let exit = tcp::drive_writer(
        writer,
        outgoing,
        read,
        &cancel,
        limits.stalled_io_timeout,
        async |writer: &mut tcp::Writer, packet| writer.send(packet).await,
        |completion| {
            writer_inbox
                .channel
                .try_send(TcpIngress::WriteCompleted { route, completion })
                .is_ok()
        },
    )
    .await;
    if let Some(terminal) = terminal.as_mut() {
        terminal.completions = exit.completions;
    }
    if exit
        .result
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut)
    {
        metrics::counter!("ice_tcp_stalled_write_close").increment(1);
    }
    exit.result
}
