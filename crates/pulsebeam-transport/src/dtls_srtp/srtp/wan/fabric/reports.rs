//! Serialize at most one protected compound at a granted reporter opportunity.
use super::{Association, Datagram, Error, RTCP_TRAILER_BYTES, SrtpError, Stream};
use pulsebeam_core::rtcp::{
    self, ReportBlock,
    ccfb::{Encoder, Status},
};

pub struct Metrics<'a> {
    /// Current reception statistics. The association supplies the authenticated H.
    pub report: ReportBlock,
    pub first: u64,
    pub statuses: &'a [Status],
}

#[derive(Debug)]
pub struct Batch {
    pub packet: Option<Datagram>,
    /// Discard these complete ranges, then this prefix of the next range.
    /// Includes expired positions. Recalculate offsets at the next opportunity.
    pub complete: usize,
    pub prefix: usize,
}

impl Association {
    fn receiver_compound(&self, blocks: &[ReportBlock]) -> Result<Vec<u8>, Error> {
        let mut packet =
            rtcp::receiver_report(self.reporter(), blocks).ok_or(SrtpError::InvalidPacket)?;
        rtcp::append_cname(&mut packet, self.reporter(), &self.cname)
            .ok_or(SrtpError::InvalidPacket)?;
        Ok(packet)
    }

    pub fn seal_idle(&mut self) -> Result<Datagram, Error> {
        self.seal_rtcp(&self.receiver_compound(&[])?)
    }

    fn current_report(&self, mut report: ReportBlock) -> Option<(ReportBlock, u64)> {
        let Stream::Receive(seen) = self.receive.entries.get(&report.ssrc)?.as_ref()? else {
            return None;
        };
        let high = seen.highest()?;
        let [.., a, b, c, d] = high.to_be_bytes();
        report.highest_sequence = u32::from_be_bytes([a, b, c, d]);
        Some((report, high))
    }

    /// Recheck every full position in a sorted batch before building PID/BLP pairs.
    pub fn seal_nack(&mut self, report: ReportBlock, missing: &[u64]) -> Result<Batch, Error> {
        let Some((report, high)) = self.current_report(report).filter(|(r, _)| {
            self.bindings
                .get(&r.ssrc)
                .is_some_and(|b| b.repair.is_some())
        }) else {
            return Err(Error::Binding);
        };
        let mut compound = self.receiver_compound(&[report])?;
        let mut remaining = self
            .limits
            .packet_budget
            .bytes()
            .saturating_sub(compound.len().saturating_add(RTCP_TRAILER_BYTES + 12));
        let mut pairs = Vec::<(u64, u16)>::new();
        let mut complete = 0usize;
        let mut previous = None;
        for &position in missing.iter().take(4096) {
            if previous.is_some_and(|p| p >= position) || position > high {
                return Err(Error::Binding);
            }
            previous = Some(position);
            if high.saturating_sub(position) < 65536 {
                if let Some((pid, mask)) = pairs.last_mut()
                    && position.saturating_sub(*pid) <= 16
                {
                    let bit = u32::try_from(position.saturating_sub(*pid).saturating_sub(1))
                        .map_err(|_| Error::Binding)?;
                    *mask |= 1u16.checked_shl(bit).ok_or(Error::Binding)?;
                } else {
                    if remaining < 4 {
                        break;
                    }
                    remaining = remaining.saturating_sub(4);
                    pairs.push((position, 0));
                }
            }
            complete = complete.saturating_add(1);
        }
        if pairs.is_empty() {
            return Ok(Batch {
                packet: None,
                complete,
                prefix: 0,
            });
        }
        let words = u16::try_from(pairs.len().saturating_add(2)).map_err(|_| Error::Binding)?;
        compound.extend([0x81, 205]);
        compound.extend(words.to_be_bytes());
        compound.extend(self.reporter().to_be_bytes());
        compound.extend(report.ssrc.to_be_bytes());
        for (position, mask) in pairs {
            let [.., a, b] = position.to_be_bytes();
            compound.extend([a, b]);
            compound.extend(mask.to_be_bytes());
        }
        Ok(Batch {
            packet: Some(self.seal_rtcp(&compound)?),
            complete,
            prefix: 0,
        })
    }

    pub fn seal_metrics(&mut self, timestamp: u32, ranges: &[Metrics<'_>]) -> Result<Batch, Error> {
        // RR header, SDES with a 16-byte CNAME, FMT 11 header and timestamp.
        let mut remaining = self
            .limits
            .packet_budget
            .bytes()
            .saturating_sub(8 + 28 + 12 + RTCP_TRAILER_BYTES);
        let mut reports = Vec::<ReportBlock>::new();
        let mut encoder = Encoder::new(self.reporter());
        let mut batch = Batch {
            packet: None,
            complete: 0,
            prefix: 0,
        };
        for range in ranges.iter().take(31) {
            let Some((report, high)) = self.current_report(range.report) else {
                batch.complete = batch.complete.saturating_add(1);
                continue;
            };
            let expired = usize::try_from(high.saturating_sub(65535).saturating_sub(range.first))
                .unwrap_or(usize::MAX);
            let Some(statuses) = range.statuses.get(expired..).filter(|s| !s.is_empty()) else {
                batch.complete = batch.complete.saturating_add(1);
                continue;
            };
            let first = range.first.max(high.saturating_sub(65535));
            if high
                .checked_sub(first)
                .is_none_or(|delta| delta < statuses.len().saturating_sub(1) as u64)
            {
                return Err(Error::Binding);
            }
            // Add one RR block and one CCFB block. Keep a range whole if it fits
            // in a fresh compound. A second range for the same SSRC also waits.
            let capacity = (remaining.saturating_sub(24 + 8) / 4).saturating_mul(2);
            if !reports.is_empty()
                && (statuses.len() > capacity || reports.iter().any(|r| r.ssrc == report.ssrc))
            {
                break;
            }
            let count = statuses.len().min(capacity);
            let [.., a, b] = first.to_be_bytes();
            encoder
                .push(
                    report.ssrc,
                    u16::from_be_bytes([a, b]),
                    count,
                    statuses.iter().copied().take(count).enumerate(),
                )
                .map_err(|_| SrtpError::InvalidPacket)?;
            reports.push(report);
            if count < statuses.len() {
                batch.prefix = expired.saturating_add(count);
                break;
            }
            batch.complete = batch.complete.saturating_add(1);
            remaining = remaining
                .saturating_sub(32_usize.saturating_add(count.div_ceil(2).saturating_mul(4)));
        }
        if !reports.is_empty() {
            let mut compound = self.receiver_compound(&reports)?;
            compound.extend(
                encoder
                    .finish(timestamp)
                    .map_err(|_| SrtpError::InvalidPacket)?,
            );
            batch.packet = Some(self.seal_rtcp(&compound)?);
        }
        Ok(batch)
    }
}
