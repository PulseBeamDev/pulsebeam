use super::*;
use pulsebeam_agent_core::{
    VideoSubscription,
    ffi::{PublicationExecution, VideoObservation},
};
use pulsebeam_agent_native::media::{H264, PacketBudget, units};
use pulsebeam_rtc_simulation::WebRtcH264AccessUnit;
use webrtc_peer::{H264Frame, InputFrame, MediaStreamUpdate, OutputFrame, ReceiveMode};

pub(in crate::tests) fn video_samples(
    width: u16,
    height: u16,
) -> Result<(WebRtcH264AccessUnit, WebRtcH264AccessUnit)> {
    let mut units = {
        use pulsebeam_rtc_simulation::{
            SimulationWorld, WebRtcH264FixtureEncoding, stock_h264_fixture_for_encoding,
        };
        stock_h264_fixture_for_encoding(
            &SimulationWorld::acquire(),
            WebRtcH264FixtureEncoding {
                width,
                height,
                bitrate_kbps: 1_000,
            },
            1,
            3,
        )
        .map_err(|error| anyhow::anyhow!(error.to_string()))?
        .into_iter()
    };
    let unit = units
        .find(|unit| unit.keyframe)
        .context("stock H.264 keyframe")?;
    let delta = units
        .find(|unit| !unit.keyframe)
        .context("stock H.264 delta frame")?;
    Ok((unit, delta))
}

fn watch(participant: &str, name: &str) -> VideoSubscription {
    VideoSubscription {
        slot: 0,
        publication_id: String::new(),
        selector: Some(TrackSelector {
            room: "stage".into(),
            participant_id: participant.into(),
            track_id: name.into(),
        }),
        decode_target: None,
        height: 720,
        min_height: 0,
        min_fps: 0,
        priority: 1,
    }
}

async fn picture(
    client: &mut Client,
    reader: &mut packet_client::Encoded,
) -> Result<units::Unit<MediaScope>> {
    let units::Event::Unit(unit) = encoded(client, reader).await? else {
        anyhow::bail!("gap in local H.264 picture");
    };
    Ok(unit)
}

pub(in crate::tests) async fn encoded(
    client: &mut Client,
    reader: &mut packet_client::Encoded,
) -> Result<units::Event<MediaScope>> {
    encoded_with(client, reader, |_| Ok(())).await
}

pub(in crate::tests) async fn encoded_with(
    client: &mut Client,
    reader: &mut packet_client::Encoded,
    observe: impl FnMut(&pulsebeam_agent_native::bindings::Primary<'_>) -> Result<()>,
) -> Result<units::Event<MediaScope>> {
    read_encoded(client, reader, None, observe).await
}

async fn read_encoded(
    client: &mut Client,
    reader: &mut packet_client::Encoded,
    expired: Option<&std::ops::Range<u64>>,
    mut observe: impl FnMut(&pulsebeam_agent_native::bindings::Primary<'_>) -> Result<()>,
) -> Result<units::Event<MediaScope>> {
    loop {
        if let Some(event) = reader
            .poll(Instant::now().into_std())
            .map_err(anyhow::Error::msg)?
        {
            if let units::Event::Unit(unit) = &event {
                ensure!(client.bindings()?.authorizes(unit.source));
            }
            return Ok(event);
        }
        let event = if let Some(deadline) = reader.ordered.deadline() {
            let Ok(event) = timeout_at(deadline.into(), next(client)).await else {
                continue;
            };
            event?
        } else {
            next(client).await?
        };
        if let Some(primary) = client.bindings()?.primary(&event) {
            observe(&primary)?;
            match reader.ordered.push(Instant::now().into(), &primary) {
                jitter::Push::Queued => {}
                // RTX after the gap deadline cannot re-enter the decoder.
                jitter::Push::Rejected {
                    reason: jitter::Rejected::Late,
                    input,
                } if expired.is_some_and(|gap| gap.contains(&input.sequence)) => {}
                jitter::Push::Rejected { reason, input } => anyhow::bail!(
                    "video ordering {reason:?} at {} (timestamp {})",
                    input.sequence,
                    input.timestamp
                ),
                jitter::Push::Evicted(_) => anyhow::bail!("video ordering overflow"),
            }
        }
    }
}

async fn send_picture(
    client: &mut Client,
    scope: MediaScope,
    sample: &WebRtcH264AccessUnit,
) -> Result<()> {
    let limit = client
        .bindings_mut()?
        .sender(scope)
        .payload_budget(&[])
        .context("H.264 packet budget")?;
    // Leave room for the receiving WebRTC leg's additional extensions and RTX.
    let budget = PacketBudget::new(limit.min(1024)).context("WebRTC packet budget")?;
    let packets = H264::new(budget)
        .context("H.264 budget")?
        .packetize(0, sample.rtp_timestamp, sample.data.clone())
        .map_err(|error| anyhow::anyhow!("H.264 packetization: {error:?}"))?;
    for part in packets {
        submit(
            client,
            scope,
            RtpPayload {
                timestamp: part.timestamp,
                marker: part.marker,
                payload: part.payload.into(),
                extensions: Vec::new(),
            },
        )
        .await?;
    }
    drive(client).await
}

pub(in crate::tests) async fn refresh(client: &mut Client, scope: MediaScope) -> Result<()> {
    loop {
        let event = next(client).await?;
        if matches!(client.bindings()?.feedback(&event), Some(Feedback::Refresh(value)) if value == scope)
        {
            return Ok(());
        }
    }
}

pub(in crate::tests) async fn submit(
    client: &mut Client,
    scope: MediaScope,
    mut packet: RtpPayload,
) -> Result<bool> {
    let mut requested = false;
    while let Err(rejected) = client
        .bindings_mut()?
        .sender(scope)
        .submit(Instant::now().into(), packet)
    {
        ensure!(
            rejected.reason == WriteError::WouldBlock,
            "WebRTC RTP submission: {:?}",
            rejected.reason
        );
        packet = rejected.packet;
        let until = Instant::now() + Duration::from_millis(1);
        while let Ok(result) = timeout_at(until, refresh(client, scope)).await {
            result?;
            requested = true;
        }
    }
    Ok(requested)
}

pub(in crate::tests) async fn h264_exchange(
    address: SocketAddr,
    rtc_host: std::net::IpAddr,
    token: &str,
    rtc_token: &str,
    sibling_token: Option<&str>,
) -> Result<()> {
    let (unit, delta) = video_samples(1280, 720)?;
    let mut intent = DesiredState {
        revision: 2,
        connected: true,
        publications: vec![PublicationIntent {
            slot: "camera".into(),
            track_id: "camera".into(),
            kind: MediaKind::Video,
            active: true,
        }],
        ..Default::default()
    };
    let mut client = join(address, token, intent.clone()).await?;
    let (camera, publication, _) = installed(
        &mut client,
        &NativeResource::MediaPublication(MediaSlot::LocalVideo("camera".into())),
    )
    .await?;
    let mut sibling = if let Some(token) = sibling_token {
        let mut rx = join(
            address,
            token,
            DesiredState {
                revision: 2,
                connected: true,
                video: vec![watch("alice", "camera")],
                ..Default::default()
            },
        )
        .await?;
        let (sink, id, _) = installed(&mut rx, &NativeResource::VideoSubscription(0)).await?;
        ensure!(id == publication);
        Some((rx, packet_client::Encoded::new(sink, units::Codec::H264)))
    } else {
        None
    };
    let rtc = webrtc(address, rtc_host, rtc_token)?;
    let subscriber = rtc
        .room("stage".into())?
        .participant("alice".into())?
        .video("camera".into())?
        .subscribe(Some(VideoObservation {
            visible: true,
            height: 720,
            min_height: 0,
            min_fps: 0,
            priority: 1,
        }))?;
    let updates = subscriber.updates()?;
    let source = rtc.create_video_input(Default::default()).await?;
    let reverse = rtc.video("return".into())?.publish(Default::default())?;
    let _pipe = source.pipe_to(&reverse)?;
    let demand = reverse.updates()?;
    rtc.join("stage".into())?;
    timeout(Duration::from_secs(2), async {
        loop {
            let state = updates
                .next()
                .await?
                .context("WebRTC video subscription updates")?;
            ensure!(
                state.error.is_none() && state.execution_error.is_none(),
                "WebRTC video subscription: {state:?}"
            );
            if state.execution == PublicationExecution::Installed {
                ensure!(state.source_track_id.as_deref() == Some(publication.as_str()));
                return anyhow::Ok(());
            }
        }
    })
    .await
    .with_context(|| format!("WebRTC H.264 did not install: {:?}", subscriber.state()))??;
    let encoded = subscriber.observe(ReceiveMode::EncodedAndDecoded).await?;
    let edge = SocketAddr::new(address.ip(), 8443);
    let local = SocketAddr::new(
        address.ip(),
        client.carrier(client.active()?)?.socket.local_addr().port(),
    );
    let (mut fresh, mut fresh_delta) = video_samples(640, 360)?;
    fresh.rtp_timestamp = delta.rtp_timestamp.wrapping_add(30_000);
    fresh_delta.rtp_timestamp = fresh.rtp_timestamp.wrapping_add(3000);
    timeout(Duration::from_secs(2), refresh(&mut client, camera))
        .await
        .context("WebRTC publisher did not receive keyframe request")??;
    ensure!(
        unit.data.len() > usize::from(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES),
        "fixture must require multiple datagrams"
    );
    let (mut timestamp_offset, mut sibling_offset) = (None, None);
    use pulsebeam_runtime::net::shaper;
    ensure!(encoded.source_track_id().as_deref() == Some(publication.as_str()));
    let recovery = sibling.is_none();
    pulsebeam::sim_metrics::watch_direct(&publication, "bob");
    let route = std::rc::Rc::new(std::cell::Cell::new(None));
    let destination = route.clone();
    let send_watch = pulsebeam_udp::simulation::SendWatch::start(move |from, to, bytes| {
        if from.port() == edge.port() && to != local && paired::rtp(bytes) {
            destination.set(Some(to));
        }
    })?;
    let mut lost = unit.clone();
    lost.rtp_timestamp = delta.rtp_timestamp.wrapping_add(3000);
    let samples = [&unit, &delta, &fresh, &fresh_delta];
    let (mut repaired_bytes, mut repaired_pixels) = (false, false);
    for (index, sample) in samples
        .into_iter()
        .take(if recovery { 4 } else { 2 })
        .enumerate()
    {
        if index == 2 {
            let receiver = route.get().context("WebRTC H.264 destination")?;
            block_media(edge, receiver);
            pulsebeam_runtime::select! {
                result = send_picture(&mut client, camera, &lost) => return result,
                update = encoded.next() => anyhow::bail!("WebRTC output during loss: {update:?}"),
                () = pulsebeam_runtime::time::sleep(Duration::from_millis(250)) => (),
            }
            shaper::remove_directed_link(edge, receiver);
            ensure!(
                shaper::directed_stats(edge, receiver).dropped_loss > 1,
                "missing WebRTC H.264 downlink fault"
            );
        }
        // RTX may fill the hole after the link reopens. Validate repaired
        // output separately; only the new capture can qualify recovery.
        let repaired = |timestamp: u32| {
            index >= 2 && Some(timestamp.wrapping_sub(lost.rtp_timestamp)) == timestamp_offset
        };
        let receive = async {
            let (mut bytes, mut pixels) = (None, None);
            loop {
                match encoded.next().await {
                    MediaStreamUpdate::Track { track } => {
                        ensure!(
                            track.generation == encoded.generation()
                                && track.receiver == encoded.receiver()
                        );
                    }
                    MediaStreamUpdate::Frame { frame } => {
                        ensure!(
                            frame.track.generation == encoded.generation()
                                && frame.track.receiver == encoded.receiver()
                        );
                        match frame.frame {
                            OutputFrame::H264 {
                                keyframe,
                                payload,
                                timestamp,
                            } => {
                                if repaired(timestamp) {
                                    ensure!(!repaired_bytes && keyframe && payload == lost.data);
                                    repaired_bytes = true;
                                    continue;
                                }
                                ensure!(
                                    keyframe == sample.keyframe && payload == sample.data,
                                    "unexpected WebRTC encoded video access unit {index}"
                                );
                                ensure!(bytes.replace(timestamp).is_none());
                            }
                            OutputFrame::I420 { frame: decoded } => {
                                let stamp =
                                    frame.metadata.rtp_timestamp.context("decoded RTP time")?;
                                let size = (decoded.width, decoded.height);
                                if repaired(stamp) {
                                    ensure!(!repaired_pixels && size == (lost.width, lost.height));
                                    repaired_pixels = true;
                                    continue;
                                }
                                ensure!(
                                    size == (sample.width, sample.height),
                                    "decoded H.264 {size:?} at {stamp}, expected sample {index} at {:?}",
                                    timestamp_offset
                                        .map(|offset| sample.rtp_timestamp.wrapping_add(offset))
                                );
                                ensure!(pixels.replace(stamp).is_none());
                            }
                            _ => anyhow::bail!("unexpected WebRTC codec"),
                        }
                        if let (Some(timestamp), Some(decoded)) = (bytes, pixels) {
                            ensure!(timestamp == decoded);
                            return Ok(timestamp);
                        }
                    }
                    update => anyhow::bail!("unexpected WebRTC H.264 observation: {update:?}"),
                }
            }
        };
        let receive_sibling = async {
            if let Some((rx, reader)) = &mut sibling {
                let frame = picture(rx, reader).await?;
                ensure!(
                    frame.data == sample.data,
                    "WebRTC H.264 access unit changed"
                );
                let stamp = frame.rtp_time.context("WebRTC H.264 timestamp")?;
                let offset =
                    u32::try_from(stamp & u64::from(u32::MAX))?.wrapping_sub(sample.rtp_timestamp);
                ensure!(*sibling_offset.get_or_insert(offset) == offset);
            }
            anyhow::Ok(())
        };
        let timestamp = pulsebeam_runtime::select! {
            result = timeout(Duration::from_secs(2), async { tokio::try_join!(receive, receive_sibling) }) => {
                result.context("H.264 receivers did not observe the published unit")??.0
            },
            result = send_picture(&mut client, camera, sample) => return result,
        };
        let offset = timestamp.wrapping_sub(sample.rtp_timestamp);
        ensure!(
            *timestamp_offset.get_or_insert(offset) == offset,
            "WebRTC H.264 timestamp delta changed"
        );
    }
    drop(send_watch);
    pulsebeam::sim_metrics::finish_direct(recovery, 2);
    if let Some((mut rx, _)) = sibling {
        rx.leave(&Placement).await?;
    }

    reverse.ready().await?;
    let reverse_id = reverse
        .state()
        .admission
        .publication_id
        .context("WebRTC video publication ID")?;
    intent.video.push(watch("bob", "return"));
    replace(&mut client, &mut intent).await?;
    let (sink, id, _) = installed(&mut client, &NativeResource::VideoSubscription(0)).await?;
    ensure!(id == reverse_id);
    while !reverse.state().forwarding_requested {
        demand
            .next()
            .await?
            .context("WebRTC video publication demand")?;
    }
    source
        .submit(InputFrame::H264 {
            frame: H264Frame {
                timestamp_us: 0,
                width: unit.width.try_into()?,
                height: unit.height.try_into()?,
                keyframe: true,
                temporal_index: None,
                base_layer_sync: false,
                payload: unit.data.clone(),
            },
        })
        .await?;
    let mut reader = packet_client::Encoded::new(sink, units::Codec::H264);
    let frame = timeout(Duration::from_secs(2), picture(&mut client, &mut reader))
        .await
        .context("WebRTC did not receive WebRTC H.264")??;
    ensure!(frame.source == sink && frame.data == unit.data);
    if let Ok(result) = timeout(Duration::from_millis(600), drive(&mut client)).await {
        result?;
    }
    let feedback = source.feedback();
    client.bindings_mut()?.request_refresh(sink)?;
    let wait_feedback = async {
        // The encoded producer reports a keyframe request when libwebrtc
        // rejects a delta capture in response to the PLI.
        pulsebeam_runtime::time::sleep(Duration::from_millis(100)).await;
        source
            .submit(InputFrame::H264 {
                frame: H264Frame {
                    timestamp_us: source.capture_time_us().await?.max(1),
                    width: delta.width.try_into()?,
                    height: delta.height.try_into()?,
                    keyframe: false,
                    temporal_index: None,
                    base_layer_sync: false,
                    payload: delta.data,
                },
            })
            .await?;
        use webrtc_peer::observations::FeedbackUpdate;
        loop {
            match feedback.next().await {
                FeedbackUpdate::Feedback { feedback } if feedback.keyframe_requested => {
                    return Ok(());
                }
                FeedbackUpdate::Feedback { .. } => {}
                update => anyhow::bail!("unexpected WebRTC H.264 feedback: {update:?}"),
            }
        }
    };
    pulsebeam_runtime::select! {
        result = timeout(Duration::from_secs(2), wait_feedback) => result.context("WebRTC publisher did not receive WebRTC PLI")??,
        result = drive(&mut client) => return result,
    }
    if recovery {
        let send_key = |sample: &WebRtcH264AccessUnit, timestamp_us| -> Result<_> {
            Ok(InputFrame::H264 {
                frame: H264Frame {
                    timestamp_us,
                    width: sample.width.try_into()?,
                    height: sample.height.try_into()?,
                    keyframe: true,
                    temporal_index: None,
                    base_layer_sync: false,
                    payload: sample.data.clone(),
                },
            })
        };
        block_media(edge, local);
        source
            .submit(send_key(&unit, source.capture_time_us().await?)?)
            .await?;
        let end = Instant::now() + Duration::from_millis(250);
        while let Ok(event) = timeout_at(end, next(&mut client)).await {
            ensure!(
                client.bindings()?.primary(&event?).is_none(),
                "WebRTC H.264 output during loss"
            );
        }
        shaper::remove_directed_link(edge, local);
        ensure!(
            shaper::directed_stats(edge, local).dropped_loss > 1,
            "missing H.264 downlink fault"
        );
        let mut gap = None;
        let mut previous = frame.rtp_time.context("first H.264 timestamp")?;
        for sample in [&fresh, &unit, &fresh] {
            source
                .submit(send_key(sample, source.capture_time_us().await?)?)
                .await?;
            let picture = timeout(Duration::from_secs(1), async {
                loop {
                    match read_encoded(&mut client, &mut reader, gap.as_ref(), |_| Ok(())).await? {
                        units::Event::Discontinuity(event) => {
                            ensure!(
                                event.source == sink && matches!(event.cause, units::Cause::Gap(_))
                            );
                            ensure!(gap.replace(event.sequence).is_none());
                        }
                        units::Event::Unit(unit) => return anyhow::Ok(unit),
                    }
                }
            })
            .await
            .context("WebRTC did not recover WebRTC H.264")??;
            let timestamp = picture.rtp_time.context("recovered timestamp")?;
            ensure!(picture.source == sink && picture.data == sample.data && timestamp > previous);
            previous = timestamp;
            pulsebeam_runtime::time::sleep(Duration::from_millis(40)).await;
        }
        ensure!(gap.is_some(), "loss must break the ordered stream");
    }
    intent.video.clear();
    intent.publications.clear();
    replace(&mut client, &mut intent).await?;
    timeout(Duration::from_secs(2), async {
        while client.bindings()?.authorizes(sink) || client.bindings()?.authorizes(camera) {
            next(&mut client).await?;
        }
        anyhow::Ok(())
    })
    .await
    .context("WebRTC video bindings did not retire")??;
    ensure!(client.bindings_mut()?.request_refresh(sink) == Err(WriteError::InvalidState));
    ensure!(
        client
            .bindings_mut()?
            .sender(camera)
            .payload_budget(&[])
            .is_none()
    );
    rtc.close().await?;
    client.leave(&Placement).await
}
