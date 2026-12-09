//! Standalone stock H.264 products. RTP framing and repair belong to the shared packet stages.

use std::sync::{Arc, Mutex};

use crate::{Error, FrameMetadata, H264Frame, I420Frame, InputFrame, OutputFrame};
use pulsebeam_webrtc_sys as rtc;

const MAX_ENCODER_BITRATE_KBPS: u32 = i32::MAX.cast_unsigned() / 1_000;
const NATIVE_H264_CODEC_TYPE: i32 = 4; // kVideoCodecH264 in the SDK settings ABI.

#[derive(Debug)]
pub(crate) struct H264AccessUnit {
    pub sampling_timestamp: u32,
    pub rotation_degrees: u16,
    pub frame: H264Frame,
}

pub(crate) struct H264InputCodec(InputCodec);

enum InputCodec {
    I420(H264Encoder),
    Encoded,
}

impl H264InputCodec {
    /// One fixed-size, single-layer constrained-baseline encoder. Construct a
    /// new product when the encoding dimensions change.
    pub(crate) fn i420(
        environment: &rtc::Environment,
        width: u16,
        height: u16,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, Error> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(invalid(
                "H.264 encoding requires nonzero even I420 dimensions",
            ));
        }
        // OpenH264 receives a signed bitrate in bits/s from libwebrtc.
        if fps == 0 || !(1..=MAX_ENCODER_BITRATE_KBPS).contains(&bitrate_kbps) {
            return Err(invalid("invalid H.264 framerate or bitrate"));
        }
        let factory = rtc::VideoEncoderFactoryHandle::builtin().map_err(native)?;
        let mut product = factory
            .create_encoder(environment, &h264_format())
            .map_err(native)?;
        let mut codec = rtc::OwnedVideoCodec::default();
        let mut fields = codec.fields();
        fields.codec_type = rtc::VideoCodecType::H264;
        fields.width = width;
        fields.height = height;
        fields.max_framerate = fps;
        fields.start_bitrate_kbps = bitrate_kbps;
        fields.max_bitrate_kbps = bitrate_kbps;
        fields.frame_drop_enabled = true;
        fields.active = true;
        fields.codec_specific = Some(rtc::VideoCodecSpecificConfiguration::H264 {
            key_frame_interval: 0,
            temporal_layers: 1,
        });
        codec.set_fields(&fields).map_err(native)?;
        status(
            "initialize H.264 encoder",
            product.initialize(
                &codec,
                rtc::VideoEncoderSettingsValue {
                    loss_notification: false,
                    number_of_cores: 1,
                    // Mode 1 does not constrain slice size to a packet budget.
                    max_payload_size: 0,
                    encoder_thread_limit: Some(1),
                },
            ),
        )?;
        let output = Arc::new(CallbackSlot::default());
        let callback = rtc::EncodedImageCallbackSink::new(EncodedOutput(Arc::clone(&output)));
        status(
            "register H.264 encoder callback",
            product.register_callback(Some(&callback)),
        )?;
        Ok(Self(InputCodec::I420(H264Encoder {
            product,
            output,
            dimensions: (u32::from(width), u32::from(height)),
            keyframe_requested: false,
        })))
    }

    pub(crate) fn encoded() -> Self {
        Self(InputCodec::Encoded)
    }

    /// The caller supplies the 90 kHz sampling timestamp, separately from
    /// capture time. Encoded input moves through uninspected; only the raw
    /// encoder can fulfill a keyframe request here.
    pub(crate) fn encode(
        &mut self,
        frame: InputFrame,
        sampling_timestamp: u32,
        request_keyframe: bool,
    ) -> Result<Option<H264AccessUnit>, Error> {
        match (&mut self.0, frame) {
            (InputCodec::I420(encoder), InputFrame::I420 { frame }) => {
                encoder.encode(frame, sampling_timestamp, request_keyframe)
            }
            (InputCodec::Encoded, InputFrame::H264 { frame }) => Ok(Some(H264AccessUnit {
                sampling_timestamp,
                rotation_degrees: 0,
                frame,
            })),
            _ => Err(invalid("input does not match the configured H.264 codec")),
        }
    }
}

struct H264Encoder {
    product: rtc::OwnedVideoEncoder,
    output: Arc<CallbackSlot<EncodedPicture>>,
    dimensions: (u32, u32),
    keyframe_requested: bool,
}

impl H264Encoder {
    fn encode(
        &mut self,
        frame: I420Frame,
        sampling_timestamp: u32,
        request_keyframe: bool,
    ) -> Result<Option<H264AccessUnit>, Error> {
        self.keyframe_requested |= request_keyframe;
        if (frame.width, frame.height) != self.dimensions {
            return Err(invalid("I420 dimensions do not match the H.264 encoder"));
        }
        let rotation = rotation(frame.rotation_degrees)?;
        let input = rtc::VideoFrame::i420(
            frame.width,
            frame.height,
            frame.data,
            frame.timestamp_us,
            sampling_timestamp,
        )
        .map_err(invalid)?
        .with_rotation(rotation);
        let input = rtc::RawVideoFrame::from_legacy(&input).map_err(native)?;
        let kind = if self.keyframe_requested {
            rtc::EncodedImageFrameType::Key
        } else {
            rtc::EncodedImageFrameType::Delta
        };
        let Some(encoded) = self
            .output
            .call(sampling_timestamp, "encode H.264 picture", || {
                Ok(self.product.encode(&input, Some(&[kind])))
            })?
        else {
            return Ok(None);
        };
        let encoded = encoded.into_frame(frame.timestamp_us)?;
        if encoded.keyframe {
            self.keyframe_requested = false;
        }
        Ok(Some(H264AccessUnit {
            sampling_timestamp,
            rotation_degrees: frame.rotation_degrees,
            frame: encoded,
        }))
    }
}

struct EncodedPicture {
    image: rtc::EncodedImage,
    metadata: rtc::EncodedImageMetadata,
    info: Option<rtc::OwnedCodecSpecificInfo>,
}

impl EncodedPicture {
    fn into_frame(self, timestamp_us: i64) -> Result<H264Frame, Error> {
        let temporal = self
            .info
            .and_then(|info| match info.fields().codec_specific {
                Some(rtc::CodecSpecificParameters::H264 {
                    temporal_idx,
                    base_layer_sync,
                    ..
                }) => Some((temporal_idx, base_layer_sync)),
                _ => None,
            });
        if self.image.is_empty() {
            return Err(native("stock H.264 callback produced an empty access unit"));
        }
        Ok(H264Frame {
            timestamp_us,
            width: u16::try_from(self.metadata.width).map_err(native)?,
            height: u16::try_from(self.metadata.height).map_err(native)?,
            keyframe: self.image.is_key(),
            temporal_index: temporal.and_then(|(index, _)| (index != u8::MAX).then_some(index)),
            base_layer_sync: temporal.is_some_and(|(_, sync)| sync),
            payload: self.image.to_vec(),
        })
    }
}

struct EncodedOutput(Arc<CallbackSlot<EncodedPicture>>);

impl rtc::EncodedImageCallbackProvider for EncodedOutput {
    fn encoded(
        &self,
        image: rtc::EncodedImage,
        info: Option<rtc::OwnedCodecSpecificInfo>,
    ) -> rtc::EncodedImageCallbackResult {
        let metadata = image.metadata();
        let stored = self.0.store(metadata.rtp_timestamp, || EncodedPicture {
            image,
            metadata,
            info,
        });
        rtc::EncodedImageCallbackResult {
            error: if stored {
                rtc::EncodedImageCallbackError::Ok
            } else {
                rtc::EncodedImageCallbackError::SendFailed
            },
            frame_id: 0,
            drop_next_frame: false,
        }
    }

    fn frame_dropped(&self, _: u32, _: i32, _: bool) {}
}

pub(crate) struct H264Decoder {
    product: rtc::OwnedVideoDecoder,
    output: Arc<CallbackSlot<DecodedPicture>>,
}

impl H264Decoder {
    pub(crate) fn new(environment: &rtc::Environment) -> Result<Self, Error> {
        let factory = rtc::VideoDecoderFactoryHandle::builtin().map_err(native)?;
        let mut product = factory
            .create_decoder(environment, &h264_format())
            .map_err(native)?;
        let mut settings = rtc::OwnedVideoDecoderSettings::default();
        let mut fields = settings.fields();
        fields.codec_type = NATIVE_H264_CODEC_TYPE;
        fields.number_of_cores = 1;
        settings.set_fields(fields).map_err(native)?;
        if !product.configure(&settings) {
            return Err(native("configure stock H.264 decoder"));
        }
        let output = Arc::new(CallbackSlot::default());
        let callback = rtc::DecodedImageCallbackSink::new(DecodedOutput(Arc::clone(&output)));
        status(
            "register H.264 decoder callback",
            product.register_callback(Some(&callback)),
        )?;
        Ok(Self { product, output })
    }

    /// Decode one complete, ordered low-delay access unit released by the
    /// shared depacketizer. The codec supplies pixels, not a capture clock or
    /// rotation; those are supplied by the caller independently of RTP time.
    pub(crate) fn decode(
        &mut self,
        sampling_timestamp: u32,
        payload: Vec<u8>,
        timestamp_us: i64,
        rotation_degrees: u16,
    ) -> Result<(OutputFrame, FrameMetadata), Error> {
        rotation(rotation_degrees)?;
        if payload.is_empty() || payload.len() > pulsebeam_core::h264::MAX_ACCESS_UNIT_SIZE {
            return Err(invalid("invalid H.264 access unit size"));
        }
        let mut image = rtc::EncodedImage::default();
        let mut metadata = image.metadata();
        metadata.rtp_timestamp = sampling_timestamp;
        image.set_metadata(&metadata).map_err(native)?;
        image.set_buffer(&rtc::EncodedVideoBuffer::from_owned_bytes(payload));
        let decoded = self
            .output
            .call(sampling_timestamp, "decode H.264 picture", || {
                self.product.decode(&image, 0).map_err(native)
            })?
            .ok_or_else(|| native("stock H.264 decoder produced no picture"))?
            .map_err(native)?;
        Ok((
            OutputFrame::I420 {
                frame: I420Frame {
                    width: decoded.width,
                    height: decoded.height,
                    timestamp_us,
                    data: decoded.buffer.into_bytes(),
                    rotation_degrees,
                },
            },
            FrameMetadata {
                rtp_timestamp: Some(sampling_timestamp),
                ..FrameMetadata::default()
            },
        ))
    }
}

type DecodedPicture = Result<rtc::VideoFrame, rtc::RawVideoError>;
struct DecodedOutput(Arc<CallbackSlot<DecodedPicture>>);

impl rtc::DecodedImageCallbackProvider for DecodedOutput {
    fn decoded(&self, frame: &mut rtc::RawVideoFrame) -> i32 {
        if self
            .0
            .store(frame.metadata().rtp_timestamp, || frame.to_legacy())
        {
            0
        } else {
            -1
        }
    }
}

// The selected stock products deliver callbacks inside Encode/Decode. The
// native product retains its sink through teardown; the sink owns just this
// one per-call slot, never the product. No codec call runs under the lock.
struct CallbackSlot<T>(Mutex<Option<Pending<T>>>);

struct Pending<T> {
    timestamp: u32,
    output: Option<T>,
}

impl<T> Default for CallbackSlot<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> CallbackSlot<T> {
    fn call(
        &self,
        timestamp: u32,
        operation: &str,
        invoke: impl FnOnce() -> Result<i32, Error>,
    ) -> Result<Option<T>, Error> {
        *self.0.lock().map_err(native)? = Some(Pending {
            timestamp,
            output: None,
        });
        let result = invoke();
        let output = self
            .0
            .lock()
            .map_err(native)?
            .take()
            .and_then(|pending| pending.output);
        status(operation, result?)?;
        Ok(output)
    }

    fn store(&self, timestamp: u32, output: impl FnOnce() -> T) -> bool {
        let Ok(mut slot) = self.0.lock() else {
            return false;
        };
        let Some(pending) = slot.as_mut() else {
            return false;
        };
        if pending.timestamp != timestamp || pending.output.is_some() {
            return false;
        }
        pending.output = Some(output());
        true
    }
}

fn h264_format() -> rtc::SdpVideoFormat {
    // A native factory descriptor only, not SDP signaling.
    rtc::SdpVideoFormat::from(
        &rtc::VideoCodecFormat::new("H264")
            .with_parameter("packetization-mode", "1")
            .with_parameter("profile-level-id", "42e01f"),
    )
}

fn rotation(degrees: u16) -> Result<rtc::VideoRotation, Error> {
    match degrees {
        0 => Ok(rtc::VideoRotation::None),
        90 => Ok(rtc::VideoRotation::Clockwise90),
        180 => Ok(rtc::VideoRotation::Clockwise180),
        270 => Ok(rtc::VideoRotation::Clockwise270),
        _ => Err(invalid("rotation must be 0, 90, 180 or 270 degrees")),
    }
}

fn status(operation: &str, code: i32) -> Result<(), Error> {
    if code == 0 {
        Ok(())
    } else {
        Err(native(format!("{operation}: native status {code}")))
    }
}

fn invalid(error: impl ToString) -> Error {
    Error::InvalidInput(error.to_string())
}

fn native(error: impl ToString) -> Error {
    Error::Rtc(error.to_string())
}

#[cfg(test)]
mod tests;
