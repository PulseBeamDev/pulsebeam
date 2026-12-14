mod owned;

use crate::bitrate::Bitrate;
use crate::bitrate::{BitrateController, BitrateControllerConfig};
use crate::media::{KeyframeRequest, Mid, Pt, Rid, Ssrc};
use crate::participant::downstream::SlotConfig;
use crate::participant::event::ParticipantSink;
use crate::route::fabric::RtpSourceEncoding;
use crate::rtp;
#[cfg(test)]
use crate::rtp::RtpPacket;
#[cfg(test)]
use crate::rtp::cache::TrackStreamCache;
use crate::rtp::frame_selector::DecodeTargetSelection;
use crate::rtp::switcher::{LayerStates, Switcher};
use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use pulsebeam_runtime::time::Instant;
use slotmap::{SecondaryMap, SlotMap};
use std::cmp::Ordering;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

use crate::entity::PublicationKey;
use crate::keys::{DownstreamSlotKey, TrackHandle};
#[cfg(test)]
use crate::log::plog_trace;
use crate::log::{LogCtx, plog_debug, plog_info, plog_warn};
use crate::participant::intent::VideoIntent as Intent;
#[cfg(test)]
use crate::track::StreamWriter;
use crate::track::{LayerQuality, StreamId, Track, TrackLayer};

/// Video slots preallocated per participant.
///
/// A starting capacity, not a bound. Nothing here may assume a participant has
/// few slots: the negotiated limit is expected to rise, so anything that walks
/// slots has to stay cheap as it does.
const VIDEO_MAX_SLOTS: usize = 25;

/// How long to wait before the *first* PLI retry while a slot is transitioning.
///
/// A slot's opening request is routinely lost: it is made the moment the slot
/// is staged, which is often before the reverse route carrying it upstream
/// exists. Waiting a full second to find that out is a second of black screen
/// on every subscribe, and it is the largest single term in time-to-first-frame.
///
/// A faster retry cannot flood the publisher — [`KEYFRAME_DEBOUNCE`] is a
/// leading-edge 500ms on the way upstream, so the extra attempts are absorbed
/// there rather than turning into keyframes.
///
/// [`KEYFRAME_DEBOUNCE`]: crate::track::KEYFRAME_DEBOUNCE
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
    routes: SecondaryMap<TrackHandle, DownstreamSlotKey>,
    slots: SlotMap<DownstreamSlotKey, Slot>,
    owned_slots: HashMap<VideoOutput, DownstreamSlotKey>,
    negotiated_slots: usize,

    // Cold
    ctx: LogCtx,
    tracks: SecondaryMap<TrackHandle, Track>,
    track_handles: HashMap<PublicationKey, TrackHandle>,
    active_track_handles: HashMap<PublicationKey, TrackHandle>,
    last_reconciled: HashSet<(TrackHandle, DownstreamSlotKey)>,
    desired_ctrl: BitrateController,
    current_allocation: Bitrate,
    fairness: AllocationFairness,
    #[cfg(feature = "sim")]
    allocation_pass: u64,
    #[cfg(feature = "sim")]
    simulator_subscriber: Option<crate::entity::ParticipantId>,
    #[cfg(test)]
    test_keys: SlotMap<TrackHandle, ()>,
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
            tracks: SecondaryMap::new(),
            track_handles: HashMap::new(),
            active_track_handles: HashMap::new(),
            slots: slotmap::SlotMap::with_capacity_and_key(VIDEO_MAX_SLOTS),
            routes: SecondaryMap::new(),
            owned_slots: HashMap::new(),
            negotiated_slots: 0,
            last_reconciled: HashSet::new(),
            desired_ctrl,
            current_allocation: Bitrate::ZERO,
            fairness: AllocationFairness::default(),
            #[cfg(feature = "sim")]
            allocation_pass: 0,
            #[cfg(feature = "sim")]
            simulator_subscriber: None,
            #[cfg(test)]
            test_keys: SlotMap::with_key(),
            #[cfg(test)]
            test_layer_states: LayerStates::new(),
        }
    }

    pub(crate) fn install_track(&mut self, key: TrackHandle, track: Track) {
        if self.track_handles.insert(track.id(), key).is_some() {
            debug_assert!(
                false,
                "a PublicationKey must have one installed TrackHandle"
            );
            return;
        }
        plog_info!(self.ctx, publication_id = %track.meta().id, "video track added");
        let previous = self.tracks.insert(key, track);
        debug_assert!(previous.is_none(), "a TrackHandle must be installed once");
    }

    pub(crate) fn activate_track_binding(
        &mut self,
        key: TrackHandle,
        publication_id: PublicationKey,
    ) {
        debug_assert_eq!(self.track_handles.get(&publication_id), Some(&key));
        let previous = self.active_track_handles.insert(publication_id, key);
        debug_assert!(previous.is_none() || previous == Some(key));
    }

    pub(crate) fn deactivate_track_binding(
        &mut self,
        key: TrackHandle,
        publication_id: PublicationKey,
    ) {
        debug_assert_eq!(self.active_track_handles.get(&publication_id), Some(&key));
        if self.active_track_handles.get(&publication_id) == Some(&key) {
            self.active_track_handles.remove(&publication_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn add_track(&mut self, track: Track) {
        let key = self.test_keys.insert(());
        let publication_id = track.id();
        self.install_track(key, track);
        self.activate_track_binding(key, publication_id);
    }

    pub fn remove_track(&mut self, publication_id: &PublicationKey) -> bool {
        let Some(key) = self.track_handles.remove(publication_id) else {
            return false;
        };
        debug_assert!(!self.active_track_handles.contains_key(publication_id));
        self.active_track_handles.remove(publication_id);
        let removed = self.tracks.remove(key);
        debug_assert!(removed.is_some(), "track index must resolve to catalog");
        plog_info!(self.ctx, %publication_id, "video track removed");
        // Stop any slot currently targeting the removed track so reconcile_routes
        // fires StreamUnsubscribed and cleans up the routing table.
        for slot in self.slots.values_mut() {
            if slot.assignment == Some(*publication_id) {
                slot.assignment = None;
                slot.stop();
            } else if slot.matches_track_id(publication_id) {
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
        let track = self
            .track_handles
            .get(&publication_id)
            .and_then(|key| self.tracks.get(*key));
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
    fn configure(&mut self, intents: &HashMap<Mid, Intent>) {
        let slots = &mut self.slots;
        let tracks = &self.tracks;
        let track_handles = &self.track_handles;
        for (_key, slot) in slots {
            if slot.media_index.is_none() {
                continue;
            }
            let VideoOutput::Rtp(mid) = slot.output else {
                continue;
            };
            let intent = intents.get(&mid);
            let track = intent
                .and_then(|intent| track_handles.get(&intent.publication_id))
                .and_then(|key| tracks.get(*key));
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

            let states = track_states(track_state, Instant::now());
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
                    slot.switch_to(&layer, false);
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
        self.negotiated_slots = self.negotiated_slots.saturating_add(1);
    }

    #[cfg(test)]
    pub(crate) fn has_negotiated_slots(&self) -> bool {
        self.negotiated_slots > 0
    }

    /// Runs one allocation pass.
    ///
    /// Returns `(desired, assignments_changed, unfunded)`, where `unfunded` is
    /// the cost of the cheapest layer the allocator was allowed to forward and
    /// could not afford. `None` means everything it wanted fit.
    ///
    /// Only the allocator knows this; it cannot be recovered from a bitrate
    /// afterwards, which is why it is reported rather than inferred.
    pub fn update_allocations<'a>(
        &mut self,
        now: Instant,
        available_bandwidth: Bitrate,
        owned_source: impl Fn(VideoOutput, PublicationKey) -> Option<&'a Track>,
    ) -> (Bitrate, bool, Option<Bitrate>) {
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
                    self.tracks.get(*self.track_handles.get(&publication)?)?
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
                    current_stream: s
                        .fabric_active
                        .map(|active| active.stream)
                        .or_else(|| s.switcher.active_stream()),
                    current_decode_target: s
                        .fabric_active
                        .map_or_else(|| s.switcher.decode_target(), |active| active.target),
                    forwarding: !s.paused,
                })
            })
            .collect();

        self.fairness.order(&mut views, now);

        // Freeze one coherent measurement input for allocation and demand.
        let states = self.snapshot_states(now, &views);
        let engine = AllocationEngine::new(&views, &states);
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

        // What it would take to unblock the cheapest thing the allocator wanted
        // and could not fund. `None` means everything it was allowed to forward
        // fit.
        let unfunded = engine.cheapest_unfunded(&views, &decisions);

        let mut changed = false;
        let _keyframe_requests: Vec<KeyframeRequest> = Vec::new();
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
            match decision {
                AllocationDecision::Forward(layer, _) => {
                    changed |= slot.switch_to(layer, false);
                    changed |= slot.set_decode_target(DecodeTargetSelection::Full);
                }
                AllocationDecision::ForwardTarget(layer, target, _) => {
                    changed |= slot.switch_to(layer, false);
                    changed |= slot.set_decode_target(*target);
                }
                AllocationDecision::Pause(layer, _) => {
                    changed |= slot.pause_at(layer);
                }
            }
        }

        if changed {
            log_allocation(self.ctx, available_bandwidth, desired, &decisions, &views);
        }

        (desired, changed, unfunded)
    }

    #[cfg(test)]
    fn current_allocation(&self) -> Bitrate {
        self.current_allocation
    }

    pub fn handle_keyframe_request(
        &mut self,
        now: Instant,
        req: KeyframeRequest,
    ) -> Option<(TrackHandle, &TrackLayer)> {
        for slot in self.slots.values_mut() {
            if slot.output == VideoOutput::Rtp(req.mid) && slot.rid == req.rid && !slot.paused {
                let layer = slot.target()?;
                let fanout = self.active_track_handles.get(&layer.meta.id).copied()?;
                slot.request_keyframe(now);
                return slot.target().map(|layer| (fanout, layer));
            }
        }
        None
    }

    #[inline]
    #[cfg(test)]
    pub fn on_rtp(
        &mut self,
        track_handle: TrackHandle,
        arrival_ts: Instant,
        cache: Option<&TrackStreamCache>,
        writer: &mut StreamWriter,
    ) -> bool {
        // Keep the latest snapshot for this encoding; the allocator reads these
        // instead of a field on TrackLayer.
        //
        // Overwritten, not inserted once. These were handles into a live
        // monitor, so caching the first one was enough — the values behind it
        // kept moving. They are values now, so a first-write-wins cache would
        // freeze the allocator on whatever it happened to see first.
        let Some(&slot_key) = self.routes.get(track_handle) else {
            return false;
        };
        let Some(track) = self.tracks.get(track_handle) else {
            debug_assert!(false, "route key must resolve to an installed track");
            return false;
        };
        let publication_id = track.id();
        let Some(slot) = self.slots.get_mut(slot_key) else {
            plog_warn!(self.ctx, ?track_handle, "no slot found for track");
            return false;
        };
        slot.on_rtp(publication_id, arrival_ts, cache, writer)
    }

    pub(crate) fn selected_encoding(
        &self,
        mid: Mid,
        track: TrackHandle,
    ) -> Option<(crate::track::SourceEncoding, u8)> {
        let source = self.tracks.get(track)?.id();
        self.selected_source(mid.into(), source)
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

    pub(crate) fn wan_allowed_targets(&self, track: TrackHandle, now: Instant) -> Option<u32> {
        self.tracks.get(track)?.stats()?.wan_allowed_targets(now)
    }

    pub(crate) fn allows_fabric_encoding(
        &self,
        mid: Mid,
        (track, encoding, target): (TrackHandle, Option<RtpSourceEncoding>, u8),
        selected: bool,
        active: bool,
    ) -> bool {
        self.tracks.get(track).is_some_and(|source| {
            self.allows_source_encoding(
                mid.into(),
                (source.id(), encoding, target),
                selected,
                active,
            )
        })
    }

    pub(crate) fn allows_source_encoding(
        &self,
        output: VideoOutput,
        (source, encoding, target): (PublicationKey, Option<RtpSourceEncoding>, u8),
        selected: bool,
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
        (selected
            && target == slot.fabric_target
            && slot
                .target()
                .is_some_and(|layer| matches(layer.stream_id())))
            || (active
                && slot.fabric_gate == FabricGate::Bridge
                && slot
                    .fabric_active
                    .is_some_and(|active| matches(active.stream)))
    }

    pub(crate) fn note_fabric_admission(
        &mut self,
        mid: Mid,
        (track, encoding): (TrackHandle, Option<RtpSourceEncoding>),
        target: u8,
    ) {
        if let Some(source) = self.tracks.get(track) {
            self.note_source_admission(mid.into(), source.id(), encoding, target);
        }
    }

    pub(crate) fn note_source_admission(
        &mut self,
        output: VideoOutput,
        source: PublicationKey,
        encoding: Option<RtpSourceEncoding>,
        target: u8,
    ) {
        let Some((_, slot)) = self
            .slots
            .iter_mut()
            .find(|(_, slot)| slot.output == output && !slot.paused)
        else {
            return;
        };
        let Some(layer) = slot.target().filter(|layer| {
            layer.meta.id == source
                && encoding
                    .is_none_or(|encoding| layer.encoding.matches(encoding.primary, encoding.rid))
        }) else {
            return;
        };
        if target != slot.fabric_target {
            return;
        }
        let active = FabricSelection {
            stream: layer.stream_id(),
            target: DecodeTargetSelection::Target(usize::from(target)),
        };
        if slot.fabric_active != Some(active) {
            slot.fabric_active = Some(active);
            slot.fabric_gate = FabricGate::Selected;
            slot.pli_reset();
        }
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

    pub(crate) fn poll_slow(
        &mut self,
        now: Instant,
        _bandwidth: Bitrate,
        events: &mut impl ParticipantSink,
    ) {
        self.reconcile_routes(events);
        self.retry_keyframe_requests(now, events);
    }

    fn retry_keyframe_requests(&mut self, now: Instant, events: &mut impl ParticipantSink) {
        let track_handles = &self.active_track_handles;
        for (_, slot) in &mut self.slots {
            slot.pli_retry(now, events, |publication_id| {
                track_handles.get(&publication_id).copied()
            });
        }
    }

    pub(crate) fn reconcile_routes(&mut self, events: &mut impl ParticipantSink) {
        let mut current = HashSet::new();
        for (slot_key, slot) in &self.slots {
            if slot.media_index.is_none() {
                continue;
            }
            // Subscribe to every stream the switcher needs packets for — active,
            // staging (awaiting its keyframe), and draining (completing its tail)
            // — plus the assigned target so a just-assigned or paused-but-staged
            // slot stays subscribed. All resolve to a track id via StreamId.0.
            for stream in [
                slot.switcher.active_stream(),
                slot.switcher.staging_stream(),
                slot.switcher.draining_stream(),
            ]
            .into_iter()
            .flatten()
            {
                let Some(&track_handle) = self.track_handles.get(&stream.0) else {
                    continue;
                };
                current.insert((track_handle, slot_key));
            }
            if let Some(desired) = slot.desired.as_ref()
                && let Some(&track_handle) = self.track_handles.get(&desired.meta.id)
            {
                current.insert((track_handle, slot_key));
            }
        }

        let previous_tracks: HashSet<_> = self
            .last_reconciled
            .iter()
            .map(|(track_handle, _)| *track_handle)
            .collect();
        let current_tracks: HashSet<_> = current
            .iter()
            .map(|(track_handle, _)| *track_handle)
            .collect();
        let old_routes = std::mem::take(&mut self.routes);
        for (publication_id, slot_key) in old_routes {
            if current.contains(&(publication_id, slot_key)) {
                self.routes.insert(publication_id, slot_key);
            }
        }

        for (track_handle, slot_key) in &current {
            if self.routes.get(*track_handle) != Some(slot_key) {
                self.routes.insert(*track_handle, *slot_key);
            }
        }

        for track_handle in previous_tracks.difference(&current_tracks) {
            if let Some(track) = self.tracks.get(*track_handle) {
                events.deactivate_track(track.meta().clone());
            }
        }
        for track_handle in current_tracks.difference(&previous_tracks) {
            if let Some(track) = self.tracks.get(*track_handle) {
                events.activate_track(track.meta().clone());
            }
        }

        self.last_reconciled = current;

        debug_assert!(
            self.routes_consistent(),
            "route table inconsistent after reconcile_routes"
        );
    }

    fn routes_consistent(&self) -> bool {
        self.routes.iter().all(|(track_handle, slot_key)| {
            self.slots.get(*slot_key).is_some_and(|slot| {
                self.tracks
                    .get(track_handle)
                    .is_some_and(|track| slot.matches_track_id(&track.id()))
            })
        })
    }

    #[cfg(test)]
    fn has_route(&self, publication_id: &PublicationKey) -> bool {
        self.track_handles
            .get(publication_id)
            .is_some_and(|key| self.routes.contains_key(*key))
    }

    #[cfg(test)]
    fn set_route(&mut self, publication_id: PublicationKey, slot_key: DownstreamSlotKey) {
        let key = *self.track_handles.get(&publication_id).unwrap();
        self.routes.insert(key, slot_key);
    }

    #[cfg(test)]
    fn route_slot(&self, publication_id: &PublicationKey) -> Option<DownstreamSlotKey> {
        self.track_handles
            .get(publication_id)
            .and_then(|key| self.routes.get(*key).copied())
    }

    #[cfg(test)]
    fn on_rtp_slot(
        &mut self,
        _slot: DownstreamSlotKey,
        publication_id: PublicationKey,
        pkt: &RtpPacket,
        cache: Option<&TrackStreamCache>,
        writer: &mut StreamWriter,
    ) -> bool {
        let Some(&key) = self.track_handles.get(&publication_id) else {
            return false;
        };
        self.on_rtp(key, pkt.arrival_ts, cache, writer)
    }

    /// Returns `true` if every track ID appears in at most one slot's
    /// assigned target.  A track must never be assigned to two slots
    /// simultaneously, because that would cause duplicate stream forwarding
    /// and corrupt the routing table.
    #[cfg(test)]
    fn no_duplicate_slot_assignments(&self) -> bool {
        let mut seen = HashSet::new();
        for (slot_key, slot) in &self.slots {
            if slot.media_index.is_some()
                && let Some(layer) = slot.desired.as_ref()
                && !seen.insert(layer.meta.id)
            {
                let mut first_slot = None;
                for (candidate_key, candidate_slot) in &self.slots {
                    if candidate_key != slot_key
                        && candidate_slot
                            .desired
                            .as_ref()
                            .is_some_and(|target| target.meta.id == layer.meta.id)
                    {
                        first_slot = Some(candidate_key);
                        break;
                    }
                }
                if first_slot.is_some() {
                    crate::log::plog_error!(
                        self.ctx,
                        publication_id = %layer.meta.id,
                        first_slot = ?first_slot,
                        second_slot = ?slot_key,
                        "duplicate track assigned to multiple slots"
                    );
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn track(&self, publication_id: &PublicationKey) -> Option<&Track> {
        self.track_handles
            .get(publication_id)
            .and_then(|key| self.tracks.get(*key))
    }

    fn snapshot_states(&self, now: Instant, views: &[SlotView<'_>]) -> LayerStates {
        let mut states = LayerStates::new();
        let mut seen = HashSet::with_capacity(views.len());
        for view in views {
            if seen.insert(view.track.id()) {
                states.extend(track_states(view.track, now));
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

fn track_states(track: &Track, now: Instant) -> LayerStates {
    let Some(stats) = track.stats() else {
        return LayerStates::new();
    };
    let states = stats.allocation_layer_states(now);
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

#[derive(PartialEq)]
#[cfg(test)]
enum SlotState {
    Idle,
    Starting,
    Stable,
    Switching,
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
    #[cfg(test)]
    ssrc: Ssrc,
    #[cfg(test)]
    pt: Pt,

    /// The layer this slot is assigned to serve — the most recent BWE choice.
    /// This is policy: it carries the quality/height the allocator reasons about.
    /// Actual forwarding comes from the legacy switcher or an admitted Fabric branch.
    desired: Option<TrackLayer>,
    /// Logical receiver assignment, independent of whether forwarding has a layer.
    assignment: Option<PublicationKey>,

    switcher: Switcher,
    fabric_active: Option<FabricSelection>,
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

    recovery_requested_at: Option<Instant>,
    keyframe_retries: u32,
    keyframe_last_at: Option<Instant>,
    keyframe_interval: Duration,
}

impl Slot {
    fn new(ctx: LogCtx, cfg: SlotConfig) -> Self {
        Self::output(
            ctx,
            Some(cfg.media_index),
            cfg.mid.into(),
            cfg.rid,
            cfg.ssrc,
            cfg.pt,
        )
    }

    fn output(
        ctx: LogCtx,
        media_index: Option<u32>,
        output: VideoOutput,
        rid: Option<Rid>,
        _ssrc: Ssrc,
        _pt: Pt,
    ) -> Self {
        Self {
            ctx,
            output,
            media_index,
            rid,
            #[cfg(test)]
            ssrc: _ssrc,
            #[cfg(test)]
            pt: _pt,

            desired: None,
            assignment: None,

            switcher: Switcher::new(rtp::VIDEO_FREQUENCY),
            fabric_active: None,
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

            recovery_requested_at: None,
            keyframe_retries: 0,
            keyframe_last_at: None,
            keyframe_interval: KEYFRAME_FIRST_RETRY,
        }
    }

    fn target(&self) -> Option<&TrackLayer> {
        self.desired.as_ref()
    }

    #[cfg(test)]
    fn state(&self) -> SlotState {
        match (
            self.switcher.active_stream().is_some(),
            self.switcher.staging_stream().is_some(),
        ) {
            (false, false) => SlotState::Idle,
            (false, true) => SlotState::Starting,
            (true, false) => SlotState::Stable,
            (true, true) => SlotState::Switching,
        }
    }

    fn pli_reset(&mut self) {
        self.recovery_requested_at = None;
        self.keyframe_retries = 0;
        self.keyframe_last_at = None;
        self.keyframe_interval = KEYFRAME_FIRST_RETRY;
    }

    fn request_keyframe(&mut self, now: Instant) {
        if !self.switcher.awaiting_switch() && self.recovery_requested_at.is_none() {
            self.pli_reset();
            self.recovery_requested_at = Some(now);
        }
        self.keyframe_last_at = Some(now);
    }

    fn pli_retry(
        &mut self,
        now: Instant,
        events: &mut impl ParticipantSink,
        fanout_for: impl Fn(PublicationKey) -> Option<TrackHandle>,
    ) {
        if self.paused {
            return;
        }
        if !self.switcher.awaiting_switch() && self.recovery_requested_at.is_none() {
            return;
        }
        let Some(staging) = self.desired.as_ref() else {
            return;
        };
        if self.recovery_requested_at.is_none()
            && self.fabric_active.is_some_and(|active| {
                active.stream == staging.stream_id()
                    && active.target
                        == DecodeTargetSelection::Target(usize::from(self.fabric_target))
            })
        {
            return;
        }
        // The fanout key is what addresses the request to the publisher's shard,
        // and it arrives asynchronously: the control plane publishes it in the
        // view delta that installs this subscription, some time after the
        // subscribe. Until it lands the shard can only drop the request, so
        // issuing one now would burn a retry - and enough of those reach
        // keepalive cadence having never sent a single PLI, which leaves the
        // subscriber black until something else happens to ask.
        //
        // Media dropped in that same window is fine and self-heals, because more
        // of it is always coming. A keyframe request is one-shot; losing it
        // costs the whole stream.
        let Some(fanout) = fanout_for(staging.stream_id().0) else {
            return;
        };

        let last_at = self.keyframe_last_at;
        let retries = self.keyframe_retries;

        let should_request =
            last_at.is_none_or(|last| now.duration_since(last) >= self.keyframe_interval);
        if !should_request {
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

        events.request_reverse(
            fanout,
            crate::participant::reverse::ReversePacket::keyframe(
                staging.stream_id().1,
                crate::media::KeyframeRequestKind::Pli,
            ),
        );
    }

    fn switch_to(&mut self, new_layer: &TrackLayer, force: bool) -> bool {
        self.resume_gate = ResumeGate::default();
        let mut changed = false;
        let is_track_change = self
            .desired
            .as_ref()
            .map(|l| l.meta.id)
            .is_none_or(|id| id != new_layer.meta.id);

        // A forced track change hard-resets the switcher so no stale stream state
        // from the previous track leaks across.
        if is_track_change {
            changed |= self.fabric_active.take().is_some();
            self.fabric_gate = FabricGate::Selected;
        }
        if force && is_track_change && self.switcher.active_stream().is_some() {
            self.switcher.stop();
            changed = true;
        }

        if self.desired.as_ref() != Some(new_layer) {
            self.desired = Some(new_layer.clone());
            changed = true;
        }

        // Drive the switcher toward the new target. It is the authority on the
        // active/staging/draining streams; observe whether that changed.
        let before = (
            self.switcher.active_stream(),
            self.switcher.staging_stream(),
        );
        self.switcher.switch_to(new_layer.stream_id());
        let after = (
            self.switcher.active_stream(),
            self.switcher.staging_stream(),
        );
        if before != after {
            self.pli_reset();
            changed = true;
            plog_debug!(self.ctx, media_index=?self.media_index, new_target=?new_layer.stream_id(), "slot switching target");
        }

        if self.paused {
            self.paused = false;
            changed = true;
            plog_debug!(self.ctx, media_index=?self.media_index, new_target=?new_layer.stream_id(), "slot resumed from paused state");
        }

        changed
    }

    /// Set the decode target the switcher forwards the active encoding at — `Full`
    /// for every frame, or a lowered target that sheds temporal/spatial layers.
    /// Returns whether it changed.
    fn set_decode_target(&mut self, target: DecodeTargetSelection) -> bool {
        if self.switcher.decode_target() == target {
            return false;
        }
        self.switcher.set_decode_target(target);
        true
    }

    fn stop(&mut self) {
        plog_debug!(self.ctx, media_index=?self.media_index, "slot stopped");
        self.desired = None;
        self.fabric_active = None;
        self.fabric_gate = FabricGate::Selected;
        self.paused = true;
        self.resume_gate = ResumeGate::default();
        self.switcher.stop();
        self.pli_reset();
    }

    fn pause_at(&mut self, layer: &TrackLayer) -> bool {
        let mut changed = false;

        if self.desired.as_ref() != Some(layer) {
            self.desired = Some(layer.clone());
            changed = true;
        }

        // Stop forwarding but stay staged on the layer, so the route stays
        // subscribed for a quick resume. `paused` gates `feed`, and `pli_retry`
        // already skips paused slots, so no keyframes are requested meanwhile.
        if self.switcher.active_stream().is_some()
            || self.switcher.staging_stream() != Some(layer.stream_id())
        {
            self.switcher.stop();
            self.switcher.switch_to(layer.stream_id());
            changed = true;
            plog_debug!(self.ctx, media_index=?self.media_index, target=?layer.stream_id(), "slot pause_at set staging target");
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

    #[cfg(test)]
    fn on_rtp(
        &mut self,
        publication_id: PublicationKey,
        arrival_ts: Instant,
        cache: Option<&TrackStreamCache>,
        writer: &mut StreamWriter,
    ) -> bool {
        if self.paused {
            plog_trace!(self.ctx, media_index=?self.media_index, track=?publication_id, "slot paused, dropping incoming packet");
            return false;
        }
        let Some(cache) = cache else {
            return false;
        };
        // The switcher owns the entire switching state machine; hand it the
        // whole track cache and let it emit whatever the subscriber should see. A
        // change in the active stream means a switch was promoted this tick.
        if let Some(requested_at) = self.recovery_requested_at
            && let Some(desired) = self
                .desired
                .as_ref()
                .filter(|layer| layer.meta.id == publication_id)
            && let Some(encoding) = cache.encoding(desired.encoding)
            && let Some(replay) = encoding.replay()
            && replay
                .iter()
                .any(|packet| packet.is_keyframe && packet.arrival_ts > requested_at)
        {
            self.pli_reset();
        }
        let VideoOutput::Rtp(mid) = self.output else {
            return false;
        };
        let (rid, ssrc, pt) = (self.rid, self.ssrc, self.pt);
        let before = self.switcher.active_stream();
        let ceiling = self.height_ceiling;
        let mut blocked = false;
        self.switcher
            .feed(publication_id, cache, arrival_ts, &mut |out| {
                if blocked
                    || ceiling.is_some_and(|height| {
                        out.reported_height == 0 || out.reported_height > height
                    })
                {
                    blocked = true;
                    return;
                }
                writer.write_video_owned(out, publication_id, mid, rid, ssrc, pt);
            });
        if blocked {
            writer.discard_mid(mid);
            if let Some(layer) = self.desired.clone() {
                return self.pause_at(&layer);
            }
            self.stop();
            return true;
        }
        self.switcher.active_stream() != before
    }

    fn matches_track_id(&self, publication_id: &PublicationKey) -> bool {
        self.switcher
            .active_stream()
            .is_some_and(|s| s.0 == *publication_id)
            || self
                .switcher
                .staging_stream()
                .is_some_and(|s| s.0 == *publication_id)
            || self
                .switcher
                .draining_stream()
                .is_some_and(|s| s.0 == *publication_id)
            || self
                .desired
                .as_ref()
                .is_some_and(|l| l.meta.id == *publication_id)
    }
}

#[cfg(test)]
impl Slot {
    /// The stream the switcher is actively forwarding.
    fn test_active(&self) -> Option<crate::track::StreamId> {
        self.switcher.active_stream()
    }

    /// The stream the switcher is awaiting a keyframe on before switching.
    fn test_staging(&self) -> Option<crate::track::StreamId> {
        self.switcher.staging_stream()
    }

    /// Force the slot's assigned layer and the switcher's stream roles, for
    /// tests that need to construct a state without feeding real packets.
    fn set_roles_for_test(&mut self, active: Option<&TrackLayer>, staging: Option<&TrackLayer>) {
        self.desired = staging.or(active).cloned();
        self.switcher.test_set_roles(
            active.map(crate::track::TrackLayer::stream_id),
            staging.map(crate::track::TrackLayer::stream_id),
        );
    }

    /// Simulate the burst landing: the staged stream becomes active.
    fn test_promote(&mut self) {
        self.switcher.test_promote();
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
}

/// Measurement handles for the encodings this participant can see, cached from
/// the forward path. The publisher's shard owns the originals; the controller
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
        Self { snaps }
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
        for layer in slot.track.layers() {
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

    /// The cheapest layer the allocator was allowed to forward and could not
    /// afford, if any. See [`Self::eligible_but_unfunded`].
    ///
    /// This is an allocation shortfall, not spare path capacity or permission
    /// to reset the transport estimate.
    pub fn cheapest_unfunded<'a>(
        &self,
        slots: &'a [SlotView<'a>],
        decisions: &SecondaryMap<DownstreamSlotKey, AllocationDecision<'a>>,
    ) -> Option<Bitrate> {
        slots
            .iter()
            .filter(|slot| self.eligible_but_unfunded(slot))
            .filter_map(|slot| match decisions.get(slot.key) {
                Some(AllocationDecision::Pause(_, needed)) => Some(*needed),
                _ => None,
            })
            .min_by(|a, b| a.as_f64().total_cmp(&b.as_f64()))
    }
}

#[cfg(test)]
mod allocation_tests;

#[cfg(test)]
mod alloc_test_support {
    // Tests assert by panicking; the process ending is the mechanism.
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;
    use crate::entity::ParticipantId;
    use crate::media::SimulcastLayer;
    use crate::rtp::monitor::StreamStats;
    use crate::track::UpstreamTrack;
    use crate::track::test_utils::make_video_track;

    /// Measurement handles standing in for what the publisher's shard would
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
        layers: Vec<SimulcastLayer>,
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
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::alloc_test_support::*;
    use super::*;
    use crate::entity::{ConnectionId, PublicationKey, TrackKind};
    use crate::participant::event::test_utils::MockParticipantSink;
    use crate::rtp::RtpPacket;
    use crate::track::LayerQuality;

    use crate::bitrate::Bitrate;
    use crate::media::{Mid, SimulcastLayer};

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
            let mid = Mid::from(&format!("v{i}")[..]);
            let (tx, track, states) = video_track_with_states(pid, mid, vec![]);
            let meta = tx.meta.clone();

            ids.push(meta.id);
            allocator.seed_layer_states(&states);
            allocator.add_track(Track::video(meta, track.layers().to_vec(), None));
        }

        TestTracks { ids }
    }

    fn add_slots(allocator: &mut VideoAllocator, count: usize) {
        for i in 0..count {
            allocator.add_slot(SlotConfig {
                mid: Mid::from(&format!("s{i}")[..]),
                ..SlotConfig::default()
            });
        }
    }

    #[test]
    fn allocation_snapshot_exposes_per_encoding_decode_target_count() {
        let pid = crate::entity::fixture_participant_id();
        let (tx, built, mut states) = video_track_with_states(
            pid,
            Mid::from("v0"),
            vec![SimulcastLayer::new("q"), SimulcastLayer::new("h")],
        );
        let track = Track::video(tx.meta, built.layers().to_vec(), None);

        // The "h" encoding advertises three decode targets (L1T3); "q", none.
        let scalable = track.by_quality(LayerQuality::Medium).unwrap();
        state_of_mut(&mut states, scalable).set_decode_target_count(3);
        let plain = track.by_quality(LayerQuality::Low).unwrap();

        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let view = SlotView {
            key: keys.insert(()),
            output: Mid::from("s0").into(),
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
            Mid::from("v0"),
            vec![SimulcastLayer::new("f")],
        );
        let track = Track::video(tx.meta, built.layers().to_vec(), None);
        let high = track.by_quality(LayerQuality::High).unwrap();
        let state = state_of_mut(&mut states, high);
        state.bitrate(1_000_000).set_height(720);
        state.decode_targets = 4;
        state.temporal_only = true;
        state.decode_target_heights = [1; crate::rtp::monitor::MAX_LADDER_TARGETS];
        state.set_temporal_ladder(&[1000], 30);
        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let view = SlotView {
            key: keys.insert(()),
            output: Mid::from("s0").into(),
            max_height: 720,
            height_ceiling: None,
            exact_target: None,
            min_height: 720,
            min_fps: 0,
            priority: 10,
            track: &track,
            current_stream: track
                .by_quality(LayerQuality::High)
                .map(TrackLayer::stream_id),
            current_quality: LayerQuality::High,
            current_decode_target: DecodeTargetSelection::Full,
            forwarding: true,
        };
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
        let choices = engine.choices(&view);
        assert_eq!(engine.decode_target_count(high), 1);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].target, DecodeTargetSelection::Full);
        assert_eq!(choices[0].cost, 1_000_000.0);
        assert_eq!((choices[0].height, choices[0].fps), (720, 30));

        state_of_mut(&mut states, high).set_temporal_ladder(&[250, 500, 1000], 30);
        let engine = AllocationEngine::new(std::slice::from_ref(&view), &states);
        assert_eq!(engine.decode_target_count(high), 3);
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
            Mid::from("v0"),
            vec![SimulcastLayer::new("f")],
        );
        let track = Track::video(tx.meta, built.layers().to_vec(), None);
        let high = track.by_quality(LayerQuality::High).unwrap();
        state_of_mut(&mut states, high)
            .update_for_test()
            .bitrate(2_000_000);
        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let focused = keys.insert(());
        let background = keys.insert(());
        let views = [
            SlotView {
                key: focused,
                output: Mid::from("s0").into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 200,
                track: &track,
                current_stream: track
                    .by_quality(LayerQuality::High)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::High,
                current_decode_target: DecodeTargetSelection::Full,
                forwarding: true,
            },
            SlotView {
                key: background,
                output: Mid::from("s1").into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 10,
                track: &track,
                current_stream: track
                    .by_quality(LayerQuality::High)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::High,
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
            Mid::from("v0"),
            vec![SimulcastLayer::new("f")],
        );
        let focus = Track::video(tx.meta, built.layers().to_vec(), None);
        let focus_layer = focus.by_quality(LayerQuality::High).unwrap();
        state_of_mut(&mut states, focus_layer)
            .update_for_test()
            .bitrate(820_000);
        let (tx, built, background_states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::from("v1"),
            vec![SimulcastLayer::new("f")],
        );
        states.extend(background_states);
        let background = Track::video(tx.meta, built.layers().to_vec(), None);
        let background_layer = background.by_quality(LayerQuality::High).unwrap();
        let state = state_of_mut(&mut states, background_layer);
        state.update_for_test().bitrate(300_000);
        state.set_decode_target_count(3);
        state.decode_target_kbps = [50, 150, 300];
        state.decode_target_heights = [720; 3];

        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let focused_key = keys.insert(());
        let background_key = keys.insert(());
        let views = [
            SlotView {
                key: focused_key,
                output: Mid::from("s0").into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 200,
                track: &focus,
                current_stream: focus
                    .by_quality(LayerQuality::High)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::High,
                current_decode_target: DecodeTargetSelection::Full,
                forwarding: true,
            },
            SlotView {
                key: background_key,
                output: Mid::from("s1").into(),
                max_height: 720,
                height_ceiling: None,
                exact_target: None,
                min_height: 720,
                min_fps: 0,
                priority: 10,
                track: &background,
                current_stream: background
                    .by_quality(LayerQuality::High)
                    .map(TrackLayer::stream_id),
                current_quality: LayerQuality::High,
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
            Mid::from("v0"),
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        let track = Track::video(tx.meta, built.layers().to_vec(), None);
        let high = track.by_quality(LayerQuality::High).unwrap();
        state_of_mut(&mut states, high)
            .update_for_test()
            .bitrate(2_000_000);

        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let key = keys.insert(());
        let view = SlotView {
            key,
            output: Mid::from("s0").into(),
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
            Mid::from("v0"),
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        let track = Track::video(tx.meta, built.layers().to_vec(), None);
        let high = track.by_quality(LayerQuality::High).unwrap();
        let mut keys: SlotMap<DownstreamSlotKey, ()> = SlotMap::with_key();
        let key = keys.insert(());
        let mut view = SlotView {
            key,
            output: Mid::from("s0").into(),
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
            Mid::from("v0"),
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        let publication_id = tx.meta.id;
        allocator.seed_layer_states(&states);
        allocator.add_track(Track::video(tx.meta, built.layers().to_vec(), None));
        add_slots(&mut allocator, 1);
        let mut intents = HashMap::new();
        intents.insert(
            Mid::from("s0"),
            Intent {
                publication_id,
                target_height: 0,
                min_height: 720,
                min_fps: 0,
                priority: 0,
            },
        );
        allocator.bind_sdp_slot(Mid::from("s0"), publication_id);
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

        intents.get_mut(&Mid::from("s0")).unwrap().min_height = 1080;
        allocator.configure(&intents);
        allocator.update_allocations(Instant::now(), Bitrate::mbps(5), |_, _| None);
        let slot = allocator.slots.values().next().unwrap();
        assert!(!slot.paused);
        assert_eq!(slot.target().unwrap().quality, LayerQuality::High);

        let intent = intents.get_mut(&Mid::from("s0")).unwrap();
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
        allocator.bind_sdp_slot(Mid::from("s1"), tracks.ids[2]);
        assert_eq!(allocator.assigned_slot_count(), 1);
        assert_eq!(
            allocator
                .slots
                .values()
                .find(|slot| slot.output == VideoOutput::Rtp(Mid::from("s1")))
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
            Mid::from("s0"),
            Intent {
                publication_id: tracks.ids[0],
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );
        intents.insert(
            Mid::from("s1"),
            Intent {
                publication_id: tracks.ids[1],
                target_height: 720,
                min_height: 0,
                min_fps: 0,
                priority: 0,
            },
        );
        intents.insert(
            Mid::from("s2"),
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
        let mid = Mid::from("s0");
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
        allocator.bind_sdp_slot(Mid::from("s0"), tracks.ids[0]);

        let missing_track_id = crate::entity::ConnectionId::new()
            .fixture_publication(TrackKind::Video, &Mid::from("missing"));
        let mut intents = HashMap::new();
        intents.insert(
            Mid::from("s0"),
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
                .all(|s| matches!(s.state(), SlotState::Idle))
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
            Mid::from("s0"),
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
        let key = allocator.track_handles[&publication_id];
        allocator.deactivate_track_binding(key, publication_id);
        allocator.remove_track(&publication_id);
        assert_eq!(allocator.native_mapping_slots().count(), 0);
    }

    /// The fanout bindings a subscription has once its view delta has landed.
    ///
    /// Tests that exercise retry cadence need this: an empty map means the
    /// binding has not arrived yet, and no request may be issued in that state.
    #[test]
    fn route_subscription_initializes_keyframe_retry_state() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);

        let track = allocator.track(&tracks.ids[0]).unwrap();
        let low = track
            .lowest_quality()
            .expect("video track has a layer")
            .clone();
        let slot = allocator.slots.values_mut().next().unwrap();
        slot.set_roles_for_test(None, Some(&low));
        slot.paused = false;
        let request = KeyframeRequest {
            mid: Mid::from("s0"),
            rid: slot.rid,
            kind: crate::media::KeyframeRequestKind::Pli,
        };

        let now = Instant::now();
        let mut queue = MockParticipantSink::new();
        allocator.reconcile_routes(&mut queue);
        assert_eq!(
            queue.reverse_requests.len(),
            0,
            "reconcile_routes no longer emits an immediate keyframe request"
        );

        let mut queue = MockParticipantSink::new();
        allocator.retry_keyframe_requests(now, &mut queue);
        assert_eq!(
            queue.reverse_requests.len(),
            1,
            "retry_keyframe_requests should not send an immediate duplicate PLI after reconcile_routes"
        );
        let (fanout, requested_layer) = allocator
            .handle_keyframe_request(now, request)
            .expect("an active downstream target must resolve its reverse route");
        assert_eq!(requested_layer.stream_id(), low.stream_id());
        assert_eq!(fanout, allocator.active_track_handles[&low.meta.id]);

        // Before the view delta lands there is nothing to address the request
        // to, and the shard would only drop it. Issuing anyway burns a retry,
        // and enough of those reach keepalive cadence having never sent a PLI -
        // which leaves the subscriber black. See
        // `late_joiner_receives_earlier_participant_in_both_directions_test`.
        let mut unbound = MockParticipantSink::new();
        let mut fresh = setup_allocator();
        let fresh_tracks = add_tracks(&mut fresh, 1);
        add_slots(&mut fresh, 1);
        let low = fresh
            .track(&fresh_tracks.ids[0])
            .unwrap()
            .lowest_quality()
            .expect("video track has a layer")
            .clone();
        let slot = fresh.slots.values_mut().next().unwrap();
        slot.set_roles_for_test(None, Some(&low));
        slot.paused = false;
        fresh.reconcile_routes(&mut unbound);
        fresh.active_track_handles.clear();
        fresh.retry_keyframe_requests(now, &mut unbound);
        assert_eq!(
            unbound.reverse_requests.len(),
            0,
            "a keyframe request must not be issued before its fanout binding exists"
        );
    }

    #[test]
    fn staging_preserves_old_route_until_switch_complete() {
        let pid = crate::entity::fixture_participant_id();
        let mut allocator = setup_allocator();

        let mid = Mid::from("v0");
        let track_layers = vec![
            SimulcastLayer::new("q"),
            SimulcastLayer::new("h"),
            SimulcastLayer::new("f"),
        ];
        let (tx, track, states) = video_track_with_states(pid, mid, track_layers);
        let publication_id = tx.meta.id;
        allocator.seed_layer_states(&states);
        allocator.add_track(Track::video(tx.meta, track.layers().to_vec(), None));
        add_slots(&mut allocator, 1);

        let track = allocator.track(&publication_id).unwrap();
        let low = track
            .lowest_quality()
            .expect("video track has a layer")
            .clone();
        let high = track.by_quality(LayerQuality::High).unwrap().clone();

        let slot = allocator.slots.values_mut().next().unwrap();
        slot.set_roles_for_test(Some(&low), Some(&high));
        slot.paused = false;

        let mut queue = MockParticipantSink::new();
        allocator.reconcile_routes(&mut queue);

        assert!(allocator.has_route(&low.meta.id));
        assert!(allocator.has_route(&high.meta.id));
        assert_eq!(
            queue.activate_track_calls.len(),
            1,
            "routes are tracked per track, so staging and active layers share one subscription"
        );
        assert_eq!(
            queue.deactivate_track_calls.len(),
            0,
            "routes are tracked per track, so staging and active layers share one subscription"
        );
        assert_eq!(
            queue.reverse_requests.len(),
            0,
            "reconcile_routes does not request keyframes directly"
        );
    }

    #[test]
    fn route_removed_only_when_slot_has_no_active_or_staging_target() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);

        let track = allocator.track(&tracks.ids[0]).unwrap();
        let old_stream_id = track
            .lowest_quality()
            .expect("video track has a layer")
            .stream_id();
        let slot_key = allocator.slots.keys().next().unwrap();
        allocator.set_route(old_stream_id.0, slot_key);
        let old_key = *allocator.track_handles.get(&old_stream_id.0).unwrap();
        allocator.last_reconciled.insert((old_key, slot_key));

        let slot = allocator.slots.values_mut().next().unwrap();
        slot.set_roles_for_test(None, None);
        slot.paused = false;

        let mut queue = MockParticipantSink::new();
        allocator.reconcile_routes(&mut queue);

        assert!(allocator.routes.is_empty());
        assert_eq!(queue.deactivate_track_calls.len(), 1);
    }

    #[test]
    fn reconcile_routes_corrects_invalid_route_slot_mapping() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 2);

        let track = allocator.track(&tracks.ids[0]).unwrap();
        let low = track
            .lowest_quality()
            .expect("video track has a layer")
            .clone();
        let slot_keys: Vec<_> = allocator.slots.keys().collect();
        let correct_slot_key = slot_keys[0];
        let stale_slot_key = slot_keys[1];

        let slot = allocator.slots.get_mut(correct_slot_key).unwrap();
        slot.set_roles_for_test(Some(&low), None);
        slot.paused = false;

        allocator.set_route(low.meta.id, stale_slot_key);

        let mut queue = MockParticipantSink::new();
        allocator.reconcile_routes(&mut queue);

        assert_eq!(allocator.route_slot(&low.meta.id), Some(correct_slot_key));
        assert_eq!(queue.activate_track_calls.len(), 1);
    }

    #[test]
    fn does_not_promote_staging_before_staging_packets() {
        let pid = crate::entity::fixture_participant_id();
        let mut allocator = setup_allocator();

        let mid = Mid::from("v0");
        let (tx, track, states) = video_track_with_states(
            pid,
            mid,
            vec![SimulcastLayer::new("h"), SimulcastLayer::new("f")],
        );
        allocator.seed_layer_states(&states);
        allocator.add_track(Track::video(tx.meta.clone(), track.layers().to_vec(), None));
        add_slots(&mut allocator, 1);

        let track = allocator.track(&tx.meta.id).unwrap();
        let high = track.by_quality(LayerQuality::High).unwrap().clone();
        let medium = track.by_quality(LayerQuality::Medium).unwrap().clone();

        let slot_key = allocator.slots.keys().next().unwrap();
        let slot = allocator.slots.get_mut(slot_key).unwrap();
        slot.set_roles_for_test(Some(&high), Some(&medium));
        slot.paused = false;

        let pkt = RtpPacket {
            seq_no: 1.into(),
            ..Default::default()
        };

        let mut writer = crate::track::StreamWriter::new();
        slot.on_rtp(high.meta.id, pkt.arrival_ts, None, &mut writer);

        assert_eq!(
            slot.test_active(),
            Some(high.stream_id()),
            "no keyframe on the staged layer yet, so the active layer stays"
        );
        assert_eq!(slot.test_staging(), Some(medium.stream_id()));
    }

    #[test]
    fn removing_track_releases_slot() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);
        allocator.bind_sdp_slot(Mid::from("s0"), tracks.ids[0]);
        assert_eq!(allocator.assigned_slot_count(), 1);
        let key = allocator.track_handles[&tracks.ids[0]];
        allocator.deactivate_track_binding(key, tracks.ids[0]);
        allocator.remove_track(&tracks.ids[0]);
        assert_eq!(allocator.assigned_slot_count(), 0);
    }

    #[test]
    fn owned_video_allocates_without_a_receiving_track_handle() {
        let mut allocator = setup_allocator();
        let (publisher, track, states) = video_track_with_states(
            crate::entity::fixture_participant_id(),
            Mid::from("source"),
            vec![],
        );
        let track = Track::video(publisher.meta, track.layers().to_vec(), None);
        allocator.seed_layer_states(&states);
        let mid = Mid::from("owned");
        assert!(allocator.install_owned_slot(mid, None, 805.into(), 96u8.into()));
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
        let (desired, _, _) = allocator.update_allocations(
            Instant::now(),
            Bitrate::from(5_000_000),
            |output, publication| {
                (output == VideoOutput::Rtp(mid) && publication == track.id()).then_some(&track)
            },
        );
        assert!(allocator.track_handles.is_empty());
        assert!(desired.as_f64() > 0.0);
        assert!(allocator.current_allocation().as_f64() > 0.0);
        assert!(allocator.current_allocation() <= desired);
    }

    /// A slot must forward only the track it is serving.
    ///
    /// `on_rtp_slot` used to take the track identity from the slot's *target*
    /// rather than from the packet, so a packet still arriving for an outgoing
    /// track was announced under the incoming one. The switcher's per-track gate
    /// then admitted it and walked the wrong cache on the active stream's
    /// timeline, splicing two sources into one egress sequence: the subscriber
    /// saw a frame cut short and the next source's frame continue its numbering,
    /// with nothing to tell it the first was incomplete.
    #[test]
    fn a_slot_ignores_a_packet_belonging_to_another_track() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 2);
        add_slots(&mut allocator, 1);
        allocator.bind_sdp_slot(Mid::from("s0"), tracks.ids[0]);

        let served = allocator
            .slots
            .iter()
            .find_map(|(key, slot)| slot.target().map(|layer| (key, layer.meta.id)));
        let Some((slot_key, served_track)) = served else {
            panic!("the explicit binding must give the slot a track to serve");
        };
        let Some(&foreign) = tracks.ids.iter().find(|id| **id != served_track) else {
            panic!("two tracks were added");
        };

        let mut cache = TrackStreamCache::new();
        let mut writer = StreamWriter::new();
        let mut builder = crate::rtp::test_utils::H264StreamBuilder::new(
            1,
            1000,
            90_000,
            pulsebeam_runtime::time::Instant::now(),
        );
        for pkt in builder.keyframe(4) {
            cache.push(pkt.clone());
            allocator.on_rtp_slot(slot_key, foreign, &pkt, Some(&cache), &mut writer);
        }

        let mut emitted = 0usize;
        while let Some(write) = writer.pop() {
            if matches!(write, crate::track::StreamWrite::Video { .. }) {
                emitted = emitted.saturating_add(1);
            }
        }
        assert_eq!(
            emitted, 0,
            "a packet from a track this slot does not serve must not reach its egress stream"
        );
    }

    #[test]
    fn switch_to_same_active_layer_is_idempotent() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 1);
        add_slots(&mut allocator, 1);

        let publication_id = tracks.ids[0];
        let layer = allocator
            .track(&publication_id)
            .unwrap()
            .lowest_quality()
            .expect("video track has a layer")
            .clone();

        let slot = allocator.slots.values_mut().next().unwrap();
        slot.set_roles_for_test(Some(&layer), None);
        slot.paused = false;

        assert!(
            !slot.switch_to(&layer, false),
            "re-applying the same active layer should not mark a change"
        );
    }

    #[test]
    fn switch_to_accepts_ongoing_upgrade() {
        let pid = crate::entity::fixture_participant_id();
        let mut allocator = setup_allocator();

        let mid = Mid::from("v0");
        let (_, track, mut states) = video_track_with_states(
            pid,
            mid,
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        for layer in track.layers() {
            state_of_mut(&mut states, layer).set_inactive(false);
        }

        allocator.add_slot(SlotConfig::default());
        let slot = allocator.slots.values_mut().next().unwrap();
        let staging = track.by_quality(LayerQuality::Medium).unwrap().clone();
        let new_stage = track.by_quality(LayerQuality::High).unwrap().clone();

        slot.set_roles_for_test(None, Some(&staging));
        slot.paused = false;

        assert!(slot.switch_to(&new_stage, false));
        assert_eq!(slot.test_staging(), Some(new_stage.stream_id()));
    }

    #[test]
    fn switch_to_cancels_transition_when_target_reverts_to_active() {
        let pid = crate::entity::fixture_participant_id();
        let mut allocator = setup_allocator();

        let mid = Mid::from("v0");
        let (_, track, mut states) = video_track_with_states(
            pid,
            mid,
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        for layer in track.layers() {
            state_of_mut(&mut states, layer).set_inactive(false);
        }

        allocator.add_slot(SlotConfig::default());
        let slot = allocator.slots.values_mut().next().unwrap();
        let active = track.by_quality(LayerQuality::Low).unwrap().clone();
        let staging = track.by_quality(LayerQuality::High).unwrap().clone();

        slot.set_roles_for_test(Some(&active), Some(&staging));
        slot.paused = false;

        assert!(slot.switch_to(&active, false));
        assert!(slot.test_staging().is_none());
        assert_eq!(slot.test_active(), Some(active.stream_id()));
    }

    #[test]
    fn switch_to_allows_downgrade_during_transition() {
        let pid = crate::entity::fixture_participant_id();
        let mut allocator = setup_allocator();

        let mid = Mid::from("v0");
        let (_, track, mut states) = video_track_with_states(
            pid,
            mid,
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        for layer in track.layers() {
            state_of_mut(&mut states, layer).set_inactive(false);
        }

        allocator.add_slot(SlotConfig::default());
        let slot = allocator.slots.values_mut().next().unwrap();
        let staging = track.by_quality(LayerQuality::High).unwrap().clone();
        let new_stage = track.by_quality(LayerQuality::Low).unwrap().clone();

        slot.set_roles_for_test(None, Some(&staging));
        slot.paused = false;

        assert!(slot.switch_to(&new_stage, false));
        assert_eq!(slot.test_staging(), Some(new_stage.stream_id()));
    }

    #[test]
    fn force_switch_to_different_track_clears_active_immediately() {
        let mut allocator = setup_allocator();
        let tracks = add_tracks(&mut allocator, 2);
        add_slots(&mut allocator, 1);

        let t0 = allocator.track(&tracks.ids[0]).unwrap();
        let t1 = allocator.track(&tracks.ids[1]).unwrap();
        let active = t0
            .lowest_quality()
            .expect("video track has a layer")
            .clone();
        let new_target = t1
            .lowest_quality()
            .expect("video track has a layer")
            .clone();

        let slot = allocator.slots.values_mut().next().unwrap();
        slot.set_roles_for_test(Some(&active), None);
        slot.paused = false;

        assert!(slot.switch_to(&new_target, true));
        assert!(
            slot.test_active().is_none(),
            "force switch must clear active stream"
        );
        assert_eq!(
            slot.test_staging().map(|s| s.0),
            Some(new_target.meta.id),
            "new track must become staging target"
        );
    }

    #[test]
    fn same_slot_switching_same_track_is_not_duplicate_assignment() {
        let mut allocator = setup_allocator();
        let pid = crate::entity::fixture_participant_id();
        let (tx, track, states) = video_track_with_states(
            pid,
            Mid::from("t"),
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );

        allocator.seed_layer_states(&states);

        allocator.add_track(Track::video(tx.meta, track.layers().to_vec(), None));
        add_slots(&mut allocator, 1);

        allocator.bind_sdp_slot(Mid::from("s0"), track.id());
        let upgraded_layer = track
            .by_quality(LayerQuality::Medium)
            .expect("track should have an upgrade layer")
            .clone();

        {
            let slot = allocator.slots.values_mut().next().unwrap();
            slot.test_promote();
            slot.paused = false;
            // Force a quality transition for the same track, leaving active + staging in one slot.
            slot.switch_to(&upgraded_layer, false);
            assert!(slot.test_active().is_some());
            assert!(slot.test_staging().is_some());
            assert_eq!(
                slot.test_active().unwrap().0,
                slot.test_staging().unwrap().0
            );
        }

        assert!(allocator.no_duplicate_slot_assignments());
        assert_eq!(allocator.slots.len(), 1);
    }
}

#[cfg(test)]
mod slot_switch_tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::alloc_test_support::*;
    use super::*;
    use crate::entity::ConnectionId;
    use crate::log::LogCtx;
    use crate::rtp::conformance::assert_decodable;
    use crate::rtp::test_utils::{H264StreamBuilder, ParameterSetStyle};

    use crate::track::{SourceEncoding, StreamWrite, StreamWriter};

    use crate::media::SimulcastLayer;

    fn test_ctx() -> LogCtx {
        LogCtx {
            connection_id: ConnectionId::new(),
        }
    }

    struct Fixture {
        slot: Slot,
        high: TrackLayer,
        low: TrackLayer,
        caches: HashMap<PublicationKey, TrackStreamCache>,
        writer: StreamWriter,
        emitted: Vec<RtpPacket>,
    }

    impl Fixture {
        fn new() -> Self {
            let pid = crate::entity::fixture_participant_id();
            let (_, track, _states) = video_track_with_states(
                pid,
                Mid::from("v0"),
                vec![
                    SimulcastLayer::new("q"),
                    SimulcastLayer::new("h"),
                    SimulcastLayer::new("f"),
                ],
            );
            let high = track.by_quality(LayerQuality::High).unwrap().clone();
            let low = track.by_quality(LayerQuality::Low).unwrap().clone();

            let mut slot = Slot::new(test_ctx(), SlotConfig::default());
            slot.paused = false;

            Self {
                slot,
                high,
                low,
                caches: HashMap::new(),
                writer: StreamWriter::new(),
                emitted: Vec::new(),
            }
        }

        /// Mirrors `route_video` with the bound encoding and actual wire RID.
        fn ingest(&mut self, layer: &TrackLayer, pkt: &RtpPacket) -> bool {
            let publication_id = layer.meta.id;
            let mut pkt = pkt.clone();
            pkt.ext_vals.rid = layer.rid;
            let cache = self.caches.entry(publication_id).or_default();
            cache.push_encoding(layer.encoding, pkt.clone());
            let promoted = self.slot.on_rtp(
                publication_id,
                pkt.arrival_ts,
                Some(cache),
                &mut self.writer,
            );
            while let Some(w) = self.writer.pop() {
                if let StreamWrite::Video { pkt, .. } = w {
                    self.emitted.push(pkt);
                }
            }
            promoted
        }

        fn ingest_all(&mut self, layer: &TrackLayer, pkts: &[RtpPacket]) -> bool {
            let mut promoted = false;
            for p in pkts {
                promoted |= self.ingest(layer, p);
            }
            promoted
        }
    }

    #[test]
    fn slot_switch_emits_a_decodable_stream_to_the_subscriber() {
        let t0 = Instant::now();
        let mut fx = Fixture::new();
        let (high, low) = (fx.high.clone(), fx.low.clone());
        let mut hi = H264StreamBuilder::new(1, 300, 90_000, t0)
            .with_parameter_sets(ParameterSetStyle::SeparatePacket);
        let mut lo = H264StreamBuilder::new(2, 40_000, 600_000, t0)
            .with_parameter_sets(ParameterSetStyle::SeparatePacket);

        fx.slot.switch_to(&high, false);
        let kf = hi.keyframe(3);
        assert!(fx.ingest_all(&high, &kf));

        for _ in 0..10 {
            let f = hi.delta_frame(3);
            fx.ingest_all(&high, &f);
            let f = lo.delta_frame(2);
            fx.ingest_all(&low, &f);
        }

        fx.slot.switch_to(&low, false);
        let kf = lo.keyframe(2);
        assert!(
            fx.ingest_all(&low, &kf),
            "a fresh keyframe must promote the staged layer"
        );
        for _ in 0..5 {
            let f = lo.delta_frame(2);
            fx.ingest_all(&low, &f);
        }

        assert_eq!(fx.slot.test_active(), Some(low.stream_id()));
        assert_decodable(&fx.emitted, "Slot::on_rtp across a simulcast switch");
    }

    #[test]
    fn withdrawing_a_publication_fences_the_old_encoder_and_rebases_on_the_new_keyframe() {
        let t0 = Instant::now();
        let mut fx = Fixture::new();
        let mut primary = fx.high.clone();
        primary.meta.track_id = Some(crate::entity::TrackId::new("camera").unwrap());
        let mut standby = primary.clone();
        standby.meta.connection_id = ConnectionId::new();
        standby.meta.id = standby
            .meta
            .connection_id
            .fixture_publication(crate::entity::TrackKind::Video, "camera");
        assert_ne!(standby.meta.id, primary.meta.id);
        let mut old = H264StreamBuilder::new(1, 300, 900_000, t0)
            .with_parameter_sets(ParameterSetStyle::SeparatePacket);
        let mut replacement =
            H264StreamBuilder::new(2, 50_000, 12_000, t0 + Duration::from_millis(300))
                .with_parameter_sets(ParameterSetStyle::SeparatePacket);

        fx.slot.switch_to(&primary, false);
        assert!(fx.ingest_all(&primary, &old.keyframe(3)));
        fx.ingest_all(&primary, &old.delta_frame(3));
        let predecessor = fx.emitted.last().unwrap().clone();
        let cutoff = fx.emitted.len();

        // Track removal stops the slot, then the scoped subscription gets its
        // new publication. Both sources use the same encoding and track label.
        fx.slot.stop();
        fx.slot.switch_to(&standby, false);
        assert!(!fx.ingest_all(&primary, &old.keyframe(3)));
        assert!(!fx.ingest_all(&standby, &replacement.delta_frame(3)));
        assert_eq!(fx.emitted.len(), cutoff);
        assert!(fx.slot.test_active().is_none());

        let fresh = replacement.keyframe(3);
        assert!(fresh.last().unwrap().rtp_ts.numer() < predecessor.rtp_ts.numer());
        assert!(fx.ingest_all(&standby, &fresh));
        let first = &fx.emitted[cutoff];
        assert_eq!(*first.seq_no, *predecessor.seq_no + 1);
        assert!(first.rtp_ts.numer() > predecessor.rtp_ts.numer());
        assert_eq!(fx.slot.test_active(), Some(standby.stream_id()));
        let after_switch = fx.emitted.len();
        assert!(!fx.ingest_all(&primary, &old.delta_frame(3)));
        assert_eq!(fx.emitted.len(), after_switch);
        fx.ingest_all(&standby, &replacement.delta_frame(3));
        assert_decodable(&fx.emitted, "scoped publication replacement");
    }

    #[test]
    fn a_stale_gop_defers_the_switch_and_keeps_the_current_layer_flowing() {
        let t0 = Instant::now();
        let mut fx = Fixture::new();
        let (high, low) = (fx.high.clone(), fx.low.clone());
        let mut hi = H264StreamBuilder::new(1, 300, 90_000, t0)
            .with_parameter_sets(ParameterSetStyle::SeparatePacket);
        // The low layer's keyframe is far in the past; its GOP is long.
        let mut lo = H264StreamBuilder::new(2, 40_000, 600_000, t0)
            .with_parameter_sets(ParameterSetStyle::SeparatePacket);

        fx.slot.switch_to(&high, false);
        fx.ingest_all(&high, &hi.keyframe(3));
        let lo_kf = lo.keyframe(2);
        fx.ingest_all(&low, &lo_kf);

        // Push the low layer's segment past the replay window.
        let frames = 10;
        for _ in 0..frames {
            let f = hi.delta_frame(3);
            fx.ingest_all(&high, &f);
            let f = lo.delta_frame(2);
            fx.ingest_all(&low, &f);
        }

        let before = fx.emitted.len();
        fx.slot.switch_to(&low, false);
        for _ in 0..3 {
            let f = lo.delta_frame(2);
            fx.ingest_all(&low, &f);
        }

        assert_eq!(
            fx.slot.test_active(),
            Some(high.stream_id()),
            "a stale GOP must not be burst at the subscriber"
        );
        assert_eq!(
            fx.emitted.len(),
            before,
            "the staged layer must not leak packets before it is promoted"
        );

        // The high layer keeps flowing while we wait.
        let f = hi.delta_frame(3);
        fx.ingest_all(&high, &f);
        assert!(fx.emitted.len() > before);

        // PLI is what unblocks the switch. The fanout binding is what addresses
        // it: without one the shard can only drop the request, so `pli_retry`
        // withholds it rather than burning a retry on a request that cannot land.
        let mut sink = crate::participant::event::test_utils::MockParticipantSink::new();
        let mut keys: SlotMap<TrackHandle, ()> = SlotMap::with_key();
        let fanouts: HashMap<PublicationKey, TrackHandle> =
            [(low.stream_id().0, keys.insert(()))].into_iter().collect();
        fx.slot
            .pli_retry(Instant::now(), &mut sink, |publication_id| {
                fanouts.get(&publication_id).copied()
            });
        assert_eq!(
            sink.reverse_requests.first().copied(),
            fanouts.get(&low.stream_id().0).copied(),
            "a deferred switch must keep asking the publisher for a keyframe"
        );

        // And once the publisher answers, the switch completes.
        let kf = lo.keyframe(2);
        assert!(fx.ingest_all(&low, &kf));
        assert_eq!(fx.slot.test_active(), Some(low.stream_id()));
        assert_decodable(&fx.emitted, "deferred switch after PLI");
    }

    #[test]
    fn stable_receiver_retries_until_a_fresh_usable_keyframe_arrives() {
        for ssrc_bound in [false, true] {
            let t0 = Instant::now();
            let mut fx = Fixture::new();
            if ssrc_bound {
                fx.high.rid = None;
                fx.high.encoding = SourceEncoding::Ssrc(1_u32.into());
                fx.low.rid = None;
                fx.low.encoding = SourceEncoding::Ssrc(2_u32.into());
            }
            let (high, low) = (fx.high.clone(), fx.low.clone());
            let mut hi = H264StreamBuilder::new(1, 300, 90_000, t0)
                .with_parameter_sets(ParameterSetStyle::SeparatePacket);
            let mut lo = H264StreamBuilder::new(2, 40_000, 600_000, t0)
                .with_parameter_sets(ParameterSetStyle::SeparatePacket);
            fx.slot.switch_to(&high, false);
            fx.ingest_all(&high, &hi.keyframe(3));
            assert!(matches!(fx.slot.state(), SlotState::Stable));

            let requested_at = t0 + Duration::from_millis(1);
            fx.slot.request_keyframe(requested_at);
            let mut keys: SlotMap<TrackHandle, ()> = SlotMap::with_key();
            let fanout = keys.insert(());
            let mut sink = crate::participant::event::test_utils::MockParticipantSink::new();
            let retry = |slot: &mut Slot, now, sink: &mut _| {
                slot.pli_retry(now, sink, |id| (id == high.meta.id).then_some(fanout));
            };
            retry(&mut fx.slot, requested_at, &mut sink);
            assert!(sink.reverse_requests.is_empty(), "no immediate duplicate");
            let first_retry = requested_at + KEYFRAME_FIRST_RETRY;
            retry(&mut fx.slot, first_retry, &mut sink);
            assert_eq!(sink.reverse_requests, [fanout]);

            // Drop the first response entirely. Another encoding's fresh keyframe
            // and the selected encoding's old segment must not end recovery.
            let _lost = hi.keyframe(3);
            fx.ingest_all(&low, &lo.keyframe(3));
            assert_eq!(fx.slot.recovery_requested_at, Some(requested_at));
            fx.slot.request_keyframe(first_retry);
            let second_retry = first_retry + KEYFRAME_FIRST_RETRY.saturating_mul(2);
            let repeated_at = second_retry - Duration::from_millis(1);
            fx.slot.request_keyframe(repeated_at);
            retry(&mut fx.slot, second_retry, &mut sink);
            assert_eq!(
                sink.reverse_requests,
                [fanout],
                "a repeated receiver PLI defers the server retry without restarting recovery"
            );
            assert_eq!(fx.slot.recovery_requested_at, Some(requested_at));
            let second_retry = repeated_at + KEYFRAME_FIRST_RETRY.saturating_mul(2);
            retry(&mut fx.slot, second_retry, &mut sink);
            assert_eq!(sink.reverse_requests, [fanout, fanout]);

            let incomplete = hi.keyframe(3);
            fx.ingest_all(&high, &incomplete[..incomplete.len().saturating_sub(1)]);
            assert_eq!(fx.slot.recovery_requested_at, Some(requested_at));
            let third_retry = second_retry + KEYFRAME_FIRST_RETRY.saturating_mul(4);
            retry(&mut fx.slot, third_retry, &mut sink);
            assert_eq!(sink.reverse_requests, [fanout, fanout, fanout]);
            for packet in sink.reverse_packets {
                assert!(
                    matches!(packet.decode(), Some(crate::participant::reverse::ReverseInput::Keyframe { encoding, kind: crate::media::KeyframeRequestKind::Pli }) if encoding == high.encoding)
                );
            }

            let before = fx.emitted.len();
            fx.ingest_all(&high, &hi.keyframe(3));
            fx.ingest_all(&high, &hi.delta_frame(3));
            assert_eq!(fx.slot.recovery_requested_at, None);
            assert_eq!(fx.slot.test_active(), Some(high.stream_id()));
            assert_decodable(
                &fx.emitted[before..],
                "stable receiver recovery after lost and unusable responses",
            );
            let mut done = crate::participant::event::test_utils::MockParticipantSink::new();
            retry(
                &mut fx.slot,
                third_retry + KEYFRAME_KEEPALIVE_INTERVAL,
                &mut done,
            );
            assert!(done.reverse_requests.is_empty());

            fx.slot.request_keyframe(third_retry);
            fx.slot.switch_to(&low, false);
            assert_eq!(
                fx.slot.recovery_requested_at, None,
                "retarget retires old recovery"
            );
            fx.slot.stop();
            retry(
                &mut fx.slot,
                third_retry + KEYFRAME_KEEPALIVE_INTERVAL,
                &mut done,
            );
            assert!(done.reverse_requests.is_empty(), "stopping retires retries");
        }
    }

    #[test]
    fn many_slot_switches_stay_decodable_and_never_reuse_a_sequence_number() {
        let t0 = Instant::now();
        let mut fx = Fixture::new();
        let (high, low) = (fx.high.clone(), fx.low.clone());
        let mut hi = H264StreamBuilder::new(1, 65_000, 90_000, t0)
            .with_parameter_sets(ParameterSetStyle::AggregatedWithIdr);
        let mut lo = H264StreamBuilder::new(2, 65_500, 4_000_000, t0)
            .with_parameter_sets(ParameterSetStyle::SeparatePacket);

        fx.slot.switch_to(&high, false);
        fx.ingest_all(&high, &hi.keyframe(3));

        for round in 0..30 {
            for _ in 0..4 {
                let f = hi.delta_frame(3);
                fx.ingest_all(&high, &f);
                let f = lo.delta_frame(2);
                fx.ingest_all(&low, &f);
            }
            let to_low = round % 2 == 0;
            let target = if to_low { low.clone() } else { high.clone() };
            fx.slot.switch_to(&target, false);
            if to_low {
                let kf = lo.keyframe(2);
                fx.ingest_all(&low, &kf);
                let f = hi.delta_frame(3);
                fx.ingest_all(&high, &f);
            } else {
                let kf = hi.keyframe(3);
                fx.ingest_all(&high, &kf);
                let f = lo.delta_frame(2);
                fx.ingest_all(&low, &f);
            }
        }

        assert_decodable(&fx.emitted, "30 slot switches");

        let mut seen = std::collections::HashMap::new();
        for (i, p) in fx.emitted.iter().enumerate() {
            if let Some(prev) = seen.insert(*p.seq_no, i) {
                panic!("output seq {} emitted at both {prev} and {i}", *p.seq_no);
            }
        }
    }
}
