//! Select codecs without reconstructing native capabilities.
use crate::ffi;

/// Transceiver operation failure with the full owning native SDK error.
/// Binding and safety failures happen before SDK dispatch and are not
/// synthesized native RTCError completions.
#[derive(Debug)]
pub enum RtpTransceiverOperationError {
    Binding(crate::PeerError),
    Native(crate::RtcError),
    /// Installing an unknown preferred direction reaches a fatal deferred
    /// SDK codec-selection switch. Pure direction/header metadata is unchanged.
    UnsafeDirection(i32),
}
/// Capability-installation spelling of the shared transceiver operation error.
pub type RtpCapabilityInstallError = RtpTransceiverOperationError;
impl std::fmt::Display for RtpTransceiverOperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Binding(error) => std::fmt::Display::fmt(error, f),
            Self::Native(error) => write!(f, "native RTP transceiver operation failed: {error:?}"),
            Self::UnsafeDirection(raw) => write!(
                f,
                "preferred direction {raw} reaches a fatal deferred SDK codec-selection switch"
            ),
        }
    }
}
impl std::error::Error for RtpTransceiverOperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Binding(error) => Some(error),
            Self::Native(error) => Some(error),
            Self::UnsafeDirection(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum RtpTransceiverDirectionValue {
    SendReceive,
    SendOnly,
    ReceiveOnly,
    Inactive,
    Stopped,
    Other(i32),
}
impl RtpTransceiverDirectionValue {
    pub const fn from_raw(raw: i32) -> Self {
        match raw {
            0 => Self::SendReceive,
            1 => Self::SendOnly,
            2 => Self::ReceiveOnly,
            3 => Self::Inactive,
            4 => Self::Stopped,
            value => Self::Other(value),
        }
    }
    pub const fn raw(self) -> i32 {
        match self {
            Self::SendReceive => 0,
            Self::SendOnly => 1,
            Self::ReceiveOnly => 2,
            Self::Inactive => 3,
            Self::Stopped => 4,
            Self::Other(value) => value,
        }
    }
}
impl PartialEq for RtpTransceiverDirectionValue {
    fn eq(&self, other: &Self) -> bool {
        self.raw() == other.raw()
    }
}
impl Eq for RtpTransceiverDirectionValue {}
impl std::hash::Hash for RtpTransceiverDirectionValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.raw(), state);
    }
}

/// The SDK capability remains intact for installation.
pub struct RtpCodecCapability(pub(crate) ffi::FfiRtpCodecCapabilityFields);

// SAFETY: only owned SDK values without engine affinity, exposed read-only.
unsafe impl Send for RtpCodecCapability {}
unsafe impl Sync for RtpCodecCapability {}

impl RtpCodecCapability {
    pub(crate) fn as_ref(&self) -> ffi::FfiRtpCodecRef<'_> {
        ffi::FfiRtpCodecRef {
            codec: self.0.native.as_ref().expect("native codec capability"),
        }
    }
    pub fn name_bytes(&self) -> &[u8] {
        &self.0.name
    }
    pub fn kind(&self) -> crate::MediaType {
        crate::MediaType::from_native(self.0.kind)
    }
    pub fn parameters(&self) -> &[ffi::FfiRtpCodecParameter] {
        &self.0.parameters
    }
    pub fn preferred_payload_type(&self) -> Option<i32> {
        self.0.has_payload_type.then_some(self.0.payload_type)
    }
}
impl std::fmt::Debug for RtpCodecCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpCodecCapability")
            .field("name", &self.name_bytes())
            .field("preferred_payload_type", &self.preferred_payload_type())
            .finish()
    }
}
