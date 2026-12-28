use std::collections::HashMap;

#[cfg(test)]
use crate::entity::RoomId;

use crate::{
    SocketBinding,
    control::controller::{AuthorizationLease, SignalingProtocol, ownership::ClaimRank},
    entity::{ConnectionId, ConnectionScope, EndpointKey, ParticipantId, ProjectRoomKey},
    socket::endpoint::Control,
};

/// Control-plane state owned by one physical connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParticipantMeta {
    participant_id: ParticipantId,
    pub scope: ConnectionScope,
    pub transport: SocketBinding,
    pub connection_id: ConnectionId,
    pub profile: SignalingProtocol,
    pub authorization: AuthorizationLease,
    pub(super) claim: Option<ClaimRank>,
}

impl ParticipantMeta {
    /// The endpoint can retain a track while its worker drains a revoked resource.
    pub(super) fn can_publish(
        &self,
        track: &crate::track::Track,
        now: std::time::SystemTime,
    ) -> bool {
        let meta = track.meta();
        self.connection_id == meta.connection_id
            && self.participant_id == meta.origin
            && self.scope.joined_room() == Some(meta.room)
            && !self.authorization.is_expired_at(now)
            && self.authorization.permissions().allows_source(
                pulsebeam_core::auth::grants::Action::Publish,
                None,
                track,
            )
    }

    pub(super) fn is_native(&self) -> bool {
        self.profile == SignalingProtocol::State
    }

    pub(super) fn endpoint(&self) -> Option<EndpointKey> {
        self.scope.endpoint(self.participant_id)
    }
}

pub(super) struct Registered {
    owner: pulsebeam_app::owner::Owner,
    pub(super) meta: ParticipantMeta,
    pub(super) control: Control,
}

pub struct RoomRegistry {
    connections: HashMap<ConnectionId, Registered>,
    endpoints: HashMap<EndpointKey, ConnectionId>,
}

impl RoomRegistry {
    pub fn new() -> Self {
        Self {
            connections: HashMap::new(),
            endpoints: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn has_room(&self, room: &ProjectRoomKey) -> bool {
        self.connections()
            .any(|meta| meta.scope.joined_room().as_ref() == Some(room))
    }
    #[cfg(test)]
    pub fn add_participant(
        &mut self,
        participant_id: ParticipantId,
        room_id: RoomId,
        transport: SocketBinding,
    ) {
        let room = ProjectRoomKey::fixture(room_id);
        if let Some(meta) = self.get_endpoint(EndpointKey {
            room,
            participant: participant_id,
        }) {
            self.remove_incarnation(&participant_id, meta.connection_id);
        }
        self.commit_candidate(
            participant_id,
            room,
            transport,
            ConnectionId::new(),
            SignalingProtocol::State,
        )
        .unwrap();
    }

    pub(super) fn connections(&self) -> impl Iterator<Item = &ParticipantMeta> {
        self.connections.values().map(|record| &record.meta)
    }

    #[cfg(test)]
    fn fixture_endpoint(&self, participant_id: &ParticipantId) -> Option<EndpointKey> {
        let mut endpoints = self
            .endpoints
            .keys()
            .filter(|key| &key.participant == participant_id);
        let endpoint = endpoints.next().copied();
        assert!(
            endpoints.next().is_none(),
            "ambiguous fixture participant; use a scoped key"
        );
        endpoint
    }

    #[cfg(test)]
    pub fn get_participant(&self, participant_id: &ParticipantId) -> Option<&ParticipantMeta> {
        self.get_endpoint(self.fixture_endpoint(participant_id)?)
    }

    pub(super) fn get_endpoint(&self, endpoint: EndpointKey) -> Option<&ParticipantMeta> {
        Some(&self.connections.get(self.endpoints.get(&endpoint)?)?.meta)
    }

    pub(super) fn get_connection(
        &self,
        connection: ConnectionId,
    ) -> Option<(ParticipantId, &ParticipantMeta)> {
        let meta = &self.connections.get(&connection)?.meta;
        Some((meta.participant_id, meta))
    }

    pub(super) fn owner(&self, connection: ConnectionId) -> Option<&pulsebeam_app::owner::Owner> {
        Some(&self.connections.get(&connection)?.owner)
    }

    pub(super) fn control(&self, connection: ConnectionId) -> Option<&Control> {
        self.connections
            .get(&connection)
            .map(|record| &record.control)
    }

    #[cfg(test)]
    pub(super) fn capture(&mut self, connection: ConnectionId) -> crate::socket::endpoint::Inbox {
        let (control, inbox) = Control::pair();
        self.connections.get_mut(&connection).unwrap().control = control;
        inbox
    }
    pub(super) fn get_incarnation(
        &self,
        participant: ParticipantId,
        connection: ConnectionId,
    ) -> Option<&ParticipantMeta> {
        let (owner, meta) = self.get_connection(connection)?;
        (owner == participant).then_some(meta)
    }

    #[cfg(test)]
    pub fn commit_candidate(
        &mut self,
        participant_id: ParticipantId,
        room_id: ProjectRoomKey,
        transport: SocketBinding,
        connection_id: ConnectionId,
        profile: SignalingProtocol,
    ) -> Result<Option<ParticipantMeta>, CommitCandidateError> {
        self.commit_ranked_candidate(
            participant_id,
            room_id,
            (
                transport,
                Control::pair().0,
                AuthorizationLease::fixture(room_id.into(), participant_id)
                    .bind_owner(connection_id)?,
            ),
            ClaimRank::root(connection_id),
            profile,
            AuthorizationLease::fixture(room_id.into(), participant_id),
        )
        .map(|previous| previous.map(|record| record.meta))
    }

    /// Atomically installs a prepared local joined claim, using its validated
    /// rank rather than comparing the physical transport IDs.
    pub(super) fn commit_ranked_candidate(
        &mut self,
        participant_id: ParticipantId,
        room_id: ProjectRoomKey,
        (transport, control, owner): (SocketBinding, Control, pulsebeam_app::owner::Owner),
        claim: ClaimRank,
        profile: SignalingProtocol,
        authorization: AuthorizationLease,
    ) -> Result<Option<Registered>, CommitCandidateError> {
        let connection_id = claim.connection();
        let endpoint = EndpointKey {
            room: room_id,
            participant: participant_id,
        };
        if self.connections.contains_key(&connection_id)
            || self
                .get_endpoint(endpoint)
                .and_then(|current| current.claim)
                .is_some_and(|current| current >= claim)
        {
            return Err(CommitCandidateError::Superseded);
        }

        let previous = self.install_joined(
            endpoint,
            owner,
            control,
            ParticipantMeta {
                participant_id,
                scope: room_id.into(),
                transport,
                connection_id,
                profile,
                authorization,
                claim: Some(claim),
            },
        );
        Ok(previous)
    }

    pub(super) fn commit_unjoined(
        &mut self,
        project: crate::entity::ProjectId,
        participant_id: ParticipantId,
        (transport, control, owner): (SocketBinding, Control, pulsebeam_app::owner::Owner),
        connection_id: ConnectionId,
        profile: SignalingProtocol,
        authorization: AuthorizationLease,
    ) -> Result<(), CommitCandidateError> {
        use std::collections::hash_map::Entry;

        let Entry::Vacant(entry) = self.connections.entry(connection_id) else {
            return Err(CommitCandidateError::Superseded);
        };
        entry.insert(Registered {
            owner,
            control,
            meta: ParticipantMeta {
                participant_id,
                scope: ConnectionScope {
                    project,
                    room: None,
                },
                transport,
                connection_id,
                profile,
                authorization,
                claim: None,
            },
        });
        Ok(())
    }

    fn install_joined(
        &mut self,
        endpoint: EndpointKey,
        owner: pulsebeam_app::owner::Owner,
        control: Control,
        meta: ParticipantMeta,
    ) -> Option<Registered> {
        let previous = self.endpoints.insert(endpoint, meta.connection_id);
        self.connections.insert(
            meta.connection_id,
            Registered {
                meta,
                control,
                owner,
            },
        );
        previous.and_then(|connection| self.connections.remove(&connection))
    }

    #[cfg(test)]
    pub fn remove_participant(&mut self, participant_id: &ParticipantId) -> Option<SocketBinding> {
        let endpoint = self.fixture_endpoint(participant_id)?;
        let connection = self.get_endpoint(endpoint)?.connection_id;
        self.remove_incarnation(participant_id, connection)
            .map(|meta| meta.transport)
    }

    pub fn remove_incarnation(
        &mut self,
        participant_id: &ParticipantId,
        connection_id: ConnectionId,
    ) -> Option<ParticipantMeta> {
        self.get_incarnation(*participant_id, connection_id)?;
        let meta = self.connections.remove(&connection_id)?.meta;
        if let Some(endpoint) = meta.endpoint() {
            self.endpoints.remove(&endpoint);
        }
        Some(meta)
    }

    pub(super) fn renew(
        &mut self,
        connection: ConnectionId,
        expected: u64,
        next: &AuthorizationLease,
    ) -> Result<u64, pulsebeam_app::owner::Refusal> {
        let entry = self
            .connections
            .get_mut(&connection)
            .ok_or(pulsebeam_app::owner::Refusal::Closed)?;
        next.renew_owner(&mut entry.owner, connection, expected)
    }

    pub fn update_authorization(
        &mut self,
        participant_id: &ParticipantId,
        connection_id: ConnectionId,
        authorization: super::controller::AuthorizationLease,
    ) {
        if let Some(Registered { meta, .. }) = self.connections.get_mut(&connection_id)
            && meta.participant_id == *participant_id
        {
            meta.authorization = authorization;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitCandidateError {
    Superseded,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SocketId, entity::RoomId};

    #[test]
    fn unjoined_commit_and_remove_preserve_another_connection() {
        let mut registry = RoomRegistry::new();
        let participant = crate::entity::fixture_participant_id();
        let room = room_id("stage");
        let joined = ProjectRoomKey::fixture(room);
        let socket = SocketId::new(0);
        registry.add_participant(participant, room, transport(0, 0));
        let endpoint = EndpointKey {
            room: joined,
            participant,
        };
        let joined_connection = registry.get_endpoint(endpoint).unwrap().connection_id;
        let connection = ConnectionId::new();
        let address = SocketBinding::new(socket, 1);

        registry
            .commit_unjoined(
                joined.project,
                participant,
                (
                    address,
                    Control::pair().0,
                    AuthorizationLease::fixture(
                        ConnectionScope {
                            project: joined.project,
                            room: None,
                        },
                        participant,
                    )
                    .bind_owner(connection)
                    .unwrap(),
                ),
                connection,
                SignalingProtocol::State,
                AuthorizationLease::fixture(
                    ConnectionScope {
                        project: joined.project,
                        room: None,
                    },
                    participant,
                ),
            )
            .unwrap();
        assert!(
            registry
                .commit_unjoined(
                    joined.project,
                    participant,
                    (
                        address,
                        Control::pair().0,
                        AuthorizationLease::fixture(
                            ConnectionScope {
                                project: joined.project,
                                room: None
                            },
                            participant
                        )
                        .bind_owner(connection)
                        .unwrap()
                    ),
                    connection,
                    SignalingProtocol::State,
                    AuthorizationLease::fixture(
                        ConnectionScope {
                            project: joined.project,
                            room: None
                        },
                        participant
                    ),
                )
                .is_err()
        );
        assert_eq!(
            registry
                .get_incarnation(participant, connection)
                .unwrap()
                .endpoint(),
            None
        );
        assert_eq!(
            registry.get_endpoint(endpoint).unwrap().connection_id,
            joined_connection
        );
        assert!(
            registry
                .remove_incarnation(&participant, connection)
                .is_some()
        );
        assert_eq!(
            registry.get_endpoint(endpoint).unwrap().connection_id,
            joined_connection
        );
    }

    fn room_id(s: &str) -> RoomId {
        RoomId::new(s).unwrap()
    }

    fn participant_id() -> ParticipantId {
        crate::entity::fixture_participant_id()
    }

    fn connection_id(sequence: u8) -> ConnectionId {
        ConnectionId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, sequence])
    }

    fn transport(socket: usize, slot: u32) -> SocketBinding {
        SocketBinding::new(SocketId::try_from(socket).unwrap(), u64::from(slot))
    }

    #[test]
    fn identical_room_ids_in_different_projects_are_independent() {
        let mut registry = RoomRegistry::new();
        let first = ProjectRoomKey::fixture(room_id("stage"));
        let second = ProjectRoomKey {
            project: crate::entity::ProjectId::new(),
            ..first
        };
        let name = ParticipantId::new("speaker").unwrap();
        let participant = name;
        let connection = connection_id(1);
        registry
            .commit_candidate(
                participant,
                first,
                transport(0, 1),
                connection,
                SignalingProtocol::State,
            )
            .unwrap();
        assert!(!registry.has_room(&second));
        assert!(
            registry
                .get_endpoint(EndpointKey {
                    room: first,
                    participant
                })
                .is_some()
        );
        assert!(
            registry
                .get_endpoint(EndpointKey {
                    room: second,
                    participant
                })
                .is_none()
        );

        let join_second = |registry: &mut RoomRegistry, connection| {
            registry.commit_candidate(
                participant,
                second,
                transport(1, 1),
                connection,
                SignalingProtocol::State,
            )
        };
        assert!(matches!(
            join_second(&mut registry, connection),
            Err(CommitCandidateError::Superseded)
        ));
        let other_connection = connection_id(2);
        assert!(
            join_second(&mut registry, other_connection)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            registry
                .get_connection(connection)
                .unwrap()
                .1
                .scope
                .joined_room()
                .unwrap(),
            first
        );
        assert_eq!(
            registry
                .get_connection(other_connection)
                .unwrap()
                .1
                .scope
                .joined_room()
                .unwrap(),
            second
        );

        assert_eq!(
            registry
                .remove_incarnation(&participant, connection)
                .unwrap()
                .scope
                .joined_room()
                .unwrap(),
            first
        );
        assert_eq!(
            registry
                .get_connection(other_connection)
                .unwrap()
                .1
                .scope
                .joined_room()
                .unwrap(),
            second
        );
    }

    #[test]
    fn remove_participant_returns_exact_transport() {
        let mut reg = RoomRegistry::new();
        let rid = room_id("room-c");
        let pid = participant_id();

        reg.add_participant(pid, rid, transport(3, 1));
        assert_eq!(reg.remove_participant(&pid), Some(transport(3, 1)));
    }

    #[test]
    fn remove_unknown_participant_returns_none() {
        let mut reg = RoomRegistry::new();
        let pid = participant_id();
        assert!(reg.remove_participant(&pid).is_none());
    }

    #[test]
    fn participant_removed_from_registry_after_remove() {
        let mut reg = RoomRegistry::new();
        let rid = room_id("room-h");
        let pid = participant_id();

        reg.add_participant(pid, rid, transport(0, 1));
        reg.remove_participant(&pid);

        assert!(reg.get_participant(&pid).is_none());
    }

    #[test]
    fn multiple_rooms_are_independent() {
        let mut reg = RoomRegistry::new();
        let rid1 = room_id("room-x");
        let rid2 = room_id("room-y");
        let pid1 = participant_id();
        let pid2 = participant_id();

        reg.add_participant(pid1, rid1, transport(0, 1));
        reg.add_participant(pid2, rid2, transport(1, 1));
        reg.remove_participant(&pid1);
        assert!(!reg.has_room(&ProjectRoomKey::fixture(rid1)));
        assert!(reg.has_room(&ProjectRoomKey::fixture(rid2)));
    }

    #[test]
    fn prepared_candidate_does_not_replace_current_until_commit() {
        let mut reg = RoomRegistry::new();
        let room = room_id("prepare");
        let participant = participant_id();
        let current = connection_id(1);
        reg.commit_candidate(
            participant,
            ProjectRoomKey::fixture(room),
            transport(0, 1),
            current,
            SignalingProtocol::State,
        )
        .unwrap();

        let _prepared = (connection_id(2), transport(0, 2));

        assert_eq!(
            reg.get_participant(&participant).unwrap().connection_id,
            current
        );
        assert_eq!(
            reg.get_connection(current).map(|(owner, _)| owner),
            Some(participant)
        );
        assert!(reg.get_connection(connection_id(2)).is_none());
    }

    #[test]
    fn failed_candidate_leaves_current_installed() {
        let mut reg = RoomRegistry::new();
        let room = room_id("failed-prepare");
        let participant = participant_id();
        let current = connection_id(2);
        reg.commit_candidate(
            participant,
            ProjectRoomKey::fixture(room),
            transport(0, 1),
            current,
            SignalingProtocol::State,
        )
        .unwrap();

        let failed = connection_id(1);
        assert_eq!(
            reg.commit_candidate(
                participant,
                ProjectRoomKey::fixture(room),
                transport(0, 2),
                failed,
                SignalingProtocol::State,
            ),
            Err(CommitCandidateError::Superseded)
        );

        assert_eq!(
            reg.get_participant(&participant).unwrap().connection_id,
            current
        );
        assert_eq!(
            reg.get_connection(current).map(|(owner, _)| owner),
            Some(participant)
        );
        assert!(reg.get_connection(failed).is_none());
    }

    #[test]
    fn joined_projection_orders_successors_by_lineage_not_physical_connection() {
        let mut registry = RoomRegistry::new();
        let participant = participant_id();
        let room = ProjectRoomKey::fixture(room_id("successor"));
        let mut install = |claim: ClaimRank, epoch| {
            registry.commit_ranked_candidate(
                participant,
                room,
                (
                    transport(0, epoch),
                    Control::pair().0,
                    AuthorizationLease::fixture(room.into(), participant)
                        .bind_owner(claim.connection())
                        .unwrap(),
                ),
                claim,
                SignalingProtocol::State,
                AuthorizationLease::fixture(room.into(), participant),
            )
        };
        let root = ClaimRank::root(connection_id(4));
        let successor = root.successor(connection_id(1)).unwrap();
        assert!(install(root, 1).unwrap().is_none());
        let predecessor = install(successor, 2).unwrap().unwrap();
        assert_eq!(predecessor.meta.connection_id, root.connection());
        assert!(matches!(
            install(ClaimRank::root(connection_id(3)), 3),
            Err(CommitCandidateError::Superseded)
        ));
        assert_eq!(
            registry.get_participant(&participant).unwrap().claim,
            Some(successor)
        );
    }

    #[test]
    fn candidates_committing_out_of_order_keep_largest_connection_id() {
        let mut reg = RoomRegistry::new();
        let room = room_id("ordering");
        let participant = participant_id();
        let older = connection_id(1);
        let newer = connection_id(2);

        reg.commit_candidate(
            participant,
            ProjectRoomKey::fixture(room),
            transport(0, 2),
            newer,
            SignalingProtocol::State,
        )
        .unwrap();
        assert_eq!(
            reg.commit_candidate(
                participant,
                ProjectRoomKey::fixture(room),
                transport(0, 1),
                older,
                SignalingProtocol::State,
            ),
            Err(CommitCandidateError::Superseded)
        );

        assert_eq!(
            reg.get_participant(&participant).unwrap().connection_id,
            newer
        );
        assert_eq!(
            reg.get_connection(newer).map(|(owner, _)| owner),
            Some(participant)
        );
        assert!(reg.get_connection(older).is_none());
    }

    #[test]
    fn stale_lifecycle_work_cannot_remove_replacement() {
        let mut reg = RoomRegistry::new();
        let room = room_id("fencing");
        let participant = participant_id();
        let old = connection_id(1);
        let current = connection_id(2);
        reg.commit_candidate(
            participant,
            ProjectRoomKey::fixture(room),
            transport(0, 1),
            old,
            SignalingProtocol::State,
        )
        .unwrap();
        reg.commit_candidate(
            participant,
            ProjectRoomKey::fixture(room),
            transport(0, 2),
            current,
            SignalingProtocol::State,
        )
        .unwrap();

        // DELETE, close, transport failure, and expiry all converge on this
        // exact-incarnation operation in the controller.
        for _ in 0..4 {
            assert!(reg.remove_incarnation(&participant, old).is_none());
        }
        assert_eq!(
            reg.get_participant(&participant).unwrap().connection_id,
            current
        );
        assert!(reg.get_connection(old).is_none());
        assert_eq!(
            reg.get_connection(current).map(|(owner, _)| owner),
            Some(participant)
        );
        assert!(reg.remove_incarnation(&participant, current).is_some());
        assert!(reg.get_connection(current).is_none());
    }

    #[test]
    fn local_registry_restart_makes_no_durability_promise() {
        let mut before_restart = RoomRegistry::new();
        let room = room_id("restart");
        let participant = participant_id();
        before_restart
            .commit_candidate(
                participant,
                ProjectRoomKey::fixture(room),
                transport(0, 1),
                connection_id(1),
                SignalingProtocol::State,
            )
            .unwrap();

        let after_restart = RoomRegistry::new();
        assert!(after_restart.get_participant(&participant).is_none());
    }
}
