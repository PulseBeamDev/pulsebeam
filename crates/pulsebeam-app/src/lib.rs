#![forbid(unsafe_code)]

pub mod interest;
pub mod owner;
pub mod policy;

#[cfg(test)]
mod tests;

use pulsebeam_core::{
    auth::grants::{Action, GrantSet, TrackKind},
    identity::{ParticipantId, ProjectId, RoomId, TrackId, TrackKind as Kind},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Component<T> {
    Literal(T),
    Any,
}

impl<T: Copy + Eq> Component<T> {
    pub fn literal(self) -> Option<T> {
        match self {
            Self::Literal(value) => Some(value),
            Self::Any => None,
        }
    }

    pub fn matches(self, actual: T) -> bool {
        self.literal().is_none_or(|expected| expected == actual)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SubscriptionSelector {
    pub project: Component<ProjectId>,
    pub room: Component<RoomId>,
    pub participant: Component<ParticipantId>,
    pub kind: Component<Kind>,
    pub track: Component<TrackId>,
}

pub fn grant_kind(kind: Kind) -> TrackKind {
    match kind {
        Kind::Audio => TrackKind::Audio,
        Kind::Video => TrackKind::Video,
        Kind::Data => TrackKind::Data,
    }
}

impl SubscriptionSelector {
    pub fn admitted(self, project: ProjectId, grants: &GrantSet) -> bool {
        self.project.matches(project)
            && grants.may_match_subscription(
                self.room.literal().as_ref().map(RoomId::as_str),
                self.participant
                    .literal()
                    .as_ref()
                    .map(ParticipantId::as_str),
                self.kind.literal().map(grant_kind),
                self.track.literal().as_ref().map(TrackId::as_str),
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Address {
    pub room: RoomId,
    pub participant: ParticipantId,
    pub kind: Kind,
    pub track: TrackId,
}

impl Address {
    pub fn permitted(self, grants: &GrantSet, action: Action) -> bool {
        grants.allows(
            action,
            self.room.as_str(),
            (action != Action::Publish).then_some(self.participant.as_str()),
            Some(grant_kind(self.kind)),
            Some(self.track.as_str()),
        )
    }
}
