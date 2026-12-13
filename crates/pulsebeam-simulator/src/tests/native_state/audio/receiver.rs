use super::*;

pub(super) struct NativeAudioReceiver {
    pub(super) peer: WirePeer,
    sink: SessionReceiverId,
    spec: wire::ResourceSpec,
    source: wire::Track,
    ssrc: u32,
}

impl NativeAudioReceiver {
    pub(super) async fn connect(
        host: NativeHost,
        server: IpAddr,
        source: &wire::Track,
    ) -> anyhow::Result<Self> {
        let (mut peer, _) = WirePeer::connect_web_audio(
            host,
            server,
            "native-rtp-listener",
            "native-state-receiver",
        )
        .await?;
        let input = peer.session.create_opus_source(1)?;
        let transceiver = peer.session.publish_opus(
            peer.peer,
            input,
            "untransmitted-native-listener",
            RtpTransceiverDirection::ReceiveOnly,
        )?;
        let opus = peer
            .session
            .get_rtp_receiver_capabilities(pulsebeam_rtc_simulation::MediaType::Audio)?
            .codecs()
            .into_iter()
            .find(|codec| {
                codec
                    .base_codec()
                    .name_bytes()
                    .eq_ignore_ascii_case(b"opus")
            })
            .context("native Opus decoder capability")?;
        peer.session
            .set_rtp_codec_preferences(transceiver, &[opus])?;
        let offer = sdp::offer(&mut peer.session, peer.peer, false).await?;
        let media = client::inspect(&offer)?
            .into_iter()
            .find(|media| {
                media.kind == client::Kind::Audio && media.direction == client::Direction::RecvOnly
            })
            .context("actual Native receive MID")?;
        let codec = media
            .codecs
            .iter()
            .find(|codec| codec.parameters.name == "opus")
            .context("actual Native receive payload")?;
        let candidate = peer
            .media
            .as_mut()
            .context("persistent receive context")?
            .prepare(
                &offer,
                &[client::Preparation {
                    mid: media.mid.clone(),
                    payload_type: codec.payload_type,
                    publication: None,
                    reception: Some(client::MediaOwner {
                        key: client::MediaKey("listening".into()),
                        group: None,
                    }),
                }],
            )?;
        sdp::apply_answer(&mut peer.session, peer.peer, candidate.answer().into()).await?;
        peer.media
            .as_mut()
            .unwrap()
            .finish(candidate.id(), client::ApplyOutcome::Applied)?;
        let binding = peer
            .media
            .as_ref()
            .unwrap()
            .bindings()
            .context("applied receive bindings")?
            .receptions
            .first()
            .context("actual receive binding")?
            .clone();
        let parameters = parameters(&binding)?;
        let ssrc = parameters
            .encodings
            .first()
            .and_then(|encoding| encoding.ssrc)
            .context("applied receiving SSRC")?;
        let spec = wire::ResourceSpec {
            settings: Some(wire::ResourceSettings {
                enabled: Some(true),
                receive: Some(wire::resource_settings::Receive::Audio(Default::default())),
            }),
            declaration: Some(wire::resource_spec::Declaration::Subscription(
                wire::SubscriptionSpec {
                    publication_id: source.publication_id.clone(),
                    kind: wire::TrackKind::Audio as i32,
                    source_room: "native-state-wire".into(),
                    binding: Some(wire::TrackBinding {
                        transport: Some(wire::track_binding::Transport::Rtp(parameters)),
                    }),
                },
            )),
        };
        validation::validate_spec(&spec)
            .map_err(|error| anyhow::anyhow!("actual Native receive spec: {error:?}"))?;
        assert_opus_gcm(&mut peer.session, peer.peer, &media.mid)?;
        let sink = peer.session.receiver(transceiver)?;
        peer.session.attach_encoded_audio(sink)?;
        peer.desire(30, 30, Some(&spec))?;
        let mut receiver = Self {
            peer,
            sink,
            spec,
            source: source.clone(),
            ssrc,
        };
        receiver.state().await?;
        Ok(receiver)
    }

    async fn state(&mut self) -> anyhow::Result<()> {
        let outcome = self.peer.result().await?;
        let wire::control_result::Outcome::Live(live) = outcome else {
            anyhow::bail!("Native audio receive rejected: {outcome:?}");
        };
        anyhow::ensure!(
            live.track.as_ref() == Some(&self.source)
                && live.publication_id == self.source.publication_id
                && live.activity.is_none(),
            "Native receive confirmed the wrong source"
        );
        Ok(())
    }

    pub(super) async fn enabled(&mut self, revision: u64, enabled: bool) -> anyhow::Result<()> {
        self.spec.settings.as_mut().unwrap().enabled = Some(enabled);
        self.peer.desire(30, revision, Some(&self.spec))?;
        self.state().await
    }

    pub(super) fn received(&mut self) -> anyhow::Result<bool> {
        Ok(self.peer.session.try_audio_frame(self.sink)?.is_some())
    }

    pub(super) fn frames(
        &mut self,
        minimum: usize,
    ) -> anyhow::Result<pulsebeam_rtc_simulation::EncodedAudioFrame> {
        self.frames_with_payload(minimum, super::SILENCE_OPUS)
    }

    pub(super) fn frames_with_payload(
        &mut self,
        minimum: usize,
        payload: &[u8],
    ) -> anyhow::Result<pulsebeam_rtc_simulation::EncodedAudioFrame> {
        let mut count = 0;
        let mut first = None;
        while let Some(frame) = self.peer.session.try_audio_frame(self.sink)? {
            anyhow::ensure!(
                frame.data == payload
                    && frame.ssrc == self.ssrc
                    && frame.samples_per_channel == 960
                    && frame.audio_level_dbov == Some(127)
                    && frame.voice_activity == Some(false),
                "real Native receive payload/SSRC/Opus facts"
            );
            first.get_or_insert(frame);
            count += 1;
        }
        anyhow::ensure!(
            count >= minimum,
            "Native RTP received only {count} frames, expected at least {minimum}"
        );
        first.context("first authenticated Native Opus frame")
    }

    pub(super) async fn absent(&mut self) -> anyhow::Result<()> {
        let outcome = self.peer.result().await?;
        anyhow::ensure!(
            matches!(outcome, wire::control_result::Outcome::Gone(ref failure)
                if failure.code() == wire::FailureCode::ResourceGone),
            "Native receiver cutoff after source end: {outcome:?}"
        );
        Ok(())
    }
}
