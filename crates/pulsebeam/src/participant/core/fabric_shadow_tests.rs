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
};

use super::*;
use crate::{
    participant::{
        batcher::{AppendStatus, OwnedPacketQueue},
        event::test_utils::MockParticipantSink,
    },
    rtp::fabric_ingress::ExtensionForm,
};

struct PeerEgress<'a> {
    peer: &'a mut str0m::Rtc,
    local: SocketAddr,
    now: std::time::Instant,
}

impl NetworkEgress for PeerEgress<'_> {
    fn append_udp(&mut self, packets: &mut OwnedPacketQueue) -> AppendStatus {
        while let Some((remote, bytes)) = packets.pop_packet() {
            let received = Receive::new(Protocol::Udp, self.local, remote, &bytes).unwrap();
            self.peer
                .handle_input(str0m::Input::Receive(self.now, received))
                .unwrap();
        }
        AppendStatus::Drained
    }

    fn flush(&mut self) -> bool {
        true
    }
}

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
    data_received: Vec<str0m::channel::ChannelData>,
    native_control: Option<str0m::channel::ChannelId>,
    refresh: Vec<str0m::media::KeyframeRequest>,
    output_form: Option<pulsebeam_rtc::RtpExtensionForm>,
    rtp_loss: Option<RtpLoss>,
    #[cfg(feature = "transport-conformance")]
    udp: Option<ScopedTestUdp>,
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
        shard: &mut crate::shard::core::FabricRtpFixture,
        receive: impl FnMut(&[u8]),
    ) {
        let accepted = shard.flush_receiver_udp(&mut self.local);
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
    fn stage_receiver_handoff(&mut self, shard: &mut crate::shard::core::FabricRtpFixture) {
        for _ in 0..200 {
            self.step(shard.receiver(), None);
            if shard.receiver_handoff_staged() {
                shard.queue_receiver_datagrams();
                return;
            }
        }
        panic!("receiver did not stage a protected handoff");
    }

    fn step_receiver(&mut self, shard: &mut crate::shard::core::FabricRtpFixture) {
        let now = self.clock.monotonic;
        let (receiver, mut sink) = shard.receiver_with_sink();
        self.step_with_sink(receiver, None, &mut sink);
        #[cfg(feature = "transport-conformance")]
        if let Some(udp) = self.udp.as_mut() {
            udp.flush(shard, |bytes| {
                let received = Receive::new(Protocol::Udp, self.local, self.remote, bytes).unwrap();
                self.peer
                    .handle_input(str0m::Input::Receive(now.into(), received))
                    .unwrap();
            });
            return;
        }
        shard.submit_receiver(|offered| {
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
        self.step_with_sink(connection, observer, &mut MockParticipantSink::new());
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

    fn step_with_sink(
        &mut self,
        connection: &mut Connection,
        mut observer: Option<&mut super::super::transport::AuthenticatedIngressObserver<'_>>,
        sink: &mut impl ParticipantSink,
    ) {
        let now = self.clock.monotonic;
        connection.advance_rtc_clock(now, now);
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
                ShardId::new(0),
            );
        });
        for _ in 0..64 {
            let ingress = connection.transport.receive_pending(now);
            for _ in 0..64 {
                let output = if let Some(observer) = observer.as_deref_mut() {
                    connection.transport.poll_output(Some(observer))
                } else {
                    connection.poll_transport(now, sink)
                };
                match output {
                    TransportPollOutput::Event(event) => {
                        connection.handle_event(now, *event, sink);
                    }
                    TransportPollOutput::Transmit => {
                        connection.drain_network(&mut PeerEgress {
                            peer: &mut self.peer,
                            local: self.local,
                            now: now.into(),
                        });
                    }
                    TransportPollOutput::Timeout(_) => break,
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
        .enable_opus(kind == str0m::media::MediaKind::Audio)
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
                        name: name.into(),
                        clock_rate: 90_000,
                        channels: None,
                        fmtp,
                        feedback: ["transport-cc".into()].into(),
                    },
                    repair: false,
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
        use pulsebeam_core::dd;
        config = config.set_extension(
            13,
            str0m::rtp::Extension::with_serializer(dd::URI, dd::Serializer),
        );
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
            protocol: "pulsebeam.data.v1".into(),
            negotiated: Some(stream.get()),
            ordered: false,
            reliability: str0m::channel::Reliability::MaxRetransmits { retransmits: 0 },
        })
    });
    let signaling = native.then(crate::participant::signaling::native_signaling_config);
    let native_control = signaling.as_ref().map(|signaling| {
        changes.add_channel_with_config(str0m::channel::ChannelConfig {
            label: signaling.label.to_string(),
            protocol: signaling.protocol.to_string(),
            negotiated: Some(0),
            ordered: true,
            reliability: str0m::channel::Reliability::Reliable,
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
    let (mut accepted, answer, mut resources) =
        crate::control::Negotiator::new(vec![LocalCandidate::Udp(local)])
            .create_answer(
                offer.to_sdp_string(),
                crate::control::ufrag::test_credentials(),
                clock,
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
        resources.signaling_channel = Some(
            crate::participant::signaling::SignalingChannel::compile(&signaling),
        );
        accepted
            .connection
            .open_data_channel(clock.monotonic.into(), signaling)
            .unwrap();
    }
    let output_form = accepted
        .connection
        .rtp_egress_extension_form(mid.as_str(), None);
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
        scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-shadow").unwrap())
            .into(),
        participant_id,
        connection_id,
        profile: if native {
            SignalingProtocol::State
        } else if direction == str0m::media::Direction::SendOnly {
            SignalingProtocol::Whip
        } else {
            SignalingProtocol::Whep
        },
        authorization_expiry: None,
        rtc: accepted,
        resources,
    };
    let pair = Pair {
        peer,
        clock,
        local,
        remote,
        received: Vec::new(),
        data_received: Vec::new(),
        native_control,
        refresh: Vec::new(),
        output_form,
        rtp_loss: None,
        #[cfg(feature = "transport-conformance")]
        udp: None,
    };
    (
        (pair, config, mid, peer_mid, codec.payload_type, channel),
        answer,
    )
}

#[test]
fn native_data_match_activates_the_prepared_sctp_receiver_without_a_local_route() {
    exercise_native_data_v1(pulsebeam_proto::state::DataV1Delivery::Unreliable);
}

#[test]
fn reliable_native_data_uses_protected_admission_and_subscriber_expectation_control() {
    exercise_native_data_v1(pulsebeam_proto::state::DataV1Delivery::Reliable);
}

fn exercise_native_data_v1(delivery: pulsebeam_proto::state::DataV1Delivery) {
    use crate::shard::core::FabricRtpFixture;
    use pulsebeam_core::fabric::Profile;
    use pulsebeam_proto::{data_endpoint::FABRIC_PACKET, state as wire};
    use str0m::media::{Direction, MediaKind};

    let sid = NonZeroU16::new(2).unwrap();
    let reliable = delivery == wire::DataV1Delivery::Reliable;
    let (mut publisher, mut config, _, _, _, peer_channel) = endpoint_pair_with_control(
        MediaKind::Audio,
        Direction::SendOnly,
        false,
        Some(sid),
        reliable,
    );
    let (mut subscriber, mut receiver, _, _, _, subscriber_channel) = endpoint_pair_with_control(
        MediaKind::Audio,
        Direction::RecvOnly,
        false,
        Some(sid),
        reliable,
    );
    let now = super::native_data::unix_now();
    let mut control = fabric_native_control(&mut config, now, publisher.clock.monotonic);
    let mut subscriber_control =
        fabric_native_control(&mut receiver, now, subscriber.clock.monotonic);
    let mut shard = FabricRtpFixture::new(config, receiver, Profile::Data, None);
    let fabric = (!reliable).then(crate::fabric::channel);
    if let Some((fabric, _)) = &fabric {
        shard.set_fabric(fabric.clone());
    }
    publisher.connect(shard.publisher());
    subscriber.connect(shard.receiver());

    let spec = wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
        declaration: Some(wire::resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: "cursor".into(),
                kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                    capture_clock: None,
                    delivery: if reliable {
                        wire::DataDelivery::Ordered
                    } else {
                        wire::DataDelivery::Lossy
                    } as i32,
                    binding: Some(wire::TrackBinding {
                        transport: Some(wire::track_binding::Transport::SctpDataV1(
                            wire::SctpDataV1Parameters {
                                stream_id: Some(u32::from(sid.get())),
                                packet_format: FABRIC_PACKET,
                                channel_incarnation: 1,
                                rtp_ssrc: 1,
                                delivery: delivery as i32,
                            },
                        )),
                    }),
                })),
            },
        )),
    };
    control
        .apply_input(&super::native_data::tests::frame(
            1,
            wire::desired_state::Value::Present(Box::new(spec)),
        ))
        .unwrap();
    let work = control.take_preparation().unwrap().unwrap();
    let command = control
        .prepare_execution(&work, now, None, |_| None)
        .unwrap()
        .unwrap();
    control.command(command);
    let (owner, mut sink) = shard.publisher_with_sink();
    owner.begin_native_control_turn(publisher.clock.monotonic, &mut sink);
    let peer_channel = peer_channel.unwrap();
    for _ in 0..32 {
        let (owner, mut sink) = shard.publisher_with_sink();
        publisher.step_with_sink(owner, None, &mut sink);
    }
    assert!(publisher.peer.channel(peer_channel).is_some());
    assert!(shard.publisher().fabric_data.is_empty());
    let publication = |value| match value {
        wire::confirmed_state::Value::Owned(live) => Some(*live),
        _ => None,
    };
    assert!(fabric_confirmation(&mut control, shard.publisher(), None, publication).is_none());
    shard.flush_receiver_feedback_with_clock(|| publisher.clock.monotonic);
    let live = fabric_confirmation(&mut control, shard.publisher(), None, publication)
        .expect("shard acknowledged the publisher route");
    assert_eq!(live.execution(), wire::ExecutionStatus::Installed);
    assert!(live.data_v1_source.is_some_and(|source| source != 0));
    assert_eq!(shard.publisher().fabric_data.len(), usize::from(reliable));
    let id = PublicationKey::Data(live.track.as_ref().unwrap().publication_id.parse().unwrap());
    let track = shard.take_published_track(id).unwrap();
    assert_eq!(
        track.fabric_data_source().map(NonZeroU64::get),
        live.data_v1_source
    );
    let anchor = crate::route::fabric::DataPublisher {
        publication: id,
        connection: track.meta().connection_id,
        incarnation: track.fabric_data_source().unwrap(),
    };
    assert_eq!(shard.sample_data_publisher_anchor(anchor), Some(0));
    assert_eq!(
        shard.sample_data_publisher_anchor(crate::route::fabric::DataPublisher {
            incarnation: NonZeroU64::MAX,
            ..anchor
        }),
        None
    );
    assert_eq!(
        shard.sample_data_publisher_anchor(crate::route::fabric::DataPublisher {
            connection: crate::entity::ConnectionId::new(),
            ..anchor
        }),
        None
    );
    if let Some(fabric) = fabric {
        let (reference, _, _) = prepare_fabric_test_subscription(
            &mut shard,
            &mut subscriber_control,
            &mut subscriber,
            &track,
            sid,
            now,
            delivery,
        );
        let sctp = shard
            .publisher()
            .native_data
            .publication_installation(work.reference)
            .unwrap();
        let (_, _, _, source) = shard
            .publisher()
            .native_data_direct_source(work.reference)
            .unwrap();
        let scope = pulsebeam_rtc::BareRtp::new(
            1,
            pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
            pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
        )
        .unwrap();
        exercise_direct_data_match(
            &mut shard,
            &mut subscriber_control,
            &track,
            (&mut subscriber, subscriber_channel.unwrap(), reference),
            fabric,
            (source, sctp),
            |shard, sequence, bytes| {
                let mut wire = Vec::with_capacity(scope.wire_budget());
                assert!(scope.write(sequence, 10, true, bytes, &mut wire));
                assert!(
                    publisher
                        .peer
                        .channel(peer_channel)
                        .unwrap()
                        .write(true, &wire)
                        .unwrap()
                );
                for _ in 0..16 {
                    let (owner, mut sink) = shard.publisher_with_sink();
                    publisher.step_with_sink(owner, None, &mut sink);
                }
            },
        );
        assert_eq!(shard.sample_data_publisher_anchor(anchor), Some(65_536));
        return;
    }

    let publisher_probe =
        reliable.then(|| shard.install_peer_publisher_probe(anchor, Instant::now()));
    let subscriber_endpoint = install_fabric_test_subscription(
        &mut shard,
        &mut subscriber_control,
        &mut subscriber,
        &track,
        sid,
        now,
        delivery,
    );

    let now = publisher.clock.monotonic.max(subscriber.clock.monotonic);
    publisher.clock.monotonic = now;
    subscriber.clock.monotonic = now;
    use crate::participant::data_fabric::{R4, data_image};
    use pulsebeam_core::fabric::packet::Agreement;
    let data = data_image(&R4, None).unwrap();
    fn inner(bytes: &[u8]) -> &[u8] {
        Agreement::native_data(false)
            .decode(bytes)
            .unwrap()
            .into_payload()
    }
    assert!(
        publisher
            .peer
            .channel(peer_channel)
            .unwrap()
            .write(true, &data)
            .unwrap()
    );
    let mut admission = None;
    let mut expectation = None;
    let subscriber_channel = subscriber_channel.unwrap();
    for _ in 0..64 {
        let (owner, mut sink) = shard.publisher_with_sink();
        publisher.step_with_sink(owner, None, &mut sink);
        shard.flush_publisher_media(publisher.clock.monotonic);
        shard.fire_fabric_control_timers(publisher.clock.monotonic);
        subscriber.step(shard.receiver(), None);
        admission = admission.or_else(|| take_protected_data_control(&mut publisher));
        expectation = expectation.or_else(|| take_protected_data_control(&mut subscriber));
        if subscriber
            .data_received
            .iter()
            .any(|message| message.id == subscriber_channel)
            && (!reliable || (admission.is_some() && expectation.is_some()))
        {
            break;
        }
    }
    let mut payloads = subscriber
        .data_received
        .iter()
        .filter(|message| message.id == subscriber_channel);
    let received = payloads.next().expect("exact Fabric record");
    assert!(payloads.next().is_none());
    assert!(received.binary);
    assert_eq!(inner(&received.data), R4);
    assert_eq!(shard.sample_data_publisher_anchor(anchor), Some(1));
    if reliable {
        let admission = admission.expect("protected source admission ACK");
        let expectation = expectation.expect("protected child expectation");
        let unit = acknowledge_protected_expectation(
            &mut shard,
            &mut subscriber,
            subscriber_endpoint,
            admission,
            expectation,
        );
        use pulsebeam_proto::data_control::{RepairDemand, RepairStatus, subscriber_control};
        let missing = RepairDemand {
            unit: unit.unit,
            fragment_index: Some(0),
            request_id: 1,
        };
        let (_probe_link, route) = publisher_probe.unwrap();
        let peer_request = crate::route::fabric::local::RepairRequest {
            fragment: crate::route::fabric::local::RepairFragment {
                unit_seq: 3,
                index: 0,
            },
            id: NonZeroU64::MIN,
        };
        let mut peer_lookup = shard.probe_peer_publisher_lookup(
            route,
            crate::route::fabric::local::DataExpectation {
                unit_seq: 3,
                fragment_count: 2,
            },
            peer_request,
        );
        assert!(matches!(
            peer_lookup.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        write_protected_subscriber_feedback(
            &mut subscriber,
            subscriber_endpoint,
            subscriber_control::Record::RequestRepair(missing),
        );
        let original = (0..32)
            .find_map(|_| {
                let (owner, mut sink) = shard.receiver_with_sink();
                subscriber.step_with_sink(owner, None, &mut sink);
                let now = subscriber.clock.monotonic.max(publisher.clock.monotonic);
                shard.flush_receiver_feedback_with_clock(|| now);
                shard.fire_fabric_control_timers(now);
                let (owner, mut sink) = shard.publisher_with_sink();
                publisher.step_with_sink(owner, None, &mut sink);
                take_protected_original_request(&mut publisher, subscriber_endpoint.source)
            })
            .expect("source requests unseen fragment from exact publisher");
        assert_eq!(original.unit, unit.unit.and_then(|unit| unit.source));
        assert_eq!(original.fragment_index, Some(0));
        let first_fragment = crate::participant::data_fabric::r3_record();
        let first_image = data_image(&first_fragment, None).unwrap();
        assert!(
            publisher
                .peer
                .channel(peer_channel)
                .unwrap()
                .write(true, &first_image)
                .unwrap()
        );
        let mut repair_outcome = None;
        for _ in 0..32 {
            let (owner, mut sink) = shard.publisher_with_sink();
            publisher.step_with_sink(owner, None, &mut sink);
            shard.flush_publisher_media(publisher.clock.monotonic);
            subscriber.step(shard.receiver(), None);
            repair_outcome = repair_outcome
                .or_else(|| take_protected_repair_outcome(&mut subscriber, subscriber_endpoint));
            if repair_outcome.is_some()
                && subscriber.data_received.iter().any(|message| {
                    message.id == subscriber_channel && inner(&message.data) == first_fragment
                })
            {
                break;
            }
        }
        assert_eq!(
            subscriber
                .data_received
                .iter()
                .filter(|message| message.id == subscriber_channel)
                .map(|message| inner(&message.data))
                .collect::<Vec<_>>(),
            [R4.as_slice(), first_fragment.as_slice()]
        );
        assert_eq!(
            repair_outcome.expect("live arrival consumed pending demand"),
            pulsebeam_proto::data_control::RepairOutcome {
                demand: Some(missing),
                status: RepairStatus::HandedOff as i32
            }
        );
        assert!(take_protected_delivery(&mut publisher, subscriber_endpoint.source).is_none());
        assert_eq!(shard.sample_data_publisher_anchor(anchor), Some(2));
        let cached = RepairDemand {
            fragment_index: Some(1),
            request_id: 2,
            ..missing
        };
        write_protected_subscriber_feedback(
            &mut subscriber,
            subscriber_endpoint,
            subscriber_control::Record::RequestRepair(cached),
        );
        write_protected_subscriber_feedback(
            &mut subscriber,
            subscriber_endpoint,
            subscriber_control::Record::RequestRepair(cached),
        );
        let mut outcome = None;
        for _ in 0..32 {
            let (owner, mut sink) = shard.receiver_with_sink();
            subscriber.step_with_sink(owner, None, &mut sink);
            let now = subscriber.clock.monotonic.max(publisher.clock.monotonic);
            shard.flush_receiver_feedback_with_clock(|| now);
            shard.fire_fabric_control_timers(now);
            if let Some(next) = take_protected_repair_outcome(&mut subscriber, subscriber_endpoint)
            {
                assert!(outcome.replace(next).is_none());
            }
        }
        assert_eq!(
            outcome,
            Some(pulsebeam_proto::data_control::RepairOutcome {
                demand: Some(cached),
                status: RepairStatus::HandedOff as i32
            })
        );
        assert_eq!(
            subscriber
                .data_received
                .iter()
                .filter(|message| message.id == subscriber_channel)
                .map(|message| inner(&message.data))
                .collect::<Vec<_>>(),
            [R4.as_slice(), first_fragment.as_slice(), R4.as_slice()]
        );
        assert_protected_receipt_ack(&mut shard, &mut subscriber, subscriber_endpoint, unit);
        let mut reported = None;
        for _ in 0..32 {
            let now = publisher.clock.monotonic.max(subscriber.clock.monotonic);
            shard.fire_fabric_control_timers(now);
            let (owner, mut sink) = shard.publisher_with_sink();
            publisher.step_with_sink(owner, None, &mut sink);
            if let Some(delivery) =
                take_protected_delivery(&mut publisher, subscriber_endpoint.source)
            {
                assert!(
                    reported.replace(delivery).is_none(),
                    "replayed receipt did not create another delivery outcome"
                );
            }
        }
        let report = reported.expect("delivery reported to the exact publisher lease");
        assert_eq!(report.expectation, Some(unit));
        assert_eq!(
            report.outcome,
            pulsebeam_proto::data_control::ControlOutcome::Confirmed as i32
        );
        let after_retry = (Instant::now() + std::time::Duration::from_millis(101))
            .max(publisher.clock.monotonic)
            .max(subscriber.clock.monotonic);
        shard.fire_fabric_control_timers(after_retry);
        let located = peer_lookup.try_recv().unwrap().unwrap();
        assert_eq!(located.sequence, 1);
        assert!(
            matches!(located.lookup.as_ref(), crate::route::fabric::relay::PeerRepairLookup::Publisher(lookup) if lookup.request == peer_request)
        );
    }
}

fn exercise_direct_data_match(
    shard: &mut crate::shard::core::FabricRtpFixture,
    subscriber_control: &mut crate::control::native::fixture::NativeControl,
    track: &crate::track::Track,
    (subscriber, subscriber_channel, reference): (&mut Pair, str0m::channel::ChannelId, u64),
    (fabric, driver): (crate::fabric::Control, crate::fabric::Driver),
    (source, foreign): (
        crate::fabric::Source,
        pulsebeam_rtc::DataChannelInstallation,
    ),
    mut send: impl FnMut(&mut crate::shard::core::FabricRtpFixture, u16, &[u8]),
) {
    let id = track.id();
    let channel = foreign.channel();
    let local = shard
        .receiver()
        .native_receivers
        .channel_installation(reference)
        .unwrap();
    assert_eq!(foreign.channel(), local.channel());
    assert_ne!(foreign, local);
    // No packed receiving route or DATA control receipt is needed for install.
    use crate::route::fabric::{
        local::Emission,
        subscriber::{Interests, Target},
    };
    use pulsebeam_runtime::rt::{EndpointWakes, ManagedService};
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    let mut service = ManagedService::without_socket(driver);
    let mut turn = || {
        assert!(
            pin!(&mut service)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    };
    let mut interests = Interests::default();
    let target = Target {
        connection: shard.receiver().connection_id,
        receiver: Some(reference),
    };
    let mut change = interests.replace(id, &[target].into());
    let grant = change.opened.pop().unwrap();
    let wakes = EndpointWakes::new(std::num::NonZeroUsize::MIN);
    let wrong_incarnation = if track.fabric_data_source() == Some(NonZeroU64::MIN) {
        NonZeroU64::MAX
    } else {
        NonZeroU64::MIN
    };
    let wrong = fabric.data_publisher(id, wrong_incarnation, None).unwrap();
    assert!(!shard.receiver().install_direct_rtp(
        &fabric,
        &wrong.source(),
        Emission::data(false),
        None,
        grant.clone(),
        &wakes,
    ));
    assert!(shard.receiver().install_direct_rtp(
        &fabric,
        &source,
        Emission::data(false),
        None,
        grant.clone(),
        &wakes,
    ));
    assert_eq!(shard.receiver().take_direct_install_reports().count(), 0);
    turn();
    let report = shard
        .receiver()
        .take_direct_install_reports()
        .next()
        .unwrap();
    assert_eq!(report.state, crate::fabric::InstallState::Installed);
    use pulsebeam_proto::state as wire;
    let installed = fabric_confirmation(
        subscriber_control,
        shard.receiver(),
        Some(track),
        |state| match state {
            wire::confirmed_state::Value::LogicalSubscription(value)
                if value.execution.is_some() =>
            {
                Some(*value)
            }
            _ => None,
        },
    )
    .expect("the exact match acknowledges the prepared subscription");
    assert!(matches!(
        installed.execution,
        Some(wire::logical_subscription_state::Execution::Installed(_))
    ));
    assert!(shard.receiver().fabric_data.is_empty());
    let (owner, mut sink) = shard.receiver_with_sink();
    for _ in 0..2 {
        owner.advance_native_source(&mut sink);
    }
    assert!(!owner.native_receivers.contains_source(id));
    let payload: &[u8] = b"opaque";
    send(shard, u16::MAX, payload);
    turn();
    shard.receiver().drain_direct_rtp(Instant::now());
    subscriber.data_received.clear();
    for _ in 0..16 {
        subscriber.step(shard.receiver(), None);
    }
    let message = subscriber
        .data_received
        .iter()
        .find(|message| message.id == subscriber_channel)
        .unwrap();
    let wire = pulsebeam_rtc::BareRtp::new(
        2,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
    )
    .unwrap();
    let received = wire.parse(&message.data).unwrap();
    assert_eq!(
        (
            received.sequence(),
            received.timestamp(),
            received.marker(),
            received.payload()
        ),
        (u16::MAX, 10, true, payload)
    );
    subscriber.data_received.clear();
    send(shard, 0, payload);
    turn();
    assert_eq!(interests.replace(id, &Default::default()).closed.len(), 1);
    shard.receiver().drain_direct_rtp(Instant::now());
    assert!(!report.authority.is_live());
    let retire = subscriber_control.retirement_command(reference).unwrap();
    shard.receiver().retire_closed_direct_rtp(&grant);
    subscriber_control.command(retire);
    let (owner, mut sink) = shard.receiver_with_sink();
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
    for _ in 0..128 {
        let (owner, mut sink) = shard.receiver_with_sink();
        subscriber.step_with_sink(owner, None, &mut sink);
        if !owner.native_receivers.receivers.contains_key(&reference) {
            break;
        }
    }
    assert!(
        !shard
            .receiver()
            .native_receivers
            .receivers
            .contains_key(&reference)
    );
    assert!(shard.receiver().disconnect_reason.is_none());
    assert!(
        !subscriber
            .data_received
            .iter()
            .any(|message| message.id == subscriber_channel)
    );
}

fn take_protected_data_control(
    pair: &mut Pair,
) -> Option<pulsebeam_proto::state::NativeDataControl> {
    let channel = pair.native_control?;
    let (index, control) = pair
        .data_received
        .iter()
        .enumerate()
        .find_map(|(index, message)| {
            if message.id != channel || !message.binary {
                return None;
            }
            pulsebeam_proto::state::codec::decode_data_control_frame(&message.data)?
                .ok()
                .map(|control| (index, control))
        })?;
    pair.data_received.remove(index);
    Some(control)
}

fn take_protected_original_request(
    pair: &mut Pair,
    source: NonZeroU64,
) -> Option<pulsebeam_proto::data_control::OriginalDemand> {
    use pulsebeam_proto::{
        data_control::{
            self, PublisherBinding, PublisherObservation, publisher_observation::Record,
        },
        state::native_data_control::Endpoint,
    };
    while let Some(frame) = take_protected_data_control(pair) {
        let Some(Endpoint::Publisher(frame)) = frame.endpoint else {
            panic!("publisher control role")
        };
        assert_eq!(frame.owned, 1);
        let observation = data_control::decode::<PublisherObservation>(
            PublisherBinding { source },
            &frame.record,
        )
        .unwrap();
        if let Some(Record::RequestOriginal(demand)) = observation.record {
            return Some(demand);
        }
    }
    None
}

fn take_protected_repair_outcome(
    pair: &mut Pair,
    endpoint: pulsebeam_proto::data_control::SubscriberBinding,
) -> Option<pulsebeam_proto::data_control::RepairOutcome> {
    use pulsebeam_proto::{
        data_control::{self, SubscriberObservation, subscriber_observation::Record},
        state::native_data_control::Endpoint,
    };
    while let Some(frame) = take_protected_data_control(pair) {
        let Some(Endpoint::Subscriber(frame)) = frame.endpoint else {
            panic!("subscriber control role")
        };
        assert_eq!(frame.owned, 1);
        let observation =
            data_control::decode::<SubscriberObservation>(endpoint, &frame.record).unwrap();
        if let Some(Record::Repair(result)) = observation.record {
            return Some(result);
        }
    }
    None
}

fn take_protected_delivery(
    pair: &mut Pair,
    source: NonZeroU64,
) -> Option<pulsebeam_proto::data_control::DeliveryOutcome> {
    use pulsebeam_proto::{
        data_control::{
            self, PublisherBinding, PublisherObservation, publisher_observation::Record,
        },
        state::native_data_control::Endpoint,
    };
    while let Some(frame) = take_protected_data_control(pair) {
        let Some(Endpoint::Publisher(frame)) = frame.endpoint else {
            panic!("publisher control role")
        };
        assert_eq!(frame.owned, 1);
        let observation = data_control::decode::<PublisherObservation>(
            PublisherBinding { source },
            &frame.record,
        )
        .unwrap();
        if let Some(Record::Delivery(report)) = observation.record {
            return Some(report);
        }
    }
    None
}

fn acknowledge_protected_expectation(
    shard: &mut crate::shard::core::FabricRtpFixture,
    subscriber: &mut Pair,
    endpoint: pulsebeam_proto::data_control::SubscriberBinding,
    admission: pulsebeam_proto::state::NativeDataControl,
    expectation: pulsebeam_proto::state::NativeDataControl,
) -> pulsebeam_proto::data_control::Expectation {
    use pulsebeam_proto::{
        data_control::{
            self, BranchUnit, ControlOutcome, Expectation, ExpectationOutcome, PublisherBinding,
            PublisherObservation, SourceUnit, SubscriberObservation, publisher_observation,
            subscriber_control, subscriber_observation,
        },
        state::native_data_control::Endpoint,
    };

    let source = SourceUnit {
        source_incarnation: endpoint.source.get(),
        unit_seq: Some(3),
    };
    let Some(Endpoint::Publisher(admission)) = admission.endpoint else {
        panic!("publisher admission")
    };
    assert_eq!(admission.owned, 1);
    assert_eq!(
        data_control::decode::<PublisherObservation>(
            PublisherBinding {
                source: endpoint.source
            },
            &admission.record
        )
        .unwrap()
        .record,
        Some(publisher_observation::Record::Admission(source))
    );
    let Some(Endpoint::Subscriber(expectation)) = expectation.endpoint else {
        panic!("subscriber expectation")
    };
    assert_eq!(expectation.owned, 1);
    let unit = Expectation {
        unit: Some(BranchUnit {
            source: Some(source),
            branch_incarnation: endpoint.branch.get(),
        }),
        fragment_count: 2,
    };
    assert_eq!(
        data_control::decode::<SubscriberObservation>(endpoint, &expectation.record)
            .unwrap()
            .record,
        Some(subscriber_observation::Record::Expectation(unit))
    );
    assert!(shard.has_fabric_control_work());
    write_protected_subscriber_feedback(
        subscriber,
        endpoint,
        subscriber_control::Record::ExpectationOutcome(ExpectationOutcome {
            expectation: Some(unit),
            outcome: ControlOutcome::Confirmed as i32,
        }),
    );
    for _ in 0..32 {
        let (owner, mut sink) = shard.receiver_with_sink();
        subscriber.step_with_sink(owner, None, &mut sink);
        shard.flush_receiver_feedback_with_clock(|| subscriber.clock.monotonic);
        shard.fire_fabric_control_timers(subscriber.clock.monotonic);
        if !shard.has_fabric_control_work() {
            break;
        }
    }
    assert!(
        !shard.has_fabric_control_work(),
        "protected exact ACK settled the branch retry"
    );
    unit
}

fn write_protected_subscriber_feedback(
    subscriber: &mut Pair,
    endpoint: pulsebeam_proto::data_control::SubscriberBinding,
    feedback: pulsebeam_proto::data_control::subscriber_control::Record,
) {
    use pulsebeam_proto::{
        data_control::{self, SubscriberControl},
        state::{NativeDataControl, OwnedDataControl, codec, native_data_control::Endpoint},
    };
    let record = data_control::encode(
        endpoint,
        &SubscriberControl {
            record: Some(feedback),
        },
    )
    .unwrap();
    let bytes = codec::encode_data_control(&NativeDataControl {
        endpoint: Some(Endpoint::Subscriber(OwnedDataControl { owned: 1, record })),
    })
    .unwrap();
    assert!(
        subscriber
            .peer
            .channel(subscriber.native_control.unwrap())
            .unwrap()
            .write(true, &bytes)
            .unwrap()
    );
}

fn assert_protected_receipt_ack(
    shard: &mut crate::shard::core::FabricRtpFixture,
    subscriber: &mut Pair,
    endpoint: pulsebeam_proto::data_control::SubscriberBinding,
    unit: pulsebeam_proto::data_control::Expectation,
) {
    use pulsebeam_proto::{
        data_control::{self, SubscriberObservation, subscriber_control, subscriber_observation},
        state::native_data_control::Endpoint,
    };
    for _ in 0..2 {
        write_protected_subscriber_feedback(
            subscriber,
            endpoint,
            subscriber_control::Record::AssemblyReceipt(unit),
        );
        let mut ack = None;
        for _ in 0..32 {
            let (owner, mut sink) = shard.receiver_with_sink();
            subscriber.step_with_sink(owner, None, &mut sink);
            shard.flush_receiver_feedback_with_clock(|| subscriber.clock.monotonic);
            if let Some(control) = take_protected_data_control(subscriber) {
                ack = Some(control);
                break;
            }
        }
        let Some(Endpoint::Subscriber(frame)) =
            ack.expect("acknowledged assembly receipt").endpoint
        else {
            panic!("exact receipt role")
        };
        assert_eq!(frame.owned, 1);
        assert_eq!(
            data_control::decode::<SubscriberObservation>(endpoint, &frame.record)
                .unwrap()
                .record,
            Some(subscriber_observation::Record::ReceiptAck(unit))
        );
    }
}

fn fabric_native_control(
    config: &mut ConnectionConfig,
    now: u64,
    rtc_now: Instant,
) -> crate::control::native::fixture::NativeControl {
    fabric_native_control_with_capabilities(config, now, rtc_now, None)
}

fn fabric_native_control_with_capabilities(
    config: &mut ConnectionConfig,
    now: u64,
    rtc_now: Instant,
    capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
) -> crate::control::native::fixture::NativeControl {
    use crate::control::native::fixture::NativeControl;
    let expiry = now.checked_add(60).unwrap();
    let (mut control, handoff) = NativeControl::new(
        config.participant_id,
        config.connection_id,
        config.scope.room.unwrap(),
        capabilities,
        expiry,
    );
    config.authorization_expiry =
        Some(pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(expiry));
    config.resources.native_handoff = Some(handoff);
    control.set_cid(crate::media::ChannelId::from_value(0), rtc_now);
    control
}

fn fabric_confirmation<T>(
    control: &mut crate::control::native::fixture::NativeControl,
    owner: &mut Connection,
    source: Option<&crate::track::Track>,
    pick: impl Fn(pulsebeam_proto::state::confirmed_state::Value) -> Option<T>,
) -> Option<T> {
    use pulsebeam_proto::state::{codec, resource_key};
    for _ in 0..32 {
        control
            .service_with_lookup(|id| source.filter(|track| track.id() == id), |_| source)
            .unwrap();
        let handoff = owner.native_handoff.as_mut().unwrap();
        let output = handoff.output()?;
        let batch = codec::decode_server(&output.bytes).unwrap();
        assert!(
            handoff.progress(crate::participant::signaling::SignalingProgress {
                sequence: output.sequence,
                cid: output.cid,
                at: Instant::now(),
            })
        );
        for record in batch.records {
            if record.key.and_then(|key| key.key) == Some(resource_key::Key::Owned(1))
                && let Some(value) = record
                    .confirmed
                    .and_then(|confirmed| confirmed.value)
                    .and_then(&pick)
            {
                return Some(value);
            }
        }
    }
    panic!("control output did not quiesce");
}

fn prepare_fabric_test_subscription(
    shard: &mut crate::shard::core::FabricRtpFixture,
    control: &mut crate::control::native::fixture::NativeControl,
    subscriber: &mut Pair,
    track: &crate::track::Track,
    stream: NonZeroU16,
    now: u64,
    delivery: pulsebeam_proto::state::DataV1Delivery,
) -> (u64, u64, pulsebeam_proto::state::TrackBinding) {
    use pulsebeam_proto::{data_endpoint::FABRIC_PACKET, state as wire};
    let meta = track.meta();
    let spec = wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
        declaration: Some(wire::resource_spec::Declaration::LogicalSubscription(
            wire::LogicalSubscriptionSpec {
                source: Some(wire::LogicalSourceAddress {
                    room: meta.room.room.to_string(),
                    participant_id: meta.origin.to_string(),
                    kind: wire::TrackKind::Data as i32,
                    track_id: meta.track_id.unwrap().to_string(),
                }),
            },
        )),
    };
    control
        .apply_input(&super::native_data::tests::frame(
            1,
            wire::desired_state::Value::Present(Box::new(spec)),
        ))
        .unwrap();
    let logical = |value| match value {
        wire::confirmed_state::Value::LogicalSubscription(logical) if logical.data_v1.is_some() => {
            Some(*logical)
        }
        _ => None,
    };
    let offer = fabric_confirmation(control, shard.receiver(), Some(track), logical)
        .expect("one explicit subscriber offer");
    assert_eq!(
        offer.data_v1.as_ref().map(|offer| offer.source),
        track.fabric_data_source().map(NonZeroU64::get)
    );
    let binding = wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::SctpDataV1(
            wire::SctpDataV1Parameters {
                stream_id: Some(u32::from(stream.get())),
                packet_format: FABRIC_PACKET,
                channel_incarnation: 2,
                rtp_ssrc: 2,
                delivery: delivery as i32,
            },
        )),
    };
    let report = wire::ClientStateBatch {
        records: vec![wire::ClientStateRecord {
            owned: 1,
            desired: None,
            execution: Some(wire::ExecutionReport {
                revision: 2,
                outcome: Some(wire::execution_report::Outcome::LogicalReceiver(
                    wire::LogicalReceiverReport {
                        source_revision: offer.source_revision,
                        outcome: Some(wire::logical_receiver_report::Outcome::Prepared(
                            binding.clone(),
                        )),
                    },
                )),
            }),
        }],
        ..Default::default()
    };
    assert!(
        control
            .receive_input(&wire::codec::encode_client(&report).unwrap(), now)
            .unwrap()
            .is_empty()
    );
    let work = control.take_preparation().unwrap().unwrap();
    let command = control
        .prepare_execution(&work, now, None, |_| {
            Some(crate::control::native::ResolvedSource {
                track,
                publisher: &meta.origin,
            })
        })
        .unwrap()
        .unwrap();
    control.command(command);
    let (owner, mut sink) = shard.receiver_with_sink();
    owner.begin_native_control_turn(subscriber.clock.monotonic, &mut sink);
    for _ in 0..32 {
        let (owner, mut sink) = shard.receiver_with_sink();
        subscriber.step_with_sink(owner, None, &mut sink);
    }
    shard.flush_receiver_feedback();
    assert!(
        fabric_confirmation(control, shard.receiver(), Some(track), logical)
            .is_none_or(|state| state.execution.is_none())
    );
    assert!(shard.receiver().fabric_data.is_empty());

    (work.reference, offer.source_revision, binding)
}

fn install_fabric_test_subscription(
    shard: &mut crate::shard::core::FabricRtpFixture,
    control: &mut crate::control::native::fixture::NativeControl,
    subscriber: &mut Pair,
    track: &crate::track::Track,
    stream: NonZeroU16,
    now: u64,
    delivery: pulsebeam_proto::state::DataV1Delivery,
) -> pulsebeam_proto::data_control::SubscriberBinding {
    use pulsebeam_proto::state as wire;
    let (reference, source_revision, binding) =
        prepare_fabric_test_subscription(shard, control, subscriber, track, stream, now, delivery);
    let logical = |value| match value {
        wire::confirmed_state::Value::LogicalSubscription(logical) if logical.data_v1.is_some() => {
            Some(*logical)
        }
        _ => None,
    };
    shard.apply_data_subscription_plan(track, reference);
    let (owner, mut sink) = shard.receiver_with_sink();
    for _ in 0..8 {
        if !owner.advance_native_source(&mut sink) {
            break;
        }
    }
    shard.flush_receiver_feedback();
    let installed = fabric_confirmation(control, shard.receiver(), Some(track), logical)
        .expect("shard acknowledged the subscriber route");
    assert_eq!(installed.source_revision, source_revision);
    assert_eq!(
        installed.execution,
        Some(wire::logical_subscription_state::Execution::Installed(
            binding
        ))
    );
    assert_eq!(shard.receiver().fabric_data.len(), 1);
    installed.data_v1.unwrap().endpoint().unwrap()
}

#[test]
fn protected_sctp_data_uses_the_bound_pt99_route_and_preserves_each_message() {
    use crate::shard::core::FabricRtpFixture;
    use pulsebeam_core::fabric::Profile;
    use pulsebeam_proto::{
        data_endpoint::FABRIC_PACKET,
        state::{DataV1Delivery, SctpDataV1Parameters},
    };
    use str0m::media::{Direction, MediaKind};

    use crate::participant::data_fabric::{R4, data_image, r3_record};
    use pulsebeam_core::fabric::packet::Agreement;
    let r3 = r3_record();
    let sid = NonZeroU16::new(2).unwrap();
    let (mut publisher, pub_config, _, _, _, pub_channel) =
        endpoint_pair(MediaKind::Audio, Direction::SendOnly, false, Some(sid));
    let (mut subscriber, sub_config, _, _, _, sub_channel) =
        endpoint_pair(MediaKind::Audio, Direction::RecvOnly, false, Some(sid));
    let pub_channel = pub_channel.unwrap();
    let sub_channel = sub_channel.unwrap();
    let mut shard = FabricRtpFixture::new(pub_config, sub_config, Profile::Data, None);
    let parameters = SctpDataV1Parameters {
        stream_id: Some(u32::from(sid.get())),
        packet_format: FABRIC_PACKET,
        channel_incarnation: 1,
        rtp_ssrc: 1,
        delivery: DataV1Delivery::Unreliable as i32,
    };
    assert!(matches!(
        shard
            .publisher()
            .transport
            .install_fabric_data(SctpDataV1Parameters {
                packet_format: 2,
                ..parameters
            }),
        Err(pulsebeam_rtc::WriteError::InvalidState)
    ));
    let ingress = shard
        .publisher()
        .transport
        .install_fabric_data(parameters)
        .unwrap();
    let egress = shard
        .receiver()
        .transport
        .install_fabric_data(parameters)
        .unwrap();
    shard.attach_data(parameters, ingress, egress);
    publisher.connect(shard.publisher());
    subscriber.connect(shard.receiver());
    for _ in 0..2_000 {
        if publisher.peer.channel(pub_channel).is_some()
            && subscriber.peer.channel(sub_channel).is_some()
            && shard.publisher().transport.supports_fabric_data(ingress)
            && shard.receiver().transport.supports_fabric_data(egress)
        {
            break;
        }
        publisher.step(shard.publisher(), None);
        subscriber.step(shard.receiver(), None);
    }
    assert!(shard.publisher().transport.supports_fabric_data(ingress));
    assert!(shard.receiver().transport.supports_fabric_data(egress));
    let step_publisher = |pair: &mut Pair, shard: &mut FabricRtpFixture| {
        let (connection, mut events) = shard.publisher_with_sink();
        pair.step_with_sink(connection, None, &mut events);
        shard.flush_publisher_media(pair.clock.monotonic);
    };
    // A valid packet descriptor cannot be forwarded over an unqualified path.
    let dd = data_image(&R4, Some(&[0xc0, 0, 0])).unwrap();
    let data = data_image(&R4, None).unwrap();
    for (binary, bytes) in [
        (false, data.as_slice()),
        (true, b"".as_slice()),
        (true, R4.as_slice()),
        (true, dd.as_slice()),
    ] {
        assert!(
            publisher
                .peer
                .channel(pub_channel)
                .unwrap()
                .write(binary, bytes)
                .unwrap()
        );
    }
    for _ in 0..32 {
        step_publisher(&mut publisher, &mut shard);
        subscriber.step(shard.receiver(), None);
    }
    assert!(subscriber.data_received.is_empty());

    for bytes in [R4.as_slice(), r3.as_slice()] {
        let image = data_image(bytes, None).unwrap();
        assert!(
            publisher
                .peer
                .channel(pub_channel)
                .unwrap()
                .write(true, &image)
                .unwrap()
        );
        for _ in 0..256 {
            step_publisher(&mut publisher, &mut shard);
            subscriber.step(shard.receiver(), None);
            if !subscriber.data_received.is_empty() {
                break;
            }
        }
        let mut delivered = subscriber.data_received.drain(..);
        let message = delivered
            .next()
            .expect("authenticated DATA reached the exact branch");
        assert_eq!(message.id, sub_channel);
        assert!(message.binary);
        let received = Agreement::native_data(false).decode(&message.data).unwrap();
        assert_eq!(received.payload(), bytes);
        assert!(delivered.next().is_none());
    }
}

#[test]
fn authenticated_opus_observes_the_source_clock_and_fences_retired_media() {
    let (mut pair, config, mid, peer_mid, payload_type) = media_pair(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::SendOnly,
        false,
    );
    let mut sink = MockParticipantSink::new();
    let mut connection = Connection::new(config, ShardId::new(0), 8);
    pair.connect(&mut connection);
    assert!(
        connection
            .transport
            .sdp_fabric_receive_binding(mid)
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
            RtpIngressShadow::bind_whole(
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
        if !sink.publish_track_calls.is_empty() {
            break;
        }
    }
    let (_, publication_id) = connection.upstream.slot_for_mid(mid).unwrap();
    assert_eq!(sink.publish_track_calls, [publication_id]);
    let fanout = slotmap::SlotMap::<TrackHandle, ()>::with_key().insert(());
    connection.apply(
        ParticipantEffect::TrackPublished { publication_id },
        Some(fanout),
    );
    assert!(
        connection
            .prepare_whip_rtp_ingress(publication_id, fanout)
            .is_none()
    );
    connection.authorization_expiry = Some(
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(native_data::unix_now() + 60),
    );
    let (authorized, qualified) = connection
        .prepare_whip_rtp_ingress(publication_id, fanout)
        .unwrap();
    assert_eq!(authorized.id, publication_id);
    let ingress = ingress.unwrap();
    assert_eq!(qualified.primary_ssrc(), ingress.primary_ssrc());
    assert!(connection.attach_fabric_media_shadow(publication_id, ingress));
    write(&mut pair, 60, &[0xf8, 0xff, 0xfe]);
    for _ in 0..200 {
        pair.step_with_sink(&mut connection, None, &mut sink);
        if connection
            .media_ingress
            .values()
            .any(|shadow| shadow.observation.is_some())
        {
            break;
        }
    }
    let shadow = connection.media_ingress.values().next().unwrap();
    let observation = shadow.observation.unwrap();
    assert!(matches!(
        observation,
        Observation::Media {
            first: true,
            wan_plaintext_bytes: 15,
            ..
        }
    ));

    let fenced = crate::shard::router::FabricSourceHandle::allocate().unwrap();
    let shadow = connection.media_ingress.values_mut().next().unwrap();
    shadow.publisher_source = Some(fenced);
    shadow.observation = None;
    connection.fenced_fabric_sources.insert(fenced);
    assert!(!connection.fabric_source_authorized(fenced));
    write(&mut pair, 80, &[0xf8, 0xff, 0xfe]);
    for _ in 0..200 {
        pair.step_with_sink(&mut connection, None, &mut sink);
    }
    assert!(
        connection
            .media_ingress
            .values()
            .all(|shadow| shadow.observation.is_none())
    );
}

#[test]
fn authenticated_large_primary_and_rtx_fan_out_and_receiver_refresh_reaches_the_publisher() {
    use crate::rtp::fabric_egress::{
        CaptureClock, EndpointHints, OutputLeg, SenderLeg, SourceMetadata, Vad, timeline,
    };
    use crate::shard::{core::FabricRtpFixture, worker::ShardFrame};
    use pulsebeam_core::fabric::{Profile, wan::Window};
    use str0m::media::{Direction, KeyframeRequestKind, MediaKind};

    let (mut tx, tx_config, tx_leg, tx_mid, tx_pt) =
        media_pair(MediaKind::Video, Direction::SendOnly, true);
    let (mut rx, rx_config, mid, rx_mid, _) =
        media_pair(MediaKind::Video, Direction::RecvOnly, true);
    let (ssrc, repair) = {
        let mut direct = tx.peer.direct_api();
        let stream = direct.stream_tx_by_mid(tx_mid, None).unwrap();
        (stream.ssrc(), stream.rtx().expect("negotiated RTX"))
    };
    let mut shard =
        FabricRtpFixture::new(tx_config, rx_config, Profile::H264, NonZeroU32::new(*ssrc));
    tx.connect(shard.publisher());
    rx.connect(shard.receiver());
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
            shard.publisher(),
            Some(&mut |packet: AuthenticatedRtp<'_>| {
                assert_eq!(packet.primary_ssrc, *ssrc);
                let mut shadow = RtpIngressShadow::bind_whole(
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
                assert_eq!(
                    shadow.observe(packet.arrival, packet),
                    Ok(Observation::Media {
                        sequence: 99,
                        first: true,
                        wan_plaintext_bytes: 1162,
                    })
                );
                ingress = Some(shadow);
            }),
        );
        if ingress.is_some() {
            break;
        }
    }
    let (_, publication) = shard.publisher().upstream.slot_for_mid(tx_leg).unwrap();
    shard.use_negotiated_publication(publication, NonZeroU32::new(*ssrc));
    assert!(shard.attach_publisher_ingress(ingress.unwrap()));
    let form = match rx.output_form.unwrap() {
        pulsebeam_rtc::RtpExtensionForm::OneByte => ExtensionForm::OneByte,
        pulsebeam_rtc::RtpExtensionForm::TwoByte => ExtensionForm::TwoByte,
        pulsebeam_rtc::RtpExtensionForm::Mixed => ExtensionForm::Mixed,
    };
    let hints = EndpointHints::new(Profile::H264, form, &[]).unwrap();
    let leg = SenderLeg::new(
        OutputLeg {
            mid,
            primary: None,
            max_wire_bytes: 1200,
        },
        hints,
        timeline::Timeline::new(500, 1500, 90_000, 64).unwrap(),
    );
    assert!(shard.bind_output(
        leg,
        SourceMetadata {
            vad: Vad::On,
            capture: CaptureClock::Unmapped,
            same_topology: true,
        }
    ));
    let mut mailbox = shard.bind_publisher_mailbox(tx.clock.monotonic);
    send(&mut tx, 100, &bytes);
    for _ in 0..200 {
        let (owner, mut sink) = shard.publisher_with_sink();
        tx.step_with_sink(owner, None, &mut sink);
        if shard.flush_publisher_media(tx.clock.monotonic) > 0 {
            break;
        }
    }
    rx.clock.monotonic = tx.clock.monotonic;
    for _ in 0..200 {
        rx.step_receiver(&mut shard);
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
        let (owner, mut sink) = shard.publisher_with_sink();
        tx.step_with_sink(owner, None, &mut sink);
        shard.flush_publisher_media(tx.clock.monotonic);
        rx.step_receiver(&mut shard);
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

    let frames: Vec<_> = std::iter::from_fn(|| mailbox.take_frame()).collect();
    assert_eq!(frames.len(), 3);
    let window =
        Window::from_tuple([3, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 6, 7, 8], 0).unwrap();
    let mut large_positions = Vec::new();
    for frame in frames {
        let ShardFrame::Fabric(offer) = frame.packet else {
            panic!("expected the typed shard mailbox, not a legacy image");
        };
        let expected = match offer.sequence {
            100 => &bytes,
            101 => &lost,
            102 => continue,
            other => panic!("unexpected source position {other}"),
        };
        large_positions.push(offer.sequence);
        assert_eq!(offer.packet.payload(), expected);
        assert_eq!(offer.packet.remaining_hops(), 7);
        let mut image = [0; 1162];
        assert_eq!(
            window.write(offer.sequence, &offer.packet, &mut image),
            Ok(1162)
        );
        assert_eq!(image[0..2], [0x80, 0xe6]);
        let (position, decoded) = window.decode(&image).unwrap();
        assert_eq!(position, offer.sequence);
        assert!(decoded.same_content(&offer.packet.arrival_view(7).unwrap()));
        assert_eq!(decoded.remaining_hops(), 6);
    }
    assert_eq!(large_positions, [100, 101]);

    rx.peer
        .direct_api()
        .stream_rx_by_mid(rx_mid, None)
        .unwrap()
        .request_keyframe(KeyframeRequestKind::Pli);
    tx.refresh.clear();
    for _ in 0..250 {
        rx.step_receiver(&mut shard);
        shard.flush_receiver_feedback();
        tx.step(shard.publisher(), None);
        if !tx.refresh.is_empty() {
            break;
        }
    }
    assert_eq!(tx.refresh.len(), 1);
    assert_eq!(tx.refresh[0].mid, tx_mid);
    assert_eq!(tx.refresh[0].kind, KeyframeRequestKind::Pli);
}

#[test]
fn filtered_fabric_dd_retries_overbudget_entry_and_rebootstraps_after_feedback() {
    use str0m::media::{Direction, MediaKind};

    prove_filtered_dd_switch(media_pair(MediaKind::Video, Direction::RecvOnly, true));
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn filtered_fabric_dd_switch_on_installed_fid_and_nonfragmenting_socket() {
    use str0m::media::{Direction, MediaKind};

    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut options = pulsebeam_udp::BindOptions::new(addr);
    options.nonfragmenting_max_datagram_bytes = NonZeroU16::new(1_216);
    let local = pulsebeam_udp::bind(options)
        .await
        .unwrap()
        .activate()
        .unwrap();
    assert_eq!(
        local.nonfragmenting_max_datagram_bytes(),
        NonZeroU16::new(1_216)
    );
    let remote = std::net::UdpSocket::bind(addr).unwrap();
    remote.set_nonblocking(true).unwrap();
    let ((mut peer, config, mid, peer_mid, pt, _), answer) = endpoint_pair_at(
        MediaKind::Video,
        Direction::RecvOnly,
        true,
        None,
        false,
        None,
        [local.local_addr(), remote.local_addr().unwrap()],
    );
    let [primary, repair] = crate::stock_rtc::answer_fid(&answer, mid.as_str());
    peer.udp = Some(ScopedTestUdp {
        local,
        remote,
        primary,
        repair: Some(repair),
        received_primary: 0,
        peak: 0,
    });
    prove_filtered_dd_switch((peer, config, mid, peer_mid, pt));
    decode_stock_h264_on_participant_udp(true).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn dd_free_h264_repairs_at_exact_protected_ceiling_on_participant_udp() {
    decode_stock_h264_on_participant_udp(false).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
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
        publisher
            .step(
                endpoint.now,
                endpoint.shard.publisher(),
                &mut MockParticipantSink::new(),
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
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn stock_opus_decodes_across_capped_whip_and_whep_udp() {
    use crate::rtp::fabric_egress::{CaptureClock, EndpointHints, OutputLeg, Vad, timeline};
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
        publisher
            .step(
                endpoint.now,
                endpoint.shard.publisher(),
                &mut MockParticipantSink::new(),
                Some(&mut |packet: AuthenticatedRtp<'_>| {
                    assert_eq!(packet.primary_ssrc, primary.get());
                    let negotiated = packet.binding();
                    let form = if negotiated.allow_mixed_extensions {
                        ExtensionForm::Mixed
                    } else {
                        ExtensionForm::OneByte
                    };
                    binding = Some(
                        RtpIngressShadow::bind_whole(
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
    let (_, publication) = endpoint
        .shard
        .publisher()
        .upstream
        .slot_for_mid(mid)
        .unwrap();
    endpoint.shard.use_negotiated_publication(publication, None);
    assert!(
        endpoint
            .shard
            .attach_publisher_ingress(binding.expect("authenticated Opus ingress binding"))
    );
    assert!(endpoint.shard.bind_output(
        SenderLeg::new(
            OutputLeg {
                mid: endpoint.mid,
                primary: None,
                max_wire_bytes: usize::from(PUBLISHER_WIRE_BYTES),
            },
            EndpointHints::new(Profile::Opus, endpoint.form, &[]).unwrap(),
            timeline::Timeline::new(500, 1500, 48_000, 64).unwrap(),
        ),
        SourceMetadata {
            vad: Vad::On,
            capture: CaptureClock::Unmapped,
            same_topology: true,
        },
    ));
    let endpoint_original_ssrc = endpoint.udp.primary;
    let mut input = None;
    let mut output = None;
    let mut audio = None;
    let mut offered = 0;
    for _ in 0..20 {
        publisher
            .step(
                endpoint.now,
                endpoint.shard.publisher(),
                &mut MockParticipantSink::new(),
                None,
                |_| true,
            )
            .await;
        endpoint.step(NativeMediaEndpoint::deliver);
    }
    publisher.native.push_opus(opus.clone(), 1920);
    for _ in 0..400 {
        let (owner, mut sink) = endpoint.shard.publisher_with_sink();
        publisher
            .step(endpoint.now, owner, &mut sink, None, |bytes| {
                if let Some((ssrc, _)) = fixture_rtp(bytes) {
                    assert_eq!(ssrc, primary.get());
                    assert!(input.replace(bytes.len()).is_none());
                }
                true
            })
            .await;
        offered += endpoint.shard.flush_publisher_media(endpoint.now);
        endpoint.step(|native, bytes| {
            if let Some((ssrc, sequence)) = fixture_rtp(bytes) {
                assert_eq!(ssrc, endpoint_original_ssrc);
                assert_eq!(sequence, 500);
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
        let recv = endpoint.shard.receiver().transport.connection_stats();
        panic!("stock Opus did not reach fresh decode: publisher={input:?} Fabric offers={offered} receiver={output:?} receiver RTC={recv:?}");
    });
    assert_eq!(input, Some(usize::from(PUBLISHER_WIRE_BYTES)));
    assert!(
        (1_217..=usize::from(PUBLISHER_WIRE_BYTES)).contains(&output.unwrap()),
        "Opus delivery must fit the protected UDP ceiling"
    );
    assert_eq!(endpoint.udp.received_primary, 1);
    assert_eq!(audio.ssrc, endpoint.udp.primary);
    assert_eq!(audio.rtp_timestamp, 1500);
    assert_eq!(audio.data, opus);
    assert_decoded_stock_opus(audio.data, audio.rtp_timestamp);
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn stock_h264_repairs_and_refreshes_on_capped_udp_without_primary_growth() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::H264, false).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn stock_h264_crosses_shard_mailbox_and_repairs_subscriber_loss() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::H264, true).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn stock_av1_repairs_and_refreshes_on_capped_udp_without_primary_growth() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::Av1, false).await;
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn stock_av1_crosses_shard_mailbox_and_decodes_without_primary_growth() {
    prove_stock_video_on_capped_udp(pulsebeam_core::fabric::Profile::Av1, true).await;
}

#[cfg(feature = "transport-conformance")]
async fn prove_stock_video_on_capped_udp(
    profile: pulsebeam_core::fabric::Profile,
    cross_shard: bool,
) {
    use crate::rtp::fabric_egress::{CaptureClock, EndpointHints, OutputLeg, Vad, timeline};
    use crate::stock_rtc::{
        LoopbackMedia, NativeMediaEndpoint, assert_decoded_stock_av1_keyframe,
        assert_decoded_stock_keyframe,
    };
    use pulsebeam_core::fabric::Profile;

    type Push = fn(&NativeMediaEndpoint);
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
    let mut endpoint = NativeParticipantUdp::connect_with_topology(
        receiver_media,
        Some(config),
        1_216,
        cross_shard,
    )
    .await;
    assert!(publisher.native.dd_id.is_none() && endpoint.native.dd_id.is_none());
    publisher.ingress_shard = endpoint.shard.publisher_shard();
    let mut binding = None;
    let mut publisher_repair = None;
    let mut initialized = false;
    let mut probe_wire_rtp = 0;
    let mut probe_auth_rtp = 0;
    let mut probe_payloads = Vec::new();
    push(&publisher.native);
    for _ in 0..200 {
        publisher
            .step(
                endpoint.now,
                endpoint.shard.publisher(),
                &mut MockParticipantSink::new(),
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
                            RtpIngressShadow::bind_whole(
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
                    if cross_shard && !packet.is_repair && !packet.wire_payload().is_empty() {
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
    let (_, publication) = endpoint
        .shard
        .publisher()
        .upstream
        .slot_for_mid(mid)
        .unwrap();
    endpoint
        .shard
        .use_negotiated_publication(publication, Some(primary));
    assert!(endpoint.shard.attach_publisher_ingress_with_clock(
        binding.unwrap(),
        endpoint.now,
        pulsebeam_clock::time::GlobalInstant::from_nanos(10_000_000_000),
    ));
    let fid = [endpoint.udp.primary, endpoint.udp.repair.unwrap()];
    assert!(
        endpoint.shard.bind_output(
            SenderLeg::new(
                OutputLeg {
                    mid: endpoint.mid,
                    primary: None,
                    max_wire_bytes: 1_216,
                },
                EndpointHints::new(profile, endpoint.form, &[]).unwrap(),
                timeline::Timeline::new(500, 1500, 90_000, 64).unwrap(),
            )
            .with_answer_fid(fid),
            SourceMetadata {
                vad: Vad::On,
                capture: CaptureClock::Unmapped,
                same_topology: true
            },
        )
    );
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Recovery {
        Direct,
        PublisherLoss,
        SubscriberLoss,
        Refresh,
    }
    let mut first_output = 500_u16;
    let mut previous_timestamp = None;
    let cases: &[_] = if cross_shard && profile == Profile::H264 {
        &[Recovery::SubscriberLoss]
    } else if cross_shard {
        &[Recovery::Direct]
    } else {
        &[
            Recovery::PublisherLoss,
            Recovery::SubscriberLoss,
            Recovery::Refresh,
        ]
    };
    for &recovery in cases {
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
        push(&publisher.native);
        let mut decoded = None;
        for _ in 0..1_000 {
            let (owner, mut sink) = endpoint.shard.publisher_with_sink();
            publisher
                .step(endpoint.now, owner, &mut sink, None, |bytes| {
                    input.receive(bytes)
                })
                .await;
            endpoint.shard.flush_publisher_media(endpoint.now);
            if cross_shard {
                endpoint.shard.deliver_shard_fabric(endpoint.now, |packet| {
                    let header = packet.header();
                    assert_eq!(header.profile, profile);
                    crossed_payloads.push((
                        header.sequence,
                        packet.payload().to_vec(),
                        packet.source_protected_bytes(),
                    ));
                });
            }
            endpoint.step(|native, bytes| {
                if output.receive(bytes) {
                    native.deliver(bytes);
                }
            });
            if !cross_shard {
                endpoint
                    .shard
                    .flush_receiver_feedback_with_clock(|| endpoint.now);
            }
            if let Some(frame) = endpoint.native.try_next_video() {
                decoded = Some(frame);
                break;
            }
        }
        let frame = decoded.unwrap_or_else(|| {
            let input_rtc = endpoint.shard.publisher().transport.connection_stats();
            let output_rtc = endpoint.shard.receiver().transport.connection_stats();
            panic!(
                "no reassembled {profile:?} after publisher/participant UDP: {recovery:?}, input={input:?}, output={output:?}, input_rtc={input_rtc:?}, output_rtc={output_rtc:?}, shard packets={}, peak feedback={}/{}",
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
        if cross_shard {
            assert_eq!(crossed_payloads.len(), input.primary_sizes.len());
            for ((sequence, payload, protected), expected_payload) in
                crossed_payloads.iter().zip(&probe_payloads)
            {
                let sequence = u16::try_from(sequence & u32::from(u16::MAX)).unwrap();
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
        endpoint
            .shard
            .flush_receiver_feedback_with_clock(|| endpoint.now);
        let (owner, mut sink) = endpoint.shard.publisher_with_sink();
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
    pulsebeam_rtc::SdpAnswer,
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
                    net::ReceiveTime {
                        monotonic: now.into(),
                        wall: SystemTime::UNIX_EPOCH,
                    },
                    capabilities,
                )
                .unwrap();
            negotiated = Some((accepted.answer.clone(), accepted.session.clone(), resources));
            accepted
        },
    );
    let (answer, session, resources) = negotiated.unwrap();
    (stock, answer, session, resources)
}

#[cfg(feature = "transport-conformance")]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn maximum_native_data_packet_crosses_capped_dtls13_udp() {
    use crate::stock_rtc::{FixtureDataEvent, PeerFixture, maximum_data_packet};
    use pulsebeam_rtc::{
        DataChannelEvent, DataMessage, Event, NetworkInput, Output, TransmitTarget,
    };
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
    assert_eq!(
        stock.native_sctp_dtls_parameters(),
        (Some(0xfefc), Some(0x1302))
    );
    let mut now = stock.at();
    let (mut rtc, native, data) = stock.into_native_data_endpoint();
    let mut client = bind_capped_fixture_udp(native.remote).await;
    let client_addr = client.local_addr();

    // Qualify the complete envelope in both directions on the exact local pair.
    // These probes do not enter either DTLS association.
    let probe = [0x5a; 1_216];
    send_capped_fixture_udp(&mut edge, client_addr, &probe);
    send_capped_fixture_udp(&mut client, edge_addr, &probe);
    receive_capped_fixture_udp(&mut edge, client_addr, 1, |bytes| assert_eq!(bytes, probe)).await;
    receive_capped_fixture_udp(&mut client, edge_addr, 1, |bytes| assert_eq!(bytes, probe)).await;

    let record = maximum_data_packet();
    use pulsebeam_core::fabric::{
        Profile,
        packet::{Agreement, Offer},
    };
    let offer = Offer::current(Profile::Data, 0x000c);
    let packet = Agreement::negotiate(Profile::Data, offer, offer)
        .unwrap()
        .decode(&record)
        .unwrap();
    assert_eq!(
        packet.payload().len(),
        pulsebeam_proto::data_record::MAX_RECORD_BYTES
    );
    assert_eq!(
        data.send(DataChannelMessage {
            kind: DataChannelMessageKind::Binary,
            bytes: record.to_vec(),
        }),
        DataChannelSendResult::Sent
    );
    rtc.send_data(
        now,
        channel,
        DataMessage::Binary(bytes::Bytes::copy_from_slice(&record)),
    )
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
                    channel: received,
                    message: DataMessage::Binary(payload),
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
        while let Some(event) = data.try_next_event() {
            if let NativeDataEvent::Message(message) = event {
                assert_eq!(message.kind, DataChannelMessageKind::Binary);
                assert_eq!(message.bytes, record);
                assert!(!std::mem::replace(&mut native_received, true));
            }
        }
        if edge_received && native_received {
            assert!(
                [native_peak, edge_peak]
                    .into_iter()
                    .all(|bytes| matches!(bytes, 1_206 | 1_210)),
                "maximum protected DATA writes on the qualified local pair: {native_peak}, {edge_peak}"
            );
            return;
        }
    }
    panic!("maximum DATA record did not arrive on both sides of the capped pair");
}

#[cfg(feature = "transport-conformance")]
struct NativePublisherUdp {
    local: pulsebeam_udp::UdpSocket,
    remote: pulsebeam_udp::UdpSocket,
    native: crate::stock_rtc::NativeMediaEndpoint,
    ingress_shard: ShardId,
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
        let (stock, answer, session, resources) =
            native_loopback_admission(local.local_addr(), media);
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
            scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-shadow").unwrap())
                .into(),
            participant_id: entity::ParticipantId::new("native-publisher").unwrap(),
            connection_id: entity::ConnectionId::new(),
            profile: SignalingProtocol::Whip,
            authorization_expiry: None,
            rtc: pulsebeam_rtc::AcceptedConnection {
                connection,
                answer,
                session,
            },
            resources,
        };
        (
            Self {
                local,
                remote,
                native,
                ingress_shard: ShardId::new(0),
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
        sink: &mut impl ParticipantSink,
        mut observer: Option<&mut super::super::transport::AuthenticatedIngressObserver<'_>>,
        mut receive: impl FnMut(&[u8]) -> bool,
    ) {
        publisher.advance_rtc_clock(now, now);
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
                self.ingress_shard,
            );
        })
        .await;
        for _ in 0..64 {
            let ingress = publisher.transport.receive_pending(now);
            for _ in 0..64 {
                let output = if let Some(observer) = observer.as_deref_mut() {
                    publisher.transport.poll_output(Some(observer))
                } else {
                    publisher.poll_transport(now, sink)
                };
                match output {
                    TransportPollOutput::Event(event) => publisher.handle_event(now, *event, sink),
                    TransportPollOutput::Transmit => publisher.drain_network(self),
                    TransportPollOutput::Timeout(_) => break,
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
impl NetworkEgress for NativePublisherUdp {
    fn append_udp(&mut self, packets: &mut OwnedPacketQueue) -> AppendStatus {
        while let Some((destination, bytes)) = packets.pop_packet() {
            assert_eq!(destination, self.remote.local_addr());
            send_capped_fixture_udp(&mut self.local, destination, &bytes);
            self.feedback_sent += 1;
        }
        AppendStatus::Drained
    }

    fn flush(&mut self) -> bool {
        true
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
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), async {
        let mut count = 0;
        while count < expected {
            socket.readable().await.unwrap();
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
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("capped loopback UDP receive: {error}"),
            }
        }
        assert_eq!(count, expected);
    })
    .await
    .expect("loopback socket receives every accepted datagram");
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
    shard: crate::shard::core::FabricRtpFixture,
    native: crate::stock_rtc::NativeMediaEndpoint,
    udp: ScopedTestUdp,
    now: Instant,
    mid: Mid,
    form: ExtensionForm,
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
        cross_shard: bool,
    ) -> Self {
        use crate::shard::core::FabricRtpFixture;
        use crate::stock_rtc::LoopbackMedia;
        use pulsebeam_core::{dd::evidence::DecodeTarget, fabric::Profile};
        use str0m::media::{Direction, MediaKind};
        let (profile, kind, target) = match media {
            LoopbackMedia::Opus => (Profile::Opus, MediaKind::Audio, None),
            LoopbackMedia::H264 => (Profile::H264, MediaKind::Video, None),
            LoopbackMedia::FilteredH264 => (Profile::H264, MediaKind::Video, DecodeTarget::new(0)),
            LoopbackMedia::Av1 => (Profile::Av1, MediaKind::Video, None),
            LoopbackMedia::OpusPublisher
            | LoopbackMedia::H264Publisher
            | LoopbackMedia::Av1Publisher => {
                panic!("the participant UDP endpoint must receive")
            }
        };
        let local = bind_fixture_udp(SocketAddr::from(([127, 0, 0, 1], 0)), cap).await;
        let local_addr = local.local_addr();
        let (stock, answer, session, resources) = native_loopback_admission(local_addr, media);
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
        let form = match stock
            .connection
            .rtp_egress_extension_form(mid.as_str(), None)
            .unwrap()
        {
            pulsebeam_rtc::RtpExtensionForm::OneByte => ExtensionForm::OneByte,
            pulsebeam_rtc::RtpExtensionForm::TwoByte => ExtensionForm::TwoByte,
            pulsebeam_rtc::RtpExtensionForm::Mixed => ExtensionForm::Mixed,
        };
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
            scope: entity::ProjectRoomKey::fixture(entity::RoomId::new("fabric-shadow").unwrap())
                .into(),
            participant_id: entity::ParticipantId::new("native-receiver").unwrap(),
            connection_id: entity::ConnectionId::new(),
            profile: SignalingProtocol::Whep,
            authorization_expiry: None,
            rtc: pulsebeam_rtc::AcceptedConnection {
                connection,
                answer,
                session,
            },
            resources,
        };
        let mut shard = if cross_shard {
            assert!(target.is_none() && control_peer.is_none());
            FabricRtpFixture::across_shards(publisher_config, receiver_config, profile, now)
        } else {
            FabricRtpFixture::with_selection(
                publisher_config,
                receiver_config,
                profile,
                None,
                target,
            )
        };
        if let Some(mut peer) = control_peer {
            peer.connect(shard.publisher());
            now = now.max(peer.clock.monotonic);
        }
        now = now
            .max(shard.publisher().transport.clock())
            .max(shard.receiver().transport.clock());
        Self {
            shard,
            native,
            udp,
            now,
            mid,
            form,
            feedback_peak: 0,
        }
    }

    fn step(&mut self, mut deliver: impl FnMut(&crate::stock_rtc::NativeMediaEndpoint, &[u8])) {
        let clock = net::ReceiveTime {
            monotonic: self.now,
            wall: SystemTime::UNIX_EPOCH,
        };
        let (receiver, mut sink) = self.shard.receiver_with_sink();
        receiver.advance_rtc_clock(self.now, self.now);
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
                ShardId::new(0),
            );
        });
        let _ = receiver.transport.receive_pending(self.now);
        for _ in 0..64 {
            match receiver.poll_transport(self.now, &mut sink) {
                TransportPollOutput::Event(e) => receiver.handle_event(self.now, *e, &mut sink),
                TransportPollOutput::Closed(reason) => panic!("Native receiver closed: {reason:?}"),
                TransportPollOutput::Transmit
                | TransportPollOutput::Pending
                | TransportPollOutput::Timeout(_) => break,
            }
        }
        self.udp
            .flush(&mut self.shard, |bytes| deliver(&self.native, bytes));
        self.now = self.now.checked_add(Duration::from_millis(1)).unwrap();
    }
}

#[cfg(feature = "transport-conformance")]
async fn decode_stock_h264_on_participant_udp(filtered: bool) {
    use crate::rtp::fabric_egress::{
        CaptureClock, EndpointHints, Mapping, OutputLeg, Vad, timeline,
    };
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
    let packets: Vec<(Box<[u8]>, bool)> = if filtered {
        let mut source = crate::stock_rtc::PeerFixture::connected_video_with_rfc8888();
        assert!(matches!(
            source.native_media_srtp_profile(&source.sender_mid),
            Some(0x0007 | 0x0008)
        ));
        source
            .send_stock_h264_keyframe_with_sizes()
            .into_iter()
            .map(|(rtp, _)| (rtp.payload.as_ref().into(), rtp.header.marker))
            .collect()
    } else {
        // Repacketize the stock encoder's unchanged access unit rather than
        // adding bytes to make the Native packetizer fill the writer's budget.
        let world = pulsebeam_rtc_simulation::SimulationWorld::acquire();
        let unit = crate::stock_rtc::stock_h264_keyframe_720p(&world, false);
        pulsebeam_core::h264::Packetizer::new(PAYLOAD_CAP)
            .packetize(&unit.data)
            .into_iter()
            .map(|chunk| (chunk.payload.into_boxed_slice(), chunk.end_of_frame))
            .collect()
    };
    let media = if filtered {
        LoopbackMedia::FilteredH264
    } else {
        LoopbackMedia::H264
    };
    let mut endpoint = NativeParticipantUdp::connect_with_cap(media, None, WIRE_CAP).await;
    let fid = [endpoint.udp.primary, endpoint.udp.repair.unwrap()];
    let mid = endpoint.mid;
    let form = endpoint.form;
    const FIRST_OUTPUT_SEQUENCE: u16 = 500;
    assert_eq!(endpoint.native.dd_id.is_some(), filtered);
    let mapping = endpoint.native.dd_id.map(|id| Mapping {
        id,
        uri: dd::URI,
        attributes: None,
    });
    let leg = SenderLeg::new(
        OutputLeg {
            mid,
            primary: None,
            max_wire_bytes: usize::from(WIRE_CAP),
        },
        EndpointHints::new(Profile::H264, form, mapping.as_slice()).unwrap(),
        timeline::Timeline::new(FIRST_OUTPUT_SEQUENCE, 1500, 90_000, 64).unwrap(),
    );
    let mut leg = if filtered {
        leg.with_dependency_descriptors(0)
    } else {
        leg.with_answer_fid(fid)
    };
    let source = SourceMetadata {
        vad: Vad::On,
        capture: CaptureClock::Unmapped,
        same_topology: true,
    };
    let mut sequence = 0_u32;
    let mut first_frame = None;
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
                    let index = usize::from(sequence - FIRST_OUTPUT_SEQUENCE);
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
    let frames = if filtered { 2 } else { 1 };
    for (input_frame, timestamp) in [(0, 90_000), (1, 99_000)].into_iter().take(frames) {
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
        }
        let mut writer = DependencyDescriptorWriter::new();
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
                    sequence,
                    timestamp,
                },
                dd.as_slice(),
                payload.clone(),
            )
            .unwrap();
            endpoint
                .shard
                .offer(endpoint.now, endpoint.now, u64::from(sequence), packet);
            endpoint.shard.write(endpoint.now, &mut leg, source);
            sequence += 1;
            for _ in 0..200 {
                step(&mut endpoint);
                if endpoint.udp.received_primary >= usize::try_from(sequence).unwrap() {
                    break;
                }
            }
            assert_eq!(
                endpoint.udp.received_primary,
                usize::try_from(sequence).unwrap()
            );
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
                crate::stock_rtc::assert_decoded_stock_keyframe(&frame);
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

fn prove_filtered_dd_switch(
    (mut rx, receiver_config, mid, rx_mid, _): (Pair, ConnectionConfig, Mid, str0m::media::Mid, u8),
) {
    use crate::rtp::fabric_egress::{
        AdmissionError, CaptureClock, EndpointHints, Mapping, OutputLeg, SenderLeg, SourceMetadata,
        Vad, timeline,
    };
    use crate::shard::core::FabricRtpFixture;
    use pulsebeam_core::dd::{
        self, DependencyDescriptorReader, DependencyDescriptorWriter, RawDependencyDescriptor,
        RenderResolution, evidence::DecodeTarget,
    };
    use pulsebeam_core::fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile};
    use str0m::media::{Direction, KeyframeRequestKind, MediaKind};

    let (mut tx, publisher_config, _, _, _) =
        media_pair(MediaKind::Video, Direction::SendOnly, true);
    let mut shard = FabricRtpFixture::with_selection(
        publisher_config,
        receiver_config,
        Profile::H264,
        None,
        DecodeTarget::new(0),
    );
    tx.connect(shard.publisher());
    rx.connect(shard.receiver());
    let form = match rx.output_form.unwrap() {
        pulsebeam_rtc::RtpExtensionForm::OneByte => ExtensionForm::OneByte,
        pulsebeam_rtc::RtpExtensionForm::TwoByte => ExtensionForm::TwoByte,
        pulsebeam_rtc::RtpExtensionForm::Mixed => ExtensionForm::Mixed,
    };
    let endpoint = EndpointHints::new(
        Profile::H264,
        form,
        &[Mapping {
            id: 13,
            uri: dd::URI,
            attributes: None,
        }],
    )
    .unwrap();
    let mut leg = SenderLeg::new(
        OutputLeg {
            mid,
            primary: None,
            max_wire_bytes: 32,
        },
        endpoint,
        timeline::Timeline::new(500, 1500, 90_000, 64).unwrap(),
    )
    .with_dependency_descriptors(u16::MAX);
    let source = SourceMetadata {
        vad: Vad::On,
        capture: CaptureClock::Unmapped,
        same_topology: true,
    };
    let mut reader = DependencyDescriptorReader::new();
    // Appendix A HF1 through HF4 descriptor and marker trace. Payloads on
    // the two larger fragments need only be opaque to the forwarding path.
    let payloads: [&[u8]; 4] = [
        &[
            0x67, 0x42, 0xc0, 0x0a, 0xda, 0x10, 0x9b, 0x01, 0x10, 0, 0, 3, 0, 0x10, 0, 0, 3, 3,
            0xc8, 0xf1, 0x22, 0x6a,
        ],
        &[0x68, 0xce, 0x0f, 0xc8],
        &[0x7c; 1100],
        &[0x45; 1018],
    ];
    let descriptors: [&[u8]; 4] = [
        &[0x80, 0, 0, 0x80, 0, 0x3b, 0x40, 0],
        &[0, 0, 0],
        &[0, 0, 0],
        &[0x40, 0, 0],
    ];
    let packet = |sequence, timestamp, marker, raw: &[u8], payload: &[u8]| {
        FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker,
                sequence,
                timestamp,
            },
            &[Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: raw,
            }],
            Box::from(payload),
        )
        .unwrap()
    };
    for (index, (raw, payload)) in descriptors.into_iter().zip(payloads).enumerate() {
        let marker = index == 3;
        let sequence = u32::try_from(index).unwrap();
        let now = rx.clock.monotonic.max(tx.clock.monotonic);
        rx.clock.monotonic = now;
        if index == 1 {
            use crate::rtp::fabric_egress::OutputEvidence;
            use dd::{evidence::SourceContext, output::Mode};
            let mut context = SourceContext::default();
            let qualified = context.observe(0, Some(descriptors[0])).unwrap().unwrap();
            let replacement = packet(0, 180_000, false, descriptors[0], payloads[0]);
            let image = replacement
                .arrival_view(replacement.remaining_hops())
                .unwrap();
            let scope = pulsebeam_rtc::MediaScope::new(std::num::NonZeroU128::MAX);
            let previous = leg.projected_epoch().unwrap();
            leg.set_wire_budget(32);
            assert_eq!(
                shard.receiver().queue_fabric_rtp(
                    &mut leg,
                    scope,
                    source,
                    (
                        0,
                        &image,
                        OutputEvidence {
                            mode: Mode::Filtered(0),
                            entry: true,
                            reset_after: Some(0),
                            dd: Some((0, qualified)),
                            output_position: 0,
                            marker: false,
                            ingress: None,
                            capture: None,
                            sender_ntp: None,
                        }
                    ),
                    now,
                ),
                Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::RtpTooLarge)),
            );
            assert_eq!(leg.projected_epoch(), Some(previous));
            leg.set_wire_budget(1200);
            // The next packet is a reference in the committed, now-tested
            // structure, not an attachment that could bootstrap it again.
        }
        let packet = packet(sequence, 90_000, marker, raw, payload);
        shard.offer(now, now, u64::from(sequence), packet);
        if index == 0 {
            assert_eq!(
                shard.try_write(now, &mut leg, source),
                Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::RtpTooLarge))
            );
            assert_eq!(
                shard.receiver().transport.fabric_primary_progress(mid),
                None
            );
            leg.set_wire_budget(1200);
        }
        shard.write(now, &mut leg, source);
        for _ in 0..200 {
            rx.step_receiver(&mut shard);
            if rx.received.len() > index {
                break;
            }
        }
        let received = &rx.received[index];
        assert_eq!(
            received.header.sequence_number,
            500 + u16::try_from(index).unwrap()
        );
        assert_eq!(received.header.marker, marker);
        assert_eq!(received.payload.as_ref(), payload);
        let raw = received
            .header
            .ext_vals
            .user_values
            .get::<RawDependencyDescriptor>()
            .unwrap();
        let qualified = reader.read(&raw.0).unwrap();
        assert_eq!(qualified.frame_number, u16::MAX);
        assert_eq!(reader.active_decode_targets(), 1);
        assert_eq!(qualified.active_decode_targets, (index == 0).then_some(1));
        assert_eq!(qualified.attached_structure.is_some(), index == 0);
        assert_eq!(qualified.start_of_frame, index == 0);
        assert_eq!(qualified.end_of_frame, marker);
    }

    let now = rx.clock.monotonic;
    shard.offer(
        now,
        now,
        4,
        packet(4, 93_000, true, &[0xc0, 0, 1], b"queued before loss"),
    );
    rx.peer
        .direct_api()
        .stream_rx_by_mid(rx_mid, None)
        .unwrap()
        .request_keyframe(KeyframeRequestKind::Pli);
    for _ in 0..250 {
        rx.step_receiver(&mut shard);
        shard.flush_receiver_feedback();
    }
    let now = rx.clock.monotonic;
    assert_eq!(shard.try_write(now, &mut leg, source), Ok(None));
    let omitted = shard.offer_report(
        now,
        now,
        5,
        packet(5, 96_000, true, &[0xc0, 0, 2], b"old context"),
    );
    assert_eq!((omitted.enqueued, omitted.awaiting_entry), (0, 1));
    shard.offer(
        now,
        now,
        6,
        packet(
            6,
            99_000,
            true,
            &[0xc0, 0, 3, 0x80, 0, 0x3b, 0x40, 0],
            b"fresh structure",
        ),
    );
    shard.write(now, &mut leg, source);
    for _ in 0..200 {
        rx.step_receiver(&mut shard);
        if rx.received.len() == 5 {
            break;
        }
    }
    let received = &rx.received[4];
    assert_eq!(received.header.sequence_number, 506);
    assert_eq!(received.payload.as_ref(), b"fresh structure");
    assert!(received.header.marker);
    let raw = received
        .header
        .ext_vals
        .user_values
        .get::<RawDependencyDescriptor>()
        .unwrap();
    let mut reset_reader = DependencyDescriptorReader::new();
    let dd = reset_reader.read(&raw.0).unwrap();
    assert_eq!(dd.frame_number, 2);
    assert_eq!(dd.active_decode_targets, Some(1));
    assert!(dd.attached_structure.is_some());

    let mut replacement = DependencyDescriptorReader::new()
        .read(descriptors[0])
        .unwrap();
    replacement.frame_number = 4;
    replacement.end_of_frame = true;
    let structure = replacement.attached_structure.as_mut().unwrap();
    let resolution = RenderResolution {
        width: 640,
        height: 480,
    };
    structure.resolutions =
        std::iter::repeat_n(resolution, structure.spatial_layer_count()).collect();
    let mut encoded = [0; dd::MAX_DD_LEN];
    let len = DependencyDescriptorWriter::new()
        .write(&replacement, &mut encoded)
        .unwrap();
    let now = rx.clock.monotonic;
    shard.offer(
        now,
        now,
        7,
        packet(7, 102_000, true, &encoded[..len], b"new structure"),
    );
    shard.write(now, &mut leg, source);
    for _ in 0..200 {
        rx.step_receiver(&mut shard);
        if rx.received.len() == 6 {
            break;
        }
    }
    let changed = &rx.received[5];
    assert_eq!(changed.header.sequence_number, 507);
    assert!(changed.header.marker);
    assert_eq!(changed.payload.as_ref(), b"new structure");
    let raw = changed
        .header
        .ext_vals
        .user_values
        .get::<RawDependencyDescriptor>()
        .unwrap();
    let changed_dd = reset_reader.read(&raw.0).unwrap();
    assert_eq!(changed_dd.frame_number, 3);
    assert_ne!(changed_dd.template_id, dd.template_id);
    assert_eq!(changed_dd.resolution, Some(resolution));
    assert_eq!(changed_dd.active_decode_targets, Some(1));
    assert!(changed_dd.attached_structure.is_some());

    let now = rx.clock.monotonic;
    for (sequence, frame) in [(8, 5), (9, 6)] {
        shard.offer(
            now,
            now,
            u64::from(sequence),
            packet(
                sequence,
                101_000 + u32::from(frame) * 3000,
                true,
                &[0xc0, 0, frame],
                b"refused at handoff",
            ),
        );
        shard.write(now, &mut leg, source);
    }
    rx.stage_receiver_handoff(&mut shard);
    shard.reset_output();
    #[cfg(feature = "transport-conformance")]
    if let Some(udp) = rx.udp.as_mut() {
        assert!(!shard.flush_receiver_udp(&mut udp.local));
        assert_eq!(
            udp.receive(|_| panic!("pre-reset RTP reached the selected socket")),
            0
        );
    }
    shard.submit_receiver(|_| panic!("pre-reset RTP crossed the final handoff"));
    for _ in 0..60 {
        rx.step_receiver(&mut shard);
    }
    assert_eq!(rx.received.len(), 6);
    assert_eq!(
        shard.receiver().transport.fabric_primary_progress(mid),
        Some(507)
    );

    let previous = leg.projected_epoch();
    let replacement = shard.replace_source();
    assert!(leg.changes_epoch(replacement));
    assert_eq!(leg.projected_epoch(), previous);
    let now = rx.clock.monotonic;
    shard.offer(
        now,
        now,
        12,
        packet(
            12,
            8_000,
            true,
            &[0xc0, 0, 77, 0x80, 0, 0x3b, 0x40, 0],
            b"new source",
        ),
    );
    shard.write(now, &mut leg, source);
    for _ in 0..200 {
        rx.step_receiver(&mut shard);
        if rx.received.len() == 7 {
            break;
        }
    }
    assert_eq!(leg.projected_epoch(), Some(replacement));
    let cut = &rx.received[6];
    assert_eq!(cut.header.sequence_number, 511);
    assert_eq!(cut.payload.as_ref(), b"new source");
    assert!(cut.header.marker);
    let raw = cut
        .header
        .ext_vals
        .user_values
        .get::<RawDependencyDescriptor>()
        .unwrap();
    let dd = reset_reader.read(&raw.0).unwrap();
    assert_eq!(dd.frame_number, 6);
    assert_eq!(dd.active_decode_targets, Some(1));
    assert!(dd.attached_structure.is_some());
    #[cfg(feature = "transport-conformance")]
    if let Some(udp) = &rx.udp {
        assert_eq!(udp.received_primary, rx.received.len());
        assert!(
            (1_000..=1_200).contains(&udp.peak),
            "participant's real protected RTP peak: {}",
            udp.peak
        );
    }
}

#[test]
fn native_video_reaches_a_protected_rtc_receiver_on_one_timeline() {
    use crate::{
        route::fabric::local::Emission,
        rtp::{
            fabric_egress::{
                CaptureClock, EndpointHints, OutputLeg, SenderLeg, SourceMetadata, Vad, timeline,
            },
            fabric_ingress::QuicRtpIngress,
        },
        shard::core::FabricRtpFixture,
    };
    use pulsebeam_agent_quic::data_bindings::FabricOffer;
    use pulsebeam_core::fabric::{FabricPacket, Header, MAJOR, Profile, packet::MAX_PACKET_BYTES};
    use pulsebeam_proto::state::{self as wire, validation::QuicRtpBinding};
    use str0m::media::{Direction, MediaKind};

    let capabilities = crate::control::rtp::quic_capabilities(true);
    let profiles = [Profile::H264, Profile::Vp8, Profile::Vp9, Profile::Av1];
    assert_eq!(capabilities.codecs.len(), profiles.len() + 1);
    for (candidate, profile) in capabilities.codecs.into_iter().skip(1).zip(profiles) {
        let ((mut peer, receiver, mid, _, receiver_pt, _), _) = endpoint_pair_at(
            MediaKind::Video,
            Direction::RecvOnly,
            true,
            None,
            false,
            (profile != Profile::H264).then_some(profile),
            [
                "127.0.0.1:6000".parse().unwrap(),
                "127.0.0.1:5000".parse().unwrap(),
            ],
        );
        let parameters = wire::QuicRtpParameters {
            binding_id: 7,
            incarnation: 9,
            primary_ssrc: 39,
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(125),
                format: candidate.format,
                ..Default::default()
            }),
            video_dd: Some(wire::QuicVideoDd::Absent as i32),
        };
        let binding = QuicRtpBinding::compile(&parameters, wire::TrackKind::Video).unwrap();
        let offer = FabricOffer::CURRENT;
        let tx = offer
            .bind_rtp_publisher(offer, profile, Some(false))
            .unwrap()
            .agreement;
        let emission =
            Emission::from_wire_profile(profile as u8, tx.extension_mask(), MAJOR, tx.revision())
                .unwrap();
        let mut shard = FabricRtpFixture::with_quic_publisher(
            receiver,
            binding,
            emission,
            peer.clock.monotonic,
        );
        peer.connect(shard.receiver());
        let form = match peer.output_form.unwrap() {
            pulsebeam_rtc::RtpExtensionForm::OneByte => ExtensionForm::OneByte,
            pulsebeam_rtc::RtpExtensionForm::TwoByte => ExtensionForm::TwoByte,
            pulsebeam_rtc::RtpExtensionForm::Mixed => ExtensionForm::Mixed,
        };
        let leg = SenderLeg::new(
            OutputLeg {
                mid,
                primary: None,
                max_wire_bytes: 1200,
            },
            EndpointHints::new(profile, form, &[]).unwrap(),
            timeline::Timeline::new(500, 1500, 90_000, 64).unwrap(),
        );
        assert!(shard.bind_output(
            leg,
            SourceMetadata {
                vad: Vad::On,
                capture: CaptureClock::Unmapped,
                same_topology: true,
            }
        ));
        let ingress = QuicRtpIngress::new(binding).unwrap();
        let mut output_ssrc = None;
        for (index, timestamp) in [9000, 9900].into_iter().enumerate() {
            let payload = [0x24, u8::try_from(index).unwrap()];
            let packet = FabricPacket::new(
                Header {
                    profile,
                    marker: true,
                    sequence: 100 + u32::try_from(index).unwrap(),
                    timestamp,
                },
                &[],
                payload,
            )
            .unwrap();
            let mut bytes = [0; MAX_PACKET_BYTES];
            let len = tx.write(&packet, &mut bytes).unwrap();
            let packet = tx.decode(&bytes[..len]).unwrap();
            shard.ingest_quic(ingress, &packet, peer.clock.monotonic);
            for _ in 0..200 {
                peer.step_receiver(&mut shard);
                if peer.received.len() > index {
                    break;
                }
            }
            let packet = &peer.received[index];
            assert_eq!(packet.payload.as_ref(), payload);
            assert!(packet.header.marker);
            assert_eq!(*packet.header.payload_type, receiver_pt);
            assert_eq!(
                packet.header.ssrc,
                *output_ssrc.get_or_insert(packet.header.ssrc)
            );
            assert_eq!(
                packet.header.sequence_number,
                500 + u16::try_from(index).unwrap()
            );
            assert_eq!(packet.header.timestamp, 1500 + timestamp - 9000);
        }
    }
}

#[test]
fn installed_fabric_branch_projects_authenticated_rtp_without_waiting_for_holes() {
    use pulsebeam_core::fabric::Profile;
    for profile in [
        Profile::Opus,
        Profile::H264,
        Profile::Vp8,
        Profile::Vp9,
        Profile::Av1,
    ] {
        prove_authenticated_rtp_timeline(profile);
    }
}

struct DirectVideo {
    tx: Pair,
    tx_mid: str0m::media::Mid,
    tx_pt: u8,
    rx: Pair,
    rx_mid: str0m::media::Mid,
    path: crate::shard::core::DirectRtpFixture,
    publication: entity::PublicationKey,
}

fn direct_whip_video(profile: pulsebeam_core::fabric::Profile) -> DirectVideo {
    use crate::shard::core::{DirectRtpFixture, DirectRtpOrigin};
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
        .name_whip_tracks(&sender.rtc.session, &Default::default())
        .unwrap();
    sender.authorization_expiry =
        Some(pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(4_102_444_800));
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
            .set(pulsebeam_core::dd::RawDependencyDescriptor(
                raw.iter().copied().collect(),
            ));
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
            .ext_vals(ext),
        );
}

async fn publish_direct_video(
    tx: &mut Pair,
    path: &mut crate::shard::core::DirectRtpFixture,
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
    path: &mut crate::shard::core::DirectRtpFixture,
    sequence: u32,
) {
    for _ in 0..20 {
        let (sender, mut sink) = path.origin.with_sink();
        tx.step_with_sink(sender, None, &mut sink);
        if path.origin.flush(tx.clock.monotonic) != 0 {
            pulsebeam_runtime::time::sleep_until(tx.clock.monotonic).await;
            return;
        }
    }
    panic!("authenticated packet {sequence} did not reach the production publisher");
}

fn submit_direct_video(
    pair: &mut Pair,
    path: &mut crate::shard::core::DirectRtpFixture,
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
    use crate::control::native::fixture::audio_receiver;
    use crate::participant::core::native_data::tests::frame_for;
    use crate::shard::core::{DirectRtpFixture, DirectRtpOrigin};
    use pulsebeam_proto::state as wire;
    use str0m::media::{Direction, MediaKind};

    let (mut tx, mut sender, _, tx_mid, tx_pt, _) =
        endpoint_pair(MediaKind::Audio, Direction::SendOnly, true, None);
    sender
        .resources
        .name_whip_tracks(&sender.rtc.session, &Default::default())
        .unwrap();
    sender.authorization_expiry =
        Some(pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(4_102_444_800));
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
    let crate::track::Track::Audio(audio) = &source else {
        panic!("WHIP Opus source")
    };
    let mut capabilities = crate::control::rtp::capabilities();
    capabilities.codecs[0].format.clone_from(&audio.format);
    crate::control::rtp::initialize(&mut config.rtc.connection, &capabilities).unwrap();
    let mut control = fabric_native_control_with_capabilities(
        &mut config,
        native_data::unix_now(),
        rx.clock.monotonic,
        Some(capabilities),
    );
    control
        .observe_participant(wire::Participant {
            participant_id: source.meta().origin.as_str().into(),
            room_id: source.meta().room.room.as_str().into(),
        })
        .unwrap();
    control.observe_candidate(&source).unwrap();
    let mut path = DirectRtpFixture::new(origin, config, publication);
    rx.connect(path.receiver());
    let channel = crate::media::ChannelId::from_value(0);
    for _ in 0..40 {
        if path.receiver().native_channel_id() == Some(channel) {
            break;
        }
        rx.step(path.receiver(), None);
    }
    assert_eq!(path.receiver().native_channel_id(), Some(channel));
    let now = rx.clock.monotonic;
    let mut sink = MockParticipantSink::new();
    for (reference, mid, ssrc) in [(1, "audio", 7), (2, "second", 8)] {
        let mut spec = audio_receiver(publication, source.meta().room.room.as_str());
        let Some(wire::resource_spec::Declaration::Subscription(subscription)) =
            &mut spec.declaration
        else {
            panic!("receiver fixture")
        };
        let Some(wire::track_binding::Transport::Rtp(rtp)) =
            &mut subscription.binding.as_mut().unwrap().transport
        else {
            panic!("RTP fixture")
        };
        rtp.mid = mid.into();
        rtp.codec.as_mut().unwrap().format.clone_from(&audio.format);
        rtp.encodings[0].ssrc = Some(ssrc);
        let bytes = frame_for(
            reference,
            reference,
            wire::desired_state::Value::Present(Box::new(spec)),
        );
        path.receiver().handle_native_signaling_message(
            now,
            DataMessage::Binary(bytes.into()),
            &mut sink,
        );
        control.service(|_| Some(&source)).unwrap();
        path.receiver().begin_native_control_turn(now, &mut sink);
        let mut api = rx.peer.direct_api();
        let peer_mid = str0m::media::Mid::from(mid);
        api.declare_media(peer_mid, MediaKind::Audio);
        api.expect_stream_rx(ssrc.into(), None, peer_mid, None);
    }
    assert_eq!(
        sink.owned_subscriptions,
        [(1, publication, true), (2, publication, true)]
    );
    let execution = |value| match value {
        wire::confirmed_state::Value::Owned(live) => Some(live.execution),
        _ => None,
    };
    assert_eq!(
        fabric_confirmation(&mut control, path.receiver(), Some(&source), execution),
        Some(wire::ExecutionStatus::WaitingForSource as i32)
    );
    path.set_receivers(&[Some(1), Some(2)]);
    assert!(
        path.receiver()
            .take_direct_install_reports()
            .next()
            .is_none()
    );
    path.drive_fabric();
    let installed: Vec<_> = path
        .receiver()
        .take_direct_install_reports()
        .map(|report| {
            assert_eq!(report.state, crate::fabric::InstallState::Installed);
            report.authority.grant().target().receiver
        })
        .collect();
    assert_eq!(installed, [Some(1), Some(2)]);
    assert_eq!(
        fabric_confirmation(&mut control, path.receiver(), Some(&source), execution),
        Some(wire::ExecutionStatus::Installed as i32)
    );

    for sequence in [100, 101, 102] {
        publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, sequence, None).await;
        path.drive_fabric();
        rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
        path.receiver().drain_direct_rtp(rx.clock.monotonic);
        let ssrcs = if sequence == 100 {
            &[7, 8][..]
        } else {
            &[8][..]
        };
        for _ in ssrcs {
            let admitted = (0..16)
                .find_map(|_| {
                    rx.step(path.receiver(), None);
                    path.handoff()
                })
                .expect("exact Native RTC handoff");
            if sequence == 101 {
                path.prove_scoped_tcp_cutoff(admitted, Some(2));
            } else {
                submit_direct_video(&mut rx, &mut path, admitted);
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
        if sequence == 100 {
            path.set_receivers(&[Some(2)]);
        }
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn native_video_uses_exact_matches_and_selected_entry_is_atomic() {
    use crate::participant::core::native_data::tests::frame_for;
    use crate::shard::core::{DirectRtpFixture, DirectRtpOrigin};
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorReader, DependencyDescriptorWriter,
            FrameDependencyTemplate, RawDependencyDescriptor, RenderResolution,
            TemplateDependencyStructure,
        },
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
        let caps = crate::control::rtp::capabilities();
        let format = caps
            .codecs
            .iter()
            .filter_map(|cap| cap.format.as_ref())
            .find(|format| format.mime_type == mime)
            .unwrap();
        let configure = |config: &mut ConnectionConfig, now| {
            crate::control::rtp::initialize(&mut config.rtc.connection, &caps).unwrap();
            fabric_native_control_with_capabilities(
                config,
                native_data::unix_now(),
                now,
                Some(caps.clone()),
            )
        };
        let mut tx_control = configure(&mut sender, tx.clock.monotonic);
        let mut rx_control = configure(&mut receiver, rx.clock.monotonic);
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
        let rx_rtx = receiver.rtc.session.senders[0]
            .codec
            .retransmission_payload_type
            .unwrap();
        let answer_extensions: Vec<_> = receiver.rtc.session.senders[0]
            .extensions
            .iter()
            .map(|extension| wire::RtpHeaderExtensionParameters {
                id: u32::from(extension.id),
                uri: extension.uri.to_string(),
            })
            .collect();
        let answer_cname = format!("a=ssrc:{rx_ssrc} cname:");
        let binding = |mid: String, ssrc, receiving: bool| wire::TrackBinding {
            transport: Some(wire::track_binding::Transport::Rtp(wire::RtpParameters {
                extmap_allow_mixed: (selected || !receiving).then_some(true),
                mid,
                codec: Some(wire::RtpCodecParameters {
                    payload_type: Some(u32::from(if receiving { rx_pt } else { tx_pt })),
                    rtx_payload_type: receiving.then_some(u32::from(rx_rtx)),
                    format: Some(format.clone()),
                    feedback: if receiving {
                        vec![
                            wire::RtcpFeedback::TransportCc.as_str().into(),
                            wire::RtcpFeedback::Nack.as_str().into(),
                        ]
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
                        && !selected
                        && answer.lines().any(|line| line == "a=rtcp-rsize"),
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
            })),
        };
        let settings = Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        });
        let desired = |spec| frame_for(1, 1, wire::desired_state::Value::Present(Box::new(spec)));
        tx_control
            .apply_input(&desired(wire::ResourceSpec {
                settings,
                declaration: Some(wire::resource_spec::Declaration::Publication(
                    wire::PublicationSpec {
                        track_id: "selected".into(),
                        kind: Some(wire::publication_spec::Kind::Video(
                            wire::VideoPublication {
                                binding: Some(binding(tx_mid.to_string(), tx_ssrc, false)),
                            },
                        )),
                    },
                )),
            }))
            .unwrap();
        tx_control.service(|_| None).unwrap();
        {
            let (owner, mut sink) = origin.with_sink();
            owner.begin_native_control_turn(tx.clock.monotonic, &mut sink);
        }
        let source = origin.take_publication().expect("Native video publication");
        let publication = source.id();
        assert_eq!(source.as_video().unwrap().guarantees_video_dd, selected);
        let mut path = DirectRtpFixture::new(origin, receiver, publication);
        path.origin
            .with_sink()
            .0
            .native_rtp_demand(publication, true);
        rx.connect(path.receiver());
        rx_control
            .observe_participant(wire::Participant {
                participant_id: source.meta().origin.as_str().into(),
                room_id: source.meta().room.room.as_str().into(),
            })
            .unwrap();
        rx_control.observe_candidate(&source).unwrap();
        let receiver_spec = wire::ResourceSpec {
            settings: Some(wire::ResourceSettings {
                enabled: Some(true),
                receive: Some(wire::resource_settings::Receive::Video(
                    wire::VideoReceiveOptions {
                        max_height: selected.then_some(180),
                        ..Default::default()
                    },
                )),
            }),
            declaration: Some(wire::resource_spec::Declaration::Subscription(
                wire::SubscriptionSpec {
                    publication_id: publication.as_str(),
                    kind: wire::TrackKind::Video as i32,
                    source_room: source.meta().room.room.as_str().into(),
                    binding: Some(binding(mid.as_str().into(), rx_ssrc, true)),
                },
            )),
        };
        rx_control.apply_input(&desired(receiver_spec)).unwrap();
        rx_control.service(|_| Some(&source)).unwrap();
        let mut sink = MockParticipantSink::new();
        path.receiver()
            .begin_native_control_turn(rx.clock.monotonic, &mut sink);
        assert_eq!(sink.owned_subscriptions, [(1, publication, true)]);
        path.set_receivers(&[Some(1)]);
        path.drive_fabric();
        assert_eq!(
            path.receiver()
                .take_direct_install_reports()
                .next()
                .unwrap()
                .state,
            crate::fabric::InstallState::Installed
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
                    path.prove_scoped_tcp_cutoff(handoff, Some(1));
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
        let structure = TemplateDependencyStructure {
            decode_target_count: targets,
            templates: [base.clone(), high.clone()]
                .into_iter()
                .chain(temporal.then_some(top))
                .collect(),
            resolutions: [(320, 180), (640, 360)]
                .into_iter()
                .take(if temporal { 1 } else { 2 })
                .map(|(width, height)| RenderResolution { width, height })
                .collect(),
            ..Default::default()
        };
        let mut writer = DependencyDescriptorWriter::new();
        // Warm the real allocator over its measured DD window before accepting a picture.
        let fragments = if temporal { 2 } else { 3 };
        for picture in 0..21_u32 {
            let refused = picture < 19;
            let cutoff = picture == 20;
            let first = 100 + picture * fragments;
            tx.clock.monotonic += Duration::from_millis(90);
            path.receiver()
                .media_egress
                .get_mut(&mid)
                .unwrap()
                .leg
                .set_wire_budget(if refused { 128 } else { 1200 });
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
                    attached_structure: (index == 0).then(|| Box::new(structure.clone())),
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
                rx.clock.monotonic = rx.clock.monotonic.max(Instant::now());
                let (owner, mut sink) = path.origin.with_sink();
                owner.poll_slow(tx.clock.monotonic, &mut sink);
                path.receiver()
                    .update_downstream_allocations(rx.clock.monotonic);
                if picture >= 18 && !temporal {
                    assert_eq!(
                        path.receiver().direct_selected_target(
                            mid,
                            publication,
                            crate::route::fabric::RtpSourceEncoding {
                                primary: tx_ssrc.into(),
                                payload_type: tx_pt.into(),
                                rid: None
                            }
                        ),
                        Some(0)
                    );
                }
                path.receiver().drain_direct_rtp(rx.clock.monotonic);
                if refused || !cutoff && !marker {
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
            let mut descriptors = DependencyDescriptorReader::new();
            for fragment in 0..2 {
                let handoff = (0..24)
                    .find_map(|_| {
                        rx.step(path.receiver(), None);
                        path.handoff()
                    })
                    .expect("complete selected picture reached RTC");
                if cutoff {
                    path.prove_scoped_tcp_cutoff(handoff, Some(1));
                    break;
                }
                submit_direct_video(&mut rx, &mut path, handoff);
                let packet = rx.received.pop().unwrap();
                assert_eq!(
                    packet.payload.as_ref(),
                    [0xff, 0, first.to_le_bytes()[0] + fragment]
                );
                assert_eq!(packet.header.marker, fragment == 1);
                let raw = packet
                    .header
                    .ext_vals
                    .user_values
                    .get::<RawDependencyDescriptor>()
                    .unwrap();
                let dd = descriptors.read(&raw.0).unwrap();
                assert_eq!(dd.start_of_frame, fragment == 0);
                assert_eq!(dd.end_of_frame, fragment == 1);
                let mask = descriptors.active_decode_targets();
                assert_eq!(mask.count_ones(), 1);
                if !temporal {
                    assert_eq!(mask, 1);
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
        publish_direct_video(&mut tx, &mut path, tx_mid, tx_pt, 100, None).await;
        path.drive_fabric();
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
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn direct_fabric_revalidates_held_dd_at_rtc_admission() {
    use crate::shard::core::DirectRtpFixture;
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
        assert!(
            path.receiver()
                .take_direct_install_reports()
                .next()
                .is_none()
        );
        path.drive_fabric();
        let report = path
            .receiver()
            .take_direct_install_reports()
            .next()
            .expect("cold install reports before any packet delivery");
        assert_eq!(report.state, crate::fabric::InstallState::Installed);
        assert_eq!(report.authority.grant().publication(), publication);
        assert_eq!(
            report.authority.grant().connection(),
            path.receiver().connection_id
        );
        assert!(
            path.receiver()
                .take_direct_install_reports()
                .next()
                .is_none()
        );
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

fn prove_authenticated_rtp_timeline(profile: pulsebeam_core::fabric::Profile) {
    use crate::rtp::fabric_egress::{
        CaptureClock, EndpointHints, OutputLeg, SenderLeg, SourceMetadata, Vad, timeline,
    };
    use crate::shard::core::FabricRtpFixture;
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
    let (mut pair, receiver_config, mid, _, payload_type, _) = pair_for(Direction::RecvOnly);
    let (mut publisher, publisher_config, publisher_leg, publisher_mid, publisher_pt, _) =
        pair_for(Direction::SendOnly);
    let mut shard = FabricRtpFixture::new(publisher_config, receiver_config, profile, None);
    publisher.connect(shard.publisher());
    pair.connect(shard.receiver());
    let form = match pair.output_form.unwrap() {
        pulsebeam_rtc::RtpExtensionForm::OneByte => ExtensionForm::OneByte,
        pulsebeam_rtc::RtpExtensionForm::TwoByte => ExtensionForm::TwoByte,
        pulsebeam_rtc::RtpExtensionForm::Mixed => ExtensionForm::Mixed,
    };
    let endpoint = EndpointHints::new(profile, form, &[]).unwrap();
    let clock_rate = profile.clock_rate();
    let leg = SenderLeg::new(
        OutputLeg {
            mid,
            primary: None,
            max_wire_bytes: 1200,
        },
        endpoint,
        timeline::Timeline::new(500, 1500, clock_rate, 64).unwrap(),
    );
    let source = SourceMetadata {
        vad: Vad::On,
        capture: CaptureClock::Unmapped,
        same_topology: true,
    };
    let payload = |sequence: u32| [0xf8, 0xff, sequence.to_le_bytes()[0]];
    let packet = |sequence, timestamp, marker| {
        FabricPacket::new(
            Header {
                profile,
                marker,
                sequence,
                timestamp,
            },
            &[],
            Box::from(payload(sequence).as_slice()),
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
            shard.publisher(),
            Some(&mut |rtp: AuthenticatedRtp<'_>| {
                ingress = Some(
                    RtpIngressShadow::bind_whole(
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
    let (_, publication) = shard
        .publisher()
        .upstream
        .slot_for_mid(publisher_leg)
        .unwrap();
    shard.use_negotiated_publication(publication, None);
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
    assert!(shard.attach_publisher_ingress_with_clock(
        ingress.unwrap(),
        clock_origin,
        pulsebeam_clock::time::GlobalInstant::from_nanos(canonical_ns),
    ));
    assert!(shard.bind_output(leg, source));
    use pulsebeam_agent_quic::data_bindings::FabricOffer;
    use pulsebeam_core::fabric::{MAJOR, packet::MAX_PACKET_BYTES};
    let offer = FabricOffer::CURRENT;
    let receiver_dd = profile
        .is_video()
        .then_some(pulsebeam_proto::state::QuicVideoDd::Accept);
    let agreement = offer
        .bind_rtp_receiver(offer, profile, receiver_dd)
        .unwrap()
        .agreement;
    let emission = crate::route::fabric::local::Emission::from_wire_profile(
        profile as u8,
        agreement.extension_mask(),
        MAJOR,
        agreement.revision(),
    )
    .unwrap();
    let native_receiver = shard.add_quic_receiver(emission, 8);
    let mut remote = shard.bind_publisher_mailbox(publisher.clock.monotonic);
    let remote_receiver = remote.subscribe(emission);
    let mut first_timestamp = None;
    // Use exact nanosecond intervals at both source clock rates.
    let step = if profile == Profile::Opus { 300 } else { 315 };
    for (index, (sequence, timestamp, marker, output_sequence, output_timestamp)) in [
        (100_u32, 1000_u32, false, 500_u16, 1500_u32),
        (102, 1000 + 2 * step, true, 502, 1500 + 2 * step),
        (101, 1000 + step, false, 501, 1500 + step),
    ]
    .into_iter()
    .enumerate()
    {
        publisher.clock.monotonic = publisher.clock.monotonic.max(pair.clock.monotonic);
        send(&mut publisher, sequence, timestamp, marker);
        let frame = (0..200)
            .find_map(|_| {
                let (owner, mut sink) = shard.publisher_with_sink();
                publisher.step_with_sink(owner, None, &mut sink);
                shard.flush_publisher_media(publisher.clock.monotonic);
                remote.take_frame()
            })
            .expect("one Fabric publication");
        assert!(remote.take_frame().is_none(), "no duplicate worker copy");
        let crate::shard::worker::ShardFrame::Fabric(offer) = &frame.packet else {
            panic!("expected authenticated Fabric publication");
        };
        assert_eq!(offer.sequence, u64::from(sequence));
        assert_eq!(offer.packet.header().marker, marker);
        let origin = *first_timestamp.get_or_insert_with(|| {
            let elapsed = offer.arrival.duration_since(clock_origin).as_nanos();
            let ticks = (u128::try_from(canonical_ns).unwrap() + elapsed) * u128::from(clock_rate)
                / 1_000_000_000;
            u32::try_from(ticks % (1u128 << 32)).unwrap()
        });
        assert!(origin > u32::MAX - 600, "trace must start before wrap");
        let expected_canonical = origin.wrapping_add(timestamp - 1000);
        assert_eq!(offer.packet.header().timestamp, expected_canonical);
        if index == 1 {
            assert!(
                expected_canonical < origin,
                "trace must cross canonical wrap"
            );
        }
        let expected_payload = payload(sequence);
        assert_eq!(offer.packet.payload(), expected_payload);
        assert_eq!(offer.packet.remaining_hops(), 7);
        let now = publisher.clock.monotonic;
        let mut wire = [0; MAX_PACKET_BYTES];
        let len = shard
            .read_quic_receiver(native_receiver, now, agreement, &mut wire)
            .unwrap();
        let native = agreement.decode(&wire[..len]).unwrap();
        assert_eq!(native.header().profile, profile);
        assert_eq!(native.header().marker, marker);
        assert_eq!(native.header().timestamp, expected_canonical);
        assert_eq!(native.payload(), expected_payload);
        remote.deliver(frame, now);
        let len = remote
            .read_quic_receiver(remote_receiver, now, agreement, &mut wire)
            .unwrap();
        let imported = agreement.decode(&wire[..len]).unwrap();
        assert_eq!(imported.header().timestamp, expected_canonical);
        assert_eq!(imported.payload(), expected_payload);
        assert_eq!(
            shard.read_quic_receiver(native_receiver, now, agreement, &mut wire),
            None
        );
        assert_eq!(
            remote.read_quic_receiver(remote_receiver, now, agreement, &mut wire),
            None
        );
        pair.clock.monotonic = now;
        for _ in 0..200 {
            pair.step_receiver(&mut shard);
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
        pair.step_receiver(&mut shard);
    }
    let now = pair.clock.monotonic;
    let origin = first_timestamp.unwrap();
    assert_eq!(
        shard
            .offer_report(now, now, 103, packet(103, origin.wrapping_add(900), false))
            .enqueued,
        3
    );
    pair.stage_receiver_handoff(&mut shard);
    // Adding another interest in the same publication must preserve packet 103
    // for the existing subscriber without delivering it to the new subscriber.
    shard.repeat_quic_interest(native_receiver);
    let newcomer = shard.add_quic_receiver(emission, 9);
    let next = packet(104, origin.wrapping_add(199_000), false);
    assert_eq!(shard.offer_report(now, now, 104, next).enqueued, 4);
    assert!(shard.receiver_datagrams_queued());
    let mut wire = [0; MAX_PACKET_BYTES];
    for sequence in [103, 104] {
        let len = shard
            .read_quic_receiver(native_receiver, now, agreement, &mut wire)
            .unwrap();
        let received = agreement.decode(&wire[..len]).unwrap();
        assert_eq!(received.header().sequence, sequence);
        let expected_payload = payload(sequence);
        assert_eq!(received.payload(), expected_payload);
        let frame = remote.take_frame().unwrap();
        remote.deliver(frame, now);
        let len = remote
            .read_quic_receiver(remote_receiver, now, agreement, &mut wire)
            .unwrap();
        let received = agreement.decode(&wire[..len]).unwrap();
        assert_eq!(received.header().sequence, sequence);
        assert_eq!(received.payload(), expected_payload);
    }
    let len = shard
        .read_quic_receiver(newcomer, now, agreement, &mut wire)
        .unwrap();
    let received = agreement.decode(&wire[..len]).unwrap();
    assert_eq!(received.header().sequence, 104);
    assert_eq!(received.payload(), payload(104));
    for receiver in [native_receiver, newcomer] {
        assert_eq!(
            shard.read_quic_receiver(receiver, now, agreement, &mut wire),
            None
        );
    }
    assert_eq!(
        remote.read_quic_receiver(remote_receiver, now, agreement, &mut wire),
        None
    );
    assert!(remote.take_frame().is_none());
    let mut writer_blocked = false;
    shard.submit_receiver(|offered| {
        assert_eq!(offered.len(), 1);
        writer_blocked = true;
        0
    });
    assert!(
        writer_blocked,
        "the RTC datagram must reach the held writer"
    );
    let mut leg = shard.receiver().media_egress.remove(&mid).unwrap().leg;
    shard.keep_only_rtc_receiver(native_receiver);
    shard.keep_only_rtc_receiver(newcomer);
    drop(remote);
    assert_eq!(
        shard.receiver().transport.fabric_primary_progress(mid),
        Some(502)
    );

    // The old epoch reserves a future timestamp. Revoke the branch after
    // protection and batching, but before the socket sees the datagram.
    pair.stage_receiver_handoff(&mut shard);
    shard.queue_receiver_datagrams();
    shard.renew_rtc_interest(mid);
    let replacement = shard.replace_source();
    shard.submit_receiver(|_| panic!("revoked datagram reached the socket"));
    assert_eq!(
        shard.receiver().transport.fabric_primary_progress(mid),
        Some(502)
    );
    let cut_at = pair.clock.monotonic;
    assert!(leg.changes_epoch(replacement));
    shard.offer(cut_at, cut_at, 4, packet(4, origin.wrapping_add(800), true));
    shard.write(cut_at, &mut leg, source);
    for _ in 0..1100 {
        pair.step_receiver(&mut shard);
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
    shard.offer(now, now, 5, packet(5, origin.wrapping_add(1280), false));
    shard.write(now, &mut leg, source);
    for _ in 0..200 {
        pair.step_receiver(&mut shard);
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
