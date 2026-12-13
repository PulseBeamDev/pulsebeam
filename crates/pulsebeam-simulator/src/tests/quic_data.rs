use std::{
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use pulsebeam::node::{IceTcpConfig, NodeBuilder};
use pulsebeam_agent_quic::{
    fabric::packet::MAX_PACKET_BYTES,
    transport::{self, DatagramAdmission},
};
use pulsebeam_core::auth::{
    DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID, KeyRegistry,
    KeyRegistryEntry,
};
use pulsebeam_proto::native_quic;
use pulsebeam_runtime::{
    net::tcp::TcpListener,
    rand::{self, SeedableRng},
    sync::CancellationToken,
};

#[test]
fn quic_descriptor_h264_preserves_selection_and_order() {
    run_media_witness(|_| Scenario::DescriptorH264);
}

pub(super) fn run_topics() {
    run_media_witness(|host| Scenario::Topics { host });
}

#[test]
fn lite_opus_uses_negotiated_rtp_binding_and_timing() {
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
    let mut sim = crate::tests::common::network(0, Duration::from_secs(25))
        .hosts([host])
        .expect("valid simulation topology");
    sim.start(host, async {
        witness(Scenario::FailedPath).await?;
        Ok(())
    })
    .expect("register simulation host");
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
fn lite_opus_exchanges_with_webrtc_encoded_endpoints() {
    run_media_witness(|host| Scenario::MixedOpus {
        host,
        contention: false,
    });
}

#[test]
fn lite_mixed_keeps_control_media_and_reliable_data_progressing() {
    run_media_witness(|host| Scenario::MixedOpus {
        host,
        contention: true,
    });
}

#[test]
fn lite_h264_exchanges_with_webrtc_encoded_endpoints() {
    run_media_witness(|host| Scenario::MixedH264 {
        host,
        cross_shard: true,
    });
}

#[test]
fn lite_h264_same_shard() {
    run_media_witness(|host| Scenario::MixedH264 {
        host,
        cross_shard: false,
    });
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
    run_media_witness(|host| Scenario::DdVideoTargets {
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
    run_media_witness(|_| Scenario::WholeVp9);
}

#[test]
fn quic_whole_stock_av1_with_dd_decodes() {
    run_media_witness(|host| Scenario::StockAv1Whole { host });
}

fn prove_target_switches(graph: dd_video::Graph) {
    run_media_witness(|host| Scenario::DdVideoTargets {
        host,
        graph,
        cross_shard: false,
    });
}

fn run_media_witness(scenario: impl FnOnce(std::net::IpAddr) -> Scenario) {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let scenario = scenario(host);
    let (stop, timeout) = match scenario {
        Scenario::MixedH264 { .. }
        | Scenario::MixedOpus { .. }
        | Scenario::Topics { .. }
        | Scenario::DescriptorH264 => (10, 10),
        _ => (100, 15),
    };
    let mut sim = crate::tests::common::network(0, Duration::from_secs(stop))
        .hosts([host])
        .expect("valid simulation topology");
    sim.start(host, async move {
        witness(scenario).await?;
        Ok(())
    })
    .expect("register simulation host");
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(timeout))
        .expect("media delivery");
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
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let server = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let viewer = pulsebeam_runtime::testing::test_host_ip("192.168.250.104");
    let (publish, publication) = oneshot::channel();
    let (begin, begun) = oneshot::channel();
    let (finish, finished) = oneshot::channel();
    let budget = Duration::from_secs(budget_secs);
    let mut sim = crate::tests::common::network(seed, budget)
        .hosts([server, viewer])
        .expect("valid simulation topology");
    sim.start(server, async move {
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
    })
    .expect("register simulation host");
    sim.start(viewer, async move {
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
    })
    .expect("register simulation host");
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

use super::http_client::sim_placement;

fn sim_quic_agent(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
) -> Result<pulsebeam_agent_quic::executor::host::Agent> {
    sim_quic_agent_with_placement(address, edge.ip(), token, sim_placement)
}

fn sim_quic_agent_with_placement<F, Fut>(
    address: SocketAddr,
    local: std::net::IpAddr,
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
    )
    .map_err(|error| anyhow::anyhow!("QUIC Agent startup: {error:?}"))?
    .with_sim_http(placement))
}

async fn failed_path_exchange(address: SocketAddr, edge: SocketAddr, token: &str) -> Result<()> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind, PublicationIntent};
    use pulsebeam_sim_net::net::UdpSocket;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    let proxy = Rc::new(UdpSocket::bind(SocketAddr::new(edge.ip(), 0)).await?);
    let proxy_address = proxy.local_addr()?;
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
    let mut agent = sim_quic_agent_with_placement(address, edge.ip(), token, move |request| {
        let seen = seen.clone();
        async move {
            if request.method != pulsebeam_agent_core::HttpMethod::Post {
                return sim_placement(request).await;
            }
            let inputs: native_quic::Create = serde_json::from_slice(&request.body).ok()?;
            let mut response = sim_placement(request).await?;
            if response.status != 201 {
                return Some(response);
            }
            if inputs.successor_receipt.is_some() {
                seen.set(seen.get().saturating_add(1));
            } else {
                let mut bootstrap: native_quic::Bootstrap =
                    serde_json::from_slice(&response.body).ok()?;
                bootstrap.endpoints = vec![proxy_address];
                response.body = serde_json::to_vec(&bootstrap).ok()?;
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
    let stale = held.take().context("held old-path packet")?;
    proxy.send_to(&stale, edge).await?;
    // Allow the shard to process the old packet while the replacement remains live.
    pulsebeam_runtime::time::sleep(Duration::from_millis(20)).await;
    ensure!(agent.opus_publication_id("voice") == Some(replacement.as_str()));
    proxy_task.abort();
    let _ = proxy_task.await;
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

async fn descriptor_source(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
    viewer: &str,
) -> Result<()> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind, PublicationIntent};
    let (key, delta) = super::lite::video_samples()?;
    let mut publisher = sim_quic_agent(address, edge, token)?;
    publisher.enable_h264_dependency_descriptors("descriptor-camera")?;
    publisher.command(AgentCommand::ReplaceDesired(DesiredState {
        revision: 1,
        publications: vec![PublicationIntent {
            slot: "descriptor-camera".into(),
            track_id: "descriptor-camera".into(),
            kind: MediaKind::Video,
            active: true,
        }],
        ..Default::default()
    }))?;
    publisher.command(AgentCommand::Join("stage".into()))?;
    while publisher
        .rtp_publication(MediaKind::Video, "descriptor-camera")
        .is_none()
    {
        publisher
            .turn()
            .await
            .map_err(|error| anyhow::anyhow!("DD publication: {error:?}"))?;
    }
    let mut receiver = sim_quic_agent(address, edge, viewer)?;
    receiver.command(AgentCommand::Join("stage".into()))?;
    descriptor_h264_exchange(
        &mut publisher,
        receiver.with_raw_rtp(),
        edge.ip(),
        [&key.data, &delta.data],
    )
    .await
}

pub(super) mod dd_video;
pub(super) mod whole_video;

const SCREEN_TRACK: &str = "screen";

async fn connect_screen(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
) -> Result<(pulsebeam_agent_quic::executor::host::Agent, String)> {
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind, PublicationIntent};
    let mut agent = sim_quic_agent(address, edge, token)?;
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
    use pulsebeam_agent_core::media::{
        H264, PacketBudget,
        descriptor::{
            DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate, Publisher,
            TemplateDependencyStructure,
        },
        jitter,
        units::{Codec, Depacketizer, Dependency, Event},
    };
    use pulsebeam_agent_core::{AgentCommand, DesiredState, MediaKind};
    use pulsebeam_agent_quic::{
        data_bindings::FabricOffer,
        executor::{
            host::H264SendError,
            rtp::{Receive, SendPacket, SendPacketError},
        },
        fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile, WireError},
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
        H264::new(PacketBudget::new(1164).context("DD RTP budget")?).context("H.264 budget")?;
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
    let mut describe = Publisher::new(0);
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
                    publisher.send_rtp(&source, SendPacket::new(&packet, &[]))
                        == Err(SendPacketError::Invalid(WireError::RequiredFeature))
                );
            }
            let dd = describe
                .write(&packet, packet.first.then_some(&facts))
                .map_err(|error| anyhow::anyhow!("DD write: {error:?}"))?;
            let extensions = [Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: dd.as_bytes(),
            }];
            let header = Header {
                profile: Profile::H264,
                marker: packet.marker,
                sequence,
                timestamp,
            };
            let source_dd = source_dd_reader
                .read(dd.as_bytes())
                .map_err(|error| anyhow::anyhow!("source DD: {error:?}"))?;
            let send = async {
                loop {
                    match publisher.send_rtp(&source, SendPacket::new(&packet, &extensions)) {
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

struct SpatialVp9Bandwidth {
    server: std::net::IpAddr,
    companion: SpatialCompanion,
    publish: tokio::sync::oneshot::Sender<(SocketAddr, String, Option<String>)>,
    begun: tokio::sync::oneshot::Receiver<()>,
    finished: tokio::sync::oneshot::Receiver<()>,
}

enum Scenario {
    Topics {
        host: std::net::IpAddr,
    },
    DescriptorH264,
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

async fn witness(scenario: Scenario) -> Result<()> {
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
    let sign = |participant, lifetime| {
        pulsebeam_server::sign_participant_token(
            &key,
            &grants,
            participant,
            now.saturating_add(lifetime),
        )
    };
    let credential = sign("alice", 60)?.token;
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
    let shards = if matches!(
        scenario,
        Scenario::Topics { .. }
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
        .workers(shards)
        .room_partition_size(1)
        .round_robin_rooms();
    let builder = if matches!(
        scenario,
        Scenario::Opus
            | Scenario::MixedOpus { .. }
            | Scenario::MixedH264 { .. }
            | Scenario::Topics { .. }
    ) {
        builder
    } else {
        builder.with_native_quic()
    };
    let mut node = pulsebeam_runtime::task::spawn_local(builder.run(shutdown.clone()));
    pulsebeam_runtime::select! {
        notification = ready.recv() => ensure!(notification.is_some(), "node stopped before startup"),
        result = &mut node => anyhow::bail!("node stopped before startup: {result:?}"),
    }
    let result = async {
        if let Scenario::SpatialVp9Bandwidth(witness) = scenario {
            let SpatialVp9Bandwidth { server, companion, publish, begun, finished } = *witness;
            let edge = SocketAddr::new(server, edge.port());
            let other = if matches!(companion, SpatialCompanion::Layered) {
                Some(dd_video::connect_publisher(address, edge.ip(), edge, &subscriber_token).await?)
            } else {
                None
            };
            let screen = if matches!(companion, SpatialCompanion::Screen) {
                Some(connect_screen(address, edge, &subscriber_token).await?)
            } else {
                None
            };
            let (mut publisher, source) = dd_video::connect_publisher(address, edge.ip(), edge, &credential).await?;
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
                whole_video::Capture::Vp9, edge.ip(), [endpoint; 2], &credential, &subscriber_token,
            ).await;
        }
        if let Scenario::StockAv1Whole { host } = scenario {
            let host = super::common::native::NativeHost::bind(host)?;
            let mut receiver = sim_quic_agent(address, edge, &subscriber_token)?;
            return super::native_state::av1::prove_stock_av1_dd_to_quic(host, address, &mut receiver).await;
        }
        if let Scenario::DdVideoTargets { host, graph, .. } = scenario {
            use super::native_state::spatial_vp9::Check;
            if !matches!(graph, dd_video::Graph::InterLayer | dd_video::Graph::Independent) {
                let endpoint = whole_video::Endpoint { placement: address, edge };
                return dd_video::prove_projected_video(
                    graph, edge.ip(), [endpoint; 2], &credential, &subscriber_token,
                ).await;
            }
            let (mut publisher, source) = dd_video::connect_dd_publisher(address, edge.ip(), edge, &credential, graph.codec()).await?;
            let host = super::common::native::NativeHost::bind(host)?;
            let (begin, begun) = tokio::sync::oneshot::channel();
            let send = async {
                begun.await.context("VP9 receiver stopped before replay")?;
                dd_video::replay_graph(&mut publisher, &source, graph).await
            };
            let check = Check::HeightChanges { sustained: matches!(graph, dd_video::Graph::InterLayer) };
            let receive = super::native_state::spatial_vp9::receive(address, host, source.publication_id(), check,
                || begin.send(()).map_err(|()| anyhow::anyhow!("VP9 replay stopped")));
            return pulsebeam_runtime::select! { result = receive => result, result = send => result };
        }
        if let Scenario::SpatialVp9 { target } = scenario {
            return dd_video::exchange(
                address,
                edge,
                &credential,
                &subscriber_token,
                target,
            )
            .await;
        }
        if let Scenario::Topics { host } = scenario {
            return super::lite::topic_exchange(address, host, &credential, &subscriber_token).await;
        }
        if let Scenario::MixedOpus { host, contention } = scenario {
            return super::lite::mixed_opus_exchange(
                address,
                host,
                &credential,
                &subscriber_token,
                contention,
            )
            .await;
        }
        if let Scenario::DescriptorH264 = scenario {
            return descriptor_source(address,edge,&credential,&subscriber_token).await;
        }
        if let Scenario::MixedH264 { host, cross_shard } = scenario {
            let native_receiver = (!cross_shard)
                .then(|| sign("native-viewer", 60))
                .transpose()?;
            return super::lite::h264_exchange(
                address,
                host,
                &credential,
                &subscriber_token,
                native_receiver.as_ref().map(|signed| signed.token.as_str()),
            )
            .await;
        }
        if let Scenario::FailedPath = scenario {
            return failed_path_exchange(address, edge, &credential).await;
        }
        super::lite::opus_exchange(address, &credential, &subscriber_token).await
    }
    .await;
    shutdown.cancel();
    node.await??;
    result
}
