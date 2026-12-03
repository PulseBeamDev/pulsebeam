use futures::future::try_join_all;
use http::StatusCode;

use super::*;

const ROOM_LIMIT: usize = 1_000_000;
const DEFAULT_CAPACITY: usize = 16;
const WAIT: Duration = Duration::from_secs(5);
const WITNESS_LIFETIME: Duration = Duration::from_secs(86_400);

#[test]
fn sparse_regional_rooms_isolate_catalog_and_delivery_at_capacity() -> anyhow::Result<()> {
    let capacity =
        setting("PULSEBEAM_REGIONAL_SCALE_CAPACITY", 2, 128)?.unwrap_or(DEFAULT_CAPACITY);
    let offered = setting("PULSEBEAM_REGIONAL_SCALE_ROOMS", 1, ROOM_LIMIT)?.map_or_else(
        || vec![capacity - 1, capacity, capacity + 1],
        |rooms| vec![rooms],
    );
    let duration = Duration::from_secs(24 + offered.iter().sum::<usize>() as u64 / 8);
    let seed = crate::tests::common::sim_seed();
    let _sim_clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = tempfile::tempdir()?;
    let (mut sim, [origin, _, _, edge, client], mut fixture) = Fixture::cold_path_configured(
        seed,
        root.path(),
        None,
        None,
        NonZeroUsize::new(capacity + 1),
        duration,
    )?;
    sim.client(client, async move {
        fixture.connect();
        exercise(client, origin, edge, &fixture.streams, capacity, &offered)
            .await
            .map_err(Into::into)
    });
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
) -> anyhow::Result<Option<Arc<Agent>>> {
    let room = format!("tiny-{ordinal:08}");
    let (observed, mut statuses) = tokio::sync::mpsc::channel(1);
    let http = Box::new(ObserveCreationStatus {
        http: create_http_client(),
        observed,
    });
    let token = regional_token("member", &["join"], key, &room, Duration::from_secs(60))?;
    let (agent, _) =
        start_regional_agent_with_config(NativeHost::bind(client)?, edge, token, http, |_| {})?;
    agent.join(room.clone())?;
    let status = tokio::time::timeout(WAIT, statuses.recv())
        .await
        .with_context(|| format!("no admission decision for {room}"))?;
    match status {
        Some(StatusCode::CREATED) => {
            let state = wait_connected(&agent, None).await?;
            anyhow::ensure!(state.room_id.as_deref() == Some(room.as_str()));
            Ok(Some(agent))
        }
        Some(StatusCode::SERVICE_UNAVAILABLE) => {
            anyhow::ensure!(agent.snapshot().room_id.is_none());
            agent.close().await?;
            Ok(None)
        }
        _ => anyhow::bail!("unexpected admission decision for {room}: {status:?}"),
    }
}

async fn exercise(
    client: IpAddr,
    origin: IpAddr,
    edge: IpAddr,
    streams: &[ControlBridge],
    capacity: usize,
    workloads: &[usize],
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
        .snapshot()
        .generation
        .context("scale viewer not connected")?;
    let control = || {
        streams
            .iter()
            .flat_map(|stream| stream.counts.get())
            .fold((0, 0), |(frames, bytes), sample| {
                (frames + sample.frames, bytes + sample.bytes)
            })
    };
    let counter = pulsebeam::sim_metrics::routing_counter;
    let delivery = async |stamp: Vec<u8>| {
        let candidates = counter("fabric_data_drain_candidates");
        let beyond_first = counter("fabric_data_drain_candidates_beyond_first");
        source.send(stamp.clone(), None).await?;
        let actual = tokio::time::timeout(WAIT, expect(&feed, &stamp))
            .await
            .context("established viewer lost delivery during room churn")??;
        anyhow::ensure!(actual == publication && viewer.snapshot().generation == Some(generation));
        let candidates = counter("fabric_data_drain_candidates") - candidates;
        let beyond_first = counter("fabric_data_drain_candidates_beyond_first") - beyond_first;
        anyhow::ensure!(
            candidates > 0 && beyond_first == 0,
            "DATA drains should visit the bound receiver and no unrelated candidates: candidates={candidates}, beyond_first={beyond_first}"
        );
        Ok::<(), anyhow::Error>(())
    };
    let mut first_room = 0;
    for &offered in workloads {
        let before = control();
        let started = tokio::time::Instant::now();
        let (mut admitted, mut refused) = (0, 0);
        let wave_size = if offered <= capacity + 1 {
            offered
        } else {
            capacity * 16
        };
        for first in (first_room..first_room + offered).step_by(wave_size) {
            let last = (first + wave_size).min(first_room + offered);
            let mut live = Vec::with_capacity(capacity);
            let mut refused_in_wave = 0;
            for base in (first..last).step_by(16) {
                let batch = base..(base + 16).min(last);
                for agent in
                    try_join_all(batch.map(|room| join_tiny_room(client, edge, &key, room))).await?
                {
                    if let Some(agent) = agent {
                        live.push(agent);
                    } else {
                        refused_in_wave += 1;
                    }
                }
            }
            anyhow::ensure!(
                live.len() == (last - first).min(capacity),
                "unexpected admitted count for rooms {first}..{last}"
            );
            anyhow::ensure!(refused_in_wave == last - first - live.len());
            admitted += live.len();
            refused += refused_in_wave;
            delivery(format!("scale-live-{first}").into_bytes()).await?;
            let (_, listed) = catalog_feed(&watch, 0, |entry| entry.is_some()).await?;
            anyhow::ensure!(listed.as_deref() == Some(publication.as_str()));
            for agent in live {
                agent.close().await?;
            }
            delivery(format!("scale-drained-{first}").into_bytes()).await?;
        }
        // A full independent cohort on the next wave is stronger than an empty
        // local SDK snapshot: it proves that physical admission slots reopened.
        first_room += offered;
        let after = control();
        println!(
            "regional-scale offered={offered} admission_cap={capacity} admitted={admitted} refused={refused} control_frames={} control_bytes={} elapsed_us={} peak_rss_kib={}",
            after.0 - before.0,
            after.1 - before.1,
            started.elapsed().as_micros(),
            peak_rss_kib()?
        );
    }
    // Check the final cleanup too, including profiles with just one wave.
    let reopened = try_join_all(
        (first_room..first_room + capacity).map(|room| join_tiny_room(client, edge, &key, room)),
    )
    .await?;
    anyhow::ensure!(
        reopened.iter().all(Option::is_some),
        "not all physical slots recovered"
    );
    for agent in reopened.into_iter().flatten() {
        agent.close().await?;
    }
    delivery(b"scale-recovered".to_vec()).await?;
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
