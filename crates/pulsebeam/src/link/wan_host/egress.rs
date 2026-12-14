use std::{fmt, num::NonZeroU64, task::Poll};

use pulsebeam_core::fabric::PacketService;
use pulsebeam_link::{BindError, BindingCutoff, BindingId, wan::Codec};
use pulsebeam_runtime::sync::oneshot;

use super::*;

mod protection;
mod schedule;
use protection::Envelope;
pub(super) use schedule::PACKETS_PER_FLOW;
use schedule::{Class, Lanes, Schedule};

const BUDGET: usize = 32;

pub(super) type MediaSenders = Lanes<pulsebeam_queue::Sender<Media>>;
pub(super) struct MediaInbox {
    lanes: Lanes<pulsebeam_queue::Receiver<Media>>,
    budget: pulsebeam_runtime::sync::watch::Sender<Option<VideoBudget>>,
}

#[derive(Clone, Copy)]
pub(super) struct VideoBudget {
    measured_bps: u32,
    pub share_bps: u32,
    pub expires: Instant,
}

pub(super) type BudgetReader = pulsebeam_runtime::sync::watch::Receiver<Option<VideoBudget>>;

pub(super) fn media_channels() -> (MediaSenders, MediaInbox, BudgetReader) {
    let [
        (low_delay, low_delay_rx),
        (protected, protected_rx),
        (live, live_rx),
        (repair, repair_rx),
    ] = Class::ALL.map(|class| pulsebeam_queue::bounded(class.inbox_ring_size()));
    let (budget, watch) = pulsebeam_runtime::sync::watch::channel(None);
    (
        Lanes([low_delay, protected, live, repair]),
        MediaInbox {
            lanes: Lanes([low_delay_rx, protected_rx, live_rx, repair_rx]),
            budget,
        },
        watch,
    )
}

fn media_class(service: PacketService, purpose: Purpose, protected: bool) -> Class {
    match purpose {
        Purpose::Repair { .. } | Purpose::Rtx(_) => Class::Repair,
        Purpose::Live if service == PacketService::LowDelay => Class::LowDelay,
        Purpose::Live if protected => Class::Protected,
        Purpose::Live => Class::Live,
    }
}

#[derive(Default)]
pub(super) struct Egress {
    pub(super) inbox: Option<MediaInbox>,
    pub(super) protected_egress_bps: Option<NonZeroU64>,
    routes: BTreeMap<NonZeroU32, Active>,
    emitted: std::collections::VecDeque<(NonZeroU32, BindingId, u64)>,
    queued: Schedule<Media>,
    blocked: Lanes<Option<Blocked>>,
    departures: Departures,
    budget_at: Option<Instant>,
    payload_floor: Option<u64>,
}

#[derive(Default)]
struct Departures {
    report_after: Option<Instant>,
    protected_bytes: u64,
    max_queue_age: std::time::Duration,
}

impl Departures {
    fn accepted(&mut self, now: Instant, queued_at: Instant, bytes: usize) {
        self.protected_bytes = self
            .protected_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
        self.max_queue_age = self
            .max_queue_age
            .max(now.saturating_duration_since(queued_at));
    }

    fn report(&mut self, now: Instant, budget: impl FnOnce() -> Option<wan::SendBudget>) {
        if self.protected_bytes == 0 || self.report_after.is_some_and(|after| now < after) {
            return;
        }
        self.report_after = now.checked_add(std::time::Duration::from_millis(250));
        self.flush();
        if let Some(budget) = budget() {
            metrics::histogram!("fabric_wan_egress_feedback_payload_budget_bits_per_second")
                .record(budget.payload_bps as f64);
        }
    }

    fn flush(&mut self) {
        if self.protected_bytes != 0 {
            metrics::counter!("fabric_wan_egress_protected_media_bytes")
                .increment(std::mem::take(&mut self.protected_bytes));
            metrics::histogram!("fabric_wan_egress_peak_departure_queue_age_seconds")
                .record(std::mem::take(&mut self.max_queue_age).as_secs_f64());
        }
    }
}

impl Drop for Departures {
    fn drop(&mut self) {
        self.flush();
    }
}

struct Active {
    class: Class,
    route: Staged<Window>,
    protection: Option<Envelope>,
    deadline: Option<wan::LiveDeadline>,
    cutoff: BindingCutoff,
    parent: Option<ParentGate>,
    feedback: Option<FeedbackSink>,
    rtx: Option<ActiveRtx>,
    history: BTreeMap<u64, Sent>,
}

struct Sent {
    packet: OwnedPacket,
    expires: Instant,
}

struct ActiveRtx {
    stream: wan::RepairStream,
    sequence: u16,
}

impl Active {
    fn expires(&self) -> std::time::Instant {
        let own = self
            .deadline
            .as_ref()
            .map_or_else(|| self.route.spec().expires, wan::LiveDeadline::expires);
        self.parent.as_ref().map_or(own, |parent| parent.limit(own))
    }

    fn is_live(&self) -> bool {
        self.cutoff.is_live() && self.parent.as_ref().is_none_or(ParentGate::is_live)
    }

    fn ready(&self) -> bool {
        self.is_live() && self.parent.as_ref().is_none_or(ParentGate::bound)
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.cutoff.fence();
        if let Some(parent) = &self.parent {
            parent.release_publisher();
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Scope {
    binding: BindingId,
    window: Window,
    deadline: Instant,
}

pub(crate) struct Funding {
    scope: Scope,
    next: Envelope,
}

pub(super) struct Media {
    scope: Scope,
    queued_at: Instant,
    position: u64,
    packet: OwnedPacket,
    mode: MediaMode,
    repair_until: Option<Instant>,
}

enum MediaMode {
    Live(Option<OmissionRun>),
    Rtx(Box<wan::Repair<Window>>),
}

struct Blocked {
    scope: Scope,
    queued_at: Instant,
    prepared: wan::Prepared,
    primary: Option<(u64, Sent)>,
    wait: Wait,
}

enum Wait {
    Writable,
    Congestion(Option<std::time::Instant>),
}

#[derive(Clone)]
pub(crate) struct ParentSend {
    pub cutoff: BindingCutoff,
    pub window: Window,
}

impl ParentSend {
    pub(crate) fn refresh(&self, position: u64, deadline: Instant) -> Option<RefreshRequest> {
        (self.window.contains(position) && self.cutoff.is_live()).then(|| RefreshRequest {
            scope: Scope {
                binding: self.cutoff.id(),
                window: self.window,
                deadline,
            },
            downstream: self.cutoff.clone(),
        })
    }
}

// The socket stages the window first. Its one publisher binding is filled
// by the source owner, then only read, including on blocked write retries.
#[derive(Clone, Default)]
#[allow(
    clippy::disallowed_types,
    reason = "single assignment per staged publisher window"
)]
pub(crate) struct PublisherGate(std::sync::Arc<std::sync::OnceLock<(crate::fabric::Source, u64)>>);

#[derive(Clone)]
pub(crate) enum SendParent {
    Publisher(PublisherGate),
    Transit {
        cutoff: BindingCutoff,
        window: Window,
        repair: Option<super::installation::RepairUpstream>,
    },
    Repair(ParentSend),
    Warm(super::warm::Fence, pulsebeam_queue::Sender<Command>),
}

#[derive(Clone)]
enum ParentGate {
    Publisher(PublisherGate),
    Local(BindingCutoff),
    Repair(ParentSend),
    Warm(super::warm::Fence),
}

impl ParentGate {
    fn bound(&self) -> bool {
        !matches!(self, Self::Publisher(gate) if gate.0.get().is_none())
    }

    fn release_publisher(&self) {
        if let Self::Publisher(gate) = self
            && let Some((source, _)) = gate.0.get()
        {
            source.request_sweep();
        }
    }

    fn is_live(&self) -> bool {
        match self {
            Self::Publisher(gate) => gate.0.get().is_none_or(|(source, _)| source.authorized()),
            Self::Local(cutoff) => cutoff.is_live(),
            Self::Repair(parent) => parent.cutoff.is_live(),
            Self::Warm(fence) => fence.is_live(),
        }
    }

    fn limit(&self, expires: std::time::Instant) -> std::time::Instant {
        match self {
            Self::Local(_) | Self::Repair(_) | Self::Publisher(_) => expires,
            Self::Warm(fence) => expires.min(fence.expires()),
        }
    }
}

impl SendParent {
    fn gate(&self) -> ParentGate {
        match self {
            Self::Publisher(gate) => ParentGate::Publisher(gate.clone()),
            Self::Transit { cutoff, .. } => ParentGate::Local(cutoff.clone()),
            Self::Repair(parent) => ParentGate::Repair(parent.clone()),
            Self::Warm(fence, _) => ParentGate::Warm(fence.clone()),
        }
    }
}

pub(crate) enum SendPolicy {
    Fixed,
    Renewable,
    Protected { wire_bps: NonZeroU64 },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum FeedbackOwner {
    Publisher(crate::shard_update::PublisherAnchor),
    Transit(LiveNetworkChild),
}

#[derive(Clone, Debug)]
pub(crate) struct FeedbackRequest {
    pub owner: FeedbackOwner,
    pub shard: crate::id::ShardId,
    pub kind: Feedback,
}

#[derive(Clone, Debug)]
pub(crate) enum Feedback {
    Nack(RepairRequest),
    Pli(RefreshRequest),
}

#[derive(Clone, Debug)]
pub(crate) struct RefreshRequest {
    scope: Scope,
    downstream: BindingCutoff,
}

impl RefreshRequest {
    pub(crate) fn expires(&self) -> Instant {
        self.scope.deadline
    }
    pub(crate) fn live_at(&self, now: Instant) -> bool {
        now < self.expires() && self.downstream.is_live()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RepairRequest {
    scope: Scope,
    request: wan::Repair<Window>,
}

impl RepairRequest {
    pub(crate) fn position(&self) -> u64 {
        self.request.position()
    }
}

enum FeedbackSink {
    Shard(Box<FeedbackTarget>),
    Warm {
        window: Window,
        sender: pulsebeam_queue::Sender<Command>,
    },
}

pub(crate) struct FeedbackTarget {
    pub pli: bool,
    pub rtx: Option<NonZeroU32>,
    pub owner: FeedbackOwner,
    pub shard: crate::id::ShardId,
    pub tx: LinkTx<ShardFrame>,
}

pub(crate) struct SendAck {
    pub window: Window,
    pub feedback: Option<FeedbackTarget>,
}

impl From<Window> for SendAck {
    fn from(window: Window) -> Self {
        Self {
            window,
            feedback: None,
        }
    }
}

pub(crate) struct Install {
    class: Class,
    protected_wire_bps: Option<NonZeroU64>,
    cutoff: BindingCutoff,
    parent: Option<SendParent>,
    window: Window,
    acknowledged: SendAck,
    spec: WindowSpec,
    deadline: Option<wan::LiveDeadline>,
    report: oneshot::Sender<Result<(), Error>>,
}

#[derive(Clone)]
pub(crate) struct WanTx {
    cutoff: BindingCutoff,
    parent: Option<ParentGate>,
    window: Window,
    purpose: Purpose,
    expires: Instant,
    deadline: Option<wan::LiveDeadline>,
    class: Class,
    sender: pulsebeam_queue::Sender<Media>,
    repair: Option<Box<RepairTx>>,
}

#[derive(Clone)]
struct RepairTx {
    sender: pulsebeam_queue::Sender<Media>,
    upstream: Option<super::installation::RepairUpstream>,
}

impl PartialEq for WanTx {
    fn eq(&self, other: &Self) -> bool {
        self.cutoff.id() == other.cutoff.id()
    }
}

impl Eq for WanTx {}

impl fmt::Debug for WanTx {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("WanTx")
            .field("cutoff", &self.cutoff)
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) struct SendFixture {
    links: pulsebeam_link::LinkControl<ShardFrame>,
    receiver: pulsebeam_queue::Receiver<Media>,
}

#[cfg(test)]
impl SendFixture {
    pub(crate) fn new(window: Window, expires: Instant) -> (Self, NetworkId, WanTx) {
        Self::with_capacity(window, expires, NonZeroUsize::MIN)
    }

    pub(crate) fn with_capacity(
        window: Window,
        expires: Instant,
        capacity: NonZeroUsize,
    ) -> (Self, NetworkId, WanTx) {
        let mut links = pulsebeam_link::LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
        let peer = links.reserve_network_id().unwrap();
        let (sender, receiver) = pulsebeam_queue::bounded(capacity);
        let tx = WanTx {
            cutoff: links.reserve_wan_send(peer).unwrap(),
            parent: None,
            window,
            purpose: Purpose::Live,
            expires,
            deadline: None,
            class: media_class(window.profile().default_service(), Purpose::Live, false),
            sender,
            repair: None,
        };
        (Self { links, receiver }, peer, tx)
    }

    pub(crate) fn publisher(&mut self, peer: NetworkId, previous: &WanTx) -> WanTx {
        WanTx {
            parent: Some(ParentGate::Publisher(PublisherGate::default())),
            ..self.replacement(peer, previous)
        }
    }

    pub(crate) fn replacement(&mut self, peer: NetworkId, previous: &WanTx) -> WanTx {
        WanTx {
            cutoff: self.links.reserve_wan_send(peer).unwrap(),
            ..previous.clone()
        }
    }

    pub(crate) fn take(&mut self) -> Option<(u64, Option<OmissionRun>)> {
        self.take_packet()
            .map(|(position, omitted, _)| (position, omitted))
    }

    pub(crate) fn take_packet(&mut self) -> Option<(u64, Option<OmissionRun>, OwnedPacket)> {
        let media = self.receiver.try_recv().ok()?;
        let MediaMode::Live(omitted) = media.mode else {
            return None;
        };
        Some((media.position, omitted, media.packet))
    }
}

impl WanTx {
    pub(crate) fn expires(&self) -> Instant {
        let own = self.deadline.as_ref().map_or(self.expires, |deadline| {
            Instant::from_std(deadline.expires())
        });
        self.parent.as_ref().map_or(own, |parent| {
            Instant::from_std(parent.limit(own.into_std()))
        })
    }

    pub(crate) fn renew(&self, now: Instant, expires: Instant) -> bool {
        self.is_live()
            && now < self.expires()
            && self
                .deadline
                .as_ref()
                .is_some_and(|deadline| deadline.renew(now.into_std(), expires.into_std()))
    }

    pub(crate) fn is_live(&self) -> bool {
        self.cutoff.is_live() && self.parent.as_ref().is_none_or(ParentGate::is_live)
    }

    pub(super) fn has_warm_parent(&self, exact: &super::warm::Fence) -> bool {
        self.is_protected_base()
            && self.is_live()
            && matches!(&self.parent, Some(ParentGate::Warm(fence)) if fence.matches(exact))
    }

    pub(crate) fn is_protected_base(&self) -> bool {
        self.class == Class::Protected
    }

    pub(crate) fn update_demand(
        &self,
        update: crate::route::fabric::target_demand::VersionedUpdate,
    ) {
        if let Some(ParentGate::Publisher(gate)) = &self.parent
            && let Some((source, ordinal)) = gate.0.get()
            && self.is_live()
        {
            source.update_demand(*ordinal, update);
        }
    }

    pub(crate) fn bind_publisher(&self, source: &crate::fabric::Source, ordinal: u64) -> bool {
        let Some(ParentGate::Publisher(gate)) = &self.parent else {
            return false;
        };
        self.purpose == Purpose::Live
            && self.window.profile() == source.profile()
            && self.window.emission() == source.emission().wire_profile().1
            && self.is_live()
            && source.authorized()
            && gate.0.set((source.clone(), ordinal)).is_ok()
    }

    pub(crate) fn retire_publisher(&self) {
        self.cutoff.fence();
        if let Some(parent) = &self.parent {
            parent.release_publisher();
        }
    }

    pub(crate) fn cutoff(&self) -> BindingCutoff {
        self.cutoff.clone()
    }

    fn matches_feedback(&self, scope: Scope, now: Instant) -> bool {
        self.cutoff.id() == scope.binding
            && self.window == scope.window
            && self.is_live()
            && self.parent.as_ref().is_none_or(ParentGate::bound)
            && now < scope.deadline.min(self.expires())
    }

    pub(crate) fn matches_refresh(&self, request: &RefreshRequest, now: Instant) -> bool {
        self.matches_feedback(request.scope, now)
    }

    pub(crate) fn matches_repair(&self, request: &RepairRequest, now: Instant) -> bool {
        self.repair.is_some()
            && self.matches_feedback(request.scope, now)
            && self.covers(request.position())
    }

    pub(crate) fn send_rtx(
        &self,
        request: RepairRequest,
        now: Instant,
        expires: Instant,
        packet: OwnedPacket,
    ) {
        let deadline = expires.min(request.scope.deadline).min(self.expires());
        if now >= deadline || !self.matches_repair(&request, now) {
            return;
        }
        if let Some(repair) = &self.repair {
            let _ = repair.sender.try_send(Media {
                scope: Scope {
                    deadline,
                    ..request.scope
                },
                queued_at: now,
                position: request.position(),
                packet,
                mode: MediaMode::Rtx(Box::new(request.request)),
                repair_until: None,
            });
        }
    }

    pub(crate) fn repair_miss(&self, request: &RepairRequest, now: Instant) {
        if self.matches_repair(request, now)
            && let Some(upstream) = self
                .repair
                .as_ref()
                .and_then(|repair| repair.upstream.as_ref())
        {
            upstream.request(
                request.position(),
                request.scope.deadline.min(self.expires()),
                &self.cutoff,
            );
        }
    }

    pub(crate) fn covers(&self, position: u64) -> bool {
        match self.purpose {
            Purpose::Live => self.window.contains(position),
            Purpose::Repair { position: expected } => position == expected,
            Purpose::Rtx(_) => false,
        }
    }

    pub(crate) fn accommodates_omission<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        &self,
        position: u64,
        packet: &pulsebeam_core::fabric::FabricPacket<P, E>,
        run: OmissionRun,
    ) -> bool {
        self.purpose == Purpose::Live && self.window.accommodates_omission(position, packet, run)
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(crate) fn try_send(
        &self,
        now: Instant,
        deadline: Instant,
        position: u64,
        packet: OwnedPacket,
    ) -> bool {
        self.try_send_projected(now, deadline, Some(deadline), position, packet, None)
    }

    pub(crate) fn accepts_live(&self, now: Instant, packet: &crate::fabric::Packet) -> bool {
        self.purpose == Purpose::Live
            && self.is_live()
            && now < self.expires()
            && self.covers(packet.position)
            && packet.live(now)
            && match (&self.parent, packet.parent()) {
                (None, None) => true,
                (Some(ParentGate::Publisher(gate)), None) => gate.0.get().is_some(),
                (Some(ParentGate::Local(cutoff)), Some(parent)) => {
                    cutoff.id() == parent.cutoff.id()
                }
                _ => false,
            }
    }

    pub(crate) fn send_live(
        &self,
        now: Instant,
        packet: &crate::fabric::Packet,
        omitted: Option<OmissionRun>,
    ) -> bool {
        self.accepts_live(now, packet)
            && packet.live_deadline().is_some_and(|deadline| {
                self.try_send_projected(
                    now,
                    deadline,
                    packet.deadline(crate::route::fabric::network_repair::MAX_REPAIR_LIFETIME),
                    packet.position,
                    packet.image.clone(),
                    omitted,
                )
            })
    }

    pub(super) fn try_send_projected(
        &self,
        now: Instant,
        deadline: Instant,
        repair_until: Option<Instant>,
        position: u64,
        packet: OwnedPacket,
        omitted: Option<OmissionRun>,
    ) -> bool {
        let deadline = deadline.min(self.expires());
        if deadline <= now
            || !self.is_live()
            || !self.covers(position)
            || (omitted.is_some() && self.purpose != Purpose::Live)
        {
            return false;
        }
        let queued = self
            .sender
            .try_send(Media {
                scope: Scope {
                    binding: self.cutoff.id(),
                    window: self.window,
                    deadline,
                },
                queued_at: now,
                position,
                packet,
                mode: MediaMode::Live(omitted),
                repair_until: repair_until.filter(|_| {
                    self.purpose == Purpose::Live
                        && self.window.profile() != pulsebeam_core::fabric::Profile::Data
                }),
            })
            .is_ok();
        if self.class == Class::LowDelay {
            opus_egress_event(if queued {
                "fabric_wan_opus_intake"
            } else {
                "fabric_wan_opus_intake_full"
            });
        }
        queued
    }
}

fn opus_egress_event(event: &'static str) {
    metrics::counter!(event).increment(1);
    #[cfg(feature = "sim")]
    crate::sim_metrics::record_routing_counter(event);
}

pub(crate) struct PendingTx {
    tx: Option<WanTx>,
    receipt: oneshot::Receiver<Result<(), Error>>,
}

impl PendingTx {
    pub(crate) fn poll(&mut self) -> Poll<Option<WanTx>> {
        if self.tx.is_none() {
            return Poll::Ready(None);
        }
        match self.receipt.try_recv() {
            Ok(Ok(())) => Poll::Ready(self.tx.take().filter(|tx| {
                let live = tx.is_live();
                if !live {
                    tx.cutoff.fence();
                }
                live
            })),
            Ok(Err(_)) => {
                // The owner fences rejected new bindings. A duplicate receipt
                // can name an incumbent that must keep its original funding.
                self.tx = None;
                Poll::Ready(None)
            }
            Err(oneshot::error::TryRecvError::Empty) => Poll::Pending,
            Err(oneshot::error::TryRecvError::Closed) => {
                if let Some(tx) = self.tx.take() {
                    tx.cutoff.fence();
                }
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for PendingTx {
    fn drop(&mut self) {
        if let Some(tx) = &self.tx {
            tx.cutoff.fence();
        }
    }
}

impl Commands {
    /// The caller authenticates the peer ACK and scopes it to its own exact
    /// route authority. The socket owner supplies a second, path-local gate.
    pub(crate) fn install_send(
        &self,
        cutoff: BindingCutoff,
        window: Window,
        acknowledged: impl Into<SendAck>,
        spec: WindowSpec,
        policy: SendPolicy,
        parent: Option<SendParent>,
    ) -> Result<PendingTx, BindError> {
        let (report, receipt) = oneshot::channel();
        let acknowledged = acknowledged.into();
        let deadline =
            (!matches!(policy, SendPolicy::Fixed)).then(|| wan::LiveDeadline::new(spec.expires));
        let protected_wire_bps = match policy {
            SendPolicy::Protected { wire_bps } => Some(wire_bps),
            _ => None,
        };
        let class = media_class(
            window.profile().default_service(),
            spec.purpose,
            protected_wire_bps.is_some(),
        );
        let tx = WanTx {
            cutoff: cutoff.clone(),
            parent: parent.as_ref().map(SendParent::gate),
            window,
            purpose: spec.purpose,
            expires: Instant::from_std(spec.expires),
            deadline: deadline.clone(),
            class,
            sender: self.media[class].clone(),
            repair: acknowledged
                .feedback
                .as_ref()
                .and_then(|target| target.rtx)
                .map(|_| {
                    Box::new(RepairTx {
                        sender: self.media[Class::Repair].clone(),
                        upstream: match &parent {
                            Some(SendParent::Transit { repair, .. }) => repair.clone(),
                            _ => None,
                        },
                    })
                }),
        };
        let pending = PendingTx {
            tx: Some(tx),
            receipt,
        };
        self.try_send(Command::Send(Box::new(Install {
            class,
            protected_wire_bps,
            cutoff,
            parent,
            window,
            acknowledged,
            spec,
            deadline,
            report,
        })))?;
        Ok(pending)
    }
}

impl Egress {
    fn admits_protected(&self, now: Instant, wire_bps: NonZeroU64) -> bool {
        let Some(limit) = self.protected_egress_bps else {
            return false;
        };
        // Active windows are already bounded by the association. Charge the
        // same set that can actually depart, including both warm legs when
        // they carry distinct streams through this shared hop.
        self.routes
            .values()
            .filter(|active| active.is_live() && now.into_std() < active.expires())
            .filter_map(|active| active.protection.as_ref())
            .try_fold(limit.get(), |left, envelope| {
                left.checked_sub(envelope.rate())
            })
            .is_some_and(|available| available >= wire_bps.get())
    }

    fn priority_allows(&self, class: Class) -> bool {
        Class::PRIORITY
            .into_iter()
            .all(|priority| !priority.precedes(class) || self.blocked[priority].is_none())
    }

    pub(super) async fn readable(&mut self) {
        if Class::ALL.into_iter().any(|class| {
            self.priority_allows(class)
                && self.blocked[class].is_none()
                && self.queued.has_packets(class)
        }) {
            return;
        }
        async fn ready(inbox: &mut pulsebeam_queue::Receiver<Media>) {
            if !inbox.readable().await {
                std::future::pending::<()>().await;
            }
        }
        if let Some(MediaInbox {
            lanes: Lanes([low_delay, protected, live, repair]),
            ..
        }) = &mut self.inbox
        {
            pulsebeam_runtime::select! {
                _ = ready(low_delay) => {},
                _ = ready(protected) => {},
                _ = ready(live) => {},
                _ = ready(repair) => {},
            }
        } else {
            std::future::pending::<()>().await;
        }
    }

    fn publish_budget(&mut self, now: Instant, snapshot: impl FnOnce() -> Option<wan::SendBudget>) {
        let Some(inbox) = &self.inbox else { return };
        // A point sample can miss the entire time a burst spends queued.
        let snapshot = snapshot();
        self.payload_floor = snapshot.as_ref().map(|budget| {
            self.payload_floor
                .map_or(budget.payload_bps, |floor| floor.min(budget.payload_bps))
        });
        if self.budget_at.is_some_and(|after| now < after) {
            return;
        }
        self.budget_at = now.checked_add(std::time::Duration::from_millis(100));
        let floor = self.payload_floor.take();
        let budget = snapshot.and_then(|snapshot| {
            // Adjacent position windows of one encoding share a single rate.
            let mut sources = std::collections::BTreeSet::new();
            let flows = self
                .routes
                .values()
                .filter(|active| {
                    active.ready()
                        && now.into_std() < active.expires()
                        && active.route.spec().purpose == Purpose::Live
                        && active.route.descriptor().profile()
                            == pulsebeam_core::fabric::Profile::Vp9
                })
                .filter(|active| {
                    let Some(FeedbackSink::Shard(target)) = &active.feedback else {
                        return true;
                    };
                    let publication = match target.owner {
                        FeedbackOwner::Publisher(source) => source.publication,
                        FeedbackOwner::Transit(input) => input.publication,
                    };
                    sources.insert((publication.publication_id(), active.route.spec().authority))
                })
                .count();
            let share = (floor? / 100)
                .saturating_mul(85)
                .checked_div(u64::try_from(flows).ok()?)?;
            let measured_bps = u32::try_from(share).unwrap_or(u32::MAX);
            // Demand samples every 150 ms, slower than our 100 ms publication.
            // A dip between pulls must interrupt the receiver's upgrade window.
            let share_bps = (*inbox.budget.borrow())
                .filter(|previous| now < previous.expires)
                .map_or(measured_bps, |previous| {
                    measured_bps.min(previous.measured_bps)
                });
            Some(VideoBudget {
                measured_bps,
                share_bps,
                expires: Instant::from_std(snapshot.valid_until),
            })
        });
        #[cfg(feature = "sim")]
        if budget.as_ref().is_some_and(|budget| budget.expires > now) {
            crate::sim_metrics::record_routing_counter("fabric_wan_vp9_budget_published");
        }
        inbox.budget.send_replace(budget);
    }

    fn stage_media(&mut self, now: Instant) {
        for class in Class::ALL {
            for _ in 0..BUDGET {
                let Some(media) = self
                    .inbox
                    .as_mut()
                    .and_then(|inbox| inbox.lanes[class].try_recv().ok())
                else {
                    break;
                };
                let Some(route) = self.route(now, media.scope) else {
                    if class == Class::LowDelay {
                        opus_egress_event("fabric_wan_opus_intake_stale");
                    }
                    continue;
                };
                let (required, omitted, extra) = match media.mode {
                    MediaMode::Live(omitted) => (route.class, omitted, 0),
                    MediaMode::Rtx(_) if route.rtx.is_some() => {
                        (Class::Repair, None, size_of::<u16>())
                    }
                    MediaMode::Rtx(_) => continue,
                };
                if required != class {
                    continue;
                }
                let window = media.scope.window;
                let Ok(cost) = Window::protected_len(&media.packet, omitted) else {
                    continue;
                };
                let cost = cost.saturating_add(extra);
                if !self.queued.push(class, window.ssrc(), cost, media) && class == Class::LowDelay
                {
                    opus_egress_event("fabric_wan_opus_schedule_full");
                }
            }
        }
    }

    pub(super) fn socket_write_blocked(&self) -> bool {
        Class::ALL.into_iter().any(|class| {
            self.priority_allows(class)
                && self.blocked[class]
                    .as_ref()
                    .is_some_and(|blocked| matches!(blocked.wait, Wait::Writable))
        })
    }

    pub(super) fn next_deadline(&self) -> Option<std::time::Instant> {
        self.routes
            .values()
            .map(Active::expires)
            .chain(Class::ALL.into_iter().flat_map(|class| {
                self.blocked[class].iter().flat_map(move |blocked| {
                    let retry = match blocked.wait {
                        Wait::Congestion(deadline) if self.priority_allows(class) => deadline,
                        _ => None,
                    };
                    [Some(blocked.scope.deadline.into_std()), retry]
                        .into_iter()
                        .flatten()
                })
            }))
            .min()
    }

    fn scoped_route(&self, scope: Scope) -> Option<&Active> {
        let active = self.routes.get(&scope.window.ssrc())?;
        (active.cutoff.id() == scope.binding
            && active.route.descriptor() == scope.window
            && active.ready())
        .then_some(active)
    }

    fn route(&self, now: Instant, scope: Scope) -> Option<&Active> {
        let active = self.scoped_route(scope)?;
        if let Some(ParentGate::Repair(parent)) = &active.parent {
            let primary = self.scoped_route(Scope {
                binding: parent.cutoff.id(),
                window: parent.window,
                deadline: scope.deadline,
            })?;
            if now.into_std() >= primary.expires() {
                return None;
            }
        }
        (now < scope.deadline && now.into_std() < active.expires()).then_some(active)
    }

    fn remember(&mut self, scope: Scope, position: u64, sent: Sent) {
        // One association-wide eviction order. Retiring a window releases
        // its payloads immediately, even before its keys leave the FIFO.
        let label = scope.window.ssrc();
        let Some(active) = self
            .routes
            .get_mut(&label)
            .filter(|route| route.cutoff.id() == scope.binding)
        else {
            return;
        };
        let std::collections::btree_map::Entry::Vacant(slot) = active.history.entry(position)
        else {
            return;
        };
        slot.insert(sent);
        self.emitted.push_back((label, scope.binding, position));
        if self.emitted.len() > pulsebeam_core::rtp_window::Receipts::<64>::SPAN
            && let Some((label, binding, oldest)) = self.emitted.pop_front()
            && let Some(route) = self
                .routes
                .get_mut(&label)
                .filter(|route| route.cutoff.id() == binding)
        {
            route.history.remove(&oldest);
        }
    }

    pub(super) fn emitted(
        &self,
        now: Instant,
        parent: &ParentSend,
        position: u64,
    ) -> Option<(&OwnedPacket, Instant)> {
        let primary = self.routes.get(&parent.window.ssrc())?;
        let sent = primary.history.get(&position)?;
        self.route(
            now,
            Scope {
                binding: parent.cutoff.id(),
                window: parent.window,
                deadline: sent.expires,
            },
        )?;
        Some((&sent.packet, sent.expires))
    }

    pub(super) fn commit_funding(&mut self, funding: Funding) {
        let Funding { scope, next } = funding;
        // The submit can retire a route but cannot install or refill one.
        if let Some(active) = self.routes.get_mut(&scope.window.ssrc())
            && active.cutoff.id() == scope.binding
            && active.route.descriptor() == scope.window
        {
            active.protection = Some(next);
        }
    }

    pub(super) fn fence_stale(
        &mut self,
        driver: &mut wan::Driver<FabricWanCodec, Window>,
        now: Instant,
        changed: bool,
    ) {
        self.routes.retain(|_, active| {
            if changed || now.into_std() >= active.expires() || !active.is_live() {
                active.cutoff.fence();
                driver.retire(active.route);
                false
            } else {
                true
            }
        });
        if changed {
            self.queued = Schedule::default();
            self.emitted.clear();
            self.budget_at = None;
            self.payload_floor = None;
            if let Some(inbox) = &self.inbox {
                inbox.budget.send_replace(None);
            }
        }
        for class in Class::ALL {
            if self.blocked[class]
                .as_ref()
                .is_some_and(|blocked| self.route(now, blocked.scope).is_none())
            {
                self.blocked[class] = None;
            }
        }
    }
}

impl WanHost {
    pub(super) fn dispatch_feedback(
        &self,
        now: Instant,
        observed: ReceiveTime,
        requests: Vec<wan::Feedback<Window>>,
    ) {
        let Some(repair_limit) =
            now.checked_add(crate::route::fabric::network_repair::MAX_REPAIR_LIFETIME)
        else {
            return;
        };
        for request in requests {
            let primary = match request {
                wan::Feedback::Nack(repair) => repair.primary(),
                wan::Feedback::Pli(primary) => primary,
            };
            let window = primary.descriptor();
            let Some(active) = self
                .egress
                .routes
                .get(&window.ssrc())
                .filter(|active| active.route == primary && active.ready())
            else {
                continue;
            };
            let Some(target) = &active.feedback else {
                continue;
            };
            let deadline = repair_limit.min(Instant::from_std(active.expires()));
            if now >= deadline {
                continue;
            }
            let scope = Scope {
                binding: active.cutoff.id(),
                window,
                deadline,
            };
            if matches!(request, wan::Feedback::Pli(_)) {
                tracing::debug!(peer=?self.id,?window,"Received live WAN PLI");
            }
            let refresh = || RefreshRequest {
                scope,
                downstream: active.cutoff.clone(),
            };
            let target = match target {
                FeedbackSink::Warm { window, sender } => {
                    if matches!(request, wan::Feedback::Pli(_)) {
                        let _ = sender.try_send(Command::Pli(Box::new(
                            super::installation::Pli::Warm {
                                window: *window,
                                downstream: refresh(),
                            },
                        )));
                    }
                    continue;
                }
                FeedbackSink::Shard(target) => target,
            };
            let kind = match request {
                wan::Feedback::Nack(request) if active.rtx.is_some() => {
                    Feedback::Nack(RepairRequest { scope, request })
                }
                wan::Feedback::Pli(_) if target.pli => Feedback::Pli(refresh()),
                _ => continue,
            };
            let expires = LinkTime::from_nanos(
                u64::try_from(deadline.saturating_duration_since(self.origin).as_nanos())
                    .unwrap_or(u64::MAX),
            );
            let _ = target.tx.try_send_received(
                ShardFrame::WanFeedback(Box::new(FeedbackRequest {
                    owner: target.owner,
                    shard: target.shard,
                    kind,
                })),
                observed,
                expires,
            );
        }
    }

    fn refresh_on_miss(&self, primary: &ParentSend, position: u64, deadline: Instant) {
        let Some(FeedbackSink::Shard(target)) = self
            .egress
            .routes
            .get(&primary.window.ssrc())
            .and_then(|active| active.feedback.as_ref())
        else {
            return;
        };
        if target.pli
            && matches!(target.owner, FeedbackOwner::Publisher(_))
            && let Some(request) = primary.refresh(position, deadline)
        {
            let expires = LinkTime::from_nanos(
                u64::try_from(deadline.saturating_duration_since(self.origin).as_nanos())
                    .unwrap_or(u64::MAX),
            );
            let _ = target.tx.try_send(
                ShardFrame::WanFeedback(Box::new(FeedbackRequest {
                    owner: target.owner,
                    shard: target.shard,
                    kind: Feedback::Pli(request),
                })),
                expires,
            );
        }
    }

    pub(super) fn install_send(&mut self, now: Instant, install: Install) {
        let Install {
            class,
            protected_wire_bps,
            cutoff,
            parent,
            window,
            acknowledged,
            spec,
            deadline,
            report,
        } = install;
        if self
            .egress
            .routes
            .values()
            .any(|route| route.cutoff.id() == cutoff.id())
        {
            let _ = report.send(Err(Error::Binding));
            return;
        }
        let allowed_parent = match (spec.purpose, &parent) {
            (Purpose::Live, None | Some(SendParent::Publisher(_))) => true,
            (
                Purpose::Live,
                Some(SendParent::Transit {
                    cutoff,
                    window: input,
                    ..
                }),
            ) => {
                cutoff.is_live()
                    && Window::new(
                        input.profile(),
                        input.start(),
                        input.forms(),
                        window.ssrc(),
                        input.emission(),
                    )
                    .ok()
                        == Some(window)
            }
            (Purpose::Live, Some(SendParent::Warm(fence, _))) => {
                protected_wire_bps.is_some()
                    && fence.is_live()
                    && now.into_std() < fence.expires()
                    && spec.expires <= fence.expires()
                    && spec.authority == fence.authority
                    && Window::new(
                        fence.window.profile(),
                        fence.window.start(),
                        fence.window.forms(),
                        window.ssrc(),
                        fence.window.emission(),
                    )
                    .ok()
                        == Some(window)
            }
            (Purpose::Repair { position }, Some(SendParent::Repair(parent))) => {
                let scope = Scope {
                    binding: parent.cutoff.id(),
                    window: parent.window,
                    deadline: Instant::from_std(spec.expires),
                };
                self.egress.route(now, scope).is_some_and(|route| {
                    let live = route.route.spec();
                    live.purpose == Purpose::Live
                        && live.authority == spec.authority
                        && spec.expires <= route.expires()
                        && parent.window.repair_window(position, window.ssrc()).ok() == Some(window)
                })
            }
            _ => false,
        };
        if spec.direction != Direction::Send
            || window != acknowledged.window
            || !allowed_parent
            || acknowledged.feedback.as_ref().is_some_and(|target| {
                spec.purpose != Purpose::Live
                    || (target.rtx.is_some()
                        && window.profile() != pulsebeam_core::fabric::Profile::Data)
                    || (target.pli
                        && !crate::route::fabric::network_repair::supports_media_refresh(
                            window.profile(),
                        ))
            })
            || !cutoff.is_live()
            || report.is_closed()
            || self.egress.routes.contains_key(&window.ssrc())
        {
            cutoff.fence();
            let _ = report.send(Err(Error::Binding));
            return;
        }
        let replay = if let (Purpose::Repair { position }, Some(SendParent::Repair(primary))) =
            (spec.purpose, &parent)
        {
            let Some((image, until)) = self.egress.emitted(now, primary, position) else {
                self.refresh_on_miss(primary, position, Instant::from_std(spec.expires));
                cutoff.fence();
                let _ = report.send(Err(Error::Binding));
                return;
            };
            Some(Media {
                scope: Scope {
                    binding: cutoff.id(),
                    window,
                    deadline: until.min(Instant::from_std(spec.expires)),
                },
                queued_at: now,
                position,
                packet: image.clone(),
                mode: MediaMode::Live(None),
                repair_until: None,
            })
        } else {
            None
        };
        let protection = if let Some(wire_bps) = protected_wire_bps {
            if spec.purpose != Purpose::Live || !window.profile().is_video() {
                cutoff.fence();
                let _ = report.send(Err(Error::Binding));
                return;
            }
            if !self.egress.admits_protected(now, wire_bps) {
                cutoff.fence();
                let _ = report.send(Err(Error::Capacity));
                return;
            }
            let (Ok(max_datagram), Ok(packets)) = (
                u32::try_from(wan::MAX_DATAGRAM_BYTES),
                u32::try_from(PACKETS_PER_FLOW),
            ) else {
                cutoff.fence();
                let _ = report.send(Err(Error::Capacity));
                return;
            };
            Some(Envelope::new(
                wire_bps.get(),
                now.saturating_duration_since(self.origin).as_nanos(),
                max_datagram,
                packets,
            ))
        } else {
            None
        };
        let route = match self.driver.stage_with_deadline(
            now.into_std(),
            self.binding(),
            spec,
            window,
            deadline.clone(),
        ) {
            Ok(route) => route,
            Err(error) => {
                cutoff.fence();
                let _ = report.send(Err(error.into()));
                return;
            }
        };
        let repair = acknowledged
            .feedback
            .as_ref()
            .and_then(|target| target.rtx)
            .map(|alias| (alias, window.payload_types()));
        let rtx =
            match self
                .driver
                .activate(now.into_std(), route, acknowledged.window, spec, repair)
            {
                Ok(stream) => stream.map(|stream| ActiveRtx {
                    stream,
                    sequence: 0,
                }),
                Err(error) => {
                    self.driver.retire(route);
                    cutoff.fence();
                    let _ = report.send(Err(error.into()));
                    return;
                }
            };
        self.egress.routes.insert(
            window.ssrc(),
            Active {
                class,
                route,
                protection,
                deadline,
                cutoff,
                parent: parent.as_ref().map(SendParent::gate),
                feedback: match parent {
                    Some(SendParent::Warm(fence, sender))
                        if crate::route::fabric::network_repair::supports_media_refresh(
                            window.profile(),
                        ) =>
                    {
                        Some(FeedbackSink::Warm {
                            window: fence.window,
                            sender,
                        })
                    }
                    _ => acknowledged.feedback.map(Box::new).map(FeedbackSink::Shard),
                },
                rtx,
                history: BTreeMap::new(),
            },
        );
        let accepted = replay.is_none_or(|media| {
            Window::protected_len(&media.packet, None).is_ok_and(|cost| {
                self.egress
                    .queued
                    .push(Class::Repair, window.ssrc(), cost, media)
            })
        });
        if !accepted || report.send(Ok(())).is_err() {
            self.egress.routes.remove(&window.ssrc());
            self.driver.retire(route);
        }
    }

    /// Owner-local status check for one exact directed send window and a
    /// complete protected UDP payload length. Funding is not path or media
    /// activity, nor a reservation against later sends.
    pub(crate) fn protection_funding(
        &self,
        now: Instant,
        binding: BindingId,
        window: Window,
        deadline: Instant,
        protected_udp_bytes: usize,
    ) -> Option<Funding> {
        let scope = Scope {
            binding,
            window,
            deadline,
        };
        let active = self.egress.scoped_route(scope)?;
        let deadline = deadline.min(Instant::from_std(active.expires()));
        let next = active.protection.as_ref()?.funding(
            now.checked_duration_since(self.origin)?.as_nanos(),
            deadline.checked_duration_since(self.origin)?.as_nanos(),
            u32::try_from(protected_udp_bytes).ok()?,
        )?;
        Some(Funding { scope, next })
    }

    pub(super) fn drain_media(&mut self, now: Instant) {
        self.egress
            .publish_budget(now, || self.driver.send_budget(now.into_std()));
        self.egress
            .departures
            .report(now, || self.driver.send_budget(now.into_std()));
        self.egress.stage_media(now);
        let priority_live =
            self.egress
                .routes
                .values()
                .fold(Lanes::<bool>::default(), |mut live, active| {
                    let class = active.class;
                    if Class::PRIORITY.contains(&class)
                        && active.ready()
                        && now.into_std() < active.expires()
                    {
                        live[class] = true;
                    }
                    live
                });
        let mut deferred = Lanes::<bool>::default();
        for _ in 0..BUDGET {
            // Waiting priority traffic gets the next pacer/window credit
            // instead of letting an ordinary send refill the window.
            let allowed = Lanes(Class::ALL.map(|class| self.egress.priority_allows(class)));
            let Some(class) = self.egress.queued.pick(|class, queued| {
                allowed[class] && !deferred[class] && self.egress.blocked[class].as_ref().map_or(queued, |blocked| {
                    !matches!(blocked.wait, Wait::Congestion(Some(deadline)) if now.into_std() < deadline)
                        || now >= blocked.scope.deadline
                })
            }) else { break };
            let Blocked {
                scope,
                queued_at,
                prepared,
                primary,
                ..
            } = if let Some(blocked) = self.egress.blocked[class].take() {
                blocked
            } else {
                let Some(media) = self.egress.queued.pop(class) else {
                    break;
                };
                let Some(route) = self.egress.route(now, media.scope) else {
                    continue;
                };
                let ticket = route.route;
                let prepared = match media.mode {
                    MediaMode::Live(omitted) => {
                        self.prepare_projected(now, ticket, media.position, &media.packet, omitted)
                    }
                    MediaMode::Rtx(request) => {
                        if request.primary() != ticket {
                            continue;
                        }
                        let Some(rtx) = self
                            .egress
                            .routes
                            .get_mut(&media.scope.window.ssrc())
                            .and_then(|route| route.rtx.as_mut())
                        else {
                            continue;
                        };
                        let sequence = rtx.sequence;
                        if u64::from(sequence) >= pulsebeam_core::fabric::wan::WINDOW_SPAN {
                            continue;
                        }
                        rtx.sequence = sequence.saturating_add(1);
                        self.driver
                            .prepare_repair_with(
                                now.into_std(),
                                rtx.stream,
                                *request,
                                sequence,
                                media.scope.deadline.into_std(),
                                |codec, primary, bytes| {
                                    codec.encode(
                                        primary.descriptor(),
                                        media.position,
                                        &media.packet,
                                        bytes,
                                    )
                                },
                            )
                            .map_err(Error::from)
                    }
                };
                let prepared = match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        tracing::debug!(target: "pulsebeam::link::wan_host::repair", position = media.position, ?error, "WAN prepare rejected");
                        continue;
                    }
                };
                Blocked {
                    scope: media.scope,
                    queued_at: media.queued_at,
                    prepared,
                    primary: media.repair_until.map(|expires| {
                        (
                            media.position,
                            Sent {
                                packet: media.packet,
                                expires,
                            },
                        )
                    }),
                    wait: Wait::Writable,
                }
            };
            let funding = if class == Class::Protected {
                let Some(funding) = self.protection_funding(
                    now,
                    scope.binding,
                    scope.window,
                    scope.deadline,
                    prepared.wire_len(),
                ) else {
                    if self.egress.route(now, scope).is_some() {
                        metrics::counter!("fabric_wan_protected_envelope_dropped").increment(1);
                    }
                    continue;
                };
                Some(funding)
            } else {
                if self.egress.route(now, scope).is_none() {
                    continue;
                }
                None
            };
            let reserve = if Class::PRIORITY
                .into_iter()
                .any(|priority| priority_live[priority] && priority.precedes(class))
            {
                wan::MAX_DATAGRAM_BYTES
            } else {
                0
            };
            let (prepared, wait) = match self.submit_with_reserve(now, prepared, reserve) {
                Submission::Retry(prepared) => (prepared, Wait::Writable),
                Submission::Deferred { prepared, deadline } => {
                    if class == Class::LowDelay {
                        opus_egress_event("fabric_wan_opus_deferred");
                    }
                    (prepared, Wait::Congestion(deadline))
                }
                Submission::Accepted { bytes } => {
                    #[cfg(feature = "sim")]
                    if class == Class::Protected {
                        crate::sim_metrics::record_routing_counter("fabric_wan_protected_sent");
                    }
                    if let Some(funding) = funding {
                        self.egress.commit_funding(funding);
                    }
                    if class == Class::LowDelay {
                        opus_egress_event("fabric_wan_opus_sent");
                    }
                    if let Some((position, sent)) = primary {
                        self.egress.remember(scope, position, sent);
                    }
                    self.egress.departures.accepted(now, queued_at, bytes);
                    continue;
                }
                Submission::Dropped(_) => {
                    if class == Class::LowDelay {
                        opus_egress_event("fabric_wan_opus_transport_dropped");
                    }
                    continue;
                }
            };
            self.egress.blocked[class] = Some(Blocked {
                scope,
                queued_at,
                prepared,
                primary,
                wait,
            });
            deferred[class] = true;
        }
    }
}
