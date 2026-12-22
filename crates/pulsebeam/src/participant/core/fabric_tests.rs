use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    time::SystemTime,
};

use pulsebeam_core::fabric::media_source::{Anchors, Limits};
use pulsebeam_rtc::{AuthenticatedRtp, LocalCandidate};
use str0m::{
    media::MediaTime,
    net::{Protocol, Receive},
    rtp::dependency_descriptor::DependencyDescriptor as PeerDescriptor,
};

use super::*;
use crate::participant::transport::IngressResult;
use crate::rtp::fabric_ingress::ExtensionForm;

struct RtpLoss {
    primary: u32,
    repair: u32,
    drop_sequence: Option<u16>,
    repair_udp_bytes: Option<usize>,
}

impl RtpLoss {
    fn drop(&mut self, bytes: &[u8]) -> bool {
        let [first, pt, a, b, _, _, _, _, w, x, y, z, ..] = bytes else {
            return false;
        };
        if first & 0xe0 != 0x80 || (64..=95).contains(&(pt & 0x7f)) {
            return false;
        }
        let ssrc = u32::from_be_bytes([*w, *x, *y, *z]);
        if ssrc == self.repair {
            self.repair_udp_bytes = Some(bytes.len());
        }
        if ssrc == self.primary && self.drop_sequence == Some(u16::from_be_bytes([*a, *b])) {
            self.drop_sequence = None;
            return true;
        }
        false
    }
}

struct Pair {
    peer: str0m::Rtc,
    clock: net::ReceiveTime,
    local: SocketAddr,
    remote: SocketAddr,
    received: Vec<str0m::rtp::RtpPacket>,
    resource_channel: Option<str0m::channel::ChannelId>,
    resource_sequence: u16,
    data_received: Vec<str0m::channel::ChannelData>,
    refresh: Vec<str0m::media::KeyframeRequest>,
    rtp_loss: Option<RtpLoss>,
}

#[cfg(feature = "transport-conformance")]
struct ScopedTestUdp {
    local: pulsebeam_udp::UdpSocket,
    remote: std::net::UdpSocket,
    primary: u32,
    repair: Option<u32>,
    received_primary: usize,
    peak: usize,
}

#[cfg(feature = "transport-conformance")]
impl ScopedTestUdp {
    fn flush(
        &mut self,
        fixture: &mut crate::socket::bindings::FabricRtpFixture,
        receive: impl FnMut(&[u8]),
    ) {
        let accepted = fixture.flush_receiver_udp(&mut self.local);
        assert_eq!(
            accepted,
            self.receive(receive) != 0,
            "the production writer and selected socket disagree"
        );
    }

    fn receive(&mut self, mut receive: impl FnMut(&[u8])) -> usize {
        let cap = usize::from(
            self.local
                .nonfragmenting_max_datagram_bytes()
                .unwrap()
                .get(),
        );
        let mut udp = vec![0; cap + 1];
        let mut count = 0;
        loop {
            let (len, source) = match self.remote.recv_from(&mut udp) {
                Ok(received) => received,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("selected loopback socket failed: {error}"),
            };
            assert_eq!(source, self.local.local_addr());
            assert!((1..=cap).contains(&len));
            let received = &udp[..len];
            self.peak = self.peak.max(len);
            if let Some((ssrc, _)) = fixture_rtp(received) {
                assert!(
                    ssrc == self.primary || self.repair == Some(ssrc),
                    "handoff used an SSRC outside the installed answer: {ssrc}"
                );
                if ssrc == self.primary {
                    self.received_primary += 1;
                }
            }
            receive(received);
            count += 1;
        }
        count
    }
}

impl Pair {
    fn stage_receiver_handoff(&mut self, fixture: &mut crate::socket::bindings::FabricRtpFixture) {
        for _ in 0..200 {
            self.step(fixture.receiver(), None);
            if fixture.receiver_handoff_staged() {
                fixture.queue_receiver_datagrams();
                return;
            }
        }
        panic!("receiver did not stage a protected handoff");
    }

    fn step_receiver(&mut self, fixture: &mut crate::socket::bindings::FabricRtpFixture) {
        let now = self.clock.monotonic;
        let (receiver, mut sink) = fixture.receiver_with_sink();
        self.step_with_sink(receiver, None, &mut sink);
        fixture.submit_receiver(|offered| {
            for datagram in offered {
                assert_eq!(datagram.destination, self.remote);
                assert!(datagram.gso_segment_size.is_none());
                let received = Receive::new(
                    Protocol::Udp,
                    self.local,
                    datagram.destination,
                    datagram.payload,
                )
                .unwrap();
                self.peer
                    .handle_input(str0m::Input::Receive(now.into(), received))
                    .unwrap();
            }
            offered.len()
        });
    }

    fn connect(&mut self, connection: &mut Connection) {
        // Connection construction samples its own clock after SDP/DTLS setup.
        self.clock.monotonic = Instant::now().max(self.clock.monotonic);
        for _ in 0..2000 {
            self.step(connection, None);
            if self.peer.is_connected() {
                return;
            }
        }
        panic!("test peer did not connect");
    }

    fn step(
        &mut self,
        connection: &mut Connection,
        observer: Option<&mut super::super::transport::AuthenticatedIngressObserver<'_>>,
    ) {
        let mut reports = Default::default();
        let mut sink = PipelineSinkRef::new(&mut reports, connection);
        self.step_with_sink(connection, observer, &mut sink);
    }

    fn drive_peer(&mut self, mut ingress: impl FnMut(&[u8])) {
        let now = self.clock.monotonic;
        self.peer
            .handle_input(str0m::Input::Timeout(now.into()))
            .unwrap();
        for _ in 0..64 {
            match self.peer.poll_output().unwrap() {
                str0m::Output::Transmit(packet) => {
                    assert_eq!(packet.destination, self.local);
                    assert_eq!(packet.source, self.remote);
                    if self
                        .rtp_loss
                        .as_mut()
                        .is_some_and(|loss| loss.drop(&packet.contents))
                    {
                        continue;
                    }
                    ingress(&packet.contents);
                }
                str0m::Output::Timeout(_) => break,
                str0m::Output::Event(str0m::Event::RtpPacket(packet)) => self.received.push(packet),
                str0m::Output::Event(str0m::Event::ChannelData(message)) => {
                    self.data_received.push(message);
                }
                str0m::Output::Event(str0m::Event::KeyframeRequest(request)) => {
                    self.refresh.push(request);
                }
                _ => {}
            }
        }
    }

    fn enqueue_peer(&mut self, connection: &mut Connection) {
        let (local, remote, clock) = (self.local, self.remote, self.clock);
        self.drive_peer(|bytes| {
            let len = bytes.len();
            connection.transport.enqueue_ingress(
                net::RecvPacketBatch {
                    src: remote,
                    dst: local,
                    len,
                    stride: len,
                    buf: bytes.to_vec(),
                    transport: net::Transport::Udp(net::UdpMode::Scalar),
                    received_at: clock,
                    ecn: None,
                    offset: 0,
                },
                SocketId::new(0),
            );
        });
    }

    fn step_with_sink(
        &mut self,
        connection: &mut Connection,
        mut observer: Option<&mut super::super::transport::AuthenticatedIngressObserver<'_>>,
        sink: &mut PipelineSinkRef<'_>,
    ) {
        let now = self.clock.monotonic;
        connection.transport.advance_clock(now);
        self.enqueue_peer(connection);
        for _ in 0..64 {
            let ingress = connection.transport.receive_pending();
            for _ in 0..64 {
                let output = if let Some(observer) = observer.as_deref_mut() {
                    connection.transport.poll_output(Some(observer))
                } else {
                    connection.poll_transport().0
                };
                match output {
                    TransportPollOutput::Event(event) => {
                        connection.handle_event(now, *event, sink);
                    }
                    TransportPollOutput::Transmit => {
                        for (remote, bytes) in connection.take_udp_work().into_control() {
                            let received =
                                Receive::new(Protocol::Udp, self.local, remote, &bytes).unwrap();
                            self.peer
                                .handle_input(str0m::Input::Receive(now.into(), received))
                                .unwrap();
                        }
                    }
                    TransportPollOutput::Idle => break,
                    TransportPollOutput::Pending => {}
                    TransportPollOutput::Closed(reason) => {
                        panic!("test endpoint closed: {reason:?}")
                    }
                }
            }
            if !connection.transport.has_pending_ingress()
                && matches!(ingress, IngressResult::Empty)
            {
                break;
            }
        }
        self.clock.monotonic = now.checked_add(Duration::from_millis(1)).unwrap();
    }
}

mod data_rtp;

fn media_pair(
    kind: str0m::media::MediaKind,
    direction: str0m::media::Direction,
    rtp_mode: bool,
) -> (Pair, ConnectionConfig, Mid, str0m::media::Mid, u8) {
    let (pair, config, mid, peer_mid, pt, _) = endpoint_pair(kind, direction, rtp_mode, None);
    (pair, config, mid, peer_mid, pt)
}

type EndpointPair = (
    Pair,
    ConnectionConfig,
    Mid,
    str0m::media::Mid,
    u8,
    Option<str0m::channel::ChannelId>,
);

fn endpoint_pair(
    kind: str0m::media::MediaKind,
    direction: str0m::media::Direction,
    rtp_mode: bool,
    data_stream: Option<NonZeroU16>,
) -> EndpointPair {
    endpoint_pair_with_control(kind, direction, rtp_mode, data_stream, false)
}

fn endpoint_pair_with_control(
    kind: str0m::media::MediaKind,
    direction: str0m::media::Direction,
    rtp_mode: bool,
    data_stream: Option<NonZeroU16>,
    native: bool,
) -> EndpointPair {
    endpoint_pair_at(
        kind,
        direction,
        rtp_mode,
        data_stream,
        native,
        None,
        [
            "127.0.0.1:6000".parse().unwrap(),
            "127.0.0.1:5000".parse().unwrap(),
        ],
    )
    .0
}

fn endpoint_pair_at(
    kind: str0m::media::MediaKind,
    direction: str0m::media::Direction,
    rtp_mode: bool,
    data_stream: Option<NonZeroU16>,
    native: bool,
    video_profile: Option<pulsebeam_core::fabric::Profile>,
    [local, remote]: [SocketAddr; 2],
) -> (EndpointPair, String) {
    let clock = net::ReceiveTime {
        monotonic: Instant::now(),
        wall: SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_millis(12345))
            .unwrap(),
    };
    use pulsebeam_core::fabric::Profile;
    let mut config = str0m::RtcConfig::new()
        .clear_codecs()
        .enable_opus(kind == str0m::media::MediaKind::Audio, false)
        .enable_h264(kind == str0m::media::MediaKind::Video && video_profile.is_none())
        .enable_vp8(video_profile == Some(Profile::Vp8))
        .enable_vp9(video_profile == Some(Profile::Vp9))
        .enable_av1(video_profile == Some(Profile::Av1) && !native)
        .set_rtp_mode(rtp_mode);
    if video_profile == Some(Profile::H264) {
        config
            .codec_config()
            .add_h264(96.into(), Some(97.into()), true, 0x42e01f);
    }
    if native && video_profile.is_some() {
        use str0m::rtp::{Extension, ExtensionMap};
        let mut extensions = ExtensionMap::empty();
        extensions.set(3, Extension::TransportSequenceNumber);
        extensions.set(4, Extension::RtpMid);
        config = config.set_extension_map(extensions);
    }
    if native && video_profile == Some(Profile::Av1) {
        use str0m::{
            format::{Codec, FormatParams},
            media::Frequency,
        };
        config.codec_config().add_config(
            45.into(),
            Some(46.into()),
            Codec::Av1,
            Frequency::NINETY_KHZ,
            None,
            FormatParams::parse_line("level-idx=5;profile=0;tier=0"),
        );
    }
    let capabilities = video_profile
        .filter(|profile| *profile != Profile::H264)
        .map(|profile| {
            use pulsebeam_rtc::{
                PacketFeedbackKind, RtpCapabilities, RtpCodecCapability, RtpCodecParameters,
                RtpConfigurationLimits,
            };
            let (name, fmtp) = match profile {
                Profile::Vp8 => ("vp8", Default::default()),
                Profile::Vp9 => ("vp9", [("profile-id".into(), "0".into())].into()),
                Profile::Av1 => ("av1", Default::default()),
                _ => panic!("unsupported fixture codec"),
            };
            RtpCapabilities {
                codecs: vec![RtpCodecCapability {
                    parameters: RtpCodecParameters {
                        name: Some(name.into()),
                        clock_rate: 90_000,
                        channels: None,
                        fmtp,
                        feedback: if profile == Profile::Vp8 {
                            ["transport-cc".into(), "nack pli".into(), "nack".into()].into()
                        } else {
                            ["transport-cc".into(), "nack pli".into()].into()
                        },
                    },
                    repair: profile == Profile::Vp8,
                }],
                extensions: crate::control::rtp::transport_capabilities(
                    &crate::control::rtp::capabilities(),
                )
                .unwrap()
                .extensions,
                feedback: PacketFeedbackKind::TransportWide,
                limits: RtpConfigurationLimits::default(),
            }
        });
    if kind == str0m::media::MediaKind::Video
        && (direction == str0m::media::Direction::RecvOnly
            || video_profile == Some(Profile::H264)
            || native && matches!(video_profile, Some(Profile::Vp9 | Profile::Av1)))
    {
        config = config.set_extension(13, crate::rtp::dd_extension());
    }
    let mut peer = config.build(clock.monotonic.into());
    peer.add_local_candidate(
        str0m::Candidate::builder()
            .udp()
            .host(remote)
            .build()
            .unwrap(),
    );
    let mut changes = peer.sdp_api();
    let peer_mid = changes.add_media(kind, direction, None, None, None);
    let channel = data_stream.map(|stream| {
        changes.add_channel_with_config(str0m::channel::ChannelConfig {
            label: "fabric-test".into(),
            protocol: "".into(),
            negotiated: Some(stream.get()),
            ordered: false,
            reliability: str0m::channel::Reliability::MaxRetransmits { retransmits: 0 },
        })
    });
    let signaling = native.then(|| crate::participant::signaling::web_resource_config().unwrap());
    let resource_channel = signaling.map(|_| {
        changes.add_channel_with_config(str0m::channel::ChannelConfig {
            label: pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_LABEL.to_string(),
            protocol: String::new(),
            negotiated: Some(pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL),
            ordered: false,
            reliability: str0m::channel::Reliability::MaxRetransmits { retransmits: 0 },
        })
    });
    let (offer, pending) = changes.apply().unwrap();
    let capabilities = if native
        && matches!(
            video_profile,
            Some(Profile::H264 | Profile::Vp9 | Profile::Av1)
        ) {
        Some(
            crate::control::rtp::transport_capabilities(&crate::control::rtp::capabilities())
                .unwrap(),
        )
    } else {
        capabilities
    };
    let mut offer_sdp = offer.to_sdp_string();
    if kind == str0m::media::MediaKind::Video {
        // The fixture emits early reduced-size feedback from its direct RTP API.
        offer_sdp = offer_sdp.replace("a=rtcp-mux\r\n", "a=rtcp-mux\r\na=rtcp-rsize\r\n");
    }
    let mut negotiator = crate::control::Negotiator::new(vec![LocalCandidate::Udp(local)]);
    // Exercise payload eviction on direct receivers with two full samples.
    if matches!(video_profile, Some(Profile::Vp8 | Profile::H264))
        && direction == str0m::media::Direction::RecvOnly
    {
        negotiator.limits.max_retransmission_bytes = 1_232;
    }
    if native && data_stream.is_some() {
        negotiator.limits.max_buffered_data_bytes =
            pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES.into();
    }
    let (mut accepted, answer, mut resources) = negotiator
        .create_answer(
            offer_sdp,
            crate::control::ufrag::test_credentials(),
            clock.monotonic,
            capabilities,
        )
        .unwrap();
    let (mid, codec) = match direction {
        str0m::media::Direction::SendOnly => {
            let inbound = accepted.session.inbound_media.first().unwrap();
            (inbound.mid.as_ref(), *inbound.codecs.first().unwrap())
        }
        _ => {
            let sender = accepted.session.senders.first().unwrap();
            (sender.mid.as_ref(), sender.codec)
        }
    };
    let mid = Mid::new(mid).unwrap();
    if let Some(signaling) = signaling {
        resources.web_resource_channel = Some(
            accepted
                .connection
                .install_data_channel(clock.monotonic.into(), signaling)
                .unwrap(),
        );
    }
    peer.sdp_api()
        .accept_answer(
            pending,
            str0m::change::SdpAnswer::from_sdp_string(&answer).unwrap(),
        )
        .unwrap();
    let participant_id =
        entity::ParticipantId::new(if direction == str0m::media::Direction::SendOnly {
            "publisher"
        } else {
            "receiver"
        })
        .unwrap();
    let connection_id = entity::ConnectionId::new();
    let config = ConnectionConfig {
        scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-match").unwrap()).into(),
        participant_id,
        connection_id,
        profile: if native {
            SignalingProtocol::State
        } else if direction == str0m::media::Direction::SendOnly {
            SignalingProtocol::Whip
        } else {
            SignalingProtocol::Whep
        },
        authorization_expiry: crate::entity::fixture_authorization_expiry(),
        rtc: accepted.into(),
        resources,
    };
    let pair = Pair {
        peer,
        clock,
        local,
        remote,
        received: Vec::new(),
        resource_channel,
        resource_sequence: 0,
        data_received: Vec::new(),
        refresh: Vec::new(),
        rtp_loss: None,
    };
    (
        (pair, config, mid, peer_mid, codec.payload_type, channel),
        answer,
    )
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn opaque_channel_projects_capture_time_and_returns_only_authorized_refresh() {
    exercise_native_channel(
        ChannelPath::Direct,
        pulsebeam_proto::state::OpaqueOptions {
            require_capture_time: true,
            refreshable: true,
            ..Default::default()
        },
    )
    .await;
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn reliable_native_data_uses_the_exact_sctp_packet_match() {
    exercise_native_channel(
        ChannelPath::Direct,
        pulsebeam_proto::state::OpaqueOptions::topic(pulsebeam_proto::state::DataDelivery::Ordered),
    )
    .await;
}

enum ChannelPath {
    Direct,
    #[cfg(not(feature = "sim"))]
    Remote,
}

#[cfg(not(feature = "sim"))]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn remote_member_data_keeps_the_channel_across_session_replacement() {
    use pulsebeam_proto::state::{DataDelivery, OpaqueOptions};
    for options in [
        OpaqueOptions::topic(DataDelivery::Ordered),
        OpaqueOptions {
            require_capture_time: true,
            ..Default::default()
        },
    ] {
        pulsebeam_runtime::time::timeout(
            Duration::from_secs(8),
            exercise_native_channel(ChannelPath::Remote, options),
        )
        .await
        .unwrap();
    }
}

const FIRST_RESOURCE: u64 = pulsebeam_proto::state::datagram::WEB_RESOURCE_KEY_BIT + 1;
const SECOND_RESOURCE: u64 = FIRST_RESOURCE + 1;

impl Pair {
    fn send_resource(
        &mut self,
        owner: &mut Connection,
        request: &pulsebeam_proto::state::ResourceRequest,
    ) {
        use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
        use pulsebeam_proto::state::datagram::{MAX_CONTROL_BYTES, encode_resource_request};
        let id = self.resource_channel.unwrap();
        for _ in 0..40 {
            if owner.web_resource_channel.is_some() && self.peer.channel(id).is_some() {
                break;
            }
            self.step(owner, None);
        }
        let payload = encode_resource_request(request, MAX_CONTROL_BYTES).unwrap();
        let packet = SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES)
            .unwrap()
            .packet(self.resource_sequence, 0, &payload)
            .unwrap();
        self.resource_sequence += 1;
        assert!(self.peer.channel(id).unwrap().write(true, &packet).unwrap());
        self.step(owner, None);
    }

    fn send_media(
        &mut self,
        owner: &mut Connection,
        control: &mut crate::control::native::fixture::NativeControl,
        resource: u64,
        source: Option<&crate::track::Track>,
        rtp: &pulsebeam_proto::state::RtpParameters,
        receive: Option<pulsebeam_proto::state::resource_settings::Receive>,
    ) -> pulsebeam_proto::state::ResourceRequest {
        use pulsebeam_proto::{
            native_lite::{Direction, ExtensionForm, ResourceCarrier, RtpProfile},
            state::{self as wire, control_intent::Action, resource_request::Attachment},
        };
        let settings = Some(wire::ResourceSettings {
            enabled: Some(true),
            receive,
        });
        let (direction, action) = match source {
            None => (
                Direction::ClientToEdge,
                Action::Publication(wire::ControlPublication {
                    name: "selected".into(),
                    profile_id: 1,
                    settings,
                    ..Default::default()
                }),
            ),
            Some(track) => (
                Direction::EdgeToClient,
                Action::Subscription(wire::ControlSubscription {
                    room: track.meta().room.room.to_string(),
                    publication_id: track.id().as_str(),
                    profile_id: 1,
                    settings,
                    ..Default::default()
                }),
            ),
        };
        if resource == FIRST_RESOURCE {
            let form = if rtp.extmap_allow_mixed == Some(true) {
                ExtensionForm::Mixed
            } else if rtp.header_extensions.iter().any(|ext| ext.id > 14) {
                ExtensionForm::TwoByte
            } else {
                ExtensionForm::OneByte
            };
            control.web_profiles(vec![
                RtpProfile::from_applied_media(1, direction, ResourceCarrier::Web, form, rtp)
                    .unwrap(),
            ]);
        }
        let request = wire::ResourceRequest {
            generation: 1,
            intent: Some(wire::ControlIntent {
                resource,
                revision: 1,
                action: Some(action),
            }),
            attachment: Some(Attachment::Web(
                wire::WebRtpInstance::try_from(rtp).unwrap(),
            )),
        };
        self.send_resource(owner, &request);
        control
            .service(|id| source.filter(|track| track.id() == id))
            .unwrap();
        request
    }
}

fn channel_request(
    source: Option<&crate::track::Track>,
    stream: NonZeroU16,
    options: pulsebeam_proto::state::OpaqueOptions,
) -> pulsebeam_proto::state::ResourceRequest {
    use pulsebeam_proto::state::{
        self as wire, control_intent::Action, resource_request::Attachment,
    };
    let settings = Some(wire::ResourceSettings {
        enabled: Some(true),
        receive: None,
    });
    let action = match source {
        None => Action::Publication(wire::ControlPublication {
            name: "cursor".into(),
            profile_id: if options.topic_delivery.is_some() {
                1
            } else {
                3
            },
            settings,
            opaque: Some(options),
            binding_id: None,
        }),
        Some(track) => Action::Subscription(wire::ControlSubscription {
            room: track.meta().room.room.to_string(),
            publication_id: track.id().as_str(),
            profile_id: match track {
                crate::track::Track::Data(data) if data.facts.clock_rate == 48_000 => 4,
                _ => 2,
            },
            settings,
            binding_id: None,
        }),
    };
    wire::ResourceRequest {
        generation: 1,
        intent: Some(wire::ControlIntent {
            resource: FIRST_RESOURCE,
            revision: 1,
            action: Some(action),
        }),
        attachment: Some(Attachment::Sctp(wire::SctpRtpInstance {
            stream_id: stream.get().into(),
            primary: if source.is_some() { 2 } else { 1 },
            rtcp_sender: 99,
        })),
    }
}

fn fabric_confirmation(
    control: &mut crate::control::native::fixture::NativeControl,
    owner: &mut Connection,
    source: Option<&crate::track::Track>,
) -> Option<pulsebeam_proto::state::ControlLive> {
    use pulsebeam_proto::state::control_result::Outcome;
    match fabric_observation(control, owner, source)? {
        Outcome::Live(live) => Some(live),
        other => panic!("expected live resource: {other:?}"),
    }
}

fn fabric_observation(
    control: &mut crate::control::native::fixture::NativeControl,
    owner: &mut Connection,
    source: Option<&crate::track::Track>,
) -> Option<pulsebeam_proto::state::control_result::Outcome> {
    use pulsebeam_proto::state::{control_result::Outcome, datagram};
    control
        .service(|id| source.filter(|track| track.id() == id))
        .unwrap();
    let bytes = owner.native_handoff.as_mut().unwrap().output_datagram()?;
    let result = datagram::decode_resource_observation(&bytes, datagram::MAX_CONTROL_BYTES)
        .unwrap()
        .result
        .unwrap();
    assert_eq!(result.revision, 1);
    if let Some(Outcome::Live(binding) | Outcome::Waiting(binding)) = &result.outcome {
        assert_eq!(result.resource, binding.binding_id);
    }
    result.outcome
}

async fn exercise_native_channel(
    route: ChannelPath,
    options: pulsebeam_proto::state::OpaqueOptions,
) {
    use crate::socket::bindings::FabricRtpFixture;
    use str0m::media::{Direction, MediaKind};

    let sid = NonZeroU16::new(2).unwrap();
    let (mut publisher, mut config, _, _, _, peer_channel) = endpoint_pair_with_control(
        MediaKind::Audio,
        Direction::SendOnly,
        false,
        Some(sid),
        true,
    );
    let (mut subscriber, mut receiver, _, _, _, subscriber_channel) = endpoint_pair_with_control(
        MediaKind::Audio,
        Direction::RecvOnly,
        false,
        Some(sid),
        true,
    );
    let now = super::native_data::unix_now();
    let mut control = fabric_native_control(&mut config, now);
    let mut subscriber_control = fabric_native_control(&mut receiver, now);
    let mut fixture = FabricRtpFixture::new(config, receiver, false);
    let mut fabric = crate::fabric::Control::new();
    let mut captured = fabric.capture_publication_actor();
    fixture.set_fabric(fabric.clone());
    publisher.connect(fixture.publisher());
    subscriber.connect(fixture.receiver());

    publisher.send_resource(fixture.publisher(), &channel_request(None, sid, options));
    control.service(|_| None).unwrap();
    let (owner, mut sink) = fixture.publisher_with_sink();
    owner.begin_native_control_turn(publisher.clock.monotonic, &mut sink);
    assert!(fabric_confirmation(&mut control, owner, None).is_none());
    let peer_channel = peer_channel.unwrap();
    for _ in 0..32 {
        let (owner, mut sink) = fixture.publisher_with_sink();
        publisher.step_with_sink(owner, None, &mut sink);
    }
    assert!(publisher.peer.channel(peer_channel).is_some());
    let live = fabric_confirmation(&mut control, fixture.publisher(), None)
        .expect("the publication actor accepted the source");
    let id = PublicationKey::Data(live.publication_id.parse().unwrap());
    let track = fixture.take_published_track(id).unwrap();
    assert_eq!(track.id().as_str(), live.track.unwrap().publication_id);
    let crate::track::Track::Data(data) = &track else {
        panic!("opaque publication")
    };
    assert_eq!(
        data.facts.clock_rate,
        if options.topic_delivery.is_some() {
            90_000
        } else {
            48_000
        }
    );
    assert_eq!(data.facts.topic_delivery, options.topic_delivery);
    assert_eq!(
        data.facts.require_capture_time,
        options.require_capture_time
    );
    let (_, encoding, source) = fixture
        .publisher()
        .native_data_direct_source(FIRST_RESOURCE)
        .unwrap();
    let anchor = crate::fabric::PublisherAnchor {
        publication: id,
        emission: crate::fabric::Emission::opaque(data.facts).unwrap(),
        connection: track.meta().connection_id,
        incarnation: track.fabric_data_source().unwrap(),
    };
    let sample = |owner: &mut Connection, anchor| {
        let mut receipt = crate::fabric::NetworkPublisher {
            anchor,
            source: &source,
            primary: *encoding.primary,
        }
        .sample(None);
        owner.poll_publisher_requests(Instant::now());
        receipt
            .try_recv()
            .ok()
            .flatten()
            .map(|sample| sample.sequence)
    };
    assert_eq!(sample(fixture.publisher(), anchor), Some(0));
    assert_eq!(
        sample(
            fixture.publisher(),
            crate::fabric::PublisherAnchor {
                incarnation: NonZeroU64::MAX,
                ..anchor
            }
        ),
        None
    );
    assert_eq!(
        sample(
            fixture.publisher(),
            crate::fabric::PublisherAnchor {
                connection: crate::entity::ConnectionId::new(),
                ..anchor
            }
        ),
        None
    );
    let mut service =
        pulsebeam_runtime::rt::ManagedService::without_socket(captured.try_recv().unwrap());
    prepare_fabric_test_subscription(
        &mut fixture,
        &mut subscriber_control,
        &mut subscriber,
        &track,
        sid,
    );
    let reference = FIRST_RESOURCE;
    let sctp = fixture
        .publisher()
        .native_data
        .publication_installation(reference)
        .unwrap();
    let scope = pulsebeam_rtc::PrimaryRtp::new(
        1,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
    )
    .unwrap()
    .with_metadata(
        pulsebeam_proto::data_endpoint::SCTP_DD_ID,
        pulsebeam_proto::data_endpoint::SCTP_ACT_ID,
    )
    .unwrap();
    let send = |fixture: &mut FabricRtpFixture, sequence, bytes: &[u8]| {
        publisher.clock.monotonic = publisher.clock.monotonic.max(Instant::now());
        let mut wire = Vec::with_capacity(scope.wire_budget());
        assert!(scope.write(
            pulsebeam_rtc::ChannelPacket {
                sequence,
                timestamp: 10,
                marker: true,
                payload: bytes,
                capture_time: options.require_capture_time.then_some(&[23; 8]),
                ..Default::default()
            },
            &mut wire
        ));
        assert!(
            publisher
                .peer
                .channel(peer_channel)
                .unwrap()
                .write(true, &wire)
                .unwrap()
        );
        for _ in 0..16 {
            let (owner, mut sink) = fixture.publisher_with_sink();
            publisher.step_with_sink(owner, None, &mut sink);
        }
    };
    match route {
        ChannelPath::Direct => exercise_direct_data_match(
            &mut fixture,
            &mut subscriber_control,
            &track,
            (&mut subscriber, subscriber_channel.unwrap(), reference),
            (fabric, &mut service),
            (source.clone(), sctp),
            send,
        ),
        #[cfg(not(feature = "sim"))]
        ChannelPath::Remote => {
            exercise_member_data_match(
                &mut fixture,
                &mut subscriber_control,
                &track,
                (&mut subscriber, subscriber_channel.unwrap()),
                (source.clone(), encoding),
                send,
            )
            .await;
            return;
        }
    }
    assert_eq!(
        fixture
            .publisher()
            .poll_channel_feedback(publisher.clock.monotonic),
        None
    );
    for _ in 0..16 {
        publisher.step(fixture.publisher(), None);
    }
    let channel = pulsebeam_rtc::ChannelWire::new(scope, 99, true).unwrap();
    let requests = publisher
        .data_received
        .iter()
        .filter(|msg| msg.id == peer_channel)
        .filter(|msg| {
            matches!(
                channel.parse(pulsebeam_rtc::RtpDirection::Receive, &msg.data),
                Ok(pulsebeam_rtc::ChannelMessage::Control(feedback)) if feedback.refresh
            )
        })
        .count();
    assert_eq!(requests, usize::from(options.refreshable));
    assert_eq!(sample(fixture.publisher(), anchor), Some(65_537));
    drop(service);
    assert_eq!(sample(fixture.publisher(), anchor), None);
}

#[cfg(not(feature = "sim"))]
async fn exercise_member_data_match(
    fixture: &mut crate::socket::bindings::FabricRtpFixture,
    control: &mut crate::control::native::fixture::NativeControl,
    track: &crate::track::Track,
    (subscriber, channel): (&mut Pair, str0m::channel::ChannelId),
    (source, encoding): (crate::fabric::Source, crate::fabric::RtpSourceEncoding),
    mut send: impl FnMut(&mut crate::socket::bindings::FabricRtpFixture, u16, &[u8]),
) {
    use crate::cluster::fabric::{
        provision::Event, routing::Output, session::fixture::loopback_pair,
    };
    use pulsebeam_runtime::sync::{CancellationToken, Notify};
    use std::cell::Cell;
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [origin, leaf] = loopback_pair(
        dirs.each_ref().map(tempfile::TempDir::path),
        track.meta().room.fabric_namespace(),
        std::num::NonZeroUsize::MIN,
        true,
    )
    .await
    .unwrap();
    let (_publisher, _activity, _) =
        crate::control::lifecycle::TrackLifecycle::fixture_member_subscriptions(
            origin.registrar().unwrap(),
            track.clone(),
            encoding,
            source,
            fixture.publisher().signaling_profile,
            fixture.receiver(),
            [],
        );
    let reports = fixture.take_reports();
    let (mut release, mut changes) =
        crate::control::controller::ControllerActor::fixture_remote_subscriptions(
            leaf.registrar().unwrap(),
            origin.boot(),
            track,
            fixture.receiver(),
            reports,
        );
    let mut launched = fixture
        .receiver()
        .fabric
        .as_mut()
        .unwrap()
        .capture_publication_actor();
    let installation = fixture
        .receiver()
        .native_receivers
        .channel_installation(FIRST_RESOURCE)
        .unwrap();
    let wire = pulsebeam_rtc::PrimaryRtp::new(
        2,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
    )
    .unwrap()
    .with_metadata(
        pulsebeam_proto::data_endpoint::SCTP_DD_ID,
        pulsebeam_proto::data_endpoint::SCTP_ACT_ID,
    )
    .unwrap();
    let demand = Cell::new(0);
    let copies = Cell::new(0);
    let progress = Notify::new();
    let emit = |_, event: Event<'_>| {
        match event {
            Event::Control(Output::Publisher(id, mask)) => {
                assert_eq!(id, track.id().publication_id());
                demand.set(mask);
            }
            Event::Control(Output::Observed(_, items)) => copies.set(copies.get() + items.len()),
            Event::Control(Output::Local(_)) => {}
            other => panic!("{other:?}"),
        }
        progress.notify_one();
    };
    let scenario = async {
        assert_eq!(fixture.apply_changes(&mut changes), 1);
        let mut previous: Option<(u16, u32)> = None;
        for (index, input) in [u16::MAX, 0, 1].into_iter().enumerate() {
            while demand.get() == 0 {
                progress.notified().await;
            }
            let mut service =
                pulsebeam_runtime::rt::ManagedService::without_socket(launched.try_recv().unwrap());
            let payload = input.to_be_bytes();
            send(fixture, input, &payload);
            while copies.get() <= index {
                progress.notified().await;
            }
            crate::fabric::turn(&mut service);
            assert_eq!(fixture.apply_changes(&mut changes), 1);
            let owner = fixture.receiver();
            let authority = owner
                .settle_direct_installs()
                .find(crate::fabric::Match::is_live)
                .unwrap();
            assert_eq!(
                owner.native_receivers.channel_installation(FIRST_RESOURCE),
                Some(installation)
            );
            if index == 0 {
                assert_eq!(
                    fabric_confirmation(control, owner, Some(track))
                        .unwrap()
                        .binding_id,
                    FIRST_RESOURCE
                );
            }
            subscriber.clock.monotonic = subscriber.clock.monotonic.max(Instant::now());
            subscriber.data_received.clear();
            owner.drain_direct_rtp(subscriber.clock.monotonic);
            for _ in 0..16 {
                subscriber.step(owner, None);
            }
            let mut messages = subscriber
                .data_received
                .iter()
                .filter(|message| message.id == channel);
            let packet = wire.parse(&messages.next().unwrap().data).unwrap();
            assert!(messages.next().is_none());
            assert_eq!(packet.payload, payload);
            if matches!(track,crate::track::Track::Data(data) if data.facts.require_capture_time) {
                assert_eq!(packet.capture_time, Some(&[23; 8][..]));
            }
            let coordinates = (packet.sequence, packet.timestamp);
            if let Some((prior, timestamp)) = previous.replace(coordinates) {
                assert_eq!(coordinates, (prior.wrapping_add(1), timestamp));
            }
            let left = origin.disable(1, 2, emit).unwrap();
            let right = leaf.disable(2, 1, emit).unwrap();
            assert_eq!(demand.get(), 0);
            assert!(!authority.is_live());
            drop(service);
            // Both orderings: settle the loss first or let the incoming
            // replacement overtake the endpoint's pending sweep.
            if index != 1 {
                drop(owner.settle_direct_installs());
                assert_eq!(
                    fabric_observation(control, owner, Some(track)),
                    None,
                    "supply loss must not withdraw the continuing DATA channel"
                );
                assert!(matches!(
                    owner.transport.data_channel_installation(installation),
                    Some(pulsebeam_rtc::DataChannelInstallationState::Open { .. })
                ));
            }
            if index == 2 {
                release(FIRST_RESOURCE);
                assert_eq!(fixture.apply_changes(&mut changes), 1);
                assert!(!matches!(
                    fixture
                        .receiver()
                        .transport
                        .data_channel_installation(installation),
                    Some(pulsebeam_rtc::DataChannelInstallationState::Open { .. })
                ));
                assert!(fixture.receiver().disconnect_reason.is_none());
                break;
            }
            leaf.restore(right, 1232, 1232, emit).unwrap();
            origin.restore(left, 1232, 1232, emit).unwrap();
        }
    };
    let stop = CancellationToken::new();
    pulsebeam_runtime::select! {
        result=origin.run(stop.clone(),emit)=>panic!("origin stopped: {result:?}"),
        result=leaf.run(stop.clone(),emit)=>panic!("leaf stopped: {result:?}"),
        ()=scenario=>{}
    }
}

fn exercise_direct_data_match(
    fixture: &mut crate::socket::bindings::FabricRtpFixture,
    subscriber_control: &mut crate::control::native::fixture::NativeControl,
    track: &crate::track::Track,
    (subscriber, subscriber_channel, reference): (&mut Pair, str0m::channel::ChannelId, u64),
    (fabric, service): (
        crate::fabric::Control,
        &mut pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
    ),
    (source, foreign): (
        crate::fabric::Source,
        pulsebeam_rtc::DataChannelInstallation,
    ),
    mut send: impl FnMut(&mut crate::socket::bindings::FabricRtpFixture, u16, &[u8]),
) {
    let id = track.id();
    let channel = foreign.channel();
    let local = fixture
        .receiver()
        .native_receivers
        .channel_installation(reference)
        .unwrap();
    assert_eq!(foreign.channel(), local.channel());
    assert_ne!(foreign, local);
    // No packed receiving route or DATA control receipt is needed for install.
    use crate::fabric::subscriber::{Interests, Target};
    let mut turn = || crate::fabric::turn(service);
    let mut interests = Interests::default();
    let target = Target {
        connection: fixture.receiver().connection_id,
        receiver: Some(reference),
    };
    let mut change = interests.replace(id, &[target].into());
    let grant = change.opened.pop().unwrap();
    let wrong_incarnation = if track.fabric_data_source() == Some(NonZeroU64::MIN) {
        NonZeroU64::MAX
    } else {
        NonZeroU64::MIN
    };
    let wrong = crate::fabric::Import::new(&fabric, id, source.emission(), wrong_incarnation, None)
        .unwrap();
    assert!(!fixture.receiver().install_direct_rtp(
        &wrong.publisher().source(),
        crate::participant::DirectInput::Link,
        grant.clone(),
    ));
    assert!(fixture.receiver().install_direct_rtp(
        &source,
        crate::participant::DirectInput::Link,
        grant.clone(),
    ));
    assert_eq!(fixture.receiver().settle_direct_installs().count(), 0);
    turn();
    let report = fixture.receiver().settle_direct_installs().next().unwrap();
    assert_eq!(
        report.install_state(),
        crate::fabric::InstallState::Installed
    );
    let installed = fabric_confirmation(subscriber_control, fixture.receiver(), Some(track))
        .expect("the exact match acknowledges the prepared subscription");
    assert_eq!(installed.publication_id, id.as_str());
    assert_eq!(installed.binding_id, reference);
    let owner = fixture.receiver();
    assert!(!owner.native_receivers.contains_source(id));
    let payload: &[u8] = b"opaque";
    let wire = pulsebeam_rtc::PrimaryRtp::new(
        2,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
    )
    .unwrap()
    .with_metadata(
        pulsebeam_proto::data_endpoint::SCTP_DD_ID,
        pulsebeam_proto::data_endpoint::SCTP_ACT_ID,
    )
    .unwrap();
    let request = pulsebeam_rtc::ChannelWire::new(wire, 99, true)
        .unwrap()
        .receiver_report("viewer", None, true)
        .unwrap();
    let mut first = None;
    for position in [u16::MAX, 0] {
        send(fixture, position, payload);
        turn();
        subscriber.clock.monotonic = subscriber.clock.monotonic.max(Instant::now());
        fixture
            .receiver()
            .drain_direct_rtp(subscriber.clock.monotonic);
        subscriber.data_received.clear();
        for _ in 0..16 {
            subscriber.step(fixture.receiver(), None);
        }
        let mut messages = subscriber
            .data_received
            .iter()
            .filter(|message| message.id == subscriber_channel);
        let message = messages.next().unwrap();
        assert!(
            messages.next().is_none(),
            "one authorized copy per subscription"
        );
        let received = wire.parse(&message.data).unwrap();
        assert!(received.marker);
        assert_eq!(received.payload, payload);
        let coordinates = (received.sequence, received.timestamp);
        if matches!(track, crate::track::Track::Data(data) if data.facts.require_capture_time) {
            assert_eq!(received.capture_time, Some(&[23; 8][..]));
        }
        assert!(
            subscriber
                .peer
                .channel(subscriber_channel)
                .unwrap()
                .write(true, &request)
                .unwrap()
        );
        for _ in 0..16 {
            subscriber.step(fixture.receiver(), None);
        }
        fixture
            .publisher()
            .poll_channel_feedback(subscriber.clock.monotonic);
        if let Some((sequence, timestamp)) = first.replace(coordinates) {
            assert_eq!(coordinates, (sequence.wrapping_add(1), timestamp));
        }
    }
    subscriber.data_received.clear();
    send(fixture, 1, payload);
    turn();
    assert_eq!(interests.replace(id, &Default::default()).closed.len(), 1);
    fixture
        .receiver()
        .drain_direct_rtp(subscriber.clock.monotonic);
    assert!(!report.is_live());
    let retire = subscriber_control.retirement_command(reference).unwrap();
    fixture.receiver().retire_closed_direct_rtp(&grant);
    subscriber_control.command(retire);
    let (owner, mut sink) = fixture.receiver_with_sink();
    owner.begin_native_control_turn(subscriber.clock.monotonic, &mut sink);
    owner.complete_native_receiver_cutoff(reference, true);
    assert!(owner.native_receivers.receivers.contains_key(&reference));
    owner.handle_event(
        subscriber.clock.monotonic,
        Event::DataChannel(DataChannelEvent::ResetComplete {
            channel,
            installation: Some(foreign),
        }),
        &mut sink,
    );
    assert!(owner.native_receivers.receivers.contains_key(&reference));
    // The reciprocal stream reset waits for the delayed SACK of the final PLI.
    subscriber.clock.monotonic = subscriber
        .clock
        .monotonic
        .checked_add(Duration::from_millis(200))
        .unwrap();
    for _ in 0..128 {
        let (owner, mut sink) = fixture.receiver_with_sink();
        subscriber.step_with_sink(owner, None, &mut sink);
        if !owner.native_receivers.receivers.contains_key(&reference) {
            break;
        }
    }
    assert!(
        !fixture
            .receiver()
            .native_receivers
            .receivers
            .contains_key(&reference)
    );
    assert!(fixture.receiver().disconnect_reason.is_none());
    assert!(
        !subscriber
            .data_received
            .iter()
            .any(|message| message.id == subscriber_channel)
    );
}

fn fabric_native_control(
    config: &mut ConnectionConfig,
    now: u64,
) -> crate::control::native::fixture::NativeControl {
    use pulsebeam_proto::native_lite::RtpProfile;
    let mut control = fabric_native_control_with_capabilities(config, now, None);
    control.web_profiles(RtpProfile::sctp_templates(0).unwrap());
    control
}

fn fabric_native_control_with_capabilities(
    config: &mut ConnectionConfig,
    now: u64,
    capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
) -> crate::control::native::fixture::NativeControl {
    use crate::control::native::fixture::NativeControl;
    let expiry = now.checked_add(60).unwrap();
    let (control, handoff) = NativeControl::new(
        config.participant_id,
        config.connection_id,
        config.scope.room.unwrap(),
        capabilities,
        expiry,
    );
    config.authorization_expiry =
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(expiry);
    config.resources.native_handoff = Some(handoff);
    control
}

fn prepare_fabric_test_subscription(
    fixture: &mut crate::socket::bindings::FabricRtpFixture,
    control: &mut crate::control::native::fixture::NativeControl,
    subscriber: &mut Pair,
    track: &crate::track::Track,
    stream: NonZeroU16,
) {
    subscriber.send_resource(
        fixture.receiver(),
        &channel_request(Some(track), stream, Default::default()),
    );
    control.service(|_| Some(track)).unwrap();
    let (owner, mut sink) = fixture.receiver_with_sink();
    owner.begin_native_control_turn(subscriber.clock.monotonic, &mut sink);
    for _ in 0..32 {
        let (owner, mut sink) = fixture.receiver_with_sink();
        subscriber.step_with_sink(owner, None, &mut sink);
    }
    assert!(fabric_confirmation(control, fixture.receiver(), Some(track)).is_none());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn authenticated_opus_observes_the_source_clock_and_fences_retired_media() {
    let (mut pair, config, mid, peer_mid, payload_type) = media_pair(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::SendOnly,
        false,
    );

    let offered = config.rtc.sdp.as_ref().unwrap().inbound_media[0].primary_ssrcs[0];
    let mut connection = Connection::new(config, std::task::Waker::noop().clone()).0;
    let mut reports = Default::default();
    let mut sink = PipelineSinkRef::new(&mut reports, &connection);
    pair.connect(&mut connection);
    assert!(
        connection
            .transport
            .sdp_receive_binding(mid, offered)
            .is_none()
    );
    let write = |pair: &mut Pair, timestamp, bytes: &'static [u8]| {
        pair.peer
            .writer(peer_mid)
            .unwrap()
            .write(
                payload_type.into(),
                pair.clock.monotonic.into(),
                MediaTime::from_millis(timestamp),
                bytes,
            )
            .unwrap();
    };
    write(&mut pair, 20, &[0xf8, 0xff, 0xfe]);
    let mut ingress = None;
    let mut observe = |packet: AuthenticatedRtp<'_>| {
        ingress = Some(
            RtpIngress::bind_whole(
                pulsebeam_core::fabric::Profile::Opus,
                packet.binding(),
                ExtensionForm::OneByte,
                &[],
                Anchors::default(),
                Limits {
                    positions: NonZeroU16::new(4).unwrap(),
                    max_age: Duration::from_millis(120),
                    max_idle: Duration::from_secs(2),
                },
            )
            .unwrap(),
        );
    };
    for _ in 0..200 {
        pair.step_with_sink(&mut connection, Some(&mut observe), &mut sink);
        if !sink.published().is_empty() {
            break;
        }
    }
    let publication_id = connection.upstream.publication_for_mid(mid).unwrap();
    assert_eq!(sink.published(), [publication_id]);
    let lifetime = PublicationLifetime(1);
    connection.apply(
        &mut sink,
        ParticipantEffect::TrackPublished { publication_id },
        lifetime,
    );
    connection.authorization_expiry =
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(native_data::unix_now());
    assert!(
        connection
            .prepare_whip_rtp_ingress(publication_id)
            .is_none()
    );
    connection.authorization_expiry =
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(native_data::unix_now() + 60);
    let (authorized, qualified) = connection.prepare_whip_rtp_ingress(publication_id).unwrap();
    assert_eq!(authorized.id, publication_id);
    let ingress = ingress.unwrap();
    assert_eq!(qualified.primary_ssrc(), ingress.primary_ssrc());
    let mut control = crate::fabric::Control::new();
    let mut actors = control.capture_publication_actor();
    connection.fabric = Some(control.clone());
    let primary = ingress.primary_ssrc();
    let (_, source) = connection
        .install_encodings(publication_id, lifetime, [ingress])
        .unwrap()
        .pop()
        .unwrap();
    let mut driver =
        pulsebeam_runtime::rt::ManagedService::without_socket(actors.try_recv().unwrap());
    let viewer = crate::entity::ConnectionId::new();
    let (port, mut subscriber) = control.subscriber(viewer, None).unwrap();
    let _installed = control
        .try_install(
            &source,
            &port,
            crate::fabric::subscriber::Subscriber::new(viewer, publication_id),
        )
        .unwrap();
    crate::fabric::turn(&mut driver);
    write(&mut pair, 60, &[0xf8, 0xff, 0xfe]);
    let mut received = None;
    for _ in 0..200 {
        pair.step_with_sink(&mut connection, None, &mut sink);
        drive_publication_at(&mut driver, pair.clock.monotonic).await;
        if let Some(delivery) = subscriber.try_receive() {
            received = Some(delivery);
            break;
        }
    }
    let received = received.unwrap();
    assert_eq!(received.packet.image.payload(), &[0xf8, 0xff, 0xfe]);
    connection.media_ingress[&primary].publisher.fence();
    assert!(!received.authority.is_live());
    write(&mut pair, 80, &[0xf8, 0xff, 0xfe]);
    for _ in 0..200 {
        pair.step_with_sink(&mut connection, None, &mut sink);
        drive_publication_at(&mut driver, pair.clock.monotonic).await;
        assert!(subscriber.try_receive().is_none());
    }
}

impl Connection {
    pub(crate) fn installed_publisher(
        &self,
        publication: PublicationKey,
    ) -> (u32, crate::fabric::Source) {
        let binding = self
            .media_ingress
            .values()
            .find(|binding| binding.publication() == publication)
            .unwrap();
        (binding.ingress.primary_ssrc(), binding.publisher.source())
    }

    fn splice_publishers(
        &mut self,
        publication: PublicationKey,
    ) -> (crate::fabric::Publisher, crate::fabric::Publisher) {
        let (primary, _) = self.installed_publisher(publication);
        let previous = self.media_ingress.remove(&primary).unwrap().publisher;
        let replacement = previous.successor();
        (previous, replacement)
    }
}

async fn drive_publication_at(
    driver: &mut pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
    at: Instant,
) {
    if let Some(delay) = at.checked_duration_since(Instant::now()) {
        pulsebeam_runtime::time::sleep(delay).await;
    }
    crate::fabric::turn(driver);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn authenticated_large_primary_and_rtx_fan_out_and_receiver_refresh_reaches_the_publisher() {
    use crate::socket::bindings::FabricRtpFixture;
    use pulsebeam_core::fabric::{Profile, wan::MediaBinding};
    use str0m::media::{Direction, KeyframeRequestKind, MediaKind};

    let (mut tx, tx_config, tx_leg, tx_mid, tx_pt) =
        media_pair(MediaKind::Video, Direction::SendOnly, true);
    let (mut rx, rx_config, _, rx_mid, _) = media_pair(MediaKind::Video, Direction::RecvOnly, true);
    let (ssrc, repair) = {
        let mut direct = tx.peer.direct_api();
        let stream = direct.stream_tx_by_mid(tx_mid, None).unwrap();
        (stream.ssrc(), stream.rtx().expect("negotiated RTX"))
    };
    let mut fixture = FabricRtpFixture::new(tx_config, rx_config, true);
    tx.connect(fixture.publisher());
    rx.connect(fixture.receiver());
    let now = tx.clock.monotonic.max(rx.clock.monotonic);
    tx.clock.monotonic = now;
    rx.clock.monotonic = now;
    let send = |tx: &mut Pair, sequence: u64, bytes: &[u8]| {
        tx.peer
            .direct_api()
            .stream_tx_by_mid(tx_mid, None)
            .unwrap()
            .write_rtp(
                str0m::rtp::RtpWrite::new(
                    tx_pt.into(),
                    sequence.into(),
                    9000,
                    tx.clock.monotonic.into(),
                    bytes,
                )
                .marker(true)
                .nackable(true),
            );
    };
    // Use an opaque NAL that fits the new envelope but not the old image.
    let mut bytes = [0x65; 1150];
    bytes[0] = 0x1f;
    bytes[1149] = 0xa5;
    send(&mut tx, 99, &bytes);
    let mut ingress = None;
    for _ in 0..200 {
        tx.step(
            fixture.publisher(),
            Some(&mut |packet: AuthenticatedRtp<'_>| {
                assert_eq!(packet.primary_ssrc, *ssrc);
                let binding = RtpIngress::bind_whole(
                    Profile::H264,
                    packet.binding(),
                    ExtensionForm::OneByte,
                    &[],
                    Anchors::default(),
                    Limits {
                        positions: NonZeroU16::new(64).unwrap(),
                        max_age: Duration::from_millis(120),
                        max_idle: Duration::from_secs(2),
                    },
                )
                .unwrap();
                assert_eq!(packet.wire_header().sequence, 99);
                let input = binding.prepare(packet).unwrap().unwrap();
                let pulsebeam_core::fabric::media_source::Input::Media(media) = input.input()
                else {
                    panic!("primary was padding")
                };
                assert_eq!(media.payload.len(), 1150);
                ingress = Some(binding);
            }),
        );
        if ingress.is_some() {
            break;
        }
    }
    let publication = fixture
        .publisher()
        .upstream
        .publication_for_mid(tx_leg)
        .unwrap();
    fixture
        .receiver()
        .negotiated
        .bind_fixture_receiver(publication);
    let (mut driver, observer) = fixture.install_stock(publication, ingress.unwrap());
    let mut observer = observer.unwrap();
    send(&mut tx, 100, &bytes);
    for _ in 0..200 {
        let (owner, mut sink) = fixture.publisher_with_sink();
        tx.step_with_sink(owner, None, &mut sink);
        drive_publication_at(&mut driver, tx.clock.monotonic).await;
        fixture.receiver().drain_direct_rtp(tx.clock.monotonic);
        if fixture
            .receiver()
            .media_egress
            .values()
            .any(|out| out.leg.projected_epoch().is_some())
        {
            break;
        }
    }
    rx.clock.monotonic = tx.clock.monotonic;
    for _ in 0..200 {
        rx.step_receiver(&mut fixture);
        if !rx.received.is_empty() {
            break;
        }
    }
    assert_eq!(rx.received.len(), 1);
    assert_eq!(rx.received[0].payload.as_ref(), bytes);
    assert!(rx.received[0].header.marker);

    let mut lost = bytes;
    lost[1] = 0x55;
    tx.rtp_loss = Some(RtpLoss {
        primary: *ssrc,
        repair: *repair,
        drop_sequence: Some(101),
        repair_udp_bytes: None,
    });
    send(&mut tx, 101, &lost);
    send(&mut tx, 102, &[0x1f, 0x10]);
    for _ in 0..200 {
        let (owner, mut sink) = fixture.publisher_with_sink();
        tx.step_with_sink(owner, None, &mut sink);
        drive_publication_at(&mut driver, tx.clock.monotonic).await;
        fixture.receiver().drain_direct_rtp(tx.clock.monotonic);
        rx.step_receiver(&mut fixture);
        if rx
            .received
            .iter()
            .any(|packet| packet.payload.as_ref() == lost)
        {
            break;
        }
    }
    let witness = tx.rtp_loss.take().unwrap();
    assert_eq!(witness.drop_sequence, None);
    assert!(matches!(witness.repair_udp_bytes, Some(1180..=1216)));
    let repaired = rx
        .received
        .iter()
        .find(|packet| packet.payload.as_ref() == lost)
        .expect("only the authenticated RTX copy can deliver the lost payload");
    assert!(repaired.header.marker);

    let frames: Vec<_> = std::iter::from_fn(|| observer.try_receive()).collect();
    assert_eq!(frames.len(), 3);
    let media_binding = MediaBinding::from_tuple([102, 0, 5, 6, 7, 8], 0).unwrap();
    let mut large_positions = Vec::new();
    for frame in frames {
        let offer = frame.packet;
        let expected = match offer.position {
            100 => &bytes,
            101 => &lost,
            102 => continue,
            other => panic!("unexpected source position {other}"),
        };
        large_positions.push(offer.position);
        assert_eq!(offer.image.payload(), expected);
        let mut image = [0; 1174];
        let sequence = 799 + u16::try_from(large_positions.len()).unwrap();
        assert_eq!(
            media_binding.write(sequence, &offer.image, &mut image),
            Ok(1174)
        );
        assert_eq!(image[0..2], [0x90, 0xe6]);
        let (hop, decoded) = media_binding.decode(&image).unwrap();
        assert_eq!(hop, sequence);
        assert_eq!(decoded.header().position.get(), offer.position);
        assert!(decoded.same_content(&offer.image));
    }
    assert_eq!(large_positions, [100, 101]);

    rx.peer
        .direct_api()
        .stream_rx_by_mid(rx_mid, None)
        .unwrap()
        .request_keyframe(KeyframeRequestKind::Pli);
    tx.refresh.clear();
    for _ in 0..250 {
        rx.step_receiver(&mut fixture);
        fixture.poll_stock_feedback(rx.clock.monotonic);
        tx.step(fixture.publisher(), None);
        if !tx.refresh.is_empty() {
            break;
        }
    }
    assert_eq!(tx.refresh.len(), 1);
    assert_eq!(tx.refresh[0].mid, tx_mid);
    assert_eq!(tx.refresh[0].kind, KeyframeRequestKind::Pli);
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn h264_dd_repair_and_structure_change_decode_on_nonfragmenting_udp() {
    decode_stock_h264_on_participant_udp(true).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn dd_free_h264_repairs_at_exact_protected_ceiling_on_participant_udp() {
    decode_stock_h264_on_participant_udp(false).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn native_maximum_encoded_opus_reaches_authenticated_rtp() {
    use crate::stock_rtc::{LoopbackMedia, NativeMediaEndpoint, assert_decoded_stock_opus};

    let opus = padded_stock_opus_packet(1_200);
    assert_decoded_stock_opus(opus.clone(), 960);

    // The observation socket must not inherit the narrower Fabric limit.
    let (mut publisher, config, _, primary) =
        NativePublisherUdp::connect_with_cap(LoopbackMedia::OpusPublisher, 1_500).await;
    let mut endpoint =
        NativeParticipantUdp::connect_with_publisher(LoopbackMedia::Opus, Some(config)).await;
    publisher.native.push_opus(opus.clone(), 960);
    let mut protected = None;
    let mut authenticated = false;
    for _ in 0..200 {
        let mut reports = Default::default();
        let mut sink = PipelineSinkRef::new(&mut reports, endpoint.fixture.publisher());
        publisher
            .step(
                endpoint.now,
                endpoint.fixture.publisher(),
                &mut sink,
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    assert_eq!(packet.primary_ssrc, primary.get());
                    assert_eq!(packet.wire_payload(), opus);
                    assert_eq!(packet.protected_bytes(), Some(1_236));
                    authenticated = true;
                }),
                |bytes| {
                    if let Some((ssrc, _)) = fixture_rtp(bytes) {
                        assert_eq!(ssrc, primary.get());
                        let base = 12 + usize::from(bytes[0] & 0x0f) * 4;
                        let extension = if bytes[0] & 0x10 != 0 {
                            4 + 4 * usize::from(u16::from_be_bytes([
                                bytes[base + 2],
                                bytes[base + 3],
                            ]))
                        } else {
                            0
                        };
                        assert_eq!(bytes[0] & 0x20, 0, "no RTP padding");
                        assert_eq!(bytes.len(), base + extension + opus.len() + 16);
                        assert!(protected.replace(bytes.len()).is_none());
                    }
                    true
                },
            )
            .await;
        endpoint.step(NativeMediaEndpoint::deliver);
        if authenticated {
            break;
        }
    }
    assert!(authenticated);
    eprintln!(
        "Native maximum input Opus protected UDP bytes: {}",
        protected.unwrap()
    );
}

#[cfg(feature = "transport-conformance")]
fn padded_stock_opus_packet(payload_bytes: usize) -> Vec<u8> {
    let source = crate::stock_rtc::stock_opus_packet();
    assert_eq!(source[0] & 3, 0, "single-frame stock packet");
    // Use Opus code 3 padding without changing the stock encoded frame.
    let mut opus = vec![source[0] | 3, 0b0100_0001];
    let mut remaining = payload_bytes - source.len() - 1;
    while remaining > 255 {
        opus.push(255);
        remaining -= 255;
    }
    opus.push(u8::try_from(remaining - 1).unwrap());
    opus.extend_from_slice(&source[1..]);
    opus.resize(payload_bytes, 0);
    opus
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn stock_opus_decodes_across_capped_whip_and_whep_udp() {
    use crate::stock_rtc::{LoopbackMedia, NativeMediaEndpoint, assert_decoded_stock_opus};
    use pulsebeam_core::fabric::Profile;

    const PUBLISHER_WIRE_BYTES: u16 = 1_232;
    let opus = padded_stock_opus_packet(1_196);
    let (mut publisher, config, mid, primary) =
        NativePublisherUdp::connect_with_cap(LoopbackMedia::OpusPublisher, PUBLISHER_WIRE_BYTES)
            .await;
    let mut endpoint = NativeParticipantUdp::connect_with_cap(
        LoopbackMedia::Opus,
        Some(config),
        PUBLISHER_WIRE_BYTES,
    )
    .await;
    let mut binding = None;
    publisher.native.push_opus(opus.clone(), 960);
    for _ in 0..200 {
        let mut reports = Default::default();
        let mut sink = PipelineSinkRef::new(&mut reports, endpoint.fixture.publisher());
        publisher
            .step(
                endpoint.now,
                endpoint.fixture.publisher(),
                &mut sink,
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    assert_eq!(packet.primary_ssrc, primary.get());
                    let negotiated = packet.binding();
                    let form = if negotiated.allow_mixed_extensions {
                        ExtensionForm::Mixed
                    } else {
                        ExtensionForm::OneByte
                    };
                    binding = Some(
                        RtpIngress::bind_whole(
                            Profile::Opus,
                            negotiated,
                            form,
                            &[],
                            Anchors::default(),
                            Limits {
                                positions: NonZeroU16::new(64).unwrap(),
                                max_age: Duration::from_millis(120),
                                max_idle: Duration::from_secs(2),
                            },
                        )
                        .expect("core-only Opus ingress must match the fixture emission"),
                    );
                }),
                |_| true,
            )
            .await;
        endpoint.step(NativeMediaEndpoint::deliver);
        if binding.is_some() {
            break;
        }
    }
    let publication = endpoint
        .fixture
        .publisher()
        .upstream
        .publication_for_mid(mid)
        .unwrap();
    let (initial, timestamp, _) = endpoint.install_stock(publication, binding.unwrap());
    let endpoint_original_ssrc = endpoint.udp.primary;
    let mut input = None;
    let mut output = None;
    let mut audio = None;
    for _ in 0..20 {
        let mut reports = Default::default();
        let mut sink = PipelineSinkRef::new(&mut reports, endpoint.fixture.publisher());
        publisher
            .step(
                endpoint.now,
                endpoint.fixture.publisher(),
                &mut sink,
                None,
                |_| true,
            )
            .await;
        endpoint.step(NativeMediaEndpoint::deliver);
    }
    publisher.native.push_opus(opus.clone(), 1920);
    for _ in 0..400 {
        let (owner, mut sink) = endpoint.fixture.publisher_with_sink();
        publisher
            .step(endpoint.now, owner, &mut sink, None, |bytes| {
                if let Some((ssrc, _)) = fixture_rtp(bytes) {
                    assert_eq!(ssrc, primary.get());
                    assert!(input.replace(bytes.len()).is_none());
                }
                true
            })
            .await;
        endpoint.step(|native, bytes| {
            if let Some((ssrc, sequence)) = fixture_rtp(bytes) {
                assert_eq!(ssrc, endpoint_original_ssrc);
                assert_eq!(sequence, initial);
                assert!(output.replace(bytes.len()).is_none());
            }
            native.deliver(bytes);
        });
        if let Some(frame) = endpoint.native.try_next_audio() {
            audio = Some(frame);
            break;
        }
    }
    let audio = audio.unwrap_or_else(|| {
        let recv = endpoint.fixture.receiver().transport.connection_stats();
        panic!("stock Opus did not reach fresh decode: publisher={input:?} receiver={output:?} receiver RTC={recv:?}");
    });
    assert_eq!(input, Some(usize::from(PUBLISHER_WIRE_BYTES)));
    assert!(
        (1_217..=usize::from(PUBLISHER_WIRE_BYTES)).contains(&output.unwrap()),
        "Opus delivery must fit the protected UDP ceiling"
    );
    assert_eq!(endpoint.udp.received_primary, 1);
    assert_eq!(audio.ssrc, endpoint.udp.primary);
    assert_eq!(audio.rtp_timestamp, timestamp);
    assert_eq!(audio.data, opus);
    assert_decoded_stock_opus(audio.data, audio.rtp_timestamp);
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn stock_h264_repairs_and_refreshes_on_capped_udp_without_primary_growth() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::H264, true).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn stock_av1_repairs_and_refreshes_on_capped_udp_without_primary_growth() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::Av1, false).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn stock_av1_crosses_workers_and_decodes_without_primary_growth() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::Av1, true).await;
}

#[cfg(feature = "transport-conformance")]
async fn prove_stock_video_on_capped_udp(profile: pulsebeam_core::fabric::Profile, split: bool) {
    use crate::stock_rtc::{
        LoopbackMedia, NativeMediaEndpoint, assert_decoded_stock_av1_keyframe,
        assert_decoded_stock_keyframe,
    };
    use pulsebeam_core::fabric::Profile;

    type Push = fn(&mut NativeMediaEndpoint);
    type Decode = fn(&pulsebeam_rtc_simulation::EncodedReceivedVideoFrame);
    let (publisher_media, receiver_media, push, decode): (
        LoopbackMedia,
        LoopbackMedia,
        Push,
        Decode,
    ) = match profile {
        Profile::H264 => (
            LoopbackMedia::H264Publisher,
            LoopbackMedia::H264,
            NativeMediaEndpoint::push_stock_h264,
            assert_decoded_stock_keyframe,
        ),
        Profile::Av1 => (
            LoopbackMedia::Av1Publisher,
            LoopbackMedia::Av1,
            NativeMediaEndpoint::push_stock_av1,
            assert_decoded_stock_av1_keyframe,
        ),
        _ => panic!("stock video test requires a video profile"),
    };
    let (mut publisher, config, mid, primary) = NativePublisherUdp::connect(publisher_media).await;
    let mut endpoint =
        NativeParticipantUdp::connect_with_topology(receiver_media, Some(config), 1_216, split)
            .await;
    assert!(publisher.native.dd_id.is_none() && endpoint.native.dd_id.is_none());
    publisher.ingress_socket = endpoint.fixture.publisher_socket();
    let mut binding = None;
    let mut publisher_repair = None;
    let mut initialized = false;
    let mut probe_wire_rtp = 0;
    let mut probe_auth_rtp = 0;
    let mut probe_payloads = Vec::new();
    push(&mut publisher.native);
    for _ in 0..200 {
        let mut reports = Default::default();
        let mut sink = PipelineSinkRef::new(&mut reports, endpoint.fixture.publisher());
        publisher
            .step(
                endpoint.now,
                endpoint.fixture.publisher(),
                &mut sink,
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    probe_auth_rtp += 1;
                    assert_eq!(packet.primary_ssrc, primary.get());
                    let repair = packet
                        .declared_repair_ssrc
                        .expect("stock publisher RTX FID");
                    assert!(packet.rid.is_none());
                    assert_eq!(*publisher_repair.get_or_insert(repair), repair);
                    if binding.is_none() {
                        let form = if packet.allow_mixed_extensions {
                            ExtensionForm::Mixed
                        } else if matches!(packet.extension_profile(), Some(0x1000..=0x100f)) {
                            ExtensionForm::TwoByte
                        } else {
                            ExtensionForm::OneByte
                        };
                        binding = Some(
                            RtpIngress::bind_whole(
                                profile,
                                packet.binding(),
                                form,
                                &[],
                                Anchors::default(),
                                Limits {
                                    positions: NonZeroU16::new(64).unwrap(),
                                    max_age: Duration::from_millis(120),
                                    max_idle: Duration::from_secs(2),
                                },
                            )
                            .unwrap(),
                        );
                    }
                    if split && !packet.is_repair && !packet.wire_payload().is_empty() {
                        probe_payloads.push(packet.wire_payload().to_vec());
                    }
                    initialized |= packet.wire_header().marker;
                }),
                |bytes| {
                    probe_wire_rtp += usize::from(fixture_rtp(bytes).is_some());
                    true
                },
            )
            .await;
        endpoint.step(crate::stock_rtc::NativeMediaEndpoint::deliver);
        if initialized {
            break;
        }
    }
    assert!(
        initialized,
        "stock source completes the binding probe frame: {probe_wire_rtp} UDP RTP, {probe_auth_rtp} authenticated"
    );
    let publication = endpoint
        .fixture
        .publisher()
        .upstream
        .publication_for_mid(mid)
        .unwrap();
    let (mut first_output, _, mut observer) = endpoint.install_stock(publication, binding.unwrap());
    let fid = [endpoint.udp.primary, endpoint.udp.repair.unwrap()];
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Recovery {
        Direct,
        PublisherLoss,
        SubscriberLoss,
        Refresh,
    }
    let mut previous_timestamp = None;
    let cases: &[_] = if split && profile == Profile::H264 {
        &[
            Recovery::SubscriberLoss,
            Recovery::PublisherLoss,
            Recovery::Refresh,
        ]
    } else if split {
        &[Recovery::Direct]
    } else {
        &[
            Recovery::PublisherLoss,
            Recovery::SubscriberLoss,
            Recovery::Refresh,
        ]
    };
    for &recovery in cases {
        let mut witness = observer.take();
        publisher.feedback_peak = 0;
        endpoint.feedback_peak = 0;
        if recovery == Recovery::Refresh {
            prove_native_video_refresh(&mut publisher, &mut endpoint, primary.get()).await;
        }
        let mut input = RepairWitness::new(
            [primary.get(), publisher_repair.unwrap()],
            recovery == Recovery::PublisherLoss,
        );
        let mut output = RepairWitness::new(fid, recovery == Recovery::SubscriberLoss);
        let mut crossed_payloads = Vec::new();
        push(&mut publisher.native);
        let mut decoded = None;
        for _ in 0..1_000 {
            let (owner, mut sink) = endpoint.fixture.publisher_with_sink();
            publisher
                .step(endpoint.now, owner, &mut sink, None, |bytes| {
                    input.receive(bytes)
                })
                .await;
            endpoint.step(|native, bytes| {
                if output.receive(bytes) {
                    native.deliver(bytes);
                }
            });
            if let Some(observer) = &mut witness {
                while let Some(delivery) = observer.try_receive() {
                    let packet = &delivery.packet.image;
                    let header = packet.header();
                    assert_eq!(header.profile, profile);
                    crossed_payloads.push((
                        header.position.get(),
                        packet.payload().to_vec(),
                        packet.source_protected_bytes(),
                    ));
                }
            }
            if let Some(frame) = endpoint.native.try_next_video() {
                decoded = Some(frame);
                break;
            }
        }
        let frame = decoded.unwrap_or_else(|| {
            let input_rtc = endpoint.fixture.publisher().transport.connection_stats();
            let output_rtc = endpoint.fixture.receiver().transport.connection_stats();
            panic!(
                "no reassembled {profile:?} after publisher/participant UDP: {recovery:?}, input={input:?}, output={output:?}, input_rtc={input_rtc:?}, output_rtc={output_rtc:?}, actor packets={}, peak feedback={}/{}",
                crossed_payloads.len(), publisher.feedback_peak, endpoint.feedback_peak,
            );
        });
        assert_ne!(previous_timestamp, Some(frame.rtp_timestamp));
        previous_timestamp = Some(frame.rtp_timestamp);
        let first_input = input.first.unwrap();
        assert_eq!(output.first, Some(first_output));
        assert!(
            input.primary_sizes.len() >= 3
                && input.primary_sizes.values().any(|bytes| *bytes >= 1_100)
        );
        assert_eq!(input.primary_sizes.len(), output.primary_sizes.len());
        for sequence in input.primary_sizes.keys() {
            let projected = first_output.wrapping_add(sequence.wrapping_sub(first_input));
            assert!(
                output.primary_sizes[&projected]
                    <= usize::from(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES)
            );
        }
        first_output = first_output.wrapping_add(u16::try_from(input.primary_sizes.len()).unwrap());
        if witness.is_some() {
            assert_eq!(crossed_payloads.len(), input.primary_sizes.len());
            for ((sequence, payload, protected), expected_payload) in
                crossed_payloads.iter().zip(&probe_payloads)
            {
                let sequence = u16::try_from(sequence & u64::from(u16::MAX)).unwrap();
                assert_eq!(payload, expected_payload);
                assert_eq!(
                    usize::from(protected.unwrap().get()),
                    input.primary_sizes[&sequence]
                );
            }
            assert_eq!(crossed_payloads.len(), probe_payloads.len());
        }
        let repair = match recovery {
            Recovery::PublisherLoss => Some((&input, publisher.feedback_peak)),
            Recovery::SubscriberLoss => Some((&output, endpoint.feedback_peak)),
            Recovery::Direct | Recovery::Refresh => None,
        };
        if let Some((witness, feedback)) = repair {
            let (_, lost_size) = witness
                .lost
                .expect("large interior primary deliberately dropped");
            assert!((1_100..=1_216).contains(&witness.repair_peak));
            assert!((1..=1_216).contains(&feedback));
            if recovery == Recovery::SubscriberLoss {
                assert_eq!(
                    witness.repair_peak,
                    lost_size + 2,
                    "standard RTX adds its two-byte OSN"
                );
            }
        }
        decode(&frame);
    }
}

#[cfg(feature = "transport-conformance")]
async fn prove_native_video_refresh(
    publisher: &mut NativePublisherUdp,
    endpoint: &mut NativeParticipantUdp,
    primary: u32,
) {
    async fn pump(publisher: &mut NativePublisherUdp, endpoint: &mut NativeParticipantUdp) {
        endpoint.step(crate::stock_rtc::NativeMediaEndpoint::deliver);
        let (owner, mut sink) = endpoint.fixture.publisher_with_sink();
        publisher
            .step(endpoint.now, owner, &mut sink, None, |_| true)
            .await;
    }

    // Drain any feedback from the loss exercises and allow the refresh debounce to expire.
    let quiet_until = endpoint
        .now
        .checked_add(crate::track::KEYFRAME_DEBOUNCE)
        .unwrap();
    while endpoint.now <= quiet_until {
        pump(publisher, endpoint).await;
    }
    let before = publisher.native.publisher_pli_count(primary);
    let subscriber_primary = endpoint.udp.primary;
    let reports_before = endpoint
        .native
        .subscriber_refresh_counts(subscriber_primary);
    publisher.feedback_peak = 0;
    endpoint.feedback_peak = 0;
    endpoint.native.request_video_refresh();
    for tick in 1..=1_000 {
        pump(publisher, endpoint).await;
        if tick % 50 == 0
            && publisher.native.publisher_pli_count(primary) > before
            && endpoint
                .native
                .subscriber_refresh_counts(subscriber_primary)
                != reports_before
        {
            assert!((1..=1_216).contains(&publisher.feedback_peak));
            assert!((1..=1_216).contains(&endpoint.feedback_peak));
            return;
        }
    }
    panic!(
        "stock refresh not confirmed: subscriber PLI/FIR {reports_before:?} -> {:?}, publisher PLI {before} -> {}, protected feedback peaks subscriber={} publisher={}",
        endpoint
            .native
            .subscriber_refresh_counts(subscriber_primary),
        publisher.native.publisher_pli_count(primary),
        endpoint.feedback_peak,
        publisher.feedback_peak,
    );
}

#[cfg(feature = "transport-conformance")]
#[derive(Debug)]
struct RepairWitness {
    fid: [u32; 2],
    drop_primary: bool,
    first: Option<u16>,
    primary_sizes: std::collections::BTreeMap<u16, usize>,
    lost: Option<(u16, usize)>,
    repair_peak: usize,
}

#[cfg(feature = "transport-conformance")]
impl RepairWitness {
    fn new(fid: [u32; 2], drop_primary: bool) -> Self {
        Self {
            fid,
            drop_primary,
            first: None,
            primary_sizes: Default::default(),
            lost: None,
            repair_peak: 0,
        }
    }

    fn receive(&mut self, bytes: &[u8]) -> bool {
        let Some((ssrc, sequence)) = fixture_rtp(bytes) else {
            return true;
        };
        if ssrc == self.fid[1] {
            // Receiver feedback may also request the publisher's temporarily
            // missing packet; only the selected loss must have a repair.
            self.repair_peak = self.repair_peak.max(bytes.len());
        } else {
            assert_eq!(ssrc, self.fid[0]);
            assert!(self.primary_sizes.insert(sequence, bytes.len()).is_none());
            let first = *self.first.get_or_insert(sequence);
            if self.drop_primary
                && self.lost.is_none()
                && sequence != first
                && bytes.len() >= 1_100
                && bytes[1] & 0x80 == 0
            {
                self.lost = Some((sequence, bytes.len()));
                return false;
            }
        }
        true
    }
}

#[cfg(feature = "transport-conformance")]
fn fixture_srtcp(bytes: &[u8]) -> bool {
    matches!(bytes, [first, 192..=223, ..] if first >> 6 == 2)
}

#[cfg(feature = "transport-conformance")]
fn fixture_rtp(bytes: &[u8]) -> Option<(u32, u16)> {
    let [first, pt, seq_hi, seq_lo, _, _, _, _, w, x, y, z, ..] = bytes else {
        return None;
    };
    (first >> 6 == 2 && !(64..=95).contains(&(pt & 127))).then_some((
        u32::from_be_bytes([*w, *x, *y, *z]),
        u16::from_be_bytes([*seq_hi, *seq_lo]),
    ))
}

#[cfg(feature = "transport-conformance")]
fn native_loopback_admission(
    local: SocketAddr,
    media: crate::stock_rtc::LoopbackMedia,
) -> (
    crate::stock_rtc::PeerFixture,
    pulsebeam_rtc::SessionInfo,
    NegotiatedResources,
) {
    use crate::stock_rtc::LoopbackMedia;

    let av1 = matches!(media, LoopbackMedia::Av1 | LoopbackMedia::Av1Publisher);
    let mut negotiated = None;
    let stock = crate::stock_rtc::PeerFixture::bounded_media_with_loopback(
        local,
        media,
        |config, offer, now| {
            let capabilities = av1.then(|| {
                use crate::control::rtp::{bootstrap_capabilities, transport_capabilities};
                use pulsebeam_rtc::{PacketFeedbackKind, SdpOffer, ValidatedOffer};
                let without_ccfb = offer.as_str().replace("ack ccfb", "invalid-feedback");
                let without_ccfb = ValidatedOffer::parse(SdpOffer::new(without_ccfb)).unwrap();
                assert_eq!(
                    transport_capabilities(&bootstrap_capabilities(&without_ccfb))
                        .unwrap()
                        .feedback,
                    PacketFeedbackKind::TransportWide,
                );
                let validated = ValidatedOffer::parse(offer.clone()).unwrap();
                let caps = transport_capabilities(&bootstrap_capabilities(&validated)).unwrap();
                assert_eq!(caps.feedback, PacketFeedbackKind::Rfc8888);
                caps
            });
            let (accepted, _, resources) = crate::control::Negotiator::new(config.local_candidates)
                .create_answer(
                    offer.as_str().to_owned(),
                    crate::control::ufrag::test_credentials(),
                    now.into(),
                    capabilities,
                )
                .unwrap();
            negotiated = Some((accepted.session.clone(), resources));
            accepted
        },
    );
    let (session, resources) = negotiated.unwrap();
    (stock, session, resources)
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn maximum_control_packets_cross_capped_dtls13_udp() {
    use crate::stock_rtc::{FixtureDataEvent, PeerFixture, control_packet};
    use pulsebeam_rtc::{DataChannelEvent, Event, NetworkInput, Output, TransmitTarget};
    use pulsebeam_rtc_simulation::{
        DataChannelEvent as NativeDataEvent, DataChannelMessage, DataChannelMessageKind,
        DataChannelSendResult,
    };

    let mut edge = bind_capped_fixture_udp(SocketAddr::from(([127, 0, 0, 1], 0))).await;
    let edge_addr = edge.local_addr();
    let mut stock = PeerFixture::bounded_data_with_loopback(edge_addr);
    let (mut channel, mut native_opened) = (None, false);
    while channel.is_none() || !native_opened {
        match stock.next_data_event() {
            FixtureDataEvent::ConnectionOpened(id) => channel = Some(id),
            FixtureDataEvent::PeerOpened => native_opened = true,
            _ => {}
        }
    }
    let channel = channel.unwrap();
    stock.assert_native_sctp_dtls13();
    let mut now = stock.at();
    let (mut rtc, mut native, data) = stock.into_native_data_endpoint();
    let mut client = bind_capped_fixture_udp(native.remote).await;
    let client_addr = client.local_addr();

    // Qualify the complete envelope in both directions on the exact local pair.
    // These probes do not enter either DTLS association.
    for size in [1_206, 1_210, 1_216] {
        let probe = vec![0x5a; size];
        send_capped_fixture_udp(&mut edge, client_addr, &probe);
        send_capped_fixture_udp(&mut client, edge_addr, &probe);
        receive_capped_fixture_udp(&mut edge, client_addr, 1, |bytes| assert_eq!(bytes, probe))
            .await;
        receive_capped_fixture_udp(&mut client, edge_addr, 1, |bytes| assert_eq!(bytes, probe))
            .await;
    }
    let record = control_packet(1, &[0xa3; 1024]);
    let response = control_packet(2, &[0xa3; 1024]);
    assert_eq!(
        native
            .session
            .send(
                data,
                DataChannelMessage {
                    kind: DataChannelMessageKind::Binary,
                    bytes: record.to_vec(),
                }
            )
            .unwrap(),
        DataChannelSendResult::Sent
    );
    rtc.send_installed_data(now, channel, response.clone())
        .unwrap();

    let (mut native_peak, mut edge_peak) = (0, 0);
    let (mut edge_received, mut native_received) = (false, false);
    for _ in 0..500 {
        now += Duration::from_millis(1);
        let mut count = 0;
        native.step(now, |bytes| {
            native_peak = native_peak.max(bytes.len());
            send_capped_fixture_udp(&mut client, edge_addr, bytes);
            count += 1;
        });
        receive_capped_fixture_udp(&mut edge, client_addr, count, |bytes| {
            rtc.receive(
                now,
                now,
                NetworkInput::Udp {
                    local: edge_addr,
                    remote: client_addr,
                    ecn: None,
                    payload: bytes::Bytes::copy_from_slice(bytes),
                },
            )
            .unwrap();
        })
        .await;
        let mut count = 0;
        loop {
            match rtc.poll(now) {
                Output::Transmit(transmit) => {
                    assert!(
                        matches!(transmit.target, TransmitTarget::Udp { local, remote, .. }
                        if local == edge_addr && remote == client_addr)
                    );
                    edge_peak = edge_peak.max(transmit.payload.len());
                    send_capped_fixture_udp(&mut edge, client_addr, &transmit.payload);
                    count += 1;
                }
                Output::Event(Event::DataChannel(DataChannelEvent::Message {
                    installation: received,
                    message: payload,
                    ..
                })) => {
                    assert_eq!(received, channel);
                    assert_eq!(payload.as_ref(), record);
                    assert!(!std::mem::replace(&mut edge_received, true));
                }
                Output::Event(_) => {}
                Output::Idle { .. } => break,
                output => panic!("unexpected DATA transport output: {output:?}"),
            }
        }
        receive_capped_fixture_udp(&mut client, edge_addr, count, |bytes| native.deliver(bytes))
            .await;
        while let Some(event) = native.session.try_channel_event(data).unwrap() {
            if let NativeDataEvent::Message(message) = event {
                assert_eq!(message.kind, DataChannelMessageKind::Binary);
                assert_eq!(message.bytes, response);
                assert!(!std::mem::replace(&mut native_received, true));
            }
        }
        if edge_received && native_received {
            assert!(
                [native_peak, edge_peak]
                    .into_iter()
                    .all(|bytes| (1_036..=1_216).contains(&bytes)),
                "protected binary writes on the qualified local pair: {native_peak}, {edge_peak}"
            );
            return;
        }
    }
    panic!("binary message did not arrive on both sides of the capped pair");
}

#[cfg(feature = "transport-conformance")]
struct NativePublisherUdp {
    local: pulsebeam_udp::UdpSocket,
    remote: pulsebeam_udp::UdpSocket,
    native: crate::stock_rtc::NativeMediaEndpoint,
    ingress_socket: SocketId,
    feedback_sent: usize,
    feedback_peak: usize,
}

#[cfg(feature = "transport-conformance")]
impl NativePublisherUdp {
    async fn connect(
        media: crate::stock_rtc::LoopbackMedia,
    ) -> (Self, ConnectionConfig, Mid, NonZeroU32) {
        Self::connect_with_cap(media, 1_216).await
    }

    async fn connect_with_cap(
        media: crate::stock_rtc::LoopbackMedia,
        cap: u16,
    ) -> (Self, ConnectionConfig, Mid, NonZeroU32) {
        let local = bind_fixture_udp(SocketAddr::from(([127, 0, 0, 1], 0)), cap).await;
        let (mut stock, session, resources) = native_loopback_admission(local.local_addr(), media);
        let [media] = session.inbound_media.as_ref() else {
            panic!("one stock media source");
        };
        let mid = Mid::new(&media.mid).unwrap();
        let [primary] = media.primary_ssrcs.as_ref() else {
            panic!("one signaled source SSRC");
        };
        let ssrc = NonZeroU32::new(*primary).unwrap();
        assert!(matches!(
            stock.native_media_srtp_profile(mid.as_str()),
            Some(0x0007 | 0x0008)
        ));
        let (connection, native) = stock.into_native_media_endpoint();
        let remote = bind_fixture_udp(native.remote, cap).await;
        let config = ConnectionConfig {
            scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-match").unwrap())
                .into(),
            participant_id: entity::ParticipantId::new("native-publisher").unwrap(),
            connection_id: entity::ConnectionId::new(),
            profile: SignalingProtocol::Whip,
            authorization_expiry: crate::entity::fixture_authorization_expiry(),
            rtc: EndpointRtc {
                connection,
                sdp: Some(session),
                lite_control: None,
            },
            resources,
        };
        (
            Self {
                local,
                remote,
                native,
                ingress_socket: SocketId::new(0),
                feedback_sent: 0,
                feedback_peak: 0,
            },
            config,
            mid,
            ssrc,
        )
    }

    async fn step(
        &mut self,
        now: Instant,
        publisher: &mut Connection,
        sink: &mut PipelineSinkRef<'_>,
        mut observer: Option<&mut super::super::transport::AuthenticatedIngressObserver<'_>>,
        mut receive: impl FnMut(&[u8]) -> bool,
    ) {
        if let Some(elapsed) = now.checked_duration_since(Instant::now()) {
            pulsebeam_runtime::time::advance(elapsed).await;
        }
        publisher.transport.advance_clock(now);
        let local_addr = self.local.local_addr();
        let remote_addr = self.remote.local_addr();
        let mut sent = 0;
        self.native.step(now.into(), |bytes| {
            send_capped_fixture_udp(&mut self.remote, local_addr, bytes);
            sent += 1;
        });
        receive_capped_fixture_udp(&mut self.local, remote_addr, sent, |bytes| {
            if !receive(bytes) {
                return;
            }
            publisher.transport.enqueue_ingress(
                net::RecvPacketBatch {
                    src: remote_addr,
                    dst: local_addr,
                    len: bytes.len(),
                    stride: bytes.len(),
                    buf: bytes.to_vec(),
                    transport: net::Transport::Udp(net::UdpMode::Scalar),
                    received_at: net::ReceiveTime {
                        monotonic: now,
                        wall: SystemTime::UNIX_EPOCH,
                    },
                    ecn: None,
                    offset: 0,
                },
                self.ingress_socket,
            );
        })
        .await;
        for _ in 0..64 {
            let ingress = publisher.transport.receive_pending();
            for _ in 0..64 {
                let output = if let Some(observer) = observer.as_deref_mut() {
                    publisher.transport.poll_output(Some(observer))
                } else {
                    publisher.poll_transport().0
                };
                match output {
                    TransportPollOutput::Event(event) => publisher.handle_event(now, *event, sink),
                    TransportPollOutput::Transmit => {
                        for (destination, bytes) in publisher.take_udp_work().into_control() {
                            assert_eq!(destination, self.remote.local_addr());
                            send_capped_fixture_udp(&mut self.local, destination, &bytes);
                            self.feedback_sent += 1;
                        }
                    }
                    TransportPollOutput::Idle => break,
                    TransportPollOutput::Pending => {}
                    TransportPollOutput::Closed(reason) => {
                        panic!("publisher RTC closed: {reason:?}")
                    }
                }
            }
            if !publisher.transport.has_pending_ingress() && matches!(ingress, IngressResult::Empty)
            {
                break;
            }
        }
        let sent = std::mem::take(&mut self.feedback_sent);
        receive_capped_fixture_udp(&mut self.remote, local_addr, sent, |bytes| {
            if fixture_srtcp(bytes) {
                self.feedback_peak = self.feedback_peak.max(bytes.len());
            }
            self.native.deliver(bytes);
        })
        .await;
    }
}

#[cfg(feature = "transport-conformance")]
fn send_capped_fixture_udp(
    socket: &mut pulsebeam_udp::UdpSocket,
    destination: SocketAddr,
    payload: &[u8],
) {
    let report = socket.try_send_batch(&[pulsebeam_udp::SendDatagram {
        destination,
        payload,
        gso_segment_size: None,
    }]);
    assert_eq!(report.accepted, 1, "capped loopback UDP send: {report:?}");
}

#[cfg(feature = "transport-conformance")]
async fn receive_capped_fixture_udp(
    socket: &mut pulsebeam_udp::UdpSocket,
    source: SocketAddr,
    expected: usize,
    mut receive: impl FnMut(&[u8]),
) {
    let destination = socket.local_addr();
    let cap = usize::from(socket.nonfragmenting_max_datagram_bytes().unwrap().get());
    // These loopback sends already completed. Let the reactor report them
    // without auto-advancing the paused media clock to a timeout.
    let mut count = 0;
    let mut pending = 0;
    while count < expected {
        match socket.try_recv_batch() {
            Ok(batch) => {
                for datagram in batch.iter() {
                    assert_eq!(
                        (datagram.source, datagram.destination),
                        (source, destination)
                    );
                    assert!((1..=cap).contains(&datagram.payload.len()));
                    receive(datagram.payload);
                    count += 1;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                pending += 1;
                assert!(
                    pending <= 128,
                    "received {count} of {expected} loopback datagrams"
                );
                pulsebeam_runtime::rt::yield_now().await;
            }
            Err(error) => panic!("capped loopback UDP receive: {error}"),
        }
    }
    assert_eq!(count, expected);
}

#[cfg(feature = "transport-conformance")]
async fn bind_capped_fixture_udp(addr: SocketAddr) -> pulsebeam_udp::UdpSocket {
    bind_fixture_udp(addr, 1_216).await
}

#[cfg(feature = "transport-conformance")]
async fn bind_fixture_udp(addr: SocketAddr, cap: u16) -> pulsebeam_udp::UdpSocket {
    let mut options = pulsebeam_udp::BindOptions::new(addr);
    options.nonfragmenting_max_datagram_bytes = NonZeroU16::new(cap);
    pulsebeam_udp::bind(options)
        .await
        .unwrap()
        .activate()
        .unwrap()
}

#[cfg(feature = "transport-conformance")]
struct NativeParticipantUdp {
    fixture: crate::socket::bindings::FabricRtpFixture,
    driver: Option<pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>>,
    native: crate::stock_rtc::NativeMediaEndpoint,
    udp: ScopedTestUdp,
    now: Instant,
    feedback_peak: usize,
}

#[cfg(feature = "transport-conformance")]
impl NativeParticipantUdp {
    async fn connect_with_publisher(
        media: crate::stock_rtc::LoopbackMedia,
        publisher: Option<ConnectionConfig>,
    ) -> Self {
        Self::connect_with_cap(media, publisher, 1_216).await
    }

    async fn connect_with_cap(
        media: crate::stock_rtc::LoopbackMedia,
        publisher: Option<ConnectionConfig>,
        cap: u16,
    ) -> Self {
        Self::connect_with_topology(media, publisher, cap, false).await
    }

    async fn connect_with_topology(
        media: crate::stock_rtc::LoopbackMedia,
        publisher: Option<ConnectionConfig>,
        cap: u16,
        split: bool,
    ) -> Self {
        use crate::socket::bindings::FabricRtpFixture;
        use crate::stock_rtc::LoopbackMedia;
        use str0m::media::{Direction, MediaKind};
        let kind = match media {
            LoopbackMedia::Opus => MediaKind::Audio,
            LoopbackMedia::H264 | LoopbackMedia::FilteredH264 | LoopbackMedia::Av1 => {
                MediaKind::Video
            }
            LoopbackMedia::OpusPublisher
            | LoopbackMedia::H264Publisher
            | LoopbackMedia::Av1Publisher => {
                panic!("the participant UDP endpoint must receive")
            }
        };
        let local = bind_fixture_udp(SocketAddr::from(([127, 0, 0, 1], 0)), cap).await;
        let local_addr = local.local_addr();
        let (mut stock, session, resources) = native_loopback_admission(local_addr, media);
        let mid = Mid::new(&stock.sender_mid).unwrap();
        let (primary, repair) = if matches!(media, LoopbackMedia::Opus) {
            (stock.connection.stats().senders[0].ssrc, None)
        } else {
            let [primary, repair] = stock.installed_answer_fid(mid.as_str());
            (primary, Some(repair))
        };
        assert!(matches!(
            stock.native_media_srtp_profile(mid.as_str()),
            Some(0x0007 | 0x0008)
        ));
        let mut now = Instant::from(stock.at());
        let (connection, native) = stock.into_native_media_endpoint();
        // The controlled peer uses this exact tuple. Bridge only UDP bytes received
        // by the kernel, without emitting new RTP or changing the SRTP association.
        let remote = std::net::UdpSocket::bind(native.remote).unwrap();
        remote.set_nonblocking(true).unwrap();
        let udp = ScopedTestUdp {
            local,
            remote,
            primary,
            repair,
            received_primary: 0,
            peak: 0,
        };
        let (publisher_config, control_peer) = if let Some(config) = publisher {
            (config, None)
        } else {
            let (peer, config, _, _, _) = media_pair(kind, Direction::SendOnly, true);
            (config, Some(peer))
        };
        let receiver_config = ConnectionConfig {
            scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-match").unwrap())
                .into(),
            participant_id: entity::ParticipantId::new("native-receiver").unwrap(),
            connection_id: entity::ConnectionId::new(),
            profile: SignalingProtocol::Whep,
            authorization_expiry: crate::entity::fixture_authorization_expiry(),
            rtc: EndpointRtc {
                connection,
                sdp: Some(session),
                lite_control: None,
            },
            resources,
        };
        let mut fixture = FabricRtpFixture::new(publisher_config, receiver_config, split);
        if let Some(mut peer) = control_peer {
            peer.connect(fixture.publisher());
            now = now.max(peer.clock.monotonic);
        }
        now = now
            .max(fixture.publisher().transport.clock())
            .max(fixture.receiver().transport.clock());
        Self {
            driver: None,
            fixture,
            native,
            udp,
            now,
            feedback_peak: 0,
        }
    }

    fn install_stock(
        &mut self,
        publication: PublicationKey,
        binding: RtpIngress,
    ) -> (u16, u32, Option<crate::fabric::Subscriber>) {
        let receiver = self.fixture.receiver();
        receiver.negotiated.bind_fixture_receiver(publication);
        let [.., a, b, c, d, e, f] = *receiver.connection_id.as_bytes();
        let (driver, observer) = self.fixture.install_stock(publication, binding);
        self.driver = Some(driver);
        (
            u16::from_be_bytes([a, b]),
            u32::from_be_bytes([c, d, e, f]),
            observer,
        )
    }

    fn step(&mut self, mut deliver: impl FnMut(&crate::stock_rtc::NativeMediaEndpoint, &[u8])) {
        let clock = net::ReceiveTime {
            monotonic: self.now,
            wall: SystemTime::UNIX_EPOCH,
        };
        if let Some(driver) = self.driver.as_mut() {
            crate::fabric::turn(driver);
            self.fixture.receiver().drain_direct_rtp(self.now);
        }
        let (receiver, mut sink) = self.fixture.receiver_with_sink();
        receiver.transport.advance_clock(self.now);
        self.native.step(self.now.into(), |bytes| {
            if fixture_srtcp(bytes) {
                self.feedback_peak = self.feedback_peak.max(bytes.len());
            }
            receiver.transport.enqueue_ingress(
                net::RecvPacketBatch {
                    src: self.native.remote,
                    dst: self.udp.local.local_addr(),
                    len: bytes.len(),
                    stride: bytes.len(),
                    buf: bytes.to_vec(),
                    transport: net::Transport::Udp(net::UdpMode::Scalar),
                    received_at: clock,
                    ecn: None,
                    offset: 0,
                },
                SocketId::new(0),
            );
        });
        let _ = receiver.transport.receive_pending();
        for _ in 0..64 {
            match receiver.poll_transport().0 {
                TransportPollOutput::Event(e) => receiver.handle_event(self.now, *e, &mut sink),
                TransportPollOutput::Closed(reason) => panic!("Native receiver closed: {reason:?}"),
                TransportPollOutput::Transmit
                | TransportPollOutput::Pending
                | TransportPollOutput::Idle => break,
            }
        }
        self.udp
            .flush(&mut self.fixture, |bytes| deliver(&self.native, bytes));
        if self.driver.is_some() {
            self.fixture.poll_stock_feedback(self.now);
        }
        self.now = self.now.checked_add(Duration::from_millis(1)).unwrap();
    }
}

#[cfg(feature = "transport-conformance")]
async fn decode_stock_h264_on_participant_udp(filtered: bool) {
    use crate::stock_rtc::LoopbackMedia;
    use pulsebeam_core::dd::{
        self, DependencyDescriptorReader, DependencyDescriptorWriter, RenderResolution,
    };
    use pulsebeam_core::fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile};

    const WIRE_CAP: u16 = pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
    const RTP_HEADER: usize = 12;
    const GCM_TAG: usize = 16;
    const RTX_OSN: usize = 2;
    const PAYLOAD_CAP: usize = WIRE_CAP as usize - RTP_HEADER - GCM_TAG - RTX_OSN;
    let packets: Vec<(bytes::Bytes, bool)> = if filtered {
        let mut source = crate::stock_rtc::PeerFixture::connected_video_with_rfc8888();
        assert!(matches!(
            source.native_media_srtp_profile(&source.sender_mid.clone()),
            Some(0x0007 | 0x0008)
        ));
        source
            .send_stock_h264_keyframe_with_sizes()
            .into_iter()
            .map(|(rtp, _)| {
                (
                    bytes::Bytes::copy_from_slice(&rtp.payload),
                    rtp.header.marker,
                )
            })
            .collect()
    } else {
        // Repacketize the stock encoder's unchanged access unit rather than
        // adding bytes to make the Native packetizer fill the writer's budget.
        let world = pulsebeam_rtc_simulation::SimulationWorld::acquire();
        let unit = crate::stock_rtc::stock_h264_keyframe_720p(&world, false);
        pulsebeam_core::h264::Packetizer::new(PAYLOAD_CAP)
            .packetize(&unit.data)
            .into_iter()
            .map(|chunk| (chunk.payload.into(), chunk.end_of_frame))
            .collect()
    };
    let media = if filtered {
        LoopbackMedia::FilteredH264
    } else {
        LoopbackMedia::H264
    };
    let mut endpoint = NativeParticipantUdp::connect_with_cap(media, None, WIRE_CAP).await;
    let fid = [endpoint.udp.primary, endpoint.udp.repair.unwrap()];
    let receiver = endpoint.fixture.receiver();
    let publication = crate::entity::fixture_publication(
        entity::ConnectionId::new(),
        crate::entity::TrackKind::Video,
        "stock",
    );
    receiver.negotiated.bind_fixture_receiver(publication);
    let [.., a, b, _, _, _, _] = *receiver.connection_id.as_bytes();
    let first_output_sequence = u16::from_be_bytes([a, b]);
    assert_eq!(endpoint.native.dd_id.is_some(), filtered);
    let dd = filtered.then_some(ExtensionKind::DependencyDescriptor);
    let emission = crate::fabric::Emission::new(Profile::H264, dd.as_slice()).unwrap();
    let (control, actor, driver) = crate::fabric::Control::fixture(publication);
    let publisher = actor.publisher(emission, None).unwrap();
    endpoint.fixture.set_fabric(control);
    endpoint
        .fixture
        .install_receiver(publication, publisher.source());
    endpoint.driver = Some(pulsebeam_runtime::rt::ManagedService::without_socket(
        driver,
    ));
    let mut sequence = 0_u32;
    let mut first_frame = None;
    let mut entry = None;
    let lost = (1..packets.len() - 1)
        .find(|&index| filtered || packets[index].0.len() == PAYLOAD_CAP)
        .expect("an interior H.264 fragment to repair");
    let mut dropped = false;
    let mut repaired = false;
    let mut step = |endpoint: &mut NativeParticipantUdp| {
        endpoint.step(|native, bytes| {
            if let [first, pt, a, b, _, _, _, _, w, x, y, z, ..] = bytes
                && first >> 6 == 2
                && !(64..=95).contains(&(pt & 127))
            {
                assert!(bytes.len() <= usize::from(WIRE_CAP));
                let ssrc = u32::from_be_bytes([*w, *x, *y, *z]);
                let sequence = u16::from_be_bytes([*a, *b]);
                if ssrc == fid[0] {
                    let index = usize::from(sequence.wrapping_sub(first_output_sequence));
                    if !filtered {
                        assert_eq!(*first & 0x2f, 0, "no padding or CSRCs");
                        let extension_bytes = if *first & 0x10 == 0 {
                            0
                        } else {
                            4 + usize::from(u16::from_be_bytes([bytes[14], bytes[15]])) * 4
                        };
                        assert_eq!(
                            bytes.len(),
                            RTP_HEADER + extension_bytes + packets[index].0.len() + GCM_TAG
                        );
                        if packets[index].0.len() == PAYLOAD_CAP {
                            assert_eq!(extension_bytes, 0, "full-size RTX requires omitting MID");
                        }
                    }
                    if index == lost {
                        assert!(!dropped, "repair cannot be a second primary");
                        dropped = true;
                        return;
                    }
                } else {
                    assert_eq!(ssrc, fid[1]);
                    assert!(dropped);
                    if !filtered {
                        assert_eq!(
                            bytes.len(),
                            usize::from(WIRE_CAP),
                            "full-size protected RTX"
                        );
                    }
                    repaired = true;
                }
            }
            native.deliver(bytes);
        });
    };
    let frames = if filtered { 3 } else { 1 };
    let mut writer = DependencyDescriptorWriter::new();
    let mut media_count = 0;
    for (input_frame, timestamp) in [(0, 90_000), (1, 99_000), (2, 108_000)]
        .into_iter()
        .take(frames)
    {
        let mut descriptor = DependencyDescriptorReader::new()
            .read(&[0xc0, 0, 0, 0x80, 0, 0x3b, 0x40, 0])
            .unwrap();
        descriptor.frame_number = input_frame;
        if input_frame == 1 {
            let resolutions = &mut descriptor.attached_structure.as_mut().unwrap().resolutions;
            resolutions.clear();
            resolutions.push(RenderResolution {
                width: 1_280,
                height: 720,
            });
        } else if input_frame == 2 {
            publisher.padding(sequence.into(), endpoint.now);
            sequence += 1;
            descriptor.attached_structure = None;
        }
        let mut encoded = [0; dd::MAX_DD_LEN];
        for (index, (payload, marker)) in packets.iter().enumerate() {
            let dd = if filtered {
                descriptor.start_of_frame = index == 0;
                descriptor.end_of_frame = *marker;
                let len = writer.write(&descriptor, &mut encoded).unwrap();
                descriptor.attached_structure = None;
                Some(Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: &encoded[..len],
                })
            } else {
                None
            };
            let packet = FabricPacket::new(
                Header {
                    profile: Profile::H264,
                    marker: *marker,
                    position: sequence.into(),
                    timestamp,
                },
                dd.as_slice(),
                payload.clone(),
            )
            .unwrap();
            publisher.publish(
                crate::fabric::Packet::local(packet, sequence.into(), endpoint.now).into(),
            );
            drive_publication_at(endpoint.driver.as_mut().unwrap(), endpoint.now).await;
            sequence += 1;
            media_count += 1;
            for _ in 0..200 {
                step(&mut endpoint);
                if endpoint.udp.received_primary >= media_count {
                    break;
                }
            }
            assert_eq!(endpoint.udp.received_primary, media_count);
        }
        let frame = (0..1_000)
            .find_map(|_| {
                step(&mut endpoint);
                endpoint.native.try_next_video()
            })
            .expect("Native reassembled the participant's original protected RTP");
        if filtered {
            let id = frame.frame_id.expect("Native parsed the projected DD");
            if let Some(first) = first_frame {
                assert_ne!(id, first);
                if input_frame == 1 {
                    entry = Some(frame);
                } else {
                    let entry = entry.as_ref().unwrap();
                    assert_ne!(entry.frame_id, frame.frame_id);
                    assert_eq!(frame.rtp_timestamp.wrapping_sub(entry.rtp_timestamp), 9_000);
                    crate::stock_rtc::assert_decoded_stock_sequence(&[entry, &frame], "H264");
                }
            } else {
                first_frame = Some(id);
            }
        } else {
            crate::stock_rtc::assert_decoded_stock_keyframe(&frame);
        }
    }
    assert!(
        dropped && repaired,
        "Native decoded after a lost primary was repaired on its installed FID"
    );
    assert!((1_000..=usize::from(WIRE_CAP)).contains(&endpoint.udp.peak));
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn installed_fabric_match_projects_authenticated_rtp_across_wrap_and_replacement() {
    use pulsebeam_core::fabric::Profile;
    for profile in [
        Profile::Opus,
        Profile::H264,
        Profile::Vp8,
        Profile::Vp9,
        Profile::Av1,
    ] {
        prove_authenticated_rtp_timeline(profile).await;
    }
}

struct DirectVideo {
    tx: Pair,
    tx_mid: str0m::media::Mid,
    tx_pt: u8,
    rx: Pair,
    rx_mid: str0m::media::Mid,
    path: crate::socket::bindings::DirectRtpFixture,
    publication: entity::PublicationKey,
}

fn direct_whip_video(profile: pulsebeam_core::fabric::Profile) -> DirectVideo {
    use crate::socket::bindings::{DirectRtpFixture, DirectRtpOrigin};
    use str0m::media::{Direction, MediaKind};

    let pair_for = |direction| {
        endpoint_pair_at(
            MediaKind::Video,
            direction,
            true,
            None,
            false,
            Some(profile),
            [
                "127.0.0.1:6000".parse().unwrap(),
                "127.0.0.1:5000".parse().unwrap(),
            ],
        )
        .0
    };
    let (mut tx, mut sender, _, tx_mid, tx_pt, _) = pair_for(Direction::SendOnly);
    sender
        .resources
        .name_whip_tracks(sender.rtc.sdp.as_ref().unwrap(), &Default::default())
        .unwrap();
    let (mut rx, receiver, _, rx_mid, _, _) = pair_for(Direction::RecvOnly);
    let mut origin = DirectRtpOrigin::new(sender);
    tx.connect(origin.with_sink().0);
    write_direct_video(&mut tx, tx_mid, tx_pt, 96, None);
    let publication = (0..40)
        .find_map(|_| {
            let (sender, mut sink) = origin.with_sink();
            tx.step_with_sink(sender, None, &mut sink);
            origin.take_publication()
        })
        .expect("authenticated RTC source announcement")
        .id();
    let mut path = DirectRtpFixture::new(origin, receiver, publication);
    rx.connect(path.receiver());
    DirectVideo {
        tx,
        tx_mid,
        tx_pt,
        rx,
        rx_mid,
        path,
        publication,
    }
}

fn write_direct_video(
    tx: &mut Pair,
    mid: str0m::media::Mid,
    pt: u8,
    sequence: u32,
    raw: Option<&[u8]>,
) {
    write_direct_fragment(tx, mid, pt, sequence, (sequence * 900, true), raw, 3);
}

fn write_direct_fragment(
    tx: &mut Pair,
    mid: str0m::media::Mid,
    pt: u8,
    sequence: u32,
    (timestamp, marker): (u32, bool),
    raw: Option<&[u8]>,
    payload_bytes: usize,
) {
    let mut ext = str0m::rtp::ExtensionValues::default();
    if let Some(raw) = raw {
        ext.user_values
            .set(PeerDescriptor::from_bytes(raw).unwrap());
    }
    let mut payload = vec![0xff, 0x00, sequence.to_le_bytes()[0]];
    payload.resize(payload_bytes, 0x45);
    tx.peer
        .direct_api()
        .stream_tx_by_mid(mid, None)
        .unwrap()
        .write_rtp(
            str0m::rtp::RtpWrite::new(
                pt.into(),
                u64::from(sequence).into(),
                timestamp,
                tx.clock.monotonic.into(),
                payload,
            )
            .marker(marker)
            .nackable(true)
            .ext_vals(ext),
        );
}

async fn publish_direct_video(
    tx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    mid: str0m::media::Mid,
    pt: u8,
    sequence: u32,
    raw: Option<&[u8]>,
) {
    write_direct_video(tx, mid, pt, sequence, raw);
    flush_direct_video(tx, path, sequence).await;
}

async fn flush_direct_video(
    tx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    sequence: u32,
) {
    flush_publication(tx, path, sequence, async |_| {}).await;
}

async fn flush_publication(
    tx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    sequence: u32,
    mut route: impl AsyncFnMut(Instant),
) {
    let before = path.available_ingress();
    for _ in 0..20 {
        let (sender, mut sink) = path.origin.with_sink();
        // A pinned socket can enqueue after the endpoint samples its turn clock.
        let start = tx.clock.monotonic;
        tx.clock.monotonic += Duration::from_nanos(1);
        tx.enqueue_peer(sender);
        route(tx.clock.monotonic).await;
        let turn = sender.turn(start, &mut sink);
        for (remote, bytes) in turn.udp.into_control() {
            let received = Receive::new(Protocol::Udp, tx.local, remote, &bytes).unwrap();
            tx.peer
                .handle_input(str0m::Input::Receive(tx.clock.monotonic.into(), received))
                .unwrap();
        }
        tx.clock.monotonic += Duration::from_millis(1);
        route(tx.clock.monotonic).await;
        if path.available_ingress() < before {
            pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
            return;
        }
    }
    panic!("authenticated packet {sequence} did not reach the production publisher");
}

fn submit_direct_video(
    pair: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    handoff: crate::participant::batcher::Handoff,
) {
    let now = pair.clock.monotonic;
    path.submit_udp(handoff, |bytes| {
        let received = Receive::new(Protocol::Udp, pair.local, pair.remote, bytes).unwrap();
        pair.peer
            .handle_input(str0m::Input::Receive(now.into(), received))
            .unwrap();
    });
    pair.step(path.receiver(), None);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn native_opus_readiness_and_delivery_use_exact_direct_matches() {
    exercise_native_opus(AudioPath::Direct).await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn member_opus_first_packet_reaches_both_prepared_native_receivers() {
    exercise_native_opus(AudioPath::Member).await;
}

enum AudioPath {
    Direct,
    Member,
    #[cfg(not(feature = "sim"))]
    Remote,
}

#[cfg(not(feature = "sim"))]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn remote_member_opus_reaches_native_receivers_before_and_after_session_replacement() {
    pulsebeam_runtime::time::timeout(
        Duration::from_secs(8),
        exercise_native_opus(AudioPath::Remote),
    )
    .await
    .unwrap();
}

#[cfg(not(feature = "sim"))]
async fn exercise_remote_rtp(
    (tx, tx_mid, tx_pt): (&mut Pair, str0m::media::Mid, u8),
    rx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    source: crate::track::Track,
    reports: std::collections::VecDeque<crate::socket::events::EndpointEvent>,
    ssrcs: &[u32],
) {
    let expected = &[Some(FIRST_RESOURCE), Some(SECOND_RESOURCE)][..ssrcs.len()];
    let publication = source.id();
    use crate::cluster::fabric::{
        provision::Event, routing::Output, session::fixture::loopback_pair,
    };
    use pulsebeam_runtime::sync::{CancellationToken, Notify};
    use std::cell::Cell;
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [origin, leaf] = loopback_pair(
        dirs.each_ref().map(tempfile::TempDir::path),
        source.meta().room.fabric_namespace(),
        std::num::NonZeroUsize::new(ssrcs.len()).unwrap(),
        source.as_video().is_some(),
    )
    .await
    .unwrap();
    let high = crate::cluster::fabric::provision::Id(NonZeroU64::new(2).unwrap());
    let binding = || {
        let (_, request) = leaf
            .router(high)
            .unwrap()
            .demands()
            .upstream(publication.publication_id())
            .unwrap();
        let binding = request.binding.unwrap();
        (request.declaration_id, binding.primary, binding.repair)
    };
    let structure = source
        .as_video()
        .filter(|video| video.guarantees_video_dd)
        .map(|video| native_structure(!video.uses_spatial_dd()));
    let mut writer = pulsebeam_core::dd::DependencyDescriptorWriter::new();
    let mut descriptor = |sequence: u32, enhancement: bool| {
        structure.as_ref().map(|structure| {
            let mut dd = pulsebeam_core::dd::DependencyDescriptor {
                start_of_frame: true,
                end_of_frame: true,
                frame_number: u16::try_from(sequence).unwrap(),
                template_id: u8::from(enhancement),
                attached_structure: (!enhancement).then(|| Box::new(structure.clone())),
                frame_dependencies: structure.templates[usize::from(enhancement)].clone(),
                ..Default::default()
            };
            dd.fields.set_custom_dtis(enhancement);
            let mut raw = vec![0; pulsebeam_core::dd::MAX_DD_LEN];
            let len = writer.write(&dd, &mut raw).unwrap();
            raw.truncate(len);
            raw
        })
    };
    let profile = path.origin.with_sink().0.signaling_profile;
    let native = usize::from(profile == SignalingProtocol::State);
    let (_publication, mut activity) =
        path.install_member(origin.registrar().unwrap(), source.clone(), [], profile);
    let (mut release, mut changes) =
        crate::control::controller::ControllerActor::fixture_remote_subscriptions(
            leaf.registrar().unwrap(),
            origin.boot(),
            &source,
            path.receiver(),
            reports,
        );
    let mut launched = path
        .receiver()
        .fabric
        .as_mut()
        .unwrap()
        .capture_publication_actor();
    let demand = Cell::new(0);
    let copies = Cell::new(0);
    let progress = Notify::new();
    let emit = |_, event: Event<'_>| {
        match event {
            Event::Control(Output::Publisher(id, mask)) => {
                assert_eq!(id, publication.publication_id());
                demand.set(mask);
            }
            Event::Control(Output::Observed(_, items)) => {
                copies.set(copies.get() + items.len());
            }
            Event::Control(Output::Local(_)) => {}
            other => panic!("{other:?}"),
        }
        progress.notify_one();
    };
    let scenario = async {
        assert_eq!(path.apply_changes(&mut changes), ssrcs.len());
        let mut held = Vec::<crate::fabric::Match>::new();
        let mut expected_copies = 0;
        for sequence in [100, 103] {
            expected_copies += 1;
            while demand.get() == 0 {
                progress.notified().await;
            }
            assert_eq!(demand.get(), u32::MAX);
            let mut service =
                pulsebeam_runtime::rt::ManagedService::without_socket(launched.try_recv().unwrap());
            assert!(launched.try_recv().is_err());
            tx.clock.monotonic = tx.clock.monotonic.max(Instant::now());
            assert_eq!(path.origin.apply_activity(&mut activity), native);
            let installed = binding();
            if let Some(raw) = descriptor(sequence, false) {
                // A DD publisher must qualify the descriptor on its source
                // worker even without a local viewer.
                publish_direct_video(tx, path, tx_mid, tx_pt, sequence, Some(&raw)).await;
                path.drive_fabric();
            } else {
                write_direct_video(tx, tx_mid, tx_pt, sequence, None);
                let (sender, mut sink) = path.origin.with_sink();
                tx.step_with_sink(sender, None, &mut sink);
            }
            while copies.get() < expected_copies {
                progress.notified().await;
            }
            crate::fabric::turn(&mut service);
            // Simulate a turn already past its control poll when the
            // import and its first packet arrived on different queues.
            assert!(path.receiver().drain_direct_rtp(Instant::now()).is_some());
            assert_eq!(path.apply_changes(&mut changes), ssrcs.len());
            let live = path
                .receiver()
                .settle_direct_installs()
                .filter(crate::fabric::Match::is_live)
                .collect::<Vec<_>>();
            assert_eq!(
                live.iter()
                    .map(|m| m.grant().target().receiver)
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(
                held.iter()
                    .all(|old| !old.is_live() && !old.source().same_installation(live[0].source()))
            );
            if structure.is_some() {
                let now = Instant::now();
                path.receiver().drain_direct_rtp(now);
                path.receiver().update_downstream_allocations(now);
                let mid = Mid::from("selected");
                assert_eq!(
                    path.receiver()
                        .direct_selected_target(mid.into(), publication, None),
                    Some(0)
                );
                while demand.get() != 1 {
                    progress.notified().await;
                }
                assert_eq!(binding(), installed);
                assert_eq!(live[0].grant().cutoff().demand(), Some(1));
                assert!(live[0].is_live());
                assert_eq!(path.apply_changes(&mut changes), 0);
            }
            receive_native_rtp(rx, path, sequence, ssrcs);
            assert_eq!(copies.get(), expected_copies);
            held = live;
            if sequence == 100 {
                if structure.is_some() {
                    // A high-only explicit DTI must not consume a WAN index.
                    // The next base is still admitted on the same output.
                    for (n, enhancement) in [(101, true), (102, false)] {
                        tx.clock.monotonic = tx.clock.monotonic.max(Instant::now());
                        publish_direct_video(
                            tx,
                            path,
                            tx_mid,
                            tx_pt,
                            n,
                            descriptor(n, enhancement).as_deref(),
                        )
                        .await;
                        path.drive_fabric();
                    }
                    expected_copies += 1;
                    let _ = path
                        .poll_wake(&mut std::task::Context::from_waker(std::task::Waker::noop()));
                    pulsebeam_runtime::select! {
                        result = &mut service => panic!("import ended: {result:?}"),
                        () = std::future::poll_fn(|cx| path.poll_wake(cx)) => {}
                    }
                    receive_native_rtp(rx, path, 102, ssrcs);
                    while copies.get() < expected_copies {
                        progress.notified().await;
                    }
                    assert_eq!(copies.get(), expected_copies);
                    assert_eq!(binding(), installed);
                }
                let left = origin.disable(1, 2, emit).unwrap();
                let right = leaf.disable(2, 1, emit).unwrap();
                assert!(held.iter().all(|m| !m.is_live()));
                assert_eq!(demand.get(), 0);
                assert_eq!(path.origin.apply_activity(&mut activity), native);
                leaf.restore(right, 1232, 1232, emit).unwrap();
                origin.restore(left, 1232, 1232, emit).unwrap();
            } else {
                release(FIRST_RESOURCE);
                if held.len() == 2 {
                    assert!(!held[0].is_live() && held[1].is_live());
                    assert_eq!(path.apply_changes(&mut changes), 1);
                    assert_eq!(demand.get(), u32::MAX);
                    release(SECOND_RESOURCE);
                }
                assert!(held.iter().all(|m| !m.is_live()));
                assert_eq!(path.apply_changes(&mut changes), 1);
                while demand.get() != 0 {
                    progress.notified().await;
                }
                assert_eq!(path.origin.apply_activity(&mut activity), native);
                assert!(
                    leaf.router(high)
                        .unwrap()
                        .demands()
                        .upstream(publication.publication_id())
                        .is_none()
                );
                break;
            }
        }
    };
    let stop = CancellationToken::new();
    pulsebeam_runtime::select! {
        result=origin.run(stop.clone(),emit)=>panic!("origin stopped: {result:?}"),
        result=leaf.run(stop.clone(),emit)=>panic!("leaf stopped: {result:?}"),
        ()=scenario=>{}
    }
}

fn receive_native_rtp(
    rx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    sequence: u32,
    ssrcs: &[u32],
) {
    rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
    path.receiver().drain_direct_rtp(rx.clock.monotonic);
    for _ in ssrcs {
        let admitted = (0..16)
            .find_map(|_| {
                rx.step(path.receiver(), None);
                path.handoff()
            })
            .expect("exact Native RTC handoff");
        if sequence == 101 {
            path.prove_scoped_tcp_cutoff(admitted, Some(SECOND_RESOURCE));
        } else {
            submit_direct_video(rx, path, admitted);
        }
    }
    let mut actual: Vec<_> = rx
        .received
        .drain(..)
        .map(|packet| {
            assert_eq!(
                packet.payload.as_ref(),
                [0xff, 0x00, sequence.to_le_bytes()[0]]
            );
            *packet.header.ssrc
        })
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, if sequence == 101 { &[] } else { ssrcs });
}

async fn exercise_native_opus(route: AudioPath) {
    use crate::control::native::fixture::audio_receiver_parameters;
    use crate::socket::bindings::{DirectRtpFixture, DirectRtpOrigin};
    use str0m::media::{Direction, MediaKind};

    let (mut tx, mut sender, _, tx_mid, tx_pt, _) =
        endpoint_pair(MediaKind::Audio, Direction::SendOnly, true, None);
    sender
        .resources
        .name_whip_tracks(sender.rtc.sdp.as_ref().unwrap(), &Default::default())
        .unwrap();
    let mut origin = DirectRtpOrigin::new(sender);
    tx.connect(origin.with_sink().0);
    write_direct_video(&mut tx, tx_mid, tx_pt, 96, None);
    let source = (0..40)
        .find_map(|_| {
            let (sender, mut sink) = origin.with_sink();
            tx.step_with_sink(sender, None, &mut sink);
            origin.take_publication()
        })
        .expect("authenticated WHIP Opus publication");
    assert!(
        source.meta().track_id.is_some(),
        "WHIP source must expose a Native track name"
    );
    let publication = source.id();
    let (mut rx, mut config, _, _, _, _) =
        endpoint_pair_with_control(MediaKind::Audio, Direction::RecvOnly, true, None, true);
    let capabilities = crate::control::rtp::capabilities();
    crate::control::rtp::initialize(&mut config.rtc.connection, &capabilities).unwrap();
    let mut control = fabric_native_control_with_capabilities(
        &mut config,
        native_data::unix_now(),
        Some(capabilities),
    );
    let mut path = DirectRtpFixture::new(origin, config, publication);
    rx.connect(path.receiver());
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, path.receiver());
    let [_, second] = [(FIRST_RESOURCE, "audio", 7), (SECOND_RESOURCE, "second", 8)].map(
        |(reference, mid, ssrc)| {
            let (mut rtp, settings) = audio_receiver_parameters();
            rtp.mid = mid.into();
            rtp.encodings[0].ssrc = Some(ssrc);
            let request = rx.send_media(
                path.receiver(),
                &mut control,
                reference,
                Some(&source),
                &rtp,
                settings.receive,
            );
            path.receiver()
                .begin_native_control_turn(rx.clock.monotonic, &mut sink);
            let mut api = rx.peer.direct_api();
            let peer_mid = str0m::media::Mid::from(mid);
            api.declare_media(peer_mid, MediaKind::Audio);
            api.expect_stream_rx(ssrc.into(), None, peer_mid, None);
            request
        },
    );
    assert_eq!(
        sink.owned_subscriptions(),
        [
            (FIRST_RESOURCE, publication, true),
            (SECOND_RESOURCE, publication, true)
        ]
    );
    assert!(
        matches!(fabric_observation(&mut control, path.receiver(), Some(&source)), Some(pulsebeam_proto::state::control_result::Outcome::Waiting(binding)) if binding.binding_id == FIRST_RESOURCE && binding.publication_id == publication.as_str())
    );
    let expected = [Some(FIRST_RESOURCE), Some(SECOND_RESOURCE)];
    #[cfg(not(feature = "sim"))]
    if matches!(route, AudioPath::Remote) {
        exercise_remote_rtp(
            (&mut tx, tx_mid, tx_pt),
            &mut rx,
            &mut path,
            source,
            reports,
            &[7, 8],
        )
        .await;
        return;
    }
    if matches!(route, AudioPath::Member) {
        use crate::cluster::fabric::{
            provision::{Event, tests::isolated},
            routing::Output,
        };
        use pulsebeam_runtime::sync::CancellationToken;
        let dir = tempfile::tempdir().unwrap();
        let host = isolated(dir.path(), source.meta().room.fabric_namespace())
            .await
            .unwrap();
        let lifecycle = path.install_member(
            host.registrar().unwrap(),
            source.clone(),
            reports,
            SignalingProtocol::Whip,
        );
        let stop = CancellationToken::new();
        let demand = std::cell::Cell::new(0);
        let run = host.run(stop.clone(), |_, event| match event {
            Event::Control(Output::Publisher(id, mask)) => {
                assert_eq!(id, publication.publication_id());
                demand.set(mask);
            }
            Event::Control(Output::Local(_)) => {}
            other => panic!("{other:?}"),
        });
        pulsebeam_runtime::pin!(run);
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(demand.get(), 0);
        path.drive_fabric();
        assert!(path.receiver().settle_direct_installs().next().is_none());
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(demand.get(), u32::MAX);
        // The endpoint has not polled the confirmations yet.
        write_direct_video(&mut tx, tx_mid, tx_pt, 100, None);
        flush_publication(&mut tx, &mut path, 100, async |time| {
            pulsebeam_runtime::time::sleep_until(time).await;
            assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        })
        .await;
        path.drive_fabric();
        let installed = path
            .receiver()
            .settle_direct_installs()
            .map(|m| {
                assert!(m.is_live());
                m.grant().target().receiver
            })
            .collect::<Vec<_>>();
        assert_eq!(installed, expected);
        receive_native_rtp(&mut rx, &mut path, 100, &[7, 8]);
        drop(lifecycle);
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(demand.get(), 0);
        stop.cancel();
        run.await.unwrap();
        return;
    }
    path.set_receivers(&expected);
    assert!(path.receiver().settle_direct_installs().next().is_none());
    path.drive_fabric();
    let installed: Vec<_> = path
        .receiver()
        .settle_direct_installs()
        .map(|report| {
            assert_eq!(
                report.install_state(),
                crate::fabric::InstallState::Installed
            );
            report.grant().target().receiver
        })
        .collect();
    assert_eq!(installed, expected);
    let first = fabric_confirmation(&mut control, path.receiver(), Some(&source)).unwrap();
    assert_eq!(
        (first.binding_id, first.publication_id),
        (FIRST_RESOURCE, publication.as_str())
    );
    // Both installs settled in one turn, but the output mailbox holds one reply.
    assert!(fabric_confirmation(&mut control, path.receiver(), Some(&source)).is_none());
    rx.send_resource(path.receiver(), &second);
    let live = fabric_confirmation(&mut control, path.receiver(), Some(&source)).unwrap();
    assert_eq!(
        (live.binding_id, live.publication_id),
        (SECOND_RESOURCE, publication.as_str())
    );

    for sequence in [100, 101, 102] {
        publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, sequence, None).await;
        path.drive_fabric();
        receive_native_rtp(
            &mut rx,
            &mut path,
            sequence,
            if sequence == 100 { &[7, 8] } else { &[8] },
        );
        if sequence == 100 {
            path.set_receivers(&[Some(SECOND_RESOURCE)]);
        }
    }

    use pulsebeam_proto::state::control_result::Outcome;
    let waiting = |control: &mut _, path: &mut DirectRtpFixture, reference| {
        assert!(
            matches!(fabric_observation(control, path.receiver(), Some(&source)),
            Some(Outcome::Waiting(binding)) if binding.binding_id == reference)
        );
    };
    waiting(&mut control, &mut path, FIRST_RESOURCE);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let _ = path.poll_wake(&mut cx);
    assert!(path.poll_wake(&mut cx).is_pending());
    // Losing the driver must withdraw the installed route without a packet or grant change.
    let import = path.replace_import();
    assert!(path.poll_wake(&mut cx).is_ready());
    assert_eq!(path.receiver().settle_direct_installs().count(), 1);
    waiting(&mut control, &mut path, SECOND_RESOURCE);
    path.reinstall_import(SECOND_RESOURCE);
    path.drive_fabric();
    assert_eq!(path.receiver().settle_direct_installs().count(), 1);
    assert_eq!(
        fabric_confirmation(&mut control, path.receiver(), Some(&source))
            .unwrap()
            .binding_id,
        SECOND_RESOURCE
    );
    let _sibling = import.independent(None).unwrap();
    let _ = path.poll_wake(&mut cx);
    assert!(path.poll_wake(&mut cx).is_pending());
    drop(import);
    path.drive_fabric();
    assert!(path.poll_wake(&mut cx).is_ready());
    assert_eq!(path.receiver().settle_direct_installs().count(), 1);
    waiting(&mut control, &mut path, SECOND_RESOURCE);
    assert_eq!(path.receiver().settle_direct_installs().count(), 0);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn native_video_uses_exact_matches_and_selected_entry_is_atomic() {
    exercise_native_video(ChannelPath::Direct).await;
}

#[cfg(not(feature = "sim"))]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn remote_member_video_reaches_native_receivers_across_session_replacement() {
    pulsebeam_runtime::time::timeout(
        Duration::from_secs(12),
        exercise_native_video(ChannelPath::Remote),
    )
    .await
    .unwrap();
}

fn native_structure(temporal: bool) -> pulsebeam_core::dd::TemplateDependencyStructure {
    use pulsebeam_core::dd::{
        DecodeTargetIndication::{NotPresent, Switch},
        FrameDependencyTemplate, RenderResolution, TemplateDependencyStructure,
    };
    let targets = if temporal { 3 } else { 2 };
    let base = FrameDependencyTemplate {
        dtis: std::iter::repeat_n(Switch, usize::from(targets)).collect(),
        ..Default::default()
    };
    let high = FrameDependencyTemplate {
        spatial_id: u8::from(!temporal),
        temporal_id: u8::from(temporal),
        dtis: [NotPresent, Switch]
            .into_iter()
            .chain(temporal.then_some(Switch))
            .collect(),
        frame_diffs: [1].into_iter().collect(),
        ..Default::default()
    };
    let top = FrameDependencyTemplate {
        temporal_id: 2,
        dtis: [NotPresent, NotPresent, Switch].into_iter().collect(),
        ..high.clone()
    };
    TemplateDependencyStructure {
        decode_target_count: targets,
        templates: [base, high]
            .into_iter()
            .chain(temporal.then_some(top))
            .collect(),
        resolutions: [(320, 180), (640, 360)]
            .into_iter()
            .take(if temporal { 1 } else { 2 })
            .map(|(width, height)| RenderResolution { width, height })
            .collect(),
        ..Default::default()
    }
}

async fn exercise_native_video(route: ChannelPath) {
    use crate::socket::bindings::{DirectRtpFixture, DirectRtpOrigin};
    use pulsebeam_core::{
        dd::{DependencyDescriptor, DependencyDescriptorReader, DependencyDescriptorWriter},
        fabric::Profile,
    };
    use pulsebeam_proto::state as wire;
    use str0m::media::{Direction, MediaKind};

    for (profile, mime, selected) in [
        (Profile::H264, "video/h264", false),
        (Profile::H264, "video/h264", true),
        (Profile::Av1, "video/av1", false),
        (Profile::Vp9, "video/vp9", true),
        (Profile::Av1, "video/av1", true),
    ] {
        let direct = matches!(route, ChannelPath::Direct);
        if !direct && profile == Profile::Vp9 {
            continue;
        }
        let temporal = profile == Profile::H264;
        let pair = |direction| {
            endpoint_pair_at(
                MediaKind::Video,
                direction,
                true,
                None,
                true,
                Some(profile),
                [
                    "127.0.0.1:6000".parse().unwrap(),
                    "127.0.0.1:5000".parse().unwrap(),
                ],
            )
        };
        let ((mut tx, mut sender, _, _, tx_pt, _), _) = pair(Direction::SendOnly);
        let ((mut rx, mut receiver, answer_mid, peer_answer_mid, rx_pt, _), answer) =
            pair(Direction::RecvOnly);
        let mut id = *receiver.connection_id.as_bytes();
        id[..2].copy_from_slice(&u16::MAX.to_be_bytes());
        receiver.connection_id = entity::ConnectionId::from_bytes(id);
        let caps = crate::control::rtp::capabilities();
        let format = caps
            .codecs
            .iter()
            .filter_map(|cap| cap.format.as_ref())
            .find(|format| format.mime_type == mime)
            .unwrap();
        let configure = |config: &mut ConnectionConfig| {
            crate::control::rtp::initialize(&mut config.rtc.connection, &caps).unwrap();
            fabric_native_control_with_capabilities(
                config,
                native_data::unix_now(),
                Some(caps.clone()),
            )
        };
        let mut tx_control = configure(&mut sender);
        let mut rx_control = configure(&mut receiver);
        let mut origin = DirectRtpOrigin::new(sender);
        tx.connect(origin.with_sink().0);
        let tx_mid = str0m::media::Mid::from("seltx");
        let tx_ssrc = 905;
        tx.peer.direct_api().declare_media(tx_mid, MediaKind::Video);
        tx.peer
            .direct_api()
            .declare_stream_tx(tx_ssrc.into(), None, tx_mid, None);
        let (mid, rx_ssrc, repair) = if selected {
            let mid = Mid::from("selected");
            let rx_mid = str0m::media::Mid::from(mid.as_str());
            let (primary, repair) = (907, 908);
            rx.peer.direct_api().declare_media(rx_mid, MediaKind::Video);
            rx.peer.direct_api().expect_stream_rx(
                primary.into(),
                Some(repair.into()),
                rx_mid,
                None,
            );
            (mid, primary, repair)
        } else {
            let mut api = rx.peer.direct_api();
            let stream = api.stream_rx_by_mid(peer_answer_mid, None).unwrap();
            let pair = [*stream.ssrc(), *stream.rtx().unwrap()];
            assert_eq!(
                receiver
                    .rtc
                    .connection
                    .rtp_egress_answer_fid(answer_mid.as_str(), pair[0]),
                Some(pair)
            );
            (answer_mid, pair[0], pair[1])
        };
        let negotiated = &receiver.rtc.sdp.as_ref().unwrap().senders[0];
        let rx_rtx = negotiated.codec.retransmission_payload_type.unwrap();
        let answer_extensions: Vec<_> = negotiated
            .extensions
            .iter()
            .map(|extension| wire::RtpHeaderExtensionParameters {
                id: u32::from(extension.id),
                uri: extension.uri.to_string(),
            })
            .collect();
        let answer_cname = format!("a=ssrc:{rx_ssrc} cname:");
        let feedback_prefix = format!("a=rtcp-fb:{rx_pt} ");
        let answer_feedback: Vec<String> = answer
            .lines()
            .filter_map(|line| line.strip_prefix(&feedback_prefix))
            .map(str::to_owned)
            .collect();
        let binding = |mid: String, ssrc, receiving: bool| wire::RtpParameters {
            extmap_allow_mixed: Some(
                selected || !receiving || answer.lines().any(|line| line == "a=extmap-allow-mixed"),
            ),
            mid,
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(u32::from(if receiving { rx_pt } else { tx_pt })),
                rtx_payload_type: receiving.then_some(u32::from(rx_rtx)),
                format: Some(format.clone().into()),
                feedback: if receiving {
                    answer_feedback.clone()
                } else {
                    vec![wire::RtcpFeedback::TransportCc.as_str().into()]
                },
            }),
            encodings: vec![wire::RtpEncodingParameters {
                ssrc: Some(ssrc),
                rtx_ssrc: receiving.then_some(repair),
                scalability_mode: (!receiving && selected).then(|| {
                    if temporal {
                        wire::RtpScalabilityMode::L1t3
                    } else {
                        wire::RtpScalabilityMode::L2t1
                    }
                    .as_str()
                    .into()
                }),
                ..Default::default()
            }],
            rtcp: Some(wire::RtcpParameters {
                cname: if receiving && !selected {
                    answer
                        .lines()
                        .find_map(|line| line.strip_prefix(&answer_cname))
                        .unwrap()
                        .into()
                } else {
                    "native-rtc".into()
                },
                reduced_size: receiving
                    && (selected || answer.lines().any(|line| line == "a=rtcp-rsize")),
            }),
            header_extensions: if receiving && !selected {
                answer_extensions.clone()
            } else {
                [
                    (4, wire::RtpHeaderExtensionType::RtpHeaderExtensionMid),
                    (
                        3,
                        wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01,
                    ),
                    (
                        13,
                        wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor,
                    ),
                ]
                .into_iter()
                .filter(|(id, _)| selected || *id != 13)
                .map(|(id, ext)| wire::RtpHeaderExtensionParameters {
                    id,
                    uri: ext.as_str().into(),
                })
                .collect()
            },
        };
        tx.send_media(
            origin.with_sink().0,
            &mut tx_control,
            FIRST_RESOURCE,
            None,
            &binding(tx_mid.to_string(), tx_ssrc, false),
            None,
        );
        {
            let (owner, mut sink) = origin.with_sink();
            owner.begin_native_control_turn(tx.clock.monotonic, &mut sink);
        }
        let source = origin.take_publication().expect("Native video publication");
        let publication = source.id();
        assert_eq!(source.as_video().unwrap().guarantees_video_dd, selected);
        let mut path = DirectRtpFixture::new(origin, receiver, publication);
        let (owner, mut events) = path.origin.with_sink();
        let lifetime = owner.media_ingress[&tx_ssrc].lifetime;
        let demand = ParticipantEffect::LocalDemand {
            publication_id: publication,
            active: true,
        };
        if !direct {
            assert!(
                !owner
                    .native_rtp
                    .admits_ingress(tx_ssrc, publication, lifetime)
            );
        } else if !selected && profile == Profile::H264 {
            let now = tx.clock.monotonic;
            let until = now + Duration::from_millis(1);
            let binding = &owner.media_ingress[&tx_ssrc];
            let origin = binding.publisher.source();
            let installed = crate::fabric::NetworkPublisher {
                anchor: crate::fabric::PublisherAnchor {
                    publication,
                    connection: owner.connection_id,
                    incarnation: origin.incarnation(),
                    emission: origin.emission(),
                },
                primary: tx_ssrc,
                source: &origin,
            };
            let demanded = |owner: &Connection| {
                owner
                    .native_rtp
                    .admits_ingress(tx_ssrc, publication, lifetime)
            };
            assert!(!demanded(owner));
            installed.renew(until);
            owner.poll_publisher_requests(now);
            assert!(demanded(owner));
            assert_eq!(owner.poll_direct_refreshes(now), Some(until));
            owner.poll_direct_refreshes(until);
            assert!(!demanded(owner));
            installed.renew(until + Duration::from_millis(1));
            owner.poll_publisher_requests(until);
            owner.apply(&mut events, demand, lifetime);
            owner.poll_direct_refreshes(until + Duration::from_millis(1));
            assert!(demanded(owner), "peer expiry must preserve local demand");
        } else {
            owner.apply(&mut events, demand, lifetime);
        }
        rx.connect(path.receiver());
        rx.send_media(
            path.receiver(),
            &mut rx_control,
            FIRST_RESOURCE,
            Some(&source),
            &binding(mid.as_str().into(), rx_ssrc, true),
            Some(wire::resource_settings::Receive::Video(
                wire::VideoReceiveOptions {
                    max_height: selected.then_some(180),
                    decode_target: (!direct && selected && temporal).then_some(0),
                    ..Default::default()
                },
            )),
        );
        let mut reports = std::collections::VecDeque::new();
        let mut sink = PipelineSinkRef::new(&mut reports, path.receiver());
        path.receiver()
            .begin_native_control_turn(rx.clock.monotonic, &mut sink);
        assert!(
            matches!(fabric_observation(&mut rx_control, path.receiver(), Some(&source)), Some(wire::control_result::Outcome::Waiting(binding)) if binding.binding_id == FIRST_RESOURCE && binding.publication_id == publication.as_str())
        );
        assert_eq!(
            sink.owned_subscriptions(),
            [(FIRST_RESOURCE, publication, true)]
        );
        #[cfg(not(feature = "sim"))]
        if !direct {
            exercise_remote_rtp(
                (&mut tx, tx_mid, tx_pt),
                &mut rx,
                &mut path,
                source,
                reports,
                &[rx_ssrc],
            )
            .await;
            continue;
        }
        path.set_receivers(&[Some(FIRST_RESOURCE)]);
        path.drive_fabric();
        assert_eq!(
            path.receiver()
                .settle_direct_installs()
                .next()
                .unwrap()
                .install_state(),
            crate::fabric::InstallState::Installed
        );
        let live = fabric_confirmation(&mut rx_control, path.receiver(), Some(&source)).unwrap();
        assert_eq!(
            (live.binding_id, live.publication_id),
            (FIRST_RESOURCE, publication.as_str())
        );
        if !selected {
            for sequence in [100, 101] {
                write_direct_video(&mut tx, tx_mid, tx_pt, sequence, None);
                flush_direct_video(&mut tx, &mut path, sequence).await;
                path.drive_fabric();
                rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
                path.receiver().drain_direct_rtp(rx.clock.monotonic);
                let handoff = (0..24)
                    .find_map(|_| {
                        rx.step(path.receiver(), None);
                        path.handoff()
                    })
                    .expect("whole Native picture reached RTC");
                if sequence == 101 {
                    path.prove_scoped_tcp_cutoff(handoff, Some(FIRST_RESOURCE));
                } else {
                    submit_direct_video(&mut rx, &mut path, handoff);
                    let packet = rx.received.pop().unwrap();
                    assert_eq!(*packet.header.ssrc, rx_ssrc);
                    assert_eq!(packet.payload.as_ref(), [0xff, 0, 100]);
                    assert!(packet.header.marker);
                }
            }
            continue;
        }

        if profile == Profile::Vp9 {
            let now = rx.clock.monotonic;
            let expires = now + Duration::from_secs(1);
            let anchor = crate::fabric::PublisherAnchor {
                publication,
                connection: source.meta().connection_id,
                incarnation: std::num::NonZeroU64::MIN,
                emission: crate::fabric::Emission::new(
                    profile,
                    &[pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor],
                )
                .unwrap(),
            };
            let ladder = crate::rtp::monitor::MeasuredTargetLadder {
                context: crate::fabric::DecodeTargetRateContext {
                    structure_origin: 100,
                    active_targets: 0b101,
                },
                through: 120,
                heights: [180, 0, 720],
                payload_bps: [100_000, 0, 800_000],
                fps: [30, 0, 30],
            };
            assert!(source.refresh_wan_ladder(anchor, Some(ladder), expires, now));
            let mut link = pulsebeam_link::LinkControl::new().unwrap();
            let association = link.reserve_network_id().unwrap();
            let cutoff = link.reserve_wan_binding(association).unwrap();
            source.stats().unwrap().refresh_wan_video_budget(
                anchor.incarnation,
                cutoff,
                200_000,
                expires,
                now,
            );
            let output = VideoOutput::Rtp(Mid::from(mid.as_str()));
            assert_eq!(
                path.receiver()
                    .wan_allowed_targets(output, publication, now),
                Some(0b001)
            );
            assert!(source.refresh_wan_ladder(anchor, None, expires, now));
        }

        let mut structure = native_structure(temporal);
        let base = structure.templates[0].clone();
        let high = structure.templates[1].clone();
        let mut writer = DependencyDescriptorWriter::new();
        // Warm the real allocator over its measured DD window before accepting a picture.
        let fragments = if temporal { 2 } else { 3 };
        let mut last_sequence: Option<u16> = None;
        let mut descriptors = DependencyDescriptorReader::new();
        for picture in 0..23_u32 {
            let refused = picture < 19;
            let cutoff = picture == 22;
            let after_pli = temporal && picture == 20;
            if temporal && picture == 21 {
                structure.resolutions[0].width = 288;
            }
            let padded = !temporal && picture == 20;
            let first = 100
                + picture * fragments
                + u32::from(picture >= 21)
                + u32::from(!temporal && picture >= 20);
            if padded {
                let (sender, _) = path.origin.with_sink();
                let binding = sender.media_ingress.values_mut().next().unwrap();
                let now = Instant::now();
                let padding = binding
                    .ingress
                    .primary_padding(u16::try_from(first - 1).unwrap(), now.into());
                binding.admit(now, &padding, None).unwrap();
            }
            tx.clock.monotonic += Duration::from_millis(90);
            path.receiver()
                .media_egress
                .get_mut(&mid)
                .unwrap()
                .leg
                .set_wire_budget(match picture {
                    17 => 2, // 128 bytes for the entire staged picture.
                    _ if refused => 128,
                    _ => 1200,
                });
            for (index, (template, start, end, marker)) in [
                (base.clone(), true, false, false),
                (base.clone(), false, true, temporal),
                (high.clone(), true, true, true),
            ]
            .into_iter()
            .take(usize::try_from(fragments).unwrap())
            .enumerate()
            {
                let seq = first + u32::try_from(index).unwrap();
                let dd = DependencyDescriptor {
                    start_of_frame: start,
                    end_of_frame: end,
                    template_id: u8::from(index == 2),
                    frame_number: u16::try_from(first).unwrap() + u16::from(index == 2),
                    attached_structure: (index == 0 && !after_pli && !padded)
                        .then(|| Box::new(structure.clone())),
                    frame_dependencies: template,
                    ..Default::default()
                };
                let mut raw = [0; pulsebeam_core::dd::MAX_DD_LEN];
                let len = writer.write(&dd, &mut raw).unwrap();
                write_direct_fragment(
                    &mut tx,
                    tx_mid,
                    tx_pt,
                    seq,
                    (first * 900, marker),
                    Some(&raw[..len]),
                    if refused && index == 1 { 160 } else { 3 },
                );
                flush_direct_video(&mut tx, &mut path, seq).await;
                path.drive_fabric();
                if picture == 21 && index == 0 {
                    tx.clock.monotonic += crate::fabric::REORDER_WAIT;
                    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
                    path.drive_fabric();
                }
                rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
                assert!(path.origin.poll_refresh(tx.clock.monotonic));
                path.origin.with_sink().0.poll_slow(tx.clock.monotonic);
                path.receiver()
                    .update_downstream_allocations(rx.clock.monotonic);
                if picture >= 18 && !temporal {
                    assert_eq!(
                        path.receiver().direct_selected_target(
                            mid.into(),
                            publication,
                            Some(crate::fabric::RtpSourceEncoding {
                                primary: tx_ssrc.into(),
                                payload_type: tx_pt.into(),
                                rid: None
                            })
                        ),
                        Some(0)
                    );
                }
                let deadline = path.receiver().drain_direct_rtp(rx.clock.monotonic);
                if index == 0 && picture == 16 {
                    let due = deadline.expect("partial picture owns an absolute deadline");
                    pulsebeam_runtime::time::sleep_until(due).await;
                    tx.clock.monotonic = due;
                    rx.clock.monotonic = due;
                    assert!(path.receiver().drain_direct_rtp(due).is_none());
                }
                if index == 0 && picture == 17 {
                    assert!(deadline.is_some());
                    // Larger writer capacity cannot enlarge an in-flight reservation.
                    path.receiver()
                        .media_egress
                        .get_mut(&mid)
                        .unwrap()
                        .leg
                        .set_wire_budget(1200);
                }
                if refused || picture == 19 && !marker {
                    assert_eq!(
                        path.receiver().media_egress[&mid].leg.projected_epoch(),
                        None
                    );
                    assert!(path.handoff().is_none());
                }
            }
            if refused {
                continue;
            }
            if after_pli {
                for _ in 0..16 {
                    rx.step(path.receiver(), None);
                    assert!(
                        path.handoff().is_none(),
                        "old context crossed a selected output reset"
                    );
                }
                continue;
            }
            for fragment in 0..2 {
                let handoff = (0..24)
                    .find_map(|_| {
                        rx.step(path.receiver(), None);
                        path.handoff()
                    })
                    .expect("complete selected picture reached RTC");
                if cutoff {
                    path.prove_scoped_tcp_cutoff(handoff, Some(FIRST_RESOURCE));
                    break;
                }
                submit_direct_video(&mut rx, &mut path, handoff);
                let packet = rx.received.pop().unwrap();
                assert_eq!(
                    packet.payload.as_ref(),
                    [0xff, 0, first.to_le_bytes()[0] + fragment]
                );
                assert_eq!(packet.header.marker, fragment == 1);
                if let Some(previous) = last_sequence.replace(packet.header.sequence_number) {
                    // Target omissions compact. Primary padding and true loss
                    // both preserve the original sequence space.
                    let missing = u16::from((padded || picture == 21) && fragment == 0);
                    assert_eq!(
                        packet.header.sequence_number.wrapping_sub(previous),
                        1 + missing,
                        "compress only observed target omissions, never a missing primary"
                    );
                }
                let raw = packet
                    .header
                    .ext_vals
                    .user_values
                    .get::<PeerDescriptor>()
                    .unwrap();
                let dd = descriptors.read(raw.as_bytes()).unwrap();
                if temporal {
                    if picture == 19 {
                        assert_eq!(dd.frame_number, u16::MAX);
                    } else {
                        assert_ne!(dd.frame_number, u16::MAX);
                        assert_eq!(dd.resolution, Some(structure.resolutions[0]));
                    }
                    assert_eq!(dd.attached_structure.is_some(), fragment == 0);
                }
                assert_eq!(dd.start_of_frame, fragment == 0);
                assert_eq!(dd.end_of_frame, fragment == 1);
                let mask = descriptors.active_decode_targets();
                assert_eq!(mask.count_ones(), 1);
                if !temporal {
                    assert_eq!(mask, 1);
                }
            }
            if temporal && picture == 19 {
                rx.peer
                    .direct_api()
                    .stream_rx_by_mid(str0m::media::Mid::from(mid.as_str()), None)
                    .unwrap()
                    .request_keyframe(str0m::media::KeyframeRequestKind::Pli);
                for _ in 0..16 {
                    rx.step(path.receiver(), None);
                }
            }
        }
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn direct_fabric_transmits_opaque_whole_vp8_and_vp9() {
    use pulsebeam_core::fabric::Profile;
    for profile in [Profile::Vp8, Profile::Vp9] {
        let DirectVideo {
            mut tx,
            tx_mid,
            tx_pt,
            rx: mut pair,
            mut path,
            ..
        } = direct_whip_video(profile);
        path.install();
        path.drive_fabric();
        let at = tx.clock.monotonic.max(pair.clock.monotonic);
        assert!(
            path.origin.poll_refresh(at),
            "cold video binding requests an entry"
        );
        for _ in 0..16 {
            tx.step(path.origin.with_sink().0, None);
            if !tx.refresh.is_empty() {
                break;
            }
        }
        assert_eq!(tx.refresh.len(), 1);
        assert_eq!(tx.refresh[0].mid, tx_mid);
        let before = tx
            .clock
            .monotonic
            .checked_sub(Duration::from_nanos(1))
            .unwrap();
        publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, 100, None).await;
        path.drive_fabric();
        let retry = path
            .receiver()
            .drain_direct_rtp(before)
            .expect("a racing arrival must arm its own wake");
        assert!(retry > before && retry <= tx.clock.monotonic);
        assert!(path.handoff().is_none());
        pair.clock.monotonic = pair.clock.monotonic.max(Instant::now());
        assert!(
            path.receiver()
                .drain_direct_rtp(pair.clock.monotonic)
                .is_none()
        );
        let admitted = (0..16)
            .find_map(|_| {
                pair.step(path.receiver(), None);
                path.handoff()
            })
            .expect("whole RTP admits an opaque payload");
        submit_direct_video(&mut pair, &mut path, admitted);
        assert_eq!(pair.received.len(), 1);
        assert_eq!(pair.received[0].payload.as_ref(), [0xff, 0x00, 100]);
        if profile != Profile::Vp8 {
            continue;
        }
        for sequence in [101, 102] {
            tx.clock.monotonic = tx.clock.monotonic.max(pair.clock.monotonic);
            write_direct_fragment(
                &mut tx,
                tx_mid,
                tx_pt,
                sequence,
                (sequence * 900, true),
                None,
                800,
            );
            flush_direct_video(&mut tx, &mut path, sequence).await;
            path.drive_fabric();
            pair.clock.monotonic = pair.clock.monotonic.max(Instant::now());
            path.receiver().drain_direct_rtp(pair.clock.monotonic);
            let handoff = (0..16)
                .find_map(|_| {
                    pair.step(path.receiver(), None);
                    path.handoff()
                })
                .unwrap();
            if sequence == 101 {
                path.submit_udp(handoff, |_| {});
            } else {
                submit_direct_video(&mut pair, &mut path, handoff);
            }
        }
        let handoff = (0..100)
            .find_map(|_| {
                let now = pair.clock.monotonic.max(tx.clock.monotonic);
                tx.clock.monotonic = now;
                pair.clock.monotonic = now;
                path.origin.poll_refresh(now);
                let (source, mut sink) = path.origin.with_sink();
                tx.step_with_sink(source, None, &mut sink);
                path.receiver().drain_direct_rtp(now);
                pair.step(path.receiver(), None);
                path.handoff()
            })
            .expect("publisher RTX must restore the evicted viewer sample without fanout");
        assert_eq!(handoff.scope.source_position(), Some(101));
        submit_direct_video(&mut pair, &mut path, handoff);
        assert_eq!(pair.received.len(), 3);
        let mut expected = vec![0xff, 0, 101];
        expected.resize(800, 0x45);
        assert_eq!(pair.received.last().unwrap().payload.as_ref(), expected);
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn imported_primary_retains_its_parent_until_socket_submission() {
    use pulsebeam_core::fabric::{Header, OwnedPacket, Profile, wan::MediaBinding};
    use pulsebeam_link::LinkControl;

    let DirectVideo {
        mut rx, mut path, ..
    } = direct_whip_video(Profile::H264);
    let import = path.replace_import();
    path.install();
    path.drive_fabric();
    let publisher = import.publisher();
    let mut link = LinkControl::new().unwrap();
    let media_binding = MediaBinding::new(Profile::H264, 0, NonZeroU32::MIN, 0).unwrap();
    let mut lost = None;
    for sequence in 1u32..=7 {
        let association = link.reserve_network_id().unwrap();
        let cutoff = link.reserve_wan_binding(association).unwrap();
        let arrival = Instant::now().max(rx.clock.monotonic);
        pulsebeam_runtime::time::sleep_until(arrival).await;
        let expires = arrival + Duration::from_millis(50);
        let (gate, requests) = crate::link::wan_host::ReceiveGate::capture(cutoff.clone());
        let image = OwnedPacket::new(
            Header {
                profile: Profile::H264,
                position: sequence.into(),
                timestamp: 3000 * sequence,
                marker: true,
            },
            &[],
            bytes::Bytes::from({
                let mut payload = vec![u8::try_from(sequence).unwrap(); 800];
                payload[0] = 0x65;
                payload
            }),
        )
        .unwrap();
        let packet: crate::fabric::SharedPacket = crate::fabric::Packet::imported(
            image,
            sequence.into(),
            arrival,
            crate::fabric::Parent {
                hop_position: 0,
                ingress: pulsebeam_link::FabricIngress {
                    association,
                    key: pulsebeam_link::NodeRouteKey::from_bytes(
                        media_binding.ssrc().get().to_be_bytes(),
                    ),
                },
                media_binding,
                path: gate,
                expires,
                capture: None,
                domain: crate::fabric::InputDomain::Full,
            },
        )
        .into();
        publisher.publish(packet.clone());
        path.drive_fabric();
        rx.clock.monotonic = Instant::now();
        path.receiver().drain_direct_rtp(rx.clock.monotonic);
        let handoff = (0..16)
            .find_map(|_| {
                rx.step(path.receiver(), None);
                path.handoff()
            })
            .unwrap();
        assert!(handoff.scope.provenance().is_some());
        assert_eq!(handoff.scope.source_position(), Some(sequence.into()));
        assert_eq!(handoff.scope.expires(), Some(expires.into_std()));
        if sequence >= 3 {
            if matches!(sequence, 4 | 6) {
                path.submit_udp(handoff, |_| {});
                lost = Some((packet, requests));
                continue;
            }
            submit_direct_video(&mut rx, &mut path, handoff);
            let Some((packet, mut requests)) = lost.take() else {
                continue;
            };
            let miss = (0..100)
                .find_map(|_| {
                    rx.step(path.receiver(), None);
                    requests()
                })
                .expect("viewer loss after eviction must reach the original input");
            let now = rx.clock.monotonic;
            miss.respond(now, &packet, || {
                if sequence == 7 {
                    path.set_receivers(&[]);
                    path.install();
                    path.drive_fabric();
                }
            });
            path.receiver().drain_direct_rtp(now);
            let restored = (0..16).find_map(|_| {
                rx.step(path.receiver(), None);
                path.handoff()
            });
            if sequence == 7 {
                assert!(restored.is_none());
                break;
            }
            let handoff = restored.expect("exact submitted projection restored");
            assert_eq!(handoff.scope.source_position(), Some(4));
            assert_eq!(
                handoff.scope.expires(),
                packet.live_deadline().map(Instant::into_std)
            );
            submit_direct_video(&mut rx, &mut path, handoff);
            continue;
        }
        path.stage_udp(handoff);
        if sequence == 1 {
            cutoff.fence();
        } else {
            pulsebeam_runtime::time::sleep_until(expires).await;
            assert!(cutoff.is_live());
        }
        path.assert_udp_refused(handoff);
    }
    rx.received.sort_unstable_by_key(|packet| packet.payload[1]);
    assert_eq!(rx.received.len(), 4);
    for (sample, packet) in [3, 4, 5, 7].into_iter().zip(rx.received) {
        assert_eq!(packet.payload[0], 0x65);
        assert_eq!(&packet.payload[1..], &[sample; 799]);
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn authenticated_burst_yields_after_four_primaries_and_parks_after_drain() {
    let DirectVideo {
        mut tx,
        tx_mid,
        tx_pt,
        mut path,
        ..
    } = direct_whip_video(pulsebeam_core::fabric::Profile::H264);
    path.install();
    path.drive_fabric();
    let capacity = path.available_ingress();
    let (mut ready, wake) = pulsebeam_runtime::rt::EndpointWake::pair();
    let (sender, _) = path.origin.with_sink();
    for sequence in 97..106 {
        write_direct_video(&mut tx, tx_mid, tx_pt, sequence, None);
        tx.clock.monotonic += Duration::from_millis(1);
        tx.enqueue_peer(sender);
    }
    sender.wake = wake;
    for admitted in [4, 8, 9] {
        let (sender, mut sink) = path.origin.with_sink();
        let turn = sender.turn(tx.clock.monotonic, &mut sink);
        assert!(turn.deadline.is_none_or(|at| at > tx.clock.monotonic));
        assert_eq!(capacity - path.available_ingress(), admitted);
        assert_eq!(ready.take(), admitted < 9);
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn inherited_descriptor_requires_proven_primary_padding() {
    use pulsebeam_core::dd::DependencyDescriptorReader;

    for padded in [false, true] {
        let DirectVideo {
            mut tx,
            tx_mid,
            tx_pt,
            mut rx,
            mut path,
            ..
        } = direct_whip_video(pulsebeam_core::fabric::Profile::H264);
        path.install();
        path.drive_fabric();
        let capacity = path.available_ingress();
        let mut reader = DependencyDescriptorReader::new();
        let entry = [0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0];
        for (sequence, descriptor) in [(100, entry.as_slice()), (102, &[0xc0, 0, 11][..])] {
            if sequence == 102 && padded {
                let (sender, _) = path.origin.with_sink();
                let binding = sender.media_ingress.values_mut().next().unwrap();
                let now = Instant::now();
                let padding = binding.ingress.primary_padding(101, now.into());
                binding.admit(now, &padding, None).unwrap();
            }
            publish_direct_video(
                &mut tx,
                &mut path,
                tx_mid,
                tx_pt,
                sequence,
                Some(descriptor),
            )
            .await;
            path.drive_fabric();
            if sequence == 102 && !padded {
                assert!(path.available_ingress() < capacity);
                pulsebeam_runtime::time::sleep(crate::fabric::REORDER_WAIT).await;
                path.drive_fabric();
            }
            assert_eq!(
                path.available_ingress(),
                capacity,
                "unexpected hold at {sequence}"
            );
            rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
            path.receiver().drain_direct_rtp(rx.clock.monotonic);
            let handoff = (0..16)
                .find_map(|_| {
                    rx.step(path.receiver(), None);
                    path.handoff()
                })
                .expect("media delivery");
            submit_direct_video(&mut rx, &mut path, handoff);
            let packet = rx.received.last().unwrap();
            assert_eq!(packet.payload[2], sequence.to_le_bytes()[0]);
            let dd = packet.header.ext_vals.user_values.get::<PeerDescriptor>();
            assert_eq!(dd.is_some(), sequence == 100 || padded);
            if let Some(raw) = dd {
                reader.read(raw.as_bytes()).unwrap();
            }
        }
        assert_eq!(rx.received.len(), 2);
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn direct_fabric_revalidates_held_dd_at_rtc_admission() {
    use crate::socket::bindings::DirectRtpFixture;
    use pulsebeam_core::fabric::Profile;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::task::{Context, Wake, Waker};

    struct Signal(AtomicBool);
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    for contradict in [false, true] {
        let DirectVideo {
            mut tx,
            tx_mid,
            tx_pt,
            rx: mut pair,
            rx_mid,
            mut path,
            publication,
        } = direct_whip_video(Profile::H264);
        path.install();
        assert!(path.receiver().settle_direct_installs().next().is_none());
        path.drive_fabric();
        let report = path
            .receiver()
            .settle_direct_installs()
            .next()
            .expect("cold install reports before any packet delivery");
        assert_eq!(
            report.install_state(),
            crate::fabric::InstallState::Installed
        );
        assert_eq!(report.grant().publication(), publication);
        assert_eq!(report.grant().connection(), path.receiver().connection_id);
        assert!(path.receiver().settle_direct_installs().next().is_none());
        let at = tx.clock.monotonic.max(pair.clock.monotonic);
        assert!(
            path.origin.poll_refresh(at),
            "cold install wakes its exact source"
        );
        for _ in 0..16 {
            tx.step(path.origin.with_sink().0, None);
            if !tx.refresh.is_empty() {
                break;
            }
        }
        assert_eq!(
            tx.refresh.len(),
            1,
            "refresh must traverse authenticated RTCP"
        );
        assert_eq!(tx.refresh[0].mid, tx_mid);
        assert_eq!(tx.refresh[0].kind, str0m::media::KeyframeRequestKind::Pli);

        let now = pair.clock.monotonic;
        assert!(path.receiver().drain_direct_rtp(now).is_none());
        let signal = Arc::new(Signal(AtomicBool::new(false)));
        let waker = Waker::from(signal.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(
            path.poll_wake(&mut cx).is_ready(),
            "settle the install wake"
        );
        assert!(path.poll_wake(&mut cx).is_pending(), "receiver is parked");

        const ENTRY: &[u8] = &[0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0];
        const CONFLICT: &[u8] = &[0x80, 0, 10, 0x80, 0, 0x3b, 0x40, 0];
        publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, 100, Some(ENTRY)).await;
        path.drive_fabric();
        assert!(
            signal.0.load(Ordering::Relaxed),
            "a single delivery wakes the parked endpoint"
        );
        assert!(path.poll_wake(&mut cx).is_ready());
        // Hold 100 before RTC admission while the driver sees late metadata.
        publish_direct_video(
            &mut tx,
            &mut path,
            tx_mid,
            tx_pt,
            98,
            Some(&[0xc0, 0, 10][..]),
        )
        .await;
        publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, 97, None).await;
        if contradict {
            publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, 99, Some(CONFLICT)).await;
        }
        path.drive_fabric();
        let admit = |pair: &mut Pair, path: &mut DirectRtpFixture| {
            pair.clock.monotonic = pair.clock.monotonic.max(Instant::now());
            assert!(
                path.receiver()
                    .drain_direct_rtp(pair.clock.monotonic)
                    .is_none()
            );
            for _ in 0..16 {
                pair.step(path.receiver(), None);
                if let Some(handoff) = path.handoff() {
                    return Some(handoff);
                }
            }
            None
        };
        let head = admit(&mut pair, &mut path);
        let admitted = if contradict {
            assert!(
                head.is_none(),
                "late contradiction must stop the held RTP projection"
            );
            publish_direct_video(
                &mut tx,
                &mut path,
                tx_mid,
                tx_pt,
                101,
                Some(&[0xc0, 0, 11][..]),
            )
            .await;
            path.drive_fabric();
            admit(&mut pair, &mut path).expect("101 establishes the next admitted output")
        } else {
            head.expect("uncertain late metadata must not block 100")
        };
        if contradict {
            path.revoke_before_udp_submission(admitted);
            continue;
        }
        submit_direct_video(&mut pair, &mut path, admitted);
        assert_eq!(pair.received.len(), 1);
        assert_eq!(pair.received[0].payload.as_ref(), [0xff, 0x00, 100]);

        let at = tx
            .clock
            .monotonic
            .max(pair.clock.monotonic)
            .checked_add(crate::track::KEYFRAME_DEBOUNCE)
            .unwrap();
        pair.clock.monotonic = at;
        tx.clock.monotonic = at;
        pulsebeam_runtime::time::sleep_until(at).await;
        pair.peer
            .direct_api()
            .stream_rx_by_mid(rx_mid, None)
            .unwrap()
            .request_keyframe(str0m::media::KeyframeRequestKind::Pli);
        for _ in 0..16 {
            pair.step(path.receiver(), None);
            if path.origin.poll_refresh(pair.clock.monotonic) {
                break;
            }
        }
        for _ in 0..16 {
            tx.step(path.origin.with_sink().0, None);
            if tx.refresh.len() > 1 {
                break;
            }
        }
        assert_eq!(
            tx.refresh.len(),
            2,
            "receiver PLI must reach the source encoding"
        );
        assert_eq!(tx.refresh[1].mid, tx_mid);
        assert_eq!(tx.refresh[1].kind, str0m::media::KeyframeRequestKind::Pli);

        publish_direct_video(
            &mut tx,
            &mut path,
            tx_mid,
            tx_pt,
            101,
            Some(&[0xc0, 0, 11][..]),
        )
        .await;
        path.drive_fabric();
        let pending = admit(&mut pair, &mut path).expect("RTC ticket for scoped writer cutoff");
        path.prove_scoped_tcp_cutoff(pending, None);
        publish_direct_video(
            &mut tx,
            &mut path,
            tx_mid,
            tx_pt,
            102,
            Some(&[0xc0, 0, 12, 0x80, 0, 0x3b, 0x40, 0]),
        )
        .await;
        path.drive_fabric();
        let successor = admit(&mut pair, &mut path).expect("the successor still admits media");
        submit_direct_video(&mut pair, &mut path, successor);
        assert_eq!(
            pair.received.last().unwrap().payload.as_ref(),
            [0xff, 0x00, 102]
        );
    }
}

async fn prove_authenticated_rtp_timeline(profile: pulsebeam_core::fabric::Profile) {
    use crate::socket::bindings::FabricRtpFixture;
    use pulsebeam_core::fabric::{FabricPacket, Header, Profile};

    use str0m::media::{Direction, MediaKind};
    let (kind, selected) = match profile {
        Profile::Opus => (MediaKind::Audio, None),
        Profile::H264 => (MediaKind::Video, None),
        _ => (MediaKind::Video, Some(profile)),
    };
    let pair_for = |direction| {
        endpoint_pair_at(
            kind,
            direction,
            true,
            None,
            false,
            selected,
            [
                "127.0.0.1:6000".parse().unwrap(),
                "127.0.0.1:5000".parse().unwrap(),
            ],
        )
        .0
    };
    let (mut pair, mut receiver_config, mid, _, payload_type, _) = pair_for(Direction::RecvOnly);
    let (mut publisher, publisher_config, publisher_leg, publisher_mid, publisher_pt, _) =
        pair_for(Direction::SendOnly);
    let mut id = *receiver_config.connection_id.as_bytes();
    id[10..12].copy_from_slice(&500u16.to_be_bytes());
    id[12..].copy_from_slice(&1500u32.to_be_bytes());
    receiver_config.connection_id = entity::ConnectionId::from_bytes(id);
    let mut fixture = FabricRtpFixture::new(publisher_config, receiver_config, true);
    publisher.connect(fixture.publisher());
    pair.connect(fixture.receiver());
    let clock_rate = profile.clock_rate();
    let payload = |sequence: u32| [0xf8, 0xff, sequence.to_le_bytes()[0]];
    let packet = |sequence: u32, timestamp, marker| {
        FabricPacket::new(
            Header {
                profile,
                marker,
                position: sequence.into(),
                timestamp,
            },
            &[],
            bytes::Bytes::copy_from_slice(payload(sequence).as_slice()),
        )
        .unwrap()
    };
    let send = |publisher: &mut Pair, sequence, timestamp, marker| {
        publisher
            .peer
            .direct_api()
            .stream_tx_by_mid(publisher_mid, None)
            .unwrap()
            .write_rtp(
                str0m::rtp::RtpWrite::new(
                    publisher_pt.into(),
                    u64::from(sequence).into(),
                    timestamp,
                    publisher.clock.monotonic.into(),
                    payload(sequence).as_slice(),
                )
                .marker(marker),
            );
    };
    send(&mut publisher, 99_u32, 900, false);
    let mut ingress = None;
    for _ in 0..200 {
        publisher.step(
            fixture.publisher(),
            Some(&mut |rtp: AuthenticatedRtp<'_>| {
                ingress = Some(
                    RtpIngress::bind_whole(
                        profile,
                        rtp.binding(),
                        ExtensionForm::OneByte,
                        &[],
                        Anchors::default(),
                        Limits {
                            positions: NonZeroU16::new(64).unwrap(),
                            max_age: Duration::from_millis(120),
                            max_idle: Duration::from_secs(2),
                        },
                    )
                    .unwrap(),
                );
            }),
        );
        if ingress.is_some() {
            break;
        }
    }
    let publication = fixture
        .publisher()
        .upstream
        .publication_for_mid(publisher_leg)
        .unwrap();
    fixture
        .receiver()
        .negotiated
        .bind_fixture_receiver(publication);
    let clock_origin = publisher.clock.monotonic.max(pair.clock.monotonic);
    publisher.clock.monotonic = clock_origin;
    // Start this real admission/egress trace 400 media ticks before a canonical
    // wrap, at a modern instant that remains inside the fixture's UTC policy.
    let wraps = if profile == Profile::Opus {
        19_000_u128
    } else {
        38_000
    };
    let wrap_tick = (wraps << 32) - 400;
    let canonical_ns =
        i64::try_from((wrap_tick * 1_000_000_000).div_ceil(u128::from(clock_rate))).unwrap();
    pulsebeam_runtime::time::sleep(clock_origin.saturating_duration_since(Instant::now())).await;
    fixture.anchor_clock(
        clock_origin,
        pulsebeam_clock::time::GlobalInstant::from_nanos(canonical_ns),
    );
    let (mut driver, remote) = fixture.install_stock(publication, ingress.unwrap());
    let mut remote = remote.unwrap();
    let mut first_timestamp = None;
    // Use exact nanosecond intervals at both source clock rates.
    let step = if profile == Profile::Opus { 300 } else { 315 };
    for (sequence, timestamp, marker) in [
        (100_u32, 1000_u32, false),
        (102, 1000 + 2 * step, true),
        (101, 1000 + step, false),
    ] {
        send(&mut publisher, sequence, timestamp, marker);
        for _ in 0..8 {
            let (owner, mut sink) = fixture.publisher_with_sink();
            publisher.step_with_sink(owner, None, &mut sink);
            drive_publication_at(&mut driver, publisher.clock.monotonic).await;
        }
    }
    if profile == Profile::Opus {
        fixture.verify_opus_anchor(publication, publisher.clock.monotonic, 102);
    }
    fixture
        .receiver()
        .drain_direct_rtp(publisher.clock.monotonic);
    for (index, (sequence, timestamp, marker, output_sequence, output_timestamp)) in [
        (100_u32, 1000_u32, false, 500_u16, 1500_u32),
        (101, 1000 + step, false, 501, 1500 + step),
        (102, 1000 + 2 * step, true, 502, 1500 + 2 * step),
    ]
    .into_iter()
    .enumerate()
    {
        let offer = remote.try_receive().expect("one Fabric publication").packet;
        assert_eq!(offer.position, u64::from(sequence));
        assert_eq!(offer.image.header().marker, marker);
        let origin = *first_timestamp.get_or_insert_with(|| {
            let elapsed = offer.arrival.duration_since(clock_origin).as_nanos();
            let ticks = (u128::try_from(canonical_ns).unwrap() + elapsed) * u128::from(clock_rate)
                / 1_000_000_000;
            u32::try_from(ticks % (1u128 << 32)).unwrap()
        });
        assert!(origin > u32::MAX - 600, "trace must start before wrap");
        let expected_canonical = origin.wrapping_add(timestamp - 1000);
        assert_eq!(offer.image.header().timestamp, expected_canonical);
        if index == 2 {
            assert!(
                expected_canonical < origin,
                "trace must cross canonical wrap"
            );
        }
        let expected_payload = payload(sequence);
        assert_eq!(offer.image.payload(), expected_payload);
        let now = publisher.clock.monotonic;
        pair.clock.monotonic = now.max(pair.clock.monotonic);
        for _ in 0..200 {
            pair.step_receiver(&mut fixture);
            if pair.received.len() > index {
                break;
            }
        }
        let received = pair
            .received
            .get(index)
            .expect("authenticated output before the next offer");
        assert_eq!(received.header.sequence_number, output_sequence);
        assert_eq!(received.header.timestamp, output_timestamp);
        assert_eq!(received.header.marker, marker);
        assert_eq!(*received.header.payload_type, payload_type);
        assert_eq!(received.payload.as_ref(), expected_payload);
    }
    assert_eq!(pair.received.len(), 3);
    for _ in 0..1100 {
        pair.step_receiver(&mut fixture);
    }
    let now = pair.clock.monotonic;
    let origin = first_timestamp.unwrap();
    assert!(remote.try_receive().is_none(), "no duplicate worker copy");
    let (previous, replacement) = fixture.publisher().splice_publishers(publication);
    let publish = |source: &crate::fabric::Publisher, sequence: u32, timestamp, marker, now| {
        source.publish(
            crate::fabric::Packet::local(packet(sequence, timestamp, marker), sequence.into(), now)
                .into(),
        );
    };
    publish(&previous, 103, origin.wrapping_add(900), false, now);
    drive_publication_at(&mut driver, now).await;
    fixture.receiver().drain_direct_rtp(now);
    pair.stage_receiver_handoff(&mut fixture);
    publish(
        &previous,
        104,
        origin.wrapping_add(199_000),
        false,
        pair.clock.monotonic,
    );
    drive_publication_at(&mut driver, pair.clock.monotonic).await;
    fixture.receiver().drain_direct_rtp(pair.clock.monotonic);
    assert!(fixture.receiver_datagrams_queued());
    for sequence in [103, 104] {
        let offer = remote.try_receive().unwrap().packet;
        assert_eq!(offer.position, u64::from(sequence));
        assert_eq!(offer.image.payload(), payload(sequence));
    }
    assert!(remote.try_receive().is_none());
    let mut writer_blocked = false;
    fixture.submit_receiver(|offered| {
        assert_eq!(offered.len(), 1);
        writer_blocked = true;
        0
    });
    assert!(
        writer_blocked,
        "the RTC datagram must reach the held writer"
    );
    drop(remote);
    assert_eq!(
        fixture.receiver().transport.fabric_primary_progress(mid),
        Some(502)
    );

    // The old epoch reserves a future timestamp. Revoke the branch after
    // protection and batching, but before the socket sees the datagram.
    pair.stage_receiver_handoff(&mut fixture);
    fixture.queue_receiver_datagrams();
    drop(previous);
    fixture.install_receiver(publication, replacement.source());
    crate::fabric::turn(&mut driver);
    fixture.submit_receiver(|_| panic!("revoked datagram reached the socket"));
    assert_eq!(
        fixture.receiver().transport.fabric_primary_progress(mid),
        Some(502)
    );
    let cut_at = pair.clock.monotonic;
    publish(&replacement, 4, origin.wrapping_add(800), true, cut_at);
    drive_publication_at(&mut driver, cut_at).await;
    fixture.receiver().drain_direct_rtp(cut_at);
    for _ in 0..1100 {
        pair.step_receiver(&mut fixture);
    }
    assert_eq!(pair.received.len(), 4);
    let cut_packet = &pair.received[3];
    assert_eq!(cut_packet.header.sequence_number, 506);
    assert_eq!(cut_packet.payload.as_ref(), payload(4));
    assert!(cut_packet.header.marker);
    let cut_timestamp = u64::from(cut_packet.header.timestamp);
    assert_eq!(cut_timestamp, 200_500 + u64::from(clock_rate));
    let old_report = cut_packet.last_sender_info.expect("report before cut");
    assert_eq!(old_report.sender_packet_count, 3);

    let now = pair.clock.monotonic;
    publish(&replacement, 5, origin.wrapping_add(1280), false, now);
    drive_publication_at(&mut driver, now).await;
    fixture.receiver().drain_direct_rtp(now);
    for _ in 0..200 {
        pair.step_receiver(&mut fixture);
        if pair.received.len() == 5 {
            break;
        }
    }
    let probe = &pair.received[4];
    assert_eq!(probe.payload.as_ref(), payload(5));
    assert_eq!(u64::from(probe.header.timestamp), cut_timestamp + 480);
    let new_report = probe.last_sender_info.expect("report after cut");
    assert_eq!(new_report.sender_packet_count, 4);
    assert_eq!(old_report.ssrc, new_report.ssrc);
    let check_report = |rtp: u64, wall: SystemTime, anchor_rtp: u32, canonical: u32| {
        let utc = wall
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let elapsed_tai = utc + 37_000_000_000 - 8_000_082_000;
        let ticks =
            u32::try_from((elapsed_tai * u128::from(clock_rate) / 1_000_000_000) % (1u128 << 32))
                .unwrap();
        let expected = ticks.wrapping_add(anchor_rtp.wrapping_sub(canonical));
        assert!(u32::try_from(rtp).unwrap().abs_diff(expected) <= 1);
    };
    check_report(
        old_report.rtp_time.numer(),
        old_report.ntp_time,
        1500,
        origin,
    );
    check_report(
        new_report.rtp_time.numer(),
        new_report.ntp_time,
        u32::try_from(cut_timestamp).unwrap(),
        origin.wrapping_add(800),
    );
}
