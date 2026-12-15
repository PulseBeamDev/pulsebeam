use super::*;
use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
use pulsebeam_proto::native_lite::{Direction, WebResourceBootstrap};
use wire::{
    control_intent::Action,
    control_result::Outcome,
    datagram::{self, MAX_CONTROL_BYTES},
    resource_request::Attachment,
};

pub(super) struct Resources {
    bootstrap: WebResourceBootstrap,
    bindings: std::collections::BTreeMap<u64, u64>,
    request: Option<(u64, u64, Vec<u8>)>,
    lookup: u64,
}

impl Resources {
    pub(super) fn new(bootstrap: WebResourceBootstrap) -> Self {
        Self {
            bootstrap,
            bindings: Default::default(),
            request: None,
            lookup: 0,
        }
    }
}

impl WirePeer {
    async fn exchange<T>(
        &mut self,
        request: &[u8],
        mut accept: impl FnMut(&[u8]) -> anyhow::Result<Option<T>>,
    ) -> anyhow::Result<T> {
        let client = SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES).unwrap();
        let edge = SctpResourceRtp::new(ResourceSender::Edge, MAX_CONTROL_BYTES).unwrap();
        loop {
            let packet = client
                .packet(self.sequence, 0, request)
                .context("control RTP packet")?;
            self.sequence = self.sequence.wrapping_add(1);
            anyhow::ensure!(
                self.session
                    .send(self.control, DataChannelMessage::binary(packet))?
                    == DataChannelSendResult::Sent
            );
            let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
            while tokio::time::Instant::now() < deadline {
                while let Some(event) = self.session.try_channel_event(self.control)? {
                    let DataChannelEvent::Message(message) = event else {
                        continue;
                    };
                    anyhow::ensure!(message.kind == DataChannelMessageKind::Binary);
                    let payload = edge
                        .payload(&message.bytes)
                        .context("protected control RTP")?;
                    if let Some(result) = accept(payload)? {
                        return Ok(result);
                    }
                }
                anyhow::ensure!(
                    self.session.channel_state(self.control)? == DataChannelState::Open
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    pub(super) async fn current_ownership(
        &mut self,
        require_successor: bool,
    ) -> anyhow::Result<wire::ControlOwnershipResult> {
        let request = datagram::encode_ownership_request(
            &wire::ControlOwnershipRequest { request: 1 },
            MAX_CONTROL_BYTES,
        )
        .map_err(|err| anyhow::anyhow!("ownership request: {err:?}"))?;
        tokio::time::timeout(
            Duration::from_secs(1),
            self.exchange(&request, |payload| {
                let Ok(result) = datagram::decode_ownership_result(payload, MAX_CONTROL_BYTES)
                else {
                    return Ok(None);
                };
                anyhow::ensure!(result.closed.is_none(), "terminal ownership result");
                Ok((result.request == 1
                    && result.authorization.is_some()
                    && (!require_successor || result.successor.is_some()))
                .then_some(result))
            }),
        )
        .await
        .context("ownership result deadline")?
    }

    pub(super) async fn lookup_video(
        &mut self,
        room: &str,
        publisher: &str,
        label: &str,
        publication: &str,
    ) -> anyhow::Result<()> {
        use wire::control_source_lookup_result::Outcome as Lookup;
        let source = wire::LogicalSourceAddress {
            room: room.into(),
            participant_id: publisher.into(),
            kind: wire::TrackKind::Video.into(),
            track_id: label.into(),
        };
        loop {
            let web = self.resources.as_mut().context("Web control")?;
            web.lookup = web.lookup.checked_add(1).context("lookup space")?;
            let request = wire::ControlSourceLookupRequest {
                request: web.lookup,
                grant_revision: 1,
                source: Some(source.clone()),
            };
            let bytes = datagram::encode_source_lookup_request(&request, MAX_CONTROL_BYTES)
                .map_err(|err| anyhow::anyhow!("lookup: {err:?}"))?;
            let result = self
                .exchange(&bytes, |payload| {
                    Ok(
                        datagram::decode_source_lookup_result(payload, MAX_CONTROL_BYTES)
                            .ok()
                            .filter(|r| {
                                r.request == request.request
                                    && r.grant_revision == request.grant_revision
                            }),
                    )
                })
                .await?;
            match result.outcome {
                Some(Lookup::Track(track)) => {
                    anyhow::ensure!(
                        validation::matches_source_address(&track, &source)
                            && track.publication_id == publication,
                        "unexpected source {track:?}"
                    );
                    return Ok(());
                }
                Some(Lookup::Absent(true)) => tokio::time::sleep(Duration::from_millis(100)).await,
                other => anyhow::bail!("lookup refused: {other:?}"),
            }
        }
    }

    pub(super) fn desire(
        &mut self,
        key: u64,
        revision: u64,
        spec: Option<&wire::ResourceSpec>,
    ) -> anyhow::Result<()> {
        let web = self.resources.as_mut().context("Web control")?;
        let resource = datagram::WEB_RESOURCE_KEY_BIT | key;
        let binding_id = web.bindings.contains_key(&resource).then_some(resource);
        let (action, attachment) = if let Some(spec) = spec {
            use wire::{
                publication_spec::Kind, resource_spec::Declaration, track_binding::Transport,
            };
            let declaration = spec.declaration.as_ref().context("media declaration")?;
            let (binding, direction) = match declaration {
                Declaration::Publication(wire::PublicationSpec {
                    kind: Some(Kind::Audio(media)),
                    ..
                }) => (media.binding.as_ref(), Direction::ClientToEdge),
                Declaration::Publication(wire::PublicationSpec {
                    kind: Some(Kind::Video(video)),
                    ..
                }) => (video.binding.as_ref(), Direction::ClientToEdge),
                Declaration::Subscription(subscription) => {
                    (subscription.binding.as_ref(), Direction::EdgeToClient)
                }
                _ => anyhow::bail!("not a media resource"),
            };
            let Some(Transport::Rtp(parameters)) =
                binding.and_then(|binding| binding.transport.as_ref())
            else {
                anyhow::bail!("missing applied media RTP parameters");
            };
            let profile = web
                .bootstrap
                .select_media(direction, parameters)
                .with_context(|| {
                    format!(
                        "applied media profile for {parameters:?}: {:?}",
                        web.bootstrap
                    )
                })?;
            let attachment = if binding_id.is_none() {
                Some(Attachment::Web(
                    wire::WebRtpInstance::try_from(parameters)
                        .map_err(|error| anyhow::anyhow!("invalid media attachment: {error:?}"))?,
                ))
            } else {
                None
            };
            let action = match declaration {
                Declaration::Publication(publication) => {
                    Action::Publication(wire::ControlPublication {
                        name: publication.track_id.clone(),
                        profile_id: profile.id,
                        settings: spec.settings,
                        binding_id,
                        opaque: None,
                    })
                }
                Declaration::Subscription(subscription) => {
                    Action::Subscription(wire::ControlSubscription {
                        room: subscription.source_room.clone(),
                        publication_id: subscription.publication_id.clone(),
                        profile_id: profile.id,
                        settings: spec.settings,
                        binding_id,
                    })
                }
                _ => unreachable!(),
            };
            (action, attachment)
        } else {
            (Action::Retire(wire::control_intent::Retire {}), None)
        };
        let payload = datagram::encode_resource_request(
            &wire::ResourceRequest {
                generation: web.bootstrap.generation.get(),
                intent: Some(wire::ControlIntent {
                    resource,
                    revision,
                    action: Some(action),
                }),
                attachment,
            },
            datagram::MAX_CONTROL_BYTES,
        )
        .map_err(|error| anyhow::anyhow!("media resource request: {error:?}"))?;
        web.request = Some((resource, revision, payload));
        Ok(())
    }

    pub(super) async fn result(&mut self) -> anyhow::Result<Outcome> {
        let web = self.resources.as_mut().context("Web control")?;
        let generation = web.bootstrap.generation.get();
        let (resource, revision, request) = web.request.take().context("desired resource")?;
        let mut version = web.bindings.get(&resource).copied().unwrap_or(0);
        let mut waiting = None;
        let result = self
            .exchange(&request, |payload| {
                if let Ok(refusal) = datagram::decode_resource_refusal(payload, MAX_CONTROL_BYTES)
                    && refusal.generation == generation
                    && refusal.resource == resource
                    && refusal.revision == revision
                {
                    anyhow::bail!("resource request refused: {refusal:?}");
                }
                let Ok(observation) =
                    datagram::decode_resource_observation(payload, MAX_CONTROL_BYTES)
                else {
                    return Ok(None);
                };
                anyhow::ensure!(observation.generation == generation);
                let Some(result) = observation.result.filter(|r| {
                    r.resource == resource && r.revision == revision && r.version > version
                }) else { return Ok(None); };
                if let Some(Outcome::Waiting(binding)) = &result.outcome {
                    let intent = datagram::decode_resource_request(&request, MAX_CONTROL_BYTES)
                        .map_err(|error| anyhow::anyhow!("receive request: {error:?}"))?
                        .intent.context("receive intent")?;
                    anyhow::ensure!(matches!(intent.action, Some(Action::Subscription(ref subscription))
                        if subscription.settings.is_some_and(|s| s.enabled == Some(true))
                            && subscription.publication_id == binding.publication_id
                            && binding.track.as_ref().is_some_and(|track| track.room_id == subscription.room)
                            && binding.binding_id == resource), "invalid waiting receiver");
                    version = result.version;
                    waiting = Some(binding.clone());
                    return Ok(None);
                }
                if let (Some(expected), Some(Outcome::Live(binding))) = (&waiting, &result.outcome) {
                    anyhow::ensure!(expected == binding, "installation changed the waiting binding");
                }
                Ok(Some(result))
            })
            .await?;
        let web = self.resources.as_mut().context("Web control")?;
        web.request = Some((resource, revision, request));
        let outcome = result.outcome.context("resource outcome")?;
        if let Outcome::Live(live) = &outcome {
            anyhow::ensure!(live.binding_id == resource, "wrong exact binding");
            web.bindings.insert(resource, result.version);
        }
        Ok(outcome)
    }

    pub(super) async fn install(
        &mut self,
        key: u64,
        revision: u64,
        spec: &wire::ResourceSpec,
    ) -> anyhow::Result<wire::Track> {
        self.desire(key, revision, Some(spec))?;
        let result = self.result().await?;
        let Outcome::Live(live) = result else {
            anyhow::bail!("media not installed: {result:?}")
        };
        let track = live.track.context("installed source descriptor")?;
        anyhow::ensure!(track.publication_id == live.publication_id);
        if let Some(wire::resource_spec::Declaration::Subscription(subscription)) =
            &spec.declaration
        {
            anyhow::ensure!(
                track.publication_id == subscription.publication_id,
                "wrong publication"
            );
        }
        Ok(track)
    }

    pub(in crate::tests) async fn remove_owned(
        &mut self,
        key: u64,
        revision: u64,
    ) -> anyhow::Result<()> {
        self.desire(key, revision, None)?;
        let outcome = self.result().await?;
        anyhow::ensure!(
            matches!(outcome, Outcome::Retired(_)),
            "retirement failed: {outcome:?}"
        );
        Ok(())
    }
}
