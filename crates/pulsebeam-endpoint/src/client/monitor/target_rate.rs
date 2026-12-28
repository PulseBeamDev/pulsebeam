use super::{MAX_LADDER_TARGETS, RateFilter};
use pulsebeam_runtime::time::{Duration, Instant};

// Fabric has explicit structure and active-mask epochs. Sample those epochs
// promptly while retaining the same asymmetric smoothing for mature rates.
pub const FABRIC_SAMPLE_WINDOW: Duration = Duration::from_millis(1500);

/// Missing eligibility invalidates the window rather than counting it as zero.
#[derive(Debug)]
pub(super) struct TargetRates {
    start: Option<Instant>,
    bytes: [u64; MAX_LADDER_TARGETS],
    pictures: [u64; MAX_LADDER_TARGETS],
    pub(super) fps: [u16; MAX_LADDER_TARGETS],
    filters: [RateFilter; MAX_LADDER_TARGETS],
    pub(super) costs: [u32; MAX_LADDER_TARGETS],
}

impl TargetRates {
    pub(super) fn new() -> Self {
        Self {
            start: None,
            bytes: [0; MAX_LADDER_TARGETS],
            pictures: [0; MAX_LADDER_TARGETS],
            fps: [0; MAX_LADDER_TARGETS],
            filters: std::array::from_fn(|_| RateFilter::new()),
            costs: [0; MAX_LADDER_TARGETS],
        }
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }

    pub(super) fn record_bytes(
        &mut self,
        now: Instant,
        bytes: [u64; MAX_LADDER_TARGETS],
        pictures: [u64; MAX_LADDER_TARGETS],
    ) {
        self.poll(now);
        self.start.get_or_insert(now);
        for (total, bytes) in self.bytes.iter_mut().zip(bytes) {
            *total = total.saturating_add(bytes);
        }
        for (total, pictures) in self.pictures.iter_mut().zip(pictures) {
            *total = total.saturating_add(pictures);
        }
    }

    pub(super) fn poll(&mut self, now: Instant) {
        let Some(start) = self.start else { return };
        let elapsed = now.saturating_duration_since(start);
        if elapsed < FABRIC_SAMPLE_WINDOW {
            return;
        }
        for ((bytes, filter), cost) in self
            .bytes
            .iter_mut()
            .zip(&mut self.filters)
            .zip(&mut self.costs)
        {
            if *bytes == 0 {
                filter.reset();
                *cost = 0;
            } else {
                let rate = *bytes as f64 * 8.0 / elapsed.as_secs_f64();
                filter.update(now, rate);
                *cost = u32::try_from(crate::client::bitrate::saturating_bps(filter.current()))
                    .unwrap_or(u32::MAX);
            }
            *bytes = 0;
        }
        for (fps, pictures) in self.fps.iter_mut().zip(&mut self.pictures) {
            let rate = (*pictures as f64 / elapsed.as_secs_f64()).round();
            *fps = u16::try_from(crate::client::bitrate::saturating_bps(rate)).unwrap_or(u16::MAX);
            *pictures = 0;
        }
        self.start = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_eligible_fragments_not_declared_temporal_fractions() {
        let start = Instant::now();
        let mut rates = TargetRates::new();
        rates.record_bytes(start, [100; 3], [0; 3]);
        rates.record_bytes(start, [100; 3], [1; 3]);
        rates.record_bytes(start, [0, 0, 900], [0, 0, 1]);
        assert_eq!(rates.costs, [0; MAX_LADDER_TARGETS]);
        rates.poll(start + FABRIC_SAMPLE_WINDOW);
        assert_eq!(rates.costs, [1066, 1066, 5866]);
    }

    #[test]
    fn unknown_eligibility_reset_and_empty_windows_cannot_publish_zero_cost() {
        let start = Instant::now();
        let mut rates = TargetRates::new();
        rates.record_bytes(start, [1200; 3], [1; 3]);
        rates.poll(start + FABRIC_SAMPLE_WINDOW);
        assert!(rates.costs.iter().all(|cost| *cost > 0));
        rates.reset();
        assert_eq!(rates.costs, [0; MAX_LADDER_TARGETS]);
        rates.record_bytes(start + FABRIC_SAMPLE_WINDOW, [0, 1200, 1200], [0, 1, 1]);
        rates.poll(start + FABRIC_SAMPLE_WINDOW * 2);
        assert_eq!(rates.costs[0], 0);
        assert!(rates.costs[1] > 0);
        rates.poll(start + FABRIC_SAMPLE_WINDOW * 3);
        assert_eq!(rates.costs, [0; MAX_LADDER_TARGETS]);
    }

    #[test]
    fn packet_byte_overflow_is_saturating() {
        let start = Instant::now();
        let mut rates = TargetRates::new();
        rates.record_bytes(start, [u64::MAX; 3], [1; 3]);
        rates.record_bytes(start, [1; 3], [1; 3]);
        rates.poll(start + FABRIC_SAMPLE_WINDOW);
        assert_eq!(rates.costs, [u32::MAX; MAX_LADDER_TARGETS]);
    }
}
