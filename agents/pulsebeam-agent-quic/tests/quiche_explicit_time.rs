use std::time::{Duration, Instant};

use boring::{
    pkey::PKey,
    ssl::{SslContextBuilder, SslMethod},
    x509::X509,
};
use quiche::{Config, CongestionControlAlgorithm, Connection, ConnectionId, RecvInfo};
use rcgen::{CertificateParams, KeyPair, date_time_ymd};

const NAME: &str = "edge.example.test";
const VALID_UTC: i64 = 1_700_000_000; // 2023-11-14
const EXPIRED_UTC: i64 = 1_735_689_600; // 2025-01-01
const STEP: Duration = Duration::from_millis(5);

fn configs(
    algorithm: CongestionControlAlgorithm,
) -> Result<(Config, Config), Box<dyn std::error::Error>> {
    let mut params = CertificateParams::new(vec![NAME.to_owned()])?;
    params.not_before = date_time_ymd(2023, 1, 1);
    params.not_after = date_time_ymd(2024, 1, 1);
    let key = KeyPair::generate()?;
    let leaf = X509::from_der(params.self_signed(&key)?.der())?;
    let mut client = SslContextBuilder::new(SslMethod::tls())?;
    client.cert_store_mut().add_cert(leaf.clone())?;
    let mut server = SslContextBuilder::new(SslMethod::tls())?;
    server.set_certificate(&leaf)?;
    let key = PKey::private_key_from_der(&key.serialize_der())?;
    server.set_private_key(&key)?;
    server.check_private_key()?;
    let mut client = Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, client)?;
    let mut server = Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, server)?;
    client.verify_peer(true);
    for config in [&mut client, &mut server] {
        config.set_application_protos(&[b"pulsebeam-rt-v1"])?;
        config.set_initial_rtt(Duration::from_millis(100));
        config.set_max_idle_timeout(10_000);
        config.set_cc_algorithm(algorithm);
    }
    Ok((client, server))
}

fn after(now: Instant, duration: Duration) -> quiche::Result<Instant> {
    now.checked_add(duration).ok_or(quiche::Error::InvalidState)
}

fn transfer(
    from: &mut Connection,
    mut to: Option<&mut Connection>,
    now: Instant,
) -> quiche::Result<()> {
    let mut wire = [0; 1500];
    for _ in 0..16 {
        match from.send_on_path_at(&mut wire, None, None, now) {
            Ok((len, path)) => {
                let Some(to) = to.as_deref_mut() else {
                    continue;
                };
                to.recv_at(
                    wire.get_mut(..len).ok_or(quiche::Error::InvalidState)?,
                    RecvInfo {
                        from: path.from,
                        to: path.to,
                    },
                    after(now, STEP)?,
                )?;
            }
            Err(quiche::Error::Done) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Err(quiche::Error::InvalidState)
}

fn handshake(
    (mut client_config, mut server_config): (Config, Config),
    name: &str,
    utc: i64,
) -> quiche::Result<()> {
    use quiche::Error;

    // Deliberately displace the clock so ambient time cannot fire even the first PTO.
    let start = after(Instant::now(), Duration::from_secs(3600))?;
    let local = ([127, 0, 0, 1], 5000).into();
    let peer = ([127, 0, 0, 1], 5001).into();
    let mut client: Connection = quiche::connect_with_buffer_factory_at(
        Some(name),
        &ConnectionId::from_ref(b"client00"),
        local,
        peer,
        &mut client_config,
        start,
    )?;
    client.set_certificate_verify_time(utc);

    let mut lost = [0; 1500];
    // Drop the entire first flight. The ClientHello can span multiple packets.
    client.send_on_path_at(&mut lost, None, None, start)?;
    transfer(&mut client, None, start)?;
    let pto = client.timeout_instant().ok_or(Error::InvalidState)?;
    assert!((start..after(start, Duration::from_secs(1))?).contains(&pto));
    let early = pto
        .checked_sub(Duration::from_nanos(1))
        .ok_or(Error::InvalidState)?;
    client.on_timeout_at(early);
    assert_eq!(client.timeout_instant(), Some(pto));
    let before_pto = client.send_on_path_at(&mut lost, None, None, early);
    assert!(matches!(before_pto, Err(Error::Done)), "{before_pto:?}");
    client.on_timeout_at(pto);
    let next = client.timeout_instant().ok_or(Error::InvalidState)?;
    assert!(next > pto);
    client.on_timeout_at(pto);
    assert_eq!(client.timeout_instant(), Some(next));

    let (len, path) = client.send_on_path_at(&mut lost, None, None, pto)?;
    let mut now = after(pto, STEP)?;
    let mut server: Connection = quiche::accept_with_buf_factory_at(
        &ConnectionId::from_ref(b"server00"),
        None,
        peer,
        local,
        &mut server_config,
        now,
    )?;
    server.recv_at(
        lost.get_mut(..len).ok_or(Error::InvalidState)?,
        RecvInfo {
            from: path.from,
            to: path.to,
        },
        now,
    )?;
    for _ in 0..16 {
        transfer(&mut server, Some(&mut client), now)?;
        transfer(&mut client, Some(&mut server), after(now, STEP)?)?;
        if client.is_established() && server.is_established() {
            assert!(!client.is_in_early_data());
            return Ok(());
        }
        now = after(now, Duration::from_millis(10))?;
    }
    Err(Error::InvalidState)
}

#[test]
fn supplied_time_drives_lost_initial_and_certificate_validation()
-> Result<(), Box<dyn std::error::Error>> {
    use CongestionControlAlgorithm::{Bbr2Gcongestion, CUBIC};

    assert_eq!(handshake(configs(CUBIC)?, NAME, VALID_UTC), Ok(()));
    assert_eq!(
        handshake(configs(Bbr2Gcongestion)?, NAME, VALID_UTC),
        Ok(())
    );
    assert_eq!(
        handshake(configs(CUBIC)?, NAME, EXPIRED_UTC),
        Err(quiche::Error::TlsFail)
    );
    assert_eq!(
        handshake(configs(CUBIC)?, "wrong.example.test", VALID_UTC),
        Err(quiche::Error::TlsFail)
    );
    Ok(())
}
