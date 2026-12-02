use std::{
    cell::RefCell,
    fs, io,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use pulsebeam_agent_native::agent_core::{
    AgentConfig, ConnectionState, LogLevel, VideoObservation,
};
use pulsebeam_agent_native::{
    Agent, Config, DecodedVideoObserver, Host, I420Frame, InputFrame, MediaStreamUpdate,
    OutputFrame, ReceiveMode, RemoteMedia, Subscription,
};
use pulsebeam_auth::keys::ApiSigningKey;
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinSet, time::Instant};

const ROOM: &str = "release-roster";
const CAMERA: &str = "camera";
const WIDTH: u32 = 160;
const HEIGHT: u32 = 96;
const LUMA: usize = (WIDTH * HEIGHT) as usize;
const DECODE_GAP: Duration = Duration::from_millis(350);
const FIRST_DECODE_BUDGET: Duration = Duration::from_secs(35);

#[derive(serde::Deserialize)]
struct Clients {
    tokens: Vec<String>,
    capacity_probe_token: Option<String>,
    recovery: Option<Recovery>,
}

#[derive(serde::Deserialize)]
struct Recovery {
    direct: String,
    coordination: std::path::PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [mode, directory] = args.as_slice()
        && mode == "--relay-fixture-keys"
    {
        let mut receipts = Vec::new();
        for index in 0..2 {
            let key = ApiSigningKey::from_seed([71 + index; 32]);
            fs::write(
                Path::new(directory).join(format!("node-{index}/receipt.pkcs8")),
                key.to_secret_string(),
            )?;
            receipts.push(key.public_key());
        }
        println!("{}", json!(receipts));
        return Ok(());
    }
    let [source, destination, metrics, seconds, publisher_id]: [String; 5] =
        args.try_into().map_err(|_| {
            anyhow::anyhow!("expected three endpoints, sample seconds, and a publisher ID")
        })?;
    ensure!(source != destination, "expected distinct server endpoints");
    let sample = Duration::from_secs(seconds.parse()?);
    let clients: Clients = serde_json::from_reader(io::stdin().lock())?;
    let probe = clients
        .capacity_probe_token
        .as_deref()
        .map(|token| (destination.as_str(), token));
    let mut tokens = clients.tokens.into_iter();
    let publisher = agent(&source, tokens.next().context("missing publisher token")?).await?;
    if let Some(recovery) = clients.recovery {
        let [affected, direct]: [String; 2] = tokens
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| anyhow::anyhow!("recovery needs exactly two viewers"))?;
        ensure!(
            sample.is_zero(),
            "recovery and fanout profiling are separate"
        );
        let (mut timing, [routed_observer, direct_observer]) = RecoveryTiming::new();
        let viewers = [
            agent_with_observer(&destination, affected, Some(routed_observer)).await?,
            agent_with_observer(&recovery.direct, direct, Some(direct_observer)).await?,
        ];
        let report = tokio::time::timeout(
            Duration::from_secs(100),
            installed_recovery(
                &publisher,
                &viewers,
                &publisher_id,
                &recovery.coordination,
                probe.context("missing recovery capacity probe")?,
                &mut timing,
            ),
        )
        .await
        .context("installed recovery deadline")??;
        disconnect(viewers.into_iter().chain([publisher])).await?;
        println!("{report}");
        return Ok(());
    }
    let mut viewers = Vec::new();
    for token in tokens {
        viewers.push(agent(&destination, token).await?);
    }
    ensure!(!viewers.is_empty(), "missing viewer tokens");
    let report = tokio::time::timeout(
        FIRST_DECODE_BUDGET + sample + Duration::from_secs(3),
        decoded(&publisher, &viewers, &publisher_id, &metrics, sample, probe),
    )
    .await
    .context("cross-node decode deadline")??;
    disconnect(viewers.into_iter().chain([publisher])).await?;
    let successful = report.iter().all(|viewer| viewer["outcome"] == "decoded");
    println!(
        "{}",
        json!({"viewers": report, "sample_seconds": sample.as_secs(), "capacity_rejected": probe.is_some()})
    );
    ensure!(
        successful,
        "not all viewers received and sustained decoded output"
    );
    Ok(())
}

async fn disconnect(agents: impl IntoIterator<Item = Agent>) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut disconnects = JoinSet::new();
        for agent in agents {
            disconnects.spawn(async move { agent.disconnect().await });
        }
        while let Some(result) = disconnects.join_next().await {
            result??;
        }
        anyhow::Ok(())
    })
    .await
    .context("clients did not disconnect")?
}

async fn agent(endpoint: &str, token: String) -> Result<Agent> {
    agent_with_observer(endpoint, token, None).await
}

async fn agent_with_observer(
    endpoint: &str,
    token: String,
    observer: Option<DecodedVideoObserver>,
) -> Result<Agent> {
    let mut config = Config::new(AgentConfig {
        endpoint: endpoint.into(),
        token,
        retry: Default::default(),
        log_level: LogLevel::Warn,
    });
    config.decoded_video_observer = observer;
    let http = reqwest::Client::builder().no_proxy().build()?;
    Ok(Agent::spawn(config, Host::new(Box::new(http))).await?)
}

async fn joined(agent: &Agent) -> Result<()> {
    let mut snapshots = agent.snapshots();
    loop {
        {
            let snapshot = snapshots.borrow();
            ensure!(
                snapshot.connection != ConnectionState::TerminalFailure,
                "native connection failed"
            );
            if snapshot.connection == ConnectionState::Connected {
                ensure!(
                    snapshot.room_id.as_deref() == Some(ROOM),
                    "unexpected room scope"
                );
                return Ok(());
            }
        }
        snapshots.changed().await?;
    }
}

async fn decoded(
    publisher: &Agent,
    viewers: &[Agent],
    publisher_id: &str,
    metrics: &str,
    sample: Duration,
    capacity_probe: Option<(&str, &str)>,
) -> Result<Vec<Value>> {
    let camera = publisher.create_video_input(Default::default()).await?;
    let publication = publisher
        .video(CAMERA.into())?
        .publish(Default::default())?;
    let _pipe = camera.pipe_to(&publication)?;
    let start = Instant::now();
    publisher.join(ROOM.into())?;
    let mut playback = JoinSet::new();
    for (index, viewer) in viewers.iter().enumerate() {
        let subscription = subscribe(viewer, publisher_id)?;
        let snapshots = viewer.snapshots();
        playback.spawn(async move {
            let attach = async {
                let remote = subscription.observe(ReceiveMode::Decoded).await?;
                next_frame(&remote).await?;
                anyhow::Ok(remote)
            };
            let mut report =
                match tokio::time::timeout_at(start + FIRST_DECODE_BUDGET, attach).await {
                    Ok(Ok(remote)) => observe(remote, start, sample).await,
                    Ok(Err(error)) => json!({
                        "outcome": "failed", "error": error.to_string(),
                        "failed_after_ms": start.elapsed().as_millis(),
                    }),
                    Err(_) => json!({"outcome": "first_decode_timeout"}),
                };
            report["viewer"] = json!(index);
            report["connection"] = json!(
                snapshots
                    .borrow()
                    .connection_id
                    .as_ref()
                    .map(|id| id.as_str())
            );
            (report, subscription)
        });
    }
    joined(publisher).await?;
    publication.ready().await?;
    let frames = async {
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        loop {
            ticker.tick().await;
            let mut data = vec![180; LUMA];
            data.resize(LUMA * 5 / 4, 90);
            data.resize(LUMA * 3 / 2, 180);
            camera
                .submit(InputFrame::I420 {
                    frame: I420Frame {
                        width: WIDTH,
                        height: HEIGHT,
                        timestamp_us: camera.capture_time_us().await?,
                        data,
                        rotation_degrees: 0,
                    },
                })
                .await?;
        }
    };
    let collect = async {
        let mut reports = Vec::with_capacity(viewers.len());
        let mut subscriptions = Vec::with_capacity(viewers.len());
        while let Some(result) = playback.join_next().await {
            let (report, subscription) = result?;
            reports.push(report);
            subscriptions.push(subscription);
        }
        check_unprotected(metrics).await?;
        anyhow::Ok(reports)
    };
    let reject_excess = async {
        if let Some((endpoint, token)) = capacity_probe {
            for viewer in viewers {
                joined(viewer).await?;
            }
            check_capacity(endpoint, token).await?;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        result = frames => result,
        result = async { Ok(tokio::try_join!(collect, reject_excess)?.0) } => result,
    }
}

fn subscribe(viewer: &Agent, publisher_id: &str) -> Result<Subscription> {
    let subscription = viewer
        .room(ROOM.into())?
        .participant(publisher_id.into())?
        .video(CAMERA.into())?
        .subscribe(VideoObservation {
            visible: true,
            priority: 1,
            ..Default::default()
        })?;
    viewer.join(ROOM.into())?;
    Ok(subscription)
}

const PRELIVE: Duration = Duration::from_millis(400);
const INTERRUPTED: Duration = Duration::from_secs(1);
const DIRECT_GAP: Duration = Duration::from_millis(750);
const RESTART_BUDGET: Duration = Duration::from_secs(35);
const RESTORED_STAMP: u32 = 1 << 15;
const STAMP_TAG: u32 = 0xa7;

// 24 luma bits in block interiors, with an origin tag and a changing frame number.
// Broad contrast survives the native lossy encoder; validate the decoded pixels,
// not just RTP arrival or an advancing receiver timestamp.
fn stamp_frame(stamp: u32, timestamp_us: i64) -> InputFrame {
    let word = STAMP_TAG << 16 | stamp;
    let mut data = vec![128; LUMA * 3 / 2];
    for bit in 0..24 {
        let (x, y) = (bit % 8 * 20, bit / 8 * 24);
        let level = if word & (1 << bit) == 0 { 48 } else { 208 };
        for row in y..y + 24 {
            data[row * WIDTH as usize + x..row * WIDTH as usize + x + 20].fill(level);
        }
    }
    InputFrame::I420 {
        frame: I420Frame {
            width: WIDTH,
            height: HEIGHT,
            timestamp_us,
            data,
            rotation_degrees: 0,
        },
    }
}

fn read_stamp(frame: &I420Frame) -> Result<u32> {
    ensure!(
        (frame.width, frame.height) == (WIDTH, HEIGHT),
        "wrong stamped decode size"
    );
    ensure!(frame.data.len() == LUMA * 3 / 2, "bad stamped I420 layout");
    let mut word = 0;
    for bit in 0..24 {
        let (x, y) = (bit % 8 * 20 + 6, bit / 8 * 24 + 8);
        let sum: u32 = (y..y + 8)
            .flat_map(|row| {
                let offset = row * WIDTH as usize + x;
                &frame.data[offset..offset + 8]
            })
            .copied()
            .map(u32::from)
            .sum();
        match sum / 64 {
            0..=96 => {}
            160..=255 => word |= 1 << bit,
            _ => bail!("ambiguous luma in decoded stamp bit {bit}"),
        }
    }
    ensure!(
        word >> 16 == STAMP_TAG,
        "decoded wrong stamp origin: {word:#x}"
    );
    Ok(word & 0xffff)
}

#[derive(serde::Serialize)]
struct Decode {
    stamp: u32,
    at_ms: u128,
    collected_ms: u128,
    connection: String,
    source_track: String,
    receiver: u64,
    generation: u64,
}

async fn watch_decode(
    viewer: Agent,
    subscription: Subscription,
    index: usize,
    start: Instant,
    tx: mpsc::Sender<(usize, Decode)>,
) -> Result<()> {
    loop {
        let remote = subscription.observe(ReceiveMode::Decoded).await?;
        loop {
            let update = remote.next().await;
            let at_ms = start.elapsed().as_millis();
            match update {
                MediaStreamUpdate::Frame { frame } => {
                    let OutputFrame::I420 { frame } = frame.frame else {
                        bail!("expected stamped decoded I420");
                    };
                    let sample = Decode {
                        stamp: read_stamp(&frame)?,
                        at_ms,
                        collected_ms: 0,
                        connection: viewer
                            .snapshots()
                            .borrow()
                            .connection_id
                            .as_ref()
                            .context("decode without a connection")?
                            .as_str()
                            .to_owned(),
                        source_track: remote
                            .source_track_id()
                            .context("decode without a source")?
                            .to_owned(),
                        receiver: remote.receiver(),
                        generation: remote.generation(),
                    };
                    tx.send((index, sample))
                        .await
                        .context("decode collector closed")?;
                }
                MediaStreamUpdate::Closed if index == 0 => break,
                MediaStreamUpdate::Closed => bail!("direct control observation closed"),
                _ => {}
            }
        }
    }
}

#[derive(serde::Serialize)]
struct Pump {
    stamp: u32,
    tick_ms: u128,
    capture_ready_ms: Option<u128>,
    submit_complete_ms: Option<u128>,
}

#[derive(serde::Serialize)]
struct Callback {
    at_ms: u128,
    stamp: Option<u32>,
    receiver: u64,
    generation: u64,
}

struct RecoveryTiming {
    start: Instant,
    callbacks: [mpsc::UnboundedReceiver<Callback>; 2],
}

impl RecoveryTiming {
    fn new() -> (Self, [DecodedVideoObserver; 2]) {
        let start = Instant::now();
        let [(routed, routed_rx), (direct, direct_rx)] =
            std::array::from_fn(|_| mpsc::unbounded_channel());
        let observers = [routed, direct].map(|callbacks| {
            let start = start.into_std();
            DecodedVideoObserver::new(move |event| {
                let stamp = event.frame.ok().and_then(|frame| match frame.frame {
                    OutputFrame::I420 { frame } => read_stamp(&frame).ok(),
                    _ => None,
                });
                let _ = callbacks.send(Callback {
                    at_ms: event
                        .observed_at
                        .saturating_duration_since(start)
                        .as_millis(),
                    stamp,
                    receiver: event.track.receiver,
                    generation: event.track.generation,
                });
            })
        });
        (
            Self {
                start,
                callbacks: [routed_rx, direct_rx],
            },
            observers,
        )
    }

    fn callback_report(&mut self, limit: usize) -> [Value; 2] {
        self.callbacks.each_mut().map(|rx| {
            // Snapshot the backlog so reporting finishes even while callbacks arrive.
            let entries: Vec<_> = (0..rx.len())
                .map_while(|_| rx.try_recv().ok())
                .collect();
            json!(&entries[entries.len().saturating_sub(limit)..])
        })
    }
}

struct Trace {
    start: Instant,
    rx: mpsc::Receiver<(usize, Decode)>,
    samples: [Vec<Decode>; 2],
    direct_peak_gap_ms: u128,
    armed: bool,
}

impl Trace {
    fn elapsed(&self) -> u128 {
        self.start.elapsed().as_millis()
    }

    async fn until(
        &mut self,
        budget: Duration,
        mut ready: impl FnMut(&Self) -> bool,
    ) -> Result<()> {
        let mut ticker = tokio::time::interval(Duration::from_millis(25));
        tokio::time::timeout(budget, async {
            loop {
                tokio::select! {
                    sample = self.rx.recv() => {
                        let (index, mut sample) = sample.context("all decode observers closed")?;
                        sample.collected_ms = self.elapsed();
                        let samples = &mut self.samples[index];
                        if let Some(last) = samples.last() {
                            ensure!(sample.stamp > last.stamp, "viewer {index} replayed or regressed a stamp");
                            if index == 1 && self.armed {
                                ensure!(sample.connection == last.connection && sample.source_track == last.source_track
                                        && sample.receiver == last.receiver && sample.generation == last.generation,
                                    "direct control replaced its connection or receiver");
                                self.direct_peak_gap_ms = self.direct_peak_gap_ms.max(sample.at_ms - last.at_ms);
                            }
                        }
                        samples.push(sample);
                    }
                    _ = ticker.tick() => {}
                }
                if self.armed {
                    let now = self.elapsed();
                    let last = self.samples[1].last().unwrap();
                    let age = now - last.at_ms;
                    ensure!(self.direct_peak_gap_ms <= DIRECT_GAP.as_millis() && age <= DIRECT_GAP.as_millis(),
                        "direct control missed its decode gap bound: t={now} ms, SDK delivery age={age} ms, peak gap={} ms, last stamp={}, collector delay={} ms",
                        self.direct_peak_gap_ms, last.stamp, last.collected_ms - last.at_ms);
                }
                if ready(self) {
                    return Ok(());
                }
            }
        }).await.context("timed out collecting stamped media")?
    }

    fn sustained_pair(&self, from_ms: u128, stamp_floor: u32) -> bool {
        let [relay, direct] = self.samples.each_ref().map(|samples| {
            samples
                .iter()
                .filter(|sample| sample.at_ms >= from_ms && sample.stamp >= stamp_floor)
                .collect::<Vec<_>>()
        });
        let paired: Vec<_> = relay
            .into_iter()
            .filter(|sample| {
                direct.iter().any(|control| {
                    control.stamp == sample.stamp && control.source_track == sample.source_track
                })
            })
            .collect();
        paired.len() >= 5 && paired.last().unwrap().at_ms - paired[0].at_ms >= PRELIVE.as_millis()
    }
}

async fn installed_recovery(
    publisher: &Agent,
    viewers: &[Agent; 2],
    publisher_id: &str,
    coordination: &Path,
    capacity_probe: (&str, &str),
    timing: &mut RecoveryTiming,
) -> Result<Value> {
    let camera = publisher.create_video_input(Default::default()).await?;
    let publication = publisher
        .video(CAMERA.into())?
        .publish(Default::default())?;
    let _pipe = camera.pipe_to(&publication)?;
    let start = timing.start;
    publisher.join(ROOM.into())?;
    let (tx, rx) = mpsc::channel(128);
    let mut watchers = JoinSet::new();
    for (index, viewer) in viewers.iter().enumerate() {
        let subscription = subscribe(viewer, publisher_id)?;
        watchers.spawn(watch_decode(
            viewer.clone(),
            subscription,
            index,
            start,
            tx.clone(),
        ));
    }
    drop(tx);
    let pump = RefCell::new(Vec::<Pump>::new());
    let mut trace = Trace {
        start,
        rx,
        samples: Default::default(),
        direct_peak_gap_ms: 0,
        armed: false,
    };
    let frames = async {
        joined(publisher).await?;
        publication.ready().await?;
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for sequence in 1..RESTORED_STAMP {
            ticker.tick().await;
            let restored = coordination.join("restored").exists();
            let stamp = sequence | if restored { RESTORED_STAMP } else { 0 };
            pump.borrow_mut().push(Pump {
                stamp,
                tick_ms: start.elapsed().as_millis(),
                capture_ready_ms: None,
                submit_complete_ms: None,
            });
            let capture = camera.capture_time_us().await?;
            pump.borrow_mut().last_mut().unwrap().capture_ready_ms =
                Some(start.elapsed().as_millis());
            camera.submit(stamp_frame(stamp, capture)).await?;
            pump.borrow_mut().last_mut().unwrap().submit_complete_ms =
                Some(start.elapsed().as_millis());
        }
        bail!("stamp range exhausted");
    };
    let collect = async {
        trace
            .until(FIRST_DECODE_BUDGET, |trace| trace.sustained_pair(0, 0))
            .await
            .context("both paths must decode the same changing source before overload")?;
        let capacity = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(5),
            check_capacity(capacity_probe.0, capacity_probe.1),
        )
        .await
        .context("overload refusal exceeded its deadline")??;
        let capacity_ms = capacity.elapsed().as_millis();
        let after_probe_ms = trace.elapsed();
        trace
            .until(Duration::from_secs(5), |trace| {
                trace.sustained_pair(after_probe_ms, 0)
            })
            .await
            .context("both paths must remain live after overload refusal")?;
        trace.armed = true;
        let armed_ms = trace.elapsed();
        fs::write(coordination.join("armed"), [])?;
        trace
            .until(Duration::from_secs(8), |_| {
                coordination.join("cut").exists()
            })
            .await
            .context("active relay cut was not acknowledged")?;
        let cut_ms = trace.elapsed();
        trace
            .until(Duration::from_secs(8), |trace| {
                let last_relay = trace.samples[0].last().unwrap().at_ms;
                let post_cut_direct = trace.samples[1]
                    .iter()
                    .rev()
                    .take_while(|frame| frame.at_ms >= cut_ms)
                    .count();
                trace.elapsed() - cut_ms.max(last_relay) >= INTERRUPTED.as_millis()
                    && post_cut_direct >= 5
            })
            .await
            .context("no relay interruption with the direct recipient still decoding")?;
        let interrupted_ms = trace.elapsed();
        let before_outage = trace.samples[0].last().unwrap().stamp;
        fs::write(coordination.join("interrupted"), [])?;
        trace
            .until(RESTART_BUDGET, |trace| {
                trace.sustained_pair(interrupted_ms, RESTORED_STAMP)
            })
            .await
            .context(
                "both paths must decode changing frames produced after qualified restoration",
            )?;
        let relay = &trace.samples[0];
        let last_before = relay
            .iter()
            .find(|frame| frame.stamp == before_outage)
            .unwrap();
        let next = relay
            .iter()
            .find(|frame| frame.stamp > before_outage)
            .unwrap();
        let fresh = relay
            .iter()
            .find(|frame| frame.stamp >= RESTORED_STAMP)
            .unwrap();
        ensure!(
            fresh.source_track == last_before.source_track,
            "recovery did not return to the same source"
        );
        Ok(json!({
            "room": ROOM, "publisher": publisher_id, "track": CAMERA,
            "clock": "witness monotonic milliseconds since recovery clients were created",
            "stamp": {"origin_tag": STAMP_TAG, "restored_bit": RESTORED_STAMP},
            "capacity": {"http_status": 503, "elapsed_ms": capacity_ms, "deadline_ms": 5000},
            "armed_ms": armed_ms, "cut_observed_ms": cut_ms, "interruption_observed_ms": interrupted_ms,
            "first_routed_return_ms": next.at_ms, "first_routed_fresh_ms": fresh.at_ms,
            "routed_decode_gap_ms": next.at_ms - last_before.at_ms,
            "direct_peak_gap_ms": trace.direct_peak_gap_ms,
            "routed": trace.samples[0], "direct": trace.samples[1],
            "publisher_pump": *pump.borrow(),
            "native_callbacks": timing.callback_report(usize::MAX),
        }))
    };
    let result = tokio::select! {
        result = frames => result,
        result = collect => result,
        result = watchers.join_next() => (|| {
            result.context("no decode watchers")???;
            bail!("decode watcher exited")
        })(),
    };
    if result.is_err() {
        fn tail<T>(items: &[T]) -> &[T] {
            &items[items.len().saturating_sub(12)..]
        }
        let connections = [publisher, &viewers[0], &viewers[1]]
            .map(|agent| format!("{:?}", agent.snapshots().borrow().connection));
        eprintln!(
            "recovery timing: {}",
            json!({
                "at_ms": trace.elapsed(), "armed": trace.armed,
                "publisher_pump": tail(&pump.borrow()),
                "native_callbacks": timing.callback_report(12),
                "connections": connections,
                "routed": tail(&trace.samples[0]), "direct": tail(&trace.samples[1]),
            })
        );
    }
    result
}

async fn check_capacity(endpoint: &str, token: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let proof = client
        .post(format!("{endpoint}/api/v1/native/admissions"))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(json!({"room": ROOM}).to_string())
        .send()
        .await?
        .error_for_status()?;
    let proof: Value = serde_json::from_slice(&proof.bytes().await?)?;
    let owner = proof["owner"].as_str().context("missing owner proof")?;
    // At capacity admission must stop before SDP negotiation.
    let rejected = client
        .post(format!("{endpoint}/api/v1/native"))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .header("PulseBeam-Owner", owner)
        .header("PulseBeam-Attempt", "1")
        .body(json!({"profile": "pulsebeam.media.v1", "room": ROOM, "offer": ""}).to_string())
        .send()
        .await?;
    ensure!(
        rejected.status() == 503,
        "expected HTTP 503 at the node connection limit, got {}",
        rejected.status()
    );
    let problem: Value = serde_json::from_slice(&rejected.bytes().await?)?;
    ensure!(
        problem["detail"] == "join failed: node connection limit reached",
        "unexpected capacity response: {problem}"
    );
    Ok(())
}

async fn observe(remote: RemoteMedia, start: Instant, sample: Duration) -> Value {
    let first = Instant::now();
    let mut error = None;
    let stop = first + sample;
    let mut last = first;
    let (mut frames, mut late_gaps, mut peak_gap) = (1, 0, Duration::ZERO);
    while Instant::now() < stop {
        let update = tokio::time::timeout_at(stop, next_frame(&remote)).await;
        let gap = Instant::now() - last;
        peak_gap = peak_gap.max(gap);
        late_gaps += u64::from(gap > DECODE_GAP);
        match update {
            Ok(Ok(())) => {}
            Ok(Err(failed)) => {
                error = Some(failed.to_string());
                break;
            }
            Err(_) => break,
        }
        frames += 1;
        last = Instant::now();
    }
    json!({
        "outcome": if error.is_some() { "failed" } else if late_gaps > 0 { "deadline_miss" } else { "decoded" },
        "error": error,
        "first_decode_ms": (first - start).as_millis(),
        "decoded_frames": frames,
        "gaps_over_350_ms": late_gaps,
        "peak_gap_ms": peak_gap.as_millis(),
    })
}

async fn next_frame(remote: &RemoteMedia) -> Result<()> {
    loop {
        match remote.next().await {
            MediaStreamUpdate::Frame { frame } => {
                let OutputFrame::I420 { frame } = frame.frame else {
                    bail!("native output was not decoded I420");
                };
                ensure!(
                    (frame.width, frame.height) == (WIDTH, HEIGHT),
                    "wrong decoded size"
                );
                ensure!(
                    frame.data.len() == LUMA * 3 / 2,
                    "invalid decoded I420 layout"
                );
                ensure!(
                    frame.data[..LUMA]
                        .iter()
                        .all(|sample| sample.abs_diff(180) <= 12),
                    "decoded pixels did not match the publisher"
                );
                return Ok(());
            }
            MediaStreamUpdate::Closed => bail!("video closed before decode"),
            _ => {}
        }
    }
}

async fn check_unprotected(endpoint: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let report = client
        .get(endpoint)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    for state in ["degraded", "protected"] {
        let expected = format!("regional_media_protection_sources{{state=\"{state}\"}} 0");
        ensure!(
            report.lines().any(|line| line == expected),
            "expected {expected} during live decode with only one route"
        );
    }
    Ok(())
}
