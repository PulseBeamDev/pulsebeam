use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use pulsebeam_core::identity::NodeId;
use pulsebeam_link::{BindingId, Destination, LinkControl, NetworkId, PortId};
use pulsebeam_runtime::sync::oneshot;
use pulsebeam_runtime::time::Instant;

use crate::link::ReceiveKind;
use crate::route::fabric::local::Emission;
use crate::route::{NodeRouteAddress, RouteId};
use crate::shard::worker::ShardFrame;
use crate::shard_update::{
    CompiledRoute, InstalledLinkRoute, LinkRouteAttempt, LinkRouteSpec, NetworkReverseChange,
    NetworkReverseUpdate, ShardUpdateOp, ShardUpdateWriter,
};
pub(super) mod wan;

use crate::{
    entity::{ProjectRoomKey, PublicationKey},
    id::ShardId,
    log::{RelayEvidence, RelayNode},
};

struct SendBranch {
    binding: BindingId,
    peer: pulsebeam_link::NetworkId,
    owner: NodeRouteAddress,
    publication: PublicationKey,
    route: CompiledRoute,
}

impl SendBranch {
    fn withdrawal(&self) -> (ShardId, NetworkReverseUpdate) {
        (
            self.owner.shard(),
            NetworkReverseUpdate {
                publication: self.publication,
                change: NetworkReverseChange::Withdraw(self.route.clone()),
            },
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RouteScope {
    pub(super) room: ProjectRoomKey,
    pub(super) ingress: Option<NetworkId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Endpoint {
    pub shard: ShardId,
    pub room: ProjectRoomKey,
    pub publication: PublicationKey,
    pub role: EndpointRole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum EndpointRole {
    Ingress(NetworkId),
    Feedback,
}

#[derive(Clone, Copy)]
pub(super) enum EndpointChange {
    Install(Endpoint),
    Withdraw(Endpoint),
}

impl EndpointChange {
    pub(super) fn shard(self) -> ShardId {
        match self {
            Self::Install(endpoint) | Self::Withdraw(endpoint) => endpoint.shard,
        }
    }
}

struct PendingFeedback {
    publication: PublicationKey,
    consumers: BTreeSet<ShardId>,
}

struct PendingInstallation {
    action: ReceiveAction,
    receipt: oneshot::Receiver<InstalledLinkRoute>,
    outcome: InstallationOutcome,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallationOutcome {
    Pending,
    Rejected,
    Installed(NodeRouteAddress),
}

impl PendingInstallation {
    fn check(&self, receipt: Option<InstalledLinkRoute>) -> InstallationOutcome {
        match receipt {
            Some(receipt)
                if receipt.target == self.action.route
                    && receipt.address.shard() == receipt.target.attempt.shard =>
            {
                InstallationOutcome::Installed(receipt.address)
            }
            _ => InstallationOutcome::Rejected,
        }
    }
}

#[derive(Clone, Copy)]
struct ReceiveAction {
    route: LinkRouteSpec,
    scope: Option<RouteScope>,
}

pub(super) struct LiveReceiveSpec {
    pub peer: NetworkId,
    pub room: ProjectRoomKey,
    pub publication: PublicationKey,
    pub incarnation: std::num::NonZeroU64,
    pub sequence_anchor: u64,
    pub emission: Emission,
}

type IngressRoutes =
    HashMap<NetworkId, HashMap<(ProjectRoomKey, PublicationKey), BTreeSet<NodeRouteAddress>>>;

struct ReceiveBranch {
    peer: NetworkId,
    addresses: Vec<NodeRouteAddress>,
    live: usize,
    evidence: Option<RelayEvidence>,
}

impl ReceiveBranch {
    fn record(&self, event: &'static str, destinations: usize) {
        if let Some(evidence) = self.evidence {
            evidence.record(event, destinations);
        }
    }
}

enum Retirement {
    Binding(BindingId),
    ReceivePort(BindingId, PortId),
}

impl Retirement {
    fn binding(&self) -> Option<BindingId> {
        match *self {
            Self::Binding(binding) | Self::ReceivePort(binding, _) => Some(binding),
        }
    }
}

enum RetirementReceipt {
    Bindings(oneshot::Receiver<()>),
    Route(LinkRouteAttempt, oneshot::Receiver<LinkRouteAttempt>),
}

impl RetirementReceipt {
    fn poll(&mut self, cx: Option<&mut Context<'_>>) -> Poll<bool> {
        fn received<T>(
            rx: &mut oneshot::Receiver<T>,
            cx: Option<&mut Context<'_>>,
        ) -> Poll<Option<T>> {
            match cx {
                Some(cx) => Pin::new(rx).poll(cx).map(Result::ok),
                None => match rx.try_recv() {
                    Ok(receipt) => Poll::Ready(Some(receipt)),
                    Err(oneshot::error::TryRecvError::Closed) => Poll::Ready(None),
                    Err(oneshot::error::TryRecvError::Empty) => Poll::Pending,
                },
            }
        }
        match self {
            Self::Bindings(rx) => received(rx, cx).map(|ack| ack.is_some()),
            Self::Route(target, rx) => received(rx, cx).map(|address| address == Some(*target)),
        }
    }
}

struct PendingRetirement {
    actions: Vec<Retirement>,
    receipt: RetirementReceipt,
    confirmed: Option<bool>,
}

impl PendingRetirement {
    fn new(actions: Vec<Retirement>, receipt: RetirementReceipt) -> Self {
        Self {
            actions,
            receipt,
            confirmed: None,
        }
    }

    fn confirm(&mut self, cx: Option<&mut Context<'_>>) -> bool {
        if self.confirmed.is_none()
            && let Poll::Ready(result) = self.receipt.poll(cx)
        {
            self.confirmed = Some(result);
        }
        self.confirmed == Some(true)
    }
}

pub(super) struct Links {
    control: LinkControl<ShardFrame>,
    host: Option<pulsebeam_queue::Sender<crate::link::host::Command>>,
    wan: HashMap<NetworkId, wan::WanPeer>,
    peers: HashMap<NetworkId, std::net::SocketAddr>,
    peer_ids: HashMap<NetworkId, NodeId>,
    node: Option<RelayNode>,
    ports: Vec<PortId>,
    clock_origin: Instant,
    endpoints: HashMap<Endpoint, LinkRouteAttempt>,
    last_attempt: u64,
    feedback_pending: HashMap<LinkRouteAttempt, PendingFeedback>,
    routes: HashMap<NodeRouteAddress, (BindingId, CompiledRoute)>,
    feedback_routes: HashMap<(ShardId, PublicationKey), NodeRouteAddress>,
    ingress_routes: IngressRoutes,
    sends: Vec<SendBranch>,
    addresses: HashMap<LinkRouteAttempt, NodeRouteAddress>,
    route_actions: HashMap<NodeRouteAddress, ReceiveAction>,
    installations: HashMap<LinkRouteAttempt, PendingInstallation>,
    receives: HashMap<BindingId, ReceiveBranch>,
    retirements: Vec<PendingRetirement>,
}

impl Links {
    pub(super) fn new(
        control: LinkControl<ShardFrame>,
        ports: Vec<PortId>,
        clock_origin: Instant,
    ) -> Self {
        Self {
            control,
            host: None,
            wan: HashMap::new(),
            peers: HashMap::new(),
            peer_ids: HashMap::new(),
            node: None,
            ports,
            clock_origin,
            endpoints: HashMap::new(),
            last_attempt: 0,
            feedback_pending: HashMap::new(),
            routes: HashMap::new(),
            feedback_routes: HashMap::new(),
            ingress_routes: IngressRoutes::new(),
            sends: Vec::new(),
            addresses: HashMap::new(),
            route_actions: HashMap::new(),
            installations: HashMap::new(),
            receives: HashMap::new(),
            retirements: Vec::new(),
        }
    }

    pub(super) fn set_host(&mut self, host: pulsebeam_queue::Sender<crate::link::host::Command>) {
        self.host = Some(host);
    }

    pub(super) fn set_node(&mut self, node: RelayNode) {
        self.node = Some(node);
    }

    pub(super) fn identify_peer(&mut self, link: NetworkId, node: NodeId) {
        self.peer_ids.insert(link, node);
    }

    pub(super) fn inspect(
        &self,
        reply: oneshot::Sender<Result<crate::link::HostHealth, pulsebeam_link::LinkError>>,
    ) {
        let Some(host) = &self.host else {
            let _ = reply.send(Err(pulsebeam_link::LinkError::Closed));
            return;
        };
        if let Err(error) = host.try_send(crate::link::host::Command::Inspect(reply)) {
            let (failure, command) = match error {
                pulsebeam_queue::TrySendError::Full(command) => {
                    (pulsebeam_link::LinkError::Capacity, command)
                }
                pulsebeam_queue::TrySendError::Closed(command) => {
                    (pulsebeam_link::LinkError::Closed, command)
                }
            };
            if let crate::link::host::Command::Inspect(reply) = command {
                let _ = reply.send(Err(failure));
            }
        }
    }

    pub(super) fn open_peer(
        &mut self,
        peer: impl Into<pulsebeam_link::PeerConfig>,
    ) -> Result<pulsebeam_link::NetworkId, pulsebeam_link::LinkError> {
        let peer = peer.into();
        if matches!(peer, pulsebeam_link::PeerConfig::Fabric(_)) {
            return Err(pulsebeam_link::LinkError::UnsupportedProfile);
        }
        self.open_association(peer, None, |control, peer| {
            control
                .open_network(peer, crate::link::ReverseCodec)
                .map(|id| (id, ()))
        })
        .map(|(id, ())| id)
    }

    fn open_association<T>(
        &mut self,
        peer: pulsebeam_link::PeerConfig,
        peer_node: Option<NodeId>,
        open: impl FnOnce(
            &mut LinkControl<ShardFrame>,
            pulsebeam_link::PeerConfig,
        ) -> Result<(NetworkId, T), pulsebeam_link::LinkError>,
    ) -> Result<(NetworkId, T), pulsebeam_link::LinkError> {
        let host = self
            .host
            .as_ref()
            .ok_or(pulsebeam_link::LinkError::Closed)?;
        if self
            .peers
            .values()
            .any(|endpoint| *endpoint == peer.endpoint())
        {
            return Err(pulsebeam_link::LinkError::AlreadyOpen);
        }
        if self.peers.len() >= crate::link::host::PEERS {
            return Err(pulsebeam_link::LinkError::Capacity);
        }
        let endpoint = peer.endpoint();
        let (id, lane) = open(&mut self.control, peer)?;
        let Some(driver) = self.control.take_network_driver(id) else {
            self.control.close_network(id);
            return Err(pulsebeam_link::LinkError::Closed);
        };
        if host
            .try_send(crate::link::host::Command::Install(Box::new(
                crate::link::host::Install {
                    id,
                    endpoint,
                    driver,
                    node: self.node,
                    peer_node,
                },
            )))
            .is_err()
        {
            self.control.close_network(id);
            return Err(pulsebeam_link::LinkError::Capacity);
        }
        self.peers.insert(id, endpoint);
        Ok((id, lane))
    }

    pub(super) fn clock_origin(&self) -> Instant {
        self.clock_origin
    }

    pub(super) fn close_peer(
        &mut self,
        peer: pulsebeam_link::NetworkId,
    ) -> Vec<(ShardId, NetworkReverseUpdate)> {
        self.control.close_network(peer);
        if let Some(wan) = self.wan.remove(&peer) {
            wan.retire(&mut self.control);
        }
        self.peers.remove(&peer);
        self.peer_ids.remove(&peer);
        self.receives.retain(|_, branch| {
            if branch.peer != peer {
                return true;
            }
            branch.record("relay_removed", 0);
            false
        });
        let mut updates = Vec::new();
        self.sends.retain(|branch| {
            if branch.peer != peer {
                return true;
            }
            updates.push(branch.withdrawal());
            false
        });
        updates
    }

    pub(super) fn bind_reverse(
        &mut self,
        shard: ShardId,
        track: PublicationKey,
        peer: pulsebeam_link::NetworkId,
        address: pulsebeam_link::NodeRouteKey,
    ) -> Result<(BindingId, NetworkReverseUpdate), pulsebeam_link::BindError> {
        self.reap();
        if !self.peers.contains_key(&peer) {
            return Err(pulsebeam_link::BindError::Closed);
        }
        let &owner = self
            .feedback_routes
            .get(&(shard, track))
            .filter(|address| self.route_actions.contains_key(address))
            .ok_or(pulsebeam_link::BindError::Closed)?;
        if self.sends.iter().any(|branch| branch.owner == owner) {
            return Err(pulsebeam_link::BindError::Capacity);
        }
        let (binding, tx) = self
            .control
            .bind_send(Destination::Network { peer, address })?;
        let route = CompiledRoute {
            // The remote Link receiver supplies its own destination DeliveryTag.
            address: NodeRouteAddress::new(RouteId::from_raw(0), 0),
            tx,
            clock_origin: self.clock_origin,
        };
        self.sends.push(SendBranch {
            binding,
            peer,
            owner,
            publication: track,
            route: route.clone(),
        });
        Ok((
            binding,
            NetworkReverseUpdate {
                publication: track,
                change: NetworkReverseChange::Install(route),
            },
        ))
    }

    pub(super) fn remove_send(
        &mut self,
        binding: BindingId,
    ) -> Option<(ShardId, NetworkReverseUpdate)> {
        let index = self
            .sends
            .iter()
            .position(|branch| branch.binding == binding)?;
        let branch = self.sends.remove(index);
        Some(branch.withdrawal())
    }

    pub(super) fn retire_bindings_after(
        &mut self,
        bindings: Vec<BindingId>,
        ack: oneshot::Receiver<()>,
    ) {
        if !bindings.is_empty() {
            self.retirements.push(PendingRetirement::new(
                bindings.into_iter().map(Retirement::Binding).collect(),
                RetirementReceipt::Bindings(ack),
            ));
        }
    }

    pub(super) fn accepts_ownership(&self, peer: NetworkId) -> bool {
        self.peers.contains_key(&peer)
            || self
                .wan
                .get(&peer)
                .is_some_and(|wan| wan.carriage == wan::Carriage::Ownership)
    }

    pub(super) fn has_wan_ingress(
        &self,
        canonical: NetworkId,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> bool {
        Self::wan_ingress_routes(&self.ingress_routes, canonical, room, publication).is_some()
    }

    fn wan_ingress_routes(
        routes: &IngressRoutes,
        canonical: NetworkId,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Option<&BTreeSet<NodeRouteAddress>> {
        let peer = routes.get(&canonical)?;
        if peer.len() > super::controller::peer_ownership::relay::LIMIT {
            return None;
        }
        peer.get(&(room, publication)).filter(|destinations| {
            !destinations.is_empty()
                && destinations.len() <= crate::route::fabric::local::MAX_BRANCHES
        })
    }

    pub(super) fn destinations(
        &mut self,
        track: PublicationKey,
        ingress_peer: Option<pulsebeam_link::NetworkId>,
    ) -> Vec<crate::link::ReceiveDestination> {
        self.reap();
        let mut destinations: Vec<_> = self
            .route_actions
            .iter()
            .filter_map(|(address, action)| {
                if action.route.publication != track
                    || action.scope.and_then(|scope| scope.ingress) != ingress_peer
                {
                    return None;
                }
                Some(crate::link::ReceiveDestination {
                    address: *address,
                    kind: action.route.kind,
                })
            })
            .collect();
        destinations.sort_by_key(|destination| {
            (destination.address.route.get(), destination.address.epoch)
        });
        destinations
    }

    pub(super) fn stage_endpoint_change(
        &mut self,
        change: EndpointChange,
        generation: u64,
        writer: &mut ShardUpdateWriter,
    ) {
        match change {
            EndpointChange::Install(endpoint) => {
                self.register_endpoint(endpoint, |target| {
                    writer.stage_link_route_install(generation, target)
                });
            }
            EndpointChange::Withdraw(endpoint) => {
                self.withdraw_endpoint(endpoint, |attempt, bindings, reverse| {
                    if let Some(reverse) = reverse {
                        writer.stage(generation, ShardUpdateOp::UpdateNetworkReverse(reverse));
                    }
                    writer.stage_link_route_cutoff(generation, attempt, bindings)
                });
            }
        }
    }

    pub(super) fn register_endpoint(
        &mut self,
        endpoint: Endpoint,
        install: impl FnOnce(LinkRouteSpec) -> oneshot::Receiver<InstalledLinkRoute>,
    ) {
        if self.endpoints.contains_key(&endpoint) {
            return;
        }
        if self.ports.get(endpoint.shard.index()).is_none() {
            debug_assert!(false, "endpoint must target a Link port");
            return;
        }
        let (kind, ingress) = match endpoint.role {
            EndpointRole::Ingress(peer) => (ReceiveKind::Forward, Some(peer)),
            EndpointRole::Feedback => (ReceiveKind::Reverse, None),
        };
        self.last_attempt = self
            .last_attempt
            .checked_add(1)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("Link route attempt exhausted"));
        let attempt = LinkRouteAttempt {
            shard: endpoint.shard,
            serial: self.last_attempt,
        };
        let target = LinkRouteSpec {
            attempt,
            kind,
            publication: endpoint.publication,
        };
        self.endpoints.insert(endpoint, attempt);
        self.install_after(
            target,
            Some(RouteScope {
                room: endpoint.room,
                ingress,
            }),
            install(target),
        );
    }

    pub(super) fn stage_local_feedback(
        &mut self,
        endpoint: Endpoint,
        consumer: ShardId,
        generation: u64,
        writer: &mut ShardUpdateWriter,
    ) {
        let Some(&attempt) = self.endpoints.get(&endpoint) else {
            return;
        };
        if endpoint.role != EndpointRole::Feedback {
            return;
        }
        let publication = endpoint.publication;
        writer.stage(
            generation,
            ShardUpdateOp::ExpectLocalFeedback {
                publication,
                origin: attempt,
            },
        );
        if let Some(&address) = self.addresses.get(&attempt) {
            writer.stage(
                generation,
                ShardUpdateOp::InstallLocalFeedback {
                    publication,
                    origin: attempt,
                    route: self.compile(address),
                },
            );
        } else if self.installations.contains_key(&attempt) {
            self.feedback_pending
                .entry(attempt)
                .or_insert_with(|| PendingFeedback {
                    publication,
                    consumers: BTreeSet::new(),
                })
                .consumers
                .insert(consumer);
        }
    }

    pub(super) fn take_ready_feedback(&mut self) -> Vec<(ShardId, ShardUpdateOp)> {
        let mut ready = Vec::new();
        self.feedback_pending.retain(|attempt, pending| {
            if let Some(&address) = self.addresses.get(attempt) {
                ready.push((
                    address,
                    pending.publication,
                    *attempt,
                    std::mem::take(&mut pending.consumers),
                ));
                false
            } else {
                self.installations.contains_key(attempt)
            }
        });
        ready.sort_unstable_by_key(|(_, _, attempt, _)| attempt.serial);
        let mut updates = Vec::new();
        for (address, publication, origin, consumers) in ready {
            let route = self.compile(address);
            updates.extend(consumers.into_iter().map(|shard| {
                (
                    shard,
                    ShardUpdateOp::InstallLocalFeedback {
                        publication,
                        origin,
                        route: route.clone(),
                    },
                )
            }));
        }
        updates
    }

    fn withdraw_endpoint(
        &mut self,
        endpoint: Endpoint,
        stage: impl FnOnce(
            LinkRouteAttempt,
            Vec<pulsebeam_link::BindingCutoff>,
            Option<NetworkReverseUpdate>,
        ) -> oneshot::Receiver<LinkRouteAttempt>,
    ) {
        let Some(attempt) = self.endpoints.remove(&endpoint) else {
            return;
        };
        self.installations.remove(&attempt);
        self.feedback_pending.remove(&attempt);
        if let Some(address) = self.addresses.get(&attempt).copied() {
            self.retire_registration(address, |bindings, reverse| {
                RetirementReceipt::Route(attempt, stage(attempt, bindings, reverse))
            });
        } else {
            drop(stage(attempt, Vec::new(), None));
        }
    }

    fn install_after(
        &mut self,
        route: LinkRouteSpec,
        scope: Option<RouteScope>,
        receipt: oneshot::Receiver<InstalledLinkRoute>,
    ) {
        debug_assert!(
            !self.installations.contains_key(&route.attempt)
                && !self.addresses.contains_key(&route.attempt)
        );
        self.installations.insert(
            route.attempt,
            PendingInstallation {
                action: ReceiveAction { route, scope },
                receipt,
                outcome: InstallationOutcome::Pending,
            },
        );
    }

    pub(super) fn bind_receive(
        &mut self,
        peer: pulsebeam_link::NetworkId,
        addresses: Vec<NodeRouteAddress>,
    ) -> Result<crate::link::ReceiveRoute, pulsebeam_link::BindError> {
        self.reap();
        if !self.peers.contains_key(&peer) {
            return Err(pulsebeam_link::BindError::Closed);
        }
        if addresses.is_empty() || addresses.len() > self.ports.len() {
            return Err(pulsebeam_link::BindError::Capacity);
        }
        let mut destinations = Vec::with_capacity(addresses.len());
        let mut expected = None;
        for address in &addresses {
            let action = self
                .route_actions
                .get(address)
                .ok_or(pulsebeam_link::BindError::Closed)?;
            if action
                .scope
                .and_then(|scope| scope.ingress)
                .is_some_and(|origin| origin != peer)
            {
                return Err(pulsebeam_link::BindError::Closed);
            }
            if action.route.kind != ReceiveKind::Reverse {
                return Err(pulsebeam_link::BindError::Closed);
            }
            let identity = (action.route.publication, action.scope);
            if expected.is_some_and(|expected| expected != identity) {
                return Err(pulsebeam_link::BindError::Closed);
            }
            expected = Some(identity);
            let port = *self
                .ports
                .get(address.shard().index())
                .ok_or(pulsebeam_link::BindError::Closed)?;
            destinations.push((port, crate::link::delivery_tag(*address)));
        }
        let (binding, address) = self.control.bind_receive(peer, &destinations)?;
        let evidence = expected.and_then(|(publication, scope)| {
            Some(RelayEvidence {
                local: self.node?,
                peer: self.peer_ids.get(&peer).copied(),
                link: peer,
                label: address,
                project: scope?.room.project,
                publication,
                reverse: true,
            })
        });
        let branch = ReceiveBranch {
            peer,
            live: addresses.len(),
            addresses,
            evidence,
        };
        branch.record("relay_installed", branch.live);
        self.receives.insert(binding, branch);
        Ok(crate::link::ReceiveRoute { binding, address })
    }

    fn allows_live_scope(
        &self,
        peer: NetworkId,
        room: ProjectRoomKey,
        track: PublicationKey,
        address: NodeRouteAddress,
    ) -> bool {
        self.route_actions.get(&address).is_some_and(|action| {
            action.route.kind == ReceiveKind::Forward
                && action.route.publication == track
                && action.scope
                    == Some(RouteScope {
                        room,
                        ingress: Some(peer),
                    })
        })
    }

    pub(super) fn unbind_receive(&mut self, binding: BindingId) {
        let removed = self.receives.remove(&binding);
        let mut owned = removed.is_some();
        for retirement in &mut self.retirements {
            retirement.actions.retain(|pending| {
                if pending.binding() == Some(binding) {
                    owned = true;
                    false
                } else {
                    true
                }
            });
        }
        if owned {
            self.control.unbind(binding);
        }
        if let Some(branch) = removed {
            branch.record("relay_removed", 0);
        }
    }

    fn compile(&mut self, address: NodeRouteAddress) -> CompiledRoute {
        if let Some((_, route)) = self.routes.get(&address) {
            return route.clone();
        }
        let Some(&port) = self.ports.get(address.shard().index()) else {
            pulsebeam_runtime::fatal!("compiled route must name a provisioned Link port");
        };
        let (binding, tx) = self
            .control
            .bind_send(Destination::Local {
                port,
                tag: crate::link::delivery_tag(address),
            })
            .unwrap_or_else(|error| {
                pulsebeam_runtime::fatal!("Link route capacity exhausted: {error:?}")
            });
        let route = CompiledRoute {
            address,
            tx,
            clock_origin: self.clock_origin,
        };
        self.routes.insert(address, (binding, route.clone()));
        route
    }

    #[cfg(test)]
    fn contains(&self, attempt: LinkRouteAttempt) -> bool {
        self.addresses.contains_key(&attempt) || self.installations.contains_key(&attempt)
    }

    #[cfg(test)]
    fn retire_after(
        &mut self,
        address: NodeRouteAddress,
        stage: impl FnOnce(
            Vec<pulsebeam_link::BindingCutoff>,
            Option<NetworkReverseUpdate>,
        ) -> oneshot::Receiver<()>,
    ) {
        self.retire_registration(address, |bindings, reverse| {
            RetirementReceipt::Bindings(stage(bindings, reverse))
        });
    }

    fn retire_registration(
        &mut self,
        address: NodeRouteAddress,
        stage: impl FnOnce(
            Vec<pulsebeam_link::BindingCutoff>,
            Option<NetworkReverseUpdate>,
        ) -> RetirementReceipt,
    ) {
        if let Some(action) = self.route_actions.remove(&address) {
            let attempt = action.route.attempt;
            self.addresses.remove(&attempt);
            self.feedback_pending.remove(&attempt);
            let source = (address.shard(), action.route.publication);
            if self.feedback_routes.get(&source) == Some(&address) {
                self.feedback_routes.remove(&source);
            }
            if let (
                ReceiveKind::Forward,
                Some(RouteScope {
                    room,
                    ingress: Some(peer),
                }),
            ) = (action.route.kind, action.scope)
                && let std::collections::hash_map::Entry::Occupied(mut routes) =
                    self.ingress_routes.entry(peer)
            {
                if let std::collections::hash_map::Entry::Occupied(mut ingress) =
                    routes.get_mut().entry((room, action.route.publication))
                {
                    ingress.get_mut().remove(&address);
                    if ingress.get().is_empty() {
                        ingress.remove();
                    }
                }
                if routes.get().is_empty() {
                    routes.remove();
                }
            }
        }
        let mut retirements = Vec::new();
        let withdrawn = self
            .sends
            .iter()
            .position(|branch| branch.owner == address)
            .map(|index| {
                let branch = self.sends.remove(index);
                retirements.push(Retirement::Binding(branch.binding));
                branch.withdrawal().1
            });
        let local_cutoff = self.routes.remove(&address).and_then(|(binding, route)| {
            retirements.push(Retirement::Binding(binding));
            route.tx.local_cutoff()
        });
        if let Some(&port) = self.ports.get(address.shard().index()) {
            for (binding, branch) in &mut self.receives {
                if let Some(index) = branch
                    .addresses
                    .iter()
                    .position(|target| *target == address)
                {
                    branch.addresses.swap_remove(index);
                    retirements.push(Retirement::ReceivePort(*binding, port));
                }
            }
        }
        let bindings = retirements
            .iter()
            .filter_map(|action| match *action {
                Retirement::ReceivePort(binding, port) => {
                    self.control.receive_port_cutoff(binding, port)
                }
                Retirement::Binding(_) => None,
            })
            .chain(local_cutoff)
            .collect();
        let receipt = stage(bindings, withdrawn);
        if !retirements.is_empty() {
            self.retirements
                .push(PendingRetirement::new(retirements, receipt));
        }
    }

    pub(super) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut ready = self
            .feedback_pending
            .keys()
            .any(|attempt| self.addresses.contains_key(attempt));
        for pending in self.installations.values_mut() {
            if pending.outcome == InstallationOutcome::Pending
                && let Poll::Ready(result) = Pin::new(&mut pending.receipt).poll(cx)
            {
                pending.outcome = pending.check(result.ok());
            }
            ready |= pending.outcome != InstallationOutcome::Pending;
        }
        for retirement in &mut self.retirements {
            ready |= retirement.confirm(Some(cx));
        }
        if ready {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    pub(super) fn reap(&mut self) {
        let now = Instant::now();
        for wan in self.wan.values_mut() {
            wan.reap(&mut self.control, now);
        }
        self.installations.retain(|attempt, pending| {
            if pending.outcome == InstallationOutcome::Pending {
                pending.outcome = match pending.receipt.try_recv() {
                    Ok(receipt) => pending.check(Some(receipt)),
                    Err(oneshot::error::TryRecvError::Closed) => InstallationOutcome::Rejected,
                    Err(oneshot::error::TryRecvError::Empty) => InstallationOutcome::Pending,
                };
            }
            if let InstallationOutcome::Installed(address) = pending.outcome
                && let std::collections::hash_map::Entry::Vacant(entry) =
                    self.route_actions.entry(address)
            {
                let action = pending.action;
                entry.insert(action);
                self.addresses.insert(*attempt, address);
                self.feedback_routes
                    .insert((address.shard(), action.route.publication), address);
                if let (
                    ReceiveKind::Forward,
                    Some(RouteScope {
                        room,
                        ingress: Some(peer),
                    }),
                ) = (action.route.kind, action.scope)
                {
                    self.ingress_routes
                        .entry(peer)
                        .or_default()
                        .entry((room, action.route.publication))
                        .or_default()
                        .insert(address);
                }
            }
            pending.outcome == InstallationOutcome::Pending
        });
        self.retirements.retain_mut(|retirement| {
            let retired = retirement.confirm(None);
            if retired {
                for action in &retirement.actions {
                    match *action {
                        Retirement::Binding(binding) => self.control.unbind(binding),
                        Retirement::ReceivePort(binding, port) => {
                            self.control.unbind_receive_port(binding, port);
                            if let Some(branch) = self.receives.get_mut(&binding) {
                                branch.live = branch.live.checked_sub(1).unwrap_or_else(|| {
                                    pulsebeam_runtime::fatal!(
                                        "receive branch lost live placement accounting"
                                    )
                                });
                                if branch.live == 0 {
                                    branch.record("relay_removed", 0);
                                    self.receives.remove(&binding);
                                } else {
                                    branch.record("relay_changed", branch.live);
                                }
                            }
                        }
                    }
                }
            }
            !retired
        });
    }
}

#[cfg(all(test, feature = "sim"))]
#[path = "link_simulation.rs"]
mod simulation;

#[cfg(test)]
mod tests {
    use super::*;
    use pulsebeam_link::{LinkTime, SendErrorKind};

    #[test]
    fn network_provisioning_requires_a_host_and_rolls_back_full_host_admission() {
        use pulsebeam_link::{LinkError, NetworkClass, NetworkPeer, PeerRole, SecretCredential};
        let credential = SecretCredential::generate().unwrap();
        let peer = || NetworkPeer {
            endpoint: "127.0.0.1:17001".parse().unwrap(),
            expected_peer: credential.fingerprint(),
            credential: credential.clone(),
            role: PeerRole::Initiator,
            class: NetworkClass::Lan,
        };
        let mut control = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
        let (port, _rx) = control.create_port().unwrap();
        let (second_port, _second_rx) = control.create_port().unwrap();
        let mut links = Links::new(control, vec![port, second_port], Instant::now());
        assert_eq!(links.open_peer(peer()), Err(LinkError::Closed));
        let (sender, mut installs) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        links.set_host(sender);
        let obsolete = peer().with_fabric_path(pulsebeam_link::FabricPath {
            udp_payload_limit: 1200,
            additional_overhead: 0,
        });
        assert_eq!(
            links.open_peer(obsolete),
            Err(LinkError::UnsupportedProfile)
        );
        assert!(links.peers.is_empty());
        assert!(installs.try_recv().is_err());
        let first = links.open_peer(peer()).unwrap();
        assert_eq!(links.open_peer(peer()), Err(LinkError::AlreadyOpen));
        links.close_peer(first);
        // The closed driver's pending host command still occupies the one slot.
        assert_eq!(links.open_peer(peer()), Err(LinkError::Capacity));
        assert!(links.peers.is_empty());
        drop(installs.try_recv().unwrap());
        let replacement = links.open_peer(peer()).unwrap();
        assert_ne!(first, replacement);

        let address =
            NodeRouteAddress::new(crate::route::RouteId::new(crate::id::ShardId::new(0), 1), 1);
        assert_eq!(
            links.bind_receive(replacement, vec![address]),
            Err(pulsebeam_link::BindError::Closed)
        );
        let track = crate::entity::ConnectionId::from_bytes([5; 16])
            .fixture_publication(crate::entity::TrackKind::Video, "network-source");
        let target = LinkRouteSpec {
            attempt: LinkRouteAttempt {
                shard: address.shard(),
                serial: 1,
            },
            publication: track,
            kind: ReceiveKind::Reverse,
        };
        let (installed, wait) = oneshot::channel();
        links.install_after(target, None, wait);
        assert!(links.destinations(track, None).is_empty());
        assert_eq!(
            links.bind_receive(replacement, vec![address]),
            Err(pulsebeam_link::BindError::Closed)
        );
        installed
            .send(InstalledLinkRoute { target, address })
            .unwrap();
        let receive = links.bind_receive(replacement, vec![address]).unwrap();
        assert!(links.receives.contains_key(&receive.binding));
        let other_address =
            NodeRouteAddress::new(crate::route::RouteId::new(ShardId::new(1), 2), 1);
        let other_track = crate::entity::ConnectionId::from_bytes([5; 16])
            .fixture_publication(crate::entity::TrackKind::Video, "other-source");
        for (serial, publication, kind) in [
            (2, track, ReceiveKind::Forward),
            (3, other_track, ReceiveKind::Reverse),
        ] {
            let target = LinkRouteSpec {
                attempt: LinkRouteAttempt {
                    shard: other_address.shard(),
                    serial,
                },
                publication,
                kind,
            };
            let (ack, wait) = oneshot::channel();
            links.install_after(target, None, wait);
            ack.send(InstalledLinkRoute {
                target,
                address: other_address,
            })
            .unwrap();
            assert_eq!(
                links.bind_receive(replacement, vec![address, other_address]),
                Err(pulsebeam_link::BindError::Closed)
            );
            let (ack, wait) = oneshot::channel();
            links.retire_after(other_address, |_, _| wait);
            let _ = ack.send(());
            links.reap();
        }

        assert_eq!(
            links.destinations(track, None),
            vec![crate::link::ReceiveDestination {
                address,
                kind: crate::link::ReceiveKind::Reverse,
            }]
        );
        let shard = ShardId::new(0);

        let (reverse_binding, reverse) = links
            .bind_reverse(shard, track, replacement, receive.address)
            .unwrap();
        assert!(matches!(
            links.bind_reverse(shard, track, replacement, receive.address),
            Err(pulsebeam_link::BindError::Capacity)
        ));
        assert_eq!(reverse.publication, track);
        let NetworkReverseChange::Install(route) = reverse.change else {
            panic!("expected reverse installation")
        };
        let reverse_tx = route.tx.clone();
        let (owner, withdrawn) = links.remove_send(reverse_binding).unwrap();
        assert_eq!(owner, shard);
        assert_eq!(withdrawn.publication, track);
        assert!(matches!(withdrawn.change, NetworkReverseChange::Withdraw(held) if held == route));
        let (reverse_cutoff, wait) = oneshot::channel();
        links.retire_bindings_after(vec![reverse_binding], wait);
        reverse_cutoff.send(()).unwrap();
        links.reap();
        let reverse_frame = ShardFrame::Reverse {
            address,
            packet: crate::participant::reverse::ReversePacket::keyframe(
                None,
                crate::media::KeyframeRequestKind::Pli,
            ),
        };
        assert_eq!(
            reverse_tx
                .try_send(reverse_frame, LinkTime::from_nanos(u64::MAX))
                .unwrap_err()
                .kind,
            SendErrorKind::Stale
        );
        let (next_binding, next) = links
            .bind_reverse(shard, track, replacement, receive.address)
            .unwrap();
        let NetworkReverseChange::Install(route) = next.change else {
            panic!("expected reverse installation")
        };
        let tx = route.tx.clone();
        let (cleared, wait) = oneshot::channel();
        links.retire_after(address, |_, reverse| {
            let reverse = reverse.expect("the retiring registration owns the reverse binding");
            assert_eq!(reverse.publication, track);
            assert!(
                matches!(reverse.change, NetworkReverseChange::Withdraw(held) if held == route)
            );
            wait
        });
        assert!(links.retirements.iter().any(|retirement| {
            retirement
                .actions
                .iter()
                .any(|action| action.binding() == Some(next_binding))
                && retirement
                    .actions
                    .iter()
                    .any(|action| action.binding() == Some(receive.binding))
        }));
        assert!(matches!(
            links.bind_reverse(shard, track, replacement, receive.address),
            Err(pulsebeam_link::BindError::Closed)
        ));
        assert_eq!(
            links.bind_receive(replacement, vec![address]),
            Err(pulsebeam_link::BindError::Closed)
        );
        links.reap();
        let frame = || ShardFrame::Reverse {
            address,
            packet: crate::participant::reverse::ReversePacket::keyframe(
                None,
                crate::media::KeyframeRequestKind::Pli,
            ),
        };
        assert_eq!(
            tx.try_send(frame(), LinkTime::from_nanos(u64::MAX))
                .unwrap_err()
                .kind,
            SendErrorKind::NotReady
        );
        cleared.send(()).unwrap();
        links.reap();
        assert_eq!(
            tx.try_send(frame(), LinkTime::from_nanos(u64::MAX))
                .unwrap_err()
                .kind,
            SendErrorKind::Stale
        );
        assert!(matches!(
            links.bind_reverse(shard, track, replacement, receive.address),
            Err(pulsebeam_link::BindError::Closed)
        ));

        assert!(links.retirements.is_empty());
        assert!(links.destinations(track, None).is_empty());
        for receipt in [
            None,
            Some(InstalledLinkRoute {
                target: LinkRouteSpec {
                    publication: other_track,
                    ..target
                },
                address,
            }),
            Some(InstalledLinkRoute {
                target,
                address: other_address,
            }),
        ] {
            let (ack, wait) = oneshot::channel();
            links.install_after(target, None, wait);
            if let Some(receipt) = receipt {
                ack.send(receipt).unwrap();
            } else {
                drop(ack);
            }
            assert_eq!(
                links.bind_receive(replacement, vec![address]),
                Err(pulsebeam_link::BindError::Closed)
            );
            assert!(!links.route_actions.contains_key(&address));
        }
        links.close_peer(replacement);
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn link_quarantines_an_endpoint_slot_only_after_its_cutoff() {
        let mut control = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
        let (port, _frames) = control.create_port().unwrap();
        let mut links = Links::new(control, vec![port], Instant::now());
        let endpoint = |name| Endpoint {
            shard: ShardId::new(0),
            room: ProjectRoomKey::fixture(crate::entity::RoomId::new("room").unwrap()),
            publication: crate::entity::ConnectionId::from_bytes([5; 16])
                .fixture_publication(crate::entity::TrackKind::Video, name),
            role: EndpointRole::Feedback,
        };
        let shard = ShardId::new(0);
        let now = Instant::now();
        let (mut writer, updates) = crate::shard_update::new_shard_update(shard);
        let mut core = crate::shard::core::ShardCore::new(
            shard,
            4,
            1,
            crate::clock::WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
            updates,
        );
        let install =
            |links: &mut Links, writer: &mut ShardUpdateWriter, endpoint: Endpoint, generation| {
                writer.stage(
                    generation,
                    ShardUpdateOp::InsertTrackRuntime {
                        publication_id: endpoint.publication,
                        origin: None,
                    },
                );
                links.stage_endpoint_change(EndpointChange::Install(endpoint), generation, writer);
                assert_eq!(writer.publish(), Some(generation));
                let attempt = links.endpoints[&endpoint];
                assert!(!links.addresses.contains_key(&attempt));
                attempt
            };
        let original = endpoint("camera");
        let initial_attempt = install(&mut links, &mut writer, original, 1);
        let consumer = ShardId::new(1);
        let (mut consumer_writer, mut consumer_updates) =
            crate::shard_update::new_shard_update(consumer);
        links.stage_local_feedback(original, consumer, 1, &mut consumer_writer);
        assert_eq!(consumer_writer.publish(), Some(1));
        assert!(
            matches!(consumer_updates.try_recv().unwrap().lifecycle.as_slice(),
            [ShardUpdateOp::ExpectLocalFeedback { publication, origin }] if *publication == original.publication && *origin == initial_attempt)
        );
        assert!(links.take_ready_feedback().is_empty());
        assert_eq!(core.apply_updates(1), 1);
        links.reap();
        let initial = links.addresses[&initial_attempt];
        assert!(matches!(links.take_ready_feedback().as_slice(),
            [(shard, ShardUpdateOp::InstallLocalFeedback { publication, origin, route })]
            if *shard == consumer && *publication == original.publication && *origin == initial_attempt && route.address == initial));

        links.stage_endpoint_change(EndpointChange::Withdraw(original), 2, &mut writer);
        assert_eq!(writer.publish(), Some(2));
        pulsebeam_runtime::time::advance(crate::route::ROUTE_QUARANTINE).await;
        let premature = install(&mut links, &mut writer, endpoint("screen"), 3);
        assert_eq!(core.apply_updates(2), 2);
        links.reap();
        assert_ne!(links.addresses[&premature].route, initial.route);
        assert!(!links.addresses.contains_key(&initial_attempt));

        pulsebeam_runtime::time::advance(crate::route::ROUTE_QUARANTINE).await;
        let next = install(&mut links, &mut writer, original, 4);
        assert_eq!(core.apply_updates(1), 1);
        links.reap();
        let next = links.addresses[&next];
        assert_eq!(next.route, initial.route);
        assert_ne!(next.epoch, initial.epoch);
    }

    #[test]
    fn late_installation_ack_cannot_resurrect_a_retired_destination() {
        let mut control = LinkControl::<ShardFrame>::new(|| LinkTime::from_nanos(0)).unwrap();
        let (port, _rx) = control.create_port().unwrap();
        let mut links = Links::new(control, vec![port], Instant::now());
        let shard = ShardId::new(0);
        let endpoint = Endpoint {
            shard,
            room: ProjectRoomKey::fixture(crate::entity::RoomId::new("room").unwrap()),
            publication: crate::entity::ConnectionId::from_bytes([9; 16])
                .fixture_publication(crate::entity::TrackKind::Video, "retired"),
            role: EndpointRole::Feedback,
        };
        let (installed, installation) = oneshot::channel();
        links.register_endpoint(endpoint, |_| installation);
        let attempt = links.endpoints[&endpoint];
        assert!(links.contains(attempt));
        let (_retired, retirement) = oneshot::channel();
        links.withdraw_endpoint(endpoint, |target, bindings, reverse| {
            assert_eq!(target, attempt);
            assert!(bindings.is_empty());
            assert!(reverse.is_none());
            retirement
        });
        let address = NodeRouteAddress::new(RouteId::new(shard, 7), 1);
        assert!(
            installed
                .send(InstalledLinkRoute {
                    target: LinkRouteSpec {
                        attempt,
                        publication: endpoint.publication,
                        kind: ReceiveKind::Reverse
                    },
                    address,
                })
                .is_err()
        );
        links.reap();
        assert!(!links.contains(attempt));
        assert!(!links.route_actions.contains_key(&address));
        assert!(links.destinations(endpoint.publication, None).is_empty());
    }

    #[test]
    fn route_binding_retires_only_after_destination_cutoff_and_fences_queued_work() {
        let mut control = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
        let (port, mut rx) = control.create_port().unwrap();
        let mut links = Links::new(control, vec![port], Instant::now());
        let address =
            NodeRouteAddress::new(crate::route::RouteId::new(crate::id::ShardId::new(0), 1), 1);
        let compiled = links.compile(address);
        assert_eq!(compiled.tx, links.compile(address).tx);
        let frame = || ShardFrame::Reverse {
            address,
            packet: crate::participant::reverse::ReversePacket::keyframe(
                None,
                crate::media::KeyframeRequestKind::Pli,
            ),
        };
        let attempt = LinkRouteAttempt {
            shard: address.shard(),
            serial: 2,
        };
        let (ack, wait) = oneshot::channel();
        links.retire_registration(address, |_, _| RetirementReceipt::Route(attempt, wait));
        links.reap();
        assert!(
            compiled
                .tx
                .try_send(frame(), LinkTime::from_nanos(u64::MAX))
                .is_ok()
        );
        ack.send(attempt).unwrap();
        links.reap();
        assert!(
            matches!(compiled.tx.try_send(frame(), LinkTime::from_nanos(u64::MAX)), Err(error) if error.kind == SendErrorKind::Stale)
        );
        let replacement = links.compile(address);
        assert_ne!(compiled.tx, replacement.tx);
        assert!(
            replacement
                .tx
                .try_send(frame(), LinkTime::from_nanos(u64::MAX))
                .is_ok()
        );
        let mut batch = Vec::new();
        assert_eq!(rx.try_recv_batch(&mut batch, 2), 1);
        assert_eq!(rx.drop_counts().stale, 1);

        let (ack, wait) = oneshot::channel();
        links.retire_registration(address, |_, _| RetirementReceipt::Route(attempt, wait));
        ack.send(LinkRouteAttempt {
            serial: 1,
            ..attempt
        })
        .unwrap();
        links.reap();
        assert!(
            replacement
                .tx
                .try_send(frame(), LinkTime::from_nanos(u64::MAX))
                .is_ok()
        );
    }
}
