use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU64},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use pulsebeam::{
    entity::ConnectionId,
    node::{IceTcpConfig, NativeQuicTls, NodeBuilder},
    sim_metrics::residence::admitted_resident,
};
use pulsebeam_agent_quic::{
    data_bindings::{FabricBinding, FabricOffer},
    fabric::{
        FabricPacket, Header, Profile,
        packet::{BASE_BYTES, MAX_PACKET_BYTES},
    },
    frame::{Frame, Kind, Phase},
    quiche_edge::dispatch,
    records::{Admit, Renew, RenewResult},
    transport::{
        self, DatagramAdmission, NativeDatagram,
        client::{
            ClientTls, ClientTransport,
            admission::{Admission, ClientAdmission},
        },
        control::{ControlFrames, Read, Write},
        framing::{Receiver, SendProgress, Sender},
        socket::Flush,
    },
};
use pulsebeam_core::auth::{
    DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID, KeyRegistry,
    KeyRegistryEntry,
};
use pulsebeam_proto::state::DataV1Delivery;
use pulsebeam_runtime::{
    net::tcp::{TcpListener, TcpStream},
    rand::{self, SeedableRng},
    rt::MigrationHandle,
    sync::CancellationToken,
    time::Instant,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LEGACY_FABRIC_OFFER: FabricOffer = FabricOffer::decode([1, 1, 0, 1, 0x03, 0xfc]);

struct Client {
    transport: ClientTransport,
    socket: pulsebeam_udp::UdpSocket,
    data_wire: Option<FabricBinding>,
    data_senders: BTreeMap<NonZeroU16, Sender>,
    data_receivers: BTreeMap<NonZeroU16, Receiver>,
}

impl Client {
    async fn new(
        edge: SocketAddr,
        roots: ClientTls,
        placement: &pulsebeam_agent_core::placement::Placement,
    ) -> Result<Self> {
        ensure!(
            placement.port.get() == edge.port(),
            "placement did not advertise the RTC UDP port"
        );
        let socket = transport::socket::bind(SocketAddr::new(edge.ip(), 0))
            .await?
            .activate()?;
        let transport = ClientTransport::connect(
            &roots,
            socket.local_addr(),
            edge,
            &placement.host,
            placement.initial_dcid,
        )
        .map_err(|e| anyhow::anyhow!("client start: {e:?}"))?;
        Ok(Self {
            transport,
            socket,
            data_wire: None,
            data_senders: BTreeMap::new(),
            data_receivers: BTreeMap::new(),
        })
    }

    async fn progress(&mut self) -> Result<()> {
        self.transport.service_timer();
        let blocked = match self.transport.flush(&mut self.socket)? {
            Flush::PathMtu => anyhow::bail!("fixture path MTU"),
            Flush::Blocked => true,
            Flush::Sent => return Ok(()),
            Flush::Empty => false,
        };
        let wait = self
            .transport
            .deadline()
            .map_or(Duration::from_secs(1), |at| {
                at.saturating_duration_since(std::time::Instant::now())
            });
        pulsebeam_runtime::select! {
            ready = self.socket.readable() => ready?,
            ready = async {
                if blocked { self.socket.writable().await } else { std::future::pending().await }
            } => return Ok(ready?),
            () = pulsebeam_runtime::time::sleep(wait) => return Ok(()),
        }
        match self.socket.try_recv_batch() {
            Ok(batch) => {
                for item in batch.iter() {
                    self.transport.receive(item);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    async fn admit(&mut self, admit: Admit<'_>) -> Result<(Admission, ControlFrames)> {
        let mut admission =
            ClientAdmission::new(&admit, (Instant::now() + Duration::from_secs(5)).into_std())
                .map_err(|error| anyhow::anyhow!("invalid admission: {error:?}"))?;
        loop {
            if let Some(accepted) = admission
                .poll(self.transport.connection(), Instant::now().into_std())
                .map_err(|error| anyhow::anyhow!("admission failed: {error:?}"))?
            {
                self.data_wire = Some(admit.fabric.bind(accepted.0.fabric, Profile::Data, 0)?);
                return Ok(accepted);
            }
            if !admission.has_buffered_control(self.transport.connection()) {
                self.progress().await?;
            }
        }
    }

    async fn send(
        &mut self,
        control: &mut ControlFrames,
        kind: Kind,
        body: &[u8],
        phase: Phase,
    ) -> Result<()> {
        control
            .offer(kind, body, phase)
            .map_err(|e| anyhow::anyhow!("offering {kind:?}: {e:?}"))?;
        loop {
            let result = control
                .write(self.transport.connection(), Instant::now().into_std())
                .map_err(|e| anyhow::anyhow!("writing {kind:?}: {e:?}"))?;
            if matches!(result, Write::Admitted { .. }) {
                return Ok(());
            }
            self.progress().await?;
        }
    }

    async fn send_data(&mut self, binding: std::num::NonZeroU16, payload: &[u8]) -> Result<()> {
        self.offer_data(binding, payload)
            .await?
            .map_err(|error| anyhow::anyhow!("DATA datagram admission: {error:?}"))?;
        self.progress().await
    }

    async fn offer_data(
        &mut self,
        binding: std::num::NonZeroU16,
        payload: &[u8],
    ) -> Result<std::result::Result<(), DatagramAdmission>> {
        let selected = self.data_wire.context("DATA framing not negotiated")?;
        let Ok(identity) = pulsebeam_proto::data_record::wire_identity(payload) else {
            return Ok(Err(DatagramAdmission::Size));
        };
        let packet = FabricPacket::new(
            Header {
                profile: Profile::Data,
                marker: identity.final_fragment(),
                sequence: 0,
                timestamp: 0,
            },
            &[],
            payload,
        )?;
        let mut bytes = [0; MAX_PACKET_BYTES];
        let len = selected.agreement.write(&packet, &mut bytes)?;
        self.data_senders
            .entry(binding)
            .or_insert_with(|| Sender::new(selected.framing, binding))
            .start(
                Instant::now().into_std(),
                Box::from(bytes.get(..len).context("DATA fixture encoding")?),
            )
            .map_err(|error| anyhow::anyhow!("starting DATA packet: {error:?}"))?;
        loop {
            let sender = self
                .data_senders
                .get_mut(&binding)
                .context("missing DATA fixture sender")?;
            match self
                .transport
                .offer_packet(sender, Instant::now().into_std())
            {
                Ok(SendProgress::Partial | SendProgress::Deferred(_)) => self.progress().await?,
                Ok(SendProgress::Admitted) => return Ok(Ok(())),
                result => anyhow::bail!("offering DATA packet: {result:?}"),
            }
        }
    }

    async fn receive_data(&mut self, expected_binding: u16, expected: &[u8]) -> Result<()> {
        self.receive_data_matching(expected_binding, |payload| payload == expected)
            .await
    }

    async fn receive_data_matching(
        &mut self,
        expected_binding: u16,
        matches_payload: impl Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let selected = self.data_wire.context("DATA framing not negotiated")?;
        let binding = NonZeroU16::new(expected_binding).context("zero DATA binding")?;
        loop {
            let receiver = self
                .data_receivers
                .entry(binding)
                .or_insert_with(|| Receiver::new(selected.framing, binding));
            let result = self
                .transport
                .read_native_datagram(|datagram| -> Result<Option<bool>> {
                    let NativeDatagram::Packet {
                        binding: actual,
                        wire,
                    } = datagram
                    else {
                        anyhow::bail!("unexpected non-Fabric datagram");
                    };
                    ensure!(actual == binding, "unexpected DATA binding {actual}");
                    let Some(bytes) =
                        receiver
                            .receive(Instant::now().into_std(), wire)
                            .map_err(|error| {
                                anyhow::anyhow!("invalid DATA transport frame: {error:?}")
                            })?
                    else {
                        return Ok(None);
                    };
                    let packet = selected.agreement.decode(bytes.as_ref())?;
                    let identity = pulsebeam_proto::data_record::wire_identity(packet.payload())
                        .map_err(|error| anyhow::anyhow!("invalid DATA packet: {error:?}"))?;
                    ensure!(
                        identity.final_fragment() == packet.header().marker,
                        "DATA marker mismatch"
                    );
                    Ok(Some(matches_payload(packet.payload())))
                });
            match result {
                Some(Ok(Ok(Some(matched)))) => {
                    ensure!(matched, "unexpected DATA payload");
                    return Ok(());
                }
                Some(Ok(Ok(None))) => continue,
                None => self.progress().await?,
                other => anyhow::bail!("unexpected DATA frame: {other:?}"),
            }
        }
    }

    async fn receive(
        &mut self,
        control: &mut ControlFrames,
        wanted: Kind,
        phase: Phase,
    ) -> Result<Frame> {
        loop {
            match control
                .read(
                    self.transport.connection(),
                    phase,
                    Instant::now().into_std(),
                )
                .map_err(|e| anyhow::anyhow!("reading {wanted:?}: {e:?}"))?
            {
                Read::Frame(frame) if frame.kind == wanted => return Ok(frame),
                Read::Frame(frame) if frame.kind == Kind::ServerState => {}
                Read::Pending if self.transport.connection().control_readable() => (),
                Read::Pending => self.progress().await?,
                _ => anyhow::bail!("unexpected control input waiting for {wanted:?}"),
            }
        }
    }
}

async fn issue(
    address: SocketAddr,
    token: &str,
    continuation: Option<(&str, &[u8])>,
) -> Result<pulsebeam_agent_core::placement::Placement> {
    let mut socket = TcpStream::connect(address).await?;
    let body = match continuation {
        Some((owner, successor)) => {
            serde_json::json!({"profile": "pulsebeam-rt-v1", "room": "stage", "owner": owner, "successor_receipt": URL_SAFE_NO_PAD.encode(successor)})
        }
        None => serde_json::json!({"profile": "pulsebeam-rt-v1", "room": "stage"}),
    };
    let body = serde_json::to_string(&body)?;
    let request = format!(
        "POST /api/v1/native/admissions HTTP/1.1\r\nHost: edge.example\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    socket.take(8_192).read_to_string(&mut response).await?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .context("admission HTTP response")?;
    ensure!(
        head.starts_with("HTTP/1.1 200"),
        "admission HTTP status: {}",
        head.lines().next().unwrap_or_default()
    );
    let result =
        pulsebeam_agent_core::placement::Placement::decode(&pulsebeam_agent_core::HttpResponse {
            status: 200,
            headers: vec![],
            body: body.as_bytes().to_vec(),
        })
        .map_err(|error| anyhow::anyhow!("invalid placement: {error:?}"))?;
    ensure!(result.host == "edge.example");
    Ok(result)
}

#[test]
#[allow(
    clippy::unwrap_used,
    clippy::disallowed_types,
    reason = "fixture owns one node, bounded I/O and immutable TLS providers"
)]
fn shared_quic_endpoint_redeems_renews_and_closes() {
    replay(DataV1Delivery::Unreliable);
}

#[test]
fn reliable_reports_exact_delivery() {
    replay(DataV1Delivery::Reliable);
}

#[test]
fn latest_delivers_on_the_negotiated_binding() {
    replay(DataV1Delivery::Latest);
}

#[test]
fn quic_data_record_dd_preserves_fragment_metadata() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    replay_scenario(host, Scenario::DataRecordDd);
}

#[test]
fn sctp_and_quic_exchange_unreliable_data() {
    replay_mixed(DataV1Delivery::Unreliable);
}

#[test]
fn sctp_and_quic_exchange_latest_data() {
    replay_mixed(DataV1Delivery::Latest);
}

#[test]
fn sctp_and_quic_exchange_reliable_data() {
    replay_mixed(DataV1Delivery::Reliable);
}

#[allow(
    clippy::expect_used,
    reason = "simulated mixed-carrier scenario must complete"
)]
fn replay_mixed(delivery: DataV1Delivery) {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new().build();
    sim.client(host, async move {
        witness(Scenario::Data {
            delivery,
            sctp_host: Some(host),
        })
        .await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .expect("mixed DATA replay");
}

fn replay(delivery: DataV1Delivery) {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    replay_scenario(
        host,
        Scenario::Data {
            delivery,
            sctp_host: None,
        },
    );
}

#[test]
fn sparse_readers_visit_only_four_live_bindings_per_transport() -> Result<()> {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new()
        // The native RTC bridge binds its own explicitly allocated high ports.
        .ephemeral_ports(32_768..=40_959)
        .simulation_duration(Duration::from_secs(10))
        .build();
    sim.client(host, async move {
        witness(Scenario::SparseReaders { host }).await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .map_err(|error| anyhow::anyhow!("sparse reader simulation: {error:#}"))
}

#[test]
fn quic_media_opus_uses_negotiated_rtp_binding_and_timing() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    replay_scenario(host, Scenario::Opus);
}

#[test]
#[allow(
    clippy::expect_used,
    reason = "failed-path fixture must recover within its virtual deadline"
)]
fn quic_mobility_replaces_failed_path_using_authenticated_placement() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    // The blackholed UDP path is declared lost at the negotiated 15s idle timeout.
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(25))
        .build();
    sim.client(host, async {
        witness(Scenario::FailedPath).await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .expect("authenticated QUIC replacement");
}

#[test]
#[ignore = "collected by the admission refinement gate"]
fn quic_install_witness() -> Result<()> {
    super::common::publish_install_witness(
        "quic",
        quic_mobility_replaces_failed_path_using_authenticated_placement,
    )
}

#[test]
fn quic_mobility_preserves_media_and_generation_on_local_socket_replacement() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    replay_scenario(host, Scenario::Mobility);
}

#[test]
#[allow(
    clippy::expect_used,
    reason = "mixed simulated Opus exchange must complete"
)]
fn quic_media_opus_exchanges_with_webrtc_encoded_endpoints() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new().build();
    sim.client(host, async move {
        witness(Scenario::MixedOpus {
            host,
            contention: false,
        })
        .await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .expect("mixed Opus replay");
}

#[test]
#[allow(
    clippy::expect_used,
    reason = "mixed traffic must complete in deterministic replay"
)]
fn quic_mixed_keeps_control_media_and_reliable_data_progressing() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new().build();
    sim.client(host, async move {
        witness(Scenario::MixedOpus {
            host,
            contention: true,
        })
        .await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .expect("mixed traffic replay");
}

#[test]
#[allow(
    clippy::expect_used,
    reason = "mixed simulated H.264 exchange must complete"
)]
fn quic_media_h264_exchanges_with_webrtc_encoded_endpoints() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new().build();
    sim.client(host, async move {
        witness(Scenario::MixedH264 {
            host,
            cross_shard: true,
        })
        .await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .expect("mixed H.264 replay");
}

#[allow(clippy::unwrap_used, reason = "simulated node fixture must complete")]
#[test]
fn quic_single_encoding_vp9_spatial_targets_reach_live_receivers() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    for target in [0, 2] {
        replay_scenario(host, Scenario::SpatialVp9 { target });
    }
}

#[test]
#[allow(clippy::expect_used, reason = "simulated VP9 receiver must complete")]
fn quic_spatial_vp9_native_receiver_switches_height_on_one_subscription() {
    prove_target_switches(dd_video::Graph::InterLayer);
}

#[test]
fn quic_independent_vp9_targets_decode_and_switch_on_one_subscription() {
    prove_target_switches(dd_video::Graph::Independent);
}

#[test]
fn quic_temporal_vp9_targets_change_native_decode_cadence() {
    prove_target_switches(dd_video::Graph::Temporal);
}

#[test]
fn quic_vp9_replaces_dependency_structure_on_one_binding() {
    prove_target_switches(dd_video::Graph::TemporalReplacement);
}

#[test]
fn quic_temporal_h264_targets_change_native_decode_cadence() {
    prove_target_switches(dd_video::Graph::H264Temporal);
}

#[test]
fn quic_temporal_vp8_targets_change_native_decode_cadence() {
    prove_target_switches(dd_video::Graph::Vp8Temporal);
}

#[test]
fn quic_temporal_av1_targets_change_native_decode_cadence() {
    prove_target_switches(dd_video::Graph::Av1Temporal);
}

#[test]
fn quic_spatial_av1_targets_decode_complete_pictures() {
    prove_target_switches(dd_video::Graph::Av1Spatial);
}

#[test]
fn quic_spatial_av1_targets_decode_complete_pictures_across_shards() {
    prove_cross_shard_target_switches(dd_video::Graph::Av1Spatial);
}

#[test]
fn quic_temporal_targets_change_native_decode_cadence_across_shards() {
    use dd_video::Graph;
    for graph in [
        Graph::H264Temporal,
        Graph::Vp8Temporal,
        Graph::Temporal,
        Graph::Av1Temporal,
    ] {
        prove_cross_shard_target_switches(graph);
    }
}

fn prove_cross_shard_target_switches(graph: dd_video::Graph) {
    let delivered = || pulsebeam::sim_metrics::routing_counter("fabric_quic_rtp_shard_enqueued");
    let before = delivered();
    run_video_witness(|host| Scenario::DdVideoTargets {
        host,
        graph,
        cross_shard: true,
    });
    assert!(
        delivered() > before,
        "{:?} RTP did not cross a shard boundary",
        graph.codec(),
    );
}

#[test]
fn quic_key_picture_av1_targets_decode_complete_pictures() {
    prove_target_switches(dd_video::Graph::Av1KeyPicture);
}

#[test]
fn quic_key_picture_vp9_targets_decode_complete_pictures() {
    prove_target_switches(dd_video::Graph::Vp9KeyPicture);
}

#[test]
fn quic_whole_vp9_preserves_encoded_units() {
    run_video_witness(|_| Scenario::WholeVp9);
}

#[test]
fn quic_whole_stock_av1_with_dd_decodes() {
    run_video_witness(|host| Scenario::StockAv1Whole { host });
}

fn prove_target_switches(graph: dd_video::Graph) {
    run_video_witness(|host| Scenario::DdVideoTargets {
        host,
        graph,
        cross_shard: false,
    });
}

const VIDEO_WITNESS_DURATION: Duration = Duration::from_secs(100);

fn run_video_witness(scenario: impl FnOnce(std::net::IpAddr) -> Scenario) {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new()
        .simulation_duration(VIDEO_WITNESS_DURATION)
        .build();
    let scenario = scenario(host);
    sim.client(host, async move {
        witness(scenario).await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(15))
        .expect("descriptor-aware video delivery");
}

#[test]
#[allow(clippy::expect_used, reason = "simulated VP9 receiver must adapt")]
fn quic_spatial_vp9_native_receiver_adapts_to_bandwidth_across_shards() {
    run_spatial_vp9_downlink(42, |receiver_ip| {
        super::native_state::spatial_vp9::Check::Bandwidth { receiver_ip }
    });
}

pub(super) fn run_spatial_vp9_downlink(
    budget_secs: u64,
    check: impl FnOnce(std::net::IpAddr) -> super::native_state::spatial_vp9::Check + 'static,
) {
    run_spatial_vp9_receivers(budget_secs, SpatialCompanion::None, |ip, _| check(ip));
}

#[test]
fn quic_spatial_vp9_native_receiver_protects_both_floors() {
    run_spatial_vp9_receivers(75, SpatialCompanion::Layered, |receiver_ip, other| {
        super::native_state::spatial_vp9::Check::Contention {
            receiver_ip,
            other: other.expect("second VP9 publication"),
        }
    });
}

#[test]
fn resizing_vp9_camera_preserves_full_size_h264_screen() {
    run_spatial_vp9_receivers(35, SpatialCompanion::Screen, |_, screen| {
        super::native_state::spatial_vp9::Check::ResizeWithScreen {
            screen: screen.expect("screen publication"),
        }
    });
}

#[derive(Clone, Copy)]
enum SpatialCompanion {
    None,
    Layered,
    Screen,
}

fn run_spatial_vp9_receivers(
    budget_secs: u64,
    companion: SpatialCompanion,
    check: impl FnOnce(std::net::IpAddr, Option<String>) -> super::native_state::spatial_vp9::Check
    + 'static,
) {
    use super::native_state::spatial_vp9::receive;
    use tokio::sync::oneshot;

    let seed = super::common::sim_seed();
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let server = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let viewer = pulsebeam_runtime::testing::test_host_ip("192.168.250.104");
    let (publish, publication) = oneshot::channel();
    let (begin, begun) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let budget = Duration::from_secs(budget_secs);
    let mut sim = turmoil::Builder::new()
        .simulation_duration(budget)
        .rng_seed(seed)
        .build();
    sim.client(server, async move {
        witness(Scenario::SpatialVp9Bandwidth(Box::new(
            SpatialVp9Bandwidth {
                server,
                companion,
                publish,
                begun,
                finished,
            },
        )))
        .await?;
        Ok(())
    });
    sim.client(viewer, async move {
        let host = super::common::native::NativeHost::bind(viewer)?;
        let (address, id, other) = publication.await.context("VP9 publisher stopped")?;
        receive(address, host, &id, check(viewer, other), || {
            begin
                .send(())
                .map_err(|()| anyhow::anyhow!("VP9 replay stopped"))
        })
        .await?;
        finish
            .send(())
            .map_err(|()| anyhow::anyhow!("VP9 replay stopped"))?;
        Ok(())
    });
    let cross_shard_packets =
        || pulsebeam::sim_metrics::routing_counter("fabric_rtp_shard_enqueued");
    let before = cross_shard_packets();
    super::common::run_sim_or_timeout(&mut sim, budget).expect("VP9 RTC bandwidth adaptation");
    assert!(
        cross_shard_packets() > before,
        "VP9 RTP did not cross a shard boundary"
    );
}

fn replay_scenario(host: std::net::IpAddr, scenario: Scenario) {
    // Keep the largest scenario's future out of the simulator's task wrappers.
    let replay = Box::pin(witness(scenario));
    pulsebeam_runtime::testing::run_local(host, async move {
        pulsebeam_runtime::time::timeout(Duration::from_secs(10), replay)
            .await
            .unwrap()
            .unwrap();
    });
}

#[test]
#[allow(clippy::expect_used, reason = "same-shard H.264 witness must complete")]
fn quic_media_h264_same_shard() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let mut sim = turmoil::Builder::new().build();
    sim.client(host, async move {
        witness(Scenario::MixedH264 {
            host,
            cross_shard: false,
        })
        .await?;
        Ok(())
    });
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .expect("same-shard H.264 replay");
}

fn quic_data_proposal(delivery: DataV1Delivery) -> Result<Vec<u8>> {
    use pulsebeam_proto::state as wire;
    let spec = wire::ResourceSpec {
        declaration: Some(wire::resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: "events".into(),
                kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                    delivery: (match delivery {
                        DataV1Delivery::Reliable => wire::DataDelivery::Ordered,
                        DataV1Delivery::Unreliable => wire::DataDelivery::Lossy,
                        DataV1Delivery::Latest => wire::DataDelivery::Latest,
                        DataV1Delivery::Unspecified => {
                            anyhow::bail!("DATA delivery mode is required")
                        }
                    }) as i32,
                    binding: Some(wire::TrackBinding {
                        transport: Some(wire::track_binding::Transport::QuicDataV1(
                            wire::QuicDataV1Parameters {
                                binding_id: 1,
                                version: 1,
                                incarnation: 1,
                                delivery: delivery as i32,
                                record_dd: false,
                            },
                        )),
                    }),
                    capture_clock: None,
                })),
            },
        )),
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
    };
    wire::codec::encode_quic_client(&wire::ClientStateBatch {
        records: vec![wire::ClientStateRecord {
            owned: 1,
            desired: Some(wire::DesiredState {
                revision: 1,
                value: Some(wire::desired_state::Value::Present(Box::new(spec))),
            }),
            execution: None,
        }],
        ..Default::default()
    })
    .map_err(|error| anyhow::anyhow!("DATA proposal: {error:?}"))
}

async fn prepare_subscription(
    client: &mut Client,
    control: &mut ControlFrames,
    delivery: DataV1Delivery,
    source: (&str, &str),
) -> Result<(u64, pulsebeam_proto::state::DataV1ReceiverOffer)> {
    use pulsebeam_proto::state::{
        self as wire, confirmed_state::Value, logical_subscription_state::Execution,
    };
    let send_state = |desired, execution| {
        wire::codec::encode_quic_client(&wire::ClientStateBatch {
            records: vec![wire::ClientStateRecord {
                owned: 1,
                desired,
                execution,
            }],
            ..Default::default()
        })
        .map_err(|error| anyhow::anyhow!("subscriber state: {error:?}"))
    };
    let spec = wire::ResourceSpec {
        declaration: Some(wire::resource_spec::Declaration::LogicalSubscription(
            wire::LogicalSubscriptionSpec {
                source: Some(wire::LogicalSourceAddress {
                    room: "stage".into(),
                    participant_id: source.0.into(),
                    kind: wire::TrackKind::Data as i32,
                    track_id: source.1.into(),
                }),
            },
        )),
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
    };
    let desired = wire::DesiredState {
        revision: 1,
        value: Some(wire::desired_state::Value::Present(Box::new(spec))),
    };
    client
        .send(
            control,
            Kind::ClientState,
            &send_state(Some(desired), None)?,
            Phase::Admitted,
        )
        .await?;
    let mut reported = None;
    let mut report_revision = 1;
    loop {
        let frame = client
            .receive(control, Kind::ServerState, Phase::Admitted)
            .await?;
        let batch = wire::codec::decode_quic_server(&frame.body)
            .map_err(|error| anyhow::anyhow!("subscriber response: {error:?}"))?;
        for record in batch.records {
            if !matches!(
                record.key.and_then(|key| key.key),
                Some(wire::resource_key::Key::Owned(1))
            ) {
                continue;
            }
            let Some(confirmed) = record.confirmed else {
                continue;
            };
            ensure!(
                confirmed.rejection.is_none(),
                "subscriber rejection: {:?}",
                confirmed.rejection
            );
            let Some(Value::LogicalSubscription(state)) = confirmed.value else {
                continue;
            };
            match state.execution {
                Some(Execution::Installed(binding)) => {
                    ensure!(
                        matches!(binding.transport, Some(wire::track_binding::Transport::QuicDataV1(parameters)) if parameters.binding_id == 2)
                    );
                    return Ok((1, state.data_v1.context("installed DATA offer")?));
                }
                Some(Execution::Failure(error)) => anyhow::bail!("subscriber execution: {error:?}"),
                None => {}
            }
            if state.data_v1.is_some() && reported != Some(state.source_revision) {
                report_revision += 1;
                let report = wire::ExecutionReport {
                    revision: report_revision,
                    outcome: Some(wire::execution_report::Outcome::LogicalReceiver(
                        wire::LogicalReceiverReport {
                            source_revision: state.source_revision,
                            outcome: Some(wire::logical_receiver_report::Outcome::Prepared(
                                wire::TrackBinding {
                                    transport: Some(wire::track_binding::Transport::QuicDataV1(
                                        wire::QuicDataV1Parameters {
                                            binding_id: 2,
                                            version: 1,
                                            incarnation: 1,
                                            delivery: delivery as i32,
                                            record_dd: false,
                                        },
                                    )),
                                },
                            )),
                        },
                    )),
                };
                client
                    .send(
                        control,
                        Kind::ClientState,
                        &send_state(None, Some(report))?,
                        Phase::Admitted,
                    )
                    .await?;
                reported = Some(state.source_revision);
            }
        }
    }
}

fn data_record(
    unit_seq: u64,
    index: u16,
    count: u16,
    unit_len: usize,
    payload: &[u8],
) -> Result<Vec<u8>> {
    use pulsebeam_proto::data_record::{Header, Record};
    let record = Record::new(
        Header {
            unit_seq,
            index,
            count,
            unit_len: u32::try_from(unit_len)?,
            capture: None,
        },
        payload,
        None,
    )
    .map_err(|error| anyhow::anyhow!("DATA record: {error:?}"))?;
    let mut bytes = vec![0; record.encoded_len()];
    record
        .write(&mut bytes)
        .map_err(|error| anyhow::anyhow!("DATA encoding: {error:?}"))?;
    Ok(bytes)
}

async fn drive_until<T>(
    client: &mut Client,
    receive: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    pulsebeam_runtime::select! {
        result = receive => result,
        stalled = async { loop { client.progress().await?; } } => {
            let result: Result<()> = stalled;
            result?;
            anyhow::bail!("peer stopped while driving QUIC traffic");
        },
    }
}

async fn receive_control_record<R: pulsebeam_proto::data_control::Record>(
    client: &mut Client,
    control: &mut ControlFrames,
    owned: u64,
    binding: R::Binding,
) -> Result<R> {
    use pulsebeam_proto::state::{codec, native_data_control::Endpoint};
    let frame = client
        .receive(control, Kind::DataControl, Phase::Admitted)
        .await?;
    let control = codec::decode_data_control_frame(&frame.body)
        .context("DATA control envelope")?
        .map_err(|error| anyhow::anyhow!("DATA control frame: {error:?}"))?;
    let Some(Endpoint::Subscriber(record) | Endpoint::Publisher(record)) = control.endpoint else {
        anyhow::bail!("DATA control endpoint");
    };
    ensure!(record.owned == owned);
    pulsebeam_proto::data_control::decode(binding, &record.record)
        .map_err(|error| anyhow::anyhow!("DATA control record: {error:?}"))
}

fn subscriber_control_frame(
    owned: u64,
    binding: pulsebeam_proto::data_control::SubscriberBinding,
    message: pulsebeam_proto::data_control::subscriber_control::Record,
) -> Result<Vec<u8>> {
    use pulsebeam_proto::{
        data_control::{self, SubscriberControl},
        state::{NativeDataControl, OwnedDataControl, codec, native_data_control::Endpoint},
    };
    let record = data_control::encode(
        binding,
        &SubscriberControl {
            record: Some(message),
        },
    )
    .map_err(|error| anyhow::anyhow!("subscriber control: {error:?}"))?;
    codec::encode_data_control(&NativeDataControl {
        endpoint: Some(Endpoint::Subscriber(OwnedDataControl { owned, record })),
    })
    .map_err(|error| anyhow::anyhow!("subscriber control envelope: {error:?}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Residence {
    id: usize,
    worker: usize,
    generation: u64,
}

struct ReliableOwners {
    execution: MigrationHandle,
    publisher: Residence,
    subscriber: Residence,
    target: usize,
    pinned: BTreeSet<(usize, usize, &'static str)>,
}

impl ReliableOwners {
    async fn residence(execution: &MigrationHandle, id: usize) -> Result<Residence> {
        pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(residence) = execution.with_snapshot(|snapshot| {
                    snapshot?.workers.iter().find_map(|worker| {
                        let service = worker.services.iter().find(|service| service.id == id)?;
                        assert!(
                            service
                                .service_type
                                .ends_with("::native_quic::owner::Owner"),
                            "native admission published a non-native resident: {service:?}"
                        );
                        Some(Residence {
                            id,
                            worker: worker.worker,
                            generation: service.generation,
                        })
                    })
                }) {
                    return residence;
                }
                pulsebeam_runtime::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("observe the exact native connection resident")
    }

    async fn observe(
        execution: MigrationHandle,
        publisher: ConnectionId,
        subscriber: ConnectionId,
    ) -> Result<Self> {
        let publisher = Self::residence(
            &execution,
            admitted_resident(publisher).context("publisher admission resident")?,
        )
        .await?;
        let subscriber = Self::residence(
            &execution,
            admitted_resident(subscriber).context("subscriber admission resident")?,
        )
        .await?;
        ensure!(publisher.id != subscriber.id);
        let (target, pinned) = execution
            .with_snapshot(|snapshot| {
                let snapshot = snapshot?;
                let destination = snapshot
                    .workers
                    .iter()
                    .find(|worker| worker.worker != publisher.worker)?;
                Some((
                    destination.worker,
                    snapshot.pinned_service_types().collect::<BTreeSet<_>>(),
                ))
            })
            .context("native move destination and pinned services")?;
        ensure!(
            pinned
                .iter()
                .any(|(_, _, kind)| kind.starts_with("pulsebeam_runtime::rt::udp_pump::UdpPump<"))
                && pinned.iter().any(|(_, _, kind)| kind
                    .ends_with("::native_quic::bootstrap::service::SocketService"))
                && pinned
                    .iter()
                    .any(|(_, _, kind)| kind.ends_with("::MediaIngress")),
            "native clients did not use the expected independent pinned services: {pinned:?}"
        );
        ensure!(
            pinned
                .iter()
                .all(|(_, _, kind)| !kind.ends_with("::ShardWorker")),
            "native clients started a separate shard scheduler: {pinned:?}"
        );
        tracing::info!(
            ?pinned,
            ?publisher,
            ?subscriber,
            "observed native execution composition"
        );
        Ok(Self {
            execution,
            publisher,
            subscriber,
            target,
            pinned,
        })
    }

    async fn relocate(&self) -> Result<()> {
        let rejected = self
            .execution
            .fail_simulated_attach(self.publisher.id, self.target)
            .await
            .context("reject native publisher attach with reliable repair outstanding")?;
        ensure!(Self::residence(&self.execution, self.publisher.id).await? == self.publisher);
        self.verify_fixed().await?;
        self.execution
            .retry_simulated_attach(rejected)
            .await
            .context("retry native publisher move with the prior acknowledgement replayed")?;
        self.verify_relocated().await
    }

    async fn verify_relocated(&self) -> Result<()> {
        let moved = Self::residence(&self.execution, self.publisher.id).await?;
        ensure!(moved.worker == self.target && moved.generation == self.publisher.generation + 1);
        self.verify_fixed().await
    }

    async fn verify_fixed(&self) -> Result<()> {
        ensure!(Self::residence(&self.execution, self.subscriber.id).await? == self.subscriber);
        ensure!(
            self.execution.with_snapshot(|snapshot| {
                snapshot.is_some_and(|snapshot| {
                    snapshot.pinned_service_types().collect::<BTreeSet<_>>() == self.pinned
                })
            }),
            "pinned services changed residence during native movement"
        );
        Ok(())
    }
}

async fn confirm_reliable_delivery(
    subscriber: &mut Client,
    subscriber_control: &mut ControlFrames,
    publisher: &mut Client,
    publisher_control: &mut ControlFrames,
    installed: (u64, pulsebeam_proto::state::DataV1ReceiverOffer),
    missing_fragment: &[u8],
    owners: &ReliableOwners,
) -> Result<()> {
    use pulsebeam_proto::data_control::{
        ControlOutcome, ExpectationOutcome, PublisherBinding, PublisherObservation, RepairDemand,
        RepairStatus, SubscriberBinding, SubscriberObservation, publisher_observation,
        subscriber_control, subscriber_observation,
    };
    let (subscriber_owned, offer) = installed;
    let source = NonZeroU64::new(offer.source).context("offered source")?;
    let branch = NonZeroU64::new(offer.branch).context("offered branch")?;
    let binding = SubscriberBinding { source, branch };
    let subscriber_frame = |message| subscriber_control_frame(subscriber_owned, binding, message);
    let observation: SubscriberObservation =
        receive_control_record(subscriber, subscriber_control, subscriber_owned, binding).await?;
    let Some(subscriber_observation::Record::Expectation(expectation)) = observation.record else {
        anyhow::bail!("expected subscriber expectation")
    };
    ensure!(
        expectation.fragment_count == 2
            && expectation
                .unit
                .as_ref()
                .and_then(|unit| unit.source.as_ref())
                .and_then(|unit| unit.unit_seq)
                == Some(1)
    );
    let bytes = subscriber_frame(subscriber_control::Record::ExpectationOutcome(
        ExpectationOutcome {
            expectation: Some(expectation),
            outcome: ControlOutcome::Confirmed as i32,
        },
    ))?;
    subscriber
        .send(
            subscriber_control,
            Kind::DataControl,
            &bytes,
            Phase::Admitted,
        )
        .await?;
    let request = RepairDemand {
        unit: expectation.unit,
        fragment_index: Some(1),
        request_id: 9,
    };
    let bytes = subscriber_frame(subscriber_control::Record::RequestRepair(request))?;
    subscriber
        .send(
            subscriber_control,
            Kind::DataControl,
            &bytes,
            Phase::Admitted,
        )
        .await?;

    let publisher_binding = PublisherBinding { source };
    let admission: PublisherObservation =
        receive_control_record(publisher, publisher_control, 1, publisher_binding).await?;
    ensure!(
        matches!(admission.record, Some(publisher_observation::Record::Admission(unit)) if unit.unit_seq == Some(1))
    );
    let demand: PublisherObservation = drive_until(
        subscriber,
        receive_control_record(publisher, publisher_control, 1, publisher_binding),
    )
    .await?;
    let Some(publisher_observation::Record::RequestOriginal(original)) = demand.record else {
        anyhow::bail!(
            "unexpected publisher control while awaiting repair: {:?}",
            demand.record
        );
    };
    ensure!(
        original.unit == expectation.unit.and_then(|unit| unit.source)
            && original.fragment_index == Some(1)
    );
    let cid = publisher
        .transport
        .connection()
        .destination_id()
        .as_ref()
        .to_vec();
    owners.relocate().await?;
    ensure!(publisher.transport.connection().destination_id().as_ref() == cid);
    publisher
        .send_data(std::num::NonZeroU16::MIN, missing_fragment)
        .await?;
    subscriber.receive_data(2, missing_fragment).await?;
    let repair: SubscriberObservation =
        receive_control_record(subscriber, subscriber_control, subscriber_owned, binding).await?;
    ensure!(
        matches!(repair.record, Some(subscriber_observation::Record::Repair(repair))
        if repair.demand == Some(request) && repair.status == RepairStatus::HandedOff as i32)
    );

    let bytes = subscriber_frame(subscriber_control::Record::AssemblyReceipt(expectation))?;
    subscriber
        .send(
            subscriber_control,
            Kind::DataControl,
            &bytes,
            Phase::Admitted,
        )
        .await?;
    let ack: SubscriberObservation =
        receive_control_record(subscriber, subscriber_control, subscriber_owned, binding).await?;
    ensure!(ack.record == Some(subscriber_observation::Record::ReceiptAck(expectation)));
    // The move can span several original-request retries. Earlier records
    // on the publisher stream are independent of the subscriber's receipt ACK.
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            let delivery: PublisherObservation =
                receive_control_record(publisher, publisher_control, 1, publisher_binding).await?;
            match delivery.record {
                Some(publisher_observation::Record::RequestOriginal(retry))
                    if retry == original => {}
                Some(publisher_observation::Record::Delivery(result))
                    if result.expectation == Some(expectation)
                        && result.outcome == ControlOutcome::Confirmed as i32 =>
                {
                    return Ok(());
                }
                other => {
                    anyhow::bail!("unexpected publisher delivery for {expectation:?}: {other:?}")
                }
            }
        }
    })
    .await
    .context("publisher did not receive exact confirmed delivery after move")??;
    ensure!(publisher.transport.connection().destination_id().as_ref() == cid);
    owners.verify_relocated().await
}

async fn open_subscriber(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    credential: &str,
    delivery: DataV1Delivery,
) -> Result<(
    Client,
    ControlFrames,
    (u64, pulsebeam_proto::state::DataV1ReceiverOffer),
    ConnectionId,
)> {
    let placement = issue(address, credential, None).await?;
    let mut client = Client::new(edge, roots, &placement).await?;
    let owner = placement.owner;
    let (accepted, mut control) = client
        .admit(Admit {
            fabric: LEGACY_FABRIC_OFFER,
            attempt: NonZeroU64::MIN,
            room: Some("stage"),
            owner: &owner,
            token: credential,
            successor: None,
        })
        .await?;
    let offer =
        prepare_subscription(&mut client, &mut control, delivery, ("alice", "events")).await?;
    Ok((
        client,
        control,
        offer,
        ConnectionId::from_bytes(accepted.connection),
    ))
}

async fn reject_reliable_expectation(
    subscriber: &mut Client,
    subscriber_control: &mut ControlFrames,
    publisher: &mut Client,
    publisher_control: &mut ControlFrames,
    installed: (u64, pulsebeam_proto::state::DataV1ReceiverOffer),
) -> Result<()> {
    use pulsebeam_proto::data_control::{
        ControlOutcome, ExpectationOutcome, PublisherBinding, PublisherObservation,
        SubscriberBinding, SubscriberObservation, publisher_observation, subscriber_control,
        subscriber_observation,
    };
    let (owned, offer) = installed;
    let source = NonZeroU64::new(offer.source).context("offered source")?;
    let branch = NonZeroU64::new(offer.branch).context("offered branch")?;
    let binding = SubscriberBinding { source, branch };
    let observation: SubscriberObservation =
        receive_control_record(subscriber, subscriber_control, owned, binding).await?;
    let Some(subscriber_observation::Record::Expectation(expectation)) = observation.record else {
        anyhow::bail!("expected independent subscriber expectation")
    };
    ensure!(
        expectation.fragment_count == 2
            && expectation
                .unit
                .and_then(|unit| unit.source)
                .and_then(|unit| unit.unit_seq)
                == Some(1)
    );
    let bytes = subscriber_control_frame(
        owned,
        binding,
        subscriber_control::Record::ExpectationOutcome(ExpectationOutcome {
            expectation: Some(expectation),
            outcome: ControlOutcome::Failed as i32,
        }),
    )?;
    subscriber
        .send(
            subscriber_control,
            Kind::DataControl,
            &bytes,
            Phase::Admitted,
        )
        .await?;
    let report: PublisherObservation = drive_until(
        subscriber,
        receive_control_record(publisher, publisher_control, 1, PublisherBinding { source }),
    )
    .await?;
    ensure!(
        matches!(report.record, Some(publisher_observation::Record::Delivery(outcome)) if outcome.expectation == Some(expectation) && outcome.outcome == ControlOutcome::Failed as i32),
        "unexpected independent delivery report: {:?}",
        report.record
    );
    Ok(())
}

async fn sim_placement(
    request: pulsebeam_agent_core::HttpRequest,
) -> Option<pulsebeam_agent_core::HttpResponse> {
    use super::common::client::create_http_client;
    use pulsebeam_agent_core::{HttpMethod, HttpResponse};
    if request.method != HttpMethod::Post {
        return None;
    }
    let origin = request.uri.strip_prefix("https://")?;
    let mut builder = http::Request::post(format!("http://{origin}"));
    for header in request.headers {
        builder = builder.header(header.name, header.value);
    }
    let response = create_http_client()
        .execute(builder.body(request.body).ok()?)
        .await
        .ok()?;
    let (parts, body) = response.into_parts();
    Some(HttpResponse {
        status: parts.status.as_u16(),
        headers: Vec::new(),
        body,
    })
}

fn sim_quic_agent(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    token: &str,
) -> Result<pulsebeam_agent_quic::executor::host::Agent> {
    sim_quic_agent_with_placement(address, edge.ip(), edge, roots, token, sim_placement)
}

fn sim_quic_agent_with_placement<F, Fut>(
    address: SocketAddr,
    local: std::net::IpAddr,
    edge: SocketAddr,
    roots: ClientTls,
    token: &str,
    placement: F,
) -> Result<pulsebeam_agent_quic::executor::host::Agent>
where
    F: Fn(pulsebeam_agent_core::HttpRequest) -> Fut + 'static,
    Fut: std::future::Future<Output = Option<pulsebeam_agent_core::HttpResponse>> + 'static,
{
    use pulsebeam_agent_core::AgentConfig;
    use pulsebeam_agent_quic::executor::host::Agent;
    Ok(Agent::new(
        AgentConfig {
            endpoint: format!("https://{address}"),
            token: token.into(),
            retry: Default::default(),
            log_level: Default::default(),
        },
        local,
        roots,
    )
    .map_err(|error| anyhow::anyhow!("QUIC Agent startup: {error:?}"))?
    .with_sim_services("edge.example".into(), edge.ip(), placement))
}

async fn data_record_dd_exchange(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    publisher_token: &str,
    subscriber_token: &str,
) -> Result<()> {
    use pulsebeam_agent_core::{
        AgentCommand, DataEvent, ResourceCommand, ResourceResult, TopicMode, TrackSelector,
        TrackSpec, data_v1::DataFragmentDescriptor, ffi::DataSendOptions,
    };
    use pulsebeam_proto::data_record::{FRAGMENT_BYTES, MAX_DESCRIPTOR_BYTES};

    let mut publisher = sim_quic_agent(address, edge, roots.clone(), publisher_token)?;
    let mut subscriber = sim_quic_agent(address, edge, roots, subscriber_token)?;
    let spec = TrackSpec::Data {
        track_id: "records".into(),
        delivery: TopicMode::Ordered,
    };
    publisher.resource(ResourceCommand::DeclareDataPublication {
        spec: spec.clone(),
        capture_clock: None,
        record_dd: true,
    })?;
    let ResourceResult::Owned { owner } = subscriber.resource(ResourceCommand::ReceiveData {
        spec: spec.clone(),
        source: TrackSelector {
            room: "stage".into(),
            participant_id: "alice".into(),
            track_id: "records".into(),
        },
    })?
    else {
        anyhow::bail!("subscriber ownership")
    };
    publisher.command(AgentCommand::Join("stage".into()))?;
    subscriber.command(AgentCommand::Join("stage".into()))?;
    let payload = vec![0x6b; 8 * FRAGMENT_BYTES + 1];
    let descriptors = vec![
        DataFragmentDescriptor {
            fragment_index: 0,
            bytes: vec![0x44; MAX_DESCRIPTOR_BYTES],
        },
        DataFragmentDescriptor {
            fragment_index: 8,
            bytes: vec![0xc0, 0, 1],
        },
    ];
    let mut submitted = false;
    loop {
        if !submitted
            && publisher
                .snapshot()
                .topics
                .publishers
                .iter()
                .any(|status| status.channel.is_some())
            && subscriber
                .snapshot()
                .topics
                .subscribers
                .iter()
                .any(|status| status.channel.is_some())
        {
            publisher.send_data_with_options(
                spec.clone(),
                payload.clone(),
                DataSendOptions {
                    captured_at: None,
                    fragment_descriptors: Some(descriptors.clone()),
                },
            )?;
            submitted = true;
        }
        if let ResourceResult::Event { event: Some(event) } =
            subscriber.resource(ResourceCommand::ReadData { owner })?
        {
            let DataEvent::Message {
                participant_id,
                data,
                fragment_descriptors,
                ..
            } = event
            else {
                anyhow::bail!("expected an assembled DATA_V1 message: {event:?}");
            };
            ensure!(submitted && participant_id == "alice" && data == payload);
            ensure!(fragment_descriptors.as_deref() == Some(descriptors.as_slice()));
            ensure!(matches!(
                subscriber.resource(ResourceCommand::ReadData { owner })?,
                ResourceResult::Event { event: None }
            ));
            return Ok(());
        }
        pulsebeam_runtime::select! {
            next = publisher.turn() => { next.map_err(|error| anyhow::anyhow!("DATA_V1 publisher: {error:?}"))?; },
            next = subscriber.turn() => { next.map_err(|error| anyhow::anyhow!("DATA_V1 subscriber: {error:?}"))?; },
        }
    }
}

async fn mixed_exchange(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    sctp_host: std::net::IpAddr,
    sctp_token: &str,
    quic_token: &str,
    delivery: DataV1Delivery,
) -> Result<()> {
    use super::common::{client::create_http_client, native::NativeHost};
    use pulsebeam_agent_core::{
        AgentCommand, AgentConfig, DataEvent, Notification, ResourceCommand, ResourceResult,
        TopicMode, TrackSelector, TrackSpec, ffi as wire,
    };
    use pulsebeam_agent_native::{Agent as RuntimeAgent, Config, Host, ffi::Agent};
    let (mode, native_mode) = match delivery {
        DataV1Delivery::Unreliable => (TopicMode::Lossy, wire::DataDelivery::Unreliable),
        DataV1Delivery::Latest => (TopicMode::Latest, wire::DataDelivery::Latest),
        DataV1Delivery::Reliable => (TopicMode::Ordered, wire::DataDelivery::Reliable),
        DataV1Delivery::Unspecified => anyhow::bail!("mixed DATA mode is required"),
    };
    let host = NativeHost::bind(sctp_host)?;
    let (runtime, actor) = RuntimeAgent::managed_with_services(
        Config::new(AgentConfig {
            endpoint: format!("http://{address}"),
            token: sctp_token.to_owned(),
            retry: Default::default(),
            log_level: Default::default(),
        }),
        Host::new(create_http_client()),
        move || host.runtime(),
    )?;
    tokio::task::spawn_local(actor);
    let sctp = Agent::from_runtime(runtime);
    let receiver = sctp
        .room("stage".into())?
        .participant("alice".into())?
        .data("events".into())?
        .subscribe()?;
    let sender = sctp
        .data("return".into())?
        .publish(Some(wire::DataPublishOptions {
            delivery: Some(native_mode),
            ..Default::default()
        }))?;
    sctp.join("stage".into())?;

    let mut quic = sim_quic_agent(address, edge, roots, quic_token)?;
    let outgoing = TrackSpec::Data {
        track_id: "events".into(),
        delivery: mode,
    };
    quic.resource(ResourceCommand::DeclareDataPublication {
        spec: outgoing.clone(),
        capture_clock: None,
        record_dd: false,
    })?;
    let ResourceResult::Owned { owner } = quic.resource(ResourceCommand::ReceiveData {
        spec: TrackSpec::Data {
            track_id: "return".into(),
            delivery: mode,
        },
        source: TrackSelector {
            room: "stage".into(),
            participant_id: "sctp-peer".into(),
            track_id: "return".into(),
        },
    })?
    else {
        anyhow::bail!("QUIC subscriber ownership")
    };
    quic.command(AgentCommand::Join("stage".into()))?;
    let publication = loop {
        let snapshot = quic.snapshot();
        ensure!(
            snapshot.terminal_failure.is_none(),
            "QUIC Agent failed: {:?}",
            snapshot.terminal_failure
        );
        if snapshot
            .topics
            .subscribers
            .iter()
            .any(|status| status.channel.is_some())
            && let Some(publication) = snapshot
                .topics
                .publishers
                .iter()
                .find_map(|status| status.publication_id.clone())
        {
            break publication;
        }
        quic.turn()
            .await
            .map_err(|error| anyhow::anyhow!("QUIC Agent readiness: {error:?}"))?;
    };
    let updates = receiver.updates()?;
    loop {
        let observed = updates
            .next()
            .await?
            .context("SCTP subscription observations")?;
        ensure!(
            observed.terminal_error.is_none(),
            "SCTP receiver failed: {observed:?}"
        );
        if observed.execution == wire::PublicationExecution::Installed {
            ensure!(observed.source_track_id.as_deref() == Some(publication.as_str()));
            break;
        }
    }

    if delivery == DataV1Delivery::Reliable {
        use pulsebeam::sim_metrics::{ShardDataFault, arm_shard_data_trace, routing_counter};
        while routing_counter("fabric_shard_data_ready") < 2 {
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC Agent shard readiness: {error:?}"))?;
        }
        arm_shard_data_trace(ShardDataFault::FirstLiveOffer);
    }
    if delivery == DataV1Delivery::Unreliable {
        use pulsebeam::sim_metrics::{ShardDataFault, arm_shard_data_trace};
        arm_shard_data_trace(ShardDataFault::FirstLiveOffer);
        quic.send_data(outgoing.clone(), b"omitted Unreliable unit".to_vec())?;
        let rejected = quic.send_data(outgoing.clone(), b"not admitted".to_vec());
        ensure!(
            matches!(
                rejected,
                Err(pulsebeam_agent_core::AgentError::InvalidTopic(
                    pulsebeam_agent_core::TopicError::SendQueueFull(ref track)
                )) if track == "events"
            ),
            "second send must observe backpressure before the first is admitted: {rejected:?}"
        );
    }
    let data = b"QUIC to SCTP";
    loop {
        match quic.send_data(outgoing.clone(), data.to_vec()) {
            Err(pulsebeam_agent_core::AgentError::InvalidTopic(
                pulsebeam_agent_core::TopicError::SendQueueFull(_),
            )) if delivery == DataV1Delivery::Unreliable => {
                quic.turn()
                    .await
                    .map_err(|error| anyhow::anyhow!("QUIC Agent send readiness: {error:?}"))?;
            }
            result => {
                result?;
                break;
            }
        }
    }
    let received = pulsebeam_runtime::select! {
        received = receiver.next() => received?,
        error = async { loop { if let Err(error) = quic.turn().await { break error; } } } => {
            anyhow::bail!("QUIC Agent drive: {error:?}");
        },
    };
    let Some(DataEvent::Message {
        publication_id,
        participant_id,
        data: quic_to_sctp,
        ..
    }) = received
    else {
        anyhow::bail!("expected SCTP recipient message");
    };
    ensure!(publication_id == publication && participant_id == "alice" && quic_to_sctp == data);

    let mut publisher_loss = None;
    if delivery == DataV1Delivery::Reliable {
        use pulsebeam::sim_metrics::{ShardDataFault, arm_shard_data_trace, take_shard_data_trace};
        let trace = take_shard_data_trace().context("QUIC publisher repair trace")?;
        let dropped = trace
            .dropped
            .context("QUIC publisher fragment must be dropped")?;
        ensure!(
            trace.repaired.contains(&dropped),
            "QUIC publisher must repair the dropped fragment: {trace:?}"
        );
        publisher_loss = Some((dropped.unit_seq, true));
        arm_shard_data_trace(ShardDataFault::FirstLiveOffer);
    } else if delivery == DataV1Delivery::Unreliable {
        let trace = pulsebeam::sim_metrics::take_shard_data_trace()
            .context("cross-shard Unreliable loss trace")?;
        ensure!(
            matches!(trace.live.as_slice(), [first, next]
                if trace.dropped == Some(*first) && first.unit_seq < next.unit_seq)
                && trace.repaired.is_empty(),
            "Unreliable must deliver past the gap without repair: {trace:?}"
        );
        publisher_loss = trace.dropped.map(|fragment| (fragment.unit_seq, false));
    }
    let data = b"SCTP to QUIC";
    sender.send(data.to_vec(), None).await?;
    let sctp_to_quic = loop {
        if let ResourceResult::Event { event: Some(event) } =
            quic.resource(ResourceCommand::ReadData { owner })?
        {
            let DataEvent::Message {
                participant_id,
                data: message,
                ..
            } = event
            else {
                anyhow::bail!("expected QUIC recipient message");
            };
            ensure!(participant_id == "sctp-peer" && message == data);
            break message;
        }
        quic.turn()
            .await
            .map_err(|error| anyhow::anyhow!("QUIC Agent receive: {error:?}"))?;
    };
    let mut subscriber_loss = None;
    if delivery == DataV1Delivery::Reliable {
        let trace = pulsebeam::sim_metrics::take_shard_data_trace()
            .context("QUIC receiver repair trace")?;
        let dropped = trace
            .dropped
            .context("QUIC receiver fragment must be dropped")?;
        ensure!(
            trace.repaired.contains(&dropped),
            "QUIC receiver must repair the dropped fragment: {trace:?}"
        );
        subscriber_loss = Some((dropped.unit_seq, true));
        'delivery: loop {
            while let Some(notification) = quic.next_notification() {
                if let Notification::ReliableData {
                    track_id,
                    event: wire::ReliablePublishEvent::Delivery { outcome, .. },
                    ..
                } = notification
                {
                    ensure!(
                        track_id == "events" && outcome == wire::ReliableDelivery::Confirmed,
                        "unexpected QUIC delivery outcome: {outcome:?}"
                    );
                    break 'delivery;
                }
            }
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC Agent receipt: {error:?}"))?;
        }
    }
    sctp.close().await?;
    if std::env::var_os("PULSEBEAM_AUTHOR_DATA_V1").is_some() {
        let sample = serde_json::json!({
            "delivery": format!("{delivery:?}"),
            "quic_to_sctp": quic_to_sctp,
            "sctp_to_quic": sctp_to_quic,
            "publisher_loss": publisher_loss.map(|(unit_seq, repaired)| serde_json::json!({
                "unit_seq": unit_seq, "repaired": repaired,
            })),
            "subscriber_loss": subscriber_loss.map(|(unit_seq, repaired)| serde_json::json!({
                "unit_seq": unit_seq, "repaired": repaired,
            })),
        });
        eprintln!("[simulation-generated] data-v1 {sample}");
    }
    Ok(())
}

async fn failed_path_exchange(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    token: &str,
) -> Result<()> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind, PublicationIntent};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };
    use turmoil::net::UdpSocket;

    let proxy = Rc::new(UdpSocket::bind(SocketAddr::new(edge.ip(), 0)).await?);
    let proxy_port = proxy.local_addr()?.port();
    let mtu = Rc::new(Cell::new(usize::from(transport::UDP_PAYLOAD_BYTES)));
    let held = Rc::new(RefCell::new(None));
    let (relay, path_mtu, delayed) = (proxy.clone(), mtu.clone(), held.clone());
    let proxy_task = tokio::task::spawn_local(async move {
        let mut peer = None;
        let mut bytes = [0; 2048];
        loop {
            let (len, source) = relay.recv_from(&mut bytes).await?;
            let payload = bytes.get(..len).context("QUIC proxy packet size")?;
            if len > path_mtu.get() {
                if source != edge && len > 1_000 && delayed.borrow().is_none() {
                    delayed.replace(Some(payload.to_vec()));
                }
                continue;
            }
            if source == edge {
                if let Some(peer) = peer {
                    relay.send_to(payload, peer).await?;
                }
            } else {
                peer = Some(source);
                relay.send_to(payload, edge).await?;
            }
        }
        #[allow(
            unreachable_code,
            reason = "transport proxy ends when the fixture aborts it"
        )]
        anyhow::Ok(())
    });
    let continuations = Rc::new(Cell::new(0_u32));
    let seen = continuations.clone();
    let mut agent =
        sim_quic_agent_with_placement(address, edge.ip(), edge, roots, token, move |request| {
            let seen = seen.clone();
            async move {
                let inputs: serde_json::Value = serde_json::from_slice(&request.body).ok()?;
                let mut response = sim_placement(request).await?;
                if response.status != 200 {
                    return Some(response);
                }
                let mut placement: serde_json::Value =
                    serde_json::from_slice(&response.body).ok()?;
                if let Some(owner) = inputs.get("owner").and_then(serde_json::Value::as_str) {
                    if inputs
                        .get("successor_receipt")
                        .and_then(serde_json::Value::as_str)
                        .is_none()
                        || placement.get("owner").and_then(serde_json::Value::as_str) != Some(owner)
                    {
                        return None;
                    }
                    seen.set(seen.get().saturating_add(1));
                } else {
                    *placement.get_mut("authority")?.get_mut("port")? = proxy_port.into();
                    response.body = serde_json::to_vec(&placement).ok()?;
                }
                Some(response)
            }
        })?;
    agent.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        publications: vec![PublicationIntent {
            slot: "voice".into(),
            track_id: "voice".into(),
            kind: MediaKind::Audio,
            active: true,
        }],
        ..Default::default()
    }))?;
    agent.command(AgentCommand::Join("stage".into()))?;
    let (initial_generation, initial_publication) = loop {
        ensure!(
            agent.snapshot().terminal_failure.is_none(),
            "initial QUIC path: {:?}",
            agent.snapshot().terminal_failure
        );
        if let Some(publication) = agent.opus_publication_id("voice") {
            break (
                agent
                    .snapshot()
                    .generation
                    .context("initial QUIC generation")?,
                publication.to_owned(),
            );
        }
        agent
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("first QUIC path: {error:?}"))?;
    };
    // A smaller old path holds one in-flight packet. Then it loses reachability entirely.
    mtu.set(1_000);
    let old_payload = [0xf8; 1024];
    loop {
        use pulsebeam_agent_quic::executor::host::OpusSendError;
        match agent.send_opus("voice", 960, false, &old_payload) {
            Ok(()) => break,
            Err(OpusSendError::Datagram(
                DatagramAdmission::Full | DatagramAdmission::ControlTurn,
            )) => {}
            Err(error) => anyhow::bail!("old-path payload admission: {error:?}"),
        }
        agent
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("old-path control turn: {error:?}"))?;
    }
    let wait_held = async {
        while held.borrow().is_none() {
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    };
    pulsebeam_runtime::select! {
        result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), wait_held) => result.context("no packet held by reduced old path MTU")?,
        error = async { loop { if let Err(error) = agent.turn().await { break error; } } } => anyhow::bail!("old-path drive: {error:?}"),
    }
    mtu.set(0);
    let recovery_start = Instant::now();
    let replacement = loop {
        ensure!(
            agent.snapshot().terminal_failure.is_none(),
            "replacement QUIC path: {:?}",
            agent.snapshot().terminal_failure
        );
        if agent.snapshot().generation != Some(initial_generation)
            && let Some(publication) = agent.opus_publication_id("voice")
        {
            ensure!(
                publication != initial_publication,
                "replacement reused retired media lifetime"
            );
            ensure!(
                continuations.get() == 1,
                "replacement did not use one accepted continuation"
            );
            break publication.to_owned();
        }
        agent
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("replacement QUIC path: {error:?}"))?;
    };
    let recovery_us = recovery_start.elapsed().as_micros();
    let stale = held.take().context("held old-path packet")?;
    proxy.send_to(&stale, edge).await?;
    // Allow the shard to process the old packet while the replacement remains live.
    pulsebeam_runtime::time::sleep(Duration::from_millis(20)).await;
    ensure!(agent.opus_publication_id("voice") == Some(replacement.as_str()));
    qualification_sample(
        serde_json::json!({"case": "recovery", "recovery_us": recovery_us, "reconnects": continuations.get(), "old_packet_released": true}),
    );
    proxy_task.abort();
    let _ = proxy_task.await;
    Ok(())
}

async fn prepare_agent_opus_publisher(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    publisher_token: &str,
) -> Result<(pulsebeam_agent_quic::executor::host::Agent, String)> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind, PublicationIntent};
    use pulsebeam_agent_quic::executor::host::OpusSendError;
    let mut publisher = sim_quic_agent(address, edge, roots, publisher_token)?;
    publisher.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        publications: vec![PublicationIntent {
            slot: "voice".into(),
            track_id: "voice".into(),
            kind: MediaKind::Audio,
            active: true,
        }],
        ..Default::default()
    }))?;
    publisher.command(AgentCommand::Join("stage".into()))?;
    ensure!(
        publisher.send_opus("voice", 960, false, &[0xf8, 0xff, 0xfe])
            == Err(OpusSendError::NotReady)
    );
    let publication_id = loop {
        let snapshot = publisher.snapshot();
        ensure!(
            snapshot.terminal_failure.is_none(),
            "Opus Agent failed: {:?}",
            snapshot.terminal_failure
        );
        if let Some(publication) = publisher.opus_publication_id("voice") {
            break publication.to_owned();
        }
        publisher
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("Opus Agent readiness: {error:?}"))?;
    };
    Ok((publisher, publication_id))
}

async fn opus_exchange(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    publisher_token: &str,
    receiver_token: &str,
    rebind: bool,
) -> Result<()> {
    use pulsebeam_agent_core::{AgentCommand, AudioSubscription, DesiredState, MediaKind};
    use pulsebeam_agent_quic::{
        executor::rtp::{Receive, SendPacket, SendPacketError},
        fabric::{Extension, ExtensionKind, WireError},
        media::{Opus, PacketBudget},
        records::RtcpSenderReport,
    };
    let (mut publisher, publication_id) =
        prepare_agent_opus_publisher(address, edge, roots.clone(), publisher_token).await?;
    let mut receiver = sim_quic_agent(address, edge, roots, receiver_token)?.with_raw_rtp();
    receiver.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        rtp_sources: vec![stage_rtp_source(&publication_id, "audio/opus")],
        audio: AudioSubscription {
            pinned: vec![publication_id.clone()],
            ..Default::default()
        },
        ..Default::default()
    }))?;
    receiver.command(AgentCommand::Join("stage".into()))?;
    while !receiver.opus_receiver_ready(&publication_id) {
        ensure!(
            receiver.snapshot().terminal_failure.is_none(),
            "Opus receiver failed: {:?}",
            receiver.snapshot().terminal_failure
        );
        receiver
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("Opus receiver readiness: {error:?}"))?;
    }
    let source = publisher
        .rtp_publication(MediaKind::Audio, "voice")
        .context("ready RTP publication")?;
    ensure!(source.publication_id() == publication_id && source.ssrc() != 0);
    ensure!(matches!(
        publisher.send_rtp(
            &source,
            SendPacket {
                sequence: 0,
                timestamp: 0,
                marker: false,
                extensions: &[],
                payload: &vec![1; MAX_PACKET_BYTES],
            }
        ),
        Err(SendPacketError::Invalid(WireError::Oversize))
    ));
    let generation = publisher
        .snapshot()
        .generation
        .context("admitted QUIC generation")?;
    let mut first = None;
    let packetizer = Opus::new(PacketBudget::new(1280, 12).context("Opus RTP budget")?);
    let sliced = [0xf8; transport::framing::WHOLE_CAPACITY - BASE_BYTES + 1];
    for (offset, marker, payload) in [
        (0_u16, true, &[0xf8, 0xff, 0xfe][..]),
        (2, true, &sliced[..]),
        (1, false, &[0xf8, 0xfe][..]),
    ] {
        if rebind && offset == 2 {
            publisher.rebind(edge.ip()).await?;
        }
        let timestamp = (1 + u32::from(offset)).saturating_mul(960);
        let descriptor = [0xc0, 0, offset.to_le_bytes()[0]];
        let extensions = [Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &descriptor,
        }];
        let packet = packetizer
            .packetize(u32::from(offset), timestamp, marker, payload)
            .map_err(|error| anyhow::anyhow!("Opus packetize: {error:?}"))?;
        loop {
            match publisher.send_rtp(&source, packet.as_send_packet(&extensions)) {
                Ok(()) => break,
                Err(SendPacketError::Datagram(
                    DatagramAdmission::Full | DatagramAdmission::ControlTurn,
                )) => {}
                Err(error) => anyhow::bail!("raw RTP send: {error:?}"),
            }
            publisher
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("Opus Agent drive: {error:?}"))?;
        }
        let receive = async {
            loop {
                if let Some(event) = receiver.next_rtp() {
                    let Receive::Packet(packet) = event else {
                        anyhow::bail!("unexpected raw receive event: {event:?}");
                    };
                    ensure!(
                        packet.publication_id == publication_id
                            && packet.kind == MediaKind::Audio
                            && packet.ssrc != 0
                            && packet.marker() == marker
                            && packet.payload() == payload
                            && packet.extensions().eq(extensions),
                        "unexpected negotiated RTP packet: {packet:?}"
                    );
                    return Ok((packet.sequence(), packet.timestamp(), packet.binding));
                }
                receiver
                    .turn()
                    .await
                    .map_err(|error| anyhow::anyhow!("Opus receive: {error:?}"))?;
            }
        };
        let timing = pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), receive) =>
                result.map_err(|_| anyhow::anyhow!("Opus packet at timestamp {timestamp} was not received"))??,
            error = async { loop { if let Err(error) = publisher.turn().await { break error; } } } =>
                anyhow::bail!("Opus Agent drive: {error:?}"),
        };
        let (sequence, timestamp, binding) = *first.get_or_insert(timing);
        ensure!(
            timing.0 == sequence.wrapping_add(offset)
                && timing.1 == timestamp.wrapping_add(u32::from(offset).saturating_mul(960))
                && timing.2 == binding
        );
        ensure!(publisher.snapshot().generation == Some(generation));
        ensure!(publisher.opus_publication_id("voice") == Some(publication_id.as_str()));
    }
    let (_, _, binding) = first.context("first raw RTP packet")?;
    ensure!(
        receiver.rtp_sender_report(binding).is_none(),
        "arrival time is not a report"
    );
    let utc = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let ntp = (utc.as_secs().saturating_add(2_208_988_800) << 32)
        | ((u64::from(utc.subsec_nanos()) << 32) / 1_000_000_000);
    let report = RtcpSenderReport {
        ssrc: source.ssrc().try_into()?,
        ntp,
        rtp_timestamp: 2880,
        packets: 3,
        octets: 0,
    };
    let timed = || SendPacket {
        sequence: 3,
        timestamp: 3840,
        marker: true,
        extensions: &[],
        payload: &[0xf8],
    };
    let send = async {
        let mut anchored = false;
        let mut sent = false;
        loop {
            if !anchored {
                match publisher.send_rtp_sender_report(&source, report) {
                    Ok(()) => anchored = true,
                    Err(SendPacketError::Datagram(
                        DatagramAdmission::Full | DatagramAdmission::ControlTurn,
                    )) => {}
                    Err(error) => anyhow::bail!("send RTP anchor: {error:?}"),
                }
            } else if !sent {
                match publisher.send_rtp(&source, timed()) {
                    Ok(()) => sent = true,
                    Err(SendPacketError::Datagram(
                        DatagramAdmission::Full | DatagramAdmission::ControlTurn,
                    )) => {}
                    Err(error) => anyhow::bail!("send timed RTP: {error:?}"),
                }
            }
            publisher
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("drive RTP anchor: {error:?}"))?;
        }
    };
    let receive = async {
        let mut timestamp = None;
        loop {
            if let Some(Receive::Packet(packet)) = receiver.next_rtp() {
                ensure!(packet.binding == binding && packet.payload() == timed().payload);
                timestamp = Some(packet.timestamp());
            }
            if let (Some(timestamp), Some(anchor)) =
                (timestamp, receiver.rtp_sender_report(binding))
            {
                ensure!(
                    anchor.rtp_timestamp == timestamp,
                    "SR must use receiver RTP coordinates"
                );
                let expected = ntp.saturating_add((1u64 << 32) / 50);
                // The exported sender fit is independent of the receiver RTP
                // continuity bridge. Allow fixed-point/ns conversion rounding.
                let tolerance = 8;
                ensure!(
                    anchor.ntp.abs_diff(expected) < tolerance,
                    "SR sender coordinate: {anchor:?}, expected near {expected}"
                );
                return anyhow::Ok(());
            }
            receiver
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("receive RTP anchor: {error:?}"))?;
        }
    };
    pulsebeam_runtime::select! {
        result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), receive) =>
            result.context("no sender report for timed RTP")??,
        result = send => return result,
    }
    if !rebind {
        timed_opus_readers(&mut publisher, &mut receiver, &source).await?;
    }
    publisher.command(AgentCommand::Disconnect)?;
    receiver.command(AgentCommand::Disconnect)?;
    ensure!(
        receiver.rtp_sender_report(binding).is_none(),
        "retired binding clock must not survive disconnect"
    );
    ensure!(matches!(
        publisher.send_rtp(
            &source,
            SendPacket {
                sequence: 3,
                timestamp: 3840,
                marker: true,
                extensions: &[],
                payload: &[0xf8],
            }
        ),
        Err(SendPacketError::NotReady)
    ));
    Ok(())
}

async fn timed_opus_readers(
    publisher: &mut pulsebeam_agent_quic::executor::host::Agent,
    receiver: &mut pulsebeam_agent_quic::executor::host::Agent,
    voice: &pulsebeam_agent_quic::executor::rtp::Publication,
) -> Result<()> {
    use pulsebeam_agent_core::{
        AgentCommand, AudioSubscription, DesiredState, MediaKind, PublicationIntent,
    };
    use pulsebeam_agent_quic::{
        executor::timed::{Policy, Receive},
        media::{
            jitter::GapReason,
            units::{Cause, Event},
        },
    };

    publisher.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: publisher.snapshot().desired_revision.saturating_add(1),
        connected: true,
        publications: ["voice", "control"]
            .into_iter()
            .map(|track| PublicationIntent {
                slot: track.into(),
                track_id: track.into(),
                kind: MediaKind::Audio,
                active: true,
            })
            .collect(),
        ..Default::default()
    }))?;
    let control = loop {
        if let Some(control) = publisher.rtp_publication(MediaKind::Audio, "control") {
            break control;
        }
        publisher
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("second Opus publication: {error:?}"))?;
    };
    receiver.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: receiver.snapshot().desired_revision.saturating_add(1),
        connected: true,
        rtp_sources: vec![
            stage_rtp_source(voice.publication_id(), "audio/opus"),
            stage_rtp_source(control.publication_id(), "audio/opus"),
        ],
        audio: AudioSubscription {
            pinned: vec![
                voice.publication_id().into(),
                control.publication_id().into(),
            ],
            ..Default::default()
        },
        ..Default::default()
    }))?;
    let recording = receiver
        .rtp_subscription(MediaKind::Audio, voice.publication_id())
        .context("recording binding")?;
    let fresh = loop {
        if let Some(fresh) = receiver.rtp_subscription(MediaKind::Audio, control.publication_id()) {
            break fresh;
        }
        receiver
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("second Opus receiver: {error:?}"))?;
    };
    receiver
        .attach_encoded(
            recording,
            Policy::Recording {
                reorder: Duration::from_millis(8),
            },
        )
        .map_err(|error| anyhow::anyhow!("recording policy: {error:?}"))?;
    receiver
        .attach_encoded(
            fresh,
            Policy::Freshness {
                reorder: Duration::from_millis(4),
                max_age: Duration::from_millis(40),
            },
        )
        .map_err(|error| anyhow::anyhow!("freshness policy: {error:?}"))?;
    paced_timed_rtp(
        publisher,
        receiver,
        [(&control, fresh, Some(0)), (voice, recording, None)],
    )
    .await?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(1), async {
        while receiver
            .encoded_stats(fresh)
            .context("freshness stats")?
            .expired_events
            == 0
        {
            receiver
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("media expiry timer: {error:?}"))?;
        }
        anyhow::Ok(())
    })
    .await
    .context("freshness expiry must wake an idle host")??;
    ensure!(matches!(receiver.next_encoded(fresh), Some(Receive::Loss(loss)) if loss.expired == 1));

    for ordinal in 1_u32..=36 {
        let sequence = if ordinal == 1 {
            4
        } else {
            ordinal.saturating_add(4)
        };
        paced_timed_rtp(
            publisher,
            receiver,
            [
                (voice, recording, Some(sequence)),
                (&control, fresh, Some(ordinal)),
            ],
        )
        .await?;
        ensure!(
            matches!(receiver.next_encoded(fresh), Some(Receive::Media(Event::Unit(unit))) if unit.source == fresh && unit.data == [0xf8, 0xfe])
        );
    }
    let mut retained = 0;
    let mut deadline_gap = None;
    let mut overflow = None;
    while let Some(event) = receiver.next_encoded(recording) {
        match event {
            Receive::Media(Event::Unit(unit)) => {
                ensure!(unit.source == recording && unit.data == [0xf8, 0xfe]);
                retained += 1;
            }
            Receive::Media(Event::Discontinuity(gap)) => {
                ensure!(gap.source == recording && gap.cause == Cause::Gap(GapReason::Deadline));
                ensure!(deadline_gap.replace(gap.sequence).is_none());
            }
            Receive::Loss(loss) => ensure!(overflow.replace(loss).is_none()),
        }
    }
    let stats = receiver
        .encoded_stats(recording)
        .context("recording stats")?;
    let gap = deadline_gap.context("bounded recording must report a hole")?;
    let loss = overflow.context("full queue must retain overflow evidence")?;
    ensure!(gap.end.saturating_sub(gap.start) == 1);
    ensure!(retained == 31 && stats.received == 36 && stats.gaps == 1);
    ensure!(
        loss.overflow == 5 && loss.overflow == stats.handoff_overflow && stats.expired_events == 0
    );
    ensure!(stats.residence_max > Duration::ZERO);
    ensure!(
        receiver
            .encoded_stats(fresh)
            .context("fast reader")?
            .handoff_overflow
            == 0
    );
    Ok(())
}

async fn paced_timed_rtp(
    publisher: &mut pulsebeam_agent_quic::executor::host::Agent,
    receiver: &mut pulsebeam_agent_quic::executor::host::Agent,
    lanes: [(
        &pulsebeam_agent_quic::executor::rtp::Publication,
        pulsebeam_agent_quic::executor::rtp::Binding,
        Option<u32>,
    ); 2],
) -> Result<()> {
    use pulsebeam_agent_quic::executor::rtp::{SendPacket, SendPacketError};
    let expected = lanes.map(|(_, binding, sequence)| {
        receiver
            .encoded_stats(binding)
            .map(|stats| stats.received.saturating_add(u64::from(sequence.is_some())))
    });
    let sending = async {
        for (publication, _, sequence) in lanes {
            let Some(sequence) = sequence else {
                continue;
            };
            loop {
                let packet = SendPacket {
                    sequence,
                    timestamp: sequence.saturating_add(1).saturating_mul(960),
                    marker: true,
                    extensions: &[],
                    payload: &[0xf8, 0xfe],
                };
                match publisher.send_rtp(publication, packet) {
                    Ok(()) => break,
                    Err(SendPacketError::Datagram(
                        DatagramAdmission::Full | DatagramAdmission::ControlTurn,
                    )) => {}
                    Err(error) => anyhow::bail!("send timed Opus: {error:?}"),
                }
                publisher
                    .turn()
                    .await
                    .map_err(|error| anyhow::anyhow!("pace publisher: {error:?}"))?;
            }
        }
        loop {
            publisher
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("drive timed publisher: {error:?}"))?;
        }
    };
    let receiving = async {
        while !lanes
            .iter()
            .zip(expected)
            .all(|((_, binding, _), expected)| {
                expected.is_some_and(|expected| {
                    receiver
                        .encoded_stats(*binding)
                        .is_some_and(|stats| stats.received == expected)
                })
            })
        {
            receiver
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("drive timed receiver: {error:?}"))?;
        }
        anyhow::Ok(())
    };
    pulsebeam_runtime::select! {
        result = sending => result,
        result = pulsebeam_runtime::time::timeout(Duration::from_secs(1), receiving) => result.context("timed packet not received")?,
    }
}

async fn mixed_opus_exchange(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    rtc_host: std::net::IpAddr,
    quic_token: &str,
    rtc_token: &str,
    contention: bool,
) -> Result<()> {
    use super::common::{client::create_http_client, native::NativeHost};
    use pulsebeam_agent_core::{
        AgentCommand, AgentConfig, AudioSubscription, DataEvent, DesiredState, MediaKind,
        PublicationIntent, ResourceCommand, TopicMode, TrackSpec, ffi::PublicationExecution,
    };
    use pulsebeam_agent_native::{
        Agent as RuntimeAgent, AudioInput, Config, Host, InputFrame, MediaStreamUpdate,
        OutputFrame, ReceiveMode, ffi::Agent,
    };
    use pulsebeam_agent_quic::executor::host::OpusSendError;
    let (mut quic, publication) =
        prepare_agent_opus_publisher(address, edge, roots, quic_token).await?;
    let bulk = TrackSpec::Data {
        track_id: "bulk".into(),
        delivery: TopicMode::Ordered,
    };
    if contention {
        quic.resource(ResourceCommand::DeclareDataPublication {
            spec: bulk.clone(),
            capture_clock: None,
            record_dd: false,
        })?;
    }
    let host = NativeHost::bind(rtc_host)?;
    let mut config = Config::new(AgentConfig {
        endpoint: format!("http://{address}"),
        token: rtc_token.into(),
        retry: Default::default(),
        log_level: Default::default(),
    });
    config.media.audio_input = AudioInput::EncodedOpus { channels: 2 };
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    let rtc = Agent::from_runtime(runtime);
    let subscriber = rtc
        .room("stage".into())?
        .participant("alice".into())?
        .audio("voice".into())?
        .subscribe()?;
    let bulk_receiver = if contention {
        Some(
            rtc.room("stage".into())?
                .participant("alice".into())?
                .data("bulk".into())?
                .subscribe()?,
        )
    } else {
        None
    };
    let updates = subscriber.updates()?;
    let source = rtc.create_audio_input().await?;
    let reverse = rtc.audio("return".into())?.publish(None)?;
    let _pipe = source.pipe_to(&reverse)?;
    let demand = reverse.updates()?;
    rtc.join("stage".into())?;
    loop {
        let state = updates
            .next()
            .await?
            .context("WebRTC Opus subscription updates")?;
        ensure!(
            state.error.is_none() && state.execution_error.is_none(),
            "WebRTC Opus subscription: {state:?}"
        );
        if state.execution == PublicationExecution::Installed {
            ensure!(state.source_track_id.as_deref() == Some(publication.as_str()));
            break;
        }
    }
    let encoded = pulsebeam_runtime::time::timeout(
        Duration::from_secs(2),
        subscriber.observe(ReceiveMode::Encoded),
    )
    .await
    .map_err(|_| anyhow::anyhow!("WebRTC Opus observer did not attach after installation"))??;
    let opus = super::native_runtime::stock_opus_fixture()
        .first()
        .context("stock Opus packet")?;
    let mut bulk_payload = None;
    if let Some(receiver) = &bulk_receiver {
        let updates = receiver.updates()?;
        let ready = async {
            loop {
                let update = updates
                    .next()
                    .await?
                    .context("reliable DATA subscription")?;
                ensure!(
                    update.terminal_error.is_none(),
                    "mixed DATA receiver: {update:?}"
                );
                if update.execution == PublicationExecution::Installed {
                    return anyhow::Ok(());
                }
            }
        };
        pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), ready) => result.context("mixed reliable DATA subscription did not install")??,
            error = async { loop { if let Err(error) = quic.turn().await { break error; } } } => anyhow::bail!("mixed reliable DATA readiness: {error:?}"),
        }
        let payload = vec![0xa5; pulsebeam_proto::data_record::MAX_UNIT_BYTES];
        quic.send_data(bulk, payload.clone())?;
        quic.turn()
            .await
            .map_err(|error| anyhow::anyhow!("start reliable DATA transfer: {error:?}"))?;
        let revision = quic
            .snapshot()
            .desired_revision
            .checked_add(1)
            .context("mixed desired revision")?;
        quic.command(AgentCommand::ReplaceDesired(DesiredState {
            revision,
            connected: true,
            publications: ["voice", "control"]
                .into_iter()
                .map(|track| PublicationIntent {
                    slot: track.into(),
                    track_id: track.into(),
                    kind: MediaKind::Audio,
                    active: true,
                })
                .collect(),
            ..Default::default()
        }))?;
        bulk_payload = Some(payload);
    }
    let enqueued_before = pulsebeam::sim_metrics::routing_counter("fabric_rtp_opus_shard_enqueued");
    let media_start = Instant::now();
    loop {
        match quic.send_opus("voice", opus.timestamp, true, &opus.payload) {
            Ok(()) => break,
            Err(OpusSendError::Datagram(
                DatagramAdmission::Full | DatagramAdmission::ControlTurn,
            )) => {}
            Err(error) => anyhow::bail!("mixed Opus send: {error:?}"),
        }
        quic.turn()
            .await
            .map_err(|error| anyhow::anyhow!("mixed Opus Agent drive: {error:?}"))?;
    }
    let receive = async {
        loop {
            match encoded.next().await {
                MediaStreamUpdate::Track { .. } => {}
                MediaStreamUpdate::Frame { frame } => {
                    ensure!(
                        frame.track.generation == encoded.generation()
                            && frame.track.receiver == encoded.receiver()
                    );
                    ensure!(
                        matches!(frame.frame, OutputFrame::Opus { payload, .. } if payload == opus.payload)
                    );
                    ensure!(
                        pulsebeam::sim_metrics::routing_counter("fabric_rtp_opus_shard_enqueued")
                            > enqueued_before,
                        "mixed Opus must cross shard owners"
                    );
                    return Ok(());
                }
                update => anyhow::bail!("unexpected WebRTC Opus observation: {update:?}"),
            }
        }
    };
    pulsebeam_runtime::select! {
        result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), receive) =>
            result.map_err(|_| {
                let enqueued = pulsebeam::sim_metrics::routing_counter("fabric_rtp_opus_shard_enqueued")
                    .saturating_sub(enqueued_before);
                anyhow::anyhow!("WebRTC encoded receiver did not observe QUIC Opus ({enqueued} new cross-shard offers)")
            })??,
        error = async { loop { if let Err(error) = quic.turn().await { break error; } } } =>
            anyhow::bail!("mixed Opus Agent drive: {error:?}"),
    }

    let media_us = Instant::now()
        .saturating_duration_since(media_start)
        .as_micros();
    let (mut data_observed_us, mut control_observed_us) = (None, None);
    if let Some((receiver, payload)) = bulk_receiver.zip(bulk_payload) {
        let receive_bulk = receiver.next();
        let received = pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), receive_bulk) => result.context("bulk DATA starved by control and media")??,
            error = async { loop { if let Err(error) = quic.turn().await { break error; } } } => anyhow::bail!("mixed DATA transfer: {error:?}"),
        };
        ensure!(
            matches!(received, Some(DataEvent::Message { participant_id, data, .. }) if participant_id == "alice" && data == payload)
        );
        data_observed_us = Some(media_start.elapsed().as_micros());
        pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
            while quic.opus_publication_id("control").is_none() {
                quic.turn()
                    .await
                    .map_err(|error| anyhow::anyhow!("mixed control progress: {error:?}"))?;
            }
            anyhow::Ok(())
        })
        .await
        .context("fresh control declaration starved by DATA and media")??;
        control_observed_us = Some(media_start.elapsed().as_micros());
    }
    let staged = quic
        .data_staging()
        .context("live QUIC DATA staging profile")?;
    ensure!(!contention || staged.peak_records > 0);
    qualification_sample(
        serde_json::json!({"case": if contention { "mixed" } else { "baseline" },
            "media_us": media_us, "media_delivered": 1, "data_observed_us": data_observed_us, "control_observed_us": control_observed_us,
            "staged_records_peak": staged.peak_records, "staged_bytes_peak": staged.peak_bytes, "staged_wait_max_us": staged.max_wait.as_micros(),
        }),
    );
    let reverse_id = pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            let state = demand
                .next()
                .await?
                .context("WebRTC Opus publication updates")?;
            ensure!(
                state.admission.error.is_none() && state.admission.execution_error.is_none(),
                "WebRTC Opus publication: {state:?}"
            );
            if state.admission.execution == PublicationExecution::Installed {
                return state
                    .admission
                    .publication_id
                    .context("installed WebRTC Opus publication ID");
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("WebRTC Opus publication did not install"))??;
    reverse.ready().await?;
    let revision = quic
        .snapshot()
        .desired_revision
        .checked_add(1)
        .context("QUIC desired revision exhausted")?;
    quic.command(AgentCommand::ReplaceDesired(DesiredState {
        revision,
        connected: true,
        publications: vec![PublicationIntent {
            slot: "voice".into(),
            track_id: "voice".into(),
            kind: MediaKind::Audio,
            active: true,
        }],
        rtp_sources: vec![stage_rtp_source(&reverse_id, "audio/opus")],
        audio: AudioSubscription {
            pinned: vec![reverse_id.clone()],
            ..Default::default()
        },
        ..Default::default()
    }))?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while !quic.opus_receiver_ready(&reverse_id) {
            ensure!(
                quic.snapshot().terminal_failure.is_none(),
                "QUIC Opus receiver: {:?}",
                quic.snapshot().terminal_failure
            );
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC Opus receiver readiness: {error:?}"))?;
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("QUIC receiver did not install for WebRTC Opus"))??;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while !reverse.state().forwarding_requested {
            demand
                .next()
                .await?
                .context("WebRTC Opus publication demand")?;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("WebRTC Opus publisher did not observe forwarding demand"))??;
    source
        .submit(InputFrame::Opus {
            frame: opus.clone(),
        })
        .await?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(frame) = quic.next_opus() {
                ensure!(
                    frame.publication_id == reverse_id && frame.payload == opus.payload,
                    "unexpected WebRTC Opus frame: {frame:?}"
                );
                return Ok(());
            }
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC Opus receiver drive: {error:?}"))?;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("QUIC receiver did not observe WebRTC Opus"))??;
    rtc.close().await?;
    Ok(())
}

fn stage_rtp_source(publication_id: &str, mime: &str) -> pulsebeam_agent_core::RtpSource {
    pulsebeam_agent_core::RtpSource::native_quic_baseline(
        publication_id.into(),
        "stage".into(),
        mime,
    )
    .expect("stock native codec format")
}

fn stage_h264_source(publication_id: &str) -> pulsebeam_agent_core::RtpSource {
    stage_rtp_source(publication_id, "video/h264")
}

fn pinned_video(publication_id: String) -> pulsebeam_agent_core::VideoSubscription {
    pulsebeam_agent_core::VideoSubscription {
        decode_target: None,
        slot: 0,
        publication_id,
        selector: None,
        height: 0,
        min_height: 0,
        min_fps: 0,
        priority: 1,
    }
}

async fn mixed_h264_exchange(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    rtc_host: std::net::IpAddr,
    quic_token: &str,
    rtc_token: &str,
    native_receiver_token: Option<&str>,
) -> Result<()> {
    let cross_shard = native_receiver_token.is_none();
    use super::common::{client::create_http_client, native::NativeHost};
    use pulsebeam_agent_core::{
        AgentCommand, AgentConfig, DesiredState, MediaKind, PublicationIntent, SelectorStatus,
        TrackFilter,
        ffi::{PublicationExecution, VideoObservation},
    };
    use pulsebeam_agent_native::{
        Agent as RuntimeAgent, Config, H264Frame, Host, InputFrame, MediaStreamUpdate, OutputFrame,
        ReceiveMode, VideoInput, ffi::Agent,
    };
    use pulsebeam_agent_quic::{
        executor::timed::{Policy, Receive},
        media::units::Event,
    };
    let mut quic = sim_quic_agent(address, edge, roots.clone(), quic_token)?;
    let camera = PublicationIntent {
        slot: "camera".into(),
        track_id: "camera".into(),
        kind: MediaKind::Video,
        active: true,
    };
    let mut publications = vec![camera.clone()];
    if native_receiver_token.is_some() {
        quic.enable_h264_dependency_descriptors("descriptor-camera")?;
        publications.push(PublicationIntent {
            slot: "descriptor-camera".into(),
            track_id: "descriptor-camera".into(),
            ..camera.clone()
        });
    }
    quic.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        publications,
        ..Default::default()
    }))?;
    let forwarded_before = pulsebeam::sim_metrics::routing_counter("quic_wrong_ingress_received");
    let mut diverted = cross_shard.then(|| {
        pulsebeam_runtime::net::set_wrong_owner_injection_with(edge.ip(), |packet, shards| {
            // This first room admission is on partition 0 of an empty two-shard node.
            (shards == 2 && dispatch::destination(packet).is_some_and(|dest| dest.placement))
                .then_some(0)
        })
    });
    quic.command(AgentCommand::Join("stage".into()))?;
    let publication = loop {
        ensure!(
            quic.snapshot().terminal_failure.is_none(),
            "QUIC video publication: {:?}",
            quic.snapshot().terminal_failure
        );
        if let Some(id) = quic.h264_publication_id("camera") {
            break id.to_owned();
        }
        quic.turn()
            .await
            .map_err(|error| anyhow::anyhow!("QUIC video publication: {error:?}"))?;
    };
    if let Some(receipt) = &mut diverted {
        receipt
            .try_recv()
            .context("QUIC wrong-ingress injection did not run")?;
        ensure!(
            pulsebeam::sim_metrics::routing_counter("quic_wrong_ingress_received")
                > forwarded_before,
            "the QUIC owner did not receive forwarded ingress"
        );
    }
    let mut native_receiver = if let Some(token) = native_receiver_token {
        let mut receiver = sim_quic_agent(address, edge, roots, token)?;
        receiver.command(AgentCommand::ReplaceDesired(DesiredState {
            revision: 1,
            video: vec![pinned_video(publication.clone())],
            rtp_sources: vec![stage_h264_source(&publication)],
            ..Default::default()
        }))?;
        receiver.command(AgentCommand::Join("stage".into()))?;
        pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
            while !receiver.h264_receiver_ready(&publication) {
                receiver
                    .turn()
                    .await
                    .map_err(|error| anyhow::anyhow!("native H.264 receiver: {error:?}"))?;
            }
            anyhow::Ok(())
        })
        .await
        .context("native H.264 receiver did not install")??;
        Some(receiver)
    } else {
        None
    };
    let mut units = {
        use pulsebeam_rtc_simulation::{
            NativeH264FixtureEncoding, SimulationWorld, stock_h264_fixture_for_encoding,
        };
        stock_h264_fixture_for_encoding(
            &SimulationWorld::acquire(),
            NativeH264FixtureEncoding {
                width: 1280,
                height: 720,
                bitrate_kbps: 1_000,
            },
            1,
            3,
        )
        .map_err(|error| anyhow::anyhow!(error.to_string()))?
        .into_iter()
    };
    let host = NativeHost::bind(rtc_host)?;
    let unit = units
        .find(|unit| unit.keyframe)
        .context("stock H.264 keyframe")?;
    let delta = units
        .find(|unit| !unit.keyframe)
        .context("stock H.264 delta frame")?;
    let mut config = Config::new(AgentConfig {
        endpoint: format!("http://{address}"),
        token: rtc_token.into(),
        retry: Default::default(),
        log_level: Default::default(),
    });
    config.media.video_input = VideoInput::EncodedH264;
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    let rtc = Agent::from_runtime(runtime);
    let subscriber = rtc
        .room("stage".into())?
        .participant("alice".into())?
        .video("camera".into())?
        .subscribe(Some(VideoObservation {
            visible: true,
            height: 720,
            min_height: 0,
            min_fps: 0,
            priority: 1,
        }))?;
    let updates = subscriber.updates()?;
    let source = rtc.create_video_input(Default::default()).await?;
    let reverse = rtc.video("return".into())?.publish(Default::default())?;
    let _pipe = source.pipe_to(&reverse)?;
    let demand = reverse.updates()?;
    let feedback = source.feedback();
    rtc.join("stage".into())?;
    loop {
        let state = updates
            .next()
            .await?
            .context("WebRTC video subscription updates")?;
        ensure!(
            state.error.is_none() && state.execution_error.is_none(),
            "WebRTC video subscription: {state:?}"
        );
        if state.execution == PublicationExecution::Installed {
            ensure!(state.source_track_id.as_deref() == Some(publication.as_str()));
            break;
        }
    }
    let encoded = subscriber.observe(ReceiveMode::Encoded).await?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while !quic.take_h264_keyframe_request("camera") {
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC video refresh: {error:?}"))?;
        }
        anyhow::Ok(())
    })
    .await
    .context("QUIC publisher did not receive receiver keyframe request")??;
    ensure!(
        unit.data.len() > usize::from(transport::UDP_PAYLOAD_BYTES),
        "fixture must require multiple QUIC datagrams"
    );
    let (mut timestamp_offset, mut native_timestamp_offset) = (None, None);
    for sample in [&unit, &delta] {
        quic.send_h264("camera", sample.rtp_timestamp, sample.data.clone())
            .map_err(|error| anyhow::anyhow!("QUIC video send: {error:?}"))?;
        ensure!(
            quic.send_h264("camera", sample.rtp_timestamp, Vec::new())
                == Err(pulsebeam_agent_quic::executor::host::H264SendError::Busy)
        );
        let receive = async {
            loop {
                match encoded.next().await {
                    MediaStreamUpdate::Track { .. } => {}
                    MediaStreamUpdate::Frame { frame } => {
                        let OutputFrame::H264 {
                            keyframe,
                            payload,
                            timestamp,
                        } = frame.frame
                        else {
                            anyhow::bail!("expected H.264 from WebRTC observer");
                        };
                        ensure!(
                            keyframe == sample.keyframe && payload == sample.data,
                            "unexpected WebRTC encoded video access unit"
                        );
                        return Ok(timestamp);
                    }
                    update => anyhow::bail!("unexpected WebRTC H.264 observation: {update:?}"),
                }
            }
        };
        let receive_native = async {
            let Some(receiver) = &mut native_receiver else {
                return Ok(());
            };
            loop {
                if let Some(frame) = receiver.next_h264() {
                    ensure!(
                        frame.publication_id == publication && frame.access_unit == sample.data,
                        "native H.264 receiver did not preserve the access unit"
                    );
                    let offset = frame.timestamp.wrapping_sub(sample.rtp_timestamp);
                    ensure!(
                        *native_timestamp_offset.get_or_insert(offset) == offset,
                        "native H.264 timestamp delta changed"
                    );
                    return Ok(());
                }
                receiver
                    .turn()
                    .await
                    .map_err(|error| anyhow::anyhow!("native H.264 receiver: {error:?}"))?;
            }
        };
        let receive_both = async {
            let (timestamp, ()) = tokio::try_join!(receive, receive_native)?;
            anyhow::Ok(timestamp)
        };
        let timestamp = pulsebeam_runtime::select! {
            result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), receive_both) => result.context("H.264 receivers did not both observe the published unit")??,
            error = async { loop { if let Err(error) = quic.turn().await { break error; } } } => anyhow::bail!("QUIC video drive: {error:?}"),
        };
        let offset = timestamp.wrapping_sub(sample.rtp_timestamp);
        ensure!(
            *timestamp_offset.get_or_insert(offset) == offset,
            "H.264 RTP timestamp delta changed"
        );
    }
    ensure!(
        pulsebeam::sim_metrics::routing_counter(if cross_shard {
            "fabric_rtp_h264_shard_enqueued"
        } else {
            "fabric_rtp_h264_local_enqueued"
        }) > 0,
        "mixed H.264 must use the configured ownership path"
    );
    if let Some(receiver) = native_receiver.take() {
        descriptor_h264_exchange(
            &mut quic,
            receiver.with_raw_rtp(),
            edge.ip(),
            [&unit.data, &delta.data],
        )
        .await?;
    }
    reverse.ready().await?;
    let reverse_id = reverse
        .state()
        .admission
        .publication_id
        .context("WebRTC video publication ID")?;
    let selector_error = |error| anyhow::anyhow!("QUIC media selector: {error:?}");
    let selector = quic
        .open_media_selector(
            "stage".into(),
            MediaKind::Video,
            TrackFilter {
                participant_id: Some("bob".into()),
                track_id: Some("return".into()),
            },
        )
        .map_err(selector_error)?;
    let sibling = quic
        .open_media_selector(
            "stage".into(),
            MediaKind::Video,
            TrackFilter {
                participant_id: None,
                track_id: Some("return".into()),
            },
        )
        .map_err(selector_error)?;
    let (matched, binding) = pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            ensure!(
                quic.snapshot().terminal_failure.is_none(),
                "QUIC video subscription: {:?}",
                quic.snapshot().terminal_failure
            );
            let state = quic
                .media_selector_state(selector)
                .context("selector closed")?;
            let sibling_state = quic
                .media_selector_state(sibling)
                .context("sibling closed")?;
            ensure!(
                state.error.is_none() && sibling_state.error.is_none(),
                "selector rejected"
            );
            if state.status == SelectorStatus::Complete
                && let [matched] = state.matches.as_slice()
                && let Some(primary) = quic
                    .selected_rtp(selector, matched)
                    .map_err(selector_error)?
                && let Some(sibling_rtp) = quic
                    .selected_rtp(sibling, matched)
                    .map_err(selector_error)?
            {
                ensure!(
                    primary == sibling_rtp,
                    "overlap allocated a second RTP binding"
                );
                ensure!(
                    matched.room == "stage"
                        && matched.participant_id == "bob"
                        && matched.track_id == "return"
                );
                ensure!(primary.publication_id == reverse_id && primary.mime_type == "video/h264");
                ensure!(primary.incarnation != 0);
                break anyhow::Ok((matched.clone(), primary.binding));
            }
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC video subscription: {error:?}"))?;
        }
    })
    .await
    .context("QUIC video subscription did not install")??;
    let policy = Policy::Recording {
        reorder: Duration::from_millis(20),
    };
    quic.attach_encoded(binding, policy)
        .map_err(|error| anyhow::anyhow!("attach timed H.264 reader: {error:?}"))?;
    ensure!(quic.close_media_selector(selector));
    ensure!(quic.media_selector_state(selector).is_none());
    ensure!(
        quic.selected_rtp(selector, &matched)
            .map_err(selector_error)?
            .is_none()
    );
    ensure!(
        quic.selected_rtp(sibling, &matched)
            .map_err(selector_error)?
            .is_some_and(|live| live.binding == binding)
    );
    while !reverse.state().forwarding_requested {
        demand
            .next()
            .await?
            .context("WebRTC video publication demand")?;
    }
    source
        .submit(InputFrame::H264 {
            frame: H264Frame {
                timestamp_us: 0,
                width: unit.width.try_into()?,
                height: unit.height.try_into()?,
                keyframe: true,
                temporal_index: None,
                base_layer_sync: false,
                payload: unit.data.clone(),
            },
        })
        .await?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(event) = quic.next_encoded(binding) {
                let Receive::Media(Event::Unit(frame)) = event else {
                    anyhow::bail!("unexpected timed H.264 event: {event:?}");
                };
                ensure!(
                    frame.source == binding && frame.data == unit.data,
                    "timed QUIC reader did not preserve the access unit"
                );
                return Ok(());
            }
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC video receiver: {error:?}"))?;
        }
    })
    .await
    .context("QUIC did not receive WebRTC H.264")??;
    pulsebeam_runtime::time::sleep(Duration::from_millis(600)).await;
    loop {
        match quic.request_rtp_keyframe(binding) {
            Ok(()) => break,
            Err(DatagramAdmission::Full | DatagramAdmission::ControlTurn) => {}
            Err(error) => anyhow::bail!("QUIC keyframe request: {error:?}"),
        }
        quic.turn()
            .await
            .map_err(|error| anyhow::anyhow!("QUIC keyframe request: {error:?}"))?;
    }
    let wait_feedback = async {
        // The encoded producer reports a keyframe request when libwebrtc
        // rejects a delta capture in response to the PLI.
        pulsebeam_runtime::time::sleep(Duration::from_millis(100)).await;
        source
            .submit(InputFrame::H264 {
                frame: H264Frame {
                    timestamp_us: source.capture_time_us().await?.max(1),
                    width: delta.width.try_into()?,
                    height: delta.height.try_into()?,
                    keyframe: false,
                    temporal_index: None,
                    base_layer_sync: false,
                    payload: delta.data,
                },
            })
            .await?;
        use pulsebeam_agent_native::ffi::FeedbackUpdate;
        loop {
            match feedback.next().await {
                FeedbackUpdate::Feedback { feedback } if feedback.keyframe_requested => {
                    return Ok(());
                }
                FeedbackUpdate::Feedback { .. } => {}
                update => anyhow::bail!("unexpected WebRTC H.264 feedback: {update:?}"),
            }
        }
    };
    pulsebeam_runtime::select! {
        result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), wait_feedback) => result.context("WebRTC publisher did not receive QUIC PLI")??,
        error = async { loop { if let Err(error) = quic.turn().await { break error; } } } => anyhow::bail!("QUIC keyframe request drive: {error:?}"),
    }
    ensure!(quic.detach_encoded(binding));
    ensure!(quic.next_encoded(binding).is_none());
    ensure!(quic.close_media_selector(sibling));
    let revision = quic
        .snapshot()
        .desired_revision
        .checked_add(1)
        .context("QUIC desired revision exhausted")?;
    quic.command(AgentCommand::ReplaceDesired(DesiredState {
        revision,
        connected: true,
        ..Default::default()
    }))?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while quic.h264_receiver_ready(&reverse_id) || quic.h264_publication_id("camera").is_some()
        {
            quic.turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC video retirement: {error:?}"))?;
        }
        anyhow::Ok(())
    })
    .await
    .context("QUIC video bindings did not retire")??;
    ensure!(quic.request_rtp_keyframe(binding) == Err(DatagramAdmission::Unsupported));
    ensure!(!quic.take_h264_keyframe_request("camera"));
    ensure!(quic.next_h264().is_none());
    ensure!(
        quic.send_h264("camera", unit.rtp_timestamp, unit.data)
            == Err(pulsebeam_agent_quic::executor::host::H264SendError::NotReady)
    );
    rtc.close().await?;
    Ok(())
}

pub(super) mod dd_video;
mod sparse_readers;
pub(super) mod whole_video;

const SCREEN_TRACK: &str = "screen";

async fn connect_screen(
    address: SocketAddr,
    edge: SocketAddr,
    roots: ClientTls,
    token: &str,
) -> Result<(pulsebeam_agent_quic::executor::host::Agent, String)> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind, PublicationIntent};
    let mut agent = sim_quic_agent(address, edge, roots, token)?;
    agent.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        publications: vec![PublicationIntent {
            slot: SCREEN_TRACK.into(),
            track_id: SCREEN_TRACK.into(),
            kind: MediaKind::Video,
            active: true,
        }],
        ..Default::default()
    }))?;
    agent.command(AgentCommand::Join("stage".into()))?;
    let id = pulsebeam_runtime::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(id) = agent.h264_publication_id(SCREEN_TRACK) {
                return anyhow::Ok(id.to_owned());
            }
            agent
                .turn()
                .await
                .map_err(|err| anyhow::anyhow!("screen setup: {err:?}"))?;
        }
    })
    .await
    .context("screen publication setup timed out")??;
    Ok((agent, id))
}

async fn replay_screen(
    agent: &mut pulsebeam_agent_quic::executor::host::Agent,
    start: pulsebeam_runtime::time::Instant,
) -> Result<()> {
    use pulsebeam_agent_quic::executor::host::H264SendError;
    use pulsebeam_runtime::time::{Instant, sleep_until};
    use pulsebeam_testdata::{
        RAW_H264_SCREEN_FULL_TIMING, RAW_H264_SCREEN_FULL_VBR, frame_timestamps_micros,
    };

    let frames = super::common::media::video_frames(RAW_H264_SCREEN_FULL_VBR);
    let times = frame_timestamps_micros(RAW_H264_SCREEN_FULL_TIMING);
    ensure!(
        !frames.is_empty() && frames.len() == times.len(),
        "screen fixture timing mismatch"
    );
    let mut index = 0;
    let mut epoch = start;
    let mut previous_timestamp = 8999;
    loop {
        if agent.take_h264_keyframe_request(SCREEN_TRACK) && index != 0 {
            // Replay the IDR and its own dependent pictures as a new epoch.
            index = 0;
            epoch = Instant::now();
        }
        let Some(frame) = frames.get(index) else {
            agent
                .turn()
                .await
                .map_err(|err| anyhow::anyhow!("screen flush: {err:?}"))?;
            continue;
        };
        let at = epoch + Duration::from_micros(times[index] - times[0]);
        if Instant::now() < at {
            pulsebeam_runtime::select! {
                () = sleep_until(at) => {},
                result = agent.turn() => result.map_err(|err| anyhow::anyhow!("screen drive: {err:?}"))?,
            }
            continue;
        }
        let ticks = at.saturating_duration_since(start).as_micros() * 90 / 1000;
        let timestamp = (9000 + u32::try_from(ticks)?).max(previous_timestamp + 1);
        match agent.send_h264(SCREEN_TRACK, timestamp, frame.to_vec()) {
            Ok(()) => {
                previous_timestamp = timestamp;
                index += 1;
            }
            Err(H264SendError::Busy) => {
                agent
                    .turn()
                    .await
                    .map_err(|err| anyhow::anyhow!("screen send progress: {err:?}"))?;
            }
            Err(err) => anyhow::bail!("screen replay: {err:?}"),
        }
    }
}

async fn descriptor_h264_exchange(
    publisher: &mut pulsebeam_agent_quic::executor::host::Agent,
    mut receiver: pulsebeam_agent_quic::executor::host::Agent,
    local: std::net::IpAddr,
    [keyframe, delta]: [&[u8]; 2],
) -> Result<()> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind};
    use pulsebeam_agent_quic::{
        data_bindings::FabricOffer,
        executor::{
            host::H264SendError,
            rtp::{Receive, SendPacketError},
        },
        fabric::{ExtensionKind, FabricPacket, Header, Profile, WireError},
        media::{
            H264, PacketBudget,
            descriptor::{
                DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate,
                TemplateDependencyStructure, Writer,
            },
            jitter,
            units::{Codec, Depacketizer, Dependency, Event},
        },
    };
    const TRACK: &str = "descriptor-camera";
    let source = publisher
        .rtp_publication(MediaKind::Video, TRACK)
        .context("DD publication")?;
    ensure!(source.publishes_h264_dd());
    ensure!(
        publisher.send_h264(TRACK, 9000, keyframe.to_vec())
            == Err(H264SendError::DescriptorRequired)
    );
    let id = source.publication_id();
    receiver.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: receiver.snapshot().desired_revision.saturating_add(1),
        connected: true,
        video: vec![pinned_video(id.to_owned())],
        rtp_sources: vec![stage_h264_source(id)],
        ..Default::default()
    }))?;
    let binding = pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(binding) = receiver.rtp_subscription(MediaKind::Video, id) {
                return anyhow::Ok(binding);
            }
            receiver
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("DD receiver install: {error:?}"))?;
        }
    })
    .await
    .context("DD receiver install deadline")??;
    let mut reorder = jitter::Buffer::new(
        binding,
        jitter::Limits::new(Duration::from_millis(25), 16, 16, 32 * 1024)
            .context("DD reorder budget")?,
    );
    let mut depacketize = Depacketizer::new(binding, Codec::H264);
    let packetizer =
        H264::new(PacketBudget::new(1200, 24).context("DD RTP budget")?).context("H.264 budget")?;
    let wire =
        FabricOffer::CURRENT.bind_rtp_publisher(FabricOffer::CURRENT, Profile::H264, Some(true))?;
    let template = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Switch; 2].into_iter().collect(),
        ..Default::default()
    };
    let key = DependencyDescriptor {
        frame_dependencies: template.clone(),
        attached_structure: Some(Box::new(TemplateDependencyStructure {
            decode_target_count: 2,
            templates: [template].into_iter().collect(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let mut second_key = key.clone();
    second_key.frame_number = 1;
    let mut omitted = DependencyDescriptor {
        frame_number: 2,
        attached_structure: None,
        ..key.clone()
    };
    omitted.frame_dependencies.dtis = [
        DecodeTargetIndication::Switch,
        DecodeTargetIndication::NotPresent,
    ]
    .into_iter()
    .collect();
    omitted.fields.set_custom_dtis(true);
    let mut dependent = DependencyDescriptor {
        frame_number: 3,
        attached_structure: None,
        ..key.clone()
    };
    dependent.frame_dependencies.frame_diffs.push(2);
    dependent.fields.set_custom_fdiffs(true);
    let mut describe = Writer::default();
    let mut sequence = 0_u32;
    let (mut timestamp_offset, mut frame_offset) = (None, None);
    let mut last_received: Option<(u32, u32)> = None;
    let mut dd_reader = pulsebeam_core::dd::DependencyDescriptorReader::new();
    let mut source_dd_reader = pulsebeam_core::dd::DependencyDescriptorReader::new();
    for (data, facts) in [
        (keyframe, key),
        (keyframe, second_key),
        (keyframe, omitted),
        (delta, dependent),
    ] {
        let frame = facts.frame_number;
        if frame == 1 {
            publisher.rebind(local).await?;
            let accepted = receiver.snapshot().accepted_intent_revision;
            let mut video = pinned_video(id.to_owned());
            video.decode_target = Some(1);
            receiver.command(AgentCommand::ReplaceDesired(DesiredState {
                revision: receiver.snapshot().desired_revision.saturating_add(1),
                connected: true,
                video: vec![video],
                rtp_sources: vec![stage_h264_source(id)],
                ..Default::default()
            }))?;
            pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
                while receiver.snapshot().accepted_intent_revision <= accepted
                    || receiver.rtp_subscription(MediaKind::Video, id) != Some(binding)
                {
                    receiver
                        .turn()
                        .await
                        .map_err(|error| anyhow::anyhow!("DD target selection: {error:?}"))?;
                }
                anyhow::Ok(())
            })
            .await
            .context("DD target did not apply to the existing binding")??;
            timestamp_offset = None;
        }
        let timestamp = 9000 + u32::from(facts.frame_number) * 3000;
        let packets = packetizer
            .packetize(sequence, timestamp, data.to_vec())
            .map_err(|error| anyhow::anyhow!("DD packetize: {error:?}"))?;
        let mut carriage = Vec::new();
        let mut observed = None;
        for packet in packets {
            if sequence == 0 {
                ensure!(
                    publisher.send_rtp(&source, packet.as_send_packet(&[]))
                        == Err(SendPacketError::Invalid(WireError::RequiredFeature))
                );
            }
            let dd = describe
                .write(&packet, packet.first.then_some(&facts))
                .map_err(|error| anyhow::anyhow!("DD write: {error:?}"))?;
            let extensions = [dd.extension()];
            let header = Header {
                profile: Profile::H264,
                marker: packet.marker,
                sequence,
                timestamp,
            };
            let source_dd = source_dd_reader
                .read(dd.extension().value)
                .map_err(|error| anyhow::anyhow!("source DD: {error:?}"))?;
            let send = async {
                loop {
                    match publisher.send_rtp(&source, packet.as_send_packet(&extensions)) {
                        Ok(()) => break,
                        Err(SendPacketError::Datagram(
                            DatagramAdmission::ControlTurn | DatagramAdmission::Full,
                        )) => {}
                        Err(error) => anyhow::bail!("DD raw send: {error:?}"),
                    }
                    publisher
                        .turn()
                        .await
                        .map_err(|error| anyhow::anyhow!("DD send progress: {error:?}"))?;
                }
                if frame == 2 {
                    return anyhow::Ok(());
                }
                loop {
                    publisher
                        .turn()
                        .await
                        .map_err(|error| anyhow::anyhow!("DD publisher: {error:?}"))?;
                }
            };
            if frame == 2 {
                pulsebeam_runtime::time::timeout(Duration::from_secs(2), send)
                    .await
                    .context("DD omitted frame send deadline")??;
                sequence = sequence.wrapping_add(1);
                continue;
            }
            let receive = async {
                loop {
                    if let Some(event) = receiver.next_rtp() {
                        let Receive::Packet(packet) = event else {
                            anyhow::bail!("DD raw receiver: {event:?}");
                        };
                        return Ok(packet);
                    }
                    receiver
                        .turn()
                        .await
                        .map_err(|error| anyhow::anyhow!("DD receiver: {error:?}"))?;
                }
            };
            let received = pulsebeam_runtime::select! {
                error = send => return error,
                result = pulsebeam_runtime::time::timeout(Duration::from_secs(2), receive) => result.context("DD logical RTP delivery deadline")??,
            };
            let position = (received.extended_sequence(), received.timestamp());
            let target_cut = frame == 1 && packet.first;
            if let Some((seq, ts)) = last_received.replace(position) {
                // A branch cut reserves one sequence number; filtering a known frame does not.
                let expected = seq.wrapping_add(if target_cut { 2 } else { 1 });
                ensure!(
                    position.0 == expected,
                    "filtered RTP sequence: expected {expected}, got {}",
                    position.0
                );
                if packet.first {
                    ensure!((1..(1 << 31)).contains(&position.1.wrapping_sub(ts)));
                }
            }
            let offset = position.1.wrapping_sub(timestamp);
            ensure!(*timestamp_offset.get_or_insert(offset) == offset);
            ensure!(received.binding == binding && received.publication_id == id);
            ensure!(received.marker() == packet.last && received.payload() == packet.payload);
            let mapped_dd = received
                .extensions()
                .find(|extension| extension.kind == ExtensionKind::DependencyDescriptor)
                .context("missing receiver DD")?;
            let parsed = dd_reader
                .read(mapped_dd.value)
                .map_err(|error| anyhow::anyhow!("receiver DD: {error:?}"))?;
            let offset = parsed.frame_number.wrapping_sub(facts.frame_number);
            ensure!(*frame_offset.get_or_insert(offset) == offset);
            ensure!(parsed.start_of_frame == packet.first && parsed.end_of_frame == packet.last);
            ensure!(parsed.frame_dependencies == source_dd.frame_dependencies);
            ensure!(dd_reader.active_decode_targets() == if frame == 0 { 0b11 } else { 0b10 });
            let received_extensions: Vec<_> = received.extensions().collect();
            let image = FabricPacket::new(header, &received_extensions, received.payload())?;
            let mut bytes = [0; MAX_PACKET_BYTES];
            let size = wire.agreement.write(&image, &mut bytes)?;
            carriage.push(size > transport::framing::WHOLE_CAPACITY);
            let now = pulsebeam_runtime::time::Instant::now().into_std();
            ensure!(matches!(
                reorder.push(now, received.into()),
                jitter::Push::Queued
            ));
            let now = if target_cut {
                let deadline = reorder
                    .deadline()
                    .context("target cut has no reorder deadline")?;
                pulsebeam_runtime::time::sleep_until(pulsebeam_runtime::time::Instant::from_std(
                    deadline,
                ))
                .await;
                let now = pulsebeam_runtime::time::Instant::now().into_std();
                let Some(jitter::Output::Gap {
                    sequence: gap,
                    reason,
                }) = reorder
                    .poll(now)
                    .map_err(|error| anyhow::anyhow!("DD reorder at target cut: {error:?}"))?
                else {
                    anyhow::bail!("target cut did not report the reserved RTP position");
                };
                ensure!(
                    gap.end.checked_sub(gap.start) == Some(1) && gap.end == u64::from(position.0)
                );
                depacketize
                    .gap(binding, gap, reason)
                    .map_err(|error| anyhow::anyhow!("DD depacketizer at target cut: {error:?}"))?;
                now
            } else {
                now
            };
            let Some(jitter::Output::Packet {
                input,
                sequence: ordered,
                timestamp,
            }) = reorder
                .poll(now)
                .map_err(|error| anyhow::anyhow!("DD reorder: {error:?}"))?
            else {
                anyhow::bail!("DD orderer did not emit a complete RTP packet");
            };
            let event = depacketize
                .push(binding, input.packet.ordered(ordered, timestamp))
                .map_err(|error| anyhow::anyhow!("DD depacketizer: {error:?}"))?;
            ensure!(event.is_some() == packet.last);
            if let Some(event) = event {
                ensure!(observed.replace(event).is_none());
            }
            sequence = sequence.wrapping_add(1);
        }
        if frame == 2 {
            continue;
        }
        let Some(Event::Unit(unit)) = observed else {
            anyhow::bail!("no complete DD access unit");
        };
        ensure!(unit.data == data && unit.rtp_time.is_some());
        let Dependency::Parsed(parsed) = unit.dependency else {
            anyhow::bail!("DD facts did not survive depacketization");
        };
        ensure!(
            parsed.start_of_frame
                && Some(parsed.frame_number.wrapping_sub(facts.frame_number)) == frame_offset
        );
        ensure!(
            parsed.frame_dependencies == facts.frame_dependencies
                && parsed.attached_structure == facts.attached_structure
        );
        if frame <= 1 {
            ensure!(carriage.contains(&false) && carriage.contains(&true));
            ensure!(publisher.rtp_publication(MediaKind::Video, TRACK).as_ref() == Some(&source));
        }
    }
    receiver.command(AgentCommand::Disconnect)?;
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while receiver.snapshot().connection != pulsebeam_agent_core::ConnectionState::Disconnected
        {
            receiver
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("DD receiver cleanup: {error:?}"))?;
        }
        anyhow::Ok(())
    })
    .await
    .context("DD receiver cleanup deadline")?
}

fn qualification_sample(sample: serde_json::Value) {
    if std::env::var_os("PULSEBEAM_QUIC_PROFILE").is_some() {
        eprintln!("[simulation-generated] quic-profile {sample}");
    }
}

struct SpatialVp9Bandwidth {
    server: std::net::IpAddr,
    companion: SpatialCompanion,
    publish: tokio::sync::oneshot::Sender<(SocketAddr, String, Option<String>)>,
    begun: tokio::sync::oneshot::Receiver<()>,
    finished: tokio::sync::oneshot::Receiver<()>,
}

enum Scenario {
    Data {
        delivery: DataV1Delivery,
        sctp_host: Option<std::net::IpAddr>,
    },
    DataRecordDd,
    SpatialVp9 {
        target: u32,
    },
    DdVideoTargets {
        host: std::net::IpAddr,
        graph: dd_video::Graph,
        cross_shard: bool,
    },
    StockAv1Whole {
        host: std::net::IpAddr,
    },
    WholeVp9,
    SpatialVp9Bandwidth(Box<SpatialVp9Bandwidth>),
    Opus,
    SparseReaders {
        host: std::net::IpAddr,
    },
    Mobility,
    FailedPath,
    MixedOpus {
        host: std::net::IpAddr,
        contention: bool,
    },
    MixedH264 {
        host: std::net::IpAddr,
        cross_shard: bool,
    },
}

pub(super) fn sim_quic_tls() -> Result<(NativeQuicTls, ClientTls)> {
    let identity = rcgen::generate_simple_self_signed(vec!["edge.example".to_owned()])?;
    let roots = ClientTls::from_der([identity.cert.der()])?;
    let tls =
        NativeQuicTls::from_der([identity.cert.der()], &identity.signing_key.serialize_der())?;
    Ok((tls, roots))
}

async fn witness(scenario: Scenario) -> Result<()> {
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    let host = std::net::Ipv4Addr::LOCALHOST.into();
    let edge = SocketAddr::new(host, 8443);
    let rtc_address = match &scenario {
        Scenario::SpatialVp9Bandwidth(witness) => {
            Some(SocketAddr::new(witness.server, edge.port()))
        }
        _ => None,
    };
    let http = TcpListener::bind(
        if rtc_address.is_some() {
            "0.0.0.0:0"
        } else {
            "127.0.0.1:0"
        }
        .parse()?,
    )
    .await?;
    let address = SocketAddr::new(host, http.local_addr()?.port());
    let (tls, roots) = sim_quic_tls()?;
    let keys = KeyRegistry::new(
        *DEVELOPMENT_PROJECT_ID,
        vec![KeyRegistryEntry {
            key_id: *DEVELOPMENT_API_KEY_ID,
            public_key: *DEVELOPMENT_API_PUBLIC_KEY,
        }],
    )?;

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let grants = pulsebeam_core::auth::grants::GrantSet::new(vec![
        pulsebeam_core::auth::grants::Grant::new(
            vec!["stage".to_owned()],
            vec![
                pulsebeam_core::auth::grants::Action::Join,
                pulsebeam_core::auth::grants::Action::Publish,
                pulsebeam_core::auth::grants::Action::Discover,
                pulsebeam_core::auth::grants::Action::Subscribe,
            ],
            None,
            None,
            None,
        )?,
    ])?;
    let key = pulsebeam_server::insecure_dev_api_key()?;
    let sign = |participant: &str, lifetime| {
        pulsebeam_server::sign_participant_token(
            &key,
            &grants,
            participant,
            now.saturating_add(lifetime),
        )
    };
    let sustained_height_changes = matches!(
        scenario,
        Scenario::DdVideoTargets {
            graph: dd_video::Graph::InterLayer,
            ..
        }
    );
    // Both endpoints must remain authorized through the 60-second hold and
    // the subsequent height changes on the same subscription.
    let publisher_token_lifetime = if sustained_height_changes {
        VIDEO_WITNESS_DURATION
    } else {
        Duration::from_secs(60)
    };
    let credential = sign("alice", publisher_token_lifetime.as_secs())?.token;
    let renewal = sign("alice", 120)?.token;
    let subscriber_token = sign("bob", 60)?.token;
    let (notify, mut ready) = pulsebeam_runtime::sync::mpsc::channel(1);
    let shutdown = CancellationToken::new();
    let builder = NodeBuilder::new()
        .sim_utc_clock(crate::sim_unix_nanos)
        .with_current_runtime()
        .local_addr(if rtc_address.is_some() {
            "0.0.0.0:8443".parse()?
        } else {
            edge
        })
        .advertise_bound_udp()
        .external_addrs(rtc_address.into_iter().collect())
        .ice_tcp(IceTcpConfig::Disabled)
        .rng(rand::Rng::seed_from_u64(19))
        .with_http_api_listener(http)
        .with_key_registry(keys)
        .with_sim_startup_notification(notify);
    let relocate_reliable = matches!(
        scenario,
        Scenario::Data {
            delivery: DataV1Delivery::Reliable,
            sctp_host: None
        }
    );
    let shards = if relocate_reliable
        || matches!(
            scenario,
            Scenario::Data {
                sctp_host: Some(_),
                ..
            } | Scenario::DataRecordDd
                | Scenario::MixedOpus { .. }
                | Scenario::SpatialVp9Bandwidth(_)
                | Scenario::DdVideoTargets {
                    cross_shard: true,
                    ..
                }
                | Scenario::MixedH264 {
                    cross_shard: true,
                    ..
                }
        ) {
        2
    } else {
        1
    };
    let builder = builder
        .data_threads(shards)
        .with_native_quic("edge.example".to_owned(), tls);
    let (execution_tx, mut execution_rx) = pulsebeam_runtime::sync::mpsc::channel(1);
    let builder = if relocate_reliable {
        builder.with_runtime_control(execution_tx)
    } else {
        builder
    };
    let mut node = pulsebeam_runtime::task::spawn_local(builder.run(shutdown.clone()));
    pulsebeam_runtime::select! {
        notification = ready.recv() => ensure!(notification.is_some(), "node stopped before startup"),
        result = &mut node => anyhow::bail!("node stopped before startup: {result:?}"),
    }
    let result = async {
        if let Scenario::SparseReaders { host } = scenario {
            return sparse_readers::exercise(address, edge, roots, host, |name| {
                Ok(sign(name, 60)?.token)
            }).await;
        }
        if let Scenario::SpatialVp9Bandwidth(witness) = scenario {
            let SpatialVp9Bandwidth { server, companion, publish, begun, finished } = *witness;
            let other = if matches!(companion, SpatialCompanion::Layered) {
                Some(dd_video::connect_publisher(address, edge.ip(), edge, roots.clone(), &subscriber_token).await?)
            } else {
                None
            };
            let screen = if matches!(companion, SpatialCompanion::Screen) {
                Some(connect_screen(address, edge, roots.clone(), &subscriber_token).await?)
            } else {
                None
            };
            let (mut publisher, source) = dd_video::connect_publisher(address, edge.ip(), edge, roots, &credential).await?;
            let other_id = other.as_ref().map(|(_, source)| source.publication_id().to_owned())
                .or_else(|| screen.as_ref().map(|(_, id)| id.clone()));
            publish.send((SocketAddr::new(server, address.port()), source.publication_id().to_owned(), other_id))
                .map_err(|_| anyhow::anyhow!("VP9 viewer stopped before connecting"))?;
            begun.await.context("VP9 viewer stopped before subscribing")?;
            let start = pulsebeam_runtime::time::Instant::now();
            let compete = async move {
                if let Some((mut publisher, source)) = other {
                    dd_video::replay(&mut publisher, &source, start + Duration::from_millis(13), true).await
                } else if let Some((mut publisher, _)) = screen {
                    Box::pin(replay_screen(&mut publisher, start)).await
                } else {
                    std::future::pending().await
                }
            };
            return pulsebeam_runtime::select! {
                result = finished => result.context("VP9 viewer stopped before completing"),
                result = dd_video::replay(&mut publisher, &source, start, true) => result,
                result = compete => result,
            };
        }
        if let Scenario::WholeVp9 = scenario {
            let endpoint = whole_video::Endpoint { placement: address, edge };
            return whole_video::prove_whole_video(
                whole_video::Capture::Vp9, edge.ip(), [endpoint; 2], roots, &credential, &subscriber_token,
            ).await;
        }
        if let Scenario::StockAv1Whole { host } = scenario {
            let host = super::common::native::NativeHost::bind(host)?;
            let mut receiver = sim_quic_agent(address, edge, roots, &subscriber_token)?;
            return super::native_state::av1::prove_stock_av1_dd_to_quic(host, address, &mut receiver).await;
        }
        if let Scenario::DdVideoTargets { host, graph, .. } = scenario {
            use super::native_state::spatial_vp9::Check;
            if !matches!(graph, dd_video::Graph::InterLayer | dd_video::Graph::Independent) {
                let endpoint = whole_video::Endpoint { placement: address, edge };
                return dd_video::prove_projected_video(
                    graph, edge.ip(), [endpoint; 2], roots, &credential, &subscriber_token,
                ).await;
            }
            let (mut publisher, source) = dd_video::connect_dd_publisher(address, edge.ip(), edge, roots, &credential, graph.codec()).await?;
            let host = super::common::native::NativeHost::bind(host)?;
            let (begin, begun) = tokio::sync::oneshot::channel();
            let send = async {
                begun.await.context("VP9 receiver stopped before replay")?;
                dd_video::replay_graph(&mut publisher, &source, graph).await
            };
            let check = Check::HeightChanges {
                sustained: sustained_height_changes,
                token_lifetime: publisher_token_lifetime,
            };
            let receive = super::native_state::spatial_vp9::receive(address, host, source.publication_id(), check,
                || begin.send(()).map_err(|()| anyhow::anyhow!("VP9 replay stopped")));
            return pulsebeam_runtime::select! { result = receive => result, result = send => result };
        }
        if let Scenario::SpatialVp9 { target } = scenario {
            return dd_video::exchange(
                address,
                edge,
                roots,
                &credential,
                &subscriber_token,
                target,
            )
            .await;
        }
        if let Scenario::Data {
            sctp_host: Some(sctp_host),
            delivery,
        } = scenario
        {
            let sctp_token = sign("sctp-peer", 60)?.token;
            return mixed_exchange(
                address,
                edge,
                roots,
                sctp_host,
                &sctp_token,
                &credential,
                delivery,
            )
            .await;
        }
        if let Scenario::DataRecordDd = scenario {
            return data_record_dd_exchange(address, edge, roots, &credential, &subscriber_token)
                .await;
        }
        if let Scenario::MixedOpus { host, contention } = scenario {
            return mixed_opus_exchange(
                address,
                edge,
                roots,
                host,
                &credential,
                &subscriber_token,
                contention,
            )
            .await;
        }
        if let Scenario::MixedH264 { host, cross_shard } = scenario {
            let native_receiver = (!cross_shard)
                .then(|| sign("native-viewer", 60))
                .transpose()?;
            return mixed_h264_exchange(
                address,
                edge,
                roots,
                host,
                &credential,
                &subscriber_token,
                native_receiver.as_ref().map(|signed| signed.token.as_str()),
            )
            .await;
        }
        if let Scenario::FailedPath = scenario {
            return failed_path_exchange(address, edge, roots, &credential).await;
        }
        let Scenario::Data { delivery, .. } = scenario else {
            return opus_exchange(
                address,
                edge,
                roots,
                &credential,
                &subscriber_token,
                matches!(scenario, Scenario::Mobility),
            )
            .await;
        };
        let placement = issue(address, &credential, None).await?;
        let mut client = Client::new(edge, roots.clone(), &placement).await?;
        let owner = placement.owner;
        let (accepted, mut control) = client
            .admit(Admit {
                fabric: LEGACY_FABRIC_OFFER,
                attempt: NonZeroU64::MIN,
                room: Some("stage"),
                owner: &owner,
                token: &credential,
                successor: None,
            })
            .await?;
        ensure!(accepted.room.as_deref() == Some("stage") && accepted.participant == "alice");
        use pulsebeam_proto::{prelude::Message, state::RtpCapabilities};
        let caps = RtpCapabilities::decode(accepted.capabilities.as_slice())?;
        ensure!(
            caps.codecs
                .iter()
                .filter_map(|codec| codec
                    .format
                    .as_ref()
                    .map(|format| format.mime_type.as_str()))
                .eq(["audio/opus"]),
            "a legacy offer without directional DD must not advertise video: {caps:?}"
        );
        ensure!(
            caps.codecs
                .iter()
                .all(|codec| !codec.rtx_supported && codec.feedback.is_empty())
        );
        ensure!(caps.header_extensions.is_empty() && caps.rtcp_modes.is_empty());
        let predecessor = accepted.connection;
        let successor = loop {
            let state = client
                .receive(&mut control, Kind::ServerState, Phase::Admitted)
                .await?;
            let batch = pulsebeam_proto::state::codec::decode_quic_server(&state.body)
                .map_err(|e| anyhow::anyhow!("state: {e:?}"))?;
            if let Some(receipt) =
                batch
                    .records
                    .into_iter()
                    .find_map(|record| match record.confirmed?.value? {
                        pulsebeam_proto::state::confirmed_state::Value::Session(state) => {
                            state.successor_receipt
                        }
                        _ => None,
                    })
            {
                break receipt.proof;
            }
        };
        // A well-formed envelope for an uninstalled resource must not terminate the association.
        use pulsebeam_proto::state::{
            NativeDataControl, OwnedDataControl, codec, native_data_control::Endpoint,
        };
        let unknown = codec::encode_data_control(&NativeDataControl {
            endpoint: Some(Endpoint::Subscriber(OwnedDataControl {
                owned: 1,
                record: vec![0],
            })),
        })
        .map_err(|error| anyhow::anyhow!("DATA control envelope: {error:?}"))?;
        client
            .send(&mut control, Kind::DataControl, &unknown, Phase::Admitted)
            .await?;
        let body = quic_data_proposal(delivery)?;
        client
            .send(&mut control, Kind::ClientState, &body, Phase::Admitted)
            .await?;
        loop {
            let frame = client
                .receive(&mut control, Kind::ServerState, Phase::Admitted)
                .await?;
            let batch = codec::decode_quic_server(&frame.body)
                .map_err(|error| anyhow::anyhow!("DATA state response: {error:?}"))?;
            use pulsebeam_proto::state::{confirmed_state::Value, resource_key::Key};
            if let Some(confirmed) =
                batch
                    .records
                    .into_iter()
                    .find_map(|record| match record.key?.key? {
                        Key::Owned(1) => record.confirmed,
                        _ => None,
                    })
            {
                ensure!(
                    confirmed.rejection.is_none(),
                    "unexpected DATA rejection: {:?}",
                    confirmed.rejection
                );
                if let Some(Value::Owned(live)) = confirmed.value {
                    ensure!(live.data_v1_source.is_some_and(|source| source != 0));
                    break;
                }
            }
        }
        let (mut subscriber, mut subscription_control, offer, subscriber_connection) =
            open_subscriber(address, edge, roots.clone(), &subscriber_token, delivery).await?;
        let independent = if delivery == DataV1Delivery::Reliable {
            let execution = execution_rx.recv().await.context("native runtime control")?;
            let owners = ReliableOwners::observe(
                execution,
                ConnectionId::from_bytes(predecessor),
                subscriber_connection,
            )
            .await?;
            let independent_token = sign("carol", 60)?.token;
            let second =
                open_subscriber(address, edge, roots.clone(), &independent_token, delivery).await?;
            ensure!(second.2.1.source == offer.1.source && second.2.1.branch != offer.1.branch);
            Some((second, owners))
        } else {
            None
        };
        const FRAGMENT_BYTES: usize = pulsebeam_proto::data_record::FRAGMENT_BYTES;
        let bytes = if delivery == DataV1Delivery::Reliable {
            let oversized = [0; transport::UDP_PAYLOAD_BYTES as usize];
            ensure!(
                client
                    .offer_data(std::num::NonZeroU16::MIN, &oversized)
                    .await?
                    == Err(DatagramAdmission::Size),
                "a DATA payload at the UDP MTU leaves no room for QUIC and binding headers"
            );
            data_record(1, 0, 2, FRAGMENT_BYTES + 1, &[b'a'; FRAGMENT_BYTES])?
        } else {
            let payload = b"first DATA unit";
            data_record(1, 0, 1, payload.len(), payload)?
        };
        client.send_data(std::num::NonZeroU16::MIN, &bytes).await?;
        subscriber.receive_data(2, &bytes).await?;
        let second_record = if let Some(((mut independent, mut independent_control, independent_offer, _), owners)) = independent {
            independent.receive_data(2, &bytes).await?;
            let repair = data_record(1, 1, 2, FRAGMENT_BYTES + 1, b"b")?;
            confirm_reliable_delivery(
                &mut subscriber,
                &mut subscription_control,
                &mut client,
                &mut control,
                offer,
                &repair,
                &owners,
            )
            .await?;
            reject_reliable_expectation(
                &mut independent,
                &mut independent_control,
                &mut client,
                &mut control,
                independent_offer,
            )
            .await?;
            repair
        } else {
            let payload = b"DATA after skipped unit 2";
            let third = data_record(3, 0, 1, payload.len(), payload)?;
            client.send_data(std::num::NonZeroU16::MIN, &third).await?;
            subscriber.receive_data(2, &third).await?;
            third
        };
        use pulsebeam_proto::state as wire;
        let retire = codec::encode_quic_client(&wire::ClientStateBatch {
            records: vec![wire::ClientStateRecord {
                owned: 1,
                desired: Some(wire::DesiredState {
                    revision: 2,
                    value: Some(wire::desired_state::Value::Absent(true)),
                }),
                execution: None,
            }],
            ..Default::default()
        })
        .map_err(|error| anyhow::anyhow!("DATA retirement: {error:?}"))?;
        client
            .send(&mut control, Kind::ClientState, &retire, Phase::Admitted)
            .await?;
        loop {
            let frame = client
                .receive(&mut control, Kind::ServerState, Phase::Admitted)
                .await?;
            let batch = codec::decode_quic_server(&frame.body)
                .map_err(|error| anyhow::anyhow!("DATA retirement state: {error:?}"))?;
            if batch.records.iter().any(|record| {
                matches!(
                    record.key.as_ref().and_then(|key| key.key.as_ref()),
                    Some(wire::resource_key::Key::Owned(1))
                ) && record.confirmed.as_ref().is_some_and(|state| {
                    matches!(state.value, Some(wire::confirmed_state::Value::Absent(_)))
                        && state.evaluated_revision == 2
                })
            }) {
                break;
            }
        }
        let payload = b"fresh DATA on retired binding";
        let retired_packet = data_record(6, 0, 1, payload.len(), payload)?;
        client
            .send_data(std::num::NonZeroU16::MIN, &retired_packet)
            .await?;
        let body = Renew {
            revision: NonZeroU64::MIN,
            token: &renewal,
        }
        .encode()
        .map_err(|e| anyhow::anyhow!("encoding renewal: {e:?}"))?;
        client
            .send(&mut control, Kind::Renew, &body, Phase::Admitted)
            .await?;
        let result = client
            .receive(&mut control, Kind::RenewResult, Phase::Admitted)
            .await?;
        let result = RenewResult::decode(&result.body)
            .map_err(|e| anyhow::anyhow!("renewal response: {e:?}"))?;
        let lease = result.accepted.context("renewal accepted")?;
        ensure!(
            result.request == NonZeroU64::MIN
                && lease.revision.get() == 2
                && lease.expires_unix_seconds.get() == now.saturating_add(120)
        );
        // Retirement cannot recall already submitted datagrams. A reliable
        // repair may leave a second copy of an earlier fragment on the wire.
        if let Ok(result) = pulsebeam_runtime::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Err(error) = subscriber
                    .receive_data_matching(2, |payload| {
                        delivery == DataV1Delivery::Reliable
                            && (payload == bytes || payload == second_record)
                    })
                    .await
                {
                    return Err::<(), _>(error.context("unexpected DATA after retirement"));
                }
            }
        })
        .await
        {
            result?;
        }
        let issued = issue(address, &renewal, Some((&owner, &successor))).await?;
        ensure!(
            issued.owner == owner,
            "continuation must not mint a fresh owner proof"
        );
        let mut next = Client::new(edge, roots, &issued).await?;
        let (accepted, mut next_control) = next
            .admit(Admit {
                fabric: LEGACY_FABRIC_OFFER,
                attempt: NonZeroU64::new(2).context("valid attempt")?,
                room: Some("stage"),
                owner: &owner,
                token: &renewal,
                successor: Some(&successor),
            })
            .await?;
        ensure!(accepted.connection != predecessor && accepted.room.as_deref() == Some("stage"));
        // Replacement retires output even when the predecessor has not yet
        // noticed the loss of its association. It must not renew again.
        if !client.transport.connection().is_closing() {
            let stale = Renew {
                revision: NonZeroU64::new(2).context("valid renewal")?,
                token: &renewal,
            }
            .encode()
            .map_err(|error| anyhow::anyhow!("encoding predecessor renewal: {error:?}"))?;
            client.send(&mut control, Kind::Renew, &stale, Phase::Admitted).await?;
            match pulsebeam_runtime::time::timeout(
                Duration::from_secs(1),
                client.receive(&mut control, Kind::RenewResult, Phase::Admitted),
            ).await {
                Ok(Ok(_)) => anyhow::bail!("superseded association answered renewal"),
                Ok(Err(error)) if !client.transport.connection().is_closing() => return Err(error),
                _ => {}
            }
        }
        next.send(&mut next_control, Kind::Close, &[], Phase::Admitted)
            .await?;
        pulsebeam_runtime::time::timeout(Duration::from_secs(3), async {
            while !next.transport.connection().is_closed() {
                next.progress().await?;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
        .context("successor did not finish QUIC close")??;
        Ok(())
    }
    .await;
    shutdown.cancel();
    node.await??;
    result
}
