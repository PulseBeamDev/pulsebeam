use super::*;
use crate::ffi::{AgentState, AgentStatus, ErrorCode, ErrorInfo};
use pulsebeam_proto::state;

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

pub(crate) const OFFER: &str =
    "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:data\r\n";

pub(crate) fn joining(topics: crate::TopicRegistrations) -> (Agent, Generation, ChannelId) {
    let response = control::response();
    let mut agent = Agent::new(AgentConfig {
        endpoint: "https://sfu.test/".into(),
        token: "private-token".into(),
        retry: Default::default(),
        log_level: Default::default(),
    })
    .unwrap();
    agent
        .command(AgentCommand::replace_desired(DesiredState {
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
    let (operation, _) = webrtc_request(&mut agent, generation);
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

#[test]
fn renewal_failure_tracks_credential_and_room_without_releasing_the_session() {
    let (mut agent, _) = control::connected();
    assert_only_data_timers(&mut agent);
    let patch = |agent: &mut Agent| {
        let Effect::Http(HttpEffect::Request {
            operation, request, ..
        }) = next_without_data_timer(agent)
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

#[test]
fn ordered_browser_receiver_settles_an_observed_gap() {
    for shared in [false, true] {
        let subscriber = subscriber("cursor", DataDelivery::Reliable);
        let (mut agent, control) = control::connected();
        let generation = control.generation;
        let owner = receive_data_owner(&mut agent, &subscriber);
        if shared {
            receive_data_owner(
                &mut agent,
                &TopicSubscriber {
                    mode: DataDelivery::Latest,
                    ..subscriber.clone()
                },
            );
        }
        let track = control.lookup_data(&mut agent, &subscriber, REMOTE_SOURCE);
        let request = control.prepare_data(&mut agent);
        control.install(&mut agent, &request, 1, track);
        let channel = control::data_channel(&request);
        assert_eq!(
            agent.snapshot().topics.subscribers.len(),
            if shared { 2 } else { 1 }
        );
        assert!(
            agent
                .snapshot()
                .topics
                .subscribers
                .iter()
                .all(|status| status.channel == Some(channel) && status.publishers == 1)
        );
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
                    participant_id: subscriber.participant_id.clone(),
                    track_id: subscriber.topic.clone(),
                    publication_id: REMOTE_SOURCE.into(),
                    delivery: crate::ffi::DataDelivery::Reliable,
                    sequence: 2,
                    data: b"A".to_vec(),
                }),
            }
        );
        agent.handle(packet(21, 3, false, b"B")).unwrap();
        agent.handle(packet(23, 4, true, b"C")).unwrap();
        let (timer, after) = next_data_wake(&mut agent);
        assert_eq!(after, Duration::from_secs(2));
        assert_eq!(
            read(&mut agent).unwrap(),
            ResourceResult::Event { event: None }
        );
        agent
            .handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), after)
            .unwrap();
        assert_eq!(
            agent.snapshot().topics.subscribers.len(),
            usize::from(shared)
        );
        assert!(matches!(
            read(&mut agent),
            Err(AgentError::InvalidResource(TrackResourceError::ReceiveFailed(error)))
                if error.code == crate::ffi::ErrorCode::ContinuityLost,
        ));
        if shared {
            control.lookup_data(&mut agent, &subscriber, REMOTE_SOURCE);
            assert_only_data_timers(&mut agent);
            assert_eq!(
                agent.snapshot().topics.subscribers[0].channel,
                Some(channel)
            );
        } else {
            let retirement = control.retirement(&mut agent);
            assert_eq!(
                retirement.intent.as_ref().unwrap().resource,
                request.intent.as_ref().unwrap().resource
            );
            control.retire(&mut agent, &retirement);
            assert_eq!(
                next_without_data_timer(&mut agent),
                Effect::Rtc(RtcEffect::CloseDataChannel {
                    generation,
                    channel
                })
            );
        }
    }
}

#[test]
fn reliable_browser_keeps_probes_overtaken_by_a_maximum_record_across_wrap() {
    use crate::message::{ByteStream, Sender};
    use pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES;

    // The maximum occupies 84 slots. With 44 earlier packets this fills
    // the channel window exactly; a 45th exceeds it even before expiry.
    for (probes, repair_ms) in [(1, 100), (44, 1999), (45, 100), (1, 2000)] {
        let subscriber = subscriber("cursor", DataDelivery::Reliable);
        let (mut agent, control) = control::connected();
        let owner = receive_data_owner(&mut agent, &subscriber);
        let track = control.lookup_data(&mut agent, &subscriber, REMOTE_SOURCE);
        let request = control.prepare_data(&mut agent);
        control.install(&mut agent, &request, 1, track);
        let channel = control::data_channel(&request);
        let (ssrc, pt) = browser_scope(channel);
        let stream = ByteStream::new(ssrc, pt, SCTP_RTP_PLAINTEXT_BYTES).unwrap();
        let mut sender = Sender::default();
        let mut sequence = u16::MAX - 2;
        let mut encode = |data: Vec<u8>| {
            sender
                .enqueue(data, Duration::ZERO, Duration::from_secs(2))
                .unwrap();
            std::iter::from_fn(|| sender.next_packet(Duration::ZERO, stream, &mut sequence))
                .collect::<Vec<_>>()
        };
        let receive = |agent: &mut Agent, packet, ms| {
            relay_primary(
                agent,
                control.generation,
                channel,
                packet,
                Duration::from_millis(ms),
            );
        };
        let read = |agent: &mut Agent| agent.resource(ResourceCommand::ReadData { owner });
        let expect = |agent: &mut Agent, number, bytes: &[u8]| {
            let ResourceResult::Event {
                event: Some(DataEvent::Message { sequence, data, .. }),
            } = read(agent).unwrap()
            else {
                panic!("missing record {number}");
            };
            assert_eq!(sequence, number);
            assert!(data == bytes);
        };
        let probe = [0, 255, 9];
        receive(&mut agent, encode(probe.to_vec()).pop().unwrap(), 0);
        expect(&mut agent, 0, &probe);
        let mut earlier: Vec<_> = (0..probes).flat_map(|_| encode(probe.to_vec())).collect();
        let delayed = earlier.remove(0);
        let bytes: Vec<_> = (0..=u16::MAX).map(|n| n.to_be_bytes()[1]).collect();
        let packets = encode(bytes.clone());
        assert_eq!(packets.len(), 84);
        let marker = packets.last().unwrap().clone();
        for packet in earlier.into_iter().chain(packets).rev() {
            receive(&mut agent, packet, 0);
        }
        if probes <= 44 {
            assert_eq!(
                read(&mut agent).unwrap(),
                ResourceResult::Event { event: None }
            );
            receive(&mut agent, marker, repair_ms - 1);
            if repair_ms == 2000 {
                let (timer, after) = next_data_wake(&mut agent);
                assert_eq!(after, Duration::from_secs(2));
                agent
                    .handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), after)
                    .unwrap();
            }
        }
        receive(&mut agent, delayed.clone(), repair_ms);
        if probes > 44 || repair_ms == 2000 {
            assert!(matches!(
                read(&mut agent),
                Err(AgentError::InvalidResource(TrackResourceError::ReceiveFailed(error)))
                    if error.code == ErrorCode::ContinuityLost
            ));
            continue;
        }
        for number in 1..=probes {
            expect(&mut agent, number, &probe);
        }
        expect(&mut agent, probes + 1, &bytes);
        receive(&mut agent, delayed, repair_ms);
        assert_eq!(
            read(&mut agent).unwrap(),
            ResourceResult::Event { event: None }
        );
    }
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
    let (timer, after) = next_data_wake(&mut agent);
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
    use crate::ffi::PublicationExecution;
    use state::control_result::Outcome;
    let waiting = Outcome::Waiting(state::ControlLive {
        binding_id: request.intent.as_ref().unwrap().resource,
        publication_id: track.publication_id.clone(),
        track: Some(track.clone()),
        activity: None,
    });
    control.observe(&mut agent, &request, 1, waiting.clone());
    control.install(&mut agent, &request, 2, track.clone());
    assert_eq!(
        agent.data_subscription_state(owner).unwrap().execution,
        PublicationExecution::Installed
    );
    control.observe(&mut agent, &request, 3, waiting.clone());
    control.install(&mut agent, &request, 2, track.clone());
    let suspended = agent.data_subscription_state(owner).unwrap();
    assert_eq!(suspended.execution, PublicationExecution::Unavailable);
    assert_eq!(suspended.source_track_id.as_deref(), Some(REMOTE_SOURCE));
    assert!(suspended.terminal_error.is_none());
    agent.handle(message(scope, 0, 0, 0, true, b"x")).unwrap();
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    control.install(&mut agent, &request, 4, track);
    control.observe(&mut agent, &request, 3, waiting);
    assert_eq!(
        agent.data_subscription_state(owner).unwrap().execution,
        PublicationExecution::Installed
    );
    for wrong in [(scope.0.wrapping_add(1), scope.1), (scope.0, 111)] {
        agent.handle(message(wrong, 0, 0, 0, true, b"x")).unwrap();
        assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    }
    // A cold tail does not establish a record. The new record skips a hole
    // in its superseded predecessor without waiting for a timer.
    agent.handle(message(scope, 1, 1, 782, true, b"A")).unwrap();
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    agent.handle(message(scope, 3, 2, 0, true, b"B")).unwrap();
    agent
        .handle(message(scope, 2, 1, 0, false, &[0; 782]))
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
            })
        }
    );
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    assert_only_data_timers(&mut agent);
}

pub(super) fn relay_primary(
    sink: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    mut payload: Vec<u8>,
    now: Duration,
) {
    // Simulate only the relay's per-leg SSRC projection.
    payload[8..12].copy_from_slice(&browser_scope(channel).0.to_be_bytes());
    sink.handle_at(
        HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload,
        }),
        now,
    )
    .unwrap();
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
    assert_eq!(
        notices.iter().filter(|note| matches!(note, Notification::DataSendFinished { send: id, .. } if *id == send)).collect::<Vec<_>>(),
        vec![&Notification::DataSendFinished { send, error: None }]
    );
    assert_eq!(read(&mut sink), ResourceResult::Event { event: None });
    let mut incoming = Vec::new();
    let chunks = bytes.chunks(782);
    let count = chunks.len();
    let mut elapsed = Duration::ZERO;
    for (index, chunk) in chunks.enumerate() {
        if index > 0 && index.is_multiple_of(8) {
            let timer = loop {
                match next_effect(&mut agent) {
                    Effect::Timer(TimerEffect::Cancel { .. }) => continue,
                    Effect::Timer(TimerEffect::Schedule { timer, after }) => {
                        assert_eq!(after, Duration::from_millis(1));
                        elapsed = elapsed.saturating_add(after);
                        break timer;
                    }
                    effect => panic!("unpaced fragment: {effect:?}"),
                }
            };
            assert!(agent.next_effect().is_none());
            agent
                .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
                .unwrap();
        }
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
        assert_eq!(offset, index == 0);
        assert_eq!(packet.marker(), index.saturating_add(1) == count);
        assert_eq!(fragment, chunk);
        assert!(payload.len() > chunk.len());
        assert!(payload.len() <= 1058);
        incoming.push(payload);
        assert_only_data_timers(&mut agent);
        acknowledge_send(&mut agent, generation, channel, operation);
    }
    assert_only_data_timers(&mut agent);
    // On the unordered channel the marker can arrive before the prefix,
    // and the second fragment can be the last one to close the gap.
    let marker = incoming.pop().unwrap();
    let missing = incoming.remove(1);
    let receive = |sink: &mut Agent, payload| {
        relay_primary(sink, sink_control.generation, receiving, payload, now);
    };
    receive(&mut sink, marker);
    for packet in incoming {
        receive(&mut sink, packet);
    }
    assert_eq!(read(&mut sink), ResourceResult::Event { event: None });
    receive(&mut sink, missing);
    let event = |sequence, data| ResourceResult::Event {
        event: Some(DataEvent::Message {
            participant_id: subscriber.participant_id.clone(),
            track_id: subscriber.topic.clone(),
            publication_id: REMOTE_SOURCE.into(),
            delivery: crate::ffi::DataDelivery::Reliable,
            sequence,
            data,
        }),
    };
    assert_eq!(read(&mut sink), event(0, bytes));

    assert_eq!(elapsed, Duration::from_millis(10));
    agent
        .send_data_at(
            spec,
            vec![42],
            now.saturating_add(Duration::from_millis(11)),
        )
        .unwrap();
    let (operation, channel, payload) = next_data_record(&mut agent);
    let (packet, record, offset, bytes) = decode_data_payload(&payload);
    assert_eq!((packet.timestamp(), record, offset), (90_990, 1, true));
    assert!(bytes == [42] && packet.marker());
    acknowledge_send(&mut agent, generation, channel, operation);
    receive(&mut sink, payload);
    assert_eq!(read(&mut sink), event(1, vec![42]));
    assert_eq!(read(&mut sink), ResourceResult::Event { event: None });
    assert_only_data_timers(&mut agent);
    assert_only_data_timers(&mut sink);
}
