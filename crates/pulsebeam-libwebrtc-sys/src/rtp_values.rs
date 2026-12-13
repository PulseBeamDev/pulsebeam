use crate::ffi;

/// Actual owned SDK Resolution, including its signed metadata domain.
/// Mutation does not impose encoder-installation constraints on a value.
pub struct Resolution {
    native: cxx::UniquePtr<ffi::NativeRtpResolution>,
}
// SAFETY: the concrete SDK aggregate contains only two owned integers. It has
// no external references, lazy state, callbacks or thread affinity. Shared
// operations read/copy; exclusive operations require &mut self.
unsafe impl Send for Resolution {}
unsafe impl Sync for Resolution {}
impl Default for Resolution {
    fn default() -> Self {
        Self::new(0, 0)
    }
}
impl Clone for Resolution {
    fn clone(&self) -> Self {
        Self::from_native(ffi::rtp_resolution_clone(self.native()))
    }
    fn clone_from(&mut self, source: &Self) {
        ffi::rtp_resolution_assign(self.native.pin_mut(), source.native());
    }
}
impl PartialEq for Resolution {
    fn eq(&self, rhs: &Self) -> bool {
        ffi::rtp_resolution_equal(self.native(), rhs.native())
    }
}
impl Eq for Resolution {}
impl Resolution {
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeRtpResolution>) -> Self {
        assert!(!native.is_null());
        Self { native }
    }
    pub(crate) fn native(&self) -> &ffi::NativeRtpResolution {
        self.native.as_ref().unwrap()
    }
    pub fn new(width: i32, height: i32) -> Self {
        Self::from_native(ffi::rtp_resolution_new(width, height))
    }
    pub fn width(&self) -> i32 {
        ffi::rtp_resolution_width(self.native())
    }
    pub fn height(&self) -> i32 {
        ffi::rtp_resolution_height(self.native())
    }
    pub fn set_width(&mut self, width: i32) {
        ffi::rtp_resolution_set_width(self.native.pin_mut(), width);
    }
    pub fn set_height(&mut self, height: i32) {
        ffi::rtp_resolution_set_height(self.native.pin_mut(), height);
    }
    /// Calls SDK PixelCount iff its signed-int multiplication is representable.
    /// None rejects only overflow, not harmless negative/zero dimensions.
    pub fn pixel_count(&self) -> Option<i32> {
        let mut valid = false;
        let result = ffi::rtp_resolution_pixel_count(self.native(), &mut valid);
        valid.then_some(result)
    }
    pub fn to_pair(&self) -> (i32, i32) {
        let pair = ffi::rtp_resolution_to_pair(self.native());
        (pair.first, pair.second)
    }
}
impl std::fmt::Debug for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolution")
            .field("width", &self.width())
            .field("height", &self.height())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    VeryLow,
    Low,
    Medium,
    High,
    Other(i32),
}
impl Priority {
    pub(crate) fn from_native(value: i32) -> Self {
        match value {
            0 => Self::VeryLow,
            1 => Self::Low,
            2 => Self::Medium,
            3 => Self::High,
            value => Self::Other(value),
        }
    }
    pub(crate) fn to_native(self) -> i32 {
        match self {
            Self::VeryLow => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::Other(value) => value,
        }
    }
}

/// Complete owned SDK encoding value. Storage imposes no installation policy.
/// Native equality deliberately omits scalability_mode and request_key_frame.
pub struct RtpEncodingParameters {
    native: cxx::UniquePtr<ffi::NativeRtpEncoding>,
}
// SAFETY: SDK value owns primitives, optional primitives, byte strings, uint32
// vectors, Resolution and RtpCodec values. No retained references/callbacks,
// lazy state or native origin. Shared methods read/copy; mutation is exclusive.
unsafe impl Send for RtpEncodingParameters {}
unsafe impl Sync for RtpEncodingParameters {}
impl Default for RtpEncodingParameters {
    fn default() -> Self {
        Self::from_native(ffi::rtp_encoding_default())
    }
}
impl Clone for RtpEncodingParameters {
    fn clone(&self) -> Self {
        Self::from_native(ffi::rtp_encoding_clone(self.native()))
    }
    fn clone_from(&mut self, source: &Self) {
        ffi::rtp_encoding_assign(self.native.pin_mut(), source.native());
    }
}
impl PartialEq for RtpEncodingParameters {
    fn eq(&self, rhs: &Self) -> bool {
        ffi::rtp_encoding_equal(self.native(), rhs.native())
    }
}
// No Eq: native floating-point fields can contain NaNs.
impl RtpEncodingParameters {
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeRtpEncoding>) -> Self {
        assert!(!native.is_null());
        Self { native }
    }
    pub(crate) fn native(&self) -> &ffi::NativeRtpEncoding {
        self.native.as_ref().unwrap()
    }
    fn fields(&self) -> ffi::FfiRtpEncodingFields {
        ffi::rtp_encoding_fields(self.native())
    }
    pub fn ssrc(&self) -> Option<u32> {
        let fields = self.fields();
        fields.has_ssrc.then_some(fields.ssrc)
    }
    pub fn set_ssrc(&mut self, value: Option<u32>) {
        ffi::rtp_encoding_set_ssrc(self.native.pin_mut(), value.is_some(), value.unwrap_or(0));
    }
    pub fn bitrate_priority(&self) -> f64 {
        self.fields().bitrate_priority
    }
    pub fn set_bitrate_priority(&mut self, value: f64) {
        ffi::rtp_encoding_set_bitrate_priority(self.native.pin_mut(), value);
    }
    pub fn network_priority(&self) -> Priority {
        Priority::from_native(self.fields().network_priority)
    }
    pub fn set_network_priority(&mut self, value: Priority) {
        ffi::rtp_encoding_set_network_priority(self.native.pin_mut(), value.to_native());
    }
    pub fn max_bitrate_bps(&self) -> Option<i32> {
        let fields = self.fields();
        fields.has_max_bitrate_bps.then_some(fields.max_bitrate_bps)
    }
    pub fn set_max_bitrate_bps(&mut self, value: Option<i32>) {
        ffi::rtp_encoding_set_max_bitrate_bps(
            self.native.pin_mut(),
            value.is_some(),
            value.unwrap_or(0),
        );
    }
    pub fn min_bitrate_bps(&self) -> Option<i32> {
        let fields = self.fields();
        fields.has_min_bitrate_bps.then_some(fields.min_bitrate_bps)
    }
    pub fn set_min_bitrate_bps(&mut self, value: Option<i32>) {
        ffi::rtp_encoding_set_min_bitrate_bps(
            self.native.pin_mut(),
            value.is_some(),
            value.unwrap_or(0),
        );
    }
    pub fn max_framerate(&self) -> Option<f64> {
        let fields = self.fields();
        fields.has_max_framerate.then_some(fields.max_framerate)
    }
    pub fn set_max_framerate(&mut self, value: Option<f64>) {
        ffi::rtp_encoding_set_max_framerate(
            self.native.pin_mut(),
            value.is_some(),
            value.unwrap_or(0.0),
        );
    }
    pub fn num_temporal_layers(&self) -> Option<i32> {
        let fields = self.fields();
        fields
            .has_num_temporal_layers
            .then_some(fields.num_temporal_layers)
    }
    pub fn set_num_temporal_layers(&mut self, value: Option<i32>) {
        ffi::rtp_encoding_set_num_temporal_layers(
            self.native.pin_mut(),
            value.is_some(),
            value.unwrap_or(0),
        );
    }
    pub fn scale_resolution_down_by(&self) -> Option<f64> {
        let fields = self.fields();
        fields
            .has_scale_resolution_down_by
            .then_some(fields.scale_resolution_down_by)
    }
    pub fn set_scale_resolution_down_by(&mut self, value: Option<f64>) {
        ffi::rtp_encoding_set_scale_resolution_down_by(
            self.native.pin_mut(),
            value.is_some(),
            value.unwrap_or(0.0),
        );
    }
    pub fn active(&self) -> bool {
        self.fields().active
    }
    pub fn set_active(&mut self, value: bool) {
        ffi::rtp_encoding_set_active(self.native.pin_mut(), value);
    }
    pub fn request_key_frame(&self) -> bool {
        self.fields().request_key_frame
    }
    pub fn set_request_key_frame(&mut self, value: bool) {
        ffi::rtp_encoding_set_request_key_frame(self.native.pin_mut(), value);
    }
    pub fn adaptive_ptime(&self) -> bool {
        self.fields().adaptive_ptime
    }
    pub fn set_adaptive_ptime(&mut self, value: bool) {
        ffi::rtp_encoding_set_adaptive_ptime(self.native.pin_mut(), value);
    }
    pub fn csrcs(&self) -> Option<Vec<u32>> {
        let fields = self.fields();
        fields.has_csrcs.then_some(fields.csrcs)
    }
    pub fn set_csrcs(&mut self, value: Option<&[u32]>) {
        ffi::rtp_encoding_set_csrcs(self.native.pin_mut(), value.is_some(), value.unwrap_or(&[]));
    }
    pub fn rid_bytes(&self) -> Vec<u8> {
        self.fields().rid
    }
    pub fn set_rid(&mut self, value: impl AsRef<[u8]>) {
        ffi::rtp_encoding_set_rid(self.native.pin_mut(), value.as_ref());
    }
    pub fn scalability_mode_bytes(&self) -> Option<Vec<u8>> {
        let fields = self.fields();
        fields
            .has_scalability_mode
            .then_some(fields.scalability_mode)
    }
    pub fn set_scalability_mode(&mut self, value: Option<&[u8]>) {
        ffi::rtp_encoding_set_scalability_mode(
            self.native.pin_mut(),
            value.is_some(),
            value.unwrap_or(&[]),
        );
    }
    pub fn scale_resolution_down_to(&self) -> Option<Resolution> {
        let native = ffi::rtp_encoding_scale_to(self.native());
        if native.is_null() {
            None
        } else {
            Some(Resolution::from_native(native))
        }
    }
    pub fn set_scale_resolution_down_to(&mut self, value: Option<&Resolution>) {
        match value {
            Some(value) => ffi::rtp_encoding_set_scale_to(self.native.pin_mut(), value.native()),
            None => ffi::rtp_encoding_clear_scale_to(self.native.pin_mut()),
        }
    }
}
impl std::fmt::Debug for RtpEncodingParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpEncodingParameters")
            .field("ssrc", &self.ssrc())
            .field("csrcs", &self.csrcs())
            .field("bitrate_priority", &self.bitrate_priority())
            .field("network_priority", &self.network_priority())
            .field("max_bitrate_bps", &self.max_bitrate_bps())
            .field("min_bitrate_bps", &self.min_bitrate_bps())
            .field("max_framerate", &self.max_framerate())
            .field("num_temporal_layers", &self.num_temporal_layers())
            .field("scale_resolution_down_by", &self.scale_resolution_down_by())
            .field("scale_resolution_down_to", &self.scale_resolution_down_to())
            .field("scalability_mode_bytes", &self.scalability_mode_bytes())
            .field("active", &self.active())
            .field("rid_bytes", &self.rid_bytes())
            .field("request_key_frame", &self.request_key_frame())
            .field("adaptive_ptime", &self.adaptive_ptime())
            .finish()
    }
}
