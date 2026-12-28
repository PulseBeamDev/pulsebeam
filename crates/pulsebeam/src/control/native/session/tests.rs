use super::*;
use std::num::{NonZeroU64, NonZeroUsize};

mod datagram;
mod discovery;
use datagram::{cutoff, datagrams, resolve};
mod permissions;

fn selector_session(project: ProjectId) -> NativeSession {
    let mut session = NativeSession::new(
        NonZeroU64::MIN,
        NonZeroUsize::new(16).unwrap(),
        ResourceCarrier::Web,
    );
    session.identify(project, ConnectionId::new());
    session
        .authorization(900, 1, ResourcePermissions::RoomBound)
        .unwrap();
    session
}

fn declare_selector(
    session: &mut NativeSession,
    resource: u64,
    spec: wire::SubscriptionSelectorSpec,
    enabled: bool,
) -> wire::ControlResult {
    let request = wire::ResourceRequest {
        generation: 1,
        intent: Some(wire::ControlIntent {
            resource,
            revision: 1,
            action: Some(wire::control_intent::Action::Selector(
                wire::ControlSelector {
                    spec: Some(spec.clone()),
                    enabled: Some(enabled),
                },
            )),
        }),
        attachment: None,
    };
    let (command, result) = session
        .apply_control_intent(request.clone(), 100, |_, binding| {
            assert!(binding.is_none());
            Ok(wire::ResourceSpec {
                declaration: Some(wire::resource_spec::Declaration::SubscriptionSelector(spec)),
                settings: Some(wire::ResourceSettings {
                    enabled: Some(enabled),
                    receive: None,
                }),
            })
        })
        .unwrap();
    assert!(command.is_none());
    assert_eq!(
        session
            .apply_control_intent(request, 100, |_, _| panic!("selector reapplied"))
            .unwrap()
            .1,
        result
    );
    result.unwrap()
}

#[test]
fn selector_declarations_are_bounded_and_retire_without_media_work() {
    use wire::control_result::Outcome;
    let mut session = selector_session(ProjectId::new());
    let first = wire::datagram::WEB_RESOURCE_KEY_BIT + 1;
    let limit = u64::try_from(validation::MAX_SELECTOR_DECLARATIONS).unwrap();
    for resource in first..first + limit {
        assert!(matches!(
            declare_selector(&mut session, resource, Default::default(), false).outcome,
            Some(Outcome::Selector(_))
        ));
    }
    assert_eq!(
        declare_selector(&mut session, first + limit, Default::default(), false).outcome,
        Some(Outcome::Failure(failure(
            wire::FailureCode::CapacityExceeded
        )))
    );
    assert!(!session.preparation_pending(100));
    assert!(!session.selector_scan_pending(100));
    let (command, result) = datagram::reoffer(&mut session, datagram::retire(first, 2));
    assert!(command.is_none());
    assert!(matches!(result.unwrap().outcome, Some(Outcome::Retired(_))));
    let page = |resource| {
        session
            .selector_page(
                wire::ControlSelectorPageRequest {
                    request: 1,
                    grant_revision: 1,
                    resource,
                    revision: 1,
                    ..Default::default()
                },
                100,
                wire::datagram::MAX_CONTROL_BYTES,
            )
            .unwrap()
            .outcome
    };
    use wire::control_selector_page_result::Outcome as Page;
    assert_eq!(
        page(first),
        Some(Page::Refused(wire::FailureCode::ResourceGone.into()))
    );
    assert_eq!(page(first + limit + 1), Some(Page::Pending(true)));
    assert!(matches!(
        declare_selector(&mut session, first + limit + 1, Default::default(), false).outcome,
        Some(Outcome::Selector(_))
    ));
}

#[test]
fn web_selector_pages_resume_only_the_exact_authorized_cut() {
    use crate::{
        control::{lifecycle::SelectorPage, topology::NamedTrack},
        entity::{ParticipantId, RoomId, TrackId, TrackKind},
    };
    use wire::control_selector_page_result::Outcome;

    const BUDGET: usize = wire::datagram::MAX_CONTROL_BYTES;
    let resource = wire::datagram::WEB_RESOURCE_KEY_BIT + 1;
    let mut session = selector_session(ProjectId::new());
    assert!(matches!(
        declare_selector(&mut session, resource, Default::default(), true).outcome,
        Some(wire::control_result::Outcome::Selector(_))
    ));
    let first = wire::ControlSelectorPageRequest {
        request: 1,
        grant_revision: 1,
        resource,
        revision: 1,
        cut: 0,
        offset: 0,
    };
    let read = |session: &NativeSession, request: wire::ControlSelectorPageRequest| {
        let result = session.selector_page(request, 100, BUDGET)?;
        let bytes = wire::datagram::encode_selector_page_result(&result, BUDGET).unwrap();
        wire::datagram::decode_selector_page_result(&bytes, BUDGET)
            .unwrap()
            .outcome
    };
    assert_eq!(read(&session, first), Some(Outcome::Pending(true)));
    let claimant = ConnectionId::new();
    let source = |index: u32| {
        let label = format!("camera-with-a-long-track-label-{index:04}");
        let name = NamedTrack {
            room: RoomId::new("room-with-a-longer-discovery-room-id").unwrap(),
            participant: ParticipantId::new("publisher-with-a-long-participant-id").unwrap(),
            kind: TrackKind::Video,
            track: TrackId::new(&label).unwrap(),
        };
        (
            name,
            crate::entity::fixture_publication(claimant, TrackKind::Video, &label),
        )
    };
    session
        .refresh_selector(100, |_, _, _, _| {
            Some(SelectorPage {
                sources: (0..24).map(source).collect(),
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    let Some(Outcome::Page(page)) = read(&session, first) else {
        panic!("expected first page")
    };
    assert_eq!(page.total, 24);
    assert!(
        !page.matches.is_empty() && page.matches.len() < validation::MAX_SELECTOR_SLICE_MATCHES
    );
    let continuation = wire::ControlSelectorPageRequest {
        request: 2,
        cut: page.cut,
        offset: u32::try_from(page.matches.len()).unwrap(),
        ..first
    };
    let exact = session
        .selector_page(first, 100, BUDGET)
        .unwrap()
        .encoded_len();
    assert_eq!(
        session
            .selector_page(first, 100, exact)
            .unwrap()
            .encoded_len(),
        exact
    );
    assert!(
        session
            .selector_page(first, 100, exact - 1)
            .is_none_or(|smaller| smaller.encoded_len() < exact)
    );
    let mut matches = page.matches;
    let mut next = continuation;
    while matches.len() < 24 {
        let Some(Outcome::Page(page)) = read(&session, next) else {
            panic!("expected continuation")
        };
        assert_eq!(page.offset, next.offset);
        assert_eq!(page.cut, next.cut);
        matches.extend(page.matches);
        next.offset = u32::try_from(matches.len()).unwrap();
        next.request += 1;
    }
    assert!(matches.iter().map(|address| &address.track_id).is_sorted());
    session.selector_source_changed(resource);
    session
        .refresh_selector(100, |_, _, _, _| {
            Some(SelectorPage {
                sources: vec![source(1)],
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    assert_eq!(read(&session, continuation), Some(Outcome::Restart(true)));
    // A wildcard can remain admissible while individual cached rows no longer are.
    use pulsebeam_core::auth::grants::{Action, Grant, GrantSet};
    let only = Grant::new(
        vec![source(1).0.room.to_string()],
        vec![Action::Subscribe],
        None,
        None,
        Some(source(1).0.track.to_string()),
    )
    .unwrap();
    session
        .authorization(
            900,
            2,
            ResourcePermissions::Grants {
                joined_room: None,
                grants: GrantSet::new(vec![only]).unwrap(),
            },
        )
        .unwrap();
    assert_eq!(read(&session, continuation), None);
    session
        .refresh_selector(100, |_, _, _, _| {
            Some(SelectorPage {
                sources: vec![source(1), source(2)],
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    assert_eq!(
        read(
            &session,
            wire::ControlSelectorPageRequest {
                grant_revision: 2,
                ..first
            }
        ),
        Some(Outcome::Refused(wire::FailureCode::PermissionDenied.into()))
    );
    session
        .authorization(900, 3, ResourcePermissions::Denied)
        .unwrap();
    assert_eq!(
        read(
            &session,
            wire::ControlSelectorPageRequest {
                grant_revision: 3,
                ..continuation
            }
        ),
        Some(Outcome::Refused(wire::FailureCode::PermissionDenied.into()))
    );
}

#[test]
fn selector_scan_publishes_only_finished_sets_and_retains_bounded_membership_on_overflow() {
    use crate::{
        control::{lifecycle::SelectorPage, topology::NamedTrack},
        entity::{ParticipantId, RoomId, TrackId, TrackKind},
    };
    use wire::SelectorMatchStatus::{Complete, Overflow, Pending};
    let project = ProjectId::new();
    let resource = wire::datagram::WEB_RESOURCE_KEY_BIT + 1;
    let mut session = selector_session(project);
    declare_selector(
        &mut session,
        resource,
        wire::SubscriptionSelectorSpec {
            project_id: Some(project.to_string()),
            ..Default::default()
        },
        true,
    );
    let prepaid = session.retained_bytes;
    let claimant = ConnectionId::new();
    let source = |index| {
        let label = format!("camera-{index:03}");
        let name = NamedTrack {
            room: RoomId::new("room").unwrap(),
            participant: ParticipantId::new("publisher").unwrap(),
            kind: TrackKind::Video,
            track: TrackId::new(&label).unwrap(),
        };
        (
            name,
            crate::entity::fixture_publication(claimant, TrackKind::Video, &label),
        )
    };
    let observed = |session: &NativeSession| {
        let Some(wire::confirmed_state::Value::SubscriptionSelector(state)) =
            &session.rows[&Key::Owned(resource)].value.value
        else {
            panic!("selector confirmation")
        };
        (state.status(), state.matches.len())
    };
    session
        .refresh_selector(100, |_, _, _, cursor| {
            assert!(cursor.is_none());
            Some(SelectorPage {
                sources: vec![source(0)],
                empty_confirmed: true,
                next: Some(source(0).0),
            })
        })
        .unwrap();
    assert_eq!(observed(&session), (Pending, 0));
    session
        .refresh_selector(100, |_, _, _, cursor| {
            assert_eq!(cursor, Some(source(0).0));
            Some(SelectorPage {
                sources: vec![source(1)],
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    assert_eq!(observed(&session), (Complete, 2));
    assert!(!session.selector_scan_pending(100));
    assert_eq!(session.selector_interests().count(), 1);
    for (empty_confirmed, expected) in [(false, Pending), (true, Complete)] {
        session.selector_source_changed(resource);
        session
            .refresh_selector(100, |reference, _, _, _| {
                assert_eq!(reference, resource);
                Some(SelectorPage {
                    sources: Vec::new(),
                    next: None,
                    empty_confirmed,
                })
            })
            .unwrap();
        assert_eq!(observed(&session), (expected, 0));
        assert!(!session.selector_scan_pending(100));
    }
    session.selector_source_changed(resource);
    session
        .refresh_selector(100, |_, _, _, _| {
            Some(SelectorPage {
                sources: vec![source(0), source(1)],
                next: None,
                empty_confirmed: false,
            })
        })
        .unwrap();
    assert_eq!(observed(&session), (Complete, 2));
    session.selector_source_changed(resource);
    session
        .refresh_selector(100, |_, _, _, cursor| {
            assert!(cursor.is_none());
            Some(SelectorPage {
                sources: vec![source(0)],
                empty_confirmed: true,
                next: Some(source(0).0),
            })
        })
        .unwrap();
    session.selector_source_changed(resource);
    session
        .refresh_selector(100, |_, _, _, cursor| {
            assert_eq!(cursor, Some(source(0).0));
            Some(SelectorPage {
                sources: Vec::new(),
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    assert_eq!(
        observed(&session),
        (Complete, 2),
        "do not publish a cut invalidated mid-scan"
    );
    session
        .refresh_selector(100, |_, _, _, cursor| {
            assert!(cursor.is_none());
            Some(SelectorPage {
                sources: vec![source(2)],
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    assert_eq!(observed(&session), (Complete, 1));
    session.selector_source_changed(resource);
    session
        .refresh_selector(100, |_, _, _, _| {
            Some(SelectorPage {
                sources: (0..=validation::MAX_SELECTOR_MATCHES).map(source).collect(),
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    let limit = validation::MAX_SELECTOR_MATCHES;
    assert_eq!(observed(&session), (Overflow, limit));
    assert_eq!(session.retained_bytes, prepaid);
    assert_eq!(session.selector_interests().count(), 1);
    let mut request = wire::ControlSelectorPageRequest {
        request: 1,
        resource,
        revision: 1,
        grant_revision: 1,
        cut: 0,
        offset: 0,
    };
    let mut received = Vec::new();
    while received.len() < limit {
        let result = session
            .selector_page(request, 100, wire::datagram::MAX_CONTROL_BYTES)
            .unwrap();
        let Some(wire::control_selector_page_result::Outcome::Page(page)) = result.outcome else {
            panic!("overflow page")
        };
        assert_eq!((page.status(), page.total as usize), (Overflow, limit));
        assert!(!page.matches.is_empty());
        if request.cut != 0 {
            assert_eq!(page.cut, request.cut);
        }
        received.extend(page.matches.into_iter().map(|address| address.track_id));
        request.request += 1;
        request.offset = u32::try_from(received.len()).unwrap();
        request.cut = page.cut;
    }
    assert_eq!(
        received,
        (0..limit)
            .map(|index| format!("camera-{index:03}"))
            .collect::<Vec<_>>()
    );
    use pulsebeam_core::auth::grants::{Action, Grant, GrantSet};
    let grant = Grant::new(
        vec!["room".into()],
        vec![Action::Subscribe],
        None,
        None,
        None,
    )
    .unwrap();
    session
        .authorization(
            900,
            2,
            ResourcePermissions::Grants {
                joined_room: Some(RoomId::new("room").unwrap()),
                grants: GrantSet::new(vec![grant]).unwrap(),
            },
        )
        .unwrap();
    assert!(
        session
            .selector_page(request, 100, wire::datagram::MAX_CONTROL_BYTES)
            .is_none()
    );
    assert_eq!(observed(&session), (Pending, 0));
    assert!(session.selector_scan_pending(100));
    session
        .refresh_selector(100, |_, _, _, _| {
            Some(SelectorPage {
                sources: vec![source(1)],
                empty_confirmed: true,
                next: None,
            })
        })
        .unwrap();
    assert_eq!(observed(&session), (Complete, 1));
    session
        .authorization(900, 3, ResourcePermissions::Denied)
        .unwrap();
    // A grant update during the original sweep requests another bounded pass.
    for _ in 0..2 {
        assert!(session.service_revocations(1).unwrap().is_empty());
    }
    assert!(!session.revocation_pending());
    assert!(!session.rows.contains_key(&Key::Owned(resource)));
    assert_eq!(
        session.control_result(resource, 100).unwrap().outcome,
        Some(wire::control_result::Outcome::Gone(failure(
            wire::FailureCode::PermissionDenied
        )))
    );
    assert!(!session.selector_scan_pending(100));
}

#[test]
fn successor_receipt_updates_independently_of_grant_and_is_cleared_on_close() {
    let mut session = NativeSession::new(NonZeroU64::MIN, NonZeroUsize::MIN, ResourceCarrier::Web);
    let receipt = |value, expires| wire::SuccessorReceipt {
        proof: vec![value],
        expires_at_unix_seconds: expires,
    };
    session
        .authorization(900, 1, ResourcePermissions::RoomBound)
        .unwrap();
    session.successor_receipt(receipt(1, 400)).unwrap();
    session.successor_receipt(receipt(2, 460)).unwrap();
    let state = session.session_state().unwrap();
    assert_eq!(state.authorization.as_ref().unwrap().revision, 1);
    assert!(state.successor_receipt.is_none());
    assert_eq!(
        session.current_successor_receipt(459),
        Some(&receipt(2, 460))
    );
    assert!(session.current_successor_receipt(460).is_none());
    session
        .authorization(1200, 2, ResourcePermissions::RoomBound)
        .unwrap();
    assert_eq!(
        session.current_successor_receipt(459),
        Some(&receipt(2, 460))
    );
    session
        .close(wire::CloseReason::ParticipantReplaced)
        .unwrap();
    assert!(session.session_state().unwrap().successor_receipt.is_none());
    assert!(session.current_successor_receipt(459).is_none());
    assert!(matches!(
        session.successor_receipt(receipt(3, 520)),
        Err(OutputError::InvalidObservation)
    ));
}

#[test]
fn missing_source_preparation_deadlines_expire_cancel_or_resolve_without_ending_the_source() {
    use crate::entity::{ConnectionId, ParticipantId, RoomId, TrackKind};
    use crate::participant::policy::ResourceObservation;
    use crate::track::TrackMeta;
    use pulsebeam_runtime::time::Instant;
    use std::{num::NonZeroU64, time::Duration};

    enum Outcome {
        Expire,
        Cancel,
        SourceArrives,
        SourceArrivesAfterIncompleteObservation,
        SourceArrivesAfterRenewal,
    }
    for outcome in [
        Outcome::Expire,
        Outcome::Cancel,
        Outcome::SourceArrives,
        Outcome::SourceArrivesAfterIncompleteObservation,
        Outcome::SourceArrivesAfterRenewal,
    ] {
        let connection = ConnectionId::new();
        let source = crate::entity::fixture_publication_at(
            connection,
            TrackKind::Data,
            "not-yet-observed",
            NonZeroU64::new(1).unwrap(),
        );
        let spec = subscription(&source.as_str());
        let count = if matches!(outcome, Outcome::Expire) {
            SELECT_WORK.saturating_mul(2).saturating_add(1)
        } else {
            1
        };
        let mut model = NativeSession::new(
            NonZeroU64::MIN,
            NonZeroUsize::new(count).unwrap(),
            ResourceCarrier::Native,
        );
        model
            .authorization(99, 1, ResourcePermissions::RoomBound)
            .unwrap();
        for reference in 1..=u64::try_from(count).unwrap() {
            assert!(resolve(&mut model, reference, 1, spec.clone(), 98).is_none());
        }
        assert!(!model.preparation_pending(100));
        assert!(model.source_waits.is_empty());
        model
            .authorization(10_000, 2, ResourcePermissions::RoomBound)
            .unwrap();
        let before = Instant::now();
        while model.preparation_pending(100) {
            for _ in 0..SELECT_WORK {
                let Some(work) = model.take_preparation().unwrap() else {
                    break;
                };
                assert!(
                    model
                        .prepare_execution(&work, 100, None, |_| None)
                        .unwrap()
                        .is_none()
                );
            }
        }
        assert_eq!(model.source_waits.len(), count);
        let wait = model.source_waits[&1].clone();
        assert!(wait.deadline >= before + Duration::from_secs(30));
        assert!(wait.deadline <= Instant::now() + Duration::from_secs(30));
        assert_eq!(
            model.deadline(),
            model.source_deadlines.first().map(|(at, _)| *at)
        );
        assert_eq!(
            model.rows[&Key::Owned(1)]
                .owned
                .as_ref()
                .unwrap()
                .execution_bytes,
            4096
        );
        model
            .service_source_waits(100, wait.deadline - Duration::from_nanos(1), |_| false)
            .unwrap();
        assert_eq!(model.source_waits.len(), count);
        assert!(!matches!(
            model.rows[&Key::Owned(1)].value.value,
            Some(wire::confirmed_state::Value::Owned(_))
        ));
        match outcome {
            Outcome::Expire => {
                let last = u64::try_from(count).unwrap();
                model.wake_source_wait(last);
                model.wake_source_wait(last);
                let checked = std::cell::Cell::new(0_usize);
                model
                    .service_source_waits(100, Instant::now(), |_| {
                        checked.set(checked.get().saturating_add(1));
                        false
                    })
                    .unwrap();
                assert_eq!(checked.get(), 1);
                assert!(!model.preparation_pending(100));
                assert_eq!(model.source_waits[&1].deadline, wait.deadline);
                let at = model.source_deadlines.last().unwrap().0;
                while !model.source_waits.is_empty() {
                    let remaining = model.source_waits.len();
                    model.service_source_waits(131, at, |_| false).unwrap();
                    assert_eq!(model.source_waits.len(), remaining.saturating_sub(16));
                }
                for reference in 1..=u64::try_from(count).unwrap() {
                    assert!(!model.rows.contains_key(&Key::Owned(reference)));
                    assert!(
                        matches!(model.control_result(reference,131).unwrap().outcome,Some(wire::control_result::Outcome::Gone(error)) if error.code()==wire::FailureCode::InternalFailure)
                    );
                }
            }
            Outcome::Cancel => {
                cutoff(&mut model, 1, 2);
                model
                    .service_source_waits(100, Instant::now(), |_| false)
                    .unwrap();
                model
                    .observe_resource(ResourceObservation::Released { binding: 1 })
                    .unwrap();
                assert!(!model.rows.contains_key(&Key::Owned(1)));
                assert!(matches!(
                    model.control_result(1, 100).unwrap().outcome,
                    Some(wire::control_result::Outcome::Retired(_))
                ));
            }
            Outcome::SourceArrives
            | Outcome::SourceArrivesAfterIncompleteObservation
            | Outcome::SourceArrivesAfterRenewal => {
                let revision = if matches!(outcome, Outcome::SourceArrivesAfterRenewal) {
                    3
                } else {
                    2
                };
                if revision == 3 {
                    model
                        .authorization(10_000, revision, ResourcePermissions::RoomBound)
                        .unwrap();
                }
                let owner = ParticipantId::new("source").unwrap();
                let track = Track::data_publication(
                    TrackMeta {
                        room: crate::entity::ProjectRoomKey::fixture(RoomId::new("room").unwrap()),
                        id: source,
                        origin: owner,
                        connection_id: connection,
                        track_id: Some(crate::entity::TrackId::new("not-yet-observed").unwrap()),
                    },
                    wire::DataDelivery::Ordered,
                );
                if matches!(outcome, Outcome::SourceArrivesAfterIncompleteObservation) {
                    let mut incomplete = track.clone();
                    incomplete.meta_mut().track_id = None;
                    assert!(track_descriptor(&incomplete).is_none());
                    model.source_wait_changed();
                    model
                        .service_source_waits(100, Instant::now(), |_| {
                            track_descriptor(&incomplete).is_some()
                        })
                        .unwrap();
                    assert_eq!(model.source_waits[&1].deadline, wait.deadline);
                }
                model.source_wait_changed();
                model
                    .service_source_waits(100, Instant::now(), |id| id == source)
                    .unwrap();
                assert!(model.source_waits.is_empty());
                let work = model.take_preparation().unwrap().unwrap();
                assert!(work.scope().sequence > wait.work.scope().sequence);
                assert_eq!(work.grant_revision, revision);
                if matches!(outcome, Outcome::SourceArrivesAfterIncompleteObservation) {
                    let mut replacement = track.clone();
                    let replacement_connection = ConnectionId::new();
                    replacement.meta_mut().connection_id = replacement_connection;
                    replacement.meta_mut().id = crate::entity::fixture_publication_at(
                        replacement_connection,
                        TrackKind::Data,
                        "not-yet-observed",
                        NonZeroU64::new(1).unwrap(),
                    );
                    let before_rejection = model.retained_bytes;
                    assert!(
                        matches!(model.compile_execution(&work,None,|_|Some(&replacement)),Err(error) if error.code==wire::FailureCode::Incompatible as i32)
                    );
                    assert_eq!(model.retained_bytes, before_rejection);
                    assert!(
                        model.rows[&Key::Owned(1)]
                            .owned
                            .as_ref()
                            .unwrap()
                            .receiver_source
                            .is_none()
                    );
                }
                let mut raw = track;
                let Track::Data(data) = &mut raw else {
                    panic!("data source")
                };
                data.facts.topic_delivery = None;
                data.facts.clock_rate = 48_000;
                let before = model.retained_bytes;
                assert!(matches!(
                    model.compile_execution(&work,None,|_|Some(&raw)),
                    Err(error) if error.code() == wire::FailureCode::Incompatible
                ));
                assert_eq!(model.retained_bytes, before);
                let Track::Data(data) = &mut raw else {
                    panic!("data source")
                };
                data.facts.clock_rate = 90_000;
                model
                    .compile_execution(&work, None, |_| Some(&raw))
                    .unwrap();
                let receiver = model.rows[&Key::Owned(1)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .receiver_source
                    .as_ref()
                    .unwrap();
                assert_eq!(Some(&receiver.track), track_descriptor(&raw).as_ref());
            }
        }
        assert!(model.source_waits.is_empty());
        assert!(model.source_deadlines.is_empty());
        assert!(!model.source_scan);
        model
            .service_source_waits(131, wait.deadline, |_| false)
            .unwrap();
        assert!(model.source_waits.is_empty());
    }
}

fn publication(label: &str, enabled: bool) -> wire::ResourceSpec {
    wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(enabled),
            receive: None,
        }),
        declaration: Some(wire::resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: label.to_owned(),
                kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                    opaque: Some(wire::OpaqueOptions::topic(wire::DataDelivery::Ordered)),
                    binding: Some(
                        wire::SctpRtpInstance {
                            stream_id: 2,
                            primary: 1,
                            rtcp_sender: 99,
                        }
                        .install(90_000, 1058)
                        .track_binding(),
                    ),
                })),
            },
        )),
    }
}

#[test]
fn sctp_publication_keeps_its_exact_transport_in_the_execution_plan() {
    use crate::control::native::Publication;
    let parameters = wire::SctpRtpInstance {
        stream_id: 2,
        primary: 3,
        rtcp_sender: 99,
    };
    let sctp = parameters
        .install(90_000, 1058)
        .track_binding()
        .transport
        .unwrap();
    let spec = |delivery: wire::DataDelivery, transport| {
        let mut spec = publication("events", true);
        let Some(wire::resource_spec::Declaration::Publication(publication)) =
            &mut spec.declaration
        else {
            panic!("publication")
        };
        let Some(wire::publication_spec::Kind::Data(data)) = &mut publication.kind else {
            panic!("DATA publication")
        };
        data.opaque = Some(wire::OpaqueOptions::topic(delivery));
        data.binding = Some(wire::TrackBinding {
            transport: Some(transport),
        });
        spec
    };
    let Some((Publication::Data(data), _)) =
        crate::control::native::publication(&spec(wire::DataDelivery::Lossy, sctp.clone()), None)
            .unwrap()
    else {
        panic!("DATA execution plan")
    };
    assert_eq!(
        data.parameters,
        parameters.install(90_000, 1058).rtp_scope().unwrap()
    );
    assert!(
        crate::control::native::publication(&spec(wire::DataDelivery::Latest, sctp.clone()), None)
            .is_ok()
    );
    let mut session = datagrams(1);
    assert!(
        resolve(
            &mut session,
            1,
            1,
            spec(wire::DataDelivery::Lossy, sctp),
            100
        )
        .is_none()
    );
    let work = session.take_preparation().unwrap().unwrap();
    assert!(
        matches!(session.compile_execution(&work, None, |_| None).unwrap().into_action(),
        ExecutionAction::Prepare { resource: crate::control::native::PreparedResource::Publication(Publication::Data(data),_), .. }
            if data.parameters == parameters.install(90_000,1058).rtp_scope().unwrap())
    );
}

fn subscription(publication_id: &str) -> wire::ResourceSpec {
    wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
        declaration: Some(wire::resource_spec::Declaration::Subscription(
            wire::SubscriptionSpec {
                publication_id: publication_id.to_owned(),
                kind: wire::TrackKind::Data as i32,
                source_room: "room".into(),
                binding: Some(crate::control::native::fixture::sctp_binding(2)),
            },
        )),
    }
}

fn source(reference: u64, label: &str) -> wire::Track {
    wire::Track {
        publication_id: format!("source-{reference}"),
        participant_id: "owner".into(),
        room_id: "room".into(),
        track_id: label.into(),
        kind: Some(wire::track::Kind::Data(wire::DataTrack::topic(
            wire::DataDelivery::Latest,
        ))),
    }
}

fn live(session: &NativeSession, work: &Preparation) -> wire::LiveResource {
    let spec = session.preparation_spec(work).unwrap();
    let Some(wire::resource_spec::Declaration::Publication(publication)) = &spec.declaration else {
        panic!("publication fixture")
    };
    let mut track = source(work.reference, &publication.track_id);
    if let Some(wire::publication_spec::Kind::Data(data)) = &publication.kind {
        track.kind = Some(wire::track::Kind::Data(wire::DataTrack::topic(
            data.opaque.unwrap().topic_delivery(),
        )));
    }
    let enabled = spec.settings.as_ref().unwrap().enabled == Some(true);
    wire::LiveResource {
        spec: Some(spec.clone()),
        participant: Some(wire::Participant {
            participant_id: "owner".into(),

            room_id: "room".into(),
        }),
        track: Some(track),
        execution: if enabled {
            wire::ExecutionStatus::Installed
        } else {
            wire::ExecutionStatus::Disabled
        } as i32,
        execution_failure: None,
        activity: None,
    }
}

fn admit(session: &mut NativeSession, reference: u64, spec: wire::ResourceSpec) {
    assert!(resolve(session, reference, 1, spec, 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let value = live(session, &work);
    assert!(session.complete(work, Ok(value), 100).unwrap());
}

fn owned(session: &NativeSession, reference: u64) -> &wire::ConfirmedState {
    &session.rows.get(&Key::Owned(reference)).unwrap().value
}

#[test]
fn publication_admission_is_bounded_including_pending_and_releases_after_cutoff() {
    let capacity = MAX_PUBLICATIONS;
    let limit = u64::try_from(capacity).unwrap();
    let mut session = datagrams(capacity + 3);
    for resource in 1..=limit {
        assert!(
            resolve(
                &mut session,
                resource,
                1,
                publication(&format!("topic-{resource}"), true),
                100
            )
            .is_none()
        );
    }
    assert_eq!(session.publications.len(), capacity);
    assert!(resolve(&mut session, limit + 1, 1, subscription("source"), 100).is_none());
    assert!(
        matches!(resolve(&mut session,limit+2,1,publication("excess",true),100).unwrap().outcome,Some(wire::control_result::Outcome::Failure(error)) if error.code()==wire::FailureCode::CapacityExceeded)
    );
    assert!(!session.rows.contains_key(&Key::Owned(limit + 2)));
    for _ in 1..=limit {
        let work = session.take_preparation().unwrap().unwrap();
        assert!(work.reference <= limit);
        let value = live(&session, &work);
        assert!(session.complete(work, Ok(value), 100).unwrap());
    }
    assert_eq!(
        session.take_preparation().unwrap().unwrap().reference,
        limit + 1
    );
    assert!(resolve(&mut session, 1, 2, publication("topic-1", false), 100).is_none());
    cutoff(&mut session, 1, 3);
    assert_eq!(session.publications.len(), capacity);
    session.cutoff_complete(1).unwrap();
    assert_eq!(session.publications.len(), capacity - 1);
    assert!(
        resolve(
            &mut session,
            limit + 3,
            1,
            publication("topic-1", true),
            100
        )
        .is_none()
    );
    session.cutoff_complete(1).unwrap();
    assert_eq!(session.publications.len(), capacity);
    assert_eq!(
        session
            .publications
            .get(&(wire::TrackKind::Data as i32, "topic-1".into())),
        Some(&(limit + 3))
    );
}
#[test]
fn rejected_update_preserves_acceptance_and_publication_reservation() {
    let mut session = datagrams(2);
    assert!(resolve(&mut session, 1, 1, publication("topic", true), 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let value = live(&session, &work);
    assert!(session.complete(work, Ok(value), 100).unwrap());
    let accepted = owned(&session, 1).value.clone();
    for (resource, revision, label) in [(1, 2, "renamed"), (3, 1, "topic")] {
        assert!(
            matches!(resolve(&mut session,resource,revision,publication(label,true),100).unwrap().outcome,Some(wire::control_result::Outcome::Failure(error)) if error.code()==wire::FailureCode::InvalidConfiguration)
        );
    }
    assert_eq!(owned(&session, 1).value, accepted);
    assert_eq!(owned(&session, 1).evaluated_revision, 1);
    assert!(!session.rows.contains_key(&Key::Owned(3)));
    assert_eq!(
        session
            .publications
            .get(&(wire::TrackKind::Data as i32, "topic".into())),
        Some(&1)
    );
    use crate::participant::policy::{
        ExecutionFailure, ExecutionFailureContext as Context, ExecutionFailureKind as Kind,
    };
    for (revision, (kind, context, code, diagnostic)) in (4..).zip([
        (
            Kind::Invalid,
            None,
            wire::FailureCode::InvalidConfiguration,
            "",
        ),
        (Kind::Unsupported, None, wire::FailureCode::Unsupported, ""),
        (
            Kind::Conflict,
            Some(Context::ReceiverVideoSlot),
            wire::FailureCode::Incompatible,
            "native receiver MID already has a video output",
        ),
        (
            Kind::Capacity,
            Some(Context::PrepareReceiver),
            wire::FailureCode::CapacityExceeded,
            "native receiver transport preparation failed",
        ),
        (
            Kind::Internal,
            Some(Context::InstallReceiver),
            wire::FailureCode::InternalFailure,
            "native receiver transport installation failed",
        ),
        (Kind::Retired, None, wire::FailureCode::ResourceGone, ""),
    ]) {
        assert!(resolve(&mut session, 1, revision, publication("topic", false), 100).is_none());
        let work = session.take_preparation().unwrap().unwrap();
        session
            .observe_completion(crate::control::native::ExecutionCompletion {
                work,
                result: Err(ExecutionFailure { kind, context }),
                released: false,
                unix_now: 100,
            })
            .unwrap();
        let value = owned(&session, 1);
        assert_eq!(value.value, accepted);
        assert_eq!(value.evaluated_revision, revision);
        let result = session.control_result(1, 100).unwrap();
        assert_eq!(result.revision, revision);
        assert!(
            matches!(result.outcome,Some(wire::control_result::Outcome::Failure(error)) if error.code()==code && error.diagnostic==diagnostic)
        );
        assert!(
            session.rows[&Key::Owned(1)]
                .owned
                .as_ref()
                .unwrap()
                .active
                .is_none()
        );
        assert_eq!(
            session
                .publications
                .get(&(wire::TrackKind::Data as i32, "topic".into())),
            Some(&1)
        );
    }
    assert!(session.take_preparation().unwrap().is_none());
    assert_eq!(owned(&session, 1).value, accepted);
}

#[test]
fn execution_attempts_and_grants_fence_stale_work_and_expired_commits() {
    let mut session = datagrams(1);
    assert!(resolve(&mut session, 1, 1, publication("topic", true), 100).is_none());
    let stale = session.take_preparation().unwrap().unwrap();
    let stale_value = live(&session, &stale);
    let prepaid = session.retained_bytes;
    session.defer_preparation(stale).unwrap();
    let old = session.take_preparation().unwrap().unwrap();
    assert!(old.scope().sequence > stale.scope().sequence);
    assert_eq!(old.revision, stale.revision);
    assert_eq!(old.grant_revision, stale.grant_revision);
    assert!(session.preparation_spec(&stale).is_none());
    assert!(
        !session
            .complete(stale, Ok(stale_value.clone()), 100)
            .unwrap()
    );
    session.defer_preparation(stale).unwrap();
    assert!(session.preparation_current(&old, 100).unwrap());
    assert_eq!(session.retained_bytes, prepaid);
    let old_value = live(&session, &old);
    session
        .authorization(9000, 2, ResourcePermissions::RoomBound)
        .unwrap();
    session
        .authorization(20000, 1, ResourcePermissions::RoomBound)
        .unwrap();
    assert_eq!(session.grant_revision, 2);
    assert!(session.preparation_spec(&old).is_none());
    assert!(!session.complete(old, Ok(old_value), 100).unwrap());
    let next = session.take_preparation().unwrap().unwrap();
    let next_value = live(&session, &next);
    assert!(!session.complete(next, Ok(next_value), 9000).unwrap());
    assert_eq!(owned(&session, 1).evaluated_revision, 0);
    assert!(owned(&session, 1).rejection.is_none());
    session
        .authorization(20000, 3, ResourcePermissions::RoomBound)
        .unwrap();
    let current = session.take_preparation().unwrap().unwrap();
    assert!(!session.complete(stale, Ok(stale_value), 9000).unwrap());
    assert!(session.preparation_current(&current, 9000).unwrap());
    let value = live(&session, &current);
    assert!(session.complete(current, Ok(value), 9000).unwrap());
    assert_eq!(owned(&session, 1).evaluated_revision, 1);
}

#[test]
fn queued_publication_is_rechecked_before_endpoint_handoff() {
    let mut session = datagrams(1);
    assert!(session.service_revocations(0).unwrap().is_empty());
    assert!(!session.revocation_pending());
    assert!(resolve(&mut session, 1, 1, publication("topic", true), 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let command = session.compile_execution(&work, None, |_| None).unwrap();
    assert!(session.command_current(&command, 100).unwrap());
    let owned = session.rows[&Key::Owned(1)].owned.as_ref().unwrap();
    assert!(owned.execution_bytes > 0);
    assert_eq!(owned.storage_sequence, work.scope().sequence);

    session
        .authorization(20_000, 2, ResourcePermissions::Denied)
        .unwrap();
    assert!(!session.command_current(&command, 100).unwrap());
    let owned = session.rows[&Key::Owned(1)].owned.as_ref().unwrap();
    assert_eq!(owned.execution_bytes, 0);
    assert!(owned.active.is_none());
    let commands = session.service_revocations(1).unwrap();
    assert!(matches!(commands.as_slice(), [retire] if matches!(
        retire.action, ExecutionAction::Retire(_)
    )));
}

#[test]
fn discarded_local_preparation_does_not_restore_released_storage() {
    use crate::participant::policy::ResourceObservation;

    for release_first in [false, true] {
        let mut session = datagrams(1);
        assert!(resolve(&mut session, 1, 1, publication("topic", true), 100).is_none());
        let prior = session.take_preparation().unwrap().unwrap();
        session.compile_execution(&prior, None, |_| None).unwrap();
        let value = live(&session, &prior);
        assert!(session.complete(prior, Ok(value), 100).unwrap());

        assert!(resolve(&mut session, 1, 2, publication("topic", false), 100).is_none());
        let local = session.take_preparation().unwrap().unwrap();
        let mut command = session.compile_execution(&local, None, |_| None).unwrap();
        let storage = |session: &NativeSession| {
            let owned = session.rows[&Key::Owned(1)].owned.as_ref().unwrap();
            (owned.storage_sequence, owned.execution_bytes)
        };
        let (sequence, paid) = storage(&session);
        assert_eq!(sequence, local.scope().sequence);
        assert!(paid > 0);
        let prior_sequence = prior.scope().sequence;
        let release = ResourceObservation::StorageReleased {
            binding: 1,
            sequence: prior_sequence,
        };
        if release_first {
            command.storage_released(1, prior_sequence);
            session.observe_resource(release).unwrap();
            assert_eq!(storage(&session), (sequence, paid));
        }

        session
            .authorization(20_000, 2, ResourcePermissions::RoomBound)
            .unwrap();
        assert!(!session.command_current(&command, 100).unwrap());
        if !release_first {
            assert_eq!(storage(&session), (prior_sequence, paid));
            session
                .observe_resource(ResourceObservation::StorageReleased {
                    binding: 1,
                    sequence: prior_sequence,
                })
                .unwrap();
        }
        assert_eq!(storage(&session), (0, 0));
        let retry = session.take_preparation().unwrap().unwrap();
        assert_eq!(retry.scope().authorization, 2);
        assert_eq!(retry.revision, local.revision);
        assert!(session.take_preparation().unwrap().is_none());
    }
}

#[test]
fn terminal_lifetimes_retain_only_the_reducer_tombstone() {
    let mut session = datagrams(512);
    let baseline = session.retained_bytes;
    for index in 0..512 {
        let reference = index + 1;
        assert!(resolve(&mut session, reference, 1, publication("topic", true), 100).is_none());
        let work = session.take_preparation().unwrap().unwrap();
        assert!(matches!(
            session
                .compile_execution(&work, None, |_| panic!(
                    "publication needs no receiver context"
                ))
                .unwrap().into_action(),
            ExecutionAction::Prepare { work: issued, resource: crate::control::native::PreparedResource::Publication(
                crate::control::native::Publication::Data(_),_
            ) } if issued == work
        ));
        let prepaid = session.retained_bytes;
        session
            .compile_execution(&work, None, |_| {
                panic!("publication needs no receiver context")
            })
            .unwrap();
        assert_eq!(session.retained_bytes, prepaid);
        let work = if index == 0 {
            use crate::control::native::{ExecutionCompletion, ExecutionDeferral};
            session
                .observe_deferral(ExecutionDeferral {
                    work,
                    retained_sequence: Some(work.scope().sequence),
                })
                .unwrap();
            let current = session.take_preparation().unwrap().unwrap();
            session
                .compile_execution(&current, None, |_| panic!("publication context"))
                .unwrap();
            session
                .observe_deferral(ExecutionDeferral {
                    work,
                    retained_sequence: Some(work.scope().sequence),
                })
                .unwrap();
            session
                .observe_deferral(ExecutionDeferral {
                    work,
                    retained_sequence: None,
                })
                .unwrap();
            session
                .observe_completion(ExecutionCompletion {
                    work,
                    result: Err(crate::participant::policy::ExecutionFailureKind::Internal.into()),
                    released: true,
                    unix_now: 100,
                })
                .unwrap();
            assert_eq!(session.retained_bytes, prepaid);
            assert_eq!(
                session.rows[&Key::Owned(reference)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .active,
                Some(current.stamp())
            );
            session
                .observe_resource(
                    crate::participant::policy::ResourceObservation::StorageReleased {
                        binding: reference,
                        sequence: work.scope().sequence,
                    },
                )
                .unwrap();
            assert_eq!(session.retained_bytes, prepaid);
            session
                .observe_deferral(ExecutionDeferral {
                    work: current,
                    retained_sequence: Some(work.scope().sequence),
                })
                .unwrap();
            assert_eq!(
                session.rows[&Key::Owned(reference)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .storage_sequence,
                work.scope().sequence
            );
            session
                .observe_resource(
                    crate::participant::policy::ResourceObservation::StorageReleased {
                        binding: reference,
                        sequence: current.scope().sequence,
                    },
                )
                .unwrap();
            assert_eq!(session.retained_bytes, prepaid - Preparation::bytes());
            session
                .observe_deferral(ExecutionDeferral {
                    work,
                    retained_sequence: None,
                })
                .unwrap();
            assert_eq!(
                session.rows[&Key::Owned(reference)]
                    .owned
                    .as_ref()
                    .unwrap()
                    .execution_bytes,
                0
            );
            let resumed = session.take_preparation().unwrap().unwrap();
            session
                .compile_execution(&resumed, None, |_| panic!("publication context"))
                .unwrap();
            session
                .observe_resource(
                    crate::participant::policy::ResourceObservation::StorageReleased {
                        binding: reference,
                        sequence: work.scope().sequence,
                    },
                )
                .unwrap();
            assert_eq!(session.retained_bytes, prepaid);
            resumed
        } else {
            work
        };
        let value = live(&session, &work);
        assert!(session.complete(work, Ok(value), 100).unwrap());
        cutoff(&mut session, reference, 2);
        session.cutoff_complete(reference).unwrap();
        assert!(matches!(
            session.control_result(reference, 100).unwrap().outcome,
            Some(wire::control_result::Outcome::Retired(_))
        ));
        assert!(session.rows.contains_key(&Key::Owned(reference)));
        session
            .observe_resource(
                crate::participant::policy::ResourceObservation::StorageReleased {
                    binding: reference,
                    sequence: work.scope().sequence,
                },
            )
            .unwrap();
        assert_eq!(session.rows.len(), 1);
        assert_eq!(session.order.len(), 1);
        assert!(session.preparations.is_empty());
        assert!(session.publications.is_empty());
        assert_eq!(session.retained_bytes, baseline);
    }
}

#[test]
fn preparation_completion_cannot_replace_the_model_owned_target() {
    assert!(!std::mem::needs_drop::<Preparation>());
    for change_declaration in [false, true] {
        let mut session = datagrams(1);
        let original = publication("topic", true);
        assert!(resolve(&mut session, 1, 1, original.clone(), 100).is_none());
        let previous = session.take_preparation().unwrap().unwrap();
        let ExecutionAction::Retire(retirement) = session
            .retirement_command(previous.reference)
            .unwrap()
            .into_action()
        else {
            panic!("retirement command");
        };
        assert_eq!(retirement.sequence, previous.scope().sequence + 1);
        session.defer_preparation(previous).unwrap();
        let work = session.take_preparation().unwrap().unwrap();
        assert_eq!(work.scope().sequence, retirement.sequence + 1);
        let cross_scoped = ProjectedExecution {
            work: previous,
            live: live(&session, &work),
        };
        let before = session.retained_bytes;
        assert!(matches!(
            session.complete_projected(work, Ok(cross_scoped), 100),
            Err(OutputError::InvalidObservation)
        ));
        assert_eq!(session.retained_bytes, before);
        assert!(session.preparation_current(&work, 100).unwrap());
        assert_eq!(session.preparation_spec(&work), Some(&original));
        let mut fabricated = live(&session, &work);
        let spec = fabricated.spec.as_mut().unwrap();
        if change_declaration {
            let Some(wire::resource_spec::Declaration::Publication(declaration)) =
                &mut spec.declaration
            else {
                panic!("publication")
            };
            declaration.track_id = "different".into();
        } else {
            spec.settings.as_mut().unwrap().enabled = Some(false);
        }
        let before = session.retained_bytes;
        assert!(matches!(
            session.complete(work, Ok(fabricated), 100),
            Err(OutputError::InvalidObservation)
        ));
        assert_eq!(session.retained_bytes, before);
        assert_eq!(owned(&session, 1).evaluated_revision, 0);
        assert_eq!(session.preparation_spec(&work), Some(&original));
        assert!(session.preparation_current(&work, 100).unwrap());
        let accepted = live(&session, &work);
        assert!(session.complete(work, Ok(accepted), 100).unwrap());
        assert!(session.preparation_spec(&work).is_none());
    }
}

#[test]
fn data_projection_uses_actual_metadata_without_a_payload_format_or_activity_claim() {
    use crate::entity::{ConnectionId, RoomId, TrackKind};
    use crate::track::{Track, TrackMeta};
    let mut session = datagrams(3);
    let connection = ConnectionId::new();
    let origin = crate::entity::fixture_participant_id();
    let room = RoomId::new("discovery").unwrap();
    for (index, lane) in [
        wire::DataDelivery::Latest,
        wire::DataDelivery::Lossy,
        wire::DataDelivery::Ordered,
    ]
    .into_iter()
    .enumerate()
    {
        let reference = index as u64 * 2 + 1;
        let label = format!("Literal_{lane:?}");
        let id = crate::entity::fixture_publication(connection, TrackKind::Data, &label);
        let source = Track::opaque(
            TrackMeta {
                room: crate::entity::ProjectRoomKey::fixture(room),
                id,
                origin,
                connection_id: connection,
                track_id: Some(crate::entity::TrackId::new(&label).unwrap()),
            },
            wire::DataTrack::topic(lane),
            std::num::NonZeroU64::new(reference),
        );
        let observed = track_descriptor(&source).unwrap();
        assert_eq!(observed.publication_id, id.as_str());
        assert_eq!(observed.participant_id, origin.as_str());
        assert_eq!(observed.track_id, label);
        assert_eq!(
            observed.kind,
            Some(wire::track::Kind::Data(wire::DataTrack::topic(lane)))
        );
        let compatible = subscription(&observed.publication_id);
        let mut smaller = compatible.clone();
        let Some(wire::resource_spec::Declaration::Subscription(sub)) = &mut smaller.declaration
        else {
            panic!()
        };
        let Some(wire::track_binding::Transport::Sctp(parameters)) =
            &mut sub.binding.as_mut().unwrap().transport
        else {
            panic!()
        };
        parameters.packet_bytes = 1036;
        let admit = |spec| crate::control::native::receiver(spec, &source, &observed, None, true);
        assert!(admit(&compatible).is_ok());
        assert!(matches!(
            admit(&smaller),
            Err(wire::FailureCode::Incompatible)
        ));
        assert!(admit(&compatible).is_ok());
        let descriptor = observed;
        let mut spec = publication(&label, true);
        let Some(wire::resource_spec::Declaration::Publication(declaration)) =
            &mut spec.declaration
        else {
            panic!("publication")
        };
        let Some(wire::publication_spec::Kind::Data(data)) = &mut declaration.kind else {
            panic!("data")
        };
        data.opaque = Some(wire::OpaqueOptions::topic(lane));
        assert!(resolve(&mut session, reference, 1, spec.clone(), 100).is_none());
        let work = session.take_preparation().unwrap().unwrap();
        let fact = crate::participant::policy::PublicationExecution {
            track: source,
            enabled: true,
            active: true,
        };
        let projected = session.project_publication(&work, &fact).unwrap();
        let live = &projected.live;
        assert_eq!(live.spec, Some(spec));
        assert_eq!(live.track, Some(descriptor));
        assert_eq!(
            live.participant.as_ref().unwrap().participant_id,
            origin.as_str()
        );
        assert_eq!(live.participant.as_ref().unwrap().room_id, room.as_str());
        assert_eq!(live.execution, wire::ExecutionStatus::Installed as i32);
        assert!(live.activity.is_none());
        assert!(matches!(
            session
                .complete_execution(
                    work,
                    Ok(ResourceExecution::Publication(Box::new(fact))),
                    100,
                )
                .unwrap(),
            ExecutionDisposition::Accepted
        ));
        assert!(matches!(
            session
                .complete_execution(
                    work,
                    Err(crate::participant::policy::ExecutionFailureKind::Internal.into()),
                    100,
                )
                .unwrap(),
            ExecutionDisposition::Deferred
        ));
        assert!(
            matches!(session.control_result(reference,100).unwrap().outcome,Some(wire::control_result::Outcome::Live(value)) if value.publication_id==id.as_str() && value.activity.is_none())
        );
    }
}

#[test]
fn source_end_preserves_latest_evaluation_and_funds_retained_execution() {
    let mut session = datagrams(1);
    let base = session.retained_bytes;
    assert!(resolve(&mut session, 1, 1, publication("source", true), 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let value = live(&session, &work);
    assert!(session.complete(work, Ok(value), 100).unwrap());
    assert!(matches!(
        resolve(&mut session, 1, 2, publication("renamed", true), 100)
            .unwrap()
            .outcome,
        Some(wire::control_result::Outcome::Failure(_))
    ));
    session.reserve_execution(1, 8192).unwrap();
    let command = session
        .observe_resource(crate::participant::policy::ResourceObservation::Ended { binding: 1 })
        .unwrap()
        .unwrap();
    assert!(
        matches!(command.into_action(), ExecutionAction::Retire(scope) if scope.binding == 1 && scope.authorization == 1 && scope.sequence == session.execution_sequence)
    );
    assert!(
        session.rows[&Key::Owned(1)]
            .owned
            .as_ref()
            .unwrap()
            .cutoff_pending
    );
    session.cutoff_complete(1).unwrap();
    let result = session.control_result(1, 100).unwrap();
    assert_eq!(result.revision, 2);
    assert!(
        matches!(result.outcome,Some(wire::control_result::Outcome::Gone(error)) if error.code()==wire::FailureCode::ResourceGone)
    );
    assert!(session.rows.contains_key(&Key::Owned(1)));
    assert!(session.retained_bytes >= 8192);
    assert!(
        session
            .observe_resource(crate::participant::policy::ResourceObservation::Released {
                binding: 1
            })
            .unwrap()
            .is_none()
    );
    assert!(!session.rows.contains_key(&Key::Owned(1)));
    assert_eq!(session.retained_bytes, base);
}

#[test]
fn receiver_projection_is_prepaid_and_retained_without_catalog_state_until_cutoff() {
    let mut session = datagrams(1);
    let base = session.retained_bytes;
    session
        .authorization(99, 2, ResourcePermissions::RoomBound)
        .unwrap();
    let binding = |available| crate::participant::policy::ResourceObservation::ReceiverBinding {
        binding: 1,
        state: Some(crate::participant::policy::ReceiverBinding {
            available,
            rtp: None,
        }),
    };
    let mut track = source(1, "literal");
    let source_id = crate::entity::fixture_publication(
        crate::entity::ConnectionId::new(),
        crate::entity::TrackKind::Data,
        "literal",
    );
    track.publication_id = source_id.as_str();
    let execution = crate::participant::policy::ReceiverExecution {
        source: source_id,
        enabled: true,
        ready: true,
    };
    let owner = wire::Participant {
        participant_id: track.participant_id.clone(),
        room_id: "room".into(),
    };
    let spec = subscription(&track.publication_id);
    assert!(resolve(&mut session, 1, 1, spec.clone(), 98).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let before = session.retained_bytes;
    assert!(session.preparation_current(&work, 98).unwrap());
    session.observe_resource(binding(true)).unwrap();
    assert!(matches!(
        session.compile_execution(&work, None, |_| panic!("opened binding needs no source lookup")),
        Err(error) if error.code == wire::FailureCode::ResourceGone as i32
    ));
    assert_eq!(session.retained_bytes, before);
    assert!(matches!(
        session.reserve_receiver_source(&work, STATE_BYTES, owner.clone(), track.clone()),
        Err(OutputError::Capacity)
    ));
    assert_eq!(session.retained_bytes, before);
    let owned = session.rows[&Key::Owned(1)].owned.as_ref().unwrap();
    assert!(owned.receiver_source.is_none());
    assert_eq!(owned.execution_bytes, 0);
    session
        .reserve_receiver_source(&work, 8192, owner.clone(), track.clone())
        .unwrap();
    let source_bytes = session.rows[&Key::Owned(1)]
        .owned
        .as_ref()
        .unwrap()
        .receiver_source
        .as_ref()
        .unwrap()
        .bytes();
    assert_eq!(session.retained_bytes, before + 8192 + source_bytes);
    let before_observation = session.retained_bytes;
    assert!(
        session
            .observe_resource(crate::participant::policy::ResourceObservation::Receiver {
                binding: 1,
                execution
            })
            .unwrap()
            .is_none()
    );
    assert_eq!(session.retained_bytes, before_observation);
    let projected = session.project_receiver(&work, &execution).unwrap();
    let live = &projected.live;
    assert_eq!(live.execution(), wire::ExecutionStatus::Installed);
    assert!(live.execution_failure.is_none());
    assert_eq!(live.spec, Some(spec.clone()));
    assert_eq!(live.participant, Some(owner.clone()));
    assert_eq!(live.track, Some(track.clone()));
    assert!(
        !session
            .complete_projected(work, Ok(projected), 100)
            .unwrap()
    );
    assert!(
        session.rows[&Key::Owned(1)]
            .owned
            .as_ref()
            .unwrap()
            .receiver_source
            .is_some()
    );
    assert!(!matches!(
        session.rows[&Key::Owned(1)].value.value,
        Some(wire::confirmed_state::Value::Owned(_))
    ));
    session
        .authorization(10_000, 3, ResourcePermissions::RoomBound)
        .unwrap();
    let work = session.take_preparation().unwrap().unwrap();
    assert!(matches!(
        session
            .compile_execution(&work, None, |_| panic!(
                "opened deferred binding must be reused"
            ))
            .unwrap()
            .into_action(),
        ExecutionAction::Prepare {
            resource: crate::control::native::PreparedResource::Receiver(
                crate::control::native::ReceiverPreparation::Policy(_)
            ),
            ..
        }
    ));
    let projected = session.project_receiver(&work, &execution).unwrap();
    assert!(
        session
            .complete_projected(work, Ok(projected), 100)
            .unwrap()
    );
    assert!(
        session.rows[&Key::Owned(1)]
            .owned
            .as_ref()
            .unwrap()
            .receiver_source
            .is_none()
    );
    let result = session.control_result(1, 100).unwrap();
    assert!(
        matches!(result.outcome,Some(wire::control_result::Outcome::Live(live)) if live.publication_id==track.publication_id)
    );
    assert!(session.wants_media(1));
    assert!(session.receives_publication(1, &track.publication_id));
    assert!(
        matches!(session.take_lookup_changes().collect::<Vec<_>>().as_slice(),[(1,Some(name),None)] if name.track.as_str()=="literal" && name.room.as_str()=="room" && name.participant.as_str()=="owner" && name.kind==crate::entity::TrackKind::Data)
    );
    let mut disabled = spec;
    disabled.settings.as_mut().unwrap().enabled = Some(false);
    assert!(resolve(&mut session, 1, 2, disabled.clone(), 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    assert!(
        session
            .complete(work, Err(failure(wire::FailureCode::Incompatible)), 100)
            .unwrap()
    );
    assert!(session.receives_publication(1, &track.publication_id));
    session
        .observe_receiver_execution(
            1,
            &crate::participant::policy::ReceiverExecution {
                ready: false,
                ..execution
            },
        )
        .unwrap();
    assert!(
        matches!(&session.rows[&Key::Owned(1)].value.value,Some(wire::confirmed_state::Value::Owned(live)) if live.execution()==wire::ExecutionStatus::WaitingForSource)
    );
    assert!(session.wants_media(1));
    session.observe_receiver_execution(1, &execution).unwrap();
    assert!(session.take_lookup_changes().next().is_none());
    assert!(resolve(&mut session, 1, 3, disabled.clone(), 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let before_policy = session.retained_bytes;
    let before_policy_sequence = session.rows[&Key::Owned(1)]
        .owned
        .as_ref()
        .unwrap()
        .storage_sequence;
    session.observe_resource(binding(false)).unwrap();
    assert!(
        matches!(session.compile_execution(&work, None, |_| panic!("unavailable binding needs no source lookup")), Err(error) if error.code == wire::FailureCode::Incompatible as i32)
    );
    assert_eq!(
        session.rows[&Key::Owned(1)]
            .owned
            .as_ref()
            .unwrap()
            .storage_sequence,
        before_policy_sequence
    );
    session.observe_resource(binding(true)).unwrap();
    let ExecutionAction::Prepare {
        work: issued,
        resource:
            crate::control::native::PreparedResource::Receiver(
                crate::control::native::ReceiverPreparation::Policy(policy),
            ),
    } = session
        .compile_execution(&work, None, |_| {
            panic!("opened binding needs no source lookup")
        })
        .unwrap()
        .into_action()
    else {
        panic!("policy-only command");
    };
    assert!(issued == work);
    assert!(!policy.enabled && policy.video.is_none());
    assert_eq!(session.retained_bytes, before_policy);
    let disabled_execution = crate::participant::policy::ReceiverExecution {
        enabled: false,
        ready: false,
        ..execution
    };
    let wrong_source = crate::participant::policy::ReceiverExecution {
        source: crate::entity::fixture_publication(
            crate::entity::ConnectionId::new(),
            crate::entity::TrackKind::Data,
            "wrong-source",
        ),
        ..disabled_execution
    };
    assert!(
        matches!(session.project_receiver(&work, &wrong_source), Err(error) if error.code == wire::FailureCode::ResourceGone as i32)
    );
    assert!(!session.receives_publication(1, &wrong_source.source.as_str()));
    let projected = session
        .project_receiver(&work, &disabled_execution)
        .unwrap();
    let live = &projected.live;
    assert_eq!(live.execution(), wire::ExecutionStatus::Disabled);
    assert!(live.execution_failure.is_none());
    assert_eq!(live.spec, Some(disabled.clone()));
    assert_eq!(live.participant, Some(owner));
    assert_eq!(live.track, Some(track));
    assert!(matches!(
        session
            .complete_execution(
                work,
                Ok(ResourceExecution::Receiver(disabled_execution)),
                100,
            )
            .unwrap(),
        ExecutionDisposition::Accepted
    ));
    let paused = session.control_result(1, 100).unwrap();
    assert!(matches!(
        paused.outcome,
        Some(wire::control_result::Outcome::Live(_))
    ));
    session
        .observe_resource(crate::participant::policy::ResourceObservation::Receiver {
            binding: 1,
            execution: crate::participant::policy::ReceiverExecution {
                ready: false,
                ..execution
            },
        })
        .unwrap();
    assert_eq!(session.control_result(1, 100), Some(paused));
    assert!(!session.wants_media(1));
    assert!(!session.receives_publication(1, &source_id.as_str()));
    assert!(session.take_lookup_changes().eq([(1, None, None)]));
    assert!(resolve(&mut session, 1, 4, disabled.clone(), 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    assert!(matches!(
        session
            .complete_execution(work, Ok(ResourceExecution::Receiver(wrong_source)), 100,)
            .unwrap(),
        ExecutionDisposition::Rejected
    ));
    let row = &session.rows[&Key::Owned(1)];
    assert_eq!(row.value.evaluated_revision, 4);
    assert_eq!(
        row.value.rejection.as_ref().unwrap().code,
        wire::FailureCode::ResourceGone as i32
    );
    assert!(row.owned.as_ref().unwrap().active.is_none());
    assert!(resolve(&mut session, 1, 5, disabled, 100).is_none());
    let work = session.take_preparation().unwrap().unwrap();
    let before_rejection_sequence = session.rows[&Key::Owned(1)]
        .owned
        .as_ref()
        .unwrap()
        .storage_sequence;
    session.observe_resource(binding(false)).unwrap();
    assert!(
        session
            .prepare_execution(&work, 100, None, |_| panic!(
                "unavailable binding needs no source lookup"
            ))
            .unwrap()
            .is_none()
    );
    let value = &session.rows[&Key::Owned(1)].value;
    assert_eq!(value.evaluated_revision, 5);
    assert_eq!(
        session.rows[&Key::Owned(1)]
            .owned
            .as_ref()
            .unwrap()
            .storage_sequence,
        before_rejection_sequence
    );
    assert_eq!(
        value.rejection.as_ref().unwrap().code,
        wire::FailureCode::Incompatible as i32
    );
    assert!(
        session.rows[&Key::Owned(1)]
            .owned
            .as_ref()
            .unwrap()
            .active
            .is_none()
    );
    assert!(session.take_preparation().unwrap().is_none());
    cutoff(&mut session, 1, 6);
    session.cutoff_complete(1).unwrap();
    session.reserve_execution(1, 0).unwrap();
    assert!(!session.rows.contains_key(&Key::Owned(1)));
    assert_eq!(session.retained_bytes, base);
}

#[test]
fn private_counter_exhaustion_never_wraps() {
    let mut session = datagrams(1);
    assert!(
        resolve(
            &mut session,
            u64::MAX,
            u64::MAX,
            publication("last", true),
            100
        )
        .is_none()
    );
    session.version = u64::MAX;
    assert!(matches!(
        session.authorization(10000, 2, ResourcePermissions::RoomBound),
        Err(OutputError::Capacity)
    ));
    assert_eq!(session.version, u64::MAX);
    session.execution_sequence = u64::MAX;
    let retained = session.retained_bytes;
    assert!(matches!(
        session.retirement_command(1),
        Err(OutputError::Capacity)
    ));
    assert!(matches!(
        session.take_preparation(),
        Err(OutputError::Capacity)
    ));
    assert_eq!(session.execution_sequence, u64::MAX);
    assert_eq!(session.retained_bytes, retained);
}

#[test]
fn web_exact_lookup_checks_grant_before_resolution_and_creates_no_receiver() {
    use crate::entity::{ConnectionId, ParticipantId, ProjectRoomKey, RoomId, TrackId, TrackKind};
    use crate::track::TrackMeta;
    use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, TrackKind as GrantKind};
    use wire::control_source_lookup_result::Outcome;

    let mut model = NativeSession::new(NonZeroU64::MIN, NonZeroUsize::MIN, ResourceCarrier::Web);
    let room = RoomId::new("room").unwrap();
    let publisher = ParticipantId::new("publisher").unwrap();
    let grant = Grant::new(
        vec!["room".into()],
        vec![Action::Subscribe],
        Some("publisher".into()),
        Some(GrantKind::Data),
        Some("label".into()),
    )
    .unwrap();
    model
        .authorization(
            100,
            1,
            ResourcePermissions::Grants {
                joined_room: Some(room),
                grants: GrantSet::new(vec![grant]).unwrap(),
            },
        )
        .unwrap();
    let connection = ConnectionId::new();
    let track = Track::opaque(
        TrackMeta {
            room: ProjectRoomKey::fixture(room),
            id: crate::entity::fixture_publication(connection, TrackKind::Data, "label"),
            origin: publisher,
            connection_id: connection,
            track_id: Some(TrackId::new("label").unwrap()),
        },
        wire::DataTrack::topic(wire::DataDelivery::Ordered),
        Some(core::num::NonZeroU64::MIN),
    );
    let request = |grant_revision, track_id: &str| wire::ControlSourceLookupRequest {
        request: 7,
        grant_revision,
        source: Some(wire::LogicalSourceAddress {
            room: "room".into(),
            participant_id: "publisher".into(),
            kind: wire::TrackKind::Data.into(),
            track_id: track_id.into(),
        }),
    };
    assert!(
        !model
            .permissions
            .allows_source(Action::Discover, Some(publisher.as_str()), &track)
    );
    use std::task::Poll;
    assert!(
        model
            .lookup_source(request(1, "label"), 99, |_| Poll::Pending)
            .is_none()
    );
    let found = model
        .lookup_source(request(1, "label"), 99, |_| Poll::Ready(Some(&track)))
        .unwrap();
    assert_eq!(found.request, 7);
    assert_eq!(found.grant_revision, 1);
    assert!(
        matches!(found.outcome,Some(Outcome::Track(value)) if value.publication_id==track.id().as_str())
    );
    let mut replacement = track.clone();
    let next = ConnectionId::new();
    replacement.meta_mut().connection_id = next;
    replacement.meta_mut().id = crate::entity::fixture_publication(next, TrackKind::Data, "label");
    let lookup = |candidate: &Track| {
        model
            .lookup_source(request(1, "label"), 99, |_| Poll::Ready(Some(candidate)))
            .unwrap()
            .outcome
    };
    assert!(
        matches!(lookup(&replacement),Some(Outcome::Track(value)) if value.publication_id==replacement.id().as_str() && value.publication_id!=track.id().as_str())
    );
    replacement.meta_mut().track_id = Some(TrackId::new("Label").unwrap());
    assert_eq!(
        lookup(&replacement),
        Some(Outcome::Refused(wire::FailureCode::Incompatible.into()))
    );
    assert_eq!(
        model
            .lookup_source(request(1, "label"), 99, |_| Poll::Ready(None))
            .unwrap()
            .outcome,
        Some(Outcome::Absent(true))
    );
    let mut other_room = request(1, "label");
    other_room.source.as_mut().unwrap().room = "other".into();
    let mut other_publisher = request(1, "label");
    other_publisher.source.as_mut().unwrap().participant_id = "Publisher".into();
    for (query, now) in [
        (other_room, 99),
        (other_publisher, 99),
        (request(1, "Label"), 99),
        (request(1, "label"), 100),
    ] {
        let refused = model
            .lookup_source(query, now, |_| {
                panic!("unauthorized lookup resolved its source")
            })
            .unwrap();
        assert_eq!(
            refused.outcome,
            Some(Outcome::Refused(wire::FailureCode::PermissionDenied.into()))
        );
    }
    model
        .authorization(200, 2, ResourcePermissions::Denied)
        .unwrap();
    assert!(
        model
            .lookup_source(request(1, "label"), 101, |_| panic!(
                "stale grant reached resolution"
            ))
            .is_none()
    );
    assert!(!model.rows.keys().any(|key| matches!(key, Key::Owned(_))));
    assert!(model.take_preparation().unwrap().is_none());
}
