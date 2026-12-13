//! A real TLS server driven entirely by caller-delivered simulated TCP bytes.
#[path = "support/tools.rs"]
mod tools;
#[path = "support/turnserver.rs"]
mod turnserver;
use native_test_support::{Shared, pause_for_native_callback, pause_for_native_progress};
use std::{
    collections::BTreeMap,
    fs,
    io::{Cursor, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    process::{Child, Stdio},
    time::{Duration, Instant},
};

#[path = "support/managed_signaling.rs"]
mod signaling;
use pulsebeam_webrtc_sys::*;
#[path = "support/isolated.rs"]
mod isolated;
use rustls::{
    ServerConfig, ServerConnection,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};

#[path = "support/tls_certificate.rs"]
mod tls_certificate;
use tls_certificate::certificate;

#[test]
fn turn_tls_exchanges_handshake_and_encrypted_turn_request_via_simulator() {
    if isolated::run_in_child(
        "turn_tls_exchanges_handshake_and_encrypted_turn_request_via_simulator",
    ) {
        return;
    }
    let temp =
        std::env::temp_dir().join(format!("pulsebeam-controlled-tls-{}", std::process::id()));
    fs::create_dir_all(&temp).unwrap();
    let (ca_pem, cert_der, key_der) = certificate(&temp);
    let config = ServerConfig::builder_with_provider(
        Shared::new(oxitls_rustcrypto_provider::provider()).into_arc(),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(cert_der)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
    )
    .unwrap();
    let mut server = ServerConnection::new(Shared::new(config).into_arc()).unwrap();
    let world = ControlledWorld::acquire(117, Duration::from_secs(1)).unwrap();
    let network = world.create_network().unwrap();
    let client_ip = Ipv4Addr::new(10, 71, 0, 1).into();
    let server_ip = Ipv4Addr::new(10, 71, 0, 2).into();
    let client = network.register_endpoint(client_ip).unwrap();
    let remote = network.register_endpoint(server_ip).unwrap();
    network.add_dns_record("relay.test", server_ip).unwrap();
    let mut session = signaling::managed(&world, &client);
    let peer = session
        .create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec!["turns:relay.test:5349?transport=tcp".into()],
                username: "client".into(),
                password: "secret".into(),
            }],
            turn_tls_ca_pem: Some(ca_pem),
            ..PeerConfiguration::default()
        })
        .unwrap();
    signaling::start_gathering(
        &mut || {
            assert!(!world.pump(1024).blocked);
        },
        &mut session,
        peer,
    );

    let mut connected = false;
    let mut request = false;
    for _ in 0..10_000 {
        assert!(!world.pump(1024).blocked);
        while let Some(packet) = network.next_packet() {
            match packet.kind {
                OutboundKind::TcpConnect => {
                    assert_eq!(packet.destination.ip(), server_ip);
                    assert_eq!(packet.destination.port(), 5349);
                    connected = true;
                    network.deliver(packet.id).unwrap();
                }
                OutboundKind::TcpData => {
                    assert!(connected);
                    server.read_tls(&mut Cursor::new(&packet.payload)).unwrap();
                    server.process_new_packets().unwrap();
                    let mut decrypted = [0u8; 1024];
                    match server.reader().read(&mut decrypted) {
                        Ok(size) if size > 0 => {
                            assert_eq!(decrypted[0] & 0b1100_0000, 0, "not a STUN request");
                            request = true;
                        }
                        Ok(_) | Err(_) => {}
                    }
                    network.drop_packet(packet.id).unwrap();
                    let mut response = Vec::new();
                    while server.wants_write() {
                        server.write_tls(&mut response).unwrap();
                    }
                    if !response.is_empty() {
                        network
                            .inject_tcp_data(packet.destination, packet.source, &response)
                            .unwrap();
                    }
                }
                OutboundKind::Udp => network.drop_packet(packet.id).unwrap(),
            }
        }
        if request {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert!(connected, "no simulated TCP connection");
    assert!(
        request,
        "no decrypted TURN request after verified TLS handshake"
    );
    session.close_peer(peer).unwrap();
    drop(session);
    drop(remote);
    drop(client);
    drop(network);
    drop(world);
    fs::remove_dir_all(temp).unwrap();
}

struct TurnServer(Child);

impl Drop for TurnServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn caller_delivered_turn_tls_authenticates_and_gathers_relay_candidate() {
    if isolated::run_in_child("caller_delivered_turn_tls_authenticates_and_gathers_relay_candidate")
    {
        return;
    }
    let temp = std::env::temp_dir().join(format!(
        "pulsebeam-controlled-coturn-{}",
        std::process::id()
    ));
    fs::create_dir_all(&temp).unwrap();
    let (ca_pem, _, _) = certificate(&temp);
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = TurnServer(
        turnserver::without_dtls()
            .args([
                "-n",
                "--no-cli",
                "--no-tcp",
                "--no-udp",
                "--no-multicast-peers",
                "--lt-cred-mech",
                "--realm=fixture.invalid",
                "--user=client:secret",
                "--listening-ip",
                "127.0.0.1",
                "--relay-ip",
                "127.0.0.1",
                "--tls-listening-port",
                &port.to_string(),
                "--cert",
                temp.join("server.pem").to_str().unwrap(),
                "--pkey",
                temp.join("server.key").to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let startup = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "coturn exited early"
        );
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
            break;
        }
        assert!(Instant::now() < startup, "coturn did not listen");
        pause_for_native_progress(Duration::from_millis(10));
    }

    let world = ControlledWorld::acquire(117, Duration::from_secs(1)).unwrap();
    let network = world.create_network().unwrap();
    let client = network
        .register_endpoint(Ipv4Addr::new(10, 72, 0, 1).into())
        .unwrap();
    let remote_ip = Ipv4Addr::new(10, 72, 0, 2).into();
    let remote = network.register_endpoint(remote_ip).unwrap();
    network.add_dns_record("relay.test", remote_ip).unwrap();
    let mut session = signaling::managed(&world, &client);
    let peer = session
        .create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec![format!("turns:relay.test:{port}?transport=tcp")],
                username: "client".into(),
                password: "secret".into(),
            }],
            ice_transport_policy: IceTransportPolicy::RelayOnly,
            turn_tls_ca_pem: Some(ca_pem),
            ..PeerConfiguration::default()
        })
        .unwrap();
    signaling::start_gathering(
        &mut || {
            assert!(!world.pump(1024).blocked);
        },
        &mut session,
        peer,
    );

    let mut streams: BTreeMap<NetworkAddress, TcpStream> = BTreeMap::new();
    let mut relayed = false;
    for iteration in 0..10_000 {
        assert!(!world.pump(1024).blocked);
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            if matches!(
                event,
                SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
            ) {
                let applied = session.descriptions(peer).unwrap();
                relayed =
                    applied.local().unwrap().sdp.lines().any(|line| {
                        line.starts_with("a=candidate:") && line.contains(" typ relay")
                    });
            }
        }
        while let Some(packet) = network.next_packet() {
            match packet.kind {
                OutboundKind::TcpConnect => {
                    assert_eq!(packet.destination.ip(), remote_ip);
                    assert_eq!(packet.destination.port(), port);
                    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                    stream.set_nonblocking(true).unwrap();
                    streams.insert(packet.source, stream);
                    network.deliver(packet.id).unwrap();
                }
                OutboundKind::TcpData => {
                    let stream = streams.get_mut(&packet.source).unwrap();
                    // Small TURN/TLS records fit the local socket buffer; a
                    // partial write would require a separate bridge buffer.
                    let sent = stream.write(&packet.payload).unwrap();
                    assert_eq!(sent, packet.payload.len());
                    network.drop_packet(packet.id).unwrap();
                }
                OutboundKind::Udp => network.drop_packet(packet.id).unwrap(),
            }
        }
        for (&local, stream) in &mut streams {
            let mut buffer = [0u8; 16_384];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        let source = NetworkAddress::new(remote_ip, port).unwrap();
                        network
                            .inject_tcp_data(source, local, &buffer[..size])
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("coturn bridge read: {error}"),
                }
            }
        }
        if relayed {
            break;
        }
        if iteration % 25 == 0 {
            pause_for_native_callback();
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert!(
        relayed,
        "TURN/TLS did not authenticate and gather a relay candidate"
    );
    session.close_peer(peer).unwrap();
    drop(session);
    drop(remote);
    drop(client);
    drop(network);
    drop(world);
    drop(server);
    fs::remove_dir_all(temp).unwrap();
}

struct TurnTlsPump<'a> {
    world: &'a ControlledWorld,
    network: &'a ControlledSimulatedNetwork,
    streams: BTreeMap<NetworkAddress, TcpStream>,
    server_ip: Ipv4Addr,
    server_port: u16,
    ticks: usize,
}

impl TurnTlsPump<'_> {
    fn tick(&mut self) {
        assert!(!self.world.pump(1024).blocked);
        for _ in 0..10_000 {
            let Some(packet) = self.network.next_packet() else {
                break;
            };
            match packet.kind {
                OutboundKind::TcpConnect => {
                    assert_eq!(
                        packet.destination.ip(),
                        std::net::IpAddr::V4(self.server_ip)
                    );
                    assert_eq!(packet.destination.port(), self.server_port);
                    let stream =
                        TcpStream::connect((Ipv4Addr::LOCALHOST, self.server_port)).unwrap();
                    stream.set_nonblocking(true).unwrap();
                    assert!(self.streams.insert(packet.source, stream).is_none());
                    self.network.deliver(packet.id).unwrap();
                }
                OutboundKind::TcpData => {
                    let stream = self.streams.get_mut(&packet.source).unwrap();
                    let sent = stream.write(&packet.payload).unwrap();
                    assert_eq!(sent, packet.payload.len());
                    self.network.drop_packet(packet.id).unwrap();
                }
                OutboundKind::Udp => self.network.drop_packet(packet.id).unwrap(),
            }
        }
        for (&local, stream) in &mut self.streams {
            let mut buffer = [0u8; 16_384];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(size) => {
                        self.network
                            .inject_tcp_data(
                                NetworkAddress::new(self.server_ip.into(), self.server_port)
                                    .unwrap(),
                                local,
                                &buffer[..size],
                            )
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("coturn bridge read: {error}"),
                }
            }
        }
        self.ticks += 1;
        if self.ticks.is_multiple_of(25) {
            pause_for_native_callback();
        }
        self.world.advance(Duration::from_millis(1)).unwrap();
    }
}

#[test]
fn two_caller_pumped_peers_connect_over_relay_only_turn_tls() {
    if isolated::run_in_child("two_caller_pumped_peers_connect_over_relay_only_turn_tls") {
        return;
    }
    let temp = std::env::temp_dir().join(format!(
        "pulsebeam-controlled-coturn-pair-{}",
        std::process::id()
    ));
    fs::create_dir_all(&temp).unwrap();
    let (ca_pem, _, _) = certificate(&temp);
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = TurnServer(
        turnserver::without_dtls()
            .args([
                "-n",
                "--no-cli",
                "--no-tcp",
                "--no-udp",
                "--no-multicast-peers",
                "--allow-loopback-peers",
                "--lt-cred-mech",
                "--realm=fixture.invalid",
                "--user=client:secret",
                "--listening-ip",
                "127.0.0.1",
                "--relay-ip",
                "127.0.0.1",
                "--tls-listening-port",
                &port.to_string(),
                "--cert",
                temp.join("server.pem").to_str().unwrap(),
                "--pkey",
                temp.join("server.key").to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let startup = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "coturn exited early"
        );
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok() {
            break;
        }
        assert!(Instant::now() < startup, "coturn did not listen");
        pause_for_native_progress(Duration::from_millis(10));
    }
    let world = ControlledWorld::acquire(117, Duration::from_secs(1)).unwrap();
    let network = world.create_network().unwrap();
    let server_ip = Ipv4Addr::new(10, 73, 0, 3);
    let _remote = network.register_endpoint(server_ip.into()).unwrap();
    network
        .add_dns_record("relay.test", server_ip.into())
        .unwrap();
    let a = network
        .register_endpoint(Ipv4Addr::new(10, 73, 0, 1).into())
        .unwrap();
    let b = network
        .register_endpoint(Ipv4Addr::new(10, 73, 0, 2).into())
        .unwrap();
    let mut left = signaling::managed(&world, &a);
    let mut right = signaling::managed(&world, &b);
    let configuration = || PeerConfiguration {
        ice_servers: vec![IceServer {
            urls: vec![format!("turns:relay.test:{port}?transport=tcp")],
            username: "client".into(),
            password: "secret".into(),
        }],
        ice_transport_policy: IceTransportPolicy::RelayOnly,
        turn_tls_ca_pem: Some(ca_pem.clone()),
        ..PeerConfiguration::default()
    };
    let alice = left.create_peer(configuration()).unwrap();
    let bob = right.create_peer(configuration()).unwrap();
    let alice_channel = left
        .create_channel(alice, "over-turn", DataChannelConfiguration::default())
        .unwrap();
    let mut pump = TurnTlsPump {
        world: &world,
        network: &network,
        streams: BTreeMap::new(),
        server_ip,
        server_port: port,
        ticks: 0,
    };
    let (mut a_events, mut b_events) = signaling::negotiate(
        &mut || pump.tick(),
        |sdp| {
            assert!(
                sdp.contains("typ relay"),
                "no relay candidate in gathered SDP"
            );
            assert!(
                !sdp.contains("typ host"),
                "host candidate bypassed relay-only policy"
            );
        },
        &mut left,
        alice,
        &mut right,
        bob,
    );
    let connected = |events: &[SessionEvent]| {
        events.iter().any(|e| {
            matches!(
                e,
                SessionEvent::ConnectionStateChanged(ConnectionState::Connected)
            )
        })
    };
    for _ in 0..30_000 {
        a_events.extend(std::iter::from_fn(|| left.try_peer_event(alice).unwrap()));
        b_events.extend(std::iter::from_fn(|| right.try_peer_event(bob).unwrap()));
        if connected(&a_events) && connected(&b_events) {
            break;
        }
        pump.tick();
    }
    assert!(
        connected(&a_events) && connected(&b_events),
        "relay-only TURN/TLS peers did not connect: alice={a_events:?}, bob={b_events:?}"
    );
    let mut bob_channel = None;
    for _ in 0..10_000 {
        b_events.extend(std::iter::from_fn(|| right.try_peer_event(bob).unwrap()));
        if let Some(index) = b_events
            .iter()
            .position(|event| matches!(event, SessionEvent::DataChannel { .. }))
        {
            bob_channel = Some(match b_events.remove(index) {
                SessionEvent::DataChannel { channel, .. } => channel,
                _ => unreachable!(),
            });
            break;
        }
        pump.tick();
    }
    let bob_channel = bob_channel.expect("remote data channel was not announced over relay");
    for _ in 0..10_000 {
        if left.channel_state(alice_channel).unwrap() == DataChannelState::Open
            && right.channel_state(bob_channel).unwrap() == DataChannelState::Open
        {
            break;
        }
        pump.tick();
    }
    assert_eq!(
        left.channel_state(alice_channel).unwrap(),
        DataChannelState::Open
    );
    assert_eq!(
        right.channel_state(bob_channel).unwrap(),
        DataChannelState::Open
    );
    assert_eq!(
        left.send(alice_channel, DataChannelMessage::binary([7, 0, 9]))
            .unwrap(),
        DataChannelSendResult::Sent
    );
    let mut received = false;
    for _ in 0..10_000 {
        pump.tick();
        while let Some(event) = right.try_channel_event(bob_channel).unwrap() {
            if let DataChannelEvent::Message(message) = event {
                assert_eq!(message.bytes, [7, 0, 9]);
                received = true;
            }
        }
        if received {
            break;
        }
    }
    assert!(received, "data did not traverse both TURN/TLS allocations");
    left.close_peer(alice).unwrap();
    right.close_peer(bob).unwrap();
    drop(pump);
    drop(server);
    fs::remove_dir_all(temp).unwrap();
}
