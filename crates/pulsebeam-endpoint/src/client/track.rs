#![allow(
    clippy::disallowed_types,
    reason = "Track distributes immutable publisher snapshots through ArcSwap"
)]

use arc_swap::ArcSwap;
use std::fmt::{Debug, Display};
use std::sync::Arc;
use std::time::Duration;

#[cfg(any(test, feature = "test-utils"))]
use crate::client::media::Mid;
use crate::client::media::{Rid, Ssrc};
use crate::client::monitor::{StreamFacts, StreamMonitor, StreamStats};
#[cfg(any(test, feature = "test-utils"))]
use pulsebeam_core::identity::ParticipantId;
use pulsebeam_core::identity::PublicationKey;
use pulsebeam_core::identity::{ProjectId, RoomId};
use pulsebeam_core::identity::{TrackId, TrackKind};
pub use pulsebeam_core::simulcast::LayerQuality;
use pulsebeam_runtime::time::Instant;
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectRoomKey {
    pub project: ProjectId,
    pub room: RoomId,
}

/// Catalog revision at publication admission, stable until withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicationLifetime(pub u64);
pub fn named_track(track: &Track) -> Option<pulsebeam_app::Address> {
    let meta = track.meta();
    Some(pulsebeam_app::Address {
        room: meta.room.room,
        participant: meta.origin,
        kind: track.id().kind(),
        track: meta.track_id?,
    })
}
impl std::fmt::Debug for ProjectRoomKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectRoomKey")
            .field("project", &self.project)
            .finish_non_exhaustive()
    }
}

impl ProjectRoomKey {
    pub fn fabric_namespace(self) -> String {
        pulsebeam_app::interest::namespace(self.project, self.room)
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub fn fixture(room: RoomId) -> Self {
        Self {
            project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room,
        }
    }
}

/// A prepared encoding selector, scoped to one track. SSRC lanes do not invent
/// wire RIDs; the real optional RID remains transport metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SourceEncoding {
    Rid(Option<Rid>),
    Ssrc(Ssrc),
}

impl SourceEncoding {
    pub fn matches(self, ssrc: Ssrc, rid: Option<Rid>) -> bool {
        match self {
            Self::Rid(expected) => expected == rid,
            Self::Ssrc(expected) => expected == ssrc,
        }
    }
}

impl From<Option<Rid>> for SourceEncoding {
    fn from(rid: Option<Rid>) -> Self {
        Self::Rid(rid)
    }
}

impl Display for SourceEncoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rid(rid) => f.write_str(rid.as_deref().unwrap_or("_")),
            Self::Ssrc(ssrc) => write!(f, "ssrc:{ssrc}"),
        }
    }
}

pub type StreamId = (PublicationKey, SourceEncoding);

/// Leading-edge debounce interval for keyframe requests forwarded upstream.
pub const KEYFRAME_DEBOUNCE: Duration = Duration::from_millis(500);
pub const MAX_SIMULCAST_LAYERS: usize = LayerQuality::RANKS.len();

#[derive(Eq, PartialEq, Hash, Clone)]
pub struct TrackMeta {
    pub room: crate::client::track::ProjectRoomKey,
    pub id: pulsebeam_core::identity::PublicationKey,
    pub origin: pulsebeam_core::identity::ParticipantId,
    /// The connection incarnation that published this track.
    pub connection_id: pulsebeam_core::identity::ConnectionId,
    pub track_id: Option<TrackId>,
}

impl std::fmt::Debug for TrackMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackMeta")
            .field("project", &self.room.project)
            .field("connection_id", &self.connection_id)
            .field("publication_id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct UpstreamTrackLayer {
    pub rid: Option<Rid>,
    pub encoding: SourceEncoding,
    vla_index: Option<u8>,
    pub monitor: StreamMonitor,
}

impl PartialEq for UpstreamTrackLayer {
    fn eq(&self, other: &Self) -> bool {
        self.rid == other.rid && self.encoding == other.encoding
    }
}

impl Eq for UpstreamTrackLayer {}

impl UpstreamTrackLayer {
    pub fn poll_stats(&mut self, now: Instant, is_any_sibling_active: bool) {
        self.monitor.poll(now, is_any_sibling_active);
    }

    /// Apply a (track-wide) Video Layers Allocation to this layer using its
    /// learned stream index: the sender's declared target bitrate, resolution,
    /// and active/inactive state.
    fn apply_vla(&mut self, vla: &pulsebeam_core::vla::VideoLayersAllocation) {
        let Some(idx) = self.vla_index.map(usize::from) else {
            return;
        };
        let target_bps = vla_stream_target_bps(vla, idx).unwrap_or(0);
        let height = vla_stream_height_px(vla, idx);
        let first_declaration = self.monitor.apply_vla(target_bps, height);

        // Record the per-decode-target cost ladder and frame rate so the allocator
        // can cost each temporal rung rather than estimating.
        let temporal = vla_stream_temporal_cumulative_kbps(vla, idx);
        let full_fps = vla_stream_framerate(vla, idx).unwrap_or(0);
        if !temporal.is_empty() {
            self.monitor.set_temporal_ladder(&temporal, full_fps);
        }
        if first_declaration {
            tracing::info!(
                encoding = ?self.encoding,
                target_kbps = target_bps / 1000,
                reported_height = ?height,
                allocation = ?vla,
                "VLA: sender declared layer target bitrate; allocating on it"
            );
        }
    }
}

/// Declared target bitrate (bps) for simulcast stream `idx` in a Video Layers
/// Allocation: the highest cumulative temporal bitrate across its spatial
/// layers. `None` when the stream is absent or declared inactive.
pub fn vla_stream_target_bps(
    vla: &pulsebeam_core::vla::VideoLayersAllocation,
    idx: usize,
) -> Option<u64> {
    let stream = vla.simulcast_streams.get(idx)?;
    let kbps = stream
        .spatial_layers
        .iter()
        .filter_map(|sl| sl.temporal_layers.iter().map(|t| t.cumulative_kbps).max())
        .max()?;
    Some(kbps.saturating_mul(1000))
}

/// Declared frame height (px) for simulcast stream `idx`: the tallest spatial
/// layer that carries a resolution. `None` when absent (VLA omits resolution).
pub fn vla_stream_height_px(
    vla: &pulsebeam_core::vla::VideoLayersAllocation,
    idx: usize,
) -> Option<u32> {
    let stream = vla.simulcast_streams.get(idx)?;
    stream
        .spatial_layers
        .iter()
        .filter_map(|sl| sl.resolution_and_framerate.as_ref().map(|r| r.height))
        .max()
}

/// Cumulative bitrate (kbps) per decode target for simulcast stream `idx`, from
/// its first spatial layer's temporal ladder — the per-temporal costs the SFU
/// allocates each decode target against. Empty when the sender declared none.
pub fn vla_stream_temporal_cumulative_kbps(
    vla: &pulsebeam_core::vla::VideoLayersAllocation,
    idx: usize,
) -> Vec<u64> {
    vla.simulcast_streams
        .get(idx)
        .and_then(|s| s.spatial_layers.first())
        .map(|sl| {
            sl.temporal_layers
                .iter()
                .map(|t| t.cumulative_kbps)
                .collect()
        })
        .unwrap_or_default()
}

/// Declared full frame rate for simulcast stream `idx`: the highest framerate any
/// of its spatial layers reports. `None` when the VLA omits resolution/framerate.
pub fn vla_stream_framerate(
    vla: &pulsebeam_core::vla::VideoLayersAllocation,
    idx: usize,
) -> Option<u32> {
    let stream = vla.simulcast_streams.get(idx)?;
    stream
        .spatial_layers
        .iter()
        .filter_map(|sl| {
            sl.resolution_and_framerate
                .as_ref()
                .map(|r| u32::from(r.framerate))
        })
        .max()
}

pub enum UpstreamStats {
    Video(VideoStats),
    Audio(NullStats),
}

impl UpstreamStats {
    fn update(&mut self, monitor: &TrackMonitor) {
        match self {
            Self::Video(stats) => stats.update(monitor),
            Self::Audio(stats) => stats.update(monitor),
        }
    }
}

pub struct UpstreamTrack {
    pub meta: TrackMeta,
    /// One monitor for the whole track. It owns every simulcast encoding's
    /// ingest state and all cross-encoding reasoning (VLA fan-out, sibling
    /// activity, aggregate demand), while each encoding keeps its own
    /// `StreamStats` so the downstream allocator still sees per-layer metadata.
    pub monitor: TrackMonitor,
    stats: UpstreamStats,
}

impl PartialEq for UpstreamTrack {
    fn eq(&self, other: &Self) -> bool {
        self.meta == other.meta && self.monitor == other.monitor
    }
}

impl Eq for UpstreamTrack {}

impl UpstreamTrack {
    pub fn by_rid_mut(&mut self, rid: &Option<Rid>) -> Option<&mut UpstreamTrackLayer> {
        self.monitor.by_rid_mut(rid)
    }

    pub fn poll_stats(&mut self, now: Instant) {
        self.monitor.poll(now);
        self.stats.update(&self.monitor);
    }
}

/// The whole-track monitor: every simulcast encoding of one upstream track,
/// mashed into a single unit. Per-encoding metrics stay separated (each
/// `UpstreamTrackLayer` owns its own `StreamStats`) so the allocator keeps its
/// fine-grained per-layer view, but the cross-encoding decisions — a VLA on one
/// encoding describing all of them, whether a layer has a live sibling, the
/// track's aggregate demand — are made here where the whole ladder is visible.
#[derive(Debug)]
pub struct TrackMonitor {
    encodings: Vec<UpstreamTrackLayer>,
    measure_spatial_dd: bool,
}

impl PartialEq for TrackMonitor {
    fn eq(&self, other: &Self) -> bool {
        self.encodings == other.encodings
    }
}

impl Eq for TrackMonitor {}

impl TrackMonitor {
    fn new(encodings: Vec<UpstreamTrackLayer>) -> Self {
        Self {
            encodings,
            measure_spatial_dd: false,
        }
    }

    pub fn measure_spatial_dd(&mut self) {
        self.measure_spatial_dd = true;
    }

    pub fn restart_fabric_loss_window(&mut self, ssrc: Ssrc, now: Instant) {
        if let Some(layer) = self
            .encodings
            .iter_mut()
            .find(|layer| layer.encoding == SourceEncoding::Ssrc(ssrc))
        {
            layer.monitor.restart_loss_window(now);
        }
    }

    pub fn measure_fabric_dd(
        &mut self,
        ssrc: Ssrc,
        rid: Option<Rid>,
        now: Instant,
        facts: Option<StreamFacts>,
        sample: crate::client::monitor::DecodeTargetSample,
    ) {
        if let Some(encoding) = self
            .encodings
            .iter_mut()
            .find(|encoding| encoding.encoding.matches(ssrc, rid))
        {
            if let Some(facts) = facts {
                encoding.monitor.apply_stream_facts(facts);
            }
            encoding.monitor.measure_fabric_targets(now, sample);
        }
    }

    /// Measure the authenticated primary stream for allocation. Fabric owns
    /// dependency qualification and delivery independently of these samples.
    /// Returns whether this live encoding still needs a geometry declaration.
    pub fn measure_fabric(
        &mut self,
        rid: Option<Rid>,
        packet: &pulsebeam_rtc::RtpPacket,
        declared_height: Option<u32>,
    ) -> bool {
        let Some(index) = self
            .encodings
            .iter()
            .position(|encoding| encoding.encoding.matches(packet.header.ssrc.into(), rid))
        else {
            return false;
        };
        // VP9 spatial target identities and rates come from DD and admitted
        // bytes. A VLA declaration must not override their geometry or liveness.
        if !self.measure_spatial_dd
            && let Some(vla) = packet
                .extensions
                .iter()
                .find(|ext| ext.uri.as_ref() == pulsebeam_core::vla::URI)
                .and_then(|ext| pulsebeam_core::vla::VideoLayersAllocation::parse(&ext.value).ok())
        {
            if let Some(encoding) = self.encodings.get_mut(index) {
                encoding.vla_index = Some(vla.current_simulcast_stream_index);
            }
            for encoding in &mut self.encodings {
                encoding.apply_vla(&vla);
            }
        }
        let Some(encoding) = self.encodings.get_mut(index) else {
            return false;
        };
        if let Some(height) = declared_height {
            encoding.monitor.observe_height(height);
        }
        encoding.monitor.observe_primary(
            packet.arrival.into(),
            packet.position,
            packet.payload.len(),
        );
        let stats = encoding.monitor.stats();
        !stats.is_inactive() && stats.observed_height == 0 && stats.decode_target_heights[0] == 0
    }

    pub fn by_rid_mut(&mut self, rid: &Option<Rid>) -> Option<&mut UpstreamTrackLayer> {
        self.encodings
            .iter_mut()
            .find(|s| s.encoding == SourceEncoding::Rid(*rid))
    }

    pub fn layer_states(&self) -> TrackStates {
        self.encodings
            .iter()
            .map(|e| (e.encoding, e.monitor.stats()))
            .collect()
    }

    fn snapshot(&self) -> VideoStatsSnapshot {
        VideoStatsSnapshot {
            layers: self.layer_states(),
            import: None,
        }
    }

    pub fn poll(&mut self, now: Instant) {
        // Derive the sibling gate from packet arrivals, never from the encodings'
        // published `inactive` flags: those flags are what this loop writes, so
        // reading them back closes a feedback loop. It previously oscillated —
        // with every encoding silent, all of them paused on one tick, which made
        // the count zero, which read as "no sibling active" and un-paused them
        // all on the next, at the poll rate for the whole 1s..3s window between
        // the pause and dead timeouts.
        let recent = self
            .encodings
            .iter()
            .filter(|e| e.monitor.has_recent_packets(now))
            .count();
        debug_assert!(recent <= self.encodings.len());

        for encoding in &mut self.encodings {
            let self_recent = encoding.monitor.has_recent_packets(now);
            let is_any_sibling_active = recent.saturating_sub(usize::from(self_recent)) > 0;
            encoding.poll_stats(now, is_any_sibling_active);
        }
    }
}

#[derive(Debug, Clone)]
pub enum Track {
    Audio(AudioTrack),
    Video(VideoTrack),
    Data(DataTrack),
}

#[derive(Debug, Clone)]
pub struct AudioTrack {
    pub meta: TrackMeta,
    pub format: Option<pulsebeam_proto::state::CodecFormat>,
}

#[derive(Debug, Clone)]
pub struct VideoTrack {
    pub meta: TrackMeta,
    pub guarantees_video_dd: bool,
    pub av1_whole_source: bool,
    pub format: Option<pulsebeam_proto::state::CodecFormat>,
    pub layers: Vec<TrackLayer>,
    stats: VideoStats,
}

#[derive(Debug, Clone)]
pub struct DataTrack {
    pub meta: TrackMeta,
    pub fabric_source: Option<std::num::NonZeroU64>,
    pub facts: pulsebeam_proto::state::DataTrack,
    layers: Option<Box<(Vec<TrackLayer>, VideoStats)>>,
}

use crate::client::monitor::MeasuredTargetLadder;

#[derive(Debug, Clone, Default)]
struct VideoStatsSnapshot {
    layers: TrackStates,
    import: Option<ImportWindow>,
}
impl VideoTrack {
    pub fn whole_height(&self, encoding: SourceEncoding) -> Option<u32> {
        let snapshot = self.stats.0.load();
        let (_, layer) = snapshot.layers.iter().find(|(id, _)| *id == encoding)?;
        (layer.observed_height != 0).then_some(layer.observed_height)
    }

    pub fn uses_spatial_dd(&self) -> bool {
        self.guarantees_video_dd
            && self.format.as_ref().is_some_and(|format| {
                format.mime_type.eq_ignore_ascii_case("video/vp9")
                    || format.mime_type.eq_ignore_ascii_case("video/av1")
            })
    }

    // An attachment gives the allocator heights, not prices. Without a
    // measured spatial ladder only the lowest spatial choice is admissible.
    pub fn observe_import_structure(&self, facts: StreamFacts) {
        if !self.guarantees_video_dd
            || self.uses_spatial_dd() != (facts.temporal_only == Some(false))
        {
            return;
        }
        let current = self.stats.0.load();
        let &[(encoding, previous)] = current.layers.as_slice() else {
            return;
        };
        let mut stats = previous;
        stats.temporal_only = facts.temporal_only == Some(true);
        stats.decode_target_heights = facts.decode_target_heights.unwrap_or_default();
        stats.decode_targets = facts.decode_targets.unwrap_or(1).max(1);
        if stats != previous {
            self.stats.0.store(Arc::new(VideoStatsSnapshot {
                layers: vec![(encoding, stats)],
                ..Default::default()
            }));
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum ImportWindow {
    #[default]
    Acquire,
    Normal,
    Restricted(u32),
}

impl VideoStats {
    pub fn needs_spatial_sample(&self, ceiling: u32) -> bool {
        let snapshot = self.0.load();
        let [(_, stats)] = snapshot.layers.as_slice() else {
            return false;
        };
        match snapshot.import {
            Some(ImportWindow::Acquire) => stats
                .decode_target_heights
                .get(..usize::from(stats.decode_targets))
                .is_some_and(|heights| heights.iter().all(|&h| h > 0 && u32::from(h) <= ceiling)),
            _ => false,
        }
    }
    pub fn observe_import_ladder(
        &self,
        ladder: Option<crate::client::monitor::MeasuredTargetLadder>,
        import: Option<ImportWindow>,
    ) -> bool {
        let snapshot = self.0.load();
        let &[(encoding, mut stats)] = snapshot.layers.as_slice() else {
            return false;
        };
        if import == snapshot.import
            && stats
                .spatial_ladder
                .map(|l| (l.context, l.payload_bps, l.heights, l.fps))
                == ladder.map(|l| (l.context, l.payload_bps, l.heights, l.fps))
        {
            return false;
        }
        stats.spatial_ladder = ladder;

        self.0.store(Arc::new(VideoStatsSnapshot {
            import,
            layers: vec![(encoding, stats)],
        }));
        true
    }
}
#[derive(Debug, Clone)]
pub struct VideoStats(Arc<ArcSwap<VideoStatsSnapshot>>);

impl VideoStats {
    fn new(layers: &[TrackLayer]) -> Self {
        let snapshot = VideoStatsSnapshot {
            layers: layers
                .iter()
                .map(|layer| {
                    (
                        layer.encoding,
                        StreamStats::new(
                            false,
                            layer.quality.seed_bitrate_bps(),
                            layer.quality.fallback_height(),
                        ),
                    )
                })
                .collect(),
            import: None,
        };
        Self(Arc::new(ArcSwap::from_pointee(snapshot)))
    }

    // A paused primary still owns its rank. Do not offer it to the
    // allocator before the first measured snapshot replaces the seed.
    pub fn seed_paused(&self, paused: impl Iterator<Item = SourceEncoding>) {
        let mut snapshot = self.0.load_full();
        for encoding in paused {
            if let Some((_, stats)) = Arc::make_mut(&mut snapshot)
                .layers
                .iter_mut()
                .find(|(layer, _)| *layer == encoding)
            {
                stats.inactive = true;
                stats.healthy = false;
            }
        }
        self.0.store(snapshot);
    }

    fn update(&self, monitor: &TrackMonitor) {
        let previous = self.0.load_full();
        let mut snapshot = monitor.snapshot();
        for (rid, current) in &mut snapshot.layers {
            if !current.inactive {
                continue;
            }
            let Some((_, old)) = previous.layers.iter().find(|(old_rid, _)| old_rid == rid) else {
                continue;
            };
            current.bitrate_bps = old.bitrate_bps;
            current.stable_bitrate_bps = old.stable_bitrate_bps;
            current.decode_targets = old.decode_targets;
            current.decode_target_kbps = old.decode_target_kbps;
            current.full_fps = old.full_fps;
        }
        self.0.store(Arc::new(snapshot));
    }

    pub fn wan_allowed_targets(
        &self,
        restrict: impl FnOnce(MeasuredTargetLadder, u32) -> MeasuredTargetLadder,
    ) -> Option<u32> {
        let snapshot = self.0.load();
        if let Some(ImportWindow::Restricted(bps)) = snapshot.import {
            let ladder = snapshot.layers.first()?.1.spatial_ladder?;
            return Some(restrict(ladder, bps).context.active_targets);
        }
        None
    }

    pub fn allocation_layer_states(
        &self,
        restrict: impl FnOnce(MeasuredTargetLadder, u32) -> MeasuredTargetLadder,
    ) -> TrackStates {
        let snapshot = self.0.load();
        let mut layers = snapshot.layers.clone();
        if let Some(ImportWindow::Restricted(bps)) = snapshot.import
            && let [(_, stats)] = layers.as_mut_slice()
        {
            stats.spatial_ladder = stats.spatial_ladder.map(|ladder| restrict(ladder, bps));
        }
        layers
    }
}
#[derive(Debug, Clone)]
pub struct NullStats;

impl NullStats {
    fn new() -> Self {
        Self {}
    }

    fn update(&self, _monitor: &TrackMonitor) {}
}

impl Track {
    pub fn audio(meta: TrackMeta) -> Self {
        Self::Audio(AudioTrack { meta, format: None })
    }

    pub fn video(meta: TrackMeta, layers: Vec<TrackLayer>) -> Self {
        Self::Video(VideoTrack {
            meta,
            guarantees_video_dd: false,
            av1_whole_source: false,
            format: None,
            stats: VideoStats::new(&layers),
            layers,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn data_publication(
        meta: TrackMeta,
        delivery: pulsebeam_proto::state::DataDelivery,
    ) -> Self {
        Self::opaque(
            meta,
            pulsebeam_proto::state::DataTrack::topic(delivery),
            None,
        )
    }

    pub fn opaque(
        meta: TrackMeta,
        facts: pulsebeam_proto::state::DataTrack,
        fabric_source: Option<std::num::NonZeroU64>,
    ) -> Self {
        let layers = facts.require_descriptor.then(|| {
            let layers = vec![TrackLayer {
                meta: meta.clone(),
                encoding: SourceEncoding::Rid(None),
                rid: None,
                quality: LayerQuality::High,
            }];
            let stats = VideoStats::new(&layers);
            Box::new((layers, stats))
        });
        Self::Data(DataTrack {
            layers,
            meta,
            fabric_source,
            facts,
        })
    }

    pub fn fabric_data_source(&self) -> Option<std::num::NonZeroU64> {
        match self {
            Self::Data(track) => track.fabric_source,
            _ => None,
        }
    }

    pub fn meta(&self) -> &TrackMeta {
        match self {
            Self::Audio(track) => &track.meta,
            Self::Video(track) => &track.meta,
            Self::Data(track) => &track.meta,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn meta_mut(&mut self) -> &mut TrackMeta {
        match self {
            Self::Audio(track) => &mut track.meta,
            Self::Video(track) => &mut track.meta,
            Self::Data(track) => &mut track.meta,
        }
    }

    pub fn id(&self) -> PublicationKey {
        self.meta().id
    }

    pub fn kind(&self) -> TrackKind {
        self.id().kind()
    }

    pub fn described(&self) -> bool {
        match self {
            Self::Video(video) => video.guarantees_video_dd,
            Self::Data(data) => data.facts.require_descriptor,
            Self::Audio(_) => false,
        }
    }

    pub fn layers(&self) -> &[TrackLayer] {
        match self {
            Self::Video(track) => &track.layers,
            Self::Data(track) => track
                .layers
                .as_ref()
                .map_or(&[], |layer| layer.0.as_slice()),
            Self::Audio(_) => &[],
        }
    }

    pub fn as_video(&self) -> Option<&VideoTrack> {
        match self {
            Self::Video(track) => Some(track),
            Self::Audio(_) | Self::Data(_) => None,
        }
    }

    pub fn stats(&self) -> Option<VideoStats> {
        match self {
            Self::Data(data) => data.layers.as_ref().map(|layers| layers.1.clone()),
            Self::Video(video) => Some(video.stats.clone()),
            Self::Audio(_) => None,
        }
    }

    pub fn lowest_quality(&self) -> Option<&TrackLayer> {
        self.layers().iter().min_by_key(|l| l.quality)
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn by_quality(&self, quality: LayerQuality) -> Option<&TrackLayer> {
        self.layers().iter().find(|l| l.quality == quality)
    }
}

/// Track shape travels separately from the per-encoding measurements.
#[derive(Clone, Debug)]
pub struct TrackLayer {
    pub meta: TrackMeta,
    pub rid: Option<Rid>,
    pub encoding: SourceEncoding,
    pub quality: LayerQuality,
}

/// Per-encoding measurements for one track.
pub type TrackStates = Vec<(SourceEncoding, StreamStats)>;

impl Eq for TrackLayer {}

impl PartialEq for TrackLayer {
    fn eq(&self, other: &Self) -> bool {
        other.meta == self.meta
            && other.rid == self.rid
            && other.encoding == self.encoding
            && other.quality == self.quality
    }
}

impl TrackLayer {
    pub fn stream_id(&self) -> StreamId {
        (self.meta.id, self.encoding)
    }
}

impl Display for TrackLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.meta.id, self.rid.as_deref().unwrap_or("_"))
    }
}

/// Construct a new audio track sender and its corresponding layer descriptor.
pub fn new_audio(meta: TrackMeta) -> (UpstreamTrack, Track) {
    debug_assert_eq!(meta.id.kind(), TrackKind::Audio);
    let bitrate = 64_000;
    let stream_state = StreamStats::new(true, bitrate, 0);
    let stream_id = format!("{}:_", meta.id);
    let monitor = StreamMonitor::new(meta.id.kind(), stream_id, stream_state);

    let sender = UpstreamTrack {
        meta: meta.clone(),
        monitor: TrackMonitor::new(vec![UpstreamTrackLayer {
            rid: None,
            encoding: SourceEncoding::Rid(None),
            vla_index: None,
            monitor,
        }]),
        stats: UpstreamStats::Audio(NullStats::new()),
    };
    (sender, Track::audio(meta))
}

/// Entries are in signaling order, including paused ranks.
pub struct RankedEncodings(arrayvec::ArrayVec<(SourceEncoding, Option<Rid>), MAX_SIMULCAST_LAYERS>);

impl RankedEncodings {
    fn single(encoding: SourceEncoding) -> Self {
        Self([(encoding, None)].into_iter().collect())
    }

    pub fn single_ssrc(ssrc: Ssrc) -> Self {
        Self::single(SourceEncoding::Ssrc(ssrc))
    }

    pub fn rids(rids: &[impl AsRef<str>]) -> Option<Self> {
        if rids.is_empty() {
            return Some(Self::single(SourceEncoding::Rid(None)));
        }
        let mut ranked = Self(Default::default());
        for name in rids {
            let rid = Rid::new(name.as_ref()).ok()?;
            ranked.push(SourceEncoding::Rid(Some(rid)), Some(rid))?;
        }
        Some(ranked)
    }

    pub fn ssrcs<'a>(sources: impl IntoIterator<Item = (Ssrc, Option<&'a str>)>) -> Option<Self> {
        let mut ranked = Self(Default::default());
        for (ssrc, name) in sources {
            let rid = name.map(Rid::new).transpose().ok()?;
            ranked.push(SourceEncoding::Ssrc(ssrc), rid)?;
        }
        (!ranked.0.is_empty()).then_some(ranked)
    }

    fn push(&mut self, encoding: SourceEncoding, rid: Option<Rid>) -> Option<()> {
        if self
            .0
            .iter()
            .any(|&(other, name)| other == encoding || rid.is_some() && name == rid)
        {
            return None;
        }
        self.0.try_push((encoding, rid)).ok()
    }
}

pub fn new_layered_encodings(
    meta: TrackMeta,
    opaque: Option<pulsebeam_proto::state::DataTrack>,
    encodings: RankedEncodings,
) -> (UpstreamTrack, Track) {
    let mut senders = Vec::with_capacity(encodings.0.len());
    let mut layers = Vec::with_capacity(encodings.0.len());

    // The allocator visits the highest configured quality first.
    for ((encoding, rid), quality) in encodings.0.into_iter().zip(LayerQuality::RANKS).rev() {
        let bitrate = quality.seed_bitrate_bps();
        let fallback_height = quality.fallback_height();
        let stream_state = StreamStats::new(true, bitrate, fallback_height);
        let stream_id = format!("{}:{encoding}", meta.id);
        let monitor = StreamMonitor::new(meta.id.kind(), stream_id, stream_state);

        senders.push(UpstreamTrackLayer {
            rid,
            encoding,
            vla_index: None,
            monitor,
        });
        layers.push(TrackLayer {
            meta: meta.clone(),
            rid,
            encoding,
            quality,
        });
    }

    tracing::info!(publication_id = ?meta.id, layers = ?layers.len(), "discovered video layers mapping");
    let stats = VideoStats::new(&layers);
    let track = if let Some(facts) = opaque {
        Track::Data(DataTrack {
            meta: meta.clone(),
            facts,
            layers: Some(Box::new((layers, stats.clone()))),
            fabric_source: None,
        })
    } else {
        Track::Video(VideoTrack {
            meta: meta.clone(),
            guarantees_video_dd: false,
            av1_whole_source: false,
            format: None,
            layers,
            stats: stats.clone(),
        })
    };

    (
        UpstreamTrack {
            meta,
            monitor: TrackMonitor::new(senders),
            stats: UpstreamStats::Video(stats),
        },
        track,
    )
}

#[cfg(any(test, feature = "test-utils"))]
#[expect(
    clippy::expect_used,
    reason = "Only test fixtures construct predetermined valid names and encoding sets"
)]
pub mod test_utils {
    use super::*;
    use pulsebeam_core::identity::{ConnectionId, PublicationId};
    pub fn fixture_publication(
        connection: ConnectionId,
        kind: TrackKind,
        name: &str,
    ) -> PublicationKey {
        fixture_publication_at(connection, kind, name, std::num::NonZeroU64::MIN)
    }

    pub fn fixture_publication_at(
        connection: ConnectionId,
        kind: TrackKind,
        name: &str,
        incarnation: std::num::NonZeroU64,
    ) -> PublicationKey {
        use sha3::{Digest, Sha3_256};
        let mut hash = Sha3_256::new();
        hash.update(b"pulsebeam.fixture.publication");
        hash.update(connection.as_bytes());
        hash.update([kind as u8]);
        hash.update(incarnation.get().to_be_bytes());
        hash.update(name.as_bytes());
        let digest = hash.finalize();
        let mut bytes = [0u8; 16];
        for (byte, input) in bytes.iter_mut().zip(digest.iter()) {
            *byte = *input;
        }
        if let Some(version) = bytes.get_mut(6) {
            *version = (*version & 0x0f) | 0x70;
        }
        if let Some(variant) = bytes.get_mut(8) {
            *variant = (*variant & 0x3f) | 0x80;
        }
        PublicationKey::new(kind, PublicationId::from_bytes(bytes))
    }
    pub fn fixture_participant_id() -> ParticipantId {
        ParticipantId::new(&ConnectionId::new().as_str())
            .expect("UUIDs are valid participant names")
    }

    pub fn make_video_track(
        participant_id: ParticipantId,
        connection_id: pulsebeam_core::identity::ConnectionId,
        mid: Mid,
        layers: Vec<Rid>,
    ) -> (UpstreamTrack, Track) {
        let publication_id = crate::client::track::test_utils::fixture_publication(
            connection_id,
            TrackKind::Video,
            &mid,
        );
        let meta = TrackMeta {
            connection_id,
            track_id: None,
            room: crate::client::track::ProjectRoomKey::fixture(
                pulsebeam_core::identity::RoomId::new("test-room").expect("valid fixture room"),
            ),
            id: publication_id,
            origin: participant_id,
        };
        new_layered_encodings(
            meta,
            None,
            RankedEncodings::rids(&layers).expect("ranked fixture encodings"),
        )
    }

    pub fn make_audio_track(
        participant_id: ParticipantId,
        connection_id: pulsebeam_core::identity::ConnectionId,
        mid: Mid,
    ) -> (UpstreamTrack, Track) {
        let publication_id = crate::client::track::test_utils::fixture_publication(
            connection_id,
            TrackKind::Audio,
            &mid,
        );
        let meta = TrackMeta {
            connection_id,
            track_id: None,
            room: crate::client::track::ProjectRoomKey::fixture(
                pulsebeam_core::identity::RoomId::new("test-room").expect("valid fixture room"),
            ),
            id: publication_id,
            origin: participant_id,
        };
        crate::client::track::new_audio(meta)
    }
}

#[cfg(test)]
mod vla_tests {
    use super::vla_stream_target_bps;
    use pulsebeam_core::vla::{
        SimulcastStreamAllocation, SpatialLayerAllocation, TemporalLayerAllocation,
        VideoLayersAllocation,
    };

    fn stream(cumulative_kbps: &[u64]) -> SimulcastStreamAllocation {
        SimulcastStreamAllocation {
            spatial_layers: vec![SpatialLayerAllocation {
                temporal_layers: cumulative_kbps
                    .iter()
                    .map(|&c| TemporalLayerAllocation { cumulative_kbps: c })
                    .collect(),
                resolution_and_framerate: None,
            }],
        }
    }

    #[test]
    fn target_is_top_cumulative_temporal_rate() {
        let vla = VideoLayersAllocation {
            current_simulcast_stream_index: 1,
            simulcast_streams: vec![stream(&[100, 150]), stream(&[300, 500, 800])],
        };
        assert_eq!(vla_stream_target_bps(&vla, 0), Some(150_000));
        assert_eq!(vla_stream_target_bps(&vla, 1), Some(800_000));
    }

    #[test]
    fn temporal_ladder_and_framerate_flow_into_stream_state() {
        use super::{vla_stream_framerate, vla_stream_temporal_cumulative_kbps};
        use crate::client::monitor::StreamStats;
        use pulsebeam_core::vla::ResolutionAndFramerate;

        let mut s = stream(&[300, 450, 600]);
        s.spatial_layers
            .first_mut()
            .expect("fixture has a spatial layer")
            .resolution_and_framerate = Some(ResolutionAndFramerate {
            width: 1280,
            height: 720,
            framerate: 30,
        });
        let vla = VideoLayersAllocation {
            current_simulcast_stream_index: 0,
            simulcast_streams: vec![s],
        };

        assert_eq!(
            vla_stream_temporal_cumulative_kbps(&vla, 0),
            vec![300, 450, 600]
        );
        assert_eq!(vla_stream_framerate(&vla, 0), Some(30));

        let mut state = StreamStats::new(false, 0, 720);
        state.set_temporal_ladder(&vla_stream_temporal_cumulative_kbps(&vla, 0), 30);
        assert_eq!(state.decode_target_bps(0), 300_000);
        assert_eq!(state.decode_target_bps(1), 450_000);
        assert_eq!(state.decode_target_bps(2), 600_000);
        assert_eq!(state.full_fps(), 30);
    }

    #[test]
    fn inactive_or_missing_stream_has_no_target() {
        let vla = VideoLayersAllocation {
            current_simulcast_stream_index: 0,
            simulcast_streams: vec![SimulcastStreamAllocation {
                spatial_layers: vec![],
            }],
        };
        assert_eq!(vla_stream_target_bps(&vla, 0), None);
        assert_eq!(vla_stream_target_bps(&vla, 5), None);
    }

    #[test]
    fn height_is_tallest_declared_spatial_layer_or_none() {
        use pulsebeam_core::vla::ResolutionAndFramerate;
        let with_height = |h: u16| SimulcastStreamAllocation {
            spatial_layers: vec![SpatialLayerAllocation {
                temporal_layers: vec![TemporalLayerAllocation {
                    cumulative_kbps: 500,
                }],
                resolution_and_framerate: Some(ResolutionAndFramerate {
                    width: 640,
                    height: u32::from(h),
                    framerate: 30,
                }),
            }],
        };
        let vla = VideoLayersAllocation {
            current_simulcast_stream_index: 0,
            simulcast_streams: vec![with_height(360), stream(&[100])],
        };
        assert_eq!(super::vla_stream_height_px(&vla, 0), Some(360));
        // Stream 1 carries no resolution → fall back to the height guess.
        assert_eq!(super::vla_stream_height_px(&vla, 1), None);
    }
}

#[cfg(test)]
mod simulcast_pause_tests {
    use super::*;
    use std::time::Duration;

    /// A three-encoding video track and a starting instant.
    fn track() -> (UpstreamTrack, Instant) {
        let now = Instant::now();
        let participant = crate::client::track::test_utils::fixture_participant_id();
        let (upstream, _) = test_utils::make_video_track(
            participant,
            pulsebeam_core::identity::ConnectionId::new(),
            Mid::new("v").unwrap(),
            vec![
                Rid::new("q").unwrap(),
                Rid::new("h").unwrap(),
                Rid::new("f").unwrap(),
            ],
        );
        (upstream, now)
    }

    #[test]
    fn configured_rank_is_independent_of_rid_spelling_and_ssrc_order() {
        let (upstream, _) = track();
        for encodings in [
            RankedEncodings::rids(&["f", "paused", "q"]).unwrap(),
            RankedEncodings::ssrcs([
                (90_u32.into(), Some("f")),
                (7_u32.into(), Some("paused")),
                (4_u32.into(), Some("q")),
            ])
            .unwrap(),
        ] {
            let (sender, track) = new_layered_encodings(upstream.meta.clone(), None, encodings);
            for (quality, name) in LayerQuality::RANKS.into_iter().zip(["f", "paused", "q"]) {
                let layer = track.by_quality(quality).unwrap();
                assert_eq!(layer.rid, Some(Rid::new(name).unwrap()));
            }
            assert!(
                sender
                    .monitor
                    .encodings
                    .iter()
                    .map(|input| input.encoding)
                    .eq(track.layers().iter().map(|layer| layer.encoding))
            );
        }
        assert!(RankedEncodings::rids(&["f", "f"]).is_none());
        assert!(RankedEncodings::rids(&["f", "", "q"]).is_none());
        assert!(RankedEncodings::rids(&["q", "h", "f", "four"]).is_none());
        assert!(
            RankedEncodings::ssrcs([(9_u32.into(), Some("a")), (9_u32.into(), Some("b"))])
                .is_none()
        );
    }

    fn feed(upstream: &mut UpstreamTrack, rid: &str, at: Instant) {
        feed_source(
            upstream,
            SourceEncoding::Rid(Some(Rid::new(rid).unwrap())),
            at,
        );
    }

    fn feed_source(upstream: &mut UpstreamTrack, encoding: SourceEncoding, at: Instant) {
        let layer = upstream
            .monitor
            .encodings
            .iter_mut()
            .find(|layer| layer.encoding == encoding)
            .unwrap();
        layer.monitor.observe_primary(at, 1, 1200);
    }

    fn inactive(upstream: &UpstreamTrack) -> Vec<bool> {
        upstream
            .monitor
            .layer_states()
            .iter()
            .map(|(_, s)| s.is_inactive())
            .collect()
    }

    /// The whole track going silent must settle, not oscillate.
    ///
    /// The sibling gate used to read the very `inactive` flags that `poll`
    /// writes: all encodings silent paused them together, which then read back
    /// as "no sibling active" and un-paused them all on the next tick. That ran
    /// at the poll rate for the entire window between the pause and dead
    /// timeouts, flapping every subscriber's allocation with it.
    #[test]
    fn an_entirely_silent_track_does_not_flap_its_encodings() {
        let (mut upstream, start) = track();
        for rid in ["q", "h", "f"] {
            feed(&mut upstream, rid, start);
        }

        // Poll across the whole pause..dead window, and past it, at a realistic tick.
        let mut transitions = 0usize;
        let mut previous = inactive(&upstream);
        for tick in 1..=40u32 {
            let now = start + Duration::from_millis(100) * tick;
            upstream.poll_stats(now);
            let current = inactive(&upstream);
            transitions += previous
                .iter()
                .zip(&current)
                .filter(|(a, b)| a != b)
                .count();
            previous = current;
        }

        assert!(
            transitions <= 3,
            "a silent track must settle into inactive once per encoding, saw {transitions} \
             active/inactive transitions across 3 encodings"
        );
        assert!(
            inactive(&upstream).iter().all(|&i| i),
            "every encoding of a silent track must end up inactive"
        );
    }

    /// The gate still does its real job: a layer the sender dropped while other
    /// encodings keep sending is paused promptly, without waiting out the much
    /// longer dead timeout.
    #[test]
    fn a_layer_dropped_while_siblings_send_is_paused() {
        let (upstream, start) = track();
        let (mut upstream, _) = new_layered_encodings(
            upstream.meta,
            None,
            RankedEncodings::ssrcs([1_u32, 2, 3].map(|ssrc| (ssrc.into(), None))).unwrap(),
        );
        for ssrc in [1_u32, 2, 3] {
            feed_source(&mut upstream, SourceEncoding::Ssrc(ssrc.into()), start);
        }

        // SSRC 3 goes quiet; the other two keep sending past the pause timeout.
        for tick in 1..=25u32 {
            let now = start + Duration::from_millis(100) * tick;
            for ssrc in [1_u32, 2] {
                feed_source(&mut upstream, SourceEncoding::Ssrc(ssrc.into()), now);
            }
            upstream.poll_stats(now);
        }

        let states = upstream.monitor.layer_states();
        let state_of = |ssrc: u32| {
            states
                .iter()
                .find(|(encoding, _)| *encoding == SourceEncoding::Ssrc(ssrc.into()))
                .map(|(_, s)| s.is_inactive())
                .unwrap()
        };
        assert!(state_of(3), "the dropped layer must be paused");
        assert!(!state_of(1), "a sending layer must stay active");
        assert!(!state_of(2), "a sending layer must stay active");
    }
}
