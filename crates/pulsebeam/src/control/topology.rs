use std::collections::{BTreeSet, HashMap, HashSet};

use crate::{
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey, TrackKind},
    track::Track,
};

mod named;

pub(crate) use named::NamedTrack;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TrackAncestry {
    pub room_id: ProjectRoomKey,
    pub publisher: ParticipantId,
    pub publication_id: PublicationKey,
}

impl TrackAncestry {
    pub(crate) fn from_track(track: &Track) -> Self {
        Self {
            room_id: track.meta().room,
            publisher: track.meta().origin,
            publication_id: track.id(),
        }
    }

    pub(crate) fn kind(self) -> TrackKind {
        self.publication_id.kind()
    }
}

#[derive(Debug)]
pub(crate) struct OwnedSubscription {
    pub(crate) source_room: ProjectRoomKey,
    pub(crate) subscriber: ParticipantId,
    pub(crate) reference: u64,
    pub(crate) track: PublicationKey,
    pub(crate) lifetime: crate::keys::PublicationLifetime,
    pub(crate) enabled: bool,
}

#[derive(Debug)]
struct Publication {
    track: Track,
    receivers: std::collections::BTreeMap<(ConnectionId, u64), bool>,
}

#[derive(Debug, Default)]
struct RoomTrackTopology {
    catalog_version: u64,
    tracks: std::collections::BTreeMap<PublicationKey, Publication>,
    by_publisher: std::collections::BTreeMap<ParticipantId, BTreeSet<PublicationKey>>,
    by_incarnation: HashMap<(ParticipantId, ConnectionId), BTreeSet<PublicationKey>>,
    references: usize,
}

#[derive(Debug, Default)]
pub(crate) struct TrackTopology {
    catalog_version: u64,
    lifetimes: HashMap<PublicationKey, crate::keys::PublicationLifetime>,
    named: named::NamedSources,
    rooms: HashMap<ProjectRoomKey, RoomTrackTopology>,
    owned: HashMap<ConnectionId, HashMap<(ProjectRoomKey, u64), TrackAncestry>>,
}

impl TrackTopology {
    pub(super) fn is_current(
        &self,
        publication: PublicationKey,
        lifetime: crate::keys::PublicationLifetime,
    ) -> bool {
        self.lifetimes.get(&publication) == Some(&lifetime)
    }

    pub(super) fn lifetime(&self, publication: PublicationKey) -> crate::keys::PublicationLifetime {
        *self.lifetimes.get(&publication).unwrap_or_else(|| {
            pulsebeam_runtime::fatal!("participant change without a live publication")
        })
    }

    pub(crate) fn publish(&mut self, track: Track) -> Option<TrackAncestry> {
        let identity = TrackAncestry::from_track(&track);
        if self.lifetimes.contains_key(&identity.publication_id) {
            return None;
        }
        if let Some(name) = named_track(&track) {
            self.named
                .insert(identity.room_id.project, name, identity.publication_id);
        }
        let room = self.rooms.entry(identity.room_id).or_default();
        self.catalog_version = self
            .catalog_version
            .checked_add(1)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("publication catalog version exhausted"));
        self.lifetimes.insert(
            identity.publication_id,
            crate::keys::PublicationLifetime(self.catalog_version),
        );
        room.catalog_version = self.catalog_version;
        room.index_track(identity, track.meta().connection_id);
        room.tracks.insert(
            identity.publication_id,
            Publication {
                track,
                receivers: Default::default(),
            },
        );
        Some(identity)
    }

    pub(crate) fn unpublish(&mut self, identity: TrackAncestry) -> Option<Track> {
        let room = self.rooms.get_mut(&identity.room_id)?;
        if room
            .tracks
            .get(&identity.publication_id)?
            .track
            .meta()
            .origin
            != identity.publisher
        {
            return None;
        }
        let publication = room.tracks.remove(&identity.publication_id)?;
        room.references = room.references.saturating_sub(publication.receivers.len());
        for &(connection, reference) in publication.receivers.keys() {
            if let Some(owner) = self.owned.get_mut(&connection) {
                owner.remove(&(identity.room_id, reference));
                if owner.is_empty() {
                    self.owned.remove(&connection);
                }
            }
        }
        self.lifetimes.remove(&identity.publication_id);
        if let Some(name) = named_track(&publication.track) {
            self.named
                .remove(identity.room_id.project, name, identity.publication_id);
        }
        self.catalog_version = self
            .catalog_version
            .checked_add(1)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("publication catalog version exhausted"));
        room.catalog_version = self.catalog_version;
        debug_assert_eq!(TrackAncestry::from_track(&publication.track), identity);
        room.unindex_track(identity, publication.track.meta().connection_id);
        Some(publication.track)
    }

    pub(crate) fn track(&self, identity: TrackAncestry) -> Option<&Track> {
        self.source(identity.room_id, identity.publication_id)
            .filter(|track| track.meta().origin == identity.publisher)
    }

    pub(crate) fn source(&self, room_id: ProjectRoomKey, track: PublicationKey) -> Option<&Track> {
        Some(&self.rooms.get(&room_id)?.tracks.get(&track)?.track)
    }

    pub(crate) fn exact_named_sources(
        &self,
        room_id: ProjectRoomKey,
        publisher: ParticipantId,
        kind: TrackKind,
        track_id: crate::entity::TrackId,
    ) -> Option<impl Iterator<Item = &Track>> {
        let room = self.rooms.get(&room_id)?;
        Some(
            self.named
                .exact(room_id, publisher, kind, track_id)
                .filter_map(move |id| room.tracks.get(&id).map(|publication| &publication.track)),
        )
    }

    pub(crate) fn scan_named_sources(
        &self,
        project: crate::entity::ProjectId,
        selector: super::permissions::SubscriptionSelector,
        after: Option<NamedTrack>,
        budget: std::num::NonZeroUsize,
        visit: impl FnMut(NamedTrack),
    ) -> Option<NamedTrack> {
        self.named.scan(project, selector, after, budget, visit)
    }

    pub(super) fn room_sources_after(
        &self,
        room: ProjectRoomKey,
        after: Option<PublicationKey>,
    ) -> impl Iterator<Item = &Track> {
        use std::ops::Bound::{Excluded, Unbounded};
        self.rooms.get(&room).into_iter().flat_map(move |room| {
            room.tracks
                .range((after.map_or(Unbounded, Excluded), Unbounded))
                .map(|(_, publication)| &publication.track)
        })
    }

    #[cfg(test)]
    pub(super) fn sources_in_room(&self, room_id: ProjectRoomKey) -> impl Iterator<Item = &Track> {
        self.rooms
            .get(&room_id)
            .into_iter()
            .flat_map(|room| room.tracks.values().map(|publication| &publication.track))
    }

    pub(crate) fn catalog_version(&self) -> u64 {
        self.catalog_version
    }

    #[cfg(test)]
    pub(super) fn has_local_subscriber(&self, room: ProjectRoomKey) -> bool {
        self.rooms
            .get(&room)
            .is_some_and(|room| room.references != 0)
    }

    pub(crate) fn room_catalog_version(&self, room: ProjectRoomKey) -> u64 {
        self.rooms.get(&room).map_or(0, |room| room.catalog_version)
    }

    pub(super) fn next_publisher(
        &self,
        room: ProjectRoomKey,
        after: Option<ParticipantId>,
    ) -> Option<ParticipantId> {
        use std::ops::Bound::{Excluded, Unbounded};
        self.rooms
            .get(&room)?
            .by_publisher
            .range((after.map_or(Unbounded, Excluded), Unbounded))
            .next()
            .map(|(&publisher, _)| publisher)
    }

    pub(super) fn publisher_authority_changed(
        &mut self,
        endpoint: EndpointKey,
        connection: ConnectionId,
    ) {
        if let Some(room) = self.rooms.get_mut(&endpoint.room)
            && room
                .by_incarnation
                .contains_key(&(endpoint.participant, connection))
        {
            self.catalog_version = self.catalog_version.checked_add(1).unwrap_or_else(|| {
                pulsebeam_runtime::fatal!("publication catalog version exhausted")
            });
            room.catalog_version = self.catalog_version;
        }
    }

    pub(super) fn sources_by_publisher(
        &self,
        endpoint: EndpointKey,
        after: Option<PublicationKey>,
    ) -> impl Iterator<Item = &Track> {
        use std::ops::Bound::{Excluded, Unbounded};
        self.rooms
            .get(&endpoint.room)
            .into_iter()
            .flat_map(move |room| {
                room.by_publisher
                    .get(&endpoint.participant)
                    .into_iter()
                    .flat_map(move |ids| ids.range((after.map_or(Unbounded, Excluded), Unbounded)))
                    .filter_map(|id| room.tracks.get(id).map(|publication| &publication.track))
            })
    }

    pub(crate) fn publisher_sources(
        &self,
        room: ProjectRoomKey,
        publisher: ParticipantId,
        connection: ConnectionId,
    ) -> impl Iterator<Item = &Track> {
        self.rooms.get(&room).into_iter().flat_map(move |room| {
            room.by_incarnation
                .get(&(publisher, connection))
                .into_iter()
                .flatten()
                .filter_map(|id| room.tracks.get(id).map(|publication| &publication.track))
        })
    }

    pub(super) fn set_owned(
        &mut self,
        connection: ConnectionId,
        request: &OwnedSubscription,
    ) -> Option<TrackAncestry> {
        let room = self.rooms.get_mut(&request.source_room)?;
        let publication = room.tracks.get_mut(&request.track)?;
        if self.lifetimes.get(&request.track) != Some(&request.lifetime) || request.reference == 0 {
            return None;
        }
        let identity = TrackAncestry::from_track(&publication.track);
        let owner = self.owned.entry(connection).or_default();
        let key = (request.source_room, request.reference);
        if owner.get(&key).is_some_and(|current| *current != identity) {
            return None;
        }
        if owner.insert(key, identity).is_none() {
            room.references = room.references.saturating_add(1);
        }
        publication
            .receivers
            .insert((connection, request.reference), request.enabled);
        Some(identity)
    }

    pub(super) fn remove_owned(
        &mut self,
        room: ProjectRoomKey,
        connection: ConnectionId,
        reference: u64,
    ) -> Option<TrackAncestry> {
        let owner = self.owned.get_mut(&connection)?;
        let identity = owner.remove(&(room, reference))?;
        if owner.is_empty() {
            self.owned.remove(&connection);
        }
        let room = self.rooms.get_mut(&room)?;
        room.tracks
            .get_mut(&identity.publication_id)?
            .receivers
            .remove(&(connection, reference))?;
        room.references = room.references.saturating_sub(1);
        Some(identity)
    }

    pub(super) fn remove_connection(&mut self, connection: ConnectionId) -> HashSet<TrackAncestry> {
        let mut affected = HashSet::new();
        for ((room, reference), identity) in self.owned.remove(&connection).into_iter().flatten() {
            if let Some(room) = self.rooms.get_mut(&room)
                && let Some(publication) = room.tracks.get_mut(&identity.publication_id)
            {
                publication.receivers.remove(&(connection, reference));
                room.references = room.references.saturating_sub(1);
                affected.insert(identity);
            }
        }
        affected
    }

    pub(super) fn receivers(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> impl Iterator<Item = (ConnectionId, u64, bool)> + '_ {
        self.receivers_in(room, publication, ..)
    }

    pub(super) fn receivers_in(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        range: impl std::ops::RangeBounds<(ConnectionId, u64)>,
    ) -> impl Iterator<Item = (ConnectionId, u64, bool)> + '_ {
        self.rooms
            .get(&room)
            .and_then(|room| room.tracks.get(&publication))
            .map(|source| {
                source
                    .receivers
                    .range(range)
                    .map(|(&(connection, reference), &enabled)| (connection, reference, enabled))
            })
            .into_iter()
            .flatten()
    }

    pub(crate) fn contains(&self, identity: TrackAncestry) -> bool {
        self.track(identity).is_some()
    }

    #[cfg(test)]
    fn remove_participant(&mut self, endpoint: EndpointKey) {
        let published: Vec<_> = self
            .sources_by_publisher(endpoint, None)
            .map(TrackAncestry::from_track)
            .collect();
        for identity in published {
            self.unpublish(identity);
        }
    }
}

pub(super) fn named_track(track: &Track) -> Option<NamedTrack> {
    let meta = track.meta();
    Some(NamedTrack {
        room: meta.room.room,
        participant: meta.origin,
        kind: track.id().kind(),
        track: meta.track_id?,
    })
}

impl RoomTrackTopology {
    fn index_track(&mut self, identity: TrackAncestry, connection: ConnectionId) {
        debug_assert!(!self.tracks.contains_key(&identity.publication_id));
        let inserted = self
            .by_incarnation
            .entry((identity.publisher, connection))
            .or_default()
            .insert(identity.publication_id);
        debug_assert!(inserted);
        let publisher_inserted = self
            .by_publisher
            .entry(identity.publisher)
            .or_default()
            .insert(identity.publication_id);
        debug_assert!(publisher_inserted);
    }
    fn unindex_track(&mut self, identity: TrackAncestry, connection: ConnectionId) {
        let removed = remove_indexed(
            &mut self.by_incarnation,
            (identity.publisher, connection),
            identity.publication_id,
        );
        debug_assert!(removed);
        if let Some(ids) = self.by_publisher.get_mut(&identity.publisher) {
            let removed = ids.remove(&identity.publication_id);
            debug_assert!(removed);
            if ids.is_empty() {
                self.by_publisher.remove(&identity.publisher);
            }
        }
    }
}

fn remove_indexed<K: Eq + std::hash::Hash>(
    index: &mut HashMap<K, BTreeSet<PublicationKey>>,
    key: K,
    value: PublicationKey,
) -> bool {
    let Some(values) = index.get_mut(&key) else {
        return false;
    };
    let removed = values.remove(&value);
    if values.is_empty() {
        index.remove(&key);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::RoomId;

    fn room(seed: u8) -> ProjectRoomKey {
        let name = match seed {
            1 => "topology-1",
            2 => "topology-2",
            _ => "topology-other",
        };
        ProjectRoomKey::fixture(RoomId::new(name).unwrap())
    }

    fn participant(seed: u8) -> ParticipantId {
        ParticipantId::new(&format!("participant-{seed}")).unwrap()
    }

    fn track(kind: TrackKind, publisher: u8, room_seed: u8, label: &str) -> Track {
        let connection = crate::entity::ConnectionId::new();
        let publisher = participant(publisher);
        let meta = crate::track::TrackMeta {
            room: room(room_seed),
            id: crate::entity::fixture_publication(connection, kind, label),
            origin: publisher,
            connection_id: connection,
            track_id: Some(
                crate::entity::TrackId::new(label.strip_prefix("rel:").unwrap_or(label)).unwrap(),
            ),
        };
        match kind {
            TrackKind::Data => {
                use pulsebeam_proto::state::DataDelivery;
                Track::data_publication(
                    meta,
                    if label.starts_with("rel:") {
                        DataDelivery::Ordered
                    } else {
                        DataDelivery::Latest
                    },
                )
            }
            TrackKind::Audio => Track::audio(meta),
            TrackKind::Video => Track::video(meta, Vec::new()),
        }
    }

    #[test]
    fn owned_exact_binding_does_not_follow_a_republished_key() {
        let mut topology = TrackTopology::default();
        let presentation = track(TrackKind::Video, 1, 1, "camera");
        let mut encoder = presentation.meta().clone();
        encoder.origin = participant(2);
        let subscriber = ConnectionId::new();
        let first = topology.publish(presentation).unwrap();
        let mut request = OwnedSubscription {
            source_room: first.room_id,
            subscriber: participant(3),
            reference: 1,
            track: first.publication_id,
            lifetime: topology.lifetime(first.publication_id),
            enabled: true,
        };
        assert_eq!(topology.set_owned(subscriber, &request), Some(first));
        let other = topology
            .publish(track(TrackKind::Video, 1, 1, "second"))
            .unwrap();
        assert_eq!(
            topology.set_owned(
                subscriber,
                &OwnedSubscription {
                    track: other.publication_id,
                    lifetime: topology.lifetime(other.publication_id),
                    ..request
                }
            ),
            None
        );
        assert_eq!(
            topology
                .receivers(first.room_id, first.publication_id)
                .count(),
            1
        );
        topology.unpublish(first).unwrap();
        let second = topology.publish(Track::video(encoder, Vec::new())).unwrap();
        assert_eq!(first.publication_id, second.publication_id);
        assert_eq!(topology.set_owned(subscriber, &request), None);
        assert_eq!(
            topology
                .receivers(second.room_id, second.publication_id)
                .count(),
            0
        );
        assert!(
            topology
                .remove_owned(second.room_id, subscriber, 1)
                .is_none()
        );
        request.lifetime = topology.lifetime(second.publication_id);
        assert_eq!(topology.set_owned(subscriber, &request), Some(second));
        assert_eq!(
            topology.remove_connection(subscriber),
            HashSet::from([second])
        );
        assert!(!topology.has_local_subscriber(second.room_id));
    }

    #[test]
    fn a_publication_is_not_visible_in_the_same_room_of_another_project() {
        let mut topology = TrackTopology::default();
        let publication = track(TrackKind::Data, 1, 1, "topic");
        let id = publication.id();
        let owner = publication.meta().room;
        let other = ProjectRoomKey {
            project: crate::entity::ProjectId::new(),
            ..owner
        };
        let mut collision = publication.clone();
        collision.meta_mut().room = other;
        topology.publish(publication).unwrap();
        assert!(topology.publish(collision).is_none());
        assert!(topology.source(owner, id).is_some());
        assert!(topology.source(other, id).is_none());
        assert_eq!(topology.sources_in_room(other).count(), 0);
        assert_eq!(topology.room_catalog_version(other), 0);

        let mut publication = track(TrackKind::Data, 1, 1, "topic");
        publication.meta_mut().room = other;
        let other_id = publication.id();
        topology.publish(publication).unwrap();
        topology.remove_participant(EndpointKey {
            room: owner,
            participant: participant(1),
        });
        assert!(topology.source(owner, id).is_none());
        assert!(topology.source(other, other_id).is_some());
    }

    #[test]
    fn catalog_sources_are_indexed_by_publisher_incarnation_and_release_on_both_cleanup_paths() {
        let mut topology = TrackTopology::default();
        let old = track(TrackKind::Data, 1, 1, "same-label");
        let current = track(TrackKind::Data, 1, 1, "same-label");
        let old_connection = old.meta().connection_id;
        let current_connection = current.meta().connection_id;
        let old_identity = topology.publish(old).unwrap();
        let current_identity = topology.publish(current).unwrap();
        assert_eq!(
            topology
                .publisher_sources(room(1), participant(1), old_connection)
                .map(Track::id)
                .collect::<Vec<_>>(),
            vec![old_identity.publication_id]
        );
        assert_eq!(
            topology
                .publisher_sources(room(1), participant(1), current_connection)
                .map(Track::id)
                .collect::<Vec<_>>(),
            vec![current_identity.publication_id]
        );
        let endpoint = EndpointKey {
            room: room(1),
            participant: participant(1),
        };
        let ordered = topology
            .sources_by_publisher(endpoint, None)
            .map(Track::id)
            .collect::<Vec<_>>();
        assert_eq!(ordered.len(), 2);
        assert!(
            topology
                .sources_by_publisher(endpoint, Some(ordered[0]))
                .map(Track::id)
                .eq([ordered[1]])
        );
        topology.unpublish(old_identity).unwrap();
        assert!(
            topology
                .sources_by_publisher(endpoint, Some(old_identity.publication_id))
                .map(Track::id)
                .eq(ordered
                    .into_iter()
                    .filter(|&id| id > old_identity.publication_id))
        );
        assert!(
            topology
                .publisher_sources(room(1), participant(1), old_connection)
                .next()
                .is_none()
        );
        topology.remove_participant(EndpointKey {
            room: room(1),
            participant: participant(1),
        });
        assert!(
            topology
                .publisher_sources(room(1), participant(1), current_connection)
                .next()
                .is_none()
        );
        assert!(topology.rooms[&room(1)].by_incarnation.is_empty());
    }

    #[test]
    fn exact_logical_source_lookup_uses_metadata_labels_for_every_kind() {
        let mut topology = TrackTopology::default();
        for kind in [TrackKind::Audio, TrackKind::Video, TrackKind::Data] {
            let mut publication = track(kind, 1, 1, "routing-label");
            publication.meta_mut().track_id =
                Some(crate::entity::TrackId::new("logical-label").unwrap());
            let id = publication.id();
            topology.publish(publication).unwrap();
            topology
                .publish(track(kind, 2, 1, "logical-label"))
                .unwrap();
            topology
                .publish(track(kind, 1, 2, "logical-label"))
                .unwrap();
            let found: Vec<_> = topology
                .exact_named_sources(
                    room(1),
                    participant(1),
                    kind,
                    crate::entity::TrackId::new("logical-label").unwrap(),
                )
                .unwrap()
                .map(Track::id)
                .collect();
            assert_eq!(found, [id]);
            assert_eq!(
                topology
                    .exact_named_sources(
                        room(1),
                        participant(1),
                        kind,
                        crate::entity::TrackId::new("routing-label").unwrap()
                    )
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[test]
    fn named_source_scan_is_bounded_deduplicated_and_project_local() {
        use crate::control::permissions::{Component, SubscriptionSelector};
        use std::num::NonZeroUsize;

        let mut topology = TrackTopology::default();
        let project = room(1).project;
        let camera = |room, publisher| track(TrackKind::Video, publisher, room, "camera");
        let first = topology.publish(camera(1, 1)).unwrap();
        let second = topology.publish(camera(1, 1)).unwrap();
        topology
            .publish(track(TrackKind::Audio, 2, 1, "camera"))
            .unwrap();
        let mut unnamed = camera(2, 2);
        unnamed.meta_mut().track_id = None;
        topology.publish(unnamed).unwrap();
        let other_project = crate::entity::ProjectId::new();
        let mut unrelated = camera(1, 1);
        unrelated.meta_mut().room.project = other_project;
        topology.publish(unrelated).unwrap();

        let selector = SubscriptionSelector {
            project: Component::Any,
            room: Component::Any,
            participant: Component::Any,
            kind: Component::Literal(TrackKind::Video),
            track: Component::Literal(crate::entity::TrackId::new("camera").unwrap()),
        };
        let mut names = Vec::new();
        let budget = NonZeroUsize::MIN;
        let cursor =
            topology.scan_named_sources(project, selector, None, budget, |name| names.push(name));
        assert!(
            cursor.is_some(),
            "nonmatching names still count against work budget"
        );
        assert_eq!(names.len(), 1);
        assert!(
            topology
                .scan_named_sources(project, selector, cursor, budget, |name| names.push(name))
                .is_none()
        );
        assert_eq!(names.len(), 1, "one logical name despite two publications");

        topology.unpublish(first).unwrap();
        let name = names[0];
        let sources = topology
            .exact_named_sources(room(1), name.participant, name.kind, name.track)
            .unwrap();
        assert_eq!(
            sources.map(Track::id).collect::<Vec<_>>(),
            [second.publication_id]
        );
        topology.unpublish(second).unwrap();
        topology.publish(camera(2, 1)).unwrap();
        let exact_room = SubscriptionSelector {
            room: Component::Literal(room(2).room),
            participant: Component::Literal(participant(1)),
            ..selector
        };
        names.clear();
        assert!(
            topology
                .scan_named_sources(project, exact_room, None, budget, |name| names.push(name))
                .is_none()
        );
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].room, room(2).room);
        let wrong_project = SubscriptionSelector {
            project: Component::Literal(other_project),
            ..selector
        };
        assert!(
            topology
                .scan_named_sources(project, wrong_project, None, budget, |_| panic!(
                    "cross-project match"
                ))
                .is_none()
        );
    }
}
