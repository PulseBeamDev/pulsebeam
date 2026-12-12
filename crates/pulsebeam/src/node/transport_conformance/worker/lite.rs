use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, ensure};
use pulsebeam_agent_core::{
    Agent, AgentCommand, ConnectionState, DataDelivery, DesiredState, Effect, Generation,
    HostEvent, HttpEffect, HttpEvent, HttpHeader, HttpMethod, HttpRequest, HttpResponse,
    LiteEffect, LiteEvent, MAX_LITE_ANSWER_BYTES, MediaKind, PublicationIntent, ResourceCommand,
    ResourceResult, TimerEffect, TimerEvent, TopicPublisher, TopicSubscriber, TrackSelector,
    TrackSpec, VideoSubscription,
    message::MAX_BYTES,
    resource_control::{BindingChange, ResourceControl, Update},
};
use pulsebeam_agent_lite::{
    ClientAttempt, ConnectionEntropy,
    bindings::{Bindings, MediaScope, RtpPayload, WriteError},
    jitter, message,
    pump::{CloseReason, Event, Output},
    udp,
};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::{
    native_lite::{
        ByteRecordCapability, DirectionCapabilities, DirectionalCapabilities, ExtensionForm,
    },
    state::{self as wire, control_intent::Action, control_result::Outcome, datagram},
};
use pulsebeam_runtime::{
    rand::RngCore,
    time::{Instant, sleep, timeout},
};

use super::{DATA, Family, ROOM, config};

#[derive(Clone, Copy, Eq, PartialEq)]
enum JoinCheck {
    Ordinary,
    ReplayPost,
    RefuseFingerprint,
}

struct Peer {
    family: Family,
    agent: Agent,
    desired: DesiredState,
    control: ResourceControl,
    carriers: BTreeMap<Generation, Carrier>,
    last_physical_delete: Option<HttpRequest>,
    clock_origin: Instant,
}

type Carrier = packet_client::Leg<pulsebeam_udp::UdpSocket>;

pub(super) async fn witness(endpoint: &str, certificate: &[u8]) -> Result<()> {
    const SOURCE: &str = "lite-source";
    const SINK: &str = "lite-sink";
    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_der(certificate)?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    let mut tx = Peer::join(&http, endpoint, SOURCE, Family::V4, JoinCheck::ReplayPost).await?;
    tx.await_ownership().await?;
    let voice_source = tx
        .install("voice", true, |desired| {
            desired.publications.push(PublicationIntent {
                slot: "voice".into(),
                kind: MediaKind::Audio,
                track_id: "voice".into(),
                active: true,
            });
        })
        .await?;
    let camera = tx
        .install("camera", false, |desired| {
            desired.publications.push(PublicationIntent {
                slot: "camera".into(),
                kind: MediaKind::Video,
                track_id: "camera".into(),
                active: true,
            });
        })
        .await?;
    let byte_source = tx
        .install("bytes", false, |desired| {
            desired.topics.publishers.push(TopicPublisher {
                topic: "bytes".into(),
                mode: DataDelivery::Unreliable,
            });
        })
        .await?;
    let mut rx = Peer::join(&http, endpoint, SINK, Family::V6, JoinCheck::Ordinary).await?;
    rx.await_ownership().await?;
    ensure!(rx.control.catalog(ROOM).is_none());
    let voice_sink = rx
        .install("listen", false, |desired| {
            desired.audio.selected.push(TrackSelector {
                room: ROOM.into(),
                participant_id: SOURCE.into(),
                track_id: "voice".into(),
            });
        })
        .await?;
    rx.catalog_contains(&voice_source.publication, &byte_source.publication)
        .await?;
    let screen = rx
        .install("screen", false, |desired| {
            desired.video.push(VideoSubscription {
                slot: 0,
                publication_id: camera.publication.clone(),
                selector: None,
                decode_target: None,
                height: 180,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            });
        })
        .await?;
    let byte_sink = rx
        .install("records", false, |desired| {
            desired.topics.subscribers.push(TopicSubscriber {
                room: ROOM.into(),
                participant_id: SOURCE.into(),
                topic: "bytes".into(),
                mode: DataDelivery::Unreliable,
            });
        })
        .await?;
    ensure!(voice_sink.publication == voice_source.publication);
    ensure!(byte_sink.publication == byte_source.publication);
    verify_opus(&mut tx, &mut rx, &voice_source, &voice_sink)
        .await
        .context("qualify the installed Lite Opus route")?;
    verify_video(&mut tx, &mut rx, camera.scope, screen.scope).await?;
    for change in tx.change_desired(|desired| {
        desired
            .publications
            .retain(|item| item.track_id != camera.name);
    })? {
        tx.bindings_mut()?.apply(change)?;
    }
    let result = tx.await_result(camera.resource, 2).await?;
    ensure!(matches!(result.outcome, Some(Outcome::Retired(_))));
    verify_byte_record(&mut tx, &mut rx, byte_source.scope, &byte_sink)
        .await
        .context("qualify the installed Lite byte route")?;

    tx.verify_owned_byte_publication().await?;
    let predecessor = rx.agent.snapshot().connection_id.clone();
    let old_delete = rx
        .last_physical_delete
        .clone()
        .context("missing predecessor Location")?;
    rx.command(AgentCommand::Reconnect)?;
    rx.lifecycle(&http, JoinCheck::Ordinary, true).await?;
    ensure!(rx.agent.snapshot().connection == ConnectionState::Connected);
    ensure!(rx.agent.snapshot().connection_id != predecessor && rx.carriers.len() == 1);
    ensure!(
        rx.control
            .catalog(ROOM)
            .is_some_and(|view| view.stale && view.collecting.is_none())
    );
    let new_delete = rx
        .last_physical_delete
        .as_ref()
        .context("missing successor Location")?;
    ensure!(old_delete.uri != new_delete.uri);
    let replay_status = execute(&http, &old_delete).await?.status;
    // A completed drain can already have removed the old authorization context.
    // The successor must answer on its own protected binding in either case.
    ensure!(
        matches!(replay_status, 204 | 410),
        "unexpected predecessor DELETE status: {replay_status}"
    );
    rx.await_ownership().await?;
    rx.catalog_contains(&voice_source.publication, &byte_source.publication)
        .await?;

    // Hold the authenticated reply across PATCH, not the query's retry timer.
    let generation = tx.generation()?;
    tx.control
        .request_ownership(generation, tx.control_time(Instant::now()))?;
    let stale = tx
        .withhold(|payload| {
            datagram::decode_ownership_result(payload, datagram::MAX_CONTROL_BYTES).ok()?;
            Some(payload.to_vec())
        })
        .await?;
    tx.restrict_publication(&http, &voice_source.name).await?;
    let now = Instant::now();
    let elapsed = tx.control_time(now);
    tx.carriers
        .get_mut(&tx.active()?)
        .context("renewed carrier")?
        .bindings
        .offer_control(&mut tx.control, now.into(), elapsed)?;
    ensure!(tx.control.receive(generation, &stale, elapsed).is_none());
    let mut renewed = None;
    let mut gone = None;
    let (proof, revoked) = tx
        .await_update(|update| {
            match update {
                Update::Ownership(proof) => renewed = Some(proof),
                Update::Resource(result)
                    if result.resource == byte_source.resource && result.revision == 1 =>
                {
                    gone = Some(result);
                }
                _ => {}
            }
            if renewed.is_some() && gone.is_some() {
                Some((renewed.take()?, gone.take()?))
            } else {
                None
            }
        })
        .await?;
    let active = tx.active()?;
    let event = tx
        .carrier(active)?
        .ownership(proof)
        .context("new grant is not active")?;
    ensure!(
        matches!(&event, LiteEvent::Successor {grant_revision, ..} if grant_revision.get() == 2)
    );
    tx.event(HostEvent::Lite(event))?;
    tx.agent
        .observe_lite_resource(&tx.control, active, revoked.clone(), false);
    ensure!(
        matches!(revoked.outcome, Some(Outcome::Gone(failure)) if failure.code() == wire::FailureCode::PermissionDenied)
            && revoked.version > byte_source.version,
        "grant replacement did not revoke the ByteRecord binding"
    );
    ensure!(tx.bindings()?.live(voice_source.resource).is_some());
    ensure!(tx.bindings()?.live(byte_source.resource).is_none());
    let changes = tx.binding_changes()?;
    ensure!(
        changes
            == [BindingChange::Retire {
                generation: tx.generation()?,
                resource: byte_source.resource
            }]
    );
    for change in changes {
        tx.bindings_mut()?.apply(change)?;
    }

    // Leave a full raw packet waiting for the writer at the withdrawal barrier.
    let blocked = check_raw_admission(tx.bindings_mut()?, voice_source.scope)?;
    for installed in [voice_source, byte_source] {
        let resource = installed.resource;
        let mode = (installed.name == "bytes").then_some(wire::DataDelivery::Lossy.into());
        let changes = tx.change_desired(|desired| {
            desired
                .publications
                .retain(|item| item.track_id != installed.name);
            desired
                .topics
                .publishers
                .retain(|item| item.topic != installed.name);
        })?;
        ensure!(
            changes
                == [BindingChange::Retire {
                    generation: tx.generation()?,
                    resource
                }]
        );
        tx.bindings_mut()?
            .apply(changes.into_iter().next().context("missing retirement")?)?;
        ensure!(tx.bindings()?.live(resource).is_none());
        if mode.is_none() {
            check_refusal(
                tx.bindings_mut()?,
                installed.scope,
                &blocked,
                WriteError::InvalidState,
            )?;
        }
        let retired = tx.await_result(resource, 2).await?;
        ensure!(
            matches!(retired.outcome, Some(Outcome::Retired(_)))
                && retired.version > installed.version,
            "missing exact authoritative cutoff: {retired:?}"
        );
        let gone = tx
            .replay_retired(
                wire::ControlIntent {
                    resource,
                    revision: 3,
                    action: Some(Action::Publication(wire::ControlPublication {
                        name: installed.name.clone(),
                        profile_id: installed.profile,
                        settings: Some(wire::ResourceSettings {
                            enabled: Some(true),
                            receive: None,
                        }),
                        binding_id: None,
                        data_delivery: mode,
                    })),
                },
                installed.instance,
            )
            .await?;
        ensure!(
            matches!(gone.outcome, Some(Outcome::Gone(failure)) if failure.code() == wire::FailureCode::ResourceGone)
        );
    }
    rx.leave(&http).await?;
    tx.leave(&http).await?;
    Peer::join(
        &http,
        endpoint,
        "lite-wrong-fingerprint",
        Family::V4,
        JoinCheck::RefuseFingerprint,
    )
    .await?;
    Ok(())
}

struct Installed {
    scope: MediaScope,
    name: String,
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
        family: Family,
        check: JoinCheck,
    ) -> Result<Box<Self>> {
        let mut peer = Box::new(Self {
            family,
            agent: Agent::new_lite(config(endpoint, name)?.session)?,
            control: ResourceControl::default(),
            carriers: BTreeMap::new(),
            last_physical_delete: None,
            desired: DesiredState {
                connected: true,
                revision: 1,
                ..Default::default()
            },
            clock_origin: Instant::now(),
        });
        peer.command(AgentCommand::Join(ROOM.into()))?;
        peer.lifecycle(http, check, false).await?;
        let expected = if check == JoinCheck::RefuseFingerprint {
            ConnectionState::Disconnected
        } else {
            ConnectionState::Connected
        };
        ensure!(peer.agent.snapshot().connection == expected);
        Ok(peer)
    }

    async fn lifecycle(
        &mut self,
        http: &reqwest::Client,
        check: JoinCheck,
        replacing: bool,
    ) -> Result<()> {
        let mut prepared = None;
        let mut refused_fingerprint = false;
        while let Some(effect) = self.agent.next_effect() {
            match effect {
                Effect::Lite(LiteEffect::Prepare { generation }) => {
                    let (socket, attempt, association) =
                        Self::prepare(generation, self.family).await?;
                    let capabilities = Box::new(attempt.capabilities().clone());
                    prepared = Some((socket, attempt));
                    self.event(HostEvent::Lite(LiteEvent::Prepared {
                        generation,
                        capabilities,
                        association,
                        unix_now: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
                    }))?;
                }
                Effect::Http(HttpEffect::Request {
                    operation, request, ..
                }) => {
                    let expected = match request.method {
                        HttpMethod::Post => 201,
                        HttpMethod::Patch | HttpMethod::Delete => 204,
                    };
                    ensure!(
                        !replacing || request.method != HttpMethod::Delete,
                        "replacement deleted its predecessor over HTTPS"
                    );
                    let response = execute(http, &request).await?;
                    ensure!(
                        response.status == expected,
                        "unexpected Lite HTTP status {}",
                        response.status
                    );
                    if request.method == HttpMethod::Post {
                        let location = response
                            .headers
                            .iter()
                            .find(|header| header.name == "location")
                            .context("Lite bootstrap lacks a Location")?;
                        let uri = reqwest::Url::parse(&request.uri)?.join(&location.value)?;
                        let auth = request
                            .headers
                            .iter()
                            .find(|header| header.name.eq_ignore_ascii_case("authorization"))
                            .context("Lite bootstrap lacks Authorization")?;
                        self.last_physical_delete = Some(HttpRequest {
                            method: HttpMethod::Delete,
                            uri: uri.into(),
                            headers: vec![auth.clone()],
                            body: Vec::new(),
                        });
                    }
                    if check == JoinCheck::ReplayPost && request.method == HttpMethod::Post {
                        let repeated = execute(http, &request).await?;
                        ensure!(
                            repeated.status == response.status
                                && repeated.body == response.body
                                && repeated
                                    .headers
                                    .iter()
                                    .find(|header| header.name == "location")
                                    == response
                                        .headers
                                        .iter()
                                        .find(|header| header.name == "location"),
                            "idempotent Lite replay changed the image"
                        );
                    }
                    self.event(HostEvent::Http(HttpEvent::Response {
                        operation,
                        response,
                    }))?;
                }
                Effect::Lite(LiteEffect::ApplyBootstrap {
                    generation,
                    connection,
                    bootstrap,
                }) => {
                    let (mut socket, attempt) = prepared
                        .take()
                        .context("bootstrap without prepared Lite carrier")?;
                    let now = Instant::now();
                    let mut answer = *bootstrap;
                    if check == JoinCheck::RefuseFingerprint {
                        use pulsebeam_proto::native_lite::{AssociationRole, UdpAssociation};
                        let (ufrag, password, mut fingerprint, candidates) =
                            answer.association.into_parameters();
                        let [first, ..] = &mut fingerprint;
                        *first ^= 1;
                        answer.association = UdpAssociation::new(
                            AssociationRole::Edge,
                            ufrag,
                            password,
                            fingerprint,
                            candidates,
                        )?;
                    }
                    let mut session =
                        Box::new(attempt.establish(generation.get(), answer, now.into())?);
                    let rejected = timeout(Duration::from_secs(4), async {
                        loop {
                            let at =
                                udp::receive(&mut socket, &mut session, Instant::now().into())?;
                            match session.poll_output(at)? {
                                Output::Send(write) => udp::submit(&mut socket, write)?,
                                Output::Event(event) if event.connected() => {
                                    ensure!(
                                        check != JoinCheck::RefuseFingerprint,
                                        "wrong fingerprint established protected Lite control"
                                    );
                                    return Ok::<_, anyhow::Error>(false);
                                }
                                Output::Event(_) => (),
                                Output::Closed(CloseReason::TransportFailure)
                                    if check == JoinCheck::RefuseFingerprint =>
                                {
                                    return Ok(true);
                                }
                                Output::Closed(reason) => {
                                    anyhow::bail!("Lite RTC closed before ready: {reason:?}")
                                }
                                Output::Idle(Some(deadline)) => {
                                    let wait =
                                        deadline.saturating_duration_since(Instant::now().into());
                                    if let Ok(result) = timeout(wait, socket.readable()).await {
                                        result?;
                                    }
                                }
                                Output::Idle(None) => socket.readable().await?,
                                Output::Discarded => {
                                    anyhow::bail!("media offered before Lite readiness")
                                }
                            }
                        }
                    })
                    .await
                    .context("Lite secure path did not settle")??;
                    if rejected {
                        refused_fingerprint = true;
                        self.command(AgentCommand::Disconnect)?;
                        continue;
                    }
                    ensure!(!session.has_sctp());
                    let (carrier, ready) = Carrier::ready(socket, session, generation, connection)?;
                    ensure!(self.carriers.insert(generation, carrier).is_none());
                    self.event(HostEvent::Lite(ready))?;
                }
                Effect::Lite(LiteEffect::Authorization {
                    generation,
                    revision,
                    disclosure,
                }) => {
                    let elapsed = self.control_time(Instant::now());
                    let carrier = self
                        .carriers
                        .get_mut(&generation)
                        .context("authorization without carrier")?;
                    carrier.authorize(&mut self.control, revision, disclosure, elapsed)?;
                }
                Effect::Lite(LiteEffect::Fence { generation }) => {
                    self.carriers
                        .get_mut(&generation)
                        .context("fence without predecessor")?
                        .fence(&mut self.control)?;
                }
                Effect::Lite(LiteEffect::Close { generation }) => {
                    if let Some(mut carrier) = self.carriers.remove(&generation) {
                        carrier.fence(&mut self.control)?;
                    }
                    self.event(HostEvent::Lite(LiteEvent::Closed { generation }))?;
                }
                Effect::Lite(LiteEffect::Reconcile { generation }) => {
                    for change in self.reconcile(generation)? {
                        match change {
                            BindingChange::Prepare(_) => {
                                self.prepare_change(change)?;
                            }
                            BindingChange::Retire { .. } => self.bindings_mut()?.apply(change)?,
                        }
                    }
                }
                Effect::Timer(TimerEffect::Schedule { timer, after }) if after.is_zero() => {
                    self.event(HostEvent::Timer(TimerEvent::Fired { timer }))?;
                }
                Effect::Http(HttpEffect::Cancel { .. })
                | Effect::Timer(TimerEffect::Cancel { .. }) => (),
                other => anyhow::bail!("unexpected effect in live Lite lifecycle: {other:?}"),
            }
        }
        ensure!(check != JoinCheck::RefuseFingerprint || refused_fingerprint);
        Ok(())
    }

    async fn prepare(
        generation: Generation,
        family: Family,
    ) -> Result<(
        pulsebeam_udp::UdpSocket,
        ClientAttempt,
        pulsebeam_proto::native_lite::UdpAssociation,
    )> {
        #[cfg(target_os = "linux")]
        let (socket, candidates) = udp::bind_candidates(vec![family.address(0).ip()]).await?;
        #[cfg(not(target_os = "linux"))]
        let (socket, candidates) = {
            let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(family.address(0)))
                .await?
                .activate()?;
            let candidates = vec![socket.local_addr()];
            (socket, candidates)
        };
        let mut seed = [0; 32];
        pulsebeam_runtime::rand::os_rng().fill_bytes(&mut seed);
        let mut rtp = crate::control::rtp::capabilities();
        rtp.codecs.retain(|codec| {
            codec
                .format
                .as_ref()
                .is_some_and(|f| matches!(f.mime_type.as_str(), "audio/opus" | "video/h264"))
        });
        for codec in &mut rtp.codecs {
            codec.feedback = vec!["ack ccfb".into()];
            if codec.rtx_supported {
                codec.feedback.extend(["nack".into(), "nack pli".into()]);
            }
        }
        rtp.header_extensions.retain(|uri| {
            uri == pulsebeam_rtc::MID_EXTENSION
                || uri == pulsebeam_agent_lite::media::descriptor::WEBRTC_URI
        });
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
        let (attempt, association) = ClientAttempt::prepare(
            generation.get(),
            capabilities,
            candidates,
            pulsebeam_agent_lite::ConnectionLimits {
                // Two full primary payloads cannot be queued at once.
                max_queued_media_bytes: 2_000,
                ..Default::default()
            },
            ConnectionEntropy::new(seed),
        )?;
        Ok((socket, attempt, association))
    }

    fn command(&mut self, command: AgentCommand) -> Result<()> {
        Ok(self
            .agent
            .command_at(command, self.control_time(Instant::now()))?)
    }

    fn event(&mut self, event: HostEvent) -> Result<()> {
        Ok(self
            .agent
            .handle_at(event, self.control_time(Instant::now()))?)
    }

    fn active(&self) -> Result<Generation> {
        self.agent
            .snapshot()
            .generation
            .context("missing active Lite generation")
    }

    fn generation(&self) -> Result<u64> {
        self.active().map(Generation::get)
    }

    fn carrier(&self, generation: Generation) -> Result<&Carrier> {
        self.carriers
            .get(&generation)
            .context("missing active Lite carrier")
    }

    fn bindings(&self) -> Result<&Bindings> {
        Ok(&self.carrier(self.active()?)?.bindings)
    }

    fn bindings_mut(&mut self) -> Result<&mut Bindings> {
        let active = self.active()?;
        Ok(&mut self
            .carriers
            .get_mut(&active)
            .context("missing active Lite carrier")?
            .bindings)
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
            self.agent
                .snapshot()
                .participant_id
                .as_deref()
                .context("missing Lite participant")?,
            expiry,
        )?
        .token;
        self.command(AgentCommand::RenewAuthorization(token))?;
        self.lifecycle(http, JoinCheck::Ordinary, false).await?;
        ensure!(self.agent.snapshot().accepted_credential_revision == Some(1));
        Ok(())
    }

    async fn leave(&mut self, http: &reqwest::Client) -> Result<()> {
        self.command(AgentCommand::Disconnect)?;
        self.lifecycle(http, JoinCheck::Ordinary, false).await?;
        ensure!(
            self.agent.snapshot().connection == ConnectionState::Disconnected
                && self.carriers.is_empty()
        );
        Ok(())
    }

    fn change_desired(
        &mut self,
        change: impl FnOnce(&mut DesiredState),
    ) -> Result<Vec<BindingChange>> {
        self.desired.revision += 1;
        change(&mut self.desired);
        self.command(AgentCommand::ReplaceDesired(self.desired.clone()))?;
        self.binding_changes()
    }

    fn reconcile(&mut self, generation: Generation) -> Result<Vec<BindingChange>> {
        let elapsed = self.control_time(Instant::now());
        let carrier = self
            .carriers
            .get(&generation)
            .context("missing active Lite carrier")?;
        Ok(carrier
            .bindings
            .reconcile(&mut self.agent, &mut self.control, generation, elapsed)?)
    }

    fn binding_changes(&mut self) -> Result<Vec<BindingChange>> {
        let mut changes = Vec::new();
        while let Some(effect) = self.agent.next_effect() {
            match effect {
                Effect::Timer(TimerEffect::Schedule { timer, after }) if after.is_zero() => {
                    self.event(HostEvent::Timer(TimerEvent::Fired { timer }))?;
                }
                Effect::Lite(LiteEffect::Reconcile { generation }) => {
                    changes.extend(self.reconcile(generation)?);
                }
                other => anyhow::bail!("unexpected Lite binding effect: {other:?}"),
            }
        }
        Ok(changes)
    }

    async fn verify_owned_byte_publication(&mut self) -> Result<()> {
        use pulsebeam_agent_core::ffi::{PublicationAdmissionStatus, PublicationExecution};
        let name = "owned-bytes";
        let mut previous = None;
        for _ in 0..2 {
            let ResourceResult::Owned { owner } =
                self.agent
                    .resource(ResourceCommand::DeclareDataPublication {
                        spec: TrackSpec::Data {
                            track_id: name.into(),
                            delivery: DataDelivery::Unreliable,
                        },
                        capture_clock: None,
                        record_dd: false,
                    })?
            else {
                anyhow::bail!("missing Lite publication owner");
            };
            let changes = self.binding_changes()?;
            let live = self.install_changes(name, false, changes).await?;
            ensure!(previous.replace(live.resource) != Some(live.resource));
            let state = self.agent.data_publication_state(owner)?;
            ensure!(
                state.error.is_none()
                    && state.admission == PublicationAdmissionStatus::Admitted
                    && state.execution == PublicationExecution::Installed
            );
            self.agent.resource(ResourceCommand::Release { owner })?;
            for change in self.binding_changes()? {
                self.bindings_mut()?.apply(change)?;
            }
            ensure!(self.bindings()?.live(live.resource).is_none());
            let result = self.await_result(live.resource, 2).await?;
            ensure!(matches!(result.outcome, Some(Outcome::Retired(_))));
        }
        Ok(())
    }

    async fn install(
        &mut self,
        name: &str,
        lose_result: bool,
        change: impl FnOnce(&mut DesiredState),
    ) -> Result<Installed> {
        let mut changes = self.change_desired(change)?;
        if changes.is_empty() {
            self.await_update(|update| matches!(update, Update::Source).then_some(()))
                .await?;
            changes = self.reconcile(self.active()?)?;
        }
        self.install_changes(name, lose_result, changes).await
    }

    async fn install_changes(
        &mut self,
        name: &str,
        lose_result: bool,
        mut changes: Vec<BindingChange>,
    ) -> Result<Installed> {
        ensure!(
            changes.len() == 1,
            "expected one cold preparation: {changes:?}"
        );
        let change = changes.pop().context("missing cold preparation")?;
        let (resource, profile, instance) = self.prepare_change(change)?;
        let lost = if lose_result {
            let lost = self.discard_result(resource).await?;
            ensure!(matches!(lost.outcome, Some(Outcome::Live(_))));
            ensure!(self.bindings()?.live(resource).is_none());
            Some(lost)
        } else {
            None
        };
        let result = self.await_result(resource, 1).await?;
        if let Some(lost) = lost {
            ensure!(
                result == lost,
                "protected retry reexecuted instead of replaying the exact evaluation"
            );
        }
        let live = self
            .bindings()?
            .live(resource)
            .with_context(|| format!("cold Lite instance did not admit: {result:?}"))?;
        ensure!(live.admission.binding_id == resource);
        Ok(Installed {
            scope: live.scope,
            name: name.into(),
            resource,
            profile,
            instance,
            publication: live.admission.publication_id.clone(),
            version: result.version,
        })
    }

    fn prepare_change(
        &mut self,
        change: BindingChange,
    ) -> Result<(u64, u32, wire::LiteRtpInstance)> {
        let BindingChange::Prepare(preparation) = &change else {
            anyhow::bail!("expected cold preparation: {change:?}");
        };
        let preparation = preparation.clone();
        let resource = preparation.resource();
        let profile = preparation.profile_id();
        let cname = self.carrier(self.active()?)?.connection.as_str().to_owned();
        self.bindings_mut()?.apply(change)?;
        let at = Instant::now();
        let mut rng = pulsebeam_runtime::rand::os_rng();
        let prepared = self
            .bindings_mut()?
            .prepare_allocated(&preparation, &cname, || Some(rng.next_u32()))?;
        ensure!(self.bindings()?.live(resource).is_none());
        let (target, instance) = prepared.into_parts();
        self.control
            .binding_prepared(&target, instance.clone(), self.control_time(at))?;
        Ok((resource, profile, instance))
    }

    async fn await_ownership(&mut self) -> Result<()> {
        let generation = self.active()?;
        let proof = self
            .await_update(|update| match update {
                Update::Ownership(Some(proof)) => Some(proof),
                _ => None,
            })
            .await
            .context("Lite ownership query did not return a successor proof")?;
        let event = self
            .carrier(generation)?
            .ownership(Some(proof))
            .context("ownership after fence")?;
        self.event(HostEvent::Lite(event))
    }

    async fn await_result(&mut self, resource: u64, revision: u64) -> Result<wire::ControlResult> {
        let result = self
            .await_update(|update| match update {
                Update::Resource(result)
                    if result.resource == resource && result.revision == revision =>
                {
                    Some(result)
                }
                _ => None,
            })
            .await
            .with_context(|| {
                format!("timed out awaiting Lite resource {resource} revision {revision}")
            })?;
        let ready = self.bindings()?.live(resource).is_some();
        self.agent
            .observe_lite_resource(&self.control, self.active()?, result.clone(), ready);
        Ok(result)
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

    async fn discard_result(&mut self, resource: u64) -> Result<wire::ControlResult> {
        let epoch = self.bindings()?.session().resource_generation.get();
        self.withhold(|bytes| {
            let message =
                datagram::decode_resource_observation(bytes, datagram::MAX_CONTROL_BYTES).ok()?;
            message.result.filter(|result| {
                message.generation == epoch && result.resource == resource && result.revision == 1
            })
        })
        .await
    }

    async fn withhold<T>(&mut self, mut decode: impl FnMut(&[u8]) -> Option<T>) -> Result<T> {
        let active = self.active()?;
        let carrier = self
            .carriers
            .get_mut(&active)
            .context("missing Lite carrier")?;
        let mut detached = ResourceControl::default();
        timeout(Duration::from_secs(4), async {
            loop {
                let now = Instant::now();
                carrier.bindings.offer_control(
                    &mut self.control,
                    now.into(),
                    now.saturating_duration_since(self.clock_origin),
                )?;
                let turn = udp::drive(
                    &mut carrier.socket,
                    &mut carrier.bindings,
                    &mut detached,
                    now.into(),
                    self.clock_origin.into(),
                    |bindings, _, event, _| {
                        let bytes = bindings.control_payload(&event)?;
                        decode(bytes)
                    },
                )?;
                match turn {
                    udp::Turn::Observed(lost) => return Ok(lost),
                    udp::Turn::Closed(reason) => {
                        anyhow::bail!("Lite RTC closed while losing result: {reason:?}")
                    }
                    udp::Turn::Idle(_) | udp::Turn::Yield => sleep(Duration::from_millis(1)).await,
                }
            }
        })
        .await
        .context("no protected Lite evaluation to discard")?
    }

    async fn replay_retired(
        &mut self,
        intent: wire::ControlIntent,
        instance: wire::LiteRtpInstance,
    ) -> Result<wire::ControlResult> {
        let key = (intent.resource, intent.revision);
        let budget = datagram::MAX_CONTROL_BYTES;
        let generation = self.bindings()?.session().resource_generation.get();
        let bytes = datagram::encode_resource_request(
            &wire::ResourceRequest {
                generation,
                intent: Some(intent),
                attachment: Some(wire::resource_request::Attachment::Lite(instance)),
            },
            budget,
        )
        .map_err(|error| anyhow!("encode retired Lite intent: {error:?}"))?;
        self.exchange_datagram(bytes, |payload| {
            let reply = datagram::decode_resource_observation(payload, budget).ok()?;
            reply.result.filter(|result| {
                reply.generation == generation && (result.resource, result.revision) == key
            })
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
        timeout(Duration::from_secs(4), async {
            let mut retry = Instant::now();
            loop {
                let now = Instant::now();
                if now >= retry
                    && self
                        .bindings_mut()?
                        .submit_control(now.into(), bytes.clone())
                        .is_ok()
                {
                    retry = now + Duration::from_millis(25);
                }
                if let Some(result) = self.drive(now, |bindings, _, event, _| {
                    decode(bindings.control_payload(&event)?)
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
        observe: impl FnMut(&mut Bindings, std::time::Instant, Event, Option<Update>) -> Option<T>,
    ) -> Result<Option<T>> {
        let active = self.active()?;
        let carrier = self
            .carriers
            .get_mut(&active)
            .context("missing active Lite carrier")?;
        match udp::drive(
            &mut carrier.socket,
            &mut carrier.bindings,
            &mut self.control,
            now.into(),
            self.clock_origin.into(),
            observe,
        )? {
            udp::Turn::Observed(result) => Ok(Some(result)),
            udp::Turn::Yield | udp::Turn::Idle(_) => Ok(None),
            udp::Turn::Closed(reason) => anyhow::bail!("Lite RTC closed: {reason:?}"),
        }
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
        ensure!(reply.body.len().saturating_add(chunk.len()) <= MAX_LITE_ANSWER_BYTES);
        reply.body.extend_from_slice(&chunk);
    }
    Ok(reply)
}

async fn verify_byte_record(
    tx: &mut Peer,
    rx: &mut Peer,
    source: MediaScope,
    sink: &Installed,
) -> Result<()> {
    use message::{SendStep, Step as ReceiveStep};

    let at = Instant::now();
    let bytes: Vec<_> = (0_u32..)
        .flat_map(u32::to_be_bytes)
        .take(MAX_BYTES)
        .collect();
    let limit = Duration::from_secs(4);
    let origin: std::time::Instant = at.into();
    let mut sender = message::Sender::default();
    sender
        .enqueue(bytes.clone(), Duration::ZERO, limit)
        .map_err(|e| anyhow!("message admission: {e:?}"))?;
    let mut receiver = rx
        .bindings()?
        .live(sink.resource)
        .filter(|live| live.scope == sink.scope)
        .and_then(|live| {
            live.message_receiver(
                jitter::Limits::for_rtp(Duration::from_millis(60), 64, 64, 80_000)?,
                Duration::from_secs(2),
            )
        })
        .context("message subscription is not live")?;
    timeout(limit, async {
        let mut next_fragment = at;
        let mut sent = 0;
        let mut received = 0;
        loop {
            let now = Instant::now();
            // Qualify delivery without filling the live best-effort Fabric lane
            // in one producer burst. The deterministic RTC test covers pressure.
            if now >= next_fragment {
                match tx.bindings_mut()?.sender(source).submit_message(
                    now.into(),
                    now.saturating_duration_since(at),
                    &mut sender,
                ) {
                    Ok(SendStep::Admitted { .. }) => {
                        sent += 1;
                        next_fragment = now + Duration::from_millis(8);
                    }
                    Ok(SendStep::Idle) | Err(WriteError::WouldBlock) => (),
                    other => anyhow::bail!("Lite message submission: {other:?}"),
                }
            }
            tx.drive(now, |_, _, _, _| None::<()>)?;
            let mut receiver_clock = now.saturating_duration_since(at);
            if let Some(error) = rx.drive(now, |bindings, clock, event, _| {
                receiver_clock = clock.saturating_duration_since(origin);
                let primary = bindings.primary(&event)?;
                if primary.scope != sink.scope {
                    return None;
                }
                let packet = primary.packet;
                received += 1;
                receiver
                    .push_primary(
                        receiver_clock,
                        packet.arrival.saturating_duration_since(origin),
                        packet.position,
                        packet.header,
                        &packet.payload,
                    )
                    .err()
            })? {
                anyhow::bail!("Lite message input: {error:?}");
            }
            ensure!(rx.bindings()?.authorizes(sink.scope));
            loop {
                match receiver
                    .poll(receiver_clock)
                    .map_err(|_| anyhow!("message clock regressed"))?
                {
                    ReceiveStep::Pending => break,
                    ReceiveStep::Progress(assembly) => {
                        ensure!(
                            assembly.gap.is_none(),
                            "Lite record assembly was discontinuous"
                        );
                        if let Some(record) = assembly.record {
                            ensure!(
                                record.bytes == bytes,
                                "Lite assembled different ByteRecord bytes"
                            );
                            return Ok(());
                        }
                    }
                    ReceiveStep::Failed => {
                        anyhow::bail!("Lite record lost; admitted {sent}, received {received}")
                    }
                }
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("cold Lite ByteRecord did not reach the exact receiver binding")?
}

fn check_refusal(
    bindings: &mut Bindings,
    scope: MediaScope,
    packet: &RtpPayload,
    reason: WriteError,
) -> Result<()> {
    let rejected = bindings
        .sender(scope)
        .submit(Instant::now().into(), packet.clone())
        .err()
        .context("unexpected raw admission")?;
    ensure!(
        rejected.reason == reason
            && rejected.packet == *packet
            && rejected.packet.payload.as_ptr() == packet.payload.as_ptr(),
        "raw refusal lost packet ownership or returned {:?}",
        rejected.reason
    );
    Ok(())
}

fn check_raw_admission(bindings: &mut Bindings, scope: MediaScope) -> Result<RtpPayload> {
    let at = Instant::now().into();
    let sender = bindings.sender(scope);
    let limit = sender.payload_budget(&[]).context("Opus packet budget")?;
    let packet = RtpPayload {
        timestamp: 96_000,
        marker: true,
        extensions: Vec::new(),
        payload: vec![0; limit].into(),
    };
    let packet = sender.ready(at, packet)?.cancel();
    let oversized = RtpPayload {
        payload: vec![0; limit + 1].into(),
        ..packet.clone()
    };
    check_refusal(bindings, scope, &oversized, WriteError::RtpTooLarge)?;
    // Same resource and SSRC, but an operation from a different physical lifetime.
    let stale = MediaScope::new((scope.owner().get() ^ (1_u128 << 64)).try_into()?);
    check_refusal(bindings, stale, &packet, WriteError::InvalidState)?;
    let suffix = bindings
        .sender(scope)
        .submit_slice(Instant::now().into(), oversized.clone())?
        .context("missing suffix after one full packet")?;
    ensure!(
        suffix.marker
            && suffix.timestamp == oversized.timestamp
            && suffix.payload == oversized.payload.slice(limit..)
            && suffix.extensions.is_empty()
    );
    check_refusal(bindings, scope, &packet, WriteError::WouldBlock)?;
    let retry = bindings
        .sender(scope)
        .submit_slice(Instant::now().into(), oversized.clone())
        .err()
        .context("blocked slice consumed input")?;
    ensure!(
        retry.reason == WriteError::WouldBlock
            && retry.packet == oversized
            && retry.packet.payload.as_ptr() == oversized.payload.as_ptr()
    );
    ensure!(
        bindings
            .sender(scope)
            .submit_slice(Instant::now().into(), suffix)?
            .is_none()
    );
    Ok(packet)
}

async fn verify_video(
    tx: &mut Peer,
    rx: &mut Peer,
    source: MediaScope,
    sink: MediaScope,
) -> Result<()> {
    use pulsebeam_agent_lite::media::PacketBudget;
    use pulsebeam_testdata::{QualityVideoLayer, QualityVideoSource, quality_corpus_video};
    let frame = quality_corpus_video(QualityVideoSource::Zero, QualityVideoLayer::P180)
        .frame(0)
        .context("missing H264 entry")?;
    let budget = PacketBudget::new(960).context("video payload budget")?;
    let mut packets = packet_client::keyframe(budget, 9000, frame.encoded.to_vec())
        .map_err(anyhow::Error::msg)?;
    let mut pending = None;
    let mut ordered = packet_client::Ordered::new(sink);
    let mut pictures = packet_client::Pictures::new(sink);
    timeout(Duration::from_secs(4), async {
        loop {
            let now = Instant::now();
            tx.drive(now, |_, _, _, _| None::<()>)?;
            if pending.is_none() {
                pending = packets
                    .next()
                    .transpose()
                    .map_err(|error| anyhow!("DD encode: {error:?}"))?;
            }
            if let Some(packet) = pending.take() {
                let sender = tx.bindings_mut()?.sender(source);
                ensure!(
                    sender
                        .payload_budget(&packet.extensions)
                        .is_some_and(|n| n >= packet.payload.len())
                );
                if let Err(rejected) = sender.submit(Instant::now().into(), packet) {
                    ensure!(
                        rejected.reason == WriteError::WouldBlock,
                        "Lite video: {:?}",
                        rejected.reason
                    );
                    pending = Some(rejected.packet);
                }
            }
            let mut at = now.into();
            if let Some(pushed) = rx.drive(now, |bindings, clock, event, _| {
                at = clock;
                let primary = bindings.primary(&event)?;
                (primary.scope == sink).then(|| ordered.push(at, &primary))
            })? {
                ensure!(matches!(pushed, jitter::Push::Queued));
            }
            let released = ordered
                .poll(at)
                .map_err(|_| anyhow!("jitter clock regressed"))?;
            if let Some(unit) = pictures
                .poll(at, released)
                .map_err(|reason| anyhow!("Lite picture: {reason:?}"))?
            {
                ensure!(pending.is_none() && packets.next().is_none());
                ensure!(unit.flags.sps() && unit.flags.pps() && unit.flags.idr());
                // Compare every NAL, independent of three vs four byte Annex B delimiters.
                let canonical = pulsebeam_agent_lite::h264::Packetizer::new(960);
                ensure!(canonical.packetize(&unit.data) == canonical.packetize(frame.encoded));
                return Ok(());
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("cold Lite DD picture did not reach the receiver")?
}

async fn verify_opus(
    tx: &mut Peer,
    rx: &mut Peer,
    source: &Installed,
    sink: &Installed,
) -> Result<()> {
    let payload = bytes::Bytes::from_static(DATA);
    let mut ordered = packet_client::Ordered::new(sink.scope);
    timeout(Duration::from_secs(4), async {
        const SAMPLE: u32 = 960;
        let seed = RtpPayload {
            timestamp: SAMPLE,
            marker: true,
            payload: [DATA, DATA].concat().into(),
            extensions: Vec::new(),
        };
        let sender = tx.bindings_mut()?.sender(source.scope);
        let limit = sender.payload_budget(&[]).context("no raw budget")?;
        let cap = usize::from(MAX_UDP_PAYLOAD_BYTES) - limit + DATA.len();
        let suffix = sender
            .with_udp_limit(cap)
            .submit_slice(Instant::now().into(), seed)?
            .context("slice must return the second sample")?;
        ensure!(suffix.payload == payload && suffix.marker && suffix.timestamp == SAMPLE);
        let mut first: Option<(u64, u32)> = None;
        let mut echoed = false;
        let mut released = false;
        loop {
            let now = Instant::now();
            tx.drive(now, |_, _, _, _| None::<()>)?;
            let mut receiver_clock = now.into();
            let output = rx.drive(now, |bindings, at, event, _| {
                receiver_clock = at;
                let primary = bindings.primary(&event)?;
                if primary.scope != sink.scope {
                    return None;
                }
                let queued = ordered.push(at, &primary);
                Some((primary.packet.clone(), queued))
            })?;
            if let Some((packet, queued)) = output {
                let position = packet.position;
                let projected = packet.forward_payload();
                ensure!(matches!(queued, jitter::Push::Queued));
                ensure!(projected.payload == payload && projected.extensions.is_empty());
                if let Some((start, timestamp)) = first {
                    ensure!(
                        position == start + 1 && !echoed,
                        "unexpected echo position {position} after {start}"
                    );
                    ensure!(
                        projected.timestamp.wrapping_sub(timestamp) == SAMPLE,
                        "unexpected echo timestamp {} after {timestamp}",
                        projected.timestamp
                    );
                    echoed = true;
                } else {
                    ensure!(
                        !projected.marker,
                        "non-final slice carried the original marker"
                    );
                    // The receiving leg has an independent random timestamp origin.
                    // Echo into the next sample slot of the original publishing clock.
                    first = Some((position, projected.timestamp));
                    packet_client::forward(
                        tx.bindings_mut()?.sender(source.scope),
                        Instant::now().into(),
                        &packet,
                        SAMPLE * 2,
                    )?;
                }
            }
            if !released
                && let Some(jitter::Output::Packet { input, .. }) = ordered
                    .poll(receiver_clock)
                    .map_err(|_| anyhow!("jitter clock regressed"))?
            {
                let packet = input.packet;
                ensure!(packet.header.ssrc == sink.instance.primary && packet.payload == payload);
                ensure!(first == Some((packet.position, packet.header.timestamp)));
                released = true;
            }
            if released && echoed {
                return Ok(());
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("cold Lite voice did not reach the exact receiver binding")?
}
