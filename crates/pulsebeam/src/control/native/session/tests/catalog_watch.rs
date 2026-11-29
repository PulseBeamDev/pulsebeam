use super::*;

fn page(session: &mut NativeSession, id: u64, revision: u64) {
    session
        .replace_catalog(
            id,
            revision,
            vec![wire::CatalogPageRecord {
                watch_id: id,
                room: "room".into(),
                revision,
                complete: true,
                ..Default::default()
            }],
        )
        .unwrap();
}

fn watched_session() -> NativeSession {
    let mut session = session();
    drain(&mut session);
    for id in 1..=2 {
        session
            .catalog
            .input(wire::CatalogClientRecord {
                command: Some(wire::catalog_client_record::Command::Open(
                    wire::CatalogPageRequest {
                        watch_id: id,
                        room: "room".into(),
                        participant_limit: 100,
                        cursor: Vec::new(),
                    },
                )),
            })
            .unwrap();
        page(&mut session, id, 1);
    }
    session
}

#[test]
fn unsent_replacement_preserves_other_watch_fragments_and_resource_ack_accounting() {
    let mut session = watched_session();
    session
        .authorization(20_000, 2, ResourcePermissions::RoomBound)
        .unwrap();
    for id in 1..=2 {
        page(&mut session, id, 2);
    }
    let selected = output(&mut session).unwrap();
    assert_eq!(selected.catalog_records.len(), 2);
    assert!(!selected.records.is_empty());
    let old_sequence = session.pending.as_ref().unwrap().sequence;
    page(&mut session, 1, 3);
    assert!(session.pending.is_none());
    let replacement = output(&mut session).unwrap();
    assert!(session.pending.as_ref().unwrap().sequence > old_sequence);
    let mut revisions = replacement
        .catalog_records
        .iter()
        .map(|record| {
            let Some(wire::catalog_server_record::Response::Page(page)) = &record.response else {
                panic!("page expected")
            };
            (page.watch_id, page.revision)
        })
        .collect::<Vec<_>>();
    revisions.sort();
    assert_eq!(revisions, vec![(1, 3), (2, 2)]);
    assert_eq!(replacement.records, selected.records);
    commit_sent(&mut session);
    assert!(
        drain(&mut session)
            .iter()
            .all(|batch| batch.catalog_records.is_empty())
    );
    assert!(!session.needs_poll());
}

#[test]
fn authorization_invalidates_serialized_unsent_pages_before_failure_exposure() {
    let mut session = watched_session();
    assert_eq!(output(&mut session).unwrap().catalog_records.len(), 2);
    session
        .authorization(20_000, 2, ResourcePermissions::Denied)
        .unwrap();
    assert!(session.pending.is_none());
    for id in 1..=2 {
        session
            .fail_catalog(id, wire::FailureCode::PermissionDenied)
            .unwrap();
    }
    let batches = drain(&mut session);
    let mut failures = 0;
    for record in batches.into_iter().flat_map(|batch| batch.catalog_records) {
        let Some(wire::catalog_server_record::Response::Error(error)) = record.response else {
            panic!("revocation exposed serialized old-authority metadata")
        };
        assert_eq!(
            error.failure.unwrap().code,
            wire::FailureCode::PermissionDenied as i32
        );
        failures += 1;
    }
    assert_eq!(failures, 2);
}

#[test]
fn renewal_mid_page_only_drains_the_handed_off_batch() {
    use pulsebeam_proto::catalog::{CatalogPageMetadata, fragment_entry};

    let mut session = watched_session();
    session
        .fail_catalog(2, wire::FailureCode::ResourceGone)
        .unwrap();
    drain(&mut session);
    let metadata = CatalogPageMetadata {
        watch_id: 1,
        room: "room".into(),
        revision: 2,
        complete: false,
        partial: false,
        has_more: false,
        next_cursor: Vec::new(),
        cursor_expires_at_unix_seconds: 0,
    };
    let mut fragments = Vec::new();
    for participant_index in 0..u32::try_from(codec::MAX_RECORDS / 2).unwrap() {
        fragments.extend(
            fragment_entry(
                &metadata,
                participant_index,
                &wire::CatalogParticipantEntry {
                    participant: Some(wire::Participant {
                        participant_id: format!("member-{participant_index}"),
                        room_id: "room".into(),
                    }),
                    tracks: Vec::new(),
                },
            )
            .unwrap(),
        );
    }
    fragments.push(wire::CatalogPageRecord {
        watch_id: 1,
        room: "room".into(),
        revision: 2,
        complete: true,
        ..Default::default()
    });
    session.replace_catalog(1, 2, fragments).unwrap();
    let offered = output(&mut session).unwrap();
    assert_eq!(offered.catalog_records.len(), codec::MAX_RECORDS / 2);
    assert!(offered.catalog_records.iter().all(|record| matches!(
        &record.response,
        Some(wire::catalog_server_record::Response::Page(page)) if !page.complete
    )));
    let in_writer = session.take_output().unwrap();
    assert!(session.catalog.pending());

    session
        .authorization(20_000, 2, ResourcePermissions::Denied)
        .unwrap();
    assert!(!session.catalog.pending());
    assert!(output(&mut session).is_none());
    assert!(
        session
            .commit_sent(SignalingProgress {
                sequence: in_writer.sequence,
                cid: in_writer.cid,
                at: pulsebeam_runtime::time::Instant::now(),
            })
            .unwrap()
    );
    session
        .fail_catalog(1, wire::FailureCode::PermissionDenied)
        .unwrap();
    let next = drain(&mut session);
    let responses = next
        .iter()
        .flat_map(|batch| &batch.catalog_records)
        .collect::<Vec<_>>();
    assert!(matches!(responses.as_slice(), [record] if matches!(
        &record.response,
        Some(wire::catalog_server_record::Response::Error(error))
            if error.watch_id == 1 && error.failure.as_ref().is_some_and(
                |failure| failure.code == wire::FailureCode::PermissionDenied as i32)
    )));
}
