pub use pulsebeam_core::identity::{
    ConnectionId, IdValidationError, ParticipantId, ProjectId, PublicationId, PublicationKey,
    RoomId, TrackId, TrackKind,
};

#[cfg(test)]
pub(crate) fn fixture_authorization_expiry() -> pulsebeam_core::auth::AuthorizationExpiry {
    pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(i64::MAX as u64)
}

#[cfg(test)]
pub(crate) fn fixture_participant_id() -> ParticipantId {
    ParticipantId::new(&ConnectionId::new().as_str()).unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectRoomKey {
    pub project: ProjectId,
    pub room: RoomId,
}

impl std::fmt::Debug for ProjectRoomKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectRoomKey")
            .field("project", &self.project)
            .finish_non_exhaustive()
    }
}

impl ProjectRoomKey {
    #[cfg(test)]
    pub(crate) fn fixture(room: RoomId) -> Self {
        Self {
            project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionScope {
    pub project: ProjectId,
    pub room: Option<RoomId>,
}

impl ConnectionScope {
    pub(crate) fn joined_room(self) -> Option<ProjectRoomKey> {
        Some(ProjectRoomKey {
            project: self.project,
            room: self.room?,
        })
    }

    pub(crate) fn endpoint(self, participant: ParticipantId) -> Option<EndpointKey> {
        Some(EndpointKey {
            room: self.joined_room()?,
            participant,
        })
    }
}

impl From<ProjectRoomKey> for ConnectionScope {
    fn from(joined: ProjectRoomKey) -> Self {
        Self {
            project: joined.project,
            room: Some(joined.room),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct EndpointKey {
    pub room: ProjectRoomKey,
    pub participant: ParticipantId,
}

impl std::fmt::Debug for EndpointKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointKey")
            .field("room", &self.room)
            .finish_non_exhaustive()
    }
}
