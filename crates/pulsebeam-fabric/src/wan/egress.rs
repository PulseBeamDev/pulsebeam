use std::{
    collections::BTreeMap,
    fmt,
    num::{NonZeroU32, NonZeroU64},
    task::Poll,
};

use pulsebeam_core::fabric::wan::{OmissionRun, Window};
use pulsebeam_link::{
    BindingCutoff, BindingId,
    wan::{self, Driver, Purpose, Staged, Submission, WindowSpec},
};
use pulsebeam_runtime::{net::UdpSocket, sync::oneshot, time::Instant};

use super::{
    OwnedPacket, WarmFence,
    codec::{FabricWanCodec, prepare_projected},
    protection::Envelope,
    schedule::{Class, Lanes, PACKETS_PER_FLOW, Schedule},
};

const BUDGET: usize = 32;

pub struct MediaSenders {
    lanes: Lanes<pulsebeam_queue::Sender<Media>>,
    observe: Observer,
}

type Observer = Option<fn(&'static str)>;
pub struct MediaInbox {
    lanes: Lanes<pulsebeam_queue::Receiver<Media>>,
    budget: pulsebeam_runtime::sync::watch::Sender<Option<VideoBudget>>,
    observe: Observer,
}

#[derive(Clone, Copy)]
pub struct VideoBudget {
    pub share_bps: u32,
    pub expires: Instant,
}

pub type BudgetReader = pulsebeam_runtime::sync::watch::Receiver<Option<VideoBudget>>;

pub fn media_channels(observe: Observer) -> (MediaSenders, MediaInbox, BudgetReader) {
    let [
        (audio, audio_rx),
        (protected, protected_rx),
        (live, live_rx),
        (repair, repair_rx),
    ] = Class::ALL.map(|class| pulsebeam_queue::bounded(class.capacity()));
    let (budget, watch) = pulsebeam_runtime::sync::watch::channel(None);
    (
        MediaSenders {
            lanes: Lanes([audio, protected, live, repair]),
            observe,
        },
        MediaInbox {
            lanes: Lanes([audio_rx, protected_rx, live_rx, repair_rx]),
            budget,
            observe,
        },
        watch,
    )
}

fn media_class(window: Window, purpose: Purpose, protected: bool) -> Class {
    match purpose {
        Purpose::Repair { .. } => Class::Repair,
        Purpose::Live if window.profile() == pulsebeam_core::fabric::Profile::Opus => Class::Audio,
        Purpose::Live if protected => Class::Protected,
        Purpose::Live => Class::Live,
    }
}

#[derive(Default)]
pub struct Egress {
    pub inbox: Option<MediaInbox>,
    pub protected_egress_bps: Option<NonZeroU64>,
    routes: BTreeMap<NonZeroU32, Active>,
    queued: Schedule<Media>,
    blocked: Lanes<Option<Blocked>>,
    departures: Departures,
    budget_at: Option<Instant>,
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
    route: Staged<Window>,
    protection: Option<Envelope>,
    deadline: Option<wan::LiveDeadline>,
    cutoff: BindingCutoff,
    parent: Option<ParentGate>,
}

impl Active {
    fn class(&self) -> Class {
        media_class(
            self.route.descriptor(),
            self.route.spec().purpose,
            self.protection.is_some(),
        )
    }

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
}

impl Drop for Active {
    fn drop(&mut self) {
        self.cutoff.fence();
    }
}

#[derive(Clone, Copy)]
struct Scope {
    binding: BindingId,
    window: Window,
    deadline: Instant,
}

pub struct Funding {
    scope: Scope,
    next: Envelope,
}

pub struct Media {
    scope: Scope,
    queued_at: Instant,
    position: u64,
    packet: OwnedPacket,
    omitted: Option<OmissionRun>,
}

struct Blocked {
    scope: Scope,
    queued_at: Instant,
    prepared: wan::Prepared,
    wait: Wait,
}

enum Wait {
    Writable,
    Congestion(Option<std::time::Instant>),
}

#[derive(Clone)]
pub struct ParentSend {
    pub cutoff: BindingCutoff,
    pub window: Window,
}

#[derive(Clone)]
pub enum SendParent {
    Transit {
        cutoff: BindingCutoff,
        window: Window,
    },
    Repair(ParentSend),
    Warm(WarmFence),
}

#[derive(Clone)]
enum ParentGate {
    Local(BindingCutoff),
    Warm(WarmFence),
}

impl ParentGate {
    fn is_live(&self) -> bool {
        match self {
            Self::Local(cutoff) => cutoff.is_live(),
            Self::Warm(fence) => fence.is_live(),
        }
    }

    fn limit(&self, expires: std::time::Instant) -> std::time::Instant {
        match self {
            Self::Local(_) => expires,
            Self::Warm(fence) => expires.min(fence.expires()),
        }
    }
}

impl SendParent {
    fn gate(&self) -> ParentGate {
        match self {
            Self::Transit { cutoff, .. } => ParentGate::Local(cutoff.clone()),
            Self::Repair(parent) => ParentGate::Local(parent.cutoff.clone()),
            Self::Warm(fence) => ParentGate::Warm(fence.clone()),
        }
    }
}

pub enum SendPolicy {
    Fixed,
    Renewable,
    Protected { wire_bps: NonZeroU64 },
}

pub struct Install {
    protected_wire_bps: Option<NonZeroU64>,
    cutoff: BindingCutoff,
    parent: Option<SendParent>,
    window: Window,
    acknowledged: Window,
    spec: WindowSpec,
    deadline: Option<wan::LiveDeadline>,
    report: oneshot::Sender<bool>,
}

#[derive(Clone)]
pub struct WanTx {
    cutoff: BindingCutoff,
    parent: Option<ParentGate>,
    window: Window,
    purpose: Purpose,
    expires: Instant,
    deadline: Option<wan::LiveDeadline>,
    class: Class,
    sender: pulsebeam_queue::Sender<Media>,
    observe: Observer,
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

impl WanTx {
    pub fn fixed_live(
        cutoff: BindingCutoff,
        window: Window,
        expires: Instant,
        sender: pulsebeam_queue::Sender<Media>,
    ) -> Self {
        Self {
            cutoff,
            parent: None,
            window,
            purpose: Purpose::Live,
            expires,
            deadline: None,
            class: media_class(window, Purpose::Live, false),
            sender,
            observe: None,
        }
    }
}

impl Media {
    pub fn identity(&self) -> (u64, Option<OmissionRun>) {
        (self.position, self.omitted)
    }
}

impl WanTx {
    pub fn expires(&self) -> Instant {
        let own = self.deadline.as_ref().map_or(self.expires, |deadline| {
            Instant::from_std(deadline.expires())
        });
        self.parent.as_ref().map_or(own, |parent| {
            Instant::from_std(parent.limit(own.into_std()))
        })
    }

    pub fn renew(&self, now: Instant, expires: Instant) -> bool {
        self.is_live()
            && now < self.expires()
            && self
                .deadline
                .as_ref()
                .is_some_and(|deadline| deadline.renew(now.into_std(), expires.into_std()))
    }

    pub fn is_live(&self) -> bool {
        self.cutoff.is_live() && self.parent.as_ref().is_none_or(ParentGate::is_live)
    }

    pub fn has_warm_parent(&self, exact: &WarmFence) -> bool {
        self.is_protected_base()
            && self.is_live()
            && matches!(&self.parent, Some(ParentGate::Warm(fence)) if fence.matches(exact))
    }

    pub fn is_protected_base(&self) -> bool {
        self.class == Class::Protected
    }

    pub fn cutoff(&self) -> BindingCutoff {
        self.cutoff.clone()
    }

    pub fn covers(&self, position: u64) -> bool {
        match self.purpose {
            Purpose::Live => self.window.contains(position),
            Purpose::Repair { position: expected } => position == expected,
        }
    }

    pub fn accommodates_omission<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        &self,
        position: u64,
        packet: &pulsebeam_core::fabric::FabricPacket<P, E>,
        run: OmissionRun,
    ) -> bool {
        self.purpose == Purpose::Live && self.window.accommodates_omission(position, packet, run)
    }

    pub fn try_send(
        &self,
        now: Instant,
        deadline: Instant,
        position: u64,
        packet: OwnedPacket,
    ) -> bool {
        self.try_send_projected(now, deadline, position, packet, None)
    }

    pub fn try_send_projected(
        &self,
        now: Instant,
        deadline: Instant,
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
                omitted,
            })
            .is_ok();
        if self.class == Class::Audio {
            opus_egress_event(
                self.observe,
                if queued {
                    "fabric_wan_opus_intake"
                } else {
                    "fabric_wan_opus_intake_full"
                },
            );
        }
        queued
    }
}

impl super::relay::Output for WanTx {
    fn expires(&self) -> Instant {
        self.expires()
    }

    fn is_live(&self) -> bool {
        self.is_live()
    }

    fn covers(&self, position: u64) -> bool {
        self.covers(position)
    }

    fn accommodates_omission(
        &self,
        position: u64,
        packet: &super::live::PacketView<'_>,
        run: OmissionRun,
    ) -> bool {
        self.accommodates_omission(position, packet, run)
    }

    fn send_projected(
        &self,
        now: Instant,
        deadline: Instant,
        position: u64,
        packet: OwnedPacket,
        omitted: Option<OmissionRun>,
    ) -> bool {
        self.try_send_projected(now, deadline, position, packet, omitted)
    }
}

fn opus_egress_event(observe: Observer, event: &'static str) {
    metrics::counter!(event).increment(1);
    notify(observe, event);
}

fn notify(observe: Observer, event: &'static str) {
    if let Some(observe) = observe {
        observe(event);
    }
}

pub struct PendingTx {
    tx: Option<WanTx>,
    receipt: oneshot::Receiver<bool>,
}

impl PendingTx {
    pub fn poll(&mut self) -> Poll<Option<WanTx>> {
        if self.tx.is_none() {
            return Poll::Ready(None);
        }
        match self.receipt.try_recv() {
            Ok(true) => Poll::Ready(self.tx.take().filter(|tx| {
                let live = tx.is_live();
                if !live {
                    tx.cutoff.fence();
                }
                live
            })),
            Ok(false) => {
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

impl MediaSenders {
    /// The caller authenticates the peer ACK and scopes it to its own exact
    /// route authority. The socket owner supplies a second, path-local gate.
    pub fn request(
        &self,
        cutoff: BindingCutoff,
        window: Window,
        acknowledged: Window,
        spec: WindowSpec,
        policy: SendPolicy,
        parent: Option<SendParent>,
    ) -> (Install, PendingTx) {
        let (report, receipt) = oneshot::channel();
        let deadline =
            (!matches!(policy, SendPolicy::Fixed)).then(|| wan::LiveDeadline::new(spec.expires));
        let protected_wire_bps = match policy {
            SendPolicy::Protected { wire_bps } => Some(wire_bps),
            _ => None,
        };
        let class = media_class(window, spec.purpose, protected_wire_bps.is_some());
        let tx = WanTx {
            cutoff: cutoff.clone(),
            parent: parent.as_ref().map(SendParent::gate),
            window,
            purpose: spec.purpose,
            expires: Instant::from_std(spec.expires),
            deadline: deadline.clone(),
            class,
            sender: self.lanes[class].clone(),
            observe: self.observe,
        };
        let pending = PendingTx {
            tx: Some(tx),
            receipt,
        };
        let install = Install {
            protected_wire_bps,
            cutoff,
            parent,
            window,
            acknowledged,
            spec,
            deadline,
            report,
        };
        (install, pending)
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

    pub async fn readable(&mut self) {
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
            lanes: Lanes([audio, protected, live, repair]),
            ..
        }) = &mut self.inbox
        {
            pulsebeam_runtime::select! {
                _ = ready(audio) => {},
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
        if self.budget_at.is_some_and(|after| now < after) {
            return;
        }
        self.budget_at = now.checked_add(std::time::Duration::from_millis(100));
        let budget = snapshot().and_then(|snapshot| {
            let flows = self
                .routes
                .values()
                .filter(|active| {
                    active.is_live()
                        && now.into_std() < active.expires()
                        && active.route.spec().purpose == Purpose::Live
                        && active.route.descriptor().profile()
                            == pulsebeam_core::fabric::Profile::Vp9
                })
                .count();
            let share = (snapshot.payload_bps / 100)
                .saturating_mul(85)
                .checked_div(u64::try_from(flows).ok()?)?;
            Some(VideoBudget {
                share_bps: u32::try_from(share).unwrap_or(u32::MAX),
                expires: Instant::from_std(snapshot.valid_until),
            })
        });
        if budget.as_ref().is_some_and(|budget| budget.expires > now) {
            notify(inbox.observe, "fabric_wan_vp9_budget_published");
        }
        inbox.budget.send_replace(budget);
    }

    fn stage_media(&mut self, now: Instant, observe: Observer) {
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
                    if class == Class::Audio {
                        opus_egress_event(observe, "fabric_wan_opus_intake_stale");
                    }
                    continue;
                };
                if route.class() != class {
                    continue;
                }
                let window = media.scope.window;
                let Ok(cost) = Window::protected_len(&media.packet, media.omitted) else {
                    continue;
                };
                if !self.queued.push(class, window.ssrc(), cost, media) && class == Class::Audio {
                    opus_egress_event(observe, "fabric_wan_opus_schedule_full");
                }
            }
        }
    }

    pub fn socket_write_blocked(&self) -> bool {
        Class::ALL.into_iter().any(|class| {
            self.priority_allows(class)
                && self.blocked[class]
                    .as_ref()
                    .is_some_and(|blocked| matches!(blocked.wait, Wait::Writable))
        })
    }

    pub fn next_deadline(&self) -> Option<std::time::Instant> {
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
            && active.is_live())
        .then_some(active)
    }

    fn route(&self, now: Instant, scope: Scope) -> Option<&Active> {
        let active = self.scoped_route(scope)?;
        (now < scope.deadline && now.into_std() < active.expires()).then_some(active)
    }

    pub fn commit_funding(&mut self, funding: Funding) {
        let Funding { scope, next } = funding;
        // The submit can retire a route but cannot install or refill one.
        if let Some(active) = self.routes.get_mut(&scope.window.ssrc())
            && active.cutoff.id() == scope.binding
            && active.route.descriptor() == scope.window
        {
            active.protection = Some(next);
        }
    }

    pub fn fence_stale(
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
            self.budget_at = None;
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

impl Egress {
    pub fn install_send(
        &mut self,
        now: Instant,
        origin: Instant,
        driver: &mut Driver<FabricWanCodec, Window>,
        install: Install,
    ) {
        let Install {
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
            .routes
            .values()
            .any(|route| route.cutoff.id() == cutoff.id())
        {
            let _ = report.send(false);
            return;
        }
        let allowed_parent = match (spec.purpose, &parent) {
            (Purpose::Live, None) => true,
            (
                Purpose::Live,
                Some(SendParent::Transit {
                    cutoff,
                    window: input,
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
            (Purpose::Live, Some(SendParent::Warm(fence))) => {
                protected_wire_bps.is_some()
                    && fence.is_live()
                    && now.into_std() < fence.expires()
                    && spec.expires <= fence.expires()
                    && spec.authority == fence.authority()
                    && Window::new(
                        fence.window().profile(),
                        fence.window().start(),
                        fence.window().forms(),
                        window.ssrc(),
                        fence.window().emission(),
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
                self.route(now, scope).is_some_and(|route| {
                    let live = route.route.spec();
                    live.purpose == Purpose::Live
                        && live.authority == spec.authority
                        && spec.expires <= route.expires()
                        && parent.window.repair_window(position, window.ssrc()).ok() == Some(window)
                })
            }
            _ => false,
        };
        if spec.direction != wan::Direction::Send
            || window != acknowledged
            || !allowed_parent
            || !cutoff.is_live()
            || report.is_closed()
            || self.routes.contains_key(&window.ssrc())
        {
            cutoff.fence();
            let _ = report.send(false);
            return;
        }
        let protection = if let Some(wire_bps) = protected_wire_bps {
            if spec.purpose != Purpose::Live || !window.profile().is_video() {
                cutoff.fence();
                let _ = report.send(false);
                return;
            }
            if !self.admits_protected(now, wire_bps) {
                cutoff.fence();
                let _ = report.send(false);
                return;
            }
            let (Ok(max_datagram), Ok(packets)) = (
                u32::try_from(wan::MAX_DATAGRAM_BYTES),
                u32::try_from(PACKETS_PER_FLOW),
            ) else {
                cutoff.fence();
                let _ = report.send(false);
                return;
            };
            Some(Envelope::new(
                wire_bps.get(),
                now.saturating_duration_since(origin).as_nanos(),
                max_datagram,
                packets,
            ))
        } else {
            None
        };
        let Ok(route) = driver.stage_with_deadline(
            now.into_std(),
            driver.binding(),
            spec,
            window,
            deadline.clone(),
        ) else {
            cutoff.fence();
            let _ = report.send(false);
            return;
        };
        let live = driver
            .activate(now.into_std(), route, acknowledged, spec)
            .is_ok();
        if report.send(live).is_ok() && live {
            self.routes.insert(
                window.ssrc(),
                Active {
                    route,
                    protection,
                    deadline,
                    cutoff,
                    parent: parent.as_ref().map(SendParent::gate),
                },
            );
        } else {
            cutoff.fence();
            driver.retire(route);
        }
    }

    /// Owner-local status check for one exact directed send window and a
    /// complete protected UDP payload length. Funding is not path or media
    /// activity, nor a reservation against later sends.
    pub fn protection_funding(
        &self,
        now: Instant,
        origin: Instant,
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
        let active = self.scoped_route(scope)?;
        let deadline = deadline.min(Instant::from_std(active.expires()));
        let next = active.protection.as_ref()?.funding(
            now.checked_duration_since(origin)?.as_nanos(),
            deadline.checked_duration_since(origin)?.as_nanos(),
            u32::try_from(protected_udp_bytes).ok()?,
        )?;
        Some(Funding { scope, next })
    }

    pub fn drain_media(
        &mut self,
        now: Instant,
        origin: Instant,
        driver: &mut Driver<FabricWanCodec, Window>,
        socket: &mut UdpSocket,
    ) {
        let observe = self.inbox.as_ref().and_then(|inbox| inbox.observe);
        let lease = driver.lease(now.into_std());
        self.publish_budget(now, || driver.send_budget(now.into_std()));
        self.departures
            .report(now, || driver.send_budget(now.into_std()));
        self.stage_media(now, observe);
        let priority_live =
            self.routes
                .values()
                .fold(Lanes::<bool>::default(), |mut live, active| {
                    let class = active.class();
                    if Class::PRIORITY.contains(&class)
                        && active.is_live()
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
            let allowed = Lanes(Class::ALL.map(|class| self.priority_allows(class)));
            let Some(class) = self.queued.pick(|class, queued| {
                allowed[class] && !deferred[class] && self.blocked[class].as_ref().map_or(queued, |blocked| {
                    !matches!(blocked.wait, Wait::Congestion(Some(deadline)) if now.into_std() < deadline)
                        || now >= blocked.scope.deadline
                })
            }) else { break };
            let Blocked {
                scope,
                queued_at,
                prepared,
                ..
            } = if let Some(blocked) = self.blocked[class].take() {
                blocked
            } else {
                let Some(media) = self.queued.pop(class) else {
                    break;
                };
                let Some(route) = self.route(now, media.scope) else {
                    continue;
                };
                let Ok(prepared) = prepare_projected(
                    driver,
                    now,
                    route.route,
                    media.position,
                    &media.packet,
                    media.omitted,
                ) else {
                    continue;
                };
                Blocked {
                    scope: media.scope,
                    queued_at: media.queued_at,
                    prepared,
                    wait: Wait::Writable,
                }
            };
            let funding = if class == Class::Protected {
                let Some(funding) = self.protection_funding(
                    now,
                    origin,
                    scope.binding,
                    scope.window,
                    scope.deadline,
                    prepared.wire_len(),
                ) else {
                    if self.route(now, scope).is_some() {
                        metrics::counter!("fabric_wan_protected_envelope_dropped").increment(1);
                    }
                    continue;
                };
                Some(funding)
            } else {
                if self.route(now, scope).is_none() {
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
            let outcome = super::socket::submit(driver, socket, now.into_std(), prepared, reserve);
            let changed = lease.is_some() && lease != driver.lease(now.into_std());
            if changed {
                self.fence_stale(driver, now, true);
            }
            let (prepared, wait) = match outcome {
                Submission::Retry(prepared) => (prepared, Wait::Writable),
                Submission::Deferred { prepared, deadline } => {
                    if class == Class::Audio {
                        opus_egress_event(observe, "fabric_wan_opus_deferred");
                    }
                    (prepared, Wait::Congestion(deadline))
                }
                Submission::Accepted { bytes } => {
                    if class == Class::Protected {
                        notify(observe, "fabric_wan_protected_sent");
                    }
                    if let Some(funding) = funding {
                        self.commit_funding(funding);
                    }
                    if class == Class::Audio {
                        opus_egress_event(observe, "fabric_wan_opus_sent");
                    }
                    self.departures.accepted(now, queued_at, bytes);
                    if changed {
                        break;
                    }
                    continue;
                }
                Submission::Dropped(outcome) => {
                    if outcome == wan::Dropped::Uncertain
                        && let Some(funding) = funding
                    {
                        self.commit_funding(funding);
                    }
                    if class == Class::Audio {
                        opus_egress_event(observe, "fabric_wan_opus_transport_dropped");
                    }
                    if changed {
                        break;
                    }
                    continue;
                }
            };
            if changed {
                break;
            }
            self.blocked[class] = Some(Blocked {
                scope,
                queued_at,
                prepared,
                wait,
            });
            deferred[class] = true;
        }
    }
}
