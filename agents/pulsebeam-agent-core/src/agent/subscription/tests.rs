use super::*;
use crate::ffi::{
    ErrorCode, PublicationAdmissionStatus as Admission, PublicationExecution as Execution,
    SubscriptionSourceStatus as Source,
};
use crate::tests::{
    control::{Control, connected},
    native_connection::{self, receive_control_packet},
};
use crate::{DataDelivery, ResourceCommand, ResourceResult, TrackSelector, TrackSpec};
use pulsebeam_proto::state::{
    self,
    control_result::Outcome,
    control_source_lookup_result::Outcome as Lookup,
    datagram::{self, MAX_CONTROL_BYTES, Request},
};

fn track(participant: &str, publication_id: &str) -> state::Track {
    state::Track {
        publication_id: publication_id.into(),
        participant_id: participant.into(),
        room_id: "room".into(),
        track_id: "events".into(),
        kind: Some(state::track::Kind::Data(state::DataTrack::topic(
            state::DataDelivery::Lossy,
        ))),
    }
}

fn data_spec() -> TrackSpec {
    TrackSpec::Data {
        track_id: "events".into(),
        delivery: DataDelivery::Unreliable,
    }
}

fn publication() -> (Agent, Control, u64, state::ResourceRequest) {
    let (mut agent, control) = connected();
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::DeclareDataPublication { spec: data_spec() })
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
    let request = control.prepare_data(&mut agent);
    (agent, control, owner, request)
}

fn reject(code: state::FailureCode) -> Outcome {
    Outcome::Failure(state::Failure {
        code: code.into(),
        diagnostic: "private diagnostic".into(),
    })
}

#[test]
fn rejected_first_data_publication_is_not_an_execution_failure() {
    let (mut agent, control, owner, request) = publication();
    control.observe(
        &mut agent,
        &request,
        1,
        reject(state::FailureCode::PermissionDenied),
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
    let (mut agent, control, owner, request) = publication();
    control.install(
        &mut agent,
        &request,
        1,
        track("p1", native_connection::SOURCE),
    );
    let resource = Resource::Publication {
        kind: state::TrackKind::Data,
        track_id: "events".into(),
    };
    let native = &mut agent.active.webrtc_fixture_mut().state;

    let mut spec = native.target_spec(&resource).unwrap().clone();
    spec.settings.as_mut().unwrap().enabled = Some(false);
    native.stage(resource, Some(spec)).unwrap();
    agent.request_reconciliation();
    let Request::Resource(update) = control.next(&mut agent) else {
        panic!("update")
    };
    let original = request.intent.as_ref().unwrap();
    let change = update.intent.as_ref().unwrap();
    assert_eq!(change.resource, original.resource);
    assert!(change.revision > original.revision);
    assert!(update.attachment.is_none());
    control.observe(
        &mut agent,
        &update,
        2,
        reject(state::FailureCode::PermissionDenied),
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

fn receiver(admit: bool) -> (Agent, Control, u64, state::ResourceRequest) {
    let (mut agent, control) = connected();
    let owner = receive(&mut agent, "alice");
    let Request::SourceLookup(query) = control.next(&mut agent) else {
        panic!("lookup")
    };
    let track = track("alice", "alice-track");
    control.lookup(&mut agent, query, Lookup::Track(track.clone()));
    let request = control.prepare_data(&mut agent);
    if admit {
        control.install(&mut agent, &request, 1, track);
    }
    (agent, control, owner, request)
}

#[test]
fn packet_target_and_message_hint_gate_only_their_own_reader() {
    for hinted in [false, true] {
        let (mut agent, control) = connected();
        let source = TrackSelector {
            room: "room".into(),
            participant_id: "alice".into(),
            track_id: "events".into(),
        };
        let ResourceResult::Owned { owner: reader } = agent
            .resource(ResourceCommand::ReceiveInheritedData {
                source: source.clone(),
            })
            .unwrap()
        else {
            panic!("reader")
        };
        let ResourceResult::Owned { owner: packets } = agent
            .resource(ResourceCommand::OpenPackets {
                intent: crate::PacketIntent::Subscribe(crate::OpaqueSubscription {
                    source,
                    decode_target: hinted.then_some(1),
                }),
            })
            .unwrap()
        else {
            panic!("packet handle")
        };
        let Request::SourceLookup(query) = control.next(&mut agent) else {
            panic!("lookup")
        };
        let mut track = track("alice", "alice-track");
        if !hinted && let Some(state::track::Kind::Data(data)) = &mut track.kind {
            data.topic_delivery = None;
        }
        control.lookup(&mut agent, query, Lookup::Track(track.clone()));
        let request = control.prepare_data(&mut agent);
        control.install(&mut agent, &request, 1, track);
        let state = agent.data_subscription_state(reader).unwrap();
        assert_eq!(state.delivery.is_some(), hinted);
        assert_eq!(
            state.execution,
            if hinted {
                Execution::Installed
            } else {
                Execution::Unavailable
            }
        );
        if hinted {
            assert!(matches!(
                agent
                    .resource(ResourceCommand::ReadPacket { owner: packets })
                    .unwrap(),
                ResourceResult::Packet(None)
            ));
        } else {
            let explicit = receive(&mut agent, "alice");
            crate::tests::assert_only_data_timers(&mut agent);
            assert_eq!(
                agent.data_subscription_state(explicit).unwrap().execution,
                Execution::Installed
            );
            assert_eq!(
                agent.data_subscription_state(reader).unwrap().execution,
                Execution::Unavailable
            );
            agent
                .resource(ResourceCommand::Release { owner: explicit })
                .unwrap();
        }
        let (release, keep) = if hinted {
            (packets, reader)
        } else {
            (reader, packets)
        };
        agent
            .resource(ResourceCommand::Release { owner: release })
            .unwrap();
        if hinted {
            assert_eq!(
                agent.data_subscription_state(keep).unwrap().execution,
                Execution::Installed
            );
        } else {
            assert!(matches!(
                agent
                    .resource(ResourceCommand::ReadPacket { owner: keep })
                    .unwrap(),
                ResourceResult::Packet(Some(crate::PacketEvent::Ready { .. }))
            ));
        }
    }
}

#[test]
fn rejected_first_data_subscription_is_not_an_execution_failure() {
    let (mut agent, control) = connected();
    let owner = receive(&mut agent, "alice");
    let Request::SourceLookup(query) = control.next(&mut agent) else {
        panic!("lookup")
    };
    control.lookup(
        &mut agent,
        query,
        Lookup::Refused(state::FailureCode::PermissionDenied.into()),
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
    let (mut agent, control, owner, _) = receiver(true);
    let before = agent.data_subscription_state(owner).unwrap();
    assert_eq!(before.admission, Admission::Admitted);
    assert_eq!(before.execution, Execution::Installed);
    let topics = agent.snapshot().topics.clone();
    let Control {
        generation,
        channel: catalog,
    } = control;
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
    let (mut agent, control, owner, request) = receiver(false);
    for version in [1, 3] {
        control.observe(
            &mut agent,
            &request,
            version,
            reject(state::FailureCode::CapacityExceeded),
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
        let active = agent.active.webrtc_fixture();
        let resource = Resource::LogicalData(TrackSelector {
            room: "room".into(),
            participant_id: "alice".into(),
            track_id: "events".into(),
        });
        assert!(!super::super::native::logical_payload_ready(
            active, &resource
        ));
        control.install(
            &mut agent,
            &request,
            version + 1,
            track("alice", "alice-track"),
        );
        let restored = agent.data_subscription_state(owner).unwrap();
        assert_eq!(restored.execution, Execution::Installed);
        assert_eq!(restored.execution_error, None);
        assert_eq!(restored.terminal_error, None);
        let channel = crate::tests::control::data_channel(&request);
        let payload = crate::tests::browser_packet(
            crate::tests::browser_scope(channel),
            u16::try_from(version).unwrap(),
            version,
            0,
            true,
            b"resumed",
        );
        agent
            .handle(crate::HostEvent::DataChannel(
                crate::DataChannelEvent::Message {
                    generation: control.generation,
                    channel,
                    binary: true,
                    payload,
                },
            ))
            .unwrap();
        if version == 3 {
            assert!(matches!(
                agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
                ResourceResult::Event {
                    event: Some(crate::DataEvent::Gap { from: 2, to: 3, .. })
                }
            ));
        }
        assert!(matches!(
            agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
            ResourceResult::Event { event: Some(crate::DataEvent::Message { data, sequence, .. }) }
                if data == b"resumed" && sequence == version
        ));
    }
}

#[test]
fn unresolved_and_denied_selector_never_inherits_another_receiver() {
    let (mut agent, control, alice, _) = receiver(true);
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
    let Request::SourceLookup(query) = control.next(&mut agent) else {
        panic!("lookup")
    };
    assert_eq!(query.source.as_ref().unwrap().participant_id, "bob");
    control.lookup(
        &mut agent,
        query,
        Lookup::Refused(state::FailureCode::PermissionDenied.into()),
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
    let (mut agent, control, owner, _) = receiver(true);
    let initial = agent.data_subscription_state(owner).unwrap();
    assert_eq!(initial.execution, Execution::Installed);
    let mut observers = crate::observer::ResourceObservers::default();
    let observer = observers.data_subscription(&agent, owner).unwrap();

    control.reply(
        &mut agent,
        datagram::encode_ownership_result(
            &state::ControlOwnershipResult {
                request: 0,
                authorization: Some(state::Authorization {
                    expires_at_unix_seconds: 10_001,
                    revision: 1,
                }),
                closed: Some(state::CloseReason::ParticipantReplaced as i32),

                successor: None,
            },
            MAX_CONTROL_BYTES,
        )
        .unwrap(),
    );
    let failed = agent.data_subscription_state(owner).unwrap();
    assert_eq!(failed.execution, Execution::Failed);
    let cause = failed.execution_error.expect("terminal execution cause");
    assert_eq!(cause.code, ErrorCode::Replaced);
    assert_eq!(cause.message, "Agent was replaced");
    let Err(crate::AgentError::OperationFailed(send_cause)) =
        agent.send_data(data_spec(), vec![0, 255])
    else {
        panic!("send must retain the terminal session cause");
    };
    assert_eq!(send_cause, cause);
    let notifications = observers.prepare(&agent, true);
    assert_eq!(notifications.len(), 1);
    assert!(observers.data_subscription(&agent, owner).is_err());
    for notify in notifications {
        notify();
    }
    let closed = observer.state();
    assert!(closed.closed);
    assert_eq!(closed.execution, Execution::Failed);
    assert_eq!(closed.execution_error, Some(cause.clone()));
    assert_eq!(closed.terminal_error, Some(cause.clone()));
    assert!(matches!(
        agent.resource(ResourceCommand::ReadData { owner }),
        Err(crate::AgentError::InvalidResource(crate::TrackResourceError::ReceiveFailed(error))) if error == cause
    ));
}
