use std::{net::IpAddr, sync::Arc, time::Duration};

use anyhow::Context;
use pulsebeam_agent_core::{AgentConfig, DataEvent, ffi};
use pulsebeam_agent_native::{Agent as RuntimeAgent, Config, Host, ffi as native};
use tokio::sync::mpsc;

use super::{DATA_ROOM, DEFAULT_SIM_WORKERS, NativeHost, create_http_client};
use crate::tests::common::{reserve_subnet, run_sim_or_timeout, sfu_node_builder, subnet_ip};

const PUBLISHER: &str = "publisher";
const TRACK: &str = "bytes";
const DEADLINE: Duration = Duration::from_secs(10);

async fn join(ip: IpAddr, server: IpAddr, participant: &str) -> anyhow::Result<Arc<native::Agent>> {
    let token = pulsebeam_server::sign_participant_token(
        &pulsebeam_server::insecure_dev_api_key()?,
        &serde_json::from_value(serde_json::json!([
            {"rooms": [DATA_ROOM], "allow": ["join", "publish", "subscribe"]}
        ]))?,
        participant,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 60,
    )?
    .token;
    let host = NativeHost::bind(ip)?;
    let (runtime, actor) = RuntimeAgent::managed_with_services(
        Config::new(AgentConfig {
            endpoint: format!("http://{server}:7070"),
            token,
            retry: Default::default(),
            log_level: Default::default(),
        }),
        Host::new(create_http_client()),
        move || host.runtime(),
    )?;
    tokio::task::spawn_local(actor);
    let agent = native::Agent::from_runtime(runtime);
    agent.join(DATA_ROOM.into())?;
    let updates = agent.updates()?;
    while let Some(state) = updates.next().await? {
        if state.status == ffi::AgentStatus::Joined {
            anyhow::ensure!(state.room.as_deref() == Some(DATA_ROOM));
            return Ok(agent);
        }
        anyhow::ensure!(state.status != ffi::AgentStatus::Failed, "{state:?}");
    }
    anyhow::bail!("connection observation ended before join")
}

enum Step {
    Publish,
    Send(Vec<u8>),
    ProbeAfterBurst,
    Retire,
}

async fn publisher(
    ip: IpAddr,
    server: IpAddr,
    mut steps: mpsc::Receiver<Step>,
    done: mpsc::Sender<()>,
) -> anyhow::Result<()> {
    let agent = join(ip, server, PUBLISHER).await?;
    let topic = agent.data(TRACK.into())?;
    let mut publication: Option<Arc<native::DataPublication>> = None;
    let generation = agent.snapshot()?.generation;
    while let Some(step) = steps.recv().await {
        match step {
            Step::Publish => {
                anyhow::ensure!(publication.is_none());
                let owner = topic.publish(Some(ffi::DataPublishOptions {
                    delivery: Some(ffi::DataDelivery::Unreliable),
                }))?;
                let updates = owner.updates()?;
                loop {
                    let state = updates
                        .next()
                        .await?
                        .context("publication observation closed")?;
                    anyhow::ensure!(
                        state.error.is_none() && state.execution_error.is_none(),
                        "{state:?}"
                    );
                    if state.execution == ffi::PublicationExecution::Installed {
                        publication = Some(owner);
                        break;
                    }
                }
            }
            Step::Send(value) => {
                publication
                    .as_ref()
                    .context("no current publication")?
                    .send(value)
                    .await?;
            }
            Step::ProbeAfterBurst => {
                let owner = publication.as_ref().context("no current publication")?;
                tokio::time::timeout(Duration::from_secs(2), async {
                    let mut retry = tokio::time::interval(Duration::from_millis(10));
                    loop {
                        retry.tick().await;
                        match owner.send(vec![47]).await {
                            Ok(()) => return Ok(()),
                            Err(native::NativeError::Operation { info })
                                if info.code == ffi::ErrorCode::CapacityExceeded => {}
                            Err(error) => return Err(error),
                        }
                    }
                })
                .await
                .context("publisher continued rejecting a new record after the burst")??;
            }
            Step::Retire => {
                let owner = publication.take().context("no publication to retire")?;
                owner.close().await?;
                anyhow::ensure!(owner.state().closed && owner.send(vec![0xff]).await.is_err());
            }
        }
        anyhow::ensure!(agent.snapshot()?.generation == generation);
        done.send(()).await?;
    }
    anyhow::ensure!(publication.is_none());
    agent.close().await?;
    Ok(())
}

async fn source(
    receiver: &native::DataSubscription,
    present: bool,
) -> anyhow::Result<Option<String>> {
    let updates = receiver.updates()?;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let state = updates
                .next()
                .await?
                .context("subscription observation closed")?;
            anyhow::ensure!(
                state.error.is_none()
                    && state.execution_error.is_none()
                    && state.terminal_error.is_none(),
                "{state:?}"
            );
            if present && state.execution == ffi::PublicationExecution::Installed {
                return Ok(Some(state.source_track_id.context("installed source ID")?));
            }
            if !present && state.source_status == ffi::SubscriptionSourceStatus::Unavailable {
                anyhow::ensure!(state.source_track_id.is_none());
                return Ok(None);
            }
        }
    })
    .await
    .with_context(|| {
        format!(
            "source presence {present} did not settle: {:?}",
            receiver.state()
        )
    })?
}

async fn record(
    receiver: &native::DataSubscription,
    id: &str,
    expected: &[u8],
) -> anyhow::Result<()> {
    let event = tokio::time::timeout(Duration::from_secs(3), receiver.next())
        .await
        .with_context(|| {
            format!(
                "no record for source {id} ({} bytes): {:?}",
                expected.len(),
                receiver.state()
            )
        })??;
    anyhow::ensure!(
        matches!(event, Some(DataEvent::Message {
        participant_id, track_id, publication_id, delivery: ffi::DataDelivery::Unreliable, data, ..
    }) if participant_id == PUBLISHER && track_id == TRACK && publication_id == id && data == expected),
        "byte record did not match the exact installed source and payload"
    );
    Ok(())
}

async fn receiver(
    ip: IpAddr,
    server: IpAddr,
    steps: mpsc::Sender<Step>,
    mut done: mpsc::Receiver<()>,
    split: bool,
) -> anyhow::Result<()> {
    let agent = join(ip, server, "receiver").await?;
    let generation = agent.snapshot()?.generation;
    let topic = agent
        .room(DATA_ROOM.into())?
        .participant(PUBLISHER.into())?
        .data(TRACK.into())?;
    let mut step = async |step| -> anyhow::Result<()> {
        steps.send(step).await?;
        done.recv()
            .await
            .context("publisher stopped before stepping")
    };
    let original = topic.subscribe()?;
    source(&original, false).await?;
    step(Step::Publish).await?;
    let first = source(&original, true)
        .await?
        .context("first publication")?;
    pulsebeam::sim_metrics::watch_direct(&first, "receiver");
    step(Step::Send(vec![43])).await?;
    record(&original, &first, &[43]).await?;
    pulsebeam::sim_metrics::finish_direct(split, 1);
    original.close().await?;
    anyhow::ensure!(original.next().await?.is_none());

    let replacement = topic.subscribe()?;
    anyhow::ensure!(
        source(&replacement, true)
            .await
            .context("reopen receive lifetime")?
            .as_deref()
            == Some(first.as_str())
    );
    pulsebeam::sim_metrics::watch_direct(&first, "receiver");
    step(Step::Send(vec![44])).await?;
    record(&replacement, &first, &[44]).await?;
    pulsebeam::sim_metrics::finish_direct(split, 1);
    anyhow::ensure!(original.next().await?.is_none());
    step(Step::Retire).await?;
    source(&replacement, false).await?;

    step(Step::Publish).await?;
    let second = source(&replacement, true)
        .await?
        .context("replacement publication")?;
    anyhow::ensure!(first != second);
    pulsebeam::sim_metrics::watch_direct(&second, "receiver");
    step(Step::Send(vec![46])).await?;
    let event = tokio::time::timeout(Duration::from_secs(3), replacement.next())
        .await
        .context("replacement did not report its discontinuity")??;
    anyhow::ensure!(matches!(event, Some(DataEvent::Discontinuity {
        participant_id, previous_publication_id, publication_id
    }) if participant_id == PUBLISHER && previous_publication_id == first && publication_id == second));
    record(&replacement, &second, &[46]).await?;
    pulsebeam::sim_metrics::finish_direct(split, 1);

    let payload: Vec<u8> = (0..=u16::MAX)
        .map(|index| {
            let [low, high] = index.to_le_bytes();
            low ^ high
        })
        .collect();
    step(Step::Send(payload.clone())).await?;
    step(Step::ProbeAfterBurst).await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut accounted = false;
        loop {
            match replacement.next().await? {
                Some(DataEvent::Message {
                    participant_id,
                    track_id,
                    publication_id,
                    data,
                    sequence,
                    delivery: ffi::DataDelivery::Unreliable,
                }) if participant_id == PUBLISHER
                    && track_id == TRACK
                    && publication_id == second =>
                {
                    if data == [47] {
                        anyhow::ensure!(
                            accounted && sequence == 2,
                            "probe skipped an unaccounted record: {sequence}"
                        );
                        return Ok(());
                    }
                    anyhow::ensure!(
                        !accounted && sequence == 1 && data == payload,
                        "duplicate, partial or stale record"
                    );
                    accounted = true;
                }
                Some(DataEvent::Gap {
                    participant_id,
                    publication_id,
                    from: 1,
                    to: 2,
                }) if participant_id == PUBLISHER && publication_id == second && !accounted => {
                    accounted = true;
                }
                event => anyhow::bail!("unexpected event after a lossy burst: {event:?}"),
            }
        }
    })
    .await
    .context("no fresh byte record after a lossy burst")??;
    step(Step::Retire).await?;
    source(&replacement, false).await?;
    anyhow::ensure!(agent.snapshot()?.generation == generation);
    replacement.close().await?;
    agent.close().await?;
    Ok(())
}

fn prove(workers: usize) {
    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|seed| seed.parse().unwrap())
        .unwrap_or(1);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let subnet = reserve_subnet();
    let server = subnet_ip(subnet, 1);
    let publisher_ip = subnet_ip(subnet, 2);
    let receiver_ip = subnet_ip(subnet, 3);
    let mut sim = crate::tests::common::network(seed, DEADLINE)
        .hosts([server, publisher_ip, receiver_ip])
        .expect("valid simulation topology");
    sim.serve(server, move || async move {
        sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), workers)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    })
    .expect("register simulation host");
    let (steps, inputs) = mpsc::channel(1);
    let (done, outcomes) = mpsc::channel(1);
    sim.start(publisher_ip, async move {
        tokio::time::timeout(DEADLINE, publisher(publisher_ip, server, inputs, done))
            .await
            .context("byte publisher deadline")??;
        Ok(())
    })
    .expect("register simulation host");
    sim.start(receiver_ip, async move {
        tokio::time::timeout(
            DEADLINE,
            receiver(receiver_ip, server, steps, outcomes, workers > 1),
        )
        .await
        .context("byte receiver deadline")??;
        Ok(())
    })
    .expect("register simulation host");
    run_sim_or_timeout(&mut sim, Duration::from_secs(30)).expect("WebRTC byte-record lifetime");
}

#[test]
fn byte_record_lifetimes_cross_worker() {
    prove(DEFAULT_SIM_WORKERS);
}

#[test]
fn byte_record_lifetimes_same_worker() {
    prove(1);
}
