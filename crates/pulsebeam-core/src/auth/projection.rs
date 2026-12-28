use super::{RoomAuthorizationError, TokenId, grants};
use crate::identity::{ParticipantId, ProjectId, RoomId};
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPrincipal {
    pub(super) project_id: ProjectId,
    pub(super) participant_id: ParticipantId,
    pub(super) token_id: TokenId,
    pub(super) expiry: AuthorizationExpiry,
    pub(super) grants: grants::GrantSet,
}

impl VerifiedPrincipal {
    pub fn project_id(&self) -> ProjectId {
        self.project_id
    }

    pub fn participant_id(&self) -> &ParticipantId {
        &self.participant_id
    }

    pub fn token_id(&self) -> TokenId {
        self.token_id
    }

    pub fn expiry(&self) -> AuthorizationExpiry {
        self.expiry
    }

    pub fn grants(&self) -> &grants::GrantSet {
        &self.grants
    }

    pub fn authorize_room(
        self,
        room: RoomId,
    ) -> Result<VerifiedAuthorization, RoomAuthorizationError> {
        self.authorize_presence(Some(room))
    }

    pub fn authorize_presence(
        self,
        room: Option<RoomId>,
    ) -> Result<VerifiedAuthorization, RoomAuthorizationError> {
        if room.as_ref().is_some_and(|room| {
            !self
                .grants
                .allows(grants::Action::Join, room.as_str(), None, None, None)
        }) {
            return Err(RoomAuthorizationError::Denied);
        }
        Ok(self.into_authorization(room))
    }

    pub fn authorize_existing(
        self,
        accepted: &VerifiedAuthorization,
    ) -> Result<VerifiedAuthorization, RoomAuthorizationError> {
        if self.project_id != accepted.project_id || self.participant_id != accepted.participant_id
        {
            return Err(RoomAuthorizationError::Denied);
        }
        Ok(self.into_authorization(accepted.room_id))
    }

    /// Preserve a profile's default address without granting access to that room.
    /// Resource operations must evaluate the verified grants independently.
    pub fn into_authorization(self, room: Option<RoomId>) -> VerifiedAuthorization {
        VerifiedAuthorization {
            project_id: self.project_id,
            room_id: room,
            participant_id: self.participant_id,
            token_id: self.token_id,
            expiry: self.expiry,
            grants: self.grants,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedAuthorization {
    pub project_id: ProjectId,
    pub room_id: Option<RoomId>,
    pub participant_id: ParticipantId,
    pub token_id: TokenId,
    pub expiry: AuthorizationExpiry,
    pub grants: grants::GrantSet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorizationExpiry(u64);

impl AuthorizationExpiry {
    pub fn from_unix_seconds(unix_seconds: u64) -> Self {
        Self(unix_seconds)
    }

    pub fn unix_seconds(self) -> u64 {
        self.0
    }

    pub fn is_expired_at(self, now: u64) -> bool {
        self.0 <= now
    }
}

/// One concrete grant query. The credential subject and the optional target
/// participant (for example, a track's publisher) are separate identities.
#[derive(Clone, Copy, Debug)]
pub struct GrantRequest<'a> {
    pub project_id: ProjectId,
    pub subject: &'a ParticipantId,
    pub room: &'a RoomId,
    pub action: grants::Action,
    pub target_participant: Option<&'a str>,
    pub kind: Option<grants::TrackKind>,
    pub label: Option<&'a str>,
}

impl VerifiedAuthorization {
    /// Test a resolved operation against this projection's project, subject,
    /// optional room binding, expiry, and grants. A roomless projection tests
    /// the credential's room patterns, without implying room admission.
    ///
    /// This predicate does not authenticate a credential or check other
    /// point-of-use requirements such as resource ownership and budgets.
    pub fn allows_scoped(&self, request: &GrantRequest<'_>, now: u64) -> bool {
        self.project_id == request.project_id
            && self.participant_id == *request.subject
            && self
                .room_id
                .as_ref()
                .is_none_or(|room| room == request.room)
            && !self.expiry.is_expired_at(now)
            && self.grants.allows(
                request.action,
                request.room.as_str(),
                request.target_participant,
                request.kind,
                request.label,
            )
    }
}
