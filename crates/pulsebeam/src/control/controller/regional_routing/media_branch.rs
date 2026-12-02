//! Per-hop downstream demand. The signed row identifies the origin and source
//! window. The ACK is for the adjacent receiver, not for the origin or an
//! arbitrary downstream hop. No transit is installed by decoding this frame.

use std::{
    collections::{BTreeSet, HashMap},
    num::NonZeroU32,
    time::{Duration, SystemTime},
};

use pulsebeam_fabric::media::branch_lease::{self, Attachment, Authorized, Lifetime, Receipt};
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
            wan_publisher::{Admission, PublisherSends, RegionalGrant, SendPermit},
            wan_source::WanSourceWindow,
        },
    },
    native::track_descriptor,
};

use super::{
    Member, RegionTree,
    forwarding::Link,
    frames::{HOPS, Request},
    media_permit::{self, permit_check},
    media_read::Row,
};

mod protection;
#[cfg(test)]
mod tests;

pub(super) use protection::ProtectionPath;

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

impl Wire {
    fn encode(&self) -> Option<Box<[u8]>> {
        if !(1..=HOPS as usize).contains(&self.visited.len()) {
            return None;
        }
        let bytes = serde_json::to_vec(self).ok()?;
        (bytes.len() <= MAX_BYTES).then_some(bytes.into_boxed_slice())
    }
}

pub(super) fn encode(
    row: Row,
    ack: WanLiveRouteAck,
    visited: Vec<Member>,
    protection: Option<ProtectionPath>,
) -> Option<Box<[u8]>> {
    Wire {
        row,
        ack: ack.into(),
        visited,
        protection,
    }
    .encode()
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

impl Attachment for Edge {
    type Association = NetworkId;

    fn association(&self) -> NetworkId {
        self.network
    }
}

impl Receipt for WanLiveRouteAck {
    fn ssrc(&self) -> NonZeroU32 {
        self.window.ssrc()
    }
}

#[derive(Clone)]
pub(super) struct Offer {
    pub(super) source: WanSourceWindow,
    pub(super) descriptor: Track,
    pub(super) permit: Box<[u8]>,
    pub(super) visited: Vec<Member>,
    pub(super) border: Option<(Member, Member)>,
    pub(super) attempt: u8,
}

pub(super) type Lease = Authorized<Edge, WanLiveRouteAck, ProtectionPath, Offer>;

fn verify(
    tree: &RegionTree,
    local: Member,
    downstream: Edge,
    request: Request<'_>,
    now: Instant,
    wall: SystemTime,
) -> Option<Lease> {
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
    Some(Lease {
        ack,
        downstream,
        lifetime: Lifetime {
            expires: permit_deadline.min(now.checked_add(TTL)?),
            issued_ms: permit.issued_ms,
            wall_expiry_ms: permit.expires_ms,
            permit_deadline,
        },
        protection,
        value: Offer {
            source: permit.source,
            descriptor,
            permit: row.permit,
            visited,
            border: request.border,
            attempt: request.attempt,
        },
    })
}

pub(super) fn supports_protection(source: WanSourceWindow, descriptor: &Track) -> bool {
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

type BranchScope = (Member, Member, relay::Key, u64);

pub(super) struct Leases {
    inner: branch_lease::Leases<BranchScope, Lease>,
}

impl Default for Leases {
    fn default() -> Self {
        Self {
            inner: branch_lease::Leases::new(relay::LIMIT),
        }
    }
}

impl Leases {
    fn install(&mut self, target: Member, lease: Lease) -> Option<&Lease> {
        let scope = (
            lease.downstream.link.member,
            target,
            lease.value.source.scope(),
            lease.value.source.window_start,
        );
        self.inner.install(scope, lease)
    }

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
                self.inner.withdraw(
                    (
                        from.link.member,
                        request.target,
                        relay::Key::new(ack.room, ack.publication, false),
                        ack.window.start(),
                    ),
                    &from,
                    &ack,
                );
            }
            return None;
        }
        let lease = verify(tree, local, from, request, now, wall)?;
        self.install(request.target, lease)
    }

    pub(super) fn withdraw_member(&mut self, member: Member) {
        self.inner.retain(|lease| {
            lease.value.source.origin != Some(member)
                && lease.downstream.link.member != member
                && !lease.value.visited.contains(&member)
        });
    }

    pub(super) fn expire(&mut self, now: Instant, wall: SystemTime) {
        self.inner.expire(now, media_permit::unix_millis(wall));
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Lease> {
        self.inner.ordinary()
    }

    pub(super) fn protected(&self) -> impl Iterator<Item = &Lease> {
        self.inner.protected()
    }
}

#[derive(Default)]
pub(super) struct OriginSends {
    peers: HashMap<NetworkId, PublisherSends>,
}

impl OriginSends {
    pub(super) fn live_media_grant(
        &self,
        actor: &ControllerActor,
        peer: NetworkId,
        demand: super::super::peer_ownership::target_demand::Demand,
        now: Instant,
    ) -> Option<super::super::peer_ownership::media_repair::Grant> {
        if !actor.receipt_trust.as_ref().is_some_and(Authority::ready) {
            return None;
        }
        self.peers
            .get(&peer)?
            .live_media_grant(peer, demand.label, demand.incarnation, now)
    }

    pub(super) fn media_repair_grant(
        &self,
        actor: &ControllerActor,
        peer: NetworkId,
        demand: crate::control::controller::peer_ownership::media_repair::Demand,
        now: Instant,
    ) -> Option<crate::control::controller::peer_ownership::media_repair::Grant> {
        if !actor.receipt_trust.as_ref().is_some_and(Authority::ready) {
            return None;
        }
        self.peers.get(&peer)?.media_repair_grant(peer, demand, now)
    }

    pub(super) fn step(
        &mut self,
        actor: &mut ControllerActor,
        local: Member,
        leases: &Leases,
        now: Instant,
        wall: SystemTime,
    ) {
        let authority = actor.receipt_trust.as_ref();
        let wall_ms = media_permit::unix_millis(wall);
        let admitting = wall_ms.is_some() && authority.is_some_and(Authority::ready);
        let mut desired = HashMap::<_, Vec<_>>::new();
        if let (Some(authority), Some(wall_ms)) = (authority, wall_ms) {
            for lease in leases
                .iter()
                .chain(leases.protected())
                .filter(|lease| lease.value.source.origin == Some(local))
            {
                let Some(publisher) = media_permit::live_publisher(actor, lease.value.source, wall)
                else {
                    continue;
                };
                if track_descriptor(publisher.track).as_ref() != Some(&lease.value.descriptor) {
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
                    lease.lifetime.expires
                } else {
                    lease.lifetime.permit_deadline
                }
                .min(until);
                let permit = SendPermit {
                    source: lease.value.source,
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
                    .push((permit, expires));
            }
        }
        let admission = if admitting {
            Admission::Ready
        } else {
            Admission::RetainInstalled
        };
        for (network, sends) in &mut self.peers {
            sends.reconcile(
                actor,
                *network,
                desired.remove(network).unwrap_or_default(),
                now,
                admission,
            );
        }
        self.peers.retain(|_, sends| !sends.is_empty());
        if !admitting {
            return;
        }
        for (network, permits) in desired {
            let mut sends = PublisherSends::default();
            sends.reconcile(actor, network, permits, now, admission);
            if !sends.is_empty() {
                self.peers.insert(network, sends);
            }
        }
    }
}
