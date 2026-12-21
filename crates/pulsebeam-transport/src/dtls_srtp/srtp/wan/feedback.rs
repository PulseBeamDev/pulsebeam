use std::num::NonZeroU32;

use pulsebeam_core::{packet::RtcpPacket, rtcp::ccfb};

use super::{RTCP_TRAILER_BYTES, SrtpError};

const MAX_PLAINTEXT_BYTES: usize = super::BOOTSTRAP_BYTES - RTCP_TRAILER_BYTES;
pub const MAX_METRICS: usize = (MAX_PLAINTEXT_BYTES - ccfb::SINGLE_BLOCK_OVERHEAD) / 4 * 2;

pub(super) fn report_limit(budget: super::PacketBudget) -> usize {
    let available = budget
        .bytes()
        .min(super::BOOTSTRAP_BYTES)
        .strict_sub(RTCP_TRAILER_BYTES + ccfb::SINGLE_BLOCK_OVERHEAD);
    (available / 4).strict_mul(2)
}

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
}

pub(super) fn validate(_begin: u16, count: usize) -> Result<(), SrtpError> {
    if count > MAX_METRICS {
        return Err(SrtpError::OutputTooLarge);
    }
    if count == 0 {
        return Err(SrtpError::InvalidPacket);
    }
    Ok(())
}
