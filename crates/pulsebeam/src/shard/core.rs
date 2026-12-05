use ahash::{HashMap, HashMapExt};
use pulsebeam_core::fabric::Profile;
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{net, time::Instant};
use slotmap::SecondaryMap;
use std::collections::{BTreeSet, VecDeque};
use std::num::NonZeroUsize;

#[cfg(test)]
use crate::route::fabric::local::OwnedPacket;
#[cfg(test)]
use crate::route::fabric::local::PacketView;
use crate::route::fabric::local::{Emission, Offers, Rejection};
use crate::route::{NodeTransportAddress, TransportCutoffTarget};
use crate::shard::events::{ParticipantBindingEvent, ParticipantEvent, ParticipantLifecycleEvent};
use crate::{clock::WallAnchor, native_quic::fabric::ReaderGrant};
use crate::{
    keys::ParticipantHandle,
    participant::{
        ConnectionConfig, ParticipantInput,
        batcher::Handoff,
        data_fabric::{self, PublisherCommit, PublisherPreparation, PublisherSettlement},
        event::ReadyRtpReceiver,
        media_authority::{MediaAuthority, PublisherOutputAuthority, RtpWritePermission},
        transport::UdpHandoff,
    },
    shard::{
        dirty::DirtyTracker,
        events::EventPipeline,
        participants::{ParticipantRegistry, RegisteredDataReceiver},
        router::{
            FabricDataReceipt, FabricLocalBranch, FabricOutputAuthority, FabricRtpReceipt,
            FabricSourceHandle, PeerMediaRefresh, ShardRuntime,
        },
        updates::ShardUpdateApplication,
    },
};

use super::{rtc_install, worker::ShardEvent};
use crate::participant::owner::{
    DataPublisherInstall, DdObservation, INPUT_CAPACITY as RTC_INPUT_CAPACITY, ManagedRtpBinding,
    RtcAdmission, RtcControl, RtcDataControl, RtcDataOffer, RtcDataResult, RtcLink, RtcMessage,
    RtcRegistration, RtcRtpAdmission, RtcRtpBindingResult, RtcRtpOffer, RtcStart,
    RtpVideoSelection, WanDownshiftProbe, WanDownshiftResult, WhepOutput,
    sources::{
        RtpOwnerEvent, RtpPublicationInstall, RtpPublicationInstalled, RtpSourceHandles,
        RtpSourceInstall,
    },
};
#[cfg(test)]
use crate::{
    participant::{
        batcher::GsoSendBatch,
        transport::{RtcIngress, RtcWriteResult},
    },
    shard::timer::TimerWheel,
};

const PARTICIPANT_CAPACITY_HINT: usize = 64;
const RTC_NOTICE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const RTC_NOTICE_BUDGET: usize = 64;

fn record_routing_drop(lane: &'static str, stage: &'static str, origin: &'static str) {
    metrics::counter!(
        "routing_drop",
        "lane" => lane,
        "stage" => stage,
        "origin" => origin
    )
    .increment(1);
    #[cfg(feature = "sim")]
    crate::sim_metrics::record_routing_drop(lane, stage, origin);
}

const FABRIC_CONTROL_TURN_BUDGET: usize = 16;
const RTC_FABRIC_READ_BUDGET: usize = 16;
const PUBLISHER_LOOKUP_LIMIT: usize = 32;
const MAX_WAN_VP9_FOLLOWUPS: usize = 128;
const PUBLISHER_LOOKUP_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

struct PendingPublisherLookup {
    lookup: crate::route::fabric::relay::PublisherRepairLookup,
    result: pulsebeam_runtime::sync::oneshot::Sender<
        Option<crate::route::fabric::relay::LocatedRepair>,
    >,
    due: Instant,
}

enum PublisherLookupResult {
    Located(crate::route::fabric::relay::LocatedRepair),
    RetryAt(Instant),
}

pub(crate) struct ShardCore {
    execution: ShardExecution,
    updates: ShardUpdateApplication,
}

pub(super) struct QuicRead<R> {
    pub(super) route: FabricOutputAuthority,
    expires: Instant,
    receipt: R,
}

impl<R> QuicRead<R> {
    pub(super) fn is_live(&self, now: Instant) -> bool {
        now < self.expires && self.route.is_live()
    }
}

pub(super) struct QuicDataReceipt {
    fabric: FabricDataReceipt,
    receiver: ParticipantHandle,
    lease: Option<data_fabric::SubscriberLease>,
    had_repair: bool,
    #[cfg(feature = "sim")]
    repaired: Option<pulsebeam_proto::data_record::FragmentIdentity>,
}

#[derive(Clone, Copy)]
struct ActivePublisherInterest {
    track: crate::keys::TrackHandle,
    lease: crate::route::fabric::PublisherInterest,
    refresh_at: Instant,
    refreshed_live_path: bool,
}

const MAX_PUBLISHER_INTERESTS: usize = 128;

#[derive(Default)]
pub(super) struct InlineRtcRetirement {
    pub(super) writers: Vec<crate::ice_tcp::WriterRetirement>,
    pub(super) residence: Option<pulsebeam_runtime::rt::ResidentReservation>,
}

struct PendingRtcInstall {
    transport: NodeTransportAddress,
    ingress: Option<crate::socket_ingress::SocketAddress>,
    config: ConnectionConfig,
    installed: pulsebeam_runtime::sync::oneshot::Sender<super::rtc_install::Receipt>,
}

struct PreparedRtc {
    pending: PendingRtcInstall,
    release: pulsebeam_runtime::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct ActiveTcpWrite {
    route: crate::ice_tcp::FlowRoute,
    ticket: Handoff,
    retirement: crate::ice_tcp::WriterRetirement,
}

type RtcFabricReader = (ParticipantHandle, FabricLocalBranch);
type ReaderQueue = pulsebeam_runtime::rt::readiness::Readiness<RtcFabricReader>;

#[derive(Default)]
struct RtcFabricReaders {
    lanes: [ReaderQueue; 2],
    video_next: bool,
}

impl RtcFabricReaders {
    fn signal(&mut self, reader: RtcFabricReader, profile: Profile) {
        let [audio, video] = &mut self.lanes;
        let lane = if matches!(profile, Profile::Data | Profile::Opus) {
            audio
        } else {
            video
        };
        lane.register(reader);
        lane.update(
            reader,
            pulsebeam_runtime::rt::readiness::Work {
                read: true,
                ..Default::default()
            },
        );
    }

    fn take(&mut self, now: Instant) -> Option<RtcFabricReader> {
        let [audio, video] = &mut self.lanes;
        let lanes = if self.video_next {
            [(true, video), (false, audio)]
        } else {
            [(false, audio), (true, video)]
        };
        for (is_video, queue) in lanes {
            if let Some((reader, _)) = queue.take(now) {
                queue.retire(reader);
                self.video_next = !is_video;
                return Some(reader);
            }
        }
        None
    }

    fn retire(&mut self, reader: RtcFabricReader) {
        for lane in &mut self.lanes {
            lane.retire(reader);
        }
    }

    fn next_action(&self, now: Instant) -> Option<Instant> {
        self.lanes
            .iter()
            .filter_map(|lane| lane.next_action(now))
            .min()
    }
}

enum RtcFabricRtpStep {
    Empty,
    Accepted(Profile, Option<FabricLocalBranch>),
    Deferred,
    Rejected {
        reason: crate::rtp::fabric_egress::AdmissionError,
        discarded: bool,
    },
}

struct WhepRoute {
    binding: WhepOutput,
    branch: Option<FabricLocalBranch>,
}

struct PendingRtcRtpAdmission {
    branch: FabricLocalBranch,
    sequence: u64,
    receipt: super::router::FabricRtpReceipt,
    capture: Option<pulsebeam_clock::deadline::Timing>,
}

struct RegisteredRtc {
    who: crate::shard::events::ParticipantBinding,
    address: NodeTransportAddress,
    link: RtcLink,
    joined: bool,
    retiring: bool,
    dependent_writers: Vec<crate::ice_tcp::WriterRetirement>,
    authority: MediaAuthority,
    whep: Option<WhepRoute>,
    managed_rtp: HashMap<FabricLocalBranch, ManagedRtpRoute>,
    staged_wan: HashMap<FabricLocalBranch, FabricLocalBranch>,
    pending_rtp: Option<PendingRtcRtpAdmission>,
    ready_rtp: VecDeque<FabricLocalBranch>,
    blocked_rtp: BTreeSet<FabricLocalBranch>,
    pending_data_publishers: Vec<PendingRtcPublisher>,
    pending_data_receivers: HashMap<FabricLocalBranch, data_fabric::ReceiverStage>,
    data_delivery: HashMap<FabricSourceHandle, RtcDeliveryAttempt>,
    pending_data: Option<PendingRtcDataAdmission>,
    ready_data: VecDeque<FabricLocalBranch>,
}

struct RtcDeliveryAttempt {
    report: crate::route::fabric::local::DeliveryReport,
    at: Instant,
    written: Option<crate::route::fabric::local::ExpectationWrite>,
}

struct PendingRtcDataAdmission {
    branch: FabricLocalBranch,
    sequence: u64,
    route: data_fabric::ReceiverStage,
    receipt: super::router::FabricDataReceipt,
    repair: bool,
    #[cfg(feature = "sim")]
    repaired: Option<pulsebeam_proto::data_record::FragmentIdentity>,
    #[cfg(feature = "sim")]
    stale: bool,
}

struct ManagedRtpRoute {
    fact: ReadyRtpReceiver,
    requires_dd: bool,
    project_wan: bool,
    installed: bool,
}

#[derive(Clone, Copy)]
struct PendingRtcPublisher {
    preparation: PublisherPreparation,
    track: crate::keys::TrackHandle,
    source: FabricSourceHandle,
}

impl RegisteredRtc {
    fn new(
        who: crate::shard::events::ParticipantBinding,
        address: NodeTransportAddress,
        link: RtcLink,
        authority: MediaAuthority,
        whep: Option<WhepRoute>,
    ) -> Self {
        Self {
            who,
            address,
            link,
            authority,
            whep,
            joined: false,
            retiring: false,
            dependent_writers: Vec::new(),
            managed_rtp: HashMap::new(),
            staged_wan: HashMap::new(),
            pending_rtp: None,
            ready_rtp: VecDeque::new(),
            blocked_rtp: BTreeSet::new(),
            pending_data_publishers: Vec::new(),
            pending_data_receivers: HashMap::new(),
            data_delivery: HashMap::new(),
            pending_data: None,
            ready_data: VecDeque::new(),
        }
    }

    fn is_live(&self) -> bool {
        !self.retiring && !self.joined && !self.link.is_stopped()
    }

    fn authorizes_io(&self) -> bool {
        self.is_live() && self.authority.authorizes_now()
    }

    fn owns_rtp_branch(&self, branch: FabricLocalBranch) -> bool {
        self.whep
            .as_ref()
            .is_some_and(|whep| whep.branch == Some(branch))
            || self
                .managed_rtp
                .get(&branch)
                .is_some_and(|route| route.installed)
    }

    fn authorizes_source(&self, runtime: &ShardRuntime, source: FabricSourceHandle) -> bool {
        self.authorizes_io()
            && runtime
                .rtc_publisher_authority(source, self.who.handle)
                .is_some_and(MediaAuthority::authorizes_now)
    }

    fn active_writer(&self) -> Option<crate::ice_tcp::WriterRetirement> {
        self.link.writer().or_else(|| {
            self.dependent_writers
                .iter()
                .find(|writer| !writer.is_retired())
                .cloned()
        })
    }
}

type RegisteredRtcOwners = SecondaryMap<ParticipantHandle, RegisteredRtc>;

#[cfg(test)]
type InlineUdpSubmit<'a> = dyn FnMut(
        &mut GsoSendBatch,
        Instant,
        &mut dyn FnMut(Handoff) -> bool,
    ) -> std::io::Result<net::UdpSubmission<Handoff>>
    + 'a;

struct RegisteredRtcPath {
    registrar: pulsebeam_runtime::rt::RunnableRegistrar,
    worker: usize,
    clock: pulsebeam_runtime::sync::watch::Receiver<crate::clock::reference::Snapshot>,
    output: mailbox::Receiver<RtcMessage>,
    to_shard: mailbox::Sender<RtcMessage>,
    joins: pulsebeam_runtime::rt::RunnableJoins<crate::shard::events::ParticipantBinding>,
    pending_join: Option<crate::shard::events::ParticipantBinding>,
    starts: pulsebeam_runtime::task::JoinSet<StartedRtc>,
    started: Option<Result<StartedRtc, pulsebeam_runtime::task::JoinError>>,
    lost_owner: Option<crate::entity::ConnectionId>,
    owners: RegisteredRtcOwners,
    retiring: VecDeque<ParticipantHandle>,
    writer_wake: crate::ice_tcp::WriterRetirementWake,
    udp_port: Option<pulsebeam_runtime::rt::UdpWritePort<Handoff>>,
    udp_cutoffs: Vec<(
        crate::entity::ConnectionId,
        pulsebeam_runtime::rt::UdpDrainObserver,
    )>,
}

struct StartedRtc {
    who: crate::shard::events::ParticipantBinding,
    profile: crate::control::controller::SignalingProtocol,
    installed: pulsebeam_runtime::sync::oneshot::Sender<super::rtc_install::Receipt>,
    join: pulsebeam_runtime::rt::RunnableJoin,
    outcome: std::io::Result<()>,
}

#[derive(Default)]
struct RtcNotices {
    rtp: Vec<(ParticipantHandle, RtpOwnerEvent)>,
    admissions: Vec<(ParticipantHandle, RtcRtpAdmission)>,
    bindings: Vec<(ParticipantHandle, RtcRtpBindingResult)>,
    downshifts: Vec<(ParticipantHandle, WanDownshiftResult)>,
    data: Vec<(ParticipantHandle, RtcDataResult)>,
    retry_media: Vec<ParticipantHandle>,
    tcp_write_completed: Vec<ParticipantHandle>,
}

impl RegisteredRtcPath {
    fn live_owner(&mut self, handle: ParticipantHandle) -> Option<&mut RegisteredRtc> {
        self.owners.get_mut(handle).filter(|owner| owner.is_live())
    }

    fn absorb_output(&mut self, pipeline: &mut EventPipeline) -> RtcNotices {
        let mut ready = RtcNotices::default();
        for _ in 0..RTC_NOTICE_BUDGET {
            let Ok(message) = self.output.try_recv() else {
                break;
            };
            let who = match &message {
                RtcMessage::Notice(batch) => batch.who,
                RtcMessage::Joined(who) => *who,
            };
            let Some(owner) = self
                .owners
                .get_mut(who.handle)
                .filter(|owner| owner.who.connection_id == who.connection_id)
            else {
                continue;
            };
            match message {
                RtcMessage::Notice(mut batch) if owner.is_live() => {
                    pipeline.absorb_registered_rtc_output(&mut batch.events);
                    if batch.terminal {
                        owner.link.stop();
                        continue;
                    }
                    ready
                        .rtp
                        .extend(batch.rtp.drain(..).map(|event| (who.handle, event)));
                    ready.bindings.extend(
                        batch
                            .bindings
                            .drain(..)
                            .map(|binding| (who.handle, binding)),
                    );
                    ready.downshifts.extend(
                        batch
                            .downshifts
                            .drain(..)
                            .map(|outcome| (who.handle, outcome)),
                    );
                    ready
                        .data
                        .extend(batch.data.drain(..).map(|result| (who.handle, result)));
                    if let Some(admission) = batch.admission.take() {
                        ready.admissions.push((who.handle, admission));
                    }
                    if batch.retry_media {
                        ready.retry_media.push(who.handle);
                    }
                    if batch.tcp_write_completed {
                        ready.tcp_write_completed.push(who.handle);
                    }
                }
                RtcMessage::Notice(_) => {}
                RtcMessage::Joined(_) => {
                    debug_assert!(!owner.joined);
                    owner.joined = true;
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::residence::retired(who.connection_id);
                    if !owner.retiring {
                        pipeline.registered_rtc_closed(who);
                    }
                    owner.link.stop();
                }
            }
        }
        ready
    }

    fn track_start(
        &mut self,
        who: crate::shard::events::ParticipantBinding,
        start: RtcStart,
        profile: crate::control::controller::SignalingProtocol,
        installed: pulsebeam_runtime::sync::oneshot::Sender<super::rtc_install::Receipt>,
    ) {
        self.starts.spawn_local(async move {
            let (join, outcome) = start.confirm().await;
            StartedRtc {
                who,
                profile,
                installed,
                join,
                outcome,
            }
        });
    }

    fn collect_starts(&mut self) {
        while let Some(started) = self.started.take().or_else(|| self.starts.try_join_next()) {
            let Ok(StartedRtc {
                who,
                profile,
                installed,
                join,
                outcome,
            }) = started
            else {
                pulsebeam_runtime::fatal!("RTC startup acknowledgement task failed");
            };
            let Some(owner) = self
                .owners
                .get(who.handle)
                .filter(|owner| owner.who.connection_id == who.connection_id)
            else {
                continue;
            };
            self.joins.track(who, join);
            match outcome {
                Ok(()) if owner.is_live() => {
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::residence::admitted(
                        who.connection_id,
                        owner.link.resident_id,
                    );
                    use crate::control::controller::SignalingProtocol::{Whep, Whip};
                    let counter = match profile {
                        Whip => Some("rtc_publisher_registered"),
                        Whep => Some("rtc_whep_registered"),
                        _ => None,
                    };
                    if let Some(counter) = counter {
                        metrics::counter!(counter).increment(1);
                        #[cfg(feature = "sim")]
                        crate::sim_metrics::record_routing_counter(counter);
                    }
                    let _ = installed.send((
                        who.connection_id,
                        owner.address,
                        Some(owner.link.resident_id),
                    ));
                }
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(%error, "RTC owner failed to start");
                    owner.link.stop();
                }
            }
        }
    }

    fn collect_retirements(&mut self) {
        use pulsebeam_runtime::rt::RunnableRetirement;
        if let Some(who) = self.pending_join.take()
            && !self.enqueue_join(who)
        {
            return;
        }
        while let Some((who, retirement)) = self.joins.try_recv() {
            let Some(owner) = self
                .owners
                .get(who.handle)
                .filter(|owner| owner.who.connection_id == who.connection_id)
            else {
                continue;
            };
            if let RunnableRetirement::Joined(result) = retirement {
                if let Err(error) = result {
                    tracing::warn!(%error, "RTC owner's execution ended");
                }
                if self.enqueue_join(who) {
                    continue;
                }
                break;
            }
            owner.link.stop();
            self.lost_owner = Some(who.connection_id);
        }
    }

    fn enqueue_join(&mut self, who: crate::shard::events::ParticipantBinding) -> bool {
        match self.to_shard.try_send(RtcMessage::Joined(who)) {
            Ok(()) => true,
            Err(mailbox::TrySendError::Full(_)) => {
                self.pending_join = Some(who);
                false
            }
            Err(mailbox::TrySendError::Closed(_)) => {
                self.lost_owner = Some(who.connection_id);
                false
            }
        }
    }

    async fn readable(&mut self) -> bool {
        if self.started.is_some() {
            return true;
        }
        let retired = self
            .retiring
            .front()
            .and_then(|&handle| self.owners.get(handle))
            .filter(|owner| owner.joined);
        let retiring_udp = retired.and_then(|owner| owner.link.active_udp());
        let retiring_writer = retired.and_then(RegisteredRtc::active_writer);
        if retired.is_some() && retiring_writer.is_none() && retiring_udp.is_none() {
            return true;
        }
        pulsebeam_runtime::select! {
            () = self.joins.readable() => true,
            started = self.starts.join_next(), if !self.starts.is_empty() => {
                self.started = started;
                true
            },
            () = std::future::poll_fn(|cx| {
                let mut ready = false;
                for (_, drain) in &self.udp_cutoffs {
                    ready |= drain.poll_disposition(cx).is_ready();
                }
                if ready { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
            }) => true,
            () = std::future::poll_fn(|cx| {
                retiring_udp.as_ref().map_or(
                    std::task::Poll::Pending, |write| write.drain.poll_disposition(cx))
            }), if retiring_udp.is_some() => true,
            ready = self.output.readable() => ready,
            () = std::future::poll_fn(|cx| {
                self.writer_wake.poll(cx, retiring_writer.as_ref())
            }), if retiring_writer.is_some() => true,
        }
    }
}

pub(crate) struct ShardExecution {
    pub(crate) shard_id: crate::id::ShardId,
    registry: ParticipantRegistry,
    prepared_rtc: Vec<PreparedRtc>,
    registered_rtc_path: Option<Box<RegisteredRtcPath>>,
    pub(super) runtime: ShardRuntime,
    pub(super) deferred_effects: crate::participant::effect::DeferredEffects,
    pending_publisher_lookups: Vec<PendingPublisherLookup>,
    wan_vp9_followups: BTreeSet<(Instant, FabricSourceHandle)>,
    publisher_interests: Vec<ActivePublisherInterest>,
    #[cfg(test)]
    timers: TimerWheel,
    dirty: DirtyTracker,
    ready_rtc_fabric: RtcFabricReaders,
    #[cfg(test)]
    udp_send_batch: GsoSendBatch,
    #[cfg(test)]
    tcp_writes: HashMap<NodeTransportAddress, ActiveTcpWrite>,
    pipeline: EventPipeline,
    wall: WallAnchor,
    global_clock: Option<crate::clock::reference::ShardClock>,
}

impl ShardCore {
    #[cfg(test)]
    pub(crate) fn new(
        shard_id: impl Into<crate::id::ShardId>,
        max_gso_segments: usize,
        shard_count: usize,
        wall: WallAnchor,
        update_rx: mailbox::Receiver<Box<crate::shard_update::ShardUpdate>>,
    ) -> Self {
        debug_assert!(shard_count > 0);
        Self::fixture_with_media(
            shard_id.into(),
            max_gso_segments,
            wall,
            update_rx,
            Default::default(),
        )
    }

    #[cfg(test)]
    fn fixture_with_media(
        shard_id: crate::id::ShardId,
        max_gso_segments: usize,
        wall: WallAnchor,
        update_rx: mailbox::Receiver<Box<crate::shard_update::ShardUpdate>>,
        media: pulsebeam_fabric::media::worker::WorkerMedia,
    ) -> Self {
        let mut core = Self::with_media(shard_id, wall, update_rx, media);
        core.execution.registry.fixture_gso_segments = max_gso_segments;
        core
    }

    pub(super) fn with_media(
        shard_id: crate::id::ShardId,
        wall: WallAnchor,
        update_rx: mailbox::Receiver<Box<crate::shard_update::ShardUpdate>>,
        media: pulsebeam_fabric::media::worker::WorkerMedia,
    ) -> Self {
        Self {
            execution: ShardExecution::with_media(shard_id, wall, media),
            updates: ShardUpdateApplication::new(shard_id, update_rx),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_ice_aliases(&mut self, aliases: crate::ice_aliases::IceAliases) {
        self.execution.registry.set_ice_aliases(aliases);
    }

    pub(super) fn media_ready_port(&self) -> &pulsebeam_fabric::media::worker::ReadyPort {
        &self.execution.runtime.ready_sources
    }

    pub(super) fn media_feedback_port(&self) -> &pulsebeam_fabric::media::worker::ReadyPort {
        &self.execution.runtime.ready_feedback
    }

    pub(super) fn drain_worker_fabric_readiness(&mut self, now: Instant) {
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some(source) = self.media_ready_port().take(now) else {
                break;
            };
            match self
                .execution
                .runtime
                .fabric_emission(source)
                .map(Emission::profile)
            {
                Some(Profile::Data) => self.execution.dispatch_fabric_data_ready(source, now),
                Some(_) => {
                    self.execution.dispatch_fabric_rtp_ready(source, now);
                    if self.execution.runtime.take_worker_refresh_needed(source)
                        && let Some((branch, destination)) =
                            self.execution.fabric_refresh_candidate(source)
                    {
                        self.execution
                            .request_fabric_refresh(destination, branch, now);
                    }
                }
                None => (),
            }
        }
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some(source) = self.media_feedback_port().take(now) else {
                break;
            };
            self.execution.drive_worker_fabric_feedback(source, now);
        }
    }

    pub(super) fn enable_registered_rtc(
        &mut self,
        registrar: pulsebeam_runtime::rt::RunnableRegistrar,
        worker: usize,
        udp_port: Option<pulsebeam_runtime::rt::UdpWritePort<Handoff>>,
        clock: pulsebeam_runtime::sync::watch::Receiver<crate::clock::reference::Snapshot>,
    ) {
        let (to_shard, output) = mailbox::bounded(RTC_NOTICE_CAPACITY);
        self.execution.registered_rtc_path = Some(Box::new(RegisteredRtcPath {
            registrar,
            worker,
            clock,
            output,
            to_shard,
            joins: Default::default(),
            pending_join: None,
            starts: Default::default(),
            started: None,
            lost_owner: None,
            owners: SecondaryMap::new(),
            retiring: VecDeque::new(),
            writer_wake: Default::default(),
            udp_port,
            udp_cutoffs: Vec::new(),
        }));
    }

    pub(crate) fn set_global_clock(&mut self, snapshot: crate::clock::reference::Snapshot) {
        match &mut self.execution.global_clock {
            Some(clock) => clock.update(snapshot),
            clock @ None => *clock = Some(crate::clock::reference::ShardClock::new(snapshot)),
        }
    }

    pub(super) fn shard_id(&self) -> crate::id::ShardId {
        self.execution.shard_id
    }

    pub(super) fn register_quic_owner(
        &mut self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
        grant: super::participants::QuicGrant,
    ) -> bool {
        self.execution
            .registry
            .insert_quic(connection, transport, association, grant)
    }

    pub(super) fn update_quic_grant(
        &mut self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
        grant: super::participants::QuicGrant,
    ) -> bool {
        self.execution
            .registry
            .update_quic_grant(connection, transport, association, grant)
    }

    pub(super) fn retire_quic_owner(
        &mut self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
    ) {
        self.execution
            .registry
            .retire_quic(connection, transport, association);
    }

    pub(super) fn fence_lost_quic_owner(
        &mut self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
    ) {
        if let Some(handle) =
            self.execution
                .registry
                .resolve_quic(connection, transport, association)
        {
            self.execution.runtime.retire_fabric_participant(handle);
        }
    }

    pub(super) fn quic_owner_handle(
        &self,
        transport: crate::route::NodeTransportAddress,
    ) -> Option<ParticipantHandle> {
        self.execution.registry.resolve_transport(transport)
    }

    pub(super) fn take_quic_fabric_changes(
        &mut self,
        receiver: ParticipantHandle,
    ) -> super::participants::QuicFabricChanges {
        self.execution.registry.take_quic_fabric_changes(receiver)
    }

    pub(super) fn quic_receiver_interest_changed(
        &mut self,
        receiver: ParticipantHandle,
        publication: crate::entity::PublicationKey,
    ) {
        self.execution
            .registry
            .quic_fabric_changed(receiver, publication);
    }

    pub(super) fn install_quic_data_source(
        &mut self,
        publisher: ParticipantHandle,
        publication: crate::entity::PublicationKey,
        installation: crate::participant::data_fabric::QuicInstallation,
        clock: Option<pulsebeam_proto::data_record::Clock<'_>>,
        emission: Emission,
    ) -> Option<(FabricSourceHandle, std::num::NonZeroU64)> {
        let connection = self.execution.registry.connection_id(publisher)?;
        let runtime = &mut self.execution.runtime;
        if runtime.track_handle(publication).is_some() {
            return None;
        }
        let track = runtime.install_local_track(publication, publisher, connection)?;
        let result = (|| {
            let source = runtime.install_fabric_source(track, publisher, emission, None, None)?;
            let incarnation = runtime.fabric_incarnation(source)?;
            runtime
                .bind_quic_data_publisher(source, publisher, installation, clock)
                .then_some((source, incarnation))
        })();
        if result.is_none() {
            runtime.retire_track(publication);
        } else {
            self.execution.notify_quic_fabric_change(track, publication);
        }
        result
    }

    pub(super) fn install_quic_rtp_source(
        &mut self,
        publisher: ParticipantHandle,
        publication: crate::entity::PublicationKey,
        association: std::num::NonZeroU64,
        enabled: bool,
        encoding: crate::route::fabric::RtpSourceEncoding,
        emission: Emission,
    ) -> Option<(FabricSourceHandle, std::num::NonZeroU64)> {
        use pulsebeam_core::fabric::media_source::{Anchors, Limits, MediaIdentity};
        let identity = MediaIdentity::new(
            emission.profile(),
            Anchors::default(),
            Limits {
                positions: std::num::NonZeroU16::new(64)?,
                max_age: std::time::Duration::from_millis(120),
                max_idle: std::time::Duration::from_secs(2),
            },
        )?;
        let now = Instant::now();
        let reference = self
            .execution
            .global_clock
            .as_mut()
            .and_then(|clock| clock.now(now))
            .map(|estimate| (now, estimate));
        let primary = *encoding.primary;
        let connection = self.execution.registry.connection_id(publisher)?;
        let runtime = &mut self.execution.runtime;
        if runtime.track_handle(publication).is_some() {
            return None;
        }
        let track = runtime.install_local_track(publication, publisher, connection)?;
        let result = (|| {
            use pulsebeam_core::fabric::Profile;
            let refresh = (emission.profile() == Profile::H264
                || emission.profile() == Profile::Vp9 && emission.carries_video_dd())
            .then(|| std::num::NonZeroU32::new(primary))
            .flatten();
            let source = runtime.install_fabric_source(
                track,
                publisher,
                emission,
                refresh,
                Some(encoding),
            )?;
            let incarnation = runtime.fabric_incarnation(source)?;
            (runtime.bind_fabric_media_identity(
                source,
                publisher,
                identity,
                reference,
                crate::participant::effect::AttachedRtpIngress {
                    primary_ssrc: primary,
                    sender_report: None,
                    authority: None,
                },
            ) && runtime.set_quic_media_binding(source, association, enabled))
            .then_some((source, incarnation))
        })();
        if result.is_none() {
            runtime.retire_track(publication);
        } else {
            self.execution.notify_quic_fabric_change(track, publication);
        }
        result
    }

    pub(super) fn attach_quic_spatial_monitor(
        &mut self,
        source: FabricSourceHandle,
        track: &crate::track::Track,
    ) {
        self.execution
            .runtime
            .attach_quic_spatial_monitor(source, track);
    }

    pub(super) fn set_quic_media_enabled(
        &mut self,
        source: FabricSourceHandle,
        association: std::num::NonZeroU64,
        enabled: bool,
    ) -> bool {
        let execution = &mut self.execution;
        if !execution
            .runtime
            .set_quic_media_binding(source, association, enabled)
        {
            return false;
        }
        if let Some(track) = execution.runtime.fabric_source_track(source)
            && let Some(publication) = execution.runtime.publication_id(track)
        {
            execution.notify_quic_fabric_change(track, publication);
        }
        true
    }

    pub(super) fn ingest_quic_sender_report(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        report: pulsebeam_agent_quic::records::RtcpSenderReport,
        now: Instant,
    ) {
        if self
            .execution
            .fabric_publisher_authorized(publisher, source)
        {
            let [a, b, c, d, e, f, g, h] = report.ntp.to_be_bytes();
            self.execution.runtime.observe_fabric_sender_report(
                source,
                publisher,
                now,
                pulsebeam_rtc::SenderReport {
                    arrival: now.into_std(),
                    ssrc: report.ssrc.get(),
                    ntp_seconds: u32::from_be_bytes([a, b, c, d]),
                    ntp_fraction: u32::from_be_bytes([e, f, g, h]),
                    rtp_timestamp: report.rtp_timestamp,
                },
            );
        }
    }

    pub(super) fn ingest_quic_media_packet(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        ingress: crate::rtp::fabric_ingress::QuicRtpIngress,
        packet: &pulsebeam_core::fabric::BorrowedPacket<'_>,
        now: Instant,
    ) {
        self.execution
            .ingest_quic_media_packet(source, publisher, ingress, packet, now);
    }

    pub(super) fn retire_quic_publication(&mut self, publication: crate::entity::PublicationKey) {
        let execution = &mut self.execution;
        if let Some(track) = execution.runtime.track_handle(publication) {
            execution.notify_quic_fabric_change(track, publication);
            execution.runtime.retire_track(publication);
        }
    }

    pub(super) fn ingest_quic_data(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        installation: crate::participant::data_fabric::QuicInstallation,
        input: crate::participant::data_fabric::QuicDataInput<'_>,
        now: Instant,
    ) -> Option<u64> {
        let execution = &mut self.execution;
        if !execution.fabric_publisher_authorized(publisher, source) {
            return None;
        }
        let data_time = crate::participant::data_fabric::DataTime::from_reference(
            execution
                .global_clock
                .as_mut()
                .and_then(|clock| clock.now(now)),
        );
        let position = execution
            .runtime
            .admit_quic_data(source, publisher, installation, input, now, data_time)
            .ok()?;
        if let Some(admission) = position.reliable {
            let unix_now = execution.fabric_unix_time();
            let registry = &execution.registry;
            if !execution.runtime.accept_quic_data_expectation(
                source,
                publisher,
                admission,
                now,
                |branch, destination| {
                    registry
                        .reliable_receiver(destination, branch, unix_now)
                        .map(|lease| lease.endpoint.branch)
                },
            ) {
                return None;
            }
        }
        if let Ok(report) = execution
            .runtime
            .offer_quic_fabric_data(publisher, now, &position)
        {
            execution.drain_after_data_offer(
                now,
                source,
                position.sequence,
                position.reliable,
                &report,
            );
        }
        position
            .reliable
            .filter(|admission| admission.acknowledge)
            .map(|admission| admission.unit.unit_seq)
    }

    pub(super) fn pop_ready_quic(&mut self) -> Option<std::num::NonZeroU64> {
        self.execution.registry.pop_ready_quic()
    }

    pub(super) fn pop_quic_publisher_refresh(
        &mut self,
        publisher: ParticipantHandle,
    ) -> Option<(FabricSourceHandle, u32, Instant)> {
        self.execution
            .registry
            .pop_quic_publisher_refresh(publisher)
    }

    pub(super) fn pop_quic_publisher_control(
        &mut self,
        publisher: ParticipantHandle,
    ) -> Option<(
        FabricSourceHandle,
        pulsebeam_proto::data_control::publisher_observation::Record,
    )> {
        let execution = &mut self.execution;
        while let Some((source, record)) = execution.registry.pop_quic_publisher_control(publisher)
        {
            if execution.fabric_publisher_authorized(publisher, source) {
                return Some((source, record));
            }
        }
        None
    }

    pub(super) fn settle_quic_original_unavailable(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        demand: pulsebeam_proto::data_control::OriginalDemand,
        now: Instant,
    ) {
        let execution = &mut self.execution;
        if execution.fabric_publisher_authorized(publisher, source) {
            execution
                .runtime
                .settle_quic_original_unavailable(source, publisher, demand, now);
        }
    }

    pub(super) fn take_quic_subscriber_control(
        &mut self,
        receiver: ParticipantHandle,
    ) -> Option<(crate::participant::data_fabric::SubscriberLease, Vec<u8>)> {
        use crate::shard::router::FabricOwner;
        use pulsebeam_proto::state::codec;
        let execution = &mut self.execution;
        let unix_now = execution.fabric_unix_time();
        while let Some((lease, record)) = execution.registry.pop_quic_subscriber_control(receiver) {
            if execution
                .registry
                .reliable_receiver(receiver, lease.branch, unix_now)
                != Some(lease)
            {
                continue;
            }
            let authorized = match execution
                .runtime
                .fabric_handoff_owner(lease.branch, receiver)
            {
                Some(FabricOwner::Local(publisher)) => {
                    execution.fabric_publisher_authorized(publisher, lease.branch.source())
                }
                Some(FabricOwner::Shard(_) | FabricOwner::Network) => true,
                None => false,
            };
            if authorized
                && let Ok(frame) = lease.observation(record)
                && let Ok(bytes) = codec::encode_data_control(&frame)
            {
                return Some((lease, bytes));
            }
        }
        None
    }

    pub(super) fn install_quic_rtp_branch(
        &mut self,
        receiver: ParticipantHandle,
        publication: crate::entity::PublicationKey,
        emission: Emission,
        target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    ) -> Option<FabricLocalBranch> {
        self.execution
            .install_quic_rtp_branch(receiver, publication, emission, target)
    }

    pub(super) fn request_quic_receiver_refresh(
        &mut self,
        receiver: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        self.execution
            .pipeline
            .request_fabric_refresh(receiver, branch);
    }

    pub(super) fn quic_rtp_branch_live(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
    ) -> bool {
        self.execution.quic_rtp_branch_live(branch, receiver)
    }

    pub(super) fn reject_quic_rtp(
        &mut self,
        read: QuicRead<FabricRtpReceipt>,
        receiver: ParticipantHandle,
        now: Instant,
    ) {
        let branch = read.route.key().0;
        if !self
            .execution
            .runtime
            .discard_whole_fabric_rtp(read.receipt)
        {
            self.reject_filtered_quic_rtp(branch, receiver, now);
        }
    }

    pub(super) fn reject_filtered_quic_rtp(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
        now: Instant,
    ) {
        self.execution.reset_fabric_output(receiver, branch);
        self.execution.request_fabric_refresh(receiver, branch, now);
    }

    pub(super) fn install_quic_data_branch(
        &mut self,
        receiver: ParticipantHandle,
        publication: crate::entity::PublicationKey,
        endpoint: pulsebeam_proto::data_control::SubscriberBinding,
        reliable_receiver: Option<(u64, u64)>,
        emission: Emission,
    ) -> Option<FabricLocalBranch> {
        let execution = &mut self.execution;
        let track = execution.runtime.track_handle(publication)?;
        let source = execution.runtime.fabric_source_for_track(track)?;
        let authorized = match execution.runtime.source_origin(track) {
            Some(publisher) => execution.fabric_publisher_authorized(publisher, source),
            None => execution.runtime.is_shard_fabric_source(source),
        };
        if execution.runtime.fabric_incarnation(source) != Some(endpoint.source) || !authorized {
            return None;
        }
        let branch = execution
            .runtime
            .install_fabric_branch(track, source, receiver, emission, None)?;
        if let Some((reference, owned)) = reliable_receiver {
            if !execution.registry.bind_quic_data_receiver(
                receiver,
                crate::participant::data_fabric::SubscriberLease {
                    owned,
                    branch,
                    endpoint,
                },
            ) {
                execution.runtime.retire_fabric_branch(branch, receiver);
                return None;
            }
            execution.announce_shard_data_receiver(receiver, branch, reference);
        }
        Some(branch)
    }

    pub(super) fn register_quic_fabric_reader(
        &mut self,
        receiver: ParticipantHandle,
        branch: FabricLocalBranch,
    ) -> Option<ReaderGrant> {
        let execution = &mut self.execution;
        let port = execution.runtime.fabric_read_port(branch, receiver)?;
        execution
            .registry
            .register_quic_fabric_reader(receiver, branch);
        if execution
            .runtime
            .fabric_branch_has_pending(branch, receiver)
        {
            execution
                .registry
                .schedule_quic_fabric_reader(receiver, branch);
        }
        Some(ReaderGrant { branch, port })
    }

    pub(super) fn pop_quic_fabric_reader(
        &mut self,
        receiver: ParticipantHandle,
        now: Instant,
    ) -> Option<FabricLocalBranch> {
        let ready = self
            .execution
            .registry
            .pop_quic_fabric_reader(receiver, now);
        #[cfg(feature = "sim")]
        if ready.is_some() {
            crate::sim_metrics::record_routing_counter("fabric_quic_reader_probe");
        }
        ready
    }

    pub(super) fn rearm_quic_fabric_reader(
        &mut self,
        receiver: ParticipantHandle,
        branch: FabricLocalBranch,
        has_protocol_work: bool,
    ) {
        let execution = &mut self.execution;
        if has_protocol_work
            || execution
                .runtime
                .fabric_branch_has_pending(branch, receiver)
        {
            execution
                .registry
                .rearm_quic_fabric_reader(receiver, branch);
        }
    }

    pub(super) fn retire_quic_receiver_branch(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
    ) {
        self.execution
            .registry
            .retire_quic_fabric_reader(receiver, branch);
        self.execution
            .registry
            .unbind_quic_data_receiver(receiver, branch);
        self.execution
            .runtime
            .retire_fabric_branch(branch, receiver);
    }

    pub(super) fn prepare_quic_data<T>(
        &mut self,
        grant: &ReaderGrant,
        receiver: ParticipantHandle,
        now: Instant,
        reliable: bool,
        project: impl FnOnce(crate::route::fabric::local::DataOffer<'_>) -> T,
    ) -> Option<(Option<T>, QuicRead<QuicDataReceipt>)> {
        use crate::shard::router::FabricOwner;
        let branch = grant.branch;
        let execution = &mut self.execution;
        let owner = execution.runtime.fabric_handoff_owner(branch, receiver);
        let publication = match owner {
            Some(FabricOwner::Local(publisher))
                if execution.fabric_publisher_authorized(publisher, branch.source()) =>
            {
                execution
                    .runtime
                    .local_fabric_publication(branch.source(), publisher)
            }
            Some(FabricOwner::Shard(binding)) => Some(binding.publication),
            _ => None,
        };
        let member = publication
            .and_then(|publication| execution.runtime.track_handle(publication))
            .is_some_and(|track| execution.runtime.receivers(track).contains(&receiver));
        if !member {
            return None;
        }
        let lease = if reliable {
            Some(execution.registry.reliable_receiver(
                receiver,
                branch,
                execution.fabric_unix_time(),
            )?)
        } else {
            None
        };
        let current = lease.map(|lease| lease.endpoint.branch);
        #[cfg(feature = "sim")]
        let mut repaired = None;
        let ((projection, expires, had_repair, route), fabric) =
            execution.runtime.with_fabric_data(
                branch,
                receiver,
                now,
                current,
                Some(&grant.port),
                |offer, route| {
                    let expires = offer.expires;
                    let had_repair = offer.repair.is_some();
                    #[cfg(feature = "sim")]
                    if had_repair && matches!(owner, Some(FabricOwner::Shard(_))) {
                        repaired =
                            pulsebeam_proto::data_record::wire_identity(offer.packet.payload())
                                .ok();
                    }
                    let projection = (!had_repair || reliable).then(|| project(offer));
                    (projection, expires, had_repair, route)
                },
            )?;
        Some((
            projection,
            QuicRead {
                route,
                expires,
                receipt: QuicDataReceipt {
                    fabric,
                    receiver,
                    lease,
                    had_repair,
                    #[cfg(feature = "sim")]
                    repaired,
                },
            },
        ))
    }

    pub(super) fn settle_quic_data(
        &mut self,
        read: QuicRead<QuicDataReceipt>,
        at: Instant,
        result: crate::route::fabric::local::DataWrite,
    ) -> bool {
        let QuicDataReceipt {
            fabric,
            receiver,
            lease,
            had_repair,
            #[cfg(feature = "sim")]
            repaired,
        } = read.receipt;
        let execution = &mut self.execution;
        let Some(handoff) = execution.runtime.settle_fabric_data(fabric, at, result) else {
            return false;
        };
        if let Some((request, lease)) = handoff.completed.zip(lease) {
            #[cfg(feature = "sim")]
            if handoff.written
                && let Some(fragment) = repaired
            {
                crate::sim_metrics::record_shard_data_repair(fragment);
            }
            execution.report_fabric_repair(
                receiver,
                lease,
                request,
                pulsebeam_proto::data_control::RepairStatus::HandedOff,
            );
        }
        handoff.written || !had_repair
    }

    pub(super) fn current_quic_grant(
        &self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
    ) -> Option<(super::participants::QuicGrant, u64)> {
        self.execution
            .current_quic_grant(connection, transport, association)
    }

    pub(super) fn quic_execution(&mut self) -> &mut ShardExecution {
        &mut self.execution
    }

    pub(super) fn receive_quic_data_control(
        &mut self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
        frame: pulsebeam_proto::state::NativeDataControl,
        now: Instant,
    ) {
        if self
            .current_quic_grant(connection, transport, association)
            .is_none()
        {
            return;
        }
        let execution = &mut self.execution;
        let Some(key) = execution.registry.resolve_transport(transport) else {
            return;
        };
        let Some(pulsebeam_proto::state::native_data_control::Endpoint::Subscriber(frame)) =
            frame.endpoint
        else {
            return;
        };
        let Some(lease) = execution.registry.quic_receiver_lease(key, frame.owned) else {
            return;
        };
        if let Some(feedback) =
            crate::participant::event::FabricSubscriberFeedback::decode(lease, &frame.record)
        {
            execution.observe_fabric_subscriber(key, feedback, now, Some(connection));
        }
    }

    pub(crate) fn observe_execution_time(&mut self, at: net::ReceiveTime) -> net::ReceiveTime {
        self.execution.wall.observe_execution(at)
    }

    pub(super) fn apply_updates_with_retirement(
        &mut self,
        budget: usize,
        owner: Option<&mut super::fabric_owner::FabricOwnerReceiver>,
        quic_update: impl FnMut(
            super::updates::QuicUpdate,
        ) -> Option<pulsebeam_runtime::sync::oneshot::Receiver<()>>,
    ) -> usize {
        self.updates
            .apply_with_retirement(&mut self.execution, budget, owner, quic_update)
    }

    pub(super) fn applied_update_generation(&self) -> u64 {
        self.updates.generation()
    }

    pub(super) fn install_worker_media(
        &mut self,
        install: &crate::route::fabric::WorkerMediaInstall,
    ) {
        self.execution.install_worker_media(install);
    }

    pub(super) fn receive_local_feedback(
        &mut self,
        feedback: super::fabric_owner::LocalFeedback,
        after: u64,
    ) {
        use super::fabric_owner::LocalFeedback;
        match feedback {
            LocalFeedback::Install { target, applied } => {
                self.execution.install_local_feedback(target, applied);
            }
            LocalFeedback::Await(target) => {
                if self
                    .execution
                    .runtime
                    .holds_feedback_residence(&target, after)
                {
                    self.execution.runtime.await_feedback(target);
                }
            }
            LocalFeedback::Bind(sender) => {
                if self
                    .execution
                    .runtime
                    .holds_feedback_residence(sender.target(), after)
                {
                    self.execution.runtime.bind_feedback(sender, Instant::now());
                }
            }
        }
    }

    pub(super) fn accept_network_data_expectation(
        &mut self,
        notice: crate::route::fabric::NetworkDataExpectation,
    ) -> bool {
        notice.parent.destination.shard() == self.execution.shard_id
            && self.execution.accept_network_data_expectation(notice)
    }

    pub(super) fn settle_unavailable_network_repair(
        &mut self,
        interest: crate::route::fabric::network_repair::Interest,
    ) {
        if interest.parent.destination.shard() == self.execution.shard_id {
            self.execution.settle_unavailable_network_repair(interest);
        }
    }

    pub(super) fn renew_publisher_interest(
        &mut self,
        lease: crate::route::fabric::PublisherInterest,
    ) {
        if lease.shard == self.execution.shard_id {
            self.execution
                .renew_publisher_interest(lease, Instant::now());
        }
    }

    pub(super) fn observe_publisher_data_expectation(
        &mut self,
        observation: &crate::route::fabric::PublisherObservation,
    ) {
        let now = Instant::now();
        if observation.route.shard == self.execution.shard_id && now < observation.expires {
            self.execution
                .observe_publisher_data_expectation(observation, now);
        }
    }

    pub(super) fn read_publisher_anchor(
        &mut self,
        publisher: crate::route::fabric::PublisherAnchor,
    ) -> Option<crate::route::fabric::PublisherPosition> {
        self.execution
            .sample_publisher_anchor(publisher, Instant::now())
    }

    pub(super) fn read_viewer_projection(
        &mut self,
        child: crate::route::fabric::LiveNetworkChild,
        expires: Instant,
    ) -> Option<crate::route::fabric::target_demand::Observation> {
        self.execution.sample_viewer_projection(child, expires)
    }

    pub(super) fn apply_live_relay(
        &mut self,
        change: crate::route::fabric::LiveRelayChange,
    ) -> bool {
        change.route().input.destination.shard() == self.execution.shard_id
            && self.execution.update_live_relay(change)
    }

    pub(super) fn apply_publisher_send(
        &mut self,
        change: crate::route::fabric::PublisherSendChange,
    ) -> bool {
        change.route().shard == self.execution.shard_id
            && self.execution.update_publisher_send(change)
    }

    pub(super) fn prepare_live_child(
        &mut self,
        child: crate::route::fabric::LiveNetworkChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<crate::route::fabric::LiveNetworkChild> {
        if child.destination.shard() != self.execution.shard_id {
            return None;
        }
        self.execution.install_live_network_child(child, lifetime)
    }

    pub(super) fn prepare_data_repair(
        &mut self,
        child: crate::route::fabric::network_repair::RepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<crate::route::fabric::network_repair::RepairChild> {
        if child.destination.shard() != self.execution.shard_id {
            return None;
        }
        self.execution.install_repair_network_child(child, lifetime)
    }

    pub(super) fn prepare_media_repair(
        &mut self,
        child: crate::route::fabric::network_repair::MediaRepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<crate::route::fabric::network_repair::MediaRepairChild> {
        if child.parent.destination.shard() != self.execution.shard_id {
            return None;
        }
        self.execution.install_media_repair_child(child, lifetime)
    }

    pub(super) fn locate_peer_repair(
        &mut self,
        lookup: crate::route::fabric::relay::PeerRepairLookup,
        result: pulsebeam_runtime::sync::oneshot::Sender<
            Option<crate::route::fabric::relay::LocatedRepair>,
        >,
    ) {
        if lookup.shard() == self.execution.shard_id {
            self.execution.begin_peer_repair_lookup(lookup, result);
        }
    }

    pub(super) fn refresh_peer_media(
        &mut self,
        lookup: crate::route::fabric::relay::MediaRepairLookup,
    ) {
        if lookup.parent.shard() == self.execution.shard_id {
            self.execution
                .forward_peer_media_refresh(lookup, Instant::now());
        }
    }

    pub(super) fn handoff_peer_repair(
        &mut self,
        handoff: crate::route::fabric::relay::PeerRepairHandoff,
    ) {
        if handoff.located.lookup.shard() == self.execution.shard_id {
            self.execution.send_peer_repair(handoff);
        }
    }

    #[cfg(test)]
    pub(crate) fn apply_updates(&mut self, budget: usize) -> usize {
        self.updates.apply(&mut self.execution, budget)
    }

    pub(super) fn rtc_owner_health(&self) -> std::io::Result<()> {
        if let Some(connection) = self
            .execution
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.lost_owner)
        {
            return Err(std::io::Error::other(format!(
                "RTC owner {connection} lost its retirement or UDP drain acknowledgment"
            )));
        }
        Ok(())
    }

    pub(crate) async fn update_readable(&mut self) -> bool {
        let Some(path) = &mut self.execution.registered_rtc_path else {
            return self.updates.readable().await;
        };
        if !path.retiring.is_empty() || !path.udp_cutoffs.is_empty() {
            return path.readable().await;
        }
        pulsebeam_runtime::select! {
            ready = self.updates.readable() => ready,
            ready = path.readable() => ready,
        }
    }

    pub(crate) fn prepare_rtc(&mut self, offer: rtc_install::Offer) {
        self.execution.prepare_rtc(offer);
        self.execution.retry_participant_effects();
    }

    pub(crate) fn activate_released_rtc(&mut self) -> usize {
        let activated = self.execution.activate_released_rtc();
        if activated != 0 {
            self.execution.retry_participant_effects();
        }
        activated
    }

    pub(super) fn on_network_fabric(
        &mut self,
        address: crate::route::NodeRouteAddress,
        ingress: pulsebeam_link::FabricIngress,
        now: Instant,
        arrival: Instant,
        image: crate::route::fabric::NetworkPacket,
    ) {
        let repair = ingress.purpose == pulsebeam_link::FabricPurpose::RepairOnly;
        let (ingress, image) = if repair {
            if image.window.profile() != pulsebeam_core::fabric::Profile::Data {
                let Some(repaired) = self
                    .execution
                    .runtime
                    .take_media_repair(address, ingress, image, now)
                else {
                    return;
                };
                repaired
            } else {
                self.execution
                    .receive_network_repair(address, ingress, now, image);
                return;
            }
        } else {
            (ingress, image)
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
        let result = self
            .execution
            .runtime
            .offer_live_network(address, ingress, now, arrival, image);
        if let Ok(report) = result
            && let Some(source) = self.execution.runtime.network_fabric_source(address)
        {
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
                    Self::record_wan_capture_age(
                        self.execution.global_clock.as_ref(),
                        capture,
                        arrival,
                        "ingress",
                    );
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
                if let Some(interest) = self
                    .execution
                    .runtime
                    .observe_network_media_position(address, ingress, position, omitted, now)
                {
                    self.execution.pipeline.push_network_media_repair(interest);
                }
                self.execution.dispatch_fabric_rtp_ready(source, now);
                if profile == pulsebeam_core::fabric::Profile::Vp9 {
                    self.execution
                        .refresh_after_fabric_offer(source, now, &report);
                }
            } else if report.enqueued != 0 {
                self.execution.dispatch_fabric_data_ready(source, now);
            }
        }
    }

    fn record_wan_capture_age(
        clock: Option<&crate::clock::reference::ShardClock>,
        capture: pulsebeam_clock::deadline::Timing,
        observed_at: Instant,
        stage: &'static str,
    ) {
        use pulsebeam_clock::{deadline, domain::Quality};
        let age = clock.and_then(|clock| {
            let reference = clock.estimate_at(observed_at)?;
            let uncertainty_ns = reference.uncertainty_ns?;
            let now = deadline::Timing {
                instant: reference.global,
                absolute_uncertainty_ns: Some(uncertainty_ns),
                quality: Quality::Synchronized,
            };
            deadline::capture_age(capture, now).ok().flatten()
        });
        let limit = crate::route::fabric::network_repair::MAX_REPAIR_LIFETIME;
        if let Some(age) = age
            && let Ok(latest) = u64::try_from(age.latest.as_nanos())
            && std::time::Duration::from_nanos(latest) < limit
        {
            metrics::histogram!("wan_capture_age_upper_seconds", "stage" => stage)
                .record(std::time::Duration::from_nanos(latest).as_secs_f64());
        } else {
            metrics::counter!("wan_capture_age_inconclusive", "stage" => stage).increment(1);
        }
    }

    #[cfg(test)]
    pub(crate) fn on_tcp_ingress(&mut self, event: crate::ice_tcp::TcpIngress) {
        use crate::ice_tcp::TcpIngress;
        let route = event.route();
        match event {
            TcpIngress::Adopt { ref first_stun, .. }
                if !self
                    .execution
                    .registry
                    .accepts_tcp_bootstrap(route, &first_stun.packet) =>
            {
                if let TcpIngress::Adopt { reply, .. } = event {
                    let _ = reply.send(false);
                }
            }
            TcpIngress::Frame(_)
                if !route.connection.zip(route.recipient).is_some_and(
                    |(connection, recipient)| {
                        self.execution.registry.resolves_addressed_rtc(
                            crate::ice_aliases::Target {
                                address: route.address,
                                connection,
                            },
                            recipient,
                        )
                    },
                ) => {}
            TcpIngress::WriteCompleted { completion, .. } => {
                if self.execution.finish_tcp_write(route, completion.ticket) {
                    self.execution
                        .dispatch_rtc_ingress(RtcIngress::Write(RtcWriteResult::Tcp {
                            route,
                            completion,
                        }));
                }
            }
            TcpIngress::Closed {
                mut completions, ..
            } => {
                completions
                    .retain(|completion| self.execution.finish_tcp_write(route, completion.ticket));
                self.execution
                    .dispatch_rtc_ingress(RtcIngress::TcpClosed { route, completions });
            }
            _ => self.execution.dispatch_rtc_ingress(event.into()),
        }
    }

    pub(crate) fn flush_stream_buffers(&mut self, now: Instant, budget: usize) -> usize {
        self.execution.flush_stream_buffers(now, budget)
    }

    pub(crate) fn flush_participant_events(&mut self, budget: usize) -> usize {
        self.execution.flush_participant_events(budget)
    }

    pub(crate) fn has_pending_events(&self) -> bool {
        self.execution.has_pending_events()
    }

    pub(crate) fn pop_shard_event(&mut self) -> Option<ShardEvent> {
        self.execution.pop_shard_event()
    }

    pub(crate) fn participant_count(&self) -> usize {
        self.execution.participant_count()
    }

    #[cfg(test)]
    pub(crate) fn fixture_remote_residence(&mut self, publication: crate::entity::PublicationKey) {
        self.execution.runtime.install_track(publication, None);
    }

    #[cfg(test)]
    pub(crate) fn fixture_mirror(&mut self, source: crate::route::fabric::PublicationSource) {
        self.execution
            .runtime
            .install_remote_track(source.publication, source.publisher, 0)
            .unwrap();
    }

    #[cfg(test)]
    pub(crate) fn has_publication_receiver(
        &self,
        publication: crate::entity::PublicationKey,
        connection: crate::entity::ConnectionId,
    ) -> bool {
        let Some(track) = self.execution.runtime.track_handle(publication) else {
            return false;
        };
        let Some(receiver) = self.execution.registry.resolve_connection(connection) else {
            return false;
        };
        self.execution.runtime.receivers(track).contains(&receiver)
    }

    pub(crate) fn next_timer_deadline(&mut self) -> Option<Instant> {
        self.execution
            .next_timer_deadline()
            .into_iter()
            .chain(self.execution.ready_rtc_fabric.next_action(Instant::now()))
            .min()
    }

    pub(super) fn poll_registered_rtc(&mut self) {
        let now = Instant::now();
        self.execution.fire_timers(now);
        self.execution.poll_registered_rtc();
        self.execution.drive_rtc_fabric_readers(now);
    }
}

impl ShardExecution {
    pub(super) fn prepare_quic_rtp<T>(
        &mut self,
        grant: &ReaderGrant,
        receiver: ParticipantHandle,
        now: Instant,
        project: impl FnOnce(crate::route::fabric::local::RtpOffer<'_>) -> T,
    ) -> Option<(T, QuicRead<FabricRtpReceipt>)> {
        let branch = grant.branch;
        if !self.quic_rtp_branch_live(branch, receiver) {
            return None;
        }
        let ((projection, expires, route), receipt) = self.runtime.with_fabric_rtp(
            branch,
            receiver,
            now,
            Some(&grant.port),
            |offer, route| {
                let expires = offer.expires;
                (project(offer), expires, route)
            },
        )?;
        Some((
            projection,
            QuicRead {
                route,
                expires,
                receipt,
            },
        ))
    }

    pub(super) fn settle_quic_rtp(&mut self, read: QuicRead<FabricRtpReceipt>) {
        let _settled = self.runtime.accept_fabric_rtp(read.receipt);
        #[cfg(feature = "sim")]
        if _settled
            && self
                .runtime
                .is_shard_fabric_source(read.route.key().0.source())
        {
            crate::sim_metrics::record_routing_counter("fabric_quic_rtp_shard_enqueued");
        }
    }

    #[cfg(test)]
    pub(super) fn admit_quic_rtp(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
        now: Instant,
        write: impl FnOnce(
            u64,
            PacketView<'_>,
            crate::route::fabric::local::OutputEvidence,
        ) -> Result<(), ()>,
    ) -> Result<Option<()>, ()> {
        let Some(port) = self.runtime.fabric_read_port(branch, receiver) else {
            return Ok(None);
        };
        let grant = ReaderGrant { branch, port };
        let Some((result, read)) = self.prepare_quic_rtp(&grant, receiver, now, |offer| {
            write(offer.sequence, offer.packet, offer.evidence)
        }) else {
            return Ok(None);
        };
        result?;
        self.settle_quic_rtp(read);
        Ok(Some(()))
    }

    fn install_quic_rtp_branch(
        &mut self,
        receiver: ParticipantHandle,
        publication: crate::entity::PublicationKey,
        emission: Emission,
        target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    ) -> Option<FabricLocalBranch> {
        if !self
            .fabric_unix_time()
            .is_some_and(|now| self.registry.current_quic_owner_authorized(receiver, now))
        {
            return None;
        }
        let track = self.runtime.track_handle(publication)?;
        let source = self.runtime.fabric_source_for_track(track)?;
        if !self.runtime.receivers(track).contains(&receiver) {
            return None;
        }
        if let Some(publisher) = self.runtime.source_origin(track) {
            if !self.fabric_publisher_authorized(publisher, source) {
                return None;
            }
        } else if !self.runtime.is_shard_fabric_source(source) {
            let source_emission = self.runtime.fabric_emission(source)?;
            if !source_emission.fits(emission) {
                return None;
            }
            if target.is_none()
                && let Some(branch) = self.runtime.remote_fabric_branch(source, receiver)
            {
                return Some(branch);
            }
            if source_emission.profile() != pulsebeam_core::fabric::Profile::H264
                || !source_emission.supports_wan_video_projection()
                || !self.runtime.is_windowed_network_fabric_source(source)
            {
                return None;
            }
            if target.is_some() {
                // The network route initially reserves a whole branch for
                // each authorized receiver. QUIC uses one selected branch.
                self.runtime
                    .retire_unbound_network_video_branch(source, receiver);
            }
        }
        self.runtime
            .install_fabric_branch(track, source, receiver, emission, target)
    }

    pub(super) fn quic_rtp_branch_live(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
    ) -> bool {
        use crate::shard::router::FabricOwner;
        if !self
            .fabric_unix_time()
            .is_some_and(|now| self.registry.current_quic_owner_authorized(receiver, now))
            || !self
                .runtime
                .fabric_branch_track(branch)
                .is_some_and(|track| self.runtime.receivers(track).contains(&receiver))
        {
            return false;
        }
        match self.runtime.fabric_handoff_owner(branch, receiver) {
            Some(FabricOwner::Local(publisher)) => {
                self.fabric_publisher_authorized(publisher, branch.source())
            }
            Some(FabricOwner::Shard(_) | FabricOwner::Network) => true,
            None => false,
        }
    }

    fn ingest_quic_media_packet(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        ingress: crate::rtp::fabric_ingress::QuicRtpIngress,
        packet: &pulsebeam_core::fabric::BorrowedPacket<'_>,
        now: Instant,
    ) {
        if !self.fabric_publisher_authorized(publisher, source)
            || self
                .runtime
                .local_fabric_publication(source, publisher)
                .is_none_or(|publication| {
                    self.runtime.track_handle(publication).is_none_or(|track| {
                        !self.has_receiver_demand(track) && !self.has_publisher_interest(track, now)
                    })
                })
        {
            return;
        }
        let Ok(input) = ingress.prepare_packet(now.into_std(), packet) else {
            return;
        };
        let reference = self.global_clock.as_mut().and_then(|clock| clock.now(now));
        if let Ok(report) =
            self.runtime
                .offer_fabric_media(source, publisher, now, &input, reference.as_ref())
        {
            self.dispatch_fabric_rtp_ready(source, now);
            self.refresh_after_fabric_offer(source, now, &report);
        }
    }

    #[cfg(test)]
    pub(super) fn new(
        shard_id: crate::id::ShardId,
        max_gso_segments: usize,
        shard_count: usize,
        wall: WallAnchor,
    ) -> Self {
        debug_assert!(shard_count > 0);
        let mut execution = Self::with_media(shard_id, wall, Default::default());
        execution.registry.fixture_gso_segments = max_gso_segments;
        execution
    }

    fn with_media(
        shard_id: crate::id::ShardId,
        wall: WallAnchor,
        media: pulsebeam_fabric::media::worker::WorkerMedia,
    ) -> Self {
        let runtime = ShardRuntime::with_media(shard_id, media);
        Self {
            shard_id,
            registry: ParticipantRegistry::new(shard_id),
            prepared_rtc: Vec::new(),
            registered_rtc_path: None,
            deferred_effects: Default::default(),
            pending_publisher_lookups: Vec::new(),
            wan_vp9_followups: BTreeSet::new(),
            runtime,
            publisher_interests: Vec::new(),
            #[cfg(test)]
            timers: TimerWheel::new(PARTICIPANT_CAPACITY_HINT),
            dirty: DirtyTracker::with_capacity(PARTICIPANT_CAPACITY_HINT),
            ready_rtc_fabric: RtcFabricReaders::default(),
            #[cfg(test)]
            udp_send_batch: GsoSendBatch::preallocated(),
            #[cfg(test)]
            tcp_writes: HashMap::new(),
            pipeline: EventPipeline::with_capacity(PARTICIPANT_CAPACITY_HINT),
            wall,
            global_clock: None,
        }
    }

    fn poll_registered_rtc(&mut self) {
        let Some(path) = &mut self.registered_rtc_path else {
            return;
        };
        path.collect_starts();
        path.collect_retirements();
        if path.lost_owner.is_some() {
            return;
        }
        let ready = path.absorb_output(&mut self.pipeline);
        for (publisher, event) in ready.rtp {
            match event {
                RtpOwnerEvent::Offered(offers) => {
                    self.install_rtp_publication_offers(publisher, *offers);
                }
                RtpOwnerEvent::Attached(installed) => {
                    self.finish_rtp_publication(publisher, *installed);
                }
            }
        }
        for (destination, binding) in ready.bindings {
            self.settle_managed_rtp_binding(destination, binding);
        }
        for (destination, result) in ready.data {
            self.settle_resident_data(destination, result);
        }
        for (destination, outcome) in ready.downshifts {
            self.settle_wan_downshift(destination, outcome);
        }
        for (destination, admission) in ready.admissions {
            self.settle_registered_rtp_admission(destination, admission);
        }
        for destination in ready.tcp_write_completed {
            if let Some(branch) = self
                .registered_whep(destination)
                .and_then(|whep| whep.branch)
            {
                self.queue_registered_rtp_offer(destination, branch, Instant::now());
            }
        }
        for destination in ready.retry_media {
            if let Some(owner) = self
                .registered_rtc_path
                .as_mut()
                .and_then(|path| path.live_owner(destination))
            {
                for branch in std::mem::take(&mut owner.blocked_rtp) {
                    self.schedule_rtc_fabric_reader(branch, destination);
                }
            }
        }
    }

    fn registered_udp_live(
        runtime: &ShardRuntime,
        registry: &mut ParticipantRegistry,
        owners: &RegisteredRtcOwners,
        receiver: ParticipantHandle,
        handoff: Option<UdpHandoff>,
        unix_now: Option<u64>,
    ) -> bool {
        if let Some(handoff) = handoff {
            return Self::authorize_media_handoff(
                runtime,
                registry,
                handoff.permit,
                unix_now,
                Some(owners),
            );
        }
        owners.get(receiver).is_some_and(|owner| {
            owner.authorizes_io() && registry.resolve_transport(owner.address) == Some(receiver)
        })
    }

    fn publisher_output_authority(
        runtime: &ShardRuntime,
        registry: &mut ParticipantRegistry,
        owners: Option<&RegisteredRtcOwners>,
        receiver: ParticipantHandle,
        branch: FabricLocalBranch,
    ) -> Option<PublisherOutputAuthority> {
        use crate::shard::router::FabricOwner;
        let source = branch.source();
        match runtime.fabric_handoff_owner(branch, receiver)? {
            FabricOwner::Local(publisher) if registry.is_quic_owner(publisher) => {
                let (association, publication) =
                    match runtime.quic_data_association(source, publisher) {
                        Some(association) => (association, None),
                        None => {
                            let (association, authority) =
                                runtime.quic_media_authority(source, publisher)?;
                            (association, Some(authority.clone()))
                        }
                    };
                Some(PublisherOutputAuthority::Native(
                    registry
                        .quic_output_authority(publisher, association)?
                        .clone(),
                    publication,
                ))
            }
            FabricOwner::Local(publisher) => {
                let publication = runtime.rtc_publisher_authority(source, publisher).cloned();
                if let Some(owner) = owners.and_then(|owners| owners.get(publisher)) {
                    Some(PublisherOutputAuthority::Rtc(
                        owner.authority.clone(),
                        publication?,
                    ))
                } else {
                    let lifetime = registry.resolve_mut(publisher)?.output_lifetime();
                    Some(PublisherOutputAuthority::Snapshot(lifetime, publication))
                }
            }
            FabricOwner::Shard(_) | FabricOwner::Network => {
                Some(PublisherOutputAuthority::Federated)
            }
        }
    }

    fn fence_rtc_output(&mut self) {
        let unix_now = self.fabric_unix_time();
        let Some(path) = &mut self.registered_rtc_path else {
            return;
        };
        for (handle, owner) in &path.owners {
            let Some(write) = owner.link.active_udp() else {
                continue;
            };
            if !Self::registered_udp_live(
                &self.runtime,
                &mut self.registry,
                &path.owners,
                handle,
                write.handoff,
                unix_now,
            ) {
                write.drain.request_cutoff();
                path.udp_cutoffs
                    .push((owner.who.connection_id, write.drain));
            }
        }
    }

    pub(super) fn finish_registered_udp_cutoff(&mut self) -> bool {
        let Some(path) = &mut self.registered_rtc_path else {
            return true;
        };
        path.udp_cutoffs.retain(|(connection, drain)| {
            if drain.is_lost() {
                path.lost_owner = Some(*connection);
            }
            !drain.is_settled()
        });
        path.lost_owner.is_none() && path.udp_cutoffs.is_empty()
    }

    #[cfg(test)]
    fn drain_participant_network(
        &mut self,
        key: ParticipantHandle,
        submit: &mut InlineUdpSubmit<'_>,
        can_submit: &mut bool,
    ) -> std::io::Result<bool> {
        loop {
            let Some(participant) = self.registry.resolve_mut(key) else {
                return Ok(false);
            };
            participant.drain_network(&mut self.udp_send_batch);
            if !participant.network_pending() {
                return Ok(false);
            }
            if !*can_submit {
                return Ok(true);
            }
            self.flush_udp(submit, Instant::now())?;
            *can_submit = self.udp_send_batch.is_empty();
            if !*can_submit {
                return Ok(true);
            }
        }
    }

    #[cfg(test)]
    fn dispatch_protected_write(&mut self, key: ParticipantHandle, ticket: Handoff) {
        let unix_now = self.fabric_unix_time();
        let authorized = Self::authorize_media_handoff(
            &self.runtime,
            &mut self.registry,
            ticket,
            unix_now,
            self.registered_rtc_path.as_ref().map(|path| &path.owners),
        );
        if let Some(participant) = self.registry.resolve_mut(key)
            && let Some((route, retirement)) = participant.dispatch_handoff(ticket, authorized)
        {
            self.tcp_writes.insert(
                ticket.destination,
                ActiveTcpWrite {
                    route,
                    ticket,
                    retirement,
                },
            );
        }
    }

    #[cfg(test)]
    fn finish_tcp_write(&mut self, route: crate::ice_tcp::FlowRoute, ticket: Handoff) -> bool {
        let exact = self
            .tcp_writes
            .get(&ticket.destination)
            .is_some_and(|active| active.route == route && active.ticket == ticket);
        if exact {
            self.tcp_writes.remove(&ticket.destination);
        }
        exact
    }

    pub(super) fn fence_udp_writes(&mut self) {
        self.fence_rtc_output();
        #[cfg(test)]
        {
            let unix_now = self.fabric_unix_time();
            let registered = self.registered_rtc_path.as_ref().map(|path| &path.owners);
            let inline = self.udp_send_batch.fence(|ticket| {
                Self::authorize_media_handoff(
                    &self.runtime,
                    &mut self.registry,
                    ticket,
                    unix_now,
                    registered,
                )
            });
            self.resolve_media_submissions(inline.completions);
        }
    }

    pub(super) fn fence_tcp_writes(&mut self) -> Vec<crate::ice_tcp::WriterRetirement> {
        let unix_now = self.fabric_unix_time();
        let registered = self.registered_rtc_path.as_ref().map(|path| &path.owners);
        #[cfg(test)]
        let fixture_writes = self
            .tcp_writes
            .values()
            .map(|active| (active.ticket, active.retirement.clone()));
        #[cfg(not(test))]
        let fixture_writes = std::iter::empty();
        let writes = fixture_writes.chain(
            registered
                .into_iter()
                .flat_map(|owners| owners.values())
                .filter_map(|owner| owner.link.active_tcp())
                .map(|active| (active.ticket, active.writer)),
        );
        writes
            .filter_map(|(ticket, retirement)| {
                if retirement.is_retired()
                    || Self::authorize_media_handoff(
                        &self.runtime,
                        &mut self.registry,
                        ticket,
                        unix_now,
                        registered,
                    )
                {
                    return None;
                }
                retirement.cancel();
                Some(retirement)
            })
            .collect()
    }

    #[cfg(test)]
    fn flush_udp(
        &mut self,
        submit: &mut InlineUdpSubmit<'_>,
        now: Instant,
    ) -> std::io::Result<bool> {
        let unix_now = self.fabric_unix_time();
        let runtime = &self.runtime;
        let registry = &mut self.registry;
        let registered = self.registered_rtc_path.as_ref().map(|path| &path.owners);
        let submission = submit(&mut self.udp_send_batch, now, &mut |handoff| {
            Self::authorize_media_handoff(runtime, registry, handoff, unix_now, registered)
        })?;
        self.resolve_media_submissions(submission.completions);
        Ok(submission.accepted != 0)
    }

    #[cfg(test)]
    fn resolve_media_submissions(
        &mut self,
        completions: impl IntoIterator<Item = net::UdpCompletion<Handoff>>,
    ) {
        for completion in completions {
            if let Some(result) = Self::media_submission_result(completion) {
                self.dispatch_rtc_ingress(RtcIngress::Write(result));
            }
        }
    }

    #[cfg(test)]
    fn media_submission_result(completion: net::UdpCompletion<Handoff>) -> Option<RtcWriteResult> {
        let permit = completion.permit?;
        let ticket = completion.ticket?;
        #[cfg(feature = "sim")]
        if completion.outcome == net::UdpOutcome::Submitted {
            crate::sim_metrics::record_fabric_udp_submission(completion.segment_size);
        }
        Some(RtcWriteResult::Udp {
            handoff: UdpHandoff { permit, ticket },
            outcome: completion.outcome,
        })
    }

    fn authorize_media_handoff(
        runtime: &ShardRuntime,
        registry: &mut ParticipantRegistry,
        handoff: Handoff,
        unix_now: Option<u64>,
        registered: Option<&RegisteredRtcOwners>,
    ) -> bool {
        use crate::shard::router::FabricOwner;
        let Some(receiver) = registry.resolve_transport(handoff.destination) else {
            return false;
        };
        let allowed = match runtime.fabric_handoff_owner(handoff.branch, receiver) {
            Some(FabricOwner::Local(publisher)) if registry.is_quic_owner(publisher) => runtime
                .quic_media_association(handoff.branch.source(), publisher)
                .zip(unix_now)
                .is_some_and(|(association, now)| {
                    registry.quic_owner_authorized(publisher, association, now)
                }),
            Some(FabricOwner::Local(publisher)) => {
                let source = handoff.branch.source();
                if let Some(owner) = registered.and_then(|owners| owners.get(publisher)) {
                    owner.authorizes_source(runtime, source)
                } else {
                    runtime
                        .rtc_publisher_authority(source, publisher)
                        .is_none_or(MediaAuthority::authorizes_now)
                        && registry
                            .resolve_mut(publisher)
                            .is_some_and(|owner| owner.fabric_source_authorized(source))
                }
            }
            Some(FabricOwner::Shard(_) | FabricOwner::Network) => true,
            None => false,
        };
        if !allowed || !runtime.fabric_ingress_live(handoff.branch, handoff.ingress) {
            return false;
        }
        if let Some(owner) = registered.and_then(|owners| owners.get(receiver)) {
            return owner.authorizes_io()
                && owner.who.handle == receiver
                && (owner
                    .link
                    .active_udp()
                    .and_then(|write| write.handoff)
                    .is_some_and(|queued| queued.permit == handoff)
                    || owner.link.active_tcp().is_some_and(|write| {
                        write.route.address == handoff.destination && write.ticket == handoff
                    }))
                && owner.owns_rtp_branch(handoff.branch);
        }
        registry.resolve_mut(receiver).is_some_and(|receiver| {
            receiver.fabric_io_authorized()
                && receiver.owns_handoff(handoff)
                && runtime
                    .fabric_branch_video_source(handoff.branch)
                    .is_none_or(|(track, encoding)| {
                        runtime
                            .fabric_branch_target(handoff.branch)
                            .is_some_and(|target| {
                                receiver.fabric_video_output_selects(
                                    handoff.branch,
                                    track,
                                    encoding,
                                    target,
                                )
                            })
                    })
        })
    }

    pub(super) fn sample_viewer_projection(
        &mut self,
        child: crate::route::fabric::LiveNetworkChild,
        mut expires: Instant,
    ) -> Option<crate::route::fabric::target_demand::Observation> {
        use crate::route::fabric::{local::ViewerDemand, target_demand::Observation};

        let now = Instant::now();
        if now >= expires || child.destination.shard() != self.shard_id {
            return None;
        }
        let runtime = &self.runtime;
        let projection = runtime.sample_viewer_projection(child, |destination, branch| {
            if let Some(owner) = self
                .registered_rtc_path
                .as_ref()
                .and_then(|path| path.owners.get(destination))
            {
                if !owner.authorizes_io() || !owner.owns_rtp_branch(branch) {
                    return ViewerDemand::Unauthorized;
                }
                let Some(&replacement) = owner.staged_wan.get(&branch) else {
                    return ViewerDemand::Include;
                };
                let allowed_targets = owner
                    .managed_rtp
                    .get(&replacement)
                    .and_then(|route| route.fact.wan_targets)
                    .filter(|&(_, until)| now < until)
                    .map(|(targets, until)| {
                        expires = expires.min(until);
                        targets
                    });
                return ViewerDemand::Staged {
                    replacement,
                    allowed_targets,
                };
            }
            let Some(receiver) = self
                .registry
                .resolve_mut(destination)
                .filter(|receiver| receiver.fabric_io_authorized())
            else {
                return ViewerDemand::Unauthorized;
            };
            let Some(replacement) = receiver.staged_fabric_replacement(branch) else {
                return ViewerDemand::Include;
            };
            let allowed_targets = runtime
                .fabric_branch_video_source(branch)
                .and_then(|(track, _)| receiver.wan_allowed_targets(track, now))
                .map(|(targets, ladder_expires)| {
                    expires = expires.min(ladder_expires);
                    targets
                });
            ViewerDemand::Staged {
                replacement,
                allowed_targets,
            }
        });
        Some(Observation {
            projection,
            expires,
        })
    }

    fn update_live_relay(&mut self, change: crate::route::fabric::LiveRelayChange) -> bool {
        use crate::route::fabric::LiveRelayChange;
        match change {
            LiveRelayChange::Install(relay) => {
                self.runtime.install_live_relay(Instant::now(), relay)
            }
            LiveRelayChange::Retire(relay) => self.runtime.retire_live_relay(&relay),
            LiveRelayChange::Demand(route, demand) => {
                self.runtime
                    .apply_relay_demand(Instant::now(), &route, demand)
            }
        }
    }

    fn install_live_network_child(
        &mut self,
        child: crate::route::fabric::LiveNetworkChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<crate::route::fabric::LiveNetworkChild> {
        let track = self.runtime.track_handle(child.publication)?;
        let unix_now = self.fabric_unix_time();
        if !self.runtime.receivers(track).iter().all(|&member| {
            if self.registry.is_quic_owner(member) {
                unix_now.is_some_and(|now| self.registry.current_quic_owner_authorized(member, now))
            } else {
                Self::rtc_fabric_io_authorized(
                    &mut self.registry,
                    self.registered_rtc_path.as_deref(),
                    member,
                )
            }
        }) {
            return None;
        }
        let installed = self.runtime.install_live_network_child(child, lifetime)?;
        self.wake_installed_fabric_receivers(track, child.publication);
        Some(installed)
    }

    fn notify_quic_fabric_change(
        &mut self,
        track: crate::keys::TrackHandle,
        publication: crate::entity::PublicationKey,
    ) {
        for &member in self.runtime.receivers(track) {
            self.registry.quic_fabric_changed(member, publication);
        }
    }

    fn wake_installed_fabric_receivers(
        &mut self,
        track: crate::keys::TrackHandle,
        publication: crate::entity::PublicationKey,
    ) {
        if publication.kind() != crate::entity::TrackKind::Data {
            self.bind_installed_fabric_rtp_receivers(track, publication);
        } else {
            for member in self.runtime.receivers(track).to_vec() {
                if self.registry.quic_fabric_changed(member, publication) {
                    continue;
                }
                if let Some(owner) = self.registered_rtc(member) {
                    owner.send(RtcControl::WakeDataReceiver(publication));
                } else if let Some(receiver) = self.registry.resolve_mut(member) {
                    receiver.wake_fabric_receiver(publication);
                    self.dirty.mark(member, receiver);
                }
            }
        }
    }

    fn record_relay_data_outcome(&self, outcome: crate::route::fabric::local::PropagationOutcome) {
        use crate::route::fabric::local::PropagationOutcome;
        let outcome = match outcome {
            PropagationOutcome::Confirmed => "confirmed",
            PropagationOutcome::Failed => "failed",
            PropagationOutcome::Unknown => "unknown",
        };
        metrics::counter!("fabric_relay_data_expectation_outcome", "outcome" => outcome)
            .increment(1);
    }

    fn data_publisher_source(
        &self,
        publisher: crate::route::fabric::DataPublisher,
    ) -> Option<(ParticipantHandle, FabricSourceHandle)> {
        use crate::entity::TrackKind;
        if publisher.publication.kind() != TrackKind::Data {
            return None;
        }
        let participant = self.registry.resolve_connection(publisher.connection)?;
        let track = self.runtime.track_handle(publisher.publication)?;
        let source = self.runtime.fabric_source_for_track(track)?;
        if self.runtime.fabric_incarnation(source) != Some(publisher.incarnation)
            || self.runtime.local_fabric_publication(source, participant)
                != Some(publisher.publication)
        {
            return None;
        }
        Some((participant, source))
    }

    fn observe_publisher_data_expectation(
        &mut self,
        observation: &crate::route::fabric::PublisherObservation,
        now: Instant,
    ) {
        let Some((participant, source)) = observation
            .route
            .publisher
            .data_publisher()
            .and_then(|publisher| self.data_publisher_source(publisher))
        else {
            return;
        };
        if self.fabric_publisher_authorized(participant, source)
            && self
                .runtime
                .observe_publisher_data_expectation(source, observation, now)
        {
            use pulsebeam_fabric::media::expectation::Path;
            self.record_relay_data_outcome(observation.outcome);
            for pending in &mut self.pending_publisher_lookups {
                if pending.lookup.request.fragment.unit_seq == observation.unit.unit_seq
                    && pending.lookup.route.matches(&observation.route)
                {
                    pending.due = now;
                }
            }
        }
    }

    fn has_receiver_demand(&self, track: crate::keys::TrackHandle) -> bool {
        self.runtime.remote_receiver_demand(track) || !self.runtime.receivers(track).is_empty()
    }

    fn has_publisher_interest(&self, track: crate::keys::TrackHandle, now: Instant) -> bool {
        self.publisher_interests
            .iter()
            .any(|entry| entry.track == track && now < entry.lease.expires)
    }

    fn renew_publisher_interest(
        &mut self,
        lease: crate::route::fabric::PublisherInterest,
        now: Instant,
    ) {
        if now >= lease.expires {
            return;
        }
        let Some((participant, _)) = self.authorized_rtp_publisher_source(lease.publisher) else {
            return;
        };
        let Some(track) = self.runtime.track_handle(lease.publisher.publication) else {
            return;
        };
        if let Some(current) = self
            .publisher_interests
            .iter_mut()
            .find(|entry| entry.track == track)
        {
            if current.lease.publisher == lease.publisher {
                current.lease.expires = current.lease.expires.max(lease.expires);
                return;
            }
            *current = ActivePublisherInterest {
                track,
                lease,
                refresh_at: now,
                refreshed_live_path: false,
            };
        } else if self.publisher_interests.len() < MAX_PUBLISHER_INTERESTS {
            self.publisher_interests.push(ActivePublisherInterest {
                track,
                lease,
                refresh_at: now,
                refreshed_live_path: false,
            });
        } else {
            return;
        }
        self.dispatch_rtc_control_to_handle(
            participant,
            ParticipantInput::RtpDemand {
                publication: lease.publisher.publication,
                demanded: true,
            },
        );
    }

    fn advance_publisher_interests(&mut self, now: Instant) {
        let unix_now = self.fabric_unix_time();
        let mut index = 0;
        while let Some(entry) = self.publisher_interests.get(index) {
            let ActivePublisherInterest {
                track,
                lease,
                refresh_at,
                refreshed_live_path,
            } = *entry;
            if now >= lease.expires {
                self.publisher_interests.swap_remove(index);
                if !self.has_receiver_demand(track)
                    && let Some((participant, _)) = self.rtp_publisher_source(lease.publisher)
                {
                    self.dispatch_rtc_control_to_handle(
                        participant,
                        ParticipantInput::RtpDemand {
                            publication: lease.publisher.publication,
                            demanded: false,
                        },
                    );
                }
                continue;
            }
            if now >= refresh_at {
                let Some((publisher, source)) =
                    self.authorized_rtp_publisher_source(lease.publisher)
                else {
                    self.publisher_interests.swap_remove(index);
                    continue;
                };
                if let Some(interest) = self.publisher_interests.get_mut(index) {
                    interest.refresh_at = now
                        .checked_add(crate::track::KEYFRAME_DEBOUNCE)
                        .unwrap_or(lease.expires);
                }
                let live_path = self.runtime.has_live_publisher_path(source, now);
                if live_path && refreshed_live_path {
                    index = index.saturating_add(1);
                    continue;
                }
                let registry = &mut self.registry;
                let dirty = &mut self.dirty;
                let rtc = self.registered_rtc_path.as_deref();
                let refreshed =
                    self.runtime
                        .request_interested_publisher_refresh(source, now, |ssrc| {
                            Self::deliver_fabric_refresh(
                                registry,
                                dirty,
                                rtc,
                                (now, unix_now),
                                source,
                                publisher,
                                ssrc,
                            )
                        });
                // Initial feedback establishes a real window, which may arrive
                // before any child can see the keyframe. Request one more once
                // a downstream WAN route can actually carry it.
                if let Some(interest) = self.publisher_interests.get_mut(index) {
                    interest.refreshed_live_path = live_path && refreshed;
                }
            }
            index = index.saturating_add(1);
        }
    }

    pub(super) fn sample_publisher_anchor(
        &mut self,
        publisher: crate::route::fabric::PublisherAnchor,
        now: Instant,
    ) -> Option<crate::route::fabric::PublisherPosition> {
        if let Some(data) = publisher.data_publisher() {
            return Some(crate::route::fabric::PublisherPosition {
                sequence: self.data_publisher_anchor(data)?,
                timing: None,
                ladder: None,
            });
        }
        let (participant, source) = self.rtp_publisher_source(publisher)?;
        if !self.fabric_publisher_authorized(participant, source) {
            return None;
        }
        let mut position = self.runtime.fabric_sequence_anchor(source, now)?;
        if publisher.emission.profile() == pulsebeam_core::fabric::Profile::Vp9
            && position.ladder.is_none()
            && let Some((_, encoding)) = self.runtime.fabric_dd_source(source)
            && let Some(owner) = self.registry.resolve_mut(participant)
        {
            position.ladder = owner.measured_fabric_ladder(source, encoding);
        }
        position.ladder = position
            .ladder
            .filter(|ladder| ladder.through <= position.sequence);
        Some(position)
    }

    fn rtp_publisher_source(
        &self,
        publisher: crate::route::fabric::PublisherAnchor,
    ) -> Option<(ParticipantHandle, FabricSourceHandle)> {
        if !publisher.emission.supports_wan_rtp() {
            return None;
        }
        let participant = self.registry.resolve_connection(publisher.connection)?;
        let source = self
            .runtime
            .fabric_source_for_track(self.runtime.track_handle(publisher.publication)?)?;
        if self.runtime.local_fabric_publication(source, participant) != Some(publisher.publication)
            || self.runtime.fabric_incarnation(source) != Some(publisher.incarnation)
            || self.runtime.fabric_emission(source) != Some(publisher.emission)
        {
            return None;
        }
        Some((participant, source))
    }

    fn data_publisher_anchor(
        &mut self,
        publisher: crate::route::fabric::DataPublisher,
    ) -> Option<u64> {
        let (participant, source) = self.authorized_data_publisher_source(publisher)?;
        self.runtime.rtc_data_sequence(source, participant)
    }

    fn update_publisher_send(&mut self, change: crate::route::fabric::PublisherSendChange) -> bool {
        use crate::route::fabric::PublisherSendChange;
        match change {
            PublisherSendChange::Install { route, lifetime } => {
                let identity = route.publisher;
                let now = Instant::now();
                let binding =
                    if identity.emission.profile() == pulsebeam_core::fabric::Profile::Data {
                        identity
                            .data_publisher()
                            .and_then(|publisher| self.data_publisher_source(publisher))
                    } else {
                        self.rtp_publisher_source(identity)
                    };
                let Some((publisher, source)) = binding else {
                    return false;
                };
                #[cfg(feature = "sim")]
                let wan_data = (identity.emission.profile()
                    == pulsebeam_core::fabric::Profile::Data)
                    .then(|| (identity.publication.to_string(), lifetime.clone()));
                let installed = self.fabric_publisher_authorized(publisher, source)
                    && self
                        .runtime
                        .install_publisher_send(source, route, lifetime, now);
                #[cfg(feature = "sim")]
                if installed && let Some((publication, cutoff)) = wan_data {
                    crate::sim_metrics::record_wan_data_send(publication, cutoff);
                }
                installed
            }
            PublisherSendChange::Retire(route) => self.runtime.retire_publisher_send(&route),
            PublisherSendChange::Demand(route, demand) => {
                let Some((publisher, source)) = self.rtp_publisher_source(route.publisher) else {
                    return false;
                };
                self.fabric_publisher_authorized(publisher, source)
                    && self
                        .runtime
                        .apply_publisher_demand(Instant::now(), source, &route, demand)
            }
        }
    }

    fn accept_network_data_expectation(
        &mut self,
        notice: crate::route::fabric::NetworkDataExpectation,
    ) -> bool {
        let now = Instant::now();
        let unix_now = self.fabric_unix_time();
        let registry = &self.registry;
        self.runtime
            .accept_network_data_expectation(notice, now, |branch, destination| {
                registry
                    .reliable_receiver(destination, branch, unix_now)
                    .filter(|lease| lease.endpoint.source == notice.parent.incarnation)
                    .map(|lease| lease.endpoint.branch)
            })
    }

    fn authorized_data_publisher_source(
        &mut self,
        identity: crate::route::fabric::DataPublisher,
    ) -> Option<(ParticipantHandle, FabricSourceHandle)> {
        let (publisher, source) = self.data_publisher_source(identity)?;
        self.fabric_publisher_authorized(publisher, source)
            .then_some((publisher, source))
    }

    fn begin_peer_repair_lookup(
        &mut self,
        lookup: crate::route::fabric::relay::PeerRepairLookup,
        result: pulsebeam_runtime::sync::oneshot::Sender<
            Option<crate::route::fabric::relay::LocatedRepair>,
        >,
    ) {
        use crate::route::fabric::relay::PeerRepairLookup;
        if result.is_closed() {
            return;
        }
        let now = Instant::now();
        match lookup {
            PeerRepairLookup::Media(lookup) => {
                let located = self.locate_peer_media_repair(lookup, now);
                let _ = result.send(located);
            }
            PeerRepairLookup::Publisher(lookup) => {
                if self.pending_publisher_lookups.len() >= PUBLISHER_LOOKUP_LIMIT {
                    let _ = result.send(None);
                    return;
                }
                self.advance_publisher_lookup(
                    PendingPublisherLookup {
                        lookup,
                        result,
                        due: now,
                    },
                    now,
                );
            }
        }
    }

    fn advance_publisher_lookup(&mut self, mut pending: PendingPublisherLookup, now: Instant) {
        if pending.result.is_closed() {
            return;
        }
        match self.resolve_publisher_lookup(&pending.lookup, now) {
            Some(PublisherLookupResult::Located(located)) => {
                let _ = pending.result.send(Some(located));
            }
            Some(PublisherLookupResult::RetryAt(due)) => {
                pending.due = due;
                self.pending_publisher_lookups.push(pending);
            }
            None => {
                let _ = pending.result.send(None);
            }
        }
    }

    fn resolve_publisher_lookup(
        &mut self,
        lookup: &crate::route::fabric::relay::PublisherRepairLookup,
        now: Instant,
    ) -> Option<PublisherLookupResult> {
        use crate::{
            participant::data_fabric::OriginalResolution,
            route::fabric::relay::{LocatedRepair, PeerRepairLookup},
        };
        let (publisher, source) =
            self.authorized_data_publisher_source(lookup.route.publisher.data_publisher()?)?;
        if let Some(located) = self.runtime.locate_publisher_repair(source, lookup, now) {
            return Some(PublisherLookupResult::Located(located));
        }
        // A lookup can reach this lane before the peer's observation. Only an
        // exact, advertised expectation can defer a lookup, and never past its deadline.
        if let Some(expires) = self
            .runtime
            .pending_publisher_observation_deadline(source, lookup, now)
        {
            let due = now
                .checked_add(PUBLISHER_LOOKUP_RETRY)
                .unwrap_or(expires)
                .min(expires);
            return Some(PublisherLookupResult::RetryAt(due));
        }
        let (window, _) = self.runtime.publisher_repair_window(source, lookup, now)?;
        let installation = self.runtime.reliable_data_installation(source)?;
        let result = self.resolve_data_original(
            publisher,
            source,
            installation,
            lookup.request.fragment,
            now,
        );
        match result {
            OriginalResolution::Cached {
                sequence, expires, ..
            } => Some(PublisherLookupResult::Located(LocatedRepair {
                lookup: Box::new(PeerRepairLookup::Publisher(lookup.clone())),
                sequence,
                expires: expires.min(window),
            })),
            OriginalResolution::Pending | OriginalResolution::Request(_) => {
                let due = now
                    .checked_add(PUBLISHER_LOOKUP_RETRY)
                    .unwrap_or(window)
                    .min(window);
                Some(PublisherLookupResult::RetryAt(due))
            }
            OriginalResolution::Unavailable
            | OriginalResolution::Exhausted
            | OriginalResolution::Revoked => None,
        }
    }

    fn retry_publisher_lookups(&mut self, now: Instant) {
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some(index) = self
                .pending_publisher_lookups
                .iter()
                .position(|pending| pending.due <= now || pending.result.is_closed())
            else {
                break;
            };
            let pending = self.pending_publisher_lookups.swap_remove(index);
            self.advance_publisher_lookup(pending, now);
        }
    }

    fn authorized_rtp_publisher_source(
        &mut self,
        publisher: crate::route::fabric::PublisherAnchor,
    ) -> Option<(ParticipantHandle, FabricSourceHandle)> {
        let (participant, source) = self.rtp_publisher_source(publisher)?;
        self.fabric_publisher_authorized(participant, source)
            .then_some((participant, source))
    }

    fn forward_peer_media_refresh(
        &mut self,
        lookup: crate::route::fabric::relay::MediaRepairLookup,
        now: Instant,
    ) {
        use crate::route::fabric::relay::MediaRepairParent;
        match lookup.parent {
            MediaRepairParent::Relay(route) => {
                let interest = self
                    .runtime
                    .relay_media_refresh(&route, lookup.position, now);
                tracing::debug!(
                    position = lookup.position,
                    forwarded = interest.is_some(),
                    "Resolved WAN media relay refresh"
                );
                if let Some(interest) = interest {
                    self.pipeline
                        .push_shard_event(ShardEvent::NetworkMediaRefresh(Box::new(interest)));
                }
            }
            MediaRepairParent::Publisher(route) => {
                let profile = route.publisher.emission.profile();
                if !crate::route::fabric::network_repair::supports_media_refresh(profile) {
                    return;
                }
                let Some((publisher, source)) =
                    self.authorized_rtp_publisher_source(route.publisher)
                else {
                    return;
                };
                let unix_now = self.fabric_unix_time();
                let registry = &mut self.registry;
                let dirty = &mut self.dirty;
                let rtc = self.registered_rtc_path.as_deref();
                let requested = self.runtime.request_peer_media_refresh(
                    source,
                    &route,
                    lookup.position,
                    now,
                    PeerMediaRefresh::Explicit,
                    |ssrc| {
                        Self::deliver_fabric_refresh(
                            registry,
                            dirty,
                            rtc,
                            (now, unix_now),
                            source,
                            publisher,
                            ssrc,
                        )
                    },
                );
                #[cfg(not(feature = "sim"))]
                let _ = requested;
                #[cfg(feature = "sim")]
                if requested && profile == pulsebeam_core::fabric::Profile::H264 {
                    crate::sim_metrics::record_routing_counter("fabric_wan_h264_refresh");
                }
            }
        }
    }

    fn locate_peer_media_repair(
        &mut self,
        lookup: crate::route::fabric::relay::MediaRepairLookup,
        now: Instant,
    ) -> Option<crate::route::fabric::relay::LocatedRepair> {
        use crate::route::fabric::relay::MediaRepairParent;
        let MediaRepairParent::Publisher(route) = &lookup.parent else {
            return self.runtime.locate_media_repair(lookup, None, now);
        };
        let (publisher, source) = self.authorized_rtp_publisher_source(route.publisher)?;
        if let Some(located) = self
            .runtime
            .locate_media_repair(lookup.clone(), Some(source), now)
        {
            return Some(located);
        }
        let unix_now = self.fabric_unix_time();
        self.runtime.request_peer_media_refresh(
            source,
            route,
            lookup.position,
            now,
            PeerMediaRefresh::RepairMiss,
            |ssrc| {
                Self::deliver_fabric_refresh(
                    &mut self.registry,
                    &mut self.dirty,
                    self.registered_rtc_path.as_deref(),
                    (now, unix_now),
                    source,
                    publisher,
                    ssrc,
                )
            },
        );
        None
    }

    fn send_peer_repair(&mut self, handoff: crate::route::fabric::relay::PeerRepairHandoff) {
        use crate::route::fabric::relay::PeerRepairLookup;
        let now = Instant::now();
        if now >= handoff.located.expires || !handoff.tx.is_live() {
            return;
        }
        let (publisher_source, original) = match handoff.located.lookup.as_ref() {
            PeerRepairLookup::Media(lookup) => {
                use crate::route::fabric::relay::MediaRepairParent;
                match &lookup.parent {
                    MediaRepairParent::Publisher(route) => {
                        let Some((_, source)) =
                            self.authorized_rtp_publisher_source(route.publisher)
                        else {
                            return;
                        };
                        (Some(source), None)
                    }
                    MediaRepairParent::Relay(_) => (None, None),
                }
            }
            PeerRepairLookup::Publisher(lookup) => {
                let Some((publisher, source)) = lookup
                    .route
                    .publisher
                    .data_publisher()
                    .and_then(|publisher| self.authorized_data_publisher_source(publisher))
                else {
                    return;
                };
                let cached = (|| {
                    let installation = self.runtime.reliable_data_installation(source)?;
                    let (data, fanout) =
                        self.runtime
                            .data_publisher(source, publisher, installation)?;
                    let fragment = lookup.request.fragment;
                    let (sequence, packet, expires) =
                        data.cached_original(&fanout, fragment.unit_seq, fragment.index, now)?;
                    (sequence == handoff.located.sequence).then(|| (packet.clone(), expires))
                })();
                (Some(source), cached)
            }
        };
        self.runtime
            .send_peer_repair(now, handoff, publisher_source, original);
    }

    fn settle_unavailable_network_repair(
        &mut self,
        interest: crate::route::fabric::network_repair::Interest,
    ) {
        let Some(receiver) = self.registry.resolve_connection(interest.receiver) else {
            return;
        };
        let Some(branch) = self
            .runtime
            .network_fabric_branch(interest.parent.destination, receiver)
        else {
            return;
        };
        let Some(lease) = self
            .registry
            .reliable_receiver(receiver, branch, self.fabric_unix_time())
            .filter(|lease| {
                lease.endpoint.source == interest.parent.incarnation
                    && lease.endpoint.branch == interest.branch
            })
        else {
            return;
        };
        let target = branch.repair_target(
            self.runtime.fabric_subscriber(receiver),
            lease.endpoint.branch,
        );
        if self.runtime.settle_unavailable_network_repair(
            branch.source(),
            target,
            interest,
            Instant::now(),
        ) {
            self.report_fabric_repair(
                receiver,
                lease,
                interest.request,
                pulsebeam_proto::data_control::RepairStatus::Unavailable,
            );
        }
    }

    fn install_media_repair_child(
        &mut self,
        child: crate::route::fabric::network_repair::MediaRepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<crate::route::fabric::network_repair::MediaRepairChild> {
        self.runtime
            .install_media_repair_child(child, lifetime, Instant::now())
            .then_some(child)
    }

    fn install_repair_network_child(
        &mut self,
        child: crate::route::fabric::network_repair::RepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> Option<crate::route::fabric::network_repair::RepairChild> {
        let receiver = self.registry.resolve_connection(child.receiver)?;
        let branch = self
            .runtime
            .network_fabric_branch(child.destination, receiver)?;
        let lease = self
            .registry
            .reliable_receiver(receiver, branch, self.fabric_unix_time())?;
        if lease.endpoint.source != child.route.source
            || lease.endpoint.branch != child.route.branch
        {
            return None;
        }
        let target = branch.repair_target(
            self.runtime.fabric_subscriber(receiver),
            lease.endpoint.branch,
        );
        self.runtime
            .install_network_repair(child, target, lifetime, Instant::now())
    }

    pub(super) fn install_link_route(&mut self, route: crate::route::LinkRouteSpec) {
        if let Some(track) = self.runtime.track_handle(route.publication) {
            self.runtime
                .routes
                .open(route.attempt, track, Instant::now());
        }
    }

    pub(super) fn install_transit_route(
        &mut self,
        target: crate::route::LinkRouteSpec,
        source: crate::route::fabric::PublicationSource,
    ) {
        if target.publication != source.publication
            || self.registry.resolve_connection(source.publisher).is_some()
        {
            return;
        }
        let Some(track) = self.runtime.prepare_transit_track(source) else {
            return;
        };
        self.install_link_route(target);
        if self.link_route_installed(target).is_some() {
            self.runtime
                .update_transit_route(target.attempt, source, true);
        } else {
            self.runtime.release_unheld_remote_track(track);
        }
    }

    pub(super) fn link_route_installed(
        &self,
        target: crate::route::LinkRouteSpec,
    ) -> Option<crate::route::InstalledLinkRoute> {
        let address = self.runtime.routes.address(target.attempt)?;
        let track = self.runtime.track_handle(target.publication)?;
        (self.runtime.routes.resolve(address) == Some(track))
            .then_some(crate::route::InstalledLinkRoute { target, address })
    }

    pub(super) fn retire_link_route(
        &mut self,
        target: crate::route::LinkRouteAttempt,
    ) -> Option<crate::route::NodeRouteAddress> {
        let address = self.runtime.routes.close(target)?;
        self.runtime
            .retire_fabric_route(address, |publication, receivers| {
                for &receiver in receivers {
                    self.registry.quic_fabric_changed(receiver, publication);
                }
            });
        let _ = self.runtime.routes.retire(address);
        Some(address)
    }

    pub(super) fn install_worker_media(
        &mut self,
        install: &crate::route::fabric::WorkerMediaInstall,
    ) {
        use crate::route::fabric::WorkerMediaInstall;
        if install.shard() != self.shard_id || !install.cutoff().is_live() {
            return;
        }
        match install {
            WorkerMediaInstall::Receiver {
                binding,
                encoding,
                emission,
                replica,
                control,
            } => {
                let installed = (|| {
                    let track = self.runtime.track_handle(binding.publication)?;
                    let source = self.runtime.install_worker_media_receiver(
                        *binding, *encoding, *emission, *replica, control,
                    )?;
                    if !control.cutoff.receiver_installed() {
                        self.runtime.retire_fabric_source(source);
                        return None;
                    }
                    if emission.profile() == Profile::Data
                        || Self::local_rtp_profile_enabled(emission.profile())
                    {
                        self.wake_installed_fabric_receivers(track, binding.publication);
                    }
                    Some(())
                })()
                .is_some();
                self.pipeline
                    .push_shard_event(ShardEvent::WorkerMediaInstalled(
                        crate::route::fabric::WorkerMediaInstallReceipt {
                            binding: *binding,
                            cutoff: control.cutoff.clone(),
                            side: crate::route::fabric::WorkerMediaOwner::Receiver,
                            installed,
                        },
                    ));
            }
            WorkerMediaInstall::Sender {
                binding,
                group,
                control,
            } => {
                let installed = self
                    .runtime
                    .bind_worker_media_sender(*binding, group.as_ref(), control)
                    .is_some()
                    && control.cutoff.sender_installed();
                self.pipeline
                    .push_shard_event(ShardEvent::WorkerMediaInstalled(
                        crate::route::fabric::WorkerMediaInstallReceipt {
                            binding: *binding,
                            cutoff: control.cutoff.clone(),
                            side: crate::route::fabric::WorkerMediaOwner::Sender,
                            installed,
                        },
                    ));
            }
        }
    }

    pub(super) fn retire_worker_media(
        &mut self,
        request: &crate::route::fabric::WorkerMediaWithdrawal,
    ) {
        use crate::route::fabric::WorkerMediaOwner;
        debug_assert_eq!(request.shard(), self.shard_id);
        let retirement = &request.retirement;
        match request.owner {
            WorkerMediaOwner::Sender => self.runtime.retire_worker_media_sender(retirement),
            WorkerMediaOwner::Receiver => {
                if let Some(track) = self.runtime.retire_worker_media_receiver(retirement) {
                    self.notify_quic_fabric_change(track, retirement.binding.publication);
                }
            }
        }
    }

    pub(super) fn retire_participant(
        &mut self,
        target: TransportCutoffTarget,
    ) -> InlineRtcRetirement {
        let TransportCutoffTarget {
            connection,
            transport,
        } = target;
        debug_assert_eq!(transport.shard(), self.shard_id);
        self.prepared_rtc.retain(|PreparedRtc { pending, .. }| {
            pending.transport != transport || pending.config.connection_id != connection
        });
        let mut inline = InlineRtcRetirement::default();
        if let Some(handle) = self.registry.resolve_rtc(connection, transport) {
            #[cfg(test)]
            self.timers.cancel(handle);
            self.runtime.retire_fabric_participant(handle);
            if self.begin_registered_rtc_retirement(handle, transport) {
                return inline;
            }
            if let Some(owner) = self.registry.resolve_mut(handle) {
                // Inline RTC can own control writes outside the media handoff ledger.
                inline.writers = owner.tcp_writers();
                inline.residence = owner.residence.take();
            }
        }
        for writer in &inline.writers {
            writer.cancel();
        }
        self.retire_rtc_binding(connection, transport);
        inline
    }

    pub(super) fn end_local_publication(
        &mut self,
        source: crate::route::fabric::PublicationSource,
    ) -> bool {
        let Some(track) = self.runtime.track_handle(source.publication) else {
            return false;
        };
        if self.runtime.publication_publisher(track) != Some(source.publisher)
            || self.runtime.source_origin(track).is_none()
        {
            return false;
        }
        self.retire_publication(source.publication);
        true
    }

    pub(super) fn end_mirror(&mut self, source: crate::route::fabric::PublicationSource) -> bool {
        if let Some(track) = self.runtime.track_handle(source.publication) {
            if self.runtime.publication_publisher(track) != Some(source.publisher)
                || self.runtime.source_origin(track).is_some()
            {
                return false;
            }
            debug_assert!(
                !self.has_receiver_demand(track),
                "receiver withdrawal must precede mirror retirement"
            );
            self.runtime.withdraw_edge_mirror(track);
        }
        true
    }

    fn retire_publication(&mut self, publication: crate::entity::PublicationKey) {
        if let Some(track) = self.runtime.track_handle(publication) {
            debug_assert!(
                !self.has_receiver_demand(track),
                "receiver withdrawal must precede publication retirement"
            );
        }
        self.runtime.retire_track(publication);
    }

    fn begin_registered_rtc_retirement(
        &mut self,
        handle: ParticipantHandle,
        address: NodeTransportAddress,
    ) -> bool {
        let Some(path) = &mut self.registered_rtc_path else {
            return false;
        };
        let Some(owner) = path
            .owners
            .get_mut(handle)
            .filter(|owner| owner.address == address)
        else {
            return false;
        };
        if owner.retiring {
            return true;
        }
        owner.retiring = true;
        owner.link.stop();
        let pending_data_publishers = std::mem::take(&mut owner.pending_data_publishers);
        path.retiring.push_back(handle);
        for pending in pending_data_publishers {
            self.retire_data_publisher_reservation(pending);
        }
        self.registry.retire_transport(address);
        let writers = self.fence_tcp_writes();
        if let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.owners.get_mut(handle))
        {
            owner.dependent_writers = writers;
        }
        true
    }

    pub(super) fn finish_registered_rtc_retirement(&mut self) -> bool {
        loop {
            let Some(path) = &mut self.registered_rtc_path else {
                return true;
            };
            path.collect_retirements();
            if path.lost_owner.is_some() {
                return false;
            }
            let Some(&handle) = path.retiring.front() else {
                return true;
            };
            if let Some(owner) = path.owners.get(handle) {
                let udp = owner.link.active_udp();
                if udp.as_ref().is_some_and(|write| write.drain.is_lost()) {
                    path.lost_owner = Some(owner.who.connection_id);
                    return false;
                }
                if !owner.joined || owner.active_writer().is_some() || udp.is_some() {
                    return false;
                }
            }
            path.retiring.pop_front();
            if let Some(owner) = path.owners.remove(handle) {
                self.retire_rtc_binding(owner.who.connection_id, owner.address);
            }
        }
    }

    pub(super) fn confirm_publication_drain(
        &mut self,
        residence: crate::route::fabric::PublicationResidence,
        generation: u64,
    ) {
        if self.runtime.edge_mirror_drained(residence.holder.source()) {
            residence.confirm_drained(generation);
            self.pipeline
                .push_shard_event(ShardEvent::PublicationResidenceDrained(residence));
        }
    }

    pub(super) fn confirm_ordered_receiver_drain(
        &mut self,
        permit: crate::route::fabric::OrderedReceiverPermit,
    ) {
        if permit.confirm_drained() {
            self.pipeline
                .push_shard_event(ShardEvent::OrderedReceiverDrained(permit));
        }
    }

    pub(super) fn confirm_worker_media_drain(
        &mut self,
        retirement: crate::route::fabric::WorkerMediaRetirement,
        owner: crate::route::fabric::WorkerMediaOwner,
    ) {
        if retirement.cutoff.confirm_owner_drained(owner) {
            self.pipeline
                .push_shard_event(ShardEvent::WorkerMediaDrained(retirement));
        }
    }

    pub(super) fn transport_cutoff_applied(&self, target: TransportCutoffTarget) -> bool {
        !self
            .registry
            .holds_transport(target.connection, target.transport)
            && !self.prepared_rtc.iter().any(|PreparedRtc { pending, .. }| {
                pending.transport == target.transport
                    && pending.config.connection_id == target.connection
            })
    }

    fn retire_rtc_binding(
        &mut self,
        connection: crate::entity::ConnectionId,
        address: NodeTransportAddress,
    ) {
        self.registry.remove(connection, address);
    }

    fn registered_rtc(&mut self, handle: ParticipantHandle) -> Option<&mut RtcLink> {
        self.registered_rtc_path
            .as_mut()?
            .live_owner(handle)
            .map(|owner| &mut owner.link)
    }

    pub(super) fn install_publication_origin(
        &mut self,
        source: crate::route::fabric::PublicationSource,
    ) {
        let Some(owner) = self.registry.resolve_connection(source.publisher) else {
            return;
        };
        if self.rtp_publisher_io_authorized(owner) {
            self.runtime
                .install_local_track(source.publication, owner, source.publisher);
        }
    }

    pub(super) fn install_publication_mirror(
        &mut self,
        source: crate::route::fabric::PublicationSource,
        generation: u64,
    ) {
        if self.registry.resolve_connection(source.publisher).is_none() {
            self.runtime
                .install_remote_track(source.publication, source.publisher, generation);
        }
    }

    pub(super) fn retry_participant_effects(&mut self) {
        let mut effects = std::mem::take(&mut self.deferred_effects);
        effects.retry(|connection, effect| self.apply_participant_effect(connection, effect));
        self.deferred_effects = effects;
    }

    pub(super) fn apply_participant_effect(
        &mut self,
        connection: crate::entity::ConnectionId,
        effect: crate::participant::ParticipantEffect,
    ) -> bool {
        use crate::participant::{ParticipantEffect, effect::ApplyEffect};

        let Some(handle) = self.registry.resolve_connection(connection) else {
            return false;
        };
        let publication = effect.publication_id();
        let track = match (self.runtime.track_handle(publication), &effect) {
            (
                Some(track),
                ParticipantEffect::TrackPublished { .. }
                | ParticipantEffect::TrackUnpublished { .. },
            ) if self.runtime.source_origin(track) != Some(handle) => {
                return false;
            }
            (Some(_), ParticipantEffect::TrackPublished { .. })
                if self.registry.is_quic_owner(handle) =>
            {
                // QUIC registered the exact source before announcing it.
                return true;
            }
            (Some(handle), ParticipantEffect::TrackCandidateAdded { track })
                if self.runtime.publication_publisher(handle)
                    != Some(track.meta().connection_id) =>
            {
                return false;
            }
            (Some(track), _) => track,
            (None, _) => return false,
        };
        if matches!(effect, ParticipantEffect::TrackCandidateAdded { .. })
            && self.registry.is_quic_owner(handle)
        {
            return true;
        }
        if let Some(owner) = self.registered_rtc(handle) {
            owner.send(RtcControl::Effect(ApplyEffect { effect, track }));
            return true;
        }
        let Some(meta) = self.registry.resolve_mut(handle) else {
            return false;
        };
        let offers = meta.apply_routed_effect(ApplyEffect { effect, track });
        self.dirty.mark(handle, meta);
        if let Some(offers) = offers {
            self.install_rtp_publication_offers(handle, offers);
        }
        true
    }

    fn install_rtp_publication_offers(
        &mut self,
        publisher: ParticipantHandle,
        offers: crate::participant::effect::RtpPublicationOffers,
    ) {
        if let Some((meta, encodings)) = offers.simulcast {
            self.install_rtp_publication(publisher, offers.track, meta, encodings);
        }
        if let Some((meta, ingress)) = offers.direct {
            self.install_rtp_publication(publisher, offers.track, meta, [ingress]);
        }
    }

    fn install_rtp_publication(
        &mut self,
        publisher: ParticipantHandle,
        track: crate::keys::TrackHandle,
        meta: crate::track::TrackMeta,
        encodings: impl IntoIterator<Item = crate::rtp::fabric_ingress::RtpIngressShadow>,
    ) {
        if self.runtime.publication_id(track) != Some(meta.id)
            || self.registry.resolve_connection(meta.connection_id) != Some(publisher)
            || !self.rtp_publisher_io_authorized(publisher)
        {
            return;
        }
        let mut install = RtpPublicationInstall {
            track,
            meta,
            sources: arrayvec::ArrayVec::new(),
        };
        for ingress in encodings {
            let Some(source) = self.stage_rtp_ingress(track, publisher, install.meta.id, ingress)
            else {
                self.retire_rtp_sources(&install.handles());
                return;
            };
            install.sources.push(source);
        }
        if let Some(owner) = self.registered_rtc(publisher) {
            let handles = install.handles();
            if !owner.send(RtcControl::AttachRtp(Box::new(install))) {
                self.retire_rtp_sources(&handles);
            }
        } else if let Some(owner) = self.registry.resolve_mut(publisher) {
            let installed = install.attach(owner);
            self.finish_rtp_publication(publisher, installed);
        } else {
            self.retire_rtp_sources(&install.handles());
        }
    }

    fn retire_rtp_sources(&mut self, sources: &[FabricSourceHandle]) {
        for &source in sources {
            let track = self.runtime.fabric_source_track(source);
            if self.runtime.retire_fabric_source(source)
                && let Some(track) = track
                && let Some(publication) = self.runtime.publication_id(track)
            {
                self.notify_quic_fabric_change(track, publication);
            }
        }
    }

    fn rtp_publisher_io_authorized(&mut self, publisher: ParticipantHandle) -> bool {
        if let Some(owner) = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(publisher))
        {
            return owner.authorizes_io() && owner.whep.is_none();
        }
        self.fabric_io_authorized(publisher)
    }

    fn finish_rtp_publication(
        &mut self,
        publisher: ParticipantHandle,
        installed: RtpPublicationInstalled,
    ) {
        let now = Instant::now();
        let reference = self
            .global_clock
            .as_mut()
            .and_then(|clock| clock.now(now))
            .map(|estimate| (now, estimate));
        let mut ready = arrayvec::ArrayVec::<_, { crate::track::MAX_SIMULCAST_LAYERS }>::new();
        let mut complete = self
            .registry
            .resolve_connection(installed.meta.connection_id)
            == Some(publisher)
            && self.runtime.publication_id(installed.track) == Some(installed.meta.id)
            && self.rtp_publisher_io_authorized(publisher)
            && installed.sources.iter().all(|source| {
                self.runtime
                    .is_reserved_rtp_source(installed.track, source.source)
            });
        let mut handles = RtpSourceHandles::new();
        for source in installed.sources {
            if !self
                .runtime
                .is_reserved_rtp_source(installed.track, source.source)
            {
                continue;
            }
            handles.push(source.source);
            if !complete {
                continue;
            }
            let incarnation = source.attachment.and_then(|attachment| {
                self.runtime
                    .bind_fabric_media_identity(
                        source.source,
                        publisher,
                        source.identity,
                        reference,
                        attachment,
                    )
                    .then(|| self.runtime.fabric_incarnation(source.source))
                    .flatten()
            });
            if let Some(incarnation) = incarnation {
                ready.push((source.encoding, source.emission, incarnation));
            } else {
                complete = false;
            }
        }
        if handles.is_empty() {
            return;
        }
        if !complete
            || !self
                .runtime
                .publish_reserved_rtp_sources(installed.track, publisher, &handles)
        {
            self.retire_rtp_sources(&handles);
            if let Some(owner) = self.registered_rtc(publisher) {
                owner.send(RtcControl::DetachRtp(handles));
            } else if let Some(owner) = self.registry.resolve_mut(publisher) {
                for source in handles {
                    owner.detach_fabric_media_source(source);
                }
            }
            return;
        }
        for (encoding, emission, incarnation) in ready {
            self.pipeline
                .push_shard_event(ShardEvent::LocalFabricRtpSourceReady {
                    meta: installed.meta.clone(),
                    encoding,
                    incarnation,
                    emission,
                });
        }
        self.bind_installed_fabric_rtp_receivers(installed.track, installed.meta.id);
    }

    pub(super) fn apply_receiver_update(
        &mut self,
        operation: &crate::shard_update::ReceiverUpdate,
    ) -> usize {
        let source = operation.source;
        let Some(track_handle) = self.runtime.track_handle(source.publication) else {
            // A QUIC owner can fence a lost association before queued changes arrive.
            return 0;
        };
        if self.runtime.publication_publisher(track_handle) != Some(source.publisher) {
            return 0;
        }
        if !operation.is_valid() {
            tracing::warn!("ignored conflicting receiver changes");
            return 0;
        }
        let previous = self.has_receiver_demand(track_handle);
        self.notify_quic_fabric_change(track_handle, source.publication);
        use crate::shard_update::ReceiverChange;
        let origin = self.runtime.source_origin(track_handle);
        let Some(receivers) = self.runtime.receivers_mut(track_handle) else {
            return 0;
        };
        let withdrawn: std::collections::HashSet<_> = operation
            .receiver_changes
            .iter()
            .filter_map(|change| match *change {
                ReceiverChange::Withdraw(connection) => Some(connection),
                ReceiverChange::Install(_) => None,
            })
            .collect();
        let mut membership = Vec::new();
        receivers.retain(|&handle| {
            let Some(connection) = self.registry.connection_id(handle) else {
                return false;
            };
            if withdrawn.contains(&connection) {
                membership.push((handle, false));
                return false;
            }
            true
        });
        for change in &operation.receiver_changes {
            if let ReceiverChange::Install(connection) = *change
                && let Some(receiver) = self.registry.resolve_connection(connection)
                && Some(receiver) != origin
                && !receivers.contains(&receiver)
            {
                receivers.push(receiver);
                membership.push((receiver, true));
            }
        }
        if let Some(enabled) = operation.remote_demand_change {
            self.runtime
                .set_remote_receiver_demand(track_handle, enabled);
        }
        let cost = operation
            .receiver_changes
            .len()
            .saturating_add(usize::from(operation.remote_demand_change.is_some()));
        self.runtime.reconcile_fabric_receivers(track_handle);
        // Membership drives receiver negotiation. The media branch is installed separately.
        for (receiver, admitted) in membership {
            if let Some(owner) = self.registered_rtc(receiver) {
                owner.send(RtcControl::ReceiverMembership {
                    publication: source.publication,
                    track: track_handle,
                    admitted,
                });
            } else if let Some(owner) = self.registry.resolve_mut(receiver) {
                owner.set_receiver_membership(source.publication, track_handle, admitted);
                self.dirty.mark(receiver, owner);
            }
        }
        let active = self.has_receiver_demand(track_handle);
        if previous != active
            && let Some(publisher) = self.runtime.source_origin(track_handle)
        {
            let now = Instant::now();
            let remotely_demanded = self
                .publisher_interests
                .iter()
                .any(|entry| entry.track == track_handle && now < entry.lease.expires);
            self.dispatch_rtc_control_to_handle(
                publisher,
                ParticipantInput::RtpDemand {
                    publication: source.publication,
                    demanded: active || remotely_demanded,
                },
            );
        }
        self.bind_installed_fabric_rtp_receivers(track_handle, source.publication);
        cost
    }

    fn bind_installed_fabric_rtp_receivers(
        &mut self,
        track: crate::keys::TrackHandle,
        publication: crate::entity::PublicationKey,
    ) {
        let whole_profile = self
            .runtime
            .fabric_source_for_track(track)
            .filter(|&source| self.runtime.fabric_dd_source(source).is_none())
            .and_then(|source| self.runtime.fabric_emission(source))
            .map(Emission::profile);
        for destination in self.runtime.receivers(track).to_vec() {
            if self.registry.quic_fabric_changed(destination, publication)
                || self.rebind_registered_whep(destination, track, publication)
            {
                continue;
            }
            if let Some(owner) = self.registered_rtc(destination) {
                owner.send(RtcControl::DescribeRtpReceivers { publication, track });
                continue;
            }
            let Some(receiver) = self.registry.resolve_mut(destination) else {
                continue;
            };
            if let Some(profile) = whole_profile
                && let Some((mid, primary)) = receiver.whep_rtp_output(publication, profile)
            {
                self.bind_ready_fabric_rtp(destination, track, mid, primary, profile, false);
                continue;
            }
            let bindings = receiver.ready_rtp_bindings_for(track).collect::<Vec<_>>();
            for (mid, primary, negotiated) in bindings {
                self.bind_ready_fabric_rtp(destination, track, mid, primary, negotiated, true);
            }
        }
    }

    fn stage_rtp_ingress(
        &mut self,
        track: crate::keys::TrackHandle,
        publisher: ParticipantHandle,
        publication: crate::entity::PublicationKey,
        mut ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
    ) -> Option<RtpSourceInstall> {
        let emission = ingress.emission()?;
        let encoding = ingress.source_encoding()?;
        let identity = ingress.take_identity()?;
        let refresh = if matches!(emission.profile(), Profile::H264 | Profile::Av1) {
            std::num::NonZeroU32::new(ingress.primary_ssrc())
        } else {
            None
        };
        let source = self
            .runtime
            .reserve_fabric_rtp_source(track, publisher, emission, refresh, encoding)?;
        Some(RtpSourceInstall {
            command: crate::participant::effect::AttachRtpIngress {
                publication,
                source,
                ingress,
            },
            identity,
            encoding,
            emission,
        })
    }

    #[cfg(test)]
    pub(super) fn install_fabric_source(
        &mut self,
        track: crate::keys::TrackHandle,
        publisher: ParticipantHandle,
        emission: Emission,
        refresh_ssrc: Option<std::num::NonZeroU32>,
    ) -> Option<FabricSourceHandle> {
        if !self.fabric_io_authorized(publisher) {
            return None;
        }
        self.runtime
            .install_fabric_source(track, publisher, emission, refresh_ssrc, None)
    }

    pub(super) fn install_fabric_branch(
        &mut self,
        track: crate::keys::TrackHandle,
        source: FabricSourceHandle,
        destination: ParticipantHandle,
        receiver: Emission,
    ) -> Option<FabricLocalBranch> {
        if !self.fabric_io_authorized(destination) {
            return None;
        }
        self.runtime
            .install_fabric_branch(track, source, destination, receiver, None)
    }

    /// Install an explicitly qualified filtered candidate. The ordinary RTP
    /// writer cannot drain it before DD output bootstrap is implemented.
    #[cfg(test)]
    pub(super) fn install_fabric_filtered_branch(
        &mut self,
        track: crate::keys::TrackHandle,
        source: FabricSourceHandle,
        destination: ParticipantHandle,
        receiver: Emission,
        target: pulsebeam_core::dd::evidence::DecodeTarget,
        now: Instant,
    ) -> Option<FabricLocalBranch> {
        if !self.fabric_io_authorized(destination) {
            return None;
        }
        let branch = self.runtime.install_fabric_branch(
            track,
            source,
            destination,
            receiver,
            Some(target),
        )?;
        self.request_fabric_refresh(destination, branch, now);
        Some(branch)
    }

    #[cfg(test)]
    pub(super) fn attach_fabric_ingress(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
    ) -> bool {
        self.attach_fabric_ingress_at(source, publisher, ingress, Instant::now())
    }

    #[cfg(test)]
    fn attach_fabric_ingress_at(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        mut ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
        now: Instant,
    ) -> bool {
        let Some(publication) = self.runtime.local_fabric_publication(source, publisher) else {
            return false;
        };
        let Some(identity) = ingress.take_identity() else {
            return false;
        };
        let reference = self
            .global_clock
            .as_mut()
            .and_then(|clock| clock.now(now))
            .map(|estimate| (now, estimate));
        let Some(owner) = self.registry.resolve_mut(publisher) else {
            return false;
        };
        use crate::participant::effect::AttachRtpIngress;
        let Some(attachment) = owner.attach_fabric_media_source(AttachRtpIngress {
            publication,
            source,
            ingress,
        }) else {
            return false;
        };
        if !self
            .runtime
            .bind_fabric_media_identity(source, publisher, identity, reference, attachment)
        {
            owner.detach_fabric_media_source(source);
            return false;
        }
        true
    }

    /// Stage the source and its exact RTC installation together. Callers must
    /// await the negotiated channel open before acknowledging the publication.
    fn reserve_fabric_data_publisher(
        &mut self,
        track: crate::keys::TrackHandle,
        publisher: ParticipantHandle,
        prepared: crate::participant::data_fabric::PreparedSctp,
        clock: Option<pulsebeam_proto::data_record::Clock<'_>>,
    ) -> Option<data_fabric::DataPublisherBinding> {
        use pulsebeam_proto::{data_control::PublisherBinding, data_endpoint::Endpoint};

        let authorized = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(publisher))
            .map(RegisteredRtc::authorizes_io)
            .unwrap_or_else(|| self.fabric_io_authorized(publisher));
        if !authorized {
            return None;
        }
        let source = self.runtime.reserve_fabric_data_source(track, publisher)?;
        let Some(incarnation) = self.runtime.fabric_incarnation(source) else {
            self.runtime.retire_fabric_source(source);
            return None;
        };
        let binding = prepared.bind(Endpoint::Publisher(PublisherBinding {
            source: incarnation,
        }));
        if !self
            .runtime
            .bind_data_publisher(source, publisher, binding, clock)
        {
            self.runtime.retire_fabric_source(source);
            return None;
        }
        Some((source, binding))
    }

    fn observe_fabric_subscriber(
        &mut self,
        destination: ParticipantHandle,
        feedback: crate::participant::event::FabricSubscriberFeedback,
        now: Instant,
        quic_connection: Option<crate::entity::ConnectionId>,
    ) {
        use crate::{
            participant::event::FabricFeedbackKind, route::fabric::local::ReceiptAcceptance,
        };
        let branch = feedback.lease.branch;
        let Some(owner) = self.runtime.fabric_handoff_owner(branch, destination) else {
            return;
        };
        if let crate::shard::router::FabricOwner::Local(publisher) = owner
            && !self.fabric_publisher_authorized(publisher, branch.source())
        {
            return;
        }
        let connection = if let Some(connection) = quic_connection {
            if self
                .registry
                .reliable_receiver(destination, branch, self.fabric_unix_time())
                != Some(feedback.lease)
            {
                return;
            }
            connection
        } else if let Some(owner) = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(destination))
        {
            if !owner.authorizes_io()
                || self
                    .registry
                    .rtc_data_receiver(destination, branch)
                    .and_then(|route| route.reliable)
                    != Some(feedback.lease)
            {
                return;
            }
            owner.who.connection_id
        } else {
            let Some(connection) = self.registry.resolve_mut(destination).and_then(|receiver| {
                (receiver.reliable_subscriber_lease(feedback.lease.owned) == Some(feedback.lease))
                    .then_some(receiver.connection_id)
            }) else {
                return;
            };
            connection
        };
        match feedback.kind {
            FabricFeedbackKind::Propagation(unit, outcome) => {
                self.runtime.settle_fabric_data_propagation(
                    destination,
                    branch,
                    unit,
                    outcome,
                    now,
                );
            }
            FabricFeedbackKind::Assembled(unit) => {
                let Some(receipt) = self.runtime.record_fabric_assembly_receipt(
                    destination,
                    feedback.lease,
                    unit,
                    now,
                ) else {
                    return;
                };
                if receipt == ReceiptAcceptance::First {
                    metrics::counter!("fabric_data_assembly_receipts").increment(1);
                }
                if quic_connection.is_some() {
                    use pulsebeam_proto::data_control::subscriber_observation::Record;
                    self.registry.enqueue_quic_subscriber_control(
                        destination,
                        feedback.lease,
                        Record::ReceiptAck(feedback.lease.expectation(unit)),
                    );
                } else if let Some(owner) = self.registered_rtc(destination) {
                    owner.send(RtcControl::Data(Box::new(RtcDataControl::ReceiptAck(
                        feedback.lease,
                        unit,
                    ))));
                } else if let Some(owner) = self.registry.resolve_mut(destination)
                    && owner.write_fabric_receipt_ack(feedback.lease, unit)
                {
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::record_wan_data_receipt_ack(
                        feedback.lease.endpoint.source.get(),
                        unit.unit_seq,
                    );
                    self.dirty.mark(destination, owner);
                }
            }
            FabricFeedbackKind::Repair(request) => {
                use crate::route::fabric::local::RepairAdmission;
                use pulsebeam_proto::data_control::RepairStatus;
                let target = branch.repair_target(
                    self.runtime.fabric_subscriber(destination),
                    feedback.lease.endpoint.branch,
                );
                let admission = if owner == crate::shard::router::FabricOwner::Network {
                    match self.runtime.request_network_repair(
                        branch.source(),
                        target,
                        connection,
                        request,
                        now,
                    ) {
                        Ok(interest) => {
                            self.pipeline.push_network_data_repair(
                                crate::route::fabric::network_repair::InterestEvent::Request(
                                    interest,
                                ),
                            );
                            return;
                        }
                        Err(admission) => admission,
                    }
                } else {
                    self.runtime
                        .repair_fanout(branch.source())
                        .map_or(RepairAdmission::Ineligible, |mut fanout| {
                            fanout.request_data_repair(now, target, request)
                        })
                };
                let status = match admission {
                    RepairAdmission::Ineligible => RepairStatus::Unavailable,
                    RepairAdmission::Exhausted => RepairStatus::Exhausted,
                    RepairAdmission::Coalesced => RepairStatus::Unknown,
                    RepairAdmission::First | RepairAdmission::Replay => return,
                };
                self.report_fabric_repair(destination, feedback.lease, request, status);
            }
            FabricFeedbackKind::CancelRepair(request) => {
                let target = branch.repair_target(
                    self.runtime.fabric_subscriber(destination),
                    feedback.lease.endpoint.branch,
                );
                if owner == crate::shard::router::FabricOwner::Network {
                    if let Some(interest) = self.runtime.cancel_network_repair(
                        branch.source(),
                        target,
                        Some(connection),
                        request,
                        now,
                    ) {
                        self.pipeline.push_network_data_repair(
                            crate::route::fabric::network_repair::InterestEvent::Cancel(interest),
                        );
                    }
                } else if let Some(mut fanout) = self.runtime.repair_fanout(branch.source()) {
                    fanout.cancel_data_repair(target, request);
                }
            }
        }
    }

    fn report_fabric_repair(
        &mut self,
        destination: ParticipantHandle,
        lease: crate::participant::data_fabric::SubscriberLease,
        request: crate::route::fabric::local::RepairRequest,
        status: pulsebeam_proto::data_control::RepairStatus,
    ) {
        if self.registry.is_quic_owner(destination) {
            if self
                .registry
                .reliable_receiver(destination, lease.branch, self.fabric_unix_time())
                == Some(lease)
            {
                self.registry.enqueue_quic_subscriber_control(
                    destination,
                    lease,
                    lease.repair_outcome(request, status),
                );
            }
        } else if self
            .registry
            .rtc_data_receiver(destination, lease.branch)
            .and_then(|route| route.reliable)
            == Some(lease)
        {
            if let Some(owner) = self.registered_rtc(destination) {
                owner.send(RtcControl::Data(Box::new(RtcDataControl::RepairOutcome(
                    lease, request, status,
                ))));
            }
        } else if let Some(receiver) = self.registry.resolve_mut(destination)
            && receiver.write_fabric_repair_outcome(lease, request, status)
        {
            self.dirty.mark(destination, receiver);
        }
    }

    fn complete_fabric_receiver_stage(
        &mut self,
        receiver: ParticipantHandle,
        stage: crate::participant::data_fabric::ReceiverStage,
    ) {
        use pulsebeam_proto::data_endpoint::Endpoint;

        let work = stage.work;
        let resident = self.registered_rtc(receiver).is_some();
        if !resident
            && self
                .registry
                .resolve_mut(receiver)
                .and_then(|owner| owner.prepared_native_fabric_receiver(work))
                != Some(stage)
        {
            return;
        }
        let Endpoint::Subscriber(endpoint) = stage.binding.endpoint else {
            return;
        };
        let Some(track) = self.runtime.track_handle(stage.source) else {
            return;
        };
        let Some(source) = self.runtime.fabric_source_for_track(track) else {
            // Imported candidates can bind their SCTP channels before the peer receive route.
            return;
        };
        let attachment = (|| {
            if self.runtime.fabric_incarnation(source) != Some(endpoint.source) {
                return None;
            }
            let install_branch = if let Some(publisher) = self.runtime.source_origin(track) {
                if !self.fabric_publisher_authorized(publisher, source) {
                    return None;
                }
                true
            } else {
                self.runtime.is_shard_fabric_source(source)
            };
            let branch = if install_branch {
                self.install_fabric_branch(track, source, receiver, Emission::DATA)?
            } else {
                self.runtime.remote_fabric_branch(source, receiver)?
            };
            if self
                .runtime
                .fabric_handoff_owner(branch, receiver)
                .is_none()
            {
                self.runtime.retire_fabric_branch(branch, receiver);
                return None;
            }
            Some((branch, stage.binding))
        })();
        if resident {
            let Some(owner) = self
                .registered_rtc_path
                .as_mut()
                .and_then(|path| path.live_owner(receiver))
            else {
                return;
            };
            if let Some((branch, _)) = attachment {
                let already_pending = owner
                    .pending_data_receivers
                    .get(&branch)
                    .is_some_and(|pending| pending.work.scope().sequence >= work.scope().sequence);
                if already_pending
                    || self
                        .registry
                        .rtc_data_receiver(receiver, branch)
                        .is_some_and(|route| route.stage == stage)
                {
                    return;
                }
                owner.pending_data_receivers.insert(branch, stage);
            }
            owner
                .link
                .send(RtcControl::Data(Box::new(RtcDataControl::Install {
                    stage,
                    binding: attachment,
                })));
            return;
        }
        let completed = if let Some(owner) = self.registry.resolve_mut(receiver) {
            let mut sink =
                self.pipeline
                    .participant_sink(crate::shard::events::ParticipantBinding {
                        participant_id: owner.participant_id,
                        connection_id: owner.connection_id,
                        handle: receiver,
                    });
            let completed = owner.complete_native_fabric_receiver(work, attachment, &mut sink);
            self.dirty.mark(receiver, owner);
            completed
        } else {
            false
        };
        let Some((branch, _)) = attachment else {
            return;
        };
        if !completed {
            self.runtime.retire_fabric_branch(branch, receiver);
            return;
        }
        self.announce_shard_data_receiver(receiver, branch, work.reference);
    }

    fn announce_shard_data_receiver(
        &mut self,
        receiver: ParticipantHandle,
        branch: FabricLocalBranch,
        reference: u64,
    ) {
        if let Some(crate::shard::router::FabricOwner::Shard(binding)) =
            self.runtime.fabric_handoff_owner(branch, receiver)
            && let Some(connection) = self.registry.connection_id(receiver)
            && let Some(lease) =
                self.registry
                    .reliable_receiver(receiver, branch, self.fabric_unix_time())
            && lease.endpoint.source == binding.incarnation
        {
            let member = crate::route::fabric::ShardDataReceiver {
                connection,
                branch: lease.endpoint.branch,
            };
            if let Some(port) = self
                .runtime
                .register_ordered_receiver(branch, receiver, member)
            {
                self.pipeline
                    .push_shard_event(ShardEvent::ShardDataReceiverReady(
                        crate::route::fabric::ShardDataReady {
                            binding,
                            port,
                            reference,
                            receiver: member,
                        },
                    ));
            }
        }
    }

    fn complete_fabric_publisher_stage(
        &mut self,
        publisher: ParticipantHandle,
        stage: data_fabric::PublisherStage,
    ) {
        let preparation = stage.preparation;
        let owner = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.owners.get_mut(publisher));
        let (routed, has_space) = if let Some(owner) = owner {
            if !owner.is_live() {
                return;
            }
            let previous = owner
                .pending_data_publishers
                .iter()
                .enumerate()
                .find(|(_, pending)| pending.preparation.publication == preparation.publication);
            let previous = if let Some((index, pending)) = previous {
                if pending.preparation.work.scope().sequence >= preparation.work.scope().sequence {
                    return;
                }
                Some(owner.pending_data_publishers.swap_remove(index))
            } else {
                None
            };
            let has_space = owner.pending_data_publishers.len() < RTC_INPUT_CAPACITY.get();
            if let Some(previous) = previous {
                self.retire_data_publisher_reservation(previous);
            }
            (true, has_space)
        } else {
            (false, true)
        };
        let reserved = has_space
            .then(|| self.reserve_data_publisher_stage(publisher, stage))
            .flatten();
        let binding = reserved.map(|(_, binding)| binding);
        let pending = reserved.map(|(pending, _)| pending);
        if routed {
            let owner = self
                .registered_rtc_path
                .as_mut()
                .and_then(|path| path.live_owner(publisher));
            if let Some(owner) = owner
                && owner.link.send(RtcControl::AttachDataPublisher(Box::new(
                    DataPublisherInstall {
                        preparation,
                        binding,
                    },
                )))
            {
                owner.pending_data_publishers.extend(pending);
            } else if let Some(pending) = pending {
                self.retire_data_publisher_reservation(pending);
            }
            return;
        }
        let committed = self.registry.resolve_mut(publisher).and_then(|owner| {
            let mut sink =
                self.pipeline
                    .participant_sink(crate::shard::events::ParticipantBinding {
                        participant_id: owner.participant_id,
                        connection_id: owner.connection_id,
                        handle: publisher,
                    });
            let committed = owner.complete_native_fabric_publisher(preparation, binding, &mut sink);
            self.dirty.mark(publisher, owner);
            committed
        });
        if let Some(pending) = pending {
            self.finish_data_publisher(publisher, pending, committed);
        }
    }

    fn reserve_data_publisher_stage(
        &mut self,
        publisher: ParticipantHandle,
        stage: data_fabric::PublisherStage,
    ) -> Option<(PendingRtcPublisher, data_fabric::DataPublisherBinding)> {
        let publication = stage.preparation.publication;
        if self.runtime.track_handle(publication).is_some() {
            return None;
        }
        let connection = self.registry.connection_id(publisher)?;
        let track = self
            .runtime
            .install_local_track(publication, publisher, connection)?;
        let clock = stage
            .capture_clock
            .as_ref()
            .map(|clock| pulsebeam_proto::data_record::Clock {
                id: &clock.id,
                epoch: clock.epoch,
            });
        let Some(binding) =
            self.reserve_fabric_data_publisher(track, publisher, stage.prepared, clock)
        else {
            self.runtime.retire_track(publication);
            return None;
        };
        let pending = PendingRtcPublisher {
            preparation: stage.preparation,
            track,
            source: binding.0,
        };
        Some((pending, binding))
    }

    fn settle_registered_data_publisher(
        &mut self,
        publisher: ParticipantHandle,
        settlement: PublisherSettlement,
    ) {
        let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.owners.get_mut(publisher))
        else {
            return;
        };
        let Some(index) = owner
            .pending_data_publishers
            .iter()
            .position(|pending| pending.preparation == settlement.preparation)
        else {
            return;
        };
        let pending = owner.pending_data_publishers.swap_remove(index);
        let committed = settlement.committed.filter(|_| owner.authorizes_io());
        self.finish_data_publisher(publisher, pending, committed);
    }

    fn finish_data_publisher(
        &mut self,
        publisher: ParticipantHandle,
        pending: PendingRtcPublisher,
        committed: Option<PublisherCommit>,
    ) {
        if let Some(PublisherCommit { attached, track }) = committed
            && track.id() == pending.preparation.publication
            && self.registry.connection_id(publisher) == Some(track.meta().connection_id)
            && attached.source == pending.source
            && attached.installation == pending.preparation.installation
            && attached.authority.authorizes_now()
            && self
                .runtime
                .publish_reserved_data_source(pending.track, publisher, attached)
        {
            self.notify_quic_fabric_change(pending.track, track.id());
            self.pipeline
                .push_shard_event(ShardEvent::TrackPublished(track));
        } else {
            self.retire_data_publisher_reservation(pending);
        }
    }

    fn retire_data_publisher_reservation(&mut self, pending: PendingRtcPublisher) {
        let publication = pending.preparation.publication;
        if self.runtime.track_handle(publication) == Some(pending.track) {
            self.runtime.retire_track(publication);
        }
    }

    fn resolve_data_original(
        &mut self,
        publisher: ParticipantHandle,
        source: FabricSourceHandle,
        installation: pulsebeam_rtc::DataChannelInstallation,
        fragment: crate::route::fabric::local::RepairFragment,
        now: Instant,
    ) -> crate::participant::data_fabric::OriginalResolution {
        use crate::participant::data_fabric::OriginalResolution;
        if let Some(owner) = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(publisher))
            .filter(|owner| owner.authorizes_io())
        {
            let Some((data, fanout)) =
                self.runtime
                    .data_publisher_mut(source, publisher, installation)
            else {
                return OriginalResolution::Revoked;
            };
            let result = data.request_original(&fanout, fragment.unit_seq, fragment.index, now);
            if let OriginalResolution::Request(request) = result {
                owner
                    .link
                    .try_data(RtcDataControl::Original(source, installation, request));
            }
            return result;
        }
        let Some(owner) = self.registry.resolve_mut(publisher) else {
            return OriginalResolution::Revoked;
        };
        let Some((owned, endpoint)) = owner.authorize_fabric_original_request(source, installation)
        else {
            return OriginalResolution::Revoked;
        };
        let Some((data, fanout)) = self
            .runtime
            .data_publisher_mut(source, publisher, installation)
        else {
            return OriginalResolution::Revoked;
        };
        let result = data.request_original(&fanout, fragment.unit_seq, fragment.index, now);
        if let OriginalResolution::Request(request) = result {
            owner.send_fabric_original_request(owned, endpoint, request);
            self.dirty.mark(publisher, owner);
        }
        result
    }

    fn resolve_quic_data_original(
        &mut self,
        publisher: ParticipantHandle,
        source: FabricSourceHandle,
        fragment: crate::route::fabric::local::RepairFragment,
        now: Instant,
    ) -> crate::participant::data_fabric::OriginalResolution {
        use crate::participant::data_fabric::OriginalResolution;
        use pulsebeam_proto::data_control::publisher_observation::Record;
        let result = self
            .runtime
            .request_quic_data_original(source, publisher, fragment, now);
        if let OriginalResolution::Request(demand) = &result {
            self.registry.enqueue_quic_publisher_control(
                publisher,
                source,
                Record::RequestOriginal(*demand),
            );
        }
        result
    }

    pub(super) fn current_quic_grant(
        &self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
    ) -> Option<(super::participants::QuicGrant, u64)> {
        let now = self.fabric_unix_time()?;
        Some((
            self.registry
                .quic_grant(connection, transport, association, now)?,
            now,
        ))
    }

    pub(super) fn quic_connection_authority(
        &self,
        connection: crate::entity::ConnectionId,
        transport: crate::route::NodeTransportAddress,
        association: std::num::NonZeroU64,
        revision: u64,
    ) -> Option<&MediaAuthority> {
        let (grant, _) = self.current_quic_grant(connection, transport, association)?;
        (grant.revision == revision).then_some(())?;
        self.registry
            .quic_output_authority(self.registry.resolve_transport(transport)?, association)
    }

    pub(super) fn quic_delivery_authority(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
        ingress: Option<std::num::NonZeroU64>,
    ) -> Option<RtpWritePermission> {
        Some(RtpWritePermission {
            route: self
                .runtime
                .fabric_delivery_authority(branch, receiver, ingress)?,
            publisher: Self::publisher_output_authority(
                &self.runtime,
                &mut self.registry,
                self.registered_rtc_path.as_ref().map(|path| &path.owners),
                receiver,
                branch,
            )?,
        })
    }

    pub(super) fn quic_control_delivery_authority(
        &mut self,
        branch: FabricLocalBranch,
        receiver: ParticipantHandle,
    ) -> Option<(
        crate::route::fabric::local::BranchAuthority,
        PublisherOutputAuthority,
    )> {
        Some((
            self.runtime.fabric_branch_authority(branch, receiver)?,
            Self::publisher_output_authority(
                &self.runtime,
                &mut self.registry,
                self.registered_rtc_path.as_ref().map(|path| &path.owners),
                receiver,
                branch,
            )?,
        ))
    }

    pub(super) fn quic_output_owner(
        &self,
        transport: crate::route::NodeTransportAddress,
    ) -> Option<ParticipantHandle> {
        self.registry.resolve_transport(transport)
    }

    pub(super) fn quic_receiver_output_live(
        &self,
        receiver: ParticipantHandle,
        branch: FabricLocalBranch,
        expected: Option<crate::participant::data_fabric::SubscriberLease>,
    ) -> bool {
        self.registry
            .reliable_receiver(receiver, branch, self.fabric_unix_time())
            .is_some_and(|lease| expected.is_none_or(|expected| lease == expected))
    }

    pub(super) fn fabric_unix_time(&self) -> Option<u64> {
        self.wall
            .execution_time()
            .wall
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
    }

    pub(super) fn fabric_publisher_authorized(
        &mut self,
        publisher: ParticipantHandle,
        source: FabricSourceHandle,
    ) -> bool {
        if self.registry.is_quic_owner(publisher) {
            return self
                .runtime
                .quic_data_association(source, publisher)
                .or_else(|| self.runtime.quic_media_association(source, publisher))
                .zip(self.fabric_unix_time())
                .is_some_and(|(association, now)| {
                    self.registry
                        .quic_owner_authorized(publisher, association, now)
                });
        }
        if let Some(owner) = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(publisher))
        {
            if owner.authorizes_source(&self.runtime, source) {
                return true;
            }
            self.runtime.fence_local_fabric_source(source, publisher);
            return false;
        }
        if self
            .runtime
            .rtc_publisher_authority(source, publisher)
            .is_some_and(|authority| !authority.authorizes_now())
        {
            self.runtime.fence_local_fabric_source(source, publisher);
            return false;
        }
        if !self.fabric_io_authorized(publisher) {
            self.runtime.retire_fabric_participant(publisher);
            return false;
        }
        let data = self
            .runtime
            .local_fabric_publication(source, publisher)
            .is_some_and(|publication| publication.kind() == crate::entity::TrackKind::Data);
        if !self.registry.resolve_mut(publisher).is_some_and(|owner| {
            if data {
                owner.fabric_data_source_authorized(source)
            } else {
                owner.fabric_source_authorized(source)
            }
        }) {
            self.runtime.fence_local_fabric_source(source, publisher);
            return false;
        }
        true
    }

    fn accept_reliable_data_admission(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        admission: crate::participant::data_fabric::ReliableAdmission,
        now: Instant,
    ) -> bool {
        if now >= admission.expires || !self.fabric_publisher_authorized(publisher, source) {
            return false;
        }
        let resident = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(publisher))
            .filter(|owner| owner.authorizes_io());
        let installed = if resident.is_some() {
            self.runtime
                .data_publisher(source, publisher, admission.installation)
                .is_some()
        } else {
            self.registry
                .resolve_mut(publisher)
                .and_then(|owner| owner.reliable_publisher_lease(source, admission.installation))
                .is_some()
        };
        if !installed {
            return false;
        }
        let unix_now = self.fabric_unix_time();
        let registry = &mut self.registry;
        let accepted = self.runtime.accept_local_data_expectation(
            source,
            publisher,
            admission,
            now,
            |branch, destination| {
                registry
                    .reliable_receiver(destination, branch, unix_now)
                    .map(|lease| lease.endpoint.branch)
            },
        );
        if !accepted {
            return false;
        }
        if admission.acknowledge {
            if let Some(owner) = resident {
                owner
                    .link
                    .try_data(RtcDataControl::PublisherAck(source, admission));
            } else if let Some(owner) = registry.resolve_mut(publisher)
                && owner.acknowledge_fabric_admission(source, admission)
            {
                self.dirty.mark(publisher, owner);
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn offer_fabric(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) -> Result<Offers, Rejection> {
        self.offer_fabric_publication(
            publisher,
            now,
            crate::participant::event::FabricPublication {
                source,
                arrival,
                sequence,
                packet,
                reliable: None,
            },
        )
    }

    #[cfg(test)]
    fn offer_fabric_publication(
        &mut self,
        publisher: ParticipantHandle,
        now: Instant,
        publication: crate::participant::event::FabricPublication,
    ) -> Result<Offers, Rejection> {
        let crate::participant::event::FabricPublication {
            source,
            arrival,
            sequence,
            packet,
            reliable,
        } = publication;
        if !self.fabric_publisher_authorized(publisher, source) {
            return Err(Rejection::Binding);
        }
        let data = packet.header().profile == pulsebeam_core::fabric::Profile::Data;
        let report = self
            .runtime
            .offer_fabric(source, publisher, now, arrival, sequence, packet)?;
        if !data {
            self.dispatch_fabric_rtp_ready(source, now);
        }
        if data {
            self.drain_after_data_offer(now, source, sequence, reliable, &report);
        }
        self.refresh_after_fabric_offer(source, now, &report);
        Ok(report)
    }

    fn process_fabric_publisher_input(
        &mut self,
        publisher: ParticipantHandle,
        input: crate::participant::event::PublisherInput,
        data_time: crate::participant::data_fabric::DataTime,
        reference: Option<crate::clock::reference::Estimate>,
        now: Instant,
    ) {
        use crate::participant::{
            data_fabric::Error,
            event::{DataPublisherInput, PublisherInput, PublisherInputKind},
        };
        let PublisherInput { source, at, kind } = input;
        let (installation, input) = match kind {
            PublisherInputKind::Data(installation, input) => (installation, input),
            PublisherInputKind::SenderReport(report) => {
                if self.fabric_publisher_authorized(publisher, source) {
                    self.runtime
                        .observe_fabric_sender_report(source, publisher, at, report);
                }
                return;
            }
        };
        if !self.fabric_publisher_authorized(publisher, source) {
            return;
        }
        let resident = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(publisher))
            .filter(|owner| owner.authorizes_io());
        let mut inline = self
            .registry
            .resolve_mut(publisher)
            .filter(|owner| owner.fabric_data_input_installation(source) == Some(installation));
        if resident.is_none() && inline.is_none() {
            return;
        }
        let Some((data, mut fanout)) =
            self.runtime
                .data_publisher_mut(source, publisher, installation)
        else {
            return;
        };
        match input {
            DataPublisherInput::Publish(bytes) => {
                let publication = data.publish(&mut fanout, &bytes, at, data_time);
                drop(fanout);
                match publication {
                    Ok(position) => self.offer_fabric_data_position(publisher, now, position),
                    Err(Error::SourceConflict) => {
                        self.runtime.fence_local_fabric_source(source, publisher);
                        if let Some(owner) = resident {
                            owner.link.send(RtcControl::Data(Box::new(
                                RtcDataControl::RetirePublisher(source, installation),
                            )));
                        } else if let Some(owner) = inline.as_mut()
                            && owner.retire_fabric_data_input(source, installation)
                        {
                            self.dirty.mark(publisher, owner);
                        }
                    }
                    Err(_) => (),
                }
            }
            DataPublisherInput::OriginalUnavailable(demand) => {
                data.original_unavailable(&fanout, demand, at);
            }
            DataPublisherInput::Clock(control) => {
                if let Some(response) =
                    reference.and_then(|reference| data.clock_control(control, at, reference))
                {
                    if let Some(owner) = resident {
                        owner.link.try_data(RtcDataControl::PublisherClock(
                            source,
                            installation,
                            response,
                        ));
                    } else if let Some(owner) = inline
                        && owner.write_native_clock_challenge(source, installation, response)
                    {
                        self.dirty.mark(publisher, owner);
                    }
                }
            }
        }
    }

    fn offer_fabric_data_position(
        &mut self,
        publisher: ParticipantHandle,
        now: Instant,
        publication: crate::participant::event::FabricDataPosition,
    ) {
        let source = publication.source;
        if !self.fabric_publisher_authorized(publisher, source)
            || (self.registered_rtc(publisher).is_none()
                && self
                    .registry
                    .resolve_mut(publisher)
                    .and_then(|owner| owner.fabric_data_input_installation(source))
                    != Some(publication.installation))
            || self
                .runtime
                .data_publisher(source, publisher, publication.installation)
                .is_none_or(|(data, fanout)| {
                    data.sequence_anchor().is_none()
                        || fanout.endpoint_data(publication.sequence).is_none()
                })
        {
            return;
        }
        if let Some(admission) = publication.reliable
            && !self.accept_reliable_data_admission(source, publisher, admission, now)
        {
            return;
        }
        if let Ok(report) = self.runtime.offer_fabric_data(publisher, now, &publication) {
            self.drain_after_data_offer(
                now,
                source,
                publication.sequence,
                publication.reliable,
                &report,
            );
        }
    }

    fn drain_after_data_offer<I>(
        &mut self,
        now: Instant,
        source: FabricSourceHandle,
        sequence: u64,
        reliable: Option<crate::participant::data_fabric::ReliableAdmission<I>>,
        report: &Offers,
    ) {
        if report.enqueued != 0 || (reliable.is_some() && report.duplicates != 0) {
            if let Some(admission) = reliable
                && let Some(mut fanout) = self.runtime.repair_fanout(source)
            {
                fanout.claim_live_data(
                    now,
                    crate::route::fabric::local::RepairFragment {
                        unit_seq: admission.unit.unit_seq,
                        index: admission.fragment_index,
                    },
                    sequence,
                );
            }
            self.dispatch_fabric_data_ready(source, now);
        }
    }

    fn refresh_after_fabric_offer(
        &mut self,
        source: FabricSourceHandle,
        now: Instant,
        report: &Offers,
    ) {
        if let Some((branch, destination)) = self.awaiting_fabric_refresh(source, report) {
            self.request_fabric_refresh(destination, branch, now);
        }
    }

    fn awaiting_fabric_refresh(
        &mut self,
        source: FabricSourceHandle,
        report: &Offers,
    ) -> Option<(FabricLocalBranch, ParticipantHandle)> {
        if report.awaiting_entry == 0 && report.suspended == 0 {
            return None;
        }
        self.fabric_refresh_candidate(source)
    }

    fn fabric_refresh_candidate(
        &mut self,
        source: FabricSourceHandle,
    ) -> Option<(FabricLocalBranch, ParticipantHandle)> {
        let unix_now = self.fabric_unix_time();
        let registry = &mut self.registry;
        let rtc = self.registered_rtc_path.as_deref();
        self.runtime
            .awaiting_fabric_refresh(source, |_, destination| {
                Self::rtc_fabric_io_authorized(registry, rtc, destination)
                    || unix_now
                        .is_some_and(|now| registry.current_quic_owner_authorized(destination, now))
            })
    }

    #[cfg(test)]
    pub(super) fn attach_fabric_rtp_egress(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        leg: crate::rtp::fabric_egress::SenderLeg<FabricLocalBranch>,
        source: crate::rtp::fabric_egress::SourceMetadata,
    ) -> bool {
        let Some(crate::shard::router::FabricOwner::Local(publisher)) =
            self.runtime.fabric_handoff_owner(branch, destination)
        else {
            return false;
        };
        self.fabric_publisher_authorized(publisher, branch.source())
            && self
                .registry
                .resolve_mut(destination)
                .is_some_and(|receiver| receiver.attach_fabric_rtp_output(branch, leg, source))
    }

    fn local_rtp_profile_enabled(profile: pulsebeam_core::fabric::Profile) -> bool {
        use pulsebeam_core::fabric::Profile;
        profile == Profile::Opus || profile.is_video()
    }

    fn stage_local_rtp_receiver(&mut self, destination: ParticipantHandle, fact: ReadyRtpReceiver) {
        let resident = self.registered_rtc(destination).is_some();
        if resident && !self.runtime.receivers(fact.track).contains(&destination) {
            return;
        }
        self.bind_rtp_receiver(destination, fact, true, resident);
    }

    fn bind_ready_fabric_rtp(
        &mut self,
        destination: ParticipantHandle,
        track: crate::keys::TrackHandle,
        mid: crate::media::Mid,
        primary: u32,
        profile: Profile,
        managed: bool,
    ) {
        let Some(receiver) = self.registry.resolve_mut(destination) else {
            return;
        };
        let fact = ReadyRtpReceiver {
            reference: 0,
            track,
            mid,
            primary,
            profile,
            selected: receiver.selected_fabric_video_encoding(mid, track),
            wan_targets: receiver.wan_allowed_targets(track, Instant::now()),
            branches: receiver.fabric_rtp_output_branches(mid),
        };
        self.bind_rtp_receiver(destination, fact, managed, false);
    }

    fn bind_rtp_receiver(
        &mut self,
        destination: ParticipantHandle,
        fact: ReadyRtpReceiver,
        managed: bool,
        resident: bool,
    ) {
        let ReadyRtpReceiver {
            track,
            mid,
            primary,
            profile,
            ..
        } = fact;
        if !Self::local_rtp_profile_enabled(profile) {
            return;
        }
        let track_source = self.runtime.fabric_source_for_track(track);
        let project_wan = managed
            && profile == Profile::Vp9
            && track_source.is_some_and(|source| self.runtime.can_project_network_vp9(source));
        let whole = track_source
            .filter(|&source| !project_wan && self.runtime.fabric_dd_source(source).is_none());
        let selected = whole.is_none().then_some(fact.selected).flatten();
        let mut committed = None;
        let mut restaged = None;
        if let Some((bound, active)) = fact.branches {
            let live = |branch| {
                self.runtime
                    .fabric_handoff_owner(branch, destination)
                    .is_some()
            };
            committed = active.filter(|&branch| live(branch));
            let bound_live = live(bound);
            if let Some(branch) = active.filter(|branch| Some(*branch) != committed) {
                self.retire_bound_fabric_rtp(destination, branch);
            }
            if bound_live {
                if Some(bound.source()) == whole {
                    self.update_managed_wan_targets(destination, bound, fact.wan_targets);
                    return;
                }
                if self.runtime.fabric_branch_video_source(bound).is_some_and(
                    |(bound_track, encoding)| {
                        track == bound_track
                            && selected.is_some_and(|(selected, target)| {
                                encoding.is_none_or(|encoding| {
                                    selected.matches(encoding.primary, encoding.rid)
                                }) && self.runtime.fabric_branch_target(bound) == Some(target)
                            })
                    },
                ) {
                    self.update_managed_wan_targets(destination, bound, fact.wan_targets);
                    return;
                }
                // A new request can replace a staged branch, but it cannot replace
                // the sender's committed epoch until a qualified packet is accepted.
                if Some(bound) != committed {
                    if project_wan
                        && track_source == Some(bound.source())
                        && let Some(target) = selected.and_then(|(_, index)| {
                            pulsebeam_core::dd::evidence::DecodeTarget::new(index)
                        })
                        && self.fabric_io_authorized(destination)
                    {
                        restaged = self.runtime.restage_network_vp9_branch(
                            Instant::now(),
                            bound,
                            destination,
                            target,
                        );
                    }
                    self.retire_bound_fabric_rtp(destination, bound);
                }
            }
            if selected.is_none()
                && let Some(branch) = committed.take()
            {
                self.retire_bound_fabric_rtp(destination, branch);
            }
        }
        let source = match selected {
            Some((encoding, _)) if !project_wan => {
                self.runtime.fabric_source_for_encoding(track, encoding)
            }
            _ => track_source,
        };
        let Some(source) = source else { return };
        let Some(emission) = self
            .runtime
            .fabric_emission(source)
            .filter(|emission| emission.profile() == profile)
        else {
            return;
        };
        let requires_dd = project_wan || self.runtime.fabric_dd_source(source).is_some();
        let vp9_dd = profile == pulsebeam_core::fabric::Profile::Vp9 && emission.carries_video_dd();
        if (requires_dd && selected.is_none()) || (managed && vp9_dd && !requires_dd) {
            return;
        }
        let install_branch = project_wan
            || self.runtime.source_origin(track).is_some()
            || self.runtime.is_shard_fabric_source(source);
        let reuse = committed.filter(|&branch| {
            branch.source() == source
                && self.runtime.fabric_branch_target(branch) == selected.map(|(_, target)| target)
        });
        let branch = if let Some(branch) = reuse.or(restaged) {
            Some(branch)
        } else if install_branch && requires_dd {
            let Some(target) = selected
                .and_then(|(_, index)| pulsebeam_core::dd::evidence::DecodeTarget::new(index))
            else {
                return;
            };
            if !self.fabric_io_authorized(destination) {
                return;
            }
            if project_wan {
                // The whole-stream reservation is not used by a managed VP9
                // viewer. Remove it before reserving the projected branch.
                self.runtime
                    .retire_unbound_network_video_branch(source, destination);
            }
            self.runtime
                .install_fabric_branch(track, source, destination, emission, Some(target))
        } else if install_branch {
            self.install_fabric_branch(track, source, destination, emission)
        } else if self.fabric_io_authorized(destination)
            && self.runtime.receivers(track).contains(&destination)
        {
            self.runtime.remote_fabric_branch(source, destination)
        } else {
            None
        };
        let Some(branch) = branch else {
            if project_wan {
                tracing::debug!(
                    ?destination,
                    ?selected,
                    "WAN VP9 projection branch unavailable"
                );
            }
            return;
        };
        if resident {
            let Some(owner) = self
                .registered_rtc_path
                .as_mut()
                .and_then(|path| path.live_owner(destination))
            else {
                self.runtime.retire_fabric_branch(branch, destination);
                return;
            };
            // The resident reported a different bound branch. A previous install
            // of this branch (including the committed predecessor) cannot ack a rebind.
            if owner
                .managed_rtp
                .get(&branch)
                .is_some_and(|route| !route.installed && route.fact == fact)
            {
                return;
            }
            if owner
                .link
                .send(RtcControl::BindRtp(Box::new(ManagedRtpBinding {
                    fact,
                    branch,
                    emission,
                    requires_dd,
                })))
            {
                owner.managed_rtp.insert(
                    branch,
                    ManagedRtpRoute {
                        fact,
                        requires_dd,
                        project_wan,
                        installed: false,
                    },
                );
            } else {
                self.runtime.retire_fabric_branch(branch, destination);
            }
            return;
        }
        if !self.registry.resolve_mut(destination).is_some_and(|owner| {
            owner.bind_local_rtp_output(branch, mid, primary, emission, requires_dd)
        }) {
            if install_branch && reuse.is_none() {
                self.runtime.retire_fabric_branch(branch, destination);
            }
            return;
        }
        if project_wan {
            tracing::debug!(
                ?destination,
                ?branch,
                ?selected,
                "Staged WAN VP9 projection"
            );
            let now = Instant::now();
            let downshift = Self::wan_vp9_downshift(
                &self.runtime,
                &mut self.registry,
                branch,
                destination,
                now,
            );
            if let Some(previous) = downshift
                && let Some(receiver) = self.registry.resolve_mut(destination)
            {
                self.runtime.stage_network_vp9_downshift(
                    now,
                    previous,
                    branch,
                    destination,
                    |position| receiver.fabric_rtp_forwarded(mid, previous, position),
                );
            }
            if let Some(interest) = self.runtime.network_media_refresh(source, now) {
                self.pipeline
                    .push_shard_event(ShardEvent::NetworkMediaRefresh(Box::new(interest)));
            } else if self.wan_vp9_followups.len() < MAX_WAN_VP9_FOLLOWUPS
                && let Some(at) = self.runtime.network_vp9_followup_at(source, now)
                && downshift.is_some()
            {
                self.wan_vp9_followups.insert((at, source));
            }
        } else if requires_dd
            || matches!(
                profile,
                pulsebeam_core::fabric::Profile::H264 | pulsebeam_core::fabric::Profile::Av1
            )
        {
            self.pipeline.request_fabric_refresh(destination, branch);
        }
        if self.runtime.fabric_branch_has_pending(branch, destination) {
            self.drive_rtc_fabric_rtp(branch, destination, Instant::now());
        }
    }

    fn update_managed_wan_targets(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
        targets: Option<(u32, Instant)>,
    ) {
        if let Some(route) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.live_owner(destination))
            .and_then(|owner| owner.managed_rtp.get_mut(&branch))
            .filter(|route| route.installed)
        {
            route.fact.wan_targets = targets;
        }
    }

    fn settle_managed_rtp_binding(
        &mut self,
        destination: ParticipantHandle,
        result: RtcRtpBindingResult,
    ) {
        let branch = result.branch;
        let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.live_owner(destination))
        else {
            return;
        };
        let Some(route) = owner
            .managed_rtp
            .get(&branch)
            .filter(|route| route.fact == result.fact)
        else {
            return;
        };
        if !result.installed
            || self
                .runtime
                .fabric_handoff_owner(branch, destination)
                .is_none()
        {
            self.retire_bound_fabric_rtp(destination, branch);
            return;
        }
        if route.project_wan
            && let Some(previous) = route
                .fact
                .branches
                .and_then(|(_, active)| active)
                .filter(|old| *old != branch && old.source() == branch.source())
        {
            owner.staged_wan.insert(previous, branch);
            if let Some((old_target, new_target)) = self
                .runtime
                .fabric_branch_target(previous)
                .zip(self.runtime.fabric_branch_target(branch))
                && let Some(positions) =
                    self.runtime
                        .network_vp9_downshift_positions(previous, branch, destination)
            {
                owner
                    .link
                    .send(RtcControl::ProveDownshift(Box::new(WanDownshiftProbe {
                        fact: route.fact,
                        previous,
                        next: branch,
                        old_target,
                        new_target,
                        positions,
                    })));
                return;
            }
        }
        self.activate_managed_rtp_binding(destination, branch);
    }

    fn settle_wan_downshift(
        &mut self,
        destination: ParticipantHandle,
        outcome: WanDownshiftResult,
    ) {
        let WanDownshiftResult {
            previous,
            next,
            positions,
        } = outcome;
        let current = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(destination))
            .is_some_and(|owner| {
                owner.authorizes_io()
                    && owner.staged_wan.get(&previous) == Some(&next)
                    && owner
                        .managed_rtp
                        .get(&next)
                        .is_some_and(|route| !route.installed)
            });
        if !current {
            return;
        }
        if !positions.is_empty() {
            self.runtime.stage_network_vp9_downshift(
                Instant::now(),
                previous,
                next,
                destination,
                |position| positions.binary_search(&position).is_ok(),
            );
        }
        self.activate_managed_rtp_binding(destination, next);
    }

    fn activate_managed_rtp_binding(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        let Some(route) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.live_owner(destination))
            .and_then(|owner| owner.managed_rtp.get_mut(&branch))
        else {
            return;
        };
        route.installed = true;
        if route.project_wan {
            let now = Instant::now();
            if let Some(interest) = self.runtime.network_media_refresh(branch.source(), now) {
                self.pipeline
                    .push_shard_event(ShardEvent::NetworkMediaRefresh(Box::new(interest)));
            } else if self.wan_vp9_followups.len() < MAX_WAN_VP9_FOLLOWUPS
                && let Some(at) = self.runtime.network_vp9_followup_at(branch.source(), now)
                && route
                    .fact
                    .branches
                    .and_then(|(_, active)| active)
                    .is_some_and(|previous| previous.source() == branch.source())
            {
                self.wan_vp9_followups.insert((at, branch.source()));
            }
        } else if route.requires_dd || matches!(route.fact.profile, Profile::H264 | Profile::Av1) {
            self.pipeline.request_fabric_refresh(destination, branch);
        }
        self.schedule_rtc_fabric_reader(branch, destination);
    }

    fn wan_vp9_downshift(
        runtime: &ShardRuntime,
        registry: &mut ParticipantRegistry,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
    ) -> Option<FabricLocalBranch> {
        let receiver = registry
            .resolve_mut(destination)
            .filter(|owner| owner.fabric_io_authorized())?;
        let previous = receiver
            .staged_fabric_predecessor(branch)
            .filter(|old| old.source() == branch.source())?;
        let (track, _) = runtime.fabric_branch_video_source(branch)?;
        let old = runtime.fabric_branch_target(previous)?;
        let next = runtime.fabric_branch_target(branch)?;
        let (allowed, _) = receiver.wan_allowed_targets(track, now)?;
        (allowed & (1 << old) == 0 && allowed & (1 << next) != 0).then_some(previous)
    }

    fn advance_wan_vp9_followups(&mut self, now: Instant) {
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            if !self
                .wan_vp9_followups
                .first()
                .is_some_and(|(at, _)| *at <= now)
            {
                break;
            }
            let Some((at, source)) = self.wan_vp9_followups.pop_first() else {
                break;
            };
            if self.runtime.network_vp9_followup_at(source, now) != Some(at) {
                continue;
            }
            let runtime = &self.runtime;
            let registry = &mut self.registry;
            let residents = self.registered_rtc_path.as_ref().map(|path| &path.owners);
            let waiting = runtime.can_project_network_vp9(source)
                && runtime
                    .awaiting_fabric_refresh(source, |branch, destination| {
                        if let Some(owner) = residents.and_then(|owners| owners.get(destination)) {
                            return owner.authorizes_io()
                                && owner.managed_rtp.get(&branch).is_some_and(|route| {
                                    route
                                        .fact
                                        .branches
                                        .and_then(|(_, active)| active)
                                        .is_some_and(|previous| {
                                            owner.staged_wan.get(&previous) == Some(&branch)
                                                && runtime
                                                    .fabric_branch_target(previous)
                                                    .zip(runtime.fabric_branch_target(branch))
                                                    .is_some_and(|(old, next)| {
                                                        route.fact.wan_targets.is_some_and(
                                                            |(allowed, until)| {
                                                                now < until
                                                                    && allowed & (1 << old) == 0
                                                                    && allowed & (1 << next) != 0
                                                            },
                                                        )
                                                    })
                                        })
                                });
                        }
                        Self::wan_vp9_downshift(runtime, registry, branch, destination, now)
                            .is_some()
                    })
                    .is_some();
            if waiting && let Some(interest) = self.runtime.network_vp9_followup(source, now) {
                self.pipeline
                    .push_shard_event(ShardEvent::NetworkMediaRefresh(Box::new(interest)));
            }
        }
    }

    fn retire_bound_fabric_rtp(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
    ) {
        self.runtime.retire_fabric_branch(branch, destination);
        self.ready_rtc_fabric.retire((destination, branch));
        if let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.owners.get_mut(destination))
        {
            if let Some(whep) = &mut owner.whep
                && whep.branch == Some(branch)
            {
                whep.branch = None;
            }
            owner.managed_rtp.remove(&branch);
            owner
                .staged_wan
                .retain(|previous, next| *previous != branch && *next != branch);
            owner.blocked_rtp.remove(&branch);
            owner.ready_rtp.retain(|&ready| ready != branch);
            owner.link.send(RtcControl::RetireRtp(branch));
        }
        if let Some(receiver) = self.registry.resolve_mut(destination) {
            receiver.blocked_fabric_rtp.remove(&branch);
            receiver.retire_fabric_rtp_scope(branch);
            self.dirty.mark(destination, receiver);
        }
    }

    fn dispatch_fabric_rtp_ready(&mut self, source: FabricSourceHandle, now: Instant) {
        while let Some((branch, destination)) = self.runtime.pop_fabric_live_readiness(source) {
            self.schedule_live_fabric_reader(branch, destination);
        }
        self.drive_rtc_fabric_readers(now);
    }

    fn schedule_live_fabric_reader(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
    ) {
        if !self
            .registry
            .schedule_quic_fabric_reader(destination, branch)
        {
            self.schedule_rtc_fabric_reader(branch, destination);
        }
    }

    fn schedule_rtc_fabric_reader(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
    ) {
        if self.runtime.fabric_branch_has_pending(branch, destination)
            && let Some(profile) = self
                .runtime
                .fabric_emission(branch.source())
                .map(Emission::profile)
            && !self
                .registry
                .resolve_mut(destination)
                .is_some_and(|receiver| receiver.blocked_fabric_rtp.contains(&branch))
        {
            self.ready_rtc_fabric.signal((destination, branch), profile);
        }
    }

    #[cfg(test)]
    fn rearm_rtc_fabric_readers(&mut self, destination: ParticipantHandle) {
        let Some(receiver) = self.registry.resolve_mut(destination) else {
            return;
        };
        for branch in std::mem::take(&mut receiver.blocked_fabric_rtp) {
            self.schedule_rtc_fabric_reader(branch, destination);
        }
    }

    fn drive_rtc_fabric_readers(&mut self, now: Instant) {
        for _ in 0..RTC_FABRIC_READ_BUDGET {
            let Some((destination, branch)) = self.ready_rtc_fabric.take(now) else {
                break;
            };
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_counter("fabric_rtc_reader_probe");
            let Some(profile) = self
                .runtime
                .fabric_emission(branch.source())
                .map(Emission::profile)
            else {
                continue;
            };
            if profile == Profile::Data {
                if self.drain_fabric_data_branch(branch, destination, now) {
                    self.schedule_rtc_fabric_reader(branch, destination);
                }
            } else {
                self.drive_rtc_fabric_rtp(branch, destination, now);
            }
        }
    }

    fn drive_rtc_fabric_rtp(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
    ) {
        if self.registered_rtc(destination).is_some() {
            self.queue_registered_rtp_offer(destination, branch, now);
            return;
        }
        #[cfg(feature = "sim")]
        let source = branch.source();
        let video_source = self.runtime.fabric_branch_video_source(branch);
        if !self
            .registry
            .resolve_mut(destination)
            .is_some_and(|receiver| {
                !receiver.blocked_fabric_rtp.contains(&branch)
                    && receiver.has_fabric_rtp_output(branch)
                    && video_source.is_none_or(|(track, encoding)| {
                        self.runtime
                            .fabric_branch_target(branch)
                            .is_some_and(|target| {
                                receiver
                                    .fabric_video_output_selects(branch, track, encoding, target)
                            })
                    })
            })
        {
            return;
        }
        if self.runtime.fabric_branch_has_pending(branch, destination) {
            match self.deliver_fabric_rtp(branch, destination, now, video_source) {
                RtcFabricRtpStep::Accepted(_profile, replaced) => {
                    if let Some(branch) = replaced {
                        self.retire_bound_fabric_rtp(destination, branch);
                    }
                    if let Some(receiver) = self.registry.resolve_mut(destination) {
                        self.dirty.mark(destination, receiver);
                        #[cfg(feature = "sim")]
                        {
                            crate::sim_metrics::record_routing_counter("fabric_rtp_enqueued");
                            if self.runtime.is_windowed_network_fabric_source(source) {
                                use pulsebeam_core::fabric::Profile;
                                if let Some(counter) = match _profile {
                                    Profile::Vp9 => Some("fabric_rtp_vp9_wan_enqueued"),
                                    Profile::Av1 => Some("fabric_rtp_av1_wan_enqueued"),
                                    _ => None,
                                } {
                                    crate::sim_metrics::record_routing_counter(counter);
                                }
                            }
                            if receiver.has_whep_output() {
                                crate::sim_metrics::record_routing_counter(
                                    "fabric_whep_rtp_enqueued",
                                );
                            }
                            if self.runtime.is_shard_fabric_source(source) {
                                crate::sim_metrics::record_routing_counter(
                                    "fabric_rtp_shard_enqueued",
                                );
                                use pulsebeam_core::fabric::Profile;
                                match _profile {
                                    Profile::Opus => {
                                        crate::sim_metrics::record_routing_counter(
                                            "fabric_rtp_opus_shard_enqueued",
                                        );
                                    }
                                    Profile::H264 => {
                                        crate::sim_metrics::record_routing_counter(
                                            "fabric_rtp_h264_shard_enqueued",
                                        );
                                    }
                                    _ => {}
                                }
                            } else if matches!(
                                self.runtime.fabric_handoff_owner(branch, destination),
                                Some(crate::shard::router::FabricOwner::Local(_))
                            ) {
                                use pulsebeam_core::fabric::Profile;
                                match _profile {
                                    Profile::Opus => {
                                        crate::sim_metrics::record_routing_counter(
                                            "fabric_rtp_opus_local_enqueued",
                                        );
                                    }
                                    Profile::H264 => {
                                        crate::sim_metrics::record_routing_counter(
                                            "fabric_rtp_h264_local_enqueued",
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    self.schedule_rtc_fabric_reader(branch, destination);
                }
                RtcFabricRtpStep::Empty => {}
                RtcFabricRtpStep::Deferred => {
                    if let Some(receiver) = self.registry.resolve_mut(destination) {
                        receiver.blocked_fabric_rtp.insert(branch);
                    }
                }
                RtcFabricRtpStep::Rejected { reason, discarded } => {
                    #[cfg(feature = "sim")]
                    if reason
                        == crate::rtp::fabric_egress::AdmissionError::Rtc(
                            pulsebeam_rtc::WriteError::RtpTooLarge,
                        )
                    {
                        crate::sim_metrics::record_routing_counter("fabric_rtp_egress_too_large");
                    }
                    tracing::debug!(?reason, "Rejected local Fabric RTP");
                    if discarded {
                        self.schedule_rtc_fabric_reader(branch, destination);
                    }
                }
            }
        }
    }

    fn registered_whep(&self, destination: ParticipantHandle) -> Option<&WhepRoute> {
        self.registered_rtc_path
            .as_ref()?
            .owners
            .get(destination)
            .filter(|owner| owner.is_live())?
            .whep
            .as_ref()
    }

    fn rebind_registered_whep(
        &mut self,
        destination: ParticipantHandle,
        track: crate::keys::TrackHandle,
        publication: crate::entity::PublicationKey,
    ) -> bool {
        let Some(whep) = self.registered_whep(destination) else {
            return false;
        };
        let binding = whep.binding;
        let previous = whep.branch;
        if binding.publication != publication || !self.fabric_io_authorized(destination) {
            return true;
        }
        let Some(source) = self.runtime.fabric_source_for_track(track) else {
            return true;
        };
        if previous.is_some_and(|branch| {
            branch.source() == source
                && self
                    .runtime
                    .fabric_handoff_owner(branch, destination)
                    .is_some()
        }) {
            return true;
        }
        if let Some(previous) = previous {
            self.retire_bound_fabric_rtp(destination, previous);
        }
        let Some(emission) = self
            .runtime
            .fabric_emission(source)
            .filter(|emission| emission.profile() == binding.profile)
        else {
            return true;
        };
        if self.runtime.fabric_dd_source(source).is_some() {
            return true;
        }
        let branch = if self.runtime.source_origin(track).is_some()
            || self.runtime.is_shard_fabric_source(source)
        {
            self.install_fabric_branch(track, source, destination, emission)
        } else {
            self.runtime.remote_fabric_branch(source, destination)
        };
        if let Some(branch) = branch
            && let Some(owner) = self
                .registered_rtc_path
                .as_mut()
                .and_then(|path| path.owners.get_mut(destination))
            && owner.is_live()
            && let Some(whep) = &mut owner.whep
            && owner.link.send(RtcControl::BindWhep {
                branch,
                mid: binding.mid,
                primary: binding.primary,
                emission,
            })
        {
            whep.branch = Some(branch);
            if self.runtime.fabric_branch_has_pending(branch, destination) {
                self.queue_registered_rtp_offer(destination, branch, Instant::now());
            }
        }
        true
    }

    fn queue_registered_rtp_offer(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
        now: Instant,
    ) {
        let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.live_owner(destination))
        else {
            return;
        };
        if !owner.owns_rtp_branch(branch) || owner.blocked_rtp.contains(&branch) {
            return;
        }
        if owner.pending_rtp.is_some() {
            if !owner.ready_rtp.contains(&branch) {
                owner.ready_rtp.push_back(branch);
            }
            return;
        }
        if !self.authorize_fabric_delivery(branch, destination) {
            return;
        }
        let Some(path) = self.registered_rtc_path.as_mut() else {
            return;
        };
        let Some(publisher) = Self::publisher_output_authority(
            &self.runtime,
            &mut self.registry,
            Some(&path.owners),
            destination,
            branch,
        ) else {
            return;
        };
        let Some(owner) = path.owners.get_mut(destination) else {
            return;
        };
        let video = if owner.managed_rtp.contains_key(&branch) {
            self.runtime
                .fabric_branch_video_source(branch)
                .zip(self.runtime.fabric_branch_target(branch))
                .map(|((track, encoding), target)| RtpVideoSelection {
                    track,
                    encoding,
                    target,
                })
        } else {
            None
        };
        if let Some((Some((sequence, capture)), receipt)) =
            self.runtime
                .with_fabric_rtp(branch, destination, now, None, |offer, route| {
                    let sequence = offer.sequence;
                    let capture = offer.evidence.capture;
                    owner
                        .link
                        .send(RtcControl::Rtp(Box::new(RtcRtpOffer {
                            branch,
                            sequence,
                            offer: offer.into_owned(),
                            video,
                            permission: RtpWritePermission { route, publisher },
                        })))
                        .then_some((sequence, capture))
                })
        {
            owner.pending_rtp = Some(PendingRtcRtpAdmission {
                branch,
                sequence,
                receipt,
                capture,
            });
        }
    }

    fn settle_registered_rtp_admission(
        &mut self,
        destination: ParticipantHandle,
        admission: RtcRtpAdmission,
    ) {
        use crate::participant::OwnedRtpAdmission;
        use crate::rtp::fabric_egress::AdmissionError;
        let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.live_owner(destination))
        else {
            return;
        };
        let Some(pending) = owner.pending_rtp.take() else {
            return;
        };
        if (pending.branch, pending.sequence) != (admission.branch, admission.sequence) {
            owner.link.stop();
            return;
        }
        let branch = pending.branch;
        let wanted = owner.owns_rtp_branch(branch);
        #[cfg(feature = "sim")]
        let whep = owner
            .whep
            .as_ref()
            .is_some_and(|route| route.branch == Some(branch));
        let deferred = matches!(
            &admission.settled,
            Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock))
        );
        if wanted && deferred {
            owner.blocked_rtp.insert(branch);
        }
        let unselected = matches!(&admission.settled, Ok(OwnedRtpAdmission::Unselected));
        for next in std::mem::take(&mut owner.ready_rtp) {
            if !unselected || next != branch {
                self.schedule_rtc_fabric_reader(next, destination);
            }
        }
        if !wanted || deferred {
            return;
        }
        let replaced = match admission.settled {
            Ok(OwnedRtpAdmission::Queued { replaced }) => replaced,
            // No RTC write took place. Keep the exact Fabric head and its DD ancestry;
            // binding activation can schedule the reader if this projection is selected again.
            Ok(OwnedRtpAdmission::Unselected) => return,
            Err(reason) => {
                tracing::debug!(?reason, "Dropping rejected RTC RTP offer");
                if !self.runtime.discard_whole_fabric_rtp(pending.receipt) {
                    self.reset_fabric_output(destination, branch);
                }
                self.schedule_rtc_fabric_reader(branch, destination);
                return;
            }
        };
        // Expiry can remove this head while the resident holds a detached image.
        // An exact receipt must never consume the successor.
        if !self.runtime.accept_fabric_rtp(pending.receipt)
            && self
                .runtime
                .fabric_handoff_owner(branch, destination)
                .is_none()
        {
            return;
        }
        if let Some(previous) = replaced {
            self.retire_bound_fabric_rtp(destination, previous);
        }
        if let Some(capture) = pending.capture {
            ShardCore::record_wan_capture_age(
                self.global_clock.as_ref(),
                capture,
                Instant::now(),
                "handoff",
            );
        }
        self.schedule_rtc_fabric_reader(branch, destination);
        #[cfg(feature = "sim")]
        self.record_registered_rtp_admission(branch, destination, whep);
    }

    #[cfg(feature = "sim")]
    fn record_registered_rtp_admission(
        &self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        whep: bool,
    ) {
        use crate::shard::router::FabricOwner;
        use crate::sim_metrics::record_routing_counter as record;
        record("fabric_rtp_enqueued");
        if whep {
            record("fabric_whep_rtp_enqueued");
            record("rtc_whep_rtp_admitted");
        }
        let source = branch.source();
        let Some(profile) = self.runtime.fabric_emission(source).map(Emission::profile) else {
            return;
        };
        match self.runtime.fabric_handoff_owner(branch, destination) {
            Some(FabricOwner::Shard(_)) => {
                record("fabric_rtp_shard_enqueued");
                match profile {
                    Profile::Opus => record("fabric_rtp_opus_shard_enqueued"),
                    Profile::H264 => record("fabric_rtp_h264_shard_enqueued"),
                    _ => {}
                }
            }
            Some(FabricOwner::Local(_)) => match profile {
                Profile::Opus => record("fabric_rtp_opus_local_enqueued"),
                Profile::H264 => record("fabric_rtp_h264_local_enqueued"),
                _ => {}
            },
            Some(FabricOwner::Network)
                if self.runtime.is_windowed_network_fabric_source(source) =>
            {
                match profile {
                    Profile::Vp9 => record("fabric_rtp_vp9_wan_enqueued"),
                    Profile::Av1 => record("fabric_rtp_av1_wan_enqueued"),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn deliver_fabric_rtp(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
        video_source: Option<(
            crate::keys::TrackHandle,
            Option<crate::route::fabric::RtpSourceEncoding>,
        )>,
    ) -> RtcFabricRtpStep {
        use crate::rtp::fabric_egress::AdmissionError;
        if !self.authorize_fabric_delivery(branch, destination) {
            return RtcFabricRtpStep::Empty;
        }
        let Some(receiver) = self.registry.resolve_mut(destination) else {
            return RtcFabricRtpStep::Empty;
        };
        let Some(((result, header, capture, _sequence), receipt)) =
            self.runtime
                .with_fabric_rtp(branch, destination, now, None, |offer, _authority| {
                    let header = offer.packet.header();
                    let capture = offer.evidence.capture;
                    let sequence = offer.sequence;
                    let result = receiver.accept_fabric_rtp(branch, offer, video_source, now);
                    (result, header, capture, sequence)
                })
        else {
            return RtcFabricRtpStep::Empty;
        };
        let replaced = match result {
            Ok(replaced) => replaced,
            Err(AdmissionError::Rtc(
                pulsebeam_rtc::WriteError::WouldBlock | pulsebeam_rtc::WriteError::InvalidState,
            )) => return RtcFabricRtpStep::Deferred,
            Err(reason) => {
                let discarded = self.runtime.discard_whole_fabric_rtp(receipt);
                if !discarded {
                    self.reset_fabric_output(destination, branch);
                    self.request_fabric_refresh(destination, branch, now);
                }
                return RtcFabricRtpStep::Rejected { reason, discarded };
            }
        };
        let settled = self.runtime.accept_fabric_rtp(receipt);
        debug_assert!(
            settled,
            "inline RTC admission must still own the exact queue position"
        );
        if let Some(capture) = capture {
            ShardCore::record_wan_capture_age(self.global_clock.as_ref(), capture, now, "handoff");
        }
        #[cfg(feature = "sim")]
        if header.profile == pulsebeam_core::fabric::Profile::Vp9 {
            crate::sim_metrics::wan_repair::vp9_rtc_enqueued(_sequence, header.timestamp);
        }
        RtcFabricRtpStep::Accepted(header.profile, replaced)
    }

    #[cfg(test)]
    pub(super) fn write_fabric_rtp(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
        leg: &mut crate::rtp::fabric_egress::SenderLeg<FabricLocalBranch>,
        source: crate::rtp::fabric_egress::SourceMetadata,
    ) -> Result<Option<()>, crate::rtp::fabric_egress::AdmissionError> {
        let admitted =
            self.admit_fabric(branch, destination, now, |receiver, _, packet, evidence| {
                receiver.queue_fabric_rtp(leg, branch, source, (&packet, evidence), now)
            })?;
        if admitted.is_some()
            && let Some(receiver) = self.registry.resolve_mut(destination)
        {
            self.dirty.mark(destination, receiver);
        }
        Ok(admitted)
    }

    #[cfg(test)]
    pub(super) fn attach_fabric_data_egress(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        binding: crate::participant::data_fabric::InstalledBinding,
        clock: Option<pulsebeam_proto::data_record::Clock<'_>>,
    ) -> bool {
        let pulsebeam_proto::data_endpoint::Endpoint::Subscriber(endpoint) = binding.endpoint
        else {
            return false;
        };
        if self.runtime.fabric_incarnation(branch.source()) != Some(endpoint.source)
            || self
                .runtime
                .fabric_handoff_owner(branch, destination)
                .is_none()
        {
            return false;
        }
        let Some(output) =
            crate::participant::data_fabric::Output::from_subscriber(branch, binding, clock)
        else {
            return false;
        };
        self.registry
            .resolve_mut(destination)
            .is_some_and(|owner| owner.attach_fabric_data_output(output))
    }

    fn dispatch_fabric_data_ready(&mut self, source: FabricSourceHandle, now: Instant) {
        #[cfg(feature = "sim")]
        let mut candidates = 0usize;
        while let Some((branch, destination)) = self.runtime.pop_fabric_live_readiness(source) {
            #[cfg(feature = "sim")]
            {
                candidates = candidates.saturating_add(1);
            }
            self.schedule_live_fabric_reader(branch, destination);
        }
        self.drive_rtc_fabric_readers(now);
        #[cfg(feature = "sim")]
        {
            crate::sim_metrics::record_routing_work("fabric_data_drain_candidates", candidates);
            crate::sim_metrics::record_routing_work(
                "fabric_data_drain_candidates_beyond_first",
                candidates.saturating_sub(1),
            );
        }
    }

    fn receive_network_repair(
        &mut self,
        address: crate::route::NodeRouteAddress,
        ingress: pulsebeam_link::FabricIngress,
        now: Instant,
        image: crate::route::fabric::NetworkPacket,
    ) {
        let Some((child, branch, destination)) =
            self.runtime.network_repair_target(address, ingress, now)
        else {
            return;
        };
        let Some(packet) = child.accept_image(image) else {
            return;
        };
        let current = if let Some(route) = self.registry.rtc_data_receiver(destination, branch) {
            self.registry.connection_id(destination) == Some(child.receiver)
                && route.reliable.is_some_and(|lease| {
                    lease.endpoint.source == child.route.source
                        && lease.endpoint.branch == child.route.branch
                })
        } else {
            self.registry
                .resolve_mut(destination)
                .is_some_and(|receiver| receiver.matches_network_repair(branch, child, &packet))
        };
        if current && self.runtime.offer_network_repair(child, now, packet) {
            self.drain_fabric_data_branch(branch, destination, now);
        }
    }

    fn queue_registered_data_offer(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
        origin: crate::shard::router::FabricOwner,
    ) {
        let Some(route) = self.registry.rtc_data_receiver(destination, branch) else {
            return;
        };
        let Some(path) = self.registered_rtc_path.as_mut() else {
            return;
        };
        let Some(owner) = path.live_owner(destination) else {
            return;
        };
        if owner.pending_data.is_some() {
            if !owner.ready_data.contains(&branch) {
                owner.ready_data.push_back(branch);
            }
            return;
        }
        let Some(publisher) = Self::publisher_output_authority(
            &self.runtime,
            &mut self.registry,
            Some(&path.owners),
            destination,
            branch,
        ) else {
            return;
        };
        let Some(owner) = path.owners.get_mut(destination) else {
            return;
        };
        let incarnation = route.reliable.and_then(|lease| {
            (self.runtime.fabric_incarnation(branch.source()) == Some(lease.endpoint.source))
                .then_some(lease.endpoint.branch)
        });
        let queued = self.runtime.with_fabric_data(
            branch,
            destination,
            now,
            incarnation,
            None,
            |offer, authority| {
                let sequence = offer.sequence;
                let repair = offer.repair.is_some();
                #[cfg(feature = "sim")]
                let shard = matches!(origin, crate::shard::router::FabricOwner::Shard(_));
                #[cfg(feature = "sim")]
                let repaired = (repair && shard)
                    .then(|| {
                        pulsebeam_proto::data_record::wire_identity(offer.packet.payload()).ok()
                    })
                    .flatten();
                #[cfg(feature = "sim")]
                let stale = shard
                    && crate::sim_metrics::is_stale_shard_data(
                        offer.packet.payload(),
                        owner.who.connection_id,
                    );
                #[cfg(not(feature = "sim"))]
                let _ = origin;
                let sent = owner
                    .link
                    .send(RtcControl::Data(Box::new(RtcDataControl::Offer(
                        RtcDataOffer {
                            branch,
                            stage: route.stage,
                            sequence,
                            packet: offer.packet.into_owned(),
                            repair: offer.repair,
                            expires: offer.expires,
                            permission: RtpWritePermission {
                                route: authority,
                                publisher,
                            },
                        },
                    ))));
                #[cfg(not(feature = "sim"))]
                let (repaired, stale) = ((), ());
                sent.then_some((sequence, repair, repaired, stale))
            },
        );
        if let Some((Some((sequence, repair, repaired, stale)), receipt)) = queued {
            #[cfg(not(feature = "sim"))]
            let _ = (repaired, stale);
            owner.pending_data = Some(PendingRtcDataAdmission {
                branch,
                sequence,
                route: route.stage,
                receipt,
                repair,
                #[cfg(feature = "sim")]
                repaired,
                #[cfg(feature = "sim")]
                stale,
            });
        }
    }

    fn settle_resident_data(&mut self, destination: ParticipantHandle, result: RtcDataResult) {
        let Some(owner) = self
            .registered_rtc_path
            .as_mut()
            .and_then(|path| path.live_owner(destination))
        else {
            return;
        };
        match result {
            RtcDataResult::Expectation { lease, unit, at } => {
                if self
                    .registry
                    .rtc_data_receiver(destination, lease.branch)
                    .and_then(|route| route.reliable)
                    == Some(lease)
                {
                    self.runtime.record_rtc_expectation_write(
                        destination,
                        lease.branch,
                        unit,
                        lease.endpoint.branch,
                        at,
                    );
                }
            }
            RtcDataResult::Delivery {
                source,
                report,
                written,
            } => {
                if let Some(attempt) = owner
                    .data_delivery
                    .get_mut(&source)
                    .filter(|attempt| attempt.report == report)
                {
                    attempt.written = Some(written);
                }
            }
            RtcDataResult::Install {
                stage,
                branch,
                installed,
                reliable,
            } => {
                if owner.pending_data_receivers.get(&branch) != Some(&stage) {
                    return;
                }
                owner.pending_data_receivers.remove(&branch);
                if !installed
                    || self
                        .runtime
                        .fabric_handoff_owner(branch, destination)
                        .is_none()
                    || !self.registry.install_rtc_data_receiver(
                        destination,
                        branch,
                        RegisteredDataReceiver { stage, reliable },
                    )
                {
                    // A newer accepted preparation can still own this shared branch.
                    if self
                        .registry
                        .rtc_data_receiver(destination, branch)
                        .is_none()
                    {
                        self.runtime.retire_fabric_branch(branch, destination);
                    }
                    return;
                }
                self.announce_shard_data_receiver(destination, branch, stage.work.reference);
                self.schedule_rtc_fabric_reader(branch, destination);
            }
            RtcDataResult::Offer {
                branch,
                sequence,
                accepted_at,
                result,
            } => {
                let Some(pending) = owner.pending_data.take() else {
                    return;
                };
                if (pending.branch, pending.sequence) != (branch, sequence) {
                    owner.link.stop();
                    return;
                }
                for ready in std::mem::take(&mut owner.ready_data) {
                    self.schedule_rtc_fabric_reader(ready, destination);
                }
                let Some(route) = self
                    .registry
                    .rtc_data_receiver(destination, branch)
                    .filter(|route| route.stage == pending.route)
                else {
                    return;
                };
                let Some(handoff) =
                    self.runtime
                        .settle_fabric_data(pending.receipt, accepted_at, result)
                else {
                    return;
                };
                if handoff.written {
                    #[cfg(feature = "sim")]
                    {
                        if pending.stale {
                            crate::sim_metrics::record_stale_shard_data_write();
                        }
                        if let Some(fragment) = pending.repaired {
                            crate::sim_metrics::record_shard_data_repair(fragment);
                        }
                    }
                    if let Some((request, lease)) = handoff.completed.zip(route.reliable) {
                        self.report_fabric_repair(
                            destination,
                            lease,
                            request,
                            pulsebeam_proto::data_control::RepairStatus::HandedOff,
                        );
                    }
                } else {
                    record_routing_drop("packet", "fabric_data", "local");
                }
                if handoff.written || !pending.repair {
                    self.schedule_rtc_fabric_reader(branch, destination);
                }
            }
        }
    }

    fn drain_fabric_data_branch(
        &mut self,
        branch: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
    ) -> bool {
        use crate::shard::router::FabricOwner;
        let Some(owner) = self.runtime.fabric_handoff_owner(branch, destination) else {
            return false;
        };
        if let FabricOwner::Local(publisher) = owner
            && !self.fabric_publisher_authorized(publisher, branch.source())
        {
            return false;
        }
        if self
            .registry
            .schedule_quic_fabric_reader(destination, branch)
        {
            return false;
        }
        if !self.fabric_io_authorized(destination) {
            self.runtime.retire_fabric_participant(destination);
            return false;
        }
        if self.registered_rtc(destination).is_some() {
            self.queue_registered_data_offer(branch, destination, now, owner);
            return false;
        }
        let Some(receiver) = self.registry.resolve_mut(destination) else {
            return false;
        };
        let current_branch = receiver
            .reliable_subscriber_branch(branch)
            .and_then(|lease| {
                (self.runtime.fabric_incarnation(branch.source()) == Some(lease.endpoint.source))
                    .then_some(lease.endpoint.branch)
            });
        let mut repair = false;
        #[cfg(feature = "sim")]
        let mut stale = false;
        #[cfg(feature = "sim")]
        let mut repaired = None;
        let Some(handoff) =
            self.runtime
                .admit_fabric_data(branch, destination, now, current_branch, |offer| {
                    repair = offer.repair.is_some();
                    #[cfg(feature = "sim")]
                    {
                        if repair && matches!(owner, FabricOwner::Shard(_)) {
                            repaired =
                                pulsebeam_proto::data_record::wire_identity(offer.packet.payload())
                                    .ok();
                        }
                        stale = matches!(owner, FabricOwner::Shard(_))
                            && crate::sim_metrics::is_stale_shard_data(
                                offer.packet.payload(),
                                receiver.connection_id,
                            );
                    }
                    receiver.accept_fabric_data(branch, offer)
                })
        else {
            return false;
        };
        #[cfg(feature = "sim")]
        if handoff.written && stale {
            crate::sim_metrics::record_stale_shard_data_write();
        }
        if handoff.written {
            #[cfg(feature = "sim")]
            if let Some(fragment) = repaired {
                crate::sim_metrics::record_shard_data_repair(fragment);
            }
            if let Some(request) = handoff.completed
                && let Some(lease) = receiver.reliable_subscriber_branch(branch)
            {
                receiver.write_fabric_repair_outcome(
                    lease,
                    request,
                    pulsebeam_proto::data_control::RepairStatus::HandedOff,
                );
            }
            self.dirty.mark(destination, receiver);
        } else {
            record_routing_drop("packet", "fabric_data", "local");
        }
        handoff.written || !repair
    }

    fn authorize_fabric_delivery(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
    ) -> bool {
        use crate::shard::router::FabricOwner;
        let Some(owner) = self.runtime.fabric_handoff_owner(handle, destination) else {
            return false;
        };
        if let FabricOwner::Local(publisher) = owner
            && !self.fabric_publisher_authorized(publisher, handle.source())
        {
            return false;
        }
        if !self.fabric_io_authorized(destination) {
            self.runtime.retire_fabric_participant(destination);
            return false;
        }
        true
    }

    #[cfg(test)]
    fn admit_fabric<T, E>(
        &mut self,
        handle: FabricLocalBranch,
        destination: ParticipantHandle,
        now: Instant,
        write: impl FnOnce(
            &mut crate::participant::Connection,
            u64,
            PacketView<'_>,
            crate::route::fabric::local::OutputEvidence,
        ) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        if !self.authorize_fabric_delivery(handle, destination) {
            return Ok(None);
        }
        let Some(receiver) = self.registry.resolve_mut(destination) else {
            return Ok(None);
        };
        let clock = self.global_clock.as_ref();
        self.runtime
            .admit_fabric(handle, destination, now, |sequence, packet, evidence| {
                let capture = evidence.capture;
                let result = write(receiver, sequence, packet, evidence)?;
                if let Some(capture) = capture {
                    ShardCore::record_wan_capture_age(clock, capture, now, "handoff");
                }
                Ok(result)
            })
    }

    fn reset_fabric_output(&mut self, destination: ParticipantHandle, branch: FabricLocalBranch) {
        if !self.runtime.lose_fabric_output_context(branch, destination) {
            return;
        }
        if let Some(owner) = self.registered_rtc(destination) {
            owner.send(RtcControl::DiscardRtp(branch));
            return;
        }
        if let Some(scope) = branch.scope()
            && let Some(receiver) = self.registry.resolve_mut(destination)
            && receiver.discard_pending_fabric_rtp(scope)
        {
            self.dirty.mark(destination, receiver);
        }
    }

    fn request_fabric_refresh(
        &mut self,
        destination: ParticipantHandle,
        branch: FabricLocalBranch,
        now: Instant,
    ) {
        if !self.fabric_refresh_receiver_authorized(destination) {
            return;
        }
        if matches!(
            self.runtime.fabric_handoff_owner(branch, destination),
            Some(crate::shard::router::FabricOwner::Shard(_))
        ) {
            let _ = self.runtime.offer_worker_refresh(branch, destination, now);
            return;
        }
        if self.runtime.can_project_network_vp9(branch.source()) {
            if let Some(interest) = self.runtime.network_media_refresh(branch.source(), now) {
                self.pipeline
                    .push_shard_event(ShardEvent::NetworkMediaRefresh(Box::new(interest)));
            }
            return;
        }
        let unix_now = self.fabric_unix_time();
        let registry = &mut self.registry;
        let dirty = &mut self.dirty;
        let rtc = self.registered_rtc_path.as_deref();
        self.runtime
            .request_fabric_refresh(branch, destination, now, |publisher, ssrc| {
                Self::deliver_fabric_refresh(
                    registry,
                    dirty,
                    rtc,
                    (now, unix_now),
                    branch.source(),
                    publisher,
                    ssrc,
                )
            });
    }

    fn drive_worker_fabric_feedback(&mut self, source: FabricSourceHandle, now: Instant) {
        use pulsebeam_fabric::media::worker::OrderedFeedback;
        if let Some((port, binding, publisher, event)) =
            self.runtime.take_worker_ordered_feedback(source)
        {
            if !self.fabric_publisher_authorized(publisher, source) {
                return;
            }
            match event {
                OrderedFeedback::Receipt { unit, branch } => {
                    let receipt = crate::route::fabric::ShardDataReceipt {
                        binding,
                        unit,
                        branch,
                    };
                    #[cfg(feature = "sim")]
                    if let Some(late) = crate::sim_metrics::expired_shard_data_receipt(receipt, now)
                    {
                        self.on_shard_data_receipt(source, port, late, now);
                    }
                    self.on_shard_data_receipt(source, port, receipt, now);
                }
                OrderedFeedback::Repair { receiver, request } => self.on_shard_data_repair(
                    source,
                    publisher,
                    port,
                    crate::route::fabric::ShardDataRepair {
                        binding,
                        receiver: crate::route::fabric::ShardDataReceiver::from_obligation(
                            receiver,
                        ),
                        request,
                    },
                    now,
                ),
            }
            return;
        }
        let unix_now = self.fabric_unix_time();
        let registry = &mut self.registry;
        let dirty = &mut self.dirty;
        let rtc = self.registered_rtc_path.as_deref();
        let _delivered = self
            .runtime
            .drive_worker_refresh(source, now, |publisher, ssrc| {
                Self::deliver_fabric_refresh(
                    registry,
                    dirty,
                    rtc,
                    (now, unix_now),
                    source,
                    publisher,
                    ssrc,
                )
            });
        #[cfg(feature = "sim")]
        if _delivered {
            crate::sim_metrics::record_routing_counter("fabric_rtp_shard_refresh");
        }
    }

    fn deliver_fabric_refresh(
        registry: &mut ParticipantRegistry,
        dirty: &mut DirtyTracker,
        rtc: Option<&RegisteredRtcPath>,
        (now, unix_now): (Instant, Option<u64>),
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        ssrc: u32,
    ) -> bool {
        if registry.is_quic_owner(publisher) {
            return unix_now
                .is_some_and(|at| registry.current_quic_owner_authorized(publisher, at))
                && registry.enqueue_quic_publisher_refresh(publisher, source, ssrc, now);
        }
        if let Some(owner) = rtc.and_then(|path| path.owners.get(publisher)) {
            // The registered connection checks the exact source and SSRC before requesting RTCP.
            let delivered =
                owner.authorizes_io() && owner.link.send(RtcControl::Refresh { source, ssrc });
            #[cfg(feature = "sim")]
            if delivered {
                crate::sim_metrics::record_routing_counter("rtc_whip_refresh_routed");
            }
            return delivered;
        }
        let Some(owner) = registry.resolve_mut(publisher) else {
            return false;
        };
        if !owner.fabric_source_authorized(source) || !owner.request_fabric_refresh(ssrc) {
            return false;
        }
        dirty.mark(publisher, owner);
        true
    }

    fn fabric_refresh_receiver_authorized(&mut self, participant: ParticipantHandle) -> bool {
        self.fabric_io_authorized(participant)
            || self.fabric_unix_time().is_some_and(|now| {
                self.registry
                    .current_quic_owner_authorized(participant, now)
            })
    }

    fn fabric_io_authorized(&mut self, participant: ParticipantHandle) -> bool {
        Self::rtc_fabric_io_authorized(
            &mut self.registry,
            self.registered_rtc_path.as_deref(),
            participant,
        )
    }

    fn rtc_fabric_io_authorized(
        registry: &mut ParticipantRegistry,
        registered: Option<&RegisteredRtcPath>,
        participant: ParticipantHandle,
    ) -> bool {
        if let Some(owner) = registered.and_then(|path| path.owners.get(participant)) {
            return owner.authorizes_io();
        }
        registry
            .resolve_mut(participant)
            .is_some_and(|p| p.fabric_io_authorized())
    }

    #[cfg(test)]
    fn dispatch_rtc_ingress(&mut self, input: RtcIngress) {
        let during_submission = matches!(&input, RtcIngress::Write(RtcWriteResult::Udp { .. }));
        let destination = input.destination();
        debug_assert_eq!(destination.shard(), self.shard_id);
        let Some(key) = self.registry.resolve_transport(destination) else {
            return;
        };
        let Some(participant) = self.registry.resolve_mut(key) else {
            record_routing_drop("transport", "runtime", "local");
            return;
        };
        if participant.accept_ingress(input) {
            if during_submission {
                // A socket submission can settle in the middle of the dirty phase.
                #[cfg(test)]
                self.timers.wake(key);
            } else {
                self.dirty.mark(key, participant);
            }
        }
    }

    fn dispatch_rtc_control_to_handle(
        &mut self,
        key: ParticipantHandle,
        control: ParticipantInput,
    ) {
        if let Some(owner) = self.registered_rtc(key) {
            owner.send(RtcControl::Input(control));
        } else if let Some(owner) = self.registry.resolve_mut(key) {
            owner.input(control);
            self.dirty.mark(key, owner);
        }
    }

    pub(crate) fn flush_stream_buffers(&mut self, now: Instant, budget: usize) -> usize {
        debug_assert!(budget > 0);
        use crate::shard::events::QueuedPublication;
        let reference = self.global_clock.as_mut().and_then(|clock| clock.now(now));
        let mut processed = 0;
        while processed < budget {
            let Some(queued) = self.pipeline.pop_publication() else {
                break;
            };
            processed = processed.saturating_add(1);
            match queued {
                QueuedPublication::FabricMedia {
                    publisher,
                    source,
                    input,
                } => {
                    if self.fabric_publisher_authorized(publisher, source) {
                        match self.runtime.offer_fabric_media(
                            source,
                            publisher,
                            now,
                            &input,
                            reference.as_ref(),
                        ) {
                            Ok(report) => {
                                use pulsebeam_fabric::media::dependency::DecodeTargetSample;
                                if (report.dd_structure.is_some()
                                    || report.dd_sample != DecodeTargetSample::None)
                                    && let Some((_, encoding)) =
                                        self.runtime.fabric_dd_source(source)
                                {
                                    if let Some(owner) = self.registered_rtc(publisher) {
                                        owner.send(RtcControl::ObserveDd(Box::new(
                                            DdObservation {
                                                source,
                                                encoding,
                                                at: now,
                                                facts: report.dd_structure,
                                                sample: report.dd_sample,
                                            },
                                        )));
                                    } else if let Some(owner) = self.registry.resolve_mut(publisher)
                                    {
                                        owner.measure_fabric_dd(
                                            source,
                                            encoding,
                                            now,
                                            report.dd_structure,
                                            report.dd_sample,
                                        );
                                    }
                                }
                                self.dispatch_fabric_rtp_ready(source, now);
                                self.refresh_after_fabric_offer(source, now, &report);
                            }
                            Err(Rejection::Conflict) => {
                                self.runtime.fence_local_fabric_source(source, publisher);
                                if let Some(owner) = self.registered_rtc(publisher) {
                                    owner.send(RtcControl::Fence(source));
                                } else if let Some(owner) = self.registry.resolve_mut(publisher) {
                                    owner.fence_fabric_media(source);
                                }
                            }
                            Err(_) => (),
                        }
                    }
                    continue;
                }
                QueuedPublication::Publisher {
                    publisher,
                    input,
                    data_time,
                    reference,
                } => {
                    self.process_fabric_publisher_input(
                        publisher, input, data_time, reference, now,
                    );
                    continue;
                }
                #[cfg(test)]
                QueuedPublication::Fabric {
                    publisher,
                    publication,
                } => {
                    if let Some(admission) = publication.reliable
                        && !self.accept_reliable_data_admission(
                            publication.source,
                            publisher,
                            admission,
                            now,
                        )
                    {
                        continue;
                    }
                    let _ = self.offer_fabric_publication(publisher, now, publication);
                    continue;
                }
            }
        }
        processed
    }

    pub(crate) fn flush_participant_events(&mut self, budget: usize) -> usize {
        self.flush_participant_events_with_clock(budget, Instant::now)
    }

    fn flush_participant_events_with_clock(
        &mut self,
        budget: usize,
        now: impl Fn() -> Instant,
    ) -> usize {
        debug_assert!(budget > 0);
        let mut processed = 0;
        while processed < budget {
            let Some(event) = self.pipeline.pop_participant_event() else {
                break;
            };
            processed = processed.saturating_add(1);
            match event {
                ParticipantEvent::Binding(ev) => match ev {
                    ParticipantBindingEvent::Activated {
                        track,
                        subscriber,
                        connection_id,
                    } => self.pipeline.push_shard_event(ShardEvent::TrackSubscribed {
                        subscriber,
                        connection_id,
                        track,
                    }),
                    ParticipantBindingEvent::Deactivated {
                        track,
                        subscriber,
                        connection_id,
                    } => self
                        .pipeline
                        .push_shard_event(ShardEvent::TrackUnsubscribed {
                            subscriber,
                            connection_id,
                            track,
                        }),
                },
                ParticipantEvent::Lifecycle(ParticipantLifecycleEvent::Connected {
                    participant_key,
                    source,
                    destination,
                    source_shard,
                }) => {
                    let Some(target) = self.registry.authenticated_target(participant_key) else {
                        continue;
                    };
                    self.pipeline
                        .push_shard_event(ShardEvent::TransportAuthenticated {
                            source,
                            destination,
                            source_shard,
                            target,
                        });
                }
                ParticipantEvent::Lifecycle(ParticipantLifecycleEvent::Exited {
                    participant_id,
                    connection_id,
                }) => {
                    self.pipeline
                        .push_shard_event(ShardEvent::ParticipantClosed {
                            participant: participant_id,
                            connection_id,
                        });
                }
                ParticipantEvent::Control(ev) => {
                    self.pipeline.push_shard_event(ev);
                }
                ParticipantEvent::Internal(ev) => match ev {
                    crate::shard::events::ShardInternalEvent::FabricSubscriberFeedback {
                        destination,
                        feedback,
                    } => {
                        self.observe_fabric_subscriber(destination, feedback, now(), None);
                    }
                    crate::shard::events::ShardInternalEvent::StageLocalRtpReceiver {
                        receiver,
                        fact,
                    } => {
                        self.stage_local_rtp_receiver(receiver, fact);
                    }
                    crate::shard::events::ShardInternalEvent::StageFabricReceiver {
                        receiver,
                        stage,
                    } => {
                        self.complete_fabric_receiver_stage(receiver, *stage);
                    }
                    crate::shard::events::ShardInternalEvent::StageFabricPublisher {
                        publisher,
                        stage,
                    } => {
                        self.complete_fabric_publisher_stage(publisher, *stage);
                    }
                    crate::shard::events::ShardInternalEvent::SettleFabricPublisher {
                        publisher,
                        settlement,
                    } => {
                        self.settle_registered_data_publisher(publisher, *settlement);
                    }
                    crate::shard::events::ShardInternalEvent::FenceFabricSource {
                        publisher,
                        source,
                    } => {
                        self.runtime.fence_local_fabric_source(source, publisher);
                    }
                    crate::shard::events::ShardInternalEvent::FabricReaderRefresh {
                        destination,
                        branch,
                    } => {
                        if self.fabric_refresh_receiver_authorized(destination) {
                            if !self.registry.is_quic_owner(destination) {
                                self.reset_fabric_output(destination, branch);
                            }
                            match self.runtime.fabric_handoff_owner(branch, destination) {
                                Some(
                                    crate::shard::router::FabricOwner::Shard(_)
                                    | crate::shard::router::FabricOwner::Local(_),
                                ) => {
                                    self.request_fabric_refresh(destination, branch, now());
                                }
                                Some(crate::shard::router::FabricOwner::Network) => {
                                    if let Some(interest) =
                                        self.runtime.network_media_refresh(branch.source(), now())
                                    {
                                        self.pipeline.push_shard_event(
                                            ShardEvent::NetworkMediaRefresh(Box::new(interest)),
                                        );
                                    }
                                }
                                None => {}
                            }
                        }
                    }
                    crate::shard::events::ShardInternalEvent::ReverseRequested {
                        stream,
                        packet,
                    } => {
                        self.runtime.route_reverse(stream, packet, now());
                    }
                },
            }
        }
        processed
    }

    pub(crate) fn has_pending_events(&self) -> bool {
        self.pipeline.has_pending()
    }

    pub(crate) fn pop_shard_event(&mut self) -> Option<ShardEvent> {
        self.pipeline.pop_shard_event()
    }

    fn prepare_rtc(&mut self, offer: rtc_install::Offer) {
        let rtc_install::Offer {
            request:
                rtc_install::Request {
                    transport,
                    ingress,
                    config,
                    ack,
                },
            activation,
            installed,
        } = offer;
        if !self.registry.can_install(config.connection_id, transport)
            || self.prepared_rtc.iter().any(|PreparedRtc { pending, .. }| {
                pending.config.connection_id == config.connection_id
                    || pending.transport.route == transport.route
            })
        {
            let _ = ack.send(false);
            return;
        }
        #[cfg(feature = "sim")]
        if crate::sim_metrics::take_materialization_failure() {
            crate::sim_metrics::record_routing_counter("materialization_failed");
            let _ = ack.send(false);
            return;
        }
        let pending = PendingRtcInstall {
            transport,
            ingress,
            config: *config,
            installed,
        };
        let target_worker = pulsebeam_runtime::rt::current_worker();
        let prepared = if pending
            .config
            .residence
            .as_ref()
            .is_some_and(|reservation| Some(reservation.worker()) != target_worker)
        {
            false
        } else if let Some(release) = activation {
            if self.prepared_rtc.len() >= 256 {
                tracing::warn!("cannot reserve a deferred RTC install");
                false
            } else {
                self.prepared_rtc.push(PreparedRtc { pending, release });
                true
            }
        } else {
            self.install_rtc(pending, false)
        };
        let _ = ack.send(prepared);
    }

    fn activate_released_rtc(&mut self) -> usize {
        let mut activated = 0usize;
        let mut index = 0usize;
        while let Some(prepared) = self.prepared_rtc.get_mut(index) {
            if prepared.release.try_recv().is_ok() {
                let PreparedRtc { pending, .. } = self.prepared_rtc.remove(index);
                self.install_rtc(pending, true);
                activated = activated.saturating_add(1);
            } else {
                // A canceled successor is still withdrawn by its exact cutoff.
                index = index.saturating_add(1);
            }
        }
        activated
    }

    fn on_shard_data_receipt(
        &mut self,
        source: FabricSourceHandle,
        port: pulsebeam_fabric::distribution::ChildPort,
        receipt: crate::route::fabric::ShardDataReceipt,
        now: Instant,
    ) {
        let _accepted = self
            .runtime
            .record_shard_data_receipt(source, port, now, receipt);
        #[cfg(feature = "sim")]
        match _accepted {
            Some(crate::route::fabric::local::ReceiptAcceptance::First) => {
                crate::sim_metrics::record_shard_data_receipt(receipt, now);
            }
            None => crate::sim_metrics::record_rejected_shard_data_receipt(receipt, now),
            _ => {}
        }
    }

    fn on_shard_data_repair(
        &mut self,
        source: FabricSourceHandle,
        publisher: ParticipantHandle,
        child: pulsebeam_fabric::distribution::ChildPort,
        repair: crate::route::fabric::ShardDataRepair,
        now: Instant,
    ) {
        use crate::participant::data_fabric::OriginalResolution;
        let Some((installation, port, count)) = self
            .runtime
            .resolve_shard_data_repair(source, child, now, repair)
        else {
            return;
        };
        let port = port.clone();
        let fragment = repair.request.fragment;
        let resolution = match installation {
            Some(installation) => {
                self.resolve_data_original(publisher, source, installation, fragment, now)
            }
            None => self.resolve_quic_data_original(publisher, source, fragment, now),
        };
        let OriginalResolution::Cached { sequence, expires } = resolution else {
            return;
        };
        let Some((position, packet, deadline)) =
            self.runtime.cached_data_original(source, fragment, now)
        else {
            return;
        };
        if position != sequence
            || now >= expires.min(deadline)
            || !pulsebeam_proto::data_record::wire_identity(packet.payload())
                .is_ok_and(|identity| identity.count == count)
        {
            return;
        }
        let image = pulsebeam_fabric::media::worker::OrderedRepairImage {
            receiver: repair.receiver.obligation(),
            request: repair.request,
            sequence,
            packet,
            expires: expires.min(deadline),
        };
        self.runtime
            .send_worker_ordered_repair(source, &port, repair.binding, now, image);
    }

    fn install_local_feedback(
        &mut self,
        target: super::feedback::FeedbackTarget,
        applied: pulsebeam_runtime::sync::oneshot::Sender<super::feedback::FeedbackSender>,
    ) {
        if applied.is_closed() {
            return;
        }
        let Some((track, handle)) = self.runtime.feedback_origin(&target) else {
            return;
        };
        let Some(owner) = self
            .registered_rtc_path
            .as_ref()
            .and_then(|path| path.owners.get(handle))
            .filter(|owner| {
                let publisher = target.id().source.publisher;
                owner.who.connection_id == publisher
                    && self.registry.resolve_rtc(publisher, owner.address) == Some(handle)
                    && self.registry.resolve_transport(owner.address) == Some(handle)
                    && owner.authorizes_io()
            })
        else {
            return;
        };
        if self.runtime.hold_feedback_origin(track, target.clone()) {
            owner.link.install_feedback(track, target, applied);
        }
    }

    fn install_rtc(&mut self, pending: PendingRtcInstall, deferred: bool) -> bool {
        let candidate = pending.config.connection_id;
        let transport = pending.transport;
        let carrier = match pending.config.profile {
            crate::control::controller::SignalingProtocol::State => "native-rtc",
            _ => "rtc",
        };
        let accepted = self.admit_rtc(pending);
        tracing::trace!(target: crate::log::ADMISSION_REFINEMENT,
            event = "shard_install", %candidate, shard = self.shard_id.index(),
            %transport, carrier, deferred, accepted);
        accepted
    }

    fn admit_rtc(&mut self, pending: PendingRtcInstall) -> bool {
        let PendingRtcInstall {
            transport,
            ingress,
            config,
            installed,
        } = pending;
        #[cfg(test)]
        if self.registered_rtc_path.is_none() {
            let candidate = config.connection_id;
            let accepted =
                self.add_bound_participant(transport, config, ingress.map(|port| port.key()));
            if accepted {
                let _ = installed.send((candidate, transport, None));
            }
            return accepted;
        }
        let (Some(path), Some(port)) = (&mut self.registered_rtc_path, ingress) else {
            return false;
        };
        let Some(who) = self.registry.reserve_rtc(&config, transport) else {
            return false;
        };
        let profile = config.profile;
        let Ok(RtcAdmission {
            link,
            start,
            authority,
            whep,
        }) = RtcLink::register(
            &path.registrar,
            path.worker,
            RtcRegistration {
                who,
                ingress: crate::ice_aliases::Addressed {
                    target: crate::ice_aliases::Target {
                        address: transport,
                        connection: who.connection_id,
                    },
                    port,
                },
                clock: path.clock.clone(),
                output: path.to_shard.clone(),
                udp_port: path.udp_port.clone(),
            },
            config,
        )
        else {
            self.registry.remove(who.connection_id, transport);
            return false;
        };
        self.registry
            .grant_rtc_data_io(who.handle, authority.clone());
        path.owners.insert(
            who.handle,
            RegisteredRtc::new(
                who,
                transport,
                link,
                authority,
                whep.map(|binding| WhepRoute {
                    binding,
                    branch: None,
                }),
            ),
        );
        path.track_start(who, start, profile, installed);
        true
    }

    #[cfg(test)]
    fn add_participant(&mut self, transport: NodeTransportAddress, cfg: ConnectionConfig) -> bool {
        self.add_bound_participant(transport, cfg, None)
    }

    #[cfg(test)]
    fn add_bound_participant(
        &mut self,
        transport: NodeTransportAddress,
        cfg: ConnectionConfig,
        ingress_key: Option<pulsebeam_runtime::rt::Recipient>,
    ) -> bool {
        let Some(key) = self.registry.insert_bound(cfg, transport, ingress_key) else {
            return false;
        };
        if let Some(participant) = self.registry.resolve_mut(key) {
            self.dirty.mark(key, participant);
        }
        true
    }

    pub(crate) fn participant_count(&self) -> usize {
        self.registry.len()
    }

    pub(crate) fn next_timer_deadline(&mut self) -> Option<Instant> {
        #[cfg(test)]
        let fixture_deadline = self.timers.next_deadline();
        #[cfg(not(test))]
        let fixture_deadline = None;
        self.publisher_interests
            .iter()
            .map(|entry| entry.refresh_at.min(entry.lease.expires))
            .chain(fixture_deadline)
            .chain(self.runtime.next_endpoint_deadline())
            .chain(self.wan_vp9_followups.first().map(|&(at, _)| at))
            .chain(
                self.runtime
                    .next_fabric_data_propagation()
                    .map(|(deadline, _, _)| deadline),
            )
            .chain(
                self.runtime
                    .next_shard_data_work()
                    .map(|(deadline, _, _)| deadline),
            )
            .chain(
                self.runtime
                    .next_fabric_delivery_report()
                    .map(|(deadline, _, _)| deadline),
            )
            .chain(
                self.runtime
                    .next_fabric_data_repair()
                    .map(|(_, _, work)| work.due),
            )
            .chain(
                self.runtime
                    .next_network_repair_expiry()
                    .map(|(expires, ..)| expires),
            )
            .chain(
                self.pending_publisher_lookups
                    .iter()
                    .map(|lookup| lookup.due)
                    .min(),
            )
            .chain(
                self.runtime
                    .next_publisher_data_expectation()
                    .map(|(deadline, _)| deadline),
            )
            .min()
    }

    fn expire_network_repairs(&mut self, now: Instant) {
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some((_, source, target, request)) = self
                .runtime
                .next_network_repair_expiry()
                .filter(|(expires, ..)| now >= *expires)
            else {
                break;
            };
            self.runtime
                .cancel_network_repair(source, target, None, request, now);
            let branch = FabricLocalBranch::for_repair(source, target);
            if let Some(destination) = self.runtime.fabric_participant(target.destination)
                && let Some(lease) = self
                    .registry
                    .reliable_receiver(destination, branch, self.fabric_unix_time())
                    .filter(|lease| lease.endpoint.branch == target.incarnation)
            {
                self.report_fabric_repair(
                    destination,
                    lease,
                    request,
                    pulsebeam_proto::data_control::RepairStatus::Expired,
                );
            }
        }
    }

    fn advance_fabric_repairs(&mut self, now: Instant) {
        use crate::{
            participant::data_fabric::OriginalResolution, route::fabric::local::RepairQueue,
        };
        use pulsebeam_proto::data_control::RepairStatus;

        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some((source, owner, work)) = self
                .runtime
                .next_fabric_data_repair()
                .filter(|(_, _, work)| work.due <= now)
            else {
                break;
            };
            let target = work.target;
            let request = work.request;
            let branch = FabricLocalBranch::for_repair(source, target);
            let lease = self
                .runtime
                .fabric_participant(target.destination)
                .and_then(|destination| {
                    self.registry
                        .reliable_receiver(destination, branch, self.fabric_unix_time())
                        .filter(|lease| lease.endpoint.branch == target.incarnation)
                        .and_then(|lease| {
                            Some((
                                destination,
                                self.registry.connection_id(destination)?,
                                lease,
                            ))
                        })
                });
            let Some((destination, connection, lease)) = lease else {
                if let Some(mut fanout) = self.runtime.repair_fanout(source) {
                    fanout.cancel_data_repair(target, request);
                }
                continue;
            };
            let Some(mut fanout) = self.runtime.repair_fanout(source) else {
                break;
            };
            let terminal = if now >= work.expires {
                Some(RepairStatus::Expired)
            } else if fanout.repair_until(now, target, request).is_none() {
                Some(RepairStatus::Revoked)
            } else {
                fanout.defer_data_repair(now, work);
                None
            };
            drop(fanout);
            let status = if terminal.is_some() {
                terminal
            } else {
                if work.queued {
                    self.drain_fabric_data_branch(branch, destination, now);
                    continue;
                }
                let resolution = match owner {
                    crate::shard::router::FabricRepairSource::Publisher(
                        publisher,
                        installation,
                    ) => {
                        if self.fabric_publisher_authorized(publisher, source) {
                            self.resolve_data_original(
                                publisher,
                                source,
                                installation,
                                request.fragment,
                                now,
                            )
                        } else {
                            OriginalResolution::Revoked
                        }
                    }
                    crate::shard::router::FabricRepairSource::QuicPublisher(publisher) => {
                        if self.fabric_publisher_authorized(publisher, source) {
                            self.resolve_quic_data_original(
                                publisher,
                                source,
                                request.fragment,
                                now,
                            )
                        } else {
                            OriginalResolution::Revoked
                        }
                    }
                    crate::shard::router::FabricRepairSource::Shard(binding) => {
                        if self.runtime.shard_fabric_source(binding) == Some(source)
                            && lease.endpoint.source == binding.incarnation
                        {
                            let receiver = crate::route::fabric::ShardDataReceiver {
                                connection,
                                branch: lease.endpoint.branch,
                            };
                            let event = pulsebeam_fabric::media::worker::OrderedFeedback::Repair {
                                receiver: receiver.obligation(),
                                request,
                            };
                            let _ = self.runtime.send_worker_ordered_feedback(source, event);
                        }
                        continue;
                    }
                };
                match resolution {
                    OriginalResolution::Cached { sequence, expires } if now < expires => {
                        let Some(mut fanout) = self.runtime.repair_fanout(source) else {
                            continue;
                        };
                        let queued = fanout.enqueue_data_repair(now, target, request, sequence);
                        drop(fanout);
                        match queued {
                            RepairQueue::Queued | RepairQueue::Backpressured => {
                                self.drain_fabric_data_branch(branch, destination, now);
                                None
                            }
                            RepairQueue::Unavailable => Some(RepairStatus::Unavailable),
                        }
                    }
                    OriginalResolution::Cached { .. } => Some(RepairStatus::Expired),
                    OriginalResolution::Unavailable => Some(RepairStatus::Unavailable),
                    OriginalResolution::Exhausted => Some(RepairStatus::Exhausted),
                    OriginalResolution::Revoked => Some(RepairStatus::Revoked),
                    OriginalResolution::Request(_) | OriginalResolution::Pending => None,
                }
            };
            if let Some(status) = status
                && self
                    .runtime
                    .repair_fanout(source)
                    .is_some_and(|mut fanout| fanout.cancel_data_repair(target, request))
            {
                self.report_fabric_repair(destination, lease, request, status);
            }
        }
    }

    fn advance_publisher_data_expectations(&mut self, now: Instant) {
        use crate::route::fabric::PublisherExpectationStep;
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some((_, source)) = self
                .runtime
                .next_publisher_data_expectation()
                .filter(|(deadline, _)| now >= *deadline)
            else {
                break;
            };
            match self.runtime.tick_publisher_data_expectation(source, now) {
                Some(PublisherExpectationStep::Send(expectation)) => {
                    if let Some((publisher, current)) = expectation
                        .route
                        .publisher
                        .data_publisher()
                        .and_then(|publisher| self.data_publisher_source(publisher))
                        && source == current
                        && self.fabric_publisher_authorized(publisher, current)
                    {
                        self.pipeline.push_publisher_data_expectation(expectation);
                    }
                }
                Some(PublisherExpectationStep::Settled(outcome)) => {
                    self.record_relay_data_outcome(outcome);
                }
                None => break,
            }
        }
    }

    fn advance_fabric_control(&mut self, now: Instant) {
        self.advance_wan_vp9_followups(now);
        self.advance_publisher_data_expectations(now);
        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let Some((deadline, source, publisher)) = self.runtime.next_shard_data_work() else {
                break;
            };
            if now < deadline {
                break;
            }
            if self.fabric_publisher_authorized(publisher, source) {
                self.runtime.tick_shard_data_work(source, now);
            }
        }
        self.retry_publisher_lookups(now);
        self.expire_network_repairs(now);
        self.advance_fabric_repairs(now);
        use crate::{
            route::fabric::local::{ExpectationWrite, PropagationOutcome, PropagationStep},
            shard::router::{FabricDeliveryTarget, FabricOwner},
        };

        for _ in 0..FABRIC_CONTROL_TURN_BUDGET {
            let propagation = self.runtime.next_fabric_data_propagation();
            if let Some((deadline, source, target)) = self.runtime.next_fabric_delivery_report()
                && now >= deadline
                && propagation.is_none_or(|(next, _, _)| deadline <= next)
            {
                match target {
                    FabricDeliveryTarget::ShardShadow(binding) => {
                        let live = self.runtime.shard_fabric_source(binding) == Some(source);
                        self.runtime
                            .tick_fabric_delivery_report(source, now, |report, worker| {
                                if !live
                                    || report.outcome
                                        != crate::route::fabric::local::DeliveryOutcome::Confirmed
                                {
                                    return ExpectationWrite::Revoked;
                                }
                                #[cfg(feature = "sim")]
                                let receipt = crate::route::fabric::ShardDataReceipt {
                                    binding,
                                    unit: report.unit,
                                    branch: report.branch_incarnation,
                                };
                                #[cfg(feature = "sim")]
                                if crate::sim_metrics::drop_shard_data_receipt(receipt, now) {
                                    return ExpectationWrite::Backpressured;
                                }
                                let Some((resident, port)) = worker else {
                                    return ExpectationWrite::Revoked;
                                };
                                let event =
                                    pulsebeam_fabric::media::worker::OrderedFeedback::Receipt {
                                        unit: report.unit,
                                        branch: report.branch_incarnation,
                                    };
                                if resident.send_ordered_feedback(port, event)
                                    == ExpectationWrite::Revoked
                                {
                                    return ExpectationWrite::Revoked;
                                }
                                // Mailbox acceptance does not confirm origin processing.
                                ExpectationWrite::Backpressured
                            });
                    }
                    FabricDeliveryTarget::QuicPublisher(publisher) => {
                        let endpoint = self
                            .runtime
                            .fabric_incarnation(source)
                            .filter(|_| self.fabric_publisher_authorized(publisher, source))
                            .map(|source| pulsebeam_proto::data_control::PublisherBinding {
                                source,
                            });
                        let registry = &mut self.registry;
                        self.runtime
                            .tick_fabric_delivery_report(source, now, |report, _| {
                                let Some(endpoint) = endpoint else {
                                    return ExpectationWrite::Revoked;
                                };
                                let record =
                                    crate::participant::data_fabric::publisher_delivery_record(
                                        endpoint, report,
                                    );
                                if registry
                                    .enqueue_quic_publisher_control(publisher, source, record)
                                {
                                    ExpectationWrite::Queued
                                } else {
                                    ExpectationWrite::Backpressured
                                }
                            });
                    }
                    FabricDeliveryTarget::Publisher(publisher, installation) => {
                        let authorized = self.fabric_publisher_authorized(publisher, source);
                        if let Some(owner) = self
                            .registered_rtc_path
                            .as_mut()
                            .and_then(|path| path.live_owner(publisher))
                        {
                            self.runtime
                                .tick_fabric_delivery_report(source, now, |report, _| {
                                    if !authorized {
                                        return ExpectationWrite::Revoked;
                                    }
                                    owner.data_delivery.retain(|_, attempt| {
                                        now.saturating_duration_since(attempt.at)
                                            <= pulsebeam_fabric::media::reliable::RETRY
                                    });
                                    if let Some(attempt) = owner.data_delivery.get(&source) {
                                        if attempt.report != report || attempt.written.is_none() {
                                            return ExpectationWrite::Backpressured;
                                        }
                                        let written = owner
                                            .data_delivery
                                            .remove(&source)
                                            .and_then(|attempt| attempt.written);
                                        if let Some(
                                            written @ (ExpectationWrite::Queued
                                            | ExpectationWrite::Revoked),
                                        ) = written
                                        {
                                            return written;
                                        }
                                    }
                                    if owner.link.try_data(RtcDataControl::Delivery(
                                        source,
                                        installation,
                                        report,
                                    )) {
                                        owner.data_delivery.insert(
                                            source,
                                            RtcDeliveryAttempt {
                                                report,
                                                at: now,
                                                written: None,
                                            },
                                        );
                                    }
                                    ExpectationWrite::Backpressured
                                });
                            continue;
                        }
                        let (registry, dirty) = (&mut self.registry, &mut self.dirty);
                        self.runtime
                            .tick_fabric_delivery_report(source, now, |report, _| {
                                let Some(owner) =
                                    registry.resolve_mut(publisher).filter(|_| authorized)
                                else {
                                    return ExpectationWrite::Revoked;
                                };
                                let written = owner.write_fabric_delivery_report(
                                    source,
                                    installation,
                                    report,
                                );
                                if written == ExpectationWrite::Queued {
                                    dirty.mark(publisher, owner);
                                }
                                written
                            });
                    }
                }
                continue;
            }
            let Some((deadline, source, owner)) = propagation else {
                break;
            };
            if now < deadline {
                break;
            }
            let authorized = match owner {
                FabricOwner::Local(publisher) => {
                    self.fabric_publisher_authorized(publisher, source)
                }
                FabricOwner::Network => self.runtime.has_live_network_ingress(source),
                FabricOwner::Shard(binding) => {
                    self.runtime.shard_fabric_source(binding) == Some(source)
                }
            };
            let unix_now = self.fabric_unix_time();
            let (registry, dirty) = (&mut self.registry, &mut self.dirty);
            let path = self.registered_rtc_path.as_ref();
            let step = self.runtime.tick_fabric_data_propagation(
                source,
                now,
                |branch, destination, unit, incarnation| {
                    if !authorized {
                        return ExpectationWrite::Revoked;
                    }
                    if registry.is_quic_owner(destination) {
                        let Some(lease) = registry
                            .reliable_receiver(destination, branch, unix_now)
                            .filter(|lease| lease.endpoint.branch == incarnation)
                        else {
                            return ExpectationWrite::Revoked;
                        };
                        use pulsebeam_proto::data_control::subscriber_observation::Record;
                        return if registry.enqueue_quic_subscriber_control(
                            destination,
                            lease,
                            Record::Expectation(lease.expectation(unit)),
                        ) {
                            ExpectationWrite::Queued
                        } else {
                            ExpectationWrite::Backpressured
                        };
                    }
                    if let Some(owner) = path
                        .and_then(|path| path.owners.get(destination))
                        .filter(|owner| owner.authorizes_io())
                    {
                        let Some(lease) = registry
                            .rtc_data_receiver(destination, branch)
                            .and_then(|route| route.reliable)
                            .filter(|lease| lease.endpoint.branch == incarnation)
                        else {
                            return ExpectationWrite::Revoked;
                        };
                        owner
                            .link
                            .try_data(RtcDataControl::Expectation(lease, unit));
                        return ExpectationWrite::Backpressured;
                    }
                    let Some(receiver) = registry.resolve_mut(destination) else {
                        return ExpectationWrite::Revoked;
                    };
                    let written = receiver.write_fabric_expectation(branch, unit, incarnation);
                    if written == ExpectationWrite::Queued {
                        dirty.mark(destination, receiver);
                    }
                    written
                },
            );
            if let Some(PropagationStep::Settled { outcome, .. }) = step {
                let outcome = match outcome {
                    PropagationOutcome::Confirmed => "confirmed",
                    PropagationOutcome::Failed => "failed",
                    PropagationOutcome::Unknown => "unknown",
                };
                metrics::counter!("fabric_data_expectation_outcome", "outcome" => outcome)
                    .increment(1);
            }
        }
    }

    pub(crate) fn fire_timers(&mut self, now: Instant) {
        if !self.publisher_interests.is_empty() {
            self.advance_publisher_interests(now);
        }
        #[cfg(test)]
        {
            let registry = &mut self.registry;
            let dirty = &mut self.dirty;
            self.timers.drain_expired(now, |key| {
                if let Some(participant) = registry.resolve_mut(key) {
                    dirty.mark(key, participant);
                }
            });
        }
        self.runtime.poll_endpoints(now);
        self.advance_fabric_control(now);
    }

    #[cfg(test)]
    fn poll_and_flush_dirty(
        &mut self,
        submit: &mut InlineUdpSubmit<'_>,
        budget: usize,
    ) -> std::io::Result<usize> {
        // Commands and update retirements can create transports after the
        // worker sampled its turn start. Advance the wheel and RTC from one
        // fresh wall-time sample at the poll boundary.
        let now = Instant::now();
        self.fire_timers(now);
        debug_assert!(budget > 0);
        self.drive_rtc_fabric_readers(now);
        if !self.udp_send_batch.is_empty() {
            self.flush_udp(submit, Instant::now())?;
        }
        let mut can_submit = self.udp_send_batch.is_empty();
        self.dirty.begin_phase();
        let data_time = crate::participant::data_fabric::DataTime::from_reference(
            self.global_clock.as_mut().and_then(|clock| clock.now(now)),
        );
        let mut processed = 0;
        let mut deferred = None;
        let mut rtp_retries = Vec::new();
        while processed < budget && !self.udp_send_batch.is_full() {
            let Some(key) = self.dirty.next() else {
                break;
            };
            processed = processed.saturating_add(1);
            let Some(participant) = self.registry.resolve_mut(key) else {
                continue;
            };
            participant.queued_dirty = false;
            let who = crate::shard::events::ParticipantBinding {
                participant_id: participant.participant_id,
                connection_id: participant.connection_id,
                handle: key,
            };
            let mut sink = self.pipeline.participant_sink(who);
            sink.data_time = data_time;
            sink.media_clock = self
                .global_clock
                .as_ref()
                .map(crate::clock::reference::ShardClock::snapshot);
            use crate::participant::ConnectionTurn;
            match participant.poll(now, &mut sink) {
                ConnectionTurn::WakeAt(deadline) => {
                    self.timers.schedule(key, deadline);
                    if !participant.blocked_fabric_rtp.is_empty() {
                        rtp_retries.push(key);
                    }
                }
                ConnectionTurn::ProtectedWrite { ticket, wake_at } => {
                    self.dispatch_protected_write(key, ticket);
                    self.timers.schedule(key, wake_at);
                }
                ConnectionTurn::WaitingForWrite | ConnectionTurn::Exited => {}
            }
            if self.drain_participant_network(key, submit, &mut can_submit)? {
                deferred = Some(key);
                break;
            }
        }
        if !self.dirty.exhausted() {
            self.dirty.finish_partial();
        } else {
            self.dirty.finish_phase();
        }
        if let Some(key) = deferred
            && let Some(participant) = self.registry.resolve_mut(key)
        {
            self.dirty.mark(key, participant);
        }
        if can_submit && !self.udp_send_batch.is_empty() {
            self.flush_udp(submit, Instant::now())?;
        }
        for handle in rtp_retries {
            self.rearm_rtc_fabric_readers(handle);
        }
        Ok(processed)
    }
}

#[cfg(test)]
mod fabric_tests;
#[cfg(test)]
pub(crate) use fabric_tests::FabricRtpFixture;

#[cfg(test)]
mod wrong_owner_tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;
    use crate::id::ShardId;
    use crate::route::TransportRoute;

    #[test]
    fn tcp_write_retirement_requires_the_exact_flow_and_ticket() {
        let shard = ShardId::new(0);
        let (_updates, update_rx) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            update_rx,
        );
        let ingress = NodeTransportAddress::new(TransportRoute::new(shard, 0), 1);
        let local = "127.0.0.1:6000".parse().unwrap();
        let remote = "127.0.0.1:5000".parse().unwrap();
        let (flow, _writer) = crate::ice_tcp::fixture(ingress, local, remote, 1);
        let (previous, _old_writer) = crate::ice_tcp::fixture(ingress, local, remote, 1);
        let scope = pulsebeam_rtc::MediaScope::new(std::num::NonZeroU128::MIN);
        let ticket = Handoff {
            destination: ingress,
            branch: FabricLocalBranch::from_scope(scope).unwrap(),
            ingress: None,
            id: 2,
        };
        let execution = &mut core.execution;
        execution.tcp_writes.insert(
            ingress,
            ActiveTcpWrite {
                route: flow.route,
                ticket,
                retirement: flow.retirement(),
            },
        );
        execution.finish_tcp_write(previous.route, ticket);
        execution.finish_tcp_write(flow.route, Handoff { id: 1, ..ticket });
        assert_eq!(execution.tcp_writes[&ingress].ticket, ticket);
        execution.finish_tcp_write(flow.route, ticket);
        assert!(!execution.tcp_writes.contains_key(&ingress));
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn a_view_delta_is_applied_as_one_consistent_state_transition() {
        let shard = ShardId::new(0);
        let (mut writer, update_rx) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            update_rx,
        );
        let publication_id = crate::entity::ConnectionId::new()
            .fixture_publication(crate::entity::TrackKind::Audio, "consistent");

        core.fixture_remote_residence(publication_id);
        let target = crate::route::LinkRouteSpec {
            attempt: crate::route::LinkRouteAttempt { shard, serial: 1 },
            publication: publication_id,
        };
        let mut installed = writer.stage_link_route_install(1, target);
        let mut wrong_publication = writer.stage_link_route_install(
            1,
            crate::route::LinkRouteSpec {
                publication: crate::entity::ConnectionId::new()
                    .fixture_publication(crate::entity::TrackKind::Audio, "missing"),
                ..target
            },
        );
        let (receiver, handle, _) =
            super::fabric_tests::register_quic_rtp_owner(&mut core.execution, 1);
        let receiver_updates = vec![crate::shard_update::ReceiverUpdate::install(
            core.execution.runtime.fixture_source(publication_id),
            [receiver],
        )];
        writer.stage_receiver_updates(1, receiver_updates);
        assert_eq!(writer.publish(), Some(1));

        assert_eq!(core.apply_updates(1), 1);
        let installed = installed.try_recv().unwrap();
        assert_eq!(installed.target, target);
        let route = installed.address;
        assert_eq!(
            wrong_publication.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
        );
        let track_handle = core.execution.runtime.track_handle(publication_id).unwrap();
        assert_eq!(
            core.execution.runtime.routes.resolve(route),
            Some(track_handle)
        );
        assert_eq!(core.execution.runtime.receivers(track_handle), [handle]);
    }

    #[test]
    fn connected_flow_reports_its_registered_transport_and_owner() {
        use crate::participant::event::ParticipantSink;
        use crate::shard::events::ParticipantBinding;

        let host_ip = pulsebeam_runtime::testing::test_host_ip("192.168.250.13");
        pulsebeam_runtime::testing::run_local(host_ip, async move {
            #[cfg(not(feature = "sim"))]
            pulsebeam_runtime::time::pause();

            let owner = ShardId::new(2);
            let (_writer, update_rx) = crate::shard_update::new_shard_update(owner);
            let mut core = ShardCore::new(
                owner,
                4,
                1,
                WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
                update_rx,
            );
            let participant_id = crate::entity::fixture_participant_id();
            let connection_id = crate::entity::ConnectionId::new();
            let room_id = crate::entity::RoomId::new("connected-flow").unwrap();
            let address = NodeTransportAddress::new(TransportRoute::new(owner, 51), 7);
            let handoffs = std::cell::RefCell::new(Vec::new());
            let (port, mut resident) = crate::shard::fabric_owner::channel();
            let mut materialize = |core: &mut ShardCore| {
                let mut resources = crate::control::NegotiatedResources::empty_for_test();
                handoffs
                    .borrow_mut()
                    .push(crate::control::native::fixture::execution_handoff(
                        &mut resources,
                        connection_id,
                    ));
                let (ack, received) = pulsebeam_runtime::sync::oneshot::channel();
                port.install_rtc(
                    rtc_install::Request {
                        transport: address,
                        ingress: None,
                        config: Box::new(ConnectionConfig {
                            residence: None,
                            scope: crate::entity::ProjectRoomKey::fixture(room_id).into(),
                            participant_id,
                            connection_id,
                            profile: crate::control::controller::SignalingProtocol::State,
                            authorization_expiry: None,
                            rtc: crate::control::application_only_test_connection(),
                            resources,
                        }),
                        ack,
                    },
                    pulsebeam_runtime::sync::oneshot::channel().0,
                    false,
                );
                assert_eq!(resident.drain_rtc(core), 1);
                received
            };
            #[cfg(feature = "sim")]
            {
                crate::sim_metrics::fail_next_materialization();
                assert!(!materialize(&mut core).await.unwrap());
                assert_eq!(core.participant_count(), 0);
                assert!(
                    core.execution
                        .registry
                        .resolve_connection(connection_id)
                        .is_none()
                );
                assert!(core.execution.registry.resolve_transport(address).is_none());
            }
            assert!(materialize(&mut core).await.unwrap());
            let handle = core
                .execution
                .registry
                .resolve_connection(connection_id)
                .unwrap();
            assert_eq!(
                core.execution.registry.resolve_transport(address),
                Some(handle)
            );
            let source = "203.0.113.7:40000".parse().unwrap();
            let destination = "198.51.100.1:3478".parse().unwrap();
            let ingress = ShardId::new(0);
            core.execution
                .pipeline
                .participant_sink(ParticipantBinding {
                    participant_id,
                    connection_id,
                    handle,
                })
                .connected(source, destination, ingress);
            assert_eq!(core.flush_participant_events(1), 1);
            assert!(matches!(
                core.pop_shard_event(),
                Some(ShardEvent::TransportAuthenticated {
                    source: actual_source,
                    destination: actual_destination,
                    source_shard,
                    target,
                }) if actual_source == source && actual_destination == destination
                    && source_shard == ingress && target.address == address && target.connection == connection_id
            ));
            assert!(core.pop_shard_event().is_none());
        });
    }

    #[test]
    fn udp_cutoff_settles_staged_output_without_a_writer() {
        use slotmap::Key;
        use std::num::NonZeroU64;

        let shard = ShardId::new(0);
        let (mut writer, updates) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            updates,
        );
        let mut queue = crate::participant::batcher::OwnedPacketQueue::with_capacity(1);
        let ticket = Handoff {
            destination: NodeTransportAddress::new(TransportRoute::new(shard, 1), 1),
            branch: crate::shard::router::FabricLocalBranch::for_repair(
                FabricSourceHandle::null(),
                crate::route::fabric::local::RepairTarget {
                    branch: Key::null(),
                    destination: pulsebeam_fabric::distribution::Subscriber::allocate(),
                    incarnation: NonZeroU64::MIN,
                },
            ),
            ingress: None,
            id: 1,
        };
        assert!(queue.push_with_handoff(
            "127.0.0.1:5000".parse().unwrap(),
            vec![0; 64],
            Some(ticket)
        ));
        assert!(core.execution.udp_send_batch.append_from(&mut queue));

        let mut cutoff = writer.stage_cutoff(1);
        writer.publish();
        assert_eq!(core.apply_updates(1), 1);
        assert_eq!(cutoff.try_recv(), Ok(()));
        assert!(core.execution.udp_send_batch.is_empty());
    }

    #[test]
    fn registered_rtc_replacement_and_cutoff_wait_for_join_and_udp_drain() {
        let mut sim = turmoil::Builder::new().build();
        sim.client("replacement", async {
            check_registered_rtc_replacement_barriers().await;
            Ok(())
        });
        sim.run().unwrap();
    }

    async fn check_registered_rtc_replacement_barriers() {
        use pulsebeam_runtime::{
            rt::{
                DataExecutor, ExecutionConfig, ManagedService, PreparedUdpWrite, RunnableIo,
                RunnableService, UdpIngress, UdpPump,
            },
            sync::{CancellationToken, oneshot},
        };
        use slotmap::Key;
        use std::task::{Context, Poll};

        struct ProtectedProducer(PreparedUdpWrite<Handoff>);
        impl RunnableService for ProtectedProducer {
            fn poll_runnable(
                &mut self,
                io: &mut RunnableIo,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                assert_eq!(pulsebeam_runtime::rt::current_worker(), Some(1));
                self.0.poll_submit(io, cx)
            }
        }
        use std::num::NonZeroU64;

        struct IgnoreIngress;
        impl UdpIngress for IgnoreIngress {
            fn receive(&mut self, _: net::ListenerReceive<'_>) {}
        }

        let shard = ShardId::new(0);
        let mut executor = DataExecutor::new(
            ExecutionConfig::on_current_runtime(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let (mut writer, updates) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            updates,
        );
        let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
            "127.0.0.1:0".parse().unwrap(),
        ))
        .await
        .unwrap();
        let source = socket.local_addr();
        let (publish_port, port) = oneshot::channel();
        executor
            .spawn_on(0, 0, move |startup| {
                let (pump, _, port, writer) =
                    UdpPump::attach_with_writer(startup, socket.activate()?, IgnoreIngress)?;
                let _ = publish_port.send((port, writer));
                Ok(ManagedService::new(pump))
            })
            .await
            .unwrap();
        let (port, physical_writer) = port.await.unwrap();
        let binding = port.binding();
        let clock = crate::clock::reference::ShardClock::fixture(
            Instant::now(),
            pulsebeam_clock::time::GlobalInstant::from_nanos(1_700_000_000_000_000_000),
        );
        let (_clock_tx, clock_rx) =
            pulsebeam_runtime::sync::watch::channel(clock.snapshot().clone());
        core.enable_registered_rtc(executor.runnable_registrar(), 0, Some(port), clock_rx);
        let participant = crate::entity::fixture_participant_id();
        let scope = crate::entity::ProjectRoomKey::fixture(
            crate::entity::RoomId::new("registered-replace").unwrap(),
        )
        .into();
        let config = |connection_id| ConnectionConfig {
            residence: None,
            participant_id: participant,
            scope,
            connection_id,
            profile: crate::control::controller::SignalingProtocol::Whip,
            authorization_expiry: None,
            rtc: crate::control::application_only_test_connection(),
            resources: crate::control::NegotiatedResources::empty_for_test(),
        };
        let previous = crate::entity::ConnectionId::new();
        let address = NodeTransportAddress::new(TransportRoute::new(shard, 1), 1);
        assert!(core.execution.add_participant(address, config(previous)));
        let registry = &mut core.execution.registry;
        let handle = registry.resolve_connection(previous).unwrap();
        let who = crate::shard::events::ParticipantBinding {
            participant_id: participant,
            connection_id: previous,
            handle,
        };
        let path = core.execution.registered_rtc_path.as_deref_mut().unwrap();
        use crate::socket_ingress::{SocketAddress, SocketInput};
        let ingress = SocketAddress::prepare(NonZeroUsize::MIN).unwrap();
        let (link, start, authority) = RtcLink::register_with(
            &path.registrar,
            path.worker,
            &mut None,
            RtcRegistration {
                who,
                ingress: crate::ice_aliases::Addressed {
                    target: crate::ice_aliases::Target {
                        address,
                        connection: previous,
                    },
                    port: ingress.clone(),
                },
                clock: path.clock.clone(),
                output: path.to_shard.clone(),
                udp_port: path.udp_port.clone(),
            },
            |_| {
                let authority = registry.resolve_mut(handle)?.acquire_rtc_authority()?;
                Some((registry.take_rtc_for_registration(handle)?, authority))
            },
        )
        .unwrap();
        let (join, started) = start.confirm().await;
        started.unwrap();
        path.joins.track(who, join);

        // The RTC service acknowledges adoption directly, while this shard is not polled.
        use crate::ice_tcp::{TcpIngress, TcpPacket, fixture};
        let (mut flow, _outbound) = fixture(address, source, "127.0.0.1:5001".parse().unwrap(), 1);
        let tcp_retired = flow.fixture_retired();
        let tcp_writer = flow.retirement();
        flow.route.connection = Some(previous);
        flow.route.recipient = Some(ingress.key());
        let route = flow.route;
        let (reply, adopted) = oneshot::channel();
        assert!(
            ingress
                .offer(SocketInput::Tcp(TcpIngress::Adopt {
                    flow,
                    first_stun: Box::new(TcpPacket::fixture(route, &[])),
                    reply,
                }))
                .is_ok()
        );
        assert_eq!(
            pulsebeam_runtime::time::timeout(std::time::Duration::from_secs(1), adopted)
                .await
                .unwrap(),
            Ok(true),
        );
        let permit = Handoff {
            destination: address,
            branch: crate::shard::router::FabricLocalBranch::for_repair(
                FabricSourceHandle::null(),
                crate::route::fabric::local::RepairTarget {
                    branch: Key::null(),
                    destination: pulsebeam_fabric::distribution::Subscriber::allocate(),
                    incarnation: NonZeroU64::MIN,
                },
            ),
            ingress: None,
            id: 1,
        };
        let mut queue = crate::participant::batcher::OwnedPacketQueue::with_capacity(1);
        let net::TxOffer::Queued(ticket) = queue.submit_protected(
            net::TxPath::from_tuple(source, "127.0.0.1:5000".parse().unwrap()),
            vec![0; 64],
            permit,
            net::UdpWindow {
                send_at: None,
                deadline: Some(Instant::now() + std::time::Duration::from_secs(3)),
            },
        ) else {
            panic!("fixture ticket was not admitted");
        };
        let handoff = UdpHandoff { permit, ticket };
        let mut batch = Box::new(GsoSendBatch::preallocated());
        assert!(batch.append_from(&mut queue));
        let (turn, receipt) = path
            .udp_port
            .as_ref()
            .unwrap()
            .prepare(batch, move |check| check == permit)
            .ok()
            .unwrap();
        let mut origin = path
            .registrar
            .try_register_on(1, ProtectedProducer(turn))
            .unwrap()
            .into_join();
        pulsebeam_runtime::time::timeout(std::time::Duration::from_secs(1), origin.wait())
            .await
            .unwrap()
            .unwrap();
        let mut receipt = receipt;
        let observer = receipt.observer();
        link.track_udp_fixture(handoff, observer.clone());
        path.owners.insert(
            handle,
            RegisteredRtc::new(who, address, link, authority, None),
        );

        let next = crate::entity::ConnectionId::new();
        let next_address = NodeTransportAddress::new(TransportRoute::new(shard, 2), 1);
        let (ack, mut prepared) = oneshot::channel();
        let (applied, mut installed) = oneshot::channel();
        let (port, mut resident) = crate::shard::fabric_owner::channel();
        let activation = port
            .install_rtc(
                rtc_install::Request {
                    transport: next_address,
                    ingress: Some(
                        crate::socket_ingress::SocketAddress::prepare(NonZeroUsize::MIN).unwrap(),
                    ),
                    config: Box::new(config(next)),
                    ack,
                },
                applied,
                true,
            )
            .unwrap();
        assert!(resident.readable().await);
        assert_eq!(resident.drain_rtc(&mut core), 1);
        assert_eq!(prepared.try_recv(), Ok(true));
        writer.stage_participant_retirement(
            1,
            TransportCutoffTarget {
                connection: previous,
                transport: address,
            },
        );
        let mut cutoff = writer.stage_cutoff(1);
        writer.publish();
        assert_eq!(core.apply_updates(1), 1);
        assert!(ingress.is_retired());
        assert!(matches!(
            ingress.offer(SocketInput::Tcp(TcpIngress::Frame(TcpPacket::fixture(
                route,
                &[]
            ),))),
            Err(pulsebeam_runtime::rt::OfferError::Closed(_))
        ));
        use oneshot::error::TryRecvError;
        assert!(matches!(cutoff.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            core.execution.registry.resolve_connection(previous),
            Some(handle)
        );

        pulsebeam_runtime::time::timeout(std::time::Duration::from_secs(5), async {
            let path = core.execution.registered_rtc_path.as_deref_mut().unwrap();
            while !path.owners.get(handle).unwrap().joined {
                assert!(path.readable().await);
                path.collect_retirements();
                path.absorb_output(&mut core.execution.pipeline);
            }
        })
        .await
        .unwrap();
        assert_eq!(core.apply_updates(1), 0);
        assert!(matches!(cutoff.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            core.execution.registry.resolve_connection(previous),
            Some(handle)
        );

        executor
            .spawn_on(1, 0, move |_| Ok(ManagedService::new(physical_writer)))
            .await
            .unwrap();
        assert!(
            pulsebeam_runtime::time::timeout(
                std::time::Duration::from_secs(5),
                core.update_readable()
            )
            .await
            .unwrap()
        );
        assert!(observer.cutoff_requested());
        assert!(observer.is_settled());
        let drain = receipt.try_receive().unwrap();
        assert_eq!(drain.binding, binding);
        assert_eq!(drain.submission.accepted, 0);
        assert!(matches!(drain.submission.completions.as_slice(), [done]
            if done.ticket == Some(ticket) && done.outcome == net::UdpOutcome::Cutoff));
        assert_eq!(core.apply_updates(1), 0);
        assert!(matches!(cutoff.try_recv(), Err(TryRecvError::Empty)));
        tcp_retired.cancel();
        assert!(tcp_writer.is_retired());
        assert!(
            pulsebeam_runtime::time::timeout(
                std::time::Duration::from_secs(5),
                core.update_readable(),
            )
            .await
            .unwrap()
        );
        assert_eq!(core.apply_updates(1), 0);
        assert_eq!(cutoff.try_recv(), Ok(()));
        assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
        use std::{
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            task::{Wake, Waker},
        };
        #[derive(Default)]
        struct WakeFlag(AtomicBool);
        impl Wake for WakeFlag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let parked = Arc::new(WakeFlag::default());
        let waker = Waker::from(parked.clone());
        assert!(
            std::pin::pin!(resident.readable())
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        activation.release();
        assert!(
            parked.0.load(Ordering::Relaxed),
            "release must wake a parked shard turn"
        );
        assert!(resident.readable().await);
        assert_eq!(resident.drain_rtc(&mut core), 1);
        let path = core.execution.registered_rtc_path.as_deref_mut().unwrap();
        path.started = path.starts.join_next().await;
        path.collect_starts();
        assert!(
            matches!(installed.try_recv(), Ok((id, address, Some(_))) if (id, address) == (next, next_address))
        );
        assert!(
            core.execution
                .registry
                .resolve_connection(previous)
                .is_none()
        );
        assert_eq!(core.participant_count(), 1);
        executor.finish().await.unwrap();
    }

    #[test]
    fn replacement_waits_for_exact_receiver_withdrawal() {
        use crate::route::NodeTransportAddress;
        use crate::shard_update::ReceiverUpdate;
        use std::io::{Read, Seek};
        use std::time::Duration;
        use tracing_subscriber::fmt::format::FmtSpan;

        const ROOM: &str = "RoomTraceSentinel";
        const PARTICIPANT: &str = "ParticipantTraceSentinel";

        let host_ip = pulsebeam_runtime::testing::test_host_ip("192.168.250.12");
        pulsebeam_runtime::testing::run_local(host_ip, async move {
            #[cfg(not(feature = "sim"))]
            pulsebeam_runtime::time::pause();

            let shard = ShardId::new(0);
            let (mut writer, update_rx) = crate::shard_update::new_shard_update(shard);
            let mut core = ShardCore::new(
                shard,
                4,
                1,
                WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
                update_rx,
            );
            let participant = crate::entity::ParticipantId::new(PARTICIPANT).unwrap();
            let old_address = NodeTransportAddress::new(TransportRoute::new(shard, 51), 1);
            let new_address = NodeTransportAddress::new(TransportRoute::new(shard, 52), 1);
            let handoffs = std::cell::RefCell::new(Vec::new());
            let config = || {
                let connection_id = crate::entity::ConnectionId::new();
                let mut resources = crate::control::NegotiatedResources::empty_for_test();
                handoffs
                    .borrow_mut()
                    .push(crate::control::native::fixture::execution_handoff(
                        &mut resources,
                        connection_id,
                    ));
                ConnectionConfig {
                    residence: None,
                    scope: crate::entity::ProjectRoomKey::fixture(
                        crate::entity::RoomId::new(ROOM).unwrap(),
                    )
                    .into(),
                    participant_id: participant,
                    connection_id,
                    profile: crate::control::controller::SignalingProtocol::State,
                    authorization_expiry: None,
                    rtc: crate::control::application_only_test_connection(),
                    resources,
                }
            };
            let (port, mut resident) = crate::shard::fabric_owner::channel();
            let materialize = |resident: &mut crate::shard::fabric_owner::FabricOwnerReceiver,
                               core: &mut ShardCore,
                               address,
                               config,
                               defer_install| {
                let (ack, received) = pulsebeam_runtime::sync::oneshot::channel();
                let (applied, installed) = pulsebeam_runtime::sync::oneshot::channel();
                let activation = port.install_rtc(
                    rtc_install::Request {
                        transport: address,
                        ingress: None,
                        config: Box::new(config),
                        ack,
                    },
                    applied,
                    defer_install,
                );
                assert_eq!(resident.drain_rtc(core), 1);
                (received, installed, activation)
            };
            let old = config();
            let old_id = old.connection_id;
            let mut trace = tempfile::tempfile().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_span_events(FmtSpan::NEW)
                .with_writer(trace.try_clone().unwrap())
                .finish();
            let (prepared, installed, _) = tracing::subscriber::with_default(subscriber, || {
                materialize(&mut resident, &mut core, old_address, old, false)
            });
            assert!(prepared.await.unwrap());
            installed.await.unwrap();
            trace.rewind().unwrap();
            let mut output = String::new();
            trace.read_to_string(&mut output).unwrap();
            assert!(output.contains("participant added to shard"));
            assert!(output.contains(&format!("connection_id={old_id}")));
            assert!(!output.contains(ROOM));
            assert!(!output.contains(PARTICIPANT));
            let old_handle = core.execution.registry.resolve_connection(old_id).unwrap();
            assert_eq!(
                core.execution.registry.resolve_transport(old_address),
                Some(old_handle)
            );
            let publication_id = crate::entity::ConnectionId::new()
                .fixture_publication(crate::entity::TrackKind::Audio, "mic");
            core.fixture_remote_residence(publication_id);
            let source = core.execution.runtime.fixture_source(publication_id);
            writer.stage_receiver_updates(1, vec![ReceiverUpdate::install(source, [old_id])]);
            writer.publish();
            assert_eq!(core.apply_updates(1), 1);
            let track_handle = core.execution.runtime.track_handle(publication_id).unwrap();
            assert_eq!(core.execution.runtime.receivers(track_handle), [old_handle]);

            // A rejected candidate and its successor arrive before receiver withdrawal.
            let rejected_address = NodeTransportAddress::new(TransportRoute::new(shard, 53), 1);
            let rejected = config();
            let rejected_id = rejected.connection_id;
            let (prepared, mut rejected_install, rejected_activation) =
                materialize(&mut resident, &mut core, rejected_address, rejected, true);
            assert!(prepared.await.unwrap());
            let replacement = config();
            let replacement_id = replacement.connection_id;
            let (prepared, mut installed, activation) =
                materialize(&mut resident, &mut core, new_address, replacement, true);
            assert!(prepared.await.unwrap());
            use pulsebeam_runtime::sync::oneshot::error::TryRecvError;
            assert!(matches!(
                rejected_install.try_recv(),
                Err(TryRecvError::Empty)
            ));
            assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
            assert_eq!(
                core.execution.registry.resolve_connection(replacement_id),
                None
            );
            assert_eq!(
                core.execution.registry.resolve_connection(old_id),
                Some(old_handle)
            );
            assert_eq!(core.execution.registry.resolve_transport(new_address), None);
            assert_eq!(core.execution.runtime.receivers(track_handle), [old_handle]);

            writer.stage_participant_retirement(
                2,
                TransportCutoffTarget {
                    connection: old_id,
                    transport: NodeTransportAddress::new(old_address.route, 2),
                },
            );
            writer.publish();
            assert_eq!(core.apply_updates(1), 1);
            assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
            assert_eq!(
                core.execution.registry.resolve_connection(old_id),
                Some(old_handle)
            );

            writer.stage_receiver_updates(3, vec![ReceiverUpdate::withdraw(source, [old_id])]);
            writer.stage_participant_retirement(
                3,
                TransportCutoffTarget {
                    connection: rejected_id,
                    transport: rejected_address,
                },
            );
            writer.stage_participant_retirement(
                3,
                TransportCutoffTarget {
                    connection: old_id,
                    transport: old_address,
                },
            );
            writer.publish();
            let turn_started = Instant::now();
            pulsebeam_runtime::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(core.apply_updates(1), 1);
            assert!(matches!(
                rejected_install.try_recv(),
                Err(TryRecvError::Closed)
            ));
            assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
            rejected_activation.unwrap().release();
            assert_eq!(
                resident.drain_rtc(&mut core),
                0,
                "a retired offer cannot release another successor"
            );
            assert!(matches!(installed.try_recv(), Err(TryRecvError::Empty)));
            activation.unwrap().release();
            assert_eq!(resident.drain_rtc(&mut core), 1);
            assert_eq!(
                installed.try_recv().unwrap(),
                (replacement_id, new_address, None)
            );
            let new_handle = core
                .execution
                .registry
                .resolve_connection(replacement_id)
                .unwrap();
            assert_ne!(new_handle, old_handle);
            assert_eq!(core.execution.registry.resolve_connection(old_id), None);
            assert_eq!(
                core.execution.registry.resolve_connection(replacement_id),
                Some(new_handle)
            );
            assert_eq!(
                core.execution.registry.resolve_transport(rejected_address),
                None
            );
            assert_eq!(
                core.execution.registry.resolve_transport(new_address),
                Some(new_handle)
            );
            assert!(core.execution.registry.resolve_mut(old_handle).is_none());
            assert!(core.execution.runtime.receivers(track_handle).is_empty());

            let udp = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
                "127.0.0.1:0".parse().unwrap(),
            ))
            .await
            .unwrap()
            .activate()
            .unwrap();
            let mut udp = net::UdpListener::new(udp);
            let wall_now = Instant::now();
            assert!(wall_now > turn_started + pulsebeam_runtime::SHARD_TIMER_QUANTUM);
            let processed = core
                .execution
                .poll_and_flush_dirty(
                    &mut |batch, now, authorize| {
                        Ok(batch.flush_checked(&mut udp.writer(), now, authorize))
                    },
                    256,
                )
                .unwrap();
            assert_eq!(processed, 2);
            let deadline = core.next_timer_deadline().unwrap();
            assert!(deadline >= wall_now);
            assert!(deadline <= wall_now + Duration::from_millis(101));

            writer.stage_participant_retirement(
                4,
                TransportCutoffTarget {
                    connection: old_id,
                    transport: old_address,
                },
            );
            writer.publish();
            assert_eq!(core.apply_updates(1), 1);
            assert_eq!(
                core.execution.registry.resolve_transport(new_address),
                Some(new_handle)
            );
            assert!(core.next_timer_deadline().is_some());

            // A new install never rematches the still-live peer by logical endpoint.
            let other = config();
            let other_connection = other.connection_id;
            let other_address = NodeTransportAddress::new(TransportRoute::new(shard, 54), 1);
            let (prepared, installed, _) =
                materialize(&mut resident, &mut core, other_address, other, false);
            assert!(prepared.await.unwrap());
            assert_eq!(
                installed.await.unwrap(),
                (other_connection, other_address, None)
            );
            let other_handle = core
                .execution
                .registry
                .resolve_connection(other_connection)
                .unwrap();
            assert_ne!(other_handle, new_handle);
            assert_eq!(
                core.execution.registry.resolve_transport(other_address),
                Some(other_handle)
            );
            assert_eq!(
                core.execution.registry.resolve_transport(new_address),
                Some(new_handle)
            );

            writer
                .stage_receiver_updates(5, vec![ReceiverUpdate::install(source, [replacement_id])]);
            writer.publish();
            assert_eq!(core.apply_updates(1), 1);
            assert_eq!(core.execution.runtime.receivers(track_handle), [new_handle]);
        });
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn stale_feedback_cannot_poison_the_replacement_origin() {
        use crate::participant::reverse::ReversePacket;
        use crate::shard::feedback::{FeedbackOriginId, FeedbackTarget, channel};

        let shard = ShardId::new(0);
        let now = Instant::now();
        let (_, update_rx) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
            update_rx,
        );
        let publication = crate::entity::ConnectionId::from_bytes([6; 16])
            .fixture_publication(crate::entity::TrackKind::Video, "feedback");
        let (port, mut inbox) = channel();
        let mut owners = slotmap::SlotMap::<ParticipantHandle, ()>::with_key();
        let first = owners.insert(());
        let replacement = owners.insert(());
        let packet = ReversePacket::keyframe(None, crate::media::KeyframeRequestKind::Pli);
        let runtime = &mut core.execution.runtime;
        let install = |runtime: &mut ShardRuntime, owner, serial| {
            let track = runtime.install_track(publication, Some(owner));
            let source = runtime.fixture_source(publication);
            let target = FeedbackTarget::new(FeedbackOriginId {
                source,
                shard,
                serial,
            });
            assert_eq!(runtime.feedback_origin(&target), Some((track, owner)));
            assert!(runtime.hold_feedback_origin(track, target.clone()));
            (track, port.bind(track, target))
        };
        let (old_track, old) = install(runtime, first, 1);
        assert!(inbox.install(&old));
        assert!(old.try_send(packet));
        assert!(old.try_send(packet));
        let mut in_flight = None;
        inbox.drain(1, now, |stream, target, received| {
            assert_eq!((stream, received), (old_track, packet));
            in_flight = Some(target.clone());
        });
        let in_flight = in_flight.unwrap();

        // Same publication and publisher, but a different origin attempt.
        runtime.retire_track(publication);
        assert!(!old.try_send(packet));
        assert!(
            !in_flight.is_live(),
            "the RTC handoff must see the same cutoff"
        );
        let (track, new) = install(runtime, replacement, 2);
        assert_ne!(track, old_track);
        assert!(inbox.install(&new));
        assert!(!inbox.install(&old));
        assert!(new.try_send(packet));
        assert!(new.try_send(packet));
        let mut received = Vec::new();
        inbox.drain(3, now, |stream, target, packet| {
            received.push((stream, target.id(), packet));
        });
        assert_eq!(received, [(track, new.target().id(), packet)]);
        pulsebeam_runtime::time::advance(crate::track::KEYFRAME_DEBOUNCE).await;
        assert!(new.try_send(packet));
        for distinct in [
            ReversePacket::keyframe(None, crate::media::KeyframeRequestKind::Fir),
            ReversePacket::keyframe(
                crate::track::SourceEncoding::Ssrc(u32::MAX.into()),
                packet.kind,
            ),
        ] {
            assert!(new.try_send(distinct));
        }
        let mut received = Vec::new();
        inbox.drain(3, Instant::now(), |stream, target, request| {
            assert_eq!((stream, target.id()), (track, new.target().id()));
            received.push(request);
        });
        assert_eq!(
            received,
            [
                packet,
                ReversePacket::keyframe(None, crate::media::KeyframeRequestKind::Fir),
                ReversePacket::keyframe(
                    crate::track::SourceEncoding::Ssrc(u32::MAX.into()),
                    packet.kind,
                ),
            ]
        );
        pulsebeam_runtime::time::advance(crate::track::KEYFRAME_DEBOUNCE).await;
        assert!(new.try_send(packet));
        new.target().revoke();
        inbox.drain(1, Instant::now(), |_, _, _| {
            panic!("revoked queued feedback")
        });
    }

    #[cfg(debug_assertions)]
    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    #[should_panic(expected = "receiver withdrawal must precede publication retirement")]
    async fn runtime_retirement_rejects_a_live_receiver() {
        let shard = ShardId::new(0);
        let (_, update_rx) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            update_rx,
        );
        let publication_id = crate::entity::ConnectionId::new()
            .fixture_publication(crate::entity::TrackKind::Audio, "audio");
        core.execution.runtime.install_track(publication_id, None);
        let (receiver, _, _) = super::fabric_tests::register_quic_rtp_owner(&mut core.execution, 1);
        core.execution
            .apply_receiver_update(&crate::shard_update::ReceiverUpdate::install(
                core.execution.runtime.fixture_source(publication_id),
                [receiver],
            ));
        core.execution.retire_publication(publication_id);
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn local_transport_receipt_requires_retiring_the_owner_not_just_its_alias() {
        let shard = ShardId::new(0);
        let (mut writer, update_rx) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            update_rx,
        );
        let (connection, handle, _) =
            super::fabric_tests::register_quic_rtp_owner(&mut core.execution, 1);
        let transport = NodeTransportAddress::new(TransportRoute::new(shard, 1), 1);
        let target = TransportCutoffTarget {
            connection,
            transport,
        };
        let wrong_owner = TransportCutoffTarget {
            connection: crate::entity::ConnectionId::new(),
            transport,
        };
        writer.stage_participant_retirement(1, wrong_owner);
        let mut wrong_cutoff = writer.stage_transport_cutoff(1, wrong_owner);
        assert_eq!(writer.publish(), Some(1));
        assert_eq!(core.apply_updates(1), 1);
        assert_eq!(
            core.execution.registry.resolve_transport(transport),
            Some(handle)
        );
        assert_eq!(
            wrong_cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
        );

        core.execution.registry.retire_transport(transport);
        let mut alias_removed = writer.stage_transport_cutoff(2, target);
        assert_eq!(writer.publish(), Some(2));
        assert_eq!(core.apply_updates(1), 1);
        assert_eq!(core.execution.registry.resolve_transport(transport), None);
        assert_eq!(
            core.execution.registry.resolve_connection(connection),
            Some(handle)
        );
        assert_eq!(
            alias_removed.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
        );

        writer.stage_participant_retirement(3, target);
        let mut retired = writer.stage_transport_cutoff(3, target);
        assert_eq!(writer.publish(), Some(3));
        assert_eq!(core.apply_updates(1), 1);
        assert_eq!(core.execution.registry.resolve_connection(connection), None);
        assert_eq!(retired.try_recv(), Ok(target));
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn worker_media_withdrawal_confirms_only_its_side_after_output_drains() {
        check_worker_media_drain(true).await;
        check_worker_media_drain(false).await;
    }

    async fn check_worker_media_drain(settled: bool) {
        use crate::route::fabric::{
            ShardDataReady, ShardDataReceiver, WorkerMediaControl, WorkerMediaCutoff,
            WorkerMediaInstall, WorkerMediaOwner, WorkerMediaRelation, WorkerMediaRetirement,
            WorkerMediaWithdrawal, local::Emission,
        };
        use crate::shard::fabric_owner::{self, WithdrawalBatch};
        use crate::shard::updates::QuicUpdate;
        use pulsebeam_fabric::media::worker::PreparedMediaControl;

        let origin = ShardId::new(0);
        let destination = ShardId::new(1);
        let (mut writer, update_rx) = crate::shard_update::new_shard_update(destination);
        let mut core = ShardCore::new(
            destination,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            update_rx,
        );
        let publication = crate::entity::ConnectionId::new()
            .fixture_publication(crate::entity::TrackKind::Audio, "retired");
        let cutoff = WorkerMediaCutoff::default();
        let replacement = WorkerMediaCutoff::default();
        let binding = WorkerMediaRelation {
            destination,
            publication,
            origin,
            incarnation: std::num::NonZeroU64::MIN,
        };
        cutoff.fence();
        let (port, mut resident) = fabric_owner::channel();
        assert!(
            port.try_withdraw_worker_media(WithdrawalBatch {
                after: 1,
                requests: vec![WorkerMediaWithdrawal {
                    owner: WorkerMediaOwner::Receiver,
                    retirement: WorkerMediaRetirement {
                        publisher: crate::entity::ConnectionId::new(),
                        binding,
                        replica: None,
                        cutoff: cutoff.clone(),
                    },
                }],
            })
            .is_ok()
        );
        assert!(
            port.try_install_worker_media(
                1,
                &WorkerMediaInstall::Receiver {
                    binding,
                    encoding: None,
                    emission: Emission::data(false),
                    replica: None,
                    control: WorkerMediaControl {
                        cutoff: replacement.clone(),
                        prepared: PreparedMediaControl::Unsequenced,
                    },
                }
            )
            .is_ok()
        );
        resident.drain(&mut core);
        assert!(core.pop_shard_event().is_none());
        use futures_lite::future::poll_once;
        assert_eq!(poll_once(resident.readable()).await, Some(true));
        assert_eq!(poll_once(resident.readable()).await, None);
        let receiver = crate::entity::ConnectionId::new();
        let ready = ShardDataReady {
            binding: WorkerMediaRelation {
                destination: origin,
                origin: destination,
                publication: receiver.fixture_publication(crate::entity::TrackKind::Data, "drain"),
                incarnation: std::num::NonZeroU64::MIN,
            },
            port: pulsebeam_fabric::distribution::ChildPort::allocate(),
            receiver: ShardDataReceiver {
                connection: receiver,
                branch: std::num::NonZeroU64::MIN,
            },
            reference: 1,
        };
        let permit = crate::route::fabric::OrderedReceiverPermit::new(ready, 1);
        permit.fence();
        let mut ordered = writer
            .stage_ordered_receiver_cutoff(1, ready, Some(permit.clone()), true)
            .unwrap();
        assert_eq!(writer.publish(), Some(1));
        let (drained, receipt) = pulsebeam_runtime::sync::oneshot::channel();
        let mut receipt = Some(receipt);
        assert_eq!(
            core.apply_updates_with_retirement(1, Some(&mut resident), |event| {
                assert!(matches!(event, QuicUpdate::FenceOutput));
                Some(receipt.take().unwrap())
            }),
            1
        );
        assert!(!cutoff.owner_drained(WorkerMediaOwner::Receiver));
        assert!(!permit.is_drained());
        assert_eq!(
            ordered.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        );
        assert!(
            futures_lite::future::poll_once(core.update_readable())
                .await
                .is_none()
        );
        resident.drain(&mut core);
        assert!(core.pop_shard_event().is_none());
        if settled {
            drained.send(()).unwrap();
        } else {
            drop(drained);
        }
        assert_eq!(
            core.apply_updates_with_retirement(1, Some(&mut resident), |_| {
                panic!("same-generation owner work and ordered receiver share one fence")
            }),
            0
        );
        resident.drain(&mut core);
        assert_eq!(permit.is_drained(), settled);
        assert_eq!(cutoff.owner_drained(WorkerMediaOwner::Receiver), settled);
        assert!(!cutoff.owner_drained(WorkerMediaOwner::Sender));
        assert!(!replacement.owner_drained(WorkerMediaOwner::Receiver));
        if settled {
            assert_eq!(ordered.try_recv(), Ok(ready));
            // The side is settled, but the aggregate event requires both sides.
            assert!(matches!(
                core.pop_shard_event(),
                Some(ShardEvent::OrderedReceiverDrained(_))
            ));
            assert!(
                matches!(core.pop_shard_event(), Some(ShardEvent::WorkerMediaInstalled(receipt))
                if receipt.cutoff.same_lifetime(&replacement))
            );
        } else {
            assert_eq!(
                ordered.try_recv(),
                Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
            );
            assert!(core.pop_shard_event().is_none());
        }
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn route_retirement_waits_for_all_receiver_withdrawals() {
        let shard = ShardId::new(0);
        let (mut writer, update_rx) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now()),
            update_rx,
        );
        let connection = crate::entity::ConnectionId::new();
        let (receiver, _, _) = super::fabric_tests::register_quic_rtp_owner(&mut core.execution, 1);
        let track_ids = (0..=crate::shard::worker::SHARD_RECEIVER_UPDATE_BUDGET)
            .map(|index| {
                connection.fixture_publication(crate::entity::TrackKind::Audio, &index.to_string())
            })
            .collect::<Vec<_>>();
        for publication_id in &track_ids {
            core.fixture_mirror(crate::route::fabric::PublicationSource {
                publication: *publication_id,
                publisher: connection,
            });
        }
        let receiver_updates = track_ids
            .iter()
            .map(|publication_id| {
                crate::shard_update::ReceiverUpdate::install(
                    core.execution.runtime.fixture_source(*publication_id),
                    [receiver],
                )
            })
            .collect();

        let target = crate::route::LinkRouteSpec {
            attempt: crate::route::LinkRouteAttempt { shard, serial: 1 },
            publication: track_ids[0],
        };
        let mut install = writer.stage_link_route_install(1, target);
        writer.stage_receiver_updates(1, receiver_updates);
        let mut retirement = writer.stage_link_route_cutoff(1, target.attempt);
        assert_eq!(writer.publish(), Some(1));

        assert_eq!(core.apply_updates(1), 0);
        let route = core
            .execution
            .runtime
            .routes
            .address(target.attempt)
            .unwrap();
        assert!(core.execution.runtime.routes.resolve(route).is_some());
        assert!(matches!(
            retirement.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        // No later generation or packet is needed to drive the next slice.
        assert_eq!(
            futures_lite::future::poll_once(core.update_readable()).await,
            Some(true)
        );

        let mut cutoff = writer.stage_cutoff(2);
        assert_eq!(writer.publish(), Some(2));
        assert!(matches!(
            cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));

        assert_eq!(core.apply_updates(1), 1);
        assert!(core.execution.runtime.routes.resolve(route).is_none());
        assert_eq!(retirement.try_recv(), Ok(target.attempt));
        assert_eq!(
            install.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
        );
        assert!(matches!(
            cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(core.apply_updates(1), 1);
        assert_eq!(cutoff.await, Ok(()));

        let mut obsolete = writer.stage_link_route_install(3, target);
        let next = crate::route::LinkRouteSpec {
            attempt: crate::route::LinkRouteAttempt { shard, serial: 2 },
            publication: track_ids[1],
        };
        let mut next_install = writer.stage_link_route_install(3, next);
        writer.stage_receiver_updates(
            3,
            track_ids
                .iter()
                .map(|publication_id| {
                    crate::shard_update::ReceiverUpdate::withdraw(
                        core.execution.runtime.fixture_source(*publication_id),
                        [receiver],
                    )
                })
                .collect(),
        );
        let mut next_cutoff = writer.stage_link_route_cutoff(3, next.attempt);
        let residence = crate::route::fabric::PublicationResidence::new(
            crate::route::fabric::PublicationHolder {
                shard,
                publication: track_ids[0],
                publisher: connection,
            },
            1,
        );
        writer.stage_publication_cutoff(3, residence.clone());
        for publication_id in track_ids.iter().skip(1) {
            writer.stage_publication_cutoff(
                3,
                crate::route::fabric::PublicationResidence::new(
                    crate::route::fabric::PublicationHolder {
                        shard,
                        publication: *publication_id,
                        publisher: connection,
                    },
                    1,
                ),
            );
        }
        assert_eq!(writer.publish(), Some(3));
        assert_eq!(core.apply_updates(1), 0);
        let runtime = &core.execution.runtime;
        assert!(runtime.routes.address(target.attempt).is_none());
        let next_route = runtime.routes.address(next.attempt).unwrap();
        assert_ne!(next_route.route, route.route);
        let held_receivers = track_ids
            .iter()
            .filter_map(|id| runtime.track_handle(*id))
            .filter(|&track| !runtime.receivers(track).is_empty())
            .count();
        assert_eq!(held_receivers, 1);
        assert!(!residence.is_drained());
        assert!(core.execution.runtime.routes.resolve(next_route).is_some());
        assert!(
            track_ids
                .iter()
                .all(|id| core.execution.runtime.track_handle(*id).is_some())
        );

        assert_eq!(core.apply_updates(1), 1);
        assert!(residence.is_drained());
        assert!(core.execution.runtime.routes.resolve(next_route).is_none());
        assert_eq!(next_cutoff.try_recv(), Ok(next.attempt));
        for install in [&mut obsolete, &mut next_install] {
            assert_eq!(
                install.try_recv(),
                Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
            );
        }
        assert!(
            track_ids
                .iter()
                .all(|id| core.execution.runtime.track_handle(*id).is_none())
        );
    }
}
