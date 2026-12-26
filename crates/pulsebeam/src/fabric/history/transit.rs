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
}

impl Transit {
    pub(super) fn observe(
        &mut self,
        now: Instant,
        position: u64,
        timestamp: u32,
        bytes: usize,
    ) -> ImportWindow {
        // Late originals and repairs cannot rewind the arrival clock.
        if self.high.is_some_and(|high| position <= high) {
            return self.phase;
        }
        self.high = Some(position);
        if self.last != Some(timestamp) {
            self.picture(now, timestamp);
            self.last = Some(timestamp);
        }
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.phase
    }

    fn picture(&mut self, now: Instant, timestamp: u32) {
        let since = *self.since.get_or_insert(now);
        let age = now.saturating_duration_since(since);
        match self.phase {
            // Leave room for the next allocator pass and its entry picture.
            ImportWindow::Acquire
                if age >= FABRIC_SAMPLE_WINDOW.saturating_add(Duration::from_millis(500)) =>
            {
                self.phase = ImportWindow::Normal;
            }
            // A downshift can empty the queue without improving the path.
            // Wait for several cost windows before another bounded sample.
            ImportWindow::Restricted(_) if age >= FABRIC_SAMPLE_WINDOW.saturating_mul(3) => {
                self.phase = ImportWindow::Acquire;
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
    fn only_growing_picture_delay_restricts_the_current_import() {
        let mut path = Transit::default();
        let start = Instant::now();
        let at = |ms| start.checked_add(Duration::from_millis(ms)).unwrap();
        let rtp = |ms: u32| (u32::MAX - 4500).wrapping_add(ms.saturating_mul(90));
        use ImportWindow::{Acquire, Restricted};
        assert_eq!(path.observe(start, 1, rtp(0), 1000), Acquire);
        assert_eq!(path.observe(at(120), 2, rtp(100), 1000), Acquire);
        assert_eq!(path.observe(at(140), 3, rtp(100), 1000), Acquire);
        assert_eq!(path.observe(at(170), 4, rtp(150), 1000), Acquire);
        assert_eq!(path.observe(at(190), 2, rtp(100), 5000), Acquire);
        assert_eq!(path.observe(at(250), 5, rtp(200), 1000), Restricted(64_000));
        assert_eq!(
            path.observe(at(4700), 6, rtp(4650), 1000),
            Restricted(64_000)
        );
        assert_eq!(path.observe(at(4750), 7, rtp(4700), 1000), Acquire);
    }
}
