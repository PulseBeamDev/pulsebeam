use super::*;

#[cfg(feature = "transport-conformance")]
mod member;
mod native;
use crate::control::native::{ResourcePermissions, handoff};
use pulsebeam_proto::state as wire;

fn service_catalog(actor: &mut ControllerActor) {
    let mut catalog = std::mem::take(&mut actor.catalog);
    catalog.service(actor);
    actor.catalog = catalog;
}

fn source_permissions(allow: &[&str]) -> ResourcePermissions {
    ResourcePermissions::Grants {
        joined_room: Some(RoomId::new("viewer-room").unwrap()),
        grants: serde_json::from_value(serde_json::json!([
            {"rooms":["viewer-room"],"allow":["join"]},
            {"rooms":["catalog-source"],"allow":allow}
        ]))
        .unwrap(),
    }
}

fn authorize(
    actor: &mut ControllerActor,
    participant: ParticipantId,
    connection: ConnectionId,
    lease: &AuthorizationLease,
) {
    actor
        .core
        .registry
        .update_authorization(&participant, connection, lease.clone());
    let native = &mut actor
        .native_connections
        .get_mut(&connection)
        .unwrap()
        .handler;
    assert!(
        native
            .model
            .authorization(i64::MAX, lease.revision, lease.permissions().clone())
            .unwrap()
    );
    assert!(native.handoff.schedule());
}

fn register_viewer(
    actor: &mut ControllerActor,
    project: crate::entity::ProjectId,
) -> (
    ParticipantId,
    ConnectionId,
    AuthorizationLease,
    handoff::EndpointHandoff,
) {
    register_viewer_at(actor, project, connection_id(200), native::resources())
}

fn register_viewer_at(
    actor: &mut ControllerActor,
    project: crate::entity::ProjectId,
    connection: ConnectionId,
    resources: DatagramResources,
) -> (
    ParticipantId,
    ConnectionId,
    AuthorizationLease,
    handoff::EndpointHandoff,
) {
    let viewer_room = RoomId::new("viewer-room").unwrap();
    let participant = ParticipantId::new("alice").unwrap();
    let transport = actor.core.reserve_transport(SocketId::new(0));
    actor
        .core
        .registry
        .commit_candidate(
            participant,
            ProjectRoomKey {
                project,
                room: viewer_room,
            },
            transport,
            connection,
            SignalingProtocol::State,
        )
        .unwrap();
    let mut lease = authorization_lease(
        u64::MAX,
        UNIX_EPOCH,
        pulsebeam_runtime::time::Instant::now(),
        "viewer-room",
        viewer_room,
        participant,
    );
    lease.authority.project_id = project;
    lease.permissions = source_permissions(&["discover", "subscribe"]);
    actor
        .core
        .registry
        .update_authorization(&participant, connection, lease.clone());
    let (controller, endpoint) = handoff::pair(
        connection,
        actor.native_ready_tx.clone(),
        crate::entity::fixture_authorization_expiry(),
    );
    let mut native = StateProtocolHandler::new(
        participant,
        Some(viewer_room),
        Some(crate::control::rtp::capabilities()),
        controller,
        resources,
    );
    native
        .model
        .authorization(i64::MAX, 1, lease.permissions().clone())
        .unwrap();
    actor.native_connections.insert(
        connection,
        NativeService {
            handler: native,
            deadline: None,
        },
    );
    (participant, connection, lease, endpoint)
}

fn publish_catalog_audio(
    actor: &mut ControllerActor,
    room_key: ProjectRoomKey,
) -> crate::track::Track {
    publish_catalog_audio_at(actor, room_key, "publisher", connection_id(80))
}

fn publish_catalog_audio_at(
    actor: &mut ControllerActor,
    room_key: ProjectRoomKey,
    name: &str,
    connection: ConnectionId,
) -> crate::track::Track {
    let ProjectRoomKey { project, room } = room_key;
    let publisher = ParticipantId::new(name).unwrap();
    let transport = actor.core.reserve_transport(SocketId::new(0));
    actor
        .core
        .registry
        .commit_candidate(
            publisher,
            room_key,
            transport,
            connection,
            SignalingProtocol::State,
        )
        .unwrap();
    let mut lease = authorization_lease(
        u64::MAX,
        UNIX_EPOCH,
        pulsebeam_runtime::time::Instant::now(),
        "catalog-source",
        room,
        publisher,
    );
    lease.authority.project_id = project;
    actor
        .core
        .registry
        .update_authorization(&publisher, connection, lease);
    let track = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
        room: room_key,
        id: crate::entity::fixture_publication_at(
            connection,
            crate::entity::TrackKind::Audio,
            "events",
            std::num::NonZeroU64::new(1).unwrap(),
        ),
        origin: publisher,
        connection_id: connection,
        track_id: Some(crate::entity::TrackId::new("events").unwrap()),
    });
    actor.handle_endpoint_event((connection, EndpointEvent::TrackPublished(track.clone())));
    track
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn empty_catalog_recovers_a_lost_first_publisher_wake() {
    use std::{fs, path::PathBuf};
    use wire::{control_catalog_page::Progress, control_catalog_record::Value, datagram};

    let replay = std::env::var_os("PULSEBEAM_CATALOG_REPLAY_DIR").map(PathBuf::from);
    let schedule = replay.as_ref().map_or_else(
        || "init\ninitial_page_1\npublish_first\nlose_wake\ninitial_page_2\nperiodic_requery\nquery_page_1\nquery_page_2\n".into(),
        |dir| fs::read_to_string(dir.join("schedule.txt")).unwrap(),
    );
    let (mut actor, _receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let room = RoomId::new("catalog-source").unwrap();
    let room_key = ProjectRoomKey { project, room };
    let (_, _, _, mut endpoint) = register_viewer(&mut actor, project);
    let mut request = native::first_request();
    let mut frame = None;
    let mut track = None;
    let mut initial = None;
    let mut current = None;
    for action in schedule.lines() {
        match action {
            "init" => {
                if let Some(dir) = &replay {
                    request = datagram::decode_catalog_request(
                        &fs::read(dir.join("open.frame")).unwrap(),
                        datagram::MAX_CONTROL_BYTES,
                    )
                    .unwrap();
                }
            }
            "initial_page_1" | "query_page_1" => {
                assert!(frame.is_none());
                frame = Some(native::exchange(&mut actor, &mut endpoint, &request));
            }
            "publish_first" => {
                assert!(frame.is_some() && initial.is_none() && track.is_none());
                track = Some(publish_catalog_audio(&mut actor, room_key));
            }
            "lose_wake" | "coalesce_wake" => {
                assert!(track.is_some());
                // Consume the changed stamp without scheduling work. For coalescence
                // the already staged original cut still owns the pending output.
                actor.catalog.skip_change_wake(
                    actor.core.registry.catalog_version(),
                    actor.lifecycle.catalog_version(),
                );
            }
            "initial_page_2" | "query_page_2" => {
                let (bytes, outcome) = frame.take().expect("staged cut");
                let page = native::page(outcome);
                assert!(matches!(page.progress, Some(Progress::Complete(_))));
                if action == "initial_page_2" {
                    assert!(track.is_some() && page.records.is_empty());
                    initial = Some(page.view_revision);
                } else {
                    assert!(page.view_revision > initial.unwrap());
                    let [presence, publication] = page.records.as_slice() else {
                        panic!("expected exactly one publisher and one publication")
                    };
                    assert!(
                        matches!(&presence.value, Some(Value::Participant(row)) if row.participant_id == "publisher")
                    );
                    assert!(
                        matches!(&publication.value, Some(Value::Track(row)) if row.publication_id == track.as_ref().unwrap().id().as_str())
                    );
                    current = Some(page.view_revision);
                }
                if let Some(dir) = &replay {
                    fs::write(dir.join(format!("{action}.frame")), bytes).unwrap();
                }
            }
            "periodic_requery" => {
                assert!(initial.is_some() && frame.is_none());
                // The server must not retain the read or emit an unsolicited page.
                actor.service_native_connections();
                service_catalog(&mut actor);
                assert!(!actor.catalog.has_work());
                assert!(endpoint.output_datagram().is_none());
                request.request = request.request.checked_add(1).unwrap();
                request.query = request.request;
            }
            _ => panic!("unmapped catalog action {action}"),
        }
    }
    let (initial, current) = (initial.unwrap(), current.unwrap());
    if let Some(dir) = replay {
        fs::write(
            dir.join("server-cut.txt"),
            format!("{initial}\n{current}\n{}\n", track.unwrap().id().as_str()),
        )
        .unwrap();
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn catalog_query_capacity_refuses_only_excess_work() {
    use wire::{control_catalog_page::Progress, datagram};
    let (mut actor, _receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let (_, _, _, mut endpoint) = register_viewer(&mut actor, project);
    let request = |id| wire::ControlCatalogRequest {
        query: id,
        request: id,
        ..native::first_request()
    };
    for id in 1..=8 {
        native::send(&endpoint, &request(id));
        actor.service_native_connections();
    }
    assert!(endpoint.output_datagram().is_none());
    native::send(&endpoint, &request(1));
    actor.service_native_connections();
    assert!(
        endpoint.output_datagram().is_none(),
        "an identical retry must not consume a slot"
    );

    let changed = wire::ControlCatalogRequest {
        query: 99,
        ..request(1)
    };
    native::send(&endpoint, &changed);
    actor.service_native_connections();
    native::failure(
        native::receive(&mut endpoint, &changed).1,
        wire::FailureCode::InvalidConfiguration,
    );

    let extra = request(9);
    native::send(&endpoint, &extra);
    actor.service_native_connections();
    native::failure(
        native::receive(&mut endpoint, &extra).1,
        wire::FailureCode::CapacityExceeded,
    );

    let mut complete = std::collections::BTreeSet::new();
    for _ in 0..8 {
        service_catalog(&mut actor);
        while let Some(output) = endpoint.output_datagram() {
            let reply =
                datagram::decode_catalog_result(&output, datagram::MAX_CONTROL_BYTES).unwrap();
            assert_eq!(reply.query, reply.request);
            let page = native::page(reply.outcome.unwrap());
            assert!(matches!(page.progress, Some(Progress::Complete(_))));
            assert!(complete.insert(reply.request));
        }
        if complete.len() == 8 {
            break;
        }
    }
    assert!(
        !complete.is_empty(),
        "refusing extra work must not close admitted reads"
    );
    // Native may drop concurrent replies at the carrier. Lost results are read again.
    for id in (1..=9).filter(|id| !complete.contains(id)) {
        let retry = native::page(native::exchange(&mut actor, &mut endpoint, &request(id)).1);
        assert!(matches!(retry.progress, Some(Progress::Complete(_))));
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn catalog_paginates_presence_independently_of_known_source_subscription() {
    let (mut actor, _receivers) = actor_with_receivers(1);
    // Match the legacy project used by the Native unit-test source-room resolver.
    let project = crate::entity::ProjectId::from_bytes([
        0x01, 0x8f, 0x4f, 0x7c, 0x20, 0x00, 0x70, 0x00, 0x80, 0x00, 0, 0, 0, 0, 0, 1,
    ]);
    let source_room = RoomId::new("catalog-source").unwrap();
    let mut ordered = Vec::new();
    for index in 1..=80u8 {
        let external = crate::entity::ParticipantId::new(&format!("presence-{index}")).unwrap();
        let participant = external;
        let transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .core
            .registry
            .commit_candidate(
                participant,
                ProjectRoomKey {
                    project,
                    room: source_room,
                },
                transport,
                connection_id(index),
                SignalingProtocol::State,
            )
            .unwrap();
        ordered.push(participant.as_str().to_owned());
    }
    ordered.sort();
    let publisher = ordered.last().unwrap().parse::<ParticipantId>().unwrap();
    let publisher_connection = actor
        .core
        .registry
        .get_participant(&publisher)
        .unwrap()
        .connection_id;
    let mut publisher_lease = authorization_lease(
        u64::MAX,
        UNIX_EPOCH,
        pulsebeam_runtime::time::Instant::now(),
        "catalog-source",
        source_room,
        publisher,
    );
    publisher_lease.authority.project_id = project;
    actor
        .core
        .registry
        .update_authorization(&publisher, publisher_connection, publisher_lease);
    let track = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
        room: crate::entity::ProjectRoomKey {
            project,
            room: source_room,
        },
        id: crate::entity::fixture_publication_at(
            publisher_connection,
            crate::entity::TrackKind::Audio,
            "events",
            std::num::NonZeroU64::new(1).unwrap(),
        ),
        origin: publisher,
        connection_id: publisher_connection,
        track_id: Some(crate::entity::TrackId::new("events").unwrap()),
    });
    let (participant, connection, mut lease, mut endpoint) = register_viewer_at(
        &mut actor,
        project,
        connection_id(200),
        receiver_resources(),
    );
    actor.handle_endpoint_event((
        publisher_connection,
        EndpointEvent::TrackPublished(track.clone()),
    ));
    // Establish a named receiver before the first catalog cut exists.
    request_receiver(&mut actor, &endpoint, &receiver_request(&track));
    confirm_receiver(&mut actor, &mut endpoint, &track);

    use wire::{
        control_catalog_page::Progress, control_catalog_record::Value,
        control_catalog_result::Outcome, datagram,
    };
    fn read(
        actor: &mut ControllerActor,
        endpoint: &mut handoff::EndpointHandoff,
        request: &wire::ControlCatalogRequest,
    ) -> Outcome {
        native::send(endpoint, request);
        for _ in 0..64 {
            actor.service_native_connections();
            service_catalog(actor);
            if let Some(payload) = endpoint.output_datagram() {
                let result =
                    datagram::decode_catalog_result(&payload, datagram::MAX_CONTROL_BYTES).unwrap();
                assert_eq!(
                    (result.query, result.request),
                    (request.query, request.request)
                );
                return result.outcome.unwrap();
            }
        }
        panic!("catalog request did not resolve");
    }
    let first_request = |query| wire::ControlCatalogRequest {
        query,
        request: query,
        ..native::first_request()
    };
    let collect = |actor: &mut ControllerActor,
                   endpoint: &mut handoff::EndpointHandoff,
                   mut request: wire::ControlCatalogRequest| {
        let mut participants = Vec::new();
        let mut publications = Vec::new();
        let mut cut = None;
        for _ in 0..32 {
            let page = native::page(read(actor, endpoint, &request));
            assert_eq!(*cut.get_or_insert(page.view_revision), page.view_revision);
            assert!(page.records.len() <= datagram::MAX_CATALOG_ROWS);
            for record in page.records {
                match record.value.unwrap() {
                    Value::Participant(row) => participants.push(row.participant_id),
                    Value::Track(row) => publications.push(row.publication_id),
                }
            }
            match page.progress.unwrap() {
                Progress::CoverageUnavailable(_) => panic!("missing catalog boot"),
                Progress::Complete(_) => return (participants, publications),
                Progress::NextCursor(cursor) => {
                    request.request += 1;
                    request.cursor = cursor;
                }
            }
        }
        panic!("catalog cut did not complete");
    };
    let (present, publications) = collect(&mut actor, &mut endpoint, first_request(1));
    assert_eq!(present, ordered);
    assert_eq!(publications, [track.id().as_str()]);
    let first = native::page(read(&mut actor, &mut endpoint, &first_request(40)));
    let Progress::NextCursor(old_cursor) = first.progress.unwrap() else {
        panic!("presence set must span pages");
    };
    let removed = ordered.remove(0).parse::<ParticipantId>().unwrap();
    let incarnation = actor
        .core
        .registry
        .get_participant(&removed)
        .unwrap()
        .connection_id;
    actor
        .core
        .registry
        .remove_incarnation(&removed, incarnation)
        .unwrap();
    let continuation = wire::ControlCatalogRequest {
        request: 41,
        cursor: old_cursor,
        ..first_request(40)
    };
    native::failure(
        read(&mut actor, &mut endpoint, &continuation),
        wire::FailureCode::ResourceGone,
    );
    assert_eq!(
        collect(&mut actor, &mut endpoint, first_request(50)).0,
        ordered
    );

    lease.revision = 2;
    lease.permissions = source_permissions(&["subscribe"]);
    authorize(&mut actor, participant, connection, &lease);
    native::failure(
        read(&mut actor, &mut endpoint, &first_request(100)),
        wire::FailureCode::PermissionDenied,
    );
    assert!(
        endpoint.command().is_none(),
        "Discover loss must not retire the receiver"
    );

    lease.revision = 3;
    lease.permissions = source_permissions(&["discover", "subscribe"]);
    authorize(&mut actor, participant, connection, &lease);
    assert_eq!(
        collect(&mut actor, &mut endpoint, first_request(120)).1,
        [track.id().as_str()]
    );
    assert!(
        endpoint.command().is_none(),
        "restoring Discover must not recreate the receiver"
    );

    lease.revision = 4;
    lease.permissions = source_permissions(&["discover"]);
    authorize(&mut actor, participant, connection, &lease);
    actor.service_native_connections();
    finish_receiver_revocation(&mut actor, &mut endpoint, 4);
    assert_eq!(
        collect(&mut actor, &mut endpoint, first_request(160)).0,
        ordered
    );
    assert!(endpoint.command().is_none());
}
