use std::{
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use pulsebeam::node::{IceTcpConfig, NodeBuilder};
use pulsebeam_core::auth::{
    DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID, KeyRegistry,
    KeyRegistryEntry,
};
use pulsebeam_runtime::{
    net::tcp::TcpListener,
    rand::{self, SeedableRng},
    sync::CancellationToken,
};

#[test]
fn native_descriptor_h264_preserves_selection_and_order() {
    run_media_witness(|_| Scenario::DescriptorH264);
}

pub(super) fn run_topics() {
    run_media_witness(|host| Scenario::Topics { host });
}

#[test]
fn native_opus_uses_negotiated_rtp_binding_and_timing() {
    run_media_witness(|_| Scenario::Opus);
}

#[test]
fn native_opus_matches_opaque_across_workers() {
    run_media_witness(|_| Scenario::PairedAudio);
}

#[test]
fn native_mobility_replaces_failed_path_using_authenticated_placement() {
    run_media_witness(|_| Scenario::FailedPath);
}

#[test]
#[ignore = "collected by the admission refinement gate"]
fn native_install_witness() -> Result<()> {
    super::common::publish_install_witness(|| {
        native_mobility_replaces_failed_path_using_authenticated_placement();
        Ok(serde_json::json!({ "carrier": "native" }))
    })
}

#[test]
fn native_opus_exchanges_with_webrtc_encoded_endpoints() {
    run_media_witness(|host| Scenario::MixedOpus {
        host,
        contention: false,
    });
}

#[test]
fn native_mixed_keeps_control_media_and_reliable_data_progressing() {
    run_media_witness(|host| Scenario::MixedOpus {
        host,
        contention: true,
    });
}

#[test]
fn native_h264_exchanges_with_webrtc_encoded_endpoints() {
    run_media_witness(|host| Scenario::MixedH264 {
        host,
        cross_worker: true,
    });
}

#[test]
fn native_level_four_screen_decodes_across_workers() {
    run_media_witness(|_| Scenario::ScreenH264);
}

#[test]
fn native_h264_same_worker() {
    run_media_witness(|host| Scenario::MixedH264 {
        host,
        cross_worker: false,
    });
}

#[test]
fn native_single_encoding_vp9_spatial_targets_reach_live_receivers() {
    for target in [0, 2] {
        run_media_witness(|_| Scenario::SpatialVp9 { target });
    }
}

#[test]
#[allow(clippy::expect_used, reason = "simulated VP9 receiver must complete")]
fn native_spatial_vp9_webrtc_receiver_switches_height_on_one_subscription() {
    prove_target_switches(dd_video::Graph::InterLayer);
}

#[test]
fn native_independent_vp9_targets_decode_and_switch_on_one_subscription() {
    prove_target_switches(dd_video::Graph::Independent);
}

#[test]
fn native_temporal_vp9_targets_change_webrtc_decode_cadence() {
    prove_target_switches(dd_video::Graph::Temporal);
}

#[test]
fn native_vp9_replaces_dependency_structure_on_one_binding() {
    prove_target_switches(dd_video::Graph::TemporalReplacement);
}

#[test]
fn native_temporal_h264_targets_change_webrtc_decode_cadence() {
    prove_target_switches(dd_video::Graph::H264Temporal);
}

#[test]
fn native_temporal_vp8_targets_change_webrtc_decode_cadence() {
    prove_target_switches(dd_video::Graph::Vp8Temporal);
}

#[test]
fn native_temporal_av1_targets_change_webrtc_decode_cadence() {
    prove_target_switches(dd_video::Graph::Av1Temporal);
}

#[test]
fn native_spatial_av1_targets_decode_complete_pictures() {
    prove_target_switches(dd_video::Graph::Av1Spatial);
}

#[test]
fn native_spatial_av1_targets_decode_complete_pictures_across_workers() {
    prove_cross_worker_target_switches(dd_video::Graph::Av1Spatial);
}

#[test]
fn native_temporal_targets_change_webrtc_decode_cadence_across_workers() {
    for graph in [
        Graph::H264Temporal,
        Graph::Vp8Temporal,
        Graph::Temporal,
        Graph::Av1Temporal,
    ] {
        prove_cross_worker_target_switches(graph);
    }
}

fn prove_cross_worker_target_switches(graph: dd_video::Graph) {
    let split = || pulsebeam::sim_metrics::routing_counter("direct_match_split_owners");
    let before = split();
    run_media_witness(|host| Scenario::DdVideoTargets {
        host,
        graph,
        cross_worker: true,
    });
    assert!(
        split() > before,
        "{:?} match did not cross a worker boundary",
        graph.codec(),
    );
}

#[test]
fn native_key_picture_av1_targets_decode_complete_pictures() {
    prove_target_switches(dd_video::Graph::Av1KeyPicture);
}

#[test]
fn native_key_picture_vp9_targets_decode_complete_pictures() {
    prove_target_switches(dd_video::Graph::Vp9KeyPicture);
}

#[test]
fn native_whole_vp8_preserves_encoded_units() {
    run_media_witness(|_| Scenario::WholeVideo(whole_video::Capture::Vp8));
}

#[test]
fn native_whole_vp9_preserves_encoded_units() {
    run_media_witness(|_| Scenario::WholeVideo(whole_video::Capture::Vp9));
}

#[test]
fn native_whole_stock_av1_with_dd_decodes() {
    run_media_witness(|host| Scenario::StockVideo {
        host,
        codec: pulsebeam_agent_core::media::units::Codec::Av1,
    });
}

#[test]
fn native_stock_vp9_base_recovers_after_loss() {
    run_media_witness(|host| Scenario::StockVideo {
        host,
        codec: pulsebeam_agent_core::media::units::Codec::Vp9,
    });
}

#[test]
fn native_temporal_video_to_webrtc_recovers_after_loss() {
    for graph in [Graph::Temporal, Graph::Av1Temporal] {
        run_media_witness(|host| Scenario::WebRtcRecovery { host, graph });
    }
}

fn prove_target_switches(graph: dd_video::Graph) {
    run_media_witness(|host| Scenario::DdVideoTargets {
        host,
        graph,
        cross_worker: false,
    });
}

fn media_seed(default: u64) -> u64 {
    let seed = crate::seed::selected(default);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    seed
}

fn run_media_witness(scenario: impl FnOnce(std::net::IpAddr) -> Scenario) {
    let seed = media_seed(0);
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let scenario = scenario(host);
    let network = |seconds| super::common::network(seed, Duration::from_secs(seconds));
    let (config, timeout) = match scenario {
        Scenario::Opus
        | Scenario::PairedAudio
        | Scenario::PairedVideo(..)
        | Scenario::SpatialVp9 { .. } => (
            pulsebeam_sim_net::Config {
                seed,
                ..Default::default()
            },
            10,
        ),
        Scenario::FailedPath => (network(25), 10),
        Scenario::MixedH264 { .. }
        | Scenario::MixedOpus { .. }
        | Scenario::Topics { .. }
        | Scenario::DescriptorH264 => (network(10), 10),
        _ => (network(100), 15),
    };
    let mut sim = config.hosts([host]).expect("valid simulation topology");
    let replay = Box::pin(witness(scenario));
    sim.start(host, async move {
        replay.await?;
        Ok(())
    })
    .expect("register simulation host");
    super::common::run_sim_or_timeout(&mut sim, Duration::from_secs(timeout))
        .expect("media delivery");
}

#[test]
#[allow(clippy::expect_used, reason = "simulated VP9 receiver must adapt")]
fn native_spatial_vp9_webrtc_receiver_adapts_to_bandwidth_across_workers() {
    run_spatial_vp9_downlink(42, |receiver_ip| {
        super::webrtc_state::spatial_vp9::Check::Bandwidth { receiver_ip }
    });
}

pub(super) fn run_spatial_vp9_downlink(
    budget_secs: u64,
    check: impl FnOnce(std::net::IpAddr) -> super::webrtc_state::spatial_vp9::Check + 'static,
) {
    run_spatial_vp9_receivers(budget_secs, SpatialCompanion::None, |ip, _| check(ip));
}

#[test]
fn native_spatial_vp9_webrtc_receiver_protects_both_floors() {
    run_spatial_vp9_receivers(75, SpatialCompanion::Layered, |receiver_ip, other| {
        super::webrtc_state::spatial_vp9::Check::Contention {
            receiver_ip,
            other: other.expect("second VP9 publication"),
        }
    });
}

#[test]
fn resizing_vp9_camera_preserves_full_size_h264_screen() {
    run_spatial_vp9_receivers(35, SpatialCompanion::Screen, |_, screen| {
        super::webrtc_state::spatial_vp9::Check::ResizeWithScreen {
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
    check: impl FnOnce(std::net::IpAddr, Option<String>) -> super::webrtc_state::spatial_vp9::Check
    + 'static,
) {
    use super::webrtc_state::spatial_vp9::receive;
    use tokio::sync::oneshot;

    let seed = media_seed(super::common::DEFAULT_SIM_SEED);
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
        let host = super::common::webrtc::WebRtcHost::bind(viewer)?;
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
    let split = || pulsebeam::sim_metrics::routing_counter("direct_match_split_owners");
    let before = split();
    super::common::run_sim_or_timeout(&mut sim, budget).expect("VP9 RTC bandwidth adaptation");
    assert!(
        split() > before,
        "VP9 match did not cross a worker boundary"
    );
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
use dd_video::{Graph, Replay};
pub(super) mod whole_video;

const SCREEN_TRACK: &str = "screen";

async fn replay_screen(
    agent: &mut native_fixture::Client,
    scope: pulsebeam_agent_native::bindings::MediaScope,
    start: pulsebeam_runtime::time::Instant,
) -> Result<()> {
    use super::native;
    use pulsebeam_agent_native::{
        bindings::RtpPayload,
        media::{H264, PacketBudget},
    };
    use pulsebeam_runtime::time::{Instant, timeout_at};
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
    let mut refresh = false;
    let mtu = agent
        .bindings_mut()?
        .sender(scope)
        .payload_budget(&[])
        .context("screen payload budget")?;
    let packetizer = H264::new(PacketBudget::new(mtu.min(1024)).context("screen budget")?)
        .context("screen packetizer")?;
    loop {
        if std::mem::take(&mut refresh) && index != 0 {
            index = 0;
            epoch = Instant::now();
        }
        let Some(frame) = frames.get(index) else {
            native::refresh(agent, scope).await?;
            refresh = true;
            continue;
        };
        let at = epoch + Duration::from_micros(times[index] - times[0]);
        if Instant::now() < at
            && let Ok(result) = timeout_at(at, native::refresh(agent, scope)).await
        {
            result?;
            refresh = true;
            continue;
        }
        let ticks = at.saturating_duration_since(start).as_micros() * 90 / 1000;
        let timestamp = (9000 + u32::try_from(ticks)?).max(previous_timestamp + 1);
        for packet in packetizer
            .packetize(0, timestamp, frame.to_vec())
            .map_err(|error| anyhow::anyhow!("screen packetize {error:?}"))?
        {
            refresh |= native::submit(
                agent,
                scope,
                RtpPayload {
                    timestamp,
                    marker: packet.marker,
                    extensions: vec![],
                    payload: packet.payload.into(),
                },
            )
            .await?;
        }
        previous_timestamp = timestamp;
        index += 1;
    }
}

async fn descriptor_source(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
    viewer: &str,
) -> Result<()> {
    use super::native;
    use pulsebeam_agent_core::{
        DesiredState, MediaKind, MediaSlot, NativeResource, PublicationIntent,
    };
    use pulsebeam_agent_native::{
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
    let (keyframe, delta) = native::video_samples(640, 360)?;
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
    let mut publisher = native::join_at(
        address,
        edge.ip(),
        token,
        "video/h264",
        Forwarding::DescriptorRequired,
        intent,
    )
    .await?;
    let (source, id, _) = native::installed(
        &mut publisher,
        &NativeResource::MediaPublication(MediaSlot::LocalVideo(TRACK.into())),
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
    let mut receiver = native::join_at(
        address,
        edge.ip(),
        viewer,
        "video/h264",
        Forwarding::Whole,
        desired.clone(),
    )
    .await?;
    let (binding, observed, _) =
        native::installed(&mut receiver, &NativeResource::VideoSubscription(0)).await?;
    ensure!(observed == id);
    let mut reader = packet_client::Encoded::new(binding, Codec::H264);
    let mut descriptors = pulsebeam_agent_native::media::descriptor::Reader::new();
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
            native::select_video(&mut receiver, &mut desired, 1, 2).await?;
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
            native::submit(&mut publisher, source, payload).await?;
            sequence += 1;
        }
        if frame == 2 {
            continue;
        }
        let mut withheld = None;
        let receive = async {
            // The target switch preserves RTP continuity. Only the second
            // consumer withholds one primary and should observe a gap.
            let event = native::encoded_with(&mut receiver, &mut reader, |primary| {
                ensure!(primary.scope == binding);
                if Some(primary.packet.position) == missing {
                    ensure!(withheld.replace(primary.packet.clone()).is_none());
                } else {
                    ensure!(matches!(
                        lossy.push(Instant::now().into(), primary),
                        pulsebeam_agent_native::jitter::Push::Queued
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
            result = native::drive(&mut publisher) => return result,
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
    native::leave(&mut receiver).await?;
    native::leave(&mut publisher).await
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
    ScreenH264,
    SpatialVp9 {
        target: u32,
    },
    DdVideoTargets {
        host: std::net::IpAddr,
        graph: dd_video::Graph,
        cross_worker: bool,
    },
    WebRtcRecovery {
        host: std::net::IpAddr,
        graph: Graph,
    },
    StockVideo {
        codec: pulsebeam_agent_core::media::units::Codec,
        host: std::net::IpAddr,
    },
    WholeVideo(whole_video::Capture),
    SpatialVp9Bandwidth(Box<SpatialVp9Bandwidth>),
    Opus,
    PairedAudio,
    PairedVideo(bool, tokio::sync::oneshot::Sender<dd_video::paired::Trace>),
    FailedPath,
    MixedOpus {
        host: std::net::IpAddr,
        contention: bool,
    },
    MixedH264 {
        host: std::net::IpAddr,
        cross_worker: bool,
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
    let credential = sign("alice", 120)?.token;
    let subscriber_token = sign("bob", 120)?.token;
    let (notify, mut ready) = pulsebeam_runtime::sync::mpsc::channel(1);
    let shutdown = CancellationToken::new();
    let builder = NodeBuilder::new()
        .sim_utc_clock(crate::sim_unix_nanos)
        .local_addr(if rtc_address.is_some() {
            "0.0.0.0:8443".parse()?
        } else {
            edge
        })
        .advertise_bound_udp()
        .external_addrs(rtc_address.into_iter().collect())
        .ice_tcp(IceTcpConfig::Disabled)
        .rng(rand::Rng::seed_from_u64(crate::seed::selected(19)))
        .with_http_api_listener(http)
        .with_key_registry(keys)
        .with_sim_startup_notification(notify);
    let workers = if matches!(
        scenario,
        Scenario::Topics { .. }
            | Scenario::ScreenH264
            | Scenario::PairedAudio
            | Scenario::PairedVideo(..)
            | Scenario::MixedOpus { .. }
            | Scenario::SpatialVp9Bandwidth(_)
            | Scenario::DdVideoTargets {
                cross_worker: true,
                ..
            }
            | Scenario::MixedH264 {
                cross_worker: true,
                ..
            }
    ) {
        2
    } else {
        1
    };
    let builder = builder.workers(workers);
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
                Some(dd_video::publish(whole_video::Endpoint{placement:address,edge},edge.ip(),&subscriber_token,SCREEN_TRACK,whole_video::screen_format(),pulsebeam_agent_native::bindings::Forwarding::Whole).await?)
            } else {
                None
            };
            let (mut publisher, source) = dd_video::connect_publisher(address, edge.ip(), edge, &credential).await?;
            let other_id = other.as_ref().or(screen.as_ref()).map(|(_,source)|source.id.clone());
            publish.send((SocketAddr::new(server, address.port()), source.id.clone(), other_id))
                .map_err(|_| anyhow::anyhow!("VP9 viewer stopped before connecting"))?;
            begun.await.context("VP9 viewer stopped before subscribing")?;
            let start = pulsebeam_runtime::time::Instant::now();
            let compete = async move {
                if let Some((mut publisher, source)) = other {
                    dd_video::replay(&mut publisher, &source, Replay::Periodic(Graph::InterLayer, start + Duration::from_millis(13))).await
                } else if let Some((mut publisher, source)) = screen {
                    Box::pin(replay_screen(&mut publisher,source.scope, start)).await
                } else {
                    std::future::pending().await
                }
            };
            return pulsebeam_runtime::select! {
                result = finished => result.context("VP9 viewer stopped before completing"),
                result = dd_video::replay(&mut publisher, &source, Replay::Periodic(Graph::InterLayer, start)) => result,
                result = compete => result,
            };
        }
        if let Scenario::PairedVideo(custom, completed) = scenario {
            let trace = dd_video::paired::exchange(
                super::native::paired::Path::local(address, edge), &credential, &subscriber_token, dd_video::paired::SourceCase::Local(custom),
            ).await?;
            return completed.send(trace).map_err(|_| anyhow::anyhow!("video comparator closed"));
        }
        if let Scenario::ScreenH264 = scenario {
            return whole_video::level_four_screen(address, edge, &credential, &subscriber_token).await;
        }
        if let Scenario::WholeVideo(capture) = scenario {
            let endpoint = whole_video::Endpoint { placement: address, edge };
            return whole_video::prove_whole_video(
                capture, edge.ip(), [endpoint; 2], &credential, &subscriber_token,
            ).await;
        }
        if let Scenario::StockVideo { host, codec } = scenario {
            let host = super::common::webrtc::WebRtcHost::bind(host)?;
            return super::webrtc_state::av1::prove_stock_video_to_native(host, address, edge, &subscriber_token, codec).await;
        }
        if let Scenario::WebRtcRecovery { host, graph } = scenario {
            let codec = match graph {
                Graph::Temporal => "vp9",
                Graph::Av1Temporal => "av1",
                _ => anyhow::bail!("expected temporal graph"),
            };
            let (mut publisher, source) = dd_video::connect_dd_publisher(address, edge.ip(), edge, &credential, graph.codec()).await?;
            let host = super::common::webrtc::WebRtcHost::bind(host)?;
            let (begin, begun) = tokio::sync::oneshot::channel();
            let send = async {
                begun.await.context("receiver stopped before replay")?;
                dd_video::replay(&mut publisher, &source, Replay::Periodic(graph, pulsebeam_runtime::time::Instant::now())).await
            };
            let receive = super::webrtc_state::spatial_vp9::native_video_recovery(address, host, &source.id, codec,
                || begin.send(()).map_err(|()| anyhow::anyhow!("replay stopped")));
            return pulsebeam_runtime::select! { result = receive => result, result = send => result };
        }
        if let Scenario::DdVideoTargets { host, graph, .. } = scenario {
            use super::webrtc_state::spatial_vp9::Check;
            if !matches!(graph, dd_video::Graph::InterLayer | dd_video::Graph::Independent) {
                let endpoint = whole_video::Endpoint { placement: address, edge };
                return dd_video::prove_projected_video(
                    graph, edge.ip(), [endpoint; 2], &credential, &subscriber_token,
                ).await;
            }
            let (mut publisher, source) = dd_video::connect_dd_publisher(address, edge.ip(), edge, &credential, graph.codec()).await?;
            let host = super::common::webrtc::WebRtcHost::bind(host)?;
            let (begin, begun) = tokio::sync::oneshot::channel();
            let send = async {
                begun.await.context("VP9 receiver stopped before replay")?;
                dd_video::replay(&mut publisher, &source, Replay::Periodic(graph, pulsebeam_runtime::time::Instant::now())).await
            };
            let check = Check::HeightChanges { sustained: matches!(graph, dd_video::Graph::InterLayer) };
            let receive = super::webrtc_state::spatial_vp9::receive(address, host, &source.id, check,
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
            return super::native::topic_exchange(address, host, &credential, &subscriber_token).await;
        }
        if let Scenario::MixedOpus { host, contention } = scenario {
            return super::native::mixed_opus_exchange(
                address,
                host,
                &credential,
                &subscriber_token,
                &sign("native-listener", 120)?.token,
                contention,
            )
            .await;
        }
        if let Scenario::DescriptorH264 = scenario {
            return descriptor_source(address,edge,&credential,&subscriber_token).await;
        }
        if let Scenario::MixedH264 { host, cross_worker } = scenario {
            let native_receiver = (!cross_worker)
                .then(|| sign("native-viewer", 120))
                .transpose()?;
            return super::native::h264_exchange(
                address,
                host,
                &credential,
                &subscriber_token,
                native_receiver.as_ref().map(|signed| signed.token.as_str()),
            )
            .await;
        }
        if let Scenario::FailedPath = scenario {
            return super::native::mobility::exchange(address, edge, &credential, &subscriber_token).await;
        }
        super::native::opus_exchange(address, &credential, &subscriber_token,matches!(scenario,Scenario::PairedAudio),edge).await
    }
    .await;
    shutdown.cancel();
    node.await??;
    result
}
