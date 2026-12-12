use super::*;

use std::time::Duration;

use pulsebeam_agent_core::{
    Agent, AgentCommand, AgentConfig, DesiredState, TopicMode, TopicPublisher, TopicRegistrations,
    TopicSubscriber,
    resource_control::{ResourceControl, Update},
    rtp_data::{ByteStream, Sender},
};
use pulsebeam_core::rtp_wire::RtpHeader;
use pulsebeam_proto::{
    native_lite::{
        AssociationRole, Bootstrap, ByteRecordCapability, CCFB, ControlBinding,
        DirectionCapabilities, DirectionalCapabilities, ProfileTable, RtpProfile, UdpAssociation,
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
            header_extensions: vec![MID_EXTENSION.into()],
            rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            ..Default::default()
        },
        extension_forms: vec![ExtensionForm::OneByte],
        byte_record: Some(ByteRecordCapability {
            clock_rate: 90_000,
            feedback: vec![CCFB.into(), "nack".into()],
            rtx_supported: true,
        }),
    };
    let profile = |id, direction| RtpProfile {
        id,
        direction,
        format: PayloadFormat::ByteRecord { clock_rate: 90_000 },
        payload_type: PT,
        rtx_payload_type: Some(PT + 1),
        header_extensions: vec![wire::RtpHeaderExtensionParameters {
            id: 3,
            uri: MID_EXTENSION.into(),
        }],
        extension_form: ExtensionForm::OneByte,
        rtcp_mode: wire::RtcpMode::ReducedSize,
        feedback: capability.byte_record.as_ref().unwrap().feedback.clone(),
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
                    payload_type: 114,
                    repair_payload_type: 115,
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
        .command(AgentCommand::ReplaceDesired(DesiredState {
            revision,
            connected: true,
            topics,
            ..Default::default()
        }))
        .unwrap();
}

fn instance(primary: u32) -> LiteRtpInstance {
    LiteRtpInstance {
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
            ..Default::default()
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
    let expires = at + Duration::from_secs(1);
    let (mut bindings, mut agent, mut control) = setup(at);
    let topic = TopicRegistrations {
        publishers: vec![TopicPublisher {
            topic: "bytes".into(),
            mode: TopicMode::Ordered,
        }],
        subscribers: Vec::new(),
    };
    let config = Some(AdapterConfig::ByteSender(byte_record::SendConfig {
        first_sequence: 123,
        max_udp_bytes: 1_200,
    }));
    replace_topics(&mut agent, 2, topic.clone());
    let change = reconcile(&bindings, &agent, &mut control);
    let BindingChange::Prepare(target) = &change else {
        panic!("expected preparation");
    };
    let id = target.resource();
    bindings.apply(change.clone()).unwrap();
    assert!(matches!(
        bindings.prepare(GEN - 1, id, instance(401), at, 0, config),
        Err(Error::Generation)
    ));
    assert!(!bindings.session().rtc.rtp_ssrc_reserved(401));
    assert!(control.poll(NOW).unwrap().is_none());
    assert!(matches!(
        bindings.prepare_allocated(target, "alice", || Some(0), at, config),
        Err(Error::Ssrc)
    ));
    let mut entropy = [0, 10, 11, 12, 13, 401, 401, 402].into_iter();
    let prepared = bindings
        .prepare_allocated(target, "alice", || entropy.next(), at, config)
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
    assert!(matches!(
        bindings.enqueue_record(id, vec![1], at, expires),
        Err(Error::NotLive)
    ));
    assert!(matches!(
        bindings.poll_record_send(id, at),
        Err(Error::NotLive)
    ));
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
    let scope = live.scope;
    assert!(bindings.authorizes(scope));
    bindings.enqueue_record(id, vec![2], at, expires).unwrap();
    assert_eq!(bindings.record_deadline(id), Some(expires));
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
    assert_eq!(bindings.record_deadline(id), None);
    assert!(matches!(
        bindings.poll_record_send(id, at),
        Err(Error::NotLive)
    ));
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
        bindings.prepare(GEN, id, instance(501), at, 0, config),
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
        bindings.prepare(GEN, replacement, actual, at, 0, config),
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
        bindings.prepare(GEN, replacement, instance(501), at, 0, config),
        Err(Error::Preparation)
    ));
    assert!(!bindings.session().rtc.rtp_ssrc_reserved(501));
}

#[test]
fn receiver_drops_pending_input_and_discards_partial_assembly_on_resource_gone() {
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
                mode: TopicMode::Ordered,
            }],
        },
    );
    control.open_catalog("room", NOW).unwrap();
    let request =
        datagram::decode_catalog_request(&control.poll(NOW).unwrap().unwrap().payload, BUDGET)
            .unwrap();
    let catalog = datagram::encode_catalog_result(
        &wire::ControlCatalogResult {
            query: request.query,
            request: request.request,
            outcome: Some(wire::control_catalog_result::Outcome::Page(
                wire::ControlCatalogPage {
                    room: "room".into(),
                    view_revision: 1,
                    records: vec![wire::ControlCatalogRecord {
                        value: Some(wire::control_catalog_record::Value::Track(wire::Track {
                            room_id: "room".into(),
                            publication_id: "pub_bob".into(),
                            participant_id: "bob".into(),
                            track_id: "bytes".into(),
                            kind: Some(wire::track::Kind::Data(wire::DataTrack {
                                delivery: wire::DataDelivery::Ordered.into(),
                                byte_record: true,
                                ..Default::default()
                            })),
                        })),
                    }],
                    progress: Some(wire::control_catalog_page::Progress::Complete(
                        wire::control_catalog_page::Complete {},
                    )),
                },
            )),
        },
        BUDGET,
    )
    .unwrap();
    assert!(control.receive(GEN, &catalog, NOW).is_some());
    let change = reconcile(&bindings, &agent, &mut control);
    let BindingChange::Prepare(target) = &change else {
        panic!("expected subscription");
    };
    let resource = target.resource();
    bindings.apply(change).unwrap();
    let actual = instance(601);
    let prepared = bindings
        .prepare(
            GEN,
            resource,
            actual.clone(),
            at,
            0,
            Some(AdapterConfig::ByteReceiver(byte_record::ReceiveConfig {
                mode: TopicMode::Ordered,
                reorder_delay: Duration::from_millis(50),
                reorder_distance: 16,
                buffered_packets: 16,
                buffered_bytes: 4_096,
                assembly_lifetime: Duration::from_secs(1),
            })),
        )
        .unwrap();

    // At this boundary Event is already a normalized primary from RTC. The
    // protected UDP and RTX paths are exercised by the ByteRecord RTC fixture.
    let mut source = Sender::new(ByteStream::new(actual.primary, PT, 120).unwrap(), 0);
    source
        .enqueue(vec![1; 300], NOW, Duration::from_secs(2))
        .unwrap();
    let packet = source.next_payload(NOW).unwrap();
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
                extensions: Vec::new(),
            },
        },
    };
    let early = event(GEN, at);
    assert_eq!(bindings.push_record_event(at, &early).unwrap(), None);
    assert_eq!(bindings.record_deadline(resource), None);
    let (target, actual) = prepared.into_parts();
    control.binding_prepared(&target, actual, NOW).unwrap();
    control.poll(NOW).unwrap().unwrap();
    let result = live(resource, "pub_bob");
    let at = at + Duration::from_millis(10);
    assert!(observe(&mut bindings, &mut control, &result, at));
    assert_eq!(bindings.push_record_event(at, &early).unwrap(), None);
    let stale = event(GEN - 1, at);
    let event = event(GEN, at);
    assert_eq!(bindings.push_record_event(at, &stale).unwrap(), None);
    assert_eq!(
        bindings.push_record_event(at, &event).unwrap(),
        Some(resource)
    );
    let primary = bindings.primary(&event).unwrap();
    let report = pump::Event {
        generation: GEN,
        inner: Event::SenderReport(SenderReport {
            arrival: at,
            ssrc: primary.packet.header.ssrc,
            ntp_seconds: 1,
            ntp_fraction: 0,
            rtp_timestamp: primary.packet.header.timestamp,
        }),
    };
    assert!(
        matches!(bindings.feedback(&report), Some(Feedback::Sender(scope, _)) if scope == primary.scope)
    );
    assert!(bindings.primary(&stale).is_none());
    assert!(matches!(
        bindings.poll_record_receive(resource, at).unwrap(),
        byte_record::ReceiveStep::Packet(assembly) if assembly.record.is_none()
    ));
    assert_eq!(
        bindings.record_deadline(resource),
        Some(at + Duration::from_secs(1))
    );

    let denied = wire::Failure {
        code: wire::FailureCode::PermissionDenied.into(),
        ..Default::default()
    };
    let refused = ControlResult {
        version: 2,
        outcome: Some(Outcome::Failure(denied.clone())),
        ..result
    };
    assert!(!observe(&mut bindings, &mut control, &refused, at));
    assert!(bindings.record_deadline(resource).is_some());
    let gone = ControlResult {
        version: 3,
        outcome: Some(Outcome::Gone(denied)),
        ..refused
    };
    assert!(observe(&mut bindings, &mut control, &gone, at));
    assert!(bindings.session().rtc.rtp_receive_binding(601).is_none());
    assert!(bindings.live(resource).is_none());
    assert!(bindings.primary(&event).is_none());
    assert!(bindings.feedback(&report).is_none());
    assert_eq!(bindings.push_record_event(at, &event).unwrap(), None);
    assert_eq!(bindings.record_deadline(resource), None);
    assert!(matches!(
        bindings.poll_record_receive(resource, at),
        Err(Error::NotLive)
    ));
    bindings
        .apply(reconcile(&bindings, &agent, &mut control))
        .unwrap();
}
