use std::{cell::RefCell, path::Path};

use pulsebeam_agent_core::DataEvent;
use serde::{Deserialize, Serialize};
use tokio::time::{interval, timeout};

use super::*;

const AUTHORED: &str = include_str!("replay-v1.json");
const WARM: &[u8] = b"warm";
const BEFORE: &[u8] = b"before-cut";
const CUT: &[u8] = b"while-cut";
const REPAIRED: &[u8] = b"after-repair";
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct DirectedLink {
    from: usize,
    to: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Program {
    version: u8,
    seed: u64,
    source: usize,
    receiver: usize,
    cut: DirectedLink,
    repair: DirectedLink,
    observe_cut_ms: u64,
    expected_repaired: String,
}

impl Program {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.version == 1, "unsupported regional replay version");
        anyhow::ensure!(
            self.source == 0 && REGION_EDGES.contains(&(self.source, self.receiver)),
            "expected a source at the regional router and a receiver at an edge"
        );
        anyhow::ensure!(
            (self.cut.from, self.cut.to) == (self.source, self.receiver) && self.cut == self.repair,
            "cut and repair must name the same source-to-receiver directed link"
        );
        anyhow::ensure!(
            (100..=2_000).contains(&self.observe_cut_ms),
            "invalid cut window"
        );
        anyhow::ensure!(
            (1..=64).contains(&self.expected_repaired.len()),
            "invalid expected output"
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct SourceIdentity {
    participant: String,
    track: String,
    publication: String,
}

#[derive(Debug, Serialize)]
struct Message {
    source: SourceIdentity,
    sequence: u64,
    payload: Vec<u8>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Cut,
    Repaired,
}

#[derive(Debug, Serialize)]
struct Failure {
    phase: Phase,
    reached_cut: DirectedLink,
    active_source: SourceIdentity,
    source_generation: u64,
    offending_output: Message,
}

#[test]
fn directed_cut_and_repair() -> anyhow::Result<()> {
    let supplied = std::env::var_os("PULSEBEAM_SIM_HISTORY")
        .map(std::fs::read)
        .transpose()?;
    let mut program: Program = match &supplied {
        Some(input) => serde_json::from_slice(input)?,
        None => serde_json::from_str(AUTHORED)?,
    };
    program.validate()?;
    let seed = crate::seed::selected(program.seed);
    anyhow::ensure!(
        supplied.is_none() || program.seed == seed,
        "concrete replay seed mismatch"
    );
    program.seed = seed;
    let artifacts = std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR");
    let artifacts = artifacts.as_deref().map(Path::new);
    if let Some(dir) = artifacts {
        std::fs::write(
            dir.join("regional-program.history"),
            serde_json::to_vec_pretty(&program)?,
        )?;
    }
    let result = run_program(program);
    if let Some(input) = supplied {
        crate::tests::workload::confirm_concrete_replay(
            "history",
            &pulsebeam_testdata::corpus_sha256(input),
        );
    }
    if let Some(failure) = result? {
        if let Some(dir) = artifacts {
            std::fs::write(
                dir.join("regional-failure.json"),
                serde_json::to_vec_pretty(&failure)?,
            )?;
        }
        anyhow::bail!("regional replay observed unexpected output: {failure:?}");
    }
    Ok(())
}

fn run_program(program: Program) -> anyhow::Result<Option<Failure>> {
    let seed = program.seed;
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3].map(|host| subnet_ip(subnet, host));
    let client = subnet_ip(subnet, 4);
    let root = crate::tests::native_runtime::cluster_dir()?;
    let mut sim = crate::tests::common::network(seed, Duration::from_secs(24))
        .hosts(ips.into_iter().chain([client]))?;
    let mut fixture = single_region();
    install_nodes(
        &mut sim,
        root.path(),
        &ips,
        &REGION_EDGES,
        seed,
        None,
        RoutingFixture::Regional(&mut fixture),
    )?;
    let failure = Rc::new(RefCell::new(None));
    let observe = Rc::clone(&failure);
    sim.start(client, async move {
        fixture.connect();
        *observe.borrow_mut() = observe_program(&program, client, ips).await?;
        Ok(())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(15))
        .map_err(|error| anyhow::anyhow!("regional replay: {error:#}"))?;
    Ok(failure.take())
}

async fn observe_program(
    program: &Program,
    client: IpAddr,
    ips: [IpAddr; 3],
) -> anyhow::Result<Option<Failure>> {
    let (publisher, _) =
        regional_agent(client, ips[program.source], "alice", &["join", "publish"])?;
    let source = publish_feed(&publisher).await?;
    let (viewer, runtime) = regional_agent(
        client,
        ips[program.receiver],
        "replay-viewer",
        &["subscribe"],
    )?;
    let feed = subscribe_feed(&viewer)?;
    runtime.connect().await?;
    warm(&source, &feed, WARM).await?;

    let source_generation = publisher.snapshot()?.generation.context("live publisher")?;
    let receiver_generation = viewer.snapshot()?.generation.context("live receiver")?;
    let (from, to) = (ips[program.cut.from], ips[program.cut.to]);
    let traffic = || pulsebeam::sim_metrics::wan_live_data(from, to).0;
    let before = traffic();
    source.send(BEFORE.to_vec()).await?;
    let first = timeout(DEADLINE, async {
        loop {
            let output = next_message(&feed).await?;
            if output.payload != WARM {
                return anyhow::Ok(output);
            }
        }
    })
    .await
    .context("no live output before cut")??;
    anyhow::ensure!(
        first.payload == BEFORE && traffic() > before,
        "source did not cross the link before cut"
    );
    anyhow::ensure!(
        first.source.participant == "alice"
            && first.source.track == "feed"
            && !first.source.publication.is_empty()
    );
    let active_source = first.source;
    let failure = |phase, active_source, offending_output| {
        Some(Failure {
            phase,
            reached_cut: program.cut,
            active_source,
            source_generation: source_generation.get(),
            offending_output,
        })
    };

    pulsebeam_sim_net::set_path(from, to, pulsebeam_sim_net::Path::Partitioned)?;
    let before_cut_probe = traffic();
    source.send(CUT.to_vec()).await?;
    if let Ok(output) = timeout(
        Duration::from_millis(program.observe_cut_ms),
        next_message(&feed),
    )
    .await
    {
        return Ok(failure(Phase::Cut, active_source, output?));
    }
    anyhow::ensure!(traffic() == before_cut_probe, "cut link received WAN data");

    pulsebeam_sim_net::set_path(
        ips[program.repair.from],
        ips[program.repair.to],
        pulsebeam_sim_net::Path::Open,
    )?;
    let before_repair_probe = traffic();
    let output = timeout(DEADLINE, async {
        let mut ticks = interval(Duration::from_millis(75));
        let receive = next_message(&feed);
        tokio::pin!(receive);
        loop {
            tokio::select! {
                result = &mut receive => return result,
                _ = ticks.tick() => source.send(REPAIRED.to_vec()).await?,
            }
        }
    })
    .await
    .context("no fresh output after repair")??;
    anyhow::ensure!(
        publisher.snapshot()?.generation == Some(source_generation)
            && viewer.snapshot()?.generation == Some(receiver_generation),
        "cut/repair replaced the publisher or receiver connection"
    );
    if output.source != active_source
        || output.payload != program.expected_repaired.as_bytes()
        || output.sequence <= first.sequence
    {
        return Ok(failure(Phase::Repaired, active_source, output));
    }
    anyhow::ensure!(
        traffic() > before_repair_probe,
        "repaired link did not receive WAN data"
    );
    Ok(None)
}

async fn next_message(feed: &DataSubscription) -> anyhow::Result<Message> {
    let event = feed
        .next()
        .await?
        .context("regional data subscription closed")?;
    match event {
        DataEvent::Message {
            participant_id,
            track_id,
            publication_id,
            sequence,
            data,
            ..
        } => Ok(Message {
            source: SourceIdentity {
                participant: participant_id,
                track: track_id,
                publication: publication_id,
            },
            sequence,
            payload: data,
        }),
        event => anyhow::bail!("unexpected regional data event: {event:?}"),
    }
}
