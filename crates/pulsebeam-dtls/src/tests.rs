#![allow(
    clippy::arithmetic_side_effects,
    reason = "Fixture arithmetic failures should fail the test rather than saturate."
)]

use std::time::Duration;

use super::*;
use dimpl::crypto::Dtls13CipherSuite;

fn test_start() -> Instant {
    Instant::now()
}

#[test]
fn dtls_srtp_exports_only_after_mutual_pinned_authentication() -> Result<(), Error> {
    for version in [SrtpVersion::Dtls12, SrtpVersion::Dtls13] {
        for (wrong_client, wrong_server) in [(false, false), (true, false), (false, true)] {
            let client_identity = LocalIdentity::generate()?;
            let server_identity = LocalIdentity::generate()?;
            let mut now = test_start();
            let mut client = Association::dtls_srtp(
                Role::Client,
                &client_identity,
                if wrong_server {
                    client_identity.fingerprint()
                } else {
                    server_identity.fingerprint()
                },
                1200,
                now,
                SrtpVersion::Auto,
            )?;
            let mut server = Association::dtls_srtp(
                Role::Server,
                &server_identity,
                if wrong_client {
                    server_identity.fingerprint()
                } else {
                    client_identity.fingerprint()
                },
                1200,
                now,
                version,
            )?;
            let mut client_trace = Trace::default();
            let mut server_trace = Trace::default();
            advance(
                &mut client,
                &mut server,
                &mut client_trace,
                &mut server_trace,
                now,
            )?;
            let result = drive(
                &mut client,
                &mut server,
                &mut client_trace,
                &mut server_trace,
                &mut now,
            );
            if wrong_client || wrong_server {
                assert!(matches!(result, Err(Error::PeerMismatch)));
                let (rejected, trace) = if wrong_client {
                    (&mut server, &server_trace)
                } else {
                    (&mut client, &client_trace)
                };
                assert!(!rejected.is_connected());
                assert_eq!(trace.connected, 0);
                assert!(trace.material.is_none());
                assert!(matches!(
                    rejected.send_application_data(b"closed"),
                    Err(Error::Closed)
                ));
                assert!(matches!(rejected.poll_output(&mut [])?, Output::Closed));
                continue;
            }
            result?;
            let (client_keys, client_profile) = client_trace
                .material
                .take()
                .expect("authenticated client exporter");
            let (server_keys, server_profile) = server_trace
                .material
                .take()
                .expect("authenticated server exporter");
            assert_eq!(&*client_keys, &*server_keys);
            assert_eq!(client_profile, server_profile);
            if version == SrtpVersion::Dtls13 {
                assert_eq!(
                    server_trace.selected,
                    Some(Dtls13CipherSuite::AES_256_GCM_SHA384)
                );
            }
            assert_eq!(client.negotiated_srtp_profile(), Some(client_profile));
            assert_eq!(
                client.protocol_version(),
                Some(match version {
                    SrtpVersion::Dtls12 => ProtocolVersion::DTLS1_2,
                    _ => ProtocolVersion::DTLS1_3,
                })
            );
            client.send_application_data(b"SCTP payload")?;
            deliver(
                &mut client,
                &mut server,
                &mut client_trace,
                &mut server_trace,
            )?;
            assert_eq!(server_trace.application, [b"SCTP payload".to_vec()]);
            client.shutdown()?;
            deliver(
                &mut client,
                &mut server,
                &mut client_trace,
                &mut server_trace,
            )?;
            assert!(!server.is_connected());
        }
    }
    Ok(())
}

#[test]
fn dtls13_cipher_preference_is_independent_of_srtp_profile_policy() -> Result<(), Error> {
    use dimpl::crypto::Dtls13CipherSuite as Suite;

    let endpoint = config(1200, None, Profile::DtlsSrtp(SrtpVersion::Dtls13))?;
    let peer = config(1200, None, Profile::FabricWan)?;
    for cfg in [&endpoint, &peer] {
        assert_eq!(
            cfg.dtls13_cipher_suites()
                .map(dimpl::crypto::SupportedDtls13CipherSuite::suite)
                .collect::<Vec<_>>(),
            [
                Suite::AES_256_GCM_SHA384,
                Suite::AES_128_GCM_SHA256,
                Suite::CHACHA20_POLY1305_SHA256,
            ]
        );
    }
    assert_eq!(endpoint.srtp_profiles(), Some(SrtpProfile::ALL));
    assert_eq!(
        peer.srtp_profiles(),
        Some([SrtpProfile::AEAD_AES_256_GCM].as_slice())
    );
    assert!(peer.dtls12_cipher_suites().next().is_none());
    assert!(
        Config::builder()
            .with_crypto_provider(provider()?)
            .dtls12_cipher_suites(&[])
            .dtls13_cipher_suites(&[Suite::AES_128_CCM_SHA256])
            .build()
            .is_err()
    );
    Ok(())
}

#[test]
#[allow(
    clippy::disallowed_types,
    reason = "dimpl requires Arc<Config> for the deliberately AES-128-only test peer."
)]
fn endpoint_dtls13_accepts_an_aes128_only_peer_in_either_role() -> Result<(), Error> {
    let client_identity = LocalIdentity::generate()?;
    let server_identity = LocalIdentity::generate()?;
    let aes128_only = std::sync::Arc::new(
        Config::builder()
            .with_crypto_provider(dimpl::crypto::aws_lc_rs::default_provider())
            .require_client_certificate(true)
            .use_server_cookie(false)
            .mtu(1200)
            .dtls13_cipher_suites(&[Dtls13CipherSuite::AES_128_GCM_SHA256])
            .build()?,
    );
    for restricted_role in [Role::Client, Role::Server] {
        let mut now = test_start();
        let association = |role, local: &LocalIdentity, remote: &LocalIdentity| {
            let mut endpoint = Association::dtls_srtp(
                role,
                local,
                remote.fingerprint(),
                1200,
                now,
                SrtpVersion::Dtls13,
            )?;
            if role == restricted_role {
                let mut restricted = Dtls::new_13(aes128_only.clone(), local.0.clone(), now);
                restricted.set_active(role == Role::Client);
                endpoint.inner = Some(restricted);
            }
            Ok::<_, Error>(endpoint)
        };
        let mut client = association(Role::Client, &client_identity, &server_identity)?;
        let mut server = association(Role::Server, &server_identity, &client_identity)?;
        let mut client_trace = Trace::default();
        let mut server_trace = Trace::default();
        advance(
            &mut client,
            &mut server,
            &mut client_trace,
            &mut server_trace,
            now,
        )?;
        drive(
            &mut client,
            &mut server,
            &mut client_trace,
            &mut server_trace,
            &mut now,
        )?;
        assert!(client.is_connected() && server.is_connected());
        assert_eq!(client.protocol_version(), Some(ProtocolVersion::DTLS1_3));
        assert_eq!(
            client.negotiated_srtp_profile(),
            server.negotiated_srtp_profile()
        );
        client.send_application_data(b"AES-128 fallback")?;
        deliver(
            &mut client,
            &mut server,
            &mut client_trace,
            &mut server_trace,
        )?;
        assert_eq!(server_trace.application, [b"AES-128 fallback".to_vec()]);
    }
    Ok(())
}

#[test]
fn imported_identity_preserves_the_public_pin_and_rejects_invalid_keys() -> Result<(), Error> {
    let generated = LocalIdentity::generate()?;
    let imported = LocalIdentity::from_der(
        generated.certificate_der().to_vec(),
        generated.0.private_key.clone(),
    )?;
    assert_eq!(imported.fingerprint(), generated.fingerprint());
    assert!(matches!(
        LocalIdentity::from_der(Vec::new(), Vec::new()),
        Err(Error::InvalidIdentity)
    ));
    assert!(matches!(
        LocalIdentity::from_der(vec![1], vec![1]),
        Err(Error::InvalidIdentity)
    ));
    Ok(())
}

#[derive(Default)]
struct Trace {
    packets: Vec<Vec<u8>>,
    selected: Option<Dtls13CipherSuite>,
    application: Vec<Vec<u8>>,
    connected: usize,
    material: Option<(KeyingMaterial, SrtpProfile)>,
    wake: Option<Instant>,
}

fn drain(association: &mut Association, trace: &mut Trace) -> Result<(), Error> {
    let mut buffer = vec![0; 4096];
    for _ in 0..128 {
        match association.poll_output(&mut buffer)? {
            Output::Datagram(bytes) => {
                // Plaintext ServerHello: record and handshake headers, version, random, session ID.
                if bytes.first() == Some(&22) && bytes.get(13) == Some(&2) {
                    let body = bytes.get(13 + 12 + 2 + 32..).unwrap();
                    let (&len, rest) = body.split_first().unwrap();
                    let suite = rest
                        .get(usize::from(len)..)
                        .unwrap()
                        .first_chunk::<2>()
                        .unwrap();
                    trace.selected = Some(Dtls13CipherSuite::from_u16(u16::from_be_bytes(*suite)));
                }
                trace.packets.push(bytes.to_vec());
            }
            Output::ApplicationData(bytes) => trace.application.push(bytes.to_vec()),
            Output::Connected => trace.connected += 1,
            Output::KeyingMaterial(material, profile) => {
                assert!(association.is_connected());
                assert_eq!(trace.connected, 1);
                assert!(trace.material.is_none());
                trace.material = Some((material, profile));
            }
            Output::Timeout(at) => {
                trace.wake = Some(at);
                return Ok(());
            }
            Output::Progress => {}
            Output::Closed => return Ok(()),
            Output::BufferTooSmall { needed } => buffer.resize(needed, 0),
        }
    }
    panic!("output did not quiesce");
}

fn deliver(
    source: &mut Association,
    destination: &mut Association,
    source_trace: &mut Trace,
    destination_trace: &mut Trace,
) -> Result<bool, Error> {
    drain(source, source_trace)?;
    let packets = std::mem::take(&mut source_trace.packets);
    let moved = !packets.is_empty();
    for packet in packets {
        destination.handle_packet(&packet)?;
        drain(destination, destination_trace)?;
    }
    Ok(moved)
}

fn advance(
    client: &mut Association,
    server: &mut Association,
    client_trace: &mut Trace,
    server_trace: &mut Trace,
    now: Instant,
) -> Result<(), Error> {
    client.handle_timeout(now)?;
    drain(client, client_trace)?;
    server.handle_timeout(now)?;
    drain(server, server_trace)
}

fn drive(
    client: &mut Association,
    server: &mut Association,
    client_trace: &mut Trace,
    server_trace: &mut Trace,
    now: &mut Instant,
) -> Result<(), Error> {
    for _ in 0..64 {
        let forward = deliver(client, server, client_trace, server_trace)?;
        let reverse = deliver(server, client, server_trace, client_trace)?;
        if !forward && !reverse {
            if client.is_connected() && server.is_connected() {
                return Ok(());
            }
            *now = client_trace.wake.unwrap().min(server_trace.wake.unwrap());
            advance(client, server, client_trace, server_trace, *now)?;
        }
    }
    panic!("handshake or datagrams did not converge");
}

#[test]
fn endpoint_retransmits_and_delivers_application_data_across_key_updates() -> Result<(), Error> {
    let client_identity = LocalIdentity::generate()?;
    let server_identity = LocalIdentity::generate()?;
    let origin = test_start();
    let mut now = origin;
    let mut client = Association::with_profile(
        Role::Client,
        &client_identity,
        server_identity.fingerprint(),
        1200,
        now,
        Some(8),
        Profile::DtlsSrtp(SrtpVersion::Dtls13),
    )?;
    let mut server = Association::dtls_srtp(
        Role::Server,
        &server_identity,
        client_identity.fingerprint(),
        1200,
        now,
        SrtpVersion::Dtls13,
    )?;
    let (mut client_trace, mut server_trace) = (Trace::default(), Trace::default());
    assert!(matches!(
        client.send_application_data(b"not yet authenticated"),
        Err(Error::NotConnected)
    ));
    advance(
        &mut client,
        &mut server,
        &mut client_trace,
        &mut server_trace,
        now,
    )?;
    assert!(!client_trace.packets.is_empty());
    client_trace.packets.clear(); // Lose the initial client flight.
    now = client_trace.wake.unwrap();
    assert!(now > origin);
    advance(
        &mut client,
        &mut server,
        &mut client_trace,
        &mut server_trace,
        now,
    )?;
    drive(
        &mut client,
        &mut server,
        &mut client_trace,
        &mut server_trace,
        &mut now,
    )?;
    assert_eq!((client_trace.connected, server_trace.connected), (1, 1));
    assert!(client_trace.application.is_empty() && server_trace.application.is_empty());
    let mut epochs = 0_u8;
    // Raw SCTP datagrams can fill the transport even though a single application
    // packet cannot. Exercise both aligned record sizes independently of framing.
    let payloads: Vec<_> = (0..24)
        .map(|i| vec![i; if i % 2 == 0 { 1_184 } else { 1_188 }])
        .collect();
    for payload in &payloads {
        client.send_application_data(payload)?;
        drain(&mut client, &mut client_trace)?;
        server.send_application_data(payload)?;
        drain(&mut server, &mut server_trace)?;
        for trace in [&client_trace, &server_trace] {
            let peak = trace.packets.iter().map(Vec::len).max().unwrap();
            assert_eq!(peak, if payload.len() == 1_184 { 1_206 } else { 1_210 });
        }
        for packet in &client_trace.packets {
            // RFC 9147 unified headers expose the low two epoch bits.
            if let Some(&header @ 0x20..=0x3f) = packet.first() {
                epochs |= 1 << (header & 3);
            }
        }
        drive(
            &mut client,
            &mut server,
            &mut client_trace,
            &mut server_trace,
            &mut now,
        )?;
        now += Duration::from_millis(1);
        advance(
            &mut client,
            &mut server,
            &mut client_trace,
            &mut server_trace,
            now,
        )?;
    }
    assert!(epochs.count_ones() > 1, "no key rotation on the wire");
    assert_eq!(server_trace.application, payloads);
    assert_eq!(client_trace.application, payloads);
    assert_eq!(client_trace.connected, 1);
    assert_eq!(server_trace.connected, 1);
    assert!(matches!(
        client.handle_timeout(origin),
        Err(Error::TimeWentBackwards)
    ));
    assert!(client.is_connected());
    client.close();
    assert!(!client.is_connected());
    assert!(matches!(
        client.send_application_data(b"closed"),
        Err(Error::Closed)
    ));
    assert!(matches!(client.poll_output(&mut [])?, Output::Closed));
    Ok(())
}

fn drain_peer(peer: &mut Dtls, trace: &mut Trace) {
    let mut buffer = vec![0; 4096];
    for _ in 0..128 {
        match peer.poll_output(&mut buffer) {
            dimpl::Output::Packet(bytes) => trace.packets.push(bytes.to_vec()),
            dimpl::Output::Timeout(_) | dimpl::Output::CloseNotify => return,
            dimpl::Output::Connected => trace.connected += 1,
            dimpl::Output::KeyingMaterial(material, profile) => {
                trace.material = Some((material, profile));
            }
            dimpl::Output::BufferTooSmall { needed } => buffer.resize(needed, 0),
            _ => {}
        }
    }
    panic!("peer output did not quiesce");
}

#[test]
#[allow(
    clippy::disallowed_types,
    reason = "The independent dimpl peer takes an immutable Arc<Config>."
)]
fn peer_accepts_client_cipher_order_but_never_opens_without_export() -> Result<(), Error> {
    for profile in [SrtpProfile::AEAD_AES_256_GCM, SrtpProfile::AEAD_AES_128_GCM] {
        let now = test_start();
        let local = LocalIdentity::generate()?;
        let remote = LocalIdentity::generate()?;
        let mut server =
            Association::fabric_wan(Role::Server, &local, remote.fingerprint(), 1200, now)?;
        let config = Config::builder()
            .with_crypto_provider(dimpl::crypto::aws_lc_rs::default_provider())
            .mtu(1200)
            .srtp_profiles(&[profile])
            .build()?;
        assert_eq!(
            config.dtls13_cipher_suites().next().unwrap().suite(),
            Dtls13CipherSuite::AES_128_GCM_SHA256
        );
        let mut client = Dtls::new_13(std::sync::Arc::new(config), remote.0, now);
        client.set_active(true);
        let (mut raw, mut managed) = (Trace::default(), Trace::default());
        client.handle_timeout(now)?;
        server.handle_timeout(now)?;
        for _ in 0..16 {
            drain_peer(&mut client, &mut raw);
            for packet in std::mem::take(&mut raw.packets) {
                server.handle_packet(&packet)?;
                drain(&mut server, &mut managed)?;
            }
            if managed.packets.is_empty() {
                break;
            }
            for packet in std::mem::take(&mut managed.packets) {
                client.handle_packet(&packet)?;
            }
        }
        assert_eq!(
            managed.selected,
            Some(Dtls13CipherSuite::AES_128_GCM_SHA256)
        );
        assert_eq!(raw.connected, 1);
        if profile == SrtpProfile::AEAD_AES_256_GCM {
            assert_eq!(managed.connected, 1);
            let (keys, exported) = managed.material.unwrap();
            assert_eq!(exported, profile);
            assert_eq!(&*keys, &*raw.material.unwrap().0);
        } else {
            assert!(raw.material.is_none() && managed.material.is_none());
            assert_eq!(managed.connected, 0);
            assert!(!server.is_connected());
            assert_eq!(server.negotiated_srtp_profile(), None);
            assert!(matches!(
                server.send_application_data(b"no exporter"),
                Err(Error::NotConnected)
            ));
        }
    }
    Ok(())
}

#[test]
fn a_real_dtls12_peer_cannot_negotiate_a_fallback() -> Result<(), Error> {
    let local = LocalIdentity::generate()?;
    let legacy_identity = LocalIdentity::generate()?;
    let origin = test_start();
    let mut server = Association::fabric_wan(
        Role::Server,
        &local,
        legacy_identity.fingerprint(),
        1200,
        origin,
    )?;
    #[allow(
        clippy::disallowed_types,
        reason = "The negative-test peer requires immutable Arc<Config> at construction."
    )]
    let legacy_config = std::sync::Arc::new(
        Config::builder()
            .with_crypto_provider(dimpl::crypto::aws_lc_rs::default_provider())
            .build()?,
    );
    let mut legacy = Dtls::new_12(legacy_config, legacy_identity.0, origin);
    legacy.set_active(true);
    let mut server_trace = Trace::default();
    let mut attempted = false;
    let mut terminated = false;
    let mut legacy_trace = Trace::default();
    'simulation: for step in 0..64 {
        let now = origin + Duration::from_secs(step);
        if server.handle_timeout(now).is_err() || legacy.handle_timeout(now).is_err() {
            terminated = true;
            break;
        }
        drain(&mut server, &mut server_trace)?;
        drain_peer(&mut legacy, &mut legacy_trace);
        for packet in std::mem::take(&mut legacy_trace.packets) {
            attempted = true;
            match server.handle_packet(&packet) {
                Ok(()) => drain(&mut server, &mut server_trace)?,
                Err(Error::Protocol(_)) => {
                    terminated = true;
                    break 'simulation;
                }
                Err(error) => return Err(error),
            }
        }
        for packet in std::mem::take(&mut server_trace.packets) {
            if legacy.handle_packet(&packet).is_err() {
                terminated = true;
                break 'simulation;
            }
            drain_peer(&mut legacy, &mut legacy_trace);
        }
        assert!(!server.is_connected());
    }
    assert!(attempted && terminated);
    assert_eq!(legacy_trace.connected, 0);
    assert!(!server.is_connected());
    assert_eq!(server_trace.connected, 0);
    assert!(server_trace.application.is_empty());
    Ok(())
}
