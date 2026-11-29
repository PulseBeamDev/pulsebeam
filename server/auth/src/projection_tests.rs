#![allow(clippy::unwrap_used, clippy::panic, clippy::arithmetic_side_effects)]

use pulsebeam_core::{
    auth::{
        DEVELOPMENT_PROJECT_ID, GrantRequest, VerifiedPrincipal,
        grants::{Action, TrackKind},
    },
    identity::{ParticipantId, RoomId},
};
use serde_json::Value;

fn signed_grant_allows(claims: &Value, request: &GrantRequest<'_>) -> bool {
    let action = match request.action {
        Action::Join => "join",
        Action::Publish => "publish",
        Action::Discover => "discover",
        Action::Subscribe => "subscribe",
    };
    let kind = request.kind.map(|kind| match kind {
        TrackKind::Audio => "audio",
        TrackKind::Video => "video",
        TrackKind::Data => "data",
    });
    claims["grants"].as_array().unwrap().iter().any(|grant| {
        let room = request.room.as_str();
        grant["allow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == action)
            && grant["rooms"].as_array().unwrap().iter().any(|item| {
                let pattern = item.as_str().unwrap();
                pattern == "*"
                    || pattern == room
                    || pattern.strip_suffix("/*").is_some_and(|prefix| {
                        room.strip_prefix(prefix)
                            .is_some_and(|tail| tail.starts_with('/'))
                    })
            })
            && [
                ("participant", request.target_participant),
                ("kind", kind),
                ("label", request.label),
            ]
            .into_iter()
            .all(|(key, requested)| {
                grant
                    .get(key)
                    .is_none_or(|filter| filter.as_str() == requested)
            })
    })
}

pub(super) fn check_signed_projection(
    name: &str,
    principal: &VerifiedPrincipal,
    claims: &Value,
    selected_room: RoomId,
) {
    let project = claims["iss"].as_str().unwrap().parse().unwrap();
    let subject = ParticipantId::new(claims["sub"].as_str().unwrap()).unwrap();
    let exp = claims["exp"].as_u64().unwrap();
    let jti = claims["jti"].as_str().unwrap();
    let other_room = RoomId::new("Other_Room").unwrap();
    let other_subject = ParticipantId::new("Other_Subject").unwrap();
    assert_ne!(other_room, selected_room);
    assert_ne!(other_subject, subject);
    assert_ne!(*DEVELOPMENT_PROJECT_ID, project);

    let join = GrantRequest {
        project_id: project,
        subject: &subject,
        room: &selected_room,
        action: Action::Join,
        target_participant: None,
        kind: None,
        label: None,
    };
    let roomless = principal.clone().authorize_presence(None).unwrap();
    let bound = principal.clone().authorize_room(selected_room);
    assert_eq!(bound.is_ok(), signed_grant_allows(claims, &join), "{name}");
    assert_eq!(
        principal.clone().authorize_room(other_room).is_ok(),
        signed_grant_allows(
            claims,
            &GrantRequest {
                room: &other_room,
                ..join
            }
        ),
        "{name}: different room admission",
    );
    for (binding, authorization) in std::iter::once((None, roomless)).chain(
        bound
            .ok()
            .map(|authorization| (Some(selected_room), authorization)),
    ) {
        assert_eq!(authorization.project_id, project, "{name}");
        assert_eq!(authorization.participant_id, subject, "{name}");
        assert_eq!(authorization.room_id, binding, "{name}");
        assert_eq!(authorization.expiry.unix_seconds(), exp, "{name}");
        assert_eq!(authorization.token_id.to_string(), jti, "{name}");
        assert_eq!(
            serde_json::to_value(&authorization.grants).unwrap(),
            claims["grants"],
            "{name}"
        );

        for room in [&selected_room, &other_room] {
            for action in [
                Action::Join,
                Action::Publish,
                Action::Discover,
                Action::Subscribe,
            ] {
                let check = |request: GrantRequest<'_>, now| {
                    let expected = request.project_id == project
                        && *request.subject == subject
                        && binding.is_none_or(|bound| bound == *request.room)
                        && now < exp
                        && signed_grant_allows(claims, &request);
                    assert_eq!(
                        authorization.allows_scoped(&request, now),
                        expected,
                        "{name}: {request:?} at {now}, bound to {binding:?}"
                    );
                };
                // Include each signed filter tuple, then independently alter
                // or omit each component. In particular the publisher filter
                // in filtered-grants does not match the credential subject.
                let request = GrantRequest {
                    room,
                    action,
                    ..join
                };
                check(request, exp - 1);
                for grant in claims["grants"].as_array().unwrap() {
                    let filtered = GrantRequest {
                        target_participant: grant["participant"].as_str(),
                        kind: match grant["kind"].as_str() {
                            Some("audio") => Some(TrackKind::Audio),
                            Some("video") => Some(TrackKind::Video),
                            Some("data") => Some(TrackKind::Data),
                            None => None,
                            Some(other) => panic!("unknown signed kind: {other}"),
                        },
                        label: grant["label"].as_str(),
                        ..request
                    };
                    for query in [
                        filtered,
                        GrantRequest {
                            project_id: *DEVELOPMENT_PROJECT_ID,
                            ..filtered
                        },
                        GrantRequest {
                            subject: &other_subject,
                            ..filtered
                        },
                        GrantRequest {
                            target_participant: Some(other_subject.as_str()),
                            ..filtered
                        },
                        GrantRequest {
                            target_participant: None,
                            ..filtered
                        },
                        GrantRequest {
                            kind: Some(TrackKind::Audio),
                            ..filtered
                        },
                        GrantRequest {
                            kind: None,
                            ..filtered
                        },
                        GrantRequest {
                            label: Some("different-label"),
                            ..filtered
                        },
                        GrantRequest {
                            label: None,
                            ..filtered
                        },
                    ] {
                        check(query, exp - 1);
                    }
                    check(filtered, exp);
                    if let Some(after) = exp.checked_add(1) {
                        check(filtered, after);
                    }
                }
            }
        }
    }
}
