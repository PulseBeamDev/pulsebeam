//! Bounded RTP serialization using destination wire parameters.

pub const RTP_HEADER_BYTES: usize = 12;

/// Negotiated RFC 8285 wire policy for one RTP leg.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtpExtensionForm {
    OneByte,
    TwoByte,
    Mixed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtpHeader {
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload_type: u8,
    pub marker: bool,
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

impl PacketLayout {
    pub const fn wire_bytes(self) -> usize {
        self.bytes
    }

    pub fn new(
        payload: usize,
        mut extensions: impl Iterator<Item = (u8, usize)> + Clone,
        form: RtpExtensionForm,
    ) -> Option<Self> {
        let base = RTP_HEADER_BYTES.checked_add(payload)?;
        if extensions.clone().next().is_none() {
            return Some(Self {
                bytes: base,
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
        let words = u16::try_from(data.checked_add(3)?.checked_div(4)?).ok()?;
        let bytes = base
            .checked_add(4)?
            .checked_add(usize::from(words).checked_mul(4)?)?;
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
        if packet.capacity() < layout.bytes || self.payload_type > 127 {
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
