#![allow(
    clippy::disallowed_types,
    reason = "Track distributes immutable publisher snapshots through ArcSwap"
)]

use arc_swap::ArcSwap;
use std::collections::VecDeque;
use std::fmt::{Debug, Display};
use std::sync::Arc;
use std::time::Duration;

use crate::entity::PublicationKey;
use crate::entity::{ParticipantId, TrackId, TrackKind};
use crate::media::{Mid, Pt, Rid, SimulcastLayer, Ssrc};
use crate::rtp::normalize::{Normalization, StreamFacts, StreamNormalizer};
use crate::rtp::{
    RtpPacket,
    monitor::{StreamMonitor, StreamStats},
};
pub use data_track::*;
pub use pulsebeam_core::simulcast::LayerQuality;
use pulsebeam_runtime::time::Instant;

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

pub struct ProcessedRtp {
    pub first: Option<RtpPacket>,
    pub remaining: Vec<RtpPacket>,
    pub request_keyframe: bool,
    pub valid_route: bool,
}

/// Leading-edge debounce interval for keyframe requests forwarded upstream.
pub const KEYFRAME_DEBOUNCE: Duration = Duration::from_millis(500);
pub const MAX_SIMULCAST_LAYERS: usize = 3;

/// Deferred outbound RTP write, applied by the participant core so it can
/// service RTC output between writes.
pub enum StreamWrite {
    Video {
        pkt: RtpPacket,
        publication_id: PublicationKey,
        mid: Mid,
        rid: Option<Rid>,
        ssrc: Ssrc,
        pt: Pt,
    },
    Audio {
        pkt: RtpPacket,
        publication_id: PublicationKey,
        mid: Mid,
        ssrc: Ssrc,
        pt: Pt,
    },
}

const MAX_PENDING_STREAM_WRITES: usize = 256;

/// Reusable packet queue shared by all downstream allocators for one
/// participant. It never touches `Rtc`; callers only enqueue writes.
pub struct StreamWriter {
    pending: VecDeque<StreamWrite>,
}

impl Default for StreamWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamWriter {
    pub fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(64),
        }
    }

    pub fn write_video_owned(
        &mut self,
        pkt: RtpPacket,
        publication_id: PublicationKey,
        mid: Mid,
        rid: Option<Rid>,
        ssrc: Ssrc,
        pt: Pt,
    ) {
        self.push(StreamWrite::Video {
            pkt,
            publication_id,
            mid,
            rid,
            ssrc,
            pt,
        });
    }

    pub fn write_audio_owned(
        &mut self,
        pkt: RtpPacket,
        publication_id: PublicationKey,
        mid: Mid,
        ssrc: Ssrc,
        pt: Pt,
    ) {
        self.push(StreamWrite::Audio {
            pkt,
            publication_id,
            mid,
            ssrc,
            pt,
        });
    }

    fn push(&mut self, write: StreamWrite) {
        if self.pending.len() >= MAX_PENDING_STREAM_WRITES {
            metrics::counter!("participant_stream_write_shed").increment(1);
            return;
        }
        self.pending.push_back(write);
    }

    pub fn pop(&mut self) -> Option<StreamWrite> {
        self.pending.pop_front()
    }

    pub fn discard(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn discard_mid(&mut self, mid: Mid) {
        self.pending.retain(|write| match write {
            StreamWrite::Audio { mid: pending, .. } | StreamWrite::Video { mid: pending, .. } => {
                *pending != mid
            }
        });
    }
}

#[cfg(test)]
mod stream_writer_tests {
    use super::*;

    #[test]
    fn pending_fanout_is_bounded_and_preserves_accepted_order() {
        let connection = crate::entity::ConnectionId::new();
        let audio = connection.fixture_publication(TrackKind::Audio, "a");
        let video = connection.fixture_publication(TrackKind::Video, "v");
        let mut writer = StreamWriter::new();
        for index in 0..MAX_PENDING_STREAM_WRITES.saturating_mul(2) {
            let packet = RtpPacket {
                seq_no: u64::try_from(index).unwrap().into(),
                ..Default::default()
            };
            if index.is_multiple_of(2) {
                writer.write_video_owned(packet, video, Mid::from("v"), None, 1.into(), 96.into());
            } else {
                writer.write_audio_owned(packet, audio, Mid::from("a"), 2.into(), 111.into());
            }
        }
        for index in 0..MAX_PENDING_STREAM_WRITES {
            let (StreamWrite::Video { pkt, .. } | StreamWrite::Audio { pkt, .. }) =
                writer.pop().unwrap();
            assert_eq!(*pkt.seq_no, u64::try_from(index).unwrap());
        }
        assert!(writer.pop().is_none());
        writer.write_audio_owned(
            RtpPacket::default(),
            audio,
            Mid::from("a"),
            2.into(),
            111.into(),
        );
        writer.discard();
        assert!(writer.pop().is_none());
    }
}

#[derive(Eq, PartialEq, Hash, Clone)]
pub struct TrackMeta {
    pub room: crate::entity::ProjectRoomKey,
    pub id: crate::entity::PublicationKey,
    pub origin: crate::entity::ParticipantId,
    /// The connection incarnation that published this track.
    pub connection_id: crate::entity::ConnectionId,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TrackSelector {
    pub(crate) track: Option<PublicationKey>,
    pub(crate) publisher: Option<ParticipantId>,
    pub(crate) kind: Option<TrackKind>,
    pub(crate) label: Option<String>,
}

impl TrackSelector {
    #[cfg(test)]
    pub(crate) fn audio() -> Self {
        Self::kind(TrackKind::Audio)
    }

    #[cfg(test)]
    pub(crate) fn video() -> Self {
        Self::kind(TrackKind::Video)
    }

    #[cfg(test)]
    pub(crate) fn data_topic(publisher: Option<ParticipantId>, label: String) -> Self {
        Self {
            track: None,
            publisher,
            kind: Some(TrackKind::Data),
            label: Some(label),
        }
    }

    pub(crate) fn track(track: PublicationKey) -> Self {
        Self {
            track: Some(track),
            publisher: None,
            kind: None,
            label: None,
        }
    }

    #[cfg(test)]
    fn kind(kind: TrackKind) -> Self {
        Self {
            track: None,
            publisher: None,
            kind: Some(kind),
            label: None,
        }
    }

    pub(crate) fn matches(&self, track: &Track) -> bool {
        self.track.is_none_or(|expected| track.id() == expected)
            && self
                .publisher
                .is_none_or(|expected| track.meta().origin == expected)
            && self.kind.is_none_or(|expected| track.kind() == expected)
            && self
                .label
                .as_deref()
                .is_none_or(|expected| track.publication_label().as_deref() == Some(expected))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionPolicy {
    All,
    Allocated,
}

/// One encoding's ingest: normalize the packet, then measure it.
///
/// The two halves are deliberately separate objects. Normalization is the
/// once-per-node work a future UDP ingress reuses verbatim; measurement is what
/// the whole node shares through `StreamStats`.
#[derive(Debug)]
pub struct UpstreamTrackLayer {
    pub mid: Mid,
    pub rid: Option<Rid>,
    pub encoding: SourceEncoding,
    pub quality: LayerQuality,
    normalizer: StreamNormalizer,
    pub monitor: StreamMonitor,
}

impl PartialEq for UpstreamTrackLayer {
    fn eq(&self, other: &Self) -> bool {
        self.mid == other.mid && self.rid == other.rid && self.encoding == other.encoding
    }
}

impl Eq for UpstreamTrackLayer {}

impl UpstreamTrackLayer {
    pub fn poll_stats(&mut self, now: Instant, is_any_sibling_active: bool) {
        self.monitor.poll(now, is_any_sibling_active);
    }

    fn normalize(&mut self, pkt: RtpPacket) -> Normalization {
        self.normalizer.normalize(pkt)
    }

    fn process_normalized(&mut self, pkt: &RtpPacket, facts: StreamFacts) {
        self.apply_stream_facts(facts);
        self.monitor.process_packet(pkt);
    }

    fn apply_stream_facts(&mut self, facts: StreamFacts) {
        self.monitor.apply_stream_facts(facts);
    }

    #[cfg(test)]
    pub fn process(&mut self, pkt: &mut RtpPacket) -> bool {
        let normalization = self.normalize(std::mem::take(pkt));
        let Some((packet, facts)) = normalization.first else {
            return false;
        };
        if !normalization.remaining.is_empty() {
            return false;
        }
        self.process_normalized(&packet, facts);
        *pkt = packet;
        true
    }

    /// Apply a (track-wide) Video Layers Allocation to this layer using its
    /// learned stream index: the sender's declared target bitrate, resolution,
    /// and active/inactive state.
    fn apply_vla(&mut self, vla: &pulsebeam_core::vla::VideoLayersAllocation) {
        self.normalizer.observe_vla(vla);
        let Some(idx) = self.normalizer.vla_index().map(usize::from) else {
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
pub(crate) fn vla_stream_target_bps(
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
pub(crate) fn vla_stream_height_px(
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
pub(crate) fn vla_stream_temporal_cumulative_kbps(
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
pub(crate) fn vla_stream_framerate(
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
    Data(NullStats),
}

impl UpstreamStats {
    fn update(&mut self, monitor: &TrackMonitor) {
        match self {
            Self::Video(stats) => stats.update(monitor),
            Self::Audio(stats) | Self::Data(stats) => stats.update(monitor),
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

    pub(crate) fn measure_spatial_dd(&mut self) {
        self.measure_spatial_dd = true;
    }

    pub fn process(&mut self, rid: Option<&Rid>, packet: RtpPacket) -> ProcessedRtp {
        let Some(index) = self
            .encodings
            .iter()
            .position(|s| s.encoding.matches(packet.ssrc, rid.copied()))
        else {
            return ProcessedRtp {
                first: None,
                remaining: Vec::new(),
                request_keyframe: false,
                valid_route: false,
            };
        };
        let normalization = self
            .encodings
            .get_mut(index)
            .map(|encoding| encoding.normalize(packet));
        let Some(normalization) = normalization else {
            debug_assert!(false, "located encoding disappeared before normalization");
            return ProcessedRtp {
                first: None,
                remaining: Vec::new(),
                request_keyframe: false,
                valid_route: false,
            };
        };

        let first = normalization
            .first
            .map(|(packet, facts)| self.process_normalized(index, packet, facts));
        let remaining = normalization
            .remaining
            .into_iter()
            .map(|(packet, facts)| self.process_normalized(index, packet, facts))
            .collect();
        ProcessedRtp {
            first,
            remaining,
            request_keyframe: normalization.request_keyframe,
            valid_route: true,
        }
    }

    pub(crate) fn restart_fabric_loss_window(&mut self, ssrc: Ssrc, now: Instant) {
        if let Some(layer) = self
            .encodings
            .iter_mut()
            .find(|layer| layer.encoding == SourceEncoding::Ssrc(ssrc))
        {
            layer.monitor.restart_loss_window(now);
        }
    }

    pub(crate) fn measured_fabric_ladder(
        &self,
        ssrc: Ssrc,
        rid: Option<Rid>,
    ) -> Option<crate::rtp::monitor::MeasuredTargetLadder> {
        self.encodings
            .iter()
            .find(|layer| layer.encoding.matches(ssrc, rid))?
            .monitor
            .measured_spatial_ladder()
    }

    pub(crate) fn measure_fabric_dd(
        &mut self,
        ssrc: Ssrc,
        rid: Option<Rid>,
        now: Instant,
        facts: Option<StreamFacts>,
        sample: crate::route::fabric::local::DecodeTargetSample,
    ) {
        if let Some(encoding) = self
            .encodings
            .iter_mut()
            .find(|encoding| encoding.encoding.matches(ssrc, rid))
        {
            if let Some(facts) = facts {
                encoding.apply_stream_facts(facts);
            }
            encoding.monitor.measure_fabric_targets(now, sample);
        }
    }

    /// Measure the authenticated primary stream for allocation. Fabric owns
    /// dependency qualification and delivery independently of these samples.
    /// Returns whether this live encoding still needs a geometry declaration.
    pub(crate) fn measure_fabric(
        &mut self,
        rid: Option<Rid>,
        packet: &pulsebeam_rtc::RtpPacket,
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
                encoding.normalizer.learn_vla_index(&vla);
            }
            for encoding in &mut self.encodings {
                encoding.apply_vla(&vla);
            }
        }
        let Some(encoding) = self.encodings.get_mut(index) else {
            return false;
        };
        encoding.monitor.observe_primary(
            packet.arrival.into(),
            packet.position,
            packet.payload.len(),
        );
        let stats = encoding.monitor.stats();
        !stats.is_inactive() && stats.observed_height == 0 && stats.decode_target_heights[0] == 0
    }

    fn process_normalized(
        &mut self,
        index: usize,
        packet: RtpPacket,
        facts: StreamFacts,
    ) -> RtpPacket {
        let Some(encoding) = self.encodings.get_mut(index) else {
            debug_assert!(
                false,
                "normalization selected an encoding outside the track"
            );
            return packet;
        };
        encoding.process_normalized(&packet, facts);

        if let Some(vla) = packet.ext_vals.video_layers_allocation().cloned() {
            for encoding in &mut self.encodings {
                encoding.apply_vla(&vla);
            }
        }
        packet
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
            wan_ladder: None,
            wan_budget: None,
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

    /// Aggregate slow-decay demand across every active encoding — the whole
    /// track's stable bitrate, for demand/reservation reasoning that wants the
    /// ladder as one figure rather than per layer.
    pub fn aggregate_stable_bitrate_bps(&self) -> f64 {
        self.encodings
            .iter()
            .filter(|s| !s.monitor.stats().is_inactive())
            .map(|s| s.monitor.stats().stable_bitrate_bps())
            .sum()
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
    pub(crate) format: Option<pulsebeam_proto::state::CodecFormat>,
    pub reverse: Option<crate::route::NodeRouteAddress>,
}

#[derive(Debug, Clone)]
pub struct VideoTrack {
    pub meta: TrackMeta,
    pub(crate) guarantees_video_dd: bool,
    pub(crate) av1_whole_source: bool,
    pub(crate) format: Option<pulsebeam_proto::state::CodecFormat>,
    pub layers: Vec<TrackLayer>,
    stats: VideoStats,
    pub reverse: Option<crate::route::NodeRouteAddress>,
}

#[derive(Debug, Clone)]
pub struct DataTrack {
    pub meta: TrackMeta,
    pub(crate) fabric_source: Option<std::num::NonZeroU64>,
    pub(crate) record_dd: bool,
    pub(crate) byte_record: bool,
    pub(crate) capture_clock: Option<pulsebeam_proto::state::DataV1CaptureClock>,
    pub topic: Option<crate::track::Topic>,
    pub lane: crate::track::DataLane,
    pub reverse: Option<crate::route::NodeRouteAddress>,
}

mod wan_budget;

#[derive(Debug, Clone, Default)]
struct VideoStatsSnapshot {
    layers: TrackStates,
    wan_ladder: Option<WanLadderLease>,
    wan_budget: Option<wan_budget::Lease>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WanLadderLease {
    publisher: crate::shard_update::PublisherAnchor,
    ladder: crate::rtp::monitor::MeasuredTargetLadder,
    expires: Instant,
}

impl VideoTrack {
    pub(crate) fn uses_spatial_dd(&self) -> bool {
        self.guarantees_video_dd
            && self.format.as_ref().is_some_and(|format| {
                format.mime_type.eq_ignore_ascii_case("video/vp9")
                    || format.mime_type.eq_ignore_ascii_case("video/av1")
            })
    }

    #[cfg(any(test, feature = "sim"))]
    pub(crate) fn wan_ladder(
        &self,
        now: Instant,
    ) -> Option<crate::rtp::monitor::MeasuredTargetLadder> {
        self.stats
            .0
            .load()
            .wan_ladder
            .filter(|lease| now < lease.expires)
            .map(|lease| lease.ladder)
    }

    // A temporal structure describes one encoding. Spatial costs and target
    // restrictions still require the measured, leased WAN ladder.
    pub(crate) fn observe_temporal_structure(&self, facts: StreamFacts) {
        if !self.guarantees_video_dd || self.uses_spatial_dd() {
            return;
        }
        let current = self.stats.0.load();
        let &[(encoding, previous)] = current.layers.as_slice() else {
            return;
        };
        let mut stats = previous;
        stats.temporal_only = true;
        stats.decode_target_heights = facts.decode_target_heights.unwrap_or_default();
        stats.decode_targets = facts.decode_targets.unwrap_or(1).max(1);
        if stats != previous {
            self.stats.0.store(Arc::new(VideoStatsSnapshot {
                layers: vec![(encoding, stats)],
                ..Default::default()
            }));
        }
    }

    pub(crate) fn refresh_wan_video_budget(
        &self,
        incarnation: std::num::NonZeroU64,
        cutoff: pulsebeam_link::BindingCutoff,
        bps: u32,
        expires: Instant,
        now: Instant,
    ) {
        let current = self.stats.0.load();
        if now >= expires
            || !cutoff.is_live()
            || current.wan_ladder.is_none_or(|lease| {
                lease.publisher.incarnation != incarnation || now >= lease.expires
            })
        {
            return;
        }
        let next = match current
            .wan_budget
            .as_ref()
            .filter(|budget| budget.applies())
        {
            Some(budget) if budget.cutoff.id() == cutoff.id() => {
                budget.refreshed(bps, expires, now)
            }
            Some(_) => return,
            None => wan_budget::Lease::new(cutoff, bps, expires),
        };
        self.stats.0.store(Arc::new(VideoStatsSnapshot {
            wan_budget: Some(next),
            ..(**current).clone()
        }));
    }

    pub(crate) fn refresh_wan_ladder(
        &self,
        publisher: crate::shard_update::PublisherAnchor,
        ladder: Option<crate::rtp::monitor::MeasuredTargetLadder>,
        expires: Instant,
        now: Instant,
    ) -> bool {
        if now >= expires
            || self.meta.id != publisher.publication
            || self.meta.connection_id != publisher.connection
            || publisher.emission.profile() != pulsebeam_core::fabric::Profile::Vp9
            || !publisher.emission.carries_video_dd()
            || ladder.is_some_and(|ladder| !ladder.valid())
            || self.layers.len() != 1
            || !self
                .format
                .as_ref()
                .is_some_and(|format| format.mime_type.eq_ignore_ascii_case("video/vp9"))
        {
            return false;
        }
        let next = ladder.map(|ladder| WanLadderLease {
            publisher,
            ladder,
            expires,
        });
        let current = self.stats.0.load();
        if let (Some(old), Some(new)) = (current.wan_ladder, next)
            && old.publisher == new.publisher
            && new.ladder.through < old.ladder.through
        {
            return false;
        }
        let &[(encoding, mut stats)] = current.layers.as_slice() else {
            return false;
        };
        if current.wan_ladder != next || !stats.spatial_dd {
            stats.spatial_dd = true;
            self.stats.0.store(Arc::new(VideoStatsSnapshot {
                layers: vec![(encoding, stats)],
                wan_ladder: next,
                wan_budget: match (current.wan_ladder, next) {
                    (Some(previous), Some(next)) if previous.publisher == next.publisher => {
                        current.wan_budget.clone()
                    }
                    _ => None,
                },
            }));
        }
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
            wan_ladder: None,
            wan_budget: None,
        };
        Self(Arc::new(ArcSwap::from_pointee(snapshot)))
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

    pub(crate) fn wan_allowed_targets(&self, now: Instant) -> Option<u32> {
        let snapshot = self.0.load();
        let lease = snapshot.wan_ladder.filter(|lease| now < lease.expires)?;
        let budget = snapshot
            .wan_budget
            .as_ref()
            .filter(|budget| budget.applies())?;
        Some(budget.restrict(lease.ladder).context.active_targets)
    }

    pub(crate) fn allocation_layer_states(&self, now: Instant) -> TrackStates {
        let snapshot = self.0.load();
        let mut layers = snapshot.layers.clone();
        if let ([(_, stats)], Some(lease)) = (layers.as_mut_slice(), snapshot.wan_ladder)
            && now < lease.expires
        {
            stats.spatial_ladder = Some(
                snapshot
                    .wan_budget
                    .as_ref()
                    .filter(|budget| budget.applies())
                    .map_or(lease.ladder, |budget| budget.restrict(lease.ladder)),
            );
        }
        layers
    }

    #[cfg(test)]
    pub(crate) fn layer_states(&self) -> TrackStates {
        self.0.load().layers.clone()
    }
}

/// Measurement for one Fabric-native spatial encoding. It publishes the same
/// snapshot consumed by RTC subscriptions; only the owning shard mutates it.
pub(crate) struct FabricVideoMonitor {
    encoding: SourceEncoding,
    publication: PublicationKey,
    monitor: StreamMonitor,
    stats: VideoStats,
    published: StreamStats,
    fallback_height: u32,
    due: Option<Instant>,
}

impl FabricVideoMonitor {
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    pub(crate) fn new(track: &Track) -> Option<Self> {
        let Track::Video(track) = track else {
            return None;
        };
        let [layer] = track.layers.as_slice() else {
            return None;
        };
        if !track.uses_spatial_dd() {
            return None;
        }
        let seed = StreamStats::new(true, 0, layer.quality.fallback_height());
        let mut monitor = Self {
            encoding: layer.encoding,
            publication: track.meta.id,
            monitor: StreamMonitor::new(TrackKind::Video, track.meta.id.to_string(), seed),
            stats: track.stats.clone(),
            published: seed,
            fallback_height: seed.height,
            due: None,
        };
        monitor.store(seed);
        Some(monitor)
    }

    pub(crate) fn observe(&mut self, now: Instant, report: &crate::route::fabric::local::Offers) {
        if let Some((seq, len)) = report.admitted_endpoint {
            self.monitor.observe_primary(now, seq, len);
            if self.due.is_none() {
                self.due = now.checked_add(Self::POLL_INTERVAL);
            }
        }
        if let Some(facts) = report.dd_structure {
            self.monitor.apply_stream_facts(facts);
        }
        let context_changed = self.monitor.measure_fabric_targets(now, report.dd_sample);
        if report.dd_structure.is_some() || context_changed {
            self.publish();
        }
    }

    pub(crate) fn measured_ladder(&self) -> Option<crate::rtp::monitor::MeasuredTargetLadder> {
        self.monitor.measured_spatial_ladder()
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.due
    }

    pub(crate) fn poll(&mut self, now: Instant) {
        if !self.due.is_some_and(|due| now >= due) {
            return;
        }
        self.monitor.poll(now, false);
        self.publish();
        self.due = now
            .checked_add(Self::POLL_INTERVAL)
            .filter(|_| !self.published.inactive);
    }

    pub(crate) fn reset(&mut self) {
        self.monitor = StreamMonitor::new(
            TrackKind::Video,
            self.publication.to_string(),
            StreamStats::new(true, 0, self.fallback_height),
        );
        self.due = None;
        self.publish();
    }

    fn publish(&mut self) {
        let mut stats = self.monitor.stats();
        stats.observed_height =
            u32::from(stats.decode_target_heights.into_iter().max().unwrap_or(0));
        stats.height = if stats.observed_height == 0 {
            self.fallback_height
        } else {
            stats.observed_height
        };
        if self.published != stats {
            self.store(stats);
        }
    }

    fn store(&mut self, stats: StreamStats) {
        self.stats.0.store(Arc::new(VideoStatsSnapshot {
            layers: vec![(self.encoding, stats)],
            wan_ladder: None,
            wan_budget: None,
        }));
        self.published = stats;
    }
}

#[cfg(test)]
mod fabric_video_monitor_tests {
    use super::*;
    use crate::route::fabric::local::{DecodeTargetRateContext, DecodeTargetSample, Offers};

    #[test]
    fn wan_ladder_refresh_is_shared_and_lease_bounded() {
        use crate::{
            route::fabric::local::Emission, rtp::monitor::MeasuredTargetLadder,
            shard_update::PublisherAnchor,
        };
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        let (_, mut track) = test_utils::make_video_track(
            crate::entity::fixture_participant_id(),
            crate::entity::ConnectionId::new(),
            Mid::from("v"),
            Vec::new(),
        );
        let Track::Video(video) = &mut track else {
            panic!("expected video")
        };
        video.format = pulsebeam_proto::state::CodecFormat::stock("video/vp9");
        let reader = video.clone();
        let publisher = PublisherAnchor {
            publication: video.meta.id,
            connection: video.meta.connection_id,
            incarnation: std::num::NonZeroU64::MIN,
            emission: Emission::new(Profile::Vp9, &[ExtensionKind::DependencyDescriptor]).unwrap(),
        };
        let ladder = MeasuredTargetLadder {
            context: DecodeTargetRateContext {
                structure_origin: 100,
                active_targets: 0b101,
            },
            through: 120,
            heights: [180, 0, 720],
            payload_bps: [100_000, 0, 800_000],
            fps: [30, 0, 30],
        };
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        assert!(video.refresh_wan_ladder(publisher, Some(ladder), deadline, now));
        assert!(!video.refresh_wan_ladder(
            publisher,
            Some(MeasuredTargetLadder {
                through: 119,
                ..ladder
            }),
            deadline,
            now
        ));
        assert_eq!(reader.wan_ladder(now), Some(ladder));
        assert_eq!(reader.wan_ladder(deadline), None);
        assert!(video.refresh_wan_ladder(publisher, None, deadline, now));
        assert_eq!(reader.wan_ladder(now), None);
    }

    #[test]
    fn spatial_snapshot_tracks_costs_and_clears_unqualified_evidence() {
        let (_, mut track) = test_utils::make_video_track(
            crate::entity::fixture_participant_id(),
            crate::entity::ConnectionId::new(),
            Mid::from("v"),
            Vec::new(),
        );
        let Track::Video(video) = &mut track else {
            panic!("expected video")
        };
        video.guarantees_video_dd = true;
        video.format = Some(pulsebeam_proto::state::CodecFormat {
            mime_type: "video/vp9".into(),
            ..Default::default()
        });
        let encoding = video.layers[0].encoding;
        let stats = video.stats.clone();
        let snapshot = || {
            let entries = stats.layer_states();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, encoding);
            entries[0].1
        };
        let mut monitor = FabricVideoMonitor::new(&track).unwrap();
        let initial = snapshot();
        assert!(initial.is_inactive());
        assert_ne!(initial.height, 0);
        assert_eq!(initial.observed_height, 0);
        let start = Instant::now();
        for seq in 0..81_u64 {
            let now = start + Duration::from_millis(seq * 50);
            monitor.observe(
                now,
                &Offers {
                    admitted_endpoint: Some((seq, 1000)),
                    dd_structure: (seq == 0).then_some(StreamFacts {
                        decode_targets: Some(3),
                        decode_target_heights: Some([180, 360, 720]),
                        temporal_only: Some(false),
                    }),
                    dd_sample: DecodeTargetSample::Measured {
                        context: DecodeTargetRateContext {
                            structure_origin: 0,
                            active_targets: 0b111,
                        },
                        through: seq,
                        bytes: [250, 500, 1000],
                        pictures: [1, 1, 1],
                    },
                    ..Offers::default()
                },
            );
            monitor.poll(now);
        }
        let live = snapshot();
        assert!(live.is_healthy());
        assert_eq!(live.decode_target_heights, [180, 360, 720]);
        assert_eq!(live.observed_height, 720);
        assert!(0 < live.decode_target_bps(0));
        assert!(live.decode_target_bps(0) < live.decode_target_bps(1));
        assert!(live.decode_target_bps(1) < u64::from(live.bitrate_bps));
        let ladder = monitor.measured_ladder().unwrap();
        assert_eq!(ladder.through, 80);
        assert_eq!(ladder.heights, [180, 360, 720]);
        assert_eq!(ladder.payload_bps, live.measured_decode_target_bps);
        monitor.observe(
            start + Duration::from_millis(4050),
            &Offers {
                dd_sample: DecodeTargetSample::Unknown {
                    through: ladder.through + 1,
                },
                ..Offers::default()
            },
        );
        assert_eq!(snapshot().decode_target_bps(0), 0);
        assert!(monitor.measured_ladder().is_none());
        monitor.poll(start + Duration::from_secs(8));
        assert!(snapshot().is_inactive());
        assert!(monitor.deadline().is_none());
        monitor.reset();
        assert_eq!(snapshot(), initial);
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
    pub fn audio(meta: TrackMeta, reverse: Option<crate::route::NodeRouteAddress>) -> Self {
        Self::Audio(AudioTrack {
            meta,
            reverse,
            format: None,
        })
    }

    pub fn video(
        meta: TrackMeta,
        layers: Vec<TrackLayer>,
        reverse: Option<crate::route::NodeRouteAddress>,
    ) -> Self {
        Self::Video(VideoTrack {
            meta,
            guarantees_video_dd: false,
            av1_whole_source: false,
            format: None,
            stats: VideoStats::new(&layers),
            layers,
            reverse,
        })
    }

    pub fn data(
        meta: TrackMeta,
        topic: Topic,
        lane: DataLane,
        reverse: Option<crate::route::NodeRouteAddress>,
    ) -> Self {
        Self::Data(DataTrack {
            meta,
            topic: Some(topic),
            fabric_source: None,
            record_dd: false,
            byte_record: false,
            capture_clock: None,
            lane,
            reverse,
        })
    }

    #[cfg(test)]
    pub(crate) fn data_publication(meta: TrackMeta, lane: DataLane) -> Self {
        Self::native_data_publication(meta, lane, None, None, false)
    }

    pub(crate) fn native_data_publication(
        meta: TrackMeta,
        lane: DataLane,
        fabric_source: Option<std::num::NonZeroU64>,
        capture_clock: Option<pulsebeam_proto::state::DataV1CaptureClock>,
        record_dd: bool,
    ) -> Self {
        Self::Data(DataTrack {
            meta,
            topic: None,
            fabric_source,
            record_dd,
            byte_record: false,
            capture_clock,
            lane,
            reverse: None,
        })
    }

    pub(crate) fn byte_record(
        meta: TrackMeta,
        lane: DataLane,
        fabric_source: Option<std::num::NonZeroU64>,
    ) -> Self {
        Self::Data(DataTrack {
            meta,
            topic: None,
            fabric_source,
            record_dd: false,
            byte_record: true,
            capture_clock: None,
            lane,
            reverse: None,
        })
    }

    pub(crate) fn fabric_data_source(&self) -> Option<std::num::NonZeroU64> {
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

    pub fn reverse(&self) -> Option<crate::route::NodeRouteAddress> {
        match self {
            Self::Audio(track) => track.reverse,
            Self::Video(track) => track.reverse,
            Self::Data(track) => track.reverse,
        }
    }

    pub fn set_reverse(&mut self, reverse: Option<crate::route::NodeRouteAddress>) {
        match self {
            Self::Audio(track) => track.reverse = reverse,
            Self::Video(track) => track.reverse = reverse,
            Self::Data(track) => track.reverse = reverse,
        }
    }

    pub fn publication_label(&self) -> Option<String> {
        match self {
            Self::Data(track) => track.topic.as_ref().map_or_else(
                || track.meta.track_id.map(|id| id.to_string()),
                |topic| Some(publication_label(track.lane, topic)),
            ),
            Self::Audio(_) | Self::Video(_) => None,
        }
    }

    pub fn requires_reverse_route(&self) -> bool {
        matches!(self, Self::Video(_))
    }

    pub fn layers(&self) -> &[TrackLayer] {
        match self {
            Self::Video(track) => &track.layers,
            Self::Audio(_) | Self::Data(_) => &[],
        }
    }

    pub fn as_video(&self) -> Option<&VideoTrack> {
        match self {
            Self::Video(track) => Some(track),
            Self::Audio(_) | Self::Data(_) => None,
        }
    }

    pub fn as_video_mut(&mut self) -> Option<&mut VideoTrack> {
        match self {
            Self::Video(track) => Some(track),
            Self::Audio(_) | Self::Data(_) => None,
        }
    }

    pub(crate) fn stats(&self) -> Option<VideoStats> {
        self.as_video().map(|track| track.stats.clone())
    }

    pub fn lowest_quality(&self) -> Option<&TrackLayer> {
        self.layers().iter().min_by_key(|l| l.quality)
    }

    /// Lowest layer that is currently healthy, falling back to the absolute
    /// lowest when no layer is healthy yet. Prefer this over `lowest_quality`
    /// when staging an initial layer so the slot can actually receive a keyframe
    /// (an inactive layer never produces packets and the slot would stall).
    pub fn lowest_healthy_quality(
        &self,
        is_healthy: impl Fn(&TrackLayer) -> bool,
    ) -> Option<&TrackLayer> {
        self.layers()
            .iter()
            .filter(|l| is_healthy(l))
            .min_by_key(|l| l.quality)
            .or_else(|| self.lowest_quality())
    }

    pub fn by_quality(&self, quality: LayerQuality) -> Option<&TrackLayer> {
        self.layers().iter().find(|l| l.quality == quality)
    }

    pub fn higher_quality(&self, current: LayerQuality) -> Option<&TrackLayer> {
        self.layers()
            .iter()
            .filter(|l| l.quality > current)
            .min_by_key(|l| l.quality)
    }

    pub fn lower_quality(&self, current: LayerQuality) -> Option<&TrackLayer> {
        self.layers()
            .iter()
            .filter(|l| l.quality < current)
            .max_by_key(|l| l.quality)
    }
}

/// A track's shape as it crosses a shard or the control plane: no measurement
/// handles, so the controller never holds media-path state. Consumers get the
/// measurements separately, keyed by [`StreamId`].
#[derive(Clone, Debug)]
pub struct TrackLayer {
    pub meta: TrackMeta,
    pub rid: Option<Rid>,
    pub encoding: SourceEncoding,
    pub quality: LayerQuality,
}

/// The per-encoding measurement handles for one track.
///
/// Travels the media path only — participant to its shard, then shard to shard
/// — never through the controller.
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

    pub fn is(&self, stream_id: &StreamId) -> bool {
        self.meta.id == stream_id.0 && self.encoding == stream_id.1
    }

    pub fn request_keyframe(&self) {
        // self.keyframe_requester.request();
    }
}

impl Display for TrackLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.meta.id, self.rid.as_deref().unwrap_or("_"))
    }
}

/// Construct a new audio track sender and its corresponding layer descriptor.
pub fn new_audio(mid: Mid, meta: TrackMeta) -> (UpstreamTrack, Track) {
    debug_assert_eq!(meta.id.kind(), TrackKind::Audio);
    let bitrate = 64_000;
    let stream_state = StreamStats::new(true, bitrate, 0);
    let stream_id = format!("{}:_", meta.id);
    let monitor = StreamMonitor::new(meta.id.kind(), stream_id, stream_state);

    let sender = UpstreamTrack {
        meta: meta.clone(),
        monitor: TrackMonitor::new(vec![UpstreamTrackLayer {
            mid,
            rid: None,
            encoding: SourceEncoding::Rid(None),
            quality: LayerQuality::Low,
            normalizer: StreamNormalizer::default(),
            monitor,
        }]),
        stats: UpstreamStats::Audio(NullStats::new()),
    };
    (sender, Track::audio(meta, None))
}

/// Construct a new video track sender and its per-layer descriptors.
///
/// # Arguments
///
/// * `mid` - The Media Identifier associated with this video stream.
/// * `meta` - Metadata describing the track. `meta.kind` **must** be `Video`.
/// * `layers` - A vector of configurations defining the simulcast layers.
///
/// # Layer Quality Mapping
///
/// `LayerQuality` is derived from each layer's rid string
/// (`pulsebeam_core::simulcast::LayerQuality::from_rid`), never from vector position —
/// `"f"` → High, `"h"` → Medium, `"q"` → Low, anything else defaults to Low.
///
/// ### Sorting Post-Processing
/// After initialization, both the internal `UpstreamTrack` and `Track` layers are
/// **sorted in descending order** by their `LayerQuality` enum fields (`High -> Medium -> Low`),
/// regardless of the order `layers` was supplied in.
pub fn new_video(mid: Mid, meta: TrackMeta, layers: Vec<SimulcastLayer>) -> (UpstreamTrack, Track) {
    debug_assert_eq!(meta.id.kind(), TrackKind::Video);
    let simulcast_rids: Vec<Option<Rid>> = if layers.is_empty() {
        vec![None]
    } else {
        layers.iter().map(|l| Some(l.rid)).collect()
    };

    new_video_encodings(
        mid,
        meta,
        simulcast_rids
            .into_iter()
            .map(|rid| (SourceEncoding::Rid(rid), rid))
            .collect(),
    )
}

pub(crate) fn new_video_ssrcs(
    mid: Mid,
    meta: TrackMeta,
    encodings: Vec<(Ssrc, Option<Rid>)>,
) -> (UpstreamTrack, Track) {
    new_video_encodings(
        mid,
        meta,
        encodings
            .into_iter()
            .map(|(ssrc, rid)| (SourceEncoding::Ssrc(ssrc), rid))
            .collect(),
    )
}

fn new_video_encodings(
    mid: Mid,
    meta: TrackMeta,
    encodings: Vec<(SourceEncoding, Option<Rid>)>,
) -> (UpstreamTrack, Track) {
    let mut senders = Vec::new();
    let mut layers = Vec::with_capacity(encodings.len());

    for (encoding, rid) in encodings {
        let quality = LayerQuality::from_rid(rid.as_deref());
        let bitrate = quality.seed_bitrate_bps();
        let fallback_height = quality.fallback_height();
        let stream_state = StreamStats::new(true, bitrate, fallback_height);
        let stream_id = format!("{}:{encoding}", meta.id);
        let monitor = StreamMonitor::new(meta.id.kind(), stream_id, stream_state);

        senders.push(UpstreamTrackLayer {
            mid,
            rid,
            encoding,
            quality,
            normalizer: StreamNormalizer::default(),
            monitor,
        });
        layers.push(TrackLayer {
            meta: meta.clone(),
            rid,
            encoding,
            quality,
        });
    }
    senders.sort_by_key(|e| std::cmp::Reverse(e.quality));
    layers.sort_by_key(|e| std::cmp::Reverse(e.quality));

    tracing::info!(publication_id = ?meta.id, layers = ?layers.len(), "discovered video layers mapping");
    let stats = VideoStats::new(&layers);
    let track = Track::Video(VideoTrack {
        meta: meta.clone(),
        guarantees_video_dd: false,
        av1_whole_source: false,
        format: None,
        layers,
        stats: stats.clone(),
        reverse: None,
    });

    (
        UpstreamTrack {
            meta,
            monitor: TrackMonitor::new(senders),
            stats: UpstreamStats::Video(stats),
        },
        track,
    )
}

#[cfg(test)]
pub mod test_utils {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    pub fn make_video_track(
        participant_id: ParticipantId,
        connection_id: crate::entity::ConnectionId,
        mid: Mid,
        layers: Vec<SimulcastLayer>,
    ) -> (UpstreamTrack, Track) {
        let publication_id = connection_id.fixture_publication(TrackKind::Video, &mid);
        let meta = TrackMeta {
            connection_id,
            track_id: None,
            room: crate::entity::ProjectRoomKey::fixture(
                crate::entity::RoomId::new("test-room").unwrap(),
            ),
            id: publication_id,
            origin: participant_id,
        };
        crate::track::new_video(mid, meta, layers)
    }

    pub fn make_audio_track(
        participant_id: ParticipantId,
        connection_id: crate::entity::ConnectionId,
        mid: Mid,
    ) -> (UpstreamTrack, Track) {
        let publication_id = connection_id.fixture_publication(TrackKind::Audio, &mid);
        let meta = TrackMeta {
            connection_id,
            track_id: None,
            room: crate::entity::ProjectRoomKey::fixture(
                crate::entity::RoomId::new("test-room").unwrap(),
            ),
            id: publication_id,
            origin: participant_id,
        };
        crate::track::new_audio(mid, meta)
    }
}

mod data_track {
    use std::fmt::Display;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub struct Topic(String);

    impl Topic {
        #[cfg(test)]
        pub fn for_test(topic: &str) -> Self {
            Self(topic.to_string())
        }
    }

    impl AsRef<str> for Topic {
        #[inline]
        fn as_ref(&self) -> &str {
            &self.0
        }
    }

    impl Display for Topic {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::ops::Deref for Topic {
        type Target = str;

        #[inline]
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl std::borrow::Borrow<str> for Topic {
        #[inline]
        fn borrow(&self) -> &str {
            &self.0
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum DataLane {
        Latest,
        Lossy,
        Ordered,
    }

    impl DataLane {
        pub fn as_str(self) -> &'static str {
            match self {
                DataLane::Latest => "latest",
                DataLane::Lossy => "lossy",
                DataLane::Ordered => "ordered",
            }
        }
    }

    /// The canonical label naming a data *publication*: a topic on a lane.
    ///
    /// Direction describes a channel, not its publication. Topic names cannot
    /// contain a separator, so (mode, topic) has an unambiguous routing label.
    pub fn publication_label(lane: DataLane, topic: &crate::track::Topic) -> String {
        format!("v2/{}/{}", lane.as_str(), topic)
    }
}

#[cfg(test)]
mod dd_tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;
    use pulsebeam_core::dd::{DependencyDescriptorWriter, MAX_DD_LEN, test_utils};

    fn layer() -> UpstreamTrackLayer {
        let state = StreamStats::new(true, 500_000, 360);
        UpstreamTrackLayer {
            mid: Mid::from("0"),
            rid: None,
            encoding: SourceEncoding::Rid(None),
            quality: LayerQuality::High,
            normalizer: StreamNormalizer::default(),
            monitor: StreamMonitor::new(TrackKind::Video, "test".to_string(), state),
        }
    }

    fn packet_carrying(bytes: &[u8]) -> RtpPacket {
        let mut pkt = RtpPacket::default();
        pkt.ext_vals
            .set_raw_descriptor(pulsebeam_core::dd::RawDependencyDescriptor(
                bytes.iter().copied().collect(),
            ));
        pkt
    }

    #[test]
    fn attaches_parsed_descriptor_to_ingress_packets() {
        let structure = test_utils::structure_l1t3();
        let mut writer = DependencyDescriptorWriter::new();
        let mut buf = [0u8; MAX_DD_LEN];
        let mut layer = layer();

        let len = writer
            .write(&test_utils::keyframe(&structure), &mut buf)
            .unwrap();
        let mut pkt = packet_carrying(&buf[..len]);
        assert!(layer.process(&mut pkt));
        assert!(pkt.ext_vals.dependency_descriptor().is_some());

        // A later delta frame carries only a template id, so it is decodable
        // only because the layer retained the structure.
        let sent = test_utils::delta(&structure, 2, 7);
        let len = writer.write(&sent, &mut buf).unwrap();
        let mut pkt = packet_carrying(&buf[..len]);
        assert!(layer.process(&mut pkt));

        let got = pkt.ext_vals.dependency_descriptor();
        assert_eq!(got, Some(&sent));
        assert_eq!(layer.normalizer.dd_errors(), 0);
    }

    #[test]
    fn learns_decode_target_count_from_a_scalable_keyframe() {
        let structure = test_utils::structure_l1t3(); // three decode targets
        let mut writer = DependencyDescriptorWriter::new();
        let mut buf = [0u8; MAX_DD_LEN];
        let mut layer = layer();
        assert_eq!(
            layer.monitor.stats().decode_target_count(),
            1,
            "no structure seen yet, so the encoding is one indivisible rung"
        );

        let len = writer
            .write(&test_utils::keyframe(&structure), &mut buf)
            .unwrap();
        let mut pkt = packet_carrying(&buf[..len]);
        layer.process(&mut pkt);

        assert_eq!(
            layer.monitor.stats().decode_target_count(),
            structure.decode_target_count,
            "the scalable keyframe's decode-target count is published for the allocator"
        );
    }

    #[test]
    fn derives_the_keyframe_flag_from_the_descriptor_under_an_opaque_payload() {
        // Opaque media has no codec hint. Resolved dependencies, not structure
        // attachment, determine whether the frame is independent.
        let structure = test_utils::structure_l1t3();
        let mut writer = DependencyDescriptorWriter::new();
        let mut buf = [0u8; MAX_DD_LEN];
        let mut layer = layer();
        let mut independent = test_utils::keyframe(&structure);
        independent.frame_dependencies.frame_diffs.clear();
        independent.fields.set_custom_fdiffs(true);

        let len = writer.write(&independent, &mut buf).unwrap();
        let mut kf = packet_carrying(&buf[..len]);
        assert!(
            !kf.is_keyframe,
            "opaque payload gives no keyframe signal on its own"
        );
        layer.process(&mut kf);
        assert!(kf.is_keyframe, "empty dependencies mark independent media");

        let mut dependent = test_utils::delta(&structure, 1, 1);
        dependent.attached_structure = Some(Box::new(structure));
        let len = writer.write(&dependent, &mut buf).unwrap();
        let mut delta = packet_carrying(&buf[..len]);
        delta.is_keyframe = true;
        layer.process(&mut delta);
        assert!(
            !delta.is_keyframe,
            "a dependent DD clears a false codec hint even with a structure refresh"
        );
    }

    #[test]
    fn drops_a_malformed_descriptor_before_learning_a_template() {
        let mut layer = layer();
        let mut pkt = packet_carrying(&[0xff; 12]);

        assert!(!layer.process(&mut pkt));
        assert!(pkt.ext_vals.dependency_descriptor().is_none());
        assert_eq!(layer.normalizer.dd_errors(), 1);
    }

    #[test]
    fn packets_without_a_descriptor_are_untouched() {
        let mut layer = layer();
        let mut pkt = RtpPacket::default();

        assert!(layer.process(&mut pkt));
        assert_eq!(layer.normalizer.dd_errors(), 0);
    }
}

#[cfg(test)]
mod vla_tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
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
        use crate::rtp::monitor::StreamStats;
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
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;
    use crate::media::SimulcastLayer;
    use crate::rtp::RtpPacket;
    use std::time::Duration;

    /// A three-encoding video track and a starting instant.
    fn track() -> (UpstreamTrack, Instant) {
        let now = Instant::now();
        let participant = crate::entity::fixture_participant_id();
        let (upstream, _) = test_utils::make_video_track(
            participant,
            crate::entity::ConnectionId::new(),
            Mid::from("v"),
            vec![
                SimulcastLayer::new("q"),
                SimulcastLayer::new("h"),
                SimulcastLayer::new("f"),
            ],
        );
        (upstream, now)
    }

    fn feed(upstream: &mut UpstreamTrack, rid: &str, at: Instant) {
        feed_source(upstream, SourceEncoding::Rid(Some(Rid::from(rid))), at);
    }

    fn feed_source(upstream: &mut UpstreamTrack, encoding: SourceEncoding, at: Instant) {
        let mut pkt = RtpPacket {
            arrival_ts: at,
            ..Default::default()
        };
        let rid = match encoding {
            SourceEncoding::Rid(rid) => rid,
            SourceEncoding::Ssrc(ssrc) => {
                pkt.ssrc = ssrc;
                None
            }
        };
        pkt.ext_vals.rid = rid;
        let _ = upstream.monitor.process(rid.as_ref(), pkt);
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
        let (mut upstream, _) = new_video_ssrcs(
            Mid::from("v"),
            upstream.meta,
            [1_u32, 2, 3].map(|ssrc| (ssrc.into(), None)).to_vec(),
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
