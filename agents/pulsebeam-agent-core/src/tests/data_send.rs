use super::*;
use pulsebeam_proto::state;

fn spec(mode: DataDelivery) -> TrackSpec {
    TrackSpec::Data {
        track_id: "state".into(),
        delivery: mode,
    }
}

fn deadline(agent: &mut Agent) -> TimerId {
    let Effect::Timer(TimerEffect::Schedule { timer, after }) = next_effect(agent) else {
        panic!("admission deadline")
    };
    assert_eq!(after, Duration::from_secs(10));
    timer
}

fn finished(agent: &mut Agent) -> Vec<(OperationId, Option<DataSendFailure>)> {
    drain_notifications(agent)
        .into_iter()
        .filter_map(|notification| match notification {
            Notification::DataSendFinished { send, error } => Some((send, error)),
            _ => None,
        })
        .collect()
}

fn claim(agent: &mut Agent, mode: DataDelivery) -> u64 {
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::DeclareDataPublication { spec: spec(mode) })
        .unwrap()
    else {
        panic!("data publication")
    };
    owner
}

#[test]
fn rejected_topic_claims_do_not_outlive_the_conflict() {
    for retained in [false, true] {
        let mut agent = Agent::new(config()).unwrap();
        let mut desired = DesiredState {
            revision: 1,
            connected: true,
            ..Default::default()
        };
        desired.opaque_publications.push(crate::OpaquePublication {
            label: "state".into(),
            clock: pulsebeam_proto::native::OpaqueClock::Khz48,
            requirements: Default::default(),
        });
        agent
            .command(AgentCommand::replace_desired(desired.clone()))
            .unwrap();
        let spec = spec(DataDelivery::Latest);
        let claim_topic = if retained {
            ResourceCommand::RetainProducer { spec }
        } else {
            ResourceCommand::DeclareDataPublication { spec }
        };
        assert!(agent.resource(claim_topic).is_err());
        desired.revision += 1;
        desired.opaque_publications.clear();
        agent
            .command(AgentCommand::replace_desired(desired))
            .unwrap();
        assert!(agent.snapshot().topics.publishers.is_empty());
        claim(&mut agent, DataDelivery::Reliable);
    }
}

#[test]
fn only_current_owned_send_timeout_is_projected() {
    let mut agent = Agent::new(config()).unwrap();
    let owner = claim(&mut agent, DataDelivery::Unreliable);
    agent.command(AgentCommand::Join("room".into())).unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::CreateOffer { .. })
    ));
    let mut pending = Vec::new();
    for _ in 0..2 {
        let receipt = agent.begin_owned_data_send(owner, 1).unwrap();
        let (result, changed) = agent.send_owned_data_at(receipt, vec![255], Duration::ZERO);
        assert!(!changed);
        pending.push((receipt, result.unwrap(), deadline(&mut agent)));
    }
    assert!(
        agent
            .begin_owned_data_send(owner, MAX_TOPIC_PAYLOAD_BYTES + 1)
            .is_err()
    );
    let (_, first, timer) = pending[0];
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    assert_eq!(
        finished(&mut agent),
        [(first, Some(DataSendFailure::TimedOut))]
    );
    assert!(
        agent
            .data_publication_state(owner)
            .unwrap()
            .send_error
            .is_none()
    );

    let (receipt, newest, timer) = pending[1];
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    assert_eq!(
        finished(&mut agent),
        [(newest, Some(DataSendFailure::TimedOut))]
    );
    let state = agent.data_publication_state(owner).unwrap();
    assert_eq!(state.send_error, Some((&DataSendFailure::TimedOut).into()));
    assert!(state.error.is_none() && state.execution_error.is_none());
    agent
        .command(AgentCommand::Join("different-room".into()))
        .unwrap();
    agent.owned_data_mailbox_full(receipt);
    assert!(
        agent
            .data_publication_state(owner)
            .unwrap()
            .send_error
            .is_none()
    );
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    let successor = claim(&mut agent, DataDelivery::Unreliable);
    agent.owned_data_mailbox_full(receipt);
    assert!(
        agent
            .data_publication_state(successor)
            .unwrap()
            .send_error
            .is_none()
    );
}

#[test]
fn replacing_an_owned_publisher_during_join_retires_only_its_pending_sends() {
    let mut agent = Agent::new(config()).unwrap();
    let mode = DataDelivery::Unreliable;
    let owner = claim(&mut agent, mode);
    agent.command(AgentCommand::Join("room".into())).unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::CreateOffer { .. })
    ));
    let receipt = agent.begin_owned_data_send(owner, 1).unwrap();
    let old = agent
        .send_owned_data_at(receipt, vec![1], Duration::ZERO)
        .0
        .unwrap();
    let timer = deadline(&mut agent);
    let independent = agent
        .send_data(
            TrackSpec::Data {
                track_id: "other".into(),
                delivery: mode,
            },
            vec![2],
        )
        .unwrap();
    let other_timer = deadline(&mut agent);
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    let successor = claim(&mut agent, mode);
    assert_ne!(successor, owner);
    assert_eq!(
        finished(&mut agent),
        [(old, Some(DataSendFailure::TransportReplaced))]
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Timer(TimerEffect::Cancel { timer })
    );
    for timer in [timer, other_timer] {
        agent
            .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
            .unwrap();
    }
    assert_eq!(
        finished(&mut agent),
        [(independent, Some(DataSendFailure::TimedOut))]
    );
    assert!(
        agent
            .data_publication_state(successor)
            .unwrap()
            .send_error
            .is_none()
    );
}

#[test]
fn older_success_cannot_clear_a_newer_owned_queue_failure() {
    let (mut agent, control, _) = control::publisher(DataDelivery::Latest);
    let generation = control.generation;
    let owner = claim(&mut agent, DataDelivery::Latest);
    let old = agent.begin_owned_data_send(owner, 1).unwrap();
    let newer = agent.begin_owned_data_send(owner, 1).unwrap();
    let full = agent.owned_data_mailbox_full(newer);
    assert_eq!(
        agent.data_publication_state(owner).unwrap().send_error,
        Some(full.clone())
    );
    let (sent, changed) = agent.send_owned_data_at(old, vec![1], Duration::ZERO);
    assert_eq!(finished(&mut agent), [(sent.unwrap(), None)]);
    assert!(!changed);
    let (operation, channel, _) = next_data_record(&mut agent);
    acknowledge_send(&mut agent, generation, channel, operation);
    let state = agent.data_publication_state(owner).unwrap();
    assert_eq!(state.send_error, Some(full));
    let observer = crate::observer::DataPublicationStateObserver::new(state);

    let retry = agent.begin_owned_data_send(owner, 1).unwrap();
    assert!(
        agent
            .data_publication_state(owner)
            .unwrap()
            .send_error
            .is_some()
    );
    let (sent, changed) = agent.send_owned_data_at(retry, vec![2], Duration::ZERO);
    sent.unwrap();
    assert!(changed);
    let (operation, channel, _) = next_data_record(&mut agent);
    acknowledge_send(&mut agent, generation, channel, operation);
    observer
        .prepare(agent.data_publication_state(owner).unwrap(), false)
        .unwrap()
        .notify();
    let clean = observer.state();
    assert_eq!(clean.send_error, None);
    let another = agent.begin_owned_data_send(owner, 1).unwrap();
    let (sent, changed) = agent.send_owned_data_at(another, vec![3], Duration::ZERO);
    sent.unwrap();
    assert!(!changed);
    observer
        .prepare(agent.data_publication_state(owner).unwrap(), false)
        .unwrap()
        .notify();
    assert_eq!(observer.state(), clean);
}

#[test]
fn browser_send_settles_locally_without_promising_host_acceptance() {
    let (mut agent, control, publication) = control::publisher(DataDelivery::Latest);
    let generation = control.generation;
    let send = agent
        .send_data(spec(DataDelivery::Latest), vec![5; 1037])
        .unwrap();
    assert_eq!(finished(&mut agent), vec![(send, None)]);
    let (operation, channel, payload) = next_data_record(&mut agent);
    assert_eq!(channel, control::data_channel(&publication));
    assert!(!decode_data_payload(&payload).0.marker());
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::SendFailed {
            operation,
            generation,
            channel,
            message: "host queue full".into(),
        }))
        .unwrap();
    acknowledge_send(&mut agent, generation, channel, operation);
    assert!(finished(&mut agent).is_empty());
    assert_only_data_timers(&mut agent);
}

#[test]
fn expired_browser_send_does_not_resume_after_a_late_host_settlement() {
    let (mut agent, control, publication) = control::publisher(DataDelivery::Unreliable);
    let generation = control.generation;
    let spec = spec(DataDelivery::Unreliable);
    let now = Duration::from_secs(1);
    agent
        .send_data_at(spec.clone(), vec![5; 1037], now)
        .unwrap();
    let (operation, channel, payload) = next_data_record(&mut agent);
    assert_eq!(channel, control::data_channel(&publication));
    assert!(!decode_data_payload(&payload).0.marker());
    let settled = HostEvent::DataChannel(DataChannelEvent::Sent {
        operation,
        generation,
        channel,
    });
    // An expired packet still owns the pending host operation. Merely advancing
    // the caller clock cannot permit a second in-flight host send.
    let late = now.saturating_add(Duration::from_secs(2));
    assert!(matches!(
        agent.send_data_at(spec.clone(), vec![], late),
        Err(AgentError::InvalidTopic(TopicError::SendQueueFull(_)))
    ));
    agent.handle_at(settled, late).unwrap();
    assert_only_data_timers(&mut agent);
    agent.send_data_at(spec, b"fresh".to_vec(), late).unwrap();
    let (_, _, payload) = next_data_record(&mut agent);
    let (packet, record, offset, bytes) = decode_data_payload(&payload);
    assert_eq!(
        (packet.sequence(), record, offset, bytes),
        (1, 1, true, b"fresh".as_slice())
    );
}

#[test]
fn send_does_not_bypass_an_owned_declaration_or_binding() {
    let (mut agent, _) = control::connected();
    let declaration = spec(DataDelivery::Unreliable);
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::DeclareDataPublication {
            spec: declaration.clone(),
        })
        .unwrap()
    else {
        panic!("data publication")
    };
    assert!(
        agent
            .send_data(spec(DataDelivery::Reliable), vec![1])
            .is_err()
    );
    assert!(matches!(
        agent.send_data(declaration, vec![1]),
        Err(AgentError::InvalidTopic(TopicError::PublisherUnavailable(
            _
        )))
    ));
    agent.resource(ResourceCommand::Release { owner }).unwrap();
}

#[test]
fn owned_send_requires_authoritative_installation_not_just_preparation() {
    let (mut agent, control) = control::joining(TopicRegistrations {
        publishers: vec![publisher("state", DataDelivery::Unreliable)],
        subscribers: vec![],
    });
    control.activate(&mut agent);
    let generation = control.generation;
    assert!(
        agent
            .send_data(spec(DataDelivery::Unreliable), vec![255])
            .is_err()
    );
    let publication = control.prepare_data(&mut agent);
    assert!(
        agent
            .send_data(spec(DataDelivery::Unreliable), vec![255])
            .is_err()
    );
    assert!(finished(&mut agent).is_empty());
    control.install_publication(&mut agent, &publication, webrtc_connection::SOURCE);
    let ticket = agent
        .send_data(spec(DataDelivery::Unreliable), vec![255])
        .unwrap();
    let (operation, channel, bytes) = next_data_record(&mut agent);
    assert_eq!(channel, control::data_channel(&publication));
    assert_eq!(decode_data_payload(&bytes).3, [255]);
    acknowledge_send(&mut agent, generation, channel, operation);
    assert_eq!(finished(&mut agent), vec![(ticket, None)]);
}

#[test]
fn owned_send_binding_wait_is_bounded_and_timeout_releases_only_its_admission() {
    let mut agent = Agent::new(config()).unwrap();
    assert!(matches!(
        agent.send_data(spec(DataDelivery::Unreliable), vec![]),
        Err(AgentError::InvalidResource(
            TrackResourceError::NotConnected
        ))
    ));
    assert!(agent.snapshot().topics.publishers.is_empty());
    agent.command(AgentCommand::Join("room".into())).unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::CreateOffer { .. })
    ));
    let mut first = None;
    for _ in 0..TOPIC_SEND_QUEUE_CAPACITY {
        let ticket = agent
            .send_data(spec(DataDelivery::Unreliable), vec![0, 255])
            .unwrap();
        let timer = deadline(&mut agent);
        first.get_or_insert((ticket, timer));
    }
    assert!(matches!(
        agent.send_data(spec(DataDelivery::Unreliable), vec![]),
        Err(AgentError::InvalidTopic(TopicError::SendQueueFull(_)))
    ));
    assert!(matches!(
        agent.send_data(
            TrackSpec::Data {
                track_id: "oversized".into(),
                delivery: DataDelivery::Unreliable
            },
            vec![0; MAX_TOPIC_PAYLOAD_BYTES + 1]
        ),
        Err(AgentError::InvalidTopic(TopicError::PayloadTooLarge { .. }))
    ));
    assert_eq!(
        agent.snapshot().topics.publishers.len(),
        1,
        "invalid sends do not establish producer interest"
    );
    let (ticket, timer) = first.unwrap();
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    assert_eq!(
        finished(&mut agent),
        vec![(ticket, Some(DataSendFailure::TimedOut))]
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Timer(TimerEffect::Cancel { timer })
    );
    agent
        .send_data(spec(DataDelivery::Unreliable), vec![])
        .unwrap();
    deadline(&mut agent);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: agent.snapshot().desired_revision.saturating_add(1),
            connected: false,
            ..DesiredState::default()
        }))
        .unwrap();
    let results = finished(&mut agent);
    assert_eq!(results.len(), TOPIC_SEND_QUEUE_CAPACITY);
    assert!(
        results
            .iter()
            .all(|(_, error)| *error == Some(DataSendFailure::Disconnected))
    );
    assert_eq!(
        agent.snapshot().topics.publishers.len(),
        1,
        "disconnect preserves lazy producer declarations"
    );
}

#[test]
fn send_queued_during_join_enters_only_the_verified_binding() {
    let (mut agent, control) = control::joining(TopicRegistrations {
        publishers: vec![publisher("state", DataDelivery::Unreliable)],
        subscribers: vec![],
    });
    let send = agent
        .send_data(spec(DataDelivery::Unreliable), vec![0, 255])
        .unwrap();
    let timer = deadline(&mut agent);
    assert!(finished(&mut agent).is_empty());
    control.activate(&mut agent);
    let publication = control.prepare_data(&mut agent);
    assert!(finished(&mut agent).is_empty());
    control.install_publication(&mut agent, &publication, webrtc_connection::SOURCE);
    assert_eq!(finished(&mut agent), vec![(send, None)]);
    loop {
        match next_effect(&mut agent) {
            Effect::Timer(TimerEffect::Cancel { timer: cancelled }) if cancelled == timer => break,
            Effect::Timer(_) => continue,
            effect => panic!("expected admission deadline cancellation before send: {effect:?}"),
        }
    }
    let (operation, channel, bytes) = next_data_record(&mut agent);
    assert_eq!(channel, control::data_channel(&publication));
    assert_eq!(decode_data_payload(&bytes).3, [0, 255]);
    let (mut sink, remote) = control::connected();
    let subscription = subscriber("state", DataDelivery::Unreliable);
    let owner = receive_data_owner(&mut sink, &subscription);
    let target = remote.subscribe(&mut sink, &subscription, webrtc_connection::SOURCE);
    let read = |sink: &mut Agent| sink.resource(ResourceCommand::ReadData { owner }).unwrap();
    acknowledge_send(&mut agent, control.generation, channel, operation);
    assert_eq!(read(&mut sink), ResourceResult::Event { event: None });
    webrtc_connection::relay_primary(
        &mut sink,
        remote.generation,
        control::data_channel(&target),
        bytes,
        Duration::ZERO,
    );
    assert_eq!(
        read(&mut sink),
        ResourceResult::Event {
            event: Some(DataEvent::Message {
                participant_id: subscription.participant_id,
                track_id: subscription.topic,
                publication_id: webrtc_connection::SOURCE.into(),
                delivery: subscription.mode,
                sequence: 0,
                data: vec![0, 255],
            })
        }
    );
    assert_eq!(read(&mut sink), ResourceResult::Event { event: None });
}

#[test]
fn payload_reset_cannot_erase_a_publication_denial() {
    for reset_first in [true, false] {
        let (mut agent, control) = control::joining(TopicRegistrations::default());
        let owner = claim(&mut agent, DataDelivery::Latest);
        control.activate(&mut agent);
        let publication = control.prepare_data(&mut agent);
        control.install_publication(&mut agent, &publication, webrtc_connection::SOURCE);
        let reset = |agent: &mut Agent| {
            agent
                .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
                    generation: control.generation,
                    channel: control::data_channel(&publication),
                    reset_complete: true,
                }))
                .unwrap();
        };
        if reset_first {
            reset(&mut agent);
        }
        control.observe(
            &mut agent,
            &publication,
            2,
            state::control_result::Outcome::Gone(state::Failure {
                code: state::FailureCode::PermissionDenied.into(),
                ..Default::default()
            }),
        );
        if !reset_first {
            reset(&mut agent);
        }
        let state = agent.data_publication_state(owner).unwrap();
        assert_eq!(
            state.error.unwrap().code,
            crate::ffi::ErrorCode::PermissionDenied
        );
        assert_eq!(
            state.admission,
            crate::ffi::PublicationAdmissionStatus::Rejected
        );
        assert_eq!(
            state.execution,
            crate::ffi::PublicationExecution::Unavailable
        );
    }
}

#[test]
fn owned_source_end_fences_pending_data_records() {
    let (mut agent, control, publication) = control::publisher(DataDelivery::Unreliable);
    let generation = control.generation;
    let send = agent
        .send_data(spec(DataDelivery::Unreliable), vec![1; 1037])
        .unwrap();
    let (old_operation, channel, _) = next_data_record(&mut agent);
    assert_eq!(channel, control::data_channel(&publication));
    assert_eq!(finished(&mut agent), vec![(send, None)]);
    control.observe(
        &mut agent,
        &publication,
        2,
        state::control_result::Outcome::Gone(state::Failure {
            code: state::FailureCode::ResourceGone.into(),
            ..Default::default()
        }),
    );
    assert!(finished(&mut agent).is_empty());
    let mut closed = false;
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            effect if data_timer(&effect) => {}
            Effect::Rtc(RtcEffect::CloseDataChannel {
                generation: actual,
                channel: actual_channel,
            }) => {
                assert_eq!(actual, generation);
                assert_eq!(actual_channel, channel);
                assert!(!closed);
                closed = true;
            }
            effect => panic!("source-local cutoff: {effect:?}"),
        }
    }
    assert!(closed);
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert!(agent.snapshot().terminal_failure.is_none());
    acknowledge_send(&mut agent, generation, channel, old_operation);
    assert!(finished(&mut agent).is_empty());
    assert!(
        agent.next_effect_after_turn().is_none(),
        "retired bytes cannot move to a replacement"
    );
}

#[test]
fn terminal_connection_failure_rejects_a_send_waiting_for_its_first_binding() {
    for (status, code) in [
        (401, crate::ffi::ErrorCode::PermissionDenied),
        (409, crate::ffi::ErrorCode::Conflict),
    ] {
        let mut agent = Agent::new(config()).unwrap();
        let (_, operation) = begin_connect(&mut agent, desired(1), channel(12));
        let send = agent
            .send_data(spec(DataDelivery::Unreliable), vec![1])
            .unwrap();
        deadline(&mut agent);
        agent
            .handle(HostEvent::Http(HttpEvent::Response {
                operation,
                response: HttpResponse {
                    effective_uri: None,
                    status,
                    headers: vec![],
                    body: vec![],
                },
            }))
            .unwrap();
        let observed = crate::ffi::AgentState::from(agent.snapshot())
            .error
            .unwrap();
        assert_eq!(observed.code, code);
        let results = finished(&mut agent);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, send);
        let failure = results[0].1.as_ref().expect("terminal send failure");
        assert_eq!(crate::ffi::ErrorInfo::from(failure), observed);
        let rejected = agent
            .send_data(spec(DataDelivery::Unreliable), vec![2])
            .unwrap_err();
        assert_eq!(crate::ffi::ErrorInfo::from(&rejected), observed);
        agent.command(AgentCommand::Connect).unwrap();
        assert!(agent.snapshot().terminal_failure.is_none());
        assert_eq!(crate::ffi::ErrorInfo::from(failure), observed);
        assert!(
            finished(&mut agent).is_empty(),
            "explicit retry cannot retarget the failed send"
        );
        while let Some(effect) = agent.next_effect_after_turn() {
            assert!(!matches!(
                effect,
                Effect::DataChannel(DataChannelEffect::Send { .. })
            ));
        }
    }
}
