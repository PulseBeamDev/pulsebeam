mod owned;

use crate::bitrate::Bitrate;
use crate::bitrate::{BitrateController, BitrateControllerConfig};
use crate::media::{KeyframeRequest, Mid, Rid};
use crate::participant::downstream::SlotConfig;
use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use pulsebeam_endpoint::client::ingress::RtpSourceEncoding;
use pulsebeam_runtime::time::Instant;
use slotmap::{SecondaryMap, SlotMap};
use std::cmp::Ordering;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

use crate::entity::PublicationKey;
use crate::keys::DownstreamSlotKey;
use crate::log::{LogCtx, plog_debug, plog_info, plog_warn};
use crate::participant::intent::VideoIntent as Intent;
use crate::track::{LayerQuality, StreamId, Track, TrackLayer};

type LayerStates = HashMap<StreamId, crate::rtp::monitor::StreamStats>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecodeTargetSelection {
    #[default]
    Full,
    Target(usize),
}

/// Video slots preallocated per participant.
///
/// A starting capacity, not a bound. Nothing here may assume a participant has
/// few slots: the negotiated limit is expected to rise, so anything that walks
/// slots has to stay cheap as it does.
const VIDEO_MAX_SLOTS: usize = 25;

/// How long to wait before the *first* PLI retry while a slot is transitioning.
///
/// Staging can precede installation of the upstream refresh capability.
/// Retry promptly; the publisher coalesces requests per live encoding.
const KEYFRAME_FIRST_RETRY: Duration = Duration::from_millis(250);

/// The interval those retries back off to, and hold at until keep-alive.
const KEYFRAME_RETRY_INTERVAL: Duration = Duration::from_millis(1000);

/// After repeated retries, continue to probe the stream with lower-frequency keep-alives.
const KEYFRAME_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Maximum number of aggressive PLI retries before falling back to keep-alive mode.
const KEYFRAME_MAX_RETRIES: u32 = 5;

/// Existing floor on the caller's video allocation budget, not on RTC's
/// measured bandwidth estimate.
pub const MIN_ESTIMATE: Bitrate = START_BANDWIDTH;

/// Initial caller bandwidth-filter value and minimum desired-rate hint.
pub const START_BANDWIDTH: Bitrate = Bitrate::kbps(300);

pub const MAX_BANDWIDTH: Bitrate = Bitrate::mbps(5);

/// Default desired-rate hint for the SFU caller, independent of measured BWE.
pub const INITIAL_BANDWIDTH: Bitrate = Bitrate::mbps(2);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum VideoOutput {
    Rtp(Mid),
    Sctp(crate::media::ChannelId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PictureSelection {
    /// The failed request is withdrawn, not the healthy incumbent.
    AwaitAllocation,
    Request {
        rank: u8,
        overlap: bool,
    },
}

impl PictureSelection {
    pub(crate) fn rank(self) -> Option<u8> {
        match self {
            Self::AwaitAllocation => None,
            Self::Request { rank, .. } => Some(rank),
        }
    }
}

impl From<Mid> for VideoOutput {
    fn from(mid: Mid) -> Self {
        Self::Rtp(mid)
    }
}

impl std::fmt::Display for VideoOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rtp(mid) => write!(f, "{mid}"),
            Self::Sctp(id) => write!(f, "sctp:{}", id.value()),
        }
    }
}

pub struct VideoAllocator {
    slots: SlotMap<DownstreamSlotKey, Slot>,
    owned_slots: HashMap<VideoOutput, DownstreamSlotKey>,

    // Cold
    ctx: LogCtx,
    tracks: HashMap<PublicationKey, Track>,
    desired_ctrl: BitrateController,
    current_allocation: Bitrate,
    fairness: AllocationFairness,
    #[cfg(feature = "sim")]
    allocation_pass: u64,
    #[cfg(feature = "sim")]
    simulator_subscriber: Option<crate::entity::ParticipantId>,
    #[cfg(test)]
    test_layer_states: LayerStates,
}

pub struct DownstreamVideo {
    allocator: VideoAllocator,
}

impl DownstreamVideo {
    pub(crate) fn new(ctx: LogCtx) -> Self {
        Self {
            allocator: VideoAllocator::new(ctx),
        }
    }
}

impl Deref for DownstreamVideo {
    type Target = VideoAllocator;

    fn deref(&self) -> &Self::Target {
        &self.allocator
    }
}

impl DerefMut for DownstreamVideo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.allocator
    }
}

impl VideoAllocator {
    #[cfg(feature = "sim")]
    pub(crate) fn set_simulator_subscriber(&mut self, participant: crate::entity::ParticipantId) {
        self.simulator_subscriber = Some(participant);
    }

    pub(crate) fn new(ctx: LogCtx) -> Self {
        let desired_ctrl = BitrateControllerConfig {
            min_bitrate: START_BANDWIDTH,
            max_bitrate: MAX_BANDWIDTH,
            default_bitrate: INITIAL_BANDWIDTH,
            ..Default::default()
        }
        .build();
        Self {
            ctx,
            tracks: HashMap::new(),
            slots: slotmap::SlotMap::with_capacity_and_key(VIDEO_MAX_SLOTS),
            owned_slots: HashMap::new(),
            desired_ctrl,
            current_allocation: Bitrate::ZERO,
            fairness: AllocationFairness::default(),
            #[cfg(feature = "sim")]
            allocation_pass: 0,
            #[cfg(feature = "sim")]
            simulator_subscriber: None,
            #[cfg(test)]
            test_layer_states: LayerStates::new(),
        }
    }

    pub(crate) fn add_track(&mut self, track: Track) {
        let publication_id = track.id();
        let std::collections::hash_map::Entry::Vacant(slot) = self.tracks.entry(publication_id)
        else {
            debug_assert!(false, "a publication must be installed once");
            return;
        };
        plog_info!(self.ctx, %publication_id, "video track added");
        slot.insert(track);
    }

    #[cfg(test)]
    fn remove_track(&mut self, publication_id: &PublicationKey) -> bool {
        if self.tracks.remove(publication_id).is_none() {
            return false;
        }
        plog_info!(self.ctx, %publication_id, "video track removed");
        for slot in self.slots.values_mut() {
            if slot.assignment == Some(*publication_id) {
                slot.assignment = None;
                slot.stop();
            } else if slot
                .desired
                .as_ref()
                .is_some_and(|layer| layer.meta.id == *publication_id)
            {
                slot.stop();
            }
        }
        true
    }

    /// Seed measurements directly, standing in for media already flowing.
    #[cfg(test)]
    pub(crate) fn seed_layer_states(&mut self, states: &LayerStates) {
        self.test_layer_states = states.clone();
    }

    pub(crate) fn bind_sdp_slot(&mut self, mid: Mid, publication_id: PublicationKey) {
        let Some(slot) = self
            .slots
            .values_mut()
            .find(|slot| slot.output == VideoOutput::Rtp(mid) && slot.media_index.is_some())
        else {
            return;
        };
        let track = self.tracks.get(&publication_id);
        Self::configure_slot(
            track,
            slot,
            Some(&Intent {
                publication_id,
                target_height: u32::MAX,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            }),
        );
    }

    #[cfg(test)]
    pub(in crate::participant) fn configure(&mut self, intents: &HashMap<Mid, Intent>) {
        let slots = &mut self.slots;
        let tracks = &self.tracks;
        for (_key, slot) in slots {
            if slot.media_index.is_none() {
                continue;
            }
            let VideoOutput::Rtp(mid) = slot.output else {
                continue;
            };
            let intent = intents.get(&mid);
            let track = intent.and_then(|intent| tracks.get(&intent.publication_id));
            Self::configure_slot(track, slot, intent);
        }
    }

    /// Routes this slot to the given track at the specified QoS, or stops
    /// routing if no track is requested or target and both minimums are zero.
    fn configure_slot(
        track: Option<&Track>,
        slot: &mut Slot,
        intent: Option<&Intent>,
    ) -> Option<()> {
        let previous_assignment = slot.assignment;
        let resume_gate = slot.resume_gate;
        let track = track
            .filter(|track| intent.is_some_and(|request| request.publication_id == track.id()));
        slot.assignment = track.map(Track::id);
        if let Some(intent) = intent
            && (intent.target_height.max(intent.min_height) > 0 || intent.min_fps > 0)
        {
            let publication_id = &intent.publication_id;
            let Some(track_state) = track else {
                plog_warn!(slot.ctx, publication_id=%publication_id, media_index=?slot.media_index, "configure_slot: requested track missing");
                slot.max_height = 0;
                slot.stop();
                return None;
            };

            let states = track_states(track_state);
            let meets_floor = |layer: &&TrackLayer| {
                states.get(&layer.stream_id()).map_or_else(
                    || layer.quality.fallback_height(),
                    crate::rtp::monitor::StreamStats::height,
                ) >= intent.min_height
            };
            let layer = slot
                .target()
                .filter(|target| target.meta.id == track_state.id())
                .or_else(|| {
                    track_state
                        .layers()
                        .iter()
                        .filter(meets_floor)
                        .filter(|layer| {
                            states
                                .get(&layer.stream_id())
                                .is_some_and(crate::rtp::monitor::StreamStats::is_healthy)
                        })
                        .min_by_key(|layer| layer.quality)
                })
                .or_else(|| {
                    track_state
                        .layers()
                        .iter()
                        .filter(meets_floor)
                        .min_by_key(|layer| layer.quality)
                })
                .or_else(|| track_state.lowest_quality())
                .cloned();

            slot.max_height = intent.target_height;
            slot.min_height = intent.min_height;
            slot.min_fps = intent.min_fps;
            slot.priority = intent.priority;
            if let Some(layer) = layer {
                if resume_gate.required && slot.assignment == previous_assignment {
                    slot.pause_at(&layer);
                    slot.resume_gate = resume_gate;
                } else {
                    slot.select(&layer);
                }
            } else if let Some(layer) = track_state.lowest_quality() {
                slot.pause_at(layer);
            } else {
                slot.stop();
            }
        } else {
            slot.max_height = 0;
            slot.min_height = 0;
            slot.min_fps = 0;
            slot.priority = 0;
            slot.stop();
        }

        Some(())
    }

    #[cfg(test)]
    fn assigned_slot_count(&self) -> usize {
        self.slots
            .values()
            .filter(|slot| {
                slot.target()
                    .is_some_and(|layer| self.track(&layer.meta.id).is_some())
            })
            .count()
    }

    #[cfg(test)]
    fn native_mapping_slots(&self) -> impl Iterator<Item = (u32, PublicationKey)> + '_ {
        self.slots
            .values()
            .filter_map(|slot| Some((slot.media_index?, slot.assignment?)))
    }

    pub(crate) fn has_slots(&self) -> bool {
        !self.slots.is_empty()
    }

    pub fn has_slot(&self, mid: Mid) -> bool {
        self.slots
            .values()
            .any(|s| s.output == VideoOutput::Rtp(mid))
    }

    #[cfg(test)]
    pub(crate) fn receiver_index(&self, mid: Mid) -> Option<u32> {
        self.slots
            .values()
            .find(|slot| slot.output == VideoOutput::Rtp(mid))
            .and_then(|slot| slot.media_index)
    }

    pub fn add_slot(&mut self, config: SlotConfig) {
        if self.has_slot(config.mid) {
            plog_debug!(
                self.ctx,
                media_index = config.media_index,
                "video slot already provisioned; skipping duplicate"
            );
            return;
        }
        let slot = Slot::new(self.ctx, config);
        self.slots.insert(slot);
    }

    pub fn update_allocations<'a>(
        &mut self,
        now: Instant,
        available_bandwidth: Bitrate,
        owned_source: impl Fn(VideoOutput, PublicationKey) -> Option<&'a Track>,
    ) -> Bitrate {
        let available_bandwidth = available_bandwidth.max(MIN_ESTIMATE).min(MAX_BANDWIDTH);
        // 1. Prepare the input views
        let mut views: Vec<SlotView> = self
            .slots
            .iter()
            .filter_map(|(key, s)| {
                let current = s.target()?;
                let publication = current.meta.id;
                let track = if s.media_index.is_none() {
                    owned_source(s.output, publication)?
                } else {
                    self.tracks.get(&publication)?
                };
                Some(SlotView {
                    key,
                    output: s.output,
                    max_height: s.max_height,
                    height_ceiling: s.height_ceiling,
                    exact_target: s.exact_target,
                    min_height: s.min_height,
                    min_fps: s.min_fps,
                    priority: s.priority,
                    track,
                    #[cfg(any(test, feature = "sim"))]
                    current_quality: current.quality,
                    current_stream: s.fabric_active.map(|active| active.stream),
                    current_decode_target: s
                        .fabric_active
                        .map_or(DecodeTargetSelection::Full, |active| active.target),
                    forwarding: !s.paused,
                })
            })
            .collect();

        self.fairness.order(&mut views, now);

        // Freeze one coherent measurement input for allocation and demand.
        let states = self.snapshot_states(&views);
        let mut engine = AllocationEngine::new(&views, &states);
        for (key, slot) in &mut self.slots {
            if let Some((stream, until)) = slot.unavailable {
                if now < until {
                    engine.unavailable.insert(key, stream);
                } else {
                    slot.unavailable = None;
                }
            }
        }
        let mut resume_gates: SecondaryMap<_, _> = self
            .slots
            .iter()
            .map(|(key, slot)| (key, slot.resume_gate))
            .collect();
        let decisions =
            engine.run_compute_with_resume(available_bandwidth, &views, &mut resume_gates);
        self.fairness
            .observe(&views, &engine, &decisions, available_bandwidth, now);
        let desired_raw = engine.run_desired(&views);
        self.current_allocation = AllocationEngine::used_bitrate(&decisions);
        #[cfg(feature = "sim")]
        {
            self.allocation_pass = self.allocation_pass.saturating_add(1);
        }
        let desired = self
            .desired_ctrl
            .update(desired_raw)
            .max(self.current_allocation);
        debug_assert!(self.current_allocation <= desired);

        // Observation for the simulator: the estimate and demand driving this pass, and the layer
        // each origin is being forwarded at. No effect on production - the whole block compiles
        // out without the `sim` feature.
        #[cfg(feature = "sim")]
        if !views.is_empty() {
            if let Some(subscriber) = self.simulator_subscriber {
                crate::sim_metrics::record_downstream_bwe_for(
                    subscriber,
                    crate::bitrate::saturating_bps(available_bandwidth.as_f64()),
                    crate::bitrate::saturating_bps(desired.as_f64()),
                );
            }
            for view in &views {
                if tracing::enabled!(target: "pulsebeam_sim_qos", tracing::Level::DEBUG) {
                    let layers: Vec<_> = view
                        .track
                        .layers()
                        .iter()
                        .map(|layer| (layer.stream_id(), layer.quality))
                        .collect();
                    // Exact frozen inputs and charged decision from this pass.
                    // Layer measurements are ingress estimates, not wire egress.
                    tracing::debug!(target: "pulsebeam_sim_qos",
                        connection_id = %self.ctx.connection_id,
                        pass = self.allocation_pass,
                        slot = ?view.key,
                        source_connection_id = %view.track.meta().connection_id,
                        target_height = view.max_height,
                        min_height = view.min_height,
                        min_fps = view.min_fps,
                        priority = view.priority,
                        forwarding = view.forwarding,
                        current_quality = ?view.current_quality,
                        current_stream = ?view.current_stream,
                        current_decode_target = ?view.current_decode_target,
                        available_bps = available_bandwidth.as_f64(),
                        desired_raw_bps = desired_raw.as_f64(),
                        desired_bps = desired.as_f64(),
                        allocated_bps = self.current_allocation.as_f64(),
                        ?layers,
                        measurements = ?engine.snaps,
                        decision = ?decisions.get(view.key),
                        "same-pass QoS inputs and decision");
                }
                let height = match decisions.get(view.key) {
                    Some(
                        AllocationDecision::Forward(layer, _)
                        | AllocationDecision::ForwardTarget(layer, _, _),
                    ) => Some(engine.snap(layer).height),
                    _ => None,
                };
                crate::sim_metrics::record_forwarded_height_for(view.track.meta().origin, height);
            }
        }

        let mut changed = false;
        for view in &views {
            let Some(decision) = decisions.get(view.key) else {
                continue;
            };
            let key = view.key;
            let Some(slot) = self.slots.get_mut(key) else {
                plog_warn!(self.ctx, "no slot found from decision");
                continue;
            };

            if let Some(gate) = resume_gates.get(key) {
                slot.resume_gate = *gate;
            }
            slot.fabric_gate =
                if slot.fabric_active.is_some() && engine.can_bridge_fabric(view, decision) {
                    FabricGate::Bridge
                } else {
                    FabricGate::Selected
                };
            if let Some(index) = engine
                .forwarded_target_index(decision)
                .and_then(|index| u8::try_from(index).ok())
            {
                changed |= slot.fabric_target != index;
                slot.fabric_target = index;
            }
            changed |= match decision {
                AllocationDecision::Forward(layer, _)
                | AllocationDecision::ForwardTarget(layer, _, _) => slot.select(layer),
                AllocationDecision::Pause(layer, _) => slot.pause_at(layer),
            };
        }

        if changed {
            log_allocation(self.ctx, available_bandwidth, desired, &decisions, &views);
        }

        desired
    }

    #[cfg(test)]
    fn current_allocation(&self) -> Bitrate {
        self.current_allocation
    }

    pub(crate) fn refresh_video(
        &mut self,
        now: Instant,
        request: Option<KeyframeRequest>,
        mut refresh: impl FnMut(VideoOutput, StreamId) -> bool,
    ) {
        for slot in self.slots.values_mut() {
            if let Some(req) = &request {
                if slot.output == VideoOutput::Rtp(req.mid) && slot.rid == req.rid && !slot.paused {
                    if let Some(layer) = slot.target()
                        && refresh(slot.output, layer.stream_id())
                        && req.kind == pulsebeam_rtc::PictureRequest::Pli
                    {
                        slot.request_keyframe(now);
                    }
                    return;
                }
            } else {
                slot.pli_retry(now, &mut refresh);
            }
        }
    }

    pub(crate) fn spatial_sample_ceiling(&self, output: VideoOutput) -> Option<u32> {
        let slot = self.slots.get(*self.owned_slots.get(&output)?)?;
        (slot.exact_target.is_none() && slot.max_height != 0)
            .then_some(slot.height_ceiling.unwrap_or(slot.max_height))
    }

    /// A failed acquisition says nothing about another viewer's decoder
    /// or the source measurements. Let this output try a different rung.
    pub(crate) fn picture_unavailable(
        &mut self,
        output: VideoOutput,
        publication: PublicationKey,
        rank: u8,
        now: Instant,
    ) {
        if let Some(slot) = self.slots.values_mut().find(|slot| slot.output == output)
            && let Some(layer) = slot.target()
            && layer.meta.id == publication
            && crate::track::LayerQuality::RANKS.get(usize::from(rank)) == Some(&layer.quality)
        {
            slot.unavailable = Some((
                layer.stream_id(),
                now.checked_add(KEYFRAME_RETRY_INTERVAL).unwrap_or(now),
            ));
        }
    }

    pub(crate) fn picture_selection(
        &self,
        output: VideoOutput,
        publication: PublicationKey,
    ) -> Option<PictureSelection> {
        let slot = self.slots.values().find(|slot| slot.output == output)?;
        if slot.paused || slot.fabric_gate == FabricGate::AwaitAllocation {
            return None;
        }
        let layer = slot.target().filter(|layer| layer.meta.id == publication)?;
        let overlap = slot.fabric_gate == FabricGate::Bridge;
        // A fresh allocation may reselect the same rank after cooldown
        // without the output ever observing a different rank.
        if slot
            .unavailable
            .is_some_and(|(stream, _)| stream == layer.stream_id())
        {
            return overlap.then_some(PictureSelection::AwaitAllocation);
        }
        let rank = LayerQuality::RANKS
            .iter()
            .position(|quality| *quality == layer.quality)?;
        Some(PictureSelection::Request {
            rank: u8::try_from(rank).ok()?,
            overlap,
        })
    }

    pub(crate) fn selected_source(
        &self,
        output: VideoOutput,
        publication: PublicationKey,
    ) -> Option<(crate::track::SourceEncoding, u8)> {
        let slot = self
            .slots
            .values()
            .find(|slot| slot.output == output && !slot.paused)?;
        let selected = slot.target()?;
        (selected.meta.id == publication).then_some((selected.encoding, slot.fabric_target))
    }

    pub(crate) fn allows_source_encoding(
        &self,
        output: VideoOutput,
        (source, encoding, target): (PublicationKey, Option<RtpSourceEncoding>, u8),
        active: bool,
    ) -> bool {
        let Some((_, slot)) = self
            .slots
            .iter()
            .find(|(_, slot)| slot.output == output && !slot.paused)
        else {
            return false;
        };
        if slot.fabric_gate == FabricGate::AwaitAllocation {
            return false;
        }
        let matches = |(publication, layer): StreamId| {
            publication == source
                && encoding.is_none_or(|encoding| layer.matches(encoding.primary, encoding.rid))
        };
        (target == slot.fabric_target
            && slot
                .target()
                .is_some_and(|layer| matches(layer.stream_id())))
            || (active
                && slot.fabric_gate == FabricGate::Bridge
                && slot.fabric_active.is_some_and(|active| {
                    matches(active.stream)
                        && active.target == DecodeTargetSelection::Target(usize::from(target))
                }))
    }

    pub(crate) fn note_source_admission(
        &mut self,
        output: VideoOutput,
        source: PublicationKey,
        encoding: Option<RtpSourceEncoding>,
        target: u8,
    ) -> bool {
        let Some((_, slot)) = self
            .slots
            .iter_mut()
            .find(|(_, slot)| slot.output == output && !slot.paused)
        else {
            return false;
        };
        let Some(layer) = slot.target().filter(|layer| {
            layer.meta.id == source
                && encoding
                    .is_none_or(|encoding| layer.encoding.matches(encoding.primary, encoding.rid))
        }) else {
            return false;
        };
        if target != slot.fabric_target {
            return false;
        }
        let active = FabricSelection {
            stream: layer.stream_id(),
            target: DecodeTargetSelection::Target(usize::from(target)),
        };
        slot.fabric_active = Some(active);
        slot.fabric_gate = FabricGate::Selected;
        slot.pli_reset();
        true
    }

    pub(crate) fn retire_fabric_selection(&mut self, mid: Mid) {
        if let Some(slot) = self
            .slots
            .values_mut()
            .find(|slot| slot.output == VideoOutput::Rtp(mid))
        {
            slot.fabric_active = None;
            if slot.fabric_gate == FabricGate::Bridge {
                slot.fabric_gate = FabricGate::Selected;
            }
        }
    }

    pub(crate) fn track(&self, publication_id: &PublicationKey) -> Option<&Track> {
        self.tracks.get(publication_id)
    }

    fn snapshot_states(&self, views: &[SlotView<'_>]) -> LayerStates {
        let mut states = LayerStates::new();
        let mut seen = HashSet::with_capacity(views.len());
        for view in views {
            if seen.insert(view.track.id()) {
                states.extend(track_states(view.track));
            }
        }
        #[cfg(test)]
        states.extend(
            self.test_layer_states
                .iter()
                .map(|(key, value)| (*key, *value)),
        );
        states
    }
}

fn track_states(track: &Track) -> LayerStates {
    let Some(stats) = track.stats() else {
        return LayerStates::new();
    };
    let states = stats.allocation_layer_states(crate::fabric::wan_budget::apply);
    debug_assert_eq!(
        states.len(),
        track.layers().len(),
        "a video track snapshot must cover every layer"
    );
    states
        .iter()
        .zip(track.layers())
        .map(|((rid, stats), layer)| {
            debug_assert_eq!(
                *rid, layer.encoding,
                "a video layer snapshot must retain its encoding"
            );
            (layer.stream_id(), *stats)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default)]
struct ResumeGate {
    required: bool,
}

impl ResumeGate {
    // Native AllocatableTrack::MinBitrateWithHysteresis at 326fd06.
    // This opaque producer has no encoder protection-bitrate observer.
    fn extra_cost(self, minimum: f64) -> f64 {
        if self.required {
            (minimum * 0.1).trunc().max(20_000.0)
        } else {
            0.0
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FabricSelection {
    stream: StreamId,
    target: DecodeTargetSelection,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum FabricGate {
    #[default]
    Selected,
    AwaitAllocation,
    Bridge,
}

struct Slot {
    ctx: LogCtx,

    /// Allocation intent. Only admission can change the active selection.
    desired: Option<TrackLayer>,
    /// Logical receiver assignment, independent of whether forwarding has a layer.
    assignment: Option<PublicationKey>,

    fabric_active: Option<FabricSelection>,
    unavailable: Option<(StreamId, Instant)>,
    fabric_target: u8,
    fabric_gate: FabricGate,

    output: VideoOutput,
    media_index: Option<u32>,
    rid: Option<Rid>,
    max_height: u32,
    height_ceiling: Option<u32>,
    exact_target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    min_height: u32,
    min_fps: u32,
    priority: u32,
    paused: bool,
    resume_gate: ResumeGate,

    keyframe_retries: u32,
    keyframe_last_at: Option<Instant>,
    keyframe_interval: Duration,
}

impl Slot {
    fn new(ctx: LogCtx, cfg: SlotConfig) -> Self {
        Self::output(ctx, Some(cfg.media_index), cfg.mid.into(), cfg.rid)
    }

    fn output(
        ctx: LogCtx,
        media_index: Option<u32>,
        output: VideoOutput,
        rid: Option<Rid>,
    ) -> Self {
        Self {
            ctx,
            output,
            media_index,
            rid,

            desired: None,
            assignment: None,

            fabric_active: None,
            unavailable: None,
            fabric_target: 0,
            fabric_gate: FabricGate::Selected,
            // With no signaling, we assume users are viewing with 720p playback
            max_height: 720,
            height_ceiling: None,
            exact_target: None,
            min_height: 0,
            min_fps: 0,
            priority: 0,
            paused: true,
            resume_gate: ResumeGate::default(),

            keyframe_retries: 0,
            keyframe_last_at: None,
            keyframe_interval: KEYFRAME_FIRST_RETRY,
        }
    }

    fn target(&self) -> Option<&TrackLayer> {
        self.desired.as_ref()
    }

    fn pli_reset(&mut self) {
        self.keyframe_retries = 0;
        self.keyframe_last_at = None;
        self.keyframe_interval = KEYFRAME_FIRST_RETRY;
    }

    fn request_keyframe(&mut self, now: Instant) {
        // The receiver lost the admitted entry. A repeat defers the retry
        // without restarting backoff; only fresh admission settles recovery.
        self.fabric_active = None;
        self.fabric_gate = FabricGate::Selected;
        self.keyframe_last_at = Some(now);
    }

    fn pli_retry(&mut self, now: Instant, refresh: impl FnOnce(VideoOutput, StreamId) -> bool) {
        if self.paused {
            return;
        }
        let Some(staging) = self.desired.as_ref() else {
            return;
        };
        if self.fabric_active.is_some_and(|active| {
            active.stream == staging.stream_id()
                && active.target == DecodeTargetSelection::Target(usize::from(self.fabric_target))
        }) {
            return;
        }
        let last_at = self.keyframe_last_at;
        let retries = self.keyframe_retries;

        let should_request =
            last_at.is_none_or(|last| now.duration_since(last) >= self.keyframe_interval);
        // A pending installation is not a failed attempt. Keep the first retry due.
        if !should_request || !refresh(self.output, staging.stream_id()) {
            return;
        }

        let keepalive_mode = retries >= KEYFRAME_MAX_RETRIES;
        let reached_keepalive =
            !keepalive_mode && retries.saturating_add(1) == KEYFRAME_MAX_RETRIES;
        if !keepalive_mode {
            self.keyframe_retries = self.keyframe_retries.saturating_add(1);
        }
        self.keyframe_last_at = Some(now);

        if !keepalive_mode && !reached_keepalive {
            self.keyframe_interval = self
                .keyframe_interval
                .saturating_mul(2)
                .min(KEYFRAME_RETRY_INTERVAL);
        }

        if reached_keepalive {
            self.keyframe_interval = KEYFRAME_KEEPALIVE_INTERVAL;
            plog_debug!(
                self.ctx,
                media_index = ?self.media_index,
                retries = KEYFRAME_MAX_RETRIES,
                interval = ?self.keyframe_interval,
                "slot still waiting for a usable keyframe; using low-frequency keep-alive PLIs"
            );
        }
    }

    fn select(&mut self, layer: &TrackLayer) -> bool {
        self.resume_gate = ResumeGate::default();
        if self.desired.as_ref() == Some(layer) && !self.paused {
            return false;
        }
        if self
            .desired
            .as_ref()
            .is_none_or(|old| old.meta.id != layer.meta.id)
        {
            self.fabric_active = None;
            self.fabric_gate = FabricGate::Selected;
        }
        self.desired = Some(layer.clone());
        self.paused = false;
        self.pli_reset();
        true
    }

    fn stop(&mut self) {
        plog_debug!(self.ctx, media_index=?self.media_index, "slot stopped");
        self.desired = None;
        self.unavailable = None;
        self.fabric_active = None;
        self.fabric_gate = FabricGate::Selected;
        self.paused = true;
        self.resume_gate = ResumeGate::default();
        self.pli_reset();
    }

    fn pause_at(&mut self, layer: &TrackLayer) -> bool {
        let mut changed = false;

        if self.desired.as_ref() != Some(layer) {
            self.desired = Some(layer.clone());
            changed = true;
        }

        if !self.paused {
            self.fabric_active = None;
            self.fabric_gate = FabricGate::Selected;
            self.pli_reset();
            self.resume_gate = ResumeGate { required: true };
            self.paused = true;
            changed = true;
            plog_debug!(self.ctx, media_index=?self.media_index, target=?layer.stream_id(), "slot paused");
        }

        changed
    }
}

pub fn log_allocation(
    ctx: LogCtx,
    bwe: Bitrate,
    desired: Bitrate,
    decisions: &SecondaryMap<DownstreamSlotKey, AllocationDecision>,
    slots: &[SlotView],
) {
    let mut reports = Vec::with_capacity(slots.len());
    let mut total_used_bps = 0.0;

    for slot in slots {
        let entry = match decisions.get(slot.key) {
            Some(AllocationDecision::Forward(l, bw)) => {
                total_used_bps += bw.as_f64();
                let q = match l.quality {
                    LayerQuality::High => "H",
                    LayerQuality::Medium => "M",
                    LayerQuality::Low => "L",
                };
                format!("{}:{}({})", slot.output, q, bw)
            }
            Some(AllocationDecision::ForwardTarget(l, target, bw)) => {
                total_used_bps += bw.as_f64();
                let q = match l.quality {
                    LayerQuality::High => "H",
                    LayerQuality::Medium => "M",
                    LayerQuality::Low => "L",
                };
                format!("{}:{}/{target:?}({})", slot.output, q, bw)
            }
            Some(AllocationDecision::Pause(_, needed)) => {
                format!("{}:PAUSE({})", slot.output, needed)
            }
            _ => format!("{}:IDLE", slot.output),
        };
        reports.push(entry);
    }

    plog_info!(
        ctx,
        %bwe,
        used = %Bitrate::from(crate::bitrate::saturating_bps(total_used_bps)),
        want = %desired,
        streams = %reports.join(" "),
        "downstream"
    );
}

/// Frozen layer measurements for one allocation pass and its demand calculation.
#[derive(Clone, Copy, Debug)]
struct LayerSnap {
    bitrate_bps: f64,
    stable_bitrate_bps: f64,
    healthy: bool,
    height: u32,
    observed_height: u32,
    /// Decode targets this encoding offers (>= 1). `1` means no scalability, so
    /// the encoding is one indivisible rung; `> 1` is the number of temporal/
    /// spatial sub-layers the SFU could shed to.
    decode_targets: u8,
    decode_target_heights: [u16; crate::rtp::monitor::MAX_LADDER_TARGETS],
    temporal_only: bool,
    /// Cumulative cost (bps) of each decode target, from the sender's per-temporal
    /// VLA. `0` = not declared (the allocator then estimates from `bitrate_bps`).
    decode_target_bps: [u64; crate::rtp::monitor::MAX_LADDER_TARGETS],
    /// Full frame rate (fps); `0` = unknown. With `decode_targets` it yields each
    /// decode target's fps for the `min_fps` floor.
    full_fps: u32,
    spatial_dd: bool,
    spatial_ladder: Option<crate::rtp::monitor::MeasuredTargetLadder>,
}

/// Allocation computation context. All methods read the same frozen layer
/// measurements rather than mixing inputs from different observation passes.
///
/// Use `compute()` / `desired_bitrate()` as convenient one-shot wrappers
/// (each builds its own snapshot). In `update_allocations()` create one engine
/// via `new()` and call `run_compute()` + `run_desired()` to share a single
/// consistent snapshot across both.
pub struct AllocationEngine {
    snaps: HashMap<StreamId, LayerSnap>,
    unavailable: SecondaryMap<DownstreamSlotKey, StreamId>,
}

/// Measurement handles for the encodings this participant can see, cached from
/// the forward path. The publishing endpoint owns the originals; the controller
/// never sees them.
impl AllocationEngine {
    /// Capture the measurements of every layer reachable from `slots`.
    /// Before observations arrive, use the quality's seed cost and mark the
    /// encoding unhealthy until the publisher supplies evidence.
    pub fn new(slots: &[SlotView<'_>], states: &LayerStates) -> Self {
        // Sized up front. The map is rebuilt on every allocation pass, for every
        // participant, and letting it grow from empty rehashes the whole thing
        // two or three times on the way — work proportional to the layer count,
        // repeated 10 times a second per participant, for nothing.
        let layer_count = slots.iter().map(|s| s.track.layers().len()).sum();
        let mut snaps = HashMap::with_capacity_and_hasher(layer_count, Default::default());
        let layers = slots.iter().flat_map(|slot| {
            let spatial_dd = match slot.track {
                Track::Data(data) => data.facts.require_descriptor,
                Track::Video(video) => video.uses_spatial_dd(),
                Track::Audio(_) => false,
            };
            slot.track
                .layers()
                .iter()
                .map(move |layer| (layer, spatial_dd))
        });
        snaps.extend(layers.map(|(l, spatial_dd)| {
            let stream_id = l.stream_id();
            let snap = match states.get(&stream_id) {
                Some(state) => {
                    let (bitrate_bps, stable_bitrate_bps) = state.bitrates_snapshot();
                    let mut decode_target_bps = [0u64; crate::rtp::monitor::MAX_LADDER_TARGETS];
                    for (dt, cost) in decode_target_bps.iter_mut().enumerate() {
                        *cost = state.decode_target_bps(dt);
                    }
                    LayerSnap {
                        bitrate_bps,
                        stable_bitrate_bps,
                        healthy: state.is_healthy(),
                        height: state.height(),
                        observed_height: state.observed_height,
                        decode_targets: state.decode_target_count(),
                        decode_target_heights: state.decode_target_heights,
                        temporal_only: state.temporal_only,
                        decode_target_bps,
                        full_fps: state.full_fps(),
                        spatial_dd: state.spatial_dd || (spatial_dd && !state.temporal_only),
                        spatial_ladder: state.spatial_ladder,
                    }
                }
                None => LayerSnap {
                    bitrate_bps: l.quality.seed_bitrate_bps() as f64,
                    stable_bitrate_bps: l.quality.seed_bitrate_bps() as f64,
                    healthy: false,
                    height: l.quality.fallback_height(),
                    observed_height: 0,
                    decode_targets: 1,
                    decode_target_heights: [0; crate::rtp::monitor::MAX_LADDER_TARGETS],
                    temporal_only: false,
                    decode_target_bps: [0u64; crate::rtp::monitor::MAX_LADDER_TARGETS],
                    full_fps: 0,
                    spatial_dd,
                    spatial_ladder: None,
                },
            };
            (stream_id, snap)
        }));
        // An upper bound, not an exact count: two slots may view the same
        // track, and those layers collapse to one entry.
        debug_assert!(snaps.len() <= layer_count);
        Self {
            snaps,
            unavailable: SecondaryMap::new(),
        }
    }

    fn snap(&self, layer: &TrackLayer) -> &LayerSnap {
        self.snaps.get(&layer.stream_id()).unwrap_or_else(|| {
            pulsebeam_runtime::fatal!("allocator asked for a layer snapshot it never took")
        })
    }

    /// Decode targets this encoding advertises via its Dependency Descriptor
    /// (>= 1). `1` means no scalability.
    pub fn decode_target_count(&self, layer: &TrackLayer) -> u8 {
        self.snap(layer).decode_targets
    }

    /// Cost (bps) at decode target `dt`. Mature measured partial-target costs
    /// take precedence over VLA; the full-rate reference stays declared. With
    /// neither, estimate a nested fraction of the full encoding cost.
    fn decode_target_cost(&self, layer: &TrackLayer, dt: usize) -> f64 {
        let snap = self.snap(layer);
        let count = usize::from(snap.decode_targets.max(1));
        let declared = snap.decode_target_bps.get(dt).copied().unwrap_or(0);
        if declared > 0 {
            return declared as f64;
        }
        if count <= 1 || dt.saturating_add(1) >= count {
            return snap.bitrate_bps;
        }
        let frac = 0.5 + 0.5 * (dt as f64) / (count.saturating_sub(1) as f64);
        snap.bitrate_bps * frac
    }

    /// Estimate a target's fps from the full rate and temporal nesting at its
    /// resolution. Distinct spatial targets do not halve one another's fps.
    /// With unknown dimensions, retain the conservative temporal estimate.
    fn decode_target_fps(&self, layer: &TrackLayer, dt: usize) -> u32 {
        let snap = self.snap(layer);
        let count = usize::from(snap.decode_targets.max(1));
        let height = snap.decode_target_heights.get(dt).copied().unwrap_or(0);
        let remaining = if height > 0 && !snap.temporal_only {
            (dt.saturating_add(1)..count)
                .filter(|next| snap.decode_target_heights.get(*next) == Some(&height))
                .count()
        } else {
            count.saturating_sub(1).saturating_sub(dt)
        };
        snap.full_fps
            .checked_shr(u32::try_from(remaining).unwrap_or(u32::MAX))
            .unwrap_or(0)
    }
}

/// Client-declared QoS for one subscribed stream. See `VideoOptions` in the
/// signaling proto for the authoritative semantics.
#[derive(Clone, Debug)]
pub struct SlotView<'a> {
    pub key: DownstreamSlotKey,
    pub output: VideoOutput,
    /// Preferred render height (px); the spatial floor can raise this target.
    pub max_height: u32,
    pub height_ceiling: Option<u32>,
    pub exact_target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    /// Best-effort protected render height (px); zero disables spatial protection.
    pub min_height: u32,
    /// Higher values win minimums first, then target upgrades.
    pub priority: u32,
    /// Best-effort protected frame rate (fps) for scalable streams;
    /// zero permits any temporal layer, independently of spatial protection.
    pub min_fps: u32,
    pub track: &'a Track,
    #[cfg(any(test, feature = "sim"))]
    pub current_quality: LayerQuality,
    pub current_stream: Option<StreamId>,
    pub current_decode_target: DecodeTargetSelection,
    /// Whether the slot is actually forwarding. A paused slot still reports a
    /// `current_quality` - the layer it is parked on for a quick resume - so this is what
    /// separates "already holding this layer" from "wants to start sending it again".
    pub forwarding: bool,
}

impl SlotView<'_> {
    fn protected(&self) -> bool {
        self.min_height > 0 || self.min_fps > 0
    }

    fn fairness_tier(&self) -> (u32, bool) {
        (self.priority, self.protected())
    }
}

type MinimumRank = (bool, u32, u32);
type QualityRank = (u32, u32, LayerQuality, usize);

#[derive(Clone, Copy)]
struct AllocationChoice<'a> {
    layer: &'a TrackLayer,
    target: DecodeTargetSelection,
    decode_target_index: usize,
    spatial_dd: bool,
    height: u32,
    fps: u32,
    cost: f64,
}

impl AllocationChoice<'_> {
    fn target_rank(target: DecodeTargetSelection) -> usize {
        match target {
            DecodeTargetSelection::Target(dt) => dt,
            DecodeTargetSelection::Full => usize::MAX,
        }
    }

    fn identity(&self) -> (StreamId, DecodeTargetSelection) {
        (self.layer.stream_id(), self.target)
    }

    fn minimum_rank(&self, slot: &SlotView<'_>) -> MinimumRank {
        (
            self.height >= slot.min_height && self.fps >= slot.min_fps,
            self.height.min(slot.min_height),
            self.fps.min(slot.min_fps),
        )
    }

    fn quality_rank(&self) -> QualityRank {
        (
            self.height,
            self.fps,
            self.layer.quality,
            Self::target_rank(self.target),
        )
    }

    fn rank(&self, slot: &SlotView<'_>) -> (MinimumRank, QualityRank) {
        (self.minimum_rank(slot), self.quality_rank())
    }

    fn retained_by(&self, slot: &SlotView<'_>) -> bool {
        slot.forwarding
            && slot.current_stream == Some(self.layer.stream_id())
            && if self.spatial_dd {
                self.target == slot.current_decode_target
            } else {
                self.decode_target_index <= Self::target_rank(slot.current_decode_target)
            }
    }
}

// A turn provides useful forwarding time. Rotate only
// contended tiers, not every tick: packet scheduling and stable tiers are untouched.
const FAIRNESS_TURN: Duration = Duration::from_secs(4);

#[derive(Default)]
struct AllocationFairness {
    tiers: HashMap<(u32, bool), FairnessTier>,
}

struct FairnessTier {
    offset: usize,
    since: Instant,
    contended: bool,
}

impl AllocationFairness {
    fn order(&mut self, slots: &mut [SlotView<'_>], now: Instant) {
        slots.sort_by(AllocationEngine::priority_order);
        self.tiers
            .retain(|key, _| slots.iter().any(|slot| slot.fairness_tier() == *key));
        for tier in slots.chunk_by_mut(|a, b| a.fairness_tier() == b.fairness_tier()) {
            let Some(first) = tier.first() else {
                continue;
            };
            let state = self
                .tiers
                .entry(first.fairness_tier())
                .or_insert(FairnessTier {
                    offset: 0,
                    since: now,
                    contended: false,
                });
            if state.contended && now.saturating_duration_since(state.since) >= FAIRNESS_TURN {
                state.offset = state
                    .offset
                    .saturating_add(1)
                    .checked_rem(tier.len())
                    .unwrap_or_default();
                state.since = now;
            }
            tier.rotate_left(state.offset.checked_rem(tier.len()).unwrap_or_default());
        }
    }

    fn observe<'a>(
        &mut self,
        slots: &[SlotView<'a>],
        engine: &AllocationEngine,
        decisions: &SecondaryMap<DownstreamSlotKey, AllocationDecision<'a>>,
        budget: Bitrate,
        now: Instant,
    ) {
        for tier in slots.chunk_by(|a, b| a.fairness_tier() == b.fairness_tier()) {
            let Some(first) = tier.first() else {
                continue;
            };
            let contended = tier.iter().any(|slot| {
                if !engine.eligible_but_unfunded(slot) {
                    return false;
                }
                let identity = match decisions.get(slot.key) {
                    Some(AllocationDecision::Pause(_, _)) => return true,
                    Some(AllocationDecision::Forward(layer, _)) => {
                        (layer.stream_id(), DecodeTargetSelection::Full)
                    }
                    Some(AllocationDecision::ForwardTarget(layer, target, _)) => {
                        (layer.stream_id(), *target)
                    }
                    None => return false,
                };
                let choices = engine.choices(slot);
                let minimum_can_fit = AllocationEngine::minimum_choice(
                    &choices,
                    slot,
                    budget.as_f64(),
                    ResumeGate::default(),
                )
                .is_some_and(|choice| choice.minimum_rank(slot).0);
                slot.protected()
                    && minimum_can_fit
                    && !choices
                        .iter()
                        .any(|choice| choice.identity() == identity && choice.minimum_rank(slot).0)
            });
            let state = self
                .tiers
                .get_mut(&first.fairness_tier())
                .unwrap_or_else(|| {
                    pulsebeam_runtime::fatal!("allocation tier must have a fairness turn")
                });
            if !contended || !state.contended {
                state.since = now;
            }
            state.contended = contended;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AllocationDecision<'a> {
    /// Forward this encoding at full quality (every frame).
    Forward(&'a TrackLayer, Bitrate),
    /// Forward this scalable encoding at a lowered decode target — shedding
    /// temporal layers to fit the budget, one step at a time, instead of dropping
    /// to a coarser simulcast encoding or pausing. Requires a Dependency
    /// Descriptor; the target is a specific decode target (never `Full`).
    ForwardTarget(&'a TrackLayer, DecodeTargetSelection, Bitrate),
    Pause(&'a TrackLayer, Bitrate),
}

impl<'a> std::fmt::Display for AllocationDecision<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AllocationDecision::Forward(layer, bitrate) => {
                write!(f, "Forward({layer} @ {bitrate})")
            }
            AllocationDecision::ForwardTarget(layer, target, bitrate) => {
                write!(f, "ForwardTarget({layer} {target:?} @ {bitrate})")
            }
            AllocationDecision::Pause(layer, needed) => {
                write!(f, "Pause({layer} needs {needed})")
            }
        }
    }
}

impl AllocationEngine {
    const RESERVE_FRACTION: f64 = 0.10;
    const UPGRADE_RESERVE_FRACTION: f64 = Self::RESERVE_FRACTION;

    /// Frame height (px) used for spatial gating.
    fn height(&self, layer: &TrackLayer) -> u32 {
        let height = self.snap(layer).height;
        debug_assert_ne!(height, 0);
        height
    }

    /// Shortest declared/fallback height among a track's layers. A layer at
    /// this height can never be excluded by spatial gating — there is nothing
    /// shorter to fall back to.
    fn min_track_height(&self, track: &Track) -> u32 {
        track
            .layers()
            .iter()
            .map(|l| self.height(l))
            .min()
            .unwrap_or_default()
    }

    /// Whether a layer is permitted by the client's spatial request.
    ///
    /// A request that falls between two tiers is satisfied by rounding *up*, not down: a viewer
    /// asking for 540p on a q/h/f (180/360/720) ladder should be handed 720p, not the softer
    /// 360p. The ceiling is therefore the smallest layer height at or above the request, which
    /// also subsumes the all-taller-layers case (e.g. screen-share tiers that only differ in fps)
    /// - the smallest layer is always eligible rather than every layer being rejected.
    fn spatially_allowed(&self, slot: &SlotView<'_>, layer: &TrackLayer) -> bool {
        let request = slot
            .max_height
            .max(slot.min_height)
            .max(self.min_track_height(slot.track));
        let ceiling = slot
            .track
            .layers()
            .iter()
            .map(|l| self.height(l))
            .filter(|&h| h >= request)
            .min()
            .unwrap_or(request);
        self.height(layer) <= ceiling
    }

    /// Whether a layer may currently be forwarded or switched into.
    fn eligible(&self, slot: &SlotView<'_>, layer: &TrackLayer) -> bool {
        let bitrate = self.cost(layer);
        debug_assert!(bitrate.is_finite());
        debug_assert!(bitrate >= 0.0);
        self.spatially_allowed(slot, layer) && self.snap(layer).healthy && bitrate > 0.0
    }

    fn cost(&self, layer: &TrackLayer) -> f64 {
        self.snap(layer).bitrate_bps
    }

    fn stable_cost(&self, layer: &TrackLayer) -> f64 {
        self.snap(layer).stable_bitrate_bps
    }

    /// Lowest healthy layer ignoring the spatial constraint. Used as a
    /// last-resort fallback when all spatially-allowed layers are inactive
    /// (e.g. "f"/"h"/"q" negotiated but only "f" and "h" are active and the
    /// client requests a height that only "q" would satisfy).
    fn closest_healthy<'a>(&self, slot: &'a SlotView<'a>) -> Option<&'a TrackLayer> {
        slot.track
            .layers()
            .iter()
            .filter(|layer| self.snap(layer).healthy && self.cost(layer) > 0.0)
            .min_by_key(|l| l.quality)
    }

    /// No encoding of this track currently measures healthy — the publisher's
    /// uplink is in trouble, as distinct from the subscriber's downlink being
    /// short of budget or an encoding simply carrying no bytes.
    fn nothing_healthy(&self, slot: &SlotView<'_>) -> bool {
        !slot.track.layers().iter().any(|l| self.snap(l).healthy)
    }

    /// The bottom rung of the ladder the client's spatial request allows,
    /// ignoring health and bitrate. Health measures the *publisher's* uplink, so
    /// it is never a reason to refuse a slot every candidate — it only ranks
    /// them.
    fn lowest_ladder<'a>(&self, slot: &'a SlotView<'a>) -> Option<&'a TrackLayer> {
        slot.track
            .layers()
            .iter()
            .filter(|layer| self.spatially_allowed(slot, layer))
            .min_by_key(|layer| layer.quality)
    }

    /// A legal layer to retain as the pause target even when no layer is
    /// currently healthy enough to forward. Falls back to the lowest healthy
    /// layer (closest rank) when no spatially-allowed layer exists.
    fn pause_target<'a>(&self, slot: &'a SlotView<'a>) -> Option<&'a TrackLayer> {
        let target = slot
            .track
            .layers()
            .iter()
            .filter(|layer| self.eligible(slot, layer))
            .min_by_key(|layer| layer.quality)
            .or_else(|| self.closest_healthy(slot))
            .or_else(|| self.lowest_ladder(slot))
            // A parked layer is not forwarded. Keep a pause decision even when
            // no source layer can satisfy the requested spatial floor.
            .or_else(|| slot.track.layers().iter().min_by_key(|layer| layer.quality));
        debug_assert!(
            self.closest_healthy(slot).is_none()
                || target.is_some_and(|layer| self.snap(layer).healthy)
        );
        target
    }

    /// Whether this slot wanted a layer the viewer actually allows and could
    /// not be given one.
    ///
    /// `pause_target` deliberately falls back past the eligibility filter so a
    /// paused slot still names something to resume at, which means a `Pause`
    /// alone does not distinguish "the budget refused it" from "the viewer
    /// asked for it to be off". Only the first is starvation.
    fn eligible_but_unfunded(&self, slot: &SlotView<'_>) -> bool {
        !self.nothing_healthy(slot) && !self.choices(slot).is_empty()
    }

    /// Stable priority order; protected and optional peers take separate fair turns.
    pub fn priority_order(a: &SlotView<'_>, b: &SlotView<'_>) -> Ordering {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.protected().cmp(&a.protected()))
            .then_with(|| a.output.cmp(&b.output))
    }

    /// Target demand stays independent of the constrained allocation, so BWE
    /// can discover capacity instead of locking onto a degraded sending rate.
    pub fn run_desired(&self, slots: &[SlotView<'_>]) -> Bitrate {
        let total: f64 = slots
            .iter()
            .filter_map(|slot| {
                self.choices(slot)
                    .into_iter()
                    .map(|choice| choice.cost)
                    .max_by(f64::total_cmp)
            })
            .sum();
        Bitrate::from(crate::bitrate::saturating_bps(
            total / (1.0 - Self::RESERVE_FRACTION),
        ))
    }

    fn used_bitrate(
        decisions: &SecondaryMap<DownstreamSlotKey, AllocationDecision<'_>>,
    ) -> Bitrate {
        let total = decisions
            .values()
            .filter_map(|decision| match decision {
                AllocationDecision::Forward(_, bitrate)
                | AllocationDecision::ForwardTarget(_, _, bitrate) => Some(bitrate.as_f64()),
                AllocationDecision::Pause(_, _) => None,
            })
            .sum::<f64>();
        Bitrate::from(crate::bitrate::saturating_bps(total))
    }

    fn forwarded_target_index(&self, decision: &AllocationDecision<'_>) -> Option<usize> {
        match decision {
            AllocationDecision::Forward(layer, _)
            | AllocationDecision::ForwardTarget(layer, DecodeTargetSelection::Full, _) => Some(
                usize::from(self.decode_target_count(layer).saturating_sub(1)),
            ),
            AllocationDecision::ForwardTarget(_, DecodeTargetSelection::Target(target), _) => {
                Some(*target)
            }
            AllocationDecision::Pause(..) => None,
        }
    }

    fn can_bridge_fabric(&self, slot: &SlotView<'_>, decision: &AllocationDecision<'_>) -> bool {
        let (layer, target) = match decision {
            AllocationDecision::Forward(layer, _) => (*layer, DecodeTargetSelection::Full),
            AllocationDecision::ForwardTarget(layer, target, _) => (*layer, *target),
            AllocationDecision::Pause(..) => return false,
        };
        let Some(current) = slot.current_stream else {
            return false;
        };
        if !self.snap(layer).spatial_dd
            && current == layer.stream_id()
            && self.forwarded_target_index(decision).is_some_and(|next| {
                next <= AllocationChoice::target_rank(slot.current_decode_target)
            })
        {
            return false;
        }
        // The old encoding may run only while it still fits the charged
        // allocation and is legal under the current height policy.
        let choices = self.choices(slot);
        let Some(next) = choices
            .iter()
            .find(|choice| choice.identity() == (layer.stream_id(), target))
        else {
            return false;
        };
        choices.iter().any(|active| {
            active.retained_by(slot)
                && match slot.current_decode_target {
                    DecodeTargetSelection::Full => active.target == DecodeTargetSelection::Full,
                    DecodeTargetSelection::Target(idx) => active.decode_target_index == idx,
                }
                && active.cost <= next.cost
                && active.rank(slot) < next.rank(slot)
        })
    }

    fn spatial_choices<'a>(
        &self,
        slot: &SlotView<'a>,
        layer: &'a TrackLayer,
    ) -> impl Iterator<Item = AllocationChoice<'a>> {
        let snap = self.snap(layer);
        let ladder = snap.spatial_ladder;
        let fallback = snap
            .decode_target_heights
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, height)| *height > 0)
            .min_by_key(|&(_, height)| height)
            .unwrap_or((0, 0));
        (0..crate::rtp::monitor::MAX_LADDER_TARGETS).filter_map(move |dt| {
            let (height, cost, fps) = match ladder {
                Some(ladder) if ladder.context.active_targets & (1 << dt) != 0 => {
                    let (height, fps, bps) = ladder.target(dt)?;
                    (height, f64::from(bps), fps)
                }
                None if dt == fallback.0 => (fallback.1, snap.stable_bitrate_bps, 0),
                _ => return None,
            };
            let height = u32::from(height);
            if cost <= 0.0
                || slot
                    .height_ceiling
                    .is_some_and(|ceil| height == 0 || height > ceil)
            {
                return None;
            }
            Some(AllocationChoice {
                layer,
                target: DecodeTargetSelection::Target(dt),
                decode_target_index: dt,
                spatial_dd: true,
                height,
                fps: u32::from(fps),
                cost,
            })
        })
    }

    fn choices<'a>(&self, slot: &SlotView<'a>) -> Vec<AllocationChoice<'a>> {
        let fallback = self.nothing_healthy(slot);
        let lowest = self.lowest_ladder(slot);
        let mut choices = Vec::new();
        let unavailable = self.unavailable.get(slot.key);
        for layer in slot.track.layers() {
            if unavailable == Some(&layer.stream_id()) {
                continue;
            }
            if self.snap(layer).spatial_dd {
                choices.extend(self.spatial_choices(slot, layer));
                continue;
            }
            if !(self.snap(layer).healthy && self.cost(layer) > 0.0
                || fallback && Some(layer) == lowest)
            {
                continue;
            }
            let snap = self.snap(layer);
            let count = usize::from(self.decode_target_count(layer));
            for dt in 0..count {
                let full = dt.saturating_add(1) == count;
                if fallback && !full {
                    continue;
                }
                let mut height = if full {
                    snap.height
                } else {
                    match snap.decode_target_heights.get(dt).copied().unwrap_or(0) {
                        1 if snap.temporal_only => snap.height,
                        height => u32::from(height),
                    }
                };
                if let Some(ceiling) = slot.height_ceiling {
                    height = snap
                        .decode_target_heights
                        .get(dt)
                        .copied()
                        .filter(|height| *height > 0 && !(snap.temporal_only && *height == 1))
                        .map(u32::from)
                        .unwrap_or(snap.observed_height);
                    if height == 0 || height > ceiling {
                        continue;
                    }
                }
                let cost = self.decode_target_cost(layer, dt);
                // VLA target costs are cumulative. Scale their proportions by
                // the stable full-encoding cost, just like simulcast decisions.
                let full_cost = self.decode_target_cost(layer, count.saturating_sub(1));
                let stable_cost = if full_cost > 0.0 {
                    self.stable_cost(layer) * cost / full_cost
                } else {
                    self.stable_cost(layer)
                };
                if stable_cost <= 0.0 {
                    continue;
                }
                choices.push(AllocationChoice {
                    layer,
                    target: if full {
                        DecodeTargetSelection::Full
                    } else {
                        DecodeTargetSelection::Target(dt)
                    },
                    decode_target_index: dt,
                    spatial_dd: false,
                    height,
                    fps: self.decode_target_fps(layer, dt),
                    cost: stable_cost,
                });
            }
        }
        if let Some(target) = slot.exact_target {
            choices.retain(|choice| choice.decode_target_index == usize::from(target.index()));
        }
        // Round up to the nearest available render height, including spatial
        // decode targets. An inactive small simulcast encoding must not mask a
        // healthy larger encoding's usable low-resolution decode target.
        let request = slot.max_height.max(slot.min_height);
        let mut ceiling = choices
            .iter()
            .map(|choice| choice.height)
            .filter(|height| *height > 0 && *height >= request)
            .min()
            .unwrap_or(request);
        // A frame-rate minimum may require a taller encoding than the spatial
        // target. Keep that joint minimum available before gating upgrades.
        if slot.protected()
            && let Some(minimum) =
                Self::minimum_choice(&choices, slot, f64::INFINITY, ResumeGate::default())
            && minimum.minimum_rank(slot).0
        {
            ceiling = ceiling.max(minimum.height);
        }
        choices.retain(|choice| choice.height <= ceiling);
        choices
    }

    fn minimum_choice<'a>(
        choices: &[AllocationChoice<'a>],
        slot: &SlotView<'_>,
        budget: f64,
        gate: ResumeGate,
    ) -> Option<AllocationChoice<'a>> {
        choices
            .iter()
            .copied()
            .filter(|choice| choice.cost + gate.extra_cost(choice.cost) <= budget)
            .max_by(|a, b| {
                a.minimum_rank(slot)
                    .cmp(&b.minimum_rank(slot))
                    .then_with(|| {
                        if slot.min_fps > 0
                            && a.fps == 0
                            && b.fps == 0
                            && !a.spatial_dd
                            && !b.spatial_dd
                        {
                            AllocationChoice::target_rank(a.target)
                                .cmp(&AllocationChoice::target_rank(b.target))
                        } else {
                            Ordering::Equal
                        }
                    })
                    .then_with(|| b.cost.total_cmp(&a.cost))
                    .then_with(|| b.quality_rank().cmp(&a.quality_rank()))
            })
    }

    fn resume_gate(
        slot: &SlotView<'_>,
        gates: &SecondaryMap<DownstreamSlotKey, ResumeGate>,
        enforce_minimum: bool,
    ) -> ResumeGate {
        if slot.forwarding || enforce_minimum {
            ResumeGate::default()
        } else {
            gates.get(slot.key).copied().unwrap_or_default()
        }
    }

    #[cfg(test)]
    fn run_compute<'a>(
        &self,
        bwe: Bitrate,
        slots: &'a [SlotView<'a>],
    ) -> SecondaryMap<DownstreamSlotKey, AllocationDecision<'a>> {
        self.run_compute_with_resume(bwe, slots, &mut SecondaryMap::new())
    }

    /// Reserve protected minimums across all priorities before spending on
    /// targets. Budget is charged from one frozen snapshot; neither phase runs
    /// on the packet scheduling path.
    fn run_compute_with_resume<'a>(
        &self,
        bwe: Bitrate,
        slots: &'a [SlotView<'a>],
        resume_gates: &mut SecondaryMap<DownstreamSlotKey, ResumeGate>,
    ) -> SecondaryMap<DownstreamSlotKey, AllocationDecision<'a>> {
        debug_assert!(
            slots.is_sorted_by(|a, b| a.priority >= b.priority),
            "compute expects descending priority tiers",
        );
        let choices: SecondaryMap<_, _> = slots
            .iter()
            .map(|slot| (slot.key, self.choices(slot)))
            .collect();
        let choices_for = |key| {
            choices
                .get(key)
                .unwrap_or_else(|| {
                    pulsebeam_runtime::fatal!("allocation slot must have snapshotted choices")
                })
                .as_slice()
        };
        let minimum = choices
            .values()
            .flatten()
            .map(|choice| choice.cost)
            .min_by(f64::total_cmp)
            .unwrap_or_default();
        // Native BitrateAllocator::LowRateAllocation enforces a producer's minimum
        // for positive targets (326fd06, default suspend_below_min_bitrate=false).
        // This aggregate producer needs one eligible base layer, not a new BWE.
        let enforce_minimum = bwe > Bitrate::ZERO && bwe.as_f64() < minimum;
        let mut budget = if enforce_minimum {
            minimum
        } else {
            bwe.as_f64()
        };
        let reserve = if enforce_minimum {
            0.0
        } else {
            bwe.as_f64() * Self::UPGRADE_RESERVE_FRACTION
        };
        let mut planned: SecondaryMap<_, AllocationChoice<'a>> = SecondaryMap::new();

        // Higher-priority minimums win scarcity, but even the lowest-priority
        // feasible minimum outranks the highest-priority speculative upgrade.
        for slot in slots.iter().filter(|slot| slot.protected()) {
            let gate = Self::resume_gate(slot, resume_gates, enforce_minimum);
            if let Some(choice) = Self::minimum_choice(choices_for(slot.key), slot, budget, gate) {
                budget -= choice.cost + gate.extra_cost(choice.cost);
                planned.insert(slot.key, choice);
            }
        }

        for tier in slots.chunk_by(|a, b| a.priority == b.priority) {
            // Optional streams have no reservation. Within one priority tier,
            // give each an affordable base before upgrading any of its peers.
            for slot in tier.iter().filter(|slot| !slot.protected()) {
                let gate = Self::resume_gate(slot, resume_gates, enforce_minimum);
                if let Some(choice) = choices_for(slot.key)
                    .iter()
                    .copied()
                    .filter(|choice| choice.cost + gate.extra_cost(choice.cost) <= budget)
                    .min_by(|a, b| a.cost.total_cmp(&b.cost))
                {
                    budget -= choice.cost + gate.extra_cost(choice.cost);
                    planned.insert(slot.key, choice);
                }
            }

            for slot in tier {
                let Some(mut current) = planned.get(slot.key).copied() else {
                    continue;
                };
                // Retention may use headroom, never another stream's reserved
                // minimum or more than the estimate. New upgrades must leave
                // headroom: this is the asymmetric downgrade/upgrade dead band.
                if let Some(retained) = choices_for(slot.key)
                    .iter()
                    .copied()
                    .filter(|choice| choice.retained_by(slot))
                    .filter(|choice| choice.rank(slot) > current.rank(slot))
                    .filter(|choice| choice.cost - current.cost <= budget)
                    .max_by_key(|choice| choice.rank(slot))
                {
                    budget -= retained.cost - current.cost;
                    current = retained;
                }
                // At most one new rung per pass. Recover an existing rung
                // immediately when affordable, then climb conservatively.
                if let Some(upgrade) = choices_for(slot.key)
                    .iter()
                    .copied()
                    .filter(|choice| choice.rank(slot) > current.rank(slot))
                    .filter(|choice| {
                        let step = choice.cost - current.cost;
                        step <= 0.0 || step + reserve <= budget
                    })
                    .min_by(|a, b| {
                        // A spatial switch awaits a qualified decoder entry.
                        // Stage the best affordable target in one transition.
                        let order = a.rank(slot).cmp(&b.rank(slot));
                        if current.spatial_dd {
                            order.reverse()
                        } else {
                            order
                        }
                    })
                {
                    budget -= upgrade.cost - current.cost;
                    current = upgrade;
                }
                planned.insert(slot.key, current);
            }
        }

        for slot in slots {
            resume_gates.insert(
                slot.key,
                ResumeGate {
                    required: !planned.contains_key(slot.key),
                },
            );
        }
        slots
            .iter()
            .filter_map(|slot| {
                let decision = if let Some(choice) = planned.get(slot.key) {
                    match choice.target {
                        DecodeTargetSelection::Full => AllocationDecision::Forward(
                            choice.layer,
                            Bitrate::from(crate::bitrate::saturating_bps(self.cost(choice.layer))),
                        ),
                        DecodeTargetSelection::Target(dt) => AllocationDecision::ForwardTarget(
                            choice.layer,
                            choice.target,
                            Bitrate::from(crate::bitrate::saturating_bps(if choice.spatial_dd {
                                choice.cost
                            } else {
                                self.decode_target_cost(choice.layer, dt)
                            })),
                        ),
                    }
                } else {
                    let layer = self.pause_target(slot)?;
                    AllocationDecision::Pause(
                        layer,
                        Bitrate::from(crate::bitrate::saturating_bps(
                            choices_for(slot.key)
                                .iter()
                                .map(|choice| choice.cost)
                                .min_by(f64::total_cmp)
                                .unwrap_or_else(|| self.cost(layer)),
                        )),
                    )
                };
                Some((slot.key, decision))
            })
            .collect()
    }
}

#[cfg(test)]
mod allocation_tests;

#[cfg(test)]
mod alloc_test_support {
    // Tests assert by panicking; the process ending is the mechanism.
    use super::*;
    use crate::entity::ParticipantId;
    use crate::media::Rid;
    use crate::rtp::monitor::StreamStats;
    use crate::track::UpstreamTrack;
    use crate::track::test_utils::make_video_track;

    /// Measurement handles standing in for what the publishing endpoint would
    /// have supplied. Seeded active, which is what the old `inactive(false)`
    /// loops did.
    pub(super) fn states_for(track: &Track) -> LayerStates {
        track
            .layers()
            .iter()
            .map(|l| {
                (
                    l.stream_id(),
                    StreamStats::new(
                        false,
                        l.quality.seed_bitrate_bps(),
                        l.quality.fallback_height(),
                    ),
                )
            })
            .collect()
    }

    pub(super) fn video_track_with_states(
        pid: ParticipantId,
        mid: Mid,
        layers: Vec<Rid>,
    ) -> (UpstreamTrack, Track, LayerStates) {
        let (tx, track) = make_video_track(pid, crate::entity::ConnectionId::new(), mid, layers);
        let states = states_for(&track);
        (tx, track, states)
    }

    /// Measurements are values now, so a test that adjusts one mutates it in
    /// place rather than reaching through a shared handle.
    pub(super) fn state_of_mut<'a>(
        states: &'a mut LayerStates,
        layer: &TrackLayer,
    ) -> &'a mut StreamStats {
        states
            .get_mut(&layer.stream_id())
            .expect("layer must have seeded state")
    }
}

#[cfg(test)]
mod assignment_tests {
    // Tests assert by panicking; the process ending is the mechanism.
    use super::alloc_test_support::*;
    use super::*;
    use crate::entity::{ConnectionId, PublicationKey, TrackKind};
    use crate::track::LayerQuality;

    use crate::bitrate::Bitrate;
    use crate::media::{Mid, Rid};

    struct TestTracks {
        pub ids: Vec<PublicationKey>,
    }

    fn test_ctx() -> LogCtx {
        LogCtx {
            connection_id: ConnectionId::new(),
        }
    }

    fn setup_allocator() -> VideoAllocator {
        VideoAllocator::new(test_ctx())
    }

    fn add_tracks(allocator: &mut VideoAllocator, count: usize) -> TestTracks {
        let pid = crate::entity::fixture_participant_id();

        let mut ids = Vec::new();

        for i in 0..count {
            let mid = Mid::new(&format!("v{i}")[..]).unwrap();
            let (tx, track, states) = video_track_with_states(pid, mid, vec![]);
            let meta = tx.meta;

            ids.push(meta.id);
            allocator.seed_layer_states(&states);
            allocator.add_track(Track::video(meta, track.layers().to_vec()));
        }

        TestTracks { ids }
    }

    fn add_slots(allocator: &mut VideoAllocator, count: usize) {
        for i in 0..count {
            allocator.add_slot(SlotConfig {
                mid: Mid::new(&format!("s{i}")[..]).unwrap(),
                ..SlotConfig::default()
            });
        }
    }

    #[test]
    fn allocation_snapshot_exposes_per_encoding_decode_target_count() {
        let pid = crate::entity::fixture_participant_id();
        let (tx, built, mut states) = video_track_with_states(
            pid,
            Mid::new("v0").unwrap(),
            vec![Rid::new("q").unwrap(), Rid::new("h").unwrap()],
        );
        let track = Track::video(tx.meta, built.layers().to_vec());

        // The "h" encoding advertises three decode targets (L1T3); "q", none.
        let scalable = track.by_quality(LayerQuality::Medium).unwrap();
        state_of_mut(&mut states, scalable).set_decode_target_count(3);
        let plain = track.by_quality(LayerQuality::Low).unwrap();

        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let view = SlotView {
            key: keys.insert(()),
            output: Mid::new("s0").unwrap().into(),
            max_height: 720,
            height_ceiling: None,
            exact_target: None,
            min_height: 0,
            min_fps: 0,
            priority: 0,
            track: &track,
            current_stream: track
                .by_quality(LayerQuality::Low)
                .map(TrackLayer::stream_id),
            current_quality: LayerQuality::Low,
            current_decode_target: DecodeTargetSelection::Full,
            forwarding: true,
        };
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);

        assert_eq!(
            engine.decode_target_count(scalable),
            3,
            "the allocator sees the scalable encoding's decode targets"
        );
        assert_eq!(
            engine.decode_target_count(plain),
            1,
            "a non-scalable encoding is a single rung"
        );
        let mut same_quality = scalable.clone();
        same_quality.quality = plain.quality;
        let mut choice = AllocationChoice {
            layer: &same_quality,
            target: DecodeTargetSelection::Full,
            decode_target_index: 2,
            spatial_dd: false,
            height: 360,
            fps: 30,
            cost: 1.0,
        };
        assert!(!choice.retained_by(&view));
        let mut active = SlotView {
            current_stream: Some(scalable.stream_id()),
            ..view
        };
        assert!(choice.retained_by(&active));
        active.current_decode_target = DecodeTargetSelection::Target(0);
        assert!(!choice.retained_by(&active));
        choice.target = DecodeTargetSelection::Target(0);
        choice.decode_target_index = 0;
        assert!(choice.retained_by(&active));
        let plain_active = SlotView {
            current_stream: Some(plain.stream_id()),
            ..active
        };
        let plain_full = AllocationChoice {
            layer: plain,
            target: DecodeTargetSelection::Full,
            ..choice
        };
        assert!(
            plain_full.retained_by(&plain_active),
            "target 0 holds the only rung of a single-target encoding"
        );
    }

    #[test]
    fn native_h264_t1_capacity_does_not_create_cheaper_temporal_choices() {
        let (tx, built, mut states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::new("v0").unwrap(),
            vec![Rid::new("f").unwrap()],
        );
        let track = Track::video(tx.meta, built.layers().to_vec());
        let single = track.by_quality(LayerQuality::Low).unwrap();
        let state = state_of_mut(&mut states, single);
        state.bitrate(1_000_000).set_height(720);
        state.decode_targets = 4;
        state.temporal_only = true;
        state.decode_target_heights = [1; crate::rtp::monitor::MAX_LADDER_TARGETS];
        state.set_temporal_ladder(&[1000], 30);
        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let view = SlotView {
            key: keys.insert(()),
            output: Mid::new("s0").unwrap().into(),
            max_height: 720,
            height_ceiling: None,
            exact_target: None,
            min_height: 720,
            min_fps: 0,
            priority: 10,
            track: &track,
            current_stream: track
                .by_quality(LayerQuality::Low)
                .map(TrackLayer::stream_id),
            current_quality: LayerQuality::Low,
            current_decode_target: DecodeTargetSelection::Full,
            forwarding: true,
        };
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
        let choices = engine.choices(&view);
        assert_eq!(engine.decode_target_count(single), 1);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].target, DecodeTargetSelection::Full);
        assert_eq!(choices[0].cost, 1_000_000.0);
        assert_eq!((choices[0].height, choices[0].fps), (720, 30));

        state_of_mut(&mut states, single).set_temporal_ladder(&[250, 500, 1000], 30);
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
        assert_eq!(engine.decode_target_count(single), 3);
        assert_eq!(
            engine
                .choices(&view)
                .iter()
                .map(|choice| choice.cost)
                .collect::<Vec<_>>(),
            [250_000.0, 500_000.0, 1_000_000.0]
        );
    }

    #[test]
    fn congestion_resume_uses_native_minimum_headroom_without_dwell() {
        let (tx, built, mut states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::new("v0").unwrap(),
            vec![Rid::new("f").unwrap()],
        );
        let track = Track::video(tx.meta, built.layers().to_vec());
        let single = track.by_quality(LayerQuality::Low).unwrap();
        state_of_mut(&mut states, single)
            .update_for_test()
            .bitrate(2_000_000)
            .set_height(720);
        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let focused = keys.insert(());
        let background = keys.insert(());
        let views = [
            SlotView {
                key: focused,
                output: Mid::new("s0").unwrap().into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 200,
                track: &track,
                current_stream: track
                    .by_quality(LayerQuality::Low)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::Low,
                current_decode_target: DecodeTargetSelection::Full,
                forwarding: true,
            },
            SlotView {
                key: background,
                output: Mid::new("s1").unwrap().into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 10,
                track: &track,
                current_stream: track
                    .by_quality(LayerQuality::Low)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::Low,
                current_decode_target: DecodeTargetSelection::Full,
                forwarding: false,
            },
        ];
        let engine = AllocationEngine::new(&views, &states);
        let mut gates = SecondaryMap::new();
        gates.insert(background, ResumeGate { required: true });
        let demand = engine.run_desired(&views);
        for (bandwidth, admitted) in [
            (4_199_999, false),
            (4_200_000, true),
            (3_000_000, false),
            (4_200_000, true),
        ] {
            gates.insert(background, ResumeGate { required: true });
            let decisions =
                engine.run_compute_with_resume(Bitrate::from(bandwidth), &views, &mut gates);
            assert_eq!(
                matches!(
                    decisions.get(background),
                    Some(AllocationDecision::Forward(_, _))
                ),
                admitted,
            );
            assert!(matches!(
                decisions.get(focused),
                Some(AllocationDecision::Forward(_, _))
            ));
            assert_eq!(
                AllocationEngine::used_bitrate(&decisions),
                Bitrate::from(if admitted { 4_000_000 } else { 2_000_000 }),
            );
            assert_eq!(engine.run_desired(&views), demand);
        }

        gates.insert(background, ResumeGate::default());
        let initial = engine.run_compute_with_resume(Bitrate::from(4_000_000), &views, &mut gates);
        assert!(matches!(
            initial.get(background),
            Some(AllocationDecision::Forward(_, _))
        ));
    }

    #[test]
    fn congestion_resume_selects_temporal_target_with_reserve() {
        let (tx, built, mut states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::new("v0").unwrap(),
            vec![Rid::new("f").unwrap()],
        );
        let focus = Track::video(tx.meta, built.layers().to_vec());
        let focus_layer = focus.by_quality(LayerQuality::Low).unwrap();
        state_of_mut(&mut states, focus_layer)
            .update_for_test()
            .bitrate(820_000)
            .set_height(720);
        let (tx, built, background_states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::new("v1").unwrap(),
            vec![Rid::new("f").unwrap()],
        );
        states.extend(background_states);
        let background = Track::video(tx.meta, built.layers().to_vec());
        let background_layer = background.by_quality(LayerQuality::Low).unwrap();
        let state = state_of_mut(&mut states, background_layer);
        state.update_for_test().bitrate(300_000).set_height(720);
        state.set_decode_target_count(3);
        state.decode_target_kbps = [50, 150, 300];
        state.decode_target_heights = [720; 3];

        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let focused_key = keys.insert(());
        let background_key = keys.insert(());
        let views = [
            SlotView {
                key: focused_key,
                output: Mid::new("s0").unwrap().into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 200,
                track: &focus,
                current_stream: focus
                    .by_quality(LayerQuality::Low)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::Low,
                current_decode_target: DecodeTargetSelection::Full,
                forwarding: true,
            },
            SlotView {
                key: background_key,
                output: Mid::new("s1").unwrap().into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 10,
                track: &background,
                current_stream: background
                    .by_quality(LayerQuality::Low)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::Low,
                current_decode_target: DecodeTargetSelection::Full,
                forwarding: false,
            },
        ];
        let engine = AllocationEngine::new(&views, &states);
        let mut gates = SecondaryMap::new();
        gates.insert(background_key, ResumeGate { required: true });
        for (bandwidth, admitted) in [(889_999, false), (890_000, true), (1_000_000, true)] {
            gates.insert(background_key, ResumeGate { required: true });
            let decisions =
                engine.run_compute_with_resume(Bitrate::from(bandwidth), &views, &mut gates);
            assert_eq!(
                matches!(
                    decisions.get(background_key),
                    Some(AllocationDecision::ForwardTarget(
                        _,
                        DecodeTargetSelection::Target(0),
                        _,
                    ))
                ),
                admitted,
            );
            assert_eq!(
                AllocationEngine::used_bitrate(&decisions),
                Bitrate::from(if admitted { 870_000 } else { 820_000 }),
            );
        }
    }

    #[test]
    fn retention_uses_headroom_without_overspending_the_estimate() {
        let pid = crate::entity::fixture_participant_id();
        let (tx, built, mut states) = video_track_with_states(
            pid,
            Mid::new("v0").unwrap(),
            vec![
                Rid::new("q").unwrap(),
                Rid::new("h").unwrap(),
                Rid::new("f").unwrap(),
            ],
        );
        let track = Track::video(tx.meta, built.layers().to_vec());
        let high = track.by_quality(LayerQuality::High).unwrap();
        state_of_mut(&mut states, high)
            .update_for_test()
            .bitrate(2_000_000);

        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let key = keys.insert(());
        let view = SlotView {
            key,
            output: Mid::new("s0").unwrap().into(),
            max_height: 720,
            height_ceiling: None,
            exact_target: None,
            min_height: 720,
            min_fps: 0,
            priority: 0,
            track: &track,
            current_stream: track
                .by_quality(LayerQuality::High)
                .map(TrackLayer::stream_id),
            current_quality: LayerQuality::High,
            current_decode_target: DecodeTargetSelection::Full,
            forwarding: true,
        };
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);

        let retained = engine.run_compute(Bitrate::from(2_000_000), std::slice::from_ref(&view));
        assert!(matches!(
            retained.get(key),
            Some(AllocationDecision::Forward(layer, _)) if layer.quality == LayerQuality::High
        ));

        let downgraded = engine.run_compute(Bitrate::from(1_990_000), std::slice::from_ref(&view));
        assert!(!matches!(
            downgraded.get(key),
            Some(AllocationDecision::Forward(layer, _)) if layer.quality == LayerQuality::High
        ));
    }

    #[test]
    fn spatial_minimum_raises_target_and_degrades_when_source_cannot_meet_it() {
        let pid = crate::entity::fixture_participant_id();
        let (tx, built, mut states) = video_track_with_states(
            pid,
            Mid::new("v0").unwrap(),
            vec![
                Rid::new("q").unwrap(),
                Rid::new("h").unwrap(),
                Rid::new("f").unwrap(),
            ],
        );
        let track = Track::video(tx.meta, built.layers().to_vec());
        let high = track.by_quality(LayerQuality::High).unwrap();
        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let key = keys.insert(());
        let mut view = SlotView {
            key,
            output: Mid::new("s0").unwrap().into(),
            max_height: 360,
            height_ceiling: None,
            exact_target: None,
            min_height: 720,
            min_fps: 0,
            priority: 0,
            track: &track,
            current_stream: track
                .by_quality(LayerQuality::Low)
                .map(TrackLayer::stream_id),
            current_quality: LayerQuality::Low,
            current_decode_target: DecodeTargetSelection::Full,
            forwarding: false,
        };

        for target in [360, 0] {
            view.max_height = target;
            let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
            let decisions =
                engine.run_compute(Bitrate::from(10_000_000), std::slice::from_ref(&view));
            assert!(matches!(
                decisions.get(key),
                Some(AllocationDecision::Forward(layer, _)) if layer.quality == LayerQuality::High
            ));
        }

        state_of_mut(&mut states, high).set_inactive(true);
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
        let decisions = engine.run_compute(Bitrate::from(10_000_000), std::slice::from_ref(&view));
        assert!(matches!(
            decisions.get(key),
            Some(AllocationDecision::Forward(layer, _)) if layer.quality == LayerQuality::Medium
        ));

        for layer in track.layers() {
            state_of_mut(&mut states, layer).set_inactive(true);
        }
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
        let decisions = engine.run_compute(Bitrate::from(10_000_000), std::slice::from_ref(&view));
        assert!(matches!(
            decisions.get(key),
            Some(AllocationDecision::Forward(layer, _)) if layer.quality == LayerQuality::Low
        ));
    }

    #[test]
    fn configuring_an_unavailable_spatial_minimum_keeps_best_effort_forwarding() {
        let mut allocator = setup_allocator();
        let pid = crate::entity::fixture_participant_id();
        let (tx, built, states) = video_track_with_states(
            pid,
            Mid::new("v0").unwrap(),
            vec![
                Rid::new("q").unwrap(),
                Rid::new("h").unwrap(),
                Rid::new("f").unwrap(),
            ],
        );
        let publication_id = tx.meta.id;
        allocator.seed_layer_states(&states);
        allocator.add_track(Track::video(tx.meta, built.layers().to_vec()));
        add_slots(&mut allocator, 1);
        let mut intents = HashMap::new();
        intents.insert(
            Mid::new("s0").unwrap(),
            Intent {
                publication_id,
                target_height: 0,
                min_height: 720,
                min_fps: 0,
                priority: 0,
            },
        );
        allocator.bind_sdp_slot(Mid::new("s0").unwrap(), publication_id);
        allocator.configure(&intents);
        // Keep the old route useful while allocation selects the funded minimum.
        let slot = allocator.slots.values().next().unwrap();
        assert_eq!(slot.target().unwrap().quality, LayerQuality::Low);
        assert!(!slot.paused);
        allocator.update_allocations(Instant::now(), Bitrate::mbps(5), |_, _| None);
        assert_eq!(
            allocator
                .slots
                .values()
                .next()
                .unwrap()
                .target()
                .unwrap()
                .quality,
            LayerQuality::High
        );

        intents
            .get_mut(&Mid::new("s0").unwrap())
            .unwrap()
            .min_height = 1080;
        allocator.configure(&intents);
        allocator.update_allocations(Instant::now(), Bitrate::mbps(5), |_, _| None);
        let slot = allocator.slots.values().next().unwrap();
        assert!(!slot.paused);
        assert_eq!(slot.target().unwrap().quality, LayerQuality::High);

        let intent = intents.get_mut(&Mid::new("s0").unwrap()).unwrap();
        intent.min_height = 0;
        intent.min_fps = 15;
        allocator.configure(&intents);
        allocator.update_allocations(Instant::now(), Bitrate::mbps(5), |_, _| None);
        assert!(!allocator.slots.values().next().unwrap().paused);
    }

    #[test]
    fn available_tracks_do_not_bind_without_a_subscription() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 4);
        add_slots(&mut allocator, 2);
        assert_eq!(allocator.assigned_slot_count(), 0);
        allocator.bind_sdp_slot(Mid::new("s1").unwrap(), tracks.ids[2]);
        assert_eq!(allocator.assigned_slot_count(), 1);
        assert_eq!(
            allocator
                .slots
                .values()
                .find(|slot| slot.output == VideoOutput::Rtp(Mid::new("s1").unwrap()))
                .unwrap()
                .assignment,
            Some(tracks.ids[2])
        );
    }

    #[test]
    fn configure_all_slots_after_idle() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 3);
        add_slots(&mut allocator, 3);

        // Empty intent should idle all slots.
        allocator.configure(&HashMap::new());
        assert_eq!(allocator.assigned_slot_count(), 0);

        // Re-activate all slots.
        let mut intents = HashMap::new();
        intents.insert(
            Mid::new("s0").unwrap(),
            Intent {
                publication_id: tracks.ids[0],
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );
        intents.insert(
            Mid::new("s1").unwrap(),
            Intent {
                publication_id: tracks.ids[1],
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );
        intents.insert(
            Mid::new("s2").unwrap(),
            Intent {
                publication_id: tracks.ids[2],
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );

        allocator.configure(&intents);
        assert_eq!(allocator.assigned_slot_count(), 3);
    }

    #[test]
    fn reconfiguration_preserves_congestion_resume_headroom() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 2);
        add_slots(&mut allocator, 1);
        let mid = Mid::new("s0").unwrap();
        let mut intents = HashMap::from_iter([(
            mid,
            Intent {
                publication_id: tracks.ids[0],
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        )]);
        allocator.configure(&intents);
        let slot = allocator.slots.values_mut().next().unwrap();
        let layer = slot.target().unwrap().clone();
        slot.pause_at(&layer);
        assert_eq!(slot.resume_gate.extra_cost(100_000.0), 20_000.0);

        allocator.configure(&intents);
        let slot = allocator.slots.values().next().unwrap();
        assert!(slot.paused && slot.resume_gate.required);
        assert_eq!(slot.resume_gate.extra_cost(2_000_000.0), 200_000.0);

        intents.get_mut(&mid).unwrap().priority = 200;
        allocator.configure(&intents);
        let slot = allocator.slots.values().next().unwrap();
        assert!(slot.paused && slot.resume_gate.required);
        assert_eq!(slot.resume_gate.extra_cost(100_000.0), 20_000.0);

        intents.get_mut(&mid).unwrap().publication_id = tracks.ids[1];
        allocator.configure(&intents);
        let slot = allocator.slots.values().next().unwrap();
        assert!(!slot.paused && !slot.resume_gate.required);

        allocator.configure(&HashMap::new());
        let slot = allocator.slots.values().next().unwrap();
        assert!(slot.paused && !slot.resume_gate.required);
    }

    #[test]
    fn configure_missing_requested_track_stops_slot() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);
        allocator.bind_sdp_slot(Mid::new("s0").unwrap(), tracks.ids[0]);

        let missing_track_id = crate::entity::fixture_publication(
            crate::entity::ConnectionId::new(),
            TrackKind::Video,
            &Mid::new("missing").unwrap(),
        );
        let mut intents = HashMap::new();
        intents.insert(
            Mid::new("s0").unwrap(),
            Intent {
                publication_id: missing_track_id,
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );

        allocator.configure(&intents);
        assert!(
            allocator
                .slots
                .values()
                .all(|s| s.target().is_none() && s.fabric_active.is_none())
        );
    }

    #[test]
    fn native_mapping_retains_zero_height_assignment_without_forwarding() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);
        let publication_id = tracks.ids[0];
        let mut intents = HashMap::new();
        intents.insert(
            Mid::new("s0").unwrap(),
            Intent {
                publication_id,
                target_height: 0,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );
        allocator.configure(&intents);
        assert_eq!(allocator.native_mapping_slots().count(), 1);
        assert_eq!(
            allocator.native_mapping_slots().next().unwrap().1,
            publication_id
        );
        assert_eq!(allocator.assigned_slot_count(), 0);
        allocator.remove_track(&publication_id);
        assert_eq!(allocator.native_mapping_slots().count(), 0);
    }

    #[test]
    fn retry_waits_for_the_installed_encoding() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);

        let track = allocator.track(&tracks.ids[0]).unwrap();
        let low = track
            .lowest_quality()
            .expect("video track has a layer")
            .clone();
        let slot = allocator.slots.values_mut().next().unwrap();
        slot.select(&low);
        let request = KeyframeRequest {
            kind: pulsebeam_rtc::PictureRequest::Pli,
            mid: Mid::new("s0").unwrap(),
            rid: slot.rid,
        };

        let now = Instant::now();
        allocator.refresh_video(now, None, |_, _| false);
        let mut requests = Vec::new();
        for request in [None, None, Some(request)] {
            allocator.refresh_video(now, request, |output, stream| {
                assert_eq!(output, VideoOutput::Rtp(Mid::new("s0").unwrap()));
                requests.push(stream);
                true
            });
        }
        assert_eq!(requests, [low.stream_id(); 2]);
        let output = VideoOutput::Rtp(Mid::new("s0").unwrap());
        allocator.note_source_admission(output, low.meta.id, None, 0);
        let stable = now + KEYFRAME_KEEPALIVE_INTERVAL;
        allocator.refresh_video(stable, None, |_, _| panic!("entry already admitted"));
        let fir = KeyframeRequest {
            kind: pulsebeam_rtc::PictureRequest::Fir,
            ..request
        };
        let mut commanded = None;
        allocator.refresh_video(stable, Some(fir), |_, stream| {
            commanded = Some(stream);
            true
        });
        assert_eq!(commanded, Some(low.stream_id()));
        allocator.refresh_video(stable + KEYFRAME_FIRST_RETRY, None, |_, _| {
            panic!("FIR did not report loss of the current entry")
        });
        let stable = stable + KEYFRAME_FIRST_RETRY;
        allocator.refresh_video(stable, Some(request), |_, stream| stream == low.stream_id());
        let retry = stable + KEYFRAME_FIRST_RETRY;
        allocator.refresh_video(retry, None, |_, stream| {
            requests.push(stream);
            true
        });
        assert_eq!(requests, [low.stream_id(); 3]);
        allocator.note_source_admission(output, low.meta.id, None, 0);
        allocator.refresh_video(retry + KEYFRAME_KEEPALIVE_INTERVAL, None, |_, _| {
            panic!("recovery already settled")
        });
        allocator.configure(&HashMap::new());
    }

    #[test]
    fn bridge_only_keeps_the_committed_target_of_the_same_source() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);
        let mid = Mid::new("s0").unwrap();
        let output = VideoOutput::Rtp(mid);
        let source = tracks.ids[0];
        allocator.bind_sdp_slot(mid, source);
        allocator.note_source_admission(output, source, None, 0);
        let slot = allocator.slots.values_mut().next().unwrap();
        slot.fabric_target = 2;
        slot.fabric_gate = FabricGate::Bridge;
        assert!(allocator.allows_source_encoding(output, (source, None, 0), true));
        assert!(!allocator.allows_source_encoding(output, (source, None, 1), true));
        assert!(allocator.allows_source_encoding(output, (source, None, 2), false));
        allocator.slots.values_mut().next().unwrap().fabric_gate = FabricGate::Selected;
        assert!(!allocator.allows_source_encoding(output, (source, None, 0), true));
    }

    #[test]
    fn force_switch_to_different_track_clears_active_immediately() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 2);
        add_slots(&mut allocator, 1);
        let mid = Mid::new("s0").unwrap();
        let output = VideoOutput::Rtp(mid);
        let old = tracks.ids[0];
        let new = tracks.ids[1];
        allocator.bind_sdp_slot(mid, old);
        allocator.note_source_admission(output, old, None, 0);
        assert!(
            allocator
                .slots
                .values()
                .next()
                .unwrap()
                .fabric_active
                .is_some()
        );

        allocator.bind_sdp_slot(mid, new);
        allocator.note_source_admission(output, old, None, 0);
        assert!(
            allocator
                .slots
                .values()
                .next()
                .unwrap()
                .fabric_active
                .is_none()
        );
        assert!(!allocator.allows_source_encoding(output, (old, None, 0), true));
        assert!(allocator.allows_source_encoding(output, (new, None, 0), false));
    }

    #[test]
    fn removing_track_releases_slot() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);
        allocator.bind_sdp_slot(Mid::new("s0").unwrap(), tracks.ids[0]);
        assert_eq!(allocator.assigned_slot_count(), 1);
        let id = tracks.ids[0];
        let track = allocator.track(&id).unwrap().clone();
        allocator.remove_track(&id);
        assert_eq!(allocator.assigned_slot_count(), 0);
        allocator.add_track(track);
        allocator.bind_sdp_slot(Mid::new("s0").unwrap(), id);
        assert_eq!(allocator.assigned_slot_count(), 1);
    }

    #[test]
    fn owned_video_allocates_without_a_receiving_track_handle() {
        let mut allocator = setup_allocator();
        let (publisher, track, states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::new("source").unwrap(),
            vec![],
        );
        let track = Track::video(publisher.meta, track.layers().to_vec());
        allocator.seed_layer_states(&states);
        let mid = Mid::new("owned").unwrap();
        assert!(allocator.install_owned_slot(mid, None));
        allocator.configure_owned_slot(
            mid,
            &track,
            &crate::participant::policy::VideoPolicy {
                minimum_height: 1,
                minimum_fps: 1,
                height_ceiling: None,
                exact_target: None,
                priority: 0,
            },
            true,
        );
        let desired = allocator.update_allocations(
            Instant::now(),
            Bitrate::from(5_000_000),
            |output, publication| {
                (output == VideoOutput::Rtp(mid) && publication == track.id()).then_some(&track)
            },
        );
        assert!(allocator.tracks.is_empty());
        assert!(desired.as_f64() > 0.0);
        assert!(allocator.current_allocation().as_f64() > 0.0);
        assert!(allocator.current_allocation() <= desired);
        assert_eq!(
            allocator.selected_source(mid.into(), track.id()).unwrap().0,
            track.layers()[0].encoding
        );
        let foreign = crate::entity::fixture_publication(
            ConnectionId::new(),
            TrackKind::Video,
            &Mid::new("foreign").unwrap(),
        );
        assert_eq!(allocator.selected_source(mid.into(), foreign), None);
    }
}
