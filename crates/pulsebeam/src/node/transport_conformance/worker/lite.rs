use std::{
    net::Ipv4Addr,
    num::NonZeroU64,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use pulsebeam_agent_core::{
    Agent, AgentCommand, DesiredState, HttpHeader, HttpMethod, HttpRequest, HttpResponse,
    MediaKind, PublicationIntent, TopicMode, TopicPublisher, TopicSubscriber, TrackSelector,
    byte_record::MAX_BYTES,
    lite_control::{BindingChange, LiteControl, SuccessorProof, Update},
    lite_http::{AuthenticatedOwnership, CreateAttempt, Created, MAX_ANSWER_BYTES, Session},
};
use pulsebeam_agent_lite::{
    ClientAttempt,
    bindings::{AdapterConfig, Bindings},
    byte_record, udp,
};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::{
    native_lite::{
        ByteRecordCapability, Create, DirectionCapabilities, DirectionalCapabilities, ExtensionForm,
    },
    state::{self as wire, control_intent::Action, control_result::Outcome, datagram},
};
use pulsebeam_rtc::{BoundedRtp, ConnectionEntropy, Event, RtpWrite, WriteError};
use pulsebeam_runtime::{
    rand::RngCore,
    time::{Instant, sleep, timeout},
};

use super::{DATA, ROOM, config};

struct Peer {
    bindings: Bindings,
    socket: pulsebeam_udp::UdpSocket,
    admission: Session,
    agent: Agent,
    desired: DesiredState,
    participant: String,
    token: String,
    control: LiteControl,
    generation: u64,
    clock_origin: Instant,
}

pub(super) async fn witness(endpoint: &str, certificate: &[u8]) -> Result<()> {
    const SOURCE: &str = "lite-source";
    const SINK: &str = "lite-sink";
    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_der(certificate)?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    let mut tx = Peer::join(&http, endpoint, SOURCE, true, None).await?;
    let mut rx = Peer::join(&http, endpoint, SINK, false, None).await?;
    let voice_source = tx
        .install("voice", 42, AdapterConfig::Media, |desired| {
            desired.publications.push(PublicationIntent {
                slot: "voice".into(),
                kind: MediaKind::Audio,
                track_id: "voice".into(),
                active: true,
            });
        })
        .await?;
    let byte_source = tx
        .install(
            "bytes",
            44,
            AdapterConfig::ByteSender(byte_record::SendConfig {
                first_sequence: 1,
                max_udp_bytes: usize::from(MAX_UDP_PAYLOAD_BYTES),
            }),
            |desired| {
                desired.topics.publishers.push(TopicPublisher {
                    topic: "bytes".into(),
                    mode: TopicMode::Lossy,
                });
            },
        )
        .await?;
    rx.catalog_contains(&voice_source.publication, &byte_source.publication)
        .await?;

    let voice_sink = rx
        .install("listen", 43, AdapterConfig::Media, |desired| {
            desired.audio.selected.push(TrackSelector {
                room: ROOM.into(),
                participant_id: SOURCE.into(),
                track_id: "voice".into(),
            });
        })
        .await?;
    let byte_sink = rx
        .install(
            "records",
            45,
            AdapterConfig::ByteReceiver(byte_record::ReceiveConfig {
                mode: TopicMode::Lossy,
                reorder_delay: Duration::from_millis(60),
                reorder_distance: 64,
                buffered_packets: 64,
                buffered_bytes: 80_000,
                assembly_lifetime: Duration::from_secs(2),
            }),
            |desired| {
                desired.topics.subscribers.push(TopicSubscriber {
                    room: ROOM.into(),
                    participant_id: SOURCE.into(),
                    topic: "bytes".into(),
                    mode: TopicMode::Lossy,
                });
            },
        )
        .await?;
    ensure!(voice_sink.publication == voice_source.publication);
    ensure!(byte_sink.publication == byte_source.publication);
    verify_opus(&mut tx, &mut rx, &voice_source, &voice_sink).await?;
    verify_byte_record(&mut tx, &mut rx, byte_source.resource, byte_sink.resource).await?;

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
        SINK,
        false,
        Some((&predecessor.admission, receipt)),
    )
    .await?;
    // Admission replaced the still-live predecessor; no DELETE preceded POST.
    predecessor.bindings.disconnect()?;
    drop(predecessor);
    rx.control = control;
    rx.clock_origin = clock_origin;
    rx.connect_control()?;
    ensure!(
        rx.control
            .catalog(ROOM)
            .is_some_and(|view| view.stale && view.collecting.is_none())
    );
    rx.catalog_contains(&voice_source.publication, &byte_source.publication)
        .await?;

    tx.restrict_publication(&http, &voice_source.instance.mid)
        .await?;
    let revoked = tx.await_result(byte_source.resource, 1).await?;
    ensure!(
        matches!(revoked.outcome, Some(Outcome::Gone(failure)) if failure.code() == wire::FailureCode::PermissionDenied)
            && revoked.version > byte_source.version,
        "grant replacement did not revoke the ByteRecord binding"
    );
    ensure!(tx.bindings.live(voice_source.resource).is_some());
    ensure!(tx.bindings.live(byte_source.resource).is_none());
    let changes = tx.change_desired(|_| ())?;
    ensure!(
        changes
            == [BindingChange::Retire {
                generation: tx.generation,
                resource: byte_source.resource
            }]
    );
    for change in changes {
        tx.bindings.apply(change)?;
    }

    for installed in [voice_source, byte_source] {
        let resource = installed.resource;
        let mode = (installed.instance.mid == "bytes").then_some(wire::DataDelivery::Lossy.into());
        let changes = tx.change_desired(|desired| {
            desired
                .publications
                .retain(|item| item.track_id != installed.instance.mid);
            desired
                .topics
                .publishers
                .retain(|item| item.topic != installed.instance.mid);
        })?;
        ensure!(
            changes
                == [BindingChange::Retire {
                    generation: tx.generation,
                    resource
                }]
        );
        tx.bindings
            .apply(changes.into_iter().next().context("missing retirement")?)?;
        ensure!(tx.bindings.live(resource).is_none());
        let retired = tx.await_result(resource, 2).await?;
        ensure!(
            matches!(retired.outcome, Some(Outcome::Retired(_)))
                && retired.version > installed.version,
            "missing exact authoritative cutoff: {retired:?}"
        );
        let gone = tx
            .replay_retired(wire::LiteMediaIntent {
                intent: Some(wire::ControlIntent {
                    resource,
                    revision: 3,
                    action: Some(Action::Publication(wire::ControlPublication {
                        name: installed.instance.mid.clone(),
                        profile_id: installed.profile,
                        settings: Some(wire::ResourceSettings {
                            enabled: Some(true),
                            receive: None,
                        }),
                        binding_id: None,
                        data_delivery: mode,
                    })),
                }),
                instance: Some(installed.instance),
            })
            .await?;
        ensure!(
            matches!(gone.outcome, Some(Outcome::Gone(failure)) if failure.code() == wire::FailureCode::ResourceGone)
        );
    }
    rx.leave(&http).await?;
    tx.leave(&http).await
}

struct Installed {
    resource: u64,
    profile: u32,
    instance: wire::LiteRtpInstance,
    publication: String,
    version: u64,
}

impl Peer {
    async fn join(
        http: &reqwest::Client,
        endpoint: &str,
        name: &str,
        replay: bool,
        successor: Option<(&Session, SuccessorProof)>,
    ) -> Result<Box<Self>> {
        #[cfg(target_os = "linux")]
        let (socket, candidates) = udp::bind_candidates(vec![
            Ipv4Addr::LOCALHOST.into(),
            std::net::Ipv6Addr::LOCALHOST.into(),
        ])
        .await?;
        #[cfg(not(target_os = "linux"))]
        let (socket, candidates) = {
            let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
                (Ipv4Addr::LOCALHOST, 0).into(),
            ))
            .await?
            .activate()?;
            let candidates = vec![socket.local_addr()];
            (socket, candidates)
        };
        let mut seed = [0; 32];
        pulsebeam_runtime::rand::os_rng().fill_bytes(&mut seed);
        let (attempt, association) =
            ClientAttempt::prepare(candidates, Default::default(), ConnectionEntropy::new(seed))?;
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
        let capabilities = DirectionalCapabilities {
            client_to_edge: directional.clone(),
            edge_to_client: directional,
        };
        let create = Create {
            room: ROOM.into(),
            association,
            capabilities: capabilities.clone(),
            successor_receipt: None,
        };
        let client = config(endpoint, name)?.session;
        let token = client.token.clone();
        let generation = if successor.is_some() { 2 } else { 1 };
        let key = uuid::Uuid::new_v4().to_string();
        let admission_attempt = match successor {
            Some((predecessor, proof)) => predecessor.successor(
                AuthenticatedOwnership {
                    connection: predecessor.connection_id(),
                    proof,
                },
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
                &token,
                &key,
                create,
            )?,
            None => CreateAttempt::new(endpoint, &token, Some(name), &key, create)?,
        };
        let request = admission_attempt.request();
        let first = execute(http, request).await?;
        let Created {
            session: admission,
            bootstrap,
        } = admission_attempt.accept(&first)?;
        if replay {
            let replay = execute(http, request).await?;
            let replayed = admission_attempt.accept(&replay)?;
            ensure!(
                replayed.session.location() == admission.location() && replay.body == first.body,
                "idempotent Lite replay changed the image"
            );
        }
        let participant = bootstrap.participant_id.clone();
        let at = Instant::now();
        let session = Box::new(attempt.establish(bootstrap, &capabilities, at.into())?);
        let bindings = Bindings::new(
            NonZeroU64::new(generation).context("zero generation")?,
            session,
        );
        let mut agent = Agent::with_request_namespace(client, uuid::Uuid::new_v4().into_bytes())?;
        agent.command(AgentCommand::Join(ROOM.into()))?;
        let mut peer = Box::new(Self {
            bindings,
            socket,
            admission,
            agent,
            desired: DesiredState {
                connected: true,
                revision: 1,
                ..Default::default()
            },
            participant,
            token,
            control: LiteControl::default(),
            generation,
            clock_origin: at,
        });
        timeout(Duration::from_secs(4), async {
            loop {
                if peer
                    .drive(Instant::now(), |_, _, event, _| {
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
        if generation == 1 {
            peer.connect_control()?;
        }
        Ok(peer)
    }

    fn connect_control(&mut self) -> Result<()> {
        // This witness uses one verified project, room, and subject per peer.
        self.control.connect(
            self.generation,
            datagram::MAX_CONTROL_BYTES,
            NonZeroU64::new(1),
            self.control_time(Instant::now()),
        )?;
        Ok(())
    }

    fn control_time(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.clock_origin)
    }

    async fn restrict_publication(&mut self, http: &reqwest::Client, keep: &str) -> Result<()> {
        use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, TrackKind};

        let grants = GrantSet::new(vec![
            Grant::new(vec![ROOM.into()], vec![Action::Join], None, None, None)?,
            Grant::new(
                vec![ROOM.into()],
                vec![Action::Publish],
                None,
                Some(TrackKind::Audio),
                Some(keep.into()),
            )?,
        ])?;
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .saturating_add(120);
        let token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &grants,
            &self.participant,
            expiry,
        )?
        .token;
        let reply = execute(http, &self.admission.patch(&token, NonZeroU64::MIN)?).await?;
        ensure!(reply.status == 204 && reply.body.is_empty());
        let mut etags = reply
            .headers
            .iter()
            .filter(|header| header.name.eq_ignore_ascii_case("etag"));
        ensure!(
            etags
                .next()
                .is_some_and(|header| header.value == "\"auth-2\"")
                && etags.next().is_none()
        );
        self.token = token;
        Ok(())
    }

    async fn leave(&self, http: &reqwest::Client) -> Result<()> {
        let response = execute(http, &self.admission.delete(&self.token)?).await?;
        ensure!(response.status == reqwest::StatusCode::NO_CONTENT.as_u16());
        Ok(())
    }

    fn change_desired(
        &mut self,
        change: impl FnOnce(&mut DesiredState),
    ) -> Result<Vec<BindingChange>> {
        self.desired.revision += 1;
        change(&mut self.desired);
        self.agent
            .command(AgentCommand::ReplaceDesired(self.desired.clone()))?;
        let now = self.control_time(Instant::now());
        Ok(self.agent.reconcile_lite(
            &mut self.control,
            self.generation,
            ROOM,
            &self.participant,
            self.bindings.session().profiles.table(),
            now,
        )?)
    }

    async fn install(
        &mut self,
        mid: &str,
        primary: u32,
        config: AdapterConfig,
        change: impl FnOnce(&mut DesiredState),
    ) -> Result<Installed> {
        let mut changes = self.change_desired(change)?;
        ensure!(
            changes.len() == 1,
            "expected one cold preparation: {changes:?}"
        );
        let change = changes.pop().context("missing cold preparation")?;
        let BindingChange::Prepare(preparation) = &change else {
            anyhow::bail!("expected cold preparation: {change:?}");
        };
        let resource = preparation.resource();
        let profile = preparation.profile_id();
        let repair = self
            .bindings
            .session()
            .profiles
            .table()
            .get(profile, preparation.direction())
            .context("missing agreed profile")?
            .rtx_payload_type
            .is_some();
        self.bindings.apply(change)?;
        let at = Instant::now();
        let instance = wire::LiteRtpInstance {
            mid: mid.into(),
            primary,
            repair: repair.then_some(primary + 100),
            cname: "witness".into(),
        };
        let prepared =
            self.bindings
                .prepare(self.generation, resource, instance, at.into(), config)?;
        ensure!(self.bindings.live(resource).is_none());
        let (target, instance) = prepared.into_parts();
        self.control
            .binding_prepared(&target, instance.clone(), self.control_time(at))?;
        let result = self.await_result(resource, 1).await?;
        let live = self
            .bindings
            .live(resource)
            .with_context(|| format!("cold Lite instance did not admit: {result:?}"))?;
        ensure!(live.admission.binding_id == resource);
        Ok(Installed {
            resource,
            profile,
            instance,
            publication: live.admission.publication_id.clone(),
            version: result.version,
        })
    }

    async fn query_ownership(&mut self) -> Result<SuccessorProof> {
        self.control
            .request_ownership(self.generation, self.control_time(Instant::now()))?;
        self.await_update(|update| match update {
            Update::Ownership(Some(proof)) => Some(proof),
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
                if let Some(result) = self.drive(Instant::now(), |_, _, _, update| {
                    update.and_then(&mut observe)
                })? {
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
                if let Some(problem) = self.drive(Instant::now(), |_, _, _, update| match update {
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
                let (rtc, control) = self.bindings.transport_mut();
                if now >= retry
                    && control
                        .write_payload(rtc, now.into(), &bytes, usize::MAX)
                        .is_ok()
                {
                    retry = now + Duration::from_millis(25);
                }
                if let Some(result) = self.drive(now, |bindings, _, event, _| {
                    decode(bindings.session().control.receive_payload(&event)?)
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
        mut observe: impl FnMut(&mut Bindings, std::time::Instant, Event, Option<Update>) -> Option<T>,
    ) -> Result<Option<T>> {
        let control_time = self.control_time(now);
        for _ in 0..4 {
            let Some(message) = self.control.poll(control_time)? else {
                break;
            };
            ensure!(message.generation == self.generation);
            let (rtc, control) = self.bindings.transport_mut();
            match control.write_payload(rtc, now.into(), &message.payload.into(), usize::MAX) {
                Ok(()) => (),
                Err(WriteError::WouldBlock) => break,
                Err(error) => anyhow::bail!("offer Lite control: {error:?}"),
            }
        }
        let at = udp::receive(
            &mut self.socket,
            self.bindings.transport_mut().0,
            now.into(),
        )?;
        let control_time = self.control_time(at.into());
        for _ in 0..32 {
            match self.bindings.poll_udp(&mut self.socket, at)? {
                udp::Step::Progress => (),
                udp::Step::Event(event) => {
                    let update = self
                        .bindings
                        .session()
                        .control
                        .receive_payload(&event)
                        .and_then(|payload| {
                            self.control.receive(self.generation, payload, control_time)
                        });
                    if let Some(Update::Resource(result)) = &update {
                        self.bindings.observe_result(self.generation, result, at)?;
                    }
                    if let Some(result) = observe(&mut self.bindings, at, event, update) {
                        return Ok(Some(result));
                    }
                }
                udp::Step::Idle(_) => break,
                udp::Step::Closed(reason) => anyhow::bail!("Lite RTC closed: {reason:?}"),
            }
        }
        Ok(None)
    }
}

async fn execute(client: &reqwest::Client, request: &HttpRequest) -> Result<HttpResponse> {
    let method = match request.method {
        HttpMethod::Post => reqwest::Method::POST,
        HttpMethod::Patch => reqwest::Method::PATCH,
        HttpMethod::Delete => reqwest::Method::DELETE,
    };
    let mut builder = client.request(method, &request.uri);
    for header in &request.headers {
        builder = builder.header(&header.name, &header.value);
    }
    let mut response = builder.body(request.body.clone()).send().await?;
    let mut reply = HttpResponse {
        effective_uri: Some(response.url().to_string()),
        status: response.status().as_u16(),
        headers: response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some(HttpHeader {
                    name: name.to_string(),
                    value: value.to_str().ok()?.into(),
                })
            })
            .collect(),
        body: Vec::new(),
    };
    while let Some(chunk) = response.chunk().await? {
        ensure!(reply.body.len().saturating_add(chunk.len()) <= MAX_ANSWER_BYTES);
        reply.body.extend_from_slice(&chunk);
    }
    Ok(reply)
}

async fn verify_byte_record(tx: &mut Peer, rx: &mut Peer, source: u64, sink: u64) -> Result<()> {
    use byte_record::{ReceiveStep, SendStep};

    let at = Instant::now();
    let bytes: Vec<_> = (0_u32..)
        .flat_map(u32::to_be_bytes)
        .take(MAX_BYTES)
        .collect();
    let limit = Duration::from_secs(4);
    tx.bindings
        .enqueue_record(source, bytes.clone(), at.into(), (at + limit).into())?;
    let generation = rx.generation;
    timeout(limit, async {
        let mut next_fragment = at;
        let mut sent = 0;
        let mut received = 0;
        loop {
            let now = Instant::now();
            // Qualify delivery without filling the live best-effort Fabric lane
            // in one producer burst. The deterministic RTC test covers pressure.
            if now >= next_fragment {
                match tx.bindings.poll_record_send(source, now.into())? {
                    SendStep::Admitted { .. } => {
                        sent += 1;
                        next_fragment = now + Duration::from_millis(8);
                    }
                    SendStep::Idle | SendStep::Blocked => (),
                    SendStep::Expired => anyhow::bail!("Lite sender expired the record"),
                }
            }
            tx.drive(now, |_, _, _, _| None::<()>)?;
            let mut receiver_clock = now.into();
            if let Some(error) = rx.drive(now, |bindings, at, event, _| {
                receiver_clock = at;
                match bindings.push_record_event(generation, at, &event) {
                    Ok(resource) => {
                        received += usize::from(resource == Some(sink));
                        None
                    }
                    Err(error) => Some(error),
                }
            })? {
                return Err(error.into());
            }
            loop {
                match rx.bindings.poll_record_receive(sink, receiver_clock)? {
                    ReceiveStep::Pending => break,
                    ReceiveStep::Packet(assembly) => {
                        ensure!(!assembly.discontinuity, "Lite record assembly was discontinuous");
                        if let Some(record) = assembly.record {
                            ensure!(record.bytes == bytes, "Lite assembled different ByteRecord bytes");
                            return Ok(());
                        }
                    }
                    ReceiveStep::Gap(range) => {
                        anyhow::bail!("Lite record had a sequence gap {range:?}; admitted {sent}, received {received}")
                    }
                    ReceiveStep::RecordExpired(record) => {
                        anyhow::bail!("Lite record {record} expired; admitted {sent}, received {received}")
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
    source: &Installed,
    sink: &Installed,
) -> Result<()> {
    let payload = bytes::Bytes::from_static(DATA);
    let generation = rx.generation;
    timeout(Duration::from_secs(4), async {
        let mut sequence = 1_u16;
        let mut next = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next {
                tx.bindings.write_media(
                    source.resource,
                    now.into(),
                    RtpWrite {
                        sequence: u64::from(sequence),
                        timestamp: u32::from(sequence) * 960,
                        marker: sequence == 1,
                        payload: payload.clone(),
                        extensions: Vec::new(),
                    },
                    BoundedRtp {
                        max_wire_bytes: MAX_UDP_PAYLOAD_BYTES.into(),
                        max_primary_wire_bytes: None,
                        clock: None,
                        scope: None,
                        replace_queued: false,
                    },
                )?;
                sequence = sequence.checked_add(1).context("Lite witness sequence")?;
                next = now + Duration::from_millis(20);
            }
            tx.drive(now, |_, _, _, _| None::<()>)?;
            if let Some(packet) = rx.drive(now, |bindings, _, event, _| {
                let (resource, _) = bindings.incoming(generation, &event)?;
                match event {
                    Event::Rtp { packet, .. } if resource == sink.resource => Some(packet),
                    _ => None,
                }
            })? {
                ensure!(packet.header.ssrc == sink.instance.primary && packet.payload == payload);
                return Ok(());
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("cold Lite voice did not reach the exact receiver binding")?
}
