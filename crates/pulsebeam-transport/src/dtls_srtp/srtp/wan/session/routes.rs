//! Local transport receipts for bindings after the route owner authorizes the
//! scope. The caller matches the complete wire ACK and child installation
//! before activating a receipt. No packet can manufacture a receipt.

use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroU64},
    time::Instant,
};

use pulsebeam_core::packet::RtpPacket;

use crate::dtls_srtp::wan::{
    Direction, RTP_TAG_BYTES,
    handoff::{Dropped, PrepareError, Prepared, Submission},
    rtp_header,
    write::Handoff,
};

use super::{Binding, Error, Lease, Send, Session};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    Live,
    Rtx(Rtx),
}

/// Negotiated RFC 4588 association to the primary within this direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rtx {
    pub primary: NonZeroU32,
    pub primary_pt: u8,
    pub repair_pt: u8,
}

impl Rtx {
    fn admits(self, ssrc: NonZeroU32) -> bool {
        self.primary != ssrc
            && self.primary_pt != self.repair_pt
            && [self.primary_pt, self.repair_pt]
                .into_iter()
                .all(pulsebeam_core::packet::mux_payload_type)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingSpec {
    pub authority: NonZeroU64,
    pub direction: Direction,
    pub ssrc: NonZeroU32,
    pub purpose: Purpose,
    pub expires: Instant,
}

#[allow(
    clippy::disallowed_types,
    reason = "control renews one shared expiry; installed route bindings read it without a control round trip"
)]
mod live_deadline;
pub use live_deadline::LiveDeadline;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingTicket {
    lease: Lease,
    spec: BindingSpec,
}

impl BindingTicket {
    pub const fn spec(self) -> BindingSpec {
        self.spec
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingPhase {
    Staged,
    Active,
}

struct BindingState {
    ticket: BindingTicket,
    phase: BindingPhase,
    deadline: Option<LiveDeadline>,
}

impl BindingState {
    fn expires(&self) -> Instant {
        self.deadline
            .as_ref()
            .map_or(self.ticket.spec.expires, LiveDeadline::expires)
    }
}

#[derive(Default)]
pub(super) struct Bindings(BTreeMap<(Direction, NonZeroU32), BindingState>);

impl Bindings {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

/// One primary transmission requested on an authenticated send binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepairRequest {
    pub ticket: BindingTicket,
    pub position: u64,
}

pub struct Opened {
    pub ticket: BindingTicket,
    pub expires: Instant,
    pub position: u64,
    pub plaintext: Vec<u8>,
    pub repaired: bool,
}

impl Session {
    /// Stage nonce/replay state for a specific receiver-issued label. No data
    /// is usable until the exact local ticket is activated by the owner.
    pub fn stage_binding(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: BindingSpec,
    ) -> Result<BindingTicket, Error> {
        self.stage_binding_with_deadline(now, binding, spec, None)
    }

    pub fn stage_binding_with_deadline(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: BindingSpec,
        deadline: Option<LiveDeadline>,
    ) -> Result<BindingTicket, Error> {
        if binding != self.binding
            || spec.expires <= now
            || deadline
                .as_ref()
                .is_some_and(|deadline| deadline.expires() != spec.expires)
        {
            return Err(Error::MediaBinding);
        }
        self.advance(now)?;
        self.prune_bindings()?;
        let lease = self.lease(now).ok_or(Error::MediaBinding)?;
        let ticket = BindingTicket { lease, spec };
        if let Purpose::Rtx(binding) = spec.purpose {
            let (_, expires) = self
                .rtx_primary(ticket, binding, now)
                .ok_or(Error::MediaBinding)?;
            if !binding.admits(spec.ssrc)
                || spec.expires > expires
                || self.bindings.0.values().any(|state| {
                    state.ticket.spec.direction == spec.direction && state.ticket.spec.ssrc != spec.ssrc
                        && matches!(state.ticket.spec.purpose, Purpose::Rtx(installed) if installed.primary == binding.primary)
                })
            {
                return Err(Error::MediaBinding);
            }
        }
        let key = (spec.direction, spec.ssrc);
        if let Some(state) = self.bindings.0.get(&key) {
            return if state.ticket == ticket && state.deadline.is_none() && deadline.is_none() {
                Ok(ticket)
            } else {
                Err(Error::MediaBinding)
            };
        }
        self.protector
            .as_mut()
            .ok_or(Error::MediaBinding)?
            .install(spec.direction, spec.ssrc)
            .map_err(Error::Protection)?;
        self.bindings.0.insert(
            key,
            BindingState {
                ticket,
                phase: BindingPhase::Staged,
                deadline,
            },
        );
        Ok(ticket)
    }

    pub fn stage_rtx(
        &mut self,
        now: Instant,
        primary: BindingTicket,
        alias: NonZeroU32,
        [primary_pt, repair_pt]: [u8; 2],
    ) -> Result<BindingTicket, Error> {
        let primary_spec = primary.spec;
        let parent = self
            .bindings
            .0
            .get(&(primary_spec.direction, primary_spec.ssrc))
            .filter(|state| state.ticket == primary && primary_spec.purpose == Purpose::Live)
            .ok_or(Error::MediaBinding)?;
        let deadline = parent.deadline.clone();
        let spec = BindingSpec {
            ssrc: alias,
            purpose: Purpose::Rtx(Rtx {
                primary: primary_spec.ssrc,
                primary_pt,
                repair_pt,
            }),
            expires: parent.expires(),
            ..primary_spec
        };
        self.stage_binding_with_deadline(now, self.binding, spec, deadline)
    }

    pub fn activate_binding(&mut self, now: Instant, ticket: BindingTicket) -> Result<(), Error> {
        self.advance(now)?;
        self.prune_bindings()?;
        if let Purpose::Rtx(binding) = ticket.spec.purpose
            && self.rtx_primary(ticket, binding, now).is_none()
        {
            return Err(Error::MediaBinding);
        }
        let state = self
            .bindings
            .0
            .get_mut(&(ticket.spec.direction, ticket.spec.ssrc))
            .ok_or(Error::MediaBinding)?;
        if state.ticket != ticket || state.phase != BindingPhase::Staged {
            return Err(Error::MediaBinding);
        }
        state.phase = BindingPhase::Active;
        Ok(())
    }

    pub fn retire_binding(&mut self, ticket: BindingTicket) -> bool {
        let key = (ticket.spec.direction, ticket.spec.ssrc);
        if self
            .bindings
            .0
            .get(&key)
            .is_none_or(|state| state.ticket != ticket)
        {
            return false;
        }
        self.bindings.0.remove(&key);
        if ticket.spec.direction == Direction::Send {
            self.history.retire_send(ticket.spec.ssrc);
        }
        if let Some(protector) = &mut self.protector {
            protector.retire(ticket.spec.direction, ticket.spec.ssrc);
        }
        if ticket.spec.purpose == Purpose::Live {
            self.bindings.0.retain(|&(direction, ssrc), state| {
                if direction == ticket.spec.direction
                    && matches!(state.ticket.spec.purpose, Purpose::Rtx(binding) if binding.primary == ticket.spec.ssrc) {
                    if direction == Direction::Send {
                        self.history.retire_send(ssrc);
                    }
                    if let Some(protector) = &mut self.protector {
                        protector.retire(direction, ssrc);
                    }
                    false
                } else {
                    true
                }
            });
        }
        true
    }

    /// Path generation changes fence queued receipts and ciphertext. A new
    /// address or key epoch requires a fresh session instead.
    pub fn replace_path(&mut self, now: Instant, binding: Binding) -> bool {
        if self.binding.peer != binding.peer || self.advance(now).is_err() {
            return false;
        }
        if !self
            .path
            .as_mut()
            .is_some_and(|path| path.replace(now, binding))
        {
            return false;
        }
        self.binding = binding;
        self.incoming_owner = None;
        self.prune_bindings().is_ok()
    }

    pub fn prepare_media(
        &mut self,
        now: Instant,
        ticket: BindingTicket,
        plaintext: &[u8],
    ) -> Result<Prepared, Error> {
        self.advance(now)?;
        let expires = self
            .active_deadline(ticket, now)
            .ok_or(Error::MediaBinding)?;
        if ticket.spec.direction != Direction::Send
            || matches!(ticket.spec.purpose, Purpose::Rtx(_))
            || plaintext.len() > self.limits.packet_budget.bytes()
        {
            return Err(Error::MediaBinding);
        }
        let header = rtp_header(plaintext, 0).map_err(|err| Error::Protection(err.into()))?;
        if ticket.spec.ssrc.get() != header.ssrc {
            return Err(Error::MediaBinding);
        }
        self.prepare_packet(now, expires, plaintext)
    }

    /// Prepare a cache hit for the exact requested primary. The emission owner
    /// still owns the retained packet and passes its original expiry.
    pub fn prepare_rtx(
        &mut self,
        now: Instant,
        repair: BindingTicket,
        request: RepairRequest,
        original: &[u8],
        expires: Instant,
    ) -> Result<Prepared, Error> {
        self.advance(now)?;
        let Purpose::Rtx(binding) = repair.spec.purpose else {
            return Err(Error::MediaBinding);
        };
        if repair.spec.direction != Direction::Send
            || now >= expires
            || self
                .rtx_primary(repair, binding, now)
                .is_none_or(|(ticket, _)| ticket != request.ticket)
        {
            return Err(Error::MediaBinding);
        }
        let expires = self
            .active_deadline(repair, now)
            .ok_or(Error::MediaBinding)?
            .min(expires);
        let packet = RtpPacket::parse(original).map_err(|_| Error::MediaBinding)?;
        if packet.ssrc() != binding.primary.get()
            || packet.payload_type() != binding.primary_pt
            || self
                .protector
                .as_ref()
                .and_then(|p| p.send.sent_index(binding.primary.get(), packet.sequence()))
                != Some(request.position)
        {
            return Err(Error::MediaBinding);
        }
        let plaintext = packet
            .serialize_rtx(
                repair.spec.ssrc.get(),
                binding.repair_pt,
                0,
                self.limits.packet_budget.bytes().strict_sub(RTP_TAG_BYTES),
            )
            .ok_or(Error::MediaBinding)?;
        self.prepare_packet(now, expires, &plaintext)
    }

    fn prepare_packet(
        &mut self,
        now: Instant,
        expires: Instant,
        plaintext: &[u8],
    ) -> Result<Prepared, Error> {
        let path = self.path.as_ref().ok_or(Error::MediaBinding)?;
        self.protector
            .as_mut()
            .ok_or(Error::MediaBinding)?
            .prepare_rtp(path, now, expires, plaintext)
            .map_err(|error| match error {
                PrepareError::Stale => Error::MediaBinding,
                PrepareError::Seal(error) => Error::Protection(error),
            })
    }

    pub fn submit_media(
        &mut self,
        now: Instant,
        prepared: Prepared,
        send: &mut Send<'_>,
    ) -> Submission {
        self.submit_media_with_reserve(now, prepared, 0, send)
    }

    /// Leave room in the existing flight window for higher priority media.
    /// Only a successful socket write charges the bytes actually sent.
    pub fn submit_media_with_reserve(
        &mut self,
        now: Instant,
        prepared: Prepared,
        reserve_bytes: usize,
        send: &mut Send<'_>,
    ) -> Submission {
        if self.advance(now).is_err() || self.enforce_feedback_deadline(now).is_err() {
            return Submission::Dropped(Dropped::Stale);
        }
        let Some((ssrc, position)) = self.protector.as_ref().and_then(|p| prepared.route(p)) else {
            return Submission::Dropped(Dropped::Stale);
        };
        let Some(ssrc) = NonZeroU32::new(ssrc) else {
            return Submission::Dropped(Dropped::Stale);
        };
        let Some(route) = self.bindings.0.get(&(Direction::Send, ssrc)) else {
            return Submission::Dropped(Dropped::Stale);
        };
        let ticket = route.ticket;

        if self.active_deadline(ticket, now).is_none() {
            return Submission::Dropped(Dropped::Stale);
        }
        let (Some(protector), Some(path)) = (&mut self.protector, &mut self.path) else {
            return Submission::Dropped(Dropped::Stale);
        };
        match self.history.ready(now, prepared.wire_len(), reserve_bytes) {
            pulsebeam_cc::Readiness::Ready => {}
            pulsebeam_cc::Readiness::Pacing { deadline } => {
                return Submission::Deferred {
                    prepared,
                    deadline: deadline.and_then(|at| self.history.instant(at)),
                };
            }
            pulsebeam_cc::Readiness::CongestionWindow => {
                return Submission::Deferred {
                    prepared,
                    deadline: None,
                };
            }
            _ => return Submission::Dropped(Dropped::Stale),
        }
        let Ok(commit) = self
            .history
            .prepare(now, ssrc, position, prepared.wire_len())
        else {
            return Submission::Dropped(Dropped::Failed);
        };
        let submission = match protector.handoff(path, now, prepared, send) {
            Handoff::Accepted(write) => {
                let submission = Submission::Accepted {
                    bytes: write.bytes(),
                    index: Some(position),
                };
                if self.history.accepted(now, commit, write).is_err() {
                    // The socket receipt is still final even if accounting fails.
                    self.close();
                    return submission;
                }
                submission
            }
            other => other.into(),
        };
        let _ = self.prune_bindings();
        submission
    }

    pub fn open_media(
        &mut self,
        now: Instant,
        binding: Binding,
        wire: &[u8],
    ) -> Result<Opened, Error> {
        self.open_media_with_ecn(now, binding, wire, None)
    }

    pub fn open_media_with_ecn(
        &mut self,
        now: Instant,
        binding: Binding,
        wire: &[u8],
        ecn: Option<super::Ecn>,
    ) -> Result<Opened, Error> {
        if binding != self.binding || wire.len() > self.limits.packet_budget.bytes() {
            return Err(Error::MediaBinding);
        }
        self.advance(now)?;
        let header =
            rtp_header(wire, RTP_TAG_BYTES).map_err(|err| Error::Protection(err.into()))?;
        let ssrc = NonZeroU32::new(header.ssrc).ok_or(Error::MediaBinding)?;
        let ticket = self
            .bindings
            .0
            .get(&(Direction::Receive, ssrc))
            .ok_or(Error::MediaBinding)?
            .ticket;
        let expires = self
            .active_deadline(ticket, now)
            .ok_or(Error::MediaBinding)?;
        let (position, mut plaintext) = self
            .protector
            .as_mut()
            .ok_or(Error::MediaBinding)?
            .open_parsed_rtp(wire, &header)
            .map_err(Error::Protection)?;
        self.history.observe(now, ssrc, position, ecn);
        if let Purpose::Rtx(binding) = ticket.spec.purpose {
            let (primary, _) = self
                .rtx_primary(ticket, binding, now)
                .ok_or(Error::MediaBinding)?;
            let sequence = RtpPacket::restore_rtx(
                &mut plaintext,
                binding.repair_pt,
                primary.spec.ssrc.get(),
                binding.primary_pt,
            )
            .ok_or(Error::MediaBinding)?;
            let position = self
                .protector
                .as_ref()
                .and_then(|p| p.receive.received_index(primary.spec.ssrc.get(), sequence))
                .ok_or(Error::MediaBinding)?;
            return Ok(Opened {
                ticket: primary,
                expires,
                position,
                plaintext,
                repaired: true,
            });
        }
        Ok(Opened {
            ticket,
            expires,
            position,
            plaintext,
            repaired: false,
        })
    }

    pub(super) fn feedback_binding(
        &self,
        direction: Direction,
        ssrc: NonZeroU32,
        now: Instant,
    ) -> Option<BindingSpec> {
        let ticket = self.bindings.0.get(&(direction, ssrc))?.ticket;
        Some(BindingSpec {
            expires: self.active_deadline(ticket, now)?,
            ..ticket.spec
        })
    }

    pub(super) fn live_sender(&self, ssrc: NonZeroU32, now: Instant) -> Option<BindingTicket> {
        let ticket = self.bindings.0.get(&(Direction::Send, ssrc))?.ticket;
        (ticket.spec.purpose == Purpose::Live && self.active_deadline(ticket, now).is_some())
            .then_some(ticket)
    }

    fn rtx_primary(
        &self,
        repair: BindingTicket,
        binding: Rtx,
        now: Instant,
    ) -> Option<(BindingTicket, Instant)> {
        let primary = self
            .bindings
            .0
            .get(&(repair.spec.direction, binding.primary))?
            .ticket;
        if primary.spec.authority != repair.spec.authority
            || primary.lease != repair.lease
            || primary.spec.purpose != Purpose::Live
        {
            return None;
        }
        Some((primary, self.active_deadline(primary, now)?))
    }

    pub(super) fn active_deadline(&self, ticket: BindingTicket, now: Instant) -> Option<Instant> {
        let state = self
            .bindings
            .0
            .get(&(ticket.spec.direction, ticket.spec.ssrc))?;
        let expires = state.expires();
        if now >= expires
            || self.lease(now) != Some(ticket.lease)
            || state.phase != BindingPhase::Active
            || state.ticket != ticket
        {
            return None;
        }
        if let Purpose::Rtx(binding) = ticket.spec.purpose {
            let (_, parent_expires) = self.rtx_primary(ticket, binding, now)?;
            return Some(expires.min(parent_expires));
        }
        Some(expires)
    }

    pub(super) fn prune_bindings(&mut self) -> Result<(), Error> {
        let lease = self.lease(self.now);
        let now = self.now;
        if let Err(error) = self.history.sync(lease, now) {
            self.close();
            return Err(error);
        }
        let protector = &mut self.protector;
        let history = &mut self.history;
        self.bindings.0.retain(|&(direction, ssrc), state| {
            if now < state.expires() && lease == Some(state.ticket.lease) {
                return true;
            }
            if direction == Direction::Send {
                history.retire_send(ssrc);
            }
            if let Some(protector) = protector {
                protector.retire(direction, ssrc);
            }
            false
        });
        Ok(())
    }
}
