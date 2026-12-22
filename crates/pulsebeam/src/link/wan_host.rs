//! Explicitly provisioned WAN socket owner. It only accepts packets from the
//! fixed peer path and publishes only after exact installation receipts.

use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::SocketAddr,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
};

use pulsebeam_core::fabric::OwnedPacket;
use pulsebeam_core::{
    fabric::wan::MediaBinding,
    rtp_nack::{NackSchedule, Timing},
};
use pulsebeam_link::{
    NetworkId,
    wan::{
        self, Binding, BindingSpec, Direction, Lease, Purpose, SocketOutcome, Staged, Submission,
    },
};
use pulsebeam_runtime::time::Instant;
use pulsebeam_udp::{BindOptions, SendStop, UdpSocket};

use crate::fabric::{InputDomain, LiveInput};

mod egress;
mod installation;
#[cfg(test)]
pub(crate) use installation::ReceiveGate;
mod service;
#[cfg(test)]
pub(crate) use egress::{ParentSend, SendFixture};
pub(crate) use egress::{PendingTx, RefreshRequest, SendAck, SendParent, SendPolicy, WanTx};
use installation::Command;
pub(crate) use installation::{Commands, ReceiveCommand, RefreshPort, ReturnPath};
pub(crate) use service::{MAX_EPOCH_BINDINGS, Provisioner, Service};

const RECEIVE_BUDGET: usize = 32;

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests;

pub(crate) enum Error {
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

#[derive(Clone)]
pub(crate) struct ReceiveActivity {
    last: pulsebeam_runtime::sync::watch::Sender<Option<Instant>>,
    protected: bool,
}

impl Default for ReceiveActivity {
    fn default() -> Self {
        Self::new(false)
    }
}

impl ReceiveActivity {
    pub(crate) fn new(protected: bool) -> Self {
        Self {
            last: pulsebeam_runtime::sync::watch::channel(None).0,
            protected,
        }
    }

    pub(crate) fn last_observed(&self) -> Option<Instant> {
        *self.last.borrow()
    }

    pub(crate) fn observed(&self) -> bool {
        self.last_observed().is_some()
    }
}

struct LiveReceive {
    publication: installation::BoundImport,
    media_binding: Staged,
    last_pli: Option<Instant>,
    domain: InputDomain,
    deadline: wan::LiveDeadline,
    activity: Option<ReceiveActivity>,
    timing: Option<pulsebeam_clock::deadline::PacketTiming>,
    input: LiveInput,
    path: ReturnPath,
    repair: Option<ReceiveRepair>,
}

struct Waiter {
    cutoff: pulsebeam_link::BindingCutoff,
    target: crate::fabric::ViewerRepair,
}

impl Waiter {
    fn live(&self, now: Instant) -> bool {
        self.cutoff.is_live() && self.target.live(now)
    }
}

struct ReceiveRepair {
    alias: NonZeroU32,
    // Only authenticated primaries establish the loss frontier or name a viewer repair.
    originals: BTreeMap<u64, u64>,
    schedule: NackSchedule,
    waiters: crate::fabric::RepairWaiters<{ egress::PACKETS_PER_FLOW }>,
}

impl ReceiveRepair {
    fn new(alias: NonZeroU32, reorder: std::time::Duration) -> Self {
        Self {
            alias,
            originals: BTreeMap::new(),
            waiters: Default::default(),
            schedule: NackSchedule::new(Timing {
                reorder,
                retry: std::time::Duration::from_millis(60),
                attempts: 4,
            }),
        }
    }

    fn request(
        &mut self,
        now: Instant,
        position: u64,
        expires: std::time::Instant,
        waiter: Waiter,
    ) -> bool {
        let Some((&highest, _)) = self.originals.last_key_value() else {
            return false;
        };
        let Some((&hop, _)) = self.originals.iter().rev().find(|&(_, &n)| n == position) else {
            return false;
        };
        self.waiters.request(
            now,
            Some(waiter.cutoff),
            crate::fabric::RepairRequest {
                position,
                target: waiter.target,
            },
            |p| self.originals.values().any(|&n| n == p),
            || self.schedule.request(highest, hop, now.into_std(), expires),
        )
    }

    fn poll(&mut self, now: std::time::Instant) -> Option<(u16, u16)> {
        self.schedule.poll_authorized(now, |hop| {
            self.originals
                .get(&hop)
                .is_some_and(|&n| self.waiters.authorized(Instant::from_std(now), n))
        })
    }

    fn observe(
        &mut self,
        now: std::time::Instant,
        hop: u64,
        original: u64,
        expires: std::time::Instant,
    ) {
        let expires = now
            .checked_add(crate::fabric::MAX_REPAIR_LIFETIME)
            .map_or(expires, |limit| expires.min(limit));
        self.schedule.observe(
            self.originals.last_key_value().map(|(&high, _)| high),
            hop,
            now,
            Some(expires),
        );
        self.originals.insert(hop, original);
        if self.originals.len() > NackSchedule::WINDOW {
            self.originals.pop_first();
        }
    }

    fn recovered(&mut self, hop: u64, original: u64) -> bool {
        if self.originals.get(&hop).is_some_and(|&n| n != original) {
            return false;
        }
        self.schedule.fill(hop);
        true
    }
}

impl LiveReceive {
    fn expires(&self) -> std::time::Instant {
        self.deadline.expires()
    }
}

impl Drop for LiveReceive {
    fn drop(&mut self) {
        fence_receive(self);
    }
}

struct Datagram {
    bytes: Box<[u8]>,
    arrival: Instant,
    ecn: Option<wan::Ecn>,
}

pub(crate) struct WanHost {
    id: NetworkId,
    origin: Instant,
    input: VecDeque<Datagram>,
    socket: UdpSocket,
    driver: wan::Driver,
    receives: BTreeMap<NonZeroU32, LiveReceive>,

    commands: Option<pulsebeam_queue::Receiver<Command>>,
    egress: egress::Egress,
    lease: Option<Lease>,
}

async fn bind_socket(address: SocketAddr) -> io::Result<pulsebeam_udp::BoundUdpSocket> {
    let mut options = BindOptions::new(address);
    options.max_datagram_bytes = wan::MAX_DATAGRAM_BYTES;
    options.receive_ecn = true;
    options.nonfragmenting_max_datagram_bytes = u16::try_from(wan::MAX_DATAGRAM_BYTES)
        .ok()
        .and_then(NonZeroU16::new);
    #[cfg(feature = "sim")]
    let socket = pulsebeam_runtime::net::bind_directed_udp_socket(options).await?;
    #[cfg(not(feature = "sim"))]
    let socket = pulsebeam_udp::bind(options).await?;
    Ok(socket)
}

impl WanHost {
    fn attach(socket: UdpSocket, id: NetworkId, origin: Instant, driver: wan::Driver) -> Self {
        Self {
            id,
            origin,
            input: VecDeque::new(),
            socket,
            driver,
            receives: BTreeMap::new(),

            commands: None,
            egress: egress::Egress::default(),
            lease: None,
        }
    }

    pub(crate) fn binding(&self) -> Binding {
        self.driver.binding()
    }

    fn submit(
        &mut self,
        now: Instant,
        prepared: wan::Prepared,
        reserve_bytes: usize,
    ) -> Submission {
        let socket = &mut self.socket;
        let ect0 = socket.supports_ect0() && self.driver.ecn_marking_allowed();
        let result = self.driver.submit(
            now.into_std(),
            prepared,
            reserve_bytes,
            &mut |destination, bytes| send(socket, destination, bytes, ect0),
        );
        self.sync_lease(now);
        result
    }

    pub(crate) fn prepare(
        &mut self,
        now: Instant,
        staged: Staged,
        packet: &OwnedPacket,
    ) -> Result<wan::Prepared, Error> {
        self.driver
            .prepare(now.into_std(), staged, packet)
            .map_err(|error| {
                #[cfg(feature = "sim")]
                if matches!(error, wan::Error::Wire(_)) && packet.header().profile == pulsebeam_core::fabric::Profile::Opus {
                    crate::sim_metrics::record_routing_counter("fabric_wan_opus_encode_rejected");
                    tracing::debug!(?error, source_bytes = ?packet.source_protected_bytes(), plaintext_bytes = packet.rtp_plaintext_len(), "WAN Opus encoding rejected");
                }
                Error::from(error)
            })
    }

    pub(crate) fn poll(&mut self, now: Instant) -> Result<(), Error> {
        let socket = &mut self.socket;
        let result = self.driver.tick(now.into_std(), &mut |destination, bytes| {
            send(socket, destination, bytes, false)
        });
        self.fence_stale(now);
        result?;
        for _ in 0..RECEIVE_BUDGET {
            let Some(receiver) = &mut self.commands else {
                break;
            };
            match receiver.try_recv() {
                #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
                Ok(Command::CheckLease(receipt)) => {
                    let _ = receipt.send(self.lease.is_some());
                }
                Ok(Command::Receive(command)) => self.install(now, *command),
                Ok(Command::Send(install)) => self.install_send(now, *install),
                Ok(Command::Pli(request)) => self.send_pli(now, *request),
                Ok(Command::NackUpstream(miss)) => self.coalesce_upstream(now, *miss),
                Err(pulsebeam_queue::TryRecvError::Empty) => break,
                Err(pulsebeam_queue::TryRecvError::Closed) => return Err(Error::ControllerClosed),
            }
        }

        let binding = self.binding();
        let local = self.socket.local_addr();
        // Retain at most one kernel batch. GRO can yield more logical
        // datagrams than we can authenticate in a turn.
        if self.input.is_empty() {
            match self.socket.try_recv_batch() {
                Ok(batch) => self.input.extend(
                    batch
                        .iter()
                        .filter(|packet| {
                            packet.source == binding.peer && packet.destination == local
                        })
                        .map(|packet| Datagram {
                            bytes: packet.payload.into(),
                            arrival: packet.received_at.monotonic,
                            ecn: packet.ecn.map(|ecn| match ecn {
                                pulsebeam_udp::Ecn::NotEct => wan::Ecn::NotEct,
                                pulsebeam_udp::Ecn::Ect1 => wan::Ecn::Ect1,
                                pulsebeam_udp::Ecn::Ect0 => wan::Ecn::Ect0,
                                pulsebeam_udp::Ecn::Ce => wan::Ecn::Ce,
                            }),
                        }),
                ),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        for _ in 0..RECEIVE_BUDGET {
            let Some(Datagram {
                bytes,
                arrival,
                ecn,
            }) = self.input.pop_front()
            else {
                break;
            };
            #[cfg(feature = "sim")]
            let Some(bytes) = self.filter_simulated_loss(local, binding.peer, bytes, ecn) else {
                continue;
            };
            self.receive_datagram(now, binding, &bytes, arrival, ecn)?;
        }
        #[cfg(feature = "sim")]
        if crate::sim_metrics::wan_repair::active(binding.peer, local)
            && let Some((bytes, ecn)) = crate::sim_metrics::wan_repair::release_original(self.id)
        {
            self.receive_datagram(now, binding, &bytes, now, ecn)?;
        }
        self.send_pending_nacks(now);
        self.drain_media(now);
        Ok(())
    }

    fn feedback_route(
        receives: &mut BTreeMap<NonZeroU32, LiveReceive>,
        primary: NonZeroU32,
        binding: pulsebeam_link::BindingId,
        matches: impl Fn(LiveInput) -> bool,
    ) -> Option<&mut LiveReceive> {
        receives.get_mut(&primary).filter(|route| {
            route.path.cutoff.id() == binding
                && route.path.cutoff.is_live()
                && route.input.media_binding == route.media_binding.descriptor()
                && matches(route.input)
        })
    }

    fn send_pli(&mut self, now: Instant, request: installation::Pli) {
        let Some(route) = Self::feedback_route(
            &mut self.receives,
            request.input.media_binding.ssrc(),
            request.binding,
            |input| input == request.input,
        ) else {
            return;
        };
        if now.into_std() >= route.expires()
            || now >= request.expires
            || !request.downstream.live_at(now)
        {
            return;
        }
        let (primary, last) = (route.media_binding, &mut route.last_pli);
        if last.is_some_and(|last| {
            now.saturating_duration_since(last) < crate::track::KEYFRAME_DEBOUNCE
        }) {
            return;
        }
        let socket = &mut self.socket;
        if self
            .driver
            .send_pli(now.into_std(), primary, &mut |destination, bytes| {
                send(socket, destination, bytes, false)
            })
            .unwrap_or(false)
        {
            tracing::debug!(peer=?self.id,media_binding=?primary.descriptor(), "Submitted upstream WAN PLI");
            *last = Some(now);
        }
    }

    fn coalesce_upstream(&mut self, now: Instant, miss: installation::UpstreamMiss) {
        if !miss.waiter.live(now) {
            return;
        }
        #[cfg(feature = "sim")]
        let id = self.id;
        let Some(route) = Self::feedback_route(
            &mut self.receives,
            miss.media_binding.ssrc(),
            miss.waiter.cutoff.id(),
            |input| input.media_binding == miss.media_binding,
        ) else {
            return;
        };
        let expires = route.expires().min(miss.waiter.target.expires().into_std());
        if let Some(repair) = &mut route.repair
            && repair.request(now, miss.position, expires, miss.waiter)
        {
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_wan_miss((id, route.media_binding), miss.position);
        }
    }

    fn send_pending_nacks(&mut self, now: Instant) {
        let now = now.into_std();
        let socket = &mut self.socket;
        for (ticket, pair) in self
            .receives
            .values_mut()
            .filter_map(|route| {
                if now >= route.expires() || !route.path.cutoff.is_live() {
                    return None;
                }
                Some((route.media_binding, route.repair.as_mut()?.poll(now)?))
            })
            .take(RECEIVE_BUDGET)
        {
            let sent = self
                .driver
                .send_nack(now, ticket, pair, &mut |destination, bytes| {
                    send(socket, destination, bytes, false)
                });
            tracing::debug!(target: "pulsebeam::link::wan_host::repair", media_binding = ?ticket.descriptor(), ?pair, ?sent, "WAN NACK");
        }
    }

    fn receive_datagram(
        &mut self,
        now: Instant,
        binding: Binding,
        bytes: &[u8],
        arrival: Instant,
        ecn: Option<wan::Ecn>,
    ) -> Result<(), Error> {
        let socket = &mut self.socket;
        let received = self.driver.receive(
            now.into_std(),
            binding,
            bytes,
            ecn,
            &mut |destination, payload| send(socket, destination, payload, false),
        );
        self.sync_lease(now);
        match received {
            Ok(Some(wan::Ingress::Media(image))) => {
                #[cfg(feature = "sim")]
                if crate::sim_metrics::wan_repair::active(binding.peer, self.socket.local_addr()) {
                    crate::sim_metrics::wan_repair::authenticated(
                        self.id,
                        image.route.descriptor(),
                        image.packet.header().position.get(),
                        &image.packet,
                        image.repaired.then_some(bytes),
                    );
                }
                self.deliver(image, arrival, now);
            }
            Ok(Some(wan::Ingress::Feedback(requests))) => {
                #[cfg(feature = "sim")]
                for request in &requests {
                    let wan::Feedback::Nack(request) = request else {
                        continue;
                    };
                    let media_binding = request.primary().descriptor();
                    if media_binding.profile() == pulsebeam_core::fabric::Profile::H264 {
                        crate::sim_metrics::wan_repair::protected_nack(
                            (self.socket.local_addr(), binding.peer),
                            media_binding.ssrc(),
                            request.position(),
                        );
                    }
                    crate::sim_metrics::record_wan_nack(
                        (self.socket.local_addr().ip(), binding.peer.ip()),
                        media_binding,
                        request.position(),
                    );
                }
                self.dispatch_feedback(now, requests);
            }
            Err(error) if self.driver.is_closed() => return Err(error.into()),
            _ => {}
        }
        Ok(())
    }

    #[cfg(feature = "sim")]
    fn filter_simulated_loss(
        &self,
        local: SocketAddr,
        peer: SocketAddr,
        bytes: Box<[u8]>,
        ecn: Option<wan::Ecn>,
    ) -> Option<Box<[u8]>> {
        use crate::sim_metrics::{self, wan_repair};
        use pulsebeam_core::fabric::Profile;

        let edge = (peer.ip(), local.ip());
        let media_probe = wan_repair::active(peer, local);
        let protected_probe = wan_repair::protected_edge(peer, local);
        if !media_probe && !protected_probe && !sim_metrics::wan_loss_armed(edge) {
            return Some(bytes);
        }
        let [0x80 | 0x90, pt, hi, lo, t0, t1, t2, t3, a, b, c, d, ..] = bytes.as_ref() else {
            return Some(bytes);
        };
        let Some(label) = NonZeroU32::new(u32::from_be_bytes([*a, *b, *c, *d])) else {
            return Some(bytes);
        };
        let timestamp = u32::from_be_bytes([*t0, *t1, *t2, *t3]);
        let sequence = u16::from_be_bytes([*hi, *lo]);
        if media_probe && wan_repair::drop_first_rtx(self.id, label, sequence, timestamp) {
            return None;
        }
        if protected_probe && wan_repair::block_protected_rtx((peer, local), label, timestamp) {
            return None;
        }
        let Some(route) = self.receives.get(&label) else {
            return Some(bytes);
        };
        let media_binding = route.media_binding.descriptor();
        if pt & 0x7f != media_binding.payload_types()[0] {
            return Some(bytes);
        }
        // Fault injection only: the clear RTP extension identifies the original
        // before the network drops it. Admission still requires authenticated SRTP.
        let Some(position) = sim_metrics::wan_repair::original_position(&bytes) else {
            return Some(bytes);
        };
        match media_binding.profile() {
            Profile::Opus | Profile::Vp9 if media_probe => {
                let Some(rtx) = route.repair.as_ref() else {
                    return Some(bytes);
                };
                wan_repair::filter(
                    self.id,
                    bytes,
                    ecn,
                    media_binding,
                    position,
                    timestamp,
                    rtx.alias,
                )
            }
            Profile::H264
                if protected_probe
                    && wan_repair::protected_loss(
                        (peer, local),
                        self.id,
                        route.domain,
                        position,
                        timestamp,
                        (label, route.repair.as_ref()?.alias, sequence),
                    ) =>
            {
                None
            }
            _ if sim_metrics::drop_wan_primary(edge, position) => None,
            _ => Some(bytes),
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

    fn next_deadline(&self) -> Option<Instant> {
        self.driver
            .next_deadline()
            .into_iter()
            .chain(self.egress.next_deadline())
            .chain(self.receives.values().map(LiveReceive::expires))
            .chain(
                self.receives
                    .values()
                    .filter_map(|route| route.repair.as_ref()?.schedule.next_deadline()),
            )
            .min()
            .map(Instant::from_std)
    }

    async fn ready(&mut self) -> Result<(), Error> {
        if !self.input.is_empty() {
            return Ok(());
        }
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

        pulsebeam_runtime::select! {
            result = self.socket.readable() => result.map_err(Error::from),
            result = writable => result.map_err(Error::from),
            _ = self.driver.control_readable() => Ok(()),
            _ = commands => Ok(()),
            _ = self.egress.readable() => Ok(()),

            _ = timer => Ok(()),
        }
    }

    fn deliver(&mut self, image: wan::Received, arrival: Instant, now: Instant) {
        let spec = image.route.spec();
        let packet = image.packet;
        let position = packet.header().position.get();
        // The kernel receive timestamp can follow the start of this turn.
        let now = now.max(arrival);
        #[cfg(feature = "sim")]
        if image.repaired {
            crate::sim_metrics::record_wan_rtx(
                (self.binding().peer.ip(), self.socket.local_addr().ip()),
                (self.id, image.route),
                position,
            );
        }
        let deadline = Instant::from_std(image.expires);
        #[cfg(feature = "sim")]
        let peer_ip = self.binding().peer.ip();
        let Some(route) = self
            .receives
            .get_mut(&spec.ssrc)
            .filter(|route| route.media_binding == image.route)
        else {
            return;
        };
        #[cfg(feature = "sim")]
        if !image.repaired {
            crate::sim_metrics::observe_wan_parent(
                (peer_ip, self.socket.local_addr().ip()),
                (self.id, image.route),
                position,
                image.hop_position,
            );
            if image.route.descriptor().profile() == pulsebeam_core::fabric::Profile::Opaque {
                crate::sim_metrics::record_wan_live_data(
                    peer_ip,
                    self.socket.local_addr().ip(),
                    position,
                    packet.header().timestamp,
                );
            }
        }
        if let Some(repair) = &mut route.repair {
            if image.repaired {
                if !repair.recovered(image.hop_position, position) {
                    return;
                }
            } else {
                repair.observe(now.into_std(), image.hop_position, position, image.expires);
            }
        }
        if route.domain == InputDomain::Protected {
            tracing::trace!(target: "pulsebeam_protection", position = position, timestamp = packet.header().timestamp, "protected media authenticated");
        }
        let capture = route
            .timing
            .and_then(|timing| timing.capture_for(position, packet.header().timestamp));
        if !route.path.cutoff.is_live() {
            return;
        }
        if !image.repaired {
            route
                .publication
                .activate(route.input, &route.path.cutoff, &route.deadline);
        }
        #[cfg(feature = "sim")]
        if image.repaired && route.domain == InputDomain::Protected {
            crate::sim_metrics::wan_repair::protected_rtx(self.id, spec.ssrc, position, &packet);
        }
        let parent = crate::fabric::Parent {
            hop_position: image.hop_position,
            domain: route.domain,
            ingress: route.input.ingress,
            media_binding: route.media_binding.descriptor(),
            path: route.path.clone(),
            expires: deadline,
            capture,
        };
        let packet = crate::fabric::Packet::imported(packet, position, arrival, parent).into();
        if image.repaired
            && route
                .repair
                .as_mut()
                .is_some_and(|repair| repair.waiters.complete(now, &packet))
        {
            return;
        }
        route.publication.owner.publisher().publish(packet);
        if let Some(activity) = &route.activity {
            activity.last.send_replace(Some(now));
        }
        if route.domain == InputDomain::Full {
            route.activity = None;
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
            if changed || now.into_std() >= route.expires() || !route.path.cutoff.is_live() {
                fence_receive(route);
                self.driver.retire(route.media_binding);
                false
            } else {
                true
            }
        });
    }
}

fn command_channel(
    id: NetworkId,
    packet_budget: wan::PacketBudget,
    publications: crate::fabric::Control,
) -> (
    Commands,
    pulsebeam_queue::Receiver<Command>,
    egress::MediaInbox,
) {
    let (sender, receiver) = pulsebeam_queue::bounded(const { NonZeroUsize::new(16).unwrap() });
    let (media, inbox, budget) = egress::media_channels();
    (
        Commands::new(id, publications, sender, media, budget, packet_budget),
        receiver,
        inbox,
    )
}

fn fence_receive(route: &LiveReceive) {
    route.path.cutoff.fence();
}

fn send(
    socket: &mut UdpSocket,
    destination: SocketAddr,
    payload: &[u8],
    ect0: bool,
) -> SocketOutcome {
    let report = socket.try_send_one(destination, payload, None, ect0);
    #[cfg(feature = "sim")]
    if report.accepted == 1 {
        crate::sim_metrics::wan_repair::submitted(socket.local_addr(), destination, payload);
    }
    let bytes = payload.len();
    match (report.accepted, report.stop) {
        (1, _) if ect0 => SocketOutcome::AcceptedEct0 { bytes },
        (1, _) => SocketOutcome::Accepted { bytes },
        (0, Some(SendStop::Blocked)) => SocketOutcome::WouldBlock,
        (0, Some(stop)) if stop.is_path_mtu_error() => SocketOutcome::Mtu,
        (0, Some(SendStop::Error(_))) => SocketOutcome::Failed,
        _ => SocketOutcome::Unknown,
    }
}
