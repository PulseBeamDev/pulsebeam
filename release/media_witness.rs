use std::{cell::RefCell, fs, io, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use pulsebeam_agent_native::agent_core::{
    AgentConfig, ConnectionState, LogLevel, VideoObservation,
    ffi::{VideoCodec, VideoPublishOptions},
};
use pulsebeam_agent_native::{
    Agent, AsyncHttpClient, Config, DecodedVideoObserver, Host, HttpRequest, HttpResult, I420Frame,
    InputFrame, MediaStreamUpdate, NativeStatistics, OutputFrame, ReceiveMode, RemoteMedia,
    Subscription,
};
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
    recovery: Option<Recovery>,
    codec: Option<String>,
    transport: Option<String>,
}

#[derive(serde::Deserialize)]
struct Recovery {
    direct: String,
    coordination: std::path::PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [source, destination, metrics, seconds, publisher_id]: [String; 5] =
        args.try_into().map_err(|_| {
            anyhow::anyhow!("expected three endpoints, sample seconds, and a publisher ID")
        })?;
    ensure!(source != destination, "expected distinct server endpoints");
    let sample = Duration::from_secs(seconds.parse()?);
    let clients: Clients = serde_json::from_reader(io::stdin().lock())?;
    let transport = clients.transport.as_deref();
    let mut tokens = clients.tokens.into_iter();
    let publisher = agent(
        &source,
        tokens.next().context("missing publisher token")?,
        None,
        transport,
    )
    .await?;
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
            agent(&destination, affected, Some(routed_observer), None).await?,
            agent(&recovery.direct, direct, Some(direct_observer), None).await?,
        ];
        let report = tokio::time::timeout(
            Duration::from_secs(100),
            installed_recovery(
                &publisher,
                &viewers,
                &publisher_id,
                &recovery.coordination,
                &mut timing,
            ),
        )
        .await
        .context("installed recovery deadline")??;
        disconnect(viewers.into_iter().chain([publisher])).await?;
        println!("{report}");
        return Ok(());
    }
    let (codec, mime) = match clients.codec.as_deref() {
        Some("h264") => (None, "video/h264"),
        Some("av1") => (Some(VideoCodec::Av1), "video/av1"),
        _ => bail!("unsupported profile codec"),
    };
    let mut viewers = Vec::new();
    let mut timings = Vec::new();
    for token in tokens {
        let (observer, callbacks) = ProfileCallbacks::new();
        viewers.push(agent(&destination, token, Some(observer), transport).await?);
        timings.push(callbacks);
    }
    ensure!(!viewers.is_empty(), "missing viewer tokens");
    let (source, reports) = tokio::time::timeout(
        FIRST_DECODE_BUDGET + sample + Duration::from_secs(3),
        decoded(
            &publisher,
            &viewers,
            timings,
            &publisher_id,
            &metrics,
            sample,
            codec,
        ),
    )
    .await
    .context("cross-node decode deadline")??;
    disconnect(viewers.into_iter().chain([publisher])).await?;
    println!(
        "{}",
        json!({"publisher": source, "viewers": reports, "sample_seconds": sample.as_secs()})
    );
    ensure!(
        source["publication"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
            && source["format"]["mime_type"] == mime
            && source["format"]["clock_rate"] == 90_000,
        "publisher did not admit the requested format"
    );
    check_video_stats(&source, &source["format"], transport).context("publisher")?;
    for viewer in reports {
        let index = &viewer["viewer"];
        ensure!(
            viewer["outcome"] == "decoded",
            "viewer {index} did not sustain decoded output"
        );
        ensure!(
            viewer["source"] == source["publication"],
            "viewer {index} decoded the wrong publication"
        );
        let callbacks = &viewer["native_callbacks"];
        ensure!(
            callbacks["count"].as_u64().is_some_and(|n| n > 0)
                && callbacks["errors"] == 0
                && callbacks["at_capacity"] == false,
            "viewer {index} had missing or incomplete native decode observations"
        );
        ensure!(
            callbacks["gaps_over_350_ms"] == 0,
            "viewer {index} exceeded the native decode gap budget"
        );
        check_video_stats(&viewer, &source["format"], transport)
            .with_context(|| format!("viewer {index}"))?;
    }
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

// Restrict the client's ICE choices without changing the installed server or
// inventing candidates. The selected pair is checked separately on live RTP.
struct ProfileHttp {
    client: reqwest::Client,
    transport: String,
}

impl AsyncHttpClient for ProfileHttp {
    fn execute(&self, request: HttpRequest) -> HttpResult<'_> {
        Box::pin(async move {
            let offer =
                request.method() == "POST" && request.uri().path() == "/api/v1/native/webrtc";
            let mut response = AsyncHttpClient::execute(&self.client, request).await?;
            if offer && response.status().is_success() {
                let mut body: Value = serde_json::from_slice(response.body())?;
                let answer = body["answer"].as_str().context("missing Native answer")?;
                let mut found = false;
                let mut filtered = String::new();
                for line in answer.split_inclusive('\n') {
                    if line.starts_with("a=candidate:") {
                        let protocol = line
                            .split_ascii_whitespace()
                            .nth(2)
                            .context("missing candidate protocol")?;
                        if !protocol.eq_ignore_ascii_case(&self.transport) {
                            continue;
                        }
                        found = true;
                    }
                    filtered.push_str(line);
                }
                if !found {
                    return Err(format!("no {} candidate in Native answer", self.transport).into());
                }
                body["answer"] = Value::String(filtered);
                *response.body_mut() = serde_json::to_vec(&body)?;
                response.headers_mut().remove("content-length");
            }
            Ok(response)
        })
    }
}

async fn agent(
    endpoint: &str,
    token: String,
    observer: Option<DecodedVideoObserver>,
    transport: Option<&str>,
) -> Result<Agent> {
    let mut config = Config::new(AgentConfig {
        endpoint: endpoint.into(),
        token,
        retry: Default::default(),
        log_level: LogLevel::Warn,
    });
    config.decoded_video_observer = observer;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let client: Box<dyn AsyncHttpClient> = match transport {
        Some(protocol) => Box::new(ProfileHttp {
            client: http,
            transport: protocol.into(),
        }),
        None => Box::new(http),
    };
    Ok(Agent::spawn(config, Host::new(client).with_loopback_interfaces()).await?)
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

// Sample before SDK polling, not at UI presentation. A 10 fps
// source produces fewer than 1024 frames even over the full 98 s profile deadline.
struct ProfileCallbacks(mpsc::Receiver<Option<Instant>>);

impl ProfileCallbacks {
    fn new() -> (DecodedVideoObserver, Self) {
        let (tx, rx) = mpsc::channel(1024);
        let observer = DecodedVideoObserver::new(move |event| {
            let at = Instant::from_std(event.observed_at);
            let _ = tx.try_send(event.frame.is_ok().then_some(at));
        });
        (observer, Self(rx))
    }

    fn report(mut self, start: Instant) -> Value {
        let count = self.0.len();
        let mut errors = 0;
        let mut late = 0;
        let mut peak = (Duration::ZERO, Duration::ZERO);
        let mut previous = None;
        for _ in 0..count {
            let Ok(Some(at)) = self.0.try_recv() else {
                errors += 1;
                continue;
            };
            if let Some(last) = previous.replace(at) {
                peak = peak.max((at - last, at - start));
                late += u32::from(at - last > DECODE_GAP);
            }
        }
        json!({
            "count": count, "errors": errors, "at_capacity": count == self.0.max_capacity(),
            "peak_gap_ms": peak.0.as_millis(), "peak_gap_end_ms": peak.1.as_millis(),
            "gaps_over_350_ms": late,
        })
    }
}

async fn decoded(
    publisher: &Agent,
    viewers: &[Agent],
    timings: Vec<ProfileCallbacks>,
    publisher_id: &str,
    metrics: &str,
    sample: Duration,
    codec: Option<VideoCodec>,
) -> Result<(Value, Vec<Value>)> {
    let camera = publisher.create_video_input(Default::default()).await?;
    let publication = publisher
        .video(CAMERA.into())?
        .publish(VideoPublishOptions {
            codec,
            ..Default::default()
        })?;
    let _pipe = camera.pipe_to(&publication)?;
    let start = Instant::now();
    publisher.join(ROOM.into())?;
    let mut playback = JoinSet::new();
    ensure!(viewers.len() == timings.len(), "missing viewer timing");
    for (index, (viewer, callbacks)) in viewers.iter().zip(timings).enumerate() {
        let subscription = subscribe(viewer, publisher_id)?;
        let snapshots = viewer.snapshots();
        let statistics = viewer.statistics();
        playback.spawn(async move {
            let attach = async {
                let remote = subscription.observe(ReceiveMode::Decoded).await?;
                let stamp = next_frame(&remote).await?;
                anyhow::Ok((remote, stamp))
            };
            let mut report = match tokio::time::timeout_at(start + FIRST_DECODE_BUDGET, attach)
                .await
            {
                Ok(Ok((remote, stamp))) => observe(remote, stamp, start, sample, statistics).await,
                Ok(Err(error)) => json!({
                    "outcome": "failed", "error": error.to_string(),
                    "failed_after_ms": start.elapsed().as_millis(),
                }),
                Err(_) => json!({"outcome": "first_decode_timeout"}),
            };
            report["native_callbacks"] = callbacks.report(start);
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
    let peak_submit_gap = std::cell::Cell::new((Duration::ZERO, Duration::ZERO));
    let frames = async {
        let mut previous = None;
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for sequence in 1..RESTORED_STAMP {
            ticker.tick().await;
            // Gray code changes one block per picture. During binary carries,
            // lossy AV1 can preserve only part of the transition (47 to 48
            // decoded as 40), which looks like an unrelated earlier picture.
            let gray = sequence ^ (sequence >> 1);
            camera
                .submit(stamp_frame(gray, camera.capture_time_us().await?))
                .await?;
            let at = start.elapsed();
            if let Some(last) = previous.replace(at) {
                peak_submit_gap.set(peak_submit_gap.get().max((at - last, at)));
            }
        }
        bail!("stamp range exhausted");
    };
    let collect = async {
        let mut reports = Vec::with_capacity(viewers.len());
        let mut subscriptions = Vec::with_capacity(viewers.len());
        while let Some(result) = playback.join_next().await {
            let (report, subscription) = result?;
            reports.push(report);
            subscriptions.push(subscription);
        }
        check_single_session(metrics).await?;
        let admission = publication.state().admission;
        let format = admission.effective_format.map(|format| {
            let parameters: std::collections::BTreeMap<_, _> = format
                .parameters
                .into_iter()
                .map(|p| (p.name, p.value))
                .collect();
            json!({
                "mime_type": format.mime_type,
                "clock_rate": format.clock_rate,
                "parameters": parameters,
            })
        });
        let source = json!({
            "publication": admission.publication_id,
            "peak_submit_gap_ms": peak_submit_gap.get().0.as_millis(),
            "peak_submit_gap_end_ms": peak_submit_gap.get().1.as_millis(),
            "generation": admission.connection_generation,
            "format": format,
            "rtc": video_stats(publisher.statistics().borrow().as_ref(), "outbound-rtp", "framesEncoded"),
        });
        anyhow::Ok((source, reports))
    };
    tokio::select! {
        result = frames => result,
        result = collect => result,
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
            let entries: Vec<_> = (0..rx.len()).map_while(|_| rx.try_recv().ok()).collect();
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
            .context("both paths must decode the same changing source before cutting the relay")?;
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

// A client can negotiate several idle transceivers. Only the unique stream
// with actual frame progress identifies the codec used by this one-camera run.
fn video_stats(stats: Option<&NativeStatistics>, direction: &str, frames: &str) -> Value {
    let Some(stats) = stats else {
        return Value::Null;
    };
    let Ok(records) = serde_json::from_slice::<Vec<Value>>(&stats.report_json) else {
        return json!({"error": "invalid RTC statistics"});
    };
    let mut streams = records.iter().filter(|record| {
        record["type"] == direction
            && record["kind"] == "video"
            && record[frames].as_u64().is_some_and(|count| count > 0)
    });
    let (Some(stream), None) = (streams.next(), streams.next()) else {
        return json!({"error": "expected one active video stream"});
    };
    let lookup = |kind: &str, id: &Value| {
        let id = id.as_str()?;
        records
            .iter()
            .find(|record| record["type"] == kind && record["id"] == id)
    };
    let Some(codec) = lookup("codec", &stream["codecId"]) else {
        return json!({"error": "missing active video codec"});
    };
    // Follow the active RTP stream, not a nominated pair on another transport.
    // Keep addresses and credentials out of the profile.
    let path = lookup("transport", &stream["transportId"]).and_then(|transport| {
        let pair = lookup("candidate-pair", &transport["selectedCandidatePairId"])?;
        let local = lookup("local-candidate", &pair["localCandidateId"])?;
        let remote = lookup("remote-candidate", &pair["remoteCandidateId"])?;
        Some(json!({
            "local_protocol": local["protocol"],
            "remote_protocol": remote["protocol"],
            "remote_tcp_type": remote["tcpType"],
            "ice": pair["state"],
            "dtls": transport["dtlsState"],
            "srtp": transport["srtpCipher"],
        }))
    });
    json!({"generation": stats.generation, "codec": codec, "stream": stream, "path": path})
}

fn check_video_stats(client: &Value, format: &Value, transport: Option<&str>) -> Result<()> {
    let rtc = &client["rtc"];
    ensure!(
        rtc["generation"].is_u64() && rtc["generation"] == client["generation"],
        "missing or stale video statistics: {rtc}"
    );
    let path = &rtc["path"];
    ensure!(
        path["ice"] == "succeeded"
            && path["dtls"] == "connected"
            && path["srtp"]
                .as_str()
                .is_some_and(|cipher| !cipher.is_empty())
            && path["local_protocol"] == path["remote_protocol"]
            && path["local_protocol"].as_str().is_some_and(|actual| {
                (actual == "udp" || (actual == "tcp" && path["remote_tcp_type"] == "passive"))
                    && transport.is_none_or(|expected| actual == expected)
            }),
        "expected protected {} video path, got {path}",
        transport.unwrap_or("UDP or TCP")
    );
    let codec = &rtc["codec"];
    let mime = format["mime_type"]
        .as_str()
        .context("missing admitted MIME type")?;
    let parameters = format["parameters"]
        .as_object()
        .context("missing admitted parameters")?;
    let fmtp = codec["sdpFmtpLine"]
        .as_str()
        .context("missing negotiated fmtp")?;
    ensure!(
        codec["mimeType"]
            .as_str()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(mime))
            && codec["clockRate"] == format["clock_rate"]
            && parameters.iter().all(|(name, value)| {
                fmtp.split(';')
                    .filter_map(|field| field.trim().split_once('='))
                    .any(|(key, actual)| key == name && value == actual)
            }),
        "expected admitted format {format}, got {codec}"
    );
    Ok(())
}

async fn observe(
    remote: RemoteMedia,
    first_stamp: u32,
    start: Instant,
    sample: Duration,
    statistics: tokio::sync::watch::Receiver<Option<NativeStatistics>>,
) -> Value {
    let first = Instant::now();
    let mut error = None;
    let stop = first + sample;
    let mut last = first;
    let mut last_stamp = first_stamp;
    let (mut frames, mut late_gaps) = (1u32, 0);
    let mut peak_gap = (Duration::ZERO, Duration::ZERO);
    while Instant::now() < stop {
        let update = tokio::time::timeout_at(stop, next_frame(&remote)).await;
        let at = Instant::now();
        let gap = at - last;
        peak_gap = peak_gap.max((gap, at - start));
        late_gaps += u64::from(gap > DECODE_GAP);
        match update {
            Ok(Ok(stamp)) if stamp > last_stamp => last_stamp = stamp,
            Ok(Ok(stamp)) => {
                error = Some(format!(
                    "decoded stamp {stamp} did not advance past {last_stamp}"
                ));
                break;
            }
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
        "source": remote.source_track_id(),
        "generation": remote.generation(),
        "rtc": video_stats(statistics.borrow().as_ref(), "inbound-rtp", "framesDecoded"),
        "first_decode_ms": (first - start).as_millis(),
        "decoded_frames": frames,
        "first_stamp": first_stamp,
        "last_stamp": last_stamp,
        "skipped_stamps": last_stamp - first_stamp + 1 - frames,
        "gaps_over_350_ms": late_gaps,
        "peak_gap_ms": peak_gap.0.as_millis(),
        "peak_gap_end_ms": peak_gap.1.as_millis(),
    })
}

async fn next_frame(remote: &RemoteMedia) -> Result<u32> {
    loop {
        match remote.next().await {
            MediaStreamUpdate::Frame { frame } => {
                let OutputFrame::I420 { frame } = frame.frame else {
                    bail!("native output was not decoded I420");
                };
                // Undo the Gray code before comparing source ordinals.
                let mut stamp = read_stamp(&frame)?;
                for shift in [1, 2, 4, 8] {
                    stamp ^= stamp >> shift;
                }
                ensure!(
                    (1..RESTORED_STAMP).contains(&stamp),
                    "invalid profile stamp {stamp}"
                );
                // Check the flat background below the stamp, away from block edges.
                ensure!(
                    frame.data[LUMA - WIDTH as usize * 16..LUMA]
                        .iter()
                        .all(|sample| sample.abs_diff(128) <= 12),
                    "decoded background did not match the publisher"
                );
                return Ok(stamp);
            }
            MediaStreamUpdate::Closed => bail!("video closed before decode"),
            _ => {}
        }
    }
}

async fn check_single_session(endpoint: &str) -> Result<()> {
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
    ensure!(
        report
            .lines()
            .any(|line| line == "pulsebeam_fabric_sessions_live 1"),
        "expected one authenticated neighbor during live decode"
    );
    Ok(())
}
