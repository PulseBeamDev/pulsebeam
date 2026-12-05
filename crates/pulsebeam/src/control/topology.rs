use std::collections::{HashMap, HashSet};

use pulsebeam_fabric::selector::Name;

use crate::{
    entity::{
        ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey, RoomId, TrackId,
        TrackKind,
    },
    track::Track,
};

pub(crate) type NamedTrack = Name<RoomId, ParticipantId, TrackKind, TrackId>;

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

#[derive(Debug, Default)]
struct RoomPublications {
    catalog_version: u64,
    tracks: HashMap<PublicationKey, Track>,
    by_incarnation: HashMap<(ParticipantId, ConnectionId), HashSet<PublicationKey>>,
}

#[derive(Debug, Default)]
pub(crate) struct PublicationCatalog {
    catalog_version: u64,
    rooms: HashMap<ProjectRoomKey, RoomPublications>,
}

impl PublicationCatalog {
    pub(crate) fn publish(&mut self, track: Track) -> TrackAncestry {
        let identity = TrackAncestry::from_track(&track);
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
        identity
    }

    pub(crate) fn unpublish(&mut self, identity: TrackAncestry) -> Option<Track> {
        let room = self.rooms.get_mut(&identity.room_id)?;
        if room.tracks.get(&identity.publication_id)?.meta().origin != identity.publisher {
            return None;
        }
        let track = room.tracks.remove(&identity.publication_id)?;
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
        Some(track)
    }

    pub(crate) fn track(&self, identity: TrackAncestry) -> Option<&Track> {
        self.source(identity.room_id, identity.publication_id)
            .filter(|track| track.meta().origin == identity.publisher)
    }

    pub(crate) fn source(&self, room_id: ProjectRoomKey, track: PublicationKey) -> Option<&Track> {
        self.rooms.get(&room_id)?.tracks.get(&track)
    }

    #[cfg(test)]
    pub(super) fn sources_in_room(&self, room_id: ProjectRoomKey) -> impl Iterator<Item = &Track> {
        self.rooms
            .get(&room_id)
            .into_iter()
            .flat_map(|room| room.tracks.values())
    }

    pub(crate) fn catalog_version(&self) -> u64 {
        self.catalog_version
    }

    pub(crate) fn room_catalog_version(&self, room: ProjectRoomKey) -> u64 {
        self.rooms.get(&room).map_or(0, |room| room.catalog_version)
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

    pub(crate) fn contains(&self, identity: TrackAncestry) -> bool {
        self.track(identity).is_some()
    }

    #[cfg(test)]
    pub(crate) fn identities(&self) -> impl Iterator<Item = TrackAncestry> + '_ {
        self.rooms
            .values()
            .flat_map(|room| room.tracks.values().map(TrackAncestry::from_track))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::fabric_interests::FabricInterests,
        track::{SelectionPolicy, TrackSelector},
    };

    #[derive(Default)]
    struct Fixture {
        catalog: PublicationCatalog,
        interests: FabricInterests,
    }

    impl std::ops::Deref for Fixture {
        type Target = PublicationCatalog;
        fn deref(&self) -> &Self::Target {
            &self.catalog
        }
    }

    impl Fixture {
        fn publish(&mut self, track: Track) -> Option<TrackAncestry> {
            self.interests
                .publish(&track)
                .then(|| self.catalog.publish(track))
        }

        fn unpublish(&mut self, identity: TrackAncestry) -> Option<Track> {
            let removed = self.catalog.unpublish(identity)?;
            self.interests.unpublish(&removed);
            Some(removed)
        }

        fn exact_named_sources(
            &self,
            room: ProjectRoomKey,
            participant: ParticipantId,
            kind: TrackKind,
            track: TrackId,
        ) -> Option<impl Iterator<Item = &Track>> {
            let catalog = self.catalog.rooms.get(&room)?;
            let name = NamedTrack {
                room: room.room,
                participant,
                kind,
                track,
            };
            Some(
                self.interests
                    .named_sources(room.project, name)
                    .filter_map(move |id| catalog.tracks.get(&id)),
            )
        }

        fn remove_subscriber(
            &mut self,
            subscriber: Subscriber,
            mut affected: impl FnMut(TrackAncestry),
        ) {
            self.interests
                .remove_subscriber(subscriber, |room, source| {
                    if let Some(track) = self.catalog.source(room, source) {
                        affected(TrackAncestry::from_track(track));
                    }
                });
        }

        fn remove_participant(&mut self, endpoint: EndpointKey) {
            self.remove_subscriber(endpoint.into(), |_| {});
            let published = self
                .interests
                .published_by(endpoint)
                .filter_map(|source| self.catalog.source(endpoint.room, source))
                .map(TrackAncestry::from_track)
                .collect::<Vec<_>>();
            for identity in published {
                self.unpublish(identity);
            }
        }
    }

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
                Track::data(meta, crate::track::Topic::for_test(topic), lane)
            }
            TrackKind::Audio => Track::audio(meta),
            TrackKind::Video => Track::video(meta, Vec::new()),
        }
    }

    #[test]
    fn owned_exact_binding_does_not_follow_a_republished_key() {
        let mut topology = Fixture::default();
        let presentation = track(TrackKind::Video, 1, 1, "camera");
        let mut encoder = presentation.meta().clone();
        encoder.origin = participant(2);
        let subscriber = participant(3);
        let first = topology.publish(presentation).unwrap();
        let endpoint = Subscriber::Joined(EndpointKey {
            room: first.room_id,
            participant: subscriber,
        });
        assert!(topology.interests.set_owned(
            first.room_id,
            subscriber,
            1,
            first.publication_id,
            false
        ));
        assert!(!topology.interests.owned_reference_enabled(
            first.room_id,
            endpoint,
            1,
            first.publication_id
        ));
        assert!(topology.interests.set_owned(
            first.room_id,
            subscriber,
            1,
            first.publication_id,
            true
        ));
        assert!(topology.interests.owned_reference_enabled(
            first.room_id,
            endpoint,
            1,
            first.publication_id
        ));
        assert!(!topology.interests.owned_reference_enabled(
            first.room_id,
            endpoint,
            2,
            first.publication_id
        ));
        assert_eq!(topology.interests.active_subscribers(first).count(), 1);

        topology.unpublish(first).unwrap();
        assert!(!topology.interests.owned_reference_enabled(
            first.room_id,
            endpoint,
            1,
            first.publication_id
        ));
        let second = topology.publish(Track::video(encoder, Vec::new())).unwrap();
        assert_eq!(first.publication_id, second.publication_id);
        assert_eq!(topology.interests.candidate_subscribers(second).count(), 0);
        assert!(
            topology
                .interests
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
        assert!(topology.interests.set_owned(
            second.room_id,
            subscriber,
            2,
            second.publication_id,
            true
        ));
        assert_eq!(topology.interests.active_subscribers(second).count(), 1);
    }

    #[test]
    fn a_publication_is_not_visible_in_the_same_room_of_another_project() {
        let mut topology = Fixture::default();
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
        let mut topology = Fixture::default();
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
        let mut topology = Fixture::default();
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

        let mut topology = Fixture::default();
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
            topology
                .interests
                .scan_named_sources(project, selector, None, budget, |name| names.push(name));
        assert!(
            cursor.is_some(),
            "nonmatching names still count against work budget"
        );
        assert_eq!(names.len(), 1);
        assert!(
            topology
                .interests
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
                .interests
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
                .interests
                .scan_named_sources(project, wrong_project, None, budget, |_| panic!(
                    "cross-project match"
                ))
                .is_none()
        );
    }

    #[test]
    fn selector_is_room_local_and_kind_constrained() {
        let mut topology = Fixture::default();
        let subscriber = participant(3);
        let _ = topology.interests.subscribe(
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

        assert_eq!(
            topology.interests.candidate_subscribers(room_audio).count(),
            1
        );
        assert_eq!(topology.interests.active_subscribers(room_audio).count(), 1);
        assert_eq!(
            topology
                .interests
                .candidate_subscribers(other_room_audio)
                .count(),
            0
        );
        assert_eq!(
            topology.interests.candidate_subscribers(room_data).count(),
            0
        );
    }

    #[test]
    fn selector_constraints_are_conjunctive() {
        let mut topology = Fixture::default();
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
        let _ =
            topology
                .interests
                .subscribe(room(1), participant(3), selector, SelectionPolicy::All);

        assert_eq!(topology.interests.matches(realtime_identity).count(), 1);
        assert_eq!(topology.interests.matches(reliable_identity).count(), 0);
        assert_eq!(topology.interests.matches(other_publisher).count(), 0);
    }

    #[test]
    fn overlapping_subscriptions_deduplicate_and_retain_reasons() {
        let mut topology = Fixture::default();
        let identity = topology
            .publish(track(TrackKind::Audio, 1, 1, "audio"))
            .unwrap();
        let subscriber = participant(3);
        let exact = TrackSelector::track(identity.publication_id);
        let _ = topology.interests.subscribe(
            room(1),
            subscriber,
            TrackSelector::audio(),
            SelectionPolicy::All,
        );
        let _ =
            topology
                .interests
                .subscribe(room(1), subscriber, exact.clone(), SelectionPolicy::All);

        assert_eq!(
            topology.interests.candidate_subscribers(identity).count(),
            1
        );
        assert!(
            topology
                .interests
                .remove_matching(room(1), subscriber, exact.clone())
                .is_some()
        );
        assert_eq!(
            topology.interests.candidate_subscribers(identity).count(),
            1
        );
        assert!(
            topology
                .interests
                .remove_matching(room(1), subscriber, TrackSelector::audio())
                .is_some()
        );
        assert_eq!(
            topology.interests.candidate_subscribers(identity).count(),
            0
        );
        assert!(
            topology
                .interests
                .remove_matching(room(1), subscriber, exact.clone())
                .is_none()
        );
        topology.interests.subscribe(
            room(1),
            subscriber,
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
        );
        assert_eq!(topology.interests.active_subscribers(identity).count(), 0);
        topology
            .interests
            .set_owned(room(1), subscriber, 1, identity.publication_id, true);
        let unrelated = topology
            .publish(track(TrackKind::Audio, 2, 1, "other"))
            .unwrap();
        assert!(!topology.interests.set_owned(
            room(1),
            subscriber,
            1,
            unrelated.publication_id,
            true
        ));
        let second_connection = Subscriber::Connection(ConnectionId::new());
        assert!(topology.interests.set_owned_scoped(
            room(1),
            second_connection,
            1,
            identity.publication_id,
            true
        ));
        assert_eq!(topology.interests.active_subscribers(identity).count(), 2);
        assert!(
            topology
                .interests
                .remove_owned(room(1), second_connection, 1)
                .is_some()
        );
        assert_eq!(topology.interests.active_subscribers(unrelated).count(), 0);
        assert_eq!(topology.interests.active_subscribers(identity).count(), 1);
        topology.unpublish(unrelated).unwrap();
        topology
            .interests
            .set_owned(room(1), subscriber, 2, identity.publication_id, true);
        assert_eq!(topology.interests.active_subscribers(identity).count(), 1);
        topology
            .interests
            .set_owned(room(1), subscriber, 1, identity.publication_id, false);
        assert_eq!(topology.interests.active_subscribers(identity).count(), 1);
        assert!(
            topology
                .interests
                .remove_matching(room(1), subscriber, exact)
                .is_none()
        );
        assert_eq!(
            topology
                .interests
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
        assert_eq!(topology.interests.active_subscribers(identity).count(), 0);
        topology
            .interests
            .set_owned(room(1), subscriber, 1, identity.publication_id, true);
        assert_eq!(topology.interests.matches(identity).count(), 2);
        let other = participant(4);
        topology
            .interests
            .set_owned(room(1), other, 1, identity.publication_id, true);
        topology
            .interests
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
            topology
                .interests
                .active_subscribers(identity)
                .collect::<Vec<_>>(),
            vec![Subscriber::Joined(EndpointKey {
                room: room(1),
                participant: other,
            })]
        );
        topology.unpublish(identity).unwrap();
        assert!(
            topology
                .interests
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
        let mut topology = Fixture::default();
        let subscriber = participant(3);
        let identity = topology
            .publish(track(TrackKind::Video, 1, 1, "video"))
            .unwrap();
        let _ = topology.interests.subscribe(
            room(1),
            subscriber,
            TrackSelector::video(),
            SelectionPolicy::Allocated,
        );

        assert_eq!(
            topology.interests.candidate_subscribers(identity).count(),
            1
        );
        assert_eq!(topology.interests.active_subscribers(identity).count(), 0);
        assert!(topology.interests.activate(
            identity,
            EndpointKey {
                room: identity.room_id,
                participant: subscriber
            }
        ));
        assert_eq!(topology.interests.active_subscribers(identity).count(), 1);
        assert!(!topology.interests.activate(
            identity,
            EndpointKey {
                room: identity.room_id,
                participant: subscriber
            }
        ));
        assert!(topology.interests.deactivate(
            identity,
            EndpointKey {
                room: identity.room_id,
                participant: subscriber
            }
        ));
        assert_eq!(topology.interests.active_subscribers(identity).count(), 0);
    }

    #[test]
    fn withdrawal_reports_only_the_connection_membership_across_scopes() {
        let mut topology = Fixture::default();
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
            assert!(topology.interests.set_owned_scoped(
                source.room_id,
                receiver,
                1,
                source.publication_id,
                true
            ));
        }
        assert!(topology.interests.set_owned_scoped(
            first.room_id,
            receiver,
            2,
            first.publication_id,
            true
        ));
        assert!(topology.interests.set_owned_scoped(
            first.room_id,
            successor,
            1,
            first.publication_id,
            true
        ));
        assert!(topology.interests.set_owned_scoped(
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
            topology
                .interests
                .active_subscribers(first)
                .collect::<Vec<_>>(),
            [successor]
        );
        assert_eq!(topology.interests.active_subscribers(second).count(), 0);
        assert_eq!(
            topology
                .interests
                .active_subscribers(unrelated)
                .collect::<Vec<_>>(),
            [successor]
        );
        topology.remove_subscriber(receiver, |_| panic!("withdrawal was already applied"));
    }

    #[test]
    fn removing_a_participant_removes_its_subscriptions_and_tracks() {
        let mut topology = Fixture::default();
        let owner = participant(1);
        let identity = topology
            .publish(track(TrackKind::Data, 1, 1, "data"))
            .unwrap();
        let _ = topology.interests.subscribe(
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
        assert_eq!(topology.interests.matches(identity).count(), 0);
    }
}
