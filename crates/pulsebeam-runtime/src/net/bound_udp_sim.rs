use super::{ReceiveTime, UdpMode};
use pulsebeam_steer::{FlowKey, FlowLookup, Verdict, steer_flow};
use pulsebeam_udp::{
    BindOptions, BoundUdpSocket, Mode,
    simulation::{Interfaces, Io},
};

const SIM_FLOW_CAPACITY: usize = 4096;
#[cfg(feature = "sim-net")]
use pulsebeam_sim_net::current_ip;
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
#[cfg(not(feature = "sim-net"))]
fn current_ip() -> Option<IpAddr> {
    Some(turmoil::current_ip())
}

type ReuseportKey = (IpAddr, SocketAddr);

type RouteOwner = fn(&[u8], u16) -> Option<u16>;

struct WrongOwnerInjection {
    source: IpAddr,
    route_owner: RouteOwner,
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
    let owner = (request.route_owner)(payload, shard_count).filter(|owner| *owner < shard_count)?;
    let request = pending.take()?;
    WRONG_OWNER_ARMED.store(false, Ordering::Release);
    Some((owner, request.applied))
}

/// One member's queue of datagrams the group has already decided belong to it.
#[derive(Default)]
struct Inbox {
    queue: VecDeque<(Vec<u8>, SocketAddr, SocketAddr, ReceiveTime)>,
    reader: Option<std::task::Waker>,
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
            take_wrong_owner_injection(src.ip(), &payload, shard_count)
        {
            applied = Some(receipt);
            Some(owner)
        } else if self.wrong_owner_injection.get() {
            route_owner(&payload, shard_count)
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
            // A member can leave while the rest of the group is live.
            return;
        };
        // Bounded simulated receive device. Overflow is post-submission
        // network loss, independent of the sender's accepted-prefix report.
        if inbox.queue.len() >= pulsebeam_udp::BATCH_SIZE * pulsebeam_udp::MAX_GSO_SEGMENTS {
            return;
        }
        inbox.queue.push_back((payload, src, dst, received_at));
        let reader = inbox.reader.take();
        drop(inboxes);
        if let Some(reader) = reader {
            reader.wake();
        }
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
            if Some(*host) != current_ip() {
                continue;
            }
            let Some(group) = group.upgrade() else {
                continue;
            };
            let local = group.socket.local_addr();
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

fn route_owner(payload: &[u8], shard_count: u16) -> Option<u16> {
    let token = pulsebeam_steer::stun::server_ufrag(payload)?;
    let shard = pulsebeam_steer::IceUfrag::decode_ascii(token)?
        .transport()
        .shard();
    (shard < shard_count).then_some(shard)
}

pub fn set_wrong_owner_injection(source: IpAddr) -> tokio::sync::oneshot::Receiver<()> {
    set_wrong_owner_injection_with(source, route_owner)
}

pub fn set_wrong_owner_injection_with(
    source: IpAddr,
    route_owner: RouteOwner,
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

/// One reader per logical bind. Members only wait on their own bounded inbox.
struct ReuseportGroup {
    key: ReuseportKey,
    socket: Rc<Interfaces>,
    steering: SimSteering,
    pump: tokio::task::AbortHandle,
}

impl Drop for ReuseportGroup {
    fn drop(&mut self) {
        self.pump.abort();
        REUSEPORT_GROUPS.with_borrow_mut(|groups| {
            groups.remove(&self.key);
        });
    }
}

pub(crate) struct ReuseportMember {
    group: Rc<ReuseportGroup>,
    index: u16,
}

impl Drop for ReuseportMember {
    fn drop(&mut self) {
        let steering = &self.group.steering;
        if let Some(slot) = steering
            .inboxes
            .borrow_mut()
            .get_mut(usize::from(self.index))
        {
            *slot = None;
        }
        let mut table = steering.flow_table.borrow_mut();
        let FlowTable {
            members,
            arrival_order,
        } = &mut *table;
        members.retain(|_, member| *member != self.index);
        arrival_order.retain(|key| members.contains_key(key));
    }
}

impl ReuseportMember {
    pub(crate) fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut inboxes = self.group.steering.inboxes.borrow_mut();
        let Some(Some(inbox)) = inboxes.get_mut(usize::from(self.index)) else {
            return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
        };
        if inbox.queue.is_empty() {
            inbox.reader = Some(cx.waker().clone());
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    /// Take the next datagram, or `WouldBlock` — the readiness contract the
    /// caller already expects from a socket.
    pub(crate) fn try_recv(&self) -> io::Result<(Vec<u8>, SocketAddr, SocketAddr, ReceiveTime)> {
        self.group
            .steering
            .inboxes
            .borrow_mut()
            .get_mut(usize::from(self.index))
            .and_then(Option::as_mut)
            .and_then(|inbox| inbox.queue.pop_front())
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "reuseport inbox is empty"))
    }
}

// Never own the socket across a suspension. Cancelling the last member
// must release the port synchronously, even before the pump is polled.
async fn pump(weak: Weak<ReuseportGroup>) {
    let mut buf = vec![0u8; super::CHUNK_SIZE];
    loop {
        let ready = std::future::poll_fn(|cx| {
            let Some(group) = weak.upgrade() else {
                return Poll::Ready(Err(io::ErrorKind::NotConnected.into()));
            };
            group.socket.poll_readable(cx)
        })
        .await;
        if ready.is_err() {
            return;
        }
        {
            let Some(group) = weak.upgrade() else {
                return;
            };
            // One sample per device batch, as for native recvmmsg.
            let received_at = ReceiveTime::now();
            for _ in 0..pulsebeam_udp::BATCH_SIZE {
                match group.socket.try_recv(&mut buf) {
                    Ok(meta) => {
                        if let Some(datagram) = buf.get(..meta.len) {
                            group.steering.deliver(
                                meta.source,
                                meta.destination,
                                datagram.to_vec(),
                                received_at,
                            );
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return,
                }
            }
        }
        tokio::task::yield_now().await;
    }
}

/// Bind every member before admitting traffic. The tuple hash uses the
/// group's member count, not the order in which sockets join.
pub async fn bind_udp_socket(
    addr: SocketAddr,
    mode: UdpMode,
    _external_addr: Option<SocketAddr>,
    shard_index: u16,
) -> io::Result<BoundUdpSocket> {
    let key = (current_ip().ok_or(io::ErrorKind::NotConnected)?, addr);
    let existing =
        REUSEPORT_GROUPS.with(|groups| groups.borrow().get(&key).and_then(Weak::upgrade));

    let group = match existing {
        Some(group) => group,
        None => {
            let socket = Rc::new(Interfaces::bind(addr).await?);
            let key = (key.0, socket.local_addr());
            let group = Rc::new_cyclic(|weak| ReuseportGroup {
                key,
                socket,
                steering: SimSteering::new(),
                pump: tokio::task::spawn_local(pump(weak.clone())).abort_handle(),
            });
            REUSEPORT_GROUPS.with(|groups| groups.borrow_mut().insert(key, Rc::downgrade(&group)));
            group
        }
    };

    group.steering.bind_shard(shard_index)?;

    let socket = group.socket.clone();
    let member = ReuseportMember {
        group,
        index: shard_index,
    };
    let mut options = BindOptions::new(socket.local_addr());
    options.mode = match mode {
        UdpMode::Batch => Mode::Batch,
        UdpMode::Scalar => Mode::Scalar,
    };
    options.reuse_port = true;
    options.max_datagram_bytes = pulsebeam_udp::MAX_DATAGRAM_BYTES;
    options.nonfragmenting_max_datagram_bytes =
        std::num::NonZeroU16::new(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES);
    let io = super::udp_sim::HostIo::new(socket, member, mode);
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

    /// A STUN binding request whose USERNAME names `shard`'s route, which is
    /// the only kind of datagram a shard can classify without prior state.
    fn bootstrap_for(shard: u16, slot: u32) -> Vec<u8> {
        let ufrag = pulsebeam_steer::ufrag::IceUfrag::new(
            0,
            0,
            pulsebeam_steer::TransportRoute::try_new(shard, slot).unwrap(),
            0,
        );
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
    fn bootstrap_bytes_agree_with_userspace_but_do_not_install_affinity() {
        let steering = new_steering(4);
        let payload = bootstrap_for(3, 12345);
        assert_eq!(route_owner(&payload, 4), Some(3));
        assert_eq!(
            pulsebeam_steer::classify_bootstrap(
                &payload,
                pulsebeam_steer::NodeScope {
                    cluster_id: 0,
                    node_id: 0,
                    shard_count: 4,
                }
            ),
            pulsebeam_steer::Bootstrap::Route {
                shard: 3,
                slot: 12345,
                epoch: 0
            },
        );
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
        let received_at = ReceiveTime {
            monotonic: tokio::time::Instant::now() - std::time::Duration::from_secs(1),
            wall: std::time::UNIX_EPOCH,
        };
        steering.deliver(source, dst_addr(), bootstrap_for(owner, 7), received_at);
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
