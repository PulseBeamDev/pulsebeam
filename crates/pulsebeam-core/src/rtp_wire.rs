//! Bounded RTP serialization using destination wire parameters.

use crate::packet::{RtpPacket, mux_payload_type};

pub mod resource;

pub const RTP_HEADER_BYTES: usize = 12;
pub const ABS_CAPTURE_TIME_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";

pub fn valid_absolute_capture_time(value: &[u8]) -> bool {
    matches!(value.len(), 8 | 16)
}

/// Primary RTP for an installed profile without extensions or mixer sources.
/// The carrier supplies the plaintext datagram budget and owns authentication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BareRtp {
    ssrc: u32,
    payload_type: u8,
    wire_bytes: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BareRtpError {
    Wire,
    Scope,
}

impl BareRtp {
    pub fn new(ssrc: u32, payload_type: u8, wire_bytes: u16) -> Option<Self> {
        (ssrc != 0 && mux_payload_type(payload_type) && usize::from(wire_bytes) >= RTP_HEADER_BYTES)
            .then_some(Self {
                ssrc,
                payload_type,
                wire_bytes,
            })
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

    pub fn parse(self, bytes: &[u8]) -> Result<RtpPacket<'_>, BareRtpError> {
        if bytes.len() > self.wire_budget() {
            return Err(BareRtpError::Wire);
        }
        let packet = RtpPacket::parse(bytes).map_err(|_| BareRtpError::Wire)?;
        if !self.matches_primary(packet.ssrc(), packet.payload_type())
            || packet.extension_profile().is_some()
            || packet.first_csrc().is_some()
        {
            return Err(BareRtpError::Scope);
        }
        Ok(packet)
    }

    pub fn write(
        self,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
        packet: &mut Vec<u8>,
    ) -> bool {
        payload.len() <= self.payload_budget()
            && RtpHeader {
                sequence,
                timestamp,
                ssrc: self.ssrc,
                payload_type: self.payload_type,
                marker,
            }
            .write_packet(
                RtpExtensionForm::OneByte,
                std::iter::empty(),
                payload,
                false,
                packet,
            )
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
