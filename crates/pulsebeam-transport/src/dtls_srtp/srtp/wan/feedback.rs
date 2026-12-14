use std::num::NonZeroU32;

use pulsebeam_core::{packet::RtcpPacket, rtcp::ccfb};

use super::{MAX_DATAGRAM_BYTES, RTCP_TRAILER_BYTES, SEQUENCE_HALF, SrtpError};

const MAX_PLAINTEXT_BYTES: usize = MAX_DATAGRAM_BYTES - RTCP_TRAILER_BYTES;
pub const MAX_METRICS: usize = (MAX_PLAINTEXT_BYTES - ccfb::SINGLE_BLOCK_OVERHEAD) / 4 * 2;

/// A managed report covers exactly one nonempty half-range window.
#[derive(Debug)]
pub struct Report<'a> {
    pub ssrc: NonZeroU32,
    pub begin: u16,
    pub timestamp: u32,
    block: ccfb::Block<'a>,
}

impl<'a> Report<'a> {
    pub fn parse(packet: RtcpPacket<'a>) -> Result<Self, SrtpError> {
        if packet.as_bytes().len() > MAX_PLAINTEXT_BYTES {
            return Err(SrtpError::OutputTooLarge);
        }
        let report = ccfb::Report::parse(packet).map_err(|_| SrtpError::InvalidPacket)?;
        let mut blocks = report.blocks();
        let block = blocks.next().ok_or(SrtpError::InvalidPacket)?;
        if packet.padding() != 0 || blocks.next().is_some() {
            return Err(SrtpError::InvalidPacket);
        }
        validate(block.begin_sequence, report.status_count)?;
        Ok(Self {
            ssrc: NonZeroU32::new(block.ssrc).ok_or(SrtpError::InvalidPacket)?,
            begin: block.begin_sequence,
            timestamp: report.timestamp,
            block,
        })
    }

    pub fn metrics(&self) -> impl ExactSizeIterator<Item = ccfb::Status> + 'a {
        self.block.statuses()
    }

    pub fn encode(
        sender_ssrc: NonZeroU32,
        ssrc: NonZeroU32,
        begin: u16,
        timestamp: u32,
        metrics: &[ccfb::Status],
    ) -> Result<Vec<u8>, SrtpError> {
        validate(begin, metrics.len())?;
        ccfb::encode(
            sender_ssrc.get(),
            ssrc.get(),
            begin,
            timestamp,
            metrics.iter().copied(),
        )
        .map_err(|_| SrtpError::InvalidPacket)
    }
}

fn validate(begin: u16, count: usize) -> Result<(), SrtpError> {
    if count > MAX_METRICS {
        return Err(SrtpError::OutputTooLarge);
    }
    if count == 0
        || usize::from(begin & !SEQUENCE_HALF).saturating_add(count) > usize::from(SEQUENCE_HALF)
    {
        return Err(SrtpError::InvalidPacket);
    }
    Ok(())
}
