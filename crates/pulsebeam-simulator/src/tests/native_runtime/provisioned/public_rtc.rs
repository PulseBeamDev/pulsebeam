use super::*;
use crate::tests::{
    native_state::{DATA_ROOM, sdp},
    quic_data::sim_quic_tls,
};
use pulsebeam_rtc_simulation::{RtpTransceiverDirection::SendOnly, VideoEncoderFactoryHandle};

#[test]
fn public_rtc_regional() -> anyhow::Result<()> {
    let seed = crate::tests::common::sim_seed();
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let root = tempfile::tempdir()?;
    // The shared fixture provisions QUIC as well, but these two endpoints use only HTTP/RTC.
    let (tls, _) = sim_quic_tls()?;
    let (mut sim, [ingress, egress, client], mut regional) =
        regional::Fixture::cold_path(seed, root.path(), tls)?;
    sim.client(client, async move {
        regional.connect();
        tokio::time::timeout(
            Duration::from_secs(12),
            receive_regional(client, ingress, egress),
        )
        .await
        .context("regional public RTC deadline")??;
        Ok(())
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("regional public RTC: {error:#}"))
}

async fn receive_regional(client: IpAddr, ingress: IpAddr, egress: IpAddr) -> anyhow::Result<()> {
    let host = NativeHost::bind(client)?;
    let (_, _lease) = host.runtime()?;
    // A joined SDK session at the publishing edge crosses the provisioned
    // ownership gate. A successful roomless connection does not check that gate.
    let (probe, _) = sdk_agent(&host, ingress, "regional-admission-probe", &["join"])?;
    probe.join(DATA_ROOM.into())?;
    wait_connected_when(&probe, None, |state| {
        state.room_id.as_deref() == Some(DATA_ROOM)
    })
    .await
    .context("regional ingress did not admit a joined SDK session")?;
    probe.close().await?;

    let factory = host.raw_peer_factory(Some(VideoEncoderFactoryHandle::builtin()?))?;
    // The public SDK installs the exact format, not any H.264 profile with
    // the same packetization mode. Use its Constrained Baseline envelope.
    let (mut publisher, source, sender) = sdp::camera(&factory, SendOnly, b"1", b"42e01f")?;
    let whip = sdp::connect_sdp_peer(
        &publisher,
        ingress,
        sdp::WHIP_CAMERA,
        sdp::CAMERA_OWNER,
        &["join", "publish"],
    )
    .await?;
    sdp::require_camera_sdp(&publisher, &sender, &whip, SendOnly).await?;

    let observer = host.observe_udp_rtp_pair(ingress, egress);
    let (viewer, runtime) = sdk_agent(
        &host,
        egress,
        "regional-rtc-viewer",
        &["discover", "subscribe"],
    )?;
    let room = viewer.room(DATA_ROOM.into())?;
    let watch = room.watch(None)?;
    runtime.connect().await?;
    let initial = wait_connected(&viewer, None).await?;
    let updates = watch.updates()?;
    let mut tick = tokio::time::interval(Duration::from_millis(34));
    let mut frame = 0;
    // SDP installs the WHIP ingest slot, but its track is announced on RTP
    // activity. Do not wait for remote discovery before sending the first RTP.
    let publication = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    frame += 1;
                    sdp::push_camera(&source, frame, 40)?;
                }
                state = updates.next() => {
                    let state = state?.context("regional public catalog closed")?;
                    anyhow::ensure!(!state.status.is_terminal(), "regional catalog failed: {:?}", state.error);
                    if let Some(track) = state.participants.into_iter().flatten()
                        .find(|participant| participant.id() == sdp::CAMERA_OWNER)
                        .and_then(|participant| participant.tracks().into_iter().find(|track| track.track_id == "whip-h264"))
                    {
                        break Ok::<_, anyhow::Error>(track.id);
                    }
                }
            }
        }
    }).await.with_context(|| format!("active WHIP publication did not reach the regional catalog; endpoint RTP={:?}", observer.peaks()))??;
    let subscription = room
        .participant(sdp::CAMERA_OWNER.into())?
        .video("whip-h264".into())?
        .subscribe(None)?;
    // Keep the source live while the advertised window acquires its route.
    let install = wait_mixed_video_installed(&subscription);
    tokio::pin!(install);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                frame += 1;
                sdp::push_camera(&source, frame, 170)?;
            }
            result = &mut install => {
                result.with_context(|| format!("regional SDK did not install WHIP source {publication}: {:?}; endpoint RTP={:?}", subscription.state(), observer.peaks()))?;
                break;
            }
        }
    }
    anyhow::ensure!(
        !publication.is_empty()
            && subscription.state().source_track_id.as_deref() == Some(publication.as_str())
    );
    let output = subscription.frames()?;
    tick.reset_immediately();
    let first = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    frame += 1;
                    sdp::push_camera(&source, frame, 170)?;
                }
                first = output.next() => break first?.context("regional public video receiver closed"),
            }
        }
    }).await.with_context(|| format!("regional SDK did not decode the installed WHIP source {publication}; endpoint RTP={:?}", observer.peaks()))??;
    anyhow::ensure!(
        (first.frame.width, first.frame.height) == (sdp::WIDTH, sdp::HEIGHT)
            && first
                .frame
                .data
                .first()
                .is_some_and(|luma| luma.abs_diff(170) <= 8)
            && subscription.state().source_track_id.as_deref() == Some(publication.as_str())
            && viewer.snapshot().generation == initial.generation,
        "first regional decode was not from the current WHIP source"
    );
    let wire = observer.peaks();
    anyhow::ensure!(
        wire.sent_count > 0 && wire.received_count > 0,
        "no regional RTC endpoint traffic: {wire:?}"
    );
    media_claims::emit(MediaClaim {
        predicate: "source-frames-decoded",
        source_endpoint: "whip",
        receiver_endpoint: "native-rtc",
        direction: "publish-to-subscribe",
        path: "regional",
        grade: "decoded",
        codec: "h264",
        structure: "l1t1",
        admission: "admitted",
        startup: "warm",
        protection: "none",
        fault: "none",
        sample_min_frames: 1,
    })?;
    watch.close().await;
    viewer.close().await?;
    whip.delete().await?;
    publisher.close()?;
    Ok(())
}

fn sdk_agent(
    host: &NativeHost,
    server: IpAddr,
    subject: &str,
    allow: &[&str],
) -> anyhow::Result<(Arc<Agent>, RuntimeAgent)> {
    let config = Config::new(pulsebeam_agent_core::AgentConfig {
        endpoint: format!("http://{server}:7070"),
        token: pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(json!([{"rooms":[DATA_ROOM],"allow":allow}]))?,
            subject,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                + 60,
        )?
        .token,
        retry: Default::default(),
        log_level: Default::default(),
    });
    let host = host.clone();
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    Ok((Agent::from_runtime(runtime.clone()), runtime))
}
