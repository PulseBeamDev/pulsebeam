//! Typed views and serialization for RTP control packets.
use crate::packet::{PacketError, RtcpPacket, read_u8, read_u16, read_u32};

const MAX_RFC8888_REPORTS: usize = 16_384;

pub fn append_cname(packet: &mut Vec<u8>, ssrc: u32, cname: &[u8]) -> Option<()> {
    let length = u8::try_from(cname.len())
        .ok()
        .filter(|length| *length != 0)?;
    let words = cname.len().checked_add(14)?.checked_div(4)?;
    let size = words.checked_mul(4)?;
    let end = packet.len().checked_add(size)?;
    let words = u16::try_from(words.checked_sub(1)?).ok()?;
    packet.try_reserve(size).ok()?;
    packet.extend_from_slice(&[0x81, 202]);
    packet.extend_from_slice(&words.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(&[1, length]);
    packet.extend_from_slice(cname);
    packet.resize(end, 0);
    Some(())
}

pub fn compound(mut packet: Vec<u8>, sender_ssrc: u32, cname: &[u8]) -> Option<Vec<u8>> {
    if packet.get(4..8)? != sender_ssrc.to_be_bytes() {
        return None;
    }
    if matches!(packet.get(1), Some(200 | 201)) {
        append_cname(&mut packet, sender_ssrc, cname)?;
        return Some(packet);
    }
    let mut report = vec![0x80, 201, 0, 1];
    report.extend_from_slice(&sender_ssrc.to_be_bytes());
    append_cname(&mut report, sender_ssrc, cname)?;
    report.try_reserve(packet.len()).ok()?;
    report.extend_from_slice(&packet);
    Some(report)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rfc8888Report {
    pub ssrc: u32,
    pub begin_sequence: u16,
    pub report_count: u16,
    pub statuses: Box<[Rfc8888Status]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rfc8888Status {
    NotReceived,
    Received {
        ecn: u8,
        arrival_offset: ArrivalOffset,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArrivalOffset {
    Ticks(u16),
    OverRange,
    Unavailable,
}

const REPORT_BLOCK_BYTES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub jitter: u32,
    pub cumulative_lost: i32,
    pub highest_sequence: u32,
    pub last_sender_report: u32,
    pub delay_since_last_sender_report: u32,
}

impl ReportBlock {
    pub fn parse(bytes: &[u8]) -> Result<Self, PacketError> {
        if bytes.len() != REPORT_BLOCK_BYTES {
            return Err(PacketError::InvalidLength);
        }
        let lost = (u32::from(read_u8(bytes, 5)?) << 16)
            | (u32::from(read_u8(bytes, 6)?) << 8)
            | u32::from(read_u8(bytes, 7)?);
        let cumulative_lost = if lost & 0x80_0000 != 0 {
            i32::from_be_bytes((lost | 0xff00_0000).to_be_bytes())
        } else {
            i32::from_be_bytes(lost.to_be_bytes())
        };
        Ok(Self {
            ssrc: read_u32(bytes, 0)?,
            fraction_lost: read_u8(bytes, 4)?,
            jitter: read_u32(bytes, 12)?,
            cumulative_lost,
            highest_sequence: read_u32(bytes, 8)?,
            last_sender_report: read_u32(bytes, 16)?,
            delay_since_last_sender_report: read_u32(bytes, 20)?,
        })
    }

    fn parse_optional(bytes: &[u8]) -> Option<Self> {
        Self::parse(bytes).ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SenderReport<'a> {
    sender_ssrc: u32,
    ntp_seconds: u32,
    ntp_fraction: u32,
    rtp_timestamp: u32,
    reports: &'a [u8],
}

impl<'a> SenderReport<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let reports_len = usize::from(packet.count())
            .checked_mul(REPORT_BLOCK_BYTES)
            .ok_or(PacketError::InvalidLength)?;
        let body = packet.body();
        let expected = 24usize
            .checked_add(reports_len)
            .ok_or(PacketError::InvalidLength)?;
        if body.len() != expected {
            return Err(PacketError::InvalidLength);
        }
        let reports = body.get(24..).ok_or(PacketError::InvalidLength)?;
        for block in reports.as_chunks::<REPORT_BLOCK_BYTES>().0 {
            ReportBlock::parse(block)?;
        }
        Ok(Self {
            sender_ssrc: read_u32(body, 0)?,
            ntp_seconds: read_u32(body, 4)?,
            ntp_fraction: read_u32(body, 8)?,
            rtp_timestamp: read_u32(body, 12)?,
            reports,
        })
    }
    pub fn sender_ssrc(&self) -> u32 {
        self.sender_ssrc
    }
    pub fn ntp_seconds(&self) -> u32 {
        self.ntp_seconds
    }
    pub fn ntp_fraction(&self) -> u32 {
        self.ntp_fraction
    }
    pub fn rtp_timestamp(&self) -> u32 {
        self.rtp_timestamp
    }
    pub fn reports(&self) -> impl Iterator<Item = ReportBlock> {
        self.reports
            .as_chunks::<REPORT_BLOCK_BYTES>()
            .0
            .iter()
            .filter_map(|bytes| ReportBlock::parse_optional(bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiverReport<'a> {
    reports: &'a [u8],
}

impl<'a> ReceiverReport<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let reports_len = usize::from(packet.count())
            .checked_mul(REPORT_BLOCK_BYTES)
            .ok_or(PacketError::InvalidLength)?;
        let body = packet.body();
        let expected = 4usize
            .checked_add(reports_len)
            .ok_or(PacketError::InvalidLength)?;
        if body.len() != expected {
            return Err(PacketError::InvalidLength);
        }
        let reports = body.get(4..).ok_or(PacketError::InvalidLength)?;
        for block in reports.as_chunks::<REPORT_BLOCK_BYTES>().0 {
            ReportBlock::parse(block)?;
        }
        Ok(Self { reports })
    }
    pub fn reports(&self) -> impl Iterator<Item = ReportBlock> {
        self.reports
            .as_chunks::<REPORT_BLOCK_BYTES>()
            .0
            .iter()
            .filter_map(|bytes| ReportBlock::parse_optional(bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Feedback<'a> {
    sender_ssrc: u32,
    media_ssrc: u32,
    fci: &'a [u8],
}

impl<'a> Feedback<'a> {
    fn parse(packet: RtcpPacket<'a>, min_body: usize) -> Result<Self, PacketError> {
        let body = packet.body();
        if body.len() < min_body || body.len() < 8 {
            return Err(PacketError::InvalidLength);
        }
        Ok(Self {
            sender_ssrc: read_u32(body, 0)?,
            media_ssrc: read_u32(body, 4)?,
            fci: body.get(8..).ok_or(PacketError::InvalidLength)?,
        })
    }
    pub fn sender_ssrc(&self) -> u32 {
        self.sender_ssrc
    }
    pub fn media_ssrc(&self) -> u32 {
        self.media_ssrc
    }
    pub fn fci(&self) -> &'a [u8] {
        self.fci
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pli<'a> {
    feedback: Feedback<'a>,
}
impl<'a> Pli<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let feedback = Feedback::parse(packet, 8)?;
        if !feedback.fci().is_empty() {
            return Err(PacketError::InvalidLength);
        }
        Ok(Self { feedback })
    }
    pub fn media_ssrc(&self) -> u32 {
        self.feedback.media_ssrc()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fir<'a> {
    feedback: Feedback<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirEntry {
    ssrc: u32,
    sequence_number: u8,
}

impl FirEntry {
    pub const fn ssrc(self) -> u32 {
        self.ssrc
    }
    pub const fn sequence_number(self) -> u8 {
        self.sequence_number
    }
}
impl<'a> Fir<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let feedback = Feedback::parse(packet, 8)?;
        if feedback.media_ssrc() != 0
            || feedback.fci().is_empty()
            || !feedback.fci().len().is_multiple_of(8)
        {
            return Err(PacketError::InvalidLength);
        }
        if feedback.fci().as_chunks::<8>().0.iter().any(|bytes| {
            bytes.get(5).copied().unwrap_or_default() != 0
                || bytes.get(6).copied().unwrap_or_default() != 0
                || bytes.get(7).copied().unwrap_or_default() != 0
        }) {
            return Err(PacketError::InvalidValue);
        }
        Ok(Self { feedback })
    }
    pub fn sender_ssrc(&self) -> u32 {
        self.feedback.sender_ssrc()
    }
    pub fn entries(&self) -> impl Iterator<Item = FirEntry> + 'a {
        self.feedback
            .fci()
            .as_chunks::<8>()
            .0
            .iter()
            .filter_map(|bytes| {
                Some(FirEntry {
                    ssrc: read_u32(bytes, 0).ok()?,
                    sequence_number: *bytes.get(4)?,
                })
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TwccReferenceTime(u32);

impl TwccReferenceTime {
    pub const fn ticks(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TwccRecvDelta(i16);

impl TwccRecvDelta {
    pub const fn ticks(self) -> i16 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TwccPacketStatus {
    NotReceived { sequence: u16 },
    Received { sequence: u16, delta: TwccRecvDelta },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Twcc<'a> {
    feedback: Feedback<'a>,
    base_sequence: u16,
    packet_count: u16,
    reference_time: TwccReferenceTime,
    feedback_count: u8,
    delta_start: usize,
}
impl<'a> Twcc<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let feedback = Feedback::parse(packet, 16)?;
        let fci = feedback.fci();
        let base_sequence = read_u16(fci, 0)?;
        let packet_count = read_u16(fci, 2)?;
        let reference_time = TwccReferenceTime(
            (u32::from(read_u8(fci, 4)?) << 16)
                | (u32::from(read_u8(fci, 5)?) << 8)
                | u32::from(read_u8(fci, 6)?),
        );
        let feedback_count = read_u8(fci, 7)?;
        let (delta_start, _) = validate_twcc_chunks(fci, packet_count)?;
        Ok(Self {
            feedback,
            base_sequence,
            packet_count,
            reference_time,
            feedback_count,
            delta_start,
        })
    }
    pub fn sender_ssrc(&self) -> u32 {
        self.feedback.sender_ssrc()
    }
    pub fn media_ssrc(&self) -> u32 {
        self.feedback.media_ssrc()
    }
    pub fn base_sequence(&self) -> u16 {
        self.base_sequence
    }
    pub const fn reference_time(&self) -> TwccReferenceTime {
        self.reference_time
    }
    pub const fn feedback_count(&self) -> u8 {
        self.feedback_count
    }
    pub fn statuses(&self) -> TwccStatuses<'a> {
        TwccStatuses {
            fci: self.feedback.fci(),
            base_sequence: self.base_sequence,
            packet_count: self.packet_count,
            chunk_offset: 8,
            status_index: 0,
            delta_offset: self.delta_start,
            current_chunk: 0,
            chunk_remaining: 0,
            current_slot: 0,
        }
    }
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::match_same_arms,
    reason = "TWCC wire limits and status counters are validated before arithmetic"
)]
fn validate_twcc_chunks(fci: &[u8], packet_count: u16) -> Result<(usize, u16), PacketError> {
    let mut offset = 8usize;
    let mut statuses = 0u16;
    while statuses < packet_count {
        let chunk = read_u16(fci, offset)?;
        offset = offset.checked_add(2).ok_or(PacketError::InvalidLength)?;
        let available = if chunk & 0x8000 == 0 {
            chunk & 0x1fff
        } else if chunk & 0x4000 == 0 {
            14
        } else {
            7
        };
        let count = available.min(packet_count - statuses);
        if available == 0 {
            return Err(PacketError::InvalidValue);
        }
        statuses = statuses
            .checked_add(count)
            .ok_or(PacketError::InvalidLength)?;
    }
    let delta_start = offset;
    let mut chunk_offset = 8usize;
    let mut delta_offset = delta_start;
    let mut checked = 0u16;
    while checked < packet_count {
        let chunk = read_u16(fci, chunk_offset)?;
        chunk_offset = chunk_offset
            .checked_add(2)
            .ok_or(PacketError::InvalidLength)?;
        let capacity = if chunk & 0x8000 == 0 {
            chunk & 0x1fff
        } else if chunk & 0x4000 == 0 {
            14
        } else {
            7
        };
        let count = capacity.min(packet_count - checked);
        if capacity == 0 {
            return Err(PacketError::InvalidValue);
        }
        for slot in 0..count {
            match twcc_chunk_symbol(chunk, slot) {
                0 => {}
                1 => {
                    delta_offset = delta_offset
                        .checked_add(1)
                        .ok_or(PacketError::InvalidLength)?;
                }
                2 => {
                    delta_offset = delta_offset
                        .checked_add(2)
                        .ok_or(PacketError::InvalidLength)?;
                }
                3 => return Err(PacketError::InvalidValue),
                _ => return Err(PacketError::InvalidValue),
            }
            if delta_offset > fci.len() {
                return Err(PacketError::InvalidLength);
            }
        }
        checked = checked
            .checked_add(count)
            .ok_or(PacketError::InvalidLength)?;
    }
    let trailing = fci.get(delta_offset..).ok_or(PacketError::InvalidLength)?;
    if !trailing.is_empty() {
        return Err(PacketError::InvalidValue);
    }
    Ok((delta_start, packet_count))
}

#[allow(
    clippy::arithmetic_side_effects,
    reason = "slot is bounded to the vector chunk width by the caller"
)]
fn twcc_chunk_symbol(chunk: u16, slot: u16) -> u8 {
    if chunk & 0x8000 == 0 {
        ((chunk >> 13) & 3) as u8
    } else if chunk & 0x4000 == 0 {
        ((chunk >> (13 - slot)) & 1) as u8
    } else {
        ((chunk >> (12 - slot * 2)) & 3) as u8
    }
}

pub struct TwccStatuses<'a> {
    fci: &'a [u8],
    base_sequence: u16,
    packet_count: u16,
    chunk_offset: usize,
    status_index: u16,
    delta_offset: usize,
    current_chunk: u16,
    chunk_remaining: u16,
    current_slot: u16,
}

pub struct ParsedRfc8888 {
    pub sender_ssrc: u32,
    pub reports: Vec<Rfc8888Report>,
    pub report_timestamp: u32,
}

impl ParsedRfc8888 {
    pub fn status_count(&self) -> usize {
        self.reports
            .iter()
            .map(|report| report.statuses.len())
            .sum()
    }
}

fn rfc8888(packet: RtcpPacket<'_>) -> Result<Option<ParsedRfc8888>, PacketError> {
    if packet.packet_type() != 205 || packet.count() != 11 {
        return Ok(None);
    }
    let body = packet.body();
    if body.len() < 12 {
        return Err(PacketError::InvalidLength);
    }
    let sender_ssrc = read_u32(body, 0)?;
    let mut offset = 4usize;
    let end = body
        .len()
        .checked_sub(4)
        .ok_or(PacketError::InvalidLength)?;
    let mut reports = Vec::new();
    while offset < end {
        let ssrc = read_u32(body, offset)?;
        let begin_sequence = read_u16(
            body,
            offset.checked_add(4).ok_or(PacketError::InvalidLength)?,
        )?;
        let report_count = read_u16(
            body,
            offset.checked_add(6).ok_or(PacketError::InvalidLength)?,
        )?;
        let count = usize::from(report_count);
        if count > MAX_RFC8888_REPORTS {
            return Err(PacketError::TooManyItems);
        }
        offset = offset.checked_add(8).ok_or(PacketError::InvalidLength)?;
        let metrics_end = offset
            .checked_add(count.checked_mul(2).ok_or(PacketError::InvalidLength)?)
            .ok_or(PacketError::InvalidLength)?;
        if metrics_end > end {
            return Err(PacketError::InvalidLength);
        }
        let mut statuses = Vec::with_capacity(count);
        let metrics = body
            .get(offset..metrics_end)
            .ok_or(PacketError::InvalidLength)?;
        for metric in metrics.as_chunks::<2>().0 {
            let metric = u16::from_be_bytes(*metric);
            if metric & 0x8000 == 0 {
                if metric != 0 {
                    return Err(PacketError::InvalidValue);
                }
                statuses.push(Rfc8888Status::NotReceived);
                continue;
            }
            let ecn = ((metric >> 13) & 3) as u8;
            let offset = metric & 0x1fff;
            let arrival_offset = match offset {
                0x1ffe => ArrivalOffset::OverRange,
                0x1fff => ArrivalOffset::Unavailable,
                value => ArrivalOffset::Ticks(value),
            };
            statuses.push(Rfc8888Status::Received {
                ecn,
                arrival_offset,
            });
        }
        offset = metrics_end;
        if count % 2 != 0 {
            if read_u16(body, offset)? != 0 {
                return Err(PacketError::InvalidValue);
            }
            offset = offset.checked_add(2).ok_or(PacketError::InvalidLength)?;
        }
        reports.push(Rfc8888Report {
            ssrc,
            begin_sequence,
            report_count,
            statuses: statuses.into(),
        });
    }
    if offset != end {
        return Err(PacketError::InvalidLength);
    }
    Ok(Some(ParsedRfc8888 {
        sender_ssrc,
        reports,
        report_timestamp: read_u32(body, end)?,
    }))
}
#[allow(
    clippy::arithmetic_side_effects,
    reason = "the validated TWCC iterator advances only within bounded chunks and delta bytes"
)]
impl<'a> Iterator for TwccStatuses<'a> {
    type Item = Result<TwccPacketStatus, PacketError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.status_index >= self.packet_count {
            return None;
        }
        if self.chunk_remaining == 0 {
            self.current_chunk = match read_u16(self.fci, self.chunk_offset) {
                Ok(value) => value,
                Err(error) => return Some(Err(error)),
            };
            self.chunk_offset += 2;
            let capacity = if self.current_chunk & 0x8000 == 0 {
                self.current_chunk & 0x1fff
            } else if self.current_chunk & 0x4000 == 0 {
                14
            } else {
                7
            };
            self.chunk_remaining = capacity.min(self.packet_count - self.status_index);
            self.current_slot = 0;
            if capacity == 0 {
                return Some(Err(PacketError::InvalidValue));
            }
        }
        let symbol = twcc_chunk_symbol(self.current_chunk, self.current_slot);
        self.chunk_remaining -= 1;
        self.current_slot += 1;
        self.status_index += 1;
        let sequence = self.base_sequence.wrapping_add(self.status_index - 1);
        let result = match symbol {
            0 => Ok(TwccPacketStatus::NotReceived { sequence }),
            1 => self
                .fci
                .get(self.delta_offset)
                .copied()
                .map(|byte| {
                    self.delta_offset += 1;
                    TwccPacketStatus::Received {
                        sequence,
                        delta: TwccRecvDelta(i16::from(byte)),
                    }
                })
                .ok_or(PacketError::InvalidLength),
            2 => self
                .delta_offset
                .checked_add(2)
                .and_then(|end| self.fci.get(self.delta_offset..end))
                .and_then(|v| v.try_into().ok())
                .map(|v: [u8; 2]| {
                    self.delta_offset += 2;
                    TwccPacketStatus::Received {
                        sequence,
                        delta: TwccRecvDelta(i16::from_be_bytes(v)),
                    }
                })
                .ok_or(PacketError::InvalidLength),
            _ => Err(PacketError::InvalidValue),
        };
        Some(result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sdes<'a> {
    body: &'a [u8],
    count: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdesItem<'a> {
    kind: u8,
    value: &'a [u8],
}
impl<'a> SdesItem<'a> {
    pub const fn kind(self) -> u8 {
        self.kind
    }
    pub const fn value(self) -> &'a [u8] {
        self.value
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdesChunk<'a> {
    ssrc: u32,
    items: &'a [u8],
}
impl<'a> SdesChunk<'a> {
    pub const fn ssrc(self) -> u32 {
        self.ssrc
    }
    pub fn items(self) -> SdesItems<'a> {
        SdesItems { bytes: self.items }
    }
}
impl<'a> Sdes<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let mut bytes = packet.body();
        for _ in 0..packet.count() {
            let (_, consumed) = parse_sdes_chunk(bytes)?;
            bytes = bytes.get(consumed..).ok_or(PacketError::InvalidLength)?;
        }
        if !bytes.is_empty() {
            return Err(PacketError::InvalidLength);
        }
        Ok(Self {
            body: packet.body(),
            count: packet.count(),
        })
    }
    pub fn chunks(&self) -> SdesChunks<'a> {
        SdesChunks {
            bytes: self.body,
            remaining: self.count,
        }
    }
}

fn parse_sdes_chunk(bytes: &[u8]) -> Result<(&[u8], usize), PacketError> {
    if bytes.len() < 4 {
        return Err(PacketError::InvalidLength);
    }
    let mut offset = 4usize;
    loop {
        let kind = read_u8(bytes, offset)?;
        offset = offset.checked_add(1).ok_or(PacketError::InvalidLength)?;
        if kind == 0 {
            let chunk = bytes
                .get(..offset.checked_sub(1).ok_or(PacketError::InvalidLength)?)
                .ok_or(PacketError::InvalidLength)?;
            let padded = offset.checked_add(3).ok_or(PacketError::InvalidLength)? & !3;
            if padded > bytes.len() {
                return Err(PacketError::InvalidLength);
            }
            if bytes
                .get(offset..padded)
                .is_none_or(|padding| padding.iter().any(|byte| *byte != 0))
            {
                return Err(PacketError::InvalidValue);
            }
            return Ok((chunk, padded));
        }
        let length = usize::from(read_u8(bytes, offset)?);
        offset = offset.checked_add(1).ok_or(PacketError::InvalidLength)?;
        offset = offset
            .checked_add(length)
            .ok_or(PacketError::InvalidLength)?;
        if offset > bytes.len() {
            return Err(PacketError::InvalidLength);
        }
    }
}

pub struct SdesChunks<'a> {
    bytes: &'a [u8],
    remaining: u8,
}
impl<'a> Iterator for SdesChunks<'a> {
    type Item = SdesChunk<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let (chunk, consumed) = parse_sdes_chunk(self.bytes).ok()?;
        self.bytes = self.bytes.get(consumed..)?;
        self.remaining = self.remaining.checked_sub(1)?;
        let ssrc = read_u32(chunk, 0).ok()?;
        Some(SdesChunk {
            ssrc,
            items: chunk.get(4..)?,
        })
    }
}

pub struct SdesItems<'a> {
    bytes: &'a [u8],
}
impl<'a> Iterator for SdesItems<'a> {
    type Item = SdesItem<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let kind = *self.bytes.first()?;
        if kind == 0 {
            self.bytes = &[];
            return None;
        }
        let length = usize::from(*self.bytes.get(1)?);
        let end = 2usize.checked_add(length)?;
        let value = self.bytes.get(2..end)?;
        self.bytes = self.bytes.get(end..)?;
        Some(SdesItem { kind, value })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bye<'a> {
    ssrcs: &'a [u8],
    reason: Option<&'a [u8]>,
}
impl<'a> Bye<'a> {
    fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        let count = usize::from(packet.count());
        if count == 0 {
            return Err(PacketError::InvalidLength);
        }
        let ssrc_bytes = count.checked_mul(4).ok_or(PacketError::InvalidLength)?;
        let body = packet.body();
        if body.len() < ssrc_bytes {
            return Err(PacketError::InvalidLength);
        }
        let ssrcs = body.get(..ssrc_bytes).ok_or(PacketError::InvalidLength)?;
        let rest = body.get(ssrc_bytes..).ok_or(PacketError::InvalidLength)?;
        let reason = if rest.is_empty() {
            None
        } else {
            let length = usize::from(read_u8(rest, 0)?);
            let end = 1usize
                .checked_add(length)
                .ok_or(PacketError::InvalidLength)?;
            let padding = rest
                .len()
                .checked_sub(end)
                .ok_or(PacketError::InvalidLength)?;
            if padding > 3
                || rest
                    .get(end..)
                    .is_none_or(|bytes| bytes.iter().any(|byte| *byte != 0))
            {
                return Err(PacketError::InvalidLength);
            }
            Some(rest.get(1..end).ok_or(PacketError::InvalidLength)?)
        };
        Ok(Self { ssrcs, reason })
    }
    pub fn ssrcs(&self) -> impl Iterator<Item = u32> + 'a {
        self.ssrcs
            .as_chunks::<4>()
            .0
            .iter()
            .filter_map(|bytes| read_u32(bytes, 0).ok())
    }
}

/// Structural validation is independent of whether a transport uses a report.
pub enum FeedbackPacket<'a> {
    Nack(crate::packet::GenericNack<'a>),
    Ccfb(ParsedRfc8888),
    Twcc(Twcc<'a>),
    Pli(Pli<'a>),
    Fir(Fir<'a>),
}

impl<'a> RtcpPacket<'a> {
    pub fn feedback(self) -> Result<Option<FeedbackPacket<'a>>, PacketError> {
        Ok(match (self.packet_type(), self.count()) {
            (205, 1) => self.nack()?.map(FeedbackPacket::Nack),
            (205, 11) => rfc8888(self)?.map(FeedbackPacket::Ccfb),
            (205, 15) => self.twcc()?.map(FeedbackPacket::Twcc),
            (206, 1) => self.pli()?.map(FeedbackPacket::Pli),
            (206, 4) => self.fir()?.map(FeedbackPacket::Fir),
            (205 | 206, _) => {
                let feedback = Feedback::parse(self, 8)?;
                let fci = feedback.fci();
                match (self.packet_type(), self.count()) {
                    (205, 3 | 4)
                        if !fci.len().is_multiple_of(8) || self.count() == 3 && fci.is_empty() =>
                    {
                        return Err(PacketError::InvalidLength);
                    }
                    (206, 15) if fci.starts_with(b"REMB") => {
                        let count = usize::from(read_u8(fci, 4)?);
                        if fci.len() != count.saturating_mul(4).saturating_add(8) {
                            return Err(PacketError::InvalidLength);
                        }
                    }
                    _ => {}
                }
                None
            }
            _ => None,
        })
    }

    pub fn sender_ssrc(self) -> Result<u32, PacketError> {
        read_u32(self.body(), 0)
    }
    pub fn sender_report(&self) -> Result<Option<SenderReport<'a>>, PacketError> {
        (self.packet_type() == 200)
            .then(|| SenderReport::parse(*self))
            .transpose()
    }
    pub fn receiver_report(&self) -> Result<Option<ReceiverReport<'a>>, PacketError> {
        (self.packet_type() == 201)
            .then(|| ReceiverReport::parse(*self))
            .transpose()
    }
    pub fn sdes(&self) -> Result<Option<Sdes<'a>>, PacketError> {
        (self.packet_type() == 202)
            .then(|| Sdes::parse(*self))
            .transpose()
    }
    pub fn bye(&self) -> Result<Option<Bye<'a>>, PacketError> {
        (self.packet_type() == 203)
            .then(|| Bye::parse(*self))
            .transpose()
    }
    pub fn pli(&self) -> Result<Option<Pli<'a>>, PacketError> {
        (self.packet_type() == 206 && self.count() == 1)
            .then(|| Pli::parse(*self))
            .transpose()
    }
    pub fn fir(&self) -> Result<Option<Fir<'a>>, PacketError> {
        (self.packet_type() == 206 && self.count() == 4)
            .then(|| Fir::parse(*self))
            .transpose()
    }
    pub fn twcc(&self) -> Result<Option<Twcc<'a>>, PacketError> {
        (self.packet_type() == 205 && self.count() == 15)
            .then(|| Twcc::parse(*self))
            .transpose()
    }
}

pub fn sender_report(
    ssrc: u32,
    seconds: u32,
    fraction: u32,
    timestamp: u32,
    packets: u64,
    bytes: u64,
    cname: &[u8],
) -> Option<Vec<u8>> {
    let mut packet = vec![0x80, 200, 0, 6];
    for word in [
        ssrc,
        seconds,
        fraction,
        timestamp,
        u32::try_from(packets).unwrap_or(u32::MAX),
        u32::try_from(bytes).unwrap_or(u32::MAX),
    ] {
        packet.extend_from_slice(&word.to_be_bytes());
    }
    append_cname(&mut packet, ssrc, cname)?;
    Some(packet)
}

impl ReportBlock {
    pub fn receiver_report(self, receiver_ssrc: u32) -> Vec<u8> {
        let mut packet = vec![0x81, 201, 0, 7];
        packet.extend_from_slice(&receiver_ssrc.to_be_bytes());
        packet.extend_from_slice(&self.ssrc.to_be_bytes());
        packet.push(self.fraction_lost);
        let [_, high, middle, low] = self
            .cumulative_lost
            .clamp(-0x80_0000, 0x7f_ffff)
            .to_be_bytes();
        packet.extend_from_slice(&[high, middle, low]);
        for word in [
            self.highest_sequence,
            self.jitter,
            self.last_sender_report,
            self.delay_since_last_sender_report,
        ] {
            packet.extend_from_slice(&word.to_be_bytes());
        }
        packet
    }
}

pub fn pli(receiver_ssrc: u32, source_ssrc: u32) -> [u8; 12] {
    let mut packet = [0_u8; 12];
    packet[..4].copy_from_slice(&[0x81, 206, 0, 2]);
    packet[4..8].copy_from_slice(&receiver_ssrc.to_be_bytes());
    packet[8..].copy_from_slice(&source_ssrc.to_be_bytes());
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::RtcpCompound;
    #[test]
    fn twcc_accepts_non_aligned_vector_and_iterates_deltas_once() {
        let mut bytes = vec![0xaf, 205, 0, 6];
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&[0x10, 0, 0x00, 3, 1, 2, 3, 7]);
        bytes.extend_from_slice(&[0xd2, 0, 0xfe, 0xff, 0xfe, 0, 0, 3]);
        let packet = RtcpCompound::parse(&bytes)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let twcc = packet.twcc().unwrap().unwrap();
        assert_eq!(twcc.reference_time().ticks(), 0x010203);
        assert_eq!(twcc.feedback_count(), 7);
        let statuses: Vec<_> = twcc.statuses().collect::<Result<_, _>>().unwrap();
        assert_eq!(statuses.len(), 3);
        assert_eq!(
            statuses[0],
            TwccPacketStatus::Received {
                sequence: 0x1000,
                delta: TwccRecvDelta(254)
            }
        );
        assert_eq!(
            statuses[1],
            TwccPacketStatus::NotReceived { sequence: 0x1001 }
        );
        assert_eq!(
            statuses[2],
            TwccPacketStatus::Received {
                sequence: 0x1002,
                delta: TwccRecvDelta(-2)
            }
        );
        let mut unexplained = bytes;
        unexplained[0] = 0x8f;
        let packet = RtcpCompound::parse(&unexplained)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert!(packet.twcc().is_err());
    }

    #[test]
    fn twcc_one_bit_vector_handles_sequence_wrap_and_unsigned_small_deltas() {
        let mut bytes = vec![0xaf, 205, 0, 6];
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&[0xff, 0xfe, 0, 3, 0, 0, 1, 2, 0xb8, 0, 0x80, 0xff, 1]);
        bytes.extend_from_slice(&[0, 0, 3]);
        let packet = RtcpCompound::parse(&bytes)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(
            validate_twcc_chunks(&[0xff, 0xfe, 0, 3, 0, 0, 1, 2, 0xb8, 0, 0x80, 0xff, 1], 3),
            Ok((10, 3))
        );
        let statuses: Vec<_> = packet
            .twcc()
            .unwrap()
            .unwrap()
            .statuses()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            statuses[0],
            TwccPacketStatus::Received {
                sequence: 0xfffe,
                delta: TwccRecvDelta(128)
            }
        );
        assert_eq!(
            statuses[1],
            TwccPacketStatus::Received {
                sequence: 0xffff,
                delta: TwccRecvDelta(255)
            }
        );
        assert_eq!(
            statuses[2],
            TwccPacketStatus::Received {
                sequence: 0,
                delta: TwccRecvDelta(1)
            }
        );
    }
}
