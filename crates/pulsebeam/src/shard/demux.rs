use pulsebeam_runtime::net;
use slotmap::{DefaultKey as AliasKey, SlotMap};

use crate::id::ShardId;
use crate::keys::ParticipantHandle;
use crate::participant::transport::Ingress;
use crate::route::{NodeTransportAddress, TransportRoute};

use ahash::{HashMap, HashMapExt};
use std::net::SocketAddr;

const MAX_ADDRS_PER_ROUTE: usize = 16;
const MAX_ADDR_ENTRIES: usize = MAX_ADDRS_PER_ROUTE * 4096;

pub(super) fn is_rtc_datagram(packet: &[u8]) -> bool {
    use pulsebeam_transport::{PacketKind, classify};
    // This server is an ICE endpoint, not a TURN client. A relay forwards
    // the unwrapped peer datagram here, not a ChannelData response.
    match classify(packet, false) {
        PacketKind::Stun => pulsebeam_steer::stun::is_stun(packet),
        PacketKind::Dtls => packet.len() >= 13,
        PacketKind::RtpRtcp => {
            pulsebeam_transport::dtls_srtp::Transport::classify(packet).is_some()
        }
        PacketKind::TurnChannel | PacketKind::Unknown => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct UdpFlow {
    pub(crate) source: SocketAddr,
    pub(crate) destination: SocketAddr,
}

impl From<&net::RecvPacketBatch> for UdpFlow {
    fn from(batch: &net::RecvPacketBatch) -> Self {
        Self {
            source: batch.src,
            destination: batch.dst,
        }
    }
}

// Link by slot, not by duplicating the entire flow tuple at every neighbor.
type Aliases = SlotMap<AliasKey, Alias>;

struct Alias {
    flow: UdpFlow,
    address: NodeTransportAddress,
    authenticated: bool,
    global: Links,
    local: Links,
}

#[derive(Default, Clone, Copy)]
struct Links {
    prev: Option<AliasKey>,
    next: Option<AliasKey>,
}

#[derive(Default)]
struct List {
    head: Option<AliasKey>,
    tail: Option<AliasKey>,
}

impl List {
    fn unlink(
        &mut self,
        aliases: &mut Aliases,
        key: AliasKey,
        link: impl Fn(&mut Alias) -> &mut Links,
    ) {
        let Some(&mut Links { prev, next }) = aliases.get_mut(key).map(&link) else {
            return;
        };
        if let Some(entry) = prev.and_then(|k| aliases.get_mut(k)) {
            link(entry).next = next;
        } else {
            self.head = next;
        }
        if let Some(entry) = next.and_then(|k| aliases.get_mut(k)) {
            link(entry).prev = prev;
        } else {
            self.tail = prev;
        }
    }

    fn prepend(
        &mut self,
        aliases: &mut Aliases,
        key: AliasKey,
        link: impl Fn(&mut Alias) -> &mut Links,
    ) {
        if let Some(entry) = self.head.and_then(|k| aliases.get_mut(k)) {
            link(entry).prev = Some(key);
        } else {
            self.tail = Some(key);
        }
        if let Some(entry) = aliases.get_mut(key) {
            *link(entry) = Links {
                prev: None,
                next: self.head.replace(key),
            };
        }
    }
}

#[derive(Default)]
struct Recency {
    provisional: List,
    authenticated: List,
    len: usize,
}

impl Recency {
    fn list(&mut self, authenticated: bool) -> &mut List {
        if authenticated {
            &mut self.authenticated
        } else {
            &mut self.provisional
        }
    }

    fn victim(&self) -> Option<AliasKey> {
        self.provisional.tail.or(self.authenticated.tail)
    }
}

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
struct DemuxWork {
    stun_sniffs: usize,
    stun_parses: usize,
    cache_entries_examined: usize,
}

struct Installation {
    address: NodeTransportAddress,
    handle: ParticipantHandle,
    input: Ingress,
}

pub struct Demuxer {
    transports: Vec<Option<Installation>>,
    flows: HashMap<UdpFlow, AliasKey>,
    aliases: Aliases,
    global: Recency,
    routes: HashMap<TransportRoute, Recency>,
    scope: pulsebeam_steer::NodeScope,
    #[cfg(test)]
    work: DemuxWork,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::for_node(
            0,
            0,
            u16::try_from(pulsebeam_steer::steer::MAX_SHARDS).unwrap_or(u16::MAX),
        )
    }

    pub fn for_node(cluster_id: u16, node_id: u16, shard_count: u16) -> Self {
        debug_assert!(shard_count > 0);

        Self {
            transports: Vec::new(),
            flows: HashMap::new(),
            aliases: SlotMap::new(),
            routes: HashMap::new(),
            global: Recency::default(),
            scope: pulsebeam_steer::NodeScope {
                cluster_id,
                node_id,
                shard_count,
            },
            #[cfg(test)]
            work: DemuxWork::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn resolve_transport(
        &self,
        address: NodeTransportAddress,
    ) -> Option<ParticipantHandle> {
        self.delivery(address).map(|(key, _)| key)
    }

    pub(super) fn delivery(
        &self,
        address: NodeTransportAddress,
    ) -> Option<(ParticipantHandle, &Ingress)> {
        let installed = self.transports.get(address.route.index())?.as_ref()?;
        (installed.address == address).then_some((installed.handle, &installed.input))
    }

    pub(super) fn install_transport(
        &mut self,
        address: NodeTransportAddress,
        handle: ParticipantHandle,
        input: Ingress,
    ) {
        let index = address.route.index();
        if index >= self.transports.len() {
            self.transports
                .resize_with(index.saturating_add(1), || None);
        }
        let Some(slot) = self.transports.get_mut(index) else {
            debug_assert!(false, "transport slot must exist after resize");
            return;
        };
        *slot = Some(Installation {
            address,
            handle,
            input,
        });
    }

    pub(super) fn retire_transport(&mut self, address: NodeTransportAddress) {
        self.unregister(address);
        let Some(slot) = self.transports.get_mut(address.route.index()) else {
            return;
        };
        if slot
            .as_ref()
            .is_some_and(|installed| installed.address == address)
        {
            *slot = None;
        }
    }

    fn touch(&mut self, key: AliasKey, authenticate: bool) {
        let Some(entry) = self.aliases.get(key) else {
            return;
        };
        let Some(route) = self.routes.get_mut(&entry.address.route) else {
            return;
        };
        let old = entry.authenticated;
        let new = old || authenticate;
        if new == old && self.global.list(old).head == Some(key) {
            return;
        }
        self.global
            .list(old)
            .unlink(&mut self.aliases, key, |a| &mut a.global);
        route
            .list(old)
            .unlink(&mut self.aliases, key, |a| &mut a.local);
        if let Some(entry) = self.aliases.get_mut(key) {
            entry.authenticated = new;
        }
        self.global
            .list(new)
            .prepend(&mut self.aliases, key, |a| &mut a.global);
        route
            .list(new)
            .prepend(&mut self.aliases, key, |a| &mut a.local);
    }

    fn remove(&mut self, key: AliasKey) {
        let Some(entry) = self.aliases.get(key) else {
            return;
        };
        let route = entry.address.route;
        let authenticated = entry.authenticated;
        self.flows.remove(&entry.flow);
        self.global
            .list(authenticated)
            .unlink(&mut self.aliases, key, |a| &mut a.global);
        if let Some(lists) = self.routes.get_mut(&route) {
            lists
                .list(authenticated)
                .unlink(&mut self.aliases, key, |a| &mut a.local);
            lists.len = lists.len.saturating_sub(1);
            if lists.len == 0 {
                self.routes.remove(&route);
            }
        }
        self.aliases.remove(key);
    }

    fn unregister(&mut self, address: NodeTransportAddress) {
        let Some(lists) = self.routes.get(&address.route) else {
            return;
        };
        for mut cursor in [lists.provisional.head, lists.authenticated.head] {
            while let Some(key) = cursor {
                let Some(alias) = self.aliases.get(key) else {
                    break;
                };
                cursor = alias.local.next;
                if alias.address == address {
                    self.remove(key);
                }
            }
        }
    }

    pub fn demux(&mut self, batch: &net::RecvPacketBatch) -> Option<NodeTransportAddress> {
        let flow = UdpFlow::from(batch);
        #[cfg(test)]
        {
            self.work.stun_sniffs = self.work.stun_sniffs.saturating_add(1);
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_work("stun_sniffs", 1);
        if !pulsebeam_steer::stun::is_stun(batch.data()) {
            return self.cached(flow);
        }

        #[cfg(test)]
        {
            self.work.stun_parses = self.work.stun_parses.saturating_add(1);
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_work("stun_parses", 1);
        match pulsebeam_steer::classify_bootstrap(batch.data(), self.scope) {
            pulsebeam_steer::Bootstrap::Route { shard, slot, epoch } => {
                let address = NodeTransportAddress::new(
                    TransportRoute::new(ShardId::new(usize::from(shard)), slot),
                    epoch,
                );
                self.learn(flow, address);
                Some(address)
            }
            pulsebeam_steer::Bootstrap::NotStun | pulsebeam_steer::Bootstrap::Reject(_) => {
                self.cached(flow)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn stun_parses(&self) -> usize {
        self.work.stun_parses
    }

    pub(super) fn cached(&mut self, flow: UdpFlow) -> Option<NodeTransportAddress> {
        let key = *self.flows.get(&flow)?;
        let address = self.aliases.get(key)?.address;
        self.touch(key, false);
        Some(address)
    }

    pub fn learn(&mut self, flow: UdpFlow, address: NodeTransportAddress) {
        if let Some(&key) = self.flows.get(&flow) {
            if self
                .aliases
                .get(key)
                .is_some_and(|alias| alias.address == address)
            {
                self.touch(key, false);
                return;
            }
            self.remove(key);
        }
        let local = self
            .routes
            .get(&address.route)
            .filter(|r| r.len >= MAX_ADDRS_PER_ROUTE);
        let victim = if let Some(route) = local {
            route.victim()
        } else if self.flows.len() >= MAX_ADDR_ENTRIES {
            self.global.victim()
        } else {
            None
        };
        if let Some(key) = victim {
            #[cfg(test)]
            {
                self.work.cache_entries_examined =
                    self.work.cache_entries_examined.saturating_add(1);
            }
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_work("cache_entries_examined", 1);
            if local.is_some() {
                metrics::counter!("demux_route_addrs_evicted").increment(1);
            } else {
                metrics::counter!("demux_addr_cache_evicted").increment(1);
            }
            self.remove(key);
        }
        let route = self.routes.entry(address.route).or_default();
        let key = self.aliases.insert(Alias {
            flow,
            address,
            authenticated: false,
            global: Links::default(),
            local: Links::default(),
        });
        self.flows.insert(flow, key);
        route.len = route.len.saturating_add(1);
        self.global
            .provisional
            .prepend(&mut self.aliases, key, |a| &mut a.global);
        route
            .provisional
            .prepend(&mut self.aliases, key, |a| &mut a.local);
    }

    pub fn authenticate(&mut self, flow: UdpFlow, address: NodeTransportAddress) {
        if let Some(&key) = self.flows.get(&flow)
            && pulsebeam_steer::ownership::owns(self.aliases.get(key).map(|a| &a.address), &address)
        {
            self.touch(key, true);
        } else {
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_counter("demux_authentication_stale");
        }
    }
}

impl Default for Demuxer {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn extract_stun_server_ufrag(data: &[u8]) -> Option<String> {
    pulsebeam_steer::stun::server_ufrag(data)
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::ufrag::IceUfrag, id::ShardId};
    use pulsebeam_runtime::net::{RecvPacketBatch, Transport};
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn stale_transport_retirement_cannot_remove_a_replacement_handle() {
        let shard = ShardId::new(0);
        let route = crate::route::TransportRoute::new(shard, 7);
        let old_address = NodeTransportAddress::new(route, 1);
        let replacement_address = NodeTransportAddress::new(route, 2);
        let mut handles = SlotMap::<ParticipantHandle, ()>::with_key();
        let old_handle = handles.insert(());
        let replacement_handle = handles.insert(());
        let mut index = Demuxer::new();

        let (old, old_inbox) =
            crate::participant::transport::ingress(std::task::Waker::noop().clone());
        index.install_transport(old_address, old_handle, old);
        assert_eq!(index.resolve_transport(old_address), Some(old_handle));
        assert_eq!(index.resolve_transport(replacement_address), None);

        let (next, mut inbox) =
            crate::participant::transport::ingress(std::task::Waker::noop().clone());
        let stale = index.delivery(old_address).unwrap().1.clone();
        drop(old_inbox);
        index.install_transport(replacement_address, replacement_handle, next);
        let mut packet = batch(src(5000), vec![1]);
        packet.ecn = Some(net::Ecn::Ce);
        let received_at = packet.received_at.monotonic;
        let offer = || pulsebeam_runtime::rt::EndpointInput::Udp((packet.clone(), shard));
        assert!(!stale.offer(offer()));
        assert!(inbox.pop().is_none());
        assert!(
            index
                .delivery(replacement_address)
                .unwrap()
                .1
                .offer(offer())
        );
        let Some(pulsebeam_runtime::rt::EndpointInput::Udp((received, source))) = inbox.pop()
        else {
            panic!()
        };
        assert_eq!(source, shard);
        assert_eq!(received.received_at.monotonic, received_at);
        assert_eq!(received.ecn, packet.ecn);
        assert_eq!(UdpFlow::from(&received), src(5000));
        assert_eq!(index.resolve_transport(old_address), None);
        index.retire_transport(old_address);

        assert_eq!(index.resolve_transport(old_address), None);
        assert_eq!(
            index.resolve_transport(replacement_address),
            Some(replacement_handle)
        );
    }

    const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

    fn stun_with_ufrag(server: &str) -> Vec<u8> {
        let value = format!("{server}:client");
        let padded = (value.len() + 3) & !3;
        let mut buf = Vec::with_capacity(24 + padded);
        buf.extend_from_slice(&[0, 1]);
        buf.extend_from_slice(&u16::try_from(4 + padded).unwrap().to_be_bytes());
        buf.extend_from_slice(&MAGIC_COOKIE);
        buf.extend_from_slice(&[0; 12]);
        buf.extend_from_slice(&[0, 6]);
        buf.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
        buf.extend_from_slice(value.as_bytes());
        buf.resize(buf.len() + padded - value.len(), 0);
        buf
    }

    fn batch(flow: UdpFlow, data: Vec<u8>) -> RecvPacketBatch {
        let len = data.len();
        RecvPacketBatch {
            src: flow.source,
            dst: flow.destination,
            buf: data,
            stride: len,
            len,
            transport: Transport::Udp(pulsebeam_runtime::net::UdpMode::Scalar),
            received_at: pulsebeam_runtime::net::ReceiveTime::now(),
            ecn: None,
            offset: 0,
        }
    }

    fn src(port: u16) -> UdpFlow {
        UdpFlow {
            source: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), port),
            destination: "192.0.2.1:3478".parse().unwrap(),
        }
    }

    fn address(slot: u32) -> (IceUfrag, NodeTransportAddress) {
        let route = TransportRoute::new(ShardId::new(3), slot);
        let epoch = 7;
        (
            IceUfrag::new(0, 0, route, epoch),
            NodeTransportAddress::new(route, epoch),
        )
    }

    #[test]
    fn shared_raw_fixture_preserves_bootstrap_scope_and_cached_fallback() {
        let packet = stun_with_ufrag("1AY14D00E0R3J01A");
        let expected = NodeTransportAddress::new(TransportRoute::new(ShardId::new(7), 12345), 42);
        for (cluster, node, shards, accepted) in [
            (0xABC, 0x1234, 8, true),
            (1, 0x1234, 8, false),
            (0xABC, 1, 8, false),
            (0xABC, 0x1234, 7, false),
        ] {
            let mut demux = Demuxer::for_node(cluster, node, shards);
            let candidate = demux.demux(&batch(src(1234), packet.clone()));
            assert_eq!(candidate, accepted.then_some(expected));
            let shared = pulsebeam_steer::classify_bootstrap(
                &packet,
                pulsebeam_steer::NodeScope {
                    cluster_id: cluster,
                    node_id: node,
                    shard_count: shards,
                },
            );
            assert_eq!(
                matches!(shared, pulsebeam_steer::Bootstrap::Route { .. }),
                accepted
            );
            // A rejected bootstrap is still allowed to use previously learned affinity.
            demux.learn(src(1234), expected);
            assert_eq!(
                demux.demux(&batch(src(1234), packet.clone())),
                Some(expected)
            );
        }
    }

    #[test]
    fn established_cache_hits_do_not_parse_stun() {
        let mut demux = Demuxer::new();
        let (ufrag, expected) = address(1);
        let client = src(1234);
        assert_eq!(
            demux.demux(&batch(client, stun_with_ufrag(&ufrag.encode()))),
            Some(expected)
        );
        let other = UdpFlow {
            destination: "192.0.2.2:3478".parse().unwrap(),
            ..client
        };
        assert_eq!(demux.demux(&batch(other, vec![0x80, 0x60, 0, 1])), None);
        let (second, owner) = address(2);
        assert_eq!(
            demux.demux(&batch(other, stun_with_ufrag(&second.encode()))),
            Some(owner)
        );
        let parses = demux.work.stun_parses;
        assert_eq!(
            demux.demux(&batch(client, vec![0x80, 0x60, 0, 1])),
            Some(expected)
        );
        assert_eq!(demux.work.stun_parses, parses);
        assert_eq!(demux.work.cache_entries_examined, 0);
    }

    #[test]
    fn rebind_only_authenticates_the_current_incarnation() {
        let mut demux = Demuxer::new();
        let (_, first) = address(1);
        let next_epoch = NodeTransportAddress::new(first.route, first.epoch + 1);
        let (_, next_route) = address(2);
        let client = src(1234);
        for (previous, current) in [(first, next_epoch), (next_epoch, next_route)] {
            demux.learn(client, previous);
            demux.authenticate(client, previous);
            assert!(demux.aliases[demux.flows[&client]].authenticated);

            demux.learn(client, current);
            assert_eq!(demux.aliases[demux.flows[&client]].address, current);
            assert!(!demux.aliases[demux.flows[&client]].authenticated);
            demux.authenticate(client, previous);
            demux.unregister(previous);
            assert_eq!(demux.aliases[demux.flows[&client]].address, current);
            assert!(!demux.aliases[demux.flows[&client]].authenticated);
            demux.authenticate(client, current);
            assert!(demux.aliases[demux.flows[&client]].authenticated);
        }
    }

    #[test]
    fn global_cache_bound_evicts_one_provisional_entry_without_a_scan() {
        let mut demux = Demuxer::new();
        let client = |index| UdpFlow {
            source: SocketAddr::new(
                IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + u32::try_from(index).unwrap())),
                4000,
            ),
            ..src(0)
        };
        for index in 0..MAX_ADDR_ENTRIES {
            let (_, owner) = address(u32::try_from(index / MAX_ADDRS_PER_ROUTE).unwrap());
            demux.learn(client(index), owner);
        }
        let (_, first) = address(0);
        demux.authenticate(client(0), first);
        assert_eq!(demux.flows.len(), MAX_ADDR_ENTRIES);
        let before = demux.work.cache_entries_examined;
        let (_, next) = address(u32::try_from(MAX_ADDR_ENTRIES / MAX_ADDRS_PER_ROUTE).unwrap());
        demux.learn(client(MAX_ADDR_ENTRIES), next);
        assert_eq!(demux.flows.len(), MAX_ADDR_ENTRIES);
        assert_eq!(demux.cached(client(MAX_ADDR_ENTRIES)), Some(next));
        assert_eq!(demux.cached(client(0)), Some(first));
        assert_eq!(demux.cached(client(1)), None);
        assert_eq!(demux.work.cache_entries_examined, before + 1);
    }

    #[test]
    fn route_cache_bound_evicts_one_provisional_entry_and_unregister_clears_the_route() {
        let mut demux = Demuxer::new();
        let (_, owner) = address(1);
        let (_, other) = address(2);
        let first = 1000;
        let next = first + u16::try_from(MAX_ADDRS_PER_ROUTE).unwrap();
        for port in first..next {
            demux.learn(src(port), owner);
        }
        demux.learn(src(next + 1), other);
        demux.authenticate(src(first), owner);
        demux.learn(src(next), owner);
        assert_eq!(demux.cached(src(first)), Some(owner));
        assert_eq!(demux.cached(src(first + 1)), None);
        assert_eq!(demux.cached(src(next)), Some(owner));
        assert_eq!(demux.flows.len(), MAX_ADDRS_PER_ROUTE + 1);
        demux.unregister(owner);
        assert_eq!(demux.flows.len(), 1);
        assert_eq!(demux.routes.len(), 1);
        assert_eq!(demux.cached(src(next + 1)), Some(other));
    }
}
