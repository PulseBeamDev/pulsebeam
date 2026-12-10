use std::{
    collections::{BTreeMap, HashMap, HashSet},
    num::NonZeroUsize,
};

use pulsebeam_runtime::time::Instant;
use vstd::prelude::*;

use crate::{
    control::{
        controller::SignalingProtocol,
        permissions::{ResourcePermissions, SubscriptionSelector},
        registry::RoomRegistry,
        topology::{
            NamedTrack, Subscriber, TrackAncestry, TrackPlacement, TrackPlacementAllocator,
            TrackTopology,
        },
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey},
    id::ShardId,
    participant::ParticipantEffect,
    route::{
        NodeRouteAddress,
        fabric::{RtpSourceEncoding, ShardDataReady, local::Emission, subscriber::Target},
    },
    shard_update::{
        FabricInterests, ShardUpdateOp, TrackDescriptor, TrackPlan, TrackPlanUpdate,
        TrackRouteAction, TrackRuntime,
    },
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

/// Routable placement held for one track on one shard.
///
/// Candidate shards reserve a placement before they become active. `resident`
/// means the shard currently has the track runtime/plan installed.
/// `route_installed` tracks the route table separately because an origin shard
/// only needs a route for tracks with a reverse path.
#[derive(Debug, Clone, Copy)]
struct TrackDestination {
    placement: TrackPlacement,
    resident: bool,
    route_installed: bool,
}

impl TrackDestination {
    fn reserved(placement: TrackPlacement) -> Self {
        Self {
            placement,
            resident: false,
            route_installed: false,
        }
    }
}

pub(super) enum TrackLifecycleOperation {
    Update {
        shard: ShardId,
        op: ShardUpdateOp,
        route_scope: Option<super::link::RouteScope>,
    },
    Plans {
        shard: ShardId,
        plans: Vec<TrackPlanUpdate>,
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

    fn update(&mut self, shard: ShardId, op: ShardUpdateOp) {
        self.route_update(shard, op, None);
    }

    fn route_update(
        &mut self,
        shard: ShardId,
        op: ShardUpdateOp,
        route_scope: Option<super::link::RouteScope>,
    ) {
        self.operations.push(TrackLifecycleOperation::Update {
            shard,
            op,
            route_scope,
        });
    }

    fn plans(&mut self, shard: ShardId, plans: Vec<TrackPlanUpdate>) {
        if !plans.is_empty() {
            self.operations
                .push(TrackLifecycleOperation::Plans { shard, plans });
        }
    }

    fn plan(&mut self, shard: ShardId, publication_id: PublicationKey, plan: Option<TrackPlan>) {
        self.plans(
            shard,
            vec![TrackPlanUpdate {
                publication_id,
                plan,
            }],
        );
    }

    fn participant(&mut self, location: BoundParticipantLocation, effect: ParticipantEffect) {
        self.operations
            .push(TrackLifecycleOperation::ParticipantEffect {
                shard: location.shard,
                connection: location.connection,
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

fn is_direct_rtp(
    track: &Track,
    origin: Option<BoundParticipantLocation>,
    receiver: BoundParticipantLocation,
) -> bool {
    use pulsebeam_proto::state::codec_format::Codec;

    let Some(origin) = origin else { return false };
    let native_opus = origin.native_rtc
        && matches!(track, Track::Audio(audio)
        if audio.format.as_ref().is_some_and(|format| matches!(format.known_codec(), Some(Codec::Opus(_)))));
    if receiver.native_rtc {
        return match track {
            Track::Audio(audio) => {
                (origin.native_rtc || origin.profile == SignalingProtocol::Whip)
                    && audio
                        .format
                        .as_ref()
                        .is_some_and(|format| matches!(format.known_codec(), Some(Codec::Opus(_))))
            }
            Track::Video(video) => {
                origin.native_rtc
                    && (video.uses_spatial_dd()
                        || video.format.as_ref().is_some_and(|format| {
                            format.mime_type.eq_ignore_ascii_case("video/av1")
                                || matches!(format.known_codec(), Some(Codec::H264(_)))
                        }))
            }
            Track::Data(data) => {
                origin.native_rtc && (data.byte_record || data.fabric_source.is_some())
            }
        };
    }
    receiver.profile == SignalingProtocol::Whep
        && (native_opus
            || origin.profile == SignalingProtocol::Whip
                && match track {
                    Track::Audio(_) => true,
                    Track::Video(video) => video.format.as_ref().is_some_and(|format| {
                        matches!(
                            format.known_codec(),
                            Some(Codec::H264(_) | Codec::Vp8(_) | Codec::Vp9(_))
                        )
                    }),
                    Track::Data(_) => false,
                })
}

impl DesiredTrackState {
    fn direct_rtp(&self, receiver: BoundParticipantLocation) -> bool {
        is_direct_rtp(&self.track, self.origin, receiver)
    }
    fn direct_whep_locations(&self) -> impl Iterator<Item = BoundParticipantLocation> + '_ {
        self.bindings
            .iter()
            .filter_map(|subscriber| self.locations.get(subscriber).copied())
            .filter(|location| {
                location.profile == SignalingProtocol::Whep && self.direct_rtp(*location)
            })
    }

    fn candidate_remote_shards(&self) -> Vec<ShardId> {
        let mut shards = self
            .candidates
            .iter()
            .filter_map(|participant| self.locations.get(participant))
            .filter(|location| !self.direct_rtp(**location))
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
            .filter(|location| !self.direct_rtp(**location))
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

struct RuntimePlan {
    shard: ShardId,
    origin: ConnectionId,
    publication_id: PublicationKey,
    remote: Vec<NodeRouteAddress>,
    wan_transit: bool,
    direct_demand: bool,
    reverse: Option<NodeRouteAddress>,
}

#[derive(Clone)]
pub(super) struct LocalRtpSource {
    pub(super) encoding: RtpSourceEncoding,
    pub(super) incarnation: std::num::NonZeroU64,
    pub(super) emission: Emission,
    pub(super) direct: Option<crate::fabric::Source>,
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
    topology: TrackTopology,
    allocator: TrackPlacementAllocator,
    ingress: HashMap<TrackAncestry, pulsebeam_link::NetworkId>,
    transit: HashMap<TrackAncestry, ShardId>,
    routed_ingress: HashMap<TrackAncestry, RoutedIngress>,
    local_rtp_sources: HashMap<
        TrackAncestry,
        arrayvec::ArrayVec<LocalRtpSource, { crate::track::MAX_SIMULCAST_LAYERS }>,
    >,
    placements: HashMap<(TrackAncestry, ShardId), TrackDestination>,
    ordered_receivers: HashMap<ConnectionId, HashMap<u64, ShardDataReady>>,
    candidates: HashMap<TrackAncestry, HashSet<Subscriber>>,
    bindings: HashMap<TrackAncestry, HashSet<Subscriber>>,
    fabric_subscribers: crate::route::fabric::subscriber::Interests,
    // Removal effects still need the applied endpoint after its subscription is gone.
    locations: HashMap<TrackAncestry, HashMap<Subscriber, BoundParticipantLocation>>,
    generation: u64,
}

impl TrackLifecycle {
    pub(crate) fn new(shard_count: usize) -> Self {
        Self {
            topology: TrackTopology::default(),
            allocator: TrackPlacementAllocator::new(shard_count),
            ingress: HashMap::new(),
            transit: HashMap::new(),
            routed_ingress: HashMap::new(),
            local_rtp_sources: HashMap::new(),
            placements: HashMap::new(),
            ordered_receivers: HashMap::new(),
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
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let connection = track.meta().connection_id;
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
        ready: ShardDataReady,
    ) -> Option<ShardDataReady> {
        self.ordered_receivers
            .entry(ready.receiver.connection)
            .or_default()
            .insert(ready.reference, ready)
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

    #[cfg(test)]
    pub(super) fn set_local_rtp_source(
        &mut self,
        meta: &crate::track::TrackMeta,
        encoding: RtpSourceEncoding,
        incarnation: std::num::NonZeroU64,
        emission: Emission,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        self.set_local_rtp_source_ready(
            meta,
            LocalRtpSource {
                encoding,
                incarnation,
                emission,
                direct: None,
            },
            registry,
            now,
        )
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

    pub(super) fn set_local_rtp_source_ready(
        &mut self,
        meta: &crate::track::TrackMeta,
        source: LocalRtpSource,
        registry: &RoomRegistry,
        now: Instant,
    ) -> Option<TrackLifecycleOutcome> {
        let LocalRtpSource {
            encoding,
            incarnation,
            emission,
            ..
        } = source;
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
            TrackKind::Data if matches!(track, Track::Data(data) if data.byte_record) => {
                emission.profile() == Profile::ByteRecord && source.direct.is_some()
            }
            TrackKind::Data => {
                emission.profile() == Profile::Data
                    && track.fabric_data_source() == Some(incarnation)
                    && source.direct.is_some()
            }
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
        sources.try_push(source).ok()?;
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
        now: Instant,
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
        self.release_placements(identity, now);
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
        let identities = self.topology.matching_tracks(room_id, &selector);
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
        let identities = self.topology.matching_tracks(room_id, &selector);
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
        let meta = source.meta();
        let publisher = registry.get_incarnation(meta.origin, meta.connection_id)?;
        (publisher.materialized && publisher.scope.joined_room() == Some(room_id))
            .then_some(publisher.shard_id)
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
                .is_some_and(|placement| placement.route_installed)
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
            self.release_placements(identity, now);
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
        now: Instant,
    ) -> TrackLifecycleOutcome {
        let mut stager = TrackLifecycleStager::new(self.next_generation());
        let mut desired = self.desired_state(identity, registry);

        if let Some(origin) = desired.origin {
            let placement = self.ensure_destination(identity, origin.shard, now);
            self.ensure_reverse_route(identity, &mut desired.track, placement.placement.route);
        }
        self.reserve_candidate_destinations(identity, &desired, now);

        self.stage_participant_transitions(identity, &desired, registry, &mut stager);
        self.stage_fabric_interests(identity, registry, Some(&desired), &mut stager);
        self.reconcile_remote_residency(identity, &desired, &mut stager);
        self.stage_active_views(identity, &desired, &mut stager);
        self.release_unused_destinations(identity, &desired, now);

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
        let origin_location = self.local_origin(identity, registry);
        let origin = origin_location.map(|origin| origin.shard);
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
            if is_direct_rtp(track, origin_location, location) {
                continue;
            }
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
                destination.placement.publication_id,
                identity.publication_id
            );
            debug_assert_eq!(destination.placement.route.shard(), shard);
            debug_assert!(
                destination.resident,
                "candidate runtime must remain resident"
            );
            debug_assert_eq!(
                destination.route_installed,
                if Some(shard) == origin {
                    track.requires_reverse_route()
                } else {
                    active_shards.contains(&shard)
                },
                "route residency must match origin semantics or active bindings"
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
            transit: self.transit_shard(identity).filter(|_| origin.is_none()),
            candidates,
            bindings,
            locations,
        }
    }

    fn ensure_destination(
        &mut self,
        identity: TrackAncestry,
        shard: ShardId,
        now: Instant,
    ) -> TrackDestination {
        if let Some(destination) = self.placements.get(&(identity, shard)).copied() {
            return destination;
        }

        // Track placement is an internal capacity invariant. Supported shard
        // capacity must be lower than the route space, so exhaustion is not
        // a recoverable lifecycle state and is asserted inside TrackPlacementAllocator.
        let placement = self.allocator.allocate(shard, identity, now);
        let destination = TrackDestination::reserved(placement);
        self.placements.insert((identity, shard), destination);
        destination
    }

    #[allow(
        clippy::expect_used,
        reason = "the desired track is cloned from the topology entry updated here"
    )]
    fn ensure_reverse_route(
        &mut self,
        identity: TrackAncestry,
        desired_track: &mut Track,
        route: NodeRouteAddress,
    ) {
        if !desired_track.requires_reverse_route() || desired_track.reverse().is_some() {
            return;
        }

        desired_track.set_reverse(Some(route));
        self.topology
            .track_mut(identity)
            .expect("published track disappeared while installing its reverse route")
            .set_reverse(Some(route));
    }

    fn reserve_candidate_destinations(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        now: Instant,
    ) {
        for shard in desired.candidate_remote_shards() {
            let _ = self.ensure_destination(identity, shard, now);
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
                if !location.native_rtc || !desired.direct_rtp(*location) {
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
                    && desired.locations.get(&subscriber).is_some_and(|location| {
                        location.native_rtc && desired.direct_rtp(*location)
                    })
            })
            .map(|(connection, reference)| Target {
                connection,
                receiver: Some(reference),
            })
    }

    fn reconcile_remote_residency(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        stager: &mut TrackLifecycleStager,
    ) {
        let candidate_shards = desired.candidate_remote_shards();
        let active_shards = desired.active_remote_shards();
        let destinations =
            self.remote_destinations(identity, desired.origin.map(|origin| origin.shard));

        for (shard, destination) in destinations {
            let should_be_resident = candidate_shards.contains(&shard);
            let should_have_route = active_shards.contains(&shard);
            if destination.resident && !should_be_resident {
                self.stage_shard_withdrawal(shard, destination, stager);
                self.set_destination_state(identity, shard, false, false);
                continue;
            }
            if !destination.route_installed && should_have_route {
                stager.route_update(
                    shard,
                    ShardUpdateOp::InstallRoute {
                        address: destination.placement.route,
                        action: TrackRouteAction::Forward {
                            publication_id: destination.placement.publication_id,
                        },
                    },
                    Some(super::link::RouteScope {
                        room: identity.room_id,
                        ingress: self.ingress.get(&identity).copied(),
                    }),
                );
                self.set_route_installed(identity, shard, true);
            } else if destination.route_installed && !should_have_route {
                stager.update(
                    shard,
                    ShardUpdateOp::RetireRoute {
                        address: destination.placement.route,
                    },
                );
                self.set_route_installed(identity, shard, false);
            }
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
        origin: BoundParticipantLocation,
        stager: &mut TrackLifecycleStager,
    ) {
        let placement = self
            .placements
            .get(&(identity, origin.shard))
            .copied()
            .expect("origin placement must exist before staging its track view");
        let origin_was_resident = placement.resident;

        if desired.track.requires_reverse_route() {
            if !placement.route_installed {
                stager.route_update(
                    origin.shard,
                    ShardUpdateOp::InstallRoute {
                        address: placement.placement.route,
                        action: TrackRouteAction::Reverse {
                            publication_id: placement.placement.publication_id,
                        },
                    },
                    Some(super::link::RouteScope {
                        room: identity.room_id,
                        ingress: None,
                    }),
                );
                self.set_route_installed(identity, origin.shard, true);
            }
        } else {
            debug_assert!(
                !placement.route_installed,
                "origin route must only exist for tracks with a reverse path"
            );
        }

        let remote = desired
            .active_remote_shards()
            .into_iter()
            .map(|shard| {
                self.placements
                    .get(&(identity, shard))
                    .expect("active remote shard must have a reserved placement")
                    .placement
                    .route
            })
            .collect();

        self.stage_runtime_and_plan(
            stager,
            RuntimePlan {
                shard: origin.shard,
                origin: origin.connection,
                publication_id: placement.placement.publication_id,
                remote,
                wan_transit: false,
                direct_demand: self
                    .direct_native_targets(identity, desired)
                    .next()
                    .is_some()
                    || (origin.native_rtc && desired.direct_whep_locations().next().is_some()),
                reverse: desired.track.reverse(),
            },
        );
        self.set_resident(identity, origin.shard, true);

        if !origin_was_resident {
            stager.participant(
                origin,
                ParticipantEffect::TrackPublished {
                    publication_id: identity.publication_id,
                },
            );
        }
    }

    #[allow(
        clippy::expect_used,
        reason = "candidate placements are reserved before staging"
    )]
    fn stage_active_views(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        stager: &mut TrackLifecycleStager,
    ) {
        if let Some(origin) = desired.origin {
            self.stage_origin_view(identity, desired, origin, stager);
        }
        let active = desired.active_remote_shards();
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
        if desired.origin.is_some() {
            let one_encoding = sources.len() == 1;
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
                let Some(grant) = self.fabric_subscribers.get(identity.publication_id, target)
                else {
                    continue;
                };
                for source in &sources {
                    let Some(capability) = &source.direct else {
                        continue;
                    };
                    let selected_encoding = (target.receiver.is_some()
                        && matches!(
                            source.emission.profile(),
                            pulsebeam_core::fabric::Profile::H264
                                | pulsebeam_core::fabric::Profile::Vp9
                                | pulsebeam_core::fabric::Profile::Av1
                        )
                        && matches!(&desired.track, Track::Video(video) if video.guarantees_video_dd)
                        && source.emission.selects_dd_encoding())
                    .then_some(source.encoding);
                    if one_encoding || selected_encoding.is_some() {
                        stager.update(
                            shard,
                            ShardUpdateOp::InstallDirectRtp {
                                shard,
                                grant: grant.clone(),
                                source: capability.clone(),
                                emission: source.emission,
                                selected_encoding,
                            },
                        );
                    }
                }
            }
        }
        let rtp = sources
            .iter()
            .filter(|source| source.emission.profile() != pulsebeam_core::fabric::Profile::Data)
            .map(|source| (source.incarnation, Some(source.encoding), source.emission));
        for shard in desired.candidate_remote_shards() {
            let destination = self
                .placements
                .get(&(identity, shard))
                .copied()
                .expect("candidate remote shard must have a reserved placement");
            debug_assert_eq!(destination.route_installed, active.contains(&shard));

            self.stage_runtime_and_plan(
                stager,
                RuntimePlan {
                    shard,
                    origin: desired.track.meta().connection_id,
                    publication_id: destination.placement.publication_id,
                    remote: Vec::new(),
                    wan_transit: desired.transit == Some(shard),
                    direct_demand: false,
                    reverse: desired.track.reverse(),
                },
            );
            self.set_resident(identity, shard, true);
            let Some(origin) = desired.origin.filter(|_| active.contains(&shard)) else {
                continue;
            };
            for (incarnation, encoding, emission) in data.into_iter().chain(rtp.clone()) {
                let binding = crate::route::fabric::ShardBinding {
                    destination: destination.placement.route,
                    publication: destination.placement.publication_id,
                    origin: origin.shard,
                    incarnation,
                };
                stager.update(
                    shard,
                    ShardUpdateOp::InstallShardFabricSource {
                        binding,
                        encoding,
                        emission,
                    },
                );
                stager.update(
                    origin.shard,
                    ShardUpdateOp::BindShardFabricDestination { binding },
                );
            }
        }
    }

    fn stage_runtime_and_plan(&self, stager: &mut TrackLifecycleStager, runtime: RuntimePlan) {
        stager.update(
            runtime.shard,
            ShardUpdateOp::InsertTrackRuntime {
                publication_id: runtime.publication_id,
                runtime: TrackRuntime {
                    descriptor: Some(TrackDescriptor {
                        origin: runtime.origin,
                    }),
                    ..Default::default()
                },
            },
        );

        // Keep the generation/update-stream marker between preparing the runtime
        // and publishing the forwarding plan for that shard.
        stager.update(runtime.shard, ShardUpdateOp::Placeholder);
        let mut plan = TrackPlan::new(runtime.remote, runtime.reverse);
        plan.wan_transit = runtime.wan_transit;
        plan.direct_demand = runtime.direct_demand;
        stager.plan(runtime.shard, runtime.publication_id, Some(plan));
    }

    fn stage_shard_withdrawal(
        &self,
        shard: ShardId,
        destination: TrackDestination,
        stager: &mut TrackLifecycleStager,
    ) {
        debug_assert!(destination.resident);

        // Stop publishing the view before retiring anything it references.
        stager.plan(shard, destination.placement.publication_id, None);
        if destination.route_installed {
            stager.update(
                shard,
                ShardUpdateOp::RetireRoute {
                    address: destination.placement.route,
                },
            );
        }
        stager.update(
            shard,
            ShardUpdateOp::RemoveTrackRuntime {
                publication_id: destination.placement.publication_id,
            },
        );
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
        if direct || !self.placements.contains_key(&(identity, location.shard)) {
            if location.native_rtc
                && let ParticipantEffect::TrackCandidateRemoved {
                    publication_id,
                    reason,
                } = effect
            {
                stager.participant(
                    location,
                    ParticipantEffect::NativeSourceRemoved {
                        publication_id,
                        reason,
                    },
                );
                return;
            }
            debug_assert!(
                direct
                    || !matches!(
                        effect,
                        ParticipantEffect::TrackCandidateAdded { .. }
                            | ParticipantEffect::TrackSubscribed { .. }
                    ),
                "a live lifecycle participant must have a track placement: identity={identity:?} location={location:?} effect={effect:?}"
            );
            return;
        }

        stager.participant(location, effect);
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
            && let Some(destination) = self.placements.get(&(identity, origin.shard))
            && destination.resident
        {
            stager.participant(
                origin,
                ParticipantEffect::TrackUnpublished {
                    publication_id: identity.publication_id,
                },
            );
        }

        let mut placements = self
            .placements
            .iter()
            .filter_map(|((held, shard), destination)| {
                (*held == identity).then_some((*shard, *destination))
            })
            .collect::<Vec<_>>();
        placements.sort_by_key(|(shard, _)| shard.index());

        for (shard, destination) in placements {
            if destination.resident {
                self.stage_shard_withdrawal(shard, destination, stager);
            } else {
                debug_assert!(
                    !destination.route_installed,
                    "reserved non-resident destination must not have an installed route"
                );
            }
        }
    }

    fn release_unused_destinations(
        &mut self,
        identity: TrackAncestry,
        desired: &DesiredTrackState,
        now: Instant,
    ) {
        let candidate_shards = desired.candidate_remote_shards();
        let unused = self
            .remote_destinations(identity, desired.origin.map(|origin| origin.shard))
            .into_iter()
            .filter(|(shard, _)| !candidate_shards.contains(shard))
            .collect::<Vec<_>>();

        for (shard, destination) in unused {
            debug_assert!(!destination.resident);
            debug_assert!(!destination.route_installed);
            let removed = self.placements.remove(&(identity, shard));
            debug_assert!(removed.is_some());
            self.allocator.release(destination.placement, now);
        }
    }

    fn release_placements(&mut self, identity: TrackAncestry, now: Instant) {
        debug_assert!(
            !self.topology.contains(identity),
            "placement release follows committed publication removal"
        );
        let placements = self
            .placements
            .extract_if(|(held, _), _| *held == identity)
            .map(|(_, destination)| destination.placement)
            .collect::<Vec<_>>();

        for placement in placements {
            self.allocator.release(placement, now);
        }

        self.candidates.remove(&identity);
        self.bindings.remove(&identity);
    }

    fn remote_destinations(
        &self,
        identity: TrackAncestry,
        origin_shard: Option<ShardId>,
    ) -> Vec<(ShardId, TrackDestination)> {
        let mut destinations = self
            .placements
            .iter()
            .filter_map(|((held, shard), destination)| {
                (*held == identity && Some(*shard) != origin_shard)
                    .then_some((*shard, *destination))
            })
            .collect::<Vec<_>>();
        destinations.sort_by_key(|(shard, _)| shard.index());
        destinations
    }

    #[allow(
        clippy::expect_used,
        reason = "route state is changed only for a placement reserved by this lifecycle"
    )]
    fn set_route_installed(&mut self, identity: TrackAncestry, shard: ShardId, installed: bool) {
        let destination = self
            .placements
            .get_mut(&(identity, shard))
            .expect("track destination disappeared during reconciliation");
        destination.route_installed = installed;
    }

    #[allow(
        clippy::expect_used,
        reason = "residency is changed only for a placement reserved by this lifecycle"
    )]
    fn set_resident(&mut self, identity: TrackAncestry, shard: ShardId, resident: bool) {
        let destination = self
            .placements
            .get_mut(&(identity, shard))
            .expect("track destination disappeared during reconciliation");
        destination.resident = resident;
    }

    #[allow(
        clippy::expect_used,
        reason = "destination state is changed only for a placement reserved by this lifecycle"
    )]
    fn set_destination_state(
        &mut self,
        identity: TrackAncestry,
        shard: ShardId,
        resident: bool,
        route_installed: bool,
    ) {
        let destination = self
            .placements
            .get_mut(&(identity, shard))
            .expect("track destination disappeared during reconciliation");
        destination.resident = resident;
        destination.route_installed = route_installed;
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
        InsertRuntime,
        RemoveRuntime,
        Placeholder,
        PlanSet,
        PlanClear,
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
                Track::data(meta, Topic::for_test(topic), lane, None)
            }
            TrackKind::Audio => Track::audio(meta, None),
            TrackKind::Video => Track::video(meta, Vec::new(), None),
        }
    }

    fn setup(shards: usize, participants: &[(u8, u8, usize)]) -> (TrackLifecycle, RoomRegistry) {
        let mut registry = RoomRegistry::new();
        for (seed, room_seed, shard) in participants {
            register(&mut registry, *seed, room(*room_seed), *shard);
        }
        (TrackLifecycle::new(shards), registry)
    }

    fn effect_kind(effect: &ParticipantEffect) -> EffectKind {
        match effect {
            ParticipantEffect::TrackCandidateAdded { .. } => EffectKind::CandidateAdded,
            ParticipantEffect::TrackCandidateRemoved { .. }
            | ParticipantEffect::NativeSourceRemoved { .. } => EffectKind::CandidateRemoved,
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
                TrackLifecycleOperation::Plans { plans, .. } => {
                    for update in plans {
                        kinds.push(if update.plan.is_some() {
                            OpKind::PlanSet
                        } else {
                            OpKind::PlanClear
                        });
                    }
                }
                TrackLifecycleOperation::Interests { .. } => {}
                TrackLifecycleOperation::Update { op, .. } => match op {
                    ShardUpdateOp::InstallRoute { action, .. } => match action {
                        TrackRouteAction::Forward { .. } => kinds.push(OpKind::InstallForward),
                        TrackRouteAction::Reverse { .. } => kinds.push(OpKind::InstallReverse),
                    },
                    ShardUpdateOp::RetireRoute { .. } => kinds.push(OpKind::RetireRoute),
                    ShardUpdateOp::InsertTrackRuntime { .. } => kinds.push(OpKind::InsertRuntime),
                    ShardUpdateOp::RemoveTrackRuntime { .. } => kinds.push(OpKind::RemoveRuntime),
                    ShardUpdateOp::Placeholder => kinds.push(OpKind::Placeholder),
                    _ => {}
                },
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
                TrackLifecycleOperation::Plans { shard: held, plans } if *held == shard => {
                    for update in plans {
                        kinds.push(if update.plan.is_some() {
                            OpKind::PlanSet
                        } else {
                            OpKind::PlanClear
                        });
                    }
                }
                TrackLifecycleOperation::Update {
                    shard: held, op, ..
                } if *held == shard => match op {
                    ShardUpdateOp::InstallRoute { action, .. } => match action {
                        TrackRouteAction::Forward { .. } => kinds.push(OpKind::InstallForward),
                        TrackRouteAction::Reverse { .. } => kinds.push(OpKind::InstallReverse),
                    },
                    ShardUpdateOp::RetireRoute { .. } => kinds.push(OpKind::RetireRoute),
                    ShardUpdateOp::InsertTrackRuntime { .. } => kinds.push(OpKind::InsertRuntime),
                    ShardUpdateOp::RemoveTrackRuntime { .. } => kinds.push(OpKind::RemoveRuntime),
                    ShardUpdateOp::Placeholder => kinds.push(OpKind::Placeholder),
                    _ => {}
                },
                _ => {}
            }
        }
        kinds
    }

    fn plan_updates_on(
        outcome: &TrackLifecycleOutcome,
        shard: usize,
    ) -> Vec<(PublicationKey, bool)> {
        let shard = ShardId::new(shard);
        outcome
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::Plans { shard: held, plans } if *held == shard => Some(
                    plans
                        .iter()
                        .map(|update| (update.publication_id, update.plan.is_some())),
                ),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn forward_install_on(
        outcome: &TrackLifecycleOutcome,
        shard: usize,
    ) -> Option<(NodeRouteAddress, PublicationKey)> {
        let shard = ShardId::new(shard);
        outcome
            .operations
            .iter()
            .find_map(|operation| match operation {
                TrackLifecycleOperation::Update {
                    shard: held,
                    op:
                        ShardUpdateOp::InstallRoute {
                            address,
                            action: TrackRouteAction::Forward { publication_id },
                        },
                    ..
                } if *held == shard => Some((*address, *publication_id)),
                _ => None,
            })
    }

    fn reverse_install_on(
        outcome: &TrackLifecycleOutcome,
        shard: usize,
    ) -> Option<(NodeRouteAddress, PublicationKey)> {
        let shard = ShardId::new(shard);
        outcome
            .operations
            .iter()
            .find_map(|operation| match operation {
                TrackLifecycleOperation::Update {
                    shard: held,
                    op:
                        ShardUpdateOp::InstallRoute {
                            address,
                            action: TrackRouteAction::Reverse { publication_id },
                        },
                    ..
                } if *held == shard => Some((*address, *publication_id)),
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

        for ((identity, shard), destination) in &lifecycle.placements {
            assert!(
                lifecycle.topology.contains(*identity),
                "placements must only be retained for published tracks"
            );
            if destination.route_installed {
                assert!(
                    destination.resident,
                    "installed routes must have a resident runtime"
                );
            }
            let origin =
                BoundParticipantLocation::in_room(registry, &identity.publisher, identity.room_id)
                    .expect("published track must retain a bound publisher");
            if *shard == origin.shard {
                let track = lifecycle
                    .topology
                    .track(*identity)
                    .expect("placement identity must still resolve to its track");
                assert_eq!(
                    destination.route_installed,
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
                assert_eq!(
                    destination.resident, has_candidate,
                    "remote runtime residency must exactly match candidate state"
                );
                assert_eq!(
                    destination.route_installed, has_binding,
                    "remote forward-route residency must exactly match active binding state"
                );
            }
        }

        for identity in lifecycle.topology.identities() {
            let origin =
                BoundParticipantLocation::in_room(registry, &identity.publisher, identity.room_id)
                    .expect("published track must retain a bound publisher");
            let destination = lifecycle
                .placements
                .get(&(identity, origin.shard))
                .expect("published track must retain its origin placement");
            assert!(destination.resident, "origin runtime must remain resident");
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
            .publish(track, registry, Instant::now())
            .expect("publication must be new");
        (identity, outcome)
    }

    #[test]
    fn generations_are_strictly_monotonic() {
        let mut lifecycle = TrackLifecycle::new(1);
        assert_eq!(lifecycle.next_generation(), 1);
        assert_eq!(lifecycle.next_generation(), 2);
        assert_eq!(lifecycle.next_generation(), 3);
    }

    #[test]
    #[should_panic(expected = "track lifecycle generation exhausted")]
    fn generation_exhaustion_is_fatal() {
        let mut lifecycle = TrackLifecycle::new(1);
        lifecycle.generation = u64::MAX;
        let _ = lifecycle.next_generation();
    }

    #[test]
    fn stager_does_not_emit_empty_plan_batches() {
        let mut stager = TrackLifecycleStager::new(7);
        stager.plans(ShardId::new(0), Vec::new());
        assert!(stager.finish().operations.is_empty());
    }

    #[test]
    fn publish_without_subscribers_installs_only_the_origin_view() {
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0)]);
        let (identity, outcome) = publish_audio(&mut lifecycle, &registry, 1, 1);

        assert_eq!(effect_kinds(&outcome), vec![EffectKind::Published]);
        assert_eq!(lifecycle.placements.len(), 1);
        assert!(lifecycle.candidates[&identity].is_empty());
        assert!(lifecycle.bindings[&identity].is_empty());

        let origin = destination(&lifecycle, identity, 0);
        assert!(origin.resident);
        assert_eq!(
            published_track_id(&outcome),
            Some(origin.placement.publication_id)
        );
        assert!(operations_on(&outcome, 0).contains(&OpKind::InsertRuntime));
        assert!(operations_on(&outcome, 0).contains(&OpKind::PlanSet));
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
        let mut lifecycle = TrackLifecycle::new(1);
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
        assert!(installed.operations.iter().any(|operation| matches!(operation, TrackLifecycleOperation::Update {
            op: ShardUpdateOp::InstallRoute { action: TrackRouteAction::Forward { publication_id }, .. },
            route_scope: Some(super::super::link::RouteScope { ingress: Some(peer), .. }), ..
        } if *publication_id == publication && *peer == upstream)));
        assert!(installed.operations.iter().any(|operation| matches!(operation, TrackLifecycleOperation::Plans { plans, .. }
            if plans.iter().any(|update| update.publication_id == publication && update.plan.as_ref().is_some_and(|plan| plan.wan_transit)))));
        assert!(!installed.operations.iter().any(|operation| matches!(
            operation,
            TrackLifecycleOperation::ParticipantEffect { .. }
        )));
        let retired = lifecycle
            .set_wan_transit(room(1), publication, upstream, None, &registry, now)
            .unwrap();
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
        assert!(remote.resident);
        assert!(!remote.route_installed);
        assert!(forward_install_on(&outcome, 1).is_none());
        assert!(operations_on(&outcome, 1).contains(&OpKind::InsertRuntime));
        assert!(plan_updates_on(&outcome, 1).contains(&(remote.placement.publication_id, true)));
        assert_eq!(lifecycle.placements.len(), 2);
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn remote_activation_installs_forward_route_before_publishing_remote_plan() {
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
        assert!(remote.resident);
        assert!(remote.route_installed);
        assert_eq!(
            forward_install_on(&outcome, 1),
            Some((remote.placement.route, remote.placement.publication_id))
        );
        assert_eq!(
            operations_on(&outcome, 1),
            vec![
                OpKind::Subscribed,
                OpKind::InstallForward,
                OpKind::InsertRuntime,
                OpKind::Placeholder,
                OpKind::PlanSet,
            ]
        );
        assert_eq!(
            plan_updates_on(&outcome, 1),
            vec![(remote.placement.publication_id, true)]
        );
        assert_internal_invariants(&lifecycle, &registry);
    }

    #[test]
    fn direct_rtc_installs_an_exact_grant_without_a_remote_view() {
        use pulsebeam_core::fabric::Profile;
        for profile in [Profile::Opus, Profile::H264, Profile::Vp8, Profile::Vp9] {
            assert_direct_rtp_match(
                profile,
                SignalingProtocol::Whip,
                SignalingProtocol::Whep,
                false,
            );
        }
        assert_direct_rtp_match(
            Profile::Opus,
            SignalingProtocol::Whip,
            SignalingProtocol::State,
            false,
        );
        for (profile, selected) in [
            (Profile::Opus, false),
            (Profile::H264, false),
            (Profile::H264, true),
            (Profile::Av1, false),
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
        let mut lifecycle = TrackLifecycle::new(2);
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
                Instant::now(),
            ).unwrap(),
        );
        let (kind, extensions) = match profile {
            Profile::Opus => (TrackKind::Audio, &[][..]),
            Profile::H264 | Profile::Av1 => {
                (TrackKind::Video, &[ExtensionKind::DependencyDescriptor][..])
            }
            Profile::Vp9 if selected => {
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
            let Track::Video(mut video) = Track::video(meta.clone(), vec![layer], None) else {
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
        let identity = TrackAncestry::from_track(&source);
        let now = Instant::now();
        lifecycle.publish(source, &registry, now).unwrap();
        assert_eq!(
            lifecycle
                .set_owned_subscription(
                    receiver,
                    super::super::topology::OwnedSubscription {
                        subscriber: participant(2),
                        source_room: room(1),
                        reference: 1,
                        track: publication,
                        enabled: true,
                    },
                    &registry,
                    now
                )
                .len(),
            1
        );
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        let (_fabric, actor, _service) = crate::fabric::Control::fixture(publication);
        let publisher = actor.publisher(profile, None, None).unwrap();
        let encoding = RtpSourceEncoding {
            primary: 1_u32.into(),
            rid: None,
            payload_type: 96_u8.into(),
        };
        let mut emission = Emission::new(profile, extensions).unwrap();
        if selected && profile == Profile::Av1 {
            emission = emission.with_required_av1_dd().unwrap();
        }
        let changes = lifecycle
            .set_local_rtp_source_ready(
                &meta,
                LocalRtpSource {
                    encoding,
                    incarnation: std::num::NonZeroU64::MIN,
                    emission,
                    direct: Some(publisher.source()),
                },
                &registry,
                now,
            )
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
                            ..
                        },
                    ..
                } => {
                    assert_eq!(*selected_encoding, selected.then_some(encoding));
                    Some(grant.clone())
                }
                TrackLifecycleOperation::Update {
                    op:
                        ShardUpdateOp::InstallShardFabricSource { .. }
                        | ShardUpdateOp::BindShardFabricDestination { .. }
                        | ShardUpdateOp::InstallRoute {
                            action: TrackRouteAction::Forward { .. },
                            ..
                        },
                    ..
                } => panic!("direct RTP must not compile a shard handoff"),
                _ => None,
            });
        let grant = installs.next().unwrap();
        assert!(installs.next().is_none());
        assert_eq!(grant.connection(), receiver);
        assert_eq!(grant.publication(), publication);
        assert_eq!(grant.target().receiver, native.then_some(1));
        assert!(grant.is_live());
        assert!(changes.operations.iter().any(|operation| matches!(operation,
            TrackLifecycleOperation::Plans { shard, plans } if *shard == ShardId::new(0)
                && plans.iter().any(|update| update.plan.as_ref().is_some_and(|plan| plan.direct_demand == native && plan.remote.is_empty()))
        )));
        lifecycle.unsubscribe_owned(room(1), Subscriber::Connection(receiver), 1, &registry, now);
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
                now,
            );
            let ended = lifecycle
                .unpublish(endpoint(1, 1), publication, &registry, now)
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
    fn rtp_shard_bindings_follow_committed_source_and_destination_plan() {
        use pulsebeam_core::fabric::Profile;
        let (mut lifecycle, registry) = setup(2, &[(1, 1, 0), (2, 1, 1)]);
        let connection = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
        let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
        meta.connection_id = connection;
        let track = Track::audio(meta, None);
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
                    TrackLifecycleOperation::Update {
                        shard,
                        op:
                            ShardUpdateOp::InstallShardFabricSource {
                                binding, emission, ..
                            },
                        ..
                    } => {
                        assert_eq!(emission.profile(), Profile::Opus);
                        Some((*shard, *binding))
                    }
                    TrackLifecycleOperation::Update {
                        shard,
                        op: ShardUpdateOp::BindShardFabricDestination { binding },
                        ..
                    } => Some((*shard, *binding)),
                    _ => None,
                })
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
        let binding = crate::route::fabric::ShardBinding {
            destination: destination(&lifecycle, identity, 1).placement.route,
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
        let held = destination(&lifecycle, identity, 1).placement;

        let outcome = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );

        let remote = destination(&lifecycle, identity, 1);
        assert_eq!(remote.placement, held);
        assert!(remote.resident);
        assert!(!remote.route_installed);
        assert!(lifecycle.candidates[&identity].contains(&endpoint(2, 1).into()));
        assert!(!lifecycle.bindings[&identity].contains(&endpoint(2, 1).into()));
        assert_eq!(
            operations_on(&outcome, 1),
            vec![
                OpKind::Unsubscribed,
                OpKind::RetireRoute,
                OpKind::InsertRuntime,
                OpKind::Placeholder,
                OpKind::PlanSet,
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
        let remote_track_id = destination(&lifecycle, identity, 1)
            .placement
            .publication_id;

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
        assert!(plan_updates_on(&outcome, 1).contains(&(remote_track_id, false)));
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
                OpKind::PlanClear,
                OpKind::RetireRoute,
                OpKind::RemoveRuntime,
            ]
        );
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
        let first = destination(&lifecycle, identity, 1).placement;
        let _ = lifecycle.subscribe(
            room(1),
            participant(3),
            TrackSelector::audio(),
            SelectionPolicy::All,
            &registry,
            Instant::now(),
        );
        let second = destination(&lifecycle, identity, 1).placement;

        assert_eq!(first, second);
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
        assert!(!operations_on(&first_remove, 1).contains(&OpKind::RetireRoute));
        assert!(destination(&lifecycle, identity, 1).resident);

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
        assert!(operations_on(&second_remove, 1).contains(&OpKind::RetireRoute));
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

        assert!(destination(&lifecycle, identity, 1).resident);
        assert!(destination(&lifecycle, identity, 2).resident);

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

        assert!(operations_on(&outcome, 1).contains(&OpKind::RetireRoute));
        assert!(!operations_on(&outcome, 2).contains(&OpKind::RetireRoute));
        assert!(
            !lifecycle
                .placements
                .contains_key(&(identity, ShardId::new(1)))
        );
        assert!(destination(&lifecycle, identity, 2).resident);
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
                Instant::now(),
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
            .unsubscribe(room(1), participant(2), exact, &registry, Instant::now())
            .pop()
            .unwrap();
        assert!(effect_kinds(&remove_exact).is_empty());
        assert!(fabric_interest_changes(&remove_exact).is_empty());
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
        let mut lifecycle = TrackLifecycle::new(1);
        lifecycle
            .reconcile_routed_ingress(
                track.clone(),
                peer,
                HashSet::from([one]),
                Some(ShardId::new(0)),
                &registry,
                now,
            )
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
        let mut lifecycle = TrackLifecycle::new(1);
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
        let mut lifecycle = TrackLifecycle::new(2);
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
            let publication = track(kind, 1, 1, label);
            let identity = TrackAncestry::from_track(&publication);
            let requires_reverse = publication.requires_reverse_route();
            let publish = lifecycle
                .publish(publication, &registry, Instant::now())
                .unwrap();
            let origin = destination(&lifecycle, identity, 0);

            assert_eq!(
                reverse_install_on(&publish, 0).is_some(),
                requires_reverse,
                "reverse-route installation must match track semantics for {kind:?}"
            );
            assert_eq!(origin.route_installed, requires_reverse);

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
        let plan_clear = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::PlanClear)
            .unwrap();
        let runtime_remove = origin_ops
            .iter()
            .position(|kind| *kind == OpKind::RemoveRuntime)
            .unwrap();

        assert!(unsubscribed < candidate_removed);
        assert!(candidate_removed < unpublished);
        assert!(unpublished < plan_clear);
        assert!(plan_clear < runtime_remove);
        if origin.route_installed {
            let retire = origin_ops
                .iter()
                .position(|kind| *kind == OpKind::RetireRoute)
                .unwrap();
            assert!(plan_clear < retire && retire < runtime_remove);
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
                OpKind::PlanClear,
                OpKind::RetireRoute,
                OpKind::RemoveRuntime,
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
        let video = track(TrackKind::Video, 1, 1, "video");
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
        let video = track(TrackKind::Video, 1, 1, "video");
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
        assert!(forward_install_on(&first_activate, 1).is_some());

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
        assert!(operations_on(&first_deactivate, 1).contains(&OpKind::RetireRoute));

        let second_deactivate = lifecycle.deactivate(
            room(1),
            participant(1),
            identity.publication_id,
            endpoint(2, 1),
            &registry,
            Instant::now(),
        );
        assert!(effect_kinds(&second_deactivate).is_empty());
        assert!(!operations_on(&second_deactivate, 1).contains(&OpKind::RetireRoute));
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

        let placements = [
            destination(&lifecycle, identity, 1).placement,
            destination(&lifecycle, identity, 2).placement,
        ];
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
            assert_eq!(
                destination(&lifecycle, identity, 1).placement,
                placements[0]
            );
            assert_eq!(
                destination(&lifecycle, identity, 2).placement,
                placements[1]
            );

            for shard in [1_usize, 2] {
                let shard_active = (2_u8..=5).any(|candidate| {
                    let candidate_shard = if candidate <= 3 { 1 } else { 2 };
                    candidate_shard == shard && active.contains(&participant(candidate))
                });
                let destination = destination(&lifecycle, identity, shard);
                assert!(destination.resident);
                assert_eq!(destination.route_installed, shard_active);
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
        let placement = destination(&lifecycle, identity, 1).placement;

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
            assert_eq!(destination(&lifecycle, identity, 1).placement, placement);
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
            assert_eq!(destination(&lifecycle, identity, 1).placement, placement);
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn active_view_updates_never_reference_an_uninstalled_remote_route() {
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
            assert!(remote.route_installed);
            assert_eq!(
                forward_install_on(&outcome, shard),
                Some((remote.placement.route, remote.placement.publication_id))
            );
            assert_internal_invariants(&lifecycle, &registry);
        }
    }

    #[test]
    fn teardown_plan_is_cleared_before_route_and_runtime_are_retired() {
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
            .position(|kind| *kind == OpKind::PlanClear)
            .unwrap();
        let retire = ops
            .iter()
            .position(|kind| *kind == OpKind::RetireRoute)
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
        let remote = destination(&lifecycle, identity, 1);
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

        assert_eq!(effect_track_id, Some(remote.placement.publication_id));
        assert_eq!(
            remote.placement.publication_id,
            destination(&lifecycle, identity, 0)
                .placement
                .publication_id
        );
    }

    #[test]
    fn operation_stream_for_remote_activation_has_one_forward_install_and_two_views() {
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
        let kinds = op_kinds(&outcome);

        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == OpKind::InstallForward)
                .count(),
            1
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == OpKind::InsertRuntime)
                .count(),
            2,
            "origin and destination views are rebuilt in the generation"
        );
        assert_eq!(
            kinds
                .iter()
                .filter(|kind| **kind == OpKind::PlanSet)
                .count(),
            2
        );
    }
}
