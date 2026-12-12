use super::*;

mod lite;
use crate::control::controller::catalog::neighbor;
use crate::control::native::{
    ExecutionAction, ExecutionCompletion, PreparedResource, ReceiverPreparation, ResourceExecution,
    ResourcePermissions, handoff,
};
use crate::participant::policy::ReceiverExecution;
use crate::participant::signaling::SignalingProgress;
use pulsebeam_proto::state::{self as wire, codec};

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

fn install_receiver(
    actor: &mut ControllerActor,
    endpoint: &mut handoff::EndpointHandoff,
    track: &crate::track::Track,
) {
    let request = wire::ClientStateBatch {
        records: vec![wire::ClientStateRecord {
            owned: 1,
            execution: None,
            desired: Some(wire::DesiredState {
                revision: 1,
                value: Some(wire::desired_state::Value::Present(Box::new(
                    crate::control::native::fixture::audio_receiver(track.id(), "catalog-source"),
                ))),
            }),
        }],
    };
    assert!(endpoint.input(codec::encode_client(&request).unwrap()));
    actor.service_native_connections();
    let ExecutionAction::Prepare {
        work,
        resource: PreparedResource::Receiver(ReceiverPreparation::Ready(plan)),
    } = endpoint.command().unwrap().into_action()
    else {
        panic!("authoritative receiver preparation");
    };
    assert_eq!(plan.source.id(), track.id());
    if let Some(output) = endpoint.output() {
        assert!(endpoint.progress(SignalingProgress {
            sequence: output.sequence,
            cid: output.cid,
            at: pulsebeam_runtime::time::Instant::now(),
        }));
    }
    assert!(
        endpoint.fact(handoff::Fact::Completion(ExecutionCompletion {
            work,
            result: Ok(ResourceExecution::Receiver(ReceiverExecution {
                source: track.id(),
                enabled: true,
                ready: true,
                failed: false,
            })),
            released: false,
            unix_now: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        }))
    );
    actor.service_native_connections();
    let output = endpoint.output().unwrap();
    let batch = codec::decode_server(&output.bytes).unwrap();
    assert!(
        batch
            .records
            .iter()
            .any(|record| record.confirmed.as_ref().is_some_and(
                |confirmed| matches!(&confirmed.value,
            Some(wire::confirmed_state::Value::Owned(live))
                if live.execution == wire::ExecutionStatus::Installed as i32
                    && live.track == crate::control::native::track_descriptor(track))
            ))
    );
    assert!(endpoint.progress(SignalingProgress {
        sequence: output.sequence,
        cid: output.cid,
        at: pulsebeam_runtime::time::Instant::now(),
    }));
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
    register_viewer_at(actor, project, connection_id(200))
}

fn register_viewer_at(
    actor: &mut ControllerActor,
    project: crate::entity::ProjectId,
    connection: ConnectionId,
) -> (
    ParticipantId,
    ConnectionId,
    AuthorizationLease,
    handoff::EndpointHandoff,
) {
    let viewer_room = RoomId::new("viewer-room").unwrap();
    let participant = ParticipantId::new("alice").unwrap();
    let transport = actor
        .core
        .reserve_transport(ShardId::new(0), pulsebeam_runtime::time::Instant::now());
    actor
        .core
        .registry
        .commit_candidate(
            participant,
            ProjectRoomKey {
                project,
                room: viewer_room,
            },
            ShardId::new(0),
            0,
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
    let (controller, mut endpoint) = handoff::pair(connection, actor.native_ready_tx.clone());
    let mut native = StateProtocolHandler::new(
        participant,
        Some(viewer_room),
        Some(crate::control::rtp::capabilities()),
        controller,
    )
    .unwrap();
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
    assert!(endpoint.opened(handoff::Opened {
        channel: crate::media::ChannelId::from_value(0),
        at: pulsebeam_runtime::time::Instant::now()
    }));
    actor.core.registry.mark_materialized(&participant);
    (participant, connection, lease, endpoint)
}

fn publish_catalog_audio(
    actor: &mut ControllerActor,
    room_key: ProjectRoomKey,
) -> crate::track::Track {
    publish_catalog_audio_at(actor, room_key, "publisher", 0, connection_id(80))
}

fn publish_catalog_audio_at(
    actor: &mut ControllerActor,
    room_key: ProjectRoomKey,
    name: &str,
    slot: usize,
    connection: ConnectionId,
) -> crate::track::Track {
    let ProjectRoomKey { project, room } = room_key;
    let publisher = ParticipantId::new(name).unwrap();
    let transport = actor
        .core
        .reserve_transport(ShardId::new(0), pulsebeam_runtime::time::Instant::now());
    actor
        .core
        .registry
        .commit_candidate(
            publisher,
            room_key,
            ShardId::new(0),
            slot,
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
        id: connection.fixture_publication_at(
            crate::entity::TrackKind::Audio,
            "events",
            std::num::NonZeroU64::new(1).unwrap(),
        ),
        origin: publisher,
        connection_id: connection,
        track_id: Some(crate::entity::TrackId::new("events").unwrap()),
    });
    actor.handle_shard_event((ShardId::new(0), ShardEvent::TrackPublished(track.clone())));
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
    let (_, connection, _, mut endpoint) = register_viewer(&mut actor, project);
    lite::use_lite(&mut actor, connection);
    let mut request = lite::first_request();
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
                frame = Some(lite::exchange(&mut actor, &mut endpoint, &request));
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
                let page = lite::page(outcome);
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
                assert!(endpoint.output().is_none());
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
    let (_, connection, _, mut endpoint) = register_viewer(&mut actor, project);
    lite::use_lite(&mut actor, connection);
    let request = |id| wire::ControlCatalogRequest {
        query: id,
        request: id,
        ..lite::first_request()
    };
    for id in 1..=8 {
        lite::send(&endpoint, &request(id));
        actor.service_native_connections();
    }
    assert!(endpoint.output().is_none());
    lite::send(&endpoint, &request(1));
    actor.service_native_connections();
    assert!(
        endpoint.output().is_none(),
        "an identical retry must not consume a slot"
    );

    let changed = wire::ControlCatalogRequest {
        query: 99,
        ..request(1)
    };
    lite::send(&endpoint, &changed);
    actor.service_native_connections();
    lite::failure(
        lite::receive(&mut endpoint, &changed).1,
        wire::FailureCode::InvalidConfiguration,
    );

    let extra = request(9);
    lite::send(&endpoint, &extra);
    actor.service_native_connections();
    lite::failure(
        lite::receive(&mut endpoint, &extra).1,
        wire::FailureCode::CapacityExceeded,
    );

    let mut complete = std::collections::BTreeSet::new();
    for _ in 0..8 {
        service_catalog(&mut actor);
        while let Some(output) = endpoint.output() {
            let reply = datagram::decode_catalog_result(&output.bytes, datagram::MAX_CONTROL_BYTES)
                .unwrap();
            assert_eq!(reply.query, reply.request);
            let page = lite::page(reply.outcome.unwrap());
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
    // Lite may drop concurrent replies at the carrier. Lost results are read again.
    for id in (1..=9).filter(|id| !complete.contains(id)) {
        let retry = lite::page(lite::exchange(&mut actor, &mut endpoint, &request(id)).1);
        assert!(matches!(retry.progress, Some(Progress::Complete(_))));
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn neighbor_get_requires_a_live_interest_and_reads_a_filtered_owner_cut() {
    use crate::cluster::{
        REGIONAL_FRAME_BYTES,
        declarations::{Declaration, Exchange, Kind, Role},
    };
    use crate::control::controller::catalog::{neighbor, owner};
    use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, RoomDiscover, TrackKind};
    use pulsebeam_link::{LinkTime, StreamControl};
    use pulsebeam_runtime::time::Instant;
    use std::{
        collections::BTreeSet,
        num::{NonZeroU64, NonZeroUsize},
    };

    let (mut actor, _receivers) = actor_with_receivers(1);
    let room = ProjectRoomKey {
        project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
        room: RoomId::new("catalog-source").unwrap(),
    };
    let visible = publish_catalog_audio(&mut actor, room);
    let grant = Grant::new(
        vec!["*".to_owned()],
        vec![Action::Discover],
        Some("publisher".to_owned()),
        Some(TrackKind::Audio),
        Some("events".to_owned()),
    )
    .unwrap();
    let grants = GrantSet::new(vec![grant]).unwrap();
    let discover = grants.room_discover(room.room.as_str()).unwrap();
    for invalid in [
        r#"{"room":"*","filters":[{}]}"#,
        r#"{"room":"catalog-source","filters":[{"label":null}]}"#,
        r#"{"room":"catalog-source","filters":[{"allow":["publish"]}]}"#,
    ] {
        assert!(serde_json::from_str::<RoomDiscover>(invalid).is_err());
    }
    let wanted = Declaration {
        project: room.project,
        room: room.room,
        kind: Kind::Queryable,
    };
    let now = Instant::now();
    let ttl = LinkTime::from_nanos(u64::MAX);
    let limit = NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap();
    let (reader_lane, mut reader_stream) = StreamControl::new_authenticated(limit);
    let (owner_lane, mut owner_stream) = StreamControl::new_authenticated(limit);
    let mut reader = Exchange::new(Role::Edge, Role::Router);
    let mut declarations = Exchange::new(Role::Router, Role::Edge);
    reader.step(&BTreeSet::from([wanted]), |_| false, &reader_lane, ttl, now);
    let (subscription, _) = reader_stream.directions().0.recv().await.unwrap();
    assert!(declarations.receive(&subscription, now));
    declarations.step(&BTreeSet::new(), |key| key == wanted, &owner_lane, ttl, now);
    let (finalized, _) = owner_stream.directions().0.recv().await.unwrap();
    assert!(reader.receive(&finalized, now));
    let cut = reader.ready(wanted, now).filter(|cut| cut.present).unwrap();
    let send_get = |actor: &ControllerActor, interest, after: Option<&str>, revision, at| {
        let wire = neighbor::Get {
            project: room.project,
            discover: discover.clone(),
            interest,
            after: after.map(|id| ParticipantId::new(id).unwrap()),
            revision,
        }
        .encode(NonZeroU64::MIN)
        .unwrap();
        let Some(neighbor::MessageOnStream::Get(id, decoded)) = neighbor::decode(&wire) else {
            panic!("bad GET")
        };
        let wire = decoded.serve(id, actor, &declarations, at)?;
        let Some(neighbor::MessageOnStream::Reply(reply_id, decoded)) = neighbor::decode(&wire)
        else {
            panic!("bad reply")
        };
        assert_eq!(reply_id, id);
        Some(decoded)
    };
    assert!(send_get(&actor, NonZeroU64::MAX, None, None, now).is_none());
    assert!(send_get(&actor, cut.interest, None, None, cut.fresh_until).is_none());
    let get = |actor: &ControllerActor, after, revision| {
        send_get(actor, cut.interest, after, revision, now).unwrap()
    };
    let hidden = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
        id: visible.meta().connection_id.fixture_publication_at(
            crate::entity::TrackKind::Audio,
            "hidden",
            NonZeroU64::MIN,
        ),
        track_id: Some(crate::entity::TrackId::new("hidden").unwrap()),
        ..visible.meta().clone()
    });
    actor.handle_shard_event((ShardId::new(0), ShardEvent::TrackPublished(hidden)));
    let owner::NeighborWindow::Row {
        revision,
        candidate,
    } = get(&actor, None, None).unwrap()
    else {
        panic!("authorized remote row was absent");
    };
    let entry = candidate.entry.unwrap();
    assert_eq!(entry.tracks.len(), 1);
    assert_eq!(entry.tracks[0].publication_id, visible.id().as_str());
    assert!(matches!(
        get(&actor, Some(&candidate.canonical), Some(revision)),
        Ok(owner::NeighborWindow::Exhausted { .. })
    ));
    let stale = owner::Revision {
        presence: revision.presence.saturating_add(1),
        ..revision
    };
    assert!(matches!(
        get(&actor, None, Some(stale)),
        Err(pulsebeam_proto::state::FailureCode::ResourceGone)
    ));
}

async fn cross(
    from: &mut pulsebeam_link::StreamControl,
    to: &mut pulsebeam_link::StreamControl,
    hold_reply: bool,
) -> Option<Box<[u8]>> {
    let mut held = None;
    while let Some(Some((frame, _))) =
        futures_lite::future::poll_once(from.directions().0.recv()).await
    {
        if hold_reply
            && matches!(
                neighbor::decode(&frame),
                Some(neighbor::MessageOnStream::Reply(..))
            )
        {
            assert!(held.replace(frame).is_none());
        } else {
            to.directions().1.send(frame).await.unwrap();
        }
    }
    held
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn regional_get_merges_filtered_native_pages_and_fences_a_replaced_lease() {
    use crate::cluster::{REGIONAL_FRAME_BYTES, declarations::Role};
    use pulsebeam_core::identity::NodeId;
    use pulsebeam_link::StreamControl;
    use pulsebeam_runtime::time::{Instant, sleep};
    use std::num::{NonZeroU64, NonZeroUsize};

    let (mut viewer, _viewer_receivers) = actor_with_receivers(1);
    let (mut owner, _owner_receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let room = ProjectRoomKey {
        project,
        room: RoomId::new("catalog-source").unwrap(),
    };
    let (participant, connection, mut lease, mut endpoint) = register_viewer(&mut viewer, project);
    lease.revision = 2;
    lease.permissions = ResourcePermissions::Grants {
        joined_room: Some(RoomId::new("viewer-room").unwrap()),
        grants: serde_json::from_value(serde_json::json!([
            {"rooms":["viewer-room"],"allow":["join"]},
            {"rooms":["catalog-source"],"allow":["discover"],"kind":"audio","label":"events"}
        ]))
        .unwrap(),
    };
    authorize(&mut viewer, participant, connection, &lease);
    let a = publish_catalog_audio_at(&mut owner, room, "a", 0, connection_id(80));
    let b = publish_catalog_audio_at(&mut viewer, room, "b", 0, connection_id(81));
    let c = publish_catalog_audio_at(&mut owner, room, "c", 1, connection_id(82));
    let hidden = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
        id: a.meta().connection_id.fixture_publication_at(
            crate::entity::TrackKind::Audio,
            "private",
            NonZeroU64::MIN,
        ),
        track_id: Some(crate::entity::TrackId::new("private").unwrap()),
        ..a.meta().clone()
    });
    owner.handle_shard_event((ShardId::new(0), ShardEvent::TrackPublished(hidden)));
    let limit = NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap();
    let (viewer_lane, mut viewer_stream) = StreamControl::new_authenticated(limit);
    let (owner_lane, mut owner_stream) = StreamControl::new_authenticated(limit);
    viewer.install_catalog_fixture(
        NodeId::new(),
        (Role::Edge, Role::Router),
        viewer_lane,
        Instant::now(),
    );
    owner.install_catalog_fixture(
        NodeId::new(),
        (Role::Router, Role::Edge),
        owner_lane,
        Instant::now(),
    );
    let cadence = Duration::from_millis(150);
    lite::use_lite(&mut viewer, connection);
    let request = lite::first_request();
    lite::send(&endpoint, &request);
    viewer.service_native_connections();
    service_catalog(&mut viewer);
    assert!(
        endpoint.output().is_none(),
        "local rows cannot prove remote coverage"
    );

    let mut held = None;
    for _ in 0..12 {
        viewer.drive_provisioned_peers(Instant::now());
        cross(&mut viewer_stream, &mut owner_stream, false).await;
        owner.drive_provisioned_peers(Instant::now());
        if let Some(reply) = cross(&mut owner_stream, &mut viewer_stream, true).await {
            held = Some(reply);
            break;
        }
        service_catalog(&mut viewer);
        sleep(cadence).await;
    }
    let held = held.expect("owner must see the real GET");
    lease.revision = 3;
    viewer
        .core
        .registry
        .update_authorization(&participant, connection, lease.clone());
    let changed = viewer
        .native_connections
        .get_mut(&connection)
        .unwrap()
        .handler
        .model
        .authorization(i64::MAX, lease.revision, lease.permissions().clone())
        .unwrap();
    assert!(!changed, "renewal preserves the Discover filter");
    viewer_stream.directions().1.send(held).await.unwrap();
    sleep(cadence).await;
    viewer.drive_provisioned_peers(Instant::now());
    service_catalog(&mut viewer);
    lite::failure(
        lite::receive(&mut endpoint, &request).1,
        wire::FailureCode::ResourceGone,
    );
    let mut request = wire::ControlCatalogRequest {
        query: 2,
        request: 2,
        ..request
    };
    lite::send(&endpoint, &request);
    let mut publications = Vec::new();
    let mut cut = None;
    let mut complete = false;
    for _ in 0..32 {
        viewer.service_native_connections();
        service_catalog(&mut viewer);
        if let Some(output) = endpoint.output() {
            use wire::{control_catalog_page::Progress, control_catalog_record::Value};
            let result = wire::datagram::decode_catalog_result(
                &output.bytes,
                wire::datagram::MAX_CONTROL_BYTES,
            )
            .unwrap();
            if (result.query, result.request) == (request.query, request.request) {
                let page = lite::page(result.outcome.unwrap());
                assert_eq!(*cut.get_or_insert(page.view_revision), page.view_revision);
                publications.extend(page.records.into_iter().filter_map(
                    |record| match record.value {
                        Some(Value::Track(track)) => Some(track.publication_id),
                        _ => None,
                    },
                ));
                match page.progress.unwrap() {
                    Progress::Complete(_) => {
                        complete = true;
                        break;
                    }
                    Progress::NextCursor(cursor) => {
                        request.request += 1;
                        request.cursor = cursor;
                        lite::send(&endpoint, &request);
                    }
                }
            }
        }
        sleep(cadence).await;
        viewer.drive_provisioned_peers(Instant::now());
        cross(&mut viewer_stream, &mut owner_stream, false).await;
        owner.drive_provisioned_peers(Instant::now());
        cross(&mut owner_stream, &mut viewer_stream, false).await;
    }
    assert!(complete, "current authorized owners must complete the read");
    assert_eq!(
        publications,
        [a.id().as_str(), b.id().as_str(), c.id().as_str()]
    );
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn regional_merge_revalidates_a_later_head_across_window_expiry() {
    use crate::cluster::{REGIONAL_FRAME_BYTES, declarations::Role};
    use pulsebeam_core::identity::NodeId;
    use pulsebeam_link::StreamControl;
    use pulsebeam_runtime::time::{Instant, sleep};
    use std::num::NonZeroUsize;

    fn connect(
        viewer: &mut ControllerActor,
        owner: &mut ControllerActor,
    ) -> (StreamControl, StreamControl) {
        let limit = NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap();
        let (viewer_lane, viewer_stream) = StreamControl::new_authenticated(limit);
        let (owner_lane, owner_stream) = StreamControl::new_authenticated(limit);
        let now = Instant::now();
        viewer.install_catalog_fixture(NodeId::new(), (Role::Edge, Role::Router), viewer_lane, now);
        owner.install_catalog_fixture(NodeId::new(), (Role::Router, Role::Edge), owner_lane, now);
        (viewer_stream, owner_stream)
    }

    let (mut viewer, _viewer_receivers) = actor_with_receivers(1);
    let (mut earlier, _earlier_receivers) = actor_with_receivers(1);
    let (mut later, _later_receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let room = ProjectRoomKey {
        project,
        room: RoomId::new("catalog-source").unwrap(),
    };
    let (_, connection, _, mut endpoint) = register_viewer(&mut viewer, project);
    for index in 0..101 {
        publish_catalog_audio_at(
            &mut earlier,
            room,
            &format!("a{index:03}"),
            usize::from(index),
            connection_id(index + 1),
        );
    }
    publish_catalog_audio_at(&mut later, room, "z", 0, connection_id(150));
    let (mut viewer_to_earlier, mut earlier_stream) = connect(&mut viewer, &mut earlier);
    let (mut viewer_to_later, mut later_stream) = connect(&mut viewer, &mut later);
    lite::use_lite(&mut viewer, connection);
    let mut request = lite::first_request();
    lite::send(&endpoint, &request);
    let cadence = Duration::from_millis(150);
    let mut participants = Vec::new();
    let mut revision = None;
    let mut complete = false;
    for _ in 0..300 {
        viewer.service_native_connections();
        service_catalog(&mut viewer);
        if let Some(output) = endpoint.output() {
            use wire::{control_catalog_page::Progress, control_catalog_record::Value, datagram};
            let result =
                datagram::decode_catalog_result(&output.bytes, datagram::MAX_CONTROL_BYTES)
                    .unwrap();
            assert_eq!(
                (result.query, result.request),
                (request.query, request.request)
            );
            let page = lite::page(result.outcome.unwrap());
            assert_eq!(
                *revision.get_or_insert(page.view_revision),
                page.view_revision
            );
            participants.extend(
                page.records
                    .into_iter()
                    .filter_map(|record| match record.value {
                        Some(Value::Participant(participant)) => Some(participant.participant_id),
                        _ => None,
                    }),
            );
            match page.progress.unwrap() {
                Progress::Complete(_) => {
                    complete = true;
                    break;
                }
                Progress::NextCursor(cursor) => {
                    let revalidate = request.request == 1;
                    if revalidate {
                        // A continuation may not rely on the old owner windows.
                        sleep(Duration::from_secs(11)).await;
                    }
                    request.request += 1;
                    request.cursor = cursor;
                    lite::send(&endpoint, &request);
                    if revalidate {
                        viewer.service_native_connections();
                        service_catalog(&mut viewer);
                        assert!(
                            endpoint.output().is_none(),
                            "expired owner windows cannot complete a read"
                        );
                    }
                }
            }
        }
        sleep(cadence).await;
        let now = Instant::now();
        viewer.drive_provisioned_peers(now);
        cross(&mut viewer_to_earlier, &mut earlier_stream, false).await;
        cross(&mut viewer_to_later, &mut later_stream, false).await;
        earlier.drive_provisioned_peers(now);
        later.drive_provisioned_peers(now);
        cross(&mut earlier_stream, &mut viewer_to_earlier, false).await;
        cross(&mut later_stream, &mut viewer_to_later, false).await;
    }
    assert!(complete, "fresh windows over the same cut must converge");
    assert_eq!(
        participants,
        (0..101)
            .map(|i| format!("a{i:03}"))
            .chain(["z".to_owned()])
            .collect::<Vec<_>>()
    );
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn unavailable_configured_catalog_owner_is_not_covered_by_a_gateway() {
    use crate::cluster::{
        RegionTree,
        declarations::Role,
        mesh::{LinkCost, Member, Port},
    };
    use pulsebeam_core::identity::NodeId;
    use std::num::NonZeroU64;

    let (mut actor, _receivers) = actor_with_receivers(1);
    let member = |node| Member {
        node,
        generation: NonZeroU64::MIN,
    };
    let (local, gateway, owner) = (NodeId::new(), NodeId::new(), NodeId::new());
    let tree: RegionTree = serde_json::from_value(serde_json::json!({
        "regions": [
            {"name": "parent", "members": [
                {"node": gateway, "generation": 1, "role": "gateway"},
                {"node": owner, "generation": 1, "role": "router", "catalog": true}
            ]},
            {"name": "child", "parent": "parent", "members": [
                {"node": local, "generation": 1, "role": "gateway"}
            ]}
        ],
        "borders": [{"child": local, "parent": gateway}]
    }))
    .unwrap();
    actor.set_region_tree(
        member(local),
        tree,
        pulsebeam_runtime::time::Instant::now(),
        None,
    );
    let (_sender, sessions) = pulsebeam_runtime::sync::mpsc::channel(1);
    actor
        .add_regional_border(
            member(gateway),
            Port {
                sessions,
                roles: (Role::Gateway, Role::Gateway),
                #[cfg(not(feature = "sim"))]
                cost: LinkCost::Fixed(std::num::NonZeroU16::MIN),
                #[cfg(feature = "sim")]
                cost: LinkCost::Sim(crate::cluster::SimLinkCost::new(std::num::NonZeroU16::MIN)),
            },
        )
        .unwrap();
    assert!(actor.receipt_trust.is_none());
    assert!(actor.provisioned_peers.is_empty());

    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let (_, connection, _, mut endpoint) = register_viewer(&mut actor, project);
    lite::use_lite(&mut actor, connection);
    let request = lite::first_request();
    lite::send(&endpoint, &request);
    actor.service_native_connections();
    service_catalog(&mut actor);
    assert!(endpoint.output().is_none());
    pulsebeam_runtime::time::sleep(Duration::from_secs(5)).await;
    service_catalog(&mut actor);
    lite::failure(
        lite::receive(&mut endpoint, &request).1,
        wire::FailureCode::ResourceGone,
    );
    assert!(actor.catalog.current_future_interests().next().is_none());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn sibling_catalog_requeries_through_parent_and_fails_over_gateways() {
    use crate::cluster::{
        REGIONAL_FRAME_BYTES, RegionTree,
        declarations::Role,
        mesh::{LinkCost, Member, Port},
    };
    use pulsebeam_core::identity::NodeId;
    use pulsebeam_link::StreamControl;
    use pulsebeam_runtime::time::{Instant, sleep};
    use std::num::{NonZeroU64, NonZeroUsize};

    let [west, east, first, second] = std::array::from_fn(|_| NodeId::new());
    let member = |node| Member {
        node,
        generation: NonZeroU64::MIN,
    };
    let gateway = |node, catalog| serde_json::json!({"node": node, "generation": 1, "role": "gateway", "catalog": catalog});
    let tree: RegionTree = serde_json::from_value(serde_json::json!({
        "regions": [
            {"name": "parent", "members": [gateway(first, false), gateway(second, false)]},
            {"name": "west", "parent": "parent", "members": [gateway(west, false)]},
            {"name": "east", "parent": "parent", "members": [gateway(east, true)]}
        ],
        "borders": [
            {"child": west, "parent": first}, {"child": east, "parent": first},
            {"child": west, "parent": second}, {"child": east, "parent": second}
        ]
    }))
    .unwrap();
    let epoch = Instant::now();
    let make = |node| {
        let (mut actor, receivers) = actor_with_receivers(1);
        actor.set_region_tree(member(node), tree.clone(), epoch, None);
        (actor, receivers)
    };
    let (mut viewer, _viewer_rx) = make(west);
    let (mut owner, _owner_rx) = make(east);
    let (mut parent, _parent_rx) = make(first);
    let (mut standby, _standby_rx) = make(second);
    let link = |a: (&mut ControllerActor, NodeId), b: (&mut ControllerActor, NodeId)| {
        let attach = |(actor, _): (&mut ControllerActor, NodeId), peer| {
            let (lane, stream) =
                StreamControl::new_authenticated(NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap());
            let (sender, sessions) = pulsebeam_runtime::sync::mpsc::channel(1);
            assert!(sender.try_send(lane).is_ok());
            actor
                .add_regional_border(
                    member(peer),
                    Port {
                        sessions,
                        roles: (Role::Gateway, Role::Gateway),
                        #[cfg(not(feature = "sim"))]
                        cost: LinkCost::Fixed(std::num::NonZeroU16::MIN),
                        #[cfg(feature = "sim")]
                        cost: LinkCost::Sim(crate::cluster::SimLinkCost::new(
                            std::num::NonZeroU16::MIN,
                        )),
                    },
                )
                .unwrap();
            stream
        };
        let (a_node, b_node) = (a.1, b.1);
        (attach(a, b_node), attach(b, a_node))
    };
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let room = ProjectRoomKey {
        project,
        room: RoomId::new("catalog-source").unwrap(),
    };
    let (participant, connection, mut lease, mut endpoint) = register_viewer(&mut viewer, project);
    lease.revision = 2;
    lease.permissions = ResourcePermissions::Grants {
        joined_room: Some(RoomId::new("viewer-room").unwrap()),
        grants: serde_json::from_value(serde_json::json!([
            {"rooms":["viewer-room"],"allow":["join"]},
            {"rooms":["catalog-source"],"allow":["discover"]}
        ]))
        .unwrap(),
    };
    authorize(&mut viewer, participant, connection, &lease);
    lite::use_lite(&mut viewer, connection);
    let request = |id| wire::ControlCatalogRequest {
        query: id,
        request: id,
        ..lite::first_request()
    };

    async fn pump(
        actors: [&mut ControllerActor; 3],
        routes: &mut [(StreamControl, StreamControl); 2],
    ) {
        for actor in actors {
            actor.drive_regional_routing(Instant::now());
        }
        for (left, right) in routes {
            cross(left, right, false).await;
            cross(right, left, false).await;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let mut routes = [
        link((&mut viewer, west), (&mut parent, first)),
        link((&mut parent, first), (&mut owner, east)),
    ];
    fn poll(
        viewer: &mut ControllerActor,
        endpoint: &mut handoff::EndpointHandoff,
        request: &wire::ControlCatalogRequest,
    ) -> Option<wire::control_catalog_result::Outcome> {
        viewer.service_native_connections();
        service_catalog(viewer);
        endpoint.output().map(|output| {
            let result = wire::datagram::decode_catalog_result(
                &output.bytes,
                wire::datagram::MAX_CONTROL_BYTES,
            )
            .unwrap();
            assert_eq!(
                (result.query, result.request),
                (request.query, request.request)
            );
            result.outcome.unwrap()
        })
    }

    let initial = request(1);
    lite::send(&endpoint, &initial);
    let mut empty = None;
    for _ in 0..50 {
        pump([&mut viewer, &mut parent, &mut owner], &mut routes).await;
        if let Some(result) = poll(&mut viewer, &mut endpoint, &initial) {
            empty = Some(lite::page(result));
            break;
        }
    }
    let empty = empty.expect("an explicit empty owner read must complete the cut");
    assert!(empty.records.is_empty());
    assert!(matches!(
        empty.progress,
        Some(wire::control_catalog_page::Progress::Complete(_))
    ));

    let track = publish_catalog_audio(&mut owner, room);
    let assert_current = |result| {
        let page = lite::page(result);
        assert!(matches!(
            page.progress,
            Some(wire::control_catalog_page::Progress::Complete(_))
        ));
        assert!(page.records.iter().any(|record| matches!(&record.value,
            Some(wire::control_catalog_record::Value::Track(row)) if row.publication_id == track.id().as_str()
        )));
    };
    let changed = request(2);
    lite::send(&endpoint, &changed);
    let mut current = None;
    for _ in 0..50 {
        pump([&mut viewer, &mut parent, &mut owner], &mut routes).await;
        if let Some(result) = poll(&mut viewer, &mut endpoint, &changed) {
            current = Some(result);
            break;
        }
    }
    assert_current(current.expect("fresh query must see the peer-only publication"));

    drop(routes);
    sleep(Duration::from_secs(6)).await;
    let disconnected = request(3);
    lite::send(&endpoint, &disconnected);
    assert!(poll(&mut viewer, &mut endpoint, &disconnected).is_none());
    sleep(Duration::from_secs(5)).await;
    lite::failure(
        poll(&mut viewer, &mut endpoint, &disconnected).expect("bounded read must end"),
        wire::FailureCode::ResourceGone,
    );
    let mut alternate = [
        link((&mut viewer, west), (&mut standby, second)),
        link((&mut standby, second), (&mut owner, east)),
    ];
    let restored = request(4);
    lite::send(&endpoint, &restored);
    let mut recovered = None;
    for _ in 0..50 {
        pump([&mut viewer, &mut standby, &mut owner], &mut alternate).await;
        if let Some(result) = poll(&mut viewer, &mut endpoint, &restored) {
            recovered = Some(result);
            break;
        }
    }
    assert_current(recovered.expect("reread through standby must see the publication"));
    assert!(
        viewer.receipt_trust.is_none()
            && parent.receipt_trust.is_none()
            && standby.receipt_trust.is_none()
    );
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn watch_reconciles_delayed_scoped_readiness_and_expired_coverage() {
    use crate::control::controller::catalog::{CurrentFuture, owner, responders};
    use pulsebeam_core::identity::NodeId;
    use pulsebeam_runtime::time::Instant;
    use std::num::NonZeroU64;

    let (mut actor, _receivers) = actor_with_receivers(1);
    let (mut owner_actor, _owner_receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let (_, connection, lease, mut endpoint) = register_viewer(&mut actor, project);
    let read_scope = responders::ReadScope {
        room: ProjectRoomKey {
            project,
            room: RoomId::new("catalog-source").unwrap(),
        },
        viewer: connection,
        authorization: lease.revision,
    };
    let track = publish_catalog_audio(&mut owner_actor, read_scope.room);
    let remote =
        owner::RoomQuery::authorized(&owner_actor, read_scope, lease.permissions()).unwrap();
    let peer = (NodeId::new(), NonZeroU64::MIN);
    use responders::Observation::Ready;
    let drive = |actor: &mut ControllerActor, observations: &[responders::Observation<'_>]| {
        let mut catalog = std::mem::take(&mut actor.catalog);
        catalog.service_with_coverage(actor, &[peer], observations);
        actor.catalog = catalog;
    };

    lite::use_lite(&mut actor, connection);
    let request = lite::first_request();
    lite::send(&endpoint, &request);
    actor.service_native_connections();
    drive(&mut actor, &[]);
    assert!(endpoint.output().is_none());
    let interest = actor.catalog.current_future_interests().next().unwrap();
    assert!(
        interest
            == (CurrentFuture {
                watch_id: request.request,
                scope: read_scope
            })
    );
    assert_eq!(actor.catalog.current_future_interests().count(), 1);

    let interval = Duration::from_secs(5);
    let reply = responders::Reply {
        peer,
        declaration: responders::DeclarationId {
            stream: NonZeroU64::MIN,
            interest: NonZeroU64::MIN,
            changed_at: NonZeroU64::MIN,
        },
        fresh_until: Instant::now().checked_add(interval).unwrap(),
        view: &remote,
    };
    let stale_interest = CurrentFuture {
        scope: responders::ReadScope {
            authorization: read_scope.authorization + 1,
            ..read_scope
        },
        ..interest
    };
    assert!(!actor.catalog.notify_gap(stale_interest));
    assert!(actor.catalog.notify(interest));
    drive(&mut actor, &[Ready(reply)]);
    let complete = lite::page(lite::receive(&mut endpoint, &request).1);
    assert!(matches!(
        complete.progress,
        Some(wire::control_catalog_page::Progress::Complete(_))
    ));
    assert!(complete.records.iter().any(|row| matches!(&row.value, Some(wire::control_catalog_record::Value::Track(value)) if value.publication_id == track.id().as_str())));
    assert!(!actor.catalog.notify(interest));

    pulsebeam_runtime::time::sleep(interval).await;
    let next = wire::ControlCatalogRequest {
        query: 2,
        request: 2,
        ..request
    };
    lite::send(&endpoint, &next);
    actor.service_native_connections();
    drive(&mut actor, &[Ready(reply)]);
    assert!(endpoint.output().is_none());

    let renewed = responders::Reply {
        declaration: responders::DeclarationId {
            changed_at: NonZeroU64::new(2).unwrap(),
            ..reply.declaration
        },
        fresh_until: Instant::now().checked_add(interval).unwrap(),
        ..reply
    };
    assert!(actor.catalog.notify(CurrentFuture {
        watch_id: next.request,
        ..interest
    }));
    drive(&mut actor, &[Ready(renewed)]);
    let recovered = lite::page(lite::receive(&mut endpoint, &next).1);
    assert!(matches!(
        recovered.progress,
        Some(wire::control_catalog_page::Progress::Complete(_))
    ));
    assert!(recovered.view_revision > complete.view_revision);
    assert_eq!(recovered.records, complete.records);
    assert_eq!(actor.catalog.current_future_interests().count(), 0);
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
        let transport = actor
            .core
            .reserve_transport(ShardId::new(0), pulsebeam_runtime::time::Instant::now());
        actor
            .core
            .registry
            .commit_candidate(
                participant,
                ProjectRoomKey {
                    project,
                    room: source_room,
                },
                ShardId::new(0),
                usize::from(index).saturating_sub(1),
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
    actor.core.registry.mark_materialized(&publisher);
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
        id: publisher_connection.fixture_publication_at(
            crate::entity::TrackKind::Audio,
            "events",
            std::num::NonZeroU64::new(1).unwrap(),
        ),
        origin: publisher,
        connection_id: publisher_connection,
        track_id: Some(crate::entity::TrackId::new("events").unwrap()),
    });
    let (participant, connection, mut lease, mut endpoint) = register_viewer(&mut actor, project);
    actor.handle_shard_event((ShardId::new(0), ShardEvent::TrackPublished(track.clone())));
    // Establish a named receiver before the first catalog cut exists.
    install_receiver(&mut actor, &mut endpoint, &track);
    actor
        .native_connections
        .get_mut(&connection)
        .unwrap()
        .handler
        .use_web(&pulsebeam_proto::native_lite::WebResourceBootstrap {
            generation: std::num::NonZeroU64::MIN,
            media_packet_bytes: std::num::NonZeroU16::new(1200).unwrap(),
            profiles: Vec::new(),
        })
        .unwrap();

    use wire::{
        control_catalog_page::Progress, control_catalog_record::Value,
        control_catalog_result::Outcome, datagram,
    };
    fn read(
        actor: &mut ControllerActor,
        endpoint: &mut handoff::EndpointHandoff,
        request: &wire::ControlCatalogRequest,
    ) -> Outcome {
        lite::send(endpoint, request);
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
        ..lite::first_request()
    };
    let collect = |actor: &mut ControllerActor,
                   endpoint: &mut handoff::EndpointHandoff,
                   mut request: wire::ControlCatalogRequest| {
        let mut participants = Vec::new();
        let mut publications = Vec::new();
        let mut cut = None;
        for _ in 0..32 {
            let page = lite::page(read(actor, endpoint, &request));
            assert_eq!(*cut.get_or_insert(page.view_revision), page.view_revision);
            assert!(page.records.len() <= datagram::MAX_CATALOG_ROWS);
            for record in page.records {
                match record.value.unwrap() {
                    Value::Participant(row) => participants.push(row.participant_id),
                    Value::Track(row) => publications.push(row.publication_id),
                }
            }
            match page.progress.unwrap() {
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
    let first = lite::page(read(&mut actor, &mut endpoint, &first_request(40)));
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
    lite::failure(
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
    lite::failure(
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
    let ExecutionAction::Retire(scope) = endpoint.command().unwrap().into_action() else {
        panic!("Subscribe loss must retire the receiver");
    };
    assert_eq!(scope.binding, 1);
    assert_eq!(scope.authorization, 4);
    if let Some(output) = endpoint.output() {
        let batch = codec::decode_server(&output.bytes).unwrap();
        assert!(batch.records.iter().all(|record| !matches!(
            record.key.as_ref().and_then(|key| key.key.as_ref()),
            Some(wire::resource_key::Key::Owned(1))
        )));
        assert!(endpoint.progress(SignalingProgress {
            sequence: output.sequence,
            cid: output.cid,
            at: pulsebeam_runtime::time::Instant::now(),
        }));
    }
    assert!(endpoint.fact(handoff::Fact::Resource(
        crate::participant::policy::ResourceObservation::Released { binding: 1 }
    )));
    actor.service_native_connections();
    assert_eq!(
        collect(&mut actor, &mut endpoint, first_request(160)).0,
        ordered
    );
    assert!(endpoint.command().is_none());
}
