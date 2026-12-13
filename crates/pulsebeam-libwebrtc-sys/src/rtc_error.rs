use crate::ffi;
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtcErrorType {
    None,
    UnsupportedOperation,
    UnsupportedParameter,
    InvalidParameter,
    InvalidRange,
    SyntaxError,
    InvalidState,
    InvalidModification,
    NetworkError,
    ResourceExhausted,
    InternalError,
    OperationErrorWithData,
    Other(i32),
}
impl RtcErrorType {
    fn from_native(value: i32) -> Self {
        match value {
            0 => Self::None,
            1 => Self::UnsupportedOperation,
            2 => Self::UnsupportedParameter,
            3 => Self::InvalidParameter,
            4 => Self::InvalidRange,
            5 => Self::SyntaxError,
            6 => Self::InvalidState,
            7 => Self::InvalidModification,
            8 => Self::NetworkError,
            9 => Self::ResourceExhausted,
            10 => Self::InternalError,
            11 => Self::OperationErrorWithData,
            value => Self::Other(value),
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtcErrorDetailType {
    None,
    DataChannelFailure,
    DtlsFailure,
    FingerprintFailure,
    SctpFailure,
    SdpSyntaxError,
    HardwareEncoderNotAvailable,
    HardwareEncoderError,
    Other(i32),
}
impl RtcErrorDetailType {
    fn from_native(value: i32) -> Self {
        match value {
            0 => Self::None,
            1 => Self::DataChannelFailure,
            2 => Self::DtlsFailure,
            3 => Self::FingerprintFailure,
            4 => Self::SctpFailure,
            5 => Self::SdpSyntaxError,
            6 => Self::HardwareEncoderNotAvailable,
            7 => Self::HardwareEncoderError,
            value => Self::Other(value),
        }
    }
}

/// The immutable error returned by the SDK operation.
#[derive(Clone)]
pub struct RtcError(ffi::FfiRtcError);

impl RtcError {
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeRtcError>) -> Self {
        Self(ffi::rtc_error_fields(
            native.as_ref().expect("SDK operation result"),
        ))
    }
    pub fn kind(&self) -> RtcErrorType {
        RtcErrorType::from_native(self.0.kind)
    }
    pub fn message_bytes(&self) -> &[u8] {
        &self.0.message_bytes
    }
    pub fn message(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.message_bytes())
    }
    pub fn error_detail(&self) -> RtcErrorDetailType {
        RtcErrorDetailType::from_native(self.0.detail)
    }
    pub fn sctp_cause_code(&self) -> Option<u16> {
        let value = &self.0;
        value.has_sctp_cause_code.then_some(value.sctp_cause_code)
    }
    pub fn is_ok(&self) -> bool {
        self.kind() == RtcErrorType::None
    }
}
impl fmt::Debug for RtcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtcError")
            .field("kind", &self.kind())
            .field("detail", &self.error_detail())
            .field("message", &self.message())
            .field("sctp_cause_code", &self.sctp_cause_code())
            .finish()
    }
}
impl fmt::Display for RtcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}
impl std::error::Error for RtcError {}
