#![allow(
    clippy::cast_possible_truncation,
    reason = "RTP sequence cycles retain their low bits and signed RTCP loss is clamped before narrowing"
)]

use std::time::{Duration, Instant};

use pulsebeam_core::{
    packet::GenericNack,
    rtp_nack::{NackSchedule, Timing},
    rtp_window::{Receipts, Repeated},
};

const _: () = assert!(Receipts::<4>::SPAN == NackSchedule::WINDOW);
const NACK_TIMING: Timing = Timing {
    reorder: Duration::from_millis(10),
    retry: Duration::from_millis(50),
    attempts: 5,
};
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReceptionCounts {
    expected: u64,
    received: u64,
}

impl ReceptionCounts {
    fn since(self, prior: Self) -> Self {
        Self {
            expected: self.expected.saturating_sub(prior.expected),
            received: self.received.saturating_sub(prior.received),
        }
    }

    fn cumulative_lost(self) -> i32 {
        i128::from(self.expected)
            .saturating_sub(i128::from(self.received))
            .clamp(-0x80_0000, 0x7f_ffff) as i32
    }

    fn fraction_lost(self) -> u8 {
        let lost = self.expected.saturating_sub(self.received);
        let scaled = u128::from(lost)
            .saturating_mul(256)
            .checked_div(u128::from(self.expected))
            .unwrap_or(0);
        u8::try_from(scaled).unwrap_or(u8::MAX)
    }
}

/// Receiver report arithmetic, before RTCP encoding.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct ReceiverReport {
    interval: ReceptionCounts,
    cumulative_lost: i32,
    highest_sequence: u32,
    jitter: u32,
    last_sender_report: u32,
    delay_since_last_sender_report: u32,
}

/// Primary RTP receive state, shared by originals and normalized RTX.
pub(crate) struct ReceiveStream {
    base: Option<u64>,
    receipts: Receipts<4>,
    received: u64,
    missing: Option<NackSchedule>,
    clock_rate: u32,
    previous_arrival: Option<(Instant, u32)>,
    jitter_q4: u64,
    next_report: Option<Instant>,
    prior_report: ReceptionCounts,
    last_sr: Option<(u32, Instant)>,
}

impl ReceiveStream {
    pub(crate) fn missing_bytes(nack: bool) -> Option<usize> {
        if nack {
            NackSchedule::storage_bytes()
        } else {
            Some(0)
        }
    }

    pub(crate) fn new(clock_rate: u32, nack: bool) -> Self {
        Self {
            base: None,
            receipts: Receipts::default(),
            received: 0,
            missing: nack.then(|| NackSchedule::new(NACK_TIMING)),
            clock_rate,
            previous_arrival: None,
            jitter_q4: 0,
            next_report: None,
            prior_report: ReceptionCounts::default(),
            last_sr: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn accept(
        &mut self,
        sequence: u16,
        timestamp: u32,
        arrival: Instant,
        repair: bool,
    ) -> Option<u64> {
        let position = self.position(sequence)?;
        self.record(position, timestamp, arrival, repair);
        Some(position)
    }

    pub(crate) fn position(&self, sequence: u16) -> Option<u64> {
        self.receipts.position(sequence)
    }

    pub(crate) fn record(&mut self, extended: u64, timestamp: u32, arrival: Instant, repair: bool) {
        let previous_high = self.receipts.highest();
        self.receipts.record(extended);
        if let Some(missing) = &mut self.missing {
            missing.observe(previous_high, extended, arrival, None);
        }
        if !repair && previous_high.is_none_or(|high| extended > high) {
            if let Some((previous, previous_timestamp)) = self.previous_arrival {
                let elapsed = arrival
                    .saturating_duration_since(previous)
                    .as_micros()
                    .saturating_mul(u128::from(self.clock_rate))
                    / 1_000_000;
                let elapsed = i128::try_from(elapsed).unwrap_or(i128::MAX);
                let ticks =
                    i32::from_be_bytes(timestamp.wrapping_sub(previous_timestamp).to_be_bytes());
                let difference = elapsed.saturating_sub(i128::from(ticks)).unsigned_abs();
                let difference = u64::try_from(difference).unwrap_or(u64::MAX);
                self.jitter_q4 = self
                    .jitter_q4
                    .saturating_add(difference)
                    .saturating_sub(self.jitter_q4.saturating_add(8) / 16);
            }
            self.previous_arrival = Some((arrival, timestamp));
        }
        self.base = Some(self.base.map_or(extended, |base| base.min(extended)));
        self.received = self.received.saturating_add(1);
        self.next_report
            .get_or_insert_with(|| arrival.checked_add(REPORT_INTERVAL).unwrap_or(arrival));
    }

    // An eviction request names a received primary, not a new hole in this leg.
    pub(crate) fn replay_nack(&self, reporter: u32, source: u32, position: u64) -> Option<Vec<u8>> {
        self.missing.as_ref()?;
        (self.receipts.check(position) == Err(Repeated::Duplicate))
            .then(|| GenericNack::encode(reporter, source, position as u16, 0).to_vec())
    }

    pub(crate) fn is_highest(&self, sequence: u16) -> bool {
        self.receipts
            .highest()
            .is_some_and(|high| high & 0xffff == u64::from(sequence))
    }

    pub(crate) fn set_nack(&mut self, enabled: bool) {
        if self.missing.is_some() != enabled {
            self.missing = enabled.then(|| NackSchedule::new(NACK_TIMING));
        }
    }

    pub(crate) const fn received(&self) -> u64 {
        self.received
    }

    pub(crate) fn sender_report(&mut self, seconds: u32, fraction: u32, arrival: Instant) {
        self.last_sr = Some(((seconds << 16) | (fraction >> 16), arrival));
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.missing
            .iter()
            .filter_map(NackSchedule::next_deadline)
            .chain(self.next_report)
            .min()
    }

    pub(crate) fn poll_control(
        &mut self,
        now: Instant,
        receiver_ssrc: u32,
        source_ssrc: u32,
    ) -> Option<Vec<u8>> {
        if let Some((id, lost)) = self.missing.as_mut().and_then(|missing| missing.poll(now)) {
            return Some(GenericNack::encode(receiver_ssrc, source_ssrc, id, lost).to_vec());
        }
        let report = self.take_report(now)?;
        Some(
            pulsebeam_core::rtcp::ReportBlock {
                ssrc: source_ssrc,
                fraction_lost: report.interval.fraction_lost(),
                cumulative_lost: report.cumulative_lost,
                highest_sequence: report.highest_sequence,
                jitter: report.jitter,
                last_sender_report: report.last_sender_report,
                delay_since_last_sender_report: report.delay_since_last_sender_report,
            }
            .receiver_report(receiver_ssrc),
        )
    }

    fn take_report(&mut self, now: Instant) -> Option<ReceiverReport> {
        if self.next_report? > now {
            return None;
        }
        let total = ReceptionCounts {
            expected: self
                .receipts
                .highest()?
                .saturating_sub(self.base?)
                .saturating_add(1),
            received: self.received,
        };
        let interval = total.since(self.prior_report);
        self.prior_report = total;
        self.next_report = Some(now.checked_add(REPORT_INTERVAL).unwrap_or(now));
        let (last_sender_report, delay_since_last_sender_report) =
            self.last_sr.map_or((0, 0), |(stamp, arrival)| {
                let ticks = now
                    .saturating_duration_since(arrival)
                    .as_nanos()
                    .saturating_mul(65_536)
                    / 1_000_000_000;
                (stamp, u32::try_from(ticks).unwrap_or(u32::MAX))
            });
        Some(ReceiverReport {
            interval,
            cumulative_lost: total.cumulative_lost(),
            highest_sequence: self.receipts.highest()? as u32,
            jitter: u32::try_from(self.jitter_q4 / 16).unwrap_or(u32::MAX),
            last_sender_report,
            delay_since_last_sender_report,
        })
    }
}

#[cfg(test)]
mod rr_math;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::RtcpCompound;

    #[test]
    fn reorder_repair_and_wrap_share_one_bounded_primary_history() {
        let now = Instant::now();
        let mut stream = ReceiveStream::new(90_000, true);
        assert_eq!(stream.accept(65_534, 0, now, false), Some(65_534));
        assert_eq!(
            stream.accept(1, 3_000, now + Duration::from_millis(33), false),
            Some(65_537)
        );
        assert_eq!(
            stream.accept(0, 2_000, now + Duration::from_millis(34), false),
            Some(65_536)
        );
        assert_eq!(
            stream.replay_nack(9, 7, 65_536).unwrap(),
            GenericNack::encode(9, 7, 0, 0)
        );
        for absent in [0, 65_535, 65_538] {
            assert!(stream.replay_nack(9, 7, absent).is_none());
        }
        let nack = stream
            .poll_control(now + Duration::from_millis(50), 9, 7)
            .unwrap();
        let nack = RtcpCompound::parse(&nack)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .nack()
            .unwrap()
            .unwrap();
        assert_eq!(nack.media_ssrc(), 7);
        assert_eq!(nack.pairs().collect::<Vec<_>>(), vec![(65_535, 0)]);
        assert_eq!(
            stream.accept(65_535, 1_000, now + Duration::from_millis(51), true),
            Some(65_535)
        );
        assert_eq!(
            stream.accept(65_535, 1_000, now + Duration::from_millis(52), false),
            None
        );
        assert_eq!(
            stream.accept(1, 3_000, now + Duration::from_millis(52), true),
            None
        );
        assert_eq!(stream.received(), 4);
        assert!(
            stream
                .poll_control(now + Duration::from_millis(200), 9, 7)
                .is_none()
        );
        stream.sender_report(12, 0x3456_7890, now);
        let report = stream.poll_control(now + REPORT_INTERVAL, 9, 7).unwrap();
        let report = RtcpCompound::parse(&report)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .receiver_report()
            .unwrap()
            .unwrap();
        let block = report.reports().next().unwrap();
        assert_eq!(block.highest_sequence, 65_537);
        assert_eq!(block.cumulative_lost, 0);
        assert_eq!(block.last_sender_report, 0x000c_3456);
        assert_eq!(block.delay_since_last_sender_report, 65_536);
    }

    #[test]
    fn gaps_retries_and_ancient_duplicates_remain_bounded() {
        let now = Instant::now();
        let mut stream = ReceiveStream::new(48_000, true);
        assert_eq!(stream.accept(1, 0, now, false), Some(1));
        assert_eq!(stream.accept(20_000, 0, now, false), Some(20_000));
        let mut plain = ReceiveStream::new(48_000, false);
        assert_eq!(plain.accept(1, 0, now, false), Some(1));
        assert_eq!(plain.accept(20_000, 0, now, false), Some(20_000));
        assert!(plain.missing.is_none());
        assert!(plain.replay_nack(9, 7, 20_000).is_none());
        assert!(stream.replay_nack(9, 7, 1).is_none());
        assert_eq!(ReceiveStream::missing_bytes(false), Some(0));
        assert_eq!(stream.accept(1, 0, now, false), None);
        for retry in 0..NACK_TIMING.attempts {
            let time = now + NACK_TIMING.reorder + NACK_TIMING.retry * u32::from(retry);
            let mut requested = Vec::new();
            while let Some(nack) = stream.poll_control(time, 9, 7) {
                let packet = RtcpCompound::parse(&nack).unwrap().next().unwrap().unwrap();
                requested.extend(packet.nack().unwrap().unwrap().sequences());
            }
            assert_eq!(requested, (19_745..20_000).collect::<Vec<_>>());
        }
        assert!(
            stream
                .poll_control(now + Duration::from_millis(500), 9, 7)
                .is_none()
        );
    }
}
