use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
};

use pulsebeam_fabric::source_selection;
use pulsebeam_runtime::time::Instant;
use vstd::prelude::*;

use crate::{
    control::{
        fabric_bindings::{
            AdmittedPublication, AuthorizedGrantee, FabricBindings, PublicationDemandChanges,
            WanTransitLease,
        },
        fabric_interests::FabricInterests,
        permissions::{ResourcePermissions, SubscriptionSelector},
        registry::RoomRegistry,
        topology::{NamedTrack, PublicationCatalog, Subscriber, TrackAncestry},
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey},
    id::ShardId,
    participant::ParticipantEffect,
    route::fabric::{RtpSourceEncoding, local::Emission},
    shard_update::PublicationSource,
    track::{Track, TrackFilter, TrackSelector},
};

verus! {
fn succeeding_generation(current: u64) -> (next: Option<u64>)
    ensures
        next.is_none() == (current == u64::MAX),
        next.is_some() ==> next.unwrap() as int == current as int + 1,
{
    current.checked_add(1)
}
} // verus!

const SELECTOR_SCAN_BUDGET: NonZeroUsize = NonZeroUsize::new(32).unwrap();

pub(super) struct SelectorPage {
    pub(super) sources: Vec<(NamedTrack, PublicationKey)>,
    pub(super) next: Option<NamedTrack>,
    pub(super) empty_confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BoundParticipantLocation {
    shard: ShardId,
    participant: ParticipantId,
    connection: ConnectionId,
}

impl BoundParticipantLocation {
    fn in_room(
        registry: &RoomRegistry,
        participant: &ParticipantId,
        room: ProjectRoomKey,
    ) -> Option<Self> {
        let meta = registry.get_endpoint(EndpointKey {
            room,
            participant: *participant,
        })?;
        Self::new(*participant, meta)
    }

    fn new(participant: ParticipantId, meta: &super::registry::ParticipantMeta) -> Option<Self> {
        meta.materialized.then_some(Self {
            shard: meta.shard_id,
            participant,
            connection: meta.connection_id,
        })
    }

    fn for_subscriber(registry: &RoomRegistry, subscriber: Subscriber) -> Option<Self> {
        match subscriber {
            Subscriber::Joined(endpoint) => {
                Self::in_room(registry, &endpoint.participant, endpoint.room)
            }
            Subscriber::Connection(connection) => {
                let (participant, meta) = registry.get_connection(connection)?;
                Self::new(participant, meta)
            }
        }
    }
}

pub(super) struct ParticipantSignal {
    pub shard: ShardId,
    pub connection: ConnectionId,
    #[cfg(test)]
    pub participant: ParticipantId,
    pub effect: ParticipantEffect,
}

pub(crate) struct TrackLifecycleOutcome {
    pub(crate) generation: u64,
    pub(super) signals: Vec<ParticipantSignal>,
    pub(super) demand: PublicationDemandChanges,
}

impl TrackLifecycleOutcome {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            signals: Vec::new(),
            demand: PublicationDemandChanges::default(),
        }
    }

    pub(super) fn affected_shards(&self) -> impl Iterator<Item = ShardId> + '_ {
        self.signals
            .iter()
            .map(|signal| signal.shard)
            .chain(self.demand.affected_shards())
    }

    fn participant(&mut self, location: BoundParticipantLocation, effect: ParticipantEffect) {
        self.signals.push(ParticipantSignal {
            shard: location.shard,
            connection: location.connection,
            #[cfg(test)]
            participant: location.participant,
            effect,
        });
    }
}

#[derive(Clone, Copy)]
struct LocalRtpSource {
    encoding: RtpSourceEncoding,
    incarnation: std::num::NonZeroU64,
    emission: Emission,
}

pub(super) struct RoutedIngressDemand {
    pub track: Track,
    pub peer: pulsebeam_link::NetworkId,
    pub receivers: HashSet<ConnectionId>,
    pub transit: Option<ShardId>,
}

#[derive(Clone, Copy)]
pub(super) struct RoutedIngressResidence {
    pub endpoint: EndpointKey,
    pub source: PublicationSource,
    pub peer: pulsebeam_link::NetworkId,
}

#[derive(PartialEq, Eq)]
struct RoutedIngress {
    // Absent when this branch borrows an independently owned ingress track.
    receivers: Option<HashSet<ConnectionId>>,
    transit: Option<ShardId>,
}

fn same_ingress_track(existing: &Track, offered: &Track) -> bool {
    existing.meta().connection_id == offered.meta().connection_id
        && existing.fabric_data_source() == offered.fabric_data_source()
        && super::native::track_descriptor(offered).is_some_and(|descriptor| {
            super::native::track_descriptor(existing).as_ref() == Some(&descriptor)
        })
}

pub(crate) struct TrackLifecycle {
    catalog: PublicationCatalog,
    pub(super) interests: FabricInterests,
    ingress: HashMap<TrackAncestry, pulsebeam_link::NetworkId>,
    routed_ingress: HashMap<TrackAncestry, RoutedIngress>,
    local_rtp_sources: HashMap<
        TrackAncestry,
        arrayvec::ArrayVec<LocalRtpSource, { crate::track::MAX_SIMULCAST_LAYERS }>,
    >,
    distribution: FabricBindings,
    // Removal effects still need the applied endpoint after its subscription is gone.
    locations: HashMap<TrackAncestry, HashMap<Subscriber, BoundParticipantLocation>>,
    generation: u64,
}

impl TrackLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            catalog: PublicationCatalog::default(),
            interests: FabricInterests::default(),
            ingress: HashMap::new(),
            routed_ingress: HashMap::new(),
            local_rtp_sources: HashMap::new(),
            distribution: FabricBindings::default(),
            locations: HashMap::new(),
            generation: 0,
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "generation exhaustion is fatal because update order must stay monotonic"
    )]
    pub(crate) fn next_generation(&mut self) -> u64 {
        self.generation =
            succeeding_generation(self.generation).expect("track lifecycle generation exhausted");
        self.generation
    }

    fn register_source(&mut self, track: Track) -> Option<TrackAncestry> {
        self.interests
            .publish(&track)
            .then(|| self.catalog.publish(track))
    }

    fn unregister_source(&mut self, identity: TrackAncestry) -> Option<Track> {
        let removed = self.catalog.unpublish(identity)?;
        self.interests.unpublish(&removed);
        Some(removed)
    }

    fn matching_tracks(&self, room: ProjectRoomKey, selector: &TrackFilter) -> Vec<TrackAncestry> {
        self.interests
            .matching_sources(room, selector)
            .into_iter()
            .filter_map(|source| {
                self.catalog
                    .source(room, source)
                    .map(TrackAncestry::from_track)
            })
            .collect()
    }

    pub(crate) fn publish(
        &mut self,
        track: Track,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let meta = track.meta();
        Self::bound_publisher(meta, registry)?;
        let connection = meta.connection_id;
        let identity = self.register_source(track)?;
        crate::log::publication_event(
            identity.room_id.project,
            connection,
            identity.publication_id,
            None,
        );
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn set_local_rtp_source(
        &mut self,
        meta: &crate::track::TrackMeta,
        encoding: RtpSourceEncoding,
        incarnation: std::num::NonZeroU64,
        emission: Emission,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        use crate::entity::TrackKind;
        use pulsebeam_core::fabric::Profile;
        let identity = TrackAncestry {
            room_id: meta.room,
            publisher: meta.origin,
            publication_id: meta.id,
        };
        let track = self.catalog.track(identity)?;
        let compatible = match track.kind() {
            TrackKind::Audio => emission.profile() == Profile::Opus,
            TrackKind::Video => emission.profile().is_video(),
            TrackKind::Data => false,
        };
        if track.meta().connection_id != meta.connection_id
            || self.ingress.contains_key(&identity)
            || !compatible
        {
            return None;
        }
        if track.kind() == TrackKind::Video
            && !track.layers().iter().any(|layer| {
                layer.encoding.matches(encoding.primary, encoding.rid) && layer.rid == encoding.rid
            })
        {
            return None;
        }
        let sources = self.local_rtp_sources.entry(identity).or_default();
        if (track.kind() == TrackKind::Audio && !sources.is_empty())
            || sources.iter().any(|source| {
                source.encoding.primary == encoding.primary || source.incarnation == incarnation
            })
        {
            return None;
        }
        sources
            .try_push(LocalRtpSource {
                encoding,
                incarnation,
                emission,
            })
            .ok()?;
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn publish_ingress(
        &mut self,
        track: Track,
        peer: pulsebeam_link::NetworkId,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry::from_track(&track);
        if let Some(routed) = self.routed_ingress.get_mut(&identity)
            && routed.receivers.is_some()
            && self.ingress.get(&identity) == Some(&peer)
            && self
                .catalog
                .track(identity)
                .is_some_and(|existing| same_ingress_track(existing, &track))
        {
            routed.receivers = None;
        } else {
            self.register_source(track)?;
            self.ingress.insert(identity, peer);
        }
        Some(self.reconcile(identity, registry, now))
    }

    /// Transit keeps ingress resident without making it visible to participants.
    pub(super) fn apply_routed_ingress_demand(
        &mut self,
        demand: RoutedIngressDemand,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let RoutedIngressDemand {
            track,
            peer,
            receivers,
            transit,
        } = demand;
        let identity = TrackAncestry::from_track(&track);
        let residence = RoutedIngressResidence {
            endpoint: EndpointKey {
                room: identity.room_id,
                participant: identity.publisher,
            },
            source: PublicationSource::from(&track),
            peer,
        };
        if registry.get_endpoint(residence.endpoint).is_some()
            || (receivers.is_empty() && transit.is_none())
        {
            return self.withdraw_routed_ingress(residence, registry, now);
        }
        let scoped = if let Some(existing) = self.catalog.track(identity) {
            if self.ingress.get(&identity) != Some(&peer) || !same_ingress_track(existing, &track) {
                return None;
            }
            self.routed_ingress
                .get(&identity)
                .is_some_and(|routed| routed.receivers.is_some())
        } else {
            self.register_source(track)?;
            self.ingress.insert(identity, peer);
            true
        };
        let desired = RoutedIngress {
            receivers: scoped.then_some(receivers),
            transit,
        };
        if self.routed_ingress.get(&identity) == Some(&desired) {
            return None;
        }
        self.routed_ingress.insert(identity, desired);
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn has_routed_ingress(&self, residence: RoutedIngressResidence) -> bool {
        self.routed_ingress_identity(residence).is_some()
    }

    fn routed_ingress_identity(&self, residence: RoutedIngressResidence) -> Option<TrackAncestry> {
        let identity = TrackAncestry {
            room_id: residence.endpoint.room,
            publisher: residence.endpoint.participant,
            publication_id: residence.source.publication,
        };
        (self.routed_ingress.contains_key(&identity)
            && self.ingress.get(&identity) == Some(&residence.peer)
            && self
                .catalog
                .track(identity)
                .is_some_and(|track| PublicationSource::from(track) == residence.source))
        .then_some(identity)
    }

    pub(super) fn withdraw_routed_ingress(
        &mut self,
        residence: RoutedIngressResidence,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = self.routed_ingress_identity(residence)?;
        let routed = self.routed_ingress.remove(&identity)?;
        if routed.receivers.is_some() {
            self.unpublish(
                residence.endpoint,
                residence.source.publication,
                registry,
                now,
            )
        } else {
            Some(self.reconcile(identity, registry, now))
        }
    }

    pub(super) fn uses_routed_receive(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> bool {
        self.catalog.source(room, publication).is_some_and(|track| {
            self.routed_ingress
                .contains_key(&TrackAncestry::from_track(track))
        })
    }

    fn routed_visible(&self, identity: TrackAncestry, subscriber: Option<ConnectionId>) -> bool {
        Self::route_allows(self.routed_ingress.get(&identity), subscriber)
    }

    fn route_allows(routed: Option<&RoutedIngress>, subscriber: Option<ConnectionId>) -> bool {
        routed
            .and_then(|routed| routed.receivers.as_ref())
            .is_none_or(|receivers| {
                subscriber.is_some_and(|connection| receivers.contains(&connection))
            })
    }

    fn transit_shard(&self, identity: TrackAncestry) -> Option<ShardId> {
        self.routed_ingress
            .get(&identity)
            .and_then(|routed| routed.transit)
            .or_else(|| {
                self.distribution.transit_shard(WanTransitLease {
                    room: identity.room_id,
                    source: PublicationSource::from(self.catalog.track(identity)?),
                    upstream: *self.ingress.get(&identity)?,
                })
            })
    }

    pub(super) fn apply_wan_transit_lease(
        &mut self,
        lease: WanTransitLease,
        shard: Option<ShardId>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let track = self.catalog.source(lease.room, lease.source.publication)?;
        let identity = TrackAncestry::from_track(track);
        if PublicationSource::from(track) != lease.source
            || self.routed_ingress.contains_key(&identity)
            || self.ingress.get(&identity) != Some(&lease.upstream)
            || !self.distribution.set_transit(
                lease,
                shard,
                super::controller::peer_ownership::relay::LIMIT,
            )
        {
            return None;
        }
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn wan_transit_demands(&self) -> impl Iterator<Item = WanTransitLease> + '_ {
        self.distribution.transit_leases()
    }

    pub(super) fn ingress_sources(
        &self,
        endpoint: EndpointKey,
    ) -> impl Iterator<Item = (&Track, pulsebeam_link::NetworkId)> {
        self.interests
            .published_by(endpoint)
            .filter_map(move |source| self.catalog.source(endpoint.room, source))
            .filter_map(move |track| {
                let identity = TrackAncestry::from_track(track);
                if self
                    .routed_ingress
                    .get(&identity)
                    .is_some_and(|routed| routed.receivers.is_some())
                {
                    return None;
                }
                Some((track, *self.ingress.get(&identity)?))
            })
    }

    pub(super) fn ingress_peer(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Option<pulsebeam_link::NetworkId> {
        let track = self.catalog.source(room, publication)?;
        self.ingress.get(&TrackAncestry::from_track(track)).copied()
    }

    pub(crate) fn unpublish(
        &mut self,
        endpoint: EndpointKey,
        publication_id: PublicationKey,
        registry: &RoomRegistry,
        _now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry {
            room_id: endpoint.room,
            publisher: endpoint.participant,
            publication_id,
        };

        if !self.catalog.contains(identity) {
            return None;
        }

        let mut outcome = TrackLifecycleOutcome::new(self.next_generation());
        self.stage_track_removal(identity, registry, &mut outcome);

        self.local_rtp_sources.remove(&identity);
        self.routed_ingress.remove(&identity);
        let removed = self.unregister_source(identity);
        debug_assert!(
            removed.is_some(),
            "published track disappeared during unpublish"
        );
        if self.ingress.remove(&identity).is_none()
            && let Some(track) = removed
        {
            let meta = track.meta();
            crate::log::publication_event(
                meta.room.project,
                meta.connection_id,
                meta.id,
                Some("unpublished"),
            );
        }
        Some(outcome)
    }

    pub(crate) fn activate(
        &mut self,
        room_id: ProjectRoomKey,
        publisher: ParticipantId,
        publication_id: PublicationKey,
        subscriber: impl Into<Subscriber>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> TrackLifecycleOutcome {
        let identity = TrackAncestry {
            room_id,
            publisher,
            publication_id,
        };
        if self.catalog.contains(identity) {
            self.interests.activate(identity, subscriber);
        }
        self.reconcile(identity, registry, now)
    }

    pub(crate) fn deactivate(
        &mut self,
        room_id: ProjectRoomKey,
        publisher: ParticipantId,
        publication_id: PublicationKey,
        subscriber: impl Into<Subscriber>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> TrackLifecycleOutcome {
        let identity = TrackAncestry {
            room_id,
            publisher,
            publication_id,
        };
        if self.catalog.contains(identity) {
            self.interests.deactivate(identity, subscriber);
        }
        self.reconcile(identity, registry, now)
    }

    #[cfg(test)]
    pub(crate) fn subscribe(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
        selection: crate::track::SelectionPolicy,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        let identities = self.matching_tracks(room_id, &selector.0);
        let _ = self
            .interests
            .subscribe(room_id, subscriber, selector, selection);
        self.reconcile_all(identities, registry, now)
    }

    #[cfg(test)]
    pub(crate) fn unsubscribe(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        let identities = self.matching_tracks(room_id, &selector.0);
        if self
            .interests
            .remove_matching(room_id, subscriber, selector)
            .is_none()
        {
            return Vec::new();
        }
        self.reconcile_all(identities, registry, now)
    }

    pub(super) fn catalog_version(&self) -> u64 {
        self.catalog.catalog_version()
    }

    pub(super) fn enabled_exact_subscribers(
        &self,
        track: &Track,
    ) -> impl Iterator<Item = ConnectionId> + '_ {
        self.interests
            .enabled_exact_subscribers(track.meta().room, track.id())
    }

    pub(super) fn has_local_subscriber(&self, room: ProjectRoomKey) -> bool {
        self.interests.has_local_subscriber(room)
    }

    pub(super) fn room_catalog_version(&self, room: ProjectRoomKey) -> u64 {
        self.catalog.room_catalog_version(room)
    }

    pub(super) fn publisher_sources(
        &self,
        room: ProjectRoomKey,
        publisher: ParticipantId,
        connection: ConnectionId,
    ) -> impl Iterator<Item = &Track> {
        self.catalog.publisher_sources(room, publisher, connection)
    }

    #[cfg(test)]
    pub(super) fn sources_in_room(&self, room_id: ProjectRoomKey) -> impl Iterator<Item = &Track> {
        self.catalog.sources_in_room(room_id)
    }

    pub(super) fn source_exact(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Option<&Track> {
        self.catalog.source(room, publication)
    }

    pub(crate) fn network_source(
        &self,
        room_id: ProjectRoomKey,
        track: PublicationKey,
        registry: &RoomRegistry,
    ) -> Option<ShardId> {
        let source = self.catalog.source(room_id, track)?;
        if self
            .ingress
            .contains_key(&TrackAncestry::from_track(source))
        {
            return None;
        }
        Some(Self::bound_publisher(source.meta(), registry)?.shard_id)
    }

    pub(super) fn worker_destinations(
        &self,
        room: ProjectRoomKey,
        source: PublicationSource,
    ) -> impl Iterator<Item = ShardId> + '_ {
        self.distribution.worker_destinations(room, source)
    }

    pub(super) fn worker_media_offers(
        &self,
        room: ProjectRoomKey,
        source: PublicationSource,
        registry: &RoomRegistry,
    ) -> Option<(ShardId, super::fabric_workers::MediaOffers)> {
        use super::fabric_workers::{MediaOffer, MediaOffers, MediaPolicy};
        let track = self.source_exact(room, source.publication)?;
        let identity = TrackAncestry::from_track(track);
        if PublicationSource::from(track) != source || self.ingress.contains_key(&identity) {
            return None;
        }
        let shard = Self::bound_publisher(track.meta(), registry)?.shard_id;
        let mut offers = MediaOffers::new();
        match track {
            Track::Data(data) => {
                if let Some(incarnation) = data.fabric_source {
                    offers.push(MediaOffer {
                        incarnation,
                        encoding: None,
                        emission: Emission::data(data.record_dd),
                        policy: match data.lane {
                            crate::track::DataLane::Ordered => MediaPolicy::Ordered,
                            _ => MediaPolicy::Unsequenced,
                        },
                    });
                }
            }
            Track::Audio(_) | Track::Video(_) => {
                offers.extend(
                    self.local_rtp_sources
                        .get(&identity)
                        .into_iter()
                        .flatten()
                        .map(|rtp| MediaOffer {
                            incarnation: rtp.incarnation,
                            encoding: Some(rtp.encoding),
                            emission: rtp.emission,
                            policy: MediaPolicy::Rtp,
                        }),
                );
            }
        }
        Some((shard, offers))
    }

    pub(super) fn network_publisher_anchor(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        registry: &RoomRegistry,
    ) -> Option<(ShardId, crate::shard_update::PublisherAnchor)> {
        let shard = self.network_source(room, publication, registry)?;
        let track = self.source_exact(room, publication)?;
        let (incarnation, emission) = match track {
            Track::Data(data) => (data.fabric_source?, Emission::data(data.record_dd)),
            Track::Audio(_) | Track::Video(_) => {
                let [source] = self
                    .local_rtp_sources
                    .get(&TrackAncestry::from_track(track))?
                    .as_slice()
                else {
                    return None;
                };
                if !source.emission.supports_wan_rtp()
                    || source.emission.profile().is_video() != matches!(track, Track::Video(_))
                {
                    return None;
                }
                (source.incarnation, source.emission)
            }
        };
        Some((
            shard,
            crate::shard_update::PublisherAnchor {
                publication,
                connection: track.meta().connection_id,
                incarnation,
                emission,
            },
        ))
    }

    pub(crate) fn source_by_address<'a>(
        &'a self,
        source_room: ProjectRoomKey,
        subscriber: ConnectionId,
        address: &pulsebeam_proto::state::LogicalSourceAddress,
        registry: &'a RoomRegistry,
    ) -> Option<&'a Track> {
        let kind = crate::control::native::track_kind(address.kind)?;
        let publisher = ParticipantId::new(&address.participant_id).ok()?;
        let track_id = crate::entity::TrackId::new(&address.track_id).ok()?;
        self.resolve_named_source(source_room, subscriber, publisher, kind, track_id, registry)
    }

    /// `None` rejects the scope. A page with a cursor may be empty: denied,
    /// stale, and ambiguous names consume scan budget just like live matches.
    pub(super) fn scan_selector(
        &self,
        subscriber: ConnectionId,
        permissions: &ResourcePermissions,
        selector: SubscriptionSelector,
        after: Option<NamedTrack>,
        registry: &RoomRegistry,
    ) -> Option<SelectorPage> {
        let (_, receiver) = registry.get_connection(subscriber)?;
        let project = receiver.scope.project;
        if !receiver.materialized || !permissions.admits_selector(project, selector) {
            return None;
        }
        let mut sources = Vec::new();
        let next = self.interests.scan_named_sources(
            project,
            selector,
            after,
            SELECTOR_SCAN_BUDGET,
            |name| {
                let room = ProjectRoomKey {
                    project,
                    room: name.room,
                };
                if permissions.allows_selector_match(
                    project,
                    selector,
                    room,
                    name.participant,
                    name.kind,
                    name.track,
                ) && let Some(source) = self.resolve_named_source(
                    room,
                    subscriber,
                    name.participant,
                    name.kind,
                    name.track,
                    registry,
                ) {
                    sources.push((name, source.id()));
                }
            },
        );
        Some(SelectorPage {
            sources,
            next,
            empty_confirmed: true,
        })
    }

    pub(super) fn scan_owned_subscribe_scope(
        &self,
        project: crate::entity::ProjectId,
        scope: &pulsebeam_core::auth::grants::SubscribeScope,
        after: Option<NamedTrack>,
        registry: &RoomRegistry,
    ) -> (
        Option<(
            ProjectRoomKey,
            ShardId,
            crate::shard_update::PublisherAnchor,
        )>,
        Option<NamedTrack>,
        bool,
    ) {
        use super::permissions::{Component, grant_kind};
        let mut matched = None;
        let mut empty = true;
        let mut last = None;
        let next = self.interests.scan_named_sources(
            project,
            SubscriptionSelector {
                project: Component::Literal(project),
                room: Component::Any,
                participant: Component::Any,
                kind: Component::Any,
                track: Component::Any,
            },
            after,
            SELECTOR_SCAN_BUDGET,
            |name| {
                last = Some(name);
                if matched.is_some()
                    || !scope.allows(
                        name.room.as_str(),
                        name.participant.as_str(),
                        grant_kind(name.kind),
                        name.track.as_str(),
                    )
                {
                    return;
                }
                let room = ProjectRoomKey {
                    project,
                    room: name.room,
                };
                let endpoint = EndpointKey {
                    room,
                    participant: name.participant,
                };
                let Some(track) =
                    self.current_named_source(endpoint, name.kind, name.track, registry)
                else {
                    return;
                };
                empty = false;
                if let Some((shard, anchor)) =
                    self.network_publisher_anchor(room, track.id(), registry)
                {
                    matched = Some(((room, shard, anchor), name));
                }
            },
        );
        match matched {
            Some((source, name)) => (
                Some(source),
                (last != Some(name) || next.is_some()).then_some(name),
                false,
            ),
            None => (None, next, empty),
        }
    }

    fn resolve_named_source<'a>(
        &'a self,
        room: ProjectRoomKey,
        subscriber: ConnectionId,
        publisher: ParticipantId,
        kind: crate::entity::TrackKind,
        track_id: crate::entity::TrackId,
        registry: &'a RoomRegistry,
    ) -> Option<&'a Track> {
        let endpoint = EndpointKey {
            room,
            participant: publisher,
        };
        let track = self.named_source(
            endpoint,
            kind,
            track_id,
            registry.get_endpoint(endpoint),
            Some(subscriber),
        )?;
        self.source_for_connection(room, subscriber, track.id(), registry)
    }

    pub(super) fn current_named_source(
        &self,
        endpoint: EndpointKey,
        kind: crate::entity::TrackKind,
        track_id: crate::entity::TrackId,
        registry: &RoomRegistry,
    ) -> Option<&Track> {
        self.named_source(
            endpoint,
            kind,
            track_id,
            Some(registry.get_endpoint(endpoint)?),
            None,
        )
    }

    fn named_source(
        &self,
        endpoint: EndpointKey,
        kind: crate::entity::TrackKind,
        track_id: crate::entity::TrackId,
        local: Option<&super::registry::ParticipantMeta>,
        subscriber: Option<ConnectionId>,
    ) -> Option<&Track> {
        let name = NamedTrack {
            room: endpoint.room.room,
            participant: endpoint.participant,
            kind,
            track: track_id,
        };
        self.interests
            .select_named(endpoint.room.project, name, |id| {
                let track = self.catalog.source(endpoint.room, id)?;
                let identity = TrackAncestry::from_track(track);
                let routed = self.ingress.contains_key(&identity);
                let scope = match local {
                    Some(local) => source_selection::Scope::Local {
                        materialized: local.materialized,
                        current_connection: track.meta().connection_id == local.connection_id,
                    },
                    None => source_selection::Scope::Remote {
                        visible: self.routed_visible(identity, subscriber),
                    },
                };
                Some((track, routed, scope))
            })
    }

    pub(crate) fn source_for_connection(
        &self,
        source_room: ProjectRoomKey,
        subscriber: ConnectionId,
        track: PublicationKey,
        registry: &RoomRegistry,
    ) -> Option<&Track> {
        let (_, receiver) = registry.get_connection(subscriber)?;
        if !receiver.materialized || source_room.project != receiver.scope.project {
            return None;
        }
        let source = self.catalog.source(source_room, track)?;
        let meta = source.meta();
        if meta.connection_id == subscriber {
            return None;
        }
        let identity = TrackAncestry::from_track(source);
        if self.ingress.contains_key(&identity) {
            if !self.routed_visible(identity, Some(subscriber)) {
                return None;
            }
            return registry
                .get_endpoint(EndpointKey {
                    room: source_room,
                    participant: meta.origin,
                })
                .is_none()
                .then_some(source);
        }
        Self::bound_publisher(meta, registry)?;
        Some(source)
    }

    #[cfg(test)]
    fn source(
        &self,
        subscriber_room: ProjectRoomKey,
        source_room: ProjectRoomKey,
        subscriber: ParticipantId,
        track: PublicationKey,
        registry: &RoomRegistry,
    ) -> Option<&Track> {
        let receiver = registry.get_endpoint(EndpointKey {
            room: subscriber_room,
            participant: subscriber,
        })?;
        self.source_for_connection(source_room, receiver.connection_id, track, registry)
    }

    pub(crate) fn set_owned_subscription(
        &mut self,
        connection: ConnectionId,
        request: super::topology::OwnedSubscription,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        let Some(meta) = registry.get_incarnation(request.subscriber, connection) else {
            return Vec::new();
        };
        if self
            .source_for_connection(request.source_room, connection, request.track, registry)
            .is_none()
        {
            return Vec::new();
        }
        let identities =
            self.matching_tracks(request.source_room, &TrackSelector::track(request.track).0);
        if !self.interests.set_owned_scoped(
            request.source_room,
            Subscriber::Connection(connection),
            request.reference,
            request.track,
            request.enabled,
        ) {
            return Vec::new();
        }
        if meta.profile == super::controller::SignalingProtocol::Whep {
            let scope = (meta.scope.project, connection);
            let kind = request.track.kind();
            crate::log::subscription_event(
                scope,
                request.reference,
                kind,
                "subscription_admitted",
                None,
                None,
            );
            crate::log::subscription_event(
                scope,
                request.reference,
                kind,
                "subscription_bound",
                Some(request.track.publication_id()),
                None,
            );
        }
        self.reconcile_all(identities, registry, now)
    }

    pub(crate) fn unsubscribe_owned(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: impl Into<Subscriber>,
        reference: u64,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        let Some(subscription) = self.interests.remove_owned(room_id, subscriber, reference) else {
            return Vec::new();
        };
        let identities = self.matching_tracks(room_id, &subscription.selector);
        self.reconcile_all(identities, registry, now)
    }

    #[cfg(test)]
    fn remove_participant(
        &mut self,
        endpoint: EndpointKey,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        let connection = registry
            .get_endpoint(endpoint)
            .map(|meta| meta.connection_id);
        self.remove_owner(Some(endpoint), connection, registry, now)
    }

    pub(crate) fn remove_connection(
        &mut self,
        endpoint: Option<EndpointKey>,
        connection: ConnectionId,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        self.remove_owner(endpoint, Some(connection), registry, now)
    }

    fn remove_owner(
        &mut self,
        endpoint: Option<EndpointKey>,
        connection: Option<ConnectionId>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        let catalog = &self.catalog;
        let retiring = endpoint
            .zip(connection)
            .into_iter()
            .flat_map(|(endpoint, connection)| {
                catalog.publisher_sources(endpoint.room, endpoint.participant, connection)
            })
            .map(TrackAncestry::from_track)
            .filter(|identity| !self.ingress.contains_key(identity))
            .collect::<Vec<_>>();

        let mut outcomes = Vec::new();
        if !retiring.is_empty() {
            let mut outcome = TrackLifecycleOutcome::new(self.next_generation());
            for identity in retiring.iter().copied() {
                self.stage_track_removal(identity, registry, &mut outcome);
            }
            outcomes.push(outcome);
        }

        let mut affected = HashSet::new();
        let catalog = &self.catalog;
        for subscriber in endpoint
            .map(Subscriber::Joined)
            .into_iter()
            .chain(connection.map(Subscriber::Connection))
        {
            self.interests
                .remove_subscriber(subscriber, |room, publication| {
                    if let Some(track) = catalog.source(room, publication) {
                        affected.insert(TrackAncestry::from_track(track));
                    }
                });
        }

        for identity in retiring {
            self.local_rtp_sources.remove(&identity);
            let removed = self.unregister_source(identity);
            debug_assert!(removed.is_some());
            if let Some(track) = removed {
                let meta = track.meta();
                crate::log::publication_event(
                    meta.room.project,
                    meta.connection_id,
                    meta.id,
                    Some("connection_ended"),
                );
            }
        }

        affected.retain(|identity| self.catalog.contains(*identity));
        outcomes.extend(self.reconcile_all(affected, registry, now));
        outcomes
    }

    fn reconcile_all(
        &mut self,
        identities: impl IntoIterator<Item = TrackAncestry>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Vec<TrackLifecycleOutcome> {
        identities
            .into_iter()
            .map(|identity| self.reconcile(identity, registry, now))
            .collect()
    }

    pub(super) fn reconcile(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        _now: Instant,
    ) -> TrackLifecycleOutcome {
        let mut outcome = TrackLifecycleOutcome::new(self.next_generation());
        let Some(track) = self.catalog.track(identity) else {
            return outcome;
        };
        let source = PublicationSource::from(track);
        let ingress = self.ingress.get(&identity).copied();
        let origin = self.local_origin(identity, registry);
        if ingress.is_none() {
            outcome.demand.local_source = Some((identity.room_id, source));
            if origin.is_none() {
                return outcome;
            }
        }
        let routed = self.routed_ingress.get(&identity);
        let transit = self.transit_shard(identity).filter(|_| origin.is_none());
        let publisher = registry.get_endpoint(EndpointKey {
            room: identity.room_id,
            participant: identity.publisher,
        });
        let (published, candidates) = self.distribution.reconcile(
            identity,
            AdmittedPublication {
                room: identity.room_id,
                source,
                ingress,
                origin: origin.map(|origin| origin.shard),
                feedback: track.requires_reverse_route(),
                transit,
            },
            &self.interests,
            |subscriber| {
                Self::authorize_grantee(
                    track,
                    origin.is_some(),
                    routed,
                    publisher,
                    subscriber,
                    registry,
                )
            },
            &mut outcome.demand,
        );
        self.stage_participant_transitions(identity, track, &candidates, registry, &mut outcome);
        if published && let Some(origin) = origin {
            outcome.participant(
                origin,
                ParticipantEffect::TrackPublished {
                    publication_id: identity.publication_id,
                },
            );
        }
        self.locations.insert(identity, candidates);
        outcome
    }

    fn bound_publisher<'a>(
        meta: &crate::track::TrackMeta,
        registry: &'a RoomRegistry,
    ) -> Option<&'a super::registry::ParticipantMeta> {
        registry
            .get_incarnation(meta.origin, meta.connection_id)
            .filter(|publisher| {
                publisher.materialized && publisher.scope.joined_room() == Some(meta.room)
            })
    }

    fn local_origin(
        &self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
    ) -> Option<BoundParticipantLocation> {
        if self.ingress.contains_key(&identity) {
            return None;
        }
        let track = self.catalog.track(identity)?;
        BoundParticipantLocation::new(
            identity.publisher,
            Self::bound_publisher(track.meta(), registry)?,
        )
    }

    fn authorize_grantee(
        track: &Track,
        local: bool,
        routed: Option<&RoutedIngress>,
        publisher: Option<&super::registry::ParticipantMeta>,
        subscriber: Subscriber,
        registry: &RoomRegistry,
    ) -> Option<AuthorizedGrantee<BoundParticipantLocation>> {
        let source = track.meta();
        let location = BoundParticipantLocation::for_subscriber(registry, subscriber)?;
        if !local && publisher.is_some() || !Self::route_allows(routed, Some(location.connection)) {
            return None;
        }
        let meta = registry.get_incarnation(location.participant, location.connection)?;
        if meta.scope.project != source.room.project {
            return None;
        }
        let allowed = meta.authorization.as_ref().map_or_else(
            || local && meta.profile == super::controller::SignalingProtocol::State,
            |lease| {
                use pulsebeam_core::auth::grants::Action;
                let publisher_name = Some(source.origin.as_str());
                if meta.scope.joined_room() == Some(source.room) {
                    lease
                        .permissions()
                        .allows_source(Action::Subscribe, publisher_name, track)
                } else {
                    (!local || publisher.is_some_and(|source| source.authorization.is_some()))
                        && lease.permissions().allows_source_at_room(
                            Action::Subscribe,
                            source.room.room.as_str(),
                            publisher_name,
                            track,
                        )
                }
            },
        );
        allowed.then_some(AuthorizedGrantee {
            connection: location.connection,
            owner: location.shard,
            projection: location,
        })
    }

    fn stage_participant_transitions(
        &self,
        identity: TrackAncestry,
        track: &Track,
        candidates: &HashMap<Subscriber, BoundParticipantLocation>,
        registry: &RoomRegistry,
        outcome: &mut TrackLifecycleOutcome,
    ) {
        let previous = self.locations.get(&identity);
        let mut removed_candidates = previous
            .into_iter()
            .flatten()
            .filter(|&(subscriber, location)| candidates.get(subscriber) != Some(location))
            .map(|(&subscriber, _)| subscriber)
            .collect::<Vec<_>>();
        removed_candidates.sort();
        for participant in removed_candidates {
            Self::stage_track_effect(
                previous.and_then(|locations| locations.get(&participant)),
                registry,
                outcome,
                ParticipantEffect::TrackCandidateRemoved {
                    publication_id: identity.publication_id,
                    reason: crate::participant::effect::TrackRemoval::Withdrawn,
                },
            );
        }

        // Establish candidate state before activating it.
        let mut added_candidates = candidates
            .iter()
            .filter(|&(subscriber, location)| {
                previous.and_then(|known| known.get(subscriber)) != Some(location)
            })
            .map(|(&subscriber, _)| subscriber)
            .collect::<Vec<_>>();
        added_candidates.sort();
        for participant in added_candidates {
            Self::stage_track_effect(
                candidates.get(&participant),
                registry,
                outcome,
                ParticipantEffect::TrackCandidateAdded {
                    track: Box::new(track.clone()),
                },
            );
        }
    }

    fn stage_track_effect(
        location: Option<&BoundParticipantLocation>,
        registry: &RoomRegistry,
        outcome: &mut TrackLifecycleOutcome,
        effect: ParticipantEffect,
    ) {
        let Some(location) = location.and_then(|location| {
            BoundParticipantLocation::for_subscriber(
                registry,
                Subscriber::Connection(location.connection),
            )
            .filter(|current| current.connection == location.connection)
        }) else {
            return;
        };
        outcome.participant(location, effect);
    }

    fn stage_track_removal(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        outcome: &mut TrackLifecycleOutcome,
    ) {
        let Some(track) = self.catalog.track(identity) else {
            return;
        };
        let source = PublicationSource::from(track);
        if !self.ingress.contains_key(&identity) {
            outcome.demand.ended_sources.push(source);
        }
        let released_origin =
            self.distribution
                .withdraw(identity.room_id, source, &mut outcome.demand);
        let locations = self.locations.remove(&identity).unwrap_or_default();
        let mut candidates = locations.keys().copied().collect::<Vec<_>>();
        candidates.sort();
        for participant in candidates {
            let location = locations.get(&participant);
            if let Some(location) = location
                && let Some(meta) =
                    registry.get_incarnation(location.participant, location.connection)
                && meta.profile == super::controller::SignalingProtocol::Whep
                && let Some(reference) = super::controller::whep_reference(identity.kind())
            {
                crate::log::subscription_event(
                    (meta.scope.project, location.connection),
                    reference,
                    identity.kind(),
                    "subscription_retired",
                    None,
                    Some("source_ended"),
                );
            }
            Self::stage_track_effect(
                location,
                registry,
                outcome,
                ParticipantEffect::TrackCandidateRemoved {
                    publication_id: identity.publication_id,
                    reason: crate::participant::effect::TrackRemoval::SourceEnded,
                },
            );
        }

        if let Some(origin) = self.local_origin(identity, registry)
            && released_origin == Some(origin.shard)
        {
            outcome.participant(
                origin,
                ParticipantEffect::TrackUnpublished {
                    publication_id: identity.publication_id,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{RoomId, TrackKind},
        shard_update::{ReceiverChange, ReceiverUpdate},
        track::{DataLane, SelectionPolicy, Topic, TrackMeta},
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum EffectKind {
        CandidateAdded,
        CandidateRemoved,
        Published,
        Unpublished,
    }

    fn room(seed: u8) -> ProjectRoomKey {
        let name = match seed {
            1 => "lifecycle-1",
            2 => "lifecycle-2",
            _ => "lifecycle-other",
        };
        ProjectRoomKey::fixture(RoomId::new(name).unwrap())
    }

    fn endpoint(seed: u8, room_seed: u8) -> EndpointKey {
        EndpointKey {
            room: room(room_seed),
            participant: participant(seed),
        }
    }

    fn participant(seed: u8) -> ParticipantId {
        ParticipantId::new(&format!("participant-{seed}")).unwrap()
    }

    fn register(registry: &mut RoomRegistry, seed: u8, room_id: ProjectRoomKey, shard: usize) {
        let participant = participant(seed);
        registry.add_participant(participant, room_id.room, ShardId::new(shard), None);
        registry.mark_materialized(&participant);
    }

    fn track(kind: TrackKind, publisher: u8, room_seed: u8, label: &str) -> Track {
        let connection = crate::entity::ConnectionId::new();
        let publisher = participant(publisher);
        let meta = TrackMeta {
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
                    .map_or((DataLane::Latest, label), |topic| {
                        (DataLane::Ordered, topic)
                    });
                Track::data(meta, Topic::for_test(topic), lane)
            }
            TrackKind::Audio => Track::audio(meta),
            TrackKind::Video => Track::video(meta, Vec::new()),
        }
    }

    fn setup(_shards: usize, participants: &[(u8, u8, usize)]) -> (TrackLifecycle, RoomRegistry) {
        let mut registry = RoomRegistry::new();
        for (seed, room_seed, shard) in participants {
            register(&mut registry, *seed, room(*room_seed), *shard);
        }
        (TrackLifecycle::new(), registry)
    }

    fn effect_kind(effect: &ParticipantEffect) -> EffectKind {
        match effect {
            ParticipantEffect::TrackCandidateAdded { .. } => EffectKind::CandidateAdded,
            ParticipantEffect::TrackCandidateRemoved { .. } => EffectKind::CandidateRemoved,
            ParticipantEffect::TrackPublished { .. } => EffectKind::Published,
            ParticipantEffect::TrackUnpublished { .. } => EffectKind::Unpublished,
        }
    }

    fn effect_kinds(outcome: &TrackLifecycleOutcome) -> Vec<EffectKind> {
        outcome
            .signals
            .iter()
            .map(|signal| effect_kind(&signal.effect))
            .collect()
    }

    fn withdrew_receivers(outcome: &TrackLifecycleOutcome, shard: usize) -> bool {
        outcome
            .demand
            .receiver_demand
            .iter()
            .any(|(target, update)| {
                *target == ShardId::new(shard)
                    && (update.remote_demand_change == Some(false)
                        || update
                            .receiver_changes
                            .iter()
                            .any(|change| matches!(change, ReceiverChange::Withdraw(_))))
            })
    }

    fn withdrew_mirror(outcome: &TrackLifecycleOutcome, shard: usize) -> bool {
        outcome
            .demand
            .mirror_ends
            .iter()
            .any(|holder| holder.shard == ShardId::new(shard))
    }

    fn receiver_updates_on(outcome: &TrackLifecycleOutcome, shard: usize) -> Vec<PublicationKey> {
        outcome
            .demand
            .receiver_demand
            .iter()
            .filter(|(target, _)| *target == ShardId::new(shard))
            .map(|(_, update)| update.source.publication)
            .collect()
    }

    fn has_ingress_demand(outcome: &TrackLifecycleOutcome, shard: usize) -> bool {
        outcome
            .demand
            .ingress
            .iter()
            .any(|demand| demand.shard == ShardId::new(shard))
    }

    fn has_publisher_feedback(outcome: &TrackLifecycleOutcome, shard: usize) -> bool {
        outcome.demand.feedback.iter().any(|demand| {
            demand.consumer == ShardId::new(shard) && demand.publisher.origin == demand.consumer
        })
    }

    fn published_track_id(outcome: &TrackLifecycleOutcome) -> Option<PublicationKey> {
        outcome
            .signals
            .iter()
            .find_map(|signal| match &signal.effect {
                ParticipantEffect::TrackPublished { publication_id } => Some(*publication_id),
                _ => None,
            })
    }

    fn catalog_candidates(
        lifecycle: &TrackLifecycle,
        identity: TrackAncestry,
    ) -> HashSet<Subscriber> {
        lifecycle
            .locations
            .get(&identity)
            .into_iter()
            .flat_map(|locations| locations.keys().copied())
            .collect()
    }

    fn granted_subscribers(
        lifecycle: &TrackLifecycle,
        identity: TrackAncestry,
    ) -> HashSet<Subscriber> {
        let Some(track) = lifecycle.catalog.track(identity) else {
            return HashSet::new();
        };
        let source = PublicationSource::from(track);
        lifecycle
            .locations
            .get(&identity)
            .into_iter()
            .flatten()
            .filter_map(|(&subscriber, location)| {
                lifecycle
                    .distribution
                    .admits(
                        identity.room_id,
                        source,
                        location.shard,
                        location.connection,
                    )
                    .then_some(subscriber)
            })
            .collect()
    }

    fn residence(
        lifecycle: &TrackLifecycle,
        identity: TrackAncestry,
        shard: ShardId,
    ) -> Option<Option<ConnectionId>> {
        let source = PublicationSource::from(lifecycle.catalog.track(identity)?);
        lifecycle
            .distribution
            .residence(identity.room_id, source, shard)
    }

    fn assert_internal_invariants(lifecycle: &TrackLifecycle, registry: &RoomRegistry) {
        let mut destinations = HashSet::new();
        for identity in lifecycle.catalog.identities() {
            let origin = lifecycle.local_origin(identity, registry).unwrap();
            assert_eq!(
                residence(lifecycle, identity, origin.shard),
                Some(Some(origin.connection))
            );
            destinations.insert((identity, origin.shard));
            let candidates = &catalog_candidates(lifecycle, identity);
            assert!(granted_subscribers(lifecycle, identity).is_subset(candidates));
            for &subscriber in candidates {
                let location =
                    BoundParticipantLocation::for_subscriber(registry, subscriber).unwrap();
                let local = (location.shard == origin.shard).then_some(origin.connection);
                assert_eq!(residence(lifecycle, identity, location.shard), Some(local));
                destinations.insert((identity, location.shard));
            }
        }
        assert_eq!(lifecycle.distribution.residence_count(), destinations.len());
    }

    fn local_track(
        registry: &RoomRegistry,
        kind: TrackKind,
        publisher: u8,
        room_seed: u8,
        label: &str,
    ) -> Track {
        let mut track = track(kind, publisher, room_seed, label);
        let connection = registry
            .get_endpoint(endpoint(publisher, room_seed))
            .unwrap()
            .connection_id;
        track.meta_mut().connection_id = connection;
        track.meta_mut().id = connection.fixture_publication(kind, label);
        track
    }

    fn publish_audio(
        lifecycle: &mut TrackLifecycle,
        registry: &RoomRegistry,
        publisher: u8,
        room_seed: u8,
    ) -> (TrackAncestry, TrackLifecycleOutcome) {
        let track = local_track(registry, TrackKind::Audio, publisher, room_seed, "audio");
        let identity = TrackAncestry::from_track(&track);
        let outcome = lifecycle
            .publish(track, registry, Instant::now())
            .expect("publication must be new");
        (identity, outcome)
    }

    #[test]
    fn generations_are_strictly_monotonic() {
        let mut lifecycle = TrackLifecycle::new();
        assert_eq!(lifecycle.next_generation(), 1);
        assert_eq!(lifecycle.next_generation(), 2);
        assert_eq!(lifecycle.next_generation(), 3);
    }

    #[test]
    #[should_panic(expected = "track lifecycle generation exhausted")]
    fn generation_exhaustion_is_fatal() {
        let mut lifecycle = TrackLifecycle::new();
        lifecycle.generation = u64::MAX;
        let _ = lifecycle.next_generation();
    }

    #[test]
    fn publish_without_subscribers_installs_only_the_origin_view() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0)]);
        let (identity, outcome) = publish_audio(&mut lifecycle, &registry, 1, 1);

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::Published]);
        assert_eq!(lifecycle.distribution.residence_count(), 1);
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(granted_subscribers(&lifecycle, identity).is_empty());

        assert!(residence(&lifecycle, identity, ShardId::new(0)).is_some());
        assert_eq!(published_track_id(&outcome), Some(identity.publication_id));
        assert!(published_track_id(&outcome).is_some());
        assert!(receiver_updates_on(&outcome, 0).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn subscription_declared_before_publication_is_applied_on_publish() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let outcomes = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        assert!(outcomes.is_empty());

        let (identity, outcome) = publish_audio(&mut lifecycle, &registry, 1, 1);
        assert_eq!(
            effect_kinds(&outcome),
            vec![EffectKind::CandidateAdded, EffectKind::Published]
        );
        assert_eq!(receiver_updates_on(&outcome, 0), [identity.publication_id]);
        assert!(catalog_candidates(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn automatic_local_subscription_adds_candidate_before_binding() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert_eq!(effect_kinds(&outcome), [EffectKind::CandidateAdded]);
        assert_eq!(receiver_updates_on(&outcome, 0), [identity.publication_id]);
        assert!(catalog_candidates(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(!has_ingress_demand(&outcome, 0));
        assert_eq!(lifecycle.distribution.residence_count(), 1);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn allocated_local_subscription_stays_candidate_until_activation() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let subscribe = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert_eq!(effect_kinds(&subscribe), vec![EffectKind::CandidateAdded]);
        assert!(catalog_candidates(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(!granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));

        let activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&activate).is_empty());
        assert_eq!(receiver_updates_on(&activate, 0), [identity.publication_id]);
        assert!(granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));

        let deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&deactivate).is_empty());
        assert!(withdrew_receivers(&deactivate, 0));
        assert!(catalog_candidates(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(!granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn authorized_transit_reserves_a_forward_route_without_a_subscriber() {
        let now = Instant::now();
        let mut links =
            pulsebeam_link::LinkControl::<()>::new(|| pulsebeam_link::LinkTime::from_nanos(0))
                .unwrap();
        let upstream = links.reserve_network_id().unwrap();
        let unrelated = links.reserve_network_id().unwrap();
        let registry = RoomRegistry::new();
        let mut lifecycle = TrackLifecycle::new();
        let remote = track(TrackKind::Data, 1, 1, "transit");
        let publication = remote.meta().id;
        let lease = WanTransitLease {
            room: room(1),
            source: PublicationSource::from(&remote),
            upstream,
        };
        let shard = ShardId::new(0);
        let published = lifecycle
            .publish_ingress(remote, upstream, &registry, now)
            .unwrap();
        assert!(published.affected_shards().next().is_none());
        assert!(
            lifecycle
                .apply_wan_transit_lease(
                    WanTransitLease {
                        upstream: unrelated,
                        ..lease
                    },
                    Some(shard),
                    &registry,
                    now
                )
                .is_none()
        );
        let installed = lifecycle
            .apply_wan_transit_lease(lease, Some(shard), &registry, now)
            .unwrap();
        assert!(matches!(installed.demand.ingress.as_slice(), [demand]
            if demand.shard == shard && demand.room == room(1) && demand.peer == upstream
                && demand.source.publication == publication && !demand.receivers && demand.transit));
        assert!(
            installed
                .demand
                .wan_transit
                .iter()
                .any(|(target, demand)| *target == shard
                    && demand.source.publication == publication
                    && demand.enabled)
        );
        assert!(installed.demand.receiver_demand.is_empty());
        assert!(installed.signals.is_empty());
        let retired = lifecycle
            .apply_wan_transit_lease(lease, None, &registry, now)
            .unwrap();
        assert!(
            retired
                .demand
                .wan_transit
                .iter()
                .any(|(target, demand)| *target == shard
                    && demand.source.publication == publication
                    && !demand.enabled)
        );
        assert!(
            matches!(retired.demand.ingress.as_slice(), [demand] if demand.peer == upstream && demand.shard == shard && demand.source.publication == publication && !demand.receivers && !demand.transit)
        );
        assert!(withdrew_mirror(&retired, shard.index()));
    }

    #[test]
    fn remote_candidate_installs_a_catalog_runtime_without_a_forward_route() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::CandidateAdded]);
        assert!(!has_ingress_demand(&outcome, 1));
        assert!(matches!(outcome.demand.mirror_installs.as_slice(), [holder]
            if holder.shard == ShardId::new(1) && holder.publication == identity.publication_id));
        assert!(receiver_updates_on(&outcome, 1).is_empty());
        assert_eq!(lifecycle.distribution.residence_count(), 2);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn remote_activation_emits_receiver_authorization_without_a_forward_route() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            Instant::now(),
        );

        let outcome = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );

        assert!(!has_ingress_demand(&outcome, 1));
        assert_eq!(receiver_updates_on(&outcome, 1), [identity.publication_id]);
        let demand_changes = |outcome: &TrackLifecycleOutcome| -> Vec<_> {
            outcome
                .demand
                .receiver_demand
                .iter()
                .filter(|(shard, update)| {
                    *shard == ShardId::new(0)
                        && update.source.publication == identity.publication_id
                })
                .filter_map(|(_, update)| update.remote_demand_change)
                .collect()
        };
        assert_eq!(demand_changes(&outcome), [true]);
        let unchanged = lifecycle.reconcile(identity, &registry, Instant::now());
        assert!(demand_changes(&unchanged).is_empty());
        let inactive = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert_eq!(demand_changes(&inactive), [false]);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn receiver_demand_and_installed_rtp_source_are_separate_facts() {
        use pulsebeam_core::fabric::Profile;
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let connection = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
        let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
        meta.connection_id = connection;
        let track = Track::audio(meta);
        let identity = TrackAncestry::from_track(&track);
        let source = PublicationSource::from(&track);
        let now = Instant::now();
        lifecycle.publish(track, &registry, now).unwrap();
        let anchor = |lifecycle: &TrackLifecycle| {
            lifecycle.network_publisher_anchor(room(1), identity.publication_id, &registry)
        };
        assert!(anchor(&lifecycle).is_none());
        lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            now,
        );
        let unqualified = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            now,
        );
        assert_eq!(unqualified.demand.local_source, Some((room(1), source)));
        assert_eq!(
            receiver_updates_on(&unqualified, 1),
            [identity.publication_id]
        );
        assert!(
            lifecycle
                .worker_media_offers(room(1), source, &registry)
                .unwrap()
                .1
                .is_empty()
        );
        let meta = lifecycle.catalog.track(identity).unwrap().meta().clone();
        let incarnation = std::num::NonZeroU64::new(27).unwrap();
        let encoding = RtpSourceEncoding {
            primary: 1_u32.into(),
            rid: None,
            payload_type: 96_u8.into(),
        };
        let emission = |profile| crate::route::fabric::local::Emission::new(profile, &[]).unwrap();
        assert!(
            lifecycle
                .set_local_rtp_source(
                    &meta,
                    encoding,
                    incarnation,
                    emission(Profile::H264),
                    &registry,
                    now
                )
                .is_none()
        );
        let qualified = lifecycle
            .set_local_rtp_source(
                &meta,
                encoding,
                incarnation,
                emission(Profile::Opus),
                &registry,
                now,
            )
            .unwrap();
        assert_eq!(
            anchor(&lifecycle),
            Some((
                ShardId::new(0),
                crate::shard_update::PublisherAnchor {
                    publication: identity.publication_id,
                    connection,
                    incarnation,
                    emission: emission(Profile::Opus),
                }
            ))
        );
        assert_eq!(
            qualified.demand.local_source,
            unqualified.demand.local_source
        );
        assert!(receiver_updates_on(&qualified, 1).is_empty());
        let (origin, offers) = lifecycle
            .worker_media_offers(room(1), source, &registry)
            .unwrap();
        assert_eq!(origin, ShardId::new(0));
        let [offer] = offers.as_slice() else {
            panic!("expected only the committed source");
        };
        assert_eq!(offer.incarnation, incarnation);
        assert_eq!(offer.encoding, Some(encoding));
        assert_eq!(offer.emission, emission(Profile::Opus));
        let another_publisher = PublicationSource {
            publisher: ConnectionId::new(),
            ..source
        };
        assert!(
            lifecycle
                .worker_media_offers(room(1), another_publisher, &registry)
                .is_none()
        );
        assert!(
            lifecycle
                .set_local_rtp_source(
                    &meta,
                    encoding,
                    incarnation,
                    emission(Profile::Opus),
                    &registry,
                    now
                )
                .is_none()
        );
        lifecycle
            .unpublish(endpoint(1, 1), identity.publication_id, &registry, now)
            .unwrap();
        assert!(lifecycle.local_rtp_sources.is_empty());
        assert!(anchor(&lifecycle).is_none());
    }

    #[test]
    fn remote_deactivation_withdraws_view_but_keeps_candidate_placement() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            Instant::now(),
        );
        let _ = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        let outcome = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );

        assert!(catalog_candidates(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(!granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(withdrew_receivers(&outcome, 1));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn network_branches_require_a_current_publication_and_reverse_capability() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        for kind in [TrackKind::Audio, TrackKind::Video] {
            let mut publication = track(kind, 1, 1, "network");
            publication.meta_mut().connection_id = connection;
            publication.meta_mut().id = connection.fixture_publication(kind, "network");
            let id = publication.id();
            let published = lifecycle
                .publish(publication, &registry, Instant::now())
                .unwrap();
            assert_eq!(
                has_publisher_feedback(&published, 0),
                kind == TrackKind::Video
            );
            assert_eq!(
                lifecycle.network_source(room(1), id, &registry),
                Some(ShardId::new(0))
            );
            assert_eq!(lifecycle.network_source(room(2), id, &registry), None);
            assert!(
                lifecycle
                    .unpublish(
                        EndpointKey {
                            room: room(1),
                            participant: participant(1)
                        },
                        id,
                        &registry,
                        Instant::now()
                    )
                    .is_some()
            );
            assert_eq!(lifecycle.network_source(room(1), id, &registry), None);
        }
    }

    #[test]
    fn removing_last_remote_candidate_releases_its_reserved_placement() {
        let (mut lifecycle, mut registry) = setup(2, &[(1, 1, 0), (2, 1, 1), (3, 2, 1)]);
        let mut publication = track(TrackKind::Audio, 1, 1, "audio");
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        publication.meta_mut().connection_id = connection;
        publication.meta_mut().id = connection.fixture_publication(TrackKind::Audio, "audio");
        let identity = TrackAncestry::from_track(&publication);
        let _ = lifecycle.publish(publication, &registry, Instant::now());
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(2),
                    identity.publication_id,
                    &registry
                )
                .is_some()
        );
        assert!(
            lifecycle
                .source(
                    room(2),
                    room(1),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_some()
        );
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        assert!(
            lifecycle
                .source(
                    room(2),
                    room(2),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(1),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(9),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        let denied = super::super::topology::OwnedSubscription {
            source_room: room(2),
            subscriber: participant(3),
            reference: 1,
            track: identity.publication_id,
            enabled: true,
        };
        let denied_connection = registry.get_endpoint(endpoint(3, 2)).unwrap().connection_id;
        assert!(
            lifecycle
                .set_owned_subscription(denied_connection, denied, &registry, Instant::now())
                .is_empty()
        );
        assert!(
            lifecycle
                .interests
                .remove_owned(room(2), Subscriber::Connection(denied_connection), 1)
                .is_none()
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            Instant::now(),
        );
        let remote_track_id = identity.publication_id;

        let outcome = lifecycle
            .unsubscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::CandidateRemoved]);
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(!receiver_updates_on(&outcome, 1).contains(&remote_track_id));
        assert!(withdrew_mirror(&outcome, 1));
        assert_internal_invariants(&lifecycle, &registry);
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(2),
                    identity.publication_id,
                    &registry
                )
                .is_some()
        );
        registry.add_participant(participant(2), room(1).room, ShardId::new(1), None);
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(2),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        assert!(
            lifecycle
                .source(
                    room(2),
                    room(1),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_some()
        );
        registry.mark_materialized(&participant(2));
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(2),
                    identity.publication_id,
                    &registry
                )
                .is_some()
        );
        registry.add_participant(participant(1), room(1).room, ShardId::new(0), None);
        assert!(
            lifecycle
                .source(
                    room(2),
                    room(1),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        registry.mark_materialized(&participant(1));
        assert!(
            lifecycle
                .source(
                    room(1),
                    room(1),
                    participant(2),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        assert!(
            lifecycle
                .source(
                    room(2),
                    room(1),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
        let _ = lifecycle.unpublish(
            EndpointKey {
                room: identity.room_id,
                participant: identity.publisher,
            },
            identity.publication_id,
            &registry,
            Instant::now(),
        );
        assert!(
            lifecycle
                .catalog
                .source(room(1), identity.publication_id)
                .is_none()
        );
        assert!(
            lifecycle
                .source(
                    room(2),
                    room(1),
                    participant(3),
                    identity.publication_id,
                    &registry
                )
                .is_none()
        );
    }

    #[test]
    fn unsubscribing_active_remote_binding_orders_effects_before_teardown() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        let outcome = lifecycle
            .unsubscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert_eq!(
            outcome
                .signals
                .iter()
                .filter(|signal| signal.shard == ShardId::new(1))
                .map(|signal| effect_kind(&signal.effect))
                .collect::<Vec<_>>(),
            [EffectKind::CandidateRemoved]
        );
        assert!(withdrew_receivers(&outcome, 1));
        assert!(withdrew_mirror(&outcome, 1));
        let receiver = registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id;
        assert!(
            outcome
                .demand
                .receiver_demand
                .iter()
                .any(|(shard, update)| *shard == ShardId::new(1)
                    && update.source.publication == identity.publication_id
                    && update.receiver_changes == [ReceiverChange::Withdraw(receiver)])
        );
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn two_remote_subscribers_on_one_shard_share_one_destination() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1), (3, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        assert!(residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert_eq!(lifecycle.distribution.residence_count(), 2);

        let first_remove = lifecycle
            .unsubscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert!(withdrew_receivers(&first_remove, 1));
        assert!(!withdrew_mirror(&first_remove, 1));
        assert!(residence(&lifecycle, identity, ShardId::new(1)).is_some());

        let second_remove = lifecycle
            .unsubscribe(
                room(1),
                participant(3),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert!(withdrew_receivers(&second_remove, 1));
        assert!(withdrew_mirror(&second_remove, 1));
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn active_remote_shards_are_independent() {
        let (mut lifecycle, registry) = setup(3, &[(1, 1, 0), (2, 1, 1), (3, 1, 2)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        assert!(residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert!(residence(&lifecycle, identity, ShardId::new(2)).is_some());

        let outcome = lifecycle
            .unsubscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert!(withdrew_receivers(&outcome, 1));
        assert!(!withdrew_receivers(&outcome, 2));
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert!(residence(&lifecycle, identity, ShardId::new(2)).is_some());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn overlapping_subscriptions_do_not_duplicate_candidate_or_binding_state() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let exact = TrackSelector::track(identity.publication_id);
        let source = PublicationSource::from(lifecycle.catalog.track(identity).unwrap());
        let placements = |lifecycle: &TrackLifecycle| {
            lifecycle
                .worker_destinations(room(1), source)
                .collect::<Vec<_>>()
        };
        assert!(
            placements(&lifecycle).is_empty(),
            "catalog visibility does not install a worker"
        );

        let first = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert_eq!(effect_kinds(&first), [EffectKind::CandidateAdded]);
        assert_eq!(receiver_updates_on(&first, 1), [identity.publication_id]);
        assert_eq!(placements(&lifecycle), [ShardId::new(1)]);

        let second = lifecycle
            .subscribe(
                room(1),
                participant(2),
                exact.clone(),
                SelectionPolicy::All,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert!(effect_kinds(&second).is_empty());
        assert!(receiver_updates_on(&second, 1).is_empty());
        assert_eq!(placements(&lifecycle), [ShardId::new(1)]);

        let remove_exact = lifecycle
            .unsubscribe(room(1), participant(2), exact, &registry, Instant::now())
            .pop()
            .unwrap();
        assert!(effect_kinds(&remove_exact).is_empty());
        assert_eq!(placements(&lifecycle), [ShardId::new(1)]);
        assert!(catalog_candidates(&lifecycle, identity).contains(&endpoint(2, 1).into()));
        assert!(granted_subscribers(&lifecycle, identity).contains(&endpoint(2, 1).into()));

        let remove_last = lifecycle
            .unsubscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert_eq!(effect_kinds(&remove_last), [EffectKind::CandidateRemoved]);
        assert!(withdrew_receivers(&remove_last, 1));
        assert!(placements(&lifecycle).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn selector_scan_resolves_quiet_sources_in_granted_rooms_but_never_self() {
        use super::super::permissions::Component;

        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0), (3, 2, 0), (4, 3, 0)]);
        let connection = |seed, room_seed| {
            registry
                .get_endpoint(endpoint(seed, room_seed))
                .unwrap()
                .connection_id
        };
        let subscriber = connection(1, 1);
        let selector = SubscriptionSelector {
            project: Component::Any,
            room: Component::Any,
            participant: Component::Any,
            kind: Component::Literal(TrackKind::Data),
            track: Component::Any,
        };
        let grants = |rooms: &[&str]| ResourcePermissions::Grants {
            joined_room: Some(room(1).room),
            grants: serde_json::from_value(serde_json::json!([
                {"rooms": rooms, "allow": ["subscribe"], "kind": "data", "label": "label"}
            ]))
            .unwrap(),
        };
        let permitted = grants(&["lifecycle-1", "lifecycle-2"]);
        let scan = |lifecycle: &TrackLifecycle, permissions| {
            let page = lifecycle
                .scan_selector(subscriber, permissions, selector, None, &registry)
                .unwrap();
            assert!(page.next.is_none());
            page.sources
                .into_iter()
                .map(|(name, _)| (name.room, name.participant))
                .collect::<Vec<_>>()
        };
        assert!(scan(&lifecycle, &permitted).is_empty());
        for (seed, room_seed, label) in [
            (1, 1, "label"),
            (2, 1, "label"),
            (3, 2, "label"),
            (3, 2, "private"),
            (4, 3, "label"),
        ] {
            let conn = connection(seed, room_seed);
            let mut source = track(TrackKind::Data, seed, room_seed, label);
            let meta = source.meta_mut();
            meta.id = conn.fixture_publication(TrackKind::Data, label);
            meta.connection_id = conn;
            lifecycle
                .publish(source, &registry, Instant::now())
                .unwrap();
        }
        // No packet activity is needed for membership, and the same-room match is not self.
        assert_eq!(
            scan(&lifecycle, &permitted),
            [
                (room(1).room, participant(2)),
                (room(2).room, participant(3))
            ]
        );
        assert_eq!(
            scan(&lifecycle, &grants(&["lifecycle-2"])),
            [(room(2).room, participant(3))]
        );
        let self_only = lifecycle
            .scan_selector(
                subscriber,
                &permitted,
                SubscriptionSelector {
                    participant: Component::Literal(participant(1)),
                    ..selector
                },
                None,
                &registry,
            )
            .unwrap();
        assert!(
            self_only.empty_confirmed && self_only.sources.is_empty() && self_only.next.is_none()
        );
        assert!(
            lifecycle
                .scan_selector(
                    subscriber,
                    &ResourcePermissions::Denied,
                    selector,
                    None,
                    &registry
                )
                .is_none()
        );
    }

    #[test]
    fn routed_ingress_visibility_requires_current_demand_and_transit_does_not_grant_access() {
        use crate::entity::{TrackId, TrackKind};
        use pulsebeam_link::{LinkControl, LinkTime};

        let room = room(1);
        let mut registry = RoomRegistry::new();
        register(&mut registry, 1, room, 0);
        register(&mut registry, 2, room, 0);
        let connection = |id| {
            registry
                .get_endpoint(EndpointKey {
                    room,
                    participant: participant(id),
                })
                .unwrap()
                .connection_id
        };
        let one = connection(1);
        let two = connection(2);
        let endpoint = EndpointKey {
            room,
            participant: ParticipantId::new("regional-source").unwrap(),
        };
        let publisher = ConnectionId::new();
        let publication = publisher.fixture_publication(TrackKind::Data, "feed");
        let track = Track::data_publication(
            TrackMeta {
                room,
                id: publication,
                origin: endpoint.participant,
                connection_id: publisher,
                track_id: Some(TrackId::new("feed").unwrap()),
            },
            DataLane::Latest,
        );
        let mut control = LinkControl::<()>::new(|| LinkTime::from_nanos(0)).unwrap();
        let peer = control.reserve_network_id().unwrap();
        let now = Instant::now();
        let mut lifecycle = TrackLifecycle::new();
        let offered = lifecycle
            .apply_routed_ingress_demand(
                RoutedIngressDemand {
                    track: track.clone(),
                    peer,
                    receivers: HashSet::from([one]),
                    transit: Some(ShardId::new(0)),
                },
                &registry,
                now,
            )
            .unwrap();
        assert!(
            matches!(offered.demand.ingress.as_slice(), [demand] if demand.peer == peer
            && demand.source.publication == publication && demand.transit && !demand.receivers)
        );
        assert!(offered.demand.local_source.is_none());
        assert!(
            lifecycle
                .source_for_connection(room, one, publication, &registry)
                .is_some()
        );
        assert!(
            lifecycle
                .source_for_connection(room, two, publication, &registry)
                .is_none()
        );
        assert!(lifecycle.ingress_sources(endpoint).next().is_none());
        assert!(lifecycle.wan_transit_demands().next().is_none());
        let viewer_removed = lifecycle
            .apply_routed_ingress_demand(
                RoutedIngressDemand {
                    track: track.clone(),
                    peer,
                    receivers: HashSet::new(),
                    transit: Some(ShardId::new(0)),
                },
                &registry,
                now,
            )
            .unwrap();
        assert!(
            lifecycle
                .source_for_connection(room, one, publication, &registry)
                .is_none()
        );
        assert!(lifecycle.source_exact(room, publication).is_some());
        assert!(lifecycle.ingress_sources(endpoint).next().is_none());
        assert!(viewer_removed.demand.wan_transit.is_empty());
        assert!(viewer_removed.demand.ingress.is_empty());
        let residence = RoutedIngressResidence {
            endpoint,
            source: PublicationSource {
                publication,
                publisher,
            },
            peer,
        };
        let stale = RoutedIngressResidence {
            source: PublicationSource {
                publication,
                publisher: ConnectionId::new(),
            },
            ..residence
        };
        assert!(
            lifecycle
                .withdraw_routed_ingress(stale, &registry, now)
                .is_none()
        );
        assert!(lifecycle.has_routed_ingress(residence));
        let retired = lifecycle
            .withdraw_routed_ingress(residence, &registry, now)
            .unwrap();
        assert!(
            matches!(retired.demand.ingress.as_slice(), [demand] if demand.peer == peer
            && demand.source == residence.source && demand.shard == ShardId::new(0)
            && !demand.transit && !demand.receivers)
        );
        assert!(lifecycle.source_exact(room, publication).is_none());

        lifecycle
            .publish_ingress(track.clone(), peer, &registry, now)
            .unwrap();
        lifecycle
            .apply_routed_ingress_demand(
                RoutedIngressDemand {
                    track,
                    peer,
                    receivers: HashSet::new(),
                    transit: Some(ShardId::new(0)),
                },
                &registry,
                now,
            )
            .unwrap();
        assert!(lifecycle.uses_routed_receive(room, publication));
        assert!(lifecycle.ingress_sources(endpoint).next().is_some());
        lifecycle
            .withdraw_routed_ingress(residence, &registry, now)
            .unwrap();
        assert!(!lifecycle.uses_routed_receive(room, publication));
        assert_eq!(lifecycle.ingress_peer(room, publication), Some(peer));
    }

    #[test]
    fn indexed_exact_source_lookup_fences_self_stale_and_ambiguous_publications() {
        use crate::{
            control::controller::SignalingProtocol,
            entity::{ConnectionId, ParticipantId},
            route::{NodeTransportAddress, TransportRoute},
        };
        use std::num::NonZeroU64;

        let room_id = room(1);
        let subscriber = participant(1);
        let publisher_external = ParticipantId::new("publisher").unwrap();
        let publisher = publisher_external;
        let mut registry = RoomRegistry::new();
        register(&mut registry, 1, room_id, 0);
        let connection = ConnectionId::new();
        registry
            .commit_candidate(
                publisher,
                room_id,
                ShardId::new(0),
                1,
                NodeTransportAddress::new(TransportRoute::new(ShardId::new(0), 7), 1),
                connection,
                SignalingProtocol::State,
            )
            .unwrap();
        let publication = |incarnation| {
            Track::data_publication(
                TrackMeta {
                    room: room_id,
                    id: connection.fixture_publication_at(
                        TrackKind::Data,
                        "label",
                        NonZeroU64::new(incarnation).unwrap(),
                    ),
                    origin: publisher,
                    connection_id: connection,
                    track_id: Some(crate::entity::TrackId::new("label").unwrap()),
                },
                DataLane::Latest,
            )
        };
        let first = publication(1);
        let second = publication(2);
        let mut lifecycle = TrackLifecycle::new();
        lifecycle.publish(first, &registry, Instant::now()).unwrap();
        for index in 0..65_u32 {
            let external = ParticipantId::new(&format!("other-{index}")).unwrap();
            let other = external;
            let connection = ConnectionId::new();
            registry
                .commit_candidate(
                    other,
                    room_id,
                    ShardId::new(0),
                    index as usize + 2,
                    NodeTransportAddress::new(TransportRoute::new(ShardId::new(0), index + 9), 1),
                    connection,
                    SignalingProtocol::State,
                )
                .unwrap();
            let track = Track::data_publication(
                TrackMeta {
                    room: room_id,
                    id: connection.fixture_publication_at(
                        TrackKind::Data,
                        "label",
                        NonZeroU64::new(1).unwrap(),
                    ),
                    origin: other,
                    connection_id: connection,
                    track_id: Some(crate::entity::TrackId::new("label").unwrap()),
                },
                DataLane::Latest,
            );
            lifecycle.publish(track, &registry, Instant::now()).unwrap();
        }
        let connection_for = |participant| {
            registry
                .get_endpoint(EndpointKey {
                    room: room_id,
                    participant,
                })
                .unwrap()
                .connection_id
        };
        let subscriber_connection = connection_for(subscriber);
        let publisher_connection = connection_for(publisher);
        use super::super::permissions::Component;
        let selector = SubscriptionSelector {
            project: Component::Any,
            room: Component::Any,
            participant: Component::Any,
            kind: Component::Any,
            track: Component::Any,
        };
        let scope = ResourcePermissions::Grants {
            joined_room: Some(room_id.room),
            grants: serde_json::from_value(serde_json::json!([
                {"rooms": ["lifecycle-1"], "allow": ["subscribe"], "participant": "publisher"}
            ]))
            .unwrap(),
        };
        let scan = |lifecycle: &TrackLifecycle, cursor| {
            lifecycle
                .scan_selector(subscriber_connection, &scope, selector, cursor, &registry)
                .unwrap()
        };
        let page = scan(&lifecycle, None);
        assert!(page.sources.is_empty());
        assert!(page.next.is_some());
        let page = scan(&lifecycle, page.next);
        assert!(page.sources.is_empty());
        assert!(page.next.is_some());
        let last_page = page.next;
        let page = scan(&lifecycle, last_page);
        assert_eq!(page.sources.len(), 1);
        assert_eq!(page.sources[0].0.participant, publisher);
        assert!(page.next.is_none());
        let address = pulsebeam_proto::state::LogicalSourceAddress {
            room: "lifecycle-1".into(),
            participant_id: publisher_external.as_str().into(),
            kind: pulsebeam_proto::state::TrackKind::Data as i32,
            track_id: "label".into(),
        };
        assert!(
            lifecycle
                .source_by_address(room_id, subscriber_connection, &address, &registry)
                .is_some()
        );
        assert!(
            lifecycle
                .source_by_address(room_id, publisher_connection, &address, &registry)
                .is_none()
        );

        lifecycle
            .publish(second, &registry, Instant::now())
            .unwrap();
        assert!(
            lifecycle
                .source_by_address(room_id, subscriber_connection, &address, &registry)
                .is_none()
        );

        let ambiguous = scan(&lifecycle, last_page);
        assert!(ambiguous.sources.is_empty());
        assert!(ambiguous.next.is_none());

        let replacement = ConnectionId::new();
        registry
            .commit_candidate(
                publisher,
                room_id,
                ShardId::new(0),
                1,
                NodeTransportAddress::new(TransportRoute::new(ShardId::new(0), 8), 1),
                replacement,
                SignalingProtocol::State,
            )
            .unwrap();
        assert!(
            lifecycle
                .source_by_address(room_id, subscriber_connection, &address, &registry)
                .is_none()
        );
    }

    #[test]
    fn superseded_publications_never_bind_to_the_successor() {
        use super::super::controller::SignalingProtocol;
        use crate::route::{NodeTransportAddress, TransportRoute};

        let (mut lifecycle, mut registry) = setup(2, &[(1, 1, 0)]);
        let endpoint = endpoint(1, 1);
        let old = local_track(&registry, TrackKind::Audio, 1, 1, "audio");
        let previous = old.meta().connection_id;
        let old_identity = TrackAncestry::from_track(&old);
        let now = Instant::now();
        lifecycle.publish(old.clone(), &registry, now).unwrap();

        let current = ConnectionId::new();
        let shard = ShardId::new(1);
        registry
            .commit_candidate(
                endpoint.participant,
                endpoint.room,
                shard,
                0,
                NodeTransportAddress::new(TransportRoute::new(shard, 1), 1),
                current,
                SignalingProtocol::State,
            )
            .unwrap();
        let mut late = old;
        late.meta_mut().id = previous.fixture_publication(TrackKind::Audio, "late");
        assert!(lifecycle.publish(late, &registry, now).is_none());
        assert!(
            lifecycle
                .reconcile(old_identity, &registry, now)
                .affected_shards()
                .next()
                .is_none()
        );

        let successor = local_track(&registry, TrackKind::Audio, 1, 1, "audio");
        let successor_id = successor.meta().id;
        lifecycle.publish(successor, &registry, now).unwrap();
        let withdrawn = lifecycle.remove_connection(Some(endpoint), previous, &registry, now);
        assert_eq!(withdrawn.len(), 1);
        assert!(!effect_kinds(&withdrawn[0]).contains(&EffectKind::Unpublished));
        assert!(
            lifecycle
                .source_exact(endpoint.room, old_identity.publication_id)
                .is_none()
        );
        assert!(
            lifecycle
                .source_exact(endpoint.room, successor_id)
                .is_some()
        );
    }

    #[test]
    fn publisher_is_never_its_own_candidate() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(1),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert!(effect_kinds(&outcome).is_empty());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn subscriber_registered_in_another_room_is_not_compiled_into_the_track() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 2, 1)]);
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        let mut publication = track(TrackKind::Audio, 1, 1, "audio");
        publication.meta_mut().connection_id = connection;
        publication.meta_mut().id = connection.fixture_publication(TrackKind::Audio, "audio");
        let identity = TrackAncestry::from_track(&publication);
        lifecycle
            .publish(publication, &registry, Instant::now())
            .unwrap();

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert!(effect_kinds(&outcome).is_empty());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert_internal_invariants(&lifecycle, &registry);

        let connection = registry.get_endpoint(endpoint(2, 2)).unwrap().connection_id;
        let owner = Subscriber::Connection(connection);
        let owned = || super::super::topology::OwnedSubscription {
            source_room: room(1),
            subscriber: participant(2),
            reference: 1,
            track: identity.publication_id,
            enabled: true,
        };
        let admitted =
            lifecycle.set_owned_subscription(connection, owned(), &registry, Instant::now());
        assert!(!admitted.is_empty());
        assert_eq!(
            catalog_candidates(&lifecycle, identity),
            HashSet::from([owner])
        );
        assert_eq!(
            granted_subscribers(&lifecycle, identity),
            HashSet::from([owner])
        );
        assert_internal_invariants(&lifecycle, &registry);

        lifecycle.set_owned_subscription(
            connection,
            super::super::topology::OwnedSubscription {
                enabled: false,
                ..owned()
            },
            &registry,
            Instant::now(),
        );
        assert_eq!(
            catalog_candidates(&lifecycle, identity),
            HashSet::from([owner])
        );
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
        assert_internal_invariants(&lifecycle, &registry);

        lifecycle.unsubscribe_owned(room(1), owner, 1, &registry, Instant::now());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
        assert_internal_invariants(&lifecycle, &registry);

        lifecycle.set_owned_subscription(connection, owned(), &registry, Instant::now());
        assert!(
            lifecycle
                .remove_participant(
                    EndpointKey {
                        room: room(1),
                        participant: participant(2),
                    },
                    &registry,
                    Instant::now(),
                )
                .iter()
                .all(|outcome| effect_kinds(outcome).is_empty())
        );
        assert_eq!(
            granted_subscribers(&lifecycle, identity),
            HashSet::from([owner])
        );
        lifecycle.remove_participant(
            EndpointKey {
                room: room(2),
                participant: participant(2),
            },
            &registry,
            Instant::now(),
        );
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn unbound_subscriber_is_not_compiled_into_the_track() {
        let mut registry = RoomRegistry::new();
        register(&mut registry, 1, room(1), 0);
        registry.add_participant(participant(2), room(1).room, ShardId::new(1), None);
        let mut lifecycle = TrackLifecycle::new();
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();

        assert!(effect_kinds(&outcome).is_empty());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
    }

    #[test]
    fn reverse_route_is_installed_exactly_when_the_track_requires_one_and_only_once() {
        for (kind, label) in [
            (TrackKind::Audio, "audio"),
            (TrackKind::Video, "video"),
            (TrackKind::Data, "chat"),
            (TrackKind::Data, "rel:chat"),
        ] {
            let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
            let publication = local_track(&registry, kind, 1, 1, label);
            let identity = TrackAncestry::from_track(&publication);
            let requires_reverse = publication.requires_reverse_route();
            let version_before = lifecycle.catalog_version();
            let publish = lifecycle
                .publish(publication, &registry, Instant::now())
                .unwrap();

            assert_eq!(
                has_publisher_feedback(&publish, 0),
                requires_reverse,
                "reverse-route installation must match track semantics for {kind:?}"
            );
            let published_version = lifecycle.catalog_version();
            assert_eq!(published_version, version_before + 1);

            let reconcile = lifecycle
                .subscribe(
                    room(1),
                    participant(2),
                    TrackSelector::track(identity.publication_id),
                    SelectionPolicy::All,
                    &registry,
                    Instant::now(),
                )
                .pop()
                .unwrap();
            assert!(
                !has_publisher_feedback(&reconcile, 0),
                "reconciliation must not reinstall an already-installed reverse route"
            );
            assert_eq!(lifecycle.catalog_version(), published_version);
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn unpublish_reports_exact_local_signals_and_owner_withdrawal() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        let outcome = lifecycle
            .unpublish(
                EndpointKey {
                    room: room(1),
                    participant: participant(1),
                },
                identity.publication_id,
                &registry,
                Instant::now(),
            )
            .unwrap();

        assert_eq!(
            effect_kinds(&outcome),
            [EffectKind::CandidateRemoved, EffectKind::Unpublished]
        );
        assert!(withdrew_receivers(&outcome, 0));
        assert!(
            matches!(outcome.demand.local_ends.as_slice(), [end] if end.origin == ShardId::new(0)
                && end.room == room(1) && end.source.publication == identity.publication_id)
        );
        assert!(outcome.demand.feedback.is_empty());
        assert!(!lifecycle.catalog.contains(identity));
        assert!(lifecycle.distribution.residence_count() == 0);
        assert!(!lifecycle.locations.contains_key(&identity));
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
    }

    #[test]
    fn unpublish_with_remote_binding_tears_down_every_resident_destination() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        let outcome = lifecycle
            .unpublish(
                EndpointKey {
                    room: room(1),
                    participant: participant(1),
                },
                identity.publication_id,
                &registry,
                Instant::now(),
            )
            .unwrap();

        assert_eq!(
            effect_kinds(&outcome),
            [EffectKind::CandidateRemoved, EffectKind::Unpublished]
        );
        assert_eq!(
            outcome
                .signals
                .iter()
                .filter(|signal| signal.shard == ShardId::new(1))
                .map(|signal| effect_kind(&signal.effect))
                .collect::<Vec<_>>(),
            [EffectKind::CandidateRemoved]
        );
        assert!(withdrew_receivers(&outcome, 1));
        assert!(withdrew_mirror(&outcome, 1));
        assert!(lifecycle.distribution.residence_count() == 0);
        assert!(!lifecycle.catalog.contains(identity));
    }

    #[test]
    fn removing_a_subscriber_reconciles_its_tracks_and_releases_remote_destination() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(2),
            },
            &registry,
            Instant::now(),
        );
        assert_eq!(outcomes.len(), 1);
        assert_eq!(effect_kinds(&outcomes[0]), [EffectKind::CandidateRemoved]);
        assert!(withdrew_receivers(&outcomes[0], 1));
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn removing_a_publisher_retires_all_of_its_tracks_without_empty_generations() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let audio = publish_audio(&mut lifecycle, &registry, 1, 1).0;
        let video = local_track(&registry, TrackKind::Video, 1, 1, "video");
        let video_identity = TrackAncestry::from_track(&video);
        let _ = lifecycle.publish(video, &registry, Instant::now()).unwrap();
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::video(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(1),
            },
            &registry,
            Instant::now(),
        );

        assert_eq!(
            outcomes.len(),
            1,
            "all retiring tracks share one removal generation"
        );
        let publisher = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
        assert_eq!(
            outcomes[0]
                .demand
                .ended_sources
                .iter()
                .copied()
                .collect::<HashSet<_>>(),
            HashSet::from([audio, video_identity].map(|identity| PublicationSource {
                publication: identity.publication_id,
                publisher,
            }))
        );
        assert!(!lifecycle.catalog.contains(audio));
        assert!(!lifecycle.catalog.contains(video_identity));
        assert!(lifecycle.distribution.residence_count() == 0);
        assert!(lifecycle.locations.is_empty());
    }

    #[test]
    fn removing_unrelated_participant_emits_no_generation() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let _ = publish_audio(&mut lifecycle, &registry, 1, 1);
        let generation = lifecycle.generation;

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(2),
            },
            &registry,
            Instant::now(),
        );
        assert!(outcomes.is_empty());
        assert_eq!(lifecycle.generation, generation);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn subscriber_removed_from_registry_before_lifecycle_cleanup_does_not_leave_state() {
        let (mut lifecycle, mut registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        registry.remove_participant(&participant(2));

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(2),
            },
            &registry,
            Instant::now(),
        );
        assert_eq!(outcomes.len(), 1);
        assert!(effect_kinds(&outcomes[0]).is_empty());
        assert!(!residence(&lifecycle, identity, ShardId::new(1)).is_some());
        assert!(catalog_candidates(&lifecycle, identity).is_empty());
        assert!(granted_subscribers(&lifecycle, identity).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn generation_advances_once_per_reconciled_track() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let _ = publish_audio(&mut lifecycle, &registry, 1, 1);
        let video = local_track(&registry, TrackKind::Video, 1, 1, "video");
        let _ = lifecycle.publish(video, &registry, Instant::now()).unwrap();
        let before = lifecycle.generation;

        let outcomes = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        assert_eq!(outcomes.len(), 1);
        assert_eq!(lifecycle.generation, before + 1);
        assert_eq!(outcomes[0].generation, before + 1);
    }

    #[test]
    fn repeated_activation_and_deactivation_are_idempotent_at_the_lifecycle_boundary() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            Instant::now(),
        );

        let first_activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&first_activate).is_empty());
        assert_eq!(
            receiver_updates_on(&first_activate, 1),
            [identity.publication_id]
        );
        assert!(!has_ingress_demand(&first_activate, 1));

        let second_activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&second_activate).is_empty());
        assert!(!has_ingress_demand(&second_activate, 1));

        let first_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&first_deactivate).is_empty());
        assert!(withdrew_receivers(&first_deactivate, 1));

        let second_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&second_deactivate).is_empty());
        assert!(
            second_deactivate
                .affected_shards()
                .all(|shard| shard != ShardId::new(1))
        );
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn unsubscribing_a_missing_selector_is_a_true_noop() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let _ = publish_audio(&mut lifecycle, &registry, 1, 1);
        let generation = lifecycle.generation;

        let outcomes = lifecycle.unsubscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            &registry,
            Instant::now(),
        );

        assert!(outcomes.is_empty());
        assert_eq!(lifecycle.generation, generation);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn one_generation_orders_multiple_participant_transitions_by_participant_identity() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0), (3, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        // Add in reverse order so the assertion actually checks compilation order,
        // not insertion order in the topology.
        let _ = lifecycle.interests.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
        );
        let _ = lifecycle.interests.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
        );

        let outcome = lifecycle.reconcile(identity, &registry, Instant::now());
        let targets = outcome
            .signals
            .iter()
            .filter(|signal| matches!(signal.effect, ParticipantEffect::TrackCandidateAdded { .. }))
            .map(|signal| signal.participant)
            .collect::<Vec<_>>();

        assert_eq!(targets, vec![participant(2), participant(3)]);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn deterministic_multi_shard_state_machine_matches_a_simple_reference_model() {
        let (mut lifecycle, registry) =
            setup(3, &[(1, 1, 0), (2, 1, 1), (3, 1, 1), (4, 1, 2), (5, 1, 2)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        for subscriber in 2_u8..=5 {
            let _ = lifecycle.subscribe(
                room(1),
                participant(subscriber),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
                Instant::now(),
            );
        }

        let mut active = HashSet::<ParticipantId>::new();
        let mut state = 0x9e37_79b9_u32;

        for _ in 0..2_000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let seed = 2 + ((state >> 8) % 4) as u8;
            let should_activate = state & 1 == 0;
            let subscriber = participant(seed);

            if should_activate {
                let _ = lifecycle.activate(
                    room(1),
                    participant(1),
                    identity.publication_id,
                    EndpointKey {
                        room: room(1),
                        participant: subscriber,
                    },
                    &registry,
                    Instant::now(),
                );
                active.insert(subscriber);
            } else {
                let _ = lifecycle.deactivate(
                    room(1),
                    participant(1),
                    identity.publication_id,
                    EndpointKey {
                        room: room(1),
                        participant: subscriber,
                    },
                    &registry,
                    Instant::now(),
                );
                active.remove(&subscriber);
            }

            assert_eq!(
                granted_subscribers(&lifecycle, identity),
                active
                    .iter()
                    .map(|participant| Subscriber::Joined(EndpointKey {
                        room: room(1),
                        participant: *participant,
                    }))
                    .collect::<HashSet<_>>()
            );

            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn long_activation_churn_preserves_placement_and_state_invariants() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            Instant::now(),
        );

        for _ in 0..1_000 {
            let activate = lifecycle.activate(
                room(1),
                participant(1),
                identity.publication_id,
                endpoint(2, 1),
                &registry,
                Instant::now(),
            );
            assert!(effect_kinds(&activate).is_empty());
            assert_eq!(receiver_updates_on(&activate, 1), [identity.publication_id]);
            assert!(residence(&lifecycle, identity, ShardId::new(1)).is_some());
            assert_internal_invariants(&lifecycle, &registry);

            let deactivate = lifecycle.deactivate(
                room(1),
                participant(1),
                identity.publication_id,
                endpoint(2, 1),
                &registry,
                Instant::now(),
            );
            assert!(effect_kinds(&deactivate).is_empty());
            assert!(withdrew_receivers(&deactivate, 1));
            assert!(residence(&lifecycle, identity, ShardId::new(1)).is_some());
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn active_remote_views_do_not_install_worker_routes() {
        let (mut lifecycle, registry) = setup(3, &[(1, 1, 0), (2, 1, 1), (3, 1, 2)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        for subscriber in [2_u8, 3_u8] {
            let outcome = lifecycle
                .subscribe(
                    room(1),
                    participant(subscriber),
                    TrackSelector::audio(),
                    SelectionPolicy::All,
                    &registry,
                    Instant::now(),
                )
                .pop()
                .unwrap();
            let shard = usize::from(subscriber - 1);
            assert!(residence(&lifecycle, identity, ShardId::new(shard)) == Some(None));
            assert!(!has_ingress_demand(&outcome, shard));
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn teardown_reports_exact_receiver_and_mirror_withdrawals() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (_identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );

        let outcome = lifecycle
            .unsubscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        assert!(withdrew_receivers(&outcome, 1));
        assert!(withdrew_mirror(&outcome, 1));
    }

    #[test]
    fn every_candidate_effect_carries_the_stable_track_id() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
                Instant::now(),
            )
            .pop()
            .unwrap();
        let effect_track_id = outcome
            .signals
            .iter()
            .filter(|signal| signal.shard == ShardId::new(1))
            .find_map(|signal| match &signal.effect {
                ParticipantEffect::TrackCandidateAdded { track } => Some(track.id()),
                _ => None,
            });

        assert_eq!(effect_track_id, Some(identity.publication_id));
        assert!(receiver_updates_on(&outcome, 1).is_empty());
    }

    #[test]
    fn worker_activation_emits_publisher_demand_and_exact_receiver_changes() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
            Instant::now(),
        );

        let outcome = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(outcome.demand.ingress.is_empty());
        let receiver = registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id;
        let source = PublicationSource {
            publication: identity.publication_id,
            publisher: registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id,
        };
        let updates: Vec<_> = outcome
            .demand
            .receiver_demand
            .iter()
            .map(|(shard, update)| (*shard, update))
            .collect();
        assert_eq!(
            updates,
            [
                (
                    ShardId::new(0),
                    &ReceiverUpdate {
                        source,
                        receiver_changes: vec![],
                        remote_demand_change: Some(true)
                    }
                ),
                (
                    ShardId::new(1),
                    &ReceiverUpdate {
                        source,
                        receiver_changes: vec![ReceiverChange::Install(receiver)],
                        remote_demand_change: None
                    }
                ),
            ]
        );
    }
}
