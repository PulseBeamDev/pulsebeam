use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use pulsebeam_core::identity::{NodeId, PublicationId, TrackKind};
use pulsebeam_link::NetworkId;
use pulsebeam_proto::state::{self as wire, Track, track, validation};
use pulsebeam_runtime::time::Instant;

use super::ClaimRank;
use crate::{
    entity::{ConnectionId, EndpointKey, PublicationKey, TrackId},
    media::Rid,
    track::{LayerQuality, SourceEncoding, Track as MediaTrack, TrackLayer, TrackMeta},
};

#[derive(Clone, PartialEq)]
pub(crate) struct PublicationFact {
    pub(crate) descriptor: Track,
    pub(crate) fabric_data_source: Option<std::num::NonZeroU64>,
    pub(super) layers: Box<[(SourceEncoding, Option<Rid>, LayerQuality)]>,
}

impl PublicationFact {
    /// Routed WAN representations use a single encoding without a wire RID.
    /// The authenticated descriptor carries the codec, not an ingress SSRC.
    pub(in crate::control::controller) fn routed_track(
        endpoint: EndpointKey,
        publisher: crate::fabric::PublisherAnchor,
        descriptor: &Track,
    ) -> Option<MediaTrack> {
        let layers: Box<[_]> = match descriptor.kind.as_ref()? {
            track::Kind::Video(_) => {
                Box::new([(SourceEncoding::Rid(None), None, LayerQuality::High)])
            }
            _ => Box::default(),
        };
        let mut track = Self {
            descriptor: descriptor.clone(),
            fabric_data_source: (publisher.publication.kind() == TrackKind::Data)
                .then_some(publisher.incarnation),
            layers,
        }
        .media_track(endpoint, publisher.connection)?;
        if publisher.emission.profile() == pulsebeam_core::fabric::Profile::Vp9
            && publisher.emission.carries_video_dd()
        {
            track.as_video_mut()?.guarantees_video_dd = true;
        }
        Some(track)
    }

    pub(crate) fn from_track(track: &MediaTrack) -> Option<Self> {
        Some(Self {
            descriptor: crate::control::native::track_descriptor(track)?,
            fabric_data_source: track.fabric_data_source(),
            // Only stock video advertises physical encodings. Described
            // Data has one implicit encoding, independent of its local SSRC.
            layers: track
                .as_video()
                .into_iter()
                .flat_map(|video| &video.layers)
                .map(|layer| (layer.encoding, layer.rid, layer.quality))
                .collect(),
        })
    }

    pub(in crate::control) fn data_publisher(
        &self,
        connection: ConnectionId,
    ) -> Option<crate::fabric::PublisherAnchor> {
        let Some(track::Kind::Data(data)) = self.descriptor.kind else {
            return None;
        };
        Some(crate::fabric::PublisherAnchor {
            emission: crate::fabric::Emission::opaque(data)?,
            publication: PublicationKey::Data(self.descriptor.publication_id.parse().ok()?),
            connection,
            incarnation: self.fabric_data_source?,
        })
    }

    pub(in crate::control) fn opus_publication(&self) -> Option<PublicationKey> {
        let track::Kind::Audio(audio) = self.descriptor.kind.as_ref()? else {
            return None;
        };
        let format = audio.format.as_ref()?;
        if !format.mime_type.eq_ignore_ascii_case("audio/opus") || format.clock_rate != 48_000 {
            return None;
        }
        Some(PublicationKey::Audio(
            self.descriptor.publication_id.parse().ok()?,
        ))
    }

    pub(in crate::control) fn wan_rtp_publication(
        &self,
    ) -> Option<(PublicationKey, pulsebeam_core::fabric::Profile)> {
        use pulsebeam_core::fabric::Profile;

        if let Some(key) = self.opus_publication() {
            return Some((key, Profile::Opus));
        }
        let track::Kind::Video(video) = self.descriptor.kind.as_ref()? else {
            return None;
        };
        let format = video.format.as_ref()?;
        if self.layers.len() != 1 || format.clock_rate != 90_000 {
            return None;
        }
        let profile = if format.mime_type.eq_ignore_ascii_case("video/h264") {
            Profile::H264
        } else if format.mime_type.eq_ignore_ascii_case("video/av1") {
            Profile::Av1
        } else if self.layers.first().is_some_and(|layer| layer.1.is_none()) {
            match format.known_codec() {
                Some(wire::codec_format::Codec::Vp8(_)) => Profile::Vp8,
                Some(wire::codec_format::Codec::Vp9(wire::Vp9Parameters {
                    profile_id: None | Some(0),
                })) => Profile::Vp9,
                _ => return None,
            }
        } else {
            return None;
        };
        Some((
            PublicationKey::Video(self.descriptor.publication_id.parse().ok()?),
            profile,
        ))
    }

    pub(in crate::control::controller) fn member_emission(
        &self,
    ) -> Option<crate::fabric::Emission> {
        use pulsebeam_core::fabric::{ExtensionKind::*, Profile};
        if let Some(track::Kind::Data(data)) = self.descriptor.kind {
            return crate::fabric::Emission::opaque(data);
        }
        let (_, profile) = self.wan_rtp_publication()?;
        let extensions: &[_] = match profile {
            Profile::Opus => &[AudioLevel, AbsoluteCaptureTime],
            Profile::H264 | Profile::Av1 => &[
                DependencyDescriptor,
                AbsoluteCaptureTime,
                VideoOrientation,
                VideoLayersAllocation,
                VideoContentType,
                ColorSpace,
                PlayoutDelay,
            ],
            _ => return None,
        };
        let emission = crate::fabric::Emission::new(profile, extensions)?;
        if profile == Profile::Av1
            && matches!(self.descriptor.kind.as_ref(), Some(track::Kind::Video(v)) if v.guarantees_video_dd)
        {
            emission.with_required_av1_dd()
        } else {
            Some(emission)
        }
    }

    pub(crate) fn media_track(
        &self,
        endpoint: EndpointKey,
        connection: ConnectionId,
    ) -> Option<MediaTrack> {
        let descriptor = &self.descriptor;
        let kind = match descriptor.kind.as_ref()? {
            track::Kind::Audio(_) => TrackKind::Audio,
            track::Kind::Video(_) => TrackKind::Video,
            track::Kind::Data(_) => TrackKind::Data,
        };
        let meta = TrackMeta {
            room: endpoint.room,
            origin: endpoint.participant,
            connection_id: connection,
            id: PublicationKey::new(kind, descriptor.publication_id.parse().ok()?),
            track_id: Some(TrackId::new(&descriptor.track_id).ok()?),
        };
        Some(match descriptor.kind.as_ref()? {
            track::Kind::Audio(audio) => MediaTrack::Audio(crate::track::AudioTrack {
                meta,
                format: Some(audio.format.clone()?),
            }),
            track::Kind::Video(video) => {
                let layers = self
                    .layers
                    .iter()
                    .map(|&(encoding, rid, quality)| TrackLayer {
                        meta: meta.clone(),
                        rid,
                        encoding,
                        quality,
                    })
                    .collect();
                let MediaTrack::Video(mut track) = MediaTrack::video(meta, layers) else {
                    return None;
                };
                track.format = Some(video.format.clone()?);
                track.av1_whole_source = video.av1_whole_source;
                track.guarantees_video_dd = video.guarantees_video_dd;
                MediaTrack::Video(track)
            }
            track::Kind::Data(data) => MediaTrack::opaque(meta, *data, self.fabric_data_source),
        })
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct EndpointFact {
    pub(crate) claim: ClaimRank,
    pub(crate) publications: Box<[PublicationFact]>,
}

impl std::fmt::Debug for EndpointFact {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EndpointFact")
            .field("claim", &self.claim)
            .field("publication_count", &self.publications.len())
            .finish()
    }
}

pub(crate) type Snapshot = Box<[(EndpointKey, EndpointFact)]>;

pub(super) fn validate_publications<'a>(
    endpoints: impl IntoIterator<Item = (EndpointKey, &'a EndpointFact)>,
    limit: usize,
) -> Result<(), Error> {
    let mut publications = BTreeSet::new();
    for (endpoint, fact) in endpoints {
        let mut labels = BTreeSet::new();
        for fact in &fact.publications {
            let publication = &fact.descriptor;
            if publications.len() >= limit {
                return Err(Error::Capacity);
            }
            let id = publication
                .publication_id
                .parse::<PublicationId>()
                .map_err(|_| Error::Invalid)?;
            let kind = match publication.kind {
                Some(track::Kind::Audio(_)) => TrackKind::Audio,
                Some(track::Kind::Video(_)) => TrackKind::Video,
                Some(track::Kind::Data(_)) => TrackKind::Data,
                None => return Err(Error::Invalid),
            };
            if fact.layers.len() > 3
                || (fact.fabric_data_source.is_some() && kind != TrackKind::Data)
                || (kind == TrackKind::Video) == fact.layers.is_empty()
                || validation::validate_track(publication).is_err()
                || publication.room_id != endpoint.room.room.as_str()
                || publication.participant_id != endpoint.participant.as_str()
                || !labels.insert((kind, publication.track_id.as_str()))
                || !publications.insert(id)
            {
                return Err(Error::Invalid);
            }
        }
    }
    Ok(())
}

/// A locally allocated handle for one authenticated control session. A wire
/// message can never choose its own session or origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Session {
    node: NodeId,
    serial: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Capacity,
    Closed,
    Stale,
    #[cfg(test)]
    NeedsSnapshot,
    Invalid,
}

#[derive(Default)]
struct Origin {
    incarnation: Option<NonZeroU64>,
    session: Option<NonZeroU64>,
    network: Option<NetworkId>,
    revision: Option<NonZeroU64>,
    resync_at_least: Option<NonZeroU64>,
    fresh_until: Option<Instant>,
    endpoints: BTreeMap<EndpointKey, EndpointFact>,
}

/// Current remote claims, never a historical winner floor. This is downstream
/// of peer authentication and does not establish receipt issuer eligibility.
/// Incarnation/revision watermarks are kept within the origin budget even when
/// the origin has no current claims.
pub(crate) struct Observations {
    origins: BTreeMap<NodeId, Origin>,
    last_session: u64,
    max_origins: usize,
    max_claims_per_origin: usize,
    max_publications_per_origin: usize,
}

impl Observations {
    pub(crate) fn new(
        max_origins: usize,
        max_claims_per_origin: usize,
        max_publications_per_origin: usize,
    ) -> Self {
        Self {
            origins: BTreeMap::new(),
            last_session: 0,
            max_origins,
            max_claims_per_origin,
            max_publications_per_origin,
        }
    }

    /// Only the authenticated peer adapter may open a session for an origin.
    /// Reopening an incarnation requires a new complete snapshot, not deltas.
    pub(crate) fn open(
        &mut self,
        node: NodeId,
        incarnation: NonZeroU64,
        network: Option<NetworkId>,
    ) -> Result<Session, Error> {
        if let Some(network) = network
            && self
                .origins
                .iter()
                .any(|(&other, origin)| other != node && origin.network == Some(network))
        {
            return Err(Error::Invalid);
        }
        if !self.origins.contains_key(&node) && self.origins.len() >= self.max_origins {
            return Err(Error::Capacity);
        }
        let origin = self.origins.entry(node).or_default();
        if origin
            .incarnation
            .is_some_and(|current| incarnation < current)
        {
            return Err(Error::Stale);
        }
        let serial = self
            .last_session
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(Error::Capacity)?;
        self.last_session = serial.get();
        if origin.incarnation != Some(incarnation) {
            origin.incarnation = Some(incarnation);
            origin.revision = None;
            origin.resync_at_least = None;
        }
        origin.session = Some(serial);
        origin.network = network;
        origin.withdraw();
        Ok(Session { node, serial })
    }

    pub(crate) fn close(&mut self, session: Session) -> Result<(), Error> {
        let origin = self.origin(session)?;
        origin.session = None;
        origin.network = None;
        origin.withdraw();
        Ok(())
    }

    /// Replaces the complete view for this origin incarnation. Omission
    /// withdraws facts without forgetting the origin watermark.
    pub(crate) fn snapshot(
        &mut self,
        session: Session,
        revision: NonZeroU64,
        endpoints: Snapshot,
        now: Instant,
        fresh_until: Instant,
    ) -> Result<(), Error> {
        let limit = self.max_claims_per_origin;
        let publication_limit = self.max_publications_per_origin;
        let origin = self.origin(session)?;
        origin.check_revision(revision, now, fresh_until)?;
        if origin
            .resync_at_least
            .is_some_and(|minimum| revision < minimum)
        {
            return Err(Error::Stale);
        }
        let len = endpoints.len();
        if len > limit {
            origin.require_snapshot(revision);
            return Err(Error::Capacity);
        }
        if let Err(error) = validate_publications(
            endpoints.iter().map(|(endpoint, fact)| (*endpoint, fact)),
            publication_limit,
        ) {
            origin.require_snapshot(revision);
            return Err(error);
        }
        let snapshot: BTreeMap<_, _> = endpoints.into_vec().into_iter().collect();
        if snapshot.len() != len {
            origin.require_snapshot(revision);
            return Err(Error::Invalid);
        }
        origin.resync_at_least = None;
        origin.endpoints = snapshot;
        origin.revision = Some(revision);
        origin.fresh_until = Some(fresh_until);
        Ok(())
    }

    /// The base watermark makes a missing withdrawal equivalent to loss of
    /// synchronization. No later delta restores authority until a full view.
    #[cfg(test)]
    pub(crate) fn delta(
        &mut self,
        session: Session,
        base: NonZeroU64,
        revision: NonZeroU64,
        (endpoint, fact): (EndpointKey, Option<EndpointFact>),
        now: Instant,
        fresh_until: Instant,
    ) -> Result<(), Error> {
        let limit = self.max_claims_per_origin;
        let publication_limit = self.max_publications_per_origin;
        let origin = self.origin(session)?;
        origin.check_revision(revision, now, fresh_until)?;
        if !origin.is_fresh(now) || origin.revision != Some(base) {
            origin.require_snapshot(revision);
            return Err(Error::NeedsSnapshot);
        }
        if let Some(fact) = fact {
            if origin.endpoints.len() >= limit && !origin.endpoints.contains_key(&endpoint) {
                origin.require_snapshot(revision);
                return Err(Error::Capacity);
            }
            if let Err(error) = validate_publications(
                origin
                    .endpoints
                    .iter()
                    .filter(|(key, _)| **key != endpoint)
                    .map(|(key, value)| (*key, value))
                    .chain(std::iter::once((endpoint, &fact))),
                publication_limit,
            ) {
                origin.require_snapshot(revision);
                return Err(error);
            }
            origin.endpoints.insert(endpoint, fact);
        } else {
            origin.endpoints.remove(&endpoint);
        }
        origin.revision = Some(revision);
        origin.fresh_until = Some(fresh_until);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn reject_oversized(
        &mut self,
        session: Session,
        revision: NonZeroU64,
        now: Instant,
        fresh_until: Instant,
    ) -> Result<(), Error> {
        let origin = self.origin(session)?;
        origin.check_revision(revision, now, fresh_until)?;
        origin.require_snapshot(revision);
        Err(Error::Capacity)
    }

    pub(crate) fn has_fresh_view(
        &self,
        node: NodeId,
        incarnation: NonZeroU64,
        revision: NonZeroU64,
        now: Instant,
    ) -> bool {
        self.origins.get(&node).is_some_and(|origin| {
            origin.incarnation == Some(incarnation)
                && origin.revision == Some(revision)
                && origin.is_fresh(now)
        })
    }

    pub(crate) fn highest(
        &self,
        endpoint: EndpointKey,
        now: Instant,
        eligible: impl Fn(ClaimRank) -> bool,
    ) -> Option<ClaimRank> {
        self.origins
            .values()
            .filter(|origin| origin.is_fresh(now))
            .filter_map(|origin| origin.endpoints.get(&endpoint).map(|fact| fact.claim))
            .filter(|rank| eligible(*rank))
            .max()
    }

    pub(crate) fn endpoints_for_node(
        &self,
        node: NodeId,
    ) -> impl Iterator<Item = EndpointKey> + '_ {
        self.origins
            .get(&node)
            .into_iter()
            .flat_map(|origin| origin.endpoints.keys().copied())
    }

    pub(crate) fn endpoints_for_session(
        &self,
        session: Session,
    ) -> impl Iterator<Item = EndpointKey> + '_ {
        self.session_endpoints_from(session, std::ops::Bound::Unbounded)
    }

    pub(in crate::control::controller) fn session_endpoints_from(
        &self,
        session: Session,
        start: std::ops::Bound<EndpointKey>,
    ) -> impl Iterator<Item = EndpointKey> + '_ {
        self.origins
            .get(&session.node)
            .filter(move |origin| origin.session == Some(session.serial))
            .into_iter()
            .flat_map(move |origin| {
                origin
                    .endpoints
                    .range((start, std::ops::Bound::Unbounded))
                    .map(|(&key, _)| key)
            })
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.origins
            .values()
            .filter_map(|origin| origin.fresh_until)
            .min()
    }

    pub(crate) fn expire(&mut self, now: Instant) -> BTreeSet<EndpointKey> {
        let mut endpoints = BTreeSet::new();
        for origin in self.origins.values_mut() {
            if origin.fresh_until.is_some_and(|deadline| deadline <= now) {
                endpoints.extend(origin.endpoints.keys().copied());
                origin.withdraw();
            }
        }
        endpoints
    }

    /// Retire routes without changing the authenticated control view or its
    /// deadline. The control adapter closes its session separately.
    pub(crate) fn detach_media(&mut self, network: NetworkId) -> Vec<EndpointKey> {
        let mut endpoints = BTreeSet::new();
        for origin in self
            .origins
            .values_mut()
            .filter(|origin| origin.network == Some(network))
        {
            endpoints.extend(origin.endpoints.keys().copied());
            origin.network = None;
        }
        endpoints.into_iter().collect()
    }

    pub(crate) fn ingress(
        &self,
        endpoint: EndpointKey,
        now: Instant,
        eligible: impl Fn(ClaimRank) -> bool,
        replica_peer: impl Fn(NetworkId) -> bool,
    ) -> Option<(NetworkId, &EndpointFact)> {
        let (_, origin, fact) = self.winner(endpoint, now, eligible, replica_peer)?;
        Some((origin.network?, fact))
    }

    pub(in crate::control::controller) fn member_owner(
        &self,
        endpoint: EndpointKey,
        now: Instant,
        eligible: impl Fn(ClaimRank) -> bool,
    ) -> Option<(NodeId, &EndpointFact)> {
        let (member, _, fact) = self.winner(endpoint, now, eligible, |_| false)?;
        Some((member, fact))
    }

    fn winner(
        &self,
        endpoint: EndpointKey,
        now: Instant,
        eligible: impl Fn(ClaimRank) -> bool,
        replica_peer: impl Fn(NetworkId) -> bool,
    ) -> Option<(NodeId, &Origin, &EndpointFact)> {
        let mut winner: Option<(NodeId, &Origin, &EndpointFact)> = None;
        let mut tied = false;
        for (&node, origin) in self
            .origins
            .iter()
            .filter(|(_, origin)| origin.is_fresh(now))
        {
            let Some(fact) = origin.endpoints.get(&endpoint) else {
                continue;
            };
            if !eligible(fact.claim) {
                continue;
            }
            match winner {
                Some((_, _, current)) if current.claim > fact.claim => continue,
                Some((_, current_peer, current)) if current.claim == fact.claim => {
                    tied |= current != fact
                        || !current_peer.network.is_some_and(&replica_peer)
                        || !origin.network.is_some_and(&replica_peer);
                }
                _ => {
                    winner = Some((node, origin, fact));
                    tied = false;
                }
            }
        }
        if tied { None } else { winner }
    }

    pub(crate) fn network_fact(
        &self,
        peer: NetworkId,
        endpoint: EndpointKey,
        now: Instant,
    ) -> Option<&EndpointFact> {
        self.origins
            .values()
            .find(|origin| origin.network == Some(peer) && origin.is_fresh(now))?
            .endpoints
            .get(&endpoint)
    }

    pub(crate) fn session_facts(
        &self,
        session: Session,
        now: Instant,
    ) -> impl Iterator<Item = (&EndpointKey, &EndpointFact)> {
        self.origins
            .get(&session.node)
            .filter(move |origin| origin.session == Some(session.serial) && origin.is_fresh(now))
            .into_iter()
            .flat_map(|origin| origin.endpoints.iter())
    }

    pub(crate) fn endpoint(
        &self,
        session: Session,
        endpoint: EndpointKey,
        now: Instant,
    ) -> Option<&EndpointFact> {
        self.origins
            .get(&session.node)
            .filter(|origin| origin.session == Some(session.serial) && origin.is_fresh(now))?
            .endpoints
            .get(&endpoint)
    }

    pub(crate) fn active_session(&self, node: NodeId, generation: NonZeroU64) -> Option<Session> {
        let origin = self.origins.get(&node)?;
        (origin.incarnation == Some(generation)).then_some(())?;
        Some(Session {
            node,
            serial: origin.session?,
        })
    }

    pub(crate) fn media_route(&self, session: Session) -> Option<NetworkId> {
        self.origins
            .get(&session.node)
            .filter(|origin| origin.session == Some(session.serial))?
            .network
    }

    pub(crate) fn session_origin(&self, session: Session) -> Result<(NodeId, NonZeroU64), Error> {
        let origin = self
            .origins
            .get(&session.node)
            .filter(|origin| origin.session == Some(session.serial))
            .ok_or(Error::Stale)?;
        Ok((session.node, origin.incarnation.ok_or(Error::Stale)?))
    }

    fn origin(&mut self, session: Session) -> Result<&mut Origin, Error> {
        self.origins
            .get_mut(&session.node)
            .filter(|origin| origin.session == Some(session.serial))
            .ok_or(Error::Stale)
    }
}

impl Origin {
    fn check_revision(
        &self,
        revision: NonZeroU64,
        now: Instant,
        fresh_until: Instant,
    ) -> Result<(), Error> {
        if self.revision.is_some_and(|current| revision <= current) || now >= fresh_until {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn is_fresh(&self, now: Instant) -> bool {
        self.fresh_until.is_some_and(|deadline| now < deadline)
    }

    fn require_snapshot(&mut self, revision: NonZeroU64) {
        self.resync_at_least = self.resync_at_least.max(Some(revision));
        self.withdraw();
    }

    fn withdraw(&mut self) {
        self.fresh_until = None;
        self.endpoints.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::entity::{ConnectionId, ParticipantId, ProjectRoomKey, RoomId};

    fn revision(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn endpoint(name: &str) -> EndpointKey {
        EndpointKey {
            room: ProjectRoomKey::fixture(RoomId::new("stage").unwrap()),
            participant: ParticipantId::new(name).unwrap(),
        }
    }

    fn rank(value: u8) -> ClaimRank {
        ClaimRank::root(ConnectionId::from_bytes([
            0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, value,
        ]))
    }

    fn fact(claim: ClaimRank, publications: impl Into<Box<[PublicationFact]>>) -> EndpointFact {
        EndpointFact {
            claim,
            publications: publications.into(),
        }
    }

    fn claims(claims: &[(EndpointKey, ClaimRank)]) -> Snapshot {
        claims
            .iter()
            .map(|(endpoint, claim)| (*endpoint, fact(*claim, [])))
            .collect()
    }

    #[test]
    fn publications_are_scoped_to_the_current_peer_snapshot_and_withdraw_atomically() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut view = Observations::new(1, 2, 1);
        let node = NodeId::new();
        let session = view.open(node, revision(1), None).unwrap();
        let alice = endpoint("alice");
        let publication = Track {
            publication_id: PublicationId::mint().to_string(),
            room_id: alice.room.room.to_string(),
            participant_id: alice.participant.to_string(),
            track_id: "events".into(),
            kind: Some(track::Kind::Data(pulsebeam_proto::state::DataTrack::topic(
                pulsebeam_proto::state::DataDelivery::Lossy,
            ))),
        };
        let publication_fact = |descriptor| PublicationFact {
            descriptor,
            fabric_data_source: None,
            layers: Box::new([]),
        };
        let snapshot = |endpoint, descriptor| {
            Box::new([(endpoint, fact(rank(1), [publication_fact(descriptor)]))])
        };
        view.snapshot(
            session,
            revision(1),
            snapshot(alice, publication.clone()),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(
            view.endpoint(session, alice, now).unwrap().publications[0].descriptor,
            publication
        );
        assert!(view.endpoint(session, alice, deadline).is_none());
        view.delta(
            session,
            revision(1),
            revision(2),
            (alice, Some(fact(rank(1), []))),
            now,
            deadline,
        )
        .unwrap();
        assert!(
            view.endpoint(session, alice, now)
                .unwrap()
                .publications
                .is_empty()
        );
        assert_eq!(
            view.highest(alice, now, |_| true),
            Some(rank(1)),
            "unpublish does not withdraw ownership"
        );

        let replacement = Track {
            publication_id: PublicationId::mint().to_string(),
            ..publication.clone()
        };
        view.snapshot(
            session,
            revision(3),
            snapshot(alice, replacement.clone()),
            now,
            deadline,
        )
        .unwrap();
        let renewed = view.open(node, revision(2), None).unwrap();
        assert!(view.endpoint(session, alice, now).is_none());
        assert!(view.endpoint(renewed, alice, now).is_none());
        assert_eq!(
            view.snapshot(
                renewed,
                revision(1),
                snapshot(endpoint("bob"), replacement.clone()),
                now,
                deadline
            ),
            Err(Error::Invalid),
        );
        assert_eq!(view.highest(alice, now, |_| true), None);
        assert_eq!(
            view.snapshot(
                renewed,
                revision(1),
                Box::new([(
                    alice,
                    fact(
                        rank(1),
                        [
                            publication_fact(publication),
                            publication_fact(replacement.clone())
                        ]
                    )
                )]),
                now,
                deadline
            ),
            Err(Error::Capacity),
        );
        view.snapshot(
            renewed,
            revision(1),
            snapshot(alice, replacement.clone()),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(
            view.reject_oversized(renewed, revision(3), now, deadline),
            Err(Error::Capacity)
        );
        assert!(view.endpoint(renewed, alice, now).is_none());
        assert_eq!(
            view.snapshot(
                renewed,
                revision(2),
                snapshot(alice, replacement.clone()),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
        view.snapshot(
            renewed,
            revision(3),
            snapshot(alice, replacement),
            now,
            deadline,
        )
        .unwrap();
        view.close(renewed).unwrap();
        assert!(view.endpoint(renewed, alice, now).is_none());
    }

    #[test]
    fn current_claims_survive_a_departed_winner_without_a_historical_rank_floor() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut view = Observations::new(2, 1, 2);
        let survivor = view.open(NodeId::new(), revision(1), None).unwrap();
        let other = NodeId::new();
        let stale = view.open(other, revision(1), None).unwrap();
        let endpoint = endpoint("alice");
        view.snapshot(
            survivor,
            revision(1),
            claims(&[(endpoint, rank(1))]),
            now,
            deadline,
        )
        .unwrap();
        view.snapshot(
            stale,
            revision(1),
            claims(&[(endpoint, rank(2))]),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(view.highest(endpoint, now, |_| true), Some(rank(2)));
        view.close(stale).unwrap();
        assert_eq!(
            view.highest(endpoint, now, |claim| claim.lineage() != rank(1).lineage()),
            None
        );
        assert_eq!(view.highest(endpoint, now, |_| true), Some(rank(1)));
        let returning = view.open(other, revision(2), None).unwrap();
        assert_eq!(view.open(other, revision(1), None), Err(Error::Stale));
        assert_eq!(
            view.snapshot(
                stale,
                revision(5),
                claims(&[(endpoint, rank(2))]),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
        view.snapshot(returning, revision(1), claims(&[]), now, deadline)
            .unwrap();
        assert_eq!(view.highest(endpoint, now, |_| true), Some(rank(1)));
        assert_eq!(view.highest(endpoint, deadline, |_| true), None);
    }

    #[test]
    fn media_loss_does_not_transfer_authority_and_closed_control_cannot_replay() {
        use pulsebeam_link::LinkControl;
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut link = LinkControl::new().unwrap();
        let network = link.reserve_network_id().unwrap();
        let mut view = Observations::new(2, 1, 2);
        let remote = NodeId::new();
        let alice = endpoint("alice");
        let session = view.open(remote, revision(1), Some(network)).unwrap();
        let install = |view: &mut Observations, session, sequence| {
            view.snapshot(
                session,
                revision(sequence),
                claims(&[(alice, rank(1))]),
                now,
                deadline,
            )
        };
        install(&mut view, session, 2).unwrap();
        let other_network = link.reserve_network_id().unwrap();
        let other_session = view
            .open(NodeId::new(), revision(1), Some(other_network))
            .unwrap();
        let weaker = rank(0);
        view.snapshot(
            other_session,
            revision(1),
            claims(&[(alice, weaker)]),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(view.highest(alice, now, |_| true), Some(rank(1)));
        assert_eq!(
            view.ingress(alice, now, |_| true, |_| false)
                .map(|(id, _)| id),
            Some(network)
        );
        link.close_network(network);
        assert_eq!(view.detach_media(network), vec![alice]);
        assert_eq!(view.highest(alice, now, |_| true), Some(rank(1)));
        assert!(view.ingress(alice, now, |_| true, |_| false).is_none());
        assert_eq!(view.session_origin(session), Ok((remote, revision(1))));
        view.close(session).unwrap();
        assert_eq!(view.highest(alice, now, |_| true), Some(weaker));
        assert_eq!(install(&mut view, session, 3), Err(Error::Stale));
        let next_network = link.reserve_network_id().unwrap();
        assert_ne!(network, next_network);
        let next_session = view.open(remote, revision(1), Some(next_network)).unwrap();
        assert_eq!(install(&mut view, next_session, 2), Err(Error::Stale));
        install(&mut view, next_session, 3).unwrap();
        assert_eq!(
            view.ingress(alice, now, |_| true, |_| false)
                .map(|(id, _)| id),
            Some(next_network)
        );
    }

    #[test]
    fn exact_wan_replicas_converge_in_either_order_and_conflicts_fail_closed() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let alice = endpoint("alice");
        let mut link = pulsebeam_link::LinkControl::new().unwrap();
        let mut peers = [NodeId::new(), NodeId::new()];
        peers.sort_unstable();
        let networks = [
            link.reserve_network_id().unwrap(),
            link.reserve_network_id().unwrap(),
        ];
        for order in [[0, 1], [1, 0]] {
            let mut view = Observations::new(2, 1, 1);
            let sessions = std::array::from_fn::<_, 2, _>(|index| {
                view.open(peers[index], revision(1), Some(networks[index]))
                    .unwrap()
            });
            let selected = |view: &Observations| {
                view.ingress(alice, now, |_| true, |_| true)
                    .map(|(peer, _)| peer)
            };
            for (step, index) in order.into_iter().enumerate() {
                view.snapshot(
                    sessions[index],
                    revision(1),
                    claims(&[(alice, rank(1))]),
                    now,
                    deadline,
                )
                .unwrap();
                assert_eq!(
                    selected(&view),
                    Some(networks[if step == 0 { index } else { 0 }])
                );
                assert_eq!(
                    view.member_owner(alice, now, |_| true).map(|(id, _)| id),
                    (step == 0).then_some(peers[index])
                );
            }
            assert!(view.ingress(alice, now, |_| true, |_| false).is_none());
            let different = PublicationFact {
                descriptor: Track {
                    publication_id: PublicationId::mint().to_string(),
                    room_id: alice.room.room.to_string(),
                    participant_id: alice.participant.to_string(),
                    track_id: "conflict".into(),
                    kind: Some(track::Kind::Data(pulsebeam_proto::state::DataTrack::topic(
                        pulsebeam_proto::state::DataDelivery::Latest,
                    ))),
                },
                fabric_data_source: None,
                layers: Box::new([]),
            };
            view.snapshot(
                sessions[0],
                revision(2),
                Box::new([(alice, fact(rank(1), [different]))]),
                now,
                deadline,
            )
            .unwrap();
            assert_eq!(selected(&view), None);
            view.close(sessions[0]).unwrap();
            assert_eq!(selected(&view), Some(networks[1]));
        }
    }

    #[test]
    fn gaps_and_reconnect_require_a_current_complete_snapshot_without_evicting_watermarks() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut view = Observations::new(1, 1, 2);
        let node = NodeId::new();
        let session = view.open(node, revision(1), None).unwrap();
        let alice = endpoint("alice");
        let bob = endpoint("bob");
        view.snapshot(
            session,
            revision(1),
            claims(&[(alice, rank(1))]),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(
            view.delta(
                session,
                revision(2),
                revision(3),
                (bob, Some(fact(rank(2), []))),
                now,
                deadline
            ),
            Err(Error::NeedsSnapshot)
        );
        assert_eq!(view.highest(alice, now, |_| true), None);
        assert_eq!(
            view.snapshot(
                session,
                revision(2),
                claims(&[(alice, rank(1))]),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
        view.snapshot(
            session,
            revision(3),
            claims(&[(bob, rank(2))]),
            now,
            deadline,
        )
        .unwrap();
        let resumed = view.open(node, revision(1), None).unwrap();
        assert_eq!(view.close(session), Err(Error::Stale));
        assert_eq!(
            view.open(NodeId::new(), revision(1), None),
            Err(Error::Capacity)
        );
        assert_eq!(
            view.delta(
                resumed,
                revision(3),
                revision(4),
                (bob, None),
                now,
                deadline
            ),
            Err(Error::NeedsSnapshot)
        );
        assert_eq!(
            view.snapshot(
                resumed,
                revision(4),
                claims(&[(alice, rank(1)), (bob, rank(2))]),
                now,
                deadline
            ),
            Err(Error::Capacity)
        );
        view.snapshot(
            resumed,
            revision(4),
            claims(&[(bob, rank(2))]),
            now,
            deadline,
        )
        .unwrap();
        view.delta(
            resumed,
            revision(4),
            revision(5),
            (bob, None),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(view.highest(bob, now, |_| true), None);
        assert_eq!(
            view.snapshot(
                resumed,
                revision(4),
                claims(&[(bob, rank(2))]),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
    }
}
