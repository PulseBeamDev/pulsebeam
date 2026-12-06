use pulsebeam_agent_core::{
    AgentCommand, ConnectionState, Effect, HostEvent, HttpEffect, HttpEvent, HttpHeader,
    HttpMethod, HttpResponse, TimerEffect, TimerEvent,
};
use pulsebeam_proto::state;
use tokio::{net::UdpSocket, time};

use crate::{
    quiche_driver::{Output, Submission},
    quiche_edge::{Decision, Route, ServerEdge},
    records::{Accepted, encode_admit_result},
    transport::{
        UDP_PAYLOAD_BYTES,
        server::{Bootstrap, ServerAssociation},
        server_tls::ServerTls,
    },
};

use super::*;

const INITIAL_EXPIRY: i64 = 10_000;
const RENEWED_EXPIRY: i64 = 20_000;

fn authorization(revision: u64, expires_at_unix_seconds: i64) -> Vec<u8> {
    state::codec::encode_quic_server(&state::ServerStateBatch {
        records: vec![state::ServerStateRecord {
            key: Some(state::ResourceKey {
                key: Some(state::resource_key::Key::Session(true)),
            }),
            confirmed: Some(state::ConfirmedState {
                value: Some(state::confirmed_state::Value::Session(
                    state::SessionState {
                        authorization: Some(state::Authorization {
                            revision,
                            expires_at_unix_seconds,
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
        }],
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn portable_scalar_association_admits_and_renews() {
    let identity = rcgen::generate_simple_self_signed(vec!["edge.example".into()]).unwrap();
    let tls =
        ServerTls::from_der([identity.cert.der()], &identity.signing_key.serialize_der()).unwrap();
    let mut server_config = tls.listener_config().unwrap();
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let (mut core, mut admit) = dial(tls.leaf_pin().unwrap());
    admit.port = NonZeroU16::new(address.port()).unwrap();
    let dcid = admit.initial_dcid;
    let fabric = FabricOffer::decode(admit.fabric);
    let generation = admit.generation;
    let start = Instant::now();
    let mut client = udp::UdpAssociation::connect(start, address.ip(), address.ip(), admit)
        .await
        .unwrap();
    let (grant, mut updated) = tokio::sync::mpsc::channel(1);
    let client_work = async {
        let mut renewal_started = false;
        loop {
            let event = client.progress(false, |_| None, |_| true).await.unwrap();
            let elapsed = start.elapsed();
            match event {
                Some(Event::Core(event)) => {
                    if let QuicEvent::Accepted {
                        generation: accepted,
                        participant_id,
                        ..
                    } = &event
                    {
                        assert_eq!(*accepted, generation);
                        assert_eq!(participant_id, "portable");
                        assert_eq!(core.snapshot().connection, ConnectionState::Joining);
                    }
                    core.handle_at(HostEvent::Quic(event), elapsed).unwrap();
                }
                None => (),
                _ => panic!("unexpected application event during verified admission"),
            }
            if !renewal_started && core.snapshot().authorization_expires_at == Some(INITIAL_EXPIRY)
            {
                core.command_at(
                    AgentCommand::RenewAuthorization("next-token".into()),
                    elapsed,
                )
                .unwrap();
                renewal_started = true;
            }
            while let Some(effect) = core.next_effect() {
                match effect {
                    Effect::Http(HttpEffect::Request {
                        operation, request, ..
                    }) => {
                        assert_eq!(request.method, HttpMethod::Patch);
                        assert!(request.uri.ends_with("conn_00000000001R010000000000004"));
                        assert!(
                            request
                                .headers
                                .iter()
                                .any(|header| header.value == "Bearer next-token")
                        );
                        core.handle_at(
                            HostEvent::Http(HttpEvent::Response {
                                operation,
                                response: HttpResponse {
                                    effective_uri: None,
                                    status: 204,
                                    body: vec![],
                                    headers: vec![HttpHeader {
                                        name: "ETag".into(),
                                        value: r#""auth-2""#.into(),
                                    }],
                                },
                            }),
                            elapsed,
                        )
                        .unwrap();
                        grant.send(()).await.unwrap();
                    }
                    Effect::Quic(effect) => client.submit(effect).unwrap(),
                    Effect::Timer(TimerEffect::Schedule { timer, after }) if after.is_zero() => {
                        core.handle_at(HostEvent::Timer(TimerEvent::Fired { timer }), elapsed)
                            .unwrap();
                    }
                    Effect::Timer(TimerEffect::Cancel { .. }) => (),
                    _ => panic!("unexpected effect during verified admission: {effect:?}"),
                }
            }
            let snapshot = core.snapshot();
            if snapshot.accepted_credential_revision == Some(1) {
                assert_eq!(snapshot.authorization_expires_at, Some(RENEWED_EXPIRY));
                assert_eq!(snapshot.connection, ConnectionState::Connected);
                assert_eq!(snapshot.participant_id.as_deref(), Some("portable"));
                assert_eq!(
                    snapshot.connection_id.as_ref().unwrap().as_str(),
                    "conn_00000000001R010000000000004"
                );
                break;
            }
        }
    };
    let mut redemptions = 0;
    let mut renewals = 0;
    let server_work = async {
        let mut edge = ServerEdge::new(start, 1).unwrap();
        let mut association: Option<ServerAssociation> = None;
        let mut bytes = [0; UDP_PAYLOAD_BYTES as usize + 1];
        let mut reply = [0; UDP_PAYLOAD_BYTES as usize];
        let mut saw_initial = false;
        loop {
            let deadline = association
                .as_ref()
                .and_then(|peer| peer.next_deadline(time::Instant::now().into_std()));
            let timer = async {
                if let Some(at) = deadline {
                    time::sleep_until(time::Instant::from_std(at)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let mut renewed = false;
            let packet = tokio::select! {
                received = server.recv_from(&mut bytes) => Some(received.unwrap()),
                () = timer => None,
                Some(()) = updated.recv() => { renewed = true; None },
            };
            let now = Instant::now();
            if let Some((size, source)) = packet {
                assert!(size <= usize::from(UDP_PAYLOAD_BYTES));
                let wire = &mut bytes[..size];
                if !saw_initial {
                    let header = quiche::Header::from_slice(wire, dcid.len()).unwrap();
                    assert_eq!(header.ty, quiche::Type::Initial);
                    assert_eq!(header.dcid.as_ref(), &dcid);
                    saw_initial = true;
                }
                let route = Route {
                    ingress: 0,
                    local: address,
                    peer: source,
                };
                if let Some(peer) = association.as_mut() {
                    peer.receive(now, std::time::SystemTime::now(), route, wire);
                } else {
                    match edge.decide(now, route, wire, &mut reply) {
                        Decision::Reply { len } => {
                            server.send_to(&reply[..len], source).await.unwrap();
                        }
                        Decision::Admit(proof) => {
                            let (_, peer) = ServerAssociation::admit(
                                &mut edge,
                                proof,
                                (),
                                &mut server_config,
                                now,
                                std::time::SystemTime::now(),
                            )
                            .unwrap();
                            association = Some(peer);
                        }
                        _ => panic!("unexpected edge decision during portable admission"),
                    }
                }
            }
            if let Some(peer) = association.as_mut() {
                peer.tick(now);
                if let Some(attach) = peer.take_bootstrap(now).unwrap() {
                    redemptions += 1;
                    assert!(
                        matches!(attach, Bootstrap { initial, ticket } if initial == dcid && ticket == [19; 32])
                    );
                    let accepted = encode_admit_result(Ok(Accepted {
                        fabric,
                        connection: [0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1],
                        participant: "portable",
                        room: None,
                        capabilities: &[],
                    }))
                    .unwrap();
                    write_frame(peer, now, Kind::AdmitResult, &accepted);
                    assert!(peer.finish_admission());
                    write_frame(
                        peer,
                        now,
                        Kind::ServerState,
                        &authorization(1, INITIAL_EXPIRY),
                    );
                }
                if renewed {
                    renewals += 1;
                    write_frame(
                        peer,
                        now,
                        Kind::ServerState,
                        &authorization(2, RENEWED_EXPIRY),
                    );
                }
                loop {
                    peer.prepare_output(now).unwrap();
                    let Output::Ready(packet) = peer.output(now) else {
                        break;
                    };
                    assert_eq!(packet.from, address);
                    assert_eq!(
                        server.send_to(packet.payload, packet.to).await.unwrap(),
                        packet.payload.len()
                    );
                    let id = packet.id;
                    peer.settle_output(id, Submission::Submitted).unwrap();
                }
            }
        }
    };
    time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            () = client_work => (),
            () = server_work => unreachable!(),
        }
    })
    .await
    .unwrap();
    assert_eq!(redemptions, 1);
    assert_eq!(renewals, 1);
}

fn write_frame(peer: &mut ServerAssociation, now: Instant, kind: Kind, body: &[u8]) {
    peer.offer_control(kind, body).unwrap();
    assert_eq!(
        peer.write_control(now),
        Ok(Write::Admitted { kind, at: now })
    );
}
