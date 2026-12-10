//! In-process Fabric. Only the driver owns source history and the match graph.

use std::{
    collections::BTreeMap,
    future::Future,
    io,
    num::{NonZeroU64, NonZeroUsize},
    ops::Bound::{Excluded, Included},
    pin::pin,
    task::{Context, Poll, Waker},
};

#[allow(
    clippy::disallowed_types,
    reason = "exact cutoff capabilities and immutable fanout images"
)]
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use pulsebeam_core::{
    dd::evidence::{FrameProof, Qualified},
    fabric::Profile,
};
use pulsebeam_queue::{Receiver, Sender, TrySendError};
use pulsebeam_runtime::{
    rt::{ManagedIo, Service},
    time::Instant,
};

use crate::{
    entity::{ConnectionId, PublicationKey},
    route::fabric::{
        local::{MAX_AGE, MAX_BRANCHES, SharedImage},
        subscriber::Subscriber as Grant,
    },
};

mod history;
use history::History;

const INGRESS_RING: NonZeroUsize = ring_for(256, 1);
const PUBLICATION_RING: NonZeroUsize = ring_for(32, 2);
const LIFECYCLE_RING: NonZeroUsize = ring_for(128, 1);
// The RTC edge can hold one packet outside the inbox for deferred admission.
const SINK_RING: NonZeroUsize = ring_for(32, 2);

#[allow(
    clippy::unwrap_used,
    reason = "ring budgets are validated at compile time"
)]
const fn ring_for(budget: usize, reserved: usize) -> NonZeroUsize {
    NonZeroUsize::new(budget.saturating_sub(reserved)).unwrap()
}

const LIFECYCLE_BATCH: usize = 32;
const INGRESS_BATCH: usize = 8;
const FANOUT_BATCH: usize = 16;
const SWEEP_BATCH: usize = 8;

type SourceKey = NonZeroU64;

#[allow(
    clippy::disallowed_types,
    reason = "one shared lifecycle identity for this driver"
)]
pub(crate) fn channel() -> (Control, Driver) {
    let (ingress, packets) = pulsebeam_queue::bounded(INGRESS_RING);
    let (lifecycle, changes) = pulsebeam_queue::bounded(LIFECYCLE_RING);
    let fabric = Arc::new(Fabric::default());
    let lifecycle = Arc::new(LifecycleSender {
        fabric: fabric.clone(),
        queue: lifecycle,
        dirty: Arc::new(AtomicBool::new(false)),
        scope: None,
    });
    (
        Control {
            ingress,
            lifecycle: lifecycle.clone(),
            launcher: None,
            #[cfg(test)]
            test_launch: None,
        },
        Driver {
            fabric,
            packets,
            changes,
            sources: BTreeMap::new(),
            sweep: None,
            fanout: None,
            scope: None,
            dirty: lifecycle.dirty.clone(),
        },
    )
}

#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "shutdown and sweep are independent flags; identity allocation is lifecycle-only"
)]
struct Fabric {
    closed: AtomicBool,
    next: AtomicU64,
}

impl Fabric {
    fn allocate(&self) -> Option<NonZeroU64> {
        let previous = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()?;
        NonZeroU64::new(previous.saturating_add(1))
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "a one-way cutoff for one exact owner"
)]
struct Gate {
    fabric: Arc<Fabric>,
    closed: AtomicBool,
}

impl Gate {
    #[allow(clippy::disallowed_types, reason = "one one-way fence per owner")]
    fn new(fabric: Arc<Fabric>) -> Self {
        Self {
            fabric,
            closed: AtomicBool::new(false),
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    fn is_live(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.fabric.closed.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "cloneable lifecycle capability, not used in fanout"
)]
pub(crate) struct Control {
    ingress: Sender<Ingress>,
    launcher: Option<pulsebeam_runtime::rt::ServiceLauncher>,
    #[cfg(test)]
    test_launch: Option<Sender<Driver>>,
    lifecycle: Arc<LifecycleSender>,
}

impl Control {
    pub(crate) fn with_launcher(
        mut self,
        launcher: pulsebeam_runtime::rt::ServiceLauncher,
    ) -> Self {
        self.launcher = Some(launcher);
        self
    }

    #[cfg(test)]
    pub(crate) fn capture_publication_actor(&mut self) -> Receiver<Driver> {
        let (tx, rx) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        self.test_launch = Some(tx);
        rx
    }

    #[allow(
        clippy::disallowed_types,
        reason = "one exclusive service lifetime per admitted source"
    )]
    pub(crate) fn publication_actor(
        &self,
        publication: PublicationKey,
    ) -> Option<PublicationActor> {
        let (ingress, packets) = pulsebeam_queue::bounded(PUBLICATION_RING);
        let (queue, changes) = pulsebeam_queue::bounded(LIFECYCLE_RING);
        let fabric = &self.lifecycle.fabric;
        let scope = Arc::new(Gate::new(fabric.clone()));
        let lifecycle = Arc::new(LifecycleSender {
            fabric: fabric.clone(),
            queue,
            dirty: Arc::new(AtomicBool::new(false)),
            scope: Some(scope.clone()),
        });
        let actor = PublicationActor {
            publication,
            ingress,
            lifecycle,
        };
        let driver = Driver {
            fabric: fabric.clone(),
            packets,
            changes,
            sources: BTreeMap::new(),
            sweep: None,
            fanout: None,
            scope: Some(scope),
            dirty: actor.lifecycle.dirty.clone(),
        };
        #[cfg(test)]
        if let Some(queue) = &self.test_launch {
            queue.try_send(driver).ok()?;
            return Some(actor);
        }
        self.launcher.as_ref()?.try_launch(driver).ok()?;
        Some(actor)
    }

    pub(crate) fn supports_publication_actors(&self) -> bool {
        #[cfg(test)]
        return self.launcher.is_some() || self.test_launch.is_some();
        #[cfg(not(test))]
        true
    }

    pub(crate) fn publisher(
        &self,
        publication: PublicationKey,
        profile: Profile,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        refresh: Option<RefreshSignal>,
    ) -> Option<Publisher> {
        if profile == Profile::Data {
            return None;
        }
        self.create_publisher(publication, SourceFormat::Rtp(profile), expiry, refresh)
    }

    pub(crate) fn data_publisher(
        &self,
        publication: PublicationKey,
        incarnation: NonZeroU64,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
    ) -> Option<Publisher> {
        self.create_publisher(publication, SourceFormat::Data(incarnation), expiry, None)
    }

    #[allow(
        clippy::disallowed_types,
        reason = "allocates the exact source identity"
    )]
    fn create_publisher(
        &self,
        publication: PublicationKey,
        format: SourceFormat,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        refresh: Option<RefreshSignal>,
    ) -> Option<Publisher> {
        Self::create_publisher_on(
            publication,
            format,
            expiry,
            refresh,
            self.ingress.clone(),
            self.lifecycle.clone(),
        )
    }

    #[allow(
        clippy::disallowed_types,
        reason = "creates the scoped origin and queue capabilities"
    )]
    fn create_publisher_on(
        publication: PublicationKey,
        format: SourceFormat,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        refresh: Option<RefreshSignal>,
        ingress: Sender<Ingress>,
        lifecycle: Arc<LifecycleSender>,
    ) -> Option<Publisher> {
        let fabric = &lifecycle.fabric;
        if fabric.closed.load(Ordering::Acquire) {
            return None;
        }
        Some(Publisher {
            source: Source(Arc::new(Origin {
                key: fabric.allocate()?,
                publication,
                format,
                expiry,
                refresh,
                gate: Gate::new(fabric.clone()),
                scope: lifecycle.scope.clone(),
                lifecycle: Arc::downgrade(&lifecycle),
            })),
            ingress,
            lifecycle,
        })
    }

    #[allow(clippy::disallowed_types, reason = "allocates the exact sink identity")]
    pub(crate) fn subscriber(
        &self,
        connection: ConnectionId,
        install_wake: Option<Waker>,
    ) -> (Sink, Subscriber) {
        let (out, inbox) = pulsebeam_queue::bounded(SINK_RING);
        let sink = Sink {
            connection,
            install_wake,
            gate: Arc::new(Gate::new(self.lifecycle.fabric.clone())),
            out,
        };
        if !sink.is_live() {
            sink.out.close();
        }
        (
            sink.clone(),
            Subscriber {
                sink,
                inbox,
                lifecycle: self.lifecycle.clone(),
            },
        )
    }

    /// Control resolves the grant to these exact capabilities. `None` refuses
    /// lifecycle admission; the driver resolves admitted requests, including
    /// duplicate, stale and over-limit refusal.
    #[allow(
        clippy::disallowed_types,
        reason = "one shared cutoff for the exact install"
    )]
    pub(crate) fn try_install(&self, source: &Source, sink: &Sink, grant: Grant) -> Option<Match> {
        let fabric = &self.lifecycle.fabric;
        if !Arc::ptr_eq(fabric, &source.0.gate.fabric)
            || !Arc::ptr_eq(fabric, &sink.gate.fabric)
            || source.0.publication != grant.publication()
            || sink.connection != grant.connection()
            || !source.is_live()
            || !sink.is_live()
            || !grant.is_live()
        {
            return None;
        }
        let lifecycle = source.0.lifecycle.upgrade()?;
        let authority = Match(Arc::new(Authority {
            id: fabric.allocate()?,
            source: source.clone(),
            sink: sink.gate.clone(),
            grant,
            state: AtomicU8::new(InstallState::Pending as u8),
            install_wake: sink.install_wake.clone(),
            lifecycle: Arc::downgrade(&lifecycle),
        }));
        lifecycle
            .queue
            .try_send(Change::Install {
                authority: authority.clone(),
                out: sink.out.clone(),
            })
            .ok()?;
        Some(authority)
    }
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "immutable exact identity and its owner's cutoff"
)]
pub(crate) struct Source(Arc<Origin>);

struct Origin {
    key: SourceKey,
    publication: PublicationKey,
    format: SourceFormat,
    expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
    refresh: Option<RefreshSignal>,
    gate: Gate,
    #[allow(
        clippy::disallowed_types,
        reason = "read-only publication cutoff on the packet path"
    )]
    scope: Option<Arc<Gate>>,
    lifecycle: Weak<LifecycleSender>,
}

enum SourceFormat {
    Rtp(Profile),
    Data(NonZeroU64),
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Source").field(&self.0.key).finish()
    }
}

impl Source {
    pub(crate) fn profile(&self) -> Profile {
        match self.0.format {
            SourceFormat::Rtp(profile) => profile,
            SourceFormat::Data(_) => Profile::Data,
        }
    }

    pub(crate) fn data_incarnation(&self) -> Option<NonZeroU64> {
        match self.0.format {
            SourceFormat::Rtp(_) => None,
            SourceFormat::Data(incarnation) => Some(incarnation),
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.gate.is_live() && self.0.scope.as_ref().is_none_or(|scope| scope.is_live())
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "owns all encoding lanes of one publication service"
)]
pub(crate) struct PublicationActor {
    publication: PublicationKey,
    ingress: Sender<Ingress>,
    lifecycle: Arc<LifecycleSender>,
}

impl PublicationActor {
    pub(crate) fn publisher(
        &self,
        profile: Profile,
        expiry: Option<pulsebeam_core::auth::AuthorizationExpiry>,
        refresh: Option<RefreshSignal>,
    ) -> Option<Publisher> {
        if profile == Profile::Data
            || !self
                .lifecycle
                .scope
                .as_ref()
                .is_some_and(|scope| scope.is_live())
        {
            return None;
        }
        Control::create_publisher_on(
            self.publication,
            SourceFormat::Rtp(profile),
            expiry,
            refresh,
            self.ingress.clone(),
            self.lifecycle.clone(),
        )
    }
}

impl Drop for PublicationActor {
    fn drop(&mut self) {
        if let Some(scope) = &self.lifecycle.scope {
            scope.close();
        }
        self.ingress.close();
        self.lifecycle.queue.close();
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "the unique encoding owner issues retirement on drop"
)]
pub(crate) struct Publisher {
    source: Source,
    ingress: Sender<Ingress>,
    lifecycle: Arc<LifecycleSender>,
}

impl Publisher {
    pub(crate) fn publish(&self, packet: Packet) {
        if self.source.is_live()
            && packet.image.retained_body_bytes() <= pulsebeam_udp::MAX_DATAGRAM_BYTES
        {
            let _ = self.ingress.try_send(Ingress {
                source: self.source.clone(),
                packet,
            });
        }
    }

    pub(crate) fn source(&self) -> Source {
        self.source.clone()
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.source.0.gate.close();
        self.lifecycle
            .retire(Change::RetireSource(self.source.0.key));
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "a queued refresh must not keep its own source alive"
)]
pub(crate) struct RefreshSignal {
    pending: Sender<Weak<Authority>>,
    wake: Waker,
}

#[allow(
    clippy::disallowed_types,
    reason = "pending refresh borrows, but never owns, match authority"
)]
pub(crate) struct RefreshInbox(Receiver<Weak<Authority>>);

impl RefreshInbox {
    pub(crate) fn channel(wake: Waker) -> (RefreshSignal, Self) {
        let (pending, inbox) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        (RefreshSignal { pending, wake }, Self(inbox))
    }

    pub(crate) fn take(&mut self, unix_now: u64) -> bool {
        self.0
            .try_recv()
            .ok()
            .and_then(|authority| authority.upgrade())
            .is_some_and(|authority| Match(authority).is_live_at(unix_now))
    }
}

#[derive(Clone)]
pub(crate) struct Packet {
    pub image: SharedImage,
    pub position: u64,
    pub arrival: Instant,
    pub sender_ntp: Option<u64>,
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "a stable inbox capability with one consuming owner"
)]
pub(crate) struct Sink {
    connection: ConnectionId,
    install_wake: Option<Waker>,
    gate: Arc<Gate>,
    out: Sender<Delivery>,
}

impl Sink {
    pub(crate) fn is_live(&self) -> bool {
        self.gate.is_live()
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "the unique inbox owner issues retirement on drop"
)]
pub(crate) struct Subscriber {
    sink: Sink,
    inbox: Receiver<Delivery>,
    lifecycle: Arc<LifecycleSender>,
}

impl Subscriber {
    /// The consumer must still check the exact authority at admission.
    pub(crate) fn try_receive(&mut self) -> Option<Delivery> {
        self.inbox.try_recv().ok()
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.inbox.readable().await
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.sink.gate.close();
        self.sink.out.close();
        self.lifecycle.request_sweep();
    }
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "queued deliveries retain their exact cutoff authority"
)]
pub(crate) struct Match(Arc<Authority>);

#[allow(
    clippy::disallowed_types,
    reason = "one atomic install/cutoff state and exact lifetime references"
)]
struct Authority {
    id: NonZeroU64,
    source: Source,
    sink: Arc<Gate>,
    grant: Grant,
    state: AtomicU8,
    install_wake: Option<Waker>,
    lifecycle: Weak<LifecycleSender>,
}

#[derive(Debug)]
pub(crate) struct InstallReport {
    pub authority: Match,
    pub state: InstallState,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallState {
    Pending,
    Installed,
    Refused,
    Revoked,
}

impl std::fmt::Debug for Match {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Match").field(&self.id()).finish()
    }
}

impl Match {
    #[allow(
        clippy::disallowed_types,
        reason = "only this match can request a refresh from its source encoding"
    )]
    pub(crate) fn request_refresh(&self) {
        if self.is_live()
            && let Some(refresh) = self.0.source.0.refresh.as_ref()
            && refresh.pending.try_send(Arc::downgrade(&self.0)).is_ok()
        {
            refresh.wake.wake_by_ref();
        }
    }

    pub(crate) fn is_live_at(&self, unix_now: u64) -> bool {
        self.is_live()
            && !self
                .expiry()
                .is_some_and(|expiry| expiry.is_expired_at(unix_now))
    }

    pub(crate) fn expiry(&self) -> Option<pulsebeam_core::auth::AuthorizationExpiry> {
        self.0.source.0.expiry
    }

    #[allow(
        clippy::disallowed_types,
        reason = "exact identity check at lifecycle admission"
    )]
    pub(crate) fn covers(&self, source: &Source, grant: &Grant) -> bool {
        Arc::ptr_eq(&self.0.source.0, &source.0) && self.0.grant.same_grant(grant)
    }

    pub(crate) fn profile(&self) -> Profile {
        self.0.source.profile()
    }

    pub(crate) fn source(&self) -> &Source {
        &self.0.source
    }

    pub(crate) fn grant(&self) -> &Grant {
        &self.0.grant
    }

    pub(crate) fn id(&self) -> NonZeroU64 {
        self.0.id
    }

    /// Installation outcome, not packet or carrier progress. Installed work
    /// still needs the lifetime checks in `is_live`.
    pub(crate) fn install_state(&self) -> InstallState {
        match self.0.state.load(Ordering::Acquire) {
            n if n == InstallState::Installed as u8 => InstallState::Installed,
            n if n == InstallState::Revoked as u8 => InstallState::Revoked,
            n if n == InstallState::Pending as u8 && self.owners_live() => InstallState::Pending,
            _ => InstallState::Refused,
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == InstallState::Installed as u8 && self.owners_live()
    }

    pub(crate) fn revoke(&self) {
        let previous = self
            .0
            .state
            .swap(InstallState::Revoked as u8, Ordering::AcqRel);
        if previous == InstallState::Pending as u8
            && let Some(wake) = &self.0.install_wake
        {
            wake.wake_by_ref();
        }
        if previous == InstallState::Installed as u8
            && let Some(lifecycle) = self.0.lifecycle.upgrade()
        {
            lifecycle.retire(Change::RetireMatch {
                source: self.0.source.0.key,
                sink: self.sink_key(),
                id: self.id(),
            });
        }
    }

    pub(crate) fn owners_live(&self) -> bool {
        self.0.source.is_live() && self.0.sink.is_live() && self.0.grant.is_live()
    }

    fn finish_install(&self, state: InstallState) -> bool {
        if self
            .0
            .state
            .compare_exchange(
                InstallState::Pending as u8,
                state as u8,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return false;
        }
        if let Some(wake) = &self.0.install_wake {
            wake.wake_by_ref();
        }
        true
    }

    #[allow(
        clippy::disallowed_types,
        reason = "the retained gate is the sink identity"
    )]
    fn sink_key(&self) -> SinkKey {
        // Pending and installed matches retain the gate so its index can't be reused.
        (
            Arc::as_ptr(&self.0.sink) as usize,
            self.0.grant.target().receiver,
        )
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "fanout shares immutable packet bytes and DD evidence"
)]
pub(crate) struct Delivery {
    pub authority: Match,
    pub packet: Arc<Packet>,
    pub dd: Option<Arc<Dd>>,
}

pub(crate) struct Dd {
    pub frame: u64,
    pub qualified: Qualified,
    pub proof: FrameProof,
}

struct Ingress {
    source: Source,
    packet: Packet,
}

struct LifecycleSender {
    #[allow(
        clippy::disallowed_types,
        reason = "shared shutdown and coalesced cleanup hint"
    )]
    fabric: Arc<Fabric>,
    queue: Sender<Change>,
    #[allow(clippy::disallowed_types, reason = "exact queue overflow cleanup hint")]
    dirty: Arc<AtomicBool>,
    #[allow(
        clippy::disallowed_types,
        reason = "one cutoff shared by the publication's encodings"
    )]
    scope: Option<Arc<Gate>>,
}

impl LifecycleSender {
    fn retire(&self, change: Change) {
        if let Err(TrySendError::Full(_)) = self.queue.try_send(change) {
            self.request_sweep();
        }
    }

    fn request_sweep(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            // Already-full also wakes the driver. The dirty flag is separate
            // from this hint, so cleanup cannot be dropped by congestion.
            let _ = self.queue.try_send(Change::Sweep);
        }
    }
}

type SinkKey = (usize, Option<u64>);

enum Change {
    Install {
        authority: Match,
        out: Sender<Delivery>,
    },
    RetireSource(SourceKey),
    RetireMatch {
        source: SourceKey,
        sink: SinkKey,
        id: NonZeroU64,
    },
    Sweep,
}

struct Installed {
    authority: Match,
    out: Sender<Delivery>,
    ordinal: NonZeroU64,
}

#[allow(
    clippy::disallowed_types,
    reason = "one immutable image and DD snapshot across bounded fanout turns"
)]
struct Fanout {
    source: SourceKey,
    packet: Arc<Packet>,
    dd: Option<Arc<Dd>>,
    frontier: u64,
    through: Option<SinkKey>,
}

impl Fanout {
    fn advance(&mut self, publication: &Publication, budget: &mut usize) -> bool {
        let start = self.through.map_or(std::ops::Bound::Unbounded, Excluded);
        for (&key, route) in publication
            .matches
            .range((start, std::ops::Bound::Unbounded))
        {
            let Some(remaining) = budget.checked_sub(1) else {
                return false;
            };
            *budget = remaining;
            self.through = Some(key);
            if route.ordinal.get() <= self.frontier && route.authority.is_live() {
                let _ = route.out.try_send(Delivery {
                    authority: route.authority.clone(),
                    packet: self.packet.clone(),
                    dd: self.dd.clone(),
                });
            }
        }
        true
    }
}

struct Publication {
    source: Source,
    history: History,
    matches: BTreeMap<SinkKey, Installed>,
    frontier: u64,
}

impl Publication {
    fn new(source: Source) -> Self {
        Self {
            source,
            history: History::default(),
            matches: BTreeMap::new(),
            frontier: 0,
        }
    }

    fn retain_live_matches(&mut self) {
        self.matches.retain(|_, route| route.authority.is_live());
    }
}

pub(crate) struct Driver {
    #[allow(
        clippy::disallowed_types,
        reason = "closes this Fabric lifetime on driver drop"
    )]
    fabric: Arc<Fabric>,
    packets: Receiver<Ingress>,
    changes: Receiver<Change>,
    sources: BTreeMap<SourceKey, Publication>,
    sweep: Option<(Option<SourceKey>, SourceKey)>,
    fanout: Option<Fanout>,
    #[allow(
        clippy::disallowed_types,
        reason = "one cutoff shared by the publication's encodings"
    )]
    scope: Option<Arc<Gate>>,
    #[allow(
        clippy::disallowed_types,
        reason = "inspect the exact overflow cleanup hint"
    )]
    dirty: Arc<AtomicBool>,
}

impl Driver {
    fn change(&mut self, change: Change) {
        match change {
            Change::Install { authority, out } => self.install(authority, out),
            Change::RetireSource(source) => {
                self.sources.remove(&source);
            }
            Change::RetireMatch { source, sink, id } => {
                if let Some(publication) = self.sources.get_mut(&source)
                    && publication
                        .matches
                        .get(&sink)
                        .is_some_and(|installed| installed.authority.id() == id)
                {
                    publication.matches.remove(&sink);
                }
            }
            Change::Sweep => {}
        }
    }

    fn install(&mut self, authority: Match, out: Sender<Delivery>) {
        if !authority.owners_live() {
            authority.finish_install(InstallState::Refused);
            return;
        }
        if authority.install_state() != InstallState::Pending {
            return;
        }
        if self.scope.is_some()
            && self
                .sources
                .values()
                .flat_map(|source| source.matches.values())
                .filter(|route| route.authority.is_live())
                .nth(MAX_BRANCHES.saturating_sub(1))
                .is_some()
        {
            authority.finish_install(InstallState::Refused);
            return;
        }
        let source = &authority.0.source;
        let publication = self
            .sources
            .entry(source.0.key)
            .or_insert_with(|| Publication::new(source.clone()));
        publication.retain_live_matches();
        let key = authority.sink_key();
        if publication.matches.len() >= MAX_BRANCHES || publication.matches.contains_key(&key) {
            authority.finish_install(InstallState::Refused);
        } else if let Some(ordinal) = publication
            .frontier
            .checked_add(1)
            .and_then(NonZeroU64::new)
        {
            publication.matches.insert(
                key,
                Installed {
                    authority: authority.clone(),
                    out,
                    ordinal,
                },
            );
            if authority.finish_install(InstallState::Installed) {
                publication.frontier = ordinal.get();
                authority.request_refresh();
            } else {
                publication.matches.remove(&key);
            }
        } else {
            authority.finish_install(InstallState::Refused);
        }
    }

    fn sweep(&mut self) {
        if self.sweep.is_none() && self.dirty.swap(false, Ordering::AcqRel) {
            self.sweep = self.sources.last_key_value().map(|(&end, _)| (None, end));
        }
        for _ in 0..SWEEP_BATCH {
            let Some((through, end)) = self.sweep else {
                break;
            };
            let bounds = (
                through.map_or(std::ops::Bound::Unbounded, Excluded),
                Included(end),
            );
            let Some((&key, publication)) = self.sources.range_mut(bounds).next() else {
                self.sweep = None;
                break;
            };
            if publication.source.is_live() {
                publication.retain_live_matches();
            } else {
                self.sources.remove(&key);
            }
            self.sweep = (key < end).then_some((Some(key), end));
        }
    }

    #[allow(
        clippy::disallowed_types,
        reason = "each fanout shares one immutable image and DD snapshot"
    )]
    fn forward(&mut self, Ingress { source, packet }: Ingress, now: Instant) {
        let header = packet.image.header();
        #[allow(
            clippy::cast_possible_truncation,
            reason = "the image carries the low 32 bits of the extended source position"
        )]
        let sequence = packet.position as u32;
        if !source.is_live()
            || header.profile != source.profile()
            || header.sequence != sequence
            || now
                .checked_duration_since(packet.arrival)
                .is_none_or(|age| age >= MAX_AGE)
        {
            return;
        }
        let publication = self
            .sources
            .entry(source.0.key)
            .or_insert_with(|| Publication::new(source));
        publication.retain_live_matches();
        let Ok(dd) = publication
            .history
            .observe(&packet, !publication.matches.is_empty())
        else {
            return;
        };
        if publication.matches.is_empty() {
            return;
        }
        self.fanout = Some(Fanout {
            source: publication.source.0.key,
            packet: Arc::new(packet),
            dd: dd.map(Arc::new),
            frontier: publication.frontier,
            through: None,
        });
    }

    fn drain_fanout(&mut self, budget: &mut usize) -> bool {
        let Some(fanout) = self.fanout.as_mut() else {
            return true;
        };
        if self.sources.get(&fanout.source).is_some_and(|publication| {
            publication.source.is_live() && !fanout.advance(publication, budget)
        }) {
            return false;
        }
        self.fanout = None;
        true
    }
}

impl Service for Driver {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.scope.as_ref().is_some_and(|scope| !scope.is_live()) {
            return Poll::Ready(Ok(()));
        }
        for _ in 0..LIFECYCLE_BATCH {
            let Ok(change) = self.changes.try_recv() else {
                break;
            };
            self.change(change);
        }
        self.sweep();
        let mut fanout_budget = FANOUT_BATCH;
        for _ in 0..INGRESS_BATCH {
            if !self.drain_fanout(&mut fanout_budget) || fanout_budget == 0 {
                break;
            }
            let Ok(ingress) = self.packets.try_recv() else {
                break;
            };
            // Another worker may have enqueued this packet during this turn.
            self.forward(ingress, Instant::now());
        }
        self.drain_fanout(&mut fanout_budget);
        let lifecycle = pin!(self.changes.readable()).poll(cx);
        let ingress = pin!(self.packets.readable()).poll(cx);
        if self.fanout.is_some()
            || self.sweep.is_some()
            || self.dirty.load(Ordering::Acquire)
            || lifecycle == Poll::Ready(true)
            || ingress == Poll::Ready(true)
        {
            io.yield_after_tick(cx);
        } else if lifecycle == Poll::Ready(false) && ingress == Poll::Ready(false) {
            return Poll::Ready(Ok(()));
        }
        Poll::Pending
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(scope) = &self.scope {
            scope.close();
            while let Ok(change) = self.changes.try_recv() {
                if let Change::Install { authority, .. } = change {
                    authority.finish_install(InstallState::Refused);
                }
            }
        } else {
            self.fabric.closed.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests;
