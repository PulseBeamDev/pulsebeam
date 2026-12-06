//! Server-side QUIC ingress before a connection owns the packet. The caller
//! owns UDP, rate limits, TLS policy and the lifetime of each routing target.

use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    net::SocketAddr,
    time::{Instant, SystemTime},
};

use boring::{
    aead::{AeadCtx, Algorithm},
    error::ErrorStack,
    rand::rand_bytes,
};
use quiche::{Header, Type};

use crate::{
    quiche_driver::{ConnectionDriver, ConnectionId, ServerConfig},
    transport::UDP_PAYLOAD_BYTES,
};

const MTU: usize = UDP_PAYLOAD_BYTES as usize;
const MIN_INITIAL: usize = quiche::MIN_CLIENT_INITIAL_LEN;
const MIN_ORIGINAL_CID: usize = 8;
const CID_LEN: usize = pulsebeam_proto::NATIVE_QUIC_INITIAL_CID_BYTES;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const RETRY_INTEGRITY_LEN: usize = 16;
const TOKEN_TTL_MS: u64 = 10_000;

/// Local and remote UDP endpoints and an opaque caller-owned ingress identity.
/// Include a generation in `ingress` if a replacement listener must not accept
/// the previous listener's traffic. No path migration or rebinding is allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route {
    pub ingress: u64,
    pub local: SocketAddr,
    pub peer: SocketAddr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerCid([u8; CID_LEN]);

impl ServerCid {
    pub fn as_quiche(&self) -> ConnectionId<'_> {
        ConnectionId::from_ref(&self.0)
    }

    pub const fn as_bytes(&self) -> &[u8; CID_LEN] {
        &self.0
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        Some(Self(bytes.try_into().ok()?))
    }

    fn random(prefix: Option<u16>) -> Result<Self, ErrorStack> {
        let mut cid = [0; CID_LEN];
        rand_bytes(&mut cid)?;
        if let Some(prefix) = prefix {
            cid[..2].copy_from_slice(&prefix.to_be_bytes());
        }
        Ok(Self(cid))
    }
}

#[must_use]
pub enum Decision<T> {
    Drop,
    Forward(T),
    /// Exactly these bytes of the caller's reply buffer may be sent on the
    /// input route, once, subject to its rate and output budgets.
    Reply {
        len: usize,
    },
    Admit(ValidatedInitial),
}

/// An owned address proof for this exact datagram and route. The edge
/// revalidates it before creating a driver and registering its first CID.
pub struct ValidatedInitial {
    packet: Box<[u8]>,
    route: Route,
    version: u32,
    cid: ServerCid,
    original_cid: Option<ServerCid>,
    // Revalidate on commit so this decision cannot cross an edge instance or
    // outlive its proof while queued.
    token: Vec<u8>,
}

impl ValidatedInitial {
    pub const fn cid(&self) -> ServerCid {
        self.cid
    }

    pub const fn original_cid(&self) -> Option<ServerCid> {
        self.original_cid
    }

    pub(crate) const fn route(&self) -> Route {
        self.route
    }
}

#[derive(Debug)]
pub enum EdgeError {
    Capacity,
    AliasUnavailable,
    UnknownBinding,
    InvalidProof,
    Crypto(ErrorStack),
    Quiche(quiche::Error),
}

#[derive(Clone, Copy)]
struct Binding<T> {
    target: T,
    route: Route,
    retry_expires: Option<u64>,
}

enum Alias<T> {
    Live(Binding<T>),
    // A consumed Retry must not be able to recreate an alias after it retires.
    // Keep just its CID until the associated proof can no longer be accepted.
    Retired,
}

/// One routing authority. `T` must name a connection lifetime, not a reusable
/// slot. The alias limit includes live CIDs and unexpired Retry tombstones.
/// Creation makes a fresh token key; tokens are not transferable across edges.
pub struct ServerEdge<T> {
    key: AeadCtx,
    origin: Instant,
    now_ms: u64,
    max_aliases: usize,
    prefix: Option<u16>,
    aliases: HashMap<ServerCid, Alias<T>>,
    retired: BTreeSet<(u64, ServerCid)>,
}

impl<T: Copy + Eq> ServerEdge<T> {
    pub fn new(now: Instant, max_aliases: usize) -> Result<Self, ErrorStack> {
        Self::with_prefix(now, max_aliases, None)
    }

    pub fn with_prefix(
        now: Instant,
        max_aliases: usize,
        prefix: Option<u16>,
    ) -> Result<Self, ErrorStack> {
        let mut key = [0; 32];
        rand_bytes(&mut key)?;
        Ok(Self {
            key: AeadCtx::new_default_tag(&Algorithm::xchacha20_poly1305(), &key)?,
            origin: now,
            now_ms: 0,
            max_aliases,
            prefix,
            aliases: HashMap::new(),
            retired: BTreeSet::new(),
        })
    }

    /// Classify one whole UDP datagram. `reply` is the per-call byte budget;
    /// use an empty buffer to disable replies. No stateless reset is generated.
    pub fn decide(
        &mut self,
        now: Instant,
        route: Route,
        packet: &mut [u8],
        reply: &mut [u8],
    ) -> Decision<T> {
        self.observe(now);
        self.classify(route, packet, reply)
            .unwrap_or(Decision::Drop)
    }

    fn classify(
        &mut self,
        route: Route,
        packet: &mut [u8],
        reply: &mut [u8],
    ) -> Option<Decision<T>> {
        let len = packet.len();
        if len > MTU {
            return None;
        }
        let first = *packet.first()?;
        let reply = reply.get_mut(..reply.len().min(len))?;
        if first & 0x80 != 0 {
            let version = u32::from_be_bytes(packet.get(1..5)?.try_into().ok()?);
            if version == 0 {
                return None;
            }
            if !quiche::version_is_supported(version) {
                if len < MIN_INITIAL {
                    return None;
                }
                // The pinned Header parser assumes v1 packet types and fields
                // even for unknown versions. Only the invariant CIDs are safe
                // to interpret before Version Negotiation (RFC 8999).
                let (dcid, rest) = invariant_cid(packet.get(5..)?)?;
                let (scid, _) = invariant_cid(rest)?;
                if self.alias(dcid).is_some() {
                    return None;
                }
                let len = quiche::negotiate_version(
                    &ConnectionId::from_ref(scid),
                    &ConnectionId::from_ref(dcid),
                    reply,
                )
                .ok()?;
                return Some(Decision::Reply { len });
            }
        }
        if first & 0x40 == 0 {
            return None;
        }
        let header = Header::from_slice(packet, CID_LEN).ok()?;
        match header.ty {
            Type::Initial if len >= MIN_INITIAL => (),
            Type::Handshake | Type::Short => (),
            _ => return None,
        }

        if let Some(alias) = self.alias(&header.dcid) {
            return match alias {
                Alias::Live(binding)
                    if binding.route.ingress == route.ingress
                        && binding.route.local == route.local =>
                {
                    Some(Decision::Forward(binding.target))
                }
                _ => None,
            };
        }
        if header.ty != Type::Initial || self.aliases.len() >= self.max_aliases {
            return None;
        }
        if header.token.as_ref()?.is_empty() {
            if header.dcid.len() < MIN_ORIGINAL_CID {
                return None;
            }
            let len = self.retry(route, &header, reply)?;
            return Some(Decision::Reply { len });
        }
        let cid = ServerCid::parse(&header.dcid)?;
        let token = header.token?;
        let (_, original) = self.open_proof(route, header.version, cid, &token)?;
        Some(Decision::Admit(ValidatedInitial {
            packet: Box::from(packet),
            route,
            version: header.version,
            cid,
            original_cid: ServerCid::parse(&original),
            token,
        }))
    }

    /// Commit the proof, consume its Initial and publish its CID to `target`.
    /// Do not feed the same Initial to the returned driver again.
    pub fn admit(
        &mut self,
        now: Instant,
        observed_utc: SystemTime,
        initial: ValidatedInitial,
        target: T,
        config: &mut ServerConfig,
    ) -> Result<(ServerCid, ConnectionDriver), EdgeError> {
        let (cid, _, driver) = self.admit_authorized(now, observed_utc, initial, target, config)?;
        Ok((cid, driver))
    }

    pub(crate) fn admit_authorized<A: Copy + Eq>(
        &mut self,
        now: Instant,
        observed_utc: SystemTime,
        initial: ValidatedInitial,
        target: T,
        config: &mut ServerConfig,
    ) -> Result<(ServerCid, Option<ServerCid>, ConnectionDriver<A>), EdgeError> {
        self.observe(now);
        let ValidatedInitial {
            mut packet,
            route,
            version,
            cid,
            token,
            ..
        } = initial;
        let (expires, original) = self
            .open_proof(route, version, cid, &token)
            .ok_or(EdgeError::InvalidProof)?;
        if self.aliases.len() >= self.max_aliases {
            return Err(EdgeError::Capacity);
        }
        let Entry::Vacant(slot) = self.aliases.entry(cid) else {
            return Err(EdgeError::AliasUnavailable);
        };
        let mut driver = ConnectionDriver::accept(
            now,
            config,
            &cid.as_quiche(),
            Some(&original),
            None,
            route.local,
            route.peer,
        )
        .map_err(EdgeError::Quiche)?;
        driver
            .receive(now, observed_utc, &mut packet, route.peer, route.local)
            .map_err(EdgeError::Quiche)?;
        slot.insert(Alias::Live(Binding {
            target,
            route,
            retry_expires: Some(expires),
        }));
        Ok((cid, ServerCid::parse(&original), driver))
    }

    /// Publish a fresh alias for the exact live target before asking quiche to
    /// advertise it. Roll back the binding if quiche refuses the CID. The
    /// required NEW_CONNECTION_ID reset token is random and not kept by the edge.
    pub fn issue_alias<A: Copy + Eq>(
        &mut self,
        anchor: ServerCid,
        target: T,
        driver: &mut ConnectionDriver<A>,
    ) -> Result<ServerCid, EdgeError> {
        let Some(Alias::Live(binding)) = self.aliases.get(&anchor) else {
            return Err(EdgeError::UnknownBinding);
        };
        if binding.target != target || !driver.source_ids().any(|cid| *cid == anchor.as_quiche()) {
            return Err(EdgeError::UnknownBinding);
        }
        let route = binding.route;
        if self.aliases.len() >= self.max_aliases {
            return Err(EdgeError::Capacity);
        }
        let cid = ServerCid::random(self.prefix).map_err(EdgeError::Crypto)?;
        let Entry::Vacant(slot) = self.aliases.entry(cid) else {
            return Err(EdgeError::AliasUnavailable);
        };
        let mut reset_token = [0; 16];
        rand_bytes(&mut reset_token).map_err(EdgeError::Crypto)?;
        slot.insert(Alias::Live(Binding {
            target,
            route,
            retry_expires: None,
        }));
        if let Err(err) = driver.issue_source_id(&cid.as_quiche(), u128::from_be_bytes(reset_token))
        {
            self.aliases.remove(&cid);
            return Err(EdgeError::Quiche(err));
        }
        Ok(cid)
    }

    /// Exact local registration recheck after node dispatch. Peer address is
    /// deliberately not an input. A candidate still needs the owner's quiche
    /// path validation; this lookup is not application path authorization.
    pub fn live_target(&self, cid: ServerCid, ingress: u64) -> Option<T> {
        let Alias::Live(binding) = self.aliases.get(&cid)? else {
            return None;
        };
        (binding.route.ingress == ingress).then_some(binding.target)
    }

    /// Remove only the specified CID and only if it still names this target.
    /// Call for each quiche retirement event and for all live CIDs on teardown.
    pub fn retire(&mut self, now: Instant, cid: &ConnectionId<'_>, target: T) -> bool {
        self.observe(now);
        let Some(cid) = ServerCid::parse(cid) else {
            return false;
        };
        let Entry::Occupied(mut slot) = self.aliases.entry(cid) else {
            return false;
        };
        let Alias::Live(binding) = slot.get() else {
            return false;
        };
        if binding.target != target {
            return false;
        }
        if let Some(expires) = binding.retry_expires.filter(|expiry| *expiry > self.now_ms) {
            slot.insert(Alias::Retired);
            self.retired.insert((expires, cid));
        } else {
            slot.remove();
        }
        true
    }

    /// Reclaim at most `budget` expired tombstones. Call from the owning event
    /// loop; expiry checks themselves never depend on maintenance timing.
    pub fn reap(&mut self, now: Instant, budget: usize) -> usize {
        self.observe(now);
        for count in 0..budget {
            let Some(entry @ (expires, cid)) = self.retired.first().copied() else {
                return count;
            };
            if expires > self.now_ms {
                return count;
            }
            self.retired.remove(&entry);
            self.aliases.remove(&cid);
        }
        budget
    }

    fn observe(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.origin).as_millis();
        self.now_ms = self.now_ms.max(u64::try_from(elapsed).unwrap_or(u64::MAX));
    }

    fn alias(&self, cid: &[u8]) -> Option<&Alias<T>> {
        self.aliases.get(&ServerCid::parse(cid)?)
    }

    fn retry(&mut self, route: Route, header: &Header<'_>, reply: &mut [u8]) -> Option<usize> {
        let token_len = NONCE_LEN
            .saturating_add(TAG_LEN)
            .saturating_add(size_of::<u64>())
            .saturating_add(header.dcid.len())
            .saturating_add(1)
            .saturating_add(header.dcid.len());
        let reply_len = 7usize
            .saturating_add(header.scid.len())
            .saturating_add(CID_LEN)
            .saturating_add(token_len)
            .saturating_add(RETRY_INTEGRITY_LEN);
        let reply = reply.get_mut(..reply_len)?;
        let expires = self.now_ms.checked_add(TOKEN_TTL_MS)?;
        let cid = ServerCid::random(self.prefix).ok()?;
        if cid.0 == header.dcid.as_ref() || self.aliases.contains_key(&cid) {
            return None;
        }
        let mut nonce = [0; NONCE_LEN];
        rand_bytes(&mut nonce).ok()?;
        let mut tag = [0; TAG_LEN];
        let mut payload = [0; size_of::<u64>() + quiche::MAX_CONN_ID_LEN];
        let payload = payload.get_mut(..size_of::<u64>().saturating_add(header.dcid.len()))?;
        let (deadline, original) = payload.split_at_mut(size_of::<u64>());
        deadline.copy_from_slice(&expires.to_be_bytes());
        original.copy_from_slice(&header.dcid);
        let aad = proof_context(route, header.version, cid);
        self.key
            .seal_in_place_mut(&nonce, payload, &mut tag, &aad)
            .ok()?;
        // Repeat the original CID as a dispatch hint so the node can route a
        // Retry without per-response state. The final owner verifies it against
        // the authenticated original below before consuming the proof.
        let hint_len = [u8::try_from(header.dcid.len()).ok()?];
        let token = [&hint_len[..], header.dcid.as_ref(), &nonce, payload, &tag].concat();
        quiche::retry(
            &header.scid,
            &header.dcid,
            &cid.as_quiche(),
            &token,
            header.version,
            reply,
        )
        .ok()
    }

    fn open_proof(
        &mut self,
        route: Route,
        version: u32,
        cid: ServerCid,
        token: &[u8],
    ) -> Option<(u64, ConnectionId<'static>)> {
        let (hint, token) = invariant_cid(token)?;
        let (nonce, rest) = token.split_at_checked(NONCE_LEN)?;
        let (ciphertext, tag) = rest.split_last_chunk::<TAG_LEN>()?;
        let original_len = ciphertext.len().checked_sub(size_of::<u64>())?;
        if !(MIN_ORIGINAL_CID..=quiche::MAX_CONN_ID_LEN).contains(&original_len) {
            return None;
        }
        let mut payload = [0; size_of::<u64>() + quiche::MAX_CONN_ID_LEN];
        let payload = payload.get_mut(..ciphertext.len())?;
        payload.copy_from_slice(ciphertext);
        self.key
            .open_in_place_mut(nonce, payload, tag, &proof_context(route, version, cid))
            .ok()?;
        let (deadline, original) = payload.split_first_chunk::<{ size_of::<u64>() }>()?;
        let expires = u64::from_be_bytes(*deadline);
        if expires <= self.now_ms || hint != original {
            return None;
        }
        Some((expires, ConnectionId::from_vec(original.to_vec())))
    }
}

fn invariant_cid(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&len, rest) = bytes.split_first()?;
    rest.split_at_checked(usize::from(len))
}

// Authenticate the route, protocol version and Retry SCID as AEAD associated
// data, including socket family and IPv6 scope. Peer/local order is significant.
fn proof_context(route: Route, version: u32, cid: ServerCid) -> [u8; 8 + 4 + CID_LEN + 2 * 27] {
    let mut aad = [0; 8 + 4 + CID_LEN + 2 * 27];
    let (ingress, rest) = aad.split_at_mut(8);
    let (quic_version, rest) = rest.split_at_mut(4);
    let (source, rest) = rest.split_at_mut(CID_LEN);
    let (local, peer) = rest.split_at_mut(27);
    ingress.copy_from_slice(&route.ingress.to_be_bytes());
    quic_version.copy_from_slice(&version.to_be_bytes());
    source.copy_from_slice(&cid.0);
    encode_address(local, route.local);
    encode_address(peer, route.peer);
    aad
}

fn encode_address(out: &mut [u8], addr: SocketAddr) {
    let (family, rest) = out.split_at_mut(1);
    let (port, rest) = rest.split_at_mut(2);
    let (ip, rest) = rest.split_at_mut(16);
    let (flow, scope) = rest.split_at_mut(4);
    port.copy_from_slice(&addr.port().to_be_bytes());
    match addr {
        SocketAddr::V4(addr) => {
            family.copy_from_slice(&[4]);
            ip.copy_from_slice(&addr.ip().to_ipv6_mapped().octets());
        }
        SocketAddr::V6(addr) => {
            family.copy_from_slice(&[6]);
            ip.copy_from_slice(&addr.ip().octets());
            flow.copy_from_slice(&addr.flowinfo().to_be_bytes());
            scope.copy_from_slice(&addr.scope_id().to_be_bytes());
        }
    }
}

pub mod dispatch;

#[cfg(test)]
mod tests;
