use super::*;
use pulsebeam_runtime::time::sleep;
use std::{collections::BTreeSet, num::NonZeroU64};
use wire::{
    control_catalog_page::Progress, control_catalog_record::Value, control_catalog_result::Outcome,
    datagram,
};

pub(super) fn resources() -> DatagramResources {
    DatagramResources::native(
        NonZeroU64::MIN,
        &pulsebeam_proto::native::ProfileTable::new(Vec::new()).unwrap(),
    )
    .unwrap()
}

pub(super) fn send(endpoint: &handoff::EndpointHandoff, request: &wire::ControlCatalogRequest) {
    assert!(
        endpoint.input_datagram(
            &datagram::encode_catalog_request(request, datagram::MAX_CONTROL_BYTES).unwrap()
        ) == pulsebeam_endpoint::client::native::handoff::InputStatus::Queued
    );
}

pub(super) fn receive(
    endpoint: &mut handoff::EndpointHandoff,
    request: &wire::ControlCatalogRequest,
) -> (Vec<u8>, Outcome) {
    let output = endpoint
        .output_datagram()
        .expect("one standalone catalog reply");
    assert!(endpoint.output_datagram().is_none());
    let result = datagram::decode_catalog_result(&output, datagram::MAX_CONTROL_BYTES).unwrap();
    assert_eq!(
        (result.query, result.request),
        (request.query, request.request)
    );
    (output, result.outcome.unwrap())
}

pub(super) fn exchange(
    actor: &mut ControllerActor,
    endpoint: &mut handoff::EndpointHandoff,
    request: &wire::ControlCatalogRequest,
) -> (Vec<u8>, Outcome) {
    send(endpoint, request);
    actor.service_native_connections();
    service_catalog(actor);
    receive(endpoint, request)
}

pub(super) fn page(outcome: Outcome) -> wire::ControlCatalogPage {
    let Outcome::Page(page) = outcome else {
        panic!("unexpected {outcome:?}");
    };
    page
}

pub(super) fn failure(outcome: Outcome, expected: wire::FailureCode) {
    assert!(matches!(outcome, Outcome::Failure(failure) if failure.code() == expected));
}

fn source_room(project: crate::entity::ProjectId) -> ProjectRoomKey {
    ProjectRoomKey {
        project,
        room: RoomId::new("catalog-source").unwrap(),
    }
}

pub(super) fn first_request() -> wire::ControlCatalogRequest {
    wire::ControlCatalogRequest {
        query: 1,
        request: 1,
        room: "catalog-source".into(),
        cursor: Vec::new(),
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn native_catalog_retries_and_paginates_one_coherent_cut() {
    let (mut actor, _receivers) = actor_with_receivers(1);
    let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
    let (participant, connection, lease, mut endpoint) = register_viewer(&mut actor, project);
    let room = source_room(project);
    let first = publish_catalog_audio(&mut actor, room);
    let mut expected = BTreeSet::from([first.id().as_str()]);
    for i in 0..18 {
        let name = format!("events-{i:02}");
        let mut meta = first.meta().clone();
        meta.id = crate::entity::fixture_publication_at(
            meta.connection_id,
            crate::entity::TrackKind::Audio,
            &name,
            NonZeroU64::MIN,
        );
        meta.track_id = Some(crate::entity::TrackId::new(&name).unwrap());
        let track = pulsebeam_endpoint::client::native::fixture::audio_track(meta);
        expected.insert(track.id().as_str());
        actor.handle_endpoint_event((
            track.meta().connection_id,
            EndpointEvent::TrackPublished(track),
        ));
    }
    let mut request = first_request();
    // Treat the first response as lost; the retried request has to scan without a retained reply.
    let first = page(exchange(&mut actor, &mut endpoint, &request).1);
    let mut page_one = page(exchange(&mut actor, &mut endpoint, &request).1);
    assert_eq!(page_one.records, first.records);
    assert!(page_one.view_revision > first.view_revision);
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
            Progress::CoverageUnavailable(_) => panic!("missing catalog boot"),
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
    // The server retains no response history. The reader discards this old request identity.
    assert!(page(exchange(&mut actor, &mut endpoint, &first_request()).1).view_revision > view);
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
    continuation.query = 20;
    let mut modified = continuation.clone();
    *modified.cursor.last_mut().unwrap() ^= 1;
    failure(
        exchange(&mut actor, &mut endpoint, &modified).1,
        wire::FailureCode::ResourceGone,
    );
    first.query = 21;
    first.request = 21;
    let previous_view = page(exchange(&mut actor, &mut endpoint, &first).1).view_revision;
    publish_catalog_audio_at(&mut actor, room, "new-publisher", connection_id(81));
    continuation.query = 20;
    continuation.request = 31;
    failure(
        exchange(&mut actor, &mut endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    assert!(page(exchange(&mut actor, &mut endpoint, &first).1).view_revision > previous_view);

    let successor = connection_id(201);
    first.query = 22;
    first.request = 22;
    continuation.query = first.query;
    continuation.request = 32;
    continuation.cursor = read_cursor(&mut actor, &mut endpoint, &first);
    sleep(Duration::from_secs(60)).await;
    failure(
        exchange(&mut actor, &mut endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    continuation.cursor = read_cursor(&mut actor, &mut endpoint, &first);
    let mut renewed = lease.clone();
    renewed.revision = lease.revision.checked_add(1).unwrap();
    authorize(&mut actor, participant, connection, &renewed);
    failure(
        exchange(&mut actor, &mut endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    continuation.cursor = read_cursor(&mut actor, &mut endpoint, &first);
    actor.remove_incarnation(participant, connection);
    let (_, _, mut narrower, mut successor_endpoint) =
        register_viewer_at(&mut actor, project, successor, resources());
    failure(
        exchange(&mut actor, &mut successor_endpoint, &continuation).1,
        wire::FailureCode::ResourceGone,
    );
    let fresh = page(exchange(&mut actor, &mut successor_endpoint, &first_request()).1);
    assert!(fresh.view_revision > view && !fresh.records.is_empty());
    narrower.revision = lease.revision.saturating_add(1);
    narrower.permissions = source_permissions(&["subscribe"]);
    authorize(&mut actor, participant, successor, &narrower);
    // A first-page retry must pass the current Discover grant.
    failure(
        exchange(&mut actor, &mut successor_endpoint, &first_request()).1,
        wire::FailureCode::PermissionDenied,
    );
    assert!(endpoint.output_datagram().is_none());
}
