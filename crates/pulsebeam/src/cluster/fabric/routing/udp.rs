//! One nonfragmenting socket per provisioned adjacency. Only the active
//! control lease can submit a datagram. Never retain ciphertext for retries.
use super::super::provision::Adjacency;
use super::{Error, Instant, Output, Routing, SessionKey, Submission, Updates};
use pulsebeam_runtime::{sync::Notify, time::sleep_until};
use pulsebeam_transport::dtls_srtp::wan::fabric::{Datagram, Ecn, Feedback};
use pulsebeam_udp::{BindOptions, SendStop, UdpSocket};
use std::{
    cell::{Cell, RefCell},
    future::poll_fn,
    io,
    net::SocketAddr,
    num::NonZeroU16,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionResult {
    Submitted { index: u64, bytes: usize },
    Blocked,
    Mtu,
    Failed,
}

pub(super) struct Endpoint {
    socket: RefCell<UdpSocket>,
    remote: SocketAddr,
    changed: Notify,
    mtu_failed: Cell<bool>,
    protected_bytes: metrics::Counter,
    primary_packets: metrics::Counter,
    feedback_age: metrics::Histogram,
    pub(super) expires: Cell<Instant>,
    origin: Instant,
}

impl Endpoint {
    pub(super) async fn bind(adjacency: &Adjacency) -> anyhow::Result<Self> {
        let policy = adjacency.neighbor.policy();
        let mut options = BindOptions::new(SocketAddr::new(
            adjacency.local.ip(),
            policy.local.udp_port.get(),
        ));
        options.max_datagram_bytes = policy.ceiling.bytes();
        options.nonfragmenting_max_datagram_bytes = Some(NonZeroU16::try_from(u16::try_from(
            policy.ceiling.bytes(),
        )?)?);
        options.receive_ecn = true;
        #[cfg(feature = "sim")]
        let bound = pulsebeam_runtime::net::bind_directed_udp_socket(options).await?;
        #[cfg(not(feature = "sim"))]
        let bound = pulsebeam_udp::bind(options).await?;
        Ok(Self {
            socket: RefCell::new(bound.activate()?),
            remote: SocketAddr::new(policy.remote.ip(), policy.peer.udp_port.get()),
            changed: Notify::new(),
            mtu_failed: Cell::new(false),
            protected_bytes: metrics::counter!("pulsebeam_fabric_udp_bytes_total"),
            primary_packets: metrics::counter!("pulsebeam_fabric_primary_packets_total"),
            feedback_age: metrics::histogram!("pulsebeam_fabric_feedback_age_seconds"),
            expires: Cell::new(Instant::now()),
            origin: Instant::now(),
        })
    }
    pub(super) fn wake(&self) {
        self.changed.notify_one();
    }
    fn reject_mtu(&self) -> SubmissionResult {
        self.mtu_failed.set(true);
        self.wake();
        SubmissionResult::Mtu
    }
    pub(super) fn check_path(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.mtu_failed.get(),
            "Fabric UDP path no longer supports the protected ceiling"
        );
        Ok(())
    }
    fn send_primary(&self, packet: &Datagram) -> SubmissionResult {
        let result = self.send(packet);
        if matches!(result, SubmissionResult::Submitted { .. }) {
            self.primary_packets.increment(1);
        }
        result
    }
    fn send(&self, packet: &Datagram) -> SubmissionResult {
        if self.mtu_failed.get() {
            return SubmissionResult::Mtu;
        }
        // A publisher can run before the control timer is polled.
        if Instant::now() >= self.expires.get() {
            return SubmissionResult::Failed;
        }
        #[cfg(feature = "sim")]
        {
            use crate::sim_metrics::{fabric_loss, wan_repair};
            let edge = (self.socket.borrow().local_addr(), self.remote);
            if let Some(held) = wan_repair::delayed_primary(edge) {
                assert_eq!(
                    self.socket
                        .borrow_mut()
                        .try_send_one(self.remote, &held, None, false)
                        .accepted,
                    1
                );
            }
            if wan_repair::hold_primary(edge, &packet.bytes, packet.index)
                || fabric_loss((edge.0.ip(), edge.1.ip()), &packet.bytes, packet.index)
            {
                return SubmissionResult::Submitted {
                    index: packet.index,
                    bytes: packet.bytes.len(),
                };
            }
        }
        let report = self
            .socket
            .borrow_mut()
            .try_send_one(self.remote, &packet.bytes, None, false);
        match (report.accepted, report.stop) {
            (1, _) => {
                self.protected_bytes.increment(packet.bytes.len() as u64);
                SubmissionResult::Submitted {
                    index: packet.index,
                    bytes: packet.bytes.len(),
                }
            }
            (_, Some(SendStop::Blocked)) => SubmissionResult::Blocked,
            (_, Some(stop)) if stop.is_path_mtu_error() => self.reject_mtu(),
            _ => SubmissionResult::Failed,
        }
    }
    // Relative NTP clock, not a claim about the source's capture clock.
    fn ntp(&self) -> u64 {
        let t = self.origin.elapsed();
        (t.as_secs() << 32) | ((u64::from(t.subsec_nanos()) << 32) / 1_000_000_000)
    }
    fn receive(&self, router: &mut Routing, key: SessionKey) -> anyhow::Result<Updates> {
        let mut updates = Updates::default();
        let mut repairs = Vec::new();
        let mut arrivals = Vec::new();
        {
            let mut socket = self.socket.borrow_mut();
            let local = socket.local_addr();
            let batch = match socket.try_recv_batch() {
                Ok(batch) => batch,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(updates);
                }
                Err(e) => return Err(e.into()),
            };
            for packet in batch.iter() {
                if packet.source != self.remote || packet.destination != local {
                    continue;
                }
                if matches!(packet.payload.get(1), Some(192..=223)) {
                    let Some((report, mut changes)) =
                        router.open_control(key, packet.source, packet.payload)
                    else {
                        continue;
                    };
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::record_feedback(local.ip(), packet.source.ip(), &report);
                    updates.0.append(&mut changes.0);
                    if !report.observations.is_empty() {
                        let now = Instant::now().into_std();
                        for observation in &report.observations {
                            self.feedback_age
                                .record(now.saturating_duration_since(observation.sent));
                        }
                        updates.0.push(Output::Observed(key, report.observations));
                    }
                    repairs.extend(report.feedback.into_iter().filter_map(|f| match f {
                        Feedback::Nack { ssrc, index } => Some((ssrc, index)),
                        _ => None,
                    }));
                } else {
                    let ecn = packet.ecn.map(|e| match e {
                        pulsebeam_udp::Ecn::NotEct => Ecn::NotEct,
                        pulsebeam_udp::Ecn::Ect0 => Ecn::Ect0,
                        pulsebeam_udp::Ecn::Ect1 => Ecn::Ect1,
                        pulsebeam_udp::Ecn::Ce => Ecn::Ce,
                    });
                    let Some(session) = router.sessions.get_mut(&key) else {
                        break;
                    };
                    let Ok(datagram) = session.open_rtp_with_ecn(
                        packet.received_at.monotonic.into_std(),
                        packet.source,
                        packet.payload,
                        ecn,
                    ) else {
                        continue;
                    };
                    if let Some(arrival) = router.demands.arrival(key, datagram, router.budget) {
                        #[cfg(feature = "sim")]
                        if let Some(original) = arrival.current(&router.demands, router.budget) {
                            let edge = (packet.source.ip(), local.ip());
                            if matches!(
                                original.profile,
                                pulsebeam_core::fabric::Profile::Opus
                                    | pulsebeam_core::fabric::Profile::Av1
                                    | pulsebeam_core::fabric::Profile::H264
                            ) {
                                if original.profile == pulsebeam_core::fabric::Profile::Opus
                                    && arrival.transmission.osn.is_none()
                                {
                                    crate::sim_metrics::record_routing_counter(
                                        "fabric_network_opus_receive",
                                    );
                                    crate::sim_metrics::record_wan_opus_wire_bytes(
                                        packet.payload.len(),
                                    );
                                }
                                crate::sim_metrics::wan_repair::arrival(
                                    (packet.source, local),
                                    key,
                                    arrival.ssrc,
                                    arrival.transmission,
                                    original,
                                );
                            } else if arrival.transmission.osn.is_some() {
                                crate::sim_metrics::fabric_rtx(edge, original.position.get());
                            } else if original.profile == pulsebeam_core::fabric::Profile::Opaque {
                                crate::sim_metrics::record_wan_live_data(
                                    edge.0,
                                    edge.1,
                                    original.position.get(),
                                    original.timestamp,
                                );
                            }
                        }
                        arrivals.push(arrival);
                    }
                }
            }
        }
        for arrival in arrivals {
            router.relay(arrival, &mut updates);
        }
        let mut delivered = router
            .dispatch(updates)
            .map_err(|e| anyhow::anyhow!("Fabric feedback: {e:?}"))?;
        if repairs.is_empty() {
            return Ok(delivered);
        }
        for (ssrc, index) in repairs {
            #[cfg(feature = "sim")]
            crate::sim_metrics::wan_repair::nack(
                (self.socket.borrow().local_addr(), self.remote),
                ssrc,
                index,
            );
            #[cfg(feature = "sim")]
            if crate::sim_metrics::fabric_nack(
                (self.socket.borrow().local_addr().ip(), self.remote.ip()),
                ssrc,
                index,
            ) && let Some(session) = router.sessions.get_mut(&key)
            {
                session.discard_repairs(ssrc);
            }
            if let Some((_, packet)) = router
                .repair(key, ssrc, index, |_| true)
                .map_err(|e| anyhow::anyhow!("Fabric repair: {e:?}"))?
                && self.send(&packet) == SubmissionResult::Mtu
            {
                break;
            }
        }
        let mut changes = Updates::default();
        router.collect_stops(key, &mut changes);
        delivered.0.extend(
            router
                .dispatch(changes)
                .map_err(|e| anyhow::anyhow!("Fabric repair: {e:?}"))?
                .0,
        );
        Ok(delivered)
    }
    pub(super) async fn drive(
        &self,
        owner: &RefCell<Routing>,
        key: SessionKey,
        mut emit: impl FnMut(Updates),
    ) -> anyhow::Result<()> {
        loop {
            self.check_path()?;
            anyhow::ensure!(
                Instant::now() < self.expires.get(),
                "Fabric credential expired"
            );
            let deadline = owner
                .borrow()
                .sessions
                .get(&key)
                .filter(|session| !session.exhausted())
                .and_then(|session| session.control_deadline(Instant::now().into_std()))
                .ok_or_else(|| anyhow::anyhow!("Fabric session retired"))?;
            let control = Instant::from_std(deadline);
            let next = owner
                .borrow()
                .pacing
                .get(&key)
                .and_then(super::demand::forwarding::Queue::deadline)
                .map_or(control, |media| media.min(control));
            pulsebeam_runtime::select! {
                biased;
                _=sleep_until(next)=>{
                    let now = Instant::now();
                    anyhow::ensure!(now < self.expires.get(), "Fabric credential expired");
                    if now >= control {
                        let report=owner.borrow_mut().poll_control(key,self.ntp())
                            .map_err(|e|anyhow::anyhow!("Fabric report: {e:?}"))?;
                        if let Some((_,packet))=report{
                            self.send(&packet);
                        }
                    } else {
                        let updates = owner.borrow_mut().drain_primary(key, now, self)
                            .map_err(|e|anyhow::anyhow!("Fabric pacing: {e:?}"))?;
                        if !updates.0.is_empty(){emit(updates);}
                    }
                }
                _=self.changed.notified()=>{}
                ready=poll_fn(|cx|self.socket.borrow().poll_readable(cx))=>{
                    ready?;
                    anyhow::ensure!(Instant::now() < self.expires.get(), "Fabric credential expired");
                    let updates=self.receive(&mut owner.borrow_mut(),key)?;
                    if !updates.0.is_empty(){emit(updates);}
                }
            }
            pulsebeam_runtime::task::yield_now().await;
        }
    }
}

impl Routing {
    fn drain_primary(
        &mut self,
        key: SessionKey,
        now: Instant,
        socket: &Endpoint,
    ) -> Result<Updates, Error> {
        let mut updates = Updates::default();
        if let Some(queue) = self.pacing.get_mut(&key) {
            match queue.poll(now, &self.declarations, &self.demands, &mut self.sessions) {
                Ok(Some(packet)) => {
                    socket.send_primary(&packet);
                }
                Ok(None) => self.collect_stops(key, &mut updates),
                Err(error) => updates.0.push(Output::Fence(error)),
            }
        }
        self.dispatch(updates)
    }

    pub fn send(&mut self, work: Submission<'_>) -> Result<Option<SubmissionResult>, Error> {
        let key = work.key();
        if self.endpoints.get(&key).is_some_and(|s| s.mtu_failed.get()) {
            return Ok(Some(SubmissionResult::Mtu));
        }
        if !self.sessions.contains_key(&key) {
            return Ok(None);
        }
        let queue = self.pacing.entry(key).or_default();
        let idle = queue.deadline().is_none();
        let packet = queue
            .offer(
                Instant::now(),
                work,
                &self.declarations,
                &self.demands,
                &mut self.sessions,
            )
            .map_err(Error::Demand)?;
        let Some(packet) = packet else {
            if idle
                && queue.deadline().is_some()
                && let Some(socket) = self.endpoints.get(&key)
            {
                socket.wake();
            }
            return Ok(None);
        };
        Ok(self.endpoints.get(&key).map(|socket| {
            if self
                .sessions
                .get(&key)
                .is_some_and(super::Association::exhausted)
            {
                socket.wake();
            }
            socket.send_primary(&packet)
        }))
    }

    #[cfg(all(test, not(feature = "sim")))]
    pub(in crate::cluster::fabric) fn reject_mtu(
        &self,
        key: SessionKey,
    ) -> Option<SubmissionResult> {
        Some(self.endpoints.get(&key)?.reject_mtu())
    }

    #[cfg(all(test, not(feature = "sim")))]
    pub(in crate::cluster::fabric) fn release_delayed(
        &self,
        key: SessionKey,
        packet: &Datagram,
    ) -> Option<SubmissionResult> {
        self.endpoints.get(&key).map(|socket| socket.send(packet))
    }
}
