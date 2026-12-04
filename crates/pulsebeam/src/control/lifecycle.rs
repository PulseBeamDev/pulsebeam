use std::{
    collections::{BTreeSet, HashMap, HashSet},
    num::NonZeroUsize,
};

use pulsebeam_fabric::source_selection;
use pulsebeam_runtime::time::Instant;
use vstd::prelude::*;

use crate::{
    control::{
        link::{Endpoint, EndpointChange, EndpointRole},
        permissions::{ResourcePermissions, SubscriptionSelector},
        registry::RoomRegistry,
        topology::{NamedTrack, Subscriber, TrackAncestry, TrackTopology},
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey},
    id::ShardId,
    participant::ParticipantEffect,
    route::fabric::{RtpSourceEncoding, ShardDataReady, local::Emission},
    shard_update::{PublicationHolder, PublicationSource, ReceiverChange, ReceiverUpdate},
    track::{Track, TrackSelector},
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

#[derive(Debug, Clone, Copy)]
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

#[derive(Debug, Clone, Copy, Default)]
struct TrackDestination {
    local_publisher: Option<ConnectionId>,
    link_endpoint: Option<Endpoint>,
    worker_interest: Option<ShardId>,
    wan_transit: bool,
    remote_receiver_demand: bool,
}

#[derive(Default)]
struct SourceDeliveries(HashMap<TrackAncestry, Vec<(ShardId, TrackDestination)>>);

impl SourceDeliveries {
    fn reserve(&mut self, identity: TrackAncestry, shard: ShardId) -> bool {
        let deliveries = self.0.entry(identity).or_default();
        let Err(position) = deliveries.binary_search_by_key(&shard, |&(shard, _)| shard) else {
            return false;
        };
        deliveries.insert(position, (shard, TrackDestination::default()));
        true
    }

    fn get(&self, key: &(TrackAncestry, ShardId)) -> Option<&TrackDestination> {
        let deliveries = self.0.get(&key.0)?;
        let position = deliveries
            .binary_search_by_key(&key.1, |&(shard, _)| shard)
            .ok()?;
        deliveries.get(position).map(|(_, delivery)| delivery)
    }

    fn get_mut(&mut self, key: &(TrackAncestry, ShardId)) -> Option<&mut TrackDestination> {
        let deliveries = self.0.get_mut(&key.0)?;
        let position = deliveries
            .binary_search_by_key(&key.1, |&(shard, _)| shard)
            .ok()?;
        deliveries.get_mut(position).map(|(_, delivery)| delivery)
    }

    fn contains_key(&self, key: &(TrackAncestry, ShardId)) -> bool {
        self.get(key).is_some()
    }

    fn for_source(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = (ShardId, TrackDestination)> + '_ {
        self.0.get(&identity).into_iter().flatten().copied()
    }

    fn remove(&mut self, key: &(TrackAncestry, ShardId)) {
        let std::collections::hash_map::Entry::Occupied(mut source) = self.0.entry(key.0) else {
            return;
        };
        if let Ok(position) = source
            .get()
            .binary_search_by_key(&key.1, |&(shard, _)| shard)
        {
            source.get_mut().remove(position);
        }
        if source.get().is_empty() {
            source.remove();
        }
    }

    fn remove_source(&mut self, identity: TrackAncestry) {
        self.0.remove(&identity);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.values().map(Vec::len).sum()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(super) enum TrackLifecycleOperation {
    MediaRelation {
        publisher: ConnectionId,
        binding: crate::route::fabric::WorkerMediaRelation,
        encoding: Option<RtpSourceEncoding>,
        emission: Emission,
        policy: super::fabric_workers::MediaPolicy,
    },
    WithdrawWorkerMedia {
        shard: ShardId,
        origin: ShardId,
        publication: PublicationKey,
    },
    LinkEndpoint(EndpointChange),
    EndLocalPublication {
        shard: ShardId,
        end: PublicationSource,
    },
    InstallFeedback {
        shard: ShardId,
        target: Endpoint,
    },
    WanTransit {
        shard: ShardId,
        source: PublicationSource,
        enabled: bool,
    },
    EndMirror(PublicationHolder),
    ReceiverUpdate {
        shard: ShardId,
        update: ReceiverUpdate,
    },
    ParticipantEffect {
        shard: ShardId,
        connection: ConnectionId,
        residence: Option<PublicationHolder>,
        #[cfg(test)]
        participant: ParticipantId,
        effect: ParticipantEffect,
    },
}

pub(crate) struct TrackLifecycleOutcome {
    pub(crate) generation: u64,
    pub(super) operations: Vec<TrackLifecycleOperation>,
}

struct TrackLifecycleStager {
    generation: u64,
    operations: Vec<TrackLifecycleOperation>,
}

impl TrackLifecycleStager {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            operations: Vec::new(),
        }
    }

    fn transit(&mut self, shard: ShardId, source: PublicationSource, enabled: bool) {
        self.operations.push(TrackLifecycleOperation::WanTransit {
            shard,
            source,
            enabled,
        });
    }

    fn endpoint(&mut self, change: EndpointChange) {
        self.operations
            .push(TrackLifecycleOperation::LinkEndpoint(change));
    }

    fn receivers(&mut self, shard: ShardId, update: ReceiverUpdate) {
        if !update.is_empty() {
            self.operations
                .push(TrackLifecycleOperation::ReceiverUpdate { shard, update });
        }
    }

    fn participant(
        &mut self,
        location: BoundParticipantLocation,
        effect: ParticipantEffect,
        residence: Option<PublicationHolder>,
    ) {
        self.operations
            .push(TrackLifecycleOperation::ParticipantEffect {
                shard: location.shard,
                connection: location.connection,
                residence,
                #[cfg(test)]
                participant: location.participant,
                effect,
            });
    }

    fn finish(self) -> TrackLifecycleOutcome {
        TrackLifecycleOutcome {
            generation: self.generation,
            operations: self.operations,
        }
    }
}

struct DesiredTrackState {
    track: Track,
    origin: Option<BoundParticipantLocation>,
    transit: Option<ShardId>,
    candidates: HashSet<Subscriber>,
    bindings: HashSet<Subscriber>,
    locations: HashMap<Subscriber, BoundParticipantLocation>,
}

impl DesiredTrackState {
    fn candidate_remote_shards(&self) -> Vec<ShardId> {
        let mut shards = self
            .candidates
            .iter()
            .filter_map(|participant| self.locations.get(participant))
            .map(|location| location.shard)
            .chain(self.transit)
            .filter(|shard| self.origin.is_none_or(|origin| *shard != origin.shard))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        shards.sort_by_key(|shard| shard.index());
        shards
    }

    fn active_remote_shards(&self) -> Vec<ShardId> {
        let mut shards = self
            .bindings
            .iter()
            .filter_map(|participant| self.locations.get(participant))
            .map(|location| location.shard)
            .chain(self.transit)
            .filter(|shard| self.origin.is_none_or(|origin| *shard != origin.shard))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        shards.sort_by_key(|shard| shard.index());
        shards
    }
}

#[derive(Clone, Copy)]
struct LocalRtpSource {
    encoding: RtpSourceEncoding,
    incarnation: std::num::NonZeroU64,
    emission: Emission,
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

pub(super) struct AcceptedOrderedReadiness {
    pub(super) previous: Option<ShardDataReady>,
}

pub(crate) struct TrackLifecycle {
    topology: TrackTopology,
    ingress: HashMap<TrackAncestry, pulsebeam_link::NetworkId>,
    transit: HashMap<TrackAncestry, ShardId>,
    routed_ingress: HashMap<TrackAncestry, RoutedIngress>,
    local_rtp_sources: HashMap<
        TrackAncestry,
        arrayvec::ArrayVec<LocalRtpSource, { crate::track::MAX_SIMULCAST_LAYERS }>,
    >,
    placements: SourceDeliveries,
    ordered_receivers: HashMap<ConnectionId, HashMap<u64, ShardDataReady>>,
    candidates: HashMap<TrackAncestry, HashSet<Subscriber>>,
    bindings: HashMap<TrackAncestry, HashSet<Subscriber>>,
    // Removal effects still need the applied endpoint after its subscription is gone.
    locations: HashMap<TrackAncestry, HashMap<Subscriber, BoundParticipantLocation>>,
    generation: u64,
}

impl TrackLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            topology: TrackTopology::default(),
            ingress: HashMap::new(),
            transit: HashMap::new(),
            routed_ingress: HashMap::new(),
            local_rtp_sources: HashMap::new(),
            placements: SourceDeliveries::default(),
            ordered_receivers: HashMap::new(),
            candidates: HashMap::new(),
            bindings: HashMap::new(),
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

    pub(crate) fn publish(
        &mut self,
        track: Track,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let meta = track.meta();
        Self::bound_publisher(meta, registry)?;
        let connection = meta.connection_id;
        let identity = self.topology.publish(track)?;
        crate::log::publication_event(
            identity.room_id.project,
            connection,
            identity.publication_id,
            None,
        );
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn record_ordered_receiver(
        &mut self,
        source_room: ProjectRoomKey,
        ready: ShardDataReady,
    ) -> Option<AcceptedOrderedReadiness> {
        if !self.ordered_receiver_is_desired(source_room, ready) {
            return None;
        }
        let receivers = self
            .ordered_receivers
            .entry(ready.receiver.connection)
            .or_default();
        if receivers.get(&ready.reference).is_some_and(|previous| {
            *previous == ready || previous.receiver.branch > ready.receiver.branch
        }) {
            return None;
        }
        Some(AcceptedOrderedReadiness {
            previous: receivers.insert(ready.reference, ready),
        })
    }

    pub(super) fn ordered_receiver_is_desired(
        &self,
        source_room: ProjectRoomKey,
        ready: ShardDataReady,
    ) -> bool {
        self.topology.owned_reference_enabled(
            source_room,
            Subscriber::Connection(ready.receiver.connection),
            ready.reference,
            ready.binding.publication,
        )
    }

    pub(super) fn ordered_receivers(
        &self,
        connection: ConnectionId,
    ) -> impl Iterator<Item = ShardDataReady> + '_ {
        self.ordered_receivers
            .get(&connection)
            .into_iter()
            .flat_map(|by_ref| by_ref.values().copied())
    }

    pub(super) fn withdraw_ordered_receiver(
        &mut self,
        connection: ConnectionId,
        reference: u64,
    ) -> Option<ShardDataReady> {
        let receivers = self.ordered_receivers.get_mut(&connection)?;
        let previous = receivers.remove(&reference);
        if receivers.is_empty() {
            self.ordered_receivers.remove(&connection);
        }
        previous
    }

    pub(super) fn withdraw_ordered_connection(
        &mut self,
        connection: ConnectionId,
    ) -> Vec<ShardDataReady> {
        self.ordered_receivers
            .remove(&connection)
            .into_iter()
            .flat_map(HashMap::into_values)
            .collect()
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
        let track = self.topology.track(identity)?;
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
                .topology
                .track(identity)
                .is_some_and(|existing| same_ingress_track(existing, &track))
        {
            routed.receivers = None;
        } else {
            self.topology.publish(track)?;
            self.ingress.insert(identity, peer);
        }
        Some(self.reconcile(identity, registry, now))
    }

    /// A routed track is visible only to the connections with verified demand.
    /// Transit can keep a shard resident without making the source discoverable.
    pub(super) fn reconcile_routed_ingress(
        &mut self,
        track: Track,
        peer: pulsebeam_link::NetworkId,
        receivers: HashSet<ConnectionId>,
        relay: Option<ShardId>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry::from_track(&track);
        let endpoint = EndpointKey {
            room: identity.room_id,
            participant: identity.publisher,
        };
        if registry.get_endpoint(endpoint).is_some() || (receivers.is_empty() && relay.is_none()) {
            return self.withdraw_routed_ingress(endpoint, identity.publication_id, registry, now);
        }
        let scoped = if let Some(existing) = self.topology.track(identity) {
            if self.ingress.get(&identity) != Some(&peer) || !same_ingress_track(existing, &track) {
                return None;
            }
            self.routed_ingress
                .get(&identity)
                .is_some_and(|routed| routed.receivers.is_some())
        } else {
            self.topology.publish(track)?;
            self.ingress.insert(identity, peer);
            true
        };
        let desired = RoutedIngress {
            receivers: scoped.then_some(receivers),
            transit: relay,
        };
        if self.routed_ingress.get(&identity) == Some(&desired) {
            return None;
        }
        self.routed_ingress.insert(identity, desired);
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn has_routed_ingress(
        &self,
        endpoint: EndpointKey,
        publication: PublicationKey,
        publisher: ConnectionId,
        peer: pulsebeam_link::NetworkId,
    ) -> bool {
        let identity = TrackAncestry {
            room_id: endpoint.room,
            publisher: endpoint.participant,
            publication_id: publication,
        };
        self.routed_ingress.contains_key(&identity)
            && self.ingress.get(&identity) == Some(&peer)
            && self
                .topology
                .track(identity)
                .is_some_and(|track| track.meta().connection_id == publisher)
    }

    pub(super) fn withdraw_routed_ingress(
        &mut self,
        endpoint: EndpointKey,
        publication: PublicationKey,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry {
            room_id: endpoint.room,
            publication_id: publication,
            publisher: endpoint.participant,
        };
        let routed = self.routed_ingress.remove(&identity)?;
        if routed.receivers.is_some() {
            self.unpublish(endpoint, publication, registry, now)
        } else {
            Some(self.reconcile(identity, registry, now))
        }
    }

    pub(super) fn uses_routed_receive(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> bool {
        self.topology
            .source(room, publication)
            .is_some_and(|track| {
                self.routed_ingress
                    .contains_key(&TrackAncestry::from_track(track))
            })
    }

    fn routed_visible(&self, identity: TrackAncestry, subscriber: Option<ConnectionId>) -> bool {
        self.routed_ingress
            .get(&identity)
            .and_then(|routed| routed.receivers.as_ref())
            .is_none_or(|receivers| {
                subscriber.is_some_and(|connection| receivers.contains(&connection))
            })
    }

    fn transit_shard(&self, identity: TrackAncestry) -> Option<ShardId> {
        self.routed_ingress
            .get(&identity)
            .and_then(|routed| routed.transit)
            .or_else(|| self.transit.get(&identity).copied())
    }

    /// Add or remove a shard demand for an already authorized network source.
    /// Transit uses the normal child receipt path without inventing a subscriber.
    pub(super) fn set_wan_transit(
        &mut self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        upstream: pulsebeam_link::NetworkId,
        shard: Option<ShardId>,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry::from_track(self.topology.source(room, publication)?);
        if self.routed_ingress.contains_key(&identity)
            || self.ingress.get(&identity) != Some(&upstream)
            || self.transit.get(&identity).copied() == shard
        {
            return None;
        }
        if let Some(shard) = shard {
            if self.transit.len() >= super::controller::peer_ownership::relay::LIMIT
                && !self.transit.contains_key(&identity)
            {
                return None;
            }
            self.transit.insert(identity, shard);
        } else {
            self.transit.remove(&identity);
        }
        Some(self.reconcile(identity, registry, now))
    }

    pub(super) fn wan_transit_demands(
        &self,
    ) -> impl Iterator<Item = (ProjectRoomKey, PublicationKey, pulsebeam_link::NetworkId)> + '_
    {
        self.transit.keys().filter_map(|identity| {
            Some((
                identity.room_id,
                identity.publication_id,
                *self.ingress.get(identity)?,
            ))
        })
    }

    pub(super) fn ingress_sources(
        &self,
        endpoint: EndpointKey,
    ) -> impl Iterator<Item = (&Track, pulsebeam_link::NetworkId)> {
        self.topology
            .sources_by_publisher(endpoint)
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
        let track = self.topology.source(room, publication)?;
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

        if !self.topology.contains(identity) {
            return None;
        }

        let mut stager = TrackLifecycleStager::new(self.next_generation());
        self.stage_track_removal(identity, registry, &mut stager);

        self.local_rtp_sources.remove(&identity);
        self.transit.remove(&identity);
        self.routed_ingress.remove(&identity);
        let removed = self.topology.unpublish(identity);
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
        self.release_placements(identity);
        Some(stager.finish())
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
        let _ = self.topology.activate(identity, subscriber);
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
        let _ = self.topology.deactivate(identity, subscriber);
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
        let identities = self.topology.matching_tracks(room_id, &selector.0);
        let _ = self
            .topology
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
        let identities = self.topology.matching_tracks(room_id, &selector.0);
        if self
            .topology
            .remove_matching(room_id, subscriber, selector)
            .is_none()
        {
            return Vec::new();
        }
        self.reconcile_all(identities, registry, now)
    }

    pub(super) fn catalog_version(&self) -> u64 {
        self.topology.catalog_version()
    }

    pub(super) fn enabled_exact_subscribers(
        &self,
        track: &Track,
    ) -> impl Iterator<Item = ConnectionId> + '_ {
        self.topology
            .enabled_exact_subscribers(track.meta().room, track.id())
    }

    pub(super) fn has_local_subscriber(&self, room: ProjectRoomKey) -> bool {
        self.topology.has_local_subscriber(room)
    }

    pub(super) fn room_catalog_version(&self, room: ProjectRoomKey) -> u64 {
        self.topology.room_catalog_version(room)
    }

    pub(super) fn publisher_sources(
        &self,
        room: ProjectRoomKey,
        publisher: ParticipantId,
        connection: ConnectionId,
    ) -> impl Iterator<Item = &Track> {
        self.topology.publisher_sources(room, publisher, connection)
    }

    #[cfg(test)]
    pub(super) fn sources_in_room(&self, room_id: ProjectRoomKey) -> impl Iterator<Item = &Track> {
        self.topology.sources_in_room(room_id)
    }

    pub(super) fn source_exact(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Option<&Track> {
        self.topology.source(room, publication)
    }

    pub(crate) fn network_source(
        &self,
        room_id: ProjectRoomKey,
        track: PublicationKey,
        registry: &RoomRegistry,
    ) -> Option<ShardId> {
        let source = self.topology.source(room_id, track)?;
        if self
            .ingress
            .contains_key(&TrackAncestry::from_track(source))
        {
            return None;
        }
        Some(Self::bound_publisher(source.meta(), registry)?.shard_id)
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

    pub(crate) fn allows_network_reverse(
        &self,
        room: ProjectRoomKey,
        track: PublicationKey,
        shard: ShardId,
        registry: &RoomRegistry,
    ) -> bool {
        self.network_source(room, track, registry)
            .is_some_and(|origin| origin != shard)
            && self
                .topology
                .source(room, track)
                .is_some_and(crate::track::Track::requires_reverse_route)
    }

    pub(super) fn allows_ingress_reverse(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        shard: ShardId,
        peer: pulsebeam_link::NetworkId,
    ) -> bool {
        let Some(track) = self.topology.source(room, publication) else {
            return false;
        };
        let identity = TrackAncestry::from_track(track);
        self.ingress.get(&identity) == Some(&peer)
            && track.requires_reverse_route()
            && self
                .placements
                .get(&(identity, shard))
                .is_some_and(|destination| {
                    destination.link_endpoint
                        == Some(Endpoint {
                            shard,
                            room,
                            publication: track.id(),
                            role: EndpointRole::Ingress(peer),
                        })
                })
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
        let next = self.topology.scan_named_sources(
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
        let next = self.topology.scan_named_sources(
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
        let sources = self.topology.exact_named_sources(
            endpoint.room,
            endpoint.participant,
            kind,
            track_id,
        )?;
        source_selection::select(sources.map(|track| {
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
            (track, routed, scope)
        }))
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
        let source = self.topology.source(source_room, track)?;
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
        let identities = self
            .topology
            .matching_tracks(request.source_room, &TrackSelector::track(request.track).0);
        if !self.topology.set_owned_scoped(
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
        let Some(subscription) = self.topology.remove_owned(room_id, subscriber, reference) else {
            return Vec::new();
        };
        let identities = self
            .topology
            .matching_tracks(room_id, &subscription.selector);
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
        let topology = &self.topology;
        let retiring = endpoint
            .zip(connection)
            .into_iter()
            .flat_map(|(endpoint, connection)| {
                topology.publisher_sources(endpoint.room, endpoint.participant, connection)
            })
            .map(TrackAncestry::from_track)
            .filter(|identity| !self.ingress.contains_key(identity))
            .collect::<Vec<_>>();

        let mut outcomes = Vec::new();
        if !retiring.is_empty() {
            let mut stager = TrackLifecycleStager::new(self.next_generation());
            for identity in retiring.iter().copied() {
                self.stage_track_removal(identity, registry, &mut stager);
            }
            outcomes.push(stager.finish());
        }

        let mut affected = HashSet::new();
        for subscriber in endpoint
            .map(Subscriber::Joined)
            .into_iter()
            .chain(connection.map(Subscriber::Connection))
        {
            self.topology.remove_subscriber(subscriber, |source| {
                affected.insert(source);
            });
        }

        for identity in retiring {
            self.local_rtp_sources.remove(&identity);
            let removed = self.topology.unpublish(identity);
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
            self.release_placements(identity);
        }

        affected.retain(|identity| self.topology.contains(*identity));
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
        let mut stager = TrackLifecycleStager::new(self.next_generation());
        if !self.ingress.contains_key(&identity) && self.local_origin(identity, registry).is_none()
        {
            return stager.finish();
        }
        let desired = self.desired_state(identity, registry);

        let initializing = desired
            .candidate_remote_shards()
            .into_iter()
            .chain(desired.origin.map(|origin| origin.shard))
            .filter(|&shard| self.placements.reserve(identity, shard))
            .collect::<BTreeSet<_>>();

        let mut receiver_changes = self.receiver_changes(identity, &desired);
        self.stage_participant_transitions(identity, &desired, registry, &mut stager);
        self.reconcile_remote_residency(identity, &desired, &mut receiver_changes, &mut stager);
        self.stage_active_views(
            identity,
            &desired,
            &initializing,
            receiver_changes,
            &mut stager,
        );

        self.candidates.insert(identity, desired.candidates);
        self.bindings.insert(identity, desired.bindings);
        self.locations.insert(identity, desired.locations);
        #[cfg(debug_assertions)]
        self.assert_committed_track(identity, registry);
        stager.finish()
    }

    #[cfg(debug_assertions)]
    #[allow(
        clippy::expect_used,
        reason = "a completed reconciliation retains the published track and its bound participants"
    )]
    fn assert_committed_track(&self, identity: TrackAncestry, registry: &RoomRegistry) {
        let track = self.topology.track(identity).expect("committed track");
        let candidates = self
            .candidates
            .get(&identity)
            .expect("committed candidates");
        let bindings = self.bindings.get(&identity).expect("committed bindings");
        debug_assert!(
            bindings.is_subset(candidates),
            "bindings must be candidates"
        );
        debug_assert!(!candidates.contains(&Subscriber::Joined(EndpointKey {
            room: identity.room_id,
            participant: identity.publisher,
        })));
        let origin = self
            .local_origin(identity, registry)
            .map(|origin| origin.shard);
        let mut candidate_shards = origin.into_iter().collect::<HashSet<_>>();
        let mut active_shards = HashSet::new();
        if let Some(shard) = self.transit_shard(identity) {
            debug_assert!(origin.is_none());
            candidate_shards.insert(shard);
            active_shards.insert(shard);
        }
        for participant in candidates {
            let location = BoundParticipantLocation::for_subscriber(registry, *participant)
                .expect("retained candidate must remain bound in its admitted room");
            candidate_shards.insert(location.shard);
            if bindings.contains(participant) {
                active_shards.insert(location.shard);
            }
        }
        for shard in candidate_shards {
            let destination = self
                .placements
                .get(&(identity, shard))
                .expect("committed candidate shard must retain its placement");
            debug_assert_eq!(
                destination.link_endpoint.is_some(),
                if Some(shard) == origin {
                    track.requires_reverse_route()
                } else {
                    origin.is_none() && active_shards.contains(&shard)
                },
                "link routes exist for the local reverse leg or active WAN ingress"
            );
            debug_assert_eq!(
                destination.worker_interest,
                origin.filter(|&origin| shard != origin && active_shards.contains(&shard))
            );
        }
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
        let track = self.topology.track(identity)?;
        BoundParticipantLocation::new(
            identity.publisher,
            Self::bound_publisher(track.meta(), registry)?,
        )
    }

    #[allow(
        clippy::expect_used,
        reason = "reconciliation targets a retained publication"
    )]
    fn desired_state(&self, identity: TrackAncestry, registry: &RoomRegistry) -> DesiredTrackState {
        let track = self
            .topology
            .track(identity)
            .expect("reconcile must target a published track")
            .clone();
        let origin = self.local_origin(identity, registry);

        let publisher_meta = registry.get_endpoint(EndpointKey {
            room: identity.room_id,
            participant: identity.publisher,
        });
        let publisher = Some(identity.publisher.as_str());
        let mut locations = HashMap::new();
        let candidates = self
            .topology
            .candidate_subscribers(identity)
            .filter_map(|subscriber| {
                let location = BoundParticipantLocation::for_subscriber(registry, subscriber)?;
                if location.connection
                    == origin.map_or_else(|| track.meta().connection_id, |origin| origin.connection)
                    || origin.is_none() && publisher_meta.is_some()
                    || !self.routed_visible(identity, Some(location.connection))
                {
                    return None;
                }
                let meta = registry.get_incarnation(location.participant, location.connection)?;
                if meta.scope.project != identity.room_id.project {
                    return None;
                }
                let allowed = meta.authorization.as_ref().map_or_else(
                    || {
                        origin.is_some()
                            && meta.profile == super::controller::SignalingProtocol::State
                    },
                    |lease| {
                        if meta.scope.joined_room() == Some(identity.room_id) {
                            lease.permissions().allows_source(
                                pulsebeam_core::auth::grants::Action::Subscribe,
                                publisher,
                                &track,
                            )
                        } else {
                            (origin.is_none()
                                || publisher_meta
                                    .is_some_and(|source| source.authorization.is_some()))
                                && lease.permissions().allows_source_at_room(
                                    pulsebeam_core::auth::grants::Action::Subscribe,
                                    identity.room_id.room.as_str(),
                                    publisher,
                                    &track,
                                )
                        }
                    },
                );
                if !allowed {
                    return None;
                }
                locations.insert(subscriber, location);
                Some(subscriber)
            })
            .collect::<HashSet<_>>();

        let bindings = self
            .topology
            .active_subscribers(identity)
            .filter(|participant| candidates.contains(participant))
            .collect::<HashSet<_>>();

        DesiredTrackState {
            track,
            origin,
            transit: self.transit_shard(identity).filter(|_| origin.is_none()),
            candidates,
            bindings,
            locations,
        }
    }

    fn stage_participant_transitions(
        &self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        registry: &RoomRegistry,
        stager: &mut TrackLifecycleStager,
    ) {
        let previous_candidates = self.candidates.get(&identity).cloned().unwrap_or_default();
        let previous_bindings = self.bindings.get(&identity).cloned().unwrap_or_default();

        // Remove active state before removing candidate state. Sort participant
        // transitions so one semantic generation always compiles to one operation order.
        let previous = self.locations.get(&identity);
        let mut removed_bindings = previous_bindings
            .difference(&desired.bindings)
            .copied()
            .collect::<Vec<_>>();
        removed_bindings.sort();
        for participant in removed_bindings {
            self.stage_track_effect(
                identity,
                previous.and_then(|locations| locations.get(&participant)),
                registry,
                stager,
                ParticipantEffect::TrackUnsubscribed {
                    publication_id: identity.publication_id,
                },
            );
        }

        let mut removed_candidates = previous_candidates
            .difference(&desired.candidates)
            .copied()
            .collect::<Vec<_>>();
        removed_candidates.sort();
        for participant in removed_candidates {
            self.stage_track_effect(
                identity,
                previous.and_then(|locations| locations.get(&participant)),
                registry,
                stager,
                ParticipantEffect::TrackCandidateRemoved {
                    publication_id: identity.publication_id,
                    reason: crate::participant::effect::TrackRemoval::Withdrawn,
                },
            );
        }

        // Establish candidate state before activating it.
        let mut added_candidates = desired
            .candidates
            .difference(&previous_candidates)
            .copied()
            .collect::<Vec<_>>();
        added_candidates.sort();
        for participant in added_candidates {
            self.stage_track_effect(
                identity,
                desired.locations.get(&participant),
                registry,
                stager,
                ParticipantEffect::TrackCandidateAdded {
                    track: Box::new(desired.track.clone()),
                },
            );
        }

        let mut added_bindings = desired
            .bindings
            .difference(&previous_bindings)
            .copied()
            .collect::<Vec<_>>();
        added_bindings.sort();
        for participant in added_bindings {
            debug_assert!(desired.candidates.contains(&participant));
            self.stage_track_effect(
                identity,
                desired.locations.get(&participant),
                registry,
                stager,
                ParticipantEffect::TrackSubscribed {
                    publication_id: identity.publication_id,
                },
            );
        }
    }

    fn reconcile_remote_residency(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        receiver_changes: &mut HashMap<ShardId, Vec<ReceiverChange>>,
        stager: &mut TrackLifecycleStager,
    ) {
        let candidate_shards = desired.candidate_remote_shards();
        let active_shards = desired.active_remote_shards();
        let destinations =
            self.remote_destinations(identity, desired.origin.map(|origin| origin.shard));

        for (shard, destination) in destinations {
            let active = active_shards.contains(&shard);
            if !candidate_shards.contains(&shard) {
                let changes = receiver_changes.remove(&shard).unwrap_or_default();
                self.stage_shard_withdrawal(identity, shard, destination, changes, stager);
                self.placements.remove(&(identity, shard));
                continue;
            }
            if let Some(origin) = desired.origin {
                self.reconcile_link_endpoint(identity, shard, None, stager);
                if let Some(previous) = destination.worker_interest
                    && (!active || previous != origin.shard)
                {
                    stager
                        .operations
                        .push(TrackLifecycleOperation::WithdrawWorkerMedia {
                            shard,
                            origin: previous,
                            publication: identity.publication_id,
                        });
                }
                self.set_worker_interest(identity, shard, active.then_some(origin.shard));
                continue;
            }
            let ingress = self.ingress.get(&identity).copied();
            debug_assert!(
                ingress.is_some(),
                "a remote publication has an authorized ingress"
            );
            let endpoint = ingress.filter(|_| active).map(|peer| Endpoint {
                shard,
                room: identity.room_id,
                publication: identity.publication_id,
                role: EndpointRole::Ingress(peer),
            });
            self.reconcile_link_endpoint(identity, shard, endpoint, stager);
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "active views are staged only after their origin and remote placements are reserved"
    )]
    fn stage_origin_view(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        initializing: bool,
        remote_receiver_demand: bool,
        receiver_changes: Vec<ReceiverChange>,
        stager: &mut TrackLifecycleStager,
    ) -> Option<Endpoint> {
        let origin = desired.origin?;
        let placement = self
            .placements
            .get(&(identity, origin.shard))
            .copied()
            .expect("origin placement must exist before staging its track view");
        let feedback = desired.track.requires_reverse_route().then_some(Endpoint {
            shard: origin.shard,
            room: identity.room_id,
            publication: identity.publication_id,
            role: EndpointRole::Feedback,
        });
        self.reconcile_link_endpoint(identity, origin.shard, feedback, stager);

        stager.receivers(
            origin.shard,
            ReceiverUpdate {
                source: PublicationSource::from(&desired.track),
                receiver_changes,
                remote_demand_change: (placement.remote_receiver_demand != remote_receiver_demand)
                    .then_some(remote_receiver_demand),
            },
        );
        let destination =
            self.reconcile_transit(identity, origin.shard, origin.connection, false, stager);
        destination.local_publisher = Some(origin.connection);
        destination.remote_receiver_demand = remote_receiver_demand;

        if initializing {
            if let Some(target) = feedback {
                stager
                    .operations
                    .push(TrackLifecycleOperation::InstallFeedback {
                        shard: origin.shard,
                        target,
                    });
            }
            stager.participant(
                origin,
                ParticipantEffect::TrackPublished {
                    publication_id: identity.publication_id,
                },
                None,
            );
        }
        feedback
    }

    #[allow(
        clippy::expect_used,
        reason = "candidate placements are reserved before staging"
    )]
    fn stage_active_views(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        initializing: &BTreeSet<ShardId>,
        mut receiver_changes: HashMap<ShardId, Vec<ReceiverChange>>,
        stager: &mut TrackLifecycleStager,
    ) {
        let active = desired.active_remote_shards();
        let feedback = desired.origin.and_then(|origin| {
            self.stage_origin_view(
                identity,
                desired,
                initializing.contains(&origin.shard),
                !active.is_empty(),
                receiver_changes.remove(&origin.shard).unwrap_or_default(),
                stager,
            )
        });
        let data = match &desired.track {
            Track::Data(data) => data
                .fabric_source
                .map(|incarnation| (incarnation, None, Emission::data(data.record_dd))),
            _ => None,
        };
        let sources = self
            .local_rtp_sources
            .get(&identity)
            .cloned()
            .unwrap_or_default();
        let rtp = sources
            .iter()
            .map(|source| (source.incarnation, Some(source.encoding), source.emission));
        for shard in desired.candidate_remote_shards() {
            let destination = self
                .placements
                .get(&(identity, shard))
                .copied()
                .expect("candidate remote shard must have a reserved placement");
            debug_assert_eq!(
                destination.link_endpoint.is_some() || destination.worker_interest.is_some(),
                active.contains(&shard)
            );

            stager.receivers(
                shard,
                ReceiverUpdate {
                    source: PublicationSource::from(&desired.track),
                    receiver_changes: receiver_changes.remove(&shard).unwrap_or_default(),
                    remote_demand_change: None,
                },
            );
            self.reconcile_transit(
                identity,
                shard,
                desired.track.meta().connection_id,
                desired.transit == Some(shard),
                stager,
            );
            if initializing.contains(&shard)
                && let Some(target) = feedback
            {
                stager
                    .operations
                    .push(TrackLifecycleOperation::InstallFeedback { shard, target });
            }
            let Some(origin) = desired.origin.filter(|_| active.contains(&shard)) else {
                continue;
            };
            for (incarnation, encoding, emission) in data.into_iter().chain(rtp.clone()) {
                let binding = crate::route::fabric::WorkerMediaRelation {
                    destination: shard,
                    publication: identity.publication_id,
                    origin: origin.shard,
                    incarnation,
                };
                use super::fabric_workers::MediaPolicy;
                let policy = match &desired.track {
                    Track::Data(data) if data.lane == crate::track::DataLane::Ordered => {
                        MediaPolicy::Ordered
                    }
                    Track::Data(_) => MediaPolicy::Unsequenced,
                    _ => MediaPolicy::Rtp,
                };
                stager
                    .operations
                    .push(TrackLifecycleOperation::MediaRelation {
                        publisher: origin.connection,
                        binding,
                        encoding,
                        emission,
                        policy,
                    });
            }
        }
    }

    fn held_receivers(&self, identity: TrackAncestry) -> BTreeSet<(ShardId, ConnectionId)> {
        let locations = self.locations.get(&identity);
        self.bindings
            .get(&identity)
            .into_iter()
            .flatten()
            .filter_map(|subscriber| locations?.get(subscriber))
            .map(|location| (location.shard, location.connection))
            .collect()
    }

    fn receiver_changes(
        &self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
    ) -> HashMap<ShardId, Vec<ReceiverChange>> {
        let previous = self.held_receivers(identity);
        let next: BTreeSet<_> = desired
            .bindings
            .iter()
            .filter_map(|subscriber| desired.locations.get(subscriber))
            .map(|location| (location.shard, location.connection))
            .collect();
        let mut changes: HashMap<_, Vec<_>> = HashMap::new();
        for &(shard, connection) in previous.difference(&next) {
            changes
                .entry(shard)
                .or_default()
                .push(ReceiverChange::Withdraw(connection));
        }
        for &(shard, connection) in next.difference(&previous) {
            changes
                .entry(shard)
                .or_default()
                .push(ReceiverChange::Install(connection));
        }
        changes
    }

    fn stage_shard_withdrawal(
        &self,
        identity: TrackAncestry,
        shard: ShardId,
        destination: TrackDestination,
        receiver_changes: Vec<ReceiverChange>,
        stager: &mut TrackLifecycleStager,
    ) {
        debug_assert!(
            receiver_changes
                .iter()
                .all(|change| matches!(change, ReceiverChange::Withdraw(_)))
        );
        let Some(track) = self.topology.track(identity) else {
            debug_assert!(
                false,
                "withdrawing a delivery requires its issued publication"
            );
            return;
        };
        let source = PublicationSource::from(track);
        stager.receivers(
            shard,
            ReceiverUpdate {
                source,
                receiver_changes,
                remote_demand_change: destination.remote_receiver_demand.then_some(false),
            },
        );
        if destination.wan_transit {
            stager.transit(shard, source, false);
        }
        if let Some(origin) = destination.worker_interest {
            stager
                .operations
                .push(TrackLifecycleOperation::WithdrawWorkerMedia {
                    shard,
                    origin,
                    publication: identity.publication_id,
                });
        }
        if let Some(endpoint) = destination.link_endpoint {
            stager.endpoint(EndpointChange::Withdraw(endpoint));
        }
        if let Some(publisher) = destination.local_publisher {
            stager
                .operations
                .push(TrackLifecycleOperation::EndLocalPublication {
                    shard,
                    end: PublicationSource {
                        publication: identity.publication_id,
                        publisher,
                    },
                });
            return;
        }
        stager
            .operations
            .push(TrackLifecycleOperation::EndMirror(PublicationHolder {
                shard,
                publication: source.publication,
                publisher: source.publisher,
            }));
    }

    fn stage_track_effect(
        &self,
        identity: TrackAncestry,
        location: Option<&BoundParticipantLocation>,
        registry: &RoomRegistry,
        stager: &mut TrackLifecycleStager,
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
        let participant = location.participant;
        let requires_placement = matches!(
            effect,
            ParticipantEffect::TrackCandidateAdded { .. }
                | ParticipantEffect::TrackSubscribed { .. }
        );
        if !self.placements.contains_key(&(identity, location.shard)) {
            if requires_placement {
                debug_assert!(
                    false,
                    "a live lifecycle participant must have a track placement: identity={identity:?} participant={participant:?} shard={:?} effect={effect:?}",
                    location.shard,
                );
            }
            return;
        }

        let residence = if matches!(effect, ParticipantEffect::TrackCandidateAdded { .. }) {
            self.local_origin(identity, registry)
                .filter(|origin| origin.shard != location.shard)
                .map(|origin| PublicationHolder {
                    shard: location.shard,
                    publication: identity.publication_id,
                    publisher: origin.connection,
                })
        } else {
            None
        };
        stager.participant(location, effect, residence);
    }

    fn stage_track_removal(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        stager: &mut TrackLifecycleStager,
    ) {
        let held_receivers = self.held_receivers(identity);
        let locations = self.locations.remove(&identity).unwrap_or_default();
        let bindings = self.bindings.remove(&identity).unwrap_or_default();
        let candidates = self.candidates.remove(&identity).unwrap_or_default();

        let mut bindings = bindings.into_iter().collect::<Vec<_>>();
        bindings.sort();
        for participant in bindings {
            self.stage_track_effect(
                identity,
                locations.get(&participant),
                registry,
                stager,
                ParticipantEffect::TrackUnsubscribed {
                    publication_id: identity.publication_id,
                },
            );
        }

        let mut candidates = candidates.into_iter().collect::<Vec<_>>();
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
            self.stage_track_effect(
                identity,
                location,
                registry,
                stager,
                ParticipantEffect::TrackCandidateRemoved {
                    publication_id: identity.publication_id,
                    reason: crate::participant::effect::TrackRemoval::SourceEnded,
                },
            );
        }

        if let Some(origin) = self.local_origin(identity, registry)
            && self.placements.contains_key(&(identity, origin.shard))
        {
            stager.participant(
                origin,
                ParticipantEffect::TrackUnpublished {
                    publication_id: identity.publication_id,
                },
                None,
            );
        }

        let mut receiver_changes: HashMap<_, Vec<_>> = HashMap::new();
        for (shard, connection) in held_receivers {
            receiver_changes
                .entry(shard)
                .or_default()
                .push(ReceiverChange::Withdraw(connection));
        }
        for (shard, destination) in self.placements.for_source(identity) {
            let changes = receiver_changes.remove(&shard).unwrap_or_default();
            self.stage_shard_withdrawal(identity, shard, destination, changes, stager);
        }
    }

    fn release_placements(&mut self, identity: TrackAncestry) {
        debug_assert!(!self.topology.contains(identity));
        self.placements.remove_source(identity);
        self.candidates.remove(&identity);
        self.bindings.remove(&identity);
    }

    fn remote_destinations(
        &self,
        identity: TrackAncestry,
        origin_shard: Option<ShardId>,
    ) -> Vec<(ShardId, TrackDestination)> {
        self.placements
            .for_source(identity)
            .filter(|(shard, _)| Some(*shard) != origin_shard)
            .collect()
    }

    #[allow(
        clippy::expect_used,
        reason = "route state is changed only for a placement reserved by this lifecycle"
    )]
    fn reconcile_link_endpoint(
        &mut self,
        identity: TrackAncestry,
        shard: ShardId,
        endpoint: Option<Endpoint>,
        stager: &mut TrackLifecycleStager,
    ) {
        let destination = self
            .placements
            .get_mut(&(identity, shard))
            .expect("the lifecycle has reserved the publication destination");
        if destination.link_endpoint == endpoint {
            return;
        }
        if let Some(previous) = std::mem::replace(&mut destination.link_endpoint, endpoint) {
            stager.endpoint(EndpointChange::Withdraw(previous));
        }
        if let Some(endpoint) = endpoint {
            stager.endpoint(EndpointChange::Install(endpoint));
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "residency is changed only for a placement reserved by this lifecycle"
    )]
    fn reconcile_transit(
        &mut self,
        identity: TrackAncestry,
        shard: ShardId,
        publisher: ConnectionId,
        transit: bool,
        stager: &mut TrackLifecycleStager,
    ) -> &mut TrackDestination {
        let destination = self
            .placements
            .get_mut(&(identity, shard))
            .expect("track destination disappeared during reconciliation");
        if destination.wan_transit != transit {
            destination.wan_transit = transit;
            stager.transit(
                shard,
                PublicationSource {
                    publication: identity.publication_id,
                    publisher,
                },
                transit,
            );
        }
        destination
    }

    #[allow(
        clippy::expect_used,
        reason = "worker interest changes only for a reserved destination"
    )]
    fn set_worker_interest(
        &mut self,
        identity: TrackAncestry,
        shard: ShardId,
        interested: Option<ShardId>,
    ) {
        self.placements
            .get_mut(&(identity, shard))
            .expect("track destination disappeared during reconciliation")
            .worker_interest = interested;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{RoomId, TrackKind},
        track::{DataLane, SelectionPolicy, Topic, TrackMeta},
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum EffectKind {
        CandidateAdded,
        CandidateRemoved,
        Subscribed,
        Unsubscribed,
        Published,
        Unpublished,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OpKind {
        CandidateAdded,
        CandidateRemoved,
        Subscribed,
        Unsubscribed,
        Published,
        Unpublished,
        InstallForward,
        InstallReverse,
        RetireRoute,
        WithdrawWorkerMedia,
        RemoveRuntime,
        ReceiverChanges,
        WithdrawReceivers,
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
            ParticipantEffect::TrackSubscribed { .. } => EffectKind::Subscribed,
            ParticipantEffect::TrackUnsubscribed { .. } => EffectKind::Unsubscribed,
            ParticipantEffect::TrackPublished { .. } => EffectKind::Published,
            ParticipantEffect::TrackUnpublished { .. } => EffectKind::Unpublished,
        }
    }

    fn effect_kinds(outcome: &TrackLifecycleOutcome) -> Vec<EffectKind> {
        outcome
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::ParticipantEffect { effect, .. } => {
                    Some(effect_kind(effect))
                }
                _ => None,
            })
            .collect()
    }

    fn op_kinds(outcome: &TrackLifecycleOutcome) -> Vec<OpKind> {
        let mut kinds = Vec::new();
        for operation in &outcome.operations {
            match operation {
                TrackLifecycleOperation::ParticipantEffect { effect, .. } => {
                    kinds.push(match effect_kind(effect) {
                        EffectKind::CandidateAdded => OpKind::CandidateAdded,
                        EffectKind::CandidateRemoved => OpKind::CandidateRemoved,
                        EffectKind::Subscribed => OpKind::Subscribed,
                        EffectKind::Unsubscribed => OpKind::Unsubscribed,
                        EffectKind::Published => OpKind::Published,
                        EffectKind::Unpublished => OpKind::Unpublished,
                    });
                }
                TrackLifecycleOperation::ReceiverUpdate { update, .. } => {
                    kinds.push(receiver_update_kind(update));
                }
                TrackLifecycleOperation::LinkEndpoint(change) => kinds.push(endpoint_kind(*change)),
                TrackLifecycleOperation::EndLocalPublication { .. }
                | TrackLifecycleOperation::EndMirror(_) => {
                    kinds.push(OpKind::RemoveRuntime);
                }
                TrackLifecycleOperation::WithdrawWorkerMedia { .. } => {
                    kinds.push(OpKind::WithdrawWorkerMedia);
                }
                TrackLifecycleOperation::WanTransit { .. }
                | TrackLifecycleOperation::MediaRelation { .. }
                | TrackLifecycleOperation::InstallFeedback { .. } => {}
            }
        }
        kinds
    }

    fn operations_on(outcome: &TrackLifecycleOutcome, shard: usize) -> Vec<OpKind> {
        let shard = ShardId::new(shard);
        let mut kinds = Vec::new();
        for operation in &outcome.operations {
            match operation {
                TrackLifecycleOperation::ParticipantEffect {
                    shard: held,
                    effect,
                    ..
                } if *held == shard => {
                    kinds.push(match effect_kind(effect) {
                        EffectKind::CandidateAdded => OpKind::CandidateAdded,
                        EffectKind::CandidateRemoved => OpKind::CandidateRemoved,
                        EffectKind::Subscribed => OpKind::Subscribed,
                        EffectKind::Unsubscribed => OpKind::Unsubscribed,
                        EffectKind::Published => OpKind::Published,
                        EffectKind::Unpublished => OpKind::Unpublished,
                    });
                }
                TrackLifecycleOperation::ReceiverUpdate {
                    shard: held,
                    update,
                    ..
                } if *held == shard => {
                    kinds.push(receiver_update_kind(update));
                }
                TrackLifecycleOperation::LinkEndpoint(change) if change.shard() == shard => {
                    kinds.push(endpoint_kind(*change));
                }
                TrackLifecycleOperation::WithdrawWorkerMedia { shard: held, .. }
                    if *held == shard =>
                {
                    kinds.push(OpKind::WithdrawWorkerMedia);
                }
                TrackLifecycleOperation::EndLocalPublication { shard: held, .. }
                | TrackLifecycleOperation::EndMirror(PublicationHolder { shard: held, .. })
                    if *held == shard =>
                {
                    kinds.push(OpKind::RemoveRuntime);
                }
                _ => {}
            }
        }
        kinds
    }

    fn receiver_update_kind(plan: &ReceiverUpdate) -> OpKind {
        if plan.remote_demand_change == Some(false)
            || !plan.receiver_changes.is_empty()
                && plan
                    .receiver_changes
                    .iter()
                    .all(|change| matches!(change, ReceiverChange::Withdraw(_)))
        {
            OpKind::WithdrawReceivers
        } else {
            OpKind::ReceiverChanges
        }
    }

    fn receiver_updates_on(outcome: &TrackLifecycleOutcome, shard: usize) -> Vec<PublicationKey> {
        let shard = ShardId::new(shard);
        outcome
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::ReceiverUpdate {
                    shard: held,
                    update,
                    ..
                } if *held == shard => Some(update.source.publication),
                _ => None,
            })
            .collect()
    }

    fn endpoint_kind(change: EndpointChange) -> OpKind {
        match change {
            EndpointChange::Install(Endpoint {
                role: EndpointRole::Ingress(_),
                ..
            }) => OpKind::InstallForward,
            EndpointChange::Install(Endpoint {
                role: EndpointRole::Feedback,
                ..
            }) => OpKind::InstallReverse,
            EndpointChange::Withdraw(_) => OpKind::RetireRoute,
        }
    }

    fn forward_install_on(outcome: &TrackLifecycleOutcome, shard: usize) -> Option<Endpoint> {
        endpoint_install_on(outcome, shard, |role| {
            matches!(role, EndpointRole::Ingress(_))
        })
    }

    fn reverse_install_on(outcome: &TrackLifecycleOutcome, shard: usize) -> Option<Endpoint> {
        endpoint_install_on(outcome, shard, |role| role == EndpointRole::Feedback)
    }

    fn endpoint_install_on(
        outcome: &TrackLifecycleOutcome,
        shard: usize,
        role: impl Fn(EndpointRole) -> bool,
    ) -> Option<Endpoint> {
        outcome
            .operations
            .iter()
            .find_map(|operation| match operation {
                TrackLifecycleOperation::LinkEndpoint(EndpointChange::Install(endpoint))
                    if endpoint.shard == ShardId::new(shard) && role(endpoint.role) =>
                {
                    Some(*endpoint)
                }
                _ => None,
            })
    }

    fn published_track_id(outcome: &TrackLifecycleOutcome) -> Option<PublicationKey> {
        outcome
            .operations
            .iter()
            .find_map(|operation| match operation {
                TrackLifecycleOperation::ParticipantEffect {
                    effect: ParticipantEffect::TrackPublished { publication_id },
                    ..
                } => Some(*publication_id),
                _ => None,
            })
    }

    fn destination(
        lifecycle: &TrackLifecycle,
        identity: TrackAncestry,
        shard: usize,
    ) -> TrackDestination {
        *lifecycle
            .placements
            .get(&(identity, ShardId::new(shard)))
            .expect("destination placement must exist")
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "bindings must be candidates")]
    fn committed_track_rejects_a_binding_without_a_candidate() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        lifecycle
            .bindings
            .get_mut(&identity)
            .unwrap()
            .insert(Subscriber::Joined(endpoint(2, 1)));
        lifecycle.assert_committed_track(identity, &registry);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "committed candidate shard must retain its placement")]
    fn committed_track_rejects_a_missing_origin_placement() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        lifecycle.placements.remove(&(identity, ShardId::new(0)));
        lifecycle.assert_committed_track(identity, &registry);
    }

    fn assert_internal_invariants(lifecycle: &TrackLifecycle, registry: &RoomRegistry) {
        for (identity, bindings) in &lifecycle.bindings {
            let candidates = lifecycle
                .candidates
                .get(identity)
                .expect("binding state must have candidate state");
            assert!(
                bindings.is_subset(candidates),
                "bindings must be candidates"
            );
        }

        for (identity, candidates) in &lifecycle.candidates {
            for participant in candidates {
                let location = BoundParticipantLocation::for_subscriber(registry, *participant)
                    .expect("retained candidate must remain bound in its admitted room");
                assert!(
                    lifecycle
                        .placements
                        .contains_key(&(*identity, location.shard)),
                    "every retained candidate shard must have a placement"
                );
            }
        }

        for ((identity, shard), destination) in
            lifecycle
                .placements
                .0
                .iter()
                .flat_map(|(identity, shards)| {
                    shards
                        .iter()
                        .map(move |(shard, destination)| ((identity, shard), destination))
                })
        {
            assert!(
                lifecycle.topology.contains(*identity),
                "placements must only be retained for published tracks"
            );
            let origin =
                BoundParticipantLocation::in_room(registry, &identity.publisher, identity.room_id)
                    .expect("published track must retain a bound publisher");
            if *shard == origin.shard {
                let track = lifecycle
                    .topology
                    .track(*identity)
                    .expect("placement identity must still resolve to its track");
                assert_eq!(
                    destination.link_endpoint.is_some(),
                    track.requires_reverse_route(),
                    "origin route residency must exactly match reverse-route semantics"
                );
            } else {
                let has_candidate = lifecycle.candidates[identity].iter().any(|participant| {
                    BoundParticipantLocation::for_subscriber(registry, *participant)
                        .is_some_and(|location| location.shard == *shard)
                });
                let has_binding = lifecycle.bindings[identity].iter().any(|participant| {
                    BoundParticipantLocation::for_subscriber(registry, *participant)
                        .is_some_and(|location| location.shard == *shard)
                });
                assert!(has_candidate, "every remote delivery must have a candidate");
                assert!(destination.link_endpoint.is_none());
                assert_eq!(
                    destination.worker_interest,
                    has_binding.then_some(origin.shard)
                );
            }
        }

        for identity in lifecycle.topology.identities() {
            let origin =
                BoundParticipantLocation::in_room(registry, &identity.publisher, identity.room_id)
                    .expect("published track must retain a bound publisher");
            assert!(
                lifecycle.placements.contains_key(&(identity, origin.shard)),
                "published track must retain its origin placement"
            );
        }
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
        assert_eq!(lifecycle.placements.len(), 1);
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());

        assert!(
            lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(0)))
        );
        assert_eq!(published_track_id(&outcome), Some(identity.publication_id));
        assert!(operations_on(&outcome, 0).contains(&OpKind::Published));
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
            vec![
                EffectKind::CandidateAdded,
                EffectKind::Subscribed,
                EffectKind::Published,
            ]
        );
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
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

        assert_eq!(
            effect_kinds(&outcome),
            vec![EffectKind::CandidateAdded, EffectKind::Subscribed]
        );
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert!(forward_install_on(&outcome, 0).is_none());
        assert_eq!(lifecycle.placements.len(), 1);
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
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(!lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));

        let activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert_eq!(effect_kinds(&activate), vec![EffectKind::Subscribed]);
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));

        let deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert_eq!(effect_kinds(&deactivate), vec![EffectKind::Unsubscribed]);
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(!lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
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
        let shard = ShardId::new(0);
        let published = lifecycle
            .publish_ingress(remote, upstream, &registry, now)
            .unwrap();
        assert!(published.operations.is_empty());
        assert!(
            lifecycle
                .set_wan_transit(room(1), publication, unrelated, Some(shard), &registry, now)
                .is_none()
        );
        let installed = lifecycle
            .set_wan_transit(room(1), publication, upstream, Some(shard), &registry, now)
            .unwrap();
        assert_eq!(
            forward_install_on(&installed, shard.index()),
            Some(Endpoint {
                shard,
                room: room(1),
                publication,
                role: EndpointRole::Ingress(upstream),
            })
        );
        assert!(
            installed
                .operations
                .iter()
                .any(|operation| matches!(operation,
            TrackLifecycleOperation::WanTransit { shard: destination, source, enabled: true }
            if *destination == shard && source.publication == publication))
        );
        assert!(
            !installed
                .operations
                .iter()
                .any(|operation| matches!(operation,
            TrackLifecycleOperation::ReceiverUpdate { update, .. }
            if !update.receiver_changes.is_empty()))
        );
        assert!(!installed.operations.iter().any(|operation| matches!(
            operation,
            TrackLifecycleOperation::ParticipantEffect { .. }
        )));
        let retired = lifecycle
            .set_wan_transit(room(1), publication, upstream, None, &registry, now)
            .unwrap();
        assert!(
            retired
                .operations
                .iter()
                .any(|operation| matches!(operation,
            TrackLifecycleOperation::WanTransit { shard: destination, source, enabled: false }
            if *destination == shard && source.publication == publication))
        );
        assert!(op_kinds(&retired).contains(&OpKind::RetireRoute));
        assert!(op_kinds(&retired).contains(&OpKind::RemoveRuntime));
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
        let remote = destination(&lifecycle, identity, 1);
        assert!(remote.link_endpoint.is_none());
        assert!(forward_install_on(&outcome, 1).is_none());
        assert!(outcome.operations.iter().any(|operation| matches!(operation,
            TrackLifecycleOperation::ParticipantEffect {
                residence: Some(holder),
                effect: ParticipantEffect::TrackCandidateAdded { .. },
                ..
            } if holder.shard == ShardId::new(1) && holder.publication == identity.publication_id
        )));
        assert!(receiver_updates_on(&outcome, 1).is_empty());
        assert_eq!(lifecycle.placements.len(), 2);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn remote_activation_records_worker_interest_without_a_forward_route() {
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

        let remote = destination(&lifecycle, identity, 1);
        assert_eq!(remote.worker_interest, Some(ShardId::new(0)));
        assert!(remote.link_endpoint.is_none());
        assert!(forward_install_on(&outcome, 1).is_none());
        assert_eq!(
            operations_on(&outcome, 1),
            vec![OpKind::Subscribed, OpKind::ReceiverChanges]
        );
        assert_eq!(
            receiver_updates_on(&outcome, 1),
            vec![identity.publication_id]
        );
        let demand_changes = |outcome: &TrackLifecycleOutcome| -> Vec<_> {
            outcome
                .operations
                .iter()
                .filter_map(|operation| match operation {
                    TrackLifecycleOperation::ReceiverUpdate { shard, update }
                        if *shard == ShardId::new(0)
                            && update.source.publication == identity.publication_id =>
                    {
                        update.remote_demand_change
                    }
                    _ => None,
                })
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
    fn rtp_shard_bindings_follow_committed_source_and_destination_plan() {
        use pulsebeam_core::fabric::Profile;
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let connection = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
        let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
        meta.connection_id = connection;
        let track = Track::audio(meta);
        let identity = TrackAncestry::from_track(&track);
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
        let fabric_ops = |outcome: &TrackLifecycleOutcome| {
            outcome
                .operations
                .iter()
                .filter_map(|operation| match operation {
                    TrackLifecycleOperation::MediaRelation {
                        binding, emission, ..
                    } => {
                        assert_eq!(emission.profile(), Profile::Opus);
                        Some([(binding.destination, *binding), (binding.origin, *binding)])
                    }
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>()
        };
        assert!(fabric_ops(&unqualified).is_empty());
        let meta = lifecycle.topology.track(identity).unwrap().meta().clone();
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
        let binding = crate::route::fabric::WorkerMediaRelation {
            destination: ShardId::new(1),
            publication: identity.publication_id,
            origin: ShardId::new(0),
            incarnation,
        };
        assert_eq!(
            fabric_ops(&qualified),
            [(ShardId::new(1), binding), (ShardId::new(0), binding)]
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

        let remote = destination(&lifecycle, identity, 1);
        assert!(remote.link_endpoint.is_none());
        assert!(remote.worker_interest.is_none());
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(!lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert_eq!(
            operations_on(&outcome, 1),
            vec![
                OpKind::Unsubscribed,
                OpKind::WithdrawWorkerMedia,
                OpKind::WithdrawReceivers,
            ]
        );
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
            assert!(
                lifecycle
                    .publish(publication, &registry, Instant::now())
                    .is_some()
            );
            assert_eq!(
                lifecycle.network_source(room(1), id, &registry),
                Some(ShardId::new(0))
            );
            assert_eq!(lifecycle.network_source(room(2), id, &registry), None);
            assert!(!lifecycle.allows_network_reverse(room(1), id, ShardId::new(0), &registry));
            assert_eq!(
                lifecycle.allows_network_reverse(room(1), id, ShardId::new(1), &registry),
                kind == TrackKind::Video
            );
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
                .topology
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
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(!receiver_updates_on(&outcome, 1).contains(&remote_track_id));
        assert!(operations_on(&outcome, 1).contains(&OpKind::RemoveRuntime));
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
                .topology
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
            operations_on(&outcome, 1),
            vec![
                OpKind::Unsubscribed,
                OpKind::CandidateRemoved,
                OpKind::WithdrawReceivers,
                OpKind::WithdrawWorkerMedia,
                OpKind::RemoveRuntime,
            ]
        );
        let receiver = registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id;
        assert!(outcome.operations.iter().any(|op| matches!(op,
            TrackLifecycleOperation::ReceiverUpdate { shard, update } if *shard == ShardId::new(1)
                && update.source.publication == identity.publication_id
                && update.receiver_changes == [ReceiverChange::Withdraw(receiver)])));
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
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
        assert!(
            lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert_eq!(lifecycle.placements.len(), 2);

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
        assert!(!operations_on(&first_remove, 1).contains(&OpKind::WithdrawWorkerMedia));
        assert!(
            lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );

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
        assert!(operations_on(&second_remove, 1).contains(&OpKind::WithdrawWorkerMedia));
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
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

        assert!(
            lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert!(
            lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(2)))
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

        assert!(operations_on(&outcome, 1).contains(&OpKind::WithdrawWorkerMedia));
        assert!(!operations_on(&outcome, 2).contains(&OpKind::WithdrawWorkerMedia));
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert!(
            lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(2)))
        );
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn overlapping_subscriptions_do_not_duplicate_candidate_or_binding_state() {
        let (mut lifecycle, registry) = setup(1, &[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let exact = TrackSelector::track(identity.publication_id);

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
        assert_eq!(
            effect_kinds(&first),
            vec![EffectKind::CandidateAdded, EffectKind::Subscribed]
        );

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

        let remove_exact = lifecycle
            .unsubscribe(room(1), participant(2), exact, &registry, Instant::now())
            .pop()
            .unwrap();
        assert!(effect_kinds(&remove_exact).is_empty());
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));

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
        assert_eq!(
            effect_kinds(&remove_last),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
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
            .reconcile_routed_ingress(
                track.clone(),
                peer,
                HashSet::from([one]),
                Some(ShardId::new(0)),
                &registry,
                now,
            )
            .unwrap();
        assert!(forward_install_on(&offered, 0).is_some());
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
            .reconcile_routed_ingress(
                track.clone(),
                peer,
                HashSet::new(),
                Some(ShardId::new(0)),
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
        assert!(!viewer_removed.operations.iter().any(|operation| matches!(
            operation,
            TrackLifecycleOperation::WanTransit { .. }
                | TrackLifecycleOperation::LinkEndpoint(EndpointChange::Withdraw(_))
        )));
        lifecycle
            .withdraw_routed_ingress(endpoint, publication, &registry, now)
            .unwrap();
        assert!(lifecycle.source_exact(room, publication).is_none());

        lifecycle
            .publish_ingress(track.clone(), peer, &registry, now)
            .unwrap();
        lifecycle
            .reconcile_routed_ingress(
                track,
                peer,
                HashSet::new(),
                Some(ShardId::new(0)),
                &registry,
                now,
            )
            .unwrap();
        assert!(lifecycle.uses_routed_receive(room, publication));
        assert!(lifecycle.ingress_sources(endpoint).next().is_some());
        lifecycle
            .withdraw_routed_ingress(endpoint, publication, &registry, now)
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
                .operations
                .is_empty()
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
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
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
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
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
        assert_eq!(lifecycle.candidates[&identity], HashSet::from([owner]));
        assert_eq!(lifecycle.bindings[&identity], HashSet::from([owner]));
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
        assert_eq!(lifecycle.candidates[&identity], HashSet::from([owner]));
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);

        lifecycle.unsubscribe_owned(room(1), owner, 1, &registry, Instant::now());
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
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
        assert_eq!(lifecycle.bindings[&identity], HashSet::from([owner]));
        lifecycle.remove_participant(
            EndpointKey {
                room: room(2),
                participant: participant(2),
            },
            &registry,
            Instant::now(),
        );
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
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
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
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
            let origin = destination(&lifecycle, identity, 0);

            assert_eq!(
                reverse_install_on(&publish, 0).is_some(),
                requires_reverse,
                "reverse-route installation must match track semantics for {kind:?}"
            );
            assert_eq!(origin.link_endpoint.is_some(), requires_reverse);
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
                reverse_install_on(&reconcile, 0).is_none(),
                "reconciliation must not reinstall an already-installed reverse route"
            );
            assert_eq!(lifecycle.catalog_version(), published_version);
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn unpublish_with_local_binding_removes_effects_before_origin_view() {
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
        let origin = destination(&lifecycle, identity, 0);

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

        let origin_ops = operations_on(&outcome, 0);
        let unsubscribed = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::Unsubscribed)
            .unwrap();
        let candidate_removed = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::CandidateRemoved)
            .unwrap();
        let unpublished = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::Unpublished)
            .unwrap();
        let withdraw = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::WithdrawReceivers)
            .unwrap();
        let runtime_remove = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::RemoveRuntime)
            .unwrap();

        assert!(unsubscribed < candidate_removed);
        assert!(candidate_removed < unpublished);
        assert!(unpublished < withdraw);
        assert!(withdraw < runtime_remove);
        if origin.link_endpoint.is_some() {
            let retire = origin_ops
                .iter()
                .position(|kind| *kind == OpKind::RetireRoute)
                .unwrap();
            assert!(withdraw < retire && retire < runtime_remove);
        }
        assert!(!lifecycle.topology.contains(identity));
        assert!(lifecycle.placements.is_empty());
        assert!(!lifecycle.candidates.contains_key(&identity));
        assert!(!lifecycle.bindings.contains_key(&identity));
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
            vec![
                EffectKind::Unsubscribed,
                EffectKind::CandidateRemoved,
                EffectKind::Unpublished,
            ]
        );
        assert_eq!(
            operations_on(&outcome, 1),
            vec![
                OpKind::Unsubscribed,
                OpKind::CandidateRemoved,
                OpKind::WithdrawReceivers,
                OpKind::WithdrawWorkerMedia,
                OpKind::RemoveRuntime,
            ]
        );
        assert!(lifecycle.placements.is_empty());
        assert!(!lifecycle.topology.contains(identity));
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
        assert_eq!(
            effect_kinds(&outcomes[0]),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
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
        assert!(!lifecycle.topology.contains(audio));
        assert!(!lifecycle.topology.contains(video_identity));
        assert!(lifecycle.placements.is_empty());
        assert!(lifecycle.candidates.is_empty());
        assert!(lifecycle.bindings.is_empty());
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
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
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
        assert_eq!(effect_kinds(&first_activate), vec![EffectKind::Subscribed]);
        assert!(forward_install_on(&first_activate, 1).is_none());
        assert_eq!(
            destination(&lifecycle, identity, 1).worker_interest,
            Some(ShardId::new(0))
        );

        let second_activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&second_activate).is_empty());
        assert!(forward_install_on(&second_activate, 1).is_none());

        let first_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert_eq!(
            effect_kinds(&first_deactivate),
            vec![EffectKind::Unsubscribed]
        );
        assert!(operations_on(&first_deactivate, 1).contains(&OpKind::WithdrawWorkerMedia));

        let second_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&second_deactivate).is_empty());
        assert!(!operations_on(&second_deactivate, 1).contains(&OpKind::WithdrawWorkerMedia));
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
        let _ = lifecycle.topology.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
        );
        let _ = lifecycle.topology.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
        );

        let outcome = lifecycle.reconcile(identity, &registry, Instant::now());
        let targets = outcome
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::ParticipantEffect {
                    participant,
                    effect: ParticipantEffect::TrackCandidateAdded { .. },
                    ..
                } => Some(*participant),
                _ => None,
            })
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
                lifecycle.bindings[&identity],
                active
                    .iter()
                    .map(|participant| Subscriber::Joined(EndpointKey {
                        room: room(1),
                        participant: *participant,
                    }))
                    .collect::<HashSet<_>>()
            );

            for shard in [1_usize, 2] {
                let shard_active = (2_u8..=5).any(|candidate| {
                    let candidate_shard = if candidate <= 3 { 1 } else { 2 };
                    candidate_shard == shard && active.contains(&participant(candidate))
                });
                let destination = destination(&lifecycle, identity, shard);
                assert!(destination.link_endpoint.is_none());
                assert_eq!(
                    destination.worker_interest,
                    shard_active.then_some(ShardId::new(0))
                );
            }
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
            assert_eq!(effect_kinds(&activate), vec![EffectKind::Subscribed]);
            assert!(
                lifecycle
                    .placements
                    .contains_key(&(identity, ShardId::new(1)))
            );
            assert_internal_invariants(&lifecycle, &registry);

            let deactivate = lifecycle.deactivate(
                room(1),
                participant(1),
                identity.publication_id,
                endpoint(2, 1),
                &registry,
                Instant::now(),
            );
            assert_eq!(effect_kinds(&deactivate), vec![EffectKind::Unsubscribed]);
            assert!(
                lifecycle
                    .placements
                    .contains_key(&(identity, ShardId::new(1)))
            );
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
            let remote = destination(&lifecycle, identity, shard);
            assert_eq!(remote.worker_interest, Some(ShardId::new(0)));
            assert!(remote.link_endpoint.is_none());
            assert!(forward_install_on(&outcome, shard).is_none());
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn teardown_clears_the_view_before_retiring_worker_media() {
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
        let ops = operations_on(&outcome, 1);
        let clear = ops
            .iter()
            .position(|kind| *kind == OpKind::WithdrawReceivers)
            .unwrap();
        let retire = ops
            .iter()
            .position(|kind| *kind == OpKind::WithdrawWorkerMedia)
            .unwrap();
        let remove = ops
            .iter()
            .position(|kind| *kind == OpKind::RemoveRuntime)
            .unwrap();
        assert!(clear < retire && retire < remove);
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
            .operations
            .iter()
            .find_map(|operation| match operation {
                TrackLifecycleOperation::ParticipantEffect {
                    shard,
                    effect: ParticipantEffect::TrackCandidateAdded { track },
                    ..
                } if *shard == ShardId::new(1) => Some(track.id()),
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
        assert!(!op_kinds(&outcome).contains(&OpKind::InstallForward));
        let receiver = registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id;
        let source = PublicationSource {
            publication: identity.publication_id,
            publisher: registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id,
        };
        let updates: Vec<_> = outcome
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::ReceiverUpdate { shard, update } => Some((*shard, update)),
                _ => None,
            })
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
