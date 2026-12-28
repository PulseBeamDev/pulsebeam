use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use lite_fixture::{Client, JoinCheck, execute};
use pulsebeam_agent_core::{
    AgentCommand, ConnectionState, DataDelivery, DesiredState, Effect, HostEvent, LiteEffect,
    LiteEvent, MediaKind, PublicationIntent, ResourceCommand, ResourceResult, TimerEffect,
    TimerEvent, TopicPublisher, TopicSubscriber, TrackSelector, TrackSpec, VideoSubscription,
    message::MAX_BYTES,
    resource_control::{BindingChange, ResourceControl, Update},
};
use pulsebeam_agent_lite::{
    bindings::{Bindings, MediaScope, RtpPayload, WriteError},
    jitter, message, udp,
};
use pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES;
use pulsebeam_proto::state::{
    self as wire, control_intent::Action, control_result::Outcome, datagram,
};
use pulsebeam_runtime::time::{Instant, sleep, timeout};

use super::{Family, ROOM, config};

struct Peer {
    client: Box<Client>,
    desired: DesiredState,
}

pub(super) async fn witness(
    endpoint: &str,
    certificate: &[u8],
    rtc_probe: impl Future<Output = Result<()>>,
    relocate: impl Future<Output = Result<()>>,
) -> Result<()> {
    const SOURCE: &str = "lite-source";
    const SINK: &str = "lite-sink";
    let http = lite_fixture::client(certificate)?;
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
    ensure!(rx.client.control.catalog(ROOM).is_none());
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
    pulsebeam_runtime::try_join!(
        verify_video(&mut tx, &mut rx, camera.scope, screen.scope),
        rtc_probe
    )?;
    for change in tx.change_desired(|desired| {
        desired
            .publications
            .retain(|item| item.track_id != camera.name);
    })? {
        tx.client.bindings_mut()?.apply(change)?;
    }
    let result = tx.await_result(camera.resource, 2).await?;
    ensure!(matches!(result.outcome, Some(Outcome::Retired(_))));
    // Keep driving both packet pumps while the worker observation changes.
    pulsebeam_runtime::try_join!(
        verify_byte_record(&mut tx, &mut rx, byte_source.scope, &byte_sink),
        relocate
    )
    .context("qualify the installed Lite byte route across handoff")?;

    tx.verify_owned_byte_publication().await?;
    let predecessor = rx.client.agent.snapshot().connection_id.clone();
    let old_delete = rx
        .client
        .last_physical_delete
        .clone()
        .context("missing predecessor Location")?;
    rx.client.command(AgentCommand::Reconnect)?;
    rx.client
        .lifecycle(&http, JoinCheck::Ordinary, true)
        .await?;
    ensure!(rx.client.agent.snapshot().connection == ConnectionState::Connected);
    ensure!(
        rx.client.agent.snapshot().connection_id != predecessor && rx.client.carriers.len() == 1
    );
    ensure!(
        rx.client
            .control
            .catalog(ROOM)
            .is_some_and(|view| view.stale && view.collecting.is_none())
    );
    let new_delete = rx
        .client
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
    let generation = tx.client.generation()?;
    tx.client
        .control
        .request_ownership(generation, tx.client.control_time(Instant::now()))?;
    let stale = tx
        .withhold(|payload| {
            datagram::decode_ownership_result(payload, datagram::MAX_CONTROL_BYTES).ok()?;
            Some(payload.to_vec())
        })
        .await?;
    tx.restrict_publication(&http, &voice_source.name).await?;
    let now = Instant::now();
    let elapsed = tx.client.control_time(now);
    tx.client
        .carriers
        .get_mut(&tx.client.active()?)
        .context("renewed carrier")?
        .bindings
        .offer_control(&mut tx.client.control, now.into(), elapsed)?;
    ensure!(
        tx.client
            .control
            .receive(generation, &stale, elapsed)
            .is_none()
    );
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
    let active = tx.client.active()?;
    let event = tx
        .client
        .carrier(active)?
        .ownership(proof)
        .context("new grant is not active")?;
    ensure!(
        matches!(&event, LiteEvent::Successor {grant_revision, ..} if grant_revision.get() == 2)
    );
    tx.client.event(HostEvent::Lite(event))?;
    tx.client
        .agent
        .observe_lite_resource(&tx.client.control, active, revoked.clone(), false);
    ensure!(
        matches!(revoked.outcome, Some(Outcome::Gone(failure)) if failure.code() == wire::FailureCode::PermissionDenied)
            && revoked.version > byte_source.version,
        "grant replacement did not revoke the ByteRecord binding"
    );
    ensure!(tx.client.bindings()?.live(voice_source.resource).is_some());
    ensure!(tx.client.bindings()?.live(byte_source.resource).is_none());
    let changes = tx.binding_changes()?;
    ensure!(
        changes
            == [BindingChange::Retire {
                generation: tx.client.generation()?,
                resource: byte_source.resource
            }]
    );
    for change in changes {
        tx.client.bindings_mut()?.apply(change)?;
    }

    // Leave a full raw packet waiting for the writer at the withdrawal barrier.
    let blocked = check_raw_admission(tx.client.bindings_mut()?, voice_source.scope)?;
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
                    generation: tx.client.generation()?,
                    resource
                }]
        );
        tx.client
            .bindings_mut()?
            .apply(changes.into_iter().next().context("missing retirement")?)?;
        ensure!(tx.client.bindings()?.live(resource).is_none());
        if mode.is_none() {
            check_refusal(
                tx.client.bindings_mut()?,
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
                        opaque: mode.map(|delivery| wire::OpaqueOptions {
                            topic_delivery: Some(delivery),
                            ..Default::default()
                        }),
                    })),
                },
                installed.instance,
            )
            .await?;
        ensure!(
            matches!(gone.outcome, Some(Outcome::Gone(failure)) if failure.code() == wire::FailureCode::ResourceGone)
        );
    }
    rx.client.leave(&http).await?;
    tx.client.leave(&http).await?;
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
    ) -> Result<Self> {
        Ok(Self {
            client: Client::join(
                http,
                config(endpoint, name)?.session,
                ROOM,
                family.address(0).ip(),
                check,
            )
            .await?,
            desired: DesiredState {
                connected: true,
                revision: 1,
                ..Default::default()
            },
        })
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
            self.client
                .agent
                .snapshot()
                .participant_id
                .as_deref()
                .context("missing Lite participant")?,
            expiry,
        )?
        .token;
        self.client
            .command(AgentCommand::RenewAuthorization(token))?;
        self.client
            .lifecycle(http, JoinCheck::Ordinary, false)
            .await?;
        ensure!(self.client.agent.snapshot().accepted_credential_revision == Some(1));
        Ok(())
    }

    fn change_desired(
        &mut self,
        change: impl FnOnce(&mut DesiredState),
    ) -> Result<Vec<BindingChange>> {
        self.desired.revision += 1;
        change(&mut self.desired);
        self.client
            .command(AgentCommand::replace_desired(self.desired.clone()))?;
        self.binding_changes()
    }

    fn binding_changes(&mut self) -> Result<Vec<BindingChange>> {
        let mut changes = Vec::new();
        while let Some(effect) = self.client.agent.next_effect() {
            match effect {
                Effect::Timer(TimerEffect::Schedule { timer, after }) if after.is_zero() => {
                    self.client
                        .event(HostEvent::Timer(TimerEvent::Fired { timer }))?;
                }
                Effect::Lite(LiteEffect::Reconcile { generation }) => {
                    changes.extend(self.client.reconcile(generation)?);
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
                self.client
                    .agent
                    .resource(ResourceCommand::DeclareDataPublication {
                        spec: TrackSpec::Data {
                            track_id: name.into(),
                            delivery: DataDelivery::Unreliable,
                        },
                    })?
            else {
                anyhow::bail!("missing Lite publication owner");
            };
            let changes = self.binding_changes()?;
            let live = self.install_changes(name, false, changes).await?;
            ensure!(previous.replace(live.resource) != Some(live.resource));
            let state = self.client.agent.data_publication_state(owner)?;
            ensure!(
                state.error.is_none()
                    && state.admission == PublicationAdmissionStatus::Admitted
                    && state.execution == PublicationExecution::Installed
            );
            self.client
                .agent
                .resource(ResourceCommand::Release { owner })?;
            for change in self.binding_changes()? {
                self.client.bindings_mut()?.apply(change)?;
            }
            ensure!(self.client.bindings()?.live(live.resource).is_none());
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
            changes = self.client.reconcile(self.client.active()?)?;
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
        let (resource, profile, instance) = self.client.prepare_change(change)?;
        let lost = if lose_result {
            let lost = self.discard_result(resource).await?;
            ensure!(matches!(lost.outcome, Some(Outcome::Live(_))));
            ensure!(self.client.bindings()?.live(resource).is_none());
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
            .client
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

    async fn await_ownership(&mut self) -> Result<()> {
        let generation = self.client.active()?;
        let proof = self
            .await_update(|update| match update {
                Update::Ownership(Some(proof)) => Some(proof),
                _ => None,
            })
            .await
            .context("Lite ownership query did not return a successor proof")?;
        let event = self
            .client
            .carrier(generation)?
            .ownership(Some(proof))
            .context("ownership after fence")?;
        self.client.event(HostEvent::Lite(event))
    }

    async fn await_result(&mut self, resource: u64, revision: u64) -> Result<wire::ControlResult> {
        let result = self
            .await_update(|update| match update {
                Update::Resource(result)
                    if result.resource == resource
                        && result.revision == revision
                        && !matches!(result.outcome, Some(Outcome::Waiting(_))) =>
                {
                    Some(result)
                }
                _ => None,
            })
            .await
            .with_context(|| {
                format!("timed out awaiting Lite resource {resource} revision {revision}")
            })?;
        let ready = self.client.bindings()?.live(resource).is_some();
        self.client.agent.observe_lite_resource(
            &self.client.control,
            self.client.active()?,
            result.clone(),
            ready,
        );
        Ok(result)
    }

    async fn await_update<T>(&mut self, mut observe: impl FnMut(Update) -> Option<T>) -> Result<T> {
        timeout(Duration::from_secs(4), async {
            loop {
                if let Some(result) = self.client.drive(Instant::now(), |_, _, _, update| {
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
        let epoch = self.client.bindings()?.session().resource_generation.get();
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
        let active = self.client.active()?;
        let carrier = self
            .client
            .carriers
            .get_mut(&active)
            .context("missing Lite carrier")?;
        let mut detached = ResourceControl::default();
        timeout(Duration::from_secs(4), async {
            loop {
                let now = Instant::now();
                carrier.bindings.offer_control(
                    &mut self.client.control,
                    now.into(),
                    now.saturating_duration_since(self.client.clock_origin),
                )?;
                let turn = udp::drive(
                    &mut carrier.socket,
                    &mut carrier.bindings,
                    &mut detached,
                    now.into(),
                    self.client.clock_origin.into(),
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
        let generation = self.client.bindings()?.session().resource_generation.get();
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
        self.client
            .control
            .open_catalog(ROOM, self.client.control_time(Instant::now()))?;
        timeout(Duration::from_secs(4), async {
            loop {
                if let Some(problem) = self.client.drive(Instant::now(), |_, _, _, update| match update {
                    Some(Update::Catalog { problem, .. }) => problem,
                    _ => None,
                })? {
                    anyhow::bail!("Lite catalog did not establish coverage: {problem:?}");
                }
                if let Some(view) = self.client.control.catalog(ROOM)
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
                            && matches!(&track.kind, Some(wire::track::Kind::Data(data)) if data.clock_rate==90_000 && !data.require_descriptor && data.topic_delivery.is_some());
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
                        .client
                        .bindings_mut()?
                        .submit_control(now.into(), bytes.clone())
                        .is_ok()
                {
                    retry = now + Duration::from_millis(25);
                }
                if let Some(result) = self.client.drive(now, |bindings, _, event, _| {
                    decode(bindings.control_payload(&event)?)
                })? {
                    return Ok(result);
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await?
    }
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
        .client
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
        let mut previous = None;
        let mut hole = None;
        loop {
            let now = Instant::now();
            // Qualify delivery without filling the live best-effort Fabric lane
            // in one producer burst. The deterministic RTC test covers pressure.
            if now >= next_fragment {
                match tx.client.bindings_mut()?.sender(source).submit_message(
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
            tx.client.drive(now, |_, _, _, _| None::<()>)?;
            let mut receiver_clock = now.saturating_duration_since(at);
            if let Some(error) = rx.client.drive(now, |bindings, clock, event, _| {
                receiver_clock = clock.saturating_duration_since(origin);
                let primary = bindings.primary(&event)?;
                if primary.scope != sink.scope {
                    return None;
                }
                let packet = primary.packet;
                received += 1;
                if let Some(position) = previous.replace(packet.position)
                    && packet.position != position + 1
                {
                    hole.get_or_insert((position, packet.position));
                }
                receiver
                    .push_primary(
                        receiver_clock,
                        packet.arrival.saturating_duration_since(origin),
                        packet.position,
                        packet.header,
                        &packet.payload,
                        primary.descriptor().unwrap_or_default(),
                    )
                    .err()
            })? {
                anyhow::bail!("Lite message input: {error:?}");
            }
            ensure!(rx.client.bindings()?.authorizes(sink.scope));
            loop {
                match receiver
                    .poll(receiver_clock)
                    .map_err(|_| anyhow!("message clock regressed"))?
                {
                    ReceiveStep::Pending => break,
                    ReceiveStep::Progress(assembly) => {
                        ensure!(
                            assembly.gap.is_none(),
                            "Lite record gap {:?} at {receiver_clock:?}: admitted {sent}, received {received}, first jump {hole:?}",
                            assembly.gap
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
    let deadline = Instant::now() + Duration::from_secs(4);
    pulsebeam_runtime::time::timeout_at(deadline, async {
        loop {
            let tx_turn = tx.client.turn(Instant::now(), |_, _, _, _| None)?;
            let mut progressed = false;
            if pending.is_none() {
                pending = packets
                    .next()
                    .transpose()
                    .map_err(|error| anyhow!("DD encode: {error:?}"))?;
            }
            if let Some(packet) = pending.take() {
                let sender = tx.client.bindings_mut()?.sender(source);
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
                } else {
                    progressed = true;
                }
            }
            let now = Instant::now();
            let mut at = now.into();
            let rx_turn = rx.client.turn(now, |bindings, clock, event, _| {
                at = clock;
                let primary = bindings.primary(&event)?;
                (primary.scope == sink)
                    .then(|| matches!(ordered.push(at, &primary), jitter::Push::Queued))
            })?;
            let mut wake = deadline.into_std();
            for turn in [tx_turn, rx_turn] {
                match turn {
                    udp::Turn::Idle(Some(due)) => wake = wake.min(due),
                    udp::Turn::Idle(None) => {}
                    udp::Turn::Yield | udp::Turn::Observed(true) => progressed = true,
                    udp::Turn::Observed(false) => {
                        anyhow::bail!("Lite video primary rejected by jitter")
                    }
                    udp::Turn::Closed(reason) => anyhow::bail!("Lite video closed: {reason:?}"),
                }
            }
            // No new input during this drain: at most one bounded jitter queue.
            loop {
                let released = ordered
                    .poll(at)
                    .map_err(|_| anyhow!("jitter clock regressed"))?;
                let ready = released.is_some();
                progressed |= ready;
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
                if !ready {
                    break;
                }
            }
            ensure!(
                ordered.deadline().is_none_or(|due| due > at),
                "ready picture fragment left behind"
            );
            if progressed {
                pulsebeam_runtime::task::yield_now().await;
                continue;
            }
            for due in ordered.deadline().into_iter().chain(pictures.deadline()) {
                wake = wake.min(due);
            }
            let tx = tx.client.carrier(tx.client.active()?)?;
            let rx = rx.client.carrier(rx.client.active()?)?;
            pulsebeam_runtime::select! {
                result = tx.socket.readable() => result?,
                result = rx.socket.readable() => result?,
                () = pulsebeam_runtime::time::sleep_until(wake.into()) => {},
            }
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
    const DATA: &[u8] = &[0xf8, 0xff, 0xfe];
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
        let sender = tx.client.bindings_mut()?.sender(source.scope);
        let limit = sender.payload_budget(&[]).context("no raw budget")?;
        let cap = MAX_CLIENT_RTP_BYTES - limit + DATA.len();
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
            tx.client.drive(now, |_, _, _, _| None::<()>)?;
            let mut receiver_clock = now.into();
            let output = rx.client.drive(now, |bindings, at, event, _| {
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
                        tx.client.bindings_mut()?.sender(source.scope),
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
