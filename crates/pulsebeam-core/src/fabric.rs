//! Typed packet images and their authenticated WAN RTP projection.

use std::num::NonZeroU16;

use arrayvec::ArrayVec;

pub const MAJOR: u8 = 1;
pub const REGISTRY_REVISION: u8 = 1;
pub const MAX_UDP_PAYLOAD_BYTES: u16 = 1_280 - 40 - 8;
/// Protected receiver RTP and RTX, independently of the peer path ceiling.
pub const MAX_CLIENT_RTP_BYTES: usize = 1_200;
pub const SRTP_GCM_TAG_BYTES: usize = 16;
pub const MAX_GCM_RTP_BYTES: usize = MAX_UDP_PAYLOAD_BYTES as usize - SRTP_GCM_TAG_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Profile {
    Opus = 96,
    Av1 = 97,
    Opaque = 98,
    H264 = 102,
    // Assigned compatibility rows are not enabled on any peer association.
    H264Independent = 104,
    Vp8 = 106,
    Vp9 = 108,
    Av1Independent = 110,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacketService {
    Normal,
    LowDelay,
}

impl Profile {
    pub const fn default_service(self) -> PacketService {
        match self {
            Self::Opus => PacketService::LowDelay,
            Self::H264
            | Self::Av1
            | Self::Vp8
            | Self::Vp9
            | Self::H264Independent
            | Self::Av1Independent
            | Self::Opaque => PacketService::Normal,
        }
    }

    pub const fn clock_rate(self) -> u32 {
        match self {
            Self::Opus => 48_000,
            Self::H264
            | Self::Av1
            | Self::Vp8
            | Self::Vp9
            | Self::H264Independent
            | Self::Av1Independent
            | Self::Opaque => 90_000,
        }
    }

    /// Resolve only primary rows enabled for peer associations.
    pub const fn from_pt(pt: u8) -> Result<Self, WireError> {
        match pt {
            96 => Ok(Self::Opus),
            97 => Ok(Self::Av1),
            98 => Ok(Self::Opaque),
            102 => Ok(Self::H264),
            _ => Err(WireError::PayloadType),
        }
    }

    pub const fn payload_types(self) -> Result<[u8; 2], WireError> {
        match Self::from_pt(self as u8) {
            Ok(profile) => Ok(profile.registered_payload_types()),
            Err(error) => Err(error),
        }
    }

    // The canonical packet codec also serves qualification before a row
    // may be requested, bound to a peer or advertised.
    const fn registered_payload_types(self) -> [u8; 2] {
        let rtx = match self {
            Self::Opus => 99,
            Self::Av1 => 100,
            Self::Opaque => 101,
            Self::H264 => 103,
            Self::H264Independent => 105,
            Self::Vp8 => 107,
            Self::Vp9 => 109,
            Self::Av1Independent => 111,
        };
        [self as u8, rtx]
    }

    pub const fn is_video(self) -> bool {
        matches!(
            self,
            Self::H264
                | Self::Av1
                | Self::Vp8
                | Self::Vp9
                | Self::H264Independent
                | Self::Av1Independent
        )
    }

    fn validate_payload(len: usize) -> Result<(), WireError> {
        (len != 0).then_some(()).ok_or(WireError::PayloadLength)
    }
}

/// Registered metadata. IDs 0 and 1 are not legal packet extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ExtensionKind {
    DependencyDescriptor = 2,
    AbsoluteCaptureTime = 3,
    AudioLevel = 4,
    VideoOrientation = 5,
    VideoLayersAllocation = 6,
    VideoContentType = 7,
    ColorSpace = 8,
    PlayoutDelay = 9,
}

impl ExtensionKind {
    pub const fn minimum_revision(self) -> u8 {
        match self {
            Self::DependencyDescriptor | Self::AbsoluteCaptureTime => 0,
            _ => 1,
        }
    }

    pub const fn from_id(id: u8) -> Result<Self, WireError> {
        match id {
            2 => Ok(Self::DependencyDescriptor),
            3 => Ok(Self::AbsoluteCaptureTime),
            4 => Ok(Self::AudioLevel),
            5 => Ok(Self::VideoOrientation),
            6 => Ok(Self::VideoLayersAllocation),
            7 => Ok(Self::VideoContentType),
            8 => Ok(Self::ColorSpace),
            9 => Ok(Self::PlayoutDelay),
            _ => Err(WireError::ExtensionId),
        }
    }

    pub const fn is_permitted_on(self, profile: Profile) -> bool {
        match self {
            Self::DependencyDescriptor | Self::AbsoluteCaptureTime => true,
            Self::AudioLevel => matches!(profile, Profile::Opus),
            _ => profile.is_video(),
        }
    }

    pub fn validate(self, profile: Profile, value: &[u8]) -> Result<(), WireError> {
        if !self.is_permitted_on(profile) {
            return Err(WireError::ExtensionProfile);
        }
        let valid = match self {
            Self::DependencyDescriptor => (3..=255).contains(&value.len()),
            Self::AbsoluteCaptureTime => crate::rtp_wire::valid_absolute_capture_time(value),
            Self::AudioLevel => value.len() == 1,
            Self::VideoOrientation => matches!(value, [bits] if *bits <= 0x0f),
            Self::VideoLayersAllocation => crate::vla::validate(value).is_ok(),
            Self::VideoContentType => matches!(value, [0 | 1]),
            Self::ColorSpace => matches!(value.len(), 4 | 28),
            Self::PlayoutDelay => match *value {
                [a, b, c] => u16::from_be_bytes([a, b]) >> 4 <= u16::from_be_bytes([b & 15, c]),
                _ => false,
            },
        };
        valid.then_some(()).ok_or(WireError::ExtensionValue)
    }

    pub const fn bit(self) -> u16 {
        1_u16.wrapping_shl(self as u32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extension<'a> {
    pub kind: ExtensionKind,
    pub value: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub profile: Profile,
    pub marker: bool,
    pub position: canonical::Position,
    pub timestamp: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("Fabric packet exceeds its envelope")]
    Oversize,
    #[error("invalid Fabric packet header")]
    Header,
    #[error("unexpected WAN SSRC")]
    RouteKey,
    #[error("unassigned Fabric payload type")]
    PayloadType,
    #[error("invalid payload length for the Fabric profile")]
    PayloadLength,
    #[error("invalid extension length, order, packing or padding")]
    ExtensionLayout,
    #[error("unknown Fabric extension ID")]
    ExtensionId,
    #[error("extension is not permitted on the Fabric payload profile")]
    ExtensionProfile,
    #[error("invalid Fabric extension value")]
    ExtensionValue,
    #[error("output buffer too small for Fabric image")]
    OutputTooSmall,
}

/// One validated Fabric value. The route key is not part of the local value.
/// Payload storage may be borrowed or owned by the dataplane; the holder must
/// keep it immutable. The private metadata block contains just the optional
/// elements in canonical form, without alignment padding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabricPacket<P, E = Box<[u8]>> {
    header: Header,
    target_count: u8,
    form: Form,
    optional: E,
    payload: P,
    source_protected_bytes: Option<NonZeroU16>,
    wan_received_bytes: Option<NonZeroU16>,
}

impl FabricPacket<&[u8]> {
    pub fn copy_payload(self) -> OwnedPacket {
        FabricPacket {
            header: self.header,
            target_count: self.target_count,
            form: self.form,
            optional: self.optional,
            payload: bytes::Bytes::copy_from_slice(self.payload),
            source_protected_bytes: self.source_protected_bytes,
            wan_received_bytes: self.wan_received_bytes,
        }
    }
}

impl<P: AsRef<[u8]>> FabricPacket<P> {
    /// Validates and packs a fresh source packet, without copying its payload.
    pub fn new(
        header: Header,
        extensions: &[Extension<'_>],
        payload: P,
    ) -> Result<Self, WireError> {
        Self::pack(header, extensions, payload, None)
    }

    fn pack(
        header: Header,
        extensions: &[Extension<'_>],
        payload: P,
        width: Option<ExtensionWidth>,
    ) -> Result<Self, WireError> {
        let mut sorted = ArrayVec::<_, 8>::new();
        for ext in extensions {
            sorted
                .try_push(*ext)
                .map_err(|_| WireError::ExtensionLayout)?;
            ext.kind.validate(header.profile, ext.value)?;
        }
        sorted.sort_unstable_by_key(|ext| ext.kind);
        if sorted
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.kind == b.kind))
        {
            return Err(WireError::ExtensionLayout);
        }
        let needs_two = sorted.iter().any(|ext| ext.value.len() > 16);
        let form = match (width, needs_two) {
            (Some(Form::One), true) => return Err(WireError::ExtensionLayout),
            (Some(Form::Two), _) | (None, true) => Form::Two,
            _ => Form::One,
        };
        let optional_len = sorted.iter().fold(0_usize, |len, ext| {
            len.saturating_add(form.element_bytes(ext.value.len()))
        });
        let payload_len = payload.as_ref().len();
        Profile::validate_payload(payload_len)?;
        let mut optional = Vec::with_capacity(optional_len);
        for ext in sorted {
            let len = u8::try_from(ext.value.len()).map_err(|_| WireError::ExtensionValue)?;
            let (first, second) = form.element_header(ext.kind as u8, len);
            optional.push(first);
            optional.extend(second);
            optional.extend_from_slice(ext.value);
        }
        Ok(Self {
            header,
            target_count: 0,
            form,
            optional: optional.into_boxed_slice(),
            payload,
            source_protected_bytes: None,
            wan_received_bytes: None,
        })
    }
}

/// Fanout can give one authenticated payload to independent destinations
/// with different metadata and cutoff lifetimes.
pub type OwnedPacket = FabricPacket<bytes::Bytes>;

impl TryFrom<canonical::Original<'_>> for OwnedPacket {
    type Error = WireError;

    fn try_from(original: canonical::Original<'_>) -> Result<Self, WireError> {
        let dd = (original.dd.count() != 0).then_some(Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: original.dd.bytes(),
        });
        let mut packet = FabricPacket::new(
            Header {
                profile: original.profile,
                marker: original.marker,
                position: original.position,
                timestamp: original.timestamp,
            },
            dd.as_slice(),
            bytes::Bytes::copy_from_slice(original.payload),
        )?;
        packet.target_count = original.dd.count();
        Ok(packet)
    }
}

impl OwnedPacket {
    /// Replace only the publisher's qualified DD. Client transport measurements
    /// still refer to the original authenticated input, not the expanded header.
    pub fn normalized_dd(&self, targets: u8, raw: &[u8]) -> Result<Self, WireError> {
        let mut extensions = ArrayVec::<_, 8>::new();
        for mut ext in self.extensions() {
            if ext.kind == ExtensionKind::DependencyDescriptor {
                ext.value = raw;
            }
            extensions
                .try_push(ext)
                .map_err(|_| WireError::ExtensionLayout)?;
        }
        let mut image = Self::new(self.header, &extensions, self.shared_payload())?
            .with_target_count(targets)?;
        image.source_protected_bytes = self.source_protected_bytes;
        Ok(image)
    }

    pub fn shared_payload(&self) -> bytes::Bytes {
        self.payload.clone()
    }
}

pub type BorrowedPacket<'a> = FabricPacket<&'a [u8], &'a [u8]>;

impl BorrowedPacket<'_> {
    /// Move a validated borrowed image into owner-local immutable storage.
    pub fn into_owned(self) -> OwnedPacket {
        FabricPacket {
            header: self.header,
            target_count: self.target_count,
            form: self.form,
            optional: self.optional.into(),
            payload: bytes::Bytes::copy_from_slice(self.payload),
            source_protected_bytes: self.source_protected_bytes,
            wan_received_bytes: self.wan_received_bytes,
        }
    }
}

impl<P: AsRef<[u8]>, E: AsRef<[u8]>> FabricPacket<P, E> {
    pub const fn header(&self) -> Header {
        self.header
    }

    /// Set by the publishing edge after qualification, or copied from authenticated ID 1.
    pub fn with_target_count(mut self, count: u8) -> Result<Self, WireError> {
        self.target_count = count;
        self.dependencies()?;
        Ok(self)
    }

    pub fn dependencies(&self) -> Result<canonical::Dependencies<'_>, WireError> {
        match self
            .extensions()
            .find(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
        {
            Some(ext) => canonical::Dependencies::new(self.target_count, ext.value),
            None if self.target_count == 0 => Ok(canonical::Dependencies::NONE),
            None => Err(WireError::ExtensionValue),
        }
    }

    pub fn original(&self) -> Result<canonical::Original<'_>, WireError> {
        Ok(canonical::Original {
            position: self.header.position,
            profile: self.header.profile,
            marker: self.header.marker,
            timestamp: self.header.timestamp,
            dd: self.dependencies()?,
            payload: self.payload(),
        })
    }

    /// Compare source facts independently of extension packing.
    pub fn same_content(&self, other: &Self) -> bool {
        self.target_count == other.target_count
            && self.header.profile == other.header.profile
            && self.header.marker == other.header.marker
            && self.header.position == other.header.position
            && self.header.timestamp == other.header.timestamp
            && self.payload() == other.payload()
            && if self.form == other.form {
                self.optional.as_ref() == other.optional.as_ref()
            } else {
                self.extensions()
                    .map(|ext| (ext.kind, ext.value))
                    .eq(other.extensions().map(|ext| (ext.kind, ext.value)))
            }
    }

    pub fn as_view(&self) -> BorrowedPacket<'_> {
        FabricPacket {
            header: self.header,
            target_count: self.target_count,
            form: self.form,
            optional: self.optional.as_ref(),
            payload: self.payload(),
            source_protected_bytes: self.source_protected_bytes,
            wan_received_bytes: self.wan_received_bytes,
        }
    }

    /// Set the canonical timestamp on a newly admitted endpoint media image,
    /// before it becomes visible to any branch or repair store.
    #[must_use]
    pub fn with_admitted_media_timestamp(mut self, timestamp: u32) -> Self {
        self.header.timestamp = timestamp;
        self
    }

    /// Associate the authenticated publisher primary size with this in-process copy.
    /// WAN RTP does not carry this local measurement.
    pub fn with_source_protected_bytes(mut self, bytes: NonZeroU16) -> Self {
        self.source_protected_bytes = Some(bytes);
        self
    }

    pub const fn source_protected_bytes(&self) -> Option<NonZeroU16> {
        self.source_protected_bytes
    }

    pub const fn wan_received_bytes(&self) -> Option<NonZeroU16> {
        self.wan_received_bytes
    }

    pub fn payload(&self) -> &[u8] {
        self.payload.as_ref()
    }

    pub fn extensions(&self) -> impl Iterator<Item = Extension<'_>> {
        let mut rest = self.optional.as_ref();
        std::iter::from_fn(move || {
            let (id, value, next) = self.form.read_element(rest).ok()?;
            rest = next;
            Some(Extension {
                kind: ExtensionKind::from_id(id).ok()?,
                value,
            })
        })
    }

    /// Local RTP image, including adapter metadata. Peer sizing uses the canonical layout.
    pub fn rtp_plaintext_len(&self) -> usize {
        rtp_size(self.optional.as_ref().len(), self.payload().len())
    }
}

fn rtp_size(optional_len: usize, payload_len: usize) -> usize {
    crate::rtp_wire::encoded_len(payload_len, optional_len).unwrap_or(usize::MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionWidth {
    One,
    Two,
}

use ExtensionWidth as Form;

impl Form {
    const fn header_bytes(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }

    const fn element_bytes(self, len: usize) -> usize {
        self.header_bytes().saturating_add(len)
    }

    const fn element_header(self, id: u8, len: u8) -> (u8, Option<u8>) {
        match self {
            Self::One => ((id << 4) | len.saturating_sub(1), None),
            Self::Two => (id, Some(len)),
        }
    }

    fn read_element(self, bytes: &[u8]) -> Result<(u8, &[u8], &[u8]), WireError> {
        let (id, len, tail) = match (self, bytes) {
            (Self::One, [first, tail @ ..]) => (first >> 4, (first & 15).saturating_add(1), tail),
            (Self::Two, [id, len, tail @ ..]) => (*id, *len, tail),
            _ => return Err(WireError::ExtensionLayout),
        };
        let (value, rest) = tail
            .split_at_checked(usize::from(len))
            .ok_or(WireError::ExtensionLayout)?;
        Ok((id, value, rest))
    }
}

pub mod canonical;
#[cfg(not(target_arch = "wasm32"))]
pub mod cutoff;
#[cfg(not(target_arch = "wasm32"))]
pub mod discovery;
pub mod emission;
pub mod local;
#[cfg(not(target_arch = "wasm32"))]
pub mod measurement;
pub mod media_source;
#[cfg(not(target_arch = "wasm32"))]
pub mod selector;

#[cfg(test)]
mod tests;
