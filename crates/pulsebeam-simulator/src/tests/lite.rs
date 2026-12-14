use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use lite_fixture::{Client, JoinCheck, Signaling};
use pulsebeam_agent_core::{
    AgentCommand, AgentConfig, DataDelivery, DesiredState, HttpHeader, HttpRequest, HttpResponse,
    LiteResource, MediaKind, MediaSlot, PublicationIntent, TopicPublisher, TrackSelector,
};
use pulsebeam_agent_lite::{
    bindings::{Feedback, Forwarding, MediaScope, RtpPayload, WriteError},
    jitter, message,
    pump::Event,
    udp::Turn,
};
use pulsebeam_runtime::time::{Instant, timeout, timeout_at};

pub(super) mod mobility;
mod topics;
pub(super) use topics::exchange as topic_exchange;
mod video;
pub(super) use video::{encoded, encoded_with, h264_exchange, refresh, submit, video_samples};

fn native(
    address: SocketAddr,
    rtc_host: std::net::IpAddr,
    rtc_token: &str,
) -> Result<std::sync::Arc<pulsebeam_agent_native::ffi::Agent>> {
    use super::common::{client::create_http_client, native::NativeHost};
    use pulsebeam_agent_native::{Agent as RuntimeAgent, AudioInput, Config, Host, VideoInput};
    let host = NativeHost::bind(rtc_host)?;
    let mut config = Config::new(AgentConfig {
        endpoint: format!("http://{address}"),
        token: rtc_token.into(),
        retry: Default::default(),
        log_level: Default::default(),
    });
    config.media.audio_input = AudioInput::EncodedOpus { channels: 2 };
    config.media.video_input = VideoInput::EncodedH264;
    let (runtime, actor) =
        RuntimeAgent::managed_with_services(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    Ok(pulsebeam_agent_native::ffi::Agent::from_runtime(runtime))
}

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
    join_at(
        address,
        address.ip(),
        token,
        "video/h264",
        Forwarding::Whole,
        intent,
    )
    .await
}

pub(super) async fn join_at(
    address: SocketAddr,
    local: std::net::IpAddr,
    token: &str,
    mime: &str,
    forwarding: Forwarding,
    intent: DesiredState,
) -> Result<Box<Client>> {
    let mut client = Client::join_with_video(
        &Placement,
        AgentConfig {
            endpoint: format!("https://{address}"),
            token: token.into(),
            retry: Default::default(),
            log_level: Default::default(),
        },
        "stage",
        local,
        JoinCheck::Ordinary,
        pulsebeam_proto::state::CodecFormat::stock(mime).context("unsupported stock format")?,
    )
    .await?;
    client.video_forwarding = forwarding;
    client.command(AgentCommand::ReplaceDesired(intent))?;
    client
        .lifecycle(&Placement, JoinCheck::Ordinary, false)
        .await?;
    Ok(client)
}

pub(super) async fn next(client: &mut Client) -> Result<Event> {
    Ok(step(client).await?.0)
}

async fn step(client: &mut Client) -> Result<(Event, Option<(u64, u64)>)> {
    loop {
        match client.turn(Instant::now(), |_, _, event, update| Some((event, update)))? {
            Turn::Observed((event, update)) => {
                let applied = match &update {
                    Some(pulsebeam_agent_core::resource_control::Update::Resource(result))
                        if matches!(
                            result.outcome,
                            Some(pulsebeam_proto::state::control_result::Outcome::Live(_))
                        ) =>
                    {
                        Some((result.resource, result.revision))
                    }
                    _ => None,
                };
                if let Some(update) = update {
                    client.observe(update)?;
                    client
                        .lifecycle(&Placement, JoinCheck::Ordinary, false)
                        .await?;
                }
                return Ok((event, applied));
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

pub(super) async fn leave(client: &mut Client) -> Result<()> {
    client.leave(&Placement).await
}

pub(super) async fn drive(client: &mut Client) -> Result<()> {
    loop {
        next(client).await?;
    }
}

pub(super) async fn installed(
    client: &mut Client,
    target: &LiteResource,
) -> Result<(MediaScope, String, u32)> {
    installed_within(client, target, Duration::from_secs(2)).await
}

pub(super) async fn installed_within(
    client: &mut Client,
    target: &LiteResource,
    budget: Duration,
) -> Result<(MediaScope, String, u32)> {
    timeout(budget, async {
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

pub(super) async fn select_video(
    client: &mut Client,
    intent: &mut DesiredState,
    target: u32,
    revision: u64,
) -> Result<()> {
    let (resource, live) = client
        .bindings()?
        .live_target(&LiteResource::VideoSubscription(0))
        .context("missing video binding")?;
    let scope = live.scope;
    let [video] = intent.video.as_mut_slice() else {
        anyhow::bail!("expected a single video receiver")
    };
    video.decode_target = Some(target);
    replace(client, intent).await?;
    timeout(Duration::from_secs(2), async {
        while step(client).await?.1 != Some((resource, revision)) {}
        ensure!(
            client.bindings()?.authorizes(scope),
            "target change replaced the receiver"
        );
        anyhow::Ok(())
    })
    .await
    .context("video target did not apply")?
}

async fn voice(
    address: SocketAddr,
    token: &str,
    contention: bool,
) -> Result<(Box<Client>, DesiredState, MediaScope, String)> {
    let mut intent = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    intent.publications.push(audio("voice"));
    if contention {
        intent.topics.publishers.push(TopicPublisher {
            topic: "bulk".into(),
            mode: DataDelivery::Reliable,
        });
    }
    let mut tx = join(address, token, intent.clone()).await?;
    let target = LiteResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let (source, publication, primary) = installed(&mut tx, &target).await?;
    ensure!(primary != 0 && !publication.is_empty());
    Ok((tx, intent, source, publication))
}

fn audio(name: &str) -> PublicationIntent {
    PublicationIntent {
        slot: name.into(),
        track_id: name.into(),
        kind: MediaKind::Audio,
        active: true,
    }
}

async fn replace(client: &mut Client, intent: &mut DesiredState) -> Result<()> {
    intent.revision = intent
        .revision
        .checked_add(1)
        .context("intent revision exhausted")?;
    client.command(AgentCommand::ReplaceDesired(intent.clone()))?;
    client
        .lifecycle(&Placement, JoinCheck::Ordinary, false)
        .await
}

async fn send_message(
    client: &mut Client,
    scope: MediaScope,
    sender: &mut message::Sender,
    payload: Vec<u8>,
) -> Result<()> {
    let sampled = client.control_time(Instant::now());
    sender
        .enqueue(
            payload,
            sampled,
            sampled.saturating_add(Duration::from_secs(2)),
        )
        .map_err(|error| anyhow::anyhow!("message admission: {error:?}"))?;
    loop {
        let now = Instant::now();
        let elapsed = client.control_time(now);
        match client
            .bindings_mut()?
            .sender(scope)
            .submit_message(now.into(), elapsed, sender)
        {
            Ok(message::SendStep::Admitted { marker: true }) => return Ok(()),
            Ok(message::SendStep::Admitted { marker: false }) | Err(WriteError::WouldBlock) => (),
            other => anyhow::bail!("message submission: {other:?}"),
        }
        if let Ok(result) = timeout(Duration::from_millis(8), drive(client)).await {
            result?;
        }
    }
}

pub(super) async fn mixed_opus_exchange(
    address: SocketAddr,
    rtc_host: std::net::IpAddr,
    token: &str,
    rtc_token: &str,
    contention: bool,
) -> Result<()> {
    use pulsebeam_agent_core::{DataEvent, ffi::PublicationExecution};
    use pulsebeam_agent_native::{InputFrame, MediaStreamUpdate, OutputFrame, ReceiveMode};

    let (mut client, mut intent, voice, publication) = voice(address, token, contention).await?;
    let rtc = native(address, rtc_host, rtc_token)?;
    let subscriber = rtc
        .room("stage".into())?
        .participant("alice".into())?
        .audio("voice".into())?
        .subscribe()?;
    let bulk_receiver = if contention {
        Some(
            rtc.room("stage".into())?
                .participant("alice".into())?
                .data("bulk".into())?
                .subscribe()?,
        )
    } else {
        None
    };
    let updates = subscriber.updates()?;
    let source = rtc.create_audio_input().await?;
    let reverse = rtc.audio("return".into())?.publish(None)?;
    let _pipe = source.pipe_to(&reverse)?;
    let demand = reverse.updates()?;
    rtc.join("stage".into())?;
    timeout(Duration::from_secs(2), async {
        loop {
            let state = updates
                .next()
                .await?
                .context("WebRTC Opus subscription updates")?;
            ensure!(
                state.error.is_none() && state.execution_error.is_none(),
                "WebRTC Opus subscription: {state:?}"
            );
            if state.execution == PublicationExecution::Installed {
                ensure!(state.source_track_id.as_deref() == Some(publication.as_str()));
                return anyhow::Ok(());
            }
        }
    })
    .await
    .with_context(|| format!("WebRTC Opus did not install: {:?}", subscriber.state()))??;
    let encoded = pulsebeam_runtime::time::timeout(
        Duration::from_secs(2),
        subscriber.observe(ReceiveMode::Encoded),
    )
    .await
    .map_err(|_| anyhow::anyhow!("WebRTC Opus observer did not attach after installation"))??;
    let opus = super::native_runtime::stock_opus_fixture()
        .first()
        .context("stock Opus packet")?;

    let bulk = if let Some(receiver) = &bulk_receiver {
        let (scope, id, _) =
            installed(&mut client, &LiteResource::DataPublication("bulk".into())).await?;
        let updates = receiver.updates()?;
        timeout(Duration::from_secs(2), async {
            loop {
                let state = updates.next().await?.context("reliable subscription")?;
                ensure!(
                    state.terminal_error.is_none(),
                    "bulk subscription: {state:?}"
                );
                if state.execution == PublicationExecution::Installed {
                    ensure!(state.source_track_id.as_deref() == Some(id.as_str()));
                    return anyhow::Ok(());
                }
            }
        })
        .await
        .context("bulk subscription did not install")??;
        Some(scope)
    } else {
        None
    };
    let send = async {
        client.bindings_mut()?.sender(voice).submit(
            Instant::now().into(),
            RtpPayload {
                timestamp: opus.timestamp,
                marker: true,
                payload: opus.payload.clone().into(),
                extensions: vec![],
            },
        )?;
        if let Some(scope) = bulk {
            intent.publications.push(audio("control"));
            replace(&mut client, &mut intent).await?;
            send_message(
                &mut client,
                scope,
                &mut message::Sender::default(),
                vec![0xa5; message::MAX_BYTES],
            )
            .await?;
        }
        drive(&mut client).await
    };
    let receive = async {
        loop {
            match encoded.next().await {
                MediaStreamUpdate::Track { .. } => {}
                MediaStreamUpdate::Frame { frame } => {
                    ensure!(
                        frame.track.generation == encoded.generation()
                            && frame.track.receiver == encoded.receiver()
                    );
                    ensure!(
                        matches!(frame.frame, OutputFrame::Opus { payload, .. } if payload == opus.payload)
                    );
                    ensure!(
                        pulsebeam::sim_metrics::routing_counter("direct_match_split_owners") > 0,
                        "mixed Opus must cross shard owners"
                    );
                    return Ok(());
                }
                update => anyhow::bail!("unexpected WebRTC Opus observation: {update:?}"),
            }
        }
    };

    let receive_all = async {
        timeout(Duration::from_secs(2), receive)
            .await
            .context("WebRTC encoded receiver did not observe Lite Opus")??;
        if let Some(receiver) = bulk_receiver {
            let received = timeout(Duration::from_secs(2), receiver.next())
                .await
                .context("bulk DATA starved by control and media")??;
            ensure!(
                matches!(received, Some(DataEvent::Message {participant_id, data, ..})
                if participant_id == "alice" && data == vec![0xa5; message::MAX_BYTES]),
                "missing maximum topic message"
            );
        }
        anyhow::Ok(())
    };
    pulsebeam_runtime::select! {
        result = send => return result,
        result = receive_all => result?,
    }
    if contention {
        installed(
            &mut client,
            &LiteResource::MediaPublication(MediaSlot::LocalAudio("control".into())),
        )
        .await?;
    }
    let reverse_id = pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            let state = demand
                .next()
                .await?
                .context("WebRTC Opus publication updates")?;
            ensure!(
                state.admission.error.is_none() && state.admission.execution_error.is_none(),
                "WebRTC Opus publication: {state:?}"
            );
            if state.admission.execution == PublicationExecution::Installed {
                return state
                    .admission
                    .publication_id
                    .context("installed WebRTC Opus publication ID");
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("WebRTC Opus publication did not install"))??;
    timeout(Duration::from_secs(2), reverse.ready())
        .await
        .with_context(|| format!("WebRTC sender not ready: {:?}", reverse.state()))??;

    intent.audio.selected.push(TrackSelector {
        room: "stage".into(),
        participant_id: "bob".into(),
        track_id: "return".into(),
    });
    replace(&mut client, &mut intent).await?;
    let (sink, id, _) = installed(
        &mut client,
        &LiteResource::AudioSubscription(reverse_id.clone()),
    )
    .await?;
    ensure!(id == reverse_id);
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while !reverse.state().forwarding_requested {
            demand
                .next()
                .await?
                .context("WebRTC Opus publication demand")?;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("WebRTC Opus publisher did not observe forwarding demand"))??;
    source
        .submit(InputFrame::Opus {
            frame: opus.clone(),
        })
        .await?;

    timeout(Duration::from_secs(2), async {
        loop {
            let event = next(&mut client).await?;
            if let Some(primary) = client.bindings()?.primary(&event) {
                ensure!(primary.scope == sink && primary.packet.payload == opus.payload);
                return anyhow::Ok(());
            }
        }
    })
    .await
    .context("Lite did not observe WebRTC Opus")??;
    timeout(Duration::from_secs(2), rtc.close())
        .await
        .context("WebRTC close")??;
    client.leave(&Placement).await
}

async fn raw_tracks(
    tx: &mut Client,
    publishing: &mut DesiredState,
    rx: &mut Client,
    reading: &mut DesiredState,
) -> Result<()> {
    let generations = (tx.generation()?, rx.generation()?);
    use pulsebeam_agent_lite::{
        bindings::{ABS_CAPTURE_TIME_URI, RtpExtension},
        native_lite::OpaqueRequirements,
    };
    let tracks = [("Radar", false), ("radar", true)].map(|(label, timed)| {
        packet_client::packet_track(
            publishing,
            reading,
            TrackSelector {
                room: "stage".into(),
                participant_id: "alice".into(),
                track_id: label.into(),
            },
            OpaqueRequirements {
                refreshable: timed,
                capture_time: timed,
                ..Default::default()
            },
        )
    });
    replace(tx, publishing).await?;
    replace(rx, reading).await?;
    let mut first = None;
    for ((publisher, subscriber), byte) in tracks.into_iter().zip([0xff, 0x81]) {
        let (source, id, _) = installed(tx, &publisher).await?;
        let (sink, selected, _) = installed(rx, &subscriber).await?;
        ensure!(selected == id);
        let (_, binding) = tx
            .bindings()?
            .live_target(&publisher)
            .context("raw publication")?;
        let pt = binding.rtp.codec.payload_type;
        if let Some((other, shared)) = first.replace((source, pt)) {
            ensure!(other != source && shared == pt && tx.bindings()?.authorizes(other));
        }
        let timed = byte == 0x81;
        ensure!(binding.refreshable() == timed);
        let extensions = if timed {
            vec![RtpExtension {
                uri: ABS_CAPTURE_TIME_URI.into(),
                value: 0xe8fe6f80_00000001u64.to_be_bytes().to_vec().into(),
            }]
        } else {
            vec![]
        };
        let sender = tx.bindings_mut()?.sender(source);
        if timed {
            ensure!(sender.payload_budget(&[]).is_none());
        }
        let budget = sender
            .payload_budget(&extensions)
            .context("opaque packet budget")?;
        ensure!(budget > usize::from(pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES));
        let packet = RtpPayload {
            timestamp: 0x87654321,
            marker: false,
            payload: vec![byte; budget].into(),
            extensions,
        };
        sender.submit(Instant::now().into(), packet.clone())?;
        let receive = async {
            loop {
                let event = next(rx).await?;
                if let Some(input) = rx.bindings()?.primary(&event) {
                    ensure!(
                        input.scope == sink
                            && input.packet.payload == packet.payload
                            && !input.packet.header.marker
                            && packet
                                .extensions
                                .iter()
                                .all(|ext| input.packet.extensions.contains(ext))
                    );
                    return anyhow::Ok(());
                }
            }
        };
        pulsebeam_runtime::select! {
            result = drive(tx) => return result,
            result = timeout(Duration::from_secs(1),receive) => result.context("opaque packet did not arrive")??,
        }
        let feedback = rx.bindings_mut()?.request_refresh(sink);
        if timed {
            feedback?;
            pulsebeam_runtime::select! {
                result = drive(rx) => return result,
                result = timeout(Duration::from_secs(1),refresh(tx,source)) => result.context("opaque refresh did not arrive")??,
            }
        } else {
            ensure!(matches!(feedback, Err(WriteError::InvalidState)));
        }
    }
    ensure!(generations == (tx.generation()?, rx.generation()?));
    Ok(())
}

pub(super) async fn opus_exchange(
    address: SocketAddr,
    publisher: &str,
    viewer: &str,
) -> Result<()> {
    let (mut tx, mut publishing, source, publication) = voice(address, publisher, false).await?;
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
    let mut rx = join(address, viewer, intent.clone()).await?;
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
    raw_tracks(&mut tx, &mut publishing, &mut rx, &mut intent).await?;
    tx.leave(&Placement).await?;
    rx.leave(&Placement).await?;
    Ok(())
}
