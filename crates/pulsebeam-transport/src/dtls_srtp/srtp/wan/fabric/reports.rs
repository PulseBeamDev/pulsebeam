//! Serialize at most one protected compound at a granted reporter opportunity.
use super::{Association, Datagram, Error, RTCP_TRAILER_BYTES, SrtpError, Stream};
use pulsebeam_core::rtcp::{
    self, ReportBlock,
    ccfb::{Encoder, Status},
};
use std::time::Instant;

pub struct Metrics<'a> {
    pub ssrc: u32,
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
    pub(super) fn receiver_compound(
        &self,
        reporter: u32,
        blocks: &[ReportBlock],
    ) -> Result<Vec<u8>, Error> {
        let mut packet = rtcp::receiver_report(reporter, blocks).ok_or(SrtpError::InvalidPacket)?;
        rtcp::append_cname(&mut packet, reporter, &self.cname).ok_or(SrtpError::InvalidPacket)?;
        Ok(packet)
    }

    pub(super) fn highest(&self, ssrc: u32) -> Option<u64> {
        if let Some(Some(Stream::Send { counter, first, .. })) = self.send.entries.get(&ssrc) {
            return counter.peek()?.checked_sub(1).filter(|high| high >= first);
        }
        let Stream::Receive(seen) = self.receive.entries.get(&ssrc)?.as_ref()? else {
            return None;
        };
        seen.highest()
    }

    fn current_report(&self, now: Instant, ssrc: u32) -> Option<(ReportBlock, u64)> {
        if !self.role.owns(ssrc) {
            return None;
        }
        let high = self.highest(ssrc)?;
        Some((
            self.receivers
                .get(&ssrc)?
                .report(now, self.reporter(), ssrc, high)?,
            high,
        ))
    }

    pub(super) fn protect_reports(
        &mut self,
        reporter: u32,
        compound: &[u8],
        reports: &[ReportBlock],
    ) -> Result<Datagram, Error> {
        let packet = self.seal_rtcp(compound)?;
        for block in reports {
            if let Some(high) = self.highest(block.ssrc)
                && let Some(receiver) = self.receivers.get_mut(&block.ssrc)
            {
                receiver.commit(reporter, high);
            }
        }
        Ok(packet)
    }

    /// A regular report follows the same interval accounting as early feedback.
    pub(super) fn seal_regular(
        &mut self,
        now: Instant,
        ntp: u64,
        reporter: u32,
        sender: bool,
        sources: &[u32],
    ) -> Result<Datagram, Error> {
        if sources.len() > 31 {
            return Err(SrtpError::OutputTooLarge.into());
        }
        let mut reports = Vec::with_capacity(sources.len());
        for &ssrc in sources {
            if reports.iter().any(|block: &ReportBlock| block.ssrc == ssrc) {
                return Err(Error::Binding);
            }
            let high = self.highest(ssrc).ok_or(Error::Binding)?;
            reports.push(
                self.receivers
                    .get(&ssrc)
                    .and_then(|r| r.report(now, reporter, ssrc, high))
                    .ok_or(Error::Binding)?,
            );
        }
        if sender {
            return self.seal_sender_report(now, ntp, reporter, &reports);
        }
        let mut compound = self.receiver_compound(reporter, &reports)?;
        if reporter == self.reporter() {
            self.include_recent_nacks(now, &reports, &mut compound)?;
        }
        self.protect_reports(reporter, &compound, &reports)
    }

    /// Recheck every full position in a sorted batch before building PID/BLP pairs.
    pub(super) fn seal_nack(
        &mut self,
        now: Instant,
        ssrc: u32,
        missing: &[u64],
    ) -> Result<Batch, Error> {
        let Some((report, high)) = self.current_report(now, ssrc).filter(|(r, _)| {
            self.bindings
                .get(&r.ssrc)
                .is_some_and(|b| b.repair.is_some())
        }) else {
            return Err(Error::Binding);
        };
        let mut compound = self.receiver_compound(self.reporter(), &[report])?;
        let before = compound.len();
        let complete = self.append_nack(&mut compound, ssrc, high, missing.iter().copied())?;
        Ok(Batch {
            packet: if compound.len() > before {
                Some(self.protect_reports(self.reporter(), &compound, &[report])?)
            } else {
                None
            },
            complete,
            prefix: 0,
        })
    }

    // A later reporter snapshot can overtake a one-shot NACK, making the
    // original compound stale. Use only spare bytes and existing RR blocks.
    fn include_recent_nacks(
        &self,
        now: Instant,
        reports: &[ReportBlock],
        compound: &mut Vec<u8>,
    ) -> Result<(), Error> {
        for report in reports {
            if let Some(gaps) = self
                .collection
                .sources
                .get(&report.ssrc)
                .and_then(|s| s.gaps.as_ref())
                && let Some(high) = self.highest(report.ssrc)
            {
                self.append_nack(compound, report.ssrc, high, gaps.recent_reports(now))?;
            }
        }
        Ok(())
    }

    fn append_nack(
        &self,
        compound: &mut Vec<u8>,
        ssrc: u32,
        high: u64,
        missing: impl Iterator<Item = u64>,
    ) -> Result<usize, Error> {
        let mut remaining = self
            .limits
            .packet_budget
            .bytes()
            .saturating_sub(compound.len().saturating_add(RTCP_TRAILER_BYTES + 12));
        let mut pairs = Vec::<(u64, u16)>::new();
        let mut complete = 0usize;
        let mut previous = None;
        for position in missing.take(4096) {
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
            return Ok(complete);
        }
        let words = u16::try_from(pairs.len().saturating_add(2)).map_err(|_| Error::Binding)?;
        compound.extend([0x81, 205]);
        compound.extend(words.to_be_bytes());
        compound.extend(self.reporter().to_be_bytes());
        compound.extend(ssrc.to_be_bytes());
        for (position, mask) in pairs {
            let [.., a, b] = position.to_be_bytes();
            compound.extend([a, b]);
            compound.extend(mask.to_be_bytes());
        }
        Ok(complete)
    }

    pub(super) fn seal_metrics(
        &mut self,
        now: Instant,
        timestamp: u32,
        ranges: &[Metrics<'_>],
    ) -> Result<Batch, Error> {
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
            let Some((report, high)) = self.current_report(now, range.ssrc) else {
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
            let mut compound = self.receiver_compound(self.reporter(), &reports)?;
            compound.extend(
                encoder
                    .finish(timestamp)
                    .map_err(|_| SrtpError::InvalidPacket)?,
            );
            self.include_recent_nacks(now, &reports, &mut compound)?;
            batch.packet = Some(self.protect_reports(self.reporter(), &compound, &reports)?);
        }
        Ok(batch)
    }
}
