use std::{fmt, ops::Range};

const MAX_RTP_CSRC: usize = 15;
const MAX_RTP_EXTENSION_BYTES: usize = 16 * 1024;
const MAX_RTCP_PACKET_BYTES: usize = 64 * 1024;
const MAX_RTCP_REPORT_BLOCKS: usize = 256;
const MAX_RTCP_COMPOUND_BYTES: usize = MAX_RTCP_PACKET_BYTES * MAX_RTCP_REPORT_BLOCKS;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PacketError {
    TooShort,
    InvalidVersion,
    InvalidPadding,
    InvalidExtension,
    InvalidLength,
    TooManyItems,
    InvalidValue,
}

/// With RTCP multiplexing, setting the marker must never produce an RTCP type.
pub const fn mux_payload_type(pt: u8) -> bool {
    matches!(pt, 0..=63 | 96..=127)
}

/// Split RFC 4588 media after resolving the repair binding. Padding has no original.
pub fn split_rtx(payload: &[u8]) -> Option<(u16, &[u8])> {
    let (sequence, media) = payload.split_first_chunk()?;
    (!media.is_empty()).then_some((u16::from_be_bytes(*sequence), media))
}

fn read_u8(bytes: &[u8], offset: usize) -> Result<u8, PacketError> {
    bytes.get(offset).copied().ok_or(PacketError::TooShort)
}
fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, PacketError> {
    let end = offset.checked_add(2).ok_or(PacketError::InvalidLength)?;
    bytes
        .get(offset..end)
        .and_then(|value| value.try_into().ok())
        .map(u16::from_be_bytes)
        .ok_or(PacketError::TooShort)
}
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, PacketError> {
    let end = offset.checked_add(4).ok_or(PacketError::InvalidLength)?;
    bytes
        .get(offset..end)
        .and_then(|value| value.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or(PacketError::TooShort)
}

impl fmt::Display for PacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooShort => "packet is too short",
            Self::InvalidVersion => "packet version is not two",
            Self::InvalidPadding => "invalid packet padding",
            Self::InvalidExtension => "invalid RTP extension",
            Self::InvalidLength => "invalid packet length",
            Self::TooManyItems => "packet contains too many items",
            Self::InvalidValue => "packet contains an invalid value",
        })
    }
}

impl std::error::Error for PacketError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    bytes: &'a [u8],
    header: RtpHeader<'a>,
    payload_end: usize,
}

/// Structural RTP header. SRTP must locate the payload before it can
/// authenticate extension contents or read the encrypted padding count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpHeader<'a> {
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload_type: u8,
    pub marker: bool,
    pub has_padding: bool,
    pub csrc: &'a [u8],
    pub extension_profile: Option<u16>,
    pub header_len: usize,
    extensions: Option<Range<usize>>,
}

impl<'a> RtpHeader<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, PacketError> {
        if bytes.len() < 12 {
            return Err(PacketError::TooShort);
        }
        debug_assert!(bytes.len() >= 12);
        let first = read_u8(bytes, 0)?;
        if first >> 6 != 2 {
            return Err(PacketError::InvalidVersion);
        }
        let second = read_u8(bytes, 1)?;
        let payload_type = second & 0x7f;
        if !mux_payload_type(payload_type) {
            return Err(PacketError::InvalidValue);
        }
        let has_padding = first & 0x20 != 0;
        let has_extension = first & 0x10 != 0;
        let csrc_count = usize::from(first & 0x0f);
        debug_assert!(csrc_count <= MAX_RTP_CSRC);
        let header_len = 12usize
            .checked_add(
                csrc_count
                    .checked_mul(4)
                    .ok_or(PacketError::InvalidLength)?,
            )
            .ok_or(PacketError::InvalidLength)?;
        if csrc_count > MAX_RTP_CSRC || header_len > bytes.len() {
            return Err(PacketError::InvalidLength);
        }
        let csrc = bytes
            .get(12..header_len)
            .ok_or(PacketError::InvalidLength)?;
        let (extensions, extension_profile, header_len) = if has_extension {
            let extension_header_end = header_len
                .checked_add(4)
                .ok_or(PacketError::InvalidExtension)?;
            if extension_header_end > bytes.len() {
                return Err(PacketError::InvalidExtension);
            }
            let profile = read_u16(bytes, header_len)?;
            let words = usize::from(read_u16(
                bytes,
                header_len
                    .checked_add(2)
                    .ok_or(PacketError::InvalidExtension)?,
            )?);
            let length = words.checked_mul(4).ok_or(PacketError::InvalidExtension)?;
            if length > MAX_RTP_EXTENSION_BYTES {
                return Err(PacketError::InvalidExtension);
            }
            let start = extension_header_end;
            let end = start
                .checked_add(length)
                .ok_or(PacketError::InvalidExtension)?;
            if end > bytes.len() {
                return Err(PacketError::InvalidExtension);
            }
            (Some(start..end), Some(profile), end)
        } else {
            (None, None, header_len)
        };
        Ok(Self {
            sequence: read_u16(bytes, 2)?,
            timestamp: read_u32(bytes, 4)?,
            ssrc: read_u32(bytes, 8)?,
            payload_type,
            marker: second & 0x80 != 0,
            has_padding,
            csrc,
            extension_profile,
            header_len,
            extensions,
        })
    }
}

impl<'a> RtpPacket<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, PacketError> {
        let header = RtpHeader::parse(bytes)?;
        if let (Some(range), Some(profile)) = (&header.extensions, header.extension_profile) {
            validate_extension_elements(
                bytes
                    .get(range.clone())
                    .ok_or(PacketError::InvalidExtension)?,
                profile,
            )?;
        }
        let header_len = header.header_len;
        let padding = if header.has_padding {
            let value = *bytes.last().ok_or(PacketError::InvalidPadding)?;
            if value == 0 || usize::from(value) > bytes.len().saturating_sub(header_len) {
                return Err(PacketError::InvalidPadding);
            }
            value
        } else {
            0
        };
        let payload_end = bytes
            .len()
            .checked_sub(usize::from(padding))
            .ok_or(PacketError::InvalidPadding)?;
        if payload_end < header_len {
            return Err(PacketError::InvalidLength);
        }
        debug_assert!(payload_end <= bytes.len());
        Ok(Self {
            bytes,
            header,
            payload_end,
        })
    }

    pub fn payload(&self) -> &'a [u8] {
        self.bytes.get(self.payload_range()).unwrap_or_default()
    }
    pub fn payload_range(&self) -> Range<usize> {
        self.header.header_len..self.payload_end
    }
    pub const fn sequence(&self) -> u16 {
        self.header.sequence
    }
    pub const fn timestamp(&self) -> u32 {
        self.header.timestamp
    }
    pub const fn ssrc(&self) -> u32 {
        self.header.ssrc
    }
    pub const fn payload_type(&self) -> u8 {
        self.header.payload_type
    }
    pub const fn marker(&self) -> bool {
        self.header.marker
    }

    /// First contributing source in the RTP header, if present.
    pub fn first_csrc(&self) -> Option<u32> {
        read_u32(self.header.csrc, 0).ok()
    }

    /// Read the RFC 4588 original sequence prefix after validating the repair binding.
    pub fn rtx_original_sequence(&self) -> Option<u16> {
        split_rtx(self.payload()).map(|(sequence, _)| sequence)
    }

    /// Encode RTX when the bound primary and repair streams share extension
    /// mappings. Senders with different repair mappings write their own header.
    pub fn serialize_rtx(
        &self,
        repair_ssrc: u32,
        repair_pt: u8,
        repair_sequence: u16,
        wire_budget: usize,
    ) -> Option<Vec<u8>> {
        self.rewrite_rtp(
            repair_ssrc,
            repair_pt,
            repair_sequence,
            &self.sequence().to_be_bytes(),
            self.payload(),
            wire_budget,
        )
    }

    /// Normalize to the primary RTP header after authenticating and resolving
    /// the exact repair SSRC/PT. Padding on the RTX image is not primary data.
    pub fn restore_rtx(&self, primary_ssrc: u32, primary_pt: u8) -> Option<Vec<u8>> {
        let (sequence, payload) = split_rtx(self.payload())?;
        self.rewrite_rtp(
            primary_ssrc,
            primary_pt,
            sequence,
            &[],
            payload,
            self.bytes.len(),
        )
    }

    fn rewrite_rtp(
        &self,
        ssrc: u32,
        payload_type: u8,
        sequence: u16,
        prefix: &[u8],
        payload: &[u8],
        wire_budget: usize,
    ) -> Option<Vec<u8>> {
        let header = self.bytes.get(..self.header.header_len)?;
        let [first, second, _, _, a, b, c, d, _, _, _, _, extra @ ..] = header else {
            return None;
        };
        let bytes = header
            .len()
            .checked_add(prefix.len())?
            .checked_add(payload.len())?;
        if bytes > wire_budget || !mux_payload_type(payload_type) {
            return None;
        }
        let mut out = Vec::with_capacity(bytes);
        out.extend([first & !0x20, (second & 0x80) | payload_type]);
        out.extend(sequence.to_be_bytes());
        out.extend([*a, *b, *c, *d]);
        out.extend(ssrc.to_be_bytes());
        out.extend_from_slice(extra);
        out.extend_from_slice(prefix);
        out.extend_from_slice(payload);
        Some(out)
    }

    /// Includes the two-byte extension profile's appbits, when present.
    pub const fn extension_profile(&self) -> Option<u16> {
        self.header.extension_profile
    }

    /// RTP padding was already validated and is excluded from `payload()`.
    pub fn padding_len(&self) -> usize {
        self.bytes.len().saturating_sub(self.payload_end)
    }

    pub fn extensions(&self) -> Result<ExtensionIter<'a>, PacketError> {
        let Some(range) = &self.header.extensions else {
            return Ok(ExtensionIter {
                bytes: &[],
                format: None,
                base: 0,
            });
        };
        debug_assert!(range.end <= self.bytes.len());
        Ok(ExtensionIter {
            bytes: self
                .bytes
                .get(range.clone())
                .ok_or(PacketError::InvalidExtension)?,
            format: self
                .header
                .extension_profile
                .and_then(ExtensionFormat::from_profile),
            base: range.start,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpExtension<'a> {
    id: u8,
    value: &'a [u8],
    range: Range<usize>,
}
impl<'a> RtpExtension<'a> {
    pub const fn id(&self) -> u8 {
        self.id
    }
    pub const fn value(&self) -> &'a [u8] {
        self.value
    }

    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }
}

#[derive(Clone, Copy)]
pub(super) enum ExtensionFormat {
    OneByte,
    TwoByte,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ExtensionStep {
    Stop,
    Pad,
    Element { id: u8, value: Range<usize> },
}

impl ExtensionStep {
    pub(super) fn consumed(&self) -> usize {
        match self {
            Self::Stop => 0,
            Self::Pad => 1,
            Self::Element { value, .. } => value.end,
        }
    }
}

impl ExtensionFormat {
    pub(super) fn from_profile(profile: u16) -> Option<Self> {
        match profile {
            0xBEDE => Some(Self::OneByte),
            0x1000..=0x100f => Some(Self::TwoByte),
            _ => None,
        }
    }

    #[allow(
        clippy::arithmetic_side_effects,
        reason = "one-byte lengths are at most 16; two-byte lengths plus their header are at most 257"
    )]
    pub(super) fn step(
        self,
        tag: u8,
        second: Option<u8>,
        remaining: usize,
    ) -> Result<ExtensionStep, PacketError> {
        if remaining == 0 || matches!(self, Self::OneByte) && tag >> 4 == 15 {
            return Ok(ExtensionStep::Stop);
        }
        if tag == 0 {
            return Ok(ExtensionStep::Pad);
        }
        let (id, header, length) = match self {
            Self::OneByte => (tag >> 4, 1, usize::from(tag & 0x0f) + 1),
            Self::TwoByte => (
                tag,
                2,
                usize::from(second.ok_or(PacketError::InvalidExtension)?),
            ),
        };
        let end = header + length;
        if end > remaining {
            return Err(PacketError::InvalidExtension);
        }
        Ok(ExtensionStep::Element {
            id,
            value: header..end,
        })
    }

    fn read(self, tail: &[u8]) -> Result<ExtensionStep, PacketError> {
        self.step(
            tail.first().copied().unwrap_or_default(),
            tail.get(1).copied(),
            tail.len(),
        )
    }
}

#[derive(Clone)]
pub struct ExtensionIter<'a> {
    bytes: &'a [u8],
    format: Option<ExtensionFormat>,
    base: usize,
}
impl<'a> Iterator for ExtensionIter<'a> {
    type Item = RtpExtension<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let format = self.format?;
        loop {
            let Ok(step) = format.read(self.bytes) else {
                self.format = None;
                return None;
            };
            let used = step.consumed();
            if used == 0 {
                self.format = None;
                return None;
            }
            let tail = self.bytes;
            let base = self.base;
            self.bytes = tail.get(used..)?;
            self.base = base.checked_add(used)?;
            if let ExtensionStep::Element { id, value } = step {
                return Some(RtpExtension {
                    id,
                    value: tail.get(value.clone())?,
                    range: base.checked_add(value.start)?..self.base,
                });
            }
        }
    }
}

fn validate_extension_elements(mut bytes: &[u8], profile: u16) -> Result<(), PacketError> {
    let Some(format) = ExtensionFormat::from_profile(profile) else {
        return Ok(());
    };
    loop {
        let used = format.read(bytes)?.consumed();
        if used == 0 {
            return Ok(());
        }
        bytes = bytes.get(used..).ok_or(PacketError::InvalidExtension)?;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtcpPacket<'a> {
    bytes: &'a [u8],
    packet_type: u8,
    count: u8,
    padding: u8,
}

impl<'a> RtcpPacket<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, PacketError> {
        if bytes.len() < 4 {
            return Err(PacketError::TooShort);
        }
        if read_u8(bytes, 0)? >> 6 != 2 {
            return Err(PacketError::InvalidVersion);
        }
        let packet_type = read_u8(bytes, 1)?;
        if !(192..=223).contains(&packet_type) {
            return Err(PacketError::InvalidValue);
        }
        let first = read_u8(bytes, 0)?;
        let has_padding = first & 0x20 != 0;
        let length_words = usize::from(read_u16(bytes, 2)?);
        let length = length_words
            .checked_add(1)
            .and_then(|v| v.checked_mul(4))
            .ok_or(PacketError::InvalidLength)?;
        if length != bytes.len() || length > MAX_RTCP_PACKET_BYTES {
            return Err(PacketError::InvalidLength);
        }
        let padding = if has_padding {
            let value = *bytes.last().ok_or(PacketError::InvalidPadding)?;
            let body_length = length.checked_sub(4).ok_or(PacketError::InvalidPadding)?;
            if value == 0 || usize::from(value) > body_length {
                return Err(PacketError::InvalidPadding);
            }
            value
        } else {
            0
        };
        Ok(Self {
            bytes,
            packet_type,
            count: first & 0x1f,
            padding,
        })
    }
    pub fn body(&self) -> &'a [u8] {
        let end = self.bytes.len().saturating_sub(usize::from(self.padding));
        self.bytes.get(4..end).unwrap_or_default()
    }
    pub const fn packet_type(&self) -> u8 {
        self.packet_type
    }
    pub const fn count(&self) -> u8 {
        self.count
    }
    pub const fn padding(&self) -> u8 {
        self.padding
    }

    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn nack(&self) -> Result<Option<GenericNack<'a>>, PacketError> {
        if self.packet_type != 205 || self.count != 1 {
            return Ok(None);
        }
        let [a, b, c, d, e, f, g, h, entries @ ..] = self.body() else {
            return Err(PacketError::TooShort);
        };
        if entries.is_empty() || !entries.len().is_multiple_of(4) {
            return Err(PacketError::InvalidLength);
        }
        Ok(Some(GenericNack {
            sender_ssrc: u32::from_be_bytes([*a, *b, *c, *d]),
            media_ssrc: u32::from_be_bytes([*e, *f, *g, *h]),
            entries,
        }))
    }
}

/// Generic RTP feedback (RFC 4585), scoped by the media SSRC of this hop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenericNack<'a> {
    sender_ssrc: u32,
    media_ssrc: u32,
    entries: &'a [u8],
}

impl<'a> GenericNack<'a> {
    pub const fn sender_ssrc(&self) -> u32 {
        self.sender_ssrc
    }

    pub const fn media_ssrc(&self) -> u32 {
        self.media_ssrc
    }

    pub fn pairs(&self) -> impl Iterator<Item = (u16, u16)> + 'a {
        self.entries
            .as_chunks::<4>()
            .0
            .iter()
            .map(|[a, b, c, d]| (u16::from_be_bytes([*a, *b]), u16::from_be_bytes([*c, *d])))
    }

    pub fn sequences(&self) -> impl Iterator<Item = u16> + 'a {
        self.pairs().flat_map(Self::pair_sequences)
    }

    pub fn pair_sequences((id, lost): (u16, u16)) -> impl Iterator<Item = u16> {
        std::iter::once(id).chain(
            (0..16_u16)
                .filter(move |&bit| lost & (1 << bit) != 0)
                .map(move |bit| id.wrapping_add(bit.saturating_add(1))),
        )
    }

    pub fn encode(sender_ssrc: u32, media_ssrc: u32, id: u16, lost: u16) -> [u8; 16] {
        let [a, b, c, d] = sender_ssrc.to_be_bytes();
        let [e, f, g, h] = media_ssrc.to_be_bytes();
        let [i, j] = id.to_be_bytes();
        let [k, l] = lost.to_be_bytes();
        [0x81, 205, 0, 3, a, b, c, d, e, f, g, h, i, j, k, l]
    }
}

pub struct RtcpCompound<'a> {
    bytes: &'a [u8],
    offset: usize,
    reports: usize,
}
impl<'a> RtcpCompound<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, PacketError> {
        if bytes.is_empty() {
            return Err(PacketError::TooShort);
        }
        if bytes.len() > MAX_RTCP_COMPOUND_BYTES {
            return Err(PacketError::TooManyItems);
        }
        Ok(Self {
            bytes,
            offset: 0,
            reports: 0,
        })
    }
}
impl<'a> Iterator for RtcpCompound<'a> {
    type Item = Result<RtcpPacket<'a>, PacketError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.offset == self.bytes.len() {
            return None;
        }
        if self.reports == MAX_RTCP_REPORT_BLOCKS {
            self.offset = self.bytes.len();
            return Some(Err(PacketError::TooManyItems));
        }
        let _end = match self.offset.checked_add(4) {
            Some(value) if value <= self.bytes.len() => value,
            _ => {
                self.offset = self.bytes.len();
                return Some(Err(PacketError::TooShort));
            }
        };
        let words = match read_u16(self.bytes, self.offset.saturating_add(2)) {
            Ok(value) => usize::from(value),
            Err(error) => {
                self.offset = self.bytes.len();
                return Some(Err(error));
            }
        };
        let Some(length) = words.checked_add(1).and_then(|v| v.checked_mul(4)) else {
            self.offset = self.bytes.len();
            return Some(Err(PacketError::InvalidLength));
        };
        let packet_end = match self.offset.checked_add(length) {
            Some(value) if value <= self.bytes.len() => value,
            _ => {
                self.offset = self.bytes.len();
                return Some(Err(PacketError::InvalidLength));
            }
        };
        let result = RtcpPacket::parse(self.bytes.get(self.offset..packet_end).unwrap_or_default())
            .and_then(|packet| {
                if packet.padding() != 0 && packet_end != self.bytes.len() {
                    Err(PacketError::InvalidPadding)
                } else {
                    Ok(packet)
                }
            });
        self.offset = packet_end;
        self.reports = self.reports.saturating_add(1);
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(flags: u8, extension: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x80 | flags, 96, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
        bytes.extend_from_slice(extension);
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn multiplexed_packet_types_are_disjoint_with_and_without_marker() {
        let mut wire = rtp(0, &[], &[]);
        wire[3] = 2;
        for second in 0..=u8::MAX {
            wire[1] = second;
            assert_eq!(
                RtpPacket::parse(&wire).is_ok(),
                !(64..=95).contains(&(second & 0x7f))
            );
            assert_eq!(
                RtcpPacket::parse(&wire).is_ok(),
                (192..=223).contains(&second)
            );
        }
    }

    #[test]
    fn parses_rtp_structure_and_one_byte_extensions() {
        let packet = rtp(0x10, &[0xbe, 0xde, 0, 1, 0x10, 0xaa, 0, 0], &[1, 2]);
        let parsed = RtpPacket::parse(&packet).unwrap();
        assert_eq!(parsed.payload(), &[1, 2]);
        let extensions: Vec<_> = parsed.extensions().unwrap().collect();
        assert_eq!(extensions[0].id(), 1);
        assert_eq!(extensions[0].value(), &[0xaa]);
    }

    #[test]
    fn extension_terminator_keeps_previous_and_two_byte_255_is_valid() {
        let packet = rtp(0x10, &[0xbe, 0xde, 0, 1, 0x10, 0xaa, 0xf0, 0xff], &[]);
        let parsed = RtpPacket::parse(&packet).unwrap();
        let extensions: Vec<_> = parsed.extensions().unwrap().collect();
        assert_eq!(extensions.len(), 1);
        assert_eq!(extensions[0].value(), &[0xaa]);

        let packet = rtp(0x10, &[0x10, 0x00, 0, 1, 0xff, 1, 0xab, 0], &[]);
        let parsed = RtpPacket::parse(&packet).unwrap();
        let extensions: Vec<_> = parsed.extensions().unwrap().collect();
        assert_eq!(extensions.len(), 1);
        assert_eq!(extensions[0].id(), 255);
        assert_eq!(extensions[0].value(), &[0xab]);

        let packet = rtp(
            0x31,
            &[
                0, 0x11, 0x22, 0x33, 0x10, 0x0a, 0, 2, 3, 1, 0xab, 0, 0xff, 0, 0, 0,
            ],
            &[0x66, 0, 2],
        );
        let parsed = RtpPacket::parse(&packet).unwrap();
        assert_eq!(parsed.first_csrc(), Some(0x112233));
        assert_eq!(parsed.extension_profile(), Some(0x100a));
        assert_eq!(parsed.payload(), &[0x66]);
        let mut iter = parsed.extensions().unwrap();
        let first = iter.next().unwrap();
        assert_eq!(
            (first.id(), first.range(), first.value()),
            (3, 22..23, &[0xab][..]),
        );
        let second = iter.next().unwrap();
        assert_eq!(
            (second.id(), second.range(), second.value()),
            (255, 26..26, &[][..]),
        );
        assert!(iter.next().is_none());
        assert!(iter.next().is_none());
    }

    #[test]
    fn validates_padding_and_csrc_boundaries() {
        let mut packet = rtp(0x20, &[], &[1, 2, 2]);
        assert_eq!(RtpPacket::parse(&packet).unwrap().payload(), &[1]);
        *packet.last_mut().unwrap() = 0;
        assert_eq!(RtpPacket::parse(&packet), Err(PacketError::InvalidPadding));
        let mut invalid = rtp(0x0f, &[], &[]);
        invalid.truncate(20);
        assert_eq!(RtpPacket::parse(&invalid), Err(PacketError::InvalidLength));
    }

    #[test]
    fn csrc_offsets_and_all_truncations_are_bounded() {
        let mut packet = vec![0x82, 96, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
        packet.extend_from_slice(&[0x11, 0x22, 0x33, 0x44, 0xaa, 0xbb, 0xcc, 0xdd, 9]);
        let parsed = RtpPacket::parse(&packet).unwrap();
        assert_eq!(parsed.payload(), &[9]);
        assert!(parsed.payload_range().end <= packet.len());
        assert_eq!(parsed.extensions().unwrap().count(), 0);
        for length in 0..packet.len() {
            let _ = RtpPacket::parse(&packet[..length]);
        }
        for count in 0..=15u8 {
            let mut candidate = vec![0x80 | count, 96, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
            candidate.extend([0; 4].repeat(usize::from(count)));
            assert!(RtpPacket::parse(&candidate).is_ok());
        }
    }

    #[test]
    fn rtx_rewrites_identity_and_keeps_marker_time_and_extensions() {
        let primary_wire = [
            0xb0, 0xe0, 0xff, 0xff, 0, 0, 0, 7, 0, 0, 0, 9, 0xbe, 0xde, 0, 1, 0x10, 8, 0, 0, 1, 2,
            3, 0, 0, 3,
        ];
        let primary = RtpPacket::parse(&primary_wire).unwrap();
        let repair = primary.serialize_rtx(10, 97, 0, 25).unwrap();
        assert!(primary.serialize_rtx(10, 97, 0, 24).is_none());
        let repair = RtpPacket::parse(&repair).unwrap();
        assert_eq!(
            (repair.ssrc(), repair.payload_type(), repair.sequence()),
            (10, 97, 0)
        );
        assert_eq!(repair.rtx_original_sequence(), Some(u16::MAX));
        let restored = repair.restore_rtx(9, 96).unwrap();
        let restored = RtpPacket::parse(&restored).unwrap();
        assert_eq!(
            (
                restored.ssrc(),
                restored.payload_type(),
                restored.sequence()
            ),
            (9, 96, u16::MAX)
        );
        assert_eq!(restored.payload(), primary.payload());
        assert_eq!(restored.marker(), primary.marker());
        assert_eq!(restored.timestamp(), primary.timestamp());
        assert_eq!(restored.extensions().unwrap().next().unwrap().value(), &[8]);
        assert_eq!(restored.padding_len(), 0);
    }

    #[test]
    fn generic_nack_keeps_hop_scope_and_expands_a_wrapped_mask() {
        let wire = GenericNack::encode(9, 7, u16::MAX, 0b101);
        let packet = RtcpPacket::parse(&wire).unwrap();
        let nack = packet.nack().unwrap().unwrap();
        assert_eq!((nack.sender_ssrc(), nack.media_ssrc()), (9, 7));
        assert_eq!(nack.sequences().collect::<Vec<_>>(), [u16::MAX, 0, 2]);
    }

    #[test]
    fn compound_rtcp_is_bounded() {
        let bytes = [
            0x80, 201, 0, 1, 0, 0, 0, 1, 0x81, 202, 0, 2, 0, 0, 0, 1, 1, 1, b'a', 0,
        ];
        assert_eq!(RtpPacket::parse(&bytes), Err(PacketError::InvalidValue));
        assert_eq!(
            RtcpCompound::parse(&bytes)
                .unwrap()
                .map(Result::unwrap)
                .count(),
            2
        );
        let malformed = [0x80, 200, 0, 3, 0, 0, 0, 0];
        assert!(matches!(
            RtcpCompound::parse(&malformed).unwrap().next(),
            Some(Err(PacketError::InvalidLength))
        ));
        let member = [0x80, 204, 0, 1, 0, 0, 0, 0];
        for (reports, overflow) in [(256, false), (257, true)] {
            let many = member.repeat(reports);
            let mut compound = RtcpCompound::parse(&many).unwrap();
            for _ in 0..256 {
                assert!(compound.next().unwrap().is_ok());
            }
            if overflow {
                assert_eq!(compound.next(), Some(Err(PacketError::TooManyItems)));
            }
            assert_eq!(compound.next(), None);
        }
        let padded_first = [
            0xa0, 204, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0x80, 204, 0, 1, 0, 0, 0, 0,
        ];
        assert_eq!(
            RtcpCompound::parse(&padded_first).unwrap().next(),
            Some(Err(PacketError::InvalidPadding))
        );
    }

    #[test]
    fn arbitrary_bytes_do_not_panic() {
        bolero::check!()
            .with_iterations(256)
            .with_max_len(256)
            .for_each(|bytes| {
                if let Ok(packet) = RtpPacket::parse(bytes) {
                    let _ = packet.extensions().unwrap().collect::<Vec<_>>();
                }
                if let Ok(compound) = RtcpCompound::parse(bytes) {
                    for packet in compound.flatten() {
                        let _ = packet.body();
                    }
                }
            });
    }
}
