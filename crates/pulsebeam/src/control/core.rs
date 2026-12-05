use pulsebeam_runtime::time::Instant;

use crate::{
    control::{
        controller::ParticipantState, negotiator::NegotiatedResources, registry::RoomRegistry,
    },
    entity::ParticipantId,
    ice_aliases::{IceAliasWriter, IceAliases, Target as IceTarget},
    id::ShardId,
    participant::ConnectionConfig,
    route::{NodeTransportAddress, PackedRoute, SlotAllocator, TransportRoute},
};
use pulsebeam_rtc::AcceptedConnection;

struct TransportAddressAllocator {
    shards: Vec<SlotAllocator>,
}

impl TransportAddressAllocator {
    fn new(shard_count: usize) -> Self {
        Self {
            shards: (0..shard_count)
                .map(|index| {
                    SlotAllocator::with_max_slots(
                        ShardId::new(index),
                        PackedRoute::MAX_SLOT.saturating_add(1),
                    )
                })
                .collect(),
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "a transport allocation for an unconfigured shard is a controller invariant violation"
    )]
    fn allocate(&mut self, shard: ShardId, now: Instant) -> NodeTransportAddress {
        let allocator = self
            .shards
            .get_mut(shard.index())
            .expect("transport allocation must target a configured shard");
        let (slot, epoch) = allocator.allocate_transport(now);
        NodeTransportAddress::new(TransportRoute::new(shard, slot), epoch)
    }

    fn retire(&mut self, address: NodeTransportAddress, now: Instant) {
        let Some(allocator) = self.shards.get_mut(address.shard().index()) else {
            debug_assert!(false, "transport retirement targeted an unknown shard");
            return;
        };
        allocator.retire_placement(address.route.slot(), address.epoch, now);
    }
}

pub struct ControllerCore {
    pub(crate) registry: RoomRegistry,
    transport: TransportAddressAllocator,
    ice_aliases: Option<IceAliasWriter>,
}

impl ControllerCore {
    pub(super) fn for_peer() -> Self {
        Self {
            registry: RoomRegistry::without_local_rooms(),
            transport: TransportAddressAllocator::new(0),
            ice_aliases: None,
        }
    }

    pub fn with_shards(shard_count: usize) -> Self {
        debug_assert!(shard_count > 0);
        Self {
            registry: RoomRegistry::new(),
            transport: TransportAddressAllocator::new(shard_count),
            ice_aliases: None,
        }
    }

    pub fn reserve_transport(&mut self, shard: ShardId, now: Instant) -> NodeTransportAddress {
        self.transport.allocate(shard, now)
    }

    pub fn release_transport(&mut self, address: NodeTransportAddress, now: Instant) {
        if let Some(aliases) = &mut self.ice_aliases {
            aliases.retire(address, now);
        }
        self.transport.retire(address, now);
    }

    pub(super) fn set_ice_aliases(&mut self, aliases: IceAliases) {
        self.ice_aliases = Some(IceAliasWriter::new(aliases));
    }

    pub(super) fn reserve_ice_ufrag(
        &mut self,
        cluster_id: u16,
        node_id: u16,
        target: IceTarget,
        now: Instant,
    ) -> Option<super::ufrag::IceUfrag> {
        let Some(aliases) = &mut self.ice_aliases else {
            #[cfg(test)]
            return Some(super::ufrag::IceUfrag::for_legacy_transport(
                cluster_id,
                node_id,
                target.address.route,
                target.address.epoch,
            ));
            #[cfg(not(test))]
            return None;
        };
        let (token, epoch) = aliases.reserve(target, now)?;
        Some(super::ufrag::IceUfrag::new(
            cluster_id, node_id, token, epoch,
        ))
    }

    pub(super) fn ice_ingress(
        &self,
        target: IceTarget,
    ) -> Option<crate::socket_ingress::SocketAddress> {
        self.ice_aliases.as_ref()?.ingress(target)
    }

    pub(super) fn activate_ice_alias(&mut self, target: IceTarget) -> bool {
        self.ice_aliases
            .as_mut()
            .map_or(cfg!(test), |aliases| aliases.activate(target))
    }

    pub(super) fn authenticate_ice_tuple(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        target: IceTarget,
        now: Instant,
    ) -> bool {
        self.ice_aliases
            .as_mut()
            .is_some_and(|aliases| aliases.authenticate_tuple(source, destination, target, now))
    }

    pub(super) fn withdraw_ice_alias(&mut self, target: IceTarget) {
        if let Some(aliases) = &mut self.ice_aliases {
            aliases.withdraw(target);
        }
    }

    pub fn prepare_participant(
        &self,
        rtc: AcceptedConnection,
        resources: NegotiatedResources,
        state: ParticipantState,
        scope: crate::entity::ConnectionScope,
    ) -> ConnectionConfig {
        ConnectionConfig {
            residence: None,
            scope,
            participant_id: state.participant_id,
            connection_id: state.connection_id,
            profile: state.profile,
            authorization_expiry: state
                .authorization
                .as_ref()
                .map(super::controller::AuthorizationLease::expiry),
            rtc,
            resources: if state.profile == super::controller::SignalingProtocol::State {
                // State SDP declares transport capacity; resource declarations admit media.
                resources.without_bootstrap_media()
            } else {
                resources
            },
        }
    }

    pub fn remove_incarnation(
        &mut self,
        participant: &ParticipantId,
        connection_id: crate::entity::ConnectionId,
    ) -> bool {
        self.registry
            .remove_incarnation(participant, connection_id)
            .is_some()
    }
}
