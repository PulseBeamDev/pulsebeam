//! Native codec configuration and bitrate allocation.
use crate::ffi;
use std::fmt;

/// Full native initialization settings. Size and signed core/thread values are
/// preserved; native product consumption may reject an unsupported configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoEncoderSettingsValue {
    pub loss_notification: bool,
    pub number_of_cores: i32,
    pub max_payload_size: usize,
    pub encoder_thread_limit: Option<i32>,
}
impl VideoEncoderSettingsValue {
    pub(crate) fn native(self) -> ffi::FfiOwnedEncoderSettings {
        ffi::FfiOwnedEncoderSettings {
            loss_notification: self.loss_notification,
            number_of_cores: self.number_of_cores,
            max_payload_size: self.max_payload_size,
            has_thread_limit: self.encoder_thread_limit.is_some(),
            thread_limit: self.encoder_thread_limit.unwrap_or(0),
        }
    }
}
/// Owning native VideoCodec with full, byte-preserving layer formats.
pub struct OwnedVideoCodec {
    native: cxx::UniquePtr<ffi::NativeVideoCodec>,
}
// SAFETY: independent value storage, immutable reads and exclusive mutation.
unsafe impl Send for OwnedVideoCodec {}
unsafe impl Sync for OwnedVideoCodec {}
impl Default for OwnedVideoCodec {
    fn default() -> Self {
        Self {
            native: ffi::video_codec_new(),
        }
    }
}
impl Clone for OwnedVideoCodec {
    fn clone(&self) -> Self {
        Self {
            native: ffi::video_codec_clone(self.native()),
        }
    }
}
impl fmt::Debug for OwnedVideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fields().fmt(f)
    }
}
impl OwnedVideoCodec {
    pub(crate) fn native(&self) -> &ffi::NativeVideoCodec {
        self.native.as_ref().expect("owning codec")
    }
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeVideoCodec>) -> Self {
        assert!(!native.is_null());
        Self { native }
    }
    pub fn fields(&self) -> crate::VideoCodecConfiguration {
        crate::VideoCodecConfiguration::from_native(ffi::video_codec_fields(self.native()))
    }
    pub fn set_fields(
        &mut self,
        fields: &crate::VideoCodecConfiguration,
    ) -> Result<(), crate::CodecError> {
        if ffi::video_codec_set_fields(self.native.pin_mut(), fields.native()) {
            Ok(())
        } else {
            Err(crate::CodecError::InvalidConfiguration)
        }
    }
}
/// Owning native allocation with SDK operations. An unset layer and an
/// explicitly zero layer remain distinct. Overflow returns native false.
pub struct OwnedVideoBitrateAllocation {
    native: cxx::UniquePtr<ffi::NativeVideoBitrateAllocation>,
}
// SAFETY: independently owned scalar/optional arrays, no engine references.
unsafe impl Send for OwnedVideoBitrateAllocation {}
unsafe impl Sync for OwnedVideoBitrateAllocation {}
impl Default for OwnedVideoBitrateAllocation {
    fn default() -> Self {
        Self {
            native: ffi::video_allocation_new(),
        }
    }
}
impl Clone for OwnedVideoBitrateAllocation {
    fn clone(&self) -> Self {
        Self {
            native: ffi::video_allocation_clone(self.native()),
        }
    }
}
impl PartialEq for OwnedVideoBitrateAllocation {
    fn eq(&self, other: &Self) -> bool {
        ffi::video_allocation_equal(self.native(), other.native())
    }
}
impl Eq for OwnedVideoBitrateAllocation {}
impl fmt::Debug for OwnedVideoBitrateAllocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fields().fmt(f)
    }
}
impl fmt::Display for OwnedVideoBitrateAllocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&ffi::video_allocation_string(self.native()))
    }
}
impl OwnedVideoBitrateAllocation {
    fn native(&self) -> &ffi::NativeVideoBitrateAllocation {
        self.native.as_ref().expect("owning native allocation")
    }
    pub fn fields(&self) -> crate::VideoBitrateAllocation {
        crate::VideoBitrateAllocation::from_native(ffi::video_allocation_fields(self.native()))
    }
    pub fn set_fields(
        &mut self,
        fields: crate::VideoBitrateAllocation,
    ) -> Result<(), crate::CodecError> {
        let fields = fields
            .native()
            .ok_or(crate::CodecError::InvalidConfiguration)?;
        if ffi::video_allocation_set_fields(self.native.pin_mut(), fields) {
            Ok(())
        } else {
            Err(crate::CodecError::InvalidConfiguration)
        }
    }
    fn indices(spatial: usize, temporal: usize) -> Result<(), crate::CodecError> {
        if spatial < 5 && temporal < 4 {
            Ok(())
        } else {
            Err(crate::CodecError::InvalidConfiguration)
        }
    }
    pub fn set_bitrate(
        &mut self,
        spatial: usize,
        temporal: usize,
        bits: u32,
    ) -> Result<bool, crate::CodecError> {
        Self::indices(spatial, temporal)?;
        Ok(ffi::video_allocation_set(
            self.native.pin_mut(),
            spatial,
            temporal,
            bits,
        ))
    }
    pub fn bitrate(
        &self,
        spatial: usize,
        temporal: usize,
    ) -> Result<Option<u32>, crate::CodecError> {
        Self::indices(spatial, temporal)?;
        Ok(self.fields().layer_bitrates_bps[spatial][temporal])
    }
    pub fn is_spatial_layer_used(&self, spatial: usize) -> Result<bool, crate::CodecError> {
        Self::indices(spatial, 0)?;
        Ok(self.fields().layer_bitrates_bps[spatial]
            .iter()
            .any(Option::is_some))
    }
    pub fn spatial_layer_sum(&self, spatial: usize) -> Result<u32, crate::CodecError> {
        Self::indices(spatial, 0)?;
        Ok(ffi::video_allocation_sum(self.native(), spatial, 0, 2))
    }
    pub fn temporal_layer_sum(
        &self,
        spatial: usize,
        temporal: usize,
    ) -> Result<u32, crate::CodecError> {
        Self::indices(spatial, temporal)?;
        Ok(ffi::video_allocation_sum(
            self.native(),
            spatial,
            temporal,
            3,
        ))
    }
    pub fn temporal_layer_allocation(&self, spatial: usize) -> Result<Vec<u32>, crate::CodecError> {
        Self::indices(spatial, 0)?;
        Ok(ffi::video_allocation_temporal(self.native(), spatial))
    }
    pub fn simulcast_allocations(&self) -> [Option<Self>; 5] {
        std::array::from_fn(|i| {
            let native = ffi::video_allocation_simulcast(self.native(), i);
            (!native.is_null()).then_some(Self { native })
        })
    }
    pub fn sum_bps(&self) -> u32 {
        ffi::video_allocation_sum(self.native(), 0, 0, 0)
    }
    pub fn sum_kbps(&self) -> u32 {
        ffi::video_allocation_sum(self.native(), 0, 0, 1)
    }
    pub fn bandwidth_limited(&self) -> bool {
        self.fields().bandwidth_limited
    }
    pub fn set_bandwidth_limited(&mut self, limited: bool) {
        let mut fields = self.fields();
        fields.bandwidth_limited = limited;
        self.set_fields(fields).expect("native allocation snapshot");
    }
}
/// Exact native allocations, including unset versus explicit zero cells and
/// independently preserved target/effective bandwidth-limited flags.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoRateControlFields {
    pub target: crate::VideoBitrateAllocation,
    pub effective: crate::VideoBitrateAllocation,
    pub framerate_fps: f64,
    pub bandwidth_allocation: crate::DataRate,
}
fn rate_parts(rate: crate::DataRate) -> (i64, i8) {
    match rate {
        crate::DataRate::BitsPerSecond(v) => (v, 0),
        crate::DataRate::PositiveInfinity => (0, 1),
        crate::DataRate::NegativeInfinity => (0, -1),
    }
}
/// Owning SDK RateControlParameters. Constructors use the actual SDK defaults
/// and overloads; updates are transactional if an allocation sum is too large.
pub struct OwnedVideoRateControl {
    native: cxx::UniquePtr<ffi::NativeVideoRateControl>,
}
// SAFETY: independent value copies, immutable reads and exclusive mutation only.
unsafe impl Send for OwnedVideoRateControl {}
unsafe impl Sync for OwnedVideoRateControl {}
impl Default for OwnedVideoRateControl {
    fn default() -> Self {
        Self {
            native: ffi::video_rate_control_new(),
        }
    }
}
impl Clone for OwnedVideoRateControl {
    fn clone(&self) -> Self {
        Self {
            native: ffi::video_rate_control_clone(self.native()),
        }
    }
}
impl PartialEq for OwnedVideoRateControl {
    fn eq(&self, other: &Self) -> bool {
        ffi::video_rate_control_equal(self.native(), other.native())
    }
}
impl fmt::Debug for OwnedVideoRateControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fields().fmt(f)
    }
}
impl OwnedVideoRateControl {
    pub(crate) fn native(&self) -> &ffi::NativeVideoRateControl {
        self.native.as_ref().expect("owning rate parameters")
    }
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeVideoRateControl>) -> Self {
        assert!(!native.is_null());
        Self { native }
    }
    pub fn new(
        allocation: crate::VideoBitrateAllocation,
        framerate_fps: f64,
        bandwidth: Option<crate::DataRate>,
    ) -> Result<Self, crate::CodecError> {
        let allocation = allocation
            .native()
            .ok_or(crate::CodecError::InvalidConfiguration)?;
        let (bits, kind) = rate_parts(bandwidth.unwrap_or(crate::DataRate::BitsPerSecond(0)));
        let native = ffi::video_rate_control_construct(
            allocation,
            framerate_fps,
            bandwidth.is_some(),
            bits,
            kind,
        );
        if native.is_null() {
            Err(crate::CodecError::InvalidConfiguration)
        } else {
            Ok(Self { native })
        }
    }
    pub fn fields(&self) -> VideoRateControlFields {
        let v = ffi::video_rate_control_fields(self.native());
        VideoRateControlFields {
            target: crate::VideoBitrateAllocation::from_native(v.target),
            effective: crate::VideoBitrateAllocation::from_native(v.effective),
            framerate_fps: v.framerate_fps,
            bandwidth_allocation: crate::DataRate::from_native(v.bandwidth_bps, v.bandwidth_kind),
        }
    }
    pub fn set_fields(&mut self, fields: VideoRateControlFields) -> Result<(), crate::CodecError> {
        let (bandwidth_bps, bandwidth_kind) = rate_parts(fields.bandwidth_allocation);
        let fields = ffi::FfiOwnedVideoRateControl {
            target: fields
                .target
                .native()
                .ok_or(crate::CodecError::InvalidConfiguration)?,
            effective: fields
                .effective
                .native()
                .ok_or(crate::CodecError::InvalidConfiguration)?,
            framerate_fps: fields.framerate_fps,
            bandwidth_bps,
            bandwidth_kind,
        };
        if ffi::video_rate_control_set_fields(self.native.pin_mut(), fields) {
            Ok(())
        } else {
            Err(crate::CodecError::InvalidConfiguration)
        }
    }
}
