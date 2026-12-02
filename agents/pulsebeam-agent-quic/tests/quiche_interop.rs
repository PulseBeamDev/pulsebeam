use std::io::{ErrorKind, Read, Write};
use std::net::UdpSocket;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use quiche::{Config, Connection, ConnectionId, RecvInfo};

const ALPN: &[u8] = b"pulsebeam-rt-v1";
const REQUEST: &[u8] = b"request\n";
const RESPONSE: &[u8] = b"response\n";
const DATAGRAM_SIZE: usize = 1200;
const LIMIT: Duration = Duration::from_secs(5);

struct OpenSsl(Child);

impl Drop for OpenSsl {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send_pending(connection: &mut Connection, udp: &UdpSocket, end: Instant) {
    let mut packet = [0u8; DATAGRAM_SIZE];
    loop {
        let (len, info) = match connection.send(&mut packet) {
            Ok(send) => send,
            Err(quiche::Error::Done) => return,
            Err(error) => panic!("quiche send: {error:?}"),
        };
        assert!(info.at <= end, "send paced beyond the smoke deadline");
        std::thread::sleep(info.at.saturating_duration_since(Instant::now()));
        assert_eq!(udp.send_to(&packet[..len], info.to).unwrap(), len);
    }
}

#[test]
fn openssl_client_verifies_quiche_and_exchanges_a_stream_on_loopback() {
    let openssl = std::env::var_os("PULSEBEAM_QUIC_TEST_OPENSSL").expect("pinned OpenSSL runfile");
    let fixtures = tempfile::tempdir().unwrap();
    let ca = fixtures.path().join("server.pem");
    let key = fixtures.path().join("server.key");
    let identity = rcgen::generate_simple_self_signed(vec!["server".to_owned()]).unwrap();
    std::fs::write(&ca, identity.cert.pem()).unwrap();
    std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();

    let udp = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let local = udp.local_addr().unwrap();
    udp.set_read_timeout(Some(LIMIT)).unwrap();
    let mut config = Config::new(quiche::PROTOCOL_VERSION).unwrap();
    config
        .load_cert_chain_from_pem_file(ca.to_str().unwrap())
        .unwrap();
    config
        .load_priv_key_from_pem_file(key.to_str().unwrap())
        .unwrap();
    config.verify_peer(false);
    config.set_application_protos(&[ALPN]).unwrap();
    config.set_max_idle_timeout(u64::try_from(LIMIT.as_millis()).unwrap());
    config.set_max_send_udp_payload_size(DATAGRAM_SIZE);
    config.set_max_recv_udp_payload_size(DATAGRAM_SIZE);
    config.set_initial_max_data(4096);
    config.set_initial_max_streams_bidi(1);
    config.set_initial_max_stream_data_bidi_remote(4096);

    let mut peer = OpenSsl(
        Command::new(openssl)
            .args([
                "s_client",
                "-quic",
                "-quiet",
                "-ign_eof",
                "-connect",
                &local.to_string(),
            ])
            .args([
                "-servername",
                "server",
                "-verify_hostname",
                "server",
                "-verify_return_error",
                "-no-CApath",
                "-no-CAstore",
                "-CAfile",
            ])
            .arg(&ca)
            .args(["-alpn", std::str::from_utf8(ALPN).unwrap()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("run OpenSSL QUIC client"),
    );
    peer.0.stdin.as_mut().unwrap().write_all(REQUEST).unwrap();
    let end = Instant::now() + LIMIT;
    let mut packet = [0u8; DATAGRAM_SIZE];
    let (len, from) = udp.recv_from(&mut packet).expect("OpenSSL QUIC Initial");
    let mut quic = quiche::accept(
        &ConnectionId::from_ref(b"hostcid0"),
        None,
        local,
        from,
        &mut config,
    )
    .unwrap();
    quic.recv(&mut packet[..len], RecvInfo { from, to: local })
        .unwrap();

    let mut request = Vec::new();
    while request != REQUEST {
        assert!(REQUEST.starts_with(&request));
        send_pending(&mut quic, &udp, end);
        let remaining = end.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "OpenSSL stream request timed out");
        let timeout = quic.timeout().expect("active association");
        udp.set_read_timeout(Some(timeout.max(Duration::from_millis(1)).min(remaining)))
            .unwrap();
        match udp.recv_from(&mut packet) {
            Ok((len, from)) => {
                quic.recv(&mut packet[..len], RecvInfo { from, to: local })
                    .unwrap();
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                quic.on_timeout()
            }
            Err(error) => panic!("QUIC receive: {error}"),
        }
        if let Ok((len, _)) = quic.stream_recv(0, &mut packet) {
            request.extend_from_slice(&packet[..len]);
        }
    }
    assert!(quic.is_established());
    assert_eq!(quic.application_proto(), ALPN);
    assert_eq!(quic.stream_send(0, RESPONSE, true).unwrap(), RESPONSE.len());
    send_pending(&mut quic, &udp, end);

    let mut stdout = peer.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut response = [0; RESPONSE.len()];
            let read = stdout.read_exact(&mut response).map(|()| response);
            let _ = tx.send(read);
        });
        let result = rx.recv_timeout(end.saturating_duration_since(Instant::now()));
        drop(peer);
        assert_eq!(
            result.expect("OpenSSL stream response timed out").unwrap(),
            RESPONSE
        );
    });
}
