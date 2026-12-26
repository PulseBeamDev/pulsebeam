use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    ops::Bound::{self, Included, Unbounded},
};

use pulsebeam_runtime::sync::oneshot;
use vstd::prelude::*;

use crate::{
    control::{
        controller::SignalingProtocol,
        permissions::{ResourcePermissions, SubscriptionSelector},
        registry::{ParticipantMeta, RoomRegistry},
        topology::{NamedTrack, TrackAncestry, TrackTopology},
    },
    entity::{
        ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey, SourceName,
    },
    fabric::Emission,
    fabric::{
        RtpSourceEncoding,
        subscriber::{Subscriber as Grant, Target},
    },
    participant::ParticipantEffect,
    track::Track,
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

pub(super) enum TrackLifecycleOperation {
    Install {
        grant: Grant,
        source: crate::fabric::Source,
        selected_encoding: Option<RtpSourceEncoding>,
    },
    MatchImport(Grant),
    Revoke(Grant, Option<oneshot::Sender<()>>),
    ParticipantEffect {
        connection: ConnectionId,
        effect: ParticipantEffect,
        lifetime: crate::keys::PublicationLifetime,
    },
}

impl TrackLifecycleOperation {
    pub(super) fn connection(&self) -> ConnectionId {
        match self {
            Self::Install { grant, .. } | Self::MatchImport(grant) | Self::Revoke(grant, _) => {
                grant.connection()
            }
            Self::ParticipantEffect { connection, .. } => *connection,
        }
    }
}

// A grant leaves Interests before its last TCP frame necessarily settles.
// Only the owning publication can collect these withdrawals at unpublish.
#[derive(Default)]
pub(super) struct WriterReceipts {
    pub(super) pending: Vec<oneshot::Receiver<()>>,
    pub(super) failed: bool,
}

impl WriterReceipts {
    fn reserve(&mut self, additional: usize) -> bool {
        use oneshot::error::TryRecvError;
        self.pending.retain_mut(|receipt| match receipt.try_recv() {
            Ok(()) => false,
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Closed) => {
                self.failed = true;
                false
            }
        });
        self.failed |= self.pending.len().saturating_add(additional)
            > super::controller::MAX_CUTOFF_WRITERS
            || self.pending.try_reserve_exact(additional).is_err();
        !self.failed
    }
}

#[derive(Default)]
pub(crate) struct TrackLifecycleOutcome {
    pub(super) writers: WriterReceipts,
    pub(super) withdraw_import: Option<super::link::wan::ImportScope>,
    pub(super) operations: Vec<TrackLifecycleOperation>,
}

impl TrackLifecycleOutcome {
    fn revoke(&mut self, grants: Vec<Grant>, receipts: Option<&mut WriterReceipts>) {
        let mut receipts = receipts.and_then(|group| group.reserve(grants.len()).then_some(group));
        for grant in grants {
            let done = receipts.as_deref_mut().map(|group| {
                let (tx, rx) = oneshot::channel();
                group.pending.push(rx);
                tx
            });
            self.operations
                .push(TrackLifecycleOperation::Revoke(grant, done));
        }
    }

    fn participant(
        &mut self,
        topology: &TrackTopology,
        connection: ConnectionId,
        effect: ParticipantEffect,
    ) {
        self.operations
            .push(TrackLifecycleOperation::ParticipantEffect {
                connection,
                lifetime: topology.lifetime(effect.publication_id()),
                effect,
            });
    }
}

#[derive(Clone)]
pub(super) struct LocalRtpSource {
    activity: Option<(
        crate::socket::endpoint::Control,
        crate::keys::PublicationLifetime,
    )>,
    name: Option<SourceName>,
    encoding: RtpSourceEncoding,
    pub(super) capability: crate::fabric::Source,
}

impl crate::cluster::fabric::routing::PublishingEdge for LocalRtpSource {
    fn publisher_activity(&self, active: bool) {
        if let Some((control, lifetime)) = &self.activity {
            control.offer(crate::socket::participants::EndpointChange::Effect(
                ParticipantEffect::LocalDemand {
                    publication_id: self.capability.publication(),
                    active,
                },
                *lifetime,
            ));
        }
    }
    fn publisher_picture(
        &self,
        command: crate::cluster::fabric::routing::PublisherPicture,
    ) -> bool {
        self.capability.publisher_picture(command)
    }
}

impl crate::cluster::fabric::provision::OriginAuthority for LocalRtpSource {
    fn endpoint(&self) -> Option<&dyn crate::cluster::fabric::provision::Endpoint> {
        Some(&self.capability)
    }

    fn declaration(&self) -> Option<crate::cluster::fabric::routing::Input<'static>> {
        self.name?
            .publish(self.capability.publication(), self.capability.profile())
    }

    fn can_publish(
        &self,
        id: crate::entity::PublicationId,
        profile: pulsebeam_core::fabric::Profile,
    ) -> bool {
        self.capability.can_publish(id, profile)
    }

    fn accepts_image(&self, image: &pulsebeam_core::fabric::OwnedPacket) -> bool {
        self.capability.accepts(image)
    }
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

#[derive(Default)]
struct LocalPublication {
    sources: arrayvec::ArrayVec<LocalRtpSource, { crate::track::MAX_SIMULCAST_LAYERS }>,
    // Only the controller owns this lease, never an exported source clone.
    registration: Option<crate::cluster::fabric::provision::Registration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ingress {
    Peer(pulsebeam_link::NetworkId),
    Member(
        crate::cluster::fabric::provision::Id,
        crate::entity::ParticipantId,
        crate::fabric::subscriber::ImportFormat,
    ),
}

impl From<pulsebeam_link::NetworkId> for Ingress {
    fn from(peer: pulsebeam_link::NetworkId) -> Self {
        Self::Peer(peer)
    }
}

impl Ingress {
    fn peer(self) -> Option<pulsebeam_link::NetworkId> {
        match self {
            Self::Peer(peer) => Some(peer),
            Self::Member(..) => None,
        }
    }

    fn publication(self, track: &Track) -> Option<crate::cluster::fabric::edge::Publication> {
        let Self::Member(router, publisher, format) = self else {
            return None;
        };
        // A receipt may select an encoder under a logical owner. The
        // declaration still names the original publishing participant.
        let mut name = super::topology::named_track(track)?.in_project(track.meta().room.project);
        name.participant = publisher;
        let crate::cluster::fabric::routing::Input::Publish {
            id,
            namespace,
            key,
            profile,
        } = name.publish(track.id(), format.emission.profile())?
        else {
            return None;
        };
        Some(crate::cluster::fabric::edge::Publication {
            id,
            namespace,
            key,
            profile,
            origin: router.0.get(),
        })
    }
}

pub(crate) struct TrackLifecycle {
    topology: TrackTopology,
    ingress: HashMap<TrackAncestry, Ingress>,
    transit: HashSet<TrackAncestry>,
    routed_ingress: HashMap<TrackAncestry, RoutedIngress>,
    publishers: Option<crate::cluster::fabric::provision::Registrar>,
    local_rtp_sources: HashMap<TrackAncestry, LocalPublication>,
    fabric_subscribers: crate::fabric::subscriber::Interests,
    draining: HashMap<PublicationKey, WriterReceipts>,
    generation: u64,
}

impl TrackLifecycle {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_publishers(None)
    }

    pub(super) fn with_publishers(
        publishers: Option<crate::cluster::fabric::provision::Registrar>,
    ) -> Self {
        Self {
            publishers,
            topology: TrackTopology::default(),
            ingress: HashMap::new(),
            transit: HashSet::new(),
            routed_ingress: HashMap::new(),
            local_rtp_sources: HashMap::new(),
            fabric_subscribers: Default::default(),
            draining: HashMap::new(),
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
        let meta = track.meta();
        let connection = meta.connection_id;
        registry
            .get_incarnation(meta.origin, connection)
            .filter(|owner| owner.can_publish(&track, std::time::SystemTime::now()))?;
        let identity = self.topology.publish(track)?;
        crate::log::publication_event(
            identity.room_id.project,
            connection,
            identity.publication_id,
            None,
        );
        let mut outcome = TrackLifecycleOutcome::default();
        outcome.participant(
            &self.topology,
            connection,
            ParticipantEffect::TrackPublished {
                publication_id: identity.publication_id,
            },
        );
        Some(outcome)
    }

    pub(super) fn viewers(
        &self,
        publication: PublicationKey,
    ) -> impl Iterator<Item = &crate::fabric::subscriber::Subscriber> {
        self.fabric_subscribers.viewers(publication)
    }

    #[cfg(test)]
    pub(super) fn is_current_fabric_grant(
        &self,
        grant: &crate::fabric::subscriber::Subscriber,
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
        encoding: RtpSourceEncoding,
        capability: crate::fabric::Source,
        registry: &RoomRegistry,
    ) -> Option<TrackLifecycleOutcome> {
        let owner = registry.get_incarnation(meta.origin, meta.connection_id)?;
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
        if !owner.can_publish(track, std::time::SystemTime::now())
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
        let publication = self.local_rtp_sources.entry(identity).or_default();
        let sources = &mut publication.sources;
        if (track.kind() != TrackKind::Video && !sources.is_empty())
            || sources.iter().any(|source| {
                source.encoding.primary == encoding.primary
                    || source.capability.incarnation() == incarnation
            })
        {
            return None;
        }
        let source = LocalRtpSource {
            activity: if self.publishers.is_some() && owner.is_native() {
                Some((
                    registry.control(owner.connection_id)?.clone(),
                    self.topology.lifetime(meta.id),
                ))
            } else {
                None
            },
            name: super::topology::named_track(track)
                .map(|name| name.in_project(track.meta().room.project)),
            encoding,
            capability,
        };
        if let Some(publishers) = &self.publishers {
            if publication.registration.is_some()
                || sources.is_full()
                || source.name.is_none()
                || !emission.supports_wan_rtp()
            {
                source.capability.fence();
                return None;
            }
            let Ok(registration) = publishers.register(source.clone()) else {
                source.capability.fence();
                return None;
            };
            publication.registration = Some(registration);
        }
        sources.try_push(source.clone()).ok()?;
        let mut outcome = TrackLifecycleOutcome::default();
        for grant in self.fabric_subscribers.viewers(identity.publication_id) {
            Self::stage_install(
                track,
                grant,
                &source,
                &mut outcome,
                publication
                    .registration
                    .as_ref()
                    .map(|r| (r, &self.fabric_subscribers, registry)),
            );
        }
        Some(outcome)
    }

    pub(super) fn member(&self) -> Option<&crate::cluster::fabric::provision::Registrar> {
        self.publishers.as_ref()
    }

    pub(super) fn member_interest(
        &self,
    ) -> Option<(
        crate::cluster::fabric::provision::InterestLease,
        crate::cluster::fabric::provision::PreparedInterest,
    )> {
        Some(
            self.member()?
                .prepare(self.fabric_subscribers.next_handle()?),
        )
    }

    pub(super) fn member_import(&self, track: &Track) -> bool {
        matches!(self.direct_source(track), Some(Ingress::Member(..)))
    }

    pub(super) fn declared_source(
        &self,
        room: ProjectRoomKey,
        publication: &crate::cluster::fabric::edge::Publication,
    ) -> Option<&Track> {
        let name = crate::entity::SourceName::resolve(room, publication)?;
        let key = PublicationKey::new(name.kind, publication.id);
        let track = self.source_exact(room, key)?;
        (self
            .direct_source(track)?
            .publication(track)?
            .eq(publication))
        .then_some(track)
    }

    pub(super) fn publish_ingress(
        &mut self,
        track: Track,
        peer: impl Into<Ingress>,
        registry: &RoomRegistry,
    ) -> Option<TrackLifecycleOutcome> {
        let peer = peer.into();
        if let Ingress::Member(..) = peer {
            self.member()?;
            peer.publication(&track)?;
        } else if self.member().is_some() {
            return None;
        }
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
    /// Transit alone does not make a source discoverable.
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
        if self.member().is_some() {
            return None;
        }
        let peer = Ingress::Peer(peer);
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
            && self.ingress.get(&identity) == Some(&Ingress::Peer(peer))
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
            || self.ingress.get(&identity) != Some(&Ingress::Peer(upstream))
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
                self.ingress.get(identity)?.peer()?,
            ))
        })
    }

    pub(super) fn imported_sources(
        &self,
        endpoint: EndpointKey,
    ) -> impl Iterator<Item = (&Track, Ingress)> {
        self.topology
            .sources_by_publisher(endpoint, None)
            .filter_map(|track| Some((track, self.direct_source(track)?)))
    }

    #[cfg(test)]
    pub(super) fn ingress_sources(
        &self,
        endpoint: EndpointKey,
    ) -> impl Iterator<Item = (&Track, pulsebeam_link::NetworkId)> {
        self.imported_sources(endpoint)
            .filter_map(|(track, source)| Some((track, source.peer()?)))
    }

    pub(super) fn ingress_candidates(
        &self,
        endpoint: EndpointKey,
        after: Option<PublicationKey>,
    ) -> impl Iterator<Item = (&Track, Option<pulsebeam_link::NetworkId>)> {
        self.topology
            .sources_by_publisher(endpoint, after)
            .map(move |track| (track, self.direct_ingress(track)))
    }

    pub(super) fn direct_ingress(&self, track: &Track) -> Option<pulsebeam_link::NetworkId> {
        self.direct_source(track)?.peer()
    }

    pub(super) fn delegated_publication(
        &self,
        track: &Track,
    ) -> Option<crate::cluster::fabric::edge::Publication> {
        let ingress @ Ingress::Member(_, publisher, _) = self.direct_source(track)? else {
            return None;
        };
        if publisher == track.meta().origin {
            return None;
        }
        ingress.publication(track)
    }

    pub(super) fn direct_source(&self, track: &Track) -> Option<Ingress> {
        let identity = TrackAncestry::from_track(track);
        self.ingress.get(&identity).copied().filter(|_| {
            !self
                .routed_ingress
                .get(&identity)
                .is_some_and(|routed| routed.receivers.is_some())
        })
    }

    pub(super) fn ingress_peer(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Option<pulsebeam_link::NetworkId> {
        let track = self.topology.source(room, publication)?;
        self.ingress.get(&TrackAncestry::from_track(track))?.peer()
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
            ingress: self.ingress.get(&identity)?.peer()?,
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

        let mut stager = TrackLifecycleOutcome::default();
        let withdraw_import = self.ingress_scope(identity);
        self.stage_track_removal(identity, registry, &mut stager);

        if let Some(publication) = self.local_rtp_sources.remove(&identity) {
            for source in publication.sources {
                source.capability.fence();
            }
        }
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
            ..stager
        })
    }

    pub(super) fn catalog_version(&self) -> u64 {
        self.topology.catalog_version()
    }

    pub(super) fn exact_subscribers_from(
        &self,
        track: &Track,
        start: std::ops::Bound<(ConnectionId, u64)>,
    ) -> impl Iterator<Item = (ConnectionId, u64, bool)> + '_ {
        self.topology.receivers_in(
            track.meta().room,
            track.id(),
            (start, std::ops::Bound::Unbounded),
        )
    }

    pub(super) fn has_local_subscriber(&self, room: ProjectRoomKey) -> bool {
        self.topology.has_local_subscriber(room)
    }

    pub(super) fn room_catalog_version(&self, room: ProjectRoomKey) -> u64 {
        self.topology.room_catalog_version(room)
    }

    pub(super) fn fence_denied_publications(
        &self,
        endpoint: EndpointKey,
        connection: ConnectionId,
        permissions: &ResourcePermissions,
    ) {
        // Walk only this native publisher's bounded index, not its viewers.
        for track in self.publisher_sources(endpoint.room, endpoint.participant, connection) {
            if !permissions.allows_source(
                pulsebeam_core::auth::grants::Action::Publish,
                None,
                track,
            ) && let Some(publication) = self
                .local_rtp_sources
                .get(&TrackAncestry::from_track(track))
            {
                for source in &publication.sources {
                    source.capability.fence();
                }
            }
        }
    }

    pub(super) fn publisher_sources(
        &self,
        room: ProjectRoomKey,
        publisher: ParticipantId,
        connection: ConnectionId,
    ) -> impl Iterator<Item = &Track> {
        self.topology.publisher_sources(room, publisher, connection)
    }

    pub(super) fn room_sources_after(
        &self,
        room: ProjectRoomKey,
        after: Option<PublicationKey>,
    ) -> impl Iterator<Item = &Track> {
        self.topology.room_sources_after(room, after)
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
        publisher
            .can_publish(source, std::time::SystemTime::now())
            .then_some(source)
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
        let publication = self
            .local_rtp_sources
            .get(&TrackAncestry::from_track(track))?;
        if publication.registration.is_some() {
            return None;
        }
        let [source] = publication.sources.as_slice() else {
            return None;
        };
        (source.capability.is_live() && source.capability.emission().supports_wan_rtp())
            .then_some(source)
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
        if !permissions.admits_selector(project, selector) {
            return None;
        }
        let mut sources = Vec::new();
        let next = self.topology.scan_named_sources(
            project,
            selector,
            after,
            SELECTOR_SCAN_BUDGET,
            |name| {
                let source_name = name.in_project(project);
                if permissions.allows_selector_match(project, selector, source_name)
                    && let Some(source) =
                        self.resolve_named_source(source_name, subscriber, registry)
                {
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

    pub(super) fn resolve_named_source<'a>(
        &'a self,
        source: SourceName,
        subscriber: ConnectionId,
        registry: &'a RoomRegistry,
    ) -> Option<&'a Track> {
        let endpoint = EndpointKey {
            room: source.room,
            participant: source.participant,
        };
        let track = self.named_source(
            endpoint,
            source.kind,
            source.track_id,
            registry.get_endpoint(endpoint),
            Some(subscriber),
        )?;
        self.source_for_connection(source.room, subscriber, track.id(), registry)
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
        local: Option<&ParticipantMeta>,
        subscriber: Option<ConnectionId>,
    ) -> Option<&Track> {
        let sources = self.topology.exact_named_sources(
            endpoint.room,
            endpoint.participant,
            kind,
            track_id,
        )?;
        let now = std::time::SystemTime::now();
        source_selection::select(sources.map(|track| {
            let identity = TrackAncestry::from_track(track);
            let routed = self.ingress.contains_key(&identity);
            let scope = match local {
                Some(local) => source_selection::Scope::Local {
                    current_connection: local.can_publish(track, now),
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
        if source_room.project != receiver.scope.project {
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
        publisher
            .can_publish(source, std::time::SystemTime::now())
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
    ) -> Option<TrackLifecycleOutcome> {
        let meta = registry.get_incarnation(request.subscriber, connection)?;
        if request.source_room.project != meta.scope.project {
            return None;
        }
        // An admitted preparation can outlive the publication it resolved. The
        // old lifetime may end, but must never subscribe to its replacement.
        let source = self.topology.source(request.source_room, request.track);
        if !self.topology.is_current(request.track, request.lifetime) {
            return meta.is_native().then(|| TrackLifecycleOutcome {
                operations: vec![TrackLifecycleOperation::ParticipantEffect {
                    connection,
                    lifetime: request.lifetime,
                    effect: ParticipantEffect::NativeSourceRemoved {
                        publication_id: request.track,
                        reference: request.reference,
                    },
                }],
                ..Default::default()
            });
        }
        if source?.meta().connection_id == connection {
            return None;
        }
        let identity = self.topology.set_owned(connection, &request)?;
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
        Some(self.reconcile_receiver(identity, registry, connection, Some(request.reference)))
    }

    pub(crate) fn unsubscribe_owned(
        &mut self,
        room_id: ProjectRoomKey,
        connection: ConnectionId,
        reference: u64,
        registry: &RoomRegistry,
    ) -> Option<TrackLifecycleOutcome> {
        let identity = self.topology.remove_owned(room_id, connection, reference)?;
        Some(self.reconcile_receiver(identity, registry, connection, Some(reference)))
    }

    pub(super) fn lifetime(&self, publication: PublicationKey) -> crate::keys::PublicationLifetime {
        self.topology.lifetime(publication)
    }

    pub(crate) fn remove_connection(
        &mut self,
        endpoint: Option<EndpointKey>,
        connection: ConnectionId,
        registry: &RoomRegistry,
    ) -> (Vec<crate::track::TrackMeta>, Vec<TrackLifecycleOutcome>) {
        let affected = self.topology.remove_connection(connection);
        let mut outcomes = Vec::new();
        let mut retiring = Vec::new();
        if let Some(endpoint) = endpoint {
            retiring.extend(
                self.topology
                    .publisher_sources(endpoint.room, endpoint.participant, connection)
                    .filter(|track| !self.ingress.contains_key(&TrackAncestry::from_track(track)))
                    .map(|track| track.meta().clone()),
            );
            for source in &retiring {
                if let Some(outcome) = self.unpublish(endpoint, source.id, registry) {
                    outcomes.push(outcome);
                }
            }
        }
        for identity in affected {
            if self.topology.contains(identity) {
                outcomes.push(self.reconcile_receiver(identity, registry, connection, None));
            }
        }
        (retiring, outcomes)
    }

    fn reconcile_receiver(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        connection: ConnectionId,
        reference: Option<u64>,
    ) -> TrackLifecycleOutcome {
        // WHEP references share one grant; native references are independent.
        let range = if let Some(reference) = reference
            && registry
                .get_connection(connection)
                .is_some_and(|(_, meta)| meta.is_native())
        {
            let target = Target {
                connection,
                receiver: Some(reference),
            };
            (Included(target), Included(target))
        } else {
            (
                Included(connection.into()),
                Included(Target {
                    connection,
                    receiver: Some(u64::MAX),
                }),
            )
        };
        self.reconcile_range(identity, registry, range)
    }

    pub(super) fn reconcile(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
    ) -> TrackLifecycleOutcome {
        self.reconcile_range(identity, registry, (Unbounded, Unbounded))
    }

    fn reconcile_range(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        range: (Bound<Target>, Bound<Target>),
    ) -> TrackLifecycleOutcome {
        let publication_id = identity.publication_id;
        let mut stager = TrackLifecycleOutcome::default();
        let Some(track) = self.topology.track(identity) else {
            return stager;
        };
        let imported = self.ingress.contains_key(&identity);
        let publisher = track.meta().connection_id;
        let origin = (!imported)
            .then(|| registry.get_incarnation(identity.publisher, publisher))
            .flatten();
        let mut targets = std::collections::BTreeSet::new();
        let now = std::time::SystemTime::now();
        let references = (
            range.0.map(|t| (t.connection, t.receiver.unwrap_or(0))),
            range
                .1
                .map(|t| (t.connection, t.receiver.unwrap_or(u64::MAX))),
        );
        for (connection, reference, enabled) in
            self.topology
                .receivers_in(identity.room_id, publication_id, references)
        {
            if !enabled
                || self
                    .source_for_connection(identity.room_id, connection, publication_id, registry)
                    .is_none()
            {
                continue;
            }
            let Some((_, meta)) = registry.get_connection(connection) else {
                continue;
            };
            if meta.authorization.is_expired_at(now) {
                continue;
            }
            let permissions = meta.authorization.permissions();
            let publisher = Some(identity.publisher.as_str());
            let allowed = if meta.scope.joined_room() == Some(identity.room_id) {
                permissions.allows_source(
                    pulsebeam_core::auth::grants::Action::Subscribe,
                    publisher,
                    track,
                )
            } else {
                permissions.allows_source_at_room(
                    pulsebeam_core::auth::grants::Action::Subscribe,
                    identity.room_id.room.as_str(),
                    publisher,
                    track,
                )
            };
            if !allowed {
                continue;
            }
            if meta.is_native() {
                targets.insert(Target {
                    connection,
                    receiver: Some(reference),
                });
            } else if meta.profile == SignalingProtocol::Whep && !imported {
                targets.insert(connection.into());
            }
        }
        let had_viewers = self.fabric_subscribers.has_viewers(publication_id);
        let change = self
            .fabric_subscribers
            .replace_range(publication_id, range, &targets);
        let active = self.fabric_subscribers.has_viewers(publication_id);
        let native_origin = origin.is_some_and(ParticipantMeta::is_native);
        let receipts = (!change.closed.is_empty() && native_origin)
            .then(|| self.draining.entry(publication_id).or_default());
        stager.revoke(change.closed, receipts);
        if let Some(ingress @ Ingress::Member(_, _, format)) = self.ingress.get(&identity).copied()
        {
            if let (Some(registrar), Some(publication)) =
                (self.member(), ingress.publication(track))
            {
                for grant in change.opened {
                    if let Some(endpoint) = registry.control(grant.connection())
                        && let Some(remote) = self.fabric_subscribers.route_remote(
                            registrar,
                            track,
                            &grant,
                            &publication,
                            format,
                        )
                    {
                        endpoint.offer(crate::socket::participants::EndpointChange::PrepareImport(
                            Box::new(remote),
                            endpoint.clone(),
                        ));
                    }
                }
            }
        } else if imported {
            stager.operations.extend(
                change
                    .opened
                    .into_iter()
                    .map(TrackLifecycleOperation::MatchImport),
            );
            if !active && !self.has_transit(identity) {
                stager.withdraw_import = self.ingress_scope(identity);
            }
        } else {
            if let Some(publication) = self.local_rtp_sources.get(&identity) {
                for grant in change.opened {
                    for source in &publication.sources {
                        Self::stage_install(
                            track,
                            &grant,
                            source,
                            &mut stager,
                            publication
                                .registration
                                .as_ref()
                                .map(|r| (r, &self.fabric_subscribers, registry)),
                        );
                    }
                }
            }
            // Member endpoints follow the admitted union, including remote
            // children, not the controller's pending local subscriptions.
            if self.publishers.is_none() && active != had_viewers && native_origin {
                stager.participant(
                    &self.topology,
                    publisher,
                    ParticipantEffect::LocalDemand {
                        publication_id,
                        active,
                    },
                );
            }
        }
        stager
    }

    fn stage_install(
        track: &Track,
        grant: &Grant,
        source: &LocalRtpSource,
        stager: &mut TrackLifecycleOutcome,
        routed: Option<(
            &crate::cluster::fabric::provision::Registration,
            &crate::fabric::subscriber::Interests,
            &RoomRegistry,
        )>,
    ) {
        let selected_encoding = (grant.target().receiver.is_some()
            && track.described()
            && source.capability.emission().selects_dd_encoding())
        .then_some(source.encoding);
        // Whole-stream WHEP uses the base encoding regardless of readiness order.
        if track.layers().len() > 1
            && selected_encoding.is_none()
            && !track.lowest_quality().is_some_and(|layer| {
                layer
                    .encoding
                    .matches(source.encoding.primary, source.encoding.rid)
                    && layer.rid == source.encoding.rid
            })
        {
            return;
        }
        if let Some((registration, interests, registry)) = routed {
            if let Some(endpoint) = registry.control(grant.connection())
                && let Some(attempt) = interests.route_local(registration, grant)
            {
                endpoint.offer(crate::socket::participants::EndpointChange::Install {
                    grant: grant.clone(),
                    source: source.capability.clone(),
                    input: crate::participant::DirectInput::Member(
                        selected_encoding,
                        Box::new(attempt),
                    ),
                });
            }
            return;
        }
        stager.operations.push(TrackLifecycleOperation::Install {
            grant: grant.clone(),
            source: source.capability.clone(),
            selected_encoding,
        });
    }

    fn stage_track_removal(
        &mut self,
        identity: TrackAncestry,
        registry: &RoomRegistry,
        stager: &mut TrackLifecycleOutcome,
    ) {
        let publication_id = identity.publication_id;
        let change = self
            .fabric_subscribers
            .replace(publication_id, &Default::default());
        let mut writers = self.draining.remove(&publication_id).unwrap_or_default();
        let owned = !self.ingress.contains_key(&identity)
            && self
                .topology
                .track(identity)
                .and_then(|track| {
                    registry.get_incarnation(identity.publisher, track.meta().connection_id)
                })
                .is_some_and(ParticipantMeta::is_native);
        stager.revoke(change.closed, owned.then_some(&mut writers));
        stager.writers = writers;
        for (connection, reference, _) in self.topology.receivers(identity.room_id, publication_id)
        {
            let Some((_, meta)) = registry.get_connection(connection) else {
                continue;
            };
            if meta.is_native() {
                stager.participant(
                    &self.topology,
                    connection,
                    ParticipantEffect::NativeSourceRemoved {
                        publication_id,
                        reference,
                    },
                );
            } else if meta.profile == SignalingProtocol::Whep {
                crate::log::subscription_event(
                    (meta.scope.project, connection),
                    reference,
                    identity.kind(),
                    "subscription_retired",
                    None,
                    Some("source_ended"),
                );
            }
        }
        if !self.ingress.contains_key(&identity)
            && let Some(track) = self.topology.track(identity)
            && registry
                .get_incarnation(identity.publisher, track.meta().connection_id)
                .is_some()
        {
            stager.participant(
                &self.topology,
                track.meta().connection_id,
                ParticipantEffect::TrackUnpublished { publication_id },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SocketId;
    use crate::{
        entity::{RoomId, TrackKind},
        track::TrackMeta,
    };

    #[cfg(not(feature = "sim"))]
    mod member;

    impl TrackLifecycle {
        pub(crate) fn fixture_member_subscriptions(
            registrar: crate::cluster::fabric::provision::Registrar,
            track: Track,
            encoding: RtpSourceEncoding,
            source: crate::fabric::Source,
            publisher: SignalingProtocol,
            receiver: &crate::participant::Connection,
            reports: impl IntoIterator<Item = crate::socket::events::EndpointEvent>,
        ) -> (
            Self,
            crate::socket::endpoint::Inbox,
            crate::socket::endpoint::Inbox,
        ) {
            use crate::socket::events::EndpointEvent;
            let mut registry = RoomRegistry::new();
            let meta = track.meta().clone();
            for (slot, participant, connection, profile) in [
                (1, meta.origin, meta.connection_id, publisher),
                (
                    2,
                    receiver.participant_id,
                    receiver.connection_id,
                    SignalingProtocol::State,
                ),
            ] {
                registry
                    .commit_candidate(
                        participant,
                        meta.room,
                        crate::SocketBinding::new(SocketId::new(0), slot),
                        connection,
                        profile,
                    )
                    .unwrap();
            }
            let activity = registry.capture(meta.connection_id);
            let inbox = registry.capture(receiver.connection_id);
            let mut lifecycle = Self::with_publishers(Some(registrar));
            lifecycle.publish(track, &registry).unwrap();
            lifecycle
                .set_local_rtp_source_ready(&meta, encoding, source, &registry)
                .unwrap();
            for report in reports {
                if let EndpointEvent::OwnedSubscriptionSet { request } = report {
                    let outcome = lifecycle
                        .set_owned_subscription(receiver.connection_id, request, &registry)
                        .unwrap();
                    assert!(outcome.operations.is_empty());
                }
            }
            (lifecycle, activity, inbox)
        }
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

    fn register(registry: &mut RoomRegistry, seed: u8, room_id: ProjectRoomKey, socket: usize) {
        let participant = participant(seed);
        let transport =
            crate::SocketBinding::new(SocketId::try_from(socket).unwrap(), u64::from(seed));
        registry.add_participant(participant, room_id.room, transport);
    }

    fn track(kind: TrackKind, publisher: u8, room_seed: u8, label: &str) -> Track {
        let connection = crate::entity::ConnectionId::new();
        let publisher = participant(publisher);
        let meta = TrackMeta {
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

    fn setup(participants: &[(u8, u8, usize)]) -> (TrackLifecycle, RoomRegistry) {
        let mut registry = RoomRegistry::new();
        for (seed, room_seed, socket) in participants {
            register(&mut registry, *seed, room(*room_seed), *socket);
        }
        (TrackLifecycle::new(), registry)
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
        let mut join = |id, socket, profile| {
            let connection = ConnectionId::new();
            let socket = SocketId::try_from(socket).unwrap();
            registry
                .commit_candidate(
                    participant(id),
                    room(1),
                    crate::SocketBinding::new(socket, 1),
                    connection,
                    profile,
                )
                .unwrap();
            connection
        };
        let publisher = join(1, 0, sender_profile);
        let receiver = join(2, 1, receiver_profile);
        let native = receiver_profile == SignalingProtocol::State;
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
                    expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()+60),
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
                lifetime: lifecycle.lifetime(publication),
                reference: 1,
                track: publication,
                enabled: true,
            },
            &registry,
        );
        let subscribed = subscribed.unwrap();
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
        assert_eq!(demand(&subscribed), managed.then_some(true));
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
            let high = actor.publisher(emission, None).unwrap();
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
            assert!(
                !staged
                    .operations
                    .iter()
                    .any(|op| matches!(op, TrackLifecycleOperation::Install { .. }))
            );
            high
        });
        let publisher = actor.publisher(emission, None).unwrap();
        let changes = lifecycle
            .set_local_rtp_source_ready(&meta, encoding, publisher.source(), &registry)
            .unwrap();
        let mut installs = changes
            .operations
            .iter()
            .filter_map(|operation| match operation {
                TrackLifecycleOperation::Install {
                    grant,
                    selected_encoding,
                    source,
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
        let unsubscribed = lifecycle.unsubscribe_owned(room(1), receiver, 1, &registry);
        assert_eq!(demand(&unsubscribed.unwrap()), managed.then_some(false));
        assert!(!grant.is_live());
        if native {
            lifecycle.set_owned_subscription(
                receiver,
                super::super::topology::OwnedSubscription {
                    subscriber: participant(2),
                    source_room: room(1),
                    reference: 2,
                    lifetime: lifecycle.lifetime(publication),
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
                    effect: ParticipantEffect::NativeSourceRemoved { publication_id, reference: 2 },
                    ..
                } if *connection == receiver && *publication_id == publication
            )));
        }
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn member_qualifies_client_descriptors_before_routing_video_and_data() {
        use crate::cluster::fabric::{
            edge::{Change, Grant as Subscription},
            interest::Selector,
            provision::{Event, Id, tests::gateways},
            routing::{Input, Output},
        };
        use pulsebeam_core::fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile};
        use pulsebeam_runtime::{rt::ManagedService, sync::CancellationToken, time::Instant};
        use std::num::NonZeroU64;
        let layered = Emission::opaque(pulsebeam_proto::state::DataTrack {
            clock_rate: 90_000,
            dependency_descriptor: true,
            require_descriptor: true,
            ..Default::default()
        })
        .unwrap();
        let video = Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
        for (kind, emission) in [(TrackKind::Video, video), (TrackKind::Data, layered)] {
            let directory = tempfile::tempdir().unwrap();
            let namespace = room(1).fabric_namespace();
            let (host, _) = gateways(directory.path(), namespace.clone()).await;
            let local = Id(NonZeroU64::MIN);
            let track = track(kind, 1, 1, "described");
            let (control, actor, driver) = crate::fabric::Control::fixture(track.id());
            let publisher = actor.publisher(emission, None).unwrap();
            let _port = host
                .publish(
                    local,
                    LocalRtpSource {
                        activity: None,
                        encoding: RtpSourceEncoding {
                            primary: 42u32.into(),
                            rid: None,
                            payload_type: 96_u8.into(),
                        },
                        name: super::super::topology::named_track(&track)
                            .map(|t| t.in_project(room(1).project)),
                        capability: publisher.source(),
                    },
                    |_, _| {},
                )
                .unwrap();
            let send = |n: u32, value: &[u8]| {
                let image = FabricPacket::new(
                    Header {
                        position: n.into(),
                        profile: emission.profile(),
                        marker: true,
                        timestamp: 77,
                    },
                    &[Extension {
                        kind: ExtensionKind::DependencyDescriptor,
                        value,
                    }],
                    bytes::Bytes::from_static(b"frame"),
                )
                .unwrap();
                assert!(image.original().is_err());
                publisher.publish_rtp(
                    crate::fabric::Packet::local(image, n.into(), Instant::now()).into(),
                    42,
                );
            };
            // This idle carrier establishes the source context. A viewer that
            // joins before qualification must not inherit its media.
            send(1, &[0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0]);
            let subscribe = |router: Id,
                             control: &crate::fabric::Control,
                             source: &crate::fabric::Source| {
                let connection = ConnectionId::new();
                let (sink, inbox) = control.subscriber(connection, None).unwrap();
                let subscription = Subscription::subscribe(
                    Selector::new(namespace.clone(), "**".into(), None).unwrap(),
                    connection.into(),
                    1,
                    |_| true,
                );
                host.submit(
                    router.0.get(),
                    Input::Acquire(NonZeroU64::MIN, subscription),
                    |owner, event| {
                        if let Event::Control(Output::Local(Change::Install(delivery))) = event {
                            assert_eq!(owner, router.0.get());
                            let cutoff = host
                                .router(router)
                                .unwrap()
                                .edge()
                                .cutoff(delivery)
                                .unwrap();
                            control
                                .try_install(source, &sink, Grant::for_output(kind, cutoff))
                                .unwrap();
                        }
                    },
                )
                .unwrap();
                inbox
            };
            let mut inbox = subscribe(local, &control, publisher.origin());
            send(3, &[0xc0, 0, 11]);
            publisher.padding(2, Instant::now());
            let mut service = ManagedService::without_socket(driver);
            crate::fabric::turn(&mut service);
            assert!(inbox.try_receive().is_none());
            let stop = CancellationToken::new();
            let driver = host.run(stop.clone(), |_, event| panic!("{event:?}"));
            let (result, ()) = pulsebeam_runtime::join!(driver, async {
                pulsebeam_runtime::time::sleep(std::time::Duration::from_millis(1)).await;
                crate::fabric::turn(&mut service);
                let received = inbox.try_receive().unwrap();
                assert_eq!(received.packet.position, 3);
                assert_eq!(received.packet.image.payload(), b"frame");
                assert!(received.dd.is_some());
                assert!(inbox.try_receive().is_none());

                // A new regional consumer starts from a fresh carrier and
                // resolves the next fragment using its own descriptor state.
                let mut remote = crate::fabric::Control::new();
                let mut launched = remote.capture_publication_actor();
                let import = crate::fabric::Import::new(
                    &remote,
                    track.id(),
                    emission,
                    NonZeroU64::MIN,
                    None,
                )
                .unwrap();
                let mut remote_service =
                    ManagedService::without_socket(launched.try_recv().unwrap());
                let mut across = subscribe(
                    Id(NonZeroU64::new(3).unwrap()),
                    &remote,
                    import.publisher().origin(),
                );
                send(4, &[0xc0, 0, 12, 0x80, 0, 0x3b, 0x40, 0]);
                send(5, &[0xc0, 0, 13]);
                crate::fabric::turn(&mut service);
                pulsebeam_runtime::time::sleep(std::time::Duration::from_millis(1)).await;
                crate::fabric::turn(&mut service);
                crate::fabric::turn(&mut remote_service);
                for recipient in [&mut inbox, &mut across] {
                    for n in [4, 5] {
                        let received = recipient.try_receive().unwrap();
                        assert_eq!(received.packet.position, n);
                        assert_eq!(received.packet.image.payload(), b"frame");
                        assert_eq!(received.dd.unwrap().frame, n + 8);
                    }
                    assert!(recipient.try_receive().is_none());
                }
                stop.cancel();
            });
            result.unwrap();
        }
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn member_routes_picture_commands_only_to_the_registered_endpoint() {
        use crate::cluster::fabric::routing::Need;
        use crate::cluster::fabric::{
            edge::{Change, Grant as Subscription, Target},
            interest::Selector,
            provision::{Event, Id, tests::isolated},
            routing::{Input, Output},
        };
        use crate::fabric::{Control, RefreshInbox};
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        use std::{num::NonZeroU64, task::Waker};
        let directory = tempfile::tempdir().unwrap();
        let host = isolated(directory.path(), room(1).fabric_namespace())
            .await
            .unwrap();
        let local = Id(NonZeroU64::MIN);
        let track = track(TrackKind::Video, 1, 1, "camera");
        let key = track.id();
        let id = key.publication_id();
        let (_control, actor, _driver) = Control::fixture(key);
        let endpoint = || {
            let (signal, inbox) = RefreshInbox::channel(Waker::noop().clone(), true, false, false);
            (
                actor
                    .publisher(
                        Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor])
                            .unwrap(),
                        Some(signal),
                    )
                    .unwrap(),
                inbox,
            )
        };
        let subscribe = Subscription::subscribe(
            Selector::new(
                room(1).fabric_namespace(),
                "participant-1/video/camera".into(),
                Some(id),
            )
            .unwrap(),
            Target::from(ConnectionId::new()),
            1,
            |_| true,
        );
        host.submit(1, Input::Acquire(NonZeroU64::MIN, subscribe), |_, _| {})
            .unwrap();
        let publish = |source| {
            let mut cutoff = None;
            let port = host
                .publish(
                    local,
                    LocalRtpSource {
                        activity: None,
                        encoding: RtpSourceEncoding {
                            primary: 1_u32.into(),
                            rid: None,
                            payload_type: 96_u8.into(),
                        },
                        name: super::super::topology::named_track(&track)
                            .map(|t| t.in_project(room(1).project)),
                        capability: source,
                    },
                    |_, event| {
                        if let Event::Control(Output::Local(Change::Install(delivery))) = event {
                            cutoff = host.router(local).unwrap().edge().cutoff(delivery);
                        }
                    },
                )
                .unwrap();
            (port, cutoff.unwrap())
        };
        let request = |cutoff: &_, need| {
            host.submit(1, Input::Picture(cutoff, need), |_, event| {
                panic!("unexpected callback: {event:?}")
            })
            .unwrap();
        };
        let (first, mut old) = endpoint();
        let (initial, previous) = publish(first.source());
        request(&previous, Need::Loss);
        assert!(old.take(0, || false));
        request(&previous, Need::Refresh);
        host.submit(
            1,
            Input::Unpublish(initial.registration().clone()),
            |_, _| {},
        )
        .unwrap();
        assert!(first.origin().authorized());
        drop(initial);
        let available = first.origin().available_ingress();
        first.padding(1, pulsebeam_runtime::time::Instant::now());
        assert_eq!(first.origin().available_ingress(), available);
        assert!(!old.take(0, || false));
        let (next, mut current) = endpoint();
        let (_port, replacement) = publish(next.source());
        request(&previous, Need::Loss);
        assert!(!current.take(0, || false));
        request(&replacement, Need::Refresh);
        assert!(current.take(0, || false));
        assert!(!old.take(0, || false));
        next.fence();
        request(&replacement, Need::Loss);
        assert!(!current.take(0, || false));
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn publisher_anchor_requires_a_committed_source_and_live_publication() {
        use crate::cluster::fabric::{
            edge::{Change, Grant},
            interest::Selector,
            provision::{Event, Id, tests::isolated},
            routing::{Error, Input, Output},
        };
        use pulsebeam_core::fabric::Profile;
        use std::num::NonZeroU64;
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
        let meta = lifecycle.topology.track(identity).unwrap().meta().clone();
        let (fabric, actor, service) = crate::fabric::Control::fixture(meta.id);
        let encoding = RtpSourceEncoding {
            primary: 1_u32.into(),
            rid: None,
            payload_type: 96_u8.into(),
        };
        let publisher = |profile| {
            actor
                .publisher(Emission::new(profile, &[]).unwrap(), None)
                .unwrap()
        };
        let wrong = publisher(Profile::H264);
        assert!(
            lifecycle
                .set_local_rtp_source_ready(&meta, encoding, wrong.source(), &registry)
                .is_none()
        );
        let audio = publisher(Profile::Opus);
        let mut ready = meta.clone();
        ready.track_id = Some(crate::entity::TrackId::new("not-committed").unwrap());
        lifecycle
            .set_local_rtp_source_ready(&ready, encoding, audio.source(), &registry)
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
        let dir = tempfile::tempdir().unwrap();
        let namespace = meta.room.fabric_namespace();
        let host = isolated(dir.path(), namespace.clone()).await.unwrap();
        let local = Id(NonZeroU64::MIN);
        let source = lifecycle
            .local_network_source(
                lifecycle
                    .network_source(meta.room, meta.id, &registry)
                    .unwrap(),
            )
            .unwrap()
            .clone();
        let observer = Grant::observe(
            Selector::new(namespace.clone(), "**".into(), None).unwrap(),
            |_| true,
        );
        host.submit(1, Input::Acquire(NonZeroU64::MIN, observer), |_, _| {})
            .unwrap();
        let other = tempfile::tempdir().unwrap();
        let denied = isolated(other.path(), room(2).fabric_namespace())
            .await
            .unwrap();
        assert!(matches!(
            denied.publish(local, source.clone(), |_, _| panic!("wrong namespace")),
            Err(Error::UnauthorizedNamespace)
        ));
        let mut visible = false;
        let port = host
            .publish(local, source.clone(), |_, event| {
                if let Event::Control(Output::Local(Change::Available(ticket))) = event {
                    let router = host.router(local).unwrap();
                    let publication = router.edge().resolve(ticket).unwrap();
                    assert_eq!(publication.id, meta.id.publication_id());
                    assert_eq!(publication.namespace, namespace);
                    assert_eq!(publication.key, "participant-1/audio/audio");
                    assert_eq!(publication.profile, Profile::Opus);
                    visible = true;
                }
            })
            .unwrap();
        assert!(visible);
        assert!(matches!(
            host.publish(local, source.clone(), |_, _| panic!(
                "worker already assigned"
            )),
            Err(Error::PublisherDenied)
        ));
        assert!(
            host.router(local)
                .unwrap()
                .demands()
                .upstream(meta.id.publication_id())
                .is_none()
        );
        use pulsebeam_core::fabric::{FabricPacket, Header};
        use pulsebeam_runtime::{sync::CancellationToken, time::Instant};
        let available = audio.origin().available_ingress();
        let send = |n: u32| {
            let image = FabricPacket::new(
                Header {
                    position: n.into(),
                    profile: Profile::Opus,
                    marker: true,
                    timestamp: n,
                },
                &[],
                b"voice".as_slice(),
            )
            .unwrap()
            .copy_payload();
            audio.publish_rtp(
                crate::fabric::Packet::local(image, n.into(), Instant::now()).into(),
                1,
            );
        };
        send(1);
        let subscribe = |n| {
            let connection = ConnectionId::new();
            let (sink, inbox) = fabric.subscriber(connection, None).unwrap();
            let viewer = Grant::subscribe(
                Selector::new(namespace.clone(), "**".into(), None).unwrap(),
                connection.into(),
                1,
                |_| true,
            );
            let mut installed = None;
            host.submit(
                1,
                Input::Acquire(NonZeroU64::new(n).unwrap(), viewer),
                |_, event| {
                    if let Event::Control(Output::Local(Change::Install(delivery))) = event {
                        let cutoff = host.router(local).unwrap().edge().cutoff(delivery).unwrap();
                        let grant = crate::fabric::subscriber::Subscriber::for_output(
                            TrackKind::Audio,
                            cutoff,
                        );
                        installed = fabric.try_install(audio.origin(), &sink, grant);
                    }
                },
            )
            .unwrap();
            (inbox, installed.unwrap())
        };
        let (mut early, first) = subscribe(2);
        send(1);
        send(2);
        let (mut late, second) = subscribe(3);
        send(3);
        let mut service = pulsebeam_runtime::rt::ManagedService::without_socket(service);
        crate::fabric::turn(&mut service);
        assert!(first.is_live() && second.is_live());
        assert_eq!(audio.origin().available_ingress(), available);
        let stop = CancellationToken::new();
        let mut retired = Vec::new();
        let mut cleared = false;
        let driver = host.run(stop.clone(), |_, event| match event {
            Event::Control(Output::Local(Change::Retired(ticket))) => {
                retired.push(ticket.handle.get());
            }
            Event::Control(Output::Local(Change::Uninstall(_))) => {}
            Event::Control(Output::Publisher(id, 0)) => {
                assert_eq!(id, meta.id.publication_id());
                cleared = true;
            }
            other => panic!("{other:?}"),
        });
        let (result, ()) = pulsebeam_runtime::join!(driver, async {
            let settle = || pulsebeam_runtime::time::sleep(std::time::Duration::from_millis(1));
            settle().await;
            assert_eq!(audio.origin().available_ingress(), available - 2);
            crate::fabric::turn(&mut service);
            let read = |inbox: &mut crate::fabric::Subscriber,
                        authority: &crate::fabric::Match,
                        n: u32| {
                let delivery = inbox.try_receive().unwrap();
                assert_eq!(delivery.authority.id(), authority.id());
                assert_eq!(delivery.packet.image.payload(), b"voice");
                assert_eq!(delivery.packet.image.header().timestamp, n);
                assert!(delivery.authority.is_live());
            };
            read(&mut early, &first, 2);
            read(&mut early, &first, 3);
            read(&mut late, &second, 3);
            assert!(early.try_receive().is_none() && late.try_receive().is_none());
            send(4);
            settle().await;
            assert_eq!(audio.origin().available_ingress(), available - 1);
            host.submit(1, Input::Release(NonZeroU64::new(3).unwrap()), |_, _| {})
                .unwrap();
            assert!(!second.is_live());
            crate::fabric::turn(&mut service);
            read(&mut early, &first, 4);
            assert!(late.try_receive().is_none());
            send(5);
            lifecycle
                .unpublish(endpoint(1, 1), identity.publication_id, &registry)
                .unwrap();
            settle().await;
            crate::fabric::turn(&mut service);
            assert!(!first.is_live() && !second.is_live());
            assert!(early.try_receive().is_none() && late.try_receive().is_none());
            stop.cancel();
        });
        result.unwrap();
        retired.sort_unstable();
        assert_eq!(retired, [1, 2]);
        assert!(cleared);
        assert!(!port.registration().is_live());
        assert!(anchor(&lifecycle).is_none());
        assert_eq!(audio.origin().available_ingress(), available);
        assert!(matches!(
            host.publish(local, source, |_, _| panic!("retired worker")),
            Err(Error::PublisherDenied)
        ));
        assert!(lifecycle.local_rtp_sources.is_empty());
        assert!(anchor(&lifecycle).is_none());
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
            publication.meta_mut().id =
                crate::entity::fixture_publication(connection, kind, "network");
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
    fn exact_source_lookup_fences_stale_connections_and_wrong_rooms() {
        let (mut lifecycle, mut registry) = setup(&[(1, 1, 0), (2, 1, 1), (3, 2, 1)]);
        let mut publication = track(TrackKind::Audio, 1, 1, "audio");
        let connection = registry
            .get_participant(&participant(1))
            .unwrap()
            .connection_id;
        publication.meta_mut().connection_id = connection;
        publication.meta_mut().id =
            crate::entity::fixture_publication(connection, TrackKind::Audio, "audio");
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
            lifetime: lifecycle.lifetime(identity.publication_id),
            enabled: true,
        };
        let denied_connection = registry.get_endpoint(endpoint(3, 2)).unwrap().connection_id;
        assert!(
            lifecycle
                .set_owned_subscription(denied_connection, denied, &registry)
                .is_none()
        );
        assert!(
            lifecycle
                .topology
                .remove_owned(room(2), denied_connection, 1)
                .is_none()
        );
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
        registry.remove_participant(&participant(2)).unwrap();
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
        register(&mut registry, 2, room(1), 1);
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
        register(&mut registry, 1, room(1), 0);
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
            meta.id = crate::entity::fixture_publication(conn, TrackKind::Data, label);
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
        let publication = crate::entity::fixture_publication(publisher, TrackKind::Data, "feed");
        let track = Track::data_publication(
            TrackMeta {
                room,
                id: publication,
                origin: endpoint.participant,
                connection_id: publisher,
                track_id: Some(TrackId::new("feed").unwrap()),
            },
            pulsebeam_proto::state::DataDelivery::Latest,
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
            SocketBinding,
            control::controller::SignalingProtocol,
            entity::{ConnectionId, ParticipantId},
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
                SocketBinding::new(SocketId::new(0), 7),
                connection,
                SignalingProtocol::State,
            )
            .unwrap();
        let publication = |incarnation| {
            Track::data_publication(
                TrackMeta {
                    room: room_id,
                    id: crate::entity::fixture_publication_at(
                        connection,
                        TrackKind::Data,
                        "label",
                        NonZeroU64::new(incarnation).unwrap(),
                    ),
                    origin: publisher,
                    connection_id: connection,
                    track_id: Some(crate::entity::TrackId::new("label").unwrap()),
                },
                pulsebeam_proto::state::DataDelivery::Latest,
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
                    SocketBinding::new(SocketId::new(0), u64::from(index) + 9),
                    connection,
                    SignalingProtocol::State,
                )
                .unwrap();
            let track = Track::data_publication(
                TrackMeta {
                    room: room_id,
                    id: crate::entity::fixture_publication_at(
                        connection,
                        TrackKind::Data,
                        "label",
                        NonZeroU64::new(1).unwrap(),
                    ),
                    origin: other,
                    connection_id: connection,
                    track_id: Some(crate::entity::TrackId::new("label").unwrap()),
                },
                pulsebeam_proto::state::DataDelivery::Latest,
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
        let source = SourceName::from_address(room_id.project, &address).unwrap();
        assert!(
            lifecycle
                .resolve_named_source(source, subscriber_connection, &registry)
                .is_some()
        );
        assert!(
            lifecycle
                .resolve_named_source(source, publisher_connection, &registry)
                .is_none()
        );

        lifecycle.publish(second, &registry).unwrap();
        assert!(
            lifecycle
                .resolve_named_source(source, subscriber_connection, &registry)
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
                SocketBinding::new(SocketId::new(0), 8),
                replacement,
                SignalingProtocol::State,
            )
            .unwrap();
        assert!(
            lifecycle
                .resolve_named_source(source, subscriber_connection, &registry)
                .is_none()
        );
    }

    #[test]
    fn exact_grants_follow_independent_references_across_placement_and_cleanup() {
        for socket in [0, 1] {
            let (mut lifecycle, mut registry) = setup(&[(1, 1, 0), (2, 1, socket), (3, 1, 1)]);
            let connection = |seed| {
                registry
                    .get_endpoint(endpoint(seed, 1))
                    .unwrap()
                    .connection_id
            };
            let publisher = connection(1);
            let receivers = [connection(2), connection(3)];
            let mut source = track(TrackKind::Audio, 1, 1, "audio");
            source.meta_mut().connection_id = publisher;
            let publication = source.id();
            let initial = lifecycle.publish(source, &registry).unwrap();
            assert_eq!(published_track_id(&initial), Some(publication));
            let lifetime = lifecycle.lifetime(publication);
            let request =
                |subscriber, reference, enabled| super::super::topology::OwnedSubscription {
                    source_room: room(1),
                    subscriber: participant(subscriber),
                    reference,
                    track: publication,
                    lifetime,
                    enabled,
                };
            assert!(
                lifecycle
                    .set_owned_subscription(publisher, request(1, 1, true), &registry)
                    .is_none()
            );
            assert!(
                lifecycle
                    .set_owned_subscription(receivers[0], request(3, 1, true), &registry)
                    .is_none()
            );
            let mut expected = std::collections::BTreeSet::new();
            for step in 0..1024 {
                let index = step % 2;
                let connection = receivers[index];
                let reference = 1 + ((step / 2) % 4) as u64;
                let target = Target {
                    connection,
                    receiver: Some(reference),
                };
                let previous = lifecycle.fabric_subscribers.get(publication, target);
                let enabled = step % 5 < 3;
                if enabled {
                    expected.insert(target);
                } else {
                    expected.remove(&target);
                }
                let changed = if step % 5 == 4 {
                    lifecycle.unsubscribe_owned(room(1), connection, reference, &registry)
                } else {
                    lifecycle.set_owned_subscription(
                        connection,
                        request(if index == 0 { 2 } else { 3 }, reference, enabled),
                        &registry,
                    )
                };
                for operation in changed.into_iter().flat_map(|outcome| outcome.operations) {
                    if let TrackLifecycleOperation::Revoke(_, Some(done)) = operation
                        && socket == 0
                    {
                        done.send(()).unwrap();
                    }
                }
                if let Some(group) = lifecycle.draining.get(&publication) {
                    assert!(group.pending.len() <= 1);
                }
                if let Some(grant) = previous {
                    assert_eq!(lifecycle.is_current_fabric_grant(&grant), enabled);
                }
                assert_eq!(
                    lifecycle
                        .viewers(publication)
                        .map(Grant::target)
                        .collect::<std::collections::BTreeSet<_>>(),
                    expected
                );
                assert_eq!(lifecycle.lifetime(publication), lifetime);
            }
            let grants = lifecycle.viewers(publication).cloned().collect::<Vec<_>>();
            registry.remove_participant(&participant(2)).unwrap();
            let (_, removed) =
                lifecycle.remove_connection(Some(endpoint(2, 1)), receivers[0], &registry);
            for operation in removed.into_iter().flat_map(|outcome| outcome.operations) {
                if let TrackLifecycleOperation::Revoke(_, Some(done)) = operation {
                    done.send(()).unwrap();
                }
            }
            for grant in &grants {
                assert_eq!(grant.is_live(), grant.connection() == receivers[1]);
            }
            lifecycle
                .set_owned_subscription(receivers[1], request(3, 98, false), &registry)
                .unwrap();
            let end = lifecycle
                .unpublish(endpoint(1, 1), publication, &registry)
                .unwrap();
            assert!(!lifecycle.draining.contains_key(&publication));
            assert_eq!(end.writers.failed, socket != 0);
            let mut revoked = std::collections::BTreeSet::new();
            let mut ended = std::collections::BTreeSet::new();
            for operation in end.operations {
                match operation {
                    TrackLifecycleOperation::Revoke(grant, _) => {
                        assert_eq!(grant.publication(), publication);
                        assert_eq!(grant.connection(), receivers[1]);
                        assert!(!grant.is_live());
                        assert!(revoked.insert(grant.target()));
                    }
                    TrackLifecycleOperation::ParticipantEffect {
                        connection,
                        lifetime: held,
                        effect:
                            ParticipantEffect::NativeSourceRemoved {
                                reference,
                                publication_id,
                            },
                    } => {
                        assert_eq!(
                            (connection, held, publication_id),
                            (receivers[1], lifetime, publication)
                        );
                        assert!(ended.insert(reference));
                    }
                    TrackLifecycleOperation::ParticipantEffect {
                        effect: ParticipantEffect::TrackUnpublished { .. },
                        ..
                    } => {}
                    _ => panic!("source end may only revoke or retire"),
                }
            }
            expected.retain(|target| target.connection == receivers[1]);
            assert!(!expected.is_empty());
            assert_eq!(revoked, expected);
            assert!(ended.contains(&98));
            assert!(
                revoked
                    .iter()
                    .all(|target| ended.contains(&target.receiver.unwrap()))
            );
            assert!(grants.iter().all(|grant| !grant.is_live()));
            assert!(!lifecycle.has_local_subscriber(room(1)));
            let stale = lifecycle
                .set_owned_subscription(receivers[1], request(3, 99, true), &registry)
                .unwrap();
            assert!(
                matches!(stale.operations.as_slice(), [TrackLifecycleOperation::ParticipantEffect {
                connection, lifetime:held, effect:ParticipantEffect::NativeSourceRemoved{reference:99,publication_id}
            }] if *connection == receivers[1] && *held==lifetime && *publication_id==publication)
            );
            assert!(!lifecycle.has_local_subscriber(room(1)));
            assert!(lifecycle.source_exact(room(1), publication).is_none());
        }
    }
}
