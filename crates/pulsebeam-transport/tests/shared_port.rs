//! Narrow native proof: real engines, one shared server UDP socket, virtual time.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_types,
    clippy::disallowed_methods,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    reason = "bounded loopback socket smoke with one explicit clock anchor and invariant assertions"
)]

use pulsebeam_rtc::{
    ConnectionConfig, ConnectionEntropy, Event, LocalCandidate, NetworkInput, Output,
    RtcConnection, SdpOffer, TransmitTarget,
};
use pulsebeam_transport::{
    PacketKind, classify,
    dtls_srtp::wan::{
        Limits, MAX_DATAGRAM_BYTES, PacketBudget,
        handoff::SocketOutcome,
        path::Binding,
        session::{Config, LocalIdentity, Role, Session},
    },
};
use std::net::{SocketAddr, UdpSocket};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn socket() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    socket
}
fn send(socket: &UdpSocket, destination: SocketAddr, payload: &[u8]) -> SocketOutcome {
    match socket.send_to(payload, destination) {
        Ok(bytes) => SocketOutcome::Accepted { bytes },
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => SocketOutcome::WouldBlock,
        Err(error) => panic!("loopback send: {error}"),
    }
}
fn receive(socket: &UdpSocket, mut on_packet: impl FnMut(SocketAddr, &[u8])) {
    let mut buffer = [0; 2048];
    for _ in 0..16 {
        match socket.recv_from(&mut buffer) {
            Ok((length, remote)) => on_packet(remote, &buffer[..length]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("loopback receive: {error}"),
        }
    }
}
fn binding(peer: SocketAddr) -> Binding {
    Binding {
        peer,
        epoch: NonZeroU64::MIN,
        generation: NonZeroU64::MIN,
    }
}

fn engines(server: SocketAddr, client: SocketAddr, now: Instant) -> (Session, Session) {
    let a = LocalIdentity::generate().unwrap();
    let b = LocalIdentity::generate().unwrap();
    let open = |peer, local: &LocalIdentity, remote: &LocalIdentity, role| {
        Session::new(
            Config {
                binding: binding(peer),
                local,
                peer: remote.fingerprint(),
                role,
                limits: Limits {
                    packet_budget: PacketBudget::MAX,
                    active_bindings: 1,
                    epoch_bindings: 1,
                },
            },
            now,
        )
        .unwrap()
    };
    (
        open(client, &a, &b, Role::Server),
        open(server, &b, &a, Role::Client),
    )
}

fn writer(
    socket: &UdpSocket,
    blocked: bool,
) -> impl FnMut(SocketAddr, &[u8]) -> SocketOutcome + '_ {
    move |remote, bytes| {
        assert!(bytes.len() <= MAX_DATAGRAM_BYTES);
        if blocked {
            SocketOutcome::WouldBlock
        } else {
            send(socket, remote, bytes)
        }
    }
}

#[test]
fn real_dtls_and_webrtc_share_udp_without_cross_peer_backpressure() {
    let server_socket = socket();
    let blocked_socket = socket();
    let peer_socket = socket();
    let rtc_socket = socket();
    let server_addr = server_socket.local_addr().unwrap();
    let blocked_addr = blocked_socket.local_addr().unwrap();
    let peer_addr = peer_socket.local_addr().unwrap();
    let rtc_addr = rtc_socket.local_addr().unwrap();
    let origin = Instant::now();
    let (mut blocked_server, mut blocked_client) = engines(server_addr, blocked_addr, origin);
    let (mut peer_server, mut peer_client) = engines(server_addr, peer_addr, origin);

    assert!(pulsebeam_rtc::init_ice_entropy());
    let mut rtc_peer = str0m::Rtc::builder().build(origin);
    rtc_peer.add_local_candidate(str0m::Candidate::host(rtc_addr, "udp").unwrap());
    let mut changes = rtc_peer.sdp_api();
    let mid = changes.add_media(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::SendOnly,
        None,
        None,
        None,
    );
    let (offer, pending) = changes.apply().unwrap();
    let accepted = RtcConnection::accept(
        ConnectionConfig {
            local_candidates: vec![LocalCandidate::Udp(server_addr)],
            ..ConnectionConfig::default()
        },
        SdpOffer::new(offer.to_sdp_string()),
        origin,
        ConnectionEntropy::new([42; 32]),
    )
    .unwrap();
    let answer = str0m::change::SdpAnswer::from_sdp_string(accepted.answer.as_str()).unwrap();
    rtc_peer.sdp_api().accept_answer(pending, answer).unwrap();
    let mut rtc_server = accepted.connection;
    let mut peer_deadline = origin;
    let mut rtc_connected = false;
    let mut rtc_peer_connected = false;
    let mut started = None;
    let mut fresh_delivered = 0;
    let mut control_delivered = 0;
    let mut rtc_delivered = 0;
    let mut control_during_backpressure = false;
    let mut rtc_during_backpressure = false;
    let mut protocol_packets = [0usize; 4];

    for tick in 1u64..=5000 {
        let elapsed = Duration::from_millis(tick);
        let at = origin + elapsed;
        let mut blocked = started.is_some_and(|start| tick < start + 50);
        blocked_server
            .tick(at, &mut writer(&server_socket, blocked))
            .unwrap();
        blocked_client
            .tick(at, &mut writer(&blocked_socket, false))
            .unwrap();
        peer_server
            .tick(at, &mut writer(&server_socket, false))
            .unwrap();
        peer_client
            .tick(at, &mut writer(&peer_socket, false))
            .unwrap();

        for _ in 0..16 {
            match rtc_server.poll(at) {
                Output::Transmit(transmit) => {
                    let TransmitTarget::Udp { local, remote, .. } = transmit.target else {
                        panic!("unexpected TCP");
                    };
                    assert_eq!(local, server_addr);
                    assert!(
                        matches!(send(&server_socket, remote, &transmit.payload), SocketOutcome::Accepted { bytes } if bytes == transmit.payload.len())
                    );
                }
                Output::Event(Event::Connected) => rtc_connected = true,
                Output::Event(Event::Rtp { packet, .. }) => {
                    assert_eq!(packet.payload.as_ref(), [0xf8, 0xff, 0xfe]);
                    rtc_delivered += 1;
                    rtc_during_backpressure |= blocked;
                }
                Output::Idle { .. } => break,
                Output::Closed(reason) => panic!("WebRTC server closed: {reason:?}"),
                _ => {}
            }
        }
        if at >= peer_deadline {
            rtc_peer.handle_input(str0m::Input::Timeout(at)).unwrap();
        }
        for _ in 0..16 {
            match rtc_peer.poll_output().unwrap() {
                str0m::Output::Transmit(transmit) => {
                    assert_eq!(transmit.source, rtc_addr);
                    assert_eq!(transmit.destination, server_addr);
                    assert!(
                        matches!(send(&rtc_socket, transmit.destination, &transmit.contents), SocketOutcome::Accepted { bytes } if bytes == transmit.contents.len())
                    );
                }
                str0m::Output::Event(str0m::Event::Connected) => rtc_peer_connected = true,
                str0m::Output::Timeout(deadline) => {
                    peer_deadline = deadline;
                    break;
                }
                _ => {}
            }
        }
        if started.is_none()
            && rtc_connected
            && rtc_peer_connected
            && [&blocked_server, &blocked_client, &peer_server, &peer_client]
                .iter()
                .all(|engine| engine.lease(at).is_some())
        {
            assert_eq!(
                blocked_server
                    .send_control(at, b"\x01discard", &mut writer(&server_socket, true))
                    .unwrap(),
                None
            );
            assert!(
                peer_client
                    .send_control(at, b"\x01live", &mut writer(&peer_socket, false))
                    .unwrap()
                    .is_some()
            );
            let writer = rtc_peer.writer(mid).unwrap();
            let params = *writer.payload_params().next().unwrap();
            let pt = writer.match_params(params).unwrap();
            writer
                .write(
                    pt,
                    at,
                    str0m::media::MediaTime::from_millis(0),
                    Arc::<[u8]>::from([0xf8, 0xff, 0xfe]),
                )
                .unwrap();
            started = Some(tick);
            blocked = true;
        } else if started.is_some_and(|start| tick == start + 50) {
            assert_eq!(fresh_delivered, 0);
            assert!(
                blocked_server
                    .send_control(at, b"\x01fresh", &mut writer(&server_socket, false))
                    .unwrap()
                    .is_some()
            );
        }

        receive(&server_socket, |remote, bytes| {
            let kind = classify(bytes, false);
            if remote == blocked_addr || remote == peer_addr {
                assert!(matches!(kind, PacketKind::Dtls | PacketKind::RtpRtcp));
                let stalled = remote == blocked_addr;
                protocol_packets[usize::from(!stalled)] += 1;
                let engine = if stalled {
                    &mut blocked_server
                } else {
                    &mut peer_server
                };
                assert!(
                    engine
                        .receive(
                            at,
                            binding(remote),
                            bytes,
                            &mut writer(&server_socket, stalled && blocked)
                        )
                        .unwrap()
                );
                if let Some(control) = engine.take_control() {
                    assert!(!stalled);
                    assert_eq!(control.as_ref(), b"\x01live");
                    control_delivered += 1;
                    control_during_backpressure |= blocked;
                }
            } else if remote == rtc_addr
                && matches!(
                    kind,
                    PacketKind::Stun | PacketKind::Dtls | PacketKind::RtpRtcp
                )
            {
                protocol_packets[2] += 1;
                if kind == PacketKind::RtpRtcp {
                    protocol_packets[3] += 1;
                }
                rtc_server
                    .receive(
                        at,
                        at,
                        NetworkInput::Udp {
                            local: server_addr,
                            remote,
                            ecn: None,
                            payload: bytes::Bytes::copy_from_slice(bytes),
                        },
                    )
                    .unwrap();
            } else {
                panic!("wrong shared-port dispatch: {remote} {kind:?}");
            }
        });
        for (socket, client) in [
            (&blocked_socket, &mut blocked_client),
            (&peer_socket, &mut peer_client),
        ] {
            receive(socket, |remote, bytes| {
                assert!(
                    client
                        .receive(at, binding(remote), bytes, &mut writer(socket, false))
                        .unwrap()
                );
                if let Some(control) = client.take_control() {
                    assert_eq!(socket.local_addr().unwrap(), blocked_addr);
                    assert_eq!(control.as_ref(), b"\x01fresh");
                    fresh_delivered += 1;
                }
            });
        }
        receive(&rtc_socket, |remote, bytes| {
            assert_eq!(remote, server_addr);
            rtc_peer
                .handle_input(str0m::Input::Receive(
                    at,
                    str0m::net::Receive::new(str0m::net::Protocol::Udp, remote, rtc_addr, bytes)
                        .unwrap(),
                ))
                .unwrap();
        });
        if fresh_delivered == 1 && control_delivered == 1 && rtc_delivered == 1 {
            assert!(
                control_during_backpressure && rtc_during_backpressure,
                "one blocked writer stalled other protocol owners"
            );
            assert!(protocol_packets.iter().all(|count| *count > 0));
            return;
        }
    }
    panic!(
        "bounded native shared-port smoke did not settle: after_block={fresh_delivered} SRTCP={control_delivered} RTP={rtc_delivered} started={started:?}"
    );
}
