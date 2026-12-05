use pulsebeam_runtime::rt::{WorkerOccupancies, WorkerOccupancy};

/// Display-only occupancy of the data workers. Never used to choose a route.
pub(crate) struct LoadMetrics {
    workers: WorkerOccupancies,
    loads: Vec<WorkerLoad>,
}

impl LoadMetrics {
    pub(crate) fn new(workers: WorkerOccupancies) -> Self {
        let loads = workers.iter().map(|_| WorkerLoad::default()).collect();
        Self { workers, loads }
    }

    pub(crate) fn publish(&mut self) {
        let mut peak = 0.0f64;
        let mut total = 0.0;
        for (current, load) in self.workers.iter().zip(&mut self.loads) {
            let smoothed = load.observe(current);
            peak = peak.max(smoothed);
            total += smoothed;
        }
        let mean = total / self.loads.len() as f64;
        let peak_to_mean = if mean > 0.05 { peak / mean } else { 0.0 };
        metrics::gauge!("shard_load_peak").set(peak);
        metrics::gauge!("shard_load_mean").set(mean);
        metrics::gauge!("shard_load_peak_to_mean").set(peak_to_mean);
    }
}

#[derive(Default)]
struct WorkerLoad {
    previous: WorkerOccupancy,
    smoothed: f64,
}

impl WorkerLoad {
    fn observe(&mut self, current: WorkerOccupancy) -> f64 {
        let busy = current.busy.saturating_sub(self.previous.busy);
        let idle = current.idle.saturating_sub(self.previous.idle);
        self.previous = current;
        let window = busy.saturating_add(idle);
        if !window.is_zero() {
            let sample = busy.as_secs_f64() / window.as_secs_f64();
            let alpha = if sample > self.smoothed { 0.8 } else { 0.1 };
            self.smoothed = (sample * alpha) + (self.smoothed * (1.0 - alpha));
        }
        self.smoothed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn load_rises_and_decays_only_on_new_observations() {
        let mut load = WorkerLoad::default();
        let busy = WorkerOccupancy {
            busy: Duration::from_millis(1),
            idle: Duration::ZERO,
        };
        assert_eq!(load.observe(busy), 0.8);
        assert_eq!(load.observe(busy), 0.8);
        let idle = WorkerOccupancy {
            idle: Duration::from_millis(1),
            ..busy
        };
        assert!((load.observe(idle) - 0.72).abs() < f64::EPSILON);
    }
}
