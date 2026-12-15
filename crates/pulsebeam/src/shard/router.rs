use crate::fabric::FabricRefresh;
use crate::id::ShardId;
use crate::keys::ParticipantHandle;
use crate::route::fabric::local::{Emission, MAX_BRANCHES, Rejection};
use crate::route::fabric::{LiveNetworkChild, subscriber::Subscriber};
use crate::route::{NodeRouteAddress, RouteRuntime};
use indexmap::IndexMap;
use pulsebeam_runtime::time::Instant;
use slotmap::SlotMap;
use std::{collections::HashMap, num::NonZeroU64};

use super::worker::ShardFrame;

pub(crate) use crate::keys::TrackHandle;

pub(crate) trait IngressTransport {
    fn send_frame(&self, dst: ShardId, frame: ShardFrame);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct FabricSourceHandle(NonZeroU64);

impl FabricSourceHandle {
    #[allow(
        clippy::disallowed_types,
        reason = "allocates source identities on installation only, never per packet"
    )]
    pub(crate) fn allocate() -> Option<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()?;
        NonZeroU64::new(id).map(Self)
    }
}

// Peer receive reservations are independent of local publications.
const MAX_RESERVED_FABRIC_SOURCES: usize = 4;

fn fabric_reservations_full(sources: &IndexMap<FabricSourceHandle, FabricSource>) -> bool {
    sources
        .values()
        .filter(|source| matches!(source.ingress, FabricIngress::Network { .. }))
        .take(MAX_RESERVED_FABRIC_SOURCES)
        .count()
        == MAX_RESERVED_FABRIC_SOURCES
}

struct FabricSource {
    track: TrackHandle,
    encoding: Option<crate::route::fabric::RtpSourceEncoding>,
    ingress: FabricIngress,
    emission: Emission,
    direct_publisher: Option<crate::fabric::Publisher>,
    media: Option<Box<EndpointMedia>>,
}

struct EndpointMedia {
    waiters: crate::fabric::RepairWaiters<{ crate::route::fabric::local::MAX_BRANCHES }>,
    identity: pulsebeam_core::fabric::media_source::MediaIdentity<crate::fabric::SharedPacket>,
    clock: Option<crate::rtp::publisher_clock::PublisherClock>,
    latest: Option<(u64, Instant)>,
    timing: Option<(Instant, pulsebeam_clock::domain::Projection)>,
}

struct NetworkChild {
    spec: LiveNetworkChild,
    binding: crate::link::wan_host::LiveBinding,
}

impl Drop for NetworkChild {
    fn drop(&mut self) {
        self.binding.cutoff.fence();
    }
}

enum FabricIngress {
    Publisher {
        participant: ParticipantHandle,
        refresh: Option<FabricRefresh>,
    },
    Network {
        incarnation: NonZeroU64,
        children: Vec<NetworkChild>,
        wan_transit: bool,
    },
}

impl FabricIngress {
    fn fence_unused_import(&self, empty: bool) {
        if empty
            && let Self::Network {
                children,
                wan_transit: false,
                ..
            } = self
        {
            for child in children {
                child.binding.cutoff.fence();
            }
        }
    }

    fn publisher(&self) -> Option<ParticipantHandle> {
        match self {
            Self::Publisher { participant, .. } => Some(*participant),
            Self::Network { .. } => None,
        }
    }
}

const MAX_TRACK_FABRIC_SOURCES: usize = crate::track::MAX_SIMULCAST_LAYERS;
type TrackFabricSources = arrayvec::ArrayVec<FabricSourceHandle, MAX_TRACK_FABRIC_SOURCES>;

#[derive(Default)]
struct TrackSources(TrackFabricSources);

impl TrackSources {
    fn sources(&self) -> &[FabricSourceHandle] {
        &self.0
    }

    fn fabric(&self) -> Option<FabricSourceHandle> {
        let [source] = self.sources() else {
            return None;
        };
        Some(*source)
    }

    fn insert_fabric(&mut self, source: FabricSourceHandle) {
        self.0.push(source);
    }

    fn remove_fabric(&mut self, source: FabricSourceHandle) {
        self.0.retain(|candidate| *candidate != source);
    }
}

struct TrackRuntime {
    id: crate::entity::PublicationKey,
    media: TrackSources,
    publication_actor: Option<crate::fabric::PublicationActor>,
    origin: Option<ParticipantHandle>,
    publisher: Option<ParticipantHandle>,
    plan: Option<InstalledTrackPlan>,
    subscriptions: Vec<LocalSubscription>,
}

impl TrackRuntime {
    fn publication_actor(
        &mut self,
        control: &crate::fabric::Control,
    ) -> Option<&crate::fabric::PublicationActor> {
        if self.publication_actor.is_none() {
            self.publication_actor = Some(control.publication_actor(self.id)?);
        }
        self.publication_actor.as_ref()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InstalledTrackPlan {
    pub remote: Vec<crate::shard_update::CompiledRoute>,
    pub wan_transit: bool,
    pub direct_demand: bool,
}

struct LocalSubscription {
    destination: ParticipantHandle,
    subscriber: Subscriber,
}

fn admits_fabric_encoding<'a>(
    sources: impl ExactSizeIterator<Item = Option<&'a FabricSource>>,
    kind: crate::entity::TrackKind,
    encoding: Option<crate::route::fabric::RtpSourceEncoding>,
    emission: Emission,
    same_owner: impl Fn(&FabricIngress) -> bool,
) -> bool {
    use crate::entity::TrackKind;
    use pulsebeam_core::fabric::{ExtensionKind, Profile};
    if sources.len() == 0 {
        return true;
    }
    let Some(encoding) = encoding else {
        return false;
    };
    let dd = ExtensionKind::DependencyDescriptor;
    kind == TrackKind::Video
        && emission.profile() == Profile::H264
        && emission.includes(dd)
        && sources.len() < MAX_TRACK_FABRIC_SOURCES
        && sources.into_iter().all(|source| {
            source.is_some_and(|source| {
                source.emission.profile() == Profile::H264
                    && source.emission.includes(dd)
                    && same_owner(&source.ingress)
                    && source.encoding.is_some_and(|existing| {
                        existing.primary != encoding.primary
                            && existing.rid.zip(encoding.rid).is_none_or(|(a, b)| a != b)
                    })
            })
        })
}

fn fabric_profile_fits(kind: crate::entity::TrackKind, emission: Emission) -> bool {
    use crate::entity::TrackKind;
    use pulsebeam_core::fabric::Profile;
    matches!(
        (kind, emission.profile()),
        (TrackKind::Audio, Profile::Opus) | (TrackKind::Data, Profile::Opaque)
    ) || (kind == TrackKind::Video && emission.profile().is_video())
}

pub(crate) struct ShardRuntime {
    pub(super) fabric: Option<crate::fabric::Control>,
    tracks: SlotMap<TrackHandle, TrackRuntime>,
    track_handles: HashMap<crate::entity::PublicationKey, TrackHandle>,
    fabric_sources: IndexMap<FabricSourceHandle, FabricSource>,
    pub(crate) routes: RouteRuntime,
}

impl ShardRuntime {
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            tracks: SlotMap::with_key(),
            track_handles: HashMap::new(),
            fabric_sources: IndexMap::new(),
            fabric: None,
            routes: RouteRuntime::new(shard_id),
        }
    }

    pub(crate) fn track_handle(
        &self,
        publication_id: crate::entity::PublicationKey,
    ) -> Option<TrackHandle> {
        self.track_handles.get(&publication_id).copied()
    }

    pub(crate) fn publication_id(
        &self,
        handle: TrackHandle,
    ) -> Option<crate::entity::PublicationKey> {
        self.tracks.get(handle).map(|runtime| runtime.id)
    }

    pub(crate) fn fabric_plan(&self, handle: TrackHandle) -> Option<&InstalledTrackPlan> {
        self.tracks.get(handle)?.plan.as_ref()
    }

    pub(crate) fn fabric_subscribers(
        &self,
        handle: TrackHandle,
    ) -> impl Iterator<Item = ParticipantHandle> + '_ {
        self.tracks
            .get(handle)
            .into_iter()
            .flat_map(|track| track.subscriptions.iter())
            .map(|entry| entry.destination)
    }

    pub(super) fn imported_source(&self, track: TrackHandle) -> Option<&crate::fabric::Source> {
        let source = self.fabric_source_for_track(track)?;
        let FabricIngress::Network { children, .. } = &self.fabric_sources.get(&source)?.ingress
        else {
            return None;
        };
        children
            .iter()
            .find(|child| child.binding.cutoff.is_live())
            .map(|child| &child.binding.source)
    }

    pub(super) fn fabric_grants(
        &self,
        track: TrackHandle,
        destination: ParticipantHandle,
    ) -> impl Iterator<Item = &Subscriber> {
        self.tracks
            .get(track)
            .into_iter()
            .flat_map(|track| &track.subscriptions)
            .filter(move |entry| entry.destination == destination && entry.subscriber.is_live())
            .map(|entry| &entry.subscriber)
    }

    pub(crate) fn source_origin(&self, handle: TrackHandle) -> Option<ParticipantHandle> {
        self.tracks.get(handle).and_then(|runtime| runtime.origin)
    }

    pub(crate) fn retire_track(&mut self, publication_id: crate::entity::PublicationKey) {
        let Some(handle) = self.track_handles.remove(&publication_id) else {
            return;
        };
        if let Some(track) = self.tracks.remove(handle) {
            for &source in track.media.sources() {
                self.retire_fabric_source(source);
            }
        }
    }

    pub(crate) fn install_fabric_source(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
        emission: Emission,
        refreshable: bool,
        encoding: Option<crate::route::fabric::RtpSourceEncoding>,
    ) -> Option<FabricSourceHandle> {
        let bound = self.tracks.get_mut(track)?;
        if bound.origin.or(bound.publisher) != Some(publisher)
            || !admits_fabric_encoding(
                bound
                    .media
                    .sources()
                    .iter()
                    .map(|source| self.fabric_sources.get(source)),
                bound.id.kind(),
                encoding,
                emission,
                |ingress| matches!(ingress, FabricIngress::Publisher { participant, .. } if *participant == publisher),
            )
            || !fabric_profile_fits(bound.id.kind(), emission)
        {
            return None;
        }
        let refresh_ssrc = if refreshable {
            Some(std::num::NonZeroU32::new(*encoding?.primary)?)
        } else {
            None
        };
        let source = FabricSourceHandle::allocate()?;
        self.fabric_sources.insert(
            source,
            FabricSource {
                track,
                encoding,
                ingress: FabricIngress::Publisher {
                    participant: publisher,
                    refresh: refresh_ssrc.map(FabricRefresh::new),
                },
                emission,
                direct_publisher: None,
                media: None,
            },
        );
        bound.media.insert_fabric(source);
        Some(source)
    }

    pub(super) fn attach_direct_publisher(
        &mut self,
        source: FabricSourceHandle,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        refresh: Option<crate::fabric::RefreshSignal>,
    ) -> Option<()> {
        let bound = self.fabric_sources.get_mut(&source)?;
        if bound.direct_publisher.is_some() {
            return None;
        }
        let track = self.tracks.get_mut(bound.track)?;
        let control = self.fabric.as_ref()?;
        let emission = bound.emission;
        bound.direct_publisher = track
            .publication_actor(control)?
            .publisher(emission, expiry, refresh);
        bound.direct_publisher.as_ref().map(|_| ())
    }

    pub(super) fn direct_data_publisher(
        &mut self,
        track: TrackHandle,
        emission: Emission,
        refresh: Option<crate::fabric::RefreshSignal>,
        packet_budget: usize,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
    ) -> Option<crate::fabric::Publisher> {
        self.tracks
            .get_mut(track)?
            .publication_actor(self.fabric.as_ref()?)?
            .create_publisher(
                emission,
                None,
                Some(pulsebeam_proto::data_endpoint::SCTP_PUBLISH_INITIAL_SEQUENCE),
                packet_budget,
                expiry,
                refresh,
            )
    }

    #[cfg(test)]
    pub(super) fn splice_publishers(
        &mut self,
        publication: crate::entity::PublicationKey,
    ) -> (crate::fabric::Publisher, crate::fabric::Publisher) {
        let track = self.track_handle(publication).unwrap();
        let source = self.fabric_source_for_track(track).unwrap();
        let previous = self
            .fabric_sources
            .get_mut(&source)
            .unwrap()
            .direct_publisher
            .take()
            .unwrap();
        let replacement = self.tracks[track]
            .publication_actor
            .as_ref()
            .unwrap()
            .publisher(previous.emission(), None, None)
            .unwrap();
        (previous, replacement)
    }

    pub(super) fn direct_source(
        &self,
        source: FabricSourceHandle,
    ) -> Option<crate::fabric::Source> {
        self.fabric_sources
            .get(&source)?
            .direct_publisher
            .as_ref()
            .map(crate::fabric::Publisher::source)
    }

    pub(super) fn fabric_incarnation(&self, source: FabricSourceHandle) -> Option<NonZeroU64> {
        let bound = self.fabric_sources.get(&source)?;
        Some(match &bound.ingress {
            FabricIngress::Publisher { .. } => bound
                .direct_publisher
                .as_ref()
                .map_or(source.0, |publisher| publisher.source().incarnation()),
            FabricIngress::Network { incarnation, .. } => *incarnation,
        })
    }

    pub(super) fn install_live_network_child(
        &mut self,
        child: LiveNetworkChild,
        binding: crate::link::wan_host::LiveBinding,
    ) -> Option<LiveNetworkChild> {
        let target = self.routes.resolve(child.destination)?;
        let track = self.tracks.get(target)?;
        let plan = track.plan.as_ref()?;
        let subscribers = &track.subscriptions;
        if !binding.cutoff.is_live()
            || !binding.source.is_live()
            || binding.source.publication() != child.input.publication
            || binding.source.emission() != child.input.emission
            || !child.input.valid_window()
            || self.publication_id(target) != Some(child.input.publication)
            || (!plan.wan_transit && !subscribers.iter().any(|entry| entry.subscriber.is_live()))
            || subscribers.len() > MAX_BRANCHES
        {
            return None;
        }
        if self.fabric_sources.values().any(|source| {
            matches!(&source.ingress, FabricIngress::Network { children, .. }
                if children.iter().any(|bound| bound.spec.input.ingress == child.input.ingress && bound.spec != child))
        }) {
            return None;
        }
        let track = self.tracks.get_mut(target)?;
        let plan = track.plan.as_ref()?;
        if track.origin.is_some()
            || track.publisher.is_some()
            || !fabric_profile_fits(track.id.kind(), child.input.emission)
        {
            return None;
        }
        if let Some(source) = track.media.fabric() {
            let source = self.fabric_sources.get_mut(&source)?;
            let FabricIngress::Network {
                incarnation,
                children,
                ..
            } = &mut source.ingress
            else {
                return None;
            };
            if *incarnation != child.input.incarnation
                || source.emission != child.input.emission
                || children
                    .iter()
                    .filter(|entry| entry.binding.cutoff.is_live())
                    .any(|entry| !entry.binding.source.same_installation(&binding.source))
            {
                return None;
            }
            if let Some(existing) = children.iter().find(|entry| entry.spec == child) {
                return (existing.binding.cutoff.id() == binding.cutoff.id()).then_some(child);
            }
            children.retain(|entry| entry.binding.cutoff.is_live());
            if children.len() >= MAX_BRANCHES {
                return None;
            }
            children.push(NetworkChild {
                spec: child,
                binding,
            });
        } else {
            if !track.media.sources().is_empty() || fabric_reservations_full(&self.fabric_sources) {
                return None;
            }
            let source = FabricSourceHandle::allocate()?;
            self.fabric_sources.insert(
                source,
                FabricSource {
                    track: target,
                    encoding: None,
                    ingress: FabricIngress::Network {
                        incarnation: child.input.incarnation,
                        children: vec![NetworkChild {
                            spec: child,
                            binding,
                        }],
                        wan_transit: plan.wan_transit,
                    },
                    emission: child.input.emission,
                    direct_publisher: None,
                    media: None,
                },
            );
            track.media.insert_fabric(source);
        }
        Some(child)
    }

    pub(super) fn retire_fabric_route(&mut self, address: NodeRouteAddress) {
        for bound in self.fabric_sources.values_mut() {
            if let FabricIngress::Network { children, .. } = &mut bound.ingress {
                children.retain(|child| child.spec.destination != address);
            }
        }
    }

    pub(super) fn local_fabric_publication(
        &self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) -> Option<crate::entity::PublicationKey> {
        let bound = self.fabric_sources.get(&source)?;
        if bound.ingress.publisher() != Some(publisher) {
            return None;
        }
        self.publication_id(bound.track)
    }

    pub(super) fn fence_local_fabric_source(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) {
        if self.local_fabric_publication(source, publisher).is_some() {
            self.retire_fabric_source(source);
        }
    }

    pub(crate) fn retire_fabric_source(&mut self, source: FabricSourceHandle) -> bool {
        let Some(retired) = self.fabric_sources.shift_remove(&source) else {
            return false;
        };
        if let Some(track) = self.tracks.get_mut(retired.track) {
            track.media.remove_fabric(source);
        }
        true
    }

    pub(crate) fn retire_fabric_participant(&mut self, participant: ParticipantHandle) {
        for (_, track) in &mut self.tracks {
            track
                .subscriptions
                .retain(|entry| entry.destination != participant);
        }
        self.fabric_sources.retain(|&key, source| {
            let owned = source.ingress.publisher() == Some(participant);
            if owned {
                if let Some(track) = self.tracks.get_mut(source.track) {
                    track.media.remove_fabric(key);
                }
                return false;
            }
            source.ingress.fence_unused_import(
                self.tracks
                    .get(source.track)
                    .is_none_or(|track| track.subscriptions.is_empty()),
            );
            true
        });
    }

    pub(crate) fn apply_fabric_plan(
        &mut self,
        track: TrackHandle,
        plan: Option<InstalledTrackPlan>,
    ) -> bool {
        let Some(bound) = self.tracks.get_mut(track) else {
            return false;
        };
        let previous = std::mem::replace(&mut bound.plan, plan);
        self.reconcile_fabric_tracks(track);
        previous.is_some()
    }

    pub(super) fn fabric_grant_matches(
        &self,
        track: TrackHandle,
        destination: ParticipantHandle,
        grant: &Subscriber,
    ) -> bool {
        self.tracks.get(track).is_some_and(|track| {
            track
                .subscriptions
                .iter()
                .any(|entry| entry.destination == destination && entry.subscriber.same_grant(grant))
        })
    }

    pub(super) fn change_fabric_interests(
        &mut self,
        track: TrackHandle,
        revoke: &[(ParticipantHandle, crate::route::fabric::subscriber::Target)],
        subscribe: &[(ParticipantHandle, Subscriber)],
    ) {
        let Some(bound) = self.tracks.get_mut(track) else {
            return;
        };
        bound
            .subscriptions
            .retain(|entry| !revoke.contains(&(entry.destination, entry.subscriber.target())));
        for &key in bound.media.sources().iter().filter(|_| !revoke.is_empty()) {
            if let Some(source) = self.fabric_sources.get_mut(&key) {
                source
                    .ingress
                    .fence_unused_import(bound.subscriptions.is_empty());
            }
        }
        for (destination, subscriber) in subscribe {
            if !subscriber.is_live()
                || bound
                    .subscriptions
                    .iter()
                    .any(|entry| entry.subscriber.target() == subscriber.target())
            {
                continue;
            }
            bound.subscriptions.push(LocalSubscription {
                destination: *destination,
                subscriber: subscriber.clone(),
            });
        }
        self.reconcile_fabric_tracks(track);
    }

    fn reconcile_fabric_tracks(&mut self, key: TrackHandle) {
        let Some(track) = self.tracks.get(key) else {
            return;
        };
        let plan = track.plan.as_ref();
        for &key in track.media.sources() {
            let Some(source) = self.fabric_sources.get_mut(&key) else {
                continue;
            };
            if let FabricIngress::Network { wan_transit, .. } = &mut source.ingress {
                *wan_transit = plan.is_some_and(|plan| plan.wan_transit);
                source
                    .ingress
                    .fence_unused_import(track.subscriptions.is_empty());
            }
        }
    }

    pub(super) fn fabric_sequence_anchor(
        &self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::shard_update::PublisherPosition> {
        let source = self.fabric_sources.get(&source)?;
        let media = source.media.as_ref()?;
        let (position, arrival) = media.latest?;
        if now.checked_duration_since(arrival)? >= crate::route::fabric::local::MAX_AGE {
            return None;
        }
        let timing = media.timing.and_then(|(at, timing)| {
            (now.checked_duration_since(at)?
                < crate::route::fabric::network_repair::MAX_REPAIR_LIFETIME)
                .then_some(timing)
        });
        Some(crate::shard_update::PublisherPosition {
            sequence: position,
            timing,
            ladder: None,
        })
    }

    pub(super) fn fabric_emission(&self, source: FabricSourceHandle) -> Option<Emission> {
        Some(self.fabric_sources.get(&source)?.emission)
    }

    pub(super) fn fabric_source_for_track(&self, track: TrackHandle) -> Option<FabricSourceHandle> {
        self.tracks.get(track)?.media.fabric()
    }

    pub(super) fn fabric_dd_source(
        &self,
        source: FabricSourceHandle,
    ) -> Option<(TrackHandle, crate::route::fabric::RtpSourceEncoding)> {
        let source = self.fabric_sources.get(&source)?;
        source
            .emission
            .selects_dd_encoding()
            .then_some((source.track, source.encoding?))
    }

    pub(super) fn bind_fabric_media_identity(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        identity: pulsebeam_core::fabric::media_source::MediaIdentity<crate::fabric::SharedPacket>,
        primary_ssrc: u32,
        reference: Option<(
            pulsebeam_runtime::time::Instant,
            crate::clock::reference::Estimate,
        )>,
        deferred: Option<pulsebeam_rtc::SenderReport>,
    ) -> bool {
        use pulsebeam_clock::time::{Binding, DomainId, Generation};
        let Some(bound) = self.fabric_sources.get_mut(&source) else {
            return false;
        };
        let FabricIngress::Publisher { participant, .. } = bound.ingress else {
            return false;
        };
        if participant != publisher
            || bound.media.is_some()
            || identity.profile() != bound.emission.profile()
        {
            return false;
        }
        let Some(rate) = bound.emission.capture_rate() else {
            return false;
        };
        let clock = reference.and_then(|(now, reference)| {
            crate::rtp::publisher_clock::PublisherClock::admit(
                Binding {
                    domain: DomainId(source.0.get()),
                    generation: Generation(0),
                },
                primary_ssrc,
                rate,
                now,
                &reference,
                deferred,
            )
            .ok()
        });
        bound.media = Some(Box::new(EndpointMedia {
            waiters: Default::default(),
            identity,
            clock,
            latest: None,
            timing: None,
        }));
        true
    }

    pub(super) fn observe_fabric_sender_report(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        report: pulsebeam_rtc::SenderReport,
    ) {
        if let Some(bound) = self.fabric_sources.get_mut(&source)
            && bound.ingress.publisher() == Some(publisher)
            && let Some(clock) = bound.media.as_mut().and_then(|media| media.clock.as_mut())
        {
            let _ = clock.report(report, now);
        }
    }

    pub(super) fn publish_media(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        now: Instant,
        input: &crate::rtp::fabric_ingress::MediaIngress<'_>,
        reference: Option<&crate::clock::reference::Estimate>,
    ) -> Result<(), Rejection> {
        use pulsebeam_core::fabric::{
            WireError,
            media_source::{Admission, Rejected},
        };
        let bound = self
            .fabric_sources
            .get_mut(&source)
            .ok_or(Rejection::Binding)?;
        let FabricIngress::Publisher { participant, .. } = &bound.ingress else {
            return Err(Rejection::Binding);
        };
        if *participant != publisher {
            return Err(Rejection::Binding);
        }
        let actor = bound.direct_publisher.as_ref().ok_or(Rejection::Binding)?;
        let media = bound.media.as_mut().ok_or(Rejection::Binding)?;
        let mut timing = None;
        let admission = input.admit(&mut media.identity, now, |arrival, timestamp| {
            let Some(clock) = &mut media.clock else {
                return timestamp;
            };
            clock.sync_host_reference(now, reference);
            let sample = clock.assign_sample(0, timestamp, arrival, now);
            timing = sample.projection;
            sample.timestamp
        });
        let packet = match admission {
            Ok(Admission::Media {
                first: true,
                packet,
                ..
            }) => packet,
            Ok(Admission::Media {
                first: false,
                packet,
                ..
            }) if input.is_repair() => {
                media.waiters.complete(now, &packet);
                return Ok(());
            }
            Ok(_) => return Ok(()),
            Err(Rejected::Conflict) => return Err(Rejection::Conflict),
            Err(Rejected::Wire(WireError::Oversize)) => {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_routing_counter("fabric_rtp_ingress_oversize");
                metrics::counter!("participant_fabric_ingress_reject", "reason" => "oversize")
                    .increment(1);
                return Err(Rejection::Binding);
            }
            Err(_) => return Err(Rejection::Stale),
        };
        if media.latest.is_none_or(|(high, _)| packet.position > high) {
            media.latest = Some((packet.position, packet.arrival));
            media.timing = timing;
        }
        actor.publish(packet);
        Ok(())
    }

    pub(super) fn publisher_refresh_deadline(
        &self,
        source: FabricSourceHandle,
        now: Instant,
    ) -> Option<Instant> {
        let FabricIngress::Publisher { refresh, .. } = &self.fabric_sources.get(&source)?.ingress
        else {
            return None;
        };
        refresh.as_ref()?.blocked_until(now)
    }

    pub(super) fn request_publisher_repair(
        &mut self,
        source: FabricSourceHandle,
        now: Instant,
        request: crate::fabric::RepairRequest,
        send: impl FnOnce(u64) -> bool,
    ) {
        let Some(media) = self
            .fabric_sources
            .get_mut(&source)
            .and_then(|bound| bound.media.as_mut())
        else {
            return;
        };
        let position = request.position;
        media.waiters.request(
            now,
            None,
            request,
            |p| media.identity.can_replay(p, now.into_std()),
            || send(position),
        );
    }

    pub(super) fn request_publisher_refresh(
        &mut self,
        source: FabricSourceHandle,
        now: Instant,
        request: impl FnOnce(ParticipantHandle, u32) -> bool,
    ) -> bool {
        let Some(FabricIngress::Publisher {
            participant,
            refresh: Some(refresh),
            ..
        }) = self
            .fabric_sources
            .get_mut(&source)
            .map(|bound| &mut bound.ingress)
        else {
            return false;
        };
        refresh.request(now, |ssrc| request(*participant, ssrc))
    }

    pub(crate) fn install_track(
        &mut self,
        publication_id: crate::entity::PublicationKey,
        _descriptor: Option<&crate::shard_update::TrackDescriptor>,
        origin: Option<ParticipantHandle>,
        publisher: Option<ParticipantHandle>,
    ) -> TrackHandle {
        if let Some(handle) = self.track_handles.get(&publication_id).copied() {
            let Some(runtime) = self.tracks.get_mut(handle) else {
                debug_assert!(false, "a track identity must resolve to its shard handle");
                return handle;
            };
            debug_assert_eq!(
                runtime.origin, origin,
                "a runtime handle cannot change its publisher binding"
            );
            let replaced = runtime.origin.or(runtime.publisher) != origin.or(publisher);
            runtime.origin = origin;
            runtime.publisher = publisher;
            if replaced {
                for source in std::mem::take(&mut runtime.media.0) {
                    self.retire_fabric_source(source);
                }
            }
            return handle;
        }
        let handle = self.tracks.insert(TrackRuntime {
            id: publication_id,
            media: TrackSources::default(),
            publication_actor: None,
            origin,
            publisher,
            plan: None,
            subscriptions: Vec::new(),
        });
        self.track_handles.insert(publication_id, handle);
        handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ShardId;
    use slotmap::SlotMap;
    fn publication_id(
        kind: crate::entity::TrackKind,
        label: &str,
    ) -> crate::entity::PublicationKey {
        crate::entity::ConnectionId::new().fixture_publication(kind, label)
    }

    #[test]
    fn reinserting_a_live_track_runtime_preserves_its_forwarding_state() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = ShardRuntime::new(ShardId::new(0));
        let mut participant_keys = SlotMap::<ParticipantHandle, ()>::with_key();
        let origin_key = participant_keys.insert(());
        let descriptor = crate::shard_update::TrackDescriptor {
            origin: crate::entity::ConnectionId::new(),
        };
        let publication_id = publication_id(crate::entity::TrackKind::Video, "video");
        let key = runtime.install_track(publication_id, Some(&descriptor), Some(origin_key), None);
        let origin_before = runtime.tracks.get(key).unwrap().origin;
        assert_eq!(
            runtime.install_track(publication_id, Some(&descriptor), Some(origin_key), None),
            key
        );

        assert_eq!(runtime.tracks.get(key).unwrap().origin, origin_before);
        assert!(runtime.tracks[key].media.sources().is_empty());
    }

    #[test]
    fn unlayered_video_has_one_fabric_source_with_its_negotiated_encoding() {
        use crate::{entity::TrackKind, route::fabric::RtpSourceEncoding};
        use pulsebeam_core::fabric::Profile;

        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = ShardRuntime::new(ShardId::new(0));
        let publisher = SlotMap::<ParticipantHandle, ()>::with_key().insert(());
        let encoding = RtpSourceEncoding {
            primary: 73_u32.into(),
            rid: None,
            payload_type: 125_u8.into(),
        };
        for (profile, label) in [
            (Profile::H264, "h264"),
            (Profile::Vp8, "vp8"),
            (Profile::Vp9, "vp9"),
            (Profile::Av1, "av1"),
        ] {
            let publication = publication_id(TrackKind::Video, label);
            let track = runtime.install_track(publication, None, Some(publisher), None);
            let emission = Emission::new(profile, &[]).unwrap();
            let source = runtime
                .install_fabric_source(track, publisher, emission, false, Some(encoding))
                .unwrap();
            assert_eq!(runtime.fabric_emission(source), Some(emission));
            assert_eq!(runtime.fabric_source_for_track(track), Some(source));
            assert!(
                runtime
                    .install_fabric_source(
                        track,
                        publisher,
                        emission,
                        false,
                        Some(RtpSourceEncoding {
                            primary: 74_u32.into(),
                            ..encoding
                        })
                    )
                    .is_none()
            );
        }
    }

    #[test]
    fn publisher_fabric_sources_require_distinct_dd_encodings_and_retire_individually() {
        use crate::route::fabric::RtpSourceEncoding;
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = ShardRuntime::new(ShardId::new(0));
        let publisher = SlotMap::<ParticipantHandle, ()>::with_key().insert(());
        let publication = publication_id(crate::entity::TrackKind::Video, "video");
        let track = runtime.install_track(publication, None, Some(publisher), None);
        let dd = Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
        let bare = Emission::new(Profile::H264, &[]).unwrap();
        let encoding = |ssrc: u32, rid| RtpSourceEncoding {
            primary: ssrc.into(),
            rid: Some(crate::media::Rid::new(rid).unwrap()),
            payload_type: 96_u8.into(),
        };
        let install = |runtime: &mut ShardRuntime, emission, encoding: RtpSourceEncoding| {
            runtime.install_fabric_source(track, publisher, emission, true, Some(encoding))
        };
        let first = install(&mut runtime, dd, encoding(1, "q")).unwrap();
        assert!(install(&mut runtime, dd, encoding(1, "h")).is_none());
        assert!(install(&mut runtime, dd, encoding(2, "q")).is_none());
        assert!(install(&mut runtime, bare, encoding(2, "h")).is_none());
        let second = install(&mut runtime, dd, encoding(2, "h")).unwrap();
        let third = install(&mut runtime, dd, encoding(3, "f")).unwrap();
        assert!(install(&mut runtime, dd, encoding(4, "x")).is_none());
        assert!(runtime.fabric_source_for_track(track).is_none());
        assert_eq!(
            runtime.fabric_dd_source(second),
            Some((track, encoding(2, "h")))
        );
        let old = runtime.fabric_incarnation(second).unwrap();
        assert!(runtime.retire_fabric_source(second));
        let replacement = install(&mut runtime, dd, encoding(2, "h")).unwrap();
        assert!(runtime.fabric_incarnation(second).is_none());
        assert!(runtime.fabric_incarnation(replacement).unwrap() > old);
        assert_eq!(
            runtime.fabric_dd_source(replacement),
            Some((track, encoding(2, "h")))
        );
        runtime.retire_track(publication);
        for source in [first, third, replacement] {
            assert!(runtime.fabric_incarnation(source).is_none());
        }
    }

    #[test]
    fn reinserting_a_fenced_track_cannot_revive_its_retired_source() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = ShardRuntime::new(ShardId::new(0));
        let mut participants = SlotMap::<ParticipantHandle, ()>::with_key();
        let publisher = participants.insert(());
        let descriptor = crate::shard_update::TrackDescriptor {
            origin: crate::entity::ConnectionId::new(),
        };
        let publication_id = publication_id(crate::entity::TrackKind::Video, "video");
        let key = runtime.install_track(publication_id, Some(&descriptor), Some(publisher), None);
        let emission = Emission::new(pulsebeam_core::fabric::Profile::H264, &[]).unwrap();
        let bind = |runtime: &mut ShardRuntime| {
            runtime
                .install_fabric_source(key, publisher, emission, false, None)
                .unwrap()
        };
        let source = bind(&mut runtime);
        let authorize =
            |runtime: &ShardRuntime, source| runtime.local_fabric_publication(source, publisher);
        assert_eq!(authorize(&runtime, source), Some(publication_id));
        assert!(runtime.retire_fabric_source(source));
        assert_eq!(
            runtime.install_track(publication_id, Some(&descriptor), Some(publisher), None),
            key
        );
        assert!(runtime.tracks[key].media.sources().is_empty());

        let successor = bind(&mut runtime);
        assert_ne!(successor, source);
        assert_eq!(authorize(&runtime, source), None);
        assert_eq!(authorize(&runtime, successor), Some(publication_id));

        // Another owner can allocate the same internal track and participant slots.
        let mut other = ShardRuntime::new(ShardId::new(1));
        assert_eq!(
            other.install_track(publication_id, Some(&descriptor), Some(publisher), None),
            key
        );
        let other_source = bind(&mut other);
        assert_eq!(authorize(&other, source), None);
        assert_eq!(authorize(&other, successor), None);
        assert_eq!(authorize(&other, other_source), Some(publication_id));
    }
}
