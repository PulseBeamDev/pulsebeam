use std::num::{NonZeroU16, NonZeroU64};

use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    frame::{Direction, Kind, Phase},
    quiche_edge::{Decision, Route, ServerCid, ServerEdge, dispatch},
    records::{Accepted, Admit, Datagram, DatagramKind, encode_admit_result},
    transport::{
        DatagramAdmission, NativeDatagram,
        control::{ControlFrames, Error as ControlError, Read, Write},
        server::ServerAssociation,
        server_tls::ServerTls,
    },
};

use super::*;

struct Link {
    edge: ServerEdge<u64>,
    config: ServerConfig,
    client: ConnectionDriver,
    server: Option<(ServerCid, ServerAssociation)>,
    initial_route: Route,
    blocked_checked: bool,
    verification: Receiver<Verification>,
    wire: Vec<(Instant, Side, SocketAddr, usize)>,
}

impl Link {
    fn new(credentials: &Credentials) -> Result<Self> {
        let local = SocketAddr::new(turmoil::current_ip(), 4433);
        let peer = SocketAddr::new(local.ip(), 4321);
        let (verifier, verification) = mpsc::channel();
        let client_tls = credentials.tls(Side::Client, Case::LostInitial, verifier)?;
        let config = ServerTls::from_der(
            [credentials.server.leaf.to_der()?],
            &credentials.server.key.private_key_to_der_pkcs8()?,
        )?
        .listener_config()?;
        let client = ConnectionDriver::connect(
            &mut ClientConfig::new(client_tls)?,
            SERVER_NAME,
            &ConnectionId::from_ref(b"port-client-0000"),
            peer,
            local,
        )?;
        Ok(Self {
            edge: ServerEdge::new(Instant::now(), 8)?,
            config,
            client,
            server: None,
            initial_route: Route {
                ingress: 14,
                local,
                peer,
            },
            blocked_checked: false,
            verification,
            wire: Vec::new(),
        })
    }

    fn client_flight(&mut self) -> Result {
        self.client.prepare_output()?;
        let Output::Ready(packet) = self.client.output() else {
            return Ok(());
        };
        let (id, local, peer) = (packet.id, packet.to, packet.from);
        let mut bytes = packet.payload.to_vec();
        self.client.settle_output(id, Submission::Submitted)?;
        let route = Route {
            local,
            peer,
            ..self.initial_route
        };
        let now = Instant::now();
        self.wire.push((now, Side::Client, peer, bytes.len()));
        if let Some((initial_cid, server)) = self.server.as_mut() {
            let cid = dispatch::destination(&bytes)
                .filter(|destination| destination.live)
                .and_then(|destination| ServerCid::parse(destination.cid))
                .ok_or("missing live destination CID")?;
            assert_eq!(self.edge.live_target(cid, route.ingress), Some(14));
            if route.peer != self.initial_route.peer {
                assert_ne!(cid, *initial_cid, "rebinding must use the rotated CID");
            }
            assert!(bytes.len() <= MTU);
            server.receive(now, route, &mut bytes);
            return Ok(());
        }
        let mut reply = [0; MTU];
        match self.edge.decide(now, route, &mut bytes, &mut reply) {
            Decision::Reply { len } => {
                self.client
                    .receive(reply.get_mut(..len).ok_or("Retry size")?, local, peer)?;
            }
            Decision::Admit(proof) => {
                self.server = Some(
                    ServerAssociation::admit(&mut self.edge, proof, 14, &mut self.config, now)
                        .map_err(|err| format!("server proof: {err:?}"))?,
                );
            }
            _ => return Err("unexpected decision while opening native server port".into()),
        }
        Ok(())
    }

    fn server_flight(&mut self) -> Result {
        let Some((_, server)) = self.server.as_mut() else {
            return Ok(());
        };
        server.tick(Instant::now());
        server.prepare_output()?;
        let Output::Ready(packet) = server.output() else {
            return Ok(());
        };
        let (id, from, to) = (packet.id, packet.from, packet.to);
        let mut bytes = packet.payload.to_vec();
        if !self.blocked_checked {
            server.settle_output(id, Submission::Blocked)?;
            server.prepare_output()?;
            let Output::Ready(retained) = server.output() else {
                return Err("blocked image disappeared".into());
            };
            assert_eq!(
                (retained.id, retained.from, retained.to, retained.payload),
                (id, from, to, bytes.as_slice())
            );
            self.blocked_checked = true;
        }
        assert!(bytes.len() <= MTU);
        assert_eq!(from, self.initial_route.local);
        self.wire
            .push((Instant::now(), Side::Server, to, bytes.len()));
        server.settle_output(id, Submission::Submitted)?;
        assert!(server.settle_output(id, Submission::Submitted).is_err());
        self.client.receive(&mut bytes, from, to)?;
        Ok(())
    }

    async fn cycle(&mut self) -> Result {
        self.client.on_timeout();
        self.client_flight()?;
        // Keep recovery samples and candidate pacing on a nonzero RTT.
        tokio::time::sleep(TICK).await;
        self.server_flight()?;
        tokio::time::sleep(TICK).await;
        Ok(())
    }

    async fn until(&mut self, stage: &str, mut ready: impl FnMut(&mut Self) -> bool) -> Result {
        for _ in 0..1_000 {
            if ready(self) {
                return Ok(());
            }
            self.cycle().await?;
        }
        let start = self.wire.len().saturating_sub(24);
        let wire = self.wire.get(start..).unwrap_or_default();
        let server = self
            .server
            .as_ref()
            .map(|(_, port)| (port.published_route(), port.is_closing()));
        let timer = self.client.next_deadline();
        let client_error = self.client.local_error();
        Err(format!("server port did not progress: {stage}; server {server:?}; client {timer:?} {client_error:?}; wire {wire:?}").into())
    }

    #[allow(
        clippy::expect_used,
        reason = "fixture cannot exercise the admitted owner before setup"
    )]
    fn server(&mut self) -> &mut ServerAssociation {
        &mut self.server.as_mut().expect("opened server port").1
    }
}

fn control(client: &mut ConnectionDriver, kind: Kind, body: &[u8], phase: Phase) -> Result {
    let wire = pulsebeam_agent_quic::frame::encode(kind, body, Direction::Client, phase)
        .map_err(|err| format!("control encode: {err:?}"))?;
    assert_eq!(client.write_control(&wire)?, wire.len());
    Ok(())
}

fn endpoint_payload(frame: NativeDatagram<'_>) -> Option<Vec<u8>> {
    match frame {
        NativeDatagram::Endpoint(datagram) => Some(datagram.payload.to_vec()),
        NativeDatagram::Packet { .. } => None,
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    StalledRedemption,
    Rebind,
    FailedRebind,
}

#[allow(
    clippy::unwrap_used,
    reason = "fixture assertions fail the qualification test"
)]
async fn witness(credentials: Rc<Credentials>, scenario: Scenario) -> Result {
    let mut link = Link::new(&credentials)?;
    link.until("TLS handshake", |link| {
        link.client.is_established() && link.server().application_ready()
    })
    .await?;
    assert!(link.blocked_checked);
    let (verified, error) = link.verification.try_recv()?;
    assert!(verified, "server certificate verification: {error:?}");
    let route = link.initial_route;
    assert_eq!(link.server().published_route(), route);
    assert!(!link.server().finish_admission());
    assert!(link.server().take_admit(Instant::now()).unwrap().is_none());
    let payload = Datagram {
        kind: DatagramKind::Rtcp,
        binding: NonZeroU16::MIN,
        payload: &[0x73; APPLICATION_DATAGRAM_BYTES - 3],
    };
    assert_eq!(
        link.server().offer_datagram(Datagram { ..payload }),
        Err(DatagramAdmission::Full)
    );
    let admit = Admit {
        attempt: NonZeroU64::MIN,
        fabric: FabricOffer::CURRENT,
        room: Some("room"),
        owner: "placement-ticket",
        token: "private-auth-test-token",
        successor: Some(b"prior-receipt"),
    }
    .encode()
    .unwrap();
    control(&mut link.client, Kind::Admit, &admit, Phase::Bootstrap)?;
    link.until("Admit readable", |link| link.server().control_readable())
        .await?;
    let mut result = None;
    link.until("Admit body", |link| {
        result = link.server().take_admit(Instant::now()).unwrap();
        result.is_some()
    })
    .await?;
    assert!(result.is_some_and(|body| body == admit));
    assert!(link.server().take_admit(Instant::now()).unwrap().is_none());
    assert_eq!(link.server().peer_fabric(), Some(FabricOffer::CURRENT));
    if matches!(scenario, Scenario::StalledRedemption) {
        let after = Instant::now()
            .checked_add(Duration::from_secs(5))
            .ok_or("admission deadline")?;
        link.server().tick(after);
        assert!(link.server().is_closing());
        assert!(!link.server().finish_admission());
        assert!(link.server().take_admit(after).unwrap().is_none());
        return link
            .until("stalled redemption close", |link| link.client.is_closing())
            .await;
    }
    let accepted = encode_admit_result(Ok(Accepted {
        connection: [7; 16],
        fabric: FabricOffer::CURRENT,
        participant: "participant",
        room: Some("room"),
        capabilities: b"caps",
    }))
    .unwrap();
    link.server()
        .offer_control(Kind::AdmitResult, &accepted)
        .unwrap();
    assert!(!link.server().finish_admission());
    let now = Instant::now();
    assert_eq!(
        link.server().write_control(now),
        Ok(Write::Admitted {
            kind: Kind::AdmitResult,
            at: now
        })
    );
    assert_eq!(link.server().write_control(now), Ok(Write::Empty));
    assert!(link.server().finish_admission());
    assert!(!link.server().finish_admission());

    link.server()
        .offer_datagram(Datagram { ..payload })
        .unwrap();
    assert_eq!(
        link.server().offer_datagram(Datagram { ..payload }),
        Err(DatagramAdmission::Full)
    );
    let mut frames = ControlFrames::new(Direction::Client);
    let mut reply = None;
    link.until("AdmitResult delivery", |link| {
        if let Read::Frame(frame) = frames
            .read(&mut link.client, Phase::Bootstrap, Instant::now())
            .unwrap()
        {
            reply = Some(frame);
        }
        reply.is_some()
    })
    .await?;
    assert!(reply.is_some_and(|frame| frame.kind == Kind::AdmitResult && frame.body == accepted));
    let mut scratch = [0; APPLICATION_DATAGRAM_BYTES];
    let expected = payload.encode(APPLICATION_DATAGRAM_BYTES).unwrap();
    assert_eq!(expected.len(), APPLICATION_DATAGRAM_BYTES);
    let mut read = None;
    link.until("server DATAGRAM delivery", |link| {
        read = link.client.read_datagram(&mut scratch).ok();
        read.is_some()
    })
    .await?;
    assert_eq!(
        read.and_then(|len| scratch.get(..len)),
        Some(expected.as_slice())
    );

    let (cid, server) = link.server.as_mut().ok_or("server missing")?;
    let alias = server
        .issue_alias(&mut link.edge, *cid, 14)
        .map_err(|err| format!("server alias: {err:?}"))?;
    assert!(server.source_ids().any(|id| *id == alias.as_quiche()));
    // Short headers do not carry a CID length. The client uses one length
    // for its initial and spare source IDs, just like the native adapter.
    link.client
        .issue_source_id(&ConnectionId::from_ref(b"port-client-0001"), 307)?;
    for _ in 0..20 {
        link.cycle().await?;
    }

    let candidate = Route {
        peer: SocketAddr::new(route.peer.ip(), 4322),
        ..route
    };
    let mut bad = [0; 80];
    let alias = alias.as_quiche();
    let (first, rest) = bad
        .split_first_mut()
        .ok_or("invalid fixture short header")?;
    *first = 0x40;
    rest.get_mut(..alias.len())
        .ok_or("invalid fixture CID")?
        .copy_from_slice(alias.as_ref());
    link.server().receive(Instant::now(), candidate, &mut bad);
    assert!(
        link.server().application_ready(),
        "an observed tuple is not path authority"
    );
    assert_eq!(link.server().published_route(), route);

    link.server()
        .offer_control(Kind::ServerState, b"staged-before-rebind")
        .unwrap();
    link.client.migrate_source(candidate.peer)?;
    let mut coalesced = Vec::new();
    for (kind, body) in [
        (Kind::ClientState, b"candidate-input".as_slice()),
        (Kind::Close, &[]),
    ] {
        coalesced.extend(
            pulsebeam_agent_quic::frame::encode(kind, body, Direction::Client, Phase::Admitted)
                .unwrap(),
        );
    }
    assert_eq!(link.client.write_control(&coalesced)?, coalesced.len());
    link.client.send_datagram(&expected)?;
    for _ in 0..25 {
        // Do not deliver server output yet. No PATH_RESPONSE to the server's
        // challenge can complete validation during this assertion window.
        link.client_flight()?;
        if !link.server().application_ready() {
            break;
        }
        tokio::time::sleep(TICK).await;
    }
    assert!(!link.server().application_ready());
    assert_eq!(link.server().published_route(), route);
    assert!(!link.server().control_readable());
    assert!(matches!(
        link.server().read_control(Instant::now()),
        Ok(Read::Pending)
    ));
    assert!(
        link.server()
            .read_native_datagram(endpoint_payload)
            .is_none()
    );
    assert_eq!(
        link.server().write_control(Instant::now()),
        Ok(Write::Pending)
    );
    assert_eq!(
        link.server().offer_control(Kind::ServerState, b"blocked"),
        Err(ControlError::Backpressure)
    );
    assert_eq!(
        link.server().offer_datagram(Datagram { ..payload }),
        Err(DatagramAdmission::Full)
    );

    if matches!(scenario, Scenario::FailedRebind) {
        let after = Instant::now()
            .checked_add(Duration::from_secs(6))
            .ok_or("path deadline")?;
        link.server().tick(after);
        assert!(link.server().is_closing());
        assert_eq!(link.server().published_route(), route);
        assert!(
            link.server()
                .read_native_datagram(endpoint_payload)
                .is_none()
        );
        assert!(matches!(
            link.server().read_control(after),
            Ok(Read::Pending)
        ));
        return Ok(());
    }

    link.until("candidate validation", |link| {
        link.server().application_ready()
    })
    .await?;
    assert_eq!(link.server().published_route(), candidate);
    let now = Instant::now();
    assert_eq!(
        link.server().write_control(now),
        Ok(Write::Admitted {
            kind: Kind::ServerState,
            at: now
        })
    );
    assert_eq!(link.server().write_control(now), Ok(Write::Empty));
    let mut state = false;
    let mut data = false;
    link.until("candidate input delivery", |link| {
        if let Read::Frame(frame) = link.server().read_control(Instant::now()).unwrap() {
            assert_eq!(frame.kind, Kind::ClientState);
            assert_eq!(frame.body, b"candidate-input");
            // The next complete frame is already readable without another UDP wake.
            assert!(link.server().control_readable());
            assert!(matches!(
                link.server().read_control(Instant::now()),
                Ok(Read::Frame(close)) if close.kind == Kind::Close && close.body.is_empty()
            ));
            assert!(matches!(
                link.server().read_control(Instant::now()),
                Ok(Read::Pending)
            ));
            state = true;
        }
        if let Some(result) = link.server().read_native_datagram(endpoint_payload) {
            assert_eq!(result.unwrap().as_deref(), Some(payload.payload));
            data = true;
        }
        state && data
    })
    .await?;
    let mut state_reply = false;
    link.until("post-validation ServerState delivery", |link| {
        if let Read::Frame(frame) = frames
            .read(&mut link.client, Phase::Admitted, Instant::now())
            .unwrap()
        {
            assert_eq!(frame.kind, Kind::ServerState);
            assert_eq!(frame.body, b"staged-before-rebind");
            state_reply = true;
        }
        state_reply
    })
    .await
}

#[test]
fn admitted_server_port_gates_application_io_until_authenticated_path_validation() -> Result {
    let _clock = SimClocksGuard::init();
    let credentials = Rc::new(Credentials::generate()?);
    for scenario in [
        Scenario::StalledRedemption,
        Scenario::Rebind,
        Scenario::FailedRebind,
    ] {
        let mut sim = turmoil::Builder::new()
            .rng_seed(307)
            .simulation_duration(Duration::from_secs(8))
            .tick_duration(TICK)
            .build();
        let credentials = credentials.clone();
        sim.client("server-port", async move {
            witness(credentials, scenario).await
        });
        sim.run()?;
    }
    Ok(())
}
