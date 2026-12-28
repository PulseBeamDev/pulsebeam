use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use native_fixture::{Client, JoinCheck, execute};
use pulsebeam_agent_core::{
    AgentCommand, ConnectionState, DataDelivery, DesiredState, Effect, HostEvent, MediaKind,
    NativeEffect, NativeEvent, PublicationIntent, ResourceCommand, ResourceResult, TimerEffect,
    TimerEvent, TopicPublisher, TopicSubscriber, TrackSelector, TrackSpec, VideoObservation,
    VideoSubscription,
    message::MAX_BYTES,
    resource_control::{BindingChange, ResourceControl, Update},
};
use pulsebeam_agent_native::{
    bindings::{Bindings, MediaScope, RtpPayload, WriteError},
    jitter,
    media::units,
    message, udp,
};
use pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES;
use pulsebeam_proto::state::{
    self as wire, control_intent::Action, control_result::Outcome, datagram,
};
use pulsebeam_runtime::time::{Instant, sleep, timeout};
use pulsebeam_testdata::{
    QualityAudioSource, QualityVideoLayer, QualityVideoSource, quality_corpus_audio,
    quality_corpus_video,
};
use webrtc_peer::{Agent, MediaStreamUpdate, OutputFrame, ReceiveMode, RemoteFrame, RemoteMedia};

use super::{Family, ROOM, config};

// Native ingests a socket batch before polling events. All three fragments
// of a camera entry must fit if the client wakes after the burst.
const MEDIA_QUEUE_BYTES: usize = 3 * MAX_CLIENT_RTP_BYTES;
const SOURCE: &str = "native-source";

struct Peer {
    client: Box<Client>,
    desired: DesiredState,
}

pub(super) async fn witness<M: Future<Output = Result<()>>>(
    endpoint: &str,
    certificate: &[u8],
    raw: &Agent,
    webrtc: &Agent,
    rtc_probe: impl Future<Output = Result<()>>,
    select_publisher: impl Future<Output = Result<M>>,
) -> Result<()> {
    const SINK: &str = "native-sink";
    // Expand the full reference clip before either Native transport needs driving.
    let reference = camera_reference(QualityVideoSource::Zero)?;
    let http = native_fixture::client(certificate)?;
    let mut tx = Peer::join(
        &http,
        endpoint,
        SOURCE,
        Family::V4,
        JoinCheck::ReplayPost,
        Client::offer(wire::CodecFormat::stock_h264()),
    )
    .await?;
    tx.await_ownership().await?;
    // Only the byte publisher has joined Native so far. A later snapshot can
    // still contain the retired AV1 publisher while its service drains.
    let relocate = select_publisher.await?;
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
    let camera = tx.publish_video("camera").await?;
    let byte_source = tx.publish_record("bytes", DataDelivery::Unreliable).await?;
    // The raw Native publisher needs one unambiguous video format. The
    // receiving client selects by admitted source format on each binding.
    let mut offer = Client::offer(wire::CodecFormat::stock_h264());
    offer.rtp.codecs.push(Client::video_capability(
        wire::CodecFormat::stock("video/av1").context("stock AV1")?,
    ));
    let mut rx = Peer::join(
        &http,
        endpoint,
        SINK,
        Family::V6,
        JoinCheck::Ordinary,
        offer,
    )
    .await?;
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
        .subscribe_record(SOURCE, "bytes", DataDelivery::Unreliable)
        .await?;
    ensure!(voice_sink.publication == voice_source.publication);
    ensure!(screen.publication == camera.publication);
    let publisher = webrtc.room(ROOM.into())?.participant(SOURCE.into())?;
    let audio = publisher.audio(voice_source.name.clone())?.subscribe()?;
    let voice = audio.observe(ReceiveMode::Decoded).await?;
    ensure!(voice.source_track_id() == Some(voice_source.publication.as_str()));
    pulsebeam_runtime::try_join!(
        verify_opus(&mut tx, &mut rx, &voice_source, &voice_sink),
        verify_webrtc_voice(&voice, QualityAudioSource::Zero)
    )
    .context("qualify the installed Native Opus routes")?;
    // Switching the WebRTC observation must not pause Native transport feedback.
    let (subscription, remote) = pulsebeam_runtime::select! {
        result = async {
            audio.close().await?;
            observe_video(publisher.video(camera.name.clone())?, &camera.publication).await
        } => result?,
        result = drive_idle(&mut tx, &mut rx) => return result,
    };
    pulsebeam_runtime::try_join!(
        verify_video(&mut tx, &mut rx, camera.scope, screen.scope, &reference),
        async {
            let ticks = verify_webrtc_camera(&remote, &reference).await?;
            ensure!(
                ticks == 3000,
                "Native H.264 to WebRTC advanced {ticks} ticks"
            );
            Ok(())
        },
        rtc_probe
    )?;
    let av1 = timeout(
        Duration::from_secs(5),
        verify_av1(raw, webrtc, &mut rx, &screen),
    )
    .await
    .context("WebRTC AV1 fanout deadline")??;
    timeout(
        Duration::from_secs(5),
        verify_native_av1(&http, endpoint, webrtc, &mut rx, av1),
    )
    .await
    .context("Native AV1 fanout deadline")??;
    let records = publisher.data(byte_source.name.clone())?.subscribe()?;
    super::receiver_ready(&records).await?;
    rx.retire(&screen, |desired| desired.video.retain(|v| v.slot != 0))
        .await?;
    ensure!(rx.client.bindings()?.authorizes(byte_sink.scope));
    tx.retire(&camera, |desired| {
        desired
            .publications
            .retain(|item| item.track_id != camera.name);
    })
    .await?;
    // Keep driving both packet pumps while the worker observation changes.
    let (bytes, _, _) = pulsebeam_runtime::try_join!(
        verify_record_fanout(
            &mut tx,
            &mut rx,
            &byte_source,
            &byte_sink,
            &records,
            DataDelivery::Unreliable
        ),
        relocate,
        async {
            ensure!(
                matches!(remote.next().await, MediaStreamUpdate::Closed),
                "retired Native camera delivered another WebRTC update"
            );
            tracing::info!("EXERCISED WebRTC camera closure on Native retirement");
            subscription.close().await?;
            anyhow::Ok(())
        }
    )
    .context("qualify Native camera retirement and the byte route across handoff")?;
    verify_webrtc_record(
        webrtc,
        &mut tx,
        &mut rx,
        &byte_source,
        DataDelivery::Unreliable,
        bytes,
    )
    .await?;

    // Keep the original publication installed for reconnect and revocation.
    for (topic, mode) in [
        ("latest-bytes", DataDelivery::Latest),
        ("ordered-bytes", DataDelivery::Reliable),
    ] {
        let source = tx.publish_record(topic, mode).await?;
        let sink = rx.subscribe_record(SOURCE, topic, mode).await?;
        let receiver = publisher.data(topic.into())?.subscribe()?;
        super::receiver_ready(&receiver).await?;
        let bytes = verify_record_fanout(&mut tx, &mut rx, &source, &sink, &receiver, mode)
            .await
            .with_context(|| format!("qualify {mode:?} Native DATA fanout"))?;
        verify_webrtc_record(webrtc, &mut tx, &mut rx, &source, mode, bytes)
            .await
            .with_context(|| format!("qualify {mode:?} WebRTC DATA return"))?;
        rx.retire(&sink, |desired| {
            desired.topics.subscribers.retain(|s| s.topic != topic);
        })
        .await?;
        tx.retire(&source, |desired| {
            desired.topics.publishers.retain(|s| s.topic != topic);
        })
        .await?;
    }

    tx.verify_owned_byte_publication().await?;
    timeout(
        Duration::from_secs(5),
        verify_webrtc_playback(webrtc, raw, Some(&mut tx)),
    )
    .await
    .context("WebRTC return route deadline")??;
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
        matches!(&event, NativeEvent::Successor {grant_revision, ..} if grant_revision.get() == 2)
    );
    tx.client.event(HostEvent::Native(event))?;
    tx.client
        .agent
        .observe_native_resource(&tx.client.control, active, revoked.clone(), false);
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
        "native-wrong-fingerprint",
        Family::V4,
        JoinCheck::RefuseFingerprint,
        Client::offer(wire::CodecFormat::stock_h264()),
    )
    .await?;
    Ok(())
}

struct Installed {
    scope: MediaScope,
    name: String,
    resource: u64,
    profile: u32,
    instance: wire::NativeRtpInstance,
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
        offer: pulsebeam_agent_native::native::DirectionCapabilities,
    ) -> Result<Self> {
        Ok(Self {
            client: Client::join_with_offer(
                http,
                config(endpoint, name)?.session,
                ROOM,
                family.address(0).ip(),
                check,
                offer,
                MEDIA_QUEUE_BYTES,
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
                .context("missing Native participant")?,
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
                Effect::Native(NativeEffect::Reconcile { generation }) => {
                    changes.extend(self.client.reconcile(generation)?);
                }
                other => anyhow::bail!("unexpected Native binding effect: {other:?}"),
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
                anyhow::bail!("missing Native publication owner");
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

    async fn publish_record(&mut self, topic: &str, mode: DataDelivery) -> Result<Installed> {
        self.install(topic, false, |desired| {
            desired.topics.publishers.push(TopicPublisher {
                topic: topic.into(),
                mode,
            });
        })
        .await
    }

    async fn subscribe_record(
        &mut self,
        participant_id: &str,
        topic: &str,
        mode: DataDelivery,
    ) -> Result<Installed> {
        let sink = self
            .install(topic, false, |desired| {
                desired.topics.subscribers.push(TopicSubscriber {
                    room: ROOM.into(),
                    participant_id: participant_id.into(),
                    topic: topic.into(),
                    mode,
                });
            })
            .await?;
        let track = self
            .client
            .bindings()?
            .live(sink.resource)
            .and_then(|live| live.admission.track.as_ref())
            .context("missing Native DATA track")?;
        let expected = match mode {
            DataDelivery::Latest => wire::DataDelivery::Latest,
            DataDelivery::Unreliable => wire::DataDelivery::Lossy,
            DataDelivery::Reliable => wire::DataDelivery::Ordered,
        };
        ensure!(
            track.publication_id == sink.publication
                && track.participant_id == participant_id
                && track.room_id == ROOM
                && track.track_id == topic
                && matches!(&track.kind, Some(wire::track::Kind::Data(data)) if data.topic_delivery == Some(expected.into())),
            "wrong Native DATA source for {participant_id}/{topic} ({mode:?}): {track:?}"
        );
        Ok(sink)
    }

    async fn publish_video(&mut self, name: &str) -> Result<Installed> {
        self.install(name, false, |desired| {
            desired.publications.push(PublicationIntent {
                slot: name.into(),
                kind: MediaKind::Video,
                track_id: name.into(),
                active: true,
            });
        })
        .await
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
                .await
                .with_context(|| format!("lookup of {name}"))?;
            changes = self.client.reconcile(self.client.active()?)?;
        }
        self.install_changes(name, lose_result, changes).await
    }

    async fn retire(
        &mut self,
        live: &Installed,
        change: impl FnOnce(&mut DesiredState),
    ) -> Result<()> {
        let changes = self.change_desired(change)?;
        ensure!(
            matches!(changes.as_slice(), [BindingChange::Retire {resource, ..}] if *resource == live.resource)
        );
        for change in changes {
            self.client.bindings_mut()?.apply(change)?;
        }
        let result = self.await_result(live.resource, 2).await?;
        ensure!(
            matches!(result.outcome, Some(Outcome::Retired(_))) && result.version > live.version
        );
        Ok(())
    }

    async fn install_changes(
        &mut self,
        name: &str,
        lose_result: bool,
        mut changes: Vec<BindingChange>,
    ) -> Result<Installed> {
        ensure!(
            changes.len() == 1,
            "expected one cold preparation for {name}: {changes:?}"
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
            .with_context(|| format!("cold Native instance did not admit: {result:?}"))?;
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
            .context("Native ownership query did not return a successor proof")?;
        let event = self
            .client
            .carrier(generation)?
            .ownership(Some(proof))
            .context("ownership after fence")?;
        self.client.event(HostEvent::Native(event))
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
                format!("timed out awaiting Native resource {resource} revision {revision}")
            })?;
        let ready = self.client.bindings()?.live(resource).is_some();
        self.client.agent.observe_native_resource(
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
            .context("missing Native carrier")?;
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
                    std::num::NonZeroUsize::MIN,
                    |bindings, _, event, _| {
                        let bytes = bindings.control_payload(&event)?;
                        decode(bytes)
                    },
                )?;
                match turn {
                    udp::Turn::Observed(lost) => return Ok(lost),
                    udp::Turn::Closed(reason) => {
                        anyhow::bail!("Native RTC closed while losing result: {reason:?}")
                    }
                    udp::Turn::Idle(_) | udp::Turn::Yield | udp::Turn::Blocked => {
                        sleep(Duration::from_millis(1)).await;
                    }
                }
            }
        })
        .await
        .context("no protected Native evaluation to discard")?
    }

    async fn replay_retired(
        &mut self,
        intent: wire::ControlIntent,
        instance: wire::NativeRtpInstance,
    ) -> Result<wire::ControlResult> {
        let key = (intent.resource, intent.revision);
        let budget = datagram::MAX_CONTROL_BYTES;
        let generation = self.client.bindings()?.session().resource_generation.get();
        let bytes = datagram::encode_resource_request(
            &wire::ResourceRequest {
                generation,
                intent: Some(intent),
                attachment: Some(wire::resource_request::Attachment::Native(instance)),
            },
            budget,
        )
        .map_err(|error| anyhow!("encode retired Native intent: {error:?}"))?;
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
                    anyhow::bail!("Native catalog did not establish coverage: {problem:?}");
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
                    ensure!(seen_voice && seen_bytes, "complete Native catalog did not include the live publications");
                    return Ok(());
                }
                sleep(Duration::from_millis(1)).await;
            }
        }).await.context("Native catalog did not complete")?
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

fn pump_turns(turns: [udp::Turn<anyhow::Error>; 2], wake: &mut std::time::Instant) -> Result<bool> {
    let mut ready = false;
    for turn in turns {
        match turn {
            udp::Turn::Idle(Some(due)) => *wake = (*wake).min(due),
            udp::Turn::Idle(None) => {}
            udp::Turn::Blocked => {
                *wake = (*wake).min((Instant::now() + Duration::from_millis(1)).into_std());
            }
            udp::Turn::Yield => ready = true,
            udp::Turn::Observed(error) => return Err(error),
            udp::Turn::Closed(reason) => anyhow::bail!("Native RTC closed: {reason:?}"),
        }
    }
    Ok(ready)
}

async fn drive_idle(tx: &mut Peer, rx: &mut Peer) -> Result<()> {
    loop {
        let now = Instant::now();
        let mut wake = (now + Duration::from_secs(1)).into_std();
        let turns = [
            tx.client.turn(now, |_, _, _, _| None)?,
            rx.client.turn(now, |_, _, _, _| None)?,
        ];
        if pump_turns(turns, &mut wake)? {
            pulsebeam_runtime::task::yield_now().await;
        } else {
            wait_for_io(tx, rx, wake).await?;
        }
    }
}

async fn wait_for_io(tx: &Peer, rx: &Peer, wake: std::time::Instant) -> Result<()> {
    let tx = tx.client.carrier(tx.client.active()?)?;
    let rx = rx.client.carrier(rx.client.active()?)?;
    pulsebeam_runtime::select! {
        result = tx.socket.readable() => result?,
        result = rx.socket.readable() => result?,
        () = pulsebeam_runtime::time::sleep_until(wake.into()) => {},
    }
    Ok(())
}

async fn verify_record_fanout(
    tx: &mut Peer,
    rx: &mut Peer,
    source: &Installed,
    sink: &Installed,
    receiver: &super::DataReceiver,
    mode: DataDelivery,
) -> Result<Vec<u8>> {
    use pulsebeam_agent_core::{DataEvent, DataUpdate};
    ensure!(sink.publication == source.publication);
    ensure!(receiver.state().source_track_id.as_deref() == Some(source.publication.as_str()));
    let base = match mode {
        DataDelivery::Unreliable => 0_u32,
        DataDelivery::Latest => 0x4000_0000,
        DataDelivery::Reliable => 0x5000_0000,
    };
    let bytes: Vec<_> = (base..)
        .flat_map(u32::to_be_bytes)
        .take(MAX_BYTES)
        .collect();
    pulsebeam_runtime::try_join!(
        verify_byte_record(tx, rx, Some(source.scope), sink, mode, &bytes),
        async {
            let DataUpdate::Event { event } = receiver.next().await? else {
                anyhow::bail!("WebRTC DATA closed before Native delivery");
            };
            super::recipient_payload(&event, SOURCE, &source.publication, &bytes)?;
            ensure!(matches!(&event, DataEvent::Message {
                delivery, track_id, ..
            } if *delivery == mode && track_id == &source.name));
            tracing::info!(source = %source.publication, ?mode, bytes = bytes.len(), "EXERCISED Native DATA to WebRTC");
            receiver.close().await?;
            anyhow::Ok(())
        }
    )?;
    Ok(bytes)
}

async fn verify_webrtc_record(
    webrtc: &Agent,
    native: &mut Peer,
    peer: &mut Peer,
    previous: &Installed,
    mode: DataDelivery,
    mut bytes: Vec<u8>,
) -> Result<()> {
    // Distinguish the return from delayed Native traffic.
    bytes.reverse();
    let topic = format!("return-{}", previous.name);
    let reply = webrtc.data(topic.clone(), mode)?.publish()?;
    super::publisher_ready(&reply).await?;
    let participant_id = webrtc
        .snapshot()
        .participant_id
        .context("WebRTC participant")?;
    let state = reply.state();
    ensure!(state.track_id == topic && state.delivery == mode);
    let sink = native
        .subscribe_record(&participant_id, &topic, mode)
        .await?;
    ensure!(sink.publication != previous.publication);
    pulsebeam_runtime::try_join!(
        async {
            reply
                .send(bytes.to_vec())
                .await
                .context("WebRTC DATA return")
        },
        verify_byte_record(peer, native, None, &sink, mode, &bytes)
    )?;
    tracing::info!(source = %sink.publication, ?mode, bytes = bytes.len(), "EXERCISED WebRTC DATA to Native");
    native
        .retire(&sink, |desired| {
            desired.topics.subscribers.retain(|s| s.topic != sink.name);
        })
        .await?;
    reply.close()?;
    Ok(())
}

async fn verify_byte_record(
    tx: &mut Peer,
    rx: &mut Peer,
    native_source: Option<MediaScope>,
    sink: &Installed,
    mode: DataDelivery,
    bytes: &[u8],
) -> Result<()> {
    use message::{SendStep, Step as ReceiveStep};

    let at = Instant::now();
    let limit = Duration::from_secs(4);
    let origin: std::time::Instant = at.into();
    let mut sender = message::Sender::default();
    if native_source.is_some() {
        sender
            .enqueue(bytes.to_vec(), Duration::ZERO, limit)
            .map_err(|e| anyhow!("message admission: {e:?}"))?;
    }
    let mut receiver = rx
        .client
        .bindings()?
        .live(sink.resource)
        .filter(|live| {
            live.scope == sink.scope
                && live.admission.publication_id == sink.publication
                && live.preparation.receive_mode() == Some(mode)
        })
        .and_then(|live| {
            live.message_receiver(
                jitter::Limits::for_rtp(Duration::from_millis(60), 64, 64, 80_000)?,
                Duration::from_secs(2),
            )
        })
        .context("message subscription is not live")?;
    let mut sent = 0;
    let mut received = 0;
    let mut previous = None;
    let mut hole = None;
    let mut first_arrival = origin;
    let mut last_arrival = origin;
    let mut largest_spacing = Duration::ZERO;
    let mut max_dispatch_lag = Duration::ZERO;
    timeout(limit, async {
        const INTERVAL: Duration = Duration::from_millis(8);
        let mut next_fragment = Duration::ZERO;
        loop {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(at);
            // Pace from the original schedule. A late wake can catch up by
            // at most one eight-packet turn, never the entire record.
            next_fragment = next_fragment.max(elapsed.saturating_sub(INTERVAL * 7));
            while let Some(source) = native_source && next_fragment <= elapsed && sender.deadline().is_some() {
                match tx.client.bindings_mut()?.sender(source).submit_message(
                    now.into(),
                    elapsed,
                    &mut sender,
                ) {
                    Ok(SendStep::Admitted { .. }) => {
                        sent += 1;
                        next_fragment += INTERVAL;
                    }
                    Err(WriteError::WouldBlock) => {
                        next_fragment = elapsed + INTERVAL;
                        break;
                    }
                    other => anyhow::bail!("Native message submission: {other:?}; admitted {sent}"),
                }
            }
            let tx_turn = tx.client.turn(now, |_, _, _, _| None)?;
            let mut receiver_clock = elapsed;
            let rx_turn = rx.client.turn(now, |bindings, clock, event, _| {
                receiver_clock = clock.saturating_duration_since(origin);
                let primary = bindings.primary(&event)?;
                if primary.scope != sink.scope {
                    return None;
                }
                let packet = primary.packet;
                received += 1;
                if received == 1 {
                    first_arrival = packet.arrival;
                } else {
                    largest_spacing = largest_spacing.max(packet.arrival.saturating_duration_since(last_arrival));
                }
                last_arrival = last_arrival.max(packet.arrival);
                max_dispatch_lag = max_dispatch_lag.max(clock.saturating_duration_since(packet.arrival));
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
                    .map(|error| anyhow!("Native message input: {error:?}"))
            })?;
            let mut wake = origin + limit;
            let ready = pump_turns([tx_turn, rx_turn], &mut wake)?;
            ensure!(rx.client.bindings()?.authorizes(sink.scope));
            loop {
                match receiver
                    .poll(receiver_clock)
                    .map_err(|_| anyhow!("message clock regressed"))?
                {
                    ReceiveStep::Pending => break,
                    ReceiveStep::Progress(assembly) => {
                        let arrival_span = last_arrival.saturating_duration_since(first_arrival);
                        let since_last = receiver_clock.saturating_sub(last_arrival.saturating_duration_since(origin));
                        ensure!(
                            assembly.gap.is_none(),
                            "Native record gap {:?} at {receiver_clock:?}: admitted {sent}, received {received}, first jump {hole:?}, arrival span {arrival_span:?}, largest spacing {largest_spacing:?}, max dispatch lag {max_dispatch_lag:?}, since last {since_last:?}",
                            assembly.gap
                        );
                        if let Some(record) = assembly.record {
                            ensure!(
                                record.bytes == bytes,
                                "Native assembled different ByteRecord bytes"
                            );
                            tracing::info!(
                                source = %sink.publication, ?mode, received, ?elapsed, ?arrival_span,
                                ?largest_spacing, ?max_dispatch_lag, ?since_last, bytes = bytes.len(),
                                "EXERCISED complete Native ByteRecord"
                            );
                            return Ok(());
                        }
                    }
                    ReceiveStep::Failed => {
                        anyhow::bail!("Native record lost; admitted {sent}, received {received}")
                    }
                }
            }
            if ready {
                pulsebeam_runtime::task::yield_now().await;
                continue;
            }
            if sender.deadline().is_some() {
                wake = wake.min(origin + next_fragment);
            }
            if let Some(due) = receiver.deadline() {
                wake = wake.min(origin + due);
            }
            wait_for_io(tx, rx, wake).await?;
        }
    })
    .await
    .with_context(|| format!("cold Native ByteRecord did not reach the exact receiver binding: admitted {sent}, received {received}, first jump {hole:?}"))?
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
    // Leave room for the full-size slice below, but not a second one.
    for _ in 1..MEDIA_QUEUE_BYTES / limit {
        bindings
            .sender(scope)
            .submit(Instant::now().into(), packet.clone())?;
    }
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

async fn installed_publication(
    publication: &webrtc_peer::Publication,
    require_demand: bool,
) -> Result<pulsebeam_agent_core::ffi::PublicationState> {
    // Producer readiness alone does not mean the source is discoverable yet.
    publication.ready().await?;
    let updates = publication
        .updates()
        .map_err(|e| anyhow!("WebRTC publication observer: {e:?}"))?;
    loop {
        let state = publication.state();
        let admission = &state.admission;
        ensure!(
            admission.error.is_none() && admission.execution_error.is_none(),
            "WebRTC publisher: {admission:?}"
        );
        if admission.execution == super::PublicationExecution::Installed
            && (!require_demand || state.forwarding_requested)
        {
            return anyhow::Ok(state);
        }
        updates
            .next()
            .await
            .map_err(|e| anyhow!("WebRTC publication update: {e:?}"))?
            .context("WebRTC publisher closed")?;
    }
}

async fn subscribe_webrtc(
    webrtc: &Agent,
    native: &mut Peer,
    publication: &webrtc_peer::Publication,
    subscribe: impl FnOnce(&mut DesiredState, TrackSelector),
) -> Result<Installed> {
    let installed = installed_publication(publication, false).await?;
    let selector = TrackSelector {
        room: ROOM.into(),
        participant_id: webrtc
            .snapshot()
            .participant_id
            .context("WebRTC participant")?,
        track_id: installed.track_id.clone(),
    };
    let sink = native
        .install(&installed.track_id, false, |desired| {
            subscribe(desired, selector);
        })
        .await?;
    ensure!(installed.admission.publication_id.as_ref() == Some(&sink.publication));
    let active = installed_publication(publication, true).await?;
    ensure!(active.admission.publication_id == installed.admission.publication_id);
    Ok(sink)
}

pub(super) async fn verify_tcp_playback(webrtc: &Agent, receiver: &Agent) -> Result<()> {
    verify_webrtc_playback(webrtc, receiver, None).await?;
    // Only the IPv4 peer takes raw I420 input for AV1 encoding.
    let av1 = NativeAv1::start(receiver).await?;
    av1.play(receiver, webrtc).await?;
    av1.publication.close().await?;
    tracing::info!("EXERCISED WebRTC AV1 over IPv4 to IPv6 ICE-TCP");
    Ok(())
}

async fn verify_webrtc_playback(
    webrtc: &Agent,
    receiver: &Agent,
    mut native: Option<&mut Peer>,
) -> Result<()> {
    use webrtc_peer::{H264Frame, InputFrame, OpusFrame};

    let audio = webrtc.create_audio_input().await?;
    let voice = webrtc
        .audio("return-voice".into())?
        .publish(Default::default())?;
    let _voice_pipe = audio.pipe_to(&voice)?;
    let listen = if let Some(peer) = native.as_deref_mut() {
        Some(
            subscribe_webrtc(webrtc, peer, &voice, |desired, selector| {
                desired.audio.selected.push(selector);
            })
            .await?,
        )
    } else {
        None
    };
    let publisher = receiver.room(ROOM.into())?.participant(
        webrtc
            .snapshot()
            .participant_id
            .context("WebRTC participant")?,
    )?;
    let subscription = publisher.audio(voice.state().track_id)?.subscribe()?;
    let remote = subscription.observe(ReceiveMode::Decoded).await?;
    let active = installed_publication(&voice, true).await?;
    let id = active
        .admission
        .publication_id
        .context("missing Opus publication")?;
    ensure!(remote.source_track_id() == Some(id.as_str()));
    ensure!(listen.as_ref().is_none_or(|sink| sink.publication == id));
    let packet = quality_corpus_audio(QualityAudioSource::One)
        .frame(0)
        .context("missing return Opus")?
        .opus_packet;
    let frame = InputFrame::Opus {
        frame: OpusFrame {
            timestamp: 0,
            samples_per_channel: 960,
            payload: packet.to_vec(),
            audio_level: None,
            voice_activity: true,
        },
    };
    // Poll both receivers while submitting: decoded audio is a live stream.
    let (_, (), unit) = pulsebeam_runtime::try_join!(
        async { audio.submit(frame).await.context("submit Opus") },
        verify_webrtc_voice(&remote, QualityAudioSource::One),
        receive_sibling(native.as_deref_mut(), listen.as_ref())
    )?;
    subscription.close().await?;
    if let Some(unit) = unit {
        ensure!(unit.access == units::Access::Audio && unit.data == packet);
        let (expected, other) = decode_native_voice(
            QualityAudioSource::One,
            &unit.data,
            unit.rtp_time.context("Opus RTP time")?.try_into()?,
        )?;
        tracing::info!(source = %id, expected, other, "EXERCISED WebRTC Opus to Native PCM");
    }

    let video = webrtc.create_video_input(Default::default()).await?;
    let camera = webrtc
        .video("return-camera".into())?
        .publish(Default::default())?;
    let _camera_pipe = video.pipe_to(&camera)?;
    let screen = if let Some(peer) = native.as_deref_mut() {
        Some(
            subscribe_webrtc(webrtc, peer, &camera, |desired, selector| {
                desired.video.push(VideoSubscription {
                    slot: 0,
                    publication_id: String::new(),
                    selector: Some(selector),
                    decode_target: None,
                    height: 180,
                    min_height: 0,
                    min_fps: 0,
                    priority: 0,
                });
            })
            .await?,
        )
    } else {
        None
    };
    let installed = installed_publication(&camera, false).await?;
    let id = installed
        .admission
        .publication_id
        .context("missing H.264 publication")?;
    ensure!(screen.as_ref().is_none_or(|sink| sink.publication == id));
    let (subscription, remote) = observe_video(publisher.video(installed.track_id)?, &id).await?;
    let active = installed_publication(&camera, true).await?;
    ensure!(active.admission.publication_id.as_ref() == Some(&id));
    let corpus = quality_corpus_video(QualityVideoSource::One, QualityVideoLayer::P180);
    let reference = camera_reference(QualityVideoSource::One)?;
    let expected = reference.each_ref().map(Vec::as_slice);
    // Capture on the source cadence. Neither decoder nor the Native pump
    // should gate production of the next encoded picture.
    let feedback = video.feedback();
    let produce = async {
        let start = Instant::now();
        for index in 0..expected.len() {
            let sample = corpus.frame(index).context("missing return picture")?;
            if index != 0 {
                let interval = Duration::from_secs(1) / pulsebeam_testdata::QUALITY_VIDEO_FPS;
                pulsebeam_runtime::time::sleep_until(start + interval * u32::try_from(index)?)
                    .await;
            }
            let timestamp_us = video.capture_time_us().await?;
            let frame = InputFrame::H264 {
                frame: H264Frame {
                    timestamp_us,
                    width: 320,
                    height: 180,
                    keyframe: index == 0,
                    temporal_index: None,
                    base_layer_sync: false,
                    payload: sample.encoded.to_vec(),
                },
            };
            video.submit(frame).await.context("submit H.264")?;
            tracing::info!(source = %id, index, timestamp_us, "WebRTC H.264 submitted");
        }
        Ok(())
    };
    let decode = verify_webrtc_camera(&remote, &reference);
    let mut pictures = Vec::new();
    let receive = async {
        if let (Some(peer), Some(sink)) = (native.as_deref_mut(), screen.as_ref()) {
            let codec = bound_codec(peer, sink)?;
            ensure!(codec == units::Codec::H264);
            let mut reader = packet_client::Encoded::new(sink.scope, codec);
            for index in 0..expected.len() {
                let unit = receive_unit(peer, sink, codec, &mut reader).await?;
                tracing::info!(source = %id, index, first = unit.first_sequence, last = unit.last_sequence, "Native received H.264");
                pictures.push(unit);
            }
        }
        Ok(())
    };
    let exchange = async { pulsebeam_runtime::try_join!(produce, decode, receive) };
    let observe = async {
        use webrtc_peer::StreamUpdate;
        loop {
            match feedback.next().await {
                StreamUpdate::Value(update) => {
                    tracing::info!(source = %id, ?update, "WebRTC H.264 producer feedback");
                }
                StreamUpdate::Lagged { skipped } => {
                    tracing::warn!(source = %id, skipped, "WebRTC H.264 feedback lagged");
                }
                StreamUpdate::Closed => break,
            }
        }
    };
    let ((), webrtc_ticks, ()) = pulsebeam_runtime::select! {
        result = exchange => result?,
        () = observe => anyhow::bail!("WebRTC H.264 input closed during playback"),
    };
    subscription.close().await?;
    if let Some(sink) = &screen {
        verify_picture_pair(
            sink,
            "H264",
            pictures.as_slice().try_into()?,
            expected,
            webrtc_ticks,
        )?;
    }
    if let (Some(peer), Some(screen), Some(listen)) = (native, screen, listen) {
        // Settle each result before the ownership-loss check detaches the control reader.
        peer.retire(&screen, |desired| desired.video.clear())
            .await?;
        peer.retire(&listen, |desired| desired.audio.selected.clear())
            .await?;
    }
    camera.close().await?;
    voice.close().await?;
    Ok(())
}

async fn observe_video(
    track: webrtc_peer::RemoteVideoTrack,
    publication: &str,
) -> Result<(webrtc_peer::Subscription, RemoteMedia)> {
    let subscription = track.subscribe(VideoObservation {
        visible: true,
        priority: 1,
        ..Default::default()
    })?;
    let remote = subscription.observe(ReceiveMode::Decoded).await?;
    ensure!(remote.source_track_id() == Some(publication));
    Ok((subscription, remote))
}

struct NativeAv1 {
    input: webrtc_peer::ProducerInput,
    publication: webrtc_peer::Publication,
    _pipe: webrtc_peer::Pipe,
}

impl NativeAv1 {
    async fn start(webrtc: &Agent) -> Result<Self> {
        use pulsebeam_agent_core::ffi::{VideoCodec, VideoPublishOptions};
        let input = webrtc.create_video_input(Default::default()).await?;
        let publication = webrtc
            .video("return-screen".into())?
            .publish(VideoPublishOptions {
                codec: Some(VideoCodec::Av1),
                ..Default::default()
            })?;
        let _pipe = input.pipe_to(&publication)?;

        Ok(Self {
            input,
            publication,
            _pipe,
        })
    }

    async fn play(&self, webrtc: &Agent, receiver: &Agent) -> Result<([Vec<u8>; 2], u32)> {
        let installed = installed_publication(&self.publication, false).await?;
        let id = installed
            .admission
            .publication_id
            .context("missing AV1 publication")?;
        let format = installed
            .admission
            .effective_format
            .context("missing webrtc AV1 format")?;
        ensure!(format.mime_type == "video/av1" && format.clock_rate == 90_000);
        let publisher = webrtc
            .snapshot()
            .participant_id
            .context("WebRTC AV1 publisher")?;
        let track = receiver
            .room(ROOM.into())?
            .participant(publisher)?
            .video(installed.track_id)?;
        let (subscription, remote) = observe_video(track, &id).await?;
        let active = installed_publication(&self.publication, true).await?;
        ensure!(active.admission.publication_id.as_ref() == Some(&id));
        let levels = [180, 100];
        let produce = async {
            let start = Instant::now();
            let entry = self.submit(levels[0]).await?;
            pulsebeam_runtime::time::sleep_until(
                start + Duration::from_secs(1) / pulsebeam_testdata::QUALITY_VIDEO_FPS,
            )
            .await;
            let continuation = self.submit(levels[1]).await?;
            Ok([entry, continuation])
        };
        let (references, pictures) = pulsebeam_runtime::try_join!(produce, native_pair(&remote))?;
        subscription.close().await?;
        for ((reference, picture), level) in references.iter().zip(&pictures).zip(levels) {
            let error: usize = reference
                .iter()
                .zip(&picture.pixels)
                .map(|(a, b)| usize::from(a.abs_diff(*b)))
                .sum();
            ensure!(error <= reference.len() * 12, "AV1 luma error {error}");
            tracing::info!(source = %id, level, bytes = picture.pixels.len(), luma_error = error, "EXERCISED WebRTC AV1 to WebRTC I420");
        }
        let ticks = webrtc_spacing(&pictures)?;
        Ok((pictures.map(|p| p.pixels), ticks))
    }

    async fn submit(&self, level: u8) -> Result<Vec<u8>> {
        use webrtc_peer::{I420Frame, InputFrame};
        let input = &self.input;
        // Use textured blocks and a flat half to force fragmentation
        // and distinguish the lossy return from a blank or stale camera frame.
        const LUMA: usize = 320 * 180;
        let mut reference = vec![0u8; LUMA];
        for (i, pixel) in reference.iter_mut().enumerate() {
            let (x, y) = (i % 320, i / 320);
            *pixel = if x >= 160 {
                level
            } else {
                (32 + (x / 4 * 17 + y / 4 * 31) % 160).try_into()?
            };
        }
        let mut data = reference.clone();
        data.resize(LUMA * 3 / 2, 128);
        let timestamp_us = input.capture_time_us().await?;
        let frame = InputFrame::I420 {
            frame: I420Frame {
                width: 320,
                height: 180,
                timestamp_us,
                rotation_degrees: 0,
                data,
            },
        };
        input.submit(frame).await?;
        tracing::info!(level, timestamp_us, "WebRTC AV1 submitted");
        Ok(reference)
    }
}

async fn verify_av1(
    webrtc: &Agent,
    receiver: &Agent,
    native: &mut Peer,
    sibling: &Installed,
) -> Result<Av1Sequence> {
    let av1 = NativeAv1::start(webrtc).await?;
    let publication = av1.publication.clone();
    let screen = subscribe_webrtc(webrtc, native, &publication, |desired, selector| {
        desired.video.push(whole_screen(selector));
    })
    .await?;
    ensure!(
        screen.profile != sibling.profile
            && screen.publication != sibling.publication
            && screen.scope != sibling.scope
    );
    let codec = bound_codec(native, &screen)?;
    ensure!(codec == units::Codec::Av1);
    let read = async {
        let mut reader = packet_client::Encoded::new(screen.scope, codec);
        let first = receive_unit(native, &screen, codec, &mut reader).await?;
        let second = receive_unit(native, &screen, codec, &mut reader).await?;
        Ok([first, second])
    };
    let (pictures, (pixels, webrtc_ticks)) =
        pulsebeam_runtime::try_join!(read, av1.play(webrtc, receiver))?;
    ensure!(publication.state().admission.publication_id.as_ref() == Some(&screen.publication));
    let [entry, next] = &pictures;
    ensure!(
        entry.first_sequence < entry.last_sequence,
        "expected fragmented AV1"
    );
    let (units::Dependency::Parsed(first), units::Dependency::Parsed(second)) =
        (&entry.dependency, &next.dependency)
    else {
        anyhow::bail!("AV1 picture lacks a parsed dependency descriptor");
    };
    ensure!(
        first.start_of_frame
            && first.attached_structure.is_some()
            && first.frame_dependencies.frame_diffs.is_empty()
    );
    ensure!(
        second.start_of_frame
            && second.frame_number == first.frame_number.wrapping_add(1)
            && second.frame_dependencies.frame_diffs.as_slice() == [1],
        "unexpected AV1 continuation: {second:?}"
    );
    verify_av1_pixels(&screen, &pictures, &pixels, webrtc_ticks)?;
    native
        .retire(&screen, |desired| desired.video.retain(|v| v.slot != 1))
        .await?;
    ensure!(
        native
            .client
            .bindings()?
            .live(sibling.resource)
            .is_some_and(|live| live.scope == sibling.scope)
    );
    publication.close().await?;
    Ok(Av1Sequence {
        source: screen.publication,
        scope: screen.scope,
        encoded: pictures.map(|picture| picture.data),
        pixels,
    })
}

// Whole AV1 has no selectable height without verified targets.
fn whole_screen(selector: TrackSelector) -> VideoSubscription {
    VideoSubscription {
        slot: 1,
        publication_id: String::new(),
        selector: Some(selector),
        decode_target: None,
        height: 0,
        min_height: 0,
        min_fps: 0,
        priority: 0,
    }
}

struct Av1Sequence {
    scope: MediaScope,
    source: String,
    encoded: [Vec<u8>; 2],
    pixels: [Vec<u8>; 2],
}

fn verify_av1_pixels(
    sink: &Installed,
    pictures: &[units::Unit<MediaScope>; 2],
    pixels: &[Vec<u8>; 2],
    webrtc_ticks: u32,
) -> Result<()> {
    let [entry, next] = pictures;
    ensure!(matches!(
        entry.framing,
        units::Framing::Av1 {
            new_sequence: true,
            sequence_header: Some(_),
            end_of_picture: true,
            ..
        }
    ));
    ensure!(matches!(
        next.framing,
        units::Framing::Av1 {
            new_sequence: false,
            end_of_picture: true,
            ..
        }
    ));
    verify_picture_pair(
        sink,
        "AV1",
        pictures,
        pixels.each_ref().map(Vec::as_slice),
        webrtc_ticks,
    )
}

fn verify_picture_pair(
    sink: &Installed,
    codec: &str,
    pictures: &[units::Unit<MediaScope>; 2],
    pixels: [&[u8]; 2],
    webrtc_ticks: u32,
) -> Result<()> {
    let [entry, next] = pictures;
    ensure!(
        entry.access == units::Access::IndependentVideo
            && next.access == units::Access::DependentVideo
    );
    ensure!(entry.last_sequence.checked_add(1) == Some(next.first_sequence));
    // Endpoints can choose different RTP offsets, never different sample intervals.
    let native_ticks = next
        .rtp_time
        .context("continuation RTP time")?
        .checked_sub(entry.rtp_time.context("entry RTP time")?);
    ensure!(
        native_ticks == Some(u64::from(webrtc_ticks)),
        "{codec} spacing differs: WebRTC {webrtc_ticks}, Native {native_ticks:?}"
    );
    tracing::info!(source = %sink.publication, codec, webrtc_ticks, "EXERCISED equal WebRTC and Native video spacing");
    let mut decoder = picture_decoder(codec)?;
    for (index, (unit, expected)) in pictures.iter().zip(pixels).enumerate() {
        let extended = unit.rtp_time.context("video RTP time")?;
        let timestamp = u32::try_from(extended & u64::from(u32::MAX))?;
        let picture = decode_frame(&mut decoder, &unit.data, timestamp, index == 0)?;
        ensure!(
            picture.buffer.as_bytes() == expected,
            "{codec} pixels differ at {index}"
        );
        tracing::info!(source = %sink.publication, index, first = unit.first_sequence, last = unit.last_sequence,
            encoded = unit.data.len(), bytes = expected.len(), extended, codec, "EXERCISED video to WebRTC and Native I420");
    }
    ensure!(decoder.release() == 0);
    Ok(())
}

async fn verify_native_av1(
    http: &reqwest::Client,
    endpoint: &str,
    webrtc: &Agent,
    rx: &mut Peer,
    sequence: Av1Sequence,
) -> Result<()> {
    const NAME: &str = "native-av1";
    const TRACK: &str = "screen";
    let mut tx = Peer::join(
        http,
        endpoint,
        NAME,
        Family::V4,
        JoinCheck::Ordinary,
        Client::offer(wire::CodecFormat::stock("video/av1").context("stock AV1")?),
    )
    .await?;
    tx.await_ownership().await?;
    let source = tx.publish_video(TRACK).await?;
    ensure!(source.publication != sequence.source);
    ensure!(bound_codec(&tx, &source)? == units::Codec::Av1);
    let sink = rx
        .install(TRACK, false, |desired| {
            desired.video.push(whole_screen(TrackSelector {
                room: ROOM.into(),
                participant_id: NAME.into(),
                track_id: TRACK.into(),
            }));
        })
        .await?;
    ensure!(sink.publication == source.publication && sink.scope != sequence.scope);
    let codec = bound_codec(rx, &sink)?;
    ensure!(codec == units::Codec::Av1);
    let track = webrtc
        .room(ROOM.into())?
        .participant(NAME.into())?
        .video(TRACK.into())?;
    let (subscription, remote) = observe_video(track, &source.publication).await?;

    let mut reader = packet_client::Encoded::whole(sink.scope, codec);
    let mut pictures = Vec::new();
    let mut native_times = [0; 2];
    let inputs = sequence.encoded.iter().zip(&sequence.pixels);
    for (index, ((encoded, expected), timestamp)) in inputs.zip(&mut native_times).enumerate() {
        let sent = submit_whole_av1(&mut tx, source.scope, encoded, index == 0)?;
        let read = async {
            pulsebeam_runtime::try_join!(
                native_pixels(&remote),
                receive_unit(rx, &sink, codec, &mut reader)
            )
        };
        let (frame, unit) = pulsebeam_runtime::select! {
            result = read => result?,
            lost = tx.await_update(|update| match update {
                Update::Resource(result)
                    if result.resource == source.resource
                        && !matches!(result.outcome, Some(Outcome::Live(_))) => Some(result),
                _ => None,
            }) => anyhow::bail!("Native AV1 fanout incomplete: {lost:?}"),
        };
        ensure!(
            frame.pixels == *expected,
            "WebRTC decoded different Native AV1 pixels at {index}"
        );
        *timestamp = frame.timestamp;
        ensure!(unit.data == *encoded && matches!(unit.dependency, units::Dependency::Absent));
        ensure!(unit.last_sequence.checked_sub(unit.first_sequence) == Some(sent - 1));
        pictures.push(unit);
    }
    let pictures: &[_; 2] = pictures.as_slice().try_into()?;
    let [entry, next] = pictures;
    ensure!(entry.rtp_time.and_then(|t| t.checked_add(3000)) == next.rtp_time);
    verify_av1_pixels(
        &sink,
        pictures,
        &sequence.pixels,
        native_times[1].wrapping_sub(native_times[0]),
    )?;
    rx.retire(&sink, |desired| desired.video.retain(|v| v.slot != 1))
        .await?;
    subscription.close().await?;
    tx.client.leave(http).await?;
    Ok(())
}

fn submit_whole_av1(tx: &mut Peer, scope: MediaScope, encoded: &[u8], entry: bool) -> Result<u64> {
    use pulsebeam_agent_native::media::{PacketBudget, av1};
    // Start a distinct whole-source publication, not a replay of the
    // negotiated PT, sequence, time or extensions of the WebRTC sender.
    let budget = tx
        .client
        .bindings_mut()?
        .sender(scope)
        .payload_budget(&[])
        .and_then(PacketBudget::new)
        .context("Native AV1 packet budget")?;
    // Cross the publisher's RTP timestamp wrap in one 30 fps sample.
    let timestamp = if entry { u32::MAX - 1499 } else { 1500 };
    let packets = av1::packetize(budget, 0, timestamp, entry, true, encoded)
        .map_err(|e| anyhow!("Native AV1 packetization: {e:?}"))?;
    let mut sent = 0;
    for packet in packets {
        tx.client.bindings_mut()?.sender(scope).submit(
            Instant::now().into(),
            RtpPayload {
                timestamp: packet.timestamp,
                marker: packet.marker,
                payload: packet.payload.into(),
                extensions: vec![],
            },
        )?;
        sent += 1;
    }
    ensure!(sent > 0 && (!entry || sent > 1));
    Ok(sent)
}

fn decode_native_voice(
    source: QualityAudioSource,
    payload: &[u8],
    timestamp: u32,
) -> Result<(f64, f64)> {
    let pcm = pulsebeam_rtc_simulation::decode_stock_opus(payload, timestamp);
    ensure!(pcm.len() == 960);
    let (expected, other) = source.tone_energies(&pcm);
    ensure!(
        expected >= 1.0e9 && expected >= 2.0 * other,
        "wrong Native tone for {source:?}: {expected} vs {other}"
    );
    Ok((expected, other))
}

fn picture_decoder(codec: &str) -> Result<pulsebeam_rtc_simulation::OwnedVideoDecoder> {
    use pulsebeam_rtc_simulation::{Environment, VideoCodecFormat, VideoDecoderFactoryHandle};
    let env = Environment::builder()
        .build()
        .context("decoder environment")?;
    let factory = VideoDecoderFactoryHandle::builtin().context("decoder factory")?;
    factory
        .create_decoder(&env, &VideoCodecFormat::new(codec))
        .with_context(|| format!("{codec} decoder"))
}

fn decode_frame(
    decoder: &mut pulsebeam_rtc_simulation::OwnedVideoDecoder,
    data: &[u8],
    timestamp: u32,
    entry: bool,
) -> Result<pulsebeam_rtc_simulation::VideoFrame> {
    let (picture, status) = decoder
        .decode(data, timestamp, entry)
        .context("Native camera decode")?;
    ensure!(status >= 0);
    ensure!((picture.width, picture.height, picture.rtp_timestamp) == (320, 180, timestamp));
    Ok(picture)
}

fn camera_reference(source: QualityVideoSource) -> Result<[Vec<u8>; 2]> {
    let corpus = quality_corpus_video(source, QualityVideoLayer::P180);
    let decoded = corpus.decode_reference()?;
    let frame = |index| {
        corpus
            .reference_frame(&decoded, index)
            .context("missing camera reference")
    };
    let pair = [frame(0)?.to_vec(), frame(1)?.to_vec()];
    ensure!(pair[0] != pair[1]);
    Ok(pair)
}

async fn receive_sibling(
    peer: Option<&mut Peer>,
    sink: Option<&Installed>,
) -> Result<Option<units::Unit<MediaScope>>> {
    match (peer, sink) {
        (Some(peer), Some(sink)) => receive_native_unit(peer, sink).await.map(Some),
        (None, None) => Ok(None),
        _ => anyhow::bail!("missing Native sibling binding"),
    }
}

async fn receive_native_unit(
    native: &mut Peer,
    sink: &Installed,
) -> Result<units::Unit<MediaScope>> {
    let codec = bound_codec(native, sink)?;
    receive_unit(
        native,
        sink,
        codec,
        &mut packet_client::Encoded::new(sink.scope, codec),
    )
    .await
}

fn bound_codec(native: &Peer, binding: &Installed) -> Result<units::Codec> {
    use pulsebeam_rtc::CodecProfile;
    let live = native
        .client
        .bindings()?
        .live(binding.resource)
        .context("Native binding retired")?;
    ensure!(live.scope == binding.scope && live.admission.publication_id == binding.publication);
    let codec = match live.rtp.codec.parameters.profile() {
        Some(CodecProfile::Opus) => units::Codec::Opus,
        Some(CodecProfile::H264 {
            packetization_mode: 1,
            ..
        }) => units::Codec::H264,
        Some(CodecProfile::Av1 { profile: 0, .. }) => units::Codec::Av1,
        other => anyhow::bail!("unexpected Native profile: {other:?}"),
    };
    tracing::info!(source = %binding.publication, negotiated = ?live.rtp.codec, "Native binding");
    Ok(codec)
}

async fn receive_unit(
    native: &mut Peer,
    sink: &Installed,
    codec: units::Codec,
    reader: &mut packet_client::Encoded,
) -> Result<units::Unit<MediaScope>> {
    loop {
        let now = Instant::now();
        if let Some(error) = native.client.drive(now, |bindings, at, event, _| {
            let primary = bindings.primary(&event)?;
            (primary.scope == sink.scope
                && !matches!(reader.ordered.push(at, &primary), jitter::Push::Queued))
            .then(|| anyhow!("return {codec:?} jitter refusal"))
        })? {
            return Err(error);
        }
        if let Some(event) = reader
            .poll(Instant::now().into())
            .map_err(anyhow::Error::msg)?
        {
            let units::Event::Unit(unit) = event else {
                anyhow::bail!("return discontinuity: {event:?}");
            };
            ensure!(unit.source == sink.scope && unit.codec == codec);
            return Ok(unit);
        }
        sleep(Duration::from_millis(1)).await;
    }
}

async fn native_frame(remote: &RemoteMedia) -> Result<RemoteFrame> {
    loop {
        match remote.next().await {
            MediaStreamUpdate::Track { .. } => continue,
            MediaStreamUpdate::Frame { frame } => return Ok(frame),
            other => anyhow::bail!("WebRTC lost media before decode: {other:?}"),
        }
    }
}

async fn verify_webrtc_voice(remote: &RemoteMedia, source: QualityAudioSource) -> Result<()> {
    timeout(Duration::from_secs(4), async {
        loop {
            let OutputFrame::Pcm {
                sample_rate_hz,
                channels,
                samples,
            } = native_frame(remote).await?.frame
            else {
                anyhow::bail!("WebRTC voice did not decode to PCM");
            };
            ensure!(
                sample_rate_hz == 48_000 && channels == 1 && samples.len() == 480,
                "unexpected webrtc playout: {sample_rate_hz} Hz, {channels} channels, {} samples",
                samples.len()
            );
            let (expected, other) = source.tone_energies(&samples);
            if expected < 1.0e9 && other < 1.0e9 {
                continue;
            }
            ensure!(
                expected >= 2.0 * other,
                "WebRTC decoded the wrong {source:?} tone: {expected} vs {other}"
            );
            tracing::info!(
                source = ?remote.source_track_id(),
                generation = remote.generation(),
                tone = ?source, expected, other, "EXERCISED Opus to WebRTC PCM"
            );
            return Ok(());
        }
    })
    .await
    .with_context(|| format!("WebRTC did not decode the {source:?} tone"))?
}

struct WebRtcPicture {
    timestamp: u32,
    pixels: Vec<u8>,
}

async fn native_pixels(remote: &RemoteMedia) -> Result<WebRtcPicture> {
    let decoded = native_frame(remote).await?;
    let OutputFrame::I420 { frame } = decoded.frame else {
        anyhow::bail!("WebRTC video did not decode to I420");
    };
    ensure!((frame.width, frame.height) == (320, 180));
    ensure!(frame.data.len() == 320 * 180 * 3 / 2);
    Ok(WebRtcPicture {
        timestamp: decoded
            .metadata
            .rtp_timestamp
            .context("missing decoded RTP timestamp")?,
        pixels: frame.data,
    })
}

async fn native_pair(remote: &RemoteMedia) -> Result<[WebRtcPicture; 2]> {
    Ok([native_pixels(remote).await?, native_pixels(remote).await?])
}

fn webrtc_spacing(pictures: &[WebRtcPicture; 2]) -> Result<u32> {
    let ticks = pictures[1].timestamp.wrapping_sub(pictures[0].timestamp);
    ensure!((1..1 << 31).contains(&ticks), "non-advancing WebRTC video");
    Ok(ticks)
}

async fn verify_webrtc_camera(remote: &RemoteMedia, reference: &[Vec<u8>; 2]) -> Result<u32> {
    let pictures = timeout(Duration::from_secs(4), native_pair(remote))
        .await
        .context("WebRTC did not decode the H.264 pair")??;
    for (picture, expected) in pictures.iter().zip(reference) {
        ensure!(picture.pixels == *expected, "wrong WebRTC camera pixels");
        tracing::info!(
            source = ?remote.source_track_id(),
            generation = remote.generation(),
            bytes = picture.pixels.len(),
            timestamp = picture.timestamp,
            "EXERCISED H.264 to WebRTC I420"
        );
    }
    webrtc_spacing(&pictures)
}

async fn verify_video(
    tx: &mut Peer,
    rx: &mut Peer,
    source: MediaScope,
    sink: MediaScope,
    reference: &[Vec<u8>; 2],
) -> Result<()> {
    use pulsebeam_agent_native::media::{PacketBudget, descriptor};
    let corpus = quality_corpus_video(QualityVideoSource::Zero, QualityVideoLayer::P180);
    let budget = PacketBudget::new(960).context("video payload budget")?;
    let mut ordered = packet_client::Ordered::new(sink);
    let mut pictures = packet_client::Pictures::new(sink);
    let mut writer = descriptor::Publisher::new(u16::MAX);
    let mut sequence = 0;
    let mut received_pictures = Vec::new();
    let mut first_frame = None;
    let deadline = Instant::now() + Duration::from_secs(4);
    for index in 0..2 {
        let entry = index == 0;
        let frame = corpus.frame(index).context("missing H264 sample")?;
        let mut packets = packet_client::h264_frame(
            &mut writer,
            sequence,
            budget,
            9000 + u32::try_from(frame.rtp_timestamp)?,
            entry,
            frame.encoded.to_vec(),
        )
        .map_err(anyhow::Error::msg)?;
        let mut pending = None;
        let mut submitted = 0;
        let mut received = 0;
        let mut first_arrival = None;
        let mut arrival_span = Duration::ZERO;
        let mut max_event_lag = Duration::ZERO;
        let mut max_pump_gap = Duration::ZERO;
        let mut last_pump = Instant::now();
        let mut releases = 0;
        let mut timestamp = None;
        let pump = async {
            loop {
                let tx_turn = tx.client.turn(Instant::now(), |_, _, _, _| None)?;
                let mut progressed = false;
                // The encoder supplied one AU. Let the transport pace the burst
                // instead of requiring a task reschedule between every fragment.
                for _ in 0..8 {
                    let packet = match pending.take() {
                        Some(packet) => packet,
                        None => match packets
                            .next()
                            .transpose()
                            .map_err(|error| anyhow!("DD encode: {error:?}"))?
                        {
                            Some(packet) => packet,
                            None => break,
                        },
                    };
                    let sender = tx.client.bindings_mut()?.sender(source);
                    ensure!(
                        sender
                            .payload_budget(&packet.extensions)
                            .is_some_and(|n| n >= packet.payload.len())
                    );
                    if let Err(rejected) = sender.submit(Instant::now().into(), packet) {
                        ensure!(
                            rejected.reason == WriteError::WouldBlock,
                            "Native video: {:?}",
                            rejected.reason
                        );
                        pending = Some(rejected.packet);
                        break;
                    }
                    submitted += 1;
                    sequence += 1;
                    progressed = true;
                }
                let now = Instant::now();
                max_pump_gap = max_pump_gap.max(now.saturating_duration_since(last_pump));
                last_pump = now;
                let mut at = now.into();
                let rx_turn = rx.client.turn(now, |bindings, clock, event, _| {
                    at = clock;
                    let primary = bindings.primary(&event)?;
                    if primary.scope != sink {
                        return None;
                    }
                    received += 1;
                    let arrival = primary.packet.arrival;
                    let first = *first_arrival.get_or_insert(arrival);
                    arrival_span = arrival_span.max(arrival.saturating_duration_since(first));
                    max_event_lag = max_event_lag.max(at.saturating_duration_since(arrival));
                    let time = primary.packet.header.timestamp;
                    if *timestamp.get_or_insert(time) != time {
                        return Some(anyhow!("Native picture crossed RTP timestamps"));
                    }
                    progressed = true;
                    (!matches!(ordered.push(at, &primary), jitter::Push::Queued))
                        .then(|| anyhow!("Native video primary rejected by jitter"))
                })?;
                let mut wake = deadline.into_std();
                progressed |= pump_turns([tx_turn, rx_turn], &mut wake)?;
                // No new input during this drain: at most one bounded jitter queue.
                loop {
                    let released = ordered
                        .poll(at)
                        .map_err(|_| anyhow!("jitter clock regressed"))?;
                    let ready = released.is_some();
                    progressed |= ready;
                    releases += usize::from(ready);
                    if let Some((dd, unit)) = pictures
                        .poll(at, released)
                        .map_err(|reason| {
                            let age = first_arrival.map(|start| at.saturating_duration_since(start));
                            anyhow!("Native picture: {reason:?}; submitted={submitted} received={received} releases={releases} age={age:?} arrival_span={arrival_span:?} max_event_lag={max_event_lag:?} max_pump_gap={max_pump_gap:?}")
                        })?
                    {
                        ensure!(pending.is_none() && packets.next().is_none());
                        if entry {
                            ensure!(dd.attached_structure.is_some() && dd.frame_dependencies.frame_diffs.is_empty());
                            first_frame = Some(dd.frame_number);
                        } else {
                            ensure!(first_frame == Some(dd.frame_number.wrapping_sub(1)));
                            ensure!(dd.frame_dependencies.frame_diffs.as_slice() == [1]);
                        }
                        ensure!(unit.flags.idr() == entry);
                        ensure!(!entry || (unit.flags.sps() && unit.flags.pps()));
                        // Compare every NAL, independent of three vs four byte Annex B delimiters.
                        let canonical = pulsebeam_agent_native::h264::Packetizer::new(960);
                        ensure!(canonical.packetize(&unit.data) == canonical.packetize(frame.encoded));
                        received_pictures.push((timestamp.context("Native picture time")?, unit.data));
                        tracing::info!(?sink, index, submitted, received, ?arrival_span, ?max_event_lag, ?max_pump_gap, "Native H.264 picture assembled");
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
                wait_for_io(tx, rx, wake).await?;
            }
        };
        pulsebeam_runtime::time::timeout_at(deadline, pump)
            .await
            .with_context(|| format!("Native DD picture {index} did not reach the receiver"))??;
    }
    ensure!(writer.next_frame() == 1);
    let [(first, _), (second, _)] = received_pictures.as_slice() else {
        anyhow::bail!("missing Native picture");
    };
    ensure!(second.wrapping_sub(*first) == 3000);
    let mut decoder = picture_decoder("H264")?;
    for (index, ((timestamp, data), expected)) in
        received_pictures.iter().zip(reference).enumerate()
    {
        let picture = decode_frame(&mut decoder, data, *timestamp, index == 0)?;
        ensure!(
            picture.buffer.as_bytes() == expected,
            "wrong Native camera pixels at {index}"
        );
        tracing::info!(
            ?sink,
            index,
            bytes = expected.len(),
            "EXERCISED Native H.264 to Native I420"
        );
    }
    ensure!(decoder.release() == 0);
    Ok(())
}

async fn verify_opus(
    tx: &mut Peer,
    rx: &mut Peer,
    source: &Installed,
    sink: &Installed,
) -> Result<()> {
    const SAMPLE: u32 = 960;
    const START: u32 = u32::MAX - 3 * SAMPLE;
    let corpus = quality_corpus_audio(QualityAudioSource::Zero);
    let sample = |index| {
        corpus
            .frame(index)
            .map(|frame| frame.opus_packet)
            .context("missing Opus sample")
    };
    let active = sample(0)?;
    let dtx = sample(149)?;
    let restart = sample(150)?;
    ensure!(dtx.len() == 1 && restart != active);
    let mut ordered = packet_client::Ordered::new(sink.scope);
    timeout(Duration::from_secs(4), async {
        let seed = RtpPayload {
            timestamp: START,
            marker: true,
            payload: [active, restart].concat().into(),
            extensions: Vec::new(),
        };
        let sender = tx.client.bindings_mut()?.sender(source.scope);
        let limit = sender.payload_budget(&[]).context("no raw budget")?;
        let cap = MAX_CLIENT_RTP_BYTES - limit + active.len();
        let suffix = sender
            .with_udp_limit(cap)
            .submit_slice(Instant::now().into(), seed)?
            .context("slice must return the second sample")?;
        ensure!(suffix.payload == restart && suffix.marker && suffix.timestamp == START);

        // Echo the first packet, then suppress two silent sample intervals.
        // Only the marked restart crosses the publisher's timestamp wrap.
        let mut origin = None;
        for (index, (slot, payload, marker)) in [
            (0, active, false),
            (1, active, false),
            (2, dtx, false),
            (5, restart, true),
        ].into_iter().enumerate() {
            let (packet, timestamp) = loop {
                let now = Instant::now();
                tx.client.drive(now, |_, _, _, _| None::<()>)?;
                let mut receiver_clock = now.into();
                let rejected = rx.client.drive(now, |bindings, at, event, _| {
                    receiver_clock = at;
                    let primary = bindings.primary(&event)?;
                    (primary.scope == sink.scope
                        && !matches!(ordered.push(at, &primary), jitter::Push::Queued))
                        .then(|| anyhow!("Native Opus jitter refusal"))
                })?;
                if let Some(error) = rejected {
                    return Err(error);
                }
                match ordered.poll(receiver_clock).map_err(|_| anyhow!("jitter clock regressed"))? {
                    Some(jitter::Output::Packet { input, timestamp, .. }) => {
                        break (input.packet, timestamp.context("ambiguous Opus time")?);
                    }
                    Some(jitter::Output::Gap { sequence, .. }) => anyhow::bail!("Opus gap {sequence:?}"),
                    None => sleep(Duration::from_millis(1)).await,
                }
            };
            let projected = packet.forward_payload();
            ensure!(packet.header.ssrc == sink.instance.primary);
            ensure!(projected.payload == payload && projected.extensions.is_empty());
            ensure!(projected.marker == marker, "Opus marker at slot {slot}");
            let (position, start) = *origin.get_or_insert((packet.position, timestamp));
            ensure!(packet.position == position + u64::try_from(index)?);
            ensure!(timestamp == start + u64::from(slot * SAMPLE));
            if index == 0 {
                let (expected, other) = decode_native_voice(QualityAudioSource::Zero, &packet.payload, packet.header.timestamp)?;
                tracing::info!(source = %sink.publication, expected, other, "EXERCISED Native Opus to Native PCM");
                let at = Instant::now().into();
                packet_client::forward(
                    tx.client.bindings_mut()?.sender(source.scope),
                    at,
                    &packet,
                    START.wrapping_add(SAMPLE),
                )?;
                tx.client.bindings_mut()?.sender(source.scope).submit(at, RtpPayload {
                    timestamp: START.wrapping_add(2 * SAMPLE),
                    marker: false,
                    payload: bytes::Bytes::from_static(dtx),
                    extensions: Vec::new(),
                })?;
                tx.client.bindings_mut()?.sender(source.scope).submit(at, RtpPayload {
                    timestamp: START.wrapping_add(5 * SAMPLE),
                    ..suffix.clone()
                })?;
            } else if marker {
                let (expected, other) = decode_native_voice(QualityAudioSource::Zero, &packet.payload, packet.header.timestamp)?;
                tracing::info!(source = %sink.publication, expected, other, position = packet.position, timestamp, "EXERCISED Native Opus DTX restart");
            }
        }
        Ok(())
    })
    .await
    .context("Native Opus sequence did not reach the exact receiver binding")?
}
