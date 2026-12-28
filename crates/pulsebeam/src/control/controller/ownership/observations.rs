use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use pulsebeam_core::identity::{NodeId, PublicationId, TrackKind};
use pulsebeam_proto::state::{self as wire, Track, track, validation};
use pulsebeam_runtime::time::Instant;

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
            return pulsebeam_endpoint::client::datagram::emission(data);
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
    pub(crate) claim: ConnectionId,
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
    #[cfg(test)]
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
    revision: Option<NonZeroU64>,
    resync_at_least: Option<NonZeroU64>,
    fresh_until: Option<Instant>,
    endpoints: BTreeMap<EndpointKey, BTreeMap<ConnectionId, EndpointFact>>,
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
    pub(crate) fn open(&mut self, node: NodeId, incarnation: NonZeroU64) -> Result<Session, Error> {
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
        origin.withdraw();
        Ok(Session { node, serial })
    }

    pub(crate) fn close(&mut self, session: Session) -> Result<(), Error> {
        let origin = self.origin(session)?;
        origin.session = None;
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
        let mut snapshot = BTreeMap::new();
        for (endpoint, fact) in endpoints {
            let owners = snapshot.entry(endpoint).or_insert_with(BTreeMap::new);
            if owners.insert(fact.claim, fact).is_some() {
                origin.require_snapshot(revision);
                return Err(Error::Invalid);
            }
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
            let count = origin
                .endpoints
                .iter()
                .filter(|(key, _)| **key != endpoint)
                .map(|(_, owners)| owners.len())
                .sum::<usize>();
            if count >= limit {
                origin.require_snapshot(revision);
                return Err(Error::Capacity);
            }
            if let Err(error) = validate_publications(
                origin
                    .endpoints
                    .iter()
                    .filter(|(key, _)| **key != endpoint)
                    .flat_map(|(key, owners)| owners.values().map(|fact| (*key, fact)))
                    .chain(std::iter::once((endpoint, &fact))),
                publication_limit,
            ) {
                origin.require_snapshot(revision);
                return Err(error);
            }
            origin
                .endpoints
                .insert(endpoint, BTreeMap::from([(fact.claim, fact)]));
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

    pub(crate) fn occupied(&self, endpoint: EndpointKey, now: Instant) -> bool {
        self.origins
            .values()
            .any(|origin| origin.is_fresh(now) && origin.endpoints.contains_key(&endpoint))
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

    fn owners(
        &self,
        endpoint: EndpointKey,
        now: Instant,
    ) -> impl Iterator<Item = (NodeId, &BTreeMap<ConnectionId, EndpointFact>)> {
        self.origins
            .iter()
            .filter(move |(_, origin)| origin.is_fresh(now))
            .filter_map(move |(&node, origin)| Some((node, origin.endpoints.get(&endpoint)?)))
    }

    // A duplicate physical identity on different origins has no safe route.
    // Other connections at the same logical address remain independent.
    pub(crate) fn members(
        &self,
        endpoint: EndpointKey,
        now: Instant,
    ) -> impl Iterator<Item = (NodeId, &EndpointFact)> {
        self.owners(endpoint, now).flat_map(move |(node, owners)| {
            owners.iter().filter_map(move |(connection, fact)| {
                (!self
                    .owners(endpoint, now)
                    .any(|(peer, others)| node != peer && others.contains_key(connection)))
                .then_some((node, fact))
            })
        })
    }

    pub(crate) fn endpoint(
        &self,
        session: Session,
        endpoint: EndpointKey,
        connection: ConnectionId,
        now: Instant,
    ) -> Option<&EndpointFact> {
        self.session_origin(session).ok()?;
        let mut facts = self
            .owners(endpoint, now)
            .filter_map(|(node, owners)| Some((node, owners.get(&connection)?)));
        let (node, fact) = facts.next()?;
        (node == session.node && facts.next().is_none()).then_some(fact)
    }

    pub(crate) fn active_session(&self, node: NodeId, generation: NonZeroU64) -> Option<Session> {
        let origin = self.origins.get(&node)?;
        (origin.incarnation == Some(generation)).then_some(())?;
        Some(Session {
            node,
            serial: origin.session?,
        })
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

    fn connection_id(value: u8) -> ConnectionId {
        ConnectionId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, value])
    }

    fn fact(claim: ConnectionId, publications: impl Into<Box<[PublicationFact]>>) -> EndpointFact {
        EndpointFact {
            claim,
            publications: publications.into(),
        }
    }

    fn claims(claims: &[(EndpointKey, ConnectionId)]) -> Snapshot {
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
        let session = view.open(node, revision(1)).unwrap();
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
            Box::new([(
                endpoint,
                fact(connection_id(1), [publication_fact(descriptor)]),
            )])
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
            view.endpoint(session, alice, connection_id(1), now)
                .unwrap()
                .publications[0]
                .descriptor,
            publication
        );
        assert!(
            view.endpoint(session, alice, connection_id(1), deadline)
                .is_none()
        );
        view.delta(
            session,
            revision(1),
            revision(2),
            (alice, Some(fact(connection_id(1), []))),
            now,
            deadline,
        )
        .unwrap();
        assert!(
            view.endpoint(session, alice, connection_id(1), now)
                .unwrap()
                .publications
                .is_empty()
        );
        assert_eq!(
            view.members(alice, now).count(),
            1,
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
        let renewed = view.open(node, revision(2)).unwrap();
        assert!(
            view.endpoint(session, alice, connection_id(1), now)
                .is_none()
        );
        assert!(
            view.endpoint(renewed, alice, connection_id(1), now)
                .is_none()
        );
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
        assert!(!view.occupied(alice, now));
        assert_eq!(
            view.snapshot(
                renewed,
                revision(1),
                Box::new([(
                    alice,
                    fact(
                        connection_id(1),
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
        assert!(
            view.endpoint(renewed, alice, connection_id(1), now)
                .is_none()
        );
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
        assert!(
            view.endpoint(renewed, alice, connection_id(1), now)
                .is_none()
        );
    }

    #[test]
    fn distinct_connections_survive_each_others_departure() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut view = Observations::new(2, 1, 2);
        let survivor = view.open(NodeId::new(), revision(1)).unwrap();
        let other = NodeId::new();
        let stale = view.open(other, revision(1)).unwrap();
        let endpoint = endpoint("alice");
        view.snapshot(
            survivor,
            revision(1),
            claims(&[(endpoint, connection_id(1))]),
            now,
            deadline,
        )
        .unwrap();
        view.snapshot(
            stale,
            revision(1),
            claims(&[(endpoint, connection_id(2))]),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(view.members(endpoint, now).count(), 2);
        view.close(stale).unwrap();
        assert!(
            view.endpoint(survivor, endpoint, connection_id(1), now)
                .is_some()
        );
        let returning = view.open(other, revision(2)).unwrap();
        assert_eq!(view.open(other, revision(1)), Err(Error::Stale));
        assert_eq!(
            view.snapshot(
                stale,
                revision(5),
                claims(&[(endpoint, connection_id(2))]),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
        view.snapshot(returning, revision(1), claims(&[]), now, deadline)
            .unwrap();
        assert!(
            view.endpoint(survivor, endpoint, connection_id(1), now)
                .is_some()
        );
        assert!(!view.occupied(endpoint, deadline));
    }

    #[test]
    fn closed_control_cannot_replay_or_rewind_ownership() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut view = Observations::new(2, 1, 2);
        let remote = NodeId::new();
        let alice = endpoint("alice");
        let session = view.open(remote, revision(1)).unwrap();
        let install = |view: &mut Observations, session, sequence| {
            view.snapshot(
                session,
                revision(sequence),
                claims(&[(alice, connection_id(1))]),
                now,
                deadline,
            )
        };
        install(&mut view, session, 2).unwrap();
        let other_session = view.open(NodeId::new(), revision(1)).unwrap();
        let weaker = connection_id(0);
        view.snapshot(
            other_session,
            revision(1),
            claims(&[(alice, weaker)]),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(view.members(alice, now).count(), 2);
        assert!(
            view.endpoint(session, alice, connection_id(1), now)
                .is_some()
        );
        assert_eq!(view.session_origin(session), Ok((remote, revision(1))));
        view.close(session).unwrap();
        assert!(view.endpoint(other_session, alice, weaker, now).is_some());
        assert_eq!(install(&mut view, session, 3), Err(Error::Stale));
        let next_session = view.open(remote, revision(1)).unwrap();
        assert_eq!(install(&mut view, next_session, 2), Err(Error::Stale));
        install(&mut view, next_session, 3).unwrap();
        assert!(
            view.endpoint(next_session, alice, connection_id(1), now)
                .is_some()
        );
    }

    #[test]
    fn duplicate_physical_identities_fail_closed_in_either_order() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let alice = endpoint("alice");
        let peers = [NodeId::new(), NodeId::new()];
        for order in [[0, 1], [1, 0]] {
            let mut view = Observations::new(2, 1, 1);
            let sessions = std::array::from_fn::<_, 2, _>(|index| {
                view.open(peers[index], revision(1)).unwrap()
            });
            let selected =
                |view: &Observations| view.members(alice, now).next().map(|(peer, _)| peer);
            for (step, index) in order.into_iter().enumerate() {
                view.snapshot(
                    sessions[index],
                    revision(1),
                    claims(&[(alice, connection_id(1))]),
                    now,
                    deadline,
                )
                .unwrap();
                assert_eq!(selected(&view), (step == 0).then_some(peers[index]));
            }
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
                Box::new([(alice, fact(connection_id(1), [different]))]),
                now,
                deadline,
            )
            .unwrap();
            assert_eq!(selected(&view), None);
            view.close(sessions[0]).unwrap();
            assert_eq!(selected(&view), Some(peers[1]));
        }
    }

    #[test]
    fn gaps_and_reconnect_require_a_current_complete_snapshot_without_evicting_watermarks() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut view = Observations::new(1, 1, 2);
        let node = NodeId::new();
        let session = view.open(node, revision(1)).unwrap();
        let alice = endpoint("alice");
        let bob = endpoint("bob");
        view.snapshot(
            session,
            revision(1),
            claims(&[(alice, connection_id(1))]),
            now,
            deadline,
        )
        .unwrap();
        assert_eq!(
            view.delta(
                session,
                revision(2),
                revision(3),
                (bob, Some(fact(connection_id(2), []))),
                now,
                deadline
            ),
            Err(Error::NeedsSnapshot)
        );
        assert!(!view.occupied(alice, now));
        assert_eq!(
            view.snapshot(
                session,
                revision(2),
                claims(&[(alice, connection_id(1))]),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
        view.snapshot(
            session,
            revision(3),
            claims(&[(bob, connection_id(2))]),
            now,
            deadline,
        )
        .unwrap();
        let resumed = view.open(node, revision(1)).unwrap();
        assert_eq!(view.close(session), Err(Error::Stale));
        assert_eq!(view.open(NodeId::new(), revision(1)), Err(Error::Capacity));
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
                claims(&[(alice, connection_id(1)), (bob, connection_id(2))]),
                now,
                deadline
            ),
            Err(Error::Capacity)
        );
        view.snapshot(
            resumed,
            revision(4),
            claims(&[(bob, connection_id(2))]),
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
        assert!(!view.occupied(bob, now));
        assert_eq!(
            view.snapshot(
                resumed,
                revision(4),
                claims(&[(bob, connection_id(2))]),
                now,
                deadline
            ),
            Err(Error::Stale)
        );
    }
}
