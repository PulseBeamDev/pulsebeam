use pulsebeam::{
    cluster::{MembershipOptions, ReceiptPeer, fabric::provision::MemberConfig},
    node::{NodeBuilder, OwnershipPort, SimRegionalBoot},
};
use pulsebeam_runtime::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::*;

const DIRECT_ROOM: &str = "direct-during-routed-recovery";
const DEADLINE: Duration = Duration::from_secs(5);

type Session = (SimRegionalBoot, PeerControl);

pub(in crate::tests::webrtc_runtime::provisioned) struct Enrollment {
    reports: mpsc::Sender<Online>,
    restart: Option<oneshot::Receiver<()>>,
}

struct Online {
    index: usize,
    node: NodeId,
    boot: SimRegionalBoot,
    ports: Vec<mpsc::Sender<Session>>,
}

impl Enrollment {
    pub(in crate::tests::webrtc_runtime::provisioned) const DIRECT_ROOM: &'static str = DIRECT_ROOM;
    pub(in crate::tests::webrtc_runtime::provisioned) fn for_member(
        &mut self,
        index: usize,
    ) -> Self {
        Self {
            reports: self.reports.clone(),
            restart: if index == 0 {
                self.restart.take()
            } else {
                None
            },
        }
    }

    pub(in crate::tests::webrtc_runtime::provisioned) async fn run(
        mut self,
        index: usize,
        builder: impl Fn() -> NodeBuilder,
        options: MembershipOptions,
        config: MemberConfig,
        peers: Vec<ReceiptPeer>,
    ) -> anyhow::Result<()> {
        let node_id = peers.first().context("missing ownership peer")?.local.0;
        let mut first = true;
        loop {
            let node = builder();
            let mut senders = Vec::new();
            let ports = peers
                .iter()
                .cloned()
                .map(|peer| {
                    let (tx, rx) = mpsc::channel(1);
                    senders.push(tx);
                    (peer, OwnershipPort::Enrolled(rx))
                })
                .collect();
            let deployment = OwnershipPort::prepare(config.clone(), ports).await?;
            if first {
                deployment.enroll(options.data_dir.clone()).await?;
                first = false;
            }
            let (notify, boot) = oneshot::channel();
            let shutdown = CancellationToken::new();
            let run = node.with_sim_regional_boot_report(notify).run_sim_edge(
                options.clone(),
                deployment,
                shutdown.clone(),
            );
            let report = async {
                let Ok(boot) = boot.await else {
                    return anyhow::Ok(());
                };
                self.reports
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
                if let Some(restart) = self.restart.take() {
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
        }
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
    a.ports[a_port].try_send((b.boot, ab))?;
    b.ports[b_port].try_send((a.boot, ba))?;
    Ok(tokio::task::spawn_local(bridge(a_stream, b_stream)))
}

#[test]
fn routed_media_recovery() -> anyhow::Result<()> {
    let seed = crate::tests::common::sim_seed();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = crate::tests::webrtc_runtime::cluster_dir()?;

    let (report, reports) = mpsc::channel(4);
    let (restart, restart_request) = oneshot::channel();
    let subnet = reserve_subnet();
    let [origin, relay, direct, recipient, client] =
        [1, 2, 3, 4, 5].map(|host| subnet_ip(subnet, host));
    let latency = Duration::from_millis(5);
    let mut sim = pulsebeam_sim_net::Config {
        seed,
        stop: Duration::from_secs(24),
        latency: latency..=latency,
        ..Default::default()
    }
    .hosts([origin, relay, direct, recipient, client])?;
    let mut members = super::super::fabric::install_members(
        &mut sim,
        root.path(),
        [origin, relay, direct, recipient],
        &[(0, 1), (1, 2), (2, 3)],
        seed,
        ROOM,
        super::super::fabric::Edges {
            regions: vec![
                NonZeroU64::MIN,
                NonZeroU64::new(2).unwrap(),
                NonZeroU64::new(2).unwrap(),
            ],
            receipt_pairs: vec![(0, 3), (2, 3)],
            enrollment: Some(Enrollment {
                reports: report,
                restart: Some(restart_request),
            }),
            ..Default::default()
        },
    )?;
    let relay = members.transit.pop().context("transit operator")?;
    sim.start(client, async move {
        observe_recovery([origin, direct, recipient, client], reports, restart, relay)
            .await
            .map_err(|error| format!("{error:#}").into())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("regional routed media recovery: {error:#}"))
}

async fn observe_recovery(
    [origin, direct, recipient, client]: [IpAddr; 4],
    mut reports: mpsc::Receiver<Online>,
    restart: oneshot::Sender<()>,
    relay: super::super::fabric::Transit,
) -> anyhow::Result<()> {
    let [a, c, d] = [
        next_boot(&mut reports).await?,
        next_boot(&mut reports).await?,
        next_boot(&mut reports).await?,
    ];
    let mut online = [a, c, d];
    online.sort_by_key(|node| node.index);
    let [a, c, d] = online;
    anyhow::ensure!((a.index, c.index, d.index) == (0, 2, 3));
    let a_d = connect(&a, 0, &d, 0)?;
    let _c_d = connect(&c, 0, &d, 1)?;
    let operator = relay.await?;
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

    let ticket = operator.disable(2, 1).await?;
    let cutoff = catalog_partial(&watch, revision).await?;
    anyhow::ensure!(warm(&direct_source, &direct_feed, b"direct-during").await? == direct_id);
    assert_cutoff(&source, &routed_feed, &watch)
        .await
        .context("old boot during cutoff")?;

    publisher.close().await?;
    a_d.abort();
    anyhow::ensure!(a_d.await.unwrap_err().is_cancelled());
    restart
        .send(())
        .map_err(|()| anyhow::anyhow!("source restart request closed"))?;
    let replacement = next_boot(&mut reports).await?;
    anyhow::ensure!(
        replacement.index == a.index
            && replacement.node == a.node
            && replacement.boot.generation > a.boot.generation
    );
    let _a_d = connect(&replacement, 0, &d, 0)?;
    let (new_publisher, _) = regional_agent(client, origin, "alice", &["join", "publish"])?;
    let new_source = publish_feed(&new_publisher).await?;
    assert_cutoff(&new_source, &routed_feed, &watch)
        .await
        .context("new boot before requalification")?;
    operator.restore(ticket, 1232, 1232).await?;
    let (_, fresh) = catalog_feed(&watch, cutoff, |id| id.is_some_and(|id| id != original))
        .await
        .with_context(|| watch_summary(&watch))?;
    let fresh = fresh.context("requalified catalog had no replacement source")?;
    // A late authenticated transport from the previous incarnation must
    // close without replacing the accepted successor's ownership stream.
    let (stale, mut wire) = StreamControl::new_authenticated(NonZeroUsize::new(64 * 1024).unwrap());
    d.ports[0].try_send((a.boot, stale))?;
    let (outgoing, _incoming) = wire.directions();
    anyhow::ensure!(
        timeout(DEADLINE, outgoing.recv()).await?.is_none(),
        "retired boot received ownership traffic"
    );
    receive_fresh(&new_source, &routed_feed, &fresh).await?;
    anyhow::ensure!(warm(&direct_source, &direct_feed, b"direct-after").await? == direct_id);
    anyhow::ensure!(
        viewer.snapshot()?.generation == viewer_generation
            && direct_viewer.snapshot()?.generation == direct_generation
    );
    println!("[simulation-premise] regional-path live-fabric-path-requalification");
    println!("[simulation-premise] regional-path stale-ownership-boot-retired");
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
            source.send(CONTENT.to_vec()).await?;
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
    let rows = state.page.map(|page| page.participants());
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
                    state
                        .page
                        .is_some_and(|page| page.participants().is_empty()),
                    "partial catalog retained a routed row"
                );
                return Ok(state.observation_revision);
            }
        }
        anyhow::bail!("regional watch closed")
    })
    .await
    .context("path withdrawal did not degrade the routed catalog")?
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
        // Catalog and exact source lookups refresh independently.
        timeout(DEADLINE, async {
            while feed.state().source_track_id.is_some()
                || watch.state().status != core_ffi::WatchStatus::Partial
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("cutoff did not reach both catalog and subscription")?;
        for _ in 0..8 {
            anyhow::ensure!(
                watch.state().status == core_ffi::WatchStatus::Partial,
                "catalog recovered before path requalification"
            );
            let binding = feed.state();
            anyhow::ensure!(
                binding.source_track_id.is_none(),
                "routed subscription has a source after cutoff: {binding:?}"
            );
            source.send(b"live-source-during-cutoff".to_vec()).await?;
            sleep(Duration::from_millis(100)).await;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        result = observe => result,
        result = publish => result,
    }
}
