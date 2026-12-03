use pulsebeam::{
    node::{NodeBuilder, SimRegionalBoot},
    sim_metrics::regional_permit,
};
use pulsebeam_runtime::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::*;

const DIRECT_ROOM: &str = "direct-during-routed-recovery";
const DEADLINE: Duration = Duration::from_secs(5);

type Session = (SimRegionalBoot, PeerControl);
type FixturePort = (
    NodeId,
    (SimRegionalRole, SimRegionalRole),
    SimLinkCost,
    mpsc::Receiver<PeerControl>,
);

pub(in crate::tests::native_runtime::provisioned) struct Enrollment {
    pub(super) direct_origin: usize,
    pub(in crate::tests::native_runtime::provisioned) reports: mpsc::Sender<Online>,
    pub(in crate::tests::native_runtime::provisioned) restart: Option<oneshot::Receiver<()>>,
}

pub(in crate::tests::native_runtime::provisioned) struct Online {
    index: usize,
    node: NodeId,
    boot: SimRegionalBoot,
    ports: Vec<(usize, mpsc::Sender<Session>)>,
}

thread_local! {
    static REFERENCE_AVAILABLE: Cell<bool> = const { Cell::new(true) };
}

struct RestoreReference;

impl Drop for RestoreReference {
    fn drop(&mut self) {
        REFERENCE_AVAILABLE.set(true);
    }
}

fn reference_sample() -> Option<i64> {
    REFERENCE_AVAILABLE.get().then(crate::sim_unix_nanos)
}

pub(in crate::tests::native_runtime::provisioned) async fn run_enrolled_fixture_node(
    index: usize,
    builder: impl Fn() -> NodeBuilder,
    mut options: Options,
    ports: Vec<FixturePort>,
    reports: mpsc::Sender<Online>,
    mut restart: Option<oneshot::Receiver<()>>,
) -> anyhow::Result<()> {
    let node_id = options
        .ownership_peers
        .first()
        .context("enrolled recovery node has no peers")?
        .local
        .0;
    options.enrolled_peers = std::mem::take(&mut options.ownership_peers)
        .into_iter()
        .map(|peer| pulsebeam::cluster::EnrolledPeer {
            listen: peer.listen,
            local: peer.local,
            remote: peer.remote,
            transport: peer.transport.endpoint,
            regional_control: peer.regional_control,
            relay_from: peer.relay_from,
            protected_egress_bps: peer.protected_egress_bps,
            authority_epoch: peer.authority_epoch,
            receipt_key: peer.receipt_key,
            peer_receipt_key: peer.peer_receipt_key,
        })
        .collect();
    options.clone().enroll_regional_boots().await?;
    loop {
        let mut node = builder().with_cluster(options.clone());
        if index == 3 {
            node = node.sim_utc_reference(reference_sample);
        }
        let mut senders = Vec::new();
        for (peer_index, (peer, _, cost, _)) in ports.iter().enumerate() {
            let (tx, rx) = mpsc::channel(1);
            node = node.with_sim_enrolled_regional_port(*peer, cost.clone(), rx);
            senders.push((peer_index, tx));
        }
        let (notify, boot) = oneshot::channel();
        let shutdown = CancellationToken::new();
        let run = node
            .with_sim_regional_boot_report(notify)
            .run(shutdown.clone());
        let report = async {
            let Ok(boot) = boot.await else {
                return anyhow::Ok(());
            };
            reports
                .send(Online {
                    index,
                    node: node_id,
                    boot,
                    ports: senders,
                })
                .await?;
            anyhow::Ok(())
        };
        let service = async {
            tokio::pin!(run);
            if let Some(restart) = restart.take() {
                tokio::select! {
                    result = &mut run => { result?; return anyhow::Ok(false); }
                    result = restart => result?,
                }
                shutdown.cancel();
                run.await?;
                Ok(true)
            } else {
                run.await?;
                Ok(false)
            }
        };
        if !tokio::try_join!(service, report)
            .with_context(|| format!("running enrolled regional node {index}"))?
            .0
        {
            return Ok(());
        }
        // The simulated reuseport receive pump can keep the closed RTC port
        // bound until its 50 ms liveness tick, even after the node has joined.
        sleep(Duration::from_millis(100)).await;
    }
}

fn connect(
    a: &Online,
    a_port: usize,
    b: &Online,
    b_port: usize,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let capacity = NonZeroUsize::new(64 * 1024).unwrap();
    let (ab, a_stream) = StreamControl::new_authenticated(capacity);
    let (ba, b_stream) = StreamControl::new_authenticated(capacity);
    a.ports[a_port].1.try_send((b.boot, ab))?;
    b.ports[b_port].1.try_send((a.boot, ba))?;
    Ok(tokio::task::spawn_local(bridge(
        a_stream,
        b_stream,
        ControlCounts::default(),
    )))
}

#[test]
fn routed_media_recovery() -> anyhow::Result<()> {
    let seed = crate::tests::common::sim_seed();
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = tempfile::tempdir()?;
    let (tls, _) = crate::tests::quic_data::sim_quic_tls()?;
    let (report, reports) = mpsc::channel(4);
    let (restart, restart_request) = oneshot::channel();
    let (mut sim, [origin, _, direct, recipient, client], _) = Fixture::cold_path_with_enrollment(
        seed,
        root.path(),
        tls,
        Some(Enrollment {
            direct_origin: 2,
            reports: report,
            restart: Some(restart_request),
        }),
    )?;
    sim.client(client, async move {
        observe_recovery([origin, direct, recipient, client], reports, restart)
            .await
            .map_err(Into::into)
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("regional routed media recovery: {error:#}"))
}

async fn observe_recovery(
    [origin, direct, recipient, client]: [IpAddr; 4],
    mut reports: mpsc::Receiver<Online>,
    restart: oneshot::Sender<()>,
) -> anyhow::Result<()> {
    let mut online: [Option<Online>; 4] = std::array::from_fn(|_| None);
    for _ in 0..online.len() {
        let node = next_boot(&mut reports).await?;
        let index = node.index;
        anyhow::ensure!(online[index].replace(node).is_none());
    }
    let [a, b, c, d] = online.map(Option::unwrap);
    let a_b = connect(&a, 0, &b, 0)?;
    let _b_c = connect(&b, 1, &c, 0)?;
    let _c_d = connect(&c, 1, &d, 0)?;
    let (publisher, _) = regional_agent(client, origin, "alice", &["join", "publish"])?;
    let (viewer, viewer_runtime) = regional_agent(
        client,
        recipient,
        "routed-viewer",
        &["discover", "subscribe"],
    )?;
    let routed_feed = subscribe_feed(&viewer)?;
    viewer_runtime.connect().await?;
    let viewer_generation = timeout(DEADLINE, wait_connected(&viewer, None))
        .await??
        .generation;
    let source = publish_feed(&publisher).await?;
    let original = warm(&source, &routed_feed, b"authorized-routed").await?;
    let watch = viewer.room(ROOM.into())?.watch(None)?;
    let (revision, _) = catalog_feed(&watch, 0, |id| id == Some(original.as_str()))
        .await
        .with_context(|| watch_summary(&watch))?;

    let key = pulsebeam_server::insecure_dev_api_key()?;
    let (direct_publisher, _) = regional_agent_in(
        client,
        direct,
        "alice",
        &["join", "publish"],
        &key,
        DIRECT_ROOM,
    )?;
    let (direct_viewer, direct_runtime) = regional_agent_in(
        client,
        recipient,
        "direct-viewer",
        &["subscribe"],
        &key,
        DIRECT_ROOM,
    )?;
    let direct_feed = subscribe_feed_in(&direct_viewer, DIRECT_ROOM)?;
    direct_runtime.connect().await?;
    let direct_generation = timeout(DEADLINE, wait_connected(&direct_viewer, None))
        .await??
        .generation;
    let direct_source = publish_feed_in(&direct_publisher, DIRECT_ROOM).await?;
    let direct_id = warm(&direct_source, &direct_feed, b"direct-before").await?;

    // Hold one real origin reply at its first hop, not on the transport bridge.
    let mut permit = regional_permit::hold(b.node, (a.node, a.boot.generation), original.clone());
    let queued = timeout(DEADLINE, &mut permit.queued)
        .await
        .context("no old DATA permit queued at the first hop")??;

    REFERENCE_AVAILABLE.set(false);
    let _restore_reference = RestoreReference;
    let cutoff = catalog_partial(&watch, revision).await?;
    anyhow::ensure!(warm(&direct_source, &direct_feed, b"direct-during").await? == direct_id);
    assert_cutoff(&source, &routed_feed, &watch)
        .await
        .context("old boot during cutoff")?;

    publisher.close().await?;
    a_b.abort();
    anyhow::ensure!(a_b.await.unwrap_err().is_cancelled());
    restart
        .send(())
        .map_err(|()| anyhow::anyhow!("source restart request closed"))?;
    let replacement = next_boot(&mut reports).await?;
    anyhow::ensure!(
        replacement.index == a.index
            && replacement.node == a.node
            && replacement.boot.generation > a.boot.generation
    );
    let _a_b = connect(&replacement, 0, &b, 0)?;
    let retired = timeout(DEADLINE, &mut permit.replacement)
        .await
        .context("first hop did not admit the successor boot")??;
    anyhow::ensure!(
        retired.successor == (replacement.node, replacement.boot.generation)
            && retired.pending_before
            && !retired.pending_after,
        "old DATA permit {queued:?} was not cancelled by boot replacement: {retired:?}"
    );
    let (new_publisher, _) = regional_agent(client, origin, "alice", &["join", "publish"])?;
    let new_source = publish_feed(&new_publisher).await?;
    assert_cutoff(&new_source, &routed_feed, &watch)
        .await
        .context("new boot before requalification")?;
    REFERENCE_AVAILABLE.set(true);
    let (_, fresh) = catalog_feed(&watch, cutoff, |id| id.is_some_and(|id| id != original))
        .await
        .with_context(|| watch_summary(&watch))?;
    let fresh = fresh.context("requalified catalog had no replacement source")?;
    receive_fresh(&new_source, &routed_feed, &fresh).await?;
    anyhow::ensure!(warm(&direct_source, &direct_feed, b"direct-after").await? == direct_id);
    anyhow::ensure!(
        viewer.snapshot().generation == viewer_generation
            && direct_viewer.snapshot().generation == direct_generation
    );
    println!("[simulation-premise] regional-path live-routed-clock-loss-recovery");
    println!("[simulation-premise] regional-path stale-old-boot-reply-retired");
    Ok(())
}

async fn receive_fresh(
    source: &DataPublication,
    feed: &DataSubscription,
    publication: &str,
) -> anyhow::Result<()> {
    use pulsebeam_agent_core::DataEvent;
    const CONTENT: &[u8] = b"qualified-fresh-content";
    let send = async {
        let mut ticks = tokio::time::interval(Duration::from_millis(75));
        loop {
            ticks.tick().await;
            source.send(CONTENT.to_vec(), None).await?;
        }
    };
    let receive = async {
        while let Some(event) = feed.next().await? {
            if let DataEvent::Message {
                publication_id,
                participant_id,
                track_id,
                delivery,
                data,
                ..
            } = event
            {
                anyhow::ensure!(
                    publication_id == publication
                        && participant_id == "alice"
                        && track_id == "feed"
                        && delivery == core_ffi::DataDelivery::Latest
                        && data == CONTENT,
                    "first recovered output was not new authorized content: {publication_id}, {data:?}"
                );
                return Ok(());
            }
        }
        anyhow::bail!("routed feed closed before fresh content")
    };
    timeout(DEADLINE, async {
        tokio::select! {
            result = receive => result,
            result = send => result,
        }
    })
    .await
    .context("no content from the fresh qualified boot")?
}

async fn next_boot(reports: &mut mpsc::Receiver<Online>) -> anyhow::Result<Online> {
    timeout(DEADLINE, reports.recv())
        .await
        .context("regional boot did not start")?
        .context("regional boot reports closed")
}

fn watch_summary(watch: &Watch) -> String {
    let state = watch.state();
    let rows = state.participants.map(|participants| {
        participants
            .iter()
            .map(|participant| (participant.id(), participant.tracks()))
            .collect::<Vec<_>>()
    });
    format!(
        "catalog {:?} revision {} rows {rows:?}",
        state.status, state.observation_revision
    )
}

async fn catalog_partial(watch: &Watch, after: u64) -> anyhow::Result<u64> {
    let updates = watch.updates()?;
    timeout(DEADLINE, async {
        while let Some(state) = updates.next().await? {
            anyhow::ensure!(
                !state.status.is_terminal(),
                "catalog failed: {:?}",
                state.error
            );
            if state.observation_revision > after && state.status == core_ffi::WatchStatus::Partial
            {
                anyhow::ensure!(
                    state.participants.is_some_and(|rows| rows.is_empty()),
                    "partial catalog retained a routed row"
                );
                return Ok(state.observation_revision);
            }
        }
        anyhow::bail!("regional watch closed")
    })
    .await
    .context("clock loss did not degrade the routed catalog")?
}

async fn assert_cutoff(
    source: &DataPublication,
    feed: &DataSubscription,
    watch: &Watch,
) -> anyhow::Result<()> {
    use pulsebeam_agent_core::DataEvent;
    let observe = async {
        while let Some(event) = feed.next().await? {
            if let DataEvent::Message {
                publication_id,
                data,
                ..
            } = event
            {
                anyhow::bail!("routed content after cutoff: {publication_id} {data:?}");
            }
        }
        anyhow::bail!("routed subscription closed after cutoff")
    };
    let publish = async {
        for _ in 0..8 {
            anyhow::ensure!(
                watch.state().status == core_ffi::WatchStatus::Partial,
                "catalog recovered without a reference"
            );
            let binding = feed.state();
            anyhow::ensure!(
                binding.source_track_id.is_none(),
                "routed subscription has a source after cutoff: {binding:?}"
            );
            source
                .send(b"live-source-during-cutoff".to_vec(), None)
                .await?;
            sleep(Duration::from_millis(100)).await;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        result = observe => result,
        result = publish => result,
    }
}
