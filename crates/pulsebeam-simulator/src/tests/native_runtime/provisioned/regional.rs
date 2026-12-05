use std::{
    cell::{Cell, RefCell},
    num::{NonZeroU16, NonZeroUsize},
    rc::Rc,
};

use pulsebeam::cluster::{RegionTree, SimLinkCost, SimRegionalRole};
use pulsebeam_agent_native::ffi::{DataPublication, DataSubscription, Watch};
use pulsebeam_core::auth::ApiPublicKey;
use pulsebeam_link::{PeerControl, StreamControl};
use pulsebeam_runtime::sync::mpsc;

use super::*;

mod authorization;
mod fanout;
mod playout;
mod recovery;
mod replay;
mod scale;

pub(super) use recovery::run_enrolled_fixture_node;

pub(super) async fn run_observed_peer(node: NodeBuilder, workers: usize) -> anyhow::Result<()> {
    let (control, mut execution) = mpsc::channel(1);
    let (startup, mut started) = mpsc::channel(1);
    let node = node
        .with_runtime_control(control)
        .with_sim_startup_notification(startup);
    let run = node.run(tokio_util::sync::CancellationToken::new());
    tokio::pin!(run);
    let witness = pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        let execution = execution.recv().await.context("peer worker control")?;
        started.recv().await.context("peer node startup")?;
        let previous = execution.with_snapshot(|snapshot| snapshot.map(|snapshot| snapshot.epoch));
        loop {
            let observed = execution.with_snapshot(|snapshot| {
                let snapshot = snapshot?;
                if previous.is_some_and(|epoch| snapshot.epoch <= epoch) {
                    return None;
                }
                let mut services = snapshot.pinned_service_types().collect::<Vec<_>>();
                services.sort_unstable();
                let residents = snapshot
                    .workers
                    .iter()
                    .map(|worker| worker.services.len())
                    .sum::<usize>();
                Some((snapshot.workers.len(), services, residents))
            });
            if let Some((worker_count, services, residents)) = observed {
                anyhow::ensure!(
                    worker_count == workers && residents == 0,
                    "peer-only node started {worker_count}/{workers} workers and {residents} endpoint residents"
                );
                let mut fabric_workers = services
                    .iter()
                    .filter_map(|&(_, worker, kind)| {
                        kind.ends_with("::MediaIngress").then_some(worker)
                    })
                    .collect::<Vec<_>>();
                fabric_workers.sort_unstable();
                anyhow::ensure!(
                    fabric_workers.into_iter().eq(0..workers),
                    "peer-only Fabric port composition: {services:?}"
                );
                anyhow::ensure!(
                    services.iter().all(|&(_, _, kind)| {
                        !kind.contains("::socket_ingress::Classifier")
                            && !kind.ends_with("::native_quic::bootstrap::service::SocketService")
                    }),
                    "peer-only node started an Edge client socket service: {services:?}"
                );
                tracing::info!(
                    ?services,
                    worker_count,
                    "observed peer-only execution composition"
                );
                return anyhow::Ok(());
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(25)).await;
        }
    });
    tokio::select! {
        result = &mut run => {
            result?;
            anyhow::bail!("peer node stopped before its composition was observed")
        }
        result = witness => { result.context("peer execution composition")??; }
    }
    run.await
}

pub(super) struct Fixture {
    roles: Vec<SimRegionalRole>,
    costs: Vec<[SimLinkCost; 2]>,
    streams: Vec<ControlBridge>,
    hierarchy: Option<Hierarchy>,
    pub(super) protection: Option<ProtectionFixture>,
    pub(super) foreign_registry: Option<(usize, pulsebeam_core::auth::KeyRegistry)>,
    pub(super) enrollment: Option<recovery::Enrollment>,
    pub(super) recipient_connection_limit: Option<NonZeroUsize>,
}

pub(super) struct ProtectionFixture {
    pub(super) viewer: usize,
    pub(super) wire_bps: NonZeroU64,
    pub(super) constrained_hop: Option<(usize, usize)>,
    pub(super) control: Option<pulsebeam_runtime::sync::oneshot::Sender<pulsebeam::link::Control>>,
}

impl ProtectionFixture {
    pub(super) fn egress_bps(&self, source: usize, destination: usize) -> NonZeroU64 {
        if self.constrained_hop == Some((source, destination)) {
            NonZeroU64::MIN
        } else {
            self.wire_bps
        }
    }
}

struct Hierarchy {
    regions: &'static [(&'static str, Option<&'static str>, &'static [usize])],
    borders: &'static [(usize, usize)],
    owner: usize,
}

type Port = (
    usize,
    (SimRegionalRole, SimRegionalRole),
    SimLinkCost,
    mpsc::Receiver<PeerControl>,
);

impl Fixture {
    pub(super) fn cold_path(
        seed: u64,
        root: &std::path::Path,
        tls: NativeQuicTls,
    ) -> anyhow::Result<(turmoil::Sim<'static>, [IpAddr; 3], Self)> {
        let (sim, [publisher, _, _, viewer, client], fixture) =
            Self::cold_path_with_enrollment(seed, root, tls, None)?;
        Ok((sim, [publisher, viewer, client], fixture))
    }

    fn cold_path_with_enrollment(
        seed: u64,
        root: &std::path::Path,
        tls: NativeQuicTls,
        enrollment: Option<recovery::Enrollment>,
    ) -> anyhow::Result<(turmoil::Sim<'static>, [IpAddr; 5], Self)> {
        Self::cold_path_configured(
            seed,
            root,
            Some(tls),
            enrollment,
            None,
            Duration::from_secs(24),
        )
    }

    fn cold_path_configured(
        seed: u64,
        root: &std::path::Path,
        tls: Option<NativeQuicTls>,
        enrollment: Option<recovery::Enrollment>,
        recipient_connection_limit: Option<NonZeroUsize>,
        duration: Duration,
    ) -> anyhow::Result<(turmoil::Sim<'static>, [IpAddr; 5], Self)> {
        use SimRegionalRole::{Gateway, Router};
        let mut fixture = Self {
            roles: vec![Router, Gateway, Gateway, Router],
            costs: vec![std::array::from_fn(|_| SimLinkCost::new(NonZeroU16::MIN)); 3],
            streams: Vec::new(),
            protection: None,
            foreign_registry: None,
            enrollment,
            recipient_connection_limit,
            hierarchy: Some(Hierarchy {
                regions: &[
                    ("parent", None, &[0, 1]),
                    ("child", Some("parent"), &[2, 3]),
                ],
                borders: &[(2, 1)],
                owner: 0,
            }),
        };
        let subnet = reserve_subnet();
        let [publisher, border_a, border_b, viewer, client] =
            [1, 2, 3, 4, 5].map(|host| subnet_ip(subnet, host));
        let latency = Duration::from_millis(5);
        let mut sim = turmoil::Builder::new()
            .min_message_latency(latency)
            .max_message_latency(latency)
            .simulation_duration(duration)
            .rng_seed(seed)
            .build();
        install_nodes(
            &mut sim,
            root,
            &[publisher, border_a, border_b, viewer],
            &[(0, 1), (1, 2), (2, 3)],
            seed,
            None,
            RoutingFixture::Regional(&mut fixture, tls),
        )?;
        Ok((
            sim,
            [publisher, border_a, border_b, viewer, client],
            fixture,
        ))
    }

    pub(super) fn connect(&mut self) {
        for control in &mut self.streams {
            control.connect();
        }
    }

    pub(super) fn node_role(&self, index: usize) -> pulsebeam::node::NodeRole {
        use pulsebeam::node::NodeRole;
        match self.roles[index] {
            SimRegionalRole::Edge => NodeRole::Edge,
            SimRegionalRole::Router => NodeRole::Combined,
            SimRegionalRole::Gateway => {
                if self
                    .enrollment
                    .as_ref()
                    .is_some_and(|plan| plan.direct_origin == index)
                {
                    NodeRole::Combined
                } else {
                    NodeRole::PeerOnly
                }
            }
        }
    }

    pub(super) fn region_tree(
        &self,
        identity: impl Fn(usize) -> (NodeId, NonZeroU64, ApiPublicKey),
    ) -> anyhow::Result<Option<RegionTree>> {
        let Some(hierarchy) = &self.hierarchy else {
            return Ok(None);
        };
        let regions: Vec<_> = hierarchy.regions.iter().map(|&(name, parent, nodes)| {
            let members: Vec<_> = nodes.iter().map(|&index| {
                let (node, generation, key) = identity(index);
                let owner = hierarchy.owner == index;
                json!({"node":node, "generation":generation, "role":self.roles[index], "catalog":owner, "media_key": owner.then_some(key), "boot_key": self.enrollment.as_ref().map(|_| key) })
            }).collect();
            json!({"name":name, "parent":parent, "members":members})
        }).collect();
        let borders: Vec<_> = hierarchy
            .borders
            .iter()
            .map(|&(child, parent)| json!({"child":identity(child).0, "parent":identity(parent).0}))
            .collect();
        Ok(Some(serde_json::from_value(
            json!({"regions":regions, "borders":borders}),
        )?))
    }

    pub(super) fn ports(&mut self, count: usize, edges: &[(usize, usize)]) -> Vec<Vec<Port>> {
        let mut ports: Vec<Vec<_>> = (0..count).map(|_| Vec::new()).collect();
        for (&(left, right), costs) in edges.iter().zip(&self.costs) {
            let (left_tx, left_rx) = mpsc::channel(1);
            let (right_tx, right_rx) = mpsc::channel(1);
            ports[left].push((
                right,
                (self.roles[left], self.roles[right]),
                costs[0].clone(),
                left_rx,
            ));
            ports[right].push((
                left,
                (self.roles[right], self.roles[left]),
                costs[1].clone(),
                right_rx,
            ));
            self.streams.push(ControlBridge {
                ports: [left_tx, right_tx],
                counts: ControlCounts::default(),
                task: None,
            });
        }
        ports
    }
}

type ControlCounts = Rc<Cell<[ControlTally; 2]>>;

#[derive(Clone, Copy, Default)]
struct ControlTally {
    frames: u64,
    bytes: u64,
}

struct ControlBridge {
    ports: [mpsc::Sender<PeerControl>; 2],
    counts: ControlCounts,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ControlBridge {
    fn connect(&mut self) {
        let [left, right] = self.ports.each_ref().map(|port| {
            let (peer, stream) =
                StreamControl::new_authenticated(NonZeroUsize::new(64 * 1024).unwrap());
            assert!(port.try_send(peer).is_ok());
            stream
        });
        self.task = Some(tokio::task::spawn_local(bridge(
            left,
            right,
            self.counts.clone(),
        )));
    }

    async fn disconnect(&mut self) {
        let task = self.task.take().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
}

async fn bridge(mut left: StreamControl, mut right: StreamControl, counts: ControlCounts) {
    let forwarded = |direction: usize, bytes: usize| {
        let mut next = counts.get();
        next[direction].frames += 1;
        next[direction].bytes += bytes as u64;
        counts.set(next);
    };
    let (from_left, to_left) = left.directions();
    let (from_right, to_right) = right.directions();
    tokio::select! {
        () = async { while let Some((bytes, _)) = from_left.recv().await {
            let size = bytes.len();
            if to_right.send(bytes).await.is_err() { break; }
            forwarded(0, size);
        } } => {},
        () = async { while let Some((bytes, _)) = from_right.recv().await {
            let size = bytes.len();
            if to_left.send(bytes).await.is_err() { break; }
            forwarded(1, size);
        } } => {},
    }
}

const EDGES: [(usize, usize); 5] = [(0, 2), (0, 3), (0, 1), (1, 2), (1, 3)];
const ROOM: &str = "regional-weighted";

#[test]
fn regional_weighted_routes_aggregate_child_demand() -> anyhow::Result<()> {
    use SimRegionalRole::{Edge, Router};

    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|value| value.parse::<u64>())
        .unwrap_or(Ok(NATIVE_RUNTIME_SEED))?;
    let _sim_clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3, 4].map(|host| subnet_ip(subnet, host));
    let client = subnet_ip(subnet, 5);
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(65))
        .rng_seed(seed)
        .build();
    let root = tempfile::tempdir()?;
    let mut fixture = Fixture {
        roles: vec![Router, Router, Edge, Edge],
        costs: [100, 100, 80, 80, 80]
            .map(|cost| std::array::from_fn(|_| SimLinkCost::new(NonZeroU16::new(cost).unwrap())))
            .into(),
        streams: Vec::new(),
        protection: None,
        foreign_registry: None,
        enrollment: None,
        recipient_connection_limit: None,
        hierarchy: None,
    };
    install_nodes(
        &mut sim,
        root.path(),
        &ips,
        &EDGES,
        seed,
        None,
        RoutingFixture::Regional(&mut fixture, None),
    )?;
    sim.client(client, async move {
        fixture.connect();
        prove_weighted(client, ips, fixture.costs, &mut fixture.streams)
            .await
            .map_err(Into::into)
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(15))
        .map_err(|error| anyhow::anyhow!("regional weighted routes: {error:#}"))
}

const REGION_EDGES: [(usize, usize); 2] = [(0, 1), (0, 2)];

fn single_region() -> Fixture {
    use SimRegionalRole::{Edge, Router};

    Fixture {
        roles: vec![Router, Edge, Edge],
        costs: vec![std::array::from_fn(|_| SimLinkCost::new(NonZeroU16::MIN)); REGION_EDGES.len()],
        streams: Vec::new(),
        hierarchy: Some(Hierarchy {
            regions: &[("region", None, &[0, 1, 2])],
            borders: &[],
            owner: 0,
        }),
        protection: None,
        foreign_registry: None,
        enrollment: None,
        recipient_connection_limit: None,
    }
}

#[test]
fn regional_wan_does_not_route_foreign_project_demand_for_the_same_names() -> anyhow::Result<()> {
    use pulsebeam_core::{
        auth::{DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, KeyRegistry, KeyRegistryEntry},
        identity::ProjectId,
    };

    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|value| value.parse::<u64>())
        .unwrap_or(Ok(NATIVE_RUNTIME_SEED))?;
    let _sim_clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3].map(|host| subnet_ip(subnet, host));
    let client = subnet_ip(subnet, 4);
    let root = tempfile::tempdir()?;
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(20))
        .rng_seed(seed)
        .build();
    let project = ProjectId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 55]);
    let dev_key = pulsebeam_server::insecure_dev_api_key()?;
    let (_, secret) = dev_key.rsplit_once('.').context("development key format")?;
    let foreign_key = format!("{project}.{}.{secret}", *DEVELOPMENT_API_KEY_ID);
    let registry = KeyRegistry::new(
        project,
        vec![KeyRegistryEntry {
            key_id: *DEVELOPMENT_API_KEY_ID,
            public_key: *DEVELOPMENT_API_PUBLIC_KEY,
        }],
    )?;
    let mut fixture = single_region();
    fixture.foreign_registry = Some((2, registry));
    install_nodes(
        &mut sim,
        root.path(),
        &ips,
        &REGION_EDGES,
        seed,
        None,
        RoutingFixture::Regional(&mut fixture, None),
    )?;
    sim.client(client, async move {
        fixture.connect();
        let observe = async {
            let (publisher, _) = regional_agent(client, ips[0], "alice", &["join", "publish"])?;
            let source = publish_feed(&publisher).await?;
            let (foreign, foreign_runtime) = regional_agent_with_key(
                client,
                ips[2],
                "viewer",
                &["discover", "subscribe"],
                &foreign_key,
            )?;
            let foreign_feed = subscribe_feed(&foreign)?;
            foreign_runtime.connect().await?;
            let neighbor =
                tokio::time::timeout(Duration::from_secs(5), wait_connected(&foreign, None))
                    .await
                    .context("foreign viewer did not connect")??;
            let (local, local_runtime) =
                regional_agent(client, ips[1], "viewer", &["discover", "subscribe"])?;
            let local_feed = subscribe_feed(&local)?;
            let local_watch = local.room(ROOM.into())?.watch(None)?;
            local_runtime.connect().await?;
            let initial = wait_connected(&local, None).await?;
            let original_id = warm(&source, &local_feed, b"same-project-wan").await?;
            let (_, local_id) = catalog_feed(&local_watch, 0, |id| id.is_some()).await?;
            anyhow::ensure!(local_id.as_deref() == Some(original_id.as_str()));
            let foreign_watch = foreign.room(ROOM.into())?.watch(None)?;
            let (foreign_empty, foreign_id) = catalog_feed(&foreign_watch, 0, |_| true).await?;
            anyhow::ensure!(
                foreign_id.is_none(),
                "foreign watch exposed local publication"
            );
            anyhow::ensure!(
                foreign_feed.state().source_track_id.is_none(),
                "foreign demand bound the other project's publication"
            );
            let counts = || {
                [ips[1], ips[2]].map(|viewer| pulsebeam::sim_metrics::wan_live_data(ips[0], viewer))
            };
            anyhow::ensure!(
                counts()[1].0 == 0,
                "foreign demand created a WAN data branch"
            );

            let (foreign_publisher, _) = regional_agent_with_key(
                client,
                ips[2],
                "alice",
                &["join", "publish"],
                &foreign_key,
            )?;
            let before = local_watch.state().observation_revision;
            local_runtime.reconnect().await?;
            let (reopened, (foreign_source, foreign_id)) = tokio::try_join!(
                async {
                    wait_connected(&local, initial.generation).await?;
                    let (revision, id) =
                        catalog_feed(&local_watch, before, |id| id.is_some()).await?;
                    anyhow::ensure!(
                        id.as_deref() == Some(original_id.as_str()),
                        "reconnected watch did not recover its scoped publication"
                    );
                    anyhow::Ok(revision)
                },
                async {
                    let foreign_source = publish_feed(&foreign_publisher).await?;
                    let delivered =
                        warm(&foreign_source, &foreign_feed, b"foreign-project-local").await?;
                    let (_, id) =
                        catalog_feed(&foreign_watch, foreign_empty, |id| id.is_some()).await?;
                    anyhow::ensure!(
                        id.as_deref() == Some(delivered.as_str()) && delivered != original_id,
                        "foreign watch did not discover its own disjoint publication"
                    );
                    anyhow::Ok((foreign_source, delivered))
                },
            )?;
            let recovered = warm(&source, &local_feed, b"reconnected-same-project").await?;
            anyhow::ensure!(recovered == original_id);
            probe(
                &source,
                &[&local_feed],
                b"after-foreign-publish",
                counts,
                [1, 0],
            )
            .await?;

            source.close().await?;
            let (withdrawn, _) = catalog_feed(&local_watch, reopened, |id| id.is_none()).await?;
            let replacement = publish_feed(&publisher).await?;
            let fresh = warm(&replacement, &local_feed, b"after-reconnect").await?;
            let (_, id) = catalog_feed(&local_watch, withdrawn, |id| id.is_some()).await?;
            anyhow::ensure!(
                id.as_deref() == Some(fresh.as_str())
                    && fresh != original_id
                    && fresh != foreign_id,
                "reconnected watch did not discover the fresh, scoped publication"
            );
            let neighbor_id =
                warm(&foreign_source, &foreign_feed, b"neighbor-after-reconnect").await?;
            let (_, id) = catalog_feed(&foreign_watch, foreign_empty, |id| id.is_some()).await?;
            anyhow::ensure!(
                neighbor_id == foreign_id && id.as_deref() == Some(foreign_id.as_str())
            );
            anyhow::ensure!(foreign.snapshot().generation == neighbor.generation);
            println!("[simulation-premise] regional-path cross-tenant-reconnect");
            Ok(())
        };
        observe.await.map_err(Into::into)
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .map_err(|error| anyhow::anyhow!("regional project isolation: {error:#}"))
}

async fn catalog_feed(
    watch: &Watch,
    after: u64,
    ready: impl Fn(Option<&str>) -> bool,
) -> anyhow::Result<(u64, Option<String>)> {
    let updates = watch.updates()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(state) = updates.next().await? {
            anyhow::ensure!(
                !state.status.is_terminal(),
                "regional watch failed: {:?}",
                state.error
            );
            if state.status != core_ffi::WatchStatus::Live || state.observation_revision <= after {
                continue;
            }
            anyhow::ensure!(state.room == ROOM && state.has_more == Some(false));
            let participants = state.participants.context("live catalog had no page")?;
            let mut publication = None;
            for participant in participants {
                anyhow::ensure!(
                    participant.id() == "alice",
                    "unexpected catalog participant"
                );
                for track in participant.tracks() {
                    anyhow::ensure!(
                        publication.is_none() && track.track_id == "feed" && !track.id.is_empty(),
                        "unexpected catalog publication: {track:?}"
                    );
                    publication = Some(track.id);
                }
            }
            if ready(publication.as_deref()) {
                return Ok((state.observation_revision, publication));
            }
        }
        anyhow::bail!("regional watch closed")
    })
    .await
    .with_context(|| format!("regional watch did not reach the expected live cut after {after}"))?
}

#[test]
fn regional_h264_protected_pair_withdraws_on_standby_loss() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::StandbyLoss)
}

#[test]
fn regional_h264_protected_playback_survives_abrupt_primary_loss() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::Playout(playout::Case::PrimaryLoss))
}

#[test]
fn regional_h264_protected_playback_survives_planned_primary_drain() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::Playout(playout::Case::PlannedDrain))
}

#[test]
fn regional_h264_protected_oracle_rejects_a_late_base_picture() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::Playout(playout::Case::LatePicture))
}

#[test]
fn regional_h264_protected_repair_uses_an_independent_relay() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::IndependentRepair)
}

#[test]
fn regional_h264_protected_pair_reports_isolation_and_recovers_degraded() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::TotalIsolation)
}

#[test]
fn regional_h264_protected_pair_refuses_a_constrained_hop() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::InsufficientCapacity)
}

#[test]
fn regional_h264_protected_late_viewer_decodes_without_periodic_idr() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::LateViewer)
}

#[derive(Clone, Copy, Debug)]
enum ProtectionCase {
    AuthorizationCutoff,
    LateViewer,
    StandbyLoss,
    Playout(playout::Case),
    IndependentRepair,
    TotalIsolation,
    InsufficientCapacity,
}

fn prove_h264_protection(scenario: ProtectionCase) -> anyhow::Result<()> {
    use crate::tests::{
        native_state::spatial_vp9::{expect_height, open_logical_h264},
        quic_data::{
            dd_video::{
                Graph, TRACK, connect_dd_publisher, replay_graph, replay_graph_on_feedback,
                replay_observed_h264,
            },
            sim_quic_tls,
        },
    };
    use SimRegionalRole::{Edge, Router};
    use pulsebeam::entity::{ProjectRoomKey, PublicationKey, RoomId, TrackKind};
    use pulsebeam_agent_quic::media::units::Codec;

    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|value| value.parse::<u64>())
        .unwrap_or(Ok(NATIVE_RUNTIME_SEED))?;
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3, 4].map(|host| subnet_ip(subnet, host));
    let client = subnet_ip(subnet, 5);
    let latency = Duration::from_millis(5);
    let mut sim = turmoil::Builder::new()
        .min_message_latency(latency)
        .max_message_latency(latency)
        .simulation_duration(Duration::from_secs(24))
        .rng_seed(seed)
        .build();
    let root = tempfile::tempdir()?;
    let (tls, roots) = sim_quic_tls()?;
    let (control, inspect) = pulsebeam_runtime::sync::oneshot::channel();
    let mut fixture = Fixture {
        roles: vec![Router, Router, Router, Edge],
        costs: [30, 60, 30, 60]
            .map(|cost| std::array::from_fn(|_| SimLinkCost::new(NonZeroU16::new(cost).unwrap())))
            .into(),
        streams: Vec::new(),
        hierarchy: Some(Hierarchy {
            regions: &[("region", None, &[0, 1, 2, 3])],
            borders: &[],
            owner: 0,
        }),
        foreign_registry: None,
        enrollment: None,
        recipient_connection_limit: None,
        protection: Some(ProtectionFixture {
            viewer: 3,
            wire_bps: NonZeroU64::new(2_000_000).unwrap(),
            constrained_hop: matches!(scenario, ProtectionCase::InsufficientCapacity)
                .then_some((2, 3)),
            control: Some(control),
        }),
    };
    let nodes = install_nodes(
        &mut sim,
        root.path(),
        &ips,
        &[(0, 1), (0, 2), (1, 3), (2, 3)],
        seed,
        None,
        RoutingFixture::Regional(&mut fixture, Some(tls)),
    )?;
    let key = pulsebeam_server::insecure_dev_api_key()?;
    let expires = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 60;
    let token = move |subject, allow: &[&str]| {
        pulsebeam_server::sign_participant_token(
            &key,
            &serde_json::from_value(json!([{"rooms":["stage"],"allow":allow}]))?,
            subject,
            expires,
        )
    };
    let publisher_name = "video-publisher";
    let publish = token(publisher_name, &["join", "publish"])?;
    let control_viewer = matches!(scenario, ProtectionCase::AuthorizationCutoff).then(|| {
        authorization::ControlViewer::install(
            &mut sim,
            subnet_ip(subnet, 6),
            ips[3],
            publisher_name,
            TRACK,
        )
    });
    sim.client(client, async move {
        fixture.connect();
        let inspect = inspect.await?;
        let (mut publisher, source) = connect_dd_publisher(
            (ips[0], 7070).into(),
            client,
            (ips[0], 3478).into(),
            roots,
            &publish.token,
            Codec::H264,
        )
        .await?;
        let id = source.publication_id();
        let room = ProjectRoomKey {
            project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room: RoomId::new("stage")?,
        };
        let publication = PublicationKey::new(TrackKind::Video, id.parse()?);
        let source_log = RefCell::new(playout::SourcePictures::default());
        let send = async {
            match scenario {
                ProtectionCase::Playout(_) => {
                    replay_observed_h264(&mut publisher, &source, &mut |picture| {
                        source_log.borrow_mut().record(picture)
                    })
                    .await
                }
                ProtectionCase::LateViewer => {
                    replay_graph_on_feedback(&mut publisher, &source, Graph::H264Temporal).await
                }
                _ => replay_graph(&mut publisher, &source, Graph::H264Temporal).await,
            }
        };
        let observe = async {
            anyhow::ensure!(
                !inspect
                    .media_protection(room, publication)
                    .await
                    .map_err(relay_error)?
            );
            if let Some(control_viewer) = control_viewer {
                return authorization::prove_cutoff(
                    client,
                    [ips[1], ips[2], ips[3]],
                    publisher_name,
                    TRACK,
                    id,
                    control_viewer,
                    || async {
                        inspect
                            .media_protection(room, publication)
                            .await
                            .map_err(relay_error)
                    },
                )
                .await;
            }
            if let ProtectionCase::Playout(case) = scenario {
                let viewer = token("video-viewer", &["join", "subscribe"])?;
                return playout::prove(
                    case,
                    &source_log,
                    playout::Route {
                        room,
                        publication,
                        primary: nodes[1],
                        relays: [ips[1], ips[2]],
                        edge: ips[3],
                        inspect: &inspect,
                        primary_control: &mut fixture.streams[2],
                    },
                    playout::Viewer {
                        client,
                        token: viewer.token,
                        publisher: publisher_name,
                        track: TRACK,
                        publication: id,
                    },
                )
                .await;
            }
            let (mut viewer, sink) = open_logical_h264(
                (ips[3], 7070).into(),
                NativeHost::bind(client)?,
                "video-viewer",
                publisher_name,
                TRACK,
                id,
            )
            .await?;
            expect_height(&sink, "H264 primary", 720, Duration::from_secs(4), true).await?;
            if matches!(scenario, ProtectionCase::LateViewer) {
                let refreshes = || pulsebeam::sim_metrics::routing_counter("fabric_wan_h264_refresh");
                let before = refreshes();
                let (_late, late_sink) = open_logical_h264(
                    (ips[3], 7070).into(),
                    NativeHost::bind(client)?,
                    "late-video-viewer",
                    publisher_name,
                    TRACK,
                    id,
                )
                .await?;
                expect_height(&late_sink, "feedback-only H264 late viewer", 720, Duration::from_secs(4), true).await?;
                anyhow::ensure!(refreshes() > before, "late viewer did not refresh the remote publisher");
                return Ok(());
            }
            let wait = |expected| {
                let inspect = &inspect;
                async move {
                    loop {
                        if inspect
                            .media_protection(room, publication)
                            .await
                            .map_err(relay_error)?
                            == expected
                        {
                            return anyhow::Ok(());
                        }
                        pulsebeam_runtime::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            };
            use pulsebeam_runtime::time::{Instant, sleep, timeout};
            if !matches!(scenario, ProtectionCase::InsufficientCapacity) {
                timeout(Duration::from_secs(4), wait(true))
                    .await.context("independent H264 paths never became warm")??;
            }
            let frame = || timeout(Duration::from_millis(350), async {
                loop {
                    if let Some(frame) = sink.try_next_frame() {
                        return frame;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            });
            match scenario {
                ProtectionCase::AuthorizationCutoff
                | ProtectionCase::LateViewer
                | ProtectionCase::Playout(_) => unreachable!("handled before warming the pair"),
                ProtectionCase::InsufficientCapacity => {
                    anyhow::ensure!(
                        !inspect.drain_media_relay(room, publication, nodes[1]).await.map_err(relay_error)?,
                        "drained a live primary with no qualified replacement"
                    );
                    for _ in 0..40 {
                        anyhow::ensure!(
                            !inspect.media_protection(room, publication).await.map_err(relay_error)?,
                            "underprovisioned hop admitted protection"
                        );
                        sleep(Duration::from_millis(25)).await;
                    }
                }
                ProtectionCase::IndependentRepair => {
                    use pulsebeam::sim_metrics::wan_repair;
                    wan_repair::arm_protected_h264(
                        ((ips[1], 7445).into(), (ips[3], 7445).into()),
                        ((ips[2], 7446).into(), (ips[3], 7446).into()),
                    );
                    timeout(Duration::from_secs(3), async {
                        loop {
                            if let Some(report) = wan_repair::protected_report()
                                && report.independent_offers != 0
                            {
                                break report;
                            }
                            sleep(Duration::from_millis(5)).await;
                        }
                    }).await.map_err(|_| anyhow::anyhow!(
                        "exact H264 repair did not arrive over the independent relay: {:?}",
                        wan_repair::protected_report(),
                    )).and_then(|report| {
                        anyhow::ensure!(report.dropped_live[0] >= 2 && report.dropped_live[1] == 1,
                            "all copies of the exact position must be lost: {report:?}");
                        anyhow::ensure!(report.independent_offers == 1 && report.repaired_timestamp == Some(report.timestamp),
                            "repair did not fill the original position exactly once: {report:?}");
                        Ok(())
                    })?;
                }
                ProtectionCase::TotalIsolation => {
                    let fresh_picture = async |previous: u32| {
                        timeout(Duration::from_secs(4), async {
                            loop {
                                if let Ok(picture) = frame().await {
                                    let delta = picture.rtp_timestamp.wrapping_sub(previous);
                                    if picture.height == 720 && delta > 0 && delta < (1 << 31) {
                                        return picture.rtp_timestamp;
                                    }
                                }
                            }
                        }).await.context("no newer 720p decode after restoring the WAN path")
                    };
                    let before = frame().await.context("no picture before losing both WAN arms")?;
                    for relay in [ips[1], ips[2]] {
                        turmoil::partition(relay, ips[3]);
                    }
                    timeout(Duration::from_secs(2), wait(false))
                        .await.context("protection remained admitted in isolation")??;
                    while sink.try_next_frame().is_some() {}
                    sleep(Duration::from_millis(400)).await;
                    anyhow::ensure!(sink.try_next_frame().is_none(), "viewer decoded during total WAN isolation");
                    // Restore only the primary. Playback may recover, but the
                    // still-isolated standby cannot justify protection again.
                    turmoil::repair(ips[1], ips[3]);
                    let degraded = fresh_picture(before.rtp_timestamp).await?;
                    anyhow::ensure!(!inspect.media_protection(room, publication).await.map_err(relay_error)?,
                        "a single restored path readmitted protection");
                    let mut watermark = degraded;
                    while let Some(picture) = sink.try_next_frame() {
                        watermark = picture.rtp_timestamp;
                    }
                    // Packet delivery can return even when feedback timeout has
                    // closed the old standby association.
                    turmoil::repair(ips[2], ips[3]);
                    fresh_picture(watermark).await?;
                }
                ProtectionCase::StandbyLoss => {
                    while sink.try_next_frame().is_some() {}
                    let mut previous = frame().await.context("no H264 picture before churn")?.rtp_timestamp;
                    for control_cut in [true, false, false] {
                        let transition = async {
                            if control_cut {
                                fixture.streams[3].disconnect().await;
                            } else {
                                turmoil::partition_oneway(ips[2], ips[3]);
                            }
                            timeout(Duration::from_secs(2), wait(false))
                                .await.context("protection stayed admitted without a fresh standby")??;
                            if control_cut {
                                fixture.streams[3].connect();
                            } else {
                                turmoil::repair_oneway(ips[2], ips[3]);
                            }
                            timeout(Duration::from_secs(4), wait(true))
                                .await.context("protection did not rewarm after standby rejoined")??;
                            anyhow::Ok(())
                        };
                        let playback = async {
                            loop {
                                let picture = frame().await.context("H264 decode deadline during standby churn")?;
                                let delta = picture.rtp_timestamp.wrapping_sub(previous);
                                anyhow::ensure!(picture.height == 720 && matches!(delta, 3000 | 6000 | 9000 | 12000),
                                    "H264 playback missed or rewound a base interval during churn: delta={delta}");
                                previous = picture.rtp_timestamp;
                            }
                        };
                        pulsebeam_runtime::select! { result = transition => result, result = playback => result }?;
                    }
                }
            }
            while sink.try_next_frame().is_some() {}
            expect_height(
                &sink,
                "H264 playback after the protection scenario",
                720,
                Duration::from_secs(3),
                true,
            )
            .await?;
            if matches!(scenario, ProtectionCase::TotalIsolation) {
                println!("[simulation-premise] regional-path both-arms-lost-stable-repair");
            }
            if matches!(scenario, ProtectionCase::StandbyLoss) {
                let traffic = || pulsebeam::sim_metrics::routing_counter("fabric_wan_protected_sent");
                anyhow::ensure!(traffic() > 0, "the warmed pair sent no protected packets");
                timeout(Duration::from_secs(2), viewer.remove_owned(1, 3))
                    .await.context("subscriber withdrawal was not confirmed")??;
                timeout(Duration::from_secs(4), wait(false))
                    .await.context("protection remained admitted without a subscriber")??;
                timeout(Duration::from_secs(4), async {
                    let mut counters = traffic();
                    let mut quiet_since = Instant::now();
                    while quiet_since.elapsed() < Duration::from_millis(500) {
                        sleep(Duration::from_millis(25)).await;
                        let current = traffic();
                        if current != counters {
                            quiet_since = Instant::now();
                            counters = current;
                        }
                    }
                }).await.context("WAN traffic did not quiesce after subscriber withdrawal")?;
            }
            Ok(())
        };
        pulsebeam_runtime::select! { result = observe => result, result = send => result }
            .map_err(Into::into)
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("regional H264 protection ({scenario:?}): {error:#}"))
}

const SIBLING_EDGES: [(usize, usize); 9] = [
    (0, 1),
    (1, 2),
    (2, 3),
    (2, 4),
    (3, 5),
    (4, 5),
    (5, 6),
    (5, 7),
    (7, 6),
];

#[test]
fn sibling_regions_share_a_wan_branch_and_reroute_without_replacing_the_source()
-> anyhow::Result<()> {
    use SimRegionalRole::{Edge, Gateway, Router};

    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|value| value.parse::<u64>())
        .unwrap_or(Ok(NATIVE_RUNTIME_SEED))?;
    let _sim_clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3, 4, 5, 6, 7, 8].map(|host| subnet_ip(subnet, host));
    let client = subnet_ip(subnet, 9);
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(48))
        .rng_seed(seed)
        .build();
    let root = tempfile::tempdir()?;
    let mut fixture = Fixture {
        roles: vec![
            Router, Gateway, Gateway, Gateway, Gateway, Router, Edge, Router,
        ],
        costs: (0..SIBLING_EDGES.len())
            .map(|_| std::array::from_fn(|_| SimLinkCost::new(NonZeroU16::MIN)))
            .collect(),
        streams: Vec::new(),
        protection: None,
        foreign_registry: None,
        enrollment: None,
        recipient_connection_limit: None,
        hierarchy: Some(Hierarchy {
            regions: &[
                ("parent", None, &[2]),
                ("left", Some("parent"), &[0, 1]),
                ("right", Some("parent"), &[3, 4, 5, 6, 7]),
            ],
            borders: &[(1, 2), (3, 2), (4, 2)],
            owner: 0,
        }),
    };
    install_nodes(
        &mut sim,
        root.path(),
        &ips,
        &SIBLING_EDGES,
        seed,
        None,
        RoutingFixture::Regional(&mut fixture, None),
    )?;
    sim.client(client, async move {
        fixture.connect();
        prove_siblings(client, ips, &fixture.costs[6], &mut fixture.streams)
            .await
            .map_err(|error| anyhow::anyhow!("{error:#}").into())
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(15))
        .map_err(|error| anyhow::anyhow!("sibling media: {error:#}"))
}

async fn prove_siblings(
    client: IpAddr,
    ips: [IpAddr; 8],
    direct_cost: &[SimLinkCost; 2],
    controls: &mut [ControlBridge],
) -> anyhow::Result<()> {
    let (publisher, _) = regional_agent(client, ips[0], "alice", &["join", "publish"])?;
    let source = publish_feed(&publisher).await?;
    let publisher_generation = publisher
        .snapshot()
        .generation
        .context("live sibling publisher")?;
    let world = fanout::World::new(&source, &ips, SIBLING_EDGES);
    world.probe("no-demand", &[], [0; 9]).await?;

    let (viewer_a, runtime_a) =
        regional_agent(client, ips[5], "viewer-a", &["discover", "subscribe"])?;
    let (viewer_b, runtime_b) = regional_agent(client, ips[6], "viewer-b", &["subscribe"])?;
    let a = subscribe_feed(&viewer_a)?;
    let b = subscribe_feed(&viewer_b)?;
    let watch = viewer_a.room(ROOM.into())?.watch(None)?;
    let empty = viewer_a
        .room(ROOM.into())?
        .video(Some(pulsebeam_agent_core::TrackFilter {
            participant_id: Some("alice".into()),
            track_id: Some("no-camera".into()),
        }))
        .subscribe()?;
    anyhow::ensure!(empty.state().status == pulsebeam_agent_core::CollectionStatus::Waiting);
    let empty_updates = empty.updates()?;
    runtime_a.connect().await?;
    runtime_b.connect().await?;
    let (_, publication) = catalog_feed(&watch, 0, |id| id.is_some()).await?;
    let publication = publication.context("sibling source absent from catalog")?;
    watch.close().await;
    let receiver_a = fanout::Receiver::new("viewer-a", &a, &publication);
    let receiver_b = fanout::Receiver::new("viewer-b", &b, &publication);
    let both = [(&receiver_a, true), (&receiver_b, true)];
    let receivers = [&receiver_a, &receiver_b];
    world.warm("siblings-ready", &receivers).await?;

    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(state) = empty_updates.next().await? {
            anyhow::ensure!(state.tracks.is_empty() && state.error.is_none());
            if state.status == pulsebeam_agent_core::CollectionStatus::Live {
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("empty collection closed before regional confirmation")
    })
    .await
    .context("confirm authorized empty regional scope")??;
    empty_updates.close();
    empty.close();

    let pattern = |border, viewer_hops: [usize; 3]| {
        let mut sends = [
            1,
            1,
            0,
            0,
            0,
            0,
            viewer_hops[0],
            viewer_hops[1],
            viewer_hops[2],
        ];
        sends[border] = 1;
        sends[border + 2] = 1;
        sends
    };
    let direct = [1, 0, 0];
    let relayed = [0, 1, 1];
    // Equal link weights permit either complete route, not a mix of the two.
    let shared = world.capture("shared-upstream", &both).await?;
    let primary = if world
        .require("shared-upstream", &shared, pattern(2, direct))
        .is_ok()
    {
        2
    } else {
        world.require(
            "shared-upstream on either equal-cost route",
            &shared,
            pattern(3, direct),
        )?;
        3
    };
    for cost in direct_cost {
        cost.set(NonZeroU16::new(30).unwrap());
    }
    let primary = tokio::time::timeout(Duration::from_secs(5), async {
        for attempt in 0.. {
            let phase = format!("sibling-cost-flip-{attempt}");
            let observation = world
                .capture_during_handoff(&phase, &receiver_a, &receiver_b)
                .await?;
            if observation.arrival(1).is_ok()
                && let Some(active) = [primary, 5 - primary].into_iter().find(|&border| {
                    world
                        .require(&phase, &observation, pattern(border, relayed))
                        .is_ok()
                })
            {
                return anyhow::Ok(active);
            }
        }
        unreachable!()
    })
    .await
    .context("sibling cost flip never moved the established viewer to the cheaper route")??;
    let generations = (
        viewer_a
            .snapshot()
            .generation
            .context("live sibling viewer A")?,
        viewer_b
            .snapshot()
            .generation
            .context("live sibling viewer B")?,
    );
    let (local_viewer, local_runtime) =
        regional_agent(client, ips[0], "local-video-viewer", &["subscribe"])?;
    local_runtime.connect().await?;
    prove_video_recovery(&publisher, &local_viewer, &viewer_a, ips, controls, primary).await?;
    world.warm("failover-ready", &receivers).await?;
    let alternate = 5 - primary;
    world
        .probe("alternate-gateway", &both, pattern(alternate, relayed))
        .await?;

    b.close().await?;
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let remaining = [(&receiver_a, true)];
    world
        .probe(
            "withdraw-while-gateway-down",
            &remaining,
            pattern(alternate, [0; 3]),
        )
        .await?;

    // Reopen both of the failed gateway's adjacencies, then make it the
    // only viable gateway. Either initial choice must support this round trip.
    for link in [primary, primary + 2] {
        let (from, to) = SIBLING_EDGES[link];
        turmoil::repair(ips[from], ips[to]);
        controls[link].connect();
    }
    withdraw_sibling_gateway(ips, controls, alternate).await;
    world.warm("rejoin-ready", &[&receiver_a]).await?;
    world
        .probe("rejoined-gateway", &remaining, pattern(primary, [0; 3]))
        .await?;
    anyhow::ensure!(
        viewer_a.snapshot().generation == Some(generations.0)
            && viewer_b.snapshot().generation == Some(generations.1)
            && publisher.snapshot().generation == Some(publisher_generation)
    );

    a.close().await?;
    tokio::time::sleep(Duration::from_millis(1400)).await;
    world.probe("all-withdrawn", &[], [0; 9]).await?;
    println!("[simulation-premise] regional-path cost-flip-gateway-loss-withdraw");
    Ok(())
}

async fn withdraw_sibling_gateway(ips: [IpAddr; 8], controls: &mut [ControlBridge], border: usize) {
    for link in [border, border + 2] {
        let (from, to) = SIBLING_EDGES[link];
        turmoil::partition(ips[from], ips[to]);
        controls[link].disconnect().await;
    }
}

async fn prove_video_recovery(
    publisher: &Agent,
    local_viewer: &Agent,
    viewer: &Agent,
    ips: [IpAddr; 8],
    controls: &mut [ControlBridge],
    cut: usize,
) -> anyhow::Result<()> {
    use pulsebeam_testdata::QualityVideoSource::{One, Zero};

    let publication = publisher.video("camera".into())?.publish(None)?;
    let input = publisher.create_video_input(Default::default()).await?;
    let _pipe = input.pipe_to(&publication)?;
    let subscribe = |viewer: &Agent| -> anyhow::Result<_> {
        Ok(viewer
            .room(ROOM.into())?
            .participant("alice".into())?
            .video("camera".into())?
            .subscribe(None)?)
    };
    let local = subscribe(local_viewer)?;
    let generation = viewer.snapshot().generation.context("viewer generation")?;
    let pictures = [StandbyPicture::new(Zero)?, StandbyPicture::new(One)?];
    let selected = Cell::new(0);
    let pump = async {
        loop {
            input
                .submit(pictures[selected.get()].input(input.capture_time_us().await?))
                .await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let scenario = async {
        tokio::time::timeout(Duration::from_secs(5), publication.ready())
            .await
            .context("install sibling video sender")??;
        wait_mixed_video_installed(&local)
            .await
            .context("install local camera demand")?;
        let local_generation = local_viewer
            .snapshot()
            .generation
            .context("local video viewer generation")?;
        let local_frames = local.frames()?;
        decode_standby_picture(|| local_frames.next(), local_generation, &pictures, 0)
            .await
            .context("establish live publisher video before remote demand")?;
        let collection = viewer
            .room(ROOM.into())?
            .video(Some(pulsebeam_agent_core::TrackFilter {
                participant_id: Some("alice".into()),
                track_id: Some("camera".into()),
            }))
            .subscribe()?;
        let updates = collection.updates()?;
        let source = publication
            .state()
            .admission
            .publication_id
            .context("camera publication ID")?;
        let next_camera = async || {
            while let Some(state) = updates.next().await? {
                anyhow::ensure!(state.error.is_none() && state.tracks.len() <= 1);
                if let Some(camera) = state.tracks.into_iter().next() {
                    anyhow::ensure!(camera.publication_id == source);
                    return Ok(camera.track.frames()?);
                }
            }
            anyhow::bail!("collection closed before camera admission")
        };
        let frames = tokio::time::timeout(Duration::from_secs(5), next_camera())
            .await
            .context("install remote sibling camera collection")??;
        let before = decode_standby_picture(|| frames.next(), generation, &pictures, 0)
            .await
            .context("decode before border failover")?;
        withdraw_sibling_gateway(ips, controls, cut).await;
        // Only post-fault submissions contain this picture; buffered pre-fault output cannot pass.
        selected.set(1);
        decode_standby_picture(|| local_frames.next(), local_generation, &pictures, 1)
            .await
            .context("unaffected local viewer did not decode post-cut content")?;
        let mut rebound: Option<Arc<pulsebeam_agent_native::ffi::VideoFrames>> = None;
        let after = decode_picture_within(
            async || {
                if let Some(reader) = &rebound {
                    return reader.next().await;
                }
                if let Some(picture) = frames.next().await? {
                    return Ok(Some(picture));
                }
                // A retired reader cannot reacquire on its old admission.
                let reader = next_camera().await.map_err(|error| {
                    pulsebeam_agent_native::ffi::NativeError::Operation {
                        info: pulsebeam_agent_core::ffi::ErrorInfo::new(
                            pulsebeam_agent_core::ffi::ErrorCode::Internal,
                            &format!("collection readmission: {error:#}"),
                        ),
                    }
                })?;
                rebound.insert(reader).next().await
            },
            generation,
            &pictures,
            1,
            Duration::from_secs(8),
        )
        .await
        .context("decode fresh video on the surviving border")?;
        if rebound.is_none() {
            anyhow::ensure!(before == after, "active frame stream changed receivers");
        }
        let state = collection.state();
        anyhow::ensure!(state.tracks.len() == 1 && state.tracks[0].publication_id == source);
        collection.close();
        let active = rebound.as_ref().unwrap_or(&frames);
        anyhow::ensure!(
            tokio::time::timeout(Duration::from_secs(1), active.next())
                .await??
                .is_none()
        );
        updates.close();
        anyhow::Ok(())
    };
    tokio::select! { result = pump => result, result = scenario => result }
}

fn regional_agent(
    client: IpAddr,
    server: IpAddr,
    subject: &str,
    allow: &[&str],
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    regional_agent_with_key(
        client,
        server,
        subject,
        allow,
        &pulsebeam_server::insecure_dev_api_key()?,
    )
}

fn regional_agent_with_key(
    client: IpAddr,
    server: IpAddr,
    subject: &str,
    allow: &[&str],
    key: &str,
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    regional_agent_in(client, server, subject, allow, key, ROOM)
}

fn regional_agent_in(
    client: IpAddr,
    server: IpAddr,
    subject: &str,
    allow: &[&str],
    key: &str,
    room: &str,
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    let token = regional_token(subject, allow, key, room, Duration::from_secs(60))?;
    start_regional_agent(client, server, token, allow.contains(&"publish"))
}

fn regional_token(
    subject: &str,
    allow: &[&str],
    key: &str,
    room: &str,
    lifetime: Duration,
) -> anyhow::Result<String> {
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    Ok(pulsebeam_server::sign_participant_token(
        key,
        &serde_json::from_value(json!([{ "rooms": [room], "allow": allow }]))?,
        subject,
        wall + lifetime.as_secs(),
    )?
    .token)
}

fn start_regional_agent(
    client: IpAddr,
    server: IpAddr,
    token: String,
    publishes_h264: bool,
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    start_regional_agent_with_config(
        NativeHost::bind(client)?,
        server,
        token,
        create_http_client(),
        |config| {
            if publishes_h264 {
                config.media.video_input = VideoInput::EncodedH264;
            }
        },
    )
}

fn start_regional_agent_with_config(
    host: NativeHost,
    server: IpAddr,
    token: String,
    http: Box<dyn AsyncHttpClient>,
    configure: impl FnOnce(&mut Config),
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    let mut config = Config::new(pulsebeam_agent_core::AgentConfig {
        endpoint: format!("http://{server}:7070"),
        token,
        retry: Default::default(),
        log_level: Default::default(),
    });
    configure(&mut config);
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(http), move || host.runtime())?;
    tokio::task::spawn_local(actor);
    Ok((Agent::from_runtime(runtime.clone()), runtime))
}

async fn publish_feed(publisher: &Agent) -> anyhow::Result<Arc<DataPublication>> {
    publish_feed_in(publisher, ROOM).await
}

async fn publish_feed_in(publisher: &Agent, room: &str) -> anyhow::Result<Arc<DataPublication>> {
    let source = publisher
        .data("feed".into())?
        .publish(Some(core_ffi::DataPublishOptions {
            delivery: Some(core_ffi::DataDelivery::Latest),
            ..Default::default()
        }))?;
    publisher.join(room.into())?;
    wait_connected(publisher, None).await?;
    let updates = source.updates()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(state) = updates.next().await? {
            if state.execution == core_ffi::PublicationExecution::Installed {
                return Ok(());
            }
        }
        anyhow::bail!("publisher closed")
    })
    .await
    .context("publisher never installed")??;
    Ok(source)
}

fn subscribe_feed(viewer: &Agent) -> anyhow::Result<Arc<DataSubscription>> {
    subscribe_feed_in(viewer, ROOM)
}

fn subscribe_feed_in(viewer: &Agent, room: &str) -> anyhow::Result<Arc<DataSubscription>> {
    Ok(viewer
        .room(room.into())?
        .participant("alice".into())?
        .data("feed".into())?
        .subscribe()?)
}

async fn prove_weighted(
    client: IpAddr,
    ips: [IpAddr; 4],
    costs: Vec<[SimLinkCost; 2]>,
    control: &mut [ControlBridge],
) -> anyhow::Result<()> {
    let agent_for =
        |index: usize, subject, allow| regional_agent(client, ips[index], subject, allow);
    let (publisher, _) = agent_for(0, "alice", &["join", "publish"][..])?;
    let source = publish_feed(&publisher).await?;
    let publisher_generation = publisher.snapshot().generation.context("live publisher")?;
    let world = fanout::World::new(&source, &ips, EDGES);
    world.probe("metadata-only", &[], [0; 5]).await?;

    let hop_delay = Duration::from_millis(35);
    let _delay = world.delay([0, 2, 3], hop_delay);
    let (a, a_runtime) = agent_for(2, "viewer-a", &["discover", "subscribe"])?;
    let feed_a = subscribe_feed(&a)?;
    let watch = a.room(ROOM.into())?.watch(None)?;
    a_runtime.connect().await?;
    let (_, publication) = catalog_feed(&watch, 0, |id| id.is_some()).await?;
    let publication = publication.context("weighted source absent from catalog")?;
    watch.close().await;
    let receiver_a = fanout::Receiver::new("viewer-a", &feed_a, &publication);
    world.warm("direct-ready", &[&receiver_a]).await?;
    let direct_route = [1, 0, 0, 0, 0];
    let direct = world
        .probe("direct", &[(&receiver_a, true)], direct_route)
        .await?;
    world.calibrate(&direct, direct_route, 1)?;

    // The production counter is retained only for the intentional transition
    // overlap, not as the steady-state traffic witness.
    let counters =
        || EDGES.map(|(from, to)| pulsebeam::sim_metrics::wan_live_data(ips[from], ips[to]));
    for cost in costs.iter().skip(2).flatten() {
        cost.set(NonZeroU16::new(30).unwrap());
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        for sequence in 0u8.. {
            let payload = [b'h', sequence];
            let before = counters();
            source.send(payload.to_vec(), None).await?;
            let (_, data) = tokio::time::timeout(Duration::from_millis(250), receiver_a.next())
                .await
                .context("viewer lost media during the same-source handoff")??;
            anyhow::ensure!(data == payload, "wrong handoff unit");
            tokio::time::sleep(Duration::from_millis(110)).await;
            let after = counters();
            if after[3].0 > before[3].0 {
                anyhow::ensure!(
                    after[0].0 == before[0].0 + 1,
                    "the first relay packet must overlap the direct path"
                );
                anyhow::ensure!(
                    after[3].1 == after[0].1,
                    "overlap must carry the same source position"
                );
                anyhow::ensure!(
                    tokio::time::timeout(Duration::from_millis(80), receiver_a.next())
                        .await
                        .is_err(),
                    "overlap decoded twice"
                );
                return Ok::<_, anyhow::Error>(());
            }
        }
        unreachable!()
    })
    .await
    .context("replacement WAN path did not overlap the incumbent")??;
    // Let withdrawal reach the old sender before measuring steady-state fanout.
    tokio::time::sleep(Duration::from_millis(800)).await;
    world.warm("relay-ready", &[&receiver_a]).await?;
    let relay = world
        .probe("relay-a", &[(&receiver_a, true)], [0, 0, 1, 1, 0])
        .await?;
    let (direct_copies, direct_bytes) = direct.traffic();
    anyhow::ensure!(relay.traffic() == (2 * direct_copies, 2 * direct_bytes));
    let (direct_span, direct_arrival) = direct.timing()?;
    let (relay_span, relay_arrival) = relay.timing()?;
    anyhow::ensure!(
        direct_span == Duration::ZERO
            && relay_span >= hop_delay
            && relay_arrival >= direct_arrival + hop_delay / 2,
        "weighted timing with {hop_delay:?} per hop: direct span/arrival={direct_span:?}/{direct_arrival:?}, relay={relay_span:?}/{relay_arrival:?}"
    );
    eprintln!(
        "weighted direct: {direct_copies} copies, {direct_bytes} UDP bytes, arrival {direct_arrival:?}; relay: {:?} copies/bytes, arrival {relay_arrival:?}, hop span {relay_span:?}",
        relay.traffic()
    );

    let (b, b_runtime) = agent_for(3, "viewer-b", &["subscribe"])?;
    let feed_b = subscribe_feed(&b)?;
    b_runtime.connect().await?;
    let receiver_b = fanout::Receiver::new("viewer-b", &feed_b, &publication);
    world
        .warm("second-ready", &[&receiver_a, &receiver_b])
        .await?;
    let both = [(&receiver_a, true), (&receiver_b, true)];
    world.probe("both", &both, [0, 0, 1, 1, 1]).await?;

    // Stall just viewer B's last mile. Both WAN branches must still carry
    // exactly one copy, and viewer A must receive before B's link is released.
    turmoil::hold(ips[3], client);
    let (impaired, released_at) = tokio::join!(
        world.probe("viewer-b-held", &both, [0, 0, 1, 1, 1]),
        async {
            tokio::time::sleep(Duration::from_millis(140)).await;
            turmoil::release(ips[3], client);
            tokio::time::Instant::now()
        },
    );
    let impaired = impaired?;
    anyhow::ensure!(
        impaired.arrival(0)? < released_at && impaired.arrival(1)? >= released_at,
        "last-mile hold did not isolate viewer B"
    );

    feed_a.close().await?;
    let b_only = [(&receiver_b, true)];
    let relay_b = [0, 0, 1, 0, 1];
    // Observe child withdrawal before the independently expiring WAN windows roll over.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    world.probe("relay-b", &b_only, relay_b).await?;

    // Also verify forwarding recovers after the original upstream receive lease expires.
    tokio::time::sleep(Duration::from_secs(4)).await;
    world.warm("refresh-ready", &[&receiver_b]).await?;
    world.probe("refreshed", &b_only, relay_b).await?;

    let upstream_control = &control[2].counts;
    let control_before = upstream_control.get();
    let viewer_generation = b.snapshot().generation.context("live viewer B")?;
    turmoil::partition(ips[0], ips[1]);
    tokio::time::sleep(Duration::from_secs(7)).await;
    world
        .probe("blackholed", &[(&receiver_b, false)], [0; 5])
        .await?;
    anyhow::ensure!(
        upstream_control
            .get()
            .into_iter()
            .zip(control_before)
            .all(|(after, before)| after.frames > before.frames),
        "the same regional streams must stay active when the media path is blackholed"
    );
    turmoil::repair(ips[0], ips[1]);
    world.warm("path-restored", &[&receiver_b]).await?;
    world.probe("after-blackhole", &b_only, relay_b).await?;
    println!("[simulation-premise] regional-path media-blackhole-control-progress");
    anyhow::ensure!(b.snapshot().generation == Some(viewer_generation));

    // Isolate viewer B's control plane on both the active relay and the
    // direct fallback, without interrupting any UDP link.
    control[1].disconnect().await;
    control[4].disconnect().await;
    let lease_drain = tokio::time::Instant::now() + Duration::from_secs(12);
    tokio::time::sleep(Duration::from_millis(400)).await;
    world
        .probe("control-disconnected", &b_only, relay_b)
        .await?;
    // Outstanding declaration images live at most 10 seconds. Allow time
    // for upstream reconciliation as well before checking wire silence.
    tokio::time::sleep_until(lease_drain).await;
    world
        .probe("control-lease-expired", &[(&receiver_b, false)], [0; 5])
        .await?;
    let downstream_control = &mut control[4];
    let control_before = downstream_control.counts.get();
    downstream_control.connect();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !downstream_control
            .counts
            .get()
            .into_iter()
            .zip(control_before)
            .all(|(after, before)| after.frames > before.frames)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("relay control did not resume in both directions")?;
    // Relay control carries the offer; the pinned issuer lane must also
    // refresh its ownership view before the viewer can resume delivery.
    control[1].connect();
    world.warm("control-reconnected", &[&receiver_b]).await?;
    world.probe("control-restored", &b_only, relay_b).await?;
    println!("[simulation-premise] regional-path control-loss-media-lease-drain");
    anyhow::ensure!(
        b.snapshot().generation == Some(viewer_generation)
            && publisher.snapshot().generation == Some(publisher_generation)
    );

    feed_b.close().await?;
    tokio::time::sleep(Duration::from_secs(4)).await;
    world.probe("retired", &[], [0; 5]).await?;
    Ok(())
}

async fn expect(feed: &DataSubscription, payload: &[u8]) -> anyhow::Result<String> {
    use pulsebeam_agent_core::DataEvent;
    while let Some(event) = feed.next().await? {
        if let DataEvent::Message {
            participant_id,
            publication_id,
            data,
            ..
        } = event
            && data == payload
        {
            anyhow::ensure!(participant_id == "alice");
            return Ok(publication_id);
        }
    }
    anyhow::bail!("regional subscription closed")
}

async fn warm(
    source: &DataPublication,
    feed: &DataSubscription,
    payload: &[u8],
) -> anyhow::Result<String> {
    let publication = tokio::time::timeout(Duration::from_secs(9), async {
        let mut ticks = tokio::time::interval(Duration::from_millis(75));
        let delivered = expect(feed, payload);
        tokio::pin!(delivered);
        loop {
            tokio::select! {
                result = &mut delivered => return result,
                _ = ticks.tick() => { source.send(payload.to_vec(), None).await?; }
            }
        }
    })
    .await
    .with_context(|| {
        format!(
            "regional branch did not become ready for {}: {:?}",
            String::from_utf8_lossy(payload),
            feed.state()
        )
    })??;
    tokio::time::sleep(Duration::from_millis(250)).await;
    Ok(publication)
}

async fn probe<const N: usize>(
    source: &DataPublication,
    feeds: &[&DataSubscription],
    payload: &[u8],
    counters: impl Fn() -> [(u64, u64, u32); N],
    expected: [u64; N],
) -> anyhow::Result<()> {
    let before = counters();
    source.send(payload.to_vec(), None).await?;
    for feed in feeds {
        tokio::time::timeout(Duration::from_secs(2), expect(feed, payload))
            .await
            .with_context(|| {
                format!(
                    "regional probe {} was not delivered; handoffs before={before:?} after={:?}; subscription={:?}",
                    String::from_utf8_lossy(payload), counters(), feed.state()
                )
            })??;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let after = counters();
    let actual = std::array::from_fn(|i| after[i].0 - before[i].0);
    anyhow::ensure!(
        actual == expected,
        "WAN handoffs for {}: expected {expected:?}, got {actual:?}",
        String::from_utf8_lossy(payload)
    );
    let mut traversed =
        after
            .into_iter()
            .zip(expected)
            .filter_map(|((_, position, timestamp), count)| {
                (count != 0).then_some((position, timestamp))
            });
    if let Some(first) = traversed.next() {
        anyhow::ensure!(
            traversed.all(|unit| unit == first),
            "relay must preserve position and timestamp"
        );
    }
    Ok(())
}
