use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

#[path = "support/isolated.rs"]
mod isolated;

#[cfg(target_os = "linux")]
fn native_thread_ids() -> BTreeSet<std::ffi::OsString> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect()
}

#[path = "support/managed_signaling.rs"]
mod signaling;
use pulsebeam_webrtc_sys::*;
use signaling::{Managed, completed, gathered, managed, negotiate, start_gathering};

#[test]
fn peers_share_a_caller_pumped_thread_and_reject_threaded_configurations() {
    if isolated::run_in_child(
        "peers_share_a_caller_pumped_thread_and_reject_threaded_configurations",
    ) {
        return;
    }
    let world = ControlledWorld::acquire(30, Duration::from_secs(1)).unwrap();
    assert!(ControlledWorld::acquire(31, world.now()).is_err());
    assert!(!world.pump(1024).blocked);
    assert_eq!(world.next_deadline(), None);
    let mismatched = ManualClock::new(world.now()).unwrap();
    #[cfg(target_os = "linux")]
    let threads_before = native_thread_ids();
    assert!(ControlledSimulatedNetwork::new(&mismatched, world.driver()).is_err());
    let network = world.create_network().unwrap();
    let endpoint = network
        .register_endpoint(Ipv4Addr::new(10, 30, 0, 1).into())
        .unwrap();
    let remote = network
        .register_endpoint(Ipv4Addr::new(10, 30, 0, 2).into())
        .unwrap();
    let remote_ip = Ipv4Addr::new(10, 30, 0, 2).into();
    assert!(network.add_dns_record("", remote_ip).is_err());
    network.add_dns_record("relay.test", remote_ip).unwrap();
    endpoint
        .packet_socket_factory()
        .unwrap()
        .require_dns()
        .unwrap();
    let mut sender = endpoint.bind_udp(4100).unwrap();
    let mut receiver = remote.bind_udp(4200).unwrap();
    sender
        .send_to(receiver.local_address(), b"late".to_vec())
        .unwrap();
    let late = network.next_packet().unwrap();
    sender
        .send_to(receiver.local_address(), b"early".to_vec())
        .unwrap();
    let early = network.next_packet().unwrap();
    network.deliver(early.id).unwrap();
    assert_eq!(receiver.try_receive().unwrap().payload, b"early");
    world.advance(Duration::from_millis(7)).unwrap();
    network.deliver_copy(late.id).unwrap();
    network.deliver(late.id).unwrap();
    assert_eq!(receiver.try_receive().unwrap().payload, b"late");
    assert_eq!(receiver.try_receive().unwrap().payload, b"late");
    sender
        .send_to(receiver.local_address(), b"lost".to_vec())
        .unwrap();
    network
        .drop_packet(network.next_packet().unwrap().id)
        .unwrap();
    assert!(receiver.try_receive().is_none());
    sender.close();
    receiver.close();
    drop(sender);
    drop(receiver);
    let runtime = || world.runtime().unwrap().with_endpoint(&endpoint).unwrap();
    let wrong = TaskQueueFactory::cooperative(&mismatched).unwrap();
    assert!(
        Session::with_runtime(runtime(), Default::default())
            .task_queue_factory(&wrong)
            .build()
            .is_err()
    );
    #[cfg(feature = "native")]
    assert!(
        Session::with_runtime(runtime(), Default::default())
            .native_audio(AudioDeviceLayer::PlatformDefault)
            .build()
            .is_err()
    );
    assert!(Session::new(Default::default()).is_err());
    let mut session = managed(&world, &endpoint);
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    let channel = session
        .create_channel(
            peer,
            "async-controlled",
            DataChannelConfiguration {
                priority: Some(pulsebeam_webrtc_sys::DataChannelPriority::Custom(67)),
                max_retransmits: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        session.channel_configuration(channel).unwrap().priority,
        Some(pulsebeam_webrtc_sys::DataChannelPriority::Custom(67))
    );
    assert!(!session.channel_reliable(channel).unwrap());
    assert!(!world.pump(1024).blocked);
    let negotiation = std::iter::from_fn(|| session.try_peer_event(peer).unwrap())
        .find_map(|event| {
            if let SessionEvent::NegotiationNeeded { event_id } = event {
                Some(event_id)
            } else {
                None
            }
        })
        .expect("native negotiation event was not delivered");
    assert!(
        session
            .should_fire_negotiation_needed(peer, negotiation)
            .unwrap()
    );
    assert!(
        !session
            .should_fire_negotiation_needed(peer, u32::MAX)
            .unwrap()
    );
    let mut admitted = BTreeSet::new();
    for _ in 0..64 {
        admitted.insert(
            session
                .send_async(channel, DataChannelMessage::binary([1]))
                .unwrap()
                .get(),
        );
    }
    assert_eq!(
        session
            .send_async(channel, DataChannelMessage::binary([2]))
            .unwrap_err()
            .kind,
        PeerErrorKind::ResourceExhausted
    );
    // No autonomous work: the caller must run the driver's posted send tasks.
    assert!(!matches!(
        session.try_channel_event(channel).unwrap(),
        Some(DataChannelEvent::SendComplete(_))
    ));
    assert!(!world.pump(1024).blocked);
    while let Some(event) = session.try_channel_event(channel).unwrap() {
        if let DataChannelEvent::SendComplete(done) = event {
            assert!(admitted.remove(&done.send_id.get()));
            assert!(done.result.is_err());
        }
    }
    assert!(admitted.is_empty());
    session.release_channel(channel);
    #[cfg(target_os = "linux")]
    assert!(
        native_thread_ids().is_subset(&threads_before),
        "constructing and asynchronously using a controlled peer started an OS thread"
    );
    let mut events = Vec::new();
    let id = session.create_offer(peer).unwrap();
    assert!(
        completed(
            &mut || pump(&world, &network),
            &mut session,
            peer,
            id,
            &mut events
        )
        .is_some()
    );
    let id = session.set_local_description_auto(peer).unwrap();
    assert!(
        completed(
            &mut || pump(&world, &network),
            &mut session,
            peer,
            id,
            &mut events
        )
        .is_none()
    );
    assert!(session.descriptions(peer).unwrap().pending_local.is_some());
    gathered(
        &mut || pump(&world, &network),
        &mut session,
        peer,
        &mut events,
    );
    assert!(
        !session
            .should_fire_negotiation_needed(peer, negotiation)
            .unwrap()
    );
    session.restart_ice(peer).unwrap();
    let mut init = RtpTransceiverInit::default();
    init.set_direction(RtpTransceiverDirectionValue::ReceiveOnly);
    session
        .add_transceiver(peer, MediaType::Video, &init)
        .unwrap();
    let id = session.create_offer(peer).unwrap();
    assert!(
        completed(
            &mut || pump(&world, &network),
            &mut session,
            peer,
            id,
            &mut events
        )
        .is_some()
    );
    let id = session.set_local_description_auto(peer).unwrap();
    assert!(
        completed(
            &mut || pump(&world, &network),
            &mut session,
            peer,
            id,
            &mut events
        )
        .is_none()
    );
    #[cfg(target_os = "linux")]
    assert!(native_thread_ids().is_subset(&threads_before));
    let source = session.create_raw_video_source().unwrap();
    let video = session
        .publish_video(
            peer,
            source,
            "raw-video",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    assert_eq!(
        session.transceiver_media_type(video).unwrap(),
        MediaType::Video
    );
    let source = session.create_pcm_source().unwrap();
    let audio = session
        .publish_pcm(peer, source, "raw-audio", RtpTransceiverDirection::SendOnly)
        .unwrap();
    assert_eq!(
        session.transceiver_media_type(audio).unwrap(),
        MediaType::Audio
    );
    for media in ["audio", "video"] {
        for local in [true, false] {
            let description = SessionDescription {
                kind: SessionDescriptionType::Offer,
                sdp: format!("v=0\r\nm={media} 9 UDP/TLS/RTP/SAVPF 96\r\n"),
            };
            let rejected = if local {
                session.set_local_description(peer, description).unwrap()
            } else {
                session.set_remote_description(peer, description).unwrap()
            };
            let result = (0..1024)
                .find_map(|_| {
                    world.pump(64);
                    while let Some(event) = session.try_peer_event(peer).unwrap() {
                        if let SessionEvent::OperationComplete(done) = event
                            && done.operation_id == rejected
                        {
                            return Some(done);
                        }
                    }
                    None
                })
                .expect("native SDP parse completion");
            // Deliberately malformed SDP reaches the real parser in both
            // modes, instead of being replaced by UnsupportedOperation.
            assert_eq!(result.result.unwrap_err().kind, PeerErrorKind::Syntax);
        }
    }
    session.close_peer(peer).unwrap();

    let dns_peer = session
        .create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec!["stun:relay.test:3478".into()],
                username: String::new(),
                password: String::new(),
            }],
            ..PeerConfiguration::default()
        })
        .unwrap();
    start_gathering(&mut || pump(&world, &network), &mut session, dns_peer);
    let mut resolved_stun = false;
    for _ in 0..10_000 {
        assert!(!world.pump(1024).blocked);
        while let Some(packet) = network.next_packet() {
            if packet.destination.ip() == remote_ip && packet.destination.port() == 3478 {
                resolved_stun = true;
            }
            network.drop_packet(packet.id).unwrap();
        }
        if resolved_stun {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert!(
        resolved_stun,
        "DNS answer did not reach the UDP STUN socket"
    );
    session.close_peer(dns_peer).unwrap();

    let tcp_peer = session
        .create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec!["turn:relay.test:3478?transport=tcp".into()],
                username: "client".into(),
                password: "secret".into(),
            }],
            ..PeerConfiguration::default()
        })
        .unwrap();
    start_gathering(&mut || pump(&world, &network), &mut session, tcp_peer);
    let mut connected = None;
    let mut sent_tcp_data = false;
    for _ in 0..10_000 {
        assert!(!world.pump(1024).blocked);
        while let Some(packet) = network.next_packet() {
            match packet.kind {
                OutboundKind::TcpConnect => {
                    assert_eq!(packet.destination.ip(), remote_ip);
                    assert_eq!(packet.destination.port(), 3478);
                    connected = Some((packet.destination, packet.source));
                    network.deliver(packet.id).unwrap();
                }
                OutboundKind::TcpData => {
                    assert!(connected.is_some());
                    assert!(!packet.payload.is_empty());
                    sent_tcp_data = true;
                    network.drop_packet(packet.id).unwrap();
                }
                OutboundKind::Udp => network.drop_packet(packet.id).unwrap(),
            }
        }
        if sent_tcp_data {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    let (source, destination) = connected.expect("TURN TCP never attempted to connect");
    assert!(sent_tcp_data, "TURN TCP sent no bytes after connect");
    // The driver controls the inbound byte stream independently of the
    // outbound TURN request. Malformed server bytes must not crash the peer.
    network
        .inject_tcp_data(source, destination, &[0, 0, 0, 0])
        .unwrap();
    assert!(!world.pump(1024).blocked);
    session.close_peer(tcp_peer).unwrap();
    assert!(network.inject_tcp_data(source, destination, &[]).is_err());

    // TLS must run through the same caller-driven TCP byte stream. The
    // externally delivered connect releases a genuine client handshake; no
    // server certificate or TURN relay success is asserted by this fixture.
    let tls_peer = session
        .create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec!["turns:relay.test:5349?transport=tcp".into()],
                username: "client".into(),
                password: "secret".into(),
            }],
            ..PeerConfiguration::default()
        })
        .unwrap();
    start_gathering(&mut || pump(&world, &network), &mut session, tls_peer);
    let mut tls_connect = false;
    let mut client_hello = false;
    for _ in 0..10_000 {
        assert!(!world.pump(1024).blocked);
        while let Some(packet) = network.next_packet() {
            match packet.kind {
                OutboundKind::TcpConnect => {
                    assert_eq!(packet.destination.ip(), remote_ip);
                    assert_eq!(packet.destination.port(), 5349);
                    tls_connect = true;
                    network.deliver(packet.id).unwrap();
                }
                OutboundKind::TcpData => {
                    assert!(tls_connect);
                    // TLS handshake record (not plaintext TURN STUN framing).
                    if packet.payload.starts_with(&[0x16, 0x03]) {
                        client_hello = true;
                    }
                    network.drop_packet(packet.id).unwrap();
                }
                OutboundKind::Udp => network.drop_packet(packet.id).unwrap(),
            }
        }
        if client_hello {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert!(tls_connect, "TURN/TLS never attempted to connect");
    assert!(client_hello, "TURN/TLS never sent a client handshake");
    session.close_peer(tls_peer).unwrap();
    drop(remote);

    let pending = session.create_peer(PeerConfiguration::default()).unwrap();
    let id = session.create_offer(pending).unwrap();
    session.close_peer(pending).unwrap();
    assert!(!world.pump(1024).blocked);
    let mut results = 0;
    while let Some(event) = session.try_peer_event(pending).unwrap() {
        if let SessionEvent::OperationComplete(done) = event {
            assert_eq!(done.operation_id, id);
            assert!(done.result.is_err());
            results += 1;
        }
    }
    assert_eq!(results, 1);
    drop(session);
    drop(endpoint);
    drop(network);
    drop(world);
    assert!(ControlledWorld::acquire(31, Duration::from_secs(1)).is_ok());
}

trait PacketDelivery {
    fn deliver_ready(&self) -> usize;
}

impl PacketDelivery for ControlledSimulatedNetwork {
    fn deliver_ready(&self) -> usize {
        let mut delivered = 0;
        while let Some(packet) = self.next_packet() {
            self.deliver(packet.id).unwrap();
            delivered += 1;
        }
        delivered
    }
}

struct FirstDtlsFlightLoss {
    network: ControlledSimulatedNetwork,
    dropped: std::cell::Cell<bool>,
}

impl std::ops::Deref for FirstDtlsFlightLoss {
    type Target = ControlledSimulatedNetwork;

    fn deref(&self) -> &Self::Target {
        &self.network
    }
}

impl PacketDelivery for FirstDtlsFlightLoss {
    fn deliver_ready(&self) -> usize {
        let mut delivered = 0;
        while let Some(packet) = self.network.next_packet() {
            delivered += 1;
            // DTLS handshake record, not STUN. Fault injection never substitutes
            // a handshake response: recovery must come from native retransmission.
            if packet.kind == OutboundKind::Udp
                && packet.payload.starts_with(&[0x16, 0xfe])
                && !self.dropped.replace(true)
            {
                self.network.drop_packet(packet.id).unwrap();
            } else {
                self.network.deliver(packet.id).unwrap();
            }
        }
        delivered
    }
}

fn pump(world: &ControlledWorld, network: &impl PacketDelivery) {
    let turn = world.pump(1024);
    assert!(!turn.blocked);
    let delivered = network.deliver_ready();
    if turn.dispatched == 0
        && delivered == 0
        && let Some(deadline) = world.next_deadline()
        && deadline > world.now()
    {
        world.advance(deadline - world.now()).unwrap();
    }
}

fn check_stats(
    world: &ControlledWorld,
    network: &impl PacketDelivery,
    session: &mut Managed,
    peer: SessionPeerId,
) {
    let stats_id = session.request_stats(peer).unwrap();
    assert_eq!(
        session.request_stats(peer).unwrap_err().kind,
        PeerErrorKind::InvalidState
    );
    let mut snapshot = None;
    for _ in 0..10_000 {
        if let Some(event) = session.try_peer_event(peer).unwrap() {
            match event {
                SessionEvent::Stats(stats) if stats.operation_id == stats_id => {
                    snapshot = Some(stats);
                    break;
                }
                SessionEvent::OperationComplete(completion)
                    if completion.operation_id == stats_id =>
                {
                    panic!("stats failed: {:?}", completion.result);
                }
                _ => {}
            }
        }
        pump(world, network);
    }
    let snapshot = snapshot.expect("stats snapshot did not arrive");
    let records = snapshot.records();
    assert!(records.len() <= 256);
    let pairs: Vec<_> = records
        .iter()
        .filter_map(|record| {
            if let PeerStatsRecord::CandidatePair(pair) = record {
                Some(pair.id.as_slice())
            } else {
                None
            }
        })
        .collect();
    assert!(records.iter().any(|record| {
        matches!(record, PeerStatsRecord::Transport(transport)
            if transport.selected_candidate_pair_id.as_ref().is_some_and(|id| pairs.contains(&id.as_slice())))
    }));
    assert!(
        session.request_stats(peer).is_ok(),
        "snapshot consumption frees the capacity"
    );
}

fn exchange(
    world: &ControlledWorld,
    network: &impl PacketDelivery,
    a: (&mut Managed, SessionChannelId, DataChannelMessage),
    b: (&mut Managed, SessionChannelId, DataChannelMessage),
) -> (Vec<DataChannelMessage>, Vec<DataChannelMessage>) {
    let (a, alice_channel, from_alice) = a;
    let (b, bob_channel, from_bob) = b;
    assert_eq!(
        a.send(alice_channel, from_alice.clone()).unwrap(),
        DataChannelSendResult::Sent
    );
    assert_eq!(
        b.send(bob_channel, from_bob.clone()).unwrap(),
        DataChannelSendResult::Sent
    );
    let mut received_by_alice = Vec::new();
    let mut received_by_bob = Vec::new();
    for _ in 0..10_000 {
        pump(world, network);
        for (session, channel, messages) in [
            (&mut *a, alice_channel, &mut received_by_alice),
            (&mut *b, bob_channel, &mut received_by_bob),
        ] {
            while let Some(event) = session.try_channel_event(channel).unwrap() {
                if let DataChannelEvent::Message(message) = event {
                    messages.push(message);
                }
            }
        }
        if !received_by_alice.is_empty() && !received_by_bob.is_empty() {
            break;
        }
    }
    assert_eq!(received_by_alice, [from_bob]);
    assert_eq!(received_by_bob, [from_alice]);
    (received_by_alice, received_by_bob)
}
fn connection_trace(event: &SessionEvent) -> Option<ConnectionState> {
    match event {
        SessionEvent::ConnectionStateChanged(state) => Some(*state),
        _ => None,
    }
}

#[test]
fn two_peers_retransmit_lost_dtls_flight_with_virtual_time_only() {
    if isolated::run_in_child("two_peers_retransmit_lost_dtls_flight_with_virtual_time_only") {
        return;
    }
    assert_eq!(connect_with_seed(), connect_with_seed());
}

fn connect_with_seed() -> (
    Vec<ConnectionState>,
    Vec<ConnectionState>,
    Vec<DataChannelMessage>,
    Vec<DataChannelMessage>,
) {
    let world = ControlledWorld::acquire(0x53eed, Duration::from_secs(1)).unwrap();
    let network = FirstDtlsFlightLoss {
        network: world.create_network().unwrap(),
        dropped: std::cell::Cell::new(false),
    };
    let handshake_started = world.now();
    let handshake_deadline = handshake_started + Duration::from_secs(5);
    #[cfg(target_os = "linux")]
    let threads_before = native_thread_ids();
    let endpoint_a = network
        .register_endpoint(Ipv4Addr::new(10, 31, 0, 1).into())
        .unwrap();
    let endpoint_b = network
        .register_endpoint(Ipv4Addr::new(10, 31, 0, 2).into())
        .unwrap();
    let mut a = managed(&world, &endpoint_a);
    let mut b = managed(&world, &endpoint_b);
    let alice = a.create_peer(PeerConfiguration::default()).unwrap();
    let bob = b.create_peer(PeerConfiguration::default()).unwrap();
    let alice_channel = a
        .create_channel(alice, "controlled", DataChannelConfiguration::default())
        .unwrap();
    let negotiated = DataChannelConfiguration {
        negotiated: true,
        id: Some(2),
        ..Default::default()
    };
    let left = a
        .create_channel(alice, "restart-probe", negotiated.clone())
        .unwrap();
    let right = b.create_channel(bob, "restart-probe", negotiated).unwrap();
    assert!(
        a.create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec!["turns:127.0.0.1:5349".into()],
                username: String::new(),
                password: String::new()
            }],
            ..PeerConfiguration::default()
        })
        .is_err()
    );
    let (alice_events, mut bob_events) = negotiate(
        &mut || pump(&world, &network),
        |_| {},
        &mut a,
        alice,
        &mut b,
        bob,
    );
    let mut alice_trace: Vec<_> = alice_events.iter().filter_map(connection_trace).collect();
    let mut bob_trace: Vec<_> = bob_events.iter().filter_map(connection_trace).collect();
    let mut bob_channel = bob_events
        .iter()
        .position(|event| matches!(event, SessionEvent::DataChannel { .. }))
        .map(|index| match bob_events.remove(index) {
            SessionEvent::DataChannel { channel, .. } => channel,
            _ => unreachable!(),
        });
    let mut alice_connected = alice_trace.contains(&ConnectionState::Connected);
    let mut bob_connected = bob_trace.contains(&ConnectionState::Connected);
    for _ in 0..10_000 {
        while let Some(event) = a.try_peer_event(alice).unwrap() {
            if let Some(state) = connection_trace(&event) {
                alice_connected |= state == ConnectionState::Connected;
                alice_trace.push(state);
            }
        }
        while let Some(event) = b.try_peer_event(bob).unwrap() {
            if let SessionEvent::DataChannel { channel, .. } = event {
                assert!(bob_channel.replace(channel).is_none());
            } else if let Some(state) = connection_trace(&event) {
                bob_connected |= state == ConnectionState::Connected;
                bob_trace.push(state);
            }
        }
        if (alice_connected && bob_connected && bob_channel.is_some())
            || world.now() >= handshake_deadline
        {
            break;
        }
        pump(&world, &network);
    }
    assert!(
        alice_connected && bob_connected,
        "native ICE/DTLS did not connect within five virtual seconds after first-flight loss"
    );
    assert!(
        network.dropped.get(),
        "the DTLS loss fault was not exercised"
    );
    let bob_channel = bob_channel.expect("remote data channel was not announced");
    for _ in 0..10_000 {
        if (a.channel_state(alice_channel).unwrap() == DataChannelState::Open
            && b.channel_state(bob_channel).unwrap() == DataChannelState::Open)
            || world.now() >= handshake_deadline
        {
            break;
        }
        pump(&world, &network);
    }
    assert_eq!(
        a.channel_state(alice_channel).unwrap(),
        DataChannelState::Open
    );
    assert_eq!(
        b.channel_state(bob_channel).unwrap(),
        DataChannelState::Open
    );
    assert!(
        world.now() <= handshake_deadline,
        "DTLS/SCTP startup exceeded five virtual seconds"
    );
    let (received_by_alice, received_by_bob) = exchange(
        &world,
        &network,
        (
            &mut a,
            alice_channel,
            DataChannelMessage::binary([1, 2, 3, 0]),
        ),
        (&mut b, bob_channel, DataChannelMessage::text("from bob")),
    );
    check_stats(&world, &network, &mut a, alice);
    let ufrag = |session: &Managed| {
        session
            .descriptions(alice)
            .unwrap()
            .current_local
            .unwrap()
            .sdp
            .lines()
            .find_map(|line| line.strip_prefix("a=ice-ufrag:"))
            .unwrap()
            .to_owned()
    };
    let old = ufrag(&a);
    a.restart_ice(alice).unwrap();
    negotiate(
        &mut || pump(&world, &network),
        |_| {},
        &mut a,
        alice,
        &mut b,
        bob,
    );
    assert_ne!(ufrag(&a), old);
    exchange(
        &world,
        &network,
        (
            &mut a,
            left,
            DataChannelMessage::binary(b"alice-after-restart"),
        ),
        (
            &mut b,
            right,
            DataChannelMessage::binary(b"bob-after-restart"),
        ),
    );
    #[cfg(target_os = "linux")]
    assert!(native_thread_ids().is_subset(&threads_before));
    a.close_channel(alice_channel).unwrap();
    b.close_channel(bob_channel).unwrap();
    a.close_peer(alice).unwrap();
    b.close_peer(bob).unwrap();
    (alice_trace, bob_trace, received_by_alice, received_by_bob)
}

#[test]
fn simulated_stun_gathers_server_reflexive_candidates() {
    if isolated::run_in_child("simulated_stun_gathers_server_reflexive_candidates") {
        return;
    }
    let world = ControlledWorld::acquire(31, Duration::from_secs(1)).unwrap();
    for (client_ip, server_ip, mapped_ip) in [
        ("10.20.0.1", "10.20.0.3", "198.51.100.40"),
        ("2001:db8::1", "2001:db8::3", "2001:db8:1::40"),
    ] {
        let network = world.create_network().unwrap();
        let endpoint = network
            .register_endpoint(client_ip.parse().unwrap())
            .unwrap();
        let server = network
            .register_endpoint(server_ip.parse().unwrap())
            .unwrap();
        let server_socket = server.bind_udp(3478).unwrap();
        let mapped_ip: IpAddr = mapped_ip.parse().unwrap();
        let url = format!(
            "stun:{}",
            std::net::SocketAddr::new(server_ip.parse().unwrap(), 3478)
        );
        let mut session = managed(&world, &endpoint);
        let peer = session
            .create_peer(PeerConfiguration {
                ice_servers: vec![IceServer {
                    urls: vec![url],
                    username: String::new(),
                    password: String::new(),
                }],
                ..Default::default()
            })
            .unwrap();
        start_gathering(&mut || pump(&world, &network), &mut session, peer);
        let mut responded = false;
        let mut gathered = false;
        for _ in 0..10_000 {
            assert!(!world.pump(1024).blocked);
            while let Some(event) = session.try_peer_event(peer).unwrap() {
                gathered |= matches!(
                    event,
                    SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
                );
            }
            while let Some(packet) = network.next_packet() {
                if packet.destination == server_socket.local_address() {
                    network.deliver(packet.id).unwrap();
                    while let Some(request) = server_socket.try_receive() {
                        let body = &request.payload;
                        assert!(body.len() >= 20 && body[0..2] == [0, 1]);
                        assert_eq!(&body[4..8], &[0x21, 0x12, 0xa4, 0x42]);
                        // RFC 5389 Binding Success with XOR-MAPPED-ADDRESS, using a
                        // different public mapping to distinguish srflx from host.
                        let (family, ip_octets): (u8, Vec<u8>) = match mapped_ip {
                            IpAddr::V4(ip) => (1, ip.octets().to_vec()),
                            IpAddr::V6(ip) => (2, ip.octets().to_vec()),
                        };
                        let attribute_size = ip_octets.len() + 4;
                        let mut response = vec![0x01, 0x01, 0, (attribute_size + 4) as u8];
                        response.extend_from_slice(&body[4..20]);
                        response.extend_from_slice(&[0, 0x20, 0, attribute_size as u8, 0, family]);
                        response.extend_from_slice(&(45678_u16 ^ 0x2112).to_be_bytes());
                        let key = &body[4..20];
                        response.extend(ip_octets.iter().zip(key).map(|(ip, mask)| ip ^ mask));
                        server_socket.send_to(request.source, response).unwrap();
                        responded = true;
                    }
                } else {
                    network.deliver(packet.id).unwrap();
                }
            }
            if responded && gathered {
                break;
            }
            world.advance(Duration::from_millis(1)).unwrap();
        }
        assert!(responded, "no STUN Binding Request reached the fixture");
        assert!(
            gathered,
            "ICE gathering did not complete after the Binding Success"
        );
        assert!(
            session
                .descriptions(peer)
                .unwrap()
                .pending_local
                .unwrap()
                .sdp
                .contains(" typ srflx "),
            "non-trickle SDP did not include the server-reflexive candidate"
        );
        session.close_peer(peer).unwrap();
    }
}
