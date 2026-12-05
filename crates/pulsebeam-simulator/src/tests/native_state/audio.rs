use super::{
    sdp::{connect_sdp_peer, wait_sdp_dtls},
    *,
};
use crate::tests::common::media_claims::{self, MediaClaim};
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc_simulation::{
    AudioSink, EncodedAudioSource, OpusAudioLevel, OpusInputFrame, RtpTransceiverDirection,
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

fn send_frame(source: &EncodedAudioSource, payload: &[u8]) -> anyhow::Result<()> {
    let now = u64::try_from(super::super::common::native::now_us()?)?;
    source.push_opus_at_with_audio_level(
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

async fn push(source: &EncodedAudioSource, count: u32) -> anyhow::Result<()> {
    push_payload(source, count, SILENCE_OPUS).await
}

async fn push_payload(
    source: &EncodedAudioSource,
    count: u32,
    payload: &[u8],
) -> anyhow::Result<()> {
    for _ in 0..count {
        send_frame(source, payload)?;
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
    source: &EncodedAudioSource,
    sink: &AudioSink,
    receiver_id: &str,
) -> anyhow::Result<()> {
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
                    source,
                    corpus
                        .frame(tick / 2)
                        .context("active Opus fixture")?
                        .opus_packet,
                )?;
            }
            let Some(received) = sink.try_next_received_frame() else {
                continue;
            };
            anyhow::ensure!(
                received.receiver_id == receiver_id,
                "decoded PCM changed receiver"
            );
            let frame = received.frame;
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
            // Ambiguous blocks cost cadence but are not evidence of the other source.
            anyhow::ensure!(
                other_energy < 1.0e9 || other_energy < expected_energy * 2.0,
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
        sink.dropped_frames() == 0,
        "native PCM collector lost output"
    );
    Ok(())
}

async fn drain_in_flight(mut received: impl FnMut() -> bool) {
    // The control ACK fences server egress, not media already queued for playback.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while received() {}
}

async fn silence(
    source: &EncodedAudioSource,
    mut received: impl FnMut() -> bool,
) -> anyhow::Result<()> {
    for tick in 0..300 {
        if tick < 100 && tick % 20 == 0 {
            send_frame(source, SILENCE_OPUS)?;
        }
        anyhow::ensure!(
            !received(),
            "gated source forwarded media at silence tick {tick}"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    anyhow::ensure!(
        !received(),
        "gated source delivered at end of receive window"
    );
    Ok(())
}

impl WirePeer {
    async fn audio_state(
        &mut self,
        revision: u64,
        execution: wire::ExecutionStatus,
        expected: &wire::ResourceSpec,
        activity: wire::MediaActivity,
    ) -> anyhow::Result<wire::Track> {
        loop {
            let value = self.confirmed(20, revision).await?;
            anyhow::ensure!(value.rejection.is_none(), "audio rejected: {value:?}");
            let Some(wire::confirmed_state::Value::Owned(live)) = value.value else {
                anyhow::bail!("audio source absent")
            };
            anyhow::ensure!(
                live.spec.as_ref() == Some(expected),
                "accepted audio spec differs from prepared declaration"
            );
            anyhow::ensure!(
                live.execution == execution as i32,
                "unexpected audio execution"
            );
            if live.activity == Some(activity as i32) {
                return live.track.context("source descriptor");
            }
        }
    }

    pub(super) async fn prove_audio_publication(
        &mut self,
        server: IpAddr,
        participant: &str,
        cross_shard: bool,
    ) -> anyhow::Result<()> {
        let source = self._factory.create_encoded_audio_source(1)?;
        let track = self
            ._factory
            .create_encoded_audio_track("native-opus", &source)?;
        let transceiver = self
            .peer
            .add_audio_transceiver(&track, RtpTransceiverDirection::SendOnly)?;
        let mono = self
            .peer
            .audio_sender_capabilities()?
            .into_iter()
            .find(|codec| {
                codec.name().eq_ignore_ascii_case("opus")
                    && codec
                        .parameters()
                        .iter()
                        .any(|parameter| parameter.key == "stereo" && parameter.value == "0")
            })
            .context("native mono Opus capability")?;
        transceiver.set_audio_codec_preferences(&[mono])?;
        let offer = self
            .operation(self.peer.create_offer()?)
            .await?
            .context("audio offer")?;
        self.operation(self.peer.set_local_description(offer)?)
            .await?;
        let offer = self
            .peer
            .descriptions()?
            .pending_local
            .context("applied audio offer")?;
        let media = client::inspect(&offer.sdp)?
            .into_iter()
            .find(|media| media.kind == client::Kind::Audio)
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
                &offer.sdp,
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
        self.operation(self.peer.set_remote_description(SessionDescription {
            kind: SessionDescriptionType::Answer,
            sdp: candidate.answer().into(),
        })?)
        .await?;
        self.media
            .as_mut()
            .unwrap()
            .finish(candidate.id(), client::ApplyOutcome::Applied)?;
        push(&source, 3).await?;
        let mut observed = self
            .media
            .as_ref()
            .unwrap()
            .bindings()
            .context("prepared publication set")?
            .publications[0]
            .encodings
            .clone();
        observed[0].primary = transceiver.sender().get_parameters().encodings()[0].ssrc();
        let actual = transceiver.sender().get_parameters().rtcp();
        anyhow::ensure!(actual.mux(), "actual RTCP mux");
        let cname = actual.cname_bytes();
        let cname = if cname.is_empty() {
            transceiver.applied_local_cname_bytes()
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
        self.desire(20, 20, Some(spec.clone()));
        let id = self
            .audio_state(
                20,
                wire::ExecutionStatus::Installed,
                &spec,
                wire::MediaActivity::Idle,
            )
            .await?;
        anyhow::ensure!(
            id.track_id == "microphone"
                && id.participant_id == participant
                && !id.publication_id.is_empty(),
            "canonical audio source owner/label/identity"
        );

        let mut native =
            receiver::NativeAudioReceiver::connect(self._host.clone(), server, &id).await?;
        anyhow::ensure!(
            self.audio_state(
                20,
                wire::ExecutionStatus::Installed,
                &spec,
                wire::MediaActivity::Active
            )
            .await?
                == id,
            "Native demand changed source"
        );
        assert_opus_gcm(&self.peer, &media.mid)?;
        let route = if cross_shard {
            "fabric_rtp_opus_shard_enqueued"
        } else {
            "fabric_rtp_opus_local_enqueued"
        };
        let enqueued = || pulsebeam::sim_metrics::routing_counter(route);
        let before = enqueued();
        let udp = self._host.observe_udp_rtp(server);
        // Opus code 3 padding fills the qualified endpoint layout with one 20 ms frame.
        const UDP_PAYLOAD_CAP: usize = 1_232;
        let mut payload = vec![0xfb, 0x41, 255, 255, 255, 255, 167, 0xff, 0xfe];
        payload.resize(UDP_PAYLOAD_CAP - 40, 0);
        push_payload(&source, 20, &payload).await?;
        let first = native.frames_with_payload(5, &payload)?;
        let peaks = udp.peaks();
        drop(udp);
        anyhow::ensure!(
            enqueued() > before,
            "Native Opus did not use the expected Fabric path: {route}"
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
            self.audio_state(
                20,
                wire::ExecutionStatus::Installed,
                &spec,
                wire::MediaActivity::Idle
            )
            .await?
                == id,
            "last Native receiver did not remove demand"
        );
        drain_in_flight(|| native.sink.try_next_frame().is_some()).await;
        silence(&source, || native.sink.try_next_frame().is_some())
            .await
            .context("Native demand-off receive window")?;
        native.enabled(32, true).await?;
        anyhow::ensure!(
            self.audio_state(
                20,
                wire::ExecutionStatus::Installed,
                &spec,
                wire::MediaActivity::Active
            )
            .await?
                == id,
            "Native receive resume changed source"
        );

        let mut receiver = self
            ._factory
            .create_peer_connection(PeerConfiguration::default())?;
        let receiver_source = self._factory.create_encoded_audio_source(1)?;
        let receiver_track = self
            ._factory
            .create_encoded_audio_track("untransmitted-listener", &receiver_source)?;
        let receive = receiver
            .add_audio_transceiver(&receiver_track, RtpTransceiverDirection::ReceiveOnly)?;
        connect_sdp_peer(
            &receiver,
            server,
            &format!("whep?track=native-state-wire.{participant}.audio.microphone"),
            "rtp-listener",
            &["subscribe"],
        )
        .await?;
        let rtp_receiver = receive.receiver();
        let mut sink = rtp_receiver.attach_encoded_audio_sink()?;
        // The explicit WHEP binding selects an already-active source.
        push(&source, 20).await?;
        let mut frames = 0;
        while let Some(frame) = sink.try_next_frame() {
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
        sink.close()?;
        let pcm = rtp_receiver.attach_audio_sink()?;
        prove_source_pcm(&source, &pcm, &rtp_receiver.id()).await?;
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
        drop(pcm);
        let sink = rtp_receiver.attach_encoded_audio_sink()?;
        native.enabled(33, false).await?;
        drain_in_flight(|| {
            sink.try_next_frame().is_some() || native.sink.try_next_frame().is_some()
        })
        .await;
        silence(&source, || native.sink.try_next_frame().is_some())
            .await
            .context("Native receive disabled with live WHEP demand")?;
        anyhow::ensure!(
            sink.try_next_frame().is_some(),
            "WHEP stopped with an unrelated Native receiver"
        );
        while sink.try_next_frame().is_some() {}
        native.enabled(34, true).await?;
        push(&source, 10).await?;
        native.frames(1)?;
        while sink.try_next_frame().is_some() {}

        let mut disabled = spec.clone();
        disabled.settings.as_mut().unwrap().enabled = Some(false);
        self.desire(20, 21, Some(disabled.clone()));
        anyhow::ensure!(
            self.audio_state(
                21,
                wire::ExecutionStatus::Disabled,
                &disabled,
                wire::MediaActivity::Idle
            )
            .await?
                == id,
            "disable changed identity"
        );
        drain_in_flight(|| {
            sink.try_next_frame().is_some() || native.sink.try_next_frame().is_some()
        })
        .await;
        silence(&source, || {
            sink.try_next_frame().is_some() || native.sink.try_next_frame().is_some()
        })
        .await
        .context("disabled source receive window")?;
        self.desire(20, 22, Some(spec.clone()));
        anyhow::ensure!(
            self.audio_state(
                22,
                wire::ExecutionStatus::Installed,
                &spec,
                wire::MediaActivity::Active
            )
            .await?
                == id,
            "resume changed identity"
        );
        push(&source, 10).await?;
        anyhow::ensure!(
            sink.try_next_frame().is_some(),
            "resumed source did not deliver"
        );
        native.frames(1)?;
        self.desire(20, 23, None);
        let absent = self.confirmed(20, 23).await?;
        anyhow::ensure!(
            absent.rejection.is_none()
                && matches!(absent.value, Some(wire::confirmed_state::Value::Absent(_))),
            "audio cutoff did not complete"
        );
        drain_in_flight(|| {
            sink.try_next_frame().is_some() || native.sink.try_next_frame().is_some()
        })
        .await;
        silence(&source, || {
            sink.try_next_frame().is_some() || native.sink.try_next_frame().is_some()
        })
        .await
        .context("retired source receive window")?;
        native.absent(34, wire::AbsenceReason::SourceEnded).await?;
        native.peer.desire(30, 35, None);
        native.absent(35, wire::AbsenceReason::Gone).await?;
        native.peer.peer.close()?;
        receiver.close()?;
        Ok(())
    }
}

pub(super) async fn prove_whip_whep_opus(
    host: &NativeHost,
    server: IpAddr,
    shards: usize,
    execution: Option<&pulsebeam_runtime::rt::MigrationHandle>,
    tcp_only: bool,
) -> anyhow::Result<()> {
    use pulsebeam_rtc_simulation::{CryptoOptions, RtcConfiguration};
    let cross_shard = shards > 1;
    let registered_before = pulsebeam::sim_metrics::routing_counter("rtc_publisher_registered");
    let whep_registered_before = pulsebeam::sim_metrics::routing_counter("rtc_whep_registered");
    let whep_admitted_before = pulsebeam::sim_metrics::routing_counter("rtc_whep_rtp_admitted");
    let whep_tcp_before = pulsebeam::sim_metrics::routing_counter("rtc_whep_tcp_enqueued");
    let factory = host.raw_peer_factory(None)?;

    let peer_config = || {
        let mut config: RtcConfiguration = PeerConfiguration::default().into();
        config.options.crypto_options = CryptoOptions::prefer_gcm();
        config
    };
    let open_whip = |identity: &'static str| {
        let factory = &factory;
        let config = peer_config();
        async move {
            let publisher = factory.create_peer_connection_with_configuration(config)?;
            let source = factory.create_encoded_audio_source(1)?;
            let track = factory.create_encoded_audio_track("whip-opus", &source)?;
            let sender =
                publisher.add_audio_transceiver(&track, RtpTransceiverDirection::SendOnly)?;
            let opus = publisher
                .audio_sender_capabilities()?
                .into_iter()
                .find(|codec| {
                    codec.name().eq_ignore_ascii_case("opus")
                        && codec
                            .parameters()
                            .iter()
                            .any(|param| param.key == "stereo" && param.value == "0")
                })
                .context("WHIP Opus capability")?;
            sender.set_audio_codec_preferences(&[opus])?;
            let resource = connect_sdp_peer(
                &publisher,
                server,
                "whip?room=native-state-wire&track=audio.whip-opus",
                identity,
                &["join", "publish"],
            )
            .await?;
            wait_sdp_dtls(
                &publisher,
                sender.mid().context("WHIP negotiated MID")?.as_bytes(),
            )
            .await?;
            push(&source, 20).await?;
            Ok::<_, anyhow::Error>((publisher, source, sender, resource))
        }
    };
    let (mut publisher, source, sender, whip) = open_whip("whip-speaker").await?;
    let counter = pulsebeam::sim_metrics::routing_counter;
    if !cross_shard {
        let (mut peer, _, _, resource) = open_whip("other-whip-speaker").await?;
        anyhow::ensure!(
            counter("rtc_publisher_registered").saturating_sub(registered_before) == 2,
            "both WHIP Opus connections must be registered concurrently on one shard"
        );
        // The same-shard scenario has only two connection slots. The WHEP
        // admission below reuses this slot while the first WHIP stays live.
        resource.delete().await?;
        peer.close()?;
    }

    let mut receiver = factory.create_peer_connection_with_configuration(peer_config())?;
    let receiver_source = factory.create_encoded_audio_source(1)?;
    let receiver_track = factory.create_encoded_audio_track("whep-opus", &receiver_source)?;
    let receive =
        receiver.add_audio_transceiver(&receiver_track, RtpTransceiverDirection::ReceiveOnly)?;
    let route = if cross_shard {
        "fabric_rtp_opus_shard_enqueued"
    } else {
        "fabric_rtp_opus_local_enqueued"
    };
    let before = counter("fabric_whep_rtp_enqueued");
    let before_route = counter(route);
    let whep = connect_sdp_peer(
        &receiver,
        server,
        "whep?track=native-state-wire.whip-speaker.audio.whip-opus",
        "whep-whip-listener",
        &["subscribe"],
    )
    .await?;
    let sink = receive.receiver().attach_encoded_audio_sink()?;
    wait_sdp_dtls(
        &receiver,
        receive.mid().context("WHEP negotiated MID")?.as_bytes(),
    )
    .await?;
    for (peer, media, resource, direction) in [
        (
            &publisher,
            &sender,
            &whip,
            RtpTransceiverDirection::SendOnly,
        ),
        (
            &receiver,
            &receive,
            &whep,
            RtpTransceiverDirection::ReceiveOnly,
        ),
    ] {
        let mid = media.mid().context("WHIP/WHEP negotiated MID")?;
        anyhow::ensure!(media.current_direction() == Some(direction));
        let section = client::inspect(&resource.answer)?
            .into_iter()
            .find(|section| section.mid == mid && section.kind == client::Kind::Audio)
            .context("applied Opus media section")?;
        anyhow::ensure!(
            matches!(section.codecs.as_slice(), [codec] if codec.parameters.name == "opus" && codec.parameters.clock_rate == 48_000),
            "wrong Opus answer: {section:?}"
        );
        assert_opus_gcm(peer, &mid)?;
    }
    let udp = host.observe_udp_rtp(server);
    let corpus = quality_corpus_audio(QualityAudioSource::One);
    const MIN_ENCODED_FRAMES: usize = 5;
    let expected = corpus.frame(0).context("current Opus fixture")?.opus_packet;
    let previous = corpus
        .frame(1)
        .context("pre-move Opus fixture")?
        .opus_packet;
    let moved_publisher = if let Some(execution) = execution {
        anyhow::ensure!(previous != expected, "distinct pre- and post-move payloads");
        let (id, worker, generation) = rtc_placement(execution, |id, _| id >= shards).await?;
        let destination = (0..shards)
            .find(|&candidate| candidate != worker)
            .context("second execution worker")?;
        let (moved, published) = pulsebeam_runtime::join!(
            execution.move_service(id, destination),
            push_payload(&source, 20, previous),
        );
        moved.context("move live WHIP connection")?;
        published?;
        let (_, worker, next_generation) = rtc_placement(execution, |candidate, current| {
            candidate == id && current > generation
        })
        .await?;
        anyhow::ensure!(worker == destination && next_generation > generation);
        Some((execution, id, destination, next_generation))
    } else {
        None
    };
    let moved_whep =
        if let Some((execution, publisher_id, publisher_worker, publisher_generation)) =
            moved_publisher
        {
            push_payload(&source, 10, previous).await?;
            anyhow::ensure!(counter("rtc_whep_rtp_admitted") > whep_admitted_before);
            anyhow::ensure!(
                std::iter::from_fn(|| sink.try_next_frame()).any(|frame| frame.data == previous),
                "WHEP did not receive authenticated Opus before its move"
            );
            let (id, worker, generation) =
                rtc_placement(execution, |id, _| id >= shards && id != publisher_id).await?;
            let destination = (0..shards)
                .find(|&candidate| candidate != worker)
                .context("second WHEP execution worker")?;
            let admitted = counter("rtc_whep_rtp_admitted");
            let (moved, published) = pulsebeam_runtime::join!(
                execution.move_service(id, destination),
                push_payload(&source, 12, previous),
            );
            moved.context("move live WHEP connection")?;
            published?;
            let moved = rtc_placement(execution, |candidate, current| {
                candidate == id && current > generation
            })
            .await?;
            let unchanged = rtc_placement(execution, |id, _| id == publisher_id).await?;
            anyhow::ensure!(
                moved.1 == destination
                    && unchanged == (publisher_id, publisher_worker, publisher_generation)
            );
            Some((execution, id, admitted))
        } else {
            None
        };
    push_payload(&source, 20, expected).await?;
    let udp = udp.peaks();
    let mut first = None;
    let mut frames = 0;
    while let Some(frame) = sink.try_next_frame() {
        if execution.is_some() && frame.data == previous {
            continue;
        }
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
        frames >= MIN_ENCODED_FRAMES
            && counter("fabric_whep_rtp_enqueued") > before
            && counter(route) > before_route,
        "WHIP-to-WHEP Fabric route {route}: {frames} frames, {} Fabric enqueues, UDP {udp:?}",
        counter("fabric_whep_rtp_enqueued").saturating_sub(before)
    );
    if tcp_only {
        anyhow::ensure!(
            counter("rtc_whep_tcp_enqueued") > whep_tcp_before && udp.received == 0,
            "expected protected WHEP egress on its registered ICE-TCP flow, not UDP {udp:?}"
        );
    } else {
        anyhow::ensure!(
            [udp.sent, udp.received]
                .into_iter()
                .all(|bytes| (31..=1_232).contains(&bytes)),
            "protected WHIP/WHEP Opus exceeded the UDP limit or was not observed: {udp:?}",
        );
    }

    anyhow::ensure!(
        counter("rtc_publisher_registered").saturating_sub(registered_before)
            == if cross_shard { 1 } else { 2 },
        "a WHIP Opus session was not registered or unexpectedly registered again"
    );
    anyhow::ensure!(
        counter("rtc_whep_registered").saturating_sub(whep_registered_before) == 1
            && counter("rtc_whep_rtp_admitted")
                > moved_whep.map_or(whep_admitted_before, |(_, _, admitted)| admitted),
        "WHEP did not keep admitting Opus through its registered owner"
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
    if let Some((execution, id, _)) = moved_whep {
        wait_rtc_retirement(execution, id)
            .await
            .context("moved WHEP DELETE")?;
    }
    let after_delete = corpus
        .frame(2)
        .context("post-delete Opus fixture")?
        .opus_packet;
    anyhow::ensure!(after_delete != expected && after_delete != previous);
    push_payload(&source, 6, after_delete).await?;
    anyhow::ensure!(
        std::iter::from_fn(|| sink.try_next_frame()).all(|frame| frame.data != after_delete),
        "retired WHEP received new Opus from its still-active source"
    );
    whip.delete().await?;
    if let Some((execution, id, ..)) = moved_publisher {
        wait_rtc_retirement(execution, id)
            .await
            .context("moved WHIP DELETE")?;
    }
    receiver.close()?;
    publisher.close()?;
    Ok(())
}

pub(super) async fn wait_rtc_retirement(
    execution: &pulsebeam_runtime::rt::MigrationHandle,
    id: usize,
) -> anyhow::Result<()> {
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        while !execution.with_snapshot(|snapshot| {
            snapshot.is_some_and(|snapshot| {
                snapshot
                    .workers
                    .iter()
                    .all(|worker| worker.services.iter().all(|service| service.id != id))
            })
        }) {
            pulsebeam_runtime::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("registered RTC owner did not retire")
}

pub(super) async fn rtc_placement(
    execution: &pulsebeam_runtime::rt::MigrationHandle,
    matches: impl Fn(usize, u64) -> bool,
) -> anyhow::Result<(usize, usize, u64)> {
    pulsebeam_runtime::time::timeout(Duration::from_secs(2), async {
        loop {
            let resident = execution.with_snapshot(|snapshot| {
                snapshot?.workers.iter().find_map(|worker| {
                    worker
                        .services
                        .iter()
                        .find(|service| matches(service.id, service.generation))
                        .map(|service| {
                            assert!(
                                service
                                    .service_type
                                    .ends_with("::participant::owner::RtcOwner"),
                                "RTC admission published a non-RTC resident: {service:?}"
                            );
                            (service.id, worker.worker, service.generation)
                        })
                })
            });
            if let Some(resident) = resident {
                return resident;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("registered RTC placement")
}

fn assert_opus_gcm(peer: &PeerConnection, mid: &str) -> anyhow::Result<()> {
    let transport = peer
        .dtls_transport_by_mid(mid.as_bytes())
        .context("installed Opus transport")?;
    anyhow::ensure!(
        matches!(
            transport.information().srtp_cipher_suite(),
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
