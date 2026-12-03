use super::{ReceiveTime, UdpMode};
use crate::sync::Arc;
use pulsebeam_steer::{FlowKey, FlowLookup, Verdict, steer_flow};
use pulsebeam_udp::{BindOptions, BoundUdpSocket, Mode, simulation::Readiness};

const SIM_FLOW_CAPACITY: usize = 4096;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};
use std::{
    io,
    net::{IpAddr, SocketAddr},
};
use turmoil::net::UdpSocket;

type ReuseportKey = (IpAddr, SocketAddr);

type RouteOwner = fn(&[u8], u16) -> Option<u16>;
type BootstrapOwner = dyn Fn(&[u8], u16) -> Option<u16>;

struct WrongOwnerInjection {
    source: IpAddr,
    route_owner: Option<RouteOwner>,
    applied: tokio::sync::oneshot::Sender<()>,
}

static WRONG_OWNER_ARMED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Reuseport groups already bound on this host, so a second bind to the
    /// same address joins one instead of failing.
    ///
    /// Host interface identity separates identical wildcard binds without
    /// consulting advertisement policy. Weak groups unbind between simulations.
    static REUSEPORT_GROUPS: RefCell<HashMap<ReuseportKey, Weak<ReuseportGroup>>> =
        RefCell::new(HashMap::new());
}

#[allow(
    clippy::disallowed_types,
    reason = "one-shot simulator control must cross turmoil host threads; it is not shard state"
)]
fn wrong_owner_injection_state() -> &'static Mutex<Option<WrongOwnerInjection>> {
    static STATE: OnceLock<Mutex<Option<WrongOwnerInjection>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn take_wrong_owner_injection(
    source: IpAddr,
    payload: &[u8],
    shard_count: u16,
    bootstrap_owner: impl FnOnce() -> Option<u16>,
) -> Option<(u16, tokio::sync::oneshot::Sender<()>)> {
    if !WRONG_OWNER_ARMED.load(Ordering::Acquire) {
        return None;
    }
    let mut pending = match wrong_owner_injection_state().lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    };
    let request = pending
        .as_ref()
        .filter(|request| request.source == source)?;
    let owner = match request.route_owner {
        Some(route_owner) => route_owner(payload, shard_count),
        None => bootstrap_owner(),
    }
    .filter(|owner| *owner < shard_count)?;
    let request = pending.take()?;
    WRONG_OWNER_ARMED.store(false, Ordering::Release);
    Some((owner, request.applied))
}

/// One member's queue of datagrams the group has already decided belong to it.
#[derive(Default)]
struct Inbox {
    queue: VecDeque<(Vec<u8>, SocketAddr, SocketAddr, ReceiveTime)>,
    /// Woken when `queue` goes from empty to non-empty. `notify_one` stores a
    /// permit when nobody is waiting, so a member that is between `readable`
    /// calls does not miss the wakeup.
    ready: Rc<tokio::sync::Notify>,
}

type FlowTuple = FlowKey;

/// Bounded `(src, dst) -> member index` cache modeling SO_REUSEPORT affinity.
/// Deterministic LRU eviction lets established flows survive cold-flow churn.
#[derive(Default)]
struct FlowTable {
    members: HashMap<FlowTuple, u16>,
    arrival_order: VecDeque<FlowTuple>,
}

impl FlowTable {
    fn get(&mut self, tuple: FlowTuple) -> Option<u16> {
        let member = self.members.get(&tuple).copied()?;
        self.arrival_order.retain(|known| *known != tuple);
        self.arrival_order.push_back(tuple);
        debug_assert_eq!(self.arrival_order.len(), self.members.len());
        Some(member)
    }

    /// New tuple, previously unseen. NAT rebinding produces a new tuple, which
    /// simply misses here and falls back through STUN bootstrap again — the
    /// old tuple's entry is left to age out rather than actively cleared,
    /// matching a kernel map that has no rebind signal either.
    fn insert(&mut self, tuple: FlowTuple, member: u16) {
        if self.members.insert(tuple, member).is_some() {
            self.arrival_order.retain(|known| *known != tuple);
            self.arrival_order.push_back(tuple);
            debug_assert_eq!(self.arrival_order.len(), self.members.len());
            return;
        }
        if self.arrival_order.len() >= SIM_FLOW_CAPACITY
            && let Some(oldest) = self.arrival_order.pop_front()
        {
            self.members.remove(&oldest);
        }
        self.arrival_order.push_back(tuple);
        debug_assert!(self.arrival_order.len() <= SIM_FLOW_CAPACITY);
        debug_assert_eq!(self.members.len(), self.arrival_order.len());
    }
}

/// Deterministic SO_REUSEPORT affinity with caller-owned tables and queues.
/// Unknown tuples fall back to userspace bootstrap, as on production sockets.
struct SimSteering {
    /// Indexed by shard index, not join order. A slot is `None` until that
    /// shard's socket has bound.
    inboxes: RefCell<Vec<Option<Inbox>>>,
    flow_table: RefCell<FlowTable>,
    bootstrap_owner: RefCell<Option<Box<BootstrapOwner>>>,
    /// Test-only: when set, delivery lands on a different member than the
    /// classifier selected, so the userspace defensive drop (the
    /// shard-ownership check downstream of this adapter) has something to
    /// catch. Always off outside tests; never the normal delivery path.
    wrong_owner_injection: Cell<bool>,
}

impl SimSteering {
    fn new() -> Self {
        Self {
            inboxes: RefCell::new(Vec::new()),
            flow_table: RefCell::new(FlowTable::default()),
            bootstrap_owner: RefCell::new(None),
            wrong_owner_injection: Cell::new(false),
        }
    }

    #[cfg(test)]
    fn set_wrong_owner_injection(&self, enabled: bool) {
        self.wrong_owner_injection.set(enabled);
    }

    /// Reserve `shard_index`'s inbox. Called once per socket at bind time,
    /// before any datagram can arrive for it.
    fn bind_shard(&self, shard_index: u16) -> io::Result<()> {
        let index = usize::from(shard_index);
        let mut inboxes = self.inboxes.borrow_mut();
        if inboxes.len() <= index {
            inboxes.resize_with(index.saturating_add(1), || None);
        }
        match inboxes.get_mut(index) {
            Some(slot @ None) => {
                *slot = Some(Inbox::default());
                Ok(())
            }
            Some(Some(_)) => Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("shard index {shard_index} is already bound in this reuseport group"),
            )),
            None => {
                debug_assert!(false, "resize did not grow inboxes to index {index}");
                Err(io::Error::other(
                    "reuseport group failed to allocate its shard slot",
                ))
            }
        }
    }

    /// Resolve the member a datagram belongs to, without delivering it. A
    /// known flow is selected from the map; a miss follows the socket group's
    /// ordinary tuple hash so userspace can perform bootstrap classification.
    fn classify(&self, tuple: FlowTuple, _payload: &[u8], shard_count: u16) -> Option<usize> {
        let lookup = SimFlowLookup(&self.flow_table);
        match steer_flow(&lookup, &tuple, shard_count) {
            Verdict::Select { shard } => Some(usize::from(shard)),
            Verdict::Pass | Verdict::Drop(_) => Some(default_member(tuple, shard_count)),
        }
    }

    fn deliver(
        &self,
        src: SocketAddr,
        dst: SocketAddr,
        payload: Vec<u8>,
        received_at: ReceiveTime,
    ) {
        let mut inboxes = self.inboxes.borrow_mut();
        let members = inboxes.len();
        if members == 0 {
            return;
        }
        let Ok(shard_count) = u16::try_from(members) else {
            debug_assert!(false, "reuseport group has more members than shards fit");
            return;
        };

        let Some(mut idx) = self.classify(flow_key(src, dst), &payload, shard_count) else {
            return;
        };

        // Divert only named routes so the receiving shard can still find the
        // owner and the injection cannot accidentally target the real owner.
        let mut applied = None;
        let owner = if members <= 1 {
            None
        } else if let Some((owner, receipt)) =
            take_wrong_owner_injection(src.ip(), &payload, shard_count, || {
                self.bootstrap_owner.borrow().as_ref()?(&payload, shard_count)
            })
        {
            applied = Some(receipt);
            Some(owner)
        } else if self.wrong_owner_injection.get() {
            self.bootstrap_owner
                .borrow()
                .as_ref()
                .and_then(|resolve| resolve(&payload, shard_count))
        } else {
            None
        };
        if let Some(owner) = owner {
            self.wrong_owner_injection.set(false);
            let next = usize::from(owner).saturating_add(1);
            idx = if next == members { 0 } else { next };
            debug_assert_ne!(idx, usize::from(owner));
        }

        debug_assert!(idx < members, "resolved member {idx} of {members}");
        let Some(Some(inbox)) = inboxes.get_mut(idx) else {
            debug_assert!(
                false,
                "resolved member {idx} of {members} has no bound socket"
            );
            return;
        };
        // Bounded simulated receive device. Overflow is post-submission
        // network loss, independent of the sender's accepted-prefix report.
        if inbox.queue.len() >= pulsebeam_udp::BATCH_SIZE * pulsebeam_udp::MAX_GSO_SEGMENTS {
            return;
        }
        inbox.queue.push_back((payload, src, dst, received_at));
        let ready = inbox.ready.clone();
        // Release the borrow before waking: the woken member reads the same
        // RefCell as soon as it runs.
        drop(inboxes);
        ready.notify_one();
        if let Some(applied) = applied {
            let _ = applied.send(());
        }
    }
}

/// Pin an authenticated flow to the shard that owns its route after ICE
/// authenticates its source address.
///
/// Returns whether a reuseport group serving `destination` was found. Steering
/// is a cache, so a miss is not an error: the flow keeps arriving wherever the
/// tuple hash puts it and userspace keeps forwarding it.
pub fn install_steering_flow(source: SocketAddr, destination: SocketAddr, shard: u16) -> bool {
    REUSEPORT_GROUPS.with(|groups| {
        for ((host, _bind), group) in groups.borrow().iter() {
            if *host != turmoil::current_ip() {
                continue;
            }
            let Some(group) = group.upgrade() else {
                continue;
            };
            let Ok(local) = group.socket.local_addr() else {
                continue;
            };
            let serves_ip = if local.ip().is_unspecified() {
                destination.ip() == *host || destination.ip().is_loopback()
            } else {
                local.ip() == destination.ip()
            };
            if local.port() != destination.port()
                || local.is_ipv4() != destination.is_ipv4()
                || !serves_ip
            {
                continue;
            }
            group
                .steering
                .flow_table
                .borrow_mut()
                .insert(flow_key(source, destination), shard);
            return true;
        }
        false
    })
}

/// Register the application bootstrap resolver for fault injection only.
/// Normal simulated receive still uses tuple affinity and falls back to a hash.
pub fn install_ice_bootstrap_resolver(
    local: SocketAddr,
    owner: impl Fn(&[u8], u16) -> Option<u16> + 'static,
) {
    REUSEPORT_GROUPS.with(|groups| {
        let key = (turmoil::current_ip(), local);
        if let Some(group) = groups.borrow().get(&key).and_then(Weak::upgrade) {
            *group.steering.bootstrap_owner.borrow_mut() = Some(Box::new(owner));
        }
    });
}

pub fn set_wrong_owner_injection(source: IpAddr) -> tokio::sync::oneshot::Receiver<()> {
    arm_wrong_owner_injection(source, None)
}

pub fn set_wrong_owner_injection_with(
    source: IpAddr,
    route_owner: RouteOwner,
) -> tokio::sync::oneshot::Receiver<()> {
    arm_wrong_owner_injection(source, Some(route_owner))
}

fn arm_wrong_owner_injection(
    source: IpAddr,
    route_owner: Option<RouteOwner>,
) -> tokio::sync::oneshot::Receiver<()> {
    let (applied, receipt) = tokio::sync::oneshot::channel();
    let mut pending = match wrong_owner_injection_state().lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    };
    assert!(
        pending
            .replace(WrongOwnerInjection {
                source,
                route_owner,
                applied
            })
            .is_none()
    );
    WRONG_OWNER_ARMED.store(true, Ordering::Release);
    receipt
}

struct SimFlowLookup<'a>(&'a RefCell<FlowTable>);

impl FlowLookup for SimFlowLookup<'_> {
    fn get(&self, flow: &FlowKey) -> Option<u16> {
        self.0.borrow_mut().get(*flow)
    }
}

fn default_member(flow: FlowKey, shard_count: u16) -> usize {
    debug_assert!(shard_count > 0);
    let mut hash = 0xcbf29ce484222325u64;
    for byte in flow.src_addr.iter().chain(flow.dst_addr.iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= u64::from(flow.src_port);
    hash = hash.wrapping_mul(0x100000001b3);
    hash ^= u64::from(flow.dst_port);
    hash = hash.wrapping_mul(0x100000001b3);
    hash ^= u64::from(flow.is_ipv6);
    // `shard_count` is the number of bound sockets, so it is never zero here;
    // the guard keeps the modulo total rather than trusting that at a distance.
    let members = u64::from(shard_count).max(1);
    usize::try_from(hash.checked_rem(members).unwrap_or(0)).unwrap_or(0)
}

fn flow_key(src: SocketAddr, dst: SocketAddr) -> FlowKey {
    let (src_addr, src_ipv6) = socket_addr_parts(src);
    let (dst_addr, dst_ipv6) = socket_addr_parts(dst);
    debug_assert_eq!(src_ipv6, dst_ipv6, "a UDP flow cannot mix address families");
    FlowKey {
        src_addr,
        dst_addr,
        src_port: src.port(),
        dst_port: dst.port(),
        is_ipv6: u8::from(src_ipv6),
        _pad: [0; 3],
    }
}

fn socket_addr_parts(addr: SocketAddr) -> ([u8; 16], bool) {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&ip.octets());
            (bytes, false)
        }
        std::net::IpAddr::V6(ip) => (ip.octets(), true),
    }
}

/// A set of sockets bound to one address, emulating `SO_REUSEPORT` steered by
/// [`SimSteering`].
///
/// # Why this is not just "share the socket"
///
/// It was, and that was wrong. Several readers polling one socket delivers a
/// datagram to whichever happens to be ready, which is not what `SO_REUSEPORT`
/// does and not something a WebRTC server can work with: a session's ICE and
/// DTLS state lives on exactly one shard, so a client whose datagrams scatter
/// across the group never completes a handshake.
///
/// # Shape
///
/// A single pump task owns reading. It is the only thing that ever touches the
/// socket's receive half, which matters because turmoil's `readable()` takes a
/// lock on it: several members awaiting readability directly would serialise on
/// that lock, and a member blocked there cannot notice its own inbox filling.
/// Members only ever wait on their inbox.
struct ReuseportGroup {
    socket: Arc<UdpSocket>,
    steering: SimSteering,
}

/// A handle one bound socket holds on its slot in a group.
pub(crate) struct ReuseportMember {
    group: Rc<ReuseportGroup>,
    index: usize,
    readiness: RefCell<Option<Readiness<'static>>>,
}

impl ReuseportMember {
    /// Keep the notification registered while the owning service is parked.
    pub(crate) fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut readiness = self.readiness.borrow_mut();
        loop {
            let ready = {
                let inboxes = self.group.steering.inboxes.borrow();
                let Some(Some(inbox)) = inboxes.get(self.index) else {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "this socket's reuseport slot is gone",
                    )));
                };
                if !inbox.queue.is_empty() {
                    *readiness = None;
                    return Poll::Ready(Ok(()));
                }
                inbox.ready.clone()
            };
            let wait = readiness.get_or_insert_with(|| {
                Box::pin(async move {
                    ready.notified().await;
                    Ok(())
                })
            });
            if wait.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            *readiness = None;
        }
    }

    /// Take the next datagram, or `WouldBlock` — the readiness contract the
    /// caller already expects from a socket.
    pub(crate) fn try_recv(&self) -> io::Result<(Vec<u8>, SocketAddr, SocketAddr, ReceiveTime)> {
        self.group
            .steering
            .inboxes
            .borrow_mut()
            .get_mut(self.index)
            .and_then(Option::as_mut)
            .and_then(|inbox| inbox.queue.pop_front())
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "reuseport inbox is empty"))
    }
}

/// How often the pump re-checks whether its group still has members.
///
/// It is otherwise parked in `readable()`, which never resolves once a
/// simulation stops sending. Without this the last group of a plan would keep
/// its socket bound and the next plan on this thread would fail to bind.
const PUMP_LIVENESS_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Read from the shared socket and file each datagram under its member.
///
/// Holds only a `Weak` on the group between datagrams, so the group drops when
/// its last member does rather than being kept alive by its own pump.
fn spawn_pump(group: &Rc<ReuseportGroup>) {
    let weak = Rc::downgrade(group);
    let socket = group.socket.clone();
    tokio::task::spawn_local(async move {
        let mut buf = vec![0u8; super::CHUNK_SIZE];
        loop {
            if weak.strong_count() == 0 {
                return;
            }
            tokio::select! {
                res = socket.readable() => {
                    if res.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(PUMP_LIVENESS_POLL) => continue,
            }

            let Some(group) = weak.upgrade() else {
                return;
            };
            // A bounded device-read batch has one captured arrival sample,
            // matching native recvmmsg and allowing GRO within this batch.
            let received_at = ReceiveTime::now();
            for _ in 0..pulsebeam_udp::BATCH_SIZE {
                match socket.try_recv_from_with_destination(&mut buf) {
                    Ok((n, src, dst)) => match buf.get(..n) {
                        Some(datagram) => {
                            group
                                .steering
                                .deliver(src, dst, datagram.to_vec(), received_at);
                        }
                        None => return,
                    },
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return,
                }
            }
            tokio::task::yield_now().await;
        }
    });
}

/// Bind a socket, emulating `SO_REUSEPORT`.
///
/// Turmoil allows one bind per address, but a shard-per-core SFU binds the same
/// port once per worker and lets the kernel spread arrivals. Without that, a
/// simulation asking for several workers silently gets one — and a single-shard
/// node never executes a cross-shard path, so every plan that believes it is
/// testing one is testing something else.
///
/// `shard_index` is the shard this socket serves; delivery for that shard's
/// flows lands here regardless of bind order. Callers must bind every shard of
/// a group before traffic starts — the group treats its current member count
/// as the classifier's `shard_count`, so a socket that joins after a peer has
/// already resolved a route for it would be a race the real kernel map doesn't
/// have either.
///
/// Delivery uses shared client affinity in [`SimSteering`]. See [`ReuseportGroup`].
pub async fn bind_udp_socket(
    addr: SocketAddr,
    mode: UdpMode,
    _external_addr: Option<SocketAddr>,
    shard_index: u16,
) -> io::Result<BoundUdpSocket> {
    let key = (turmoil::current_ip(), addr);
    let existing =
        REUSEPORT_GROUPS.with(|groups| groups.borrow().get(&key).and_then(Weak::upgrade));

    let group = match existing {
        Some(group) => group,
        None => {
            let group = Rc::new(ReuseportGroup {
                socket: Arc::new(UdpSocket::bind(addr).await?),
                steering: SimSteering::new(),
            });
            let key = (key.0, group.socket.local_addr()?);
            REUSEPORT_GROUPS.with(|groups| groups.borrow_mut().insert(key, Rc::downgrade(&group)));
            spawn_pump(&group);
            group
        }
    };

    group.steering.bind_shard(shard_index)?;

    let socket = group.socket.clone();
    let member = ReuseportMember {
        group,
        index: usize::from(shard_index),
        readiness: RefCell::new(None),
    };
    let mut options = BindOptions::new(socket.local_addr()?);
    options.mode = match mode {
        UdpMode::Batch => Mode::Batch,
        UdpMode::Scalar => Mode::Scalar,
    };
    options.reuse_port = true;
    options.max_datagram_bytes = pulsebeam_udp::MAX_DATAGRAM_BYTES;
    options.nonfragmenting_max_datagram_bytes =
        std::num::NonZeroU16::new(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES);
    let io = super::udp_sim::HostIo::new(socket, member, mode)?;
    pulsebeam_udp::simulation::from_io(options, Box::new(io))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        format!("192.168.1.10:{port}").parse().unwrap()
    }

    fn dst_addr() -> SocketAddr {
        "192.168.1.99:3478".parse().unwrap()
    }

    fn bootstrap_for(raw_token: u32) -> Vec<u8> {
        let token = pulsebeam_steer::WireIceToken::from_raw(raw_token);
        let ufrag = pulsebeam_steer::IceUfrag::new(0, 0, token, 0);
        let mut username = ufrag.encode_ascii().to_vec();
        username.extend_from_slice(b":client");
        let padded = (username.len() + 3) & !3;

        let mut buf = Vec::with_capacity(24 + padded);
        buf.extend_from_slice(&0x0001u16.to_be_bytes());
        buf.extend_from_slice(
            &u16::try_from(4 + padded)
                .expect("fixture length fits")
                .to_be_bytes(),
        );
        buf.extend_from_slice(&pulsebeam_steer::stun::MAGIC_COOKIE.to_be_bytes());
        buf.extend_from_slice(&[0u8; 12]);
        buf.extend_from_slice(&0x0006u16.to_be_bytes());
        buf.extend_from_slice(
            &u16::try_from(username.len())
                .expect("fixture username fits")
                .to_be_bytes(),
        );
        buf.extend_from_slice(&username);
        buf.resize(buf.len() + padded - username.len(), 0);
        buf
    }

    fn new_steering(shard_count: u16) -> SimSteering {
        let steering = SimSteering::new();
        for shard in 0..shard_count {
            steering.bind_shard(shard).unwrap();
        }
        steering
    }

    #[test]
    fn bootstrap_does_not_install_socket_affinity() {
        let steering = new_steering(4);
        *steering.bootstrap_owner.borrow_mut() = Some(Box::new(|_, _| Some(3)));
        let payload = bootstrap_for(u32::MAX);
        let tuple = flow_key(addr(1024), dst_addr());
        assert_eq!(
            steering.classify(tuple, &payload, 4),
            Some(default_member(tuple, 4))
        );
        assert!(steering.flow_table.borrow_mut().get(tuple).is_none());
    }

    #[test]
    fn an_unknown_tuple_uses_default_hash_without_reading_payload() {
        let steering = new_steering(4);
        let tuple = flow_key(addr(1024), dst_addr());
        let first = steering.classify(tuple, b"not-stun", 4);
        assert_eq!(first, steering.classify(tuple, b"garbage", 4));
    }

    #[test]
    fn an_authenticated_flow_map_hit_selects_its_owner() {
        let steering = new_steering(4);
        let tuple = flow_key(addr(1024), dst_addr());
        steering.flow_table.borrow_mut().insert(tuple, 3);
        assert_eq!(steering.classify(tuple, b"media", 4), Some(3));
    }

    #[test]
    fn malformed_and_non_stun_bootstrap_payloads_still_fall_through() {
        let steering = new_steering(4);
        let tuple = flow_key(addr(1024), dst_addr());
        let selected = steering.classify(tuple, &[0; 3], 4);
        assert_eq!(selected, steering.classify(tuple, b"media", 4));
    }

    #[test]
    fn stale_map_entries_fall_through() {
        let steering = new_steering(4);
        let tuple = flow_key(addr(1024), dst_addr());
        steering.flow_table.borrow_mut().insert(tuple, 3);
        assert_eq!(
            steering.classify(tuple, b"media", 3),
            Some(default_member(tuple, 3))
        );
    }

    #[test]
    fn flow_table_eviction_preserves_a_hot_flow() {
        let mut table = FlowTable::default();
        for i in 0..SIM_FLOW_CAPACITY {
            let tuple = flow_key(addr(u16::try_from(1024 + i).unwrap()), dst_addr());
            table.insert(tuple, u16::try_from(i % 4).unwrap());
        }
        let hot_tuple = flow_key(addr(1024), dst_addr());
        let cold_tuple = flow_key(addr(1025), dst_addr());
        assert_eq!(table.get(hot_tuple), Some(0));
        let overflow_port = u16::try_from(1024 + SIM_FLOW_CAPACITY).expect("fits a port");
        table.insert(flow_key(addr(overflow_port), dst_addr()), 0);
        assert_eq!(table.get(hot_tuple), Some(0));
        assert_eq!(table.get(cold_tuple), None);
        assert_eq!(table.members.len(), SIM_FLOW_CAPACITY);
    }

    /// A bootstrap datagram delivered to a shard that does not own its route.
    ///
    /// This is the one delivery userspace forwarding exists for, and the test
    /// pins the property that makes it exercisable: the datagram lands
    /// somewhere other than the shard the ufrag names, whatever the tuple hash
    /// would have chosen.
    #[test]
    fn wrong_owner_injection_lands_on_a_shard_that_does_not_own_the_route() {
        let steering = new_steering(4);
        let source: SocketAddr = "203.0.113.254:49999".parse().unwrap();
        let mut receipt = set_wrong_owner_injection(source.ip());
        assert!(matches!(
            receipt.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        let owner = 2u16;
        let payload = bootstrap_for(7);
        let expected = payload.clone();
        *steering.bootstrap_owner.borrow_mut() = Some(Box::new(move |payload, _| {
            (payload == expected).then_some(owner)
        }));
        let received_at = ReceiveTime {
            monotonic: tokio::time::Instant::now() - std::time::Duration::from_secs(1),
            wall: std::time::UNIX_EPOCH,
        };
        steering.deliver(source, dst_addr(), payload, received_at);
        assert_eq!(receipt.try_recv(), Ok(()));

        let inboxes = steering.inboxes.borrow();
        let landed = inboxes
            .iter()
            .enumerate()
            .find_map(|(index, inbox)| {
                inbox
                    .as_ref()
                    .filter(|inbox| !inbox.queue.is_empty())
                    .map(|_| index)
            })
            .expect("packet must land somewhere");
        assert_ne!(landed, usize::from(owner));
        assert_eq!(inboxes[landed].as_ref().unwrap().queue[0].2, dst_addr());
        assert_eq!(inboxes[landed].as_ref().unwrap().queue[0].3, received_at);
    }

    /// A datagram that names no route cannot be diverted: a shard that has
    /// never classified the flow has nothing to resolve it with, so production
    /// never delivers one there.
    #[test]
    fn injection_does_not_divert_a_datagram_that_names_no_route() {
        let steering = new_steering(4);
        steering.set_wrong_owner_injection(true);
        let tuple = flow_key(addr(1024), dst_addr());
        steering.deliver(
            addr(1024),
            dst_addr(),
            b"media".to_vec(),
            ReceiveTime::now(),
        );

        let inboxes = steering.inboxes.borrow();
        let landed = inboxes
            .iter()
            .enumerate()
            .find_map(|(index, inbox)| {
                inbox
                    .as_ref()
                    .filter(|inbox| !inbox.queue.is_empty())
                    .map(|_| index)
            })
            .expect("packet must land somewhere");
        assert_eq!(landed, default_member(tuple, 4));
    }

    #[test]
    fn binding_the_same_shard_twice_fails() {
        let steering = SimSteering::new();
        steering.bind_shard(0).unwrap();
        assert!(steering.bind_shard(0).is_err());
    }
}
