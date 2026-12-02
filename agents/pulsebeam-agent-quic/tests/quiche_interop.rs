use std::process::Stdio;
use std::time::{Duration, Instant};

use quiche::{Config, Connection, ConnectionId, RecvInfo};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    process::Command,
    time,
};

const ALPN: &[u8] = b"pulsebeam-rt-v1";
const REQUEST: &[u8] = b"request\n";
const RESPONSE: &[u8] = b"response\n";
const DATAGRAM_SIZE: usize = 1200;
const LIMIT: Duration = Duration::from_secs(5);

async fn send_pending(
    connection: &mut Connection,
    udp: &UdpSocket,
    end: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut packet = [0u8; DATAGRAM_SIZE];
    loop {
        let (len, info) = match connection.send(&mut packet) {
            Ok(send) => send,
            Err(quiche::Error::Done) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        assert!(info.at <= end, "send paced beyond the smoke deadline");
        time::sleep_until(info.at.into()).await;
        let payload = packet.get(..len).ok_or("invalid QUIC datagram length")?;
        assert_eq!(udp.send_to(payload, info.to).await?, len);
    }
}

#[tokio::test]
async fn openssl_client_verifies_quiche_and_exchanges_a_stream_on_loopback() {
    let openssl = std::env::var_os("PULSEBEAM_QUIC_TEST_OPENSSL").expect("pinned OpenSSL runfile");
    let fixtures = tempfile::tempdir().unwrap();
    let ca = fixtures.path().join("server.pem");
    let key = fixtures.path().join("server.key");
    let identity = rcgen::generate_simple_self_signed(vec!["server".to_owned()]).unwrap();
    std::fs::write(&ca, identity.cert.pem()).unwrap();
    std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();

    let udp = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let local = udp.local_addr().unwrap();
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

    let mut peer = Command::new(openssl)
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
        .kill_on_drop(true)
        .spawn()
        .expect("run OpenSSL QUIC client");
    let end = Instant::now() + LIMIT;
    let mut packet = [0u8; DATAGRAM_SIZE];
    time::timeout_at(end.into(), peer.stdin.as_mut().unwrap().write_all(REQUEST))
        .await
        .unwrap()
        .unwrap();
    let (len, from) = time::timeout_at(end.into(), udp.recv_from(&mut packet))
        .await
        .expect("OpenSSL QUIC Initial timed out")
        .unwrap();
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
        send_pending(&mut quic, &udp, end).await.unwrap();
        let remaining = end.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "OpenSSL stream request timed out");
        let timeout = quic.timeout().expect("active association").min(remaining);
        if let Ok(packet_result) = time::timeout(timeout, udp.recv_from(&mut packet)).await {
            let (len, from) = packet_result.unwrap();
            quic.recv(&mut packet[..len], RecvInfo { from, to: local })
                .unwrap();
        } else {
            quic.on_timeout();
        }
        if let Ok((len, _)) = quic.stream_recv(0, &mut packet) {
            request.extend_from_slice(&packet[..len]);
        }
    }
    assert!(quic.is_established());
    assert_eq!(quic.application_proto(), ALPN);
    assert_eq!(quic.stream_send(0, RESPONSE, true).unwrap(), RESPONSE.len());
    send_pending(&mut quic, &udp, end).await.unwrap();

    let mut response = [0; RESPONSE.len()];
    time::timeout_at(
        end.into(),
        peer.stdout.as_mut().unwrap().read_exact(&mut response),
    )
    .await
    .expect("OpenSSL stream response timed out")
    .unwrap();
    assert_eq!(&response, RESPONSE);
    peer.kill().await.unwrap();
}
