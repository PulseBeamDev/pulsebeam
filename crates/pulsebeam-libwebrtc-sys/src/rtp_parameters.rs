use crate::{RtpEncodingParameters, ffi};

pub struct RtcpParameters(ffi::FfiRtcpParametersFields);

impl RtcpParameters {
    pub fn cname_bytes(self) -> Vec<u8> {
        self.0.cname_bytes
    }
    pub fn reduced_size(&self) -> bool {
        self.0.reduced_size
    }
    pub fn mux(&self) -> bool {
        self.0.mux
    }
}

/// Keep the SDK transaction and all unedited fields intact between Get and Set.
pub struct RtpParameters {
    native: cxx::UniquePtr<ffi::NativeRtpParameters>,
}
// SAFETY: SDK value contains only owned pure metadata values, vectors and
// strings. Shared reads do not mutate/cache; mutation needs exclusive access.
unsafe impl Send for RtpParameters {}
unsafe impl Sync for RtpParameters {}
impl RtpParameters {
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeRtpParameters>) -> Self {
        assert!(!native.is_null());
        Self { native }
    }
    pub(crate) fn native(&self) -> &ffi::NativeRtpParameters {
        self.native.as_ref().unwrap()
    }
    pub fn rtcp(&self) -> RtcpParameters {
        RtcpParameters(ffi::rtp_parameters_rtcp(self.native()))
    }
    pub fn encodings(&self) -> Vec<RtpEncodingParameters> {
        (0..ffi::rtp_parameters_encodings_len(self.native()))
            .map(|index| {
                RtpEncodingParameters::from_native(ffi::rtp_parameters_encodings_get(
                    self.native(),
                    index,
                ))
            })
            .collect()
    }
    pub fn set_encodings(&mut self, values: &[RtpEncodingParameters]) {
        ffi::rtp_parameters_encodings_clear(self.native.pin_mut());
        for value in values {
            ffi::rtp_parameters_encodings_add(self.native.pin_mut(), value.native());
        }
    }
}
