use ahash::HashSet;

use crate::{
    control::{
        controller::ParticipantState, negotiator::NegotiatedResources, registry::RoomRegistry,
    },
    entity::ParticipantId,
    participant::{ConnectionConfig, EndpointRtc},
};

pub struct ControllerCore {
    pub(crate) registry: RoomRegistry,
    sockets: Vec<HashSet<u64>>,
    last_binding: u64,
}

impl ControllerCore {
    pub fn with_sockets(socket_count: usize) -> Self {
        Self {
            registry: RoomRegistry::new(),
            sockets: (0..socket_count).map(|_| HashSet::default()).collect(),
            last_binding: 0,
        }
    }
    pub(super) fn socket_load(&self) -> Vec<usize> {
        self.sockets.iter().map(HashSet::len).collect()
    }

    pub(super) fn reserved(&self, binding: crate::SocketBinding) -> bool {
        self.sockets
            .get(binding.socket.index())
            .is_some_and(|socket| socket.contains(&binding.serial))
    }

    pub fn reserve_transport(&mut self, socket: crate::SocketId) -> crate::SocketBinding {
        let Some(live) = self.sockets.get_mut(socket.index()) else {
            pulsebeam_runtime::fatal!("socket not configured");
        };
        let Some(serial) = self.last_binding.checked_add(1) else {
            pulsebeam_runtime::fatal!("socket identity exhausted");
        };
        self.last_binding = serial;
        live.insert(serial);
        crate::SocketBinding::new(socket, serial)
    }

    pub fn release_transport(&mut self, binding: crate::SocketBinding) {
        if let Some(live) = self.sockets.get_mut(binding.socket.index()) {
            live.remove(&binding.serial);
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
