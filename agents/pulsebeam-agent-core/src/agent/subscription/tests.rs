use super::*;
use crate::ffi::{
    ErrorCode, PublicationAdmissionStatus as Admission, PublicationExecution as Execution,
    SubscriptionSourceStatus as Source,
};
use crate::tests::{
    RunReconciliation,
    native_connection::{self, connected, observe, receive_control_packet},
};
use crate::{DataDelivery, ResourceCommand, ResourceResult, TrackSelector, TrackSpec};
use pulsebeam_proto::state::{self, codec};

fn data_spec() -> TrackSpec {
    TrackSpec::Data {
        track_id: "events".into(),
        delivery: DataDelivery::Unreliable,
    }
}

fn publication() -> (
    Agent,
    Generation,
    ChannelId,
    u64,
    native_connection::PreparedData,
) {
    let (mut agent, generation, channel) = connected(Default::default());
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::DeclareDataPublication {
            spec: data_spec(),
            capture_clock: None,
            record_dd: false,
        })
        .unwrap()
    else {
        panic!("publication owner")
    };
    assert_eq!(
        agent
            .snapshot()
            .topics
            .publishers
            .iter()
            .map(|publisher| publisher.registration.clone())
            .collect::<Vec<_>>(),
        vec![crate::TopicPublisher {
            topic: "events".into(),
            mode: DataDelivery::Unreliable
        }]
    );
    let prepared = native_connection::prepare_data(&mut agent, generation, channel);
    (agent, generation, channel, owner, prepared)
}

fn reject(revision: u64, value: state::confirmed_state::Value) -> state::ConfirmedState {
    state::ConfirmedState {
        evaluated_revision: revision,
        rejection: Some(state::Failure {
            code: state::FailureCode::PermissionDenied as i32,
            diagnostic: "private diagnostic".into(),
        }),
        value: Some(value),
    }
}

fn reply(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    reference: u64,
    confirmation: state::ConfirmedState,
) {
    observe(
        agent,
        generation,
        channel,
        vec![state::ServerStateRecord {
            key: Some(state::ResourceKey {
                key: Some(state::resource_key::Key::Owned(reference)),
            }),
            confirmed: Some(confirmation),
        }],
    );
}

#[test]
fn rejected_first_data_publication_is_not_an_execution_failure() {
    let (mut agent, generation, channel, owner, prepared) = publication();
    reply(
        &mut agent,
        generation,
        channel,
        prepared.reference,
        reject(
            prepared.revision,
            state::confirmed_state::Value::Absent(state::AbsentState {
                reason: state::AbsenceReason::CreateRejected as i32,
            }),
        ),
    );
    let state = agent.data_publication_state(owner).unwrap();
    assert_eq!(state.admission, Admission::Rejected);
    assert!(!state.admission_pending);
    assert_eq!(state.error.unwrap().code, ErrorCode::PermissionDenied);
    assert_eq!(state.execution, Execution::Unavailable);
    assert_eq!(state.execution_error, None);
}

#[test]
fn rejected_data_publication_update_retains_admitted_execution() {
    let (mut agent, generation, channel, owner, prepared) = publication();
    native_connection::confirm_publication(
        &mut agent,
        generation,
        channel,
        &prepared,
        native_connection::SOURCE,
    );
    let mut spec = prepared.spec.clone();
    spec.settings.as_mut().unwrap().enabled = Some(false);
    let resource = Resource::Publication {
        kind: state::TrackKind::Data,
        track_id: "events".into(),
    };
    let native = &mut agent.active.legacy_fixture_mut().state;
    native.stage(resource, Some(spec)).unwrap();
    let frame = codec::decode_client(&native.next_frame().unwrap().unwrap()).unwrap();
    let proposal = &frame.records[0];
    assert_eq!(proposal.owned, prepared.reference);
    let revision = proposal.desired.as_ref().unwrap().revision;
    assert!(revision > prepared.revision);
    let state::confirmed_state::Value::Owned(live) = native
        .confirmed(&Resource::Publication {
            kind: state::TrackKind::Data,
            track_id: "events".into(),
        })
        .unwrap()
        .value
        .clone()
        .unwrap()
    else {
        panic!("admitted publication");
    };
    reply(
        &mut agent,
        generation,
        channel,
        prepared.reference,
        reject(revision, state::confirmed_state::Value::Owned(live)),
    );
    let state = agent.data_publication_state(owner).unwrap();
    assert_eq!(state.admission, Admission::Admitted);
    assert!(!state.admission_pending);
    assert_eq!(state.error.unwrap().code, ErrorCode::PermissionDenied);
    assert_eq!(state.execution, Execution::Installed);
    assert_eq!(state.execution_error, None);
}

fn receive(agent: &mut Agent, participant: &str) -> u64 {
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::ReceiveData {
            spec: data_spec(),
            source: TrackSelector {
                room: "room".into(),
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

fn receiver(
    admit: bool,
) -> (
    Agent,
    Generation,
    ChannelId,
    u64,
    native_connection::PreparedData,
) {
    let (mut agent, generation, channel) = connected(Default::default());
    let owner = receive(&mut agent, "alice");
    let subscriber = agent.snapshot().topics.subscribers[0].registration.clone();
    let topics = crate::TopicRegistrations {
        publishers: vec![],
        subscribers: vec![subscriber.clone()],
    };
    native_connection::answer_source_lookup_batch(
        &mut agent,
        generation,
        channel,
        &topics,
        Some("alice-track"),
    );
    let prepared = if admit {
        native_connection::prepare_subscription(
            &mut agent,
            generation,
            channel,
            "alice-track",
            &subscriber,
        )
    } else {
        native_connection::prepare_data(&mut agent, generation, channel)
    };
    (agent, generation, channel, owner, prepared)
}

#[test]
fn rejected_first_data_subscription_is_not_an_execution_failure() {
    let (mut agent, generation, channel, owner, prepared) = receiver(false);
    reply(
        &mut agent,
        generation,
        channel,
        prepared.reference,
        reject(
            prepared.revision,
            state::confirmed_state::Value::Absent(state::AbsentState {
                reason: state::AbsenceReason::CreateRejected as i32,
            }),
        ),
    );
    let state = agent.data_subscription_state(owner).unwrap();
    assert_eq!(state.source_status, Source::Rejected);
    assert_eq!(state.admission, Admission::Rejected);
    assert!(!state.admission_pending);
    assert_eq!(state.error.unwrap().code, ErrorCode::PermissionDenied);
    assert_eq!(state.execution, Execution::Unavailable);
    assert_eq!(state.execution_error, None);
}

#[test]
fn closing_live_catalog_preserves_independently_owned_subscription() {
    let (mut agent, generation, _, owner, _) = receiver(true);
    let before = agent.data_subscription_state(owner).unwrap();
    assert_eq!(before.admission, Admission::Admitted);
    assert_eq!(before.execution, Execution::Installed);
    let topics = agent.snapshot().topics.clone();
    let catalog = agent.enable_shared_catalog(generation);
    let replay = std::env::var_os("PULSEBEAM_CATALOG_REPLAY_DIR").map(std::path::PathBuf::from);
    let room = if replay.is_some() {
        "catalog-source"
    } else {
        "room"
    };
    let watch = agent
        .catalog_watch(room.into(), Default::default())
        .unwrap();
    let requests = native_connection::catalog_requests(&mut agent, generation, catalog);
    let [request] = requests.as_slice() else {
        panic!("one catalog request, got {requests:?}");
    };
    assert_eq!(request.room, room);
    let late = if let Some(dir) = &replay {
        let open =
            state::datagram::encode_catalog_request(request, state::datagram::MAX_CONTROL_BYTES)
                .unwrap();
        let path = dir.join("open.frame");
        if !path.exists() {
            std::fs::write(path, open).unwrap();
            return;
        }
        assert_eq!(std::fs::read(path).unwrap(), open);
        replay_catalog_watch(&mut agent, generation, catalog, watch, dir)
    } else {
        native_connection::catalog_page(&mut agent, generation, catalog, request)
    };
    assert_eq!(
        agent.catalog_watch_state(watch).unwrap().status,
        crate::ffi::WatchStatus::Live
    );
    assert_eq!(agent.data_subscription_state(owner).unwrap(), before);
    let final_state = agent.close_catalog_watch(watch).unwrap();
    assert_eq!(final_state.status, crate::ffi::WatchStatus::Closed);
    assert!(final_state.page.is_none());
    receive_control_packet(&mut agent, generation, catalog, &late);
    assert!(
        agent.catalog_watch_state(watch).is_none(),
        "late page reopened a released watch"
    );
    assert!(native_connection::catalog_requests(&mut agent, generation, catalog).is_empty());
    assert_eq!(agent.data_subscription_state(owner).unwrap(), before);
    assert_eq!(agent.snapshot().topics, topics);
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_eq!(
        agent.snapshot().connection,
        crate::ConnectionState::Connected
    );
}

fn replay_catalog_watch(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    watch: TrackOwner,
    dir: &std::path::Path,
) -> Vec<u8> {
    use crate::ffi::{CatalogPublicationKind, WatchStatus};
    use std::fs;

    let read = |name: &str| fs::read(dir.join(name)).unwrap();
    let expected = fs::read_to_string(dir.join("server-cut.txt")).unwrap();
    let values: Vec<_> = expected.lines().collect();
    let [initial, current, publication] = values.as_slice() else {
        panic!("expected server cut")
    };
    let initial: u64 = initial.parse().unwrap();
    let current: u64 = current.parse().unwrap();
    assert!(current > initial);

    let loading = agent.catalog_watch_state(watch).unwrap();
    assert_eq!(loading.status, WatchStatus::Loading);
    assert!(loading.page.is_none());
    let mut visible = loading;
    let mut recovered = None;
    for action in fs::read_to_string(dir.join("schedule.txt"))
        .unwrap()
        .lines()
    {
        match action {
            "init" | "initial_page_1" | "publish_first" | "lose_wake" | "coalesce_wake"
            | "query_page_1" => {}
            "periodic_requery" => {
                assert!(native_connection::catalog_requests(agent, generation, channel).is_empty());
                let (timer, deadline) = agent.data_expiry.expect("periodic catalog recheck");
                assert_eq!(
                    deadline - agent.data_now,
                    crate::resource_control::DISCOVERY_RECHECK
                );
                agent
                    .handle(HostEvent::Timer(crate::TimerEvent::Fired { timer }))
                    .unwrap();
                let requests = native_connection::catalog_requests(agent, generation, channel);
                let [request] = requests.as_slice() else {
                    panic!("one periodic reread")
                };
                let page = state::datagram::decode_catalog_result(
                    &read("query_page_2.frame"),
                    state::datagram::MAX_CONTROL_BYTES,
                )
                .unwrap();
                assert_eq!((request.query, request.request), (page.query, page.request));
                assert!(request.cursor.is_empty());
            }
            "initial_page_2" | "query_page_2" => {
                let payload = read(&format!("{action}.frame"));
                if action == "query_page_2" {
                    let wrong_generation = agent.ids.generation();
                    assert_ne!(wrong_generation, generation);
                    receive_control_packet(agent, wrong_generation, channel, &payload);
                    assert_eq!(agent.catalog_watch_state(watch).unwrap(), visible);
                    recovered = Some(payload.clone());
                }
                receive_control_packet(agent, generation, channel, &payload);
                let state = agent.catalog_watch_state(watch).unwrap();
                assert_eq!(state.status, WatchStatus::Live);
                assert_eq!(state.room, "catalog-source");
                assert!(state.observation_revision > visible.observation_revision);
                let page = state.page.as_ref().unwrap();
                assert!(!page.has_more() && page.next_cursor().is_empty());
                let participants = page.participants();
                if action == "initial_page_2" {
                    assert_eq!(page.revision(), initial);
                    assert!(participants.is_empty());
                } else {
                    assert_eq!(page.revision(), current);
                    let [publisher] = participants.as_slice() else {
                        panic!("expected one current publisher")
                    };
                    let [source] = publisher.publications.as_slice() else {
                        panic!("expected one current publication")
                    };
                    assert_eq!(publisher.id, "publisher");
                    assert_eq!(source.id, *publication);
                    assert_eq!(source.track_id, "events");
                    assert_eq!(source.kind, CatalogPublicationKind::Audio);
                    // A delayed old snapshot in this scope must not replace the current cut.
                    receive_control_packet(
                        agent,
                        generation,
                        channel,
                        &read("initial_page_2.frame"),
                    );
                    assert_eq!(agent.catalog_watch_state(watch).unwrap(), state);
                    fs::write(
                        dir.join("client-cut.txt"),
                        format!("{initial}\n{}\n{}\n", page.revision(), source.id),
                    )
                    .unwrap();
                }
                visible = state;
            }
            _ => panic!("unmapped catalog action {action}"),
        }
        assert_eq!(agent.catalog_watch_state(watch).unwrap(), visible);
    }
    recovered.expect("no recovered page committed")
}

#[test]
fn failed_data_binding_does_not_reject_the_logical_admission() {
    let (mut agent, generation, channel, owner, prepared) = receiver(true);
    let resource = Resource::LogicalData(crate::TrackSelector {
        room: "room".into(),
        participant_id: "alice".into(),
        track_id: "events".into(),
    });
    let native = &agent.active.legacy_fixture().state;
    let state::confirmed_state::Value::LogicalSubscription(mut logical) =
        native.confirmed(&resource).unwrap().value.clone().unwrap()
    else {
        panic!("admitted receiver");
    };
    logical.execution = Some(state::logical_subscription_state::Execution::Failure(
        state::Failure {
            code: state::FailureCode::CapacityExceeded as i32,
            ..Default::default()
        },
    ));
    reply(
        &mut agent,
        generation,
        channel,
        prepared.reference,
        state::ConfirmedState {
            evaluated_revision: prepared.revision,
            rejection: None,
            value: Some(state::confirmed_state::Value::LogicalSubscription(logical)),
        },
    );
    let state = agent.data_subscription_state(owner).unwrap();
    assert_eq!(state.admission, Admission::Admitted);
    assert!(!state.admission_pending);
    assert_eq!(state.execution, Execution::Failed);
    assert_eq!(state.error, None);
    assert_eq!(
        state.execution_error.unwrap().code,
        ErrorCode::CapacityExceeded
    );
    assert_eq!(state.terminal_error, None);
}

#[test]
fn unresolved_and_denied_selector_never_inherits_another_receiver() {
    let (mut agent, generation, channel, alice, _) = receiver(true);
    let alice_state = agent.data_subscription_state(alice).unwrap();
    assert_eq!(alice_state.source_status, Source::Available);
    assert_eq!(alice_state.admission, Admission::Admitted);
    assert_eq!(alice_state.execution, Execution::Installed);
    let bob = receive(&mut agent, "bob");
    let pending = agent.data_subscription_state(bob).unwrap();
    assert_eq!(pending.source_status, Source::Pending);
    assert_eq!(pending.source_track_id, None);
    assert_eq!(pending.admission, Admission::Pending);
    assert_eq!(pending.execution, Execution::Unavailable);
    let mut lookup = None;
    while let Some(effect) = agent.next_effect_after_turn() {
        if let Effect::DataChannel(DataChannelEffect::Send {
            operation, payload, ..
        }) = effect
        {
            agent
                .handle(HostEvent::DataChannel(DataChannelEvent::Sent {
                    operation,
                    generation,
                    channel,
                }))
                .unwrap();
            for record in codec::decode_client(&payload).unwrap().records {
                let Some(desired) = record.desired else {
                    continue;
                };
                if let Some(state::desired_state::Value::Present(spec)) = desired.value
                    && matches!(&spec.declaration, Some(state::resource_spec::Declaration::LogicalSubscription(source)) if source.source.as_ref().is_some_and(|address| address.participant_id == "bob"))
                {
                    lookup = Some((record.owned, desired.revision));
                }
            }
            if lookup.is_some() {
                break;
            }
        }
    }
    let (reference, revision) = lookup.expect("bob lookup");
    reply(
        &mut agent,
        generation,
        channel,
        reference,
        reject(
            revision,
            state::confirmed_state::Value::Absent(state::AbsentState {
                reason: state::AbsenceReason::CreateRejected as i32,
            }),
        ),
    );
    let denied = agent.data_subscription_state(bob).unwrap();
    assert_eq!(denied.source_status, Source::Rejected);
    assert_eq!(denied.source_track_id, None);
    assert_eq!(denied.admission, Admission::Rejected);
    assert_eq!(denied.execution, Execution::Unavailable);
    assert_eq!(denied.error.unwrap().code, ErrorCode::PermissionDenied);
    assert_eq!(denied.execution_error, None);
    assert_eq!(
        agent.data_subscription_state(alice).unwrap().execution,
        Execution::Installed
    );
}

#[test]
fn terminal_session_cause_survives_subscription_observer_close() {
    let (mut agent, generation, channel, owner, _) = receiver(true);
    let initial = agent.data_subscription_state(owner).unwrap();
    assert_eq!(initial.execution, Execution::Installed);
    let observer = crate::observer::DataSubscriptionStateObserver::new(initial);

    native_connection::observe(
        &mut agent,
        generation,
        channel,
        vec![native_connection::confirmed(
            state::resource_key::Key::Session(true),
            0,
            state::confirmed_state::Value::Session(state::SessionState {
                authorization: Some(state::Authorization {
                    expires_at_unix_seconds: 10_001,
                    revision: 1,
                }),
                closed: Some(state::CloseReason::ParticipantReplaced as i32),
                diagnostic: "opaque diagnostic".into(),
                successor_receipt: None,
            }),
        )],
    );
    let failed = agent.data_subscription_state(owner).unwrap();
    assert_eq!(failed.execution, Execution::Failed);
    let cause = failed
        .execution_error
        .clone()
        .expect("terminal execution cause");
    assert_eq!(cause.code, ErrorCode::Replaced);
    assert_eq!(cause.message, "Agent was replaced");
    let Err(crate::AgentError::OperationFailed(send_cause)) =
        agent.send_data(data_spec(), vec![0, 255])
    else {
        panic!("send must retain the terminal session cause");
    };
    assert_eq!(send_cause, cause);
    observer.close(failed).unwrap();
    let closed = observer.state();
    assert!(closed.closed);
    assert_eq!(closed.execution, Execution::Failed);
    assert_eq!(closed.execution_error, Some(cause));
}
