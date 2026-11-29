#![allow(dead_code)]

#[path = "projection.rs"]
mod projection;

// The production projection treats IDs as opaque equality keys and the grant
// set as an opaque value plus a predicate. Model those ports, not JWT parsing
// or the grant matcher. The server contract exercises the concrete ports.
mod identity {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub struct ProjectId(pub u8);
    #[derive(Clone, Copy, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub struct ParticipantId(pub u8);
    #[derive(Clone, Copy, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub struct RoomId(pub bool);
    impl RoomId {
        pub fn as_str(&self) -> &str {
            if self.0 { "b" } else { "a" }
        }
    }
}

mod grants {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub enum Action {
        Join,
        Publish,
        Discover,
        Subscribe,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub enum TrackKind {
        Audio,
        Video,
        Data,
    }

    #[derive(Clone, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub struct GrantSet {
        pub join_a: bool,
        pub join_b: bool,
        // One symbolic non-join grant is enough to distinguish any forwarded
        // query from one with a different action, room, or filter value.
        pub other: Option<Permission>,
        pub opaque: u32,
    }

    #[derive(Clone, Debug, PartialEq, Eq, kani::Arbitrary)]
    pub struct Permission {
        pub room: bool,
        pub action: Action,
        pub target: Option<bool>,
        pub kind: Option<TrackKind>,
        pub label: Option<bool>,
    }

    pub fn text(value: bool) -> &'static str {
        if value { "b" } else { "a" }
    }

    impl GrantSet {
        pub fn allows(
            &self,
            action: Action,
            room: &str,
            target: Option<&str>,
            kind: Option<TrackKind>,
            label: Option<&str>,
        ) -> bool {
            if action == Action::Join {
                return (room == "a" && self.join_a) || (room == "b" && self.join_b);
            }
            self.other.as_ref().is_some_and(|grant| {
                grant.action == action
                    && room == text(grant.room)
                    && grant
                        .target
                        .is_none_or(|filter| target == Some(text(filter)))
                    && grant.kind.is_none_or(|filter| kind == Some(filter))
                    && grant.label.is_none_or(|filter| label == Some(text(filter)))
            })
        }
    }
}

use grants::{Action, GrantSet, TrackKind};
use identity::{ParticipantId, ProjectId, RoomId};
use projection::{AuthorizationExpiry, GrantRequest, VerifiedAuthorization, VerifiedPrincipal};

#[derive(Clone, Copy, Debug, PartialEq, Eq, kani::Arbitrary)]
struct TokenId(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoomAuthorizationError {
    Denied,
}

#[derive(Clone, Copy, PartialEq, Eq, kani::Arbitrary)]
enum Projection {
    Fresh(RoomId),
    Roomless,
    Existing(Option<RoomId>),
}

#[kani::proof]
#[kani::unwind(6)]
fn preserves_grant_scope() {
    let (project_id, participant_id, token_id, exp, grants): (_, _, _, u64, GrantSet) = kani::any();
    let principal = VerifiedPrincipal {
        project_id,
        participant_id,
        token_id,
        expiry: AuthorizationExpiry::from_unix_seconds(exp),
        grants: grants.clone(),
    };
    let projection: Projection = kani::any();
    let (prior_project, prior_subject, prior_token, prior_exp, prior_grants) = kani::any();
    let can_join = |room: RoomId| if room.0 { grants.join_b } else { grants.join_a };
    let (projected, binding, accepted) = match projection {
        Projection::Fresh(room) => (principal.authorize_room(room), Some(room), can_join(room)),
        Projection::Roomless => (principal.authorize_presence(None), None, true),
        Projection::Existing(room_id) => (
            principal.authorize_existing(&VerifiedAuthorization {
                project_id: prior_project,
                room_id,
                participant_id: prior_subject,
                token_id: prior_token,
                expiry: AuthorizationExpiry::from_unix_seconds(prior_exp),
                grants: prior_grants,
            }),
            room_id,
            project_id == prior_project && participant_id == prior_subject,
        ),
    };
    assert!(projected.is_ok() == accepted, "projection acceptance");
    kani::cover!(
        !accepted && matches!(projection, Projection::Fresh(_)),
        "fresh join denied"
    );
    kani::cover!(
        !accepted && matches!(projection, Projection::Existing(_)),
        "existing identity denied"
    );
    if let Ok(projected) = projected {
        assert!(
            projected.project_id == project_id
                && projected.participant_id == participant_id
                && projected.token_id == token_id
                && projected.expiry.unix_seconds() == exp
                && projected.grants == grants
                && projected.room_id == binding,
            "projection preserves credential and binding",
        );
        kani::cover!(
            matches!(projection, Projection::Existing(Some(room)) if !can_join(room)),
            "renewal removes join"
        );
        kani::cover!(
            matches!(projection, Projection::Roomless),
            "roomless presence"
        );

        let (query_project, subject, room, action, target, kind, label, now): (
            ProjectId,
            ParticipantId,
            RoomId,
            Action,
            Option<bool>,
            Option<TrackKind>,
            Option<bool>,
            u64,
        ) = kani::any();
        let request = GrantRequest {
            project_id: query_project,
            subject: &subject,
            room: &room,
            action,
            target_participant: target.map(grants::text),
            kind,
            label: label.map(grants::text),
        };
        let matching_grant = if action == Action::Join {
            can_join(room)
        } else if let Some(grant) = grants.other {
            grant.action == action
                && grant.room == room.0
                && (grant.target.is_none() || grant.target == target)
                && (grant.kind.is_none() || grant.kind == kind)
                && (grant.label.is_none() || grant.label == label)
        } else {
            false
        };
        let within_identity = query_project == project_id && subject == participant_id;
        let within_room = binding.is_none() || binding == Some(room);
        let live = now < exp;
        let expected = within_identity && within_room && live && matching_grant;
        let query_time = if cfg!(grant_projection_wrong_scope) {
            now.saturating_sub(1)
        } else {
            now
        };
        let actual = projected.allows_scoped(&request, query_time);
        kani::cover!(
            expected && matches!(projection, Projection::Fresh(_)) && action != Action::Join,
            "bound non-join allowed"
        );
        kani::cover!(
            within_identity && !within_room && live && matching_grant,
            "room binding decisive"
        );
        kani::cover!(
            within_identity && within_room && now == exp && matching_grant,
            "expiry boundary decisive"
        );
        assert!(!actual || expected, "scope does not widen");
        assert!(!expected || actual, "scoped grants are not discarded");
    }
}
