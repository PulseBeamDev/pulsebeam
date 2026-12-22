//! Operator-provisioned point-to-point ownership observation over Link.
//! No address, certificate, or incarnation is learned from membership gossip.

use std::{
    collections::{BTreeMap, HashSet},
    num::{NonZeroU16, NonZeroU64},
    task::{Context, Poll},
    time::Duration,
};

use pulsebeam_core::identity::NodeId;
use pulsebeam_link::{LinkTime, NetworkId, NetworkPeer, PeerControl};
use pulsebeam_runtime::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use super::super::publisher_handoffs::Frame as HandoffFrame;
use super::{
    ControllerActor, Session,
    ownership::{
        receipt::{
            Authority, Issuer, PeerTrust, epoch::Trust, standby::wire::Frame as StandbyFrame,
        },
        wire,
    },
    relay::{self, interest, wan_source::WanSource, wan_transit},
    transfer::{self, Frame},
};

use crate::{
    cluster::{
        EnrolledPeer, ProvisionedPeer, ReceiptPeer,
        admission::{AdmittedBoot, MediaCredentials},
        declarations::{Declaration, Exchange, Finalized, Kind, Role},
        mesh,
    },
    control::{
        controller::catalog::{
            neighbor::{self, client},
            responders::DeclarationId,
        },
        link::wan::Carriage,
    },
    entity::{EndpointKey, ProjectRoomKey, PublicationKey},
    fabric::PublisherAnchor,
};

const REFRESH: Duration = Duration::from_secs(3);
const REOPEN: Duration = Duration::from_secs(1);
const LIVENESS: Duration = Duration::from_secs(15);
const FRAME_TTL: Duration = Duration::from_millis(450);
const IMAGE_REFRESH_MIN_INTERVAL: Duration = Duration::from_millis(450);
const RECEIVE_BUDGET: usize = 16;

pub(in crate::control) struct Peer {
    remote: (NodeId, NonZeroU64),
    transport: Transport,
    relay_from: Option<NodeId>,
    association: Option<Association>,
    next_step: Instant,
    last_revision: u64,
    last_stream: u64,
}

enum Transport {
    #[cfg(test)]
    CatalogFixture,
    Ownership(mpsc::Receiver<PeerControl>),
    Admitted(Option<PeerControl>),
    Wan(WanHost),
    Regional {
        port: ControlPort,
        media: WanHost,
    },
}

struct ControlPort {
    sessions: ControlSessions,
    roles: (Role, Role),
    cost: mesh::LinkCost,
}

enum ControlSessions {
    Exact(mpsc::Receiver<PeerControl>),
    Enrolled {
        lane: Option<PeerControl>,
        credentials: MediaCredentials,
    },
}

impl ControlPort {
    fn take_lane(&mut self) -> Option<PeerControl> {
        match &mut self.sessions {
            ControlSessions::Exact(sessions) => sessions.try_recv().ok(),
            ControlSessions::Enrolled { lane, .. } => lane.take(),
        }
        .filter(PeerControl::is_ready)
    }
}

struct WanHost {
    peer: Option<NetworkPeer>,
    generation: NonZeroU64,
    host: crate::link::wan_host::Provisioner,
}

impl Transport {
    fn declarations(&self) -> Option<Exchange> {
        match self {
            Self::Regional { port, .. } => Some(Exchange::new(port.roles.0, port.roles.1)),
            _ => None,
        }
    }

    fn open(
        &mut self,
        links: &mut crate::control::link::Links,
        remote: mesh::Member,
    ) -> Result<(Option<NetworkId>, PeerControl), pulsebeam_link::LinkError> {
        use pulsebeam_link::LinkError;
        match self {
            #[cfg(test)]
            Self::CatalogFixture => Err(LinkError::Closed),
            Self::Ownership(sessions) => sessions
                .try_recv()
                .ok()
                .filter(PeerControl::is_ready)
                .map(|lane| (None, lane))
                .ok_or(LinkError::Closed),
            Self::Admitted(lane) => lane
                .take()
                .filter(PeerControl::is_ready)
                .map(|lane| (None, lane))
                .ok_or(LinkError::Closed),
            Self::Wan(media) => {
                let id = links.reserve_wan_peer()?;
                let (commands, lane) = media.host.open(
                    media.peer.clone().ok_or(LinkError::Security)?,
                    id,
                    media.generation,
                    links.clock_origin(),
                )?;
                links
                    .attach_wan_host(commands, remote, Carriage::Ownership)
                    .map_err(|_| LinkError::Capacity)?;
                Ok((Some(id), lane))
            }
            Self::Regional { port, media } => {
                let lane = port.take_lane().ok_or(LinkError::Closed)?;
                let id = links.reserve_wan_peer()?;
                let commands = media.host.open_media(
                    media.peer.clone().ok_or(LinkError::Security)?,
                    id,
                    media.generation,
                )?;
                links
                    .attach_wan_host(commands, remote, Carriage::Ownership)
                    .map_err(|_| LinkError::Capacity)?;
                Ok((Some(id), lane))
            }
        }
    }
}

#[cfg(test)]
pub(in crate::control::controller) async fn check_direct_renewal(
    actor: &mut ControllerActor,
    session: Session,
    network: NetworkId,
    mut withdraw: impl FnMut(&mut ControllerActor),
) {
    let (lane, mut stream) = pulsebeam_link::StreamControl::new_authenticated(
        std::num::NonZeroUsize::new(32 * 1024).unwrap(),
    );
    let start = Instant::now();
    let mut assoc = Association::new(Some(network), lane, None, start, start);
    assoc.session = Some(session);
    assoc.remote_wan = Some((
        start,
        wire::WanOwnership {
            routes: Box::default(),
            sources: Box::default(),
            retired: Vec::new(),
        },
    ));
    let mut last = None;
    for turn in 0..50 {
        if turn == 2 {
            withdraw(actor);
        }
        let now = Instant::now();
        assoc.send_direct_interests(actor, assoc.reply_deadline(now).unwrap(), now);
        while let Ok(Some((bytes, _))) =
            pulsebeam_runtime::time::timeout(Duration::ZERO, stream.directions().0.recv()).await
        {
            assert_eq!(interest::decode(&bytes).unwrap().len(), 1);
            last = Some(now);
        }
        assert!(
            now.saturating_duration_since(last.expect("initial assertion")) < interest::TTL,
            "established interest expired"
        );
        pulsebeam_runtime::time::sleep(transfer::RETRY).await;
    }
    withdraw(actor);
    for _ in 0..3 {
        let now = Instant::now();
        assoc.send_direct_interests(actor, assoc.reply_deadline(now).unwrap(), now);
        assert!(
            pulsebeam_runtime::time::timeout(Duration::ZERO, stream.directions().0.recv())
                .await
                .is_err()
        );
        pulsebeam_runtime::time::sleep(transfer::RETRY).await;
    }
}

#[cfg(test)]
mod mesh_refinement;
#[cfg(test)]
pub(crate) mod tests;
type WanSample = (
    (crate::entity::ProjectRoomKey, PublisherAnchor),
    oneshot::Receiver<Option<crate::fabric::PublisherPosition>>,
);

struct PendingImage {
    revision: NonZeroU64,
    expires: Instant,
    wan_samples: Vec<WanSample>,
    wan_sources: Vec<WanSource>,
}

type InterestKey = (EndpointKey, PublicationKey);
type InterestCursor = super::super::native_service::DirectInterestCursor;

enum Renewal {
    Current(InterestCursor),
    Search(InterestCursor),
}

#[derive(Default)]
struct Renewals {
    owners: BTreeMap<InterestKey, Renewal>,
    after: Option<InterestKey>,
}

impl Renewals {
    fn next(&mut self) -> Option<(InterestKey, Renewal)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let start = self.after.map_or(Unbounded, Excluded);
        self.after = self
            .owners
            .range((start, Unbounded))
            .next()
            .map(|(&key, _)| key);
        let key = self.after?;
        Some((key, self.owners.remove(&key)?))
    }
}

struct Association {
    network: Option<NetworkId>,
    lane: PeerControl,
    declarations: Option<Exchange>,
    mesh_outbound: Option<mesh::Outbound>,
    stream: NonZeroU64,
    awaiting_wan_refresh: bool,
    catalog_reads: client::Reads,
    epoch: Instant,
    session: Option<Session>,
    reader: transfer::Reader,
    sender: transfer::Sender,
    pending_image: Option<PendingImage>,
    standby_cursor: usize,
    local_wan_receipts: Box<[super::relay::fabric::WanLiveRouteAck]>,
    local_wan_sources: Box<[WanSource]>,
    offer_cut: u64,
    wan_sends: super::relay::wan_send::Sends,
    transit_advertisements: Vec<wan_transit::Advertisement>,
    exports: Vec<wan_transit::Export>,
    remote_wan: Option<(Instant, wire::WanOwnership)>,
    interest_after: Option<(EndpointKey, Option<PublicationKey>)>,
    interest_owner: Option<InterestCursor>,
    renewals: Renewals,
    image_refresh: ImageRefresh,
    refresh: Instant,
    live_until: Instant,
}

struct ImageRefresh {
    announce: bool,
    announce_after: Instant,
    pull: bool,
    pull_after: Instant,
    retired: Vec<[u8; 4]>,
}

impl ImageRefresh {
    fn new(now: Instant) -> Self {
        Self {
            announce: false,
            announce_after: now,
            pull: false,
            pull_after: now,
            retired: Vec::new(),
        }
    }
}

impl Peer {
    fn new(
        remote: (NodeId, NonZeroU64),
        transport: Transport,
        relay_from: Option<NodeId>,
        now: Instant,
    ) -> Self {
        Self {
            remote,
            transport,
            relay_from,
            association: None,
            next_step: now,
            last_revision: 0,
            last_stream: 0,
        }
    }

    pub(in crate::control) fn catalog_responder(&self) -> (NodeId, NonZeroU64) {
        self.remote
    }

    pub(in crate::control::controller) fn catalog_declaration(
        &self,
        room: ProjectRoomKey,
        now: Instant,
    ) -> Option<(DeclarationId, Finalized)> {
        self.association.as_ref()?.catalog_declaration(room, now)
    }

    pub(in crate::control::controller) fn catalog_window(
        &self,
        order: client::Order,
        now: Instant,
    ) -> Option<&client::MediaBinding> {
        self.association.as_ref()?.catalog_reads.window(order, now)
    }

    pub(in crate::control) fn deadline(&self) -> Instant {
        self.next_step
    }

    pub(in crate::control) fn poll_control(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.association
            .as_mut()
            .filter(|association| association.session.is_some())
            .map_or(Poll::Pending, |association| {
                association.lane.poll_readable(cx)
            })
    }

    pub(in crate::control) fn poll_target_samples(
        &self,
        links: &mut crate::control::link::Links,
        now: Instant,
        cx: &mut Context<'_>,
    ) -> bool {
        self.association.as_ref().is_some_and(|association| {
            association.can_deliver_target_sample(now)
                && association
                    .network
                    .is_some_and(|network| links.poll_wan_target_samples(network, now, cx))
        })
    }

    pub(in crate::control::controller) fn ownership_changed(&mut self) {
        if let Some(association) = &mut self.association {
            association.image_refresh.announce = true;
        }
    }

    fn mesh_member(&self) -> mesh::Member {
        mesh::Member {
            node: self.remote.0,
            generation: self.remote.1,
        }
    }

    pub(in crate::control::controller) fn regional_member(&self) -> mesh::Member {
        self.mesh_member()
    }

    pub(in crate::control::controller) fn routed_control(
        &self,
        member: mesh::Member,
    ) -> Option<(NonZeroU64, &PeerControl)> {
        (self.mesh_member() == member).then_some(())?;
        let association = self.association.as_ref()?;
        (association.mesh_outbound.is_some() && association.lane.is_ready())
            .then_some((association.stream, &association.lane))
    }

    pub(in crate::control::controller) fn routed_media(
        &self,
        member: mesh::Member,
    ) -> Option<NetworkId> {
        (self.mesh_member() == member).then_some(())?;
        let association = self.association.as_ref()?;
        association
            .mesh_outbound
            .is_some()
            .then_some(association.network?)
    }

    fn live_mesh_link(&self, now: Instant) -> Option<(mesh::Member, NonZeroU16)> {
        let Transport::Regional { port, .. } = &self.transport else {
            return None;
        };
        let association = self.association.as_ref()?;
        (association.session.is_some() && association.has_live_view(now))
            .then(|| (self.mesh_member(), port.cost.get()))
    }

    fn step(&mut self, actor: &mut ControllerActor, now: Instant) {
        if self.association.as_ref().is_some_and(|assoc| {
            now >= assoc.live_until || (assoc.mesh_outbound.is_none() && assoc.lane.is_closed())
        }) {
            // An expired authority view still invalidates the routes it established.
            if let Some(assoc) = self.association.take() {
                if let Some(network) = assoc.network {
                    actor.close_link_peer(network);
                }
                if let Some(session) = assoc.session {
                    let _ = actor.close_ownership_peer(session);
                }
            }
            self.next_step = now.checked_add(REOPEN).unwrap_or(now);
        }
        if now < self.next_step {
            if let Some(assoc) = &mut self.association
                && let Some(session) = assoc.session
                && assoc.lane.is_ready()
            {
                assoc.drain_control(actor, self.remote, session, &mut self.last_revision, now);
                if let Some(network) = assoc.network
                    && assoc.can_deliver_target_sample(now)
                    && actor.receipt_trust.as_ref().is_some_and(Authority::ready)
                    && actor
                        .links
                        .as_ref()
                        .is_some_and(|links| links.wan_target_sample_ready(network, now))
                {
                    actor.drive_wan_target_demands(network, &assoc.lane, assoc.epoch, now);
                }
            }
            return;
        }
        self.next_step = now.checked_add(transfer::RETRY).unwrap_or(now);
        let member = self.mesh_member();
        if let Some(assoc) = &mut self.association {
            if assoc.lane.is_closed()
                && let Transport::Regional { port, .. } = &mut self.transport
                && let Some(stream) = self.last_stream.checked_add(1).and_then(NonZeroU64::new)
                && let Some(lane) = port.take_lane()
            {
                self.last_stream = stream.get();
                assoc.reconnect_regional(lane, port.roles, member, stream, now);
            }
            assoc.step(actor, self.remote, &mut self.last_revision, now);
        } else if let Some(links) = &mut actor.links
            && let Some(stream) = self.last_stream.checked_add(1).and_then(NonZeroU64::new)
        {
            if let Ok((network, lane)) = self.transport.open(links, member) {
                let mut association = Association::new(
                    network,
                    lane,
                    self.transport.declarations(),
                    links.clock_origin(),
                    now,
                );
                self.last_stream = stream.get();
                association.stream = stream;
                if let Transport::Regional { port, .. } = &self.transport {
                    association.mesh_outbound = Some(mesh::Outbound::new(member, port.roles.1));
                }
                self.association = Some(association);
            } else {
                self.next_step = now.checked_add(REOPEN).unwrap_or(now);
            }
        }
    }
}

impl Association {
    fn new(
        network: Option<NetworkId>,
        lane: PeerControl,
        declarations: Option<Exchange>,
        epoch: Instant,
        now: Instant,
    ) -> Self {
        Self {
            network,
            lane,
            declarations,
            mesh_outbound: None,
            stream: NonZeroU64::MIN,
            awaiting_wan_refresh: false,
            catalog_reads: client::Reads::default(),
            epoch,
            session: None,
            reader: transfer::Reader::default(),
            sender: transfer::Sender::default(),
            pending_image: None,
            standby_cursor: 0,
            local_wan_receipts: Box::default(),
            local_wan_sources: Box::default(),
            offer_cut: 0,
            wan_sends: super::relay::wan_send::Sends::default(),
            transit_advertisements: Vec::new(),
            exports: Vec::new(),
            remote_wan: None,
            interest_after: None,
            interest_owner: None,
            renewals: Renewals::default(),
            image_refresh: ImageRefresh::new(now),
            refresh: now,
            live_until: now.checked_add(LIVENESS).unwrap_or(now),
        }
    }

    fn can_deliver_target_sample(&self, now: Instant) -> bool {
        self.session.is_some()
            && self.lane.is_ready()
            && !self.awaiting_wan_refresh
            && now < self.live_until
            && self.reply_deadline(now).is_some()
    }

    fn has_live_view(&self, now: Instant) -> bool {
        now < self.live_until
            && (self.lane.is_ready()
                || (self.mesh_outbound.is_some()
                    && self
                        .remote_wan
                        .as_ref()
                        .is_some_and(|(until, _)| now < *until)))
    }

    fn reconnect_regional(
        &mut self,
        lane: PeerControl,
        roles: (Role, Role),
        member: mesh::Member,
        stream: NonZeroU64,
        now: Instant,
    ) {
        self.lane = lane;
        self.stream = stream;
        self.declarations = Some(Exchange::new(roles.0, roles.1));
        self.mesh_outbound = Some(mesh::Outbound::new(member, roles.1));
        self.catalog_reads = client::Reads::default();
        self.reader = transfer::Reader::default();
        self.sender = transfer::Sender::default();
        self.pending_image = None;
        self.awaiting_wan_refresh = true;
        self.refresh = now;
        // Give the authenticated replacement its own first-image timeout.
        // Previously installed ownership and media leases still expire independently.
        self.live_until = now.checked_add(LIVENESS).unwrap_or(now);
    }

    fn receive_mesh(&self, mesh: Option<&mut mesh::Exchange>, bytes: &[u8], now: Instant) -> bool {
        match (mesh, &self.mesh_outbound) {
            (Some(mesh), Some(peer)) => mesh.receive(peer, bytes, now),
            _ => false,
        }
    }

    fn flush_mesh(&mut self, mesh: Option<&mesh::Exchange>, expires_at: LinkTime, now: Instant) {
        if let (Some(mesh), Some(outbound)) = (mesh, &mut self.mesh_outbound) {
            mesh.flush(outbound, &self.lane, expires_at, now);
        }
    }

    fn catalog_declaration(
        &self,
        room: ProjectRoomKey,
        now: Instant,
    ) -> Option<(DeclarationId, Finalized)> {
        if !self.lane.is_ready() || now >= self.live_until || self.session.is_none() {
            return None;
        }
        let cut = self.declarations.as_ref()?.ready(
            Declaration {
                project: room.project,
                room: room.room,
                kind: Kind::Queryable,
            },
            now,
        )?;
        let declaration = DeclarationId {
            stream: self.stream,
            interest: cut.interest,
            changed_at: cut.changed_at,
        };
        Some((declaration, cut))
    }

    fn catalog_orders(
        &self,
        actor: &ControllerActor,
        remote: (NodeId, NonZeroU64),
        now: Instant,
    ) -> Vec<client::Order> {
        actor
            .catalog
            .demands(actor, remote)
            .filter_map(|demand| {
                let (declaration, cut) = self.catalog_declaration(demand.watch.scope.room, now)?;
                cut.present.then_some(client::Order {
                    demand,
                    declaration,
                })
            })
            .collect()
    }

    fn drive_catalog_reads(
        &mut self,
        actor: &mut ControllerActor,
        remote: (NodeId, NonZeroU64),
        expires_at: pulsebeam_link::LinkTime,
        now: Instant,
    ) {
        if self.declarations.is_none() {
            return;
        }
        let orders = self.catalog_orders(actor, remote, now);
        self.catalog_reads.prune(&orders, now, |watch| {
            actor.catalog.notify(watch);
        });
        self.catalog_reads
            .send(&orders, now, |id, order, after, revision| {
                let watch = order.demand.watch;
                let Some(discover) = actor.catalog.discover_for(actor, watch) else {
                    return false;
                };
                let get = neighbor::Get {
                    project: watch.scope.room.project,
                    discover,
                    interest: order.declaration.interest,
                    after,
                    revision,
                };
                get.encode(id)
                    .is_some_and(|frame| self.lane.try_send(frame, expires_at).is_ok())
            });
    }

    fn start_ownership_image(
        &mut self,
        actor: &mut ControllerActor,
        revision: NonZeroU64,
        now: Instant,
    ) {
        self.pending_image = None;
        if self.network.is_none() {
            if let Some(Authority::Provisioned(trust)) = &actor.receipt_trust
                && let Ok(snapshot) = actor.local_endpoint_snapshot()
                && let Ok(bytes) = wire::encode_claims(revision, trust.checkpoint(), &snapshot)
            {
                self.sender.set_image(now, bytes);
            }
            return;
        }
        if let Ok(snapshot) = actor.local_endpoint_snapshot()
            && let Some(expires) = now.checked_add(FRAME_TTL)
        {
            let wan_samples = actor.sample_wan_publisher_anchors(&snapshot);
            if !wan_samples.is_empty() {
                self.pending_image = Some(PendingImage {
                    revision,
                    expires,
                    wan_samples,
                    wan_sources: Vec::new(),
                });
                return;
            }
        }
        self.set_ownership_image(actor, revision, Vec::new(), now);
    }

    fn flush_ownership_image(&mut self, actor: &mut ControllerActor, now: Instant) {
        let Some(mut pending) = self.pending_image.take() else {
            return;
        };
        if now < pending.expires {
            pending
                .wan_samples
                .retain_mut(|((room, publisher), receipt)| match receipt.try_recv() {
                    Ok(Some(sample)) => {
                        pending.wan_sources.push(
                            WanSource::from_sample(*room, *publisher, sample.sequence)
                                .with_projection(sample.timing)
                                .with_ladder(sample.ladder),
                        );
                        false
                    }
                    Err(oneshot::error::TryRecvError::Empty) => true,
                    _ => false,
                });
            if !pending.wan_samples.is_empty() {
                self.pending_image = Some(pending);
                return;
            }
        } else {
            pending.wan_sources.clear();
        }
        self.set_ownership_image(actor, pending.revision, pending.wan_sources, now);
    }

    fn next_offer_cut(&mut self) -> Option<NonZeroU64> {
        let cut = NonZeroU64::new(self.offer_cut.checked_add(1)?)?;
        self.offer_cut = cut.get();
        Some(cut)
    }

    fn set_ownership_image(
        &mut self,
        actor: &mut ControllerActor,
        revision: NonZeroU64,
        mut wan_sources: Vec<WanSource>,
        now: Instant,
    ) {
        let Some(Authority::Provisioned(trust)) = actor.receipt_trust.as_ref() else {
            return;
        };
        let Ok(snapshot) = actor.local_endpoint_snapshot() else {
            return;
        };
        wan_sources.retain(|source| {
            source.present_in(&snapshot)
                && actor
                    .lifecycle
                    .network_publisher(
                        source.room,
                        source.publisher.publication,
                        &actor.core.registry,
                    )
                    .is_some_and(|current| current.anchor == source.publisher)
        });
        let origin = self
            .mesh_outbound
            .as_ref()
            .and(actor.regional_mesh.as_ref())
            .map(|mesh| mesh.identity().0);
        let lineage = super::relay::wan_source::Lineage::root(trust.issuer().node);
        for source in &mut wan_sources {
            source.origin = origin;
            source.lineage = Some(lineage);
        }
        let mut wan_sources = super::relay::wan_source::plan_sources(
            wan_sources,
            &self.local_wan_sources,
            super::relay::LIMIT,
        )
        .into_vec();
        wan_sources.retain_mut(|source| {
            if source.offer_cut.is_none() {
                source.offer_cut = self.next_offer_cut();
            }
            source.offer_cut.is_some()
        });
        let mut snapshot = snapshot.into_vec();
        for advertisement in self
            .transit_advertisements
            .iter()
            .filter(|ad| now < ad.expires)
        {
            if wan_sources.len() >= super::relay::LIMIT {
                break;
            }
            if let Some((_, fact)) = snapshot
                .iter()
                .find(|(key, _)| *key == advertisement.endpoint.0)
            {
                if fact != &advertisement.endpoint.1 {
                    continue;
                }
            } else {
                snapshot.push(advertisement.endpoint.clone());
            }
            if !wan_sources
                .iter()
                .any(|source| source.same_source(advertisement.source))
            {
                wan_sources.push(advertisement.source);
            }
        }
        snapshot.sort_by_key(|(key, _)| *key);
        let snapshot = snapshot.into_boxed_slice();
        let wan_sources = wan_sources.into_boxed_slice();
        let image = wire::encode_wan(
            revision,
            trust.checkpoint(),
            &snapshot,
            wire::WanRoutes {
                offers: self
                    .local_wan_receipts
                    .iter()
                    .copied()
                    .map(Into::into)
                    .collect(),
                sources: wan_sources.clone(),
                retired: self.image_refresh.retired.clone(),
            },
        );
        tracing::debug!(
            network = ?self.network.map(NetworkId::epoch), revision, endpoints = snapshot.len(),
            sources = wan_sources.len(), exports = self.exports.len(), acks = self.local_wan_receipts.len(),
            bytes = ?image.as_ref().map(Vec::len), "WAN ownership image produced"
        );
        if let Ok(bytes) = image {
            self.local_wan_sources = wan_sources;
            self.sender.set_image(now, bytes);
        } else {
            self.local_wan_sources = Box::default();
        }
    }

    fn wan_retired_labels(&self) -> Vec<[u8; 4]> {
        // Keep reporting a consumed label while the peer still advertises it.
        // A refreshed image of the same source is not a new transport permit.
        self.remote_wan
            .as_ref()
            .map_or_else(Vec::new, |(_, image)| {
                image
                    .routes
                    .iter()
                    .filter_map(|ack| {
                        let label = ack.media_binding.ssrc();
                        self.wan_sends
                            .retired(label)
                            .then_some(label.get().to_be_bytes())
                    })
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect()
            })
    }

    fn receive_target_demand(
        &self,
        actor: &mut ControllerActor,
        demand: super::target_demand::Demand,
        now: Instant,
    ) {
        let Some(network) = self.network else { return };
        let direct =
            self.wan_sends
                .live_output(actor, network, demand.label, demand.incarnation, now);
        let regional = actor
            .regional_routing
            .as_ref()
            .and_then(|routing| routing.target_output(actor, network, demand, now));
        demand.dispatch(
            actor,
            network,
            &self.lane,
            self.epoch,
            now,
            [direct, regional],
        );
    }

    fn send_direct_interests(
        &mut self,
        actor: &mut ControllerActor,
        expires_at: LinkTime,
        now: Instant,
    ) -> bool {
        let (Some(network_id), Some((_, views))) = (self.network, &self.remote_wan) else {
            return false;
        };
        let wall = super::SystemTime::now();
        let Some(limit_ms) = wall.checked_add(interest::TTL).and_then(interest::millis) else {
            return false;
        };
        let Some(session) = self.session else {
            return false;
        };
        use std::ops::Bound::{Excluded, Included, Unbounded};
        const FRAMES: usize = 4;
        // Charge every publisher and publication, including misses. At the
        // origin limits the sparse part of a sweep takes at most four turns.
        const INSPECTIONS: usize =
            (super::MAX_CLAIMS_PER_ORIGIN + super::MAX_PUBLICATIONS_PER_ORIGIN).div_ceil(4);
        // Receiver fanout shares a separate bound across all publications.
        // Nine rechecks per turn cover 128 relay slots in 15 turns (2.25 s).
        // Reserve one frame for new demand, even at capacity.
        const RECHECKS: usize = (FRAMES - 1) * interest::BATCH;
        // Reserve at least half the receiver budget for discovery. Unused
        // renewal credit returns to the ordinary sweep in the same turn.
        const RECHECK_LIMIT: usize = INSPECTIONS / 2 / RECHECKS;
        let mut owners_left = INSPECTIONS;
        let after = self.interest_after;
        let start = match after {
            Some((endpoint, None)) => Excluded(endpoint),
            Some((endpoint, Some(_))) => Included(endpoint),
            None => Unbounded,
        };
        // Ownership can precede a media binding. Walk the current source
        // index, not just installed relay routes. None ends a publisher.
        let mut candidates = actor
            .peer_ownership
            .session_endpoints_from(session, start)
            .flat_map(|endpoint| {
                let cursor = after
                    .filter(|&(owner, _)| owner == endpoint)
                    .and_then(|(_, id)| id);
                actor
                    .lifecycle
                    .ingress_candidates(endpoint, cursor)
                    .map(Some)
                    .chain(std::iter::once(None))
                    .map(move |source| (endpoint, source))
            });
        let want_probe = !self.reader.pending(now) && now >= self.image_refresh.pull_after;
        let mut probe = false;
        let mut batch = Vec::new();
        let mut frames = 0_usize;
        let mut rechecks = RECHECKS;
        for _ in 0..INSPECTIONS {
            let retry = (rechecks > 0).then(|| self.renewals.next()).flatten();
            let previous = self.interest_after;
            let (endpoint, track, renewal) = if let Some(((endpoint, id), renewal)) = retry {
                rechecks = rechecks.saturating_sub(1);
                let Some(track) = actor.lifecycle.source_exact(endpoint.room, id) else {
                    continue;
                };
                if track.meta().origin != endpoint.participant
                    || actor.lifecycle.direct_ingress(track) != Some(network_id)
                    || actor
                        .peer_ownership
                        .session_endpoints_from(session, Included(endpoint))
                        .next()
                        != Some(endpoint)
                {
                    continue;
                }
                (endpoint, track, Some(renewal))
            } else {
                rechecks = 0;
                let Some((endpoint, candidate)) = candidates.next() else {
                    self.interest_after = None;
                    self.interest_owner = None;
                    break;
                };
                self.interest_after = Some((endpoint, candidate.map(|(track, _)| track.id())));
                let Some((track, Some(network))) = candidate else {
                    continue;
                };
                if network != network_id
                    || self.renewals.owners.contains_key(&(endpoint, track.id()))
                {
                    continue;
                }
                (endpoint, track, None)
            };
            let check = |cursor: &mut Option<InterestCursor>, remaining: &mut usize| {
                interest::Assertion::for_track(actor, track, wall, limit_ms, cursor, remaining)
            };
            let renewing = renewal.is_some();
            let mut cursor;
            let assertion = if let Some(renewal) = renewal {
                let mut left = RECHECK_LIMIT;
                let result = match renewal {
                    Renewal::Current(owner) => {
                        // The next eligible owner can sort before the old one.
                        cursor = Some(owner);
                        left = RECHECK_LIMIT - 1;
                        check(&mut cursor, &mut 1).or_else(|| {
                            cursor = None;
                            check(&mut cursor, &mut left)
                        })
                    }
                    Renewal::Search(next) => {
                        cursor = Some(next);
                        check(&mut cursor, &mut left)
                    }
                };
                owners_left = owners_left.saturating_sub(RECHECK_LIMIT.saturating_sub(left));
                result
            } else {
                cursor = self.interest_owner.take();
                check(&mut cursor, &mut owners_left)
            };
            let Some(assertion) = assertion else {
                if let Some(cursor) = cursor {
                    if renewing {
                        self.renewals
                            .owners
                            .insert((endpoint, track.id()), Renewal::Search(cursor));
                    } else {
                        self.interest_owner = Some(cursor);
                        self.interest_after = previous;
                        break;
                    }
                }
                continue;
            };
            if self.renewals.owners.len() < relay::LIMIT
                && let Some(cursor) = cursor
            {
                self.renewals
                    .owners
                    .insert((endpoint, track.id()), Renewal::Current(cursor));
            }
            let key = relay::Key::new(endpoint.room, track.id());
            // An active receiver needs the first measured ladder sooner than
            // the normal ownership refresh, but uses the same bounded pull.
            probe |= want_probe
                && views
                    .sources
                    .iter()
                    .filter(|source| source.scope() == key)
                    .all(|source| {
                        source.publisher.emission.spatial_targets()
                            && !matches!(
                                source.ladder,
                                Some(super::relay::wan_source::LadderSample::Measured(_))
                            )
                    });
            batch.push(assertion);
            if batch.len() == interest::BATCH {
                if interest::encode(&batch)
                    .is_none_or(|bytes| self.lane.try_send(bytes, expires_at).is_err())
                {
                    return probe;
                }
                batch.clear();
                frames = frames.saturating_add(1);
                if frames == FRAMES {
                    return probe;
                }
            }
        }
        if let Some(bytes) = interest::encode(&batch) {
            let _ = self.lane.try_send(bytes, expires_at);
        }
        probe
    }

    fn drain_control(
        &mut self,
        actor: &mut ControllerActor,
        remote: (NodeId, NonZeroU64),
        session: Session,
        last_revision: &mut u64,
        now: Instant,
    ) {
        let Some(expires_at) = self.reply_deadline(now) else {
            return;
        };
        let direct_interest = self.accepts_direct_interest(actor);
        let mut sampled = false;
        let mut catalog_read = false;
        for _ in 0..RECEIVE_BUDGET {
            let Some(bytes) = self.lane.try_recv() else {
                break;
            };
            if self.network.is_some()
                && self
                    .declarations
                    .as_mut()
                    .is_some_and(|exchange| exchange.receive(&bytes, now))
            {
                continue;
            }
            if self.receive_mesh(actor.regional_mesh.as_mut(), &bytes, now) {
                continue;
            }
            if self.network.is_some() && super::super::regional_routing::recognizes(&bytes) {
                if self.mesh_outbound.is_some()
                    && let Some(routing) = &mut actor.regional_routing
                {
                    routing.enqueue(
                        mesh::Member {
                            node: remote.0,
                            generation: remote.1,
                        },
                        self.stream,
                        bytes,
                    );
                }
                continue;
            }
            if self.network.is_some() && neighbor::recognizes(&bytes) {
                if actor.regional_routing.is_none()
                    && let Some(declarations) = &self.declarations
                {
                    match neighbor::decode(&bytes) {
                        Some(neighbor::MessageOnStream::Get(id, get)) if !catalog_read => {
                            catalog_read = true;
                            if let Some(reply) = get.serve(id, actor, declarations, now) {
                                let _ = self.lane.try_send(reply, expires_at);
                            }
                        }
                        Some(neighbor::MessageOnStream::Reply(id, result)) => {
                            let orders = self.catalog_orders(actor, remote, now);
                            if let Some((watch, result)) =
                                self.catalog_reads.receive(id, result, now, &orders)
                            {
                                actor.catalog.receive_remote(watch, result);
                            }
                        }
                        _ => {}
                    }
                }
                continue;
            }
            if let Some(frame) = StandbyFrame::decode(&bytes) {
                let _ =
                    actor.receive_standby_control(session, frame, now, super::SystemTime::now());
                continue;
            }
            if let Some(frame) = HandoffFrame::decode(&bytes) {
                if let Some(ack) = actor.receive_publisher_handoff(session, frame) {
                    let _ = self.lane.try_send(ack, expires_at);
                }
                continue;
            }
            if direct_interest && let Some(assertions) = interest::decode(&bytes) {
                if let Some(wall) = interest::millis(super::SystemTime::now()) {
                    for item in assertions {
                        item.renew(actor, now, wall);
                    }
                }
                continue;
            }
            if let Some(network) = self.network
                && actor.receipt_trust.as_ref().is_some_and(Authority::ready)
            {
                if let Some(budget) = super::target_demand::Budget::decode(&bytes) {
                    actor.receive_wan_video_budget(network, budget, now);
                    continue;
                }
                if let Some(demand) = super::target_demand::Demand::decode(&bytes) {
                    self.receive_target_demand(actor, demand, now);
                    continue;
                }
            }
            match Frame::decode(&bytes) {
                Some(Frame::ImageChanged) => self.image_refresh.pull = true,
                Some(Frame::Pull(pull)) => {
                    if !sampled
                        && self.sender.needs_image(pull)
                        && let Some(revision) =
                            last_revision.checked_add(1).and_then(NonZeroU64::new)
                    {
                        sampled = true;
                        *last_revision = revision.get();
                        tracing::debug!(?remote, revision, "ownership pull received");
                        self.start_ownership_image(actor, revision, now);
                    }
                    for frame in self.sender.respond(now, pull) {
                        if self.lane.try_send(frame, expires_at).is_err() {
                            break;
                        }
                    }
                }
                Some(Frame::Chunk(chunk)) => {
                    let Some((bytes, deadline)) = self.reader.receive(now, chunk) else {
                        continue;
                    };
                    if !self.lane.is_ready() {
                        continue;
                    }
                    let (revision, authority, endpoints, media) =
                        if let Some(network) = self.network {
                            let Ok(image) = wire::decode_wan(&bytes) else {
                                continue;
                            };
                            (
                                image.revision,
                                image.authority,
                                image.endpoints,
                                Some((network, image.wan)),
                            )
                        } else {
                            let Ok((revision, authority, endpoints)) = wire::decode_claims(&bytes)
                            else {
                                continue;
                            };
                            (revision, authority, endpoints, None)
                        };
                    if actor
                        .apply_ownership_snapshot(
                            session,
                            revision,
                            endpoints,
                            deadline,
                            Some(authority),
                        )
                        .is_err()
                    {
                        continue;
                    }
                    if let Some((network, mut wan)) = media {
                        let mut sources = wan.sources.into_vec();
                        sources.retain(|source| {
                            actor.receipt_trust.as_ref().is_some_and(|trust| {
                                source.admits_provisioned_receive(remote.0, trust.issuer().node)
                            })
                        });
                        wan.sources = sources.into_boxed_slice();
                        if let Some(links) = &mut actor.links
                            && links.accept_wan_retirements(network, &wan.retired)
                        {
                            self.sender.invalidate();
                            self.image_refresh.announce = true;
                            self.local_wan_receipts = links.wan_offers(network);
                        }
                        if now < deadline {
                            for source in &wan.sources {
                                source.record_timing_quality();
                            }
                        }
                        self.remote_wan = Some((deadline, wan));
                        self.awaiting_wan_refresh = false;
                    }
                    tracing::debug!(?remote, revision, "ownership image installed");
                    // A pull started before a partition may complete with
                    // less than a refresh interval left on its original cut.
                    let remaining = deadline.saturating_duration_since(now);
                    self.refresh = remaining
                        .checked_div(2)
                        .and_then(|half| now.checked_add(REFRESH.min(half)))
                        .unwrap_or(now);
                    self.live_until = now.checked_add(LIVENESS).unwrap_or(now);
                }
                None => {}
            }
        }
    }

    fn reply_deadline(&self, now: Instant) -> Option<LinkTime> {
        let at = now.checked_add(FRAME_TTL)?;
        u64::try_from(at.saturating_duration_since(self.epoch).as_nanos())
            .ok()
            .map(LinkTime)
    }

    fn refresh_media(
        &mut self,
        actor: &mut ControllerActor,
        remote: (NodeId, NonZeroU64),
        session: Session,
        network: NetworkId,
        now: Instant,
    ) {
        if self.awaiting_wan_refresh {
            // Existing media can drain on its bounded leases, but an expired
            // receive must not be re-advertised on the replacement stream.
            self.local_wan_receipts = actor
                .links
                .as_mut()
                .map_or_else(Box::default, |links| links.wan_offers(network));
        } else {
            let sources = self
                .remote_wan
                .as_ref()
                .map(|(deadline, image)| (*deadline, image.sources.as_ref()));
            let regional_peer = self.mesh_outbound.as_ref().map(|_| mesh::Member {
                node: remote.0,
                generation: remote.1,
            });
            super::relay::reconcile_wan_receives(
                actor,
                network,
                session,
                regional_peer,
                sources,
                now,
            );
            let acknowledged = self
                .remote_wan
                .as_ref()
                .map(|(deadline, image)| (*deadline, image.routes.as_ref()));
            self.wan_sends.step(
                actor,
                network,
                &self.exports,
                &self.local_wan_sources,
                acknowledged,
                now,
            );
            if actor.receipt_trust.as_ref().is_some_and(Authority::ready) {
                actor.drive_wan_target_demands(network, &self.lane, self.epoch, now);
            }
            let offers = actor
                .links
                .as_mut()
                .map_or_else(Box::default, |links| links.wan_offers(network));
            if self
                .local_wan_receipts
                .iter()
                .any(|ack| !offers.contains(ack))
            {
                self.sender.invalidate();
            }
            if self.local_wan_receipts != offers {
                self.image_refresh.announce = true;
            }
            self.local_wan_receipts = offers;
            let retired = self.wan_retired_labels();
            if self.image_refresh.retired != retired {
                self.image_refresh.announce |= !retired.is_empty();
                self.image_refresh.retired = retired;
            }
        }
    }

    fn accepts_direct_interest(&self, actor: &ControllerActor) -> bool {
        self.network.is_some()
            && self.mesh_outbound.is_none()
            && actor.receipt_trust.as_ref().is_some_and(Authority::ready)
    }

    fn step(
        &mut self,
        actor: &mut ControllerActor,
        remote: (NodeId, NonZeroU64),
        last_revision: &mut u64,
        now: Instant,
    ) {
        if !self.lane.is_ready() {
            return;
        }
        if self
            .remote_wan
            .as_ref()
            .is_some_and(|(expires, _)| now >= *expires)
        {
            self.remote_wan = None;
        }
        let session = if let Some(session) = self.session {
            session
        } else {
            let session = match actor.open_ownership_peer(remote.0, remote.1, self.network) {
                Ok(session) => session,
                Err(error) => {
                    tracing::debug!(?remote, ?error, "ownership open rejected");
                    return;
                }
            };
            tracing::debug!(?remote, "ownership opened");
            self.session = Some(session);
            session
        };
        let Some(expires_at) = self.reply_deadline(now) else {
            return;
        };
        if let Some(network) = self.network {
            self.refresh_media(actor, remote, session, network, now);
        }
        if !self.awaiting_wan_refresh
            && self.image_refresh.announce
            && now >= self.image_refresh.announce_after
            && self
                .lane
                .try_send(transfer::IMAGE_CHANGED.into(), expires_at)
                .is_ok()
        {
            self.image_refresh.announce = false;
            self.image_refresh.announce_after =
                now.checked_add(IMAGE_REFRESH_MIN_INTERVAL).unwrap_or(now);
        }
        self.flush_ownership_image(actor, now);
        let probe = self.accepts_direct_interest(actor)
            && self.send_direct_interests(actor, expires_at, now);
        // Schedule the local pull before responding to the peer's bulk window.
        // Both directions remain bounded even when media or the peer is stalled.
        if self.image_refresh.pull && now >= self.image_refresh.pull_after {
            self.image_refresh.pull = false;
            self.image_refresh.pull_after =
                now.checked_add(IMAGE_REFRESH_MIN_INTERVAL).unwrap_or(now);
            // A replacement grant may have invalidated the image in the current round.
            let _ = self.reader.start(now);
        } else if probe || (now >= self.refresh && !self.reader.pending(now)) {
            if probe {
                self.image_refresh.pull_after =
                    now.checked_add(IMAGE_REFRESH_MIN_INTERVAL).unwrap_or(now);
            }
            let _ = self.reader.start(now);
        }
        if let Some(frame) = self.reader.pull(now) {
            let _ = self.lane.try_send(frame, expires_at);
        }
        if let Some(offer) = actor.publisher_handoffs.offer(remote, now) {
            let _ = self.lane.try_send(offer, expires_at);
        }
        if !actor.standby_outbox.is_empty()
            && let Some(Authority::Provisioned(trust)) = &actor.receipt_trust
            && actor.provisioned_claim_views_ready(trust, now)
        {
            actor
                .standby_outbox
                .send(&self.lane, expires_at, &mut self.standby_cursor);
        }
        self.drain_control(actor, remote, session, last_revision, now);
        if self.network.is_some() && actor.regional_routing.is_none() {
            self.drive_catalog_reads(actor, remote, expires_at, now);
        }
        if let Some(exchange) = &mut self.declarations {
            let desired = actor
                .catalog
                .declaration_rooms(actor)
                .into_iter()
                .map(|room| Declaration {
                    project: room.project,
                    room: room.room,
                    kind: Kind::Queryable,
                })
                .collect();
            exchange.step(
                &desired,
                |declaration| {
                    let room = ProjectRoomKey {
                        project: declaration.project,
                        room: declaration.room,
                    };
                    match declaration.kind {
                        Kind::Queryable => actor.core.registry.has_room(&room),
                        Kind::Subscriber => actor.lifecycle.has_local_subscriber(room),
                    }
                },
                &self.lane,
                expires_at,
                now,
            );
        }
        self.flush_mesh(actor.regional_mesh.as_ref(), expires_at, now);
    }
}

impl ControllerActor {
    #[cfg(test)]
    pub(in crate::control::controller) fn install_catalog_fixture(
        &mut self,
        remote: NodeId,
        roles: (Role, Role),
        lane: PeerControl,
        now: Instant,
    ) {
        let network = self
            .links
            .get_or_insert_with(|| {
                crate::control::link::Links::new(pulsebeam_link::LinkControl::new().unwrap(), now)
            })
            .reserve_wan_peer()
            .unwrap();
        let remote = (remote, NonZeroU64::MIN);
        let mut peer = Peer::new(remote, Transport::CatalogFixture, None, now);
        let mut association = Association::new(
            Some(network),
            lane,
            Some(Exchange::new(roles.0, roles.1)),
            now,
            now,
        );
        // There is no WAN ownership snapshot renewal in this catalog fixture.
        // Regional declarations and catalog reads still use production deadlines.
        association.live_until = now + Duration::from_secs(60);
        association.session = Some(self.open_ownership_peer(remote.0, remote.1, None).unwrap());
        peer.association = Some(association);
        self.provisioned_peers.push(peer);
    }

    pub(crate) fn add_provisioned_peer(
        &mut self,
        spec: ProvisionedPeer,
        wan_host: crate::link::wan_host::Provisioner,
        regional: Option<mesh::Port>,
    ) -> anyhow::Result<()> {
        let media = WanHost {
            peer: Some(spec.transport.clone()),
            generation: spec.local.1,
            host: wan_host,
        };
        let transport = match regional {
            Some(port) => Transport::Regional {
                media,
                port: ControlPort {
                    sessions: ControlSessions::Exact(port.sessions),
                    roles: port.roles,
                    cost: port.cost,
                },
            },
            None => Transport::Wan(media),
        };
        self.register_provisioned_peer(spec, transport)
    }

    pub(crate) fn add_enrolled_ownership_peer(
        &mut self,
        spec: EnrolledPeer,
        wan_host: crate::link::wan_host::Provisioner,
        credentials: MediaCredentials,
        roles: (Role, Role),
        cost: mesh::LinkCost,
    ) -> anyhow::Result<()> {
        let generation = spec.local.1;
        self.register_provisioned_peer(
            spec,
            Transport::Regional {
                port: ControlPort {
                    sessions: ControlSessions::Enrolled {
                        lane: None,
                        credentials,
                    },
                    roles,
                    cost,
                },
                media: WanHost {
                    peer: None,
                    generation,
                    host: wan_host,
                },
            },
        )
    }

    pub(crate) fn add_ownership_peer(
        &mut self,
        spec: ReceiptPeer,
        sessions: Option<mpsc::Receiver<PeerControl>>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.lifecycle
                .member()
                .and_then(|member| member.origin(spec.remote.0))
                .is_some(),
            "ownership peer has no provisioned Fabric origin"
        );
        let transport = match sessions {
            Some(sessions) => Transport::Ownership(sessions),
            None => Transport::Admitted(None),
        };
        self.register_receipt_peer(spec, transport, None)
    }

    fn register_provisioned_peer<T>(
        &mut self,
        spec: ProvisionedPeer<T>,
        transport: Transport,
    ) -> anyhow::Result<()> {
        let relay_from = spec.relay_from;
        self.register_receipt_peer(spec.into(), transport, relay_from)
    }

    fn register_receipt_peer(
        &mut self,
        spec: ReceiptPeer,
        transport: Transport,
        relay_from: Option<NodeId>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            spec.authority_epoch != [0; 16],
            "empty ownership authority epoch"
        );
        let issuer = |(node, incarnation)| Issuer {
            trust_domain: spec.authority_epoch,
            node,
            incarnation,
        };
        let mesh_identity = if let Transport::Regional { port, .. } = &transport {
            anyhow::ensure!(
                port.roles.0.adjacent(port.roles.1),
                "invalid regional adjacency roles"
            );
            let role = port.roles.0;
            let local = mesh::Member {
                node: spec.local.0,
                generation: spec.local.1,
            };
            anyhow::ensure!(
                self.regional_mesh
                    .as_ref()
                    .is_none_or(|mesh| mesh.identity() == (local, role)),
                "inconsistent regional mesh identity"
            );
            Some((local, role))
        } else {
            None
        };
        let local = issuer(spec.local);
        let remote = issuer(spec.remote);
        match &mut self.receipt_trust {
            Some(Authority::Provisioned(trust)) => {
                anyhow::ensure!(
                    trust.matches_local(local, spec.receipt_key.public_key()),
                    "inconsistent provisioned receipt authority"
                );
                trust
                    .pin_peer(remote, spec.peer_receipt_key)
                    .map_err(|_| anyhow::anyhow!("invalid additional receipt authority"))?;
            }
            Some(Authority::Local(_)) => {
                anyhow::bail!("cannot mix local and provisioned receipt authority")
            }
            None => {
                let trust = Trust::new(local, spec.receipt_key, remote, spec.peer_receipt_key)
                    .map_err(|_| anyhow::anyhow!("invalid provisioned receipt authority"))?;
                self.receipt_trust = Some(Authority::Provisioned(Box::new(trust)));
            }
        }
        if let Some((local, role)) = mesh_identity {
            self.regional_mesh
                .get_or_insert_with(|| mesh::Exchange::new(local, role, Instant::now()));
        }
        self.provisioned_peers.push(Peer::new(
            spec.remote,
            transport,
            relay_from,
            Instant::now(),
        ));
        Ok(())
    }

    pub(in crate::control) fn admit_ownership_boot(
        &mut self,
        admission: AdmittedBoot,
        now: Instant,
    ) -> anyhow::Result<()> {
        let boot = admission.into_session();
        let peer = self
            .provisioned_peers
            .iter_mut()
            .find(|peer| peer.remote.0 == boot.peer.node)
            .ok_or_else(|| anyhow::anyhow!("admitted boot has no ownership slot"))?;
        let (lane, carrier) = match &mut peer.transport {
            Transport::Admitted(lane) => (lane, None),
            Transport::Regional { port, media } => {
                let ControlSessions::Enrolled { lane, credentials } = &mut port.sessions else {
                    anyhow::bail!("admitted ownership boot requires an enrolled slot");
                };
                (lane, Some((credentials, media)))
            }
            _ => anyhow::bail!("admitted ownership boot requires an enrolled slot"),
        };
        let generation = boot.peer.generation;
        if generation < peer.remote.1 {
            return Ok(());
        }
        let mut superseded = None;
        if generation > peer.remote.1 {
            let Some(Authority::Provisioned(trust)) = &mut self.receipt_trust else {
                anyhow::bail!("enrolled ownership boot requires provisioned receipt authority");
            };
            trust
                .advance_peer(Issuer {
                    node: boot.peer.node,
                    incarnation: generation,
                    trust_domain: trust.issuer().trust_domain,
                })
                .map_err(|error| anyhow::anyhow!("advancing receipt authority: {error:?}"))?;
            peer.remote.1 = generation;
            peer.last_revision = 0;
            peer.last_stream = 0;
            superseded = peer.association.take();
        }
        if let Some((credentials, media)) = carrier {
            media.peer =
                Some(credentials.pin(pulsebeam_link::wan::Fingerprint::from_bytes(boot.boot_id)));
        }
        *lane = boot.control.is_ready().then_some(boot.control);
        peer.next_step = now;
        if let Some(old) = superseded {
            if let Some(session) = old.session {
                let _ = self.close_ownership_peer(session);
            }
            if let Some(network) = old.network {
                self.close_link_peer(network);
            }
        }
        Ok(())
    }

    pub(in crate::control) fn drive_provisioned_peers(&mut self, now: Instant) {
        if !self.standby_outbox.is_empty() {
            self.refresh_standby_outbox(now, super::SystemTime::now());
        }
        let mut peers = std::mem::take(&mut self.provisioned_peers);
        if let Some(mesh) = &mut self.regional_mesh {
            mesh.reconcile(
                peers
                    .iter()
                    .filter_map(|peer| peer.live_mesh_link(now))
                    .collect(),
                now,
            );
        }
        self.reconcile_wan_transit(&mut peers, now);
        for peer in &mut peers {
            peer.step(self, now);
        }
        self.provisioned_peers = peers;
        self.drive_regional_routing(now);
    }

    fn reconcile_wan_transit(&mut self, peers: &mut [Peer], now: Instant) {
        let is_router = self
            .regional_mesh
            .as_ref()
            .is_some_and(|mesh| mesh.identity().1 == Role::Router);
        if !is_router && !peers.iter().any(|peer| peer.relay_from.is_some()) {
            return;
        }
        let Some(local) = self.receipt_trust.as_ref().map(|trust| trust.issuer().node) else {
            return;
        };
        let mut desired = HashSet::new();
        if let Some(links) = &mut self.links {
            links.reap();
        }
        for index in 0..peers.len() {
            let (before, rest) = peers.split_at_mut(index);
            let [child, after @ ..] = rest else { break };
            let child_member = child.mesh_member();
            let Some(outbound) = &mut child.association else {
                continue;
            };
            let regional = outbound.mesh_outbound.is_some();
            let mut advertisements = Vec::<wan_transit::Advertisement>::new();
            let mut exports = Vec::new();
            let authority = self.receipt_trust.as_ref().is_some_and(Authority::ready);
            for parent in before.iter().chain(after.iter()) {
                if (!regional || child.relay_from.is_some())
                    && child.relay_from != Some(parent.remote.0)
                {
                    continue;
                }
                let Some(upstream) = parent
                    .association
                    .as_ref()
                    .filter(|assoc| assoc.has_live_view(now))
                else {
                    continue;
                };
                let (Some(session), Some((deadline, image))) =
                    (upstream.session, &upstream.remote_wan)
                else {
                    continue;
                };
                if now >= *deadline || regional != upstream.mesh_outbound.is_some() {
                    continue;
                }
                let Some(network) = upstream.network else {
                    continue;
                };
                for &source in &image.sources {
                    if advertisements.len() >= super::relay::LIMIT {
                        break;
                    }
                    let Some(lineage) = source
                        .lineage
                        .and_then(|path| path.extend(local))
                        .filter(|path| path.can_send_to(child_member.node))
                    else {
                        continue;
                    };
                    if regional {
                        let Some(path) = source
                            .origin
                            .and_then(|origin| self.regional_mesh.as_ref()?.path(origin))
                        else {
                            continue;
                        };
                        if !is_router
                            || !authority
                            || path.first() != Some(&parent.mesh_member())
                            || path.contains(&child_member)
                        {
                            continue;
                        }
                    }
                    let publication = source.publisher.publication;
                    let Some(canonical) = self.lifecycle.ingress_peer(source.room, publication)
                    else {
                        continue;
                    };
                    let Some((key, fact)) =
                        self.peer_ownership
                            .session_facts(session, now)
                            .find(|(key, fact)| {
                                source.matches_fact(**key, fact)
                                    && (canonical == network
                                        || (regional
                                            && self
                                                .peer_ownership
                                                .network_fact(canonical, **key, now)
                                                == Some(*fact)))
                            })
                    else {
                        continue;
                    };
                    if advertisements
                        .iter()
                        .any(|old| old.source.same_source(source))
                    {
                        continue;
                    }
                    let mut ad = wan_transit::Advertisement {
                        source: WanSource {
                            lineage: Some(lineage),
                            offer_cut: None,
                            ..source
                        },
                        endpoint: (*key, fact.clone()),
                        upstream: network,
                        upstream_cut: source.offer_cut,
                        expires: *deadline,
                    };
                    ad.source.offer_cut = outbound
                        .transit_advertisements
                        .iter()
                        .find(|old| now < old.expires && old.same_source(&ad))
                        .and_then(|old| old.source.offer_cut)
                        .or_else(|| outbound.next_offer_cut());
                    if ad.source.offer_cut.is_none() {
                        continue;
                    }
                    let demanded = !regional
                        || (outbound.has_live_view(now)
                            && outbound.local_wan_sources.iter().any(|offered| {
                                offered.same_source(ad.source)
                                    && offered.offer_cut == ad.source.offer_cut
                            })
                            && outbound.remote_wan.as_ref().is_some_and(|(until, image)| {
                                now < *until
                                    && image.routes.iter().any(|&ack| ad.source.matches_ack(ack))
                            }));
                    if demanded
                        && desired.insert((source.room, publication, canonical))
                        && let Some(outcome) = self.lifecycle.set_wan_transit(
                            source.room,
                            publication,
                            canonical,
                            true,
                            &self.core.registry,
                        )
                    {
                        self.publish_track_lifecycle(outcome);
                    }
                    if let Some((input, expires)) = demanded
                        .then(|| self.links.as_ref()?.provisioned_input(network, source, now))
                        .flatten()
                    {
                        let expires = expires.min(ad.expires);
                        exports.push(wan_transit::Export {
                            source: ad.source,
                            input,
                            expires,
                        });
                        if !regional {
                            ad.expires = expires;
                        }
                    } else if !regional {
                        continue;
                    }
                    advertisements.push(ad);
                }
            }
            let same_offer = |old: &wan_transit::Advertisement,
                              new: &wan_transit::Advertisement| {
                old.same_source(new) && old.source.offer_cut == new.source.offer_cut
            };
            let withdrew = outbound
                .transit_advertisements
                .iter()
                .any(|old| !advertisements.iter().any(|new| same_offer(old, new)));
            if withdrew {
                outbound.sender.invalidate();
            }
            outbound.image_refresh.announce |= withdrew
                || advertisements.iter().any(|new| {
                    !outbound
                        .transit_advertisements
                        .iter()
                        .any(|old| same_offer(old, new))
                });
            outbound.transit_advertisements = advertisements;
            outbound.exports = exports;
        }
        let mut retired: Vec<_> = self
            .lifecycle
            .wan_transit_demands()
            .filter(|demand| !desired.contains(demand))
            .collect();
        retired.sort_by_key(|&(room, publication, network)| {
            (super::relay::Key::new(room, publication), network.epoch())
        });
        for (room, publication, network) in retired {
            if let Some(outcome) = self.lifecycle.set_wan_transit(
                room,
                publication,
                network,
                false,
                &self.core.registry,
            ) {
                self.publish_track_lifecycle(outcome);
            }
        }
    }
}
