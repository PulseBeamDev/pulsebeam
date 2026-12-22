mod source;
pub use source::{SourceName, TrackPattern, TrackRefusal, TrackScope};

pub(crate) use pulsebeam_core::identity::{
    ConnectionId, IdValidationError, ParticipantId, ProjectId, PublicationId, PublicationKey,
    RoomId, TrackId, TrackKind,
};

#[cfg(test)]
pub(crate) fn fixture_publication(
    connection: ConnectionId,
    kind: TrackKind,
    name: &str,
) -> PublicationKey {
    fixture_publication_at(connection, kind, name, std::num::NonZeroU64::MIN)
}

#[cfg(test)]
pub(crate) fn fixture_publication_at(
    connection: ConnectionId,
    kind: TrackKind,
    name: &str,
    incarnation: std::num::NonZeroU64,
) -> PublicationKey {
    use sha3::{Digest, Sha3_256};
    let mut hash = Sha3_256::new();
    hash.update(b"pulsebeam.fixture.publication");
    hash.update(connection.as_bytes());
    hash.update([kind as u8]);
    hash.update(incarnation.get().to_be_bytes());
    hash.update(name.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    for (byte, input) in bytes.iter_mut().zip(digest.iter()) {
        *byte = *input;
    }
    if let Some(version) = bytes.get_mut(6) {
        *version = (*version & 0x0f) | 0x70;
    }
    if let Some(variant) = bytes.get_mut(8) {
        *variant = (*variant & 0x3f) | 0x80;
    }
    PublicationKey::new(kind, PublicationId::from_bytes(bytes))
}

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
