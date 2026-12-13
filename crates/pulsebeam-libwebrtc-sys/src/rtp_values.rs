use crate::ffi;

/// An SDK encoding preserved intact across sender updates.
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
    pub(crate) fn supports_direct_profile(&self, simulcast: bool, temporal: bool) -> bool {
        let fields = self.fields();
        (!fields.has_scalability_mode || (temporal && fields.scalability_mode == b"L1T3"))
            && (simulcast
                || (!fields.has_scale_resolution_down_to
                    && (!fields.has_scale_resolution_down_by
                        || fields.scale_resolution_down_by == 1.0)))
            && (!fields.has_num_temporal_layers
                || fields.num_temporal_layers == if temporal { 3 } else { 1 })
    }
}
impl std::fmt::Debug for RtpEncodingParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpEncodingParameters")
            .field("ssrc", &self.ssrc())
            .field("max_bitrate_bps", &self.max_bitrate_bps())
            .field("max_framerate", &self.max_framerate())
            .field("num_temporal_layers", &self.num_temporal_layers())
            .field("scale_resolution_down_by", &self.scale_resolution_down_by())
            .field("scalability_mode_bytes", &self.scalability_mode_bytes())
            .field("active", &self.active())
            .field("rid_bytes", &self.rid_bytes())
            .finish()
    }
}
