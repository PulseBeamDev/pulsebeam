mod video;

use std::time::Duration;

use crate::bitrate::Bitrate;
use crate::entity::ParticipantId;
use crate::entity::PublicationKey;
use crate::entity::TrackKind;
use crate::keys::TrackHandle;
use crate::log::{LogCtx, plog_trace};
use crate::media::{Mid, Rid};
use crate::participant::downstream::video::START_BANDWIDTH;
use crate::track::Track;
use pulsebeam_runtime::time::Instant;
use slotmap::SecondaryMap;
pub use video::{DownstreamVideo, VideoOutput};

#[derive(Clone)]
pub struct SlotConfig {
    pub media_index: u32,
    pub mid: Mid,
    pub rid: Option<Rid>,
}

#[cfg(test)]
impl Default for SlotConfig {
    fn default() -> Self {
        Self {
            media_index: 0,
            mid: Mid::from("0"),
            rid: None,
        }
    }
}

const BWE_RISE_TIME_CONSTANT: Duration = Duration::from_millis(150);
const BWE_FALL_TIME_CONSTANT: Duration = Duration::from_millis(800);

#[derive(Debug)]
struct BweFilter {
    filtered_bps: f64,
    target_bps: f64,
    last_update: Option<Instant>,
}

impl BweFilter {
    fn new(initial: Bitrate) -> Self {
        Self {
            filtered_bps: initial.as_f64(),
            target_bps: initial.as_f64(),
            last_update: None,
        }
    }

    fn tick(&mut self, now: Instant) {
        self.advance(now, self.target_bps);
    }

    fn update(&mut self, now: Instant, raw: Bitrate) {
        self.target_bps = raw.as_f64();
        self.advance(now, self.target_bps);
    }

    fn advance(&mut self, now: Instant, target_bps: f64) {
        debug_assert!(target_bps.is_finite());
        debug_assert!(target_bps >= 0.0);
        let Some(last_update) = self.last_update else {
            self.last_update = Some(now);
            self.filtered_bps = target_bps;
            return;
        };

        debug_assert!(now >= last_update);
        let elapsed = now.saturating_duration_since(last_update);
        self.last_update = Some(now);
        if target_bps >= self.filtered_bps {
            let alpha = (-elapsed.as_secs_f64() / BWE_RISE_TIME_CONSTANT.as_secs_f64()).exp();
            self.filtered_bps = target_bps + (self.filtered_bps - target_bps) * alpha;
        } else {
            let alpha = (-elapsed.as_secs_f64() / BWE_FALL_TIME_CONSTANT.as_secs_f64()).exp();
            self.filtered_bps = target_bps + (self.filtered_bps - target_bps) * alpha;
        }
        debug_assert!(self.filtered_bps.is_finite());
        debug_assert!(self.filtered_bps >= 0.0);
    }

    fn current(&self) -> Bitrate {
        Bitrate::from(crate::bitrate::saturating_bps(self.filtered_bps))
    }
}

pub struct Downstream {
    ctx: LogCtx,
    pub dirty_allocation: bool,
    pub video: DownstreamVideo,
    catalog: SecondaryMap<TrackHandle, TrackCatalogEntry>,
    available_bandwidth: BweFilter,
    last_desired: Bitrate,
}

#[derive(Clone, Copy)]
pub(crate) struct TrackCatalogEntry {
    pub(crate) participant_id: ParticipantId,
    pub(crate) publication_id: PublicationKey,
    bound: bool,
}

pub type DownstreamAllocator = Downstream;

impl Downstream {
    pub(crate) fn new(ctx: LogCtx) -> Self {
        Self {
            ctx,
            video: DownstreamVideo::new(ctx),
            catalog: SecondaryMap::new(),
            dirty_allocation: false,

            available_bandwidth: BweFilter::new(START_BANDWIDTH),
            last_desired: video::START_BANDWIDTH,
        }
    }

    pub(crate) fn register_candidate(&mut self, key: TrackHandle, track: &Track) -> bool {
        let entry = TrackCatalogEntry {
            participant_id: track.meta().origin,
            publication_id: track.id(),
            bound: false,
        };
        if let Some(previous) = self.catalog.get(key) {
            debug_assert_eq!(previous.publication_id, entry.publication_id);
            debug_assert_eq!(previous.participant_id, entry.participant_id);
            return false;
        }
        let previous = self.catalog.insert(key, entry);
        debug_assert!(previous.is_none(), "a TrackHandle must be installed once");
        true
    }

    pub(crate) fn remove_track_candidate(&mut self, key: TrackHandle) -> Option<TrackCatalogEntry> {
        self.catalog.remove(key)
    }

    pub(crate) fn track_candidate(&self, key: TrackHandle) -> Option<TrackCatalogEntry> {
        self.catalog.get(key).copied()
    }

    pub(crate) fn candidate_binding(&self, track: PublicationKey) -> Option<(TrackHandle, bool)> {
        self.catalog.iter().find_map(|(handle, entry)| {
            (entry.publication_id == track).then_some((handle, entry.bound))
        })
    }

    pub(crate) fn install_track(&mut self, key: TrackHandle, track: Track) {
        if track.kind() == TrackKind::Video || track.described() {
            self.video.install_track(key, track);
            self.dirty_allocation = true;
        }
    }

    pub(crate) fn set_bound(&mut self, key: TrackHandle, publication: PublicationKey, bound: bool) {
        if let Some(entry) = self.catalog.get_mut(key)
            && entry.publication_id == publication
        {
            entry.bound = bound;
        }
    }

    pub(super) fn remove_track(&mut self, publication_id: &PublicationKey) {
        self.dirty_allocation |= self.video.remove_track(publication_id);
    }

    pub fn update_bitrate(&mut self, now: Instant, available_bandwidth: Bitrate) {
        self.available_bandwidth.update(now, available_bandwidth);
        plog_trace!(self.ctx, raw=%available_bandwidth, filtered=%self.available_bandwidth.current(), "downstream bandwidth sample");
        self.dirty_allocation = true;
    }

    pub fn update_allocations<'a>(
        &mut self,
        now: Instant,
        owned_source: impl Fn(VideoOutput, PublicationKey) -> Option<&'a Track>,
    ) -> bool {
        self.available_bandwidth.tick(now);
        self.dirty_allocation = false;
        let (desired, assignments_changed, _) =
            self.video
                .update_allocations(now, self.available_bandwidth.current(), owned_source);
        self.last_desired = desired;
        assignments_changed
    }

    pub(crate) fn desired_bitrate(&self) -> Bitrate {
        self.last_desired
    }
}

#[cfg(test)]
mod tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    fn expected(initial: f64, target: f64, elapsed: Duration, time_constant: Duration) -> f64 {
        let alpha = (-elapsed.as_secs_f64() / time_constant.as_secs_f64()).exp();
        target + (initial - target) * alpha
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 2.0,
            "actual={actual}, expected={expected}"
        );
    }

    #[test]
    fn bwe_filter_rise_uses_each_update_interval_once() {
        let start = Instant::now();
        let initial = 300_000.0;
        let target = 1_300_000.0;
        let mut filter = BweFilter::new(Bitrate::from(crate::bitrate::saturating_bps(initial)));

        filter.update(
            start,
            Bitrate::from(crate::bitrate::saturating_bps(initial)),
        );
        filter.update(
            start + Duration::from_millis(100),
            Bitrate::from(crate::bitrate::saturating_bps(target)),
        );
        filter.update(
            start + Duration::from_millis(200),
            Bitrate::from(crate::bitrate::saturating_bps(target)),
        );

        assert_close(
            filter.current().as_f64(),
            expected(
                initial,
                target,
                Duration::from_millis(200),
                BWE_RISE_TIME_CONSTANT,
            ),
        );
    }

    #[test]
    fn bwe_filter_fall_uses_each_update_interval_once() {
        let start = Instant::now();
        let initial = 2_000_000.0;
        let target = 300_000.0;
        let mut filter = BweFilter::new(Bitrate::from(crate::bitrate::saturating_bps(initial)));

        filter.update(
            start,
            Bitrate::from(crate::bitrate::saturating_bps(initial)),
        );
        filter.update(
            start + Duration::from_millis(100),
            Bitrate::from(crate::bitrate::saturating_bps(target)),
        );
        filter.update(
            start + Duration::from_millis(200),
            Bitrate::from(crate::bitrate::saturating_bps(target)),
        );

        assert_close(
            filter.current().as_f64(),
            expected(
                initial,
                target,
                Duration::from_millis(200),
                BWE_FALL_TIME_CONSTANT,
            ),
        );
    }

    #[test]
    fn bwe_filter_ticks_converge_to_the_latest_sample() {
        let start = Instant::now();
        let initial = 300_000.0;
        let target = 4_200_000.0;
        let mut filter = BweFilter::new(Bitrate::from(crate::bitrate::saturating_bps(initial)));

        filter.update(
            start,
            Bitrate::from(crate::bitrate::saturating_bps(initial)),
        );
        filter.update(
            start + Duration::from_millis(100),
            Bitrate::from(crate::bitrate::saturating_bps(target)),
        );
        for elapsed_ms in (200..=1_000).step_by(100) {
            filter.tick(start + Duration::from_millis(elapsed_ms));
        }

        assert_close(
            filter.current().as_f64(),
            expected(
                initial,
                target,
                Duration::from_millis(1_000),
                BWE_RISE_TIME_CONSTANT,
            ),
        );
    }
}
