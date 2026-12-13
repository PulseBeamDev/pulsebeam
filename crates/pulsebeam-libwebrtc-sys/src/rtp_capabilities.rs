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

/// Exact uint8_t scalability enum metadata, including unrecognized raw values.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ScalabilityMode(u8);
impl ScalabilityMode {
    pub const fn from_raw(raw: u8) -> Self {
        Self(raw)
    }
    pub const fn raw(self) -> u8 {
        self.0
    }
    pub fn all() -> Vec<Self> {
        ffi::rtp_scalability_modes_all()
            .into_iter()
            .map(Self)
            .collect()
    }
    pub fn native_name_bytes(self) -> Option<Vec<u8>> {
        Self::optional_native_name_bytes(Some(self))
    }
    /// SDK optional overload prints "nullopt" for absence. Unknown present
    /// metadata is rejected only before its fatal SDK string conversion.
    pub fn optional_native_name_bytes(value: Option<Self>) -> Option<Vec<u8>> {
        let mut valid = false;
        let bytes = ffi::rtp_scalability_mode_string(
            value.is_some(),
            value.map_or(0, Self::raw),
            &mut valid,
        );
        valid.then_some(bytes)
    }
    pub const L1T1: Self = Self(0);
    pub const L1T2: Self = Self(1);
    pub const L1T3: Self = Self(2);
    pub const L2T1: Self = Self(3);
    pub const L2T1H: Self = Self(4);
    pub const L2T1_KEY: Self = Self(5);
    pub const L2T2: Self = Self(6);
    pub const L2T2H: Self = Self(7);
    pub const L2T2_KEY: Self = Self(8);
    pub const L2T2_KEY_SHIFT: Self = Self(9);
    pub const L2T3: Self = Self(10);
    pub const L2T3H: Self = Self(11);
    pub const L2T3_KEY: Self = Self(12);
    pub const L3T1: Self = Self(13);
    pub const L3T1H: Self = Self(14);
    pub const L3T1_KEY: Self = Self(15);
    pub const L3T2: Self = Self(16);
    pub const L3T2H: Self = Self(17);
    pub const L3T2_KEY: Self = Self(18);
    pub const L3T3: Self = Self(19);
    pub const L3T3H: Self = Self(20);
    pub const L3T3_KEY: Self = Self(21);
    pub const S2T1: Self = Self(22);
    pub const S2T1H: Self = Self(23);
    pub const S2T2: Self = Self(24);
    pub const S2T2H: Self = Self(25);
    pub const S2T3: Self = Self(26);
    pub const S2T3H: Self = Self(27);
    pub const S3T1: Self = Self(28);
    pub const S3T1H: Self = Self(29);
    pub const S3T2: Self = Self(30);
    pub const S3T2H: Self = Self(31);
    pub const S3T3: Self = Self(32);
    pub const S3T3H: Self = Self(33);
}

/// Complete SDK direction metadata, distinct from the legacy four-state actor
/// convenience enum. Unknown fixed-underlying signed values remain storable.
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
    /// Exact SDK AbslStringify. Unrecognized metadata safely emits no bytes.
    pub fn native_string_bytes(self) -> Vec<u8> {
        ffi::rtp_direction_string(self.raw())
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
