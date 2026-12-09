use std::{net::Ipv4Addr, num::NonZeroU64, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use pulsebeam_agent_core::{
    byte_record::MAX_BYTES,
    lite_control::{LiteControl, Update},
};
use pulsebeam_agent_lite::{ClientAttempt, ClientSession, byte_record};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::{
    native_lite::{
        ByteRecordCapability, Create, Direction, DirectionCapabilities, DirectionalCapabilities,
        ExtensionForm, PayloadFormat,
    },
    state::{self as wire, control_intent::Action, control_result::Outcome, datagram},
};
use pulsebeam_rtc::{
    ConnectionEntropy, Event, MediaScope, NetworkInput, Output, RtpConfigurationPatch, RtpWrite,
    Transmit, TransmitTarget, WriteError,
};
use pulsebeam_runtime::{
    rand::RngCore,
    time::{Instant, sleep, timeout},
};

use super::{DATA, ROOM, config};

struct Peer {
    session: Box<ClientSession>,
    socket: pulsebeam_udp::UdpSocket,
    location: String,
    token: String,
    control: LiteControl,
    generation: u64,
    clock_origin: Instant,
}

pub(super) async fn witness(endpoint: &str, certificate: &[u8]) -> Result<()> {
    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_der(certificate)?)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut tx = Peer::join(&http, endpoint, "lite-opus-source", true, None).await?;
    let mut rx = Peer::join(&http, endpoint, "lite-opus-sink", false, None).await?;
    tx.connect_control(1)?;
    rx.connect_control(1)?;
    let voice = Box::pin(attach_and_forward(&mut tx, &mut rx, false)).await?;
    let record = Box::pin(attach_and_forward(&mut tx, &mut rx, true)).await?;
    rx.catalog_contains(&voice.publication, &record.publication)
        .await?;
    let receipt = rx.query_ownership().await?;
    let mut predecessor = rx;
    let clock_origin = predecessor.clock_origin;
    let mut control = std::mem::take(&mut predecessor.control);
    control.disconnect(predecessor.generation);
    ensure!(
        control
            .catalog(ROOM)
            .is_some_and(|view| view.stale && view.completed.is_some())
    );
    let mut rx = Peer::join(
        &http,
        endpoint,
        "lite-opus-sink",
        false,
        Some(receipt.proof),
    )
    .await?;
    ensure!(
        rx.location != predecessor.location,
        "Lite successor reused its predecessor connection"
    );
    // Admission replaces the still-live predecessor; no DELETE precedes POST.
    drop(predecessor);
    rx.control = control;
    rx.clock_origin = clock_origin;
    rx.connect_control(2)?;
    ensure!(
        rx.control
            .catalog(ROOM)
            .is_some_and(|view| view.stale && view.collecting.is_none())
    );
    rx.catalog_contains(&voice.publication, &record.publication)
        .await?;
    for mut installed in [voice, record] {
        if let Some(sender) = &mut installed.sender {
            sender.retire(&mut tx.session.rtc)?;
        }
        let resource = installed.intent.resource;
        tx.control
            .retire_resource(resource, 2, tx.control_time(Instant::now()))?;
        let retired = tx.await_result(resource, 2).await?;
        ensure!(
            matches!(retired.outcome, Some(Outcome::Retired(_)))
                && retired.version > installed.version,
            "missing exact authoritative cutoff: {retired:?}"
        );
        // An out-of-date sender cannot escape the edge's retained retirement fence.
        let gone = tx
            .replay_retired(wire::LiteMediaIntent {
                intent: Some(wire::ControlIntent {
                    revision: 3,
                    ..installed.intent
                }),
                instance: Some(installed.source),
            })
            .await?;
        ensure!(
            matches!(gone.outcome, Some(Outcome::Failure(failure)) if failure.code() == wire::FailureCode::ResourceGone)
        );
    }
    rx.leave(&http, endpoint).await?;
    tx.leave(&http, endpoint).await
}

struct Installed {
    intent: wire::ControlIntent,
    source: wire::LiteRtpInstance,
    publication: String,
    version: u64,
    sender: Option<byte_record::Sender>,
}

async fn attach_and_forward(tx: &mut Peer, rx: &mut Peer, byte_record: bool) -> Result<Installed> {
    let (name, sink_name, source_ssrc, sink_ssrc) = if byte_record {
        ("bytes", "records", 44, 45)
    } else {
        ("voice", "listen", 42, 43)
    };
    let resource = tx.control.open_resource()?;
    let profile = tx.profile(Direction::ClientToEdge, byte_record)?;
    let source = instance(name, source_ssrc, byte_record);
    if !byte_record {
        tx.install(Direction::ClientToEdge, profile, &source)?;
    }
    let intent = wire::ControlIntent {
        resource,
        revision: 1,
        action: Some(Action::Publication(wire::ControlPublication {
            data_delivery: byte_record.then(|| wire::DataDelivery::Lossy.into()),
            name: name.into(),
            profile_id: profile,
            settings: Some(settings()),
            binding_id: None,
        })),
    };
    let live = tx.exchange(&intent, &source).await?;
    let Some(Outcome::Live(publication)) = live.outcome else {
        anyhow::bail!("cold Lite publication did not install: {live:?}");
    };
    ensure!(publication.binding_id == resource && publication.publication_id.starts_with("pub_"));

    let receive_profile = rx.profile(Direction::EdgeToClient, byte_record)?;
    let sink = instance(sink_name, sink_ssrc, byte_record);
    if !byte_record {
        rx.install(Direction::EdgeToClient, receive_profile, &sink)?;
    }
    let subscription = rx.control.open_resource()?;
    let subscribe = wire::ControlIntent {
        resource: subscription,
        revision: 1,
        action: Some(Action::Subscription(wire::ControlSubscription {
            room: ROOM.into(),
            publication_id: publication.publication_id.clone(),
            profile_id: receive_profile,
            settings: Some(wire::ResourceSettings {
                receive: (!byte_record).then_some(wire::resource_settings::Receive::Audio(
                    wire::AudioReceiveOptions {},
                )),
                ..settings()
            }),
            binding_id: None,
        })),
    };
    let subscribed = rx.exchange(&subscribe, &sink).await?;
    ensure!(
        matches!(&subscribed.outcome, Some(Outcome::Live(target)) if target.binding_id == subscription && target.publication_id == publication.publication_id),
        "cold Lite subscription did not install: {subscribed:?}"
    );
    let sender = if byte_record {
        Some(verify_byte_record(tx, rx, profile, &source, receive_profile, &sink).await?)
    } else {
        verify_opus(tx, rx, &source, &sink)
            .await
            .context("cold Lite voice did not reach the exact receiver binding")?;
        None
    };
    Ok(Installed {
        intent,
        source,
        publication: publication.publication_id,
        version: live.version,
        sender,
    })
}

fn instance(mid: &str, primary: u32, repair: bool) -> wire::LiteRtpInstance {
    wire::LiteRtpInstance {
        mid: mid.into(),
        primary,
        repair: repair.then_some(primary + 100),
        cname: "witness".into(),
    }
}

fn settings() -> wire::ResourceSettings {
    wire::ResourceSettings {
        enabled: Some(true),
        receive: None,
    }
}

impl Peer {
    async fn join(
        http: &reqwest::Client,
        endpoint: &str,
        name: &str,
        replay: bool,
        successor_receipt: Option<Vec<u8>>,
    ) -> Result<Self> {
        let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
            (Ipv4Addr::LOCALHOST, 0).into(),
        ))
        .await?
        .activate()?;
        let mut seed = [0; 32];
        pulsebeam_runtime::rand::os_rng().fill_bytes(&mut seed);
        let (attempt, association) = ClientAttempt::prepare(
            vec![socket.local_addr()],
            Default::default(),
            ConnectionEntropy::new(seed),
        )?;
        let mut rtp = crate::control::rtp::capabilities();
        rtp.codecs.retain(|codec| {
            codec
                .format
                .as_ref()
                .is_some_and(|f| f.mime_type == "audio/opus")
        });
        for codec in &mut rtp.codecs {
            codec.feedback = vec!["ack ccfb".into()];
        }
        rtp.header_extensions
            .retain(|uri| uri == pulsebeam_rtc::MID_EXTENSION);
        let directional = DirectionCapabilities {
            rtp,
            extension_forms: vec![ExtensionForm::OneByte],
            byte_record: Some(ByteRecordCapability {
                clock_rate: wire::validation::BYTE_RECORD_CLOCK_RATE,
                rtx_supported: true,
                feedback: vec!["ack ccfb".into(), "nack".into()],
            }),
        };
        let create = Create {
            room: ROOM.into(),
            association,
            capabilities: DirectionalCapabilities {
                client_to_edge: directional.clone(),
                edge_to_client: directional,
            },
            successor_receipt,
        };
        let token = config(endpoint, name)?.session.token;
        let body = serde_json::to_vec(&create)?;
        let key = uuid::Uuid::new_v4().to_string();
        let post = || {
            http.post(format!("{endpoint}/api/v1/native/lite"))
                .bearer_auth(&token)
                .header("Idempotency-Key", &key)
                .header("Content-Type", "application/json")
                .body(body.clone())
        };
        let first = post().send().await?;
        ensure!(
            first.status() == reqwest::StatusCode::CREATED,
            "Lite admission: {} {}",
            first.status(),
            first.text().await?
        );
        let location = first.headers()["Location"].to_str()?.to_owned();
        let image = first.bytes().await?;
        if replay {
            let replay = post().send().await?;
            ensure!(
                replay.status() == reqwest::StatusCode::CREATED
                    && replay.headers()["Location"] == location
            );
            ensure!(
                replay.bytes().await? == image,
                "idempotent Lite replay changed the image"
            );
        }
        let answer: pulsebeam_proto::native_lite::Bootstrap = serde_json::from_slice(&image)?;
        ensure!(answer.participant_id == name && answer.room_id == ROOM);
        let session =
            Box::new(attempt.establish(answer, &create.capabilities, Instant::now().into())?);
        let mut peer = Self {
            session,
            socket,
            location,
            token,
            control: LiteControl::default(),
            generation: 0,
            clock_origin: Instant::now(),
        };
        timeout(Duration::from_secs(4), async {
            loop {
                if peer
                    .drive(Instant::now(), |_, event, _| {
                        matches!(event, Event::Connected).then_some(())
                    })?
                    .is_some()
                {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .context("Lite secure path did not connect")??;
        Ok(peer)
    }

    fn connect_control(&mut self, generation: u64) -> Result<()> {
        // This witness uses one verified project, room, and subject per peer.
        self.control.connect(
            generation,
            datagram::MAX_CONTROL_BYTES,
            NonZeroU64::new(1),
            self.control_time(Instant::now()),
        )?;
        self.generation = generation;
        Ok(())
    }

    fn control_time(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.clock_origin)
    }

    async fn leave(self, http: &reqwest::Client, endpoint: &str) -> Result<()> {
        let response = http
            .delete(format!("{endpoint}{}", self.location))
            .bearer_auth(self.token)
            .send()
            .await?;
        ensure!(response.status() == reqwest::StatusCode::NO_CONTENT);
        Ok(())
    }

    fn profile(&self, direction: Direction, byte_record: bool) -> Result<u32> {
        self.session
            .profiles
            .table()
            .for_direction(direction)
            .find(|profile| {
                matches!(profile.format, PayloadFormat::ByteRecord { .. }) == byte_record
            })
            .map(|profile| profile.id)
            .context("no agreed witness profile")
    }

    fn install(
        &mut self,
        direction: Direction,
        id: u32,
        instance: &wire::LiteRtpInstance,
    ) -> Result<()> {
        let binding = self.session.profiles.binding(direction, id, instance)?;
        let mut patch = RtpConfigurationPatch::default();
        match direction {
            Direction::ClientToEdge => patch.outbound.push(binding),
            Direction::EdgeToClient => patch.inbound.push(binding),
        }
        self.session.rtc.update_rtp(patch)?;
        Ok(())
    }

    async fn exchange(
        &mut self,
        intent: &wire::ControlIntent,
        instance: &wire::LiteRtpInstance,
    ) -> Result<wire::ControlResult> {
        self.control.submit(
            self.generation,
            intent.clone(),
            Some(instance.clone()),
            self.control_time(Instant::now()),
        )?;
        self.await_result(intent.resource, intent.revision).await
    }
    async fn query_ownership(&mut self) -> Result<wire::SuccessorReceipt> {
        self.control
            .request_ownership(self.generation, self.control_time(Instant::now()))?;
        self.await_update(|update| match update {
            Update::Ownership(Some(proof)) => Some(proof.into_receipt()),
            _ => None,
        })
        .await
        .context("Lite ownership query did not return a successor proof")
    }

    async fn await_result(&mut self, resource: u64, revision: u64) -> Result<wire::ControlResult> {
        self.await_update(|update| match update {
            Update::Resource(result)
                if result.resource == resource && result.revision == revision =>
            {
                Some(result)
            }
            _ => None,
        })
        .await
        .with_context(|| format!("timed out awaiting Lite resource {resource} revision {revision}"))
    }

    async fn await_update<T>(&mut self, mut observe: impl FnMut(Update) -> Option<T>) -> Result<T> {
        timeout(Duration::from_secs(4), async {
            loop {
                if let Some(result) =
                    self.drive(Instant::now(), |_, _, update| update.and_then(&mut observe))?
                {
                    return Ok(result);
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await?
    }

    async fn replay_retired(
        &mut self,
        replay: wire::LiteMediaIntent,
    ) -> Result<wire::ControlResult> {
        let intent = replay.intent.as_ref().context("missing retired intent")?;
        let key = (intent.resource, intent.revision);
        let budget = datagram::MAX_CONTROL_BYTES;
        let bytes = datagram::encode_lite_media_intent(&replay, budget)
            .map_err(|error| anyhow!("encode retired Lite intent: {error:?}"))?;
        self.exchange_datagram(bytes, |payload| {
            let result = datagram::decode_result(payload, budget).ok()?;
            ((result.resource, result.revision) == key).then_some(result)
        })
        .await
    }

    async fn catalog_contains(&mut self, voice: &str, records: &str) -> Result<()> {
        use wire::control_catalog_record::Value;
        self.control
            .open_catalog(ROOM, self.control_time(Instant::now()))?;
        timeout(Duration::from_secs(4), async {
            loop {
                if let Some(problem) = self.drive(Instant::now(), |_, _, update| match update {
                    Some(Update::Catalog { problem, .. }) => problem,
                    _ => None,
                })? {
                    anyhow::bail!("Lite catalog did not establish coverage: {problem:?}");
                }
                if let Some(view) = self.control.catalog(ROOM)
                    .and_then(|snapshot| (!snapshot.stale).then_some(snapshot.completed).flatten())
                {
                    let mut seen_voice = false;
                    let mut seen_bytes = false;
                    for track in view.records.iter().filter_map(|record| match &record.value {
                        Some(Value::Track(track)) => Some(track),
                        _ => None,
                    }) {
                        seen_voice |= track.publication_id == voice
                            && matches!(&track.kind, Some(wire::track::Kind::Audio(_)));
                        seen_bytes |= track.publication_id == records
                            && matches!(&track.kind, Some(wire::track::Kind::Data(data)) if data.byte_record);
                    }
                    ensure!(seen_voice && seen_bytes, "complete Lite catalog did not include the live publications");
                    return Ok(());
                }
                sleep(Duration::from_millis(1)).await;
            }
        }).await.context("Lite catalog did not complete")?
    }

    async fn exchange_datagram<T>(
        &mut self,
        bytes: Vec<u8>,
        mut decode: impl FnMut(&[u8]) -> Option<T>,
    ) -> Result<T> {
        let bytes = bytes.into();
        timeout(Duration::from_secs(4), async {
            let mut retry = Instant::now();
            loop {
                let now = Instant::now();
                let ClientSession { control, rtc, .. } = &mut *self.session;
                if now >= retry
                    && control
                        .write_payload(rtc, now.into(), &bytes, usize::MAX)
                        .is_ok()
                {
                    retry = now + Duration::from_millis(25);
                }
                if let Some(result) = self.drive(now, |session, event, _| {
                    decode(session.control.receive_payload(&event)?)
                })? {
                    return Ok(result);
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await?
    }

    fn drive<T>(
        &mut self,
        now: Instant,
        mut observe: impl FnMut(&ClientSession, Event, Option<Update>) -> Option<T>,
    ) -> Result<Option<T>> {
        let control_time = self.control_time(now);
        for _ in 0..4 {
            let Some(message) = self.control.poll(control_time)? else {
                break;
            };
            ensure!(message.generation == self.generation);
            let ClientSession { control, rtc, .. } = &mut *self.session;
            match control.write_payload(rtc, now.into(), &message.payload.into(), usize::MAX) {
                Ok(()) => (),
                Err(WriteError::WouldBlock) => break,
                Err(error) => anyhow::bail!("offer Lite control: {error:?}"),
            }
        }
        match self.socket.try_recv_batch() {
            Ok(batch) => {
                for packet in batch.iter() {
                    self.session.rtc.receive(
                        now.into(),
                        now.into(),
                        NetworkInput::Udp {
                            local: packet.destination,
                            remote: packet.source,
                            ecn: None,
                            payload: packet.payload.to_vec().into(),
                        },
                    )?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error.into()),
        }
        for _ in 0..32 {
            match self.session.rtc.poll_for_handoff(now.into(), None) {
                Output::Transmit(tx) => ensure!(self.send(tx)?, "Lite UDP send failed"),
                Output::Handoff { id, transmit, .. } => {
                    let accepted = self.send(transmit)?;
                    ensure!(
                        self.session.rtc.resolve_handoff(id, accepted) && accepted,
                        "Lite UDP handoff failed"
                    );
                }
                Output::Event(event) => {
                    let update = self
                        .session
                        .control
                        .receive_payload(&event)
                        .and_then(|payload| {
                            self.control.receive(self.generation, payload, control_time)
                        });
                    if let Some(result) = observe(&self.session, event, update) {
                        return Ok(Some(result));
                    }
                }
                Output::Idle { .. } => break,
                other => anyhow::bail!("unexpected Lite RTC output {other:?}"),
            }
        }
        Ok(None)
    }

    fn send(&mut self, tx: Transmit) -> Result<bool> {
        let TransmitTarget::Udp { local, remote, ecn } = tx.target else {
            anyhow::bail!("ICE-TCP output on Lite");
        };
        Ok(self
            .socket
            .try_send_one(
                remote,
                &tx.payload,
                Some(local.ip()),
                ecn == Some(pulsebeam_rtc::EcnCodepoint::Ect0),
            )
            .accepted
            == 1)
    }
}

async fn verify_byte_record(
    tx: &mut Peer,
    rx: &mut Peer,
    send_profile: u32,
    source: &wire::LiteRtpInstance,
    receive_profile: u32,
    sink: &wire::LiteRtpInstance,
) -> Result<byte_record::Sender> {
    use byte_record::{Lifetime, ReceiveConfig, ReceiveStep, SendConfig, SendStep, TopicMode};

    let at = Instant::now();
    let lifetime = |instance: &wire::LiteRtpInstance| -> Result<Lifetime> {
        Ok(Lifetime {
            scope: MediaScope::new(
                std::num::NonZeroU128::new(instance.primary.into()).context("zero witness SSRC")?,
            ),
            clock_origin: at.into(),
        })
    };
    let mut sender = tx.session.profiles.install_byte_record_sender(
        &mut tx.session.rtc,
        send_profile,
        source,
        lifetime(source)?,
        SendConfig {
            first_sequence: 1,
            max_udp_bytes: usize::from(MAX_UDP_PAYLOAD_BYTES),
        },
    )?;
    let receive_lifetime = lifetime(sink)?;
    let mut receiver = rx.session.profiles.install_byte_record_receiver(
        &mut rx.session.rtc,
        receive_profile,
        sink,
        receive_lifetime,
        ReceiveConfig {
            mode: TopicMode::Lossy,
            reorder_delay: Duration::from_millis(60),
            reorder_distance: 64,
            buffered_packets: 64,
            buffered_bytes: 80_000,
            assembly_lifetime: Duration::from_secs(2),
        },
    )?;
    let bytes: Vec<_> = (0_u32..)
        .flat_map(u32::to_be_bytes)
        .take(MAX_BYTES)
        .collect();
    let limit = Duration::from_secs(4);
    sender.enqueue(bytes.clone(), at.into(), (at + limit).into())?;
    timeout(limit, async {
        loop {
            let now = Instant::now();
            for _ in 0..4 {
                match sender.poll_send(&mut tx.session.rtc, now.into())? {
                    SendStep::Admitted {
                        end_of_record: false,
                    } => (),
                    SendStep::Admitted {
                        end_of_record: true,
                    }
                    | SendStep::Idle
                    | SendStep::Blocked => break,
                    SendStep::Expired => anyhow::bail!("Lite sender expired the record"),
                }
            }
            tx.drive(now, |_, _, _| None::<()>)?;
            let failure = rx.drive(now, |_, event, _| {
                receiver
                    .push_event(receive_lifetime.scope, now.into(), &event)
                    .err()
            })?;
            if let Some(error) = failure {
                return Err(error.into());
            }
            loop {
                match receiver
                    .poll(now.into())
                    .map_err(|_| anyhow!("Lite receiver clock went backwards"))?
                {
                    ReceiveStep::Pending => break,
                    ReceiveStep::Packet(assembly) => {
                        ensure!(
                            !assembly.discontinuity,
                            "Lite record assembly was discontinuous"
                        );
                        if let Some(record) = assembly.record {
                            ensure!(
                                record.bytes == bytes,
                                "Lite assembled different ByteRecord bytes"
                            );
                            return Ok(sender);
                        }
                    }
                    ReceiveStep::Gap(_) | ReceiveStep::RecordExpired(_) => {
                        anyhow::bail!("Lite receive lost part of the record")
                    }
                }
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("cold Lite ByteRecord did not reach the exact receiver binding")?
}

async fn verify_opus(
    tx: &mut Peer,
    rx: &mut Peer,
    source: &wire::LiteRtpInstance,
    sink: &wire::LiteRtpInstance,
) -> Result<()> {
    let payload = bytes::Bytes::from_static(DATA);
    timeout(Duration::from_secs(4), async {
        let mut sequence = 1_u16;
        let mut next = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next {
                tx.session.rtc.write_rtp(
                    now.into(),
                    &source.mid,
                    RtpWrite {
                        sequence: u64::from(sequence),
                        timestamp: u32::from(sequence) * 960,
                        marker: sequence == 1,
                        payload: payload.clone(),
                        extensions: Vec::new(),
                    },
                )?;
                sequence = sequence.checked_add(1).context("Lite witness sequence")?;
                next = now + Duration::from_millis(20);
            }
            tx.drive(now, |_, _, _| None::<()>)?;
            if let Some(packet) = rx.drive(now, |_, event, _| match event {
                Event::Rtp { mid, packet, .. } if mid.as_ref() == sink.mid => Some(packet),
                _ => None,
            })? {
                ensure!(packet.header.ssrc == sink.primary && packet.payload == payload);
                return Ok(());
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("receiver did not observe RTP")?
}
