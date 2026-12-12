use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use lite_fixture::{Client, JoinCheck, Signaling};
use pulsebeam_agent_core::{
    AgentCommand, AgentConfig, DesiredState, HttpHeader, HttpRequest, HttpResponse, LiteResource,
    MediaKind, MediaSlot, PublicationIntent, TrackSelector,
};
use pulsebeam_agent_lite::{
    bindings::{Feedback, MediaScope, RtpPayload},
    jitter,
    pump::Event,
    udp::Turn,
};
use pulsebeam_runtime::time::{Instant, timeout, timeout_at};

struct Placement;

impl Signaling for Placement {
    async fn exchange(&self, request: &HttpRequest) -> Result<HttpResponse> {
        let mut request = request.clone();
        request.headers.push(HttpHeader {
            name: "x-forwarded-proto".into(),
            value: "https".into(),
        });
        super::http_client::sim_placement(request)
            .await
            .context("simulated Lite signaling")
    }
}

async fn join(address: SocketAddr, token: &str, intent: DesiredState) -> Result<Box<Client>> {
    let mut client = Client::join(
        &Placement,
        AgentConfig {
            endpoint: format!("https://{address}"),
            token: token.into(),
            retry: Default::default(),
            log_level: Default::default(),
        },
        "stage",
        address.ip(),
        JoinCheck::Ordinary,
    )
    .await?;
    client.command(AgentCommand::ReplaceDesired(intent))?;
    client
        .lifecycle(&Placement, JoinCheck::Ordinary, false)
        .await?;
    Ok(client)
}

async fn next(client: &mut Client) -> Result<Event> {
    loop {
        match client.turn(Instant::now(), |_, _, event, update| Some((event, update)))? {
            Turn::Observed((event, update)) => {
                if let Some(update) = update {
                    client.observe(update)?;
                    client
                        .lifecycle(&Placement, JoinCheck::Ordinary, false)
                        .await?;
                }
                return Ok(event);
            }
            Turn::Closed(reason) => anyhow::bail!("Lite closed: {reason:?}"),
            Turn::Yield => pulsebeam_runtime::task::yield_now().await,
            Turn::Idle(deadline) => {
                let socket = &client.carrier(client.active()?)?.socket;
                if let Some(deadline) = deadline {
                    if let Ok(result) = timeout_at(deadline.into(), socket.readable()).await {
                        result?;
                    }
                } else {
                    socket.readable().await?;
                }
            }
        }
    }
}

async fn drive(client: &mut Client) -> Result<()> {
    loop {
        next(client).await?;
    }
}

async fn installed(
    client: &mut Client,
    target: &LiteResource,
) -> Result<(MediaScope, String, u32)> {
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some((_, live)) = client.bindings()?.live_target(target) {
                return Ok((
                    live.scope,
                    live.admission.publication_id.clone(),
                    live.instance.primary,
                ));
            }
            next(client).await?;
        }
    })
    .await
    .with_context(|| format!("Lite binding not installed: {target:?}"))?
}

pub(super) async fn opus_exchange(
    address: SocketAddr,
    publisher: &str,
    viewer: &str,
) -> Result<()> {
    let mut intent = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    intent.publications.push(PublicationIntent {
        slot: "voice".into(),
        track_id: "voice".into(),
        kind: MediaKind::Audio,
        active: true,
    });
    let mut tx = join(address, publisher, intent).await?;
    let target = LiteResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let (source, publication, primary) = installed(&mut tx, &target).await?;
    ensure!(primary != 0 && !publication.is_empty());
    let mut intent = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    intent.audio.selected.push(TrackSelector {
        room: "stage".into(),
        participant_id: "alice".into(),
        track_id: "voice".into(),
    });
    let mut rx = join(address, viewer, intent).await?;
    let (sink, received_id, ssrc) = installed(
        &mut rx,
        &LiteResource::AudioSubscription(publication.clone()),
    )
    .await?;
    ensure!(received_id == publication && ssrc != 0);

    let sender = tx.bindings_mut()?.sender(source);
    let budget = sender.payload_budget(&[]).context("Opus payload budget")?;
    let packet = |index: u32| RtpPayload {
        timestamp: index.wrapping_mul(960),
        marker: index == 0,
        payload: vec![0xf8; if index == 1 { budget } else { 3 }].into(),
        extensions: vec![],
    };
    let mut oversized = packet(0);
    oversized.payload = vec![0; budget + 1].into();
    let rejected = sender
        .submit(Instant::now().into(), oversized.clone())
        .unwrap_err();
    ensure!(rejected.packet == oversized);

    let mut slow = jitter::Buffer::new(
        sink,
        jitter::Limits::for_rtp(Duration::from_millis(8), 8, 4, 8192).context("reader limits")?,
    );
    let mut fast = packet_client::Ordered::new(sink);
    let send = async {
        for index in 0..36 {
            tx.bindings_mut()?
                .sender(source)
                .submit(Instant::now().into(), packet(index))?;
            if let Ok(result) = timeout(Duration::from_millis(20), drive(&mut tx)).await {
                result?;
            }
        }
        drive(&mut tx).await
    };
    let mut refused = 0;
    let mut released = 0;
    let mut anchor = None;
    let mut index = 0;
    let receive = async {
        let mut first = None;
        loop {
            let event = if let Some(due) = fast.deadline() {
                timeout_at(due.into(), next(&mut rx))
                    .await
                    .ok()
                    .transpose()?
            } else {
                Some(next(&mut rx).await?)
            };
            let bindings = rx.bindings()?;
            if let Some(primary) = event.as_ref().and_then(|e| bindings.primary(e)) {
                let received = primary.packet;
                let expected = packet(index);
                let (position, timestamp) =
                    *first.get_or_insert((received.position, received.header.timestamp));
                ensure!(primary.scope == sink && received.header.ssrc == ssrc);
                ensure!(received.position == position + u64::from(index));
                ensure!(received.header.timestamp == timestamp.wrapping_add(expected.timestamp));
                ensure!(
                    received.header.marker == expected.marker
                        && received.payload == expected.payload
                );
                let now = Instant::now().into();
                ensure!(matches!(fast.push(now, &primary), jitter::Push::Queued));
                // Withhold one packet from the stalled reader, not from the live reader.
                if index != 1 {
                    match slow.push(now, primary.jitter_input()) {
                        jitter::Push::Rejected {
                            reason: jitter::Rejected::Capacity,
                            ..
                        } => refused += 1,
                        jitter::Push::Queued => (),
                        other => anyhow::bail!("recording admission: {other:?}"),
                    }
                }
                index += 1;
            } else if let Some(Feedback::Sender(scope, report)) =
                event.as_ref().and_then(|e| bindings.feedback(e))
            {
                ensure!(scope == sink && report.ssrc == ssrc && first.is_some());
                let ntp = (u64::from(report.ntp_seconds) << 32) | u64::from(report.ntp_fraction);
                if let Some((time, timestamp)) = anchor {
                    let elapsed = ntp.checked_sub(time).context("backwards sender clock")?;
                    let ticks = (u128::from(elapsed) * 48_000) >> 32;
                    ensure!(
                        ticks.abs_diff(48_000) <= 48,
                        "missed report interval: {ticks} ticks"
                    );
                    ensure!(
                        ticks.abs_diff(u128::from(report.rtp_timestamp.wrapping_sub(timestamp)))
                            <= 1
                    );
                    ensure!(released == 36 && refused == 31);
                    break;
                }
                anchor = Some((ntp, report.rtp_timestamp));
            }
            while let Some(output) = fast
                .poll(Instant::now().into())
                .map_err(|_| anyhow::anyhow!("reader clock"))?
            {
                ensure!(
                    matches!(output, jitter::Output::Packet { input, .. } if input.packet.payload == packet(released).payload)
                );
                released += 1;
            }
        }
        for index in 0..5 {
            let output = slow
                .poll(Instant::now().into())
                .map_err(|_| anyhow::anyhow!("recording clock"))?;
            if index == 1 {
                ensure!(
                    matches!(output, Some(jitter::Output::Gap { sequence, reason: jitter::GapReason::Deadline }) if sequence.end == sequence.start + 1)
                );
            } else {
                ensure!(
                    matches!(output, Some(jitter::Output::Packet { input, .. }) if input.packet.payload == packet(index).payload)
                );
            }
        }
        anyhow::Ok(())
    };
    let result = pulsebeam_runtime::select! {
        result = send => return result,
        result = timeout(Duration::from_secs(3), receive) => result,
    };
    result.with_context(|| format!("Opus: received {index}, released {released}, refused {refused}, sender clock {anchor:?}"))??;
    tx.leave(&Placement).await?;
    rx.leave(&Placement).await?;
    Ok(())
}
