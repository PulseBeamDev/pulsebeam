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
use pulsebeam_transport::{PacketKind, classify};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn socket() -> UdpSocket {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    socket
}
fn send(socket: &UdpSocket, destination: SocketAddr, payload: &[u8]) {
    assert_eq!(socket.send_to(payload, destination).unwrap(), payload.len());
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
struct Client {
    socket: UdpSocket,
    peer: str0m::Rtc,
    server: RtcConnection,
    mid: str0m::media::Mid,
    deadline: Instant,
    connected: bool,
    peer_connected: bool,
    sent: bool,
    delivered: usize,
    pending: Option<Vec<u8>>,
}

impl Client {
    fn new(server_addr: SocketAddr, origin: Instant, seed: u8) -> Self {
        let rtc_socket = socket();
        let rtc_addr = rtc_socket.local_addr().unwrap();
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
            ConnectionEntropy::new([seed; 32]),
        )
        .unwrap();
        let answer = str0m::change::SdpAnswer::from_sdp_string(accepted.answer.as_str()).unwrap();
        rtc_peer.sdp_api().accept_answer(pending, answer).unwrap();

        Self {
            socket: rtc_socket,
            peer: rtc_peer,
            server: accepted.connection,
            mid,
            deadline: origin,
            connected: false,
            peer_connected: false,
            sent: false,
            delivered: 0,
            pending: None,
        }
    }

    fn step(&mut self, server_socket: &UdpSocket, at: Instant, blocked: bool) {
        let server_addr = server_socket.local_addr().unwrap();
        let rtc_addr = self.socket.local_addr().unwrap();
        // Leave this connection's output pending while the other client
        // completes ICE, DTLS and its first authenticated RTP delivery.
        if !blocked && let Some(payload) = self.pending.take() {
            send(server_socket, rtc_addr, &payload);
        }
        if self.pending.is_none() {
            for _ in 0..16 {
                match self.server.poll(at) {
                    Output::Transmit(transmit) => {
                        let TransmitTarget::Udp { local, remote, .. } = transmit.target else {
                            panic!("unexpected TCP")
                        };
                        assert_eq!((local, remote), (server_addr, rtc_addr));
                        if blocked {
                            self.pending = Some(transmit.payload.to_vec());
                            break;
                        }
                        send(server_socket, remote, &transmit.payload);
                    }
                    Output::Event(Event::Connected) => self.connected = true,
                    Output::Event(Event::Rtp { packet, .. }) => {
                        assert_eq!(packet.payload.as_ref(), [0xf8, 0xff, 0xfe]);
                        self.delivered += 1;
                    }
                    Output::Idle { .. } => break,
                    Output::Closed(reason) => panic!("WebRTC server closed: {reason:?}"),
                    _ => {}
                }
            }
        }
        if at >= self.deadline {
            self.peer.handle_input(str0m::Input::Timeout(at)).unwrap();
        }
        for _ in 0..16 {
            match self.peer.poll_output().unwrap() {
                str0m::Output::Transmit(transmit) => {
                    assert_eq!(
                        (transmit.source, transmit.destination),
                        (rtc_addr, server_addr)
                    );
                    send(&self.socket, server_addr, &transmit.contents);
                }
                str0m::Output::Event(str0m::Event::Connected) => self.peer_connected = true,
                str0m::Output::Timeout(deadline) => {
                    self.deadline = deadline;
                    break;
                }
                _ => {}
            }
        }
        if !self.sent && self.connected && self.peer_connected {
            let writer = self.peer.writer(self.mid).unwrap();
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

            self.sent = true;
        }
        receive(&self.socket, |remote, bytes| {
            assert_eq!(remote, server_addr);
            self.peer
                .handle_input(str0m::Input::Receive(
                    at,
                    str0m::net::Receive::new(str0m::net::Protocol::Udp, remote, rtc_addr, bytes)
                        .unwrap(),
                ))
                .unwrap();
        });
    }
}

#[test]
fn webrtc_clients_share_udp_without_cross_peer_backpressure() {
    assert!(pulsebeam_rtc::init_ice_entropy());
    let server = socket();
    let local = server.local_addr().unwrap();
    let origin = Instant::now();
    let mut clients = [
        Box::new(Client::new(local, origin, 42)),
        Box::new(Client::new(local, origin, 43)),
    ];
    let mut blocked = true;
    for tick in 1..=5000 {
        let at = origin + Duration::from_millis(tick);
        clients[0].step(&server, at, blocked);
        clients[1].step(&server, at, false);
        receive(&server, |remote, bytes| {
            assert!(matches!(
                classify(bytes, false),
                PacketKind::Stun | PacketKind::Dtls | PacketKind::RtpRtcp
            ));
            let client = clients
                .iter_mut()
                .find(|client| client.socket.local_addr().unwrap() == remote)
                .unwrap();
            client
                .server
                .receive(
                    at,
                    at,
                    NetworkInput::Udp {
                        local,
                        remote,
                        ecn: None,
                        payload: bytes::Bytes::copy_from_slice(bytes),
                    },
                )
                .unwrap();
        });
        if blocked && clients[1].delivered == 1 {
            assert!(clients[0].pending.is_some());
            assert_eq!(clients[0].delivered, 0);
            blocked = false;
        }
        if clients.iter().all(|client| client.delivered == 1) {
            return;
        }
    }
    panic!("shared-port delivery did not settle");
}
