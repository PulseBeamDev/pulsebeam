use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

use pulsebeam_rtc::{
    ConnectionConfig, ConnectionEntropy, Event, LocalCandidate, MediaPayloadBitrate, NetworkInput,
    Output, RtcConnection, RtpWrite, SdpOffer, TransmitTarget,
};
use pulsebeam_webrtc_sys::{
    ConnectionState, ControlledWorld, DataChannelConfiguration, DataChannelEvent,
    DataChannelMessage, DataChannelSendResult, DataChannelState, IceGatheringState, ManagedRuntime,
    MediaType, NetworkAddress, NetworkEndpoint, NetworkError, OperationId, OpusInputFrame,
    OutboundKind, PeerConfiguration, RtpTransceiverDirection, RtpTransceiverDirectionValue,
    Session, SessionConfig, SessionDescription, SessionDescriptionType, SessionEvent,
    SessionPeerId, SessionSourceId, SessionTransceiverId, VideoCodecFormat,
};

mod sdpless;

type Native = Session<ManagedRuntime>;

fn native_peer(
    world: &ControlledWorld,
    endpoint: &NetworkEndpoint,
    video_format: Option<VideoCodecFormat>,
) -> (Native, SessionPeerId) {
    let runtime = world.runtime().unwrap().with_endpoint(endpoint).unwrap();
    let mut session = Session::with_runtime(runtime, SessionConfig { video_format })
        .encoded_audio()
        .build()
        .unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    (session, peer)
}

fn publish_opus(
    session: &mut Native,
    peer: SessionPeerId,
    name: &str,
) -> (SessionSourceId, SessionTransceiverId) {
    let source = session.create_opus_source(1).unwrap();
    let tx = session
        .publish_opus(peer, source, name, RtpTransceiverDirection::SendReceive)
        .unwrap();
    let mono = session
        .get_rtp_sender_capabilities(MediaType::Audio)
        .unwrap()
        .codecs()
        .into_iter()
        .find(|codec| {
            let base = codec.base_codec();
            base.name_bytes().eq_ignore_ascii_case(b"opus")
                && base
                    .parameters()
                    .iter()
                    .any(|p| p.key == b"stereo" && p.value == b"0")
        })
        .expect("mono Opus capability");
    session.set_rtp_codec_preferences(tx, &[mono]).unwrap();
    (source, tx)
}

fn complete(
    world: &ControlledWorld,
    session: &mut Native,
    peer: SessionPeerId,
    operation: OperationId,
) -> Option<SessionDescription> {
    for _ in 0..2_000 {
        world.pump(512);
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            if let SessionEvent::OperationComplete(completion) = event {
                assert_eq!(completion.operation_id, operation);
                return completion.result.expect("native signaling operation");
            }
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    panic!("signaling operation stalled: {operation:?}");
}

fn gathered_offer(
    world: &ControlledWorld,
    session: &mut Native,
    peer: SessionPeerId,
    setting: OperationId,
) -> SessionDescription {
    complete(world, session, peer, setting);
    for _ in 0..2_000 {
        world.pump(512);
        if session.peer_ice_gathering_state(peer).unwrap() == IceGatheringState::Complete {
            return session.descriptions(peer).unwrap().pending_local.unwrap();
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    panic!("native ICE gathering stalled");
}

fn explicit_offer(
    world: &ControlledWorld,
    session: &mut Native,
    peer: SessionPeerId,
) -> SessionDescription {
    let operation = session.create_offer(peer, false).unwrap();
    let offer = complete(world, session, peer, operation).unwrap();
    let setting = session.set_local_description(peer, offer).unwrap();
    gathered_offer(world, session, peer, setting)
}

fn apply_answer(world: &ControlledWorld, session: &mut Native, peer: SessionPeerId, sdp: &str) {
    let operation = session
        .set_remote_description(
            peer,
            SessionDescription {
                kind: SessionDescriptionType::Answer,
                sdp: sdp.to_owned(),
            },
        )
        .unwrap();
    complete(world, session, peer, operation);
    let descriptions = session.descriptions(peer).unwrap();
    assert!(descriptions.pending_local.is_none() && descriptions.pending_remote.is_none());
    assert_eq!(
        descriptions.current_local.unwrap().kind,
        SessionDescriptionType::Offer
    );
    assert_eq!(
        descriptions.current_remote.unwrap().kind,
        SessionDescriptionType::Answer
    );
}

fn observe_connection(session: &mut Native, peer: SessionPeerId, connected: &mut bool) {
    while let Some(event) = session.try_peer_event(peer).unwrap() {
        match event {
            SessionEvent::ConnectionStateChanged(ConnectionState::Connected) => *connected = true,
            SessionEvent::IceCandidateError { message, .. } => panic!("ICE error: {message}"),
            SessionEvent::OperationComplete(result) => panic!("unexpected operation: {result:?}"),
            _ => {}
        }
    }
}

fn is_twcc(payload: &[u8]) -> bool {
    // DTLS 1.3 ciphertext can match the PT/FMT bytes, but not RTP version 2.
    payload
        .first()
        .is_some_and(|byte| byte >> 6 == 2 && byte & 31 == 15)
        && payload.get(1) == Some(&205)
}

#[test]
fn feedback_classifier_excludes_dtls13_records() {
    assert!(is_twcc(&[0x8f, 205, 0, 5, 0, 0, 0, 0]));
    assert!(is_twcc(&[0xaf, 205, 0, 5, 0, 0, 0, 0]));
    assert!(!is_twcc(&[0x2f, 205, 0, 5, 0, 0, 0, 0]));
    assert!(!is_twcc(&[0x3f, 205, 0, 5, 0, 0, 0, 0]));
    assert!(!is_twcc(&[0x8f, 201, 0, 5, 0, 0, 0, 0]));
    assert!(!is_twcc(&[0x80, 205, 0, 5, 0, 0, 0, 0]));
    assert!(!is_twcc(&[]));
    assert!(!is_twcc(&[0x8f]));
}

#[allow(
    clippy::disallowed_types,
    reason = "single-threaded test retains immutable public API payloads and dependencies without cross-shard sharing"
)]
fn exercise(seed: u64, start: Instant) -> (u64, u64, usize) {
    use bytes::Bytes;

    let world = ControlledWorld::acquire(seed, Duration::from_secs(10)).unwrap();
    let network = world.create_network().unwrap();
    let client_endpoint = network
        .register_endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .unwrap();
    let server_endpoint = network
        .register_endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)))
        .unwrap();
    let server_socket = server_endpoint.bind_udp(41000).unwrap();
    let (mut session, peer) =
        native_peer(&world, &client_endpoint, Some(VideoCodecFormat::new("VP8")));
    let (source, transceiver) = publish_opus(&mut session, peer, "audio");
    let channel = session
        .create_channel(peer, "coexistence", DataChannelConfiguration::default())
        .unwrap();
    let offer = explicit_offer(&world, &mut session, peer);
    let origin = world.now();
    let point = |now: Duration| start + (now - origin);
    let local = SocketAddr::new(
        server_socket.local_address().ip(),
        server_socket.local_address().port(),
    );
    let config = ConnectionConfig {
        local_candidates: vec![LocalCandidate::Udp(local)],
        ..ConnectionConfig::default()
    };
    let accepted = RtcConnection::accept(
        config,
        SdpOffer::new(offer.sdp),
        point(world.now()),
        std::time::UNIX_EPOCH,
        ConnectionEntropy::new([11; 32]),
    )
    .expect("native offer accepted");
    let sender = accepted.session.senders[0].mid.to_string();
    assert_eq!(
        accepted.session.feedback,
        Some(pulsebeam_rtc::PacketFeedbackKind::TransportWide)
    );
    apply_answer(&world, &mut session, peer, accepted.answer.as_str());
    assert_eq!(
        session.current_direction_value(transceiver).unwrap(),
        Some(RtpTransceiverDirectionValue::SendReceive)
    );
    let mut connection = accepted.connection;

    let mut connected = false;
    let mut peer_connected = false;
    let mut inbound = 0;
    let mut outbound = 0;
    let mut pending = std::collections::VecDeque::new();
    let receiver = session.receiver(transceiver).unwrap();
    session.attach_encoded_audio(receiver).unwrap();
    let mut feedback = 0;
    let mut accounted_feedback = false;
    let mut sent_data = false;
    let mut server_data = Vec::new();
    let mut client_data = Vec::new();
    const FRAME_TICKS: u32 = 20;
    const MEDIA_FRAMES: u32 = 10;
    let mut media_start_tick = None;
    for tick in 0..5_000 {
        world.pump(512);
        let mut received_twcc = false;
        while let Some(packet) = network.next_packet() {
            assert_eq!(packet.kind, OutboundKind::Udp);
            if packet.destination == server_socket.local_address() && is_twcc(&packet.payload) {
                feedback += 1;
                received_twcc = true;
            }
            match network.deliver(packet.id) {
                Ok(()) => {}
                // BUNDLE closes the native non-primary candidate socket after answering.
                Err(NetworkError::DestinationUnavailable)
                    if packet.source == server_socket.local_address()
                        && packet.payload.get(4..8) == Some(&[0x21, 0x12, 0xa4, 0x42][..]) => {}
                Err(error) => panic!("virtual delivery {packet:?}: {error:?}"),
            }
        }
        while let Some(packet) = server_socket.try_receive() {
            connection
                .receive(
                    point(world.now()),
                    point(world.now()),
                    NetworkInput::Udp {
                        local,
                        remote: SocketAddr::new(packet.source.ip(), packet.source.port()),
                        ecn: None,
                        payload: Bytes::from(packet.payload),
                    },
                )
                .unwrap();
        }
        let before = connection.stats().connection;
        for _ in 0..512 {
            match connection.poll(point(world.now())) {
                Output::Transmit(packet) => {
                    let TransmitTarget::Udp { remote, .. } = packet.target else {
                        panic!("unexpected TCP transport")
                    };
                    server_socket
                        .send_to(
                            NetworkAddress::new(remote.ip(), remote.port()).unwrap(),
                            packet.payload.to_vec(),
                        )
                        .unwrap();
                }
                Output::Event(Event::Connected) => connected = true,
                Output::Event(Event::Rtp { packet, .. }) => {
                    assert!(packet.payload.ends_with(&[0xf8, 0xff, 0xfe]));
                    inbound += 1;
                    pending.push_back(RtpWrite {
                        sequence: inbound,
                        timestamp: packet.header.timestamp,
                        marker: packet.header.marker,
                        payload: packet.payload,
                        extensions: Vec::new(),
                    });
                }
                Output::Event(Event::DataChannel(pulsebeam_rtc::DataChannelEvent::Message {
                    channel,
                    message,
                    ..
                })) => {
                    server_data.push(message.clone());
                    connection
                        .send_data(point(world.now()), channel, message)
                        .unwrap();
                }
                Output::Event(_) => {}
                Output::Idle { .. } => break,
                Output::Closed(reason) => panic!("server closed: {reason:?}"),
                _ => panic!("unknown output"),
            }
        }
        let after = connection.stats().connection;
        let committed = after.transmitted_rtp_bytes + after.transmitted_padding_bytes
            - before.transmitted_rtp_bytes
            - before.transmitted_padding_bytes;
        if received_twcc && before.rtp_bytes_in_flight + committed > after.rtp_bytes_in_flight {
            accounted_feedback = true;
        }
        while let Some(media) = pending.pop_front() {
            match connection.write_rtp(point(world.now()), &sender, media) {
                Ok(())
                | Err(pulsebeam_rtc::RejectedRtp {
                    reason: pulsebeam_rtc::WriteError::WouldBlock,
                    ..
                }) => {}
                Err(error) => panic!("media command: {error:?}"),
            }
        }
        observe_connection(&mut session, peer, &mut peer_connected);
        while let Some(frame) = session.try_audio_frame(receiver).unwrap() {
            assert_eq!(frame.data, [0xf8, 0xff, 0xfe]);
            outbound += 1;
        }
        while let Some(event) = session.try_channel_event(channel).unwrap() {
            if let DataChannelEvent::Message(message) = event {
                client_data.push(message);
            }
        }
        if session.channel_state(channel).unwrap() == DataChannelState::Open && !sent_data {
            assert_eq!(
                session
                    .send(channel, DataChannelMessage::text("controlled text"))
                    .unwrap(),
                DataChannelSendResult::Sent
            );
            assert_eq!(
                session
                    .send(channel, DataChannelMessage::binary(vec![0, 255, 17]))
                    .unwrap(),
                DataChannelSendResult::Sent
            );
            sent_data = true;
        }
        if connected && peer_connected && media_start_tick.is_none() {
            media_start_tick = Some(tick + FRAME_TICKS);
        }
        if let Some(start_tick) = media_start_tick
            && (start_tick..start_tick + MEDIA_FRAMES * FRAME_TICKS).contains(&tick)
            && (tick - start_tick).is_multiple_of(FRAME_TICKS)
        {
            assert!(
                connected && peer_connected,
                "scheduled media requires connection: server={connected} peer={peer_connected} stats={:?}",
                connection.stats()
            );
            session
                .push_opus_at(
                    source,
                    &OpusInputFrame {
                        data: vec![0xf8, 0xff, 0xfe],
                        rtp_timestamp: tick * 48,
                        samples_per_channel: 960,
                    },
                    world.now(),
                )
                .unwrap();
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    eprintln!(
        "connected={connected}/{peer_connected} media_start_tick={media_start_tick:?} media={inbound}/{outbound} feedback={feedback}, stats={:?}",
        connection.stats()
    );
    assert!(connected && peer_connected);
    assert!(
        inbound >= 10 && outbound >= 10,
        "authenticated bidirectional Opus"
    );
    assert!(feedback > 0, "native client generated TWCC");
    assert!(
        accounted_feedback,
        "authenticated native TWCC reduced committed RTP bytes in flight before history expiry"
    );
    assert_eq!(
        server_data,
        vec![
            pulsebeam_rtc::DataMessage::Text(Bytes::from_static(b"controlled text")),
            pulsebeam_rtc::DataMessage::Binary(Bytes::from_static(&[0, 255, 17]))
        ]
    );
    assert_eq!(
        client_data,
        vec![
            DataChannelMessage::text("controlled text"),
            DataChannelMessage::binary(vec![0, 255, 17])
        ]
    );
    assert!(
        connection.stats().connection.rtp_bytes_in_flight
            < connection.stats().connection.transmitted_rtp_bytes
    );
    (inbound, outbound, feedback)
}

#[test]
#[allow(
    clippy::disallowed_types,
    reason = "single-threaded native boundary test constructs immutable public API payloads without cross-shard sharing"
)]
fn controlled_libwebrtc_acknowledges_rtx_padding_before_primary_media() {
    use bytes::Bytes;

    let start = Instant::now();
    let world = ControlledWorld::acquire(8324, Duration::from_secs(10)).unwrap();
    let network = world.create_network().unwrap();
    let client = network
        .register_endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .unwrap();
    let server = network
        .register_endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)))
        .unwrap();
    let socket = server.bind_udp(41000).unwrap();
    let format = VideoCodecFormat::new("H264")
        .with_parameter("level-asymmetry-allowed", "1")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f");
    let (mut session, peer) = native_peer(&world, &client, Some(format));
    let source = session.create_video_source().unwrap();
    let transceiver = session
        .publish_video(
            peer,
            source,
            "video",
            RtpTransceiverDirection::SendReceive,
            &[],
        )
        .unwrap();
    let receiver = session.receiver(transceiver).unwrap();
    session.attach_encoded_video(receiver).unwrap();
    let offer = explicit_offer(&world, &mut session, peer);
    let origin = world.now();
    let point = |now: Duration| start + (now - origin);
    let local = SocketAddr::new(socket.local_address().ip(), socket.local_address().port());
    let config = ConnectionConfig {
        local_candidates: vec![LocalCandidate::Udp(local)],
        ..ConnectionConfig::default()
    };
    let accepted = RtcConnection::accept(
        config,
        SdpOffer::new(offer.sdp),
        point(world.now()),
        std::time::UNIX_EPOCH,
        ConnectionEntropy::new([19; 32]),
    )
    .unwrap();
    assert_eq!(accepted.session.senders.len(), 1);

    assert!(
        accepted.session.senders[0]
            .codec
            .retransmission_payload_type
            .is_some()
    );
    assert_eq!(
        accepted.session.feedback,
        Some(pulsebeam_rtc::PacketFeedbackKind::TransportWide)
    );
    let rtx_payload_type = accepted
        .answer
        .as_str()
        .lines()
        .find_map(|line| {
            let mapping = line.strip_prefix("a=rtpmap:")?;
            let (payload_type, codec) = mapping.split_once(' ')?;
            codec
                .eq_ignore_ascii_case("rtx/90000")
                .then(|| payload_type.parse::<u8>().unwrap())
        })
        .expect("negotiated RTX payload type");
    apply_answer(&world, &mut session, peer, accepted.answer.as_str());
    assert_eq!(
        session.current_direction_value(transceiver).unwrap(),
        Some(RtpTransceiverDirectionValue::SendReceive)
    );
    let mut connection = accepted.connection;
    connection.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(1_000_000)));
    let mut connected = false;
    let mut peer_connected = false;
    let mut probes = 0;
    let mut feedback = 0;
    let mut accounted_feedback = false;
    for _ in 0..2_000 {
        world.pump(512);
        let mut received_twcc = false;
        while let Some(packet) = network.next_packet() {
            assert_eq!(packet.kind, OutboundKind::Udp);
            if packet.destination == socket.local_address() && is_twcc(&packet.payload) {
                feedback += 1;
                received_twcc = true;
            }
            match network.deliver(packet.id) {
                Ok(()) => {}
                Err(NetworkError::DestinationUnavailable)
                    if packet.source == socket.local_address()
                        && packet.payload.get(4..8) == Some(&[0x21, 0x12, 0xa4, 0x42][..]) => {}
                Err(error) => panic!("virtual video delivery {packet:?}: {error:?}"),
            }
        }
        while let Some(packet) = socket.try_receive() {
            connection
                .receive(
                    point(world.now()),
                    point(world.now()),
                    NetworkInput::Udp {
                        local,
                        remote: SocketAddr::new(packet.source.ip(), packet.source.port()),
                        ecn: None,
                        payload: Bytes::from(packet.payload),
                    },
                )
                .unwrap();
        }
        let before = connection.stats().connection;
        for _ in 0..512 {
            match connection.poll(point(world.now())) {
                Output::Transmit(packet) => {
                    if packet.payload.first().is_some_and(|byte| byte >> 6 == 2)
                        && packet
                            .payload
                            .get(1)
                            .is_some_and(|byte| byte & 0x7f == rtx_payload_type)
                    {
                        assert_ne!(packet.payload[0] & 0x20, 0, "RTX probe is RTP padding");
                        let ssrc = u32::from_be_bytes(packet.payload[8..12].try_into().unwrap());
                        assert_ne!(ssrc, 0);
                        probes += 1;
                    }
                    let TransmitTarget::Udp { remote, .. } = packet.target else {
                        panic!("unexpected video TCP transport")
                    };
                    socket
                        .send_to(
                            NetworkAddress::new(remote.ip(), remote.port()).unwrap(),
                            packet.payload.to_vec(),
                        )
                        .unwrap();
                }
                Output::Event(Event::Connected) => connected = true,
                Output::Event(Event::Rtp { .. }) => {
                    panic!("padding must not deliver bogus media")
                }
                Output::Event(_) => {}
                Output::Idle { .. } => break,
                Output::Closed(reason) => panic!("video server closed: {reason:?}"),
                _ => panic!("unknown video output"),
            }
        }
        let after = connection.stats().connection;
        let committed = after.transmitted_padding_bytes - before.transmitted_padding_bytes;
        if received_twcc && before.rtp_bytes_in_flight + committed > after.rtp_bytes_in_flight {
            accounted_feedback = true;
        }
        observe_connection(&mut session, peer, &mut peer_connected);
        assert!(
            session.try_video_frame(receiver).unwrap().is_none(),
            "padding is not a native video frame"
        );
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert!(connected && peer_connected);
    assert!(probes > 0, "wire-visible negotiated RTX padding");
    assert!(
        feedback > 0,
        "native video peer generated TWCC before primary media"
    );
    assert!(
        accounted_feedback,
        "authenticated TWCC retired RTX padding before history expiry"
    );
    assert_eq!(connection.stats().connection.transmitted_rtp_bytes, 0);
}

#[test]
fn controlled_libwebrtc_reaches_production_connection() {
    let start = Instant::now();
    assert_eq!(
        exercise(731, start),
        exercise(731, start),
        "same-seed controlled replay"
    );
}
