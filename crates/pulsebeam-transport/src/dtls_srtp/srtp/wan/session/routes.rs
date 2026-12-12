//! Local transport receipts for windows after the route owner authorizes the
//! scope. The caller matches the complete wire ACK and child installation
//! before activating a receipt. No packet can manufacture a receipt.

use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroU64},
    time::Instant,
};

use pulsebeam_core::packet::RtpPacket;

use crate::dtls_srtp::wan::{
    Direction, MAX_DATAGRAM_BYTES, RTP_TAG_BYTES,
    handoff::{Dropped, PrepareError, Prepared, Submission},
    index::{POSITION_MASK, original_index},
    rtp_header,
    write::Handoff,
};

use super::{Binding, Error, Lease, Send, Session};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    Live,
    Repair { position: u64 },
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
pub struct WindowSpec {
    pub authority: NonZeroU64,
    pub direction: Direction,
    pub start: u64,
    pub ssrc: NonZeroU32,
    pub purpose: Purpose,
    pub expires: Instant,
}

impl WindowSpec {
    pub(super) fn admits(self, sequence: u16) -> Option<u64> {
        let position = original_index(self.start, sequence)?;
        match self.purpose {
            Purpose::Live | Purpose::Rtx(_) => Some(position),
            Purpose::Repair { position: sought } if sought == position => Some(position),
            Purpose::Repair { .. } => None,
        }
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "live authority deadline published across controller, WAN socket and shard owners; the packet path only reads it"
)]
mod live_deadline;
pub use live_deadline::LiveDeadline;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowTicket {
    lease: Lease,
    spec: WindowSpec,
}

impl WindowTicket {
    pub const fn spec(self) -> WindowSpec {
        self.spec
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowPhase {
    Staged,
    Active,
    FeedbackOnly,
}

struct WindowState {
    ticket: WindowTicket,
    phase: WindowPhase,
    deadline: Option<LiveDeadline>,
}

impl WindowState {
    fn expires(&self) -> Instant {
        self.deadline
            .as_ref()
            .map_or(self.ticket.spec.expires, LiveDeadline::expires)
    }
}

#[derive(Default)]
pub(super) struct Windows(BTreeMap<(Direction, NonZeroU32), WindowState>);

impl Windows {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }
}

/// One position requested inside an authenticated, active send window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepairRequest {
    pub window: WindowTicket,
    pub position: u64,
}

pub struct Opened {
    pub window: WindowTicket,
    pub expires: Instant,
    pub position: u64,
    pub plaintext: Vec<u8>,
    pub repaired: bool,
}

impl Session {
    /// Stage nonce/replay state for a specific receiver-issued label. No data
    /// is usable until the exact local ticket is activated by the owner.
    pub fn stage_window(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: WindowSpec,
    ) -> Result<WindowTicket, Error> {
        self.stage_window_with_deadline(now, binding, spec, None)
    }

    pub fn stage_window_with_deadline(
        &mut self,
        now: Instant,
        binding: Binding,
        spec: WindowSpec,
        deadline: Option<LiveDeadline>,
    ) -> Result<WindowTicket, Error> {
        if binding != self.binding
            || spec.expires <= now
            || deadline.as_ref().is_some_and(|deadline| {
                !matches!(spec.purpose, Purpose::Live | Purpose::Rtx(_))
                    || deadline.expires() != spec.expires
            })
        {
            return Err(Error::Window);
        }
        if let Purpose::Repair { position } = spec.purpose
            && position & !POSITION_MASK != spec.start
        {
            return Err(Error::Window);
        }
        self.advance(now)?;
        self.prune_windows()?;
        let lease = self.lease(now).ok_or(Error::Window)?;
        let ticket = WindowTicket { lease, spec };
        if let Purpose::Rtx(binding) = spec.purpose {
            let (_, expires) = self
                .rtx_primary(ticket, binding, now)
                .ok_or(Error::Window)?;
            if !binding.admits(spec.ssrc)
                || spec.expires > expires
                || self.windows.0.values().any(|state| {
                    state.ticket.spec.direction == spec.direction && state.ticket.spec.ssrc != spec.ssrc
                        && matches!(state.ticket.spec.purpose, Purpose::Rtx(installed) if installed.primary == binding.primary)
                })
            {
                return Err(Error::Window);
            }
        }
        let key = (spec.direction, spec.ssrc);
        if let Some(state) = self.windows.0.get(&key) {
            return if state.ticket == ticket
                && state.phase != WindowPhase::FeedbackOnly
                && state.deadline.is_none()
                && deadline.is_none()
            {
                Ok(ticket)
            } else {
                Err(Error::Window)
            };
        }
        self.protector
            .as_mut()
            .ok_or(Error::Window)?
            .install(spec.direction, spec.ssrc, spec.start)
            .map_err(Error::Protection)?;
        self.windows.0.insert(
            key,
            WindowState {
                ticket,
                phase: WindowPhase::Staged,
                deadline,
            },
        );
        Ok(ticket)
    }

    pub fn stage_rtx(
        &mut self,
        now: Instant,
        primary: WindowTicket,
        alias: NonZeroU32,
        [primary_pt, repair_pt]: [u8; 2],
    ) -> Result<WindowTicket, Error> {
        let primary_spec = primary.spec;
        let parent = self
            .windows
            .0
            .get(&(primary_spec.direction, primary_spec.ssrc))
            .filter(|state| state.ticket == primary && primary_spec.purpose == Purpose::Live)
            .ok_or(Error::Window)?;
        let deadline = parent.deadline.clone();
        let spec = WindowSpec {
            start: 0,
            ssrc: alias,
            purpose: Purpose::Rtx(Rtx {
                primary: primary_spec.ssrc,
                primary_pt,
                repair_pt,
            }),
            expires: parent.expires(),
            ..primary_spec
        };
        self.stage_window_with_deadline(now, self.binding, spec, deadline)
    }

    pub fn activate_window(&mut self, now: Instant, ticket: WindowTicket) -> Result<(), Error> {
        self.advance(now)?;
        self.prune_windows()?;
        if let Purpose::Rtx(binding) = ticket.spec.purpose
            && self.rtx_primary(ticket, binding, now).is_none()
        {
            return Err(Error::Window);
        }
        let state = self
            .windows
            .0
            .get_mut(&(ticket.spec.direction, ticket.spec.ssrc))
            .ok_or(Error::Window)?;
        if state.ticket != ticket || state.phase == WindowPhase::FeedbackOnly {
            return Err(Error::Window);
        }
        state.phase = WindowPhase::Active;
        Ok(())
    }

    pub fn retire_window(&mut self, ticket: WindowTicket) -> bool {
        let key = (ticket.spec.direction, ticket.spec.ssrc);
        let Some(state) = self
            .windows
            .0
            .get_mut(&key)
            .filter(|state| state.ticket == ticket && state.phase != WindowPhase::FeedbackOnly)
        else {
            return false;
        };
        if state.phase == WindowPhase::Active
            && matches!(ticket.spec.purpose, Purpose::Repair { .. })
        {
            // A one-shot repair can be freed by the application before its paced
            // RTCP receipt arrives. Preserve only feedback for media already sent.
            state.phase = WindowPhase::FeedbackOnly;
        } else {
            self.windows.0.remove(&key);
        }
        if ticket.spec.direction == Direction::Send {
            self.history.retire_send(ticket.spec.ssrc);
        }
        if let Some(protector) = &mut self.protector {
            protector.retire(ticket.spec.direction, ticket.spec.ssrc);
        }
        if ticket.spec.purpose == Purpose::Live {
            self.windows.0.retain(|&(direction, ssrc), state| {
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
        self.prune_windows().is_ok()
    }

    pub fn prepare_media(
        &mut self,
        now: Instant,
        ticket: WindowTicket,
        position: u64,
        plaintext: &[u8],
    ) -> Result<Prepared, Error> {
        self.advance(now)?;
        let expires = self.active_deadline(ticket, now).ok_or(Error::Window)?;
        if ticket.spec.direction != Direction::Send
            || matches!(ticket.spec.purpose, Purpose::Rtx(_))
            || plaintext.len() > MAX_DATAGRAM_BYTES
        {
            return Err(Error::Window);
        }
        let header = rtp_header(plaintext, 0).map_err(|err| Error::Protection(err.into()))?;
        if ticket.spec.ssrc.get() != header.ssrc
            || ticket.spec.admits(header.sequence) != Some(position)
        {
            return Err(Error::Window);
        }
        self.prepare_packet(now, expires, plaintext)
    }

    /// Prepare a cache hit for the exact requested primary. The emission owner
    /// still owns the retained packet and passes its original expiry.
    pub fn prepare_rtx(
        &mut self,
        now: Instant,
        repair: WindowTicket,
        request: RepairRequest,
        repair_sequence: u16,
        original: &[u8],
        expires: Instant,
    ) -> Result<Prepared, Error> {
        self.advance(now)?;
        let Purpose::Rtx(binding) = repair.spec.purpose else {
            return Err(Error::Window);
        };
        if repair.spec.direction != Direction::Send
            || now >= expires
            || self
                .rtx_primary(repair, binding, now)
                .is_none_or(|(window, _)| window != request.window)
            || repair.spec.admits(repair_sequence).is_none()
        {
            return Err(Error::Window);
        }
        let expires = self
            .active_deadline(repair, now)
            .ok_or(Error::Window)?
            .min(expires);
        let packet = RtpPacket::parse(original).map_err(|_| Error::Window)?;
        if packet.ssrc() != binding.primary.get()
            || packet.payload_type() != binding.primary_pt
            || request.window.spec.admits(packet.sequence()) != Some(request.position)
        {
            return Err(Error::Window);
        }
        let plaintext = packet
            .serialize_rtx(
                repair.spec.ssrc.get(),
                binding.repair_pt,
                repair_sequence,
                MAX_DATAGRAM_BYTES - RTP_TAG_BYTES,
            )
            .ok_or(Error::Window)?;
        self.prepare_packet(now, expires, &plaintext)
    }

    fn prepare_packet(
        &mut self,
        now: Instant,
        expires: Instant,
        plaintext: &[u8],
    ) -> Result<Prepared, Error> {
        let path = self.path.as_ref().ok_or(Error::Window)?;
        self.protector
            .as_mut()
            .ok_or(Error::Window)?
            .prepare_rtp(path, now, expires, plaintext)
            .map_err(|error| match error {
                PrepareError::Stale => Error::Window,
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
        let Some((ssrc, sequence)) = prepared.route() else {
            return Submission::Dropped(Dropped::Stale);
        };
        let Some(ssrc) = NonZeroU32::new(ssrc) else {
            return Submission::Dropped(Dropped::Stale);
        };
        let Some(route) = self.windows.0.get(&(Direction::Send, ssrc)) else {
            return Submission::Dropped(Dropped::Stale);
        };
        let ticket = route.ticket;
        let Some(position) = ticket.spec.admits(sequence) else {
            return Submission::Dropped(Dropped::Stale);
        };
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
        let _ = self.prune_windows();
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
        if binding != self.binding || wire.len() > MAX_DATAGRAM_BYTES {
            return Err(Error::Window);
        }
        self.advance(now)?;
        let header =
            rtp_header(wire, RTP_TAG_BYTES).map_err(|err| Error::Protection(err.into()))?;
        let ssrc = NonZeroU32::new(header.ssrc).ok_or(Error::Window)?;
        let window = self
            .windows
            .0
            .get(&(Direction::Receive, ssrc))
            .ok_or(Error::Window)?
            .ticket;
        let expires = self.active_deadline(window, now).ok_or(Error::Window)?;
        let position = window.spec.admits(header.sequence).ok_or(Error::Window)?;
        let plaintext = self
            .protector
            .as_mut()
            .ok_or(Error::Window)?
            .open_rtp(wire)
            .map_err(Error::Protection)?;
        self.history.observe(now, ssrc, position, ecn);
        if let Purpose::Rtx(binding) = window.spec.purpose {
            let (primary, _) = self
                .rtx_primary(window, binding, now)
                .ok_or(Error::Window)?;
            let restored = RtpPacket::parse(&plaintext).map_err(|_| Error::Window)?;
            if restored.payload_type() != binding.repair_pt {
                return Err(Error::Window);
            }
            let sequence = restored.rtx_original_sequence().ok_or(Error::Window)?;
            let position = primary.spec.admits(sequence).ok_or(Error::Window)?;
            let plaintext = restored
                .restore_rtx(primary.spec.ssrc.get(), binding.primary_pt)
                .ok_or(Error::Window)?;
            return Ok(Opened {
                window: primary,
                expires,
                position,
                plaintext,
                repaired: true,
            });
        }
        Ok(Opened {
            window,
            expires,
            position,
            plaintext,
            repaired: false,
        })
    }

    pub(super) fn feedback_window(
        &self,
        direction: Direction,
        ssrc: NonZeroU32,
        now: Instant,
    ) -> Option<WindowSpec> {
        let state = self.windows.0.get(&(direction, ssrc))?;
        let ticket = state.ticket;
        let expires = state.expires();
        (state.phase != WindowPhase::Staged
            && now < expires
            && self.lease(now) == Some(ticket.lease))
        .then_some(WindowSpec {
            expires,
            ..ticket.spec
        })
    }

    pub(super) fn repair_window(&self, ssrc: NonZeroU32, now: Instant) -> Option<WindowTicket> {
        let ticket = self.windows.0.get(&(Direction::Send, ssrc))?.ticket;
        (ticket.spec.purpose == Purpose::Live && self.active_deadline(ticket, now).is_some())
            .then_some(ticket)
    }

    fn rtx_primary(
        &self,
        repair: WindowTicket,
        binding: Rtx,
        now: Instant,
    ) -> Option<(WindowTicket, Instant)> {
        let primary = self
            .windows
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

    pub(super) fn active_deadline(&self, ticket: WindowTicket, now: Instant) -> Option<Instant> {
        let state = self
            .windows
            .0
            .get(&(ticket.spec.direction, ticket.spec.ssrc))?;
        let expires = state.expires();
        if now >= expires
            || self.lease(now) != Some(ticket.lease)
            || state.phase != WindowPhase::Active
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

    pub(super) fn prune_windows(&mut self) -> Result<(), Error> {
        let lease = self.lease(self.now);
        let now = self.now;
        if let Err(error) = self.history.sync(lease, now) {
            self.close();
            return Err(error);
        }
        let protector = &mut self.protector;
        let history = &mut self.history;
        self.windows.0.retain(|&(direction, ssrc), state| {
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
