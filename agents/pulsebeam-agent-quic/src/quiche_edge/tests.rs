use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV6},
    time::Duration,
};

use boring::{
    pkey::PKey,
    ssl::{SslContextBuilder, SslMethod},
    x509::X509,
};
use quiche::RecvInfo;

use super::*;

fn route() -> Route {
    Route {
        ingress: 14,
        local: (Ipv4Addr::LOCALHOST, 4433).into(),
        peer: (Ipv4Addr::LOCALHOST, 5544).into(),
    }
}

fn server_config() -> ServerConfig {
    let cert = rcgen::generate_simple_self_signed(["server.example.test".to_owned()]).unwrap();
    let mut tls = SslContextBuilder::new(SslMethod::tls()).unwrap();
    tls.set_certificate(&X509::from_der(cert.cert.der()).unwrap())
        .unwrap();
    tls.set_private_key(&PKey::private_key_from_der(&cert.signing_key.serialize_der()).unwrap())
        .unwrap();
    ServerConfig::new(tls).unwrap()
}

fn client(route: Route) -> quiche::Connection {
    let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
    config
        .set_application_protos(&[crate::transport::ALPN])
        .unwrap();
    config.set_max_send_udp_payload_size(MTU);
    config.set_max_recv_udp_payload_size(MTU);
    config.set_active_connection_id_limit(4);
    quiche::connect(
        Some("server.example.test"),
        &ConnectionId::from_ref(b"client-id"),
        route.peer,
        route.local,
        &mut config,
    )
    .unwrap()
}

fn initial(client: &mut quiche::Connection) -> [u8; MIN_INITIAL] {
    let mut packet = [0; MIN_INITIAL];
    assert_eq!(client.send(&mut packet).unwrap().0, MIN_INITIAL);
    packet
}

fn retry_exchange(edge: &mut ServerEdge<u64>, now: Instant, route: Route) -> [u8; MIN_INITIAL] {
    let mut client = client(route);
    let mut packet = initial(&mut client);
    let mut reply = [0; MTU];
    let Decision::Reply { len } = edge.decide(now, route, &mut packet, &mut reply) else {
        panic!("expected Retry");
    };
    // quiche checks the Retry integrity and actually consumes the token.
    let reply = &mut reply[..len];
    assert_eq!(Header::from_slice(reply, CID_LEN).unwrap().ty, Type::Retry);
    client
        .recv(
            reply,
            RecvInfo {
                from: route.local,
                to: route.peer,
            },
        )
        .unwrap();
    initial(&mut client)
}

fn short(cid: ServerCid) -> [u8; 32] {
    let mut packet = [0; 32];
    packet[0] = 0x40;
    packet[1..=CID_LEN].copy_from_slice(&cid.0);
    packet
}

#[test]
fn version_negotiation_and_retry_obey_ingress_and_output_caps() {
    let now = Instant::now();
    let route = route();
    let mut edge = ServerEdge::<u64>::new(now, 4).unwrap();
    let mut unsupported = [0xff; MTU];
    // Long header with no v1 Fixed Bit and a version-specific tail that is
    // invalid if treated as a v1 Initial token length.
    unsupported[..9].copy_from_slice(&[0x80, 0x0a, 0x1a, 0x2a, 0x3a, 1, 0x44, 1, 0x55]);
    let mut budget = [0; 12];
    for limit in [0, 12] {
        assert!(matches!(
            edge.decide(now, route, &mut unsupported, &mut budget[..limit]),
            Decision::Drop
        ));
    }
    let mut reply = [0; 13];
    let Decision::Reply { len: 13 } = edge.decide(now, route, &mut unsupported, &mut reply) else {
        panic!("expected budgeted VN");
    };
    let header = Header::from_slice(&mut reply, CID_LEN).unwrap();
    assert_eq!(header.ty, Type::VersionNegotiation);
    assert_eq!(header.dcid.as_ref(), &[0x55]);
    assert_eq!(header.scid.as_ref(), &[0x44]);
    assert_eq!(header.versions.unwrap(), [quiche::PROTOCOL_VERSION]);
    assert!(matches!(
        edge.decide(now, route, &mut unsupported[..MTU - 1], &mut reply),
        Decision::Drop
    ));
    unsupported[1..5].fill(0);
    assert!(matches!(
        edge.decide(now, route, &mut unsupported, &mut reply),
        Decision::Drop
    ));

    let mut client = client(route);
    let mut packet = initial(&mut client);
    let mut oversized = [0; MTU + 1];
    oversized[..MTU].copy_from_slice(&packet);
    let mut reply = [0; MTU];
    for packet in [&mut oversized[..], &mut packet[..MTU - 1]] {
        assert!(matches!(
            edge.decide(now, route, packet, &mut reply),
            Decision::Drop
        ));
    }
    assert!(matches!(
        edge.decide(now, route, &mut packet, &mut reply[..1]),
        Decision::Drop
    ));
    assert!(
        matches!(edge.decide(now, route, &mut packet, &mut reply), Decision::Reply { len } if len < MTU)
    );
    assert!(edge.aliases.is_empty());
}

#[test]
fn proof_binds_route_cid_key_and_expiry() {
    let now = Instant::now();
    let route = Route {
        local: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 4433, 0, 7).into(),
        peer: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 5544, 0, 9).into(),
        ..route()
    };
    let mut edge = ServerEdge::<u64>::new(now, 4).unwrap();
    let mut packet = retry_exchange(&mut edge, now, route);
    let mut reply = [0; MTU];
    for other in [
        Route {
            ingress: route.ingress + 1,
            ..route
        },
        Route {
            local: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 4433, 0, 8).into(),
            ..route
        },
        Route {
            peer: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 5544, 0, 8).into(),
            ..route
        },
        Route {
            peer: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 5545, 0, 9).into(),
            ..route
        },
    ] {
        assert!(matches!(
            edge.decide(now, other, &mut packet, &mut reply),
            Decision::Drop
        ));
    }

    let header = Header::from_slice(&mut packet, CID_LEN).unwrap();
    let token = header.token.unwrap();
    let start = packet
        .windows(token.len())
        .position(|part| part == token)
        .unwrap();
    let mut modified = packet;
    modified[start + token.len() - 1] ^= 1;
    assert!(matches!(
        edge.decide(now, route, &mut modified, &mut reply),
        Decision::Drop
    ));
    modified = packet;
    modified[6] ^= 1; // Change the Retry source CID, now the Initial's DCID.
    assert!(matches!(
        edge.decide(now, route, &mut modified, &mut reply),
        Decision::Drop
    ));

    let expires = now + Duration::from_millis(TOKEN_TTL_MS);
    let last_valid = expires - Duration::from_millis(1);
    let mut copy = packet;
    let Decision::Admit(proof) = edge.decide(last_valid, route, &mut copy, &mut []) else {
        panic!("expected fresh address proof");
    };
    let mut server = server_config();
    let mut foreign = ServerEdge::new(now, 4).unwrap();
    assert!(matches!(
        foreign.admit(last_valid, SystemTime::UNIX_EPOCH, proof, 1, &mut server),
        Err(EdgeError::InvalidProof)
    ));
    let Decision::Admit(proof) = edge.decide(last_valid, route, &mut copy, &mut []) else {
        panic!("expected fresh address proof");
    };
    assert!(matches!(
        edge.admit(expires, SystemTime::UNIX_EPOCH, proof, 1, &mut server),
        Err(EdgeError::InvalidProof)
    ));
    assert!(matches!(
        edge.decide(now, route, &mut packet, &mut reply),
        Decision::Drop
    ));
    assert!(edge.aliases.is_empty());
}

#[test]
fn exact_retirement_preserves_siblings_and_blocks_retry_replay() {
    let route = route();
    let now = Instant::now();
    let mut edge = ServerEdge::new(now, 2).unwrap();
    let mut replay = retry_exchange(&mut edge, now, route);
    let mut packet = replay;
    let mut duplicate = replay;
    let Decision::Admit(first) = edge.decide(now, route, &mut packet, &mut []) else {
        panic!("expected address proof");
    };
    let Decision::Admit(second) = edge.decide(now, route, &mut duplicate, &mut []) else {
        panic!("expected address proof before commit");
    };
    let mut server = server_config();
    let (cid, mut driver) = edge
        .admit(now, SystemTime::UNIX_EPOCH, first, 41, &mut server)
        .unwrap();
    assert!(matches!(
        edge.admit(now, SystemTime::UNIX_EPOCH, second, 42, &mut server),
        Err(EdgeError::AliasUnavailable)
    ));
    assert!(driver.source_ids().any(|id| *id == cid.as_quiche()));
    assert!(matches!(
        edge.issue_alias(cid, 42, &mut driver),
        Err(EdgeError::UnknownBinding)
    ));
    let alias = edge.issue_alias(cid, 41, &mut driver).unwrap();
    assert_ne!(cid, alias);
    assert!(driver.source_ids().any(|id| *id == alias.as_quiche()));
    assert!(matches!(
        edge.issue_alias(cid, 41, &mut driver),
        Err(EdgeError::Capacity)
    ));

    assert!(!edge.retire(now, &cid.as_quiche(), 42));
    let mut reply = [0xa5; MTU];
    assert!(matches!(
        edge.decide(now, route, &mut short(cid), &mut reply),
        Decision::Forward(41)
    ));
    assert!(matches!(
        edge.decide(
            now,
            Route {
                ingress: 12,
                ..route
            },
            &mut short(cid),
            &mut reply
        ),
        Decision::Drop
    ));
    assert!(edge.retire(now, &cid.as_quiche(), 41));
    assert!(!edge.retire(now, &cid.as_quiche(), 41));
    assert!(matches!(
        edge.decide(now, route, &mut short(cid), &mut reply),
        Decision::Drop
    ));
    assert!(matches!(
        edge.decide(now, route, &mut replay, &mut reply),
        Decision::Drop
    ));
    assert!(matches!(
        edge.decide(now, route, &mut short(alias), &mut reply),
        Decision::Forward(41)
    ));
    assert!(matches!(
        edge.issue_alias(alias, 41, &mut driver),
        Err(EdgeError::Capacity)
    ));
    assert_eq!(reply, [0xa5; MTU]); // Unknown/retired CID never emits a reset.

    let expires = now + Duration::from_millis(TOKEN_TTL_MS);
    assert_eq!(edge.reap(now, 1), 0);
    assert_eq!(edge.reap(expires, 0), 0);
    assert_eq!(edge.reap(expires, 1), 1);
    assert!(edge.alias(&cid.0).is_none());
    assert!(matches!(
        edge.decide(expires, route, &mut replay, &mut reply),
        Decision::Drop
    ));
    assert!(edge.retire(expires, &alias.as_quiche(), 41));
    assert!(matches!(
        edge.decide(expires, route, &mut short(alias), &mut reply),
        Decision::Drop
    ));
    assert_eq!(reply, [0xa5; MTU]);
}
