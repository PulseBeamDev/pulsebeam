//! Per-hop downstream demand. The signed row identifies the origin and source
//! binding. The ACK is for the adjacent receiver, not for the origin or an
//! arbitrary downstream hop. No transit is installed by decoding this frame.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU32,
    time::{Duration, SystemTime},
};

use pulsebeam_link::NetworkId;
use pulsebeam_proto::state::Track;
use pulsebeam_runtime::time::Instant;
use serde::{Deserialize, Serialize};

use crate::control::{
    controller::{
        ControllerActor,
        ownership::receipt::{Authority, PeerTrust},
        peer_ownership::relay::{
            self,
            fabric::{WanLiveRouteAck, WireWanLiveRouteAck},
            wan_send::{Plan, RegionalGrant, SendPermit, Sends},
            wan_source::WanSource,
        },
    },
    link::Links as MediaLinks,
    native::track_descriptor,
};

use super::{
    Connected, Link, Member, RegionTree,
    forwarding::{Links, Router},
    frames::{Frame, HOPS, Request},
    media_client::Demand,
    media_permit::{self, permit_check},
    media_read::Row,
};

mod protection;
#[cfg(test)]
mod tests;

pub(super) use protection::ProtectionPath;

const RENEW: Duration = Duration::from_millis(250);
const TTL: Duration = Duration::from_secs(1);
const MAX_BYTES: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    row: Row,
    ack: WireWanLiveRouteAck,
    visited: Vec<Member>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protection: Option<ProtectionPath>,
}

pub(super) fn encode(
    row: Row,
    ack: WanLiveRouteAck,
    visited: Vec<Member>,
    protection: Option<ProtectionPath>,
) -> Option<Box<[u8]>> {
    if !(1..=HOPS as usize).contains(&visited.len()) {
        return None;
    }
    let bytes = serde_json::to_vec(&Wire {
        row,
        ack: ack.into(),
        visited,
        protection,
    })
    .ok()?;
    (bytes.len() <= MAX_BYTES).then_some(bytes.into_boxed_slice())
}

#[derive(Clone, Copy)]
pub(super) struct Permit<'a> {
    pub(super) source: WanSource,
    pub(super) descriptor: &'a Track,
    pub(super) signed: &'a [u8],
    pub(super) issued_ms: u64,
    pub(super) expires: Instant,
}

impl<'a> From<&'a Lease> for Permit<'a> {
    fn from(lease: &'a Lease) -> Self {
        Self {
            source: lease.source,
            descriptor: &lease.descriptor,
            signed: &lease.permit,
            issued_ms: lease.issued_ms,
            expires: if lease.protection.is_some() {
                lease.expires
            } else {
                lease.permit_deadline
            },
        }
    }
}

impl<'a> From<&'a Demand> for Permit<'a> {
    fn from(demand: &'a Demand) -> Self {
        Self {
            source: demand.source,
            descriptor: &demand.descriptor,
            signed: &demand.permit,
            issued_ms: demand.issued_ms,
            expires: demand.expires,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Announcement {
    pub(super) upstream: Edge,
    pub(super) origin: Member,
    pub(super) border: Option<(Member, Member)>,
    pub(super) budget: u8,
    pub(super) attempt: u8,
    pub(super) ack: WanLiveRouteAck,
}

struct Sent {
    route: Announcement,
    issued_ms: u64,
    renew_at: Instant,
}

#[derive(Default)]
pub(super) struct Renewal(Option<Sent>);

impl Renewal {
    pub(super) fn retain(
        &mut self,
        upstream: Edge,
        media_binding: Option<pulsebeam_core::fabric::wan::MediaBinding>,
        updates: &mut Vec<Update>,
        now: Instant,
    ) {
        if self.0.as_ref().is_some_and(|sent| {
            sent.route.upstream != upstream || Some(sent.route.ack.media_binding) != media_binding
        }) {
            self.withdraw(updates, now);
        }
    }

    pub(super) fn announce(
        &mut self,
        route: Announcement,
        permit: Permit<'_>,
        visited: &[Member],
        protection: Option<&ProtectionPath>,
        now: Instant,
        updates: &mut Vec<Update>,
    ) -> Option<()> {
        if self.0.as_ref().is_some_and(|sent| {
            sent.route == route && sent.issued_ms == permit.issued_ms && now < sent.renew_at
        }) {
            return Some(());
        }
        let renew_at = now.checked_add(RENEW)?;
        let body = encode(
            Row::new(permit.descriptor, permit.signed.into()),
            route.ack,
            visited.to_vec(),
            protection.cloned(),
        )?;
        self.0 = Some(Sent {
            route,
            issued_ms: permit.issued_ms,
            renew_at,
        });
        updates.push(Update {
            route,
            body,
            expires: permit.expires.min(renew_at),
        });
        Some(())
    }

    pub(super) fn withdraw(&mut self, updates: &mut Vec<Update>, now: Instant) {
        if let Some(Sent { route, .. }) = self.0.take()
            && let Some(body) = withdraw(route.ack)
            && let Some(expires) = now.checked_add(RENEW)
        {
            updates.push(Update {
                route,
                body,
                expires,
            });
        }
    }
}

pub(super) struct Update {
    route: Announcement,
    body: Box<[u8]>,
    expires: Instant,
}

impl Update {
    pub(super) fn send(self, router: &Router<'_, Connected<'_>>) {
        let request = Request {
            target: self.route.origin,
            border: self.route.border,
            budget: self.route.budget,
            attempt: self.route.attempt,
            payload: &self.body,
        };
        if let Some(frame) = Frame::Branch(request).encode() {
            router
                .links
                .send(self.route.upstream.link, frame, self.expires);
        }
    }
}

// Renewals are JSON objects; zero distinguishes a compact exact-ACK withdrawal.
const WITHDRAW: u8 = 0;

pub(super) fn withdraw(ack: WanLiveRouteAck) -> Option<Box<[u8]>> {
    let mut bytes = vec![WITHDRAW];
    serde_json::to_writer(&mut bytes, &WireWanLiveRouteAck::from(ack)).ok()?;
    Some(bytes.into_boxed_slice())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Edge {
    pub(super) link: Link,
    pub(super) network: NetworkId,
}

pub(super) struct Lease {
    pub(super) source: WanSource,
    pub(super) descriptor: Track,
    pub(super) permit: Box<[u8]>,
    pub(super) ack: WanLiveRouteAck,
    pub(super) downstream: Edge,
    pub(super) visited: Vec<Member>,
    pub(super) border: Option<(Member, Member)>,
    pub(super) attempt: u8,
    pub(super) expires: Instant,
    pub(super) issued_ms: u64,
    wall_expiry_ms: u64,
    pub(super) permit_deadline: Instant,
    pub(super) protection: Option<ProtectionPath>,
}

impl Lease {
    fn verify(
        tree: &RegionTree,
        local: Member,
        downstream: Edge,
        request: Request<'_>,
        now: Instant,
        wall: SystemTime,
    ) -> Option<Self> {
        let Wire {
            row,
            ack,
            visited,
            protection,
        } = serde_json::from_slice(request.payload).ok()?;
        let path = permit_check::path_header(
            visited.len(),
            request.budget,
            HOPS,
            visited.last().copied() == Some(downstream.link.member),
        )?
        .check(valid_path(tree, local, request.target, &visited))?;
        let ack = ack.decode()?;
        if protection.as_ref().is_some_and(|path| {
            request.border.is_some() || !path.matches_hop(tree, local, request.target, &visited)
        }) {
            return None;
        }
        let descriptor = row.descriptor()?;
        let (endpoint, track) = media_permit::source_name(ack.room.project, &descriptor)?;
        let permit = media_permit::verify(
            tree,
            request.target,
            endpoint,
            track,
            &descriptor,
            &row.permit,
            wall,
        )
        .map(|permit| (permit, permit.lifetime, permit.source.matches_ack(ack)));
        let (permit, ttl_ms) = permit_check::permit_check(path, permit)?;
        if protection.is_some() && !supports_protection(permit.source, &descriptor) {
            return None;
        }
        let permit_deadline = now.checked_add(Duration::from_millis(ttl_ms))?;
        Some(Self {
            source: permit.source,
            descriptor,
            permit: row.permit,
            ack,
            downstream,
            visited,
            border: request.border,
            attempt: request.attempt,
            expires: permit_deadline.min(now.checked_add(TTL)?),
            issued_ms: permit.issued_ms,
            wall_expiry_ms: permit.expires_ms,
            permit_deadline,
            protection,
        })
    }
}

pub(super) fn supports_protection(source: WanSource, descriptor: &Track) -> bool {
    let emission = source.publisher.emission;
    emission.profile() == pulsebeam_core::fabric::Profile::H264
        && emission.carries_video_dd()
        && matches!(&descriptor.kind, Some(pulsebeam_proto::state::track::Kind::Video(video)) if video.guarantees_video_dd)
}

fn valid_path(tree: &RegionTree, local: Member, origin: Member, visited: &[Member]) -> bool {
    let mut seen = BTreeSet::from([local, origin]);
    if !visited.iter().all(|&member| seen.insert(member)) {
        return false;
    }
    let Some(target_region) = tree.region(origin) else {
        return false;
    };
    visited
        .iter()
        .copied()
        .zip(visited.iter().copied().skip(1).chain([local]))
        .all(|(from, to)| {
            tree.adjacency(from, to).is_some_and(|edge| {
                !edge.is_border()
                    || tree.next_region(edge.local_region, target_region) == Some(edge.peer_region)
            })
        })
}

// Ordinary demand can aggregate to one receive; protected legs are keyed by
// the additional exact downstream binding and never feed ordinary aggregation.
type BranchKey = (Member, Member, relay::Key, Option<NonZeroU32>);

#[derive(Default)]
pub(super) struct Leases {
    inner: BTreeMap<BranchKey, Lease>,
}

impl Leases {
    pub(super) fn receive(
        &mut self,
        tree: &RegionTree,
        local: Member,
        from: Edge,
        request: Request<'_>,
        now: Instant,
        wall: SystemTime,
    ) -> Option<&Lease> {
        if request.payload.len() > MAX_BYTES {
            return None;
        }
        if let Some(body) = request.payload.strip_prefix(&[WITHDRAW]) {
            if let Some(ack) = serde_json::from_slice::<WireWanLiveRouteAck>(body)
                .ok()
                .and_then(WireWanLiveRouteAck::decode)
            {
                for leg in [None, Some(ack.media_binding.ssrc())] {
                    let key = (
                        from.link.member,
                        request.target,
                        relay::Key::new(ack.room, ack.publication),
                        leg,
                    );
                    if self.inner.get(&key).is_some_and(|lease| {
                        lease.downstream.link == from.link
                            && lease.downstream.network == from.network
                            && lease.ack == ack
                    }) {
                        self.inner.remove(&key);
                    }
                }
            }
            return None;
        }
        let mut lease = Lease::verify(tree, local, from, request, now, wall)?;
        let key = (
            from.link.member,
            request.target,
            lease.source.scope(),
            lease
                .protection
                .as_ref()
                .map(|_| lease.ack.media_binding.ssrc()),
        );
        if self.inner.iter().any(|(other, current)| {
            &key != other
                && current.downstream.network == from.network
                && current.ack.media_binding.ssrc() == lease.ack.media_binding.ssrc()
        }) {
            return None;
        }
        if let Some(current) = self.inner.get(&key) {
            if lease.issued_ms < current.issued_ms
                || current.protection != lease.protection
                || (lease.protection.is_some()
                    && (current.ack != lease.ack
                        || current.downstream.link != from.link
                        || current.downstream.network != from.network))
            {
                return None;
            }
            if lease.issued_ms == current.issued_ms
                && lease.wall_expiry_ms == current.wall_expiry_ms
            {
                lease.permit_deadline = lease.permit_deadline.min(current.permit_deadline);
                lease.expires = lease.expires.min(lease.permit_deadline);
            }
        } else if self.inner.len() >= relay::LIMIT {
            return None;
        }
        self.inner.insert(key, lease);
        self.inner.get(&key)
    }

    pub(super) fn withdraw_member(&mut self, member: Member) {
        self.inner.retain(|_, lease| {
            lease.source.origin != Some(member)
                && lease.downstream.link.member != member
                && !lease.visited.contains(&member)
        });
    }

    pub(super) fn expire(&mut self, now: Instant, wall: SystemTime) {
        let wall = media_permit::unix_millis(wall);
        self.inner.retain(|_, lease| {
            now < lease.expires && wall.is_some_and(|wall| wall < lease.wall_expiry_ms)
        });
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Lease> {
        self.inner
            .values()
            .filter(|lease| lease.protection.is_none())
    }

    pub(super) fn protected(&self) -> impl Iterator<Item = &Lease> {
        self.inner
            .values()
            .filter(|lease| lease.protection.is_some())
    }
}

pub(super) type Outputs<'a> = HashMap<NetworkId, Plan<'a>>;

#[derive(Default)]
pub(super) struct BranchSends {
    peers: HashMap<NetworkId, Sends>,
}

impl BranchSends {
    pub(super) fn retired(&self, peer: NetworkId, label: NonZeroU32) -> bool {
        self.peers
            .get(&peer)
            .is_some_and(|sends| sends.retired(label))
    }

    pub(super) fn announce_paths<'a>(
        &mut self,
        router: &Router<'_, Connected<'_>>,
        leases: impl Iterator<Item = &'a Lease>,
        links: &MediaLinks,
        now: Instant,
    ) {
        for lease in leases {
            let edge = lease.downstream;
            if let Some(sends) = self.peers.get_mut(&edge.network)
                && let Some((input, expires)) =
                    sends.poll_path_input(lease.ack, edge.link.stream, now, RENEW)
                && let Some(path) = links
                    .routed_wan_lineage(input, now)
                    .and_then(|path| path.extend(router.local.node))
                    .filter(|path| path.can_send_to(edge.link.member.node))
                && let Some(frame) =
                    Frame::BranchPath(lease.ack.media_binding.ssrc(), path).encode()
            {
                router
                    .links
                    .send(edge.link, frame, expires.min(lease.expires));
            }
        }
    }

    pub(super) fn live_output(
        &self,
        actor: &ControllerActor,
        peer: NetworkId,
        label: NonZeroU32,
        incarnation: std::num::NonZeroU64,
        now: Instant,
    ) -> Option<&crate::link::wan_host::WanTx> {
        self.peers
            .get(&peer)?
            .live_output(actor, peer, label, incarnation, now)
    }

    pub(super) fn step<'a>(
        &mut self,
        actor: &mut ControllerActor,
        local: Member,
        leases: &'a Leases,
        mut desired: Outputs<'a>,
        now: Instant,
        wall: SystemTime,
    ) {
        let authority = actor.receipt_trust.as_ref();
        let wall_ms = media_permit::unix_millis(wall);
        let admitting = wall_ms.is_some() && authority.is_some_and(Authority::ready);
        if let (Some(authority), Some(wall_ms)) = (authority, wall_ms) {
            for lease in leases
                .iter()
                .chain(leases.protected())
                .filter(|lease| lease.source.origin == Some(local))
            {
                let Some(publisher) = media_permit::live_publisher(actor, lease.source, wall)
                else {
                    continue;
                };
                if track_descriptor(publisher.track).as_ref() != Some(&lease.descriptor) {
                    continue;
                }
                // Local receipt coverage can outlive a peer's view, but cannot
                // override a known retirement or a blocked authority epoch.
                if !admitting
                    && !matches!(authority, Authority::Provisioned(trust) if {
                        let unix_now = wall_ms / 1_000;
                        authority.check_recovery(
                            trust.issuer(), publisher.endpoint, publisher.claim, unix_now, unix_now,
                        ).is_ok()
                    })
                {
                    continue;
                }
                let Some(until) = now.checked_add(Duration::from_millis(
                    publisher.expires_ms.saturating_sub(wall_ms),
                )) else {
                    continue;
                };
                let protected_wire_bps = lease.protection.as_ref().map(ProtectionPath::wire_bps);
                let expires = if protected_wire_bps.is_some() {
                    lease.expires
                } else {
                    lease.permit_deadline
                }
                .min(until);
                let permit = SendPermit {
                    source: &lease.source,
                    ack: lease.ack,
                    protected_wire_bps,
                    regional: Some(RegionalGrant {
                        claim: publisher.claim,
                        downstream: lease.downstream.link.member,
                        stream: lease.downstream.link.stream,
                    }),
                };
                desired
                    .entry(lease.downstream.network)
                    .or_default()
                    .publisher(actor, permit, expires);
            }
        }
        // A quiet association still owns its consumed labels. Delayed branch
        // renewals must elicit retirement, not a second installation.
        self.peers.retain(|network, sends| {
            sends.reconcile(
                actor,
                *network,
                desired.remove(network).unwrap_or_default(),
                now,
                admitting,
            );
            sends.has_entries()
                || actor
                    .links
                    .as_ref()
                    .is_some_and(|links| links.is_wan_peer(*network))
        });
        for (network, plan) in desired {
            if actor
                .links
                .as_ref()
                .is_some_and(|links| links.is_wan_peer(network))
            {
                self.peers
                    .entry(network)
                    .or_default()
                    .reconcile(actor, network, plan, now, admitting);
            }
        }
    }
}
