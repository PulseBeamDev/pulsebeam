//! Primary packet positions. The transport remembers receipts without retaining
//! packets; optional consumers retain only their own pending positions.

use crate::rtp_serial::extend_u16;
use std::collections::{BTreeMap, BTreeSet};

/// Circular receipt bits for extended primary positions. A new high retires
/// old positions even when the consumer cannot retain the current packet.
pub struct Receipts<const WORDS: usize> {
    highest: Option<u64>,
    bits: [u64; WORDS],
}

impl<const WORDS: usize> Default for Receipts<WORDS> {
    fn default() -> Self {
        const { assert!(WORDS.is_power_of_two()) };
        Self {
            highest: None,
            bits: [0; WORDS],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeated {
    Duplicate,
    Stale,
}

impl<const WORDS: usize> Receipts<WORDS> {
    pub const SPAN: usize = WORDS * 64;
    const WORD_MASK: u64 = (WORDS - 1) as u64;

    pub fn highest(&self) -> Option<u64> {
        self.highest
    }

    fn word(position: u64) -> usize {
        usize::try_from((position >> 6) & Self::WORD_MASK).unwrap_or_default()
    }

    /// Check without consuming the position. Extension against this window
    /// is only needed when the transport has not supplied a full position.
    pub fn position(&self, sequence: u16) -> Option<u64> {
        let position = match self.highest {
            Some(high) => extend_u16(sequence, high).ok()?,
            None => u64::from(sequence),
        };
        self.check(position).ok().map(|()| position)
    }

    pub fn check(&self, position: u64) -> Result<(), Repeated> {
        let Some(high) = self.highest.filter(|high| position <= *high) else {
            return Ok(());
        };
        if high.saturating_sub(position) >= Self::SPAN as u64 {
            return Err(Repeated::Stale);
        }
        let word = self.bits.get(Self::word(position)).ok_or(Repeated::Stale)?;
        if word & (1 << (position & 63)) != 0 {
            return Err(Repeated::Duplicate);
        }
        Ok(())
    }

    pub fn record(&mut self, position: u64) -> bool {
        if self.check(position).is_err() {
            return false;
        }
        self.advance(position);
        let Some(word) = self.bits.get_mut(Self::word(position)) else {
            return false;
        };
        *word |= 1 << (position & 63);
        true
    }

    pub fn advance(&mut self, position: u64) {
        if let Some(high) = self.highest {
            if position <= high {
                return;
            }
            let mut count = position.saturating_sub(high);
            if count >= Self::SPAN as u64 {
                self.bits.fill(0);
            } else {
                let mut next = high.saturating_add(1);
                while count != 0 {
                    let offset = next & 63;
                    let width = count.min(64_u64.saturating_sub(offset));
                    let mask = (u64::MAX >> 64_u64.saturating_sub(width)) << offset;
                    if let Some(bits) = self.bits.get_mut(Self::word(next)) {
                        *bits &= !mask;
                    }
                    count = count.saturating_sub(width);
                    next = next.saturating_add(width);
                }
            }
        }
        self.highest = Some(position);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub packets: usize,
    pub bytes: usize,
}

impl Usage {
    pub const fn remaining(self, used: Self) -> Self {
        Self {
            packets: self.packets.saturating_sub(used.packets),
            bytes: self.bytes.saturating_sub(used.bytes),
        }
    }
}

/// Sparse pending storage. A large coordinate gap does not allocate holes.
/// The delivery stage owns the clock and chooses when to settle the head.
pub struct Pending<T, P> {
    entries: BTreeMap<u64, (T, usize, P)>,
    expiries: BTreeSet<(T, u64)>,
    capacity: Usage,
    bytes: usize,
    next: Option<u64>,
    exhausted: bool,
}

impl<T: Copy + Ord, P> Pending<T, P> {
    pub fn new(capacity: Usage) -> Self {
        Self {
            entries: BTreeMap::new(),
            expiries: BTreeSet::new(),
            capacity,
            bytes: 0,
            next: None,
            exhausted: false,
        }
    }

    pub fn usage(&self) -> Usage {
        Usage {
            packets: self.entries.len(),
            bytes: self.bytes,
        }
    }

    pub fn next_position(&self) -> Option<u64> {
        self.next.or_else(|| self.first())
    }

    pub fn exhausted(&self) -> bool {
        self.exhausted
    }

    pub fn first(&self) -> Option<u64> {
        self.entries
            .first_key_value()
            .map(|(&position, _)| position)
    }

    pub fn last(&self) -> Option<u64> {
        self.entries.last_key_value().map(|(&position, _)| position)
    }

    pub fn contains(&self, position: u64) -> bool {
        self.entries.contains_key(&position)
    }

    pub fn deadline(&self) -> Option<T> {
        self.expiries.first().map(|&(expiry, _)| expiry)
    }

    /// Insert without scanning. Only a nearer packet may displace the last
    /// position and only if releasing that one entry funds the entire insert.
    pub fn insert(
        &mut self,
        position: u64,
        expiry: T,
        bytes: usize,
        packet: P,
        outer: Usage,
    ) -> Result<Option<P>, P> {
        if self.exhausted
            || self.next.is_some_and(|floor| position < floor)
            || self.contains(position)
        {
            return Err(packet);
        }
        let local = self.capacity.remaining(self.usage());
        let room = local.bytes.min(outer.bytes);
        let mut displaced = None;
        if local.packets.min(outer.packets) == 0 || bytes > room {
            let Some((&last, (_, cost, _))) = self.entries.last_key_value() else {
                return Err(packet);
            };
            if position >= last || bytes > room.saturating_add(*cost) {
                return Err(packet);
            }
            displaced = self.remove(last);
        }
        self.bytes = self.bytes.saturating_add(bytes);
        self.expiries.insert((expiry, position));
        self.entries.insert(position, (expiry, bytes, packet));
        Ok(displaced)
    }

    pub fn head(&self) -> Option<&P> {
        self.entries
            .get(&self.next_position()?)
            .map(|(_, _, packet)| packet)
    }

    pub fn release(&mut self) -> Option<P> {
        let position = self.next_position()?;
        let packet = self.remove(position)?;
        self.next = position.checked_add(1);
        self.exhausted = self.next.is_none();
        Some(packet)
    }

    /// Settle a gap or supersede an unfinished prefix. No unobserved tail.
    pub fn advance_to(&mut self, position: u64) {
        if !self.contains(position) {
            return;
        }
        while let Some(first) = self.first() {
            if first >= position {
                break;
            }
            self.remove(first);
        }
        self.next = Some(position);
    }

    fn remove(&mut self, position: u64) -> Option<P> {
        let (expiry, bytes, packet) = self.entries.remove(&position)?;
        self.bytes = self.bytes.saturating_sub(bytes);
        self.expiries.remove(&(expiry, position));
        Some(packet)
    }
}

#[test]
fn receipt_word_boundaries_share_the_primary_and_repair_window() {
    let mut receipts = Receipts::<4>::default();
    let mut accepted = BTreeSet::new();
    for step in [0, 1, 127, 128, 129, 255, 256, 257] {
        let high = receipts.highest().unwrap_or(65_534) + step;
        receipts.record(high);
        accepted.insert(high);
        for distance in [0, 1, 2, 126, 127, 128, 129, 254, 255, 256] {
            let position = high - distance;
            let [low, high, ..] = position.to_le_bytes();
            let actual = receipts.position(u16::from_le_bytes([low, high]));
            let fresh = distance < 256 && accepted.insert(position);
            assert_eq!(actual, fresh.then_some(position));
            if let Some(position) = actual {
                receipts.record(position);
            }
        }
    }
}
