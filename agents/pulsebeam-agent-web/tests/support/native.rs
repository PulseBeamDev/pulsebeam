use std::{cell::Cell, collections::VecDeque, net::Ipv4Addr, time::Duration};

use agent_core::{
    AgentCommand, AgentConfig, DataDelivery, DesiredState, MediaKind, MediaSlot, NativeResource,
    PublicationIntent, TopicPublisher, TopicSubscriber, TrackSelector, VideoSubscription,
};
use native_fixture::{Client, JoinCheck};
use openh264::formats::YUVSource;
use pulsebeam_agent_native::{
    bindings::{Bindings, MediaScope, Primary, RtpPayload, WriteError},
    jitter,
    media::{H264, PacketBudget, av1, units},
    message, udp,
};
use pulsebeam_core::identity::{ParticipantId, RoomId};
use pulsebeam_runtime::time::Instant;
use pulsebeam_testdata::{QualityAudioSource, QualityVideoLayer, QualityVideoSource};
use thirtyfour::bidi::{BiDi, BrowsingContextId};

use super::{TestResult, evaluate_json, mint_development_token};
use crate::{destination::DestinationServer, placement::NativeEndpoint, support::fixture_log};

const ROOM: &str = "native-browser-smoke";
const BROWSER: &str = "shipped-browser";
const NATIVE: &str = "linux-native";

pub async fn witness(
    bidi: &BiDi,
    context: &BrowsingContextId,
    destination: &DestinationServer,
    endpoint: &NativeEndpoint,
    expiry: u64,
    protocol: &str,
) -> TestResult<()> {
    let room = RoomId::new(ROOM)?;
    let browser_token = mint_development_token(&room, &ParticipantId::new(BROWSER)?, expiry)?;
    let native_token = mint_development_token(&room, &ParticipantId::new(NATIVE)?, expiry)?;
    let config = AgentConfig {
        endpoint: endpoint.https.clone(),
        token: native_token,
        retry: Default::default(),
        log_level: Default::default(),
    };
    // Use --test_env=PULSEBEAM_NATIVE_AV1=1 for the whole-AV1 round trip
    // instead of running a codec matrix in every browser invocation.
    let av1 = std::env::var_os("PULSEBEAM_NATIVE_AV1").is_some();
    let script = include_str!("../contracts/native-agent-smoke.js")
        .replace("__PROTOCOL__", protocol)
        .replace("__NATIVE_AV1__", if av1 { "true" } else { "false" })
        .replace("__ENDPOINT__", &destination.endpoint())
        .replace("__TOKEN__", &browser_token);
    let browser_done = Cell::new(false);
    let mut exchange = None;
    let result = tokio::time::timeout(Duration::from_secs(18), async {
        tokio::try_join!(
            async {
                let media: [serde_json::Value; 4] = evaluate_json(bidi, context, &script).await?;
                fixture_log(format_args!(
                    "Native UDP ↔ WebRTC {protocol}: {}",
                    serde_json::to_string(&media)?
                ));
                browser_done.set(true);
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            },
            drive(
                config,
                &endpoint.certificate,
                &browser_done,
                &mut exchange,
                av1
            ),
        )?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await;
    if !matches!(result, Ok(Ok(())))
        && let Some(opaque) = exchange
    {
        fixture_log(format_args!(
            "Native opaque exchange at failure: {opaque:?} since_first_refresh={:?}",
            opaque.since_first_refresh()
        ));
    }
    result.map_err(|_| "browser/Native interoperability deadline")?
}

fn intent(av1: bool) -> DesiredState {
    let mut desired = DesiredState {
        connected: true,
        revision: 2,
        ..Default::default()
    };
    for (name, kind) in [("voice", MediaKind::Audio), ("camera", MediaKind::Video)] {
        desired.publications.push(PublicationIntent {
            slot: name.into(),
            kind,
            track_id: name.into(),
            active: true,
        });
    }
    let remote = |track: &str| TrackSelector {
        room: ROOM.into(),
        participant_id: BROWSER.into(),
        track_id: track.into(),
    };
    desired.audio.selected.push(remote("browser-voice"));
    desired.video.push(VideoSubscription {
        slot: 0,
        publication_id: String::new(),
        selector: Some(remote("browser-camera")),
        decode_target: None,
        height: if av1 { 0 } else { 180 },
        min_height: 0,
        min_fps: 0,
        priority: 1,
    });
    desired.topics.publishers.push(TopicPublisher {
        topic: "native-bytes".into(),
        mode: DataDelivery::Reliable,
    });
    desired.topics.subscribers.push(TopicSubscriber {
        room: ROOM.into(),
        participant_id: BROWSER.into(),
        topic: "browser-bytes".into(),
        mode: DataDelivery::Reliable,
    });
    desired
}

fn check_camera(unit: &[u8]) -> TestResult<()> {
    let mut decoder = openh264::decoder::Decoder::new()?;
    let image = decoder
        .decode(unit)?
        .ok_or("browser IDR produced no picture")?;
    if image.dimensions() != (320, 180) {
        return Err(format!("wrong browser camera dimensions: {:?}", image.dimensions()).into());
    }
    let mut rgb = vec![0; image.rgb8_len()];
    image.write_rgb8(&mut rgb);
    let pixel = rgb
        .as_chunks::<3>()
        .0
        .get(90 * 320 + 160)
        .ok_or("missing center pixel")?;
    // Either canvas color can be first when the subscription becomes live.
    if ![[0x20, 0xa0, 0xff], [0xff, 0x80, 0x20]]
        .iter()
        .any(|color| {
            pixel
                .iter()
                .zip(color)
                .all(|(actual, expected)| actual.abs_diff(*expected) < 32)
        })
    {
        return Err(format!("wrong browser camera pixel: {pixel:?}").into());
    }
    fixture_log(format_args!("Native decoded H.264 320x180 RGB={pixel:?}"));
    Ok(())
}

fn browser_tone(decoder: &mut opus::Decoder, packet: &[u8]) -> TestResult<bool> {
    let mut pcm = vec![0.0; 5760];
    let count = decoder.decode_float(packet, &mut pcm, false)?;
    let samples = pcm.get(..count).ok_or("invalid Opus sample count")?;
    let (mut re, mut im, mut power) = (0.0, 0.0, 0.0);
    for (index, sample) in samples.iter().copied().enumerate() {
        let phase = std::f32::consts::TAU * 700.0 * index as f32 / 48_000.0;
        let (sin, cos) = phase.sin_cos();
        re += sample * cos;
        im += sample * sin;
        power += sample * sample;
    }
    if power < 0.001 {
        return Ok(false);
    }
    let fraction = 2.0 * (re * re + im * im) / (power * count as f32);
    if fraction > 0.6 {
        fixture_log(format_args!(
            "Native decoded Opus 48000 Hz mono samples={count} 700Hz energy fraction={fraction:.3}"
        ));
        return Ok(true);
    }
    Ok(false)
}

fn counter_record(mask: u16) -> Vec<u8> {
    (0_u16..)
        .flat_map(|counter| (counter ^ mask).to_be_bytes())
        .take(message::MAX_BYTES)
        .collect()
}

struct Received {
    voice: bool,
    camera: Option<Vec<u8>>,
    video_codec: units::Codec,
    probe: bool,
    maximum: bool,
    opus: opus::Decoder,
    audio: Option<packet_client::Encoded>,
    video: Option<packet_client::Encoded>,
    recovery: Option<units::VideoRecovery<MediaScope>>,
    messages: Option<message::Receiver>,
}

impl Received {
    fn ready(&self) -> bool {
        self.voice && self.camera.is_some() && self.probe
    }

    fn push(
        &mut self,
        bindings: &Bindings,
        at: std::time::Instant,
        origin: std::time::Instant,
        primary: Primary<'_>,
    ) -> TestResult<()> {
        let live = bindings
            .live(primary.resource)
            .ok_or("retired browser source")?;
        let packet = primary.packet;
        let (reader, codec) = match live.preparation.target() {
            NativeResource::AudioSubscription(_) if !self.voice => {
                (&mut self.audio, units::Codec::Opus)
            }
            NativeResource::VideoSubscription(0) if self.camera.is_none() => {
                if self.video_codec == units::Codec::Av1 && live.instance.require_descriptor {
                    return Err("expected a whole AV1 receiver".into());
                }
                (&mut self.video, self.video_codec)
            }
            NativeResource::DataSubscription(_) if !self.maximum => {
                if self.messages.is_none() {
                    self.messages =
                        live.message_receiver(jitter::Limits::default(), Duration::from_secs(2));
                }
                self.messages
                    .as_mut()
                    .ok_or("missing browser topic")?
                    .push_primary(
                        at.saturating_duration_since(origin),
                        packet.arrival.saturating_duration_since(origin),
                        packet.position,
                        packet.header,
                        &packet.payload,
                        primary.descriptor().unwrap_or_default(),
                    )
                    .map_err(|err| format!("browser topic: {err:?}"))?;
                return Ok(());
            }
            _ => return Ok(()),
        };
        // This fixture requests a whole encoding. Never fall back from a
        // missing descriptor on a selective stream.
        let reader =
            reader.get_or_insert_with(|| packet_client::Encoded::whole(primary.scope, codec));
        if !matches!(reader.ordered.push(at, &primary), jitter::Push::Queued) {
            return Err(format!("browser {codec:?} packet refused by reorder window").into());
        }
        Ok(())
    }

    fn release(&mut self, now: std::time::Instant, elapsed: Duration) -> TestResult<()> {
        if let Some(audio) = &mut self.audio {
            while let Some(event) = audio.poll(now)? {
                let units::Event::Unit(unit) = event else {
                    return Err(format!("browser Opus discontinuity: {event:?}").into());
                };
                if browser_tone(&mut self.opus, &unit.data)? {
                    self.voice = true;
                    self.audio = None;
                    break;
                }
            }
        }
        if let Some(video) = &mut self.video {
            while let Some(event) = video.poll(now)? {
                let unit = match event {
                    units::Event::Unit(unit) => unit,
                    // A live join can start inside a picture. Only a complete
                    // independent unit below proves that the camera arrived.
                    units::Event::Discontinuity(gap)
                        if gap.cause == units::Cause::MissingBoundary
                            && gap.sequence.end.checked_sub(gap.sequence.start) == Some(1) =>
                    {
                        continue;
                    }
                    units::Event::Discontinuity(gap) => {
                        return Err(format!("browser video discontinuity: {gap:?}").into());
                    }
                };
                let recovery = self
                    .recovery
                    .get_or_insert_with(|| units::VideoRecovery::new(unit.source));
                let unit = match recovery.apply(units::Event::Unit(unit)) {
                    units::Recovery::Withheld(_) => continue,
                    units::Recovery::Deliver(units::Event::Unit(unit)) => unit,
                    _ => return Err("unexpected browser video source change".into()),
                };
                if unit.access == units::Access::IndependentVideo {
                    match unit.codec {
                        units::Codec::Av1 => check_av1_entry(&unit)?,
                        units::Codec::H264 => check_camera(&unit.data)?,
                        _ => return Err("unexpected browser camera codec".into()),
                    }
                    self.camera = Some(unit.data);
                    self.video = None;
                    break;
                }
            }
        }
        if let Some(receiver) = &mut self.messages {
            loop {
                match receiver
                    .poll(elapsed)
                    .map_err(|_| "topic clock regressed")?
                {
                    message::Step::Pending => break,
                    message::Step::Failed => return Err("browser topic lost continuity".into()),
                    message::Step::Progress(step) => {
                        if let Some(record) = step.record {
                            if record.bytes == [255, 0, 7] {
                                self.probe = true;
                            } else if self.probe && record.bytes == counter_record(0) {
                                self.maximum = true;
                                fixture_log(format_args!(
                                    "Native verified 65536 browser DATA bytes"
                                ));
                            } else {
                                return Err(format!(
                                    "wrong browser message ({} bytes)",
                                    record.bytes.len()
                                )
                                .into());
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn check_av1_entry(unit: &units::Unit<MediaScope>) -> TestResult<()> {
    let fragments = unit
        .last_sequence
        .checked_sub(unit.first_sequence)
        .and_then(|span| span.checked_add(1))
        .ok_or("invalid AV1 sequence range")?;
    if !matches!(
        unit.framing,
        units::Framing::Av1 {
            new_sequence: true,
            sequence_header: Some(_),
            end_of_picture: true,
            ..
        }
    ) || fragments < 2
        || !matches!(unit.dependency, units::Dependency::Absent)
    {
        return Err(format!(
            "incomplete browser AV1 entry: {:?} {:?} {}..={}",
            unit.framing, unit.dependency, unit.first_sequence, unit.last_sequence
        )
        .into());
    }
    use pulsebeam_rtc_simulation::{Environment, VideoCodecFormat, VideoDecoderFactoryHandle};
    let environment = Environment::builder().build()?;
    let factory = VideoDecoderFactoryHandle::builtin()?;
    let mut decoder = factory.create_decoder(&environment, &VideoCodecFormat::new("AV1"))?;
    let timestamp = u32::try_from(unit.rtp_time.ok_or("missing AV1 time")? & u64::from(u32::MAX))?;
    let (frame, _) = decoder.decode(&unit.data, timestamp, true)?;
    let pixels = frame.buffer.as_bytes();
    const LUMA: usize = 320 * 180;
    if decoder.release() != 0
        || (frame.width, frame.height, frame.rtp_timestamp) != (320, 180, timestamp)
        || pixels.len() != LUMA * 3 / 2
    {
        return Err("wrong Native AV1 decoded frame".into());
    }
    let (y, uv) = pixels.split_at(LUMA);
    let (u, v) = uv.split_at(LUMA / 4);
    // Centers of the blue and orange bars in native-agent-smoke.js, limited-range I420.
    let y = y.as_chunks::<320>().0.get(90).ok_or("missing Y row")?;
    let u = u.as_chunks::<160>().0.get(45).ok_or("missing U row")?;
    let v = v.as_chunks::<160>().0.get(45).ok_or("missing V row")?;
    for (x, expected) in [(40, [81, 217, 100]), (280, [149, 67, 191])] {
        let actual = [
            *y.get(x).ok_or("missing Y")?,
            *u.get(x / 2).ok_or("missing U")?,
            *v.get(x / 2).ok_or("missing V")?,
        ];
        if actual
            .iter()
            .zip(expected)
            .any(|(a, b)| a.abs_diff(b) >= 24)
        {
            return Err(format!("wrong Native AV1 bar at x={x}: YUV={actual:?}").into());
        }
    }
    fixture_log(format_args!(
        "Native decoded AV1 320x180 bars: {} bytes, {fragments} fragments",
        unit.data.len()
    ));
    Ok(())
}

fn stock_h264() -> TestResult<Vec<u8>> {
    let video =
        pulsebeam_testdata::quality_corpus_video(QualityVideoSource::Zero, QualityVideoLayer::P180);
    let stock = video
        .frame(0)
        .ok_or("missing stock H.264 keyframe")?
        .encoded;
    let mut keyframe = Vec::new();
    for nal in pulsebeam_core::h264::Packetizer::new(pulsebeam_core::h264::MAX_ACCESS_UNIT_SIZE)
        .packetize(stock)
    {
        if nal
            .payload
            .first()
            .is_some_and(|header| matches!(header & 0x1f, 5 | 7 | 8))
        {
            keyframe.extend_from_slice(&[0, 0, 0, 1]);
            keyframe.extend_from_slice(&nal.payload);
        }
    }
    Ok(keyframe)
}

async fn drive(
    config: AgentConfig,
    certificate: &[u8],
    browser_done: &Cell<bool>,
    exchange: &mut Option<native_fixture::opaque::Exchange>,
    av1: bool,
) -> TestResult<()> {
    let http = native_fixture::client(certificate)?;
    let mime = if av1 { "video/av1" } else { "video/h264" };
    let offer = Client::offer(
        pulsebeam_proto::state::CodecFormat::stock(mime).ok_or("missing video format")?,
    );
    let mut client = Client::join_with_offer(
        &http,
        config,
        ROOM,
        Ipv4Addr::LOCALHOST.into(),
        JoinCheck::Ordinary,
        offer,
        Client::SINGLE_PACKET_QUEUE,
    )
    .await?;
    let mut desired = intent(av1);
    let opaque = exchange.insert(native_fixture::opaque::Exchange::install(
        &mut desired,
        ROOM,
        BROWSER,
    ));
    client.command(AgentCommand::replace_desired(desired))?;
    client.lifecycle(&http, JoinCheck::Ordinary, false).await?;
    let stock = (!av1).then(stock_h264).transpose()?;
    // Source Zero's 697 Hz component is too close to the browser's own 700 Hz.
    let audio = pulsebeam_testdata::quality_corpus_audio(QualityAudioSource::One);

    let voice = NativeResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let camera = NativeResource::MediaPublication(MediaSlot::LocalVideo("camera".into()));
    let topic = NativeResource::DataPublication("native-bytes".into());
    let mut got = Received {
        voice: false,
        camera: None,
        video_codec: if av1 {
            units::Codec::Av1
        } else {
            units::Codec::H264
        },
        probe: false,
        maximum: false,
        opus: opus::Decoder::new(48_000, opus::Channels::Mono)?,
        audio: None,
        video: None,
        recovery: None,
        messages: None,
    };
    let mut messages = message::Sender::default();
    let mut reply_started = None;
    let mut fragments = 0_usize;
    let mut next_fragment = Duration::ZERO;
    let mut video: VecDeque<(MediaScope, RtpPayload)> = VecDeque::new();
    let mut frame = 0_u32;
    let origin: std::time::Instant = client.clock_origin.into();
    let mut next_sample = Instant::now();
    while !browser_done.get() {
        let now = Instant::now();
        let elapsed = client.control_time(now);
        got.release(now.into(), elapsed)?;
        let bindings = client.bindings_mut()?;
        // A late join can see only deltas. Ask once after an unusable picture.
        if got.camera.is_none()
            && let Some(scope) = got
                .recovery
                .as_mut()
                .and_then(units::VideoRecovery::take_refresh)
        {
            bindings.request_refresh(scope)?;
            fixture_log(format_args!("Native requested missing browser entry"));
        }
        opaque.submit(bindings, now.into())?;
        if now >= next_sample {
            next_sample = now
                .checked_add(Duration::from_millis(20))
                .ok_or("Opus clock exhausted")?;
            if let Some((_, live)) = bindings.live_target(&voice) {
                let index = usize::try_from(frame)?
                    .checked_rem(audio.len())
                    .ok_or("empty Opus corpus")?;
                let sample = audio.frame(index).ok_or("missing stock Opus packet")?;
                let packet = RtpPayload {
                    timestamp: frame.wrapping_mul(960),
                    marker: frame == 0,
                    payload: sample.opus_packet.to_vec().into(),
                    extensions: Vec::new(),
                };
                if let Err(rejected) = bindings.sender(live.scope).submit(now.into(), packet)
                    && rejected.reason != WriteError::WouldBlock
                {
                    return Err(rejected.reason.into());
                }
            }
            if frame.is_multiple_of(10) {
                if video.is_empty()
                    && let Some(keyframe) = stock.as_ref().or(got.camera.as_ref())
                    && let Some((_, live)) = bindings.live_target(&camera)
                {
                    let scope = live.scope;
                    // Leave room for the browser leg's additional RTP extensions and RTX.
                    let budget = bindings
                        .sender(scope)
                        .payload_budget(&[])
                        .and_then(|bytes| PacketBudget::new(bytes.min(1024)))
                        .ok_or("video budget")?;
                    let timestamp = frame.wrapping_mul(1800);
                    let payload = |part: pulsebeam_agent_native::media::Packet<Vec<u8>>| {
                        (
                            scope,
                            RtpPayload {
                                timestamp: part.timestamp,
                                marker: part.marker,
                                payload: part.payload.into(),
                                extensions: Vec::new(),
                            },
                        )
                    };
                    if av1 {
                        // Republish only the reassembled entry, not browser RTP or DD.
                        let packets = av1::packetize(budget, 0, timestamp, true, true, keyframe)
                            .map_err(|err| format!("Native AV1: {err:?}"))?;
                        video.extend(packets.map(payload));
                        if video.len() < 2 {
                            return Err("expected fragmented Native AV1".into());
                        }
                    } else {
                        let packets = H264::new(budget)
                            .ok_or("H.264 budget")?
                            .packetize(0, timestamp, keyframe.clone())
                            .map_err(|err| format!("Native H.264: {err:?}"))?;
                        video.extend(packets.map(payload));
                    }
                }
                // The browser's receipt of this message also proves its three sources arrived.
                if got.ready()
                    && reply_started.is_none()
                    && bindings.live_target(&topic).is_some()
                    && messages.deadline().is_none()
                {
                    let bytes = if got.maximum {
                        reply_started = Some(elapsed);
                        counter_record(u16::MAX)
                    } else {
                        vec![0, 255, 9]
                    };
                    next_fragment = elapsed;
                    messages
                        .enqueue(
                            bytes,
                            elapsed,
                            elapsed.saturating_add(Duration::from_secs(2)),
                        )
                        .map_err(|err| format!("Native topic: {err:?}"))?;
                }
            }
            frame = frame.checked_add(1).ok_or("fixture frame overflow")?;
        }
        // A delayed wake must not put a whole record ahead of live media.
        const INTERVAL: Duration = Duration::from_millis(8);
        next_fragment = next_fragment.max(elapsed.saturating_sub(INTERVAL.saturating_mul(7)));
        while messages.deadline().is_some()
            && elapsed >= next_fragment
            && let Some((_, live)) = bindings.live_target(&topic)
        {
            match bindings
                .sender(live.scope)
                .submit_message(now.into(), elapsed, &mut messages)
            {
                Ok(message::SendStep::Admitted { marker }) => {
                    if let Some(start) = reply_started {
                        fragments = fragments.saturating_add(1);
                        if marker {
                            fixture_log(format_args!(
                                "Native maximum DATA admitted {fragments} fragments in {:?}",
                                elapsed.saturating_sub(start)
                            ));
                        }
                    }
                    next_fragment = next_fragment.saturating_add(INTERVAL);
                }
                Err(WriteError::WouldBlock) => break,
                other => return Err(format!("Native message submission: {other:?}").into()),
            }
        }
        while let Some((scope, packet)) = video.pop_front() {
            if let Err(rejected) = bindings.sender(scope).submit(now.into(), packet) {
                if rejected.reason != WriteError::WouldBlock {
                    return Err(rejected.reason.into());
                }
                video.push_front((scope, rejected.packet));
                break;
            }
        }
        let turn = client.turn(now, |bindings, at, event, update| {
            match opaque.observe(bindings, &event) {
                Ok(true) => return update.map(Ok),
                Ok(false) => {}
                Err(error) => return Some(Err(error.into())),
            }
            if let Some(input) = bindings.primary(&event)
                && let Err(error) = got.push(bindings, at, origin, input)
            {
                return Some(Err(error));
            }
            update.map(Ok)
        })?;
        match turn {
            udp::Turn::Observed(update) => {
                client.observe(update?)?;
                client.lifecycle(&http, JoinCheck::Ordinary, false).await?;
            }
            udp::Turn::Closed(reason) => {
                return Err(format!("Native RTC closed: {reason:?}").into());
            }
            udp::Turn::Blocked => client.carrier(client.active()?)?.socket.writable().await?,
            udp::Turn::Yield => tokio::task::yield_now().await,
            udp::Turn::Idle(deadline) => {
                let mut wake = deadline.map_or(next_sample, |at| next_sample.min(at.into()));
                // A due but blocked fragment needs transport progress, not a busy loop.
                if messages.deadline().is_some() && next_fragment > elapsed {
                    let due = client
                        .clock_origin
                        .checked_add(next_fragment)
                        .ok_or("DATA clock exhausted")?;
                    wake = wake.min(due);
                }
                let socket = &client.carrier(client.active()?)?.socket;
                tokio::select! {
                    result = socket.readable() => result?,
                    _ = tokio::time::sleep_until(wake) => (),
                }
            }
        }
    }
    if !got.ready() || !got.maximum || !opaque.complete() {
        return Err("browser finished without the Native round trip".into());
    }
    client.leave(&http).await?;
    Ok(())
}
