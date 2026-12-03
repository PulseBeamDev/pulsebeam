use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
};

mod tuples;
use tuples::{Tuple, Tuples};

use arc_swap::ArcSwapOption;
use pulsebeam_runtime::{
    rt::{IngressKey, PreparedIngress},
    time::Instant,
};
use pulsebeam_steer::{IceUfrag, WireIceToken, stun};

use crate::{
    entity::ConnectionId,
    route::{NodeTransportAddress, ROUTE_QUARANTINE},
};

const PAGE_SIZE: usize = 256;
const PAGES: usize = 4096;
const TUPLES_PER_LEASE: usize = 16;

type Page = [Option<Entry>; PAGE_SIZE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    pub address: NodeTransportAddress,
    pub connection: ConnectionId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Addressed {
    pub target: Target,
    pub key: IngressKey,
    pub receiver: crate::id::ShardId,
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "immutable wire aliases share one prepared ingress lifetime"
)]
struct Binding {
    target: Target,
    ingress: std::sync::Arc<PreparedIngress>,
}

#[allow(
    clippy::disallowed_types,
    reason = "the controller creates a prepared lifetime before publishing aliases"
)]
impl Binding {
    fn new(target: Target) -> Option<Self> {
        Some(Self {
            target,
            ingress: std::sync::Arc::new(PreparedIngress::new(target.address.shard().index())?),
        })
    }

    fn addressed(&self) -> Option<Addressed> {
        Some(Addressed {
            target: self.target,
            key: self.ingress.key(),
            receiver: crate::id::ShardId::new(self.ingress.destination()?),
        })
    }
}

#[derive(Clone)]
struct Entry {
    epoch: u16,
    binding: Binding,
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "classifiers share immutable token pages published by one node controller"
)]
pub(crate) struct IceAliases {
    pages: std::sync::Arc<[ArcSwapOption<Page>]>,
    tuples: Tuples,
}

impl IceAliases {
    pub(crate) fn new() -> Self {
        Self {
            pages: (0..PAGES).map(|_| ArcSwapOption::empty()).collect(),
            tuples: Tuples::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn resolve_tuple(
        &self,
        source: SocketAddr,
        destination: SocketAddr,
    ) -> Option<Target> {
        self.resolve_addressed_tuple(source, destination)
            .map(|addressed| addressed.target)
    }

    pub(crate) fn resolve_addressed_tuple(
        &self,
        source: SocketAddr,
        destination: SocketAddr,
    ) -> Option<Addressed> {
        self.tuples.lookup(Tuple::new(source, destination))
    }

    fn page(&self, token: WireIceToken) -> Option<(&ArcSwapOption<Page>, usize)> {
        let index = usize::try_from(token.get()).ok()?;
        Some((self.pages.get(index / PAGE_SIZE)?, index % PAGE_SIZE))
    }

    /// `Ok(None)` is a STUN message without a server token, such as a response.
    /// A token that does not name a live alias must never use tuple fallback.
    pub(crate) fn resolve(
        &self,
        cluster_id: u16,
        node_id: u16,
        payload: &[u8],
    ) -> Result<Option<Target>, ()> {
        self.resolve_addressed(cluster_id, node_id, payload)
            .map(|result| result.map(|entry| entry.target))
    }

    pub(crate) fn resolve_addressed(
        &self,
        cluster_id: u16,
        node_id: u16,
        payload: &[u8],
    ) -> Result<Option<Addressed>, ()> {
        let Some(bytes) = stun::server_ufrag(payload) else {
            // STUN success and error responses set the high bit of the class.
            return if payload.first().is_some_and(|byte| byte & 1 != 0) {
                Ok(None)
            } else {
                Err(())
            };
        };
        let ufrag = IceUfrag::decode_ascii(bytes).ok_or(())?;
        if ufrag.cluster_id() != cluster_id || ufrag.node_id() != node_id {
            return Err(());
        }
        self.lookup_addressed(ufrag.token(), ufrag.epoch())
            .map(Some)
            .ok_or(())
    }

    #[cfg(test)]
    pub(crate) fn lookup(&self, token: WireIceToken, epoch: u16) -> Option<Target> {
        self.lookup_addressed(token, epoch)
            .map(|entry| entry.target)
    }

    fn lookup_addressed(&self, token: WireIceToken, epoch: u16) -> Option<Addressed> {
        let (page, offset) = self.page(token)?;
        let view = page.load();
        let entry = view.as_ref()?.get(offset)?.as_ref()?;
        if entry.epoch != epoch {
            return None;
        }
        entry.binding.addressed()
    }

    #[allow(
        clippy::disallowed_types,
        reason = "only the controller publishes replacement immutable pages"
    )]
    fn publish(&self, token: WireIceToken, entry: Option<Entry>) {
        let Some((page, offset)) = self.page(token) else {
            pulsebeam_runtime::fatal!("ICE alias slot must be within the node's namespace");
        };
        let mut contents = page
            .load()
            .as_deref()
            .cloned()
            .unwrap_or_else(|| std::array::from_fn(|_| None));
        let Some(slot) = contents.get_mut(offset) else {
            pulsebeam_runtime::fatal!("ICE alias slot must be within its page");
        };
        *slot = entry;
        page.store(
            contents
                .iter()
                .any(Option::is_some)
                .then(|| std::sync::Arc::new(contents)),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseState {
    Reserved,
    Live,
    Withdrawn,
}

struct Lease {
    token: WireIceToken,
    epoch: u16,
    binding: Binding,
    state: LeaseState,
    tuples: VecDeque<Tuple>,
}

pub(crate) struct IceAliasWriter {
    aliases: IceAliases,
    by_address: HashMap<NodeTransportAddress, Lease>,
    next: u32,
    retired: VecDeque<(Instant, WireIceToken, u16)>,
}

impl IceAliasWriter {
    pub(crate) fn new(aliases: IceAliases) -> Self {
        Self {
            aliases,
            by_address: HashMap::new(),
            next: 0,
            retired: VecDeque::new(),
        }
    }

    pub(crate) fn reserve(&mut self, target: Target, now: Instant) -> Option<(WireIceToken, u16)> {
        if self.by_address.contains_key(&target.address) {
            return None;
        }
        let binding = Binding::new(target)?;
        let (token, epoch) = if let Some(&(retired_at, token, epoch)) = self.retired.front()
            && now.saturating_duration_since(retired_at) >= ROUTE_QUARANTINE
        {
            self.retired.pop_front();
            (token, epoch)
        } else {
            let token = WireIceToken::from_raw(self.next);
            self.aliases.page(token)?;
            self.next = self.next.checked_add(1)?;
            (token, 0)
        };
        self.by_address.insert(
            target.address,
            Lease {
                token,
                epoch,
                binding,
                state: LeaseState::Reserved,
                tuples: VecDeque::new(),
            },
        );
        Some((token, epoch))
    }

    pub(crate) fn key(&self, target: Target) -> Option<IngressKey> {
        self.by_address
            .get(&target.address)
            .filter(|lease| lease.binding.target == target)
            .map(|lease| lease.binding.ingress.key())
    }

    /// The node publishes one immutable page to every classifier before
    /// exposing the answer. The target's transport owner is already installed.
    pub(crate) fn activate(&mut self, target: Target) -> bool {
        let Some(lease) = self
            .by_address
            .get_mut(&target.address)
            .filter(|lease| lease.binding.target == target)
        else {
            return false;
        };
        match lease.state {
            LeaseState::Withdrawn => false,
            LeaseState::Live => true,
            LeaseState::Reserved => {
                self.aliases.publish(
                    lease.token,
                    Some(Entry {
                        epoch: lease.epoch,
                        binding: lease.binding.clone(),
                    }),
                );
                lease.state = LeaseState::Live;
                true
            }
        }
    }

    pub(crate) fn authenticate_tuple(
        &mut self,
        source: SocketAddr,
        destination: SocketAddr,
        target: Target,
        now: Instant,
    ) -> bool {
        let tuple = Tuple::new(source, destination);
        let Some(lease) = self
            .by_address
            .get_mut(&target.address)
            .filter(|lease| lease.binding.target == target && lease.state == LeaseState::Live)
        else {
            return false;
        };
        if self
            .aliases
            .tuples
            .lookup(tuple)
            .is_some_and(|entry| entry.target == target)
        {
            return true;
        }
        if lease.tuples.len() == TUPLES_PER_LEASE
            && let Some(evicted) = lease.tuples.pop_front()
        {
            self.aliases.tuples.remove(evicted, target);
        }
        lease.tuples.push_back(tuple);
        if let Some((key, previous)) =
            self.aliases
                .tuples
                .install(tuple, lease.binding.clone(), now)
            && let Some(lease) = self.by_address.get_mut(&previous.address)
            && lease.binding.target == previous
        {
            lease.tuples.retain(|tuple| *tuple != key);
        }
        true
    }

    pub(crate) fn withdraw(&mut self, target: Target) {
        if let Some(lease) = self
            .by_address
            .get_mut(&target.address)
            .filter(|lease| lease.binding.target == target)
        {
            lease.binding.ingress.withdraw();
            if lease.state == LeaseState::Live {
                self.aliases.publish(lease.token, None);
            }
            for tuple in lease.tuples.drain(..) {
                self.aliases.tuples.remove(tuple, target);
            }
            lease.state = LeaseState::Withdrawn;
        }
    }

    pub(crate) fn retire(&mut self, address: NodeTransportAddress, now: Instant) {
        let Some(lease) = self.by_address.remove(&address) else {
            return;
        };
        lease.binding.ingress.withdraw();
        if lease.state == LeaseState::Live {
            self.aliases.publish(lease.token, None);
        }
        for tuple in lease.tuples {
            self.aliases.tuples.remove(tuple, lease.binding.target);
        }
        // An exhausted slot is never issued again, even after quarantine.
        if let Some(epoch) = lease.epoch.checked_add(1) {
            self.retired.push_back((now, lease.token, epoch));
        }
    }
}

#[cfg(test)]
pub(crate) fn fixture_stun_request(ufrag: IceUfrag) -> Vec<u8> {
    let mut packet = vec![0, 1, 0, 24, 0x21, 0x12, 0xa4, 0x42];
    packet.resize(20, 0);
    packet.extend_from_slice(&[0, 6, 0, 18]);
    packet.extend_from_slice(&ufrag.encode_ascii());
    packet.extend_from_slice(b":a\0\0");
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{id::ShardId, route::TransportRoute};

    fn target(shard: usize, slot: u32) -> Target {
        Target {
            address: NodeTransportAddress::new(TransportRoute::new(ShardId::new(shard), slot), 23),
            connection: ConnectionId::new(),
        }
    }

    fn stun((token, epoch): (WireIceToken, u16)) -> Vec<u8> {
        fixture_stun_request(IceUfrag::new(17, 19, token, epoch))
    }

    #[test]
    fn token_is_independent_of_placement_and_only_active_generation_resolves() {
        let aliases = IceAliases::new();
        let observer = aliases.clone();
        let mut writer = IceAliasWriter::new(aliases);
        let (first, second, reused) = (target(7, 41), target(3, 12), target(0, 21));
        let now = Instant::now();
        let token = writer.reserve(first, now).unwrap();
        let first_stun = stun(token);
        assert_eq!(token.0.get(), 0);
        assert_eq!(observer.resolve(17, 19, &first_stun), Err(()));
        writer.activate(first);
        assert_eq!(observer.resolve(17, 19, &first_stun), Ok(Some(first)));
        assert_eq!(observer.resolve(18, 19, &first_stun), Err(()));
        assert_eq!(observer.resolve(17, 20, &first_stun), Err(()));
        writer.withdraw(first);
        assert_eq!(observer.resolve(17, 19, &first_stun), Err(()));
        assert!(!writer.activate(first));
        writer.retire(first.address, now);
        let other = writer.reserve(second, now).unwrap();
        assert_ne!(other.0, token.0);
        writer.activate(second);
        let after = now.checked_add(ROUTE_QUARANTINE).unwrap();
        let live = writer.reserve(reused, after).unwrap();
        assert_eq!(live, (token.0, 1));
        writer.activate(reused);
        writer.retire(first.address, after);
        assert_eq!(observer.resolve(17, 19, &first_stun), Err(()));
        assert_eq!(observer.resolve(17, 19, &stun(live)), Ok(Some(reused)));
        assert_eq!(observer.resolve(17, 19, &stun(other)), Ok(Some(second)));
    }

    #[test]
    fn tuple_capacity_and_exact_retirement_preserve_other_bindings() {
        let aliases = IceAliases::new();
        let mut writer = IceAliasWriter::new(aliases.clone());
        let (first, replacement) = (target(0, 1), target(1, 2));
        let now = Instant::now();
        let first_stun = stun(writer.reserve(first, now).unwrap());
        assert!(writer.activate(first));
        writer.reserve(replacement, now).unwrap();
        assert!(writer.activate(replacement));
        let source = |port| SocketAddr::from(([192, 0, 2, 1], port));
        let local = SocketAddr::from(([198, 51, 100, 1], 3478));
        let other_local = SocketAddr::from(([198, 51, 100, 2], 3478));
        let last = u16::try_from(TUPLES_PER_LEASE).unwrap();
        for port in 0..=last {
            assert!(writer.authenticate_tuple(source(port), local, first, now));
        }
        assert_eq!(aliases.resolve_tuple(source(0), local), None);
        assert_eq!(aliases.resolve_tuple(source(1), local), Some(first));
        assert_eq!(aliases.resolve_tuple(source(last), other_local), None);
        let named = aliases
            .resolve_addressed(17, 19, &first_stun)
            .unwrap()
            .unwrap();
        assert_eq!(
            aliases.resolve_addressed_tuple(source(1), local),
            Some(named)
        );
        assert_eq!(Some(named.key), writer.key(first));
        assert!(writer.authenticate_tuple(source(last), local, replacement, now));
        assert!(writer.authenticate_tuple(source(last), other_local, replacement, now));
        writer.withdraw(first);
        assert_eq!(aliases.resolve(17, 19, &first_stun), Err(()));
        assert_eq!(aliases.resolve_tuple(source(1), local), None);
        assert_eq!(
            aliases.resolve_tuple(source(last), local),
            Some(replacement)
        );
        assert_eq!(
            aliases.resolve_tuple(source(last), other_local),
            Some(replacement)
        );
    }

    #[test]
    fn exhausted_generation_can_never_wrap() {
        let aliases = IceAliases::new();
        let mut writer = IceAliasWriter::new(aliases.clone());
        let now = Instant::now();
        let retired = now.checked_sub(ROUTE_QUARANTINE).unwrap();
        let token = WireIceToken::from_raw(0);
        writer.next = u32::try_from(PAGE_SIZE * PAGES).unwrap();
        writer.retired.push_back((retired, token, u16::MAX));
        let last = target(1, 1);
        assert_eq!(writer.reserve(last, now), Some((token, u16::MAX)));
        writer.activate(last);
        writer.retire(last.address, now);
        assert_eq!(aliases.resolve(17, 19, &stun((token, u16::MAX))), Err(()));
        let after = now.checked_add(ROUTE_QUARANTINE).unwrap();
        assert_eq!(writer.reserve(target(1, 2), after), None);
        assert_eq!(aliases.resolve(17, 19, &stun((token, 0))), Err(()));
    }
}
