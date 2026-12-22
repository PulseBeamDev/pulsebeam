use std::num::{NonZeroU32, NonZeroU64};

use pulsebeam_clock::domain::{Projection, Provenance, Quality};
use pulsebeam_core::{
    fabric::{MAJOR, Profile, REGISTRY_REVISION, wan::MediaBinding},
    identity::NodeId,
};
use pulsebeam_proto::state::{DataTrack, Track, track};
use serde::{Deserialize, Serialize};

use crate::{
    cluster::mesh::Member,
    control::controller::ownership::observations::{EndpointFact, Snapshot},
    entity::{
        ConnectionId, EndpointKey, ProjectId, ProjectRoomKey, PublicationId, PublicationKey, RoomId,
    },
    fabric::Emission,
    fabric::PublisherAnchor,
    rtp::monitor::MeasuredTargetLadder,
};

use super::fabric::WanLiveRouteAck;

/// Keep one installed source per publication. A newer timing sample
/// cannot change the anchor of an already accepted grant.
pub(in crate::control) fn plan_sources(
    mut current: Vec<WanSource>,
    previous: &[WanSource],
    limit: usize,
) -> Box<[WanSource]> {
    current.sort_unstable_by_key(|source| source.scope());
    current.truncate(limit);
    let stable = |candidate: WanSource| {
        previous
            .iter()
            .find(|&source| {
                source.room == candidate.room
                    && source.origin == candidate.origin
                    && source.lineage == candidate.lineage
                    && source.publisher == candidate.publisher
            })
            .copied()
    };
    for source in &mut current {
        if let Some(previous) = stable(*source) {
            let timing = (previous.sequence_anchor == source.sequence_anchor)
                .then_some(source.timing)
                .flatten();
            *source = WanSource {
                timing,
                ladder: source.ladder,
                ..previous
            };
        }
    }
    current.into_boxed_slice()
}

/// Evidence for the exact sequence anchor, not a bound for other samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::control) struct WanTimingPoint {
    generation: u64,
    global_ns: i64,
    uncertainty_ns: Option<u32>,
    provenance: u8,
    quality: u8,
}

impl WanTimingPoint {
    fn from_projection(projection: Projection) -> Self {
        Self {
            generation: projection.binding.generation.0,
            global_ns: projection.global.as_nanos(),
            uncertainty_ns: None,
            provenance: match projection.provenance {
                Provenance::ArrivalEstimate => 0,
                Provenance::SenderReport => 1,
            },
            quality: match projection.quality {
                Quality::Acquiring => 0,
                Quality::Synchronized => 1,
                Quality::Degraded => 2,
                Quality::Holdover => 3,
                Quality::Recovering => 4,
            },
        }
    }

    fn valid(self) -> bool {
        self.provenance <= 1 && self.quality <= 4
    }
}

pub(in crate::control) const MAX_WAN_LEGS: u8 = 7;

/// Ordered emitting nodes for an exact WAN route. The final allowed leg
/// can terminate at its receiver but cannot be re-exported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::control) struct Lineage {
    nodes: [NodeId; MAX_WAN_LEGS as usize],
    len: usize,
}

impl Lineage {
    pub(in crate::control) fn root(node: NodeId) -> Self {
        Self {
            nodes: [node; MAX_WAN_LEGS as usize],
            len: 1,
        }
    }

    fn decode(nodes: &[NodeId]) -> Option<Self> {
        let (root, rest) = nodes.split_first()?;
        rest.iter()
            .try_fold(Self::root(*root), |path, node| path.extend(*node))
    }

    pub(in crate::control) fn nodes(&self) -> &[NodeId] {
        self.nodes.get(..self.len).unwrap_or_default()
    }

    pub(in crate::control) fn admits(
        &self,
        origin: Option<NodeId>,
        sender: NodeId,
        receiver: NodeId,
    ) -> bool {
        self.nodes().last() == Some(&sender)
            && self.can_send_to(receiver)
            && origin.is_none_or(|origin| self.nodes().first() == Some(&origin))
    }

    pub(in crate::control) fn extend(mut self, node: NodeId) -> Option<Self> {
        if !self.can_send_to(node) {
            return None;
        }
        *self.nodes.get_mut(self.len)? = node;
        self.len = self.len.saturating_add(1);
        Some(self)
    }

    pub(in crate::control) fn can_send_to(&self, destination: NodeId) -> bool {
        !self.nodes().contains(&destination)
    }
}

/// An unavailable measurement explicitly withdraws previously advertised costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::control) enum LadderSample {
    Unavailable,
    Measured(MeasuredTargetLadder),
}

/// One publisher-owned source, before the receiver allocates its SSRC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::control) struct WanSource {
    pub room: ProjectRoomKey,
    pub publisher: PublisherAnchor,
    pub sequence_anchor: u64,
    pub timing: Option<WanTimingPoint>,
    pub ladder: Option<LadderSample>,
    // Routing provenance, not the owner or signer of the publication.
    pub origin: Option<Member>,
    pub lineage: Option<Lineage>,
    pub offer_cut: Option<NonZeroU64>,
}

impl WanSource {
    pub(in crate::control) fn from_sample(
        room: ProjectRoomKey,
        publisher: PublisherAnchor,
        sequence_anchor: u64,
    ) -> Self {
        Self {
            room,
            publisher,
            sequence_anchor,
            timing: None,
            ladder: None,
            origin: None,
            lineage: None,
            offer_cut: None,
        }
    }

    pub(in crate::control) fn admits_provisioned_receive(
        self,
        sender: NodeId,
        receiver: NodeId,
    ) -> bool {
        self.offer_cut.is_some()
            && self.lineage.is_some_and(|path| {
                path.admits(self.origin.map(|origin| origin.node), sender, receiver)
            })
    }

    pub(in crate::control) fn with_projection(mut self, projection: Option<Projection>) -> Self {
        self.timing = projection
            .filter(|value| value.binding.domain.0 == self.publisher.incarnation.get())
            .map(WanTimingPoint::from_projection);
        self
    }

    pub(in crate::control) fn with_ladder(mut self, ladder: Option<MeasuredTargetLadder>) -> Self {
        self.ladder = match (self.publisher.emission.spatial_targets(), ladder) {
            (true, Some(value))
                if pulsebeam_core::fabric::canonical::Position::new(value.through).is_some()
                    && value.valid() =>
            {
                Some(LadderSample::Measured(value))
            }
            (true, None) => Some(LadderSample::Unavailable),
            _ => None,
        };
        self
    }

    pub(in crate::control) fn refresh_track_ladder(
        self,
        track: &crate::track::Track,
        expires: pulsebeam_runtime::time::Instant,
        now: pulsebeam_runtime::time::Instant,
    ) {
        let ladder = match self.ladder {
            Some(LadderSample::Measured(value)) => Some(value),
            Some(LadderSample::Unavailable) => None,
            None => return,
        };
        let _refreshed = track.refresh_wan_ladder(self.publisher, ladder, expires, now);
        #[cfg(feature = "sim")]
        if _refreshed && ladder.is_some() {
            crate::sim_metrics::record_routing_counter("wan_spatial_ladder_installed");
        }
    }

    pub(in crate::control) fn scope(self) -> super::Key {
        super::Key::new(self.room, self.publisher.publication)
    }

    pub(in crate::control) fn forms(self) -> u8 {
        if self.publisher.emission.wire_profile().1 == 0 {
            0
        } else {
            3
        }
    }

    pub(in crate::control) fn packet_timing(
        self,
    ) -> Option<pulsebeam_clock::deadline::PacketTiming> {
        // A client projection describes the inner RTP clock, not the
        // independent Fabric admission timestamps used by the WAN receiver.
        if self.publisher.emission.datagram_limit().is_some() {
            return None;
        }
        let point = self.timing?;
        let quality = match point.quality {
            0 => Quality::Acquiring,
            1 => Quality::Synchronized,
            2 => Quality::Degraded,
            3 => Quality::Holdover,
            4 => Quality::Recovering,
            _ => return None,
        };
        pulsebeam_clock::deadline::PacketTiming::new(
            self.sequence_anchor,
            self.publisher.emission.capture_rate()?,
            pulsebeam_clock::deadline::Timing {
                instant: pulsebeam_clock::time::GlobalInstant::from_nanos(point.global_ns),
                absolute_uncertainty_ns: point.uncertainty_ns.map(u64::from),
                quality,
            },
        )
        .ok()
    }

    pub(in crate::control) fn record_timing_quality(self) {
        let (quality, provenance, bounded) =
            self.timing
                .map_or(("unknown", "unknown", "false"), |point| {
                    let quality = match point.quality {
                        0 => "acquiring",
                        1 => "synchronized",
                        2 => "degraded",
                        3 => "holdover",
                        4 => "recovering",
                        _ => "unknown",
                    };
                    let provenance = match point.provenance {
                        0 => "arrival",
                        1 => "sender_report",
                        _ => "unknown",
                    };
                    let bounded = if point.uncertainty_ns.is_some() {
                        "true"
                    } else {
                        "false"
                    };
                    (quality, provenance, bounded)
                });
        metrics::counter!(
            "wan_source_timing_observations",
            "quality" => quality,
            "provenance" => provenance,
            "reported_bound" => bounded,
        )
        .increment(1);
    }

    pub(in crate::control) fn media_binding(
        &self,
        ssrc: NonZeroU32,
    ) -> Result<MediaBinding, pulsebeam_core::fabric::WireError> {
        let emission = self.publisher.emission;
        if !emission.supports_wan_rtp() {
            return Err(pulsebeam_core::fabric::WireError::PayloadType);
        }
        MediaBinding::new(
            emission.profile(),
            self.forms(),
            ssrc,
            emission.wire_profile().1,
        )
    }

    pub(in crate::control) fn ack(
        &self,
        media_binding: MediaBinding,
        rtx: NonZeroU32,
    ) -> WanLiveRouteAck {
        WanLiveRouteAck {
            room: self.room,
            publication: self.publisher.publication,
            incarnation: self.publisher.incarnation,
            sequence_anchor: self.sequence_anchor,
            offer_cut: self.offer_cut,
            media_binding,
            rtx,
        }
    }

    pub(in crate::control) fn same_source(self, other: Self) -> bool {
        self.room == other.room
            && self.publisher == other.publisher
            && self.sequence_anchor == other.sequence_anchor
    }

    pub(in crate::control) fn matches_ack(self, ack: WanLiveRouteAck) -> bool {
        self.room == ack.room
            && self.publisher.publication == ack.publication
            && self.publisher.incarnation == ack.incarnation
            && self.sequence_anchor == ack.sequence_anchor
            && self.offer_cut == ack.offer_cut
            && self.forms() == ack.media_binding.forms()
            && self.publisher.emission.profile() == ack.media_binding.profile()
            && self.publisher.emission.wire_profile().1 == ack.media_binding.emission()
    }

    pub(in crate::control) fn present_in(self, snapshot: &Snapshot) -> bool {
        snapshot
            .iter()
            .any(|(key, endpoint)| self.matches_fact(*key, endpoint))
    }

    pub(in crate::control) fn matches_data(self, facts: DataTrack) -> bool {
        self.publisher.emission.supports_wan_rtp()
            && Emission::opaque(facts) == Some(self.publisher.emission)
    }

    pub(in crate::control) fn matches_fact(
        self,
        key: EndpointKey,
        endpoint: &EndpointFact,
    ) -> bool {
        key.room == self.room
            && endpoint.claim.connection() == self.publisher.connection
            && endpoint
                .publications
                .iter()
                .any(|fact| match self.publisher.emission.profile() {
                    Profile::Opaque => {
                        self.publisher.emission.supports_wan_rtp()
                            && fact.data_publisher(self.publisher.connection)
                                == Some(self.publisher)
                    }
                    profile => {
                        self.publisher.emission.supports_wan_rtp()
                            && fact.wan_rtp_publication()
                                == Some((self.publisher.publication, profile))
                            && (!matches!(
                                &fact.descriptor.kind,
                                Some(pulsebeam_proto::state::track::Kind::Video(video))
                                    if video.guarantees_video_dd
                            ) || self.publisher.emission.carries_video_dd())
                    }
                })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::control) struct WireWanSource {
    project: ProjectId,
    room: RoomId,
    publication: PublicationId,
    connection: ConnectionId,
    incarnation: NonZeroU64,
    sequence_anchor: u64,
    profile: u8,
    extensions: u16,
    forms: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timing: Option<WanTimingPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ladder: Option<LadderSample>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Member>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lineage: Option<Box<[NodeId]>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offer_cut: Option<NonZeroU64>,
}

impl From<WanSource> for WireWanSource {
    fn from(source: WanSource) -> Self {
        let (profile, extensions) = source.publisher.emission.wire_profile();
        Self {
            project: source.room.project,
            room: source.room.room,
            publication: source.publisher.publication.publication_id(),
            connection: source.publisher.connection,
            incarnation: source.publisher.incarnation,
            sequence_anchor: source.sequence_anchor,
            profile,
            extensions,
            forms: source.forms(),
            timing: source.timing,
            ladder: source.ladder,
            origin: source.origin,
            lineage: source.lineage.map(|path| path.nodes().into()),
            offer_cut: source.offer_cut,
        }
    }
}

impl WireWanSource {
    pub(in crate::control) fn decode<'a>(
        self,
        descriptors: impl IntoIterator<Item = &'a Track>,
    ) -> Option<WanSource> {
        let emission = if self.profile == Profile::Opaque as u8 {
            let id = self.publication.as_str();
            let descriptor = descriptors
                .into_iter()
                .find(|track| track.publication_id == id)?;
            let Some(track::Kind::Data(data)) = descriptor.kind else {
                return None;
            };
            let emission = Emission::opaque(data)?;
            if !emission.supports_wan_rtp() || emission.wire_profile().1 != self.extensions {
                return None;
            }
            emission
        } else {
            let emission = Emission::from_wire_profile(
                self.profile,
                self.extensions,
                MAJOR,
                REGISTRY_REVISION,
            )?;
            if emission.profile() == Profile::Av1 && descriptors.into_iter().any(|track| {
                track.publication_id == self.publication.as_str() &&
                    matches!(&track.kind, Some(track::Kind::Video(video)) if video.guarantees_video_dd)
            }) {
                emission.with_required_av1_dd()?
            } else {
                emission
            }
        };
        let publication = match emission.profile() {
            Profile::Opaque => PublicationKey::Data(self.publication),
            Profile::Opus => PublicationKey::Audio(self.publication),
            profile if emission.supports_wan_rtp() && profile.is_video() => {
                PublicationKey::Video(self.publication)
            }
            _ => return None,
        };
        let source = WanSource {
            room: ProjectRoomKey {
                project: self.project,
                room: self.room,
            },
            publisher: PublisherAnchor {
                publication,
                connection: self.connection,
                incarnation: self.incarnation,
                emission,
            },
            sequence_anchor: self.sequence_anchor,
            origin: self.origin,
            lineage: match self.lineage {
                Some(nodes) => Some(Lineage::decode(&nodes)?),
                None => None,
            },
            offer_cut: self.offer_cut,
            ladder: None,
            timing: self.timing.filter(|point| point.valid()),
        };
        let source = match self.ladder {
            Some(LadderSample::Measured(value)) => source.with_ladder(Some(value)),
            Some(LadderSample::Unavailable) => source.with_ladder(None),
            None => source,
        };
        (source.ladder == self.ladder
            && pulsebeam_core::fabric::canonical::Position::new(self.sequence_anchor).is_some()
            && source.forms() == self.forms)
            .then_some(source)
    }
}
