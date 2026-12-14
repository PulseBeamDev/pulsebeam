//! RFC 8888 congestion-control feedback. A missing receipt is not a loss decision.
use crate::packet::{PacketError, RtcpPacket, read_u16, read_u32};
use std::time::Duration;

const MAX_METRICS: usize = 16_384;
pub const SINGLE_BLOCK_OVERHEAD: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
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

impl ArrivalOffset {
    pub fn from_delay(delay: Duration) -> Self {
        let ticks = delay.as_micros().saturating_mul(1024) / 1_000_000;
        match u16::try_from(ticks) {
            Ok(value @ 0..=0x1ffd) => Self::Ticks(value),
            _ => Self::OverRange,
        }
    }
}

impl Status {
    fn decode(bytes: &[u8; 2]) -> Self {
        let raw = u16::from_be_bytes(*bytes);
        if raw == 0 {
            return Self::NotReceived;
        }
        let arrival_offset = match raw & 0x1fff {
            0x1ffe => ArrivalOffset::OverRange,
            0x1fff => ArrivalOffset::Unavailable,
            ticks => ArrivalOffset::Ticks(ticks),
        };
        Self::Received {
            ecn: ((raw >> 13) & 3) as u8,
            arrival_offset,
        }
    }

    fn encode(self) -> Result<u16, PacketError> {
        let Self::Received {
            ecn,
            arrival_offset,
        } = self
        else {
            return Ok(0);
        };
        if ecn > 3 {
            return Err(PacketError::InvalidValue);
        }
        let offset = match arrival_offset {
            ArrivalOffset::Ticks(value @ 0..=0x1ffd) => value,
            ArrivalOffset::Ticks(_) => return Err(PacketError::InvalidValue),
            ArrivalOffset::OverRange => 0x1ffe,
            ArrivalOffset::Unavailable => 0x1fff,
        };
        Ok(0x8000 | (u16::from(ecn) << 13) | offset)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Block<'a> {
    pub ssrc: u32,
    pub begin_sequence: u16,
    metrics: &'a [[u8; 2]],
}

impl<'a> Block<'a> {
    fn split(input: &'a [u8]) -> Result<(Self, &'a [u8]), PacketError> {
        let (header, rest) = input
            .split_first_chunk::<8>()
            .ok_or(PacketError::InvalidLength)?;
        let count = usize::from(read_u16(header, 6)?);
        if count > MAX_METRICS {
            return Err(PacketError::TooManyItems);
        }
        let (metrics, rest) = rest
            .split_at_checked(count.saturating_mul(2))
            .ok_or(PacketError::InvalidLength)?;
        let rest = if count.is_multiple_of(2) {
            rest
        } else {
            rest.strip_prefix(&[0, 0])
                .ok_or(PacketError::InvalidPadding)?
        };
        Ok((
            Self {
                ssrc: read_u32(header, 0)?,
                begin_sequence: read_u16(header, 4)?,
                metrics: metrics.as_chunks::<2>().0,
            },
            rest,
        ))
    }

    pub fn statuses(self) -> impl ExactSizeIterator<Item = Status> + 'a {
        self.metrics.iter().map(Status::decode)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Report<'a> {
    pub sender_ssrc: u32,
    pub timestamp: u32,
    blocks: &'a [u8],
    pub status_count: usize,
}

impl<'a> Report<'a> {
    pub fn parse(packet: RtcpPacket<'a>) -> Result<Self, PacketError> {
        if packet.packet_type() != 205 || packet.count() != 11 {
            return Err(PacketError::InvalidValue);
        }
        let (sender, rest) = packet
            .body()
            .split_first_chunk()
            .ok_or(PacketError::InvalidLength)?;
        let (blocks, timestamp) = rest.split_last_chunk().ok_or(PacketError::InvalidLength)?;
        if blocks.is_empty() {
            return Err(PacketError::InvalidLength);
        }
        let mut status_count = 0usize;
        let mut remaining = blocks;
        while !remaining.is_empty() {
            let (block, rest) = Block::split(remaining)?;
            if block
                .metrics
                .iter()
                .any(|bytes| matches!(u16::from_be_bytes(*bytes), 1..=0x7fff))
            {
                return Err(PacketError::InvalidValue);
            }
            status_count = status_count
                .checked_add(block.metrics.len())
                .ok_or(PacketError::TooManyItems)?;
            remaining = rest;
        }
        Ok(Self {
            sender_ssrc: u32::from_be_bytes(*sender),
            timestamp: u32::from_be_bytes(*timestamp),
            blocks,
            status_count,
        })
    }

    pub fn blocks(self) -> impl Iterator<Item = Block<'a>> {
        let mut remaining = self.blocks;
        std::iter::from_fn(move || {
            let (block, rest) = Block::split(remaining).ok()?;
            remaining = rest;
            Some(block)
        })
    }
}

/// Place sparse receipts directly into one zero-filled block. Offsets are
/// relative to the start of the window, not wrapping wire sequence numbers.
pub fn encode(
    sender_ssrc: u32,
    ssrc: u32,
    begin: u16,
    timestamp: u32,
    count: usize,
    metrics: impl Iterator<Item = (usize, Status)>,
) -> Result<Vec<u8>, PacketError> {
    if count > MAX_METRICS {
        return Err(PacketError::TooManyItems);
    }
    let size = SINGLE_BLOCK_OVERHEAD.saturating_add(count.next_multiple_of(2).saturating_mul(2));
    let words =
        u16::try_from((size / 4).saturating_sub(1)).map_err(|_| PacketError::InvalidLength)?;
    let count = u16::try_from(count).map_err(|_| PacketError::TooManyItems)?;
    let mut bytes = Vec::with_capacity(size);
    bytes.extend([0x8b, 205]);
    bytes.extend(words.to_be_bytes());
    bytes.extend(sender_ssrc.to_be_bytes());
    bytes.extend(ssrc.to_be_bytes());
    bytes.extend(begin.to_be_bytes());
    bytes.extend(count.to_be_bytes());
    bytes.resize(size.saturating_sub(4), 0);
    let (slots, _) = bytes
        .get_mut(16..)
        .ok_or(PacketError::InvalidLength)?
        .as_chunks_mut::<2>();
    for (index, metric) in metrics {
        if index >= usize::from(count) {
            return Err(PacketError::InvalidLength);
        }
        let slot = slots.get_mut(index).ok_or(PacketError::InvalidLength)?;
        if *slot != [0, 0] {
            return Err(PacketError::InvalidValue);
        }
        *slot = metric.encode()?.to_be_bytes();
    }
    bytes.extend(timestamp.to_be_bytes());
    Ok(bytes)
}
