use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use pulsebeam_link::{LinkControl, NetworkId};
use pulsebeam_runtime::sync::oneshot;
use pulsebeam_runtime::time::Instant;

use crate::route::NodeRouteAddress;
use crate::shard::worker::ShardFrame;
pub(super) mod wan;

use crate::{
    entity::{ProjectRoomKey, PublicationKey},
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

pub(super) struct Links {
    control: LinkControl<ShardFrame>,
    wan: HashMap<NetworkId, wan::WanPeer>,
    node: Option<RelayNode>,
    clock_origin: Instant,
    installed: HashMap<NodeRouteAddress, ReceiveTarget>,
    installations: HashMap<NodeRouteAddress, (ReceiveTarget, oneshot::Receiver<()>, Option<bool>)>,
}

impl Links {
    pub(super) fn new(control: LinkControl<ShardFrame>, clock_origin: Instant) -> Self {
        Self {
            control,
            wan: HashMap::new(),
            node: None,
            clock_origin,
            installed: HashMap::new(),
            installations: HashMap::new(),
        }
    }

    pub(super) fn set_node(&mut self, node: RelayNode) {
        self.node = Some(node);
    }

    pub(super) fn clock_origin(&self) -> Instant {
        self.clock_origin
    }

    pub(super) fn close_peer(&mut self, peer: NetworkId) {
        self.control.close_network(peer);
        if let Some(wan) = self.wan.remove(&peer) {
            wan.retire(&mut self.control);
        }
    }

    pub(super) fn accepts_ownership(
        &self,
        peer: NetworkId,
        remote: crate::cluster::mesh::Member,
    ) -> bool {
        self.wan
            .get(&peer)
            .is_some_and(|wan| wan.remote == remote && wan.carriage == wan::Carriage::Ownership)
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

    pub(super) fn retire(&mut self, address: NodeRouteAddress) {
        self.installed.remove(&address);
        self.installations.remove(&address);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ShardId;
    use pulsebeam_link::LinkTime;

    #[test]
    fn late_installation_ack_cannot_resurrect_a_retired_destination() {
        let control = LinkControl::<ShardFrame>::new(|| LinkTime::from_nanos(0)).unwrap();
        let mut links = Links::new(control, Instant::now());
        let address = NodeRouteAddress::new(crate::route::RouteId::new(ShardId::new(0), 7), 1);
        let track = crate::entity::ConnectionId::from_bytes([9; 16])
            .fixture_publication(crate::entity::TrackKind::Audio, "retired");
        let (installed, installation) = oneshot::channel();
        let ingress = links.reserve_wan_peer().unwrap();
        let room = ProjectRoomKey::fixture(crate::entity::RoomId::new("room").unwrap());
        links.install_after(address, track, RouteScope { room, ingress }, installation);
        assert!(links.installations.contains_key(&address));
        links.retire(address);
        // Dropping the obsolete observer cancels the old installation, even if
        // that shard's queued generation applies after retirement was staged.
        assert!(installed.send(()).is_err());
        links.reap();
        assert!(!links.installations.contains_key(&address));
        assert!(!links.allows_live_scope(ingress, room, track, address));
    }
}
