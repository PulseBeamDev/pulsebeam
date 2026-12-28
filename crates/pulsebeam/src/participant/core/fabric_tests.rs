#[cfg(feature = "transport-conformance")]
use std::num::NonZeroU32;
use std::{
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU64},
    time::SystemTime,
};

use pulsebeam_agent_core::media::jitter;
use pulsebeam_core::fabric::media_source::{Anchors, Limits};
use pulsebeam_rtc::{AuthenticatedRtp, LocalCandidate};
use str0m::{
    media::MediaTime,
    net::{Protocol, Receive},
    rtp::dependency_descriptor::DependencyDescriptor as PeerDescriptor,
};

use super::*;
use crate::participant::transport::IngressResult;
use pulsebeam_endpoint::client::ingress::ExtensionForm;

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

fn prepare_whip(config: &mut ConnectionConfig) -> pulsebeam_app::owner::Owner {
    let owner = crate::control::controller::AuthorizationLease::fixture(
        config.scope,
        config.participant_id,
    )
    .bind_owner(config.connection_id)
    .unwrap();
    config
        .resources
        .slots
        .name_whip_tracks(config.rtc.sdp.as_ref().unwrap(), &Default::default())
        .unwrap();
    config
        .resources
        .slots
        .prepare_media(SignalingProtocol::Whip, &owner, crate::clock::unix_now())
        .unwrap();
    owner
}

struct Pair {
    _owner: Option<pulsebeam_app::owner::Owner>,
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
    fn deliver(&mut self, bytes: &[u8]) {
        let packet = Receive::new(Protocol::Udp, self.local, self.remote, bytes).unwrap();
        self.peer
            .handle_input(str0m::Input::Receive(self.clock.monotonic.into(), packet))
            .unwrap();
    }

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

pub(super) fn video_sender() -> (impl Sized, ConnectionConfig, Mid, SdpSender) {
    let (peer, config, mid, _, _) = media_pair(
        str0m::media::MediaKind::Video,
        str0m::media::Direction::SendOnly,
        true,
    );
    let codec = config.rtc.sdp.as_ref().unwrap().inbound_media[0].codecs[0];
    (peer, config, mid, SdpSender { primary: 77, codec })
}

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
    BurstRepair(pulsebeam_core::fabric::Profile),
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
    let burst_repair = matches!(video, Some(VideoOffer::BurstRepair(_)));
    let backlogged = matches!(video, Some(VideoOffer::BackloggedVp8));
    let video_profile = video.map(|offer| match offer {
        VideoOffer::Standard(profile) | VideoOffer::BurstRepair(profile) => profile,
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
                        } else if burst_repair {
                            ["transport-cc".into(), "nack pli".into(), "nack".into()].into()
                        } else {
                            ["transport-cc".into(), "nack pli".into()].into()
                        },
                    },
                    repair: burst_repair || profile == Profile::Vp8,
                }],
                extensions: pulsebeam_endpoint::client::rtp::transport_capabilities(
                    &pulsebeam_endpoint::client::rtp::capabilities(),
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
    let signaling =
        native.then(|| pulsebeam_endpoint::client::webrtc::web_resource_config().unwrap());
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
            pulsebeam_endpoint::client::rtp::transport_capabilities(
                &pulsebeam_endpoint::client::rtp::capabilities(),
            )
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
    if !burst_repair
        && matches!(video_profile, Some(Profile::Vp8 | Profile::H264))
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
        resources.slots.web_resource_channel = Some(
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
    let mut config = ConnectionConfig {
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
        _owner: (config.profile == SignalingProtocol::Whip).then(|| prepare_whip(&mut config)),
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
            if owner.client.control_channel().is_some() && self.peer.channel(id).is_some() {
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
        control: &mut crate::control::fixture::NativeControl,
        resource: u64,
        source: Option<&crate::track::Track>,
        rtp: &pulsebeam_proto::state::RtpParameters,
        receive: Option<pulsebeam_proto::state::resource_settings::Receive>,
    ) -> pulsebeam_proto::state::ResourceRequest {
        use pulsebeam_proto::{
            native::{Direction, ExtensionForm, ResourceCarrier, RtpProfile},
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
    control: &mut crate::control::fixture::NativeControl,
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
    control: &mut crate::control::fixture::NativeControl,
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
        pulsebeam_endpoint::client::datagram::emission(data.facts).unwrap()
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
    control: &mut crate::control::fixture::NativeControl,
    track: &crate::track::Track,
    (subscriber, channel): (&mut Pair, str0m::channel::ChannelId),
    (source, encoding): (
        crate::fabric::Source,
        pulsebeam_endpoint::client::ingress::RtpSourceEncoding,
    ),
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
            fixture.publisher().client.profile(),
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
                assert!(fixture.receiver().client.reason().is_none());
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
    subscriber_control: &mut crate::control::fixture::NativeControl,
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
    let mut change = interests.fixture_targets(id, &[target].into());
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
    assert_eq!(interests.withdraw(id).closed.len(), 1);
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
    assert!(fixture.receiver().client.reason().is_none());
    assert!(
        !subscriber
            .data_received
            .iter()
            .any(|message| message.id == subscriber_channel)
    );
}

fn fabric_native_control(config: &mut ConnectionConfig) -> crate::control::fixture::NativeControl {
    use pulsebeam_proto::native::RtpProfile;
    let mut control = fabric_native_control_with_capabilities(config, None);
    control.web_profiles(RtpProfile::sctp_templates(0).unwrap());
    control
}

fn fabric_native_control_with_capabilities(
    config: &mut ConnectionConfig,
    capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
) -> crate::control::fixture::NativeControl {
    use crate::control::fixture::NativeControl;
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
    control: &mut crate::control::fixture::NativeControl,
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
    config.resources.slots.bind_fixture_receiver(publication);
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
    connection.client.set_fixture_expiry(
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(native_data::unix_now()),
    );
    assert!(
        connection
            .prepare_whip_rtp_ingress(publication_id)
            .is_none()
    );
    connection.client.set_fixture_expiry(
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(native_data::unix_now() + 60),
    );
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
        .client
        .slots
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
        .checked_add(crate::fabric::KEYFRAME_DEBOUNCE)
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
                use pulsebeam_endpoint::client::{
                    rtp::transport_capabilities, webrtc::rtp::bootstrap_capabilities,
                };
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
    _owner: pulsebeam_app::owner::Owner,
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
        let (mut stock, session, resources) =
            native_loopback_admission(local.local_addr(), media, None);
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
        let mut config = ConnectionConfig {
            scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-match").unwrap())
                .into(),
            participant_id: entity::ParticipantId::new("native-publisher").unwrap(),
            connection_id: entity::ConnectionId::new(),
            profile: SignalingProtocol::Whip,
            authorization_expiry: crate::entity::fixture_authorization_expiry(),
            rtc: EndpointRtc {
                connection,
                sdp: Some(session),
                native_control: None,
            },
            resources,
        };
        (
            Self {
                _owner: prepare_whip(&mut config),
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
                native_control: None,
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
            receiver.client.slots.bind_fixture_receiver(publication);
        } else {
            let [media] = receiver.client.slots.media_sections() else {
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
    receiver.client.slots.bind_fixture_receiver(publication);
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
    let (mut tx, sender, _, tx_mid, tx_pt, _) = pair_for(Direction::SendOnly);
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
    let profile = path.origin.with_sink().0.client.profile();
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
                let mid = Mid::new("selected").unwrap();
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
    use crate::socket::bindings::{DirectRtpFixture, DirectRtpOrigin};
    use pulsebeam_endpoint::client::native::fixture::audio_receiver_parameters;
    use str0m::media::{Direction, MediaKind};

    let (mut tx, sender, _, tx_mid, tx_pt, _) =
        endpoint_pair(MediaKind::Audio, Direction::SendOnly, true, None);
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
    let capabilities = pulsebeam_endpoint::client::rtp::capabilities();
    pulsebeam_endpoint::client::rtp::admission::initialize(
        &mut config.rtc.connection,
        &capabilities,
    )
    .unwrap();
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
                path.receiver().client.reason().is_none(),
                "{:?}",
                path.receiver().client.reason()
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

struct RankedVideo {
    tx: Pair,
    owner: Connection,
    pt: u8,
    track: crate::track::Track,
    profile: pulsebeam_core::fabric::Profile,
    actor: pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
    spawned: pulsebeam_queue::Receiver<crate::fabric::Driver>,
    inbox: crate::fabric::Subscriber,
    observer: crate::fabric::Match,
    _control: crate::control::fixture::NativeControl,
    lifetime: PublicationLifetime,
}

struct RankedReceiver {
    rx: Pair,
    viewer: Connection,
    rx_mid: Mid,
    peer_mid: str0m::media::Mid,
    rx_pt: u8,
    first: crate::fabric::Match,
}

impl RankedReceiver {
    fn offer_report(&mut self, at: Instant) -> Option<crate::participant::batcher::Handoff> {
        self.rx.clock.monotonic = at;
        self.rx.step(&mut self.viewer, None);
        let report = self.viewer.staged_handoff();
        assert_eq!(report.is_some(), self.viewer.media_clock.is_some());
        let report = report?;
        assert_eq!(report.scope.owner(), self.first.id().into());
        assert!(report.scope.expires().is_none());
        assert!(self.viewer.authorizes(report));
        Some(report)
    }

    fn batch_report(&mut self, udp: &mut crate::participant::batcher::UdpBatch) {
        self.viewer.dispatch_staged_media();
        assert!(udp.fill(&mut self.viewer.take_udp_work()));
    }

    fn reinstall(
        &mut self,
        actor: &mut pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
    ) {
        let source = self.first.source();
        let grant = self.first.grant().clone();
        self.viewer.revoke_direct_rtp(&self.first);
        assert!(!self.first.is_live());
        assert!(
            self.viewer
                .install_direct_rtp(source, DirectInput::Local(None), grant)
        );
        crate::fabric::turn(actor);
        let replacement = self.viewer.settle_direct_installs().next().unwrap();
        assert_ne!(replacement.id(), self.first.id());
        self.first = replacement;
    }

    fn allocate(&mut self, budget: crate::bitrate::Bitrate) {
        let now = self.viewer.transport.clock().max(Instant::now());
        self.viewer
            .downstream
            .video
            .update_allocations(now, budget, |_, _| None);
        self.viewer.drain_direct_rtp(now);
    }
}

impl RankedVideo {
    fn delay_head(&mut self, primary: u32) {
        assert!(self.tx.delay_first.is_none());
        self.tx.delay_first = Some(DelayedHead {
            primary,
            held: None,
            markers: 0,
        });
    }

    fn release_head(&mut self, markers: usize) {
        let delay = self.tx.delay_first.take().unwrap();
        assert_eq!(delay.markers, markers);
        let mut head = delay.held.expect("missing withheld primary");
        head.received_at = self.tx.clock;
        self.owner.transport.enqueue_ingress(head, SocketId::new(0));
        self.tx.step(&mut self.owner, None);
    }

    fn receiver_at(&mut self, receiver_pair: [SocketAddr; 2], repair: bool) -> RankedReceiver {
        use crate::fabric;
        use pulsebeam_core::fabric::Profile;
        use str0m::media::{Direction, MediaKind};
        let profile = self.profile;
        let source = self.observer.source();
        let publication_id = source.publication();
        let ((mut rx, mut config, rx_mid, peer_mid, rx_pt, _), answer) = endpoint_pair_at(
            MediaKind::Video,
            Direction::RecvOnly,
            true,
            None,
            false,
            Some(if repair {
                VideoOffer::BurstRepair(profile)
            } else {
                VideoOffer::Standard(profile)
            }),
            receiver_pair,
        );
        if profile == Profile::Vp8 {
            assert!(answer.contains(&format!("a=rtcp-fb:{rx_pt} ccm fir")));
        }
        config.resources.slots.bind_fixture_receiver(publication_id);
        config.resources.whep_video = Some(Box::new(self.track.clone()));
        let grant = fabric::subscriber::Subscriber::new(config.connection_id, publication_id);
        let mut viewer = Connection::new(config, pulsebeam_runtime::rt::EndpointWake::pair().1).0;
        rx.connect(&mut viewer);
        viewer.fabric = self.owner.fabric.clone();
        assert!(viewer.install_direct_rtp(source, DirectInput::Local(None), grant));
        fabric::turn(&mut self.actor);
        let first = viewer.settle_direct_installs().next().unwrap();

        RankedReceiver {
            rx,
            viewer,
            rx_mid,
            peer_mid,
            rx_pt,
            first,
        }
    }

    fn receiver(&mut self, repair: bool) -> RankedReceiver {
        self.receiver_at(
            [
                "127.0.0.1:6001".parse().unwrap(),
                "127.0.0.1:5001".parse().unwrap(),
            ],
            repair,
        )
    }

    #[cfg(feature = "transport-conformance")]
    async fn receiver_udp(&mut self, repair: bool) -> (RankedReceiver, ScopedTestUdp) {
        let addr = SocketAddr::from(([127, 0, 0, 1], 0));
        let cap = u16::try_from(pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES).unwrap();
        let local = bind_fixture_udp(addr, cap).await;
        let remote = std::net::UdpSocket::bind(addr).unwrap();
        remote.set_nonblocking(true).unwrap();
        let video = self.receiver_at([local.local_addr(), remote.local_addr().unwrap()], repair);
        let primary = *video.viewer.transport.stream_tx_ssrc(video.rx_mid).unwrap();
        let repair = video
            .viewer
            .transport
            .fabric_rtp_answer_fid(video.rx_mid, primary)
            .map(|pair| pair[1]);
        let path = ScopedTestUdp {
            local,
            remote,
            primary,
            repair,
            received_primary: 0,
            primary_bytes: 0,
            peak: 0,
        };

        (video, path)
    }
}

fn ranked_video(row: pulsebeam_core::fabric::Profile) -> RankedVideo {
    ranked_publisher(row, 2, false)
}

fn ranked_publisher(
    row: pulsebeam_core::fabric::Profile,
    highest: u8,
    third_active: bool,
) -> RankedVideo {
    use crate::{fabric, socket::events::EndpointEvent};
    use pulsebeam_core::fabric::Profile;
    use pulsebeam_rtc::{
        RtcpParameters, RtpBinding, RtpCodec, RtpCodecParameters, RtpEncoding, RtpExtensionMapping,
    };
    use str0m::media::{Direction, MediaKind};

    let (profile, name) = match row {
        Profile::H264Independent => (Profile::H264, "h264"),
        Profile::Vp8 => (Profile::Vp8, "vp8"),
        Profile::Vp9 => (Profile::Vp9, "vp9"),
        Profile::Av1Independent => (Profile::Av1, "av1"),
        _ => panic!("not an independent profile"),
    };
    let ((mut tx, mut config, _, _, pt, _), _) = endpoint_pair_at(
        MediaKind::Video,
        Direction::SendOnly,
        true,
        None,
        true,
        Some(VideoOffer::Standard(profile)),
        [
            "127.0.0.1:6000".parse().unwrap(),
            "127.0.0.1:5000".parse().unwrap(),
        ],
    );
    let _control = fabric_native_control(&mut config);
    let mid = str0m::media::Mid::from("ranks");
    // Keep 903 as the starting encoder across layouts. The paused
    // middle rank in the full layout must still occupy its bit.
    let primaries: &[u32] = match highest {
        0 => &[903],
        1 => &[905, 903],
        2 if third_active => &[905, 903, 902],
        2 => &[905, 902, 903],
        _ => unreachable!(),
    };
    let repair_pt = config.rtc.sdp.as_ref().unwrap().inbound_media[0].codecs[0]
        .retransmission_payload_type
        .expect("negotiated RTX");
    let parameters = if profile == Profile::Vp8 {
        RtpCodecParameters {
            name: Some("vp8".into()),
            clock_rate: 90000,
            channels: None,
            fmtp: Default::default(),
            feedback: [
                "transport-cc".into(),
                "nack".into(),
                "nack pli".into(),
                "ccm fir".into(),
            ]
            .into(),
        }
    } else {
        let mut parameters = pulsebeam_endpoint::client::rtp::transport_capabilities(
            &pulsebeam_endpoint::client::rtp::capabilities(),
        )
        .unwrap()
        .codecs
        .into_iter()
        .map(|codec| codec.parameters)
        .find(|params| {
            params
                .name
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(name))
        })
        .unwrap();
        parameters.feedback = ["transport-cc".into(), "nack".into(), "nack pli".into()].into();
        parameters
    };
    let binding = config
        .rtc
        .connection
        .rtp_binding_compiler()
        .unwrap()
        .compile(RtpBinding {
            mid: mid.to_string(),
            kind: pulsebeam_rtc::MediaKind::Video,
            extmap_allow_mixed: Some(true),
            codec: RtpCodec {
                payload_type: pt,
                repair_payload_type: Some(repair_pt),
                parameters,
            },
            rtcp: RtcpParameters {
                cname: "one-input-clock".into(),
                reduced_size: false,
            },
            extensions: [
                (4, pulsebeam_rtc::MID_EXTENSION),
                (3, pulsebeam_rtc::TWCC_EXTENSION),
            ]
            .into_iter()
            .map(|(id, uri)| RtpExtensionMapping {
                id,
                uri: uri.into(),
            })
            .collect(),
            encodings: primaries
                .iter()
                .map(|&primary| RtpEncoding {
                    primary,
                    repair: Some(primary + 100),
                    rid: None,
                    active: primary != 902 || third_active,
                })
                .collect(),
        })
        .unwrap();
    let (mut owner, _) = Connection::new(config, std::task::Waker::noop().clone());
    tx.connect(&mut owner);
    tx.peer.direct_api().declare_media(mid, MediaKind::Video);
    // Lose the startup reports before both senders have a media clock.
    tx.drop_sender_reports = true;
    for (&primary, rid) in primaries.iter().zip(["z", "a", "m"]) {
        tx.peer.direct_api().declare_stream_tx(
            primary.into(),
            Some((primary + 100).into()),
            mid,
            Some(rid.into()),
        );
    }
    let track = owner.committed_picture_fixture(binding, row);
    let publication_id = track.id();
    let mut control = fabric::Control::new();
    let mut spawned = control.capture_publication_actor();
    owner.fabric = Some(control.clone());
    let lifetime = PublicationLifetime(7);
    let mut events = Default::default();
    let mut apply = |owner: &mut Connection, effect, lifetime| {
        let mut sink = PipelineSinkRef::new(&mut events, owner);
        owner.apply(&mut sink, effect, lifetime);
    };
    apply(
        &mut owner,
        ParticipantEffect::TrackPublished { publication_id },
        lifetime,
    );
    apply(
        &mut owner,
        ParticipantEffect::LocalDemand {
            publication_id,
            active: true,
        },
        lifetime,
    );
    let [
        EndpointEvent::LocalFabricRtpSourceReady {
            encoding, source, ..
        },
    ] = events.make_contiguous()
    else {
        panic!("one readiness event for {primaries:?}: {events:?}");
    };
    assert_eq!(*encoding.primary, primaries[0]);
    assert_eq!(source.publication(), publication_id);
    assert!(source.emission().independent_pictures());
    assert!(!source.emission().selects_dd_encoding());
    assert!(!source.emission().supports_wan_rtp());
    let actor = pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
    assert!(spawned.try_recv().is_err());
    let receiver = entity::ConnectionId::new();
    let (sink, inbox) = control.subscriber(receiver, None).unwrap();
    let observer = control
        .try_install(
            source,
            &sink,
            fabric::subscriber::Subscriber::new(receiver, publication_id),
        )
        .unwrap();
    observer.publish_viewer(Some(fabric::target_demand::Viewer::WHOLE));
    RankedVideo {
        tx,
        owner,
        pt,
        track,
        profile,
        actor,
        spawned,
        inbox,
        observer,
        _control,
        lifetime,
    }
}

struct RankedHandoff {
    batch: crate::participant::batcher::UdpBatch,
    expires: Option<std::time::Instant>,
}

fn stage_ranked(
    viewer: &mut Connection,
    rx: &mut Pair,
    id: NonZeroU64,
) -> Result<RankedHandoff, (usize, u64)> {
    rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
    // As in Connection::turn, service picture expiry even while the pacer
    // is blocked. A send wakeup can fall after the picture deadline.
    let mut before = viewer.transport.connection_stats();
    let mut direct = viewer.drain_direct_rtp(rx.clock.monotonic);
    let handoff = (0..=crate::fabric::MAX_AGE.as_millis())
        .find_map(|_| {
            if direct.is_some_and(|due| due <= rx.clock.monotonic) {
                direct = viewer.drain_direct_rtp(rx.clock.monotonic);
            }
            rx.step(viewer, None);
            if let Some(handoff) = viewer.staged_handoff() {
                Some(Ok(handoff))
            } else {
                let after = viewer.transport.connection_stats();
                if after.queued_media_bytes == 0 {
                    return Some(Err((before.queued_media_bytes, before.rtp_bytes_in_flight)));
                }
                before = after;
                None
            }
        })
        .expect("ranked primary neither handed off nor expired")?;
    assert_eq!(handoff.scope.owner(), id.into());
    assert_eq!(handoff.scope.source_position(), None);
    viewer.dispatch_staged_media();
    let mut udp = crate::participant::batcher::UdpBatch::new(1);
    assert!(udp.fill(&mut viewer.take_udp_work()));
    Ok(RankedHandoff {
        batch: udp,
        expires: handoff.scope.expires(),
    })
}

fn submit_ranked(viewer: &mut Connection, rx: &mut Pair, id: NonZeroU64, accept: bool) {
    let RankedHandoff { batch, expires } = stage_ranked(viewer, rx, id).unwrap();
    assert!(expires.is_some(), "expected a bounded picture");
    submit_ranked_batch(viewer, rx, batch, accept, None);
}

fn submit_ranked_batch(
    viewer: &mut Connection,
    rx: &mut Pair,
    mut udp: crate::participant::batcher::UdpBatch,
    accept: bool,
    loss: Option<&mut RtpLoss>,
) {
    assert_eq!(
        udp.submit(|packets| {
            assert_eq!(packets.len(), 1);
            if !accept {
                return 0;
            }
            let packet = &packets[0];
            assert_eq!(packet.destination, rx.remote);
            if !loss.is_some_and(|loss| loss.withhold(rx.clock.monotonic, packet.payload)) {
                rx.deliver(packet.payload);
            }
            packets.len()
        }),
        usize::from(accept)
    );
    assert!(viewer.poll_udp_receipt());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RankedReplay {
    Continuous,
    // Unlike the cold recovery schedules, decode from the first entry
    // through both rank changes, with a burst on the downgrade.
    Playing,
    // Identical admission to the continuous viewer. Only its first
    // protected transport-wide feedback report is lost.
    FeedbackGap,
    Resume,
    Retarget,
    ColdDowngrade,
    Return,
    Shared,
}

impl RankedReplay {
    fn returns(self) -> bool {
        matches!(
            self,
            Self::Playing | Self::ColdDowngrade | Self::Return | Self::Shared
        )
    }
    fn retargets(self) -> bool {
        self == Self::Retarget || self.returns()
    }

    // Publisher repair, delayed alignment or lost feedback can exhaust
    // the cold H.264 budget. A playing receiver has already accumulated
    // feedback on the high stream.
    fn deadline_loss(self, codec: pulsebeam_agent_core::media::units::Codec) -> Option<u16> {
        use pulsebeam_agent_core::media::units::Codec;
        match (self, codec) {
            (Self::Resume | Self::FeedbackGap, Codec::H264) => Some(0),
            (Self::Return | Self::Shared, Codec::H264) => Some(24),
            _ => None,
        }
    }

    fn client_loss(self, codec: pulsebeam_agent_core::media::units::Codec) -> Option<(u16, u16)> {
        use pulsebeam_agent_core::media::units::Codec;
        match self {
            // Lose the head (including configuration), then exercise a burst
            // on the return splice. For the later distinct H.264 IDR,
            // skip configuration and lose two full fragments instead.
            Self::Continuous | Self::Playing | Self::FeedbackGap => Some((24, 0)),
            Self::Shared if codec == Codec::H264 => Some((48, 3)),
            Self::Shared | Self::ColdDowngrade => Some((36, 0)),
            _ => None,
        }
    }
}

macro_rules! protected_sequence {
    ($test:ident, $profile:ident, $codec:ident, $name:literal) => {
        #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
        async fn $test() {
            use pulsebeam_agent_core::media::units::Codec;
            let codec = Codec::$codec;
            #[cfg(feature = "transport-conformance")]
            let reference = std::rc::Rc::new(RankedReference {
                observations: serde_json::from_slice(include_bytes!(concat!(
                    "../../../../pulsebeam-testdata/fixtures/",
                    $name,
                    "-v1/L1T1/observations.json"
                )))
                .unwrap(),
                pixels: std::array::from_fn(|_| std::cell::OnceCell::new()),
            });
            for (highest, replay) in [
                (0, RankedReplay::Continuous),
                (1, RankedReplay::Playing),
                (2, RankedReplay::Continuous),
                (2, RankedReplay::Playing),
                (2, RankedReplay::Resume),
                (2, RankedReplay::Retarget),
                (2, RankedReplay::Return),
                (2, RankedReplay::Shared),
            ]
            .into_iter()
            .chain((codec == Codec::H264).then_some((1, RankedReplay::Resume)))
            .chain((codec == Codec::H264).then_some((2, RankedReplay::ColdDowngrade)))
            {
                check_ranked_sequence(
                    pulsebeam_core::fabric::Profile::$profile,
                    codec,
                    highest,
                    replay,
                    #[cfg(feature = "transport-conformance")]
                    &reference,
                    pulsebeam_testdata::wire_capture::Cursor::new(
                        include_bytes!(concat!(
                            "../../../../pulsebeam-testdata/fixtures/",
                            $name,
                            "-v1/L1T1/wire.bin"
                        )),
                        include_str!(concat!(
                            "../../../../pulsebeam-testdata/fixtures/",
                            $name,
                            "-v1/L1T1/wire.tsv"
                        )),
                    )
                    .unwrap(),
                )
                .await;
            }
        }
    };
}
protected_sequence!(
    protected_ranked_h264_sequence,
    H264Independent,
    H264,
    "h264"
);
protected_sequence!(protected_ranked_vp8_sequence, Vp8, Vp8, "vp8");
protected_sequence!(protected_ranked_vp9_sequence, Vp9, Vp9, "vp9");
protected_sequence!(protected_ranked_av1_sequence, Av1Independent, Av1, "av1");

async fn await_ranked_repair(video: &mut RankedVideo) -> Instant {
    for _ in 0..crate::fabric::MAX_AGE.as_millis() {
        let loss = video.tx.rtp_loss.as_ref().unwrap();
        assert!(loss.repairs <= loss.sequences.len());
        if loss.repairs == loss.sequences.len() && loss.held_repair.is_none() {
            assert_eq!(loss.dropped, loss.repairs);
            // A burst can leave only the marker, sent on the following turn.
            let first = loss.first_ingress.unwrap();
            let elapsed = video.tx.clock.monotonic.duration_since(first);
            assert!(elapsed <= crate::fabric::MAX_AGE);
            eprintln!(
                "publisher {:?} loss={:?} rtx={} udp_bytes={} recovery_turn_us={}",
                video.profile,
                loss.sequences,
                loss.repairs,
                loss.repair_udp_bytes,
                elapsed.as_micros()
            );
            video.tx.rtp_loss = None;
            return first;
        }
        drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
        assert!(video.inbox.try_receive().is_none());
        video.tx.step(&mut video.owner, None);
    }
    panic!("no publisher RTX before picture expiry");
}

fn check_ranked_payload(
    row: pulsebeam_core::fabric::Profile,
    payload: &[u8],
    entry: bool,
    index: u64,
    marker: bool,
) {
    use pulsebeam_core::fabric::Profile;
    match row {
        Profile::Vp9 => {
            // Only P, B and E survive. PictureID, layer indices, SS and Z are input-local.
            let flags =
                (u8::from(!entry) << 6) | (u8::from(index == 0) << 3) | (u8::from(marker) << 2);
            assert_eq!(payload[0], flags);
        }
        Profile::Av1Independent => {
            // The L1T1 sequence header fits one packet on both legs. The frame
            // starts in its own W=1 packet, without a delimiter or internal size.
            if entry && index == 0 {
                assert_eq!(&payload[..2], &[0x18, 0x08]);
                assert_eq!(payload.len(), 13);
                assert!(!marker);
            } else {
                let first = index == u64::from(entry);
                let flags = 0x10 | (u8::from(!first) << 7) | (u8::from(!marker) << 6);
                assert_eq!(payload[0], flags);
                if first {
                    assert_eq!(payload[1], 0x30);
                }
            }
        }
        _ => {}
    }
}

fn check_ranked_publication(
    video: &mut RankedVideo,
    client: &mut RankedReceiver,
    siblings: &mut [RankedPlayback],
    picture: pulsebeam_core::dd::fixed::Picture,
    timestamp: u32,
    start: u64,
) -> u64 {
    use crate::fabric;
    use pulsebeam_core::dd::fixed::Picture;
    let row = client.first.profile();
    let mut recipients = std::iter::once(client)
        .chain(siblings.iter_mut().map(|playback| &mut playback.client))
        .collect::<Vec<_>>();
    // The packet observer is installed first. Its marker may precede the
    // last receiver's copy by several bounded publication turns.
    let rounds = recipients.len().div_ceil(fabric::FANOUT_BATCH);
    for client in &mut recipients {
        client.viewer.transport.advance_clock(Instant::now());
    }
    let mut position = start;
    let mut complete = false;
    for _ in 0..usize::from(fabric::LOCAL_POSITIONS) * rounds {
        fabric::turn(&mut video.actor);
        while !complete && let Some(delivery) = video.inbox.try_receive() {
            let packet = delivery.packet;
            assert_eq!(packet.position, position);
            let header = packet.image.header();
            assert_eq!(header.profile, row);
            assert_eq!(header.timestamp, timestamp, "{row:?} {picture:?}");
            check_ranked_payload(
                row,
                packet.image.payload(),
                picture.distance.is_none(),
                position - start,
                header.marker,
            );
            let dd = packet.image.dependencies().unwrap();
            assert_eq!(
                Picture::decode(dd.count(), header.marker, dd.bytes()),
                Some((picture, position == start))
            );
            position += 1;
            complete = header.marker;
        }
        if complete {
            for _ in 0..rounds {
                fabric::turn(&mut video.actor);
            }
        }
        for client in &mut recipients {
            client.viewer.drain_direct_rtp(Instant::now());
            if !complete {
                assert_eq!(
                    client
                        .viewer
                        .transport
                        .connection_stats()
                        .queued_media_bytes,
                    0
                );
            }
        }
        if complete {
            break;
        }
    }
    assert!(
        complete && (picture.distance.is_some() || position - start > 1),
        "missing {row:?} picture {picture:?}"
    );

    position
}

async fn release_aligned_entry(video: &mut RankedVideo, reports: Instant) {
    drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
    assert!(video.inbox.try_receive().is_none(), "unproven alignment");
    assert!(video.tx.clock.monotonic < reports);
    let at = video.tx.clock.monotonic;
    let held_until = video.owner.poll_pictures(at).expect("pending alignment");
    assert!(reports < held_until && held_until <= at + crate::fabric::MAX_AGE);
    video.tx.drop_sender_reports = false;
    video.tx.clock.monotonic = reports;
    video.tx.step(&mut video.owner, None);
    let now = video.tx.clock.monotonic;
    assert_eq!(video.owner.poll_pictures(now), Some(now));
}

// Each primary has its own source clock, sequence space and reference depacketizer.
struct RankedSource {
    primary: u32,
    offset: u32,
    sequence: u64,
    needs_boundary: bool,
    input: pulsebeam_agent_core::media::units::Depacketizer<u32>,
}

impl RankedSource {
    fn new(
        primary: u32,
        offset: u32,
        sequence: u64,
        codec: pulsebeam_agent_core::media::units::Codec,
    ) -> Self {
        use pulsebeam_agent_core::media::units::{Codec, Depacketizer};
        Self {
            primary,
            offset,
            sequence,
            needs_boundary: codec == Codec::H264,
            input: Depacketizer::new(primary, codec).with_av1_whole_source(),
        }
    }

    fn send(
        &mut self,
        video: &mut RankedVideo,
        now: Instant,
        timestamp: u32,
        packets: &[(
            Duration,
            pulsebeam_testdata::wire_capture::DescriptorRtp<'_>,
        )],
    ) -> pulsebeam_agent_core::media::units::Unit<u32> {
        let (after, head) = &packets[0];
        self.send_payloads(
            video,
            now,
            timestamp,
            packets.iter().map(|(at, packet)| {
                assert_eq!((at, packet.timestamp), (after, head.timestamp));
                (packet.marker, packet.payload)
            }),
        )
    }

    fn send_payloads<'a>(
        &mut self,
        video: &mut RankedVideo,
        now: Instant,
        timestamp: u32,
        packets: impl ExactSizeIterator<Item = (bool, &'a [u8])>,
    ) -> pulsebeam_agent_core::media::units::Unit<u32> {
        use crate::fabric;
        use pulsebeam_agent_core::media::units::{Event, OrderedPacket};
        let local = timestamp.wrapping_add(self.offset);
        let send = |tx: &mut Pair, sequence: u64, timestamp, marker, payload: &[u8]| {
            tx.peer
                .direct_api()
                .stream_tx(&self.primary.into())
                .unwrap()
                .write_rtp(
                    str0m::rtp::RtpWrite::new(
                        video.pt.into(),
                        sequence.into(),
                        timestamp,
                        now.into(),
                        payload.to_vec(),
                    )
                    .marker(marker)
                    .nackable(true),
                );
        };
        if std::mem::take(&mut self.needs_boundary) {
            // Join on the FU-A tail of a preceding picture. The captured
            // STAP-A begins with SPS, not an independently provable AUD.
            send(
                &mut video.tx,
                self.sequence - 1,
                local.wrapping_sub(3000),
                true,
                &[0x5c, 0x41, 0x80],
            );
        }
        let mut event = None;
        let fragmented = packets.len() > 1;
        for (marker, payload) in packets {
            assert!(event.is_none());
            if marker && fragmented {
                // Pause just before the marker to check that nothing escaped early.
                video.tx.step(&mut video.owner, None);
                fabric::turn(&mut video.actor);
                assert!(video.inbox.try_receive().is_none());
            }
            event = self
                .input
                .push(
                    self.primary,
                    OrderedPacket {
                        sequence: self.sequence,
                        timestamp: local,
                        rtp_time: None,
                        arrived_at: now.into_std(),
                        marker,
                        payload,
                        descriptor: None,
                    },
                )
                .unwrap();
            send(&mut video.tx, self.sequence, local, marker, payload);
            self.sequence += 1;
        }
        video.tx.step(&mut video.owner, None);
        let Some(Event::Unit(unit)) = event else {
            panic!("missing source picture on {}: {event:?}", self.primary)
        };
        unit
    }
}

fn capture_index(number: u16) -> u16 {
    match number {
        0..36 => number,
        36..48 => number - 12,
        _ => (number - 48) % 36,
    }
}

// Reframe the L1T1 capture as W=0 with a delimiter and sized OBUs.
// The RTP element length counts only the first fragment, while the internal
// frame size covers the coded bytes in all three packets.
fn sized_av1_head(head: &[u8], middle: &[u8], tail: &[u8]) -> Vec<u8> {
    let leb = |n: usize| {
        assert!((128..16384).contains(&n));
        [
            u8::try_from(n & 127).unwrap() | 128,
            u8::try_from(n >> 7).unwrap(),
        ]
    };

    assert_eq!(&head[..3], &[0x68, 12, 8]);
    assert_eq!((head[14], middle[0], tail[0]), (0x30, 0xd0, 0x90));
    let body = &head[15..];
    let size = body.len() + middle[1..].len() + tail[1..].len();
    let mut input = vec![0x48, 1, 0x10, 13, 0x0a, 11];
    input.extend_from_slice(&head[3..14]);
    input.extend(leb(body.len() + 3));
    input.push(0x32);
    input.extend(leb(size));
    input.extend_from_slice(body);
    input
}

async fn check_ranked_sequence(
    row: pulsebeam_core::fabric::Profile,
    codec: pulsebeam_agent_core::media::units::Codec,
    highest: u8,
    replay: RankedReplay,
    #[cfg(feature = "transport-conformance")] reference: &std::rc::Rc<RankedReference>,
    mut capture: pulsebeam_testdata::wire_capture::Cursor<'_>,
) {
    use pulsebeam_agent_core::media::units::Codec;
    use pulsebeam_core::dd::fixed::Picture;
    use pulsebeam_testdata::wire_capture::{PacketKind, descriptor_rtp};
    let mut video = ranked_publisher(row, highest, replay == RankedReplay::Shared);
    assert_eq!(video.track.layers().len(), usize::from(highest) + 1);
    eprintln!("{row:?} {replay:?} configured_primaries={}", highest + 1);
    // The allocator climbs one available rung at startup. The shared
    // run has all three active; the other three-rank runs pause rank 1.
    let initial = if replay == RankedReplay::Shared {
        1
    } else {
        highest
    };
    let mut playback = RankedPlayback::new(
        &mut video,
        initial,
        replay,
        codec,
        #[cfg(feature = "transport-conformance")]
        reference,
    )
    .await;
    // A sustained replay is opt-in. Keep the short default loss and splice
    // schedules, and count the independent packet observer against capacity.
    let fanout = (replay == RankedReplay::Shared)
        .then(|| std::env::var_os("PULSEBEAM_RANKED_VIEWERS"))
        .flatten()
        .map(|value| {
            let count = value.to_str().unwrap().parse::<usize>().unwrap();
            assert!((2..crate::fabric::MAX_BRANCHES).contains(&count));
            count
        });
    let (viewers, sibling_replay) = match (replay, highest, codec) {
        (RankedReplay::Shared, _, _) => (fanout.unwrap_or(4), RankedReplay::Continuous),
        (RankedReplay::Continuous, 2, Codec::H264) => (2, RankedReplay::FeedbackGap),
        _ => (1, RankedReplay::Continuous),
    };
    let mut siblings = Vec::new();
    for _ in 1..viewers {
        let sibling = RankedPlayback::new(
            &mut video,
            initial,
            sibling_replay,
            codec,
            #[cfg(feature = "transport-conformance")]
            reference,
        )
        .await;
        assert_ne!(sibling.client.first.id(), playback.client.first.id());
        assert_eq!(
            sibling.client.first.source().publication(),
            playback.client.first.source().publication()
        );
        siblings.push(sibling);
    }
    // After the return, split steady viewers across the ladder. The
    // interrupted viewer stays on rank 1 even at the smallest fanout.
    let cohort = |index: usize| {
        if replay == RankedReplay::Shared {
            [0u8, 2, 1][index % 3]
        } else {
            initial
        }
    };
    // The second entry is 800 ms into the capture. Alignment and
    // paced handoffs consume the same 120 ms budget.
    let reports = video.tx.clock.monotonic + Duration::from_secs(1);
    let origin = if replay.retargets() {
        video.tx.step(&mut video.owner, None);
        let wait_ms = if replay.returns() { 20 } else { 8 };
        reports - Duration::from_millis(800 + wait_ms)
    } else {
        video.tx.clock.monotonic
    };
    // Even the shortest entry has three packets. In the shared schedule
    // lose its head across rollover while the other viewer takes rank 0.
    let missing: &[u16] = if replay == RankedReplay::Shared {
        &[u16::MAX, 0]
    } else {
        &[0]
    };
    // H.264 needs a separate cold recovery run: waiting for two markers
    // leaves too little of the original deadline for its first paced IDR.
    let delayed = highest == 1 && (codec != Codec::H264 || replay == RankedReplay::Resume);
    let repair_frame = match replay {
        RankedReplay::Resume if delayed => 24,
        RankedReplay::Continuous | RankedReplay::Shared => 24,
        RankedReplay::Playing => 36,
        _ => 0,
    };
    let mut packets = std::iter::from_fn(|| capture.next_due(Duration::MAX))
        .filter(|record| record.kind == PacketKind::Rtp)
        .map(|record| (record.send_after, descriptor_rtp(record.bytes).unwrap()))
        .collect::<Vec<_>>();
    let starts_with_aud = codec == Codec::H264 && (highest == 0 || delayed);
    let delimited;
    if starts_with_aud {
        // Start without any preceding media. Prepend a complete I-only AUD
        // to the capture's SPS/PPS STAP-A, leaving the slices unchanged.
        let first = &mut packets[0].1;
        let (&header, parameters) = first.payload.split_first().unwrap();
        assert_eq!(header, 0x78);
        delimited = [&[header, 0, 2, 9, 0x10][..], parameters].concat();
        first.payload = &delimited;
    }
    let mut sized_entries = [Vec::new(), Vec::new()];
    if codec == Codec::Av1 && highest == 1 {
        let mut entries = packets
            .split_inclusive_mut(|(_, p)| p.marker)
            .filter(|frame| frame[0].1.payload[0] & 8 != 0);
        for input in &mut sized_entries {
            let [(_, head), (_, middle), (_, tail)] = entries.next().unwrap() else {
                panic!("expected three captured AV1 entry fragments");
            };
            *input = sized_av1_head(head.payload, middle.payload, tail.payload);
            head.payload = input;
        }
        assert!(entries.next().is_none());
    }
    let mut layered = Vec::new();
    if codec == Codec::Vp9 && highest == 1 {
        // The returning primary resumes at capture frame 24. Wrap both
        // publisher indices there, preserving the captured SS and frame bytes.
        let wrap = capture_index(repair_frame);
        for (number, frame) in (0u16..).zip(packets.split_inclusive(|(_, p)| p.marker)) {
            let [hi, lo] = (number.wrapping_sub(wrap) | 0x8000).to_be_bytes();
            for (_, packet) in frame {
                let (&[flags, old_hi, _], rest) = packet.payload.split_first_chunk().unwrap();
                assert_eq!(flags & 0xb0, 0x80); // I, no L or F
                assert_ne!(old_hi & 0x80, 0);
                layered.push([&[flags | 0x20, hi, lo, 0, lo][..], rest].concat());
            }
        }
        for ((_, packet), payload) in packets.iter_mut().zip(&layered) {
            packet.payload = payload;
        }
    }
    let partitioned;
    if codec == Codec::Vp8 && highest == 1 {
        use pulsebeam_core::media::{PacketBudget, vp8};
        // The first L1T1 keyframe has one coefficient partition. Vary only
        // its packetization; retain the capture's loss schedule and pixel oracle.
        let first = packets
            .split_inclusive_mut(|(_, p)| p.marker)
            .next()
            .unwrap();
        let data: Vec<_> = first
            .iter()
            .flat_map(|(_, p)| {
                let (descriptor, body) = vp8::Descriptor::parse(p.payload).unwrap();
                assert_eq!(descriptor.partition_id, 0);
                body.iter().copied()
            })
            .collect();
        assert_eq!(&data[..3], &[0x30, 0x84, 0x01]);
        let (control, coefficients) = data.split_at(10 + (0x018430 >> 5));
        let parts = [control, coefficients];
        partitioned = vp8::packetize(PacketBudget::new(1101).unwrap(), 0, 0, &parts)
            .unwrap()
            .collect::<Vec<_>>();
        assert_eq!(partitioned.len(), first.len());
        assert_eq!(partitioned[3].payload[0], 0x11);
        for ((_, packet), replacement) in first.iter_mut().zip(&partitioned) {
            assert_eq!(packet.marker, replacement.marker);
            packet.payload = &replacement.payload;
        }
    }
    let frames = packets
        .split_inclusive(|(_, p)| p.marker)
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 36);
    // When the high encoder pauses for the downgrade, the return at
    // picture 36 is its next picture after 23.
    let preceding = frames[..usize::from(capture_index(repair_frame))]
        .iter()
        .map(|p| p.len() as u64)
        .sum::<u64>();
    let first_sequence = u64::from(u16::MAX) - preceding;
    let mut high = RankedSource::new(903, 0, first_sequence, codec);
    if starts_with_aud {
        high.needs_boundary = false;
    }
    // Rank 0 starts at RTP 90000 while the publication is at 51520.
    let mut low = RankedSource::new(905, 38_480, 500, codec);
    // Keep the same report wait and cold congestion window as Return.
    // The low encoder changes SPS and dimensions. Negotiate RTX for the return.
    if replay == RankedReplay::ColdDowngrade {
        use pulsebeam_testdata::{QualityVideoLayer, QualityVideoSource, quality_corpus_video};
        let corpus = quality_corpus_video(QualityVideoSource::Zero, QualityVideoLayer::P180);
        #[cfg(feature = "transport-conformance")]
        {
            playback.low_pixels = corpus.decode_reference().unwrap();
        }
        playback.low_corpus = Some(corpus);
    }
    let mut third = RankedSource::new(902, 38_480, 900, codec);
    let mut slot = initial;
    let mut position = 0;
    let mut ordinal = 0;
    let mut previous = [None; 3];
    let mut next = |slot: u8, entry: bool| {
        let last = previous[usize::from(slot)].replace(ordinal);
        let picture = Picture {
            slot,
            number: ordinal,
            distance: (!entry).then(|| ordinal - last.expect("prior picture")),
        };
        ordinal += 1;
        picture
    };
    // The returning viewer encounters the same IDR 400 ms after the
    // downgrade. After a partial H.264 switch it needs another idr_pic_id.
    let end: u16 = if let Some(count) = fanout {
        eprintln!("SUSTAINED {row:?} viewers={count} fps=30 seconds=60");
        1800
    } else if !replay.returns() {
        36
    } else if replay.deadline_loss(codec) == Some(24) {
        60
    } else {
        48
    };
    // Reorder the first protected primary behind two markers, including
    // the only positive start evidence for a cold H.264 picture.
    if delayed {
        video.delay_head(high.primary);
    }
    let mut cold = None;
    for number in 0..end {
        let source = capture_index(number);
        let shift = u32::from(number - source) * 3000;
        let packets = frames[usize::from(source)];
        let (after, head) = &packets[0];
        let now = origin + *after + Duration::from_millis(u64::from(shift / 90));
        video.tx.clock.monotonic = video.tx.clock.monotonic.max(now);
        let timestamp = head.timestamp.wrapping_add(shift);
        if replay == RankedReplay::Shared && number == 0 {
            // The first AU commits on the marker turn, one millisecond
            // after the fragmented head. No publisher SR is needed.
            assert!(packets.len() > 1);
            let at = video.tx.clock.monotonic + Duration::from_millis(1);
            video.owner.media_clock = Some(ranked_clock(at));
            for viewer in std::iter::once(&mut playback).chain(&mut siblings) {
                viewer.client.viewer.media_clock = Some(ranked_clock(at));
                viewer.report_epoch = Some(at);
            }
        }
        let switch = replay.retargets() && number == 24;
        if switch || number == 36 {
            slot = if switch { 0 } else { initial };
            let budget = if switch {
                crate::bitrate::Bitrate::from(250_000u64)
            } else {
                crate::bitrate::Bitrate::mbps(5)
            };
            playback.client.allocate(budget);
            if switch {
                assert_eq!(playback.client.first.picture_demand(), 1);
            } else {
                assert_ne!(playback.client.first.picture_demand() & (1 << initial), 0);
            }
        }
        if replay == RankedReplay::Shared && number >= 37 {
            if matches!(number, 37 | 40) {
                for (index, viewer) in siblings.iter_mut().enumerate() {
                    match (number, cohort(index)) {
                        (37, 0) => {
                            viewer
                                .client
                                .allocate(crate::bitrate::Bitrate::from(250_000u64));
                            assert_eq!(viewer.client.first.picture_demand(), 1);
                        }
                        (40, 2) => {
                            viewer.client.allocate(crate::bitrate::Bitrate::mbps(5));
                            assert_eq!(viewer.client.first.picture_demand(), 0b110);
                        }
                        _ => {}
                    }
                }
            }
            // Stagger the two alternative GOPs. Their entries arrive before
            // the middle rank at the same sample, except the damaged one.
            for (rank, start, sender) in [(0, 37, &mut low), (2, 42, &mut third)] {
                let Some(age) = number.checked_sub(start) else {
                    continue;
                };
                let sample = age % 36;
                let arrival = video.tx.clock.monotonic;
                let unit = sender.send(&mut video, now, timestamp, frames[usize::from(sample)]);
                pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
                position = check_ranked_publication(
                    &mut video,
                    &mut playback.client,
                    &mut siblings,
                    next(rank, matches!(sample, 0 | 24)),
                    timestamp,
                    position,
                );
                for (index, viewer) in siblings.iter_mut().enumerate() {
                    if cohort(index) == rank {
                        pulsebeam_runtime::task::yield_now().await;
                        assert_eq!(viewer.client.first.picture_demand(), 1 << rank);
                        viewer.receive(number, sample, now, arrival, &unit);
                    }
                }
            }
            if number == 40 {
                video.delay_head(third.primary);
                third.send(&mut video, now, timestamp, frames[24]);
                drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
                assert!(video.inbox.try_receive().is_none());
            }
        }
        if number == repair_frame {
            video.tx.rtp_loss = Some(RtpLoss::new(903, 1003, missing));
        }
        let mut first_ingress = video.tx.clock.monotonic;
        let sender = if slot == initial { &mut high } else { &mut low };
        let expected = if slot == 0
            && let Some(corpus) = &playback.low_corpus
        {
            let frame = corpus.frame(usize::from(number - 24)).unwrap();
            let chunks = pulsebeam_core::h264::Packetizer::new(1100).packetize(frame.encoded);
            sender.send_payloads(
                &mut video,
                now,
                timestamp,
                chunks
                    .iter()
                    .map(|chunk| (chunk.end_of_frame, chunk.payload.as_slice())),
            )
        } else {
            sender.send(&mut video, now, timestamp, packets)
        };
        if delayed && number == 0 {
            cold = Some((now, first_ingress, timestamp, expected));
            continue;
        }
        if let Some((start, ingress, first_timestamp, entry)) = cold.take() {
            drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
            assert!(video.inbox.try_receive().is_none());
            video.release_head(2);
            pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
            position = check_ranked_publication(
                &mut video,
                &mut playback.client,
                &mut [],
                next(slot, true),
                first_timestamp,
                position,
            );
            playback.receive(0, 0, start, ingress, &entry);
            // The late primary releases one AU in the transport callback.
            // The normal endpoint turn must drain its successor without input.
            let at = video.owner.transport.clock();
            assert_eq!(video.owner.poll_pictures(at), Some(at));
        }
        if slot == initial && number == repair_frame {
            first_ingress = await_ranked_repair(&mut video).await;
        }
        // The whole observer also demands rank 2. At the downgrade two
        // entries await the same report turn while rank 1 stays in use.
        if !siblings.is_empty() && switch {
            third.send(&mut video, now, timestamp, packets);
        }
        if switch {
            release_aligned_entry(&mut video, reports).await;
        }
        let entry = matches!(source, 0 | 24);
        pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
        position = check_ranked_publication(
            &mut video,
            &mut playback.client,
            if slot == initial {
                &mut siblings
            } else {
                &mut []
            },
            next(slot, entry),
            timestamp,
            position,
        );
        if sibling_replay == RankedReplay::FeedbackGap && number == 0 {
            let admission = |receiver: &RankedReceiver| {
                let stats = receiver.viewer.transport.connection_stats();
                assert_eq!(stats.transmitted_rtp_bytes, 0);
                assert_eq!(stats.rtp_bytes_in_flight, 0);
                assert!(stats.queued_media_bytes > 0);
                (
                    stats.queued_media_bytes,
                    stats.pacing_bitrate,
                    receiver.viewer.transport.clock(),
                )
            };
            let (queued, rate, at) = admission(&playback.client);
            let [other] = siblings.as_slice() else {
                unreachable!()
            };
            assert_eq!(admission(&other.client), (queued, rate, at));
            let remaining = (first_ingress + crate::fabric::MAX_AGE).duration_since(at);
            eprintln!(
                "EXERCISED paired H264 admission queued_bytes={queued} pacing_bps={rate} remaining_us={}",
                remaining.as_micros()
            );
        }
        playback.receive(number, source, now, first_ingress, &expected);
        if matches!(replay, RankedReplay::Playing | RankedReplay::ColdDowngrade)
            && entry
            && number >= playback.resume_at
        {
            assert_eq!(playback.client.first.picture_demand(), 1 << slot);
        }
        if siblings.is_empty() {
            continue;
        }
        let (sample, arrival, unit) = if slot == initial {
            (source, first_ingress, expected)
        } else {
            // Two normalized H264 entries exceed the shared ingress
            // credits. Reacquire at a distinct IDR on the next sample;
            // neither N nor the frame ordinal may include the refusal.
            let third_start = if codec == Codec::H264 { 25 } else { 24 };
            if number >= third_start {
                if !switch {
                    let sample = if codec == Codec::H264 {
                        number - third_start
                    } else {
                        number
                    };
                    third.send(&mut video, now, timestamp, frames[usize::from(sample)]);
                    pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
                }
                position = check_ranked_publication(
                    &mut video,
                    &mut playback.client,
                    &mut siblings,
                    next(2, number == third_start),
                    timestamp,
                    position,
                );
            }
            // Keep the high encoder running for the sibling. Publish a
            // different captured GOP at the same sample as the low slot.
            let high_source = number - 24;
            let mut arrival = video.tx.clock.monotonic;
            let high_unit = high.send(&mut video, now, timestamp, frames[usize::from(high_source)]);
            assert!(high_unit.data != expected.data, "rank payloads must differ");
            if number == repair_frame {
                arrival = await_ranked_repair(&mut video).await;
            }
            pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
            let (first, rest) = siblings.split_first_mut().unwrap();
            position = check_ranked_publication(
                &mut video,
                &mut first.client,
                rest,
                next(initial, entry),
                timestamp,
                position,
            );
            (high_source, arrival, high_unit)
        };
        for (index, sibling) in siblings.iter_mut().enumerate() {
            let demand = match cohort(index) {
                0 if number >= 37 => continue,
                2 if number >= 42 => continue,
                2 if number >= 40 => 0b110,
                _ => 1 << initial,
            };
            // Each endpoint normally gets a separate poll budget. A single
            // test task can exhaust it even on already-submitted UDP receipts.
            pulsebeam_runtime::task::yield_now().await;
            assert_eq!(sibling.client.first.picture_demand(), demand);
            sibling.receive(number, sample, now, arrival, &unit);
        }
        if number == 40 {
            // Completing the desired entry cannot revise a sample which
            // the bridging rank has already delivered.
            video.release_head(1);
            pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
            position = check_ranked_publication(
                &mut video,
                &mut playback.client,
                &mut siblings,
                next(2, true),
                timestamp,
                position,
            );
            for (index, viewer) in siblings.iter().enumerate() {
                if cohort(index) == 2 {
                    assert_eq!(viewer.client.first.picture_demand(), 0b110);
                    let stats = viewer.client.viewer.transport.connection_stats();
                    assert_eq!(stats.queued_media_bytes, 0);
                }
            }
        }
    }
    let first_complete = match replay {
        RankedReplay::Continuous | RankedReplay::Playing => 0,
        RankedReplay::Return | RankedReplay::Shared if codec == Codec::H264 => 48,
        _ => 24,
    };
    assert_eq!(playback.resume_at, first_complete);
    if fanout.is_some() {
        eprintln!("SUSTAINED {row:?} pictures={ordinal} originals={position}");
    }
    assert!(video.tx.rtp_loss.is_none());
    playback.finish(end, slot, video.tx.refresh.len());
    for (index, sibling) in siblings.into_iter().enumerate() {
        let resumed = sibling_replay == RankedReplay::FeedbackGap;
        assert_eq!(sibling.resume_at, if resumed { 24 } else { 0 });
        sibling.finish(end, cohort(index), video.tx.refresh.len());
    }
}

#[cfg(feature = "transport-conformance")]
struct RankedReference {
    observations: serde_json::Value,
    pixels: [std::cell::OnceCell<Box<[u8]>>; 36],
}

const RANKED_UNIX_SECONDS: u64 = 1_750_000_000;

fn ranked_clock(at: Instant) -> crate::clock::reference::MediaClock {
    let tai = i64::try_from(RANKED_UNIX_SECONDS + 37).unwrap() * 1_000_000_000;
    let global = pulsebeam_clock::time::GlobalInstant::from_tai_1970_nanos(tai).unwrap();
    crate::clock::reference::MediaClock::fixture(at, global)
}

fn check_ranked_report(origin: u32, wall: SystemTime, rtp: u64) -> Duration {
    let elapsed = wall
        .duration_since(SystemTime::UNIX_EPOCH + Duration::from_secs(RANKED_UNIX_SECONDS))
        .unwrap();
    let ticks = u32::try_from(elapsed.as_nanos() * 90_000 / 1_000_000_000).unwrap();
    let actual = u32::try_from(rtp).unwrap().wrapping_sub(origin);
    assert!(actual.abs_diff(ticks) <= 1, "{actual} vs {ticks}");
    elapsed
}

struct RankedPlayback {
    client: RankedReceiver,
    replay: RankedReplay,
    jitter: jitter::Buffer<u8, str0m::rtp::RtpPacket, std::time::Instant>,
    origin: Option<(u64, u32)>,
    ordered: usize,
    report_epoch: Option<Instant>,
    pending_report: Option<(u32, Duration)>,
    reports: usize,
    #[cfg(feature = "transport-conformance")]
    report_bytes: usize,
    output: pulsebeam_agent_core::media::units::Depacketizer<u8>,
    recovery: pulsebeam_agent_core::media::units::VideoRecovery<u8>,
    described: bool,
    dd_origin: Option<u16>,
    completed: u16,
    partial: Option<std::ops::Range<usize>>,
    resume_at: u16,
    #[cfg(feature = "transport-conformance")]
    path: ScopedTestUdp,
    #[cfg(feature = "transport-conformance")]
    decoder: pulsebeam_rtc_simulation::OwnedVideoDecoder,
    #[cfg(feature = "transport-conformance")]
    reference: std::rc::Rc<RankedReference>,
    low_corpus: Option<pulsebeam_testdata::QualityCorpusVideo>,
    #[cfg(feature = "transport-conformance")]
    low_pixels: Vec<u8>,
    #[cfg(feature = "transport-conformance")]
    last_delivery: Option<Instant>,
    #[cfg(feature = "transport-conformance")]
    max_gap: Duration,
    #[cfg(feature = "transport-conformance")]
    peak_queue: usize,
}

impl RankedPlayback {
    async fn new(
        publisher: &mut RankedVideo,
        initial: u8,
        replay: RankedReplay,
        codec: pulsebeam_agent_core::media::units::Codec,
        #[cfg(feature = "transport-conformance")] reference: &std::rc::Rc<RankedReference>,
    ) -> Self {
        use pulsebeam_agent_core::media::units::{Depacketizer, VideoRecovery};
        use pulsebeam_core::dd::URIS;
        let repair = replay.client_loss(codec).is_some();
        #[cfg(feature = "transport-conformance")]
        let (mut video, path) = publisher.receiver_udp(repair).await;
        #[cfg(not(feature = "transport-conformance"))]
        let mut video = publisher.receiver(repair);
        video.allocate(crate::bitrate::Bitrate::mbps(5));
        assert_eq!(video.first.picture_demand(), 1 << initial);

        let primary = video.viewer.transport.stream_tx_ssrc(video.rx_mid).unwrap();
        let described = URIS.into_iter().any(|uri| {
            video
                .viewer
                .transport
                .fabric_rtp_extension_id(video.rx_mid, primary.into(), uri)
                .is_some()
        });
        let mut output = Depacketizer::new(1u8, codec);
        let recovery = VideoRecovery::new(1u8);
        #[cfg(feature = "transport-conformance")]
        let decoder = {
            use pulsebeam_agent_core::media::units::Codec;
            use pulsebeam_rtc_simulation::{
                Environment, VideoCodecFormat, VideoDecoderFactoryHandle,
            };
            let env = Environment::builder().build().unwrap();
            let factory = VideoDecoderFactoryHandle::builtin().unwrap();
            let format = VideoCodecFormat::new(match codec {
                Codec::H264 => "H264",
                Codec::Vp8 => "VP8",
                Codec::Vp9 => "VP9",
                Codec::Av1 => "AV1",
                Codec::Opus => unreachable!(),
            });
            factory.create_decoder(&env, &format).unwrap()
        };
        if !described {
            output = output.with_av1_whole_source();
        }

        Self {
            client: video,
            replay,
            jitter: jitter::Buffer::new(1, jitter::Limits::default()),
            origin: None,
            ordered: 0,
            report_epoch: None,
            pending_report: None,
            reports: 0,
            #[cfg(feature = "transport-conformance")]
            report_bytes: 0,
            output,
            recovery,
            described,
            dd_origin: None,
            completed: 0,
            partial: None,
            resume_at: 0,
            #[cfg(feature = "transport-conformance")]
            path,
            #[cfg(feature = "transport-conformance")]
            decoder,
            #[cfg(feature = "transport-conformance")]
            reference: reference.clone(),
            low_corpus: None,
            #[cfg(feature = "transport-conformance")]
            low_pixels: Vec::new(),
            #[cfg(feature = "transport-conformance")]
            last_delivery: None,
            #[cfg(feature = "transport-conformance")]
            max_gap: Duration::ZERO,
            #[cfg(feature = "transport-conformance")]
            peak_queue: 0,
        }
    }

    fn next_packet(
        &mut self,
        deadline: Instant,
        mut loss: Option<&mut RtpLoss>,
    ) -> Result<str0m::rtp::RtpPacket, (usize, u64)> {
        let video = &mut self.client;
        let rx = &mut video.rx;
        loop {
            if let Some(event) = self.jitter.poll(rx.clock.monotonic.into_std()).unwrap() {
                let jitter::Output::Packet { input, .. } = event else {
                    panic!("client jitter deadline elapsed");
                };
                return Ok(input.packet);
            }
            if let Some(packet) = loss.as_deref_mut().and_then(RtpLoss::release_repair) {
                // The later repair and at least one surviving primary must
                // still be blocked behind the withheld repair.
                let buffered = self.jitter.usage();
                assert!(buffered.packets >= 2);
                eprintln!(
                    "blocked {:?} {:?} jitter_packets={} jitter_bytes={}",
                    video.first.profile(),
                    self.replay,
                    buffered.packets,
                    buffered.bytes
                );
                rx.clock.monotonic += Duration::from_millis(1);
                rx.deliver(&packet);
            } else {
                let RankedHandoff { batch, expires } =
                    match stage_ranked(&mut video.viewer, rx, video.first.id()) {
                        // The marked primary can arrive before the receiver NACK.
                        Err((0, _))
                            if loss
                                .as_ref()
                                .is_some_and(|burst| burst.dropped > burst.repairs)
                                && rx.clock.monotonic < deadline =>
                        {
                            continue;
                        }
                        result => result?,
                    };
                if let Some(expires) = expires {
                    assert_eq!(expires, deadline.into_std());
                } else {
                    // A scoped sender report has no AU expiry. Its packet
                    // count includes sent primaries still blocked in jitter.
                    let (last, _, _) = video
                        .viewer
                        .transport
                        .fabric_primary_progress(video.rx_mid)
                        .unwrap();
                    let count = u32::try_from(last - self.origin.unwrap().0 + 1).unwrap();
                    let at = video
                        .viewer
                        .transport
                        .clock()
                        .duration_since(self.report_epoch.unwrap());
                    assert!(self.pending_report.replace((count, at)).is_none());
                }
                #[cfg(not(feature = "transport-conformance"))]
                submit_ranked_batch(&mut video.viewer, rx, batch, true, loss.as_deref_mut());
                #[cfg(feature = "transport-conformance")]
                {
                    let mut batch = batch;
                    assert_eq!(batch.flush_checked(&mut self.path.local), 1);
                    assert!(video.viewer.poll_udp_receipt());
                    let count = self.path.receive(|bytes| {
                        assert_eq!(fixture_srtcp(bytes), expires.is_none());
                        if fixture_srtcp(bytes) {
                            self.report_bytes += bytes.len();
                        }
                        if !loss
                            .as_deref_mut()
                            .is_some_and(|loss| loss.withhold(rx.clock.monotonic, bytes))
                        {
                            rx.deliver(bytes);
                        }
                    });
                    assert_eq!(count, 1);
                }
            }
            if self.replay == RankedReplay::FeedbackGap && self.ordered == 0 {
                let mut lost = 0;
                rx.peer_datagrams(|batch| {
                    // SRTCP leaves the RTPFB header and its FMT visible.
                    if fixture_srtcp(&batch.buf)
                        && matches!(batch.buf.as_slice(), [first, 205, ..] if first & 0x1f == 15)
                    {
                        lost += 1;
                    } else {
                        video
                            .viewer
                            .transport
                            .enqueue_ingress(batch, SocketId::new(0));
                    }
                });
                assert_eq!(lost, 1, "expected one initial TWCC report");
            } else {
                rx.enqueue_peer(&mut video.viewer);
            }
            for packet in rx.received.drain(..) {
                let input = jitter::Input {
                    source: 1,
                    sequence: *packet.seq_no,
                    timestamp: packet.header.timestamp,
                    arrived_at: packet.timestamp,
                    retained_bytes: std::num::NonZeroUsize::new(
                        packet.header.header_len + packet.payload.len(),
                    )
                    .unwrap(),
                    packet,
                };
                match self.jitter.push(rx.clock.monotonic.into_std(), input) {
                    jitter::Push::Queued => {}
                    jitter::Push::Rejected { reason, .. } => {
                        panic!("client rejected RTP: {reason:?}")
                    }
                    jitter::Push::Evicted(_) => panic!("client jitter capacity exceeded"),
                }
            }
        }
    }

    fn receive(
        &mut self,
        number: u16,
        source: u16,
        now: Instant,
        first_ingress: Instant,
        expected: &pulsebeam_agent_core::media::units::Unit<u32>,
    ) {
        use crate::fabric;
        use pulsebeam_agent_core::media::units::{
            Access, Cause, Dependency, Event, OrderedPacket, Recovery,
        };
        assert!(first_ingress >= now);
        let entry = matches!(source, 0 | 24);
        assert_eq!(
            expected.access,
            if entry {
                Access::IndependentVideo
            } else {
                Access::DependentVideo
            }
        );
        let video = &mut self.client;
        let row = video.first.profile();
        let replay = self.replay;
        let codec = expected.codec;
        let primary = video.viewer.transport.stream_tx_ssrc(video.rx_mid).unwrap();
        // Fabric ordinals count both ranks. The client only depends on
        // the previous issued picture, even while both encoders run.
        let distance = (!entry).then_some(1u16);
        if number < self.resume_at {
            // A report can still be due after a partial handoff.
            assert!(matches!(
                self.next_packet(first_ingress + fabric::MAX_AGE, None),
                Err((0, _))
            ));
            return;
        }
        #[cfg(feature = "transport-conformance")]
        {
            self.peak_queue = self
                .peak_queue
                .max(video.viewer.transport.connection_stats().queued_media_bytes);
        }
        let start = self.ordered;
        let mut marked = false;
        let deadline = first_ingress + fabric::MAX_AGE;
        let mut loss = replay
            .client_loss(codec)
            .filter(|(at, _)| *at == number)
            .map(|(_, offset)| {
                let [ssrc, repair] = video
                    .viewer
                    .transport
                    .fabric_rtp_answer_fid(video.rx_mid, *primary)
                    .expect("negotiated ranked RTX");
                let next = str0m::rtp::SeqNo::from(self.output.next_position().unwrap());
                let first = next.as_u16().wrapping_add(offset);
                RtpLoss::new(ssrc, repair, &[first, first.wrapping_add(1)])
            });
        for _ in 0..64 {
            let index = self.ordered;
            let next = self.next_packet(deadline, loss.as_mut());
            let video = &mut self.client;
            let packet = match next {
                Ok(packet) => packet,
                Err((queued, flight)) => {
                    assert!(
                        replay.deadline_loss(codec) == Some(number),
                        "{codec:?} {replay:?} {number}: sent {} with {queued} queued, {flight} in flight at {} us",
                        index - start,
                        video
                            .viewer
                            .transport
                            .clock()
                            .duration_since(first_ingress)
                            .as_micros()
                    );
                    assert!(index > start + 1);
                    let expired = video.viewer.transport.clock();
                    assert_eq!(deadline, expired);
                    assert!(queued > 0 && flight > 0);
                    eprintln!(
                        "EXERCISED {row:?} {replay:?} expired={number} partial_primaries={} queued_bytes={queued} in_flight={flight} expiry_us={}",
                        index - start,
                        expired.duration_since(first_ingress).as_micros()
                    );
                    self.partial = Some(start..index);
                    self.resume_at = number + 24;
                    break;
                }
            };
            let header = &packet.header;
            let (first, origin) = *self
                .origin
                .get_or_insert((*packet.seq_no, header.timestamp));
            if let Some((count, at)) = self.pending_report
                && let Some(sr) = packet.last_sender_info
                && sr.sender_packet_count == count
            {
                assert_eq!(sr.ssrc, header.ssrc);
                let elapsed = check_ranked_report(origin, sr.ntp_time, sr.rtp_time.numer());
                assert!(
                    elapsed.abs_diff(at) <= Duration::from_micros(1),
                    "{elapsed:?} vs {at:?}"
                );
                self.reports += 1;
                self.pending_report = None;
            }
            self.ordered += 1;
            marked = header.marker;
            assert_eq!(*header.ssrc, *primary);
            let descriptor = header.ext_vals.user_values.get::<PeerDescriptor>();
            assert_eq!(descriptor.is_some(), self.described);
            assert_eq!(*header.payload_type, video.rx_pt);
            check_ranked_payload(
                row,
                &packet.payload,
                entry,
                (index - start) as u64,
                header.marker,
            );
            assert_eq!(
                header.timestamp.wrapping_sub(origin),
                u32::from(number) * 3000,
                "{row:?} picture {number}"
            );
            assert_eq!(*packet.seq_no, first + index as u64);
            assert_eq!(header.sequence_number, packet.seq_no.as_u16());
            let event = self
                .output
                .push(
                    1,
                    OrderedPacket {
                        sequence: *packet.seq_no,
                        timestamp: header.timestamp,
                        rtp_time: None,
                        arrived_at: packet.timestamp,
                        marker: header.marker,
                        payload: &packet.payload,
                        descriptor: descriptor.map(PeerDescriptor::as_bytes),
                    },
                )
                .unwrap()
                .map(|event| match self.recovery.apply(event) {
                    Recovery::Deliver(event) => event,
                    _ => panic!("withheld {row:?} picture {number}"),
                });
            if number == 0
                && !matches!(replay, RankedReplay::Continuous | RankedReplay::Playing)
                && replay.deadline_loss(codec) != Some(0)
            {
                assert!(event.is_none());
                assert!(!header.marker);
                assert!(video.viewer.transport.connection_stats().queued_media_bytes > 0);
                video.rx.clock.monotonic += fabric::MAX_AGE;
                video.viewer.drain_direct_rtp(video.rx.clock.monotonic);
                assert_eq!(
                    video.viewer.transport.connection_stats().queued_media_bytes,
                    0
                );
                self.partial = Some(start..index + 1);
                self.resume_at = 24;
                break;
            }
            if let Some(range) = self.partial.take() {
                let Some(Event::Discontinuity(loss)) = event else {
                    panic!("missing loss of the partial entry: {event:?}")
                };
                assert_eq!(
                    loss.sequence,
                    first + range.start as u64..first + range.end as u64
                );
                assert_eq!(loss.cause, Cause::MissingBoundary);
                continue;
            }
            if header.marker {
                let Some(Event::Unit(unit)) = event else {
                    panic!("missing {row:?} picture {number}: {event:?}")
                };
                assert_eq!(unit.access, expected.access);
                if let Some(loss) = &loss {
                    assert_eq!(unit.arrived_at, loss.first_ingress.unwrap().into_std());
                }
                match unit.dependency {
                    Dependency::Parsed(dd) if self.described => {
                        use pulsebeam_core::dd::DecodeTargetIndication::{Required, Switch};
                        assert_eq!(
                            dd.frame_number
                                .wrapping_sub(*self.dd_origin.get_or_insert(dd.frame_number)),
                            number - self.resume_at
                        );
                        assert_eq!(dd.attached_structure.is_some(), entry);
                        assert_eq!(
                            dd.frame_dependencies.frame_diffs.as_slice(),
                            distance.as_slice()
                        );
                        assert_eq!(
                            dd.frame_dependencies.dtis.as_slice(),
                            [if entry { Switch } else { Required }]
                        );
                    }
                    Dependency::Absent if !self.described => {}
                    other => panic!("unexpected {row:?} client dependency: {other:?}"),
                }
                assert!(
                    unit.data == expected.data,
                    "changed {row:?} encoded bytes on picture {number}"
                );
                #[cfg(feature = "transport-conformance")]
                {
                    let (picture, status) = self
                        .decoder
                        .decode(
                            &unit.data,
                            header.timestamp,
                            unit.access == Access::IndependentVideo,
                        )
                        .unwrap_or_else(|err| panic!("{row:?} picture {number}: {err:?}"));
                    assert!(status >= 0);
                    assert_eq!(picture.rtp_timestamp, header.timestamp);
                    if let Some(corpus) = &self.low_corpus
                        && (24..36).contains(&number)
                    {
                        let (width, height) = corpus.layer().dimensions();
                        assert_eq!(usize::try_from(picture.width).unwrap(), width);
                        assert_eq!(usize::try_from(picture.height).unwrap(), height);
                        let expected = corpus
                            .reference_frame(&self.low_pixels, usize::from(number - 24))
                            .unwrap();
                        assert!(picture.buffer.as_bytes() == expected);
                    } else {
                        self.reference.check(source, &picture);
                    }
                    let at = video.rx.clock.monotonic;
                    if let Some(previous) = self.last_delivery.replace(at) {
                        self.max_gap = self.max_gap.max(at.duration_since(previous));
                    }
                    if entry {
                        eprintln!(
                            "EXERCISED {row:?} {replay:?} entry={number} rank={} virtual_handoff_us={}",
                            video.first.picture_demand().trailing_zeros(),
                            video.rx.clock.monotonic.duration_since(now).as_micros()
                        );
                    }
                }
                self.completed += 1;
                break;
            }
            assert!(event.is_none());
        }
        let video = &self.client;
        if let Some(loss) = loss {
            assert_eq!(loss.dropped, 2);
            assert_eq!(loss.repairs, 2);
            assert!(loss.held_repair.is_none());
            eprintln!(
                "client {row:?} {replay:?} entry={number} loss={} rtx={} udp_bytes={} recovery_turn_us={}",
                loss.dropped,
                loss.repairs,
                loss.repair_udp_bytes,
                video
                    .rx
                    .clock
                    .monotonic
                    .duration_since(first_ingress)
                    .as_micros()
            );
        }
        assert_eq!(marked, self.partial.is_none());
        assert_eq!(self.jitter.usage().packets, 0);
    }

    fn finish(mut self, end: u16, slot: u8, refresh: usize) {
        let video = self.client;
        assert_eq!(self.completed, end - self.resume_at);
        assert_eq!(self.pending_report, None);
        if self.report_epoch.is_some() {
            // One-second report period, polled on the 30 fps sample grid.
            assert!(
                self.reports >= usize::from(end / 31),
                "only {} observed sender reports",
                self.reports
            );
        }
        assert!(self.partial.is_none());
        assert_eq!(video.first.picture_demand(), 1 << slot);
        assert!(self.recovery.take_refresh().is_none());
        assert_eq!(refresh, 0);
        #[cfg(feature = "transport-conformance")]
        {
            let row = video.first.profile();
            let replay = self.replay;
            let completed = self.completed;
            let path = self.path;
            assert_eq!(self.decoder.release(), 0);
            assert_eq!(path.received_primary, self.ordered);
            eprintln!(
                "EXERCISED {row:?} {replay:?} decoded={completed} primaries={} udp_bytes={} peak_udp_bytes={} refresh={} peak_queued_bytes={} max_gap_us={} final_rank={slot} reports={} srtcp_bytes={}",
                path.received_primary,
                path.primary_bytes,
                path.peak,
                refresh,
                self.peak_queue,
                self.max_gap.as_micros(),
                self.reports,
                self.report_bytes
            );
        }
    }
}

#[cfg(feature = "transport-conformance")]
impl RankedReference {
    fn check(&self, source: u16, picture: &pulsebeam_rtc_simulation::VideoFrame) {
        let elapsed = u32::from(source) * 3000;
        let index = usize::from(source);
        let expected = &self.observations["fixed_targets"][0]["pictures"][index];
        // Independent PyAV observations hash visible rows, not decoder strides.
        // The stock decoder product exposes packed I420.
        assert_eq!(expected["time_base"], "1/90000");
        assert_eq!(expected["pts"], elapsed);
        assert_eq!(expected["width"], picture.width);
        assert_eq!(expected["height"], picture.height);
        let size = usize::try_from(picture.width * picture.height).unwrap();
        let pixels = picture.buffer.as_bytes();
        // Hash once per captured picture. Every decoder still produces its own
        // frame, checked byte for byte against the verified visible planes.
        if let Some(verified) = self.pixels[index].get() {
            assert!(
                pixels == verified.as_ref(),
                "different pixels at PTS {elapsed}"
            );
            return;
        }
        let (y, chroma) = pixels.split_at(size);
        assert_eq!(chroma.len(), size / 2);
        let (u, v) = chroma.split_at(size / 4);
        for (index, plane) in [y, u, v].into_iter().enumerate() {
            assert_eq!(
                expected["planes_sha256"][index],
                pulsebeam_testdata::corpus_sha256(plane),
                "PTS {elapsed} plane {index}"
            );
        }
        self.pixels[index].set(pixels.into()).unwrap();
    }
}

fn ranked_h264_entry() -> Vec<(
    Duration,
    pulsebeam_testdata::wire_capture::DescriptorRtp<'static>,
)> {
    use pulsebeam_testdata::wire_capture::{Cursor, PacketKind, descriptor_rtp};
    let mut capture = Cursor::new(
        include_bytes!("../../../../pulsebeam-testdata/fixtures/h264-v1/L1T1/wire.bin"),
        include_str!("../../../../pulsebeam-testdata/fixtures/h264-v1/L1T1/wire.tsv"),
    )
    .unwrap();
    let mut entry = Vec::new();
    while let Some(record) = capture.next_due(Duration::MAX) {
        if record.kind == PacketKind::Rtp {
            let packet = descriptor_rtp(record.bytes).unwrap();
            let end = packet.marker;
            entry.push((record.send_after, packet));
            if end {
                break;
            }
        }
    }
    entry
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn only_a_live_partial_writer_refusal_requests_the_damaged_rank() {
    use pulsebeam_agent_core::media::units::Codec;
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_video(Profile::H264Independent);
    let mut clients = std::array::from_fn::<_, 4, _>(|_| {
        let mut client = video.receiver(false);
        client.allocate(crate::bitrate::Bitrate::mbps(5));
        assert_eq!(client.first.picture_demand(), 4);
        client
    });
    let entry = ranked_h264_entry();
    let timestamp = entry[0].1.timestamp;
    let mut source = RankedSource::new(903, 0, 65535, Codec::H264);
    let now = video.tx.clock.monotonic.max(Instant::now());
    video.tx.clock.monotonic = now;
    source.send(&mut video, now, timestamp, &entry);
    pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
    let [refused_head, expired, damaged, healthy] = &mut clients;
    let count = check_ranked_publication(
        &mut video,
        healthy,
        &mut [],
        pulsebeam_core::dd::fixed::Picture {
            slot: 2,
            number: 0,
            distance: None,
        },
        timestamp,
        0,
    );
    for client in [&mut *refused_head, &mut *expired, &mut *damaged] {
        for _ in 0..usize::try_from(count)
            .unwrap()
            .div_ceil(crate::participant::direct_rtp::DELIVERY_BATCH)
        {
            client.viewer.drain_direct_rtp(Instant::now());
        }
    }
    let dispatch = |video: &mut RankedVideo, receiver: &mut RankedReceiver| {
        receiver.rx.step(&mut receiver.viewer, None);
        video.owner.poll_pictures(video.tx.clock.monotonic);
        for _ in 0..10 {
            video.tx.step(&mut video.owner, None);
        }
    };
    let send = |client: &mut RankedReceiver, accept| {
        submit_ranked(
            &mut client.viewer,
            &mut client.rx,
            client.first.id(),
            accept,
        );
    };
    send(refused_head, false);
    dispatch(&mut video, refused_head);
    assert!(video.tx.refresh.is_empty(), "no prefix was sent");
    send(expired, true);
    let RankedHandoff {
        batch: tail,
        expires: due,
    } = stage_ranked(&mut expired.viewer, &mut expired.rx, expired.first.id()).unwrap();
    submit_ranked_batch(&mut expired.viewer, &mut expired.rx, tail, false, None);
    expired.rx.clock.monotonic = Instant::from_std(due.expect("bounded picture"));
    dispatch(&mut video, expired);
    assert!(
        video.tx.refresh.is_empty(),
        "late loss after the AU deadline"
    );
    send(damaged, true);
    send(damaged, false);
    assert_eq!(damaged.rx.received.len(), 1);
    assert!(!damaged.rx.received[0].header.marker);
    dispatch(&mut video, damaged);
    assert_eq!(video.tx.refresh.len(), 1);
    assert_eq!(
        video.tx.refresh[0].kind,
        str0m::media::KeyframeRequestKind::Pli
    );
    assert_eq!(video.tx.refresh[0].rid, Some("m".into()));
    assert_eq!(
        damaged
            .viewer
            .transport
            .connection_stats()
            .queued_media_bytes,
        0
    );
    send(healthy, true);
    send(healthy, true);
    healthy.rx.step(&mut healthy.viewer, None);
    assert_eq!(healthy.rx.received.len(), 2);
    video.tx.clock.monotonic += Duration::from_secs(1);
    dispatch(&mut video, damaged);
    assert_eq!(video.tx.refresh.len(), 1, "writer loss must not replay");
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn withdrawing_a_rank_releases_only_its_incomplete_picture() {
    use pulsebeam_agent_core::media::units::Codec;
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_video(Profile::H264Independent);
    let mut cancelled = video.receiver(false);
    let mut paused = video.receiver(false);
    let mut deferred = video.receiver(false);
    let mut healthy = video.receiver(false);
    for receiver in [&mut cancelled, &mut paused, &mut deferred, &mut healthy] {
        receiver.allocate(crate::bitrate::Bitrate::mbps(5));
        assert_eq!(receiver.first.picture_demand(), 4);
    }

    let entry = ranked_h264_entry();
    let mut source = RankedSource::new(903, 0, 65535, Codec::H264);
    let timestamp = entry[0].1.timestamp;
    let earlier = deferred
        .viewer
        .transport
        .clock()
        .max(video.tx.clock.monotonic);
    let now = earlier + Duration::from_millis(10);
    video.tx.clock.monotonic = now;
    source.send(&mut video, now, timestamp, &entry);
    pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
    let packets = check_ranked_publication(
        &mut video,
        &mut healthy,
        &mut [],
        pulsebeam_core::dd::fixed::Picture {
            slot: 2,
            number: 0,
            distance: None,
        },
        timestamp,
        0,
    );
    let turns = usize::try_from(packets)
        .unwrap()
        .div_ceil(crate::participant::direct_rtp::DELIVERY_BATCH);
    // One receiver turn can see the head but not the marker.
    assert!(turns > 1);
    let now = Instant::now();
    let drain = |client: &mut RankedReceiver| client.viewer.drain_direct_rtp(now);
    let queued = |client: &RankedReceiver| {
        client
            .viewer
            .transport
            .connection_stats()
            .queued_media_bytes
    };
    // This turn predates the publishing worker's arrival. Withdrawal must
    // fence admitted fragments even before they reach the assembler.
    let held = |client: &RankedReceiver| {
        client
            .viewer
            .direct_rtp
            .as_ref()
            .unwrap()
            .deferred_outputs()
            .count()
    };
    deferred.viewer.drain_direct_rtp(earlier);
    assert!(held(&deferred) > 0);
    deferred
        .viewer
        .downstream
        .video
        .configure(&Default::default());
    assert_eq!(deferred.viewer.drain_direct_rtp(earlier), None);
    assert_eq!(held(&deferred), 0);
    deferred
        .viewer
        .downstream
        .video
        .bind_sdp_slot(deferred.rx_mid, video.track.id());
    deferred.allocate(crate::bitrate::Bitrate::mbps(5));
    assert_eq!(deferred.first.picture_demand(), 4);

    let due = drain(&mut cancelled).unwrap();
    assert!(due <= now + crate::fabric::MAX_AGE);
    assert_eq!(drain(&mut paused), Some(due));
    assert_eq!(queued(&cancelled), 0);
    assert_eq!(queued(&paused), 0);

    paused
        .viewer
        .downstream
        .video
        .configure(&Default::default());
    assert_eq!(
        drain(&mut paused),
        None,
        "suspended rank retained fragments"
    );
    assert_eq!(paused.first.picture_demand(), 0);
    cancelled.allocate(crate::bitrate::Bitrate::from(250_000u64));
    assert_eq!(cancelled.first.picture_demand(), 1);
    for _ in 1..turns {
        assert_eq!(drain(&mut paused), None);
        assert!(
            drain(&mut cancelled).unwrap() > due,
            "obsolete rank retained its deadline"
        );
        drain(&mut deferred);
        assert_eq!(drain(&mut healthy), Some(due));
    }
    assert_eq!(queued(&paused), 0);
    assert_eq!(queued(&cancelled), 0);
    assert_eq!(queued(&deferred), 0);
    assert!(queued(&healthy) > 0);
}

const RANKED_VP8_ENTRY: &[u8] = &[
    0x10, 0x70, 0, 0, 0x9d, 1, 0x2a, 0x80, 2, 0x68, 1, 0, 0, 0, 8,
];

impl RankedVideo {
    fn queue_vp8(
        &mut self,
        primary: u32,
        sequence: u64,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
    ) {
        self.tx
            .peer
            .direct_api()
            .stream_tx(&primary.into())
            .unwrap()
            .write_rtp(
                str0m::rtp::RtpWrite::new(
                    self.pt.into(),
                    sequence.into(),
                    timestamp,
                    self.tx.clock.monotonic.into(),
                    payload.to_vec(),
                )
                .marker(marker),
            );
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn rejected_ranked_sample_requests_only_the_interrupted_primary() {
    use pulsebeam_core::fabric::Profile;
    let mut video = ranked_video(Profile::Vp8);
    let inter = &[0x10, 0x71, 0, 0, 0, 0, 0, 8];
    // Primary order is intact, but the second picture goes backwards in
    // sample time. Its dependent successor cannot use the older entry.
    for (sequence, timestamp, payload, position) in [
        (10, 9000, RANKED_VP8_ENTRY, Some(0)),
        (11, 6000, inter, None),
        (12, 12000, inter, None),
        (13, 15000, RANKED_VP8_ENTRY, Some(1)),
        (14, 18000, inter, Some(2)),
    ] {
        video.queue_vp8(903, sequence, timestamp, true, payload);
        video.tx.step(&mut video.owner, None);
        pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
        crate::fabric::turn(&mut video.actor);
        assert_eq!(
            video.inbox.try_receive().map(|d| d.packet.position),
            position
        );
        video.owner.poll_pictures(video.tx.clock.monotonic);
        for _ in 0..10 {
            video.tx.step(&mut video.owner, None);
        }
        assert_eq!(video.tx.refresh.len(), usize::from(sequence > 10));
    }
    let request = &video.tx.refresh[0];
    assert_eq!(request.kind, str0m::media::KeyframeRequestKind::Pli);
    assert_eq!(request.rid, Some("m".into()));
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn protected_ranked_entry_opens_a_closed_slot_across_a_missing_picture() {
    use pulsebeam_core::{dd::fixed::Picture, fabric::Profile};
    let mut video = ranked_video(Profile::Vp8);
    let inter = &[0x10, 0x71, 0, 0, 0, 0, 0, 8];
    // The first continuation establishes a boundary but cannot open the slot.
    // The complete entry at 12 supersedes 11 before its late arrival.
    for (sequence, timestamp, payload) in [
        (10, 0, inter.as_slice()),
        (12, 6000, RANKED_VP8_ENTRY),
        (11, 3000, RANKED_VP8_ENTRY),
        (13, 9000, inter.as_slice()),
    ] {
        video.queue_vp8(903, sequence, timestamp, true, payload);
        video.tx.step(&mut video.owner, None);
        pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
        crate::fabric::turn(&mut video.actor);
        if sequence >= 12 {
            let delivered = video.inbox.try_receive().expect("missing ranked picture");
            assert_eq!(delivered.packet.position, sequence - 12);
            let image = &delivered.packet.image;
            assert_eq!(image.header().timestamp, timestamp);
            let dd = image.dependencies().unwrap();
            let (picture, start) =
                Picture::decode(dd.count(), image.header().marker, dd.bytes()).unwrap();
            assert!(start && image.header().marker);
            assert_eq!(picture.slot, 2);
            assert_eq!(u64::from(picture.number), sequence - 12);
            assert_eq!(picture.distance, (sequence == 13).then_some(1));
        }
        assert!(video.inbox.try_receive().is_none());
    }
    assert!(video.tx.refresh.is_empty());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn protected_ranked_entry_can_precede_the_first_observed_timestamp() {
    use pulsebeam_core::{dd::fixed::Picture, fabric::Profile};
    let mut video = ranked_video(Profile::Vp8);
    let before = u32::MAX - 999;
    video.queue_vp8(903, 10, before, true, RANKED_VP8_ENTRY);
    video.queue_vp8(903, 11, 2000, false, &[0x10, 0x71, 0, 0, 0, 0, 0]);
    video.queue_vp8(903, 12, 2000, true, &[0, 8]);
    // Reorder after protection. The successor tail is the first clock
    // observation, but cannot establish a picture boundary on its own.
    let mut packets = Vec::new();
    video.tx.peer_datagrams(|batch| {
        if matches!(fixture_rtp(&batch.buf), Some((903, 10..=12))) {
            packets.push(batch);
        }
    });
    assert_eq!(packets.len(), 3);
    packets.rotate_right(1);
    for (mut packet, sequence) in packets.into_iter().zip([12, 10, 11]) {
        assert_eq!(fixture_rtp(&packet.buf), Some((903, sequence)));
        packet.received_at = video.tx.clock;
        video
            .owner
            .transport
            .enqueue_ingress(packet, SocketId::new(0));
        video.tx.step(&mut video.owner, None);
        pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
        crate::fabric::turn(&mut video.actor);
        if sequence == 12 {
            assert!(video.inbox.try_receive().is_none());
            continue;
        }
        let number = sequence - 10;
        let delivered = video
            .inbox
            .try_receive()
            .expect("missing reordered picture");
        let image = &delivered.packet.image;
        assert_eq!(delivered.packet.position, u64::from(number));
        assert_eq!(
            image.header().timestamp,
            if number == 0 { before } else { 2000 }
        );
        assert!(image.header().marker);
        let dd = image.dependencies().unwrap();
        assert_eq!(
            Picture::decode(dd.count(), true, dd.bytes()),
            Some((
                Picture {
                    slot: 2,
                    number,
                    distance: (number == 1).then_some(1)
                },
                true
            ))
        );
    }
    assert!(video.inbox.try_receive().is_none());
    assert!(video.tx.refresh.is_empty());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn conflicting_rank_report_withholds_only_its_slot_until_fresh_evidence() {
    use crate::fabric;
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_video(Profile::Vp8);
    let entry = async |video: &mut RankedVideo, primary: u32, sequence: u64, timestamp| {
        video.queue_vp8(primary, sequence, timestamp, true, RANKED_VP8_ENTRY);
        video.tx.step(&mut video.owner, None);
        pulsebeam_runtime::time::sleep_until(video.tx.clock.monotonic).await;
        fabric::turn(&mut video.actor);
        video
            .inbox
            .try_receive()
            .map(|out| (out.packet.position, out.packet.image.header().timestamp))
    };
    // Inject the authenticated SR facts at the participant boundary. The
    // protected publisher does not supply any automatic reports in this case.
    let sr = |video: &mut RankedVideo, ssrc, ntp_seconds, rtp_timestamp| {
        let now = video.tx.clock.monotonic;
        video.owner.handle_sender_report(
            now,
            pulsebeam_rtc::SenderReport {
                arrival: now.into(),
                ssrc,
                ntp_seconds,
                ntp_fraction: 0,
                rtp_timestamp,
            },
        );
    };

    // These two SRs arrive before media establishes which rank is the
    // origin. A ten-minute disagreement must not install a permanent offset.
    sr(&mut video, 905, 599, 36000);
    sr(&mut video, 903, u32::MAX, 90000);
    assert_eq!(entry(&mut video, 903, 10, 90000).await, Some((0, 90000)));
    assert_eq!(entry(&mut video, 905, 50, 39000).await, None);
    sr(&mut video, 905, u32::MAX, 36000);
    let release = |video: &mut RankedVideo| {
        let now = video.tx.clock.monotonic;
        video.owner.poll_pictures(now);
        fabric::turn(&mut video.actor);
        let held = video.inbox.try_receive().unwrap().packet;
        (held.position, held.image.header().timestamp)
    };
    assert_eq!(release(&mut video), (1, 93000));
    sr(&mut video, 905, u32::MAX, 36000);
    assert_eq!(entry(&mut video, 905, 51, 42000).await, Some((2, 96000)));

    sr(&mut video, 905, u32::MAX, 45000);
    sr(&mut video, 905, u32::MAX, 36000);
    // An advancing coordinate from the same receive batch as the
    // contradiction is not a fresh observation, even if dispatched last.
    sr(&mut video, 905, 0, 126000);
    sr(&mut video, 903, 0, 180000);
    assert_eq!(entry(&mut video, 905, 52, 45000).await, None);
    assert_eq!(entry(&mut video, 903, 11, 102000).await, Some((3, 102000)));
    sr(&mut video, 905, 0, 126000);
    assert_eq!(release(&mut video), (4, 99000));

    // Jump both coordinates at exactly 90 kHz. The affine offset alone
    // cannot distinguish this from ten minutes of actual elapsed time.
    sr(&mut video, 905, 600, 54_126_000);
    assert_eq!(entry(&mut video, 905, 53, 51000).await, None);
    assert_eq!(entry(&mut video, 903, 12, 108000).await, Some((5, 108000)));
    sr(&mut video, 905, 1, 216000);
    assert_eq!(release(&mut video), (6, 105000));
    // Lose an entire aligned picture. The next proven VP8 entry must not
    // wait for RTX, inherit the missing sequence, or request a refresh.
    assert_eq!(entry(&mut video, 905, 55, 57000).await, Some((7, 111000)));
    assert_eq!(entry(&mut video, 905, 54, 54000).await, None);
    assert_eq!(entry(&mut video, 903, 13, 114000).await, Some((8, 114000)));
    for _ in 0..10 {
        video.owner.poll_pictures(video.tx.clock.monotonic);
        video.tx.step(&mut video.owner, None);
    }
    fabric::turn(&mut video.actor);
    assert!(video.inbox.try_receive().is_none());
    assert!(video.tx.refresh.is_empty());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn ranked_expiry_honors_simultaneous_overlap_withdrawal_and_cancellation() {
    use crate::bitrate::Bitrate;
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_publisher(Profile::Vp8, 2, true);
    let mut withdraw = video.receiver(false);
    let mut cancel = video.receiver(false);
    for client in [&mut withdraw, &mut cancel] {
        client.allocate(Bitrate::kbps(250));
        assert_eq!(client.first.picture_demand(), 1);
    }
    video.queue_vp8(905, 1, 9000, true, RANKED_VP8_ENTRY);
    video.tx.step(&mut video.owner, None);
    drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
    for client in [&mut withdraw, &mut cancel] {
        submit_ranked(&mut client.viewer, &mut client.rx, client.first.id(), true);
        client.rx.step(&mut client.viewer, None);
        client.allocate(Bitrate::mbps(5));
        assert_eq!(client.first.picture_demand(), 3);
    }

    // Lose rank 0 while acquiring 1, then retarget to 2 with a later deadline.
    let viewer = &mut cancel.viewer;
    let at = viewer.transport.clock();
    let last_primary = viewer
        .transport
        .fabric_primary_progress(cancel.rx_mid)
        .unwrap()
        .0;
    let loss = Event::ScopedKeyframeRequested {
        scope: pulsebeam_rtc::MediaScope::new(cancel.first.id().into()),
        kind: pulsebeam_rtc::PictureRequest::Pli,
        last_primary,
    };
    assert!(
        viewer
            .direct_rtp
            .as_mut()
            .unwrap()
            .reset_dependencies(&loss, at)
            .is_some()
    );
    let recovery = viewer.drain_direct_rtp(at).unwrap();
    let retarget = at + Duration::from_secs(1);
    viewer.transport.advance_clock(retarget);
    viewer.downstream.video.picture_unavailable(
        VideoOutput::Rtp(cancel.rx_mid),
        video.track.id(),
        1,
        retarget,
    );
    cancel.allocate(Bitrate::mbps(5));
    assert_eq!(cancel.first.picture_demand(), 5);
    cancel
        .viewer
        .downstream
        .video
        .update_allocations(recovery, Bitrate::kbps(250), |_, _| None);

    // The other output loses permission to bridge exactly as rank 1 expires.
    let viewer = &mut withdraw.viewer;
    let switch = viewer.drain_direct_rtp(viewer.transport.clock()).unwrap();
    viewer
        .downstream
        .video
        .retire_fabric_selection(withdraw.rx_mid);
    let deadlines = [
        viewer.drain_direct_rtp(switch),
        cancel.viewer.drain_direct_rtp(recovery),
    ];
    assert_eq!(
        [
            withdraw.first.picture_demand(),
            cancel.first.picture_demand()
        ],
        [0, 0]
    );
    assert_eq!(deadlines, [None, None]);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn ranked_retry_can_reselect_the_expired_rank_without_an_intermediate_drain() {
    use crate::bitrate::Bitrate;
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_video(Profile::Vp8);
    let mut client = video.receiver(false);
    let mut steady = video.receiver(false);
    let budget = Bitrate::mbps(5);
    client.allocate(budget);
    assert_eq!(client.first.picture_demand(), 4);
    let viewer = &mut client.viewer;
    let start = viewer.transport.clock();
    let deadline = viewer.drain_direct_rtp(start).unwrap();
    assert_eq!(viewer.drain_direct_rtp(deadline), None);
    assert_eq!(client.first.picture_demand(), 0);

    // A sibling on the same rank still gets the entry during cooldown.
    steady.viewer.transport.advance_clock(deadline);
    steady.allocate(budget);
    video.tx.clock.monotonic = deadline;
    video.queue_vp8(903, 1, 9000, true, RANKED_VP8_ENTRY);
    video.tx.step(&mut video.owner, None);
    drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
    let receive = |client: &mut RankedReceiver, at, payload: &[u8]| {
        client.rx.clock.monotonic = at;
        submit_ranked(&mut client.viewer, &mut client.rx, client.first.id(), true);
        client.rx.step(&mut client.viewer, None);
        assert_eq!(client.rx.received.last().unwrap().payload.as_ref(), payload);
    };
    receive(&mut steady, video.tx.clock.monotonic, RANKED_VP8_ENTRY);

    // Neither another drain nor the passage of time is a policy decision.
    let retry = deadline + Duration::from_secs(1);
    assert_eq!(viewer.drain_direct_rtp(retry), None);
    assert_eq!(client.first.picture_demand(), 0);
    viewer
        .downstream
        .video
        .update_allocations(retry, budget, |_, _| None);
    assert_eq!(
        viewer
            .downstream
            .video
            .picture_selection(VideoOutput::Rtp(client.rx_mid), video.track.id())
            .and_then(PictureSelection::rank),
        Some(2)
    );
    let next = retry + (deadline - start);
    assert_eq!(viewer.drain_direct_rtp(retry), Some(next));
    assert_eq!(client.first.picture_demand(), 4);
    assert_eq!(
        viewer.drain_direct_rtp(retry + Duration::from_millis(10)),
        Some(next)
    );

    let delta = &[0x10, 0x71, 0, 0, 0, 0, 0, 8];
    for (n, ms, timestamp, payload) in [
        (2, 40, 102_600, delta.as_slice()),
        (3, 200, 117_000, RANKED_VP8_ENTRY),
    ] {
        video.tx.clock.monotonic = retry + Duration::from_millis(ms);
        video.queue_vp8(903, n, timestamp, true, payload);
        video.tx.step(&mut video.owner, None);
        drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
        let at = video.tx.clock.monotonic;
        receive(&mut steady, at, payload);
        if n == 2 {
            // The unplayable successor may wait for repair, not reset acquisition.
            let due = client.viewer.drain_direct_rtp(at).unwrap();
            assert!(due <= at + crate::fabric::MAX_AGE);
            assert_eq!(client.viewer.drain_direct_rtp(due), Some(next));
            assert_eq!(
                client
                    .viewer
                    .transport
                    .connection_stats()
                    .queued_media_bytes,
                0
            );
        } else {
            receive(&mut client, at, payload);
        }
    }
    assert_eq!(steady.rx.received.len(), 3);
    assert_eq!(client.rx.received.len(), 1);
    assert!(video.tx.refresh.is_empty());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn ranked_report_withdrawal_spares_batched_sibling_and_replacement() {
    use crate::{bitrate::Bitrate, participant::batcher::UdpBatch};
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_video(Profile::Vp8);
    let mut moving = video.receiver(false);
    let mut steady = video.receiver_at(
        [
            "127.0.0.1:6002".parse().unwrap(),
            "127.0.0.1:5002".parse().unwrap(),
        ],
        false,
    );
    let start = video
        .tx
        .clock
        .monotonic
        .max(moving.rx.clock.monotonic)
        .max(steady.rx.clock.monotonic);
    video.owner.media_clock = Some(ranked_clock(start));
    for client in [&mut moving, &mut steady] {
        client.viewer.media_clock = Some(ranked_clock(start));
        client.allocate(Bitrate::mbps(5));
        assert_eq!(client.first.picture_demand(), 4);
    }
    for i in 0..4u32 {
        let now = start + Duration::from_millis(1_100 * u64::from(i));
        let mut stale = None;
        if i > 0 {
            let at = now - Duration::from_millis(10);
            let mut udp = UdpBatch::new(1);
            let report = moving.offer_report(at).unwrap();
            if i != 1 {
                moving.batch_report(&mut udp);
            }
            steady.offer_report(at).unwrap();
            steady.batch_report(&mut udp);
            if i < 3 {
                moving.reinstall(&mut video.actor);
                assert!(!moving.viewer.authorizes(report));
                if i == 1 {
                    // Only the offer was outstanding. No receipt is owed.
                    assert!(moving.viewer.staged_handoff().is_none());
                    assert!(!moving.viewer.handoff_pending(report.id));
                    assert!(moving.viewer.take_udp_work().is_empty());
                } else {
                    // The writer owes a receipt but must recheck the old
                    // permit even after the replacement has gone live.
                    assert!(moving.viewer.handoff_pending(report.id));
                    assert!(!moving.viewer.poll_udp_receipt());
                }
                stale = Some(report.id);
                moving.allocate(Bitrate::mbps(5));
            }
            let expected = if i == 3 { 2 } else { 1 };
            assert_eq!(
                udp.submit(|packets| {
                    assert_eq!(packets.len(), expected);
                    for packet in packets {
                        assert!(fixture_srtcp(packet.payload));
                        if packet.destination == steady.rx.remote {
                            steady.rx.deliver(packet.payload);
                        } else {
                            assert_eq!(i, 3);
                            assert_eq!(packet.destination, moving.rx.remote);
                            moving.rx.deliver(packet.payload);
                        }
                    }
                    packets.len()
                }),
                expected
            );
            assert!(steady.viewer.poll_udp_receipt());
            assert!(moving.viewer.poll_udp_receipt());
            assert!(!moving.viewer.handoff_pending(report.id));
        }
        video.tx.clock.monotonic = now;
        let payload = if i == 0 {
            RANKED_VP8_ENTRY
        } else {
            &[0x10, 0x71, 0, 0, 0, 0, 0, 8]
        };
        video.queue_vp8(903, u64::from(i + 1), 5000 + i * 99_000, true, payload);
        video.tx.step(&mut video.owner, None);
        drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
        assert_eq!(
            video.inbox.try_receive().unwrap().packet.position,
            u64::from(i)
        );
        for (client, retired) in [(&mut steady, None), (&mut moving, stale)] {
            client.rx.clock.monotonic = now;
            let RankedHandoff { batch, expires } =
                stage_ranked(&mut client.viewer, &mut client.rx, client.first.id()).unwrap();
            assert!(expires.is_some());
            if let Some(old) = retired {
                assert!(!client.viewer.transport.resolve_handoff(old, true));
            }
            submit_ranked_batch(&mut client.viewer, &mut client.rx, batch, true, None);
            client.rx.step(&mut client.viewer, None);
            let packets = &client.rx.received;
            assert_eq!(packets.len(), i as usize + 1);
            let packet = packets.last().unwrap();
            assert_eq!(packet.payload.as_ref(), payload);
            assert_eq!(*packet.seq_no, *packets[0].seq_no + u64::from(i));
            assert_eq!(
                packet
                    .header
                    .timestamp
                    .wrapping_sub(packets[0].header.timestamp),
                i * 99_000
            );
            assert_eq!(
                packet.last_sender_info.map(|sr| sr.sender_packet_count),
                (i > 0 && retired.is_none()).then_some(i)
            );
        }
    }
    assert!(video.tx.refresh.is_empty());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn ranked_reports_follow_publication_time_not_viewer_delay() {
    use crate::bitrate::Bitrate;
    use pulsebeam_core::fabric::Profile;

    let mut video = ranked_video(Profile::Vp8);
    let mut fast = video.receiver(false);
    let mut late = video.receiver(false);
    let start = video
        .tx
        .clock
        .monotonic
        .max(fast.rx.clock.monotonic)
        .max(late.rx.clock.monotonic);
    let clock = || Some(ranked_clock(start));
    video.owner.media_clock = clock();
    fast.viewer.media_clock = clock();
    for client in [&mut fast, &mut late] {
        client.allocate(Bitrate::mbps(5));
        assert_eq!(client.first.picture_demand(), 4);
    }
    // Choose the source timestamp so the first client wraps during the switch.
    let id = fast.first.grant().connection();
    let offset = u32::from_be_bytes(id.as_bytes()[12..].try_into().unwrap());
    let entry = (u32::MAX - 44_999).wrapping_sub(offset);
    for i in 0..3u32 {
        let now = start + Duration::from_millis(1_100 * u64::from(i));
        video.tx.clock.monotonic = now;
        if i != 0 {
            // Reports are scoped handoffs too. Submit before retiring a binding.
            for (client, delay) in [(&mut fast, 0), (&mut late, 47)] {
                let at = now - Duration::from_millis(10) + Duration::from_millis(delay);
                if client.offer_report(at).is_some() {
                    let mut udp = crate::participant::batcher::UdpBatch::new(1);
                    client.batch_report(&mut udp);
                    submit_ranked_batch(&mut client.viewer, &mut client.rx, udp, true, None);
                }
            }
        }
        if i == 1 {
            fast.reinstall(&mut video.actor);
            for client in [&mut fast, &mut late] {
                client.allocate(Bitrate::from(250_000u64));
                assert_eq!(client.first.picture_demand(), 1);
            }
            // The protected publisher's automatic reports are withheld. Only
            // this pair establishes a common origin for the second rank.
            for (ssrc, rtp_timestamp) in [(903, entry), (905, 5000)] {
                video.owner.handle_sender_report(
                    now,
                    pulsebeam_rtc::SenderReport {
                        arrival: now.into(),
                        ssrc,
                        ntp_seconds: 42,
                        ntp_fraction: 0,
                        rtp_timestamp,
                    },
                );
            }
        }
        let (ssrc, sample) = if i == 0 {
            (903, entry)
        } else {
            // The samples trail the send clock after the splice.
            (905, 5000 + i * 96_000)
        };
        video.queue_vp8(ssrc, u64::from(i + 1), sample, true, RANKED_VP8_ENTRY);
        video.tx.step(&mut video.owner, None);
        drive_publication_at(&mut video.actor, video.tx.clock.monotonic).await;
        let packet = video.inbox.try_receive().unwrap().packet;
        assert_eq!(
            packet.image.header().timestamp,
            entry.wrapping_add(i * 96_000)
        );
        for (client, delay) in [(&mut fast, 0), (&mut late, 47)] {
            let rx = &mut client.rx;
            rx.clock.monotonic = now + Duration::from_millis(delay);
            rx.step(&mut client.viewer, None);
            submit_ranked(&mut client.viewer, rx, client.first.id(), true);
            rx.step(&mut client.viewer, None);
            assert_eq!(rx.received.len(), i as usize + 1);
            let origin = rx.received[0].header.timestamp;
            let last = rx.received.last().unwrap();
            assert_eq!(last.header.timestamp.wrapping_sub(origin), i * 96_000);
            if i == 0 || (i == 1 && delay != 0) {
                assert!(last.last_sender_info.is_none());
                continue;
            }
            let sr = last.last_sender_info.expect("missing independent report");
            assert_eq!(sr.sender_packet_count, i);
            check_ranked_report(origin, sr.ntp_time, sr.rtp_time.numer());
        }
        if i == 1 {
            late.viewer.media_clock = clock();
        }
    }
    assert!(fast.rx.received[1].header.timestamp < fast.rx.received[0].header.timestamp);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn protected_ranked_video_splices_across_installations_on_one_timeline() {
    use crate::fabric;
    use pulsebeam_core::{dd::fixed::Picture, fabric::Profile};
    let mut video = ranked_video(Profile::Vp8);
    let RankedReceiver {
        mut rx,
        mut viewer,
        rx_mid,
        peer_mid,
        rx_pt,
        first,
    } = video.receiver(false);
    let RankedVideo {
        mut tx,
        mut owner,
        pt,
        mut actor,
        mut spawned,
        mut inbox,
        observer: _observer,
        _control,
        lifetime,
        ..
    } = video;
    let source = first.source();
    let publication_id = source.publication();
    let install = |viewer: &mut Connection| {
        assert!(viewer.install_direct_rtp(source, DirectInput::Local(None), first.grant().clone()));
    };
    let output = VideoOutput::Rtp(rx_mid);
    let select = |viewer: &mut Connection, budget, expected| {
        viewer.downstream.video.update_allocations(
            viewer.transport.clock().max(Instant::now()),
            crate::bitrate::Bitrate::from(budget),
            |_, _| None,
        );
        assert_eq!(
            viewer
                .downstream
                .video
                .picture_selection(output, publication_id)
                .and_then(PictureSelection::rank),
            Some(expected)
        );
    };
    select(&mut viewer, 5_000_000u64, 2);
    let receive = |viewer: &mut Connection, rx: &mut Pair, id| {
        submit_ranked(viewer, rx, id, true);
        rx.step(viewer, None);
        let packet = rx.received.last().unwrap();
        assert!(packet.header.marker);
        assert_eq!(*packet.header.payload_type, rx_pt);
        assert_eq!(packet.payload.as_ref(), RANKED_VP8_ENTRY);
    };
    let origin = tx.clock.monotonic;
    let send = |tx: &mut Pair,
                owner: &mut Connection,
                primary: u32,
                sequence: u64,
                timestamp,
                marker,
                payload: Vec<u8>| {
        tx.peer
            .direct_api()
            .stream_tx(&primary.into())
            .unwrap()
            .write_rtp(
                str0m::rtp::RtpWrite::new(
                    pt.into(),
                    sequence.into(),
                    timestamp,
                    match (primary, timestamp) {
                        (903, 90000) => origin,
                        // 48,000 source ticks later. Use an integral millisecond
                        // RTP epoch so the peer's time rebasing is lossless.
                        (905, 36000) => origin + Duration::from_micros(533_333),
                        _ => tx.clock.monotonic,
                    }
                    .into(),
                    payload,
                )
                .marker(marker),
            );
        for _ in 0..20 {
            tx.step(owner, None);
        }
        assert!(owner.client.reason().is_none());
    };
    let key = RANKED_VP8_ENTRY.to_vec();
    send(
        &mut tx,
        &mut owner,
        903,
        65535,
        90000,
        false,
        key[..11].to_vec(),
    );
    fabric::turn(&mut actor);
    assert!(inbox.try_receive().is_none());
    viewer.drain_direct_rtp(rx.clock.monotonic);
    assert_eq!(first.picture_demand(), 0x04);
    assert_eq!(viewer.transport.connection_stats().queued_media_bytes, 0);
    send(
        &mut tx,
        &mut owner,
        903,
        65536,
        90000,
        true,
        vec![0, 0, 0, 0, 8],
    );
    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
    fabric::turn(&mut actor);
    let check = |packet: &fabric::Packet, n: u16, number, slot: u8, timestamp| {
        assert_eq!(packet.position, u64::from(n));
        assert_eq!(packet.image.header().timestamp, timestamp);
        assert_eq!(packet.image.payload(), key);
        let dd = packet.image.dependencies().unwrap();
        assert_eq!(
            Picture::decode(dd.count(), true, dd.bytes()),
            Some((
                Picture {
                    slot,
                    number,
                    distance: None
                },
                true
            ))
        );
    };
    check(&inbox.try_receive().unwrap().packet, 0, 0, 2, 90000);
    receive(&mut viewer, &mut rx, first.id());
    assert_eq!(rx.received.len(), 1);
    viewer.revoke_direct_rtp(&first);
    install(&mut viewer);
    fabric::turn(&mut actor);
    let replacement = viewer.settle_direct_installs().next().unwrap();
    assert_ne!(first.id(), replacement.id());
    select(&mut viewer, 250_000, 0);
    viewer.drain_direct_rtp(rx.clock.monotonic);
    assert_eq!(replacement.picture_demand(), 0x01);
    tx.clock.monotonic = origin + Duration::from_millis(950);
    send(&mut tx, &mut owner, 905, 50, 36000, true, key.clone());
    fabric::turn(&mut actor);
    assert!(inbox.try_receive().is_none());
    tx.drop_sender_reports = false;
    tx.clock.monotonic = origin + Duration::from_secs(1);
    tx.step(&mut owner, None);
    let now = tx.clock.monotonic;
    assert_eq!(owner.poll_pictures(now), Some(now));
    pulsebeam_runtime::time::sleep_until(now).await;
    fabric::turn(&mut actor);
    check(&inbox.try_receive().unwrap().packet, 1, 1, 0, 138000);
    receive(&mut viewer, &mut rx, replacement.id());
    assert_eq!(rx.received.len(), 2);
    let a = &rx.received[0].header;
    let b = &rx.received[1].header;
    assert_eq!(a.ssrc, b.ssrc);
    assert_eq!(b.sequence_number, a.sequence_number.wrapping_add(1));
    assert_eq!(b.timestamp.wrapping_sub(a.timestamp), 48_000);

    // The socket has already observed the PLI. Delay dispatch, not wire arrival.
    use str0m::media::KeyframeRequestKind::{Fir, Pli};
    let capture_pli = |rx: &mut Pair| {
        rx.peer
            .direct_api()
            .stream_rx_by_mid(peer_mid, None)
            .unwrap()
            .request_keyframe(Pli);
        let mut delayed = Vec::new();
        rx.peer_datagrams(|packet| delayed.push(packet));
        assert!(delayed.iter().any(|batch| fixture_srtcp(&batch.buf)));
        delayed
    };
    let obsolete = capture_pli(&mut rx);
    // The next report will advertise only 9,000 ticks of media progress
    // over nearly half a second of source time. The previous mapping
    // applies until that authenticated contradiction, but not after it.
    send(&mut tx, &mut owner, 905, 51, 39000, true, key.clone());
    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
    fabric::turn(&mut actor);
    check(&inbox.try_receive().unwrap().packet, 2, 2, 0, 141000);
    receive(&mut viewer, &mut rx, replacement.id());
    assert_eq!(rx.received.len(), 3);
    let enqueue_delayed = |viewer: &mut Connection, requests: Vec<net::RecvPacketBatch>| {
        for batch in requests {
            assert!(batch.received_at.monotonic < viewer.transport.clock());
            viewer.transport.enqueue_ingress(batch, SocketId::new(0));
        }
    };
    let dispatch =
        |viewer: &mut Connection, rx: &mut Pair, tx: &mut Pair, owner: &mut Connection| {
            for _ in 0..10 {
                rx.step(viewer, None);
                owner.poll_pictures(tx.clock.monotonic);
                tx.step(owner, None);
            }
        };
    enqueue_delayed(&mut viewer, obsolete);
    dispatch(&mut viewer, &mut rx, &mut tx, &mut owner);
    assert!(
        tx.refresh.is_empty(),
        "obsolete PLI interrupted a newer entry"
    );
    let current = capture_pli(&mut rx);
    // A delayed request from the preceding entry is still obsolete after
    // committing a dependent frame, but one from the current entry is live.
    let delta = vec![0x10, 0x71, 0, 0, 0, 0, 0, 8];
    send(&mut tx, &mut owner, 905, 52, 40500, true, delta.clone());
    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
    fabric::turn(&mut actor);
    assert_eq!(inbox.try_receive().unwrap().packet.position, 3);
    submit_ranked(&mut viewer, &mut rx, replacement.id(), true);
    rx.step(&mut viewer, None);
    assert_eq!(rx.received.len(), 4);
    assert_eq!(rx.received[3].payload.as_ref(), delta);
    // An actual decoder command and a loss report on one WHEP primary
    // terminate independently and target only the active Native encoding.
    assert!(tx.refresh.is_empty());
    // str0m 0.26 sets the common FIR media SSRC to its first target.
    // This malformed request must never reach the publisher.
    rx.peer
        .direct_api()
        .stream_rx_by_mid(peer_mid, None)
        .unwrap()
        .request_keyframe(Fir);
    dispatch(&mut viewer, &mut rx, &mut tx, &mut owner);
    assert!(tx.refresh.is_empty());
    let (last_primary, _, _) = viewer.transport.fabric_primary_progress(rx_mid).unwrap();
    let mut command = |last_primary| {
        let mut events = Default::default();
        let mut sink = PipelineSinkRef::new(&mut events, &viewer);
        viewer.handle_event(
            rx.clock.monotonic,
            Event::ScopedKeyframeRequested {
                scope: pulsebeam_rtc::MediaScope::new(replacement.id().into()),
                kind: pulsebeam_rtc::PictureRequest::Fir,
                last_primary,
            },
            &mut sink,
        );
        owner.poll_pictures(tx.clock.monotonic);
        for _ in 0..10 {
            tx.step(&mut owner, None);
        }
        tx.refresh.len()
    };
    assert_eq!(command(last_primary - 2), 0, "superseded before dispatch");
    assert_eq!(command(last_primary - 1), 1, "same decoder chain");
    assert_eq!(command(last_primary), 1, "suppressed command");
    assert_eq!(tx.refresh[0].kind, Fir);
    assert_eq!(tx.refresh[0].rid, Some("z".into()));

    // A real PLI interrupts slot 0 while the allocator is acquiring slot 2.
    select(&mut viewer, 5_000_000, 2);
    let switch = rx.clock.monotonic;
    let switch_due = viewer.drain_direct_rtp(switch).unwrap();
    assert_eq!(replacement.picture_demand(), 0x05);
    enqueue_delayed(&mut viewer, current);
    dispatch(&mut viewer, &mut rx, &mut tx, &mut owner);
    assert_eq!(tx.refresh.len(), 2);
    assert_eq!(tx.refresh[1].kind, Pli);
    assert_eq!(tx.refresh[1].rid, Some("z".into()));
    tx.refresh.clear();
    // Cancelling the upgrade must retain the PLI's timer, not start another.
    select(&mut viewer, 300_000, 0);
    let cancel = rx.clock.monotonic;
    let recover = viewer.drain_direct_rtp(cancel).unwrap();
    assert_eq!(replacement.picture_demand(), 0x01);
    assert!((switch_due..switch_due + (cancel - switch)).contains(&recover));

    // Refuse only the final protected fragment. As in the participant turn,
    // drain the fresh entry after the receipt but before polling RTC events.
    let mut head = key.clone();
    head.resize(800, 7);
    send(&mut tx, &mut owner, 905, 53, 42000, false, head);
    send(&mut tx, &mut owner, 905, 54, 42000, true, vec![0; 800]);
    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
    fabric::turn(&mut actor);
    for n in [4, 5] {
        assert_eq!(inbox.try_receive().unwrap().packet.position, n);
    }
    submit_ranked(&mut viewer, &mut rx, replacement.id(), true);
    submit_ranked(&mut viewer, &mut rx, replacement.id(), false);
    assert_eq!(rx.received.len(), 5);
    assert!(!rx.received[4].header.marker);
    send(&mut tx, &mut owner, 905, 55, 45000, true, key.clone());
    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
    fabric::turn(&mut actor);
    check(&inbox.try_receive().unwrap().packet, 6, 5, 0, 147000);
    receive(&mut viewer, &mut rx, replacement.id());
    assert_eq!(rx.received.len(), 6);
    let partial = &rx.received[4].header;
    let resumed = &rx.received[5].header;
    assert_eq!(
        resumed.sequence_number,
        partial.sequence_number.wrapping_add(2)
    );
    assert_eq!(resumed.timestamp.wrapping_sub(partial.timestamp), 3000);
    tx.clock.monotonic = origin + Duration::from_secs(2);
    tx.step(&mut owner, None);
    send(&mut tx, &mut owner, 905, 56, 48000, true, key.clone());
    send(&mut tx, &mut owner, 903, 65537, 93000, true, key.clone());
    pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
    fabric::turn(&mut actor);
    check(&inbox.try_receive().unwrap().packet, 7, 6, 2, 93000);
    viewer.drain_direct_rtp(Instant::now());
    assert_eq!(viewer.transport.connection_stats().queued_media_bytes, 0);
    assert!(inbox.try_receive().is_none());

    select(&mut viewer, 5_000_000, 2);
    let at = Instant::now();
    let deadline = viewer.drain_direct_rtp(at).unwrap();
    assert_eq!(replacement.picture_demand(), 0x05);
    viewer.revoke_direct_rtp(&replacement);
    install(&mut viewer);
    fabric::turn(&mut actor);
    let next = viewer.settle_direct_installs().next().unwrap();
    let later = at + Duration::from_millis(50);
    assert!(later < deadline);
    assert_eq!(viewer.drain_direct_rtp(later), Some(deadline));
    assert_eq!(next.picture_demand(), 0x05);
    assert_eq!(viewer.drain_direct_rtp(deadline), None);
    assert_eq!(
        next.picture_demand(),
        0x01,
        "only the pending upgrade expires"
    );

    // A repeated drain before reallocation preserves the healthy incumbent.
    assert_eq!(viewer.drain_direct_rtp(deadline), None);
    assert_eq!(next.picture_demand(), 1);
    // Even abundant bandwidth cannot immediately re-open a failed acquisition.
    select(&mut viewer, 5_000_000, 0);
    assert_eq!(viewer.drain_direct_rtp(deadline), None);
    assert_eq!(next.picture_demand(), 1);
    let retry = deadline + Duration::from_secs(1);
    viewer.transport.advance_clock(retry);
    select(&mut viewer, 5_000_000, 2);
    assert!(viewer.drain_direct_rtp(retry).is_some());
    assert_eq!(next.picture_demand(), 5);

    // Withdrawing allocation intent suspends this output, not its grant.
    viewer.downstream.video.configure(&Default::default());
    assert_eq!(viewer.drain_direct_rtp(retry), None);
    assert_eq!(next.picture_demand(), 0);
    viewer
        .downstream
        .video
        .bind_sdp_slot(rx_mid, publication_id);
    select(&mut viewer, 300_000, 0);
    assert!(viewer.drain_direct_rtp(retry).is_some());
    assert_eq!(next.picture_demand(), 1);

    let (before_pause, _, _) = viewer.transport.fabric_primary_progress(rx_mid).unwrap();
    assert!(
        viewer
            .direct_rtp
            .as_mut()
            .unwrap()
            .reset_dependencies(
                &Event::ScopedKeyframeRequested {
                    scope: pulsebeam_rtc::MediaScope::new(next.id().into()),
                    kind: pulsebeam_rtc::PictureRequest::Pli,
                    last_primary: before_pause,
                },
                retry,
            )
            .is_none(),
        "resume must acquire a new entry before acting on feedback"
    );

    // Startup, selection, reparenting and clock withdrawal are not loss.
    assert!(tx.refresh.is_empty());
    let lose_tail = |tx: &mut Pair, owner: &mut Connection, sequence, timestamp| {
        send(tx, owner, 903, sequence, timestamp, false, key.clone());
        // The next timestamp closes the missing end. A dependent picture
        // cannot re-open the interrupted chain.
        send(
            tx,
            owner,
            903,
            sequence + 1,
            timestamp + 3000,
            true,
            vec![0x10, 0x71, 0, 0, 0, 0, 0, 8],
        );
        owner.poll_pictures(tx.clock.monotonic);
        for _ in 0..20 {
            tx.step(owner, None);
        }
    };
    lose_tail(&mut tx, &mut owner, 65538, 96000);
    assert_eq!(tx.refresh.len(), 1);
    assert_eq!(tx.refresh[0].kind, str0m::media::KeyframeRequestKind::Pli);
    assert_eq!(tx.refresh[0].rid, Some("m".into()));
    send(&mut tx, &mut owner, 903, 65540, 102000, true, key.clone());
    lose_tail(&mut tx, &mut owner, 65541, 105000);
    assert_eq!(tx.refresh.len(), 1, "burst suppressed");
    tx.clock.monotonic += Duration::from_secs(1);
    owner.poll_pictures(tx.clock.monotonic);
    tx.step(&mut owner, None);
    tx.step(&mut owner, None);
    assert_eq!(tx.refresh.len(), 1, "no timer replay");
    send(&mut tx, &mut owner, 903, 65543, 111000, true, key.clone());
    lose_tail(&mut tx, &mut owner, 65544, 114000);
    assert_eq!(tx.refresh.len(), 2);
    assert_eq!(tx.refresh[1].rid, Some("m".into()));

    let mut retiring = Default::default();
    let mut sink = PipelineSinkRef::new(&mut retiring, &owner);
    for key in [PublicationLifetime(6), lifetime] {
        owner.apply(
            &mut sink,
            ParticipantEffect::TrackUnpublished { publication_id },
            key,
        );
        assert_eq!(source.is_live(), key != lifetime);
    }
    owner.apply(
        &mut sink,
        ParticipantEffect::TrackPublished { publication_id },
        lifetime,
    );
    assert!(
        spawned.try_recv().is_err(),
        "retired P cannot restart at N=0"
    );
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
        let caps = pulsebeam_endpoint::client::rtp::capabilities();
        let format = caps
            .codecs
            .iter()
            .filter_map(|cap| cap.format.as_ref())
            .find(|format| format.mime_type == mime)
            .unwrap();
        let configure = |config: &mut ConnectionConfig| {
            pulsebeam_endpoint::client::rtp::admission::initialize(
                &mut config.rtc.connection,
                &caps,
            )
            .unwrap();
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
            let mid = Mid::new("selected").unwrap();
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
                    "libwebrtc".into()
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
            let output = VideoOutput::Rtp(Mid::new(mid.as_str()).unwrap());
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
                            Some(pulsebeam_endpoint::client::ingress::RtpSourceEncoding {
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
            .checked_add(crate::fabric::KEYFRAME_DEBOUNCE)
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
        .client
        .slots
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
