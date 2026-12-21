//! The controller owns publication authority and installation receipts.
//! The host owns the nonfragmenting socket and reports actual submissions.

use std::{collections::BTreeMap, net::SocketAddr, num::NonZeroU32, time::Instant};

use pulsebeam_core::fabric::{OwnedPacket, WireError, wan::MediaBinding};
use pulsebeam_transport::{
    PacketKind, classify,
    dtls_srtp::wan::session::{BindingTicket, Config, Session},
};

pub use pulsebeam_transport::dtls_srtp::wan::{
    Direction, Limits, MAX_DATAGRAM_BYTES, MAX_MEDIA_SSRC, PacketBudget,
    handoff::{Dropped, Prepared, SocketOutcome, Submission},
    path::{Binding, Lease},
    session::{
        BindingSpec, Ecn, Fingerprint, LiveDeadline, LocalIdentity, Purpose, Role, SendBudget,
    },
};

use crate::{Fence, LinkTime, Ordering, PeerControl, Shared, control};

type Send<'a> = dyn FnMut(SocketAddr, &[u8]) -> SocketOutcome + 'a;

const _: () = assert!(
    pulsebeam_core::fabric::MAX_GCM_RTP_BYTES + pulsebeam_core::fabric::SRTP_GCM_TAG_BYTES
        == MAX_DATAGRAM_BYTES
);

#[derive(Debug)]
pub enum Error {
    Transport(pulsebeam_transport::dtls_srtp::wan::session::Error),
    Wire(WireError),
    Scope,
}

impl From<pulsebeam_transport::dtls_srtp::wan::session::Error> for Error {
    fn from(error: pulsebeam_transport::dtls_srtp::wan::session::Error) -> Self {
        Self::Transport(error)
    }
}

impl From<WireError> for Error {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

/// Exact locally staged facts. The controller must compare the authenticated
/// peer ACK and child receipt before asking Link to activate this ticket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Staged {
    route: BindingTicket,
    descriptor: MediaBinding,
}

impl Staged {
    pub fn descriptor(self) -> MediaBinding {
        self.descriptor
    }

    pub fn spec(self) -> BindingSpec {
        self.route.spec()
    }
}

pub struct Received {
    pub route: Staged,
    pub expires: Instant,
    pub hop_position: u64,
    pub repaired: bool,
    pub packet: OwnedPacket,
}

pub enum Ingress {
    Media(Received),
    Feedback(Vec<Feedback>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Feedback {
    Nack(Repair),
    Pli(Staged),
}

/// A request resolved against the exact send ticket, not just its wire alias.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Repair {
    primary: Staged,
    position: u64,
}

impl Repair {
    pub const fn primary(self) -> Staged {
        self.primary
    }

    pub const fn position(self) -> u64 {
        self.position
    }
}

/// An RTX alias is not an independently decodable application route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepairStream(BindingTicket);

/// A packet can be delivered only on a previously activated receive ticket.
pub struct Driver {
    binding: Binding,
    session: Session,
    origin: Instant,
    control: Option<ControlLane>,
    bindings: BTreeMap<(Direction, NonZeroU32), Staged>,
}

struct ControlLane {
    state: Shared<Fence>,
    host: control::HostLane,
}

impl Driver {
    fn new(config: Config<'_>, now: Instant) -> Result<Self, Error> {
        Ok(Self {
            binding: config.binding,
            session: Session::new(config, now)?,
            origin: now,
            control: None,
            bindings: BTreeMap::new(),
        })
    }

    pub fn with_pinned_peer(
        peer: crate::NetworkPeer,
        id: crate::NetworkId,
        generation: std::num::NonZeroU64,
        limits: Limits,
        now: Instant,
        origin: Instant,
    ) -> Result<(Self, PeerControl), Error> {
        let mut driver = Self::media_only(peer, id, generation, limits, now)?;
        driver.origin = origin;
        let control = driver.attach_control()?;
        Ok((driver, control))
    }

    pub fn media_only(
        peer: crate::NetworkPeer,
        id: crate::NetworkId,
        generation: std::num::NonZeroU64,
        limits: Limits,
        now: Instant,
    ) -> Result<Self, Error> {
        let epoch = std::num::NonZeroU64::new(id.epoch()).ok_or(Error::Scope)?;
        Self::new(
            Config {
                binding: Binding {
                    epoch,
                    generation,
                    peer: peer.endpoint,
                },
                role: peer.role,
                local: &peer.credential,
                peer: peer.expected_peer,
                limits,
            },
            now,
        )
    }

    fn attach_control(&mut self) -> Result<PeerControl, Error> {
        if self.control.is_some() || self.session.is_closed() {
            return Err(Error::Scope);
        }
        let state = Shared::new(Fence::new(control::NOT_READY));
        let (peer, host) = control::pair(state.clone());
        self.control = Some(ControlLane { state, host });
        Ok(peer)
    }

    pub const fn binding(&self) -> Binding {
        self.binding
    }

    pub fn is_closed(&self) -> bool {
        self.session.is_closed()
    }

    pub fn lease(&self, now: Instant) -> Option<Lease> {
        self.session.lease(now)
    }

    pub fn packet_budget(&self) -> PacketBudget {
        self.session.packet_budget()
    }

    pub fn send_budget(&self, now: Instant) -> Option<SendBudget> {
        self.session.send_budget(now)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let blocked_expiry = self.control.as_ref().and_then(|control| {
            let expires = control.host.pending.as_ref()?.expires_at.as_nanos();
            self.origin
                .checked_add(std::time::Duration::from_nanos(expires))
        });
        self.session
            .next_deadline()
            .into_iter()
            .chain(blocked_expiry)
            .min()
    }

    /// Only ownership submissions are retained after an explicit socket block.
    pub fn control_write_blocked(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|control| control.host.pending.is_some())
    }

    /// Wake the socket owner for an ownership frame even when UDP is idle.
    pub async fn control_readable(&mut self) {
        if let Some(control) = &mut self.control
            && self.session.control_ready()
            && control.host.pending.is_none()
            && control.host.outgoing.readable().await
        {
            return;
        }
        std::future::pending::<()>().await;
    }

    pub fn tick(&mut self, now: Instant, send: &mut Send<'_>) -> Result<(), Error> {
        let result = self.session.tick(now, send);
        self.sync_control();
        result?;
        if !self.session.control_ready() {
            return Ok(());
        }
        let Some(control) = &mut self.control else {
            return Ok(());
        };
        let lane = &mut control.host;
        let Some(chunk) = lane
            .pending
            .take()
            .or_else(|| lane.outgoing.try_recv().ok())
        else {
            return Ok(());
        };
        let elapsed = now.saturating_duration_since(self.origin).as_nanos();
        let link_now = LinkTime::from_nanos(u64::try_from(elapsed).unwrap_or(u64::MAX));
        if chunk.expires_at <= link_now {
            return Ok(());
        }
        let result = self.session.send_control(now, &chunk.bytes, send);
        if matches!(result, Ok(None)) {
            lane.pending = Some(chunk);
        }
        self.sync_control();
        match result {
            Ok(_) | Err(pulsebeam_transport::dtls_srtp::wan::session::Error::Control) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn sync_control(&mut self) {
        let frame = self.session.take_control();
        if self.session.is_closed() {
            self.close_control();
        } else if self.session.control_ready()
            && let Some(control) = &mut self.control
        {
            control.state.store(control::READY, Ordering::Release);
            if let Some(frame) = frame {
                let _ = control.host.incoming.try_send(frame);
            }
        }
    }

    fn close_control(&mut self) {
        if let Some(control) = self.control.take() {
            control.state.store(control::CLOSED, Ordering::Release);
        }
    }

    pub fn stage(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: BindingSpec,
        descriptor: MediaBinding,
        deadline: Option<LiveDeadline>,
    ) -> Result<Staged, Error> {
        let key = (spec.direction, spec.ssrc);
        if matches!(spec.purpose, Purpose::Rtx(_))
            || descriptor.ssrc() != spec.ssrc
            || self.bindings.contains_key(&key)
        {
            return Err(Error::Scope);
        }
        let route = self
            .session
            .stage_binding_with_deadline(now, binding, spec, deadline)?;
        let staged = Staged { route, descriptor };
        self.bindings.insert(key, staged);
        Ok(staged)
    }

    /// Compare all immutable facts, including profile/form/emission in the
    /// descriptor, before committing the staged transport ticket.
    pub fn activate(
        &mut self,
        now: Instant,
        staged: Staged,
        acknowledged: MediaBinding,
        spec: BindingSpec,
        repair: Option<NonZeroU32>,
    ) -> Result<Option<RepairStream>, Error> {
        if staged.descriptor != acknowledged
            || staged.spec() != spec
            || self.bindings.get(&(spec.direction, spec.ssrc)) != Some(&staged)
        {
            return Err(Error::Scope);
        }
        self.session.activate_binding(now, staged.route)?;
        let Some(alias) = repair else {
            return Ok(None);
        };
        // Activation is exclusive: no media or feedback can observe a partial pair.
        let paired = self
            .session
            .stage_rtx(now, staged.route, alias, acknowledged.payload_types())
            .and_then(|rtx| {
                if let Err(error) = self.session.activate_binding(now, rtx) {
                    self.session.retire_binding(rtx);
                    return Err(error);
                }
                Ok(RepairStream(rtx))
            });
        if paired.is_err() {
            self.retire(staged);
        }
        paired.map(Some).map_err(Error::from)
    }

    pub fn retire(&mut self, staged: Staged) -> bool {
        let spec = staged.spec();
        let key = (spec.direction, spec.ssrc);
        if self.bindings.get(&key) != Some(&staged) {
            return false;
        }
        self.bindings.remove(&key);
        self.session.retire_binding(staged.route)
    }

    fn receive_ticket(&self, primary: Staged) -> Result<BindingTicket, Error> {
        if self
            .bindings
            .get(&(Direction::Receive, primary.spec().ssrc))
            != Some(&primary)
        {
            return Err(Error::Scope);
        }
        Ok(primary.route)
    }

    pub fn send_pli(
        &mut self,
        now: Instant,
        primary: Staged,
        send: &mut Send<'_>,
    ) -> Result<bool, Error> {
        Ok(self
            .session
            .send_pli(now, self.receive_ticket(primary)?, send)?)
    }

    pub fn send_nack(
        &mut self,
        now: Instant,
        primary: Staged,
        pair: (u16, u16),
        send: &mut Send<'_>,
    ) -> Result<bool, Error> {
        Ok(self
            .session
            .send_nack(now, self.receive_ticket(primary)?, pair, send)?)
    }

    /// Serialize the retained image using the original primary mapping. Only
    /// the transport translates the wire image to the installed RTX alias.
    pub fn prepare_repair(
        &mut self,
        now: Instant,
        stream: RepairStream,
        repair: Repair,
        expires: Instant,
        packet: &OwnedPacket,
    ) -> Result<Prepared, Error> {
        let primary = repair.primary;
        if self.bindings.get(&(Direction::Send, primary.spec().ssrc)) != Some(&primary) {
            return Err(Error::Scope);
        }
        let mut bytes = [0; MAX_DATAGRAM_BYTES];
        let [.., hi, lo] = repair.position.to_be_bytes();
        let written = primary
            .descriptor
            .write(u16::from_be_bytes([hi, lo]), packet, &mut bytes)?;
        let original = bytes.get(..written).ok_or(WireError::OutputTooSmall)?;
        Ok(self.session.prepare_rtx(
            now,
            stream.0,
            pulsebeam_transport::dtls_srtp::wan::session::RepairRequest {
                ticket: primary.route,
                position: repair.position,
            },
            original,
            expires,
        )?)
    }

    pub fn replace_path(&mut self, now: Instant, binding: Binding) -> bool {
        if !self.session.replace_path(now, binding) {
            return false;
        }
        self.binding = binding;
        self.bindings.clear();
        self.close_control();
        true
    }

    pub fn prepare(
        &mut self,
        now: Instant,
        staged: Staged,
        packet: &OwnedPacket,
    ) -> Result<Prepared, Error> {
        let spec = staged.spec();
        if spec.direction != Direction::Send
            || self.bindings.get(&(spec.direction, spec.ssrc)) != Some(&staged)
        {
            return Err(Error::Scope);
        }
        let mut bytes = [0; MAX_DATAGRAM_BYTES];
        let written = staged.descriptor.write(0, packet, &mut bytes)?;
        let plaintext = bytes.get(..written).ok_or(WireError::OutputTooSmall)?;
        self.session
            .prepare_media(now, staged.route, plaintext)
            .map_err(Error::from)
    }

    pub fn ecn_marking_allowed(&self) -> bool {
        self.session.ecn_marking_allowed()
    }

    pub fn submit(
        &mut self,
        now: Instant,
        prepared: Prepared,
        reserve_bytes: usize,
        send: &mut Send<'_>,
    ) -> Submission {
        let outcome = self
            .session
            .submit_media_with_reserve(now, prepared, reserve_bytes, send);
        if matches!(outcome, Submission::Dropped(_)) {
            self.sync_control();
        }
        outcome
    }

    pub fn receive(
        &mut self,
        now: Instant,
        binding: Binding,
        bytes: &[u8],
        ecn: Option<Ecn>,
        send: &mut Send<'_>,
    ) -> Result<Option<Ingress>, Error> {
        if binding != self.binding {
            return Ok(None);
        }
        match (classify(bytes, false), bytes.get(1)) {
            (PacketKind::Dtls, _) | (PacketKind::RtpRtcp, Some(204)) => {
                let result = self.session.receive(now, binding, bytes, send);
                self.sync_control();
                result?;
                Ok(None)
            }
            // RFC 5761 excludes RTP PTs that overlap RTCP with marker set.
            (PacketKind::RtpRtcp, Some(192..=223)) => {
                let result = self.session.receive_feedback(now, binding, bytes);
                self.sync_control();
                use pulsebeam_transport::dtls_srtp::wan::session::Feedback as Request;
                let resolve = |ticket: BindingTicket| {
                    self.bindings
                        .get(&(Direction::Send, ticket.spec().ssrc))
                        .filter(|primary| primary.route == ticket)
                        .copied()
                };
                let requests: Vec<_> = result?
                    .into_iter()
                    .filter_map(|request| {
                        Some(match request {
                            Request::Pli(ticket) => Feedback::Pli(resolve(ticket)?),
                            Request::Nack(request) => Feedback::Nack(Repair {
                                primary: resolve(request.ticket)?,
                                position: request.position,
                            }),
                        })
                    })
                    .collect();
                Ok((!requests.is_empty()).then_some(Ingress::Feedback(requests)))
            }
            (PacketKind::RtpRtcp, _) => {
                let opened = self.session.open_media_with_ecn(now, binding, bytes, ecn)?;
                let route = self
                    .bindings
                    .get(&(Direction::Receive, opened.ticket.spec().ssrc))
                    .copied()
                    .filter(|route| route.route == opened.ticket)
                    .ok_or(Error::Scope)?;
                let (sequence, packet) = route.descriptor.decode(&opened.plaintext)?;
                let [.., hi, lo] = opened.position.to_be_bytes();
                if sequence.to_be_bytes() != [hi, lo] {
                    return Err(Error::Scope);
                }
                Ok(Some(Ingress::Media(Received {
                    route,
                    expires: opened.expires,
                    hop_position: opened.position,
                    repaired: opened.repaired,
                    packet,
                })))
            }
            _ => Ok(None),
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.state.store(control::CLOSED, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests;
