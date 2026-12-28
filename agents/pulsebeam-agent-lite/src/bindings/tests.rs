use super::*;

use std::time::Duration;

use pulsebeam_agent_core::{
    Agent, AgentCommand, AgentConfig, DataDelivery, DesiredState, TopicPublisher,
    TopicRegistrations, TopicSubscriber,
    resource_control::{ResourceControl, Update},
};
use pulsebeam_core::rtp_wire::RtpHeader;
use pulsebeam_proto::{
    native_lite::{
        AssociationRole, Bootstrap, CCFB, ControlBinding, DirectionCapabilities,
        DirectionalCapabilities, OpaqueCapability, ProfileTable, RtpProfile, UdpAssociation,
    },
    state::{self as wire, datagram},
};
use pulsebeam_rtc::{ConnectionEntropy, MID_EXTENSION, RtpPacket};

const GEN: u64 = 5;
const NOW: Duration = Duration::ZERO;
const BUDGET: usize = datagram::MAX_CONTROL_BYTES;
const PT: u8 = 107;

fn setup(at: Instant) -> (Bindings, Agent, ResourceControl) {
    let capability = DirectionCapabilities {
        rtp: wire::RtpCapabilities {
            header_extensions: vec![MID_EXTENSION.into(), pulsebeam_core::dd::WEBRTC_URI.into()],
            rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            ..Default::default()
        },
        extension_forms: vec![ExtensionForm::OneByte],
        opaque: vec![OpaqueCapability {
            clock_rate: Default::default(),
            feedback: vec![CCFB.into(), "nack".into()],
            rtx_supported: true,
        }],
    };
    let profile = |id, direction| RtpProfile {
        id,
        direction,
        format: pulsebeam_proto::native_lite::PayloadFormat::Opaque {
            clock_rate: Default::default(),
        },
        payload_type: PT,
        rtx_payload_type: Some(PT + 1),
        header_extensions: vec![
            wire::RtpHeaderExtensionParameters {
                id: 3,
                uri: MID_EXTENSION.into(),
            },
            wire::RtpHeaderExtensionParameters {
                id: 4,
                uri: pulsebeam_core::dd::WEBRTC_URI.into(),
            },
        ],
        extension_form: ExtensionForm::OneByte,
        rtcp_mode: wire::RtcpMode::ReducedSize,
        feedback: capability.opaque.first().unwrap().feedback.clone(),
    };
    let (attempt, _) = crate::ClientAttempt::prepare(
        GEN,
        DirectionalCapabilities {
            client_to_edge: capability.clone(),
            edge_to_client: capability.clone(),
        },
        vec!["192.0.2.1:50000".parse().unwrap()],
        Default::default(),
        ConnectionEntropy::new([1; 32]),
    )
    .unwrap();
    let session = attempt
        .establish(
            GEN,
            Bootstrap {
                room_id: "room".into(),
                participant_id: "alice".into(),
                connection_id: "connection".into(),
                association: UdpAssociation::new(
                    AssociationRole::Edge,
                    "edge".into(),
                    "abcdefghijklmnopqrstuvwxyz".into(),
                    [2; 32],
                    vec!["192.0.2.2:41000".parse().unwrap()],
                )
                .unwrap(),
                control: ControlBinding {
                    client: [10, 11],
                    edge: [12, 13],
                    payload_type: 126,
                    repair_payload_type: 127,
                    mid_extension_id: 3,
                },
                profiles: ProfileTable::new(vec![
                    profile(4, Direction::ClientToEdge),
                    profile(5, Direction::EdgeToClient),
                ])
                .unwrap(),
            },
            at,
        )
        .unwrap();
    let mut agent = Agent::with_request_namespace(
        AgentConfig {
            endpoint: "https://edge.example".into(),
            token: "token".into(),
            retry: Default::default(),
            log_level: Default::default(),
        },
        [4; 16],
    )
    .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let mut control = ResourceControl::default();
    control
        .connect_shared(
            GEN,
            session.resource_generation,
            BUDGET,
            NonZeroU64::new(1),
            NOW,
        )
        .unwrap();
    (Bindings::new(Box::new(session)), agent, control)
}

#[test]
fn superseded_binding_cannot_consume_successor_control_due_now() {
    let at = Instant::now();
    let (mut predecessor, _, mut control) = setup(at);
    control
        .connect_shared(GEN + 1, NonZeroU64::MIN, BUDGET, NonZeroU64::new(1), NOW)
        .unwrap();
    control.request_ownership(GEN + 1, NOW).unwrap();

    predecessor.offer_control(&mut control, at, NOW).unwrap();
    assert_eq!(predecessor.control_deadline(&control), None);

    let message = control
        .poll(NOW)
        .unwrap()
        .expect("successor control stayed due");
    assert_eq!(message.generation, GEN + 1);
}

fn reconcile(bindings: &Bindings, agent: &Agent, control: &mut ResourceControl) -> BindingChange {
    let [change]: [BindingChange; 1] = agent
        .reconcile_lite(
            control,
            GEN,
            "room",
            "alice",
            bindings.session().profiles.table(),
            NOW,
        )
        .unwrap()
        .try_into()
        .unwrap();
    change
}

fn replace_topics(agent: &mut Agent, revision: u64, topics: TopicRegistrations) {
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision,
            connected: true,
            topics,
            ..Default::default()
        }))
        .unwrap();
}

fn instance(primary: u32) -> LiteRtpInstance {
    LiteRtpInstance {
        require_descriptor: false,
        mid: "bytes".into(),
        primary,
        repair: Some(primary.checked_add(1).unwrap()),
        cname: "alice".into(),
    }
}

fn live(resource: u64, publication_id: &str) -> ControlResult {
    ControlResult {
        resource,
        revision: 1,
        version: 1,
        outcome: Some(Outcome::Live(ControlLive {
            publication_id: publication_id.into(),
            binding_id: 77,
            track: Some(wire::Track {
                publication_id: publication_id.into(),
                room_id: "room".into(),
                participant_id: if publication_id == "pub_bob" {
                    "bob"
                } else {
                    "alice"
                }
                .into(),
                track_id: "bytes".into(),
                kind: Some(wire::track::Kind::Data(wire::DataTrack::topic(
                    wire::DataDelivery::Ordered,
                ))),
            }),
            activity: None,
        })),
    }
}

fn observe(
    bindings: &mut Bindings,
    control: &mut ResourceControl,
    result: &ControlResult,
    now: Instant,
) -> bool {
    let encoded = datagram::encode_resource_observation(
        &pulsebeam_proto::state::ResourceObservation {
            generation: bindings.session().resource_generation.get(),
            result: Some(result.clone()),
        },
        BUDGET,
    )
    .unwrap();
    let Some(Update::Resource(result)) = control.receive(GEN, &encoded, NOW) else {
        return false;
    };
    bindings.observe_result(GEN, &result, now).unwrap()
}

#[test]
fn local_install_is_paused_until_live_and_late_completion_cannot_revive_retired_slot() {
    let at = Instant::now();
    let (mut bindings, mut agent, mut control) = setup(at);
    let topic = TopicRegistrations {
        publishers: vec![TopicPublisher {
            topic: "bytes".into(),
            mode: DataDelivery::Reliable,
        }],
        subscribers: Vec::new(),
    };
    replace_topics(&mut agent, 2, topic.clone());
    let change = reconcile(&bindings, &agent, &mut control);
    let BindingChange::Prepare(target) = &change else {
        panic!("expected preparation");
    };
    let id = target.resource();
    bindings.apply(change.clone()).unwrap();
    assert!(matches!(
        bindings.prepare(GEN - 1, id, instance(401), 0),
        Err(Error::Generation)
    ));
    assert!(!bindings.session().rtc.rtp_ssrc_reserved(401));
    assert!(control.poll(NOW).unwrap().is_none());
    assert!(matches!(
        bindings.prepare_allocated(target, "alice", Forwarding::Whole, || Some(0)),
        Err(Error::Ssrc)
    ));
    let mut invalid = instance(401);
    invalid.require_descriptor = true;
    assert!(bindings.prepare(GEN, id, invalid, 0).is_err());
    assert!(!bindings.session().rtc.rtp_ssrc_reserved(401));
    let mut entropy = [0, 10, 11, 12, 13, 401, 401, 402, 123 << 16].into_iter();
    let prepared = bindings
        .prepare_allocated(target, "alice", Forwarding::Whole, || entropy.next())
        .unwrap();
    let mid = format!("{id:x}");
    let rtp = bindings
        .session()
        .rtc
        .rtp_configuration()
        .unwrap()
        .outbound
        .into_iter()
        .find(|b| b.mid == mid)
        .unwrap();
    assert!(!rtp.encodings[0].active);
    assert!(bindings.live_target(target.target()).is_none());
    assert!(bindings.live(id).is_none());
    let scope =
        MediaScope::new(NonZeroU128::new((u128::from(GEN) << 64) | u128::from(id)).unwrap());
    let mut sender = message::Sender::default();
    sender
        .enqueue(vec![1], NOW, Duration::from_secs(1))
        .unwrap();
    assert_eq!(
        bindings.sender(scope).submit_message(at, NOW, &mut sender),
        Err(WriteError::InvalidState)
    );
    assert!(control.poll(NOW).unwrap().is_none());
    let (preparation, actual) = prepared.into_parts();
    assert_eq!(actual.primary, 401);
    assert_eq!(actual.repair, Some(402));
    control
        .binding_prepared(&preparation, actual.clone(), NOW)
        .unwrap();
    let result = live(id, "pub_bytes");
    assert!(!observe(&mut bindings, &mut control, &result, at));
    let cold = control.poll(NOW).unwrap().unwrap();
    assert_eq!(
        datagram::decode_resource_request(&cold.payload, BUDGET)
            .unwrap()
            .attachment,
        Some(pulsebeam_proto::state::resource_request::Attachment::Lite(
            actual.clone()
        ))
    );
    assert!(matches!(
        bindings.observe_result(GEN - 1, &result, at),
        Err(Error::Generation)
    ));
    assert!(bindings.live(id).is_none());
    assert!(observe(&mut bindings, &mut control, &result, at));
    let (admitted_id, live) = bindings.live_target(preparation.target()).unwrap();
    assert_eq!(admitted_id, id);
    assert_eq!(live.preparation.profile_id(), 4);
    assert_eq!(live.instance, &actual);
    assert_eq!(live.rtp.codec.payload_type, PT);
    assert_eq!(live.rtp.codec.repair_payload_type, Some(PT + 1));
    assert_eq!(live.rtp.extensions[0].id, 3);
    assert_eq!(scope, live.scope);
    assert!(bindings.authorizes(scope));
    let budget = bindings.sender(scope).payload_budget(&[]).unwrap();
    assert_eq!(budget, 1046);
    let over = RtpPayload {
        timestamp: 87,
        marker: true,
        payload: vec![1; budget + 1].into(),
        extensions: Vec::new(),
    };
    let refused = bindings.sender(scope).submit(at, over.clone()).unwrap_err();
    assert_eq!(refused.reason, WriteError::RtpTooLarge);
    assert_eq!(refused.packet, over);
    assert_eq!(bindings.sender(scope).payload_budget(&[]), Some(budget));
    for inner in [
        Event::KeyframeRequested {
            ssrc: actual.primary,
        },
        Event::ScopedKeyframeRequested {
            scope,
            feedback: pulsebeam_rtc::PictureFeedback::Pli,
        },
        Event::ScopedKeyframeRequested {
            scope,
            feedback: pulsebeam_rtc::PictureFeedback::Fir,
        },
        Event::ScopedKeyframeRequested {
            scope,
            feedback: pulsebeam_rtc::PictureFeedback::Both,
        },
    ] {
        assert!(
            bindings
                .feedback(&pump::Event {
                    generation: GEN,
                    inner
                })
                .is_none()
        );
    }
    assert_eq!(
        bindings.request_refresh(scope),
        Err(WriteError::InvalidState)
    );
    assert!(matches!(
        bindings.apply(BindingChange::Retire {
            generation: GEN - 1,
            resource: id
        }),
        Err(Error::Generation)
    ));
    assert!(bindings.authorizes(scope));

    replace_topics(&mut agent, 3, TopicRegistrations::default());
    bindings
        .apply(reconcile(&bindings, &agent, &mut control))
        .unwrap();
    assert!(!bindings.authorizes(scope));
    assert_eq!(
        bindings.sender(scope).submit_message(at, NOW, &mut sender),
        Err(WriteError::InvalidState)
    );
    assert_eq!(sender.deadline(), Some(Duration::from_secs(1)));
    assert!(
        !bindings
            .session()
            .rtc
            .rtp_configuration()
            .unwrap()
            .outbound
            .iter()
            .any(|b| b.mid == mid)
    );
    assert!(bindings.live_target(preparation.target()).is_none());
    assert!(!bindings.observe_result(GEN, &result, at).unwrap());
    assert!(matches!(bindings.apply(change), Err(Error::Preparation)));
    assert!(matches!(
        bindings.prepare(GEN, id, instance(501), 0),
        Err(Error::Preparation)
    ));

    replace_topics(&mut agent, 4, topic);
    assert!(
        agent
            .reconcile_lite(
                &mut control,
                GEN,
                "room",
                "alice",
                bindings.session().profiles.table(),
                NOW
            )
            .unwrap()
            .is_empty()
    );
    assert!(control.poll(NOW).unwrap().is_some());
    let cutoff = ControlResult {
        resource: id,
        revision: 2,
        version: 2,
        outcome: Some(Outcome::Retired(
            pulsebeam_proto::state::control_result::Retired {},
        )),
    };
    assert!(!observe(&mut bindings, &mut control, &cutoff, at)); // install already fenced locally
    let next = reconcile(&bindings, &agent, &mut control);
    let BindingChange::Prepare(new) = &next else {
        panic!("expected new lifetime");
    };
    let replacement = new.resource();
    assert!(replacement > id);
    bindings.apply(next).unwrap();
    assert!(matches!(
        bindings.prepare(GEN, replacement, actual, 0),
        Err(Error::Collision)
    ));
    assert!(!bindings.observe_result(GEN, &result, at).unwrap());
    assert!(!bindings.authorizes(scope));
    assert!(bindings.live(replacement).is_none());
    replace_topics(&mut agent, 5, TopicRegistrations::default());
    bindings
        .apply(reconcile(&bindings, &agent, &mut control))
        .unwrap();
    assert!(matches!(
        bindings.prepare(GEN, replacement, instance(501), 0),
        Err(Error::Preparation)
    ));
    assert!(!bindings.session().rtc.rtp_ssrc_reserved(501));
}

#[test]
fn resource_gone_fences_pending_input_and_partial_assembly() {
    let at = Instant::now();
    let (mut bindings, mut agent, mut control) = setup(at);
    replace_topics(
        &mut agent,
        2,
        TopicRegistrations {
            publishers: Vec::new(),
            subscribers: vec![TopicSubscriber {
                room: "room".into(),
                participant_id: "bob".into(),
                topic: "bytes".into(),
                mode: DataDelivery::Reliable,
            }],
        },
    );
    assert!(
        agent
            .reconcile_lite(
                &mut control,
                GEN,
                "room",
                "alice",
                bindings.session().profiles.table(),
                NOW
            )
            .unwrap()
            .is_empty()
    );
    let request = datagram::decode_source_lookup_request(
        &control.poll(NOW).unwrap().unwrap().payload,
        BUDGET,
    )
    .unwrap();
    let answer = datagram::encode_source_lookup_result(
        &wire::ControlSourceLookupResult {
            request: request.request,
            grant_revision: request.grant_revision,
            outcome: Some(wire::control_source_lookup_result::Outcome::Track(
                wire::Track {
                    room_id: "room".into(),
                    publication_id: "pub_bob".into(),
                    participant_id: "bob".into(),
                    track_id: "bytes".into(),
                    kind: Some(wire::track::Kind::Data(wire::DataTrack::topic(
                        wire::DataDelivery::Ordered,
                    ))),
                },
            )),
        },
        BUDGET,
    )
    .unwrap();
    assert!(matches!(
        control.receive(GEN, &answer, NOW),
        Some(Update::Source)
    ));
    let change = reconcile(&bindings, &agent, &mut control);
    let BindingChange::Prepare(target) = &change else {
        panic!("expected subscription");
    };
    let resource = target.resource();
    bindings.apply(change).unwrap();
    let actual = instance(601);
    let prepared = bindings.prepare(GEN, resource, actual.clone(), 0).unwrap();

    // At this boundary Event is already a normalized primary from RTC. The
    // protected UDP and RTX paths are exercised by the ByteRecord RTC fixture.
    let mut source = message::Sender::default();
    source
        .enqueue(vec![1; 300], NOW, Duration::from_secs(2))
        .unwrap();
    let packet = source.try_send(NOW, 108, Err).unwrap_err();
    assert!(!packet.marker);
    let event = |generation, arrival| pump::Event {
        generation,
        inner: Event::Rtp {
            mid: actual.mid.as_str().into(),
            rid: None,
            packet: RtpPacket {
                position: 0,
                arrival,
                header: RtpHeader {
                    ssrc: actual.primary,
                    payload_type: PT,
                    sequence: 0,
                    timestamp: packet.timestamp,
                    marker: false,
                },
                payload: packet.payload.to_vec().into(),
                extensions: vec![RtpExtension {
                    uri: pulsebeam_core::dd::WEBRTC_URI.into(),
                    value: packet.descriptor.clone().into(),
                }],
            },
        },
    };
    let early = event(GEN, at);
    assert!(bindings.primary(&early).is_none());
    let (target, actual) = prepared.into_parts();
    control
        .binding_prepared(&target, actual.clone(), NOW)
        .unwrap();
    control.poll(NOW).unwrap().unwrap();
    let mut result = live(resource, "pub_bob");
    let Some(Outcome::Live(binding)) = result.outcome.clone() else {
        panic!("live byte receiver")
    };
    let waiting = |version| ControlResult {
        resource,
        revision: 1,
        version,
        outcome: Some(Outcome::Waiting(binding.clone())),
    };
    let mut foreign = binding.clone();
    foreign.track.as_mut().unwrap().participant_id = "mallory".into();
    assert!(!observe(
        &mut bindings,
        &mut control,
        &ControlResult {
            outcome: Some(Outcome::Waiting(foreign)),
            ..waiting(90)
        },
        at
    ));
    assert!(observe(&mut bindings, &mut control, &waiting(1), at));
    assert!(bindings.live(resource).is_none());
    assert!(
        bindings
            .session()
            .rtc
            .rtp_receive_binding(actual.primary)
            .is_some()
    );
    result.version = 2;
    let at = at + Duration::from_millis(10);
    assert!(observe(&mut bindings, &mut control, &result, at));
    assert!(bindings.primary(&early).is_none());
    let stale = event(GEN - 1, at);
    let event = event(GEN, at);
    assert!(bindings.primary(&stale).is_none());
    let primary = bindings.primary(&event).unwrap();
    assert_eq!(primary.resource, resource);
    let scope = primary.scope;
    for bad in 0..4 {
        let mut packet = primary.packet.clone();
        let mut mid = actual.mid.as_str();
        let mut rid = None;
        match bad {
            0 => mid = "wrong",
            1 => rid = Some("rid".into()),
            2 => packet.header.ssrc = actual.repair.unwrap(),
            _ => packet.header.payload_type = PT + 1,
        }
        assert!(
            bindings
                .primary(&pump::Event {
                    generation: GEN,
                    inner: Event::Rtp {
                        mid: mid.into(),
                        rid,
                        packet
                    }
                })
                .is_none()
        );
    }
    let mut receiver = message::Receiver::new(
        message::ByteStream::from_payload_budget(actual.primary, PT, 108).unwrap(),
        bindings
            .live(resource)
            .unwrap()
            .preparation
            .receive_mode()
            .unwrap(),
        jitter::Limits::default(),
        Duration::from_secs(1),
    );
    receiver
        .push_primary(
            NOW,
            NOW,
            primary.packet.position,
            primary.packet.header,
            &primary.packet.payload,
            primary.descriptor().unwrap(),
        )
        .unwrap();
    let header = primary.packet.header;
    let sender_report = |arrival| pump::Event {
        generation: GEN,
        inner: Event::SenderReport(SenderReport {
            arrival,
            ssrc: header.ssrc,
            ntp_seconds: 1,
            ntp_fraction: 0,
            rtp_timestamp: header.timestamp,
        }),
    };
    let report = sender_report(at);
    assert!(
        matches!(bindings.feedback(&report), Some(Feedback::Sender(scope, _)) if scope == primary.scope)
    );
    assert!(bindings.primary(&stale).is_none());
    assert!(
        matches!(receiver.poll(NOW).unwrap(),message::Step::Progress(assembly) if assembly.record.is_none())
    );
    assert_eq!(receiver.deadline(), Some(Duration::from_secs(1)));

    assert!(observe(&mut bindings, &mut control, &waiting(3), at));
    assert!(!bindings.authorizes(scope));
    assert!(bindings.primary(&event).is_none());
    assert!(bindings.feedback(&report).is_none());
    assert!(!observe(&mut bindings, &mut control, &result, at));
    assert!(bindings.live(resource).is_none());
    assert!(
        bindings
            .session()
            .rtc
            .rtp_receive_binding(actual.primary)
            .is_some()
    );
    result.version = 4;
    let at = at + Duration::from_millis(1);
    assert!(observe(&mut bindings, &mut control, &result, at));
    assert!(!observe(&mut bindings, &mut control, &waiting(3), at));
    assert!(bindings.primary(&event).is_none());
    assert_eq!(bindings.live(resource).unwrap().scope, scope);
    assert!(bindings.feedback(&report).is_none());
    let report = sender_report(at);
    assert!(
        matches!(bindings.feedback(&report), Some(Feedback::Sender(current, _)) if current == scope)
    );
    let denied = wire::Failure {
        code: wire::FailureCode::PermissionDenied.into(),
        ..Default::default()
    };
    let refused = ControlResult {
        version: 5,
        outcome: Some(Outcome::Failure(denied.clone())),
        ..result
    };
    assert!(!observe(&mut bindings, &mut control, &refused, at));
    assert!(bindings.authorizes(scope));
    let gone = ControlResult {
        version: 6,
        outcome: Some(Outcome::Gone(denied)),
        ..refused
    };
    assert!(observe(&mut bindings, &mut control, &gone, at));
    assert!(bindings.session().rtc.rtp_receive_binding(601).is_none());
    assert!(bindings.live(resource).is_none());
    assert!(bindings.primary(&event).is_none());
    assert!(bindings.feedback(&report).is_none());
    assert!(!bindings.authorizes(scope));
    bindings
        .apply(reconcile(&bindings, &agent, &mut control))
        .unwrap();
}
