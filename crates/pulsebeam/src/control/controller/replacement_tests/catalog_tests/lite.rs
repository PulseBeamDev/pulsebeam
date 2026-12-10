use super::*;
use crate::control::controller::catalog::{owner, responders};
use pulsebeam_core::identity::NodeId;
use pulsebeam_runtime::time::{Instant, sleep};
use std::{collections::BTreeSet, num::NonZeroU64};
use wire::{
    control_catalog_page::Progress, control_catalog_record::Value, control_catalog_result::Outcome,
    datagram,
};

fn use_lite(actor: &mut ControllerActor, connection: ConnectionId) {
    actor
        .native_connections
        .get_mut(&connection)
        .unwrap()
        .handler
        .use_lite(
            NonZeroU64::MIN,
            &pulsebeam_proto::native_lite::ProfileTable::new(Vec::new()).unwrap(),
        )
        .unwrap();
}

fn send(endpoint: &handoff::EndpointHandoff, request: &wire::ControlCatalogRequest) {
    assert!(
        endpoint
            .input(datagram::encode_catalog_request(request, datagram::MAX_CONTROL_BYTES).unwrap())
    );
}

fn receive(
    endpoint: &mut handoff::EndpointHandoff,
    request: &wire::ControlCatalogRequest,
) -> (Vec<u8>, Outcome) {
    let output = endpoint.output().expect("one standalone catalog reply");
    assert!(endpoint.output().is_none());
    let result =
        datagram::decode_catalog_result(&output.bytes, datagram::MAX_CONTROL_BYTES).unwrap();
    assert_eq!(
        (result.query, result.request),
        (request.query, request.request)
    );
    (output.bytes, result.outcome.unwrap())
}

fn exchange(
    actor: &mut ControllerActor,
    endpoint: &mut handoff::EndpointHandoff,
    request: &wire::ControlCatalogRequest,
) -> (Vec<u8>, Outcome) {
    send(endpoint, request);
    actor.service_native_connections();
    service_catalog(actor);
    receive(endpoint, request)
}

fn page(outcome: Outcome) -> wire::ControlCatalogPage {
    let Outcome::Page(page) = outcome else {
        panic!("unexpected {outcome:?}");
    };
    page
}

fn failure(outcome: Outcome, expected: wire::FailureCode) {
    assert!(matches!(outcome, Outcome::Failure(failure) if failure.code() == expected));
}

fn source_room(project: crate::entity::ProjectId) -> ProjectRoomKey {
    ProjectRoomKey {
        project,
        room: RoomId::new("catalog-source").unwrap(),
    }
}

fn first_request() -> wire::ControlCatalogRequest {
    wire::ControlCatalogRequest {
        query: 1,
        request: 1,
        room: "catalog-source".into(),
        cursor: Vec::new(),
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn lite_catalog_retries_and_paginates_one_coherent_cut() {
    let (mut actor, _receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let (participant, connection, lease, mut endpoint) = register_viewer(&mut actor, project);
    use_lite(&mut actor, connection);
    let room = source_room(project);
    let first = publish_catalog_audio(&mut actor, room);
    let mut expected = BTreeSet::from([first.id().as_str()]);
    for i in 0..18 {
        let name = format!("events-{i:02}");
        let mut meta = first.meta().clone();
        meta.id = meta.connection_id.fixture_publication_at(
            crate::entity::TrackKind::Audio,
            &name,
            NonZeroU64::MIN,
        );
        meta.track_id = Some(crate::entity::TrackId::new(&name).unwrap());
        let track = crate::control::native::fixture::audio_track(meta);
        expected.insert(track.id().as_str());
        actor.handle_shard_event((ShardId::new(0), ShardEvent::TrackPublished(track)));
    }
    let mut request = first_request();
    let (first_bytes, first) = exchange(&mut actor, &mut endpoint, &request);
    let changed = wire::ControlCatalogRequest {
        query: 5,
        ..request.clone()
    };
    failure(
        exchange(&mut actor, &mut endpoint, &changed).1,
        wire::FailureCode::InvalidConfiguration,
    );
    // Treat the first result as lost. Repeating the same datagram does not mint
    // a new view, re-scan rows, or allocate a different continuation token.
    let (retry_bytes, _) = exchange(&mut actor, &mut endpoint, &request);
    assert_eq!(retry_bytes, first_bytes);
    let mut page_one = page(first);
    assert!(matches!(page_one.progress, Some(Progress::NextCursor(_))));
    let view = page_one.view_revision;
    let mut publications = BTreeSet::new();
    let mut participants = BTreeSet::new();
    let mut complete = false;
    for _ in 0..18 {
        assert_eq!(page_one.view_revision, view);
        for record in page_one.records {
            match record.value.unwrap() {
                Value::Participant(value) => assert!(participants.insert(value.participant_id)),
                Value::Track(value) => assert!(publications.insert(value.publication_id)),
            }
        }
        match page_one.progress.unwrap() {
            Progress::Complete(_) => {
                complete = true;
                break;
            }
            Progress::NextCursor(cursor) => {
                request.cursor = cursor;
                request.request = request.request.saturating_add(1);
                page_one = page(exchange(&mut actor, &mut endpoint, &request).1);
            }
        }
    }
    assert!(complete);
    assert_eq!(publications, expected);
    assert_eq!(participants, BTreeSet::from(["publisher".to_owned()]));
    // A delayed retry cannot replace a page that already consumed its cursor.
    failure(
        exchange(&mut actor, &mut endpoint, &first_request()).1,
        wire::FailureCode::ResourceGone,
    );
    let mut first = wire::ControlCatalogRequest {
        query: 20,
        request: 20,
        ..first_request()
    };
    let read_cursor = |actor: &mut ControllerActor,
                       endpoint: &mut handoff::EndpointHandoff,
                       request: &wire::ControlCatalogRequest| {
        let Progress::NextCursor(cursor) =
            page(exchange(actor, endpoint, request).1).progress.unwrap()
        else {
            panic!("fixture must span pages");
        };
        cursor
    };
    let mut continuation = wire::ControlCatalogRequest {
        request: 30,
        cursor: read_cursor(&mut actor, &mut endpoint, &first),
        ..first.clone()
    };
    continuation.query = 3;
    failure(
        exchange(&mut actor, &mut endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    first.query = 21;
    first.request = 21;
    read_cursor(&mut actor, &mut endpoint, &first);
    publish_catalog_audio_at(&mut actor, room, "new-publisher", 1, connection_id(81));
    continuation.query = 20;
    continuation.request = 31;
    failure(
        exchange(&mut actor, &mut endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    failure(
        exchange(&mut actor, &mut endpoint, &first).1,
        wire::FailureCode::ResourceGone,
    );

    let successor = connection_id(201);
    first.query = 22;
    first.request = 22;
    continuation.query = first.query;
    continuation.request = 32;
    continuation.cursor = read_cursor(&mut actor, &mut endpoint, &first);
    actor.remove_incarnation(participant, connection);
    let (_, _, mut narrower, mut successor_endpoint) =
        register_viewer_at(&mut actor, project, successor);
    use_lite(&mut actor, successor);
    failure(
        exchange(&mut actor, &mut successor_endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    let fresh = page(exchange(&mut actor, &mut successor_endpoint, &first_request()).1);
    assert!(fresh.view_revision > view && !fresh.records.is_empty());
    narrower.revision = lease.revision.saturating_add(1);
    narrower.permissions = source_permissions(&["subscribe"]);
    authorize(&mut actor, participant, successor, &narrower);
    // Even a retry of a cached result must pass the current Discover grant.
    failure(
        exchange(&mut actor, &mut successor_endpoint, &first_request()).1,
        wire::FailureCode::PermissionDenied,
    );
    assert!(endpoint.output().is_none());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn lite_catalog_never_completes_without_fresh_scoped_coverage() {
    let (mut actor, _receivers) = actor_with_receivers(1);
    let (mut remote_owner, _remote_receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let (_, connection, lease, mut endpoint) = register_viewer(&mut actor, project);
    use_lite(&mut actor, connection);
    let scope = responders::ReadScope {
        room: source_room(project),
        viewer: connection,
        authorization: lease.revision,
    };
    let track = publish_catalog_audio(&mut remote_owner, scope.room);
    let remote = owner::RoomQuery::authorized(&remote_owner, scope, lease.permissions()).unwrap();
    let peer = (NodeId::new(), NonZeroU64::MIN);
    let drive = |actor: &mut ControllerActor, observations: &[responders::Observation<'_>]| {
        actor.service_native_connections();
        let mut catalog = std::mem::take(&mut actor.catalog);
        catalog.service_with_coverage(actor, &[peer], observations);
        actor.catalog = catalog;
    };
    let reply = |fresh_until| {
        responders::Observation::Ready(responders::Reply {
            peer,
            declaration: responders::DeclarationId {
                stream: NonZeroU64::MIN,
                interest: NonZeroU64::MIN,
                changed_at: NonZeroU64::MIN,
            },
            fresh_until,
            view: &remote,
        })
    };
    let request = first_request();
    send(&endpoint, &request);
    drive(&mut actor, &[reply(Instant::now())]);
    assert!(endpoint.output().is_none());
    send(&endpoint, &request);
    drive(&mut actor, &[]);
    assert!(endpoint.output().is_none());
    sleep(Duration::from_secs(5)).await;
    drive(&mut actor, &[]);
    failure(
        receive(&mut endpoint, &request).1,
        wire::FailureCode::InternalFailure,
    );
    assert!(actor.catalog.current_future_interests().next().is_none());

    let fresh_request = wire::ControlCatalogRequest {
        query: 2,
        request: 2,
        ..request
    };
    send(&endpoint, &fresh_request);
    drive(
        &mut actor,
        &[reply(
            Instant::now().checked_add(Duration::from_secs(1)).unwrap(),
        )],
    );
    let page = page(receive(&mut endpoint, &fresh_request).1);
    assert!(matches!(page.progress, Some(Progress::Complete(_))));
    assert!(page.records.iter().any(|row| matches!(&row.value, Some(Value::Track(value)) if value.publication_id == track.id().as_str())));
}
