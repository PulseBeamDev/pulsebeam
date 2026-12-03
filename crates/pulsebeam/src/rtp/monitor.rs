//! Per-stream bitrate and health measurement.
//!
//! Overflow is explicit here: `#![deny(clippy::arithmetic_side_effects)]`. The
//! numbers this produces are what the allocator spends bandwidth against, so a
//! wrap does not fail — it reports a bitrate that was never observed and the
//! allocator sizes the ladder to it.

use crate::bitrate::Bitrate;
use pulsebeam_runtime::time::Instant;
use std::time::Duration;

use crate::entity::TrackKind;
use crate::rtp::RtpPacket;

mod target_rate;
use target_rate::TargetRates;

const SIMULCAST_LAYER_PAUSE_TIMEOUT: Duration = Duration::from_millis(1000);
const SIMULCAST_LAYER_PAUSE_TIMEOUT_VLA: Duration = Duration::from_secs(10);
const STREAM_DEAD_TIMEOUT: Duration = Duration::from_millis(3000);
const LOSS_MEASUREMENT_WINDOW: Duration = Duration::from_millis(500);
const RATE_RISE_TIME_CONSTANT: Duration = Duration::from_millis(150);
/// Reactive costs smooth brief reductions in the producer's declared rate.
const RATE_FALL_TIME_CONSTANT: Duration = Duration::from_secs(3);
/// Stable costs keep allocation and aggregate demand from chasing brief
/// reductions in the producer's declared rate.
const STABLE_RATE_FALL_TIME_CONSTANT: Duration = Duration::from_secs(30);
// An eligibility signal, not a per-packet alarm: small 500ms windows on a
// lossy WAN regularly contain one late/missing packet, and treating those
// as health transitions causes false layer churn and PLI storms.
const VIDEO_BAD_LOSS_THRESHOLD: f64 = 0.12;
const VIDEO_SEVERE_LOSS_THRESHOLD: f64 = 0.30;
const VIDEO_EXCELLENT_TO_GOOD_THRESHOLD: f64 = 0.05;
const VIDEO_BAD_TO_GOOD_THRESHOLD: f64 = 0.02;
// Durations, not packet-count thresholds, so a 5fps screen share and a
// 60fps camera both need persistent evidence, not one unlucky interval.
const VIDEO_DEGRADE_CONFIRMATION: Duration = Duration::from_secs(2);
const VIDEO_BAD_CONFIRMATION: Duration = Duration::from_secs(3);
const VIDEO_SEVERE_CONFIRMATION: Duration = Duration::from_secs(1);
const VIDEO_RECOVERY_CONFIRMATION: Duration = Duration::from_secs(3);
// Time-based so a single lost low-fps frame can't combine with another
// loss many seconds later, without imposing a packet-rate cutoff.
const VIDEO_EVIDENCE_MAX_GAP: Duration = Duration::from_secs(2);
// There's no jitter buffer: a packet that lands one window late is
// indistinguishable from a genuinely lost one, so `interval_loss` is exact
// only in how many packets it counts, not in what happened to them. With
// few expected packets that exactness doesn't help — a screen share at
// 2-5 fps can see just 1-2 packets per 500 ms window, so a single
// late/lost one swings interval_loss by 50-100%. Keep extending the
// window until it has gathered enough samples to be meaningful, capped so
// a persistently very-low-rate stream still gets evaluated eventually.
const MIN_LOSS_EVIDENCE_PACKETS: u64 = 5;
const MAX_LOSS_MEASUREMENT_WINDOW: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct RateFilter {
    filtered_bps: f64,
    last_update: Option<Instant>,
    rise_tau: f64,
    fall_tau: f64,
}

impl RateFilter {
    fn new() -> Self {
        Self::with_taus(RATE_RISE_TIME_CONSTANT, RATE_FALL_TIME_CONSTANT)
    }

    fn with_taus(rise: Duration, fall: Duration) -> Self {
        Self {
            filtered_bps: 0.0,
            last_update: None,
            rise_tau: rise.as_secs_f64(),
            fall_tau: fall.as_secs_f64(),
        }
    }

    fn update(&mut self, now: Instant, raw_bps: f64) {
        let Some(last) = self.last_update.replace(now) else {
            self.filtered_bps = raw_bps;
            return;
        };
        let elapsed = now.saturating_duration_since(last).as_secs_f64();
        let tau = if raw_bps >= self.filtered_bps {
            self.rise_tau
        } else {
            self.fall_tau
        };
        let alpha = (-elapsed / tau).exp();
        self.filtered_bps = raw_bps + (self.filtered_bps - raw_bps) * alpha;
    }

    fn reset(&mut self) {
        self.filtered_bps = 0.0;
        self.last_update = None;
    }

    fn current(&self) -> f64 {
        self.filtered_bps
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum StreamQuality {
    Bad = 0,
    Good = 1,
    Excellent = 2,
}

/// One encoding's measurements, as a value.
///
/// Deliberately plain and `Copy`. This was an `Arc` of eight atomics shared
/// between the publisher's shard and every subscriber's, which was wrong twice
/// over: the refcount crossed cores on a per-packet path, and eight independent
/// atomic reads never formed a consistent view — an allocation pass could see
/// `decode_targets` from a new Dependency Descriptor structure alongside a
/// `decode_target_kbps` ladder from the previous one, and cost a rung that did
/// not exist. See `crates/pulsebeam/docs/thread-per-core.md`.
///
/// A snapshot is produced whole by the shard that measures, and travels to the
/// shards that consume it. One value is one coherent view by construction, and
/// it works unchanged when the consumer is on another node, where there is no
/// memory to share.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamStats {
    pub inactive: bool,
    pub healthy: bool,
    /// Reactive rate estimate (bps).
    pub bitrate_bps: u32,
    /// Slow-decay rate estimate (bps), never below `bitrate_bps`.
    pub stable_bitrate_bps: u32,
    pub height: u32,
    /// Zero until dimensions are reported; `height` may be a quality hint.
    pub observed_height: u32,
    pub quality: StreamQuality,
    /// Decode targets the encoding advertises (>= 1). `1` means no scalability
    /// structure has been seen, so the encoding is one indivisible rung.
    pub decode_targets: u8,
    /// Resolution of each decode target when the dependency structure makes it
    /// unambiguous. Unknown targets have height zero and cannot satisfy a floor.
    pub decode_target_heights: [u16; MAX_LADDER_TARGETS],
    pub temporal_only: bool,
    /// Number of temporal entries declared by the sender's VLA; zero is unknown.
    /// Only bounds selectable DD targets for a temporal-only structure.
    pub temporal_ladder_count: u8,
    /// Cumulative bitrate (kbps) per decode target, from the sender's
    /// per-temporal Video Layers Allocation. `0` = not declared.
    pub decode_target_kbps: [u32; MAX_LADDER_TARGETS],
    /// Mature normalized-payload costs; zero retains the declared fallback.
    pub measured_decode_target_bps: [u32; MAX_LADDER_TARGETS],
    /// Full frame rate (fps) from VLA. `0` = unknown.
    pub full_fps: u32,
    pub(crate) spatial_dd: bool,
    pub(crate) spatial_ladder: Option<MeasuredTargetLadder>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MeasuredTargetLadder {
    pub(crate) context: pulsebeam_fabric::media::dependency::DecodeTargetRateContext,
    pub(crate) through: u64,
    pub(crate) heights: [u16; MAX_LADDER_TARGETS],
    pub(crate) payload_bps: [u32; MAX_LADDER_TARGETS],
    pub(crate) fps: [u16; MAX_LADDER_TARGETS],
}

impl MeasuredTargetLadder {
    pub(crate) fn target(&self, index: usize) -> Option<(u16, u16, u32)> {
        Some((
            *self.heights.get(index)?,
            *self.fps.get(index)?,
            *self.payload_bps.get(index)?,
        ))
    }

    pub(crate) fn valid(self) -> bool {
        self.context.structure_origin <= self.through
            && self.context.active_targets != 0
            && self.context.active_targets >> MAX_LADDER_TARGETS == 0
            && self
                .heights
                .into_iter()
                .zip(self.payload_bps)
                .zip(self.fps)
                .enumerate()
                .all(|(target, ((height, bps), fps))| {
                    if self.context.active_targets & (1 << target) != 0 {
                        height != 0 && bps != 0
                    } else {
                        height == 0 && bps == 0 && fps == 0
                    }
                })
    }
}

impl Default for StreamStats {
    fn default() -> Self {
        Self::new(true, 0, 0)
    }
}

impl StreamStats {
    pub fn new(inactive: bool, bitrate_bps: u64, height: u32) -> Self {
        let bps = u32::try_from(bitrate_bps).unwrap_or(u32::MAX);
        Self {
            inactive,
            healthy: !inactive,
            bitrate_bps: bps,
            stable_bitrate_bps: bps,
            height,
            observed_height: 0,
            quality: StreamQuality::Good,
            decode_targets: 1,
            decode_target_heights: [0; MAX_LADDER_TARGETS],
            temporal_only: false,
            temporal_ladder_count: 0,
            decode_target_kbps: [0; MAX_LADDER_TARGETS],
            measured_decode_target_bps: [0; MAX_LADDER_TARGETS],
            full_fps: 0,
            spatial_dd: false,
            spatial_ladder: None,
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy
    }

    pub fn is_inactive(&self) -> bool {
        self.inactive
    }

    pub fn bitrate_bps(&self) -> f64 {
        f64::from(self.bitrate_bps)
    }

    pub fn stable_bitrate_bps(&self) -> f64 {
        f64::from(self.stable_bitrate_bps)
    }

    /// Both rate signals. Kept as one call because they must be read together;
    /// as a value that is now guaranteed rather than arranged.
    pub fn bitrates_snapshot(&self) -> (f64, f64) {
        (self.bitrate_bps(), self.stable_bitrate_bps())
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn quality(&self) -> StreamQuality {
        self.quality
    }

    /// Selectable target count (>= 1), not merely DD structure capacity.
    pub fn decode_target_count(&self) -> u8 {
        let advertised = self.decode_targets.max(1);
        if self.temporal_only && self.temporal_ladder_count > 0 {
            // Native H264 advertises the maximum generic temporal structure
            // even for T1. A nonempty sender VLA bounds its actual temporal
            // ladder; unused structure slots are not cheaper forwarding rungs.
            advertised.min(self.temporal_ladder_count)
        } else {
            advertised
        }
    }

    /// Measured partial-target payload cost, falling back to the declared cost.
    /// Full-rate cost remains declared: it is the denominator used to scale
    /// partial costs against the stable full-encoding estimate.
    pub fn decode_target_bps(&self, dt: usize) -> u64 {
        if dt.saturating_add(1) < usize::from(self.decode_target_count())
            && let Some(measured) = self.measured_decode_target_bps.get(dt)
            && *measured > 0
        {
            return u64::from(*measured);
        }
        self.decode_target_kbps
            .get(dt)
            .map(|kbps| u64::from(*kbps).saturating_mul(1000))
            .unwrap_or(0)
    }

    pub fn full_fps(&self) -> u32 {
        self.full_fps
    }

    /// Whether the last loss classification is good enough that the encoding
    /// would be worth trying again on the next keyframe.
    ///
    /// Says nothing about whether it is currently active: a pause must not by
    /// itself disqualify a layer, which is the property the oscillation tests
    /// pin.
    #[cfg(test)]
    pub fn is_activation_candidate(&self) -> bool {
        self.quality != StreamQuality::Bad
    }

    /// Test builder. Plain field writes; kept as a builder only so existing
    /// call sites read the same.
    #[cfg(test)]
    pub fn update_for_test(&mut self) -> &mut Self {
        self
    }

    #[cfg(test)]
    pub fn bitrate(&mut self, bps: u64) -> &mut Self {
        let v = u32::try_from(bps).unwrap_or(u32::MAX);
        self.bitrate_bps = v;
        self.stable_bitrate_bps = v;
        self
    }

    #[cfg(test)]
    pub fn stable_bitrate(&mut self, bps: u64) -> &mut Self {
        self.stable_bitrate_bps = u32::try_from(bps).unwrap_or(u32::MAX);
        self
    }

    #[cfg(test)]
    pub fn set_height(&mut self, height: u32) -> &mut Self {
        self.height = height;
        self.observed_height = height;
        self
    }

    #[cfg(test)]
    pub fn set_quality(&mut self, q: StreamQuality) -> &mut Self {
        self.quality = q;
        self.healthy = q != StreamQuality::Bad && !self.inactive;
        self
    }

    #[cfg(test)]
    pub fn set_inactive(&mut self, val: bool) -> &mut Self {
        self.inactive = val;
        self.healthy = !val;
        self
    }

    #[cfg(test)]
    pub fn set_decode_target_count(&mut self, count: u8) -> &mut Self {
        self.decode_targets = count.max(1);
        self
    }

    /// Replace the ladder wholesale.
    ///
    /// Every rung is written, including ones the sender did not declare: a
    /// `zip` would leave the tail holding the previous allocation's values, so
    /// a stream dropping from three temporal layers to one would keep costing
    /// rungs it no longer has.
    pub fn set_temporal_ladder(&mut self, cumulative_kbps: &[u64], full_fps: u32) {
        self.temporal_ladder_count = u8::try_from(cumulative_kbps.len()).unwrap_or(u8::MAX);
        for (i, slot) in self.decode_target_kbps.iter_mut().enumerate() {
            *slot = u32::try_from(cumulative_kbps.get(i).copied().unwrap_or(0)).unwrap_or(u32::MAX);
        }
        self.full_fps = full_fps;
    }
}

/// Decode-target rungs the allocator ladder tracks per encoding (L1T3 tops out
/// at three temporal targets).
pub use pulsebeam_fabric::media::dependency::MAX_LADDER_TARGETS;

#[derive(Debug)]
pub struct StreamMonitor {
    stats: StreamStats,
    nominal_bitrate_bps: u64,
    declared_target_bps: u64,
    vla_inactive: bool,

    stream_id: String,
    kind: TrackKind, // distinguish Audio/Video for scoring

    window_start_ts: Instant,
    window_start_seq: u64,
    window_highest_seq: Option<u64>,
    window_actual_packets: u64,
    smoothed_loss_ratio: f64,
    last_packet_at: Instant,
    bwe: BitrateEstimate,

    cost_filter: RateFilter,
    stable_filter: RateFilter,
    target_rates: TargetRates,
    fabric_target_context: Option<(
        Option<pulsebeam_fabric::media::dependency::DecodeTargetRateContext>,
        u64,
    )>,

    current_quality: StreamQuality,
    quality_transition_since: Option<Instant>,
    quality_transition_target: Option<StreamQuality>,
    quality_transition_last_evidence: Option<Instant>,
}

impl StreamMonitor {
    pub fn new(kind: TrackKind, stream_id: String, stats: StreamStats) -> Self {
        let now = Instant::now();
        let nominal_bitrate_bps = crate::bitrate::saturating_bps(stats.bitrate_bps());
        // Audio has no simulcast layer to select between, so there's nothing
        // for a loss-driven quality signal to act on yet; stubbed Excellent
        // rather than run the (currently video-only) hysteresis machinery
        // against it. See `poll`.
        let current_quality = match kind {
            TrackKind::Audio => StreamQuality::Excellent,
            TrackKind::Video | TrackKind::Data => StreamQuality::Good,
        };
        let mut stats = stats;
        stats.quality = current_quality;
        stats.measured_decode_target_bps = [0; MAX_LADDER_TARGETS];
        Self {
            stream_id,
            kind,
            stats,
            nominal_bitrate_bps,
            declared_target_bps: 0,
            vla_inactive: false,
            last_packet_at: now,
            window_start_ts: now,
            window_start_seq: 0,
            window_highest_seq: None,
            window_actual_packets: 0,
            smoothed_loss_ratio: 0.0,
            bwe: BitrateEstimate::new(),
            cost_filter: RateFilter::new(),
            target_rates: TargetRates::new(),
            fabric_target_context: None,
            stable_filter: RateFilter::with_taus(
                RATE_RISE_TIME_CONSTANT,
                STABLE_RATE_FALL_TIME_CONSTANT,
            ),
            current_quality,
            quality_transition_since: None,
            quality_transition_target: None,
            quality_transition_last_evidence: None,
        }
    }

    pub fn process_packet(&mut self, packet: &RtpPacket) {
        self.process_transport_packet(packet);
        self.record_target_cost(packet);
    }

    pub(crate) fn process_transport_packet(&mut self, packet: &RtpPacket) {
        self.observe_primary(packet.arrival_ts, *packet.seq_no, packet.payload.len());
    }

    pub(crate) fn observe_primary(&mut self, arrival: Instant, seq: u64, payload_len: usize) {
        let was_inactive = self.stats.is_inactive();
        let may_activate = !self.vla_inactive;
        self.last_packet_at = arrival;
        if may_activate {
            if was_inactive {
                let activation_bitrate = if self.declared_target_bps > 0 {
                    self.declared_target_bps
                } else {
                    self.nominal_bitrate_bps
                };
                if activation_bitrate > 0 {
                    let bps = u32::try_from(activation_bitrate).unwrap_or(u32::MAX);
                    self.stats.bitrate_bps = bps;
                    self.stats.stable_bitrate_bps = bps;
                    debug_assert_ne!(self.stats.bitrate_bps, 0);
                }
            }
            self.stats.inactive = false;
            self.publish_health();
        }
        self.bwe.record(arrival, payload_len);

        if was_inactive && may_activate {
            self.window_highest_seq = None;
            self.window_start_seq = 0;
            self.window_actual_packets = 0;
            self.window_start_ts = arrival;
        }

        if self.window_highest_seq.is_none() {
            self.window_highest_seq = Some(seq);
            self.window_start_seq = seq;
            self.window_start_ts = arrival;
        } else if seq > self.window_highest_seq.unwrap_or(0) {
            self.window_highest_seq = Some(seq);
        }
        if seq >= self.window_start_seq {
            self.window_actual_packets = self.window_actual_packets.saturating_add(1);
        }
    }

    pub(crate) fn restart_loss_window(&mut self, now: Instant) {
        self.window_highest_seq = None;
        self.window_start_seq = 0;
        self.window_actual_packets = 0;
        self.window_start_ts = now;
        self.quality_transition_since = None;
        self.quality_transition_target = None;
        self.quality_transition_last_evidence = None;
    }

    fn record_target_cost(&mut self, packet: &RtpPacket) {
        if self.vla_inactive || packet.payload.is_empty() {
            return;
        }
        let count = usize::from(self.stats.decode_target_count());
        if !(2..=MAX_LADDER_TARGETS).contains(&count) {
            return;
        }
        if let Some(dd) = packet.ext_vals.dependency_descriptor()
            && dd.frame_dependencies.dtis.len() >= count
        {
            let eligible = std::array::from_fn(|dt| {
                dt < count && (dt.saturating_add(1) == count || dd.is_in_decode_target(dt))
            });
            self.target_rates.record(
                packet.arrival_ts,
                u64::try_from(packet.payload.len()).unwrap_or(u64::MAX),
                eligible,
            );
            self.stats.measured_decode_target_bps = self.target_rates.costs;
        } else {
            self.reset_target_rates();
        }
    }

    pub(crate) fn measure_fabric_targets(
        &mut self,
        now: Instant,
        sample: pulsebeam_fabric::media::dependency::DecodeTargetSample,
    ) -> bool {
        use pulsebeam_fabric::media::dependency::DecodeTargetSample;
        if self.vla_inactive || self.stats.decode_target_count() < 2 {
            return false;
        }
        match sample {
            DecodeTargetSample::None => false,
            DecodeTargetSample::Unknown { through } => {
                if self
                    .fabric_target_context
                    .is_some_and(|(_, previous)| through <= previous)
                {
                    return false;
                }
                self.fabric_target_context = Some((None, through));
                self.reset_target_rates();
                true
            }
            DecodeTargetSample::Measured {
                context,
                through,
                bytes,
                pictures,
            } => {
                let changed = self
                    .fabric_target_context
                    .is_none_or(|(previous, _)| previous != Some(context));
                if self
                    .fabric_target_context
                    .is_none_or(|(_, previous)| through > previous)
                {
                    if changed {
                        self.reset_target_rates();
                    }
                    self.fabric_target_context = Some((Some(context), through));
                } else if changed {
                    return false;
                }
                self.target_rates.record_bytes(now, bytes, Some(pictures));
                self.stats.measured_decode_target_bps = self.target_rates.costs;
                changed
            }
        }
    }

    pub(crate) fn measured_spatial_ladder(&self) -> Option<MeasuredTargetLadder> {
        let (context, through) = self.fabric_target_context?;
        let context = context?;
        let stats = self.stats;
        let count = usize::from(stats.decode_target_count());
        if stats.inactive
            || !stats.healthy
            || stats.temporal_only
            || !(2..=MAX_LADDER_TARGETS).contains(&count)
            || context.active_targets == 0
            || context.active_targets >> count != 0
        {
            return None;
        }
        let mut heights = [0; MAX_LADDER_TARGETS];
        let mut payload_bps = [0; MAX_LADDER_TARGETS];
        let mut fps = [0; MAX_LADDER_TARGETS];
        for (target, ((height, bps), fps)) in heights
            .iter_mut()
            .zip(&mut payload_bps)
            .zip(&mut fps)
            .take(count)
            .enumerate()
        {
            if context.active_targets & (1 << target) == 0 {
                continue;
            }
            *height = *stats.decode_target_heights.get(target)?;
            *bps = *stats.measured_decode_target_bps.get(target)?;
            *fps = *self.target_rates.fps.get(target)?;
            if *height == 0 || *bps == 0 {
                return None;
            }
        }
        Some(MeasuredTargetLadder {
            context,
            through,
            heights,
            payload_bps,
            fps,
        })
    }

    /// This encoding's measurements, as one coherent value.
    pub fn stats(&self) -> StreamStats {
        StreamStats {
            spatial_ladder: self.measured_spatial_ladder(),
            ..self.stats
        }
    }

    pub(crate) fn apply_stream_facts(&mut self, facts: crate::rtp::normalize::StreamFacts) {
        if let Some(count) = facts.decode_targets {
            self.set_decode_target_count(count);
        }
        if let Some(heights) = facts.decode_target_heights {
            self.set_decode_target_heights(heights);
        }
        if let Some(temporal_only) = facts.temporal_only {
            self.set_temporal_only(temporal_only);
        }
    }

    /// Record the decode-target count a scalable keyframe's structure taught.
    pub fn set_decode_target_count(&mut self, count: u8) {
        if self.stats.decode_targets != count.max(1) {
            self.reset_target_rates();
        }
        self.stats.decode_targets = count.max(1);
    }

    pub fn set_decode_target_heights(&mut self, heights: [u16; MAX_LADDER_TARGETS]) {
        if self.stats.decode_target_heights != heights {
            self.reset_target_rates();
        }
        self.stats.decode_target_heights = heights;
    }

    pub fn set_temporal_only(&mut self, temporal_only: bool) {
        if self.stats.temporal_only != temporal_only {
            self.reset_target_rates();
        }
        self.stats.temporal_only = temporal_only;
    }

    fn reset_target_rates(&mut self) {
        self.target_rates.reset();
        self.stats.measured_decode_target_bps = [0; MAX_LADDER_TARGETS];
    }

    /// Record the sender's per-temporal cumulative bitrates and full frame rate
    /// from a Video Layers Allocation.
    pub fn set_temporal_ladder(&mut self, cumulative_kbps: &[u64], full_fps: u32) {
        let old = self.stats.decode_target_count();
        self.stats.set_temporal_ladder(cumulative_kbps, full_fps);
        if self.stats.decode_target_count() != old {
            self.reset_target_rates();
        }
    }

    /// Whether this encoding has produced a packet recently enough to count as a
    /// live sibling for another encoding's pause decision.
    ///
    /// This reads packet arrivals rather than the published `inactive` flag on
    /// purpose: `poll` is what writes that flag, so a sibling gate derived from
    /// it feeds this call's own output back into its input.
    pub fn has_recent_packets(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_packet_at) <= SIMULCAST_LAYER_PAUSE_TIMEOUT
    }

    fn publish_health(&mut self) {
        let healthy = !self.stats.inactive && self.current_quality != StreamQuality::Bad;
        self.stats.healthy = healthy;
        self.stats.quality = self.current_quality;
    }

    fn publish_inactive(&mut self) {
        self.reset_target_rates();
        self.stats.healthy = false;
        self.stats.inactive = true;
        self.stats.bitrate_bps = 0;
        self.stats.stable_bitrate_bps = 0;
        self.stable_filter.reset();
        debug_assert!(self.stats.inactive);
        debug_assert!(!self.stats.healthy);
        debug_assert_eq!(self.stats.bitrate_bps, 0);
    }

    pub fn apply_vla(&mut self, target_bps: u64, height: Option<u32>) -> bool {
        let first_declaration = self.declared_target_bps == 0 && target_bps > 0;
        self.declared_target_bps = target_bps;
        self.vla_inactive = target_bps == 0;
        if let Some(height) = height {
            debug_assert_ne!(height, 0);
            self.stats.height = height;
            self.stats.observed_height = height;
        }
        if self.vla_inactive {
            self.publish_inactive();
        }
        first_declaration
    }

    pub fn poll(&mut self, now: Instant, is_any_sibling_active: bool) {
        self.bwe.poll(now);
        // Unified raw target: prefer the VLA-declared target (set by apply_vla in
        // track.rs) because it reflects the encoder's committed rate and is therefore
        // more stable than instantaneous byte measurements. Fall back to the measured
        // tick rate when no VLA is present.
        let declared = self.declared_target_bps;
        let raw_bps = if declared > 0 {
            declared as f64
        } else {
            self.bwe.tick_bps()
        };
        let raw_with_floor = if declared > 0 {
            raw_bps
        } else {
            raw_bps.max(self.nominal_bitrate_bps as f64)
        };

        self.cost_filter.update(now, raw_with_floor);
        self.stable_filter.update(now, raw_with_floor);

        // Invariant: the stable cost is never below the reactive one. The stable
        // filter rises slowly, so during a genuine rate increase it can momentarily
        // sit below the measured rate; allocating against a stable cost that
        // under-reports what the stream actually sends would admit a layer and then
        // shed it the moment the reactive number caught up. Clamping keeps the
        // stable cost a safe conservative envelope.
        let reactive = self.cost_filter.current();
        let stable = self.stable_filter.current().max(reactive);

        // Both signals move together. They are fields of one value now, so that
        // is structural rather than something the packing arranged.
        self.stats.bitrate_bps =
            u32::try_from(crate::bitrate::saturating_bps(reactive)).unwrap_or(u32::MAX);
        self.stats.stable_bitrate_bps =
            u32::try_from(crate::bitrate::saturating_bps(stable)).unwrap_or(u32::MAX);
        // Step A: Inactivity & Flap Prevention
        let time_since_last_packet = now.saturating_duration_since(self.last_packet_at);
        let was_inactive = self.stats.is_inactive();

        // The sender's Video Layers Allocation can declare this layer inactive,
        // which lets us deactivate it at once instead of waiting out the packet
        // timeout. Unlike the timeout path this doesn't require a live sibling —
        // an explicit "off" from the sender is authoritative even for a solo layer.
        let vla_active = self.declared_target_bps > 0;
        let pause_timeout = if vla_active {
            SIMULCAST_LAYER_PAUSE_TIMEOUT_VLA
        } else {
            SIMULCAST_LAYER_PAUSE_TIMEOUT
        };
        let timed_out = time_since_last_packet > pause_timeout && is_any_sibling_active;
        if timed_out || self.vla_inactive {
            self.publish_inactive();
            if !was_inactive {
                tracing::debug!(
                    stream_id = %self.stream_id,
                    reason = if self.vla_inactive { "sender declared it off" } else { "silent while a sibling kept sending" },
                    "Simulcast layer paused; retaining its last loss classification for keyframe-gated reactivation"
                );
                self.quality_transition_since = None;
                self.quality_transition_target = None;
                self.quality_transition_last_evidence = None;
                self.cost_filter.reset();
                self.stable_filter.reset();
            }
            return;
        }

        let dead_timeout = if vla_active {
            SIMULCAST_LAYER_PAUSE_TIMEOUT_VLA
        } else {
            STREAM_DEAD_TIMEOUT
        };
        if time_since_last_packet > dead_timeout {
            self.publish_inactive();
            if !was_inactive {
                self.reset(now);
            }
            return;
        }

        self.stats.inactive = false;
        self.publish_health();
        self.target_rates
            .poll_with_source(now, self.fabric_target_context.is_some());
        self.stats.measured_decode_target_bps = self.target_rates.costs;

        // Resuming from any form of inactivity: reset the measurement window so that
        // stale seq numbers don't produce a phantom loss spike on the first window.
        if was_inactive {
            self.window_highest_seq = None;
            self.window_start_seq = 0;
            self.window_actual_packets = 0;
            self.window_start_ts = now;
        }

        // Step B: Windowed Packet Loss Calculation. Audio has no simulcast
        // layer for a loss signal to act on yet, so it's stubbed Excellent
        // at construction and never evaluated here — see `new`.
        if self.kind != TrackKind::Video {
            return;
        }

        let window_elapsed = now.saturating_duration_since(self.window_start_ts);
        let expected = self
            .window_highest_seq
            .unwrap_or(0)
            .saturating_sub(self.window_start_seq);
        // Keep extending the window past LOSS_MEASUREMENT_WINDOW until
        // enough packets have been seen to make interval_loss meaningful,
        // capped by MAX_LOSS_MEASUREMENT_WINDOW. See that constant's doc
        // comment.
        let window_ready = window_elapsed >= LOSS_MEASUREMENT_WINDOW
            && (expected >= MIN_LOSS_EVIDENCE_PACKETS
                || window_elapsed >= MAX_LOSS_MEASUREMENT_WINDOW);

        if window_ready {
            let actual = self.window_actual_packets;

            if expected > 0 {
                let interval_loss = expected.saturating_sub(actual) as f64 / expected as f64;
                let alpha = if interval_loss > self.smoothed_loss_ratio {
                    0.50
                } else {
                    0.20
                };
                self.smoothed_loss_ratio =
                    (self.smoothed_loss_ratio * (1.0 - alpha)) + (interval_loss * alpha);

                self.evaluate_quality_hysteresis(now, interval_loss, expected, actual);
            }

            self.window_start_ts = now;
            self.window_actual_packets = 0;
            if let Some(highest) = self.window_highest_seq {
                self.window_start_seq = highest;
            }
        }
    }

    fn evaluate_quality_hysteresis(
        &mut self,
        now: Instant,
        interval_loss: f64,
        expected: u64,
        actual: u64,
    ) {
        // Only Bad makes a layer ineligible; don't let one 500ms loss
        // window withdraw it. Severe loss still acts immediately. Video
        // only — audio is stubbed Excellent in `new` and never reaches
        // here (see `poll`'s Step B kind gate).
        debug_assert_eq!(self.kind, TrackKind::Video);
        let new_quality = match self.current_quality {
            StreamQuality::Bad => {
                if self.smoothed_loss_ratio <= VIDEO_BAD_TO_GOOD_THRESHOLD {
                    StreamQuality::Good
                } else {
                    StreamQuality::Bad
                }
            }
            StreamQuality::Good => {
                if self.smoothed_loss_ratio >= VIDEO_BAD_LOSS_THRESHOLD
                    || interval_loss >= VIDEO_SEVERE_LOSS_THRESHOLD
                {
                    StreamQuality::Bad
                } else if self.smoothed_loss_ratio <= 0.005 {
                    StreamQuality::Excellent
                } else {
                    StreamQuality::Good
                }
            }
            StreamQuality::Excellent => {
                if self.smoothed_loss_ratio >= VIDEO_BAD_LOSS_THRESHOLD
                    || interval_loss >= VIDEO_SEVERE_LOSS_THRESHOLD
                {
                    StreamQuality::Bad
                } else if self.smoothed_loss_ratio >= VIDEO_EXCELLENT_TO_GOOD_THRESHOLD {
                    StreamQuality::Good
                } else {
                    StreamQuality::Excellent
                }
            }
        };

        if new_quality != self.current_quality {
            let confirmation = if new_quality > self.current_quality {
                VIDEO_RECOVERY_CONFIRMATION
            } else if interval_loss >= VIDEO_SEVERE_LOSS_THRESHOLD {
                VIDEO_SEVERE_CONFIRMATION
            } else if new_quality == StreamQuality::Bad {
                VIDEO_BAD_CONFIRMATION
            } else {
                VIDEO_DEGRADE_CONFIRMATION
            };
            // Evidence only accumulates while it supports the *same* target.
            // Otherwise alternating loss windows could accidentally combine
            // into a transition even though neither condition persisted.
            if self.quality_transition_target != Some(new_quality)
                || self
                    .quality_transition_last_evidence
                    .is_none_or(|last| now.saturating_duration_since(last) > VIDEO_EVIDENCE_MAX_GAP)
            {
                self.quality_transition_target = Some(new_quality);
                self.quality_transition_since = Some(now);
            }
            self.quality_transition_last_evidence = Some(now);
            let since = self.quality_transition_since.unwrap_or(now);
            if now.saturating_duration_since(since) < confirmation {
                return;
            }
        } else {
            self.quality_transition_since = None;
            self.quality_transition_target = None;
            self.quality_transition_last_evidence = None;
        }

        if new_quality != self.current_quality {
            tracing::info!(
                stream_id = %self.stream_id,
                "Stream quality transition: {:?} -> {:?} (smoothed_loss_ratio: {:.2}%, interval_loss: {:.2}%, expected: {}, actual: {}, bitrate: {})",
                self.current_quality,
                new_quality,
                self.smoothed_loss_ratio * 100.0,
                interval_loss * 100.0,
                expected,
                actual,
                Bitrate::from(self.nominal_bitrate_bps),
            );
            self.current_quality = new_quality;
            self.quality_transition_since = None;
            self.quality_transition_target = None;
            self.quality_transition_last_evidence = None;
            self.stats.quality = new_quality;
            self.publish_health();
        }
    }

    fn reset(&mut self, now: Instant) {
        tracing::info!(
            stream_id = %self.stream_id,
            "Stream inactive, resetting all metrics. Quality was: {:?}", self.current_quality);
        self.window_highest_seq = None;
        self.window_start_seq = 0;
        self.window_actual_packets = 0;
        self.window_start_ts = now;
        self.smoothed_loss_ratio = 0.0;
        self.quality_transition_since = None;
        self.quality_transition_target = None;
        self.quality_transition_last_evidence = None;
        self.bwe = BitrateEstimate::new();
        self.cost_filter.reset();
        self.stable_filter.reset();
        // Audio stays stubbed Excellent even across a dead-stream reset —
        // see `new`.
        self.current_quality = match self.kind {
            TrackKind::Audio => StreamQuality::Excellent,
            TrackKind::Video | TrackKind::Data => StreamQuality::Good,
        };
        self.stats.quality = self.current_quality;
        self.declared_target_bps = 0;
        self.vla_inactive = false;
        self.publish_inactive();
    }
}

#[derive(Debug)]
pub struct BitrateEstimate {
    tick_start: Option<Instant>,
    accumulated_bytes: usize,
    tick_bps: f64,
    warm: bool,
}

impl Default for BitrateEstimate {
    fn default() -> Self {
        Self::new()
    }
}

impl BitrateEstimate {
    /// Matches str0m's `AckedBitrateEstimator::BITRATE_WINDOW` (150 ms) so
    /// per-layer throughput samples arrive at the same frequency as str0m's
    /// internal throughput measurement.
    const TICK: Duration = Duration::from_millis(150);

    pub fn new() -> Self {
        Self {
            tick_start: None,
            accumulated_bytes: 0,
            tick_bps: 0.0,
            warm: false,
        }
    }

    pub fn record(&mut self, now: Instant, payload_len: usize) {
        self.advance_time(now);
        self.accumulated_bytes = self.accumulated_bytes.saturating_add(payload_len);
    }

    pub fn poll(&mut self, now: Instant) {
        self.advance_time(now);
    }

    fn advance_time(&mut self, time: Instant) {
        let current_tick = *self.tick_start.get_or_insert(time);
        if time < current_tick.checked_add(Self::TICK).unwrap_or(current_tick) {
            return;
        }
        let elapsed = time.saturating_duration_since(current_tick);
        let ticks_passed = elapsed
            .as_millis()
            .checked_div(Self::TICK.as_millis())
            .unwrap_or(1) as usize;
        self.tick_bps = (self.accumulated_bytes as f64 * 8.0) / Self::TICK.as_secs_f64();
        self.accumulated_bytes = 0;
        self.warm = true;
        // If more than one tick elapsed, the stream was silent for those ticks;
        // report zero for the current reading (the filter in StreamMonitor will
        // decay slowly, as intended).
        if ticks_passed > 1 {
            self.tick_bps = 0.0;
        }
        let advance = Self::TICK
            .checked_mul(u32::try_from(ticks_passed).unwrap_or(u32::MAX))
            .unwrap_or(Self::TICK);
        self.tick_start = Some(current_tick.checked_add(advance).unwrap_or(current_tick));
    }

    pub fn tick_bps(&self) -> f64 {
        self.tick_bps
    }

    pub fn is_warm(&self) -> bool {
        self.warm
    }
}

#[cfg(test)]
mod test {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    // Fixtures build timelines by hand; an overflow in one should fail the
    // test rather than clamp into a passing state.
    use super::*;
    use crate::rtp::{Frequency, MediaTime};
    use more_asserts::{assert_ge, assert_le};
    use pulsebeam_runtime::time::Instant;
    use std::time::Duration;

    fn packet(seq: u64, arrival_ts: Instant) -> RtpPacket {
        RtpPacket {
            seq_no: seq.into(),
            rtp_ts: MediaTime::new(seq * 3000, Frequency::NINETY_KHZ),
            arrival_ts,
            ..Default::default()
        }
    }

    #[test]
    fn video_upstream_bitrate_never_falls_below_nominal_layer_rate() {
        let nominal = 1_250_000u64;
        let shared = StreamStats::new(false, nominal, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "high".into(), shared);
        let now = Instant::now();

        // First poll: no declared VLA target and bwe not warm yet (tick_bps=0).
        // The nominal floor must keep bitrate_bps at the nominal rate.
        monitor.process_packet(&packet(1, now));
        monitor.poll(now + Duration::from_millis(600), false);
        assert_ge!(monitor.stats().bitrate_bps(), nominal as f64);

        // Drive many ticks at a rate far below nominal — the cost filter starts
        // from the nominal floor, and slow-fall keeps it well above the low rate
        // even after several seconds.
        let mut t = now + Duration::from_millis(600);
        for seq in 2..20u64 {
            // One tiny packet per tick: ~80 bps — far below nominal.
            monitor.process_packet(&packet(seq, t));
            t += Duration::from_millis(600);
            monitor.poll(t, false);
        }
        // After sustained low-rate ticks the slow-fall filter still holds
        // close to nominal (4s fall tau: ~e^(-8/4) ≈ 0.135 decay ratio
        // over 8s, so bitrate stays well above nominal * 0.5).
        assert_ge!(monitor.stats().bitrate_bps(), nominal as f64 * 0.5);
    }

    #[test]
    fn temporal_only_selectable_targets_follow_the_declared_vla_not_dd_capacity() {
        let mut stats = StreamStats::new(false, 1_000_000, 720);
        stats.decode_targets = 4;
        stats.temporal_only = true;
        assert_eq!(
            stats.decode_target_count(),
            4,
            "absent VLA retains existing behavior"
        );
        stats.set_temporal_ladder(&[1000], 30);
        assert_eq!(
            stats.decode_targets, 4,
            "retain the native structure capacity"
        );
        assert_eq!(stats.decode_target_count(), 1);
        assert_eq!(stats.decode_target_bps(0), 1_000_000);
        assert_eq!(
            stats.decode_target_bps(1),
            0,
            "do not invent another declared cost"
        );
        stats.set_temporal_ladder(&[250, 500, 1000], 30);
        assert_eq!(stats.decode_target_count(), 3);
        stats.decode_targets = 2;
        assert_eq!(stats.decode_target_count(), 2, "VLA cannot add DD targets");
        stats.set_temporal_ladder(&[0], 0);
        assert_eq!(
            stats.decode_target_count(),
            1,
            "count entries, not nonzero rates"
        );
        stats.set_temporal_ladder(&[], 0);
        assert_eq!(stats.decode_target_count(), 2, "empty VLA clears the bound");
        stats.temporal_only = false;
        stats.set_temporal_ladder(&[1000], 30);
        assert_eq!(
            stats.decode_target_count(),
            2,
            "one spatial ladder cannot bound a multispatial structure"
        );
    }

    #[test]
    fn vla_inactive_deactivates_layer_without_waiting_for_timeout() {
        let shared = StreamStats::new(false, 400_000, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v0".into(), shared);
        let now = Instant::now();

        // Fresh packet, no VLA inactivity, no active sibling: stays active.
        monitor.process_packet(&packet(1, now));
        monitor.poll(now, false);
        assert!(!monitor.stats().is_inactive());

        // The sender declares this layer inactive via VLA. It deactivates on the
        // next poll even though the packet is recent and there's no sibling — no
        // 1s timeout wait.
        monitor.apply_vla(0, None);
        assert!(monitor.stats().is_inactive());
        monitor.poll(now + Duration::from_millis(50), false);
        assert!(
            monitor.stats().is_inactive(),
            "VLA-declared-inactive layer must deactivate immediately"
        );

        // Sender re-activates it; fresh packets bring it back.
        monitor.apply_vla(400_000, None);
        monitor.process_packet(&packet(2, now + Duration::from_millis(60)));
        monitor.poll(now + Duration::from_millis(70), false);
        assert!(
            !monitor.stats().is_inactive(),
            "layer must reactivate once the sender declares it active again"
        );
    }

    #[test]
    fn packet_cannot_reactivate_vla_inactive_layer() {
        let shared = StreamStats::new(false, 400_000, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "q".into(), shared);
        let now = Instant::now();

        monitor.apply_vla(0, None);
        monitor.process_packet(&packet(1, now));

        assert!(monitor.stats().is_inactive());
        assert!(!monitor.stats().is_healthy());

        monitor.apply_vla(400_000, None);
        monitor.process_packet(&packet(2, now + Duration::from_millis(10)));

        assert!(!monitor.stats().is_inactive());
        assert!(monitor.stats().is_healthy());
        assert_eq!(monitor.stats().bitrate_bps(), 400_000.0);
    }

    /// A snapshot is coherent by construction.
    ///
    /// This is the property the atomics could not give: eight independent loads
    /// could straddle a writer, so an allocation pass could pair a
    /// `decode_targets` count from a new descriptor structure with a
    /// `decode_target_kbps` ladder from the previous one. As a value, every
    /// field a reader sees came from the same moment, and a later update cannot
    /// reach backwards into a snapshot already taken.
    #[test]
    fn a_snapshot_cannot_mix_values_from_two_updates() {
        let mut monitor = StreamMonitor::new(
            TrackKind::Video,
            "v".into(),
            StreamStats::new(false, 400_000, 360),
        );

        monitor.set_decode_target_count(3);
        monitor.set_temporal_ladder(&[100, 200, 300], 30);
        let before = monitor.stats();

        // A later update moves both the count and the ladder together.
        monitor.set_decode_target_count(1);
        monitor.set_temporal_ladder(&[900, 0, 0], 15);
        let after = monitor.stats();

        assert_eq!(before.decode_target_count(), 3);
        assert_eq!(before.decode_target_bps(2), 300_000);
        assert_eq!(before.full_fps(), 30);

        assert_eq!(after.decode_target_count(), 1);
        assert_eq!(after.decode_target_bps(0), 900_000);
        assert_eq!(after.full_fps(), 15);

        assert_ne!(
            before, after,
            "a snapshot taken earlier must not observe a later update"
        );
    }

    #[test]
    fn height_is_always_resolved_to_fallback_or_vla_value() {
        let shared = StreamStats::new(true, 400_000, 360);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "h".into(), shared);

        assert_eq!(monitor.stats().height(), 360);

        monitor.apply_vla(400_000, None);
        assert_eq!(monitor.stats().height(), 360);

        monitor.apply_vla(400_000, Some(1056));
        assert_eq!(monitor.stats().height(), 1056);
    }

    #[test]
    fn stream_monitor_fast_pause_preserves_keyframe_reactivation_eligibility() {
        let shared = StreamStats::new(false, 123_000, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v0".into(), shared);
        let now = Instant::now();

        monitor.process_packet(&packet(1, now));
        monitor.poll(now, false);

        let paused_now = now + Duration::from_millis(1100);
        monitor.poll(paused_now, true);

        assert!(monitor.stats().is_inactive());
        assert_eq!(monitor.stats().quality(), StreamQuality::Good);
        assert!(!monitor.stats().is_healthy());
        assert!(monitor.stats().is_activation_candidate());
        assert_eq!(monitor.stats().bitrate_bps(), 0.0);
        assert_eq!(monitor.smoothed_loss_ratio, 0.0);
    }

    #[test]
    fn stream_monitor_dead_timeout_resets_metrics() {
        let shared = StreamStats::new(false, 123_000, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v1".into(), shared);
        let now = Instant::now();

        for window in 0..3u64 {
            let t = now + Duration::from_millis(window * 600);
            monitor.process_packet(&packet(1 + window * 10, t));
            monitor.process_packet(&packet(11 + window * 10, t + Duration::from_millis(1)));
            monitor.poll(t + Duration::from_millis(600), false);
        }
        assert_eq!(monitor.stats().quality(), StreamQuality::Bad);
        assert!(monitor.smoothed_loss_ratio > 0.0);

        monitor.poll(now + Duration::from_millis(5000), false);

        assert!(monitor.stats().is_inactive());
        assert_eq!(monitor.stats().quality(), StreamQuality::Good);
        assert_eq!(monitor.stats().bitrate_bps(), 0.0);
        assert_eq!(monitor.window_highest_seq, None);
        assert_eq!(monitor.window_start_seq, 0);
        assert_eq!(monitor.window_actual_packets, 0);
        assert_eq!(monitor.smoothed_loss_ratio, 0.0);
        assert_eq!(monitor.current_quality, StreamQuality::Good);
    }

    #[test]
    fn stream_monitor_ewma_is_fast_drop_slow_recover() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v2".into(), shared);
        let now = Instant::now();

        monitor.process_packet(&packet(1, now));
        monitor.process_packet(&packet(11, now + Duration::from_millis(1)));
        monitor.poll(now + Duration::from_millis(600), false);

        let after_drop = monitor.smoothed_loss_ratio;
        assert!((after_drop - 0.4).abs() < 1e-9);

        for seq in 12..=21 {
            monitor.process_packet(&packet(seq, now + Duration::from_millis(700 + (seq - 12))));
        }
        monitor.poll(now + Duration::from_millis(1200), false);

        let after_recover_tick = monitor.smoothed_loss_ratio;
        assert!((after_recover_tick - 0.32).abs() < 1e-9);
    }

    #[test]
    fn stream_monitor_hysteresis_prevents_flop() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v4".into(), shared);
        let now = Instant::now();

        // Drive quality Bad with persistent severe loss, not one report.
        for window in 0..3u64 {
            let t = now + Duration::from_millis(window * 600);
            monitor.process_packet(&packet(1 + window * 10, t));
            monitor.process_packet(&packet(11 + window * 10, t + Duration::from_millis(1)));
            monitor.poll(t + Duration::from_millis(600), false);
        }
        assert_eq!(monitor.stats().quality(), StreamQuality::Bad);
        assert!(
            monitor.smoothed_loss_ratio > 0.025,
            "smoothed={} should still be above the Bad-exit threshold",
            monitor.smoothed_loss_ratio
        );

        // One fully clean window: smoothed decays from 0.4 * 0.8 = 0.32 — still above 0.025
        for seq in 32u64..=42 {
            monitor.process_packet(&packet(seq, now + Duration::from_millis(1900 + seq - 32)));
        }
        monitor.poll(now + Duration::from_millis(2400), false);
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Bad,
            "a single clean window must not flip quality back to Good (hysteresis)"
        );

        // Sustain clean traffic until smoothed_loss_ratio falls below 0.025
        let mut tick_now = now + Duration::from_millis(2900);
        let mut base_seq = 43u64;
        for _ in 0..100 {
            for seq in base_seq..(base_seq + 10) {
                monitor.process_packet(&packet(
                    seq,
                    tick_now + Duration::from_millis(seq - base_seq),
                ));
            }
            base_seq += 10;
            tick_now += Duration::from_millis(600);
            monitor.poll(tick_now, false);
            if monitor.stats().quality() == StreamQuality::Good {
                break;
            }
        }
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Good,
            "quality must eventually recover to Good after sustained clean network"
        );
    }

    #[test]
    fn stream_monitor_ewma_decay_prevents_instant_upgrade() {
        // After a high-loss window pushes quality to Bad, the asymmetric EWMA
        // (alpha_down=0.2) decays slowly. A single clean window is NOT enough to
        // bring smoothed_loss_ratio below the Bad→Good threshold (2.5% for video).
        // The EWMA's natural time-to-decay is the "consecutive windows" guard.
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v5".into(), shared);
        let now = Instant::now();

        // Drive Bad with three severe windows. The time confirmation prevents
        // a lone report from changing upstream eligibility.
        for window in 0..3u64 {
            let t = now + Duration::from_millis(window * 600);
            monitor.process_packet(&packet(1 + window * 10, t));
            monitor.process_packet(&packet(11 + window * 10, t + Duration::from_millis(1)));
            monitor.poll(t + Duration::from_millis(600), false);
        }
        assert_eq!(monitor.stats().quality(), StreamQuality::Bad);
        assert!(
            monitor.smoothed_loss_ratio >= VIDEO_BAD_LOSS_THRESHOLD,
            "persistent severe loss must leave a substantial EWMA penalty"
        );

        // One clean window: EWMA = 0.40 * 0.80 = 0.32 — still above 2.5%.
        for seq in 32u64..=42 {
            monitor.process_packet(&packet(seq, now + Duration::from_millis(1900)));
        }
        monitor.poll(now + Duration::from_millis(2400), false);
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Bad,
            "one clean window must not immediately restore Good; smoothed={:.3}",
            monitor.smoothed_loss_ratio
        );

        // Sustain clean traffic until EWMA decays below 2.5% and quality upgrades.
        let mut t = now + Duration::from_millis(2900);
        let mut seq = 43u64;
        let mut recovered = false;
        for _ in 0..60 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
            if monitor.stats().quality() == StreamQuality::Good {
                recovered = true;
                break;
            }
        }
        assert!(recovered, "quality must eventually recover via EWMA decay");
    }

    #[test]
    fn stream_monitor_severe_downgrade_is_time_confirmed() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "v6".into(), shared);
        let now = Instant::now();

        monitor.current_quality = StreamQuality::Excellent;
        monitor.stats.quality = StreamQuality::Excellent;

        for window in 0..3u64 {
            let t = now + Duration::from_millis(window * 600);
            monitor.process_packet(&packet(1 + window * 10, t));
            monitor.process_packet(&packet(11 + window * 10, t + Duration::from_millis(1)));
            monitor.poll(t + Duration::from_millis(600), false);
        }

        assert_eq!(monitor.stats().quality(), StreamQuality::Bad);
    }

    /// A 2 fps screen share sees only one expected packet per 500 ms
    /// window. Without a minimum-sample gate, a single lost frame is a
    /// 1-packet window reading 100% interval_loss — noise, not evidence.
    /// The window must instead keep extending past `LOSS_MEASUREMENT_WINDOW`
    /// until it has gathered `MIN_LOSS_EVIDENCE_PACKETS`, so the ratio
    /// reflects real history instead of a single coin flip.
    #[test]
    fn low_fps_window_defers_evaluation_until_minimum_sample_size() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "screenshare".into(), shared);
        let now = Instant::now();

        // Seed steady-state window bookkeeping directly: window_start_seq
        // is a carried-over boundary from a prior window (as in
        // production, every window after the very first), not a
        // freshly-received packet — avoids the unrelated first-window
        // accounting edge case this test isn't about.
        monitor.window_highest_seq = Some(100);
        monitor.window_start_seq = 100;
        monitor.window_start_ts = now;
        monitor.window_actual_packets = 0;

        // Frame 101 is lost; frame 102 arrives. 600ms later (past
        // LOSS_MEASUREMENT_WINDOW) only 2 packets are expected — below
        // MIN_LOSS_EVIDENCE_PACKETS, so the window must not evaluate yet.
        monitor.process_packet(&packet(102, now + Duration::from_millis(500)));
        monitor.poll(now + Duration::from_millis(600), false);
        assert_eq!(
            monitor.smoothed_loss_ratio, 0.0,
            "a 2-packet window was trusted as loss evidence"
        );

        // Frames 103-107 arrive cleanly. expected is now 7 (>= 5): enough
        // samples to finally evaluate — one real loss among 7 is real
        // evidence (~14%), but must not be misread as severe (30%+).
        let mut t = now + Duration::from_millis(600);
        for seq in 103..=107u64 {
            monitor.process_packet(&packet(seq, t));
            t += Duration::from_millis(500);
        }
        monitor.poll(t + Duration::from_millis(100), false);

        assert!(
            monitor.smoothed_loss_ratio > 0.0,
            "loss was never evaluated even once enough samples accumulated"
        );
        assert!(
            monitor.smoothed_loss_ratio < VIDEO_SEVERE_LOSS_THRESHOLD,
            "one real loss among 7 samples misread as severe: {}",
            monitor.smoothed_loss_ratio
        );
    }

    #[test]
    fn sparse_video_does_not_combine_separated_loss_observations() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "sparse".into(), shared);
        let now = Instant::now();
        monitor.current_quality = StreamQuality::Excellent;
        monitor.stats.quality = StreamQuality::Excellent;

        // The first severe observation starts, but cannot complete, a
        // degradation candidate.
        monitor.process_packet(&packet(1, now));
        monitor.process_packet(&packet(11, now + Duration::from_millis(1)));
        monitor.poll(now + Duration::from_millis(600), false);

        // At this sparse cadence the next observation arrives after the
        // allowed evidence gap. It must start a new candidate instead of
        // completing the old one.
        let later = now + Duration::from_secs(4);
        monitor.process_packet(&packet(21, later));
        monitor.process_packet(&packet(31, later + Duration::from_millis(1)));
        monitor.poll(later + Duration::from_millis(600), false);
        assert_eq!(monitor.stats().quality(), StreamQuality::Excellent);
    }

    #[test]
    fn stream_monitor_thresholds_match_media_kind() {
        let now = Instant::now();

        let audio_shared = StreamStats::new(false, 0, 0);
        let mut audio = StreamMonitor::new(TrackKind::Audio, "a0".into(), audio_shared);
        audio.process_packet(&packet(1, now));
        audio.process_packet(&packet(2, now + Duration::from_millis(1)));
        audio.poll(now + Duration::from_millis(600), false);
        audio.process_packet(&packet(3, now + Duration::from_millis(700)));
        audio.process_packet(&packet(4, now + Duration::from_millis(701)));
        audio.poll(now + Duration::from_millis(1200), false);
        audio.process_packet(&packet(5, now + Duration::from_millis(1300)));
        audio.process_packet(&packet(6, now + Duration::from_millis(1301)));
        audio.poll(now + Duration::from_millis(1800), false);
        assert_eq!(audio.stats().quality(), StreamQuality::Excellent);

        audio.process_packet(&packet(7, now + Duration::from_millis(1900)));
        audio.process_packet(&packet(11, now + Duration::from_millis(1901)));
        audio.poll(now + Duration::from_millis(2400), false);
        // Audio has no simulcast layer for a loss-driven quality signal to
        // act on yet, so it's stubbed Excellent and never evaluated here —
        // this lossy window must not move it.
        assert_eq!(audio.stats().quality(), StreamQuality::Excellent);

        let video_shared = StreamStats::new(false, 0, 0);
        let mut video = StreamMonitor::new(TrackKind::Video, "v3".into(), video_shared);
        video.process_packet(&packet(1, now));
        video.process_packet(&packet(2, now + Duration::from_millis(1)));
        video.poll(now + Duration::from_millis(600), false);
        video.process_packet(&packet(3, now + Duration::from_millis(700)));
        video.process_packet(&packet(4, now + Duration::from_millis(701)));
        video.poll(now + Duration::from_millis(1200), false);
        video.process_packet(&packet(5, now + Duration::from_millis(1300)));
        video.process_packet(&packet(6, now + Duration::from_millis(1301)));
        video.poll(now + Duration::from_millis(1800), false);
        video.process_packet(&packet(7, now + Duration::from_millis(1900)));
        video.process_packet(&packet(8, now + Duration::from_millis(1901)));
        video.poll(now + Duration::from_millis(2400), false);
        // Four two-packet windows are insufficient to establish video
        // quality; retain the conservative initial state.
        assert_eq!(video.stats().quality(), StreamQuality::Good);

        video.process_packet(&packet(9, now + Duration::from_millis(2500)));
        video.process_packet(&packet(11, now + Duration::from_millis(2501)));
        video.poll(now + Duration::from_millis(3000), false);
        // A tiny two-packet sample is not evidence of upstream congestion.
        assert_eq!(video.stats().quality(), StreamQuality::Good);
    }

    fn make_packet(now: Instant, size_bytes: usize) -> RtpPacket {
        let mut pkt = RtpPacket {
            arrival_ts: now,
            ..Default::default()
        };
        let payload_len = size_bytes;
        pkt.payload = std::sync::Arc::from(vec![0; payload_len].as_slice());
        pkt
    }

    fn send_tick(bwe: &mut BitrateEstimate, now: &mut Instant, tick_dur: Duration, bps: f64) {
        *now += tick_dur;
        let bytes = usize::try_from(crate::bitrate::saturating_bps(
            bps * tick_dur.as_secs_f64() / 8.0,
        ))
        .unwrap_or(usize::MAX);
        bwe.record(*now, bytes);
        bwe.poll(*now);
    }

    #[test]
    fn bwe_tick_bps_accurately_tracks_cbr_rate() {
        let t0 = Instant::now();
        let mut bwe = BitrateEstimate::new();
        let mut now = t0;

        // Send steady 1 Mbit/s: 62500 bytes per 500ms tick.
        for _ in 0..10 {
            send_tick(&mut bwe, &mut now, BitrateEstimate::TICK, 1_000_000.0);
        }
        assert!(bwe.is_warm());
        // tick_bps should closely reflect 1 Mbit/s (within 5% of accounting for
        // header overhead).
        assert_ge!(bwe.tick_bps(), 900_000.0);
        assert_le!(bwe.tick_bps(), 1_100_000.0);
    }

    #[test]
    fn bwe_silence_produces_zero_tick_bps() {
        let t0 = Instant::now();
        let mut bwe = BitrateEstimate::new();
        let mut now = t0;

        // Two send_tick calls are required before the first tick boundary fires
        // and is_warm becomes true (the first call seeds tick_start; the second
        // advances past it).
        send_tick(&mut bwe, &mut now, BitrateEstimate::TICK, 500_000.0);
        send_tick(&mut bwe, &mut now, BitrateEstimate::TICK, 500_000.0);
        assert!(bwe.is_warm());

        // Skip 2 full ticks with no packets.
        now += BitrateEstimate::TICK * 2;
        bwe.poll(now);
        assert_eq!(
            bwe.tick_bps(),
            0.0,
            "missed ticks must produce zero tick_bps"
        );
    }

    #[test]
    fn rate_filter_fast_rise_slow_fall() {
        let now = Instant::now();
        let mut f = RateFilter::new();

        // First update seeds the filter.
        f.update(now, 100_000.0);
        assert_eq!(f.current(), 100_000.0);

        // Rise: jump to 1 Mbit/s. After one RATE_RISE_TIME_CONSTANT tau
        // the filter should be > 50% of the way there.
        let t1 = now + RATE_RISE_TIME_CONSTANT;
        f.update(t1, 1_000_000.0);
        let after_rise = f.current();
        assert_ge!(
            after_rise,
            550_000.0,
            "fast rise: filter should be at least 55% toward new value after 1 tau"
        );

        // Fall: drop to 0 — after RATE_RISE_TIME_CONSTANT (much less than RATE_FALL_TIME_CONSTANT)
        // the filter should still hold most of its value.
        let t2 = t1 + RATE_RISE_TIME_CONSTANT;
        f.update(t2, 0.0);
        let after_short_fall = f.current();
        assert_ge!(
            after_short_fall,
            after_rise * 0.7,
            "slow fall: filter should retain most value after 1 rise-tau"
        );

        // After a full RATE_FALL_TIME_CONSTANT has elapsed the filter should be
        // about 63% decayed (1/e ≈ 0.37 remaining).
        let t3 = t2 + RATE_FALL_TIME_CONSTANT;
        f.update(t3, 0.0);
        let after_full_tau = f.current();
        assert_le!(
            after_full_tau,
            after_rise * 0.45,
            "slow fall: filter should be well decayed after one full fall tau"
        );
    }

    #[test]
    fn stream_monitor_cost_filter_unifies_vla_and_measured() {
        // With a declared VLA target, bitrate_bps should reflect the smoothed
        // VLA value, not the raw measured tick rate.
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "vla".into(), shared);
        let now = Instant::now();

        // Seed one measured-rate tick at a very low rate.
        let tiny_pkt = make_packet(now, 100);
        monitor.process_packet(&tiny_pkt);
        monitor.poll(now + BitrateEstimate::TICK, false);

        // Now inject a VLA-declared target of 1 Mbit/s.
        monitor.apply_vla(1_000_000, None);
        monitor.poll(now + BitrateEstimate::TICK * 2, false);

        // bitrate_bps should now be influenced by the VLA target (rising toward 1M).
        assert_ge!(
            monitor.stats().bitrate_bps(),
            400_000.0,
            "after 1 rise-tau with VLA=1M, bitrate_bps should have risen substantially"
        );
    }

    fn target_packet(now: Instant, bytes: usize, base: bool) -> RtpPacket {
        use pulsebeam_core::dd::{
            DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate,
        };
        let mut packet = make_packet(now, bytes);
        let present = DecodeTargetIndication::Required;
        let absent = DecodeTargetIndication::NotPresent;
        packet.ext_vals.set_descriptor(DependencyDescriptor {
            frame_dependencies: FrameDependencyTemplate {
                dtis: if base {
                    [present; 3]
                } else {
                    [absent, absent, present]
                }
                .into_iter()
                .collect(),
                ..Default::default()
            },
            ..Default::default()
        });
        packet
    }

    #[test]
    fn new_monitor_does_not_inherit_another_measurement_lifetime() {
        let mut stats = StreamStats::new(false, 1_000_000, 720);
        stats.decode_targets = 3;
        stats.set_temporal_ladder(&[400, 600, 1000], 30);
        stats.measured_decode_target_bps = [100, 200, 300];
        let monitor = StreamMonitor::new(TrackKind::Video, "replacement".into(), stats);
        assert_eq!(monitor.stats().decode_target_bps(1), 600_000);
        assert_eq!(
            monitor.stats().measured_decode_target_bps,
            [0; MAX_LADDER_TARGETS]
        );
    }

    #[test]
    fn measured_target_cost_requires_complete_known_payload_evidence() {
        let now = Instant::now();
        let mut monitor =
            StreamMonitor::new(TrackKind::Video, "targets".into(), StreamStats::default());
        monitor.apply_vla(1_000_000, None);
        monitor.set_decode_target_count(3);
        monitor.set_temporal_only(true);
        monitor.set_temporal_ladder(&[400, 600, 1000], 30);
        monitor.process_packet(&target_packet(now, 200, true));
        monitor.process_packet(&target_packet(now, 900, false));
        assert_eq!(monitor.stats().decode_target_bps(1), 600_000);
        monitor.poll(now + RATE_FALL_TIME_CONSTANT, false);
        let measured = monitor.stats();
        assert_eq!(measured.decode_target_bps(0), 533);
        assert_eq!(measured.decode_target_bps(1), 533);
        assert_eq!(measured.measured_decode_target_bps[2], 2933);
        assert_eq!(measured.decode_target_bps(2), 1_000_000);
        assert_eq!(measured.decode_target_kbps, [400, 600, 1000]);
        assert_eq!(measured.bitrate_bps, 1_000_000);
        monitor.process_packet(&make_packet(now + RATE_FALL_TIME_CONSTANT, 0));
        assert_eq!(monitor.stats().decode_target_bps(1), 533);

        // Unknown eligibility is not free traffic or continued measured proof.
        monitor.process_packet(&make_packet(now + RATE_FALL_TIME_CONSTANT, 1200));
        assert_eq!(monitor.stats().decode_target_bps(1), 600_000);
        assert_eq!(
            monitor.stats().measured_decode_target_bps,
            [0; MAX_LADDER_TARGETS]
        );
    }

    #[test]
    fn target_cost_evidence_retires_with_structure_ladder_and_activity() {
        let now = Instant::now();
        let mut monitor =
            StreamMonitor::new(TrackKind::Video, "targets".into(), StreamStats::default());
        monitor.apply_vla(1_000_000, None);
        monitor.set_decode_target_count(3);
        monitor.set_temporal_only(true);
        monitor.set_temporal_ladder(&[400, 600, 1000], 30);
        for phase in 0..3 {
            let start = now + RATE_FALL_TIME_CONSTANT * phase;
            monitor.process_packet(&target_packet(start, 1200, true));
            monitor.poll(start + RATE_FALL_TIME_CONSTANT, false);
            assert!(monitor.stats().measured_decode_target_bps[1] > 0);
            match phase {
                0 => monitor.set_decode_target_heights([1, 1, 1]),
                1 => {
                    monitor.set_temporal_ladder(&[1000], 30);
                    assert_eq!(monitor.stats().decode_target_bps(1), 0);
                    monitor.set_temporal_ladder(&[400, 600, 1000], 30);
                }
                _ => {
                    monitor.apply_vla(0, None);
                }
            }
            assert_eq!(
                monitor.stats().measured_decode_target_bps,
                [0; MAX_LADDER_TARGETS]
            );
        }
    }

    #[test]
    fn fabric_costs_do_not_cross_structure_or_active_mask_changes() {
        use pulsebeam_fabric::media::dependency::{DecodeTargetRateContext, DecodeTargetSample};

        let mut monitor = StreamMonitor::new(
            TrackKind::Video,
            "targets".into(),
            StreamStats::new(false, 0, 720),
        );
        monitor.set_decode_target_count(3);
        monitor.set_decode_target_heights([180, 360, 720]);
        monitor.set_temporal_ladder(&[900, 1800, 2700], 30);
        let start = Instant::now();
        assert!(monitor.measured_spatial_ladder().is_none());
        let sample =
            |structure_origin, active_targets, through, bytes| DecodeTargetSample::Measured {
                context: DecodeTargetRateContext {
                    structure_origin,
                    active_targets,
                },
                through,
                bytes,
                pictures: [0; MAX_LADDER_TARGETS],
            };
        assert!(monitor.measure_fabric_targets(start, sample(10, 0b111, 10, [100, 200, 300])));
        let next = start + RATE_FALL_TIME_CONSTANT;
        assert!(!monitor.measure_fabric_targets(next, sample(10, 0b111, 11, [100, 200, 300])));
        assert!(
            monitor
                .stats()
                .measured_decode_target_bps
                .iter()
                .all(|&bps| bps > 0)
        );
        let measured = monitor.measured_spatial_ladder().unwrap();
        assert_eq!(measured.through, 11);
        assert_eq!(measured.heights, [180, 360, 720]);
        assert_eq!(
            measured.payload_bps,
            monitor.stats().measured_decode_target_bps
        );
        assert!(monitor.measure_fabric_targets(next, sample(12, 0b111, 12, [100, 200, 300])));
        assert!(monitor.measured_spatial_ladder().is_none());
        let next = next + RATE_FALL_TIME_CONSTANT;
        assert!(!monitor.measure_fabric_targets(next, sample(12, 0b111, 13, [100, 200, 300])));
        assert!(
            monitor
                .stats()
                .measured_decode_target_bps
                .iter()
                .all(|&bps| bps > 0)
        );
        assert!(monitor.measure_fabric_targets(next, sample(12, 0b001, 14, [100, 0, 0])));
        assert!(!monitor.measure_fabric_targets(next, sample(12, 0b111, 13, [100, 200, 300])));
        assert_eq!(monitor.stats().measured_decode_target_bps, [0; 3]);
        let next = next + RATE_FALL_TIME_CONSTANT;
        assert!(!monitor.measure_fabric_targets(next, sample(12, 0b001, 15, [100, 0, 0])));
        assert!(monitor.stats().measured_decode_target_bps[0] > 0);
        assert_eq!(monitor.stats().measured_decode_target_bps[1..], [0, 0]);
        let measured = monitor.measured_spatial_ladder().unwrap();
        assert_eq!(measured.context.active_targets, 0b001);
        assert_eq!(measured.heights, [180, 0, 0]);
        assert_eq!(measured.payload_bps[1..], [0, 0]);

        assert!(!monitor.measure_fabric_targets(next, DecodeTargetSample::Unknown { through: 13 }));
        assert_eq!(monitor.measured_spatial_ladder(), Some(measured));
        assert!(monitor.measure_fabric_targets(next, DecodeTargetSample::Unknown { through: 16 }));
        assert!(!monitor.measure_fabric_targets(next, sample(12, 0b001, 15, [100, 0, 0])));
        assert!(monitor.measured_spatial_ladder().is_none());
        assert!(monitor.measure_fabric_targets(next, sample(17, 0b001, 17, [100, 0, 0])));
        assert!(monitor.measured_spatial_ladder().is_none());
    }

    #[test]
    fn vla_active_layer_survives_packet_silence_with_sibling() {
        let nominal = 400_000u64;
        let shared = StreamStats::new(false, nominal, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "h".into(), shared);
        let now = Instant::now();

        monitor.process_packet(&packet(1, now));
        monitor.apply_vla(875_000, None);

        // >1 s of silence with an active sibling — old 1 s timeout would fire.
        monitor.poll(now + Duration::from_millis(1500), true);

        assert!(
            !monitor.stats().is_inactive(),
            "VLA-declared layer must survive 1.5 s packet silence"
        );
        assert!(
            monitor.stats().bitrate_bps() >= 875_000.0 * 0.5,
            "cost should be near VLA target, not zero"
        );
    }

    #[test]
    fn no_vla_layer_still_times_out_with_sibling() {
        let nominal = 400_000u64;
        let shared = StreamStats::new(false, nominal, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "h".into(), shared);
        let now = Instant::now();

        monitor.process_packet(&packet(1, now));

        // No VLA declared — 1 s timeout still applies.
        monitor.poll(now + Duration::from_millis(1200), true);

        assert!(
            monitor.stats().is_inactive(),
            "non-VLA layer must time out after 1.2 s with active sibling"
        );
    }

    // ── Real-network scenario tests ──────────────────────────────────────────

    /// Fiber / clean LAN: zero loss for 2.4 s → reaches Excellent and stays.
    #[test]
    fn fiber_clean_network_reaches_and_stays_excellent() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "fiber".into(), shared);
        let now = Instant::now();

        // 10 packets per 500-ms window; seq advances by 10 each window.
        // VIDEO_GOOD_TO_EXCELLENT_UPGRADE_WINDOWS = 4 consecutive windows needed.
        let mut seq = 1u64;
        let mut t = now;
        for _ in 0..6 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
        }

        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Excellent,
            "clean network must reach Excellent"
        );

        // Two more clean windows — quality must not drop.
        for _ in 0..2 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
        }
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Excellent,
            "must stay Excellent"
        );
    }

    /// Regional WAN: ~2% sustained loss → stays Good, never reaches Bad.
    #[test]
    fn wan_low_loss_stays_good() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "wan".into(), shared);
        let now = Instant::now();

        // 50 packets per window; skip 1 seq in the middle → ~2% loss.
        // expected = 49, actual = 49 (we send 49 but the gap at seq+25 shows 1 lost).
        let mut base_seq = 1u64;
        let mut t = now;
        for _ in 0..20 {
            for i in 0..50u64 {
                if i == 25 {
                    continue; // simulate 1 lost packet mid-window
                }
                monitor.process_packet(&packet(base_seq + i, t + Duration::from_millis(i * 2)));
            }
            base_seq += 50;
            t += Duration::from_millis(600);
            monitor.poll(t, false);

            assert_ne!(
                monitor.stats().quality(),
                StreamQuality::Bad,
                "2% loss must never reach Bad (window ending at t={t:?})"
            );
        }

        // It may be classified Good rather than Excellent, but it must remain
        // eligible and never create allocator churn.
        assert_eq!(monitor.stats().quality(), StreamQuality::Good);
    }

    #[test]
    fn isolated_loss_windows_do_not_flap_video_quality() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "isolated-loss".into(), shared);
        let now = Instant::now();
        let mut base_seq = 1u64;
        let mut t = now;

        // Every window contains one missing packet out of 30: this is the
        // shape seen on a jittery path. It may be conservatively Good, but it
        // must remain eligible and never flap into Bad.
        for _ in 0..8 {
            for i in 0..30u64 {
                if i != 15 {
                    monitor.process_packet(&packet(base_seq + i, t + Duration::from_millis(i * 2)));
                }
            }
            base_seq += 30;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
        }

        assert_eq!(monitor.stats().quality(), StreamQuality::Good);
        assert!(monitor.stats.is_healthy());
    }

    #[test]
    fn video_ordinary_loss_does_not_make_a_layer_ineligible() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "confirm-bad".into(), shared);
        let now = Instant::now();

        // Repeated ~11% intervals are degraded, but below the high-confidence
        // Bad threshold and must not remove a layer from allocation.
        for i in 0..10u64 {
            if i != 5 {
                monitor.process_packet(&packet(1 + i, now + Duration::from_millis(i * 10)));
            }
        }
        monitor.poll(now + Duration::from_millis(600), false);
        // The initial window establishes the sequence baseline, so there is
        // not yet a loss measurement to act on.
        assert_eq!(monitor.stats().quality(), StreamQuality::Good);

        // More ordinary-loss windows still keep the layer eligible.
        let next = now + Duration::from_millis(600);
        for i in 0..10u64 {
            if i != 5 {
                monitor.process_packet(&packet(11 + i, next + Duration::from_millis(i * 10)));
            }
        }
        monitor.poll(next + Duration::from_millis(600), false);
        assert_eq!(monitor.stats().quality(), StreamQuality::Good);

        let third = next + Duration::from_millis(600);
        for i in 0..10u64 {
            if i != 5 {
                monitor.process_packet(&packet(21 + i, third + Duration::from_millis(i * 10)));
            }
        }
        monitor.poll(third + Duration::from_millis(600), false);
        assert_eq!(monitor.stats().quality(), StreamQuality::Good);
    }

    /// Cross-region WAN: 20% sustained loss → Bad after confirmation, then
    /// recovers to Good after sustained clean traffic.
    #[test]
    fn cross_region_high_loss_detects_bad_then_recovers() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "xr".into(), shared);
        let now = Instant::now();

        // 10 packets per window; drop two interior packets → ~20% loss.
        let mut base_seq = 1u64;
        let mut t = now;

        // The first window establishes the sequence baseline. Three measured
        // windows confirm the high-confidence ordinary-loss Bad transition.
        for _ in 0..8 {
            for i in 0..10u64 {
                if i == 3 || i == 5 {
                    continue;
                }
                monitor.process_packet(&packet(base_seq + i, t + Duration::from_millis(i * 10)));
            }
            base_seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
        }
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Bad,
            "must detect Bad quickly"
        );

        // Recover: send clean windows until Good is restored.
        let mut recovered = false;
        for _ in 0..60 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(base_seq + i, t + Duration::from_millis(i * 10)));
            }
            base_seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
            if monitor.stats().quality() == StreamQuality::Good {
                recovered = true;
                break;
            }
        }
        assert!(
            recovered,
            "quality must recover to Good after sustained clean traffic"
        );
    }

    /// screen-share idle: windows with expected==0 must NOT change quality.
    #[test]
    fn cbr_idle_window_does_not_change_quality() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "cbr".into(), shared);
        let now = Instant::now();

        // Reach Excellent with 6 clean windows.
        let mut seq = 1u64;
        let mut t = now;
        for _ in 0..6 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
        }
        assert_eq!(monitor.stats().quality(), StreamQuality::Excellent);

        // Idle: no packets for 2 consecutive 500-ms windows (simulate screen-share freeze).
        // Expected = 0 in both windows → quality must be preserved.
        for _ in 0..2 {
            t += Duration::from_millis(600);
            monitor.poll(t, false);
            assert_eq!(
                monitor.stats().quality(),
                StreamQuality::Excellent,
                "idle window must not degrade quality"
            );
        }

        // Resume with clean packets.
        for i in 0..10u64 {
            monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
        }
        t += Duration::from_millis(600);
        monitor.poll(t, false);
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Excellent,
            "quality must survive idle + resume"
        );
    }

    /// Simulcast resume: a large seq gap during a pause must NOT produce phantom
    /// loss. A pause is not loss evidence and must preserve reactivation
    /// eligibility for the layer.
    #[test]
    fn no_phantom_loss_on_simulcast_resume() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "sr".into(), shared);
        let now = Instant::now();

        // Establish stream at seq 1–10.
        for seq in 1u64..=10 {
            monitor.process_packet(&packet(seq, now + Duration::from_millis(seq * 5)));
        }
        monitor.poll(now + Duration::from_millis(600), false);

        // Simulcast pause: no packet for > 1 s while a sibling is active.
        let paused_at = now + Duration::from_millis(1100);
        monitor.poll(paused_at, true);
        assert!(monitor.stats().is_inactive());
        let smoothed_after_pause = monitor.smoothed_loss_ratio;
        assert_eq!(smoothed_after_pause, 0.0, "pause must not manufacture loss");
        assert!(monitor.stats().is_activation_candidate());

        // Resume with a large seq gap (encoder advanced by 990 during the pause).
        let resumed_at = paused_at + Duration::from_millis(50);
        monitor.process_packet(&packet(1000, resumed_at));
        monitor.poll(resumed_at + Duration::from_millis(10), false);

        assert!(
            !monitor.stats().is_inactive(),
            "must be active after first packet arrives"
        );
        assert!(
            monitor.smoothed_loss_ratio <= 0.20,
            "seq gap during pause must not spike smoothed_loss_ratio; got {:.3}",
            monitor.smoothed_loss_ratio
        );
    }

    #[test]
    fn explicit_ingress_resume_keeps_history_without_counting_the_pause() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "resume".into(), shared);
        let now = Instant::now();
        monitor.process_transport_packet(&packet(100, now));
        monitor.smoothed_loss_ratio = 0.1;

        let resumed = now + Duration::from_millis(250);
        monitor.restart_loss_window(resumed);
        assert_eq!(monitor.smoothed_loss_ratio, 0.1);
        monitor.process_transport_packet(&packet(200, resumed));
        monitor.process_transport_packet(&packet(120, resumed));
        assert_eq!(monitor.window_actual_packets, 1);
        for i in 1..100 {
            monitor.process_transport_packet(&packet(200 + i, resumed + Duration::from_millis(i)));
        }
        monitor.poll(resumed + LOSS_MEASUREMENT_WINDOW, false);
        assert!(monitor.smoothed_loss_ratio < 0.1);
    }

    /// Anti-oscillation: alternating clean / lossy windows must keep quality
    /// stable — never flipping Good→Bad→Good on each pair of windows.
    #[test]
    fn no_oscillation_under_alternating_loss() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "osc".into(), shared);
        let now = Instant::now();

        // First drive quality to Bad with persistent high loss.
        for window in 0..3u64 {
            let t = now + Duration::from_millis(window * 600);
            monitor.process_packet(&packet(1 + window * 10, t));
            monitor.process_packet(&packet(11 + window * 10, t + Duration::from_millis(1)));
            monitor.poll(t + Duration::from_millis(600), false);
        }
        assert_eq!(monitor.stats().quality(), StreamQuality::Bad);

        // Alternate: one clean window, one lossy window, 20 pairs.
        // Quality must stay Bad (smoothed stays well above 0.025).
        let mut base_seq = 31u64;
        let mut t = now + Duration::from_millis(1800);
        let mut quality_changes = 0u32;
        let mut prev_quality = monitor.stats().quality();

        for _ in 0..20 {
            // Clean window: 10 consecutive packets.
            for i in 0..10u64 {
                monitor.process_packet(&packet(base_seq + i, t + Duration::from_millis(i * 5)));
            }
            base_seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
            let q = monitor.stats().quality();
            if q != prev_quality {
                quality_changes += 1;
                prev_quality = q;
            }

            // Lossy window: only first and last packet (simulate ~80% loss).
            monitor.process_packet(&packet(base_seq, t + Duration::from_millis(1)));
            monitor.process_packet(&packet(base_seq + 9, t + Duration::from_millis(2)));
            base_seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, false);
            let q = monitor.stats().quality();
            if q != prev_quality {
                quality_changes += 1;
                prev_quality = q;
            }
        }

        assert!(
            quality_changes <= 2,
            "quality must not oscillate; saw {quality_changes} changes over 40 windows"
        );
    }

    // ── Publisher bandwidth-limit scenarios ─────────────────────────────────

    /// Three simulcast layers; the high layer abruptly takes on 40% packet loss
    /// (publisher limited by bandwidth). The SFU needs to switch to the mid
    /// layer fast — but after time-confirmed severe loss rather than from one
    /// 500-ms receiver report.
    #[test]
    fn publisher_bw_limit_fast_detection() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "high".into(), shared);
        let now = Instant::now();
        // is_any_sibling_active=true because mid and low layers are healthy.
        let siblings = true;

        // --- Healthy phase: 6 clean windows → Excellent ---
        let mut seq = 1u64;
        let mut t = now;
        for _ in 0..6 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, siblings);
        }
        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Excellent,
            "precondition: high layer healthy"
        );

        // --- Degraded phase: publisher limits bandwidth → 40% loss ---
        // Send seq+0,1,2, drop seq+3,4,5,6, send seq+7,8,9.
        // expected = (seq+9) − window_start(seq−1) = 10
        // actual   = 6  →  interval_loss = 4/10 = 40%
        for _ in 0..3 {
            for i in 0..10u64 {
                if !(3..7).contains(&i) {
                    monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 5)));
                }
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, siblings);
        }

        assert_eq!(
            monitor.stats().quality(),
            StreamQuality::Bad,
            "must detect Bad after time-confirmed 40% loss; \
             smoothed={:.3}",
            monitor.smoothed_loss_ratio
        );
        let _ = seq; // seq used to silence warning
    }

    /// Publisher oscillating layer: the encoder keeps turning a simulcast layer
    /// on for a brief burst (~700 ms) then pausing it while siblings are active.
    ///
    /// A pause alone is not a loss signal. The layer may be selected only by the
    /// downstream controller's separately guarded probe and keyframe transition;
    /// the upstream monitor must retain its last real-loss classification.
    #[test]
    fn publisher_oscillating_layer_remains_a_keyframe_reactivation_candidate() {
        let shared = StreamStats::new(false, 0, 0);
        let mut monitor = StreamMonitor::new(TrackKind::Video, "osc".into(), shared);
        let now = Instant::now();

        let mut seq = 1u64;
        let mut t = now;

        // --- Baseline: two clean windows confirm the monitor starts healthy ---
        for _ in 0..2 {
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(i * 10)));
            }
            seq += 10;
            t += Duration::from_millis(600);
            monitor.poll(t, true);
        }
        assert_ne!(
            monitor.stats().quality(),
            StreamQuality::Bad,
            "precondition: layer must start healthy"
        );

        // --- 3 oscillation cycles: pause → brief clean burst → pause ---
        for cycle in 0..3 {
            // Pause: no packets for > 1 s while siblings are active.
            t += Duration::from_millis(1100);
            monitor.poll(t, true);

            assert!(
                monitor.stats().is_inactive(),
                "cycle {cycle}: must be dormant on pause"
            );
            assert!(
                monitor.stats().is_activation_candidate(),
                "cycle {cycle}: a pause alone must not make the layer Bad"
            );

            // Resume — step 1: one "wake" packet updates last_packet_at so the
            // next poll can exit the inactivity branch and reset the window.
            monitor.process_packet(&packet(seq, t + Duration::from_millis(10)));
            seq += 1;
            monitor.poll(t + Duration::from_millis(50), true); // was_inactive → reset window

            // Resume — step 2: 10 clean packets spanning > 500 ms from the
            // first one. The following poll fires the measurement window.
            for i in 0..10u64 {
                monitor.process_packet(&packet(seq + i, t + Duration::from_millis(100 + i * 10)));
            }
            seq += 10;
            t += Duration::from_millis(700); // ≥ 500 ms from first burst packet
            monitor.poll(t, true);

            assert!(
                monitor.stats().is_activation_candidate(),
                "cycle {cycle}: clean packets must retain reactivation eligibility"
            );
        }

        assert!(monitor.stats().is_activation_candidate());
    }
}
