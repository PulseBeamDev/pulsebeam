use std::{
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::ffi;

pub(crate) const CODEC_OK: i32 = 0;
const CODEC_ERROR: i32 = -1;
const CODEC_PARAMETER: i32 = -4;
const CODEC_UNINITIALIZED: i32 = -7;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodecParameter {
    pub key: String,
    pub value: String,
}

/// A scalability mode recognized by the pinned native engine. Recognition is
/// not a codec capability: an encoder must separately advertise support.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoScalabilityMode(String);

impl VideoScalabilityMode {
    pub fn parse(name: &str) -> Result<Self, CodecError> {
        ffi::video_scalability_mode_valid(name)
            .then(|| Self(name.into()))
            .ok_or(CodecError::UnsupportedFormat)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_native(name: String) -> Self {
        // Native serializers emit only names of their declared enum values.
        Self(name)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoCodecFormat {
    pub name: String,
    pub parameters: Vec<CodecParameter>,
    /// Native SdpVideoFormat capability declarations, not a selected mode.
    pub scalability_modes: Vec<VideoScalabilityMode>,
}

impl VideoCodecFormat {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            parameters: Vec::new(),
            scalability_modes: Vec::new(),
        }
    }

    pub fn with_parameter(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.parameters.push(CodecParameter {
            key: key.into(),
            value: value.into(),
        });
        self
    }

    pub fn with_scalability_mode(mut self, mode: VideoScalabilityMode) -> Self {
        self.scalability_modes.push(mode);
        self
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CodecSupport {
    pub supported: bool,
    pub power_efficient: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoResolution {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoFrameType {
    Key,
    Delta,
}

/// An owned plane whose buffer includes row padding, including the final row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoPlane {
    pub stride: usize,
    pub data: Vec<u8>,
}

/// Owned NV12 planes. The UV plane stores interleaved U,V bytes at half
/// resolution, rounding odd dimensions up.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Nv12Planes {
    pub y: VideoPlane,
    pub uv: VideoPlane,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoFrameBuffer {
    data: Vec<u8>,
}

impl VideoFrameBuffer {
    pub fn i420(width: u32, height: u32, data: Vec<u8>) -> Result<Self, CodecError> {
        if width == 0 || height == 0 || data.len() != i420_len(width, height)? {
            return Err(CodecError::InvalidFrame);
        }
        Ok(Self { data })
    }

    /// Convert strided I420 planes to tightly packed I420. Strides must be at
    /// least the visible row width and each plane must have exactly
    /// `stride * rows` bytes, including final-row padding.
    pub fn i420_strided(
        width: u32,
        height: u32,
        y: VideoPlane,
        u: VideoPlane,
        v: VideoPlane,
    ) -> Result<Self, CodecError> {
        let (w, h) = dimensions(width, height)?;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let mut data = Vec::new();
        data.try_reserve_exact(i420_len(width, height)?)
            .map_err(|_| CodecError::InvalidFrame)?;
        append_plane(&mut data, &y, w, h)?;
        append_plane(&mut data, &u, cw, ch)?;
        append_plane(&mut data, &v, cw, ch)?;
        Ok(Self { data })
    }

    /// Convert owned, strided NV12 planes into tightly packed I420 for the
    /// native WebRTC encoder. U and V samples are deinterleaved without
    /// scaling or color conversion.
    pub fn nv12_strided(
        width: u32,
        height: u32,
        y: VideoPlane,
        uv: VideoPlane,
    ) -> Result<Self, CodecError> {
        let (w, h) = dimensions(width, height)?;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        check_plane(&y, w, h)?;
        check_plane(&uv, cw.checked_mul(2).ok_or(CodecError::InvalidFrame)?, ch)?;
        let mut data = Vec::new();
        data.try_reserve_exact(i420_len(width, height)?)
            .map_err(|_| CodecError::InvalidFrame)?;
        append_plane(&mut data, &y, w, h)?;
        for channel in 0..2 {
            for row in uv.data.chunks_exact(uv.stride) {
                for col in 0..cw {
                    data.push(row[2 * col + channel]);
                }
            }
        }
        Ok(Self { data })
    }

    /// Convert the packed I420 buffer to packed NV12 planes. The returned
    /// buffers own their data and may be retained independently of the frame.
    pub fn to_nv12(&self, width: u32, height: u32) -> Result<Nv12Planes, CodecError> {
        let (w, h) = dimensions(width, height)?;
        if self.data.len() != i420_len(width, height)? {
            return Err(CodecError::InvalidFrame);
        }
        let y_len = w.checked_mul(h).ok_or(CodecError::InvalidFrame)?;
        let chroma_len = w
            .div_ceil(2)
            .checked_mul(h.div_ceil(2))
            .ok_or(CodecError::InvalidFrame)?;
        let mut uv = Vec::new();
        uv.try_reserve_exact(chroma_len.checked_mul(2).ok_or(CodecError::InvalidFrame)?)
            .map_err(|_| CodecError::InvalidFrame)?;
        for col in 0..chroma_len {
            uv.push(self.data[y_len + col]);
            uv.push(self.data[y_len + chroma_len + col]);
        }
        Ok(Nv12Planes {
            y: VideoPlane {
                stride: w,
                data: self.data[..y_len].to_vec(),
            },
            uv: VideoPlane {
                stride: w.div_ceil(2) * 2,
                data: uv,
            },
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

/// Clockwise rotation carried as video frame metadata; pixels are not rotated.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u16)]
pub enum VideoRotation {
    #[default]
    None = 0,
    Clockwise90 = 90,
    Clockwise180 = 180,
    Clockwise270 = 270,
}

impl VideoRotation {
    pub(crate) fn from_degrees(degrees: u16) -> Self {
        match degrees {
            90 => Self::Clockwise90,
            180 => Self::Clockwise180,
            270 => Self::Clockwise270,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: i64,
    pub rtp_timestamp: u32,
    pub rotation: VideoRotation,
    pub buffer: VideoFrameBuffer,
}

impl VideoFrame {
    pub fn i420(
        width: u32,
        height: u32,
        data: Vec<u8>,
        timestamp_us: i64,
        rtp_timestamp: u32,
    ) -> Result<Self, CodecError> {
        Ok(Self {
            width,
            height,
            timestamp_us,
            rtp_timestamp,
            rotation: VideoRotation::None,
            buffer: VideoFrameBuffer::i420(width, height, data)?,
        })
    }

    /// Construct an owned NV12 frame, converting to the packed I420 format
    /// used by the injected-video source and decoder callback.
    pub fn nv12(
        width: u32,
        height: u32,
        planes: Nv12Planes,
        timestamp_us: i64,
        rtp_timestamp: u32,
    ) -> Result<Self, CodecError> {
        Ok(Self {
            width,
            height,
            timestamp_us,
            rtp_timestamp,
            rotation: VideoRotation::None,
            buffer: VideoFrameBuffer::nv12_strided(width, height, planes.y, planes.uv)?,
        })
    }

    pub fn to_nv12(&self) -> Result<Nv12Planes, CodecError> {
        self.buffer.to_nv12(self.width, self.height)
    }

    pub fn with_rotation(mut self, rotation: VideoRotation) -> Self {
        self.rotation = rotation;
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedVideoFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub rtp_timestamp: u32,
    pub frame_type: VideoFrameType,
    pub qp: Option<u8>,
}

/// Packetizer metadata for an externally encoded frame. The codec must match
/// the negotiated encoder format. Layer identities are never inferred from size.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedVideoMetadata {
    pub codec: EncodedVideoCodec,
    pub simulcast_index: Option<u8>,
    pub spatial_index: Option<u8>,
    pub temporal_index: Option<u8>,
    pub end_of_picture: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodedVideoCodec {
    Vp8 {
        non_reference: bool,
        layer_sync: bool,
        key_index: Option<u8>,
    },
    Vp9 {
        first_frame_in_picture: bool,
        inter_picture_predicted: bool,
        flexible_mode: bool,
        num_spatial_layers: u8,
        inter_layer_predicted: bool,
        temporal_up_switch: bool,
    },
    H264 {
        /// Native CodecSpecificInfoH264::base_layer_sync: whether this temporal
        /// enhancement frame can synchronize with the base layer. Forwarded to
        /// libwebrtc; this does not calculate dependencies or allocation.
        base_layer_sync: bool,
    },
    Av1,
    H265,
}

impl EncodedVideoMetadata {
    fn ffi(self) -> ffi::FfiEncodedVideoMetadata {
        let (
            codec,
            non_reference,
            layer_sync,
            key_index,
            first_frame_in_picture,
            inter_picture_predicted,
            flexible_mode,
            num_spatial_layers,
            inter_layer_predicted,
            temporal_up_switch,
        ) = match self.codec {
            EncodedVideoCodec::Vp8 {
                non_reference,
                layer_sync,
                key_index,
            } => (
                1,
                non_reference,
                layer_sync,
                key_index.map_or(-1, i32::from),
                false,
                false,
                false,
                1,
                false,
                false,
            ),
            EncodedVideoCodec::Vp9 {
                first_frame_in_picture,
                inter_picture_predicted,
                flexible_mode,
                num_spatial_layers,
                inter_layer_predicted,
                temporal_up_switch,
            } => (
                2,
                false,
                false,
                -1,
                first_frame_in_picture,
                inter_picture_predicted,
                flexible_mode,
                num_spatial_layers,
                inter_layer_predicted,
                temporal_up_switch,
            ),
            EncodedVideoCodec::H264 { base_layer_sync } => (
                3,
                false,
                base_layer_sync,
                -1,
                false,
                false,
                false,
                1,
                false,
                false,
            ),
            EncodedVideoCodec::Av1 => (4, false, false, -1, false, false, false, 1, false, false),
            EncodedVideoCodec::H265 => (5, false, false, -1, false, false, false, 1, false, false),
        };
        ffi::FfiEncodedVideoMetadata {
            codec,
            simulcast_index: self.simulcast_index.map_or(-1, i32::from),
            spatial_index: self.spatial_index.map_or(-1, i32::from),
            temporal_index: self.temporal_index.map_or(-1, i32::from),
            end_of_picture: self.end_of_picture,
            non_reference,
            layer_sync,
            key_index,
            first_frame_in_picture,
            inter_picture_predicted,
            flexible_mode,
            num_spatial_layers,
            inter_layer_predicted,
            temporal_up_switch,
        }
    }
}

/// One native simulcast stream at encoder initialization, in native order.
/// These are engine configuration facts, not a producer allocation or a claim
/// that a particular encoding is currently transmitting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoSimulcastStream {
    pub width: u32,
    pub height: u32,
    pub active: bool,
    pub temporal_layers: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoEncoderSettings {
    pub width: u32,
    pub height: u32,
    pub start_bitrate_bps: u32,
    pub max_bitrate_bps: u32,
    pub min_bitrate_bps: u32,
    pub max_framerate: u32,
    pub cores: u32,
    pub max_payload_size: u32,
    /// Selected mode observed through native VideoCodec::GetScalabilityMode.
    /// Missing means native configuration has not supplied a mode.
    pub scalability_mode: Option<VideoScalabilityMode>,
    /// Raw native H264-specific configuration, not inferred from the mode.
    /// Absent for other codecs. This may differ from per-stream counts.
    pub h264_temporal_layers: Option<u8>,
    /// Raw native SimulcastStream counts, in configured stream order.
    /// Empty when native numberOfSimulcastStreams is zero. Do not infer an
    /// effective H264 count from only its codec-specific field.
    pub simulcast_temporal_layers: Vec<u8>,
    /// Exact native stream geometry and activation at initialization. Empty
    /// when native numberOfSimulcastStreams is zero; do not guess a stream from
    /// the outer dimensions. Current bitrate guidance is reported separately.
    pub simulcast_streams: Vec<VideoSimulcastStream>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoRateControl {
    /// Effective encoder allocation, after any native bitrate adjustment.
    pub bitrate_bps: u32,
    /// Native target allocation before encoder bitrate adjustment. This is
    /// observed from SetRates, not copied from the caller allocator's request.
    pub target_bitrate_bps: u32,
    pub framerate_fps: f64,
    pub bandwidth_bps: u64,
    pub bandwidth_limited: bool,
    pub target_bandwidth_limited: bool,
    /// Native bitrate allocation by spatial/simulcast slot then temporal layer.
    /// Cells are per-layer, not cumulative. `None` preserves an unset cell;
    /// `Some(0)` preserves an explicitly zero allocation. No VLA is inferred.
    pub layer_bitrates_bps: [[Option<u32>; 4]; 5],
    /// Exact native target cells, independently preserving absence and zero.
    /// Native simulcast adapters may slice these before product delivery.
    pub target_layer_bitrates_bps: [[Option<u32>; 4]; 5],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VideoEncoderInfo {
    pub implementation_name: String,
    pub hardware_accelerated: bool,
    pub supports_native_handle: bool,
    pub supports_simulcast: bool,
    /// Native encoder frame-rate fractions for five spatial/simulcast slots.
    /// Each vector describes cumulative temporal layers, with 0 meaning 0%
    /// and 255 meaning 100%. An empty vector means unspecified frame rates.
    /// `None` retains the engine's default single full-rate temporal layer.
    /// These are encoder capability facts, not a producer VLA declaration;
    /// libwebrtc computes allocation and generates negotiated VLA itself.
    pub fps_allocation: Option<[Vec<u8>; 5]>,
}

impl VideoEncoderInfo {
    pub(crate) fn into_native(self) -> crate::OwnedVideoEncoderInfo {
        let mut result = crate::OwnedVideoEncoderInfo::default();
        let mut fields = result.fields();
        fields.implementation_name = self.implementation_name.into_bytes();
        fields.is_hardware_accelerated = self.hardware_accelerated;
        fields.supports_native_handle = self.supports_native_handle;
        fields.supports_simulcast = self.supports_simulcast;
        if let Some(fps) = self.fps_allocation {
            fields.fps_allocation = fps;
        }
        result.set_fields(fields);
        result
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecError {
    UnsupportedFormat,
    ConstructionFailed,
    InvalidConfiguration,
    InvalidFrame,
    CallbackUnavailable,
    Released,
    ProviderPanicked,
    FormatProjection(crate::VideoFactoryQueryError),
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}",
            match self {
                Self::UnsupportedFormat => "unsupported codec format",
                Self::ConstructionFailed => "codec construction failed",
                Self::InvalidConfiguration => "invalid codec configuration",
                Self::InvalidFrame => "invalid video frame",
                Self::CallbackUnavailable => "codec output callback is unavailable",
                Self::Released => "codec has been released",
                Self::ProviderPanicked => "codec provider panicked",
                Self::FormatProjection(_) =>
                    "complete native format is not representable by the legacy codec provider",
            }
        )
    }
}

impl std::error::Error for CodecError {}

impl crate::encoded_video::InputEncoder {
    fn initialize_value(
        &mut self,
        codec: crate::OwnedVideoCodec,
        settings: crate::VideoEncoderSettingsValue,
    ) -> Result<i32, CodecError> {
        let v = codec.fields();
        let bps = |kbps: u32| {
            kbps.checked_mul(1000)
                .ok_or(CodecError::InvalidConfiguration)
        };
        let streams = v
            .simulcast_streams
            .get(..usize::from(v.number_of_simulcast_streams))
            .ok_or(CodecError::InvalidConfiguration)?;
        self.initialize(VideoEncoderSettings {
            width: u32::from(v.width),
            height: u32::from(v.height),
            start_bitrate_bps: bps(v.start_bitrate_kbps)?,
            max_bitrate_bps: bps(v.max_bitrate_kbps)?,
            min_bitrate_bps: bps(v.min_bitrate_kbps)?,
            max_framerate: v.max_framerate,
            cores: u32::try_from(settings.number_of_cores)
                .map_err(|_| CodecError::InvalidConfiguration)?,
            max_payload_size: u32::try_from(settings.max_payload_size)
                .map_err(|_| CodecError::InvalidConfiguration)?,
            scalability_mode: v.scalability_mode,
            h264_temporal_layers: match v.codec_specific {
                Some(crate::VideoCodecSpecificConfiguration::H264 {
                    temporal_layers, ..
                }) => Some(temporal_layers),
                _ => None,
            },
            simulcast_temporal_layers: streams.iter().map(|s| s.temporal_layers).collect(),
            simulcast_streams: streams
                .iter()
                .map(|s| {
                    Ok(VideoSimulcastStream {
                        width: u32::try_from(s.width)
                            .map_err(|_| CodecError::InvalidConfiguration)?,
                        height: u32::try_from(s.height)
                            .map_err(|_| CodecError::InvalidConfiguration)?,
                        active: s.active,
                        temporal_layers: s.temporal_layers,
                    })
                })
                .collect::<Result<_, CodecError>>()?,
        })?;
        Ok(CODEC_OK)
    }
    fn set_rates_value(&mut self, rates: crate::OwnedVideoRateControl) -> Result<(), CodecError> {
        let v = rates.fields();
        let bandwidth_bps = match v.bandwidth_allocation {
            crate::DataRate::BitsPerSecond(v) => {
                u64::try_from(v).map_err(|_| CodecError::InvalidConfiguration)?
            }
            _ => return Err(CodecError::InvalidConfiguration),
        };
        self.set_rates(VideoRateControl {
            bitrate_bps: v
                .effective
                .sum_bps()
                .ok_or(CodecError::InvalidConfiguration)?,
            target_bitrate_bps: v.target.sum_bps().ok_or(CodecError::InvalidConfiguration)?,
            framerate_fps: v.framerate_fps,
            bandwidth_bps,
            bandwidth_limited: v.effective.bandwidth_limited,
            target_bandwidth_limited: v.target.bandwidth_limited,
            layer_bitrates_bps: v.effective.layer_bitrates_bps,
            target_layer_bitrates_bps: v.target.layer_bitrates_bps,
        })
    }
}
#[derive(Clone)]
pub struct EncodedImageCallback {
    native: cxx::SharedPtr<ffi::NativeEncodedImageCallback>,
}

// SAFETY: registration-specific admission counts calls and retires before the
// SDK target is released. No bridge mutex spans SDK/user callback invocation.
unsafe impl Send for EncodedImageCallback {}
unsafe impl Sync for EncodedImageCallback {}

impl EncodedImageCallback {
    /// Complete owning output and exact callback result. Retirement is a bridge
    /// error, not a fabricated native ERROR_SEND_FAILED result.
    pub fn encoded(
        &self,
        image: &crate::EncodedImage,
        info: Option<&crate::OwnedCodecSpecificInfo>,
    ) -> Result<crate::EncodedImageCallbackResult, CodecError> {
        let native = self
            .native
            .as_ref()
            .ok_or(CodecError::CallbackUnavailable)?;
        let pointer = info.map_or(std::ptr::null(), |v| v.native() as *const _);
        // SAFETY: the optional metadata is borrowed only for synchronous dispatch.
        let result = unsafe { ffi::encoded_callback_frame(native, image.native(), pointer) };
        if result.invoked {
            Ok(crate::EncodedImageCallbackResult::from_native(result))
        } else {
            Err(CodecError::CallbackUnavailable)
        }
    }
    pub fn frame_dropped(
        &self,
        rtp_timestamp: u32,
        spatial_id: i32,
        end_of_temporal_unit: bool,
    ) -> Result<(), CodecError> {
        let native = self
            .native
            .as_ref()
            .ok_or(CodecError::CallbackUnavailable)?;
        if ffi::encoded_callback_dropped(native, rtp_timestamp, spatial_id, end_of_temporal_unit) {
            Ok(())
        } else {
            Err(CodecError::CallbackUnavailable)
        }
    }
    pub fn same_registration(&self, other: &Self) -> bool {
        match (self.native.as_ref(), other.native.as_ref()) {
            (Some(a), Some(b)) => ffi::encoded_callback_same(a, b),
            _ => false,
        }
    }
    pub fn is_retired(&self) -> bool {
        self.native
            .as_ref()
            .is_none_or(ffi::encoded_callback_retired)
    }
    pub fn emit(&self, frame: &EncodedVideoFrame) -> Result<(), CodecError> {
        self.emit_inner(frame, None)
    }

    pub fn emit_with_metadata(
        &self,
        frame: &EncodedVideoFrame,
        metadata: EncodedVideoMetadata,
    ) -> Result<(), CodecError> {
        self.emit_inner(frame, Some(metadata))
    }

    fn emit_inner(
        &self,
        frame: &EncodedVideoFrame,
        metadata: Option<EncodedVideoMetadata>,
    ) -> Result<(), CodecError> {
        let native = self
            .native
            .as_ref()
            .ok_or(CodecError::CallbackUnavailable)?;
        ffi::encoded_callback_emit(
            native,
            &frame.data,
            frame.width,
            frame.height,
            frame.rtp_timestamp,
            frame.frame_type == VideoFrameType::Key,
            frame.qp.map_or(-1, i32::from),
            &metadata.map_or_else(
                || ffi::FfiEncodedVideoMetadata {
                    codec: 0,
                    simulcast_index: -1,
                    spatial_index: -1,
                    temporal_index: -1,
                    end_of_picture: true,
                    non_reference: false,
                    layer_sync: false,
                    key_index: -1,
                    first_frame_in_picture: false,
                    inter_picture_predicted: false,
                    flexible_mode: false,
                    num_spatial_layers: 1,
                    inter_layer_predicted: false,
                    temporal_up_switch: false,
                },
                EncodedVideoMetadata::ffi,
            ),
        )
        .then_some(())
        .ok_or(CodecError::Released)
    }
}

pub struct RustVideoEncoderFactory {
    state: Arc<RustVideoEncoderFactoryState>,
}
pub struct RustVideoEncoderFactoryState {
    input: crate::encoded_video::InputFactory,
    terminal: AtomicBool,
    failure: crate::VideoFactoryFailureObserver,
}
impl std::ops::Deref for RustVideoEncoderFactory {
    type Target = RustVideoEncoderFactoryState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
pub(crate) fn encoder_factory_clone(
    source: &RustVideoEncoderFactory,
) -> Box<RustVideoEncoderFactory> {
    Box::new(RustVideoEncoderFactory {
        state: source.state.clone(),
    })
}
pub struct RustVideoEncoder {
    codec: Option<crate::encoded_video::InputEncoder>,
    terminal: AtomicBool,
}

pub(crate) use crate::panic_payload::discard as discard_panic_payload;
struct EncoderFactoryInner {
    native: cxx::UniquePtr<ffi::NativeVideoEncoderFactory>,
    failure: Option<crate::VideoFactoryFailureObserver>,
}
enum DecoderSelection {
    Stock,
    ObservedVp8,
    Encoded,
}
struct DecoderFactoryInner {
    native: cxx::UniquePtr<ffi::NativeVideoDecoderFactory>,
    selection: DecoderSelection,
}

// SAFETY: the native factories share only immutable configuration and synchronized input state.
unsafe impl Send for EncoderFactoryInner {}
// SAFETY: discovery and creation use shared access to that same state.
unsafe impl Sync for EncoderFactoryInner {}
// SAFETY: the native decoder factories are immutable and synchronize observations.
unsafe impl Send for DecoderFactoryInner {}
// SAFETY: discovery and creation share the same thread-safe factory.
unsafe impl Sync for DecoderFactoryInner {}

#[derive(Clone)]
pub struct VideoEncoderFactoryHandle(Arc<EncoderFactoryInner>);
#[derive(Clone)]
pub struct VideoDecoderFactoryHandle(Arc<DecoderFactoryInner>);

impl VideoEncoderFactoryHandle {
    /// Select the pinned artifact's built-in video encoders. Discovery and
    /// support queries report native capabilities; no codec is substituted.
    /// Absence of a factory selection on a peer builder remains distinct and
    /// does not implicitly enable video codecs.
    pub fn builtin() -> Result<Self, CodecError> {
        let native = ffi::new_builtin_video_encoder_factory();
        if native.is_null() {
            Err(CodecError::ConstructionFailed)
        } else {
            Ok(Self(Arc::new(EncoderFactoryInner {
                native,
                failure: None,
            })))
        }
    }

    pub(crate) fn new_direct_encoded(
        input: crate::encoded_video::InputFactory,
    ) -> Result<Self, CodecError> {
        let failure = crate::VideoFactoryFailureObserver::default();
        let native = ffi::new_video_encoder_factory(Box::new(RustVideoEncoderFactory {
            state: Arc::new(RustVideoEncoderFactoryState {
                input,
                terminal: AtomicBool::new(false),
                failure: failure.clone(),
            }),
        }));
        if native.is_null() {
            Err(CodecError::ConstructionFailed)
        } else {
            Ok(Self(Arc::new(EncoderFactoryInner {
                native,
                failure: Some(failure),
            })))
        }
    }
    /// Complete owning SDK values, including optional packetization/tx_mode.
    pub fn supported_format_values(&self) -> Vec<crate::SdpVideoFormat> {
        crate::video_codec_values::sdp_video_formats_from_list(ffi::video_encoder_formats_value(
            self.native(),
        ))
    }
    /// Actual selected factory GetImplementations, not a substituted discovery
    /// list. The native default may delegate to GetSupportedFormats.
    pub fn implementation_values(&self) -> Vec<crate::SdpVideoFormat> {
        crate::video_codec_values::sdp_video_formats_from_list(
            ffi::video_encoder_implementations_value(self.native()),
        )
    }
    pub fn supported_formats(&self) -> Vec<VideoCodecFormat> {
        self.try_supported_formats().expect(
            "legacy format projection; use supported_format_values for complete native fields",
        )
    }
    pub fn query_support(
        &self,
        format: &VideoCodecFormat,
        scalability_mode: Option<&str>,
        resolution: Option<VideoResolution>,
    ) -> CodecSupport {
        let resolution = resolution.unwrap_or(VideoResolution {
            width: 0,
            height: 0,
        });
        let result = ffi::video_encoder_query(
            self.native(),
            &to_ffi_format(format),
            scalability_mode.is_some(),
            scalability_mode.unwrap_or(""),
            resolution.width != 0 && resolution.height != 0,
            resolution.width,
            resolution.height,
        );
        CodecSupport {
            supported: result.supported,
            power_efficient: result.power_efficient,
        }
    }
    pub fn failure_observer(&self) -> Option<crate::VideoFactoryFailureObserver> {
        self.0.failure.clone()
    }
    pub(crate) fn native(&self) -> &ffi::NativeVideoEncoderFactory {
        self.0.native.as_ref().expect("validated encoder factory")
    }
    pub(crate) fn same_provider(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl VideoDecoderFactoryHandle {
    /// Select all built-in video decoders available in the pinned artifact.
    /// This is not the single-thread VP8-only selection used by controlled
    /// media. Codec discovery and support stay native and artifact-dependent.
    pub fn builtin() -> Result<Self, CodecError> {
        Self::from_native(
            ffi::new_builtin_video_decoder_factory(),
            DecoderSelection::Stock,
        )
    }

    fn from_native(
        native: cxx::UniquePtr<ffi::NativeVideoDecoderFactory>,
        selection: DecoderSelection,
    ) -> Result<Self, CodecError> {
        if native.is_null() {
            return Err(CodecError::ConstructionFailed);
        }
        Ok(Self(Arc::new(DecoderFactoryInner { native, selection })))
    }

    pub(crate) fn encoded_receive(format: &VideoCodecFormat) -> Result<Self, CodecError> {
        Self::from_native(
            ffi::new_encoded_receive_factory(crate::SdpVideoFormat::from(format).native()),
            DecoderSelection::Encoded,
        )
    }

    pub(crate) fn is_encoded_receive_only(&self) -> bool {
        matches!(self.0.selection, DecoderSelection::Encoded)
    }

    /// Select the pinned real libvpx VP8 software decoder, with no other codecs
    /// or hardware fallback. The pinned decoder uses one libvpx thread.
    pub fn builtin_vp8() -> Result<Self, CodecError> {
        Self::from_native(
            ffi::new_builtin_vp8_decoder_factory(),
            DecoderSelection::ObservedVp8,
        )
    }

    pub fn decoder_statistics(&self) -> Option<DecoderStatistics> {
        matches!(self.0.selection, DecoderSelection::ObservedVp8)
            .then(|| DecoderStatistics::from(ffi::video_decoder_statistics(self.native())))
    }
    pub fn supported_format_values(&self) -> Vec<crate::SdpVideoFormat> {
        crate::video_codec_values::sdp_video_formats_from_list(ffi::video_decoder_formats_value(
            self.native(),
        ))
    }
    pub fn supported_formats(&self) -> Vec<VideoCodecFormat> {
        self.try_supported_formats().expect(
            "legacy format projection; use supported_format_values for complete native fields",
        )
    }
    pub fn query_support(
        &self,
        format: &VideoCodecFormat,
        reference_scaling: bool,
        resolution: Option<VideoResolution>,
    ) -> CodecSupport {
        let resolution = resolution.unwrap_or(VideoResolution {
            width: 0,
            height: 0,
        });
        let result = ffi::video_decoder_query(
            self.native(),
            &to_ffi_format(format),
            reference_scaling,
            resolution.width != 0 && resolution.height != 0,
            resolution.width,
            resolution.height,
        );
        CodecSupport {
            supported: result.supported,
            power_efficient: result.power_efficient,
        }
    }
    pub(crate) fn native(&self) -> &ffi::NativeVideoDecoderFactory {
        self.0.native.as_ref().expect("validated decoder factory")
    }
}

struct AudioEncoderFactoryInner {
    native: cxx::UniquePtr<ffi::NativeAudioEncoderFactory>,
    opus_frames: bool,
}
struct AudioDecoderFactoryInner {
    native: cxx::UniquePtr<ffi::NativeAudioDecoderFactory>,
    builtin_opus: bool,
}
// SAFETY: upstream audio codec factories are ref-counted, thread-safe factory interfaces.
unsafe impl Send for AudioEncoderFactoryInner {}
// SAFETY: only the immutable factory handle is exposed.
unsafe impl Sync for AudioEncoderFactoryInner {}
// SAFETY: upstream audio codec factories are ref-counted, thread-safe factory interfaces.
unsafe impl Send for AudioDecoderFactoryInner {}
// SAFETY: only the immutable factory handle is exposed.
unsafe impl Sync for AudioDecoderFactoryInner {}

#[derive(Clone)]
pub struct AudioEncoderFactory(Arc<AudioEncoderFactoryInner>);
#[derive(Clone)]
pub struct AudioDecoderFactory(Arc<AudioDecoderFactoryInner>);

impl AudioEncoderFactory {
    /// Construct an Opus-only peer audio encoder factory for prerecorded
    /// mono or stereo Opus packets. Raw PCM tracks require a separate peer factory.
    /// The sender passes bytes through without invoking an Opus encoder.
    /// Mono/stereo share one advertised `opus/48000/2` RTP codec. The remote
    /// receiver's `stereo` fmtp preference selects the carrier channel count.
    pub fn with_opus_frames() -> Result<Self, CodecError> {
        let native = ffi::new_opus_carrier_audio_encoder_factory();
        if native.is_null() {
            Err(CodecError::ConstructionFailed)
        } else {
            Ok(Self(Arc::new(AudioEncoderFactoryInner {
                native,
                opus_frames: true,
            })))
        }
    }

    pub fn builtin() -> Result<Self, CodecError> {
        let native = ffi::new_builtin_audio_encoder_factory();
        if native.is_null() {
            Err(CodecError::ConstructionFailed)
        } else {
            Ok(Self(Arc::new(AudioEncoderFactoryInner {
                native,
                opus_frames: false,
            })))
        }
    }
    /// Prioritized native discovery list. Query/Create may accept additional
    /// formats not advertised here. Carrier discovery preserves its single
    /// canonical Opus RTP identity and actual mono codec metadata.
    pub fn supported_encoders(&self) -> Vec<crate::AudioCodecSpec> {
        ffi::audio_encoder_formats(self.native())
            .into_iter()
            .map(crate::AudioCodecSpec::from_native)
            .collect()
    }
    /// Native capability query, including non-advertised formats. Safety errors
    /// are distinct from the selected factory's ordinary unsupported result.
    pub fn query_encoder(
        &self,
        format: &crate::SdpAudioFormat,
    ) -> Result<Option<crate::AudioCodecInfo>, CodecError> {
        let result = ffi::audio_encoder_query(self.native(), &format.to_native());
        if !result.valid {
            return Err(CodecError::InvalidConfiguration);
        }
        Ok(result
            .present
            .then(|| crate::AudioCodecInfo::from_native(result.info)))
    }
    /// Create an owning encoder in the exact supplied environment. Neither an
    /// unsupported format nor a native null result is replaced with a fallback.
    pub fn create(
        &self,
        environment: &crate::Environment,
        format: &crate::SdpAudioFormat,
        payload_type: i32,
    ) -> Result<Option<crate::AudioEncoder>, CodecError> {
        let result = ffi::audio_encoder_create(
            self.native(),
            environment.native(),
            &format.to_native(),
            payload_type,
        );
        if !result.valid {
            return Err(CodecError::InvalidConfiguration);
        }
        if result.encoder.is_null() {
            return Ok(None);
        }
        Ok(Some(crate::AudioEncoder::from_native(
            result.encoder,
            environment.clone(),
        )))
    }
    pub(crate) fn supports_opus_frames(&self) -> bool {
        self.0.opus_frames
    }
    pub fn is_available(&self) -> bool {
        !self.0.native.is_null()
    }
    /// Frames dropped at the Opus carrier's native sender handoff because
    /// callback/queue identity or a supported metadata setter was unavailable.
    /// This is observed adapter failure, not a submitted-frame echo or delivery
    /// receipt. Builtin (non-carrier) factories return zero.
    pub fn opus_frame_handoff_failures(&self) -> u64 {
        ffi::audio_encoder_opus_handoff_failures(self.native())
    }

    pub(crate) fn native(&self) -> &ffi::NativeAudioEncoderFactory {
        self.0
            .native
            .as_ref()
            .expect("validated audio encoder factory")
    }
}
impl AudioDecoderFactory {
    /// Select only the pinned real software Opus decoder. Parsed primary and
    /// FEC frames retain their decoder and preserve upstream decode behavior.
    pub fn builtin_opus() -> Result<Self, CodecError> {
        let native = ffi::new_builtin_opus_decoder_factory();
        if native.is_null() {
            Err(CodecError::ConstructionFailed)
        } else {
            Ok(Self(Arc::new(AudioDecoderFactoryInner {
                native,
                builtin_opus: true,
            })))
        }
    }
    /// Complete native advertised formats and implementation metadata. This is
    /// an owned snapshot, not inferred from selected Opus configuration.
    pub fn supported_decoders(&self) -> Vec<crate::AudioCodecSpec> {
        ffi::audio_decoder_formats(self.native())
            .into_iter()
            .map(crate::AudioCodecSpec::from_native)
            .collect()
    }

    /// Returns a native capability result, or an error before the stock
    /// parser reaches an aborting conversion or overflowing configuration.
    /// Full SDP values remain representable independently of parser safety.
    pub fn is_supported_decoder(&self, format: &crate::SdpAudioFormat) -> Result<bool, CodecError> {
        match ffi::audio_decoder_supported(self.native(), &format.to_native()) {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(CodecError::InvalidConfiguration),
        }
    }

    /// Create a current owning decoder product. Native unsupported formats and
    /// null constructor results remain `Ok(None)`; unsafe parser inputs error.
    /// Products and parsed frames retain their environment independently.
    pub fn create(
        &self,
        environment: &crate::Environment,
        format: &crate::SdpAudioFormat,
    ) -> Result<Option<crate::AudioDecoder>, CodecError> {
        let value =
            ffi::audio_decoder_create(self.native(), environment.native(), &format.to_native());
        if !value.valid {
            return Err(CodecError::InvalidConfiguration);
        }
        Ok(if value.decoder.is_null() {
            None
        } else {
            Some(crate::AudioDecoder::from_native(
                value.decoder,
                environment.clone(),
            ))
        })
    }

    pub fn decoder_statistics(&self) -> Option<DecoderStatistics> {
        self.0
            .builtin_opus
            .then(|| DecoderStatistics::from(ffi::audio_decoder_statistics(self.native())))
    }

    pub fn builtin() -> Result<Self, CodecError> {
        let native = ffi::new_builtin_audio_decoder_factory();
        if native.is_null() {
            Err(CodecError::ConstructionFailed)
        } else {
            Ok(Self(Arc::new(AudioDecoderFactoryInner {
                native,
                builtin_opus: false,
            })))
        }
    }
    pub fn is_available(&self) -> bool {
        !self.0.native.is_null()
    }
    pub(crate) fn native(&self) -> &ffi::NativeAudioDecoderFactory {
        self.0
            .native
            .as_ref()
            .expect("validated audio decoder factory")
    }
}

/// Owned observations from the selected real software decoder factories.
/// Counts include parsed audio frame decoding, not only legacy decode entry
/// points. Thread tokens are process-local diagnostic identities, not replay
/// values; mismatches compare actual native thread identities without hashing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DecoderStatistics {
    pub decoder_creations: u64,
    pub configure_calls: u64,
    pub decode_calls: u64,
    /// Decoder-input packet/access-unit count (audio parsing includes FEC).
    pub input_packets: u64,
    /// FNV-1a of the most recent compressed decoder input, for observing
    /// byte-preserving encoded input. This is not a cryptographic checksum.
    pub last_input_hash: u64,
    pub decoded_outputs: u64,
    pub decode_errors: u64,
    pub thread_token: u64,
    pub thread_mismatches: u64,
}

impl DecoderStatistics {
    pub fn current_thread_token() -> u64 {
        ffi::native_codec_thread_token()
    }
}

impl From<ffi::FfiDecoderStatistics> for DecoderStatistics {
    fn from(value: ffi::FfiDecoderStatistics) -> Self {
        Self {
            decoder_creations: value.decoder_creations,
            configure_calls: value.configure_calls,
            decode_calls: value.decode_calls,
            input_packets: value.input_packets,
            last_input_hash: value.last_input_hash,
            decoded_outputs: value.decoded_outputs,
            decode_errors: value.decode_errors,
            thread_token: value.thread_token,
            thread_mismatches: value.thread_mismatches,
        }
    }
}

fn dimensions(width: u32, height: u32) -> Result<(usize, usize), CodecError> {
    if width == 0 || height == 0 {
        return Err(CodecError::InvalidFrame);
    }
    Ok((
        usize::try_from(width).map_err(|_| CodecError::InvalidFrame)?,
        usize::try_from(height).map_err(|_| CodecError::InvalidFrame)?,
    ))
}

fn check_plane(plane: &VideoPlane, row_bytes: usize, rows: usize) -> Result<(), CodecError> {
    if plane.stride < row_bytes || plane.stride.checked_mul(rows) != Some(plane.data.len()) {
        return Err(CodecError::InvalidFrame);
    }
    Ok(())
}

fn append_plane(
    result: &mut Vec<u8>,
    plane: &VideoPlane,
    row_bytes: usize,
    rows: usize,
) -> Result<(), CodecError> {
    check_plane(plane, row_bytes, rows)?;
    for row in plane.data.chunks_exact(plane.stride) {
        result.extend_from_slice(&row[..row_bytes]);
    }
    Ok(())
}

fn i420_len(width: u32, height: u32) -> Result<usize, CodecError> {
    let y = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .ok_or(CodecError::InvalidFrame)?;
    let cw = usize::try_from(width.div_ceil(2)).map_err(|_| CodecError::InvalidFrame)?;
    let ch = usize::try_from(height.div_ceil(2)).map_err(|_| CodecError::InvalidFrame)?;
    y.checked_add(
        cw.checked_mul(ch)
            .and_then(|c| c.checked_mul(2))
            .ok_or(CodecError::InvalidFrame)?,
    )
    .ok_or(CodecError::InvalidFrame)
}

fn to_ffi_format(format: &VideoCodecFormat) -> ffi::FfiCodecFormat {
    ffi::FfiCodecFormat {
        name: format.name.clone(),
        scalability_modes: format
            .scalability_modes
            .iter()
            .map(|mode| mode.as_str().into())
            .collect(),
        parameters: format
            .parameters
            .iter()
            .map(|p| ffi::FfiCodecParameter {
                key: p.key.clone(),
                value: p.value.clone(),
            })
            .collect(),
    }
}
fn status(result: Result<(), CodecError>) -> i32 {
    match result {
        Ok(()) => CODEC_OK,
        Err(CodecError::InvalidConfiguration | CodecError::InvalidFrame) => CODEC_PARAMETER,
        Err(CodecError::Released | CodecError::CallbackUnavailable) => CODEC_UNINITIALIZED,
        Err(_) => CODEC_ERROR,
    }
}

pub(crate) fn encoder_factory_formats(
    factory: &RustVideoEncoderFactory,
) -> cxx::UniquePtr<ffi::NativeSdpVideoFormatList> {
    let _callback = crate::provider_panic::ProviderCallbackScope::enter();
    if factory.terminal.load(Ordering::Acquire) {
        return crate::video_factory_values::native_failed_formats();
    }
    match catch_unwind(AssertUnwindSafe(|| {
        vec![crate::SdpVideoFormat::from(&factory.input.format)]
    })) {
        Ok(formats) => crate::video_factory_values::native_formats(formats),
        Err(payload) => {
            factory.terminal.store(true, Ordering::Release);
            factory
                .failure
                .report(crate::VideoFactoryQueryError::ProviderPanicked);
            discard_panic_payload(payload);
            crate::video_factory_values::native_failed_formats()
        }
    }
}
pub(crate) fn encoder_factory_query(
    factory: &RustVideoEncoderFactory,
    format: cxx::UniquePtr<ffi::NativeSdpVideoFormat>,
    has_scalability_mode: bool,
    scalability_mode: &[u8],
) -> ffi::FfiVideoFactorySupport {
    let _callback = crate::provider_panic::ProviderCallbackScope::enter();
    use crate::VideoFactoryQueryError;
    if factory.terminal.load(Ordering::Acquire) {
        return crate::video_factory_values::ffi_support(Err(
            VideoFactoryQueryError::ProviderPanicked,
        ));
    }
    let format = crate::SdpVideoFormat::from_native(format);
    let result = match catch_unwind(AssertUnwindSafe(|| {
        let format = VideoCodecFormat::try_from(&format)?;
        let mode = has_scalability_mode
            .then(|| std::str::from_utf8(scalability_mode))
            .transpose()
            .map_err(|_| VideoFactoryQueryError::LegacyModeBytes)?;
        Ok(factory.input.query_support(&format, mode))
    })) {
        Ok(result) => result,
        Err(payload) => {
            factory.terminal.store(true, Ordering::Release);
            discard_panic_payload(payload);
            Err(VideoFactoryQueryError::ProviderPanicked)
        }
    };
    if let Err(error) = result {
        factory.failure.report(error);
    }
    crate::video_factory_values::ffi_support(result)
}
pub(crate) fn encoder_factory_create(
    factory: &RustVideoEncoderFactory,
    format: cxx::UniquePtr<ffi::NativeSdpVideoFormat>,
) -> Box<RustVideoEncoder> {
    let _callback = crate::provider_panic::ProviderCallbackScope::enter();
    if factory.terminal.load(Ordering::Acquire) {
        return Box::new(RustVideoEncoder {
            codec: None,
            terminal: AtomicBool::new(true),
        });
    }
    let format = crate::SdpVideoFormat::from_native(format);
    match catch_unwind(AssertUnwindSafe(|| {
        let format = VideoCodecFormat::try_from(&format).map_err(CodecError::FormatProjection)?;
        factory.input.create(&format)
    })) {
        Ok(Ok(codec)) => Box::new(RustVideoEncoder {
            codec: Some(codec),
            terminal: AtomicBool::new(false),
        }),
        Ok(Err(error)) => {
            match error {
                CodecError::UnsupportedFormat => {}
                CodecError::FormatProjection(error) => factory.failure.report(error),
                _ => factory
                    .failure
                    .report(crate::VideoFactoryQueryError::CodecCreationFailed),
            }
            Box::new(RustVideoEncoder {
                codec: None,
                terminal: AtomicBool::new(false),
            })
        }
        Err(payload) => {
            discard_panic_payload(payload);
            factory.terminal.store(true, Ordering::Release);
            factory
                .failure
                .report(crate::VideoFactoryQueryError::ProviderPanicked);
            Box::new(RustVideoEncoder {
                codec: None,
                terminal: AtomicBool::new(true),
            })
        }
    }
}
pub(crate) fn encoder_is_valid(encoder: &RustVideoEncoder) -> bool {
    encoder.codec.is_some() && !encoder.terminal.load(Ordering::Acquire)
}
fn with_encoder(
    encoder: &mut RustVideoEncoder,
    operation: impl FnOnce(&mut crate::encoded_video::InputEncoder) -> Result<(), CodecError>,
) -> i32 {
    with_encoder_status(encoder, |codec| operation(codec).map(|()| CODEC_OK))
}
fn with_encoder_status(
    encoder: &mut RustVideoEncoder,
    operation: impl FnOnce(&mut crate::encoded_video::InputEncoder) -> Result<i32, CodecError>,
) -> i32 {
    let _callback = crate::provider_panic::ProviderCallbackScope::enter();
    if encoder.terminal.load(Ordering::Acquire) {
        return CODEC_ERROR;
    }
    let Some(codec) = encoder.codec.as_mut() else {
        return CODEC_UNINITIALIZED;
    };
    match catch_unwind(AssertUnwindSafe(|| operation(codec))) {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => status(Err(error)),
        Err(payload) => {
            discard_panic_payload(payload);
            encoder.terminal.store(true, Ordering::Release);
            CODEC_ERROR
        }
    }
}
pub(crate) fn encoder_init_value(
    encoder: &mut RustVideoEncoder,
    codec: cxx::UniquePtr<ffi::NativeVideoCodec>,
    settings: ffi::FfiOwnedEncoderSettings,
) -> i32 {
    if codec.is_null() {
        return CODEC_PARAMETER;
    }
    with_encoder_status(encoder, |c| {
        c.initialize_value(
            crate::OwnedVideoCodec::from_native(codec),
            crate::VideoEncoderSettingsValue::from_native(settings),
        )
    })
}
pub(crate) fn encoder_encode_value(
    encoder: &mut RustVideoEncoder,
    frame: cxx::UniquePtr<ffi::NativeRawVideoFrame>,
    has_types: bool,
    types: Vec<i32>,
    callback: cxx::SharedPtr<ffi::NativeEncodedImageCallback>,
) -> i32 {
    if frame.is_null() {
        return CODEC_PARAMETER;
    }
    with_encoder_status(encoder, |c| {
        c.encode_value(
            crate::RawVideoFrame::from_decoded_native(frame),
            has_types.then(|| {
                types
                    .into_iter()
                    .map(crate::EncodedImageFrameType::from_native)
                    .collect()
            }),
            EncodedImageCallback { native: callback },
        )
    })
}
pub(crate) fn encoder_set_rates_value(
    encoder: &mut RustVideoEncoder,
    rates: cxx::UniquePtr<ffi::NativeVideoRateControl>,
) -> i32 {
    if rates.is_null() {
        return CODEC_PARAMETER;
    }
    with_encoder(encoder, |c| {
        c.set_rates_value(crate::OwnedVideoRateControl::from_native(rates))
    })
}
pub(crate) fn encoder_factory_report_feedback_failure(factory: &RustVideoEncoderFactory) {
    factory
        .failure
        .report(crate::VideoFactoryQueryError::CodecFeedbackFailed);
}
pub(crate) fn encoder_release(encoder: &mut RustVideoEncoder) -> i32 {
    with_encoder(encoder, |codec| codec.release())
}
pub(crate) fn encoder_get_info_value(
    encoder: &RustVideoEncoder,
) -> cxx::UniquePtr<ffi::NativeVideoEncoderInfo> {
    let _callback = crate::provider_panic::ProviderCallbackScope::enter();
    let Some(codec) = encoder
        .codec
        .as_ref()
        .filter(|_| !encoder.terminal.load(Ordering::Acquire))
    else {
        return cxx::UniquePtr::null();
    };
    match catch_unwind(AssertUnwindSafe(|| codec.info_value())) {
        Ok(Ok(value)) => value.into_native(),
        Ok(Err(_)) => cxx::UniquePtr::null(),
        Err(payload) => {
            discard_panic_payload(payload);
            encoder.terminal.store(true, Ordering::Release);
            cxx::UniquePtr::null()
        }
    }
}
pub(crate) fn encoder_factory_report_codec_info_failure(factory: &RustVideoEncoderFactory) {
    factory
        .failure
        .report(crate::VideoFactoryQueryError::CodecInfoFailed);
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_metadata_forwards_native_base_layer_sync() {
        for base_layer_sync in [false, true] {
            let converted = EncodedVideoMetadata {
                codec: EncodedVideoCodec::H264 { base_layer_sync },
                simulcast_index: Some(1),
                spatial_index: None,
                temporal_index: Some(2),
                end_of_picture: true,
            }
            .ffi();
            assert_eq!(converted.codec, 3);
            assert_eq!(converted.layer_sync, base_layer_sync);
            assert_eq!(converted.simulcast_index, 1);
            assert_eq!(converted.spatial_index, -1);
            assert_eq!(converted.temporal_index, 2);
            assert!(converted.end_of_picture);
        }
    }

    #[test]
    fn i420_buffers_roundtrip_native_samples_and_reject_invalid_lengths() {
        assert_eq!(
            VideoFrameBuffer::i420(4, 4, vec![0; 23]),
            Err(CodecError::InvalidFrame)
        );
        let data = (0u8..=255)
            .cycle()
            .take(i420_len(19, 11).unwrap())
            .collect();
        let original = VideoFrame::i420(19, 11, data, 12_345, 0xFEDC_BA98)
            .unwrap()
            .with_rotation(VideoRotation::Clockwise90);
        let native = crate::RawVideoFrame::from_legacy(&original).unwrap();
        let copied = native.to_legacy().unwrap();
        drop(native);
        assert_eq!(copied, original);
    }

    #[test]
    fn factory_and_callback_handles_have_justified_thread_traits() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<VideoEncoderFactoryHandle>();
        assert_send_sync::<VideoDecoderFactoryHandle>();
        assert_send_sync::<AudioEncoderFactory>();
        assert_send_sync::<AudioDecoderFactory>();
        assert_send_sync::<EncodedImageCallback>();
    }
}
