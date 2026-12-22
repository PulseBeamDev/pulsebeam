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
    let mut packet = Encoder::new(sender_ssrc);
    packet.push(ssrc, begin, count, metrics)?;
    packet.finish(timestamp)
}

/// One FMT 11 packet. Each block is padded independently of the others.
pub struct Encoder {
    bytes: Vec<u8>,
}

impl Encoder {
    pub fn new(sender_ssrc: u32) -> Self {
        let mut bytes = vec![0x8b, 205, 0, 0];
        bytes.extend(sender_ssrc.to_be_bytes());
        Self { bytes }
    }

    pub fn push(
        &mut self,
        ssrc: u32,
        begin: u16,
        count: usize,
        metrics: impl Iterator<Item = (usize, Status)>,
    ) -> Result<(), PacketError> {
        if count > MAX_METRICS {
            return Err(PacketError::TooManyItems);
        }
        let size = self
            .bytes
            .len()
            .saturating_add(8)
            .saturating_add(count.next_multiple_of(2).saturating_mul(2));
        if size.saturating_add(4) > crate::packet::MAX_RTCP_PACKET_BYTES {
            return Err(PacketError::InvalidLength);
        }
        // Length in words minus one, including the trailing report timestamp.
        let words = u16::try_from(size / 4).map_err(|_| PacketError::InvalidLength)?;
        let count = u16::try_from(count).map_err(|_| PacketError::TooManyItems)?;
        let previous = self.bytes.len();
        self.bytes.extend(ssrc.to_be_bytes());
        self.bytes.extend(begin.to_be_bytes());
        self.bytes.extend(count.to_be_bytes());
        let start = self.bytes.len();
        self.bytes.resize(size, 0);
        let slots = self
            .bytes
            .get_mut(start..)
            .ok_or(PacketError::InvalidLength)?
            .as_chunks_mut::<2>()
            .0;
        for (index, metric) in metrics {
            let result = slots
                .get_mut(index)
                .filter(|_| index < usize::from(count))
                .ok_or(PacketError::InvalidLength)
                .and_then(|slot| {
                    if *slot != [0, 0] {
                        return Err(PacketError::InvalidValue);
                    }
                    *slot = metric.encode()?.to_be_bytes();
                    Ok(())
                });
            if let Err(error) = result {
                self.bytes.truncate(previous);
                return Err(error);
            }
        }
        self.bytes
            .get_mut(2..4)
            .ok_or(PacketError::InvalidLength)?
            .copy_from_slice(&words.to_be_bytes());
        Ok(())
    }

    pub fn finish(mut self, timestamp: u32) -> Result<Vec<u8>, PacketError> {
        if self.bytes.len() == 8 {
            return Err(PacketError::InvalidLength);
        }
        self.bytes.extend(timestamp.to_be_bytes());
        Ok(self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_counts_exclude_padding_and_failed_blocks_leave_no_bytes() {
        let mut encoder = Encoder::new(17);
        let status = Status::Received {
            ecn: 3,
            arrival_offset: ArrivalOffset::Ticks(7),
        };
        for count in 0..4 {
            encoder
                .push(42, 65535, count, (0..count).map(|i| (i, status)))
                .unwrap();
            assert!(
                encoder
                    .push(7, 0, 1, [(0, status), (1, status)].into_iter())
                    .is_err()
            );
        }
        let bytes = encoder.finish(88).unwrap();
        assert_eq!(bytes.len(), 12 + 4 * 8 + 4 + 4 + 8);
        let packet = crate::packet::RtcpCompound::parse(&bytes)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let report = Report::parse(packet).unwrap();
        assert_eq!(
            (report.sender_ssrc, report.timestamp, report.status_count),
            (17, 88, 6)
        );
        assert_eq!(report.blocks().count(), 4);
        for (count, block) in report.blocks().enumerate() {
            assert_eq!((block.ssrc, block.begin_sequence), (42, 65535));
            assert_eq!(block.statuses().collect::<Vec<_>>(), vec![status; count]);
        }
    }
}
