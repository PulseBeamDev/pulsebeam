//! Canonical live work and per-branch admission.

use std::cmp::Ordering;

use pulsebeam_core::{dd::evidence::ProjectionEvidence, fabric::FabricPacket};
use pulsebeam_runtime::time::{Duration, Instant};

use crate::media::dependency::BasePacket;

pub const MAX_BRANCHES: usize = 64;
pub const MAX_AGE: Duration = Duration::from_millis(120);

pub type PacketView<'a> = FabricPacket<&'a [u8], &'a [u8]>;

/// A live position validated by the installed source owner. Every branch
/// admits the same full position and original lifetime, even on retry.
#[derive(Clone, Copy)]
pub struct LiveWork {
    high: u64,
    sequence: u64,
    arrival: Instant,
    expires_at: Instant,
    hops: u8,
}

impl LiveWork {
    pub fn new(high: u64, sequence: u64, arrival: Instant, hops: u8) -> Option<Self> {
        Some(Self {
            high,
            sequence,
            arrival,
            expires_at: arrival.checked_add(MAX_AGE)?,
            hops,
        })
    }

    pub fn sequence(self) -> u64 {
        self.sequence
    }

    pub fn arrival(self) -> Instant {
        self.arrival
    }

    pub fn hops(self) -> u8 {
        self.hops
    }

    pub fn expires_at(self) -> Instant {
        self.expires_at
    }

    pub fn enqueue(
        self,
        now: Instant,
        admissions: &mut LiveAdmissions,
        enqueue: impl FnOnce() -> bool,
    ) -> LiveOffer {
        if now < self.arrival || now >= self.expires_at {
            return LiveOffer::Stale;
        }
        admissions.offer(self.high, self.sequence, enqueue)
    }
}

pub struct Transit<'a> {
    pub sender_ntp: Option<u64>,
    pub work: LiveWork,
    pub packet: PacketView<'a>,
    pub projection: Option<ProjectionEvidence>,
    pub h264_base: BasePacket,
    pub ready_at: Option<std::time::Instant>,
}

pub const POSITIONS: u64 = 4096;
const WORD_BITS: u64 = 64;
const WORDS: usize = 64;
const _: () = assert!(WORDS as u64 * WORD_BITS == POSITIONS);

/// Live admission ledger for exactly one installed source and branch incarnation.
/// The shard owns it alongside the branch's output queue. A replacement branch
/// must start with a new ledger and fence the old queue before accepting work.
pub struct LiveAdmissions {
    high: Option<u64>,
    bits: [u64; WORDS],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOffer {
    Enqueued,
    Refused,
    Duplicate,
    Stale,
    AheadOfSource,
}

impl Default for LiveAdmissions {
    fn default() -> Self {
        Self {
            high: None,
            bits: [0; WORDS],
        }
    }
}

impl LiveAdmissions {
    /// `source_high` is the canonical identity owner's validated high-water
    /// mark, not a wire sequence or a number supplied by the output. Advance
    /// retirement even when the queue is full, but consume this position only
    /// if `enqueue` returns true. The closure must not publish on refusal.
    pub fn offer(
        &mut self,
        source_high: u64,
        sequence: u64,
        enqueue: impl FnOnce() -> bool,
    ) -> LiveOffer {
        if sequence > source_high {
            return LiveOffer::AheadOfSource;
        }
        self.advance(source_high);
        if self
            .high
            .is_some_and(|high| high.saturating_sub(sequence) >= POSITIONS)
        {
            return LiveOffer::Stale;
        }
        let (word, bit) = slot(sequence);
        let Some(admitted) = self.bits.get_mut(word) else {
            return LiveOffer::Stale;
        };
        if *admitted & bit != 0 {
            return LiveOffer::Duplicate;
        }
        if !enqueue() {
            return LiveOffer::Refused;
        }
        *admitted |= bit;
        LiveOffer::Enqueued
    }

    fn advance(&mut self, source_high: u64) {
        if let Some(high) = self.high {
            match source_high.saturating_sub(high).cmp(&POSITIONS) {
                Ordering::Less if source_high <= high => return,
                Ordering::Less => self.clear_entering_slots(high, source_high),
                Ordering::Equal | Ordering::Greater => self.bits.fill(0),
            }
        }
        self.high = Some(source_high);
    }

    fn clear_entering_slots(&mut self, high: u64, source_high: u64) {
        let mut next = high.saturating_add(1);
        let mut remaining = source_high.saturating_sub(high);
        while remaining != 0 {
            let word = word_index(next);
            let offset = next & (WORD_BITS - 1);
            let count = remaining.min(WORD_BITS.saturating_sub(offset));
            let mask = (u64::MAX >> WORD_BITS.saturating_sub(count)) << offset;
            if let Some(bits) = self.bits.get_mut(word) {
                *bits &= !mask;
            }
            remaining = remaining.saturating_sub(count);
            next = next.saturating_add(count);
        }
    }
}

fn word_index(sequence: u64) -> usize {
    let position = sequence & (POSITIONS - 1);
    usize::try_from(position / WORD_BITS).unwrap_or_default()
}

fn slot(sequence: u64) -> (usize, u64) {
    (word_index(sequence), 1 << (sequence & (WORD_BITS - 1)))
}

#[cfg(test)]
mod tests;
