use std::{
    collections::{BTreeMap, HashMap, HashSet},
    num::NonZeroUsize,
};

use vstd::prelude::*;

use crate::{
    control::{
        controller::SignalingProtocol,
        permissions::{ResourcePermissions, SubscriptionSelector},
        registry::RoomRegistry,
        topology::{NamedTrack, Subscriber, TrackAncestry, TrackTopology},
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey},
    fabric::Emission,
    id::ShardId,
    participant::ParticipantEffect,
    route::fabric::{RtpSourceEncoding, subscriber::Target},
    shard_update::{FabricInterests, ShardUpdateOp},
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

mod source_selection;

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
    profile: SignalingProtocol,
    native_rtc: bool,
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
            profile: meta.profile,
            native_rtc: meta.native_rtc,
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

pub(super) enum TrackLifecycleOperation {
    Update {
        shard: ShardId,
        op: ShardUpdateOp,
    },
    Interests {
        shard: ShardId,
        change: FabricInterests,
    },
    ParticipantEffect {
        shard: ShardId,
        connection: ConnectionId,
        #[cfg(test)]
        participant: ParticipantId,
        effect: ParticipantEffect,
        lifetime: crate::keys::PublicationLifetime,
    },
}

pub(crate) struct TrackLifecycleOutcome {
    pub(super) withdraw_import: Option<super::link::wan::ImportScope>,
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

    fn update(&mut self, shard: ShardId, op: ShardUpdateOp) {
        self.operations
            .push(TrackLifecycleOperation::Update { shard, op });
    }

    fn participant(
        &mut self,
        topology: &TrackTopology,
        location: BoundParticipantLocation,
        effect: ParticipantEffect,
    ) {
        self.operations
            .push(TrackLifecycleOperation::ParticipantEffect {
                shard: location.shard,
                connection: location.connection,
                #[cfg(test)]
                participant: location.participant,
                lifetime: topology.lifetime(effect.publication_id()),
                effect,
            });
    }

    fn finish(self) -> TrackLifecycleOutcome {
        TrackLifecycleOutcome {
            withdraw_import: None,
            generation: self.generation,
            operations: self.operations,
        }
    }
}

struct DesiredTrackState {
    track: Track,
    origin: Option<BoundParticipantLocation>,
    candidates: HashSet<Subscriber>,
    bindings: HashSet<Subscriber>,
    locations: HashMap<Subscriber, BoundParticipantLocation>,
}

fn is_direct_rtp(
    track: &Track,
    origin: Option<BoundParticipantLocation>,
    receiver: BoundParticipantLocation,
) -> bool {
    let Some(origin) = origin else { return false };
    if matches!(track, Track::Data(_)) {
        return origin.native_rtc && receiver.native_rtc;
    }
    (origin.native_rtc || origin.profile == SignalingProtocol::Whip)
        && (receiver.native_rtc || receiver.profile == SignalingProtocol::Whep)
}

impl DesiredTrackState {
    fn direct_rtp(&self, receiver: BoundParticipantLocation) -> bool {
        is_direct_rtp(&self.track, self.origin, receiver)
    }

    fn receiver_grants(&self, location: BoundParticipantLocation) -> bool {
        location.native_rtc && (self.origin.is_none() || self.direct_rtp(location))
    }

    fn direct_whep_locations(&self) -> impl Iterator<Item = BoundParticipantLocation> + '_ {
        self.bindings
            .iter()
            .filter_map(|subscriber| self.locations.get(subscriber).copied())
            .filter(|location| {
                location.profile == SignalingProtocol::Whep && self.direct_rtp(*location)
            })
    }
}
#[derive(Clone)]
pub(super) struct LocalRtpSource {
    encoding: RtpSourceEncoding,
    pub(super) capability: crate::fabric::Source,
}

#[derive(PartialEq, Eq)]
struct RoutedIngress {
    // Absent when this branch borrows an independently owned ingress track.
    receivers: Option<HashSet<ConnectionId>>,
    transit: bool,
}

fn same_ingress_track(existing: &Track, offered: &Track) -> bool {
    existing.meta().connection_id == offered.meta().connection_id
        && existing.fabric_data_source() == offered.fabric_data_source()
        && super::native::track_descriptor(offered).is_some_and(|descriptor| {
            super::native::track_descriptor(existing).as_ref() == Some(&descriptor)
        })
}

pub(crate) struct TrackLifecycle {
    topology: TrackTopology,
    ingress: HashMap<TrackAncestry, pulsebeam_link::NetworkId>,
    transit: HashSet<TrackAncestry>,
    routed_ingress: HashMap<TrackAncestry, RoutedIngress>,
    local_rtp_sources: HashMap<
        TrackAncestry,
        arrayvec::ArrayVec<LocalRtpSource, { crate::track::MAX_SIMULCAST_LAYERS }>,
    >,
    candidates: HashMap<TrackAncestry, HashSet<Subscriber>>,
    bindings: HashMap<TrackAncestry, HashSet<Subscriber>>,
    fabric_subscribers: crate::route::fabric::subscriber::Interests,
    // Removal effects still need the applied endpoint after its subscription is gone.
    locations: HashMap<TrackAncestry, HashMap<Subscriber, BoundParticipantLocation>>,
    generation: u64,
}

impl TrackLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            topology: TrackTopology::default(),
            ingress: HashMap::new(),
            transit: HashSet::new(),
            routed_ingress: HashMap::new(),
            local_rtp_sources: HashMap::new(),
            candidates: HashMap::new(),
            bindings: HashMap::new(),
            fabric_subscribers: Default::default(),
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
    ) -> Option<TrackLifecycleOutcome> {
        let connection = track.meta().connection_id;
        let identity = self.topology.publish(track)?;
        crate::log::publication_event(
            identity.room_id.project,
            connection,
            identity.publication_id,
            None,
        );
        Some(self.reconcile(identity, registry))
    }

    pub(super) fn viewers(
        &self,
        publication: PublicationKey,
    ) -> impl Iterator<Item = &crate::route::fabric::subscriber::Subscriber> {
        self.fabric_subscribers.viewers(publication)
    }

    pub(super) fn is_current_fabric_grant(
        &self,
        grant: &crate::route::fabric::subscriber::Subscriber,
    ) -> bool {
        grant.is_live()
            && self
                .fabric_subscribers
                .get(grant.publication(), grant.target())
                .is_some_and(|current| current.same_grant(grant))
    }

    #[cfg(feature = "sim")]
    pub(super) fn matched_source(&self, authority: &crate::fabric::Match) -> Option<&Track> {
        // Placement is observed at settlement, not on packet turns. WHEP need not
        // join the source room, so identify the installed source by its capability.
        let grant = authority.grant();
        let (identity, _) = self.local_rtp_sources.iter().find(|(identity, sources)| {
            identity.publication_id == grant.publication()
                && sources
                    .iter()
                    .any(|source| authority.covers(&source.capability, grant))
        })?;
        self.topology.track(*identity)
    }

    pub(super) fn set_local_rtp_source_ready(
        &mut self,
        meta: &crate::track::TrackMeta,
        encoding: RtpSourceEncoding,
        capability: crate::fabric::Source,
        registry: &RoomRegistry,
    ) -> Option<TrackLifecycleOutcome> {
        let incarnation = capability.incarnation();
        let emission = capability.emission();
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
            TrackKind::Data => {
                matches!(track, Track::Data(data) if Emission::opaque(data.facts) == Some(emission))
                    && track
                        .fabric_data_source()
                        .is_none_or(|id| id == incarnation)
            }
        };
        if track.meta().connection_id != meta.connection_id
            || self.ingress.contains_key(&identity)
            || !compatible
            || capability.is_imported()
            || !capability.is_live()
            || capability.publication() != meta.id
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
        if (track.kind() != TrackKind::Video && !sources.is_empty())
            || sources.iter().any(|source| {
                source.encoding.primary == encoding.primary
                    || source.capability.incarnation() == incarnation
            })
        {
            return None;
        }
        sources
            .try_push(LocalRtpSource {
                encoding,
                capability,
            })
            .ok()?;
        Some(self.reconcile(identity, registry))
    }

    pub(super) fn publish_ingress(
        &mut self,
        track: Track,
        peer: pulsebeam_link::NetworkId,
        registry: &RoomRegistry,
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
        Some(self.reconcile(identity, registry))
    }

    /// A routed track is visible only to the connections with verified demand.
    /// Transit can keep a shard resident without making the source discoverable.
    pub(super) fn reconcile_routed_ingress(
        &mut self,
        track: Track,
        peer: pulsebeam_link::NetworkId,
        receivers: HashSet<ConnectionId>,
        transit: bool,
        registry: &RoomRegistry,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry::from_track(&track);
        let endpoint = EndpointKey {
            room: identity.room_id,
            participant: identity.publisher,
        };
        if registry.get_endpoint(endpoint).is_some() || (receivers.is_empty() && !transit) {
            return self.withdraw_routed_ingress(endpoint, identity.publication_id, registry);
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
            transit,
        };
        if self.routed_ingress.get(&identity) == Some(&desired) {
            return None;
        }
        self.routed_ingress.insert(identity, desired);
        Some(self.reconcile(identity, registry))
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
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry {
            room_id: endpoint.room,
            publication_id: publication,
            publisher: endpoint.participant,
        };
        let routed = self.routed_ingress.remove(&identity)?;
        if routed.receivers.is_some() {
            self.unpublish(endpoint, publication, registry)
        } else {
            Some(self.reconcile(identity, registry))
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

    fn has_transit(&self, identity: TrackAncestry) -> bool {
        self.routed_ingress
            .get(&identity)
            .is_some_and(|routed| routed.transit)
            || self.transit.contains(&identity)
    }

    /// Add or remove transit demand for an already authorized network source.
    pub(super) fn set_wan_transit(
        &mut self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        upstream: pulsebeam_link::NetworkId,
        enabled: bool,
        registry: &RoomRegistry,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = TrackAncestry::from_track(self.topology.source(room, publication)?);
        if self.routed_ingress.contains_key(&identity)
            || self.ingress.get(&identity) != Some(&upstream)
            || self.transit.contains(&identity) == enabled
        {
            return None;
        }
        if enabled {
            if self.transit.len() >= super::controller::peer_ownership::relay::LIMIT {
                return None;
            }
            self.transit.insert(identity);
        } else {
            self.transit.remove(&identity);
        }
        Some(self.reconcile(identity, registry))
    }

    pub(super) fn wan_transit_demands(
        &self,
    ) -> impl Iterator<Item = (ProjectRoomKey, PublicationKey, pulsebeam_link::NetworkId)> + '_
    {
        self.transit.iter().filter_map(|identity| {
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

    pub(super) fn import_scope(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Option<super::link::wan::ImportScope> {
        let identity = TrackAncestry::from_track(self.topology.source(room, publication)?);
        if !self.fabric_subscribers.has_viewers(publication) && !self.has_transit(identity) {
            return None;
        }
        self.ingress_scope(identity)
    }

    fn ingress_scope(&self, identity: TrackAncestry) -> Option<super::link::wan::ImportScope> {
        Some(super::link::wan::ImportScope {
            ingress: *self.ingress.get(&identity)?,
            publication: identity.publication_id,
            room: identity.room_id,
            publisher: self.topology.track(identity)?.meta().connection_id,
        })
    }

    pub(crate) fn unpublish(
        &mut self,
        endpoint: EndpointKey,
        publication_id: PublicationKey,
        registry: &RoomRegistry,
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
        let withdraw_import = self.ingress_scope(identity);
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
        Some(TrackLifecycleOutcome {
            withdraw_import,
            ..stager.finish()
        })
    }

    pub(crate) fn activate(
        &mut self,
        room_id: ProjectRoomKey,
        publisher: ParticipantId,
        publication_id: PublicationKey,
        subscriber: impl Into<Subscriber>,
        registry: &RoomRegistry,
    ) -> TrackLifecycleOutcome {
        let identity = TrackAncestry {
            room_id,
            publisher,
            publication_id,
        };
        let _ = self.topology.activate(identity, subscriber);
        self.reconcile(identity, registry)
    }

    pub(crate) fn deactivate(
        &mut self,
        room_id: ProjectRoomKey,
        publisher: ParticipantId,
        publication_id: PublicationKey,
        subscriber: impl Into<Subscriber>,
        registry: &RoomRegistry,
    ) -> TrackLifecycleOutcome {
        let identity = TrackAncestry {
            room_id,
            publisher,
            publication_id,
        };
        let _ = self.topology.deactivate(identity, subscriber);
        self.reconcile(identity, registry)
    }

    #[cfg(test)]
    pub(crate) fn subscribe(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
        selection: crate::track::SelectionPolicy,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        let identities = self.topology.matching_tracks(room_id, &selector);
        let _ = self
            .topology
            .subscribe(room_id, subscriber, selector, selection);
        self.reconcile_all(identities, registry)
    }

    #[cfg(test)]
    pub(crate) fn unsubscribe(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        let identities = self.topology.matching_tracks(room_id, &selector);
        if self
            .topology
            .remove_matching(room_id, subscriber, selector)
            .is_none()
        {
            return Vec::new();
        }
        self.reconcile_all(identities, registry)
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
    ) -> Option<&Track> {
        let source = self.topology.source(room_id, track)?;
        if self
            .ingress
            .contains_key(&TrackAncestry::from_track(source))
        {
            return None;
        }
        let meta = source.meta();
        let publisher = registry.get_incarnation(meta.origin, meta.connection_id)?;
        (publisher.materialized && publisher.scope.joined_room() == Some(room_id)).then_some(source)
    }

    pub(super) fn network_publisher(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        registry: &RoomRegistry,
    ) -> Option<crate::fabric::NetworkPublisher<'_>> {
        let track = self.network_source(room, publication, registry)?;
        let installed = self.local_network_source(track)?;
        let source = &installed.capability;
        Some(crate::fabric::NetworkPublisher {
            anchor: crate::fabric::PublisherAnchor {
                publication,
                connection: track.meta().connection_id,
                incarnation: source.incarnation(),
                emission: source.emission(),
            },
            primary: *installed.encoding.primary,
            source,
        })
    }

    pub(super) fn local_network_source(&self, track: &Track) -> Option<&LocalRtpSource> {
        let [source] = self
            .local_rtp_sources
            .get(&TrackAncestry::from_track(track))?
            .as_slice()
        else {
            return None;
        };
        (source.capability.is_live() && source.capability.emission().supports_wan_rtp())
            .then_some(source)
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
        Option<(ProjectRoomKey, crate::fabric::NetworkPublisher<'_>)>,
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
                if let Some(publisher) = self.network_publisher(room, track.id(), registry) {
                    matched = Some(((room, publisher), name));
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
        let publisher = registry.get_incarnation(meta.origin, meta.connection_id)?;
        (publisher.materialized && publisher.scope.joined_room() == Some(source_room))
            .then_some(source)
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
            .matching_tracks(request.source_room, &TrackSelector::track(request.track));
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
        self.reconcile_all(identities, registry)
    }

    pub(crate) fn unsubscribe_owned(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: impl Into<Subscriber>,
        reference: u64,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        let Some(subscription) = self.topology.remove_owned(room_id, subscriber, reference) else {
            return Vec::new();
        };
        let identities = self
            .topology
            .matching_tracks(room_id, &subscription.selector);
        self.reconcile_all(identities, registry)
    }

    #[cfg(test)]
    fn remove_participant(
        &mut self,
        endpoint: EndpointKey,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        let connection = registry
            .get_endpoint(endpoint)
            .map(|meta| meta.connection_id);
        self.remove_owner(Some(endpoint), connection, registry)
    }

    pub(crate) fn remove_connection(
        &mut self,
        endpoint: Option<EndpointKey>,
        connection: ConnectionId,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        self.remove_owner(endpoint, Some(connection), registry)
    }

    fn remove_owner(
        &mut self,
        endpoint: Option<EndpointKey>,
        connection: Option<ConnectionId>,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        let retires = |identity: TrackAncestry| {
            !self.ingress.contains_key(&identity)
                && endpoint.is_some_and(|endpoint| {
                    identity.publisher == endpoint.participant && identity.room_id == endpoint.room
                })
        };
        let subscribers = endpoint
            .map(Subscriber::Joined)
            .into_iter()
            .chain(connection.map(Subscriber::Connection));
        let mut affected = self
            .topology
            .identities()
            .filter(|identity| {
                retires(*identity)
                    || subscribers
                        .clone()
                        .any(|subscriber| self.topology.has_candidate(*identity, subscriber))
            })
            .collect::<Vec<_>>();

        let retiring = affected
            .iter()
            .copied()
            .filter(|identity| retires(*identity))
            .collect::<Vec<_>>();

        let mut outcomes = Vec::new();
        if !retiring.is_empty() {
            let mut stager = TrackLifecycleStager::new(self.next_generation());
            for identity in retiring.iter().copied() {
                self.stage_track_removal(identity, registry, &mut stager);
            }
            outcomes.push(stager.finish());
        }

        if let Some(connection) = connection {
            self.topology
                .remove_subscriber(Subscriber::Connection(connection));
        }
        if let Some(endpoint) = endpoint {
            self.topology.remove_subscriber(endpoint.into());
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
        }

        affected.retain(|identity| self.topology.contains(*identity));
        outcomes.extend(self.reconcile_all(affected, registry));
        outcomes
    }

    fn reconcile_all(
        &mut self,
        identities: impl IntoIterator<Item = TrackAncestry>,
        registry: &RoomRegistry,
    ) -> Vec<TrackLifecycleOutcome> {
        identities
            .into_iter()
            .map(|identity| self.reconcile(identity, registry))
            .collect()
    }

    pub(super) fn reconcile(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
    ) -> TrackLifecycleOutcome {
        let mut stager = TrackLifecycleStager::new(self.next_generation());
        let desired = self.desired_state(identity, registry);

        self.stage_participant_transitions(identity, &desired, registry, &mut stager);
        let publication_id = identity.publication_id;
        let had_viewers = self.fabric_subscribers.has_viewers(publication_id);
        self.stage_fabric_interests(identity, registry, Some(&desired), &mut stager);
        if let Some(origin) = desired.origin
            && !self.candidates.contains_key(&identity)
        {
            stager.participant(
                &self.topology,
                origin,
                ParticipantEffect::TrackPublished { publication_id },
            );
        }
        self.stage_local_matches(identity, &desired, &mut stager);
        if let Some(origin) = desired.origin.filter(|owner| owner.native_rtc) {
            let active = self.fabric_subscribers.has_viewers(publication_id);
            if active != had_viewers {
                stager.participant(
                    &self.topology,
                    origin,
                    ParticipantEffect::LocalDemand {
                        publication_id,
                        active,
                    },
                );
            }
        }

        self.candidates.insert(identity, desired.candidates);
        self.bindings.insert(identity, desired.bindings);
        self.locations.insert(identity, desired.locations);
        #[cfg(debug_assertions)]
        self.assert_committed_track(identity, registry);
        let withdraw_import = self.ingress_scope(identity).filter(|_| {
            !self.fabric_subscribers.has_viewers(publication_id) && !self.has_transit(identity)
        });
        TrackLifecycleOutcome {
            withdraw_import,
            ..stager.finish()
        }
    }

    #[cfg(debug_assertions)]
    #[allow(
        clippy::expect_used,
        reason = "a completed reconciliation retains the published track and its bound participants"
    )]
    fn assert_committed_track(&self, identity: TrackAncestry, registry: &RoomRegistry) {
        debug_assert!(self.topology.contains(identity));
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
        for participant in candidates {
            let location = BoundParticipantLocation::for_subscriber(registry, *participant)
                .expect("retained candidate must remain bound in its admitted room");
            debug_assert_eq!(
                self.locations
                    .get(&identity)
                    .and_then(|held| held.get(participant))
                    .map(|held| held.connection),
                Some(location.connection)
            );
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "a local publication must retain its accepted publisher until withdrawal"
    )]
    fn local_origin(
        &self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
    ) -> Option<BoundParticipantLocation> {
        if self.ingress.contains_key(&identity) {
            return None;
        }
        Some(
            BoundParticipantLocation::in_room(registry, &identity.publisher, identity.room_id)
                .expect("published local track must have a bound publisher"),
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

    fn stage_fabric_interests(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        desired: Option<&DesiredTrackState>,
        stager: &mut TrackLifecycleStager,
    ) {
        let mut current = std::collections::BTreeSet::new();
        if let Some(desired) = desired {
            for location in desired
                .bindings
                .iter()
                .filter_map(|id| desired.locations.get(id))
            {
                if !desired.receiver_grants(*location) {
                    current.insert(location.connection.into());
                }
            }
            current.extend(self.direct_native_targets(identity, desired));
        }
        let publication = identity.publication_id;
        let change = self.fabric_subscribers.replace(publication, &current);
        let mut changes = BTreeMap::new();
        let delta = || FabricInterests {
            publication,
            revoke: Vec::new(),
            cutoff: None,
            subscribe: Vec::new(),
        };
        for grant in change.closed {
            if let Some((_, meta)) = registry.get_connection(grant.connection()) {
                changes
                    .entry(meta.shard_id)
                    .or_insert_with(delta)
                    .revoke
                    .push(grant);
            }
        }
        for subscriber in change.opened {
            if let Some((participant, meta)) = registry.get_connection(subscriber.connection())
                && let Some(location) = BoundParticipantLocation::new(participant, meta)
                && !desired.is_some_and(|desired| desired.direct_rtp(location))
            {
                changes
                    .entry(location.shard)
                    .or_insert_with(delta)
                    .subscribe
                    .push(subscriber);
            }
        }
        for (shard, change) in changes {
            stager
                .operations
                .push(TrackLifecycleOperation::Interests { shard, change });
        }
    }

    fn direct_native_targets<'a>(
        &'a self,
        identity: TrackAncestry,
        desired: &'a DesiredTrackState,
    ) -> impl Iterator<Item = Target> + 'a {
        self.topology
            .enabled_receivers(identity.room_id, identity.publication_id)
            .filter(move |(connection, _)| {
                let subscriber = Subscriber::Connection(*connection);
                desired.bindings.contains(&subscriber)
                    && desired
                        .locations
                        .get(&subscriber)
                        .is_some_and(|location| desired.receiver_grants(*location))
            })
            .map(|(connection, reference)| Target {
                connection,
                receiver: Some(reference),
            })
    }

    fn stage_local_matches(
        &self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        stager: &mut TrackLifecycleStager,
    ) {
        let Some(sources) = self
            .local_rtp_sources
            .get(&identity)
            .filter(|_| desired.origin.is_some())
        else {
            return;
        };
        let whep = desired
            .direct_whep_locations()
            .map(|location| (location.connection.into(), location.shard));
        let native = self
            .direct_native_targets(identity, desired)
            .filter_map(|target| {
                let location = desired
                    .locations
                    .get(&Subscriber::Connection(target.connection))?;
                Some((target, location.shard))
            });
        for (target, shard) in whep.chain(native) {
            let Some(grant) = self.fabric_subscribers.get(identity.publication_id, target) else {
                continue;
            };
            for source in sources {
                let selected_encoding = (target.receiver.is_some()
                    && desired.track.described()
                    && source.capability.emission().selects_dd_encoding())
                .then_some(source.encoding);
                // WHEP requests a whole stream, not a decode target. Bind the
                // base encoding regardless of the order sources become ready.
                let whole = if target.receiver.is_none() && desired.track.layers().len() > 1 {
                    desired.track.lowest_quality().is_some_and(|layer| {
                        layer
                            .encoding
                            .matches(source.encoding.primary, source.encoding.rid)
                            && layer.rid == source.encoding.rid
                    })
                } else {
                    sources.len() == 1
                };
                if whole || selected_encoding.is_some() {
                    stager.update(
                        shard,
                        ShardUpdateOp::InstallDirectRtp {
                            shard,
                            grant: grant.clone(),
                            source: source.capability.clone(),
                            selected_encoding,
                        },
                    );
                }
            }
        }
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
        let direct = self.topology.track(identity).is_some_and(|track| {
            let origin = (!self.ingress.contains_key(&identity))
                .then(|| registry.get_incarnation(identity.publisher, track.meta().connection_id))
                .flatten()
                .and_then(|meta| BoundParticipantLocation::new(identity.publisher, meta));
            is_direct_rtp(track, origin, location)
        });
        if direct {
            if location.native_rtc
                && let ParticipantEffect::TrackCandidateRemoved {
                    publication_id,
                    reason,
                } = effect
            {
                stager.participant(
                    &self.topology,
                    location,
                    ParticipantEffect::NativeSourceRemoved {
                        publication_id,
                        reason,
                    },
                );
            }
            return;
        }

        stager.participant(&self.topology, location, effect);
    }

    fn stage_track_removal(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        stager: &mut TrackLifecycleStager,
    ) {
        self.stage_fabric_interests(identity, registry, None, stager);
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

        if !self.ingress.contains_key(&identity)
            && let Some(origin) =
                BoundParticipantLocation::in_room(registry, &identity.publisher, identity.room_id)
        {
            stager.participant(
                &self.topology,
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
        track::{DataLane, SelectionPolicy, Topic, TrackMeta},
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum EffectKind {
        LocalDemand,
        CandidateAdded,
        CandidateRemoved,
        Subscribed,
        Unsubscribed,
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

    fn setup(participants: &[(u8, u8, usize)]) -> (TrackLifecycle, RoomRegistry) {
        let mut registry = RoomRegistry::new();
        for (seed, room_seed, shard) in participants {
            register(&mut registry, *seed, room(*room_seed), *shard);
        }
        (TrackLifecycle::new(), registry)
    }

    fn effect_kind(effect: &ParticipantEffect) -> EffectKind {
        match effect {
            ParticipantEffect::TrackCandidateAdded { .. } => EffectKind::CandidateAdded,
            ParticipantEffect::TrackCandidateRemoved { .. }
            | ParticipantEffect::NativeSourceRemoved { .. } => EffectKind::CandidateRemoved,
            ParticipantEffect::TrackSubscribed { .. } => EffectKind::Subscribed,
            ParticipantEffect::TrackUnsubscribed { .. } => EffectKind::Unsubscribed,
            ParticipantEffect::LocalDemand { .. } => EffectKind::LocalDemand,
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

    fn fabric_interest_changes(
        outcome: &TrackLifecycleOutcome,
    ) -> Vec<(ShardId, &FabricInterests)> {
        outcome
            .operations
            .iter()
            .filter_map(|op| match op {
                TrackLifecycleOperation::Interests { shard, change } => Some((*shard, change)),
                _ => None,
            })
            .collect()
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

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "bindings must be candidates")]
    fn committed_track_rejects_a_binding_without_a_candidate() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        lifecycle
            .bindings
            .get_mut(&identity)
            .unwrap()
            .insert(Subscriber::Joined(endpoint(2, 1)));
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
                assert_eq!(
                    lifecycle.locations[identity][participant].connection,
                    location.connection
                );
            }
        }
    }

    fn publish_audio(
        lifecycle: &mut TrackLifecycle,
        registry: &RoomRegistry,
        publisher: u8,
        room_seed: u8,
    ) -> (TrackAncestry, TrackLifecycleOutcome) {
        let track = track(TrackKind::Audio, publisher, room_seed, "audio");
        let identity = TrackAncestry::from_track(&track);
        let outcome = lifecycle
            .publish(track, registry)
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
        let (mut lifecycle, registry) = setup(&[(1, 1, 0)]);
        let (identity, outcome) = publish_audio(&mut lifecycle, &registry, 1, 1);

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::Published]);
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());

        assert_eq!(published_track_id(&outcome), Some(identity.publication_id));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn subscription_declared_before_publication_is_applied_on_publish() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let outcomes = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );
        assert!(outcomes.is_empty());

        let (identity, outcome) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let changes = fabric_interest_changes(&outcome);
        let [(shard, change)] = changes.as_slice() else {
            panic!("expected one Fabric interest change");
        };
        assert_eq!(*shard, ShardId::new(0));
        assert_eq!(change.publication, identity.publication_id);
        assert_eq!(
            change
                .subscribe
                .iter()
                .map(crate::route::fabric::subscriber::Subscriber::connection)
                .collect::<Vec<_>>(),
            [registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id]
        );
        assert!(change.revoke.is_empty());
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
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
            )
            .pop()
            .unwrap();

        assert_eq!(
            effect_kinds(&outcome),
            vec![EffectKind::CandidateAdded, EffectKind::Subscribed]
        );
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn allocated_local_subscription_stays_candidate_until_activation() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let subscribe = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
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
        );
        assert_eq!(effect_kinds(&activate), vec![EffectKind::Subscribed]);
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));

        let deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );
        assert_eq!(effect_kinds(&deactivate), vec![EffectKind::Unsubscribed]);
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(!lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn authorized_transit_retains_import_authority_without_a_subscriber() {
        let mut links = pulsebeam_link::LinkControl::new().unwrap();
        let upstream = links.reserve_network_id().unwrap();
        let unrelated = links.reserve_network_id().unwrap();
        let registry = RoomRegistry::new();
        let mut lifecycle = TrackLifecycle::new();
        let remote = track(TrackKind::Data, 1, 1, "transit");
        let publication = remote.meta().id;
        let published = lifecycle
            .publish_ingress(remote, upstream, &registry)
            .unwrap();
        assert!(published.operations.is_empty());
        assert!(
            lifecycle
                .set_wan_transit(room(1), publication, unrelated, true, &registry)
                .is_none()
        );
        let installed = lifecycle
            .set_wan_transit(room(1), publication, upstream, true, &registry)
            .unwrap();
        let scope = lifecycle.import_scope(room(1), publication).unwrap();
        assert_eq!(scope.ingress, upstream);
        assert!(installed.operations.is_empty());
        let retired = lifecycle
            .set_wan_transit(room(1), publication, upstream, false, &registry)
            .unwrap();
        assert_eq!(retired.withdraw_import, Some(scope));
        assert!(lifecycle.import_scope(room(1), publication).is_none());
        assert!(retired.operations.is_empty());
    }

    #[test]
    fn remote_candidate_has_no_grant_until_activation() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
            )
            .pop()
            .unwrap();

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::CandidateAdded]);
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn remote_activation_binds_the_exact_candidate() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
        );

        let outcome = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::Subscribed]);
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn direct_rtc_installs_an_exact_grant_without_a_remote_view() {
        use pulsebeam_core::fabric::Profile;
        for profile in [Profile::Opus, Profile::H264, Profile::Vp8, Profile::Vp9] {
            for (sender, receiver) in [
                (SignalingProtocol::Whip, SignalingProtocol::Whep),
                (SignalingProtocol::Whip, SignalingProtocol::State),
                (SignalingProtocol::State, SignalingProtocol::Whep),
            ] {
                assert_direct_rtp_match(profile, sender, receiver, false);
            }
        }
        assert_direct_rtp_match(
            Profile::Vp9,
            SignalingProtocol::State,
            SignalingProtocol::Whep,
            true,
        );
        for (profile, selected) in [
            (Profile::Opus, false),
            (Profile::H264, false),
            (Profile::H264, true),
            (Profile::Av1, false),
            (Profile::Vp8, false),
            (Profile::Vp8, true),
            (Profile::Vp9, false),
            (Profile::Vp9, true),
            (Profile::Av1, true),
        ] {
            assert_direct_rtp_match(
                profile,
                SignalingProtocol::State,
                SignalingProtocol::State,
                selected,
            );
        }
    }

    fn assert_direct_rtp_match(
        profile: pulsebeam_core::fabric::Profile,
        sender_profile: SignalingProtocol,
        receiver_profile: SignalingProtocol,
        selected: bool,
    ) {
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        let mut registry = RoomRegistry::new();
        let mut lifecycle = TrackLifecycle::new();
        let mut join = |id, shard, profile| {
            let connection = ConnectionId::new();
            let shard = ShardId::new(shard);
            registry
                .commit_candidate(
                    participant(id),
                    room(1),
                    shard,
                    shard.index(),
                    crate::route::NodeTransportAddress::new(
                        crate::route::TransportRoute::new(shard, 1),
                        1,
                    ),
                    connection,
                    profile,
                )
                .unwrap();
            connection
        };
        let publisher = join(1, 0, sender_profile);
        let receiver = join(2, 1, receiver_profile);
        if sender_profile == SignalingProtocol::State {
            registry.mark_native_rtc(publisher);
        }
        let native = receiver_profile == SignalingProtocol::State;
        if native {
            registry.mark_native_rtc(receiver);
        }
        let joined_room = room(1);
        registry.update_authorization(
            &participant(2), receiver,
            super::super::controller::AuthorizationLease::from_verified(
                pulsebeam_core::auth::VerifiedAuthorization {
                    token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                    grants: serde_json::from_value(serde_json::json!([{"rooms":[joined_room.room.as_str()],"allow":["join","discover","subscribe"]}])).unwrap(),
                    project_id: joined_room.project,
                    room_id: Some(joined_room.room),
                    participant_id: participant(2),
                    expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100),
                },
                std::time::UNIX_EPOCH,
                pulsebeam_runtime::time::Instant::now(),
            ).unwrap(),
        );
        let (kind, extensions) = match profile {
            Profile::Opus => (TrackKind::Audio, &[][..]),
            Profile::H264 | Profile::Av1 => {
                (TrackKind::Video, &[ExtensionKind::DependencyDescriptor][..])
            }
            Profile::Vp8 | Profile::Vp9 if selected => {
                (TrackKind::Video, &[ExtensionKind::DependencyDescriptor][..])
            }
            Profile::Vp8 | Profile::Vp9 => (TrackKind::Video, &[][..]),
            _ => unreachable!(),
        };
        let mut meta = track(kind, 1, 1, "direct-rtp").meta().clone();
        meta.connection_id = publisher;
        let publication = meta.id;
        let source = if kind == TrackKind::Video {
            let layer = crate::track::TrackLayer {
                meta: meta.clone(),
                rid: None,
                encoding: crate::track::SourceEncoding::Ssrc(1_u32.into()),
                quality: crate::track::LayerQuality::Low,
            };
            let mut layers = vec![layer];
            if selected && !native {
                layers.push(crate::track::TrackLayer {
                    encoding: crate::track::SourceEncoding::Ssrc(2_u32.into()),
                    quality: crate::track::LayerQuality::High,
                    ..layers[0].clone()
                });
            }
            let Track::Video(mut video) = Track::video(meta.clone(), layers) else {
                unreachable!()
            };
            use pulsebeam_proto::state::{
                CodecFormat, H264Parameters, Vp8Parameters, Vp9Parameters, codec_format::Codec,
            };
            video.format = Some(match profile {
                Profile::H264 => CodecFormat::from(Codec::H264(H264Parameters {
                    profile_level_id: Some(0x42e01f),
                    level_asymmetry_allowed: Some(true),
                })),
                Profile::Vp8 => CodecFormat::from(Codec::Vp8(Vp8Parameters {})),
                Profile::Vp9 => CodecFormat::from(Codec::Vp9(Vp9Parameters {
                    profile_id: Some(0),
                })),
                Profile::Av1 => crate::control::rtp::capabilities()
                    .codecs
                    .into_iter()
                    .filter_map(|cap| cap.format)
                    .find(|format| format.mime_type == "video/av1")
                    .unwrap(),
                _ => unreachable!(),
            });
            video.guarantees_video_dd = selected;
            Track::Video(video)
        } else {
            crate::control::native::fixture::audio_track(meta.clone())
        };
        lifecycle.publish(source, &registry).unwrap();
        let subscribed = lifecycle.set_owned_subscription(
            receiver,
            super::super::topology::OwnedSubscription {
                subscriber: participant(2),
                source_room: room(1),
                reference: 1,
                track: publication,
                enabled: true,
            },
            &registry,
        );
        assert_eq!(subscribed.len(), 1);
        let demand = |outcome: &TrackLifecycleOutcome| {
            outcome.operations.iter().find_map(|op| match op {
                TrackLifecycleOperation::ParticipantEffect {
                    connection,
                    effect:
                        ParticipantEffect::LocalDemand {
                            publication_id,
                            active,
                        },
                    ..
                } => {
                    assert_eq!(
                        (*connection, *publication_id),
                        (meta.connection_id, publication)
                    );
                    Some(*active)
                }
                _ => None,
            })
        };
        let managed = sender_profile == SignalingProtocol::State;
        assert_eq!(demand(&subscribed[0]), managed.then_some(true));
        let (_fabric, actor, _service) = crate::fabric::Control::fixture(publication);
        let encoding = RtpSourceEncoding {
            primary: 1_u32.into(),
            rid: None,
            payload_type: 96_u8.into(),
        };
        let mut emission = Emission::new(profile, extensions).unwrap();
        if selected && profile == Profile::Av1 {
            emission = emission.with_required_av1_dd().unwrap();
        }
        let _higher = (selected && !native).then(|| {
            let high = actor.publisher(emission, None, None).unwrap();
            let staged = lifecycle
                .set_local_rtp_source_ready(
                    &meta,
                    RtpSourceEncoding {
                        primary: 2_u32.into(),
                        ..encoding
                    },
                    high.source(),
                    &registry,
                )
                .unwrap();
            assert!(!staged.operations.iter().any(|op| matches!(
                op,
                TrackLifecycleOperation::Update {
                    op: ShardUpdateOp::InstallDirectRtp { .. },
                    ..
                }
            )));
            high
        });
        let publisher = actor.publisher(emission, None, None).unwrap();
        let changes = lifecycle
            .set_local_rtp_source_ready(&meta, encoding, publisher.source(), &registry)
            .unwrap();
        let mut installs = changes
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::Update {
                    op:
                        ShardUpdateOp::InstallDirectRtp {
                            grant,
                            selected_encoding,
                            source,
                            ..
                        },
                    ..
                } => {
                    assert_eq!(source.incarnation(), publisher.source().incarnation());
                    assert_eq!(*selected_encoding, (native && selected).then_some(encoding));
                    Some(grant.clone())
                }
                _ => None,
            });
        let grant = installs.next().unwrap();
        assert!(installs.next().is_none());
        assert_eq!(grant.connection(), receiver);
        assert_eq!(grant.publication(), publication);
        assert_eq!(grant.target().receiver, native.then_some(1));
        assert!(grant.is_live());
        assert_eq!(demand(&changes), None);
        let unsubscribed =
            lifecycle.unsubscribe_owned(room(1), Subscriber::Connection(receiver), 1, &registry);
        assert_eq!(demand(&unsubscribed[0]), managed.then_some(false));
        assert!(!grant.is_live());
        if native {
            lifecycle.set_owned_subscription(
                receiver,
                super::super::topology::OwnedSubscription {
                    subscriber: participant(2),
                    source_room: room(1),
                    reference: 2,
                    track: publication,
                    enabled: false,
                },
                &registry,
            );
            let ended = lifecycle
                .unpublish(endpoint(1, 1), publication, &registry)
                .unwrap();
            assert!(ended.operations.iter().any(|operation| matches!(operation,
                TrackLifecycleOperation::ParticipantEffect {
                    connection,
                    effect: ParticipantEffect::NativeSourceRemoved { publication_id, reason: crate::participant::effect::TrackRemoval::SourceEnded },
                    ..
                } if *connection == receiver && *publication_id == publication
            )));
        }
    }

    #[test]
    fn publisher_anchor_requires_a_committed_source_and_live_publication() {
        use pulsebeam_core::fabric::Profile;
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let connection = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
        let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
        meta.connection_id = connection;
        let track = Track::audio(meta);
        let identity = TrackAncestry::from_track(&track);
        lifecycle.publish(track, &registry).unwrap();
        let anchor = |lifecycle: &TrackLifecycle| {
            lifecycle
                .network_publisher(room(1), identity.publication_id, &registry)
                .map(|publisher| publisher.anchor)
        };
        assert!(anchor(&lifecycle).is_none());
        lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
        );
        lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );
        assert!(anchor(&lifecycle).is_none());
        let meta = lifecycle.topology.track(identity).unwrap().meta().clone();
        let (_fabric, actor, _driver) = crate::fabric::Control::fixture(meta.id);
        let encoding = RtpSourceEncoding {
            primary: 1_u32.into(),
            rid: None,
            payload_type: 96_u8.into(),
        };
        let publisher = |profile| {
            actor
                .publisher(Emission::new(profile, &[]).unwrap(), None, None)
                .unwrap()
        };
        let wrong = publisher(Profile::H264);
        assert!(
            lifecycle
                .set_local_rtp_source_ready(&meta, encoding, wrong.source(), &registry)
                .is_none()
        );
        let audio = publisher(Profile::Opus);
        lifecycle
            .set_local_rtp_source_ready(&meta, encoding, audio.source(), &registry)
            .unwrap();
        assert_eq!(
            anchor(&lifecycle),
            Some(crate::fabric::PublisherAnchor {
                publication: identity.publication_id,
                connection,
                incarnation: audio.source().incarnation(),
                emission: audio.source().emission(),
            })
        );
        assert!(
            lifecycle
                .set_local_rtp_source_ready(&meta, encoding, audio.source(), &registry)
                .is_none()
        );
        drop(audio);
        assert!(anchor(&lifecycle).is_none());
        lifecycle
            .unpublish(endpoint(1, 1), identity.publication_id, &registry)
            .unwrap();
        assert!(lifecycle.local_rtp_sources.is_empty());
        assert!(anchor(&lifecycle).is_none());
    }

    #[test]
    fn remote_deactivation_retains_the_candidate() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
        );
        let _ = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );

        let outcome = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );

        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(!lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert_eq!(effect_kinds(&outcome), vec![EffectKind::Unsubscribed]);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn network_branches_require_a_current_publication_in_the_exact_room() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        for kind in [TrackKind::Audio, TrackKind::Video] {
            let mut publication = track(kind, 1, 1, "network");
            publication.meta_mut().connection_id = connection;
            publication.meta_mut().id = connection.fixture_publication(kind, "network");
            let id = publication.id();
            assert!(lifecycle.publish(publication, &registry).is_some());
            assert_eq!(
                lifecycle
                    .network_source(room(1), id, &registry)
                    .map(Track::id),
                Some(id)
            );
            assert!(lifecycle.network_source(room(2), id, &registry).is_none());
            assert!(
                lifecycle
                    .unpublish(
                        EndpointKey {
                            room: room(1),
                            participant: participant(1)
                        },
                        id,
                        &registry,
                    )
                    .is_some()
            );
            assert!(lifecycle.network_source(room(1), id, &registry).is_none());
        }
    }

    #[test]
    fn removing_last_remote_candidate_withdraws_its_interest() {
        let (mut lifecycle, mut registry) = setup(&[(1, 1, 0), (2, 1, 1), (3, 2, 1)]);
        let mut publication = track(TrackKind::Audio, 1, 1, "audio");
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        publication.meta_mut().connection_id = connection;
        publication.meta_mut().id = connection.fixture_publication(TrackKind::Audio, "audio");
        let identity = TrackAncestry::from_track(&publication);
        let _ = lifecycle.publish(publication, &registry);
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
                .set_owned_subscription(denied_connection, denied, &registry)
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
        );

        let outcome = lifecycle
            .unsubscribe(room(1), participant(2), TrackSelector::audio(), &registry)
            .pop()
            .unwrap();

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::CandidateRemoved]);
        assert!(lifecycle.candidates[&identity].is_empty());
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
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );

        let outcome = lifecycle
            .unsubscribe(room(1), participant(2), TrackSelector::audio(), &registry)
            .pop()
            .unwrap();

        assert_eq!(
            effect_kinds(&outcome),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn colocated_subscribers_withdraw_independently() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1), (3, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );
        assert_eq!(lifecycle.bindings[&identity].len(), 2);

        let first_remove = lifecycle
            .unsubscribe(room(1), participant(2), TrackSelector::audio(), &registry)
            .pop()
            .unwrap();
        assert_eq!(
            effect_kinds(&first_remove),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert_eq!(
            lifecycle.bindings[&identity],
            HashSet::from([endpoint(3, 1).into()])
        );

        let second_remove = lifecycle
            .unsubscribe(room(1), participant(3), TrackSelector::audio(), &registry)
            .pop()
            .unwrap();
        assert_eq!(
            effect_kinds(&second_remove),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn active_remote_shards_are_independent() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1), (3, 1, 2)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );

        assert_eq!(lifecycle.bindings[&identity].len(), 2);

        let outcome = lifecycle
            .unsubscribe(room(1), participant(2), TrackSelector::audio(), &registry)
            .pop()
            .unwrap();

        assert_eq!(
            effect_kinds(&outcome),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert_eq!(
            lifecycle.bindings[&identity],
            HashSet::from([endpoint(3, 1).into()])
        );
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn overlapping_subscriptions_do_not_duplicate_candidate_or_binding_state() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let exact = TrackSelector::track(identity.publication_id);

        let first = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
            )
            .pop()
            .unwrap();
        assert_eq!(
            effect_kinds(&first),
            vec![EffectKind::CandidateAdded, EffectKind::Subscribed]
        );
        let connection = registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id;
        let changes = fabric_interest_changes(&first);
        let [(shard, change)] = changes.as_slice() else {
            panic!("expected one Fabric interest");
        };
        assert_eq!(*shard, ShardId::new(0));
        assert_eq!(change.publication, identity.publication_id);
        let [held] = change.subscribe.as_slice() else {
            panic!("one subscriber owns the overlapping interests");
        };
        assert_eq!(held.connection(), connection);
        assert!(held.is_live());
        assert!(change.revoke.is_empty());

        let second = lifecycle
            .subscribe(
                room(1),
                participant(2),
                exact.clone(),
                SelectionPolicy::All,
                &registry,
            )
            .pop()
            .unwrap();
        assert!(effect_kinds(&second).is_empty());
        assert!(fabric_interest_changes(&second).is_empty());

        let mut moved = lifecycle.desired_state(identity, &registry);
        moved
            .locations
            .get_mut(&endpoint(2, 1).into())
            .unwrap()
            .shard = ShardId::new(1);
        let mut stager = TrackLifecycleStager::new(second.generation);
        lifecycle.stage_fabric_interests(identity, &registry, Some(&moved), &mut stager);
        assert!(fabric_interest_changes(&stager.finish()).is_empty());

        let remove_exact = lifecycle
            .unsubscribe(room(1), participant(2), exact, &registry)
            .pop()
            .unwrap();
        assert!(effect_kinds(&remove_exact).is_empty());
        assert!(fabric_interest_changes(&remove_exact).is_empty());
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));

        let remove_last = lifecycle
            .unsubscribe(room(1), participant(2), TrackSelector::audio(), &registry)
            .pop()
            .unwrap();
        assert!(!held.is_live());
        let changes = fabric_interest_changes(&remove_last);
        let [(_, change)] = changes.as_slice() else {
            panic!("expected one Fabric revocation");
        };
        assert_eq!(change.publication, identity.publication_id);
        assert_eq!(change.revoke.len(), 1);
        assert_eq!(change.revoke[0].connection(), connection);
        assert!(!change.revoke[0].is_live());
        assert!(change.subscribe.is_empty());
        assert_eq!(
            effect_kinds(&remove_last),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn selector_scan_resolves_quiet_sources_in_granted_rooms_but_never_self() {
        use super::super::permissions::Component;

        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0), (3, 2, 0), (4, 3, 0)]);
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
            lifecycle.publish(source, &registry).unwrap();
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
        use pulsebeam_link::LinkControl;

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
        let mut control = LinkControl::new().unwrap();
        let peer = control.reserve_network_id().unwrap();
        let mut lifecycle = TrackLifecycle::new();
        lifecycle
            .reconcile_routed_ingress(track.clone(), peer, HashSet::from([one]), true, &registry)
            .unwrap();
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
        lifecycle
            .reconcile_routed_ingress(track.clone(), peer, HashSet::new(), true, &registry)
            .unwrap();
        assert!(
            lifecycle
                .source_for_connection(room, one, publication, &registry)
                .is_none()
        );
        assert!(lifecycle.source_exact(room, publication).is_some());
        lifecycle
            .withdraw_routed_ingress(endpoint, publication, &registry)
            .unwrap();
        assert!(lifecycle.source_exact(room, publication).is_none());

        lifecycle
            .publish_ingress(track.clone(), peer, &registry)
            .unwrap();
        lifecycle
            .reconcile_routed_ingress(track, peer, HashSet::new(), true, &registry)
            .unwrap();
        assert!(lifecycle.uses_routed_receive(room, publication));
        assert!(lifecycle.ingress_sources(endpoint).next().is_some());
        lifecycle
            .withdraw_routed_ingress(endpoint, publication, &registry)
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
        lifecycle.publish(first, &registry).unwrap();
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
            lifecycle.publish(track, &registry).unwrap();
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

        lifecycle.publish(second, &registry).unwrap();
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
    fn publisher_is_never_its_own_candidate() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(1),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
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
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 2, 1)]);
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        let mut publication = track(TrackKind::Audio, 1, 1, "audio");
        publication.meta_mut().connection_id = connection;
        publication.meta_mut().id = connection.fixture_publication(TrackKind::Audio, "audio");
        let identity = TrackAncestry::from_track(&publication);
        lifecycle.publish(publication, &registry).unwrap();

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::All,
                &registry,
            )
            .pop()
            .unwrap();

        assert!(effect_kinds(&outcome).is_empty());
        assert!(lifecycle.candidates[&identity].is_empty());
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
        let admitted = lifecycle.set_owned_subscription(connection, owned(), &registry);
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
        );
        assert_eq!(lifecycle.candidates[&identity], HashSet::from([owner]));
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);

        lifecycle.unsubscribe_owned(room(1), owner, 1, &registry);
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);

        lifecycle.set_owned_subscription(connection, owned(), &registry);
        assert!(
            lifecycle
                .remove_participant(
                    EndpointKey {
                        room: room(1),
                        participant: participant(2),
                    },
                    &registry,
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
            )
            .pop()
            .unwrap();

        assert!(effect_kinds(&outcome).is_empty());
        assert!(lifecycle.candidates[&identity].is_empty());
    }

    #[test]
    fn unpublish_with_local_binding_removes_effects_before_origin_view() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );

        let outcome = lifecycle
            .unpublish(
                EndpointKey {
                    room: room(1),
                    participant: participant(1),
                },
                identity.publication_id,
                &registry,
            )
            .unwrap();

        assert_eq!(
            effect_kinds(&outcome),
            vec![
                EffectKind::Unsubscribed,
                EffectKind::CandidateRemoved,
                EffectKind::Unpublished
            ]
        );
        assert!(!lifecycle.topology.contains(identity));
        assert!(!lifecycle.candidates.contains_key(&identity));
        assert!(!lifecycle.bindings.contains_key(&identity));
    }

    #[test]
    fn unpublish_revokes_the_exact_remote_grant() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );

        let outcome = lifecycle
            .unpublish(
                EndpointKey {
                    room: room(1),
                    participant: participant(1),
                },
                identity.publication_id,
                &registry,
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
        let connection = registry.get_endpoint(endpoint(2, 1)).unwrap().connection_id;
        let changes = fabric_interest_changes(&outcome);
        let [(shard, change)] = changes.as_slice() else {
            panic!("publication removal must revoke its exact interest");
        };
        assert_eq!(*shard, ShardId::new(1));
        assert_eq!(change.publication, identity.publication_id);
        assert_eq!(change.revoke.len(), 1);
        assert_eq!(change.revoke[0].connection(), connection);
        assert!(!change.revoke[0].is_live());
        assert!(change.subscribe.is_empty());
        assert!(!lifecycle.topology.contains(identity));
    }

    #[test]
    fn removing_a_subscriber_reconciles_its_tracks() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(2),
            },
            &registry,
        );
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            effect_kinds(&outcomes[0]),
            vec![EffectKind::Unsubscribed, EffectKind::CandidateRemoved]
        );
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn removing_a_publisher_retires_all_of_its_tracks_without_empty_generations() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let audio = publish_audio(&mut lifecycle, &registry, 1, 1).0;
        let video = track(TrackKind::Video, 1, 1, "video");
        let video_identity = TrackAncestry::from_track(&video);
        let _ = lifecycle.publish(video, &registry).unwrap();
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::video(),
            SelectionPolicy::All,
            &registry,
        );

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(1),
            },
            &registry,
        );

        assert_eq!(
            outcomes.len(),
            1,
            "all retiring tracks share one removal generation"
        );
        assert!(!lifecycle.topology.contains(audio));
        assert!(!lifecycle.topology.contains(video_identity));
        assert!(lifecycle.candidates.is_empty());
        assert!(lifecycle.bindings.is_empty());
    }

    #[test]
    fn removing_unrelated_participant_emits_no_generation() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let _ = publish_audio(&mut lifecycle, &registry, 1, 1);
        let generation = lifecycle.generation;

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(2),
            },
            &registry,
        );
        assert!(outcomes.is_empty());
        assert_eq!(lifecycle.generation, generation);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn subscriber_removed_from_registry_before_lifecycle_cleanup_does_not_leave_state() {
        let (mut lifecycle, mut registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );
        registry.remove_participant(&participant(2));

        let outcomes = lifecycle.remove_participant(
            EndpointKey {
                room: room(1),
                participant: participant(2),
            },
            &registry,
        );
        assert_eq!(outcomes.len(), 1);
        assert!(effect_kinds(&outcomes[0]).is_empty());
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn generation_advances_once_per_reconciled_track() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let _ = publish_audio(&mut lifecycle, &registry, 1, 1);
        let video = track(TrackKind::Video, 1, 1, "video");
        let _ = lifecycle.publish(video, &registry).unwrap();
        let before = lifecycle.generation;

        let outcomes = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
        );

        assert_eq!(outcomes.len(), 1);
        assert_eq!(lifecycle.generation, before + 1);
        assert_eq!(outcomes[0].generation, before + 1);
    }

    #[test]
    fn repeated_activation_and_deactivation_are_idempotent_at_the_lifecycle_boundary() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
        );

        let first_activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );
        assert_eq!(effect_kinds(&first_activate), vec![EffectKind::Subscribed]);

        let second_activate = lifecycle.activate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );
        assert!(effect_kinds(&second_activate).is_empty());

        let first_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );
        assert_eq!(
            effect_kinds(&first_deactivate),
            vec![EffectKind::Unsubscribed]
        );

        let second_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
        );
        assert!(effect_kinds(&second_deactivate).is_empty());
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn unsubscribing_a_missing_selector_is_a_true_noop() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0)]);
        let _ = publish_audio(&mut lifecycle, &registry, 1, 1);
        let generation = lifecycle.generation;

        let outcomes =
            lifecycle.unsubscribe(room(1), participant(2), TrackSelector::audio(), &registry);

        assert!(outcomes.is_empty());
        assert_eq!(lifecycle.generation, generation);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn one_generation_orders_multiple_participant_transitions_by_participant_identity() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 0), (3, 1, 0)]);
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

        let outcome = lifecycle.reconcile(identity, &registry);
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
            setup(&[(1, 1, 0), (2, 1, 1), (3, 1, 1), (4, 1, 2), (5, 1, 2)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        for subscriber in 2_u8..=5 {
            let _ = lifecycle.subscribe(
                room(1),
                participant(subscriber),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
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
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn long_activation_churn_preserves_the_publication_lifetime() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);
        let _ = lifecycle.subscribe(
            room(1),
            participant(2),
            TrackSelector::audio(),
            SelectionPolicy::Allocated,
            &registry,
        );
        let lifetime = lifecycle.topology.lifetime(identity.publication_id);

        for _ in 0..1_000 {
            let activate = lifecycle.activate(
                room(1),
                participant(1),
                identity.publication_id,
                endpoint(2, 1),
                &registry,
            );
            assert_eq!(effect_kinds(&activate), vec![EffectKind::Subscribed]);
            assert_eq!(
                lifecycle.topology.lifetime(identity.publication_id),
                lifetime
            );
            assert_internal_invariants(&lifecycle, &registry);

            let deactivate = lifecycle.deactivate(
                room(1),
                participant(1),
                identity.publication_id,
                endpoint(2, 1),
                &registry,
            );
            assert_eq!(effect_kinds(&deactivate), vec![EffectKind::Unsubscribed]);
            assert_eq!(
                lifecycle.topology.lifetime(identity.publication_id),
                lifetime
            );
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn every_candidate_effect_carries_the_stable_track_id() {
        let (mut lifecycle, registry) = setup(&[(1, 1, 0), (2, 1, 1)]);
        let (identity, _) = publish_audio(&mut lifecycle, &registry, 1, 1);

        let outcome = lifecycle
            .subscribe(
                room(1),
                participant(2),
                TrackSelector::audio(),
                SelectionPolicy::Allocated,
                &registry,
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
    }
}
