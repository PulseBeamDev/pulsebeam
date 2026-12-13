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
pub struct RtpCodecCapability {
    native: cxx::UniquePtr<ffi::NativeRtpCodecCapability>,
    fields: ffi::FfiRtpCodecCapabilityFields,
}
// SAFETY: owned primitive/string/vector/map metadata only. Shared access reads;
// all writes are exclusively borrowed and destruction has no engine affinity.
unsafe impl Send for RtpCodecCapability {}
unsafe impl Sync for RtpCodecCapability {}
impl RtpCodecCapability {
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeRtpCodecCapability>) -> Self {
        let fields =
            ffi::rtp_codec_capability_fields(native.as_ref().expect("native codec capability"));
        Self { native, fields }
    }
    pub(crate) fn native(&self) -> &ffi::NativeRtpCodecCapability {
        self.native.as_ref().unwrap()
    }
}

/// Entire owned SDK RtpCapabilities. Child snapshots are independent copies.
pub struct RtpCapabilities {
    native: cxx::UniquePtr<ffi::NativeRtpCapabilities>,
}
// SAFETY: owned primitive/string/vector/map metadata only. Shared access reads;
// all writes are exclusively borrowed and destruction has no engine affinity.
unsafe impl Send for RtpCapabilities {}
unsafe impl Sync for RtpCapabilities {}
impl Default for RtpCapabilities {
    fn default() -> Self {
        Self::from_native(ffi::rtp_capabilities_default())
    }
}
impl Clone for RtpCapabilities {
    fn clone(&self) -> Self {
        Self::from_native(ffi::rtp_capabilities_clone(self.native()))
    }
    fn clone_from(&mut self, source: &Self) {
        ffi::rtp_capabilities_assign(self.native.pin_mut(), source.native());
    }
}
impl PartialEq for RtpCapabilities {
    fn eq(&self, other: &Self) -> bool {
        ffi::rtp_capabilities_equal(self.native(), other.native())
    }
}
impl Eq for RtpCapabilities {}
impl RtpCapabilities {
    pub(crate) fn from_native(native: cxx::UniquePtr<ffi::NativeRtpCapabilities>) -> Self {
        assert!(!native.is_null());
        Self { native }
    }
    pub(crate) fn native(&self) -> &ffi::NativeRtpCapabilities {
        self.native.as_ref().unwrap()
    }
}

impl RtpCodecCapability {
    pub fn name_bytes(&self) -> &[u8] {
        &self.fields.name
    }
    pub fn kind(&self) -> crate::MediaType {
        crate::MediaType::from_native(self.fields.kind)
    }
    pub fn parameters(&self) -> &[ffi::FfiRtpCodecParameter] {
        &self.fields.parameters
    }
    pub fn preferred_payload_type(&self) -> Option<i32> {
        self.fields
            .has_payload_type
            .then_some(self.fields.payload_type)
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

impl RtpCapabilities {
    pub fn codecs(&self) -> Vec<RtpCodecCapability> {
        (0..ffi::rtp_capabilities_codecs_len(self.native()))
            .map(|index| {
                RtpCodecCapability::from_native(ffi::rtp_capabilities_codecs_get(
                    self.native(),
                    index,
                ))
            })
            .collect()
    }
    pub(crate) fn set_codecs<'a>(
        &mut self,
        values: impl IntoIterator<Item = &'a RtpCodecCapability>,
    ) {
        ffi::rtp_capabilities_codecs_clear(self.native.pin_mut());
        for value in values {
            ffi::rtp_capabilities_codecs_add(self.native.pin_mut(), value.native());
        }
    }
}
impl std::fmt::Debug for RtpCapabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpCapabilities")
            .field("codecs", &self.codecs())
            .finish()
    }
}
