use std::{fmt, num::NonZeroU64, task::Poll};

use crate::fabric::target_demand::{Demand, Projection, VersionedUpdate};
use pulsebeam_core::fabric::{
    PacketService,
    canonical::{Priority, Selection},
};
use pulsebeam_link::{BindError, BindingCutoff, BindingId};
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

fn media_class(service: PacketService, protected: bool) -> Class {
    if service == PacketService::LowDelay {
        Class::LowDelay
    } else if protected {
        Class::Protected
    } else {
        Class::Live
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
    route: Staged,
    protection: Option<Envelope>,
    deadline: Option<wan::LiveDeadline>,
    cutoff: BindingCutoff,
    parent: Option<SendParent>,
    rtx: Option<ActiveRtx>,
    history: Option<BTreeMap<u64, Sent>>,
}

// The owning Active fixes both bindings, their cutoffs and primary SSRCs.
pub(super) struct Sent {
    pub(super) expires: Instant,
    pub(super) packet: OwnedPacket,
}

struct ActiveRtx {
    stream: wan::RepairStream,
}

impl Active {
    fn priority(&self, now: Instant, selection: Selection) -> Option<Priority> {
        let request = self
            .parent
            .as_ref()
            .map_or(Some(Projection::Whole), |parent| parent.request(now))?;
        let decision = selection.select(request.mask())?;
        (decision.priority != Priority::Prune).then_some(decision.priority)
    }

    fn upstream(&self) -> Option<&super::installation::Upstream> {
        self.parent.as_ref()?.upstream()
    }

    fn expires(&self) -> std::time::Instant {
        let own = self
            .deadline
            .as_ref()
            .map_or_else(|| self.route.spec().expires, wan::LiveDeadline::expires);
        self.parent.as_ref().map_or(own, |parent| parent.limit(own))
    }

    fn is_live(&self) -> bool {
        self.cutoff.is_live() && self.parent.as_ref().is_none_or(SendParent::is_live)
    }

    fn ready(&self) -> bool {
        self.is_live() && self.parent.as_ref().is_none_or(SendParent::bound)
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
    media_binding: MediaBinding,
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
    repair_deadline: Option<Instant>,
}

impl Media {
    fn repair(
        now: Instant,
        binding: BindingId,
        deadline: Instant,
        request: wan::Repair,
        packet: OwnedPacket,
    ) -> Self {
        let position = request.position();
        Self {
            scope: Scope {
                binding,
                media_binding: request.primary().descriptor(),
                deadline,
            },
            queued_at: now,
            position,
            packet,
            mode: MediaMode::Rtx(Box::new(request)),
            repair_deadline: None,
        }
    }
}

enum MediaMode {
    Live,
    Rtx(Box<wan::Repair>),
}

struct Blocked {
    selection: Selection,
    scope: Scope,
    queued_at: Instant,
    prepared: wan::Prepared,
    primary: Option<Sent>,
    wait: Wait,
}

enum Wait {
    Writable,
    Congestion(Option<std::time::Instant>),
}

#[cfg(test)]
pub(crate) struct ParentSend {
    pub cutoff: BindingCutoff,
    pub media_binding: MediaBinding,
}

#[cfg(test)]
impl ParentSend {
    pub(crate) fn refresh(&self, deadline: Instant) -> Option<RefreshRequest> {
        self.cutoff.is_live().then(|| RefreshRequest {
            scope: Scope {
                binding: self.cutoff.id(),
                media_binding: self.media_binding,
                deadline,
            },
            downstream: self.cutoff.clone(),
        })
    }
}

// The socket stages the binding first. Its one publisher binding is filled
// by the source owner, then only read, including on blocked write retries.
#[derive(Clone, Default)]
#[allow(
    clippy::disallowed_types,
    reason = "single assignment per staged publisher binding"
)]
pub(crate) struct SendParent(std::sync::Arc<Export>);

#[derive(Default)]
struct Export {
    demand: arc_swap::ArcSwapOption<Demand>,
    installed: std::sync::OnceLock<(crate::fabric::Source, u64)>,
    upstream: Option<super::installation::Upstream>,
}

impl SendParent {
    fn request(&self, now: Instant) -> Option<Projection> {
        self.0
            .demand
            .load()
            .as_deref()
            .map_or(Some(Projection::Whole), |demand| demand.upstream(now))
    }

    fn upstream(&self) -> Option<&super::installation::Upstream> {
        self.0.upstream.as_ref()
    }
    fn source(&self) -> Option<&crate::fabric::Source> {
        self.0.installed.get().map(|(source, _)| source)
    }

    fn request_refresh(&self, request: RefreshRequest) -> bool {
        self.source()
            .is_some_and(|source| source.peer_refresh(request))
    }

    fn bound(&self) -> bool {
        self.0.installed.get().is_some()
    }
    fn release_publisher(&self) {
        if let Some(source) = self.source() {
            source.request_sweep();
        }
    }
    fn is_live(&self) -> bool {
        self.upstream().is_none_or(|parent| parent.cutoff.is_live())
            && self.source().is_none_or(crate::fabric::Source::authorized)
    }

    fn limit(&self, expires: std::time::Instant) -> std::time::Instant {
        self.upstream()
            .map_or(expires, |parent| expires.min(parent.deadline.expires()))
    }

    pub(crate) fn transit(upstream: super::installation::Upstream) -> Self {
        Self(
            Export {
                upstream: Some(upstream),
                ..Default::default()
            }
            .into(),
        )
    }
}

pub(crate) enum SendPolicy {
    Fixed,
    Renewable,
    Protected { wire_bps: NonZeroU64 },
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

pub(crate) struct SendAck {
    pub media_binding: MediaBinding,
    pub service: PacketService,
    pub rtx: Option<NonZeroU32>,
}

impl From<MediaBinding> for SendAck {
    fn from(media_binding: MediaBinding) -> Self {
        Self {
            media_binding,
            service: media_binding.profile().default_service(),
            rtx: None,
        }
    }
}

pub(crate) struct Install {
    class: Class,
    protected_wire_bps: Option<NonZeroU64>,
    cutoff: BindingCutoff,
    parent: Option<SendParent>,
    media_binding: MediaBinding,
    acknowledged: SendAck,
    spec: BindingSpec,
    deadline: Option<wan::LiveDeadline>,
    report: oneshot::Sender<Result<(), Error>>,
}

#[derive(Clone)]
pub(crate) struct WanTx {
    packet_budget: wan::PacketBudget,
    cutoff: BindingCutoff,
    parent: Option<SendParent>,
    media_binding: MediaBinding,
    rtx: bool,
    expires: Instant,
    deadline: Option<wan::LiveDeadline>,
    class: Class,
    sender: pulsebeam_queue::Sender<Media>,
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
            .field("media_binding", &self.media_binding)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(crate) struct SendFixture {
    links: pulsebeam_link::LinkControl,
    receiver: pulsebeam_queue::Receiver<Media>,
}

#[test]
fn only_required_repair_can_block_an_exact_fit_primary() {
    use pulsebeam_core::fabric::{FabricPacket, Header, Profile};
    let now = Instant::now();
    let expires = now + crate::fabric::MAX_AGE;
    let media_binding = MediaBinding::new(Profile::H264, 0, NonZeroU32::MIN, 0).unwrap();
    let (mut fixture, _, mut tx) = SendFixture::new(media_binding, expires);
    tx.rtx = true;
    let packet = |len| {
        FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: false,
                position: 100u32.into(),
                timestamp: 42,
            },
            &[],
            bytes::Bytes::from(vec![1; len]),
        )
        .unwrap()
    };
    assert!(!tx.enqueue_live(now, expires, Some(expires), 100, packet(1193)));
    assert!(tx.enqueue_live(now, expires, Some(expires), 100, packet(1192)));
    assert!(
        fixture
            .receiver
            .try_recv()
            .unwrap()
            .repair_deadline
            .is_none()
    );
    tx.class = Class::Protected;
    assert!(!tx.enqueue_live(now, expires, Some(expires), 100, packet(1192)));
    assert!(tx.enqueue_live(now, expires, Some(expires), 100, packet(1190)));
    assert_eq!(
        fixture.receiver.try_recv().unwrap().repair_deadline,
        Some(expires)
    );
}

#[cfg(test)]
impl SendFixture {
    pub(crate) fn new(media_binding: MediaBinding, expires: Instant) -> (Self, NetworkId, WanTx) {
        Self::with_capacity(media_binding, expires, NonZeroUsize::MIN)
    }

    pub(crate) fn with_capacity(
        media_binding: MediaBinding,
        expires: Instant,
        capacity: NonZeroUsize,
    ) -> (Self, NetworkId, WanTx) {
        let mut links = pulsebeam_link::LinkControl::new().unwrap();
        let peer = links.reserve_network_id().unwrap();
        let (sender, receiver) = pulsebeam_queue::bounded(capacity);
        let tx = WanTx {
            packet_budget: wan::PacketBudget::MAX,
            cutoff: links.reserve_wan_binding(peer).unwrap(),
            parent: None,
            media_binding,
            rtx: false,
            expires,
            deadline: None,
            class: media_class(media_binding.profile().default_service(), false),
            sender,
        };
        (Self { links, receiver }, peer, tx)
    }

    pub(crate) fn publisher(&mut self, peer: NetworkId, previous: &WanTx) -> WanTx {
        WanTx {
            parent: Some(SendParent::default()),
            cutoff: self.links.reserve_wan_binding(peer).unwrap(),
            ..previous.clone()
        }
    }

    pub(crate) fn protected(&mut self, peer: NetworkId, template: &WanTx) -> WanTx {
        WanTx {
            class: Class::Protected,
            ..self.publisher(peer, template)
        }
    }

    pub(crate) fn take(&mut self) -> Option<u64> {
        self.take_packet().map(|(position, _)| position)
    }

    pub(crate) fn take_projection(&mut self) -> Option<(u64, u64)> {
        let media = self.receiver.try_recv().ok()?;
        Some((media.packet.header().position.get(), media.position))
    }

    pub(crate) fn take_packet(&mut self) -> Option<(u64, OwnedPacket)> {
        let media = self.receiver.try_recv().ok()?;
        let MediaMode::Live = media.mode else {
            return None;
        };
        Some((media.position, media.packet))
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
        self.cutoff.is_live() && self.parent.as_ref().is_none_or(SendParent::is_live)
    }

    pub(crate) fn is_protected_base(&self) -> bool {
        self.class == Class::Protected
    }

    pub(crate) fn upstream_binding(&self) -> Option<pulsebeam_link::BindingId> {
        Some(self.parent.as_ref()?.upstream()?.cutoff.id())
    }

    pub(crate) fn request(&self, now: Instant) -> Option<Projection> {
        self.parent
            .as_ref()
            .map_or(Some(Projection::Whole), |parent| parent.request(now))
    }

    // The publication actor is the only writer. The socket owner rechecks this
    // same installation's latest accepted lease before every submission.
    pub(crate) fn apply_demand(&self, now: Instant, update: VersionedUpdate) {
        let Some(parent) = &self.parent else { return };
        let slot = &parent.0.demand;
        let mut demand = slot.load().as_deref().copied().unwrap_or_default();
        if demand.apply(now, self.expires(), update.generation, update.update) {
            slot.store(Some(demand.into()));
        }
    }

    pub(crate) fn update_demand(
        &self,
        update: crate::fabric::target_demand::VersionedUpdate,
    ) -> bool {
        let Some(gate) = &self.parent else {
            return false;
        };
        self.is_live()
            && gate
                .0
                .installed
                .get()
                .is_some_and(|(source, ordinal)| source.update_demand(*ordinal, update))
    }

    pub(crate) fn bind_publisher(&self, source: &crate::fabric::Source, ordinal: u64) -> bool {
        let Some(gate) = &self.parent else {
            return false;
        };
        self.media_binding.profile() == source.profile()
            && self.media_binding.emission() == source.emission().wire_profile().1
            && self.class == media_class(source.emission().service, self.is_protected_base())
            && self.is_live()
            && source.authorized()
            && gate.0.installed.set((source.clone(), ordinal)).is_ok()
    }

    #[cfg(test)]
    pub(crate) fn retire_publisher(&self) {
        self.cutoff.fence();
        if let Some(parent) = &self.parent {
            parent.release_publisher();
        }
    }

    pub(crate) fn cutoff(&self) -> BindingCutoff {
        self.cutoff.clone()
    }

    #[cfg(test)]
    pub(crate) fn request_refresh(&self, request: RefreshRequest, now: Instant) -> bool {
        let scope = request.scope;
        self.cutoff.id() == scope.binding
            && self.media_binding == scope.media_binding
            && self.is_live()
            && self.parent.as_ref().is_none_or(SendParent::bound)
            && now < scope.deadline.min(self.expires())
            && self
                .parent
                .as_ref()
                .is_some_and(|gate| gate.request_refresh(request))
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(crate) fn try_send(
        &self,
        now: Instant,
        deadline: Instant,
        position: u64,
        packet: OwnedPacket,
    ) -> bool {
        self.enqueue_live(now, deadline, Some(deadline), position, packet)
    }

    pub(crate) fn accepts_live(&self, now: Instant, packet: &crate::fabric::Packet) -> bool {
        self.is_live()
            && now < self.expires()
            && packet.live(now)
            && match (&self.parent, packet.parent()) {
                (None, None) => true,
                (Some(gate), input) => {
                    gate.0.installed.get().is_some()
                        && match (&gate.0.upstream, input) {
                            (None, None) => true,
                            (Some(upstream), Some(parent)) => {
                                upstream.cutoff.id() == parent.path.cutoff.id()
                                    && upstream.input.media_binding == parent.media_binding
                                    && upstream.input.ingress == parent.ingress
                            }
                            _ => false,
                        }
                }
                _ => false,
            }
    }

    pub(crate) fn send_live(&self, now: Instant, packet: &crate::fabric::Packet) -> bool {
        self.accepts_live(now, packet)
            && packet.live_deadline().is_some_and(|deadline| {
                self.enqueue_live(
                    now,
                    deadline,
                    packet.repair_deadline(),
                    packet.position,
                    packet.image.clone(),
                )
            })
    }

    fn enqueue_live(
        &self,
        now: Instant,
        deadline: Instant,
        repair_deadline: Option<Instant>,
        position: u64,
        packet: OwnedPacket,
    ) -> bool {
        let expires = self.expires();
        let deadline = deadline.min(expires);
        let header = packet.header();
        if deadline <= now
            || !self.is_live()
            || header.position.get() != position
            || header.profile != self.media_binding.profile()
            || (header.profile == pulsebeam_core::fabric::Profile::Opaque && !header.marker)
        {
            return false;
        }
        use pulsebeam_core::fabric::canonical::Repair;
        let policy = if !self.rtx {
            Repair::Disabled
        } else if self.is_protected_base() {
            Repair::Required
        } else {
            Repair::Optional
        };
        let Ok(sizes) = packet
            .dependencies()
            .and_then(|dd| self.packet_budget.admit(dd, packet.payload().len(), policy))
        else {
            return false;
        };
        let repair_deadline = repair_deadline.filter(|_| sizes.repair.is_some());
        let queued = self
            .sender
            .try_send(Media {
                scope: Scope {
                    binding: self.cutoff.id(),
                    media_binding: self.media_binding,
                    deadline,
                },
                queued_at: now,
                position,
                packet,
                mode: MediaMode::Live,
                repair_deadline: repair_deadline.map(|deadline| deadline.min(expires)),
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
        media_binding: MediaBinding,
        acknowledged: impl Into<SendAck>,
        spec: BindingSpec,
        policy: SendPolicy,
        parent: Option<SendParent>,
    ) -> Result<PendingTx, BindError> {
        let (report, receipt) = oneshot::channel();
        if spec.purpose != Purpose::Live {
            return Err(BindError::UnsupportedProfile);
        }
        let acknowledged = acknowledged.into();
        let deadline =
            (!matches!(policy, SendPolicy::Fixed)).then(|| wan::LiveDeadline::new(spec.expires));
        let protected_wire_bps = match policy {
            SendPolicy::Protected { wire_bps } => Some(wire_bps),
            _ => None,
        };
        let class = media_class(acknowledged.service, protected_wire_bps.is_some());
        let tx = WanTx {
            packet_budget: self.packet_budget,
            cutoff: cutoff.clone(),
            parent: parent.clone(),
            media_binding,
            rtx: acknowledged.rtx.is_some(),
            expires: Instant::from_std(spec.expires),
            deadline: deadline.clone(),
            class,
            sender: self.media[class].clone(),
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
            media_binding,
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
        // Active bindings are already bounded by the association. Charge the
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
            // Count an encoding once during binding overlap.
            let mut sources = std::collections::BTreeSet::new();
            let flows = self
                .routes
                .values()
                .filter(|active| active.ready() && now.into_std() < active.expires())
                .filter(|active| {
                    let Some(source) = active.parent.as_ref().and_then(SendParent::source) else {
                        return false;
                    };
                    source.emission().spatial_targets()
                        && sources.insert((
                            source.publication().publication_id(),
                            active.route.spec().authority,
                        ))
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
            crate::sim_metrics::record_routing_counter("fabric_wan_spatial_budget_published");
        }
        inbox.budget.send_replace(budget);
    }

    fn enqueue(
        &mut self,
        now: Instant,
        class: Class,
        media: Media,
        ceiling: wan::PacketBudget,
    ) -> bool {
        let Ok(dd) = media.packet.dependencies() else {
            return false;
        };
        let repair = matches!(media.mode, MediaMode::Rtx(_));
        let Ok(bytes) = ceiling.protected_len(dd, media.packet.payload().len(), repair) else {
            return false;
        };
        let routes = &self.routes;
        self.queued.push_ranked(
            class,
            media.scope.media_binding.ssrc(),
            bytes,
            media,
            |item| {
                let route = Self::current_route(routes, now, item.scope)?;
                route.priority(now, item.packet.dependencies().ok()?.selection())
            },
        )
    }

    fn stage_media(&mut self, now: Instant, ceiling: wan::PacketBudget) {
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
                if class == Class::Repair {
                    if !matches!(media.mode, MediaMode::Rtx(_))
                        || !route
                            .history
                            .as_ref()
                            .is_some_and(|sent| sent.contains_key(&media.position))
                    {
                        continue;
                    }
                } else if route.class != class {
                    continue;
                }
                if !self.enqueue(now, class, media, ceiling) && class == Class::LowDelay {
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

    fn scoped_route(routes: &BTreeMap<NonZeroU32, Active>, scope: Scope) -> Option<&Active> {
        let active = routes.get(&scope.media_binding.ssrc())?;
        (active.cutoff.id() == scope.binding
            && active.route.descriptor() == scope.media_binding
            && active.ready())
        .then_some(active)
    }

    fn route(&self, now: Instant, scope: Scope) -> Option<&Active> {
        Self::current_route(&self.routes, now, scope)
    }

    fn current_route(
        routes: &BTreeMap<NonZeroU32, Active>,
        now: Instant,
        scope: Scope,
    ) -> Option<&Active> {
        let active = Self::scoped_route(routes, scope)?;
        (now < scope.deadline && now.into_std() < active.expires()).then_some(active)
    }

    fn remember(&mut self, scope: Scope, position: u64, sent: Sent) {
        // One association-wide eviction order. Retiring a binding releases
        // its payloads immediately, even before its keys leave the FIFO.
        let label = scope.media_binding.ssrc();
        let Some(history) = self.history(label, scope.binding) else {
            return;
        };
        let std::collections::btree_map::Entry::Vacant(slot) = history.entry(position) else {
            return;
        };
        slot.insert(sent);
        self.emitted.push_back((label, scope.binding, position));
        const PAYLOADS: usize = pulsebeam_core::rtp_window::Receipts::<64>::SPAN;
        if self.emitted.len() > PAYLOADS
            && let Some((label, binding, oldest)) = self.emitted.pop_front()
            && let Some(history) = self.history(label, binding)
        {
            history.remove(&oldest);
        }
    }

    fn history(
        &mut self,
        label: NonZeroU32,
        binding: BindingId,
    ) -> Option<&mut BTreeMap<u64, Sent>> {
        self.routes
            .get_mut(&label)
            .filter(|route| route.cutoff.id() == binding)?
            .history
            .as_mut()
    }

    #[cfg(any(test, feature = "sim"))]
    pub(super) fn evict_payload(&mut self, label: NonZeroU32, binding: BindingId, position: u64) {
        if let Some(history) = self.history(label, binding) {
            history.remove(&position);
        }
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(super) fn emitted_original(
        &self,
        now: Instant,
        parent: &ParentSend,
        position: u64,
    ) -> Option<&Sent> {
        let history = self
            .routes
            .get(&parent.media_binding.ssrc())?
            .history
            .as_ref()?;
        let (&index, _) = history
            .iter()
            .find(|(_, sent)| sent.packet.header().position.get() == position)?;
        self.emitted(now, parent, index)
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(super) fn emitted(
        &self,
        now: Instant,
        parent: &ParentSend,
        position: u64,
    ) -> Option<&Sent> {
        let primary = self.routes.get(&parent.media_binding.ssrc())?;
        let sent = primary.history.as_ref()?.get(&position)?;
        self.route(
            now,
            Scope {
                binding: parent.cutoff.id(),
                media_binding: parent.media_binding,
                deadline: sent.expires,
            },
        )?;
        Some(sent)
    }

    pub(super) fn commit_funding(&mut self, funding: Funding) {
        let Funding { scope, next } = funding;
        // The submit can retire a route but cannot install or refill one.
        if let Some(active) = self.routes.get_mut(&scope.media_binding.ssrc())
            && active.cutoff.id() == scope.binding
            && active.route.descriptor() == scope.media_binding
        {
            active.protection = Some(next);
        }
    }

    pub(super) fn fence_stale(&mut self, driver: &mut wan::Driver, now: Instant, changed: bool) {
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
            if self.blocked[class].as_ref().is_some_and(|blocked| {
                self.route(now, blocked.scope)
                    .and_then(|route| route.priority(now, blocked.selection))
                    .is_none()
            }) {
                self.blocked[class] = None;
            }
        }
    }
}

impl WanHost {
    pub(super) fn dispatch_feedback(&mut self, now: Instant, requests: Vec<wan::Feedback>) {
        let Some(repair_limit) = now.checked_add(crate::fabric::MAX_REPAIR_LIFETIME) else {
            return;
        };
        for request in requests {
            let primary = match request {
                wan::Feedback::Nack(repair) => repair.primary(),
                wan::Feedback::Pli(primary) => primary,
            };
            let media_binding = primary.descriptor();
            let Some(active) = self
                .egress
                .routes
                .get_mut(&media_binding.ssrc())
                .filter(|active| active.route == primary && active.ready())
            else {
                continue;
            };
            let deadline = repair_limit.min(Instant::from_std(active.expires()));
            if now >= deadline {
                continue;
            }
            let scope = Scope {
                binding: active.cutoff.id(),
                media_binding,
                deadline,
            };
            if let wan::Feedback::Nack(request) = request {
                if active.rtx.is_none() {
                    continue;
                };
                let position = request.position();
                let Some(sent) = active
                    .history
                    .as_mut()
                    .and_then(|history| history.remove(&position))
                else {
                    continue;
                };
                let deadline = deadline.min(sent.expires);
                if now >= deadline {
                    continue;
                }
                // A downstream loss names only this hop. Consume one repair
                // opportunity, never translate a cache miss into an upstream NACK.
                let media = Media::repair(now, scope.binding, deadline, request, sent.packet);
                self.egress
                    .enqueue(now, Class::Repair, media, self.driver.packet_budget());
                continue;
            }
            let refresh = RefreshRequest {
                scope,
                downstream: active.cutoff.clone(),
            };
            if let Some(upstream) = active.upstream() {
                upstream.refresh(deadline, crate::fabric::RefreshDemand::Peer(refresh));
                continue;
            }
            if let Some(parent) = &active.parent {
                parent.request_refresh(refresh);
            }
        }
    }

    pub(super) fn install_send(&mut self, now: Instant, install: Install) {
        let Install {
            class,
            protected_wire_bps,
            cutoff,
            parent,
            media_binding,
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
        let allowed_parent = parent.as_ref().is_none_or(|gate| {
            gate.0.upstream.as_ref().is_none_or(|upstream| {
                let input = upstream.input.media_binding;
                upstream.cutoff.is_live()
                    && now.into_std() < upstream.deadline.expires()
                    && spec.expires <= upstream.deadline.expires()
                    && upstream.input.incarnation == spec.authority
                    && upstream.input.emission.service == acknowledged.service
                    && MediaBinding::new(
                        input.profile(),
                        input.forms(),
                        media_binding.ssrc(),
                        input.emission(),
                    )
                    .ok()
                        == Some(media_binding)
            })
        });
        if spec.direction != Direction::Send
            || media_binding != acknowledged.media_binding
            || !allowed_parent
            || !cutoff.is_live()
            || report.is_closed()
            || self.egress.routes.contains_key(&media_binding.ssrc())
        {
            cutoff.fence();
            let _ = report.send(Err(Error::Binding));
            return;
        }
        let protection = if let Some(wire_bps) = protected_wire_bps {
            if !media_binding.profile().is_video() {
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
                u32::try_from(self.driver.packet_budget().bytes()),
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
        let route = match self.driver.stage(
            now.into_std(),
            self.binding(),
            spec,
            media_binding,
            deadline.clone(),
        ) {
            Ok(route) => route,
            Err(error) => {
                cutoff.fence();
                let _ = report.send(Err(error.into()));
                return;
            }
        };
        let rtx = match self.driver.activate(
            now.into_std(),
            route,
            acknowledged.media_binding,
            spec,
            acknowledged.rtx,
        ) {
            Ok(stream) => stream.map(|stream| ActiveRtx { stream }),
            Err(error) => {
                self.driver.retire(route);
                cutoff.fence();
                let _ = report.send(Err(error.into()));
                return;
            }
        };
        self.egress.routes.insert(
            media_binding.ssrc(),
            Active {
                class,
                route,
                protection,
                deadline,
                cutoff,
                parent,
                history: rtx.is_some().then(BTreeMap::new),
                rtx,
            },
        );
        if report.send(Ok(())).is_err() {
            self.egress.routes.remove(&media_binding.ssrc());
            self.driver.retire(route);
        }
    }

    /// Owner-local status check for one exact directed send binding and a
    /// complete protected UDP payload length. Funding is not path or media
    /// activity, nor a reservation against later sends.
    pub(crate) fn protection_funding(
        &self,
        now: Instant,
        binding: BindingId,
        media_binding: MediaBinding,
        deadline: Instant,
        protected_udp_bytes: usize,
    ) -> Option<Funding> {
        let scope = Scope {
            binding,
            media_binding,
            deadline,
        };
        let active = Egress::scoped_route(&self.egress.routes, scope)?;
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
        self.egress.stage_media(now, self.driver.packet_budget());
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
                selection,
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
                let Ok(dd) = media.packet.dependencies() else {
                    continue;
                };
                let selection = dd.selection();
                if route.priority(now, selection).is_none() {
                    continue;
                }
                let ticket = route.route;
                let prepared = match media.mode {
                    MediaMode::Live => self.prepare(now, ticket, &media.packet),
                    MediaMode::Rtx(request) => {
                        if request.primary() != ticket || request.position() != media.position {
                            continue;
                        }
                        let Some(rtx) = self
                            .egress
                            .routes
                            .get_mut(&media.scope.media_binding.ssrc())
                            .and_then(|route| route.rtx.as_mut())
                        else {
                            continue;
                        };
                        self.driver
                            .prepare_repair(
                                now.into_std(),
                                rtx.stream,
                                *request,
                                media.scope.deadline.into_std(),
                                &media.packet,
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
                    selection,
                    scope: media.scope,
                    queued_at: media.queued_at,
                    prepared,
                    primary: media.repair_deadline.map(|expires| Sent {
                        packet: media.packet,
                        expires,
                    }),
                    wait: Wait::Writable,
                }
            };
            let Some(active) = self.egress.route(now, scope) else {
                continue;
            };
            if active.priority(now, selection).is_none()
                || prepared.wire_len() > self.driver.packet_budget().bytes()
            {
                continue;
            }
            let funding = if active.protection.is_some() {
                let Some(funding) = self.protection_funding(
                    now,
                    scope.binding,
                    scope.media_binding,
                    scope.deadline,
                    prepared.wire_len(),
                ) else {
                    metrics::counter!("fabric_wan_protected_envelope_dropped").increment(1);
                    continue;
                };
                Some(funding)
            } else {
                None
            };
            let reserve = if Class::PRIORITY
                .into_iter()
                .any(|priority| priority_live[priority] && priority.precedes(class))
            {
                self.driver.packet_budget().bytes()
            } else {
                0
            };
            let (prepared, wait) = match self.submit(now, prepared, reserve) {
                Submission::Retry(prepared) => (prepared, Wait::Writable),
                Submission::Deferred { prepared, deadline } => {
                    if class == Class::LowDelay {
                        opus_egress_event("fabric_wan_opus_deferred");
                    }
                    (prepared, Wait::Congestion(deadline))
                }
                Submission::Accepted { bytes, index } => {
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
                    if let (Some(sent), Some(position)) = (primary, index) {
                        #[cfg(feature = "sim")]
                        let parent = sent.packet.header().position.get();
                        self.egress.remember(scope, position, sent);
                        #[cfg(feature = "sim")]
                        if crate::sim_metrics::evict_wan_payload(
                            (self.socket.local_addr().ip(), self.binding().peer.ip()),
                            position,
                            parent,
                        ) {
                            self.egress.evict_payload(
                                scope.media_binding.ssrc(),
                                scope.binding,
                                position,
                            );
                        }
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
                selection,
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
