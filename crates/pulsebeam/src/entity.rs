mod source;
pub use source::{SourceName, TrackPattern, TrackScope};

pub(crate) use pulsebeam_core::identity::{
    ConnectionId, IdValidationError, ParticipantId, ProjectId, PublicationId, PublicationKey,
    RoomId, TrackId, TrackKind,
};

pub use pulsebeam_endpoint::client::track::ProjectRoomKey;
#[cfg(test)]
pub(crate) use pulsebeam_endpoint::client::track::test_utils::{
    fixture_participant_id, fixture_publication, fixture_publication_at,
};
#[cfg(test)]
pub(crate) fn fixture_authorization_expiry() -> pulsebeam_core::auth::AuthorizationExpiry {
    pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(i64::MAX as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionScope {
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
