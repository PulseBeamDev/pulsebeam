//! Appendix D selection for one consumer output. Peer bindings and packet admission
//! are deliberately not part of this lifetime.

use super::assembly::DropReason;
use super::{
    Bytes, Codec, Configuration, PacketBudget, Picture, Position, Rejection, assembly::Complete,
};
use crate::rtp_window::Usage;
use std::time::{Duration, Instant};

/// Assembly preserves the wire timestamp. Only a client output can
/// extend it against that output's last committed picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate<T = i64> {
    pub picture: Picture,
    pub first: Position,
    pub sample: T,
    pub expires: Instant,
}

impl<T> Candidate<T> {
    fn with_sample<U>(self, sample: U) -> Candidate<U> {
        Candidate {
            picture: self.picture,
            first: self.first,
            sample,
            expires: self.expires,
        }
    }
}

impl Candidate {
    pub fn wire(self) -> Candidate<u32> {
        let [a, b, c, d, ..] = self.sample.to_le_bytes();
        self.with_sample(u32::from_le_bytes([a, b, c, d]))
    }
}

mod client;
pub use client::ClientPacket;

#[derive(Clone, Copy)]
struct Acquisition {
    slot: u8,
    deadline: Instant,
}

#[derive(Clone, Copy)]
struct Room {
    units: usize,
    space: Usage,
}

impl Room {
    fn take(&mut self, unit: &Complete) -> bool {
        let packets = unit.packets().len();
        if self.units == 0 || self.space.packets < packets || self.space.bytes < unit.bytes {
            return false;
        }
        self.units = self.units.strict_sub(1);
        self.space.packets = self.space.packets.strict_sub(packets);
        self.space.bytes = self.space.bytes.strict_sub(unit.bytes);
        true
    }
}

/// How far the reserved picture progressed on the client leg.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Handoff {
    /// Not even the first primary was protected.
    Cancelled,
    /// Protection issued a number but the first handoff failed.
    Refused,
    /// The writer accepted a prefix without the marked end.
    Partial {
        accepted: usize,
    },
    Complete,
}

struct Queued {
    proposed: Configuration,
    idr_start: Option<usize>,
}

pub struct Output {
    codec: Codec,
    next_client_frame: Option<u16>,
    config: Configuration,
    queued: Option<Queued>,
    active: Option<u8>,
    // During overlap the old slot can need a fresh entry before the switch is due.
    recover_by: Option<Instant>,
    pending: Option<Acquisition>,
    last: Option<Candidate>,
    high: [Option<Position>; 3],
    ready: Vec<Complete>,
    max_units: usize,
    capacity: Usage,
    recovery_timeout: Duration,
}

impl Output {
    /// Independent reservations for the active and desired slots keep a
    /// stalled acquisition from consuming the incumbent's repair space.
    /// Supply an initial output frame number only when the client negotiated DD.
    pub fn new(
        codec: Codec,
        max_units: usize,
        capacity: Usage,
        recovery_timeout: Duration,
        next_client_frame: Option<u16>,
    ) -> Option<Self> {
        if max_units == 0
            || max_units > capacity.packets
            || capacity.packets > usize::from(u16::MAX)
            || capacity.bytes == 0
            || capacity.bytes > crate::h264::MAX_ACCESS_UNIT_SIZE
        {
            return None;
        }
        Some(Self {
            codec,
            next_client_frame,
            config: Configuration::default(),
            queued: None,
            active: None,
            recover_by: None,
            pending: None,
            last: None,
            high: [None; 3],
            ready: Vec::new(),
            max_units,
            capacity,
            recovery_timeout: recovery_timeout.min(super::SERVICE_HORIZON),
        })
    }

    /// A suspended or timed-out output contributes zero. Other outputs aggregate
    /// their own masks independently, even when a join leaves the union unchanged.
    pub fn demand(&self) -> u32 {
        self.active.map_or(0, |s| 1 << s) | self.pending.map_or(0, |p| 1 << p.slot)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .map(|p| p.deadline)
            .chain(self.recover_by)
            .chain(self.ready.iter().map(|unit| unit.metadata().expires))
            .min()
    }

    pub fn request(
        &mut self,
        now: Instant,
        desired: Option<u8>,
        overlap: bool,
        deadline: Instant,
    ) -> Result<(), Rejection> {
        let deadline = deadline.min(now.checked_add(super::SERVICE_HORIZON).unwrap_or(now));
        let slot = desired.unwrap_or(0);
        if slot >= Picture::TARGETS {
            return Err(Rejection::UnknownSlot);
        }
        if self.active == Some(slot) {
            // Cancelling the switch does not restart an existing recovery.
            self.pending = self.recover_by.take().map(|due| Acquisition {
                slot,
                deadline: deadline.min(due),
            });
            if self.pending.is_some() {
                self.active = None;
            }
        } else {
            if !overlap {
                self.active = None;
                self.recover_by = None;
            }
            let deadline = self
                .pending
                .filter(|p| p.slot == slot)
                .map_or(deadline, |p| p.deadline.min(deadline));
            self.pending = Some(Acquisition { slot, deadline });
        }
        self.prune();
        Ok(())
    }

    pub fn suspend(&mut self) {
        self.pending = None;
        self.active = None;
        self.recover_by = None;
        self.ready.clear();
    }

    /// Settle decoder history before preparing a successor. Cancelling a
    /// reservation does not rewind the sample, position or selection frontiers.
    pub fn settle(
        &mut self,
        now: Instant,
        first: Position,
        handoff: Handoff,
        recovery_deadline: Instant,
    ) -> bool {
        let Some(last) = self.last.filter(|last| last.first == first) else {
            return false;
        };
        let Some(queued) = self.queued.take() else {
            return false;
        };
        match handoff {
            Handoff::Complete => self.config = queued.proposed,
            Handoff::Partial { accepted }
                if queued.idr_start.is_some_and(|start| start < accepted) =>
            {
                if let Configuration::H264(proposed) = queued.proposed {
                    let mut current = match self.config {
                        Configuration::H264(state) => state,
                        _ => Default::default(),
                    };
                    current.expose_idr(proposed);
                    self.config = Configuration::H264(current);
                }
            }
            _ => {}
        }
        if handoff != Handoff::Cancelled {
            self.next_client_frame = self.next_client_frame.map(|n| n.wrapping_add(1));
        }
        if handoff != Handoff::Complete {
            // A stalled writer may wake after both media and recovery expired.
            self.interrupt(now.min(last.expires), Some(recovery_deadline));
        }
        true
    }

    /// Only loss in the current committed chain may interrupt it. The caller
    /// supplies the last affected commitment, not a lost transport sequence.
    pub fn lose_continuity(&mut self, now: Instant, affected: Position, deadline: Instant) {
        if self.last.is_some_and(|last| last.first == affected) {
            self.interrupt(now, Some(deadline));
        }
    }

    fn interrupt(&mut self, now: Instant, cutoff: Option<Instant>) {
        if let Some(slot) = self.active {
            self.discard_chain(slot);
            let local = now.checked_add(self.recovery_timeout).unwrap_or(now);
            let deadline = cutoff.map_or(local, |end| end.min(local));
            if self.pending.is_some() {
                self.recover_by = Some(self.recover_by.map_or(deadline, |due| due.min(deadline)));
            } else {
                self.active = None;
                self.pending = Some(Acquisition { slot, deadline });
            }
        }
    }

    /// Returns the unavailable slot exactly once for the local policy owner.
    pub fn expire(&mut self, now: Instant) -> Option<u8> {
        self.expire_units(now, None);
        if self.pending.is_some_and(|p| now >= p.deadline) {
            if self.recover_by.take().is_some() {
                self.active = None;
            }
            let expired = self.pending.take();
            self.prune();
            return expired.map(|p| p.slot);
        }
        if self.recover_by.is_some_and(|due| now >= due) {
            self.recover_by = None;
            let expired = self.active.take();
            self.prune();
            return expired;
        }
        None
    }

    fn possible(last: Option<Candidate<u32>>, c: Candidate<u32>) -> bool {
        let Some(last) = last else { return true };
        if !(1..1 << 31).contains(&c.sample.wrapping_sub(last.sample)) {
            return false;
        }
        let Some(distance) = c.picture.distance else {
            return true;
        };
        if last.picture.slot != c.picture.slot {
            return true;
        }
        // At least one N per frame. Within one position cycle an ordinal
        // cannot alias, and its predecessor cannot predate the commitment.
        let span = c.first.get().saturating_sub(last.first.get());
        let frames = c.picture.number.wrapping_sub(last.picture.number);
        span > u64::from(u16::MAX) || (frames >= distance && u64::from(frames) <= span)
    }

    fn prune(&mut self) {
        let demand = self.demand();
        let last = self.last.map(Candidate::wire);
        self.ready.retain(|unit| {
            let c = unit.metadata();
            demand & (1 << c.picture.slot) != 0
                && Self::possible(last, c)
                && self
                    .high
                    .get(usize::from(c.picture.slot))
                    .is_some_and(|high| high.is_none_or(|first| first < c.first))
        });
    }

    // Keep successors of a later entry, but not continuations of the
    // interrupted chain. The queue is ordered by first N, not arrival.
    fn discard_chain(&mut self, slot: u8) {
        let mut entry = false;
        self.ready.retain(|unit| {
            let picture = unit.metadata().picture;
            if picture.slot != slot {
                return true;
            }
            entry |= picture.distance.is_none();
            entry
        });
    }

    /// Drain this output's incomplete ranges before accepting more fragments.
    /// An orphan's first observed N need not be the start of its AU, but it
    /// cannot overlap an already committed complete range after admission.
    pub fn expire_assembly(&mut self, now: Instant, assembly: &mut super::assembly::Assembly) {
        let mut lost = None;
        assembly.expire_with(now, |slot, position, at| {
            if self.active == Some(slot) && self.last.is_some_and(|last| last.first < position) {
                lost.get_or_insert(at);
            }
        });
        if lost.is_some() {
            self.expire_units(now, lost);
        }
    }

    fn expire_units(&mut self, now: Instant, mut lost: Option<Instant>) {
        self.ready.retain(|unit| {
            let c = unit.metadata();
            if c.expires > now {
                return true;
            }
            if self.active == Some(c.picture.slot) {
                lost = Some(c.expires.min(lost.unwrap_or(c.expires)));
            }
            false
        });
        if let Some(at) = lost {
            self.interrupt(at, None);
        }
    }

    /// A complete AU belongs to this output until commitment, cancellation
    /// or its original assembly deadline. Duplicates never renew that deadline.
    pub fn push(&mut self, now: Instant, unit: Complete) -> Result<(), DropReason> {
        self.expire_units(now, None);
        let c = unit.metadata();
        let slot = c.picture.slot;
        if c.expires <= now {
            return Err(DropReason::Expired);
        }
        if unit.profile != self.codec.profile()
            || self
                .high
                .get(usize::from(slot))
                .is_none_or(|high| high.is_some_and(|n| n >= c.first))
            || (self.active != Some(slot)
                && !self
                    .pending
                    .is_some_and(|p| p.slot == slot && now < p.deadline))
        {
            return Err(DropReason::Invalid);
        }
        let last = self.last.map(Candidate::wire);
        if !Self::possible(last, c) {
            if self.active == Some(slot)
                && last.is_some_and(|prior| c.sample.wrapping_sub(prior.sample) == 1 << 31)
            {
                self.interrupt(now, None);
            }
            return Err(DropReason::Invalid);
        }
        let mut index = self
            .ready
            .binary_search_by_key(&c.first, |q| q.metadata().first)
            .err()
            .ok_or(DropReason::Conflict)?;
        let mut room = Room {
            units: self.max_units,
            space: self.capacity,
        };
        if !room.take(&unit) {
            return Err(DropReason::Capacity);
        }
        let same_slot = |q: &Complete| q.metadata().picture.slot == slot;
        let mut all = room;
        if !self.ready.iter().all(|q| !same_slot(q) || all.take(q)) {
            let eligible = self.eligibility(now);
            if !eligible(c)
                || self
                    .ready
                    .iter()
                    .any(|q| same_slot(q) && eligible(q.metadata()))
            {
                return Err(DropReason::Capacity);
            }
            // A waiting chain must not exclude its own predecessor. Keep
            // nearest successors in N order, never displacing a ready AU.
            self.ready.retain(|q| {
                !same_slot(q)
                    || (q.metadata().first > c.first
                        && Self::possible(Some(c), q.metadata())
                        && room.take(q))
            });
            index = self.ready.partition_point(|q| q.metadata().first < c.first);
        }
        self.ready.insert(index, unit);
        Ok(())
    }

    // Admission and pruning have already checked freshness and slot identity.
    fn eligibility(&self, now: Instant) -> impl Fn(Candidate<u32>) -> bool + use<> {
        let pending = self.pending.filter(|p| now < p.deadline);
        let active = self.active.filter(|_| {
            self.recover_by
                .is_none_or(|due| now < due && pending.is_some())
        });
        let last = self.last.filter(|_| self.recover_by.is_none());
        move |candidate| {
            let picture = candidate.picture;
            if active != Some(picture.slot) {
                return picture.distance.is_none()
                    && pending.is_some_and(|p| p.slot == picture.slot);
            }
            let Some(distance) = picture.distance else {
                return true;
            };
            let Some(last) = last else {
                return false;
            };
            // The first-N bound makes the wrapping 16-bit difference unambiguous.
            (1..=4096).contains(&distance)
                && candidate
                    .first
                    .get()
                    .checked_sub(last.first.get())
                    .is_some_and(|n| (u64::from(distance)..=65535).contains(&n))
                && picture.number.wrapping_sub(last.picture.number) == distance
        }
    }

    /// Measure the actual client envelope for each candidate. Only the first
    /// fragment can carry a structure, and the two boundary bits never add bytes.
    pub fn prepare(
        &mut self,
        now: Instant,
        max_packets: usize,
        mut measure: impl FnMut(Option<&Bytes>) -> Option<PacketBudget>,
    ) -> Option<Reservation<'_>> {
        self.expire_units(now, None);
        if self.queued.is_some() {
            return None;
        }
        // On cold acquisition there is only one requested slot. Its N
        // order remains valid even when queued entries straddle RTP wrap.
        let last = self.last.map(Candidate::wire);
        let priority = |c: Candidate<u32>| {
            (
                last.map(|previous| c.sample.wrapping_sub(previous.sample)),
                self.active == Some(c.picture.slot),
                c.first,
            )
        };
        let mut best = None;
        let mut lost_active = false;
        let eligible = self.eligibility(now);
        self.ready.retain(|complete| {
            let meta = complete.metadata();
            if !eligible(meta)
                || best
                    .as_ref()
                    .is_some_and(|(old, _, _, _)| priority(*old) <= priority(meta))
            {
                return true;
            }
            let entry = meta.picture.distance.is_none();
            let descriptor = match self.next_client_frame {
                Some(number) => {
                    let Some(layout) = client::Layout::new(number, entry) else {
                        return false;
                    };
                    Some(layout)
                }
                None => None,
            };
            let Some(budget) = measure(descriptor.as_ref().map(|layout| &layout.first)) else {
                return true;
            };
            let mut proposed = self.config;
            // Unlike a transient queue refusal, either rejection drops the AU.
            // Even a rejected entry can be the active slot's next prerequisite.
            let Some((_, payloads)) = self
                .codec
                .adapt(
                    &mut proposed,
                    complete.packets(),
                    Some(entry),
                    crate::h264::MAX_ACCESS_UNIT_SIZE,
                    budget,
                )
                .filter(|(_, packets)| packets.len() <= max_packets)
            else {
                lost_active |= self.active == Some(meta.picture.slot);
                return false;
            };
            best = Some((meta, proposed, payloads, descriptor));
            true
        });
        if lost_active {
            self.interrupt(now, None);
        }
        let (chosen, proposed, payloads, descriptor) = best?;
        let sample = crate::rtp_serial::extend_feedback::<32>(
            chosen.sample,
            self.last.map(|prior| prior.sample),
        )?;
        let chosen = chosen.with_sample(sample);
        let packets = client::packets(payloads, descriptor)?;
        Some(Reservation {
            output: self,
            chosen,
            proposed,
            packets,
        })
    }
}

/// Dropping a proposal or refusing the batch leaves the decoder, client DD
/// numbering and pending acquisition untouched.
#[must_use]
pub struct Reservation<'a> {
    output: &'a mut Output,
    chosen: Candidate,
    proposed: Configuration,
    packets: Vec<ClientPacket>,
}

impl<'a> Reservation<'a> {
    /// Synchronous delivery. A successful callback accepts the whole picture.
    pub fn commit(
        self,
        now: Instant,
        send: impl FnOnce(Candidate, Vec<ClientPacket>) -> bool,
    ) -> Option<Candidate> {
        let chosen = self.chosen;
        self.enqueue(now, send)?
            .settle(now, chosen.first, Handoff::Complete, chosen.expires)
            .then_some(chosen)
    }

    /// Reserve the complete picture for asynchronous handoff. The caller
    /// must call [`Output::settle`] before preparing another picture.
    pub fn enqueue(
        self,
        now: Instant,
        reserve: impl FnOnce(Candidate, Vec<ClientPacket>) -> bool,
    ) -> Option<&'a mut Output> {
        let Self {
            output,
            chosen,
            proposed,
            packets,
        } = self;
        output.expire_units(now, None);
        let eligible = output.eligibility(now);
        if chosen.expires <= now || !eligible(chosen.wire()) {
            return None;
        }
        let slot = chosen.picture.slot;
        let high = output.high.get_mut(usize::from(slot))?;
        let idr_start = match proposed {
            Configuration::H264(state) => {
                state.idr_start(packets.iter().map(|p| p.payload.as_ref()))
            }
            _ => None,
        };
        if !reserve(chosen, packets) {
            return None;
        }
        output.queued = Some(Queued {
            proposed,
            idr_start,
        });
        *high = Some(chosen.first);
        output.last = Some(chosen);
        output.active = Some(slot);
        output.recover_by = None;
        if output.pending.is_some_and(|p| p.slot == slot) {
            output.pending = None;
        }
        output.prune();
        Some(output)
    }
}

#[cfg(test)]
mod tests;
