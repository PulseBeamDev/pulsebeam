use pulsebeam_runtime::time::Instant;

use crate::{
    control::{
        controller::ParticipantState, negotiator::NegotiatedResources, registry::RoomRegistry,
    },
    entity::ParticipantId,
    id::ShardId,
    participant::{ConnectionConfig, EndpointRtc},
    route::{NodeTransportAddress, SlotAllocator, TransportRoute},
};

pub struct ControllerCore {
    pub(crate) registry: RoomRegistry,
    sockets: Vec<SlotAllocator>,
}

impl ControllerCore {
    pub fn with_shards(shard_count: usize) -> Self {
        Self {
            registry: RoomRegistry::new(),
            sockets: (0..shard_count)
                .map(|index| {
                    SlotAllocator::with_max_slots(
                        ShardId::new(index),
                        TransportRoute::MAX_SLOT.saturating_add(1),
                    )
                })
                .collect(),
        }
    }
    pub(super) fn socket_load(&self) -> Vec<usize> {
        self.sockets.iter().map(SlotAllocator::live).collect()
    }

    pub(super) fn reserved(&self, address: NodeTransportAddress) -> bool {
        self.sockets
            .get(address.shard().index())
            .is_some_and(|socket| socket.owns(address))
    }
    #[allow(
        clippy::expect_used,
        reason = "a transport allocation for an unconfigured shard is a controller invariant violation"
    )]
    pub fn reserve_transport(&mut self, shard: ShardId, now: Instant) -> NodeTransportAddress {
        let allocator = self
            .sockets
            .get_mut(shard.index())
            .expect("transport allocation must target a configured shard");
        let (slot, epoch) = allocator.allocate(now);
        NodeTransportAddress::new(TransportRoute::new(shard, slot), epoch)
    }

    pub fn release_transport(&mut self, address: NodeTransportAddress, now: Instant) {
        let Some(allocator) = self.sockets.get_mut(address.shard().index()) else {
            debug_assert!(false, "transport retirement targeted an unknown shard");
            return;
        };
        if allocator.owns(address) {
            allocator.retire(address.route.slot(), now);
        }
    }
    pub fn prepare_participant(
        rtc: EndpointRtc,
        resources: NegotiatedResources,
        state: ParticipantState,
        scope: crate::entity::ConnectionScope,
    ) -> ConnectionConfig {
        ConnectionConfig {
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
