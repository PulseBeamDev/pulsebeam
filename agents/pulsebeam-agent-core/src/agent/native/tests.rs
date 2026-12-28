use std::{num::NonZeroU64, time::Duration};

use pulsebeam_proto::{
    native::{CCFB, ExtensionForm, RtpProfile},
    state::datagram,
};

use super::*;
use crate::{
    AgentCommand, AgentConfig, AudioSubscription, DesiredState, PublicationIntent, ResourceCommand,
    ResourceResult, RtpSource, TopicSubscriber, TrackSpec,
};
use pulsebeam_proto::state::control_intent::Action;

const ROOM: &str = "room";
const NOW: Duration = Duration::ZERO;
const BUDGET: usize = datagram::MAX_CONTROL_BYTES;

fn codec() -> wire::CodecFormat {
    wire::CodecFormat::from(wire::codec_format::Codec::Opus(
        wire::OpusParameters::default(),
    ))
}

fn profiles() -> ProfileTable {
    let profile = |id, direction, payload_type, format| RtpProfile {
        id,
        direction,
        format,
        payload_type,
        rtx_payload_type: None,
        header_extensions: vec![wire::RtpHeaderExtensionParameters {
            uri: "urn:ietf:params:rtp-hdrext:sdes:mid".into(),
            id: 3,
        }],
        extension_form: ExtensionForm::OneByte,
        rtcp_mode: wire::RtcpMode::ReducedSize,
        feedback: vec![CCFB.into()],
    };
    let bytes = || PayloadFormat::Opaque {
        clock_rate: Default::default(),
    };
    ProfileTable::new(vec![
        profile(1, Direction::ClientToEdge, 120, bytes()),
        profile(2, Direction::EdgeToClient, 122, bytes()),
        profile(
            3,
            Direction::EdgeToClient,
            111,
            PayloadFormat::Media { codec: codec() },
        ),
        profile(
            4,
            Direction::ClientToEdge,
            111,
            PayloadFormat::Media { codec: codec() },
        ),
    ])
    .unwrap()
}

fn agent() -> Agent {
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
    agent.command(AgentCommand::Join(ROOM.into())).unwrap();
    agent
}

fn control(generation: u64) -> ResourceControl {
    let mut control = ResourceControl::default();
    control
        .connect_shared(
            generation,
            NonZeroU64::new(generation).unwrap(),
            BUDGET,
            NonZeroU64::new(1),
            NOW,
        )
        .unwrap();
    control
}

#[test]
fn owned_byte_publication_uses_current_directional_profile_and_fresh_owner() {
    let mut agent = agent();
    let declare = || ResourceCommand::DeclareDataPublication {
        spec: TrackSpec::Data {
            track_id: "dict".into(),
            delivery: DataDelivery::Reliable,
        },
    };
    let ResourceResult::Owned { owner } = agent.resource(declare()).unwrap() else {
        panic!("expected data publication")
    };
    let profiles = profiles();
    let mut control = control(1);
    let [BindingChange::Prepare(target)]: [BindingChange; 1] = agent
        .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
        .unwrap()
        .try_into()
        .unwrap()
    else {
        panic!("expected cold preparation")
    };
    assert_eq!(target.direction(), Direction::ClientToEdge);
    assert_eq!(target.profile_id(), 1);
    assert!(control.poll(NOW).unwrap().is_none());
    let instance = wire::NativeRtpInstance {
        require_descriptor: false,
        mid: "data".into(),
        primary: 10,
        repair: None,
        cname: "sdk".into(),
    };
    control
        .binding_prepared(&target, instance.clone(), NOW)
        .unwrap();
    let offered = control.poll(NOW).unwrap().unwrap();
    let cold = datagram::decode_resource_request(&offered.payload, BUDGET).unwrap();
    assert_eq!(
        cold.attachment,
        Some(wire::resource_request::Attachment::Native(instance.clone()))
    );
    let Some(Action::Publication(publish)) = cold.intent.and_then(|intent| intent.action) else {
        panic!("expected publication")
    };
    assert_eq!(publish.name, "dict");
    assert_eq!(
        publish.opaque.unwrap().topic_delivery,
        Some(wire::DataDelivery::Ordered.into())
    );
    assert!(publish.binding_id.is_none());

    agent.resource(ResourceCommand::Release { owner }).unwrap();
    agent.resource(declare()).unwrap();
    let [
        BindingChange::Retire {
            generation: 1,
            resource,
        },
    ]: [BindingChange; 1] = agent
        .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
        .unwrap()
        .try_into()
        .unwrap()
    else {
        panic!("replacement must wait for the exact cutoff")
    };
    assert_eq!(resource, target.resource());
    assert!(control.binding_prepared(&target, instance, NOW).is_err());
    let retire = control.poll(NOW).unwrap().unwrap();
    let retire = datagram::decode_resource_request(&retire.payload, BUDGET)
        .unwrap()
        .intent
        .unwrap();
    assert_eq!((retire.resource, retire.revision), (resource, 2));
    assert!(matches!(retire.action, Some(Action::Retire(_))));
    assert!(
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap()
            .is_empty()
    );
    let confirmed = datagram::encode_resource_observation(
        &wire::ResourceObservation {
            generation: 1,
            result: Some(wire::ControlResult {
                resource,
                revision: retire.revision,
                version: 1,
                outcome: Some(wire::control_result::Outcome::Retired(
                    wire::control_result::Retired {},
                )),
            }),
        },
        BUDGET,
    )
    .unwrap();
    assert!(control.receive(1, &confirmed, NOW).is_some());
    let [BindingChange::Prepare(replacement)]: [BindingChange; 1] = agent
        .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
        .unwrap()
        .try_into()
        .unwrap()
    else {
        panic!("replacement must prepare after cutoff")
    };
    assert_eq!(target.target(), replacement.target());
    assert_ne!(resource, replacement.resource());
    control
        .connect_shared(
            2,
            NonZeroU64::new(2).unwrap(),
            BUDGET,
            NonZeroU64::new(1),
            NOW,
        )
        .unwrap();
    let [BindingChange::Prepare(reconnected)]: [BindingChange; 1] = agent
        .reconcile_native(&mut control, 2, ROOM, "me", &profiles, NOW)
        .unwrap()
        .try_into()
        .unwrap()
    else {
        panic!("reconnect must prepare fresh physical work")
    };
    assert_ne!(reconnected.resource(), replacement.resource());
    assert_eq!(reconnected.generation(), 2);
    assert!(
        agent
            .native_targets("predecessor", "me", &profiles, &control)
            .targets
            .is_empty()
    );
}

#[test]
fn unsupported_opaque_change_keeps_the_exact_binding_and_allows_a_sibling() {
    let mut agent = agent();
    let profiles = profiles();
    let mut control = control(1);
    let mut request = DesiredState {
        revision: 2,
        connected: true,
        opaque_publications: vec![crate::OpaquePublication {
            label: "signal".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut reconcile = |desired| {
        agent
            .command(AgentCommand::replace_desired(desired))
            .unwrap();
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap()
    };
    let initial = reconcile(request.clone());
    let [BindingChange::Prepare(first)] = initial.as_slice() else {
        panic!("expected a cold publication")
    };
    request.revision += 1;
    request.opaque_publications[0].requirements.capture_time = true;
    request.opaque_publications.push(crate::OpaquePublication {
        label: "Signal".into(),
        ..Default::default()
    });
    let changed = reconcile(request.clone());
    assert!(
        matches!(changed.as_slice(), [BindingChange::Prepare(other), BindingChange::Unsupported(key)]
            if key == first.target() && other.resource() != first.resource() && other.profile_id() == first.profile_id())
    );
    request.revision += 1;
    request.opaque_publications[0].requirements.capture_time = false;
    assert!(reconcile(request).is_empty());
    control
        .binding_prepared(
            first,
            wire::NativeRtpInstance {
                primary: 42,
                mid: "raw".into(),
                cname: "me".into(),
                ..Default::default()
            },
            NOW,
        )
        .unwrap();
    let packet = control.poll(NOW).unwrap().unwrap();
    let declare = datagram::decode_resource_request(&packet.payload, BUDGET)
        .unwrap()
        .intent
        .unwrap();
    assert!(
        matches!(declare.action, Some(Action::Publication(value)) if value.opaque == Some(wire::OpaqueOptions::default()))
    );
}

#[test]
fn stereo_opus_source_uses_a_negotiated_receive_profile_and_prefers_exact() {
    let mut agent = agent();
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            audio: AudioSubscription {
                pinned: vec!["pub_voice".into()],
                ..Default::default()
            },
            rtp_sources: vec![RtpSource::new(
                "pub_voice".into(),
                ROOM.into(),
                wire::CodecFormat::stereo_opus(),
            )],
            ..Default::default()
        }))
        .unwrap();
    let control = control(1);
    let selected = |profiles| {
        let table = ProfileTable::new(profiles).unwrap();
        agent
            .native_targets(ROOM, "me", &table, &control)
            .targets
            .iter()
            .map(NativeTarget::profile_id)
            .collect::<Vec<_>>()
    };
    let table = profiles();
    let mut stock = table.get(3, Direction::EdgeToClient).unwrap().clone();
    assert!(selected(vec![stock.clone()]).is_empty());
    stock.format = PayloadFormat::Media {
        codec: wire::CodecFormat::stock_opus(),
    };
    let mut exact = table.get(4, Direction::ClientToEdge).unwrap().clone();
    exact.format = PayloadFormat::Media {
        codec: wire::CodecFormat::stereo_opus(),
    };
    assert_eq!(selected(vec![stock.clone(), exact.clone()]), [3]);
    exact.direction = Direction::EdgeToClient;
    exact.payload_type = 112;
    assert_eq!(selected(vec![stock, exact]), [4]);
}

#[test]
fn raw_video_resolves_only_an_unambiguous_send_format() {
    let mut agent = agent();
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            publications: vec![PublicationIntent {
                slot: "camera".into(),
                kind: MediaKind::Video,
                track_id: "video".into(),
                active: true,
            }],
            ..Default::default()
        }))
        .unwrap();
    let control = control(1);
    let table = profiles();
    let mut send = table.get(4, Direction::ClientToEdge).unwrap().clone();
    let mut receive = table.get(3, Direction::EdgeToClient).unwrap().clone();
    receive.format = PayloadFormat::Media {
        codec: wire::CodecFormat::stock_h264(),
    };
    for mime in ["video/vp8", "video/vp9", "video/av1"] {
        send.format = PayloadFormat::Media {
            codec: wire::CodecFormat::stock(mime).unwrap(),
        };
        let agreed = ProfileTable::new(vec![receive.clone(), send.clone()]).unwrap();
        let targets = agent.native_targets(ROOM, "me", &agreed, &control).targets;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].profile_id(), send.id);
    }
    receive.direction = Direction::ClientToEdge;
    receive.payload_type = 112;
    let ambiguous = ProfileTable::new(vec![receive, send]).unwrap();
    assert!(
        agent
            .native_targets(ROOM, "me", &ambiguous, &control)
            .targets
            .is_empty()
    );
}

#[test]
fn settings_wait_for_exact_live_binding_and_revocation_fences_it() {
    let profiles = profiles();
    let mut agent = agent();
    let mut control = control(1);
    let desire = |revision, active| {
        AgentCommand::replace_desired(DesiredState {
            revision,
            connected: true,
            publications: vec![PublicationIntent {
                slot: "mic".into(),
                kind: MediaKind::Audio,
                track_id: "voice".into(),
                active,
            }],
            ..Default::default()
        })
    };
    agent.command(desire(2, true)).unwrap();
    let [BindingChange::Prepare(preparation)]: [BindingChange; 1] = agent
        .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
        .unwrap()
        .try_into()
        .unwrap()
    else {
        panic!("expected cold preparation")
    };
    let resource = preparation.resource();
    control
        .binding_prepared(
            &preparation,
            wire::NativeRtpInstance {
                require_descriptor: false,
                mid: "mic".into(),
                primary: 10,
                repair: None,
                cname: "sdk".into(),
            },
            NOW,
        )
        .unwrap();
    control.poll(NOW).unwrap().unwrap();
    agent.command(desire(3, false)).unwrap();
    assert!(
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap()
            .is_empty()
    );
    assert!(control.poll(NOW).unwrap().is_none());
    let answer = |revision, version, outcome| {
        datagram::encode_resource_observation(
            &wire::ResourceObservation {
                generation: 1,
                result: Some(wire::ControlResult {
                    resource,
                    revision,
                    version,
                    outcome: Some(outcome),
                }),
            },
            BUDGET,
        )
        .unwrap()
    };
    let live = answer(
        1,
        1,
        wire::control_result::Outcome::Live(wire::ControlLive {
            publication_id: "pub_voice".into(),
            binding_id: 17,
            ..Default::default()
        }),
    );
    assert!(control.receive(1, &live, NOW).is_some());
    assert!(
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap()
            .is_empty()
    );
    let warm =
        datagram::decode_resource_request(&control.poll(NOW).unwrap().unwrap().payload, BUDGET)
            .unwrap()
            .intent
            .unwrap();
    assert_eq!((warm.resource, warm.revision), (resource, 2));
    let Some(Action::Publication(publish)) = warm.action else {
        panic!("expected warm publication")
    };
    assert_eq!(publish.binding_id, Some(17));
    assert_eq!(publish.settings.unwrap().enabled, Some(false));
    let denied = wire::Failure {
        code: wire::FailureCode::PermissionDenied.into(),
        diagnostic: String::new(),
    };
    use wire::control_result::Outcome;
    let refused = answer(2, 2, Outcome::Failure(denied.clone()));
    assert!(control.receive(1, &refused, NOW).is_some());
    assert!(
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap()
            .is_empty()
    );
    let gone = answer(2, 3, Outcome::Gone(denied));
    assert!(control.receive(1, &gone, NOW).is_some());
    assert_eq!(
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap(),
        vec![BindingChange::Retire {
            generation: 1,
            resource
        }]
    );
    assert!(
        agent
            .reconcile_native(&mut control, 1, ROOM, "me", &profiles, NOW)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn named_byte_and_pinned_media_use_exact_source_under_catalog_scope() {
    let profiles = profiles();
    let mut agent = agent();
    let mut control = control(1);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            audio: AudioSubscription {
                pinned: vec!["pub_voice".into()],
                ..Default::default()
            },
            rtp_sources: vec![RtpSource::new("pub_voice".into(), ROOM.into(), codec())],
            opaque_subscriptions: vec![crate::OpaqueSubscription {
                source: crate::TrackSelector {
                    room: ROOM.into(),
                    participant_id: "writer".into(),
                    track_id: "dict".into(),
                },
                decode_target: Some(1),
            }],
            topics: crate::TopicRegistrations {
                publishers: Vec::new(),
                subscribers: vec![TopicSubscriber {
                    room: ROOM.into(),
                    participant_id: "writer".into(),
                    topic: "dict".into(),
                    mode: DataDelivery::Unreliable,
                }],
            },
            ..Default::default()
        }))
        .unwrap();
    control
        .reconcile_lookups(agent.native_lookups(), NOW)
        .unwrap();
    let [voice]: [NativeTarget; 1] = agent
        .native_targets(ROOM, "me", &profiles, &control)
        .targets
        .try_into()
        .unwrap();
    assert_eq!(voice.profile_id(), 3);
    assert_eq!(voice.direction(), Direction::EdgeToClient);
    control.open_catalog(ROOM, NOW).unwrap();
    // Lose the whole catalog. A known pin and a literal lookup do not wait on it.
    datagram::decode_catalog_request(&control.poll(NOW).unwrap().unwrap().payload, BUDGET).unwrap();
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
                    publication_id: "pub_dict".into(),
                    participant_id: "writer".into(),
                    room_id: ROOM.into(),
                    track_id: "dict".into(),
                    kind: Some(Kind::Data(wire::DataTrack::topic(
                        wire::DataDelivery::Lossy,
                    ))),
                },
            )),
        },
        BUDGET,
    )
    .unwrap();
    assert!(matches!(
        control.receive(1, &answer, NOW),
        Some(crate::resource_control::Update::Source)
    ));
    let [_, subscribed]: [NativeTarget; 2] = agent
        .native_targets(ROOM, "me", &profiles, &control)
        .targets
        .try_into()
        .unwrap();
    let Some(Action::Subscription(subscribe)) = subscribed.intent(8, 2, Some(8)).action else {
        panic!("expected subscription")
    };
    assert_eq!(subscribe.profile_id, 2);
    assert_eq!(subscribe.publication_id, "pub_dict");
    assert_eq!(subscribe.binding_id, Some(8));
    assert_eq!(subscribed.receive_mode, Some(DataDelivery::Unreliable));
    control.authorize_session(1, None, None, NOW).unwrap();
    assert_eq!(
        agent
            .native_targets(ROOM, "me", &profiles, &control)
            .targets,
        vec![voice.clone()]
    );
    control
        .authorize_session(1, NonZeroU64::new(2), None, NOW)
        .unwrap();
    assert!(control.receive(1, &answer, NOW).is_none());
    assert_eq!(
        agent
            .native_targets(ROOM, "me", &profiles, &control)
            .targets,
        vec![voice.clone()]
    );

    control
        .connect_shared(
            2,
            NonZeroU64::new(2).unwrap(),
            BUDGET,
            NonZeroU64::new(1),
            NOW,
        )
        .unwrap();
    control
        .reconcile_lookups(agent.native_lookups(), NOW)
        .unwrap();
    assert!(control.receive(1, &answer, NOW).is_none());
    assert_eq!(
        agent
            .native_targets(ROOM, "me", &profiles, &control)
            .targets,
        vec![voice]
    );
}
