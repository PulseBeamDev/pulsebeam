use super::*;
use crate::ffi::{AgentState, AgentStatus, ErrorCode, ErrorInfo};
use pulsebeam_proto::state::{self, codec};

pub(crate) fn observe(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    records: Vec<state::ServerStateRecord>,
) {
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: codec::encode_server(&state::ServerStateBatch {
                records,
                initial_complete: false,
            })
            .unwrap(),
        }))
        .unwrap();
}

pub(crate) fn drain_batches(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
) -> Vec<state::ClientStateBatch> {
    let mut batches = Vec::new();
    while let Some(effect) = agent.next_effect_after_turn() {
        if let Effect::DataChannel(DataChannelEffect::Send {
            operation,
            generation: actual_generation,
            channel: actual_channel,
            payload,
            ..
        }) = effect
        {
            assert_eq!((actual_generation, actual_channel), (generation, channel));
            batches.push(codec::decode_client(&payload).unwrap());
            acknowledge_send(agent, generation, channel, operation);
        }
    }
    batches
}

pub(crate) fn catalog_requests(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
) -> Vec<state::ControlCatalogRequest> {
    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
    use state::datagram::{MAX_CONTROL_BYTES, Request};

    let rtp = SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES).unwrap();
    let mut requests = Vec::new();
    while let Some(effect) = agent.next_effect_after_turn() {
        if let Effect::DataChannel(DataChannelEffect::Send {
            operation,
            generation: actual_generation,
            channel: actual_channel,
            payload,
            ..
        }) = effect
        {
            assert_eq!(actual_generation, generation);
            assert_eq!(actual_channel, channel);
            match Request::decode(rtp.payload(&payload).unwrap(), MAX_CONTROL_BYTES).unwrap() {
                Request::Catalog(request) => requests.push(request),
                // An independent source lookup can also be due on the recheck turn.
                Request::SourceLookup(_) => {}
                _ => panic!("unexpected control request during catalog read"),
            }
            acknowledge_send(agent, generation, actual_channel, operation);
        }
    }
    requests
}

pub(crate) fn catalog_page(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    request: &state::ControlCatalogRequest,
) -> Vec<u8> {
    let result = state::ControlCatalogResult {
        query: request.query,
        request: request.request,
        outcome: Some(state::control_catalog_result::Outcome::Page(
            state::ControlCatalogPage {
                room: request.room.clone(),
                view_revision: 1,
                records: Vec::new(),
                progress: Some(state::control_catalog_page::Progress::Complete(
                    Default::default(),
                )),
            },
        )),
    };
    let payload =
        state::datagram::encode_catalog_result(&result, state::datagram::MAX_CONTROL_BYTES)
            .unwrap();
    receive_control_packet(agent, generation, channel, &payload);
    payload
}

pub(crate) fn receive_control_packet(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    payload: &[u8],
) {
    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};

    let payload = SctpResourceRtp::new(ResourceSender::Edge, state::datagram::MAX_CONTROL_BYTES)
        .unwrap()
        .packet(0, 0, payload)
        .unwrap();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload,
        }))
        .unwrap();
}

pub(crate) fn confirmed(
    key: state::resource_key::Key,
    revision: u64,
    value: state::confirmed_state::Value,
) -> state::ServerStateRecord {
    state::ServerStateRecord {
        key: Some(state::ResourceKey { key: Some(key) }),
        confirmed: Some(state::ConfirmedState {
            evaluated_revision: revision,
            rejection: None,
            value: Some(value),
        }),
    }
}

pub(crate) fn grant(revision: u64) -> state::ServerStateRecord {
    session(revision, None)
}

pub(super) fn session(
    revision: u64,
    closed: Option<state::CloseReason>,
) -> state::ServerStateRecord {
    confirmed(
        state::resource_key::Key::Session(true),
        0,
        state::confirmed_state::Value::Session(state::SessionState {
            authorization: Some(state::Authorization {
                expires_at_unix_seconds: 10_000 + i64::try_from(revision).unwrap(),
                revision,
            }),
            closed: closed.map(|reason| reason as i32),
            diagnostic: String::new(),
            successor_receipt: closed.is_none().then(|| state::SuccessorReceipt {
                proof: vec![17, 29],
                expires_at_unix_seconds: 10_000 + revision,
            }),
        }),
    )
}

pub(crate) const OFFER: &str =
    "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:data\r\n";

pub(crate) fn joining(topics: crate::TopicRegistrations) -> (Agent, Generation, ChannelId) {
    joining_with_response(topics, create_response("p1", "unused", PARTICIPANT_URI))
}

pub(super) fn joining_with_response(
    topics: crate::TopicRegistrations,
    response: HttpResponse,
) -> (Agent, Generation, ChannelId) {
    let mut agent = Agent::new(AgentConfig {
        endpoint: "https://sfu.test/".into(),
        token: "private-token".into(),
        retry: Default::default(),
        log_level: Default::default(),
    })
    .unwrap();
    agent
        .command(AgentCommand::ReplaceDesired(DesiredState {
            revision: 1,
            connected: true,
            topics,
            ..Default::default()
        }))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let Some(Effect::Rtc(RtcEffect::CreateOffer {
        generation,
        data_channels,
        ..
    })) = agent.next_effect_after_turn()
    else {
        panic!("offer")
    };
    assert_eq!(data_channels.len(), 1);
    assert_eq!(data_channels[0].negotiated_id, Some(1));
    let channel = ChannelId::new(400).unwrap();
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: OFFER.into(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: Vec::new(),
                signaling_channel: channel,
                data_channels: Vec::new(),
            },
        }))
        .unwrap();
    let (operation, _) = native_request(&mut agent, generation);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response,
        }))
        .unwrap();
    assert!(matches!(
        agent.next_effect_after_turn(),
        Some(Effect::Rtc(RtcEffect::ApplyAnswer { .. }))
    ));
    (agent, generation, channel)
}

pub(super) fn complete_initial_state(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
) {
    activate(agent, generation, channel);
    observe(agent, generation, channel, vec![grant(1)]);
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: codec::encode_server(&state::ServerStateBatch {
                records: Vec::new(),
                initial_complete: true,
            })
            .unwrap(),
        }))
        .unwrap();
}

pub(super) fn activate(agent: &mut Agent, generation: Generation, channel: ChannelId) {
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected { generation }))
        .unwrap();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel,
        }))
        .unwrap();
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(Default::default()),
        }))
        .unwrap();
}

pub(crate) fn connected(topics: crate::TopicRegistrations) -> (Agent, Generation, ChannelId) {
    let (mut agent, generation, channel) = joining(topics);
    complete_initial_state(&mut agent, generation, channel);
    assert!(agent.next_effect_after_turn().is_none());
    (agent, generation, channel)
}

#[test]
fn renewal_failure_tracks_credential_and_room_without_releasing_the_session() {
    let (mut agent, _, _) = connected(Default::default());
    let patch = |agent: &mut Agent| {
        let Effect::Http(HttpEffect::Request {
            operation, request, ..
        }) = next_effect(agent)
        else {
            panic!("expected credential PATCH");
        };
        assert_eq!(request.method, HttpMethod::Patch);
        operation
    };
    let deny = |agent: &mut Agent, operation| {
        agent
            .handle(HostEvent::Http(HttpEvent::Response {
                operation,
                response: HttpResponse {
                    effective_uri: None,
                    status: 403,
                    headers: Vec::new(),
                    body: b"untrusted server denial".to_vec(),
                },
            }))
            .unwrap();
    };

    agent
        .command(AgentCommand::RenewAuthorization("denied".into()))
        .unwrap();
    let operation = patch(&mut agent);
    let version = agent.snapshot().version;
    deny(&mut agent, operation);
    let denied = AgentState::from(agent.snapshot());
    let error = ErrorInfo::new(ErrorCode::PermissionDenied, "Authorization failed");
    assert_eq!(denied.status, AgentStatus::Joined);
    assert_eq!(denied.error.as_ref(), Some(&error));
    assert_eq!(denied.evaluated_credential_revision, 1);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10_001));
    assert!(agent.snapshot().version > version);

    agent
        .command(AgentCommand::RenewAuthorization("superseded".into()))
        .unwrap();
    assert_eq!(AgentState::from(agent.snapshot()).error, None);
    let superseded = patch(&mut agent);
    agent
        .command(AgentCommand::RenewAuthorization("newest".into()))
        .unwrap();
    deny(&mut agent, superseded);
    let waiting = AgentState::from(agent.snapshot());
    assert_eq!(waiting.status, AgentStatus::Joined);
    assert_eq!(waiting.error, None);
    assert_eq!(waiting.evaluated_credential_revision, 2);
    let current = patch(&mut agent);
    deny(&mut agent, current);
    assert_eq!(AgentState::from(agent.snapshot()).error, Some(error));

    let outcome = agent.snapshot().credential_outcome.clone();
    let version = agent.snapshot().version;
    agent
        .command(AgentCommand::Join("other-room".into()))
        .unwrap();
    assert!(agent.snapshot().version > version);
    assert_eq!(AgentState::from(agent.snapshot()).error, None);
    assert_eq!(agent.snapshot().credential_outcome, outcome);
}

pub(crate) const SOURCE: &str = "opaque/server/data/source";
pub(crate) const REMOTE_SOURCE: &str = "opaque/server/remote/source";

#[derive(Clone)]
pub(crate) struct PreparedData {
    pub channel: ChannelId,
    pub reference: u64,
    pub revision: u64,
    pub spec: state::ResourceSpec,
}

pub(crate) fn prepare_channel(
    agent: &mut Agent,
    generation: Generation,
    control: ChannelId,
) -> (ChannelId, DataChannelSpec) {
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Prepared {
            generation,
            channel: control,
            preparation: Ok(PreparedDataChannel {
                stream_id: 0,
                negotiated: true,
                ordered: true,
                reliability: DataChannelReliability::Reliable,
                association_max_channels: Some(8),
            }),
        }))
        .unwrap();
    let effect = next_without_data_timer(agent);
    let Effect::Rtc(RtcEffect::CreateDataChannel {
        generation: actual,
        channel,
        specification,
    }) = effect
    else {
        panic!("payload allocation, got {effect:?}")
    };
    assert_eq!(actual, generation);
    let stream_id = specification.negotiated_id.unwrap();
    assert_ne!(stream_id, 0);
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Prepared {
            generation,
            channel,
            preparation: Ok(PreparedDataChannel {
                stream_id,
                negotiated: true,
                ordered: specification.ordered,
                reliability: specification.reliability,
                association_max_channels: Some(8),
            }),
        }))
        .unwrap();
    (channel, specification)
}

#[test]
fn ordered_browser_receiver_settles_an_observed_gap() {
    let subscriber = subscriber("cursor", DataDelivery::Reliable);
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let owner = receive_data_owner(&mut agent, &subscriber);
    let channel = control::data_channel(&control.subscribe(&mut agent, &subscriber, REMOTE_SOURCE));
    let message = |channel, payload| {
        HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload,
        })
    };
    let read = |agent: &mut Agent| agent.resource(ResourceCommand::ReadData { owner });
    assert_eq!(
        read(&mut agent).unwrap(),
        ResourceResult::Event { event: None }
    );
    assert!(agent.next_effect_after_turn().is_none());

    let packet = |rtp, record, marker, data| {
        message(
            channel,
            browser_packet(browser_scope(channel), rtp, record, 0, marker, data),
        )
    };
    agent.handle(packet(20, 2, true, b"A")).unwrap();
    assert_eq!(
        read(&mut agent).unwrap(),
        ResourceResult::Event {
            event: Some(DataEvent::Message {
                participant_id: subscriber.participant_id,
                track_id: subscriber.topic,
                publication_id: REMOTE_SOURCE.into(),
                delivery: crate::ffi::DataDelivery::Reliable,
                sequence: 2,
                data: b"A".to_vec(),
                captured_at: None,
                fragment_descriptors: None,
            }),
        }
    );
    agent.handle(packet(21, 3, false, b"B")).unwrap();
    agent.handle(packet(23, 4, true, b"C")).unwrap();
    let mut gap_timer = None;
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            Effect::Timer(TimerEffect::Schedule { timer, after })
                if after == Duration::from_millis(60) =>
            {
                gap_timer = Some(timer);
            }
            _ if data_timer(&effect) => (),
            other => panic!("unexpected browser data effect {other:?}"),
        }
    }
    assert_eq!(
        read(&mut agent).unwrap(),
        ResourceResult::Event { event: None }
    );
    agent
        .handle_at(
            HostEvent::Timer(TimerEvent::Fired {
                timer: gap_timer.unwrap(),
            }),
            Duration::from_millis(60),
        )
        .unwrap();
    assert!(matches!(
        read(&mut agent),
        Err(AgentError::InvalidResource(TrackResourceError::ReceiveFailed(error)))
            if error.code == crate::ffi::ErrorCode::ContinuityLost,
    ));
    assert_only_data_timers(&mut agent);
}

#[test]
fn lossy_browser_record_expires_with_no_more_input_and_late_tail_cannot_complete_it() {
    let subscriber = subscriber("cursor", DataDelivery::Unreliable);
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let owner = receive_data_owner(&mut agent, &subscriber);
    let track = control.lookup_data(&mut agent, &subscriber, REMOTE_SOURCE);
    let request = control.prepare_data(&mut agent);
    control.install(&mut agent, &request, 1, track);
    let channel = control::data_channel(&request);
    let packet = |rtp, record, offset, marker, bytes| {
        HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: browser_packet(browser_scope(channel), rtp, record, offset, marker, bytes),
        })
    };
    let read = |agent: &mut Agent| agent.resource(ResourceCommand::ReadData { owner }).unwrap();
    let now = Duration::ZERO;
    agent.handle_at(packet(20, 4, 0, false, b"a"), now).unwrap();
    // Discovery and the incomplete message share the same absolute deadline.
    let mut wake = None;
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            Effect::Timer(TimerEffect::Schedule { timer, after }) => wake = Some((timer, after)),
            Effect::Timer(TimerEffect::Cancel { timer }) => {
                if wake.is_some_and(|(id, _)| id == timer) {
                    wake = None;
                }
            }
            other => panic!("unexpected work before expiry: {other:?}"),
        }
    }
    let (timer, after) = wake.unwrap();
    assert_eq!(after, Duration::from_secs(2));
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    let expired = now.saturating_add(after);
    agent
        .handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), expired)
        .unwrap();
    control.lookup_data(&mut agent, &subscriber, REMOTE_SOURCE);
    assert_eq!(
        read(&mut agent),
        ResourceResult::Event {
            event: Some(DataEvent::Gap {
                participant_id: subscriber.participant_id.clone(),
                publication_id: REMOTE_SOURCE.into(),
                from: 4,
                to: 5,
            })
        }
    );
    agent
        .handle_at(packet(21, 4, 1, true, b"b"), expired)
        .unwrap();
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    agent
        .handle_at(packet(22, 5, 0, true, b"c"), expired)
        .unwrap();
    assert_eq!(
        read(&mut agent),
        ResourceResult::Event {
            event: Some(DataEvent::Message {
                participant_id: subscriber.participant_id,
                track_id: subscriber.topic,
                publication_id: REMOTE_SOURCE.into(),
                delivery: crate::ffi::DataDelivery::Unreliable,
                sequence: 5,
                data: b"c".to_vec(),
                captured_at: None,
                fragment_descriptors: None,
            })
        }
    );
    assert_only_data_timers(&mut agent);
}

#[test]
fn latest_browser_receiver_accepts_only_the_installed_rtp_scope() {
    let subscriber = subscriber("cursor", DataDelivery::Latest);
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let owner = receive_data_owner(&mut agent, &subscriber);
    let track = control.lookup_data(&mut agent, &subscriber, REMOTE_SOURCE);
    let request = control.prepare_data(&mut agent);
    let channel = control::data_channel(&request);
    let message = |scope, sequence, record, offset, marker, bytes| {
        HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            payload: browser_packet(scope, sequence, record, offset, marker, bytes),
            binary: true,
        })
    };
    let read = |agent: &mut Agent| agent.resource(ResourceCommand::ReadData { owner }).unwrap();
    let scope = browser_scope(channel);
    agent.handle(message(scope, 0, 0, 0, true, b"x")).unwrap();
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    control.install(&mut agent, &request, 1, track);
    for wrong in [(scope.0.wrapping_add(1), scope.1), (scope.0, 111)] {
        agent.handle(message(wrong, 0, 0, 0, true, b"x")).unwrap();
        assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    }
    // A cold tail does not establish a record. The new record skips a hole
    // in its superseded predecessor without waiting for a timer.
    agent
        .handle(message(scope, 1, 1, 1036, true, b"A"))
        .unwrap();
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    agent.handle(message(scope, 3, 2, 0, true, b"B")).unwrap();
    agent
        .handle(message(scope, 2, 1, 0, false, &[0; 1036]))
        .unwrap();
    assert_eq!(
        read(&mut agent),
        ResourceResult::Event {
            event: Some(DataEvent::Message {
                participant_id: subscriber.participant_id,
                track_id: subscriber.topic,
                publication_id: REMOTE_SOURCE.into(),
                delivery: crate::ffi::DataDelivery::Latest,
                sequence: 2,
                data: b"B".to_vec(),
                captured_at: None,
                fragment_descriptors: None,
            })
        }
    );
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    assert_only_data_timers(&mut agent);
}

#[test]
fn prepared_browser_resources_round_trip_max_record_as_rtp_effects() {
    let publisher = TopicPublisher {
        topic: "cursor".into(),
        mode: DataDelivery::Reliable,
    };
    let spec = TrackSpec::Data {
        track_id: publisher.topic.clone(),
        delivery: publisher.mode,
    };
    let topics = crate::TopicRegistrations {
        publishers: vec![publisher],
        ..Default::default()
    };
    let (mut agent, control) = control::joining(topics);
    control.activate(&mut agent);
    let generation = control.generation;
    let prepared = control.prepare_data(&mut agent);
    let sending = control::data_channel(&prepared);
    assert!(matches!(
        agent.send_data(spec.clone(), vec![1]),
        Err(AgentError::InvalidTopic(TopicError::PublisherUnavailable(
            _
        )))
    ));
    assert_eq!(agent.snapshot().topics.publishers[0].channel, None);
    assert_eq!(agent.snapshot().topics.publishers[0].publication_id, None);
    control.install_publication(&mut agent, &prepared, SOURCE);
    assert_eq!(agent.snapshot().topics.publishers[0].channel, Some(sending));
    assert_eq!(
        agent.snapshot().topics.publishers[0]
            .publication_id
            .as_deref(),
        Some(SOURCE)
    );
    let subscriber = subscriber("cursor", DataDelivery::Reliable);
    let (mut sink, sink_control) = control::connected();
    let owner = receive_data_owner(&mut sink, &subscriber);
    let receiving =
        control::data_channel(&sink_control.subscribe(&mut sink, &subscriber, REMOTE_SOURCE));
    let read = |agent: &mut Agent| agent.resource(ResourceCommand::ReadData { owner }).unwrap();

    let bytes: Vec<u8> = (0..=u8::MAX)
        .cycle()
        .take(MAX_TOPIC_PAYLOAD_BYTES)
        .collect();
    let now = Duration::from_secs(1);
    let send = agent
        .send_data_at(spec.clone(), bytes.clone(), now)
        .unwrap();
    let notices = drain_notifications(&mut agent);
    assert!(notices.contains(&Notification::DataSendFinished { send, error: None }));
    assert!(
        !notices
            .iter()
            .any(|note| matches!(note, Notification::ReliableData { .. }))
    );
    let mut incoming = Vec::new();
    let chunks = bytes.chunks(1036);
    let count = chunks.len();
    for (index, chunk) in chunks.enumerate() {
        let (operation, channel, payload) = next_data_record(&mut agent);
        assert_eq!(channel, sending);
        let (packet, record, offset, fragment) = decode_data_payload(&payload);
        assert_eq!(
            (packet.ssrc(), packet.payload_type()),
            browser_scope(channel)
        );
        assert_eq!(usize::from(packet.sequence()), index);
        assert_eq!(packet.timestamp(), 90_000);
        assert_eq!(record, 0);
        assert_eq!(usize::from(offset), index.saturating_mul(1036));
        assert_eq!(packet.marker(), index.saturating_add(1) == count);
        assert_eq!(fragment, chunk);
        assert_eq!(payload.len(), chunk.len().saturating_add(22));
        assert!(payload.len() <= 1058);
        incoming.push(payload);
        assert_only_data_timers(&mut agent);
        acknowledge_send(&mut agent, generation, channel, operation);
    }
    assert_only_data_timers(&mut agent);
    incoming.swap(1, 2);
    let receive = |sink: &mut Agent, mut payload: Vec<u8>| {
        // Simulate only the relay's per-leg SSRC projection.
        payload
            .get_mut(8..12)
            .unwrap()
            .copy_from_slice(&browser_scope(receiving).0.to_be_bytes());
        sink.handle_at(
            HostEvent::DataChannel(DataChannelEvent::Message {
                generation: sink_control.generation,
                channel: receiving,
                binary: true,
                payload,
            }),
            now,
        )
        .unwrap();
    };
    for packet in incoming {
        receive(&mut sink, packet);
    }
    let event = |sequence, data| ResourceResult::Event {
        event: Some(DataEvent::Message {
            participant_id: subscriber.participant_id.clone(),
            track_id: subscriber.topic.clone(),
            publication_id: REMOTE_SOURCE.into(),
            delivery: crate::ffi::DataDelivery::Reliable,
            sequence,
            data,
            captured_at: None,
            fragment_descriptors: None,
        }),
    };
    assert_eq!(read(&mut sink), event(0, bytes));

    agent.send_data_at(spec, vec![], now).unwrap();
    let (operation, channel, payload) = next_data_record(&mut agent);
    let (packet, record, offset, bytes) = decode_data_payload(&payload);
    assert_eq!((packet.timestamp(), record, offset), (90_000, 1, 0));
    assert!(bytes.is_empty() && packet.marker());
    acknowledge_send(&mut agent, generation, channel, operation);
    receive(&mut sink, payload);
    assert_eq!(read(&mut sink), event(1, vec![]));
    assert_eq!(read(&mut sink), ResourceResult::Event { event: None });
    assert_only_data_timers(&mut agent);
    assert_only_data_timers(&mut sink);
}

#[test]
fn browser_send_rejects_legacy_metadata_at_the_sdk_boundary() {
    use crate::ffi::{CaptureClock, CaptureTimestamp, DataSendOptions, ErrorCode};
    let (mut agent, _, _) = control::publisher(DataDelivery::Latest);
    let spec = TrackSpec::Data {
        track_id: "state".into(),
        delivery: DataDelivery::Latest,
    };
    let clock = CaptureClock {
        id: "capture".into(),
        epoch: 1,
    };
    let unsupported = |error| matches!(error, AgentError::OperationFailed(info) if info.code == ErrorCode::Unsupported);
    for (capture_clock, record_dd) in [(Some(clock.clone()), false), (None, true)] {
        assert!(unsupported(
            agent
                .resource(ResourceCommand::DeclareDataPublication {
                    spec: spec.clone(),
                    capture_clock,
                    record_dd,
                })
                .unwrap_err()
        ));
    }
    for options in [
        DataSendOptions {
            captured_at: Some(CaptureTimestamp {
                clock,
                nanos: 0,
                uncertainty_ns: None,
            }),
            fragment_descriptors: None,
        },
        DataSendOptions {
            captured_at: None,
            fragment_descriptors: Some(Vec::new()),
        },
    ] {
        assert!(unsupported(
            agent
                .send_data_with_options_at(spec.clone(), vec![1], Some(options), Duration::ZERO)
                .unwrap_err()
        ));
    }
    assert!(agent.next_effect_after_turn().is_none());
}

pub(crate) fn prepare_data_pending(
    agent: &mut Agent,
    generation: Generation,
    control: ChannelId,
) -> (PreparedData, OperationId, Vec<u8>) {
    let (channel, channel_spec) = prepare_channel(agent, generation, control);
    let mut channels = vec![(channel, channel_spec)];
    let mut effect = next_without_data_timer(agent);
    let (operation, output, payload) = loop {
        match effect {
            Effect::Rtc(RtcEffect::CreateDataChannel {
                generation: actual_generation,
                channel: pending_channel,
                specification,
            }) => {
                assert_eq!(actual_generation, generation);
                channels.push((pending_channel, specification.clone()));
                let stream_id = specification.negotiated_id.unwrap();
                assert_ne!(stream_id, 0);
                agent
                    .handle(HostEvent::DataChannel(DataChannelEvent::Prepared {
                        generation,
                        channel: pending_channel,
                        preparation: Ok(PreparedDataChannel {
                            stream_id,
                            negotiated: true,
                            ordered: specification.ordered,
                            reliability: specification.reliability,
                            association_max_channels: Some(8),
                        }),
                    }))
                    .unwrap();
                effect = next_without_data_timer(agent);
            }
            Effect::DataChannel(DataChannelEffect::Send {
                operation,
                channel,
                payload,
                ..
            }) => break (operation, channel, payload),
            other => panic!("StateBatch after physical payload preparation, got {other:?}"),
        }
    };
    assert_eq!(output, control);
    let batch = codec::decode_client(&payload).unwrap();
    assert_eq!(
        batch.records.len(),
        channels.len(),
        "records: {:#?}",
        batch.records
    );
    let mut prepared = batch
        .records
        .iter()
        .map(|record| {
            let (revision, spec, binding) = if let Some(desired) = &record.desired {
                let Some(state::desired_state::Value::Present(spec)) = &desired.value else {
                    panic!("present resource")
                };
                let Some(state::resource_spec::Declaration::Publication(publication)) =
                    &spec.declaration
                else {
                    panic!("data publication")
                };
                let Some(state::publication_spec::Kind::Data(data)) = &publication.kind else {
                    panic!("data publication")
                };
                (
                    desired.revision,
                    spec.as_ref().clone(),
                    data.binding.clone().unwrap(),
                )
            } else {
                panic!("expected publication");
            };
            let stream_id = match binding.transport {
                Some(state::track_binding::Transport::SctpDataV1(sctp)) => sctp.stream_id,
                _ => panic!("SCTP binding"),
            };
            let index = channels
                .iter()
                .position(|(_, spec)| spec.negotiated_id.map(u32::from) == stream_id)
                .expect("prepared stream has a local channel");
            let (channel, _) = channels.swap_remove(index);
            PreparedData {
                channel,
                reference: record.owned,
                revision,
                spec,
            }
        })
        .collect::<Vec<_>>();
    let primary = prepared
        .iter()
        .position(|resource| {
            matches!(
                resource.spec.declaration,
                Some(state::resource_spec::Declaration::Publication(_))
            )
        })
        .unwrap_or(0);
    let primary = prepared.remove(primary);
    assert!(prepared.is_empty());
    (primary, operation, payload)
}

pub(crate) fn prepare_data(
    agent: &mut Agent,
    generation: Generation,
    control: ChannelId,
) -> PreparedData {
    let (prepared, operation, _) = prepare_data_pending(agent, generation, control);
    acknowledge_send(agent, generation, control, operation);
    prepared
}

pub(crate) fn confirm_publication(
    agent: &mut Agent,
    generation: Generation,
    control: ChannelId,
    publication: &PreparedData,
    source: &str,
) {
    let Some(state::resource_spec::Declaration::Publication(declaration)) =
        &publication.spec.declaration
    else {
        panic!("publication")
    };
    let Some(state::publication_spec::Kind::Data(data)) = &declaration.kind else {
        panic!("data")
    };
    let participant = state::Participant {
        participant_id: agent.snapshot().participant_id.clone().unwrap(),

        room_id: agent.snapshot().room_id.clone().unwrap(),
    };
    observe(
        agent,
        generation,
        control,
        vec![confirmed(
            state::resource_key::Key::Owned(publication.reference),
            publication.revision,
            state::confirmed_state::Value::Owned(alloc::boxed::Box::new(state::LiveResource {
                data_v1_source: matches!(
                    data.binding
                        .as_ref()
                        .and_then(|binding| binding.transport.as_ref()),
                    Some(state::track_binding::Transport::SctpDataV1(_))
                )
                .then_some(3),
                spec: Some(publication.spec.clone()),
                participant: Some(participant.clone()),
                track: Some(state::Track {
                    publication_id: source.into(),
                    participant_id: participant.participant_id,
                    room_id: participant.room_id,
                    track_id: declaration.track_id.clone(),
                    kind: Some(state::track::Kind::Data(state::DataTrack {
                        byte_record: false,
                        capture_clock: data.capture_clock.clone(),
                        delivery: data.delivery,
                        record_dd: false,
                    })),
                }),
                execution: state::ExecutionStatus::Installed as i32,
                execution_failure: None,
                activity: None,
            })),
        )],
    );
}

pub(crate) fn connected_publisher(
    mode: DataDelivery,
) -> (Agent, Generation, ChannelId, PreparedData) {
    let (mut agent, generation, control) = connected(TopicRegistrations {
        publishers: vec![publisher("state", mode)],
        subscribers: Vec::new(),
    });
    let publication = prepare_data(&mut agent, generation, control);
    confirm_publication(&mut agent, generation, control, &publication, SOURCE);
    assert!(agent.next_effect_after_turn().is_none());
    let _ = drain_notifications(&mut agent);
    (agent, generation, control, publication)
}
