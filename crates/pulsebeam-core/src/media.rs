//! Portable packetization stages. Sequence here is an input cursor, never a wire identity.
use crate::h264::{MAX_ACCESS_UNIT_SIZE, Packetization, PacketizedChunk, Packetizer};
use std::num::NonZeroUsize;

pub mod av1;
pub mod descriptor;
pub mod independent;
pub mod vp8;
pub mod vp9;

/// Packetized RTP, with independent frame boundaries (the Opus marker is not
/// a frame end). Keep this value if the raw sender asks you to retry.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<P> {
    pub sequence: u32,
    pub timestamp: u32,
    pub marker: bool,
    pub first: bool,
    pub last: bool,
    pub payload: P,
}

/// Payload room after the sender has measured the packet's actual metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketBudget(NonZeroUsize);

impl PacketBudget {
    pub fn new(payload_bytes: usize) -> Option<Self> {
        NonZeroUsize::new(payload_bytes).map(Self)
    }

    pub const fn payload_bytes(self) -> usize {
        self.0.get()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PacketizeError {
    Empty,
    TooLarge,
    InvalidFraming,
}

/// An Opus packet is one RTP payload. It cannot be split to fit the budget.
#[derive(Clone, Copy)]
pub struct Opus(PacketBudget);

impl Opus {
    pub const CLOCK_RATE: u32 = 48_000;

    pub const fn new(budget: PacketBudget) -> Self {
        Self(budget)
    }

    pub fn packetize(
        self,
        sequence: u32,
        timestamp: u32,
        marker: bool,
        unit: &[u8],
    ) -> Result<Packet<&[u8]>, PacketizeError> {
        if unit.is_empty() {
            return Err(PacketizeError::Empty);
        }
        if unit.len() > self.0.payload_bytes() {
            return Err(PacketizeError::TooLarge);
        }
        Ok(Packet {
            sequence,
            timestamp,
            marker,
            first: true,
            last: true,
            payload: unit,
        })
    }
}

/// Annex-B H.264 packetization, using single NAL and FU-A payloads.
#[derive(Clone)]
pub struct H264(Packetizer);

impl H264 {
    pub const CLOCK_RATE: u32 = 90_000;

    pub fn new(budget: PacketBudget) -> Option<Self> {
        // FU-A needs two header bytes and at least one NAL byte.
        (budget.payload_bytes() >= 3).then(|| Self(Packetizer::new(budget.payload_bytes())))
    }

    /// Consume one bounded access unit and allocate at most the next payload
    /// per iterator step. The caller owns the source sequence across units.
    pub fn packetize(
        &self,
        first_sequence: u32,
        timestamp: u32,
        unit: Vec<u8>,
    ) -> Result<H264Packets, PacketizeError> {
        if unit.len() > MAX_ACCESS_UNIT_SIZE {
            return Err(PacketizeError::TooLarge);
        }
        let mut chunks = self.0.clone().into_packets(unit);
        let first = chunks.next().ok_or(PacketizeError::Empty)?;
        Ok(H264Packets {
            chunks,
            first: Some(first),
            sequence: first_sequence,
            timestamp,
        })
    }
}

pub struct H264Packets {
    chunks: Packetization,
    first: Option<PacketizedChunk>,
    sequence: u32,
    timestamp: u32,
}

impl Iterator for H264Packets {
    type Item = Packet<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        let chunk = self.first.take().or_else(|| self.chunks.next())?;
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        Some(Packet {
            sequence,
            timestamp: self.timestamp,
            marker: chunk.end_of_frame,
            first: chunk.start_of_frame,
            last: chunk.end_of_frame,
            payload: chunk.payload,
        })
    }
}

#[cfg(test)]
mod tests;
