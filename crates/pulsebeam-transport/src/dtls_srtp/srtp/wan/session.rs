//! Explicit Fabric WAN bootstrap. This owner never tries another carrier after
//! a handshake or capability failure. Route installation is separate.

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use pulsebeam_dtls::{Association, Output};
pub use pulsebeam_dtls::{Fingerprint, LocalIdentity, Role};
pub use pulsebeam_feedback::Ecn;

use super::capability::Capability;

mod history;
pub use history::Feedback;
mod routes;
pub use routes::{BindingSpec, BindingTicket, LiveDeadline, Opened, Purpose, RepairRequest, Rtx};

use super::{
    Limits, Protector,
    app::{App, owner_control},
    handoff::SocketOutcome,
    path::{Binding, Lease, Path},
    write::{self, Dropped, Handoff},
};

const RETRY: Duration = Duration::from_millis(100);
const CAPABILITY_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_OUTPUTS: usize = 64;
const POLL_BYTES: usize = 16 * 1024;

#[derive(Debug)]
pub enum Error {
    Dtls(pulsebeam_dtls::Error),
    Protection(super::Error),
    Incompatible,
    MediaBinding,
    Control,
    Time,
    Capacity,
    Closed,
}

impl From<pulsebeam_dtls::Error> for Error {
    fn from(error: pulsebeam_dtls::Error) -> Self {
        Self::Dtls(error)
    }
}

type Send<'a> = dyn FnMut(SocketAddr, &[u8]) -> SocketOutcome + 'a;

/// Feedback-qualified rates for one outbound path, in bits per second.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SendBudget {
    pub feedback_at: Instant,
    pub valid_until: Instant,
    pub payload_bps: u64,
    pub pacing_bps: u64,
}

pub struct Session {
    binding: Binding,
    role: Role,
    dtls: Association,
    limits: Limits,
    protector: Option<Protector>,
    path: Option<Path>,
    bindings: routes::Bindings,
    history: history::History,
    now: Instant,
    dtls_deadline: Option<Instant>,
    capability_deadline: Option<Instant>,
    offer_at: Option<Instant>,
    offer_attempted: bool,
    accept_pending: bool,
    incoming_owner: Option<Box<[u8]>>,
    buffer: Vec<u8>,
    closed: bool,
}

pub struct Config<'a> {
    pub binding: Binding,
    pub role: Role,
    pub local: &'a LocalIdentity,
    pub peer: Fingerprint,
    pub limits: Limits,
}

impl Session {
    pub fn new(config: Config<'_>, now: Instant) -> Result<Self, Error> {
        Ok(Self {
            binding: config.binding,
            role: config.role,
            dtls: Association::fabric_wan(
                config.role,
                config.local,
                config.peer,
                super::BOOTSTRAP_BYTES.min(config.limits.packet_budget.bytes()),
                now,
            )?,
            limits: config.limits,
            protector: None,
            path: None,
            bindings: routes::Bindings::default(),
            history: history::History::new(config.binding, now, config.limits.packet_budget)?,
            now,
            dtls_deadline: Some(now),
            capability_deadline: None,
            offer_at: None,
            offer_attempted: false,
            accept_pending: false,
            incoming_owner: None,
            buffer: vec![0; POLL_BYTES],
            closed: false,
        })
    }

    /// Capability agreement needs an authenticated exporter but no media lease.
    pub fn control_ready(&self) -> bool {
        self.path.is_some()
    }

    pub const fn packet_budget(&self) -> super::PacketBudget {
        self.limits.packet_budget
    }

    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn lease(&self, now: Instant) -> Option<Lease> {
        if now < self.now {
            return None;
        }
        self.path.as_ref()?.lease(now)
    }

    pub fn send_budget(&self, now: Instant) -> Option<SendBudget> {
        self.history.send_budget(now, self.lease(now)?)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        self.dtls_deadline
            .into_iter()
            .chain(self.capability_deadline)
            .chain(self.offer_at)
            .chain(self.path.as_ref().and_then(Path::next_probe_at))
            .chain(self.path.as_ref().and_then(Path::qualification_expires_at))
            .chain(self.history.deadline(self.now))
            .min()
    }

    pub fn tick(&mut self, now: Instant, send: &mut Send<'_>) -> Result<(), Error> {
        self.advance(now)?;
        let result = self.run(None, send);
        self.finish(result)?;
        let result = self.flush_feedback(send);
        if result.is_err() {
            self.close();
        }
        result
    }

    /// Feed DTLS or protected APP on the staged path. Other paths do not get to
    /// authenticate control or move the local protocol clock.
    pub fn receive(
        &mut self,
        now: Instant,
        binding: Binding,
        wire: &[u8],
        send: &mut Send<'_>,
    ) -> Result<bool, Error> {
        if binding != self.binding {
            return Ok(false);
        }
        self.advance(now)?;
        let input = if matches!(wire, [0x80..=0xbf, 204, ..]) {
            self.receive_app(wire, send)?;
            None
        } else {
            Some(wire)
        };
        let result = self.run(input, send);
        self.finish(result).map(|()| true)
    }

    fn receive_app(&mut self, wire: &[u8], send: &mut Send<'_>) -> Result<(), Error> {
        let protector = self.protector.as_mut().ok_or(Error::Control)?;
        let (plain, _) = protector.open_rtcp(wire).map_err(Error::Protection)?;
        let app = App::parse(&plain, protector.remote.control, self.limits.packet_budget)
            .ok_or(Error::Control)?;
        match (self.role, app) {
            (Role::Server, App::Capability(Capability::Offer)) => self.accept_pending = true,
            (Role::Client, App::Capability(Capability::Accept)) if self.offer_attempted => {
                self.confirm();
            }
            (_, App::Owner(bytes)) => {
                // An owner datagram may overtake the accept. It cannot establish agreement.
                if self.control_ready() && self.incoming_owner.is_none() {
                    self.incoming_owner = Some(bytes.into());
                }
            }
            (_, App::Challenge(id)) => {
                let path = self.path.as_mut().ok_or(Error::Control)?;
                if !path.challenge(self.now, id, wire.len()) {
                    return Err(Error::Control);
                }
                self.send_app(App::Reply(id), send)?;
            }
            (_, App::Reply(id)) => {
                if !self
                    .path
                    .as_mut()
                    .is_some_and(|path| path.reply(self.now, id))
                {
                    return Err(Error::Control);
                }
            }
            _ => return Err(Error::Control),
        }
        Ok(())
    }

    fn send_app(&mut self, app: App<'_>, send: &mut Send<'_>) -> Result<Handoff<()>, Error> {
        let protector = self.protector.as_mut().ok_or(Error::Control)?;
        let result = protector
            .send_app(app, &mut self.buffer, self.binding.peer, send)
            .map_err(Error::Protection)?;
        if matches!(result, Handoff::Dropped(Dropped::Mtu))
            && let Some(path) = &mut self.path
        {
            path.invalidate(self.now, self.binding);
        }
        Ok(result)
    }

    /// Returns the exact UDP size, or None only on a definite local block.
    pub fn send_control(
        &mut self,
        now: Instant,
        bytes: &[u8],
        send: &mut Send<'_>,
    ) -> Result<Option<usize>, Error> {
        self.advance(now)?;
        if !self.control_ready() || !owner_control(bytes) {
            return Err(Error::Control);
        }
        match self.send_app(App::Owner(bytes), send) {
            Ok(Handoff::Accepted(write)) => Ok(Some(write.bytes())),
            Ok(Handoff::Retry(())) => Ok(None),
            Ok(Handoff::Dropped(_)) => Err(Error::Control),
            Err(error) => {
                self.close();
                Err(error)
            }
        }
    }

    pub fn take_control(&mut self) -> Option<Box<[u8]>> {
        self.incoming_owner.take()
    }

    fn advance(&mut self, now: Instant) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if now < self.now {
            return Err(Error::Time);
        }
        self.now = now;
        if self
            .capability_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.close();
            return Err(Error::Incompatible);
        }
        Ok(())
    }

    fn close(&mut self) {
        self.closed = true;
        self.dtls.close();
        self.protector = None;
        self.path = None;
        self.bindings.clear();
        let _ = self.history.sync(None, self.now);
        self.incoming_owner = None;
    }

    fn finish(&mut self, result: Result<(), Error>) -> Result<(), Error> {
        let result = result.and_then(|()| {
            self.prune_bindings()?;
            self.history.poll(self.now)
        });
        if result.is_err() {
            self.close();
        }
        result
    }

    fn run(&mut self, input: Option<&[u8]>, send: &mut Send<'_>) -> Result<(), Error> {
        self.enforce_feedback_deadline(self.now)?;
        self.dtls.handle_timeout(self.now)?;
        self.drain(send)?;
        if let Some(input) = input.filter(|packet| {
            packet.len() <= super::BOOTSTRAP_BYTES.min(self.limits.packet_budget.bytes())
        }) {
            self.dtls.handle_packet(input)?;
            self.drain(send)?;
        }
        if std::mem::take(&mut self.accept_pending)
            && matches!(
                self.send_app(App::Capability(Capability::Accept), send)?,
                Handoff::Accepted(_) | Handoff::Dropped(Dropped::Uncertain)
            )
        {
            self.confirm();
        }
        if self.offer_at.is_some_and(|at| self.now >= at) {
            self.offer_at = Some(self.now.checked_add(RETRY).ok_or(Error::Time)?);
            self.offer_attempted |= matches!(
                self.send_app(App::Capability(Capability::Offer), send)?,
                Handoff::Accepted(_) | Handoff::Dropped(Dropped::Uncertain)
            );
        }
        if let (Some(path), Some(protector)) = (&mut self.path, &mut self.protector) {
            path.probe(self.now, |id| {
                protector.send_app(
                    App::Challenge(id),
                    &mut self.buffer,
                    self.binding.peer,
                    send,
                )
            })
            .map_err(Error::Protection)?;
        }
        Ok(())
    }

    fn drain(&mut self, send: &mut Send<'_>) -> Result<(), Error> {
        for _ in 0..MAX_OUTPUTS {
            match self.dtls.poll_output(&mut self.buffer)? {
                Output::Datagram(wire) => {
                    if wire.len() > super::BOOTSTRAP_BYTES.min(self.limits.packet_budget.bytes()) {
                        return Err(Error::Incompatible);
                    }
                    if send(self.binding.peer, wire) == SocketOutcome::Mtu
                        && let Some(path) = &mut self.path
                    {
                        path.invalidate(self.now, self.binding);
                    }
                }
                Output::ApplicationData(_) => return Err(Error::Incompatible),
                Output::KeyingMaterial(material, profile) => {
                    if self.protector.is_some() {
                        return Err(Error::Incompatible);
                    }
                    self.protector = Some(
                        Protector::from_dtls_exporter(material, profile, self.role, self.limits)
                            .map_err(Error::Protection)?,
                    );
                    self.capability_deadline = Some(
                        self.now
                            .checked_add(CAPABILITY_TIMEOUT)
                            .ok_or(Error::Time)?,
                    );
                    if self.role == Role::Client {
                        self.offer_at = Some(self.now);
                    }
                }
                Output::Timeout(deadline) => {
                    self.dtls_deadline = Some(deadline);
                    return Ok(());
                }
                Output::Progress | Output::Connected => {}
                Output::BufferTooSmall { .. } => return Err(Error::Capacity),
                Output::Closed => return Err(Error::Closed),
            }
        }
        Err(Error::Capacity)
    }

    fn confirm(&mut self) {
        if self.path.is_none() {
            self.path = Some(Path::after_accept(
                self.binding,
                self.role,
                self.now,
                self.limits.packet_budget,
            ));
        }
        self.capability_deadline = None;
        self.offer_at = None;
    }
}

impl Protector {
    fn send_app(
        &mut self,
        app: App<'_>,
        buffer: &mut [u8],
        peer: SocketAddr,
        send: &mut Send<'_>,
    ) -> Result<Handoff<()>, super::Error> {
        let plain = app.encode(self.local.control, buffer, self.limits.packet_budget)?;
        let wire = self.seal_rtcp(plain)?;
        let result = write::finish((), wire.len(), send(peer, &wire));
        self.crypto.reclaim(wire);
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
