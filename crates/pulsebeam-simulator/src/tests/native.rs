use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use native_fixture::{Client, JoinCheck, Signaling};
use pulsebeam_agent_core::{
    AgentCommand, AgentConfig, DataDelivery, DesiredState, HttpHeader, HttpRequest, HttpResponse,
    MediaKind, MediaSlot, NativeResource, PublicationIntent, TopicPublisher, TrackSelector,
};
use pulsebeam_agent_native::{
    bindings::{Feedback, Forwarding, MediaScope, RtpPayload, WriteError},
    jitter, message,
    pump::Event,
    udp::Turn,
};
use pulsebeam_runtime::time::{Instant, timeout, timeout_at};

pub(super) mod mobility;
pub(super) mod paired;
pub(super) use paired::audio as opus_exchange;
mod topics;
pub(super) use topics::exchange as topic_exchange;
mod video;
pub(super) use video::{encoded, encoded_with, h264_exchange, refresh, submit, video_samples};

fn webrtc(
    address: SocketAddr,
    rtc_host: std::net::IpAddr,
    rtc_token: &str,
) -> Result<std::sync::Arc<webrtc_peer::observations::Agent>> {
    use super::common::{client::create_http_client, webrtc::WebRtcHost};
    use webrtc_peer::{Agent as RuntimeAgent, AudioInput, Config, Host, VideoInput};
    let host = WebRtcHost::bind(rtc_host)?;
    let mut config = Config::new(AgentConfig {
        endpoint: format!("http://{address}"),
        token: rtc_token.into(),
        retry: Default::default(),
        log_level: Default::default(),
    });
    config.media.audio_input = AudioInput::EncodedOpus { channels: 2 };
    config.media.video_input = VideoInput::EncodedH264;
    let (runtime, actor) =
        RuntimeAgent::controlled(config, Host::new(create_http_client()), move || {
            host.runtime()
        })?;
    tokio::task::spawn_local(actor);
    Ok(webrtc_peer::observations::Agent::from_runtime(runtime))
}

struct Placement;

impl Signaling for Placement {
    async fn exchange(&self, request: &HttpRequest) -> Result<HttpResponse> {
        use pulsebeam_agent_core::HttpMethod;
        let method = match request.method {
            HttpMethod::Post => http::Method::POST,
            HttpMethod::Patch => http::Method::PATCH,
            HttpMethod::Delete => http::Method::DELETE,
        };
        let origin = request
            .uri
            .strip_prefix("https://")
            .context("Native HTTPS origin")?;
        let mut builder = http::Request::builder()
            .method(method)
            .uri(format!("http://{origin}"))
            .header("x-forwarded-proto", "https");
        for header in &request.headers {
            builder = builder.header(header.name.as_str(), header.value.as_str());
        }
        let response = super::common::client::create_http_client()
            .execute(builder.body(request.body.clone())?)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("simulated Native signaling")?;
        let (parts, body) = response.into_parts();
        Ok(HttpResponse {
            effective_uri: None,
            status: parts.status.as_u16(),
            headers: parts
                .headers
                .iter()
                .filter_map(|(name, value)| {
                    Some(HttpHeader {
                        name: name.as_str().into(),
                        value: value.to_str().ok()?.into(),
                    })
                })
                .collect(),
            body,
        })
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
    let video =
        pulsebeam_proto::state::CodecFormat::stock(mime).context("unsupported stock format")?;
    join_with_offer(
        address,
        local,
        token,
        Client::offer(video),
        forwarding,
        intent,
    )
    .await
}

pub(super) async fn join_with_offer(
    address: SocketAddr,
    local: std::net::IpAddr,
    token: &str,
    offer: pulsebeam_agent_native::native::DirectionCapabilities,
    forwarding: Forwarding,
    intent: DesiredState,
) -> Result<Box<Client>> {
    let mut client = Client::join_with_offer(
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
        offer,
        Client::SINGLE_PACKET_QUEUE,
    )
    .await?;
    client.video_forwarding = forwarding;
    client.command(AgentCommand::replace_desired(intent))?;
    client
        .lifecycle(&Placement, JoinCheck::Ordinary, false)
        .await?;
    Ok(client)
}

pub(super) async fn next(client: &mut Client) -> Result<Event> {
    Ok(step(client).await?.0)
}

pub(super) async fn step(client: &mut Client) -> Result<(Event, Option<(u64, u64)>)> {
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
            Turn::Closed(reason) => anyhow::bail!("Native closed: {reason:?}"),
            Turn::Blocked => client.carrier(client.active()?)?.socket.writable().await?,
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
    target: &NativeResource,
) -> Result<(MediaScope, String, u32)> {
    installed_within(client, target, Duration::from_secs(2)).await
}

pub(super) async fn installed_within(
    client: &mut Client,
    target: &NativeResource,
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
    .with_context(|| format!("Native binding not installed: {target:?}"))?
}

pub(super) async fn select_video(
    client: &mut Client,
    intent: &mut DesiredState,
    target: u32,
    revision: u64,
) -> Result<()> {
    let (resource, scope) = change_target(client, intent, target).await?;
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

pub(super) async fn change_target(
    client: &mut Client,
    intent: &mut DesiredState,
    target: u32,
) -> Result<(u64, MediaScope)> {
    let key = match (
        intent.video.as_mut_slice(),
        intent.opaque_subscriptions.as_mut_slice(),
    ) {
        ([video], []) => {
            video.decode_target = Some(target);
            NativeResource::VideoSubscription(video.slot)
        }
        ([], [opaque]) => {
            opaque.decode_target = Some(target);
            NativeResource::DataSubscription(opaque.source.clone())
        }
        _ => anyhow::bail!("expected one layered receiver"),
    };
    let (resource, live) = client
        .bindings()?
        .live_target(&key)
        .context("missing layered binding")?;
    let scope = live.scope;
    replace(client, intent).await?;
    Ok((resource, scope))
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
    let target = NativeResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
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

pub(super) async fn replace(client: &mut Client, intent: &mut DesiredState) -> Result<()> {
    intent.revision = intent
        .revision
        .checked_add(1)
        .context("intent revision exhausted")?;
    client.command(AgentCommand::replace_desired(intent.clone()))?;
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
    finish_message(client, scope, sender).await
}

fn start_fragmented(
    client: &mut Client,
    scope: MediaScope,
    sender: &mut message::Sender,
    payload: Vec<u8>,
) -> Result<()> {
    let now = Instant::now();
    let elapsed = client.control_time(now);
    let deadline = elapsed + Duration::from_secs(1);
    sender
        .enqueue(payload, elapsed, deadline)
        .map_err(|error| anyhow::anyhow!("fragmented message admission: {error:?}"))?;
    ensure!(matches!(
        client
            .bindings_mut()?
            .sender(scope)
            .submit_message(now.into(), elapsed, sender),
        Ok(message::SendStep::Admitted { marker: false })
    ));
    ensure!(sender.enqueue(vec![1], elapsed, deadline) == Err(message::SendRefused::Busy));
    Ok(())
}

async fn finish_message(
    client: &mut Client,
    scope: MediaScope,
    sender: &mut message::Sender,
) -> Result<()> {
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

pub(super) fn block_media(from: SocketAddr, to: SocketAddr) {
    use pulsebeam_runtime::net::shaper;
    shaper::set_directed_link(
        from,
        to,
        shaper::DirectedLink {
            capacity: shaper::Capacity::Fixed(100_000_000),
            max_backlog: Duration::from_millis(20),
            delay: Duration::ZERO,
            loss: shaper::Loss::Independent(1.0),
            reorder: shaper::Reorder::NONE,
        },
    );
}

pub(super) async fn mixed_opus_exchange(
    address: SocketAddr,
    rtc_host: std::net::IpAddr,
    token: &str,
    rtc_token: &str,
    listener: &str,
    contention: bool,
) -> Result<()> {
    use pulsebeam_agent_core::{DataEvent, ffi::PublicationExecution};
    use webrtc_peer::{InputFrame, MediaStreamUpdate, OutputFrame, ReceiveMode};

    let (mut client, mut intent, voice, publication) = voice(address, token, contention).await?;
    let rtc = webrtc(address, rtc_host, rtc_token)?;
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
    let opus = super::webrtc_runtime::stock_opus_fixture()
        .first()
        .context("stock Opus packet")?;

    let bulk = if let Some(receiver) = &bulk_receiver {
        let (scope, id, _) =
            installed(&mut client, &NativeResource::DataPublication("bulk".into())).await?;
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
        Some((scope, id))
    } else {
        None
    };
    let edge = SocketAddr::new(address.ip(), 8443);
    let route = std::rc::Rc::new(std::cell::Cell::new(None));
    let destination = route.clone();
    let watch = pulsebeam_udp::simulation::SendWatch::start(move |from, to, bytes| {
        if from.port() == edge.port() && paired::rtp(bytes) {
            destination.set(Some(to));
        }
    })?;
    pulsebeam::sim_metrics::watch_direct(&publication, "bob");
    let send = async {
        let mut sender = message::Sender::default();
        if let Some((scope, _)) = &bulk {
            start_fragmented(
                &mut client,
                *scope,
                &mut sender,
                vec![0xa5; message::MAX_BYTES],
            )?;
            intent.publications.push(audio("control"));
            replace(&mut client, &mut intent).await?;
        }
        client.bindings_mut()?.sender(voice).submit(
            Instant::now().into(),
            RtpPayload {
                timestamp: opus.timestamp,
                marker: true,
                payload: opus.payload.clone().into(),
                extensions: vec![],
            },
        )?;
        if let Some((scope, _)) = &bulk {
            finish_message(&mut client, *scope, &mut sender).await?;
            send_message(&mut client, *scope, &mut sender, vec![0xa6]).await?;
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
                    pulsebeam::sim_metrics::finish_direct(true, 1);
                    return Ok(());
                }
                update => anyhow::bail!("unexpected WebRTC Opus observation: {update:?}"),
            }
        }
    };

    let receive_all = async {
        timeout(Duration::from_secs(2), receive)
            .await
            .context("WebRTC encoded receiver did not observe Native Opus")??;
        if let Some(receiver) = bulk_receiver {
            let (_, id) = bulk.as_ref().context("missing bulk source")?;
            timeout(Duration::from_secs(2), async {
                for (expected, payload) in [(0, vec![0xa5; message::MAX_BYTES]), (1, vec![0xa6])] {
                    let event = receiver.next().await?;
                    ensure!(
                        matches!(event, Some(DataEvent::Message {
                            participant_id, track_id, publication_id, sequence, data,
                            delivery: DataDelivery::Reliable,
                        }) if participant_id == "alice" && track_id == "bulk" && publication_id == *id
                            && sequence == expected && data == payload),
                        "missing or reordered bulk record {expected}"
                    );
                }
                anyhow::Ok(())
            }).await.context("bulk DATA starved by control and media")??;
        }
        anyhow::Ok(())
    };
    pulsebeam_runtime::select! {
        result = send => return result,
        result = receive_all => result?,
    }
    drop(watch);
    if contention {
        installed(
            &mut client,
            &NativeResource::MediaPublication(MediaSlot::LocalAudio("control".into())),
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
        &NativeResource::AudioSubscription(reverse_id.clone()),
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
    .context("Native did not observe WebRTC Opus")??;
    if !contention {
        let mut listen = DesiredState {
            revision: 2,
            connected: true,
            ..Default::default()
        };
        listen.publications.push(audio("relay"));
        listen.audio.selected.push(TrackSelector {
            room: "stage".into(),
            participant_id: "alice".into(),
            track_id: "voice".into(),
        });
        let mut sibling = join(address, listener, listen).await?;
        let (forward, id, _) = installed(
            &mut sibling,
            &NativeResource::AudioSubscription(publication.clone()),
        )
        .await?;
        ensure!(id == publication);
        let (relay, relay_id, relay_ssrc) = installed(
            &mut sibling,
            &NativeResource::MediaPublication(MediaSlot::LocalAudio("relay".into())),
        )
        .await?;
        intent.audio.selected.push(TrackSelector {
            room: "stage".into(),
            participant_id: "native-listener".into(),
            track_id: "relay".into(),
        });
        replace(&mut client, &mut intent).await?;
        let (echo, id, echo_ssrc) = installed(
            &mut client,
            &NativeResource::AudioSubscription(relay_id.clone()),
        )
        .await?;
        ensure!(id == relay_id && echo != sink);
        let mut ordered = packet_client::Ordered::new(forward);
        let mut gaps = 0;
        let socket = |rx: &Client| -> Result<_> {
            Ok(SocketAddr::new(
                address.ip(),
                rx.carrier(rx.active()?)?.socket.local_addr().port(),
            ))
        };
        let paths = [
            route.get().context("WebRTC destination")?,
            socket(&sibling)?,
            socket(&client)?,
        ];
        ensure!(paths[0] != paths[1] && paths[1] != paths[2] && paths[0] != paths[2]);
        let fixture = super::webrtc_runtime::stock_opus_fixture();
        // The return track uses disjoint content so cross-talk cannot count as progress.
        let mut received: [Vec<usize>; 5] = Default::default();
        let mut progressed = [false; 3];
        let mut observe = |branch: usize, payload: &[u8], sent: usize| -> Result<()> {
            let start = if branch == 2 { 25 } else { 1 };
            let n = fixture[start..start + sent]
                .iter()
                .position(|frame| frame.payload == payload)
                .context("unexpected Opus origin or bytes")?;
            ensure!(
                received[branch].last().is_none_or(|&last| last < n),
                "duplicate or reordered Opus: {branch} {n}"
            );
            if (2..5).contains(&(n % 8)) && sent <= n / 8 * 8 + 5 {
                let fault = n / 8;
                if branch == [1, 0, 0][fault] {
                    progressed[fault] = true;
                }
            }
            received[branch].push(n);
            Ok(())
        };
        use pulsebeam_runtime::net::shaper;
        let start = Instant::now();
        for n in 0..27 {
            if n < 24 {
                let branch = n / 8;
                let path = paths[branch];
                if n % 8 == 2 {
                    block_media(edge, path);
                } else if n % 8 == 5 {
                    shaper::remove_directed_link(edge, path);
                    ensure!(
                        shaper::directed_stats(edge, path).dropped_loss >= 3,
                        "no Opus fault on {path}"
                    );
                }
                let packet = &fixture[1 + n];
                client.bindings_mut()?.sender(voice).submit(
                    Instant::now().into(),
                    RtpPayload {
                        timestamp: packet.timestamp,
                        marker: false,
                        payload: packet.payload.clone().into(),
                        extensions: vec![],
                    },
                )?;
                let mut frame = fixture[25 + n].clone();
                frame.timestamp = packet.timestamp;
                source.submit(InputFrame::Opus { frame }).await?;
            }
            let deadline = start + Duration::from_millis(20 * (n as u64 + 1));
            let sent = (n + 1).min(24);
            loop {
                pulsebeam_runtime::select! {
                    _ = pulsebeam_runtime::time::sleep_until(deadline) => break,
                    update = encoded.next() => {
                        let MediaStreamUpdate::Frame { frame } = update else { anyhow::bail!("unexpected WebRTC observation: {update:?}") };
                        ensure!(frame.track.generation == encoded.generation() && frame.track.receiver == encoded.receiver());
                        let OutputFrame::Opus { payload, .. } = frame.frame else { anyhow::bail!("unexpected codec") };
                        observe(0, &payload, sent)?;
                    }
                    event = next(&mut sibling) => {
                        let event = event?;
                        if let Some(primary) = sibling.bindings()?.primary(&event) {
                            ensure!(primary.scope == forward && primary.packet.header.ssrc != relay_ssrc);
                            observe(1, &primary.packet.payload, sent)?;
                            let at = Instant::now().into_std();
                            let timestamp = primary.packet.header.timestamp.wrapping_add(48_000);
                            packet_client::forward(sibling.bindings_mut()?.sender(relay), at, primary.packet, timestamp)?;
                            ensure!(matches!(ordered.push(at, &primary), jitter::Push::Queued));
                        }
                    }
                    event = next(&mut client) => {
                        if let Some(primary) = client.bindings()?.primary(&event?) {
                            if primary.scope == sink {
                                observe(2, &primary.packet.payload, sent)?;
                            } else {
                                ensure!(primary.scope == echo && primary.packet.header.ssrc == echo_ssrc);
                                observe(3, &primary.packet.payload, sent)?;
                            }
                        }
                    }
                }
            }
            while let Some(output) = ordered
                .poll(Instant::now().into_std())
                .map_err(|_| anyhow::anyhow!("nonmonotonic playout"))?
            {
                match output {
                    jitter::Output::Packet { input, .. } => {
                        observe(4, &input.packet.payload, sent)?;
                    }
                    jitter::Output::Gap { sequence, reason } => {
                        ensure!(reason == jitter::GapReason::Deadline);
                        gaps += sequence.end - sequence.start;
                    }
                }
            }
        }
        ensure!(
            progressed == [true; 3],
            "unaffected Opus branch stalled: {progressed:?}"
        );
        ensure!(gaps == 3);
        for (branch, output) in received.iter().enumerate() {
            let faults: &[usize] = match branch {
                0 => &[0],
                1 | 4 => &[1],
                2 => &[2],
                _ => &[1, 2],
            };
            let expected = (0..24)
                .filter(|n| !faults.contains(&(n / 8)) || !(2..5).contains(&(n % 8)))
                .collect::<Vec<_>>();
            ensure!(
                *output == expected,
                "Opus branch {branch}: {output:?}, expected {expected:?}"
            );
        }
        sibling.leave(&Placement).await?;
    }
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
    use pulsebeam_agent_native::{
        bindings::{ABS_CAPTURE_TIME_URI, RtpExtension},
        native::OpaqueRequirements,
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
            pulsebeam_agent_native::native::OpaqueClock::Khz90,
            OpaqueRequirements {
                portable_bytes: timed.then(|| std::num::NonZeroU16::new(1040).unwrap()),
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
        if timed {
            // One two-byte ACT element occupies three aligned words.
            ensure!(budget == 1040 - 12 - 4 - 12);
        } else {
            ensure!(budget > usize::from(pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES));
        }
        let packet = RtpPayload {
            timestamp: 0x87654321,
            marker: false,
            payload: vec![byte; budget].into(),
            extensions,
        };
        let over = RtpPayload {
            payload: vec![byte; budget + 1].into(),
            ..packet.clone()
        };
        let refused = sender
            .submit(Instant::now().into(), over.clone())
            .unwrap_err();
        ensure!(refused.reason == WriteError::RtpTooLarge && refused.packet == over);
        tx.bindings_mut()?
            .sender(source)
            .submit(Instant::now().into(), packet.clone())?;
        let receive = async {
            loop {
                let event = next(rx).await?;
                if let Some(input) = rx.bindings()?.primary(&event) {
                    ensure!(
                        input.scope == sink
                            && input.packet.payload == packet.payload
                            && input.packet.header.marker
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
