//! Primary packet positions. The transport remembers receipts without retaining
//! packets; optional consumers retain only their own pending positions.

use crate::rtp_serial::extend_u16;
use std::collections::{BTreeMap, BTreeSet};

/// One bit per position, bit zero for the newest. A large forward jump
/// clears both words in constant time, including across a wire wrap.
#[derive(Default)]
pub struct Receipts {
    highest: Option<u64>,
    recent: u128,
    older: u128,
}

impl Receipts {
    pub const SPAN: usize = 256;

    pub fn highest(&self) -> Option<u64> {
        self.highest
    }

    /// Check without advancing the receipt window. Commit only after storage
    /// and admission succeed.
    pub fn position(&self, sequence: u16) -> Option<u64> {
        let Some(high) = self.highest else {
            return Some(u64::from(sequence));
        };
        let position = extend_u16(sequence, high).ok()?;
        if position > high {
            return Some(position);
        }
        let distance = high.saturating_sub(position);
        let word = match distance {
            0..=127 => self.recent,
            128..=255 => self.older,
            _ => return None,
        };
        (word & (1u128 << (distance % 128)) == 0).then_some(position)
    }

    pub fn record(&mut self, position: u64) {
        let high = self.highest.unwrap_or(position);
        let advance = position.saturating_sub(high);
        match advance {
            0 => (),
            1..=127 => {
                self.older =
                    (self.older << advance) | (self.recent >> 128u64.saturating_sub(advance));
                self.recent <<= advance;
            }
            128..=255 => {
                self.older = self.recent << (advance % 128);
                self.recent = 0;
            }
            _ => {
                self.older = 0;
                self.recent = 0;
            }
        }
        self.highest = Some(high.max(position));
        let distance = high.saturating_sub(position);
        match distance {
            0..=127 => self.recent |= 1u128 << distance,
            128..=255 => self.older |= 1u128 << (distance % 128),
            _ => (),
        }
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
    let mut receipts = Receipts::default();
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
