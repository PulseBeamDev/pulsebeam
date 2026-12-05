use std::{
    future::{Future, poll_fn},
    task::Poll,
};

use crate::{entity::ConnectionId, log};
use pulsebeam_fabric::{
    declarations::Finalized,
    query::{CatalogCut, CatalogPeer},
    regional::Member,
};
use pulsebeam_link::{NetworkId, PeerControl};
use pulsebeam_runtime::{
    sync::CancellationToken,
    time::{self, Instant},
};

use super::{
    API_COMMAND_BUDGET, ControllerActor, ControllerCommand, OwnershipMode, SHARD_EVENT_BUDGET,
    SHARD_LOAD_POLL_INTERVAL, SHARD_UPDATE_EGRESS_BUDGET, ShardEvent, ShardEventMessage,
    describe_controller_metrics, mailbox, ownership, peer_ownership, peer_ownership::target_demand,
    publisher_handoffs, regional_routing,
};
use crate::{cluster::MAX_CATALOG_MEMBERS, control::peer_io::PeerIo, entity::ProjectRoomKey};

use super::catalog::{
    neighbor::client,
    owner,
    responders::{DeclarationId, Observation, ReadScope, Reply},
};

pub(crate) struct PeerNetwork {
    pub(super) provisioned_peers: Vec<peer_ownership::provisioned::Peer>,
    pub(super) regional_mesh: Option<crate::cluster::mesh::Exchange>,
    pub(super) regional_routing: Option<regional_routing::Routing>,
    pub(super) receipt_trust: Option<ownership::receipt::Authority>,
    pub(super) observations: ownership::observations::Observations,
    pub(super) selections: peer_ownership::Selections,
    pub(super) publisher_handoffs: publisher_handoffs::PublisherHandoffs,
}

impl PeerNetwork {
    pub(crate) fn new() -> Self {
        Self {
            provisioned_peers: Vec::new(),
            regional_mesh: None,
            regional_routing: None,
            receipt_trust: None,
            observations: peer_ownership::new_observations(),
            selections: peer_ownership::Selections::default(),
            publisher_handoffs: publisher_handoffs::PublisherHandoffs::default(),
        }
    }

    pub(crate) fn with_ownership_mode(
        mode: OwnershipMode,
        entropy: &mut pulsebeam_runtime::rand::Rng,
    ) -> Self {
        Self {
            receipt_trust: mode.receipt_trust(entropy),
            ..Self::new()
        }
    }

    pub(crate) fn set_publisher_handoff_store(
        &mut self,
        store: crate::cluster::handoff::Store,
    ) -> anyhow::Result<()> {
        self.publisher_handoffs.set_store(store)
    }

    pub(super) fn provisioned_claim_views_ready(
        &self,
        trust: &ownership::receipt::epoch::Trust,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        self.check_provisioned_claim_views(trust, now, None)
    }

    pub(super) fn check_provisioned_claim_views(
        &self,
        trust: &ownership::receipt::epoch::Trust,
        now: pulsebeam_runtime::time::Instant,
        candidate: Option<ConnectionId>,
    ) -> bool {
        trust.claim_views_ready(now, |node, incarnation, revision| {
            let fresh = self
                .observations
                .has_fresh_view(node, incarnation, revision, now);
            if let Some(candidate) = candidate {
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "peer_view", %candidate, peer = %node, incarnation = incarnation.get(),
                    revision = revision.get(), fresh);
            }
            fresh
        })
    }

    pub(super) fn receipt_ready(&self) -> bool {
        self.receipt_trust
            .as_ref()
            .is_some_and(ownership::receipt::Authority::ready)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.observations
            .deadline()
            .into_iter()
            .chain(self.selections.deadline())
            .chain(
                self.provisioned_peers
                    .iter()
                    .map(peer_ownership::provisioned::Peer::deadline),
            )
            .min()
    }

    pub(super) fn poll_transport(
        peers: &mut [peer_ownership::provisioned::Peer],
        trusted: bool,
        io: &mut PeerIo,
        now: Instant,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<()> {
        io.poll_feedback(cx);
        let links = &mut io.links;
        if links
            .as_mut()
            .is_some_and(|links| links.poll_ready(cx).is_ready())
            || peers.iter_mut().any(|peer| {
                peer.poll_control(cx).is_ready()
                    || (trusted
                        && links
                            .as_mut()
                            .is_some_and(|links| peer.poll_target_samples(links, now, cx)))
            })
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    #[cfg(feature = "sim")]
    pub(crate) fn set_sim_ownership_peer(&mut self, peer: ownership::sim::SimOwnershipPeer) {
        self.receipt_trust = Some(ownership::receipt::Authority::Local(peer.trust()));
    }
}

/// The authenticated route carrying catalog work. A routed owner is never
/// replaced by a gateway's declaration or by an unavailable boot.
enum CatalogRoute<'a> {
    Routed(&'a regional_routing::Routing, Member),
    Direct(
        &'a peer_ownership::provisioned::Peer,
        DeclarationId,
        Finalized,
    ),
}

impl<'a> CatalogRoute<'a> {
    fn peer(&self) -> CatalogPeer {
        match self {
            Self::Routed(_, member) => (member.node, member.generation),
            Self::Direct(peer, ..) => peer.catalog_responder(),
        }
    }

    fn declaration(&self) -> (DeclarationId, bool) {
        match self {
            Self::Routed(..) => (regional_routing::ROUTED, true),
            Self::Direct(_, id, cut) => (*id, cut.present),
        }
    }

    fn observation(
        self,
        scope: ReadScope,
        now: Instant,
        demand: impl FnOnce(CatalogPeer) -> Option<client::Demand>,
    ) -> Option<Observation<'a>> {
        let peer = self.peer();
        let (declaration, present) = self.declaration();
        if let Self::Direct(_, _, cut) = &self
            && !present
        {
            return Some(Observation::Empty {
                peer,
                scope,
                stream: declaration.stream,
                interest: declaration.interest,
                changed_at: declaration.changed_at,
                fresh_until: cut.fresh_until,
            });
        }
        let order = client::Order {
            demand: demand(peer)?,
            declaration,
        };
        let (view, route_until) = match self {
            Self::Routed(routing, member) => (routing.window(member, order, now)?, None),
            Self::Direct(peer, _, cut) => (peer.catalog_window(order, now)?, Some(cut.fresh_until)),
        };
        let fresh_until =
            route_until.map_or(view.fresh_until(), |until| until.min(view.fresh_until()));
        Some(Observation::Ready(Reply {
            peer,
            declaration,
            fresh_until,
            view,
        }))
    }
}

impl PeerNetwork {
    pub(super) fn catalog_coverage_members(&self) -> Vec<CatalogPeer> {
        if let Some(routing) = &self.regional_routing {
            routing
                .catalog_coverage_members()
                .map(|member| (member.node, member.generation))
                .collect()
        } else {
            self.provisioned_peers
                .iter()
                .take(MAX_CATALOG_MEMBERS + 1)
                .map(peer_ownership::provisioned::Peer::catalog_responder)
                .collect()
        }
    }

    fn catalog_routes(
        &self,
        room: ProjectRoomKey,
        now: Instant,
    ) -> impl Iterator<Item = CatalogRoute<'_>> {
        let direct_limit = if self.regional_routing.is_none() {
            MAX_CATALOG_MEMBERS
        } else {
            0
        };
        self.regional_routing
            .iter()
            .flat_map(|routing| {
                routing
                    .catalog_members()
                    .map(move |member| CatalogRoute::Routed(routing, member))
            })
            .chain(
                self.provisioned_peers
                    .iter()
                    .take(direct_limit)
                    .filter_map(move |peer| {
                        let (id, cut) = peer.catalog_declaration(room, now)?;
                        Some(CatalogRoute::Direct(peer, id, cut))
                    }),
            )
    }

    pub(super) fn catalog_observations(
        &self,
        scope: ReadScope,
        now: Instant,
        mut demand: impl FnMut(CatalogPeer) -> Option<client::Demand>,
    ) -> Vec<Observation<'_>> {
        self.catalog_routes(scope.room, now)
            .filter_map(|route| route.observation(scope, now, &mut demand))
            .collect()
    }

    pub(super) fn catalog_declarations_match(
        &self,
        prior: &CatalogCut<owner::Revision>,
        room: ProjectRoomKey,
        now: Instant,
    ) -> bool {
        let live: std::collections::BTreeMap<_, _> = self
            .catalog_routes(room, now)
            .map(|route| (route.peer(), route.declaration()))
            .collect();
        prior.declarations_match(&self.catalog_coverage_members(), |peer| {
            live.get(&peer).copied()
        })
    }
}

pub(crate) struct FabricRuntime {
    network: PeerNetwork,
    io: PeerIo,
}

pub(super) enum PeerTurn<'turn, 'fabric> {
    Edge(&'turn mut ControllerActor<'fabric>),
    Transit(&'turn mut FabricRuntime),
}

impl<'fabric> PeerTurn<'_, 'fabric> {
    pub(super) fn network(&self) -> &PeerNetwork {
        match self {
            Self::Edge(edge) => edge.network,
            Self::Transit(transit) => &transit.network,
        }
    }

    pub(super) fn io(&self) -> &PeerIo {
        match self {
            Self::Edge(edge) => edge.peer,
            Self::Transit(transit) => &transit.io,
        }
    }

    pub(super) fn parts(&mut self) -> (&mut PeerNetwork, &mut PeerIo) {
        match self {
            Self::Edge(edge) => (edge.network, edge.peer),
            Self::Transit(transit) => (&mut transit.network, &mut transit.io),
        }
    }

    pub(super) fn edge_ref(&self) -> Option<&ControllerActor<'fabric>> {
        match self {
            Self::Edge(edge) => Some(edge),
            Self::Transit(_) => None,
        }
    }

    pub(super) fn edge(&mut self) -> Option<&mut ControllerActor<'fabric>> {
        match self {
            Self::Edge(edge) => Some(edge),
            Self::Transit(_) => None,
        }
    }

    pub(super) fn drive_wan_target_demands(
        &mut self,
        network: NetworkId,
        lane: &PeerControl,
        epoch: Instant,
        now: Instant,
    ) {
        if lane.is_ready() {
            self.parts()
                .1
                .drive_wan_target_demands(network, now, |ack, update| {
                    target_demand::Demand::advertise(
                        lane,
                        epoch,
                        ack.window.ssrc(),
                        ack.incarnation,
                        update,
                    )
                    .is_some()
                });
        }
    }
}

impl PeerNetwork {
    pub(super) fn handle_fabric_event(
        &mut self,
        io: &PeerIo,
        (shard, event): ShardEventMessage,
        alternate: Option<crate::route::fabric::network_repair::MediaInterest>,
    ) {
        match event {
            ShardEvent::NetworkMediaRefresh(interest) => {
                if interest.parent.destination.shard() != shard {
                    return;
                }
                let now = pulsebeam_runtime::time::Instant::now();
                if let Some(peer) = self
                    .provisioned_peers
                    .iter()
                    .find(|peer| peer.matches_network(interest.parent.ingress.association))
                {
                    peer.request_media_refresh(*interest, now);
                } else if let Some(routing) = &self.regional_routing {
                    routing.request_border_media_refresh(*interest, now);
                }
            }
            ShardEvent::NetworkMediaRepair(interest) => {
                if interest.parent.destination.shard() != shard {
                    return;
                }
                let now = Instant::now();
                for request in alternate.into_iter().chain([*interest]) {
                    if let Some(peer) = self
                        .provisioned_peers
                        .iter_mut()
                        .find(|peer| peer.matches_network(request.parent.ingress.association))
                        && peer.request_media_repair(request, now)
                    {
                        break;
                    }
                }
            }
            ShardEvent::NetworkDataRepair(event) => {
                use crate::route::fabric::network_repair::InterestEvent;
                let network = match &*event {
                    InterestEvent::Request(interest) | InterestEvent::Cancel(interest) => {
                        interest.parent.ingress.association
                    }
                };
                let Some(peer) = self
                    .provisioned_peers
                    .iter_mut()
                    .find(|peer| peer.matches_network(network))
                else {
                    return;
                };
                let now = pulsebeam_runtime::time::Instant::now();
                match *event {
                    InterestEvent::Request(interest)
                        if interest.parent.destination.shard() == shard
                            && io.links.as_ref().is_some_and(|links| {
                                links.allows_wan_repair_interest(interest, now)
                            }) =>
                    {
                        peer.request_repair(interest, now);
                    }
                    InterestEvent::Cancel(interest)
                        if interest.parent.destination.shard() == shard =>
                    {
                        peer.cancel_repair(interest, now);
                    }
                    _ => {}
                }
            }
            ShardEvent::PublisherDataExpectation(expectation) => {
                let now = pulsebeam_runtime::time::Instant::now();
                if let Some(peer) = self
                    .provisioned_peers
                    .iter()
                    .find(|peer| peer.matches_network(expectation.route.next.peer))
                    && peer.allows_wan_data_expectation(&expectation, now)
                {
                    peer.send_publisher_data_expectation(expectation, now);
                }
            }
            _ => {}
        }
    }
}

impl PeerTurn<'_, '_> {
    pub(super) fn advance(&mut self, now: Instant) {
        if let Some(edge) = self.edge() {
            edge.expire_peer_sources(now);
        } else {
            let _ = self.parts().0.expire_observations(now);
        }
        self.drive_regional_boots(now);
        self.drive_provisioned_peers(now);
    }

    pub(super) fn process_transport_command(
        &mut self,
        command: ControllerCommand,
    ) -> Result<(), ControllerCommand> {
        match command {
            ControllerCommand::InspectMediaProtection { reply, .. }
            | ControllerCommand::DrainMediaRelay { reply, .. }
                if matches!(self, Self::Transit(_)) =>
            {
                let _ = reply.send(false);
            }
            other => return Err(other),
        }
        Ok(())
    }
}

impl FabricRuntime {
    pub(crate) fn new(network: PeerNetwork, io: PeerIo) -> Self {
        Self { network, io }
    }

    pub(super) fn parts(&mut self) -> (&mut PeerNetwork, &mut PeerIo) {
        (&mut self.network, &mut self.io)
    }

    pub(crate) async fn run_edge(
        mut edge: ControllerActor<'_>,
        command_rx: mailbox::Receiver<ControllerCommand>,
        shard_event_rx: &mut mailbox::Receiver<ShardEventMessage>,
        shutdown: CancellationToken,
    ) {
        let mut poll_interval = time::interval(SHARD_LOAD_POLL_INTERVAL);
        poll_interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        describe_controller_metrics();
        let mut commands = Some(command_rx);

        loop {
            if shutdown.is_cancelled() {
                if let Some(commands) = commands.take() {
                    reject_commands(commands).await;
                    edge.begin_shutdown().await;
                }
                if edge.shutdown_drained() {
                    return;
                }
                // Busy receipt lanes must not starve workers or the node's deadline.
                pulsebeam_runtime::task::yield_now().await;
            }
            let authorization_deadline = edge
                .authorization_expiries
                .first()
                .map(|work| work.deadline)
                .into_iter()
                .chain(edge.native_deadlines.first().map(|(deadline, _)| *deadline))
                .chain(edge.network.deadline())
                .chain(edge.quic_placements.deadline())
                .min();
            let maintenance_due = if edge.has_ready_egress() {
                false
            } else {
                let trusted = edge.network.receipt_ready();
                pulsebeam_runtime::select! {
                    biased;
                    _ = shutdown.cancelled(), if commands.is_some() => continue,
                    _ = time::sleep_until(
                        authorization_deadline.unwrap_or_else(time::Instant::now)
                    ), if authorization_deadline.is_some() => false,
                    true = shard_event_rx.readable() => false,
                    true = async {
                        match &mut edge.native_ready {
                            Some(lane) => lane.rx.readable().await,
                            None => false,
                        }
                    } => false,
                    (endpoint, target, applied) = poll_fn(|cx| {
                        edge.retiring_transports.next_local_cutoff(Some(cx)).map_or(Poll::Pending, Poll::Ready)
                    }) => {
                        edge.observe_local_transport_cutoff(endpoint, target, applied);
                        false
                    },
                    () = poll_fn(|cx| {
                        if edge.rtc_settlements.values_mut().any(|receipt| std::pin::Pin::new(receipt).poll(cx).is_ready()) {
                            Poll::Ready(())
                        } else {
                            ControllerActor::poll_materializations(&mut edge.materializations, cx)
                        }
                    }) => false,
                    () = poll_fn(|cx| PeerNetwork::poll_transport(
                        &mut edge.network.provisioned_peers, trusted, edge.peer, Instant::now(), cx,
                    )) => false,
                    Some(bytes) = edge.deletion_rx.recv() => {
                        edge.release_deletion(bytes);
                        false
                    },
                    result = edge.network.publisher_handoffs.wait_for_write() => {
                        edge.network.publisher_handoffs.complete_write(result);
                        false
                    },
                    Some(result) = edge.renewal_rx.recv() => {
                        edge.finish_renewal(result);
                        false
                    },
                    _ = poll_interval.tick() => true,
                    true = async {
                        match &mut commands {
                            Some(lane) => lane.readable().await,
                            None => false,
                        }
                    } => false,
                }
            };

            #[cfg(feature = "sim")]
            if commands.is_some() {
                pulsebeam_runtime::select! {
                    biased;
                    _ = shutdown.cancelled() => continue,
                    _ = crate::sim_metrics::wait_controller_stall() => {},
                }
            }
            if commands.is_some() && shutdown.is_cancelled() {
                continue;
            }

            edge.tick(commands.as_mut(), shard_event_rx, maintenance_due);
            poll_fn(|cx| {
                edge.peer.poll_feedback(cx);
                Poll::Ready(())
            })
            .await;
        }
    }

    pub(crate) async fn run(
        mut self,
        mut command_rx: mailbox::Receiver<ControllerCommand>,
        shard_event_rx: &mut mailbox::Receiver<ShardEventMessage>,
        shutdown: CancellationToken,
    ) {
        let mut interval = time::interval(SHARD_LOAD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut ready = false;
        while !shutdown.is_cancelled() {
            if !ready {
                let trusted = self.network.receipt_ready();
                let deadline = self.network.deadline();
                pulsebeam_runtime::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {},
                    true = shard_event_rx.readable() => {},
                    () = poll_fn(|cx| PeerNetwork::poll_transport(
                        &mut self.network.provisioned_peers, trusted, &mut self.io, Instant::now(), cx,
                    )) => {},
                    result = self.network.publisher_handoffs.wait_for_write() => {
                        self.network.publisher_handoffs.complete_write(result);
                    },
                    _ = interval.tick() => {},
                    true = command_rx.readable() => {},
                }
            }
            let now = Instant::now();
            PeerTurn::Transit(&mut self).advance(now);
            self.io.reap_links();
            for _ in 0..SHARD_EVENT_BUDGET {
                let Ok(event) = shard_event_rx.try_recv() else {
                    break;
                };
                self.network.handle_fabric_event(&self.io, event, None);
            }
            for _ in 0..API_COMMAND_BUDGET {
                let Ok(command) = command_rx.try_recv() else {
                    break;
                };
                let _ = PeerTurn::Transit(&mut self).process_transport_command(command);
            }
            self.io.publish_staged();
            ready = self.io.flush_update_backlogs(SHARD_UPDATE_EGRESS_BUDGET).1;
            poll_fn(|cx| {
                self.io.poll_feedback(cx);
                Poll::Ready(())
            })
            .await;
        }
        reject_commands(command_rx).await;
    }
}

async fn reject_commands(mut commands: mailbox::Receiver<ControllerCommand>) {
    commands.close();
    // Receiver drop closes the lane but does not drop queued replies while
    // producers still own the queue. Include sends already racing with close.
    while commands.recv().await.is_some() {}
}
