//! Per-SSRC RFC 3550 state. The local anchor advances the original RTP clock;
//! it says nothing about capture time or synchronization with other senders.
use super::{Association, Datagram, Error, SrtpError};
use pulsebeam_core::rtcp::{self, ReportBlock, SenderReport};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

fn ticks(elapsed: Duration, rate: u32) -> u128 {
    elapsed.as_nanos().saturating_mul(u128::from(rate)) / 1_000_000_000
}

struct Anchor {
    at: Instant,
    timestamp: u32,
    rate: u32,
}

impl Anchor {
    fn timestamp(&self, now: Instant) -> u32 {
        let [.., a, b, c, d] =
            ticks(now.saturating_duration_since(self.at), self.rate).to_be_bytes();
        self.timestamp
            .wrapping_add(u32::from_be_bytes([a, b, c, d]))
    }
}

pub(super) struct Sender {
    pub(super) breaker: super::breaker::Breaker,
    anchor: Anchor,
    packets: u32,
    octets: u32,
}

impl Sender {
    pub(super) fn new(
        at: Instant,
        timestamp: u32,
        rate: u32,
        intervals: super::breaker::Intervals,
    ) -> Self {
        Self {
            breaker: super::breaker::Breaker::new(at, intervals),
            anchor: Anchor {
                at,
                timestamp,
                rate,
            },
            packets: 0,
            octets: 0,
        }
    }
    pub(super) fn record(&mut self, octets: u32) {
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(octets);
    }
}

impl Association {
    /// The caller samples NTP and the monotonic clock for the same instant.
    pub(super) fn seal_sender_report(
        &mut self,
        now: Instant,
        ntp: u64,
        ssrc: u32,
        blocks: &[ReportBlock],
    ) -> Result<Datagram, Error> {
        let sender = self.senders.get(&ssrc).ok_or(Error::Binding)?;
        let [a, b, c, d, e, f, g, h] = ntp.to_be_bytes();
        let report = rtcp::SenderInfo {
            seconds: u32::from_be_bytes([a, b, c, d]),
            fraction: u32::from_be_bytes([e, f, g, h]),
            timestamp: sender.anchor.timestamp(now),
            packets: sender.packets,
            octets: sender.octets,
        }
        .compound(ssrc, blocks, &self.cname)
        .ok_or(SrtpError::InvalidPacket)?;
        let packet = self.protect_reports(ssrc, &report, blocks)?;
        if let Some(receiver) = self.receivers.get_mut(&ssrc) {
            receiver.last = Some(LastReport {
                index: u32::try_from(packet.index).map_err(|_| Error::Exhausted)?,
                compact: u32::from_be_bytes([c, d, e, f]),
                at: now,
            });
        }
        Ok(packet)
    }
}

struct LastReport {
    index: u32,
    compact: u32,
    at: Instant,
}

pub(super) struct Receiver {
    rate: u32,
    first: Option<u64>,
    received: u64,
    previous: Option<Anchor>,
    jitter_q4: u64,
    // Each reporting SSRC has its own reception interval (RFC 8108 §5.1).
    baselines: BTreeMap<u32, (u64, u64)>,
    last: Option<LastReport>,
    progress: Option<(Option<u64>, u32)>,
}

impl Receiver {
    pub(super) fn new(rate: u32) -> Self {
        Self {
            rate,
            first: None,
            received: 0,
            previous: None,
            jitter_q4: 0,
            baselines: BTreeMap::new(),
            last: None,
            progress: None,
        }
    }
    pub(super) fn record(&mut self, at: Instant, index: u64, timestamp: u32) {
        self.first.get_or_insert(index);
        self.received = self.received.saturating_add(1);
        if let Some(previous) = self.previous.replace(Anchor {
            at,
            timestamp,
            rate: self.rate,
        }) {
            let delta = previous
                .timestamp(at)
                .wrapping_sub(timestamp)
                .cast_signed()
                .unsigned_abs();
            self.jitter_q4 = self
                .jitter_q4
                .saturating_add(u64::from(delta))
                .saturating_sub(self.jitter_q4.saturating_add(8) / 16);
        }
    }
    pub(super) fn sender_report(
        &mut self,
        at: Instant,
        index: u32,
        sr: SenderReport<'_>,
        high: Option<u64>,
    ) -> bool {
        if self.last.as_ref().is_some_and(|last| last.index >= index) {
            return false;
        }
        self.last = Some(LastReport {
            index,
            at,
            compact: (sr.ntp_seconds() << 16) | (sr.ntp_fraction() >> 16),
        });
        // Compare ordered SRs, not elapsed time, N, or failed authentication
        // attempts. A delayed RTP packet below the high point is not progress.
        let count = sr.packet_count();
        let Some((previous, base)) = self.progress else {
            self.progress = Some((high, count));
            return false;
        };
        if previous != high {
            self.progress = Some((high, count));
            return false;
        }
        let advanced = count.wrapping_sub(base);
        // Before the first authenticated packet, F may be anywhere in
        // the lower half. Wait for evidence of crossing cycle zero.
        advanced != 0
            && if high.is_none() {
                count > 65536
            } else {
                advanced >= 32768
            }
    }
    pub(super) fn rtt(&self, now: Instant, block: ReportBlock) -> Option<Duration> {
        let last = self.last.as_ref()?;
        if last.compact == 0 || block.last_sender_report != last.compact {
            return None;
        }
        let nanos =
            u64::from(block.delay_since_last_sender_report).saturating_mul(1_000_000_000) / 65536;
        now.checked_duration_since(last.at)?
            .checked_sub(Duration::from_nanos(nanos))
            .filter(|rtt| !rtt.is_zero())
    }
    pub(super) fn forget(&mut self, reporter: u32) {
        self.baselines.remove(&reporter);
    }
    pub(super) fn changed(&self, reporter: u32) -> bool {
        self.received > self.baselines.get(&reporter).map_or(0, |&(_, count)| count)
    }
    pub(super) fn report(
        &self,
        now: Instant,
        reporter: u32,
        ssrc: u32,
        high: u64,
    ) -> Option<ReportBlock> {
        let expected = high.checked_sub(self.first?)?.checked_add(1)?;
        let (prior, received) = self.baselines.get(&reporter).copied().unwrap_or_default();
        let span = expected.saturating_sub(prior);
        let missed = span.saturating_sub(self.received.saturating_sub(received));
        let fraction = missed.saturating_mul(256).checked_div(span).unwrap_or(0);
        let cumulative = i128::from(expected).saturating_sub(i128::from(self.received));
        let (last_sender_report, delay_since_last_sender_report) =
            self.last.as_ref().map_or((0, 0), |last| {
                let delay = ticks(now.saturating_duration_since(last.at), 65536);
                (last.compact, u32::try_from(delay).unwrap_or(u32::MAX))
            });
        let [.., a, b, c, d] = high.to_be_bytes();
        Some(ReportBlock {
            ssrc,
            highest_sequence: u32::from_be_bytes([a, b, c, d]),
            fraction_lost: u8::try_from(fraction).unwrap_or(255),
            cumulative_lost: i32::try_from(cumulative.clamp(-0x80_0000, 0x7f_ffff)).ok()?,
            jitter: u32::try_from(self.jitter_q4 / 16).unwrap_or(u32::MAX),
            last_sender_report,
            delay_since_last_sender_report,
        })
    }
    pub(super) fn commit(&mut self, reporter: u32, high: u64) {
        if let Some(first) = self.first {
            self.baselines.insert(
                reporter,
                (high.saturating_sub(first).saturating_add(1), self.received),
            );
        }
    }
}
