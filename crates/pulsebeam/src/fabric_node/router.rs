use crate::fabric_node::feedback::{FeedbackLease, FeedbackSender, FeedbackTarget};
use crate::keys::ParticipantHandle;
use crate::link::routes::{ReceiveRoutes, RouteDrain};
use crate::participant::reverse::ReversePacket;
use crate::route::RoutePartition;
use crate::route::{InstalledLinkRoute, LinkRouteAttempt, LinkRouteSpec, NodeRouteAddress};
use crate::{
    fabric_node::fabric_owner::worker_media::{
        OrderedReceiverPermit, ShardDataReady, WorkerMediaControl, WorkerMediaRelation,
        WorkerMediaRetirement,
    },
    link::routing::{
        CompiledLiveRelay, CompiledPublisherSend, LiveNetworkChild, relay::LiveRelays,
        repair::Interest,
    },
};
use pulsebeam_fabric::media::fanout::{
    BranchAuthority, Emission, FabricBranchHandle, MAX_BRANCHES, NetworkOffer, Offers, OwnedPacket,
    Rejection, RepairAdmission, RepairRequest, RepairTarget, SourceFanout,
};
use pulsebeam_fabric::{
    distribution::{ChildPort, Subscriber, SubscriberSpace},
    media::{
        MediaGaps, RefreshGate,
        expectation::{ExpectedUnits, HopExpectations, Path},
        reliable::{ChildCohort, PortNotice},
        worker::{
            FeedbackRegistration, OrderedFeedback, OrderedSourceRegistration, PreparedFeedback,
            PreparedMediaControl, PreparedMediaGroup, PreparedOrderedPort, ReadPort, ReadReceipt,
            ReadyPort, Replica, ResidentSource, WorkerMedia,
        },
    },
};
use pulsebeam_fabric::{
    media::worker::MediaAdmission as WorkerMediaCutoff,
    wan::{NetworkPacket, live::LiveAdmissions},
};
use pulsebeam_runtime::time::{Duration, Instant};
use slotmap::{Key, SlotMap};
use std::{
    cell::{Ref, RefMut},
    collections::{BTreeMap, HashMap},
    num::{NonZeroU32, NonZeroU64},
};

pub(crate) use crate::keys::TrackHandle;

pub(crate) use pulsebeam_fabric::distribution::SourceHandle as FabricSourceHandle;

// Preserve the provisioned ingress and DATA reservation independently of
// local/shard-only RTP, which is limited by the installed publication set.
const MAX_RESERVED_FABRIC_SOURCES: usize = 4;

fn fabric_reservations_full(sources: &SlotMap<FabricSourceHandle, FabricSource>) -> bool {
    sources
        .values()
        .filter(|source| {
            matches!(source.ingress, FabricIngress::Network { .. })
                || source.fanout.read().emission().profile()
                    == pulsebeam_core::fabric::Profile::Data
        })
        .take(MAX_RESERVED_FABRIC_SOURCES)
        .count()
        == MAX_RESERVED_FABRIC_SOURCES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct FabricLocalBranch {
    source: FabricSourceHandle,
    branch: FabricBranchHandle,
}

#[derive(Clone)]
enum FabricIngressAuthority {
    Local,
    Worker(WorkerMediaCutoff),
    Network(pulsebeam_link::BindingCutoff),
}

#[derive(Clone)]
pub(crate) struct FabricOutputAuthority {
    key: (FabricLocalBranch, Option<NonZeroU64>),
    branch: BranchAuthority,
    ingress: FabricIngressAuthority,
}

impl FabricOutputAuthority {
    pub(crate) fn key(&self) -> (FabricLocalBranch, Option<NonZeroU64>) {
        self.key
    }

    pub(crate) fn is_live(&self) -> bool {
        self.branch.is_live()
            && match &self.ingress {
                FabricIngressAuthority::Local => true,
                FabricIngressAuthority::Worker(binding) => binding.is_active(),
                FabricIngressAuthority::Network(binding) => binding.is_live(),
            }
    }
}

impl FabricLocalBranch {
    pub(super) fn source(self) -> FabricSourceHandle {
        self.source
    }

    pub(super) fn repair_target(
        self,
        destination: Subscriber,
        incarnation: NonZeroU64,
    ) -> pulsebeam_fabric::media::fanout::RepairTarget {
        pulsebeam_fabric::media::fanout::RepairTarget {
            branch: self.branch,
            destination,
            incarnation,
        }
    }

    pub(super) fn for_repair(
        source: FabricSourceHandle,
        target: pulsebeam_fabric::media::fanout::RepairTarget,
    ) -> Self {
        Self {
            source,
            branch: target.branch,
        }
    }

    pub(crate) fn with_branch(self, branch: FabricBranchHandle) -> Self {
        Self { branch, ..self }
    }

    pub(crate) fn scope(self) -> Option<pulsebeam_rtc::MediaScope> {
        use slotmap::Key;
        let source = u128::from(self.source.data().as_ffi());
        let branch = u128::from(self.branch.data().as_ffi());
        std::num::NonZeroU128::new((source << 64) | branch).map(pulsebeam_rtc::MediaScope::new)
    }

    pub(crate) fn from_scope(scope: pulsebeam_rtc::MediaScope) -> Option<Self> {
        let bits = scope.owner().get();
        let source = u64::try_from(bits >> 64).ok()?;
        let branch = u64::try_from(bits & u128::from(u64::MAX)).ok()?;
        Some(Self {
            source: slotmap::KeyData::from_ffi(source).into(),
            branch: slotmap::KeyData::from_ffi(branch).into(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FabricOwner {
    Local(ParticipantHandle),
    Shard(WorkerMediaRelation),
    Network,
}

pub(super) enum WanReady {
    Rtp {
        source: FabricSourceHandle,
        repair: Option<crate::link::routing::repair::MediaInterest>,
        refresh: bool,
    },
    Data(FabricSourceHandle),
    DataRepair {
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
    },
}

pub(super) struct AppliedMembership {
    pub(super) track: TrackHandle,
    pub(super) endpoints: Vec<(ParticipantHandle, bool)>,
    pub(super) demand: Option<(ParticipantHandle, bool)>,
    pub(super) cost: usize,
}

pub(super) enum FabricRepairSource {
    Publisher(ParticipantHandle, pulsebeam_rtc::DataChannelInstallation),
    QuicPublisher(ParticipantHandle),
    Shard(WorkerMediaRelation),
}

pub(super) enum FabricDeliveryTarget {
    Publisher(ParticipantHandle, pulsebeam_rtc::DataChannelInstallation),
    QuicPublisher(ParticipantHandle),
    ShardShadow(WorkerMediaRelation),
}

struct NativeMediaBinding {
    association: NonZeroU64,
    generation: Option<crate::native_quic::authority::ResourceGeneration>,
}

struct FabricSource {
    track: TrackHandle,
    encoding: Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
    ingress: FabricIngress,
    fanout: ResidentSource,
    reliable_installation: Option<pulsebeam_rtc::DataChannelInstallation>,
    publisher_clock: Option<Box<crate::rtp::publisher_clock::PublisherClock>>,
    rtc_publisher: Option<crate::participant::media_authority::MediaAuthority>,
    publisher_timing: Option<(
        u64,
        pulsebeam_runtime::time::Instant,
        pulsebeam_clock::domain::Projection,
    )>,
    quic_media: Option<NativeMediaBinding>,
    spatial_monitor: Option<Box<crate::track::FabricVideoMonitor>>,
}

impl Drop for FabricSource {
    fn drop(&mut self) {
        match &self.ingress {
            FabricIngress::Shard { cutoff, .. } => cutoff.fence(),
            FabricIngress::Publisher { worker_groups, .. } => {
                for (cutoff, _) in worker_groups
                    .values()
                    .flat_map(|group| group.bindings.values())
                {
                    cutoff.fence();
                }
            }
            FabricIngress::Network { .. } => {}
        }
    }
}

impl FabricSource {
    fn reliable_quic_publisher(
        &self,
    ) -> Option<
        &crate::participant::data_fabric::PublisherSource<
            crate::participant::data_fabric::QuicInstallation,
        >,
    > {
        let FabricIngress::Publisher {
            data: Some(data), ..
        } = &self.ingress
        else {
            return None;
        };
        let DataPublisher::Quic(data) = data.as_ref() else {
            return None;
        };
        (data.reliable() && data.sequence_anchor().is_some()).then_some(data)
    }

    fn freeze_publisher_expectation(
        &mut self,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        expires: pulsebeam_runtime::time::Instant,
        now: pulsebeam_runtime::time::Instant,
    ) {
        let FabricIngress::Publisher {
            publisher_sends,
            data_expectations,
            ..
        } = &mut self.ingress
        else {
            return;
        };
        if publisher_sends.is_empty() {
            return;
        }
        let mut wan_peers = std::collections::HashSet::new();
        let routes = publisher_sends
            .iter()
            .map(|hop| &hop.route)
            .filter(|route| route.tx.expires() > now && route.tx.is_live())
            .filter(|route| wan_peers.insert(route.next.peer));
        if !data_expectations
            .get_or_insert_with(Box::default)
            .seed(now, (), unit, expires, routes)
        {
            metrics::counter!("fabric_relay_data_expectation_outcome", "outcome" => "unknown")
                .increment(1);
        }
    }

    fn repair_parent(
        &self,
        request: RepairRequest,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<LiveNetworkChild> {
        let FabricIngress::Network {
            children,
            expected_parents,
            ..
        } = &self.ingress
        else {
            return None;
        };
        let parent = expected_parents.as_deref()?.parent(request.fragment, now)?;
        children
            .iter()
            .any(|child| child.spec == parent && child.lifetime.is_live())
            .then_some(parent)
    }
}

struct NetworkRepair {
    child: crate::link::routing::repair::RepairChild,
    parent: LiveNetworkChild,
    target: pulsebeam_fabric::media::fanout::RepairTarget,
    lifetime: pulsebeam_link::BindingCutoff,
    ingress: crate::link::routing::repair::RepairIngress,
}

pub(super) struct FabricDataReceipt {
    handle: FabricLocalBranch,
    destination: Subscriber,
    receipt: ReadReceipt<pulsebeam_fabric::media::fanout::DataReceipt>,
}

pub(crate) struct FabricRtpReceipt {
    source: FabricSourceHandle,
    local: ReadReceipt<pulsebeam_fabric::media::fanout::RtpReceipt>,
}

impl NetworkRepair {
    fn parent_at(
        &self,
        children: &[NetworkChild],
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<NonZeroU64> {
        if !self.lifetime.is_live() || now >= self.child.demand.expires {
            return None;
        }
        children
            .iter()
            .find(|parent| parent.spec == self.parent && parent.lifetime.is_live())
            .map(|parent| parent.ingress)
    }
}

impl Drop for NetworkRepair {
    fn drop(&mut self) {
        self.lifetime.fence();
    }
}

struct NetworkMediaRepair {
    child: crate::link::routing::repair::MediaRepairChild,
    lifetime: pulsebeam_link::BindingCutoff,
}

impl Drop for NetworkMediaRepair {
    fn drop(&mut self) {
        self.lifetime.fence();
    }
}

struct NetworkChild {
    ingress: NonZeroU64,
    spec: LiveNetworkChild,
    lifetime: pulsebeam_link::BindingCutoff,
    media_gaps: MediaGaps,
}

impl Drop for NetworkChild {
    fn drop(&mut self) {
        self.lifetime.fence();
    }
}

enum DataPublisher {
    Rtc(crate::participant::data_fabric::PublisherSource),
    Quic(
        crate::participant::data_fabric::PublisherSource<
            crate::participant::data_fabric::QuicInstallation,
        >,
    ),
}

impl DataPublisher {
    fn expiry(&self) -> Option<pulsebeam_runtime::time::Instant> {
        match self {
            Self::Rtc(source) => source.expiry(),
            Self::Quic(source) => source.expiry(),
        }
    }

    fn cached_original<'a>(
        &self,
        fanout: &'a SourceFanout,
        unit_seq: u64,
        index: u16,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<(u64, &'a OwnedPacket, pulsebeam_runtime::time::Instant)> {
        match self {
            Self::Rtc(source) => source.cached_original(fanout, unit_seq, index, now),
            Self::Quic(source) => source.cached_original(fanout, unit_seq, index, now),
        }
    }

    fn expire(&mut self, fanout: &mut SourceFanout, now: pulsebeam_runtime::time::Instant) {
        match self {
            Self::Rtc(source) => source.expire(fanout, now),
            Self::Quic(source) => source.expire(fanout, now),
        }
    }
}

enum FabricIngress {
    Publisher {
        participant: ParticipantHandle,
        incarnation: NonZeroU64,
        data: Option<Box<DataPublisher>>,
        refresh: Option<PublisherRefreshGate>,
        destinations: BTreeMap<ChildPort, OrderedWorkerDestination>,
        worker_groups: BTreeMap<Option<Replica>, WorkerMediaGroup>,
        publisher_sends: Vec<PublisherHop>,
        data_expectations: Option<Box<HopExpectations<(), CompiledPublisherSend>>>,
    },
    Shard {
        binding: WorkerMediaRelation,
        cutoff: WorkerMediaCutoff,
        /// Only an exact binding installation can widen this entitlement.
        members: Vec<ParticipantHandle>,
        feedback: Option<(PreparedFeedback, RefreshGate)>,
        ordered: Option<Box<PreparedOrderedPort>>,
    },
    Network {
        incarnation: NonZeroU64,
        emission: Emission,
        sequence_anchor: u64,
        children: Vec<NetworkChild>,
        repairs: Vec<NetworkRepair>,
        media_repairs: Vec<NetworkMediaRepair>,
        media_refresh: RefreshGate,
        last_ingress: NonZeroU64,
        members: Vec<ParticipantHandle>,
        wan_transit: Option<NodeRouteAddress>,
        relays: LiveRelays,
        expected_parents: Option<Box<ExpectedUnits<LiveNetworkChild, ()>>>,
    },
}

impl FabricIngress {
    fn authorizes(&self, ingress: Option<NonZeroU64>) -> bool {
        match self {
            Self::Network { children, .. } => ingress.is_some_and(|ingress| {
                children
                    .iter()
                    .any(|child| child.ingress == ingress && child.lifetime.is_live())
            }),
            Self::Shard { cutoff, .. } => ingress.is_none() && cutoff.is_active(),
            Self::Publisher { .. } => ingress.is_none(),
        }
    }

    fn output_authority(&self, ingress: Option<NonZeroU64>) -> Option<FabricIngressAuthority> {
        match (self, ingress) {
            (Self::Publisher { .. }, None) => Some(FabricIngressAuthority::Local),
            (Self::Shard { cutoff, .. }, None) if cutoff.is_active() => {
                Some(FabricIngressAuthority::Worker(cutoff.clone()))
            }
            (Self::Network { children, .. }, Some(ingress)) => children
                .iter()
                .find(|child| child.ingress == ingress && child.lifetime.is_live())
                .map(|child| FabricIngressAuthority::Network(child.lifetime.clone())),
            _ => None,
        }
    }

    fn retain_members(
        &mut self,
        subscribers: FabricSubscribers,
        authorized: impl Fn(ParticipantHandle) -> bool,
    ) {
        match self {
            Self::Shard { members, .. } => members.retain(|member| authorized(*member)),
            Self::Network {
                members,
                children,
                repairs,
                ..
            } => {
                let before = members.len();
                members.retain(|member| authorized(*member));
                if before != members.len() {
                    if members.is_empty() {
                        for child in children {
                            child.lifetime.fence();
                        }
                        repairs.clear();
                    } else {
                        // The receive children belong to the source, not any one viewer.
                        repairs.retain(|repair| {
                            subscribers
                                .participant(repair.target.destination)
                                .is_some_and(|participant| members.contains(&participant))
                        });
                    }
                }
            }
            Self::Publisher { .. } => {}
        }
    }

    fn owner(&self) -> FabricOwner {
        match self {
            Self::Publisher { participant, .. } => FabricOwner::Local(*participant),
            Self::Shard { binding, .. } => FabricOwner::Shard(*binding),
            Self::Network { .. } => FabricOwner::Network,
        }
    }
}

struct PublisherHop {
    route: CompiledPublisherSend,
    lifetime: pulsebeam_link::BindingCutoff,
    admissions: LiveAdmissions,
    demand: pulsebeam_fabric::media::target_demand::Demand,
    projection: crate::link::routing::relay::SendProjection,
    base_projection: crate::link::routing::relay::BaseProjection,
}

impl Drop for PublisherHop {
    fn drop(&mut self) {
        self.lifetime.fence();
    }
}

struct WorkerMediaGroup {
    bindings: BTreeMap<RoutePartition, (WorkerMediaCutoff, WorkerMediaBinding)>,
    remote: Option<Box<WorkerMediaSend>>,
}

enum WorkerMediaBinding {
    Unsequenced,
    Rtp(FeedbackRegistration),
    Ordered(OrderedSourceRegistration),
}

struct WorkerMediaSend {
    route: PreparedMediaGroup,
    admissions: LiveAdmissions,
}

struct OrderedWorkerDestination {
    binding: WorkerMediaRelation,
    cutoff: WorkerMediaCutoff,
    port: PreparedOrderedPort,
    ordered_receivers: Vec<OrderedReceiverPermit>,
}

const VP9_FOLLOWUP_WAIT: Duration = Duration::from_millis(200);
// A follow-up crosses an independent control lane. Allow some arrival jitter
// while keeping the bonus fenced to the current source cooldown.
const VP9_FOLLOWUP_RECEIVE: Duration = Duration::from_millis(150);

fn accept_wan_refresh<T>(
    gate: &mut RefreshGate,
    now: Instant,
    vp9_followup: bool,
    mut issue: impl FnMut() -> Option<T>,
) -> Option<T> {
    let cooldown = crate::track::KEYFRAME_DEBOUNCE;
    gate.try_issue(now, cooldown, &mut issue).or_else(|| {
        if !vp9_followup {
            return None;
        }
        gate.try_followup(now, VP9_FOLLOWUP_RECEIVE, cooldown, issue)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerMediaRefresh {
    Explicit,
    RepairMiss,
}

struct PublisherRefreshGate {
    primary_ssrc: NonZeroU32,
    gate: RefreshGate,
}

impl PublisherRefreshGate {
    fn request(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        send: impl FnOnce(u32) -> bool,
    ) -> bool {
        self.gate
            .try_issue(now, crate::track::KEYFRAME_DEBOUNCE, || {
                send(self.primary_ssrc.get()).then_some(())
            })
            .is_some()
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

struct LocalFeedback {
    target: FeedbackTarget,
    sender: Option<FeedbackSender>,
    pending: Vec<(Instant, ReversePacket)>,
}

struct TrackRuntime {
    id: crate::entity::PublicationKey,
    media: TrackSources,
    reserved_media: TrackSources,
    publisher: crate::entity::ConnectionId,
    origin: Option<ParticipantHandle>,
    local_feedback: Option<Box<LocalFeedback>>,
    feedback_lease: Option<FeedbackLease>,
    wan_transit: Option<NodeRouteAddress>,
    edge_mirror: Option<u64>,
    remote_receiver_demand: bool,
    receivers: Vec<ParticipantHandle>,
}

impl TrackRuntime {
    fn fabric_slots(&self) -> impl Iterator<Item = &FabricSourceHandle> + Clone {
        self.media
            .sources()
            .iter()
            .chain(self.reserved_media.sources())
    }

    fn remove_fabric(&mut self, source: FabricSourceHandle) {
        self.media.remove_fabric(source);
        self.reserved_media.remove_fabric(source);
    }
}

fn admits_fabric_encoding<'a>(
    mut sources: impl Iterator<Item = Option<&'a FabricSource>> + Clone,
    kind: crate::entity::TrackKind,
    encoding: Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
    emission: Emission,
    same_owner: impl Fn(&FabricIngress) -> bool,
) -> bool {
    use crate::entity::TrackKind;
    use pulsebeam_core::fabric::{ExtensionKind, Profile};
    let used = sources.clone().count();
    if used == 0 {
        return true;
    }
    let Some(encoding) = encoding else {
        return false;
    };
    let dd = ExtensionKind::DependencyDescriptor;
    kind == TrackKind::Video
        && emission.profile() == Profile::H264
        && emission.includes(dd)
        && used < MAX_TRACK_FABRIC_SOURCES
        && sources.all(|source| {
            source.is_some_and(|source| {
                source.fanout.read().emission().profile() == Profile::H264
                    && source.fanout.read().emission().includes(dd)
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
        (TrackKind::Audio, Profile::Opus) | (TrackKind::Data, Profile::Data)
    ) || (kind == TrackKind::Video && emission.profile().is_video())
}

#[derive(Clone, Copy)]
struct FabricSubscribers(SubscriberSpace);

impl FabricSubscribers {
    fn subscriber(self, participant: ParticipantHandle) -> Subscriber {
        self.0.bind_generation(participant.data().as_ffi())
    }

    fn participant(self, subscriber: Subscriber) -> Option<ParticipantHandle> {
        self.0
            .generation(subscriber)
            .map(|slot| slotmap::KeyData::from_ffi(slot).into())
    }
}

pub(crate) struct MediaRouting {
    subscribers: FabricSubscribers,
    tracks: SlotMap<TrackHandle, TrackRuntime>,
    track_handles: HashMap<crate::entity::PublicationKey, TrackHandle>,
    fabric_sources: SlotMap<FabricSourceHandle, FabricSource>,
    media: WorkerMedia,
    pub(super) ready_sources: ReadyPort,
    pub(super) ready_feedback: ReadyPort,
    shard_id: RoutePartition,
    routes: ReceiveRoutes,
    pub(super) wan_receive: Option<crate::link::receive::ReceiveAddress>,
}

impl MediaRouting {
    #[cfg(test)]
    pub fn new(shard_id: RoutePartition) -> Self {
        Self::with_media(shard_id, WorkerMedia::default())
    }

    pub(super) fn with_media(shard_id: RoutePartition, media: WorkerMedia) -> Self {
        Self {
            subscribers: FabricSubscribers(SubscriberSpace::allocate()),
            tracks: SlotMap::with_key(),
            track_handles: HashMap::new(),
            fabric_sources: SlotMap::with_key(),
            media,
            ready_sources: ReadyPort::default(),
            ready_feedback: ReadyPort::default(),
            shard_id,
            routes: ReceiveRoutes::new(shard_id),
            wan_receive: None,
        }
    }

    pub(super) fn fabric_subscriber(&self, participant: ParticipantHandle) -> Subscriber {
        self.subscribers.subscriber(participant)
    }

    pub(super) fn fabric_participant(&self, subscriber: Subscriber) -> Option<ParticipantHandle> {
        self.subscribers.participant(subscriber)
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

    pub(crate) fn source_origin(&self, handle: TrackHandle) -> Option<ParticipantHandle> {
        self.tracks.get(handle)?.origin
    }

    pub(super) fn publication_publisher(
        &self,
        track: TrackHandle,
    ) -> Option<crate::entity::ConnectionId> {
        Some(self.tracks.get(track)?.publisher)
    }

    #[cfg(test)]
    pub(crate) fn fixture_source(
        &self,
        publication: crate::entity::PublicationKey,
    ) -> crate::route::publication::PublicationSource {
        crate::route::publication::PublicationSource {
            publication,
            publisher: self
                .publication_publisher(self.track_handle(publication).unwrap())
                .unwrap(),
        }
    }

    pub(super) fn receivers(&self, track: TrackHandle) -> &[ParticipantHandle] {
        self.tracks
            .get(track)
            .map_or(&[], |track| track.receivers.as_slice())
    }

    pub(super) fn has_receiver_demand(&self, track: TrackHandle) -> bool {
        self.tracks
            .get(track)
            .is_some_and(|track| track.remote_receiver_demand || !track.receivers.is_empty())
    }

    pub(super) fn apply_receiver_update(
        &mut self,
        update: &crate::fabric_node::fabric_owner::membership::ReceiverUpdate,
        connection_id: impl Fn(ParticipantHandle) -> Option<crate::entity::ConnectionId>,
        resolve: impl Fn(crate::entity::ConnectionId) -> Option<ParticipantHandle>,
    ) -> Option<AppliedMembership> {
        use crate::fabric_node::fabric_owner::membership::ReceiverChange;
        let handle = self.track_handle(update.source.publication)?;
        let track = self.tracks.get_mut(handle)?;
        if track.publisher != update.source.publisher {
            return None;
        }
        if !update.is_valid() {
            tracing::warn!("ignored conflicting receiver changes");
            return None;
        }
        let previous = track.remote_receiver_demand || !track.receivers.is_empty();
        let withdrawn: std::collections::HashSet<_> = update
            .receiver_changes
            .iter()
            .filter_map(|change| match *change {
                ReceiverChange::Withdraw(connection) => Some(connection),
                ReceiverChange::Install(_) => None,
            })
            .collect();
        let mut endpoints = Vec::new();
        track.receivers.retain(|&receiver| {
            let Some(connection) = connection_id(receiver) else {
                return false;
            };
            if withdrawn.contains(&connection) {
                endpoints.push((receiver, false));
                return false;
            }
            true
        });
        for change in &update.receiver_changes {
            if let ReceiverChange::Install(connection) = *change
                && let Some(receiver) = resolve(connection)
                && Some(receiver) != track.origin
                && !track.receivers.contains(&receiver)
            {
                track.receivers.push(receiver);
                endpoints.push((receiver, true));
            }
        }
        if let Some(enabled) = update.remote_demand_change {
            track.remote_receiver_demand = enabled;
        }
        let active = track.remote_receiver_demand || !track.receivers.is_empty();
        let demand = track
            .origin
            .filter(|_| previous != active)
            .map(|publisher| (publisher, active));
        self.reconcile_fabric_receivers(handle);
        Some(AppliedMembership {
            track: handle,
            endpoints,
            demand,
            cost: update
                .receiver_changes
                .len()
                .saturating_add(usize::from(update.remote_demand_change.is_some())),
        })
    }

    pub(crate) fn retire_track(&mut self, publication_id: crate::entity::PublicationKey) {
        let Some(handle) = self.track_handles.remove(&publication_id) else {
            return;
        };
        if let Some(track) = self.tracks.remove(handle) {
            for &source in track.fabric_slots() {
                self.retire_fabric_source(source);
            }
        }
    }

    /// A Fabric source is opted in explicitly, never by an ordinary track plan.
    pub(crate) fn install_fabric_source(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
        emission: Emission,
        refresh_ssrc: Option<NonZeroU32>,
        encoding: Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
    ) -> Option<FabricSourceHandle> {
        self.allocate_local_fabric_source(track, publisher, emission, refresh_ssrc, encoding, false)
    }

    pub(super) fn reserve_fabric_rtp_source(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
        emission: Emission,
        refresh_ssrc: Option<NonZeroU32>,
        encoding: crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
    ) -> Option<FabricSourceHandle> {
        self.allocate_local_fabric_source(
            track,
            publisher,
            emission,
            refresh_ssrc,
            Some(encoding),
            true,
        )
    }

    pub(super) fn reserve_fabric_data_source(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
    ) -> Option<FabricSourceHandle> {
        self.allocate_local_fabric_source(track, publisher, Emission::DATA, None, None, true)
    }

    fn allocate_local_fabric_source(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
        emission: Emission,
        refresh_ssrc: Option<NonZeroU32>,
        encoding: Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
        reserved: bool,
    ) -> Option<FabricSourceHandle> {
        use crate::entity::TrackKind;

        if emission.profile() == pulsebeam_core::fabric::Profile::Data
            && fabric_reservations_full(&self.fabric_sources)
        {
            return None;
        }
        let bound = self.tracks.get_mut(track)?;
        if bound.origin != Some(publisher)
            || !admits_fabric_encoding(
                bound
                    .fabric_slots()
                    .map(|source| self.fabric_sources.get(*source)),
                bound.id.kind(),
                encoding,
                emission,
                |ingress| matches!(ingress, FabricIngress::Publisher { participant, .. } if *participant == publisher),
            )
            || (refresh_ssrc.is_some() && bound.id.kind() != TrackKind::Video)
            || !fabric_profile_fits(bound.id.kind(), emission)
        {
            return None;
        }
        let fanout = self.media.insert(SourceFanout::new(emission));
        let incarnation = fanout.incarnation();
        let source = self.fabric_sources.insert(FabricSource {
            track,
            encoding,
            ingress: FabricIngress::Publisher {
                participant: publisher,
                incarnation,
                data: None,
                destinations: BTreeMap::new(),
                worker_groups: BTreeMap::new(),
                publisher_sends: Vec::new(),
                data_expectations: None,
                refresh: refresh_ssrc.map(|primary_ssrc| PublisherRefreshGate {
                    primary_ssrc,
                    gate: RefreshGate::default(),
                }),
            },
            fanout,
            reliable_installation: None,
            publisher_clock: None,
            rtc_publisher: None,
            publisher_timing: None,
            quic_media: None,
            spatial_monitor: None,
        });
        if reserved {
            bound.reserved_media.insert_fabric(source);
        } else {
            bound.media.insert_fabric(source);
        }
        Some(source)
    }

    pub(super) fn is_reserved_rtp_source(
        &self,
        track: TrackHandle,
        source: FabricSourceHandle,
    ) -> bool {
        self.tracks
            .get(track)
            .is_some_and(|track| track.reserved_media.sources().contains(&source))
    }

    pub(super) fn publish_reserved_rtp_sources(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
        sources: &[FabricSourceHandle],
    ) -> bool {
        let Some(track) = self.tracks.get_mut(track) else {
            return false;
        };
        if track.origin != Some(publisher)
            || sources.is_empty()
            || sources.iter().enumerate().any(|(i, source)| {
                !track.reserved_media.sources().contains(source)
                    || sources.iter().take(i).any(|previous| previous == source)
                    || !self.fabric_sources.get(*source).is_some_and(|bound| {
                        bound.ingress.owner() == FabricOwner::Local(publisher)
                            && bound.fanout.read().has_media_identity()
                    })
            })
        {
            return false;
        }
        for &source in sources {
            track.reserved_media.remove_fabric(source);
            track.media.insert_fabric(source);
        }
        true
    }

    pub(super) fn publish_reserved_data_source(
        &mut self,
        track: TrackHandle,
        publisher: ParticipantHandle,
        attached: crate::participant::data_fabric::AttachedPublisher,
    ) -> bool {
        let Some(local) = self.tracks.get_mut(track) else {
            return false;
        };
        let Some(bound) = self.fabric_sources.get_mut(attached.source) else {
            return false;
        };
        if !local.reserved_media.sources().contains(&attached.source) || bound.track != track {
            return false;
        }
        let FabricIngress::Publisher {
            participant, data, ..
        } = &bound.ingress
        else {
            return false;
        };
        if *participant != publisher
            || !matches!(data.as_deref(), Some(DataPublisher::Rtc(data)) if data.matches(attached.installation))
        {
            return false;
        }
        bound.rtc_publisher = Some(attached.authority);
        local.reserved_media.remove_fabric(attached.source);
        local.media.insert_fabric(attached.source);
        true
    }

    pub(super) fn fabric_incarnation(&self, source: FabricSourceHandle) -> Option<NonZeroU64> {
        Some(match &self.fabric_sources.get(source)?.ingress {
            FabricIngress::Publisher { incarnation, .. }
            | FabricIngress::Network { incarnation, .. } => *incarnation,
            FabricIngress::Shard { binding, .. } => binding.incarnation,
        })
    }

    pub(super) fn bind_worker_media_sender(
        &mut self,
        binding: WorkerMediaRelation,
        prepared: Option<&PreparedMediaGroup>,
        control: &WorkerMediaControl,
    ) -> Option<()> {
        let WorkerMediaControl {
            cutoff,
            prepared: control,
        } = control;
        if binding.origin != self.shard_id
            || !cutoff.is_live()
            || prepared.is_some_and(|route| route.replica().source() != binding.incarnation)
        {
            return None;
        }
        let source =
            self.fabric_source_for_incarnation(binding.publication, binding.incarnation)?;
        let replica = prepared.map(PreparedMediaGroup::replica);
        let bound = self.fabric_sources.get_mut(source)?;
        let is_data =
            bound.fanout.read().emission().profile() == pulsebeam_core::fabric::Profile::Data;
        if is_data == matches!(control, PreparedMediaControl::Rtp(_)) {
            return None;
        }
        let FabricIngress::Publisher {
            worker_groups,
            destinations,
            ..
        } = &mut bound.ingress
        else {
            return None;
        };
        if let Some((lifetime, installed)) = worker_groups
            .get(&replica)
            .and_then(|group| group.bindings.get(&binding.destination))
        {
            if !cutoff.same_lifetime(lifetime) {
                return None;
            }
            return match (installed, control) {
                (WorkerMediaBinding::Unsequenced, PreparedMediaControl::Unsequenced) => Some(()),
                (WorkerMediaBinding::Rtp(registration), PreparedMediaControl::Rtp(feedback))
                    if registration.id() == feedback.id() =>
                {
                    Some(())
                }
                (
                    WorkerMediaBinding::Ordered(registration),
                    PreparedMediaControl::Ordered(port),
                ) if registration.port() == port.id() => Some(()),
                _ => None,
            };
        }
        let registration = match control {
            PreparedMediaControl::Rtp(feedback) if feedback.source() == binding.incarnation => {
                WorkerMediaBinding::Rtp(bound.fanout.register_feedback(
                    feedback,
                    &self.ready_feedback,
                    source,
                )?)
            }
            PreparedMediaControl::Ordered(port)
                if port.source() == binding.incarnation
                    && port.replica() == replica
                    && destinations.len() < MAX_BRANCHES
                    && !destinations.contains_key(&port.id()) =>
            {
                let registration =
                    bound
                        .fanout
                        .register_ordered_source(port, &self.ready_feedback, source)?;
                destinations.insert(
                    port.id(),
                    OrderedWorkerDestination {
                        binding,
                        cutoff: cutoff.clone(),
                        port: port.clone(),
                        ordered_receivers: Vec::new(),
                    },
                );
                WorkerMediaBinding::Ordered(registration)
            }
            PreparedMediaControl::Unsequenced => WorkerMediaBinding::Unsequenced,
            _ => return None,
        };
        let group = worker_groups
            .entry(replica)
            .or_insert_with(|| WorkerMediaGroup {
                bindings: BTreeMap::new(),
                remote: prepared.map(|route| {
                    Box::new(WorkerMediaSend {
                        route: route.clone(),
                        admissions: LiveAdmissions::default(),
                    })
                }),
            });
        group
            .bindings
            .insert(binding.destination, (cutoff.clone(), registration));
        Some(())
    }

    pub(super) fn retire_worker_media_sender(&mut self, retirement: &WorkerMediaRetirement) {
        let binding = retirement.binding;
        if binding.origin != self.shard_id || retirement.cutoff.is_live() {
            return;
        }
        let Some(source) =
            self.fabric_source_for_incarnation(binding.publication, binding.incarnation)
        else {
            return;
        };
        let Some((
            FabricIngress::Publisher {
                worker_groups,
                destinations,
                ..
            },
            fanout,
        )) = self
            .fabric_sources
            .get_mut(source)
            .map(|source| (&mut source.ingress, &source.fanout))
        else {
            return;
        };
        let Some(group) = worker_groups.get_mut(&retirement.replica) else {
            return;
        };
        let Some((cutoff, registration)) = group.bindings.get(&binding.destination) else {
            return;
        };
        if !cutoff.same_lifetime(&retirement.cutoff) {
            return;
        }
        if let WorkerMediaBinding::Ordered(ordered) = registration {
            let port = ordered.port();
            destinations.remove(&port);
            fanout.write().withdraw_child_receivers(port, None);
        }
        group.bindings.remove(&binding.destination);
        if group.bindings.is_empty() {
            worker_groups.remove(&retirement.replica);
        }
    }

    pub(super) fn retire_worker_media_receiver(
        &mut self,
        retirement: &WorkerMediaRetirement,
    ) -> Option<TrackHandle> {
        if retirement.cutoff.is_live() {
            return None;
        }
        let track = self.shard_fabric_track(retirement.binding)?;
        let source = self
            .tracks
            .get(track)?
            .media
            .sources()
            .iter()
            .copied()
            .find(|&source| {
                self.fabric_sources.get(source).is_some_and(|source| matches!(&source.ingress,
                FabricIngress::Shard { binding, cutoff, .. }
                    if *binding == retirement.binding && cutoff.same_lifetime(&retirement.cutoff)
            ))
            })?;
        self.retire_fabric_source(source).then_some(track)
    }

    pub(super) fn register_ordered_receiver(
        &self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        member: crate::fabric_node::fabric_owner::worker_media::ShardDataReceiver,
    ) -> Option<ChildPort> {
        let source = self.fabric_sources.get(branch.source)?;
        let FabricIngress::Shard {
            cutoff,
            ordered: Some(port),
            ..
        } = &source.ingress
        else {
            return None;
        };
        (cutoff.is_active()
            && source.fanout.write().register_ordered_receiver(
                branch.branch,
                self.subscribers.subscriber(destination),
                member.obligation(),
            ))
        .then_some(port.id())
    }

    fn ordered_publisher_source(
        &self,
        ready: crate::fabric_node::fabric_owner::worker_media::ShardDataReady,
    ) -> Option<FabricSourceHandle> {
        self.fabric_source_for_incarnation(ready.binding.publication, ready.binding.incarnation)
    }

    pub(super) fn holds_ordered_receiver(
        &self,
        ready: crate::fabric_node::fabric_owner::worker_media::ShardDataReady,
    ) -> bool {
        let Some(source) = self
            .ordered_publisher_source(ready)
            .and_then(|source| self.fabric_sources.get(source))
        else {
            return false;
        };
        let FabricIngress::Publisher { destinations, .. } = &source.ingress else {
            return false;
        };
        destinations.get(&ready.port).is_some_and(|entry| {
            entry.binding == ready.binding
                && entry
                    .ordered_receivers
                    .iter()
                    .any(|permit| permit.target() == ready)
        })
    }

    fn ordered_destination_mut(
        &mut self,
        ready: ShardDataReady,
    ) -> Option<(&mut OrderedWorkerDestination, &ResidentSource)> {
        let source = self.ordered_publisher_source(ready)?;
        let bound = self.fabric_sources.get_mut(source)?;
        if bound.fanout.read().emission().profile() != pulsebeam_core::fabric::Profile::Data {
            return None;
        }
        let FabricIngress::Publisher { destinations, .. } = &mut bound.ingress else {
            return None;
        };
        let destination = destinations
            .get_mut(&ready.port)
            .filter(|entry| entry.binding == ready.binding)?;
        Some((destination, &bound.fanout))
    }

    pub(super) fn remove_ordered_worker_receiver(&mut self, ready: ShardDataReady) -> Option<()> {
        let (destination, fanout) = self.ordered_destination_mut(ready)?;
        let receivers = &mut destination.ordered_receivers;
        let index = receivers
            .iter()
            .position(|receiver| receiver.target() == ready)?;
        receivers.swap_remove(index);
        fanout
            .write()
            .withdraw_child_receivers(ready.port, Some(ready.receiver.obligation()));
        Some(())
    }

    pub(super) fn install_ordered_worker_receiver(
        &mut self,
        permit: OrderedReceiverPermit,
    ) -> Option<()> {
        if !permit.is_live() {
            return None;
        }
        let ready = permit.target();
        let (destination, fanout) = self.ordered_destination_mut(ready)?;
        if !destination.cutoff.is_active() {
            return None;
        }
        let receivers = &mut destination.ordered_receivers;
        if let Some(current) = receivers
            .iter_mut()
            .find(|current| current.target().receiver.connection == ready.receiver.connection)
        {
            if (current.target().receiver.branch, current.issued_at())
                > (ready.receiver.branch, permit.issued_at())
            {
                return None;
            }
            let previous = current.target().receiver;
            if previous != ready.receiver {
                fanout
                    .write()
                    .withdraw_child_receivers(ready.port, Some(previous.obligation()));
            }
            *current = permit;
        } else if receivers.len() < MAX_BRANCHES {
            receivers.push(permit);
        } else {
            return None;
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_counter("fabric_shard_data_ready");
        Some(())
    }

    #[cfg(test)]
    fn set_shard_data_ready(&mut self, ready: ShardDataReady, enabled: bool) -> Option<()> {
        if enabled {
            self.install_ordered_worker_receiver(OrderedReceiverPermit::new(ready, 0))
        } else {
            self.remove_ordered_worker_receiver(ready)
        }
    }

    pub(super) fn install_worker_media_receiver(
        &mut self,
        binding: WorkerMediaRelation,
        encoding: Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
        emission: Emission,
        replica: Option<Replica>,
        control: &WorkerMediaControl,
    ) -> Option<FabricSourceHandle> {
        let is_data = emission.profile() == pulsebeam_core::fabric::Profile::Data;
        if !control.cutoff.has_sender()
            || replica.is_some_and(|replica| replica.source() != binding.incarnation)
        {
            return None;
        }
        let (feedback, ordered) = match &control.prepared {
            PreparedMediaControl::Rtp(feedback)
                if !is_data && feedback.source() == binding.incarnation =>
            {
                (Some(feedback), None)
            }
            PreparedMediaControl::Ordered(port)
                if is_data && port.source() == binding.incarnation && port.replica() == replica =>
            {
                (None, Some(port))
            }
            PreparedMediaControl::Unsequenced if is_data => (None, None),
            _ => return None,
        };
        let track = self.shard_fabric_track(binding)?;
        let existing_source = self.shard_fabric_source(binding);
        let bound = self.tracks.get_mut(track)?;
        if bound.origin.is_some()
            || !fabric_profile_fits(bound.id.kind(), emission)
            || bound.receivers.is_empty()
            || bound.receivers.len() > MAX_BRANCHES
        {
            return None;
        }
        if let Some(source) = existing_source {
            let existing = self.fabric_sources.get_mut(source)?;
            let FabricIngress::Shard {
                binding: installed,
                cutoff: installed_cutoff,
                members,
                feedback: installed_feedback,
                ordered: installed_ordered,
                ..
            } = &mut existing.ingress
            else {
                return None;
            };
            if *installed != binding
                || !installed_cutoff.same_lifetime(&control.cutoff)
                || existing.encoding != encoding
                || existing.fanout.read().emission() != emission
                || installed_feedback
                    .as_ref()
                    .map(|(feedback, _)| feedback.id())
                    != feedback.map(PreparedFeedback::id)
                || installed_ordered.as_deref().map(PreparedOrderedPort::id)
                    != ordered.map(PreparedOrderedPort::id)
            {
                return None;
            }
            members.clone_from(&bound.receivers);
            return Some(source);
        }
        if !admits_fabric_encoding(
            bound
                .fabric_slots()
                .map(|source| self.fabric_sources.get(*source)),
            bound.id.kind(),
            encoding,
            emission,
            |ingress| matches!(ingress, FabricIngress::Shard { binding: existing, .. } if existing.origin == binding.origin && existing.destination == binding.destination && existing.incarnation != binding.incarnation),
        ) || (emission.profile() == pulsebeam_core::fabric::Profile::Data
            && fabric_reservations_full(&self.fabric_sources))
        {
            return None;
        }
        let fanout = match replica {
            Some(replica) => self
                .media
                .bind_remote(replica, emission, self.subscribers.0)?,
            None => {
                self.media
                    .install_replica(binding.incarnation, emission, self.subscribers.0)?
            }
        };
        if let Some(port) = ordered
            && !fanout.register_ordered(port)
        {
            return None;
        }
        let source = self.fabric_sources.insert(FabricSource {
            track,
            encoding,
            ingress: FabricIngress::Shard {
                binding,
                cutoff: control.cutoff.clone(),
                members: bound.receivers.clone(),
                feedback: feedback.map(|route| (route.clone(), RefreshGate::default())),
                ordered: ordered.cloned().map(Box::new),
            },
            fanout,
            reliable_installation: None,
            publisher_clock: None,
            rtc_publisher: None,
            publisher_timing: None,
            quic_media: None,
            spatial_monitor: None,
        });
        bound.media.insert_fabric(source);
        Some(source)
    }

    fn shard_fabric_track(&self, binding: WorkerMediaRelation) -> Option<TrackHandle> {
        if binding.destination != self.shard_id || binding.origin == self.shard_id {
            return None;
        }
        self.track_handle(binding.publication)
    }

    pub(super) fn shard_fabric_source(
        &self,
        binding: WorkerMediaRelation,
    ) -> Option<FabricSourceHandle> {
        let track = self.shard_fabric_track(binding)?;
        self.tracks
            .get(track)?
            .media
            .sources()
            .iter()
            .copied()
            .find(|&source| {
                self.fabric_sources
                    .get(source)
                    .is_some_and(|source| matches!(&source.ingress, FabricIngress::Shard { binding: current, cutoff, .. } if binding == *current && cutoff.is_active()))
            })
    }

    pub(super) fn install_live_network_child(
        &mut self,
        child: LiveNetworkChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<LiveNetworkChild> {
        let target = self.routes.resolve(child.destination)?;
        let track = self.tracks.get_mut(target)?;
        if !lifetime.is_live()
            || child.ingress.purpose != pulsebeam_link::FabricPurpose::Live
            || track.id != child.publication
            || !child.window.map_or_else(
                || child.emission.fits_registry(child.major, child.revision),
                |window| {
                    window.profile() == child.emission.profile()
                        && window.emission() == child.emission.wire_profile().1
                        && window.ssrc().get().to_be_bytes() == child.ingress.key.to_bytes()
                },
            )
            || (track.receivers.is_empty()
                && !(track.wan_transit == Some(child.destination) && child.window.is_some()))
            || track.receivers.len() > MAX_BRANCHES
        {
            return None;
        }
        if self.fabric_sources.values().any(|source| {
            matches!(&source.ingress, FabricIngress::Network { children, .. }
                if children.iter().any(|bound| bound.spec.ingress == child.ingress && bound.spec != child))
        }) {
            return None;
        }
        if track.origin.is_some() || !fabric_profile_fits(track.id.kind(), child.emission) {
            return None;
        }
        if let Some(source) = track.media.fabric() {
            let source = self.fabric_sources.get_mut(source)?;
            let FabricIngress::Network {
                incarnation,
                emission,
                sequence_anchor,
                children,
                last_ingress,
                members,
                ..
            } = &mut source.ingress
            else {
                return None;
            };
            if *incarnation != child.incarnation
                || *emission != child.emission
                || (child.window.is_none()
                    && child.emission.profile() != pulsebeam_core::fabric::Profile::Data
                    && *sequence_anchor != child.sequence_anchor)
                || children
                    .iter()
                    .any(|member| member.spec.window.is_some() != child.window.is_some())
                || members.len() != track.receivers.len()
                || !track
                    .receivers
                    .iter()
                    .all(|member| members.contains(member))
                || (child.window.is_none() || !child.emission.supports_wan_video_projection())
                    && !track.receivers.iter().all(|member| {
                        source
                            .fanout
                            .read()
                            .branch_for(self.subscribers.subscriber(*member))
                            .is_some()
                    })
            {
                return None;
            }
            if let Some(existing) = children.iter().find(|entry| entry.spec == child) {
                return existing.lifetime.is_live().then_some(child);
            }
            children.retain(|entry| entry.lifetime.is_live());
            if children.len() >= MAX_BRANCHES {
                return None;
            }
            let ingress = last_ingress.checked_add(1)?;
            children.push(NetworkChild {
                ingress,
                spec: child,
                lifetime,
                media_gaps: Default::default(),
            });
            *last_ingress = ingress;
        } else {
            if track.fabric_slots().next().is_some()
                || fabric_reservations_full(&self.fabric_sources)
            {
                return None;
            }
            let mut fanout = SourceFanout::new(child.emission);
            for &member in &track.receivers {
                fanout.install_branch(self.subscribers.subscriber(member), child.emission)?;
            }
            let source = self.fabric_sources.insert(FabricSource {
                track: target,
                encoding: None,
                ingress: FabricIngress::Network {
                    incarnation: child.incarnation,
                    emission: child.emission,
                    sequence_anchor: child.sequence_anchor,
                    children: vec![NetworkChild {
                        ingress: NonZeroU64::MIN,
                        spec: child,
                        lifetime,
                        media_gaps: Default::default(),
                    }],
                    repairs: Vec::new(),
                    media_repairs: Vec::new(),
                    media_refresh: RefreshGate::default(),
                    last_ingress: NonZeroU64::MIN,
                    members: track.receivers.clone(),
                    wan_transit: track.wan_transit,
                    relays: LiveRelays::default(),
                    expected_parents: None,
                },
                fanout: self.media.insert(fanout),
                reliable_installation: None,
                publisher_clock: None,
                rtc_publisher: None,
                publisher_timing: None,
                quic_media: None,
                spatial_monitor: None,
            });
            self.fabric_sources
                .get(source)?
                .fanout
                .write()
                .bind_ready_port(self.subscribers.0, &self.ready_sources, source);
            track.media.insert_fabric(source);
        }
        Some(child)
    }

    pub(super) fn receive_wan(
        &mut self,
        arrival: crate::link::receive::Arrival,
        now: Instant,
        clock: Option<&crate::clock::reference::ShardClock>,
        authorize_repair: impl FnOnce(
            ParticipantHandle,
            FabricLocalBranch,
            crate::link::routing::repair::RepairChild,
            &OwnedPacket,
        ) -> bool,
    ) -> Option<WanReady> {
        let crate::link::receive::Arrival {
            address,
            at,
            delivery,
        } = arrival;
        let crate::link::WanDelivery { ingress, image } = delivery;
        let repair = ingress.purpose == pulsebeam_link::FabricPurpose::RepairOnly;
        let (ingress, image) = if !repair {
            (ingress, image)
        } else if image.window.profile() != pulsebeam_core::fabric::Profile::Data {
            self.take_media_repair(address, ingress, image, now)?
        } else {
            let (child, branch, destination) = self.network_repair_target(address, ingress, now)?;
            let packet = child.accept_image(image)?;
            return (authorize_repair(destination, branch, child, &packet)
                && self.offer_network_repair(child, now, packet))
            .then_some(WanReady::DataRepair {
                branch,
                destination,
            });
        };
        let profile = image.packet.header().profile;
        let data = profile == pulsebeam_core::fabric::Profile::Data;
        #[cfg(feature = "sim")]
        let wan_protected_bytes = image.packet.wan_received_bytes();
        let position = image.position;
        #[cfg(feature = "sim")]
        let timestamp = image.packet.header().timestamp;
        let omitted = image.omitted;
        let capture = image.capture;
        let report = self
            .offer_live_network(address, ingress, now, at, image)
            .ok()?;
        let source = self.network_fabric_source(address)?;
        #[cfg(feature = "sim")]
        if profile == pulsebeam_core::fabric::Profile::Vp9 {
            crate::sim_metrics::record_routing_counter("fabric_network_vp9_receive");
            if report.dd_structure.is_some() {
                crate::sim_metrics::record_routing_counter("fabric_network_vp9_dd_structure");
            }
            if report.enqueued != 0 {
                crate::sim_metrics::record_routing_counter("fabric_network_vp9_branch_offer");
            }
        }
        if !data {
            if let Some(capture) = capture
                && report.enqueued != 0
            {
                crate::link::receive::record_wan_capture_age(clock, capture, at, "ingress");
            }
            #[cfg(feature = "sim")]
            if profile == pulsebeam_core::fabric::Profile::Opus && report.enqueued != 0 {
                crate::sim_metrics::record_routing_counter("fabric_network_opus_receive");
                if let Some(bytes) = wan_protected_bytes {
                    crate::sim_metrics::record_wan_opus_wire_bytes(usize::from(bytes.get()));
                }
            }
            #[cfg(feature = "sim")]
            if matches!(
                profile,
                pulsebeam_core::fabric::Profile::Opus | pulsebeam_core::fabric::Profile::Vp9
            ) {
                crate::sim_metrics::wan_repair::admitted(
                    profile,
                    ingress.association,
                    position,
                    repair,
                    report.enqueued,
                );
            }
            #[cfg(feature = "sim")]
            if profile == pulsebeam_core::fabric::Profile::H264 && repair {
                crate::sim_metrics::wan_repair::admitted_protected_repair(
                    ingress.association,
                    position,
                    timestamp,
                    report.enqueued,
                );
            }
            let repair =
                self.observe_network_media_position(address, ingress, position, omitted, now);
            let refresh = profile == pulsebeam_core::fabric::Profile::Vp9
                && (report.awaiting_entry != 0 || report.suspended != 0);
            Some(WanReady::Rtp {
                source,
                repair,
                refresh,
            })
        } else {
            (report.enqueued != 0).then_some(WanReady::Data(source))
        }
    }

    pub(super) fn network_fabric_source(
        &self,
        address: NodeRouteAddress,
    ) -> Option<FabricSourceHandle> {
        self.network_source_for_track(self.routes.resolve(address)?)
    }

    fn network_source_for_track(&self, target: TrackHandle) -> Option<FabricSourceHandle> {
        let source = self.tracks.get(target)?.media.fabric()?;
        let bound = self.fabric_sources.get(source)?;
        matches!(&bound.ingress, FabricIngress::Network { .. }).then_some(source)
    }

    pub(super) fn is_windowed_network_fabric_source(&self, source: FabricSourceHandle) -> bool {
        self.fabric_sources.get(source).is_some_and(|bound| {
            matches!(&bound.ingress, FabricIngress::Network { children, .. }
                if children.iter().any(|child| child.spec.window.is_some() && child.lifetime.is_live()))
        })
    }

    pub(super) fn is_shard_fabric_source(&self, source: FabricSourceHandle) -> bool {
        self.fabric_sources
            .get(source)
            .is_some_and(|bound| matches!(bound.ingress, FabricIngress::Shard { .. }))
    }

    pub(super) fn remote_fabric_branch(
        &self,
        source: FabricSourceHandle,
        member: ParticipantHandle,
    ) -> Option<FabricLocalBranch> {
        let bound = self.fabric_sources.get(source)?;
        if matches!(bound.ingress.owner(), FabricOwner::Local(_)) {
            return None;
        }
        let branch = bound
            .fanout
            .read()
            .branch_for_target(self.subscribers.subscriber(member), None)?;
        let handle = FabricLocalBranch { source, branch };
        self.fabric_handoff_owner(handle, member)?;
        Some(handle)
    }

    pub(super) fn fabric_source_track(&self, source: FabricSourceHandle) -> Option<TrackHandle> {
        Some(self.fabric_sources.get(source)?.track)
    }

    pub(super) fn fabric_branch_track(&self, branch: FabricLocalBranch) -> Option<TrackHandle> {
        self.fabric_source_track(branch.source)
    }

    pub(super) fn network_fabric_branch(
        &self,
        address: NodeRouteAddress,
        member: ParticipantHandle,
    ) -> Option<FabricLocalBranch> {
        let source = self.network_fabric_source(address)?;
        self.remote_fabric_branch(source, member)
    }

    pub(super) fn request_network_repair(
        &mut self,
        source: FabricSourceHandle,
        target: RepairTarget,
        receiver: crate::entity::ConnectionId,
        request: RepairRequest,
        now: pulsebeam_runtime::time::Instant,
    ) -> Result<Interest, RepairAdmission> {
        let bound = self
            .fabric_sources
            .get_mut(source)
            .ok_or(RepairAdmission::Ineligible)?;
        let parent = bound
            .repair_parent(request, now)
            .ok_or(RepairAdmission::Ineligible)?;
        match bound
            .fanout
            .write()
            .request_data_repair(now, target, request)
        {
            RepairAdmission::First | RepairAdmission::Replay => {}
            other => return Err(other),
        }
        let expires = bound
            .fanout
            .read()
            .pending_repair_until(now, target, request)
            .ok_or(RepairAdmission::Replay)?;
        Ok(Interest {
            parent,
            receiver,
            branch: target.incarnation,
            request,
            expires,
        })
    }

    pub(super) fn settle_unavailable_network_repair(
        &mut self,
        source: FabricSourceHandle,
        target: RepairTarget,
        interest: Interest,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        let Some(bound) = self.fabric_sources.get(source) else {
            return false;
        };
        if interest.branch != target.incarnation
            || bound.repair_parent(interest.request, now) != Some(interest.parent)
            || bound
                .fanout
                .read()
                .pending_repair_until(now, target, interest.request)
                != Some(interest.expires)
        {
            return false;
        }
        self.cancel_network_repair(
            source,
            target,
            Some(interest.receiver),
            interest.request,
            now,
        )
        .is_some()
    }

    pub(super) fn cancel_network_repair(
        &mut self,
        source: FabricSourceHandle,
        target: RepairTarget,
        receiver: Option<crate::entity::ConnectionId>,
        request: RepairRequest,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<Interest> {
        let bound = self.fabric_sources.get_mut(source)?;
        let interest = (|| {
            Some(Interest {
                parent: bound.repair_parent(request, now)?,
                receiver: receiver?,
                branch: target.incarnation,
                request,
                expires: bound
                    .fanout
                    .read()
                    .pending_repair_until(now, target, request)?,
            })
        })();
        let FabricIngress::Network { repairs, .. } = &mut bound.ingress else {
            return None;
        };
        if !bound.fanout.write().cancel_data_repair(target, request) {
            return None;
        }
        repairs.retain(|repair| repair.target != target || repair.child.demand.request != request);
        interest
    }

    pub(super) fn install_network_repair(
        &mut self,
        child: crate::link::routing::repair::RepairChild,
        target: pulsebeam_fabric::media::fanout::RepairTarget,
        lifetime: pulsebeam_link::BindingCutoff,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::link::routing::repair::RepairChild> {
        use crate::link::routing::repair::{Admission, RepairIngress};
        let route = child.route;
        if !lifetime.is_live() || target.incarnation != route.branch {
            return None;
        }
        let source = self.network_fabric_source(child.destination)?;
        let bound = self.fabric_sources.get_mut(source)?;
        let expected_parent = bound.repair_parent(child.demand.request, now)?;
        if !child.matches_parent(expected_parent) {
            return None;
        }
        let FabricIngress::Network {
            children, repairs, ..
        } = &mut bound.ingress
        else {
            return None;
        };
        if !children
            .iter()
            .any(|parent| parent.lifetime.is_live() && parent.spec == expected_parent)
        {
            return None;
        }
        let deadline =
            bound
                .fanout
                .read()
                .pending_repair_until(now, target, child.demand.request)?;
        if child.demand.expires > deadline {
            return None;
        }
        repairs.retain(|repair| repair.lifetime.is_live() && now < repair.child.demand.expires);
        if repairs.len() >= MAX_BRANCHES
            || repairs
                .iter()
                .any(|repair| repair.child.route.ingress == route.ingress)
        {
            return None;
        }
        let mut ingress = RepairIngress::new(route, child.demand.expires)?;
        if ingress.install(route, child.demand, now) != Admission::Installed
            || !ingress.acknowledge(route, child.demand, now)
            || !bound
                .fanout
                .write()
                .arm_network_repair(target, child.demand.request)
        {
            return None;
        }
        repairs.push(NetworkRepair {
            child,
            parent: expected_parent,
            target,
            lifetime,
            ingress,
        });
        Some(child)
    }

    pub(super) fn install_live_relay(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        compiled: CompiledLiveRelay,
    ) -> bool {
        let Some(source) = self
            .network_fabric_source(compiled.input.destination)
            .and_then(|source| self.fabric_sources.get_mut(source))
        else {
            return false;
        };
        let FabricIngress::Network {
            children, relays, ..
        } = &mut source.ingress
        else {
            return false;
        };
        if self
            .tracks
            .get(source.track)
            .is_none_or(|track| track.wan_transit != Some(compiled.input.destination))
            || !children
                .iter()
                .any(|child| child.spec == compiled.input && child.lifetime.is_live())
            || compiled.input.ingress.association == compiled.next.peer
        {
            return false;
        }
        relays.install(now, compiled)
    }

    pub(super) fn apply_relay_demand(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        route: &CompiledLiveRelay,
        update: pulsebeam_fabric::media::target_demand::VersionedUpdate,
    ) -> bool {
        let Some(source) = self
            .network_fabric_source(route.input.destination)
            .and_then(|source| self.fabric_sources.get_mut(source))
        else {
            return false;
        };
        let FabricIngress::Network {
            children, relays, ..
        } = &mut source.ingress
        else {
            return false;
        };
        children
            .iter()
            .any(|child| child.spec == route.input && child.lifetime.is_live())
            && relays.apply_demand(now, route, update)
    }

    pub(super) fn retire_live_relay(&mut self, relay: &CompiledLiveRelay) -> bool {
        if relay.tx.is_live() {
            return false;
        }
        if let Some(source) = self.network_fabric_source(relay.input.destination)
            && let Some(bound) = self.fabric_sources.get_mut(source)
            && let FabricIngress::Network { relays, .. } = &mut bound.ingress
        {
            relays.retire(relay);
        }
        true
    }

    fn network_repair_target(
        &self,
        address: NodeRouteAddress,
        ingress: pulsebeam_link::FabricIngress,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<(
        crate::link::routing::repair::RepairChild,
        FabricLocalBranch,
        ParticipantHandle,
    )> {
        let source = self.network_fabric_source(address)?;
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Network {
            children, repairs, ..
        } = &bound.ingress
        else {
            return None;
        };
        let repair = repairs.iter().find(|repair| {
            repair.child.destination == address && repair.child.route.ingress == ingress
        })?;
        repair.parent_at(children, now)?;
        bound.fanout.read().pending_repair_until(
            now,
            repair.target,
            repair.child.demand.request,
        )?;
        Some((
            repair.child,
            FabricLocalBranch::for_repair(source, repair.target),
            self.subscribers.participant(repair.target.destination)?,
        ))
    }

    fn offer_network_repair(
        &mut self,
        child: crate::link::routing::repair::RepairChild,
        now: pulsebeam_runtime::time::Instant,
        packet: OwnedPacket,
    ) -> bool {
        use pulsebeam_fabric::media::fanout::RepairQueue;
        if packet.header().sequence != child.demand.wire_sequence() {
            return false;
        }
        let Some(source) = self.network_fabric_source(child.destination) else {
            return false;
        };
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Network {
            children, repairs, ..
        } = &mut bound.ingress
        else {
            return false;
        };
        let Some(repair) = repairs.iter_mut().find(|repair| repair.child == child) else {
            return false;
        };
        let Some(parent) = repair.parent_at(children, now) else {
            return false;
        };
        let demand = child.demand;
        let Some(current) = repair.ingress.claim(
            child.route.ingress,
            demand.request.fragment,
            demand.sequence,
            now,
        ) else {
            return bound
                .fanout
                .write()
                .repair_is_queued(repair.target, demand.request);
        };
        if current != demand {
            repair.ingress.release(child.route, current, now);
            return false;
        }
        let queued =
            bound
                .fanout
                .write()
                .enqueue_network_repair(now, repair.target, demand, packet, parent);
        if queued != RepairQueue::Queued {
            repair.ingress.release(child.route, demand, now);
        }
        queued != RepairQueue::Unavailable
    }

    pub(super) fn install_media_repair_child(
        &mut self,
        child: crate::link::routing::repair::MediaRepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        let Some(source) = self
            .network_fabric_source(child.parent.destination)
            .and_then(|source| self.fabric_sources.get_mut(source))
        else {
            return false;
        };
        let FabricIngress::Network {
            children,
            media_repairs,
            members,
            wan_transit,
            ..
        } = &mut source.ingress
        else {
            return false;
        };
        if !child.valid()
            || source.fanout.read().has_media_position(child.position)
            || !lifetime.is_live()
            || now >= child.expires
            || (members.is_empty() && *wan_transit != Some(child.parent.destination))
            || !children
                .iter()
                .any(|parent| parent.spec == child.parent && parent.lifetime.is_live())
        {
            return false;
        }
        media_repairs.retain(|repair| {
            now < repair.child.expires
                && repair.lifetime.is_live()
                && children
                    .iter()
                    .any(|parent| parent.spec == repair.child.parent && parent.lifetime.is_live())
        });
        if media_repairs.len() >= 32
            || media_repairs
                .iter()
                .any(|repair| repair.child.ingress() == child.ingress())
        {
            return false;
        }
        media_repairs.push(NetworkMediaRepair { child, lifetime });
        true
    }

    fn take_media_repair(
        &mut self,
        address: NodeRouteAddress,
        ingress: pulsebeam_link::FabricIngress,
        image: NetworkPacket,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<(pulsebeam_link::FabricIngress, NetworkPacket)> {
        let NetworkPacket {
            window,
            position,
            packet,
            ..
        } = image;
        let source = self.network_fabric_source(address)?;
        let FabricIngress::Network {
            children,
            media_repairs,
            ..
        } = &mut self.fabric_sources.get_mut(source)?.ingress
        else {
            return None;
        };
        let index = media_repairs.iter().position(|repair| {
            repair.child.ingress() == ingress
                && repair.child.parent.destination == address
                && repair.child.window == window
                && repair.child.position == position
                && now < repair.child.expires
                && repair.lifetime.is_live()
                && children
                    .iter()
                    .any(|parent| parent.spec == repair.child.parent && parent.lifetime.is_live())
        })?;
        let repair = media_repairs.swap_remove(index);
        let parent = repair.child.parent;
        Some((
            parent.ingress,
            NetworkPacket {
                window: parent.window?,
                position,
                packet,
                capture: None,
                omitted: None,
            },
        ))
    }

    fn observe_network_media_position(
        &mut self,
        address: NodeRouteAddress,
        ingress: pulsebeam_link::FabricIngress,
        position: u64,
        omitted: Option<pulsebeam_core::fabric::wan::OmissionRun>,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::link::routing::repair::MediaInterest> {
        let source = self.network_fabric_source(address)?;
        let bound = self.fabric_sources.get_mut(source)?;
        let FabricIngress::Network { children, .. } = &mut bound.ingress else {
            return None;
        };
        let path = children.iter_mut().find(|child| {
            child.spec.destination == address
                && child.spec.ingress == ingress
                && child.lifetime.is_live()
        })?;
        let (position, expires) = path.media_gaps.observe(
            position,
            omitted.and_then(|run| run.positions(position)),
            now,
            crate::link::routing::repair::MAX_REPAIR_LIFETIME,
            |candidate| bound.fanout.read().has_media_position(candidate),
        )?;
        Some(crate::link::routing::repair::MediaInterest {
            parent: path.spec,
            branch: path.ingress,
            position,
            expires,
        })
    }

    pub(super) fn offer_live_network(
        &mut self,
        address: NodeRouteAddress,
        ingress: pulsebeam_link::FabricIngress,
        now: pulsebeam_runtime::time::Instant,
        arrival: pulsebeam_runtime::time::Instant,
        image: NetworkPacket,
    ) -> Result<Offers, Rejection> {
        let source = self
            .network_fabric_source(address)
            .ok_or(Rejection::Binding)?;
        let bound = self
            .fabric_sources
            .get_mut(source)
            .ok_or(Rejection::Binding)?;
        let FabricIngress::Network {
            children,
            members,
            wan_transit,
            repairs,
            media_repairs,
            relays,
            ..
        } = &mut bound.ingress
        else {
            return Err(Rejection::Binding);
        };
        let child = children
            .iter()
            .find(|child| {
                child.spec.destination == address
                    && child.spec.ingress == ingress
                    && child.lifetime.is_live()
            })
            .ok_or(Rejection::Binding)?;
        let input = child.spec;
        if members.is_empty() && !(*wan_transit == Some(address) && input.window.is_some()) {
            return Err(Rejection::Binding);
        }
        let NetworkPacket {
            window,
            position,
            packet,
            capture,
            omitted,
        } = image;
        if input.window != Some(window) || !window.contains(position) {
            return Err(Rejection::Binding);
        }
        let hops = packet.remaining_hops();
        let admission = bound.fanout.write().publish_network(
            now,
            NetworkOffer {
                arrival,
                position,
                ingress: child.ingress,
                packet,
                omitted,
            },
            #[cfg(feature = "sim")]
            Some(crate::sim_metrics::wan_repair::dd_cursor_before_first_offer),
            #[cfg(not(feature = "sim"))]
            None,
        );
        let (sequence, mut report) = match admission {
            Ok(admitted) => admitted,
            Err(error) => {
                if error == Rejection::Conflict {
                    for child in children {
                        child.lifetime.fence();
                    }
                    repairs.clear();
                    media_repairs.clear();
                }
                return Err(error);
            }
        };
        if let Some(capture) = capture {
            bound
                .fanout
                .write()
                .attach_network_capture(sequence, child.ingress, arrival, capture);
        }
        media_repairs.retain(|repair| {
            repair.child.position != sequence
                && now < repair.child.expires
                && repair.lifetime.is_live()
        });
        for repair in repairs.iter() {
            if repair.child.demand.sequence == sequence && repair.parent_at(children, now).is_some()
            {
                bound.fanout.write().claim_live_repair(
                    now,
                    repair.target,
                    repair.child.demand.request,
                    sequence,
                );
            }
        }
        if hops != 0
            && let Some(frozen) = bound.fanout.read().transit(sequence, hops)
        {
            relays.offer(now, input, frozen, &mut report, || {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_routing_counter("fabric_wan_relay_projected_runs");
            });
        }
        Ok(report)
    }

    pub(super) fn prepare_link_route(
        &mut self,
        target: LinkRouteSpec,
        transit: Option<crate::route::publication::PublicationSource>,
        now: Instant,
    ) {
        if let Some(source) = transit {
            if target.publication != source.publication {
                return;
            }
            let Some(track) = self.install_track_for(source.publication, source.publisher, None)
            else {
                return;
            };
            self.routes.open(target.attempt, track, now);
            if self.link_route_address(target).is_some() {
                self.update_transit_route(target.attempt, source, true);
            } else {
                self.release_unheld_remote_track(track);
            }
        } else if let Some(track) = self.track_handle(target.publication) {
            self.routes.open(target.attempt, track, now);
        }
    }

    pub(super) fn link_route_installed(&self, target: LinkRouteSpec) -> Option<InstalledLinkRoute> {
        let address = self.link_route_address(target)?;
        let endpoint = self.wan_receive.as_ref()?.endpoint(address)?;
        Some(InstalledLinkRoute {
            target,
            address,
            endpoint,
        })
    }

    fn link_route_address(&self, target: LinkRouteSpec) -> Option<NodeRouteAddress> {
        let address = self.routes.address(target.attempt)?;
        let track = self.track_handle(target.publication)?;
        (self.routes.resolve(address) == Some(track)).then_some(address)
    }

    pub(super) fn confirm_link_route_drain(
        &mut self,
        target: LinkRouteAttempt,
        drain: Option<RouteDrain>,
        now: Instant,
    ) -> bool {
        self.routes.address(target).is_none()
            && drain.is_none_or(|drain| self.routes.finish_withdrawal(drain, now))
    }

    #[cfg(test)]
    pub(super) fn fixture_receive_routes(&self) -> &ReceiveRoutes {
        &self.routes
    }

    pub(super) fn withdraw_link_route(
        &mut self,
        attempt: LinkRouteAttempt,
        changed: impl FnMut(crate::entity::PublicationKey, &[ParticipantHandle]),
    ) -> Option<RouteDrain> {
        let (target, drain) = self.routes.withdraw(attempt)?;
        self.withdraw_network_route(target, drain.address(), changed);
        Some(drain)
    }

    fn withdraw_network_route(
        &mut self,
        target: TrackHandle,
        address: NodeRouteAddress,
        mut changed: impl FnMut(crate::entity::PublicationKey, &[ParticipantHandle]),
    ) {
        if self
            .tracks
            .get(target)
            .is_some_and(|track| track.wan_transit == Some(address))
        {
            self.set_transit_route(target, None);
        }
        let Some(bound) = self
            .network_source_for_track(target)
            .and_then(|source| self.fabric_sources.get_mut(source))
        else {
            return;
        };
        let FabricIngress::Network {
            children,
            repairs,
            media_repairs,
            relays,
            ..
        } = &mut bound.ingress
        else {
            return;
        };
        let before = children.len();
        children.retain(|child| child.spec.destination != address);
        repairs.retain(|repair| repair.child.destination != address);
        media_repairs.retain(|repair| repair.child.parent.destination != address);
        relays.retire_input(address, |tx| tx.cutoff().fence());
        if before != children.len()
            && let Some(track) = self.tracks.get(bound.track)
        {
            changed(track.id, &track.receivers);
        }
    }

    pub(super) fn local_fabric_publication(
        &self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) -> Option<crate::entity::PublicationKey> {
        let bound = self.fabric_sources.get(source)?;
        if bound.ingress.owner() != FabricOwner::Local(publisher) {
            return None;
        }
        self.publication_id(bound.track)
    }

    pub(super) fn rtc_publisher_authority(
        &self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) -> Option<&crate::participant::media_authority::MediaAuthority> {
        let bound = self.fabric_sources.get(source)?;
        if bound.ingress.owner() != FabricOwner::Local(publisher) {
            return None;
        }
        bound.rtc_publisher.as_ref()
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
        let Some(retired) = self.fabric_sources.remove(source) else {
            return false;
        };
        if let Some(track) = self.tracks.get_mut(retired.track) {
            track.remove_fabric(source);
        }
        true
    }

    pub(crate) fn retire_fabric_participant(&mut self, participant: ParticipantHandle) {
        let subscribers = self.subscribers;
        let retired = subscribers.subscriber(participant);
        self.fabric_sources.retain(|key, source| {
            if source.ingress.owner() == FabricOwner::Local(participant) {
                if let Some(track) = self.tracks.get_mut(source.track) {
                    track.remove_fabric(key);
                }
                return false;
            }
            source
                .ingress
                .retain_members(subscribers, |destination| destination != participant);
            source
                .fanout
                .write()
                .retain_destinations(|destination| destination != retired);
            true
        });
    }

    pub(super) fn reconcile_fabric_receivers(&mut self, track: TrackHandle) {
        let Some(track) = self.tracks.get(track) else {
            return;
        };
        for &key in track.media.sources() {
            let Some(source) = self.fabric_sources.get_mut(key) else {
                continue;
            };
            let still_authorized = |destination| track.receivers.contains(&destination);
            let subscribers = self.subscribers;
            source.ingress.retain_members(subscribers, still_authorized);
            source.fanout.write().retain_destinations(|subscriber| {
                subscribers
                    .participant(subscriber)
                    .is_none_or(still_authorized)
            });
            if let FabricIngress::Network {
                members, emission, ..
            } = &mut source.ingress
            {
                for &member in &track.receivers {
                    if !members.contains(&member)
                        && source
                            .fanout
                            .write()
                            .install_branch(subscribers.subscriber(member), *emission)
                            .is_some()
                    {
                        members.push(member);
                    }
                }
                source
                    .fanout
                    .write()
                    .bind_ready_port(subscribers.0, &self.ready_sources, key);
            }
        }
    }

    pub(super) fn update_transit_route(
        &mut self,
        attempt: crate::route::LinkRouteAttempt,
        source: crate::route::publication::PublicationSource,
        enabled: bool,
    ) {
        let Some(address) = self.routes.address(attempt) else {
            return;
        };
        let Some(target) = self.routes.resolve(address) else {
            return;
        };
        let Some(track) = self.tracks.get(target) else {
            return;
        };
        if track.origin.is_some()
            || track.publisher != source.publisher
            || track.id != source.publication
            || (!enabled && track.wan_transit != Some(address))
        {
            return;
        }
        self.set_transit_route(target, enabled.then_some(address));
    }

    fn set_transit_route(&mut self, target: TrackHandle, route: Option<NodeRouteAddress>) {
        let Some(track) = self.tracks.get_mut(target) else {
            return;
        };
        if track.wan_transit == route {
            return;
        }
        let retired = std::mem::replace(&mut track.wan_transit, route);
        if let Some(source) = track
            .media
            .fabric()
            .and_then(|key| self.fabric_sources.get_mut(key))
            && let FabricIngress::Network {
                wan_transit,
                members,
                children,
                repairs,
                relays,
                ..
            } = &mut source.ingress
        {
            if let Some(address) = retired {
                relays.retire_input(address, |tx| tx.cutoff().fence());
            }
            *wan_transit = route;
            if route.is_none() && members.is_empty() {
                for child in children {
                    child.lifetime.fence();
                }
                repairs.clear();
            }
        }
        if route.is_none() {
            self.release_unheld_remote_track(target);
        }
    }

    pub(super) fn fabric_sequence_anchor(
        &self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::route::publication::PublisherPosition> {
        let source = self.fabric_sources.get(source)?;
        let sequence = source.fanout.read().live_sequence_anchor(now)?;
        let timing = source.publisher_timing.and_then(|(position, at, timing)| {
            (position == sequence
                && now.checked_duration_since(at)?
                    < crate::link::routing::repair::MAX_REPAIR_LIFETIME)
                .then_some(timing)
        });
        let ladder = source
            .spatial_monitor
            .as_ref()
            .and_then(|monitor| monitor.measured_ladder());
        Some(crate::route::publication::PublisherPosition {
            sequence,
            timing,
            ladder,
        })
    }

    pub(super) fn fabric_emission(&self, source: FabricSourceHandle) -> Option<Emission> {
        Some(self.fabric_sources.get(source)?.fanout.read().emission())
    }

    pub(super) fn fabric_source_for_track(&self, track: TrackHandle) -> Option<FabricSourceHandle> {
        self.tracks.get(track)?.media.fabric()
    }

    fn fabric_source_for_incarnation(
        &self,
        publication: crate::entity::PublicationKey,
        incarnation: NonZeroU64,
    ) -> Option<FabricSourceHandle> {
        self.tracks
            .get(self.track_handle(publication)?)?
            .media
            .sources()
            .iter()
            .copied()
            .find(|&source| self.fabric_incarnation(source) == Some(incarnation))
    }

    pub(super) fn fabric_dd_source(
        &self,
        source: FabricSourceHandle,
    ) -> Option<(
        TrackHandle,
        crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
    )> {
        let source = self.fabric_sources.get(source)?;
        source
            .fanout
            .read()
            .emission()
            .selects_dd_encoding()
            .then_some((source.track, source.encoding?))
    }

    pub(super) fn fabric_branch_video_source(
        &self,
        branch: FabricLocalBranch,
    ) -> Option<(
        TrackHandle,
        Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
    )> {
        let source = self.fabric_sources.get(branch.source)?;
        if let Some((track, encoding)) = self.fabric_dd_source(branch.source) {
            return Some((track, Some(encoding)));
        }
        (source.fanout.read().branch_target(branch.branch).is_some()
            && self.can_project_network_vp9(branch.source))
        .then_some((source.track, None))
    }

    pub(super) fn sample_viewer_projection(
        &self,
        child: LiveNetworkChild,
        mut viewer: impl FnMut(
            ParticipantHandle,
            FabricLocalBranch,
        )
            -> pulsebeam_fabric::media::fanout::ViewerDemand<FabricLocalBranch>,
    ) -> Option<pulsebeam_fabric::media::target_demand::Projection> {
        use pulsebeam_fabric::media::{fanout::ViewerDemand, target_demand::Projection};
        let Some(handle) = self.network_fabric_source(child.destination) else {
            return Some(Projection::Whole);
        };
        let Some(source) = self.fabric_sources.get(handle) else {
            return Some(Projection::Whole);
        };
        let FabricIngress::Network {
            children,
            wan_transit,
            ..
        } = &source.ingress
        else {
            return Some(Projection::Whole);
        };
        if wan_transit.is_some()
            || !children
                .iter()
                .any(|path| path.spec == child && path.lifetime.is_live())
        {
            return Some(Projection::Whole);
        }
        source
            .fanout
            .read()
            .viewer_projection(|subscriber, branch| {
                let Some(destination) = self.subscribers.participant(subscriber) else {
                    return ViewerDemand::Unauthorized;
                };
                let current = FabricLocalBranch {
                    source: handle,
                    branch,
                };
                match viewer(destination, current) {
                    ViewerDemand::Unauthorized => ViewerDemand::Unauthorized,
                    ViewerDemand::Staged {
                        replacement,
                        allowed_targets,
                    } if replacement.source == handle => ViewerDemand::Staged {
                        replacement: replacement.branch,
                        allowed_targets,
                    },
                    ViewerDemand::Include | ViewerDemand::Staged { .. } => ViewerDemand::Include,
                }
            })
    }

    pub(super) fn can_project_network_vp9(&self, source: FabricSourceHandle) -> bool {
        self.is_windowed_network_fabric_source(source)
            && self.fabric_emission(source).is_some_and(|emission| {
                emission.profile() == pulsebeam_core::fabric::Profile::Vp9
                    && emission.carries_video_dd()
            })
    }

    pub(super) fn restage_network_vp9_branch(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        previous: FabricLocalBranch,
        destination: ParticipantHandle,
        target: pulsebeam_core::dd::evidence::DecodeTarget,
    ) -> Option<FabricLocalBranch> {
        let bound = self.fabric_sources.get_mut(previous.source)?;
        let FabricIngress::Network {
            members, children, ..
        } = &bound.ingress
        else {
            return None;
        };
        if !self
            .tracks
            .get(bound.track)?
            .receivers
            .contains(&destination)
            || !members.contains(&destination)
        {
            return None;
        }
        let mut fanout = bound.fanout.write();
        let branch = fanout.restage_wan_vp9_branch(
            now,
            previous.branch,
            self.subscribers.subscriber(destination),
            target,
            |ingress| {
                children.iter().any(|child| {
                    child.ingress == ingress
                        && child.spec.window.is_some()
                        && child.lifetime.is_live()
                })
            },
        )?;
        fanout.bind_ready_port(self.subscribers.0, &self.ready_sources, previous.source);
        Some(FabricLocalBranch {
            source: previous.source,
            branch,
        })
    }

    pub(super) fn network_vp9_downshift_positions(
        &self,
        previous: FabricLocalBranch,
        next: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> Option<Vec<u64>> {
        if previous.source != next.source || !self.can_project_network_vp9(next.source) {
            return None;
        }
        self.fabric_sources
            .get(next.source)?
            .fanout
            .read()
            .wan_vp9_downshift_positions(
                (previous.branch, next.branch),
                self.subscribers.subscriber(destination),
            )
    }

    pub(super) fn stage_network_vp9_downshift(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        previous: FabricLocalBranch,
        next: FabricLocalBranch,
        destination: ParticipantHandle,
        forwarded: impl Fn(u64) -> bool,
    ) {
        if previous.source != next.source || !self.can_project_network_vp9(next.source) {
            return;
        }
        if let Some(bound) = self.fabric_sources.get_mut(next.source)
            && let FabricIngress::Network { children, .. } = &bound.ingress
        {
            bound.fanout.write().stage_wan_vp9_downshift(
                now,
                (previous.branch, next.branch),
                self.subscribers.subscriber(destination),
                forwarded,
                |ingress| {
                    children.iter().any(|child| {
                        child.ingress == ingress
                            && child.spec.window.is_some()
                            && child.lifetime.is_live()
                    })
                },
            );
        }
    }

    pub(super) fn retire_unbound_network_video_branch(
        &mut self,
        source: FabricSourceHandle,
        destination: ParticipantHandle,
    ) {
        if let Some(source) = self.fabric_sources.get_mut(source) {
            let mut fanout = source.fanout.write();
            if let Some(branch) =
                fanout.branch_for_target(self.subscribers.subscriber(destination), None)
            {
                fanout.retire_branch(branch);
            }
        }
    }

    pub(super) fn fabric_source_for_encoding(
        &self,
        track: TrackHandle,
        selector: crate::track::SourceEncoding,
    ) -> Option<FabricSourceHandle> {
        let mut sources = self
            .tracks
            .get(track)?
            .media
            .sources()
            .iter()
            .copied()
            .filter(|handle| {
                self.fabric_sources
                    .get(*handle)
                    .and_then(|source| source.encoding)
                    .is_some_and(|encoding| selector.matches(encoding.primary, encoding.rid))
            });
        let source = sources.next()?;
        sources.next().is_none().then_some(source)
    }

    pub(super) fn fabric_branch_target(&self, branch: FabricLocalBranch) -> Option<u8> {
        Some(
            self.fabric_sources
                .get(branch.source)?
                .fanout
                .read()
                .branch_target(branch.branch)?
                .index(),
        )
    }

    pub(super) fn fabric_branch_has_pending(
        &self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> bool {
        self.fabric_sources
            .get(branch.source)
            .is_some_and(|source| {
                source
                    .fanout
                    .read()
                    .branch_has_pending(branch.branch, self.subscribers.subscriber(destination))
            })
    }

    pub(super) fn pop_fabric_live_readiness(
        &mut self,
        source: FabricSourceHandle,
    ) -> Option<(FabricLocalBranch, ParticipantHandle)> {
        let mut fanout = self.fabric_sources.get_mut(source)?.fanout.write();
        let (branch, subscriber) = fanout.pop_live_readiness(self.subscribers.0)?;
        let destination = self.subscribers.participant(subscriber)?;
        Some((FabricLocalBranch { source, branch }, destination))
    }

    pub(super) fn retire_fabric_branch(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
    ) {
        if let Some(source) = self.fabric_sources.get_mut(branch.source) {
            let mut fanout = source.fanout.write();
            if fanout.authorizes(branch.branch, self.subscribers.subscriber(destination)) {
                fanout.retire_branch(branch.branch);
            }
        }
    }

    pub(crate) fn install_fabric_branch(
        &mut self,
        track: TrackHandle,
        source: FabricSourceHandle,
        destination: ParticipantHandle,
        receiver: Emission,
        target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    ) -> Option<FabricLocalBranch> {
        let bound = self.fabric_sources.get_mut(source)?;
        if bound.track != track
            || !self.tracks.get(track)?.receivers.contains(&destination)
            || matches!(&bound.ingress, FabricIngress::Shard { members, .. } | FabricIngress::Network { members, .. } if !members.contains(&destination))
        {
            return None;
        }
        let destination = self.subscribers.subscriber(destination);
        let mut fanout = bound.fanout.write();
        let branch = match target {
            Some(target) => fanout.install_filtered_branch(destination, receiver, target),
            None => fanout.install_branch(destination, receiver),
        }?;
        fanout.bind_ready_port(destination.space(), &self.ready_sources, source);
        if matches!(
            bound.ingress,
            FabricIngress::Shard {
                feedback: Some(_),
                ..
            }
        ) {
            fanout.enable_worker_refresh(destination.space());
        }
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_counter("fabric_reader_install");
        Some(FabricLocalBranch { source, branch })
    }

    pub(super) fn install_publisher_send(
        &mut self,
        source: FabricSourceHandle,
        route: CompiledPublisherSend,
        lifetime: pulsebeam_link::BindingCutoff,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        if route.shard != self.shard_id
            || now >= route.tx.expires()
            || !route.tx.is_live()
            || !lifetime.is_live()
        {
            return false;
        }
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Publisher {
            incarnation,
            publisher_sends,
            ..
        } = &mut bound.ingress
        else {
            return false;
        };
        if *incarnation != route.publisher.incarnation
            || self.tracks.get(bound.track).map(|track| track.id)
                != Some(route.publisher.publication)
            || bound.fanout.read().emission() != route.publisher.emission
        {
            return false;
        }
        publisher_sends.retain(|hop| hop.route.tx.is_live() && now < hop.route.tx.expires());
        if !lifetime.is_live() {
            return false;
        }
        if let Some(hop) = publisher_sends
            .iter_mut()
            .find(|hop| hop.route.next == route.next)
        {
            if hop.route.tx != route.tx {
                return false;
            }
            hop.route = route;
        } else if publisher_sends.len() < MAX_BRANCHES {
            publisher_sends.push(PublisherHop {
                route,
                lifetime,
                admissions: LiveAdmissions::default(),
                demand: pulsebeam_fabric::media::target_demand::Demand::default(),
                projection: crate::link::routing::relay::SendProjection::default(),
                base_projection: crate::link::routing::relay::BaseProjection::default(),
            });
        } else {
            return false;
        }
        true
    }

    pub(super) fn apply_publisher_demand(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        source: FabricSourceHandle,
        route: &CompiledPublisherSend,
        update: pulsebeam_fabric::media::target_demand::VersionedUpdate,
    ) -> bool {
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Publisher {
            publisher_sends, ..
        } = &mut bound.ingress
        else {
            return false;
        };
        publisher_sends
            .iter_mut()
            .find(|hop| {
                hop.route.matches(route) && hop.lifetime.is_live() && hop.route.tx.is_live()
            })
            .is_some_and(|hop| {
                hop.demand.apply(
                    now,
                    hop.route.tx.expires(),
                    update.generation,
                    update.update,
                )
            })
    }

    pub(super) fn retire_publisher_send(&mut self, route: &CompiledPublisherSend) -> bool {
        if route.shard != self.shard_id || route.tx.is_live() {
            return false;
        }
        if let Some(source) = self
            .track_handle(route.publisher.publication)
            .and_then(|track| self.fabric_source_for_track(track))
            && let Some(bound) = self.fabric_sources.get_mut(source)
            && let FabricIngress::Publisher {
                publisher_sends, ..
            } = &mut bound.ingress
        {
            publisher_sends.retain(|hop| hop.route.tx != route.tx);
        }
        true
    }

    pub(super) fn next_endpoint_deadline(&self) -> Option<pulsebeam_runtime::time::Instant> {
        self.fabric_sources
            .values()
            .filter_map(|bound| {
                let data_expiry = match &bound.ingress {
                    FabricIngress::Publisher {
                        data: Some(data), ..
                    } => data.expiry(),
                    _ => None,
                };
                data_expiry
                    .into_iter()
                    .chain(
                        bound
                            .spatial_monitor
                            .as_ref()
                            .and_then(|monitor| monitor.deadline()),
                    )
                    .min()
            })
            .min()
    }

    pub(super) fn poll_endpoints(&mut self, now: pulsebeam_runtime::time::Instant) {
        for bound in self.fabric_sources.values_mut() {
            if let Some(monitor) = bound.spatial_monitor.as_mut() {
                monitor.poll(now);
            }
            if let FabricIngress::Publisher {
                data: Some(data), ..
            } = &mut bound.ingress
            {
                data.expire(&mut bound.fanout.write(), now);
            }
        }
    }

    pub(super) fn bind_data_publisher(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        binding: crate::participant::data_fabric::InstalledBinding,
        clock: Option<pulsebeam_proto::data_record::Clock<'_>>,
    ) -> bool {
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Publisher {
            participant, data, ..
        } = &mut bound.ingress
        else {
            return false;
        };
        if *participant != publisher
            || data.is_some()
            || bound.fanout.read().emission().profile() != pulsebeam_core::fabric::Profile::Data
        {
            return false;
        }
        *data = crate::participant::data_fabric::PublisherSource::new(source, binding, clock)
            .map(DataPublisher::Rtc)
            .map(Box::new);
        data.is_some()
    }

    pub(super) fn attach_quic_spatial_monitor(
        &mut self,
        source: FabricSourceHandle,
        track: &crate::track::Track,
    ) {
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return;
        };
        if self
            .tracks
            .get(bound.track)
            .is_some_and(|local| local.id == track.id())
            && bound.quic_media.is_some()
            && bound.fanout.read().emission().profile() == pulsebeam_core::fabric::Profile::Vp9
            && bound.fanout.read().emission().carries_video_dd()
            && bound.spatial_monitor.is_none()
        {
            bound.spatial_monitor = crate::track::FabricVideoMonitor::new(track).map(Box::new);
        }
    }

    pub(super) fn set_quic_media_binding(
        &mut self,
        source: FabricSourceHandle,
        association: NonZeroU64,
        enabled: bool,
    ) -> bool {
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let binding = bound.quic_media.get_or_insert_with(|| NativeMediaBinding {
            association,
            generation: None,
        });
        if binding.association != association {
            return false;
        }
        if enabled {
            binding.generation.get_or_insert_with(Default::default);
        } else {
            binding.generation = None;
        }
        if !enabled && let Some(monitor) = bound.spatial_monitor.as_mut() {
            monitor.reset();
        }
        true
    }

    pub(super) fn quic_media_association(
        &self,
        source: FabricSourceHandle,
        owner: ParticipantHandle,
    ) -> Option<NonZeroU64> {
        self.quic_media_authority(source, owner)
            .map(|(association, _)| association)
    }

    pub(super) fn quic_media_authority(
        &self,
        source: FabricSourceHandle,
        owner: ParticipantHandle,
    ) -> Option<(
        NonZeroU64,
        &crate::participant::media_authority::MediaAuthority,
    )> {
        let bound = self.fabric_sources.get(source)?;
        if bound.ingress.owner() != FabricOwner::Local(owner) {
            return None;
        }
        let binding = bound.quic_media.as_ref()?;
        Some((binding.association, &binding.generation.as_ref()?.authority))
    }

    pub(super) fn quic_data_association(
        &self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) -> Option<NonZeroU64> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Publisher {
            participant, data, ..
        } = &bound.ingress
        else {
            return None;
        };
        if *participant != publisher {
            return None;
        }
        let DataPublisher::Quic(data) = data.as_deref()? else {
            return None;
        };
        data.sequence_anchor().map(|_| data.association())
    }

    pub(super) fn bind_quic_data_publisher(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        installation: crate::participant::data_fabric::QuicInstallation,
        clock: Option<pulsebeam_proto::data_record::Clock<'_>>,
    ) -> bool {
        use crate::participant::data_fabric::PublisherSource;
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Publisher {
            participant,
            incarnation,
            data,
            ..
        } = &mut bound.ingress
        else {
            return false;
        };
        if *participant != publisher
            || data.is_some()
            || bound.fanout.read().emission().profile() != pulsebeam_core::fabric::Profile::Data
        {
            return false;
        }
        let endpoint = pulsebeam_proto::data_control::PublisherBinding {
            source: *incarnation,
        };
        *data = Some(Box::new(DataPublisher::Quic(
            PublisherSource::installed_quic(source, installation, endpoint, clock),
        )));
        true
    }

    pub(super) fn admit_quic_data(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        installation: crate::participant::data_fabric::QuicInstallation,
        input: crate::participant::data_fabric::QuicDataInput<'_>,
        now: pulsebeam_runtime::time::Instant,
        time: crate::participant::data_fabric::DataTime,
    ) -> Result<
        crate::participant::event::FabricDataPosition<
            crate::participant::data_fabric::QuicInstallation,
        >,
        crate::participant::data_fabric::Error,
    > {
        use crate::participant::data_fabric::Error;
        let bound = self.fabric_sources.get_mut(source).ok_or(Error::Fenced)?;
        let FabricIngress::Publisher {
            participant, data, ..
        } = &mut bound.ingress
        else {
            return Err(Error::Fenced);
        };
        let Some(DataPublisher::Quic(data)) = data.as_deref_mut() else {
            return Err(Error::Fenced);
        };
        if *participant != publisher || !data.matches(installation) {
            return Err(Error::Fenced);
        }
        data.publish_quic(&mut bound.fanout.write(), input, now, time)
    }

    pub(super) fn data_publisher(
        &self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> Option<(
        &crate::participant::data_fabric::PublisherSource,
        Ref<'_, SourceFanout>,
    )> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Publisher {
            participant, data, ..
        } = &bound.ingress
        else {
            return None;
        };
        let DataPublisher::Rtc(data) = data.as_deref()? else {
            return None;
        };
        (*participant == publisher && data.matches(installation))
            .then(|| (data, bound.fanout.read()))
    }

    pub(super) fn rtc_data_sequence(
        &self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) -> Option<u64> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Publisher {
            participant, data, ..
        } = &bound.ingress
        else {
            return None;
        };
        match data.as_deref()? {
            DataPublisher::Rtc(data) if *participant == publisher => data.sequence_anchor(),
            _ => None,
        }
    }

    pub(super) fn data_publisher_mut(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> Option<(
        &mut crate::participant::data_fabric::PublisherSource,
        RefMut<'_, SourceFanout>,
    )> {
        let bound = self.fabric_sources.get_mut(source)?;
        let FabricIngress::Publisher {
            participant, data, ..
        } = &mut bound.ingress
        else {
            return None;
        };
        let DataPublisher::Rtc(data) = data.as_deref_mut()? else {
            return None;
        };
        (*participant == publisher && data.matches(installation))
            .then(|| (data, bound.fanout.write()))
    }

    pub(super) fn offer_fabric_data(
        &mut self,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        publication: &crate::participant::event::FabricDataPosition,
    ) -> Result<Offers, Rejection> {
        self.offer_installed_data(publisher, now, publication, |source, installation| {
            matches!(source, DataPublisher::Rtc(data) if data.matches(installation) && data.sequence_anchor().is_some())
        })
    }

    pub(super) fn offer_quic_fabric_data(
        &mut self,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        publication: &crate::participant::event::FabricDataPosition<
            crate::participant::data_fabric::QuicInstallation,
        >,
    ) -> Result<Offers, Rejection> {
        self.offer_installed_data(publisher, now, publication, |source, installation| {
            matches!(source, DataPublisher::Quic(data) if data.matches(installation) && data.sequence_anchor().is_some())
        })
    }

    fn offer_installed_data<I: Copy>(
        &mut self,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        publication: &crate::participant::event::FabricDataPosition<I>,
        matches_live: impl FnOnce(&DataPublisher, I) -> bool,
    ) -> Result<Offers, Rejection> {
        let bound = self
            .fabric_sources
            .get_mut(publication.source)
            .ok_or(Rejection::Binding)?;
        let FabricIngress::Publisher {
            participant,
            data: Some(data),
            ..
        } = &bound.ingress
        else {
            return Err(Rejection::Binding);
        };
        if *participant != publisher || !matches_live(data, publication.installation) {
            return Err(Rejection::Binding);
        }
        let sequence = publication.sequence;
        let hops = bound
            .fanout
            .read()
            .endpoint_data(sequence)
            .ok_or(Rejection::Stale)?
            .remaining_hops();
        let ordered = publication.reliable.map(|admission| admission.unit);
        let mut report =
            bound
                .fanout
                .write()
                .offer_retained_data(now, publication.arrival, sequence)?;
        Self::forward_publisher_branches(bound, now, sequence, hops, ordered, &mut report);
        Ok(report)
    }

    pub(super) fn bind_fabric_media_identity(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        identity: pulsebeam_core::fabric::media_source::MediaIdentity,
        reference: Option<(
            pulsebeam_runtime::time::Instant,
            crate::clock::reference::Estimate,
        )>,
        attachment: crate::participant::effect::AttachedRtpIngress,
    ) -> bool {
        use pulsebeam_clock::time::{Binding, ClockRate, DomainId, Generation};
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Publisher {
            participant,
            incarnation,
            ..
        } = bound.ingress
        else {
            return false;
        };
        if participant != publisher
            || bound.rtc_publisher.is_some()
            || !bound.fanout.write().bind_media_identity(identity)
        {
            return false;
        }
        use pulsebeam_core::fabric::Profile;
        let rate = match bound.fanout.read().emission().profile() {
            Profile::Opus => ClockRate::OPUS,
            Profile::H264 | Profile::Av1 | Profile::Vp8 | Profile::Vp9 => ClockRate::VIDEO,
            Profile::Data => return false,
        };
        if let Some((now, reference)) = reference
            && let Ok(clock) = crate::rtp::publisher_clock::PublisherClock::admit(
                Binding {
                    domain: DomainId(incarnation.get()),
                    generation: Generation(0),
                },
                attachment.primary_ssrc,
                rate,
                now,
                &reference,
                attachment.sender_report,
            )
        {
            bound.publisher_clock = Some(Box::new(clock));
        }
        bound.rtc_publisher = attachment.authority;
        true
    }

    pub(super) fn observe_fabric_sender_report(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        report: pulsebeam_rtc::SenderReport,
    ) {
        if let Some(bound) = self.fabric_sources.get_mut(source)
            && bound.ingress.owner() == FabricOwner::Local(publisher)
            && let Some(clock) = bound.publisher_clock.as_mut()
        {
            let _ = clock.report(report, now);
        }
    }

    pub(super) fn offer_fabric_media(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        input: &crate::rtp::fabric_ingress::MediaIngress,
        reference: Option<&crate::clock::reference::Estimate>,
    ) -> Result<Offers, Rejection> {
        let bound = self
            .fabric_sources
            .get_mut(source)
            .ok_or(Rejection::Binding)?;
        let FabricIngress::Publisher {
            participant,
            publisher_sends,
            ..
        } = &bound.ingress
        else {
            return Err(Rejection::Binding);
        };
        if *participant != publisher
            || self
                .tracks
                .get(bound.track)
                .is_none_or(|track| !track.media.sources().contains(&source))
        {
            return Err(Rejection::Binding);
        }
        let peer_repair = publisher_sends
            .iter()
            .any(|hop| now < hop.route.tx.expires() && hop.route.tx.is_live());
        let clock = &mut bound.publisher_clock;
        let mut assigned = None;
        let Some((sequence, hops, mut report)) = input.publish(
            &mut bound.fanout.write(),
            now,
            peer_repair,
            |arrival, timestamp| {
                if let Some(clock) = clock {
                    clock.sync_host_reference(now, reference);
                    let sample = clock.assign_sample(0, timestamp, arrival, now);
                    assigned = Some(sample);
                    sample.timestamp
                } else {
                    // Standalone shard fixtures may omit the node clock.
                    // Never export an endpoint RTP coordinate as canonical.
                    0
                }
            },
        )?
        else {
            return Ok(Offers::default());
        };
        if let Some(sample) = assigned {
            if let Some(ntp) = sample.sender_ntp {
                bound
                    .fanout
                    .write()
                    .attach_sender_ntp(sequence, input.arrival.into(), ntp);
            }
            if bound.fanout.read().live_sequence_anchor(now) == Some(sequence) {
                bound.publisher_timing = sample
                    .projection
                    .map(|(at, projection)| (sequence, at, projection));
            }
        }
        if let Some(monitor) = bound.spatial_monitor.as_mut() {
            monitor.observe(now, &report);
        }
        Self::forward_publisher_branches(bound, now, sequence, hops, None, &mut report);
        Ok(report)
    }

    #[cfg(test)]
    pub(crate) fn offer_fabric(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        arrival: pulsebeam_runtime::time::Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) -> Result<Offers, Rejection> {
        let bound = self
            .fabric_sources
            .get_mut(source)
            .ok_or(Rejection::Binding)?;
        let FabricIngress::Publisher {
            participant,
            destinations,
            ..
        } = &bound.ingress
        else {
            return Err(Rejection::Binding);
        };
        if *participant != publisher {
            return Err(Rejection::Binding);
        }
        let ordered = if bound.reliable_installation.is_some() && !destinations.is_empty() {
            let identity = pulsebeam_proto::data_record::wire_identity(packet.payload())
                .map_err(|_| Rejection::Binding)?;
            Some(pulsebeam_fabric::media::fanout::DataExpectation {
                unit_seq: identity.unit_seq,
                fragment_count: identity.count,
            })
        } else {
            None
        };
        let hops = packet.remaining_hops();
        let mut report = bound
            .fanout
            .write()
            .publish(now, arrival, sequence, packet, None)?;
        Self::forward_publisher_branches(bound, now, sequence, hops, ordered, &mut report);
        Ok(report)
    }

    fn forward_publisher_branches(
        bound: &mut FabricSource,
        now: pulsebeam_runtime::time::Instant,
        sequence: u64,
        hops: u8,
        ordered: Option<pulsebeam_fabric::media::fanout::DataExpectation>,
        report: &mut Offers,
    ) {
        let FabricIngress::Publisher {
            destinations,
            worker_groups,
            publisher_sends,
            ..
        } = &mut bound.ingress
        else {
            return;
        };
        if (!destinations.is_empty() || !worker_groups.is_empty() || !publisher_sends.is_empty())
            && let Some(frozen) = bound.fanout.read().transit(sequence, hops)
        {
            for group in worker_groups.values_mut() {
                let Some(remote) = &mut group.remote else {
                    continue;
                };
                if !group.bindings.values().any(|(cutoff, binding)| {
                    cutoff.is_active()
                        && match binding {
                            WorkerMediaBinding::Ordered(registration) => {
                                ordered.is_some_and(|unit| {
                                    let port = registration.port();
                                    destinations
                                        .get(&port)
                                        .is_some_and(|destination| destination.cutoff.is_active())
                                        && bound.fanout.read().permits_child_data(now, unit, port)
                                })
                            }
                            _ => ordered.is_none(),
                        }
                }) {
                    continue;
                }
                #[cfg(feature = "sim")]
                if frozen.packet.header().profile == pulsebeam_core::fabric::Profile::Data
                    && crate::sim_metrics::drop_shard_data_offer(frozen.packet.payload())
                {
                    report.record(frozen.work.enqueue(now, &mut remote.admissions, || true));
                    continue;
                }
                let outcome = remote.route.offer(now, &mut remote.admissions, &frozen);
                #[cfg(feature = "sim")]
                if ordered.is_some() && outcome == pulsebeam_fabric::wan::live::LiveOffer::Enqueued
                {
                    crate::sim_metrics::record_ordered_mesh_offer(
                        remote.route.replica().worker(),
                        frozen.packet.payload(),
                    );
                }
                report.record(outcome);
            }
            for hop in publisher_sends {
                if hop.route.tx.is_protected_base() {
                    hop.base_projection.offer(
                        now,
                        &hop.route.tx,
                        &mut hop.admissions,
                        &frozen,
                        report,
                        |_position, _timestamp| {
                            #[cfg(feature = "sim")]
                            crate::sim_metrics::wan_repair::select_protected_base(
                                _position, _timestamp,
                            );
                        },
                    );
                    continue;
                }
                hop.projection.offer(
                    now,
                    &hop.route.tx,
                    &mut hop.admissions,
                    hop.demand.live(now),
                    &frozen,
                    report,
                );
            }
        }
    }

    pub(super) fn fabric_handoff_owner(
        &self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> Option<FabricOwner> {
        let source = self.fabric_sources.get(handle.source)?;
        let owner = source.ingress.owner();
        let bound = match &source.ingress {
            FabricIngress::Publisher { .. } => true,
            FabricIngress::Shard {
                binding, cutoff, ..
            } => cutoff.is_active() && self.shard_fabric_track(*binding) == Some(source.track),
            FabricIngress::Network { children, .. } => {
                children.iter().any(|child| child.lifetime.is_live())
            }
        };
        (bound
            && source
                .fanout
                .read()
                .authorizes(handle.branch, self.subscribers.subscriber(destination)))
        .then_some(owner)
    }

    pub(super) fn take_worker_refresh_needed(&self, source: FabricSourceHandle) -> bool {
        self.fabric_sources
            .get(source)
            .is_some_and(|bound| bound.fanout.write().take_worker_refresh(self.subscribers.0))
    }

    pub(super) fn awaiting_fabric_refresh(
        &self,
        source: FabricSourceHandle,
        mut authorized: impl FnMut(FabricLocalBranch, ParticipantHandle) -> bool,
    ) -> Option<(FabricLocalBranch, ParticipantHandle)> {
        let bound = self.fabric_sources.get(source)?;
        if !self.can_project_network_vp9(source)
            && !matches!(
                &bound.ingress,
                FabricIngress::Publisher {
                    refresh: Some(_),
                    ..
                } | FabricIngress::Shard { .. }
            )
        {
            return None;
        }
        let (branch, subscriber) = bound.fanout.read().awaiting_entry(|branch, subscriber| {
            self.subscribers
                .participant(subscriber)
                .is_some_and(|destination| {
                    authorized(FabricLocalBranch { source, branch }, destination)
                })
        })?;
        Some((
            FabricLocalBranch { source, branch },
            self.subscribers.participant(subscriber)?,
        ))
    }

    pub(super) fn lose_fabric_output_context(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> bool {
        self.fabric_sources
            .get_mut(handle.source)
            .is_some_and(|source| {
                source
                    .fanout
                    .write()
                    .lose_output_context(handle.branch, self.subscribers.subscriber(destination))
            })
    }

    pub(super) fn network_vp9_followup_at(
        &self,
        source: FabricSourceHandle,
        now: Instant,
    ) -> Option<Instant> {
        let FabricIngress::Network { media_refresh, .. } =
            &self.fabric_sources.get(source)?.ingress
        else {
            return None;
        };
        media_refresh.followup_at(now, VP9_FOLLOWUP_WAIT, crate::track::KEYFRAME_DEBOUNCE)
    }

    pub(super) fn network_media_refresh(
        &mut self,
        source: FabricSourceHandle,
        now: Instant,
    ) -> Option<crate::link::routing::repair::MediaInterest> {
        self.network_media_refresh_with(source, now, false)
    }

    pub(super) fn network_vp9_followup(
        &mut self,
        source: FabricSourceHandle,
        now: Instant,
    ) -> Option<crate::link::routing::repair::MediaInterest> {
        if !self.can_project_network_vp9(source) {
            return None;
        }
        self.network_media_refresh_with(source, now, true)
    }

    fn network_media_refresh_with(
        &mut self,
        source: FabricSourceHandle,
        now: Instant,
        followup: bool,
    ) -> Option<crate::link::routing::repair::MediaInterest> {
        let bound = self.fabric_sources.get_mut(source)?;
        if !crate::link::routing::repair::supports_media_refresh(
            bound.fanout.read().emission().profile(),
        ) {
            return None;
        }
        let FabricIngress::Network {
            children,
            media_refresh,
            ..
        } = &mut bound.ingress
        else {
            return None;
        };
        let interest = || {
            let live = children.iter().filter(|child| child.lifetime.is_live());
            let high = bound.fanout.read().live_sequence_anchor(now);
            let (path, position) = high
                .and_then(|position| {
                    live.clone()
                        .find(|child| {
                            child
                                .spec
                                .window
                                .is_some_and(|window| window.contains(position))
                        })
                        .map(|path| (path, position))
                })
                .or_else(|| {
                    live.filter_map(|path| Some((path, path.spec.window?.start())))
                        .max_by_key(|(_, start)| *start)
                })?;
            Some(crate::link::routing::repair::MediaInterest {
                parent: path.spec,
                branch: path.ingress,
                position,
                expires: now.checked_add(crate::link::routing::repair::MAX_REPAIR_LIFETIME)?,
            })
        };
        let cooldown = crate::track::KEYFRAME_DEBOUNCE;
        if followup {
            media_refresh.try_followup(now, VP9_FOLLOWUP_WAIT, cooldown, interest)
        } else {
            media_refresh.try_issue(now, cooldown, interest)
        }
    }

    pub(super) fn relay_media_refresh(
        &mut self,
        route: &crate::link::routing::CompiledLiveRelay,
        position: u64,
        now: Instant,
    ) -> Option<crate::link::routing::repair::MediaInterest> {
        let source = self.network_fabric_source(route.input.destination)?;
        let bound = self.fabric_sources.get_mut(source)?;
        let FabricIngress::Network {
            children,
            relays,
            media_refresh,
            ..
        } = &mut bound.ingress
        else {
            return None;
        };
        if !route.tx.covers(position) || !relays.has_live_path(route, now) {
            return None;
        }
        let upstream = children
            .iter()
            .find(|child| child.spec == route.input && child.lifetime.is_live())?;
        let window = upstream.spec.window?;
        if !crate::link::routing::repair::supports_media_refresh(window.profile())
            || !window.contains(position)
        {
            return None;
        }
        let vp9 = window.profile() == pulsebeam_core::fabric::Profile::Vp9;
        accept_wan_refresh(media_refresh, now, vp9, || {
            Some(crate::link::routing::repair::MediaInterest {
                parent: upstream.spec,
                branch: upstream.ingress,
                position,
                expires: now.checked_add(crate::link::routing::repair::MAX_REPAIR_LIFETIME)?,
            })
        })
    }

    pub(super) fn request_fabric_refresh(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        request: impl FnOnce(ParticipantHandle, u32) -> bool,
    ) -> bool {
        let Some(source) = self.fabric_sources.get_mut(handle.source) else {
            return false;
        };
        let FabricIngress::Publisher {
            participant: publisher,
            refresh: Some(refresh),
            ..
        } = &mut source.ingress
        else {
            return false;
        };
        if !source
            .fanout
            .read()
            .authorizes(handle.branch, self.subscribers.subscriber(destination))
        {
            return false;
        }
        refresh.request(now, |ssrc| request(*publisher, ssrc))
    }

    pub(super) fn has_live_publisher_path(
        &self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        let Some(FabricIngress::Publisher {
            publisher_sends, ..
        }) = self.fabric_sources.get(source).map(|bound| &bound.ingress)
        else {
            return false;
        };
        publisher_sends.iter().any(|hop| {
            hop.lifetime.is_live() && hop.route.tx.is_live() && now < hop.route.tx.expires()
        })
    }

    pub(super) fn request_interested_publisher_refresh(
        &mut self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
        request: impl FnOnce(u32) -> bool,
    ) -> bool {
        let Some(FabricIngress::Publisher {
            refresh: Some(refresh),
            ..
        }) = self
            .fabric_sources
            .get_mut(source)
            .map(|bound| &mut bound.ingress)
        else {
            return false;
        };
        refresh.request(now, request)
    }

    pub(super) fn request_peer_media_refresh(
        &mut self,
        source: FabricSourceHandle,
        route: &CompiledPublisherSend,
        position: u64,
        now: Instant,
        kind: PeerMediaRefresh,
        mut request: impl FnMut(u32) -> bool,
    ) -> bool {
        let Some(FabricIngress::Publisher {
            publisher_sends,
            refresh: Some(refresh),
            ..
        }) = self
            .fabric_sources
            .get_mut(source)
            .map(|bound| &mut bound.ingress)
        else {
            return false;
        };
        if !route.tx.covers(position) || !Self::publisher_path_live(publisher_sends, route, now) {
            return false;
        }
        let vp9_followup = kind == PeerMediaRefresh::Explicit
            && route.publisher.emission.profile() == pulsebeam_core::fabric::Profile::Vp9;
        accept_wan_refresh(&mut refresh.gate, now, vp9_followup, || {
            request(refresh.primary_ssrc.get()).then_some(())
        })
        .is_some()
    }

    pub(super) fn offer_worker_refresh(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<()> {
        if !matches!(
            self.fabric_handoff_owner(handle, destination),
            Some(FabricOwner::Shard(_))
        ) {
            return None;
        }
        let FabricIngress::Shard {
            feedback: Some((route, gate)),
            ..
        } = &mut self.fabric_sources.get_mut(handle.source)?.ingress
        else {
            return None;
        };
        gate.try_issue(now, crate::track::KEYFRAME_DEBOUNCE, || {
            route.request_refresh(&self.media).then_some(())
        })
    }

    pub(super) fn drive_worker_refresh(
        &mut self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
        request: impl FnOnce(ParticipantHandle, u32) -> bool,
    ) -> bool {
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        if bound.fanout.take_refresh().is_none() {
            return false;
        }
        let FabricIngress::Publisher {
            participant,
            refresh: Some(refresh),
            ..
        } = &mut bound.ingress
        else {
            return false;
        };
        refresh.request(now, |ssrc| request(*participant, ssrc))
    }

    pub(super) fn fabric_ingress_live(
        &self,
        handle: FabricLocalBranch,
        ingress: Option<NonZeroU64>,
    ) -> bool {
        self.fabric_sources
            .get(handle.source)
            .is_some_and(|source| source.ingress.authorizes(ingress))
    }

    pub(super) fn accept_local_data_expectation(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        admission: crate::participant::data_fabric::ReliableAdmission,
        now: pulsebeam_runtime::time::Instant,
        eligible: impl FnMut(FabricLocalBranch, ParticipantHandle) -> Option<NonZeroU64>,
    ) -> bool {
        if self.local_fabric_publication(source, publisher).is_none() {
            return false;
        }
        self.fabric_sources.get_mut(source).is_some_and(|bound| {
            if bound
                .reliable_installation
                .is_some_and(|installed| installed != admission.installation)
                || !Self::accept_publisher_cohort(
                    bound,
                    source,
                    now,
                    admission.unit,
                    admission.expires,
                    self.subscribers,
                    eligible,
                )
            {
                return false;
            }
            bound.reliable_installation = Some(admission.installation);
            true
        })
    }

    pub(super) fn accept_quic_data_expectation(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        admission: crate::participant::data_fabric::ReliableAdmission<
            crate::participant::data_fabric::QuicInstallation,
        >,
        now: pulsebeam_runtime::time::Instant,
        eligible: impl FnMut(FabricLocalBranch, ParticipantHandle) -> Option<NonZeroU64>,
    ) -> bool {
        if now >= admission.expires || self.local_fabric_publication(source, publisher).is_none() {
            return false;
        }
        self.fabric_sources.get_mut(source).is_some_and(|bound| {
            if !matches!(&bound.ingress, FabricIngress::Publisher { data: Some(data), .. }
                if matches!(data.as_ref(), DataPublisher::Quic(installed) if installed.matches(admission.installation)))
            {
                return false;
            }
            Self::accept_publisher_cohort(bound, source, now, admission.unit, admission.expires, self.subscribers, eligible)
        })
    }

    fn accept_publisher_cohort(
        bound: &mut FabricSource,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        expires: pulsebeam_runtime::time::Instant,
        subscribers: FabricSubscribers,
        mut eligible: impl FnMut(FabricLocalBranch, ParticipantHandle) -> Option<NonZeroU64>,
    ) -> bool {
        let FabricIngress::Publisher { destinations, .. } = &bound.ingress else {
            return false;
        };
        let Ok(accepted) = bound.fanout.write().accept_data_cohort(
            now,
            Some(expires),
            unit,
            |branch, subscriber| {
                eligible(
                    FabricLocalBranch { source, branch },
                    subscribers.participant(subscriber)?,
                )
            },
            || {
                let mut count = 0usize;
                let mut cohort = Vec::new();
                for (&port, destination) in destinations.iter().filter(|(_, dest)| {
                    dest.cutoff.is_active() && !dest.ordered_receivers.is_empty()
                }) {
                    let remaining = MAX_BRANCHES.saturating_add(1).saturating_sub(count);
                    let receivers: Box<[_]> = destination
                        .ordered_receivers
                        .iter()
                        .filter(|permit| permit.is_live())
                        .take(remaining)
                        .map(|permit| permit.target().receiver.obligation())
                        .collect();
                    if receivers.is_empty() {
                        continue;
                    }
                    count = count.saturating_add(receivers.len());
                    cohort.push(ChildCohort { port, receivers });
                    if count > MAX_BRANCHES {
                        break;
                    }
                }
                cohort
            },
            |_cohort| {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_expired_shard_data_reclaimed(
                    bound.fanout.incarnation(),
                    _cohort,
                );
            },
        ) else {
            return false;
        };
        if accepted == pulsebeam_fabric::media::fanout::ExpectationAdmission::First {
            bound.freeze_publisher_expectation(unit, expires, now);
            let FabricIngress::Publisher { destinations, .. } = &bound.ingress else {
                return false;
            };
            // The first expectation must enter the same mailbox before live fragments.
            bound
                .fanout
                .send_initial_child_notices(now, unit, |notice| {
                    Self::send_shard_data_notice(&bound.fanout, destinations, now, notice, true)
                });
        }
        true
    }

    fn send_shard_data_notice(
        fanout: &ResidentSource,
        destinations: &BTreeMap<ChildPort, OrderedWorkerDestination>,
        now: Instant,
        notice: PortNotice,
        _initial: bool,
    ) -> pulsebeam_fabric::media::fanout::ExpectationWrite {
        use pulsebeam_fabric::media::fanout::ExpectationWrite;

        let Some(destination) = destinations
            .get(&notice.port)
            .filter(|dest| dest.cutoff.is_active())
        else {
            return ExpectationWrite::Revoked;
        };
        let port = &destination.port;
        #[cfg(feature = "sim")]
        {
            let fault = crate::sim_metrics::stage_worker_data_projection(
                destination.binding,
                port,
                &notice,
                now,
                _initial,
            );
            if let Some((old_port, old_notice, repair)) = fault.replay {
                let _ = fanout.project_ordered(&old_port, now, old_notice);
                fanout.send_ordered_repair(&old_port, now, repair);
            }
            if fault.held {
                return ExpectationWrite::Queued;
            }
        }
        fanout.project_ordered(port, now, notice)
    }

    pub(super) fn next_shard_data_work(
        &self,
    ) -> Option<(
        pulsebeam_runtime::time::Instant,
        FabricSourceHandle,
        ParticipantHandle,
    )> {
        self.fabric_sources
            .iter()
            .filter_map(|(source, bound)| {
                let FabricOwner::Local(publisher) = bound.ingress.owner() else {
                    return None;
                };
                let fanout = bound.fanout.read();
                let deadline = fanout
                    .child_notice_deadline()
                    .into_iter()
                    .chain(fanout.data_cohort_reclaim_deadline())
                    .min()?;
                Some((deadline, source, publisher))
            })
            .min()
    }

    pub(super) fn tick_shard_data_work(
        &mut self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
    ) {
        if let Some(bound) = self.fabric_sources.get_mut(source) {
            let FabricIngress::Publisher { destinations, .. } = &bound.ingress else {
                return;
            };
            let reclaimed = bound.fanout.write().reclaim_data_cohort(now);
            if let Some(_cohort) = reclaimed {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_expired_shard_data_reclaimed(
                    bound.fanout.incarnation(),
                    _cohort,
                );
                return;
            }
            bound.fanout.tick_child_notice(now, |notice| {
                Self::send_shard_data_notice(&bound.fanout, destinations, now, notice, false)
            });
        }
    }

    pub(super) fn take_worker_ordered_feedback(
        &self,
        source: FabricSourceHandle,
    ) -> Option<(
        ChildPort,
        WorkerMediaRelation,
        ParticipantHandle,
        OrderedFeedback,
    )> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Publisher {
            participant,
            destinations,
            ..
        } = &bound.ingress
        else {
            return None;
        };
        while let Some((port, event)) = bound.fanout.take_ordered_feedback() {
            if let Some(dest) = destinations
                .get(&port)
                .filter(|dest| dest.cutoff.is_active())
            {
                return Some((port, dest.binding, *participant, event));
            }
        }
        None
    }

    pub(super) fn send_worker_ordered_feedback(
        &self,
        source: FabricSourceHandle,
        event: OrderedFeedback,
    ) -> Option<pulsebeam_fabric::media::fanout::ExpectationWrite> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Shard {
            ordered: Some(port),
            ..
        } = &bound.ingress
        else {
            return None;
        };
        Some(bound.fanout.send_ordered_feedback(port, event))
    }

    pub(super) fn resolve_shard_data_repair(
        &self,
        source: FabricSourceHandle,
        port: ChildPort,
        now: pulsebeam_runtime::time::Instant,
        repair: crate::fabric_node::fabric_owner::worker_media::ShardDataRepair,
    ) -> Option<(
        Option<pulsebeam_rtc::DataChannelInstallation>,
        &PreparedOrderedPort,
        u16,
    )> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Publisher { destinations, .. } = &bound.ingress else {
            return None;
        };
        let destination = destinations.get(&port).filter(|dest| {
            dest.binding == repair.binding
                && dest.cutoff.is_active()
                && dest
                    .ordered_receivers
                    .iter()
                    .any(|permit| permit.is_live() && permit.target().receiver == repair.receiver)
        })?;
        let count = bound.fanout.read().child_repair_window(
            now,
            port,
            repair.receiver.obligation(),
            repair.request.fragment,
        )?;
        if bound.reliable_installation.is_none() && bound.reliable_quic_publisher().is_none() {
            return None;
        }
        Some((bound.reliable_installation, &destination.port, count))
    }

    pub(super) fn send_worker_ordered_repair(
        &self,
        source: FabricSourceHandle,
        port: &PreparedOrderedPort,
        _binding: WorkerMediaRelation,
        now: Instant,
        image: pulsebeam_fabric::media::worker::OrderedRepairImage,
    ) {
        if let Some(bound) = self.fabric_sources.get(source) {
            #[cfg(feature = "sim")]
            if crate::sim_metrics::delay_worker_data_repair(_binding, &image) {
                return;
            }
            bound.fanout.send_ordered_repair(port, now, image);
        }
    }

    pub(super) fn cached_data_original(
        &self,
        source: FabricSourceHandle,
        fragment: pulsebeam_fabric::media::fanout::RepairFragment,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<(u64, OwnedPacket, pulsebeam_runtime::time::Instant)> {
        let bound = self.fabric_sources.get(source)?;
        let FabricIngress::Publisher {
            data: Some(data), ..
        } = &bound.ingress
        else {
            return None;
        };
        data.cached_original(&bound.fanout.read(), fragment.unit_seq, fragment.index, now)
            .map(|(position, packet, expires)| (position, packet.clone(), expires))
    }

    pub(super) fn record_shard_data_receipt(
        &mut self,
        source: FabricSourceHandle,
        port: ChildPort,
        now: pulsebeam_runtime::time::Instant,
        receipt: crate::fabric_node::fabric_owner::worker_media::ShardDataReceipt,
    ) -> Option<pulsebeam_fabric::media::fanout::ReceiptAcceptance> {
        let bound = self.fabric_sources.get_mut(source)?;
        let FabricIngress::Publisher { destinations, .. } = &bound.ingress else {
            return None;
        };
        let destination = destinations
            .get(&port)
            .filter(|dest| dest.binding == receipt.binding && dest.cutoff.is_active())?;
        let mut candidates = destination
            .ordered_receivers
            .iter()
            .filter(|permit| permit.is_live() && permit.target().receiver.branch == receipt.branch);
        let receiver = candidates.next()?.target().receiver.obligation();
        if candidates.next().is_some() {
            return None;
        }
        bound
            .fanout
            .write()
            .record_child_receipt(now, port, receipt.unit, receiver)
    }

    pub(super) fn accept_network_data_expectation(
        &mut self,
        notice: crate::link::routing::NetworkDataExpectation,
        now: pulsebeam_runtime::time::Instant,
        mut eligible: impl FnMut(FabricLocalBranch, ParticipantHandle) -> Option<NonZeroU64>,
    ) -> bool {
        let parent = notice.parent;
        let Some(source) = self.network_fabric_source(parent.destination) else {
            return false;
        };
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Network {
            children,
            expected_parents,
            ..
        } = &mut bound.ingress
        else {
            return false;
        };
        if !children
            .iter()
            .any(|child| child.spec == parent && child.lifetime.is_live())
        {
            return false;
        }
        use pulsebeam_fabric::media::fanout::ExpectationAdmission;
        match bound.fanout.write().accept_data_expectation_until(
            now,
            Some(notice.expires),
            notice.unit,
            |branch, subscriber| {
                eligible(
                    FabricLocalBranch { source, branch },
                    self.subscribers.participant(subscriber)?,
                )
            },
        ) {
            Ok(ExpectationAdmission::First) => expected_parents
                .get_or_insert_with(Box::default)
                .admit(now, parent, notice.unit, notice.expires, || ()),
            Ok(ExpectationAdmission::Replay) => expected_parents
                .as_deref()
                .is_some_and(|units| units.contains(parent, notice.unit, now)),
            Err(_) => false,
        }
    }

    pub(super) fn next_publisher_data_expectation(
        &self,
    ) -> Option<(pulsebeam_runtime::time::Instant, FabricSourceHandle)> {
        self.fabric_sources
            .iter()
            .filter_map(|(source, bound)| {
                let FabricIngress::Publisher {
                    data_expectations, ..
                } = &bound.ingress
                else {
                    return None;
                };
                Some((data_expectations.as_deref()?.deadline()?, source))
            })
            .min()
    }

    pub(super) fn tick_publisher_data_expectation(
        &mut self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::link::routing::PublisherExpectationStep> {
        let FabricIngress::Publisher {
            data_expectations,
            publisher_sends,
            ..
        } = &mut self.fabric_sources.get_mut(source)?.ingress
        else {
            return None;
        };
        data_expectations.as_deref_mut()?.tick(now, |route| {
            Self::publisher_path_live(publisher_sends, route, now)
        })
    }

    fn publisher_path_live(
        publisher_sends: &[PublisherHop],
        route: &CompiledPublisherSend,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        route.tx.is_live()
            && publisher_sends
                .iter()
                .any(|hop| hop.route.matches(route) && now < hop.route.tx.expires())
    }

    pub(super) fn observe_publisher_data_expectation(
        &mut self,
        source: FabricSourceHandle,
        observation: &crate::link::routing::PublisherObservation,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        let Some(bound) = self.fabric_sources.get_mut(source) else {
            return false;
        };
        let FabricIngress::Publisher {
            data_expectations,
            publisher_sends,
            ..
        } = &mut bound.ingress
        else {
            return false;
        };
        Self::publisher_path_live(publisher_sends, &observation.route, now)
            && data_expectations.as_deref_mut().is_some_and(|tracker| {
                tracker.observe(
                    now,
                    &observation.route,
                    observation.unit,
                    observation.outcome,
                )
            })
    }

    fn publisher_repair_expectations(
        &self,
        source: FabricSourceHandle,
        route: &CompiledPublisherSend,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<&HopExpectations<(), CompiledPublisherSend>> {
        let FabricIngress::Publisher {
            data_expectations,
            publisher_sends,
            ..
        } = &self.fabric_sources.get(source)?.ingress
        else {
            return None;
        };
        if !Self::publisher_path_live(publisher_sends, route, now) {
            return None;
        }
        data_expectations.as_deref()
    }

    pub(super) fn pending_publisher_observation_deadline(
        &self,
        source: FabricSourceHandle,
        lookup: &crate::link::routing::relay::PublisherRepairLookup,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<pulsebeam_runtime::time::Instant> {
        self.publisher_repair_expectations(source, &lookup.route, now)?
            .pending_observation_deadline(&lookup.route, lookup.request.fragment, now)
    }

    pub(super) fn publisher_repair_window(
        &self,
        source: FabricSourceHandle,
        lookup: &crate::link::routing::relay::PublisherRepairLookup,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<(pulsebeam_runtime::time::Instant, u16)> {
        self.publisher_repair_expectations(source, &lookup.route, now)?
            .confirmed_window(&lookup.route, lookup.request.fragment, now)
    }

    pub(super) fn locate_publisher_repair(
        &self,
        source: FabricSourceHandle,
        lookup: &crate::link::routing::relay::PublisherRepairLookup,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::link::routing::relay::LocatedRepair> {
        use crate::link::routing::relay::{LocatedRepair, PeerRepairLookup};
        let (expires, count) = self.publisher_repair_window(source, lookup, now)?;
        let bound = self.fabric_sources.get(source)?;
        let (sequence, expires) = match &bound.ingress {
            FabricIngress::Publisher {
                data: Some(data), ..
            } => {
                let fragment = lookup.request.fragment;
                let fanout = bound.fanout.read();
                let (sequence, packet, expiry) =
                    data.cached_original(&fanout, fragment.unit_seq, fragment.index, now)?;
                if !pulsebeam_proto::data_record::wire_identity(packet.payload())
                    .is_ok_and(|identity| identity.count == count)
                {
                    return None;
                }
                (sequence, expires.min(expiry))
            }
            _ => (
                bound.fanout.read().cached_data_position(
                    lookup.request.fragment,
                    count,
                    None,
                    now,
                )?,
                expires,
            ),
        };
        Some(LocatedRepair {
            lookup: Box::new(PeerRepairLookup::Publisher(lookup.clone())),
            sequence,
            expires,
        })
    }

    fn with_media_repair_cache<T>(
        &self,
        lookup: &crate::link::routing::relay::MediaRepairLookup,
        publisher_source: Option<FabricSourceHandle>,
        now: pulsebeam_runtime::time::Instant,
        read: impl FnOnce(&OwnedPacket, pulsebeam_runtime::time::Instant) -> T,
    ) -> Option<T> {
        use crate::link::routing::relay::MediaRepairParent;
        let (bound, ingress, tx) = match &lookup.parent {
            MediaRepairParent::Relay(route) => {
                let source = self.network_fabric_source(route.input.destination)?;
                let bound = self.fabric_sources.get(source)?;
                let FabricIngress::Network {
                    children, relays, ..
                } = &bound.ingress
                else {
                    return None;
                };
                if !route
                    .input
                    .window
                    .is_some_and(|window| window.contains(lookup.position))
                    || !route.tx.covers(lookup.position)
                    || !relays.has_live_path(route, now)
                {
                    return None;
                }
                let child = children
                    .iter()
                    .find(|child| child.spec == route.input && child.lifetime.is_live())?;
                (bound, Some(child.ingress), &route.tx)
            }
            MediaRepairParent::Publisher(route) => {
                let bound = self.fabric_sources.get(publisher_source?)?;
                let FabricIngress::Publisher {
                    publisher_sends, ..
                } = &bound.ingress
                else {
                    return None;
                };
                if !route.tx.covers(lookup.position)
                    || !Self::publisher_path_live(publisher_sends, route, now)
                {
                    return None;
                }
                (bound, None, &route.tx)
            }
        };
        let fanout = bound.fanout.read();
        let (packet, cached_until) = if tx.is_protected_base() {
            fanout.cached_peer_base(lookup.position, ingress, now)?
        } else {
            fanout.cached_peer_media(lookup.position, ingress, now)?
        };
        Some(read(packet, tx.expires().min(cached_until)))
    }

    pub(super) fn locate_media_repair(
        &self,
        lookup: crate::link::routing::relay::MediaRepairLookup,
        publisher_source: Option<FabricSourceHandle>,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<crate::link::routing::relay::LocatedRepair> {
        use crate::link::routing::relay::{LocatedRepair, PeerRepairLookup};
        let expires =
            self.with_media_repair_cache(&lookup, publisher_source, now, |_, expires| expires)?;
        Some(LocatedRepair {
            sequence: lookup.position,
            lookup: Box::new(PeerRepairLookup::Media(lookup)),
            expires,
        })
    }

    pub(super) fn send_peer_repair(
        &self,
        now: pulsebeam_runtime::time::Instant,
        handoff: crate::link::routing::relay::PeerRepairHandoff,
        publisher_source: Option<FabricSourceHandle>,
        publisher_original: Option<(OwnedPacket, pulsebeam_runtime::time::Instant)>,
    ) {
        use crate::link::routing::relay::PeerRepairLookup;
        let located = &handoff.located;
        let (source, window, count, fragment) = match located.lookup.as_ref() {
            PeerRepairLookup::Media(lookup) => {
                if lookup.position == located.sequence {
                    self.with_media_repair_cache(
                        lookup,
                        publisher_source,
                        now,
                        |cached, expires| {
                            let expires = expires.min(located.expires);
                            if now < expires {
                                let _ = handoff.tx.try_send(
                                    now,
                                    expires,
                                    lookup.position,
                                    cached.clone(),
                                );
                            }
                        },
                    );
                }
                return;
            }
            PeerRepairLookup::Publisher(lookup) => {
                let Some(source) = publisher_source else {
                    return;
                };
                let Some((window, count)) = self.publisher_repair_window(source, lookup, now)
                else {
                    return;
                };
                (source, window, count, lookup.request.fragment)
            }
        };
        let Some(bound) = self.fabric_sources.get(source) else {
            return;
        };
        let cached = match &bound.ingress {
            FabricIngress::Publisher { data: Some(_), .. } => {
                publisher_original.filter(|(packet, _)| {
                    pulsebeam_proto::data_record::wire_identity(packet.payload())
                        .is_ok_and(|identity| identity.count == count)
                })
            }
            _ => bound
                .fanout
                .read()
                .cached_peer_data(located.sequence, fragment, count, None, now)
                .map(|(packet, expires)| (packet.clone(), expires)),
        };
        let Some((packet, cached_until)) = cached else {
            return;
        };
        let expires = located.expires.min(window).min(cached_until);
        if now >= expires {
            return;
        }
        let _ = handoff.tx.try_send(now, expires, located.sequence, packet);
    }

    pub(super) fn has_live_network_ingress(&self, source: FabricSourceHandle) -> bool {
        self.fabric_sources.get(source).is_some_and(|bound| matches!(&bound.ingress, FabricIngress::Network { children, .. } if children.iter().any(|child| child.lifetime.is_live())))
    }

    pub(super) fn next_fabric_data_propagation(
        &self,
    ) -> Option<(
        pulsebeam_runtime::time::Instant,
        FabricSourceHandle,
        FabricOwner,
    )> {
        self.fabric_sources
            .iter()
            .filter_map(|(source, bound)| {
                Some((
                    bound
                        .fanout
                        .read()
                        .data_propagation_deadline(self.subscribers.0)?,
                    source,
                    bound.ingress.owner(),
                ))
            })
            .min_by_key(|(deadline, source, _)| (*deadline, *source))
    }

    pub(super) fn next_fabric_delivery_report(
        &self,
    ) -> Option<(
        pulsebeam_runtime::time::Instant,
        FabricSourceHandle,
        FabricDeliveryTarget,
    )> {
        self.fabric_sources
            .iter()
            .filter_map(|(source, bound)| {
                let deadline = bound
                    .fanout
                    .read()
                    .data_delivery_deadline(self.subscribers.0)?;
                let target = match bound.ingress.owner() {
                    FabricOwner::Local(publisher) => {
                        if let Some(installation) = bound.reliable_installation {
                            FabricDeliveryTarget::Publisher(publisher, installation)
                        } else if bound.reliable_quic_publisher().is_some() {
                            FabricDeliveryTarget::QuicPublisher(publisher)
                        } else {
                            return None;
                        }
                    }
                    FabricOwner::Shard(binding) => FabricDeliveryTarget::ShardShadow(binding),
                    FabricOwner::Network => return None,
                };
                Some((deadline, source, target))
            })
            .min_by_key(|(deadline, source, _)| (*deadline, *source))
    }

    pub(super) fn tick_fabric_delivery_report(
        &mut self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
        write: impl FnOnce(
            pulsebeam_fabric::media::fanout::DeliveryReport,
            Option<(&ResidentSource, &PreparedOrderedPort)>,
        ) -> pulsebeam_fabric::media::fanout::ExpectationWrite,
    ) {
        if let Some(bound) = self.fabric_sources.get_mut(source) {
            let worker = match &bound.ingress {
                FabricIngress::Shard {
                    ordered: Some(port),
                    ..
                } => Some((&bound.fanout, port.as_ref())),
                _ => None,
            };
            bound
                .fanout
                .write()
                .tick_data_delivery(self.subscribers.0, now, |report| write(report, worker));
        }
    }

    pub(super) fn tick_fabric_data_propagation(
        &mut self,
        source: FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
        write: impl FnOnce(
            FabricLocalBranch,
            ParticipantHandle,
            pulsebeam_fabric::media::fanout::DataExpectation,
            NonZeroU64,
        ) -> pulsebeam_fabric::media::fanout::ExpectationWrite,
    ) -> Option<pulsebeam_fabric::media::fanout::PropagationStep> {
        self.fabric_sources
            .get_mut(source)?
            .fanout
            .write()
            .tick_data_propagation(
                self.subscribers.0,
                now,
                |branch, subscriber, unit, incarnation| {
                    let Some(destination) = self.subscribers.participant(subscriber) else {
                        return pulsebeam_fabric::media::fanout::ExpectationWrite::Revoked;
                    };
                    write(
                        FabricLocalBranch { source, branch },
                        destination,
                        unit,
                        incarnation,
                    )
                },
            )
    }

    pub(super) fn record_rtc_expectation_write(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        incarnation: NonZeroU64,
        at: pulsebeam_runtime::time::Instant,
    ) {
        if let Some(source) = self.fabric_sources.get_mut(branch.source) {
            source.fanout.write().data_expectation_written(
                at,
                unit,
                branch.branch,
                self.subscribers.subscriber(destination),
                incarnation,
            );
        }
    }

    pub(super) fn settle_fabric_data_propagation(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        outcome: pulsebeam_fabric::media::fanout::PropagationOutcome,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        self.fabric_sources
            .get_mut(branch.source)
            .is_some_and(|source| {
                source.fanout.write().settle_data_propagation(
                    now,
                    unit,
                    branch.branch,
                    self.subscribers.subscriber(destination),
                    outcome,
                )
            })
    }

    pub(super) fn record_fabric_assembly_receipt(
        &mut self,
        destination: ParticipantHandle,
        lease: crate::participant::data_fabric::SubscriberLease,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<pulsebeam_fabric::media::fanout::ReceiptAcceptance> {
        let branch = lease.branch;
        self.fabric_sources
            .get_mut(branch.source)?
            .fanout
            .write()
            .record_data_receipt(
                now,
                unit,
                branch.branch,
                self.subscribers.subscriber(destination),
                lease.endpoint.branch,
            )
    }

    pub(super) fn reliable_data_installation(
        &self,
        source: FabricSourceHandle,
    ) -> Option<pulsebeam_rtc::DataChannelInstallation> {
        self.fabric_sources.get(source)?.reliable_installation
    }

    pub(super) fn request_quic_data_original(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        fragment: pulsebeam_fabric::media::fanout::RepairFragment,
        now: pulsebeam_runtime::time::Instant,
    ) -> crate::participant::data_fabric::OriginalResolution {
        use crate::participant::data_fabric::OriginalResolution;
        let Some((data, fanout)) = self.quic_repair_publisher(source, publisher) else {
            return OriginalResolution::Revoked;
        };
        data.request_original(&fanout, fragment.unit_seq, fragment.index, now)
    }

    pub(super) fn settle_quic_original_unavailable(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        demand: pulsebeam_proto::data_control::OriginalDemand,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        self.quic_repair_publisher(source, publisher)
            .is_some_and(|(data, fanout)| data.original_unavailable(&fanout, demand, now))
    }

    fn quic_repair_publisher(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
    ) -> Option<(
        &mut crate::participant::data_fabric::PublisherSource<
            crate::participant::data_fabric::QuicInstallation,
        >,
        RefMut<'_, SourceFanout>,
    )> {
        let bound = self.fabric_sources.get_mut(source)?;
        let FabricIngress::Publisher {
            participant, data, ..
        } = &mut bound.ingress
        else {
            return None;
        };
        let DataPublisher::Quic(data) = data.as_deref_mut()? else {
            return None;
        };
        (*participant == publisher && data.reliable() && data.sequence_anchor().is_some())
            .then(|| (data, bound.fanout.write()))
    }

    pub(super) fn repair_fanout(
        &mut self,
        source: FabricSourceHandle,
    ) -> Option<RefMut<'_, SourceFanout>> {
        let bound = self.fabric_sources.get_mut(source)?;
        match bound.ingress.owner() {
            FabricOwner::Local(_)
                if bound.reliable_installation.is_some()
                    || bound.reliable_quic_publisher().is_some() =>
            {
                Some(bound.fanout.write())
            }
            FabricOwner::Shard(_) => Some(bound.fanout.write()),
            _ => None,
        }
    }

    pub(super) fn next_network_repair_expiry(
        &self,
    ) -> Option<(
        pulsebeam_runtime::time::Instant,
        FabricSourceHandle,
        RepairTarget,
        RepairRequest,
    )> {
        self.fabric_sources
            .iter()
            .filter_map(|(source, bound)| {
                if !matches!(bound.ingress, FabricIngress::Network { .. }) {
                    return None;
                }
                let (expires, target, request) = bound
                    .fanout
                    .read()
                    .next_data_repair_expiry(self.subscribers.0)?;
                Some((expires, source, target, request))
            })
            .min_by_key(|(expires, _, _, request)| (*expires, request.id))
    }

    pub(super) fn next_fabric_data_repair(
        &self,
    ) -> Option<(
        FabricSourceHandle,
        FabricRepairSource,
        pulsebeam_fabric::media::fanout::RepairWork,
    )> {
        self.fabric_sources
            .iter()
            .filter_map(|(source, bound)| {
                let owner = match bound.ingress.owner() {
                    FabricOwner::Local(publisher) => {
                        if let Some(installation) = bound.reliable_installation {
                            FabricRepairSource::Publisher(publisher, installation)
                        } else if bound.reliable_quic_publisher().is_some() {
                            FabricRepairSource::QuicPublisher(publisher)
                        } else {
                            return None;
                        }
                    }
                    FabricOwner::Shard(binding) => FabricRepairSource::Shard(binding),
                    FabricOwner::Network => return None,
                };
                Some((
                    source,
                    owner,
                    bound.fanout.read().next_data_repair(self.subscribers.0)?,
                ))
            })
            .min_by_key(|(source, _, work)| (work.due, *source))
    }

    pub(super) fn admit_fabric_data<W: Into<pulsebeam_fabric::media::fanout::DataWrite>>(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        current_branch: Option<NonZeroU64>,
        write: impl FnOnce(pulsebeam_fabric::media::fanout::DataOffer<'_>) -> W,
    ) -> Option<pulsebeam_fabric::media::fanout::DataHandoff> {
        let (result, receipt) = self.with_fabric_data(
            handle,
            destination,
            now,
            current_branch,
            None,
            |offer, _| write(offer),
        )?;
        self.settle_fabric_data(receipt, now, result.into())
    }

    pub(super) fn with_fabric_data<T>(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        current_branch: Option<NonZeroU64>,
        grant: Option<&ReadPort>,
        write: impl FnOnce(pulsebeam_fabric::media::fanout::DataOffer<'_>, FabricOutputAuthority) -> T,
    ) -> Option<(T, FabricDataReceipt)> {
        let source = self.fabric_sources.get_mut(handle.source)?;
        let destination = self.subscribers.subscriber(destination);
        if let FabricIngress::Network {
            children, repairs, ..
        } = &mut source.ingress
        {
            let mut fanout = source.fanout.write();
            repairs.retain(|repair| {
                let current = repair.target.branch != handle.branch
                    || repair.target.destination != destination
                    || current_branch == Some(repair.target.incarnation);
                if current && repair.parent_at(children, now).is_some() {
                    true
                } else {
                    fanout.cancel_data_repair(repair.target, repair.child.demand.request);
                    false
                }
            });
        }
        // The WAN ingress has its own route-scoped expectation and repair binding.
        let cohort_incarnation = match source.ingress {
            FabricIngress::Network { .. } => None,
            FabricIngress::Publisher { .. } | FabricIngress::Shard { .. } => current_branch,
        };
        let reader = match grant {
            Some(port) => source
                .fanout
                .resolve_reader(port, handle.branch, destination),
            None => source.fanout.local_reader(handle.branch, destination),
        }?;
        let (output, receipt) = reader.prepare_data(
            now,
            cohort_incarnation,
            |ingress| source.ingress.authorizes(ingress),
            |offer| {
                let authority = FabricOutputAuthority {
                    key: (handle, offer.ingress),
                    branch: reader.authority(),
                    ingress: source.ingress.output_authority(offer.ingress)?,
                };
                Some(write(offer, authority))
            },
        )?;
        Some((
            output?,
            FabricDataReceipt {
                handle,
                destination,
                receipt,
            },
        ))
    }

    pub(super) fn settle_fabric_data(
        &mut self,
        attempt: FabricDataReceipt,
        now: pulsebeam_runtime::time::Instant,
        result: pulsebeam_fabric::media::fanout::DataWrite,
    ) -> Option<pulsebeam_fabric::media::fanout::DataHandoff> {
        let FabricDataReceipt {
            handle,
            destination,
            receipt,
        } = attempt;
        let source = self.fabric_sources.get_mut(handle.source)?;
        let handoff = source.fanout.settle_reader_data(receipt, now, result)?;
        if let Some(completed) = handoff.completed
            && let FabricIngress::Network { repairs, .. } = &mut source.ingress
            && let Some(index) = repairs.iter().position(|repair| {
                repair.target.branch == handle.branch
                    && repair.target.destination == destination
                    && repair.child.demand.request == completed
            })
        {
            let mut repair = repairs.swap_remove(index);
            repair
                .ingress
                .handoff(repair.child.route, repair.child.demand, now, || true);
        }
        Some(handoff)
    }

    pub(super) fn with_fabric_rtp<T>(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        grant: Option<&ReadPort>,
        write: impl FnOnce(pulsebeam_fabric::media::fanout::RtpOffer<'_>, FabricOutputAuthority) -> T,
    ) -> Option<(T, FabricRtpReceipt)> {
        let source = self.fabric_sources.get(handle.source)?;
        let subscriber = self.subscribers.subscriber(destination);
        let reader = match grant {
            Some(port) => source
                .fanout
                .resolve_reader(port, handle.branch, subscriber),
            None => source.fanout.local_reader(handle.branch, subscriber),
        }?;
        let (output, local) = reader.prepare_rtp(
            now,
            |ingress| source.ingress.authorizes(ingress),
            |offer| {
                let authority = FabricOutputAuthority {
                    key: (handle, offer.evidence.ingress),
                    branch: reader.authority(),
                    ingress: source.ingress.output_authority(offer.evidence.ingress)?,
                };
                Some(write(offer, authority))
            },
        )?;
        Some((
            output?,
            FabricRtpReceipt {
                source: handle.source,
                local,
            },
        ))
    }

    pub(super) fn fabric_read_port(
        &self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> Option<ReadPort> {
        self.fabric_sources
            .get(handle.source)?
            .fanout
            .read_port(handle.branch, self.subscribers.subscriber(destination))
    }

    pub(super) fn fabric_branch_authority(
        &self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> Option<BranchAuthority> {
        self.fabric_sources
            .get(handle.source)?
            .fanout
            .write()
            .branch_authority(handle.branch, self.subscribers.subscriber(destination))
    }

    pub(super) fn fabric_delivery_authority(
        &self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        ingress: Option<NonZeroU64>,
    ) -> Option<FabricOutputAuthority> {
        let source = self.fabric_sources.get(handle.source)?;
        Some(FabricOutputAuthority {
            key: (handle, ingress),
            branch: self.fabric_branch_authority(handle, destination)?,
            ingress: source.ingress.output_authority(ingress)?,
        })
    }

    pub(super) fn accept_fabric_rtp(&mut self, receipt: FabricRtpReceipt) -> bool {
        self.fabric_sources
            .get(receipt.source)
            .is_some_and(|source| source.fanout.accept_reader_rtp(receipt.local))
    }

    pub(super) fn discard_whole_fabric_rtp(&mut self, receipt: FabricRtpReceipt) -> bool {
        self.fabric_sources
            .get(receipt.source)
            .is_some_and(|source| source.fanout.discard_whole_reader_rtp(receipt.local))
    }

    #[cfg(test)]
    pub(super) fn admit_fabric<T, E>(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: pulsebeam_runtime::time::Instant,
        write: impl FnOnce(
            u64,
            pulsebeam_fabric::media::fanout::PacketView<'_>,
            pulsebeam_fabric::media::fanout::OutputEvidence,
        ) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let Some(source) = self.fabric_sources.get_mut(handle.source) else {
            return Ok(None);
        };
        source.fanout.write().admit_with_evidence(
            now,
            handle.branch,
            self.subscribers.subscriber(destination),
            |ingress| source.ingress.authorizes(ingress),
            write,
        )
    }

    pub(super) fn install_local_track(
        &mut self,
        publication: crate::entity::PublicationKey,
        participant: ParticipantHandle,
        connection: crate::entity::ConnectionId,
    ) -> Option<TrackHandle> {
        self.install_track_for(publication, connection, Some(participant))
    }

    pub(super) fn install_remote_track(
        &mut self,
        publication: crate::entity::PublicationKey,
        publisher: crate::entity::ConnectionId,
        generation: u64,
    ) -> Option<TrackHandle> {
        let handle = self.install_track_for(publication, publisher, None)?;
        self.tracks.get_mut(handle)?.edge_mirror = Some(generation);
        Some(handle)
    }

    pub(super) fn edge_mirror_drained(
        &self,
        source: crate::route::publication::PublicationSource,
    ) -> bool {
        self.track_handle(source.publication)
            .and_then(|handle| self.tracks.get(handle))
            .is_none_or(|track| {
                track.publisher == source.publisher
                    && track.origin.is_none()
                    && track.edge_mirror.is_none()
            })
    }

    pub(super) fn withdraw_edge_mirror(&mut self, target: TrackHandle) {
        if let Some(track) = self.tracks.get_mut(target) {
            track.edge_mirror = None;
            track.local_feedback = None;
        }
        self.release_unheld_remote_track(target);
    }

    fn release_unheld_remote_track(&mut self, target: TrackHandle) {
        if let Some(track) = self.tracks.get(target)
            && track.origin.is_none()
            && track.edge_mirror.is_none()
            && track.wan_transit.is_none()
        {
            debug_assert!(
                track.receivers.is_empty(),
                "receiver withdrawal must precede mirror release"
            );
            self.retire_track(track.id);
        }
    }

    #[cfg(test)]
    pub(crate) fn install_track(
        &mut self,
        publication: crate::entity::PublicationKey,
        origin: Option<ParticipantHandle>,
    ) -> TrackHandle {
        self.install_track_for(
            publication,
            crate::entity::ConnectionId::from_bytes([0; 16]),
            origin,
        )
        .unwrap()
    }

    fn install_track_for(
        &mut self,
        publication_id: crate::entity::PublicationKey,
        publisher: crate::entity::ConnectionId,
        origin: Option<ParticipantHandle>,
    ) -> Option<TrackHandle> {
        if let Some(handle) = self.track_handle(publication_id) {
            let held = self.tracks.get(handle)?;
            return (held.origin == origin && held.publisher == publisher).then_some(handle);
        }
        let handle = self.tracks.insert(TrackRuntime {
            id: publication_id,
            media: TrackSources::default(),
            reserved_media: TrackSources::default(),
            publisher,
            origin,
            local_feedback: None,
            feedback_lease: None,
            wan_transit: None,
            edge_mirror: None,
            remote_receiver_demand: false,
            receivers: Vec::new(),
        });
        self.track_handles.insert(publication_id, handle);
        Some(handle)
    }

    fn feedback_track(&self, target: &FeedbackTarget) -> Option<TrackHandle> {
        let source = target.id().source;
        let handle = self.track_handle(source.publication)?;
        (target.is_live() && self.publication_publisher(handle) == Some(source.publisher))
            .then_some(handle)
    }

    pub(super) fn holds_feedback_residence(&self, target: &FeedbackTarget, after: u64) -> bool {
        self.feedback_track(target)
            .and_then(|handle| self.tracks.get(handle))
            .is_some_and(|track| {
                if target.id().shard == self.shard_id {
                    track.origin.is_some()
                } else {
                    // An old await/bind must not attach to a reissued mirror or
                    // to a transit track that outlived the mirror.
                    track.edge_mirror.is_some_and(|issued| issued <= after)
                }
            })
    }

    pub(super) fn feedback_origin(
        &self,
        target: &FeedbackTarget,
    ) -> Option<(TrackHandle, ParticipantHandle)> {
        if target.id().shard != self.shard_id {
            return None;
        }
        let track = self.feedback_track(target)?;
        Some((track, self.source_origin(track)?))
    }

    pub(super) fn hold_feedback_origin(
        &mut self,
        track: TrackHandle,
        target: FeedbackTarget,
    ) -> bool {
        let Some(track) = self.tracks.get_mut(track) else {
            return false;
        };
        if track
            .feedback_lease
            .as_ref()
            .is_some_and(|held| held.0.id().serial >= target.id().serial)
        {
            return false;
        }
        track.feedback_lease = Some(FeedbackLease(target));
        true
    }

    pub(super) fn await_feedback(&mut self, target: FeedbackTarget) {
        if let Some(handle) = self.feedback_track(&target)
            && let Some(track) = self.tracks.get_mut(handle)
            && track
                .local_feedback
                .as_ref()
                .is_none_or(|held| held.target.id().serial < target.id().serial)
        {
            track.local_feedback = Some(Box::new(LocalFeedback {
                target,
                sender: None,
                pending: Vec::new(),
            }));
        }
    }

    pub(super) fn bind_feedback(&mut self, sender: FeedbackSender, now: Instant) {
        let Some(feedback) = self
            .feedback_track(sender.target())
            .and_then(|track| self.tracks.get_mut(track))
            .and_then(|track| track.local_feedback.as_mut())
        else {
            return;
        };
        if feedback.target.id() != sender.target().id() || feedback.sender.is_some() {
            return;
        }
        for (expires, packet) in std::mem::take(&mut feedback.pending) {
            if now < expires {
                sender.try_send(packet);
            }
        }
        feedback.sender = Some(sender);
    }

    pub fn route_reverse(&mut self, track: TrackHandle, packet: ReversePacket, now: Instant) {
        let Some(local) = self
            .tracks
            .get_mut(track)
            .and_then(|track| track.local_feedback.as_mut())
        else {
            return;
        };
        if !local.target.is_live() {
            return;
        }
        if let Some(sender) = &local.sender {
            sender.try_send(packet);
        } else {
            local
                .pending
                .retain(|(expires, held)| now < *expires && *held != packet);
            if local.pending.len() < crate::track::MAX_SIMULCAST_LAYERS
                && let Some(expires) = now.checked_add(crate::track::KEYFRAME_DEBOUNCE)
            {
                local.pending.push((expires, packet));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::RoutePartition;
    use slotmap::SlotMap;
    fn publication_id(
        kind: crate::entity::TrackKind,
        label: &str,
    ) -> crate::entity::PublicationKey {
        crate::entity::ConnectionId::new().fixture_publication(kind, label)
    }

    #[test]
    fn ordered_readiness_requires_the_current_worker_port_and_incarnation() {
        use crate::fabric_node::fabric_owner::worker_media::{ShardDataReady, ShardDataReceiver};
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let origin = RoutePartition::new(0);
        let mut runtime = MediaRouting::new(origin);
        let mut participants = SlotMap::<ParticipantHandle, ()>::with_key();
        let publisher = participants.insert(());
        let publication = publication_id(crate::entity::TrackKind::Data, "ordered");
        let track = runtime.install_track(publication, Some(publisher));
        let source = runtime
            .install_fabric_source(track, publisher, Emission::DATA, None, None)
            .unwrap();
        let binding = WorkerMediaRelation {
            destination: RoutePartition::new(1),
            publication,
            origin,
            incarnation: runtime.fabric_incarnation(source).unwrap(),
        };
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let (mesh, _inboxes) = pulsebeam_fabric::media::worker::MediaMesh::new(workers, workers);
        let group = mesh.prepare(1, binding.incarnation).unwrap();
        let port = mesh
            .prepare_ordered(0, 1, binding.incarnation, Some(&group))
            .unwrap();
        let current = ShardDataReady {
            binding,
            port: port.id(),
            reference: 1,
            receiver: ShardDataReceiver {
                connection: crate::entity::ConnectionId::new(),
                branch: NonZeroU64::MIN,
            },
        };
        assert_eq!(runtime.set_shard_data_ready(current, true), None);
        let cutoff = WorkerMediaCutoff::default();
        let control = WorkerMediaControl {
            cutoff: cutoff.clone(),
            prepared: PreparedMediaControl::Ordered(port),
        };
        assert_eq!(
            runtime.bind_worker_media_sender(binding, Some(&group), &control),
            Some(())
        );
        assert!(cutoff.sender_installed());
        assert_eq!(runtime.set_shard_data_ready(current, true), None);
        assert!(cutoff.receiver_installed());
        let wrong_source = ShardDataReady {
            binding: WorkerMediaRelation {
                incarnation: NonZeroU64::MAX,
                ..binding
            },
            ..current
        };
        assert_eq!(runtime.set_shard_data_ready(wrong_source, true), None);
        assert_eq!(runtime.set_shard_data_ready(current, true), Some(()));
        assert_eq!(runtime.set_shard_data_ready(current, true), Some(()));
        use crate::fabric_node::fabric_owner::worker_media::ShardDataReceipt;
        use pulsebeam_fabric::media::fanout::{
            DataExpectation, DeliveryOutcome, ExpectationAdmission, ExpectationWrite,
            ReceiptAcceptance,
        };
        use pulsebeam_runtime::time::Duration;
        let now = Instant::now();
        let expires = now + Duration::from_millis(250);
        let unit = DataExpectation {
            unit_seq: 1,
            fragment_count: 1,
        };
        let silent = ShardDataReceiver {
            connection: crate::entity::ConnectionId::new(),
            branch: NonZeroU64::new(2).unwrap(),
        };
        let silent_ready = ShardDataReady {
            receiver: silent,
            ..current
        };
        assert_eq!(runtime.set_shard_data_ready(silent_ready, true), Some(()));
        let bound = runtime.fabric_sources.get_mut(source).unwrap();
        let FabricIngress::Publisher { destinations, .. } = &bound.ingress else {
            panic!("installed publisher");
        };
        let (&child_port, _) = destinations.first_key_value().unwrap();
        let mut fanout = bound.fanout.write();
        assert_eq!(
            fanout.accept_data_cohort(
                now,
                Some(expires),
                unit,
                |_, _| None,
                || vec![ChildCohort {
                    port: child_port,
                    receivers: Box::new([current.receiver.obligation(), silent.obligation()]),
                }],
                |_| {},
            ),
            Ok(ExpectationAdmission::First)
        );
        assert!(!fanout.permits_child_data(now, unit, child_port));
        let wrong_port = ChildPort::allocate();
        assert!(!fanout.permits_child_data(now, unit, wrong_port));
        assert_eq!(
            fanout.record_child_receipt(now, wrong_port, unit, current.receiver.obligation()),
            None
        );
        drop(fanout);
        runtime.tick_shard_data_work(source, now);
        let receipt = ShardDataReceipt {
            binding,
            unit,
            branch: current.receiver.branch,
        };
        let wrong = ShardDataReceipt {
            unit: DataExpectation {
                fragment_count: 2,
                ..unit
            },
            ..receipt
        };
        assert_eq!(
            runtime.record_shard_data_receipt(source, child_port, now, wrong),
            None
        );
        assert_eq!(
            runtime.record_shard_data_receipt(source, child_port, now, receipt),
            Some(ReceiptAcceptance::First)
        );
        runtime.tick_fabric_delivery_report(source, now, |report, _| {
            assert_eq!(
                (report.unit, report.branch_incarnation, report.outcome),
                (unit, receipt.branch, DeliveryOutcome::Confirmed)
            );
            ExpectationWrite::Queued
        });
        assert_eq!(
            runtime.record_shard_data_receipt(source, child_port, now, receipt),
            Some(ReceiptAcceptance::Replay)
        );
        let successor = ShardDataReady {
            receiver: ShardDataReceiver {
                branch: NonZeroU64::MAX,
                ..current.receiver
            },
            ..current
        };
        let pending = OrderedReceiverPermit::new(successor, 1);
        pending.fence();
        assert!(runtime.install_ordered_worker_receiver(pending).is_none());
        assert!(runtime.holds_ordered_receiver(current));
        assert_eq!(runtime.set_shard_data_ready(successor, true), Some(()));
        assert_eq!(runtime.set_shard_data_ready(current, false), None);
        assert!(!runtime.holds_ordered_receiver(current));
        assert!(runtime.holds_ordered_receiver(successor));
        assert_eq!(runtime.set_shard_data_ready(current, true), None);
        let publisher = &runtime.fabric_sources[source];
        let FabricIngress::Publisher { destinations, .. } = &publisher.ingress else {
            panic!("installed publisher");
        };
        let retry = now + Duration::from_millis(100);
        let mut retried = false;
        publisher.fanout.tick_child_notice(retry, |notice| {
            assert_eq!(
                (notice.port, notice.unit, notice.expires),
                (child_port, unit, expires)
            );
            assert_eq!(notice.receivers.as_ref(), &[silent.obligation()]);
            retried = true;
            MediaRouting::send_shard_data_notice(
                &publisher.fanout,
                destinations,
                retry,
                notice,
                false,
            )
        });
        assert!(retried);
        assert_eq!(
            runtime.record_shard_data_receipt(
                source,
                child_port,
                now,
                ShardDataReceipt {
                    branch: successor.receiver.branch,
                    ..receipt
                }
            ),
            None
        );
        assert_eq!(runtime.set_shard_data_ready(silent_ready, false), Some(()));
        assert!(runtime.next_shard_data_work().is_none());
        assert!(
            !runtime.fabric_sources[source]
                .fanout
                .read()
                .permits_child_data(retry, unit, child_port)
        );
        runtime.tick_fabric_delivery_report(source, expires, |report, _| {
            assert_eq!(
                (report.unit, report.branch_incarnation, report.outcome),
                (unit, silent.branch, DeliveryOutcome::Unknown)
            );
            ExpectationWrite::Queued
        });
        assert!(
            !runtime.fabric_sources[source]
                .fanout
                .read()
                .permits_child_data(expires, unit, child_port)
        );
        assert_eq!(runtime.set_shard_data_ready(successor, false), Some(()));
        assert_eq!(runtime.set_shard_data_ready(successor, false), None);
        cutoff.fence();
        assert_eq!(runtime.set_shard_data_ready(successor, true), None);
        let retirement = WorkerMediaRetirement {
            publisher: crate::entity::ConnectionId::new(),
            binding,
            replica: Some(group.replica()),
            cutoff,
        };
        runtime.retire_worker_media_sender(&retirement);
        assert_eq!(runtime.set_shard_data_ready(successor, true), None);

        let replacement = mesh
            .prepare_ordered(0, 1, binding.incarnation, Some(&group))
            .unwrap();
        let replacement_ready = ShardDataReady {
            port: replacement.id(),
            ..successor
        };
        let replacement = WorkerMediaControl {
            cutoff: WorkerMediaCutoff::default(),
            prepared: PreparedMediaControl::Ordered(replacement),
        };
        assert_eq!(
            runtime.bind_worker_media_sender(binding, Some(&group), &replacement),
            Some(())
        );
        assert!(replacement.cutoff.sender_installed());
        assert!(replacement.cutoff.receiver_installed());
        runtime.retire_worker_media_sender(&retirement);
        assert_eq!(runtime.set_shard_data_ready(successor, true), None);
        assert_eq!(
            runtime.set_shard_data_ready(replacement_ready, true),
            Some(())
        );
        assert_eq!(
            runtime.record_shard_data_receipt(source, child_port, retry, receipt),
            None
        );
    }

    #[test]
    fn reinserting_a_live_track_runtime_preserves_its_forwarding_state() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = MediaRouting::new(RoutePartition::new(0));
        let mut participant_keys = SlotMap::<ParticipantHandle, ()>::with_key();
        let origin_key = participant_keys.insert(());
        let publication_id = publication_id(crate::entity::TrackKind::Video, "video");
        let key = runtime.install_track(publication_id, Some(origin_key));
        let origin_before = runtime.tracks.get(key).unwrap().origin;
        assert_eq!(runtime.install_track(publication_id, Some(origin_key)), key);

        assert_eq!(runtime.tracks.get(key).unwrap().origin, origin_before);
        assert!(runtime.tracks[key].media.sources().is_empty());
    }

    #[test]
    fn unlayered_video_has_one_fabric_source_with_its_negotiated_encoding() {
        use crate::{
            entity::TrackKind, fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
        };
        use pulsebeam_core::fabric::Profile;

        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = MediaRouting::new(RoutePartition::new(0));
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
            let track = runtime.install_track(publication, Some(publisher));
            let emission = Emission::new(profile, &[]).unwrap();
            let source = runtime
                .install_fabric_source(track, publisher, emission, None, Some(encoding))
                .unwrap();
            assert_eq!(runtime.fabric_emission(source), Some(emission));
            assert_eq!(runtime.fabric_source_for_track(track), Some(source));
            assert!(
                runtime
                    .install_fabric_source(
                        track,
                        publisher,
                        emission,
                        None,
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
    fn reserved_rtp_group_becomes_visible_only_after_all_exact_attachments() {
        use crate::{
            fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
            participant::effect::AttachedRtpIngress, track::SourceEncoding,
        };
        use pulsebeam_core::fabric::{
            ExtensionKind, Profile,
            media_source::{Anchors, Limits, MediaIdentity},
        };

        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = MediaRouting::new(RoutePartition::new(0));
        let mut participants = SlotMap::<ParticipantHandle, ()>::with_key();
        let publisher = participants.insert(());
        let successor = participants.insert(());
        let publication = publication_id(crate::entity::TrackKind::Video, "reserved");
        let track = runtime.install_track(publication, Some(publisher));
        let dd = Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
        let reserve = |runtime: &mut MediaRouting, ssrc: u32| {
            runtime.reserve_fabric_rtp_source(
                track,
                publisher,
                dd,
                std::num::NonZeroU32::new(ssrc),
                RtpSourceEncoding {
                    primary: ssrc.into(),
                    rid: None,
                    payload_type: 96_u8.into(),
                },
            )
        };
        let bind = |runtime: &mut MediaRouting, source, primary_ssrc| {
            let identity = MediaIdentity::new(
                dd.profile(),
                Anchors::default(),
                Limits {
                    positions: std::num::NonZeroU16::new(4).unwrap(),
                    max_age: std::time::Duration::from_millis(80),
                    max_idle: std::time::Duration::from_secs(1),
                },
            )
            .unwrap();
            assert!(runtime.bind_fabric_media_identity(
                source,
                publisher,
                identity,
                None,
                AttachedRtpIngress {
                    primary_ssrc,
                    sender_report: None,
                    authority: None
                },
            ));
        };
        let a = reserve(&mut runtime, 1).unwrap();
        let b = reserve(&mut runtime, 2).unwrap();
        let group = [a, b];
        let select = SourceEncoding::Ssrc(1_u32.into());
        assert!(reserve(&mut runtime, 1).is_none());
        bind(&mut runtime, a, 1);
        assert!(!runtime.publish_reserved_rtp_sources(track, publisher, &group));
        assert_eq!(runtime.fabric_source_for_encoding(track, select), None);
        bind(&mut runtime, b, 2);
        assert!(!runtime.publish_reserved_rtp_sources(track, successor, &group));
        assert!(!runtime.publish_reserved_rtp_sources(track, publisher, &[a, a]));
        assert!(runtime.publish_reserved_rtp_sources(track, publisher, &group));
        assert!(!runtime.publish_reserved_rtp_sources(track, publisher, &group));
        assert_eq!(runtime.fabric_source_for_encoding(track, select), Some(a));

        let pending = reserve(&mut runtime, 3).unwrap();
        runtime.retire_track(publication);
        assert!(!runtime.fabric_sources.contains_key(a));
        assert!(!runtime.fabric_sources.contains_key(pending));
    }

    #[test]
    fn publisher_fabric_sources_require_distinct_dd_encodings_and_retire_individually() {
        use crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding;
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = MediaRouting::new(RoutePartition::new(0));
        let publisher = SlotMap::<ParticipantHandle, ()>::with_key().insert(());
        let publication = publication_id(crate::entity::TrackKind::Video, "video");
        let track = runtime.install_track(publication, Some(publisher));
        let dd = Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
        let bare = Emission::new(Profile::H264, &[]).unwrap();
        let encoding = |ssrc: u32, rid| RtpSourceEncoding {
            primary: ssrc.into(),
            rid: Some(crate::media::Rid::new(rid).unwrap()),
            payload_type: 96_u8.into(),
        };
        let install = |runtime: &mut MediaRouting, emission, encoding: RtpSourceEncoding| {
            runtime.install_fabric_source(
                track,
                publisher,
                emission,
                std::num::NonZeroU32::new(*encoding.primary),
                Some(encoding),
            )
        };
        let first = install(&mut runtime, dd, encoding(1, "q")).unwrap();
        assert!(install(&mut runtime, dd, encoding(1, "h")).is_none());
        assert!(install(&mut runtime, dd, encoding(2, "q")).is_none());
        assert!(install(&mut runtime, bare, encoding(2, "h")).is_none());
        let second = install(&mut runtime, dd, encoding(2, "h")).unwrap();
        let third = install(&mut runtime, dd, encoding(3, "f")).unwrap();
        assert!(install(&mut runtime, dd, encoding(4, "x")).is_none());
        assert!(runtime.fabric_source_for_track(track).is_none());
        let select = |ssrc: u32| crate::track::SourceEncoding::Ssrc(ssrc.into());
        assert_eq!(
            runtime.fabric_source_for_encoding(track, select(2)),
            Some(second)
        );
        assert!(
            runtime
                .fabric_source_for_encoding(track, select(4))
                .is_none()
        );
        let old = runtime.fabric_incarnation(second).unwrap();
        assert!(runtime.retire_fabric_source(second));
        let replacement = install(&mut runtime, dd, encoding(2, "h")).unwrap();
        assert!(runtime.fabric_incarnation(second).is_none());
        assert!(runtime.fabric_incarnation(replacement).unwrap() > old);
        assert_eq!(
            runtime.fabric_source_for_encoding(track, select(2)),
            Some(replacement)
        );
        runtime.retire_track(publication);
        for source in [first, third, replacement] {
            assert!(runtime.fabric_incarnation(source).is_none());
        }
    }

    #[test]
    fn retiring_a_worker_binding_removes_only_its_exact_imported_encoding() {
        use crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding;
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let shard = RoutePartition::new(0);
        let mut runtime = MediaRouting::new(shard);
        let receiver = SlotMap::<ParticipantHandle, ()>::with_key().insert(());
        let publication = publication_id(crate::entity::TrackKind::Video, "imported");
        let track = runtime.install_track(publication, None);
        runtime
            .tracks
            .get_mut(track)
            .unwrap()
            .receivers
            .push(receiver);
        let emission =
            Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let (mesh, _inboxes) = pulsebeam_fabric::media::worker::MediaMesh::new(workers, workers);
        let install = |runtime: &mut MediaRouting, number: u32| {
            let binding = WorkerMediaRelation {
                destination: shard,
                publication,
                origin: RoutePartition::new(1),
                incarnation: NonZeroU64::new(u64::from(number)).unwrap(),
            };
            let encoding = RtpSourceEncoding {
                primary: number.into(),
                rid: None,
                payload_type: 96_u8.into(),
            };
            let replica = mesh.prepare(0, binding.incarnation).unwrap().replica();
            let control = WorkerMediaControl {
                cutoff: WorkerMediaCutoff::default(),
                prepared: PreparedMediaControl::Rtp(
                    mesh.prepare_feedback(1, binding.incarnation).unwrap(),
                ),
            };
            assert!(control.cutoff.sender_installed());
            let source = runtime
                .install_worker_media_receiver(
                    binding,
                    Some(encoding),
                    emission,
                    Some(replica),
                    &control,
                )
                .unwrap();
            assert_eq!(runtime.shard_fabric_source(binding), None);
            assert!(control.cutoff.receiver_installed());
            assert_eq!(runtime.shard_fabric_source(binding), Some(source));
            (
                source,
                WorkerMediaRetirement {
                    publisher: crate::entity::ConnectionId::new(),
                    binding,
                    replica: Some(replica),
                    cutoff: control.cutoff,
                },
            )
        };
        let (first, old) = install(&mut runtime, 1);
        let (second, sibling) = install(&mut runtime, 2);
        assert!(runtime.fabric_source_for_track(track).is_none());
        assert_eq!(runtime.retire_worker_media_receiver(&old), None);
        old.cutoff.fence();
        assert_eq!(runtime.retire_worker_media_receiver(&old), Some(track));
        assert!(runtime.fabric_incarnation(first).is_none());
        assert_eq!(runtime.shard_fabric_source(sibling.binding), Some(second));
        let (next, replacement) = install(&mut runtime, 1);
        assert_ne!(first, next);
        assert_eq!(runtime.retire_worker_media_receiver(&old), None);
        assert_eq!(runtime.shard_fabric_source(replacement.binding), Some(next));
    }

    #[test]
    fn reinserting_a_fenced_track_cannot_revive_its_retired_source() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = MediaRouting::new(RoutePartition::new(0));
        let publisher = SlotMap::<ParticipantHandle, ()>::with_key().insert(());
        let publication_id = publication_id(crate::entity::TrackKind::Video, "video");
        let key = runtime.install_track(publication_id, Some(publisher));
        assert!(runtime.tracks[key].media.sources().is_empty());
        let emission = Emission::new(pulsebeam_core::fabric::Profile::H264, &[]).unwrap();
        let source = runtime
            .install_fabric_source(key, publisher, emission, None, None)
            .unwrap();
        assert!(runtime.retire_fabric_source(source));
        assert_eq!(runtime.install_track(publication_id, Some(publisher)), key);

        assert!(runtime.tracks[key].media.sources().is_empty());
    }

    #[test]
    fn pending_feedback_waits_for_its_exact_origin_and_coalesces_requests() {
        use crate::fabric_node::feedback::{FeedbackOriginId, channel};
        use crate::route::publication::PublicationSource;
        let shard = RoutePartition::new(2);
        let (port, mut rx) = channel();
        let publication = publication_id(crate::entity::TrackKind::Video, "feedback");
        let mut runtime = MediaRouting::new(RoutePartition::new(0));
        let track = runtime.install_track(publication, None);
        let now = Instant::now();
        let source = runtime.fixture_source(publication);
        let target = |serial, source| {
            FeedbackTarget::new(FeedbackOriginId {
                shard,
                serial,
                source,
            })
        };
        let attempt = target(2, source);
        assert!(!runtime.holds_feedback_residence(&attempt, 2));
        runtime
            .install_remote_track(publication, source.publisher, 2)
            .unwrap();
        assert!(!runtime.holds_feedback_residence(&attempt, 1));
        assert!(runtime.holds_feedback_residence(&attempt, 2));
        let stale = target(1, source);
        let replaced = target(
            3,
            PublicationSource {
                publisher: crate::entity::ConnectionId::new(),
                ..source
            },
        );
        runtime.await_feedback(stale.clone());
        let fir = ReversePacket::keyframe(None, crate::media::KeyframeRequestKind::Fir);
        runtime.route_reverse(track, fir, now);
        runtime.await_feedback(attempt.clone());
        let pli = ReversePacket::keyframe(None, crate::media::KeyframeRequestKind::Pli);
        runtime.route_reverse(track, pli, now);
        runtime.route_reverse(track, pli, now);

        runtime.await_feedback(stale.clone());
        runtime.await_feedback(replaced.clone());
        runtime.bind_feedback(port.bind(track, stale), now);
        runtime.bind_feedback(port.bind(track, replaced), now);
        assert!(rx.try_take_fixture().is_none());
        let sender = port.bind(track, attempt.clone());
        assert!(rx.install(&sender));
        runtime.bind_feedback(sender, now);
        let mut received = Vec::new();
        rx.drain(2, now, |track, target, packet| {
            received.push((track, target.id(), packet));
        });
        assert_eq!(received, [(track, attempt.id(), pli)]);
        assert!(rx.try_take_fixture().is_none());

        let next = target(4, source);
        runtime.await_feedback(next.clone());
        runtime.route_reverse(track, fir, now);
        runtime.bind_feedback(
            port.bind(track, next),
            now + crate::track::KEYFRAME_DEBOUNCE,
        );
        assert!(
            rx.try_take_fixture().is_none(),
            "pending requests expire while awaiting installation"
        );

        runtime.withdraw_edge_mirror(track);
        assert!(!runtime.holds_feedback_residence(&attempt, 2));
        runtime
            .install_remote_track(publication, source.publisher, 3)
            .unwrap();
        assert!(!runtime.holds_feedback_residence(&attempt, 2));
        assert!(runtime.holds_feedback_residence(&attempt, 3));
    }
}
