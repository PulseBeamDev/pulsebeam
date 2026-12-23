use super::*;

use std::{
    cell::RefCell,
    fs::File,
    io::{Read, Seek, SeekFrom},
    net::SocketAddr,
    num::NonZeroU64,
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::Context;
use pulsebeam::{
    cluster::{Options, ProvisionedPeer, Topology, prepare_provisioned_fixture},
    node::SimStandbyControl,
};
use pulsebeam_agent_native::{NativeReceiverInfo, ffi::VideoFrames};
use pulsebeam_core::{auth::ApiSigningKey, identity::NodeId};
use pulsebeam_link::{
    NetworkPeer,
    wan::{self, LocalIdentity},
};
use serde_json::{Value, json};
use tracing_subscriber::{Layer, layer::SubscriberExt};

use crate::tests::{
    common::media_claims::{self, MediaClaim},
    lite_media::{
        dd_video::{Graph, paired},
        whole_video::Capture,
    },
};

mod fabric;
mod public_rtc;
mod regional;

enum RoutingFixture<'a> {
    Direct,
    StaticTransit { workers: usize },
    Regional(&'a mut regional::Fixture),
}

#[test]
#[ignore = "run the live takeover once with the admission refinement replay"]
fn provisioned_admission_refinement_witness() -> anyhow::Result<()> {
    const WORKERS: usize = 2;
    let seed = crate::tests::common::sim_seed();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let [issuer, peer, client] = [1, 2, 3].map(|host| subnet_ip(subnet, host));
    let mut sim = crate::tests::common::network(seed, Duration::from_secs(35))
        .hosts([issuer, peer, client])?;
    let root = crate::tests::native_runtime::cluster_dir()?;
    let nodes = install_nodes(
        &mut sim,
        root.path(),
        &[issuer, peer],
        &[(0, 1)],
        seed,
        None,
        RoutingFixture::StaticTransit { workers: WORKERS },
    )?;
    let witness = Rc::new(RefCell::new(None));
    let capture = witness.clone();
    sim.start(client, async move {
        let room = "admission-refinement";
        use crate::tests::native_state::WirePeer;

        let host = NativeHost::bind(client)?;
        let incumbent =
            WirePeer::connect_owned(host.clone(), issuer, "refinement-owner", room, None).await?;
        let candidate =
            WirePeer::connect_owned(host, issuer, "refinement-owner", room, Some(&incumbent))
                .await?;
        *capture.borrow_mut() = Some((
            incumbent.connection().to_owned(),
            candidate.connection().to_owned(),
        ));
        Ok(())
    })?;

    crate::tests::common::publish_install_witness(|| {
        let result = run_sim_or_timeout(&mut sim, Duration::from_secs(28));
        drop(sim);
        result.map_err(|error| anyhow::anyhow!("real takeover failed: {error:#}"))?;
        let (incumbent, candidate) = witness
            .borrow_mut()
            .take()
            .context("missing takeover result")?;
        Ok(json!({
            "incumbent": incumbent,
            "candidate": candidate,
            "peers": [{"node": nodes[1].0.to_string(), "incarnation": nodes[1].1.get()}],
            "sockets": (0..WORKERS).collect::<Vec<_>>(),
        }))
    })
}

#[test]
fn provisioned_native_cluster_relays_payload_and_reconstructs_incident() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        2,
        &[(0, 1)],
        core_ffi::DataDelivery::Latest,
        RepairProof::None,
    )
}

#[test]
fn provisioned_wan_delivers_lossy_sdk_fragments() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        2,
        &[(0, 1)],
        core_ffi::DataDelivery::Unreliable,
        RepairProof::None,
    )
}

#[test]
fn provisioned_wan_delivers_reliable_sdk_fragments() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        2,
        &[(0, 1)],
        core_ffi::DataDelivery::Reliable,
        RepairProof::None,
    )
}

#[test]
fn provisioned_wan_responder_repairs_reliable_sdk_fragments() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        2,
        &[(1, 0)],
        core_ffi::DataDelivery::Reliable,
        RepairProof::Data,
    )
}

#[test]
fn provisioned_wan_ordered_repair_stops_at_relay_cache_miss() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        3,
        &[(0, 1), (1, 2)],
        core_ffi::DataDelivery::Reliable,
        RepairProof::DataEviction,
    )
}

#[test]
fn fabric_wan_diamond_converges() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        4,
        &[(0, 1), (0, 2), (1, 3), (2, 3)],
        core_ffi::DataDelivery::Latest,
        RepairProof::None,
    )
}

#[test]
fn provisioned_wan_opus_direct_repair_reaches_listener() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        2,
        &[(0, 1)],
        core_ffi::DataDelivery::Latest,
        RepairProof::Opus,
    )
}

#[test]
fn provisioned_wan_opus_repairs_exact_position_on_negotiated_rtx() -> anyhow::Result<()> {
    prove_provisioned_cluster(
        3,
        &[(0, 1), (1, 2)],
        core_ffi::DataDelivery::Latest,
        RepairProof::Opus,
    )
}

#[test]
fn provisioned_av1_warm_whole_without_dd_decodes_over_low_latency_wan_link() -> anyhow::Result<()> {
    prove_provisioned_av1(false, Duration::from_millis(1))
}

#[test]
fn provisioned_av1_warm_whole_with_dd_decodes_over_wan() -> anyhow::Result<()> {
    prove_provisioned_av1(true, Duration::from_millis(5))
}

#[test]
fn provisioned_wan_h264_whole_preserves_encoded_units() -> anyhow::Result<()> {
    prove_provisioned_lite(LiteCase::Whole(Capture::H264))
}

#[test]
fn provisioned_wan_av1_whole_preserves_encoded_units() -> anyhow::Result<()> {
    prove_provisioned_lite(LiteCase::Whole(Capture::Av1))
}

#[test]
fn provisioned_wan_h264_temporal_targets_change_native_decode_cadence() -> anyhow::Result<()> {
    prove_provisioned_lite(LiteCase::Projected(Graph::H264Temporal))
}

#[test]
fn provisioned_wan_opaque_audio_preserves_samples() -> anyhow::Result<()> {
    prove_provisioned_lite(LiteCase::OpaqueAudio)
}

#[test]
fn regional_wan_layered_opaque_repair_is_hop_local() -> anyhow::Result<()> {
    let run = |position| {
        let (result, mut trace) = tokio::sync::oneshot::channel();
        prove_provisioned_lite(LiteCase::Layered(position, result))?;
        anyhow::Ok(trace.try_recv()?)
    };
    let miss = run(None)?;
    let hit = run(Some(
        miss.dropped_offset.context("missing evicted position")?,
    ))?;
    paired::compare_before_loss(&miss, &hit);
    Ok(())
}

#[test]
fn regional_wan_layered_opaque_to_native_sctp() -> anyhow::Result<()> {
    prove_provisioned_lite(LiteCase::NativePackets)
}

enum LiteCase {
    OpaqueAudio,
    NativePackets,
    Layered(Option<u64>, tokio::sync::oneshot::Sender<paired::Trace>),
    Whole(Capture),
    Projected(Graph),
}

fn prove_provisioned_lite(case: LiteCase) -> anyhow::Result<()> {
    use crate::tests::lite_media::{
        dd_video::prove_projected_video,
        whole_video::{Endpoint, prove_whole_video},
    };

    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = crate::tests::native_runtime::cluster_dir()?;

    let (mut sim, [publisher, viewer, client], regional) = if matches!(
        case,
        LiteCase::OpaqueAudio | LiteCase::Layered(..) | LiteCase::NativePackets
    ) {
        let (sim, [source, a, b, sink, client], fixture) =
            regional::Fixture::cold_path_with_enrollment(seed, root.path(), None)?;
        (
            sim,
            [source, sink, client],
            Some((fixture, [source, a, b, sink])),
        )
    } else {
        let (mut sim, hosts) = video_pair(
            seed,
            Duration::from_millis(5),
            Duration::from_secs(20),
            None,
        )?;
        fabric::install_pair(&mut sim, root.path(), [hosts[0], hosts[1]], seed, "stage")?;
        (sim, hosts, None)
    };
    let key = pulsebeam_server::insecure_dev_api_key()?;
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 60;
    let token = |subject, allow: &[&str]| {
        pulsebeam_server::sign_participant_token(
            &key,
            &serde_json::from_value(json!([{"rooms":["stage"],"allow": allow}]))?,
            subject,
            expires,
        )
    };
    let publish = token("video-publisher", &["join", "publish", "discover"])?;
    let receive = token("video-viewer", &["join", "subscribe", "discover"])?;
    let endpoints = [publisher, viewer].map(|node| Endpoint {
        placement: (node, 7070).into(),
        edge: (node, 3478).into(),
    });
    sim.start(client, async move {
        let path = regional
            .map(|(mut fixture, nodes)| {
                pulsebeam_sim_net::set_pair(
                    nodes[0],
                    nodes[3],
                    pulsebeam_sim_net::Path::Partitioned,
                )?;
                fixture.connect();
                anyhow::Ok(crate::tests::lite::paired::Path::regional(
                    client, endpoints, nodes,
                ))
            })
            .transpose()?;
        match case {
            LiteCase::NativePackets => {
                let host = NativeHost::bind(client)?;
                let (viewer, runtime) = native_agent(&host, viewer, receive.token, false)?;
                let subscription = viewer
                    .room("stage".into())?
                    .participant("video-publisher".into())?
                    .data("planes".into())?
                    .subscribe_packets(Some(1))?;
                runtime.connect().await?;
                Box::pin(paired::receive_sctp(
                    path.context("regional packets")?,
                    &publish.token,
                    &subscription,
                ))
                .await?;
                viewer.close().await?;
            }
            LiteCase::Layered(position, result) => {
                let trace = Box::pin(paired::exchange(
                    path.context("regional video")?,
                    &publish.token,
                    &receive.token,
                    paired::SourceCase::Regional(position),
                ))
                .await?;
                result
                    .send(trace)
                    .map_err(|_| anyhow::anyhow!("trace receiver dropped"))?;
            }
            LiteCase::OpaqueAudio => {
                Box::pin(crate::tests::lite::paired::peer_audio(
                    path.context("regional audio")?,
                    &publish.token,
                    &receive.token,
                ))
                .await?;
            }
            LiteCase::Whole(capture) => {
                Box::pin(prove_whole_video(
                    capture,
                    client,
                    endpoints,
                    &publish.token,
                    &receive.token,
                ))
                .await?;
            }
            LiteCase::Projected(graph) => {
                Box::pin(prove_projected_video(
                    graph,
                    client,
                    endpoints,
                    &publish.token,
                    &receive.token,
                ))
                .await?;
            }
        }
        Ok(())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("peer Lite: {error:#}"))
}

fn provisioned_video_pair(
    seed: u64,
    latency: Duration,
    duration: Duration,
    root: &std::path::Path,
    routing: RoutingFixture<'_>,
    extra_host: Option<IpAddr>,
) -> anyhow::Result<(pulsebeam_sim_net::Driver, [IpAddr; 3])> {
    let (mut sim, hosts @ [publisher, viewer, _]) =
        video_pair(seed, latency, duration, extra_host)?;
    install_nodes(
        &mut sim,
        root,
        &[publisher, viewer],
        &[(0, 1)],
        seed,
        None,
        routing,
    )?;
    Ok((sim, hosts))
}

fn video_pair(
    seed: u64,
    latency: Duration,
    duration: Duration,
    extra_host: Option<IpAddr>,
) -> anyhow::Result<(pulsebeam_sim_net::Driver, [IpAddr; 3])> {
    let subnet = reserve_subnet();
    let [publisher, viewer, client] = [1, 2, 3].map(|host| subnet_ip(subnet, host));
    let sim = pulsebeam_sim_net::Config {
        seed,
        stop: duration,
        latency: latency..=latency,
        ..Default::default()
    }
    .hosts([publisher, viewer, client].into_iter().chain(extra_host))?;
    Ok((sim, [publisher, viewer, client]))
}

fn prove_provisioned_av1(dd: bool, latency: Duration) -> anyhow::Result<()> {
    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = crate::tests::native_runtime::cluster_dir()?;
    let (mut sim, [publisher, viewer, client]) =
        video_pair(seed, latency, Duration::from_secs(20), None)?;
    fabric::install_pair(
        &mut sim,
        root.path(),
        [publisher, viewer],
        seed,
        "native-state-av1",
    )?;
    sim.start(client, async move {
        crate::tests::native_state::av1::prove_warm_wan_av1(
            NativeHost::bind(client)?,
            publisher,
            viewer,
            dd,
        )
        .await?;
        Ok(())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(25))
        .map_err(|error| anyhow::anyhow!("two-node AV1 (DD={dd}) failed: {error:#}"))
}

#[test]
fn provisioned_wan_vp9_remote_only_cold_start() -> anyhow::Result<()> {
    prove_spatial_cold_start(SpatialPath::Direct)
}

#[test]
fn regional_wan_vp9_remote_only_cold_start() -> anyhow::Result<()> {
    prove_spatial_cold_start(SpatialPath::Regional)
}

#[test]
fn provisioned_wan_shared_hop_keeps_opus_and_av1_base_playing() -> anyhow::Result<()> {
    prove_spatial_cold_start(SpatialPath::SharedHop)
}

#[test]
fn provisioned_wan_vp9_viewer_socket_isolation() -> anyhow::Result<()> {
    prove_spatial_cold_start(SpatialPath::ViewerIsolation)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpatialPath {
    Direct,
    Regional,
    SharedHop,
    ViewerIsolation,
}

fn prove_spatial_cold_start(path: SpatialPath) -> anyhow::Result<()> {
    let routed = path == SpatialPath::Regional;
    let shared_hop = path == SpatialPath::SharedHop;
    let publisher_name = if shared_hop {
        "av1-source"
    } else {
        "vp9-source"
    };
    let isolation = path == SpatialPath::ViewerIsolation;
    let run_for = if isolation {
        65
    } else if shared_hop {
        40
    } else {
        20
    };
    use crate::tests::{
        lite_media::dd_video::{Replay, connect_dd_publisher, replay},
        native_state::spatial_vp9::{Check, check_viewer_isolation, receive},
    };

    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = crate::tests::native_runtime::cluster_dir()?;

    let extra_host = isolation.then(|| subnet_ip(reserve_subnet(), 1));
    let (mut sim, [ingress, egress, client], mut regional) = if routed {
        let (sim, hosts, fixture) = regional::Fixture::cold_path(seed, root.path())?;
        (sim, hosts, Some(fixture))
    } else {
        let (sim, hosts) = provisioned_video_pair(
            seed,
            Duration::from_millis(5),
            Duration::from_secs(run_for),
            root.path(),
            RoutingFixture::Direct,
            extra_host,
        )?;
        (sim, hosts, None)
    };
    let connect = move |client| async move {
        let key = pulsebeam_server::insecure_dev_api_key()?;
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 60;
        let token = pulsebeam_server::sign_participant_token(
            &key,
            &serde_json::from_value(
                json!([{"rooms":["stage"],"allow":["join","publish","discover"]}]),
            )?,
            publisher_name,
            expires,
        )?;
        connect_dd_publisher(
            (ingress, 7070).into(),
            client,
            (ingress, 3478).into(),
            &token.token,
            if shared_hop {
                pulsebeam_agent_core::media::units::Codec::Av1
            } else {
                pulsebeam_agent_core::media::units::Codec::Vp9
            },
        )
        .await
    };
    let wan = ((ingress, 7443).into(), (egress, 7443).into());
    if let Some(source_client) = extra_host {
        // Native RTC and simulated UDP allocate ephemeral ports independently.
        let (publish, publication) = tokio::sync::oneshot::channel();
        let (viewer_lifetime, viewer_done) = tokio::sync::oneshot::channel::<()>();
        sim.start(source_client, async move {
            let (mut publisher, source) = connect(source_client).await?;
            publish
                .send(source.id.clone())
                .map_err(|_| anyhow::anyhow!("VP9 viewers left before source publication"))?;
            pulsebeam_runtime::select! {
                result = replay(&mut publisher, &source, Replay::Responsive(Graph::InterLayer)) => result?,
                _ = viewer_done => {},
            }
            Ok(())
        })?;
        sim.start(client, async move {
            let _viewer_lifetime = viewer_lifetime;
            let publication = publication
                .await
                .context("VP9 source exited before publishing")?;
            check_viewer_isolation(
                (egress, 7070).into(),
                NativeHost::bind(client)?,
                &publication,
                wan,
            )
            .await?;
            Ok(())
        })?;
        return run_sim_or_timeout(&mut sim, Duration::from_secs(run_for + 5))
            .map_err(|error| anyhow::anyhow!("VP9 viewer isolation: {error:#}"));
    }
    sim.start(client, async move {
        if let Some(fixture) = &mut regional {
            fixture.connect();
        }
        let (mut publisher, source) = connect(client).await?;
        let publication = source.id.clone();
        let counter = pulsebeam::sim_metrics::routing_counter;
        let enqueued = if shared_hop {
            "fabric_rtp_av1_wan_enqueued"
        } else {
            "fabric_rtp_vp9_wan_enqueued"
        };
        let before = counter(enqueued);
        let host = NativeHost::bind(client)?;
        let (audio_started, audio_ready) = tokio::sync::oneshot::channel();
        let audio_progress = AudioProgress::default();
        let video = async {
            if shared_hop {
                audio_ready
                    .await
                    .context("Opus never started across the shared hop")?;
            }
            let decode = receive(
                (egress, 7070).into(),
                host.clone(),
                &publication,
                Check::ColdStart {
                    publisher: publisher_name,
                    track: "spatial-camera",
                    prove_relay_projection: routed,
                    shared_hop: shared_hop.then_some(wan),
                },
                || Ok(()),
            );
            if shared_hop {
                tokio::try_join!(decode, observe_shared_hop_budget(wan))?;
                Ok(())
            } else {
                decode.await
            }
        };
        let audio = async {
            if !shared_hop {
                return std::future::pending().await;
            }
            observe_shared_hop_opus(&host, ingress, egress, audio_started, &audio_progress).await
        };
        let mode = if shared_hop {
            Replay::ExplicitTargets(Graph::Av1Spatial)
        } else {
            Replay::OnRefresh(Graph::InterLayer)
        };
        let pump = replay(&mut publisher, &source, mode);
        pulsebeam_runtime::select! {
            result = pump => result?,
            result = video => {
                let gap = audio_progress.gap();
                if let Err(error) = result {
                    return Err(format!("{error:#}; maximum decoded Opus gap: {gap:?}").into());
                }
                if shared_hop && gap >= Duration::from_millis(250) {
                    return Err(format!("decoded Opus stalled on the shared WAN hop: gap={gap:?}").into());
                }
            },
            result = audio => result?,
        }
        if counter(enqueued) <= before {
            return Err("spatial video did not cross the WAN".into());
        }
        Ok(())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(run_for + 5))
        .map_err(|error| anyhow::anyhow!("spatial WAN scenario: {error:#}"))
}

async fn observe_shared_hop_budget((from, to): (SocketAddr, SocketAddr)) -> anyhow::Result<()> {
    use pulsebeam_runtime::net::shaper::directed_stats;

    let counters = || {
        [
            "fabric_wan_spatial_budget_published",
            "fabric_wan_spatial_over_budget_ladder",
            "fabric_wan_spatial_excluded_target_bps_sum",
            "fabric_wan_spatial_applied_share_bps_sum",
        ]
        .map(pulsebeam::sim_metrics::routing_counter)
    };
    let mut start = None;
    let mut last = directed_stats(from, to).admitted_udp_bytes;
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let bytes = directed_stats(from, to).admitted_udp_bytes;
            if bytes > last {
                let before = *start.get_or_insert_with(counters);
                let current = counters();
                let [published, restricted, excluded_bps, share_bps] =
                    std::array::from_fn(|index| current[index] - before[index]);
                if published > 0 && restricted > 0 {
                    anyhow::ensure!(
                        excluded_bps > share_bps && share_bps > 0,
                        "WAN budget did not exclude a measured target above its payload share: \
                         sum of target costs={excluded_bps}, sum of applied shares={share_bps}, \
                         observations={restricted}"
                    );
                    tracing::debug!(published, restricted, excluded_bps, share_bps, bytes,
                        "shared WAN squeeze published feedback and restricted over-budget spatial targets");
                    return Ok(());
                }
                last = bytes;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| {
        format!("no oversubscribed spatial target budget on the shaped WAN hop: {start:?} -> {:?}; link={:?}", counters(), directed_stats(from, to))
    })?
}

#[derive(Default)]
struct AudioProgress {
    last: std::cell::Cell<Option<tokio::time::Instant>>,
    longest: std::cell::Cell<Duration>,
}

impl AudioProgress {
    fn gap(&self) -> Duration {
        self.longest.get().max(
            self.last
                .get()
                .map_or(Duration::ZERO, |last| last.elapsed()),
        )
    }

    fn decoded(&self) {
        self.longest.set(self.gap());
        self.last.set(Some(tokio::time::Instant::now()));
    }
}

fn native_agent(
    host: &NativeHost,
    ip: IpAddr,
    token: String,
    encoded_opus: bool,
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    let mut config = Config::new(pulsebeam_agent_core::AgentConfig {
        endpoint: format!("http://{ip}:7070"),
        token,
        retry: Default::default(),
        log_level: Default::default(),
    });
    if encoded_opus {
        config.media.audio_input = AudioInput::EncodedOpus { channels: 2 };
    }
    let host = host.clone();
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    Ok((Agent::from_runtime(runtime.clone()), runtime))
}

async fn observe_shared_hop_opus(
    host: &NativeHost,
    ingress: IpAddr,
    egress: IpAddr,
    ready: tokio::sync::oneshot::Sender<()>,
    progress: &AudioProgress,
) -> anyhow::Result<()> {
    let key = pulsebeam_server::insecure_dev_api_key()?;
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 60;
    let open = |ip, identity, publishing| -> anyhow::Result<_> {
        let signed = pulsebeam_server::sign_participant_token(
            &key,
            &serde_json::from_value(
                json!([{"rooms":["stage"],"allow":["join","publish","discover","subscribe"]}]),
            )?,
            identity,
            expires,
        )?;
        let (agent, _) = native_agent(host, ip, signed.token, publishing)?;
        agent.join("stage".into())?;
        Ok(agent)
    };
    let origin = open(ingress, "opus-source", true)?;
    let viewer = open(egress, "opus-viewer", false)?;
    let track = "shared-mic";
    let publication = origin.audio(track.into())?.publish(Default::default())?;
    let source = origin.create_audio_input().await?;
    let _pipe = source.pipe_to(&publication)?;
    let subscription = viewer
        .room("stage".into())?
        .participant("opus-source".into())?
        .audio(track.into())?
        .subscribe()?;
    let received = subscription.frames()?;
    let counter = || pulsebeam::sim_metrics::routing_counter("fabric_network_opus_receive");
    let before = counter();
    let feed = async {
        tokio::time::timeout(Duration::from_secs(5), publication.ready())
            .await
            .context("shared-hop Opus source never ready")??;
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let mut timestamp = 0;
        for packet in stock_opus_fixture().iter().cycle() {
            tick.tick().await;
            let mut frame = packet.clone();
            frame.timestamp = timestamp;
            timestamp += frame.samples_per_channel;
            source.submit(InputFrame::Opus { frame }).await?;
        }
        anyhow::bail!("missing stock Opus packets")
    };
    let observe = async {
        let mut ready = Some(ready);
        loop {
            let max_gap = Duration::from_secs(6);
            let audio_egress = || {
                [
                    "fabric_wan_opus_intake",
                    "fabric_wan_opus_intake_full",
                    "fabric_wan_opus_intake_stale",
                    "fabric_wan_opus_schedule_full",
                    "fabric_wan_opus_deferred",
                    "fabric_wan_opus_sent",
                    "fabric_wan_opus_transport_dropped",
                ]
                .map(pulsebeam::sim_metrics::routing_counter)
            };
            let egress_before = audio_egress();
            let packets_before = counter();
            tokio::time::timeout(max_gap, async {
                loop {
                    let frame = received
                        .next()
                        .await?
                        .context("shared-hop Opus subscription closed")?;
                    if frame.sample_rate_hz > 0
                        && frame.samples.iter().any(|&value| value != 0)
                        && counter() > before
                    {
                        return anyhow::Ok(());
                    }
                }
            })
            .await
            .with_context(|| {
                let link = pulsebeam_runtime::net::shaper::directed_stats((ingress, 7443).into(), (egress, 7443).into());
                format!("decoded PCM stalled on the shared WAN hop: Opus WAN receives {} -> {}; egress (admitted/full/stale/schedule-full/deferred/sent/dropped)={egress_before:?} -> {:?}; link={link:?}", packets_before, counter(), audio_egress())
            })??;
            progress.decoded();
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
        }
    };
    tokio::select! { result = feed => result, result = observe => result }
}

#[test]
fn provisioned_wan_vp9_dd_decodes_and_recovers_after_loss() -> anyhow::Result<()> {
    use crate::tests::{
        common::native::NativeHost,
        lite_media::dd_video::{Replay, connect_publisher, replay},
        native_state::spatial_vp9::{Check, receive},
    };

    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = crate::tests::native_runtime::cluster_dir()?;

    let (mut sim, [ingress, egress, client]) = provisioned_video_pair(
        seed,
        Duration::from_millis(5),
        Duration::from_secs(32),
        root.path(),
        RoutingFixture::Direct,
        None,
    )?;
    let counter = pulsebeam::sim_metrics::routing_counter;
    let ladder_before = counter("wan_spatial_ladder_installed");
    sim.start(client, async move {
        let key = pulsebeam_server::insecure_dev_api_key()?;
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 60;
        let token = pulsebeam_server::sign_participant_token(
            &key,
            &serde_json::from_value(json!([
                {"rooms":["stage"],"allow":["join","publish","discover"]}
            ]))?,
            "vp9-source",
            expires,
        )?;
        let (mut publisher, source) = connect_publisher(
            (ingress, 7070).into(),
            client,
            (ingress, 3478).into(),
            &token.token,
        )
        .await?;
        let id = source.id.clone();
        let host = NativeHost::bind(client)?;
        let receive_and_observe = async {
            receive(
                (egress, 7070).into(),
                host,
                &id,
                Check::WanRepair {
                    publisher: "vp9-source",
                    track: "spatial-camera",
                    edge: ((ingress, 7443).into(), (egress, 7443).into()),
                },
                || Ok(()),
            )
            .await?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while counter("wan_spatial_ladder_installed") <= ladder_before {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("receiving edge never installed a measured VP9 ladder"))?;
            Ok::<_, anyhow::Error>(())
        };
        pulsebeam_runtime::select! {
            result = receive_and_observe => result?,
            result = replay(&mut publisher, &source, Replay::OnDemand(Graph::InterLayer)) => result?,
        }
        Ok(())
    })?;
    let before = counter("fabric_rtp_vp9_wan_enqueued");
    run_sim_or_timeout(&mut sim, Duration::from_secs(25)).map_err(|error| {
        anyhow::anyhow!(
            "two-node VP9 WAN simulation failed: {error:#}; WAN receives={}, DD structure reports={}, branch offers={}, RTC RTP enqueued={}",
            counter("fabric_network_vp9_receive"),
            counter("fabric_network_vp9_dd_structure"),
            counter("fabric_network_vp9_branch_offer"),
            counter("fabric_rtp_vp9_wan_enqueued") - before,
        )
    })?;
    anyhow::ensure!(
        counter("fabric_rtp_vp9_wan_enqueued") > before,
        "no VP9 RTP reached the RTC sender over the WAN"
    );
    Ok(())
}

#[test]
fn provisioned_wan_warm_video_switches_only_on_owner_selection() -> anyhow::Result<()> {
    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3].map(|host| subnet_ip(subnet, host));
    let client = subnet_ip(subnet, 4);
    let mut sim = crate::tests::common::network(seed, Duration::from_secs(25))
        .hosts(ips.into_iter().chain([client]))?;
    let root = crate::tests::native_runtime::cluster_dir()?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(3);
    let identities = install_nodes(
        &mut sim,
        root.path(),
        &ips,
        &[(0, 1), (0, 2), (1, 2)],
        seed,
        Some(&tx),
        RoutingFixture::Direct,
    )?;
    drop(tx);
    sim.start(client, async move {
        async move {
            let key = pulsebeam_server::insecure_dev_api_key()?;
            let wall_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            let make_agent = |index: usize, subject, publisher| -> anyhow::Result<_> {
                let signed = pulsebeam_server::sign_participant_token(
                    &key,
                    &serde_json::from_value(json!([
                        {"rooms":["standby"],"allow":["join","publish","discover","subscribe"]}
                    ]))?,
                    subject,
                    wall_now + 60,
                )?;
                let mut config = Config::new(pulsebeam_agent_core::AgentConfig {
                    endpoint: format!("http://{}:7070", ips[index]),
                    token: signed.token.clone(),
                    retry: Default::default(),
                    log_level: Default::default(),
                });
                if publisher {
                    config.media.video_input = VideoInput::EncodedH264;
                }
                let host = NativeHost::bind(client)?;
                let (runtime, actor) = RuntimeAgent::managed_with_services(
                    config,
                    Host::new(create_http_client()),
                    move || host.runtime(),
                )?;
                tokio::task::spawn_local(actor);
                runtime.join("standby".into())?;
                Ok((runtime.clone(), Agent::from_runtime(runtime), signed.token))
            };
            let ingress = std::rc::Rc::new(Cell::new((0_usize, 0_usize)));
            let observed = ingress.clone();
            let _wire =
                pulsebeam_runtime::net::shaper::observe_directed_udp(move |from, to, bytes| {
                    if from.ip() == ips[0]
                        && to.ip() == ips[2]
                        && let Ok(packet) = pulsebeam_core::packet::RtpPacket::parse(bytes)
                        && packet.payload_type() == 102
                    {
                        let (packets, markers) = observed.get();
                        observed.set((packets + 1, markers + usize::from(packet.marker())));
                    }
                });
            let (owner_runtime, owner, owner_token) = make_agent(0, "owner", true)?;
            let (encoder_runtime, encoder, encoder_token) = make_agent(1, "encoder", true)?;
            let (_, viewer, _) = make_agent(2, "viewer", false)?;
            let (_, primary_listener, _) = make_agent(0, "primary-listener", false)?;
            let (_, standby_listener, _) = make_agent(1, "standby-listener", false)?;
            let (_, _, viewing, _, independent_viewing) = tokio::try_join!(
                wait_connected(&owner, None),
                wait_connected(&encoder, None),
                wait_connected(&viewer, None),
                wait_connected(&primary_listener, None),
                wait_connected(&standby_listener, None),
            )?;
            let owner_connection = owner_runtime
                .snapshot()
                .connection_id
                .context("owner connection")?;
            let encoder_connection = encoder_runtime
                .snapshot()
                .connection_id
                .context("encoder connection")?;
            let primary = owner.video("camera".into())?.publish(None)?;
            let standby = encoder.video("camera".into())?.publish(None)?;
            let primary_input = owner.create_video_input(Default::default()).await?;
            let standby_input = encoder.create_video_input(Default::default()).await?;
            let _primary_pipe = primary_input.pipe_to(&primary)?;
            let _standby_pipe = standby_input.pipe_to(&standby)?;
            let subscribe = |viewer: &Agent, publisher: &str| -> anyhow::Result<_> {
                Ok(viewer
                    .room("standby".into())?
                    .participant(publisher.into())?
                    .video("camera".into())?
                    .subscribe(None)?)
            };
            // The local listener requests the encoder directly, independent of the WAN
            // viewer requesting the owner's camera. Both demands already warm the fixture.
            let _warm_primary = subscribe(&primary_listener, "owner")?;
            let direct = subscribe(&standby_listener, "encoder")?;
            let subscription = subscribe(&viewer, "owner")?;
            let frames = subscription.frames()?;
            let direct_frames = direct.frames()?;
            use pulsebeam_testdata::QualityVideoSource::{One, Zero};
            let [primary_picture, successor_picture] = StandbyPicture::epochs(Zero)?;
            let [standby_picture, standby_after_select] = StandbyPicture::epochs(One)?;
            let standby_marker = Cell::new(&standby_picture);
            let pump = async {
                // Each warm encoder supplies periodic decoder entry points independently of PLI.
                loop {
                    primary_input
                        .submit(primary_picture.input(primary_input.capture_time_us().await?))
                        .await?;
                    standby_input
                        .submit(
                            standby_marker
                                .get()
                                .input(standby_input.capture_time_us().await?),
                        )
                        .await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let mut controls = std::collections::BTreeMap::new();
            for _ in 0..3 {
                let (index, control) = rx.recv().await.context("standby controller startup")?;
                controls.insert(index, control);
            }
            let owner_control = &controls[&0];
            let encoder_control = &controls[&1];
            let generation = viewing.generation.context("viewer generation")?.get();
            let select = async {
                let (first, second) = tokio::try_join!(
                    async { wait_publication_admitted(primary.updates()?.as_ref()).await },
                    async { wait_publication_admitted(standby.updates()?.as_ref()).await },
                )?;
                let first_id = first
                    .admission
                    .publication_id
                    .context("primary publication")?;
                let second_id = second
                    .admission
                    .publication_id
                    .context("standby publication")?;
                tokio::try_join!(primary.ready(), standby.ready()).context("warm both encoders")?;
                let mut switched = WarmVideoOutput::new(frames, generation, first_id.to_string());
                let mut unaffected = WarmVideoOutput::new(
                    direct_frames,
                    independent_viewing
                        .generation
                        .context("direct viewer generation")?
                        .get(),
                    second_id.to_string(),
                );
                tokio::try_join!(
                    async {
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            wait_standby_binding(&subscription, first_id.as_str()),
                        )
                        .await
                        .context("install primary video")??;
                        switched
                            .decode(&primary_picture, &standby_picture, false)
                            .await
                    },
                    async {
                        tokio::time::timeout(
                            Duration::from_secs(4),
                            wait_standby_binding(&direct, second_id.as_str()),
                        )
                        .await
                        .context("install direct standby output")??;
                        unaffected
                            .decode(&standby_picture, &primary_picture, false)
                            .await
                    },
                )
                .with_context(|| {
                    format!(
                        "decode initial WAN outputs; direct H264 packets and markers: {:?}",
                        ingress.get()
                    )
                })?;
                anyhow::ensure!(
                    ingress.get().1 >= 2,
                    "expected two marked H264 primaries on the owner path"
                );
                let grant = json!({
                    "operation": "grant",
                    "publication": {"video": first_id.as_str()},
                    "encoder": {
                        "node": identities[1].0,
                        "generation": identities[1].1,
                        "connection": encoder_connection.as_str(),
                        "publication": {"video": second_id.as_str()},
                        "track": "camera",
                    },
                    "expires_at": wall_now + 25,
                });
                submit_operator(
                    owner_control,
                    &encoder_token,
                    Some(owner_connection.as_str()),
                    &grant,
                    "unauthorized",
                )
                .await
                .context("reject standby encoder as owner")?;
                let response = submit_operator(
                    owner_control,
                    &owner_token,
                    Some(owner_connection.as_str()),
                    &grant,
                    "granted",
                )
                .await
                .context("issue owner grant")?;
                let delegation = response.get("delegation").context("standby delegation")?;
                submit_operator(
                    encoder_control,
                    &encoder_token,
                    Some(encoder_connection.as_str()),
                    &json!({"operation": "advertise", "delegation": delegation}),
                    "queued",
                )
                .await
                .context("advertise independent encoder")?;
                switched
                    .decode(&primary_picture, &standby_picture, false)
                    .await
                    .context("primary continues after standby advertisement")?;
                assert_eq!(
                    subscription.state().source_track_id.as_deref(),
                    Some(first_id.as_str())
                );
                submit_operator(
                    owner_control,
                    &owner_token,
                    Some(owner_connection.as_str()),
                    &json!({
                        "operation": "select", "publication": {"video": first_id.as_str()},
                        "revision": 1, "delegation": delegation,
                    }),
                    "queued",
                )
                .await
                .context("select standby")?;
                tokio::time::timeout(Duration::from_secs(4), async {
                    tokio::try_join!(
                        switched.retire(),
                        wait_standby_binding(&subscription, second_id.as_str()),
                    )?;
                    anyhow::Ok(())
                })
                .await
                .context("rebind selected output on the logical subscription")??;
                let mut selected =
                    WarmVideoOutput::new(subscription.frames()?, generation, second_id.to_string());
                // Only submissions after the new binding carry this picture. The direct
                // listener must decode it on the same receiver and advancing RTP timeline.
                standby_marker.set(&standby_after_select);
                tokio::try_join!(
                    selected.decode(&standby_after_select, &standby_picture, true),
                    unaffected.decode(&standby_after_select, &standby_picture, true),
                )
                .context("decode selected and direct standby outputs")?;
                anyhow::ensure!(
                    switched.receiver() != selected.receiver(),
                    "standby reused the primary receiver"
                );
                anyhow::ensure!(
                    direct.state().source_track_id.as_deref() == Some(second_id.as_str())
                );
                anyhow::Ok((first_id, selected))
            };
            let (first_id, selected) = tokio::time::timeout(Duration::from_secs(18), async {
                tokio::select! { result = select => result, result = pump => result }
            })
            .await
            .context("standby selection timed out")??;

            let phase = Cell::new("reserve successor");
            let bind_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            let (_successor, publication, input, _pipe, _warm_successor) =
                tokio::time::timeout_at(bind_deadline, async {
                    let prepared = submit_operator(
                        encoder_control,
                        &owner_token,
                        None,
                        &json!({"operation": "prepare_handoff", "room": "standby"}),
                        "handoff_prepared",
                    )
                    .await?;
                    let target = prepared.get("successor").context("reserved successor")?;
                    phase.set("fence predecessor");
                    submit_operator(
                        owner_control,
                        &owner_token,
                        Some(owner_connection.as_str()),
                        &json!({"operation": "handoff", "successor": target, "sequence": 1}),
                        "handoff_completed",
                    )
                    .await?;
                    anyhow::ensure!(!subscription.state().closed);
                    phase.set("admit reserved successor");
                    let (successor_runtime, successor, _) = make_agent(1, "owner", true)?;
                    wait_connected(&successor, None).await?;
                    let connection = successor_runtime
                        .snapshot()
                        .connection_id
                        .context("successor connection")?;
                    anyhow::ensure!(
                        target.get("connection").and_then(Value::as_str)
                            == Some(connection.as_str()),
                        "unreserved successor connection"
                    );
                    phase.set("publish from successor");
                    let publication = successor.video("camera".into())?.publish(None)?;
                    let warm = subscribe(&standby_listener, "owner")?;
                    let input = successor.create_video_input(Default::default()).await?;
                    let pipe = input.pipe_to(&publication)?;
                    anyhow::Ok((successor, publication, input, pipe, warm))
                })
                .await
                .with_context(|| format!("planned handoff deadline: {}", phase.get()))??;
            let pump_successor = async {
                loop {
                    input
                        .submit(successor_picture.input(input.capture_time_us().await?))
                        .await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let receive = async {
                let id = tokio::time::timeout_at(bind_deadline, async {
                    let admitted =
                        wait_publication_admitted(publication.updates()?.as_ref()).await?;
                    let id = admitted
                        .admission
                        .publication_id
                        .context("successor publication")?;
                    anyhow::ensure!(id != first_id && id.as_str() != selected.publication_id);
                    tokio::try_join!(
                        selected.retire(),
                        wait_standby_binding(&subscription, id.as_str()),
                    )?;
                    anyhow::Ok(id)
                })
                .await
                .context("planned handoff deadline: bind successor to existing subscription")??;
                let mut republished =
                    WarmVideoOutput::new(subscription.frames()?, generation, id.to_string());
                republished
                    .decode(&successor_picture, &primary_picture, false)
                    .await
                    .context("decode republished successor")?;
                anyhow::ensure!(
                    selected.receiver() != republished.receiver(),
                    "successor reused the standby receiver"
                );

                anyhow::ensure!(
                    owner_runtime.snapshot().connection_id.as_ref() != Some(&owner_connection),
                    "predecessor still admitted after successor decode"
                );
                anyhow::Ok(())
            };
            tokio::select! { result = pump_successor => result, result = receive => result }
        }
        .await
        .map_err(|error: anyhow::Error| anyhow::anyhow!("{error:#}").into())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("WAN standby video simulation failed: {error:#}"))?;
    println!(
        "WAN standby video virtual elapsed: {:?}",
        pulsebeam_sim_net::elapsed()
    );
    Ok(())
}

async fn submit_operator(
    local: &SimStandbyControl,
    token: &str,
    connection: Option<&str>,
    action: &Value,
    expected: &str,
) -> anyhow::Result<Value> {
    let request =
        serde_json::to_vec(&json!({"token": token, "connection": connection, "action": action}))?;
    let response: Value = serde_json::from_slice(&local.submit(&request).await?)?;
    let status = response.get("status").and_then(Value::as_str);
    anyhow::ensure!(
        status == Some(expected),
        "operator status {status:?}, expected {expected}"
    );
    Ok(response)
}

async fn wait_standby_binding(subscription: &VideoSubscription, id: &str) -> anyhow::Result<()> {
    let updates = subscription.updates()?;
    loop {
        let state = updates
            .next()
            .await?
            .context("logical subscription closed")?;
        anyhow::ensure!(!state.closed, "logical subscription closed");
        if state.execution == core_ffi::PublicationExecution::Failed {
            anyhow::bail!("standby execution: {:?}", state.execution_error);
        }
        if state.execution == core_ffi::PublicationExecution::Installed
            && state.source_track_id.as_deref() == Some(id)
        {
            return Ok(());
        }
    }
}

struct WarmVideoOutput {
    frames: Arc<VideoFrames>,
    generation: u64,
    publication_id: String,
    last: Option<(NativeReceiverInfo, u32)>,
}

impl WarmVideoOutput {
    fn new(frames: Arc<VideoFrames>, generation: u64, publication_id: String) -> Self {
        Self {
            frames,
            generation,
            publication_id,
            last: None,
        }
    }

    async fn decode(
        &mut self,
        expected: &StandbyPicture,
        other: &StandbyPicture,
        allow_buffered: bool,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut accepted = 0;
            while accepted < 2 {
                let picture = self.frames.next().await?.context("WAN video frames closed")?;
                let timestamp = picture.metadata.rtp_timestamp.context("decoded RTP timestamp")?;
                anyhow::ensure!(
                    picture.track.generation == self.generation,
                    "expected current generation for {}, got {:?}", self.publication_id, picture.track,
                );
                if let Some((track, previous)) = &self.last {
                    anyhow::ensure!(track == &picture.track, "changed native receiver for {}", self.publication_id);
                    let delta = timestamp.wrapping_sub(*previous);
                    anyhow::ensure!((1..(1 << 31)).contains(&delta), "RTP timestamp did not advance on {}: {previous} -> {timestamp}", self.publication_id);
                }
                self.last = Some((picture.track, timestamp));
                let expected_error = expected.frame_error(&picture.frame).context("unexpected decoded dimensions or luma")?;
                let other_error = other.frame_error(&picture.frame).context("unexpected competing picture dimensions")?;
                let error_limit = 8 * expected.luma.len();
                if allow_buffered && accepted == 0 && other_error < error_limit && other_error < expected_error {
                    continue;
                }
                anyhow::ensure!(expected_error < error_limit && expected_error < other_error,
                    "unexpected publisher picture on {}: expected error {expected_error}, other {other_error}", self.publication_id);
                accepted += 1;
            }
            Ok(())
        })
        .await
        .with_context(|| format!("fewer than two fresh WAN pictures from {}", self.publication_id))?
    }

    fn receiver(&self) -> Option<&NativeReceiverInfo> {
        self.last.as_ref().map(|(track, _)| track)
    }

    async fn retire(&self) -> anyhow::Result<()> {
        while let Some(picture) = self.frames.next().await? {
            anyhow::ensure!(
                self.receiver() == Some(&picture.track),
                "retiring reader delivered a different receiver"
            );
        }
        Ok(())
    }
}

struct StandbyPicture {
    access_unit: &'static [u8],
    luma: Vec<u8>,
}

impl StandbyPicture {
    const LUMA_BYTES: usize = 320 * 180;

    fn new(source: pulsebeam_testdata::QualityVideoSource) -> anyhow::Result<Self> {
        Self::load(source)?(0)
    }

    fn epochs(source: pulsebeam_testdata::QualityVideoSource) -> anyhow::Result<[Self; 2]> {
        let picture = Self::load(source)?;
        Ok([
            picture(0)?,
            picture(pulsebeam_testdata::QUALITY_CORPUS_EPOCH_FRAME_COUNT)?,
        ])
    }

    fn load(
        source: pulsebeam_testdata::QualityVideoSource,
    ) -> anyhow::Result<impl Fn(usize) -> anyhow::Result<Self>> {
        let corpus = pulsebeam_testdata::quality_corpus_video(
            source,
            pulsebeam_testdata::QualityVideoLayer::P180,
        );
        let decoded = corpus.decode_reference()?;
        Ok(move |index| {
            let access_unit = corpus.frame(index).context("corpus IDR")?.encoded;
            let luma = corpus
                .reference_frame(&decoded, index)
                .and_then(|frame| frame.get(..Self::LUMA_BYTES))
                .context("corpus luma")?
                .to_vec();
            Ok(Self { access_unit, luma })
        })
    }

    fn frame_error(&self, frame: &pulsebeam_agent_native::I420Frame) -> Option<usize> {
        if (frame.width, frame.height) != (320, 180) {
            return None;
        }
        // Keep sub-pixel mean differences: the epoch marker covers only part of the frame.
        Some(
            frame
                .data
                .get(..self.luma.len())?
                .iter()
                .zip(&self.luma)
                .map(|(&observed, &expected)| usize::from(observed.abs_diff(expected)))
                .sum(),
        )
    }

    fn input(&self, timestamp_us: i64) -> InputFrame {
        InputFrame::H264 {
            frame: H264Frame {
                timestamp_us,
                payload: self.access_unit.to_vec(),
                width: 320,
                height: 180,
                keyframe: true,
                temporal_index: None,
                base_layer_sync: false,
            },
        }
    }

    fn luma_error(&self, decoded: &[u8]) -> usize {
        decoded
            .iter()
            .zip(&self.luma)
            .step_by(16)
            .map(|(&observed, &expected)| usize::from(observed.abs_diff(expected)))
            .sum::<usize>()
            / (Self::LUMA_BYTES / 16)
    }
}

async fn decode_standby_picture(
    next: impl AsyncFnMut() -> Result<
        Option<pulsebeam_agent_native::ffi::VideoFrame>,
        pulsebeam_agent_native::ffi::NativeError,
    >,
    generation: u64,
    pictures: &[StandbyPicture; 2],
    selected: usize,
) -> anyhow::Result<pulsebeam_agent_native::NativeReceiverInfo> {
    decode_picture_within(next, generation, pictures, selected, Duration::from_secs(3)).await
}

async fn decode_picture_within(
    mut next: impl AsyncFnMut() -> Result<
        Option<pulsebeam_agent_native::ffi::VideoFrame>,
        pulsebeam_agent_native::ffi::NativeError,
    >,
    generation: u64,
    pictures: &[StandbyPicture; 2],
    selected: usize,
    deadline: Duration,
) -> anyhow::Result<pulsebeam_agent_native::NativeReceiverInfo> {
    tokio::time::timeout(deadline, async {
        let mut first = None;
        loop {
            let picture = next().await?.context("WAN video frames closed")?;
            anyhow::ensure!(picture.track.generation == generation);
            anyhow::ensure!((picture.frame.width, picture.frame.height) == (320, 180));
            let luma = picture
                .frame
                .data
                .get(..StandbyPicture::LUMA_BYTES)
                .context("decoded luma")?;
            let matched = pictures[selected].luma_error(luma);
            let other = pictures[1 - selected].luma_error(luma);
            if matched >= 8 || matched >= other {
                continue;
            }
            let timestamp = picture
                .metadata
                .rtp_timestamp
                .context("decoded RTP timestamp")?;
            if let Some((track, earlier)) = &first {
                anyhow::ensure!(track == &picture.track);
                if *earlier != timestamp {
                    return Ok(picture.track);
                }
            } else {
                first = Some((picture.track, timestamp));
            }
        }
    })
    .await
    .context("fewer than two fresh WAN pictures from selected encoder")?
}

#[test]
fn local_reliable_topic_replacement_and_late_join() -> anyhow::Result<()> {
    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let (node_ip, client_ip) = (subnet_ip(subnet, 1), subnet_ip(subnet, 2));
    let mut sim =
        crate::tests::common::network(seed, Duration::from_secs(25)).hosts([node_ip, client_ip])?;
    sim.serve(node_ip, move || async move {
        sfu_node_builder(node_ip, pulsebeam_runtime::rand::seeded_rng(seed), 2)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    })?;
    sim.start(client_ip, async move {
        prove_payload(
            client_ip,
            node_ip,
            node_ip,
            PayloadScenario {
                mode: core_ffi::DataDelivery::Reliable,
                relays: None,
                transit: vec![],
                repair_edges: &[],
                data_repair: None,
            },
        )
        .await
        .map(|_| ())
        .map_err(Into::into)
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("two-worker reliable topic failed: {error:#}"))
}

pub(super) fn install_provisioned_nodes(
    sim: &mut pulsebeam_sim_net::Driver,
    root: &std::path::Path,
    ips: &[IpAddr],
    edges: &[(usize, usize)],
    seed: u64,
) -> anyhow::Result<Vec<(NodeId, NonZeroU64)>> {
    install_nodes(
        sim,
        root,
        ips,
        edges,
        seed,
        None,
        RoutingFixture::StaticTransit { workers: 1 },
    )
}

fn install_nodes(
    sim: &mut pulsebeam_sim_net::Driver,
    root: &std::path::Path,
    ips: &[IpAddr],
    edges: &[(usize, usize)],
    seed: u64,
    standby: Option<&tokio::sync::mpsc::Sender<(usize, SimStandbyControl)>>,
    mut routing: RoutingFixture<'_>,
) -> anyhow::Result<Vec<(NodeId, NonZeroU64)>> {
    let nodes: Vec<_> = ips
        .iter()
        .copied()
        .enumerate()
        .map(|(index, ip)| {
            let host = u8::try_from(index + 1)?;
            let data_dir = root.join(host.to_string());
            let identity = prepare_provisioned_fixture(&data_dir)?;
            let transport = LocalIdentity::generate().map_err(relay_error)?;
            let receipts = ApiSigningKey::from_seed([60 + host; 32]);
            anyhow::Ok((ip, data_dir, identity, transport, receipts))
        })
        .collect::<anyhow::Result<_>>()?;
    let relay_images = matches!(routing, RoutingFixture::StaticTransit { .. });
    let workers = match &routing {
        RoutingFixture::StaticTransit { workers } => *workers,
        _ => 1,
    };
    let mut regional_ports = match &mut routing {
        RoutingFixture::Regional(fixture) => fixture.ports(nodes.len(), edges),
        _ => (0..nodes.len()).map(|_| Vec::new()).collect(),
    };
    let region_tree = match &routing {
        RoutingFixture::Regional(fixture) => fixture.region_tree(|index| {
            let (_, _, (node, generation), _, key) = &nodes[index];
            (*node, *generation, key.public_key())
        })?,
        _ => None,
    };
    let left_id = nodes[0].2;
    let viewer_index = nodes.len().saturating_sub(1);
    for (index, (ip, data_dir, identity, credential, receipt_key)) in nodes.iter().enumerate() {
        let ip = *ip;
        let gossip = (ip, 7946).into();
        let protection = match &routing {
            RoutingFixture::Regional(fixture) => fixture.protection.as_ref(),
            _ => None,
        };
        let ownership_peers = edges
            .iter()
            .enumerate()
            .filter_map(|(edge, &(from, to))| {
                let (other, role) = if from == index {
                    (to, wan::Role::Client)
                } else if to == index {
                    (from, wan::Role::Server)
                } else {
                    return None;
                };
                let (remote_ip, _, remote, remote_credential, remote_key) = &nodes[other];
                let port = 7443 + u16::try_from(edge).unwrap();
                Some(ProvisionedPeer {
                    listen: (ip, port).into(),
                    local: *identity,
                    remote: *remote,
                    transport: NetworkPeer {
                        endpoint: (*remote_ip, port).into(),
                        credential: credential.clone(),
                        expected_peer: remote_credential.fingerprint(),
                        role,
                    },
                    regional_control: None,
                    relay_from: (relay_images
                        && index != 0
                        && index != viewer_index
                        && other == viewer_index)
                        .then_some(left_id.0),
                    protected_egress_bps: protection.map(|plan| plan.egress_bps(index, other)),
                    authority_epoch: [91; 16],
                    receipt_key: receipt_key.clone(),
                    peer_receipt_key: remote_key.public_key(),
                })
            })
            .collect();
        let options = Options {
            enrolled_peers: Vec::new(),
            cluster_id: "provisioned-witness".into(),
            topology: Topology::MultiNode,
            listen: gossip,
            advertise: gossip,
            seeds: Vec::new(),
            data_dir: data_dir.clone(),
            ownership_peers,
            region_tree: region_tree.clone(),
            protected_base_stream_bps: protection
                .filter(|plan| plan.viewer == index)
                .map(|plan| plan.wire_bps),
        };
        let standby = standby.cloned();
        let registry = match &routing {
            RoutingFixture::Regional(fixture) => fixture
                .foreign_registry
                .as_ref()
                .filter(|(node, _)| *node == index)
                .map(|(_, registry)| registry.clone()),
            _ => None,
        };
        let link_control = std::cell::RefCell::new(match &mut routing {
            RoutingFixture::Regional(fixture) => fixture
                .protection
                .as_mut()
                .filter(|plan| plan.viewer == index)
                .and_then(|plan| plan.control.take()),
            _ => None,
        });
        let enrolled = match &mut routing {
            RoutingFixture::Regional(fixture) => fixture.enrollment.as_mut().map(|plan| {
                let restart = (index == 0).then(|| plan.restart.take()).flatten();
                (plan.reports.clone(), restart)
            }),
            _ => None,
        };
        let enrolled = std::cell::RefCell::new(enrolled);
        let ports = std::cell::RefCell::new(std::mem::take(&mut regional_ports[index]));
        let identities: Vec<_> = nodes.iter().map(|entry| entry.2.0).collect();
        sim.serve(ip, move || {
            let options = options.clone();
            let standby = standby.clone();
            let registry = registry.clone();
            let link_control = link_control.borrow_mut().take();
            let enrolled = enrolled.borrow_mut().take();
            let ports = std::mem::take(&mut *ports.borrow_mut())
                .into_iter()
                .map(|(remote, roles, cost, lane)| (identities[remote], roles, cost, lane))
                .collect::<Vec<_>>();
            async move {
                let builder =
                    || sfu_node_builder(ip, pulsebeam_runtime::rand::seeded_rng(seed), workers);
                if let Some((reports, restart)) = enrolled {
                    return regional::run_enrolled_fixture_node(
                        index, builder, options, ports, reports, restart,
                    )
                    .await
                    .map_err(Into::into);
                }
                let mut node = builder().with_cluster(options);
                if let Some(registry) = registry {
                    node = node.with_key_registry(registry);
                }
                if let Some(control) = link_control {
                    node = node.with_provisioned_link_control(control);
                }
                for (peer, roles, cost, lane) in ports {
                    node = node.with_sim_regional_port(peer, roles, cost, lane);
                }
                if let Some(standby) = standby {
                    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
                    node = node.with_sim_standby_control(tx);
                    tokio::task::spawn_local(async move {
                        if let Some(control) = rx.recv().await {
                            let _ = standby.send((index, control)).await;
                        }
                    });
                }
                node.run(tokio_util::sync::CancellationToken::new())
                    .await
                    .map_err(Into::into)
            }
        })?;
    }
    Ok(nodes
        .into_iter()
        .map(|(_, _, identity, _, _)| identity)
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepairProof {
    None,
    Data,
    DataEviction,
    Opus,
}

#[derive(Clone, Copy)]
enum DataRepair {
    Wire,
    Eviction { relay: IpAddr },
}

fn prove_provisioned_cluster(
    nodes: u8,
    edges: &[(usize, usize)],
    mode: core_ffi::DataDelivery,
    repair: RepairProof,
) -> anyhow::Result<()> {
    let exercise_media_repair = repair == RepairProof::Opus;
    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let client_ip = subnet_ip(subnet, nodes + 1);
    let root = crate::tests::native_runtime::cluster_dir()?;
    let ips = (1..=nodes)
        .map(|host| subnet_ip(subnet, host))
        .collect::<Vec<_>>();
    let publisher_ip = ips[0];
    let viewer_ip = ips[ips.len() - 1];
    let relays = (ips.len() == 4).then(|| [ips[1], ips[2]]);
    let repair_edges: Vec<_> = if exercise_media_repair {
        edges
            .iter()
            .enumerate()
            .map(|(i, &(from, to))| {
                let port = 7443 + u16::try_from(i).unwrap();
                (
                    SocketAddr::from((ips[from], port)),
                    SocketAddr::from((ips[to], port)),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let jitter_ms = 100u32;
    let mut sim = pulsebeam_sim_net::Config {
        seed,
        stop: Duration::from_secs(if relays.is_some() || exercise_media_repair {
            40
        } else {
            25
        }),
        latency: if repair == RepairProof::DataEviction {
            Duration::from_millis(1)..=Duration::from_millis(1)
        } else {
            Duration::ZERO..=Duration::from_millis(jitter_ms.into())
        },
        ..Default::default()
    }
    .hosts(ips.iter().copied().chain([client_ip]))?;

    let room = "provisioned-stage";
    let fabric::Members {
        identities,
        transit,
    } = match (mode, edges) {
        (core_ffi::DataDelivery::Latest, [_, _, _, _]) => fabric::install_members::<4>(
            &mut sim,
            root.path(),
            ips.as_slice().try_into()?,
            edges,
            seed,
            room,
            std::num::NonZeroU32::new(jitter_ms),
        )?,
        (_, [(0, 1), (1, 2)]) => fabric::install_members::<3>(
            &mut sim,
            root.path(),
            ips.as_slice().try_into()?,
            edges,
            seed,
            room,
            std::num::NonZeroU32::new(jitter_ms).filter(|_| exercise_media_repair),
        )?,
        (_, [(_, _)]) => {
            let mut endpoints: [IpAddr; 2] = ips.as_slice().try_into()?;
            // Lower router ID dials. Exercise an origin on the TLS server too.
            let reverse = edges == [(1, 0)];
            if reverse {
                endpoints.reverse();
            }
            let mut slots = fabric::install_members(
                &mut sim,
                root.path(),
                endpoints,
                &[(0, 1)],
                seed,
                room,
                std::num::NonZeroU32::new(jitter_ms),
            )?;
            if reverse {
                slots.identities.reverse();
            }
            slots
        }
        _ => anyhow::bail!("unsupported provisioned fixture topology: {edges:?}"),
    };
    let left_id = identities[0];
    let right_id = identities[identities.len() - 1];
    let witness = Arc::new(Mutex::new(None));
    let capture = witness.clone();
    let verify_subscriptions = edges == [(0, 1)];
    sim.start(client_ip, async move {
        let keys = prove_payload(
            client_ip,
            publisher_ip,
            viewer_ip,
            PayloadScenario {
                mode,
                relays,
                transit,
                repair_edges: &repair_edges,
                data_repair: match repair {
                    RepairProof::Data => Some(DataRepair::Wire),
                    RepairProof::DataEviction => Some(DataRepair::Eviction { relay: ips[1] }),
                    _ => None,
                },
            },
        )
        .await?;
        *capture.lock().unwrap() = Some(keys);
        Ok(())
    })?;
    let mut logs = tempfile::tempfile()?;
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(false)
            .with_span_list(false)
            .with_writer(logs.try_clone()?)
            .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                meta.target() == "pulsebeam::incident"
                    || meta.target().starts_with("pulsebeam::link::wan_host")
                    || meta.target()
                        == "pulsebeam::control::controller::peer_ownership::provisioned"
            })),
    );
    if let Err(error) = tracing::subscriber::with_default(subscriber, || {
        let result = run_sim_or_timeout(&mut sim, Duration::from_secs(35));
        drop(sim);
        result
    }) {
        const DIAGNOSTIC_LIMIT: u64 = 64 * 1024;
        let offset = logs.metadata()?.len().saturating_sub(DIAGNOSTIC_LIMIT);
        logs.seek(SeekFrom::Start(offset))?;
        let mut diagnostics = Vec::new();
        (&mut logs)
            .take(DIAGNOSTIC_LIMIT)
            .read_to_end(&mut diagnostics)?;
        eprintln!("{}", String::from_utf8_lossy(&diagnostics));
        return Err(anyhow::anyhow!("provisioned simulation failed: {error:#}"));
    }
    let keys = witness
        .lock()
        .unwrap()
        .take()
        .ok_or_else(|| anyhow::anyhow!("missing production witness"))?;
    if relays.is_some() {
        check_relay_lifetimes(&mut logs, &keys, identities[1].0, identities[2].0, right_id)?;
    }
    if verify_subscriptions && mode == core_ffi::DataDelivery::Latest {
        check_incident(&mut logs, &keys, left_id, right_id)?;
        println!("[provisioned-incident] {keys}");
    }
    Ok(())
}

struct PayloadScenario<'a> {
    mode: core_ffi::DataDelivery,
    relays: Option<[IpAddr; 2]>,
    transit: Vec<fabric::Transit>,
    repair_edges: &'a [(SocketAddr, SocketAddr)],
    data_repair: Option<DataRepair>,
}

async fn prove_payload(
    client_ip: IpAddr,
    publisher_ip: IpAddr,
    viewer_ip: IpAddr,
    scenario: PayloadScenario<'_>,
) -> anyhow::Result<Value> {
    let PayloadScenario {
        mode,
        relays,
        transit,
        repair_edges,
        data_repair,
    } = scenario;
    let exercise_media_repair = !repair_edges.is_empty();
    const ROOM: &str = "provisioned-stage";
    const PUBLISHER: &str = "origin-performer";
    const VIEWER: &str = "remote-audience";
    const TRACK: &str = "cross-link-feed";
    const AUDIO: &str = "opus-source-facts";
    const PAYLOAD: &[u8] = b"payload observed through the provisioned peer";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let token = |participant, allow: &[&str], ttl| {
        pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key().unwrap(),
            &serde_json::from_value(json!([{"rooms": [ROOM], "allow": allow}])).unwrap(),
            participant,
            now + ttl,
        )
    };
    let client = NativeHost::bind(client_ip)?;
    let agent_for = |ip, token| {
        native_agent(
            &client,
            ip,
            token,
            ip == publisher_ip && exercise_media_repair,
        )
    };
    let local = publisher_ip == viewer_ip;
    let viewer_permissions: &[&str] = if local {
        &["join", "subscribe"]
    } else {
        &["subscribe"]
    };
    let (viewer, viewer_transport) = agent_for(
        viewer_ip,
        token(VIEWER, viewer_permissions, 3600_u64)?.token,
    )?;
    let feed = viewer
        .room(ROOM.into())?
        .participant(PUBLISHER.into())?
        .data(TRACK.into())?
        .subscribe()?;
    let changes = feed.updates()?;
    if local {
        // Occupy the first socket so the publisher starts on the other worker.
        viewer.join(ROOM.into())?;
        wait_connected_when(&viewer, None, |_| true).await?;
    } else {
        viewer_transport.connect().await?;
    }
    tokio::time::timeout(Duration::from_secs(7), async {
        while let Some(state) = changes.next().await? {
            if state.admission == core_ffi::PublicationAdmissionStatus::Admitted
                && !state.admission_pending
            {
                anyhow::ensure!(
                    state.source_status == core_ffi::SubscriptionSourceStatus::Unavailable
                        && state.source_track_id.is_none()
                );
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("subscription closed before admission")
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "provisioned subscriber never acquired fresh authority: {:?}",
            feed.state()
        )
    })??;
    anyhow::ensure!(viewer.state().room.is_some() == local);
    let support = viewer.support_report();
    let (origin, _) = agent_for(
        publisher_ip,
        token(PUBLISHER, &["join", "publish"], 3600_u64)?.token,
    )?;
    let publication = origin
        .data(TRACK.into())?
        .publish(Some(core_ffi::DataPublishOptions {
            delivery: Some(mode),
        }))?;
    origin.join(ROOM.into())?;
    wait_connected_when(&origin, None, |_| true).await?;
    let pub_id = tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(state) = changes.next().await? {
            if state.execution == core_ffi::PublicationExecution::Installed {
                return state
                    .source_track_id
                    .ok_or_else(|| anyhow::anyhow!("installed DATA source missing"));
            }
        }
        anyhow::bail!("subscription closed before Fabric installation")
    })
    .await
    .map_err(|_| anyhow::anyhow!("remote DATA route not acknowledged: {:?}", feed.state()))??;
    use pulsebeam_agent_core::DataEvent;
    let wait_payload = async |expected: &[u8], forbidden: Option<&[u8]>, budget: Duration| {
        tokio::time::timeout(budget, async {
            let mut send = tokio::time::interval(Duration::from_millis(50));
            loop {
                tokio::select! {
                    _ = send.tick() => match publication.send(expected.to_vec()).await {
                        Ok(()) => {},
                        Err(pulsebeam_agent_native::ffi::NativeError::Operation { info })
                            if forbidden.is_some() && info.code == core_ffi::ErrorCode::CapacityExceeded => {},
                        Err(error) => return Err(error.into()),
                    },
                    state = feed.next() => {
                        match state? {
                            Some(DataEvent::Message { publication_id, participant_id, track_id, delivery, data, .. }) => {
                                anyhow::ensure!(publication_id == pub_id && participant_id == PUBLISHER && track_id == TRACK && delivery == mode);
                                anyhow::ensure!(forbidden != Some(data.as_slice()), "partitioned payload escaped its retired transit path");
                                if data == expected {
                                    return anyhow::Ok(());
                                }
                            }
                            None => anyhow::bail!("subscription closed before receiving relayed payload"),
                            _ => {}
                        }
                    }
                }
            }
        }).await
    };
    let fragmented;
    let initial_payload = if relays.is_none() && !exercise_media_repair {
        fragmented = (0u8..251).cycle().take(2051).collect::<Vec<_>>();
        fragmented.as_slice()
    } else {
        PAYLOAD
    };
    if mode == core_ffi::DataDelivery::Reliable {
        let updates = publication.updates()?;
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(state) = updates.next().await? {
                if state.execution == core_ffi::PublicationExecution::Installed {
                    return anyhow::Ok(());
                }
            }
            anyhow::bail!("Ordered publication closed before installation")
        })
        .await
        .map_err(|_| {
            anyhow::anyhow!("Ordered publisher not installed: {:?}", publication.state())
        })??;
    }
    if mode == core_ffi::DataDelivery::Reliable && local {
        let identity = (TRACK, PUBLISHER, pub_id.as_str());
        publication.send(initial_payload.to_vec()).await?;
        let first = await_reliable_record(&feed, identity, initial_payload).await?;
        feed.close().await?;
        let retired = initial_payload.iter().map(|byte| byte ^ 0x40).collect();
        publication.send(retired).await?;
        let replacement = subscribe_reliable(&viewer, ROOM, TRACK, PUBLISHER)?;
        let updates = replacement.updates()?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(state) = updates.next().await? {
                if state.execution == core_ffi::PublicationExecution::Installed {
                    anyhow::ensure!(state.source_track_id.as_deref() == Some(pub_id.as_str()));
                    return anyhow::Ok(());
                }
            }
            anyhow::bail!("replacement closed before installation")
        })
        .await??;
        let fresh = b"first complete record on the replacement";
        publication.send(fresh.to_vec()).await?;
        anyhow::ensure!(await_reliable_record(&replacement, identity, fresh).await? > first);
        let (late, _) = agent_for(
            viewer_ip,
            token("late-local-viewer", &["join", "subscribe"], 3600_u64)?.token,
        )?;
        let (denied, _) = agent_for(
            viewer_ip,
            token("denied-local-viewer", &["join"], 3600_u64)?.token,
        )?;
        prove_reliable_subscription_boundary(
            &publication,
            &replacement,
            (&late, &denied),
            (ROOM, TRACK, PUBLISHER, &pub_id),
        )
        .await?;
        viewer.close().await?;
        origin.close().await?;
        return Ok(Value::Null);
    }
    if mode == core_ffi::DataDelivery::Reliable {
        let live_sender = match data_repair {
            Some(DataRepair::Eviction { relay }) => relay,
            _ => publisher_ip,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !pulsebeam::sim_metrics::publisher_requested(&pub_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("Ordered WAN senders never became ready: {pub_id}"))?;
        let before = pulsebeam::sim_metrics::wan_live_data(live_sender, viewer_ip).0;
        publication.send(initial_payload.to_vec()).await?;
        let received = tokio::time::timeout(Duration::from_secs(3), feed.next())
            .await
            .context("first Ordered record did not assemble over WAN")??;
        anyhow::ensure!(
            matches!(received, Some(DataEvent::Message { publication_id, participant_id, data, .. })
                if publication_id == pub_id && participant_id == PUBLISHER && data == initial_payload),
            "first Ordered record changed over WAN"
        );
        anyhow::ensure!(
            pulsebeam::sim_metrics::wan_live_data(live_sender, viewer_ip)
                .0
                .saturating_sub(before)
                >= 2,
            "first Ordered record did not exercise fragmented WAN delivery"
        );
        let Some(data_repair) = data_repair else {
            viewer.close().await?;
            origin.close().await?;
            return Ok(Value::Null);
        };

        use pulsebeam::sim_metrics;

        const ANCHOR: &[u8] = b"one live position before the loss probe";
        let identity = (TRACK, PUBLISHER, pub_id.as_str());
        // Establish a working RTX path before evicting a different original.
        let relay = matches!(data_repair, DataRepair::Eviction { .. });
        for evict in [false, true] {
            // Anchor each probe to a single packet, independent of arrival order.
            let live_before_anchor = sim_metrics::wan_live_data(live_sender, viewer_ip).0;
            publication.send(ANCHOR.to_vec()).await?;
            await_reliable_record(&feed, identity, ANCHOR).await?;
            let (live_after_anchor, anchor, _) = sim_metrics::wan_live_data(live_sender, viewer_ip);
            anyhow::ensure!(
                live_after_anchor == live_before_anchor + 1,
                "expected exactly one authenticated WAN DATA anchor packet"
            );
            let position = anchor
                .checked_add(2)
                .context("WAN DATA position exhausted")?;
            let mask = if evict { 0x40 } else { 0x80 };
            let probe: Vec<_> = initial_payload.iter().map(|&byte| byte ^ mask).collect();
            if evict {
                sim_metrics::arm_wan_eviction(publisher_ip, live_sender, viewer_ip, Some(position));
            } else {
                sim_metrics::arm_wan_loss(live_sender, viewer_ip, position);
            }
            let outcome = check_ordered_loss(&publication, &feed, identity, probe, evict).await;
            let loss = sim_metrics::take_wan_loss().context("missing Ordered WAN loss probe")?;
            anyhow::ensure!(
                loss.dropped == Some(position)
                    && loss
                        .live_bounds_before_repair
                        .is_some_and(|(low, high)| low < position && position < high),
                "loss did not expose an interior WAN DATA hole at {position} on authenticated ingress: {loss:?}; SDK: {outcome:?}"
            );
            if evict {
                // RFC Fabric: a miss ends the request, even for ordered DATA.
                anyhow::ensure!(
                    loss.repaired.is_empty()
                        && loss.target_nacks == 1
                        && loss.target_rtx == 0
                        && loss.target_received == 0
                        && loss.eviction.as_ref().is_some_and(|eviction| {
                            eviction.evicted
                                && eviction.downstream_nacks > 0
                                && eviction.downstream_rtx == 0
                                && eviction.parent_nacks == 0
                                && !eviction.premature_parent_nack
                        }),
                    "relay cache miss escaped its hop: {loss:?}; SDK: {outcome:?}"
                );
                outcome.with_context(|| format!("Ordered SDK loss not signaled: {loss:?}"))?;
                println!("\n[simulation-premise] regional-path reliable-transit-repair");
                println!("[ordered-relay-eviction] position={position} {loss:?}");
                viewer.close().await?;
                origin.close().await?;
                return Ok(Value::Null);
            }
            anyhow::ensure!(
                // The trailing metrics for this burst may carry the same gap
                // across feedback reordering. They cannot earn a second RTX.
                (1..=2).contains(&loss.target_nacks)
                    && loss.target_rtx == 1
                    && loss.target_received == 1
                    && loss.repaired.len() == 1
                    && loss.repaired.contains(&position),
                "WAN DATA position {position} did not receive exact authenticated RTX: {loss:?}; SDK: {outcome:?}"
            );
            outcome
                .with_context(|| format!("repaired WAN DATA record did not assemble: {loss:?}"))?;
            if !relay {
                break;
            }
        }
        let (late, _) = agent_for(
            viewer_ip,
            token("late-viewer", &["join", "subscribe"], 3600_u64)?.token,
        )?;
        let (denied, _) = agent_for(
            viewer_ip,
            token("denied-viewer", &["join"], 3600_u64)?.token,
        )?;
        prove_reliable_subscription_boundary(
            &publication,
            &feed,
            (&late, &denied),
            (ROOM, TRACK, PUBLISHER, &pub_id),
        )
        .await?;
        viewer.close().await?;
        origin.close().await?;
        return Ok(Value::Null);
    }
    wait_payload(initial_payload, None, Duration::from_secs(8))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "remote payload not observed, subscription: {:?}",
                feed.state()
            )
        })??;
    if mode == core_ffi::DataDelivery::Unreliable {
        anyhow::ensure!(pulsebeam::sim_metrics::wan_live_data(publisher_ip, viewer_ip).0 >= 2);
        println!("\n[simulation-premise] regional-path unreliable-wan-fragments");
    }
    if let Some(relays) = relays {
        use pulsebeam::sim_metrics::{publisher_requested, wan_live_data};
        use pulsebeam_sim_net::{Path, set_pair};

        let mut transit = transit.into_iter();
        let primary = transit.next().unwrap().await?;
        let backup = transit.next().unwrap().await?;
        let receipts = || {
            relays.map(|relay| {
                [
                    wan_live_data(publisher_ip, relay),
                    wan_live_data(relay, viewer_ip),
                ]
            })
        };
        // Equal costs select router 2. Lose that session, then isolate the
        // viewer completely. Neither incident breaks the ownership channel.
        const ISOLATED: &[u8] = b"must not cross the retired WAN paths";
        let probe = async |selected: usize, payload: &[u8]| {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let before = receipts();
            anyhow::ensure!(publisher_requested(&pub_id));
            publication.send(payload.to_vec()).await?;
            let mut delivered = false;
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(500), async {
                loop {
                    match feed.next().await? {
                        Some(DataEvent::Message {
                            publication_id,
                            participant_id,
                            data,
                            ..
                        }) => {
                            anyhow::ensure!(
                                publication_id == pub_id && participant_id == PUBLISHER
                            );
                            anyhow::ensure!(data != ISOLATED, "partitioned payload escaped");
                            if data == payload {
                                anyhow::ensure!(!delivered, "duplicate SDK delivery");
                                delivered = true;
                            }
                        }
                        None => anyhow::bail!("subscription closed during the diamond probe"),
                        _ => {}
                    }
                }
            })
            .await
            {
                let result: anyhow::Result<()> = result;
                result?;
            }
            let after = receipts();
            let [up, down] = after[selected];
            let [prior, prior_down] = before[selected];
            anyhow::ensure!(
                delivered
                    && up.0 == prior.0 + 1
                    && down.0 == prior_down.0 + 1
                    && up.1 == down.1
                    && up.2 == down.2
                    && after[1 - selected] == before[1 - selected],
                "expected one unchanged DATA copy via relay {selected}: {before:?} -> {after:?}; delivered={delivered}"
            );
            if prior.0 != 0 {
                anyhow::ensure!(
                    (1..=450_000).contains(&up.2.wrapping_sub(prior.2)),
                    "DATA timestamp did not advance"
                );
            }
            anyhow::Ok(())
        };
        probe(0, b"primary path").await?;
        set_pair(relays[0], viewer_ip, Path::Partitioned)?;
        wait_payload(b"backup ready", None, Duration::from_secs(9))
            .await
            .context("diamond failed to switch to backup")??;
        probe(1, b"replacement path").await?;
        // Continuous traffic into the first partition exhausts its feedback
        // budget before control timeout. Reconnecting alone must not clear it.
        let status = primary.status(2, 4).await?;
        anyhow::ensure!(
            status.needs_requalification,
            "expected a stopped egress: {status:?}"
        );
        let withdrawn = primary.disable(2, 4).await?;
        set_pair(relays[1], viewer_ip, Path::Partitioned)?;
        let before = receipts();
        publication.send(ISOLATED.to_vec()).await?;
        tokio::time::timeout(Duration::from_secs(8), async {
            while publisher_requested(&pub_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("isolated viewer retained Demand")?;
        let after = receipts();
        anyhow::ensure!(
            after[0] == before[0]
                && after[1][0].0 == before[1][0].0 + 1
                && after[1][1] == before[1][1],
            "only the surviving upstream hop should receive the isolated probe: {before:?} -> {after:?}"
        );
        for relay in relays.into_iter().rev() {
            set_pair(relay, viewer_ip, Path::Open)?;
        }
        anyhow::ensure!(!backup.status(3, 4).await?.needs_requalification);
        anyhow::ensure!(primary.restore(withdrawn, 1232, 1231).await.is_err());
        primary.restore(withdrawn, 1232, 1232).await?;
        anyhow::ensure!(!primary.status(2, 4).await?.needs_requalification);
        // The first recovered branch can be the backup while the preferred
        // dialer is still backing off. Wait for actual delivery on router 2.
        tokio::time::timeout(Duration::from_secs(12), async {
            while receipts()[0][1].0 == after[0][1].0 {
                wait_payload(
                    b"fresh payload after WAN recovery",
                    Some(ISOLATED),
                    Duration::from_secs(12),
                )
                .await
                .with_context(|| format!("no fresh delivery after restore: {:?}", receipts()))??;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            anyhow::Ok(())
        })
        .await
        .with_context(|| {
            format!(
                "preferred relay did not recover: {:?}, viewer={:?}",
                receipts(),
                feed.state()
            )
        })??;
        probe(0, b"restored preferred path").await?;
    }
    // The partition can trigger a transport reconnect. Renewal itself must preserve the
    // connection that qualified for delivery, without replacing the subscription.
    let support = if relays.is_some() {
        viewer.support_report()
    } else {
        support
    };
    anyhow::ensure!(support.connection_id.is_some());
    let renewed = token(VIEWER, &["subscribe"], 7200_u64)?;
    renew(&viewer, renewed.token).await?;
    anyhow::ensure!(viewer.support_report() == support);
    if relays.is_some() {
        anyhow::ensure!(pulsebeam::sim_metrics::publisher_requested(&pub_id));
        publication.close().await?;
        anyhow::ensure!(
            publication
                .send(b"after withdrawal".to_vec())
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let state = feed.state();
                if !pulsebeam::sim_metrics::publisher_requested(&pub_id)
                    && state.source_status == core_ffi::SubscriptionSourceStatus::Unavailable
                    && state.source_track_id.is_none()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "publication withdrawal retained WAN sends or source: {:?}",
                feed.state()
            )
        })?;
        println!("\n[simulation-premise] regional-path latest-diamond-recover-withdraw");
    }
    if exercise_media_repair {
        let (listener, _) = agent_for(
            publisher_ip,
            token("local-listener", &["join", "subscribe"], 3600_u64)?.token,
        )?;
        let _audio = listener
            .room(ROOM.into())?
            .participant(PUBLISHER.into())?
            .audio(AUDIO.into())?
            .subscribe()?;
        listener.join(ROOM.into())?;
        let remote_audio = viewer
            .room(ROOM.into())?
            .participant(PUBLISHER.into())?
            .audio(AUDIO.into())?
            .subscribe()?;
        prove_wan_opus_repair(
            &origin,
            AUDIO,
            &remote_audio,
            repair_edges,
            &client,
            (publisher_ip, viewer_ip),
        )
        .await?;
        listener.close().await?;
    }
    viewer.close().await?;
    origin.close().await?;
    Ok(
        json!({"conn": support.connection_id, "pub": pub_id, "project": pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID.to_string(), "jti": renewed.jti.to_string()}),
    )
}

async fn check_ordered_loss(
    publication: &pulsebeam_agent_native::ffi::DataPublication,
    feed: &pulsebeam_agent_native::ffi::DataSubscription,
    identity: (&str, &str, &str),
    probe: Vec<u8>,
    evict: bool,
) -> anyhow::Result<()> {
    const LATER: &[u8] = b"live sequence evidence after the Ordered WAN loss";
    publication.send(probe.clone()).await?;
    // N is not the hop sequence. Before sending later sequence evidence,
    // require the targeted fragment to have actually consumed a transmission.
    // Otherwise client jitter can make it the undetectable final packet.
    tokio::time::timeout(Duration::from_secs(1), async {
        while !pulsebeam::sim_metrics::wan_primary_dropped() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("targeted primary never reached the WAN")?;
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match publication.send(LATER.to_vec()).await {
                Ok(()) => return anyhow::Ok(()),
                Err(pulsebeam_agent_native::ffi::NativeError::Operation { info })
                    if info.code == core_ffi::ErrorCode::CapacityExceeded =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    })
    .await
    .context("later Ordered WAN record could not be sent")??;
    if evict {
        let next = tokio::time::timeout(Duration::from_secs(3), feed.next()).await?;
        anyhow::ensure!(
            matches!(&next, Err(pulsebeam_agent_native::ffi::NativeError::Operation { info })
                        if info.code == core_ffi::ErrorCode::ContinuityLost),
            "expected continuity loss instead of a partial or later record: {next:?}"
        );
        return Ok(());
    }
    let repaired = await_reliable_record(feed, identity, &probe).await?;
    let later = await_reliable_record(feed, identity, LATER).await?;
    anyhow::ensure!(
        later > repaired,
        "Ordered WAN record sequence did not advance"
    );
    Ok(())
}

async fn await_reliable_record(
    feed: &pulsebeam_agent_native::ffi::DataSubscription,
    (track, publisher, source): (&str, &str, &str),
    expected: &[u8],
) -> anyhow::Result<u64> {
    use pulsebeam_agent_core::DataEvent;

    let observed = tokio::time::timeout(Duration::from_secs(3), feed.next())
        .await
        .context("timed out waiting for Ordered SDK assembly")??;
    let Some(DataEvent::Message {
        track_id,
        participant_id,
        publication_id,
        delivery,
        sequence,
        data,
        ..
    }) = observed
    else {
        anyhow::bail!("expected assembled Ordered SDK record, got {observed:?}");
    };
    anyhow::ensure!(
        track_id == track
            && participant_id == publisher
            && publication_id == source
            && delivery == core_ffi::DataDelivery::Reliable,
        "unexpected Ordered SDK record identity"
    );
    anyhow::ensure!(data == expected, "unexpected Ordered SDK record bytes");
    Ok(sequence)
}

async fn prove_reliable_subscription_boundary(
    publication: &pulsebeam_agent_native::ffi::DataPublication,
    original: &pulsebeam_agent_native::ffi::DataSubscription,
    (late, denied): (&Agent, &Agent),
    (room, track, publisher, source): (&str, &str, &str, &str),
) -> anyhow::Result<()> {
    late.join(room.into())?;
    let (_, refused) = tokio::try_join!(
        wait_connected_when(late, None, |_| true),
        prove_reliable_subscription_denied(denied, room, track, publisher)
    )?;

    let sent_at = tokio::time::Instant::now();
    let before_join = b"record delivered before late branch";
    publication.send(before_join.to_vec()).await?;
    let old_unit = await_reliable_record(original, (track, publisher, source), before_join).await?;
    let late_feed = subscribe_reliable(late, room, track, publisher)?;
    let updates = late_feed.updates()?;
    tokio::time::timeout_at(sent_at + Duration::from_millis(1500), async {
        while let Some(state) = updates.next().await? {
            if state.execution == core_ffi::PublicationExecution::Installed {
                anyhow::ensure!(state.source_track_id.as_deref() == Some(source));
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("late branch closed before binding")
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "late branch did not bind promptly after the prior Ordered record: {:?}",
            late_feed.state()
        )
    })??;
    let after_join = b"fresh record reaches late branch";
    publication.send(after_join.to_vec()).await?;
    let identity = (track, publisher, source);
    let (new_unit, joined_unit) = tokio::try_join!(
        await_reliable_record(original, identity, after_join),
        await_reliable_record(&late_feed, identity, after_join),
    )?;
    anyhow::ensure!(
        new_unit == joined_unit && new_unit > old_unit,
        "late branch did not advance past the prior Reliable unit"
    );
    assert_denied_data_stays_uninstalled(&refused).await?;
    late.close().await?;
    denied.close().await?;
    Ok(())
}

fn subscribe_reliable(
    agent: &Agent,
    room: &str,
    track: &str,
    publisher: &str,
) -> anyhow::Result<std::sync::Arc<pulsebeam_agent_native::ffi::DataSubscription>> {
    Ok(agent
        .room(room.into())?
        .participant(publisher.into())?
        .data(track.into())?
        .subscribe()?)
}

async fn prove_reliable_subscription_denied(
    denied: &Agent,
    room: &str,
    track: &str,
    publisher: &str,
) -> anyhow::Result<std::sync::Arc<pulsebeam_agent_native::ffi::DataSubscription>> {
    denied.join(room.into())?;
    wait_connected_when(denied, None, |_| true).await?;
    let refused = subscribe_reliable(denied, room, track, publisher)?;
    let updates = refused.updates()?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(state) = updates.next().await? {
            if let Some(error) = state.terminal_error {
                anyhow::ensure!(error.code == core_ffi::ErrorCode::PermissionDenied);
                anyhow::ensure!(
                    state.source_status == core_ffi::SubscriptionSourceStatus::Rejected
                        && state.accepted_revision.is_none()
                        && state.source_track_id.is_none()
                        && state.execution != core_ffi::PublicationExecution::Installed
                );
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("denied branch closed before rejection")
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "subscription without Subscribe permission was not rejected: {:?}",
            refused.state()
        )
    })??;

    Ok(refused)
}

async fn assert_denied_data_stays_uninstalled(
    refused: &pulsebeam_agent_native::ffi::DataSubscription,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        refused.state().source_track_id.is_none()
            && refused.state().execution != core_ffi::PublicationExecution::Installed
    );
    if let Ok(Ok(Some(_))) = tokio::time::timeout(Duration::from_millis(50), refused.next()).await {
        anyhow::bail!("denied subscription received a DATA event");
    }
    Ok(())
}

async fn prove_wan_opus_repair(
    origin: &Agent,
    track: &str,
    remote: &AudioSubscription,
    repair_edges: &[(SocketAddr, SocketAddr)],
    client: &NativeHost,
    (publisher_ip, viewer_ip): (IpAddr, IpAddr),
) -> anyhow::Result<()> {
    use pulsebeam::sim_metrics::{routing_counter, wan_opus_wire_peak, wan_repair};

    let source = origin.create_audio_input().await?;
    let publication = origin.audio(track.into())?.publish(Default::default())?;
    let _pipe = source.pipe_to(&publication)?;
    let updates = publication.updates()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        publication.ready().await?;
        while let Some(state) = updates.next().await? {
            if state.forwarding_requested {
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("Opus publication closed before forwarding demand")
    })
    .await??;

    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut timestamp = 0;
    let received = remote.frames()?;
    let before = routing_counter("fabric_network_opus_receive");
    let observation = client.observe_udp_rtp_pair(publisher_ip, viewer_ip);
    let mut decoded_pcm = false;
    let mut original = stock_opus_fixture()
        .first()
        .context("stock Opus packet")?
        .clone();
    anyhow::ensure!(original.payload[0] & 3 == 0, "single-frame stock Opus");
    // Fill the qualified Native UDP layout without changing the decoded audio.
    const UDP_CAP: usize = 1_232;
    const NATIVE_OPUS_PAYLOAD: usize = UDP_CAP - 40;
    let mut payload = vec![original.payload[0] | 3, 0x41];
    let mut remaining = NATIVE_OPUS_PAYLOAD - original.payload.len() - 1;
    while remaining > 255 {
        payload.push(255);
        remaining -= 255;
    }
    payload.push(u8::try_from(remaining - 1)?);
    payload.extend_from_slice(&original.payload[1..]);
    payload.resize(NATIVE_OPUS_PAYLOAD, 0);
    original.payload = payload;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let mut frame = original.clone();
                    frame.timestamp = timestamp;
                    timestamp += frame.samples_per_channel;
                    source.submit(InputFrame::Opus { frame }).await?;
                }
                frame = received.next() => {
                    let frame = frame?.context("remote Opus closed in clean window")?;
                    decoded_pcm |= frame.sample_rate_hz > 0
                        && frame.samples.iter().any(|&sample| sample != 0);
                    if decoded_pcm && routing_counter("fabric_network_opus_receive") > before {
                        return anyhow::Ok(());
                    }
                }
            }
        }
    })
    .await
    .with_context(|| format!(
        "fresh Native PCM from the provisioned Opus primary: endpoint RTP={:?}, WAN peak={}, WAN enqueued={}, WAN encode rejected={}, PCM={decoded_pcm}",
        observation.peaks(),
        wan_opus_wire_peak(),
        routing_counter("fabric_network_opus_receive").saturating_sub(before),
        routing_counter("fabric_wan_opus_encode_rejected"),
    ))??;
    let wire = observation.peaks();
    drop(observation);
    // Only this one Opus packet shape is in flight during the observation window.
    let wan = wan_opus_wire_peak();
    anyhow::ensure!(
        ([wire.sent, wire.received, wan])
            .into_iter()
            .all(|bytes| (1_217..=UDP_CAP).contains(&bytes)),
        "boundary-size Opus must fit each protected UDP leg: endpoints={wire:?}, WAN={wan}"
    );

    // Native audio has one observation mode per receiver. Keep the subscription
    // installed while switching from clean PCM to exact packets and back to PCM.
    received.close();
    let encoded = remote.observe(ReceiveMode::Encoded).await?;
    let publication_id = publication
        .state()
        .admission
        .publication_id
        .context("installed Opus publication")?;
    anyhow::ensure!(encoded.source_track_id().as_ref() == Some(&publication_id));
    let mut observed = false;
    let mut submitted = 0;
    let mut repair_wire = None;
    let mut frames = stock_opus_fixture().iter().cycle();
    let mut next_input = || {
        let mut frame = frames
            .next()
            .expect("stock Opus fixture is nonempty")
            .clone();
        frame.timestamp = timestamp;
        timestamp += frame.samples_per_channel;
        InputFrame::Opus { frame }
    };
    let mut edges = repair_edges.iter().copied();
    let mut armed = None;
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    source.submit(next_input()).await?;
                    submitted += 1;
                }
                update = encoded.next() => {
                    let frame = match update {
                        MediaStreamUpdate::Track { .. } => continue,
                        MediaStreamUpdate::Frame { frame } => frame,
                        other => anyhow::bail!("unexpected Opus observation: {other:?}"),
                    };
                    anyhow::ensure!(frame.track.generation == encoded.generation()
                        && frame.track.receiver == encoded.receiver());
                    let OutputFrame::Opus { payload, .. } = frame.frame else {
                        anyhow::bail!("expected encoded Opus");
                    };
                    if wan_repair::is_repaired_opus(&payload) {
                        let matching = stock_opus_fixture().iter().cycle().take(submitted)
                            .filter(|input| input.payload == payload).count();
                        anyhow::ensure!(matching == 1 && !observed, "ambiguous or duplicate repaired Opus output: matched={matching}, observed={observed}, edge={armed:?}, report={:?}", wan_repair::opus_report());
                        observed = true;
                    }
                    if armed.is_none() && payload != original.payload {
                        let edge = edges.next().ok_or_else(|| anyhow::anyhow!("missing WAN repair path"))?;
                        repair_wire = Some(client.observe_udp_rtp_pair(publisher_ip, viewer_ip));
                        wan_repair::arm(edge.0, edge.1, None);
                        armed = Some(edge);
                    } else if observed && let Some(report) = wan_repair::opus_report()
                        && let Some(late_offers) = report.late_original_offers
                    {
                        let first = report.dropped_repair.ok_or_else(|| anyhow::anyhow!("missing first repair fault"))?;
                        let repaired = report.opened_repair.ok_or_else(|| anyhow::anyhow!("next repair did not authenticate"))?;
                        anyhow::ensure!(report.primary_bytes + 2 <= UDP_CAP && report.nack_reports > 0, "expected a repairable primary and authenticated NACK: {report:?}");
                        anyhow::ensure!(first.0 < report.position && report.lost_attempts == 1 && report.repair_attempts == 1, "expected one RTX for each distinct primary: {report:?}");
                        anyhow::ensure!(repaired.0 == first.1 && repaired.0 != report.live && (1..32768).contains(&repaired.1.wrapping_sub(first.2)), "repair must advance on its negotiated RTX SSRC: {report:?}");
                        anyhow::ensure!(report.late_original_matches == Some(true), "repair changed the source image: {report:?}");
                        anyhow::ensure!(
                            report.repaired_timestamp == Some(report.live_wire_timestamp),
                            "repair changed canonical RTP timestamp: {report:?}"
                        );
                        anyhow::ensure!(report.repair_offers == 1 && late_offers == 0, "exact repair must queue once without delivering a late duplicate at {armed:?}: {report:?}");
                        let Some(edge) = edges.next() else { break; };
                        observed = false;
                        wan_repair::arm(edge.0, edge.1, Some(report.position));
                        armed = Some(edge);
                    }
                }
            }
        }
        encoded.close().await;
        let resumed = remote.frames()?;
        loop {
            tokio::select! {
                _ = tick.tick() => source.submit(next_input()).await?,
                frame = resumed.next() => {
                    let pcm = frame?.context("remote Opus closed after repair")?;
                    if pcm.sample_rate_hz > 0 && pcm.samples.iter().any(|&sample| sample != 0) {
                        return anyhow::Ok(());
                    }
                }
            }
        }
    }).await.map_err(|_| anyhow::anyhow!("WAN Opus repair did not converge: edge={armed:?} observed={observed}; {:?}; subscriber={:?}; ingress={}", wan_repair::opus_report(), remote.state(), routing_counter("fabric_network_opus_receive")))??;
    let wire = repair_wire
        .context("endpoint RTP observation at the WAN fault")?
        .peaks();
    anyhow::ensure!(
        [wire.sent, wire.received]
            .into_iter()
            .all(|bytes| (31..=UDP_CAP).contains(&bytes)),
        "expected protected Native Opus within the stock endpoint envelope during WAN repair: {wire:?}"
    );
    if repair_edges.len() == 1 {
        media_claims::emit(MediaClaim {
            predicate: "exact-source-position-repaired",
            source_endpoint: "native-rtc",
            receiver_endpoint: "native-rtc",
            direction: "publish-to-subscribe",
            path: "provisioned-wan",
            grade: "encoded",
            codec: "opus",
            structure: "stereo",
            admission: "admitted",
            startup: "warm",
            protection: "none",
            fault: "delayed-original-and-first-repair-loss",
            sample_min_frames: 1,
        })?;
    }
    publication.close().await?;
    source.close().await?;
    Ok(())
}

fn cli_path() -> anyhow::Result<PathBuf> {
    if let Some(path) = std::env::var_os("PULSEBEAM_INCIDENT_CLI") {
        return Ok(path.into());
    }
    let workspace = std::env::var_os("TEST_WORKSPACE").unwrap_or_else(|| "_main".into());
    let path = std::env::var_os("TEST_SRCDIR")
        .or_else(|| std::env::var_os("RUNFILES_DIR"))
        .map(PathBuf::from)
        .map(|root| root.join(workspace))
        .unwrap_or_default()
        .join("crates/pulsebeam-cli/pulsebeam-cli");
    anyhow::ensure!(
        path.is_file(),
        "incident CLI not found in runfiles: {}",
        path.display()
    );
    Ok(path)
}

fn check_relay_lifetimes(
    logs: &mut File,
    keys: &Value,
    preferred: NodeId,
    backup: NodeId,
    receiver: (NodeId, NonZeroU64),
) -> anyhow::Result<()> {
    logs.rewind()?;
    let mut export = String::new();
    logs.read_to_string(&mut export)?;
    let mut active = None;
    let mut peers = Vec::new();
    let mut intervals = std::collections::BTreeSet::new();
    for line in export.lines() {
        let record = serde_json::from_str::<Value>(line)?;
        let fields = &record["fields"];
        if fields["pub"] != keys["pub"] {
            continue;
        }
        let installed = match fields["event"].as_str() {
            Some("relay_installed") => true,
            Some("relay_removed") => false,
            _ => continue,
        };
        anyhow::ensure!(
            fields["node"] == receiver.0.to_string()
                && fields["incarnation"] == receiver.1.get()
                && fields["project"] == keys["project"]
                && fields["kind"] == "data"
                && fields["destinations"] == u64::from(installed),
            "incorrect relay scope: {fields}"
        );
        let peer = fields["peer"]
            .as_str()
            .context("missing relay peer")?
            .to_owned();
        let key = (
            fields["epoch"]
                .as_u64()
                .and_then(NonZeroU64::new)
                .context("missing supply generation")?,
            fields["label"]
                .as_u64()
                .and_then(NonZeroU64::new)
                .context("missing import generation")?,
        );
        if installed {
            anyhow::ensure!(
                intervals.insert(key) && active.is_none(),
                "overlapping or reused receive interval"
            );
            active = Some((key, peer.clone()));
            peers.push(peer);
        } else {
            anyhow::ensure!(
                active.take() == Some((key, peer)),
                "mismatched relay removal"
            );
        }
    }
    peers.dedup();
    anyhow::ensure!(
        active.is_none()
            && peers
                == [
                    preferred.to_string(),
                    backup.to_string(),
                    preferred.to_string()
                ],
        "unexpected relay lifetime after final withdrawal: {peers:?} {active:?}"
    );
    Ok(())
}

fn check_incident(
    logs: &mut File,
    keys: &Value,
    publisher: (NodeId, NonZeroU64),
    receiver: (NodeId, NonZeroU64),
) -> anyhow::Result<()> {
    logs.rewind()?;
    let mut export = String::new();
    logs.read_to_string(&mut export)?;
    for name in [
        "provisioned-stage",
        "origin-performer",
        "remote-audience",
        "cross-link-feed",
    ] {
        anyhow::ensure!(
            !export.contains(name),
            "incident export contains an application name"
        );
    }
    let records = export
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let time = |record: &Value| record["timestamp"].as_str().map(str::to_owned);
    let from = records
        .iter()
        .filter_map(time)
        .min()
        .ok_or_else(|| anyhow::anyhow!("no incident timestamps"))?;
    // The exclusive end is the renewal itself. Token lookup must still find
    // the connection that was active before this credential was accepted.
    let to = records
        .iter()
        .find(|record| {
            record["fields"]["event"] == "credential_renewed"
                && record["fields"]["jti"] == keys["jti"]
        })
        .and_then(time)
        .ok_or_else(|| anyhow::anyhow!("missing accepted renewal record"))?;
    let published_node = publisher.0.to_string();
    let receiver_node = receiver.0.to_string();
    anyhow::ensure!(
        records.iter().any(|record| {
            let fields = &record["fields"];
            fields["event"] == "relay_installed"
                && fields["pub"] == keys["pub"]
                && fields["node"] == receiver_node
                && fields["incarnation"] == receiver.1.get()
                && fields["peer"] == published_node
        }),
        "no correlated receive relay installed on the provisioned node"
    );
    let cli = cli_path()?;
    let project = keys["project"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing project scope"))?;
    for (flag, key) in [
        ("--conn", "conn"),
        ("--publication", "pub"),
        ("--jti", "jti"),
    ] {
        let selector = keys[key]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing {key} support key"))?;
        logs.rewind()?;
        let mut command = Command::new(&cli);
        command.args(["incident", "--from", &from, "--to", &to, flag, selector]);
        if flag == "--jti" {
            command.args(["--project", project]);
        }
        let output = command.stdin(Stdio::from(logs.try_clone()?)).output()?;
        anyhow::ensure!(
            output.status.success(),
            "incident --{key} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        anyhow::ensure!(
            report["intervals"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| {
                    row["start_evidence"]["event"] == "subscription_bound"
                        && row["start_evidence"]["pub"] == keys["pub"]
                })),
            "no observed binding for {flag}: {report}"
        );
        anyhow::ensure!(
            report["events"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|row| row["event"] == "relay_installed" && row["pub"] == keys["pub"])),
            "no relay event for {flag}: {report}"
        );
        if flag == "--jti" {
            anyhow::ensure!(
                report["ambiguous_token_match"] == false
                    && report["connections"]
                        .as_array()
                        .is_some_and(|rows| rows.len() == 1
                            && rows.first().is_some_and(|row| row["conn"] == keys["conn"]))
                    && report["token_matches"].as_array().is_some_and(|rows| {
                        rows.len() == 1
                            && rows.first().is_some_and(|row| {
                                row["event"] == "credential_renewed"
                                    && row["conn"] == keys["conn"]
                                    && row["project"] == project
                            })
                    }),
                "project-scoped renewal did not match the live connection: {report}"
            );
        }
    }
    Ok(())
}
