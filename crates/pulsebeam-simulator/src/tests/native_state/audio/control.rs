use super::*;
use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
use pulsebeam_proto::native_lite::{Direction, WebResourceBootstrap};
use wire::{
    control_intent::Action, control_result::Outcome, datagram, resource_request::Attachment,
};

pub(in crate::tests::native_state) struct WebAudio {
    bootstrap: WebResourceBootstrap,
    sequence: u16,
    version: u64,
    binding: Option<u64>,
    request: Option<(u64, u64, Vec<u8>)>,
    retry: Option<tokio::time::Instant>,
}

impl WebAudio {
    pub(in crate::tests::native_state) fn new(bootstrap: WebResourceBootstrap) -> Self {
        Self {
            bootstrap,
            sequence: 0,
            version: 0,
            binding: None,
            request: None,
            retry: None,
        }
    }
}

impl WirePeer {
    pub(super) fn audio_desire(
        &mut self,
        key: u64,
        revision: u64,
        spec: Option<&wire::ResourceSpec>,
    ) -> anyhow::Result<()> {
        let web = self.web_audio.as_mut().context("Web audio control")?;
        let (action, attachment) = if let Some(spec) = spec {
            use wire::{
                publication_spec::Kind, resource_spec::Declaration, track_binding::Transport,
            };
            let declaration = spec.declaration.as_ref().context("audio declaration")?;
            let (binding, direction) = match declaration {
                Declaration::Publication(wire::PublicationSpec {
                    kind: Some(Kind::Audio(audio)),
                    ..
                }) => (audio.binding.as_ref(), Direction::ClientToEdge),
                Declaration::Subscription(subscription) => {
                    (subscription.binding.as_ref(), Direction::EdgeToClient)
                }
                _ => anyhow::bail!("not an audio resource"),
            };
            let Some(Transport::Rtp(parameters)) =
                binding.and_then(|binding| binding.transport.as_ref())
            else {
                anyhow::bail!("missing applied audio RTP parameters");
            };
            let profile = web
                .bootstrap
                .select_media(direction, parameters)
                .with_context(|| {
                    format!(
                        "applied audio profile for {parameters:?}: {:?}",
                        web.bootstrap
                    )
                })?;
            let attachment = if web.binding.is_none() {
                Some(Attachment::Web(
                    wire::WebRtpInstance::try_from(parameters)
                        .map_err(|error| anyhow::anyhow!("invalid audio attachment: {error:?}"))?,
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
                        binding_id: web.binding,
                        data_delivery: None,
                    })
                }
                Declaration::Subscription(subscription) => {
                    Action::Subscription(wire::ControlSubscription {
                        room: subscription.source_room.clone(),
                        publication_id: subscription.publication_id.clone(),
                        profile_id: profile.id,
                        settings: spec.settings,
                        binding_id: web.binding,
                        data_delivery: None,
                    })
                }
                _ => unreachable!(),
            };
            (action, attachment)
        } else {
            (Action::Retire(wire::control_intent::Retire {}), None)
        };
        let resource = datagram::WEB_RESOURCE_KEY_BIT | key;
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
        .map_err(|error| anyhow::anyhow!("audio resource request: {error:?}"))?;
        web.request = Some((resource, revision, payload));
        web.retry = None;
        Ok(())
    }

    pub(super) async fn audio_result(&mut self) -> anyhow::Result<Outcome> {
        let web = self.web_audio.as_mut().context("Web audio control")?;
        let (resource, revision, request) =
            web.request.as_ref().context("desired audio resource")?;
        let client =
            SctpResourceRtp::new(ResourceSender::Client, datagram::MAX_CONTROL_BYTES).unwrap();
        let edge = SctpResourceRtp::new(ResourceSender::Edge, datagram::MAX_CONTROL_BYTES).unwrap();
        loop {
            while let Some(event) = self.control.try_next_event() {
                let DataChannelEvent::Message(message) = event else {
                    continue;
                };
                anyhow::ensure!(message.kind == DataChannelMessageKind::Binary);
                let payload = edge
                    .payload(&message.bytes)
                    .context("protected control RTP")?;
                if let Ok(refusal) =
                    datagram::decode_resource_refusal(payload, datagram::MAX_CONTROL_BYTES)
                    && refusal.generation == web.bootstrap.generation.get()
                    && refusal.resource == *resource
                    && refusal.revision == *revision
                {
                    anyhow::bail!("audio request refused: {refusal:?}");
                }
                let Ok(observation) =
                    datagram::decode_resource_observation(payload, datagram::MAX_CONTROL_BYTES)
                else {
                    continue;
                };
                anyhow::ensure!(observation.generation == web.bootstrap.generation.get());
                let result = observation.result.context("audio result")?;
                if result.resource != *resource
                    || result.revision != *revision
                    || result.version <= web.version
                {
                    continue;
                }
                web.version = result.version;
                let outcome = result.outcome.context("audio result outcome")?;
                if let Outcome::Live(live) = &outcome {
                    anyhow::ensure!(live.binding_id == *resource, "wrong exact audio binding");
                    web.binding = Some(live.binding_id);
                }
                return Ok(outcome);
            }
            anyhow::ensure!(self.control.state() == DataChannelState::Open);
            let now = tokio::time::Instant::now();
            if web.retry.is_none_or(|retry| now >= retry) {
                let packet = client
                    .packet(web.sequence, 0, request)
                    .context("control RTP packet")?;
                anyhow::ensure!(
                    self.control.send(DataChannelMessage::binary(packet))
                        == DataChannelSendResult::Sent
                );
                web.sequence = web.sequence.wrapping_add(1);
                web.retry = Some(now + Duration::from_millis(100));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}
