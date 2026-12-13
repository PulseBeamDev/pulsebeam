use super::{
    sdp::{connect_sdp_peer, wait_sdp_dtls},
    *,
};
use crate::tests::common::media_claims::{self, MediaClaim};
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc_simulation::{
    OpusAudioLevel, OpusInputFrame, RtpTransceiverDirection, RtpTransceiverDirectionValue,
    publish_opus,
};
use pulsebeam_testdata::{QualityAudioSource, quality_corpus_audio};
use std::collections::{BTreeMap, BTreeSet};

mod receiver;

const MID: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
const AUDIO_LEVEL: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
const TWCC: &str = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

pub(super) fn profile() -> client::Capabilities {
    client::Capabilities {
        codecs: vec![client::CodecCapability {
            repair: false,
            parameters: client::CodecParameters {
                name: "opus".into(),
                clock_rate: 48000,
                channels: Some(2),
                fmtp: BTreeMap::from([
                    ("minptime".into(), "10".into()),
                    ("useinbandfec".into(), "1".into()),
                ]),
                feedback: BTreeSet::from(["transport-cc".into()]),
            },
        }],
        extensions: BTreeSet::from([MID.into(), TWCC.into(), AUDIO_LEVEL.into()]),
        rtcp_modes: BTreeSet::from([client::RtcpMode::Compound, client::RtcpMode::ReducedSize]),
    }
}

fn parameters(binding: &client::Binding) -> anyhow::Result<wire::RtpParameters> {
    anyhow::ensure!(
        binding.complete(),
        "native sender facts incomplete: {binding:?}"
    );
    let codec = &binding.codec;
    anyhow::ensure!(
        codec.parameters.name == "opus"
            && codec.parameters.clock_rate == 48000
            && codec.parameters.channels == Some(2),
        "prepared audio format"
    );
    anyhow::ensure!(
        codec.parameters.fmtp == profile().codecs[0].parameters.fmtp
            && codec.parameters.feedback == profile().codecs[0].parameters.feedback,
        "unexpected prepared Opus parameters: {:?}",
        codec.parameters
    );
    anyhow::ensure!(codec.repair.is_none(), "unexpected audio RTX");
    let format = wire::CodecFormat {
        mime_type: "audio/opus".into(),
        clock_rate: codec.parameters.clock_rate,
        channels: codec.parameters.channels.map(u32::from),
        parameters: codec
            .parameters
            .fmtp
            .iter()
            .map(|(name, value)| wire::CodecParameter {
                name: name.clone(),
                value: value.clone(),
            })
            .collect(),
    };
    let rtp = wire::RtpParameters {
        extmap_allow_mixed: Some(binding.extmap_allow_mixed),
        mid: binding.mid.clone(),
        codec: Some(wire::RtpCodecParameters {
            payload_type: Some(u32::from(codec.payload_type)),
            rtx_payload_type: None,
            feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()],
            format: Some(format),
        }),
        header_extensions: binding
            .extensions
            .iter()
            .map(|extension| wire::RtpHeaderExtensionParameters {
                id: u32::from(extension.id),
                uri: extension.uri.clone(),
            })
            .collect(),
        encodings: binding
            .encodings
            .iter()
            .map(|encoding| wire::RtpEncodingParameters {
                require_descriptor: false,
                ssrc: encoding.primary,
                rtx_ssrc: encoding.repair,
                rid: encoding.rid.clone().unwrap_or_default(),
                scalability_mode: None,
            })
            .collect(),
        rtcp: Some(wire::RtcpParameters {
            cname: binding.rtcp.cname.clone().context("prepared CNAME")?,
            reduced_size: binding.rtcp.reduced_size,
        }),
    };
    Ok(rtp)
}

fn declaration(binding: &client::Binding) -> anyhow::Result<wire::ResourceSpec> {
    let rtp = parameters(binding)?;
    let spec = wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
        declaration: Some(wire::resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: "microphone".into(),
                kind: Some(wire::publication_spec::Kind::Audio(
                    wire::AudioPublication {
                        binding: Some(wire::TrackBinding {
                            transport: Some(wire::track_binding::Transport::Rtp(rtp)),
                        }),
                    },
                )),
            },
        )),
    };
    validation::validate_spec(&spec)
        .map_err(|error| anyhow::anyhow!("prepared source spec: {error:?}"))?;
    Ok(spec)
}

const SILENCE_OPUS: &[u8] = &[0xf8, 0xff, 0xfe];

fn send_frame(session: &mut Native, source: SessionSourceId, payload: &[u8]) -> anyhow::Result<()> {
    let now = u64::try_from(super::super::common::native::now_us()?)?;
    session.push_opus_at_with_audio_level(
        source,
        &OpusInputFrame {
            data: payload.to_vec(),
            rtp_timestamp: u32::try_from(now / 1000)?.wrapping_mul(48),
            samples_per_channel: 960,
        },
        Duration::from_micros(now),
        OpusAudioLevel::new(127, false)?,
    )?;
    Ok(())
}

async fn push(session: &mut Native, source: SessionSourceId, count: u32) -> anyhow::Result<()> {
    push_payload(session, source, count, SILENCE_OPUS).await
}

async fn push_payload(
    session: &mut Native,
    source: SessionSourceId,
    count: u32,
    payload: &[u8],
) -> anyhow::Result<()> {
    for _ in 0..count {
        send_frame(session, source, payload)?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    Ok(())
}

// The corpus generator gives each source two alternating, disjoint tone frequencies.
const SOURCE_TONES: [[f64; 2]; 2] = [[697.0, 770.0], [941.0, 1209.0]];

fn tone_energy(samples: &[i16], rate: u32, hz: f64) -> f64 {
    let coefficient = 2.0 * (std::f64::consts::TAU * hz / f64::from(rate)).cos();
    let (last, previous) = samples
        .iter()
        .fold((0.0, 0.0), |(last, previous), &sample| {
            (f64::from(sample) + coefficient * last - previous, last)
        });
    last * last + previous * previous - coefficient * last * previous
}

const MEASURED_PCM_BLOCKS: usize = 40;
const MIN_MATCHING_PCM_BLOCKS: usize = MEASURED_PCM_BLOCKS - 4;

async fn prove_source_pcm(
    session: &mut Native,
    source: SessionSourceId,
    sink: SessionReceiverId,
) -> anyhow::Result<()> {
    let receiver_id = session.receiver_native_id(sink)?;
    const BLOCK: Duration = Duration::from_millis(10);
    // Poll at the declared playout block size, feed one 20 ms Opus packet every two blocks.
    // Allow 240 ms of receive buffering before judging a source's new signature.
    const WARMUP_BLOCKS: usize = 24;
    let mut clock = tokio::time::interval(BLOCK);
    for (expected, corpus) in [QualityAudioSource::Zero, QualityAudioSource::One]
        .into_iter()
        .enumerate()
    {
        let corpus = quality_corpus_audio(corpus);
        let mut matching = 0;
        let mut last_match = WARMUP_BLOCKS - 1;
        for tick in 0..WARMUP_BLOCKS + MEASURED_PCM_BLOCKS {
            clock.tick().await;
            if tick % 2 == 0 {
                send_frame(
                    session,
                    source,
                    corpus
                        .frame(tick / 2)
                        .context("active Opus fixture")?
                        .opus_packet,
                )?;
            }
            let Some(frame) = session.try_pcm_frame(sink)? else {
                continue;
            };
            anyhow::ensure!(
                session.receiver_native_id(sink)? == receiver_id,
                "decoded PCM changed receiver"
            );
            let block_size = usize::try_from(frame.sample_rate_hz / 100)?;
            anyhow::ensure!(
                frame.sample_rate_hz == 48_000
                    && frame.channels == 1
                    && frame.samples_per_channel == 480
                    && frame.samples.len() == block_size,
                "native output is not a complete 10 ms Opus playout block"
            );
            if tick < WARMUP_BLOCKS {
                continue;
            }
            let energy = |index: usize| {
                SOURCE_TONES[index]
                    .into_iter()
                    .map(|hz| tone_energy(&frame.samples, frame.sample_rate_hz, hz))
                    .fold(0.0, f64::max)
            };
            let expected_energy = energy(expected);
            let other_energy = energy(1 - expected);
            anyhow::ensure!(
                expected_energy >= other_energy * 2.0 || other_energy < 1.0e9,
                "wrong source signature in native PCM at block {tick}: {expected_energy} vs {other_energy}"
            );
            if expected_energy >= 1.0e9 && expected_energy >= other_energy * 2.0 {
                anyhow::ensure!(
                    tick - last_match <= 4,
                    "native source PCM cadence missed four blocks"
                );
                last_match = tick;
                matching += 1;
            }
        }
        anyhow::ensure!(
            matching >= MIN_MATCHING_PCM_BLOCKS
                && WARMUP_BLOCKS + MEASURED_PCM_BLOCKS - last_match <= 4,
            "native receiver produced only {matching}/{MEASURED_PCM_BLOCKS} source-matching PCM blocks"
        );
    }
    anyhow::ensure!(
        session.dropped_frames(sink)? == 0,
        "native PCM collector lost output"
    );
    Ok(())
}

async fn drain_in_flight(
    session: &mut Native,
    native: &mut receiver::NativeAudioReceiver,
    whep: Option<SessionReceiverId>,
) -> anyhow::Result<()> {
    // The control ACK fences server egress, not media already queued for playback.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while native.received()? {}
    if let Some(sink) = whep {
        while session.try_audio_frame(sink)?.is_some() {}
    }
    Ok(())
}

async fn silence(
    session: &mut Native,
    source: SessionSourceId,
    native: &mut receiver::NativeAudioReceiver,
    whep: Option<SessionReceiverId>,
) -> anyhow::Result<()> {
    for tick in 0..=300 {
        if tick < 100 && tick % 20 == 0 {
            send_frame(session, source, SILENCE_OPUS)?;
        }
        anyhow::ensure!(
            !native.received()?,
            "gated Native receiver forwarded media at silence tick {tick}"
        );
        if let Some(sink) = whep {
            anyhow::ensure!(
                session.try_audio_frame(sink)?.is_none(),
                "gated WHEP receiver forwarded media at silence tick {tick}"
            );
        }
        if tick < 300 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    Ok(())
}

impl WirePeer {
    async fn audio_state(&mut self, activity: wire::MediaActivity) -> anyhow::Result<wire::Track> {
        loop {
            let outcome = self.result().await?;
            let wire::control_result::Outcome::Live(live) = outcome else {
                anyhow::bail!("expected live publication: {outcome:?}");
            };
            let track = live.track.context("source descriptor")?;
            anyhow::ensure!(track.publication_id == live.publication_id);
            if live.activity == Some(activity as i32) {
                return Ok(track);
            }
        }
    }

    pub(super) async fn prove_audio_publication(
        &mut self,
        server: IpAddr,
        participant: &str,
        cross_shard: bool,
    ) -> anyhow::Result<()> {
        let (source, transceiver) = publish_opus(
            &mut self.session,
            self.peer,
            "native-opus",
            RtpTransceiverDirection::SendOnly,
        );
        let offer = sdp::offer(&mut self.session, self.peer, false).await?;
        let media = client::inspect(&offer)?
            .into_iter()
            .find(|media| {
                media.kind == client::Kind::Audio && media.direction == client::Direction::SendOnly
            })
            .context("actual audio MID")?;
        let selected = media
            .codecs
            .iter()
            .find(|codec| codec.parameters.name == "opus")
            .context("actual audio payload")?;
        let candidate = self
            .media
            .as_mut()
            .context("persistent media context")?
            .prepare(
                &offer,
                &[client::Preparation {
                    mid: media.mid.clone(),
                    payload_type: selected.payload_type,
                    publication: Some(client::MediaOwner {
                        key: client::MediaKey("microphone".into()),
                        group: None,
                    }),
                    reception: None,
                }],
            )?;
        sdp::apply_answer(&mut self.session, self.peer, candidate.answer().into()).await?;
        self.media
            .as_mut()
            .unwrap()
            .finish(candidate.id(), client::ApplyOutcome::Applied)?;
        push(&mut self.session, source, 3).await?;
        let mut observed = self
            .media
            .as_ref()
            .unwrap()
            .bindings()
            .context("prepared publication set")?
            .publications[0]
            .encodings
            .clone();
        let sender = self.session.sender(transceiver)?;
        let params = self.session.get_sender_parameters(sender)?;
        observed[0].primary = params.encodings()[0].ssrc();
        let actual = params.rtcp();
        anyhow::ensure!(actual.mux(), "actual RTCP mux");
        let cname = actual.cname_bytes();
        let cname = if cname.is_empty() {
            self.session.transceiver_applied_local_cname(transceiver)?
        } else {
            Some(cname)
        }
        .context("actual applied CNAME")?;
        self.media.as_mut().unwrap().observe_sender(
            &media.mid,
            &observed,
            &client::RtcpParameters {
                cname: Some(String::from_utf8(cname)?),
                reduced_size: actual.reduced_size(),
            },
        )?;
        let binding = self
            .media
            .as_ref()
            .unwrap()
            .bindings()
            .context("observed publication set")?
            .publications
            .first()
            .context("observed publication")?
            .clone();
        let spec = declaration(&binding)?;
        self.desire(20, 20, Some(&spec))?;
        let id = self.audio_state(wire::MediaActivity::Idle).await?;
        anyhow::ensure!(
            id.track_id == "microphone"
                && id.participant_id == participant
                && !id.publication_id.is_empty(),
            "canonical audio source owner/label/identity"
        );

        let mut native =
            receiver::NativeAudioReceiver::connect(self._host.clone(), server, &id).await?;
        anyhow::ensure!(
            self.audio_state(wire::MediaActivity::Active).await? == id,
            "Native demand changed source"
        );
        assert_opus_gcm(&mut self.session, self.peer, &media.mid)?;
        let legacy_enqueues = || {
            [
                "fabric_rtp_opus_shard_enqueued",
                "fabric_rtp_opus_local_enqueued",
            ]
            .map(pulsebeam::sim_metrics::routing_counter)
        };
        let before = legacy_enqueues();
        let udp = self._host.observe_udp_rtp(server);
        // Opus code 3 padding fills the qualified endpoint layout with one 20 ms frame.
        const UDP_PAYLOAD_CAP: usize = 1_232;
        let mut payload = vec![0xfb, 0x41, 255, 255, 255, 255, 167, 0xff, 0xfe];
        payload.resize(UDP_PAYLOAD_CAP - 40, 0);
        push_payload(&mut self.session, source, 20, &payload).await?;
        let first = native.frames_with_payload(5, &payload)?;
        let peaks = udp.peaks();
        drop(udp);
        anyhow::ensure!(
            legacy_enqueues() == before,
            "Native Opus used a compiled local route instead of its exact match"
        );
        anyhow::ensure!(
            [peaks.sent, peaks.received]
                .into_iter()
                .all(|bytes| (1_217..=UDP_PAYLOAD_CAP).contains(&bytes)),
            "boundary-size Native Opus exceeded a protected UDP limit or was not observed: {peaks:?}"
        );
        assert_decoded_opus(first)?;
        native.enabled(31, false).await?;
        anyhow::ensure!(
            self.audio_state(wire::MediaActivity::Idle).await? == id,
            "last Native receiver did not remove demand"
        );
        drain_in_flight(&mut self.session, &mut native, None).await?;
        silence(&mut self.session, source, &mut native, None)
            .await
            .context("Native demand-off receive window")?;
        native.enabled(32, true).await?;
        anyhow::ensure!(
            self.audio_state(wire::MediaActivity::Active).await? == id,
            "Native receive resume changed source"
        );

        let receiver = self.session.create_peer(PeerConfiguration::default())?;
        let receiver_source = self.session.create_opus_source(1)?;
        let receive = self.session.publish_opus(
            receiver,
            receiver_source,
            "untransmitted-listener",
            RtpTransceiverDirection::ReceiveOnly,
        )?;
        connect_sdp_peer(
            &mut self.session,
            receiver,
            server,
            &format!("whep?track=native-state-wire.{participant}.audio.microphone"),
            "rtp-listener",
            &["subscribe"],
        )
        .await?;
        let sink = self.session.receiver(receive)?;
        self.session.attach_encoded_audio(sink)?;
        let whep_mid = self
            .session
            .transceiver_mid(receive)?
            .context("WHEP receive MID")?;
        wait_sdp_dtls(&mut self.session, receiver, whep_mid.as_bytes()).await?;
        // The explicit WHEP binding selects an already-active source.
        push(&mut self.session, source, 20).await?;
        let mut frames = 0;
        while let Some(frame) = self.session.try_audio_frame(sink)? {
            anyhow::ensure!(
                frame.data == [0xf8, 0xff, 0xfe],
                "received encoded Opus payload"
            );
            anyhow::ensure!(
                frame.audio_level_dbov == Some(127)
                    && frame.voice_activity == Some(false)
                    && frame.samples_per_channel == 960,
                "actual negotiated Opus level/V/duration"
            );
            frames += 1;
        }
        anyhow::ensure!(
            frames >= 5,
            "real Native->WHEP Opus received only {frames} frames"
        );

        native.frames(5)?;
        self.session.detach_audio(sink)?;
        self.session.attach_pcm(sink)?;
        prove_source_pcm(&mut self.session, source, sink).await?;
        media_claims::emit(MediaClaim {
            predicate: "source-pcm-identified",
            source_endpoint: "rtc-wire",
            receiver_endpoint: "whep",
            direction: "publish-to-subscribe",
            path: media_claims::local_path(cross_shard),
            grade: "decoded",
            codec: "opus",
            structure: "mono",
            admission: "admitted",
            startup: "warm",
            protection: "none",
            fault: "none",
            sample_min_frames: MIN_MATCHING_PCM_BLOCKS,
        })?;
        self.session.detach_audio(sink)?;
        self.session.attach_encoded_audio(sink)?;
        native.enabled(33, false).await?;
        drain_in_flight(&mut self.session, &mut native, Some(sink)).await?;
        silence(&mut self.session, source, &mut native, None)
            .await
            .context("Native receive disabled with live WHEP demand")?;
        anyhow::ensure!(
            self.session.try_audio_frame(sink)?.is_some(),
            "WHEP stopped with an unrelated Native receiver"
        );
        while self.session.try_audio_frame(sink)?.is_some() {}
        native.enabled(34, true).await?;
        push(&mut self.session, source, 10).await?;
        native.frames(1)?;
        while self.session.try_audio_frame(sink)?.is_some() {}

        let mut disabled = spec.clone();
        disabled.settings.as_mut().unwrap().enabled = Some(false);
        self.desire(20, 21, Some(&disabled))?;
        anyhow::ensure!(
            self.audio_state(wire::MediaActivity::Idle).await? == id,
            "disable changed identity"
        );
        drain_in_flight(&mut self.session, &mut native, Some(sink)).await?;
        silence(&mut self.session, source, &mut native, Some(sink))
            .await
            .context("disabled source receive window")?;
        self.desire(20, 22, Some(&spec))?;
        anyhow::ensure!(
            self.audio_state(wire::MediaActivity::Active).await? == id,
            "resume changed identity"
        );
        push(&mut self.session, source, 10).await?;
        anyhow::ensure!(
            self.session.try_audio_frame(sink)?.is_some(),
            "resumed source did not deliver"
        );
        native.frames(1)?;
        self.desire(20, 23, None)?;
        anyhow::ensure!(
            matches!(
                self.result().await?,
                wire::control_result::Outcome::Retired(_)
            ),
            "audio cutoff did not complete"
        );
        drain_in_flight(&mut self.session, &mut native, Some(sink)).await?;
        silence(&mut self.session, source, &mut native, Some(sink))
            .await
            .context("retired source receive window")?;
        native.absent().await?;
        anyhow::ensure!(
            legacy_enqueues() == before,
            "Native Opus to WHEP used a compiled local route"
        );
        native.peer.session.close_peer(native.peer.peer)?;
        self.session.close_peer(receiver)?;
        Ok(())
    }
}

pub(super) async fn prove_whip_whep_opus(
    host: &NativeHost,
    server: IpAddr,
    cross_shard: bool,
) -> anyhow::Result<()> {
    use pulsebeam_rtc_simulation::{CryptoOptions, RtcConfiguration};
    let (_lease, mut session) = host.media_session(None)?;

    let peer_config = || {
        let mut config: RtcConfiguration = PeerConfiguration::default().into();
        config.options.crypto_options = CryptoOptions::prefer_gcm();
        config
    };
    let publisher = session.create_peer_with_configuration(peer_config())?;
    let (source, sender) = publish_opus(
        &mut session,
        publisher,
        "whip-opus",
        RtpTransceiverDirection::SendOnly,
    );
    let whip = connect_sdp_peer(
        &mut session,
        publisher,
        server,
        "whip?room=native-state-wire&track=audio.whip-opus",
        "whip-speaker",
        &["join", "publish"],
    )
    .await?;
    let mid = session
        .transceiver_mid(sender)?
        .context("WHIP negotiated MID")?;
    wait_sdp_dtls(&mut session, publisher, mid.as_bytes()).await?;
    push(&mut session, source, 20).await?;

    let receiver = session.create_peer_with_configuration(peer_config())?;
    let receiver_source = session.create_opus_source(1)?;
    let receive = session.publish_opus(
        receiver,
        receiver_source,
        "whep-opus",
        RtpTransceiverDirection::ReceiveOnly,
    )?;
    let before = media_claims::direct_matches(cross_shard);
    let whep = connect_sdp_peer(
        &mut session,
        receiver,
        server,
        "whep?track=native-state-wire.whip-speaker.audio.whip-opus",
        "whep-whip-listener",
        &["subscribe"],
    )
    .await?;
    let sink = session.receiver(receive)?;
    session.attach_encoded_audio(sink)?;
    let mid = session
        .transceiver_mid(receive)?
        .context("WHEP negotiated MID")?;
    wait_sdp_dtls(&mut session, receiver, mid.as_bytes()).await?;
    for (peer, media, resource, direction) in [
        (
            publisher,
            sender,
            &whip,
            RtpTransceiverDirectionValue::SendOnly,
        ),
        (
            receiver,
            receive,
            &whep,
            RtpTransceiverDirectionValue::ReceiveOnly,
        ),
    ] {
        let mid = session
            .transceiver_mid(media)?
            .context("WHIP/WHEP negotiated MID")?;
        anyhow::ensure!(session.current_direction_value(media)? == Some(direction));
        let section = client::inspect(&resource.answer)?
            .into_iter()
            .find(|section| section.mid == mid && section.kind == client::Kind::Audio)
            .context("applied Opus media section")?;
        anyhow::ensure!(
            matches!(section.codecs.as_slice(), [codec] if codec.parameters.name == "opus" && codec.parameters.clock_rate == 48_000),
            "wrong Opus answer: {section:?}"
        );
        assert_opus_gcm(&mut session, peer, &mid)?;
    }
    let udp = host.observe_udp_rtp(server);
    let corpus = quality_corpus_audio(QualityAudioSource::One);
    const MIN_ENCODED_FRAMES: usize = 5;
    let expected = corpus.frame(0).context("current Opus fixture")?.opus_packet;
    push_payload(&mut session, source, 20, expected).await?;
    let udp = udp.peaks();
    let mut first = None;
    let mut frames = 0;
    while let Some(frame) = session.try_audio_frame(sink)? {
        anyhow::ensure!(
            frame.data == expected && frame.samples_per_channel == 960,
            "WHIP-to-WHEP Opus contents"
        );
        anyhow::ensure!(
            frame.audio_level_dbov == Some(127) && frame.voice_activity == Some(false),
            "WHIP-to-WHEP Opus audio level"
        );
        first.get_or_insert(frame);
        frames += 1;
    }
    anyhow::ensure!(
        frames >= MIN_ENCODED_FRAMES,
        "WHIP-to-WHEP Opus: {frames} frames, UDP {udp:?}"
    );
    media_claims::assert_direct_delivery(cross_shard, before);
    anyhow::ensure!(
        [udp.sent, udp.received]
            .into_iter()
            .all(|bytes| (31..=1_232).contains(&bytes)),
        "protected WHIP/WHEP Opus exceeded the UDP limit or was not observed: {udp:?}",
    );

    assert_decoded_opus(first.context("first authenticated WHEP Opus frame")?)?;
    media_claims::emit(MediaClaim {
        predicate: "source-frames-received",
        source_endpoint: "whip",
        receiver_endpoint: "whep",
        direction: "publish-to-subscribe",
        path: media_claims::local_path(cross_shard),
        grade: "encoded",
        codec: "opus",
        structure: "mono",
        admission: "admitted",
        startup: "warm",
        protection: "none",
        fault: "none",
        sample_min_frames: MIN_ENCODED_FRAMES,
    })?;
    whep.delete().await?;
    whip.delete().await?;
    session.close_peer(receiver)?;
    session.close_peer(publisher)?;
    Ok(())
}

fn assert_opus_gcm(session: &mut Native, peer: SessionPeerId, mid: &str) -> anyhow::Result<()> {
    let transport = session
        .peer_dtls_transport_by_mid(peer, mid.as_bytes())?
        .context("installed Opus transport")?;
    anyhow::ensure!(
        matches!(
            session.dtls_information(transport)?.srtp_cipher_suite(),
            Some(0x0007 | 0x0008)
        ),
        "Opus did not negotiate full-tag GCM"
    );
    Ok(())
}

fn assert_decoded_opus(first: pulsebeam_rtc_simulation::EncodedAudioFrame) -> anyhow::Result<()> {
    use pulsebeam_rtc_simulation::{AudioDecoderFactory, Environment, SdpAudioFormat};
    let env = Environment::builder().build()?;
    let mut format = SdpAudioFormat::new(b"opus".to_vec(), 48_000, 2);
    format.parameters.insert(b"stereo".to_vec(), b"0".to_vec());
    let decoder = AudioDecoderFactory::builtin_opus()?
        .create(&env, &format)?
        .context("stock mono Opus decoder")?;
    let decoded = decoder
        .parse_payload(first.data, first.rtp_timestamp)?
        .into_iter()
        .next()
        .and_then(|packet| packet.frame)
        .context("Opus access unit")?
        .decode()?
        .context("fresh PCM from Opus")?;
    anyhow::ensure!(decoded.samples.len() == 960, "whole 20 ms Opus frame");
    Ok(())
}
