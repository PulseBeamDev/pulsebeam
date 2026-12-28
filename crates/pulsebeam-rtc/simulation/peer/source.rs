//! Session-owned sources for the WebRTC test peer.
use pulsebeam_webrtc_sys as rtc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::observation_types::{
    AudioInput, Encoding, H264Frame, InputFrame, VideoInput, VideoSourceConfig,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Audio(AudioInput),
    Video(VideoInput),
}

#[derive(Clone)]
#[expect(
    clippy::disallowed_types,
    reason = "notify the independent producer when its peer closes"
)]
pub(crate) struct WebRtcProducer {
    pub id: rtc::SessionSourceId,
    pub kind: SourceKind,
    pub encodings: Vec<Encoding>,
    closed: Arc<AtomicBool>,
}

pub(crate) struct WebRtcSource {
    pub producer: WebRtcProducer,
    pub sender: rtc::SessionSenderId,
    pub transceiver: rtc::SessionTransceiverId,
    pub active: bool,
    owns_producer: bool,
}

fn invalid(message: impl Into<String>) -> rtc::PeerError {
    rtc::PeerError {
        kind: rtc::PeerErrorKind::InvalidParameter,
        message: message.into(),
    }
}

fn native(error: impl std::fmt::Display) -> rtc::PeerError {
    rtc::PeerError {
        kind: rtc::PeerErrorKind::Internal,
        message: error.to_string(),
    }
}

fn native_bitrate(rate: Option<u32>) -> Result<Option<i32>, rtc::PeerError> {
    rate.map(i32::try_from)
        .transpose()
        .map_err(|_| invalid("bitrate exceeds the WebRTC i32 range"))
}

pub(crate) fn validate_encodings(config: &VideoSourceConfig) -> Result<(), rtc::PeerError> {
    if !(1..=3).contains(&config.encodings.len()) {
        return Err(invalid("video requires one to three encodings"));
    }
    if !config.dependency_descriptor
        && config
            .encodings
            .iter()
            .any(|value| value.temporal_layers > 1)
    {
        return Err(invalid("layered H264 requires dependency descriptors"));
    }
    if config.encodings.len() > 1
        && config
            .encodings
            .iter()
            .any(|value| value.temporal_layers == 3)
        && (config.encodings.len() != 3
            || config
                .encodings
                .iter()
                .any(|value| value.temporal_layers != 3))
    {
        return Err(invalid(
            "layered H264 simulcast requires three L1T3 encodings",
        ));
    }
    for value in &config.encodings {
        if !matches!(value.temporal_layers, 1 | 3) {
            return Err(invalid("H264 supports L1T1 or L1T3"));
        }
        if !value.scale_down_by.is_finite() || value.scale_down_by < 1.0 {
            return Err(invalid("scale down factor must be finite and at least one"));
        }
        if value
            .max_framerate
            .is_some_and(|rate| !rate.is_finite() || rate <= 0.0)
        {
            return Err(invalid("maximum frame rate must be finite and positive"));
        }
        native_bitrate(value.max_bitrate_bps)?;
    }
    Ok(())
}

pub(crate) fn encoding_values(
    config: &VideoSourceConfig,
) -> Result<Vec<rtc::RtpEncodingParameters>, rtc::PeerError> {
    validate_encodings(config)?;
    config
        .encodings
        .iter()
        .map(|value| {
            let mut encoding = rtc::RtpEncodingParameters::default();
            if let Some(rid) = &value.rid {
                encoding.set_rid(rid.as_bytes());
            }
            encoding.set_scale_resolution_down_by(Some(value.scale_down_by));
            encoding.set_max_bitrate_bps(native_bitrate(value.max_bitrate_bps)?);
            encoding.set_max_framerate(value.max_framerate);
            encoding.set_num_temporal_layers(Some(i32::from(value.temporal_layers)));
            // The direct L1T1 source contract declares one layer without a
            // scalability-mode override. L1T3 requires the explicit mode.
            encoding
                .set_scalability_mode((value.temporal_layers == 3).then_some(b"L1T3".as_slice()));
            Ok(encoding)
        })
        .collect()
}

impl WebRtcSource {
    pub fn create<R: rtc::SessionRuntime>(
        session: &mut rtc::Session<R>,
        peer: rtc::SessionPeerId,
        track_id: &str,
        kind: SourceKind,
        video: &VideoSourceConfig,
    ) -> Result<Self, rtc::PeerError> {
        Self::create_with_codec(session, peer, track_id, kind, video, None)
    }

    pub fn create_with_codec<R: rtc::SessionRuntime>(
        session: &mut rtc::Session<R>,
        peer: rtc::SessionPeerId,
        track_id: &str,
        kind: SourceKind,
        video: &VideoSourceConfig,
        codec: Option<&[u8]>,
    ) -> Result<Self, rtc::PeerError> {
        let encodings = match kind {
            SourceKind::Audio(_) => Vec::new(),
            SourceKind::Video(_) => encoding_values(video)?,
        };
        let producer = WebRtcProducer::create(session, kind, video)?;
        let id = producer.id;
        let mut init = rtc::RtpTransceiverInit::default();
        init.set_direction(rtc::RtpTransceiverDirectionValue::SendOnly);
        init.set_send_encodings(&encodings);
        let result = match kind {
            SourceKind::Audio(_) => session.publish_audio_with_init(peer, id, track_id, &init),
            SourceKind::Video(_) => session.publish_video_with_init(peer, id, track_id, &init),
        };
        let transceiver = match result {
            Ok(value) => value,
            Err(error) => {
                session.close_source(id)?;
                return Err(native(error));
            }
        };
        let initialized = (|| {
            let sender = session.sender(transceiver)?;
            let media_type = match kind {
                SourceKind::Audio(_) => rtc::MediaType::Audio,
                SourceKind::Video(_) => rtc::MediaType::Video,
            };
            let codecs = crate::observation_types::directional_codec_preferences(
                session, media_type, false, codec,
            )?;
            session
                .set_rtp_codec_preferences(transceiver, &codecs)
                .map_err(native)?;
            Ok(Self {
                producer,
                sender,
                transceiver,
                active: true,
                owns_producer: true,
            })
        })();
        if initialized.is_err() {
            let _ = session.stop_standard(transceiver);
            let _ = session.close_source(id);
        }
        initialized
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "initialize the producer close signal shared with the peer"
)]
impl WebRtcProducer {
    pub fn create<R: rtc::SessionRuntime>(
        session: &mut rtc::Session<R>,
        kind: SourceKind,
        video: &VideoSourceConfig,
    ) -> Result<Self, rtc::PeerError> {
        Self::validate(kind, video)?;
        Ok(Self {
            id: Self::allocate(session, kind, &video.encodings)?,
            kind,
            encodings: video.encodings.clone(),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn validate(kind: SourceKind, video: &VideoSourceConfig) -> Result<(), rtc::PeerError> {
        if matches!(kind, SourceKind::Video(_)) {
            validate_encodings(video)?;
        }
        if kind == SourceKind::Video(VideoInput::EncodedH264)
            && !matches!(video.encodings.len(), 1 | 3)
        {
            return Err(invalid(
                "WebRTC encoded H264 currently admits one or three encodings",
            ));
        }
        Ok(())
    }

    fn allocate<R: rtc::SessionRuntime>(
        session: &mut rtc::Session<R>,
        kind: SourceKind,
        encodings: &[Encoding],
    ) -> Result<rtc::SessionSourceId, rtc::PeerError> {
        match kind {
            SourceKind::Audio(AudioInput::Pcm) => session.create_pcm_source(),
            SourceKind::Audio(AudioInput::EncodedOpus { channels }) => {
                session.create_opus_source(channels)
            }
            SourceKind::Video(VideoInput::I420) => session.create_raw_video_source(),
            SourceKind::Video(VideoInput::EncodedH264) => {
                let profile = match encodings {
                    [value] if value.temporal_layers == 1 => rtc::EncodedVideoProfile::L1T1,
                    [_] => rtc::EncodedVideoProfile::L1T3,
                    [a, b, c] if [a, b, c].iter().all(|value| value.temporal_layers == 3) => {
                        rtc::EncodedVideoProfile::SimulcastL1T3
                    }
                    [_, _, _] => rtc::EncodedVideoProfile::SimulcastL1T1,
                    _ => {
                        return Err(invalid(
                            "WebRTC encoded H264 currently admits one or three encodings",
                        ));
                    }
                };
                session.create_video_source_with_profile(profile)
            }
        }
    }
}

impl WebRtcSource {
    /// Replace the binding-owned bootstrap producer, retaining the sender.
    pub fn replace<R: rtc::SessionRuntime>(
        &mut self,
        session: &mut rtc::Session<R>,
        track_id: &str,
    ) -> Result<(), rtc::PeerError> {
        let producer = WebRtcProducer::create(
            session,
            self.producer.kind,
            &VideoSourceConfig {
                encodings: self.producer.encodings.clone(),
                ..VideoSourceConfig::default()
            },
        )?;
        self.attach(session, producer, track_id, true)
    }

    pub fn borrow<R: rtc::SessionRuntime>(
        &mut self,
        session: &mut rtc::Session<R>,
        producer: &WebRtcProducer,
        track_id: &str,
    ) -> Result<(), rtc::PeerError> {
        producer.ensure_open()?;
        if self.producer.kind != producer.kind || self.producer.encodings != producer.encodings {
            return Err(invalid(
                "producer profile differs from the publication binding",
            ));
        }
        self.attach(session, producer.clone(), track_id, false)
    }

    fn attach<R: rtc::SessionRuntime>(
        &mut self,
        session: &mut rtc::Session<R>,
        producer: WebRtcProducer,
        track_id: &str,
        owns_producer: bool,
    ) -> Result<(), rtc::PeerError> {
        let replaced = match producer.kind {
            SourceKind::Audio(_) => {
                session.replace_audio_source(self.sender, Some(producer.id), track_id)
            }
            SourceKind::Video(_) => {
                session.replace_video_source(self.sender, Some(producer.id), track_id)
            }
        };
        if let Err(error) = replaced {
            if owns_producer {
                let _ = producer.close(session);
            }
            return Err(error);
        }
        let old = std::mem::replace(&mut self.producer, producer);
        let close_old = self.owns_producer && self.active;
        self.active = true;
        self.owns_producer = owns_producer;
        if close_old && let Err(error) = old.close(session) {
            let _ = self.close(session);
            return Err(error);
        }
        Ok(())
    }

    pub fn feedback<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
    ) -> Result<crate::ProducerFeedback, rtc::PeerError> {
        self.producer.feedback(session)
    }

    pub fn set_enabled<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
        enabled: bool,
    ) -> Result<bool, rtc::PeerError> {
        session.set_sender_enabled(self.sender, enabled)
    }

    pub fn encoding_state<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
    ) -> Result<Vec<crate::EncodingState>, rtc::PeerError> {
        Ok(session
            .get_sender_parameters(self.sender)?
            .encodings()
            .into_iter()
            .map(|encoding| crate::EncodingState {
                rid: encoding.rid_bytes(),
                active: encoding.active(),
                max_bitrate_bps: encoding.max_bitrate_bps(),
                max_framerate: encoding.max_framerate(),
                scale_down_by: encoding.scale_resolution_down_by(),
                temporal_layers: encoding.num_temporal_layers(),
                scalability_mode: encoding.scalability_mode_bytes(),
            })
            .collect())
    }

    pub fn set_limits<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
        limits: &[crate::EncodingLimits],
    ) -> Result<Vec<crate::EncodingState>, rtc::PeerError> {
        let mut parameters = session.get_sender_parameters(self.sender)?;
        let mut encodings = parameters.encodings();
        if limits.len() != encodings.len() {
            return Err(invalid("limit count differs from actual WebRTC encodings"));
        }
        for (encoding, limits) in encodings.iter_mut().zip(limits) {
            encoding.set_max_bitrate_bps(native_bitrate(limits.max_bitrate_bps)?);
            encoding.set_max_framerate(limits.max_framerate);
        }
        parameters.set_encodings(&encodings);
        session.set_sender_parameters(self.sender, &parameters)?;
        self.encoding_state(session)
    }
}

impl WebRtcProducer {
    pub fn feedback<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
    ) -> Result<crate::ProducerFeedback, rtc::PeerError> {
        self.ensure_open()?;
        if self.kind != SourceKind::Video(VideoInput::EncodedH264) {
            return Err(rtc::PeerError {
                kind: rtc::PeerErrorKind::UnsupportedOperation,
                message: "producer encoder feedback is specific to encoded H264 input".into(),
            });
        }
        let (keyframe_requested, rates) = session.video_feedback(self.id)?;
        let encoding_keyframes_requested = session
            .video_encoding_keyframe_requests(self.id)?
            .into_iter()
            .take(self.encodings.len())
            .collect();
        let encoder_error = session
            .take_video_encoder_error(self.id)?
            .map(crate::VideoEncoderError::from);
        Ok(crate::ProducerFeedback {
            keyframe_requested,
            encoding_keyframes_requested,
            encoder_error,
            rates: rates.map(|rates| crate::VideoRateControl {
                bitrate_bps: rates.bitrate_bps,
                target_bitrate_bps: rates.target_bitrate_bps,
                framerate_fps: rates.framerate_fps,
                bandwidth_bps: rates.bandwidth_bps,
                bandwidth_limited: rates.bandwidth_limited,
                target_bandwidth_limited: rates.target_bandwidth_limited,
                layer_bitrates_bps: rates
                    .layer_bitrates_bps
                    .into_iter()
                    .map(Vec::from)
                    .collect(),
                target_layer_bitrates_bps: rates
                    .target_layer_bitrates_bps
                    .into_iter()
                    .map(Vec::from)
                    .collect(),
            }),
        })
    }

    pub fn push<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
        frame: InputFrame,
    ) -> Result<(), rtc::PeerError> {
        self.ensure_open()?;
        match (self.kind, frame) {
            (SourceKind::Audio(AudioInput::Pcm), InputFrame::Pcm { frame }) => {
                let channels = u8::try_from(frame.channels)
                    .map_err(|_| invalid("invalid PCM channel count"))?;
                let frame = rtc::AudioPcmFrame::i16_interleaved(
                    frame.sample_rate_hz,
                    channels,
                    frame.timestamp_us,
                    frame.samples,
                )
                .map_err(native)?;
                session.push_pcm(self.id, &frame)
            }
            (SourceKind::Audio(AudioInput::EncodedOpus { .. }), InputFrame::Opus { frame }) => {
                let level = frame
                    .audio_level
                    .map(|level| rtc::OpusAudioLevel::new(level, frame.voice_activity))
                    .transpose()
                    .map_err(native)?;
                let frame = rtc::OpusInputFrame {
                    data: frame.payload,
                    rtp_timestamp: frame.timestamp,
                    samples_per_channel: frame.samples_per_channel,
                };
                if let Some(level) = level {
                    session.push_opus_with_audio_level(self.id, &frame, level)
                } else {
                    session.push_opus(self.id, &frame)
                }
            }
            (SourceKind::Video(VideoInput::I420), InputFrame::I420 { frame }) => {
                let rotation = match frame.rotation_degrees {
                    0 => rtc::VideoRotation::None,
                    90 => rtc::VideoRotation::Clockwise90,
                    180 => rtc::VideoRotation::Clockwise180,
                    270 => rtc::VideoRotation::Clockwise270,
                    _ => return Err(invalid("rotation must be 0, 90, 180 or 270 degrees")),
                };
                let frame = rtc::VideoFrame::i420(
                    frame.width,
                    frame.height,
                    frame.data,
                    frame.timestamp_us,
                    0,
                )
                .map_err(native)?
                .with_rotation(rotation);
                session.push_raw_video(self.id, &frame)
            }
            (SourceKind::Video(VideoInput::EncodedH264), InputFrame::H264 { frame })
                if self.encodings.len() == 1 =>
            {
                let temporal_layers = self
                    .encodings
                    .first()
                    .ok_or_else(|| invalid("source has no encoding"))?
                    .temporal_layers;
                session.push_video(self.id, video_unit(frame, None, temporal_layers)?)
            }
            (SourceKind::Video(VideoInput::EncodedH264), InputFrame::H264Simulcast { frames })
                if self.encodings.len() == 3 =>
            {
                let frames: [H264Frame; 3] = frames
                    .try_into()
                    .map_err(|_| invalid("simulcast requires three genuine access units"))?;
                let [low, middle, high] = self.encodings.as_slice() else {
                    return Err(invalid("simulcast requires three admitted encodings"));
                };
                let [a, b, c] = frames;
                session.push_video_simulcast(
                    self.id,
                    [
                        video_unit(a, Some(0), low.temporal_layers)?,
                        video_unit(b, Some(1), middle.temporal_layers)?,
                        video_unit(c, Some(2), high.temporal_layers)?,
                    ],
                )
            }
            _ => Err(invalid(
                "frame does not match the source's admitted input profile",
            )),
        }
    }

    pub fn close<R: rtc::SessionRuntime>(
        &self,
        session: &mut rtc::Session<R>,
    ) -> Result<(), rtc::PeerError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        session.close_source(self.id)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn ensure_open(&self) -> Result<(), rtc::PeerError> {
        if self.is_closed() {
            return Err(rtc::PeerError {
                kind: rtc::PeerErrorKind::Closed,
                message: "WebRTC producer has been retired".into(),
            });
        }
        Ok(())
    }
}

impl WebRtcSource {
    pub fn close<R: rtc::SessionRuntime>(
        &mut self,
        session: &mut rtc::Session<R>,
    ) -> Result<(), rtc::PeerError> {
        if !self.active {
            return Ok(());
        }
        let detached = if session.transceiver_stopped(self.transceiver)?
            || session.transceiver_stopping(self.transceiver)?
        {
            Ok(())
        } else {
            match self.producer.kind {
                SourceKind::Audio(_) => session.replace_audio_source(self.sender, None, ""),
                SourceKind::Video(_) => session.replace_video_source(self.sender, None, ""),
            }
        };
        // A borrowed producer may keep pushing after detach. If detach fails,
        // stopping this sender must fence that path before retaining the input.
        if detached.is_err()
            && !self.owns_producer
            && let Err(error) = session.stop_standard(self.transceiver)
        {
            // If neither detach nor sender stop succeeds, retire the physical
            // producer and invalidate every borrowed view rather than forward.
            let _ = self.producer.close(session);
            self.active = false;
            return Err(native(error));
        }
        let closed = if self.owns_producer {
            self.producer.close(session)
        } else {
            Ok(())
        };
        self.active = false;
        detached.and(closed)
    }
}

fn video_unit(
    frame: H264Frame,
    simulcast_index: Option<u8>,
    temporal_layers: u8,
) -> Result<rtc::EncodedVideoAccessUnit, rtc::PeerError> {
    if temporal_layers == 3 && !frame.temporal_index.is_some_and(|index| index < 3) {
        return Err(invalid("L1T3 requires explicit temporal indices 0..=2"));
    }
    if temporal_layers == 1 && frame.temporal_index.is_some_and(|index| index != 0) {
        return Err(invalid("L1T1 does not admit enhancement temporal layers"));
    }
    Ok(rtc::EncodedVideoAccessUnit {
        data: frame.payload,
        width: u32::from(frame.width),
        height: u32::from(frame.height),
        timestamp_us: frame.timestamp_us,
        key_frame: frame.keyframe,
        qp: None,
        metadata: rtc::EncodedVideoMetadata {
            // The producer declares its H.264 dependency structure. The agent
            // must not derive base-layer sync from a fabricated GOP schedule.
            codec: rtc::EncodedVideoCodec::H264 {
                base_layer_sync: frame.base_layer_sync,
            },
            simulcast_index,
            // Core accepts an explicit base layer for L1T1; the WebRTC single-
            // layer encoder represents that same stream without a temporal ID.
            temporal_index: if temporal_layers == 1 {
                None
            } else {
                frame.temporal_index
            },
        },
    })
}
