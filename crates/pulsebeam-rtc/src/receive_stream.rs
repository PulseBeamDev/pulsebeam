#![allow(
    clippy::cast_possible_truncation,
    reason = "RTP sequence cycles retain their low bits and signed RTCP loss is clamped before narrowing"
)]

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const REORDER_WINDOW: usize = 256;
const NACK_DELAY: Duration = Duration::from_millis(10);
const NACK_INTERVAL: Duration = Duration::from_millis(50);
const REPORT_INTERVAL: Duration = Duration::from_secs(1);

struct Missing {
    sequence: u64,
    next: Instant,
    attempts: u8,
}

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
    highest: u64,
    seen: [u64; REORDER_WINDOW],
    received: u64,
    missing: VecDeque<Missing>,
    nack: bool,
    clock_rate: u32,
    previous_arrival: Option<(Instant, u32)>,
    jitter_q4: u64,
    next_report: Option<Instant>,
    prior_report: ReceptionCounts,
    last_sr: Option<(u32, Instant)>,
}

impl ReceiveStream {
    pub(crate) fn missing_bytes(nack: bool) -> Option<usize> {
        std::mem::size_of::<Missing>().checked_mul(if nack { REORDER_WINDOW } else { 0 })
    }

    pub(crate) fn new(clock_rate: u32, nack: bool) -> Self {
        Self {
            base: None,
            highest: 0,
            seen: [u64::MAX; REORDER_WINDOW],
            received: 0,
            missing: VecDeque::with_capacity(if nack { REORDER_WINDOW } else { 0 }),
            nack,
            clock_rate,
            previous_arrival: None,
            jitter_q4: 0,
            next_report: None,
            prior_report: ReceptionCounts::default(),
            last_sr: None,
        }
    }

    pub(crate) fn accept(
        &mut self,
        sequence: u16,
        timestamp: u32,
        arrival: Instant,
        repair: bool,
    ) -> bool {
        let extended = if self.base.is_some() {
            let delta =
                i16::from_be_bytes(sequence.wrapping_sub(self.highest as u16).to_be_bytes());
            let Some(extended) = self.highest.checked_add_signed(i64::from(delta)) else {
                return false;
            };
            extended
        } else {
            u64::from(sequence)
        };
        if self.highest.saturating_sub(extended) >= REORDER_WINDOW as u64 {
            return false;
        }
        let index = usize::from(sequence) % REORDER_WINDOW;
        if self.seen.get(index) == Some(&extended) {
            return false;
        }
        if let Some(slot) = self.seen.get_mut(index) {
            *slot = extended;
        }
        self.missing.retain(|missing| {
            missing.sequence != extended
                && extended.saturating_sub(missing.sequence) < REORDER_WINDOW as u64
        });
        if self.base.is_some() && extended > self.highest && self.nack {
            let first = self
                .highest
                .saturating_add(1)
                .max(extended.saturating_sub(REORDER_WINDOW.saturating_sub(1) as u64));
            for sequence in first..extended {
                if self.missing.len() == REORDER_WINDOW {
                    self.missing.pop_front();
                }
                self.missing.push_back(Missing {
                    sequence,
                    next: arrival.checked_add(NACK_DELAY).unwrap_or(arrival),
                    attempts: 0,
                });
            }
        }
        if !repair && (self.base.is_none() || extended > self.highest) {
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
        self.highest = self.highest.max(extended);
        self.received = self.received.saturating_add(1);
        self.next_report
            .get_or_insert_with(|| arrival.checked_add(REPORT_INTERVAL).unwrap_or(arrival));
        true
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
            .map(|missing| missing.next)
            .chain(self.next_report)
            .min()
    }

    pub(crate) fn poll_control(
        &mut self,
        now: Instant,
        receiver_ssrc: u32,
        source_ssrc: u32,
    ) -> Option<Vec<u8>> {
        if let Some(index) = self.missing.iter().position(|missing| missing.next <= now) {
            let missing = self.missing.get_mut(index)?;
            let sequence = missing.sequence as u16;
            missing.attempts = missing.attempts.saturating_add(1);
            missing.next = now.checked_add(NACK_INTERVAL).unwrap_or(now);
            if missing.attempts >= 5 {
                self.missing.remove(index);
            }
            let mut packet = vec![0x81, 205, 0, 3];
            packet.extend_from_slice(&receiver_ssrc.to_be_bytes());
            packet.extend_from_slice(&source_ssrc.to_be_bytes());
            packet.extend_from_slice(&sequence.to_be_bytes());
            packet.extend_from_slice(&0_u16.to_be_bytes());
            return Some(packet);
        }
        let report = self.take_report(now)?;
        let mut packet = vec![0x81, 201, 0, 7];
        packet.extend_from_slice(&receiver_ssrc.to_be_bytes());
        packet.extend_from_slice(&source_ssrc.to_be_bytes());
        packet.push(report.interval.fraction_lost());
        let [_, high, middle, low] = report.cumulative_lost.to_be_bytes();
        packet.extend_from_slice(&[high, middle, low]);
        packet.extend_from_slice(&report.highest_sequence.to_be_bytes());
        packet.extend_from_slice(&report.jitter.to_be_bytes());
        packet.extend_from_slice(&report.last_sender_report.to_be_bytes());
        packet.extend_from_slice(&report.delay_since_last_sender_report.to_be_bytes());
        Some(packet)
    }

    fn take_report(&mut self, now: Instant) -> Option<ReceiverReport> {
        if self.next_report? > now {
            return None;
        }
        let total = ReceptionCounts {
            expected: self.highest.saturating_sub(self.base?).saturating_add(1),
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
            highest_sequence: self.highest as u32,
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
    use crate::rtcp::RtcpPacketExt;

    #[test]
    fn reorder_repair_and_wrap_share_one_bounded_primary_history() {
        let now = Instant::now();
        let mut stream = ReceiveStream::new(90_000, true);
        assert!(stream.accept(65_534, 0, now, false));
        assert!(stream.accept(1, 3_000, now + Duration::from_millis(33), false));
        assert!(stream.accept(0, 2_000, now + Duration::from_millis(34), false));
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
        assert!(stream.accept(65_535, 1_000, now + Duration::from_millis(51), true));
        assert!(!stream.accept(65_535, 1_000, now + Duration::from_millis(52), false));
        assert!(!stream.accept(1, 3_000, now + Duration::from_millis(52), true));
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
        assert_eq!(block.highest_sequence(), 65_537);
        assert_eq!(block.cumulative_lost(), 0);
        assert_eq!(block.last_sender_report(), 0x000c_3456);
        assert_eq!(block.delay_since_last_sender_report(), 65_536);
    }

    #[test]
    fn gaps_retries_and_ancient_duplicates_remain_bounded() {
        let now = Instant::now();
        let mut stream = ReceiveStream::new(48_000, true);
        assert!(stream.accept(1, 0, now, false));
        assert!(stream.accept(20_000, 0, now, false));
        assert_eq!(stream.missing.len(), REORDER_WINDOW - 1);
        assert_eq!(stream.missing.capacity(), REORDER_WINDOW);
        assert_eq!(
            ReceiveStream::missing_bytes(true).unwrap(),
            stream
                .missing
                .capacity()
                .checked_mul(std::mem::size_of::<Missing>())
                .unwrap()
        );
        let mut plain = ReceiveStream::new(48_000, false);
        assert!(plain.accept(1, 0, now, false));
        assert!(plain.accept(20_000, 0, now, false));
        assert_eq!(plain.missing.capacity(), 0);
        assert_eq!(ReceiveStream::missing_bytes(false), Some(0));
        assert_eq!(stream.missing.front().unwrap().sequence, 19_745);
        assert!(!stream.accept(1, 0, now, false));
        for retry in 0..5 {
            let time = now + NACK_DELAY + NACK_INTERVAL * retry;
            for _ in 1..REORDER_WINDOW {
                assert!(stream.poll_control(time, 9, 7).is_some());
            }
        }
        assert!(stream.missing.is_empty());
        assert!(
            stream
                .poll_control(now + Duration::from_millis(500), 9, 7)
                .is_none()
        );
    }
}
