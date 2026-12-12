use std::{
    cell::Cell,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

use agent_core::{
    AgentCommand, AgentConfig, DataDelivery, DesiredState, LiteResource, MediaKind, MediaSlot,
    PublicationIntent, TopicPublisher, TopicSubscriber, TrackSelector, VideoSubscription,
};
use lite_fixture::{Client, JoinCheck};
use pulsebeam_agent_lite::{
    bindings::{Bindings, MediaScope, Primary, RtpPayload, WriteError},
    jitter,
    media::{H264, H264Packets, PacketBudget, units},
    message, udp,
};
use pulsebeam_core::identity::{ParticipantId, RoomId};
use pulsebeam_runtime::time::Instant;
use pulsebeam_testdata::{QualityAudioSource, QualityVideoLayer, QualityVideoSource};
use thirtyfour::bidi::{BiDi, BrowsingContextId};

use super::{TestResult, evaluate_json, mint_development_token};
use crate::destination::DestinationServer;

const ROOM: &str = "lite-browser-smoke";
const BROWSER: &str = "shipped-browser";
const NATIVE: &str = "linux-lite";

pub struct LiteEndpoint {
    pub https: String,
    pub certificate: Vec<u8>,
}

pub async fn start_destination() -> TestResult<(DestinationServer, LiteEndpoint, SocketAddr)> {
    let (endpoint, listener, acceptor) = lite_endpoint()?;
    // Only the admission witness opens the process-global metrics exporter.
    let metrics = std::net::TcpListener::bind("127.0.0.1:0")?;
    metrics.set_nonblocking(true)?;
    let metrics_address = metrics.local_addr()?;
    let destination =
        DestinationServer::bind_configured("127.0.0.1:0".parse()?, move |node, address| {
            let metrics = TcpListener::from_std(metrics)?;
            let listener = TcpListener::from_std(listener)?;
            tokio::task::spawn_local(serve_placement_tls(listener, acceptor, address));
            Ok(node.with_internal_metrics_listener(metrics))
        })
        .await?;
    Ok((destination, endpoint, metrics_address))
}

pub async fn wait_for_fabric_rtp_admissions(address: SocketAddr) -> TestResult<()> {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let mut stream = TcpStream::connect(address).await?;
            stream
                .write_all(b"GET /metrics HTTP/1.0\r\nHost: localhost\r\n\r\n")
                .await?;
            let mut response = String::new();
            stream.read_to_string(&mut response).await?;
            let admitted = |prefix: &str| {
                response.lines().any(|line| {
                    line.strip_prefix(prefix)
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .is_some_and(|count| count > 0)
                })
            };
            if admitted("pulsebeam_shard_fabric_rtp_branch_admissions{profile=\"h264\"}")
                && admitted("pulsebeam_shard_fabric_rtp_branch_admissions{profile=\"opus\"}")
            {
                return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(
        |_| "no committed H.264 and Opus Fabric RTP branches in the connected browser smoke",
    )??;
    Ok(())
}

#[allow(
    clippy::disallowed_types,
    reason = "rustls owns shared immutable HTTPS configuration"
)]
fn lite_endpoint() -> TestResult<(
    LiteEndpoint,
    std::net::TcpListener,
    tokio_rustls::TlsAcceptor,
)> {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use std::sync::Arc;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
    let certificate = identity.cert.der().clone();
    let key = || PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![certificate.clone()], key())?;
    Ok((
        LiteEndpoint {
            https: format!("https://localhost:{}", listener.local_addr()?.port()),
            certificate: certificate.to_vec(),
        },
        listener,
        tokio_rustls::TlsAcceptor::from(Arc::new(tls)),
    ))
}

async fn serve_placement_tls(
    listener: TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    destination: SocketAddr,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let acceptor = acceptor.clone();
        tokio::task::spawn_local(async move {
            let _ = tokio::time::timeout(Duration::from_secs(15), async {
                let mut client = acceptor.accept(stream).await?;
                let mut upstream = TcpStream::connect(destination).await?;
                tokio::io::copy_bidirectional(&mut client, &mut upstream).await
            })
            .await;
        });
    }
}

pub async fn witness(
    bidi: &BiDi,
    context: &BrowsingContextId,
    destination: &DestinationServer,
    endpoint: &LiteEndpoint,
    expiry: u64,
    script: &str,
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
    let script = script
        .replace("__ENDPOINT__", &destination.endpoint())
        .replace("__TOKEN__", &browser_token);
    let browser_done = Cell::new(false);
    tokio::time::timeout(Duration::from_secs(18), async {
        tokio::try_join!(
            async {
                let passed: bool = evaluate_json(bidi, context, &script).await?;
                if !passed {
                    return Err("shipped browser did not decode Lite media".into());
                }
                browser_done.set(true);
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
            },
            drive(config, &endpoint.certificate, &browser_done),
        )?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await
    .map_err(|_| "browser/Lite interoperability deadline")??;
    Ok(())
}

fn intent() -> DesiredState {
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
        height: 180,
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

#[derive(Default)]
struct Received {
    voice: bool,
    camera: bool,
    bytes: bool,
    video: Option<(packet_client::Ordered, units::Depacketizer<MediaScope>)>,
    messages: Option<message::Receiver>,
}

impl Received {
    fn complete(&self) -> bool {
        self.voice && self.camera && self.bytes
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
        match live.preparation.target() {
            LiteResource::AudioSubscription(_) => self.voice |= !packet.payload.is_empty(),
            LiteResource::VideoSubscription(0) if !self.camera => {
                let (order, _) = self.video.get_or_insert_with(|| {
                    (
                        packet_client::Ordered::new(primary.scope),
                        units::Depacketizer::new(primary.scope, units::Codec::H264),
                    )
                });
                if !matches!(order.push(at, &primary), jitter::Push::Queued) {
                    return Err("browser H.264 packet refused by reorder window".into());
                }
            }
            LiteResource::DataSubscription(_) if !self.bytes => {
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
                    )
                    .map_err(|err| format!("browser topic: {err:?}"))?;
            }
            _ => (),
        }
        Ok(())
    }

    fn release(&mut self, now: std::time::Instant, elapsed: Duration) -> TestResult<()> {
        if let Some((order, decoder)) = &mut self.video {
            while let Some(released) = order.poll(now).map_err(|_| "video clock regressed")? {
                let jitter::Output::Packet {
                    input, timestamp, ..
                } = released
                else {
                    return Err("gap in browser keyframe".into());
                };
                let event = decoder
                    .push(
                        input.source,
                        units::OrderedPacket {
                            sequence: input.sequence,
                            timestamp: input.timestamp,
                            rtp_time: timestamp,
                            arrived_at: input.arrived_at,
                            marker: input.packet.header.marker,
                            payload: &input.packet.payload,
                            descriptor: None,
                        },
                    )
                    .map_err(|err| format!("browser video: {err:?}"))?;
                if let Some(units::Event::Unit(unit)) = event
                    && unit.access == units::Access::IndependentVideo
                    && !unit.data.is_empty()
                {
                    self.camera = true;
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
                            if record.bytes != [255, 0, 7] {
                                return Err("wrong browser message bytes".into());
                            }
                            self.bytes = true;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

async fn drive(
    config: AgentConfig,
    certificate: &[u8],
    browser_done: &Cell<bool>,
) -> TestResult<()> {
    let http = lite_fixture::client(certificate)?;
    let mut client = Client::join(
        &http,
        config,
        ROOM,
        Ipv4Addr::LOCALHOST.into(),
        JoinCheck::Ordinary,
    )
    .await?;
    client.command(AgentCommand::ReplaceDesired(intent()))?;
    client.lifecycle(&http, JoinCheck::Ordinary, false).await?;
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
    let audio = pulsebeam_testdata::quality_corpus_audio(QualityAudioSource::Zero);

    let voice = LiteResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let camera = LiteResource::MediaPublication(MediaSlot::LocalVideo("camera".into()));
    let topic = LiteResource::DataPublication("native-bytes".into());
    let mut got = Received::default();
    let mut messages = message::Sender::default();
    let mut video: Option<(MediaScope, H264Packets)> = None;
    let mut pending = None;
    let mut frame = 0_u32;
    let origin: std::time::Instant = client.clock_origin.into();
    let mut next_sample = Instant::now();
    while !browser_done.get() {
        let now = Instant::now();
        let elapsed = client.control_time(now);
        got.release(now.into(), elapsed)?;
        let bindings = client.bindings_mut()?;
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
                if video.is_none()
                    && let Some((_, live)) = bindings.live_target(&camera)
                {
                    let scope = live.scope;
                    // Leave room for the browser leg's additional RTP extensions and RTX.
                    let budget = bindings
                        .sender(scope)
                        .payload_budget(&[])
                        .and_then(|bytes| PacketBudget::new(bytes.min(1024)))
                        .ok_or("H.264 budget")?;
                    let packets = H264::new(budget)
                        .ok_or("H.264 budget")?
                        .packetize(0, frame.wrapping_mul(1800), keyframe.clone())
                        .map_err(|err| format!("Lite H.264: {err:?}"))?;
                    video = Some((scope, packets));
                }
                // The browser's receipt of this message also proves its three sources arrived.
                if got.complete()
                    && bindings.live_target(&topic).is_some()
                    && messages.deadline().is_none()
                {
                    messages
                        .enqueue(
                            vec![0, 255, 9],
                            elapsed,
                            elapsed.saturating_add(Duration::from_secs(2)),
                        )
                        .map_err(|err| format!("Lite topic: {err:?}"))?;
                }
            }
            frame = frame.checked_add(1).ok_or("fixture frame overflow")?;
        }
        if messages.deadline().is_some()
            && let Some((_, live)) = bindings.live_target(&topic)
        {
            match bindings
                .sender(live.scope)
                .submit_message(now.into(), elapsed, &mut messages)
            {
                Ok(message::SendStep::Admitted { marker: true }) | Err(WriteError::WouldBlock) => {}
                other => return Err(format!("Lite message submission: {other:?}").into()),
            }
        }
        if let Some((scope, packets)) = &mut video {
            while let Some(packet) = pending.take().or_else(|| {
                packets.next().map(|part| RtpPayload {
                    timestamp: part.timestamp,
                    marker: part.marker,
                    payload: part.payload.into(),
                    extensions: Vec::new(),
                })
            }) {
                if let Err(rejected) = bindings.sender(*scope).submit(now.into(), packet) {
                    if rejected.reason != WriteError::WouldBlock {
                        return Err(rejected.reason.into());
                    }
                    pending = Some(rejected.packet);
                    break;
                }
            }
            if pending.is_none() {
                video = None;
            }
        }
        let turn = client.turn(now, |bindings, at, event, update| {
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
            udp::Turn::Closed(reason) => return Err(format!("Lite RTC closed: {reason:?}").into()),
            udp::Turn::Yield => tokio::task::yield_now().await,
            udp::Turn::Idle(deadline) => {
                let wake = deadline.map_or(next_sample, |at| next_sample.min(at.into()));
                let socket = &client.carrier(client.active()?)?.socket;
                tokio::select! {
                    result = socket.readable() => result?,
                    _ = tokio::time::sleep_until(wake) => (),
                }
            }
        }
    }
    if !got.complete() {
        return Err("browser finished without the Lite round trip".into());
    }
    client.leave(&http).await?;
    Ok(())
}
