#[cfg(feature = "transport-conformance")]
use std::num::NonZeroU32;
use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU64},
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
    sequences: Vec<u16>,
    first_ingress: Option<Instant>,
    dropped: usize,
    repairs: usize,
    held_repair: Option<Vec<u8>>,
    repair_udp_bytes: usize,
}

impl RtpLoss {
    fn new(primary: u32, repair: u32, sequences: &[u16]) -> Self {
        Self {
            primary,
            repair,
            sequences: sequences.to_vec(),
            first_ingress: None,
            dropped: 0,
            repairs: 0,
            held_repair: None,
            repair_udp_bytes: 0,
        }
    }

    fn release_repair(&mut self) -> Option<Vec<u8>> {
        if self.repairs == self.sequences.len() {
            self.held_repair.take()
        } else {
            None
        }
    }

    fn withhold(&mut self, now: Instant, bytes: &[u8]) -> bool {
        let Some((ssrc, sequence)) = fixture_rtp(bytes) else {
            return false;
        };
        if bytes[0] & 0x20 != 0 {
            return false;
        }
        if ssrc == self.repair {
            self.repairs += 1;
            self.repair_udp_bytes += bytes.len();
            if self.sequences.len() > 1 && self.repairs == 1 {
                self.held_repair = Some(bytes.to_vec());
                return true;
            }
        }
        if ssrc == self.primary {
            if self.sequences.get(self.dropped) == Some(&sequence) {
                self.dropped += 1;
                return true;
            }
            self.first_ingress.get_or_insert(now);
        }
        false
    }
}

struct DelayedHead {
    primary: u32,
    held: Option<net::RecvPacketBatch>,
    markers: usize,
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
    delay_first: Option<DelayedHead>,
    drop_sender_reports: bool,
}

#[cfg(feature = "transport-conformance")]
struct ScopedTestUdp {
    local: pulsebeam_udp::UdpSocket,
    remote: std::net::UdpSocket,
    primary: u32,
    repair: Option<u32>,
    received_primary: usize,
    primary_bytes: usize,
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
                    self.primary_bytes += len;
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
        // Deliver the first protected repair one turn after the others.
        // This leaves an observable turn with only part of the burst repaired.
        if let Some(packet) = self.rtp_loss.as_mut().and_then(RtpLoss::release_repair) {
            ingress(&packet);
        }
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
                        .is_some_and(|loss| loss.withhold(now, &packet.contents))
                    {
                        continue;
                    }
                    if !self.drop_sender_reports || !fixture_srtcp(&packet.contents) {
                        ingress(&packet.contents);
                    }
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
        let mut delay = self.delay_first.take();
        self.peer_datagrams(|batch| {
            if let Some(delay) = &mut delay
                && fixture_rtp(&batch.buf).is_some_and(|(ssrc, _)| ssrc == delay.primary)
            {
                if delay.held.is_none() {
                    delay.held = Some(batch);
                    return;
                }
                delay.markers += usize::from(batch.buf[1] & 0x80 != 0);
            }
            connection
                .transport
                .enqueue_ingress(batch, SocketId::new(0));
        });
        self.delay_first = delay;
    }

    fn peer_datagrams(&mut self, mut deliver: impl FnMut(net::RecvPacketBatch)) {
        let (local, remote, clock) = (self.local, self.remote, self.clock);
        self.drive_peer(|bytes| {
            let len = bytes.len();
            deliver(net::RecvPacketBatch {
                src: remote,
                dst: local,
                len,
                stride: len,
                buf: bytes.to_vec(),
                transport: net::Transport::Udp(net::UdpMode::Scalar),
                received_at: clock,
                ecn: None,
                offset: 0,
            });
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

enum VideoOffer {
    Standard(pulsebeam_core::fabric::Profile),
    BackloggedVp8,
}

fn endpoint_pair_at(
    kind: str0m::media::MediaKind,
    direction: str0m::media::Direction,
    rtp_mode: bool,
    data_stream: Option<NonZeroU16>,
    native: bool,
    video: Option<VideoOffer>,
    [local, remote]: [SocketAddr; 2],
) -> (EndpointPair, String) {
    let backlogged = matches!(video, Some(VideoOffer::BackloggedVp8));
    let video_profile = video.map(|offer| match offer {
        VideoOffer::Standard(profile) => profile,
        VideoOffer::BackloggedVp8 => pulsebeam_core::fabric::Profile::Vp8,
    });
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
                            [
                                "transport-cc".into(),
                                "nack pli".into(),
                                "nack".into(),
                                "ccm fir".into(),
                            ]
                            .into()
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
        if backlogged {
            // One full primary fits while a second must await writer progress.
            negotiator.limits.max_queued_media_bytes = 1_232;
        }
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
        delay_first: None,
        drop_sender_reports: false,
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
        false,
    )
    .await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn opaque_datagrams_use_admission_time_instead_of_the_channel_timestamp() {
    exercise_native_channel(ChannelPath::Direct, Default::default(), false).await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn optional_dd_preserves_one_message_across_sctp_sequence_wrap() {
    exercise_native_channel(ChannelPath::Direct, Default::default(), true).await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn reliable_native_data_uses_the_exact_sctp_packet_match() {
    exercise_native_channel(
        ChannelPath::Direct,
        pulsebeam_proto::state::OpaqueOptions::topic(pulsebeam_proto::state::DataDelivery::Ordered),
        false,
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
            exercise_native_channel(ChannelPath::Remote, options, false),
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
            profile_id: if !options.require_capture_time { 1 } else { 3 },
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
    fragmented: bool,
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
    let mut control = fabric_native_control(&mut config);
    let mut subscriber_control = fabric_native_control(&mut receiver);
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
        if !options.require_capture_time {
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
    let (_, _encoding, source) = fixture
        .publisher()
        .native_data_direct_source(FIRST_RESOURCE)
        .unwrap();
    assert_eq!(source.incarnation(), track.fabric_data_source().unwrap());
    assert_eq!(
        source.emission(),
        crate::fabric::Emission::opaque(data.facts).unwrap()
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
                marker: fragmented && sequence == 0,
                descriptor: match (fragmented, sequence) {
                    (true, u16::MAX) => Some(&[0x80, 0, 10, 0x80, 1, 0xfc, 0]),
                    (true, 0) => Some(&[0x40, 0, 10]),
                    _ => None,
                },
                payload: bytes,
                capture_time: options.require_capture_time.then_some(&[23; 8]),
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
        ChannelPath::Direct => {
            exercise_direct_data_match(
                &mut fixture,
                &mut subscriber_control,
                &track,
                (&mut subscriber, subscriber_channel.unwrap(), reference),
                (fabric, &mut service),
                (source.clone(), sctp, fragmented),
                send,
            )
            .await;
        }
        #[cfg(not(feature = "sim"))]
        ChannelPath::Remote => {
            exercise_member_data_match(
                &mut fixture,
                &mut subscriber_control,
                &track,
                (&mut subscriber, subscriber_channel.unwrap()),
                (source.clone(), _encoding),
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
    assert!(source.is_live());
    drop(service);
    assert!(!source.is_live());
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

async fn exercise_direct_data_match(
    fixture: &mut crate::socket::bindings::FabricRtpFixture,
    subscriber_control: &mut crate::control::native::fixture::NativeControl,
    track: &crate::track::Track,
    (subscriber, subscriber_channel, reference): (&mut Pair, str0m::channel::ChannelId, u64),
    (fabric, service): (
        crate::fabric::Control,
        &mut pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
    ),
    (source, foreign, fragmented): (
        crate::fabric::Source,
        pulsebeam_rtc::DataChannelInstallation,
        bool,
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
    let start = Instant::now();
    for position in [u16::MAX, 0] {
        if position == 0 {
            pulsebeam_runtime::time::sleep(Duration::from_millis(10)).await;
        }
        let available = source.available_ingress();
        send(fixture, position, payload);
        send(fixture, position, payload);
        assert_eq!(source.available_ingress(), available - 1);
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
        if fragmented {
            if position == u16::MAX {
                assert!(messages.next().is_none(), "incomplete message escaped");
                continue;
            }
            let mut reader = pulsebeam_core::dd::DependencyDescriptorReader::new();
            let packets = messages
                .map(|message| wire.parse(&message.data).unwrap())
                .collect::<Vec<_>>();
            let [head, tail] = packets.as_slice() else {
                panic!("expected exactly one complete message, got {packets:?}");
            };
            assert_eq!(tail.sequence, head.sequence.wrapping_add(1));
            assert_eq!(tail.timestamp, head.timestamp);
            for (packet, last) in [(head, false), (tail, true)] {
                let dd = reader.read(packet.descriptor.unwrap()).unwrap();
                assert_eq!(
                    (dd.start_of_frame, dd.end_of_frame, packet.marker),
                    (!last, last, last)
                );
                assert_eq!(packet.payload, payload);
            }
            continue;
        }
        let message = messages.next().unwrap();
        assert!(
            messages.next().is_none(),
            "one authorized copy per subscription"
        );
        let received = wire.parse(&message.data).unwrap();
        assert_eq!(
            received.marker,
            matches!(track, crate::track::Track::Data(data) if data.facts.clock_rate == 90_000 && data.facts.topic_delivery.is_none())
        );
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
            let ticks = if matches!(track, crate::track::Track::Data(data) if data.facts.clock_rate == 90_000 && data.facts.topic_delivery.is_none())
            {
                u32::try_from(Instant::now().duration_since(start).as_millis()).unwrap() * 90
            } else {
                0
            };
            assert_eq!(
                coordinates,
                (sequence.wrapping_add(1), timestamp.wrapping_add(ticks))
            );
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
) -> crate::control::native::fixture::NativeControl {
    use pulsebeam_proto::native_lite::RtpProfile;
    let mut control = fabric_native_control_with_capabilities(config, None);
    control.web_profiles(RtpProfile::sctp_templates(0).unwrap());
    control
}

fn fabric_native_control_with_capabilities(
    config: &mut ConnectionConfig,
    capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
) -> crate::control::native::fixture::NativeControl {
    use crate::control::native::fixture::NativeControl;
    let (control, handoff) = NativeControl::new(
        config.participant_id,
        config.connection_id,
        config.scope.room.unwrap(),
        capabilities,
        config.authorization_expiry.unix_seconds(),
    );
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
async fn refused_described_opus_primary_invalidates_only_its_output_dependencies() {
    use crate::fabric::{self, Emission, subscriber::Subscriber};
    use pulsebeam_core::{
        fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile},
        identity::PublicationId,
    };
    use str0m::media::{Direction, MediaKind};

    let publication = PublicationKey::Audio(PublicationId::mint());
    let (mut rx, mut config, mid, ..) =
        endpoint_pair(MediaKind::Audio, Direction::RecvOnly, true, None);
    config.resources.bind_fixture_receiver(publication);
    let grant = Subscriber::new(config.connection_id, publication);
    let mut owner = Connection::new(config, pulsebeam_runtime::rt::EndpointWake::pair().1).0;
    rx.connect(&mut owner);
    let (fabric, actor, driver) = fabric::Control::fixture(publication);
    owner.fabric = Some(fabric);
    let mut driver = pulsebeam_runtime::rt::ManagedService::without_socket(driver);
    let kind = ExtensionKind::DependencyDescriptor;
    let publisher = actor
        .publisher(Emission::new(Profile::Opus, &[kind]).unwrap(), None)
        .unwrap();
    assert!(owner.install_direct_rtp(
        &publisher.source(),
        crate::participant::DirectInput::Local(None),
        grant
    ));
    drive_publication_at(&mut driver, rx.clock.monotonic).await;
    let authority = owner.settle_direct_installs().next().unwrap();
    let scope = pulsebeam_rtc::MediaScope::new(authority.id().into());
    let mut queue = |owner: &mut Connection, frame: u8, value: &[u8]| {
        let now = Instant::now();
        let position = u64::from(frame) + 990;
        let image = FabricPacket::new(
            Header {
                profile: Profile::Opus,
                position: (u32::from(frame) + 990).into(),
                marker: false,
                timestamp: u32::from(frame) * 960,
            },
            &[Extension { kind, value }],
            bytes::Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        )
        .unwrap();
        publisher.publish(fabric::Packet::local(image, position, now).into());
        fabric::turn(&mut driver);
        owner.drain_direct_rtp(now);
        owner.transport.connection_stats().queued_media_bytes
    };
    let first = queue(&mut owner, 10, &[0xc0, 0, 10, 0x80, 1, 0xfc, 0]);
    assert!(first > 0);
    let handoff = |rx: &mut Pair, owner: &mut Connection, position, accepted| {
        let offered = (0..16)
            .find_map(|_| {
                rx.step(owner, None);
                owner.staged_handoff()
            })
            .expect("scoped primary");
        assert_eq!(offered.scope, scope.with_source(position, None));
        owner.dispatch_staged_media();
        let mut udp = crate::participant::batcher::UdpBatch::new(1);
        assert!(udp.fill(&mut owner.take_udp_work()));
        assert!(!udp.is_empty());
        assert_eq!(
            udp.submit(|packets| {
                assert_eq!(packets.len(), 1);
                usize::from(accepted)
            }),
            usize::from(accepted)
        );
        assert!(owner.poll_udp_receipt());
    };
    handoff(&mut rx, &mut owner, 1000, true);
    pulsebeam_runtime::time::sleep_until(rx.clock.monotonic).await;
    assert!(queue(&mut owner, 11, &[0xc0, 0, 11, 0x12, 0]) > 0);
    assert!(queue(&mut owner, 12, &[0xc0, 0, 12, 0x12, 0]) > first);
    handoff(&mut rx, &mut owner, 1001, false);
    rx.step(&mut owner, None);
    pulsebeam_runtime::time::sleep_until(rx.clock.monotonic).await;
    assert_eq!(owner.transport.connection_stats().queued_media_bytes, 0);
    // Neither the refused 11 nor its abandoned successor 12 can be a reference.
    assert_eq!(queue(&mut owner, 13, &[0xc0, 0, 13, 0x12, 0]), 0);
    assert_eq!(queue(&mut owner, 14, &[0xc0, 0, 14, 0x12, 0x40]), 0);
    // Frame 15 depends only on the transmitted frame 10.
    assert!(queue(&mut owner, 15, &[0xc0, 0, 15, 0x12, 0x80]) > 0);
    let offered = (0..16)
        .find_map(|_| {
            rx.step(&mut owner, None);
            owner.staged_handoff()
        })
        .expect("protected continuation");
    assert!(owner.transport.discard_rtp(mid));
    assert!(owner.staged_handoff().is_none());
    assert!(!owner.transport.resolve_handoff(offered.id, true));
    assert_eq!(owner.transport.connection_stats().queued_media_bytes, 0);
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
    let now = pair.clock.monotonic;
    let binding = connection.media_ingress.get_mut(&primary).unwrap();
    // Both positions fail the epoch check, but only exhaustion retires the
    // publication and invalidates an already dispatched delivery.
    for (position, live) in [(received.packet.position + 4097, true), (1 << 48, false)] {
        let padding = binding.ingress.primary_padding(position, now.into());
        assert_eq!(
            binding.admit(now, &padding, None),
            Err(pulsebeam_core::fabric::media_source::Rejected::Epoch)
        );
        assert_eq!(received.authority.is_live(), live);
    }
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
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Binding, Budget, Transmission},
    };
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
    let send = |tx: &mut Pair, sequence: u64, marker: bool, bytes: &[u8]| {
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
                .marker(marker)
                .nackable(true),
            );
    };
    // A single NAL that fits the new envelope but not the old image.
    let mut bytes = [0x65; 1150];
    bytes[1149] = 0xa5;
    send(&mut tx, 65534, true, &bytes);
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
                assert_eq!(packet.wire_header().sequence, 65534);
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
    // A direct FU-A start must reach the client before the publisher
    // submits its end, which will arrive only via RTX.
    bytes[..2].copy_from_slice(&[0x7c, 0x85]);
    send(&mut tx, 65535, false, &bytes);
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
    assert!(!rx.received[0].header.marker);

    let mut lost = bytes;
    lost[1] = 0x45;
    // Lose the first primary of the next cycle. Its RTX carries OSN zero.
    tx.rtp_loss = Some(RtpLoss::new(*ssrc, *repair, &[0]));
    send(&mut tx, 65536, true, &lost);
    send(&mut tx, 65537, true, &[0x61, 0x10]);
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
    assert_eq!((witness.dropped, witness.repairs), (1, 1));
    assert!((1180..=1216).contains(&witness.repair_udp_bytes));
    let repaired = rx
        .received
        .iter()
        .find(|packet| packet.payload.as_ref() == lost)
        .expect("only the authenticated RTX copy can deliver the lost payload");
    assert!(repaired.header.marker);

    let frames: Vec<_> = std::iter::from_fn(|| observer.try_receive()).collect();
    assert_eq!(frames.len(), 3);
    let media_binding = Binding {
        profile: Profile::H264,
        primary: 0x05060708,
        repair: None,
    };
    let mut large_positions = Vec::new();
    for frame in frames {
        let offer = frame.packet;
        let expected = match offer.position {
            65535 => &bytes,
            65536 => &lost,
            65537 => continue,
            other => panic!("unexpected source position {other}"),
        };
        large_positions.push(offer.position);
        assert_eq!(offer.image.payload(), expected);
        let mut image = [0; 1174];
        let sequence = 799 + u16::try_from(large_positions.len()).unwrap();
        assert_eq!(
            media_binding.write(
                Budget::MAX,
                offer.image.original().unwrap(),
                Transmission {
                    sequence,
                    osn: None
                },
                &mut image
            ),
            Ok(1174)
        );
        assert_eq!(
            image[0..2],
            [0x90, if offer.position == 65535 { 102 } else { 0xe6 }]
        );
        let (decoded, hop) = media_binding
            .decode_owned(Budget::MAX, bytes::Bytes::copy_from_slice(&image))
            .unwrap();
        assert_eq!(hop.sequence, sequence);
        assert_eq!(decoded.header().position.get(), offer.position);
        assert!(decoded.same_content(&offer.image));
    }
    assert_eq!(large_positions, [65535, 65536]);

    // One source packet remains one original on the observer branch, even
    // when the receiver must emit multiple protected FU-A packets.
    fixture
        .receiver()
        .media_egress
        .values_mut()
        .next()
        .unwrap()
        .leg
        .set_wire_budget(512);
    let first = rx.received.len();
    let mut nal = bytes;
    nal[0] = 0x65;
    send(&mut tx, 65538, true, &nal);
    send(&mut tx, 65539, true, &[0x61, 0x23]);
    for _ in 0..200 {
        let (owner, mut sink) = fixture.publisher_with_sink();
        tx.step_with_sink(owner, None, &mut sink);
        drive_publication_at(&mut driver, tx.clock.monotonic).await;
        fixture.receiver().drain_direct_rtp(tx.clock.monotonic);
        rx.step_receiver(&mut fixture);
        if rx
            .received
            .last()
            .is_some_and(|p| p.payload.as_ref() == [0x61, 0x23])
        {
            break;
        }
    }
    let original = observer.try_receive().unwrap().packet;
    assert_eq!(original.position, 65538);
    assert_eq!(original.image.payload(), nal);
    let suffix = &rx.received[first..];
    let start = suffix
        .iter()
        .position(|packet| packet.payload.first() == Some(&0x7c))
        .unwrap();
    let fragments = &suffix[start..];
    assert_eq!(fragments.last().unwrap().payload.as_ref(), [0x61, 0x23]);
    let mut rebuilt = vec![0x65];
    for (i, pair) in fragments.windows(2).enumerate() {
        let packet = &pair[0];
        assert_eq!(
            pair[1].header.sequence_number,
            packet.header.sequence_number.wrapping_add(1)
        );
        let last = i + 2 == fragments.len();
        assert_eq!(packet.header.marker, last);
        assert_eq!(packet.payload[0], 0x7c);
        assert_eq!(
            packet.payload[1],
            5 | (u8::from(i == 0) << 7) | (u8::from(last) << 6)
        );
        rebuilt.extend_from_slice(&packet.payload[2..]);
    }
    assert_eq!(rebuilt, nal);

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
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn h264_dd_repair_and_structure_change_decode_on_nonfragmenting_udp() {
    decode_stock_h264_on_participant_udp(true).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn dd_free_h264_repairs_at_exact_protected_ceiling_on_participant_udp() {
    decode_stock_h264_on_participant_udp(false).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn native_maximum_encoded_opus_reaches_authenticated_rtp() {
    use crate::stock_rtc::{LoopbackMedia, assert_decoded_stock_opus};

    let opus = padded_stock_opus_packet(1_200);
    assert_decoded_stock_opus(opus.clone(), 960);

    // The observation socket must not inherit the narrower Fabric limit.
    let (mut publisher, config, _, primary) =
        NativePublisherUdp::connect_with_cap(LoopbackMedia::OpusPublisher, 1_500).await;
    let mut origin = publisher.origin(config, false);
    publisher.native.push_opus(opus.clone(), 960);
    let mut protected = None;
    let mut authenticated = false;
    for _ in 0..200 {
        let (owner, mut sink) = origin.with_sink();
        publisher
            .step(
                Instant::now().max(owner.transport.clock()),
                owner,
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
                        assert_eq!(fixture_protected_payload_len(bytes), opus.len() + 16);
                        assert!(protected.replace(bytes.len()).is_none());
                    }
                    true
                },
            )
            .await;
        pulsebeam_runtime::time::advance(Duration::from_millis(1)).await;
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
    let probe = padded_stock_opus_packet(1_196);
    let opus = padded_stock_opus_packet(pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES - 36);
    let (mut publisher, config, mid, primary) =
        NativePublisherUdp::connect_with_cap(LoopbackMedia::OpusPublisher, PUBLISHER_WIRE_BYTES)
            .await;
    let mut origin = publisher.origin(config, false);
    let mut authenticated = false;
    publisher.native.push_opus(probe, 960);
    for _ in 0..200 {
        let (owner, mut sink) = origin.with_sink();
        publisher
            .step(
                Instant::now().max(owner.transport.clock()),
                owner,
                &mut sink,
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    assert_eq!(packet.primary_ssrc, primary.get());
                    assert_eq!(
                        packet.protected_bytes(),
                        Some(usize::from(PUBLISHER_WIRE_BYTES))
                    );
                    authenticated = true;
                }),
                |_| true,
            )
            .await;
        pulsebeam_runtime::time::advance(Duration::from_millis(1)).await;
        if authenticated {
            break;
        }
    }
    assert!(authenticated);
    let mut endpoint = NativeParticipantUdp::connect_with_cap(
        LoopbackMedia::Opus,
        Some(origin),
        PUBLISHER_WIRE_BYTES,
    )
    .await;
    let (initial, timestamp, _) = endpoint.install_stock(mid, primary, Profile::Opus);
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
    // This primary fits the publisher path but is one byte too large for
    // the client. It must not take the initial client sequence or timestamp.
    publisher
        .native
        .push_opus(padded_stock_opus_packet(opus.len() + 1), 1920);
    let mut oversized = false;
    for _ in 0..200 {
        let (owner, mut sink) = endpoint.fixture.publisher_with_sink();
        publisher
            .step(endpoint.now, owner, &mut sink, None, |bytes| {
                if let Some((ssrc, _)) = fixture_rtp(bytes) {
                    assert_eq!(ssrc, primary.get());
                    assert_eq!(
                        bytes.len(),
                        pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES + 1
                    );
                    oversized = true;
                }
                true
            })
            .await;
        endpoint.step(|native, bytes| {
            assert!(fixture_rtp(bytes).is_none());
            native.deliver(bytes);
        });
        if oversized {
            break;
        }
    }
    assert!(oversized);
    publisher.native.push_opus(opus.clone(), 2880);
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
    assert_eq!(input, Some(opus.len() + 36));
    assert_eq!(output, Some(pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES));
    assert_eq!(endpoint.udp.received_primary, 1);
    assert_eq!(audio.ssrc, endpoint.udp.primary);
    assert_eq!(audio.rtp_timestamp, timestamp);
    assert_eq!(audio.data, opus);
    assert_decoded_stock_opus(audio.data, audio.rtp_timestamp);
    eprintln!(
        "EXERCISED WHIP to WHEP Opus decoded input_bytes={} output_bytes={}",
        input.unwrap(),
        output.unwrap()
    );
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
    let mut origin = publisher.origin(config, split);
    let mut publisher_repair = None;
    let mut initialized = false;
    let mut probe_wire_rtp = 0;
    let mut probe_auth_rtp = 0;
    push(&mut publisher.native);
    for _ in 0..200 {
        let (owner, mut sink) = origin.with_sink();
        publisher
            .step(
                Instant::now().max(owner.transport.clock()),
                owner,
                &mut sink,
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    probe_auth_rtp += 1;
                    assert_eq!(packet.primary_ssrc, primary.get());
                    let repair = packet
                        .declared_repair_ssrc
                        .expect("stock publisher RTX FID");
                    assert!(packet.rid.is_none());
                    assert_eq!(*publisher_repair.get_or_insert(repair), repair);
                    initialized |= packet.wire_header().marker;
                }),
                |bytes| {
                    probe_wire_rtp += usize::from(fixture_rtp(bytes).is_some());
                    true
                },
            )
            .await;
        pulsebeam_runtime::time::advance(Duration::from_millis(1)).await;
        if initialized {
            break;
        }
    }
    assert!(
        initialized,
        "stock source completes the binding probe frame: {probe_wire_rtp} UDP RTP, {probe_auth_rtp} authenticated"
    );
    let mut endpoint =
        NativeParticipantUdp::connect_with_cap(receiver_media, Some(origin), 1_216).await;
    assert!(publisher.native.dd_id.is_none() && endpoint.native.dd_id.is_none());
    let (mut first_output, _, mut observer) = endpoint.install_stock(mid, primary, profile);
    let fid = [endpoint.udp.primary, endpoint.udp.repair.unwrap()];
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Recovery {
        Direct,
        PublisherLoss(usize),
        SubscriberLoss(usize),
        Refresh,
    }
    let mut previous_timestamp = None;
    let mut reference = None;
    let mut next_position = None;
    // Keep the original cold loss on each codec's first observed leg. Then
    // compare the identical stock keyframe across refresh and burst repair.
    let mut cases = [
        Recovery::PublisherLoss(1),
        Recovery::SubscriberLoss(1),
        Recovery::Refresh,
        Recovery::PublisherLoss(2),
        Recovery::SubscriberLoss(2),
    ];
    if profile == Profile::H264 {
        cases.swap(0, 1);
    }
    let cases = if split && profile == Profile::Av1 {
        &[Recovery::Direct, Recovery::PublisherLoss(2)][..]
    } else {
        &cases[..]
    };
    for &recovery in cases {
        publisher.feedback_peak = 0;
        endpoint.feedback_peak = 0;
        if recovery == Recovery::Refresh {
            prove_native_video_refresh(&mut publisher, &mut endpoint, primary.get()).await;
        }
        let (up, down) = match recovery {
            Recovery::PublisherLoss(n) => (n, 0),
            Recovery::SubscriberLoss(n) => (0, n),
            Recovery::Direct | Recovery::Refresh => (0, 0),
        };
        let mut input = RepairWitness::new([primary.get(), publisher_repair.unwrap()], up);
        let mut output = RepairWitness::new(fid, down);
        publisher.originals.clear();
        let mut crossed_payloads = Vec::new();
        let submitted = endpoint.now;
        push(&mut publisher.native);
        let mut decoded = None;
        for _ in 0..1_000 {
            let now = endpoint.now;
            let (owner, mut sink) = endpoint.fixture.publisher_with_sink();
            publisher
                .step(now, owner, &mut sink, None, |bytes| {
                    input.receive(now, bytes)
                })
                .await;
            endpoint.step(|native, bytes| {
                if output.receive(now, bytes) {
                    native.deliver(bytes);
                }
            });
            if let Some(observer) = &mut observer {
                while let Some(delivery) = observer.try_receive() {
                    let packet = &delivery.packet.image;
                    let header = packet.header();
                    assert_eq!(header.profile, profile);
                    crossed_payloads.push((
                        header.position.get(),
                        header.marker,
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
        let (first_input, input_start, input_time) = input.first.unwrap();
        let (sequence, output_start, output_time) = output.first.unwrap();
        assert_eq!(frame.rtp_timestamp, output_time);
        if let Some((prior_input, prior_output)) =
            previous_timestamp.replace((input_time, output_time))
        {
            let delta = input_time.wrapping_sub(prior_input);
            assert!((1..=0x7fff_ffff).contains(&delta));
            assert_eq!(output_time.wrapping_sub(prior_output), delta);
        }
        assert_eq!(sequence, first_output);
        assert!(
            input.primary_sizes.len() >= 3
                && input.primary_sizes.values().any(|size| size.wire >= 1_100)
        );
        assert_eq!(input.primary_sizes.len(), output.primary_sizes.len());
        for (sequence, size) in &input.primary_sizes {
            let projected = first_output.wrapping_add(sequence.wrapping_sub(first_input));
            let sent = output.primary_sizes[&projected];
            assert!(sent.wire <= pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES);
            assert_eq!(sent.payload, size.payload, "direct RTP fragment length");
        }
        first_output = first_output.wrapping_add(u16::try_from(input.primary_sizes.len()).unwrap());
        if observer.is_some() {
            // Repairs can cross the worker boundary after later primaries.
            // Reconstruct by N, not by observation order or RTX sequence.
            if up != 0 {
                crossed_payloads.sort_unstable_by_key(|packet| packet.0);
            }
            assert_eq!(crossed_payloads.len(), input.primary_sizes.len());
            assert_eq!(crossed_payloads.len(), publisher.originals.len());
            for (position, crossed_marker, payload, protected) in &crossed_payloads {
                assert_eq!(*next_position.get_or_insert(*position), *position);
                next_position = Some(position + 1);
                let sequence = u16::try_from(position & u64::from(u16::MAX)).unwrap();
                let original = &publisher.originals[&sequence];
                assert_eq!(payload, &original.payload);
                assert_eq!(*crossed_marker, original.marker);
                assert_eq!(original.repair, input.lost.contains(&sequence));
                // A recovered original has no observed protected primary size.
                let observed = (!original.repair).then(|| input.primary_sizes[&sequence].wire);
                assert_eq!(protected.map(|size| usize::from(size.get())), observed);
            }
        }
        let repair = match recovery {
            Recovery::PublisherLoss(_) => Some(input.verify_repair(publisher.feedback_peak, 1_216)),
            Recovery::SubscriberLoss(_) => {
                let mut expected: Vec<_> = output
                    .lost
                    .iter()
                    .map(|seq| output.primary_sizes[seq].wire + 2)
                    .collect();
                expected.sort_unstable();
                let mut actual = output.repair_sizes();
                actual.sort_unstable();
                assert_eq!(actual, expected, "fixed viewer extension layout");
                Some(output.verify_repair(
                    endpoint.feedback_peak,
                    pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES,
                ))
            }
            Recovery::Direct | Recovery::Refresh => None,
        };
        decode(&frame);
        if let Some(expected) = &reference {
            assert!(
                &frame.data == expected,
                "{profile:?} {recovery:?}: different access unit after repair"
            );
        } else {
            reference = Some(frame.data);
        }
        let input_end = input.marker.unwrap();
        let output_end = output.marker.unwrap();
        // The cold H.264 source spans several turns. Later keyframes
        // can arrive in a single turn, with no earlier handoff possible.
        if profile == Profile::H264 && recovery == Recovery::SubscriberLoss(1) {
            assert!(
                output_start < input_end,
                "direct H.264 waited for the complete picture"
            );
        }
        let ms = |at: Instant| at.duration_since(submitted).as_millis();
        let path = if profile == Profile::Av1 {
            "Native media"
        } else {
            "WHIP to WHEP"
        };
        eprintln!(
            "EXERCISED {path} {profile:?} split={split} {recovery:?} decoded=1280x720 primaries={} input_bytes={} output_bytes={} input_rtx={:?} output_rtx={:?} input_ms={}..{} output_ms={}..{} repair={repair:?} reassembled_ms={}",
            input.primary_sizes.len(),
            input
                .primary_sizes
                .values()
                .map(|size| size.wire)
                .sum::<usize>(),
            output
                .primary_sizes
                .values()
                .map(|size| size.wire)
                .sum::<usize>(),
            input.repair_sizes(),
            output.repair_sizes(),
            ms(input_start),
            ms(input_end),
            ms(output_start),
            ms(output_end),
            ms(endpoint.now)
        );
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
fn fixture_protected_payload_len(bytes: &[u8]) -> usize {
    let base = 12 + usize::from(bytes[0] & 0x0f) * 4;
    let extension = if bytes[0] & 0x10 != 0 {
        4 + 4 * usize::from(u16::from_be_bytes([bytes[base + 2], bytes[base + 3]]))
    } else {
        0
    };
    assert_eq!(bytes[0] & 0x20, 0, "no RTP padding");
    bytes.len() - base - extension
}

#[cfg(feature = "transport-conformance")]
#[derive(Debug, Clone, Copy)]
struct ProtectedSize {
    wire: usize,
    payload: usize,
}

#[cfg(feature = "transport-conformance")]
#[derive(Debug)]
struct RepairWitness {
    fid: [u32; 2],
    drop_count: usize,
    first: Option<(u16, Instant, u32)>,
    marker: Option<Instant>,
    primary_sizes: std::collections::BTreeMap<u16, ProtectedSize>,
    lost: Vec<u16>,
    lost_at: Option<Instant>,
    repairs: Vec<ProtectedSize>,
    repaired_at: Option<Instant>,
}

#[cfg(feature = "transport-conformance")]
impl RepairWitness {
    fn new(fid: [u32; 2], drop_count: usize) -> Self {
        Self {
            fid,
            drop_count,
            first: None,
            marker: None,
            primary_sizes: Default::default(),
            lost: Vec::new(),
            lost_at: None,
            repairs: Vec::new(),
            repaired_at: None,
        }
    }

    fn repair_sizes(&self) -> Vec<usize> {
        self.repairs.iter().map(|size| size.wire).collect()
    }

    fn verify_repair(&self, feedback: usize, cap: usize) -> Duration {
        assert_eq!(self.lost.len(), self.drop_count, "{self:?}");
        assert!((1..=1_216).contains(&feedback));
        assert!(
            self.repairs
                .iter()
                .all(|size| (1_100..=cap).contains(&size.wire))
        );
        // RTX can carry a different extension block (for example repaired
        // RID). The SRTP tag is unchanged; only the payload gains an OSN.
        let mut expected: Vec<_> = self
            .lost
            .iter()
            .map(|seq| self.primary_sizes[seq].payload + 2)
            .collect();
        let mut actual: Vec<_> = self.repairs.iter().map(|size| size.payload).collect();
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected, "standard RTX adds its two-byte OSN");
        self.repaired_at
            .unwrap()
            .duration_since(self.lost_at.unwrap())
    }

    fn receive(&mut self, now: Instant, bytes: &[u8]) -> bool {
        let Some((ssrc, sequence)) = fixture_rtp(bytes) else {
            return true;
        };
        let size = ProtectedSize {
            wire: bytes.len(),
            payload: fixture_protected_payload_len(bytes),
        };
        if ssrc == self.fid[1] {
            self.repairs.push(size);
            self.repaired_at = Some(now);
        } else {
            assert_eq!(ssrc, self.fid[0]);
            assert!(self.primary_sizes.insert(sequence, size).is_none());
            let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
            let (first, _, sample) = *self.first.get_or_insert((sequence, now, timestamp));
            assert_eq!(timestamp, sample);
            if bytes[1] & 0x80 != 0 {
                assert!(self.marker.replace(now).is_none());
            } else if self.lost.len() < self.drop_count && sequence != first && bytes.len() >= 1_100
            {
                if let Some(previous) = self.lost.last() {
                    assert_eq!(sequence, previous.wrapping_add(1), "loss must be a burst");
                }
                self.lost_at.get_or_insert(now);
                self.lost.push(sequence);
                return false;
            }
        }
        true
    }
}

fn fixture_srtcp(bytes: &[u8]) -> bool {
    matches!(bytes, [first, 192..=223, ..] if first >> 6 == 2)
}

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
    source: Option<&crate::track::Track>,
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
            let mut negotiator = crate::control::Negotiator::new(config.local_candidates);
            let creds = crate::control::ufrag::test_credentials();
            let offer = offer.as_str().to_owned();
            let (accepted, _, resources) = if let Some(source) = source {
                assert!(capabilities.is_none());
                negotiator
                    .create_whep_answer(offer, creds, now.into(), source)
                    .unwrap()
            } else {
                negotiator
                    .create_answer(offer, creds, now.into(), capabilities)
                    .unwrap()
            };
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
struct StockOriginal {
    payload: Vec<u8>,
    marker: bool,
    repair: bool,
}

#[cfg(feature = "transport-conformance")]
struct NativePublisherUdp {
    local: pulsebeam_udp::UdpSocket,
    remote: pulsebeam_udp::UdpSocket,
    native: crate::stock_rtc::NativeMediaEndpoint,
    ingress_socket: SocketId,
    originals: std::collections::BTreeMap<u16, StockOriginal>,
    feedback_sent: usize,
    feedback_peak: usize,
}

#[cfg(feature = "transport-conformance")]
impl NativePublisherUdp {
    fn origin(
        &mut self,
        config: ConnectionConfig,
        split: bool,
    ) -> crate::socket::bindings::DirectRtpOrigin {
        self.ingress_socket = SocketId::new(if split { 1 } else { 0 });
        crate::socket::bindings::DirectRtpOrigin::at(config, self.ingress_socket, 2)
    }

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
        let whip = !matches!(media, crate::stock_rtc::LoopbackMedia::Av1Publisher);
        let (mut stock, session, mut resources) =
            native_loopback_admission(local.local_addr(), media, None);
        if whip {
            resources
                .name_whip_tracks(&session, &Default::default())
                .unwrap();
        }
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
        if let Some(elapsed) = Instant::from(stock.at()).checked_duration_since(Instant::now()) {
            pulsebeam_runtime::time::advance(elapsed).await;
        }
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
                originals: Default::default(),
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
                    publisher
                        .poll_transport_with(|packet| {
                            // Identical keyframes can be fragmented differently as
                            // the sender adapts. Compare the actual authenticated AU.
                            let header = packet.wire_header();
                            let payload = packet.wire_payload();
                            if payload.is_empty() {
                                return;
                            }
                            let (seq, bytes) = if packet.is_repair {
                                let (osn, bytes) = payload.split_at(2);
                                (u16::from_be_bytes(osn.try_into().unwrap()), bytes)
                            } else {
                                (header.sequence, payload)
                            };
                            let original = StockOriginal {
                                payload: bytes.to_vec(),
                                marker: header.marker,
                                repair: packet.is_repair,
                            };
                            assert!(self.originals.insert(seq, original).is_none());
                        })
                        .0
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
    async fn connect_with_cap(
        media: crate::stock_rtc::LoopbackMedia,
        mut publisher: Option<crate::socket::bindings::DirectRtpOrigin>,
        cap: u16,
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
        let source = publisher.as_mut().map(|origin| {
            origin
                .take_publication()
                .expect("authenticated source announcement")
        });
        let whep = source
            .as_ref()
            .filter(|_| !matches!(media, LoopbackMedia::Av1));
        let (mut stock, session, resources) = native_loopback_admission(local_addr, media, whep);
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
            primary_bytes: 0,
            peak: 0,
        };
        let receiver_config = ConnectionConfig {
            scope: entity::ConnectionScope {
                project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
                room: None,
            },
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
        let mut fixture = if let Some(origin) = publisher {
            FabricRtpFixture::from_origin(origin, receiver_config)
        } else {
            let (mut peer, config, _, _, _) = media_pair(kind, Direction::SendOnly, true);
            let mut fixture = FabricRtpFixture::new(config, receiver_config, false);
            peer.connect(fixture.publisher());
            now = now.max(peer.clock.monotonic);
            fixture
        };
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
        mid: Mid,
        primary: NonZeroU32,
        profile: pulsebeam_core::fabric::Profile,
    ) -> (u16, u32, Option<crate::fabric::Subscriber>) {
        let publisher = self.fixture.publisher();
        let publication = publisher.upstream.publication_for_mid(mid).unwrap();
        let binding = if profile == pulsebeam_core::fabric::Profile::Av1 {
            // This fixture negotiates AV1 with explicit Native capabilities,
            // not the public WHIP offer policy. Exercise only the media binding.
            let (_, binding) = publisher
                .transport
                .sdp_receive_binding(mid, primary.get())
                .unwrap();
            RtpIngress::bind_local_endpoint(profile, binding).unwrap()
        } else {
            let (track, binding) = publisher.prepare_whip_rtp_ingress(publication).unwrap();
            assert_eq!(track.id, publication);
            assert!(track.track_id.is_some());
            binding
        };
        assert_eq!(binding.primary_ssrc(), primary.get());
        assert_eq!(binding.emission().profile(), profile);
        let receiver = self.fixture.receiver();
        if profile == pulsebeam_core::fabric::Profile::Av1 {
            receiver.negotiated.bind_fixture_receiver(publication);
        } else {
            let [media] = receiver.negotiated.media_sections() else {
                panic!("one WHEP receiver")
            };
            assert_eq!(media.receive_publication, Some(publication));
        }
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

    const WIRE_CAP: usize = pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES;
    const RTP_HEADER: usize = 12;
    const GCM_TAG: usize = 16;
    const RTX_OSN: usize = 2;
    const PAYLOAD_CAP: usize = WIRE_CAP - RTP_HEADER - GCM_TAG - RTX_OSN;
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
    let mut endpoint = NativeParticipantUdp::connect_with_cap(
        media,
        None,
        pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES,
    )
    .await;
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
                assert!(bytes.len() <= WIRE_CAP);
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
                        assert_eq!(bytes.len(), WIRE_CAP, "full-size protected RTX");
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
    assert!((1_000..=WIRE_CAP).contains(&endpoint.udp.peak));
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
            Some(
                if profile == pulsebeam_core::fabric::Profile::Vp8
                    && direction == Direction::RecvOnly
                {
                    VideoOffer::BackloggedVp8
                } else {
                    VideoOffer::Standard(profile)
                },
            ),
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
    write_direct_fragment(
        tx,
        mid,
        pt,
        sequence,
        (sequence * 900, true),
        raw,
        vec![0x61, 0, sequence.to_le_bytes()[0]],
    );
}

fn write_direct_fragment(
    tx: &mut Pair,
    mid: str0m::media::Mid,
    pt: u8,
    sequence: u32,
    (timestamp, marker): (u32, bool),
    raw: Option<&[u8]>,
    payload: Vec<u8>,
) {
    let mut ext = str0m::rtp::ExtensionValues::default();
    if let Some(raw) = raw {
        ext.user_values
            .set(PeerDescriptor::from_bytes(raw).unwrap());
    }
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
    let av1 = source
        .as_video()
        .and_then(|video| video.format.as_ref())
        .is_some_and(|f| f.mime_type.eq_ignore_ascii_case("video/av1"));
    let payload = |sequence: u32| {
        let tag = sequence.to_le_bytes()[0];
        if av1 {
            vec![
                0x28, 11, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2, 0x30, 0x10, tag,
            ]
        } else {
            vec![0x61, 0, tag]
        }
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
        let burst = if ssrcs.len() == 2 {
            u32::try_from(crate::participant::direct_rtp::DELIVERY_BATCH).unwrap() + 1
        } else {
            1
        };
        for sequence in [100, 100 + burst.max(3)] {
            let split = sequence == 100 && ssrcs.len() == 2;
            let count = if split { burst } else { 1 };
            expected_copies += usize::try_from(count).unwrap();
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
                write_direct_fragment(
                    tx,
                    tx_mid,
                    tx_pt,
                    sequence,
                    (sequence * 900, true),
                    Some(&raw),
                    payload(sequence),
                );
                flush_direct_video(tx, path, sequence).await;
                path.drive_fabric();
            } else {
                for n in sequence..sequence + count {
                    write_direct_fragment(tx, tx_mid, tx_pt, n, (n * 900, true), None, payload(n));
                }
                let (sender, mut sink) = path.origin.with_sink();
                tx.step_with_sink(sender, None, &mut sink);
            }
            while copies.get() < expected_copies {
                progress.notified().await;
            }
            crate::fabric::turn(&mut service);
            // The actor can activate after the control poll but before the
            // endpoint settles changes. That sweep cannot see the binding yet.
            assert!(
                path.receiver()
                    .settle_direct_installs()
                    .all(|m| !m.is_live())
            );
            assert!(path.receiver().drain_direct_rtp(Instant::now()).is_some());
            // Hold the first Opus binding across more than one drain budget.
            // The second receiver must continue before the first is installed.
            let delayed = split.then(|| changes.changes().next().unwrap());
            assert_eq!(
                path.apply_changes(&mut changes),
                ssrcs.len() - usize::from(split)
            );
            let mut live = path
                .receiver()
                .settle_direct_installs()
                .filter(crate::fabric::Match::is_live)
                .collect::<Vec<_>>();
            if let Some(change) = delayed {
                assert_eq!(live.len(), 1);
                assert_eq!(live[0].grant().target().receiver, Some(SECOND_RESOURCE));
                for n in sequence..sequence + burst {
                    crate::fabric::turn(&mut service);
                    receive_native_payload(rx, path, false, &ssrcs[1..], n, &payload(n));
                }
                path.apply_change(change);
                live.insert(0, path.receiver().settle_direct_installs().next().unwrap());
            }
            assert_eq!(
                live.iter()
                    .map(|m| m.grant().target().receiver)
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(path.receiver().settle_direct_installs().next().is_none());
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
            if split {
                for n in sequence..sequence + burst {
                    receive_native_payload(rx, path, false, &ssrcs[..1], n, &payload(n));
                }
            } else {
                receive_native_payload(rx, path, false, ssrcs, sequence, &payload(sequence));
            }
            assert_eq!(copies.get(), expected_copies);
            held = live;
            if sequence == 100 {
                if structure.is_some() {
                    // A high-only explicit DTI must not consume a WAN index.
                    // The next base is still admitted on the same output.
                    for (n, enhancement) in [(101, true), (102, false)] {
                        tx.clock.monotonic = tx.clock.monotonic.max(Instant::now());
                        write_direct_fragment(
                            tx,
                            tx_mid,
                            tx_pt,
                            n,
                            (n * 900, true),
                            descriptor(n, enhancement).as_deref(),
                            payload(n),
                        );
                        flush_direct_video(tx, path, n).await;
                        path.drive_fabric();
                    }
                    expected_copies += 1;
                    let _ = path
                        .poll_wake(&mut std::task::Context::from_waker(std::task::Waker::noop()));
                    pulsebeam_runtime::select! {
                        result = &mut service => panic!("import ended: {result:?}"),
                        () = std::future::poll_fn(|cx| path.poll_wake(cx)) => {}
                    }
                    receive_native_payload(rx, path, false, ssrcs, 102, &payload(102));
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
    receive_native_payload(
        rx,
        path,
        sequence == 101,
        ssrcs,
        sequence,
        &[0x61, 0, sequence.to_le_bytes()[0]],
    );
}

fn receive_native_payload(
    rx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    check_cutoff: bool,
    ssrcs: &[u32],
    position: u32,
    expected_payload: &[u8],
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
        assert_eq!(admitted.scope.source_position(), Some(u64::from(position)));
        assert_eq!(admitted.scope.provenance(), None);
        if check_cutoff {
            path.prove_scoped_tcp_cutoff(admitted, Some(SECOND_RESOURCE));
        } else {
            submit_direct_video(rx, path, admitted);
        }
    }
    let mut actual: Vec<_> = rx
        .received
        .drain(..)
        .map(|packet| {
            assert_eq!(packet.payload.as_ref(), expected_payload);
            *packet.header.ssrc
        })
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, if check_cutoff { &[] } else { ssrcs });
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
    let mut control = fabric_native_control_with_capabilities(&mut config, Some(capabilities));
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
    path.reinstall_import(Some(SECOND_RESOURCE));
    path.drive_fabric();
    assert_eq!(path.receiver().settle_direct_installs().count(), 1);
    assert_eq!(
        fabric_confirmation(&mut control, path.receiver(), Some(&source))
            .unwrap()
            .binding_id,
        SECOND_RESOURCE
    );
    let _ = path.poll_wake(&mut cx);
    assert!(path.poll_wake(&mut cx).is_pending());
    drop(import);
    path.finish_fabric();
    assert!(path.poll_wake(&mut cx).is_ready());
    assert_eq!(path.receiver().settle_direct_installs().count(), 1);
    waiting(&mut control, &mut path, SECOND_RESOURCE);
    assert_eq!(path.receiver().settle_direct_installs().count(), 0);

    // The first receiver was absent after 100. The second admitted 101
    // before the TCP cutoff. Neither receiver resource was released.
    let import = path.replace_import();
    path.set_receivers(&expected);
    path.reinstall_import(Some(SECOND_RESOURCE));
    path.drive_fabric();
    assert_eq!(path.receiver().settle_direct_installs().count(), 2);
    for (n, targets) in [
        (100u32, &[][..]),
        (101, &[7]),
        (102, &[7]),
        (103, &[7, 8]),
        (104, &[7, 8]),
        (105, &[7, 8]),
    ] {
        let now = Instant::now().max(rx.clock.monotonic);
        pulsebeam_runtime::time::sleep_until(now).await;
        let payload = [0x61, 0, n.to_le_bytes()[0]];
        let image = pulsebeam_core::fabric::OwnedPacket::new(
            pulsebeam_core::fabric::Header {
                profile: pulsebeam_core::fabric::Profile::Opus,
                position: n.into(),
                timestamp: n * 900,
                marker: true,
            },
            &[],
            bytes::Bytes::copy_from_slice(&payload),
        )
        .unwrap();
        import
            .publisher()
            .publish(crate::fabric::Packet::member(image, n.into(), now).into());
        path.drive_fabric();
        // Check the admission boundary before an output timeline can hide a replay.
        path.receiver()
            .drain_direct_rtp(now - Duration::from_millis(1));
        assert_eq!(
            path.receiver()
                .direct_rtp
                .as_ref()
                .unwrap()
                .deferred_outputs()
                .count(),
            targets.len(),
            "admissions for N={n}"
        );
        rx.clock.monotonic = now;
        path.receiver().drain_direct_rtp(now);
        if n == 104 {
            // Endpoint changes run before the previous turn's UDP receipt.
            // One receiver is in the writer and the other is still queued.
            let handoff = (0..16)
                .find_map(|_| {
                    rx.step(path.receiver(), None);
                    path.handoff()
                })
                .unwrap();
            assert_eq!(handoff.scope.source_position(), Some(n.into()));
            path.stage_udp(handoff);
            path.set_receivers(&[]);
            assert!(
                path.receiver().disconnect_reason.is_none(),
                "{:?}",
                path.receiver().disconnect_reason
            );
            path.assert_udp_refused(handoff);
            assert_eq!(
                path.receiver()
                    .transport
                    .connection_stats()
                    .queued_media_bytes,
                0
            );
            assert!(rx.received.is_empty());
            path.set_receivers(&expected);
            path.drive_fabric();
            assert_eq!(path.receiver().settle_direct_installs().count(), 2);
            continue;
        }
        for _ in 0..16 {
            rx.step(path.receiver(), None);
            if let Some(handoff) = path.handoff() {
                submit_direct_video(&mut rx, &mut path, handoff);
            }
        }
        let mut received = rx
            .received
            .drain(..)
            .map(|packet| {
                assert_eq!(packet.payload.as_ref(), payload);
                *packet.header.ssrc
            })
            .collect::<Vec<_>>();
        received.sort_unstable();
        assert_eq!(received, targets, "outputs for N={n}");
    }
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
                Some(VideoOffer::Standard(profile)),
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
        if selected && profile == Profile::Av1 {
            id[10..12].copy_from_slice(&u16::MAX.to_be_bytes());
        }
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
            fabric_native_control_with_capabilities(config, Some(caps.clone()))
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
        let authority = path.receiver().settle_direct_installs().next().unwrap();
        assert_eq!(
            authority.install_state(),
            crate::fabric::InstallState::Installed
        );
        let live = fabric_confirmation(&mut rx_control, path.receiver(), Some(&source)).unwrap();
        assert_eq!(
            (live.binding_id, live.publication_id),
            (FIRST_RESOURCE, publication.as_str())
        );
        if !selected {
            let first: u32 = if profile == Profile::Av1 {
                path.receiver()
                    .media_egress
                    .get_mut(&mid)
                    .unwrap()
                    .leg
                    .set_wire_budget(1104);
                prove_whole_av1(&mut tx, tx_mid, tx_pt, &mut rx, &mut path, &authority).await;
                115
            } else {
                100
            };
            for sequence in [first, first + 1] {
                let payload = if profile == Profile::Av1 {
                    vec![0x10, 0x30, 0x30]
                } else {
                    vec![0x61, 0, sequence.to_le_bytes()[0]]
                };
                write_direct_fragment(
                    &mut tx,
                    tx_mid,
                    tx_pt,
                    sequence,
                    (sequence * 900, true),
                    None,
                    payload.clone(),
                );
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
                if sequence != first {
                    path.prove_scoped_tcp_cutoff(handoff, Some(FIRST_RESOURCE));
                } else {
                    submit_direct_video(&mut rx, &mut path, handoff);
                    let packet = rx.received.pop().unwrap();
                    assert_eq!(*packet.header.ssrc, rx_ssrc);
                    assert_eq!(packet.payload.as_ref(), payload);
                    assert!(packet.header.marker);
                }
            }
            continue;
        }

        if profile == Profile::Vp9 {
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
            let stats = source.stats().unwrap();
            stats.observe_import_ladder(
                Some(ladder),
                Some(crate::track::ImportWindow::Restricted(200_000)),
            );
            let output = VideoOutput::Rtp(Mid::from(mid.as_str()));
            assert_eq!(
                path.receiver().wan_allowed_targets(output, publication),
                Some(0b001)
            );
            stats.observe_import_ladder(None, None);
        }

        let mut structure = native_structure(temporal);
        let base = structure.templates[0].clone();
        let high = structure.templates[1].clone();
        let mut writer = DependencyDescriptorWriter::new();
        // Warm the real allocator over its measured DD window before accepting a picture.
        let fragments = if temporal { 2 } else { 3 };
        let mut last_sequence: Option<u16> = None;
        let mut descriptors = DependencyDescriptorReader::new();
        let payload = |index: usize, seq: u32, entry: bool| {
            let byte = seq.to_le_bytes()[0];
            if profile == Profile::Av1 {
                match index {
                    0 if !entry => vec![0x50, 0x30, 0x30],
                    1 if !entry => vec![0x90, byte],
                    0 => vec![0x18, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2],
                    1 => vec![0x10, 0x30, 0x10, byte],
                    _ => vec![0x10, 0x34, 0x08, byte],
                }
            } else {
                vec![0x61, 0, byte]
            }
        };
        let final_picture = if temporal || profile == Profile::Av1 {
            25_u32
        } else {
            22
        };
        for picture in 0..=final_picture {
            let refused = picture < 19;
            let split = profile == Profile::Av1 && picture == 19;
            let cutoff = picture == final_picture;
            let incompatible = profile == Profile::Av1 && picture == 22;
            let after_loss =
                temporal && matches!(picture, 20 | 23) || profile == Profile::Av1 && picture == 23;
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
                    .primary_padding(u64::from(first - 1), now.into());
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
                    // Refuse even the protected header for splittable payloads.
                    _ if refused && matches!(profile, Profile::H264 | Profile::Av1) => 28,
                    _ if split => 160,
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
                    attached_structure: (index == 0 && !after_loss && !padded)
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
                    {
                        let mut bytes = payload(index, seq, !after_loss && !padded);
                        if incompatible && index == 0 {
                            // The DD is unchanged, but the sequence switches from Main
                            // to High. A continuation cannot restore the Main decoder.
                            bytes = vec![0x18, 8, 32, 0, 0, 44, 196, 255, 103, 0, 96, 16];
                        }
                        if split && index == 0 {
                            // Split the DD structure carrier, then the unfinished frame OBU.
                            bytes.splice(..1, [0x68, 11]);
                            bytes.extend([0x30, 0x10]);
                            bytes.resize(160, 0x45);
                        } else if split && index == 1 {
                            bytes = vec![0x90; 160];
                        } else if refused && index == 1 {
                            bytes.resize(160, 0x45);
                        }
                        bytes
                    },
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
                if padded && index == 0 {
                    assert!(deadline.is_some(), "a continuation waits for its end");
                    for _ in 0..16 {
                        rx.step(path.receiver(), None);
                        assert!(path.handoff().is_none(), "partial frame reached RTC");
                    }
                }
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
            if after_loss || incompatible {
                for _ in 0..16 {
                    rx.step(path.receiver(), None);
                    assert!(
                        path.handoff().is_none(),
                        "old context crossed a selected output reset"
                    );
                }
                continue;
            }
            let last = if split { 4_u8 } else { 1 };
            for fragment in 0..=last {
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
                if temporal && picture == 22 && fragment == 1 {
                    // The first fragment reached the client, but the final
                    // protected datagram is refused by the writer.
                    path.refuse_udp(handoff);
                    for _ in 0..16 {
                        rx.step(path.receiver(), None);
                    }
                    break;
                }
                submit_direct_video(&mut rx, &mut path, handoff);
                let packet = rx.received.pop().unwrap();
                let expected = match (split, fragment) {
                    (true, 1) => [vec![0x50, 0x30, 0x10], vec![0x45; 71]].concat(),
                    (true, 2) => [vec![0xd0], vec![0x45; 74]].concat(),
                    (true, 3) => [vec![0xd0], vec![0x90; 79]].concat(),
                    (true, 4) => vec![0x90; 81],
                    _ => payload(usize::from(fragment), first + u32::from(fragment), !padded),
                };
                assert_eq!(packet.payload.as_ref(), expected);
                assert_eq!(packet.header.marker, fragment == last);
                if let Some(previous) = last_sequence.replace(packet.header.sequence_number) {
                    assert_eq!(
                        packet.header.sequence_number.wrapping_sub(previous),
                        if temporal && picture == 24 && fragment == 0 {
                            2
                        } else {
                            1
                        },
                        "only a refused protected handoff should appear as client loss"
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
                assert_eq!(dd.end_of_frame, fragment == last);
                if split {
                    assert_eq!(
                        packet.header.sequence_number,
                        u16::MAX.wrapping_add(fragment.into())
                    );
                    assert_eq!(dd.frame_number, u16::MAX);
                    assert_eq!(dd.attached_structure.is_some(), fragment == 0);
                    if fragment != 0 {
                        assert!(dd.active_decode_targets.is_none());
                    }
                }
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
        assert_eq!(pair.received[0].payload.as_ref(), [0x61, 0x00, 100]);
        if profile != Profile::Vp8 {
            continue;
        }
        let backlog = crate::participant::direct_rtp::DELIVERY_BATCH;
        let payload_size = |sequence: u32| if sequence <= 103 { 800 } else { 450 };
        let last = 103 + u8::try_from(backlog).unwrap();
        for sequence in 101..=u32::from(last) {
            tx.clock.monotonic = tx.clock.monotonic.max(pair.clock.monotonic);
            write_direct_fragment(
                &mut tx,
                tx_mid,
                tx_pt,
                sequence,
                (sequence * 900, true),
                None,
                {
                    let mut payload = vec![0xff, 0, sequence.to_le_bytes()[0]];
                    payload.resize(payload_size(sequence), 0x45);
                    payload
                },
            );
            flush_direct_video(&mut tx, &mut path, sequence).await;
            path.drive_fabric();
            if sequence >= 103 {
                continue;
            }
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
        // Generate the NACK for 101, then saturate the primary writer before
        // the upstream repair returns. 103 fits, the rest fill the retry list.
        pair.clock.monotonic = pair.clock.monotonic.max(Instant::now());
        for _ in 0..40 {
            pair.step(path.receiver(), None);
        }
        let now = pair.clock.monotonic;
        for _ in 0..2 {
            assert!(path.receiver().drain_direct_rtp(now).is_some());
        }
        assert_eq!(
            path.receiver()
                .direct_rtp
                .as_ref()
                .unwrap()
                .deferred_outputs()
                .count(),
            backlog
        );
        tx.clock.monotonic = now;
        for _ in 0..16 {
            path.origin.poll_refresh(tx.clock.monotonic);
            let (source, mut sink) = path.origin.with_sink();
            tx.step_with_sink(source, None, &mut sink);
            path.receiver().drain_direct_rtp(tx.clock.monotonic);
        }
        pair.clock.monotonic = tx.clock.monotonic;
        let first = pair.received[0].header.sequence_number;
        for n in std::iter::once(101_u8).chain(103..=last) {
            let handoff = (0..crate::fabric::MAX_AGE.as_millis())
                .find_map(|_| {
                    path.receiver().drain_direct_rtp(pair.clock.monotonic);
                    pair.step(path.receiver(), None);
                    path.handoff()
                })
                .unwrap_or_else(|| panic!("viewer stalled at source position {n}"));
            assert_eq!(handoff.scope.source_position(), Some(u64::from(n)));
            submit_direct_video(&mut pair, &mut path, handoff);
            let received = pair.received.last().unwrap();
            let mut expected = vec![0xff, 0, n];
            expected.resize(payload_size(n.into()), 0x45);
            assert_eq!(received.payload.as_ref(), expected);
            assert_eq!(
                received.header.sequence_number,
                first.wrapping_add(u16::from(n - 100))
            );
        }
        assert_eq!(pair.received.len(), 4 + backlog);
        assert!(
            path.receiver()
                .drain_direct_rtp(pair.clock.monotonic)
                .is_none()
        );
    }
}

async fn prove_whole_av1(
    tx: &mut Pair,
    tx_mid: str0m::media::Mid,
    tx_pt: u8,
    rx: &mut Pair,
    path: &mut crate::socket::bindings::DirectRtpFixture,
    authority: &crate::fabric::Match,
) {
    use pulsebeam_core::media::av1::{Aggregation, Reconstruction};

    let start = [0x58, 8, 0, 0, 0, 44];
    let high = [0x58, 8, 32, 0, 0, 44];
    let end = [0xa0, 6, 196, 255, 103, 0, 96, 2, 0x30, 0x10];
    let high_end = [0xa0, 6, 196, 255, 103, 0, 96, 16, 0x30, 0x10];
    let delta = [0x10, 0x30, 0x30];
    // Firefox can aggregate the sequence header with the first fragment
    // of a large frame. Neither original fits this receiver's protected leg.
    let mut large = vec![
        0x68, 11, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2, 0x30, 0x10,
    ];
    large.resize(1104, 7);
    let tail = vec![0x90; 1102];
    let mut received = 0;
    for (sequence, time, marker, payload, expected) in [
        (100, 1, true, delta.as_slice(), 0),
        (101, 2, false, &start, 0),
        (102, 2, true, &end, 2),
        (103, 3, true, &delta, 3),
        (104, 4, false, &high, 3),
        (105, 4, true, &high_end, 3),
        (106, 5, true, &delta, 3),
        (107, 6, false, &start, 3),
        (108, 6, true, &delta, 3), // missing Z
        (109, 7, false, &start, 3),
        (110, 7, true, &end, 5),
        (112, 9, true, &delta, 5), // a gap may hide a sequence change
        (113, 10, false, &large, 5),
        (114, 10, true, &tail, 10),
    ] {
        tx.clock.monotonic = tx.clock.monotonic.max(rx.clock.monotonic);
        write_direct_fragment(
            tx,
            tx_mid,
            tx_pt,
            sequence,
            (time * 3000, marker),
            None,
            payload.to_vec(),
        );
        flush_direct_video(tx, path, sequence).await;
        path.drive_fabric();
        if sequence == 112 {
            pulsebeam_runtime::time::sleep(crate::fabric::REORDER_WAIT).await;
            path.drive_fabric();
        }
        rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
        path.receiver().drain_direct_rtp(rx.clock.monotonic);
        for _ in 0..8 {
            rx.step(path.receiver(), None);
            if let Some(handoff) = path.handoff() {
                submit_direct_video(rx, path, handoff);
                received += 1;
            }
        }
        assert_eq!(received, expected, "after original {sequence}");
        assert!(authority.is_live());
    }
    assert_eq!(rx.received.len(), received);
    let expected = [&start[..], &end, &delta, &start, &end];
    let first = rx.received[0].header.sequence_number;
    let mut picture = Reconstruction::new(4096);
    for (index, packet) in rx.received.iter().enumerate() {
        assert_eq!(
            packet.header.sequence_number,
            first.wrapping_add(u16::try_from(index).unwrap())
        );
        if let Some(bytes) = expected.get(index) {
            assert_eq!(packet.payload.as_ref(), *bytes);
        } else {
            let header = Aggregation::parse(&packet.payload).unwrap();
            assert_eq!(header.new_sequence, index == expected.len());
            assert_eq!(packet.header.marker, index + 1 == received);
            picture.append_packet(header).unwrap();
        }
    }
    let mut original = Reconstruction::new(4096);
    for payload in [&large, &tail] {
        original
            .append_packet(Aggregation::parse(payload).unwrap())
            .unwrap();
    }
    assert_eq!(picture.finish().unwrap(), original.finish().unwrap());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn direct_h264_stops_only_the_incompatible_receiver_before_the_changed_sps() {
    for changed in [
        vec![0x7c, 0x87, 0x64, 0, 0x1f, 0x8c],    // High, level 3.1
        vec![0x7c, 0x87, 0x42, 0xc0, 0x28, 0x8c], // Constrained Baseline, level 4.0
    ] {
        reject_changed_sps(changed).await;
    }
}

async fn reject_changed_sps(changed: Vec<u8>) {
    let DirectVideo {
        mut tx,
        tx_mid,
        tx_pt,
        mut rx,
        mut path,
        publication,
        ..
    } = direct_whip_video(pulsebeam_core::fabric::Profile::H264);
    path.install();
    path.drive_fabric();
    let authority = path.receiver().settle_direct_installs().next().unwrap();
    assert!(authority.is_live());
    for (sequence, payload) in [
        (
            100,
            vec![
                0x67, 0x42, 0xc0, 0x15, 0x8c, 0x68, 0x14, 0x1f, 0x20, 0x1e, 0x11, 0x08, 0xd4,
            ],
        ),
        (101, vec![0x7c, 0x85, 0x88]),
        (102, vec![0x7c, 0x45, 0x80]),
        (103, changed),
    ] {
        write_direct_fragment(
            &mut tx,
            tx_mid,
            tx_pt,
            sequence,
            (if sequence == 103 { 93000 } else { 90000 }, sequence == 102),
            None,
            payload.clone(),
        );
        flush_direct_video(&mut tx, &mut path, sequence).await;
        path.drive_fabric();
        rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
        path.receiver().drain_direct_rtp(rx.clock.monotonic);
        let handoff = (0..24).find_map(|_| {
            rx.step(path.receiver(), None);
            path.handoff()
        });
        if sequence == 103 {
            assert!(handoff.is_none());
            assert!(!authority.is_live());
            assert!(authority.source().is_live());
            assert!(authority.grant().is_live());
            assert!(!path.receiver().install_direct_rtp(
                authority.source(),
                crate::participant::DirectInput::Link,
                authority.grant().clone()
            ));
            path.receiver().settle_direct_installs().for_each(drop);
            assert!(!path.receiver().has_direct_whep_rtp(publication));
        } else {
            submit_direct_video(&mut rx, &mut path, handoff.unwrap());
            assert_eq!(rx.received.pop().unwrap().payload.as_ref(), payload);
        }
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
            let handoff = (0..16).find_map(|_| {
                rx.step(path.receiver(), None);
                path.handoff()
            });
            if sequence == 102 && !padded {
                assert!(
                    handoff.is_none(),
                    "an unresolved descriptor must not be stripped"
                );
                continue;
            }
            submit_direct_video(
                &mut rx,
                &mut path,
                handoff.expect("verified media delivery"),
            );
            let packet = rx.received.last().unwrap();
            assert_eq!(packet.payload[2], sequence.to_le_bytes()[0]);
            let dd = packet
                .header
                .ext_vals
                .user_values
                .get::<PeerDescriptor>()
                .unwrap();
            reader.read(dd.as_bytes()).unwrap();
        }
        assert_eq!(rx.received.len(), if padded { 2 } else { 1 });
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
            assert!(
                admit(&mut pair, &mut path).is_none(),
                "101 cannot reference the structure withheld from this receiver"
            );
            publish_direct_video(
                &mut tx,
                &mut path,
                tx_mid,
                tx_pt,
                102,
                Some(&[0xc0, 0, 12, 0x80, 0, 0x3b, 0x40, 0][..]),
            )
            .await;
            path.drive_fabric();
            admit(&mut pair, &mut path).expect("102 supplies a verified structure")
        } else {
            head.expect("uncertain late metadata must not block 100")
        };
        if contradict {
            path.revoke_before_udp_submission(admitted);
            continue;
        }
        submit_direct_video(&mut pair, &mut path, admitted);
        assert_eq!(pair.received.len(), 1);
        assert_eq!(pair.received[0].payload.as_ref(), [0x61, 0x00, 100]);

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
            [0x61, 0x00, 102]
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
            selected.map(VideoOffer::Standard),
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
    let payload = |sequence: u32| {
        let byte = sequence.to_le_bytes()[0];
        if profile == Profile::Av1 && sequence == 104 {
            return vec![0x10, 0x30, 0x30, byte];
        }
        if profile == Profile::Av1 {
            return vec![
                0x28, 11, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2, 0x30, 0x10, byte,
            ];
        }
        let header = if profile == Profile::H264 { 0x61 } else { 0xf8 };
        vec![header, 0xff, byte]
    };
    let packet = |sequence: u32, timestamp, marker| {
        FabricPacket::new(
            Header {
                profile,
                marker: marker || profile == Profile::Av1,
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
                .marker(marker || profile == Profile::Av1),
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
        let marker = marker || profile == Profile::Av1;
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
        Some((502, 503, 1))
    );

    // AV1 has an unissued dependent picture. Losing 103 must drop 104
    // before a fresh entry can use the next unissued client number.
    let queued_source = if profile == Profile::Av1 {
        pair.step(fixture.receiver(), None);
        assert_eq!(
            fixture.receiver().transport.fabric_primary_progress(mid),
            Some((502, 503, 0))
        );
        let at = pair.clock.monotonic;
        publish(&previous, 105, origin.wrapping_add(199_000), true, at);
        drive_publication_at(&mut driver, at).await;
        fixture.receiver().drain_direct_rtp(at);
        106
    } else {
        105
    };
    // The old epoch reserves a future timestamp. Revoke the branch after
    // protection and batching, but before the socket sees the datagram.
    pair.stage_receiver_handoff(&mut fixture);
    fixture.queue_receiver_datagrams();
    let queued_at = pair.clock.monotonic;
    publish(
        &previous,
        queued_source,
        origin.wrapping_add(199_000),
        true,
        queued_at,
    );
    drive_publication_at(&mut driver, queued_at).await;
    fixture.receiver().drain_direct_rtp(queued_at);
    assert_eq!(
        fixture.receiver().transport.fabric_primary_progress(mid),
        Some((502, 504, 2))
    );
    drop(previous);
    fixture.install_receiver(publication, replacement.source());
    crate::fabric::turn(&mut driver);
    fixture.submit_receiver(|_| panic!("revoked datagram reached the socket"));
    assert_eq!(
        fixture.receiver().transport.fabric_primary_progress(mid),
        Some((502, 504, 0))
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
    // 503 and 504 reached protection. The queued 505 did not.
    assert_eq!(cut_packet.header.sequence_number, 505);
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
    assert_eq!(probe.header.sequence_number, 506);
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
