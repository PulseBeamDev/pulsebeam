use super::*;
use pulsebeam_proto::state::{
    ControlCatalogPage, ControlCatalogRecord, ControlCatalogRequest, ControlCatalogResult,
    ControlLive, ControlOwnershipResult, ControlPublication, Failure, FailureCode, Participant,
    ResourceObservation, ResourceSettings, Track,
    control_catalog_page::{Complete, Progress},
    control_catalog_record::Value,
    control_catalog_result::Outcome as CatalogOutcome,
    control_result::Retired,
    track,
};

mod shared;

const BUDGET: usize = datagram::MAX_CONTROL_BYTES;
const ROOM: &str = "library";

fn epoch(generation: u64) -> NonZeroU64 {
    NonZeroU64::new(100 + generation).unwrap()
}

fn at(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn connected() -> ResourceControl {
    let mut control = ResourceControl::default();
    control
        .connect_shared(1, epoch(1), BUDGET, NonZeroU64::new(1), at(0))
        .unwrap();
    control
}

#[test]
fn ownership_retries_exact_request_and_fences_predecessor() {
    let mut control = connected();
    let reply = |request, successor| {
        datagram::encode_ownership_result(
            &ControlOwnershipResult {
                request,
                successor,
                ..Default::default()
            },
            BUDGET,
        )
        .unwrap()
    };
    let proof = SuccessorReceipt {
        proof: vec![1, 9, 5],
        expires_at_unix_seconds: 15,
    };
    let first = reply(1, Some(proof.clone()));
    control.request_ownership(1, at(0)).unwrap();
    assert!(control.receive(1, &first, at(0)).is_none());
    let sent = offer(&mut control, 0);
    let query = datagram::decode_ownership_request(&sent.payload, BUDGET).unwrap();
    assert_eq!(query.request, 1);
    control.request_ownership(1, at(100)).unwrap();
    assert!(control.poll(at(100)).unwrap().is_none());
    assert_eq!(sent.payload, offer(&mut control, 150).payload);
    let conflict = result(1, 1, 1, live());
    for invalid in [
        sent.payload,
        [first.as_slice(), &first].concat(),
        [first.as_slice(), &conflict].concat(),
        [first.as_slice(), &[0x80]].concat(),
        reply(2, None),
    ] {
        assert!(control.receive(1, &invalid, at(150)).is_none());
    }
    let Some(Update::Ownership(Some(accepted))) = control.receive(1, &first, at(151)) else {
        panic!("did not accept the exact proof");
    };
    assert_eq!(format!("{accepted:?}"), "SuccessorProof([REDACTED])");
    assert_eq!(accepted.into_receipt(), proof);
    assert!(control.receive(1, &first, at(152)).is_none());
    assert_eq!(control.next_deadline(), Some(at(151) + SESSION_RECHECK));
    let due = control.next_deadline().unwrap();
    let refresh = control.poll(due).unwrap().unwrap();
    assert_eq!(
        datagram::decode_ownership_request(&refresh.payload, BUDGET)
            .unwrap()
            .request,
        2
    );

    // A rejected PATCH restores the same grant, but never its old request.
    control.authorize_session(1, None, None, due).unwrap();
    assert_eq!(control.next_deadline(), None);
    control
        .authorize_session(1, NonZeroU64::new(1), None, due)
        .unwrap();
    let next = control.poll(due).unwrap().unwrap();
    assert_eq!(
        datagram::decode_ownership_request(&next.payload, BUDGET)
            .unwrap()
            .request,
        3
    );
    assert!(control.receive(1, &reply(2, None), due).is_none());
    assert!(matches!(
        control.receive(1, &reply(3, None), due),
        Some(Update::Ownership(None))
    ));
    control
        .connect_shared(2, epoch(2), BUDGET, NonZeroU64::new(1), due)
        .unwrap();
    assert_eq!(control.request_ownership(1, due), Err(Error::Generation));
    control.request_ownership(2, due).unwrap();
    assert_eq!(control.poll(due).unwrap().unwrap().generation, 2);
    assert!(control.receive(1, &first, due).is_none());
    assert!(matches!(
        control.receive(2, &reply(1, None), due),
        Some(Update::Ownership(None))
    ));
}

fn intent(resource: u64, revision: u64) -> ControlIntent {
    ControlIntent {
        resource,
        revision,
        action: Some(Action::Publication(ControlPublication {
            opaque: None,
            name: "log".into(),
            profile_id: 1,
            settings: Some(ResourceSettings {
                enabled: Some(true),
                receive: None,
            }),
            binding_id: None,
        })),
    }
}

fn instance(primary: u32) -> NativeRtpInstance {
    NativeRtpInstance {
        require_descriptor: false,
        mid: "mid".into(),
        primary,
        repair: None,
        cname: "setup".into(),
    }
}

fn offer(control: &mut ResourceControl, ms: u64) -> Transmission {
    control.poll(at(ms)).unwrap().unwrap()
}

fn result(id: u64, rev: u64, version: u64, outcome: Outcome) -> Vec<u8> {
    observation(1, id, rev, version, outcome)
}

fn observation(
    generation: u64,
    resource: u64,
    revision: u64,
    version: u64,
    outcome: Outcome,
) -> Vec<u8> {
    datagram::encode_resource_observation(
        &ResourceObservation {
            generation: epoch(generation).get(),
            result: Some(ControlResult {
                resource,
                revision,
                version,
                outcome: Some(outcome),
            }),
        },
        BUDGET,
    )
    .unwrap()
}

fn live() -> Outcome {
    Outcome::Live(ControlLive {
        publication_id: "canonical".into(),
        binding_id: 11,
        ..Default::default()
    })
}

fn failure(code: FailureCode) -> Failure {
    Failure {
        code: code.into(),
        diagnostic: String::new(),
    }
}

fn catalog_request(offer: &Transmission) -> ControlCatalogRequest {
    datagram::decode_catalog_request(&offer.payload, BUDGET).unwrap()
}

fn catalog_result(request: &ControlCatalogRequest, outcome: CatalogOutcome) -> Vec<u8> {
    datagram::encode_catalog_result(
        &ControlCatalogResult {
            query: request.query,
            request: request.request,
            outcome: Some(outcome),
        },
        BUDGET,
    )
    .unwrap()
}

fn page(
    request: &ControlCatalogRequest,
    cut: u64,
    records: Vec<ControlCatalogRecord>,
    progress: Progress,
) -> Vec<u8> {
    catalog_result(
        request,
        CatalogOutcome::Page(ControlCatalogPage {
            room: request.room.clone(),
            view_revision: cut,
            records,
            progress: Some(progress),
        }),
    )
}

fn presence(id: &str) -> ControlCatalogRecord {
    ControlCatalogRecord {
        value: Some(Value::Participant(Participant {
            room_id: ROOM.into(),
            participant_id: id.into(),
        })),
    }
}

#[test]
fn lost_cold_intent_uses_immutable_fast_retries_then_paced_recheck() {
    let mut control = connected();
    let one = control.open_resource().unwrap();
    let two = control.open_resource().unwrap();
    control
        .submit(1, intent(one, 1), Some(instance(17)), at(0))
        .unwrap();
    let first = offer(&mut control, 0).payload;
    let decoded = datagram::decode_resource_request(&first, BUDGET).unwrap();
    assert_eq!(decoded.intent, Some(intent(one, 1)));
    assert_eq!(decoded.attachment, Some(Attachment::Native(instance(17))));
    assert_eq!(control.next_deadline(), Some(at(150)));
    assert_eq!(
        control.submit(1, intent(one, 1), Some(instance(18)), at(10)),
        Err(Error::Revision)
    );
    control
        .submit(1, intent(one, 1), Some(instance(17)), at(20))
        .unwrap();
    assert_eq!(control.next_deadline(), Some(at(150)));

    // A second resource is evaluated while the first one's final packet is lost.
    control
        .submit(1, intent(two, 1), Some(instance(19)), at(21))
        .unwrap();
    assert_ne!(first, offer(&mut control, 21).payload);
    let rejected = result(
        two,
        1,
        2,
        Outcome::Failure(failure(FailureCode::InvalidConfiguration)),
    );
    assert!(matches!(
        control.receive(1, &rejected, at(22)),
        Some(Update::Resource(_))
    ));
    assert!(control.receive(1, &rejected, at(22)).is_none());
    assert!(control.poll(at(149)).unwrap().is_none());
    for ms in [150, 450, 1050] {
        assert_eq!(control.next_deadline(), Some(at(ms)));
        assert_eq!(offer(&mut control, ms).payload, first);
    }
    assert_ne!(offer(&mut control, 5022).payload, first);
    assert_eq!(offer(&mut control, 6050).payload, first);
    assert!(
        control
            .receive(1, &result(one, 1, 3, live()), at(6051))
            .is_some()
    );
    assert_eq!(control.next_deadline(), Some(at(10022)));
}

#[test]
fn exact_revision_version_and_retirement_fence_reordered_results() {
    let mut control = connected();
    let id = control.open_resource().unwrap();
    control
        .submit(1, intent(id, 1), Some(instance(3)), at(0))
        .unwrap();
    offer(&mut control, 0);
    assert!(
        control
            .receive(1, &result(id, 1, 6, live()), at(0))
            .is_some()
    );

    // A warm edit is a standalone message. Supersede it without waiting for a result.
    let mut warm = intent(id, 2);
    let Some(Action::Publication(value)) = &mut warm.action else {
        panic!("expected publication fixture")
    };
    value.binding_id = Some(11);
    control.submit(1, warm.clone(), None, at(1)).unwrap();
    assert_eq!(
        datagram::decode_resource_request(&offer(&mut control, 1).payload, BUDGET)
            .unwrap()
            .intent,
        Some(warm.clone())
    );
    warm.revision = 3;
    control.submit(1, warm, None, at(2)).unwrap();
    assert!(
        control
            .receive(1, &result(id, 3, 10, live()), at(2))
            .is_none()
    );
    offer(&mut control, 2);
    let Outcome::Live(mut wrong_binding) = live() else {
        panic!()
    };
    wrong_binding.binding_id += 1;
    for bytes in [
        result(
            id,
            3,
            100,
            Outcome::Waiting(ControlLive {
                binding_id: 11,
                ..wrong_binding.clone()
            }),
        ),
        result(id, 3, 100, Outcome::Live(wrong_binding)),
        result(id, 3, 100, Outcome::Selector(Default::default())),
        result(id, 2, 100, live()),
        result(id, 3, 5, live()),
        result(id, 4, 100, live()),
        result(id + 1, 3, 100, live()),
    ] {
        assert!(control.receive(1, &bytes, at(3)).is_none());
    }
    assert!(
        control
            .receive(1, &result(id, 3, 7, live()), at(4))
            .is_some()
    );
    let rejected = result(id, 3, 8, Outcome::Gone(failure(FailureCode::ResourceGone)));
    assert!(control.receive(1, &rejected, at(5)).is_some());
    assert!(
        control
            .receive(1, &result(id, 3, 7, live()), at(6))
            .is_none()
    );

    control.retire_resource(id, 4, at(7)).unwrap();
    assert_eq!(
        control.submit(1, intent(id, 5), Some(instance(4)), at(7)),
        Err(Error::Retiring)
    );
    let retire = offer(&mut control, 7).payload;
    assert!(matches!(
        datagram::decode_resource_request(&retire, BUDGET)
            .unwrap()
            .intent
            .unwrap()
            .action,
        Some(Action::Retire(_))
    ));
    assert!(
        control
            .receive(1, &result(id, 4, 9, live()), at(8))
            .is_none()
    );
    assert_eq!(offer(&mut control, 157).payload, retire);
    let retired = result(id, 4, 9, Outcome::Retired(Retired {}));
    assert!(control.receive(1, &retired, at(158)).is_some());
    assert!(control.receive(1, &retired, at(159)).is_none());
    assert_eq!(
        control.submit(1, intent(id, 5), Some(instance(3)), at(159)),
        Err(Error::UnknownResource)
    );
    assert_ne!(control.open_resource().unwrap(), id);
    assert!(control.next_deadline().is_none());
}

#[test]
fn reconnect_requires_new_resource_attachment_and_abandons_old_retirement() {
    let mut control = connected();
    let replay = control.open_resource().unwrap();
    let retire = control.open_resource().unwrap();
    control
        .submit(1, intent(replay, 7), Some(instance(17)), at(0))
        .unwrap();
    control
        .submit(1, intent(retire, 8), Some(instance(18)), at(0))
        .unwrap();
    let predecessor = offer(&mut control, 0);
    offer(&mut control, 0);
    assert!(
        control
            .receive(1, &result(replay, 7, 444, live()), at(0))
            .is_some()
    );
    control.retire_resource(retire, 9, at(1)).unwrap();
    control.disconnect(1);
    assert!(control.next_deadline().is_none());
    assert_eq!(
        control.connect_shared(1, epoch(1), BUDGET, None, at(1)),
        Err(Error::Generation)
    );
    control
        .connect_shared(2, epoch(2), BUDGET, None, at(2))
        .unwrap();
    control.disconnect(1);
    assert_eq!(
        control.resources_to_rebind().collect::<Vec<_>>(),
        [(replay, 7)]
    );
    assert_eq!(
        control.submit(2, intent(replay, 7), None, at(2)),
        Err(Error::ColdInstanceRequired)
    );
    assert_eq!(
        control.submit(2, intent(replay, 6), Some(instance(20)), at(2)),
        Err(Error::Revision)
    );
    assert!(control.next_deadline().is_none());
    control
        .submit(2, intent(replay, 7), Some(instance(20)), at(2))
        .unwrap();
    assert_eq!(control.resources_to_rebind().next(), None);
    let successor = offer(&mut control, 2);
    assert_eq!(successor.generation, 2);
    assert_ne!(successor.payload, predecessor.payload);
    assert!(
        control
            .receive(1, &result(replay, 7, 445, live()), at(3))
            .is_none()
    );
    assert!(
        control
            .receive(2, &observation(2, replay, 7, 1, live()), at(3))
            .is_some()
    );
    assert_eq!(control.next_deadline(), Some(at(5003)));
}

#[test]
fn catalog_continuation_retries_one_page_and_commits_only_the_exact_cut() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    let first_offer = offer(&mut control, 0);
    let first = catalog_request(&first_offer);
    assert!(first.cursor.is_empty());
    assert_eq!(offer(&mut control, 150).payload, first_offer.payload);
    let mismatched_room = ControlCatalogRequest {
        room: "other-room".into(),
        ..first.clone()
    };
    let empty_elsewhere = catalog_result(
        &mismatched_room,
        CatalogOutcome::Page(pulsebeam_proto::state::ControlCatalogPage {
            room: mismatched_room.room.clone(),
            view_revision: 99,
            records: Vec::new(),
            progress: Some(Progress::Complete(Complete {})),
        }),
    );
    assert!(control.receive(1, &empty_elsewhere, at(150)).is_none());
    let part = page(
        &first,
        7,
        vec![presence("writer")],
        Progress::NextCursor(vec![4]),
    );
    assert!(matches!(
        control.receive(1, &part, at(151)),
        Some(Update::Catalog { problem: None, .. })
    ));
    assert!(control.receive(1, &part, at(151)).is_none());
    let view = control.catalog(ROOM).unwrap();
    assert!(view.completed.is_none());
    assert_eq!(view.collecting.unwrap().records, [presence("writer")]);

    let next = catalog_request(&offer(&mut control, 151));
    assert_eq!(next.query, first.query);
    assert_ne!(next.request, first.request);
    assert_eq!(next.cursor, [4]);
    let opaque = |name: &str, id: &str| ControlCatalogRecord {
        value: Some(Value::Track(Track {
            room_id: ROOM.into(),
            participant_id: "writer".into(),
            publication_id: id.into(),
            track_id: name.into(),
            kind: Some(track::Kind::Data(pulsebeam_proto::state::DataTrack {
                clock_rate: 48_000,
                low_delay: true,
                capture_time: true,
                ..Default::default()
            })),
        })),
    };
    let keys = opaque("Keys", "opaque-source");
    let other = opaque("keys", "other");
    let last = page(
        &next,
        7,
        vec![keys.clone(), other.clone()],
        Progress::Complete(Complete {}),
    );
    assert!(control.receive(1, &part, at(152)).is_none());
    assert!(control.receive(1, &last, at(152)).is_some());
    assert!(control.receive(1, &last, at(153)).is_none());
    let view = control.catalog(ROOM).unwrap();
    assert!(!view.stale);
    assert!(view.collecting.is_none());
    assert_eq!(
        view.completed.unwrap().records,
        [presence("writer"), keys, other]
    );
    assert_eq!(control.next_deadline(), Some(at(2_152)));
    let refresh = catalog_request(&offer(&mut control, 2_152));
    assert_ne!(refresh.query, first.query);
    assert!(refresh.cursor.is_empty());
}

#[test]
fn resource_hint_only_schedules_a_paced_catalog_recheck() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    let first = catalog_request(&offer(&mut control, 0));
    control
        .receive(
            1,
            &page(
                &first,
                7,
                vec![presence("writer")],
                Progress::Complete(Complete {}),
            ),
            at(1),
        )
        .unwrap();
    let resource = control.open_resource().unwrap();
    control
        .submit(1, intent(resource, 1), Some(instance(10)), at(2))
        .unwrap();
    offer(&mut control, 2);
    let changed = result(
        resource,
        1,
        1,
        Outcome::Live(ControlLive {
            publication_id: "canonical".into(),
            binding_id: 11,
            track: Some(Track {
                room_id: ROOM.into(),
                participant_id: "writer".into(),
                publication_id: "canonical".into(),
                track_id: "log".into(),
                kind: Some(track::Kind::Data(pulsebeam_proto::state::DataTrack::topic(
                    pulsebeam_proto::state::DataDelivery::Lossy,
                ))),
            }),
            ..Default::default()
        }),
    );
    control.receive(1, &changed, at(3)).unwrap();
    assert!(control.receive(1, &changed, at(4)).is_none());
    let view = control.catalog(ROOM).unwrap().completed.unwrap();
    assert_eq!(view.records, [presence("writer")]);
    assert!(control.poll(at(1002)).unwrap().is_none());
    let refreshed = catalog_request(&offer(&mut control, 1003));
    assert_ne!(first.query, refreshed.query);
    assert!(refreshed.cursor.is_empty());
}

#[test]
fn identical_periodic_scans_keep_the_completed_cut_until_the_rows_change() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    for (ms, revision, name, expected) in [(0, 7, "a", 7), (2000, 8, "a", 7), (4000, 9, "b", 9)] {
        let query = catalog_request(&offer(&mut control, ms));
        let result = page(
            &query,
            revision,
            vec![presence(name)],
            Progress::Complete(Complete {}),
        );
        control.receive(1, &result, at(ms)).unwrap();
        let snapshot = control.catalog(ROOM).unwrap();
        assert!(!snapshot.stale);
        assert_eq!(snapshot.completed.unwrap().view_revision, expected);
    }
}

#[test]
fn predecessor_partial_and_stale_placements_never_enter_a_new_cut() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    let initial = catalog_request(&offer(&mut control, 0));
    let complete = page(
        &initial,
        900,
        vec![presence("old")],
        Progress::Complete(Complete {}),
    );
    control.receive(1, &complete, at(1)).unwrap();
    assert!(control.poll(at(2_000)).unwrap().is_none());
    let refresh = catalog_request(&offer(&mut control, 2_001));
    assert_ne!(refresh.query, initial.query);
    assert!(refresh.cursor.is_empty());
    let partial = page(
        &refresh,
        901,
        vec![presence("partial")],
        Progress::NextCursor(vec![8]),
    );
    control.receive(1, &partial, at(15_002)).unwrap();
    let continuation = catalog_request(&offer(&mut control, 15_002));
    let obsolete = page(
        &continuation,
        901,
        vec![presence("late")],
        Progress::Complete(Complete {}),
    );

    control
        .connect_shared(2, epoch(2), BUDGET, NonZeroU64::new(1), at(15_003))
        .unwrap();
    let view = control.catalog(ROOM).unwrap();
    assert!(view.stale);
    assert_eq!(view.completed.unwrap().records, [presence("old")]);
    assert!(view.collecting.is_none());
    let new_offer = offer(&mut control, 15_003);
    assert_eq!(new_offer.generation, 2);
    let restart = catalog_request(&new_offer);
    assert!(restart.cursor.is_empty());
    assert_eq!(restart, initial); // Connection-local IDs can coincide.
    assert!(control.receive(1, &complete, at(15_003)).is_none());
    assert!(control.receive(1, &obsolete, at(15_003)).is_none());
    let fresh_page = page(
        &restart,
        1,
        vec![presence("fresh")],
        Progress::NextCursor(vec![1]),
    );
    control.receive(2, &fresh_page, at(15_004)).unwrap();
    let next = catalog_request(&offer(&mut control, 15_004));
    let view = control.catalog(ROOM).unwrap();
    assert_eq!(view.completed.unwrap().records, [presence("old")]);
    assert_eq!(view.collecting.unwrap().records, [presence("fresh")]);
    let bad_cut = page(
        &next,
        2,
        vec![presence("invalid")],
        Progress::Complete(Complete {}),
    );
    assert!(matches!(
        control.receive(2, &bad_cut, at(15_005)),
        Some(Update::Catalog {
            problem: Some(CatalogProblem::InvalidCut),
            ..
        })
    ));
    let view = control.catalog(ROOM).unwrap();
    assert!(view.collecting.is_none());
    assert!(view.stale);
    let restart = catalog_request(&offer(&mut control, 16_005));
    assert_ne!(restart.query, next.query);
    assert!(restart.cursor.is_empty());
    let fresh = page(
        &restart,
        2,
        vec![presence("fresh")],
        Progress::Complete(Complete {}),
    );
    control.receive(2, &fresh, at(16_006)).unwrap();
    assert_eq!(
        control.catalog(ROOM).unwrap().completed.unwrap().records,
        [presence("fresh")]
    );

    let request = catalog_request(&offer(&mut control, 18_006));
    let prefix = page(
        &request,
        3,
        vec![presence("prefix")],
        Progress::NextCursor(vec![1]),
    );
    control.receive(2, &prefix, at(18_007)).unwrap();
    let next = catalog_request(&offer(&mut control, 18_007));
    let withdrawn = page(
        &next,
        3,
        Vec::new(),
        Progress::CoverageUnavailable(Default::default()),
    );
    control.receive(2, &withdrawn, at(18_008)).unwrap();
    let view = control.catalog(ROOM).unwrap();
    assert!(view.completed.is_none());
    assert!(view.collecting.unwrap().records.is_empty());
    let late = page(&next, 3, Vec::new(), Progress::Complete(Complete {}));
    assert!(control.receive(2, &late, at(18_009)).is_none());
    let restart = catalog_request(&offer(&mut control, 19_008));
    assert_ne!(restart.query, next.query);
    assert!(restart.cursor.is_empty());
}

#[test]
fn catalog_scope_change_revocation_and_server_denial_clear_visibility() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    let a = catalog_request(&offer(&mut control, 0));
    let complete = |req: &ControlCatalogRequest| {
        page(
            req,
            1,
            vec![presence("private")],
            Progress::Complete(Complete {}),
        )
    };
    control.receive(1, &complete(&a), at(1)).unwrap();
    control
        .set_catalog_scope(1, NonZeroU64::new(2), at(2))
        .unwrap();
    assert!(control.catalog(ROOM).unwrap().completed.is_none());
    let b = catalog_request(&offer(&mut control, 2));
    assert_ne!(a.query, b.query);
    assert!(control.receive(1, &complete(&a), at(3)).is_none());
    control.receive(1, &complete(&b), at(3)).unwrap();
    let refresh = catalog_request(&offer(&mut control, 15_003));
    let denied = catalog_result(
        &refresh,
        CatalogOutcome::Failure(failure(FailureCode::PermissionDenied)),
    );
    assert!(matches!(
        control.receive(1, &denied, at(15_004)),
        Some(Update::Catalog {
            problem: Some(CatalogProblem::Rejected(_)),
            ..
        })
    ));
    assert!(control.catalog(ROOM).unwrap().completed.is_none());
    control.disconnect(1);
    control.set_catalog_scope(1, None, at(15_005)).unwrap();
    control
        .connect_shared(2, epoch(2), BUDGET, None, at(15_006))
        .unwrap();
    assert!(control.next_deadline().is_none());
    assert_eq!(
        control.set_catalog_scope(1, NonZeroU64::new(2), at(15_007)),
        Err(Error::Generation)
    );
    assert!(control.next_deadline().is_none());
    control
        .set_catalog_scope(2, NonZeroU64::new(3), at(15_008))
        .unwrap();
    let c = catalog_request(&offer(&mut control, 15_008));
    assert!(c.cursor.is_empty());
    control.receive(2, &complete(&c), at(15_009)).unwrap();
    control
        .connect_shared(3, epoch(3), BUDGET, NonZeroU64::new(4), at(15_010))
        .unwrap();
    assert!(control.catalog(ROOM).unwrap().completed.is_none());
}

#[test]
fn successor_reveals_only_attested_rows_after_repeated_fences() {
    use pulsebeam_core::{
        disclosure::CatalogDisclosure,
        grants::{Action, Grant, GrantSet},
    };
    let proof = |participant: Option<&str>| CatalogDisclosure {
        project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID.as_bytes(),
        subject: "viewer".into(),
        scope: GrantSet::new(vec![
            Grant::new(
                vec![ROOM.into()],
                vec![Action::Discover],
                participant.map(String::from),
                None,
                None,
            )
            .unwrap(),
        ])
        .unwrap()
        .discover_scope(),
    };
    let mut control = ResourceControl::default();
    control
        .connect_shared(1, epoch(1), BUDGET, None, at(0))
        .unwrap();
    control
        .authorize_catalog(1, NonZeroU64::new(1), Some(proof(None)), at(0))
        .unwrap();
    control.open_catalog(ROOM, at(0)).unwrap();
    let first = catalog_request(&offer(&mut control, 0));
    let old = page(
        &first,
        7,
        vec![presence("visible"), presence("hidden")],
        Progress::Complete(Complete {}),
    );
    control.receive(1, &old, at(1)).unwrap();
    let refresh = catalog_request(&offer(&mut control, 2_001));
    let prefix = page(
        &refresh,
        8,
        vec![presence("prefix")],
        Progress::NextCursor(vec![2]),
    );
    control.receive(1, &prefix, at(2_002)).unwrap();
    assert!(control.catalog(ROOM).unwrap().collecting.is_some());
    control.disconnect(1);
    assert!(control.catalog(ROOM).unwrap().completed.is_none());
    control
        .connect_shared(2, epoch(2), BUDGET, None, at(2_003))
        .unwrap();
    control
        .authorize_catalog(2, NonZeroU64::new(1), Some(proof(None)), at(2_003))
        .unwrap();
    let restored = control.catalog(ROOM).unwrap().completed.unwrap();
    assert_eq!(restored.view_revision, 7);
    assert_eq!(restored.records, [presence("visible"), presence("hidden")]);
    control.disconnect(2);
    control
        .connect_shared(3, epoch(3), BUDGET, None, at(2_004))
        .unwrap();
    assert!(control.catalog(ROOM).unwrap().completed.is_none());
    assert_eq!(
        control.authorize_catalog(2, NonZeroU64::new(1), Some(proof(None)), at(2_004)),
        Err(Error::Generation)
    );
    control
        .authorize_catalog(
            3,
            NonZeroU64::new(1),
            Some(proof(Some("visible"))),
            at(2_004),
        )
        .unwrap();
    let snapshot = control.catalog(ROOM).unwrap();
    assert!(snapshot.stale && snapshot.collecting.is_none());
    assert_eq!(snapshot.completed.unwrap().records, [presence("visible")]);
    assert!(
        catalog_request(&offer(&mut control, 2_004))
            .cursor
            .is_empty()
    );
    assert!(control.receive(1, &old, at(2_005)).is_none());
}

#[test]
fn catalog_cursor_rejection_and_timeout_restart_without_proving_absence() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    let first = catalog_request(&offer(&mut control, 0));
    let partial = page(
        &first,
        3,
        vec![presence("incomplete")],
        Progress::NextCursor(vec![5]),
    );
    control.receive(1, &partial, at(1)).unwrap();
    let second = offer(&mut control, 1);
    let next = catalog_request(&second);
    for ms in [151, 451, 1051] {
        assert_eq!(offer(&mut control, ms).payload, second.payload);
    }
    let restarted = catalog_request(&offer(&mut control, 2051));
    assert_ne!(restarted.query, next.query);
    assert!(restarted.cursor.is_empty());
    assert!(control.catalog(ROOM).unwrap().collecting.is_none());
    let late = page(&next, 3, Vec::new(), Progress::Complete(Complete {}));
    assert!(control.receive(1, &late, at(2052)).is_none());
    let invalid = catalog_result(
        &restarted,
        CatalogOutcome::Failure(failure(FailureCode::ResourceGone)),
    );
    control.receive(1, &invalid, at(2052)).unwrap();
    assert!(control.catalog(ROOM).unwrap().completed.is_none());
    let again = catalog_request(&offer(&mut control, 3052));
    assert_ne!(again.query, restarted.query);
    assert!(again.cursor.is_empty());
}

#[test]
fn even_empty_catalog_pages_spend_the_cut_budget() {
    let mut control = connected();
    control.open_catalog(ROOM, at(0)).unwrap();
    let mut request = catalog_request(&offer(&mut control, 0));
    for n in 1..=catalog::MAX_PAGES {
        let bytes = page(
            &request,
            1,
            Vec::new(),
            Progress::NextCursor(vec![u8::try_from(n).unwrap()]),
        );
        let update = control.receive(1, &bytes, at(0));
        if n < catalog::MAX_PAGES {
            assert!(matches!(
                update,
                Some(Update::Catalog { problem: None, .. })
            ));
            request = catalog_request(&offer(&mut control, 0));
        } else {
            assert!(matches!(
                update,
                Some(Update::Catalog {
                    problem: Some(CatalogProblem::Capacity),
                    ..
                })
            ));
        }
    }
    let view = control.catalog(ROOM).unwrap();
    assert!(view.completed.is_none());
    assert!(view.collecting.is_none());
    let restart = catalog_request(&offer(&mut control, 15_000));
    assert_ne!(restart.query, request.query);
    assert!(restart.cursor.is_empty());
}

#[test]
fn capacity_and_payload_budget_are_enforced_without_enqueuing_invalid_work() {
    let mut control = ResourceControl::default();
    control
        .connect_shared(1, epoch(1), 16, NonZeroU64::new(1), at(0))
        .unwrap();
    let id = control.open_resource().unwrap();
    assert_eq!(
        control.submit(1, intent(id, 1), Some(instance(3)), at(0)),
        Err(Error::Codec(datagram::Error::FrameSize))
    );
    assert!(control.next_deadline().is_none());
    for _ in 1..MAX_RESOURCES {
        control.open_resource().unwrap();
    }
    assert_eq!(control.open_resource(), Err(Error::Capacity));
    control.retire_resource(id, 1, at(0)).unwrap();
    assert!(control.open_resource().unwrap() > id);
    for n in 0..MAX_QUERIES {
        control.open_catalog(&format!("room_{n}"), at(0)).unwrap();
    }
    assert_eq!(control.open_catalog(ROOM, at(0)), Err(Error::Capacity));
    control.close_catalog("room_0");
    control.open_catalog(ROOM, at(0)).unwrap();
}
