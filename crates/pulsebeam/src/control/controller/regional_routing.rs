//! Bounded catalog and media owner reads over the region tree. Routing membership and border
//! sessions are independent of publisher issuers and ownership observations.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    num::NonZeroU64,
    time::SystemTime,
};

use pulsebeam_core::{auth::ApiSigningKey, identity::NodeId};
use pulsebeam_fabric::regional::{
    forwarding, frames,
    routes::{Border, RoutedPeer},
};
use pulsebeam_link::{NetworkId, NetworkPeer, PeerControl};
use pulsebeam_runtime::{sync::mpsc, time::Instant};

use crate::{
    clock::reference::Snapshot,
    cluster::{
        RegionTree,
        admission::{AdmittedBoot, BootSession, DiscoveryPort, MediaCredentials},
        boot_announcement,
        mesh::{Member, Port},
    },
    control::{
        lifecycle::{RoutedIngressDemand, RoutedIngressResidence},
        peer_io::PeerIo,
    },
    entity::{ConnectionId, EndpointKey},
    track::Track,
};

use super::{
    ControllerActor,
    catalog::{
        neighbor::{
            self, Get, MessageOnStream,
            client::{Order, Reads, Window},
        },
        responders::DeclarationId,
    },
    peer_ownership::{provisioned::Peer, relay::wan_source::WanSourceWindow},
};

mod discovery;
mod media_branch;
mod media_client;
mod media_ingress;
mod media_permit;
mod media_protection;
mod media_read;
#[cfg(feature = "sim")]
mod sim;

use forwarding::{Arrival, Forwarding, Link, Links, Router};
pub(super) fn recognizes(frame: &[u8]) -> bool {
    frames::recognizes(frame) || discovery::recognizes(frame)
}

const INBOX_CAPACITY: usize = 64;
const DISCOVERY_INBOX_CAPACITY: usize = 16;
const BORDER_QUANTUM: usize = 4;
const ADMISSION_QUANTUM: usize = 16;

// A routed read is anchored to the target member and the owner's row revision,
// not to a declaration or stream belonging to a replaceable next hop.
pub(super) const ROUTED: DeclarationId = DeclarationId {
    stream: NonZeroU64::MIN,
    interest: NonZeroU64::MIN,
    changed_at: NonZeroU64::MIN,
};

struct EnrolledBorder {
    transport: MediaCredentials,
    host: crate::link::wan_host::Provisioner,
    current: Option<Member>,
}

type Connected<'a> = pulsebeam_fabric::regional::routes::Connected<'a, Peer>;

impl RoutedPeer for Peer {
    fn member(&self) -> Member {
        self.regional_member()
    }

    fn control(&self, member: Member) -> Option<(NonZeroU64, &PeerControl)> {
        self.routed_control(member)
    }

    fn media(&self, member: Member) -> Option<NetworkId> {
        self.routed_media(member)
    }
}

pub(super) struct Routing {
    local: Member,
    tree: RegionTree,
    epoch: Instant,
    borders: BTreeMap<Member, Border>,
    enrolled_borders: BTreeMap<NodeId, EnrolledBorder>,
    admitted_boots: Option<mpsc::Receiver<AdmittedBoot>>,
    discovery: Option<discovery::Discovery>,
    discovery_inbox: VecDeque<(Link, Box<[u8]>)>,
    inbox: VecDeque<(Link, Box<[u8]>)>,
    forwarding: Forwarding,
    terminal: Option<RegionalTerminal>,
    media_branches: media_branch::Leases,
    media_sends: media_branch::OriginSends,
    media_receives: media_ingress::Receives,
    protected_transit: media_protection::Transit,
    protected_base_stream_bps: Option<NonZeroU64>,
    protected_receivers: media_protection::Receivers,
}

struct RegionalTerminal {
    reads: BTreeMap<Member, Reads>,
    media_key: Option<ApiSigningKey>,
    media_owner: media_read::OwnerReads,
    media_targets: Vec<Member>,
    media_client: media_client::Client,
}

impl RegionalTerminal {
    fn new(tree: &RegionTree, local: Member, protection: bool) -> Self {
        let reads = tree
            .catalog_members()
            .filter(|&member| member != local)
            .map(|member| (member, Reads::default()))
            .collect();
        let media_targets = tree
            .catalog_members()
            .filter(|&member| {
                member != local && Self::media_target(tree, local, member, protection)
            })
            .collect();
        Self {
            reads,
            media_key: None,
            media_owner: media_read::OwnerReads::default(),
            media_targets,
            media_client: media_client::Client::default(),
        }
    }

    fn media_target(tree: &RegionTree, local: Member, member: Member, protection: bool) -> bool {
        tree.media_key(member).is_some()
            && (protection || tree.region(member) != tree.region(local))
    }

    fn withdraw_boot(&mut self, member: Member) {
        self.reads.remove(&member);
        self.media_targets.retain(|candidate| *candidate != member);
        self.media_client.withdraw_member(member);
    }

    fn admit_boot(&mut self, tree: &RegionTree, local: Member, member: Member, protection: bool) {
        self.reads
            .retain(|old, _| old.node != member.node || *old == member);
        if tree.catalog_members().any(|candidate| candidate == member) {
            self.reads.entry(member).or_default();
        }
        self.media_targets
            .retain(|old| old.node != member.node || *old == member);
        if self.reads.contains_key(&member)
            && Self::media_target(tree, local, member, protection)
            && !self.media_targets.contains(&member)
        {
            self.media_targets.push(member);
        }
    }
    fn drive(
        &mut self,
        actor: &ControllerActor<'_>,
        router: &Router<'_, Connected<'_>>,
        forwarding: &mut Forwarding,
        now: Instant,
        wall: SystemTime,
    ) -> Vec<super::catalog::CurrentFuture> {
        if let Some(key) = &self.media_key {
            self.media_owner.flush(actor, router, key, now, wall);
        }
        let mut changed = Vec::new();
        for (&owner, reads) in &mut self.reads {
            let orders = orders(actor, owner);
            reads.prune(&orders, now, |watch| changed.push(watch));
            reads.send(&orders, now, |id, order, after, revision| {
                let Some(discover) = actor.catalog.discover_for(actor, order.demand.watch) else {
                    return false;
                };
                let get = Get {
                    project: order.demand.watch.scope.room.project,
                    discover,
                    interest: ROUTED.interest,
                    after,
                    revision,
                };
                get.encode(id).is_some_and(|payload| {
                    let [attempt, ..] = id.get().to_le_bytes();
                    forwarding
                        .request(
                            router,
                            owner,
                            attempt,
                            &payload,
                            now,
                            forwarding::ROUTED_READ_TTL,
                        )
                        .is_some()
                })
            });
        }
        self.media_client
            .step(actor, router, forwarding, &self.media_targets, now, wall);
        changed
    }
}

impl Routing {
    pub(super) fn protected_media(
        &self,
        actor: &ControllerActor<'_>,
        room: crate::entity::ProjectRoomKey,
        publication: crate::entity::PublicationKey,
        now: Instant,
    ) -> bool {
        self.protection_plan(actor, room, publication, now)
            .zip(actor.peer.links.as_ref())
            .is_some_and(|(plan, links)| self.protected_receivers.protected(links, &plan, now))
    }

    fn protection_plan(
        &self,
        actor: &ControllerActor<'_>,
        room: crate::entity::ProjectRoomKey,
        publication: crate::entity::PublicationKey,
        now: Instant,
    ) -> Option<media_protection::ReceiverPlan<'_>> {
        let wire_bps = self.protected_base_stream_bps?;
        let wall = SystemTime::now();
        let mut demands = self
            .terminal
            .as_ref()?
            .media_client
            .demands()
            .filter(|demand| {
                demand.source.room == room
                    && demand.source.publisher.publication == publication
                    && demand.authorized(actor, now, wall)
            });
        let demand = demands.next()?;
        if demands.next().is_some() {
            return None;
        }
        let router = Router {
            local: self.local,
            tree: &self.tree,
            links: Connected {
                epoch: self.epoch,
                now,
                mesh: actor.network.regional_mesh.as_ref(),
                peers: &actor.network.provisioned_peers,
                borders: &self.borders,
            },
        };
        media_protection::ReceiverPlan::new(&router, demand, wire_bps, now)
    }

    pub(super) fn drain_media_relay(
        &mut self,
        actor: &mut ControllerActor<'_>,
        room: crate::entity::ProjectRoomKey,
        publication: crate::entity::PublicationKey,
        relay: Member,
        now: Instant,
    ) -> bool {
        let Some((plan, links)) = self
            .protection_plan(actor, room, publication, now)
            .zip(actor.peer.links.as_ref())
        else {
            return false;
        };
        let Some(primary) = self
            .protected_receivers
            .drainable_primary(links, &plan, relay, now)
        else {
            return false;
        };
        let (endpoint, source) = (plan.demand.endpoint, plan.demand.source);
        let Some(links) = actor.peer.links.as_mut() else {
            return false;
        };
        let Some(withdrawals) = self
            .media_receives
            .drain_primary(links, endpoint, source, primary, relay, now)
        else {
            return false;
        };
        let protected = self
            .protected_receivers
            .retire_relay(links, source, relay, now);
        let router = Router {
            local: self.local,
            tree: &self.tree,
            links: Connected {
                epoch: self.epoch,
                now,
                mesh: actor.network.regional_mesh.as_ref(),
                peers: &actor.network.provisioned_peers,
                borders: &self.borders,
            },
        };
        for withdrawal in withdrawals {
            withdrawal.send(&router);
        }
        for withdrawal in protected {
            withdrawal.send(&router);
        }
        true
    }

    pub(super) fn independent_media_repair(
        &self,
        actor: &ControllerActor<'_>,
        interest: crate::route::fabric::network_repair::MediaInterest,
        now: Instant,
    ) -> Option<crate::route::fabric::network_repair::MediaInterest> {
        let links = actor.peer.links.as_ref()?;
        let source = links.protected_wan_source(interest.parent, now)?;
        let plan = self.protection_plan(actor, source.room, source.publisher.publication, now)?;
        if !plan.demand.source.same_window(source) || plan.demand.source.origin != source.origin {
            return None;
        }
        let parent = self
            .protected_receivers
            .alternate_repair_parent(links, &plan, interest, now)?;
        #[cfg(feature = "sim")]
        crate::sim_metrics::wan_repair::selected_independent_repair(
            interest.parent.ingress.association,
            parent.ingress.association,
            interest.position,
        );
        Some(crate::route::fabric::network_repair::MediaInterest { parent, ..interest })
    }

    pub(super) fn media_repair_grants(
        &self,
        admitted: bool,
        peer: NetworkId,
        demand: super::peer_ownership::media_repair::Demand,
        now: Instant,
    ) -> [Option<super::peer_ownership::media_repair::Grant>; 3] {
        [
            self.media_sends
                .media_repair_grant(admitted, peer, demand, now),
            self.media_receives.media_repair_grant(peer, demand, now),
            self.protected_transit.media_repair_grant(peer, demand, now),
        ]
    }

    pub(super) fn target_demand_grants(
        &self,
        admitted: bool,
        peer: NetworkId,
        demand: super::peer_ownership::target_demand::Demand,
        now: Instant,
    ) -> [Option<super::peer_ownership::media_repair::Grant>; 2] {
        [
            self.media_sends
                .live_media_grant(admitted, peer, demand, now),
            self.media_receives.live_media_grant(peer, demand, now),
        ]
    }

    pub(super) fn request_border_media_refresh(
        &self,
        interest: crate::route::fabric::network_repair::MediaInterest,
        now: Instant,
    ) {
        if let Some((_, lane)) = self
            .borders
            .values()
            .find(|border| border.media() == Some(interest.parent.ingress.association))
            .and_then(Border::live)
        {
            super::peer_ownership::media_repair::Demand::send_refresh(
                lane, self.epoch, interest, now,
            );
        }
    }

    pub(super) fn catalog_coverage_members(&self) -> impl Iterator<Item = Member> + '_ {
        self.tree
            .catalog_coverage_members()
            .filter(|member| *member != self.local)
    }

    pub(super) fn catalog_members(&self) -> impl Iterator<Item = Member> + '_ {
        self.terminal
            .iter()
            .flat_map(|edge| edge.reads.keys().copied())
    }

    pub(super) fn window(&self, member: Member, order: Order, now: Instant) -> Option<&Window> {
        self.terminal
            .as_ref()?
            .reads
            .get(&member)?
            .window(order, now)
    }

    pub(super) fn enqueue(&mut self, member: Member, stream: NonZeroU64, bytes: Box<[u8]>) {
        let input = (Link { member, stream }, bytes);
        if discovery::recognizes(&input.1) {
            if self.discovery.is_some() && self.discovery_inbox.len() < DISCOVERY_INBOX_CAPACITY {
                self.discovery_inbox.push_back(input);
            }
        } else if self.inbox.len() < INBOX_CAPACITY {
            self.inbox.push_back(input);
        }
    }

    fn withdraw_boot(&mut self, member: Member) {
        self.tree.withdraw_boot(member);
        if let Some(edge) = &mut self.terminal {
            edge.withdraw_boot(member);
        }
        self.inbox.retain(|(link, _)| link.member != member);
        self.media_branches.withdraw_member(member);
    }

    fn admit_boot(&mut self, member: Member) -> bool {
        let previous = self.tree.current_member(member.node);
        if !self.tree.admit_boot(member) {
            return false;
        }
        if let Some(old) = previous
            && old != member
        {
            #[cfg(feature = "sim")]
            let held = sim::before_replacement(self.local, old, &self.inbox);
            self.withdraw_boot(old);
            #[cfg(feature = "sim")]
            sim::after_replacement(self.local, old, member, &self.inbox, held);
        }
        // Unrelated reads and branches keep their original leases. A restarted
        // target no longer has the old boot's catalog row and window namespace.
        if let Some(edge) = &mut self.terminal {
            edge.admit_boot(
                &self.tree,
                self.local,
                member,
                self.protected_base_stream_bps.is_some(),
            );
        }
        self.inbox
            .retain(|(link, _)| link.member.node != member.node || link.member == member);
        true
    }

    fn drive(&mut self, turn: &mut super::PeerTurn<'_, '_>, now: Instant) {
        use super::peer_ownership::media_repair::Demand;
        let mut refreshes = Vec::new();
        let mut target_updates = Vec::new();
        let mut target_budgets = Vec::new();
        for (&member, border) in &mut self.borders {
            border.advance();
            for _ in 0..BORDER_QUANTUM {
                if self.inbox.len() >= INBOX_CAPACITY {
                    break;
                }
                let Some((stream, bytes)) = border.try_recv() else {
                    break;
                };
                if discovery::recognizes(&bytes) {
                    if self.discovery.is_some()
                        && self.discovery_inbox.len() < DISCOVERY_INBOX_CAPACITY
                    {
                        self.discovery_inbox
                            .push_back((Link { member, stream }, bytes));
                    }
                } else if frames::recognizes(&bytes) {
                    self.inbox.push_back((Link { member, stream }, bytes));
                } else if let Some((network, demand)) =
                    border.media().zip(Demand::decode_refresh(&bytes))
                {
                    refreshes.push((network, demand));
                } else if let Some((network, demand)) = border
                    .media()
                    .zip(super::peer_ownership::target_demand::Demand::decode(&bytes))
                {
                    target_updates.push((member, network, demand));
                } else if let Some((network, budget)) = border
                    .media()
                    .zip(super::peer_ownership::target_demand::Budget::decode(&bytes))
                {
                    target_budgets.push((network, budget));
                }
            }
        }
        let admitted = turn.network().receipt_ready();
        let refreshes = refreshes
            .into_iter()
            .filter_map(|(network, demand)| {
                let [origin, relay, _] = self.media_repair_grants(admitted, network, demand, now);
                let ((Some(grant), None) | (None, Some(grant))) = (origin, relay) else {
                    return None;
                };
                grant.into_refresh(demand)
            })
            .collect::<Vec<_>>();
        turn.parts().1.refresh_peer_media(refreshes);
        if admitted {
            for border in self.borders.values() {
                if let Some((network, (_, lane))) = border.media().zip(border.live()) {
                    turn.drive_wan_target_demands(network, lane, self.epoch, now);
                }
            }
            for (network, budget) in target_budgets {
                if let Some(actor) = turn.edge() {
                    actor.receive_wan_video_budget(network, budget, now);
                }
            }
            for (member, network, demand) in target_updates {
                let [origin, relay] = self.target_demand_grants(admitted, network, demand, now);
                if let (Some(grant), None) | (None, Some(grant)) = (origin, relay) {
                    if let Some((_, lane)) = self.borders.get(&member).and_then(Border::live) {
                        super::peer_ownership::target_demand::reply_with_budget(
                            turn.io(),
                            network,
                            lane,
                            self.epoch,
                            now,
                            demand,
                            grant.expires(),
                        );
                    }
                    grant.apply_target_demand(turn.io(), demand, now);
                }
            }
        }
        if let Some(discovery) = &mut self.discovery {
            let links = Connected {
                epoch: self.epoch,
                now,
                mesh: turn.network().regional_mesh.as_ref(),
                peers: &turn.network().provisioned_peers,
                borders: &self.borders,
            };
            let changes = discovery.drive(&self.tree, &links, &mut self.discovery_inbox, now);
            for change in changes {
                match change {
                    discovery::Change::Admit(member) => {
                        self.admit_boot(member);
                    }
                    discovery::Change::Withdraw(member) => self.withdraw_boot(member),
                }
            }
        }
        let serve = self.terminal.is_some()
            && self
                .tree
                .catalog_members()
                .any(|member| member == self.local);
        let wall_now = SystemTime::now();
        self.media_branches.expire(now, wall_now);
        while let Some((from, bytes)) = {
            #[cfg(feature = "sim")]
            {
                sim::pop_inbox(self.local, &mut self.inbox)
            }
            #[cfg(not(feature = "sim"))]
            {
                self.inbox.pop_front()
            }
        } {
            let router = Router {
                local: self.local,
                tree: &self.tree,
                links: Connected {
                    epoch: self.epoch,
                    now,
                    mesh: turn.network().regional_mesh.as_ref(),
                    peers: &turn.network().provisioned_peers,
                    borders: &self.borders,
                },
            };
            match self.forwarding.receive(&router, from, &bytes, now) {
                Some(Arrival::Request(ticket, request)) if serve => {
                    let (Some(edge), Some(actor)) = (&mut self.terminal, turn.edge_ref()) else {
                        continue;
                    };
                    if let Some(MessageOnStream::Get(id, get)) = neighbor::decode(request)
                        && let Some(reply) = get.serve_routed(id, actor)
                    {
                        router.reply(ticket, &reply, now);
                    } else if edge.media_key.is_some()
                        && let Some(get) = media_read::Get::decode(request)
                    {
                        edge.media_owner.enqueue(ticket, get);
                    }
                }
                Some(Arrival::Reply(owner, reply)) => {
                    let (Some(edge), Some(actor)) = (&mut self.terminal, turn.edge()) else {
                        continue;
                    };
                    if let Some(MessageOnStream::Reply(id, result)) = neighbor::decode(reply)
                        && let Some(reads) = edge.reads.get_mut(&owner)
                    {
                        let orders = orders(actor, owner);
                        if let Some((watch, result)) = reads.receive(id, result, now, &orders) {
                            actor.catalog.receive_remote(watch, result);
                        }
                    } else if let Some(reply) = media_read::Reply::decode(reply) {
                        edge.media_client
                            .receive(actor, &self.tree, owner, reply, now, wall_now);
                    }
                }
                Some(Arrival::Branch(request)) => {
                    if let Some(edge) = router.links.media_edge(from)
                        && let Some(lease) = self
                            .media_branches
                            .receive(&self.tree, self.local, edge, request, now, wall_now)
                        && lease.protection.is_none()
                    {
                        let label = lease.ack.window.ssrc();
                        if self
                            .media_receives
                            .transit_label_retired(edge.network, label)
                            && let Some(frame) = frames::Frame::BranchRetired(label).encode()
                        {
                            router.links.send(from, frame, lease.lifetime.expires);
                        }
                    }
                }
                Some(Arrival::BranchRetired(label)) => {
                    if let Some(edge) = router.links.media_edge(from)
                        && let Some(links) = turn.parts().1.links.as_mut()
                    {
                        self.media_receives.retire_remote_label(links, edge, label);
                    }
                }
                _ => {}
            }
        }
        if let (Some(edge), Some(actor)) = (&mut self.terminal, turn.edge()) {
            let router = Router {
                local: self.local,
                tree: &self.tree,
                links: Connected {
                    epoch: self.epoch,
                    now,
                    mesh: actor.network.regional_mesh.as_ref(),
                    peers: &actor.network.provisioned_peers,
                    borders: &self.borders,
                },
            };
            for watch in edge.drive(actor, &router, &mut self.forwarding, now, wall_now) {
                actor.catalog.notify(watch);
            }
        }
        let (client, media_owner) = match &mut self.terminal {
            Some(edge) => (Some(&edge.media_client), Some(&mut edge.media_owner)),
            None => (None, None),
        };
        let demands = || client.into_iter().flat_map(media_client::Client::demands);
        let router = Router {
            local: self.local,
            tree: &self.tree,
            links: Connected {
                epoch: self.epoch,
                now,
                mesh: turn.network().regional_mesh.as_ref(),
                peers: &turn.network().provisioned_peers,
                borders: &self.borders,
            },
        };
        let protected_plans = self
            .media_branches
            .protected()
            .filter_map(|lease| media_protection::TransitPlan::new(&router, lease))
            .collect();
        let receiver_plans = self
            .protected_base_stream_bps
            .map_or_else(media_protection::ReceiverPlans::default, |wire_bps| {
                media_protection::receiver_plans(&router, demands(), wire_bps, now)
            });
        let plans = media_ingress::plan(
            &router,
            demands(),
            self.media_branches.iter(),
            |target| client.map_or(0, |client| client.attempt_for(target)),
            self.protected_base_stream_bps.is_some(),
        );
        if let (Some(owner), Some(actor)) = (media_owner, turn.edge()) {
            owner.stage(actor, now, wall_now);
        }
        let updates = match turn {
            super::PeerTurn::Edge(actor) => {
                self.media_receives
                    .step(*actor, plans, &self.protected_receivers, now)
            }
            super::PeerTurn::Transit(_) => {
                self.media_receives
                    .step(turn.parts().1, plans, &self.protected_receivers, now)
            }
        };
        let io = turn.parts().1;
        let protected_updates = io
            .links
            .as_mut()
            .map(|links| self.protected_transit.step(links, protected_plans, now))
            .unwrap_or_default();
        let receiver_updates = self.protected_receivers.step(
            io,
            &self.media_receives,
            self.local,
            receiver_plans,
            now,
        );
        if let Some(actor) = turn.edge() {
            self.media_sends
                .step(actor, self.local, &self.media_branches, now, wall_now);
        }
        let router = Router {
            local: self.local,
            tree: &self.tree,
            links: Connected {
                epoch: self.epoch,
                now,
                mesh: turn.network().regional_mesh.as_ref(),
                peers: &turn.network().provisioned_peers,
                borders: &self.borders,
            },
        };
        for update in updates {
            update.send(&router);
        }
        for update in protected_updates.into_iter().chain(receiver_updates) {
            update.send(&router);
        }
    }
}

impl media_ingress::ReceiveContext for ControllerActor<'_> {
    fn io(&mut self) -> &mut PeerIo {
        &mut self.peer
    }

    fn has_local_endpoint(&self, endpoint: EndpointKey) -> bool {
        self.core.registry.get_endpoint(endpoint).is_some()
    }

    fn apply_viewers(
        &mut self,
        residence: RoutedIngressResidence,
        track: Track,
        receivers: HashSet<ConnectionId>,
        now: Instant,
    ) -> bool {
        let meta = track.meta().clone();
        let outcome = if receivers.is_empty() {
            self.lifecycle
                .withdraw_routed_ingress(residence, &self.core.registry, now)
        } else {
            self.lifecycle.apply_routed_ingress_demand(
                RoutedIngressDemand {
                    track,
                    peer: residence.peer,
                    receivers,
                },
                &self.core.registry,
                now,
            )
        };
        if let Some(outcome) = outcome {
            self.publish_track_lifecycle(outcome);
            self.notify_scoped_source_changed(&meta);
        }
        self.lifecycle.has_routed_ingress(residence)
    }

    fn withdraw_viewers(&mut self, residence: RoutedIngressResidence, now: Instant) {
        let meta = self
            .lifecycle
            .source_exact(residence.endpoint.room, residence.source.publication)
            .map(|track| track.meta().clone());
        if let Some(outcome) =
            self.lifecycle
                .withdraw_routed_ingress(residence, &self.core.registry, now)
        {
            self.publish_track_lifecycle(outcome);
            if let Some(meta) = meta {
                self.notify_scoped_source_changed(&meta);
            }
        }
    }

    fn observe_ladder(&mut self, source: WanSourceWindow, expires: Instant, now: Instant) {
        if let Some(track) = self
            .lifecycle
            .source_exact(source.room, source.publisher.publication)
        {
            source.refresh_track_ladder(track, expires, now);
        }
    }
}

fn orders(actor: &ControllerActor<'_>, owner: Member) -> Vec<Order> {
    actor
        .catalog
        .demands(actor, (owner.node, owner.generation))
        .map(|demand| Order {
            demand,
            declaration: ROUTED,
        })
        .collect()
}

impl super::PeerNetwork {
    pub(crate) fn set_region_tree(
        &mut self,
        edge_enabled: bool,
        local: Member,
        tree: RegionTree,
        epoch: Instant,
        protected_base_stream_bps: Option<NonZeroU64>,
    ) {
        let terminal = edge_enabled
            .then(|| RegionalTerminal::new(&tree, local, protected_base_stream_bps.is_some()));
        self.regional_routing = Some(Routing {
            local,
            tree,
            epoch,
            terminal,
            borders: BTreeMap::new(),
            enrolled_borders: BTreeMap::new(),
            admitted_boots: None,
            discovery: None,
            discovery_inbox: VecDeque::new(),
            inbox: VecDeque::new(),
            forwarding: Forwarding::default(),
            media_branches: media_branch::Leases::default(),
            media_sends: media_branch::OriginSends::default(),
            media_receives: media_ingress::Receives::default(),
            protected_transit: media_protection::Transit::default(),
            protected_base_stream_bps,
            protected_receivers: media_protection::Receivers::default(),
        });
    }

    pub(crate) fn set_regional_media_key(&mut self, key: &ApiSigningKey) -> anyhow::Result<()> {
        if let Some(routing) = self.regional_routing.as_mut()
            && let Some(edge) = &mut routing.terminal
            && let Some(pin) = routing.tree.media_key(routing.local)
        {
            anyhow::ensure!(
                key.public_key() == pin,
                "regional media verifier does not match the local identity key"
            );
            edge.media_key = Some(key.clone());
        }
        Ok(())
    }

    pub(crate) fn add_regional_border(&mut self, member: Member, port: Port) -> anyhow::Result<()> {
        let routing = self
            .regional_routing
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("border requires a region tree"))?;
        anyhow::ensure!(
            routing
                .tree
                .adjacency(routing.local, member)
                .is_some_and(|scope| scope.is_border() && scope.roles == port.roles),
            "invalid regional border port"
        );
        match routing.borders.entry(member) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Border::configured(port.sessions));
                Ok(())
            }
            std::collections::btree_map::Entry::Occupied(_) => {
                anyhow::bail!("duplicate regional border port")
            }
        }
    }

    pub(crate) fn attach_regional_border_media(
        &mut self,
        io: &mut crate::control::peer_io::PeerIo,
        remote: Member,
        peer: NetworkPeer,
        host: crate::link::wan_host::Provisioner,
    ) -> anyhow::Result<()> {
        let routing = self
            .regional_routing
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("border media requires a region tree"))?;
        let border = routing
            .borders
            .get_mut(&remote)
            .ok_or_else(|| anyhow::anyhow!("border media requires a registered control port"))?;
        anyhow::ensure!(
            border.media().is_none(),
            "duplicate border media association"
        );
        let links = io
            .links
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("border media requires a link controller"))?;
        let network = links
            .reserve_wan_peer()
            .map_err(|error| anyhow::anyhow!("reserving border media association: {error:?}"))?;
        let commands = host
            .open_media(peer, network, routing.local.generation)
            .map_err(|error| anyhow::anyhow!("opening border media path: {error:?}"))?;
        links
            .attach_wan_host(commands, crate::control::link::wan::Carriage::Border)
            .map_err(|error| anyhow::anyhow!("installing border media path: {error:?}"))?;
        links.identify_peer(network, remote.node);
        anyhow::ensure!(
            border.attach_media(network),
            "duplicate border media association"
        );
        Ok(())
    }

    pub(crate) fn set_regional_discovery(
        &mut self,
        epoch: [u8; 16],
        key: ApiSigningKey,
        direct: BTreeSet<NodeId>,
        clock: Snapshot,
        clocks: pulsebeam_queue::Receiver<Snapshot>,
        port: DiscoveryPort,
    ) -> anyhow::Result<()> {
        let routing = self
            .regional_routing
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("boot discovery requires a region tree"))?;
        anyhow::ensure!(
            routing.tree.discovery_key(routing.local) == Some(key.public_key()),
            "regional boot verifier does not match local signing key"
        );
        anyhow::ensure!(
            routing.discovery.is_none(),
            "regional boot discovery is already wired"
        );
        let scope = boot_announcement::Scope {
            epoch,
            roster: *routing.tree.fingerprint(),
        };
        routing.discovery = Some(discovery::Discovery::new(
            routing.local,
            scope,
            key,
            direct,
            clock,
            clocks,
            port,
        ));
        Ok(())
    }

    pub(crate) fn set_regional_boot_admissions(
        &mut self,
        admitted: mpsc::Receiver<AdmittedBoot>,
    ) -> anyhow::Result<()> {
        let routing = self
            .regional_routing
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("boot admission requires a region tree"))?;
        anyhow::ensure!(
            routing.admitted_boots.is_none(),
            "regional boot admission is already wired"
        );
        routing.admitted_boots = Some(admitted);
        Ok(())
    }

    pub(crate) fn add_enrolled_border(
        &mut self,
        peer: NodeId,
        transport: MediaCredentials,
        host: crate::link::wan_host::Provisioner,
    ) -> anyhow::Result<()> {
        let routing = self
            .regional_routing
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("border enrollment requires a region tree"))?;
        anyhow::ensure!(
            routing
                .tree
                .enrolled_adjacency(routing.local.node, peer)
                .is_some_and(|scope| scope.is_border()),
            "invalid enrolled border slot"
        );
        match routing.enrolled_borders.entry(peer) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(EnrolledBorder {
                    transport,
                    host,
                    current: None,
                });
                Ok(())
            }
            std::collections::btree_map::Entry::Occupied(_) => {
                anyhow::bail!("duplicate enrolled border slot")
            }
        }
    }
}

impl super::PeerTurn<'_, '_> {
    fn admit_border_boot(&mut self, boot: BootSession) -> anyhow::Result<()> {
        let routing = self
            .parts()
            .0
            .regional_routing
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("border admission requires a region tree"))?;
        let slot = routing
            .enrolled_borders
            .get_mut(&boot.peer.node)
            .ok_or_else(|| anyhow::anyhow!("admitted boot has no border slot"))?;
        let old_network = match slot.current.replace(boot.peer) {
            Some(old) if old != boot.peer => routing
                .borders
                .remove(&old)
                .and_then(|border| border.media()),
            _ => None,
        };
        let transport = slot.transport.pin(boot.media_leaf);
        let host = slot.host.clone();
        let needs_media = routing
            .borders
            .entry(boot.peer)
            .or_default()
            .media()
            .is_none();
        if let Some(network) = old_network {
            self.close_link_peer(network);
        }
        if needs_media {
            let (network, io) = self.parts();
            network.attach_regional_border_media(io, boot.peer, transport, host)?;
        }
        if let Some(border) = self
            .parts()
            .0
            .regional_routing
            .as_mut()
            .and_then(|routing| routing.borders.get_mut(&boot.peer))
        {
            border.install_lane(boot.control);
        }
        Ok(())
    }

    pub(super) fn drive_regional_boots(&mut self, now: Instant) {
        for _ in 0..ADMISSION_QUANTUM {
            let Some(routing) = &mut self.parts().0.regional_routing else {
                break;
            };
            let Some(boot) = routing
                .admitted_boots
                .as_mut()
                .and_then(|rx| rx.try_recv().ok())
            else {
                break;
            };
            let peer = boot.peer();
            if !routing.admit_boot(peer) {
                continue;
            }
            let installed = if routing.enrolled_borders.contains_key(&peer.node) {
                self.admit_border_boot(boot.into_session())
            } else {
                self.admit_ownership_boot(boot, now)
            };
            if let Err(error) = installed {
                tracing::warn!(%error, "could not install admitted regional boot");
            }
        }
    }
}

impl ControllerActor<'_> {
    pub(super) fn regional_selector_empty_confirmed(
        &self,
        owner: super::native_service::MediaInterestId,
        revision: u64,
        now: Instant,
    ) -> bool {
        self.network
            .regional_routing
            .as_ref()
            .and_then(|routing| routing.terminal.as_ref())
            .is_none_or(|edge| {
                edge.media_targets.is_empty()
                    || edge.media_client.empty_confirmed(owner, revision, now)
            })
    }

    #[cfg(test)]
    pub(super) fn drive_regional_routing(&mut self, now: Instant) {
        super::PeerTurn::Edge(self).drive_regional_routing(now);
    }
}

impl super::PeerTurn<'_, '_> {
    pub(super) fn drive_regional_routing(&mut self, now: Instant) {
        if let Some(mut routing) = self.parts().0.regional_routing.take() {
            routing.drive(self, now);
            let changes = routing
                .terminal
                .as_mut()
                .map_or_else(Default::default, |edge| {
                    edge.media_client.take_coverage_changes()
                });
            self.parts().0.regional_routing = Some(routing);
            if let Some(actor) = self.edge() {
                for owner in changes {
                    actor.observe_regional_selector_coverage(owner);
                }
            }
        }
    }
}
