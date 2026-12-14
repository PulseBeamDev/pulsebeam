//! The controller owns publication authority and installation receipts.
//! The host owns the nonfragmenting socket and reports actual submissions.

use std::{collections::BTreeMap, net::SocketAddr, num::NonZeroU32, time::Instant};

use pulsebeam_transport::{
    PacketKind, classify,
    dtls_srtp::wan::session::{Session, WindowTicket},
};

pub use pulsebeam_transport::dtls_srtp::wan::{
    Direction, Limits, MAX_DATAGRAM_BYTES, MAX_MEDIA_SSRC,
    handoff::{Dropped, Prepared, SocketOutcome, Submission},
    path::{Binding, Lease},
    session::{
        Config, Ecn, Fingerprint, LiveDeadline, LocalIdentity, Purpose, Role, SendBudget,
        WindowSpec,
    },
};

use crate::{CodecError, Fence, LinkTime, Ordering, PeerControl, Shared, control};

type Send<'a> = dyn FnMut(SocketAddr, &[u8]) -> SocketOutcome + 'a;

pub trait Codec<P> {
    type Window: Copy + Eq;

    fn route(&self, window: Self::Window) -> (NonZeroU32, u64);
    fn encode(
        &self,
        window: Self::Window,
        position: u64,
        packet: &P,
        dst: &mut [u8],
    ) -> Result<usize, CodecError>;
    fn decode(&self, window: Self::Window, plaintext: &[u8]) -> Result<(u64, P), CodecError>;
}

#[derive(Debug)]
pub enum Error {
    Transport(pulsebeam_transport::dtls_srtp::wan::session::Error),
    Codec(CodecError),
    Scope,
}

impl From<pulsebeam_transport::dtls_srtp::wan::session::Error> for Error {
    fn from(error: pulsebeam_transport::dtls_srtp::wan::session::Error) -> Self {
        Self::Transport(error)
    }
}

impl From<CodecError> for Error {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

/// Exact locally staged facts. The controller must compare the authenticated
/// peer ACK and child receipt before asking Link to activate this ticket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Staged<W> {
    route: WindowTicket,
    descriptor: W,
}

impl<W: Copy> Staged<W> {
    pub fn descriptor(self) -> W {
        self.descriptor
    }

    pub fn spec(self) -> WindowSpec {
        self.route.spec()
    }
}

pub struct Received<P, W> {
    pub route: Staged<W>,
    pub expires: Instant,
    pub position: u64,
    pub repaired: bool,
    pub packet: P,
}

pub enum Ingress<P, W> {
    Media(Received<P, W>),
    Feedback(Vec<Feedback<W>>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Feedback<W> {
    Nack(Repair<W>),
    Pli(Staged<W>),
}

/// A request resolved against the exact send ticket, not just its wire alias.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Repair<W> {
    primary: Staged<W>,
    position: u64,
}

impl<W: Copy> Repair<W> {
    pub const fn primary(self) -> Staged<W> {
        self.primary
    }

    pub const fn position(self) -> u64 {
        self.position
    }
}

/// An RTX alias is not an independently decodable application route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepairStream(WindowTicket);

/// The host provisions this separately from the legacy Link driver. A media
/// packet can be delivered only on a previously activated receive ticket.
pub struct Driver<C, W> {
    binding: Binding,
    session: Session,
    codec: C,
    origin: Instant,
    control: Option<ControlLane>,
    windows: BTreeMap<(Direction, NonZeroU32), Staged<W>>,
}

struct ControlLane {
    state: Shared<Fence>,
    host: control::HostLane,
}

impl<C, W> Driver<C, W>
where
    W: Copy + Eq,
{
    pub fn new(config: Config<'_>, codec: C, now: Instant) -> Result<Self, Error> {
        Ok(Self {
            binding: config.binding,
            session: Session::new(config, now)?,
            codec,
            origin: now,
            control: None,
            windows: BTreeMap::new(),
        })
    }

    pub fn with_control(
        config: Config<'_>,
        codec: C,
        now: Instant,
    ) -> Result<(Self, PeerControl), Error> {
        let mut driver = Self::new(config, codec, now)?;
        let peer = driver.attach_control()?;
        Ok((driver, peer))
    }

    pub fn with_pinned_peer(
        peer: crate::NetworkPeer,
        id: crate::NetworkId,
        generation: std::num::NonZeroU64,
        limits: Limits,
        codec: C,
        now: Instant,
        origin: Instant,
    ) -> Result<(Self, PeerControl), Error> {
        let mut driver = Self::media_only(peer, id, generation, limits, codec, now)?;
        driver.origin = origin;
        let control = driver.attach_control()?;
        Ok((driver, control))
    }

    pub fn media_only(
        peer: crate::NetworkPeer,
        id: crate::NetworkId,
        generation: std::num::NonZeroU64,
        limits: Limits,
        codec: C,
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
            codec,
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

    pub fn stage<P>(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: WindowSpec,
        descriptor: W,
    ) -> Result<Staged<W>, Error>
    where
        C: Codec<P, Window = W>,
    {
        self.stage_with_deadline(now, binding, spec, descriptor, None)
    }

    pub fn stage_with_deadline<P>(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: WindowSpec,
        descriptor: W,
        deadline: Option<LiveDeadline>,
    ) -> Result<Staged<W>, Error>
    where
        C: Codec<P, Window = W>,
    {
        let key = (spec.direction, spec.ssrc);
        if matches!(spec.purpose, Purpose::Rtx(_))
            || self.codec.route(descriptor) != (spec.ssrc, spec.start)
            || self
                .windows
                .get(&key)
                .is_some_and(|staged| staged.descriptor != descriptor)
        {
            return Err(Error::Scope);
        }
        let route = self
            .session
            .stage_window_with_deadline(now, binding, spec, deadline)?;
        let staged = Staged { route, descriptor };
        self.windows.insert(key, staged);
        Ok(staged)
    }

    /// Compare all immutable facts, including profile/form/emission in the
    /// descriptor, before committing the staged transport ticket.
    pub fn activate(
        &mut self,
        now: Instant,
        staged: Staged<W>,
        acknowledged: W,
        spec: WindowSpec,
    ) -> Result<(), Error> {
        if staged.descriptor != acknowledged
            || staged.spec() != spec
            || self.windows.get(&(spec.direction, spec.ssrc)) != Some(&staged)
        {
            return Err(Error::Scope);
        }
        self.session
            .activate_window(now, staged.route)
            .map_err(Error::from)
    }

    pub fn retire(&mut self, staged: Staged<W>) -> bool {
        let spec = staged.spec();
        let key = (spec.direction, spec.ssrc);
        if self.windows.get(&key) != Some(&staged) {
            return false;
        }
        self.windows.remove(&key);
        self.session.retire_window(staged.route)
    }

    /// Install an agreed RTX alias only after the primary ticket is active.
    pub fn install_rtx(
        &mut self,
        now: Instant,
        primary: Staged<W>,
        alias: NonZeroU32,
        payload_types: [u8; 2],
    ) -> Result<RepairStream, Error> {
        let spec = primary.spec();
        if self.windows.get(&(spec.direction, spec.ssrc)) != Some(&primary) {
            return Err(Error::Scope);
        }
        let route = self
            .session
            .stage_rtx(now, primary.route, alias, payload_types)?;
        if let Err(error) = self.session.activate_window(now, route) {
            self.session.retire_window(route);
            return Err(error.into());
        }
        Ok(RepairStream(route))
    }

    fn receive_ticket(&self, primary: Staged<W>) -> Result<WindowTicket, Error> {
        if self.windows.get(&(Direction::Receive, primary.spec().ssrc)) != Some(&primary) {
            return Err(Error::Scope);
        }
        Ok(primary.route)
    }

    pub fn send_pli(
        &mut self,
        now: Instant,
        primary: Staged<W>,
        send: &mut Send<'_>,
    ) -> Result<bool, Error> {
        Ok(self
            .session
            .send_pli(now, self.receive_ticket(primary)?, send)?)
    }

    pub fn send_nack(
        &mut self,
        now: Instant,
        primary: Staged<W>,
        pair: (u16, u16),
        send: &mut Send<'_>,
    ) -> Result<bool, Error> {
        Ok(self
            .session
            .send_nack(now, self.receive_ticket(primary)?, pair, send)?)
    }

    /// Serialize the retained image using the original primary mapping. Only
    /// the transport translates the wire image to the installed RTX alias.
    pub fn prepare_repair_with(
        &mut self,
        now: Instant,
        stream: RepairStream,
        repair: Repair<W>,
        repair_sequence: u16,
        expires: Instant,
        encode: impl FnOnce(&C, Staged<W>, &mut [u8]) -> Result<usize, CodecError>,
    ) -> Result<Prepared, Error> {
        let primary = repair.primary;
        if self.windows.get(&(Direction::Send, primary.spec().ssrc)) != Some(&primary) {
            return Err(Error::Scope);
        }
        let mut bytes = [0; MAX_DATAGRAM_BYTES];
        let written = encode(&self.codec, primary, &mut bytes)?;
        let original = bytes.get(..written).ok_or(CodecError::TooLarge)?;
        Ok(self.session.prepare_rtx(
            now,
            stream.0,
            pulsebeam_transport::dtls_srtp::wan::session::RepairRequest {
                window: primary.route,
                position: repair.position,
            },
            repair_sequence,
            original,
            expires,
        )?)
    }

    pub fn replace_path(&mut self, now: Instant, binding: Binding) -> bool {
        if !self.session.replace_path(now, binding) {
            return false;
        }
        self.binding = binding;
        self.windows.clear();
        self.close_control();
        true
    }

    pub fn prepare<P>(
        &mut self,
        now: Instant,
        staged: Staged<W>,
        position: u64,
        packet: &P,
    ) -> Result<Prepared, Error>
    where
        C: Codec<P, Window = W>,
    {
        self.prepare_with(now, staged, position, |codec, window, dst| {
            codec.encode(window.descriptor(), position, packet, dst)
        })
    }

    pub fn prepare_with(
        &mut self,
        now: Instant,
        staged: Staged<W>,
        position: u64,
        encode: impl FnOnce(&C, Staged<W>, &mut [u8]) -> Result<usize, CodecError>,
    ) -> Result<Prepared, Error> {
        let spec = staged.spec();
        if spec.direction != Direction::Send
            || self.windows.get(&(spec.direction, spec.ssrc)) != Some(&staged)
        {
            return Err(Error::Scope);
        }
        let mut bytes = [0; MAX_DATAGRAM_BYTES];
        let written = encode(&self.codec, staged, &mut bytes)?;
        let plaintext = bytes.get(..written).ok_or(CodecError::TooLarge)?;
        self.session
            .prepare_media(now, staged.route, position, plaintext)
            .map_err(Error::from)
    }

    pub fn ecn_marking_allowed(&self) -> bool {
        self.session.ecn_marking_allowed()
    }

    pub fn submit(&mut self, now: Instant, prepared: Prepared, send: &mut Send<'_>) -> Submission {
        self.submit_with_reserve(now, prepared, 0, send)
    }

    pub fn submit_with_reserve(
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

    pub fn receive<P>(
        &mut self,
        now: Instant,
        binding: Binding,
        bytes: &[u8],
        send: &mut Send<'_>,
    ) -> Result<Option<Ingress<P, W>>, Error>
    where
        C: Codec<P, Window = W>,
    {
        self.receive_with_ecn(now, binding, bytes, None, send)
    }

    pub fn receive_with_ecn<P>(
        &mut self,
        now: Instant,
        binding: Binding,
        bytes: &[u8],
        ecn: Option<Ecn>,
        send: &mut Send<'_>,
    ) -> Result<Option<Ingress<P, W>>, Error>
    where
        C: Codec<P, Window = W>,
    {
        self.receive_with_decoder(now, binding, bytes, ecn, send, |codec, window, bytes| {
            codec.decode(window.descriptor(), bytes)
        })
    }

    /// Select a decoder using the exact activated ticket, after authentication.
    /// Hop metadata can be returned with the packet without becoming packet data.
    pub fn receive_with_decoder<P>(
        &mut self,
        now: Instant,
        binding: Binding,
        bytes: &[u8],
        ecn: Option<Ecn>,
        send: &mut Send<'_>,
        decode: impl FnOnce(&C, Staged<W>, &[u8]) -> Result<(u64, P), CodecError>,
    ) -> Result<Option<Ingress<P, W>>, Error> {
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
                let resolve = |ticket: WindowTicket| {
                    self.windows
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
                                primary: resolve(request.window)?,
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
                    .windows
                    .get(&(Direction::Receive, opened.window.spec().ssrc))
                    .copied()
                    .filter(|route| route.route == opened.window)
                    .ok_or(Error::Scope)?;
                let (position, packet) = decode(&self.codec, route, &opened.plaintext)?;
                if position != opened.position {
                    return Err(Error::Scope);
                }
                Ok(Some(Ingress::Media(Received {
                    route,
                    expires: opened.expires,
                    position,
                    repaired: opened.repaired,
                    packet,
                })))
            }
            _ => Ok(None),
        }
    }
}

impl<C, W> Drop for Driver<C, W> {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.state.store(control::CLOSED, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests;
