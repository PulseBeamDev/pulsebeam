//! Preflight checks for declared operations. Only an owner can issue a binding.
use crate::{Address, SubscriptionSelector, grant_kind};
use pulsebeam_core::{
    auth::{
        VerifiedAuthorization,
        grants::{Action, GrantSet},
    },
    identity::{ProjectId, RoomId, TrackId, TrackKind},
};

pub fn may_publish(authority: &VerifiedAuthorization, address: Address) -> bool {
    address.participant == authority.participant_id
        && address.permitted(&authority.grants, Action::Publish)
}

pub enum Operation {
    Publish { kind: TrackKind, track: TrackId },
    AwaitSource { room: RoomId, kind: TrackKind },
    Subscribe(Address),
    Discover(Address),
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub enum ResourcePermissions {
    #[default]
    Denied,
    Grants {
        default_room: Option<RoomId>,
        grants: GrantSet,
    },
}

impl ResourcePermissions {
    pub fn permits(&self, operation: Operation) -> bool {
        let Self::Grants {
            default_room,
            grants,
        } = self
        else {
            return false;
        };
        match operation {
            Operation::Publish { kind, track } => default_room.is_some_and(|room| {
                grants.allows(
                    Action::Publish,
                    room.as_str(),
                    None,
                    Some(grant_kind(kind)),
                    Some(track.as_str()),
                )
            }),
            Operation::AwaitSource { room, kind } => {
                grants.may_subscribe(room.as_str(), grant_kind(kind))
            }
            Operation::Subscribe(address) => address.permitted(grants, Action::Subscribe),
            Operation::Discover(address) => address.permitted(grants, Action::Discover),
        }
    }

    pub fn admits_selector(&self, project: ProjectId, selector: SubscriptionSelector) -> bool {
        matches!(self,Self::Grants{grants,..} if selector.admitted(project,grants))
    }

    pub fn allows_selector_match(
        &self,
        project: ProjectId,
        selector: SubscriptionSelector,
        source_project: ProjectId,
        address: Address,
    ) -> bool {
        source_project == project
            && selector.matches(project, address)
            && self.permits(Operation::Subscribe(address))
    }
}
