//! Caller-clocked RTP ordering for a single source lifetime.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    ops::Range,
    time::{Duration, Instant},
};

use pulsebeam_core::rtp_serial::{ExtensionError, extend_u16, extend_u32};

/// Monotonic coordinates supplied by the packet's host. Wasm uses elapsed
/// durations; hosts with native receive timestamps can keep their instants.
pub trait ArrivalTime: Copy + Ord {
    fn deadline_after(self, delay: Duration) -> Option<Self>;
}

impl ArrivalTime for Duration {
    fn deadline_after(self, delay: Duration) -> Option<Self> {
        self.checked_add(delay)
    }
}

impl ArrivalTime for Instant {
    fn deadline_after(self, delay: Duration) -> Option<Self> {
        self.checked_add(delay)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SequenceSpace {
    Rtp,
    Canonical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    sequence_space: SequenceSpace,
    delay: Duration,
    reorder: u32,
    capacity: Usage,
}

impl Limits {
    /// Zero delay or reorder distance settles gaps immediately. A reorder
    /// distance must be smaller than half the canonical sequence space.
    pub fn new(delay: Duration, reorder: u32, packets: usize, bytes: usize) -> Option<Self> {
        (reorder < (1 << 31) && packets != 0 && bytes != 0).then_some(Self {
            sequence_space: SequenceSpace::Canonical,
            delay,
            reorder,
            capacity: Usage { packets, bytes },
        })
    }

    pub fn for_rtp(delay: Duration, reorder: u16, packets: usize, bytes: usize) -> Option<Self> {
        if reorder >= (1 << 15) {
            return None;
        }
        let mut limits = Self::new(delay, reorder.into(), packets, bytes)?;
        limits.sequence_space = SequenceSpace::Rtp;
        Some(limits)
    }

    fn extend_sequence(self, raw: u32, anchor: Option<u64>) -> Result<u64, ExtensionError> {
        match self.sequence_space {
            SequenceSpace::Rtp => {
                let raw = u16::try_from(raw).map_err(|_| ExtensionError::Overflow)?;
                anchor.map_or_else(|| Ok(u64::from(raw)), |next| extend_u16(raw, next))
            }
            SequenceSpace::Canonical => {
                anchor.map_or_else(|| Ok(u64::from(raw)), |next| extend_u32(raw, next))
            }
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            sequence_space: SequenceSpace::Canonical,
            delay: Duration::from_millis(60),
            reorder: 64,
            capacity: Usage {
                packets: 128,
                bytes: 256 * 1024,
            },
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

#[derive(Debug)]
pub struct Input<S, P, T = Duration> {
    pub source: S,
    pub sequence: u32,
    pub timestamp: u32,
    pub arrived_at: T,
    /// Retained variable-size storage, including the payload and extensions.
    /// The packet count independently bounds fixed-size entries.
    pub retained_bytes: NonZeroUsize,
    pub packet: P,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    Retired,
    Clock,
    Sequence(ExtensionError),
    Late,
    Duplicate,
    Capacity,
}

#[derive(Debug)]
pub enum Push<S, P, T = Duration> {
    Queued,
    /// The new packet took the place of one farther from the drain frontier.
    Evicted(Input<S, P, T>),
    Rejected {
        input: Input<S, P, T>,
        reason: Rejected,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapReason {
    Deadline,
    ReorderLimit,
    /// A caller chose not to deliver already ordered work past its age limit.
    Expired,
}

#[derive(Debug)]
pub enum Output<S, P, T = Duration> {
    Packet {
        input: Input<S, P, T>,
        sequence: u64,
        /// Unknown if extension would be ambiguous or before the local origin.
        /// This is media time, never a capture or wall-clock estimate.
        timestamp: Option<u64>,
    },
    Gap {
        sequence: Range<u64>,
        reason: GapReason,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct ClockWentBackwards;

struct Entry<S, P, T> {
    expiry: T,
    input: Input<S, P, T>,
}

struct ProvisionalStart<T> {
    first: u64,
    until: T,
}

/// Bounded storage and work per insert or drain. Normally the first packet
/// establishes the sequence origin. Record suffixes may defer that choice
/// without creating a gap before the first observed packet.
pub struct Buffer<S, P, T = Duration> {
    source: S,
    limits: Limits,
    queue: BTreeMap<u64, Entry<S, P, T>>,
    expiries: BTreeSet<(T, u64)>,
    bytes: usize,
    next: Option<u64>,
    provisional: Option<ProvisionalStart<T>>,
    exhausted: bool,
    clock: Option<T>,
    timestamp: Option<u64>,
}

impl<S: Eq, P, T: ArrivalTime> Buffer<S, P, T> {
    pub fn new(source: S, limits: Limits) -> Self {
        Self {
            source,
            limits,
            queue: BTreeMap::new(),
            expiries: BTreeSet::new(),
            bytes: 0,
            next: None,
            provisional: None,
            exhausted: false,
            clock: None,
            timestamp: None,
        }
    }

    pub fn usage(&self) -> Usage {
        Usage {
            packets: self.queue.len(),
            bytes: self.bytes,
        }
    }

    /// Replace this source with a new, never-reused lifetime identity and
    /// report the discarded storage. A reset to the same lifetime is a no-op.
    pub fn replace_source(&mut self, source: S) -> Usage {
        if source == self.source {
            return Usage::default();
        }
        let retired = self.usage();
        let clock = self.clock;
        *self = Self::new(source, self.limits);
        self.clock = clock;
        retired
    }

    pub fn push(&mut self, now: T, input: Input<S, P, T>) -> Push<S, P, T> {
        self.push_with_headroom(
            now,
            input,
            Usage {
                packets: usize::MAX,
                bytes: usize::MAX,
            },
        )
    }

    /// Apply both the per-source limits and the unused portion of a caller's
    /// outer track/session budget. Read `usage` before/after to account for it.
    /// If necessary, replace at most one farther packet; never scan the queue.
    pub fn push_with_headroom(
        &mut self,
        now: T,
        input: Input<S, P, T>,
        outer: Usage,
    ) -> Push<S, P, T> {
        self.push_with_start(now, input, outer, false)
    }

    pub(crate) fn push_waiting_for_prefix(
        &mut self,
        now: T,
        input: Input<S, P, T>,
    ) -> Push<S, P, T> {
        self.push_with_start(
            now,
            input,
            Usage {
                packets: usize::MAX,
                bytes: usize::MAX,
            },
            true,
        )
    }

    fn push_with_start(
        &mut self,
        now: T,
        input: Input<S, P, T>,
        outer: Usage,
        defer_origin: bool,
    ) -> Push<S, P, T> {
        let (sequence, expiry) = match self.classify(now, &input, defer_origin) {
            Ok(position) => position,
            Err(reason) => return Push::Rejected { input, reason },
        };
        let local = self.limits.capacity.remaining(self.usage());
        let headroom = Usage {
            packets: local.packets.min(outer.packets),
            bytes: local.bytes.min(outer.bytes),
        };
        let mut displaced = None;
        if headroom.packets == 0 || input.retained_bytes.get() > headroom.bytes {
            let Some((&last, entry)) = self.queue.last_key_value() else {
                return Push::Rejected {
                    input,
                    reason: Rejected::Capacity,
                };
            };
            if sequence >= last
                || input.retained_bytes.get()
                    > headroom
                        .bytes
                        .saturating_add(entry.input.retained_bytes.get())
            {
                return Push::Rejected {
                    input,
                    reason: Rejected::Capacity,
                };
            }
            displaced = self.remove(last).map(|entry| entry.input);
        }
        if defer_origin && self.next.is_none() && now < expiry {
            self.provisional = Some(ProvisionalStart {
                first: sequence,
                until: expiry,
            });
        }
        self.next = Some(self.next.map_or(sequence, |next| next.min(sequence)));
        self.bytes = self.bytes.saturating_add(input.retained_bytes.get());
        self.expiries.insert((expiry, sequence));
        self.queue.insert(sequence, Entry { expiry, input });
        displaced.map_or(Push::Queued, Push::Evicted)
    }

    /// Drop buffered work before a newly queued boundary. A Latest consumer
    /// does not need to settle gaps in records superseded by this boundary.
    pub(crate) fn supersede_before(&mut self, raw: u32) {
        let Ok(sequence) = self.limits.extend_sequence(raw, self.next) else {
            return;
        };
        if !self.queue.contains_key(&sequence) {
            return;
        }
        while let Some((&first, _)) = self.queue.first_key_value() {
            if first >= sequence {
                break;
            }
            self.remove(first);
        }
        self.next = Some(sequence);
        self.provisional = None;
    }

    pub(crate) fn confirm_prefix(&mut self, raw: u32) {
        if self.provisional.is_some()
            && self.limits.extend_sequence(raw, self.next).ok() == self.next
        {
            self.provisional = None;
        }
    }

    fn classify(
        &mut self,
        now: T,
        input: &Input<S, P, T>,
        defer_origin: bool,
    ) -> Result<(u64, T), Rejected> {
        if self.source != input.source {
            return Err(Rejected::Retired);
        }
        self.advance_clock(now).map_err(|_| Rejected::Clock)?;
        if input.arrived_at > now {
            return Err(Rejected::Clock);
        }
        if self.exhausted {
            return Err(Rejected::Sequence(ExtensionError::Overflow));
        }
        let mut sequence = self
            .limits
            .extend_sequence(input.sequence, self.next)
            .map_err(Rejected::Sequence)?;
        if defer_origin && self.next.is_none() {
            // Leave room for a prefix from the preceding wire cycle.
            sequence |= match self.limits.sequence_space {
                SequenceSpace::Rtp => 1 << 16,
                SequenceSpace::Canonical => 1 << 32,
            };
        }
        let may_precede = self.provisional.as_ref().is_some_and(|start| {
            now < start.until
                && start.first.saturating_sub(sequence) <= u64::from(self.limits.reorder)
        });
        if self.next.is_some_and(|next| sequence < next) && !may_precede
            || self
                .pending_gap(now)
                .is_some_and(|(gap, _)| sequence < gap.end)
        {
            return Err(Rejected::Late);
        }
        if self.queue.contains_key(&sequence) {
            return Err(Rejected::Duplicate);
        }
        let expiry = input
            .arrived_at
            .deadline_after(self.limits.delay)
            .ok_or(Rejected::Clock)?;
        Ok((sequence, expiry))
    }

    /// Next time a drain can produce output, or none when blocked on input.
    pub fn deadline(&self) -> Option<T> {
        let clock = self.clock?;
        let next = self.next?;
        if let Some(start) = &self.provisional {
            return Some(start.until);
        }
        if self.queue.contains_key(&next) || self.distance_exceeded(next) {
            return Some(clock);
        }
        self.expiries.first().map(|(at, _)| *at)
    }

    /// Return at most one ordered packet or gap. Call repeatedly within the
    /// caller's work budget until no event is ready.
    pub fn poll(&mut self, now: T) -> Result<Option<Output<S, P, T>>, ClockWentBackwards> {
        self.advance_clock(now)?;
        if let Some(start) = &self.provisional {
            if now < start.until {
                return Ok(None);
            }
            self.provisional = None;
        }
        let Some(next) = self.next else {
            return Ok(None);
        };
        if let Some(entry) = self.remove(next) {
            self.next = next.checked_add(1);
            self.exhausted = self.next.is_none();
            let timestamp = self.timestamp.map_or_else(
                || Some(u64::from(entry.input.timestamp)),
                |anchor| extend_u32(entry.input.timestamp, anchor).ok(),
            );
            if let Some(timestamp) = timestamp {
                self.timestamp = Some(
                    self.timestamp
                        .map_or(timestamp, |anchor| anchor.max(timestamp)),
                );
            }
            return Ok(Some(Output::Packet {
                input: entry.input,
                sequence: next,
                timestamp,
            }));
        }
        if let Some((sequence, reason)) = self.pending_gap(now) {
            self.next = Some(sequence.end);
            return Ok(Some(Output::Gap { sequence, reason }));
        }
        Ok(None)
    }

    pub(crate) fn advance_clock(&mut self, now: T) -> Result<(), ClockWentBackwards> {
        if self.clock.is_some_and(|last| now < last) {
            return Err(ClockWentBackwards);
        }
        self.clock = Some(now);
        Ok(())
    }

    fn pending_gap(&self, now: T) -> Option<(Range<u64>, GapReason)> {
        let next = self.next?;
        let (&first, _) = self.queue.first_key_value()?;
        if next >= first {
            return None;
        }
        let reason = if self.distance_exceeded(next) {
            GapReason::ReorderLimit
        } else if self.expiries.first().is_some_and(|(at, _)| *at <= now) {
            GapReason::Deadline
        } else {
            return None;
        };
        Some((next..first, reason))
    }

    fn distance_exceeded(&self, next: u64) -> bool {
        self.queue
            .last_key_value()
            .is_some_and(|(&last, _)| last.saturating_sub(next) > u64::from(self.limits.reorder))
    }

    fn remove(&mut self, sequence: u64) -> Option<Entry<S, P, T>> {
        let entry = self.queue.remove(&sequence)?;
        self.bytes = self.bytes.saturating_sub(entry.input.retained_bytes.get());
        self.expiries.remove(&(entry.expiry, sequence));
        Some(entry)
    }
}

#[cfg(test)]
mod tests;
