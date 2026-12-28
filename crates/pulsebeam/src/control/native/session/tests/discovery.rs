use super::*;
use crate::control::native::ExecutionCompletion;
use crate::entity::{ConnectionId, ParticipantId, RoomId, TrackKind};
use crate::participant::policy::ReceiverExecution;
use crate::track::TrackMeta;
use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, TrackKind as GrantKind};

fn scope(
    actions: Vec<Action>,
    kind: Option<GrantKind>,
    label: Option<&str>,
) -> ResourcePermissions {
    ResourcePermissions::Grants {
        default_room: Some(RoomId::new("room").unwrap()),
        grants: GrantSet::new(vec![
            Grant::new(
                vec!["room".into()],
                actions,
                Some("publisher".into()),
                kind,
                label.map(str::to_owned),
            )
            .unwrap(),
        ])
        .unwrap(),
    }
}

#[test]
fn withdrawing_discovery_preserves_the_exact_authorized_receiver() {
    let mut model = datagrams(1);
    let publisher = ParticipantId::new("publisher").unwrap();
    assert!(permissions::settle_sweep(&mut model).is_empty());
    let connection = ConnectionId::new();
    let track = crate::control::native::fixture::audio_track(TrackMeta {
        room: crate::entity::ProjectRoomKey::fixture(RoomId::new("room").unwrap()),
        id: crate::entity::fixture_publication(connection, TrackKind::Audio, "allowed"),
        origin: publisher,
        connection_id: connection,
        track_id: Some(crate::entity::TrackId::new("allowed").unwrap()),
    });
    let target = track.id();
    let spec = crate::control::native::fixture::audio_receiver(target, "room");
    assert!(resolve(&mut model, 1, 1, spec, 100).is_none());
    let work = model.take_preparation().unwrap().unwrap();
    model
        .prepare_execution(
            &work,
            100,
            Some(&pulsebeam_endpoint::client::rtp::capabilities()),
            |_| Some(&track),
        )
        .unwrap()
        .unwrap();
    model
        .observe_completion(ExecutionCompletion {
            work,
            result: Ok(ResourceExecution::Receiver(ReceiverExecution {
                source: target,
                enabled: true,
                ready: true,
            })),
            released: false,
            unix_now: 100,
        })
        .unwrap();
    let live = model.control_result(1, 100).unwrap();
    assert!(
        matches!(&live.outcome,Some(wire::control_result::Outcome::Live(value)) if value.publication_id==target.as_str())
    );
    let discover = |model: &NativeSession| {
        model
            .permissions
            .permits(pulsebeam_app::policy::Operation::Discover(
                crate::control::topology::named_track(&track)
                    .unwrap()
                    .in_project(track.meta().room.project)
                    .address(),
            ))
    };
    assert!(discover(&model));
    model
        .authorization(
            10_000,
            2,
            scope(
                vec![Action::Subscribe],
                Some(GrantKind::Audio),
                Some("allowed"),
            ),
        )
        .unwrap();
    assert!(!discover(&model));
    assert_eq!(model.control_result(1, 100).unwrap(), live);
    assert!(permissions::settle_sweep(&mut model).is_empty());
    assert!(model.wants_media(1));
    let replacement =
        crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Audio, "allowed");
    model
        .observe_resource(crate::participant::policy::ResourceObservation::Receiver {
            binding: 1,
            execution: ReceiverExecution {
                source: replacement,
                enabled: true,
                ready: false,
            },
        })
        .unwrap();
    assert_eq!(model.control_result(1, 100).unwrap(), live);
    model
        .authorization(
            10_000,
            3,
            scope(
                vec![Action::Discover],
                Some(GrantKind::Audio),
                Some("allowed"),
            ),
        )
        .unwrap();
    assert!(discover(&model));
    assert!(!model.wants_media(1));
    assert!(model.take_lookup_changes().eq([(1, None, None)]));
    assert!(model.control_result(1, 100).is_none());
    let commands = permissions::settle_sweep(&mut model);
    assert!(
        matches!(commands.as_slice(),[command] if matches!(command.action,ExecutionAction::Retire(_)))
    );
}
