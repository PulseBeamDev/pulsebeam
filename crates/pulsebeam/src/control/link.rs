use std::collections::HashMap;
use std::task::Context;

use pulsebeam_link::{LinkControl, NetworkId};
use pulsebeam_runtime::sync::oneshot;
use pulsebeam_runtime::time::Instant;

pub(super) mod wan;

use crate::{
    entity::{ProjectRoomKey, PublicationKey},
    log::{RelayEvidence, RelayNode},
};

pub(super) struct Links {
    control: LinkControl,
    wan: HashMap<NetworkId, wan::WanPeer>,
    node: Option<RelayNode>,
    clock_origin: Instant,
}

impl Links {
    pub(super) fn new(control: LinkControl, clock_origin: Instant) -> Self {
        Self {
            control,
            wan: HashMap::new(),
            node: None,
            clock_origin,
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

    pub(super) fn reap(&mut self) {
        let now = Instant::now();
        for wan in self.wan.values_mut() {
            wan.reap(&mut self.control, now);
        }
    }
}
