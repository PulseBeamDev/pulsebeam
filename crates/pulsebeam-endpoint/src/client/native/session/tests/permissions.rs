use super::*;
use crate::client::native::{PreparedResource, ReceiverPreparation};
use crate::client::policy::ResourceObservation;
use crate::client::track::TrackMeta;
use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, TrackKind as GrantKind};
use pulsebeam_core::identity::{ConnectionId, ParticipantId, RoomId, TrackKind};
use wire::control_result::Outcome;

pub(super) fn permissions(
    action: Action,
    participant: Option<&str>,
    label: Option<&str>,
) -> ResourcePermissions {
    ResourcePermissions::Grants {
        default_room: Some(RoomId::new("room").unwrap()),
        grants: GrantSet::new(vec![
            Grant::new(
                vec!["room".into()],
                vec![action],
                participant.map(str::to_owned),
                Some(if action == Action::Subscribe {
                    GrantKind::Audio
                } else {
                    GrantKind::Data
                }),
                label.map(str::to_owned),
            )
            .unwrap(),
        ])
        .unwrap(),
    }
}

pub(super) fn settle_sweep(model: &mut NativeSession) -> Vec<ExecutionCommand> {
    let mut commands = Vec::new();
    for _ in 0..32 {
        if !model.revocation_pending() {
            return commands;
        }
        commands.extend(model.service_revocations(SELECT_WORK).unwrap());
    }
    panic!("bounded permission sweep did not settle")
}

#[test]
fn reduced_permissions_fence_pending_and_installed_resources_before_absence() {
    let mut model = datagrams(5);
    assert!(settle_sweep(&mut model).is_empty());
    admit(&mut model, 1, publication("keep", true));
    admit(&mut model, 2, publication("drop", true));
    assert!(resolve(&mut model, 3, 1, publication("pending", true), 100).is_none());
    let stale = model.take_preparation().unwrap().unwrap();
    let stale_value = live(&model, &stale);
    model
        .authorization(10_000, 2, permissions(Action::Publish, None, Some("keep")))
        .unwrap();
    assert!(model.preparation_spec(&stale).is_none());
    assert!(model.service_revocations(0).unwrap().is_empty());
    assert!(!model.rows[&Key::Owned(2)].owned.as_ref().unwrap().retired);
    assert!(!model.complete(stale, Ok(stale_value.clone()), 100).unwrap());
    let resumed = model.take_preparation().unwrap().unwrap();
    assert_eq!(resumed.reference, 3);
    let denied = model
        .prepare_execution(&resumed, 100, None, |_| {
            panic!("denied publication must not resolve a source")
        })
        .unwrap()
        .unwrap();
    let mut commands = vec![denied];
    commands.extend(settle_sweep(&mut model));
    let mut scopes: Vec<_> = commands
        .into_iter()
        .map(|command| match command.into_action() {
            ExecutionAction::Retire(scope) => scope,
            _ => panic!("retirement fence required"),
        })
        .collect();
    scopes.sort_by_key(|scope| scope.binding);
    assert_eq!(
        scopes.iter().map(|scope| scope.binding).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert!(
        scopes
            .iter()
            .all(|scope| scope.authorization == 2 && scope.sequence > stale.scope().sequence)
    );
    assert!(!model.rows[&Key::Owned(1)].owned.as_ref().unwrap().retired);
    assert!(matches!(
        model.rows[&Key::Owned(2)].value.value,
        Some(wire::confirmed_state::Value::Owned(_))
    ));
    assert!(
        model
            .publications
            .contains_key(&(wire::TrackKind::Data as i32, "drop".into()))
    );
    assert!(!model.complete(stale, Ok(stale_value), 100).unwrap());
    for scope in scopes {
        assert!(model.control_result(scope.binding, 100).is_none());
        model
            .observe_resource(ResourceObservation::StorageReleased {
                binding: scope.binding,
                sequence: scope.sequence,
            })
            .unwrap();
        assert!(
            model.rows[&Key::Owned(scope.binding)]
                .owned
                .as_ref()
                .unwrap()
                .cutoff_pending
        );
        model
            .observe_resource(ResourceObservation::Released {
                binding: scope.binding,
            })
            .unwrap();
        assert!(!model.rows.contains_key(&Key::Owned(scope.binding)));
        assert!(
            matches!(model.control_result(scope.binding,100).unwrap().outcome,Some(Outcome::Gone(error)) if error.code()==wire::FailureCode::PermissionDenied)
        );
    }
    assert!(
        !model
            .publications
            .contains_key(&(wire::TrackKind::Data as i32, "drop".into()))
    );
    assert!(
        matches!(resolve(&mut model,4,1,publication("denied",true),100).unwrap().outcome,Some(Outcome::Failure(error)) if error.code()==wire::FailureCode::PermissionDenied)
    );
    assert!(!model.rows.contains_key(&Key::Owned(4)));
    let restored = permissions(Action::Publish, None, None);
    let Some(wire::resource_spec::Declaration::Publication(mut raw)) =
        publication("camera", true).declaration
    else {
        panic!("publication")
    };
    let Some(wire::publication_spec::Kind::Data(data)) = &mut raw.kind else {
        panic!("data")
    };
    data.opaque = Some(wire::OpaqueOptions {
        require_descriptor: true,
        refreshable: true,
        ..Default::default()
    });
    assert!(operation::publication(&raw).is_some_and(|op| restored.permits(op)));
    for stock in [
        wire::publication_spec::Kind::Video(Default::default()),
        wire::publication_spec::Kind::Audio(Default::default()),
    ] {
        raw.kind = Some(stock);
        assert!(!operation::publication(&raw).is_some_and(|op| restored.permits(op)));
    }
    model.authorization(10_000, 3, restored.clone()).unwrap();
    model
        .authorization(10_000, 2, crate::client::native::fixture::permissions())
        .unwrap();
    assert!(model.permissions == restored);
    assert!(settle_sweep(&mut model).is_empty());
    assert!(
        matches!(resolve(&mut model,2,2,publication("drop",true),100).unwrap().outcome,Some(Outcome::Gone(error)) if error.code()==wire::FailureCode::PermissionDenied)
    );
    admit(&mut model, 5, publication("drop", true));
}

#[test]
fn subscriptions_require_resolved_filters_but_no_discovery_projection() {
    let connection = ConnectionId::new();
    let id = crate::client::track::test_utils::fixture_publication_at(
        connection,
        TrackKind::Audio,
        "allowed",
        std::num::NonZeroU64::new(1).unwrap(),
    );
    let spec = |id: pulsebeam_core::identity::PublicationKey| {
        crate::client::native::fixture::audio_receiver(id, "room")
    };
    for (external, label, allowed) in [
        ("publisher", "allowed", true),
        ("other", "allowed", false),
        ("publisher", "other", false),
    ] {
        let mut model = datagrams(1);
        model
            .authorization(
                10_000,
                2,
                permissions(Action::Subscribe, Some("publisher"), Some("allowed")),
            )
            .unwrap();
        assert!(settle_sweep(&mut model).is_empty());
        let id = crate::client::track::test_utils::fixture_publication_at(
            connection,
            TrackKind::Audio,
            label,
            std::num::NonZeroU64::new(1).unwrap(),
        );
        assert!(resolve(&mut model, 1, 1, spec(id), 100).is_none());
        let work = model.take_preparation().unwrap().unwrap();
        let track = crate::client::native::fixture::audio_track(TrackMeta {
            room: crate::client::track::ProjectRoomKey::fixture(RoomId::new("room").unwrap()),
            id,
            origin: ParticipantId::new(external).unwrap(),
            connection_id: connection,
            track_id: Some(pulsebeam_core::identity::TrackId::new(label).unwrap()),
        });
        let command = model
            .prepare_execution(
                &work,
                100,
                Some(&crate::client::rtp::capabilities()),
                |_| Some(&track),
            )
            .unwrap()
            .unwrap();
        if allowed {
            assert!(matches!(
                command.into_action(),
                ExecutionAction::Prepare {
                    resource: PreparedResource::Receiver(ReceiverPreparation::Ready(_)),
                    ..
                }
            ));
            assert!(
                model.rows[&Key::Owned(1)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .receiver_source
                    .is_some()
            );
        } else {
            assert!(matches!(command.into_action(), ExecutionAction::Retire(_)));
            assert!(
                model.rows[&Key::Owned(1)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .receiver_source
                    .is_none()
            );
            assert!(
                model.rows[&Key::Owned(1)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .cutoff_pending
            );
            model
                .observe_resource(ResourceObservation::Released { binding: 1 })
                .unwrap();
            assert!(!model.rows.contains_key(&Key::Owned(1)));
            assert!(
                matches!(model.control_result(1,100).unwrap().outcome,Some(Outcome::Gone(error)) if error.code()==wire::FailureCode::PermissionDenied)
            );
        }
    }
    let mut model = datagrams(1);
    model
        .authorization(
            10_000,
            2,
            permissions(Action::Discover, Some("publisher"), Some("allowed")),
        )
        .unwrap();
    assert!(
        matches!(resolve(&mut model,1,1,spec(id),100).unwrap().outcome,Some(Outcome::Failure(error)) if error.code()==wire::FailureCode::PermissionDenied)
    );
    assert!(model.take_preparation().unwrap().is_none());
    assert!(model.source_waits.is_empty());
}

#[test]
fn permission_sweeps_are_bounded_and_new_revisions_do_not_starve_the_tail() {
    let mut model = datagrams(MAX_PUBLICATIONS);
    let tail = u64::try_from(MAX_PUBLICATIONS).unwrap();
    for reference in 1..=tail {
        admit(
            &mut model,
            reference,
            publication(&format!("track-{reference}"), true),
        );
    }
    assert!(settle_sweep(&mut model).is_empty());
    let mut retired = Vec::new();
    for revision in 2..10 {
        let scope = if revision % 2 == 0 {
            ResourcePermissions::Denied
        } else {
            permissions(Action::Discover, None, None)
        };
        model.authorization(10_000, revision, scope).unwrap();
        let commands = model.service_revocations(SELECT_WORK).unwrap();
        assert!(commands.len() <= SELECT_WORK);
        for command in commands {
            let ExecutionAction::Retire(scope) = command.into_action() else {
                panic!("retirement")
            };
            assert_eq!(scope.authorization, revision);
            retired.push(scope.binding);
        }
        if revision == 2 {
            assert!(!retired.is_empty() && retired.len() < MAX_PUBLICATIONS);
        }
        if retired.last() == Some(&tail) {
            break;
        }
    }
    assert_eq!(retired, (1..=tail).collect::<Vec<_>>());
    assert!(settle_sweep(&mut model).is_empty());
    assert!(
        model.rows[&Key::Owned(tail)]
            .owned
            .as_ref()
            .unwrap()
            .cutoff_pending
    );
    assert!(model.control_result(tail, 100).is_none());
}
