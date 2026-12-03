use arrayvec::ArrayVec;
use pulsebeam_runtime::net;

use crate::{
    entity::ConnectionId,
    ice_aliases::{IceAliases, Target as IceTarget},
    route::{NodeTransportAddress, TransportRoute},
};

use ahash::{HashMap, HashMapExt};
use std::net::SocketAddr;

const MAX_ADDRS_PER_ROUTE: usize = 16;
const MAX_ADDR_ENTRIES: usize = MAX_ADDRS_PER_ROUTE * 4096;

#[derive(Debug, Clone, Copy, Default)]
struct LruList {
    head: Option<SocketAddr>,
    tail: Option<SocketAddr>,
    len: usize,
}

#[derive(Debug, Clone, Copy)]
struct CachedRoute {
    address: NodeTransportAddress,
    authenticated: bool,
    global_prev: Option<SocketAddr>,
    global_next: Option<SocketAddr>,
    route_prev: Option<SocketAddr>,
    route_next: Option<SocketAddr>,
}

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
struct DemuxWork {
    stun_sniffs: usize,
    stun_parses: usize,
    cache_entries_examined: usize,
}

pub struct Demuxer {
    addr_map: HashMap<SocketAddr, CachedRoute>,
    route_addrs: HashMap<TransportRoute, RouteLists>,
    unauthenticated: LruList,
    authenticated: LruList,
    cluster_id: u16,
    node_id: u16,
    aliases: Option<IceAliases>,
    #[cfg(test)]
    shard_count: u16,
    #[cfg(test)]
    work: DemuxWork,
}

#[derive(Debug, Clone, Copy, Default)]
struct RouteLists {
    unauthenticated: LruList,
    authenticated: LruList,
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
            addr_map: HashMap::new(),
            route_addrs: HashMap::new(),
            unauthenticated: LruList::default(),
            authenticated: LruList::default(),
            cluster_id,
            node_id,
            aliases: None,
            #[cfg(test)]
            shard_count,
            #[cfg(test)]
            work: DemuxWork::default(),
        }
    }

    fn list_mut(&mut self, authenticated: bool) -> &mut LruList {
        if authenticated {
            &mut self.authenticated
        } else {
            &mut self.unauthenticated
        }
    }

    fn route_list_mut(&mut self, route: TransportRoute, authenticated: bool) -> &mut LruList {
        let lists = self.route_addrs.entry(route).or_default();
        if authenticated {
            &mut lists.authenticated
        } else {
            &mut lists.unauthenticated
        }
    }

    fn unlink_global(&mut self, addr: SocketAddr) {
        let Some(entry) = self.addr_map.get(&addr).copied() else {
            debug_assert!(false, "the global LRU must point into the cache");
            return;
        };
        let list = self.list_mut(entry.authenticated);
        if list.head == Some(addr) {
            list.head = entry.global_next;
        }
        if list.tail == Some(addr) {
            list.tail = entry.global_prev;
        }
        list.len = list.len.saturating_sub(1);
        if let Some(prev) = entry.global_prev {
            if let Some(previous) = self.addr_map.get_mut(&prev) {
                previous.global_next = entry.global_next;
            } else {
                debug_assert!(false, "global LRU predecessor must be cached");
            }
        }
        if let Some(next) = entry.global_next {
            if let Some(next_entry) = self.addr_map.get_mut(&next) {
                next_entry.global_prev = entry.global_prev;
            } else {
                debug_assert!(false, "global LRU successor must be cached");
            }
        }
        if let Some(current) = self.addr_map.get_mut(&addr) {
            current.global_prev = None;
            current.global_next = None;
        }
    }

    fn link_global_front(&mut self, addr: SocketAddr, authenticated: bool) {
        let head = self.list_mut(authenticated).head;
        {
            let Some(entry) = self.addr_map.get_mut(&addr) else {
                debug_assert!(false, "a cached entry must exist before LRU linking");
                return;
            };
            entry.global_prev = None;
            entry.global_next = head;
        }
        if let Some(head) = head {
            if let Some(entry) = self.addr_map.get_mut(&head) {
                entry.global_prev = Some(addr);
            } else {
                debug_assert!(false, "global LRU head must be cached");
            }
        }
        let list = self.list_mut(authenticated);
        list.head = Some(addr);
        if list.tail.is_none() {
            list.tail = Some(addr);
        }
        list.len = list.len.saturating_add(1);
    }

    fn unlink_route(&mut self, addr: SocketAddr, route: TransportRoute) {
        let Some(entry) = self.addr_map.get(&addr).copied() else {
            debug_assert!(false, "the route LRU must point into the cache");
            return;
        };
        let list = self.route_list_mut(route, entry.authenticated);
        if list.head == Some(addr) {
            list.head = entry.route_next;
        }
        if list.tail == Some(addr) {
            list.tail = entry.route_prev;
        }
        list.len = list.len.saturating_sub(1);
        if let Some(prev) = entry.route_prev {
            if let Some(previous) = self.addr_map.get_mut(&prev) {
                previous.route_next = entry.route_next;
            } else {
                debug_assert!(false, "route LRU predecessor must be cached");
            }
        }
        if let Some(next) = entry.route_next {
            if let Some(next_entry) = self.addr_map.get_mut(&next) {
                next_entry.route_prev = entry.route_prev;
            } else {
                debug_assert!(false, "route LRU successor must be cached");
            }
        }
        if let Some(current) = self.addr_map.get_mut(&addr) {
            current.route_prev = None;
            current.route_next = None;
        }
        if self
            .route_addrs
            .get(&route)
            .is_some_and(|lists| lists.unauthenticated.len == 0 && lists.authenticated.len == 0)
        {
            self.route_addrs.remove(&route);
        }
    }

    fn link_route_front(&mut self, addr: SocketAddr, route: TransportRoute, authenticated: bool) {
        let head = self.route_list_mut(route, authenticated).head;
        {
            let Some(entry) = self.addr_map.get_mut(&addr) else {
                debug_assert!(false, "a cached entry must exist before route linking");
                return;
            };
            entry.route_prev = None;
            entry.route_next = head;
        }
        if let Some(head) = head {
            if let Some(entry) = self.addr_map.get_mut(&head) {
                entry.route_prev = Some(addr);
            } else {
                debug_assert!(false, "route LRU head must be cached");
            }
        }
        let list = self.route_list_mut(route, authenticated);
        list.head = Some(addr);
        if list.tail.is_none() {
            list.tail = Some(addr);
        }
        list.len = list.len.saturating_add(1);
    }

    fn touch(&mut self, addr: SocketAddr) {
        let Some(entry) = self.addr_map.get(&addr).copied() else {
            return;
        };
        self.unlink_global(addr);
        self.unlink_route(addr, entry.address.route);
        self.link_global_front(addr, entry.authenticated);
        self.link_route_front(addr, entry.address.route, entry.authenticated);
    }

    fn remove_entry(&mut self, addr: SocketAddr) -> Option<CachedRoute> {
        let entry = self.addr_map.get(&addr).copied()?;
        self.unlink_global(addr);
        self.unlink_route(addr, entry.address.route);
        let removed = self.addr_map.remove(&addr);
        debug_assert!(removed.is_some());
        removed
    }

    fn evict_global(&mut self) {
        let victim = self.unauthenticated.tail.or(self.authenticated.tail);
        let Some(victim) = victim else {
            debug_assert!(self.addr_map.is_empty());
            return;
        };
        #[cfg(test)]
        {
            self.work.cache_entries_examined = self.work.cache_entries_examined.saturating_add(1);
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_work("cache_entries_examined", 1);
        let _ = self.remove_entry(victim);
        metrics::counter!("demux_addr_cache_evicted").increment(1);
    }

    fn evict_route(&mut self, route: TransportRoute) {
        let victim = self
            .route_addrs
            .get(&route)
            .and_then(|lists| lists.unauthenticated.tail.or(lists.authenticated.tail));
        let Some(victim) = victim else {
            debug_assert!(false, "a full route cache must have an entry");
            return;
        };
        #[cfg(test)]
        {
            self.work.cache_entries_examined = self.work.cache_entries_examined.saturating_add(1);
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_work("cache_entries_examined", 1);
        let _ = self.remove_entry(victim);
        metrics::counter!("demux_route_addrs_evicted").increment(1);
    }

    pub fn unregister(&mut self, address: NodeTransportAddress) -> Vec<SocketAddr> {
        let Some(lists) = self.route_addrs.get(&address.route).copied() else {
            return Vec::new();
        };
        let mut freed = ArrayVec::<SocketAddr, MAX_ADDRS_PER_ROUTE>::new();
        for mut next in [lists.unauthenticated.head, lists.authenticated.head] {
            while let Some(addr) = next {
                let Some(entry) = self.addr_map.get(&addr).copied() else {
                    debug_assert!(false, "route-local LRU must point into the cache");
                    break;
                };
                next = entry.route_next;
                if entry.address == address {
                    self.remove_entry(addr);
                    freed.push(addr);
                }
            }
        }
        freed.into_iter().collect()
    }

    pub(super) fn set_ice_aliases(&mut self, aliases: IceAliases) {
        self.aliases = Some(aliases);
    }

    pub(super) fn resolve_tcp(&self, payload: &[u8]) -> Result<Option<IceTarget>, ()> {
        let Some(aliases) = &self.aliases else {
            return Ok(None);
        };
        aliases
            .resolve(self.cluster_id, self.node_id, payload)?
            .map(Some)
            .ok_or(())
    }

    #[cfg(test)]
    fn demux(&mut self, batch: &net::RecvPacketBatch) -> Option<NodeTransportAddress> {
        self.resolve(batch).map(|(address, _)| address)
    }

    pub(super) fn resolve(
        &mut self,
        batch: &net::RecvPacketBatch,
    ) -> Option<(NodeTransportAddress, Option<ConnectionId>)> {
        let src = batch.src;
        #[cfg(test)]
        {
            self.work.stun_sniffs = self.work.stun_sniffs.saturating_add(1);
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_work("stun_sniffs", 1);
        if !pulsebeam_steer::stun::is_stun(batch.data()) {
            return self.cached(src).map(|address| (address, None));
        }

        #[cfg(test)]
        {
            self.work.stun_parses = self.work.stun_parses.saturating_add(1);
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_work("stun_parses", 1);
        if let Some(aliases) = &self.aliases {
            return match aliases.resolve(self.cluster_id, self.node_id, batch.data()) {
                Ok(Some(target)) => Some((target.address, Some(target.connection))),
                Ok(None) => self.cached(src).map(|address| (address, None)),
                Err(()) => None,
            };
        }
        #[cfg(test)]
        return self.legacy_bootstrap(batch).map(|address| (address, None));
        #[cfg(not(test))]
        None
    }

    #[cfg(test)]
    fn legacy_bootstrap(&mut self, batch: &net::RecvPacketBatch) -> Option<NodeTransportAddress> {
        let src = batch.src;
        use crate::id::ShardId;
        match pulsebeam_steer::classify_bootstrap(
            batch.data(),
            pulsebeam_steer::NodeScope {
                cluster_id: self.cluster_id,
                node_id: self.node_id,
                shard_count: self.shard_count,
            },
        ) {
            pulsebeam_steer::Bootstrap::Route { shard, slot, epoch } => {
                let address = NodeTransportAddress::new(
                    TransportRoute::new(ShardId::new(usize::from(shard)), slot),
                    epoch,
                );
                if self
                    .addr_map
                    .get(&src)
                    .is_some_and(|entry| entry.address == address)
                {
                    self.touch(src);
                    return Some(address);
                }
                self.forget(src);
                self.admit(src, address, false);
                Some(address)
            }
            pulsebeam_steer::Bootstrap::NotStun | pulsebeam_steer::Bootstrap::Reject(_) => {
                self.cached(src)
            }
        }
    }

    fn cached(&mut self, src: SocketAddr) -> Option<NodeTransportAddress> {
        let address = self.addr_map.get(&src).map(|entry| entry.address)?;
        self.touch(src);
        Some(address)
    }

    pub fn learn(&mut self, src: SocketAddr, address: NodeTransportAddress) {
        if self.aliases.is_some() {
            return;
        }
        match self.addr_map.get(&src).copied() {
            Some(entry) if entry.address.route == address.route => {
                let authenticated = entry.authenticated && entry.address.epoch == address.epoch;
                self.unlink_global(src);
                self.unlink_route(src, address.route);
                if let Some(entry) = self.addr_map.get_mut(&src) {
                    entry.address = address;
                    entry.authenticated = authenticated;
                }
                self.link_global_front(src, authenticated);
                self.link_route_front(src, address.route, authenticated);
            }
            Some(_) => {
                self.forget(src);
                self.admit(src, address, false);
            }
            None => self.admit(src, address, false),
        }
    }

    pub fn authenticate(&mut self, src: SocketAddr, address: NodeTransportAddress) {
        match self.addr_map.get(&src).copied() {
            Some(entry) if pulsebeam_steer::ownership::owns(Some(&entry.address), &address) => {
                if !entry.authenticated {
                    self.unlink_global(src);
                    self.unlink_route(src, address.route);
                    if let Some(entry) = self.addr_map.get_mut(&src) {
                        entry.authenticated = true;
                    }
                    self.link_global_front(src, true);
                    self.link_route_front(src, address.route, true);
                } else {
                    self.touch(src);
                }
            }
            _ if self.aliases.is_some() => {
                self.forget(src);
                self.admit(src, address, true);
            }
            Some(_) | None => {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_routing_counter("demux_authentication_stale");
            }
        }
    }

    fn forget(&mut self, src: SocketAddr) {
        let _ = self.remove_entry(src);
    }

    fn admit(&mut self, src: SocketAddr, address: NodeTransportAddress, authenticated: bool) {
        if self.addr_map.len() >= MAX_ADDR_ENTRIES {
            self.evict_global();
        }
        let route_len = self.route_addrs.get(&address.route).map_or(0, |lists| {
            lists
                .unauthenticated
                .len
                .saturating_add(lists.authenticated.len)
        });
        if route_len >= MAX_ADDRS_PER_ROUTE {
            self.evict_route(address.route);
        }
        let route_len = self.route_addrs.get(&address.route).map_or(0, |lists| {
            lists
                .unauthenticated
                .len
                .saturating_add(lists.authenticated.len)
        });
        if route_len >= MAX_ADDRS_PER_ROUTE {
            debug_assert!(false, "route eviction must free a cache slot");
            return;
        }
        let previous = self.addr_map.insert(
            src,
            CachedRoute {
                address,
                authenticated,
                global_prev: None,
                global_next: None,
                route_prev: None,
                route_next: None,
            },
        );
        debug_assert!(previous.is_none());
        self.link_global_front(src, authenticated);
        self.link_route_front(src, address.route, authenticated);
    }
}

impl Default for Demuxer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control::ufrag::IceUfrag, id::ShardId};
    use pulsebeam_runtime::net::{RecvPacketBatch, Transport};
    use std::net::{IpAddr, Ipv4Addr};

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

    fn batch(src: SocketAddr, data: Vec<u8>) -> RecvPacketBatch {
        let len = data.len();
        RecvPacketBatch {
            src,
            dst: "0.0.0.0:0".parse().unwrap(),
            buf: data,
            stride: len,
            len,
            transport: Transport::Udp(pulsebeam_runtime::net::UdpMode::Scalar),
            received_at: pulsebeam_runtime::net::ReceiveTime::now(),
            ecn: None,
            offset: 0,
        }
    }

    fn src(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4)), port)
    }

    fn address(slot: u32) -> (IceUfrag, NodeTransportAddress) {
        let route = TransportRoute::new(ShardId::new(3), slot);
        let epoch = 7;
        (
            IceUfrag::for_legacy_transport(0, 0, route, epoch),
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
    fn named_stale_alias_cannot_use_the_authenticated_tuple() {
        let aliases = IceAliases::new();
        let mut writer = crate::ice_aliases::IceAliasWriter::new(aliases.clone());
        let mut demux = Demuxer::new();
        demux.set_ice_aliases(aliases);
        let client = src(1234);
        let (_, address) = address(1);
        let target = IceTarget {
            address,
            connection: ConnectionId::new(),
        };
        let now = pulsebeam_runtime::time::Instant::now();
        let (token, epoch) = writer.reserve(target, now).unwrap();
        writer.activate(target);
        let ufrag = IceUfrag::new(0, 0, token, epoch).encode();
        let packet = batch(client, stun_with_ufrag(&ufrag));
        let media = batch(client, vec![0x80, 0x60, 0, 1]);

        assert_eq!(
            demux.resolve(&packet),
            Some((address, Some(target.connection)))
        );
        assert_eq!(demux.resolve(&media), None);
        demux.authenticate(client, address);
        assert_eq!(demux.resolve(&media), Some((address, None)));
        writer.retire(address, now);
        assert_eq!(demux.resolve(&packet), None);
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
            assert!(demux.addr_map[&client].authenticated);

            demux.learn(client, current);
            assert_eq!(demux.addr_map[&client].address, current);
            assert!(!demux.addr_map[&client].authenticated);
            demux.authenticate(client, previous);
            assert_eq!(demux.addr_map[&client].address, current);
            assert!(!demux.addr_map[&client].authenticated);
            demux.authenticate(client, current);
            assert!(demux.addr_map[&client].authenticated);
        }
    }

    #[test]
    fn late_unregister_preserves_cached_ingress_for_the_reused_slot() {
        let mut demux = Demuxer::new();
        let (_, retired) = address(1);
        let current = NodeTransportAddress::new(retired.route, retired.epoch + 1);
        let old_peer = src(1234);
        let current_peer = src(1235);
        demux.learn(old_peer, retired);
        demux.learn(current_peer, current);
        demux.authenticate(old_peer, retired);
        demux.authenticate(current_peer, current);

        assert_eq!(demux.unregister(retired), [old_peer]);
        assert_eq!(demux.demux(&batch(old_peer, vec![0x80, 0x60, 0, 1])), None);
        assert_eq!(
            demux.demux(&batch(current_peer, vec![0x80, 0x60, 0, 1])),
            Some(current)
        );
    }

    #[test]
    fn global_cache_bound_evicts_one_provisional_entry_without_a_scan() {
        let mut demux = Demuxer::new();
        let client = |index| {
            SocketAddr::new(
                IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + u32::try_from(index).unwrap())),
                4000,
            )
        };
        for index in 0..MAX_ADDR_ENTRIES {
            let (_, owner) = address(u32::try_from(index / MAX_ADDRS_PER_ROUTE).unwrap());
            demux.learn(client(index), owner);
        }
        let (_, first) = address(0);
        demux.authenticate(client(0), first);
        assert_eq!(demux.addr_map.len(), MAX_ADDR_ENTRIES);
        let before = demux.work.cache_entries_examined;
        let (_, next) = address(u32::try_from(MAX_ADDR_ENTRIES / MAX_ADDRS_PER_ROUTE).unwrap());
        demux.learn(client(MAX_ADDR_ENTRIES), next);
        assert_eq!(demux.addr_map.len(), MAX_ADDR_ENTRIES);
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
        assert_eq!(demux.addr_map.len(), MAX_ADDRS_PER_ROUTE + 1);
        assert_eq!(demux.unregister(owner).len(), MAX_ADDRS_PER_ROUTE);
        assert_eq!(demux.addr_map.len(), 1);
        assert_eq!(demux.route_addrs.len(), 1);
        assert_eq!(demux.cached(src(next + 1)), Some(other));
    }
}
