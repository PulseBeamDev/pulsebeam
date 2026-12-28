//! In-process Fabric. Each publication service owns its history and match graph.

use std::{
    collections::{BTreeMap, VecDeque},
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
    atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use arc_swap::ArcSwapOption;
use pulsebeam_core::{
    dd::evidence::{FrameProof, Qualified},
    fabric::{
        OwnedPacket, Profile,
        canonical::{Dependencies, Selection},
    },
};
use pulsebeam_queue::{Receiver, Sender, TrySendError};
use pulsebeam_rtc::PictureRequest;
use pulsebeam_runtime::{
    rt::{ManagedIo, Service},
    time::Instant,
};

use crate::cluster::fabric::{
    edge::Audience,
    routing::{PublisherPicture, PublishingEdge},
};
use crate::entity::{ConnectionId, PublicationKey};
use pulsebeam_core::fabric::cutoff::Guard;
use pulsebeam_transport::dtls_srtp::wan::fabric::Need;
use subscriber::Subscriber as Grant;
use target_demand::{PictureChain, Viewer};
mod picture;
pub(crate) use picture::PicturePublisher;
pub(crate) mod subscriber;
pub(crate) mod target_demand;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RtpSourceEncoding {
    pub primary: crate::media::Ssrc,
    pub rid: Option<crate::media::Rid>,
    pub payload_type: crate::media::Pt,
}

pub(crate) mod datagram;
mod emission;
pub(crate) use emission::Emission;
mod history;
mod repair;
#[cfg(test)]
pub(crate) use history::spatial_filtered_marker;
pub(crate) use history::{
    DecodeTargetRateContext, DecodeTargetSample, dd_structure, final_spatial,
};
use history::{History, Measurement};
pub(crate) use repair::{Request as RepairRequest, Waiters as RepairWaiters};

// Queue, prefetch and reordering share slots. Reserve one for fanout and
// keep the final ingress slot available to the packet that fills a hole.
const MEDIA_RING: NonZeroUsize = ring_for(32, 1);
// Unordered SCTP can deliver an entire record before its starting DD.
const DATA_RING: NonZeroUsize = ring_for(pulsebeam_rtc::RtcConnection::MAX_RTP_ADMISSION_BATCH, 0);

fn publication_ring(publication: PublicationKey) -> NonZeroUsize {
    match publication {
        PublicationKey::Data(_) => DATA_RING,
        PublicationKey::Audio(_) | PublicationKey::Video(_) => MEDIA_RING,
    }
}

pub(crate) const MAX_BRANCHES: usize = 64;
pub(crate) const LOCAL_POSITIONS: u16 = 64;
pub(crate) use crate::cluster::fabric::provision::MAX_AGE;
pub(crate) const MAX_REPAIR_LIFETIME: std::time::Duration = std::time::Duration::from_secs(2);
pub(crate) const REORDER_WAIT: std::time::Duration = std::time::Duration::from_millis(40);
// Reserve most of the SDK record lifetime for downstream delivery and
// continuity reporting. A multi-hop repair can outlast the ingress queue.
const ORDERED_REORDER_WAIT: std::time::Duration = std::time::Duration::from_millis(500);
const LIFECYCLE_RING: NonZeroUsize = ring_for(128, 1);
// Independent publishers can release two complete records in one turn
// alongside a media burst. Budget that overlap both here and while an
// import crosses the control queue, without scaling by the match count.
const SINK_RING: NonZeroUsize = ring_for(2 * DATA_RING.get() + MEDIA_RING.get(), 0);

#[allow(
    clippy::unwrap_used,
    reason = "ring budgets are validated at compile time"
)]
const fn ring_for(budget: usize, reserved: usize) -> NonZeroUsize {
    NonZeroUsize::new(budget.saturating_sub(reserved)).unwrap()
}

const LIFECYCLE_BATCH: usize = 32;
pub(crate) const INGRESS_BATCH: usize = 8;
pub(crate) const FANOUT_BATCH: usize = 16;
const SWEEP_BATCH: usize = 8;

type SourceKey = NonZeroU64;
type ReceiverKey = (NonZeroU64, Option<u64>);

#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "identity allocation is lifecycle-only"
)]
struct Fabric {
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

    fn close(&self) -> bool {
        !self.closed.swap(true, Ordering::AcqRel)
    }

    fn is_live(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "cloneable lifecycle capability, not used in fanout"
)]
pub(crate) struct Control {
    fabric: Arc<Fabric>,
    workers: Arc<[pulsebeam_runtime::rt::ServiceLauncher]>,
    preferred: usize,
    affinity: Option<usize>,
    #[cfg(test)]
    test_launch: Option<Sender<Driver>>,
}

impl Control {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_launchers(Vec::new())
    }

    #[allow(
        clippy::disallowed_types,
        reason = "one install identity domain per node"
    )]
    pub(crate) fn with_launchers(workers: Vec<pulsebeam_runtime::rt::ServiceLauncher>) -> Self {
        Self {
            fabric: Arc::new(Fabric::default()),
            workers: workers.into(),
            preferred: 0,
            affinity: None,
            #[cfg(test)]
            test_launch: None,
        }
    }

    pub(crate) fn launcher(&self) -> Option<pulsebeam_runtime::rt::ServiceLauncher> {
        self.workers.get(self.preferred).cloned()
    }

    pub(crate) fn on_worker(&self, worker: usize) -> Self {
        Self {
            preferred: worker,
            ..self.clone()
        }
    }

    #[cfg(feature = "sim")]
    pub(crate) fn worker(&self) -> usize {
        self.preferred
    }

    pub(crate) fn placed(&mut self, id: usize, worker: usize) {
        self.preferred = worker;
        self.affinity = Some(id);
    }

    #[cfg(test)]
    pub(crate) fn fixture(publication: PublicationKey) -> (Self, PublicationActor, Driver) {
        let mut control = Self::new();
        let mut spawned = control.capture_publication_actor();
        let actor = control.publication_actor(publication, None).unwrap();
        let driver = spawned.try_recv().unwrap();
        (control, actor, driver)
    }

    #[cfg(test)]
    pub(crate) fn capture_publication_actor(&mut self) -> Receiver<Driver> {
        let (tx, rx) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        self.test_launch = Some(tx);
        rx
    }

    pub(crate) fn publication_actor(
        &self,
        publication: PublicationKey,
        publisher: Option<EndpointOwner>,
    ) -> Option<PublicationActor> {
        self.actor(publication, publisher, false)
    }

    #[allow(
        clippy::disallowed_types,
        reason = "one exclusive service lifetime per admitted source"
    )]
    fn actor(
        &self,
        publication: PublicationKey,
        publisher: Option<EndpointOwner>,
        imported: bool,
    ) -> Option<PublicationActor> {
        // The member is the sole producer of both installs and originals for
        // its supply. Reserve their budgets independently in the same FIFO.
        let ring = publication_ring(publication);
        let capacity = if imported {
            ring.saturating_add(MAX_BRANCHES)
        } else {
            ring
        };
        let (ingress, packets) = pulsebeam_queue::bounded(capacity);
        let (queue, changes) = pulsebeam_queue::bounded(LIFECYCLE_RING);
        let scope = Arc::new(PublicationScope {
            publisher,
            gate: Gate::new(self.fabric.clone()),
            available: AtomicUsize::new(ring.get()),
            import_slots: imported.then(|| AtomicUsize::new(MAX_BRANCHES)),
        });
        let lifecycle = Arc::new(LifecycleSender {
            ingress,
            queue,
            dirty: Arc::new(AtomicBool::new(false)),
            scope: scope.clone(),
        });
        let actor = PublicationActor {
            publication,
            lifecycle,
        };
        let driver = Driver {
            #[cfg(feature = "sim")]
            worker: self.preferred,
            affinity: self.affinity,
            packets,
            changes,
            sources: BTreeMap::new(),
            branches: 0,
            frontier: 0,
            prefetched: None,
            picture: None,
            held: BTreeMap::new(),
            sweep: None,
            fanout: None,
            scope,
            dirty: actor.lifecycle.dirty.clone(),
        };
        #[cfg(test)]
        if let Some(queue) = &self.test_launch {
            queue.try_send(driver).ok()?;
            return Some(actor);
        }
        pulsebeam_runtime::rt::ServiceLauncher::try_launch_near(
            &self.workers,
            self.preferred,
            driver,
        )
        .ok()?;
        Some(actor)
    }

    #[allow(clippy::disallowed_types, reason = "allocates the exact sink identity")]
    pub(crate) fn subscriber(
        &self,
        connection: ConnectionId,
        endpoint: Option<EndpointOwner>,
    ) -> Option<(Sink, Subscriber)> {
        let (out, inbox) = pulsebeam_queue::bounded(SINK_RING);
        let sink = Sink {
            key: self.fabric.allocate()?,
            connection,
            state: Arc::new(SinkState {
                endpoint,
                gate: Gate::new(self.fabric.clone()),
                dirty: AtomicBool::new(false),
            }),
            out,
        };
        Some((
            sink.clone(),
            Subscriber {
                sink,
                inbox,
                pending: VecDeque::new(),
            },
        ))
    }

    /// Control resolves the grant to these exact capabilities. `None` refuses
    /// lifecycle admission; the driver resolves admitted requests, including
    /// duplicate, stale and over-limit refusal.
    pub(crate) fn try_install(&self, source: &Source, sink: &Sink, grant: Grant) -> Option<Match> {
        self.enqueue_install(source, sink, grant, None)
    }

    pub(crate) fn try_install_member(
        &self,
        source: &Source,
        sink: &Sink,
        attempt: Box<subscriber::Attempt>,
    ) -> Option<Match> {
        if !source.worker().claimed() || source.is_imported() {
            return None;
        }
        self.enqueue_install(source, sink, attempt.grant().clone(), Some(attempt))
    }

    #[allow(
        clippy::disallowed_types,
        reason = "one shared cutoff for the exact install"
    )]
    fn enqueue_install(
        &self,
        source: &Source,
        sink: &Sink,
        grant: Grant,
        attempt: Option<Box<subscriber::Attempt>>,
    ) -> Option<Match> {
        let fabric = &self.fabric;
        let now = crate::clock::unix_now();
        if !Arc::ptr_eq(fabric, &source.0.gate.fabric)
            || !Arc::ptr_eq(fabric, &sink.state.gate.fabric)
            || source.0.publication != grant.publication()
            || sink.connection != grant.connection()
            || !source.is_live()
            || !sink.is_live()
            || !source.grant_current(now)
            || !sink.state.grant_current(now)
            || (source.worker().claimed() && attempt.is_none() && grant.cutoff().demand().is_none())
            || !grant.is_live()
        {
            return None;
        }
        let lifecycle = source.0.lifecycle.upgrade()?;
        let authority = Match(Arc::new(Authority {
            viewer: ArcSwapOption::empty(),
            id: fabric.allocate()?,
            source: source.clone(),
            sink: sink.state.clone(),
            receiver: (sink.key, grant.target().receiver),
            grant,
            state: AtomicU8::new(InstallState::Pending as u8),
            lifecycle: Arc::downgrade(&lifecycle),
        }));
        let routed = authority.grant().cutoff().is_import();
        if routed
            && lifecycle
                .scope
                .import_slots
                .as_ref()?
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_err()
        {
            lifecycle.request_sweep();
            return None;
        }
        let route = Installed {
            #[cfg(feature = "sim")]
            receiver_worker: self.preferred,
            authority: authority.clone(),
            out: sink.out.clone(),
            attempt,
        };
        if routed {
            lifecycle.ingress.try_send(Ingress::Install(route)).ok()?;
        } else {
            lifecycle.queue.try_send(Change::Install(route)).ok()?;
        }
        // Demand can already be live before the first worker poll. Publish
        // the destination only after its install entered the control queue.
        if !authority.attach_import() {
            authority.revoke();
            return None;
        }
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
    worker: crate::cluster::fabric::provision::Worker,
    key: SourceKey,
    #[allow(
        clippy::disallowed_types,
        reason = "one independent count for refresh scheduling, never used for forwarding or authorization"
    )]
    publication: PublicationKey,
    emission: Emission,
    upstream: Option<NonZeroU64>,
    initial_sequence: Option<u16>,
    packet_budget: usize,
    picture_clock_offset: std::sync::OnceLock<u32>,
    refresh: Option<RefreshSignal>,
    gate: Gate,
    #[allow(
        clippy::disallowed_types,
        reason = "read-only publication cutoff on the packet path"
    )]
    scope: Arc<PublicationScope>,
    lifecycle: Weak<LifecycleSender>,
}

impl Origin {
    fn reorder_packets(&self) -> usize {
        publication_ring(self.publication).get().saturating_sub(1)
    }
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Source").field(&self.0.key).finish()
    }
}

impl Source {
    #[allow(
        clippy::disallowed_types,
        reason = "exact identity check at lifecycle admission"
    )]
    pub(crate) fn same_installation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    #[cfg(test)]
    pub(crate) fn available_ingress(&self) -> usize {
        self.0.scope.available.load(Ordering::Relaxed)
    }

    pub(crate) fn publication(&self) -> PublicationKey {
        self.0.publication
    }

    pub(crate) fn request_repair(&self, position: u64, target: ViewerRepair) {
        if let Some(RefreshSignal::Endpoint(signal)) = &self.0.refresh
            && let Some(requests) = signal.repairs.as_ref().and_then(Weak::upgrade)
            && self.authorized()
            && requests
                .try_send(RepairRequest { position, target })
                .is_ok()
        {
            signal.wake.wake_by_ref();
        }
    }
}

impl Source {
    pub(crate) fn worker(&self) -> &crate::cluster::fabric::provision::Worker {
        &self.0.worker
    }

    pub(crate) fn can_publish(
        &self,
        publication: pulsebeam_core::identity::PublicationId,
        profile: Profile,
    ) -> bool {
        !self.is_imported()
            && self.publication().publication_id() == publication
            && self.profile() == profile
            && self.authorized()
    }
}

impl crate::cluster::fabric::provision::Endpoint for Source {
    fn worker(&self) -> &crate::cluster::fabric::provision::Worker {
        self.worker()
    }

    fn recheck_outputs(&self) {
        self.request_sweep();
    }

    fn deliver(&self, image: OwnedPacket, arrival: Instant, audience: Audience) {
        if let Some(lifecycle) = self.0.lifecycle.upgrade()
            && let Some(slot) = IngressSlot::acquire(self)
        {
            let position = image.header().position.get();
            let mut admitted = Packet::local(image, position, arrival);
            admitted.remote = self.is_imported();
            let packet = admitted.into();
            let _ = lifecycle.ingress.try_send(Ingress::Media(Media {
                slot,
                packet,
                audience: Some(audience),
            }));
        }
    }
}

impl PublishingEdge for Source {
    fn publisher_picture(&self, command: PublisherPicture) -> bool {
        let Some(RefreshSignal::Endpoint(signal)) = &self.0.refresh else {
            return false;
        };
        self.publication().publication_id() == command.publication()
            && self.emission().peer_refresh
            && self.authorized()
            && signal.request(
                match command.need() {
                    Need::Loss => PictureRequest::Pli,
                    Need::Refresh => PictureRequest::Fir,
                },
                RefreshDemand::Publisher(self.clone(), command),
            )
    }
}

impl Source {
    pub(crate) fn accepts(&self, image: &OwnedPacket) -> bool {
        match self.emission().datagram_limit() {
            Some(limit) => {
                image.header().profile == Profile::Opaque
                    && image.header().marker
                    && image.extensions().map(|ext| ext.kind).eq(self
                        .emission()
                        .selects_dd_encoding()
                        .then_some(pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor))
                    && image.payload().len() <= usize::from(limit).min(self.0.packet_budget)
            }
            None => {
                image.rtp_plaintext_len() <= self.0.packet_budget && self.emission().accepts(image)
            }
        }
    }

    pub(crate) fn profile(&self) -> Profile {
        self.0.emission.profile()
    }

    pub(crate) fn emission(&self) -> Emission {
        self.0.emission
    }

    pub(crate) fn incarnation(&self) -> NonZeroU64 {
        self.0.upstream.unwrap_or(self.0.key)
    }

    pub(crate) fn is_imported(&self) -> bool {
        self.0.upstream.is_some()
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.gate.is_live() && self.0.scope.is_live()
    }

    pub(crate) fn authorized(&self) -> bool {
        self.is_live() && self.grant_current(crate::clock::unix_now())
    }

    fn grant_current(&self, unix_now: u64) -> bool {
        self.0
            .scope
            .publisher
            .as_ref()
            .is_none_or(|port| port.grant.current(unix_now))
    }

    /// The controller can withdraw an encoding before the endpoint worker
    /// drops its publisher. Only the first cutoff owes the actor retirement.
    pub(crate) fn fence(&self) {
        if self.0.gate.close() {
            self.worker().recheck();
            if let Some(lifecycle) = self.0.lifecycle.upgrade() {
                lifecycle.retire(Change::RetireSource(self.0.key));
            }
        }
    }

    pub(crate) fn request_sweep(&self) {
        if let Some(lifecycle) = self.0.lifecycle.upgrade() {
            lifecycle.request_sweep();
        }
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "owns all encoding lanes of one publication service"
)]
#[derive(Clone)]
pub(crate) struct PublicationActor {
    publication: PublicationKey,
    lifecycle: Arc<LifecycleSender>,
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "one owner shared by concurrent receive windows"
)]
pub(crate) struct Import(Arc<Publisher>);

impl Import {
    #[cfg(test)]
    pub(crate) fn new(
        control: &Control,
        publication: PublicationKey,
        emission: Emission,
        incarnation: NonZeroU64,
        initial_sequence: Option<u16>,
    ) -> Option<Self> {
        let actor = control.actor(publication, None, true)?;
        let publisher = actor.receive_publisher(emission, incarnation, initial_sequence, None)?;
        Some(Self(publisher.into()))
    }

    pub(crate) fn publisher(&self) -> &Publisher {
        &self.0
    }
}

impl PublicationActor {
    fn receive_publisher(
        &self,
        emission: Emission,
        incarnation: NonZeroU64,
        initial_sequence: Option<u16>,
        feedback: Option<RefreshSignal>,
    ) -> Option<Publisher> {
        self.create_publisher(
            emission,
            Some(incarnation),
            initial_sequence,
            emission
                .portable_bytes
                .map_or(pulsebeam_core::fabric::MAX_GCM_RTP_BYTES, usize::from),
            feedback,
        )
    }

    pub(crate) fn publisher(
        &self,
        emission: Emission,
        refresh: Option<RefreshSignal>,
    ) -> Option<Publisher> {
        self.create_publisher(
            emission,
            None,
            None,
            pulsebeam_core::fabric::MAX_GCM_RTP_BYTES,
            refresh,
        )
    }

    #[allow(
        clippy::disallowed_types,
        reason = "creates the scoped encoding identity"
    )]
    pub(crate) fn create_publisher(
        &self,
        emission: Emission,
        upstream: Option<NonZeroU64>,
        initial_sequence: Option<u16>,
        packet_budget: usize,
        refresh: Option<RefreshSignal>,
    ) -> Option<Publisher> {
        let scope = &self.lifecycle.scope;
        if !scope.is_live()
            || packet_budget <= pulsebeam_core::rtp_wire::RTP_HEADER_BYTES
            || packet_budget > pulsebeam_core::fabric::MAX_GCM_RTP_BYTES
        {
            return None;
        }
        Some(Publisher {
            datagram_clock: (upstream.is_none() && emission.datagram_limit().is_some()).then(
                || {
                    use pulsebeam_runtime::rand::{RngCore, os_rng};
                    pulsebeam_core::fabric::canonical::RtpAnchor::new(
                        Instant::now().into_std(),
                        os_rng().next_u32(),
                        Profile::Opaque.clock_rate(),
                    )
                },
            ),
            actor: self.clone(),
            source: Source(Arc::new(Origin {
                worker: Default::default(),
                key: scope.gate.fabric.allocate()?,
                publication: self.publication,
                emission,
                upstream,
                initial_sequence,
                packet_budget,
                picture_clock_offset: std::sync::OnceLock::new(),
                refresh,
                gate: Gate::new(scope.gate.fabric.clone()),
                scope: scope.clone(),
                lifecycle: Arc::downgrade(&self.lifecycle),
            })),
        })
    }
}

impl Drop for LifecycleSender {
    fn drop(&mut self) {
        self.scope.gate.close();
    }
}

pub(crate) struct Publisher {
    datagram_clock: Option<pulsebeam_core::fabric::canonical::RtpAnchor>,
    source: Source,
    actor: PublicationActor,
}

impl Publisher {
    pub(crate) fn origin(&self) -> &Source {
        &self.source
    }

    pub(crate) fn publish(&self, packet: SharedPacket) {
        if self.source.is_imported() != packet.remote()
            || packet.image.header().position.get() != packet.position
        {
            return;
        }
        let member = if self.source.worker().claimed() {
            let Some(port) = self.source.worker().assigned().and_then(Weak::upgrade) else {
                return;
            };
            // A client DD has no Fabric target count until source history
            // resolves it. Keep this encoding in order even on bare packets.
            if !self.source.emission().carries_video_dd() {
                let _ = port.offer(packet.image.clone(), packet.arrival);
                return;
            }
            Some(port.frontier())
        } else {
            None
        };
        if self.source.accepts(&packet.image)
            && let Some(mut slot) = IngressSlot::acquire(&self.source)
        {
            slot.member = member;
            let _ = self.actor.lifecycle.ingress.try_send(Ingress::Media(Media {
                slot,
                packet,
                audience: None,
            }));
        }
    }

    pub(crate) fn padding(&self, position: u64, arrival: Instant) {
        if self.source.worker().claimed()
            && (!self.source.emission().carries_video_dd()
                || !self
                    .source
                    .worker()
                    .assigned()
                    .and_then(Weak::upgrade)
                    .is_some_and(|port| port.registration().is_live()))
        {
            return;
        }
        if let Some(slot) = IngressSlot::acquire(&self.source) {
            let _ = self.actor.lifecycle.ingress.try_send(Ingress::Padding {
                slot,
                position,
                arrival,
            });
        }
    }

    pub(crate) fn source(&self) -> Source {
        self.source.clone()
    }

    #[cfg(test)]
    pub(crate) fn successor(&self) -> Self {
        self.actor.publisher(self.source.emission(), None).unwrap()
    }

    pub(crate) fn fence(&self) {
        self.source.fence();
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.fence();
    }
}

pub(crate) enum RefreshDemand {
    Publisher(Source, PublisherPicture),
    Viewer(Match),
    Acquisition(Match),
    Picture {
        viewer: Match,
        chain: PictureChain,
        expires: Instant,
    },
}

#[derive(PartialEq, Eq)]
enum Requester {
    Viewer(NonZeroU64),
    Publisher(bool),
}

impl RefreshDemand {
    fn requester(&self) -> Requester {
        match self {
            Self::Publisher(_, command) => Requester::Publisher(command.need() == Need::Loss),
            Self::Viewer(viewer) | Self::Acquisition(viewer) | Self::Picture { viewer, .. } => {
                Requester::Viewer(viewer.id())
            }
        }
    }

    fn live_at(&self, rank: u8, now: Instant, unix_now: u64) -> bool {
        match self {
            Self::Publisher(source, command) => {
                // Direct targets share one primary. Only the independent
                // binding assigns a separate publisher stream to each bit.
                let eligible = if source.emission().independent_pictures() {
                    command.requested() & (1 << rank) != 0
                } else {
                    command.additional().is_none() && command.is_live()
                };
                eligible && source.authorized()
            }
            Self::Viewer(viewer) | Self::Acquisition(viewer) => viewer.is_live_at(unix_now),
            Self::Picture {
                viewer,
                chain,
                expires,
            } => {
                now < *expires
                    && viewer.is_live_at(unix_now)
                    && viewer.0.viewer.load().as_ref().is_some_and(|state| {
                        state.chain == Some(*chain)
                            && state.projection.mask() & (1 << chain.rank) != 0
                    })
            }
        }
    }
}

// The publisher drains one indication, but each branch can withdraw independently.
#[allow(
    clippy::disallowed_types,
    reason = "immutable bounded contributor snapshots shared only on feedback"
)]
type Contributions = Vec<Arc<RefreshDemand>>;

#[derive(Default)]
struct RefreshSlot {
    pli: ArcSwapOption<Contributions>,
    fir: ArcSwapOption<Contributions>,
}

impl RefreshSlot {
    fn pending(&self, kind: PictureRequest) -> &ArcSwapOption<Contributions> {
        match kind {
            PictureRequest::Pli => &self.pli,
            PictureRequest::Fir => &self.fir,
        }
    }
}

pub(crate) enum RefreshSignal {
    Endpoint(EndpointSignal),
    Import(crate::track::VideoStats),
}

#[allow(
    clippy::disallowed_types,
    reason = "the signal must not own its inbox through the pending match"
)]
pub(crate) struct EndpointSignal {
    refresh_kind: PictureRequest,
    pending: Option<Weak<[RefreshSlot]>>,
    measurements: Option<Sender<Measurement>>,
    repairs: Option<Weak<Sender<RepairRequest>>>,
    wake: Waker,
}

#[allow(
    clippy::disallowed_types,
    reason = "the endpoint is the sole consumer of its feedback slots"
)]
pub(crate) struct RefreshInbox {
    inbox: Option<Arc<[RefreshSlot]>>,
    measurements: Option<Receiver<Measurement>>,
    repairs: Option<(Arc<Sender<RepairRequest>>, Receiver<RepairRequest>)>,
}

pub(crate) struct FabricRefresh {
    primary_ssrc: std::num::NonZeroU32,
    next_allowed: Option<Instant>,
}

impl FabricRefresh {
    pub(crate) fn new(primary_ssrc: std::num::NonZeroU32) -> Self {
        Self {
            primary_ssrc,
            next_allowed: None,
        }
    }

    pub(crate) fn blocked_until(&self, now: Instant) -> Option<Instant> {
        self.next_allowed.filter(|until| *until > now)
    }

    pub(crate) fn request(&mut self, now: Instant, send: impl FnOnce(u32) -> bool) -> bool {
        self.request_with_interval(now, crate::track::KEYFRAME_DEBOUNCE, send)
    }

    pub(crate) fn request_with_interval(
        &mut self,
        now: Instant,
        suppression: std::time::Duration,
        send: impl FnOnce(u32) -> bool,
    ) -> bool {
        if self.blocked_until(now).is_some() || !send(self.primary_ssrc.get()) {
            return false;
        }
        self.next_allowed = now.checked_add(suppression);
        true
    }
}

impl EndpointSignal {
    #[allow(
        clippy::disallowed_types,
        reason = "one coalesced request per kind and encoding"
    )]
    fn request(&self, kind: PictureRequest, demand: RefreshDemand) -> bool {
        // Terminate the command here, after routing. Only the publishing
        // edge knows if this client leg can use FIR or just PLI.
        let kind = match kind {
            PictureRequest::Fir => self.refresh_kind,
            PictureRequest::Pli => PictureRequest::Pli,
        };
        let Some(slots) = self.pending.as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        let ranks = match &demand {
            RefreshDemand::Picture { chain, .. } => chain.rank..=chain.rank,
            RefreshDemand::Publisher(source, _) if source.emission().independent_pictures() => {
                0..=2
            }
            _ => 0..=0,
        };
        let request = Arc::new(demand);
        let mut accepted = false;
        for rank in ranks {
            if let Some(slot) = slots.get(usize::from(rank)) {
                accepted |= self.request_at(slot.pending(kind), rank, &request);
            }
        }
        accepted
    }

    #[allow(
        clippy::disallowed_types,
        reason = "share the same routed indication across the demanded publisher slots"
    )]
    fn request_at(
        &self,
        slot: &ArcSwapOption<Contributions>,
        rank: u8,
        request: &Arc<RefreshDemand>,
    ) -> bool {
        let demand = request.as_ref();
        let now = Instant::now();
        let unix_now = crate::clock::unix_now();
        if !demand.live_at(rank, now, unix_now) {
            return false;
        }
        let requester = demand.requester();
        // A loss report supersedes a pending acquisition, never the reverse.
        let acquisition = matches!(demand, RefreshDemand::Acquisition(_));
        let queued = |batch: &Contributions| {
            batch.iter().any(|item| {
                item.requester() == requester
                    && (acquisition || !matches!(item.as_ref(), RefreshDemand::Acquisition(_)))
                    && item.live_at(rank, now, unix_now)
            })
        };
        if slot.load().as_deref().is_some_and(queued) {
            return true;
        }
        let mut added = false;
        let previous = slot.rcu(|current| {
            added = false;
            if current.as_deref().is_some_and(queued) || !request.live_at(rank, now, unix_now) {
                return current.clone();
            }
            let contributions = current.as_deref().map_or(&[][..], Vec::as_slice);
            let mut next =
                Vec::with_capacity(contributions.len().saturating_add(1).min(MAX_BRANCHES));
            next.extend(
                contributions
                    .iter()
                    .filter(|item| {
                        item.requester() != requester && item.live_at(rank, now, unix_now)
                    })
                    .cloned(),
            );
            if next.len() == MAX_BRANCHES {
                return current.clone();
            }
            next.push(request.clone());
            added = true;
            Some(Arc::new(next))
        });
        if added {
            self.wake.wake_by_ref();
        }
        added || previous.as_deref().is_some_and(queued)
    }
}

impl RefreshInbox {
    #[allow(
        clippy::disallowed_types,
        reason = "the encoding owns the feedback slots, matches hold only a weak sender"
    )]
    pub(crate) fn channel(
        wake: Waker,
        refresh: Option<PictureRequest>,
        measure: bool,
        repair: bool,
    ) -> (RefreshSignal, Self) {
        Self::channels(
            wake,
            usize::from(refresh.is_some()),
            refresh.unwrap_or(PictureRequest::Pli),
            measure,
            repair,
        )
    }

    #[allow(
        clippy::disallowed_types,
        reason = "the source owns bounded refresh slots, matches hold only a weak sender"
    )]
    fn channels(
        wake: Waker,
        ranks: usize,
        refresh_kind: PictureRequest,
        measure: bool,
        repair: bool,
    ) -> (RefreshSignal, Self) {
        let repairs = repair.then(|| {
            const REQUESTS: NonZeroUsize = ring_for(INGRESS_BATCH, 0);
            let (tx, rx) = pulsebeam_queue::bounded(REQUESTS);
            (Arc::new(tx), rx)
        });
        let (measurements, reports) = measure
            .then(|| pulsebeam_queue::bounded(NonZeroUsize::MIN))
            .unzip();
        let inbox = (ranks != 0).then(|| {
            (0..ranks)
                .map(|_| RefreshSlot::default())
                .collect::<Arc<[_]>>()
        });
        (
            RefreshSignal::Endpoint(EndpointSignal {
                refresh_kind,
                pending: inbox.as_ref().map(Arc::downgrade),
                repairs: repairs.as_ref().map(|(tx, _)| Arc::downgrade(tx)),
                wake,
                measurements,
            }),
            Self {
                inbox,
                measurements: reports,
                repairs,
            },
        )
    }

    pub(crate) fn repairs(&mut self) -> impl Iterator<Item = RepairRequest> + '_ {
        std::iter::from_fn(|| self.repairs.as_mut()?.1.try_recv().ok()).take(INGRESS_BATCH)
    }

    pub(crate) fn measurement(&mut self) -> Option<Measurement> {
        self.measurements.as_mut()?.try_recv().ok()
    }

    fn clear_requests(&mut self) {
        if let Some(slots) = &self.inbox {
            for slot in slots.iter() {
                slot.pli.store(None);
                slot.fir.store(None);
            }
        }
    }

    pub(crate) fn take(&mut self, unix_now: u64, defer: impl FnOnce() -> bool) -> bool {
        self.take_at(0, PictureRequest::Pli, unix_now, defer)
    }

    pub(crate) fn take_at(
        &mut self,
        rank: u8,
        kind: PictureRequest,
        unix_now: u64,
        defer: impl FnOnce() -> bool,
    ) -> bool {
        let Some(slot) = self
            .inbox
            .as_ref()
            .and_then(|slots| slots.get(usize::from(rank)))
        else {
            return false;
        };
        let inbox = slot.pending(kind);
        let current = inbox.load();
        let Some(batch) = current.as_ref() else {
            return false;
        };
        let now = Instant::now();
        let live = batch.iter().any(|item| item.live_at(rank, now, unix_now));
        if live && defer() {
            return false;
        }
        // A new contributor also wakes the publisher. Never issue the old
        // snapshot if a concurrent update kept its requests in the inbox.
        let previous = inbox.compare_and_swap(&current, None);
        live && previous
            .as_ref()
            .is_some_and(|old| std::ptr::eq(old.as_ref(), batch.as_ref()))
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "one immutable primary shared across all outputs"
)]
pub(crate) type SharedPacket = Arc<Packet>;

#[derive(Clone, Debug)]
pub(crate) struct Packet {
    pub image: OwnedPacket,
    pub position: u64,
    pub arrival: Instant,
    remote: bool,
}

impl Packet {
    pub(crate) fn local(image: OwnedPacket, position: u64, arrival: Instant) -> Self {
        Self {
            image,
            position,
            arrival,
            remote: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn member(image: OwnedPacket, position: u64, arrival: Instant) -> Self {
        Self {
            image,
            position,
            arrival,
            remote: true,
        }
    }
    pub(crate) fn remote(&self) -> bool {
        self.remote
    }

    fn selection(&self) -> Option<Selection> {
        self.image.dependencies().ok().map(Dependencies::selection)
    }

    pub(crate) fn deadline(&self, age: std::time::Duration) -> Option<Instant> {
        self.arrival.checked_add(age)
    }
    // A missing primary can outlive the queue residence of the packet exposing it.
    pub(crate) fn repair_deadline(&self) -> Option<Instant> {
        self.deadline(MAX_REPAIR_LIFETIME)
    }

    pub(crate) fn live_deadline(&self) -> Option<Instant> {
        self.deadline(MAX_AGE)
    }

    // Queue residence ends at admission. An admitted message can span many
    // pacing turns, but cannot outlive its first fragment's repair window.
    pub(crate) fn assembly_deadline(&self) -> Option<Instant> {
        self.deadline(self.assembly_budget())
    }

    pub(crate) fn assembly_budget(&self) -> std::time::Duration {
        if self.image.header().profile == Profile::Opaque
            && self
                .image
                .extensions()
                .any(|ext| ext.kind == pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor)
        {
            MAX_REPAIR_LIFETIME
        } else {
            MAX_AGE
        }
    }

    pub(crate) fn usable(&self, now: Instant) -> bool {
        now >= self.arrival
            && self
                .assembly_deadline()
                .is_some_and(|expires| now < expires)
    }

    pub(crate) fn live(&self, now: Instant) -> bool {
        now >= self.arrival && self.live_deadline().is_some_and(|expires| now < expires)
    }
}

#[derive(Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "a stable inbox capability with one consuming owner"
)]
pub(crate) struct Sink {
    key: NonZeroU64,
    connection: ConnectionId,
    state: Arc<SinkState>,
    out: Sender<Delivery>,
}

#[allow(
    clippy::disallowed_types,
    reason = "one coalesced lifecycle wake per sink"
)]
struct SinkState {
    endpoint: Option<EndpointOwner>,
    gate: Gate,
    dirty: AtomicBool,
}

impl SinkState {
    fn grant_current(&self, unix_now: u64) -> bool {
        self.endpoint
            .as_ref()
            .is_none_or(|endpoint| endpoint.grant.current(unix_now))
    }

    fn changed(&self) {
        if let Some(endpoint) = &self.endpoint
            && !self.dirty.swap(true, Ordering::Release)
        {
            endpoint.wake.wake_by_ref();
        }
    }
}

impl Sink {
    pub(crate) fn is_live(&self) -> bool {
        self.state.gate.is_live()
    }

    pub(crate) fn changed(&self) {
        self.state.changed();
    }

    pub(crate) fn take_changes(&self) -> bool {
        self.state.dirty.load(Ordering::Acquire) && self.state.dirty.swap(false, Ordering::Acquire)
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "the unique inbox owner issues retirement on drop"
)]
pub(crate) struct Subscriber {
    sink: Sink,
    inbox: Receiver<Delivery>,
    // Not yet admitted. A delayed binding or blocked record can span several turns.
    pending: VecDeque<Delivery>,
}

impl Subscriber {
    pub(crate) fn defer_delivery(&mut self, delivery: Delivery) {
        if self.pending.len() < SINK_RING.get() {
            self.pending.push_back(delivery);
        }
    }

    pub(crate) fn discard_pending(&mut self, id: NonZeroU64) {
        self.pending.retain(|d| d.authority.id() != id);
    }

    pub(crate) fn resume_delivery(
        &mut self,
        ready: impl Fn(&Delivery) -> bool,
    ) -> Option<Delivery> {
        let at = self.pending.iter().position(ready)?;
        self.pending.remove(at)
    }

    pub(crate) fn expire_pending(&mut self, now: Instant, unix_now: u64) {
        self.pending.retain(|d| {
            d.packet.assembly_deadline().is_some_and(|at| now < at)
                && d.authority.is_live_at(unix_now)
        });
    }

    pub(crate) fn pending_deadline(
        &self,
        now: Instant,
        ready: impl Fn(&Delivery) -> bool,
    ) -> Option<Instant> {
        self.pending
            .iter()
            .filter_map(|d| {
                if ready(d) {
                    Some(now)
                } else {
                    d.packet.assembly_deadline()
                }
            })
            .min()
    }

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
        self.sink.state.gate.close();
        self.sink.out.close();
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
    viewer: ArcSwapOption<Viewer>,
    id: NonZeroU64,
    source: Source,
    sink: Arc<SinkState>,
    receiver: ReceiverKey,
    grant: Grant,
    state: AtomicU8,
    lifecycle: Weak<LifecycleSender>,
}

#[derive(Clone)]
pub(crate) struct EndpointOwner {
    pub wake: Waker,
    pub grant: EndpointGrant,
}

#[derive(Clone)]
pub(crate) enum EndpointGrant {
    Fixed(pulsebeam_core::auth::AuthorizationExpiry),
    Renewable(Guard),
    Publication {
        connection: Guard,
        publication: Guard,
    },
}

impl EndpointGrant {
    fn stopped(&self) -> bool {
        match self {
            Self::Fixed(_) => false,
            Self::Renewable(guard) => guard.stopped(),
            Self::Publication {
                connection,
                publication,
            } => connection.stopped() || publication.stopped(),
        }
    }

    fn current(&self, unix_now: u64) -> bool {
        match self {
            Self::Fixed(expiry) => !expiry.is_expired_at(unix_now),
            Self::Renewable(guard) => guard.current(unix_now),
            Self::Publication {
                connection,
                publication,
            } => connection.current(unix_now) && publication.current(unix_now),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WritePermit {
    pub authority: Match,
    pub expires: Option<std::time::Instant>,
}

impl WritePermit {
    pub(crate) fn is_live(&self) -> bool {
        let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
            return false;
        };
        self.authority.is_live_at(now.as_secs())
            && self
                .expires
                .is_none_or(|deadline| Instant::now().into_std() < deadline)
    }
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
    pub(crate) fn samples_viewer(&self) -> bool {
        self.grant().cutoff().demand().is_some() && self.source().emission().projects_targets()
    }
    #[allow(
        clippy::disallowed_types,
        reason = "publish only changed allocator snapshots across workers"
    )]
    pub(crate) fn publish_viewer(&self, projection: Option<Viewer>) {
        if self.source().emission().independent_pictures()
            && self.0.viewer.load().as_deref() != projection.as_ref()
        {
            self.0.viewer.store(projection.map(Arc::new));
        }
        if let Some(viewer) = projection
            && let Some(mask) = std::num::NonZeroU32::new(viewer.projection.mask())
        {
            self.grant().cutoff().project(mask);
        }
    }
    // A routed viewer does not know the publisher aggregate. Neither a join,
    // a replacement binding nor an omitted original establishes picture loss.
    pub(crate) fn request_direct_entry(&self) -> bool {
        self.grant().cutoff().demand().is_none() && self.request_refresh()
    }

    pub(crate) fn picture_demand(&self) -> u32 {
        self.0
            .viewer
            .load()
            .as_deref()
            .map_or(0, |viewer| viewer.projection.mask())
    }

    pub(crate) fn request_acquisition(&self) -> bool {
        if self.source().emission().independent_pictures() {
            return false;
        }
        // A selected direct decoder may require a remote entry even if
        // its publisher sends no periodic IDR. The route owns that command.
        if self.grant().cutoff().demand().is_some() || !self.profile().is_video() {
            return self.request_refresh();
        }
        match &self.0.source.0.refresh {
            Some(RefreshSignal::Endpoint(endpoint)) => endpoint.request(
                PictureRequest::Pli,
                RefreshDemand::Acquisition(self.clone()),
            ),
            _ => false,
        }
    }

    pub(crate) fn settle_acquisition(&self) {
        let Some(RefreshSignal::Endpoint(endpoint)) = &self.0.source.0.refresh else {
            return;
        };
        let Some(slots) = endpoint.pending.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let Some(slot) = slots.first() else {
            return;
        };
        let mine = |demand: &RefreshDemand| matches!(demand, RefreshDemand::Acquisition(viewer) if viewer.id() == self.id());
        if slot.pli.load().is_none() {
            return;
        }
        let mut wake = false;
        slot.pli.rcu(|current| {
            wake = false;
            let batch = current.as_ref()?;
            if !batch.iter().any(|item| mine(item)) {
                return current.clone();
            }
            if batch.len() == 1 {
                return None;
            }
            // Replacing the snapshot can defeat an in-flight publisher drain.
            wake = true;
            #[expect(
                clippy::disallowed_types,
                reason = "publish the same immutable contributor snapshot as EndpointSignal::request, without the settled viewer"
            )]
            let remaining = Arc::new(batch.iter().filter(|item| !mine(item)).cloned().collect());
            Some(remaining)
        });
        if wake {
            endpoint.wake.wake_by_ref();
        }
    }

    pub(crate) fn request_refresh(&self) -> bool {
        // Local decoder acquisition uses the endpoint's refresh signal.
        // On a Fabric binding it is a refresh command, not picture loss.
        let kind = if self.grant().cutoff().demand().is_some() {
            PictureRequest::Fir
        } else {
            PictureRequest::Pli
        };
        self.request_picture(kind, None)
    }

    pub(crate) fn request_loss(&self) -> bool {
        self.request_picture(PictureRequest::Pli, None)
    }

    pub(crate) fn request_picture(
        &self,
        kind: PictureRequest,
        chain: Option<PictureChain>,
    ) -> bool {
        // A generic join or route callback cannot identify a damaged rank.
        if self.source().emission().independent_pictures() != chain.is_some() {
            return false;
        }
        let cutoff = self.grant().cutoff();
        if chain.is_none() && cutoff.demand().is_some() {
            if !self.profile().is_video() || !self.is_live_at(crate::clock::unix_now()) {
                return false;
            }
            let need = match kind {
                PictureRequest::Pli => Need::Loss,
                PictureRequest::Fir => Need::Refresh,
            };
            let authority = self.clone();
            return cutoff
                .request_picture(need, move || authority.is_live_at(crate::clock::unix_now()));
        }
        let demand = if let Some(chain) = chain {
            let Some(expires) = Instant::now().checked_add(MAX_AGE) else {
                return false;
            };
            RefreshDemand::Picture {
                viewer: self.clone(),
                chain,
                expires,
            }
        } else {
            RefreshDemand::Viewer(self.clone())
        };
        match &self.0.source.0.refresh {
            Some(RefreshSignal::Endpoint(endpoint)) => endpoint.request(kind, demand),
            _ => false,
        }
    }

    pub(crate) fn is_live_at(&self, unix_now: u64) -> bool {
        self.is_live() && self.grants_current(unix_now)
    }

    fn grants_current(&self, unix_now: u64) -> bool {
        self.source().grant_current(unix_now)
            && self.0.sink.grant_current(unix_now)
            && self.0.grant.current(unix_now)
    }

    // Either the submitting thread or the worker can arrive here first.
    // Both must agree on the same publication actor before proceeding.
    fn attach_import(&self) -> bool {
        let cutoff = self.grant().cutoff();
        !cutoff.is_import()
            || (self.source().is_imported()
                && cutoff.attach_import(self.profile(), self.source().clone()))
    }

    pub(crate) fn covers(&self, source: &Source, grant: &Grant) -> bool {
        self.0.source.same_installation(source) && self.0.grant.same_grant(grant)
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

    fn refuse_reservation(&self) {
        if self.transition(InstallState::Pending, InstallState::Refused)
            && let Some(lifecycle) = self.0.lifecycle.upgrade()
        {
            lifecycle.retire(Change::RetireMatch(self.clone()));
        }
    }

    pub(crate) fn revoke(&self) {
        let previous = self
            .0
            .state
            .swap(InstallState::Revoked as u8, Ordering::AcqRel);
        if previous == InstallState::Pending as u8 || previous == InstallState::Installed as u8 {
            self.0.sink.changed();
            if let Some(lifecycle) = self.0.lifecycle.upgrade() {
                lifecycle.retire(Change::RetireMatch(self.clone()));
            }
        }
    }

    pub(crate) fn owners_live(&self) -> bool {
        self.0.source.is_live() && self.0.sink.gate.is_live() && self.0.grant.is_live()
    }

    fn transition(&self, from: InstallState, to: InstallState) -> bool {
        if self
            .0
            .state
            .compare_exchange(from as u8, to as u8, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        self.0.sink.changed();
        true
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "fanout shares immutable packet bytes and DD evidence"
)]
pub(crate) struct Delivery {
    #[cfg(feature = "sim")]
    pub publication_worker: Option<usize>,
    pub authority: Match,
    pub packet: SharedPacket,
    pub fills_hole: bool,
    pub repair: Option<Box<pulsebeam_rtc::RepairMiss>>,
    pub dd: Option<Arc<Dd>>,
}

pub(crate) struct ViewerRepair {
    pub authority: Match,
    pub miss: pulsebeam_rtc::RepairMiss,
    pub sink: Sink,
}

impl ViewerRepair {
    pub(crate) fn submit(&self, packet: &SharedPacket) {
        if self.miss.scope().source_position() == Some(packet.position)
            && self.authority.is_live_at(crate::clock::unix_now())
            && self.authority.grant().allows(packet.selection())
        {
            let _ = self.sink.out.try_send(Delivery {
                #[cfg(feature = "sim")]
                publication_worker: None,
                authority: self.authority.clone(),
                packet: packet.clone(),
                fills_hole: false,
                repair: Some(Box::new(self.miss)),
                dd: None,
            });
        }
    }
}

pub(crate) struct Dd {
    pub frame: u64,
    pub qualified: Qualified,
    pub proof: FrameProof,
}

struct PublicationScope {
    publisher: Option<EndpointOwner>,
    gate: Gate,
    #[allow(
        clippy::disallowed_types,
        reason = "one independent slot count shared by ingress and reordered packets"
    )]
    available: AtomicUsize,
    #[allow(
        clippy::disallowed_types,
        reason = "each queued or resident import branch holds one member admission slot"
    )]
    import_slots: Option<AtomicUsize>,
}

impl PublicationScope {
    fn is_live(&self) -> bool {
        self.gate.is_live()
            && !self
                .publisher
                .as_ref()
                .is_some_and(|port| port.grant.stopped())
    }
}

struct IngressSlot {
    member: Option<u64>,
    source: Source,
    issued: u64,
    count: usize,
}

impl IngressSlot {
    fn acquire(source: &Source) -> Option<Self> {
        Self::reserve(source, 1)
    }
    fn reserve(source: &Source, count: usize) -> Option<Self> {
        if !source.authorized() {
            return None;
        }
        source
            .0
            .scope
            .available
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_sub(count)
            })
            .ok()?;
        Some(Self {
            member: None,
            issued: source.0.gate.fabric.next.load(Ordering::Relaxed),
            count,
            source: source.clone(),
        })
    }
}

impl Drop for IngressSlot {
    fn drop(&mut self) {
        self.source
            .0
            .scope
            .available
            .fetch_add(self.count, Ordering::Relaxed);
    }
}

enum Ingress {
    Install(Installed),
    Media(Media),
    Admitted(IngressSlot, Box<Fanout>),
    Picture(picture::Batch),
    Padding {
        slot: IngressSlot,
        position: u64,
        arrival: Instant,
    },
}

struct Media {
    audience: Option<Audience>,
    slot: IngressSlot,
    packet: SharedPacket,
}

struct LifecycleSender {
    ingress: Sender<Ingress>,
    queue: Sender<Change>,
    #[allow(clippy::disallowed_types, reason = "exact queue overflow cleanup hint")]
    dirty: Arc<AtomicBool>,
    #[allow(
        clippy::disallowed_types,
        reason = "one cutoff shared by the publication's encodings"
    )]
    scope: Arc<PublicationScope>,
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

enum Change {
    Install(Installed),
    RetireSource(SourceKey),
    RetireMatch(Match),
    Sweep,
}

struct Installed {
    #[cfg(feature = "sim")]
    receiver_worker: usize,
    authority: Match,
    out: Sender<Delivery>,
    attempt: Option<Box<subscriber::Attempt>>,
}

impl Drop for Installed {
    fn drop(&mut self) {
        let authority = &self.authority;
        if !authority.transition(InstallState::Pending, InstallState::Refused) {
            authority.transition(InstallState::Installed, InstallState::Revoked);
        }
        if authority.grant().cutoff().is_import()
            && let Some(slots) = &authority.source().0.scope.import_slots
        {
            slots.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Installed {
    fn resident(&self) -> bool {
        matches!(
            self.authority.install_state(),
            InstallState::Pending | InstallState::Installed
        ) && self.authority.owners_live()
    }
    fn pending(&self) -> bool {
        self.authority.install_state() == InstallState::Pending
            && self.authority.grants_current(crate::clock::unix_now())
    }
    fn activate(&mut self) -> bool {
        // Reserve fanout capacity before a member attempt can create Demand.
        if let Some(attempt) = self.attempt.take() {
            return attempt.submit(self.authority.clone());
        }
        if !self.authority.attach_import()
            || !self
                .authority
                .transition(InstallState::Pending, InstallState::Installed)
        {
            return false;
        }
        if self.authority.grant().cutoff().demand().is_none() {
            self.authority.request_acquisition();
        }
        true
    }
}

// Control and media have separate queues. An install must have been issued
// before enqueue AND applied before observation. Neither order implies the
// other, including when a repair inherits the limits of an earlier gap.
#[derive(Clone, Copy, Debug)]
struct Frontier {
    member: Option<u64>,
    issued: u64,
    applied: u64,
}

impl Frontier {
    fn min(self, other: Self) -> Self {
        Self {
            member: self.member.map(|n| n.min(other.member.unwrap_or(0))),
            issued: self.issued.min(other.issued),
            applied: self.applied.min(other.applied),
        }
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "one immutable image and DD snapshot across bounded fanout turns"
)]
struct Fanout {
    audience: Option<Audience>,
    source: SourceKey,
    selection: Option<Selection>,
    packet: SharedPacket,
    fills_hole: bool,
    dd: Option<Arc<Dd>>,
    frontier: Frontier,
    through: u64,
    gap: bool,
}

impl Fanout {
    // Return the proved local packet only to the audience admitted by the member.
    // A second trip through source history would consume the same N twice.
    fn route(mut self, source: &Source, cut: u64, image: OwnedPacket) {
        let Some(port) = source.worker().assigned().and_then(Weak::upgrade) else {
            return;
        };
        let source = source.clone();
        let arrival = self.packet.arrival;
        let complete = move |image: OwnedPacket, audience: Audience| {
            let Some(lifecycle) = source.0.lifecycle.upgrade() else {
                return;
            };
            let Some(slot) = IngressSlot::acquire(&source) else {
                return;
            };
            if source.emission().datagram_limit().is_none() {
                SharedPacket::make_mut(&mut self.packet).image = image;
            }
            self.audience = Some(audience);
            let _ = lifecycle
                .ingress
                .try_send(Ingress::Admitted(slot, Box::new(self)));
        };
        let _ = port.offer_at(cut, image, arrival, Some(Box::new(complete)));
    }

    fn advance(
        &mut self,
        publication: &mut Publication,
        budget: &mut usize,
        #[cfg(feature = "sim")] worker: usize,
    ) -> bool {
        let unix_now = crate::clock::unix_now();
        for (&ordinal, route) in publication
            .matches
            .range_mut((Excluded(self.through), Included(self.frontier.applied)))
            .take(*budget)
        {
            *budget = budget.saturating_sub(1);
            self.through = ordinal;
            let Installed { authority, out, .. } = route;
            if self
                .audience
                .as_ref()
                .is_some_and(|a| !a.includes(authority.grant().cutoff()))
                || (self.audience.is_none() && authority.grant().cutoff().is_import())
                || authority.id().get() > self.frontier.issued
                || !authority.is_live_at(unix_now)
                || !authority.grant().allows(self.selection)
                || (publication.source.emission().independent_pictures()
                    && self
                        .selection
                        .and_then(|s| s.select(authority.picture_demand()))
                        .is_none_or(|decision| {
                            decision.priority == pulsebeam_core::fabric::canonical::Priority::Prune
                        }))
            {
                continue;
            }
            if self.gap && authority.request_direct_entry() {
                self.gap = false;
            }
            let _ = out.try_send(Delivery {
                #[cfg(feature = "sim")]
                publication_worker: Some(worker),
                authority: authority.clone(),
                packet: self.packet.clone(),
                fills_hole: self.fills_hole,
                repair: None,
                dd: self.dd.clone(),
            });
        }
        *budget > 0 || self.through == self.frontier.applied
    }
}

struct Publication {
    source: Source,
    history: History,
    normalizer: pulsebeam_core::dd::publication::Normalizer,
    last_dd_refresh: Option<Instant>,
    admitted: pulsebeam_core::rtp_window::Receipts<64>,
    // The lifecycle index names an exact install, never a second delivery path.
    receivers: BTreeMap<ReceiverKey, u64>,
    matches: BTreeMap<u64, Installed>,
}

impl Publication {
    fn new(source: Source) -> Self {
        Self {
            source,
            history: History::default(),
            normalizer: Default::default(),
            last_dd_refresh: None,
            admitted: Default::default(),
            receivers: BTreeMap::new(),
            matches: BTreeMap::new(),
        }
    }

    fn normalize(&mut self, packet: &mut SharedPacket, proof: &mut Dd) -> Result<(), ()> {
        use pulsebeam_core::dd::{MAX_DD_LEN, publication::Failure};
        let mut raw = [0; MAX_DD_LEN];
        let len = match self.normalizer.encode(&mut proof.qualified, &mut raw) {
            Ok(len) => len,
            Err(Failure::Invalid) => return Err(()),
            Err(Failure::Retire) => {
                self.source.0.scope.gate.close();
                return Err(());
            }
        };
        let count = u8::try_from(proof.qualified.descriptor.frame_dependencies.dtis.len())
            .map_err(|_| ())?;
        let bytes = raw.get(..len).ok_or(())?;
        if packet
            .image
            .dependencies()
            .is_ok_and(|d| d.count() == count && d.bytes() == bytes)
        {
            return Ok(());
        }
        let image = packet.image.normalized_dd(count, bytes).map_err(|_| ())?;
        if image.rtp_plaintext_len() > self.source.0.packet_budget {
            return Err(());
        }
        SharedPacket::make_mut(packet).image = image;
        Ok(())
    }

    fn has_gap_before(&self, packet: &Packet, now: Instant) -> bool {
        self.history
            .gap_before(packet, &self.source.0, now)
            .is_some()
    }

    fn remove(&mut self, ordinal: u64, branches: &mut usize) {
        if let Some(route) = self.matches.remove(&ordinal) {
            self.receivers.remove(&route.authority.0.receiver);
            *branches = branches.saturating_sub(1);
        }
    }
}

struct Sweep {
    next: std::ops::Bound<SourceKey>,
    end: SourceKey,
    routes: Option<(u64, u64)>,
}

struct Held {
    ingress: Media,
    selection: Option<Selection>,
    frontier: Frontier,
    deadline: Instant,
}

pub(crate) struct Driver {
    #[cfg(feature = "sim")]
    worker: usize,
    affinity: Option<usize>,
    packets: Receiver<Ingress>,
    held: BTreeMap<(SourceKey, u64), Held>,
    changes: Receiver<Change>,
    sources: BTreeMap<SourceKey, Publication>,
    branches: usize,
    frontier: u64,
    prefetched: Option<u64>,
    picture: Option<(picture::Batch, Frontier)>,
    sweep: Option<Sweep>,
    fanout: Option<Fanout>,
    #[allow(
        clippy::disallowed_types,
        reason = "one cutoff shared by the publication's encodings"
    )]
    scope: Arc<PublicationScope>,
    #[allow(
        clippy::disallowed_types,
        reason = "inspect the exact overflow cleanup hint"
    )]
    dirty: Arc<AtomicBool>,
}

impl Driver {
    fn change(&mut self, change: Change) {
        match change {
            Change::Install(route) => self.install(route),
            Change::RetireSource(source) => self.retire_source(source),
            Change::RetireMatch(authority) => {
                if let Some(publication) = self.sources.get_mut(&authority.0.source.0.key)
                    && let Some(&ordinal) = publication.receivers.get(&authority.0.receiver)
                    && publication
                        .matches
                        .get(&ordinal)
                        .is_some_and(|route| route.authority.id() == authority.id())
                {
                    publication.remove(ordinal, &mut self.branches);
                }
            }
            Change::Sweep => {}
        }
    }

    fn retire_source(&mut self, source: SourceKey) {
        if let Some(publication) = self.sources.remove(&source) {
            self.branches = self.branches.saturating_sub(publication.matches.len());
        }
    }

    fn install(&mut self, route: Installed) {
        if !route.pending() {
            return;
        }
        let source = route.authority.source();
        let publication = self
            .sources
            .entry(source.0.key)
            .or_insert_with(|| Publication::new(source.clone()));
        let receiver = route.authority.0.receiver;
        if let Some(&ordinal) = publication.receivers.get(&receiver) {
            if publication
                .matches
                .get(&ordinal)
                .is_some_and(Installed::resident)
            {
                return;
            }
            publication.remove(ordinal, &mut self.branches);
        }
        if self.branches >= MAX_BRANCHES {
            self.dirty.store(true, Ordering::Release);
            return;
        }
        let Some(ordinal) = self.frontier.checked_add(1) else {
            return;
        };
        publication.receivers.insert(receiver, ordinal);
        let installed = publication.matches.entry(ordinal).or_insert(route);
        self.branches = self.branches.saturating_add(1);
        self.frontier = ordinal;
        if !installed.activate() {
            publication.remove(ordinal, &mut self.branches);
        } else {
            #[cfg(feature = "sim")]
            if !installed.authority.source().is_imported() {
                crate::sim_metrics::record_routing_counter(
                    if installed.receiver_worker == self.worker {
                        "direct_match_same_owner"
                    } else {
                        "direct_match_split_owners"
                    },
                );
            }
        }
    }

    fn sweep(&mut self) {
        if self.sweep.is_none() && self.dirty.swap(false, Ordering::AcqRel) {
            self.sweep = self.sources.last_key_value().map(|(&end, _)| Sweep {
                next: std::ops::Bound::Unbounded,
                end,
                routes: None,
            });
        }
        for _ in 0..SWEEP_BATCH {
            let Some(cursor) = &mut self.sweep else { break };
            let Some((&key, publication)) = self
                .sources
                .range_mut((cursor.next, Included(cursor.end)))
                .next()
            else {
                self.sweep = None;
                break;
            };
            let (through, end) = cursor
                .routes
                .take()
                .filter(|_| cursor.next == Included(key))
                .unwrap_or((0, self.frontier));
            cursor.next = Excluded(key);
            if !publication.source.is_live() {
                self.retire_source(key);
            } else if let Some((&ordinal, route)) = publication
                .matches
                .range((Excluded(through), Included(end)))
                .next()
            {
                if !route.resident() {
                    publication.remove(ordinal, &mut self.branches);
                }
                if ordinal < end {
                    cursor.next = Included(key);
                    cursor.routes = Some((ordinal, end));
                }
            }
        }
    }

    fn next_held(&self, now: Instant) -> Option<(Instant, SourceKey)> {
        self.held
            .iter()
            .map(|(&(key, _), held)| {
                let blocked = held.ingress.slot.source.is_live()
                    && self.sources.get(&key).is_some_and(|publication| {
                        publication.has_gap_before(&held.ingress.packet, now)
                    });
                (if blocked { held.deadline } else { now }, key)
            })
            .min()
    }

    fn release(&mut self, now: Instant) -> Option<Held> {
        let (due, key) = self.next_held(now)?;
        if due > now {
            return None;
        }
        let (&first, _) = self.held.range((key, 0)..=(key, u64::MAX)).next()?;
        self.held.remove(&first)
    }

    fn forward(&mut self, mut media: Media, now: Instant, observed: Frontier) {
        let source = &media.slot.source;
        let packet = &media.packet;
        if !source.authorized()
            || !packet.live(now)
            || (!source.is_imported()
                && (media.audience.is_some() || media.slot.member.is_some())
                    != source.worker().claimed())
            || packet.remote() != source.is_imported()
        {
            return;
        }
        if source.emission().independent_pictures() {
            if packet.image.dependencies().is_ok() {
                self.forward_fixed(source, media.packet, observed, media.audience);
            }
            return;
        }
        let key = source.0.key;
        self.sources
            .entry(key)
            .or_insert_with(|| Publication::new(source.clone()));
        // The inner RTP descriptor may be optional; only the outer
        // selection was authenticated for the routed subscription.
        let selection = packet.selection();
        if packet.remote() && source.emission().datagram_limit().is_some() {
            let Some(client) = source.emission().client_image(&packet.image) else {
                return;
            };
            SharedPacket::make_mut(&mut media.packet).image = client;
        }
        self.edge(media, selection, now, observed, false);
    }

    fn edge(
        &mut self,
        Media {
            slot,
            mut packet,
            mut audience,
        }: Media,
        mut selection: Option<Selection>,
        now: Instant,
        observed: Frontier,
        released: bool,
    ) {
        let source = &slot.source;
        let key = source.0.key;
        let Some(publication) = self.sources.get_mut(&key) else {
            return;
        };
        if slot.member.is_none()
            && publication.matches.is_empty()
            && (source.is_imported() || (source.0.refresh.is_none() && selection.is_some()))
        {
            return;
        }
        let mut frontier = if released {
            observed
        } else {
            // An arrival that fills a hole inherits the frontier of the packet
            // which exposed it, even if another installation has since won.
            let coordinate = (key, packet.position);
            let next = self.held.range(coordinate..=(key, u64::MAX)).next();
            if next.is_some_and(|(pending, _)| *pending == coordinate) {
                return;
            }
            let frontier = next.map_or(observed, |(_, held)| observed.min(held.frontier));
            // Give reordered primaries a chance before advancing DD context.
            // Only continuous whole-stream matches can fill a settled hole.
            if publication.has_gap_before(&packet, now) {
                // An admitted record can straddle a hop repair. Keep compact
                // suffixes in source order until their descriptor is provable.
                let wait = if packet.remote()
                    && source.emission().ordered
                    && packet.image.extensions().any(|ext| {
                        ext.kind == pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor
                    }) {
                    ORDERED_REORDER_WAIT
                } else {
                    REORDER_WAIT
                };
                let Some(deadline) = packet.deadline(wait) else {
                    return;
                };
                // A full window can still accept its missing head. Only
                // displace a held packet if another slot is actually needed.
                let limit = source.0.reorder_packets();
                let displaced = if self.held.len() == limit {
                    self.held
                        .range((key, 0)..coordinate)
                        .next()
                        .map(|(&first, _)| first)
                        .and_then(|first| self.held.remove(&first))
                } else {
                    None
                };
                if self.held.len() < limit {
                    self.held.insert(
                        coordinate,
                        Held {
                            ingress: Media {
                                slot,
                                packet,
                                audience,
                            },
                            frontier,
                            selection,
                            deadline,
                        },
                    );
                    let Some(first) = displaced else {
                        return;
                    };
                    packet = first.ingress.packet;
                    selection = first.selection;
                    audience = first.ingress.audience;
                    if !packet.usable(now) {
                        return;
                    }
                    first.frontier
                } else {
                    frontier
                }
            } else {
                frontier
            }
        };
        // Imported N gaps can be intentional selection, not picture loss.
        let gap = released && !packet.remote() && publication.has_gap_before(&packet, now);
        let emission = publication.source.emission();
        let needs_proof = !packet.remote() && selection.is_none();
        let mut datagram = None;
        if !packet.remote() && emission.datagram_limit().is_some() {
            let Some(client) = emission.client_image(&packet.image) else {
                return;
            };
            let original =
                std::mem::replace(&mut SharedPacket::make_mut(&mut packet).image, client);
            if needs_proof || frontier.member.is_some() {
                datagram = Some(original);
            }
        }
        let described = !packet.remote()
            && packet
                .image
                .extensions()
                .any(|e| e.kind == pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor);
        let export_proof =
            described || frontier.member.is_some() || !publication.matches.is_empty();
        let observed = publication.history.observe(
            &mut packet,
            &mut frontier,
            export_proof,
            &publication.source.0,
            now,
        );
        if described && (matches!(observed, Ok((None, false))) || gap && observed.is_err()) {
            if publication.last_dd_refresh.is_none_or(|last| {
                now.saturating_duration_since(last) >= crate::track::KEYFRAME_DEBOUNCE
            }) {
                publication.last_dd_refresh = Some(now);
                publication
                    .matches
                    .values()
                    .any(|route| route.authority.request_direct_entry());
            }
            return;
        }
        let Ok((mut dd, fills_hole)) = observed else {
            return;
        };
        if described && let Some(proof) = &mut dd {
            // An attachment can already expose a selection, but its template
            // IDs are still in the publisher's namespace.
            if emission.datagram_limit().is_none() {
                if publication.normalize(&mut packet, proof).is_err() {
                    return;
                }
                selection = packet.selection();
            }
            publication.last_dd_refresh = None;
        }
        // A reordered client fragment can arrive before its structure. Only
        // the publishing edge may qualify it from the ordered source evidence.
        // An imported original never depends on this pass.
        let qualified = if needs_proof && let Some(proof) = &dd {
            u8::try_from(proof.qualified.descriptor.frame_dependencies.dtis.len())
                .ok()
                .and_then(|count| {
                    datagram
                        .take()
                        .unwrap_or_else(|| packet.image.clone())
                        .with_target_count(count)
                        .ok()
                })
        } else {
            None
        };
        let selection = selection.or_else(|| {
            qualified
                .as_ref()?
                .dependencies()
                .ok()
                .map(Dependencies::selection)
        });

        let mut member = None;
        if let Some(cut) = frontier.member {
            let image = if needs_proof {
                let Some(image) = qualified else {
                    return;
                };
                image
            } else {
                datagram.unwrap_or_else(|| packet.image.clone())
            };
            member = Some((cut, image));
        } else if publication.matches.is_empty() {
            return;
        }
        let fanout = Fanout {
            audience,
            selection,
            source: publication.source.0.key,
            packet,
            fills_hole,
            dd: dd.map(Into::into),
            frontier,
            through: 0,
            gap,
        };
        if let Some((cut, image)) = member {
            fanout.route(&publication.source, cut, image);
        } else {
            self.fanout = Some(fanout);
        }
    }

    fn drain_fanout(&mut self, budget: &mut usize) -> bool {
        while let Some(fanout) = self.fanout.as_mut() {
            if self
                .sources
                .get_mut(&fanout.source)
                .is_some_and(|publication| {
                    publication.source.is_live()
                        && fanout.packet.usable(Instant::now())
                        && !fanout.advance(
                            publication,
                            budget,
                            #[cfg(feature = "sim")]
                            self.worker,
                        )
                })
            {
                return false;
            }
            self.fanout = None;
        }
        true
    }
}

impl Service for Driver {
    const KIND: pulsebeam_runtime::rt::ServiceKind =
        pulsebeam_runtime::rt::ServiceKind::Publication;

    #[cfg(feature = "sim")]
    fn placed(&mut self, _id: usize, worker: usize) {
        self.worker = worker;
    }
    fn affinity(&self) -> Option<usize> {
        self.affinity
    }

    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.scope.gate.is_live() {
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
            let now = Instant::now();
            if let Some(held) = self.release(now) {
                if held.ingress.slot.source.authorized() && held.ingress.packet.usable(now) {
                    self.edge(held.ingress, held.selection, now, held.frontier, true);
                }
            } else if let Some((batch, frontier)) = self.picture.take() {
                self.forward_picture(batch, frontier);
            } else if let Ok(ingress) = self.packets.try_recv() {
                // Another worker may have enqueued this packet during this turn.
                let observed = self.prefetched.take().unwrap_or(self.frontier);
                let now = Instant::now();
                match ingress {
                    Ingress::Install(route) => self.install(route),
                    Ingress::Picture(batch) => {
                        let frontier = Frontier {
                            issued: batch.slot.issued,
                            member: None,
                            applied: observed,
                        };
                        self.forward_picture(batch, frontier);
                    }
                    Ingress::Media(media) => {
                        let frontier = Frontier {
                            member: media.slot.member,
                            issued: media.slot.issued,
                            applied: observed,
                        };
                        self.forward(media, now, frontier);
                    }
                    Ingress::Admitted(slot, fanout) => {
                        if slot.source.authorized() && fanout.packet.live(now) {
                            self.fanout = Some(*fanout);
                        }
                    }
                    Ingress::Padding {
                        slot,
                        position,
                        arrival,
                    } => {
                        let source = &slot.source;
                        if source.authorized()
                            && now >= arrival
                            && now.saturating_duration_since(arrival) < MAX_AGE
                        {
                            self.sources
                                .entry(source.0.key)
                                .or_insert_with(|| Publication::new(source.clone()))
                                .history
                                .record_padding(position, arrival);
                        }
                    }
                }
            } else {
                break;
            }
        }
        self.drain_fanout(&mut fanout_budget);
        let lifecycle = pin!(self.changes.readable()).poll(cx);
        let ingress = pin!(self.packets.readable()).poll(cx);
        // Readiness moves one packet out of the ring. Later control turns
        // cannot add recipients while it waits behind an earlier fanout.
        if ingress == Poll::Ready(true) {
            self.prefetched.get_or_insert(self.frontier);
        }
        let deadline = self.next_held(Instant::now()).map(|(due, _)| due);
        if io.poll_deadline(cx, deadline).is_ready()
            || self.fanout.is_some()
            || self.picture.is_some()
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
        self.scope.gate.close();
        self.changes.close();
        while self.changes.try_recv().is_ok() {}
    }
}

#[cfg(test)]
pub(crate) fn turn(service: &mut pulsebeam_runtime::rt::ManagedService<Driver>) {
    assert!(
        pin!(service)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

#[cfg(test)]
mod tests;
