use std::process::Stdio;
use std::time::{Duration, Instant};

use pulsebeam_agent_quic::{
    quiche_driver::{ConnectionDriver, ConnectionId, Output, OutputCutoff, Submission},
    transport::server_tls::ServerTls,
};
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
    connection: &mut ConnectionDriver<u8>,
    udp: &UdpSocket,
    end: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let local = udp.local_addr()?;
    loop {
        connection.prepare_output()?;
        match connection.output() {
            Output::Paced { at, .. } => {
                assert!(at <= end, "send paced beyond the smoke deadline");
                time::sleep_until(at.into()).await;
            }
            Output::Empty => return Ok(()),
            _ => (),
        }
        time::timeout_at(end.into(), udp.writable()).await??;
        if let Some(result) = connection.submit_output(
            |_| true,
            |packet| {
                assert_eq!(packet.from, local);
                match udp.try_send_to(packet.payload, packet.to) {
                    Ok(len) => {
                        assert_eq!(len, packet.payload.len());
                        (Submission::Submitted, Ok(()))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        (Submission::Blocked, Ok(()))
                    }
                    Err(error) => (Submission::Failed, Err(error)),
                }
            },
        ) {
            result?;
        }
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
    let mut config = ServerTls::from_pem(&ca, &key)
        .unwrap()
        .listener_config()
        .unwrap();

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
    let mut quic = ConnectionDriver::accept(
        &mut config,
        &ConnectionId::from_ref(b"hostcid0"),
        None,
        None,
        local,
        from,
    )
    .unwrap();
    quic.receive(&mut packet[..len], from, local).unwrap();

    let mut request = Vec::new();
    while request != REQUEST {
        assert!(REQUEST.starts_with(&request));
        send_pending(&mut quic, &udp, end).await.unwrap();
        let remaining = end.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "OpenSSL stream request timed out");
        let timeout = quic
            .quic_deadline()
            .expect("active association")
            .saturating_duration_since(Instant::now())
            .min(remaining);
        if let Ok(packet_result) = time::timeout(timeout, udp.recv_from(&mut packet)).await {
            let (len, from) = packet_result.unwrap();
            quic.receive(&mut packet[..len], from, local).unwrap();
        } else {
            quic.on_timeout();
        }
        if let Ok((len, _)) = quic.read_control(&mut packet) {
            request.extend_from_slice(&packet[..len]);
        }
    }
    assert!(quic.is_established());
    assert_eq!(
        quic.write_control_authorized(RESPONSE, Some(1)).unwrap(),
        RESPONSE.len()
    );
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
    assert_eq!(
        quic.write_control_authorized(b"revoked", Some(2)).unwrap(),
        7
    );
    quic.prepare_output().unwrap();
    assert_ne!(
        quic.fence_output(|tag| *tag != 1 && *tag != 2),
        OutputCutoff::Enforced
    );
    assert!(quic.is_closed());
    assert!(
        quic.submit_output::<()>(|_| true, |_| panic!("retired image sent on loopback"))
            .is_none()
    );
    peer.kill().await.unwrap();
}
