use super::super::*;
use http::StatusCode;
use pulsebeam_agent_core::{AgentCommand, FailureClass, HttpMethod, Notification};
use pulsebeam_agent_quic::executor::host::Agent as QuicAgent;
use std::{net::SocketAddr, num::NonZeroUsize};
use tokio::sync::mpsc;

const ROOM: &str = "capacity-stage";
const PUBLISHER: &str = "cap-publisher";
const WAIT: Duration = Duration::from_secs(5);

#[test]
fn node_capacity_native_and_quic() -> anyhow::Result<()> {
    replay(false)
}

#[test]
fn node_capacity_ice_tcp() -> anyhow::Result<()> {
    replay(true)
}

fn replay(tcp_only: bool) -> anyhow::Result<()> {
    let seed = crate::tests::common::sim_seed();
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let mut sim = turmoil::Builder::new()
        .rng_seed(seed)
        .simulation_duration(Duration::from_secs(20))
        .build();
    let subnet = reserve_subnet();
    let server = subnet_ip(subnet, 1);
    let client = subnet_ip(subnet, 2);
    let (tls, roots) = if tcp_only {
        (None, None)
    } else {
        let (tls, roots) = crate::tests::quic_data::sim_quic_tls()?;
        (Some(tls), Some(roots))
    };
    sim.host(server, move || {
        let tls = tls.clone();
        async move {
            let builder = sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), 2)
                .max_connections(NonZeroUsize::new(3));
            let builder = if let Some(tls) = tls {
                builder
                    .udp_only()
                    .with_native_quic("edge.example".into(), tls)
            } else {
                builder.tcp_only()
            };
            builder
                .run(tokio_util::sync::CancellationToken::new())
                .await?;
            Ok(())
        }
    });
    sim.client(client, async move {
        exercise(client, server, roots).await?;
        Ok(())
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("capacity replay (ICE-TCP only: {tcp_only}): {error:#}"))
}

struct CreationStatus {
    http: Box<dyn AsyncHttpClient>,
    observed: mpsc::Sender<StatusCode>,
}

impl AsyncHttpClient for CreationStatus {
    fn execute(
        &self,
        request: pulsebeam_core::net::HttpRequest,
    ) -> pulsebeam_core::net::HttpResult<'_> {
        Box::pin(async move {
            let create =
                request.uri().path() == "/api/v1/native" && request.method() == http::Method::POST;
            let response = self.http.execute(request).await?;
            if create {
                let _ = self.observed.try_send(response.status());
            }
            Ok(response)
        })
    }
}

fn token(id: &str, actions: &[&str]) -> anyhow::Result<String> {
    let expiry = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 60;
    Ok(pulsebeam_server::sign_participant_token(
        &pulsebeam_server::insecure_dev_api_key()?,
        &serde_json::from_value(serde_json::json!([{"rooms":[ROOM],"allow":actions}]))?,
        id,
        expiry,
    )?
    .token)
}

fn join(
    host: &NativeHost,
    server: IpAddr,
    id: &str,
    actions: &[&str],
    statuses: Option<mpsc::Sender<StatusCode>>,
) -> anyhow::Result<Arc<Agent>> {
    let mut config = Config::new(pulsebeam_agent_core::AgentConfig {
        endpoint: format!("http://{server}:7070"),
        token: token(id, actions)?,
        retry: Default::default(),
        log_level: Default::default(),
    });
    config.media.video_input = VideoInput::EncodedH264;
    let http = create_http_client();
    let http: Box<dyn AsyncHttpClient> = match statuses {
        Some(observed) => Box::new(CreationStatus { http, observed }),
        None => http,
    };
    let host = host.clone();
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(http), move || host.runtime())?;
    tokio::task::spawn_local(actor);
    let agent = Agent::from_runtime(runtime);
    agent.join(ROOM.into())?;
    Ok(agent)
}

async fn expect_native_refusal(
    host: &NativeHost,
    server: IpAddr,
    id: &str,
    actions: &[&str],
    status: StatusCode,
) -> anyhow::Result<()> {
    let (observed, mut results) = mpsc::channel(1);
    let denied = join(host, server, id, actions, Some(observed))?;
    let result = tokio::time::timeout(WAIT, results.recv())
        .await
        .with_context(|| format!("no native creation response for {id}"))?;
    anyhow::ensure!(
        result == Some(status),
        "{id}: expected {status}, got {result:?}"
    );
    anyhow::ensure!(denied.snapshot().room_id.is_none());
    denied.close().await?;
    Ok(())
}

async fn quic_placement(
    request: pulsebeam_agent_core::HttpRequest,
) -> Option<pulsebeam_agent_core::HttpResponse> {
    if request.method != HttpMethod::Post {
        return None;
    }
    let uri = request.uri.strip_prefix("https://")?;
    let mut builder = http::Request::post(format!("http://{uri}"));
    for header in request.headers {
        builder = builder.header(header.name, header.value);
    }
    let response = create_http_client()
        .execute(builder.body(request.body).ok()?)
        .await
        .ok()?;
    let (parts, body) = response.into_parts();
    Some(pulsebeam_agent_core::HttpResponse {
        status: parts.status.as_u16(),
        headers: Vec::new(),
        body,
    })
}

fn quic_join(
    client: IpAddr,
    server: IpAddr,
    roots: noq_proto::rustls::RootCertStore,
) -> anyhow::Result<QuicAgent> {
    let mut agent = QuicAgent::new(
        pulsebeam_agent_core::AgentConfig {
            endpoint: format!("https://{server}:7070"),
            token: token("cap-quic", &["join"])?,
            retry: Default::default(),
            log_level: Default::default(),
        },
        client,
        roots,
    )
    .map_err(|error| anyhow::anyhow!("QUIC agent: {error:?}"))?
    .with_sim_services("edge.example".into(), server, quic_placement);
    agent.command(AgentCommand::Join(ROOM.into()))?;
    Ok(agent)
}

async fn quic_progress(
    agent: &mut QuicAgent,
    at_capacity: bool,
    server: IpAddr,
) -> anyhow::Result<()> {
    tokio::time::timeout(WAIT, async {
        loop {
            while let Some(notification) = agent.next_notification() {
                if let Notification::Failure(error) = notification {
                    anyhow::ensure!(
                        at_capacity
                            && error.class == FailureClass::Transient
                            && error.message == "QUIC admission unavailable",
                        "unexpected QUIC failure: {error:?}"
                    );
                    anyhow::ensure!(agent.snapshot().connection_id.is_none());
                    return Ok(());
                }
            }
            if let Some(peer) = agent.quic_peer() {
                anyhow::ensure!(!at_capacity, "QUIC admitted beyond the node cap");
                anyhow::ensure!(peer == SocketAddr::new(server, 3478));
                anyhow::ensure!(agent.snapshot().room_id.as_deref() == Some(ROOM));
                return Ok(());
            }
            agent
                .turn()
                .await
                .map_err(|error| anyhow::anyhow!("QUIC turn: {error:?}"))?;
        }
    })
    .await
    .context("QUIC did not reach admission decision")?
}

async fn wait_for_video(
    probe: &MediaProbe,
    generation: u64,
    min_pictures: u64,
) -> anyhow::Result<()> {
    tokio::time::timeout(WAIT, async {
        loop {
            if probe.ready(generation)? && probe.state.lock().unwrap().blocks >= min_pictures {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("waiting for fresh decoded pictures")?
}

async fn exercise(
    client: IpAddr,
    server: IpAddr,
    roots: Option<noq_proto::rustls::RootCertStore>,
) -> anyhow::Result<()> {
    let host = NativeHost::bind(client)?;
    let publisher = join(&host, server, PUBLISHER, &["join", "publish"], None)?;
    let viewer = join(&host, server, "cap-viewer", &["join", "subscribe"], None)?;
    let spare = join(&host, server, "cap-spare", &["join"], None)?;
    let (_, viewer_session, spare_session) = tokio::try_join!(
        wait_connected(&publisher, None),
        wait_connected(&viewer, None),
        wait_connected(&spare, None),
    )?;
    let generation = viewer_session.generation.context("viewer generation")?;
    anyhow::ensure!(spare_session.room_id.as_deref() == Some(ROOM));

    let subscription = viewer
        .room(ROOM.into())?
        .participant(PUBLISHER.into())?
        .video("camera".into())?
        .subscribe(None)?;
    let owner = publisher.video("camera".into())?.publish(None)?;
    let input = publisher.create_video_input(Default::default()).await?;
    let _pipe = input.pipe_to(&owner)?;
    let pump = async {
        // This replay proves admission isolation, not media throughput. Pace
        // the standalone keyframes so the native drain cannot see a burst.
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        for frame_number in 0.. {
            tick.tick().await;
            let source = if frame_number % 2 == 0 {
                pulsebeam_testdata::QualityVideoSource::Zero
            } else {
                pulsebeam_testdata::QualityVideoSource::One
            };
            input
                .submit(video_frame_for(input.capture_time_us().await?, source))
                .await?;
        }
        anyhow::Ok(())
    };
    let run = async {
        wait_mixed_video_installed(&subscription).await?;
        let media = subscription.observe(ReceiveMode::Decoded).await?;
        let source = owner
            .state()
            .admission
            .publication_id
            .context("publisher identity")?;
        anyhow::ensure!(media.source_track_id().as_deref() == Some(source.as_str()));
        let probe = MediaProbe::start(media.clone(), generation, core_ffi::MediaKind::Video);
        probe.begin_window()?;
        wait_for_video(&probe, generation, 2)
            .await
            .context("initial video decode")?;
        probe.finish_window(generation)?;
        probe.begin_window()?;

        // The valid arrival reaches normal capacity refusal; a signed token
        // without room Join is refused for authorization even while full.
        expect_native_refusal(
            &host,
            server,
            "cap-no-join",
            &["subscribe"],
            StatusCode::FORBIDDEN,
        )
        .await?;
        expect_native_refusal(
            &host,
            server,
            "cap-overflow",
            &["join"],
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await?;
        let mut quic = roots
            .map(|roots| quic_join(client, server, roots))
            .transpose()?;
        if let Some(quic) = &mut quic {
            quic_progress(quic, true, server).await?;
        }
        wait_for_video(&probe, generation, 5)
            .await
            .context("video decode at capacity")?;
        probe.finish_window(generation)?;

        spare.close().await?;
        if let Some(quic) = &mut quic {
            quic_progress(quic, false, server).await?;
        } else {
            let newcomer = join(&host, server, "cap-overflow", &["join"], None)?;
            wait_connected(&newcomer, None).await?;
            newcomer.close().await?;
        }
        probe.begin_window()?;
        wait_for_video(&probe, generation, 2)
            .await
            .context("video decode after reopening capacity")?;
        probe.finish_window(generation)?;
        anyhow::ensure!(viewer.snapshot().generation == Some(generation));
        anyhow::ensure!(media.source_track_id().as_deref() == Some(source.as_str()));
        Ok(())
    };
    tokio::select! {
        result = pump => {
            result?;
            anyhow::bail!("video input stopped during capacity replay");
        }
        result = run => result,
    }
}
