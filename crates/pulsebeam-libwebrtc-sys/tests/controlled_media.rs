//! Safe-public-API qualification of the controlled encoded-input media path.
#[path = "support/isolated.rs"]
mod isolated;
#[path = "support/mixed_h264.rs"]
mod mixed_h264;

use native_test_support::{CallbackCount, CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::atomic::Ordering,
    time::Duration,
};

#[allow(
    clippy::disallowed_types,
    reason = "serialize process-wide controlled-world tests even after a test panics"
)]
static CONTROLLED_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

const OPUS: [&[u8]; 2] = [
    include_bytes!("fixtures/simulation-tone-440.opus"),
    include_bytes!("fixtures/simulation-tone-880.opus"),
];
const VP8: [&[u8]; 2] = [
    include_bytes!("fixtures/simulation-red.vp8"),
    include_bytes!("fixtures/simulation-blue.vp8"),
];

// Keep every logical SDP field and candidate attribute. Only credential and
// certificate values are excluded from replay, not codec/stream negotiation,
// addresses, ports, priorities, or the timing of candidate observations.
fn normalized_candidate(candidate: &str) -> String {
    let mut credential = false;
    candidate
        .split_whitespace()
        .map(|field| {
            if credential {
                credential = false;
                "[secret]"
            } else {
                credential = matches!(field, "ufrag" | "pwd");
                field
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalized_sdp(sdp: &str) -> String {
    sdp.lines()
        .map(|line| {
            if let Some((prefix, _)) = line.split_once(':')
                && matches!(prefix, "a=ice-ufrag" | "a=ice-pwd")
            {
                return format!("{prefix}:[secret]");
            }
            if let Some(fingerprint) = line.strip_prefix("a=fingerprint:") {
                let algorithm = fingerprint.split_whitespace().next().unwrap_or("");
                return format!("a=fingerprint:{algorithm} [secret]");
            }
            if let Some(candidate) = line.strip_prefix("a=candidate:") {
                return format!("a=candidate:{}", normalized_candidate(candidate));
            }
            line.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Observed<T> {
    peer: usize,
    id: String,
    observed_at: Duration,
    frame: T,
}

struct Endpoint {
    session: Session<ManagedRuntime>,
    peer: SessionPeerId,
}

impl Endpoint {
    fn new(mut session: Session<ManagedRuntime>) -> Self {
        let peer = session.create_peer(Default::default()).unwrap();
        Self { session, peer }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Trace {
    events: Vec<String>,
    messages: Vec<(usize, DataChannelMessage)>,
    audio: Vec<Observed<DecodedAudioFrame>>,
    video: Vec<Observed<VideoFrame>>,
    encoded_video: Vec<(usize, EncodedReceivedVideoFrame)>,
    encoded_audio: Vec<(usize, EncodedAudioFrame)>,
}

#[derive(Default)]
struct WireCapture {
    extensions: Vec<(i32, String)>,
    streams: Vec<(String, u32)>,
    packets: Vec<Vec<u8>>,
}

#[derive(Default)]
struct Observations {
    impaired: bool,
    link_sequence: u64,
    pending_packets: Vec<(Duration, u64, bool)>,
    retired: bool,
    gathered: [bool; 2],
    operations: Vec<(usize, OperationCompletion)>,
    stats: Vec<(usize, PeerStatsSnapshot)>,
    terminal_operations: Vec<(usize, OperationId)>,
    audio: Vec<(usize, SessionReceiverId)>,
    video: Vec<(usize, SessionReceiverId)>,
    encoded_video_only: bool,
    sender_only_simulcast_answer: bool,
    capture_wire: bool,
    wire: WireCapture,
    encoded_video: Vec<(usize, SessionReceiverId)>,
    channels: Vec<(usize, SessionChannelId)>,
    trace: Trace,
}

impl Observations {
    fn step(
        &mut self,
        world: &ControlledWorld,
        network: &ControlledSimulatedNetwork,
        peers: &mut [Endpoint; 2],
        media: bool,
    ) {
        let now = world.now();
        let pump = world.pump(512);
        assert!(pump.dispatched <= 512);
        assert_eq!(world.now(), now, "pumping advanced virtual time");
        for _ in 0..256 {
            let Some(packet) = network.next_packet() else {
                break;
            };
            if self.capture_wire && packet.kind == OutboundKind::Udp {
                self.wire.packets.push(packet.payload.clone());
            }
            if self.impaired && !self.retired {
                self.link_sequence += 1;
                let sequence = self.link_sequence;
                // Fixed-seed external fixture policy, not a library policy.
                let random = sequence.wrapping_mul(6364136223846793005).wrapping_add(159);
                if sequence.is_multiple_of(23) {
                    network.drop_packet(packet.id).unwrap();
                    self.trace
                        .events
                        .push(format!("{}:link:{sequence}:drop", now.as_micros()));
                } else {
                    let deadline = now + Duration::from_millis(5 + (random >> 32) % 26);
                    self.pending_packets
                        .push((deadline, packet.id, sequence.is_multiple_of(13)));
                    self.trace.events.push(format!(
                        "{}:link:{sequence}:schedule:{}",
                        now.as_micros(),
                        deadline.as_micros()
                    ));
                }
                continue;
            }
            match network.deliver(packet.id) {
                Ok(()) => {}
                Err(NetworkError::DestinationUnavailable) if self.retired => {
                    // Close may emit RTCP BYE/transport shutdown traffic before
                    // tearing down its destination socket. This disposition
                    // is observable, but must not resurrect a retired decoder.
                    self.trace
                        .events
                        .push(format!("{}:network:retired-destination", now.as_micros()));
                }
                Err(error) => panic!("live network delivery failed: {error:?}"),
            }
        }
        self.pending_packets
            .sort_by_key(|(deadline, id, _)| (*deadline, std::cmp::Reverse(*id)));
        while self
            .pending_packets
            .first()
            .is_some_and(|(deadline, _, _)| *deadline <= now)
        {
            let (_, id, duplicate) = self.pending_packets.remove(0);
            if self.retired {
                network.drop_packet(id).unwrap();
            } else {
                if duplicate {
                    network.deliver_copy(id).unwrap();
                    self.trace
                        .events
                        .push(format!("{}:link:duplicate", now.as_micros()));
                }
                network.deliver(id).unwrap();
            }
        }
        for (who, Endpoint { session, peer }) in peers.iter_mut().enumerate() {
            while let Some(event) = session.try_peer_event(*peer).unwrap() {
                let description = match event {
                    SessionEvent::Stats(snapshot) => {
                        let description = format!("stats:{:?}", snapshot.operation_id);
                        self.stats.push((who, snapshot));
                        description
                    }
                    SessionEvent::OperationComplete(result) => {
                        let status = match &result.result {
                            Ok(Some(description)) => format!(
                                "ok:{:?}:{}",
                                description.kind,
                                normalized_sdp(&description.sdp)
                            ),
                            Ok(None) => "ok:none".to_owned(),
                            Err(error) => format!("error:{:?}:{}", error.kind, error.message),
                        };
                        let description = format!("operation:{:?}:{status}", result.operation_id);
                        assert!(
                            !self
                                .terminal_operations
                                .contains(&(who, result.operation_id)),
                            "duplicate terminal operation"
                        );
                        self.terminal_operations.push((who, result.operation_id));
                        self.operations.push((who, result));
                        description
                    }
                    SessionEvent::IceGatheringStateChanged(state) => {
                        self.gathered[who] = state == IceGatheringState::Complete;
                        format!("gathering:{state:?}")
                    }
                    SessionEvent::ConnectionStateChanged(state) => {
                        format!("connection:{state:?}")
                    }
                    SessionEvent::IceConnectionStateChanged(state) => {
                        format!("ice-connection:{state:?}")
                    }
                    SessionEvent::StandardizedIceConnectionStateChanged(state) => {
                        format!("standardized-ice-connection:{state:?}")
                    }
                    SessionEvent::SignalingStateChanged(state) => {
                        format!("signaling:{state:?}")
                    }
                    SessionEvent::Track { receiver, .. } => {
                        let id = String::from_utf8(session.receiver_native_id(receiver).unwrap())
                            .unwrap();
                        match session.receiver_media_type(receiver).unwrap() {
                            MediaType::Video if self.encoded_video_only => {
                                session.attach_encoded_video(receiver).unwrap();
                                self.encoded_video.push((who, receiver));
                            }
                            MediaType::Video => {
                                let caller = std::thread::current().id();
                                session
                                    .attach_raw_and_encoded_video_with_observers(
                                        receiver,
                                        move |_| assert_eq!(std::thread::current().id(), caller),
                                        move |_| assert_eq!(std::thread::current().id(), caller),
                                    )
                                    .unwrap();
                                self.encoded_video.push((who, receiver));
                                self.video.push((who, receiver));
                            }
                            MediaType::Audio => {
                                session.attach_pcm(receiver).unwrap();
                                self.audio.push((who, receiver));
                            }
                            other => panic!("unexpected track: {other:?}"),
                        }
                        format!("track:{id}")
                    }
                    SessionEvent::TrackRemoved { receiver } => {
                        let id = String::from_utf8(session.receiver_native_id(receiver).unwrap())
                            .unwrap();
                        format!("removed:{id}")
                    }
                    SessionEvent::IceConnectionReceivingChanged(value) => {
                        format!("ice-receiving:{value}")
                    }
                    SessionEvent::DataChannelMessage(message) => {
                        format!(
                            "channel-message:{}:{:?}:{:?}:{:?}",
                            message.datachannel_id,
                            message.direction,
                            message.label,
                            message.message
                        )
                    }
                    SessionEvent::DataChannel { channel, .. } => {
                        self.channels.push((who, channel));
                        "channel".into()
                    }
                    SessionEvent::Closed => "closed".into(),
                    SessionEvent::IceCandidate(candidate) => format!(
                        "candidate:{}:{}:{}",
                        candidate.sdp_mid,
                        candidate.sdp_mline_index,
                        normalized_candidate(&candidate.candidate)
                    ),
                    SessionEvent::IceCandidateRemoved(candidate) => format!(
                        "candidate-removed:{}:{}:{}",
                        candidate.sdp_mid,
                        candidate.sdp_mline_index,
                        normalized_candidate(&candidate.candidate)
                    ),
                    SessionEvent::NegotiationNeeded { event_id } => {
                        format!("negotiation-needed:{event_id}")
                    }
                    SessionEvent::RenegotiationNeeded => "renegotiation-needed".into(),
                    other => panic!("unexpected peer event: {other:?}"),
                };
                self.trace
                    .events
                    .push(format!("{}:{who}:{description}", now.as_micros()));
            }
        }
        for (who, channel) in &self.channels {
            while let Some(event) = peers[*who].session.try_channel_event(*channel).unwrap() {
                if let DataChannelEvent::Message(message) = &event {
                    self.trace.messages.push((*who, message.clone()));
                }
                self.trace
                    .events
                    .push(format!("{}:{who}:data:{event:?}", now.as_micros()));
            }
        }
        if media {
            for &(who, receiver) in &self.encoded_video {
                while let Some(frame) = peers[who].session.try_video_frame(receiver).unwrap() {
                    self.trace.encoded_video.push((who, frame));
                }
            }
            for &(who, receiver) in &self.audio {
                let session = &mut peers[who].session;
                if let Some(frame) = session.try_pcm_frame(receiver).unwrap() {
                    let id =
                        String::from_utf8(session.receiver_native_id(receiver).unwrap()).unwrap();
                    self.trace.audio.push(Observed {
                        peer: who,
                        id,
                        observed_at: now,
                        frame,
                    });
                }
            }
            for &(who, receiver) in &self.video {
                let session = &peers[who].session;
                assert!(!session.raw_video_observer_failed(receiver).unwrap());
                assert!(!session.encoded_video_observer_failed(receiver).unwrap());
                for _ in 0..4 {
                    let Some(frame) = session.try_raw_video_frame(receiver).unwrap() else {
                        break;
                    };
                    let id =
                        String::from_utf8(session.receiver_track_id(receiver).unwrap()).unwrap();
                    self.trace.video.push(Observed {
                        peer: who,
                        id,
                        observed_at: now,
                        frame,
                    });
                }
            }
        }
    }
    fn completed(
        &mut self,
        world: &ControlledWorld,
        network: &ControlledSimulatedNetwork,
        peers: &mut [Endpoint; 2],
        who: usize,
        operation: OperationId,
    ) -> Option<SessionDescription> {
        for _ in 0..2_000 {
            self.step(world, network, peers, false);
            if let Some(at) = self
                .operations
                .iter()
                .position(|(owner, result)| *owner == who && result.operation_id == operation)
            {
                return self.operations.remove(at).1.result.unwrap();
            }
            world.advance(Duration::from_millis(1)).unwrap();
        }
        panic!(
            "operation {operation:?} did not complete; trace={:?}",
            self.trace.events
        );
    }

    fn gather(
        &mut self,
        world: &ControlledWorld,
        network: &ControlledSimulatedNetwork,
        peers: &mut [Endpoint; 2],
        who: usize,
    ) -> SessionDescription {
        for _ in 0..2_000 {
            self.step(world, network, peers, false);
            if self.gathered[who] {
                let descriptions = peers[who].session.descriptions(peers[who].peer).unwrap();
                let description = descriptions
                    .pending_local
                    .or(descriptions.current_local)
                    .unwrap();
                self.trace.events.push(format!(
                    "{}:{who}:gathered-sdp:{:?}:{}",
                    world.now().as_micros(),
                    description.kind,
                    normalized_sdp(&description.sdp)
                ));
                return description;
            }
            world.advance(Duration::from_millis(1)).unwrap();
        }
        panic!("gathering did not complete");
    }

    fn negotiate(
        &mut self,
        world: &ControlledWorld,
        network: &ControlledSimulatedNetwork,
        peers: &mut [Endpoint; 2],
        offerer: usize,
    ) {
        self.negotiate_with_layers(world, network, peers, offerer, false);
    }

    fn negotiate_with_layers(
        &mut self,
        world: &ControlledWorld,
        network: &ControlledSimulatedNetwork,
        peers: &mut [Endpoint; 2],
        offerer: usize,
        layered: bool,
    ) {
        fn enable(Endpoint { session, peer }: &mut Endpoint) {
            for transceiver in session.transceivers(*peer).unwrap() {
                if session.transceiver_media_type(transceiver).unwrap() != MediaType::Video {
                    continue;
                }
                let mut extensions = session.header_extensions_to_negotiate(transceiver).unwrap();
                for uri in [
                    "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension",
                    "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00",
                ] {
                    extensions
                        .iter_mut()
                        .find(|extension| extension.uri() == uri)
                        .unwrap()
                        .direction = RtpHeaderExtensionDirection::SendReceive;
                }
                session
                    .set_header_extensions_to_negotiate(transceiver, &extensions)
                    .unwrap();
            }
        }
        let answerer = 1 - offerer;
        let mut remote = None;
        for who in [offerer, answerer] {
            let peer = peers[who].peer;
            if let Some(offer) = remote.take() {
                let operation = peers[who]
                    .session
                    .set_remote_description(peer, offer)
                    .unwrap();
                self.completed(world, network, peers, who, operation);
            }
            if layered {
                enable(&mut peers[who]);
            }
            let operation = if who == offerer {
                peers[who].session.create_offer(peer)
            } else {
                peers[who].session.create_answer(peer)
            }
            .unwrap();
            let description = self
                .completed(world, network, peers, who, operation)
                .unwrap();
            let operation = peers[who]
                .session
                .set_local_description(peer, description)
                .unwrap();
            self.completed(world, network, peers, who, operation);
            remote = Some(self.gather(world, network, peers, who));
        }
        let mut answer = remote.unwrap();
        if self.sender_only_simulcast_answer {
            // External SFU acceptance fixture for sender evidence only. The
            // stock endpoint's local description is NOT changed and its
            // receiver does not claim simultaneous three-rung support.
            answer.sdp.push_str(
                "a=rid:q recv\r\na=rid:h recv\r\na=rid:f recv\r\na=simulcast:recv q;h;f\r\n",
            );
        }
        let operation = peers[offerer]
            .session
            .set_remote_description(peers[offerer].peer, answer)
            .unwrap();
        self.completed(world, network, peers, offerer, operation);
    }
}

fn vp8_frame(world: &ControlledWorld, bytes: &[u8]) -> EncodedVideoAccessUnit {
    EncodedVideoAccessUnit {
        data: bytes.to_vec(),
        width: 32,
        height: 32,
        timestamp_us: world.now().as_micros() as i64,
        key_frame: true,
        qp: None,
        metadata: EncodedVideoMetadata {
            codec: EncodedVideoCodec::Vp8 {
                non_reference: false,
                layer_sync: false,
                key_index: None,
            },
            temporal_index: None,
            simulcast_index: None,
        },
    }
}

#[derive(Default)]
struct InstalledLog {
    incoming: CallbackState<Option<RtcEventRtpPacket>>,
    outgoing: CallbackState<Option<RtcEventRtpPacket>>,
    configs: CallbackState<Vec<RtcEventStreamConfig>>,
    creations: CallbackCount,
    drops: CallbackCount,
}
struct InstalledLogFactory(Shared<InstalledLog>);
struct InstalledLogger {
    audit: Shared<InstalledLog>,
}
impl RtcEventLogFactory for InstalledLogFactory {
    fn create(&self, environment: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        assert!(environment.timestamp().microseconds().unwrap() >= 10_000_000);
        self.0.creations.increment(Ordering::SeqCst);
        Box::new(InstalledLogger {
            audit: self.0.clone(),
        })
    }
}
impl RtcEventLogger for InstalledLogger {
    fn log(&self, event: RtcEvent<'_>) {
        let (packet, slot) = match event.data() {
            RtcEventData::AudioSendStreamConfig(config)
            | RtcEventData::AudioReceiveStreamConfig(config) => {
                self.audit.configs.update(|configs| configs.push(config));
                return;
            }
            RtcEventData::RtpPacketIncoming(packet) => (packet, &self.audit.incoming),
            RtcEventData::RtpPacketOutgoing { packet, .. } => (packet, &self.audit.outgoing),
            _ => return,
        };
        if packet.audio_level.is_some() {
            slot.update(|retained| {
                retained.get_or_insert(packet);
            });
        }
    }
}
impl Drop for InstalledLogger {
    fn drop(&mut self) {
        self.audit.drops.increment(Ordering::SeqCst);
    }
}

fn run_media(addresses: [IpAddr; 2], impaired: bool) -> Trace {
    run_media_with_logs(addresses, impaired, None)
}
fn run_media_with_logs(
    addresses: [IpAddr; 2],
    impaired: bool,
    logs: Option<&[Shared<InstalledLog>; 2]>,
) -> Trace {
    eprintln!("CONTROLLED_MEDIA_BEGIN");
    let trace = {
        let world = ControlledWorld::acquire(731, Duration::from_secs(10)).unwrap();
        let network = world.create_network().unwrap();
        // Endpoint drop is an explicit link shutdown. Keep the endpoint
        // owners alive, not just the provider recipes built from them.
        let endpoints: Vec<_> = addresses
            .into_iter()
            .map(|address| network.register_endpoint(address).unwrap())
            .collect();
        let mut peers = [0, 1].map(|who| {
            let runtime = world
                .runtime()
                .unwrap()
                .with_endpoint(&endpoints[who])
                .unwrap();
            let mut builder = Session::with_runtime(
                runtime,
                SessionConfig {
                    video_format: Some(VideoCodecFormat::new("VP8")),
                },
            )
            .encoded_audio();
            if let Some(logs) = logs {
                builder = builder.event_log_factory(InstalledLogFactory(logs[who].clone()));
            }
            Endpoint::new(builder.build().unwrap())
        });
        let mut audio_sources = Vec::new();
        let mut video_sources = Vec::new();
        let mut transceivers = Vec::new();
        for (who, Endpoint { session, peer }) in peers.iter_mut().enumerate() {
            let audio = session.create_opus_source(1).unwrap();
            let video = session.create_video_source().unwrap();
            audio_sources.push(audio);
            video_sources.push(video);
            transceivers.push(
                session
                    .publish_video(
                        *peer,
                        video,
                        &format!("video-{who}"),
                        RtpTransceiverDirection::SendReceive,
                        &[],
                    )
                    .unwrap(),
            );
            let audio_transceiver = session
                .publish_opus(
                    *peer,
                    audio,
                    &format!("audio-{who}"),
                    RtpTransceiverDirection::SendReceive,
                )
                .unwrap();
            let mono = session
                .get_rtp_sender_capabilities(MediaType::Audio)
                .unwrap()
                .into_iter()
                .find(|codec| {
                    codec.name_bytes().eq_ignore_ascii_case(b"opus")
                        && codec
                            .parameters()
                            .iter()
                            .any(|parameter| parameter.key == b"stereo" && parameter.value == b"0")
                })
                .expect("mono Opus capability");
            session
                .set_rtp_codec_preferences(audio_transceiver, &[mono])
                .unwrap();
        }
        let outgoing = peers[0]
            .session
            .create_channel_bytes(peers[0].peer, b"media-control", Some(Default::default()))
            .unwrap();
        let mut observations = Observations {
            impaired,
            ..Observations::default()
        };
        observations.negotiate(&world, &network, &mut peers, 0);
        // Explicit transceivers are not reused for remote offer m-lines.
        observations.negotiate(&world, &network, &mut peers, 1);
        for _ in 0..2_000 {
            observations.step(&world, &network, &mut peers, false);
            if peers[0].session.channel_state(outgoing).unwrap() == DataChannelState::Open
                && observations.channels.iter().any(|(who, channel)| {
                    peers[*who].session.channel_state(*channel).unwrap() == DataChannelState::Open
                })
            {
                break;
            }
            world.advance(Duration::from_millis(1)).unwrap();
        }
        assert_eq!(
            peers[0].session.channel_state(outgoing).unwrap(),
            DataChannelState::Open,
            "connection trace: {:?}",
            observations.trace.events
        );
        assert_eq!(
            peers[0]
                .session
                .send(outgoing, DataChannelMessage::text("forward"))
                .unwrap(),
            DataChannelSendResult::Sent
        );
        let (who, remote) = observations.channels[0];
        assert_eq!(
            peers[who]
                .session
                .send(remote, DataChannelMessage::text("reverse"))
                .unwrap(),
            DataChannelSendResult::Sent
        );
        observations.channels.push((0, outgoing));
        let levels = [
            OpusAudioLevel::new(127, false).unwrap(),
            OpusAudioLevel::new(0, true).unwrap(),
        ];
        assert!(
            peers[0]
                .session
                .push_video(video_sources[0], vp8_frame(&world, &[0, 0, 0]))
                .is_err()
        );
        assert_eq!(world.pump(0).dispatched, 0);
        world.advance(Duration::from_millis(1)).unwrap();
        // A third, unnegotiated sender exercises bounded Opus reservations and
        // drop with pending offer/media without consuming the observed pair's
        // media. No pump is needed to complete its destruction.
        {
            let session = &mut peers[0].session;
            let abandoned = session.create_peer(Default::default()).unwrap();
            let source = session.create_opus_source(1).unwrap();
            session
                .publish_opus(
                    abandoned,
                    source,
                    "buffered-audio",
                    RtpTransceiverDirection::SendOnly,
                )
                .unwrap();
            for packet in 0..=12 {
                let result = session.push_opus_at(
                    source,
                    &OpusInputFrame {
                        data: OPUS[0].to_vec(),
                        rtp_timestamp: packet * 960,
                        samples_per_channel: 960,
                    },
                    world.now(),
                );
                if packet == 12 {
                    assert_eq!(result.unwrap_err().kind, PeerErrorKind::ResourceExhausted);
                } else {
                    result.unwrap();
                }
            }
            session.create_offer(abandoned).unwrap();
            session.close_source(source).unwrap();
            session.close_peer(abandoned).unwrap();
        }
        // Video overflow uses an isolated unsent source; counted eviction must
        // not affect either active producer sharing the same input broker.
        {
            let session = &mut peers[0].session;
            let buffered = session.create_video_source().unwrap();
            for offset in 0..18 {
                let mut frame = vp8_frame(&world, VP8[0]);
                frame.timestamp_us += offset;
                session.push_video(buffered, frame).unwrap();
            }
            assert_eq!(session.video_input_pressure(buffered).unwrap(), (16, 2));
            session.close_source(buffered).unwrap();
            assert!(session.video_input_pressure(buffered).is_err());
        }
        let audio_tick = |peers: &mut [Endpoint; 2], time: Duration| {
            for who in 0..2 {
                let packet = OpusInputFrame {
                    data: OPUS[who].to_vec(),
                    rtp_timestamp: (time.as_micros() * 48 / 1000) as u32,
                    samples_per_channel: 960,
                };
                peers[who]
                    .session
                    .push_opus_at_with_audio_level(audio_sources[who], &packet, time, levels[who])
                    .unwrap();
            }
        };
        let publish = |peers: &mut [Endpoint; 2], tick, first| {
            if tick % 2 == 0 {
                audio_tick(peers, world.now());
            }
            if tick % 10 == 0 {
                for (who, source) in [first, video_sources[1]].into_iter().enumerate() {
                    peers[who]
                        .session
                        .push_video(source, vp8_frame(&world, VP8[who]))
                        .unwrap();
                }
            }
        };
        for tick in 0..80 {
            publish(&mut peers, tick, video_sources[0]);
            observations.step(&world, &network, &mut peers, true);
            world.advance(Duration::from_millis(10)).unwrap();
        }
        for who in 0..2 {
            assert!(
                observations
                    .trace
                    .encoded_video
                    .iter()
                    .any(|(peer, frame)| *peer == who && frame.data == VP8[1 - who])
            );
            assert!(
                observations
                    .trace
                    .audio
                    .iter()
                    .any(|frame| frame.peer == who
                        && frame
                            .frame
                            .samples
                            .iter()
                            .any(|sample| sample.unsigned_abs() > 100)),
                "missing recognizable PCM for peer {who}"
            );
            let blocks: Vec<_> = observations
                .trace
                .audio
                .iter()
                .filter(|frame| frame.peer == who)
                .collect();
            let samples: Vec<_> = blocks
                .iter()
                .flat_map(|block| {
                    block
                        .frame
                        .samples
                        .iter()
                        .step_by(usize::from(block.frame.channels))
                })
                .copied()
                .collect();
            let crossings = samples
                .windows(2)
                .filter(|pair| pair[0] <= 0 && pair[1] > 0)
                .count();
            let frequency =
                crossings as f64 * f64::from(blocks[0].frame.sample_rate_hz) / samples.len() as f64;
            let band = if who == 0 {
                700.0..1200.0
            } else {
                300.0..650.0
            };
            assert!(
                band.contains(&frequency),
                "unexpected received tone band for peer {who}: {frequency}"
            );
            assert!(
                observations.trace.video.iter().any(|frame| {
                    if frame.peer != who || frame.id != format!("video-{}", 1 - who) {
                        return false;
                    }
                    let pixels = frame.frame.buffer.as_bytes();
                    frame.frame.width == 32
                        && frame.frame.height == 32
                        && pixels.len() == 1536
                        && if who == 0 {
                            pixels[1024] > 200 && pixels[1280] < 150
                        } else {
                            pixels[1024] < 150 && pixels[1280] > 200
                        }
                }),
                "missing recognizable pixels for peer {who}"
            );
        }
        assert!(
            observations
                .trace
                .messages
                .iter()
                .any(|(who, message)| *who == 1
                    && message.kind == DataChannelMessageKind::Text
                    && message.bytes == b"forward")
        );
        assert!(
            observations
                .trace
                .messages
                .iter()
                .any(|(who, message)| *who == 0
                    && message.kind == DataChannelMessageKind::Text
                    && message.bytes == b"reverse")
        );
        // Replace only the first video producer on the negotiated sender.
        // Its receiver identity remains stable until subsequent renegotiation.
        let saved_video = observations.trace.video[0].clone();
        let saved_audio = observations.trace.audio[0].clone();
        let replacement = peers[0].session.create_video_source().unwrap();
        let sender = peers[0].session.sender(transceivers[0]).unwrap();
        let sender_id = peers[0].session.sender_native_id(sender).unwrap();
        peers[0]
            .session
            .replace_video_source(sender, Some(replacement), "video-0-replacement")
            .unwrap();
        assert_eq!(
            peers[0].session.sender_native_id(sender).unwrap(),
            sender_id
        );
        peers[0].session.close_source(video_sources[0]).unwrap();
        assert!(
            peers[0]
                .session
                .push_video(video_sources[0], vp8_frame(&world, VP8[0]))
                .is_err()
        );
        peers[0]
            .session
            .generate_sender_keyframe(sender, &[])
            .unwrap();
        let mut replacement_begin = observations.trace.video.len();
        let audio_begin = observations.trace.audio.len();
        let mut keyframe_seen = false;
        let mut delta_rejected = false;
        for tick in 0..50 {
            if tick % 2 == 0 {
                audio_tick(&mut peers, world.now());
            }
            if tick % 10 == 0 {
                let mut frame = vp8_frame(&world, VP8[1]);
                if tick == 10 {
                    peers[0]
                        .session
                        .generate_sender_keyframe(sender, &[])
                        .unwrap();
                    // Offer a delta-marked access unit only after establishing
                    // the source. It must be rejected before native decoding.
                    frame.data[0] |= 1;
                    frame.key_frame = false;
                }
                peers[0].session.push_video(replacement, frame).unwrap();
                peers[1]
                    .session
                    .push_video(video_sources[1], vp8_frame(&world, VP8[1]))
                    .unwrap();
            }
            observations.step(&world, &network, &mut peers, true);
            if let Some(error) = peers[0]
                .session
                .take_video_encoder_error(replacement)
                .unwrap()
            {
                assert_eq!(error, CodecError::InvalidFrame);
                assert!((10..20).contains(&tick));
                assert!(!delta_rejected);
                delta_rejected = true;
            }
            if peers[0].session.video_feedback(replacement).unwrap().0 {
                if !keyframe_seen {
                    replacement_begin = observations.trace.video.len();
                }
                keyframe_seen = true;
                observations
                    .trace
                    .events
                    .push(format!("{}:keyframe:replacement", world.now().as_micros()));
            }
            world.advance(Duration::from_millis(10)).unwrap();
        }
        assert!(
            keyframe_seen,
            "keyframe feedback missing on replacement source"
        );
        assert!(
            delta_rejected,
            "delta-marked replacement input was not rejected"
        );
        assert_eq!(
            peers[0]
                .session
                .video_input_pressure(replacement)
                .unwrap()
                .1,
            1
        );
        assert!(
            observations.trace.video[replacement_begin..]
                .iter()
                .any(|frame| frame.peer == 1 && frame.frame.buffer.as_bytes()[1024] > 200)
        );
        for peer in 0..2 {
            assert!(
                observations.trace.audio[audio_begin..]
                    .iter()
                    .any(|frame| frame.peer == peer),
                "unrelated audio interrupted"
            );
        }
        assert!(
            observations.trace.video[replacement_begin..]
                .iter()
                .any(|frame| frame.peer == 0),
            "unrelated video interrupted"
        );

        // Stop and negotiate away that receiver, then create a fresh receiver
        // for a new producer. Old owned output stays readable throughout.
        peers[0].session.stop_standard(transceivers[0]).unwrap();
        peers[0].session.close_source(replacement).unwrap();
        observations.negotiate(&world, &network, &mut peers, 0);
        let retired_at = world.now();
        let reborn = peers[0].session.create_video_source().unwrap();
        let reborn_transceiver = peers[0]
            .session
            .publish_video(
                peers[0].peer,
                reborn,
                "video-0-reborn",
                RtpTransceiverDirection::SendOnly,
                &[],
            )
            .unwrap();
        observations.negotiate(&world, &network, &mut peers, 0);
        let recreation_begin = observations.trace.video.len();
        for tick in 0..50 {
            publish(&mut peers, tick, reborn);
            observations.step(&world, &network, &mut peers, true);
            world.advance(Duration::from_millis(10)).unwrap();
        }
        assert!(
            observations.trace.video[recreation_begin..]
                .iter()
                .any(|frame| frame.peer == 1
                    && frame.id == "video-0-reborn"
                    && frame.frame.buffer.as_bytes()[1280] > 200)
        );
        assert!(
            observations
                .trace
                .video
                .iter()
                .filter(|frame| frame.peer == 1 && frame.id == "video-0")
                .all(|frame| frame.observed_at <= retired_at)
        );
        assert_eq!(saved_video, observations.trace.video[0]);
        assert_eq!(saved_audio, observations.trace.audio[0]);
        assert!(
            !peers[0]
                .session
                .transceiver_stopped(reborn_transceiver)
                .unwrap()
        );
        // Exercise audio mode changes inside the controlled lifecycle, while
        // the other audio/video streams continue using their native paths.
        let slot = observations
            .audio
            .iter()
            .position(|(who, _)| *who == 1)
            .unwrap();
        let (_, receiver) = observations.audio.remove(slot);
        let receiver_id =
            String::from_utf8(peers[1].session.receiver_native_id(receiver).unwrap()).unwrap();
        peers[1].session.close_media_sink(receiver).unwrap();
        peers[1].session.attach_encoded_audio(receiver).unwrap();
        assert_eq!(
            peers[1].session.attach_pcm(receiver).unwrap_err().kind,
            PeerErrorKind::InvalidState
        );
        observations.trace.events.push(format!(
            "{}:audio-mode:{receiver_id}:encoded",
            world.now().as_micros()
        ));
        let encoded_begin = observations.trace.encoded_audio.len();
        let other_audio_begin = observations.trace.audio.len();
        let other_video_begin = observations.trace.video.len();
        for tick in 0..40 {
            publish(&mut peers, tick, reborn);
            observations.step(&world, &network, &mut peers, true);
            while let Some(frame) = peers[1].session.try_audio_frame(receiver).unwrap() {
                assert_eq!(frame.data, OPUS[0]);
                assert!(frame.sequence_number.is_some());
                assert_eq!(frame.audio_level_dbov, Some(127));
                assert_eq!(frame.voice_activity, Some(false));
                observations.trace.encoded_audio.push((1, frame));
            }
            world.advance(Duration::from_millis(10)).unwrap();
        }
        assert!(observations.trace.encoded_audio.len() > encoded_begin);
        assert!(
            observations.trace.audio[other_audio_begin..]
                .iter()
                .any(|frame| frame.peer == 0)
        );
        for peer in 0..2 {
            assert!(
                observations.trace.video[other_video_begin..]
                    .iter()
                    .any(|frame| frame.peer == peer),
                "audio mode change interrupted unrelated video"
            );
        }
        assert!(peers[1].session.try_pcm_frame(receiver).is_err());
        let saved_encoded = observations.trace.encoded_audio[encoded_begin].clone();
        peers[1].session.close_media_sink(receiver).unwrap();
        peers[1].session.attach_pcm(receiver).unwrap();
        assert_eq!(
            peers[1]
                .session
                .attach_encoded_audio(receiver)
                .unwrap_err()
                .kind,
            PeerErrorKind::InvalidState
        );
        observations.audio.push((1, receiver));
        observations.trace.events.push(format!(
            "{}:audio-mode:{receiver_id}:decoded",
            world.now().as_micros()
        ));
        let resume_begin = observations.trace.audio.len();
        for tick in 0..40 {
            publish(&mut peers, tick, reborn);
            observations.step(&world, &network, &mut peers, true);
            world.advance(Duration::from_millis(10)).unwrap();
        }
        for peer in 0..2 {
            assert!(
                observations.trace.audio[resume_begin..]
                    .iter()
                    .any(|frame| frame.peer == peer)
            );
        }
        assert_eq!(
            saved_encoded,
            observations.trace.encoded_audio[encoded_begin]
        );

        // Close with accepted signaling, encoded input and network work still
        // queued. Every observed operation must terminate exactly once, without
        // decoding or emitting media after close.
        for who in 0..2 {
            peers[who]
                .session
                .push_opus_at_with_audio_level(
                    audio_sources[who],
                    &OpusInputFrame {
                        data: vec![3 << 3, 0xff, 0xfe],
                        rtp_timestamp: (world.now().as_micros() * 48 / 1000) as u32,
                        samples_per_channel: 2880,
                    },
                    world.now(),
                    levels[who],
                )
                .unwrap();
        }
        peers[0]
            .session
            .push_video(reborn, vp8_frame(&world, VP8[0]))
            .unwrap();
        let pending = [0, 1].map(|who| {
            (
                who,
                peers[who].session.create_offer(peers[who].peer).unwrap(),
            )
        });
        let local = peers[0]
            .session
            .descriptions(peers[0].peer)
            .unwrap()
            .current_local
            .unwrap();
        assert_eq!(
            peers[0]
                .session
                .set_local_description(peers[0].peer, local)
                .unwrap_err()
                .kind,
            PeerErrorKind::ResourceExhausted
        );
        for Endpoint { session, peer } in &mut peers {
            session.close_peer(*peer).unwrap();
        }
        observations.retired = true;
        for (_, id, _) in observations.pending_packets.drain(..) {
            network.drop_packet(id).unwrap();
        }
        for _ in 0..8 {
            observations.step(&world, &network, &mut peers, false);
        }
        for (who, operation) in pending {
            assert_eq!(
                observations
                    .terminal_operations
                    .iter()
                    .filter(|entry| **entry == (who, operation))
                    .count(),
                1
            );
        }
        for (who, receiver) in observations.audio {
            assert!(
                peers[who]
                    .session
                    .try_pcm_frame(receiver)
                    .unwrap()
                    .is_none()
            );
        }
        for (who, receiver) in observations.video {
            assert!(
                peers[who]
                    .session
                    .try_raw_video_frame(receiver)
                    .unwrap()
                    .is_none()
            );
        }
        for endpoint in &mut peers {
            assert!(
                endpoint
                    .session
                    .audio_encoder_failure_observer()
                    .unwrap()
                    .failure()
                    .is_none()
            );
        }
        observations.trace
    };
    // All native roots have gone away; only passive owned outputs survive.
    eprintln!("CONTROLLED_MEDIA_END");
    trace
}

#[test]
fn selected_logs_receive_native_rtp_and_negotiated_audio_levels() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let logs = [Shared::default(), Shared::default()];
    run_media_with_logs(
        [
            Ipv4Addr::new(10, 79, 0, 1).into(),
            Ipv4Addr::new(10, 79, 0, 2).into(),
        ],
        false,
        Some(&logs),
    );
    for (who, log) in logs.iter().enumerate() {
        // The fixture also retires one unnegotiated peer on the first factory.
        let creations = 1 + usize::from(who == 0);
        assert_eq!(log.creations.get(Ordering::SeqCst), creations);
        assert_eq!(log.drops.get(Ordering::SeqCst), creations);
        log.configs.read(|configs| {
            assert!(configs.iter().any(|config| {
                config.rtp_extensions.iter().any(|extension| {
                    extension.uri == "urn:ietf:params:rtp-hdrext:ssrc-audio-level"
                        && (1..=255).contains(&extension.id)
                })
            }));
        });
        for (incoming, slot) in [(true, &log.incoming), (false, &log.outgoing)] {
            let packet = slot
                .update(|retained| retained.take().expect("native RTP event was not delivered"));
            assert_eq!(packet.raw_header.len(), packet.header_length);
            assert!(packet.payload_length > 0);
            let source = if incoming { 1 - who } else { who };
            assert_eq!(
                packet.audio_level,
                Some(OpusAudioLevel::new(if source == 0 { 127 } else { 0 }, source == 1).unwrap())
            );
        }
    }
    drop(logs);
    let _next = ControlledWorld::acquire(731, Duration::from_secs(10)).unwrap();
}

#[path = "support/h264.rs"]
mod h264;

fn h264_session(world: &ControlledWorld, endpoint: &NetworkEndpoint) -> Session<ManagedRuntime> {
    let runtime = world.runtime().unwrap().with_endpoint(endpoint).unwrap();
    let format = VideoCodecFormat::new("H264")
        .with_parameter("level-asymmetry-allowed", "1")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f");
    Session::with_runtime(
        runtime,
        SessionConfig {
            video_format: Some(format),
        },
    )
    .h264_profiles([64, 128, 255])
    .build()
    .unwrap()
}

fn run_h264_profile(temporal: bool, impaired: bool, simulcast_mode: u8) -> Trace {
    run_h264_profile_with_wire(temporal, impaired, simulcast_mode, None, false)
}

fn run_h264_profile_with_wire(
    temporal: bool,
    impaired: bool,
    simulcast_mode: u8,
    mut capture: Option<&mut WireCapture>,
    opaque: bool,
) -> Trace {
    let simulcast = simulcast_mode != 0;
    use h264::{DELTAS, KEY};
    let mut key_data = KEY.to_vec();
    if opaque {
        key_data.resize(key_data.len() + 4096, 0x55);
    }
    fn fidelity(received: &[u8], expected: &[u8], opaque: bool) {
        if opaque {
            // Clear SPS/VUI and Annex-B framing may be normalized by native
            // receive. Protect only the tail, plus check its clear VCL prefix.
            assert!(received.len() >= 4099);
            assert_eq!(
                &received[received.len() - 4099..],
                &expected[expected.len() - 4099..]
            );
        } else {
            assert_eq!(received, expected);
        }
    }
    fn outcome(
        world: &ControlledWorld,
        network: &ControlledSimulatedNetwork,
        peers: &mut [Endpoint; 2],
        source: SessionSourceId,
        observations: &mut Observations,
        before: usize,
    ) -> Result<EncodedReceivedVideoFrame, CodecError> {
        for _ in 0..2_000 {
            observations.step(world, network, peers, true);
            if let Some(error) = peers[0].session.take_video_encoder_error(source).unwrap() {
                return Err(error);
            }
            let previous_timestamp = before
                .checked_sub(1)
                .map(|index| observations.trace.encoded_video[index].1.rtp_timestamp);
            if let Some((_, frame)) = observations.trace.encoded_video[before..]
                .iter()
                .rev()
                .find(|(_, frame)| Some(frame.rtp_timestamp) != previous_timestamp)
            {
                return Ok(frame.clone());
            }
            world.advance(Duration::from_millis(1)).unwrap();
        }
        panic!(
            "controlled H264 missing: temporal={}, pending={}, dropped={}, trace={:?}",
            peers[0].session.video_feedback(source).unwrap().1.is_some(),
            peers[0].session.video_input_pressure(source).unwrap().0,
            peers[0].session.video_input_pressure(source).unwrap().1,
            observations.trace.events
        );
    }
    eprintln!("CONTROLLED_MEDIA_BEGIN");
    let trace = 'lifecycle: {
        let world = ControlledWorld::acquire(731, Duration::from_secs(10)).unwrap();
        let network = world.create_network().unwrap();
        let endpoints: Vec<_> = [Ipv4Addr::new(10, 79, 0, 1), Ipv4Addr::new(10, 79, 0, 2)]
            .into_iter()
            .map(|address| network.register_endpoint(address.into()).unwrap())
            .collect();
        let mut peers = [0, 1].map(|who| Endpoint::new(h264_session(&world, &endpoints[who])));
        let profile = if simulcast {
            EncodedVideoProfile::SimulcastL1T1
        } else if temporal {
            EncodedVideoProfile::L1T3
        } else {
            EncodedVideoProfile::L1T1
        };
        let source = peers[0]
            .session
            .create_video_source_with_profile(profile)
            .unwrap();
        let rids = if simulcast {
            vec!["q".into(), "h".into(), "f".into()]
        } else {
            Vec::new()
        };
        let transceiver = peers[0]
            .session
            .publish_video(
                peers[0].peer,
                source,
                "controlled-h264",
                RtpTransceiverDirection::SendOnly,
                &rids,
            )
            .unwrap();
        let mut observations = Observations {
            impaired,
            encoded_video_only: true,
            sender_only_simulcast_answer: simulcast_mode >= 2,
            capture_wire: capture.is_some(),
            ..Observations::default()
        };
        observations.negotiate_with_layers(&world, &network, &mut peers, 0, temporal);
        let sender = peers[0].session.sender(transceiver).unwrap();
        if capture.is_some() {
            observations.wire.extensions = peers[0]
                .session
                .negotiated_header_extensions(transceiver)
                .unwrap()
                .into_iter()
                .filter(|extension| extension.direction != RtpHeaderExtensionDirection::Stopped)
                .map(|extension| {
                    assert!(
                        !extension.preferred_encrypt(),
                        "offline probe requires clear extensions"
                    );
                    (
                        extension.preferred_id().unwrap(),
                        extension.uri().to_owned(),
                    )
                })
                .collect();
        }
        if simulcast_mode >= 2 || opaque {
            // Fund >MTU opaque fixtures through native allocation/pacing;
            // 4 KiB at 30 fps cannot fit the initial 300 kbps budget.
            peers[0]
                .session
                .set_peer_bitrate(
                    peers[0].peer,
                    Some(3_000_000),
                    Some(3_000_000),
                    Some(4_000_000),
                )
                .unwrap();
        }
        if temporal {
            let mut parameters = peers[0].session.get_sender_parameters(sender).unwrap();
            let mut encodings = parameters.encodings();
            encodings[0].set_scalability_mode(Some(b"L1T3"));
            parameters.set_encodings(&encodings);
            peers[0]
                .session
                .set_sender_parameters(sender, &parameters)
                .unwrap();
        }
        if simulcast_mode == 3 {
            let mut parameters = peers[0].session.get_sender_parameters(sender).unwrap();
            let mut encodings = parameters.encodings();
            assert_eq!(encodings.len(), 3);
            for (index, encoding) in encodings.iter_mut().enumerate() {
                encoding.set_active(index == 1);
            }
            parameters.set_encodings(&encodings);
            peers[0]
                .session
                .set_sender_parameters(sender, &parameters)
                .unwrap();
        }
        assert_eq!(observations.encoded_video.len(), 1);
        let mut unit = EncodedVideoAccessUnit {
            data: key_data.clone(),
            width: if simulcast { 320 } else { 16 },
            height: if simulcast { 180 } else { 16 },
            timestamp_us: i64::try_from(world.now().as_micros()).unwrap(),
            key_frame: true,
            qp: None,
            metadata: EncodedVideoMetadata {
                codec: EncodedVideoCodec::H264 {
                    base_layer_sync: false,
                },
                simulcast_index: None,
                temporal_index: temporal.then_some(0),
            },
        };
        let before = observations.trace.encoded_video.len();
        push_h264(&mut peers[0].session, source, unit.clone(), simulcast);
        let result = if simulcast_mode == 2 {
            // The answer advertises external SFU acceptance only to the sender.
            // Its stock receiver is not configured for three simultaneous rungs.
            // Wait for native encoder consumption here, then qualify publication
            // with per-RID packet/SSRC statistics below, not receive callbacks.
            for _ in 0..2_000 {
                observations.step(&world, &network, &mut peers, true);
                assert!(
                    peers[0]
                        .session
                        .take_video_encoder_error(source)
                        .unwrap()
                        .is_none()
                );
                if peers[0].session.video_input_pressure(source).unwrap().0 == 0 {
                    break;
                }
                world.advance(Duration::from_millis(1)).unwrap();
            }
            assert_eq!(peers[0].session.video_input_pressure(source).unwrap().0, 0);
            Ok(None)
        } else {
            outcome(
                &world,
                &network,
                &mut peers,
                source,
                &mut observations,
                before,
            )
            .map(Some)
        };
        if matches!(simulcast_mode, 1 | 3) {
            // Neither collapsed senders nor single-encoder fallback expose
            // enough native initialization identity to associate a rung.
            assert_eq!(result.unwrap_err(), CodecError::InvalidConfiguration);
            assert_eq!(peers[0].session.video_input_pressure(source).unwrap().0, 0);
            assert_eq!(peers[0].session.video_input_pressure(source).unwrap().1, 3);
            assert!(observations.trace.encoded_video.is_empty());
            peers[0].session.close_source(source).unwrap();
            for Endpoint { session, peer } in &mut peers {
                session.close_peer(*peer).unwrap();
            }
            break 'lifecycle observations.trace;
        }
        let first = result.unwrap();
        if let Some(first) = &first {
            fidelity(&first.data, &unit.data, opaque);
            assert!(first.key_frame);
            assert_eq!(first.temporal_index, (temporal || simulcast).then_some(0));
            assert!(first.dependencies.is_empty());
            assert_eq!(first.frame_id.is_some(), temporal || simulcast);
        }
        let mut base_id = first.as_ref().and_then(|frame| frame.frame_id);
        assert!(!peers[0].session.video_feedback(source).unwrap().0);
        if simulcast {
            assert_eq!(
                peers[0]
                    .session
                    .video_encoding_keyframe_requests(source)
                    .unwrap(),
                [false; 3]
            );
            let rates = peers[0].session.video_feedback(source).unwrap().1.unwrap();
            assert!(
                rates.layer_bitrates_bps[..3]
                    .iter()
                    .all(|layer| layer[0].unwrap_or(0) > 0)
            );
        }
        let mut delta = 0;
        let mut rejected = 0;
        for temporal_index in [2, 1, 2, 0] {
            if simulcast_mode == 2 {
                // Sender-only SFU fixture: stock native receiver is not a
                // three-rung metadata boundary. Qualify publication using
                // native allocation, callback feedback and sender statistics.
                world.advance(Duration::from_millis(34)).unwrap();
                unit.timestamp_us = i64::try_from(world.now().as_micros()).unwrap();
                push_h264(&mut peers[0].session, source, unit.clone(), true);
                for _ in 0..2_000 {
                    observations.step(&world, &network, &mut peers, true);
                    assert!(
                        peers[0]
                            .session
                            .take_video_encoder_error(source)
                            .unwrap()
                            .is_none()
                    );
                    if peers[0].session.video_input_pressure(source).unwrap().0 == 0 {
                        break;
                    }
                    world.advance(Duration::from_millis(1)).unwrap();
                }
                assert_eq!(peers[0].session.video_input_pressure(source).unwrap().0, 0);
                continue;
            }
            let mut delivered = None;
            for _ in 0..4 {
                world.advance(Duration::from_millis(34)).unwrap();
                unit.timestamp_us = i64::try_from(world.now().as_micros()).unwrap();
                unit.data = DELTAS[delta].to_vec();
                if opaque {
                    unit.data
                        .resize(unit.data.len() + 4096, 0x60 + temporal_index);
                }
                unit.key_frame = false;
                unit.metadata.temporal_index = temporal.then_some(temporal_index);
                unit.metadata.codec = EncodedVideoCodec::H264 {
                    base_layer_sync: temporal && temporal_index != 0,
                };
                let before = observations.trace.encoded_video.len();
                push_h264(&mut peers[0].session, source, unit.clone(), simulcast);
                match outcome(
                    &world,
                    &network,
                    &mut peers,
                    source,
                    &mut observations,
                    before,
                ) {
                    Ok(frame) => {
                        delta += 1;
                        delivered = Some(frame);
                        break;
                    }
                    Err(error) => {
                        assert_eq!(error, CodecError::InvalidFrame);
                        assert!(peers[0].session.video_feedback(source).unwrap().0);
                        rejected += 1;
                        world.advance(Duration::from_millis(34)).unwrap();
                        let mut key = unit.clone();
                        key.timestamp_us = i64::try_from(world.now().as_micros()).unwrap();
                        key.data = key_data.clone();
                        key.key_frame = true;
                        key.metadata.temporal_index = temporal.then_some(0);
                        key.metadata.codec = EncodedVideoCodec::H264 {
                            base_layer_sync: false,
                        };
                        let before = observations.trace.encoded_video.len();
                        push_h264(&mut peers[0].session, source, key.clone(), simulcast);
                        let frame = outcome(
                            &world,
                            &network,
                            &mut peers,
                            source,
                            &mut observations,
                            before,
                        )
                        .unwrap();
                        fidelity(&frame.data, &key.data, opaque);
                        base_id = frame.frame_id;
                        delta = 0;
                        peers[0].session.video_feedback(source).unwrap();
                    }
                }
            }
            let received =
                delivered.expect("controlled producer responds to native keyframe feedback");
            fidelity(&received.data, &unit.data, opaque);
            assert_eq!(received.ssrc, first.as_ref().unwrap().ssrc);
            assert_eq!(
                received.temporal_index,
                if simulcast {
                    Some(0)
                } else {
                    temporal.then_some(i32::from(temporal_index))
                }
            );
            if temporal {
                assert!(received.frame_id.unwrap() > base_id.unwrap());
                assert_eq!(received.dependencies, vec![base_id.unwrap()]);
                assert_eq!(received.decode_target_indications.len(), 4);
                let rates = peers[0].session.video_feedback(source).unwrap().1.unwrap();
                assert!(rates.layer_bitrates_bps[0][2].is_some());
            } else if simulcast {
                assert!(received.frame_id.unwrap() > base_id.unwrap());
                assert_eq!(received.dependencies, vec![base_id.unwrap()]);
                // Pinned H264ToGeneric advertises kMaxTemporalStreams (4)
                // decode targets even for an absent temporal index / TL0.
                assert_eq!(received.decode_target_indications.len(), 4);
            } else {
                assert!(received.frame_id.is_none());
                assert!(received.decode_target_indications.is_empty());
            }
            if temporal_index == 0 || simulcast {
                base_id = received.frame_id;
            }
        }
        assert_eq!(
            peers[0].session.video_input_pressure(source).unwrap().1,
            if simulcast { 3 * rejected } else { rejected }
        );
        assert_eq!(peers[0].session.video_input_pressure(source).unwrap().0, 0);
        if simulcast_mode >= 2 {
            let operation = peers[0].session.request_stats(peers[0].peer).unwrap();
            let mut snapshot = None;
            for _ in 0..2_000 {
                observations.step(&world, &network, &mut peers, true);
                if let Some(at) = observations
                    .stats
                    .iter()
                    .position(|(who, stats)| *who == 0 && stats.operation_id == operation)
                {
                    snapshot = Some(observations.stats.remove(at).1);
                    break;
                }
                world.advance(Duration::from_millis(1)).unwrap();
            }
            let snapshot = snapshot.expect("native sender stats missing");
            let outgoing: Vec<_> = snapshot
                .records()
                .iter()
                .filter_map(|record| match record {
                    PeerStatsRecord::OutboundRtp(stats)
                        if stats.kind.as_deref() == Some(b"video".as_slice())
                            && stats.packets_sent.unwrap_or(0) > 0 =>
                    {
                        Some((stats.rid.clone().unwrap(), stats.ssrc.unwrap()))
                    }
                    _ => None,
                })
                .collect();
            if capture.is_some() {
                observations.wire.streams = outgoing
                    .iter()
                    .map(|(rid, ssrc)| {
                        (
                            String::from_utf8(rid.clone()).unwrap(),
                            u32::try_from(*ssrc).unwrap(),
                        )
                    })
                    .collect();
            }
            assert_eq!(
                outgoing
                    .iter()
                    .map(|(rid, _)| std::str::from_utf8(rid).unwrap())
                    .collect::<std::collections::HashSet<_>>(),
                if simulcast_mode == 3 {
                    std::collections::HashSet::from(["h"])
                } else {
                    std::collections::HashSet::from(["q", "h", "f"])
                }
            );
            assert_eq!(
                outgoing
                    .iter()
                    .map(|(_, ssrc)| *ssrc)
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                outgoing.len()
            );
        }
        peers[0].session.close_source(source).unwrap();
        for (who, receiver) in observations.encoded_video {
            let session = &mut peers[who].session;
            let dropped = session.dropped_encoded_video_frames(receiver).unwrap();
            if simulcast_mode != 2 {
                assert_eq!(dropped, 0);
            } else {
                observations
                    .trace
                    .events
                    .push(format!("sender-only-endpoint-drops:{dropped}"));
            }
            session.close_media_sink(receiver).unwrap();
            assert!(session.try_video_frame(receiver).is_err());
            assert!(session.attach_encoded_video(receiver).is_err());
        }
        for Endpoint { session, peer } in &mut peers {
            session.close_peer(*peer).unwrap();
        }
        if let Some(target) = capture.as_mut() {
            **target = std::mem::take(&mut observations.wire);
        }
        observations.trace
    };
    eprintln!("CONTROLLED_MEDIA_END");
    trace
}

fn run_h264(temporal: bool, impaired: bool) -> Trace {
    run_h264_profile(temporal, impaired, 0)
}

fn push_h264(
    session: &mut Session<ManagedRuntime>,
    source: SessionSourceId,
    unit: EncodedVideoAccessUnit,
    simulcast: bool,
) {
    if simulcast {
        let frames = std::array::from_fn(|index| {
            let mut frame = unit.clone();
            frame.width *= 1 << index;
            frame.height *= 1 << index;
            frame.metadata.simulcast_index = Some(index as u8);
            frame
        });
        session.push_video_simulcast(source, frames).unwrap();
    } else {
        session.push_video(source, unit).unwrap();
    }
}

#[test]
fn controlled_simulcast_input_rejects_collapsed_sender_and_replays() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    // Honest stock-native answer declines simultaneous simulcast reception.
    // Reject the ambiguous native fallback, not claim three-rung receipt.
    for impaired in [false, true] {
        let first = run_h264_profile(false, impaired, 1);
        let replay = run_h264_profile(false, impaired, 1);
        assert_eq!(first, replay);
        assert!(first.video.is_empty());
        assert!(first.encoded_video.is_empty());
    }
}

#[test]
fn controlled_h264_simulcast_native_sender_rejects_ambiguous_fallback() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    for mode in [2, 3] {
        for impaired in [false, true] {
            let first = run_h264_profile(false, impaired, mode);
            let replay = run_h264_profile(false, impaired, mode);
            assert_eq!(first, replay);
            assert!(first.video.is_empty());
            // Mode 2's per-RID packet and distinct-SSRC statistics inside the
            // fixture establish publication, not simultaneous stock reception.
            // The rejected ambiguous fallback must still emit no receive output.
            if mode != 2 {
                assert!(first.encoded_video.is_empty());
            }
        }
    }
}

#[test]
fn controlled_h264_opaque_tail_survives_fragmentation() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    for temporal in [false, true] {
        for impaired in [false, true] {
            let mut wire = WireCapture::default();
            let first = run_h264_profile_with_wire(temporal, impaired, 0, Some(&mut wire), true);
            let replay = run_h264_profile_with_wire(temporal, impaired, 0, None, true);
            assert_eq!(first, replay);
            assert!(first.video.is_empty());
            assert!(first.encoded_video.len() >= 5);
            assert!(
                first
                    .encoded_video
                    .iter()
                    .all(|(_, frame)| frame.data.len() >= 4099)
            );
            // Captured full UDP payloads, not a guessed RTP header/payload
            // accounting model. Reassembled protected tails exceed this bound.
            assert!(!wire.packets.is_empty());
            // IPv4 fixture: include the 28-byte IP/UDP transport overhead.
            assert!(wire.packets.iter().all(|packet| packet.len() + 28 <= 1500));
        }
    }
}

#[test]
#[ignore = "requires PULSEBEAM_NATIVE_VLA_PROBE compiled against the matching exported SDK"]
fn native_vla_wire_uses_provided_offline_parser() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let probe = std::env::var_os("PULSEBEAM_NATIVE_VLA_PROBE").expect("native parser probe path");
    for (impaired, opaque) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut wire = WireCapture::default();
        let _trace = run_h264_profile_with_wire(false, impaired, 2, Some(&mut wire), opaque);
        // All native roots and controlled hooks are gone. Only the external
        // test process invokes this offline parser, never an engine helper.
        let mut child = Command::new(&probe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for (id, uri) in wire.extensions {
            writeln!(input, "extension {id} {uri}").unwrap();
        }
        for (rid, ssrc) in wire.streams {
            writeln!(input, "stream {rid} {ssrc}").unwrap();
        }
        for packet in wire.packets {
            let mut hex = String::with_capacity(packet.len() * 2);
            for byte in packet {
                std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}")).unwrap();
            }
            writeln!(input, "packet {hex}").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "native wire probe impaired={impaired} opaque={opaque}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!(
            "impaired={impaired} opaque={opaque}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn controlled_opus_source_fanout_bounds_copies_and_preserves_packets() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    for include_level in [true, false] {
        run_opus_fanout_metadata(include_level);
    }
}

fn run_opus_fanout_metadata(include_level: bool) {
    let world = ControlledWorld::acquire(734, Duration::from_secs(10)).unwrap();
    let network = world.create_network().unwrap();
    assert_eq!(
        OpusAudioLevel::new(128, false),
        Err(OpusInputError::InvalidAudioLevel)
    );
    let endpoints: Vec<_> = [1, 2]
        .into_iter()
        .map(|host| {
            network
                .register_endpoint(Ipv4Addr::new(10, 80, 1, host).into())
                .unwrap()
        })
        .collect();
    let mut peers = [0, 1].map(|who| {
        let runtime = world
            .runtime()
            .unwrap()
            .with_endpoint(&endpoints[who])
            .unwrap();
        Endpoint::new(
            Session::with_runtime(runtime, Default::default())
                .encoded_audio()
                .build()
                .unwrap(),
        )
    });
    let source = peers[0].session.create_opus_source(1).unwrap();
    let independent = peers[0].session.create_opus_source(1).unwrap();
    let publish = |Endpoint { session, peer }: &mut Endpoint, id: &str, source| {
        let transceiver = session
            .publish_opus(*peer, source, id, RtpTransceiverDirection::SendOnly)
            .unwrap();
        if !include_level {
            let mut extensions = session.header_extensions_to_negotiate(transceiver).unwrap();
            extensions
                .iter_mut()
                .find(|extension| extension.uri() == "urn:ietf:params:rtp-hdrext:ssrc-audio-level")
                .unwrap()
                .direction = RtpHeaderExtensionDirection::Stopped;
            session
                .set_header_extensions_to_negotiate(transceiver, &extensions)
                .unwrap();
        }
        transceiver
    };
    let transceivers = [
        ("fanout-one", source),
        ("fanout-two", source),
        ("independent-three", independent),
    ]
    .map(|(id, source)| publish(&mut peers[0], id, source));
    let mut observations = Observations::default();
    observations.negotiate(&world, &network, &mut peers, 0);
    for _ in 0..2_000 {
        observations.step(&world, &network, &mut peers, false);
        if [0, 1].into_iter().all(|who| {
            observations
                .trace
                .events
                .iter()
                .any(|event| event.contains(&format!(":{who}:connection:Connected")))
        }) {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    for who in [0, 1] {
        assert!(
            observations
                .trace
                .events
                .iter()
                .any(|event| { event.contains(&format!(":{who}:connection:Connected")) })
        );
    }
    let encoded = |peers: &mut [Endpoint; 2], observations: &mut Observations| {
        observations
            .audio
            .drain(..)
            .map(|(who, receiver)| {
                assert_eq!(who, 1);
                peers[1].session.close_media_sink(receiver).unwrap();
                peers[1].session.attach_encoded_audio(receiver).unwrap();
                receiver
            })
            .collect::<Vec<_>>()
    };
    let receivers = encoded(&mut peers, &mut observations);
    assert_eq!(receivers.len(), 3);
    let frame = |index: u32| OpusInputFrame {
        data: OPUS[0].to_vec(),
        rtp_timestamp: index * 960,
        samples_per_channel: 960,
    };
    // No pumping occurs during admission: 6 packets * 2 slots * 2 native
    // recipients exhaust the 24-copy source budget, not 12 source packets.
    let level = |index: usize, opposite: bool| {
        let dbov = [0, 127, 73, 2, 111, 127, 42, 88, 7, 120][index];
        let voice = index % 2 == 1;
        OpusAudioLevel::new(if opposite { 127 - dbov } else { dbov }, voice != opposite).unwrap()
    };
    for index in 0..6 {
        peers[0]
            .session
            .push_opus_with_audio_level(source, &frame(index), level(index as usize, false))
            .unwrap();
        peers[0]
            .session
            .push_opus_with_audio_level(independent, &frame(index), level(index as usize, true))
            .unwrap();
    }
    let retry = frame(6);
    assert_eq!(
        peers[0].session.push_opus(source, &retry).unwrap_err().kind,
        PeerErrorKind::ResourceExhausted
    );
    world.pump(512);
    // A submission without a level immediately after declared metadata must not inherit
    // its predecessor's declared digital-silence level.
    peers[0].session.push_opus(source, &retry).unwrap();
    peers[0]
        .session
        .push_opus_with_audio_level(independent, &retry, level(6, true))
        .unwrap();
    // All three SILK bandwidth groups' final TOC configuration means 60 ms,
    // not 80 ms. Opaque packet bodies are deliberately never decoded.
    for (index, config) in [3, 7, 11].into_iter().enumerate() {
        world.pump(512);
        let frame = OpusInputFrame {
            data: vec![config << 3, 0xff, 0xfe],
            rtp_timestamp: 6720 + index as u32 * 2880,
            samples_per_channel: 2880,
        };
        assert_eq!(
            peers[0].session.opus_capture_time_now(source).unwrap(),
            world.now()
        );
        let future = world.now() + Duration::from_millis(1);
        assert_eq!(
            peers[0]
                .session
                .push_opus_at(source, &frame, future)
                .unwrap_err()
                .kind,
            PeerErrorKind::InvalidParameter
        );
        assert_eq!(
            peers[0]
                .session
                .push_opus_at_with_audio_level(source, &frame, future, level(index + 7, false))
                .unwrap_err()
                .kind,
            PeerErrorKind::InvalidParameter
        );
        // Failed timing validation neither reserves capacity nor advances RTP
        // admission: the same frame remains valid at the current capture time.
        peers[0]
            .session
            .push_opus_at_with_audio_level(source, &frame, world.now(), level(index + 7, false))
            .unwrap();
        peers[0]
            .session
            .push_opus_with_audio_level(independent, &frame, level(index + 7, true))
            .unwrap();
    }
    let mut received = [Vec::new(), Vec::new(), Vec::new()];
    for _ in 0..2_000 {
        observations.step(&world, &network, &mut peers, false);
        for (index, sink) in receivers.iter().enumerate() {
            while let Some(frame) = peers[1].session.try_audio_frame(*sink).unwrap() {
                received[index].push(frame);
            }
        }
        if received.iter().all(|frames| frames.len() == 10) {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert_eq!(received.each_ref().map(Vec::len), [10, 10, 10]);
    assert_ne!(received[0][0].ssrc, received[1][0].ssrc);
    assert_ne!(received[0][0].ssrc, received[2][0].ssrc);
    assert_ne!(received[1][0].ssrc, received[2][0].ssrc);
    for (who, frames) in received.iter().enumerate() {
        for (index, frame) in frames.iter().enumerate() {
            if !include_level {
                assert_eq!(frame.audio_level_dbov, None);
                assert_eq!(frame.voice_activity, None);
            } else if index == 6 && who < 2 {
                assert_ne!(frame.audio_level_dbov, Some(127));
                assert_eq!(frame.voice_activity, Some(true));
            } else {
                let expected = level(index, who == 2);
                assert_eq!(frame.audio_level_dbov, Some(expected.level_dbov()));
                assert_eq!(frame.voice_activity, Some(expected.voice_activity()));
            }
            if index < 7 {
                assert_eq!(frame.data, OPUS[0]);
                assert_eq!(frame.samples_per_channel, 960);
            } else {
                assert_eq!(frame.data, vec![[3, 7, 11][index - 7] << 3, 0xff, 0xfe]);
                assert_eq!(frame.samples_per_channel, 2880);
            }
        }
        for (index, pair) in frames.windows(2).enumerate() {
            assert_eq!(
                pair[1].rtp_timestamp.wrapping_sub(pair[0].rtp_timestamp),
                if index < 7 { 960 } else { 2880 }
            );
        }
    }
    let owned = received[0][0].clone();
    // Accept six 10 ms inputs, give bounded queued/no-output work one turn,
    // then retire both old senders. Their generations cannot supply metadata
    // to a later encoder even if the native queue allocator reuses an address.
    peers[0]
        .session
        .push_opus_with_audio_level(
            source,
            &OpusInputFrame {
                data: vec![3 << 3, 0xff, 0xfe],
                rtp_timestamp: 15360,
                samples_per_channel: 2880,
            },
            OpusAudioLevel::new(126, false).unwrap(),
        )
        .unwrap();
    world.pump(1);
    for transceiver in &transceivers[..2] {
        peers[0].session.stop_standard(*transceiver).unwrap();
    }
    peers[0].session.close_source(source).unwrap();
    let replacement = peers[0].session.create_opus_source(1).unwrap();
    publish(&mut peers[0], "fanout-reborn", replacement);
    observations.negotiate(&world, &network, &mut peers, 0);
    let [new_sink] = encoded(&mut peers, &mut observations).try_into().unwrap();
    assert!(!receivers.contains(&new_sink));
    let new_payload = vec![0xf8, 0xfe, 0xff];
    peers[0]
        .session
        .push_opus_with_audio_level(
            replacement,
            &OpusInputFrame {
                data: new_payload.clone(),
                rtp_timestamp: 0,
                samples_per_channel: 960,
            },
            OpusAudioLevel::new(76, true).unwrap(),
        )
        .unwrap();
    peers[0]
        .session
        .push_opus_with_audio_level(
            independent,
            &OpusInputFrame {
                data: OPUS[0].to_vec(),
                rtp_timestamp: 15360,
                samples_per_channel: 960,
            },
            OpusAudioLevel::new(3, false).unwrap(),
        )
        .unwrap();
    let mut reborn = None;
    let mut continuous = None;
    for _ in 0..2_000 {
        observations.step(&world, &network, &mut peers, false);
        if let Some(frame) = peers[1].session.try_audio_frame(new_sink).unwrap() {
            reborn = Some(frame);
        }
        if let Some(frame) = peers[1].session.try_audio_frame(receivers[2]).unwrap() {
            continuous = Some(frame);
        }
        if reborn.is_some() && continuous.is_some() {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    let reborn = reborn.expect("replacement packet");
    let continuous = continuous.expect("unrelated sender continuity");
    assert_eq!(reborn.data, new_payload);
    assert_eq!(reborn.samples_per_channel, 960);
    assert_eq!(continuous.data, OPUS[0]);
    assert_eq!(reborn.audio_level_dbov, include_level.then_some(76));
    assert_eq!(reborn.voice_activity, include_level.then_some(true));
    assert_eq!(continuous.audio_level_dbov, include_level.then_some(3));
    assert_eq!(continuous.voice_activity, include_level.then_some(false));
    // Shutdown with freshly accepted metadata still queued.
    peers[0]
        .session
        .push_opus_with_audio_level(
            replacement,
            &OpusInputFrame {
                data: new_payload,
                rtp_timestamp: 960,
                samples_per_channel: 960,
            },
            OpusAudioLevel::new(91, false).unwrap(),
        )
        .unwrap();
    peers[0].session.close_source(replacement).unwrap();
    peers[0].session.close_source(independent).unwrap();
    for Endpoint { session, peer } in &mut peers {
        session.close_peer(*peer).unwrap();
    }
    assert_eq!(owned.data, OPUS[0]);
}

#[test]
fn controlled_simulcast_admission_is_atomic_and_bitrate_errors_are_native() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let world = ControlledWorld::acquire(733, Duration::from_secs(10)).unwrap();
    let network = world.create_network().unwrap();
    let endpoint = network
        .register_endpoint(Ipv4Addr::new(10, 79, 1, 1).into())
        .unwrap();
    let mut session = h264_session(&world, &endpoint);
    let source = session
        .create_video_source_with_profile(EncodedVideoProfile::SimulcastL1T1)
        .unwrap();
    let frames = std::array::from_fn(|index| EncodedVideoAccessUnit {
        data: vec![
            0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1,
        ],
        width: 320 << index,
        height: 180 << index,
        timestamp_us: 1,
        key_frame: true,
        qp: None,
        metadata: EncodedVideoMetadata {
            codec: EncodedVideoCodec::H264 {
                base_layer_sync: false,
            },
            simulcast_index: Some(index as u8),
            temporal_index: None,
        },
    });
    let mutations: [fn(&mut [EncodedVideoAccessUnit; 3]); 8] = [
        |units| units[2].metadata.simulcast_index = Some(1),
        |units| units[2].metadata.temporal_index = Some(0),
        |units| units[2].metadata.codec = EncodedVideoCodec::Av1,
        |units| units[2].timestamp_us = 2,
        |units| units[2].width = 320,
        |units| units[2].qp = Some(52),
        |units| units[2].data.clear(),
        |units| units[2].key_frame = false,
    ];
    for mutate in mutations {
        let mut invalid = frames.clone();
        mutate(&mut invalid);
        assert_eq!(
            session
                .push_video_simulcast(source, invalid)
                .unwrap_err()
                .kind,
            PeerErrorKind::InvalidParameter
        );
        assert_eq!(session.video_input_pressure(source).unwrap(), (0, 0));
    }
    assert!(session.push_video(source, frames[0].clone()).is_err());
    session
        .push_video_simulcast(source, frames.clone())
        .unwrap();
    assert_eq!(session.video_input_pressure(source).unwrap(), (3, 0));
    assert!(
        session
            .push_video_simulcast(source, frames.clone())
            .is_err()
    );
    assert_eq!(session.video_input_pressure(source).unwrap(), (3, 0));
    session.close_source(source).unwrap();
    assert!(session.push_video_simulcast(source, frames).is_err());
    let peer = session.create_peer(Default::default()).unwrap();
    assert_eq!(
        session
            .set_peer_bitrate(peer, Some(u32::MAX), None, None)
            .unwrap_err()
            .kind,
        PeerErrorKind::InvalidParameter
    );
    let native_error = session
        .set_peer_bitrate(peer, Some(200_000), Some(100_000), Some(300_000))
        .unwrap_err();
    assert!(!native_error.message.is_empty());
    session
        .set_peer_bitrate(peer, Some(100_000), Some(200_000), Some(300_000))
        .unwrap();
    session.set_peer_bitrate(peer, None, None, None).unwrap();
    session.close_peer(peer).unwrap();
    assert_eq!(
        session
            .set_peer_bitrate(peer, None, None, None)
            .unwrap_err()
            .kind,
        PeerErrorKind::Closed
    );
}

#[test]
fn controlled_h264_encoded_temporal_media_preserves_native_dependencies_and_replay() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    for temporal in [false, true] {
        for impaired in [false, true] {
            let first = run_h264(temporal, impaired);
            let replay = run_h264(temporal, impaired);
            assert_eq!(
                first, replay,
                "H264 temporal={temporal} impaired={impaired}"
            );
            assert!(first.video.is_empty(), "H264 was not decoded");
            assert!(first.encoded_video.len() >= 5);
            if impaired {
                assert!(
                    first
                        .events
                        .iter()
                        .any(|event| event.contains(":schedule:"))
                );
            }
        }
    }
}

#[test]
fn replay_normalization_excludes_only_crypto_values() {
    let sdp = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=ice-ufrag:first\r\na=ice-pwd:password\r\na=fingerprint:sha-256 AA:BB\r\na=mid:0\r\na=candidate:1 1 udp 123 10.77.0.1 5000 typ host ufrag first\r\n";
    let changed_secrets = sdp
        .replace("first", "second")
        .replace("password", "different")
        .replace("AA:BB", "CC:DD");
    assert_eq!(normalized_sdp(sdp), normalized_sdp(&changed_secrets));
    for (old, new) in [
        ("5000", "5001"),
        ("a=mid:0", "a=mid:1"),
        ("111", "112"),
        ("sha-256", "sha-512"),
    ] {
        assert_ne!(normalized_sdp(sdp), normalized_sdp(&sdp.replace(old, new)));
    }
}

#[test]
fn builtin_opus_vp8_links_have_real_owned_output_and_replay() {
    let _guard = CONTROLLED_TEST
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut scenarios = Vec::new();
    for addresses in [
        [
            Ipv4Addr::new(10, 77, 0, 1).into(),
            Ipv4Addr::new(10, 77, 0, 2).into(),
        ],
        [
            Ipv6Addr::new(0xfd00, 77, 0, 0, 0, 0, 0, 1).into(),
            Ipv6Addr::new(0xfd00, 77, 0, 0, 0, 0, 0, 2).into(),
        ],
    ] {
        for impaired in [false, true] {
            let first = run_media(addresses, impaired);
            let second = run_media(addresses, impaired);
            assert_eq!(
                first, second,
                "logical/media replay diverged: {addresses:?} impaired={impaired}"
            );
            if impaired {
                assert!(first.events.iter().any(|event| event.ends_with(":drop")));
                assert!(
                    first
                        .events
                        .iter()
                        .any(|event| event.ends_with(":duplicate"))
                );
            }
            scenarios.push((addresses, impaired, first));
        }
    }
    // Outside all controlled lifecycles, prove owned outputs are passive and
    // safely readable on another thread without any native root or dispatch.
    let passive = (
        scenarios[0].2.audio[0].clone(),
        scenarios[0].2.video[0].clone(),
    );
    let expected = passive.clone();
    let returned = std::thread::spawn(move || {
        assert!(!passive.0.frame.samples.is_empty());
        assert!(!passive.1.frame.buffer.as_bytes().is_empty());
        passive
    })
    .join()
    .unwrap();
    assert_eq!(returned, expected);
    if let Some(path) = std::env::var_os("PULSEBEAM_CONTROLLED_TRACE_PATH") {
        let traces: Vec<_> = scenarios.into_iter().map(|(addresses, impaired, first)| {
        let trace = serde_json::json!({
            "addresses": addresses.map(|ip| ip.to_string()), "impaired": impaired,
            "events": first.events,
            "messages": first.messages.iter().map(|(peer, message)| serde_json::json!({ "peer": peer, "kind": format!("{:?}", message.kind), "bytes": message.bytes })).collect::<Vec<_>>(),
            "audio": first.audio.iter().map(|frame| serde_json::json!({
                "peer": frame.peer, "receiver": frame.id,
                "observed_us": frame.observed_at.as_micros(),
                "capture_ms": frame.frame.capture_time_ms,
                "capture_us": frame.frame.capture_time_us,
                "rate": frame.frame.sample_rate_hz, "channels": frame.frame.channels,
                "samples_per_channel": frame.frame.samples_per_channel,
                "samples": frame.frame.samples,
            })).collect::<Vec<_>>(),
            "video": first.video.iter().map(|frame| serde_json::json!({
                "peer": frame.peer, "track": frame.id,
                "observed_us": frame.observed_at.as_micros(),
                "capture_us": frame.frame.timestamp_us, "rtp_timestamp": frame.frame.rtp_timestamp,
                "width": frame.frame.width, "height": frame.frame.height,
                "rotation": frame.frame.rotation as u16,
                "i420": frame.frame.buffer.as_bytes(),
            })).collect::<Vec<_>>(),
        });
        trace
        }).collect();
        // Serialization/file I/O is outside every controlled lifecycle marker.
        std::fs::write(path, serde_json::to_vec(&traces).unwrap()).unwrap();
    }
}

#[test]
fn controlled_peer_admission_and_pending_close_preserve_exact_outcomes() {
    if isolated::run_in_child("controlled_peer_admission_and_pending_close_preserve_exact_outcomes")
    {
        return;
    }
    let _guard = CONTROLLED_TEST.lock().unwrap_or_else(|e| e.into_inner());
    eprintln!("CONTROLLED_MEDIA_BEGIN");
    {
        let world = ControlledWorld::acquire(735, Duration::from_secs(10)).unwrap();
        let network = world.create_network().unwrap();
        let endpoint = network
            .register_endpoint(Ipv4Addr::new(10, 79, 0, 1).into())
            .unwrap();
        let runtime = world.runtime().unwrap().with_endpoint(&endpoint).unwrap();
        let mut session = Session::with_runtime(runtime, SessionConfig::default())
            .build()
            .unwrap();
        let peer = session.create_peer(PeerConfiguration::default()).unwrap();
        let mut accepted = std::collections::HashSet::new();
        for _ in 0..63 {
            accepted.insert(
                session
                    .set_remote_description(
                        peer,
                        SessionDescription {
                            kind: SessionDescriptionType::Offer,
                            sdp: "invalid".into(),
                        },
                    )
                    .unwrap(),
            );
        }
        accepted.insert(session.create_offer(peer).unwrap());
        // Keep one real native SDP callback pending; queuing more behind it
        // is rejected rather than creating upstream shutdown callback hazards.
        assert_eq!(
            session.create_offer(peer).unwrap_err().kind,
            PeerErrorKind::ResourceExhausted
        );
        let before = session.peer_event_observation(peer).unwrap();
        assert_eq!(before.admitted_operations, 64);
        assert!(
            before.pending_operations > 0,
            "no real pending native work exercised"
        );
        #[cfg(target_os = "linux")]
        let threads_before: std::collections::BTreeSet<_> = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        let source = session.create_raw_video_source().unwrap();
        session.close_source(source).unwrap();
        #[cfg(target_os = "linux")]
        {
            let threads_after: std::collections::BTreeSet<_> = std::fs::read_dir("/proc/self/task")
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(threads_before, threads_after);
        }
        // Real callbacks were pending before these source operations. They
        // must not pump that work, advance time or create worker threads.
        assert_eq!(session.peer_event_observation(peer).unwrap(), before);
        assert_eq!(world.now(), Duration::from_secs(10));
        for _ in 0..128 {
            assert_eq!(
                session.create_offer(peer).unwrap_err().kind,
                PeerErrorKind::ResourceExhausted
            );
        }
        assert_eq!(session.peer_event_observation(peer).unwrap(), before);
        assert_eq!(world.now(), Duration::from_secs(10));
        session.close_peer(peer).unwrap();
        session.close_peer(peer).unwrap();
        let mut closed = 0;
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            match event {
                SessionEvent::OperationComplete(done) => {
                    assert!(accepted.remove(&done.operation_id));
                    assert!(
                        done.result.is_err(),
                        "unprogressed work unexpectedly succeeded"
                    );
                    // Native close can invoke an engine Internal error before
                    // binding cancellation; keep that actual error, not Closed.
                }
                SessionEvent::Closed => closed += 1,
                event => panic!("unexpected control after close: {event:?}"),
            }
        }
        assert!(accepted.is_empty());
        assert_eq!(closed, 1);
        assert_eq!(
            session
                .peer_event_observation(peer)
                .unwrap()
                .admitted_operations,
            0
        );
        drop(session);
        // No later pump of now-inaccessible peer resources is needed for drop.
    }
    {
        let _next = ControlledWorld::acquire(736, Duration::from_secs(10)).unwrap();
    }
    eprintln!("CONTROLLED_MEDIA_END");
}
