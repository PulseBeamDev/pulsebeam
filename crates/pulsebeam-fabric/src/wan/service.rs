//! Explicitly provisioned WAN socket owner. It only accepts packets from the
//! fixed peer path and delivers Fabric packets after exact local installation receipts.

use std::{
    collections::BTreeMap,
    io,
    net::SocketAddr,
    num::{NonZeroU32, NonZeroUsize},
};

use pulsebeam_core::fabric::{
    WireError,
    wan::{OmissionRun, Window},
};
use pulsebeam_link::{
    DeliveryTag, FabricIngress, LinkTime, LinkTx, NetworkId, ReceiveTime,
    wan::{self, Binding, Direction, Lease, Purpose, Staged, WindowSpec},
};
use pulsebeam_runtime::{net::UdpSocket, time::Instant};

use crate::media::timing::WindowTiming;

use super::{
    LiveNetworkChild, NetworkPacket, OwnedPacket,
    codec::FabricWanCodec,
    egress::{self, PendingTx, SendParent, SendPolicy, WanTx},
    live::MAX_BRANCHES,
    repair::{MediaRepairChild, RepairChild},
    socket,
};

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod fixture;
mod installation;
mod listener;
mod warm;

pub use installation::{ChildInstall, Commands, ReceiveCommand};
use installation::{Command, Pending};
pub use listener::{MAX_EPOCH_WINDOWS, Provisioner, Service};
pub use warm::{CachedPacket as WarmRepairPacket, WarmReceive};

const RECEIVE_BUDGET: usize = 32;

/// Adapts exact local destinations and received Fabric packets to the caller's Link lane.
/// Fabric still owns admission, delivery success, and cutoff of that lane.
pub trait Delivery: 'static {
    type Address: Copy + Eq + Send + 'static;
    type Frame: Send + 'static;

    fn tag(address: Self::Address) -> DeliveryTag;
    fn frame(ingress: FabricIngress, packet: NetworkPacket) -> Self::Frame;
}

#[derive(Clone, Copy)]
pub struct SocketPath {
    pub association: NetworkId,
    pub local: SocketAddr,
    pub peer: SocketAddr,
}

/// Optional receive instrumentation. The default service uses no observer.
pub trait SocketObserver: Sync {
    fn filter_datagram(
        &self,
        path: SocketPath,
        bytes: Box<[u8]>,
        ecn: Option<wan::Ecn>,
        route: &dyn Fn(NonZeroU32) -> Option<(Window, Purpose)>,
    ) -> Option<Box<[u8]>>;

    fn release_datagram(&self, path: SocketPath) -> Option<(Box<[u8]>, Option<wan::Ecn>)>;

    fn authenticated(
        &self,
        path: SocketPath,
        purpose: Purpose,
        window: Window,
        position: u64,
        packet: &OwnedPacket,
    );
    fn live_received(&self, path: SocketPath, packet: &NetworkPacket);
}

#[derive(Clone, Copy, Default)]
pub struct SocketHooks {
    pub observer: Option<&'static dyn SocketObserver>,
    pub opus_rejected: Option<fn(&OwnedPacket, &WireError)>,
    pub routing_counter: Option<fn(&'static str)>,
}

impl SocketHooks {
    fn codec(self) -> FabricWanCodec {
        self.opus_rejected
            .map_or_else(FabricWanCodec::default, FabricWanCodec::with_opus_observer)
    }
}

pub enum Error {
    Io(io::Error),
    Link(wan::Error),
    Binding,
    Capacity,
    ControllerClosed,
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => f.debug_tuple("Io").field(error).finish(),
            Self::Link(error) => f.debug_tuple("Link").field(error).finish(),
            Self::Binding => f.write_str("Binding"),
            Self::Capacity => f.write_str("Capacity"),
            Self::ControllerClosed => f.write_str("ControllerClosed"),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<wan::Error> for Error {
    fn from(error: wan::Error) -> Self {
        Self::Link(error)
    }
}

struct Destination<D: Delivery> {
    pub child: LiveNetworkChild<D::Address>,
    pub tx: LinkTx<D::Frame>,
}

#[derive(Clone)]
pub struct ReceiveActivity {
    last: pulsebeam_runtime::sync::watch::Sender<Option<Instant>>,
    protected: bool,
}

impl Default for ReceiveActivity {
    fn default() -> Self {
        Self::new(false)
    }
}

impl ReceiveActivity {
    pub fn new(protected: bool) -> Self {
        Self {
            last: pulsebeam_runtime::sync::watch::channel(None).0,
            protected,
        }
    }

    pub fn last_observed(&self) -> Option<Instant> {
        *self.last.borrow()
    }

    pub fn observed(&self) -> bool {
        self.last_observed().is_some()
    }
}

struct LiveReceive<D: Delivery> {
    window: Staged<Window>,
    projection_selected: bool,
    protected: bool,
    deadline: Option<wan::LiveDeadline>,
    activity: Option<ReceiveActivity>,
    timing: Option<WindowTiming>,
    destinations: Vec<Destination<D>>,
}

impl<D: Delivery> LiveReceive<D> {
    fn expires(&self) -> std::time::Instant {
        self.deadline
            .as_ref()
            .map_or_else(|| self.window.spec().expires, wan::LiveDeadline::expires)
    }
}

impl<D: Delivery> Drop for LiveReceive<D> {
    fn drop(&mut self) {
        fence_receive(self);
    }
}

struct RepairReceive<D: Delivery> {
    window: Staged<Window>,
    parent: LiveNetworkChild<D::Address>,
    ingress: pulsebeam_link::FabricIngress,
    tx: LinkTx<D::Frame>,
}

struct RepairReceiveSpec<A> {
    parent: LiveNetworkChild<A>,
    ingress: pulsebeam_link::FabricIngress,
    window: Window,
    position: u64,
    expires: Instant,
}

impl<D: Delivery> Drop for RepairReceive<D> {
    fn drop(&mut self) {
        fence_destination(&self.tx);
    }
}

struct WanHost<D: Delivery> {
    observer: Option<&'static dyn SocketObserver>,
    id: NetworkId,
    origin: Instant,
    socket: UdpSocket,
    driver: wan::Driver<FabricWanCodec, Window>,
    receives: BTreeMap<NonZeroU32, LiveReceive<D>>,
    warm: BTreeMap<NonZeroU32, warm::Active>,
    repairs: BTreeMap<NonZeroU32, RepairReceive<D>>,
    pending: BTreeMap<NonZeroU32, Pending<D>>,
    pending_capacity: usize,
    commands: Option<pulsebeam_queue::Receiver<Command<D>>>,
    egress: egress::Egress,
    lease: Option<Lease>,
}

impl<D: Delivery> WanHost<D> {
    fn attach(
        socket: UdpSocket,
        id: NetworkId,
        origin: Instant,
        driver: wan::Driver<FabricWanCodec, Window>,
        pending_capacity: usize,
        observer: Option<&'static dyn SocketObserver>,
    ) -> Self {
        Self {
            observer,
            id,
            origin,
            socket,
            driver,
            receives: BTreeMap::new(),
            warm: BTreeMap::new(),
            repairs: BTreeMap::new(),
            pending: BTreeMap::new(),
            pending_capacity,
            commands: None,
            egress: egress::Egress::default(),
            lease: None,
        }
    }

    fn binding(&self) -> Binding {
        self.driver.binding()
    }

    fn stage_live_receive(
        &mut self,
        now: Instant,
        expires: Instant,
        deadline: Option<wan::LiveDeadline>,
        timing: Option<WindowTiming>,
        destinations: Vec<Destination<D>>,
        activity: Option<ReceiveActivity>,
    ) -> Result<LiveReceive<D>, Error> {
        let first = destinations.first().ok_or(Error::Binding)?.child;
        let window = first.window.ok_or(Error::Binding)?;
        let protected = activity.as_ref().is_some_and(|activity| activity.protected);
        if (protected
            && (window.profile() != pulsebeam_core::fabric::Profile::H264
                || !first.emission.carries_video_dd()))
            || window.profile() != first.emission.profile()
            || window.emission() != first.emission.wire_profile().1
            || destinations.len() > MAX_BRANCHES
            || destinations.iter().enumerate().any(|(i, destination)| {
                let child = destination.child;
                child.ingress != first.ingress
                    || child.ingress.association != self.id
                    || child.ingress.purpose != pulsebeam_link::FabricPurpose::Live
                    || child.ingress.key.to_bytes() != window.ssrc().get().to_be_bytes()
                    || child.window != Some(window)
                    || child.incarnation != first.incarnation
                    || child.publication != first.publication
                    || child.emission != first.emission
                    || child.major != first.major
                    || child.revision != first.revision
                    || child.sequence_anchor != first.sequence_anchor
                    || destination.tx.local_delivery_tag() != Some(D::tag(child.destination))
                    || !destination.tx.is_live()
                    || self.receive_tx_in_use(&destination.tx)
                    || destinations
                        .iter()
                        .take(i)
                        .any(|earlier| earlier.child.destination == child.destination)
            })
        {
            return Err(Error::Binding);
        }
        let spec = WindowSpec {
            authority: first.incarnation,
            direction: Direction::Receive,
            start: window.start(),
            ssrc: window.ssrc(),
            purpose: Purpose::Live,
            expires: expires.into_std(),
        };
        let staged = self.driver.stage_with_deadline(
            now.into_std(),
            self.binding(),
            spec,
            window,
            deadline.clone(),
        )?;
        Ok(LiveReceive {
            window: staged,
            projection_selected: protected,
            protected,
            deadline,
            activity,
            timing: timing.filter(|point| point.position == first.sequence_anchor),
            destinations,
        })
    }

    fn stage_repair_receive(
        &mut self,
        now: Instant,
        parent: LiveNetworkChild<D::Address>,
        child: RepairChild<D::Address>,
        tx: LinkTx<D::Frame>,
    ) -> Result<RepairReceive<D>, Error> {
        let window = child.window.ok_or(Error::Binding)?;
        if !child.matches_parent(parent)
            || window.profile() != pulsebeam_core::fabric::Profile::Data
        {
            return Err(Error::Binding);
        }
        self.stage_exact_repair_receive(
            now,
            RepairReceiveSpec {
                parent,
                ingress: child.route.ingress,
                window,
                position: child.demand.sequence,
                expires: child.demand.expires,
            },
            tx,
        )
    }

    fn stage_media_repair_receive(
        &mut self,
        now: Instant,
        child: MediaRepairChild<D::Address>,
        tx: LinkTx<D::Frame>,
    ) -> Result<RepairReceive<D>, Error> {
        if !child.valid() {
            return Err(Error::Binding);
        }
        self.stage_exact_repair_receive(
            now,
            RepairReceiveSpec {
                parent: child.parent,
                ingress: child.ingress(),
                window: child.window,
                position: child.position,
                expires: child.expires,
            },
            tx,
        )
    }

    fn stage_exact_repair_receive(
        &mut self,
        now: Instant,
        route: RepairReceiveSpec<D::Address>,
        tx: LinkTx<D::Frame>,
    ) -> Result<RepairReceive<D>, Error> {
        self.fence_stale(now);
        let RepairReceiveSpec {
            parent,
            ingress,
            window,
            position,
            expires,
        } = route;
        if !tx.is_live()
            || tx.local_delivery_tag() != Some(D::tag(parent.destination))
            || !Self::has_live_parent(&self.receives, parent, &tx)
            || self.receive_tx_in_use(&tx)
            || parent
                .window
                .and_then(|window| self.receives.get(&window.ssrc()))
                .is_none_or(|live| expires.into_std() > live.expires())
        {
            return Err(Error::Binding);
        }
        let spec = WindowSpec {
            authority: parent.incarnation,
            direction: Direction::Receive,
            start: window.start(),
            ssrc: window.ssrc(),
            purpose: Purpose::Repair { position },
            expires: expires.into_std(),
        };
        let staged = self
            .driver
            .stage(now.into_std(), self.binding(), spec, window)?;
        Ok(RepairReceive {
            window: staged,
            parent,
            ingress,
            tx,
        })
    }

    fn has_live_parent(
        receives: &BTreeMap<NonZeroU32, LiveReceive<D>>,
        parent: LiveNetworkChild<D::Address>,
        repair_tx: &LinkTx<D::Frame>,
    ) -> bool {
        parent
            .window
            .and_then(|window| receives.get(&window.ssrc()))
            .is_some_and(|route| {
                route.destinations.iter().any(|destination| {
                    destination.child == parent
                        && destination.tx.is_live()
                        && &destination.tx != repair_tx
                })
            })
    }

    fn select_projection(
        &mut self,
        now: Instant,
        window: Window,
        incarnation: std::num::NonZeroU64,
    ) -> bool {
        window.profile() == pulsebeam_core::fabric::Profile::Vp9
            && self.receives.get_mut(&window.ssrc()).is_some_and(|route| {
                if route.window.descriptor() != window
                    || route.window.spec().authority != incarnation
                    || now.into_std() >= route.expires()
                    || !route
                        .destinations
                        .iter()
                        .any(|destination| destination.tx.is_live())
                {
                    return false;
                }
                route.projection_selected = true;
                true
            })
    }

    fn poll(&mut self, now: Instant) -> Result<(), Error> {
        let socket = &mut self.socket;
        let result = self.driver.tick(now.into_std(), &mut |destination, bytes| {
            socket::send(socket, destination, bytes, false)
        });
        self.fence_stale(now);
        result?;
        for _ in 0..RECEIVE_BUDGET {
            let Some(receiver) = &mut self.commands else {
                break;
            };
            match receiver.try_recv() {
                Ok(Command::Receive(command)) => self.install(now, command),
                Ok(Command::Send(install)) => self.install_send(now, *install),
                Ok(Command::Warm(install)) => {
                    if let Err(error) = self.install_warm(now, install) {
                        tracing::debug!(?error, "warm receive installation rejected");
                    }
                }
                Ok(Command::ForwardWarm(forward)) => self.forward_warm(now, *forward),
                Ok(Command::LookupWarm(lookup)) => self.lookup_warm(now, lookup),
                Ok(Command::SelectProjection {
                    window,
                    incarnation,
                    receipt,
                }) => {
                    let _ = receipt.send(self.select_projection(now, window, incarnation));
                }
                Err(pulsebeam_queue::TryRecvError::Empty) => break,
                Err(pulsebeam_queue::TryRecvError::Closed) => return Err(Error::ControllerClosed),
            }
        }
        self.advance_installations(now);
        let binding = self.binding();
        let local = self.socket.local_addr();
        let input = match self.socket.try_recv_batch() {
            Ok(batch) => batch
                .iter()
                .filter(|packet| packet.source == binding.peer && packet.destination == local)
                .take(RECEIVE_BUDGET)
                .map(|packet| {
                    (
                        Box::<[u8]>::from(packet.payload),
                        ReceiveTime {
                            monotonic: LinkTime::from_nanos(
                                u64::try_from(
                                    packet
                                        .received_at
                                        .monotonic
                                        .saturating_duration_since(self.origin)
                                        .as_nanos(),
                                )
                                .unwrap_or(u64::MAX),
                            ),
                            wall: Some(packet.received_at.wall),
                        },
                        packet.ecn.map(|ecn| match ecn {
                            pulsebeam_udp::Ecn::NotEct => wan::Ecn::NotEct,
                            pulsebeam_udp::Ecn::Ect1 => wan::Ecn::Ect1,
                            pulsebeam_udp::Ecn::Ect0 => wan::Ecn::Ect0,
                            pulsebeam_udp::Ecn::Ce => wan::Ecn::Ce,
                        }),
                    )
                })
                .collect::<Vec<_>>(),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        let path = self.path();
        for (bytes, observed, ecn) in input {
            let bytes = if let Some(observer) = self.observer {
                let Some(bytes) = observer.filter_datagram(path, bytes, ecn, &|label| {
                    self.receives
                        .get(&label)
                        .map(|route| route.window)
                        .or_else(|| self.repairs.get(&label).map(|route| route.window))
                        .map(|route| (route.descriptor(), route.spec().purpose))
                }) else {
                    continue;
                };
                bytes
            } else {
                bytes
            };
            self.receive_datagram(now, binding, &bytes, observed, ecn)?;
        }
        if let Some((bytes, ecn)) = self
            .observer
            .and_then(|observer| observer.release_datagram(path))
        {
            let elapsed = now.saturating_duration_since(self.origin);
            let observed = ReceiveTime {
                monotonic: LinkTime::from_nanos(
                    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
                ),
                wall: None,
            };
            self.receive_datagram(now, binding, &bytes, observed, ecn)?;
        }
        self.drain_media(now);
        Ok(())
    }

    fn receive_datagram(
        &mut self,
        now: Instant,
        binding: Binding,
        bytes: &[u8],
        observed: ReceiveTime,
        ecn: Option<wan::Ecn>,
    ) -> Result<(), Error> {
        let socket = &mut self.socket;
        let receives = &self.receives;
        let warm = &self.warm;
        let received = self.driver.receive_with_decoder(
            now.into_std(),
            binding,
            bytes,
            ecn,
            &mut |destination, payload| socket::send(socket, destination, payload, false),
            |codec, ticket, plaintext| {
                let selected = ticket.spec().purpose == Purpose::Live
                    && (receives
                        .get(&ticket.spec().ssrc)
                        .is_some_and(|route| route.window == ticket && route.projection_selected)
                        || warm
                            .get(&ticket.spec().ssrc)
                            .is_some_and(|route| route.window == ticket));
                codec.decode_live(ticket.descriptor(), plaintext, selected)
            },
        );
        self.sync_lease(now);
        match received {
            Ok(Some(image)) => self.deliver(image, observed, now),
            Err(error) if self.driver.is_closed() => return Err(error.into()),
            _ => {}
        }
        Ok(())
    }

    fn path(&self) -> SocketPath {
        SocketPath {
            association: self.id,
            local: self.socket.local_addr(),
            peer: self.binding().peer,
        }
    }

    async fn drive(
        &mut self,
        shutdown: &pulsebeam_runtime::sync::CancellationToken,
    ) -> Result<(), Error> {
        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }
            match self.poll(Instant::now()) {
                Ok(()) => {}
                Err(Error::ControllerClosed) => return Ok(()),
                Err(error) => return Err(error),
            }
            pulsebeam_runtime::select! {
                _ = shutdown.cancelled() => return Ok(()),
                ready = self.ready() => ready?,
            }
            pulsebeam_runtime::rt::yield_now().await;
        }
    }

    fn install_send(&mut self, now: Instant, install: egress::Install) {
        self.egress
            .install_send(now, self.origin, &mut self.driver, install);
    }

    fn drain_media(&mut self, now: Instant) {
        self.egress
            .drain_media(now, self.origin, &mut self.driver, &mut self.socket);
        self.sync_lease(now);
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.driver
            .next_deadline()
            .into_iter()
            .chain(self.pending.values().map(Pending::expires))
            .chain(self.egress.next_deadline())
            .chain(self.receives.values().map(LiveReceive::expires))
            .chain(self.warm.values().map(warm::Active::expires))
            .chain(
                self.repairs
                    .values()
                    .map(|route| route.window.spec().expires),
            )
            .min()
            .map(Instant::from_std)
    }

    async fn ready(&mut self) -> Result<(), Error> {
        let deadline = self.next_deadline();
        let blocked = self.driver.control_write_blocked() || self.egress.socket_write_blocked();
        let timer = async {
            if let Some(deadline) = deadline {
                pulsebeam_runtime::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let writable = async {
            if blocked {
                self.socket.writable().await
            } else {
                std::future::pending().await
            }
        };
        let commands = async {
            if let Some(commands) = &mut self.commands {
                let _ = commands.readable().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let receipts = std::future::poll_fn(|cx| {
            if self
                .pending
                .values_mut()
                .any(|pending| pending.poll_ready(cx).is_ready())
            {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        });
        pulsebeam_runtime::select! {
            result = self.socket.readable() => result.map_err(Error::from),
            result = writable => result.map_err(Error::from),
            _ = self.driver.control_readable() => Ok(()),
            _ = commands => Ok(()),
            _ = self.egress.readable() => Ok(()),
            _ = receipts => Ok(()),
            _ = timer => Ok(()),
        }
    }

    fn deliver(
        &mut self,
        image: wan::Received<(OwnedPacket, Option<OmissionRun>), Window>,
        observed: ReceiveTime,
        now: Instant,
    ) {
        let spec = image.route.spec();
        if let Some(warm) = self
            .warm
            .get_mut(&spec.ssrc)
            .filter(|warm| warm.window == image.route)
        {
            warm.deliver(now, image);
            return;
        }
        let (packet, omitted) = image.packet;
        let image = wan::Received {
            packet,
            route: image.route,
            expires: image.expires,
            position: image.position,
        };
        let path = self.path();
        if let Some(observer) = self.observer {
            observer.authenticated(
                path,
                spec.purpose,
                image.route.descriptor(),
                image.position,
                &image.packet,
            );
        }
        let expiry = Instant::from_std(image.expires).saturating_duration_since(self.origin);
        let expires = LinkTime::from_nanos(u64::try_from(expiry.as_nanos()).unwrap_or(u64::MAX));
        let handoff = |tx: &LinkTx<D::Frame>, ingress, image| {
            tx.try_send_received(D::frame(ingress, image), observed, expires)
                .is_ok()
        };
        match spec.purpose {
            Purpose::Live => {
                let Some(route) = self
                    .receives
                    .get_mut(&spec.ssrc)
                    .filter(|route| route.window == image.route)
                else {
                    return;
                };
                let mut frame: NetworkPacket = image.into();
                if let Some(observer) = self.observer {
                    observer.live_received(path, &frame);
                }
                frame.omitted = omitted;
                if route.protected {
                    tracing::trace!(target: "pulsebeam_protection", position = frame.position, timestamp = frame.packet.header().timestamp, ?omitted, "protected viewer authenticated");
                }
                frame.capture = route.timing.and_then(|timing| {
                    timing.capture_for(
                        frame.window.profile(),
                        frame.position,
                        frame.packet.header().timestamp,
                    )
                });
                let mut complete = true;
                for destination in &route.destinations {
                    complete &= handoff(&destination.tx, destination.child.ingress, frame.clone());
                }
                if complete {
                    if let Some(activity) = &route.activity {
                        activity.last.send_replace(Some(now));
                    }
                    if !route.protected {
                        route.activity = None;
                    }
                }
            }
            Purpose::Repair { position } => {
                let Some(repair) = self.repairs.get(&spec.ssrc).filter(|repair| {
                    repair.window == image.route
                        && position == image.position
                        && Self::has_live_parent(&self.receives, repair.parent, &repair.tx)
                }) else {
                    return;
                };
                handoff(&repair.tx, repair.ingress, image.into());
            }
        }
    }

    fn sync_lease(&mut self, now: Instant) {
        if self.lease != self.driver.lease(now.into_std()) {
            self.fence_stale(now);
        }
    }

    fn fence_stale(&mut self, now: Instant) {
        let lease = self.driver.lease(now.into_std());
        let before = std::mem::replace(&mut self.lease, lease);
        if before != lease {
            tracing::debug!(epoch = self.id.epoch(), endpoint = %self.binding().peer, qualified = lease.is_some(), "Fabric WAN path qualification changed");
        }
        let changed = before.is_some() && before != lease;
        self.egress.fence_stale(&mut self.driver, now, changed);
        self.receives.retain(|_, route| {
            if changed
                || now.into_std() >= route.expires()
                || route
                    .destinations
                    .iter()
                    .all(|destination| !destination.tx.is_live())
            {
                fence_receive(route);
                self.driver.retire(route.window);
                false
            } else {
                true
            }
        });
        self.warm.retain(|_, warm| {
            if changed || !warm.live(now) {
                self.driver.retire(warm.window);
                false
            } else {
                true
            }
        });
        self.repairs.retain(|_, repair| {
            if changed
                || now.into_std() >= repair.window.spec().expires
                || !repair.tx.is_live()
                || !Self::has_live_parent(&self.receives, repair.parent, &repair.tx)
            {
                fence_destination(&repair.tx);
                self.driver.retire(repair.window);
                false
            } else {
                true
            }
        });
    }
}

fn command_channel<D: Delivery>(
    id: NetworkId,
    routing_counter: Option<fn(&'static str)>,
) -> (
    Commands<D>,
    pulsebeam_queue::Receiver<Command<D>>,
    egress::MediaInbox,
) {
    let (sender, receiver) = pulsebeam_queue::bounded(const { NonZeroUsize::new(16).unwrap() });
    let (media, inbox, budget) = egress::media_channels(routing_counter);
    (Commands::new(id, sender, media, budget), receiver, inbox)
}

fn fence_receive<D: Delivery>(route: &LiveReceive<D>) {
    for destination in &route.destinations {
        fence_destination(&destination.tx);
    }
}

fn fence_destination<F>(tx: &LinkTx<F>) {
    if let Some(fence) = tx.local_cutoff() {
        fence.fence();
    }
}
