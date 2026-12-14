use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use pulsebeam_core::identity::NodeId;
use pulsebeam_link::{BindingId, Destination, LinkControl, NetworkId, PortId};
use pulsebeam_runtime::sync::oneshot;
use pulsebeam_runtime::time::Instant;

use crate::route::NodeRouteAddress;
use crate::route::fabric::local::Emission;
use crate::shard::worker::ShardFrame;
use crate::shard_update::CompiledRoute;
pub(super) mod wan;

use crate::{
    entity::{ProjectRoomKey, PublicationKey},
    id::ShardId,
    log::{RelayEvidence, RelayNode},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RouteScope {
    pub(super) room: ProjectRoomKey,
    pub(super) ingress: NetworkId,
}

#[derive(Clone, Copy)]
struct ReceiveTarget {
    publication: PublicationKey,
    scope: RouteScope,
}

pub(super) struct LiveReceiveSpec {
    pub peer: NetworkId,
    pub room: ProjectRoomKey,
    pub publication: PublicationKey,
    pub incarnation: std::num::NonZeroU64,
    pub sequence_anchor: u64,
    pub emission: Emission,
    pub addresses: Vec<NodeRouteAddress>,
}

pub(super) struct Links {
    control: LinkControl<ShardFrame>,
    wan: HashMap<NetworkId, wan::WanPeer>,
    peer_ids: HashMap<NetworkId, NodeId>,
    node: Option<RelayNode>,
    ports: Vec<PortId>,
    wan_writers: Vec<pulsebeam_link::LinkTx<ShardFrame>>,
    clock_origin: Instant,
    routes: HashMap<NodeRouteAddress, (BindingId, CompiledRoute)>,
    installed: HashMap<NodeRouteAddress, ReceiveTarget>,
    installations: HashMap<NodeRouteAddress, (ReceiveTarget, oneshot::Receiver<()>, Option<bool>)>,
    retirements: Vec<(BindingId, oneshot::Receiver<()>, bool)>,
}

impl Links {
    pub(super) fn new(
        control: LinkControl<ShardFrame>,
        ports: Vec<PortId>,
        clock_origin: Instant,
    ) -> Self {
        Self {
            control,
            wan: HashMap::new(),
            peer_ids: HashMap::new(),
            node: None,
            ports,
            wan_writers: Vec::new(),
            clock_origin,
            routes: HashMap::new(),
            installed: HashMap::new(),
            installations: HashMap::new(),
            retirements: Vec::new(),
        }
    }

    pub(super) fn set_wan_writers(&mut self, writers: Vec<pulsebeam_link::LinkTx<ShardFrame>>) {
        self.wan_writers = writers;
    }

    pub(super) fn set_node(&mut self, node: RelayNode) {
        self.node = Some(node);
    }

    pub(super) fn identify_peer(&mut self, link: NetworkId, node: NodeId) {
        self.peer_ids.insert(link, node);
    }

    pub(super) fn clock_origin(&self) -> Instant {
        self.clock_origin
    }

    pub(super) fn close_peer(&mut self, peer: NetworkId) {
        self.control.close_network(peer);
        if let Some(wan) = self.wan.remove(&peer) {
            wan.retire(&mut self.control);
        }
        self.peer_ids.remove(&peer);
    }

    pub(super) fn accepts_ownership(&self, peer: NetworkId) -> bool {
        self.wan
            .get(&peer)
            .is_some_and(|wan| wan.carriage == wan::Carriage::Ownership)
    }

    pub(super) fn relay_targets(
        &mut self,
        peer: NetworkId,
        limit: usize,
    ) -> Option<BTreeMap<super::controller::peer_ownership::relay::Key, Vec<NodeRouteAddress>>>
    {
        use super::controller::peer_ownership::relay::Key;
        self.reap();
        let mut targets = BTreeMap::<_, Vec<_>>::new();
        for (address, target) in &self.installed {
            if target.scope.ingress == peer {
                let key = Key::new(target.scope.room, target.publication);
                if targets.len() >= limit && !targets.contains_key(&key) {
                    return None;
                }
                targets.entry(key).or_default().push(*address);
            }
        }
        for addresses in targets.values_mut() {
            addresses.sort_by_key(|address| (address.route.get(), address.epoch));
        }
        Some(targets)
    }

    pub(super) fn install_after(
        &mut self,
        address: NodeRouteAddress,
        publication: PublicationKey,
        scope: RouteScope,
        ack: oneshot::Receiver<()>,
    ) {
        self.installed.remove(&address);
        self.installations
            .insert(address, (ReceiveTarget { publication, scope }, ack, None));
    }

    fn allows_live_scope(
        &self,
        peer: NetworkId,
        room: ProjectRoomKey,
        track: PublicationKey,
        address: NodeRouteAddress,
    ) -> bool {
        self.installed.get(&address).is_some_and(|target| {
            target.publication == track
                && target.scope
                    == RouteScope {
                        room,
                        ingress: peer,
                    }
        })
    }

    pub(super) fn compile(&mut self, address: NodeRouteAddress) -> CompiledRoute {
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

    pub(super) fn contains(&self, address: NodeRouteAddress) -> bool {
        self.routes.contains_key(&address)
            || self.installed.contains_key(&address)
            || self.installations.contains_key(&address)
    }

    pub(super) fn retire_after(
        &mut self,
        address: NodeRouteAddress,
        stage: impl FnOnce() -> oneshot::Receiver<()>,
    ) {
        self.installed.remove(&address);
        self.installations.remove(&address);
        if let Some((binding, _)) = self.routes.remove(&address) {
            self.retirements.push((binding, stage(), false));
        }
    }

    pub(super) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let mut ready = false;
        for (_, ack, outcome) in self.installations.values_mut() {
            if outcome.is_none()
                && let Poll::Ready(result) = Pin::new(ack).poll(cx)
            {
                *outcome = Some(result.is_ok());
            }
            ready |= outcome.is_some();
        }
        for (_, ack, done) in &mut self.retirements {
            if !*done {
                *done = Pin::new(ack).poll(cx).is_ready();
            }
            ready |= *done;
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
        self.installations
            .retain(|address, (target, ack, outcome)| {
                if outcome.is_none() {
                    *outcome = match ack.try_recv() {
                        Ok(()) => Some(true),
                        Err(oneshot::error::TryRecvError::Closed) => Some(false),
                        Err(oneshot::error::TryRecvError::Empty) => None,
                    };
                }
                if *outcome == Some(true) {
                    self.installed.insert(*address, *target);
                }
                outcome.is_none()
            });
        self.retirements.retain_mut(|(binding, ack, done)| {
            let retired =
                *done || !matches!(ack.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            if retired {
                self.control.unbind(*binding);
            }
            !retired
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsebeam_link::{LinkTime, SendErrorKind};

    #[test]
    fn late_installation_ack_cannot_resurrect_a_retired_destination() {
        let control = LinkControl::<ShardFrame>::new(|| LinkTime::from_nanos(0)).unwrap();
        let mut links = Links::new(control, Vec::new(), Instant::now());
        let address = NodeRouteAddress::new(crate::route::RouteId::new(ShardId::new(0), 7), 1);
        let track = crate::entity::ConnectionId::from_bytes([9; 16])
            .fixture_publication(crate::entity::TrackKind::Audio, "retired");
        let (installed, installation) = oneshot::channel();
        let ingress = links.reserve_wan_peer().unwrap();
        let room = ProjectRoomKey::fixture(crate::entity::RoomId::new("room").unwrap());
        links.install_after(address, track, RouteScope { room, ingress }, installation);
        assert!(links.contains(address));
        let (retired, retirement) = oneshot::channel();
        links.retire_after(address, || retirement);
        // Dropping the obsolete observer cancels the old installation, even if
        // that shard's queued generation applies after retirement was staged.
        assert!(installed.send(()).is_err());
        let _ = retired.send(());
        links.reap();
        assert!(!links.contains(address));
        assert!(!links.allows_live_scope(ingress, room, track, address));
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
        let frame = || {
            ShardFrame::FabricRefresh(crate::route::fabric::ShardBinding {
                destination: address,
                publication: crate::entity::ConnectionId::from_bytes([5; 16])
                    .fixture_publication(crate::entity::TrackKind::Video, "retired"),
                origin: ShardId::new(0),
                incarnation: std::num::NonZeroU64::MIN,
            })
        };
        let (ack, wait) = oneshot::channel();
        links.retire_after(address, || wait);
        links.reap();
        assert!(
            compiled
                .tx
                .try_send(frame(), LinkTime::from_nanos(u64::MAX))
                .is_ok()
        );
        ack.send(()).unwrap();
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
    }
}
