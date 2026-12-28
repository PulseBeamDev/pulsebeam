use super::*;
use crate::tests::{
    RunReconciliation,
    control::{Control, connected},
};
use crate::{DataDelivery, ResourceCommand, ResourceResult, TrackSpec};
use state::{control_source_lookup_result::Outcome, datagram::Request};

fn receive(agent: &mut Agent, room: &str, participant: &str, delivery: DataDelivery) -> u64 {
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::ReceiveData {
            spec: TrackSpec::Data {
                track_id: "events".into(),
                delivery,
            },
            source: crate::TrackSelector {
                room: room.into(),
                participant_id: participant.into(),
                track_id: "events".into(),
            },
        })
        .unwrap()
    else {
        panic!("receive owner")
    };
    owner
}

fn take_lookup(agent: &mut Agent, control: &Control) -> state::ControlSourceLookupRequest {
    loop {
        let Request::SourceLookup(request) = control.next(agent) else {
            panic!("source lookup request")
        };
        let address = request.source.as_ref().unwrap();
        if address.room == "room" && address.participant_id == "alice" {
            assert_eq!(address.track_id, "events");
            return request;
        }
    }
}

fn source(publication: &str, delivery: state::DataDelivery) -> Outcome {
    Outcome::Track(state::Track {
        publication_id: publication.into(),
        participant_id: "alice".into(),
        room_id: "room".into(),
        track_id: "events".into(),
        kind: Some(state::track::Kind::Data(state::DataTrack::topic(delivery))),
    })
}

fn recheck(agent: &mut Agent) {
    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(
            matches!(
                effect,
                Effect::Timer(_) | Effect::Rtc(RtcEffect::CreateDataChannel { .. })
            ),
            "unexpected effect: {effect:?}"
        );
    }
    let (timer, _) = agent.data_expiry.expect("scheduled control recheck");
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
}

fn read_error(agent: &mut Agent, owner: u64) -> ErrorInfo {
    let error = agent
        .resource(ResourceCommand::ReadData { owner })
        .unwrap_err();
    ErrorInfo::from(&error)
}

fn assert_waiting(agent: &mut Agent, owner: u64) {
    assert_eq!(
        agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
        ResourceResult::Event { event: None }
    );
}

#[test]
fn rejected_exact_source_fails_only_its_cohort_with_a_durable_typed_cause() {
    for (failure, expected) in [
        (
            state::FailureCode::PermissionDenied,
            ErrorCode::PermissionDenied,
        ),
        (state::FailureCode::Incompatible, ErrorCode::Unsupported),
    ] {
        let (mut agent, control) = connected();

        let first = receive(&mut agent, "room", "alice", DataDelivery::Reliable);
        let second = receive(&mut agent, "room", "alice", DataDelivery::Latest);
        let bob = receive(&mut agent, "room", "bob", DataDelivery::Reliable);
        let other_room = receive(&mut agent, "other", "alice", DataDelivery::Reliable);

        let query = take_lookup(&mut agent, &control);

        control.lookup(&mut agent, query, Outcome::Refused(failure.into()));
        let first_state = agent.data_subscription_state(first).unwrap();
        let other_state = agent.data_subscription_state(other_room).unwrap();
        assert_eq!(
            first_state.source_status,
            crate::ffi::SubscriptionSourceStatus::Rejected
        );
        assert_eq!(
            first_state.error.as_ref().map(|value| value.code),
            Some(expected)
        );
        assert_eq!(other_state.selector.unwrap().room, "other");
        assert_eq!(
            other_state.source_status,
            crate::ffi::SubscriptionSourceStatus::Pending
        );
        assert_eq!(other_state.error, None);
        let error = read_error(&mut agent, first);
        assert_eq!(error.code, expected);

        assert_eq!(read_error(&mut agent, second), error);
        assert_eq!(read_error(&mut agent, first), error);
        assert_waiting(&mut agent, bob);
        assert_waiting(&mut agent, other_room);
        let mut ready = Vec::new();
        while let Some(notification) = agent.next_notification() {
            if let Notification::DataReady { owners } = notification {
                ready.extend(owners);
            }
        }
        assert_eq!(ready, vec![first, second]);
        assert_eq!(agent.snapshot().topics.subscribers.len(), 2);
    }
}

fn open_set(
    agent: &mut Agent,
    control: &Control,
    participant_id: Option<&str>,
) -> (u64, state::ResourceRequest) {
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::OpenDataSet {
            room: "room".into(),
            filter: crate::TrackFilter {
                participant_id: participant_id.map(str::to_owned),
                track_id: Some("events".into()),
            },
        })
        .unwrap()
    else {
        panic!("data set owner")
    };

    let Request::Resource(request) = control.next(agent) else {
        panic!("selector declaration")
    };
    let intent = request.intent.as_ref().unwrap();
    let Some(state::control_intent::Action::Selector(selector)) = &intent.action else {
        panic!("selector")
    };
    assert_eq!(
        selector.spec.as_ref().unwrap().participant_id.as_deref(),
        participant_id
    );
    (owner, request)
}
fn report_set(
    control: &Control,
    agent: &mut Agent,
    request: &state::ResourceRequest,
    cut: u64,
    member: bool,
) {
    let resource = request.intent.as_ref().unwrap().resource;
    if cut == 1 {
        control.observe(
            agent,
            request,
            1,
            state::control_result::Outcome::Selector(state::control_result::SelectorAccepted {}),
        );
    }
    let page = loop {
        match control.next(agent) {
            Request::Selector(page) if page.resource == resource => break page,
            Request::SourceLookup(lookup) => {
                control.lookup(
                    agent,
                    lookup,
                    source("publication", state::DataDelivery::Ordered),
                );
            }
            Request::Selector(_) => continue,
            _ => panic!("expected selector page"),
        }
    };
    let address = state::LogicalSourceAddress {
        room: "room".into(),
        participant_id: "alice".into(),
        kind: state::TrackKind::Data as i32,
        track_id: "events".into(),
    };

    control.selector_page(
        agent,
        page,
        cut,
        member.then_some(address).into_iter().collect(),
    );
}
#[test]
fn data_set_inherits_only_offered_delivery_and_shares_explicit_demand() {
    for hinted in [true, false] {
        let (mut agent, control) = connected();
        let (owner, request) = open_set(&mut agent, &control, None);
        report_set(&control, &mut agent, &request, 1, true);
        let lookup = take_lookup(&mut agent, &control);
        let Outcome::Track(mut track) = source("pub", state::DataDelivery::Latest) else {
            panic!("expected track")
        };
        if !hinted && let Some(state::track::Kind::Data(data)) = &mut track.kind {
            data.topic_delivery = None;
        }
        control.lookup(&mut agent, lookup, Outcome::Track(track.clone()));
        if !hinted {
            crate::tests::assert_only_data_timers(&mut agent);
            receive(&mut agent, "room", "alice", DataDelivery::Reliable);
        }
        let request = control.prepare_data(&mut agent);
        control.install(&mut agent, &request, 1, track);
        let mode = |agent: &Agent| {
            agent
                .active
                .webrtc_fixture()
                .payloads
                .values()
                .find_map(|p| p.subscriber())
                .unwrap()
                .mode
        };
        assert_eq!(
            agent.data_subscription_state(owner).unwrap().execution
                == crate::ffi::PublicationExecution::Installed,
            hinted
        );
        if hinted {
            assert_eq!(mode(&agent), DataDelivery::Latest);
            let reliable = receive(&mut agent, "room", "alice", DataDelivery::Reliable);
            crate::tests::assert_only_data_timers(&mut agent);
            assert_eq!(mode(&agent), DataDelivery::Reliable);
            agent
                .resource(ResourceCommand::Release { owner: reliable })
                .unwrap();
            crate::tests::assert_only_data_timers(&mut agent);
            assert_eq!(mode(&agent), DataDelivery::Latest);
        }
    }
}

#[test]
fn data_set_dispatch_checks_each_owner_and_stops_at_withdrawn_membership() {
    let (mut agent, control) = connected();

    let (broad, broad_request) = open_set(&mut agent, &control, None);
    let (exact, exact_request) = open_set(&mut agent, &control, Some("alice"));
    assert_ne!(broad, exact);
    let deliver = |agent: &mut Agent, participant: &str, sequence| {
        let subscriber = crate::TopicSubscriber {
            room: "room".into(),
            participant_id: participant.into(),
            topic: "events".into(),
            mode: DataDelivery::Reliable,
        };
        let state = &agent.active.webrtc_fixture().state;
        let _ = agent.resources.receive_data_event(
            &subscriber,
            Some(subscriber.mode),
            "publication",
            crate::DataEvent::message(&subscriber, "publication", sequence, vec![42]),
            |owner| {
                agent
                    .selectors
                    .contains_data_match(owner, state, &subscriber)
            },
        );
    };
    let read =
        |agent: &mut Agent, owner| agent.resource(ResourceCommand::ReadData { owner }).unwrap();
    let message = |agent: &mut Agent, owner, sequence| {
        assert!(matches!(read(agent, owner), ResourceResult::Event {
            event: Some(crate::DataEvent::Message { sequence: actual, .. }),
        } if actual == sequence));
    };
    deliver(&mut agent, "alice", 0);
    assert_waiting(&mut agent, broad);
    assert_waiting(&mut agent, exact);

    report_set(&control, &mut agent, &broad_request, 1, true);
    deliver(&mut agent, "bob", 1);
    assert_waiting(&mut agent, broad);
    deliver(&mut agent, "alice", 2);
    message(&mut agent, broad, 2);
    assert_waiting(&mut agent, exact);

    report_set(&control, &mut agent, &exact_request, 1, true);
    deliver(&mut agent, "alice", 3);
    message(&mut agent, broad, 3);
    message(&mut agent, exact, 3);

    recheck(&mut agent);
    report_set(&control, &mut agent, &broad_request, 2, false);
    deliver(&mut agent, "alice", 4);
    message(&mut agent, exact, 4);
    assert!(matches!(read(&mut agent, broad), ResourceResult::Event {
        event: Some(crate::DataEvent::SourceFailed { publication_id, .. }),
    } if publication_id == "publication"));
    assert_waiting(&mut agent, broad);
}

#[test]
fn inherited_exact_source_loses_reliable_continuity_on_confirmed_replacement() {
    let (mut agent, control) = connected();

    let selector = crate::TrackSelector {
        room: "room".into(),
        participant_id: "alice".into(),
        track_id: "events".into(),
    };
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::ReceiveInheritedData {
            source: selector.clone(),
        })
        .unwrap()
    else {
        panic!("inherited exact owner")
    };
    assert_eq!(agent.data_subscription_state(owner).unwrap().delivery, None);

    let query = take_lookup(&mut agent, &control);

    control.lookup(
        &mut agent,
        query,
        source("original", state::DataDelivery::Ordered),
    );
    assert_eq!(
        agent.data_subscription_state(owner).unwrap().delivery,
        Some(crate::ffi::DataDelivery::Reliable)
    );
    let registration = crate::TopicSubscriber {
        room: selector.room,
        participant_id: selector.participant_id,
        topic: selector.track_id,
        mode: DataDelivery::Reliable,
    };
    assert_eq!(
        agent.resources.receive_data_event(
            &registration,
            Some(registration.mode),
            "original",
            crate::DataEvent::message(&registration, "original", 7, b"old".to_vec()),
            |_| false
        ),
        [owner]
    );
    assert!(
        matches!(agent.resource(ResourceCommand::ReadData { owner }), Ok(ResourceResult::Event {
        event: Some(crate::DataEvent::Message { publication_id, delivery: crate::ffi::DataDelivery::Reliable, .. }),
    }) if publication_id == "original")
    );

    recheck(&mut agent);
    let query = take_lookup(&mut agent, &control);

    control.lookup(
        &mut agent,
        query,
        source("replacement", state::DataDelivery::Latest),
    );
    assert_eq!(
        read_error(&mut agent, owner).code,
        ErrorCode::ContinuityLost
    );
    assert!(agent.resources.inherited_data_demand().next().is_none());
}

#[test]
fn one_hint_supports_independent_readers_and_only_reliable_ends_on_a_gap() {
    let (mut agent, control) = connected();

    let ordered = receive(&mut agent, "room", "alice", DataDelivery::Reliable);
    let latest = receive(&mut agent, "room", "alice", DataDelivery::Latest);
    let lossy = receive(&mut agent, "room", "alice", DataDelivery::Unreliable);

    let query = take_lookup(&mut agent, &control);

    control.lookup(
        &mut agent,
        query,
        source("opaque-source", state::DataDelivery::Ordered),
    );
    let ordered_state = agent.data_subscription_state(ordered).unwrap();
    let latest_state = agent.data_subscription_state(latest).unwrap();
    let ordered_selector = ordered_state.selector.as_ref().unwrap();
    assert_eq!(ordered_selector.room, "room");
    assert_eq!(ordered_selector.participant_id, "alice");
    assert_eq!(
        ordered_state.source_track_id.as_deref(),
        Some("opaque-source")
    );
    assert_eq!(ordered_state.terminal_error, None);
    assert_eq!(
        latest_state.source_track_id.as_deref(),
        Some("opaque-source")
    );
    for owner in [ordered, latest, lossy] {
        assert_waiting(&mut agent, owner);
    }
    let subscriber = crate::TopicSubscriber {
        room: "room".into(),
        participant_id: "alice".into(),
        topic: "events".into(),
        mode: DataDelivery::Unreliable,
    };
    let gap = crate::DataEvent::Gap {
        participant_id: "alice".into(),
        publication_id: "opaque-source".into(),
        from: 1,
        to: 2,
    };
    let _ = agent.resources.receive_data_event(
        &subscriber,
        Some(DataDelivery::Reliable),
        "opaque-source",
        gap,
        |_| false,
    );
    assert_waiting(&mut agent, latest);
    assert!(matches!(
        agent.resource(ResourceCommand::ReadData { owner: lossy }),
        Ok(ResourceResult::Event {
            event: Some(crate::DataEvent::Gap { .. })
        })
    ));
    let loss = read_error(&mut agent, ordered);
    assert_eq!(loss.code, ErrorCode::ContinuityLost);
    recheck(&mut agent);
    let query = take_lookup(&mut agent, &control);

    control.lookup(
        &mut agent,
        query,
        Outcome::Refused(state::FailureCode::PermissionDenied.into()),
    );
    for owner in [latest, lossy] {
        assert_eq!(
            read_error(&mut agent, owner).code,
            ErrorCode::PermissionDenied
        );
    }
    assert_eq!(read_error(&mut agent, ordered), loss);
}

#[test]
fn accepted_missing_source_remains_waiting_without_a_failed_read() {
    let (mut agent, control) = connected();

    let owner = receive(&mut agent, "room", "alice", DataDelivery::Reliable);
    let pending = agent.data_subscription_state(owner).unwrap();
    assert_eq!(
        pending.source_status,
        crate::ffi::SubscriptionSourceStatus::Pending
    );
    assert!(pending.admission_pending);
    assert_eq!(pending.intent_revision, 1);

    let query = take_lookup(&mut agent, &control);

    control.lookup(&mut agent, query, Outcome::Absent(true));
    assert_waiting(&mut agent, owner);
    let unavailable = agent.data_subscription_state(owner).unwrap();
    assert_eq!(
        unavailable.source_status,
        crate::ffi::SubscriptionSourceStatus::Unavailable
    );
    assert_eq!(unavailable.source_track_id, None);
    assert_eq!(unavailable.error, None);
    assert_eq!(
        unavailable.execution,
        crate::ffi::PublicationExecution::Unavailable
    );
    assert_eq!(agent.snapshot().topics.subscribers.len(), 1);
}

#[test]
fn resolved_source_description_does_not_claim_data_receiver_execution() {
    let (mut agent, control) = connected();

    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::ReceiveInheritedData {
            source: crate::TrackSelector {
                room: "room".into(),
                participant_id: "alice".into(),
                track_id: "events".into(),
            },
        })
        .unwrap()
    else {
        panic!("reader")
    };
    let query = take_lookup(&mut agent, &control);
    let Outcome::Track(mut raw) = source("opaque-data-track", state::DataDelivery::Ordered) else {
        panic!("source")
    };
    raw.kind = Some(state::track::Kind::Data(state::DataTrack {
        clock_rate: 90_000,
        ..Default::default()
    }));
    control.lookup(&mut agent, query, Outcome::Track(raw));
    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(
            matches!(effect, Effect::Timer(_)),
            "unexpected topic setup: {effect:?}"
        );
    }
    assert!(agent.active.webrtc_fixture().payload_resources.is_empty());
    assert_eq!(agent.data_subscription_state(owner).unwrap().delivery, None);
    let state = agent.data_subscription_state(owner).unwrap();
    assert_eq!(
        state.source_status,
        crate::ffi::SubscriptionSourceStatus::Available
    );
    assert_eq!(state.source_track_id.as_deref(), Some("opaque-data-track"));
    assert!(!state.admission_pending);
    assert_eq!(
        state.admission,
        crate::ffi::PublicationAdmissionStatus::Admitted
    );
    assert_eq!(
        state.execution,
        crate::ffi::PublicationExecution::Unavailable
    );
}

#[test]
fn retired_lookup_rejection_cannot_fail_a_fresh_receive_lifetime() {
    let (mut agent, control) = connected();

    let old = receive(&mut agent, "room", "alice", DataDelivery::Reliable);

    let query = take_lookup(&mut agent, &control);

    agent
        .resource(ResourceCommand::Release { owner: old })
        .unwrap();

    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(
            matches!(effect, Effect::Timer(_)),
            "a read is not a remote resource: {effect:?}"
        );
    }
    let fresh = receive(&mut agent, "room", "alice", DataDelivery::Reliable);

    let fresh_query = take_lookup(&mut agent, &control);
    assert_ne!(query.request, fresh_query.request);
    control.lookup(
        &mut agent,
        query,
        Outcome::Refused(state::FailureCode::PermissionDenied.into()),
    );
    assert_waiting(&mut agent, fresh);
}
