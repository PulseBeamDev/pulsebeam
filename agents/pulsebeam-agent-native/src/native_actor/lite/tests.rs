use std::net::Ipv4Addr;

use agent_core::{AgentConfig, ConnectionState};
use pulsebeam_core::net::{AsyncHttpClient, EffectiveUri, HttpRequest, HttpResult};
use pulsebeam_proto::{
    native_lite::{
        AssociationRole, Bootstrap, ControlBinding, Create, ProfileTable, UdpAssociation,
    },
    state::{ControlOwnershipResult, datagram},
};
use pulsebeam_rtc::{
    LocalIceCredentials, NetworkInput, Output, PacketFeedbackKind, RtcConnection, TransmitTarget,
    UdpRtpBootstrap, UdpRtpControl, UdpRtpControlStream, UdpRtpParameters, UdpRtpRole,
};
use tokio::{
    net,
    sync::{mpsc, oneshot},
};

use super::*;

const ROOM: &str = "room";
const LOCATION: &str = "/test-resource";
const BUDGET: usize = datagram::MAX_CONTROL_BYTES;

fn connection_id() -> String {
    pulsebeam_core::identity::ConnectionId::from_bytes([
        0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1,
    ])
    .as_str()
}

struct Exchange {
    request: HttpRequest,
    response: oneshot::Sender<http::Response<Vec<u8>>>,
}

struct TestHttp(mpsc::Sender<Exchange>);

impl AsyncHttpClient for TestHttp {
    fn execute(&self, request: HttpRequest) -> HttpResult<'_> {
        Box::pin(async move {
            let (response, rx) = oneshot::channel();
            self.0.send(Exchange { request, response }).await.unwrap();
            Ok(rx.await?)
        })
    }
}

impl Exchange {
    fn reply(self, builder: http::response::Builder, body: Vec<u8>) {
        self.response
            .send(
                builder
                    .extension(EffectiveUri(self.request.uri().to_string()))
                    .body(body)
                    .unwrap(),
            )
            .unwrap();
    }
}

struct Edge {
    socket: net::UdpSocket,
    rtc: RtcConnection,
    stream: UdpRtpControlStream,
}

impl Edge {
    async fn admit(exchange: Exchange) -> Self {
        assert_eq!(exchange.request.method(), http::Method::POST);
        assert_eq!(exchange.request.uri().path(), "/api/v1/native/lite");
        let create: Create = serde_json::from_slice(exchange.request.body()).unwrap();
        assert_eq!(create.room, ROOM);
        for direction in [
            &create.capabilities.client_to_edge,
            &create.capabilities.edge_to_client,
        ] {
            assert!(direction.rtp.codecs.is_empty());
            assert!(
                direction
                    .byte_record
                    .as_ref()
                    .is_some_and(|data| data.rtx_supported)
            );
        }
        let socket = net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let bootstrap = UdpRtpBootstrap::prepare(
            vec![socket.local_addr().unwrap()],
            None,
            Default::default(),
            ConnectionEntropy::new([8; 32]),
        )
        .unwrap();
        let local = bootstrap.parameters();
        let association = UdpAssociation::new(
            AssociationRole::Edge,
            local.ice.ufrag().into(),
            local.ice.password().into(),
            local.fingerprint,
            local.candidates.clone(),
        )
        .unwrap();
        let (ufrag, password, fingerprint, candidates) = create.association.into_parameters();
        let peer = UdpRtpParameters {
            ice: LocalIceCredentials::new(ufrag, password).unwrap(),
            fingerprint,
            candidates,
        };
        let control = UdpRtpControl {
            client: [10, 11],
            edge: [12, 13],
            payload_type: 126,
            repair_payload_type: 127,
            mid_extension_id: 1,
        };
        let (rtc, stream) = bootstrap
            .connect_with_control(
                peer,
                UdpRtpRole::Edge,
                pulsebeam_rtc::RtpCapabilities {
                    codecs: Vec::new(),
                    extensions: Default::default(),
                    feedback: PacketFeedbackKind::Rfc8888,
                    limits: Default::default(),
                },
                control,
                Instant::now().into_std(),
            )
            .unwrap();
        let answer = Bootstrap {
            room_id: ROOM.into(),
            participant_id: "participant".into(),
            connection_id: connection_id(),
            association,
            control: ControlBinding {
                client: control.client,
                edge: control.edge,
                payload_type: control.payload_type,
                repair_payload_type: control.repair_payload_type,
                mid_extension_id: control.mid_extension_id,
            },
            profiles: ProfileTable::new(Vec::new()).unwrap(),
        };
        exchange.reply(
            http::Response::builder()
                .status(201)
                .header("location", LOCATION)
                .header("etag", r#""auth-1""#),
            serde_json::to_vec(&answer).unwrap(),
        );
        Self {
            socket,
            rtc,
            stream,
        }
    }

    async fn ownership_request(&mut self, after: u64) -> u64 {
        let mut packet = [0; 1500];
        let local = self.socket.local_addr().unwrap();
        loop {
            match self.rtc.poll(Instant::now().into_std()) {
                Output::Transmit(tx) => {
                    let TransmitTarget::Udp { remote, .. } = tx.target else {
                        panic!("unexpected edge transmit")
                    };
                    self.socket.send_to(&tx.payload, remote).await.unwrap();
                }
                Output::Event(event) => {
                    if let Some(payload) = self.stream.receive_payload(&event)
                        && let Ok(query) = datagram::decode_ownership_request(payload, BUDGET)
                        && query.request > after
                    {
                        return query.request;
                    }
                }
                Output::Idle { next_wakeup } => tokio::select! {
                    _ = deadline(next_wakeup.map(Instant::from_std)) => (),
                    packet_read = self.socket.recv_from(&mut packet) => {
                        let (size, remote) = packet_read.unwrap();
                        let now = Instant::now().into_std();
                        self.rtc.receive(now, now, NetworkInput::Udp {
                            local,
                            remote,
                            ecn: None,
                            payload: packet[..size].to_vec().into(),
                        }).unwrap();
                    },
                },
                output => panic!("unexpected edge output: {output:?}"),
            }
        }
    }

    fn answer_ownership(&mut self, request: u64) {
        let payload = datagram::encode_ownership_result(
            &ControlOwnershipResult {
                request,
                ..Default::default()
            },
            BUDGET,
        )
        .unwrap();
        self.stream
            .write_payload(
                &mut self.rtc,
                Instant::now().into_std(),
                &payload.into(),
                1_200,
            )
            .unwrap();
    }
}

#[tokio::test]
async fn actor_waits_for_protected_udp_and_requeries_ownership_after_patch() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (http_tx, mut http_rx) = mpsc::channel(2);
        let (agent, run) = Agent::lite_parts(
            Config::new(AgentConfig {
                endpoint: "https://edge.example".into(),
                token: "initial.token".into(),
                retry: Default::default(),
                log_level: agent_core::LogLevel::Off,
            }),
            Host::new(Box::new(TestHttp(http_tx))),
        )
        .unwrap();
        let run = tokio::spawn(run);
        agent.join(ROOM.into()).unwrap();
        let mut edge = Edge::admit(http_rx.recv().await.unwrap()).await;
        let mut snapshots = agent.snapshots();
        // The 201 alone is not Ready: the test edge has not driven any UDP yet.
        let state = snapshots
            .wait_for(|state| {
                state.connection == ConnectionState::WaitingForTransport
                    || state.terminal_failure.is_some()
            })
            .await
            .unwrap()
            .clone();
        assert_eq!(
            state.connection,
            ConnectionState::WaitingForTransport,
            "{state:?}"
        );
        let before = edge.ownership_request(0).await;
        assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
        assert_eq!(
            agent.snapshot().connection_id.unwrap().as_str(),
            connection_id()
        );

        agent.renew("renewed.token".into()).unwrap();
        let patch = http_rx.recv().await.unwrap();
        assert_eq!(patch.request.method(), http::Method::PATCH);
        assert_eq!(patch.request.uri().path(), LOCATION);
        assert_eq!(patch.request.headers()["if-match"], r#""auth-1""#);
        patch.reply(
            http::Response::builder()
                .status(204)
                .header("etag", r#""auth-2""#),
            Vec::new(),
        );
        snapshots
            .wait_for(|state| state.accepted_credential_revision == Some(1))
            .await
            .unwrap();
        edge.answer_ownership(before);
        assert!(edge.ownership_request(before).await > before);

        let close = tokio::spawn(async move { agent.close().await.unwrap() });
        let delete = http_rx.recv().await.unwrap();
        assert_eq!(delete.request.method(), http::Method::DELETE);
        assert_eq!(delete.request.uri().path(), LOCATION);
        assert_eq!(
            delete.request.headers()["authorization"],
            "Bearer renewed.token"
        );
        delete.reply(http::Response::builder().status(204), Vec::new());
        close.await.unwrap();
        run.await.unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn a_rejected_patch_cannot_revive_a_pending_ownership_query() {
    let now = Instant::now();
    let grant = NonZeroU64::MIN;
    let mut ownership = Ownership {
        pending: Some(OwnershipRequest::Current(grant)),
        ..Default::default()
    };
    ownership.invalidate(now, false);
    ownership.invalidate(now, true);
    assert!(ownership.observe(Some(grant), None, now).is_none());
    assert_eq!(ownership.refresh, Some(now));
}
