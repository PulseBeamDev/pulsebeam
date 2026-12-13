use std::{
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use pulsebeam::node::{IceTcpConfig, NodeBuilder};
use pulsebeam_agent_quic::transport::{self, DatagramAdmission};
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
fn lite_descriptor_h264_preserves_selection_and_order() {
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
fn lite_whole_vp9_preserves_encoded_units() {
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
    pulsebeam_agent_core::RtpSource::stock(publication_id.into(), "stage".into(), mime)
        .expect("stock native codec format")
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

async fn descriptor_source(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
    viewer: &str,
) -> Result<()> {
    use super::lite;
    use pulsebeam_agent_core::{
        DesiredState, LiteResource, MediaKind, MediaSlot, PublicationIntent,
    };
    use pulsebeam_agent_lite::{
        bindings::{Forwarding, RtpExtension, RtpPayload, WriteError},
        media::{
            H264, PacketBudget,
            descriptor::{
                DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate, Publisher,
                TemplateDependencyStructure, WEBRTC_URI,
            },
            units::{Codec, Dependency, Event},
        },
    };
    use pulsebeam_runtime::time::{Instant, timeout};
    const TRACK: &str = "descriptor-camera";
    let (keyframe, delta) = lite::video_samples(640, 360)?;
    let intent = DesiredState {
        revision: 2,
        connected: true,
        publications: vec![PublicationIntent {
            slot: TRACK.into(),
            track_id: TRACK.into(),
            kind: MediaKind::Video,
            active: true,
        }],
        ..Default::default()
    };
    let mut publisher = lite::join_at(
        address,
        edge.ip(),
        token,
        "video/h264",
        Forwarding::DescriptorRequired,
        intent,
    )
    .await?;
    let (source, id, _) = lite::installed(
        &mut publisher,
        &LiteResource::MediaPublication(MediaSlot::LocalVideo(TRACK.into())),
    )
    .await?;
    let mut desired = DesiredState {
        revision: 2,
        connected: true,
        video: vec![pulsebeam_agent_core::VideoSubscription {
            decode_target: Some(0),
            ..pinned_video(id.clone())
        }],
        rtp_sources: vec![stage_rtp_source(&id, "video/h264")],
        ..Default::default()
    };
    let mut receiver = lite::join_at(
        address,
        edge.ip(),
        viewer,
        "video/h264",
        Forwarding::Whole,
        desired.clone(),
    )
    .await?;
    let (binding, observed, _) =
        lite::installed(&mut receiver, &LiteResource::VideoSubscription(0)).await?;
    ensure!(observed == id);
    let mut reader = packet_client::Encoded::new(binding, Codec::H264);
    let mut descriptors = pulsebeam_agent_lite::media::descriptor::Reader::new();
    let mut lossy = packet_client::Ordered::new(binding);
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
    let mut sequence = 0;
    let mut last: Option<u64> = None;
    let mut missing = None;
    let (mut frame_offset, mut timestamp_offset) = (None, None);
    for (data, facts) in [
        (&keyframe.data, key),
        (&keyframe.data, second_key),
        (&keyframe.data, omitted),
        (&delta.data, dependent),
    ] {
        let frame = facts.frame_number;
        if frame == 1 {
            lite::select_video(&mut receiver, &mut desired, 1, 2).await?;
            missing = last.and_then(|position| position.checked_add(1));
        }
        let timestamp = 9000 + u32::from(frame) * 3000;
        let packets = H264::new(PacketBudget::new(1100).context("DD packet budget")?)
            .context("H.264 budget")?
            .packetize(sequence, timestamp, data.clone())
            .map_err(|error| anyhow::anyhow!("DD packetize: {error:?}"))?;
        let mut expected = Vec::new();
        for packet in packets {
            let dd = describe
                .write(&packet, packet.first.then_some(&facts))
                .map_err(|error| anyhow::anyhow!("DD write: {error:?}"))?;
            let mut payload = RtpPayload {
                timestamp,
                marker: packet.marker,
                extensions: Vec::new(),
                payload: packet.payload.into(),
            };
            if sequence == 0 {
                let sender = publisher.bindings_mut()?.sender(source);
                ensure!(sender.payload_budget(&[]).is_none());
                let rejected = sender
                    .submit(Instant::now().into(), payload.clone())
                    .unwrap_err();
                ensure!(rejected.reason == WriteError::InvalidRtp && rejected.packet == payload);
            }
            payload.extensions.push(RtpExtension {
                uri: WEBRTC_URI.into(),
                value: dd.as_bytes().to_vec().into(),
            });
            ensure!(
                publisher
                    .bindings_mut()?
                    .sender(source)
                    .payload_budget(&payload.extensions)
                    .is_some_and(|limit| payload.payload.len() <= limit)
            );
            expected.push(payload.payload.clone());
            lite::submit(&mut publisher, source, payload).await?;
            sequence += 1;
        }
        if frame == 2 {
            continue;
        }
        let mut withheld = None;
        let receive = async {
            // The target switch preserves RTP continuity. Only the second
            // consumer withholds one primary and should observe a gap.
            let event = lite::encoded_with(&mut receiver, &mut reader, |primary| {
                ensure!(primary.scope == binding);
                if Some(primary.packet.position) == missing {
                    ensure!(withheld.replace(primary.packet.clone()).is_none());
                } else {
                    ensure!(matches!(
                        lossy.push(Instant::now().into(), primary),
                        pulsebeam_agent_lite::jitter::Push::Queued
                    ));
                }
                Ok(())
            })
            .await?;
            let Event::Unit(unit) = event else {
                anyhow::bail!("incomplete DD frame {frame}")
            };
            anyhow::Ok(unit)
        };
        let unit = pulsebeam_runtime::select! {
            result = lite::drive(&mut publisher) => return result,
            result = timeout(Duration::from_secs(2),receive) => result.with_context(||format!("DD delivery deadline for frame {frame}"))??,
        };
        ensure!(
            unit.source == binding && unit.data == *data,
            "wrong unit for {frame}"
        );
        ensure!(
            unit.last_sequence.checked_sub(unit.first_sequence)
                == u64::try_from(expected.len())?.checked_sub(1)
        );
        if frame <= 1 {
            ensure!(expected.len() > 1);
        }
        if let Some(previous) = last {
            ensure!(unit.first_sequence == previous + 1);
        }
        for (position, payload) in (unit.first_sequence..=unit.last_sequence).zip(expected) {
            let released = lossy
                .poll(Instant::now().into())
                .map_err(|_| anyhow::anyhow!("clock regression"))?;
            let packet = match released {
                Some(packet_client::Released::Packet {
                    sequence, input, ..
                }) => {
                    ensure!(sequence == position && missing != Some(sequence));
                    input.packet
                }
                Some(packet_client::Released::Gap { sequence, .. }) => {
                    ensure!(missing == Some(position) && sequence == (position..position + 1));
                    withheld
                        .take()
                        .context("no matching packet at the healthy reader")?
                }
                None => anyhow::bail!("no release for position {position}"),
            };
            let dd = packet
                .extensions
                .iter()
                .find(|ext| ext.uri.as_ref() == WEBRTC_URI)
                .context("missing projected DD")?;
            let parsed = descriptors
                .read(&dd.value)
                .map_err(|error| anyhow::anyhow!("projected DD: {error:?}"))?;
            let first = position == unit.first_sequence;
            let end = position == unit.last_sequence;
            ensure!(packet.payload == payload && packet.header.marker == end);
            ensure!(parsed.start_of_frame == first && parsed.end_of_frame == end);
            ensure!(parsed.frame_dependencies == facts.frame_dependencies);
            ensure!(descriptors.active_decode_targets() == if frame == 0 { 0b01 } else { 0b10 });
            let offset = parsed.frame_number.wrapping_sub(frame);
            ensure!(*frame_offset.get_or_insert(offset) == offset);
        }
        last = Some(unit.last_sequence);
        let time = unit.rtp_time.context("RTP presentation time")?;
        let offset = time.wrapping_sub(u64::from(timestamp)) & u64::from(u32::MAX);
        ensure!(*timestamp_offset.get_or_insert(offset) == offset);
        let Dependency::Parsed(parsed) = unit.dependency else {
            anyhow::bail!("DD facts did not survive depacketization");
        };
        let offset = parsed.frame_number.wrapping_sub(frame);
        ensure!(parsed.start_of_frame && frame_offset == Some(offset));
        ensure!(
            parsed.frame_dependencies == facts.frame_dependencies
                && parsed.attached_structure == facts.attached_structure
        );
        ensure!(publisher.bindings()?.authorizes(source));
    }
    lite::leave(&mut receiver).await?;
    lite::leave(&mut publisher).await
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
            | Scenario::DescriptorH264
            | Scenario::WholeVp9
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
