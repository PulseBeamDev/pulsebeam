use std::collections::HashMap;
use std::net::SocketAddr;
use std::ops::{Deref, DerefMut};

use pulsebeam_runtime::{net::RecvPacketBatch, rt::EndpointSchedule};
use slotmap::SlotMap;

use crate::{
    entity::{ConnectionId, EndpointKey},
    id::ShardId,
    participant::{Connection, ConnectionConfig},
    route::NodeTransportAddress,
    shard::demux::Demuxer,
};

pub(crate) use crate::keys::ParticipantHandle;

pub(crate) struct ParticipantMeta {
    connection: Connection,
    pub(super) ingress: NodeTransportAddress,
}

impl Deref for ParticipantMeta {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

impl DerefMut for ParticipantMeta {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.connection
    }
}

/// Carrier-independent identities for live shard owners.
#[derive(Default)]
struct ParticipantIndex {
    by_endpoint: HashMap<EndpointKey, ParticipantHandle>,
    by_connection: HashMap<ConnectionId, ParticipantHandle>,
    transports: Vec<Option<(NodeTransportAddress, ParticipantHandle)>>,
}

impl ParticipantIndex {
    fn install(
        &mut self,
        connection: ConnectionId,
        endpoint: Option<EndpointKey>,
        transport: NodeTransportAddress,
        handle: ParticipantHandle,
    ) {
        if let Some(endpoint) = endpoint {
            self.by_endpoint.insert(endpoint, handle);
        }
        let prior = self.by_connection.insert(connection, handle);
        debug_assert!(prior.is_none(), "a connection must be materialized once");
        self.install_transport(transport, handle);
    }

    fn remove(
        &mut self,
        connection: ConnectionId,
        endpoint: Option<EndpointKey>,
        transport: NodeTransportAddress,
        handle: ParticipantHandle,
    ) {
        if let Some(endpoint) = endpoint
            && self.resolve_endpoint(endpoint) == Some(handle)
        {
            self.by_endpoint.remove(&endpoint);
        }
        if self.resolve_connection(connection) == Some(handle) {
            self.by_connection.remove(&connection);
        }
        if self.resolve_transport(transport) == Some(handle) {
            self.retire_transport(transport);
        }
    }

    fn resolve_endpoint(&self, endpoint: EndpointKey) -> Option<ParticipantHandle> {
        self.by_endpoint.get(&endpoint).copied()
    }

    fn resolve_connection(&self, connection_id: ConnectionId) -> Option<ParticipantHandle> {
        self.by_connection.get(&connection_id).copied()
    }

    fn resolve_transport(&self, address: NodeTransportAddress) -> Option<ParticipantHandle> {
        match self.transports.get(address.route.index()) {
            Some(Some((installed, handle))) if *installed == address => Some(*handle),
            _ => None,
        }
    }

    fn install_transport(&mut self, address: NodeTransportAddress, handle: ParticipantHandle) {
        let index = address.route.index();
        if index >= self.transports.len() {
            self.transports
                .resize_with(index.saturating_add(1), || None);
        }
        let Some(slot) = self.transports.get_mut(index) else {
            debug_assert!(false, "transport slot must exist after resize");
            return;
        };
        *slot = Some((address, handle));
    }

    fn retire_transport(&mut self, address: NodeTransportAddress) {
        let Some(slot) = self.transports.get_mut(address.route.index()) else {
            return;
        };
        if slot.is_some_and(|(installed, _)| installed == address) {
            *slot = None;
        }
    }
}

pub(crate) struct ParticipantRegistry {
    shard_id: ShardId,
    max_gso_segments: usize,
    /// Boxing keeps `SlotMap` growth from copying full participants on the
    /// shard's real-time media thread.
    participants: SlotMap<ParticipantHandle, Box<ParticipantMeta>>,
    index: ParticipantIndex,
    pub(super) schedule: EndpointSchedule<ParticipantHandle>,
    demuxer: Demuxer,
}

impl ParticipantRegistry {
    pub fn len(&self) -> usize {
        self.participants.len()
    }

    pub fn new(shard_id: ShardId, max_gso_segments: usize, shard_count: u16) -> Self {
        debug_assert!(shard_count > 0);
        Self {
            shard_id,
            max_gso_segments,
            participants: SlotMap::with_key(),
            index: ParticipantIndex::default(),
            schedule: EndpointSchedule::default(),
            demuxer: Demuxer::for_node(0, 0, shard_count),
        }
    }

    pub fn insert(
        &mut self,
        cfg: ConnectionConfig,
        ingress: NodeTransportAddress,
    ) -> ParticipantHandle {
        debug_assert_eq!(ingress.shard(), self.shard_id);
        let endpoint = cfg.scope.endpoint(cfg.participant_id);
        let connection_id = cfg.connection_id;
        debug_assert!(
            endpoint
                .and_then(|endpoint| self.resolve_endpoint(endpoint))
                .is_none()
        );
        let connection = Connection::new(cfg, self.shard_id, self.max_gso_segments);
        let handle = self.participants.insert(Box::new(ParticipantMeta {
            connection,
            ingress,
        }));
        self.index.install(connection_id, endpoint, ingress, handle);
        tracing::info!(%connection_id, "participant added to shard");
        handle
    }

    pub(super) fn wake_rtc(&mut self, handle: ParticipantHandle) {
        self.schedule.wake(handle);
    }

    pub(super) fn egress_expiry(
        &self,
        handle: ParticipantHandle,
    ) -> Option<pulsebeam_core::auth::AuthorizationExpiry> {
        self.participants.get(handle)?.authorization_expiry()
    }

    pub fn remove(
        &mut self,
        connection: ConnectionId,
        address: NodeTransportAddress,
    ) -> Option<Box<ParticipantMeta>> {
        let handle = self.resolve_connection(connection)?;
        let owner = self.participants.get(handle)?.as_ref();
        if owner.ingress != address {
            return None;
        }
        self.remove_handle(handle)
    }

    fn remove_handle(&mut self, handle: ParticipantHandle) -> Option<Box<ParticipantMeta>> {
        let meta = self.participants.remove(handle)?;
        self.schedule.retire(handle);
        self.index.remove(
            meta.connection_id,
            meta.scope.endpoint(meta.participant_id),
            meta.ingress,
            handle,
        );
        self.demuxer.unregister(meta.ingress.route);
        Some(meta)
    }

    pub fn resolve_endpoint(&self, endpoint: EndpointKey) -> Option<ParticipantHandle> {
        self.index.resolve_endpoint(endpoint)
    }

    pub fn resolve_connection(&self, connection_id: ConnectionId) -> Option<ParticipantHandle> {
        self.index.resolve_connection(connection_id)
    }

    pub fn resolve_mut(&mut self, key: ParticipantHandle) -> Option<&mut ParticipantMeta> {
        self.participants.get_mut(key).map(Box::as_mut)
    }

    pub fn resolve_transport(&self, address: NodeTransportAddress) -> Option<ParticipantHandle> {
        self.index.resolve_transport(address)
    }

    pub fn ingress_for(&self, handle: ParticipantHandle) -> Option<NodeTransportAddress> {
        Some(self.participants.get(handle)?.ingress)
    }

    pub fn retire_transport(&mut self, address: NodeTransportAddress) {
        self.index.retire_transport(address);
    }

    pub fn demux(&mut self, batch: &RecvPacketBatch) -> Option<NodeTransportAddress> {
        self.demuxer.demux(batch)
    }

    /// Cache an address a sibling shard resolved on this shard's behalf.
    ///
    /// Steering is a cache, and populating it moves a flow from the shard the
    /// tuple hash picked to the shard that owns the route — which has never
    /// seen the flow's STUN and so cannot classify anything that follows it.
    /// Learning the address while forwarding is still happening is what makes
    /// that handover lossless.
    pub fn learn_addr(&mut self, src: SocketAddr, address: NodeTransportAddress) {
        self.demuxer.learn(src, address);
    }

    pub fn authenticate_addr(&mut self, src: SocketAddr, address: NodeTransportAddress) {
        self.demuxer.authenticate(src, address);
    }

    /// The route a participant's authenticated address belongs to.
    ///
    /// Reports the route address so the shard can tell control which flow to
    /// pin in the steering map.
    pub fn authenticated_address(&self, key: ParticipantHandle) -> Option<NodeTransportAddress> {
        let Some(meta) = self.participants.get(key) else {
            debug_assert!(false, "authenticated participant must still be registered");
            return None;
        };
        Some(meta.ingress)
    }
}

#[cfg(test)]
mod tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    fn value_size<K: slotmap::Key, V>(_: &SlotMap<K, V>) -> usize {
        std::mem::size_of::<V>()
    }

    /// The registry's element stride is a pointer, not a participant.
    ///
    /// `SlotMap` is a dense `Vec` indexed by the handle, so whatever it holds
    /// is what gets memcpied every time the map grows — on the shard's
    /// `SCHED_FIFO` thread, with media flowing. Storing the participant inline
    /// made that ~2.7MB in one go at 500 participants; a pointer makes it 8KB.
    ///
    /// This is a stride check rather than a style check: if `ParticipantMeta`
    /// ever shrinks to something a `Vec` can carry, the indirection can go and
    /// this assertion is the place to reconsider it.
    #[test]
    fn the_registry_holds_participants_behind_a_pointer() {
        let registry = ParticipantRegistry::new(ShardId::new(0), 1, 1);
        assert_eq!(
            value_size(&registry.participants),
            std::mem::size_of::<usize>(),
            "the participant registry must store a pointer per slot"
        );
        assert!(
            std::mem::size_of::<ParticipantMeta>() > 4096,
            "a participant is small enough to inline now; revisit the Box and this test"
        );
    }

    #[test]
    fn unjoined_transports_do_not_claim_or_replace_an_endpoint() {
        use crate::control::{NegotiatedResources, controller::SignalingProtocol};
        use crate::entity::{ConnectionScope, ProjectRoomKey, RoomId};
        use crate::route::TransportRoute;

        let shard = ShardId::new(0);
        let room = ProjectRoomKey::fixture(RoomId::new("stage").unwrap());
        let participant = crate::entity::fixture_participant_id();
        let mut registry = ParticipantRegistry::new(shard, 1, 1);
        let mut install = |scope, index| {
            let connection_id = ConnectionId::new();
            let transport = NodeTransportAddress::new(TransportRoute::new(shard, index), 1);
            let handle = registry.insert(
                ConnectionConfig {
                    scope,
                    participant_id: participant,
                    connection_id,
                    profile: SignalingProtocol::State,
                    authorization_expiry: None,
                    rtc: crate::control::application_only_test_connection().into(),
                    resources: NegotiatedResources::empty_for_test(),
                },
                transport,
            );
            (connection_id, transport, handle)
        };
        let roomless = ConnectionScope {
            project: room.project,
            room: None,
        };
        let (first, first_transport, first_handle) = install(roomless, 1);
        let (_, _, joined_handle) = install(room.into(), 2);
        let (second, second_transport, second_handle) = install(roomless, 3);
        let endpoint = EndpointKey { room, participant };
        assert_eq!(registry.len(), 3);
        assert_eq!(registry.resolve_endpoint(endpoint), Some(joined_handle));
        assert_eq!(registry.resolve_connection(first), Some(first_handle));
        assert_eq!(registry.resolve_connection(second), Some(second_handle));
        assert!(registry.remove(first, first_transport).is_some());
        assert!(registry.resolve_connection(first).is_none());
        assert_eq!(
            registry.resolve_transport(second_transport),
            Some(second_handle)
        );
        assert_eq!(registry.resolve_endpoint(endpoint), Some(joined_handle));
    }

    #[test]
    fn stale_transport_retirement_cannot_remove_a_replacement_handle() {
        let shard = ShardId::new(0);
        let route = crate::route::TransportRoute::new(shard, 7);
        let old_address = NodeTransportAddress::new(route, 1);
        let replacement_address = NodeTransportAddress::new(route, 2);
        let mut handles = SlotMap::<ParticipantHandle, ()>::with_key();
        let old_handle = handles.insert(());
        let replacement_handle = handles.insert(());
        let mut index = ParticipantIndex::default();

        index.install_transport(old_address, old_handle);
        assert_eq!(index.resolve_transport(old_address), Some(old_handle));
        assert_eq!(index.resolve_transport(replacement_address), None);

        index.install_transport(replacement_address, replacement_handle);
        assert_eq!(index.resolve_transport(old_address), None);
        index.retire_transport(old_address);

        assert_eq!(index.resolve_transport(old_address), None);
        assert_eq!(
            index.resolve_transport(replacement_address),
            Some(replacement_handle)
        );
    }
}
