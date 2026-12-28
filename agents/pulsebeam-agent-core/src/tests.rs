use alloc::{
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::time::Duration;

use crate::*;

pub(crate) mod control;
mod data_send;
mod reconciliation;
mod room_intent;
pub(crate) mod webrtc_connection;
pub(crate) mod webrtc_media;

const PARTICIPANT_URI: &str = "https://sfu.test/an%20opaque/path?value=%2Fexact";
const VIDEO_INTENT_LOG_PREFIX: &str = "desired video subscriptions changed";

#[allow(clippy::disallowed_types)] // The process-global test logger serializes capture across tests.
mod test_log_capture {
    use std::sync::{Mutex, MutexGuard, Once, OnceLock};

    use super::*;

    struct TestLogger;

    static TEST_LOGGER: TestLogger = TestLogger;
    static TEST_LOGGER_INIT: Once = Once::new();
    static TEST_LOG_RECORDS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static TEST_LOG_TEST_LOCK: Mutex<()> = Mutex::new(());

    impl log::Log for TestLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target().starts_with("pulsebeam_agent_core")
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                TEST_LOG_RECORDS
                    .get_or_init(|| Mutex::new(Vec::new()))
                    .lock()
                    .unwrap()
                    .push(record.args().to_string());
            }
        }

        fn flush(&self) {}
    }

    pub(super) fn serial() -> MutexGuard<'static, ()> {
        TEST_LOG_TEST_LOCK.lock().unwrap()
    }

    pub(super) fn take_video_intent_logs() -> Vec<String> {
        TEST_LOGGER_INIT.call_once(|| {
            log::set_logger(&TEST_LOGGER).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
        });
        TEST_LOG_RECORDS
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap()
            .drain(..)
            .filter(|record| record.starts_with(VIDEO_INTENT_LOG_PREFIX))
            .collect()
    }
}

use test_log_capture::{serial as serialize_log_test, take_video_intent_logs};

fn config() -> AgentConfig {
    AgentConfig {
        endpoint: "https://sfu.test/".to_string(),
        token: "private-token".to_string(),
        retry: RetryPolicy::default(),
        log_level: LogLevel::default(),
    }
}

fn decode_data_payload(bytes: &[u8]) -> (pulsebeam_core::packet::RtpPacket<'_>, u16, bool, &[u8]) {
    let packet = pulsebeam_core::packet::RtpPacket::parse(bytes).unwrap();
    let ext = packet
        .extensions()
        .unwrap()
        .find(|ext| ext.id() == pulsebeam_proto::data_endpoint::SCTP_DD_ID)
        .unwrap();
    let dd = pulsebeam_core::dd::read_mandatory(ext.value()).unwrap();
    assert_eq!(dd.end_of_frame, packet.marker());
    let payload = packet.payload();
    (packet, dd.frame_number, dd.start_of_frame, payload)
}

pub(crate) fn browser_packet(
    (ssrc, pt): (u32, u8),
    sequence: u16,
    record: u64,
    offset: u16,
    marker: bool,
    bytes: &[u8],
) -> Vec<u8> {
    let wire = pulsebeam_core::rtp_wire::PrimaryRtp::new(ssrc, pt, 1058)
        .unwrap()
        .with_metadata(1, 2)
        .unwrap();
    let mut writer = pulsebeam_core::dd::DependencyDescriptorWriter::new();
    let mut raw = [0; 16];
    let frame = u16::try_from(record).unwrap();
    writer
        .write(&crate::message::descriptor(frame, true, false), &mut raw)
        .unwrap();
    let len = writer
        .write(
            &crate::message::descriptor(frame, offset == 0, marker),
            &mut raw,
        )
        .unwrap();
    let mut packet = Vec::with_capacity(1058);
    assert!(wire.write(
        pulsebeam_core::rtp_wire::ChannelPacket {
            sequence,
            marker,
            payload: bytes,
            descriptor: Some(&raw[..len]),
            ..Default::default()
        },
        &mut packet
    ));
    packet
}

pub(crate) fn browser_scope(channel: ChannelId) -> (u32, u8) {
    (u32::try_from(channel.get()).unwrap(), 110)
}

#[test]
fn log_level_applies_per_agent_verbosity() {
    assert!(LogLevel::Error.allows(log::Level::Error));
    assert!(!LogLevel::Error.allows(log::Level::Warn));
    assert!(LogLevel::Debug.allows(log::Level::Debug));
    assert!(!LogLevel::Debug.allows(log::Level::Trace));
    assert!(!LogLevel::Off.allows(log::Level::Error));
}

#[test]
fn configuration_and_http_debug_keep_credentials_and_proofs_private() {
    let debug = format!("{:?}", config());

    assert!(debug.contains("[REDACTED]"));
    assert!(!debug.contains("private-token"));
    let headers = vec![
        HttpHeader {
            name: "Authorization".into(),
            value: "Bearer private-token".into(),
        },
        HttpHeader {
            name: "Set-Cookie".into(),
            value: "opaque-cookie-secret".into(),
        },
    ];
    let body = br#"{"owner":"opaque-owner-secret","poison":"private-token"}"#.to_vec();
    let request = HttpRequest {
        method: HttpMethod::Post,
        uri: "https://example.test/api/v1/native".into(),
        headers: headers.clone(),
        body: body.clone(),
    };
    let response = HttpResponse {
        effective_uri: None,
        status: 200,
        headers,
        body: body.clone(),
    };
    for debug in [format!("{request:?}"), format!("{response:?}")] {
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("Set-Cookie"));
        assert!(!debug.contains("opaque-cookie-secret"));
        assert!(!debug.contains("private-token"));
        assert!(!debug.contains("opaque-owner-secret"));
        assert!(!debug.contains(&format!("{body:?}")));
    }
    assert_eq!(request.body, body);
    assert_eq!(response.body, body);
}

#[test]
fn desired_video_intent_logs_only_accepted_semantic_changes() {
    let _log_test_lock = serialize_log_test();
    let mut debug_config = config();
    debug_config.log_level = LogLevel::Debug;
    let mut agent = Agent::new(debug_config).unwrap();
    let initial = desired(1);

    let _ = take_video_intent_logs();
    agent
        .command(AgentCommand::replace_desired(initial.clone()))
        .unwrap();
    assert_eq!(
        take_video_intent_logs(),
        vec!["desired video subscriptions changed revision=1 previous_count=0 current_count=1"]
    );

    let mut unrelated_change = initial;
    unrelated_change.revision = 2;
    unrelated_change.audio.pinned.clear();
    agent
        .command(AgentCommand::replace_desired(unrelated_change.clone()))
        .unwrap();
    assert!(take_video_intent_logs().is_empty());

    let mut changed_video = unrelated_change.clone();
    changed_video.revision = 3;
    changed_video.video[0].publication_id = "replacement-video-track".to_string();
    changed_video.video[0].height = 1080;
    agent
        .command(AgentCommand::replace_desired(changed_video.clone()))
        .unwrap();
    assert_eq!(
        take_video_intent_logs(),
        vec!["desired video subscriptions changed revision=3 previous_count=1 current_count=1"]
    );

    let mut conflicting = changed_video.clone();
    conflicting.video[0].min_fps = 30;
    assert_eq!(
        agent.command(AgentCommand::replace_desired(conflicting)),
        Err(AgentError::ConflictingDesiredRevision(3))
    );
    let mut stale = changed_video;
    stale.revision = 2;
    assert!(matches!(
        agent.command(AgentCommand::replace_desired(stale)),
        Err(AgentError::StaleDesiredRevision { .. })
    ));
    assert!(take_video_intent_logs().is_empty());
}

#[test]
fn desired_video_intent_logs_do_not_follow_signaling_resends_or_reconnects() {
    let _log_test_lock = serialize_log_test();
    let mut debug_config = config();
    debug_config.log_level = LogLevel::Debug;
    let mut agent = Agent::new(debug_config).unwrap();
    let mut initial = desired(1);
    initial
        .topics
        .publishers
        .push(publisher("state", DataDelivery::Latest));
    let _ = take_video_intent_logs();
    let cid = channel(12);
    let (generation, operation) = begin_connect(&mut agent, initial, cid);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: control::response(),
        }))
        .unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::ApplyAnswer { .. })
    ));
    let control = control::Control {
        generation,
        channel: cid,
    };
    webrtc_connection::activate(&mut agent, generation, cid);
    let Effect::Rtc(RtcEffect::RetireMedia {
        operation, mids, ..
    }) = next_without_data_timer(&mut agent)
    else {
        panic!("unprepared local publication retirement")
    };
    assert_eq!(mids, ["lv0"]);
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation,
            slots: Vec::new(),
            outcome: crate::client_sdp::ApplyOutcome::NotApplied,
            preparation: Err(crate::client_sdp::Error::Observation),
        }))
        .unwrap();
    control.authorize(&mut agent, 1);
    let _ = control.prepare_channel(&mut agent);
    let (send, request) = control.pending(&mut agent);
    assert_eq!(take_video_intent_logs().len(), 1);
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::SendFailed {
            operation: send,
            generation,
            channel: cid,
            message: "full".to_string(),
        }))
        .unwrap();
    let (timer, after) = next_data_wake(&mut agent);
    agent
        .handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), after)
        .unwrap();
    use pulsebeam_proto::state::datagram::Request;
    let (Request::Resource(original), Request::Resource(retry)) =
        (request, control.next(&mut agent))
    else {
        panic!("expected resource retry")
    };
    assert_eq!(original, retry);
    assert!(take_video_intent_logs().is_empty());
    agent
        .handle(HostEvent::Rtc(RtcEvent::Disconnected { generation }))
        .unwrap();
    let reconnect = next_without_data_timer(&mut agent);
    assert!(
        matches!(&reconnect, Effect::Rtc(RtcEffect::CreateOffer { .. })),
        "{reconnect:?}"
    );
    assert!(take_video_intent_logs().is_empty());
}

fn desired(revision: u64) -> DesiredState {
    DesiredState {
        revision,
        connected: true,
        publications: vec![PublicationIntent {
            slot: "v0".to_string(),
            kind: MediaKind::Video,
            track_id: "camera".to_string(),
            active: true,
        }],
        video: vec![VideoSubscription {
            decode_target: None,
            slot: 0,
            publication_id: "video-track".to_string(),
            selector: None,
            height: 720,
            min_height: 180,
            min_fps: 15,
            priority: 100,
        }],
        audio: AudioSubscription {
            pinned: vec!["audio-track".to_string()],
            selected: Vec::new(),
        },
        ..Default::default()
    }
}

fn channel(value: u64) -> ChannelId {
    ChannelId::new(value).unwrap()
}

fn offer() -> String {
    [
        "v=0",
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
        "a=mid:data-channel",
        "m=video 9 UDP/TLS/RTP/SAVPF 102",
        "a=mid:lv0",
        "a=sendonly",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111",
        "a=mid:ra0",
        "a=recvonly",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111",
        "a=mid:la0",
        "a=sendonly",
        "m=video 9 UDP/TLS/RTP/SAVPF 102",
        "a=mid:rv0",
        "a=recvonly",
    ]
    .join("\r\n")
}

fn resources(channel: ChannelId) -> OfferResources {
    OfferResources {
        reserved_mids: Vec::new(),
        slots: negotiated_slot_bindings(
            &offer(),
            [
                (MediaSlot::LocalVideo("v0".to_string()), "lv0".to_string()),
                (MediaSlot::LocalAudio("a0".to_string()), "la0".to_string()),
                (MediaSlot::RemoteVideo(0), "rv0".to_string()),
                (MediaSlot::RemoteAudio(0), "ra0".to_string()),
            ],
        )
        .unwrap(),
        signaling_channel: channel,
        data_channels: vec![],
    }
}

#[test]
fn negotiated_coordinates_follow_sdp_sections_including_data() {
    assert_eq!(
        resources(channel(1)).slots,
        vec![
            SlotBinding {
                slot: MediaSlot::LocalVideo("v0".into()),
                mid: "lv0".into(),
                media_index: 1,
                kind: MediaKind::Video,
                direction: MediaDirection::SendOnly,
            },
            SlotBinding {
                slot: MediaSlot::LocalAudio("a0".into()),
                mid: "la0".into(),
                media_index: 3,
                kind: MediaKind::Audio,
                direction: MediaDirection::SendOnly,
            },
            SlotBinding {
                slot: MediaSlot::RemoteVideo(0),
                mid: "rv0".into(),
                media_index: 4,
                kind: MediaKind::Video,
                direction: MediaDirection::ReceiveOnly,
            },
            SlotBinding {
                slot: MediaSlot::RemoteAudio(0),
                mid: "ra0".into(),
                media_index: 2,
                kind: MediaKind::Audio,
                direction: MediaDirection::ReceiveOnly,
            },
        ]
    );
}

fn publisher(topic: &str, mode: DataDelivery) -> TopicPublisher {
    TopicPublisher {
        topic: topic.to_string(),
        mode,
    }
}

fn subscriber(topic: &str, mode: DataDelivery) -> TopicSubscriber {
    TopicSubscriber {
        room: "room".into(),
        participant_id: "remote-app-user".into(),
        topic: topic.to_string(),
        mode,
    }
}

fn data_record_input(
    agent: &mut Agent,
    generation: Generation,
    channel: ChannelId,
    unit_seq: u64,
    bytes: &[u8],
) {
    let payload = browser_packet(
        browser_scope(channel),
        u16::try_from(unit_seq).unwrap(),
        unit_seq,
        0,
        true,
        bytes,
    );
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload,
        }))
        .unwrap();
}

fn receive_data_owner(agent: &mut Agent, subscriber: &TopicSubscriber) -> u64 {
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::ReceiveData {
            spec: TrackSpec::Data {
                track_id: subscriber.topic.clone(),
                delivery: subscriber.mode,
            },
            source: TrackSelector {
                room: subscriber.room.clone(),
                participant_id: subscriber.participant_id.clone(),
                track_id: subscriber.topic.clone(),
            },
        })
        .unwrap()
    else {
        panic!("data owner")
    };
    owner
}

fn assert_data_read(
    agent: &mut Agent,
    owner: u64,
    participant: &str,
    source: &str,
    sequence: u64,
    bytes: &[u8],
) {
    assert_eq!(
        agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
        ResourceResult::Event {
            event: Some(DataEvent::Message {
                participant_id: participant.into(),
                track_id: "state".into(),
                publication_id: source.into(),
                delivery: crate::ffi::DataDelivery::Unreliable,
                sequence,
                data: bytes.to_vec(),
            }),
        }
    );
}

pub(crate) fn next_data_wake(agent: &mut Agent) -> (TimerId, Duration) {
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
    wake.expect("missing data wake")
}

fn data_timer(effect: &Effect) -> bool {
    // The host uses one wake for message deadlines and resource rechecks.
    match effect {
        Effect::Timer(TimerEffect::Cancel { .. }) => true,
        Effect::Timer(TimerEffect::Schedule { after, .. }) => !after.is_zero(),
        _ => false,
    }
}

pub(crate) fn next_without_data_timer(agent: &mut Agent) -> Effect {
    loop {
        let effect = next_effect(agent);
        if !data_timer(&effect) {
            return effect;
        }
    }
}

pub(crate) fn assert_only_data_timers(agent: &mut Agent) {
    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(
            data_timer(&effect),
            "unexpected work after DATA cutoff: {effect:?}"
        );
    }
}

fn next_data_record(agent: &mut Agent) -> (OperationId, ChannelId, Vec<u8>) {
    match next_without_data_timer(agent) {
        Effect::DataChannel(DataChannelEffect::Send {
            operation,
            channel,
            binary: true,
            payload,
            ..
        }) => (operation, channel, payload),
        effect => panic!("data record: {effect:?}"),
    }
}

pub(crate) fn create_response(participant: &str, uri: &str) -> HttpResponse {
    HttpResponse {
        effective_uri: None,
        status: 201,
        headers: vec![HttpHeader {
            name: "location".to_string(),
            value: uri.to_string(),
        }],
        body: serde_json::to_vec(&serde_json::json!({
            "room_id": "room",
            "participant_id": participant,
            "connection_id": "conn_0065WZSB8G1XN31RDHP9883WVRC",
            "profile": "pulsebeam.media.v1",
            "rtp_capabilities": {},
            "resources": control::bootstrap(),
            "data_delivery": ["LATEST", "LOSSY", "ORDERED"],
            "answer": "answer",
        }))
        .unwrap(),
    }
}

fn update_response() -> HttpResponse {
    let mut response = control::response();
    response.headers[0].value = "/other-physical-session".into();
    let mut value: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    value["connection_id"] = "conn_00000000001R010000000000004".into();
    response.body = serde_json::to_vec(&value).unwrap();
    response
}

pub(crate) trait RunReconciliation {
    fn next_effect_after_turn(&mut self) -> Option<Effect>;
}

impl RunReconciliation for Agent {
    fn next_effect_after_turn(&mut self) -> Option<Effect> {
        loop {
            match self.next_effect()? {
                Effect::Timer(TimerEffect::Schedule { timer, after }) if after.is_zero() => {
                    self.handle(HostEvent::Timer(TimerEvent::Fired { timer }))
                        .unwrap();
                }
                effect => return Some(effect),
            }
        }
    }
}

#[track_caller]
fn next_effect(agent: &mut Agent) -> Effect {
    agent.next_effect_after_turn().expect("expected effect")
}

fn webrtc_request(agent: &mut Agent, generation: Generation) -> (OperationId, HttpRequest) {
    let effect = next_without_data_timer(agent);
    let Effect::Http(HttpEffect::Request {
        operation,
        generation: actual,
        request,
    }) = effect
    else {
        panic!("expected native request, got {effect:?}");
    };
    assert_eq!(actual, Some(generation));
    assert_eq!(request.uri, "https://sfu.test/api/v1/native/webrtc");
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(
        request
            .headers
            .iter()
            .filter(|header| header.name == "Idempotency-Key")
            .count(),
        1
    );
    (operation, request)
}

fn begin_connect(
    agent: &mut Agent,
    state: DesiredState,
    cid: ChannelId,
) -> (Generation, OperationId) {
    let (generation, operation, _) = begin_admission(agent, state, cid);
    (generation, operation)
}

fn begin_admission(
    agent: &mut Agent,
    state: DesiredState,
    cid: ChannelId,
) -> (Generation, OperationId, HttpRequest) {
    agent.command(AgentCommand::replace_desired(state)).unwrap();
    if agent.snapshot().desired_room.is_none() {
        agent.command(AgentCommand::Join("room".into())).unwrap();
    }
    let generation = match next_effect(agent) {
        Effect::Rtc(RtcEffect::CreateOffer {
            generation,
            data_channels,
        }) => {
            assert_eq!(data_channels.len(), 1);
            assert_eq!(data_channels[0].label, "v1/sys/resource");
            assert_eq!(data_channels[0].negotiated_id, Some(1));
            assert!(!data_channels[0].ordered);
            assert_eq!(
                data_channels[0].reliability,
                DataChannelReliability::MaxRetransmits(0)
            );
            generation
        }
        effect => panic!("expected CreateOffer, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: resources(cid),
        }))
        .unwrap();
    let (operation, request) = webrtc_request(agent, generation);
    assert_eq!(request.method, HttpMethod::Post);
    assert_eq!(request.uri, "https://sfu.test/api/v1/native/webrtc");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
        serde_json::json!({"profile": "pulsebeam.media.v1", "offer": offer(), "room": agent.snapshot().desired_room}),
    );
    assert!(request.headers.iter().any(|header| {
        header.name == "Authorization" && header.value == "Bearer private-token"
    }));
    (generation, operation, request)
}

fn activate_connection(
    agent: &mut Agent,
    generation: Generation,
    operation: OperationId,
    cid: ChannelId,
) {
    let applying = if agent.snapshot().connection == ConnectionState::Reconnecting {
        ConnectionState::Reconnecting
    } else {
        ConnectionState::ApplyingAnswer
    };
    let mut response = if agent.snapshot().connection_id.is_some() {
        update_response()
    } else {
        control::response()
    };
    if agent.snapshot().desired_room.is_none() {
        let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        body.as_object_mut().unwrap().remove("room_id");
        response.body = serde_json::to_vec(&body).unwrap();
    }
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response,
        }))
        .unwrap();
    assert_eq!(
        next_effect(agent),
        Effect::Rtc(RtcEffect::ApplyAnswer {
            generation,
            answer: "answer".to_string(),
            capabilities: BootstrapCapabilities {
                web_resources: control::bootstrap(),
                rtp: Default::default(),
                data_delivery: vec![
                    pulsebeam_proto::state::DataDelivery::Latest,
                    pulsebeam_proto::state::DataDelivery::Lossy,
                    pulsebeam_proto::state::DataDelivery::Ordered
                ],
            },
        })
    );
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected { generation }))
        .unwrap();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: cid,
        }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, applying);
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(Default::default()),
        }))
        .unwrap();
}

fn acknowledge_send(
    agent: &mut Agent,
    generation: Generation,
    cid: ChannelId,
    operation: OperationId,
) {
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Sent {
            operation,
            generation,
            channel: cid,
        }))
        .unwrap();
}

fn drain_notifications(agent: &mut Agent) -> Vec<Notification> {
    let mut notifications = Vec::new();
    while let Some(notification) = agent.next_notification() {
        notifications.push(notification);
    }
    notifications
}

#[test]
fn disconnected_credential_update_is_used_for_next_http_admission() {
    let mut agent = Agent::new(config()).unwrap();
    let replacement = "r".repeat(8192);
    agent
        .command(AgentCommand::RenewAuthorization(replacement.clone()))
        .unwrap();
    for invalid in ["bad\nheader".to_string(), "r".repeat(8193)] {
        assert_eq!(
            agent.command(AgentCommand::RenewAuthorization(invalid)),
            Err(AgentError::InvalidAuthorizationToken)
        );
    }
    agent
        .command(AgentCommand::replace_desired(desired(1)))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let generation = match next_effect(&mut agent) {
        Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
        effect => panic!("expected offer, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: resources(channel(9)),
        }))
        .unwrap();
    let (operation, request) = webrtc_request(&mut agent, generation);
    agent
        .command(AgentCommand::RenewAuthorization(
            "changed-during-create".into(),
        ))
        .unwrap();
    assert!(request.headers.iter().any(|header| {
        header.name == "Authorization" && header.value == format!("Bearer {replacement}")
    }));
    assert!(!format!("{request:?}").contains(&replacement));
    activate_connection(&mut agent, generation, operation, channel(9));
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(1));
    assert_eq!(agent.snapshot().credential_revision, 2);
}

#[test]
fn webrtc_resource_rejection_is_nonfatal_without_advancing_accepted_state() {
    use pulsebeam_proto::state;
    let (mut agent, control, accepted) = control::publisher(DataDelivery::Latest);
    let generation = control.generation;
    let before = agent.snapshot().clone();
    let desired = DesiredState {
        revision: 2,
        connected: true,
        topics: TopicRegistrations {
            publishers: vec![
                publisher("state", DataDelivery::Latest),
                publisher("unsupported", DataDelivery::Latest),
            ],
            subscribers: Vec::new(),
        },
        ..Default::default()
    };
    agent
        .command(AgentCommand::replace_desired(desired.clone()))
        .unwrap();
    let rejected = control.prepare_data(&mut agent);
    let refuse = |agent: &mut Agent, request: &state::ResourceRequest| {
        control.observe(
            agent,
            request,
            1,
            state::control_result::Outcome::Failure(state::Failure {
                code: state::FailureCode::Unsupported.into(),
                diagnostic: "unsupported resource settings".into(),
            }),
        );
    };
    let mut unrelated = rejected.clone();
    unrelated.intent.as_mut().unwrap().revision += 1;
    let awaiting = agent.snapshot().clone();
    refuse(&mut agent, &unrelated);
    assert_eq!(*agent.snapshot(), awaiting);
    assert_only_data_timers(&mut agent);
    refuse(&mut agent, &rejected);
    assert_eq!(
        agent.snapshot().accepted_intent_revision,
        before.accepted_intent_revision
    );
    assert_eq!(agent.snapshot().connection, before.connection);
    assert_eq!(agent.snapshot().generation, before.generation);
    assert!(agent.snapshot().terminal_failure.is_none());
    assert!(
        drain_notifications(&mut agent).contains(&Notification::ServerError(
            "unsupported resource settings".into()
        ))
    );
    // A refusal can be superseded. Only a retirement can release this channel.
    assert_only_data_timers(&mut agent);
    let refused = agent
        .snapshot()
        .topics
        .publishers
        .iter()
        .find(|publisher| publisher.registration.topic == "unsupported")
        .unwrap();
    assert_eq!(refused.publication_id, None);
    assert_eq!(refused.channel, None);
    refuse(&mut agent, &rejected);
    assert!(
        drain_notifications(&mut agent)
            .iter()
            .all(|notification| !matches!(notification, Notification::ServerError(_)))
    );
    agent
        .command(AgentCommand::replace_desired(desired))
        .unwrap();
    assert_only_data_timers(&mut agent);
    agent
        .send_data(
            TrackSpec::Data {
                track_id: "state".into(),
                delivery: DataDelivery::Latest,
            },
            b"still accepted".to_vec(),
        )
        .unwrap();
    let (operation, output, payload) = next_data_record(&mut agent);
    assert_eq!(output, control::data_channel(&accepted));
    assert_eq!(decode_data_payload(&payload).3, b"still accepted");
    acknowledge_send(&mut agent, generation, output, operation);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 3,
            connected: true,
            topics: TopicRegistrations {
                publishers: vec![publisher("state", DataDelivery::Latest)],
                ..Default::default()
            },
            ..Default::default()
        }))
        .unwrap();
    let retirement = control.retirement(&mut agent);
    assert_eq!(
        retirement.intent.as_ref().unwrap().resource,
        rejected.intent.as_ref().unwrap().resource
    );
    control.retire(&mut agent, &retirement);
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::CloseDataChannel {
            generation,
            channel: control::data_channel(&rejected)
        })
    );
}

#[test]
fn rejected_renewal_preserves_the_committed_credential_and_expiry() {
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    assert_only_data_timers(&mut agent);
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10_001));
    assert_eq!(agent.snapshot().credential_revision, 0);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    let command = AgentCommand::RenewAuthorization("new-secret".to_string());
    assert!(!format!("{command:?}").contains("new-secret"));
    agent.command(command).unwrap();
    assert_eq!(agent.snapshot().credential_revision, 1);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    let operation = match next_effect(&mut agent) {
        Effect::Http(HttpEffect::Request {
            operation, request, ..
        }) => {
            assert_eq!(request.method, HttpMethod::Patch);
            assert_eq!(request.uri, PARTICIPANT_URI);
            assert!(request.headers.iter().any(
                |header| header.name == "Authorization" && header.value == "Bearer new-secret"
            ));
            assert!(
                request
                    .headers
                    .iter()
                    .any(|header| header.name == "If-Match" && header.value == "\"auth-1\"")
            );
            assert!(!format!("{request:?}").contains("new-secret"));
            operation
        }
        effect => panic!("expected renewal PATCH, got {effect:?}"),
    };
    agent
        .command(AgentCommand::RenewAuthorization("second".to_string()))
        .unwrap();
    assert_eq!(agent.snapshot().credential_revision, 2);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 401,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10_001));
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert!(agent.snapshot().terminal_failure.is_none());
    agent
        .host_failed(Failure {
            class: FailureClass::Protocol,
            message: "host stopped".into(),
        })
        .unwrap();
    agent
        .command(AgentCommand::RenewAuthorization("future-admission".into()))
        .unwrap();
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            ..DesiredState::default()
        }))
        .unwrap();
    assert!(matches!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::Close { .. })
    ));
    let Effect::Http(HttpEffect::Request {
        operation: delete_operation,
        request: delete,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("delete request")
    };
    assert_eq!(delete.method, HttpMethod::Delete);
    assert_eq!(delete.uri, PARTICIPANT_URI);
    assert!(
        delete
            .headers
            .iter()
            .any(|header| header.name == "Authorization" && header.value == "Bearer private-token")
    );
    assert!(!format!("{delete:?}").contains("private-token"));
    assert_eq!(agent.snapshot().credential_revision, 3);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        1
    );
    assert_eq!(
        agent.snapshot().credential_outcome.as_ref().unwrap().status,
        CredentialStatus::Rejected
    );
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: delete_operation,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
        .unwrap();
    assert_eq!(agent.snapshot().credential_revision, 3);
    assert_eq!(agent.snapshot().accepted_credential_revision, None);
}

#[test]
fn accepted_renewal_commits_the_new_credential_only_on_authorization() {
    let (mut agent, control) = control::connected();
    assert_only_data_timers(&mut agent);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    agent
        .command(AgentCommand::RenewAuthorization("new-secret".to_string()))
        .unwrap();
    let Effect::Http(HttpEffect::Request {
        operation, request, ..
    }) = next_effect(&mut agent)
    else {
        panic!("renewal PATCH")
    };
    assert_eq!(request.method, HttpMethod::Patch);
    assert_eq!(request.uri, PARTICIPANT_URI);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![HttpHeader {
                    name: "ETag".into(),
                    value: "\"auth-2\"".into(),
                }],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10_001));
    assert_eq!(agent.snapshot().credential_revision, 1);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    agent
        .command(AgentCommand::RenewAuthorization("queued-newest".into()))
        .unwrap();
    control.authorize(&mut agent, 2);
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10_002));
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(1));
    assert_eq!(agent.snapshot().credential_revision, 2);
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        1
    );
    assert_eq!(
        agent.snapshot().credential_outcome.as_ref().unwrap().status,
        CredentialStatus::Accepted
    );
    agent
        .host_failed(Failure {
            class: FailureClass::Protocol,
            message: "host stopped".into(),
        })
        .unwrap();
    agent
        .command(AgentCommand::RenewAuthorization("future-admission".into()))
        .unwrap();
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            ..DesiredState::default()
        }))
        .unwrap();
    assert!(matches!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::Close { .. })
    ));
    let Effect::Http(HttpEffect::Request {
        request: delete, ..
    }) = next_effect(&mut agent)
    else {
        panic!("delete request")
    };
    assert_eq!(delete.method, HttpMethod::Delete);
    assert_eq!(delete.uri, PARTICIPANT_URI);
    assert!(
        delete
            .headers
            .iter()
            .any(|header| header.name == "Authorization" && header.value == "Bearer new-secret")
    );
    assert!(!format!("{delete:?}").contains("new-secret"));
}

#[test]
fn publishing_uses_only_accepted_local_publication_intent() {
    let mut agent = Agent::new(config()).unwrap();
    let video = MediaSlot::LocalVideo("v0".into());
    assert!(!agent.is_publishing(&video));
    let mut state = desired(1);
    agent
        .command(AgentCommand::replace_desired(state.clone()))
        .unwrap();
    assert!(agent.is_publishing(&video));
    assert!(!agent.is_publishing(&MediaSlot::LocalAudio("v0".into())));
    assert!(!agent.is_publishing(&MediaSlot::RemoteVideo(0)));
    state.revision = 2;
    state.publications[0].slot.clear();
    assert!(
        agent
            .command(AgentCommand::replace_desired(state.clone()))
            .is_err()
    );
    assert!(agent.is_publishing(&video));
    state.publications[0].slot = "v0".into();
    state.publications[0].active = false;
    agent
        .command(AgentCommand::replace_desired(state.clone()))
        .unwrap();
    assert!(!agent.is_publishing(&video));
    state.revision = 3;
    state.publications.clear();
    agent.command(AgentCommand::replace_desired(state)).unwrap();
    assert!(!agent.is_publishing(&video));
}

#[test]
fn publication_labels_can_change_after_desire_is_cleared() {
    let mut agent = Agent::new(config()).unwrap();
    let original = desired(1);
    agent
        .command(AgentCommand::replace_desired(original.clone()))
        .unwrap();
    let mut cleared = original.clone();
    cleared.revision = 2;
    cleared.publications.clear();
    agent
        .command(AgentCommand::replace_desired(cleared))
        .unwrap();

    let mut relabelled = original.clone();
    relabelled.revision = 3;
    relabelled.publications[0].track_id = "Different_camera".into();
    agent
        .command(AgentCommand::replace_desired(relabelled))
        .unwrap();
    assert_eq!(agent.snapshot().desired_revision, 3);
    assert!(agent.is_publishing(&MediaSlot::LocalVideo("v0".into())));

    let mut audio = original;
    audio.revision = 4;
    audio.publications = vec![PublicationIntent {
        slot: "a0".into(),
        kind: MediaKind::Audio,
        track_id: "camera".into(),
        active: true,
    }];
    agent.command(AgentCommand::replace_desired(audio)).unwrap();
    assert!(!agent.is_publishing(&MediaSlot::LocalVideo("v0".into())));
    assert!(agent.is_publishing(&MediaSlot::LocalAudio("a0".into())));
}

#[test]
fn construction_and_desired_state_validate_complete_external_input() {
    let mut invalid_endpoint = config();
    invalid_endpoint.endpoint = "https://".to_string();
    assert!(matches!(
        Agent::new(invalid_endpoint),
        Err(AgentError::InvalidConfiguration(ValidationError::Endpoint))
    ));

    let mut unconstrained = desired(1);
    unconstrained.publications[0].slot = "arbitrary-sender-coordinate".into();
    unconstrained.video[0].slot = u32::MAX;
    assert!(unconstrained.validate().is_ok());
    let mut same_coordinate_audio = unconstrained.publications[0].clone();
    same_coordinate_audio.kind = MediaKind::Audio;
    unconstrained.publications.push(same_coordinate_audio);
    assert!(unconstrained.validate().is_ok());

    let mut invalid_slot = desired(1);
    invalid_slot.publications[0].slot.clear();
    assert_eq!(
        invalid_slot.validate(),
        Err(ValidationError::Identifier {
            field: "publication slot"
        })
    );

    let mut protocol_header = config();
    protocol_header.token.clear();
    assert!(matches!(
        Agent::new(protocol_header),
        Err(AgentError::InvalidConfiguration(ValidationError::Token))
    ));

    let mut control_header = config();
    control_header.token = "invalid\u{1}".to_string();
    assert!(matches!(
        Agent::new(control_header),
        Err(AgentError::InvalidConfiguration(ValidationError::Token))
    ));

    let mut bounded = config();
    bounded.token = "t".repeat(8192);
    assert!(Agent::new(bounded.clone()).is_ok());
    bounded.token.push('t');
    assert!(matches!(
        Agent::new(bounded),
        Err(AgentError::InvalidConfiguration(ValidationError::Token))
    ));

    let mut injected_header = config();
    injected_header.token = "redacted".to_string();
    let mut agent = Agent::new(injected_header).unwrap();
    agent
        .command(AgentCommand::replace_desired(desired(1)))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let generation = match next_effect(&mut agent) {
        Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
        effect => panic!("expected offer, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: resources(channel(99)),
        }))
        .unwrap();
    let request = match next_effect(&mut agent) {
        Effect::Http(HttpEffect::Request { request, .. }) => request,
        effect => panic!("expected request, got {effect:?}"),
    };
    assert!(
        request
            .headers
            .iter()
            .any(|header| { header.name == "Authorization" && header.value == "Bearer redacted" })
    );

    let mut agent = Agent::new(config()).unwrap();
    let mut valid = desired(1);
    valid.video[0].min_height = 721;
    agent.command(AgentCommand::replace_desired(valid)).unwrap();
    assert_eq!(agent.snapshot().desired_revision, 1);

    let mut invalid = desired(2);
    invalid.audio.pinned = vec!["same".into(), "same".into()];
    assert_eq!(
        agent.command(AgentCommand::replace_desired(invalid)),
        Err(AgentError::InvalidConfiguration(
            ValidationError::Duplicate {
                field: "audio pin",
                value: "same".into()
            }
        ))
    );
}

#[test]
fn rtc_host_failure_closes_the_generation_and_uses_core_retry_policy() {
    let mut agent = Agent::new(config()).unwrap();
    agent
        .command(AgentCommand::replace_desired(desired(1)))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let generation = match next_effect(&mut agent) {
        Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
        effect => panic!("expected offer, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::Failed {
            generation,
            message: "createOffer rejected".to_string(),
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Timer(TimerEffect::Schedule { .. })
    ));
    assert!(matches!(
        agent.snapshot().connection,
        ConnectionState::RetryWaiting { attempt: 1, .. }
    ));
    assert!(drain_notifications(&mut agent).iter().any(|notification| {
        matches!(
            notification,
            Notification::Failure(Failure {
                class: FailureClass::Transient,
                message,
            }) if message == "candidate transport failed"
        )
    }));
}

#[test]
fn transient_retries_exhaust_configured_budget_with_a_ten_second_ceiling() {
    let mut config = config();
    config.retry.maximum_attempts = 24;
    config.retry.maximum_delay = Duration::from_secs(30);
    let mut agent = Agent::new(config).unwrap();
    agent
        .command(AgentCommand::replace_desired(desired(1)))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    for index in 0..24 {
        let generation = match next_effect(&mut agent) {
            Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
            effect => panic!("expected offer, got {effect:?}"),
        };
        agent
            .handle(HostEvent::Rtc(RtcEvent::Failed {
                generation,
                message: "temporary".to_string(),
            }))
            .unwrap();
        assert_eq!(
            next_effect(&mut agent),
            Effect::Rtc(RtcEffect::Close { generation })
        );
        if index == 23 {
            assert_eq!(
                agent.snapshot().terminal_failure.as_ref().unwrap().class,
                FailureClass::RetryExhausted
            );
            assert!(agent.next_effect().is_none());
            break;
        }
        let (timer, delay) = match next_effect(&mut agent) {
            Effect::Timer(TimerEffect::Schedule { timer, after }) => (timer, after),
            effect => panic!("expected retry timer, got {effect:?}"),
        };
        assert!(delay <= Duration::from_secs(10));
        assert!(delay > Duration::ZERO);
        assert!(agent.snapshot().terminal_failure.is_none());
        agent
            .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
            .unwrap();
    }
}

#[test]
fn desired_revisions_are_idempotent_and_offer_events_are_correlated() {
    let mut agent = Agent::new(config()).unwrap();
    let state = desired(1);
    let (generation, _) = begin_connect(&mut agent, state.clone(), channel(1));

    agent
        .command(AgentCommand::replace_desired(state.clone()))
        .unwrap();
    assert!(agent.next_effect_after_turn().is_none());

    let mut conflicting = state.clone();
    conflicting.audio.pinned.clear();
    assert_eq!(
        agent.command(AgentCommand::replace_desired(conflicting)),
        Err(AgentError::ConflictingDesiredRevision(1))
    );
    let mut stale = state;
    stale.revision = 0;
    assert!(matches!(
        agent.command(AgentCommand::replace_desired(stale)),
        Err(AgentError::StaleDesiredRevision { .. })
    ));

    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: "duplicate".to_string(),
            resources: resources(channel(1)),
        }))
        .unwrap();
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn malformed_offer_resources_are_rejected_without_consuming_the_attempt() {
    let mut agent = Agent::new(config()).unwrap();
    agent
        .command(AgentCommand::replace_desired(desired(1)))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let generation = match next_effect(&mut agent) {
        Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
        effect => panic!("expected offer, got {effect:?}"),
    };
    assert_eq!(
        agent.handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: vec![],
                signaling_channel: channel(3),
                data_channels: vec![],
            },
        })),
        Err(AgentError::InvalidOffer(
            "SDP RTP media section is missing a slot binding"
        ))
    );
    let mut extra = resources(channel(3));
    extra.data_channels.push(DataChannelBinding {
        label: pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_LABEL.into(),
        channel: channel(4),
    });
    assert_eq!(
        agent.handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: extra,
        })),
        Err(AgentError::InvalidOffer(
            "unexpected bootstrap data channel"
        ))
    );
    let mut partial = resources(channel(3));
    partial.slots.pop();
    assert_eq!(
        agent.handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: partial,
        })),
        Err(AgentError::InvalidOffer(
            "SDP RTP media section is missing a slot binding"
        ))
    );
    assert_eq!(agent.snapshot().connection, ConnectionState::CreatingOffer);
    assert!(agent.next_effect_after_turn().is_none());

    assert_eq!(
        agent.handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: " ".repeat(131_073),
            resources: resources(channel(3)),
        })),
        Err(AgentError::InvalidOffer("SDP offer is empty or too large"))
    );
    assert_eq!(agent.snapshot().connection, ConnectionState::CreatingOffer);
    assert!(agent.next_effect_after_turn().is_none());

    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer:
                "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:data-channel\r\n"
                    .into(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: vec![],
                signaling_channel: channel(3),
                data_channels: vec![],
            },
        }))
        .unwrap();
    let (operation, _) = webrtc_request(&mut agent, generation);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: create_response("p1", PARTICIPANT_URI),
        }))
        .unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::ApplyAnswer { .. })
    ));
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(client_sdp::Bindings::default()),
        }))
        .unwrap();
    for event in [
        HostEvent::Rtc(RtcEvent::Connected { generation }),
        HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: channel(3),
        }),
    ] {
        agent.handle(event).unwrap();
    }
    let mut allocations = Vec::new();
    while let Some(effect) = agent.next_effect_after_turn() {
        if let Effect::Rtc(RtcEffect::AllocateMedia {
            allocations: requested,
            ..
        }) = effect
        {
            allocations.extend(requested);
        }
    }
    assert_eq!(
        allocations,
        [client_sdp::Allocation {
            video_codec: None,
            slot: MediaSlot::LocalVideo("v0".into()),
            format: None,
        }]
    );
}

#[test]
fn malformed_negotiated_coordinates_are_rejected_transactionally() {
    let mut duplicate = resources(channel(3));
    duplicate.slots[1].media_index = duplicate.slots[0].media_index;
    let mut out_of_range = resources(channel(3));
    out_of_range.slots[0].media_index = 99;
    let mut wrong_kind = resources(channel(3));
    wrong_kind.slots[0].kind = MediaKind::Audio;
    let mut wrong_direction = resources(channel(3));
    wrong_direction.slots[0].direction = MediaDirection::ReceiveOnly;

    for malformed in [duplicate, out_of_range, wrong_kind, wrong_direction] {
        let mut agent = Agent::new(config()).unwrap();
        agent
            .command(AgentCommand::replace_desired(desired(1)))
            .unwrap();
        agent.command(AgentCommand::Join("room".into())).unwrap();
        let generation = match next_effect(&mut agent) {
            Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
            effect => panic!("expected offer, got {effect:?}"),
        };
        assert_eq!(
            agent.handle(HostEvent::Rtc(RtcEvent::OfferCreated {
                generation,
                offer: offer(),
                resources: malformed,
            })),
            Err(AgentError::InvalidOffer(
                "negotiated media coordinates do not match the SDP offer"
            ))
        );
        assert_eq!(agent.snapshot().connection, ConnectionState::CreatingOffer);
        assert!(agent.next_effect_after_turn().is_none());
    }
}

#[test]
fn unavailable_bootstrap_rtp_does_not_retry_or_reject_the_transport() {
    let mut agent = Agent::new(config()).unwrap();
    let cid = channel(9);
    let (generation, operation) = begin_connect(&mut agent, desired(1), cid);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: create_response("p1", PARTICIPANT_URI),
        }))
        .unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::ApplyAnswer { .. })
    ));
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Err(client_sdp::Error::Observation),
        }))
        .unwrap();
    assert!(agent.next_effect_after_turn().is_none());
    for event in [
        HostEvent::Rtc(RtcEvent::Connected { generation }),
        HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: cid,
        }),
    ] {
        agent.handle(event).unwrap();
    }
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert!(agent.snapshot().terminal_failure.is_none());
    assert!(
        matches!(next_without_data_timer(&mut agent), Effect::Rtc(RtcEffect::RetireMedia { generation: retired, mids, .. }) if retired == generation && mids == ["lv0"])
    );
    control::Control {
        generation,
        channel: cid,
    }
    .authorize(&mut agent, 1);
    assert_only_data_timers(&mut agent);
}

#[test]
fn rejected_bootstrap_is_terminal_and_late_completion_cannot_activate() {
    let mut agent = Agent::new(config()).unwrap();
    let cid = channel(9);
    let (generation, operation) = begin_connect(&mut agent, desired(1), cid);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: create_response("p1", PARTICIPANT_URI),
        }))
        .unwrap();
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::ApplyAnswer { .. })
    ));
    agent
        .handle(HostEvent::Rtc(RtcEvent::BootstrapRejected {
            generation,
            message: "unsupported applied bootstrap SDP".into(),
        }))
        .unwrap();
    let mut effects = Vec::new();
    while let Some(effect) = agent.next_effect_after_turn() {
        effects.push(effect);
    }
    assert!(effects.contains(&Effect::Rtc(RtcEffect::Close { generation })));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Timer(TimerEffect::Schedule { .. })))
    );
    let terminal = agent.snapshot().clone();
    for event in [
        HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(Default::default()),
        }),
        HostEvent::Rtc(RtcEvent::Connected { generation }),
        HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: cid,
        }),
    ] {
        agent.handle(event).unwrap();
    }
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert_eq!(
        agent.snapshot().terminal_failure.as_ref().unwrap().class,
        FailureClass::Protocol
    );
    assert_eq!(agent.snapshot(), &terminal);
    assert!(agent.snapshot().participant_id.is_none());
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn connection_waits_for_every_host_boundary_and_closes_both_resources() {
    let (mut agent, control) = control::joining(Default::default());
    let generation = control.generation;
    let cid = control.channel;
    assert_eq!(agent.snapshot().connection, ConnectionState::ApplyingAnswer);
    assert!(agent.snapshot().participant_id.is_none());
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(Default::default()),
        }))
        .unwrap();
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::WaitingForTransport
    );
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: cid,
        }))
        .unwrap();
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::WaitingForTransport
    );
    assert!(agent.snapshot().participant_id.is_none());
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected { generation }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert_eq!(agent.snapshot().participant_id.as_deref(), Some("p1"));
    assert_eq!(agent.snapshot().room_id.as_deref(), Some("room"));
    control.authorize(&mut agent, 1);
    assert_only_data_timers(&mut agent);

    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            ..DesiredState::default()
        }))
        .unwrap();
    finish_disconnect(&mut agent, generation);
}

fn finish_disconnect(agent: &mut Agent, generation: Generation) {
    assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
    assert_eq!(
        next_without_data_timer(agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    let delete = match next_effect(agent) {
        Effect::Http(HttpEffect::Request {
            operation,
            generation: None,
            request,
        }) => {
            assert_eq!(request.method, HttpMethod::Delete);
            assert_eq!(request.uri, PARTICIPANT_URI);
            assert_eq!(
                request.headers,
                vec![HttpHeader {
                    name: "Authorization".to_string(),
                    value: "Bearer private-token".to_string(),
                }]
            );
            operation
        }
        effect => panic!("expected delete, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: delete,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Disconnected);
    assert_eq!(agent.snapshot().generation, None);
    assert_eq!(agent.snapshot().room_id, None);
}

#[test]
fn transient_failure_schedules_a_bounded_retry_that_disconnect_cancels() {
    let mut agent = Agent::new(config()).unwrap();
    let (generation, operation) = begin_connect(&mut agent, desired(1), channel(2));
    agent
        .command(AgentCommand::RenewAuthorization("newest-secret".into()))
        .unwrap();
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation,
            message: "network down: Bearer private-token; newest-secret".to_string(),
        }))
        .unwrap();
    let outcome = agent.snapshot().credential_outcome.as_ref().unwrap();
    assert_eq!(outcome.revision, 0);
    assert_eq!(outcome.status, CredentialStatus::Uncertain);
    assert_eq!(
        outcome.error.as_ref().unwrap().class,
        FailureClass::Transient
    );
    assert_eq!(
        outcome.error.as_ref().unwrap().message,
        "native admission outcome is uncertain"
    );
    assert_eq!(agent.snapshot().credential_revision, 1);
    assert_eq!(agent.snapshot().accepted_credential_revision, None);
    let notifications = drain_notifications(&mut agent);
    let observed = format!("{:?} {:?}", agent.snapshot(), notifications);
    assert!(!observed.contains("private-token"));
    assert!(!observed.contains("newest-secret"));
    let before = agent.snapshot().clone();
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation,
            message: "late duplicate".into(),
        }))
        .unwrap();
    assert_eq!(agent.snapshot(), &before);
    let timer = match next_effect(&mut agent) {
        Effect::Timer(TimerEffect::Schedule { timer, after }) => {
            assert!((Duration::from_millis(250)..=Duration::from_millis(500)).contains(&after));
            assert_eq!(
                agent.snapshot().connection,
                ConnectionState::RetryWaiting { attempt: 1, after }
            );
            timer
        }
        effect => panic!("expected retry timer, got {effect:?}"),
    };

    let disconnected = DesiredState {
        revision: 2,
        ..DesiredState::default()
    };
    agent
        .command(AgentCommand::replace_desired(disconnected))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Timer(TimerEffect::Cancel { timer })
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Disconnected);
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    assert!(agent.next_effect_after_turn().is_none());

    let mut agent = Agent::new(config()).unwrap();
    let (generation, original, captured) = begin_admission(&mut agent, desired(1), channel(2));
    agent
        .command(AgentCommand::RenewAuthorization("newest-secret".into()))
        .unwrap();
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: original,
            message: "lost response".into(),
        }))
        .unwrap();
    let Effect::Timer(TimerEffect::Schedule { timer, .. }) = next_effect(&mut agent) else {
        panic!("retry timer");
    };
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    let (retried, replay) = webrtc_request(&mut agent, generation);
    assert_ne!(original, retried);
    assert_eq!(captured, replay);
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: original,
            response: create_response("p1", PARTICIPANT_URI),
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Http(HttpEffect::Cancel { operation: retried })
    );
    assert!(
        matches!(next_effect(&mut agent), Effect::Rtc(RtcEffect::ApplyAnswer { generation: actual, .. }) if actual == generation)
    );
    let accepted = agent.snapshot().clone();
    for operation in [retried, original] {
        agent
            .handle(HostEvent::Http(HttpEvent::Response {
                operation,
                response: create_response("p1", PARTICIPANT_URI),
            }))
            .unwrap();
        assert_eq!(agent.snapshot(), &accepted);
        assert!(
            agent.next_effect_after_turn().is_none(),
            "cached aliases must not delete the winning incarnation"
        );
    }
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: retried,
            response: HttpResponse {
                effective_uri: None,
                status: 409,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        agent.snapshot().terminal_failure.as_ref().unwrap().class,
        FailureClass::ParticipantSuperseded
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    assert!(
        matches!(next_effect(&mut agent), Effect::Http(HttpEffect::Request { request, .. }) if request.method == HttpMethod::Delete && request.uri == PARTICIPANT_URI)
    );
    assert!(agent.next_effect_after_turn().is_none());

    let mut agent = Agent::new(config()).unwrap();
    let (first, original) = begin_connect(
        &mut agent,
        DesiredState {
            revision: 1,
            connected: true,
            ..Default::default()
        },
        channel(2),
    );
    activate_connection(&mut agent, first, original, channel(2));
    control::Control {
        generation: first,
        channel: channel(2),
    }
    .authorize(&mut agent, 1);
    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(!matches!(effect, Effect::Http(_)));
    }
    agent.command(AgentCommand::Reconnect).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(&mut agent) else {
        panic!("replacement peer");
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: resources(channel(3)),
        }))
        .unwrap();
    let (replacement, request) = webrtc_request(&mut agent, generation);
    assert!(
        request
            .headers
            .iter()
            .any(|header| header.name == "Idempotency-Key")
    );
    let before = agent.snapshot().clone();
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: original,
            response: HttpResponse {
                effective_uri: None,
                status: 409,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        agent.snapshot(),
        &before,
        "an older attempt can be superseded by this Agent's newer claim"
    );
    assert!(agent.next_effect_after_turn().is_none());
    activate_connection(&mut agent, generation, replacement, channel(3));
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation: first })
    );
    assert_eq!(agent.snapshot().generation, Some(generation));
    expect_previous_delete(&mut agent);
    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(!matches!(effect, Effect::Http(_)));
    }
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: replacement,
            response: HttpResponse {
                effective_uri: None,
                status: 409,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        agent.snapshot().terminal_failure.as_ref().unwrap().class,
        FailureClass::ParticipantSuperseded
    );
    assert!(core::iter::from_fn(|| agent.next_effect_after_turn()).any(|effect| matches!(effect, Effect::Rtc(RtcEffect::Close { generation: actual }) if actual == generation)));
}

#[test]
fn transport_loss_fences_incumbent_signaling_during_replacement() {
    for ending in 0..3 {
        let (mut agent, control) = control::connected();
        let generation = control.generation;
        assert_only_data_timers(&mut agent);
        agent
            .command(AgentCommand::RenewAuthorization("uncommitted".into()))
            .unwrap();
        let Effect::Http(HttpEffect::Request {
            operation, request, ..
        }) = next_effect(&mut agent)
        else {
            panic!("PATCH")
        };
        assert_eq!(request.method, HttpMethod::Patch);
        control.ownership(&mut agent, 1, 2, None);
        assert_eq!(agent.snapshot().authorization_expires_at, Some(10_001));
        let event = match ending {
            0 => HostEvent::Rtc(RtcEvent::Disconnected { generation }),
            1 => HostEvent::Rtc(RtcEvent::Failed {
                generation,
                message: "transport failed".into(),
            }),
            _ => HostEvent::DataChannel(DataChannelEvent::Closed {
                generation,
                channel: control.channel,
                reset_complete: true,
            }),
        };
        agent.handle(event).unwrap();
        assert_eq!(
            next_without_data_timer(&mut agent),
            Effect::Http(HttpEffect::Cancel { operation })
        );
        let Effect::Rtc(RtcEffect::CreateOffer {
            generation: replacement,
            ..
        }) = next_without_data_timer(&mut agent)
        else {
            panic!("replacement")
        };
        assert_ne!(replacement, generation);
        let notifications = drain_notifications(&mut agent);
        assert_eq!(
            notifications
                .iter()
                .any(|notification| matches!(notification, Notification::Failure(_))),
            ending == 1
        );
        let before = agent.snapshot().clone();
        control.ownership(
            &mut agent,
            0,
            2,
            Some(pulsebeam_proto::state::CloseReason::ParticipantReplaced),
        );
        agent
            .handle(HostEvent::Http(HttpEvent::Response {
                operation,
                response: HttpResponse {
                    effective_uri: None,
                    status: 204,
                    headers: vec![HttpHeader {
                        name: "ETag".into(),
                        value: "\"auth-2\"".into(),
                    }],
                    body: vec![],
                },
            }))
            .unwrap();
        assert_eq!(agent.snapshot(), &before);
        assert!(agent.next_notification().is_none());
        assert_only_data_timers(&mut agent);
        agent
            .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
                generation: replacement,
                offer: webrtc_connection::OFFER.into(),
                resources: OfferResources {
                    reserved_mids: Vec::new(),
                    slots: vec![],
                    signaling_channel: channel(15),
                    data_channels: vec![],
                },
            }))
            .unwrap();
        let Effect::Http(HttpEffect::Request { request, .. }) = next_effect(&mut agent) else {
            panic!("POST")
        };
        assert_eq!(request.method, HttpMethod::Post);
        assert!(
            request.headers.iter().any(
                |header| header.name == "Authorization" && header.value == "Bearer uncommitted"
            )
        );
        assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
        assert!(agent.next_effect_after_turn().is_none());
    }
}

#[test]
fn reconnect_posts_a_new_resource_and_swaps_only_after_the_candidate_is_ready() {
    use pulsebeam_proto::state::{self, datagram::Request};
    let (mut agent, incumbent) = control::connected();
    let old_generation = incumbent.generation;
    let selector = agent
        .open_subscription_selector(SubscriptionSelector {
            participant_id: Some("remote".into()),
            kind: Some(SelectorTrackKind::Video),
            ..Default::default()
        })
        .unwrap();
    let restore_match = |agent: &mut Agent, control: &control::Control, track_id: &str| {
        let Request::Resource(request) = control.next(agent) else {
            panic!("selector declaration")
        };
        let intent = request.intent.as_ref().unwrap();
        let Some(state::control_intent::Action::Selector(declaration)) = &intent.action else {
            panic!("expected selector")
        };
        let shape = declaration.spec.as_ref().unwrap();
        assert_eq!(shape.participant_id.as_deref(), Some("remote"));
        assert_eq!(shape.kind, Some(state::TrackKind::Video as i32));
        assert_eq!(shape.track_id, None);
        control.observe(
            agent,
            &request,
            1,
            state::control_result::Outcome::Selector(Default::default()),
        );
        if control.generation != old_generation {
            control.authorize(agent, 1);
        }
        let Request::Selector(page) = control.next(agent) else {
            panic!("selector request")
        };
        assert_eq!(page.resource, intent.resource);
        assert_eq!(page.revision, intent.revision);
        let address = state::LogicalSourceAddress {
            room: "room".into(),
            participant_id: "remote".into(),
            kind: state::TrackKind::Video as i32,
            track_id: track_id.into(),
        };
        control.selector_page(agent, page, 1, vec![address.clone()]);
        let selected = agent.subscription_selector_state(selector).unwrap();
        assert_eq!(selected.status, SelectorStatus::Complete);
        assert!(matches!(selected.matches.as_slice(), [source] if source.track_id == track_id));
        let Request::SourceLookup(lookup) = control.next(agent) else {
            panic!("subscriber lookup")
        };
        assert_eq!(lookup.source, Some(address));
        assert_only_data_timers(agent);
    };
    restore_match(&mut agent, &incumbent, "camera");
    let ResourceResult::Publication { owner, slot, .. } = agent
        .resource(ResourceCommand::ClaimPublication {
            spec: TrackSpec::Video {
                track_id: "camera".into(),
            },
            options: MediaPublishOptions::Video(ffi::VideoPublishOptions {
                enabled: false,
                codec: Some(ffi::VideoCodec::H264),
            }),
        })
        .unwrap()
    else {
        panic!("video owner");
    };
    agent
        .resource(ResourceCommand::SetPublicationMuted {
            owner,
            muted: false,
        })
        .unwrap();
    agent
        .handle(HostEvent::Rtc(RtcEvent::Disconnected {
            generation: old_generation,
        }))
        .unwrap();
    let replacement_generation = match next_without_data_timer(&mut agent) {
        Effect::Rtc(RtcEffect::CreateOffer {
            generation,
            data_channels,
            ..
        }) => {
            assert_eq!(data_channels.len(), 1);
            assert_eq!(data_channels[0].negotiated_id, Some(1));
            generation
        }
        effect => panic!("expected replacement offer, got {effect:?}"),
    };
    assert_ne!(replacement_generation, old_generation);
    let cutoff = agent.subscription_selector_state(selector).unwrap();
    assert!(cutoff.matches.is_empty());
    assert_eq!(agent.snapshot().generation, Some(old_generation));
    assert_eq!(agent.snapshot().room_id.as_deref(), Some("room"));
    let replacement_cid = channel(10);
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation: replacement_generation,
            offer: webrtc_connection::OFFER.into(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: vec![],
                signaling_channel: replacement_cid,
                data_channels: vec![],
            },
        }))
        .unwrap();
    let update = match next_without_data_timer(&mut agent) {
        Effect::Http(HttpEffect::Request {
            operation,
            generation: Some(actual_generation),
            request,
        }) => {
            assert_eq!(actual_generation, replacement_generation);
            assert_eq!(request.method, HttpMethod::Post);
            assert_eq!(request.uri, "https://sfu.test/api/v1/native/webrtc");
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert!(body.get("successor_receipt").is_none());
            operation
        }
        effect => panic!("expected POST, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: update,
            response: update_response(),
        }))
        .unwrap();
    assert!(
        matches!(next_effect(&mut agent), Effect::Rtc(RtcEffect::ApplyAnswer { generation, .. }) if generation == replacement_generation)
    );
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation: replacement_generation,
            preparation: Ok(Default::default()),
        }))
        .unwrap();
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected {
            generation: replacement_generation,
        }))
        .unwrap();
    assert_eq!(agent.snapshot().generation, Some(old_generation));
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation: replacement_generation,
            channel: replacement_cid,
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close {
            generation: old_generation
        })
    );
    expect_previous_delete(&mut agent);
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::AllocateMedia { generation, allocations, .. })
            if generation == replacement_generation && allocations == [client_sdp::Allocation {
                slot: MediaSlot::LocalVideo(slot), format: None, video_codec: Some(VideoCodecRequirement::H264),
            }],
    ));
    let pending = agent.subscription_selector_state(selector).unwrap();
    assert_eq!(pending.status, SelectorStatus::Pending);
    assert!(pending.matches.is_empty());
    let replacement = control::Control {
        generation: replacement_generation,
        channel: replacement_cid,
    };
    restore_match(&mut agent, &replacement, "new-camera");
    assert_eq!(agent.snapshot().generation, Some(replacement_generation));
    assert!(agent.snapshot().video_mapping.is_empty());
    assert!(agent.snapshot().audio_mapping.is_empty());
    assert_eq!(agent.snapshot().participant_id.as_deref(), Some("p1"));
    assert_eq!(agent.snapshot().room_id.as_deref(), Some("room"));
    assert!(
        agent
            .publication_state(owner)
            .unwrap()
            .configuration
            .enabled
    );
}

fn offer_replacement(agent: &mut Agent, cid: ChannelId) -> Generation {
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(agent) else {
        panic!("replacement offer")
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer: offer(),
            resources: resources(cid),
        }))
        .unwrap();
    generation
}

fn expect_previous_delete(agent: &mut Agent) {
    assert!(
        matches!(next_effect(agent),Effect::Http(HttpEffect::Request {request,..}) if request.method==HttpMethod::Delete && request.uri==PARTICIPANT_URI)
    );
}

fn finish_reconnect(agent: &mut Agent, old: Generation) -> control::Control {
    let cid = channel(10);
    let generation = offer_replacement(agent, cid);
    let (operation, _) = webrtc_request(agent, generation);
    activate_connection(agent, generation, operation, cid);
    assert_eq!(
        next_effect(agent),
        Effect::Rtc(RtcEffect::Close { generation: old })
    );
    expect_previous_delete(agent);
    control::Control {
        generation,
        channel: cid,
    }
}

#[test]
fn wildcard_retains_its_cursor_when_the_exact_reader_leaves_during_reconnect() {
    use pulsebeam_proto::state::{self, datagram::Request};
    let (mut agent, old) = control::connected();
    let source = subscriber("state", DataDelivery::Reliable);
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::OpenDataSet {
            room: source.room.clone(),
            filter: TrackFilter {
                participant_id: None,
                track_id: Some(source.topic.clone()),
            },
        })
        .unwrap()
    else {
        panic!("set owner")
    };
    let install = |agent: &mut Agent, control: &control::Control| {
        let Request::Resource(request) = control.next(agent) else {
            panic!("selector")
        };
        control.observe(
            agent,
            &request,
            1,
            state::control_result::Outcome::Selector(Default::default()),
        );
        if control.generation != old.generation {
            control.authorize(agent, 1);
        }
        assert_eq!(
            agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
            ResourceResult::Event { event: None }
        );
        let Request::Selector(page) = control.next(agent) else {
            panic!("page")
        };
        control.selector_page(
            agent,
            page,
            1,
            vec![state::LogicalSourceAddress {
                room: source.room.clone(),
                participant_id: source.participant_id.clone(),
                kind: state::TrackKind::Data as i32,
                track_id: source.topic.clone(),
            }],
        );
        control::data_channel(&control.subscribe(agent, &source, webrtc_connection::REMOTE_SOURCE))
    };
    let read = |agent: &mut Agent| agent.resource(ResourceCommand::ReadData { owner }).unwrap();
    let first = install(&mut agent, &old);
    let exact = receive_data_owner(&mut agent, &source);
    assert_only_data_timers(&mut agent);
    for _ in 0..2 {
        data_record_input(&mut agent, old.generation, first, 10, b"before");
    }
    for owner in [owner, exact] {
        assert!(matches!(
            agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
            ResourceResult::Event {
                event: Some(DataEvent::Message { sequence: 10, .. })
            }
        ));
        assert_eq!(
            agent.resource(ResourceCommand::ReadData { owner }).unwrap(),
            ResourceResult::Event { event: None }
        );
    }
    agent.command(AgentCommand::Reconnect).unwrap();
    agent
        .resource(ResourceCommand::Release { owner: exact })
        .unwrap();
    let fresh = finish_reconnect(&mut agent, old.generation);
    let second = install(&mut agent, &fresh);
    data_record_input(&mut agent, old.generation, first, 11, b"stale");
    data_record_input(&mut agent, fresh.generation, second, 10, b"before");
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
    data_record_input(&mut agent, fresh.generation, second, 11, b"after");
    assert!(matches!(
        read(&mut agent),
        ResourceResult::Event {
            event: Some(DataEvent::Message { sequence: 11, data, .. })
        } if data == b"after"
    ));
    assert_eq!(read(&mut agent), ResourceResult::Event { event: None });
}

#[test]
fn explicit_disconnect_starts_retained_readers_live_on_next_connection() {
    let (mut agent, old) = control::connected();
    let source = subscriber("state", DataDelivery::Reliable);
    let owner = receive_data_owner(&mut agent, &source);
    let receive = |agent: &mut Agent, control: &control::Control, sequence| {
        let channel = control::data_channel(&control.subscribe(
            agent,
            &source,
            webrtc_connection::REMOTE_SOURCE,
        ));
        data_record_input(agent, control.generation, channel, sequence, b"record");
        let result = agent.resource(ResourceCommand::ReadData { owner });
        assert!(
            matches!(&result, Ok(ResourceResult::Event { event: Some(DataEvent::Message { sequence: actual, .. }) }) if *actual == sequence),
            "{result:?}"
        );
    };
    receive(&mut agent, &old, 10);
    agent.command(AgentCommand::Disconnect).unwrap();
    finish_disconnect(&mut agent, old.generation);
    assert_only_data_timers(&mut agent);
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let channel = channel(10);
    let generation = offer_replacement(&mut agent, channel);
    let (operation, _) = webrtc_request(&mut agent, generation);
    activate_connection(&mut agent, generation, operation, channel);
    let fresh = control::Control {
        generation,
        channel,
    };
    fresh.authorize(&mut agent, 1);
    receive(&mut agent, &fresh, 12);
}

#[test]
fn transport_replacement_preserves_reader_progress_not_queued_payloads() {
    let (mut agent, old) = control::connected();
    let source = subscriber("state", DataDelivery::Reliable);
    let reliable = receive_data_owner(&mut agent, &source);
    let lossy = receive_data_owner(&mut agent, &subscriber("state", DataDelivery::Unreliable));
    let latest = receive_data_owner(&mut agent, &subscriber("state", DataDelivery::Latest));
    let old_channel = control::data_channel(&old.subscribe(
        &mut agent,
        &source,
        webrtc_connection::REMOTE_SOURCE,
    ));
    data_record_input(&mut agent, old.generation, old_channel, 10, b"before");
    let read = |agent: &mut Agent, owner| agent.resource(ResourceCommand::ReadData { owner });
    for owner in [reliable, lossy] {
        assert!(matches!(
            read(&mut agent, owner),
            Ok(ResourceResult::Event {
                event: Some(DataEvent::Message { sequence: 10, .. })
            })
        ));
    }
    agent.command(AgentCommand::Reconnect).unwrap();
    let replacement = finish_reconnect(&mut agent, old.generation);
    let generation = replacement.generation;
    replacement.authorize(&mut agent, 1);
    let fresh = control::data_channel(&replacement.subscribe(
        &mut agent,
        &source,
        webrtc_connection::REMOTE_SOURCE,
    ));
    let queued = read(&mut agent, latest).unwrap();
    data_record_input(&mut agent, generation, fresh, 12, b"after");
    let result = read(&mut agent, reliable);
    assert!(
        matches!(&result, Err(error) if ffi::ErrorInfo::from(error).code == ffi::ErrorCode::ContinuityLost),
        "{result:?}"
    );
    assert_eq!(queued, ResourceResult::Event { event: None });
    assert!(matches!(
        read(&mut agent, lossy),
        Ok(ResourceResult::Event {
            event: Some(DataEvent::Gap {
                from: 11,
                to: 12,
                ..
            })
        })
    ));
    for owner in [lossy, latest] {
        assert!(matches!(
            read(&mut agent, owner),
            Ok(ResourceResult::Event {
                event: Some(DataEvent::Message { sequence: 12, .. })
            })
        ));
        assert_eq!(
            read(&mut agent, owner).unwrap(),
            ResourceResult::Event { event: None }
        );
    }
}

#[test]
fn unavailable_pinned_attempt_recovers_with_a_distinct_key_and_the_same_receipt() {
    let (mut agent, _) = control::connected();
    assert_only_data_timers(&mut agent);
    agent.command(AgentCommand::Reconnect).unwrap();
    let first = offer_replacement(&mut agent, channel(10));
    let (original, original_request) = webrtc_request(&mut agent, first);
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: original,
            message: "response lost".into(),
        }))
        .unwrap();
    let Effect::Timer(TimerEffect::Schedule { timer, .. }) = next_effect(&mut agent) else {
        panic!("same-attempt retry")
    };
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    let (retry, replay_request) = webrtc_request(&mut agent, first);
    assert_eq!(replay_request, original_request);
    agent.handle(HostEvent::Http(HttpEvent::Response { operation: retry, response: HttpResponse {
        effective_uri: None,
        status: 410,
        headers: vec![],
        body: serde_json::to_vec(&serde_json::json!({"type": pulsebeam_proto::state::ATTEMPT_UNAVAILABLE_PROBLEM})).unwrap(),
    } })).unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation: first })
    );
    let Effect::Timer(TimerEffect::Schedule { timer, .. }) = next_effect(&mut agent) else {
        panic!("distinct joined recovery retry")
    };
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    let next = offer_replacement(&mut agent, channel(11));
    assert_ne!(first, next);
    let Effect::Http(HttpEffect::Request {
        generation: Some(generation),
        request,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("distinct native POST")
    };
    assert_eq!(generation, next);
    assert!(
        request
            .headers
            .iter()
            .any(|header| header.name == "Idempotency-Key")
    );
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert!(body.get("successor_receipt").is_none());
    let abandoned = "https://sfu.test/api/v1/native/abandoned";
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: original,
            response: create_response("p1", abandoned),
        }))
        .unwrap();
    assert!(
        matches!(next_effect(&mut agent), Effect::Http(HttpEffect::Request { request, .. }) if request.method == HttpMethod::Delete && request.uri == abandoned)
    );
    assert!(agent.snapshot().terminal_failure.is_none());
    assert_eq!(agent.snapshot().connection, ConnectionState::Reconnecting);
}

#[test]
fn rejected_reconnect_is_terminal_without_a_legacy_fallback() {
    let (mut agent, control) = control::connected();
    let old_generation = control.generation;
    assert_only_data_timers(&mut agent);
    agent
        .handle(HostEvent::Rtc(RtcEvent::Disconnected {
            generation: old_generation,
        }))
        .unwrap();
    let replacement_generation = match next_effect(&mut agent) {
        Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => generation,
        effect => panic!("expected replacement offer, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation: replacement_generation,
            offer: webrtc_connection::OFFER.into(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: vec![],
                signaling_channel: channel(11),
                data_channels: vec![],
            },
        }))
        .unwrap();
    let update = match next_without_data_timer(&mut agent) {
        Effect::Http(HttpEffect::Request { operation, .. }) => operation,
        effect => panic!("expected update, got {effect:?}"),
    };
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: update,
            response: HttpResponse {
                effective_uri: None,
                status: 410,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close {
            generation: replacement_generation
        })
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close {
            generation: old_generation
        })
    );
    assert_eq!(agent.snapshot().generation, Some(old_generation));
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert!(
        drain_notifications(&mut agent)
            .iter()
            .any(|notification| matches!(
                notification,
                Notification::Failure(Failure {
                    class: FailureClass::ResourceExpired,
                    ..
                })
            ))
    );
    let failure = agent.snapshot().terminal_failure.clone();
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            topics: TopicRegistrations {
                publishers: vec![publisher("chat", DataDelivery::Reliable)],
                ..Default::default()
            },
            ..Default::default()
        }))
        .unwrap();
    agent
        .command(AgentCommand::RenewAuthorization("renewed".to_owned()))
        .unwrap();
    for event in [
        RtcEvent::Disconnected {
            generation: old_generation,
        },
        RtcEvent::Failed {
            generation: old_generation,
            message: "late RTC failure".to_owned(),
        },
        RtcEvent::Connected {
            generation: replacement_generation,
        },
    ] {
        agent.handle(HostEvent::Rtc(event)).unwrap();
    }
    assert_eq!(agent.snapshot().terminal_failure, failure);
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert!(
        agent.next_effect_after_turn().is_none(),
        "incidental work and late RTC events cannot create or schedule a retry"
    );
    agent.command(AgentCommand::Reconnect).unwrap();
    assert!(agent.snapshot().terminal_failure.is_none());
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::CreateOffer { .. })
    ));
}

#[test]
fn participant_superseded_notice_is_typed_and_requires_a_new_agent() {
    use pulsebeam_proto::state;

    let (mut agent, control) = control::connected();
    let generation = control.generation;
    assert_only_data_timers(&mut agent);
    agent
        .command(AgentCommand::RenewAuthorization("pending-token".into()))
        .unwrap();
    let Effect::Http(HttpEffect::Request { operation, .. }) = next_effect(&mut agent) else {
        panic!("authorization request")
    };
    control.ownership(
        &mut agent,
        0,
        1,
        Some(state::CloseReason::ParticipantReplaced),
    );
    let failure = agent.snapshot().terminal_failure.clone().unwrap();
    assert_eq!(failure.class, FailureClass::ParticipantSuperseded);
    assert_eq!(
        crate::ffi::ErrorInfo::from(&failure).code,
        crate::ffi::ErrorCode::Replaced
    );
    let mut closed = false;
    let mut cancelled = false;
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            Effect::Rtc(RtcEffect::Close {
                generation: closed_generation,
            }) => {
                assert_eq!(closed_generation, generation);
                closed = true;
            }
            Effect::Http(HttpEffect::Cancel {
                operation: cancelled_operation,
            }) => {
                assert_eq!(cancelled_operation, operation);
                cancelled = true;
            }
            Effect::Timer(TimerEffect::Cancel { timer }) => {
                agent
                    .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
                    .unwrap();
            }
            effect => panic!("unexpected terminal effect: {effect:?}"),
        }
    }
    assert!(closed && cancelled);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    for event in [
        RtcEvent::Disconnected { generation },
        RtcEvent::Failed {
            generation,
            message: "late failure".into(),
        },
        RtcEvent::Closed { generation },
    ] {
        agent.handle(HostEvent::Rtc(event)).unwrap();
    }
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            topics: TopicRegistrations {
                publishers: vec![publisher("chat", DataDelivery::Reliable)],
                ..Default::default()
            },
            ..Default::default()
        }))
        .unwrap();
    agent.command(AgentCommand::Reconnect).unwrap();
    assert_eq!(
        agent.command(AgentCommand::Connect),
        Err(AgentError::Replaced)
    );
    assert!(agent.next_effect_after_turn().is_none());
    assert_eq!(agent.snapshot().terminal_failure.as_ref(), Some(&failure));
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );

    // Explicit disconnect cleans up resources, but cannot reset ownership loss.
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 3,
            ..Default::default()
        }))
        .unwrap();
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            Effect::Rtc(RtcEffect::Close { generation }) => {
                agent
                    .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
                    .unwrap();
            }
            Effect::Http(HttpEffect::Request {
                operation, request, ..
            }) => {
                assert_eq!(request.method, HttpMethod::Delete);
                agent
                    .handle(HostEvent::Http(HttpEvent::Response {
                        operation,
                        response: HttpResponse {
                            effective_uri: None,
                            status: 204,
                            headers: vec![],
                            body: vec![],
                        },
                    }))
                    .unwrap();
            }
            effect => panic!("unexpected cleanup effect: {effect:?}"),
        }
    }
    assert_eq!(
        agent.command(AgentCommand::Connect),
        Err(AgentError::Replaced)
    );
    agent.command(AgentCommand::Reconnect).unwrap();
    assert!(agent.next_effect_after_turn().is_none());
    assert_eq!(agent.snapshot().terminal_failure.as_ref(), Some(&failure));
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    let mut fresh = Agent::new(config()).unwrap();
    fresh.command(AgentCommand::Join("room".into())).unwrap();
    assert!(matches!(
        next_effect(&mut fresh),
        Effect::Rtc(RtcEffect::CreateOffer { .. })
    ));
}

#[test]
fn pending_webrtc_http_create_retries_the_exact_request_after_one_second() {
    let mut agent = Agent::new(config()).unwrap();
    let (generation, operation, original) = begin_admission(&mut agent, desired(1), channel(12));
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 202,
                headers: vec![HttpHeader {
                    name: "Retry-After".into(),
                    value: "1".into(),
                }],
                body: vec![],
            },
        }))
        .unwrap();
    let Effect::Timer(TimerEffect::Schedule { timer, after }) = next_effect(&mut agent) else {
        panic!("retry timer");
    };
    assert!(after >= Duration::from_secs(1));
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    let (retried, request) = webrtc_request(&mut agent, generation);
    assert_ne!(retried, operation);
    assert_eq!(request, original);
}

#[test]
fn superseded_admission_cancels_recovery_and_ignores_late_completions() {
    let mut agent = Agent::new(config()).unwrap();
    let (generation, operation) = begin_connect(&mut agent, desired(1), channel(12));
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation,
            message: "transient network failure".into(),
        }))
        .unwrap();
    let Effect::Timer(TimerEffect::Schedule { timer, .. }) = next_effect(&mut agent) else {
        panic!("retry timer")
    };
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    let (retry_operation, _) = webrtc_request(&mut agent, generation);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 409,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Http(HttpEffect::Cancel {
            operation: retry_operation
        })
    );
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: retry_operation,
            response: create_response("p1", PARTICIPANT_URI),
        }))
        .unwrap();
    assert!(
        matches!(next_effect(&mut agent), Effect::Http(HttpEffect::Request { request, .. }) if request.method == HttpMethod::Delete && request.uri == PARTICIPANT_URI)
    );
    for event in [
        RtcEvent::Disconnected { generation },
        RtcEvent::Failed {
            generation,
            message: "late".into(),
        },
    ] {
        agent.handle(HostEvent::Rtc(event)).unwrap();
    }
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    for operation in [operation, retry_operation] {
        agent
            .handle(HostEvent::Http(HttpEvent::Failed {
                operation,
                message: "late".into(),
            }))
            .unwrap();
    }
    agent.command(AgentCommand::Reconnect).unwrap();
    assert_eq!(
        agent.command(AgentCommand::Connect),
        Err(AgentError::Replaced)
    );
    assert!(agent.next_effect_after_turn().is_none());
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert_eq!(
        agent.snapshot().terminal_failure.as_ref().unwrap().class,
        FailureClass::ParticipantSuperseded
    );
}

#[test]
fn explicit_connect_retries_terminal_intent_but_not_an_in_flight_attempt() {
    let mut agent = Agent::new(config()).unwrap();
    let (failed_generation, operation) = begin_connect(&mut agent, desired(1), channel(12));
    agent.command(AgentCommand::Connect).unwrap();
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 401,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close {
            generation: failed_generation
        })
    );
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    agent.command(AgentCommand::Connect).unwrap();
    assert!(
        matches!(next_effect(&mut agent), Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) if generation != failed_generation)
    );
    assert_eq!(agent.snapshot().terminal_failure, None);
    agent.command(AgentCommand::Connect).unwrap();
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn selecting_a_room_during_roomless_bootstrap_retires_the_old_peer_first() {
    let mut agent = Agent::new(config()).unwrap();
    agent.command(AgentCommand::Connect).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(&mut agent) else {
        panic!("expected roomless offer");
    };
    agent.command(AgentCommand::Join("room".into())).unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
        .unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer {
        generation: replacement,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("expected joined offer after retirement");
    };
    assert_ne!(replacement, generation);
    agent.command(AgentCommand::Connect).unwrap();
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn overlapping_moves_only_bootstrap_the_latest_room() {
    let mut agent = Agent::new(config()).unwrap();
    assert!(agent.next_effect_after_turn().is_none());
    agent.command(AgentCommand::Join("main".into())).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(&mut agent) else {
        panic!("first room offer");
    };
    agent
        .command(AgentCommand::Join("breakout".into()))
        .unwrap();
    agent.command(AgentCommand::Join("main".into())).unwrap();
    assert_eq!(agent.snapshot().join_revision, 3);
    assert_eq!(agent.snapshot().desired_room.as_deref(), Some("main"));
    assert_eq!(agent.snapshot().room_id, None);
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
        .unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer {
        generation: latest, ..
    }) = next_effect(&mut agent)
    else {
        panic!("latest room offer");
    };
    assert_ne!(latest, generation);
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation: latest,
            offer: offer(),
            resources: resources(channel(12)),
        }))
        .unwrap();
    let (_, request) = webrtc_request(&mut agent, latest);
    let request: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(request["room"], "main");
}

#[test]
fn explicit_disconnect_preserves_resource_owners_and_declared_intent() {
    let mut agent = Agent::new(config()).unwrap();
    let spec = TrackSpec::Audio {
        track_id: "microphone".into(),
    };
    let ResourceResult::Publication { owner, slot, .. } = agent
        .resource(ResourceCommand::claim_publication(spec.clone()))
        .unwrap()
    else {
        panic!("publication owner")
    };
    agent
        .resource(ResourceCommand::UpdatePublication {
            owner,
            present: true,
        })
        .unwrap();
    let owned = MediaSlot::LocalAudio(slot);
    let declared = MediaSlot::LocalVideo("camera".into());
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 1,
            publications: vec![PublicationIntent {
                slot: "camera".into(),
                kind: MediaKind::Video,
                track_id: "camera".into(),
                active: true,
            }],
            ..Default::default()
        }))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(&mut agent) else {
        panic!("connection attempt")
    };
    agent.command(AgentCommand::Disconnect).unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Disconnected);
    let revision = agent.snapshot().desired_revision;
    agent.command(AgentCommand::Disconnect).unwrap();
    assert_eq!(agent.snapshot().desired_revision, revision);
    assert!(agent.is_publishing(&owned));
    assert!(agent.is_publishing(&declared));
    assert_eq!(
        agent.resource(ResourceCommand::claim_publication(spec)),
        Err(AgentError::InvalidResource(
            TrackResourceError::AlreadyOwned
        ))
    );
    agent.command(AgentCommand::Connect).unwrap();
    assert!(matches!(next_effect(&mut agent),
        Effect::Rtc(RtcEffect::CreateOffer { generation: next, .. }) if next != generation));
    assert!(agent.is_publishing(&owned));
    assert!(agent.is_publishing(&declared));
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    assert!(!agent.is_publishing(&owned));
    assert!(agent.is_publishing(&declared));
}

#[test]
fn admission_denial_is_latched_across_incidental_updates() {
    let mut agent = Agent::new(config()).unwrap();
    let (failed_generation, operation) = begin_connect(&mut agent, desired(1), channel(12));
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 401,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close {
            generation: failed_generation,
        })
    );
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert_eq!(
        agent
            .snapshot()
            .terminal_failure
            .as_ref()
            .map(|failure| failure.class),
        Some(FailureClass::Authorization)
    );
    assert!(agent.next_effect_after_turn().is_none());

    let mut retry = desired(2);
    retry.video[0].height = 360;
    agent.command(AgentCommand::replace_desired(retry)).unwrap();
    agent.set_log_level(LogLevel::Debug);
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected {
            generation: failed_generation,
        }))
        .unwrap();
    agent
        .handle(HostEvent::Rtc(RtcEvent::Disconnected {
            generation: failed_generation,
        }))
        .unwrap();
    assert!(agent.next_effect_after_turn().is_none());
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert_eq!(
        agent.snapshot().terminal_failure.as_ref().unwrap().class,
        FailureClass::Authorization
    );
    let rejected_revision = agent.snapshot().join_revision;
    assert_eq!(agent.snapshot().evaluated_join_revision, rejected_revision);
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let retry_revision = agent.snapshot().join_revision;
    assert!(retry_revision > rejected_revision);
    assert!(matches!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::CreateOffer { generation, .. })
            if generation != failed_generation
    ));
    assert_eq!(agent.snapshot().connection, ConnectionState::CreatingOffer);
    assert_eq!(agent.snapshot().terminal_failure, None);
    agent.command(AgentCommand::Join("room".into())).unwrap();
    assert_eq!(agent.snapshot().join_revision, retry_revision);
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn ownership_requires_a_request_from_an_activated_session() {
    let (mut agent, control) = control::joining(Default::default());
    let (generation, signal) = (control.generation, control.channel);
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected { generation }))
        .unwrap();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: signal,
        }))
        .unwrap();
    control.ownership(&mut agent, 1, 99, None);
    assert_eq!(agent.snapshot().connection, ConnectionState::ApplyingAnswer);
    assert!(agent.snapshot().participant_id.is_none());
    assert!(agent.snapshot().authorization_expires_at.is_none());
    assert!(agent.snapshot().audio_mapping.is_empty());
    assert!(agent.snapshot().video_mapping.is_empty());
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(Default::default()),
        }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert!(agent.snapshot().authorization_expires_at.is_none());
    control.authorize(&mut agent, 1);
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10_001));
    let activated = agent.snapshot().clone();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel: signal,
        }))
        .unwrap();
    assert_eq!(agent.snapshot(), &activated);
    assert_only_data_timers(&mut agent);
}

#[test]
fn pending_sender_identities_preserve_the_physical_slot_until_application_withdrawal() {
    let mut initial = desired(1);
    initial.video.clear();
    initial.audio = Default::default();
    let mut audio = initial.publications[0].clone();
    audio.slot = "a0".into();
    audio.kind = MediaKind::Audio;
    audio.track_id = "voice".into();
    initial.publications.push(audio);
    let mut actual = None;
    let (mut agent, control, available) =
        webrtc_media::begin(Agent::new(config()).unwrap(), initial.clone(), |bindings| {
            actual = Some(bindings.clone());
            let video = bindings
                .publications
                .iter_mut()
                .find(|binding| binding.mid == "lv0")
                .unwrap();
            video.rtcp.cname = None;
            video.encodings[0].primary = None;
            video.encodings[0].repair = None;
        });
    let generation = control.generation;
    webrtc_media::publish(
        &mut agent,
        &control,
        &available,
        MediaKind::Audio,
        "voice",
        "local-voice",
    );
    assert_only_data_timers(&mut agent);
    initial.revision += 1;
    initial
        .publications
        .retain(|publication| publication.slot != "v0");
    agent
        .command(AgentCommand::replace_desired(initial))
        .unwrap();
    webrtc_media::finish_retirements(&mut agent, generation, &["lv0"], &[]);
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaObserved {
            generation,
            bindings: actual.unwrap(),
        }))
        .unwrap();
    assert!(agent.next_effect_after_turn().is_none());
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
}

#[test]
fn late_sender_observations_complete_only_matching_pending_publications() {
    let mut initial = desired(1);
    initial.video.clear();
    initial.audio = Default::default();
    let mut audio = initial.publications[0].clone();
    audio.slot = "a0".into();
    audio.kind = MediaKind::Audio;
    audio.track_id = "voice".into();
    initial.publications.push(audio);
    let mut actual = None;
    let (mut agent, control, available) =
        webrtc_media::begin(Agent::new(config()).unwrap(), initial, |bindings| {
            actual = Some(bindings.clone());
            let video = bindings
                .publications
                .iter_mut()
                .find(|binding| binding.mid == "lv0")
                .unwrap();
            video.rtcp.cname = None;
            video.encodings[0].primary = None;
            video.encodings[0].repair = None;
        });
    let generation = control.generation;
    webrtc_media::publish(
        &mut agent,
        &control,
        &available,
        MediaKind::Audio,
        "voice",
        "local-voice",
    );
    assert_only_data_timers(&mut agent);
    let actual = actual.unwrap();
    let mut ids = crate::id::IdGenerator::new();
    let mut wrong_generation = ids.generation();
    if wrong_generation == generation {
        wrong_generation = ids.generation();
    }
    let mut wrong_mid = actual.clone();
    wrong_mid
        .publications
        .iter_mut()
        .find(|binding| binding.mid == "lv0")
        .unwrap()
        .mid = "unowned".into();
    let mut pending = actual.clone();
    pending
        .publications
        .iter_mut()
        .find(|binding| binding.mid == "lv0")
        .unwrap()
        .rtcp
        .cname = None;
    for (generation, bindings) in [
        (wrong_generation, actual.clone()),
        (generation, wrong_mid),
        (generation, pending),
    ] {
        agent
            .handle(HostEvent::Rtc(RtcEvent::MediaObserved {
                generation,
                bindings,
            }))
            .unwrap();
        assert!(agent.next_effect_after_turn().is_none());
    }
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaObserved {
            generation,
            bindings: actual.clone(),
        }))
        .unwrap();
    let video = webrtc_media::next(&mut agent, &control);
    let rtp = webrtc_media::binding(&video);
    assert_eq!(rtp.mid, "lv0");
    let observed = actual
        .publications
        .iter()
        .find(|binding| binding.mid == "lv0")
        .unwrap();
    assert_eq!(
        Some(rtp.encodings[0].primary),
        observed.encodings[0].primary
    );
    assert_eq!(rtp.encodings[0].repair, observed.encodings[0].repair);
    assert_eq!(rtp.cname, observed.rtcp.cname.as_deref().unwrap());
    webrtc_media::publish(
        &mut agent,
        &control,
        &video,
        MediaKind::Video,
        "camera",
        "local-camera",
    );
    assert_only_data_timers(&mut agent);
    let mut changed = actual;
    changed
        .publications
        .iter_mut()
        .find(|binding| binding.mid == "lv0")
        .unwrap()
        .encodings[0]
        .primary = Some(123456);
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaObserved {
            generation,
            bindings: changed,
        }))
        .unwrap();
    assert!(
        agent.next_effect_after_turn().is_none(),
        "observations cannot reinterpret admitted source identities"
    );
}

pub(crate) fn exact_subscriptions() -> (Agent, webrtc_media::Media, u64, u64, u64) {
    let mut agent = Agent::new(config()).unwrap();
    agent
        .resource(ResourceCommand::claim_publication(TrackSpec::Video {
            track_id: "camera".into(),
        }))
        .unwrap();
    let selector = |track_id: &str| TrackSelector {
        room: "room".into(),
        participant_id: "remote-user".into(),
        track_id: track_id.into(),
    };
    let mut claim = |command| {
        let ResourceResult::Owned { owner } = agent.resource(command).unwrap() else {
            panic!("exact subscription owner")
        };
        owner
    };
    let video_command = ResourceCommand::ClaimVideo {
        selector: selector("camera"),
    };
    let video = claim(video_command.clone());
    let hidden = claim(video_command);
    let audio = claim(ResourceCommand::ClaimAudioSubscription {
        selector: selector("microphone"),
    });
    agent
        .resource(ResourceCommand::ObserveVideo {
            owner: video,
            observation: VideoObservation {
                visible: true,
                ..Default::default()
            },
        })
        .unwrap();
    let (agent, media) = webrtc_media::connected_with(
        agent,
        DesiredState {
            revision: 1,
            connected: true,
            ..Default::default()
        },
        2,
    );
    (agent, media, video, hidden, audio)
}

fn begin_observation(agent: &mut Agent, owner: u64) -> MediaObservationControl {
    agent
        .resource(ResourceCommand::BeginMediaObservation { owner })
        .unwrap();
    let Effect::MediaObservation(control) = next_without_data_timer(agent) else {
        panic!("expected observation");
    };
    control
}

#[test]
fn reconnect_replaces_the_receiver_without_migrating_attached_playback() {
    let (mut agent, media, video, _, audio) = exact_subscriptions();
    media.install(&mut agent);
    let attached = begin_observation(&mut agent, video);
    let pending = begin_observation(&mut agent, video);
    let complete = |control| ResourceCommand::CompleteMediaObservation {
        control,
        succeeded: true,
    };
    assert_eq!(
        agent.resource(complete(attached.clone())).unwrap(),
        ResourceResult::Updated
    );

    let previous = media.control.generation;
    agent
        .handle(HostEvent::Rtc(RtcEvent::Disconnected {
            generation: previous,
        }))
        .unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) =
        next_without_data_timer(&mut agent)
    else {
        panic!("replacement offer");
    };
    assert_ne!(generation, previous);
    for (id, closed) in [(attached.observation, true), (pending.observation, false)] {
        let Effect::MediaObservation(control) = next_without_data_timer(&mut agent) else {
            panic!("expected observation fence");
        };
        assert_eq!(control.observation, id);
        assert_eq!(control.closed, closed);
        assert!(control.target.is_none());
    }
    assert!(agent.exact_subscription_receiver(video).is_none());
    let attempt = webrtc_media::activate(agent, generation, Some(previous), |_| {});
    let (mut agent, replacement) = webrtc_media::receivers(attempt, 2);
    replacement.install(&mut agent);
    let Effect::MediaObservation(fresh) = next_without_data_timer(&mut agent) else {
        panic!("expected pending acquisition on the new receiver");
    };
    assert_eq!(fresh.observation, pending.observation);
    let target = fresh.target.as_ref().unwrap();
    assert_eq!(target.generation, generation);
    assert_eq!(target.source, attached.target.as_ref().unwrap().source);
    assert_eq!(target.binding, attached.target.as_ref().unwrap().binding);
    assert_eq!(
        agent
            .resource(ResourceCommand::AuthorizeMediaObservation { control: attached })
            .unwrap(),
        ResourceResult::Superseded
    );
    assert_eq!(
        agent.resource(complete(pending)).unwrap(),
        ResourceResult::Superseded
    );
    assert_eq!(
        agent.resource(complete(fresh)).unwrap(),
        ResourceResult::Updated
    );
    assert_eq!(
        agent.exact_subscription_receiver(audio).unwrap().generation,
        generation
    );
    assert_only_data_timers(&mut agent);
}

#[test]
fn terminal_signaling_fences_playback_even_with_a_retained_snapshot() {
    let (mut agent, media, video, _, _) = exact_subscriptions();
    media.install(&mut agent);
    assert_only_data_timers(&mut agent);
    let attached = begin_observation(&mut agent, video);
    let pending = begin_observation(&mut agent, video);
    let complete = |control| ResourceCommand::CompleteMediaObservation {
        control,
        succeeded: true,
    };
    assert!(matches!(
        agent.resource(complete(attached.clone())).unwrap(),
        ResourceResult::Updated
    ));
    agent
        .host_failed(Failure {
            class: FailureClass::Protocol,
            message: "host stopped".into(),
        })
        .unwrap();
    assert!(!agent.snapshot().video_mapping.is_empty());
    assert!(agent.exact_subscription_receiver(video).is_none());
    assert!(
        matches!(next_without_data_timer(&mut agent), Effect::MediaObservation(control) if control.closed && control.observation == attached.observation)
    );
    assert!(matches!(
        agent
            .resource(ResourceCommand::AuthorizeMediaObservation { control: attached })
            .unwrap(),
        ResourceResult::Superseded
    ));
    assert!(matches!(
        agent.resource(complete(pending)).unwrap(),
        ResourceResult::Superseded
    ));
}

#[test]
fn exact_subscription_receiver_follows_admission_and_live_owner_without_playback() {
    let (mut agent, media, video, hidden, audio) = exact_subscriptions();
    let generation = media.control.generation;
    assert!(agent.exact_subscription_receiver(audio).is_none());
    assert!(agent.exact_subscription_receiver(video).is_none());
    media.install(&mut agent);
    for (owner, slot, mid) in [
        (video, MediaSlot::RemoteVideo(0), "rv0"),
        (audio, MediaSlot::RemoteAudio(0), "ra0"),
    ] {
        let track = &media.receiver(mid).1;
        let receiver = agent.exact_subscription_receiver(owner).unwrap();
        assert_eq!(receiver.generation, generation);
        assert_eq!(receiver.source, track.publication_id);
        assert_eq!(receiver.binding.slot, slot);
        assert_eq!(receiver.binding.mid, mid);
    }
    assert!(agent.exact_subscription_receiver(hidden).is_none());
    assert_only_data_timers(&mut agent);
    let (receiver, track) = media.receiver("rv0");
    media.control.observe(
        &mut agent,
        receiver,
        2,
        pulsebeam_proto::state::control_result::Outcome::Failure(pulsebeam_proto::state::Failure {
            code: pulsebeam_proto::state::FailureCode::InternalFailure.into(),
            ..Default::default()
        }),
    );
    let failed = agent.video_subscription_state(video).unwrap();
    assert_eq!(
        failed.admission,
        crate::ffi::PublicationAdmissionStatus::Admitted
    );
    assert_eq!(failed.execution, crate::ffi::PublicationExecution::Failed);
    assert!(failed.execution_error.is_some());
    assert!(agent.exact_subscription_receiver(video).is_none());
    assert!(agent.exact_subscription_receiver(audio).is_some());
    media
        .control
        .install(&mut agent, receiver, 3, track.clone());
    let recovered = agent.video_subscription_state(video).unwrap();
    assert_eq!(
        recovered.execution,
        crate::ffi::PublicationExecution::Installed
    );
    assert!(recovered.execution_error.is_none());

    let ResourceResult::MediaObservation(request) = agent
        .resource(ResourceCommand::BeginMediaObservation { owner: video })
        .unwrap()
    else {
        panic!("video observation");
    };
    let Effect::MediaObservation(attached) = next_without_data_timer(&mut agent) else {
        panic!("missing live target");
    };
    assert_eq!(attached.observation, request);
    let complete = ResourceCommand::CompleteMediaObservation {
        control: attached.clone(),
        succeeded: true,
    };
    assert!(matches!(
        agent.resource(complete.clone()).unwrap(),
        ResourceResult::Updated
    ));
    let waiting = pulsebeam_proto::state::control_result::Outcome::Waiting(
        pulsebeam_proto::state::ControlLive {
            binding_id: webrtc_media::resource(receiver),
            publication_id: track.publication_id.clone(),
            track: Some(track.clone()),
            activity: None,
        },
    );
    media
        .control
        .observe(&mut agent, receiver, 4, waiting.clone());
    media
        .control
        .install(&mut agent, receiver, 3, track.clone());
    assert!(agent.exact_subscription_receiver(video).is_none());
    assert!(agent.snapshot().video_mapping.is_empty());
    assert_eq!(
        agent.video_subscription_state(video).unwrap().execution,
        crate::ffi::PublicationExecution::Unavailable
    );
    let Effect::MediaObservation(paused) = next_without_data_timer(&mut agent) else {
        panic!("missing route suspension");
    };
    assert!(!paused.closed);
    assert!(paused.suspended);
    assert_eq!(paused.target, attached.target);
    let authorize = ResourceCommand::AuthorizeMediaObservation {
        control: attached.clone(),
    };
    assert!(matches!(
        agent.resource(authorize.clone()).unwrap(),
        ResourceResult::Superseded
    ));
    agent
        .resource(ResourceCommand::ObserveVideo {
            owner: video,
            observation: VideoObservation {
                visible: true,
                height: 360,
                ..Default::default()
            },
        })
        .unwrap();
    let updated = webrtc_media::next(&mut agent, &media.control);
    assert_eq!(
        webrtc_media::resource(&updated),
        webrtc_media::resource(receiver)
    );
    assert!(agent.exact_subscription_receiver(video).is_none());
    assert_only_data_timers(&mut agent);
    media
        .control
        .install(&mut agent, &updated, 5, track.clone());
    media.control.observe(&mut agent, receiver, 4, waiting);
    assert_eq!(agent.exact_subscription_receiver(video), attached.target);
    let Effect::MediaObservation(resumed) = next_without_data_timer(&mut agent) else {
        panic!("missing route resumption");
    };
    assert_eq!(resumed, attached);
    assert!(matches!(
        agent.resource(authorize).unwrap(),
        ResourceResult::Updated
    ));
    assert!(matches!(
        agent.resource(complete).unwrap(),
        ResourceResult::Superseded
    ));

    agent
        .resource(ResourceCommand::Release { owner: video })
        .unwrap();
    assert!(agent.exact_subscription_receiver(video).is_none());
    assert!(agent.exact_subscription_receiver(audio).is_some());
    media.control.observe(
        &mut agent,
        &media.receiver("ra0").0,
        2,
        pulsebeam_proto::state::control_result::Outcome::Gone(pulsebeam_proto::state::Failure {
            code: pulsebeam_proto::state::FailureCode::ResourceGone.into(),
            ..Default::default()
        }),
    );
    assert!(agent.exact_subscription_receiver(audio).is_none());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn native_accepts_binding_intent_but_not_managed_observation_or_delivery() {
    let mut agent = Agent::new_native(config()).unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let owner = receive_data_owner(&mut agent, &subscriber("events", DataDelivery::Reliable));
    assert!(matches!(
        agent.next_effect_after_turn(),
        Some(Effect::Native(NativeEffect::Prepare { .. }))
    ));
    let before = agent.snapshot().clone();
    let spec = TrackSpec::Data {
        track_id: "state".into(),
        delivery: DataDelivery::Reliable,
    };
    let errors = [
        agent.catalog_watch("room".into(), Default::default()).err(),
        agent
            .open_subscription_selector(SubscriptionSelector {
                participant_id: Some("remote".into()),
                ..Default::default()
            })
            .err(),
        agent
            .resource(ResourceCommand::ReadData { owner })
            .err()
            .as_ref()
            .map(ffi::ErrorInfo::from),
        agent
            .send_data(spec, vec![42])
            .err()
            .as_ref()
            .map(ffi::ErrorInfo::from),
    ];
    assert_eq!(
        errors.map(|error| error.map(|e| e.code)),
        [Some(ffi::ErrorCode::Unsupported); 4]
    );
    assert_eq!(agent.snapshot(), &before);
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn catalog_and_installed_media_have_independent_lifetimes() {
    use pulsebeam_proto::state::{self, control_catalog_record::Value, datagram};
    let (mut agent, media) = webrtc_media::connected();
    let control = &media.control;
    let watch = agent
        .catalog_watch("room".into(), Default::default())
        .unwrap();
    let datagram::Request::Catalog(request) = control.next(&mut agent) else {
        panic!("catalog request")
    };
    let mut records = vec![state::ControlCatalogRecord {
        value: Some(Value::Participant(state::Participant {
            participant_id: "publisher".into(),
            room_id: "room".into(),
        })),
    }];
    for mid in ["ra0", "rv0"] {
        records.push(state::ControlCatalogRecord {
            value: Some(Value::Track(media.receiver(mid).1.clone())),
        });
    }
    control.reply(
        &mut agent,
        datagram::encode_catalog_result(
            &state::ControlCatalogResult {
                query: request.query,
                request: request.request,
                outcome: Some(state::control_catalog_result::Outcome::Page(
                    state::ControlCatalogPage {
                        room: request.room,
                        view_revision: 1,
                        records,
                        progress: Some(state::control_catalog_page::Progress::Complete(
                            Default::default(),
                        )),
                    },
                )),
            },
            datagram::MAX_CONTROL_BYTES,
        )
        .unwrap(),
    );
    let page = agent.catalog_watch_state(watch).unwrap().page.unwrap();
    assert_eq!(page.participants.len(), 1);
    assert_eq!(page.participants[0].id, "publisher");
    assert_eq!(page.participants[0].publications.len(), 2);
    assert!(agent.snapshot().video_mapping.is_empty());
    assert!(agent.snapshot().audio_mapping.is_empty());
    media.install(&mut agent);
    assert_eq!(agent.snapshot().video_mapping[&4].id, "video-track");
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
    agent.close_catalog_watch(watch).unwrap();
    assert_only_data_timers(&mut agent);
    assert_eq!(agent.snapshot().video_mapping[&4].id, "video-track");
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
}

#[test]
fn partial_native_observations_preserve_other_receivers_and_declared_desire() {
    use pulsebeam_proto::state;

    let (mut agent, media) = webrtc_media::connected();
    let control = &media.control;
    let generation = control.generation;
    media.install(&mut agent);
    assert_eq!(agent.snapshot().video_mapping[&4].id, "video-track");
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
    let (video, track) = media.receiver("rv0");
    control.observe(
        &mut agent,
        video,
        2,
        state::control_result::Outcome::Failure(state::Failure {
            code: state::FailureCode::InternalFailure.into(),
            ..Default::default()
        }),
    );
    assert!(agent.snapshot().video_mapping.is_empty());
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
    agent
        .command(AgentCommand::replace_desired(webrtc_media::scoped_desired(
            1,
        )))
        .unwrap();
    assert_only_data_timers(&mut agent);
    control.install(&mut agent, video, 3, track.clone());
    assert_eq!(agent.snapshot().video_mapping[&4].id, "video-track");
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_only_data_timers(&mut agent);
    let mut observed = webrtc_media::prepared_media(&resources(control.channel)).0;
    observed
        .receptions
        .iter_mut()
        .find(|binding| binding.mid == "rv0")
        .unwrap()
        .encodings[0]
        .primary = Some(999);
    drain_notifications(&mut agent);
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaObserved {
            generation,
            bindings: observed,
        }))
        .unwrap();
    assert!(
        agent.snapshot().video_mapping.is_empty(),
        "local failure cuts off mapping before server response"
    );
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
    assert!(drain_notifications(&mut agent).contains(&Notification::SnapshotChanged));
    let retirement = control.retirement(&mut agent);
    assert_eq!(
        webrtc_media::resource(&retirement),
        webrtc_media::resource(video)
    );
    control.observe(
        &mut agent,
        &retirement,
        4,
        state::control_result::Outcome::Retired(Default::default()),
    );
    webrtc_media::finish_retirements(&mut agent, generation, &["rv0"], &[]);
    assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
}

#[test]
fn webrtc_selectors_create_a_fresh_receiver_after_source_cutoff() {
    use pulsebeam_proto::state::{control_source_lookup_result::Outcome, datagram::Request};
    let (mut agent, media) = webrtc_media::connected();
    let control = &media.control;
    let generation = control.generation;
    media.install(&mut agent);
    let (timer, after) = next_data_wake(&mut agent);
    assert_eq!(after, crate::resource_control::DISCOVERY_RECHECK);
    agent
        .handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), after)
        .unwrap();
    let mut queries = (0..2)
        .map(|_| {
            let Request::SourceLookup(query) = control.next(&mut agent) else {
                panic!("lookup refresh")
            };
            query
        })
        .collect::<Vec<_>>();
    let mut assignments = Vec::new();
    let mut retired = Vec::new();
    for (kind, slot, old_mid, old_index, mid, index, label) in [
        (
            MediaKind::Video,
            MediaSlot::RemoteVideo(0),
            "rv0",
            4,
            "replacement-video",
            7,
            "camera",
        ),
        (
            MediaKind::Audio,
            MediaSlot::RemoteAudio(0),
            "ra0",
            2,
            "replacement-audio",
            8,
            "microphone",
        ),
    ] {
        let target = &media.receiver(old_mid).0;
        let mapping = |agent: &Agent, index| {
            let snapshot = agent.snapshot();
            let indexes = match kind {
                MediaKind::Video => &snapshot.video_mapping,
                MediaKind::Audio => &snapshot.audio_mapping,
            };
            indexes.get(&index).map(|source| source.id.clone())
        };
        let old = mapping(&agent, old_index).unwrap();
        let source = webrtc_media::track(mid, "publisher", label, kind);
        let pos = queries
            .iter()
            .position(|q| q.source.as_ref().unwrap().track_id == label)
            .unwrap();
        control.lookup(
            &mut agent,
            queries.swap_remove(pos),
            Outcome::Track(source.clone()),
        );
        let withdrawal = control.retirement(&mut agent);
        assert_eq!(
            webrtc_media::resource(&withdrawal),
            webrtc_media::resource(target)
        );
        control.retire(&mut agent, &withdrawal);
        assert!(mapping(&agent, old_index).is_none());
        webrtc_media::finish_retirements(&mut agent, generation, &[old_mid], &assignments);
        retired.push(old_mid);
        let assigned = SlotBinding {
            slot,
            mid: mid.into(),
            media_index: index,
            kind,
            direction: MediaDirection::ReceiveOnly,
        };
        webrtc_media::finish_allocation(
            &mut agent,
            generation,
            assigned.clone(),
            &retired,
            &assignments,
        );
        assignments.push(assigned);
        let fresh = webrtc_media::next(&mut agent, control);
        assert_ne!(
            webrtc_media::resource(&fresh),
            webrtc_media::resource(target)
        );
        assert_eq!(webrtc_media::binding(&fresh).mid, mid);
        assert!(
            mapping(&agent, index).is_none(),
            "preparation alone is not admission"
        );
        control.install(&mut agent, &fresh, 1, source);
        control.install(&mut agent, target, 2, media.receiver(old_mid).1.clone());
        assert_eq!(mapping(&agent, index).as_deref(), Some(mid));
        assert!(
            mapping(&agent, old_index).is_none(),
            "{old} cannot reappear"
        );
    }
    assert_only_data_timers(&mut agent);
}

#[test]
fn malformed_close_is_ignored_and_terminal_failure_fences_a_pending_renewal() {
    use pulsebeam_proto::state;
    let (mut agent, media) = webrtc_media::connected();
    media.install(&mut agent);
    let control = &media.control;
    let generation = control.generation;
    assert_only_data_timers(&mut agent);
    agent
        .command(AgentCommand::RenewAuthorization("new-secret".into()))
        .unwrap();
    let Effect::Http(HttpEffect::Request {
        operation, request, ..
    }) = next_effect(&mut agent)
    else {
        panic!("PATCH")
    };
    assert_eq!(request.method, HttpMethod::Patch);
    let before = agent.snapshot().clone();
    assert_eq!(before.video_mapping[&4].id, "video-track");
    assert_eq!(before.accepted_credential_revision, Some(0));
    let mut invalid = state::datagram::encode_ownership_result(
        &state::ControlOwnershipResult {
            request: 0,
            authorization: Some(state::Authorization {
                revision: 2,
                expires_at_unix_seconds: 10002,
            }),
            closed: Some(state::CloseReason::ParticipantReplaced.into()),
            successor: None,
        },
        state::datagram::MAX_CONTROL_BYTES,
    )
    .unwrap();
    invalid.push(0xff);
    control.reply(&mut agent, invalid);
    assert_eq!(agent.snapshot(), &before);
    agent
        .host_failed(Failure {
            class: FailureClass::Protocol,
            message: "host stopped".into(),
        })
        .unwrap();
    assert_eq!(agent.snapshot().video_mapping, before.video_mapping);
    assert_eq!(
        agent.snapshot().authorization_expires_at,
        before.authorization_expires_at
    );
    assert_eq!(
        agent.snapshot().connection,
        ConnectionState::TerminalFailure
    );
    assert_eq!(
        agent
            .snapshot()
            .terminal_failure
            .as_ref()
            .map(|failure| failure.class),
        Some(FailureClass::Protocol)
    );
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Http(HttpEffect::Cancel { operation })
    );
    assert_only_data_timers(&mut agent);
    let terminal = agent.snapshot().clone();
    drain_notifications(&mut agent);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![HttpHeader {
                    name: "ETag".into(),
                    value: "\"auth-2\"".into(),
                }],
                body: vec![],
            },
        }))
        .unwrap();
    control.ownership(&mut agent, 1, 3, None);
    agent
        .handle(HostEvent::Rtc(RtcEvent::Connected { generation }))
        .unwrap();
    assert_eq!(agent.snapshot(), &terminal);
    assert!(agent.next_effect_after_turn().is_none());
    assert!(agent.next_notification().is_none());
    agent.command(AgentCommand::Reconnect).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer {
        generation: replacement,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("explicit recovery")
    };
    assert_ne!(replacement, generation);
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation: replacement,
            offer: webrtc_connection::OFFER.into(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: vec![],
                signaling_channel: channel(13),
                data_channels: vec![],
            },
        }))
        .unwrap();
    let Effect::Http(HttpEffect::Request { request, .. }) = next_effect(&mut agent) else {
        panic!("POST")
    };
    assert_eq!(request.method, HttpMethod::Post);
    assert!(
        request
            .headers
            .iter()
            .any(|header| header.name == "Authorization" && header.value == "Bearer new-secret"),
        "future admission retains newest desire independently of a cancelled renewal"
    );
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    assert_eq!(agent.snapshot().credential_revision, 1);
    assert!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .is_none_or(|outcome| outcome.revision == 0),
        "late renewal cannot confirm the cancelled credential"
    );
}

#[test]
fn cancelled_native_replacement_cleans_orphaned_http_resources_without_activating() {
    let (mut agent, control) = control::connected();
    let old = control.generation;
    let (wake, _) = next_data_wake(&mut agent);
    agent.command(AgentCommand::Reconnect).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer {
        generation: replacement,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("replacement")
    };
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation: replacement,
            offer: webrtc_connection::OFFER.into(),
            resources: OfferResources {
                reserved_mids: Vec::new(),
                slots: vec![],
                signaling_channel: channel(14),
                data_channels: vec![],
            },
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Timer(TimerEffect::Cancel { timer: wake })
    );
    let Effect::Http(HttpEffect::Request {
        operation, request, ..
    }) = next_effect(&mut agent)
    else {
        panic!("POST")
    };
    assert_eq!(request.method, HttpMethod::Post);
    let pending = agent.snapshot().clone();
    control.ownership(
        &mut agent,
        0,
        1,
        Some(pulsebeam_proto::state::CloseReason::ParticipantReplaced),
    );
    assert_eq!(
        agent.snapshot(),
        &pending,
        "fenced incumbent cannot poison a candidate"
    );
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close {
            generation: replacement
        })
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Http(HttpEffect::Cancel { operation })
    );
    assert_eq!(
        next_effect(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation: old })
    );
    let Effect::Http(HttpEffect::Request {
        operation: delete,
        request,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("incumbent delete")
    };
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.uri, PARTICIPANT_URI);
    let closing = agent.snapshot().clone();
    assert_eq!(closing.connection, ConnectionState::Closing);
    const ORPHAN_URI: &str = "https://sfu.test/native/orphan";
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: create_response("p2", ORPHAN_URI),
        }))
        .unwrap();
    let Effect::Http(HttpEffect::Request { request, .. }) = next_effect(&mut agent) else {
        panic!("orphan cleanup")
    };
    assert_eq!(request.method, HttpMethod::Delete);
    assert_eq!(request.uri, ORPHAN_URI);
    for event in [
        RtcEvent::Connected {
            generation: replacement,
        },
        RtcEvent::AnswerApplied {
            generation: replacement,
            preparation: Ok(Default::default()),
        },
        RtcEvent::Closed {
            generation: replacement,
        },
    ] {
        agent.handle(HostEvent::Rtc(event)).unwrap();
    }
    assert_eq!(agent.snapshot(), &closing);
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .handle(HostEvent::Rtc(RtcEvent::Closed { generation: old }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: delete,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![],
                body: vec![],
            },
        }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Disconnected);
    assert!(agent.snapshot().generation.is_none());
    assert!(agent.snapshot().participant_id.is_none());
}

#[test]
fn webrtc_settings_replace_per_resource_and_omitted_declarations_retire_owned_lifetimes() {
    use pulsebeam_proto::state::{control_intent::Action, resource_settings::Receive};
    let (mut agent, media) = webrtc_media::connected();
    let control = &media.control;
    let generation = control.generation;
    media.install(&mut agent);
    let (video, track) = media.receiver("rv0");
    let mut last_revision = video.intent.as_ref().unwrap().revision;
    for (revision, priority, height) in [(2, 42, 1080), (3, 100, 720)] {
        let mut changed = webrtc_media::scoped_desired(revision);
        changed.video[0].priority = priority;
        changed.video[0].height = height;
        agent
            .command(AgentCommand::replace_desired(changed))
            .unwrap();
        let update = webrtc_media::next(&mut agent, control);
        assert!(update.attachment.is_none());
        let intent = update.intent.as_ref().unwrap();
        assert_eq!(intent.resource, webrtc_media::resource(video));
        assert!(intent.revision > last_revision);
        last_revision = intent.revision;
        let Some(Action::Subscription(sub)) = &intent.action else {
            panic!("expected subscription update")
        };
        assert_eq!(sub.publication_id, track.publication_id);
        assert_eq!(sub.binding_id, Some(intent.resource));
        let Some(Receive::Video(options)) = &sub.settings.as_ref().unwrap().receive else {
            panic!("video settings")
        };
        assert_eq!(options.priority, Some(priority));
        assert_eq!(options.max_height, Some(height));
        control.install(&mut agent, &update, revision, track.clone());
        assert_eq!(agent.snapshot().video_mapping[&4].id, "video-track");
        assert_eq!(agent.snapshot().audio_mapping[&2].id, "audio-track");
        assert_only_data_timers(&mut agent);
    }
    let mut retracted = webrtc_media::scoped_desired(4);
    retracted.publications.clear();
    retracted.video.clear();
    retracted.audio = AudioSubscription::default();
    agent
        .command(AgentCommand::replace_desired(retracted))
        .unwrap();
    let withdrawals = [
        control.retirement(&mut agent),
        control.retirement(&mut agent),
        control.retirement(&mut agent),
    ];
    for original in [&media.publication, video, &media.receiver("ra0").0] {
        assert!(
            withdrawals
                .iter()
                .any(|r| webrtc_media::resource(r) == webrtc_media::resource(original))
        );
    }
    assert_only_data_timers(&mut agent);
    for request in &withdrawals {
        let version = if webrtc_media::resource(request) == webrtc_media::resource(video) {
            4
        } else {
            2
        };
        control.observe(
            &mut agent,
            request,
            version,
            pulsebeam_proto::state::control_result::Outcome::Retired(Default::default()),
        );
    }
    webrtc_media::finish_retirements(&mut agent, generation, &["lv0", "ra0", "rv0"], &[]);
    assert!(agent.snapshot().audio_mapping.is_empty());
    assert!(agent.snapshot().video_mapping.is_empty());
    assert_only_data_timers(&mut agent);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 5,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(agent.snapshot().desired_revision, 5);
}

#[test]
fn one_payload_stream_requires_compatible_preparation_reset_and_authoritative_cutoff() {
    use pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL;
    let registration = publisher("Literal_name", DataDelivery::Reliable);
    let (mut agent, control) = control::joining(TopicRegistrations {
        publishers: vec![registration.clone()],
        ..Default::default()
    });
    control.activate(&mut agent);
    let generation = control.generation;
    let stream = SCTP_RESOURCE_CHANNEL + 1;
    let prepare = |agent: &mut Agent, channel, stream_id, ordered, association_max_channels| {
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::Prepared {
                generation,
                channel,
                preparation: Ok(PreparedDataChannel {
                    stream_id,
                    negotiated: true,
                    ordered,
                    reliability: if ordered {
                        DataChannelReliability::Reliable
                    } else {
                        DataChannelReliability::MaxRetransmits(0)
                    },
                    association_max_channels,
                }),
            }))
            .unwrap();
    };
    let allocate = |agent: &mut Agent| {
        let Effect::Rtc(RtcEffect::CreateDataChannel {
            channel,
            specification,
            generation: actual,
        }) = next_without_data_timer(agent)
        else {
            panic!("payload channel")
        };
        assert_eq!(actual, generation);
        assert_ne!(channel, control.channel);
        assert_eq!(specification.negotiated_id, Some(stream));
        assert!(!specification.ordered);
        assert_eq!(
            specification.reliability,
            DataChannelReliability::MaxRetransmits(0)
        );
        channel
    };
    let close = |agent: &mut Agent, channel, reset_complete| {
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
                generation,
                channel,
                reset_complete,
            }))
            .unwrap();
    };
    prepare(
        &mut agent,
        control.channel,
        SCTP_RESOURCE_CHANNEL,
        false,
        None,
    );
    let incompatible = allocate(&mut agent);
    assert_only_data_timers(&mut agent);
    let capacity = Some(u32::from(stream) + 1);
    prepare(
        &mut agent,
        control.channel,
        SCTP_RESOURCE_CHANNEL,
        false,
        capacity,
    );
    prepare(&mut agent, incompatible, stream, true, capacity);
    assert_only_data_timers(&mut agent);
    assert!(
        agent.snapshot().topics.publishers[0]
            .publication_id
            .is_none()
    );
    close(&mut agent, incompatible, true);
    let channel = allocate(&mut agent);
    assert_ne!(channel, incompatible);
    let before = agent.snapshot().clone();
    prepare(&mut agent, incompatible, stream, false, capacity);
    assert_eq!(agent.snapshot(), &before);
    assert_only_data_timers(&mut agent);
    prepare(&mut agent, channel, stream, false, capacity);
    let request = control.installation(&mut agent, (channel, stream));
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            ..Default::default()
        }))
        .unwrap();
    let retirement = control.retirement(&mut agent);
    assert_eq!(
        retirement.intent.as_ref().unwrap().resource,
        request.intent.as_ref().unwrap().resource
    );
    control.install_publication(&mut agent, &request, "late");
    close(&mut agent, channel, true);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 3,
            connected: true,
            topics: TopicRegistrations {
                publishers: vec![registration],
                ..Default::default()
            },
            ..Default::default()
        }))
        .unwrap();
    assert_only_data_timers(&mut agent);
    control.retire(&mut agent, &retirement);
    let fresh = allocate(&mut agent);
    assert_ne!(fresh, channel);
    let before = agent.snapshot().clone();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel,
        }))
        .unwrap();
    close(&mut agent, channel, true);
    assert_eq!(agent.snapshot(), &before);
    close(&mut agent, fresh, false);
    assert_only_data_timers(&mut agent);
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
}

#[test]
fn pending_control_fences_completion_before_a_replacement_lifetime() {
    let registrations = TopicRegistrations {
        publishers: vec![publisher("state", DataDelivery::Latest)],
        subscribers: vec![],
    };
    let (mut agent, control) = control::joining(registrations.clone());
    control.activate(&mut agent);
    let first = control.prepare_data(&mut agent);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            ..Default::default()
        }))
        .unwrap();
    let retirement = control.retirement(&mut agent);
    let retired = retirement.intent.as_ref().unwrap();
    assert_eq!(retired.resource, first.intent.as_ref().unwrap().resource);
    assert!(retired.revision > first.intent.as_ref().unwrap().revision);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 3,
            connected: true,
            topics: registrations,
            ..Default::default()
        }))
        .unwrap();
    // An old positive observation cannot resurrect the superseded binding.
    control.install_publication(&mut agent, &first, "late");
    assert_only_data_timers(&mut agent);
    control.retire(&mut agent, &retirement);
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::CloseDataChannel {
            generation: control.generation,
            channel: control::data_channel(&first)
        })
    );
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
            generation: control.generation,
            channel: control::data_channel(&first),
            reset_complete: true,
        }))
        .unwrap();
    let fresh = control.prepare_data(&mut agent);
    assert_ne!(control::data_channel(&first), control::data_channel(&fresh));
    assert_ne!(fresh.intent.as_ref().unwrap().resource, retired.resource);
    control.install_publication(&mut agent, &fresh, "current");
    control.install_publication(&mut agent, &first, "late");
    assert_eq!(
        agent.snapshot().topics.publishers[0]
            .publication_id
            .as_deref(),
        Some("current")
    );
}

#[test]
fn session_cutoffs_drop_pending_effect_credit_without_restoring_signaling() {
    use pulsebeam_proto::state;

    for cutoff in [
        Some(AgentCommand::Disconnect),
        Some(AgentCommand::LeaveRoom),
        None,
    ] {
        let (mut agent, control) = control::joining(TopicRegistrations {
            publishers: vec![publisher("state", DataDelivery::Latest)],
            subscribers: vec![],
        });
        control.activate(&mut agent);
        let generation = control.generation;
        let _ = control.prepare_channel(&mut agent);
        let (operation, state::datagram::Request::Resource(request)) = control.pending(&mut agent)
        else {
            panic!("pending publication")
        };
        if let Some(command) = cutoff {
            let leave = matches!(command, AgentCommand::LeaveRoom);
            agent.command(command).unwrap();
            assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
            if leave {
                assert!(agent.snapshot().desired_room.is_none());
                assert!(agent.snapshot().room_id.is_none());
            }
        } else {
            control.ownership(
                &mut agent,
                0,
                1,
                Some(state::CloseReason::AuthorizationRevoked),
            );
            assert_eq!(
                agent.snapshot().connection,
                ConnectionState::TerminalFailure
            );
            assert_eq!(
                agent.snapshot().terminal_failure.as_ref().unwrap().class,
                FailureClass::Authorization,
            );
        }
        while agent.next_effect_after_turn().is_some() {}
        let before = agent.snapshot().clone();
        acknowledge_send(&mut agent, generation, control.channel, operation);
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::SendFailed {
                operation,
                generation,
                channel: control.channel,
                message: "late completion".into(),
            }))
            .unwrap();
        control.install_publication(&mut agent, &request, "late");
        assert_eq!(agent.snapshot(), &before);
        assert!(agent.next_effect_after_turn().is_none());
    }
}

#[test]
fn failed_control_send_retries_independently_of_other_publications() {
    use pulsebeam_proto::state::datagram::Request;
    let initial = publisher("state", DataDelivery::Latest);
    let (mut agent, control) = control::joining(TopicRegistrations {
        publishers: vec![initial.clone()],
        subscribers: vec![],
    });
    control.activate(&mut agent);
    let generation = control.generation;
    let _ = control.prepare_channel(&mut agent);
    let (operation, Request::Resource(first)) = control.pending(&mut agent) else {
        panic!("publication")
    };
    let before = agent.snapshot().clone();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::SendFailed {
            operation,
            generation,
            channel: control.channel,
            message: "full".into(),
        }))
        .unwrap();
    assert_eq!(
        agent.snapshot(),
        &before,
        "a local datagram refusal is not a connection failure"
    );
    let (timer, after) = next_data_wake(&mut agent);
    assert_eq!(after, crate::resource_control::FAST_RETRY[0]);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            topics: TopicRegistrations {
                publishers: vec![initial, publisher("sibling", DataDelivery::Latest)],
                ..Default::default()
            },
            ..Default::default()
        }))
        .unwrap();
    let sibling = control.prepare_data(&mut agent);
    control.install_publication(&mut agent, &sibling, "ready");
    assert!(
        agent
            .snapshot()
            .topics
            .publishers
            .iter()
            .any(|p| p.registration.topic == "sibling"
                && p.publication_id.as_deref() == Some("ready"))
    );
    acknowledge_send(&mut agent, generation, control.channel, operation);
    agent
        .handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), after)
        .unwrap();
    let (retry, Request::Resource(retried)) = control.pending(&mut agent) else {
        panic!("missing retry")
    };
    assert_ne!(retry, operation);
    assert_eq!(retried, first);
    control.install_publication(&mut agent, &retried, "recovered");
    assert!(
        agent
            .snapshot()
            .topics
            .publishers
            .iter()
            .all(|p| p.publication_id.is_some())
    );
}

#[test]
fn topic_registrations_validate_and_retire_only_omitted_sources() {
    use alloc::collections::BTreeSet;
    use pulsebeam_proto::state;
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let mut registrations = TopicRegistrations::default();
    let pinned_subscriber = |topic: &str, mode, external_id: &str| TopicSubscriber {
        room: "room".into(),
        participant_id: external_id.into(),
        topic: topic.into(),
        mode,
    };
    let mut omitted = Vec::new();
    for (index, (track_id, mode, local, remote_external, remote_source)) in [
        (
            "state",
            DataDelivery::Latest,
            "local-a",
            "remote-app-user",
            "opaque/server/remote-a",
        ),
        (
            "telemetry",
            DataDelivery::Unreliable,
            "local-b",
            "remote-app-user",
            "opaque/server/remote-b",
        ),
        (
            "Chat_orders",
            DataDelivery::Reliable,
            "local-c",
            "remote-app-user",
            "opaque/server/remote-c",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        registrations.publishers.push(publisher(track_id, mode));
        let revision = 2 + 2 * u64::try_from(index).unwrap();
        agent
            .command(AgentCommand::replace_desired(DesiredState {
                revision,
                connected: true,
                topics: registrations.clone(),
                ..Default::default()
            }))
            .unwrap();
        let publication = control.prepare_data(&mut agent);
        assert!(
            matches!(&publication.intent.as_ref().unwrap().action,Some(state::control_intent::Action::Publication(spec)) if spec.name==track_id)
        );
        control.install_publication(&mut agent, &publication, local);
        let remote_subscriber = pinned_subscriber(track_id, mode, remote_external);
        registrations.subscribers.push(remote_subscriber.clone());
        agent
            .command(AgentCommand::replace_desired(DesiredState {
                revision: revision + 1,
                connected: true,
                topics: registrations.clone(),
                ..Default::default()
            }))
            .unwrap();
        let receiving = control.subscribe(&mut agent, &remote_subscriber, remote_source);
        if index < 2 {
            for prepared in [&publication, &receiving] {
                omitted.push((
                    prepared.intent.as_ref().unwrap().resource,
                    control::data_channel(prepared),
                ));
            }
        }
    }
    assert_eq!(agent.snapshot().topics.publishers.len(), 3);
    assert_eq!(agent.snapshot().topics.subscribers.len(), 3);
    let retained = DesiredState {
        revision: 8,
        connected: true,
        topics: TopicRegistrations {
            publishers: vec![publisher("Chat_orders", DataDelivery::Reliable)],
            subscribers: vec![pinned_subscriber(
                "Chat_orders",
                DataDelivery::Reliable,
                "remote-app-user",
            )],
        },
        ..Default::default()
    };
    agent
        .command(AgentCommand::replace_desired(retained.clone()))
        .unwrap();
    let retirements: Vec<_> = omitted
        .iter()
        .map(|_| control.retirement(&mut agent))
        .collect();
    assert_eq!(
        retirements
            .iter()
            .map(|r| r.intent.as_ref().unwrap().resource)
            .collect::<BTreeSet<_>>(),
        omitted.iter().map(|(reference, _)| *reference).collect()
    );
    assert_eq!(agent.snapshot().topics.publishers.len(), 1);
    assert_eq!(agent.snapshot().topics.subscribers.len(), 1);
    assert_only_data_timers(&mut agent);
    for retirement in &retirements {
        control.retire(&mut agent, retirement);
    }
    let closed = (0..4)
        .map(|_| {
            let Effect::Rtc(RtcEffect::CloseDataChannel {
                generation: actual,
                channel,
            }) = next_without_data_timer(&mut agent)
            else {
                panic!("scoped close")
            };
            assert_eq!(actual, generation);
            channel
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        closed,
        omitted.iter().map(|(_, channel)| *channel).collect()
    );
    for channel in closed {
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
                generation,
                channel,
                reset_complete: true,
            }))
            .unwrap();
    }
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_only_data_timers(&mut agent);
    let before = agent.snapshot().clone();
    let mut invalid = retained.clone();
    invalid.revision = 6;
    invalid
        .topics
        .publishers
        .push(publisher("", DataDelivery::Latest));
    assert!(matches!(
        agent.command(AgentCommand::replace_desired(invalid)),
        Err(AgentError::InvalidConfiguration(
            ValidationError::Identifier { field: "track ID" }
        ))
    ));
    let mut duplicate = retained.clone();
    duplicate.revision = 6;
    duplicate
        .topics
        .subscribers
        .push(subscriber("Chat_orders", DataDelivery::Reliable));
    assert!(matches!(
        agent.command(AgentCommand::replace_desired(duplicate)),
        Err(AgentError::InvalidConfiguration(
            ValidationError::Duplicate { .. }
        ))
    ));
    let mut conflicting_delivery = retained;
    conflicting_delivery.revision = 6;
    conflicting_delivery
        .topics
        .publishers
        .push(publisher("Chat_orders", DataDelivery::Unreliable));
    assert!(matches!(
        agent.command(AgentCommand::replace_desired(conflicting_delivery)),
        Err(AgentError::InvalidConfiguration(
            ValidationError::Duplicate { .. }
        ))
    ));
    assert_eq!(agent.snapshot(), &before);
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn webrtc_owned_source_readiness_does_not_wait_for_discovery_completion() {
    let subscriber = subscriber("state", DataDelivery::Unreliable);
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let owner = receive_data_owner(&mut agent, &subscriber);
    let receiving = control.subscribe(&mut agent, &subscriber, webrtc_connection::REMOTE_SOURCE);
    data_record_input(
        &mut agent,
        generation,
        control::data_channel(&receiving),
        0,
        b"first",
    );
    assert_data_read(
        &mut agent,
        owner,
        &subscriber.participant_id,
        webrtc_connection::REMOTE_SOURCE,
        0,
        b"first",
    );
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert!(agent.snapshot().terminal_failure.is_none());
    assert!(
        drain_notifications(&mut agent)
            .iter()
            .all(|notification| !matches!(notification, Notification::Failure(_)))
    );
}

#[test]
fn accepted_room_roundtrip_preserves_owned_input_and_pinned_selector() {
    let mut agent = Agent::new(config()).unwrap();
    let ResourceResult::Publication { owner, slot, .. } = agent
        .resource(ResourceCommand::claim_publication(TrackSpec::Video {
            track_id: "camera".into(),
        }))
        .unwrap()
    else {
        panic!("publication owner");
    };
    let ResourceResult::PublicationInput { operation, .. } = agent
        .resource(ResourceCommand::AttachPublicationInput { owner })
        .unwrap()
    else {
        panic!("input lifetime");
    };
    let input = operation.input().unwrap();
    agent
        .resource(ResourceCommand::CompletePublicationInput {
            operation,
            result: Ok(()),
        })
        .unwrap();
    agent
        .resource(ResourceCommand::SetPublicationMuted { owner, muted: true })
        .unwrap();
    let ResourceResult::Owned { owner: receiver } = agent
        .resource(ResourceCommand::ClaimVideo {
            selector: TrackSelector {
                room: "main".into(),
                participant_id: "remote-device".into(),
                track_id: "camera".into(),
            },
        })
        .unwrap()
    else {
        panic!("pinned receiver owner");
    };
    let registered = agent.publication_input_state(input).unwrap();
    assert_eq!(registered.slot, slot);
    let pipe = agent.pipe_state(input).unwrap();
    assert_eq!(pipe.status, crate::ffi::PipeStatus::Available);
    let pinned = agent.video_subscription_state(receiver).unwrap().selector;
    let watch = agent
        .catalog_watch(
            "main".into(),
            crate::ffi::WatchConfig {
                limit: 7,
                cursor: vec![],
            },
        )
        .unwrap();
    while agent.next_effect_after_turn().is_some() {}

    let mut previous = None;
    for (index, room) in ["main", "breakout", "main"].into_iter().enumerate() {
        agent.command(AgentCommand::Join(room.into())).unwrap();
        if let Some((old_generation, _, _, _)) = previous.as_ref() {
            assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
            let mut closed = false;
            let mut delete = None;
            while let Some(effect) = agent.next_effect_after_turn() {
                match effect {
                    Effect::Rtc(RtcEffect::Close { generation }) => {
                        assert_eq!(generation, *old_generation);
                        closed = true;
                    }
                    Effect::Http(HttpEffect::Request {
                        operation, request, ..
                    }) => {
                        assert_eq!(request.method, HttpMethod::Delete);
                        delete = Some(operation);
                    }
                    _ => {}
                }
            }
            assert!(closed);
            assert_eq!(
                agent.publication_input_state(input),
                Some(registered.clone())
            );
            assert_eq!(agent.pipe_state(input), Some(pipe.clone()));
            agent
                .handle(HostEvent::Rtc(RtcEvent::Closed {
                    generation: *old_generation,
                }))
                .unwrap();
            agent
                .handle(HostEvent::Http(HttpEvent::Response {
                    operation: delete.expect("retire old admission"),
                    response: HttpResponse {
                        effective_uri: None,
                        status: 204,
                        headers: vec![],
                        body: vec![],
                    },
                }))
                .unwrap();
        }
        let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(&mut agent) else {
            panic!("fresh room offer");
        };
        let control = channel(400 + index as u64);
        agent
            .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
                generation,
                offer: webrtc_connection::OFFER.into(),
                resources: OfferResources {
                    reserved_mids: Vec::new(),
                    slots: vec![],
                    signaling_channel: control,
                    data_channels: vec![],
                },
            }))
            .unwrap();
        let (operation, request) = webrtc_request(&mut agent, generation);
        let requested: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(requested["room"], room);
        let mut response = control::response();
        let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        body["room_id"] = room.into();
        response.body = serde_json::to_vec(&body).unwrap();
        agent
            .handle(HostEvent::Http(HttpEvent::Response {
                operation,
                response: response.clone(),
            }))
            .unwrap();
        assert!(matches!(
            next_effect(&mut agent),
            Effect::Rtc(RtcEffect::ApplyAnswer { generation: actual, .. }) if actual == generation
        ));
        webrtc_connection::activate(&mut agent, generation, control);
        assert!(
            matches!(next_without_data_timer(&mut agent),Effect::Rtc(RtcEffect::AllocateMedia{generation:actual,allocations,..}) if actual==generation && allocations.len()==1 && allocations[0].slot==MediaSlot::LocalVideo(slot.clone()))
        );
        control::Control {
            generation,
            channel: control,
        }
        .authorize(&mut agent, 1);
        assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
        assert_eq!(agent.snapshot().room_id.as_deref(), Some(room));
        assert_eq!(
            agent.snapshot().accepted_join_revision,
            Some(index as u64 + 1)
        );
        assert_eq!(
            agent.publication_input_state(input),
            Some(registered.clone())
        );
        assert_eq!(agent.pipe_state(input), Some(pipe.clone()));
        let publication = agent.publication_state(owner).unwrap();
        assert!(publication.input_attached && !publication.closed);
        assert_eq!(publication.track_id, "camera");
        assert_eq!(
            publication.admission.connection_generation,
            Some(generation.get())
        );
        let subscription = agent.video_subscription_state(receiver).unwrap();
        assert!(!subscription.closed);
        assert_eq!(subscription.selector, pinned);
        let requests = webrtc_connection::catalog_requests(&mut agent, generation, control);
        let [request] = requests.as_slice() else {
            panic!("one replay of the pinned Watch, got {requests:?}");
        };
        assert_eq!(request.room, "main");
        assert!(request.cursor.is_empty());
        webrtc_connection::catalog_page(&mut agent, generation, control, request);
        let watch_state = agent.catalog_watch_state(watch).unwrap();
        assert_eq!(watch_state.room, "main");
        assert_eq!(watch_state.limit, 7);
        assert_eq!(watch_state.status, crate::ffi::WatchStatus::Live);
        if let Some((old_generation, old_control, old_operation, old_response)) = previous {
            let before = agent.snapshot().clone();
            for event in [
                HostEvent::Rtc(RtcEvent::Connected {
                    generation: old_generation,
                }),
                HostEvent::Rtc(RtcEvent::AnswerApplied {
                    generation: old_generation,
                    preparation: Ok(Default::default()),
                }),
                HostEvent::Http(HttpEvent::Response {
                    operation: old_operation,
                    response: old_response,
                }),
            ] {
                agent.handle(event).unwrap();
            }
            control::Control {
                generation: old_generation,
                channel: old_control,
            }
            .ownership(&mut agent, 1, 99, None);
            assert_eq!(agent.snapshot(), &before);
            assert_eq!(agent.pipe_state(input), Some(pipe.clone()));
            assert_eq!(
                agent.video_subscription_state(receiver).unwrap().selector,
                pinned
            );
        }
        previous = Some((generation, control, operation, response));
    }
}

#[test]
fn owned_input_attachment_is_exclusive_and_cleanup_is_lifetime_scoped() {
    use crate::ffi::{ErrorCode, PipeStatus};

    let mut agent = Agent::new(config()).unwrap();
    let ResourceResult::Publication { owner, slot, .. } = agent
        .resource(ResourceCommand::claim_publication(TrackSpec::Video {
            track_id: "camera".into(),
        }))
        .unwrap()
    else {
        panic!("publication lease");
    };
    let ResourceResult::PublicationInput { operation, state } = agent
        .resource(ResourceCommand::AttachPublicationInput { owner })
        .unwrap()
    else {
        panic!("input lease");
    };
    let input = operation.input().unwrap();
    assert_eq!(agent.publication_input_state(input), Some(state));
    assert_eq!(agent.pipe_state(input).unwrap().status, PipeStatus::Pending);
    agent
        .resource(ResourceCommand::CompletePublicationInput {
            operation: operation.clone(),
            result: Err(ErrorCode::Unsupported),
        })
        .unwrap();
    let failed = agent.pipe_state(input).unwrap();
    assert_eq!(failed.status, PipeStatus::Unavailable);
    let failed_input = agent.publication_state(owner).unwrap().input_error;
    assert_eq!(failed_input.as_ref().unwrap().code, ErrorCode::Unsupported);
    assert_eq!(
        agent.resource(ResourceCommand::CompletePublicationInput {
            operation: operation.clone(),
            result: Ok(()),
        }),
        Ok(ResourceResult::Superseded)
    );
    assert_eq!(agent.pipe_state(input), Some(failed));
    assert_eq!(
        agent.resource(ResourceCommand::AttachPublicationInput { owner }),
        Err(AgentError::InvalidResource(
            TrackResourceError::AlreadyOwned
        ))
    );
    let ResourceResult::PublicationInput {
        operation: newer, ..
    } = agent
        .resource(ResourceCommand::BeginPublicationInput {
            owner,
            input: crate::PublicationInputIntent::ConfigureCurrent,
            present: true,
            muted: None,
        })
        .unwrap()
    else {
        panic!("registration work");
    };
    assert_eq!(newer.input(), Some(input));
    assert_ne!(operation, newer);
    let retry = agent.pipe_state(input).unwrap();
    assert_eq!(retry.status, PipeStatus::Pending);
    assert_eq!(
        agent.publication_state(owner).unwrap().input_error,
        failed_input
    );
    agent
        .resource(ResourceCommand::CompletePublicationInput {
            operation: newer.clone(),
            result: Ok(()),
        })
        .unwrap();
    let available = agent.pipe_state(input).unwrap();
    assert_eq!(available.status, PipeStatus::Available);
    assert_eq!(agent.publication_state(owner).unwrap().input_error, None);
    agent
        .resource(ResourceCommand::SetPublicationMuted { owner, muted: true })
        .unwrap();
    assert_eq!(agent.pipe_state(input), Some(available));
    let publication = agent.publication_state(owner).unwrap();
    assert!(!publication.forwarding_requested);
    assert_eq!(
        publication.admission.status,
        crate::ffi::PublicationAdmissionStatus::Pending
    );
    assert_eq!(publication.configuration.error, None);
    let ResourceResult::PublicationInput {
        operation: detached,
        ..
    } = agent
        .resource(ResourceCommand::DetachPublicationInput { input })
        .unwrap()
    else {
        panic!("detach work");
    };
    assert_eq!(detached.input(), None);
    assert_eq!(agent.publication_input_state(input), None);
    assert_eq!(agent.pipe_state(input), None);
    assert_eq!(
        agent.resource(ResourceCommand::CompletePublicationInput {
            operation: newer,
            result: Ok(()),
        }),
        Ok(ResourceResult::Superseded)
    );
    let ResourceResult::PublicationInput {
        operation: replacement,
        ..
    } = agent
        .resource(ResourceCommand::AttachPublicationInput { owner })
        .unwrap()
    else {
        panic!("replacement lease");
    };
    let replacement = replacement.input().unwrap();
    assert_ne!(replacement, input);
    assert_eq!(
        agent.resource(ResourceCommand::DetachPublicationInput { input }),
        Ok(ResourceResult::Superseded)
    );
    assert!(agent.publication_input_state(replacement).is_some());
    assert!(agent.is_publishing(&MediaSlot::LocalVideo(slot)));
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    assert_eq!(agent.publication_input_state(replacement), None);
    assert_eq!(agent.pipe_state(replacement), None);
    assert_eq!(
        agent.resource(ResourceCommand::DetachPublicationInput { input: replacement }),
        Ok(ResourceResult::Superseded)
    );
}

#[test]
fn owned_publications_reconcile_without_legacy_lifetime_binding_or_cross_owner_cleanup() {
    let configuration = config();
    let mut agent = Agent::new(configuration).unwrap();
    let spec = TrackSpec::Video {
        track_id: "camera".into(),
    };
    let ResourceResult::Publication {
        owner,
        slot,
        after_generation,
    } = agent
        .resource(ResourceCommand::claim_publication(spec.clone()))
        .unwrap()
    else {
        panic!("publication lease")
    };
    assert_eq!(slot, "v0");
    assert_eq!(after_generation, None);
    let sender = MediaSlot::LocalVideo(slot.clone());
    assert!(agent.is_publishing(&sender));
    let state = agent.publication_state(owner).unwrap();
    assert_eq!(
        state.admission.status,
        ffi::PublicationAdmissionStatus::Pending
    );
    assert_eq!(state.configuration.desired_revision, 1);
    assert_eq!(state.configuration.accepted_revision, 1);
    assert!(!state.input_attached);
    assert!(!state.forwarding_requested);
    agent
        .resource(ResourceCommand::UpdatePublication {
            owner,
            present: true,
        })
        .unwrap();
    assert!(agent.is_publishing(&sender));
    assert_eq!(
        agent.resource(ResourceCommand::claim_publication(spec)),
        Err(AgentError::InvalidResource(
            TrackResourceError::AlreadyOwned
        ))
    );
    let legacy = DesiredState {
        revision: 1,
        publications: vec![PublicationIntent {
            slot: slot.clone(),
            kind: MediaKind::Video,
            track_id: "legacy".into(),
            active: true,
        }],
        ..DesiredState::default()
    };
    assert_eq!(
        agent.command(AgentCommand::replace_desired(legacy)),
        Err(AgentError::InvalidResource(
            TrackResourceError::AlreadyOwned
        ))
    );
    assert!(agent.is_publishing(&sender));
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    assert!(!agent.is_publishing(&sender));
    let ResourceResult::Publication {
        owner: next,
        slot: reused,
        after_generation: next_generation,
    } = agent
        .resource(ResourceCommand::claim_publication(TrackSpec::Video {
            track_id: "screen".into(),
        }))
        .unwrap()
    else {
        panic!("replacement lease")
    };
    assert_eq!(reused, slot);
    assert_eq!(next_generation, None);
    assert_ne!(next, owner);
    agent
        .resource(ResourceCommand::UpdatePublication {
            owner: next,
            present: true,
        })
        .unwrap();
    assert_eq!(
        agent.resource(ResourceCommand::UpdatePublication {
            owner,
            present: false
        }),
        Err(AgentError::InvalidResource(TrackResourceError::Released))
    );
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    assert!(agent.is_publishing(&sender));
}

#[test]
fn owned_publication_replacement_ends_the_lifetime_but_input_loss_does_not() {
    let mut agent = Agent::new(config()).unwrap();
    let camera = TrackSpec::Video {
        track_id: "camera".into(),
    };
    let ResourceResult::Publication {
        owner,
        slot,
        after_generation,
    } = agent
        .resource(ResourceCommand::claim_publication(camera))
        .unwrap()
    else {
        panic!("camera owner")
    };
    assert_eq!(after_generation, None);
    assert!(agent.is_publishing(&MediaSlot::LocalVideo(slot.clone())));

    let (mut agent, media) = webrtc_media::connected_with(
        agent,
        DesiredState {
            revision: 1,
            connected: true,
            ..Default::default()
        },
        0,
    );
    let control = &media.control;
    let generation = control.generation;
    let admitted = agent.publication_state(owner).unwrap();
    assert_eq!(
        admitted.admission.status,
        ffi::PublicationAdmissionStatus::Admitted
    );
    assert!(admitted.admission.publication_id.is_some());
    assert_eq!(
        admitted.admission.connection_generation,
        Some(generation.get())
    );
    assert!(!admitted.input_attached);
    assert!(!admitted.admission.evaluation_pending);
    assert_eq!(admitted.admission.demand, ffi::PublicationDemand::Idle);
    assert_eq!(
        admitted.admission.execution,
        ffi::PublicationExecution::Installed
    );
    agent.resource(ResourceCommand::Release { owner }).unwrap();
    assert!(agent.publication_state(owner).is_err());
    let retired = control.retirement(&mut agent);
    assert_eq!(
        webrtc_media::resource(&retired),
        webrtc_media::resource(&media.publication)
    );
    assert_only_data_timers(&mut agent);

    let ResourceResult::Publication {
        owner: replacement,
        slot: reused,
        after_generation,
    } = agent
        .resource(ResourceCommand::claim_publication(TrackSpec::Video {
            track_id: "screen".into(),
        }))
        .unwrap()
    else {
        panic!("screen owner")
    };
    assert_eq!(reused, slot);
    assert_ne!(replacement, owner);
    assert_eq!(after_generation, None);
    assert!(
        agent.next_effect_after_turn().is_none(),
        "replacement waits for the old owned cutoff"
    );
    control.retire(&mut agent, &retired);
    let operations = webrtc_media::finish_retirements(&mut agent, generation, &["lv0"], &[]);
    let assigned = SlotBinding {
        slot: MediaSlot::LocalVideo(reused),
        mid: "fresh-sender".into(),
        media_index: 5,
        kind: MediaKind::Video,
        direction: MediaDirection::SendOnly,
    };
    webrtc_media::finish_allocation(&mut agent, generation, assigned, &["lv0"], &[]);
    let fresh = webrtc_media::next(&mut agent, control);
    assert!(webrtc_media::resource(&fresh) > webrtc_media::resource(&retired));
    assert_eq!(webrtc_media::binding(&fresh).mid, "fresh-sender");
    assert_eq!(
        agent
            .publication_state(replacement)
            .unwrap()
            .admission
            .status,
        ffi::PublicationAdmissionStatus::Pending,
        "prepared transport and emitted intent are not admission"
    );
    webrtc_media::publish(
        &mut agent,
        control,
        &fresh,
        MediaKind::Video,
        "screen",
        "replacement-screen-source",
    );
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation: operations[0],
            slots: Vec::new(),
            outcome: crate::client_sdp::ApplyOutcome::Applied,
            preparation: Ok(Default::default()),
        }))
        .unwrap();
    assert_only_data_timers(&mut agent);
    for present in [false, true] {
        agent
            .resource(ResourceCommand::UpdatePublication {
                owner: replacement,
                present,
            })
            .unwrap();
        assert!(agent.is_publishing(&MediaSlot::LocalVideo(slot.clone())));
        let observed = agent.publication_state(replacement).unwrap();
        assert_eq!(
            observed.admission.status,
            ffi::PublicationAdmissionStatus::Admitted
        );
        assert_eq!(
            observed.admission.publication_id.as_deref(),
            Some("replacement-screen-source")
        );
        assert_eq!(observed.configuration.desired_revision, 1);
        assert!(
            agent.next_effect_after_turn().is_none(),
            "input availability must not mutate the admitted declaration"
        );
    }
    agent
        .resource(ResourceCommand::Release { owner: replacement })
        .unwrap();
    let withdrawn = control.retirement(&mut agent);
    assert_eq!(
        webrtc_media::resource(&withdrawn),
        webrtc_media::resource(&fresh)
    );
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert_only_data_timers(&mut agent);
}

#[test]
fn owned_data_declaration_rejects_duplicate_modes_before_allocating_an_owner() {
    let mut agent = Agent::new(config()).unwrap();
    assert_eq!(
        agent.resource(ResourceCommand::DeclareDataPublication {
            spec: TrackSpec::Video {
                track_id: "not-data".into(),
            },
        }),
        Err(AgentError::InvalidResource(TrackResourceError::WrongKind))
    );
    let first = TrackSpec::Data {
        track_id: "same-label".into(),
        delivery: DataDelivery::Reliable,
    };
    let ResourceResult::Owned { owner } = agent
        .resource(ResourceCommand::DeclareDataPublication { spec: first })
        .unwrap()
    else {
        panic!("data publication")
    };
    assert_eq!(owner, 1);
    assert_eq!(
        agent.resource(ResourceCommand::DeclareDataPublication {
            spec: TrackSpec::Data {
                track_id: "same-label".into(),
                delivery: DataDelivery::Latest,
            },
        }),
        Err(AgentError::InvalidResource(
            TrackResourceError::AlreadyOwned
        ))
    );
    let ResourceResult::Owned { owner: next } = agent
        .resource(ResourceCommand::DeclareDataPublication {
            spec: TrackSpec::Data {
                track_id: "another-label".into(),
                delivery: DataDelivery::Latest,
            },
        })
        .unwrap()
    else {
        panic!("data publication")
    };
    assert_eq!(next, owner + 1);
}

#[test]
fn owned_publication_budget_is_shared_and_rejections_do_not_allocate_owners() {
    let mut agent = Agent::new(config()).unwrap();
    let mut media_owners = Vec::new();
    for index in 0..32 {
        let spec = if index % 2 == 0 {
            TrackSpec::Video {
                track_id: format!("media-{index}"),
            }
        } else {
            TrackSpec::Audio {
                track_id: format!("media-{index}"),
            }
        };
        let ResourceResult::Publication { owner, .. } = agent
            .resource(ResourceCommand::claim_publication(spec))
            .unwrap()
        else {
            panic!("media publication")
        };
        media_owners.push(owner);
    }
    let mut data_owners = Vec::new();
    for index in 0..32 {
        let spec = TrackSpec::Data {
            track_id: format!("data-{index}"),
            delivery: DataDelivery::Reliable,
        };
        let ResourceResult::Owned { owner } = agent
            .resource(ResourceCommand::DeclareDataPublication { spec })
            .unwrap()
        else {
            panic!("data publication")
        };
        data_owners.push(owner);
    }
    assert_eq!(
        agent.resource(ResourceCommand::claim_publication(TrackSpec::Video {
            track_id: "over-capacity-media".into(),
        })),
        Err(AgentError::InvalidResource(
            TrackResourceError::PublicationCapacityExceeded
        ))
    );
    let rejected = TrackSpec::Data {
        track_id: "over-capacity".into(),
        delivery: DataDelivery::Latest,
    };
    assert_eq!(
        agent.resource(ResourceCommand::DeclareDataPublication {
            spec: rejected.clone(),
        }),
        Err(AgentError::InvalidResource(
            TrackResourceError::PublicationCapacityExceeded
        ))
    );
    agent
        .resource(ResourceCommand::Release {
            owner: media_owners[0],
        })
        .unwrap();
    let ResourceResult::Owned { owner: replacement } = agent
        .resource(ResourceCommand::DeclareDataPublication { spec: rejected })
        .unwrap()
    else {
        panic!("replacement data publication")
    };
    assert_eq!(replacement, data_owners[31] + 1);
    agent
        .resource(ResourceCommand::Release {
            owner: media_owners[1],
        })
        .unwrap();
    agent
        .resource(ResourceCommand::Release {
            owner: media_owners[0],
        })
        .unwrap();
    let ResourceResult::Owned { owner: next } = agent
        .resource(ResourceCommand::DeclareDataPublication {
            spec: TrackSpec::Data {
                track_id: "after-stale-release".into(),
                delivery: DataDelivery::Unreliable,
            },
        })
        .unwrap()
    else {
        panic!("next declaration")
    };
    assert_eq!(next, replacement + 1);
}

#[test]
fn owned_receive_uses_transport_deduplication_and_last_owner_registration_lifetime() {
    let subscriber = subscriber("events", DataDelivery::Unreliable);
    let (mut agent, control) = control::joining(TopicRegistrations {
        publishers: vec![],
        subscribers: vec![subscriber.clone()],
    });
    control.activate(&mut agent);
    let generation = control.generation;
    let receiving = control.subscribe(&mut agent, &subscriber, webrtc_connection::REMOTE_SOURCE);
    let channel = control::data_channel(&receiving);
    let spec = TrackSpec::Data {
        track_id: "events".into(),
        delivery: DataDelivery::Unreliable,
    };
    let mut owners = Vec::new();
    for _ in 0..3 {
        let ResourceResult::Owned { owner } = agent
            .resource(ResourceCommand::ReceiveData {
                spec: spec.clone(),
                source: TrackSelector {
                    room: "room".into(),
                    participant_id: "remote-app-user".into(),
                    track_id: "events".into(),
                },
            })
            .unwrap()
        else {
            panic!("receive lease")
        };
        owners.push(owner);
    }
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 2,
            connected: true,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(agent.snapshot().topics.subscribers.len(), 1);
    assert!(agent.next_effect_after_turn().is_none());
    drain_notifications(&mut agent);
    let remote = webrtc_connection::REMOTE_SOURCE.to_string();
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: b"not RTP".to_vec(),
        }))
        .unwrap();
    for owner in &owners {
        assert_eq!(
            agent
                .resource(ResourceCommand::ReadData { owner: *owner })
                .unwrap(),
            ResourceResult::Event { event: None }
        );
    }
    for _ in 0..2 {
        data_record_input(&mut agent, generation, channel, 0, &[255, 0]);
    }
    let notifications = drain_notifications(&mut agent);
    assert_eq!(notifications.iter().filter(|notification| matches!(notification, Notification::DataReady { owners: ready } if ready == &owners[..])).count(), 1);
    for owner in &owners {
        assert_eq!(
            agent
                .resource(ResourceCommand::ReadData { owner: *owner })
                .unwrap(),
            ResourceResult::Event {
                event: Some(DataEvent::Message {
                    participant_id: "remote-app-user".into(),
                    track_id: "events".into(),
                    publication_id: remote.clone(),
                    delivery: crate::ffi::DataDelivery::Unreliable,
                    sequence: 0,
                    data: vec![255, 0],
                })
            }
        );
        assert_eq!(
            agent
                .resource(ResourceCommand::ReadData { owner: *owner })
                .unwrap(),
            ResourceResult::Event { event: None }
        );
    }
    for owner in &owners[..2] {
        agent
            .resource(ResourceCommand::Release { owner: *owner })
            .unwrap();
        assert_eq!(agent.snapshot().topics.subscribers.len(), 1);
    }
    agent
        .resource(ResourceCommand::Release { owner: owners[2] })
        .unwrap();
    assert!(agent.snapshot().topics.subscribers.is_empty());
    let retirement = control.retirement(&mut agent);
    assert_eq!(
        retirement.intent.as_ref().unwrap().resource,
        receiving.intent.as_ref().unwrap().resource
    );
    assert_only_data_timers(&mut agent);
    control.retire(&mut agent, &retirement);
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::CloseDataChannel {
            generation,
            channel
        })
    );
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
            generation,
            channel,
            reset_complete: true,
        }))
        .unwrap();
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert_only_data_timers(&mut agent);
}

#[test]
fn logical_payload_replacement_preserves_receivers_and_waits_for_reset_to_reuse_sid() {
    use pulsebeam_proto::state;
    let pinned = |external_id: &str| TopicSubscriber {
        room: "room".into(),
        participant_id: external_id.into(),
        topic: "state".into(),
        mode: DataDelivery::Unreliable,
    };
    let left_subscriber = pinned("left");
    let right_subscriber = pinned("right");
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let left_owner = receive_data_owner(&mut agent, &left_subscriber);
    let left = control.subscribe(&mut agent, &left_subscriber, "left");
    let left_channel = control::data_channel(&left);
    let right_owner = receive_data_owner(&mut agent, &right_subscriber);
    let right = control.subscribe(&mut agent, &right_subscriber, "right");
    let right_channel = control::data_channel(&right);
    agent
        .command(AgentCommand::RenewAuthorization(
            "surviving-credential".into(),
        ))
        .unwrap();
    let Effect::Http(HttpEffect::Request {
        operation: renewal,
        request,
        ..
    }) = next_without_data_timer(&mut agent)
    else {
        panic!("PATCH")
    };
    assert_eq!(request.method, HttpMethod::Patch);
    drain_notifications(&mut agent);
    data_record_input(&mut agent, generation, right_channel, 7, b"before");
    assert_data_read(&mut agent, right_owner, "right", "right", 7, b"before");
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
            generation,
            channel: left_channel,
            reset_complete: true,
        }))
        .unwrap();
    let Effect::Rtc(RtcEffect::CreateDataChannel {
        channel: retry,
        specification,
        ..
    }) = next_without_data_timer(&mut agent)
    else {
        panic!("restart after reset")
    };
    assert_ne!(retry, left_channel);
    assert_eq!(
        specification.negotiated_id.map(u32::from),
        Some(control::data_binding(&left).stream_id)
    );
    let retired = control.retirement(&mut agent);
    assert_eq!(
        retired.intent.as_ref().unwrap().resource,
        left.intent.as_ref().unwrap().resource
    );
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    assert_eq!(agent.snapshot().generation, Some(generation));
    assert!(agent.snapshot().terminal_failure.is_none());
    drain_notifications(&mut agent);
    data_record_input(&mut agent, generation, left_channel, 0, b"late");
    data_record_input(&mut agent, generation, right_channel, 7, b"before");
    assert_eq!(
        agent
            .resource(ResourceCommand::ReadData { owner: left_owner })
            .unwrap(),
        ResourceResult::Event { event: None }
    );
    assert_eq!(
        agent
            .resource(ResourceCommand::ReadData { owner: right_owner })
            .unwrap(),
        ResourceResult::Event { event: None }
    );
    data_record_input(&mut agent, generation, right_channel, 8, b"after");
    assert_data_read(&mut agent, right_owner, "right", "right", 8, b"after");
    let new_source = "right-replacement";
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation: renewal,
            response: HttpResponse {
                effective_uri: None,
                status: 204,
                headers: vec![HttpHeader {
                    name: "ETag".into(),
                    value: "\"auth-2\"".into(),
                }],
                body: vec![],
            },
        }))
        .unwrap();
    control.authorize(&mut agent, 2);
    let state::datagram::Request::SourceLookup(query) = control.next(&mut agent) else {
        panic!("left lookup")
    };
    assert_eq!(query.source.as_ref().unwrap().participant_id, "left");
    control.lookup(
        &mut agent,
        query,
        state::control_source_lookup_result::Outcome::Absent(true),
    );
    let track = control.lookup_data(&mut agent, &right_subscriber, new_source);
    control.retire(&mut agent, &retired);
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::CloseDataChannel {
            generation,
            channel: right_channel
        })
    );
    drain_notifications(&mut agent);
    data_record_input(&mut agent, generation, right_channel, 9, b"stale");
    assert!(drain_notifications(&mut agent).is_empty());
    let prepared = control.prepare_channel(&mut agent);
    let replacement_channel = prepared.0;
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::CloseDataChannel {
            generation,
            channel: retry
        })
    );
    let retirement = control.retirement(&mut agent);
    assert_eq!(
        retirement.intent.as_ref().unwrap().resource,
        right.intent.as_ref().unwrap().resource
    );
    control.retire(&mut agent, &retirement);
    let replacement = control.installation(&mut agent, prepared);
    assert_ne!(
        replacement.intent.as_ref().unwrap().resource,
        right.intent.as_ref().unwrap().resource
    );
    control.install(&mut agent, &replacement, 1, track);
    assert_ne!(replacement_channel, right_channel);
    assert_ne!(
        control::data_binding(&replacement).stream_id,
        control::data_binding(&right).stream_id,
        "the replacement cannot use the SID before the old channel resets"
    );
    drain_notifications(&mut agent);
    data_record_input(&mut agent, generation, replacement_channel, 0, b"fresh");
    assert_eq!(
        agent
            .resource(ResourceCommand::ReadData { owner: right_owner })
            .unwrap(),
        ResourceResult::Event {
            event: Some(DataEvent::Discontinuity {
                participant_id: "right".into(),
                previous_publication_id: "right".into(),
                publication_id: new_source.into(),
            }),
        }
    );
    assert_data_read(&mut agent, right_owner, "right", new_source, 0, b"fresh");
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
            generation,
            channel: right_channel,
            reset_complete: true,
        }))
        .unwrap();
    data_record_input(
        &mut agent,
        generation,
        replacement_channel,
        1,
        b"after reset",
    );
    assert_data_read(
        &mut agent,
        right_owner,
        "right",
        new_source,
        1,
        b"after reset",
    );
    assert_only_data_timers(&mut agent);
    agent
        .command(AgentCommand::replace_desired(DesiredState {
            revision: 3,
            ..Default::default()
        }))
        .unwrap();
    assert_eq!(
        next_without_data_timer(&mut agent),
        Effect::Rtc(RtcEffect::Close { generation })
    );
    let Effect::Http(HttpEffect::Request { request, .. }) = next_without_data_timer(&mut agent)
    else {
        panic!("DELETE")
    };
    assert_eq!(request.method, HttpMethod::Delete);
    assert!(
        request
            .headers
            .iter()
            .any(|header| header.name == "Authorization"
                && header.value == "Bearer surviving-credential"),
        "payload closure must not cancel the root renewal"
    );
}

#[test]
fn explicit_disconnect_fences_admitted_data_records() {
    let (mut agent, control, publication) = control::publisher(DataDelivery::Latest);
    let generation = control.generation;
    let declaration = TrackSpec::Data {
        track_id: "state".into(),
        delivery: DataDelivery::Latest,
    };
    agent.send_data(declaration, vec![42; 1037]).unwrap();
    let (operation, channel, _) = next_data_record(&mut agent);
    assert_eq!(channel, control::data_channel(&publication));
    agent.command(AgentCommand::Disconnect).unwrap();
    acknowledge_send(&mut agent, generation, channel, operation);
    let mut closed = false;
    let mut delete = None;
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            Effect::Rtc(RtcEffect::Close { generation: old }) if old == generation => closed = true,
            Effect::Http(HttpEffect::Request {
                operation, request, ..
            }) if request.method == HttpMethod::Delete => {
                assert!(delete.replace(operation).is_none());
            }
            Effect::DataChannel(DataChannelEffect::Send {
                channel: output, ..
            }) if output == channel => {
                panic!("retired channel still emitted DATA records")
            }
            _ => {}
        }
    }
    assert!(closed);
    assert!(delete.is_some());
    assert_eq!(agent.snapshot().connection, ConnectionState::Closing);
}
