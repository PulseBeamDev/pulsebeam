//! RFC 8083 §§4-5. These limits are independent of the faster per-position
//! CCFB governor. Only authenticated reception blocks can renew a source.
use super::{Association, Original};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trip {
    Feedback,
    ReportTimeout,
    MediaTimeout,
    Congestion,
}

#[derive(Clone, Copy)]
pub(super) struct Intervals {
    pub td: Duration,
    pub receiver: Duration,
    pub regular: Duration,
}
impl Intervals {
    fn timeout(self) -> Duration {
        self.td.max(Duration::from_secs(5)).saturating_mul(3)
    }
    fn media(self, frame: Duration, rtt: Duration) -> u128 {
        frame
            .max(rtt)
            .max(self.receiver)
            .saturating_mul(5)
            .as_nanos()
            .div_ceil(self.receiver.as_nanos())
    }
    fn window(self, frame: Duration, rtt: Duration) -> usize {
        // The relay can shed work every frame (G=1). Only the congestion
        // interval uses the AVPF regular-report floor, not the early RR rate.
        let span = frame
            .max(rtt)
            .saturating_mul(10)
            .max(self.regular.saturating_mul(3))
            .min(self.timeout());
        usize::try_from(span.as_nanos().div_ceil(self.regular.as_nanos())).unwrap_or(usize::MAX)
    }
}

#[derive(Default)]
struct Traffic {
    bytes: u64,
    packets: u32,
}
struct Interval {
    duration: Duration,
    fraction: u8,
    bytes: u64,
}

pub(super) struct Breaker {
    last_send: Instant,
    report: Instant,
    high: Option<u64>,
    sent: u64,
    reports: u128,
    stalled: Duration,
    pub(super) hold: Duration,
    threshold: u128,
    rtt: Option<Duration>,
    frame: Option<(Instant, u32)>,
    ended: bool,
    gaps: VecDeque<(Instant, Duration)>,
    frames: VecDeque<Traffic>,
    required: usize,
    window: VecDeque<Interval>,
    pending: u64,
    intervals: Intervals,
    pub(super) trip: Option<Trip>,
}
impl Breaker {
    pub(super) fn new(now: Instant, intervals: Intervals) -> Self {
        Self {
            last_send: now,
            report: now,
            high: None,
            sent: 0,
            reports: 0,
            stalled: Duration::ZERO,
            hold: Duration::ZERO,
            threshold: 5,
            rtt: None,
            frame: None,
            ended: false,
            gaps: VecDeque::new(),
            frames: VecDeque::new(),
            required: intervals.window(Duration::ZERO, Duration::ZERO),
            window: VecDeque::new(),
            pending: 0,
            intervals,
            trip: None,
        }
    }
    fn frame_interval(&self) -> Duration {
        self.gaps.front().map_or(Duration::ZERO, |g| g.1)
    }
    pub(super) fn stopped(&mut self, now: Instant) -> bool {
        if self.trip.is_some() {
            return true;
        }
        let timeout = self.intervals.timeout();
        if now.saturating_duration_since(self.last_send) >= timeout {
            // No media was offered during the silence. Do not apply old
            // reception intervals to a resumed or sporadic source.
            self.report = now;
            self.pending = 0;
            self.window.clear();
            self.high = None;
            self.reports = 0;
            self.threshold = 5;
        } else if now.saturating_duration_since(self.report) >= timeout {
            self.trip = Some(Trip::ReportTimeout);
            self.hold = timeout;
        }
        self.trip.is_some()
    }
    pub(super) fn sent(&mut self, now: Instant, index: u64, packet: Original<'_>, size: usize) {
        self.sent = index;
        self.last_send = now;
        let bytes = u64::try_from(size).unwrap_or(u64::MAX);
        self.pending = self.pending.saturating_add(bytes);
        if self
            .frame
            .is_none_or(|(_, timestamp)| timestamp != packet.timestamp)
            || self.ended
        {
            if let Some((start, _)) = self.frame {
                let gap = now.saturating_duration_since(start);
                while self.gaps.front().is_some_and(|(at, _)| {
                    now.saturating_duration_since(*at) >= Duration::from_secs(10)
                }) {
                    self.gaps.pop_front();
                }
                while self.gaps.back().is_some_and(|&(_, prior)| prior <= gap) {
                    self.gaps.pop_back();
                }
                // Retain the larger interval if a run of decreasing
                // gaps fills the queue. This can only extend the timeout.
                let gap = if self.gaps.len() >= 256 {
                    self.gaps.pop_back().map_or(gap, |(_, prior)| prior)
                } else {
                    gap
                };
                self.gaps.push_back((now, gap));
            }
            self.frame = Some((now, packet.timestamp));
            if self.frames.len() == 4 {
                self.frames.pop_front();
            }
            self.frames.push_back(Traffic::default());
        }
        self.ended = packet.marker;
        if let Some(frame) = self.frames.back_mut() {
            frame.bytes = frame.bytes.saturating_add(bytes);
            frame.packets = frame.packets.saturating_add(1);
        }
    }
    pub(super) fn receive(
        &mut self,
        now: Instant,
        high: u64,
        fraction: u8,
        sample: Option<Duration>,
        intervals: Intervals,
    ) {
        if self.stopped(now) || self.high.is_some_and(|h| high < h) {
            return;
        }
        let baseline = self.high.is_none();
        let elapsed = now.saturating_duration_since(self.report);
        self.report = now;
        if let Some(value) = sample {
            self.rtt = Some(self.rtt.map_or(value, |prior| {
                prior
                    .saturating_mul(4)
                    .saturating_add(value)
                    .checked_div(5)
                    .unwrap_or(prior)
            }));
        }
        let rtt = self.rtt.unwrap_or_default();
        let frame = self.frame_interval();
        let threshold = intervals.media(frame, rtt);
        if self.high != Some(high) || high == self.sent {
            self.reports = 0;
            self.stalled = Duration::ZERO;
            self.threshold = threshold;
        } else {
            self.threshold = self.threshold.max(threshold);
            self.stalled = self.stalled.saturating_add(elapsed);
            self.reports = self.reports.saturating_add(1);
            if self.reports >= self.threshold {
                self.trip = Some(Trip::MediaTimeout);
                self.hold = self.stalled;
            }
        }
        self.high = Some(high);
        let bytes = std::mem::take(&mut self.pending);
        let count = std::mem::replace(&mut self.required, intervals.window(frame, rtt));
        self.intervals = intervals;
        if baseline || now.saturating_duration_since(self.last_send) > intervals.receiver.max(rtt) {
            self.window.clear();
            return;
        }
        // Td for senders cannot exceed the receiver share interval when
        // the sender split applies. With trr-int=1s the cap is 15 blocks.
        if self.window.len() == 15 {
            self.window.pop_front();
        }
        self.window.push_back(Interval {
            duration: elapsed,
            fraction,
            bytes,
        });
        if self.window.len() >= count && !rtt.is_zero() && self.excessive(count, rtt) {
            self.trip.get_or_insert(Trip::Congestion);
            let measured = self
                .window
                .iter()
                .rev()
                .take(count)
                .fold(Duration::ZERO, |sum, s| sum.saturating_add(s.duration));
            self.hold = self.hold.max(measured);
        }
    }
    fn excessive(&self, count: usize, rtt: Duration) -> bool {
        let mut seconds = 0.0;
        let mut weighted = 0.0;
        let mut bytes = 0.0;
        for sample in self.window.iter().rev().take(count) {
            let span = sample.duration.as_secs_f64();
            seconds += span;
            weighted += span * f64::from(sample.fraction);
            bytes += sample.bytes as f64;
        }
        if seconds <= 0.0 || weighted <= 0.0 {
            return false;
        }
        let loss = weighted / (256.0 * seconds);
        let packets = self
            .frames
            .iter()
            .map(|f| f64::from(f.packets))
            .sum::<f64>();
        let octets = self.frames.iter().map(|f| f.bytes as f64).sum::<f64>();
        // Mathis throughput with b=1. Compare without dividing by RTT.
        bytes * rtt.as_secs_f64() * (2.0 * loss / 3.0).sqrt() * packets > 10.0 * octets * seconds
    }
}
impl Association {
    pub fn take_stops(&mut self) -> std::collections::BTreeMap<u32, (Trip, Duration)> {
        std::mem::take(&mut self.stops)
    }
    pub fn circuit_breaker(&self, ssrc: u32) -> Option<Trip> {
        self.senders.get(&ssrc)?.breaker.trip
    }
    pub(super) fn halted(&mut self, now: Instant, ssrc: u32) -> bool {
        let Some(sender) = self.senders.get_mut(&ssrc) else {
            return false;
        };
        if sender.breaker.trip.is_some() {
            return true;
        }
        if sender.breaker.stopped(now) {
            self.stops
                .insert(ssrc, (Trip::ReportTimeout, sender.breaker.hold));
            return true;
        }
        false
    }
}
