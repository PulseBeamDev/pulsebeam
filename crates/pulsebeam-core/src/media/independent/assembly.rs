//! Bounded receiving-edge assembly after publication-wide original admission.

use super::{Codec, OwnedPacket, Picture, Profile, output::Candidate};
use crate::rtp_window::Usage;
use bytes::Bytes;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    Invalid,
    Conflict,
    Expired,
    Capacity,
    Unselected,
    Superseded,
}

/// A contiguous S..E range. Codec validation is still required before selection.
#[derive(Clone)]
pub struct Complete {
    pub(super) profile: Profile,
    metadata: Candidate<u32>,
    payloads: VecDeque<Bytes>,
    pub(super) bytes: usize,
}

impl Complete {
    pub fn metadata(&self) -> Candidate<u32> {
        self.metadata
    }

    pub fn packets(&self) -> impl ExactSizeIterator<Item = (&[u8], bool)> {
        self.payloads
            .iter()
            .enumerate()
            .map(|(i, data)| (data.as_ref(), i.strict_add(1) == self.payloads.len()))
    }
}

struct Run {
    unit: Complete,
    start: bool,
    end: bool,
}

impl Run {
    fn last(&self) -> u64 {
        self.unit
            .metadata
            .first
            .get()
            .strict_add(self.unit.payloads.len().strict_sub(1) as u64)
    }

    fn joins(&self, next: &Self) -> Result<bool, DropReason> {
        if self.end && next.start {
            return Ok(false);
        }
        if self.end
            || next.start
            || self.unit.metadata.picture != next.unit.metadata.picture
            || self.unit.metadata.sample != next.unit.metadata.sample
        {
            return Err(DropReason::Conflict);
        }
        Ok(true)
    }

    fn append(&mut self, mut other: Self) {
        self.unit.metadata.expires = self.unit.metadata.expires.min(other.unit.metadata.expires);
        self.end = other.end;
        self.unit.bytes = self.unit.bytes.strict_add(other.unit.bytes);
        // Reversed arrival must not copy the entire tail for every new head.
        if self.unit.payloads.len() < other.unit.payloads.len() {
            for payload in self.unit.payloads.drain(..).rev() {
                other.unit.payloads.push_front(payload);
            }
            self.unit.payloads = other.unit.payloads;
        } else {
            self.unit.payloads.append(&mut other.unit.payloads);
        }
    }
}

/// One instance per P. Only actual fragments consume space, never the gaps.
pub struct Assembly {
    profile: Profile,
    demand: u32,
    floor: [u64; 3],
    runs: BTreeMap<u64, Run>,
    deadlines: BTreeSet<(Instant, u64)>,
    used: [Usage; 3],
    capacity: [Usage; 3],
}

impl Assembly {
    /// Reserve separate orphan space for each slot. The publication limit is
    /// the sum of these reservations; a silent slot need not reserve space.
    pub fn new(codec: Codec, capacity: [Usage; 3]) -> Self {
        Self {
            profile: codec.profile(),
            demand: u32::MAX,
            floor: [0; 3],
            runs: BTreeMap::new(),
            deadlines: BTreeSet::new(),
            used: [Usage::default(); 3],
            capacity: capacity.map(|limit| Usage {
                packets: limit.packets.min(usize::from(u16::MAX)),
                bytes: limit.bytes.min(crate::h264::MAX_ACCESS_UNIT_SIZE),
            }),
        }
    }

    /// An output may withdraw a slot while its packets are still in flight
    /// for other viewers. Keep the original deadlines of all retained runs.
    pub fn set_demand(&mut self, demand: u32) {
        let removed = self.demand & !demand;
        self.demand = demand;
        if removed == 0 {
            return;
        }
        self.runs.retain(|&first, run| {
            let meta = run.unit.metadata;
            if removed & (1 << meta.picture.slot) == 0 {
                return true;
            }
            self.deadlines.remove(&(meta.expires, first));
            false
        });
        for (slot, used) in self.used.iter_mut().enumerate() {
            if removed & (1 << slot) != 0 {
                *used = Usage::default();
            }
        }
    }

    /// Only advance on output commitment, never on completion or inspection.
    /// A different slot can still splice at an earlier N with a later sample.
    pub fn committed<T>(&mut self, unit: Candidate<T>) {
        let slot = unit.picture.slot;
        let Some(floor) = self.floor.get_mut(usize::from(slot)) else {
            return;
        };
        let next = unit.first.get().strict_add(1);
        if next <= *floor {
            return;
        }
        let range = *floor..next;
        *floor = next;
        for (key, run) in self
            .runs
            .extract_if(range, |_, run| run.unit.metadata.picture.slot == slot)
        {
            self.deadlines.remove(&(run.unit.metadata.expires, key));
            if let Some(used) = self.used.get_mut(usize::from(slot)) {
                used.packets = used.packets.strict_sub(run.unit.payloads.len());
                used.bytes = used.bytes.strict_sub(run.unit.bytes);
            }
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|&(time, _)| time)
    }

    fn take(&mut self, key: u64) -> Option<Run> {
        let run = self.runs.remove(&key)?;
        self.deadlines.remove(&(run.unit.metadata.expires, key));
        let used = self
            .used
            .get_mut(usize::from(run.unit.metadata.picture.slot))?;
        used.packets = used.packets.strict_sub(run.unit.payloads.len());
        used.bytes = used.bytes.strict_sub(run.unit.bytes);
        Some(run)
    }

    pub fn expire(&mut self, now: Instant) -> usize {
        self.expire_with(now, |_, _, _| {})
    }

    pub(super) fn expire_with(
        &mut self,
        now: Instant,
        mut lost: impl FnMut(u8, super::Position, Instant),
    ) -> usize {
        let mut expired = 0usize;
        while let Some(&(time, key)) = self.deadlines.first()
            && time <= now
        {
            if let Some(run) = self.take(key) {
                let fragment = run.unit.metadata;
                lost(fragment.picture.slot, fragment.first, time);
                expired = expired.strict_add(run.unit.payloads.len());
            }
        }
        expired
    }

    /// After consumer admission. Expiry is the earlier of the packet's
    /// media deadline and the local assembly deadline.
    pub fn push(
        &mut self,
        now: Instant,
        packet: &OwnedPacket,
        expires: Instant,
    ) -> Result<Option<Complete>, DropReason> {
        self.expire(now);
        let expires = expires.min(
            now.checked_add(super::SERVICE_HORIZON)
                .ok_or(DropReason::Expired)?,
        );
        if expires <= now {
            return Err(DropReason::Expired);
        }
        let original = packet.original().map_err(|_| DropReason::Invalid)?;
        if original.profile != self.profile {
            return Err(DropReason::Invalid);
        }
        let (picture, start) =
            Picture::decode(original.dd.count(), original.marker, original.dd.bytes())
                .ok_or(DropReason::Invalid)?;
        let n = original.position.get();
        let bytes = original.payload.len();
        if bytes == 0 {
            return Err(DropReason::Invalid);
        }
        let slot = usize::from(picture.slot);
        if self.demand & (1 << slot) == 0 {
            return Err(DropReason::Unselected);
        }
        if n < *self.floor.get(slot).ok_or(DropReason::Invalid)? {
            return Err(DropReason::Superseded);
        }
        let capacity = *self.capacity.get(slot).ok_or(DropReason::Invalid)?;
        let mut run = Run {
            unit: Complete {
                profile: self.profile,
                metadata: Candidate {
                    picture,
                    first: original.position,
                    sample: original.timestamp,
                    expires,
                },
                payloads: VecDeque::from([packet.shared_payload()]),
                bytes,
            },
            start,
            end: original.marker,
        };
        let mut left = None;
        if let Some((&key, prev)) = self.runs.range(..=n).next_back() {
            if prev.last() >= n {
                return Err(DropReason::Conflict);
            }
            if prev.last().strict_add(1) == n && prev.joins(&run)? {
                left = Some((key, prev));
            }
        }
        let right = n.strict_add(1);
        let next = match self.runs.get(&right) {
            Some(next) if run.joins(next)? => Some(next),
            _ => None,
        };
        // Complete ranges leave immediately for the separately bounded output.
        // Charge only their own fragments, not unrelated retained orphans.
        let complete =
            left.map_or(start, |(_, prev)| prev.start) && next.map_or(run.end, |next| next.end);
        let mut room = capacity;
        if complete {
            for part in [left.map(|(_, prev)| prev), next].into_iter().flatten() {
                room = room.remaining(Usage {
                    packets: part.unit.payloads.len(),
                    bytes: part.unit.bytes,
                });
            }
        } else {
            room = room.remaining(*self.used.get(slot).ok_or(DropReason::Invalid)?);
        }
        if room.packets == 0 || bytes > room.bytes {
            return Err(DropReason::Capacity);
        }
        let merge_right = next.is_some();
        if let Some(mut prev) = left.map(|(key, _)| key).and_then(|key| self.take(key)) {
            prev.append(run);
            run = prev;
        }
        if merge_right && let Some(next) = self.take(right) {
            run.append(next);
        }
        if run.start && run.end {
            return Ok(Some(run.unit));
        }
        let first = run.unit.metadata.first.get();
        let used = self.used.get_mut(slot).ok_or(DropReason::Invalid)?;
        used.packets = used.packets.strict_add(run.unit.payloads.len());
        used.bytes = used.bytes.strict_add(run.unit.bytes);
        self.deadlines.insert((run.unit.metadata.expires, first));
        self.runs.insert(first, run);
        Ok(None)
    }
}

#[cfg(test)]
mod tests;
