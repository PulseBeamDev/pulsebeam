use std::collections::{HashMap, HashSet};

use pulsebeam_fabric::{
    interest::{Declaration, Membership},
    selector::{Name, NamedSources},
};
use pulsebeam_runtime::time::Instant;

use crate::{
    entity::{
        ConnectionId, EndpointKey, ParticipantId, ProjectId, ProjectRoomKey, PublicationKey,
        RoomId, TrackId, TrackKind,
    },
    id::ShardId,
    route::{NodeRouteAddress, PackedRoute, RouteId, SlotAllocator},
    track::{SelectionPolicy, Track, TrackFilter},
};

#[cfg(test)]
use crate::track::TrackSelector;

pub(crate) type NamedTrack = Name<RoomId, ParticipantId, TrackKind, TrackId>;
type NamedTracks =
    NamedSources<ProjectId, RoomId, ParticipantId, TrackKind, TrackId, PublicationKey>;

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
    pub(crate) enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Subscriber {
    Joined(EndpointKey),
    Connection(ConnectionId),
}

impl From<EndpointKey> for Subscriber {
    fn from(endpoint: EndpointKey) -> Self {
        Self::Joined(endpoint)
    }
}

type Subscription = Declaration<PublicationKey, Subscriber, ParticipantId, TrackKind>;

#[derive(Debug, Default)]
struct RoomTrackTopology {
    catalog_version: u64,
    tracks: HashMap<PublicationKey, Track>,
    by_incarnation: HashMap<(ParticipantId, ConnectionId), HashSet<PublicationKey>>,
}

#[derive(Debug, Default)]
pub(crate) struct TrackTopology {
    catalog_version: u64,
    named: NamedTracks,
    rooms: HashMap<ProjectRoomKey, RoomTrackTopology>,
    membership: Membership<ProjectRoomKey, PublicationKey, Subscriber, ParticipantId, TrackKind>,
}

impl TrackTopology {
    pub(crate) fn publish(&mut self, track: Track) -> Option<TrackAncestry> {
        let identity = TrackAncestry::from_track(&track);
        if !self.membership.publish(
            identity.room_id,
            identity.publication_id,
            identity.publisher,
            identity.kind(),
            track.publication_label(),
        ) {
            return None;
        }
        if let Some(name) = named_track(&track) {
            let inserted =
                self.named
                    .insert(identity.room_id.project, name, identity.publication_id);
            debug_assert!(inserted);
        }
        let room = self.rooms.entry(identity.room_id).or_default();
        self.catalog_version = self
            .catalog_version
            .checked_add(1)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("publication catalog version exhausted"));
        room.catalog_version = self.catalog_version;
        let indexed = room
            .by_incarnation
            .entry((identity.publisher, track.meta().connection_id))
            .or_default()
            .insert(identity.publication_id);
        debug_assert!(indexed);
        room.tracks.insert(identity.publication_id, track);
        Some(identity)
    }

    pub(crate) fn unpublish(&mut self, identity: TrackAncestry) -> Option<Track> {
        let room = self.rooms.get_mut(&identity.room_id)?;
        if room.tracks.get(&identity.publication_id)?.meta().origin != identity.publisher {
            return None;
        }
        let track = room.tracks.remove(&identity.publication_id)?;
        if let Some(name) = named_track(&track) {
            let removed =
                self.named
                    .remove(identity.room_id.project, name, identity.publication_id);
            debug_assert!(removed);
        }
        self.catalog_version = self
            .catalog_version
            .checked_add(1)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("publication catalog version exhausted"));
        room.catalog_version = self.catalog_version;
        let removed = remove_indexed(
            &mut room.by_incarnation,
            (identity.publisher, track.meta().connection_id),
            identity.publication_id,
        );
        debug_assert!(removed);
        self.membership.unpublish(identity.publication_id);
        Some(track)
    }

    pub(crate) fn track(&self, identity: TrackAncestry) -> Option<&Track> {
        self.source(identity.room_id, identity.publication_id)
            .filter(|track| track.meta().origin == identity.publisher)
    }

    pub(crate) fn source(&self, room_id: ProjectRoomKey, track: PublicationKey) -> Option<&Track> {
        self.rooms.get(&room_id)?.tracks.get(&track)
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
                .exact(
                    room_id.project,
                    NamedTrack {
                        room: room_id.room,
                        participant: publisher,
                        kind,
                        track: track_id,
                    },
                )
                .filter_map(move |id| room.tracks.get(&id)),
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

    pub(super) fn sources_in_room(&self, room_id: ProjectRoomKey) -> impl Iterator<Item = &Track> {
        self.rooms
            .get(&room_id)
            .into_iter()
            .flat_map(|room| room.tracks.values())
    }

    pub(crate) fn catalog_version(&self) -> u64 {
        self.catalog_version
    }

    pub(super) fn has_local_subscriber(&self, room: ProjectRoomKey) -> bool {
        self.membership.has_declarations(room)
    }

    pub(crate) fn room_catalog_version(&self, room: ProjectRoomKey) -> u64 {
        self.rooms.get(&room).map_or(0, |room| room.catalog_version)
    }

    pub(super) fn sources_by_publisher(
        &self,
        endpoint: EndpointKey,
    ) -> impl Iterator<Item = &Track> {
        self.membership
            .published_by(endpoint.room, endpoint.participant)
            .filter_map(move |source| self.source(endpoint.room, source))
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
                .filter_map(|id| room.tracks.get(id))
        })
    }

    pub(crate) fn track_mut(&mut self, identity: TrackAncestry) -> Option<&mut Track> {
        let room = self.rooms.get_mut(&identity.room_id)?;
        let track = room.tracks.get_mut(&identity.publication_id)?;
        self.catalog_version = self
            .catalog_version
            .checked_add(1)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("publication catalog version exhausted"));
        room.catalog_version = self.catalog_version;
        Some(track)
    }

    #[cfg(test)]
    pub(crate) fn subscribe(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
        selection: SelectionPolicy,
    ) -> pulsebeam_fabric::interest::InterestId {
        self.membership.declare(
            room_id,
            Subscriber::Joined(EndpointKey {
                room: room_id,
                participant: subscriber,
            }),
            selector.0,
            selection,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_owned(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        reference: u64,
        track: PublicationKey,
        enabled: bool,
    ) -> bool {
        self.set_owned_scoped(
            room_id,
            Subscriber::Joined(EndpointKey {
                room: room_id,
                participant: subscriber,
            }),
            reference,
            track,
            enabled,
        )
    }

    pub(crate) fn set_owned_scoped(
        &mut self,
        source_room: ProjectRoomKey,
        subscriber: Subscriber,
        reference: u64,
        track: PublicationKey,
        enabled: bool,
    ) -> bool {
        self.membership.set_exact(
            source_room,
            subscriber,
            reference,
            track,
            if enabled {
                SelectionPolicy::All
            } else {
                SelectionPolicy::Allocated
            },
        )
    }

    pub(crate) fn remove_owned(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: impl Into<Subscriber>,
        reference: u64,
    ) -> Option<Subscription> {
        self.membership
            .withdraw_exact(room_id, subscriber.into(), reference)
    }

    #[cfg(test)]
    pub(crate) fn remove_matching(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
    ) -> Option<Subscription> {
        let subscriber = Subscriber::Joined(EndpointKey {
            room: room_id,
            participant: subscriber,
        });
        self.membership
            .withdraw_matching(room_id, subscriber, &selector.0)
    }

    #[cfg(test)]
    pub(crate) fn matches(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = Subscription> + '_ {
        self.track(identity)
            .into_iter()
            .flat_map(move |_| self.membership.matching(identity.publication_id).cloned())
    }

    pub(crate) fn candidate_subscribers(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = Subscriber> + '_ {
        self.track(identity)
            .into_iter()
            .flat_map(move |_| self.membership.candidates(identity.publication_id))
    }

    pub(super) fn enabled_exact_subscribers(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> impl Iterator<Item = ConnectionId> + '_ {
        self.membership
            .exact_declarations(room, publication)
            .filter_map(|subscription| match subscription.subscriber {
                Subscriber::Connection(connection)
                    if subscription.owned_ref.is_some()
                        && subscription.selection == SelectionPolicy::All =>
                {
                    Some(connection)
                }
                _ => None,
            })
    }

    pub(crate) fn active_subscribers(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = Subscriber> + '_ {
        self.track(identity)
            .into_iter()
            .flat_map(move |_| self.membership.active(identity.publication_id))
    }

    pub(crate) fn activate(
        &mut self,
        identity: TrackAncestry,
        subscriber: impl Into<Subscriber>,
    ) -> bool {
        let subscriber = subscriber.into();
        if matches!(subscriber, Subscriber::Joined(endpoint) if endpoint.room != identity.room_id) {
            return false;
        }
        self.track(identity).is_some()
            && self
                .membership
                .activate(identity.publication_id, subscriber)
    }

    pub(crate) fn deactivate(
        &mut self,
        identity: TrackAncestry,
        subscriber: impl Into<Subscriber>,
    ) -> bool {
        self.track(identity).is_some()
            && self
                .membership
                .deactivate(identity.publication_id, subscriber.into())
    }

    pub(crate) fn contains(&self, identity: TrackAncestry) -> bool {
        self.track(identity).is_some()
    }

    pub(crate) fn matching_tracks(
        &self,
        room_id: ProjectRoomKey,
        selector: &TrackFilter,
    ) -> Vec<TrackAncestry> {
        self.membership
            .matching_sources(room_id, selector)
            .into_iter()
            .filter_map(|source| self.source(room_id, source).map(TrackAncestry::from_track))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn identities(&self) -> impl Iterator<Item = TrackAncestry> + '_ {
        self.rooms
            .values()
            .flat_map(|room| room.tracks.values().map(TrackAncestry::from_track))
    }

    pub(crate) fn remove_subscriber(
        &mut self,
        subscriber: Subscriber,
        mut affected: impl FnMut(TrackAncestry),
    ) {
        let rooms = &self.rooms;
        self.membership
            .withdraw_subscriber(subscriber, |scope, source| {
                if let Some(track) = rooms.get(&scope).and_then(|room| room.tracks.get(&source)) {
                    affected(TrackAncestry::from_track(track));
                }
            });
    }

    #[cfg(test)]
    fn remove_participant(&mut self, endpoint: EndpointKey) {
        self.remove_subscriber(endpoint.into(), |_| {});
        let published: Vec<_> = self
            .sources_by_publisher(endpoint)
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

fn remove_indexed<K: Eq + std::hash::Hash, V: Eq + std::hash::Hash + Copy>(
    index: &mut HashMap<K, HashSet<V>>,
    key: K,
    value: V,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrackPlacement {
    pub publication_id: PublicationKey,
    pub route: NodeRouteAddress,
}

#[derive(Debug)]
pub(crate) struct TrackPlacementAllocator {
    routes: Vec<SlotAllocator>,
}

impl TrackPlacementAllocator {
    pub(crate) fn new(shard_count: usize) -> Self {
        Self {
            routes: (0..shard_count)
                .map(|index| {
                    SlotAllocator::with_max_slots(
                        ShardId::new(index),
                        PackedRoute::MAX_SLOT.saturating_add(1),
                    )
                })
                .collect(),
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "a track placement for an unconfigured shard is a lifecycle invariant violation"
    )]
    pub(crate) fn allocate(
        &mut self,
        shard: ShardId,
        identity: TrackAncestry,
        now: Instant,
    ) -> TrackPlacement {
        let allocator = self
            .routes
            .get_mut(shard.index())
            .expect("track placement must target a configured shard");

        let (slot, epoch) = allocator.allocate(now);

        TrackPlacement {
            publication_id: identity.publication_id,
            route: NodeRouteAddress::new(RouteId::new(shard, slot), epoch),
        }
    }

    pub(crate) fn release(&mut self, placement: TrackPlacement, now: Instant) {
        let Some(allocator) = self.routes.get_mut(placement.route.shard().index()) else {
            debug_assert!(false, "track release targeted an unknown shard");
            return;
        };
        allocator.retire_placement(placement.route.route.slot(), placement.route.epoch, now);
    }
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
            id: connection.fixture_publication(kind, label),
            origin: publisher,
            connection_id: connection,
            track_id: Some(
                crate::entity::TrackId::new(label.strip_prefix("rel:").unwrap_or(label)).unwrap(),
            ),
        };
        match kind {
            TrackKind::Data => {
                let (lane, topic) = label
                    .strip_prefix("rel:")
                    .map_or((crate::track::DataLane::Latest, label), |topic| {
                        (crate::track::DataLane::Ordered, topic)
                    });
                Track::data(meta, crate::track::Topic::for_test(topic), lane, None)
            }
            TrackKind::Audio => Track::audio(meta, None),
            TrackKind::Video => Track::video(meta, Vec::new(), None),
        }
    }

    #[test]
    fn owned_exact_binding_does_not_follow_a_republished_key() {
        let mut topology = TrackTopology::default();
        let presentation = track(TrackKind::Video, 1, 1, "camera");
        let mut encoder = presentation.meta().clone();
        encoder.origin = participant(2);
        let subscriber = participant(3);
        let first = topology.publish(presentation).unwrap();
        assert!(topology.set_owned(first.room_id, subscriber, 1, first.publication_id, true));
        assert_eq!(topology.active_subscribers(first).count(), 1);

        topology.unpublish(first).unwrap();
        let second = topology
            .publish(Track::video(encoder, Vec::new(), None))
            .unwrap();
        assert_eq!(first.publication_id, second.publication_id);
        assert_eq!(topology.candidate_subscribers(second).count(), 0);
        assert!(
            topology
                .remove_owned(
                    second.room_id,
                    EndpointKey {
                        room: second.room_id,
                        participant: subscriber
                    },
                    1
                )
                .is_none()
        );
        assert!(topology.set_owned(second.room_id, subscriber, 2, second.publication_id, true));
        assert_eq!(topology.active_subscribers(second).count(), 1);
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
        topology.unpublish(old_identity).unwrap();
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

    #[test]
    fn selector_is_room_local_and_kind_constrained() {
        let mut topology = TrackTopology::default();
        let subscriber = participant(3);
        let _ = topology.subscribe(
            room(1),
            subscriber,
            TrackSelector::audio(),
            SelectionPolicy::All,
        );
        let room_audio = topology
            .publish(track(TrackKind::Audio, 1, 1, "audio"))
            .unwrap();
        let other_room_audio = topology
            .publish(track(TrackKind::Audio, 1, 2, "audio"))
            .unwrap();
        let room_data = topology
            .publish(track(TrackKind::Data, 2, 1, "data"))
            .unwrap();

        assert_eq!(topology.candidate_subscribers(room_audio).count(), 1);
        assert_eq!(topology.active_subscribers(room_audio).count(), 1);
        assert_eq!(topology.candidate_subscribers(other_room_audio).count(), 0);
        assert_eq!(topology.candidate_subscribers(room_data).count(), 0);
    }

    #[test]
    fn selector_constraints_are_conjunctive() {
        let mut topology = TrackTopology::default();
        let realtime_identity = topology
            .publish(track(TrackKind::Data, 1, 1, "chat"))
            .unwrap();
        let reliable_identity = topology
            .publish(track(TrackKind::Data, 1, 1, "rel:chat"))
            .unwrap();
        let other_publisher = topology
            .publish(track(TrackKind::Data, 2, 1, "chat"))
            .unwrap();
        let selector =
            TrackSelector::data_topic(Some(participant(1)), "v2/latest/chat".to_string());
        let _ = topology.subscribe(room(1), participant(3), selector, SelectionPolicy::All);

        assert_eq!(topology.matches(realtime_identity).count(), 1);
        assert_eq!(topology.matches(reliable_identity).count(), 0);
        assert_eq!(topology.matches(other_publisher).count(), 0);
    }

    #[test]
    fn overlapping_subscriptions_deduplicate_and_retain_reasons() {
        let mut topology = TrackTopology::default();
        let identity = topology
            .publish(track(TrackKind::Audio, 1, 1, "audio"))
            .unwrap();
        let subscriber = participant(3);
        let exact = TrackSelector::track(identity.publication_id);
        let _ = topology.subscribe(
            room(1),
            subscriber,
            TrackSelector::audio(),
            SelectionPolicy::All,
        );
        let _ = topology.subscribe(room(1), subscriber, exact.clone(), SelectionPolicy::All);

        assert_eq!(topology.candidate_subscribers(identity).count(), 1);
        assert!(
            topology
                .remove_matching(room(1), subscriber, exact.clone())
                .is_some()
        );
        assert_eq!(topology.candidate_subscribers(identity).count(), 1);
        assert!(
            topology
                .remove_matching(room(1), subscriber, TrackSelector::audio())
                .is_some()
        );
        assert_eq!(topology.candidate_subscribers(identity).count(), 0);
        assert!(
            topology
                .remove_matching(room(1), subscriber, exact.clone())
                .is_none()
        );
        topology.subscribe(
            room(1),
            subscriber,
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
        );
        assert_eq!(topology.active_subscribers(identity).count(), 0);
        topology.set_owned(room(1), subscriber, 1, identity.publication_id, true);
        let unrelated = topology
            .publish(track(TrackKind::Audio, 2, 1, "other"))
            .unwrap();
        assert!(!topology.set_owned(room(1), subscriber, 1, unrelated.publication_id, true));
        let second_connection = Subscriber::Connection(ConnectionId::new());
        assert!(topology.set_owned_scoped(
            room(1),
            second_connection,
            1,
            identity.publication_id,
            true
        ));
        assert_eq!(topology.active_subscribers(identity).count(), 2);
        assert!(
            topology
                .remove_owned(room(1), second_connection, 1)
                .is_some()
        );
        assert_eq!(topology.active_subscribers(unrelated).count(), 0);
        assert_eq!(topology.active_subscribers(identity).count(), 1);
        topology.unpublish(unrelated).unwrap();
        topology.set_owned(room(1), subscriber, 2, identity.publication_id, true);
        assert_eq!(topology.active_subscribers(identity).count(), 1);
        topology.set_owned(room(1), subscriber, 1, identity.publication_id, false);
        assert_eq!(topology.active_subscribers(identity).count(), 1);
        assert!(
            topology
                .remove_matching(room(1), subscriber, exact)
                .is_none()
        );
        assert_eq!(
            topology
                .remove_owned(
                    room(1),
                    EndpointKey {
                        room: room(1),
                        participant: subscriber
                    },
                    2
                )
                .unwrap()
                .owned_ref,
            Some(2)
        );
        assert_eq!(topology.active_subscribers(identity).count(), 0);
        topology.set_owned(room(1), subscriber, 1, identity.publication_id, true);
        assert_eq!(topology.matches(identity).count(), 2);
        let other = participant(4);
        topology.set_owned(room(1), other, 1, identity.publication_id, true);
        topology
            .remove_owned(
                room(1),
                EndpointKey {
                    room: room(1),
                    participant: subscriber,
                },
                1,
            )
            .unwrap();
        assert_eq!(
            topology.active_subscribers(identity).collect::<Vec<_>>(),
            vec![Subscriber::Joined(EndpointKey {
                room: room(1),
                participant: other,
            })]
        );
        topology.unpublish(identity).unwrap();
        assert!(
            topology
                .remove_owned(
                    room(1),
                    EndpointKey {
                        room: room(1),
                        participant: other,
                    },
                    1,
                )
                .is_none()
        );
    }

    #[test]
    fn allocated_matches_are_candidates_until_activated() {
        let mut topology = TrackTopology::default();
        let subscriber = participant(3);
        let identity = topology
            .publish(track(TrackKind::Video, 1, 1, "video"))
            .unwrap();
        let _ = topology.subscribe(
            room(1),
            subscriber,
            TrackSelector::video(),
            SelectionPolicy::Allocated,
        );

        assert_eq!(topology.candidate_subscribers(identity).count(), 1);
        assert_eq!(topology.active_subscribers(identity).count(), 0);
        assert!(topology.activate(
            identity,
            EndpointKey {
                room: identity.room_id,
                participant: subscriber
            }
        ));
        assert_eq!(topology.active_subscribers(identity).count(), 1);
        assert!(!topology.activate(
            identity,
            EndpointKey {
                room: identity.room_id,
                participant: subscriber
            }
        ));
        assert!(topology.deactivate(
            identity,
            EndpointKey {
                room: identity.room_id,
                participant: subscriber
            }
        ));
        assert_eq!(topology.active_subscribers(identity).count(), 0);
    }

    #[test]
    fn a_retired_destination_gets_a_fresh_track_route() {
        let mut allocator = TrackPlacementAllocator::new(2);
        let track = TrackAncestry::from_track(&track(TrackKind::Audio, 1, 1, "audio"));
        let now = Instant::now();
        let after_quarantine =
            |now: Instant| now.checked_add(crate::route::ROUTE_QUARANTINE).unwrap();
        let shard = ShardId::new(1);
        let first = allocator.allocate(shard, track, now);
        let sibling = allocator.allocate(ShardId::new(0), track, now);
        assert_eq!(first.route.route.slot(), sibling.route.route.slot());
        assert_eq!(first.route.epoch, sibling.route.epoch);
        assert_ne!(first.route, sibling.route);

        allocator.release(first, now);
        let now = after_quarantine(now);
        let replacement = allocator.allocate(shard, track, now);
        assert_eq!(first.publication_id, replacement.publication_id);
        assert_eq!(first.route.route, replacement.route.route);
        assert_ne!(first.route.epoch, replacement.route.epoch);

        // A delayed duplicate release cannot quarantine the replacement.
        allocator.release(first, now);
        let now = after_quarantine(now);
        let next = allocator.allocate(shard, track, now);
        assert_ne!(replacement.route.route, next.route.route);

        allocator.release(replacement, now);
        let current = allocator.allocate(shard, track, after_quarantine(now));
        assert_eq!(replacement.route.route, current.route.route);
        assert_ne!(replacement.route.epoch, current.route.epoch);
    }

    #[test]
    fn withdrawal_reports_only_the_connection_membership_across_scopes() {
        let mut topology = TrackTopology::default();
        let receiver = Subscriber::Connection(ConnectionId::new());
        let successor = Subscriber::Connection(ConnectionId::new());
        let first = topology
            .publish(track(TrackKind::Audio, 1, 1, "first"))
            .unwrap();
        let second = topology
            .publish(track(TrackKind::Audio, 1, 2, "second"))
            .unwrap();
        let unrelated = topology
            .publish(track(TrackKind::Audio, 1, 3, "unrelated"))
            .unwrap();
        for source in [first, second] {
            assert!(topology.set_owned_scoped(
                source.room_id,
                receiver,
                1,
                source.publication_id,
                true
            ));
        }
        assert!(topology.set_owned_scoped(first.room_id, receiver, 2, first.publication_id, true));
        assert!(topology.set_owned_scoped(first.room_id, successor, 1, first.publication_id, true));
        assert!(topology.set_owned_scoped(
            unrelated.room_id,
            successor,
            1,
            unrelated.publication_id,
            true
        ));

        let mut affected = Vec::new();
        topology.remove_subscriber(receiver, |source| affected.push(source));
        assert_eq!(affected.len(), 2);
        assert!(affected.contains(&first));
        assert!(affected.contains(&second));
        assert_eq!(
            topology.active_subscribers(first).collect::<Vec<_>>(),
            [successor]
        );
        assert_eq!(topology.active_subscribers(second).count(), 0);
        assert_eq!(
            topology.active_subscribers(unrelated).collect::<Vec<_>>(),
            [successor]
        );
        topology.remove_subscriber(receiver, |_| panic!("withdrawal was already applied"));
    }

    #[test]
    fn removing_a_participant_removes_its_subscriptions_and_tracks() {
        let mut topology = TrackTopology::default();
        let owner = participant(1);
        let identity = topology
            .publish(track(TrackKind::Data, 1, 1, "data"))
            .unwrap();
        let _ = topology.subscribe(
            room(1),
            owner,
            TrackSelector::track(identity.publication_id),
            SelectionPolicy::All,
        );

        topology.remove_participant(EndpointKey {
            room: room(1),
            participant: owner,
        });

        assert!(!topology.contains(identity));
        assert_eq!(topology.matches(identity).count(), 0);
    }
}
