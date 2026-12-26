use std::rc::Rc;

use super::*;
use crate::tests::common::native::UdpRtpWindow;
use pulsebeam::sim_metrics::wan_repair;
use pulsebeam_agent_native::{
    NativeReceiverInfo,
    ffi::{NativeError, VideoFrames, VideoSubscription},
};
use tokio::sync::{oneshot, watch};

const SUBJECT: &str = "cutoff-viewer";

#[test]
fn protected_viewer_loses_media_after_subscribe_authority_cutoff() -> anyhow::Result<()> {
    prove_h264_protection(ProtectionCase::AuthorizationCutoff)
}

pub(super) struct ControlViewer {
    publication: oneshot::Sender<String>,
    decoded: watch::Receiver<DecodeProgress>,
    wire: oneshot::Receiver<Rc<UdpRtpWindow>>,
    _lifetime: oneshot::Sender<()>,
}

#[derive(Clone, Copy, Default, Debug)]
struct DecodeProgress {
    count: u64,
    last_timestamp: u32,
}

impl ControlViewer {
    pub(super) fn install(
        sim: &mut pulsebeam_sim_net::Driver,
        client: IpAddr,
        edge: IpAddr,
        publisher: &'static str,
        track: &'static str,
    ) -> Self {
        let (publication, expected) = oneshot::channel();
        let (decoded, progress) = watch::channel(DecodeProgress::default());
        let (wire, wire_observer) = oneshot::channel();
        let (lifetime, finished) = oneshot::channel();
        sim.start(client, async move {
            let observe = async {
                let expected: String = expected.await.context("H264 source was not published")?;
                let host = NativeHost::bind(client)?;
                wire.send(host.observe_udp_rtp(edge))
                    .map_err(|_| anyhow::anyhow!("control RTP observer was dropped"))?;
                let token = sign("uninterrupted-viewer", &["subscribe"], 60)?;
                let (viewer, runtime) = start_regional_agent(client, edge, token, false)?;
                let feed = subscribe(&viewer, publisher, track)?;
                runtime.connect().await?;
                wait_mixed_video_installed(&feed).await?;
                let frames = feed.frames()?;
                let (receiver, mut previous) = next_picture(&feed, &frames, &expected).await?;
                decoded.send_replace(DecodeProgress {
                    count: 1,
                    last_timestamp: previous,
                });
                loop {
                    let (next_receiver, picture) = next_picture(&feed, &frames, &expected).await?;
                    anyhow::ensure!(next_receiver == receiver, "control viewer silently rebound");
                    ensure_newer(previous, picture)?;
                    previous = picture;
                    decoded.send_modify(|progress| {
                        progress.count += 1;
                        progress.last_timestamp = picture;
                    });
                }
            };
            let result: anyhow::Result<()> = tokio::select! {
                result = observe => result,
                _ = finished => Ok(()),
            };
            result.map_err(Into::into)
        })
        .expect("register simulation host");
        Self {
            publication,
            decoded: progress,
            wire: wire_observer,
            _lifetime: lifetime,
        }
    }
}

pub(super) async fn prove_cutoff(
    client: IpAddr,
    [primary, edge]: [IpAddr; 2],
    publisher: &str,
    track: &str,
    publication: &str,
    control: ControlViewer,
    arms: &playout::Arms,
) -> anyhow::Result<()> {
    let ControlViewer {
        publication: announce,
        mut decoded,
        wire: control_wire,
        _lifetime,
    } = control;
    let host = NativeHost::bind(client)?;
    let wire = host.observe_udp_rtp(edge);
    let initial = sign(SUBJECT, &["join", "subscribe"], 60)?;
    let (viewer, runtime) = start_regional_agent(client, edge, initial, false)?;
    let feed = subscribe(&viewer, publisher, track)?;
    runtime.connect().await?;
    wait_mixed_video_installed(&feed).await?;
    let frames = feed.frames()?;
    let (revoked_receiver, previous) = next_picture(&feed, &frames, publication).await?;
    let live_rtp = wire.peaks().received_count;
    anyhow::ensure!(
        live_rtp > 0,
        "no positive control for the revoked viewer's RTP observer"
    );
    let connection = viewer
        .support_report()
        .connection_id
        .context("cutoff viewer connection")?;
    // No other local interest can keep the import alive across renewal.
    renew(&viewer, sign(SUBJECT, &["join", "subscribe"], 90)?).await?;
    let before = wire.peaks().received_count;
    // A decoded callback can already be queued at renewal.
    tokio::time::timeout(Duration::from_secs(2), async {
        while wire.peaks().received_count == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("no fresh RTP after renewal")?;
    let (renewed, picture) = next_picture(&feed, &frames, publication).await?;
    anyhow::ensure!(
        renewed == revoked_receiver,
        "expiry-only renewal rebound the receiver"
    );
    ensure_newer(previous, picture)?;
    announce
        .send(publication.to_owned())
        .map_err(|_| anyhow::anyhow!("control viewer left"))?;
    let control_wire = control_wire
        .await
        .context("authorized viewer's RTP observer")?;
    tokio::time::timeout(Duration::from_secs(4), async {
        let _ = decoded.wait_for(|progress| progress.count > 0).await?;
        arms.require_primary()?;
        anyhow::Ok(())
    })
    .await
    .context("both viewers did not receive the Protected H264 source")??;

    wan_repair::arm_h264(((primary, 7445).into(), (edge, 7445).into()));
    let pending = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(report) = wan_repair::report().filter(|p| p.nack_reports > 0) {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("no NACK before cutoff")?;
    pulsebeam_sim_net::set_pair(primary, edge, pulsebeam_sim_net::Path::Held)?;
    let control_before = (*decoded.borrow(), control_wire.peaks().received_count);
    let updates = feed.updates()?;
    renew(&viewer, sign(SUBJECT, &["join"], 120)?).await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(state) = updates.next().await? {
            let denied = state
                .error
                .as_ref()
                .or(state.execution_error.as_ref())
                .is_some_and(|error| error.code == core_ffi::ErrorCode::PermissionDenied);
            if denied && state.execution != core_ffi::PublicationExecution::Installed {
                anyhow::ensure!(
                    state.local_enabled && !state.closed,
                    "application intent was removed"
                );
                return anyhow::Ok(());
            }
        }
        anyhow::bail!("video subscription closed without reporting the authority cutoff");
    })
    .await
    .context("revoked subscription did not report a permission cutoff")??;
    let at_revocation = wan_repair::report().context("repair lost its reached identity")?;
    anyhow::ensure!(
        at_revocation.position == pending.position && at_revocation.repair_offers == 0,
        "repair was not pending at the effective cutoff: {at_revocation:?}"
    );
    pulsebeam_sim_net::set_pair(primary, edge, pulsebeam_sim_net::Path::Open)?;

    // Keep both viewer sessions and their UDP associations live throughout the drain.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let at_cutoff = wire.peaks().received_count;
    let control_at_cutoff = (*decoded.borrow(), control_wire.peaks().received_count);
    let until = tokio::time::Instant::now() + Duration::from_millis(600);
    match tokio::time::timeout_at(until, frames.next()).await {
        Ok(Ok(Some(_))) => anyhow::bail!("revoked reader decoded H264 after the cutoff drain"),
        Ok(Err(NativeError::Operation { info }))
            if info.code == core_ffi::ErrorCode::PermissionDenied => {}
        Ok(Err(other)) => return Err(other.into()),
        Ok(Ok(None)) | Err(_) => {}
    }
    tokio::time::sleep_until(until).await;
    // Account for all repair offers through the entire revoked observation window.
    wait_repair().await?;
    anyhow::ensure!(
        wire.peaks().received_count == at_cutoff,
        "revoked viewer still received RTP on its native socket"
    );
    let control_after = (*decoded.borrow(), control_wire.peaks().received_count);
    anyhow::ensure!(
        control_after.0.count >= control_at_cutoff.0.count + 4
            && control_after.1 > control_at_cutoff.1,
        "authorized viewer stopped progressing (decode, RTP ingress): \
         before {control_before:?}, cutoff {control_at_cutoff:?}, after {control_after:?}"
    );
    ensure_newer(
        control_at_cutoff.0.last_timestamp,
        control_after.0.last_timestamp,
    )?;
    anyhow::ensure!(feed.state().execution != core_ffi::PublicationExecution::Installed);
    anyhow::ensure!(viewer.support_report().connection_id.as_ref() == Some(&connection));
    arms.require_primary()?;
    frames.close();
    renew(&viewer, sign(SUBJECT, &["join", "subscribe"], 180)?).await?;
    wait_mixed_video_installed(&feed).await.with_context(|| {
        format!(
            "current grant did not reinstall the subscription: {:?}",
            feed.state()
        )
    })?;
    let fresh_frames = feed.frames()?;
    let (first_receiver, first) = next_picture(&feed, &fresh_frames, publication).await?;
    let (second_receiver, second) = next_picture(&feed, &fresh_frames, publication).await?;
    anyhow::ensure!(first_receiver == second_receiver);
    anyhow::ensure!(
        first_receiver.receiver != revoked_receiver.receiver
            && first_receiver.generation == revoked_receiver.generation,
        "renewal must install a fresh receiver without replacing the session"
    );
    ensure_newer(first, second)?;
    match frames.next().await {
        Ok(None) => {}
        Err(NativeError::Operation { info })
            if info.code == core_ffi::ErrorCode::PermissionDenied => {}
        other => anyhow::bail!("retired reader did not remain closed: {other:?}"),
    }
    anyhow::ensure!(
        wire.peaks().received_count > at_cutoff,
        "restored authority did not resume RTP ingress"
    );
    anyhow::ensure!(viewer.support_report().connection_id == Some(connection));
    Ok(())
}

pub(super) async fn wait_repair() -> anyhow::Result<()> {
    let p = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(report) = wan_repair::report()
                .filter(|p| p.late_original_matches.is_some() && p.rtc_enqueues > 0)
            {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| format!("H264 repair not delivered: {:?}", wan_repair::report()))?;
    anyhow::ensure!(
        p.repaired_timestamp == Some(p.live_wire_timestamp)
            && p.nack_reports > 0
            && p.repair_attempts == 1
            && p.repair_offers == 1
            && p.late_original_matches == Some(true)
            && p.late_original_offers == Some(0)
            && p.rtc_enqueues == 1,
        "expected one exact H264 repair to one authorized receiver: {p:?}"
    );
    Ok(())
}

fn sign(subject: &str, allow: &[&str], ttl: u64) -> anyhow::Result<String> {
    let key = pulsebeam_server::insecure_dev_api_key()?;
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    Ok(pulsebeam_server::sign_participant_token(
        &key,
        &serde_json::from_value(json!([{"rooms":["stage"],"allow":allow}]))?,
        subject,
        wall + ttl,
    )?
    .token)
}

fn subscribe(
    viewer: &Agent,
    publisher: &str,
    track: &str,
) -> anyhow::Result<Arc<VideoSubscription>> {
    Ok(viewer
        .room("stage".into())?
        .participant(publisher.into())?
        .video(track.into())?
        .subscribe(None)?)
}

async fn next_picture(
    subscription: &VideoSubscription,
    frames: &VideoFrames,
    publication: &str,
) -> anyhow::Result<(NativeReceiverInfo, u32)> {
    let picture = tokio::time::timeout(Duration::from_secs(2), frames.next())
        .await
        .context("source-correlated H264 did not reach the viewer")??
        .context("live receiver closed")?;
    anyhow::ensure!(subscription.state().source_track_id.as_deref() == Some(publication));
    anyhow::ensure!(picture.frame.height == 720);
    let timestamp = picture
        .metadata
        .rtp_timestamp
        .context("decoded H264 capture identity")?;
    Ok((picture.track, timestamp))
}

fn ensure_newer(before: u32, after: u32) -> anyhow::Result<()> {
    let advance = after.wrapping_sub(before);
    anyhow::ensure!(
        advance != 0 && advance < (1 << 31),
        "H264 capture did not advance: {before} -> {after}"
    );
    Ok(())
}
