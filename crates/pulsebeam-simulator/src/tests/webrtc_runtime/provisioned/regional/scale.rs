use futures::future::try_join_all;

use super::*;

const ROOM_LIMIT: usize = 1_000_000;
const DEFAULT_ROOMS: usize = 16;
const WAVE_SIZE: usize = 256;
const BATCH: usize = 16;
const WAIT: Duration = Duration::from_secs(5);
const WITNESS_LIFETIME: Duration = Duration::from_secs(86_400);

#[test]
fn sparse_regional_rooms_isolate_catalog_and_delivery_under_churn() -> anyhow::Result<()> {
    let rooms = setting("PULSEBEAM_REGIONAL_SCALE_ROOMS", 1, ROOM_LIMIT)?.unwrap_or(DEFAULT_ROOMS);
    let duration = Duration::from_secs(24 + rooms as u64 / 8);
    let seed = crate::tests::common::sim_seed();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = crate::tests::webrtc_runtime::cluster_dir()?;
    // Keep each native host within its socket budget without reducing the
    // number of simultaneous rooms or sharing the stable viewer's transport.
    let subnet = reserve_subnet();
    let clients = (1..=u8::try_from(rooms.min(WAVE_SIZE).div_ceil(BATCH))?)
        .map(|i| subnet_ip(subnet, i))
        .collect::<Vec<_>>();
    let (mut sim, [origin, _, _, edge, client]) =
        super::super::fabric::chain_for(seed, root.path(), ROOM, duration, &clients)?;
    let mut batches = Vec::new();
    for host in clients {
        let (tx, mut rx) = mpsc::channel::<Batch>(1);
        batches.push(tx);
        sim.start(host, async move {
            let key = pulsebeam_server::insecure_dev_api_key()?;
            while let Some(batch) = rx.recv().await {
                let live = try_join_all(
                    batch
                        .rooms
                        .map(|room| join_tiny_room(host, edge, &key, room)),
                )
                .await?;
                let _ = batch.ready.send(());
                batch.release.await?;
                for agent in live {
                    agent.close().await?;
                }
                let _ = batch.drained.send(());
            }
            Ok(())
        })?;
    }
    sim.start(client, async move {
        exercise(client, origin, edge, rooms, &batches)
            .await
            .map_err(Into::into)
    })?;
    run_sim_or_timeout(&mut sim, duration)
        .map_err(|error| anyhow::anyhow!("regional scale profile: {error:#}"))
}

fn setting(key: &str, min: usize, max: usize) -> anyhow::Result<Option<usize>> {
    let Some(value) = std::env::var_os(key) else {
        return Ok(None);
    };
    let value: usize = value
        .to_str()
        .context("scale setting is not UTF-8")?
        .parse()?;
    anyhow::ensure!(
        (min..=max).contains(&value),
        "{key} must be in {min}..={max}"
    );
    Ok(Some(value))
}

async fn join_tiny_room(
    client: IpAddr,
    edge: IpAddr,
    key: &str,
    ordinal: usize,
) -> anyhow::Result<Arc<Agent>> {
    let room = format!("tiny-{ordinal:08}");
    let token = regional_token("member", &["join"], key, &room, Duration::from_secs(60))?;
    let (agent, _) = start_regional_agent(client, edge, token, false)?;
    agent.join(room.clone())?;
    let state = wait_connected(&agent, None).await?;
    anyhow::ensure!(state.room_id.as_deref() == Some(room.as_str()));
    Ok(agent)
}

struct Batch {
    rooms: std::ops::Range<usize>,
    ready: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
    drained: tokio::sync::oneshot::Sender<()>,
}

async fn exercise(
    client: IpAddr,
    origin: IpAddr,
    edge: IpAddr,
    rooms: usize,
    batches: &[mpsc::Sender<Batch>],
) -> anyhow::Result<()> {
    let key = pulsebeam_server::insecure_dev_api_key()?;
    let publisher = regional_token("alice", &["join", "publish"], &key, ROOM, WITNESS_LIFETIME)?;
    let (publisher, _) = start_regional_agent(client, origin, publisher, true)?;
    let source = publish_feed(&publisher).await?;
    let viewer = regional_token(
        "stable-viewer",
        &["discover", "subscribe"],
        &key,
        ROOM,
        WITNESS_LIFETIME,
    )?;
    let (viewer, runtime) = start_regional_agent(client, edge, viewer, false)?;
    let watch = viewer.room(ROOM.into())?.watch(None)?;
    let feed = subscribe_feed(&viewer)?;
    runtime.connect().await?;
    let (_, listed) = catalog_feed(&watch, 0, |entry| entry.is_some()).await?;
    let publication = warm(&source, &feed, b"scale-ready").await?;
    anyhow::ensure!(listed.as_deref() == Some(publication.as_str()));
    let generation = viewer
        .snapshot()?
        .generation
        .context("scale viewer not connected")?;
    let control = pulsebeam::sim_metrics::fabric_control;
    let delivery = async |stamp: Vec<u8>| {
        source.send(stamp.clone()).await?;
        let actual = tokio::time::timeout(WAIT, expect(&feed, &stamp))
            .await
            .context("established viewer lost delivery during room churn")??;
        anyhow::ensure!(actual == publication && viewer.snapshot()?.generation == Some(generation));
        Ok::<(), anyhow::Error>(())
    };
    let before = control();
    let started = tokio::time::Instant::now();
    for first in (0..rooms).step_by(WAVE_SIZE) {
        let last = (first + WAVE_SIZE).min(rooms);
        let mut live = Vec::new();
        for (index, base) in (first..last).step_by(BATCH).enumerate() {
            let host = batches
                .get(index)
                .context("missing client host for room batch")?;
            let (ready, joined) = tokio::sync::oneshot::channel();
            let (release, close) = tokio::sync::oneshot::channel();
            let (drained, done) = tokio::sync::oneshot::channel();
            host.send(Batch {
                rooms: base..(base + BATCH).min(last),
                ready,
                release: close,
                drained,
            })
            .await
            .map_err(|_| anyhow::anyhow!("scale host stopped"))?;
            joined.await?;
            live.push((release, done));
        }
        delivery(format!("scale-live-{first}").into_bytes()).await?;
        let (_, listed) = catalog_feed(&watch, 0, |entry| entry.is_some()).await?;
        anyhow::ensure!(listed.as_deref() == Some(publication.as_str()));
        for (release, done) in live {
            anyhow::ensure!(release.send(()).is_ok(), "scale host stopped");
            done.await?;
        }
        delivery(format!("scale-drained-{first}").into_bytes()).await?;
    }
    let after = control();
    let frames = after.0 - before.0;
    let bytes = after.1 - before.1;
    // Three duplex sessions, each idle direction sends one six-byte
    // framed Alive per second. A local join must not export room state.
    anyhow::ensure!(
        before.0 >= 6
            && (started.elapsed() < Duration::from_secs(2) || frames >= 6)
            && frames <= 6 * (started.elapsed().as_secs() + 1)
            && bytes == 6 * frames,
        "unexpected Fabric control during sparse churn: {frames} frames, {bytes} bytes"
    );
    println!(
        "regional-scale rooms={rooms} control_frames={} control_bytes={} elapsed_us={} peak_rss_kib={}",
        frames,
        bytes,
        started.elapsed().as_micros(),
        peak_rss_kib()?
    );
    watch.close().await;
    Ok(())
}

fn peak_rss_kib() -> anyhow::Result<u64> {
    std::fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|field| field.split_whitespace().next())
        .context("missing Linux peak RSS")?
        .parse()
        .context("invalid Linux peak RSS")
}
