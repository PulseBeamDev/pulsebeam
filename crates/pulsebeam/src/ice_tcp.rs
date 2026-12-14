//! Low-priority passive ICE-TCP I/O. Only owned messages cross into shards.

#[cfg(test)]
mod tests;

use crate::{
    control::ufrag::IceUfrag, route::NodeTransportAddress, shard::demux::extract_stun_server_ufrag,
};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net::{
        ReceiveTime,
        tcp::{self, TcpListener, TcpStream},
    },
    role::{self, IdleRole},
    sync::{self, CancellationToken, Semaphore, mpsc, oneshot},
    task::{self, JoinSet},
    time,
};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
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
    pub id: TcpFlowId,
    pub local: SocketAddr,
    pub remote: SocketAddr,
}

#[derive(Debug)]
pub(crate) struct TcpFlow {
    pub route: FlowRoute,
    outbound: mpsc::Sender<TcpWrite>,
    drained: Option<oneshot::Receiver<()>>,
    cancel: CancellationToken,
    max_frame_bytes: usize,
}

pub(crate) struct SubmittedWrite {
    pub flow: TcpFlowId,
    pub completion: oneshot::Receiver<()>,
    pub grant: Option<crate::route::fabric::subscriber::Subscriber>,
}

#[derive(Debug)]
pub(crate) struct TcpWrite {
    pub payload: Vec<u8>,
    done: Option<oneshot::Sender<()>>,
    expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
    direct: Option<crate::fabric::WritePermit>,
}

impl TcpFlow {
    pub(crate) fn take_drain(&mut self) -> Option<oneshot::Receiver<()>> {
        self.drained.take()
    }

    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub(crate) fn is_open(&self) -> bool {
        !self.cancel.is_cancelled() && !self.outbound.is_closed()
    }

    pub(crate) fn try_send(&self, packet: Vec<u8>) -> bool {
        self.enqueue(packet, None, None, None)
    }

    pub(crate) fn try_send_tracked(
        &self,
        packet: Vec<u8>,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        direct: Option<crate::fabric::WritePermit>,
    ) -> Option<oneshot::Receiver<()>> {
        let (done, receipt) = oneshot::channel();
        self.enqueue(packet, Some(done), expiry, direct)
            .then_some(receipt)
    }

    fn enqueue(
        &self,
        packet: Vec<u8>,
        done: Option<oneshot::Sender<()>>,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        direct: Option<crate::fabric::WritePermit>,
    ) -> bool {
        if packet.len() > self.max_frame_bytes
            || self.cancel.is_cancelled()
            || self
                .outbound
                .try_send(TcpWrite {
                    payload: packet,
                    done,
                    expiry,
                    direct,
                })
                .is_err()
        {
            self.cancel.cancel();
            metrics::counter!("ice_tcp_egress_close", "reason" => "full_or_closed").increment(1);
            return false;
        }
        true
    }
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
) -> (TcpFlow, mpsc::Receiver<TcpWrite>) {
    let (outbound, receiver) = mpsc::channel(capacity);
    (
        TcpFlow {
            route: FlowRoute {
                address,
                id: next_flow_id().unwrap(),
                local,
                remote,
            },
            outbound,
            drained: None,
            cancel: CancellationToken::new(),
            max_frame_bytes: usize::from(u16::MAX),
        },
        receiver,
    )
}

#[cfg(test)]
pub(crate) fn fixture_with_drain(
    address: NodeTransportAddress,
    local: SocketAddr,
    remote: SocketAddr,
) -> (TcpFlow, mpsc::Receiver<TcpWrite>, oneshot::Sender<()>) {
    let (mut flow, outgoing) = fixture(address, local, remote, 1);
    let (done, drained) = oneshot::channel();
    flow.drained = Some(drained);
    (flow, outgoing, done)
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
        flow: Box<TcpFlow>,
        first_stun: TcpPacket,
        reply: oneshot::Sender<bool>,
    },
    Frame(TcpPacket),
    Closed {
        route: FlowRoute,
    },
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

#[derive(Clone, Copy)]
pub(crate) struct Routing {
    pub cluster_id: u16,
    pub node_id: u16,
    pub shard_count: usize,
}

impl Routing {
    fn hint(&self, packet: &[u8]) -> Option<NodeTransportAddress> {
        let raw = extract_stun_server_ufrag(packet)?;
        let hint = IceUfrag::decode(&raw)?;
        let address = hint.node_address();
        (hint.cluster_id == self.cluster_id
            && hint.node_id == self.node_id
            && address.shard().index() < self.shard_count)
            .then_some(address)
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
                    if let Some((route, sender, drained)) = terminal {
                        let _ = drained.send(());
                        pulsebeam_runtime::select! {
                            biased;
                            _ = stop.cancelled() => {},
                            _ = sender.channel.send(TcpIngress::Closed { route }) => {},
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
    terminal: &mut Option<(FlowRoute, InboxSender, oneshot::Sender<()>)>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let socket_local = canonical(stream.local_addr()?);
    let local = advertised
        .iter()
        .copied()
        .find(|addr| addr.is_ipv4() == remote.ip().to_canonical().is_ipv4())
        .unwrap_or(socket_local);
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
        let address = routing
            .hint(&first)
            .ok_or_else(|| io::Error::other("invalid first STUN route hint"))?;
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
            id,
            local,
            remote,
        };
        let (outbound, outgoing) = mpsc::channel(limits.outbound_capacity);
        let (reply, adopted) = oneshot::channel();
        let (drain, drained) = oneshot::channel();
        let handle = TcpFlow {
            route,
            outbound,
            drained: Some(drained),
            cancel: cancel.clone(),
            max_frame_bytes: limits.max_frame_bytes,
        };
        let first_stun = sender.packet(route, &first, received_at)?;
        sender
            .channel
            .try_send(TcpIngress::Adopt {
                flow: Box::new(handle),
                first_stun,
                reply,
            })
            .map_err(|_| io::Error::other("ICE-TCP adoption inbox full or closed"))?;
        *terminal = Some((route, sender.clone(), drain));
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
    drive_adopted(
        writer,
        outgoing,
        read,
        &cancel,
        limits.stalled_io_timeout,
        async |writer: &mut tcp::Writer, packet, check| writer.send_checked(packet, check).await,
    )
    .await
}

type WriteCheck<'a> = dyn FnMut(&mut std::task::Context<'_>) -> io::Result<()> + Send + 'a;

// The writer, in-flight send and queue are all owned by this incarnation.
// Leaving the select retires them together, rather than retrying on a new flow.
async fn drive_adopted<W>(
    mut writer: W,
    mut outgoing: mpsc::Receiver<TcpWrite>,
    read: impl Future<Output = io::Result<()>>,
    cancel: &CancellationToken,
    stalled_io_timeout: Duration,
    mut send: impl AsyncFnMut(&mut W, &[u8], &mut WriteCheck<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let write = async {
        while let Some(packet) = outgoing.recv().await {
            let TcpWrite {
                payload,
                mut done,
                expiry,
                direct,
            } = packet;
            let expired = || {
                expiry.is_some_and(|expiry| {
                    let now = ReceiveTime::now()
                        .wall
                        .duration_since(std::time::UNIX_EPOCH);
                    now.map_or(true, |now| expiry.is_expired_at(now.as_secs()))
                })
            };
            let revoked = || {
                direct
                    .as_ref()
                    .is_some_and(|authority| !authority.is_live())
            };
            if expired() || revoked() || done.as_ref().is_some_and(oneshot::Sender::is_closed) {
                continue;
            }
            let mut check = |cx: &mut std::task::Context<'_>| {
                if cancel.is_cancelled()
                    || done
                        .as_mut()
                        .is_some_and(|done| done.poll_closed(cx).is_ready())
                {
                    Err(io::ErrorKind::Interrupted.into())
                } else if expired() || revoked() {
                    Err(io::ErrorKind::PermissionDenied.into())
                } else {
                    Ok(())
                }
            };
            let write = send(&mut writer, &payload, &mut check);
            match time::timeout(stalled_io_timeout, write).await {
                Ok(result) => result?,
                Err(error) => {
                    metrics::counter!("ice_tcp_stalled_write_close").increment(1);
                    return Err(io::Error::other(error));
                }
            }
            if let Some(done) = done {
                let _ = done.send(());
            }
        }
        Ok::<(), io::Error>(())
    };
    pulsebeam_runtime::select! {
        biased;
        _ = cancel.cancelled() => Ok(()),
        result = read => result,
        result = write => result,
    }
}
