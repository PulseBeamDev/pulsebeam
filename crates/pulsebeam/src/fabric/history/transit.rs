//! A receiver may narrow its own selection when successive pictures get
//! progressively later. RTP intervals need no common clock origin. This is
//! neither evidence of packet loss nor credit for the sender's circuit breaker.
use crate::{rtp::monitor::FABRIC_SAMPLE_WINDOW, track::ImportWindow};
use pulsebeam_runtime::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Transit {
    high: Option<u64>,
    last: Option<u32>,
    anchor: Option<(Instant, u32)>,
    bytes: u64,
    excess: Option<Duration>,
    phase: ImportWindow,
    since: Option<Instant>,
    priced_since: Option<Instant>,
}

impl Transit {
    pub(super) fn observe(
        &mut self,
        now: Instant,
        position: u64,
        timestamp: u32,
        bytes: usize,
        priced: bool,
    ) -> ImportWindow {
        // Late originals and repairs cannot rewind the arrival clock.
        if self.high.is_some_and(|high| position <= high) {
            return self.phase;
        }
        self.high = Some(position);
        if self.last != Some(timestamp) {
            self.picture(now, timestamp, priced);
            self.last = Some(timestamp);
        }
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.phase
    }

    fn picture(&mut self, now: Instant, timestamp: u32, priced: bool) {
        let since = *self.since.get_or_insert(now);
        let age = now.saturating_duration_since(since);
        let ready = priced
            && now.saturating_duration_since(*self.priced_since.get_or_insert(now))
                >= Duration::from_millis(500);
        if !priced {
            self.priced_since = None;
        }
        match self.phase {
            // A pruned gap can hide activity. Leave the allocator half a
            // second after pricing the recovered epoch, capped at two windows.
            ImportWindow::Acquire
                if age >= FABRIC_SAMPLE_WINDOW.saturating_mul(2)
                    || ready
                        && age
                            >= FABRIC_SAMPLE_WINDOW.saturating_add(Duration::from_millis(500)) =>
            {
                self.phase = ImportWindow::Normal;
                self.since = Some(now);
            }
            // A downshift can empty a congested queue or prune the very
            // targets whose prices are needed to upgrade. Allow another
            // bounded sample after several cost windows in either case.
            ImportWindow::Restricted(_) | ImportWindow::Normal
                if (!priced || matches!(self.phase, ImportWindow::Restricted(_)))
                    && age >= FABRIC_SAMPLE_WINDOW.saturating_mul(3) =>
            {
                self.phase = ImportWindow::Acquire;
                self.priced_since = None;
                self.since = Some(now);
                self.reset(now, timestamp);
                return;
            }
            _ => {}
        }
        let (start, origin) = *self.anchor.get_or_insert((now, timestamp));
        let ticks = timestamp.wrapping_sub(origin);
        let span = now.saturating_duration_since(start);
        let media = Duration::from_micros(u64::from(ticks).saturating_mul(100) / 9);
        if span > Duration::from_secs(1) || media > span {
            self.reset(now, timestamp);
            return;
        }
        let delay = span.saturating_sub(media);
        let previous = self.excess;
        self.excess = (delay >= Duration::from_millis(20) && media >= Duration::from_millis(100))
            .then_some(delay);
        if previous.is_some_and(|last| delay > last) {
            // Halve this publication's observed payload throughput. Keep
            // the lowest target even if it alone exceeds that share.
            let share = u128::from(self.bytes)
                .saturating_mul(4_000_000)
                .checked_div(span.as_micros())
                .unwrap_or(0);
            let bps = u32::try_from(share).unwrap_or(u32::MAX);
            if bps != 0 {
                let limit = match self.phase {
                    ImportWindow::Restricted(current) => current.min(bps),
                    _ => bps,
                };
                self.phase = ImportWindow::Restricted(limit);
                self.since = Some(now);
            }
            self.reset(now, timestamp);
        } else if media >= Duration::from_millis(500) && self.excess.is_none() {
            self.reset(now, timestamp);
        }
    }

    fn reset(&mut self, now: Instant, timestamp: u32) {
        self.anchor = Some((now, timestamp));
        self.bytes = 0;
        self.excess = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pruned_ladder_can_be_sampled_again_after_the_hold() {
        let mut path = Transit::default();
        let start = Instant::now();
        let mut picture = |ms: u32, priced| {
            path.observe(
                start
                    .checked_add(Duration::from_millis(u64::from(ms)))
                    .unwrap(),
                u64::from(ms),
                ms.saturating_mul(90),
                1000,
                priced,
            )
        };
        use ImportWindow::{Acquire, Normal};
        assert_eq!(picture(0, false), Acquire);
        assert_eq!(picture(1500, true), Acquire);
        assert_eq!(picture(2000, true), Normal);
        assert_eq!(picture(6499, false), Normal);
        assert_eq!(picture(6500, true), Normal);
        assert_eq!(picture(6501, false), Acquire);
    }

    #[test]
    fn delayed_pricing_leaves_one_bounded_acquisition_interval() {
        use ImportWindow::{Acquire, Normal};
        for available in [Some(1900), None] {
            let mut path = Transit::default();
            let start = Instant::now();
            let mut sample = |ms: u32| {
                path.observe(
                    start.checked_add(Duration::from_millis(ms.into())).unwrap(),
                    ms.into(),
                    ms * 90,
                    1000,
                    available.is_some_and(|first| ms >= first),
                )
            };
            assert_eq!(sample(0), Acquire);
            assert_eq!(sample(1900), Acquire);
            assert_eq!(sample(2000), Acquire);
            let end = if available.is_some() { 2400 } else { 3000 };
            assert_eq!(sample(end - 1), Acquire);
            assert_eq!(sample(end), Normal);
        }
    }

    #[test]
    fn only_growing_picture_delay_restricts_the_current_import() {
        let mut path = Transit::default();
        let start = Instant::now();
        let at = |ms| start.checked_add(Duration::from_millis(ms)).unwrap();
        let rtp = |ms: u32| (u32::MAX - 4500).wrapping_add(ms.saturating_mul(90));
        use ImportWindow::{Acquire, Restricted};
        assert_eq!(path.observe(start, 1, rtp(0), 1000, true), Acquire);
        assert_eq!(path.observe(at(120), 2, rtp(100), 1000, true), Acquire);
        assert_eq!(path.observe(at(140), 3, rtp(100), 1000, true), Acquire);
        assert_eq!(path.observe(at(170), 4, rtp(150), 1000, true), Acquire);
        assert_eq!(path.observe(at(190), 2, rtp(100), 5000, true), Acquire);
        assert_eq!(
            path.observe(at(250), 5, rtp(200), 1000, true),
            Restricted(64_000)
        );
        assert_eq!(
            path.observe(at(4700), 6, rtp(4650), 1000, true),
            Restricted(64_000)
        );
        assert_eq!(path.observe(at(4750), 7, rtp(4700), 1000, true), Acquire);
    }
}
