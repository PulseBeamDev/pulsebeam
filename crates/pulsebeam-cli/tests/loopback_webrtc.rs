//! One libwebrtc peer/HTTP/kernel-socket witness, not a media matrix.
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    io::Write,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use webrtc_peer::agent_core::ffi::{ErrorCode, WatchStatus};
use webrtc_peer::agent_core::{
    AgentConfig, ConnectionState, DataDelivery, Generation, VideoObservation,
};
use webrtc_peer::{
    Agent, Config, Host, I420Frame, InputFrame, MediaStreamUpdate, OutputFrame, ProducerInput,
    ReceiveMode,
};

// Reuse the real loopback node fixture already owned by browser integration.
mod support {
    pub type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
}
#[path = "../../../agents/pulsebeam-agent-web/tests/support/destination.rs"]
mod destination;
#[path = "../../../agents/pulsebeam-agent-web/tests/support/placement.rs"]
mod placement;

const ROOM: &str = "webrtc-production-boundary";
const WIDTH: u32 = 160;
const HEIGHT: u32 = 96;
const LUMA: usize = 160 * 96;
const CHROMA: usize = 80 * 48;

fn config(endpoint: &str, participant: &str, discover: bool) -> Result<Config> {
    config_in_room(endpoint, participant, discover, ROOM)
}

fn config_in_room(endpoint: &str, participant: &str, discover: bool, room: &str) -> Result<Config> {
    let allow: &[&str] = if discover {
        &["join", "publish", "discover", "subscribe"]
    } else {
        &["join", "publish", "subscribe"]
    };
    let grants = if room == ROOM {
        serde_json::json!([{"rooms":[room],"allow":allow}])
    } else {
        serde_json::json!([
            {"rooms":[room],"allow":allow},
            {"rooms":[ROOM],"allow":["subscribe"]}
        ])
    };
    config_for_grants(endpoint, participant, grants)
}

fn config_for_grants(
    endpoint: &str,
    participant: &str,
    grants: serde_json::Value,
) -> Result<Config> {
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .saturating_add(120);
    Ok(Config::new(AgentConfig {
        endpoint: endpoint.into(),
        token: pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(grants)?,
            participant,
            expiry,
        )?
        .token,
        retry: Default::default(),
        log_level: webrtc_peer::agent_core::LogLevel::Debug,
    }))
}

fn native_statistics(agent: &Agent) -> String {
    agent
        .statistics()
        .borrow()
        .as_ref()
        .map(|stats| String::from_utf8_lossy(&stats.report_json).into_owned())
        .unwrap_or_else(|| "not reported".into())
}

async fn connected(agent: &Agent) -> Result<()> {
    let mut snapshots = agent.snapshots();
    loop {
        let snapshot = snapshots.borrow().clone();
        if snapshot.connection == ConnectionState::Connected && snapshot.participant_id.is_some() {
            return Ok(());
        }
        ensure!(
            snapshot.connection != ConnectionState::TerminalFailure,
            "production connection failed: {snapshot:?}"
        );
        snapshots.changed().await?;
    }
}

fn i420_frame(timestamp_us: i64) -> InputFrame {
    let mut data = vec![180; LUMA];
    data.extend(vec![90; CHROMA]);
    data.extend(vec![180; CHROMA]);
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

async fn produce_i420(camera: ProducerInput) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tick.tick().await;
        camera
            .submit(i420_frame(camera.capture_time_us().await?))
            .await?;
    }
}

async fn exchange_packets(agent: &Agent, endpoint: &placement::NativeEndpoint) -> Result<()> {
    use webrtc_peer::agent_core::{PacketEvent, ffi::PacketPublishOptions};
    let rx = agent
        .room(ROOM.into())?
        .participant("linux-native".into())?
        .data("Radar".into())?
        .subscribe_packets(None)?;
    let config = config(&endpoint.https, "linux-native", false)?.session;
    let mut clock = native_fixture::opaque::AdmissionClock::start();
    let webrtc = async {
        let ready = |event| {
            matches!(
                event,
                Some(PacketEvent::Ready {
                    clock_rate: 90_000,
                    require_capture_time: true,
                    refreshable: true,
                    ..
                })
            )
        };
        ensure!(ready(rx.next().await?));
        rx.request_refresh()?;
        loop {
            if let PacketEvent::Write { accepted } =
                rx.next().await?.context("subscriber closed")?
            {
                ensure!(accepted, "opaque refresh was not submitted");
                break;
            }
        }
        // Fabric may refresh Native as soon as the route installs, before
        // the WebRTC receive port is ready. Native waits for its return
        // subscription, so publish that leg only after opening the port.
        let tx = agent
            .data("radar".into(), DataDelivery::Reliable)?
            .publish_packets(PacketPublishOptions {
                require_capture_time: true,
                refreshable: true,
                ..Default::default()
            })?;
        ensure!(ready(tx.next().await?));
        while !matches!(
            tx.next().await?.context("publisher closed")?,
            PacketEvent::Refresh
        ) {}
        for index in 0..=2 {
            let mut packet = loop {
                if let PacketEvent::Primary { packet, .. } =
                    rx.next().await?.context("subscriber closed")?
                {
                    break packet;
                }
            };
            ensure!(packet.payload == [0xff, index, 0x80, 7] && packet.marker);
            clock.observe(packet.timestamp)?;
            ensure!(
                packet.capture_time.as_deref()
                    == Some(0xe8fe6f80_00000001u64.to_be_bytes().as_slice())
            );
            if index != 2 {
                packet.payload = vec![0xfe, index.saturating_add(1), 0x80, 7];
                ensure!(tx.submit(packet)?.is_none());
                loop {
                    if let PacketEvent::Write { accepted } =
                        tx.next().await?.context("publisher closed")?
                    {
                        ensure!(accepted);
                        break;
                    }
                }
            }
        }
        tx.close()?;
        rx.close()?;
        ensure!(tx.next().await?.is_none() && rx.next().await?.is_none());
        anyhow::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            webrtc,
            native_fixture::opaque::exchange(config, &endpoint.certificate, ROOM, "publisher")
        )?;
        anyhow::Ok(())
    })
    .await
    .context("WebRTC/Native packet exchange")??;
    Ok(())
}

#[tokio::test]
async fn loopback_webrtc_i420_crosses_real_sfu_and_closes() -> Result<()> {
    for receiver_room in [ROOM, "webrtc-production-receiver"] {
        loopback_webrtc_i420(receiver_room).await?;
    }
    Ok(())
}

async fn loopback_webrtc_i420(receiver_room: &str) -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("pulsebeam_agent_core=debug,pulsebeam::control=debug")
        .with_test_writer()
        .try_init();
    if let Some(root) = std::env::var_os("PULSEBEAM_BASELINE_ROOT") {
        let release = std::fs::read_to_string(std::path::Path::new(&root).join("etc/os-release"))?;
        ensure!(
            release.lines().any(|line| line == "ID=ubuntu"),
            "baseline is not Ubuntu"
        );
        ensure!(
            release.lines().any(|line| line == "VERSION_ID=\"24.04\""),
            "baseline is not Ubuntu 24.04"
        );
        let output = std::process::Command::new("/usr/bin/bwrap")
            .arg("--ro-bind")
            .arg(&root)
            .arg("/")
            .args([
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--",
                "/usr/bin/getconf",
                "GNU_LIBC_VERSION",
            ])
            .output()?;
        ensure!(
            output.status.success() && output.stdout == b"glibc 2.39\n",
            "baseline is not glibc 2.39"
        );
    }
    let (server, native) = if receiver_room == ROOM {
        destination::DestinationServer::with_native()
            .await
            .map(|(server, endpoint)| (server, Some(endpoint)))
    } else {
        destination::DestinationServer::start(|node| node)
            .await
            .map(|server| (server, None))
    }
    .map_err(|error| anyhow!(error.to_string()))?;
    ensure!(
        server.address().ip().is_loopback(),
        "nonlocal test listener"
    );
    let endpoint = server.endpoint();
    // This constructor selects ThreadedRuntime, production reqwest and webrtc
    // Linux sockets. No ControlledWorld or simulator clock is present.
    let http = || {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map(Box::new)
    };
    let publisher = Agent::spawn(config(&endpoint, "publisher", true)?, Host::new(http()?)).await?;
    let subscriber = Agent::spawn(
        config_in_room(&endpoint, "subscriber", false, receiver_room)?,
        Host::new(http()?),
    )
    .await?;
    let camera = publisher.create_video_input(Default::default()).await?;
    let publication = publisher
        .video("production-camera".into())?
        .publish(Default::default())?;
    let _pipe = camera.pipe_to(&publication)?;
    let subscription = subscriber
        .room(ROOM.into())?
        .participant("publisher".into())?
        .video("production-camera".into())?
        .subscribe(VideoObservation {
            visible: true,
            height: HEIGHT,
            priority: 1,
            ..Default::default()
        })?;
    publisher.join(ROOM.into())?;
    subscriber.join(receiver_room.into())?;
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::try_join!(connected(&publisher), connected(&subscriber))?;
        anyhow::Ok(())
    })
    .await
    .with_context(|| {
        format!(
            "production connection deadline: publisher={:?}, stats={}; subscriber={:?}, stats={}",
            publisher.snapshot(),
            native_statistics(&publisher),
            subscriber.snapshot(),
            native_statistics(&subscriber)
        )
    })??;

    let before = publisher.snapshot();
    let mut updates = publisher.snapshots();
    publisher.renew(config(&endpoint, "publisher", false)?.session.token)?;
    tokio::time::timeout(
        Duration::from_secs(5),
        updates.wait_for(|state| {
            state.accepted_credential_revision == Some(1)
                || state.connection == ConnectionState::TerminalFailure
        }),
    )
    .await
    .context("production authorization PATCH deadline")??;
    let renewed = publisher.snapshot();
    ensure!(
        renewed.accepted_credential_revision == Some(1)
            && renewed.connection == ConnectionState::Connected
            && renewed.generation == before.generation
            && renewed.connection_id == before.connection_id,
        "renewal replaced the live publisher: {renewed:?}"
    );
    ensure!(
        publisher.snapshot().room_id.as_deref() == Some(ROOM)
            && subscriber.snapshot().room_id.as_deref() == Some(receiver_room),
        "production participants did not occupy the intended room scopes"
    );
    if let Some(endpoint) = native {
        exchange_packets(&publisher, &endpoint).await?;
        ensure!(publisher.snapshot().generation == before.generation);
    }
    publication.ready().await?;
    let mut producer = tokio::spawn(produce_i420(camera.clone()));
    let mut observation = None;
    let media = tokio::time::timeout(Duration::from_secs(20), async {
        let remote = observation.insert(subscription.observe(ReceiveMode::Decoded).await?);
        ensure!(remote.source_track_id().is_some_and(|source| !source.is_empty()), "observation has no canonical source");
        let watch = subscriber.room(ROOM.into())?.watch(Default::default())?;
        let updates = watch.updates().map_err(|_| anyhow!("catalog observer capacity exceeded"))?;
        loop {
            let state = updates.next().map_err(|_| anyhow!("catalog observation already pending"))?
                .await.context("catalog closed before permission denial")?;
            ensure!(state.page.is_none(), "exact reception without Discover exposed catalog metadata");
            if state.status.is_terminal() {
                ensure!(
                    state.status == WatchStatus::Failed
                        && state.error.is_some_and(|error| error.code == ErrorCode::PermissionDenied),
                    "catalog did not report permission denial"
                );
                break;
            }
        }
        loop {
            tokio::select! {
                result = &mut producer => bail!("production input stopped: {result:?}"),
                update = remote.next() => match update {
                    MediaStreamUpdate::Frame { frame } => {
                        ensure!(Some(frame.track.generation) == subscriber.snapshot().generation.map(Generation::get), "wrong production generation");
                        ensure!(frame.track.receiver == remote.receiver(), "decoded frame belongs to another physical observation");
                        let OutputFrame::I420 { frame: pixels } = frame.frame else { bail!("webrtc production video did not decode"); };
                        ensure!(pixels.width == WIDTH && pixels.height == HEIGHT, "unexpected webrtc decoded dimensions");
                        ensure!(pixels.data.len() == LUMA + CHROMA + CHROMA, "invalid webrtc I420 layout");
                        let luma = pixels.data.get(..LUMA).ok_or_else(|| anyhow!("missing webrtc luma"))?;
                        ensure!(luma.iter().all(|sample| sample.abs_diff(180) <= 12), "webrtc decoded pixels do not match submitted content");
                        break anyhow::Ok(pixels);
                    }
                    // This smoke witness requires one matching decoded frame, not lossless cursor delivery.
                    MediaStreamUpdate::Track { .. } | MediaStreamUpdate::WebRtcDropped { .. } | MediaStreamUpdate::WebRtcDecodedDropped { .. } | MediaStreamUpdate::Lagged { .. } => {},
                    MediaStreamUpdate::Closed => bail!("production video closed before delivery"),
                }
            }
        }
    }).await.with_context(|| format!("production decoded-media deadline: publisher={:?}, subscriber={:?}", publisher.snapshot(), subscriber.snapshot()));
    let retained = media
        .as_ref()
        .ok()
        .and_then(|result| result.as_ref().ok())
        .cloned();
    let close = tokio::time::timeout(Duration::from_secs(5), subscriber.disconnect()).await;
    if !matches!(&close, Ok(Ok(()))) {
        let _ = subscriber.abort().await;
    }
    let pixels = media.context("production decoded media did not arrive")??;
    close.context("production agents did not close")??;
    ensure!(
        !publisher.is_closed(),
        "publisher retired before installed consumers"
    );
    ensure!(
        !subscriber.is_closed(),
        "subscriber disconnect was terminal"
    );
    let observation = observation.ok_or_else(|| anyhow!("missing production observation"))?;
    ensure!(
        matches!(observation.next().await, MediaStreamUpdate::Closed),
        "retired physical observation remained open"
    );
    ensure!(
        !subscription.is_closed(),
        "disconnect retired the named subscription"
    );
    subscription.close().await?;
    ensure!(
        subscription.is_closed(),
        "named subscription release did not close its owner"
    );
    ensure!(
        subscriber.snapshot().connection == ConnectionState::Disconnected,
        "production graceful close did not disconnect"
    );
    ensure!(
        subscriber.statistics().borrow().is_none(),
        "production webrtc graph not retired"
    );
    ensure!(
        Some(&pixels) == retained.as_ref(),
        "owning production pixels changed after close"
    );
    writeln!(
        std::io::stdout(),
        "production webrtc raw-I420 encode/real HTTP+SFU+Linux sockets/webrtc decode/owned-close PASS receiver_room={receiver_room}"
    )?;
    producer.abort();
    let _ = producer.await;
    let close = tokio::time::timeout(Duration::from_secs(5), async {
        publication.close().await?;
        ensure!(
            !camera.is_closed(),
            "publication close stopped the independent producer"
        );
        camera
            .submit(i420_frame(camera.capture_time_us().await?))
            .await
            .context("publication close prevented detached producer admission")?;
        publisher.close().await?;
        anyhow::Ok(())
    })
    .await;
    if !matches!(&close, Ok(Ok(()))) {
        let _ = publisher.abort().await;
    }
    close.context("publisher did not close")??;
    ensure!(
        publisher.is_closed(),
        "terminal publisher close was not latched"
    );
    ensure!(
        publisher.statistics().borrow().is_none(),
        "publisher webrtc graph not retired"
    );
    subscriber.close().await?;
    Ok(())
}
