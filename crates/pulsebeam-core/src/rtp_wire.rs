//! Bounded RTP serialization using destination wire parameters.

use crate::packet::{RtpPacket, mux_payload_type};

pub mod channel;
pub mod resource;

pub const RTP_HEADER_BYTES: usize = 12;
pub const ABS_CAPTURE_TIME_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";

pub fn valid_absolute_capture_time(value: &[u8]) -> bool {
    matches!(value.len(), 8 | 16)
}

/// One installed primary, with optional two-byte DD and capture-time mappings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrimaryRtp {
    ssrc: u32,
    payload_type: u8,
    wire_bytes: u16,
    ids: Option<(u8, u8)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrimaryError {
    Wire,
    Scope,
}

/// Borrowed application data. Neither direction supplies its own PT or SSRC.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChannelPacket<'a> {
    pub sequence: u16,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: &'a [u8],
    pub descriptor: Option<&'a [u8]>,
    pub capture_time: Option<&'a [u8]>,
}

impl ChannelPacket<'_> {
    fn valid_metadata(self) -> bool {
        self.descriptor.is_none_or(|dd| {
            dd.len() <= crate::dd::MAX_DD_LEN && crate::dd::read_mandatory(dd).is_ok()
        }) && self.capture_time.is_none_or(valid_absolute_capture_time)
    }
}

impl PrimaryRtp {
    pub fn new(ssrc: u32, payload_type: u8, wire_bytes: u16) -> Option<Self> {
        (ssrc != 0 && mux_payload_type(payload_type) && usize::from(wire_bytes) >= RTP_HEADER_BYTES)
            .then_some(Self {
                ssrc,
                payload_type,
                wire_bytes,
                ids: None,
            })
    }

    pub fn with_metadata(mut self, descriptor: u8, capture_time: u8) -> Option<Self> {
        if descriptor == 0 || capture_time == 0 || descriptor == capture_time {
            return None;
        }
        self.ids = Some((descriptor, capture_time));
        Some(self)
    }

    pub fn wire_budget(self) -> usize {
        usize::from(self.wire_bytes)
    }
    pub fn payload_budget(self) -> usize {
        self.wire_budget().saturating_sub(RTP_HEADER_BYTES)
    }
    pub fn matches_primary(self, ssrc: u32, payload_type: u8) -> bool {
        self.ssrc == ssrc && self.payload_type == payload_type
    }

    pub fn header(self, packet: ChannelPacket<'_>) -> RtpHeader {
        RtpHeader {
            sequence: packet.sequence,
            timestamp: packet.timestamp,
            marker: packet.marker,
            ssrc: self.ssrc,
            payload_type: self.payload_type,
        }
    }

    pub fn parse(self, bytes: &[u8]) -> Result<ChannelPacket<'_>, PrimaryError> {
        if bytes.len() > self.wire_budget() {
            return Err(PrimaryError::Wire);
        }
        let packet = RtpPacket::parse(bytes).map_err(|_| PrimaryError::Wire)?;
        if !self.matches_primary(packet.ssrc(), packet.payload_type())
            || packet.first_csrc().is_some()
        {
            return Err(PrimaryError::Scope);
        }
        let mut data = ChannelPacket {
            sequence: packet.sequence(),
            timestamp: packet.timestamp(),
            marker: packet.marker(),
            payload: packet.payload(),
            ..Default::default()
        };
        if let Some(form) = packet.extension_profile() {
            let (dd, act) = self.ids.ok_or(PrimaryError::Scope)?;
            if !RtpExtensionForm::TwoByte.accepts(Some(form)) {
                return Err(PrimaryError::Scope);
            }
            for ext in packet.extensions().map_err(|_| PrimaryError::Wire)? {
                match ext.id() {
                    id if id == dd && data.descriptor.is_none() => {
                        data.descriptor = Some(ext.value());
                    }
                    id if id == act && data.capture_time.is_none() => {
                        data.capture_time = Some(ext.value());
                    }
                    _ => return Err(PrimaryError::Scope),
                }
            }
            if !data.valid_metadata() {
                return Err(PrimaryError::Wire);
            }
        }
        Ok(data)
    }

    fn prepare<'a>(
        self,
        packet: ChannelPacket<'a>,
    ) -> Option<(PacketLayout, impl Iterator<Item = (u8, &'a [u8])>)> {
        if !packet.valid_metadata() {
            return None;
        }
        let (dd, act) = self.ids.unwrap_or_default();
        let extensions = packet
            .descriptor
            .map(|bytes| (dd, bytes))
            .into_iter()
            .chain(packet.capture_time.map(|bytes| (act, bytes)));
        let layout = PacketLayout::new(
            packet.payload.len(),
            extensions.clone().map(|(id, data)| (id, data.len())),
            RtpExtensionForm::TwoByte,
        )?;
        Some((layout, extensions))
    }

    pub fn layout(self, packet: ChannelPacket<'_>) -> Option<PacketLayout> {
        self.prepare(packet).map(|(layout, _)| layout)
    }

    pub fn write(self, packet: ChannelPacket<'_>, out: &mut Vec<u8>) -> bool {
        let Some((layout, extensions)) = self
            .prepare(packet)
            .filter(|(layout, _)| layout.wire_bytes() <= self.wire_budget())
        else {
            return false;
        };
        self.header(packet)
            .write_sized(layout, extensions, packet.payload, false, out)
    }
}

/// Negotiated RFC 8285 wire policy for one RTP leg.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtpExtensionForm {
    OneByte,
    TwoByte,
    Mixed,
}

impl RtpExtensionForm {
    pub fn negotiated(
        mixed: bool,
        mid: &str,
        rid: Option<&str>,
        mut ids: impl Iterator<Item = u8>,
    ) -> Self {
        if mixed {
            Self::Mixed
        } else if mid.len() > 16 || rid.is_some_and(|rid| rid.len() > 16) || ids.any(|id| id > 14) {
            Self::TwoByte
        } else {
            Self::OneByte
        }
    }

    pub fn accepts(self, profile: Option<u16>) -> bool {
        match profile {
            None => true,
            Some(0xbede) => self != Self::TwoByte,
            Some(0x1000..=0x100f) => self != Self::OneByte,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtpHeader {
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload_type: u8,
    pub marker: bool,
}

impl From<&RtpPacket<'_>> for RtpHeader {
    fn from(packet: &RtpPacket<'_>) -> Self {
        Self {
            sequence: packet.sequence(),
            timestamp: packet.timestamp(),
            ssrc: packet.ssrc(),
            payload_type: packet.payload_type(),
            marker: packet.marker(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct PacketLayout {
    bytes: usize,
    extensions: Option<ExtensionLayout>,
}

#[derive(Clone, Copy)]
struct ExtensionLayout {
    one_byte: bool,
    words: u16,
}

/// Size of a primary with no CSRCs. Extension bytes include element headers
/// but exclude the block header and its alignment fill.
pub(crate) fn encoded_len(payload: usize, extension_bytes: usize) -> Option<usize> {
    let base = RTP_HEADER_BYTES.checked_add(payload)?;
    if extension_bytes == 0 {
        return Some(base);
    }
    base.checked_add(4)?
        .checked_add(extension_bytes.checked_next_multiple_of(4)?)
}

impl PacketLayout {
    pub const fn wire_bytes(self) -> usize {
        self.bytes
    }

    pub fn new(
        payload: usize,
        mut extensions: impl Iterator<Item = (u8, usize)> + Clone,
        form: RtpExtensionForm,
    ) -> Option<Self> {
        if extensions.clone().next().is_none() {
            return Some(Self {
                bytes: encoded_len(payload, 0)?,
                extensions: None,
            });
        }
        if extensions
            .clone()
            .any(|(id, len)| id == 0 || len > usize::from(u8::MAX))
        {
            return None;
        }
        let fits_one_byte = || {
            extensions
                .clone()
                .all(|(id, len)| (1..=14).contains(&id) && (1..=16).contains(&len))
        };
        let one_byte = match form {
            RtpExtensionForm::OneByte if fits_one_byte() => true,
            RtpExtensionForm::OneByte => return None,
            RtpExtensionForm::TwoByte => false,
            RtpExtensionForm::Mixed => fits_one_byte(),
        };
        let data = extensions.try_fold(0usize, |bytes, (_, len)| {
            bytes
                .checked_add(if one_byte { 1 } else { 2 })?
                .checked_add(len)
        })?;
        let words = u16::try_from(data.div_ceil(4)).ok()?;
        let bytes = encoded_len(payload, data)?;
        Some(Self {
            bytes,
            extensions: Some(ExtensionLayout { one_byte, words }),
        })
    }
}

impl RtpHeader {
    /// Serialize a projected RTP packet before transport protection. Extension
    /// IDs and extension form come from the destination binding. The caller
    /// owns the packet capacity and includes any padding bytes in `payload`.
    pub fn write_packet<'a>(
        &self,
        extension_form: RtpExtensionForm,
        extensions: impl Iterator<Item = (u8, &'a [u8])> + Clone,
        payload: &[u8],
        padding: bool,
        packet: &mut Vec<u8>,
    ) -> bool {
        let Some(layout) = PacketLayout::new(
            payload.len(),
            extensions.clone().map(|(id, value)| (id, value.len())),
            extension_form,
        ) else {
            return false;
        };
        self.write_sized(layout, extensions, payload, padding, packet)
    }

    fn write_sized<'a>(
        &self,
        layout: PacketLayout,
        extensions: impl Iterator<Item = (u8, &'a [u8])>,
        payload: &[u8],
        padding: bool,
        packet: &mut Vec<u8>,
    ) -> bool {
        if packet.capacity() < layout.bytes || !mux_payload_type(self.payload_type) {
            return false;
        }
        packet.clear();
        packet.push(
            0x80 | if layout.extensions.is_none() { 0 } else { 0x10 }
                | if padding { 0x20 } else { 0 },
        );
        packet.push(self.payload_type | if self.marker { 0x80 } else { 0 });
        packet.extend_from_slice(&self.sequence.to_be_bytes());
        packet.extend_from_slice(&self.timestamp.to_be_bytes());
        packet.extend_from_slice(&self.ssrc.to_be_bytes());
        if let Some(layout) = layout.extensions
            && !write_extensions(packet, extensions, layout)
        {
            return false;
        }
        packet.extend_from_slice(payload);
        debug_assert_eq!(packet.len(), layout.bytes);
        true
    }
}

fn write_extensions<'a>(
    packet: &mut Vec<u8>,
    extensions: impl Iterator<Item = (u8, &'a [u8])>,
    layout: ExtensionLayout,
) -> bool {
    packet.extend_from_slice(if layout.one_byte {
        &[0xbe, 0xde]
    } else {
        &[0x10, 0x00]
    });
    packet.extend_from_slice(&layout.words.to_be_bytes());
    let start = packet.len();
    for (id, value) in extensions {
        if layout.one_byte {
            packet
                .push((id << 4) | u8::try_from(value.len().saturating_sub(1)).unwrap_or_default());
        } else {
            let Ok(length) = u8::try_from(value.len()) else {
                return false;
            };
            packet.extend_from_slice(&[id, length]);
        }
        packet.extend_from_slice(value);
    }
    while !(packet.len().saturating_sub(start)).is_multiple_of(4) {
        packet.push(0);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{PacketLayout, RtpExtensionForm::*};

    #[test]
    fn primary_checks_both_mappings_and_the_entire_aligned_packet() {
        use super::{ChannelPacket, PrimaryError, PrimaryRtp};
        use crate::dd::{
            DependencyDescriptorWriter, MAX_DD_LEN,
            test_utils::{keyframe, structure_l3t1_with_resolutions},
        };
        let mut buffer = [0; MAX_DD_LEN];
        let len = DependencyDescriptorWriter::new()
            .write(&keyframe(&structure_l3t1_with_resolutions()), &mut buffer)
            .unwrap();
        assert!(len > 16);
        let bare = PrimaryRtp::new(11, 110, 1058).unwrap();
        let wire = bare.with_metadata(1, 2).unwrap();
        let header = ChannelPacket {
            sequence: u16::MAX,
            timestamp: 5,
            marker: true,
            descriptor: Some(&buffer[..len]),
            capture_time: Some(&[7; 16]),
            payload: &[],
        };
        let capacity = wire.wire_budget() - wire.layout(header).unwrap().wire_bytes();
        let data = vec![3; capacity + 1];
        let packet = ChannelPacket {
            payload: &data[..capacity],
            ..header
        };
        let mut bytes = Vec::with_capacity(wire.wire_budget() + 1);
        assert!(wire.write(packet, &mut bytes));
        assert_eq!(bytes.len(), wire.wire_budget());
        assert_eq!(wire.parse(&bytes), Ok(packet));
        assert_eq!(bare.parse(&bytes), Err(PrimaryError::Scope));
        assert!(!wire.write(
            ChannelPacket {
                payload: &data,
                ..packet
            },
            &mut bytes
        ));
        assert_eq!(wire.parse(&bytes), Ok(packet));
        bytes.push(0);
        assert_eq!(wire.parse(&bytes), Err(PrimaryError::Wire));
        bytes.pop();
        let act = 18 + len;
        for (index, value) in [(16, 3), (17, 255), (act, 1), (act + 1, 15), (12, 0xbe)] {
            let mut malformed = bytes.clone();
            malformed[index] = value;
            assert!(wire.parse(&malformed).is_err());
        }
    }

    #[test]
    fn layout_rejects_unrepresentable_extensions_and_sizes() {
        assert!(PacketLayout::new(0, [(1, 256)].into_iter(), Mixed).is_none());
        assert!(PacketLayout::new(0, [(0, 1)].into_iter(), TwoByte).is_none());
        assert!(PacketLayout::new(usize::MAX, std::iter::empty(), TwoByte).is_none());
        assert!(PacketLayout::new(0, [(1, 17)].into_iter(), OneByte).is_none());
        assert!(
            PacketLayout::new(0, [(15, 0)].into_iter(), Mixed).is_some_and(|zero| {
                zero.wire_bytes() == 20
                    && zero
                        .extensions
                        .is_some_and(|extensions| !extensions.one_byte)
            })
        );
    }
}
