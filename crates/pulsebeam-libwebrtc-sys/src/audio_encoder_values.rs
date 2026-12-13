//! Owning values for the pinned AudioEncoder and AudioEncoderFactory contracts.
//! Representability is separate from operation-specific native preconditions.
/// Exact native codec metric tag, including unknown future values.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct AudioEncoderCodecType(pub i32);
impl AudioEncoderCodecType {
    pub const OTHER: Self = Self(0);
    pub const OPUS: Self = Self(1);
    pub const ISAC: Self = Self(2);
    pub const PCMA: Self = Self(3);
    pub const PCMU: Self = Self(4);
    pub const G722: Self = Self(5);
}

/// Metadata for one contiguous encoding within an appended payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioEncodedInfoLeaf {
    pub encoded_bytes: usize,
    pub encoded_timestamp: u32,
    pub payload_type: i32,
    pub send_even_if_empty: bool,
    pub speech: bool,
    pub encoder_type: AudioEncoderCodecType,
}
impl Default for AudioEncodedInfoLeaf {
    fn default() -> Self {
        Self {
            encoded_bytes: 0,
            encoded_timestamp: 0,
            payload_type: 0,
            send_even_if_empty: false,
            speech: true,
            encoder_type: AudioEncoderCodecType::OTHER,
        }
    }
}

impl AudioEncodedInfoLeaf {
    pub(crate) fn from_native(value: crate::ffi::FfiAudioEncodedInfoLeaf) -> Self {
        Self {
            encoded_bytes: value.encoded_bytes,
            encoded_timestamp: value.encoded_timestamp,
            payload_type: value.payload_type,
            send_even_if_empty: value.send_even_if_empty,
            speech: value.speech,
            encoder_type: AudioEncoderCodecType(value.encoder_type),
        }
    }
}

/// Complete native packet metadata. Redundant leaves are in payload order.
/// If nonempty, their encoded byte counts must sum to the primary byte count
/// at encoding admission. Building a value alone does not run that admission.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AudioEncodedInfo {
    pub primary: AudioEncodedInfoLeaf,
    pub redundant: Vec<AudioEncodedInfoLeaf>,
}

/// Only the bytes newly appended by one encoding operation, not any preexisting
/// prefix in the native destination buffer. Zero bytes is a valid result.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AudioEncoderOutput {
    pub bytes: Vec<u8>,
    pub info: AudioEncodedInfo,
}
