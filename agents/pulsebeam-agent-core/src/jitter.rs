//! Caller-clocked RTP ordering for a single source lifetime.

use std::{
    num::NonZeroUsize,
    ops::Range,
    time::{Duration, Instant},
};

pub use pulsebeam_core::rtp_window::Usage;
use pulsebeam_core::{
    rtp_serial::{ExtensionError, extend_u32},
    rtp_window::Pending,
};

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
pub struct Limits {
    delay: Duration,
    reorder: u32,
    capacity: Usage,
}

impl Limits {
    /// Zero delay or reorder distance settles gaps immediately. A reorder
    /// distance must be smaller than half the canonical sequence space.
    pub fn new(delay: Duration, reorder: u32, packets: usize, bytes: usize) -> Option<Self> {
        (reorder < (1 << 31) && packets != 0 && bytes != 0).then_some(Self {
            delay,
            reorder,
            capacity: Usage { packets, bytes },
        })
    }

    pub fn for_rtp(delay: Duration, reorder: u16, packets: usize, bytes: usize) -> Option<Self> {
        if reorder >= (1 << 15) {
            return None;
        }
        Self::new(delay, reorder.into(), packets, bytes)
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            delay: Duration::from_millis(60),
            reorder: 64,
            capacity: Usage {
                packets: 128,
                bytes: 256 * 1024,
            },
        }
    }
}

#[derive(Debug)]
pub struct Input<S, P, T = Duration> {
    pub source: S,
    /// Extended once at the ingress that normalized this primary.
    pub sequence: u64,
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

struct Queued<S, P, T> {
    playout: T,
    suffix: bool,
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
    queue: Pending<T, Queued<S, P, T>>,
    provisional: Option<ProvisionalStart<T>>,
    clock: Option<T>,
    timestamp: Option<u64>,
}

impl<S: Eq, P, T: ArrivalTime> Buffer<S, P, T> {
    pub fn new(source: S, limits: Limits) -> Self {
        Self {
            source,
            limits,
            queue: Pending::new(limits.capacity),
            provisional: None,
            clock: None,
            timestamp: None,
        }
    }

    // Existing entries keep their absolute deadlines when readers change.
    pub(crate) fn set_gap_delay(&mut self, delay: Duration) {
        self.limits.delay = delay;
    }

    pub fn usage(&self) -> Usage {
        self.queue.usage()
    }

    pub fn next_position(&self) -> Option<u64> {
        self.queue.next_position()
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
        self.push_with_headroom(now, input, self.limits.capacity)
    }

    /// Choose an absolute playout time for one input. The policy sees the
    /// proposed packet and its maximum delay deadline. The result is clamped
    /// to that interval. A missing predecessor is settled by playout time;
    /// the reorder limit and older pending deadlines can force earlier release.
    pub fn push_with_policy(
        &mut self,
        now: T,
        input: Input<S, P, T>,
        release: impl FnOnce(&Input<S, P, T>, T) -> T,
    ) -> Push<S, P, T> {
        self.push_with_start(now, input, self.limits.capacity, false, |input, latest| {
            let at = release(input, latest).clamp(input.arrived_at, latest);
            (at, at)
        })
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
        self.push_with_start(now, input, outer, false, |input, expiry| {
            (input.arrived_at, expiry)
        })
    }

    pub(crate) fn push_waiting_for_prefix(
        &mut self,
        now: T,
        input: Input<S, P, T>,
    ) -> Push<S, P, T> {
        self.push_with_start(now, input, self.limits.capacity, true, |input, expiry| {
            (input.arrived_at, expiry)
        })
    }

    fn push_with_start(
        &mut self,
        now: T,
        input: Input<S, P, T>,
        outer: Usage,
        suffix: bool,
        policy: impl FnOnce(&Input<S, P, T>, T) -> (T, T),
    ) -> Push<S, P, T> {
        let (sequence, expiry) = match self.classify(now, &input) {
            Ok(position) => position,
            Err(reason) => return Push::Rejected { input, reason },
        };
        let (playout, expiry) = policy(&input, expiry);
        let cold = self.next_position().is_none();
        let displaced = match self.queue.insert(
            sequence,
            expiry,
            input.retained_bytes.get(),
            Queued {
                playout,
                suffix,
                input,
            },
            outer,
        ) {
            Ok(displaced) => displaced,
            Err(Queued { input, .. }) => {
                return Push::Rejected {
                    input,
                    reason: Rejected::Capacity,
                };
            }
        };
        if suffix && cold && now < expiry {
            self.provisional = Some(ProvisionalStart {
                first: sequence,
                until: expiry,
            });
        }
        displaced.map_or(Push::Queued, |item| Push::Evicted(item.input))
    }

    /// Latest readers do not settle gaps before the new record boundary.
    pub(crate) fn push_latest(&mut self, now: T, input: Input<S, P, T>) -> Result<(), Rejected> {
        let (sequence, expiry) = self.classify(now, &input)?;
        self.queue
            .insert_superseding(
                sequence,
                expiry,
                input.retained_bytes.get(),
                Queued {
                    playout: input.arrived_at,
                    suffix: false,
                    input,
                },
            )
            .map_err(|_| Rejected::Capacity)?;
        self.provisional = None;
        Ok(())
    }

    pub(crate) fn confirm_prefix(&mut self, sequence: u64) {
        if self.next_position() == Some(sequence) {
            self.provisional = None;
        }
    }

    fn classify(&mut self, now: T, input: &Input<S, P, T>) -> Result<(u64, T), Rejected> {
        if self.source != input.source {
            return Err(Rejected::Retired);
        }
        self.advance_clock(now).map_err(|_| Rejected::Clock)?;
        if input.arrived_at > now {
            return Err(Rejected::Clock);
        }
        if self.queue.exhausted() {
            return Err(Rejected::Sequence(ExtensionError::Overflow));
        }
        let sequence = input.sequence;
        let may_precede = self.provisional.as_ref().is_some_and(|start| {
            now < start.until
                && start.first.saturating_sub(sequence) <= u64::from(self.limits.reorder)
        });
        if self.next_position().is_some_and(|next| sequence < next) && !may_precede
            || self
                .pending_gap(now)
                .is_some_and(|(gap, _)| sequence < gap.end)
        {
            return Err(Rejected::Late);
        }
        if self.queue.contains(sequence) {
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
        let next = self.next_position()?;
        if let Some(start) = &self.provisional {
            return Some(start.until);
        }
        if next < self.reorder_floor()? {
            return Some(clock);
        }
        let earliest = self.queue.deadline()?;
        Some(
            self.queue
                .head()
                .map_or(earliest, |item| item.playout.min(earliest))
                .max(clock),
        )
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
        let Some(next) = self.next_position() else {
            return Ok(None);
        };
        if self.deadline().is_some_and(|due| now < due) {
            return Ok(None);
        }
        if let Some(Queued { input, .. }) = self.queue.release() {
            let timestamp = self.timestamp.map_or_else(
                || Some(u64::from(input.timestamp)),
                |anchor| extend_u32(input.timestamp, anchor).ok(),
            );
            if let Some(timestamp) = timestamp {
                self.timestamp = Some(
                    self.timestamp
                        .map_or(timestamp, |anchor| anchor.max(timestamp)),
                );
            }
            return Ok(Some(Output::Packet {
                input,
                sequence: next,
                timestamp,
            }));
        }
        if let Some((sequence, reason)) = self.pending_gap(now) {
            self.queue.advance_to(sequence.end);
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
        let next = self.next_position()?;
        let (first, packet) = self.queue.first_entry()?;
        if next >= first {
            return None;
        }
        let expired = self.queue.deadline()? <= now;
        let floor = self.reorder_floor()?;
        if next < floor {
            // A missing earlier record can put a marker beyond the reorder
            // limit while its own prefix is still repairable.
            let end = if packet.suffix && !expired {
                first.min(floor)
            } else {
                first
            };
            return Some((next..end, GapReason::ReorderLimit));
        }
        expired.then_some((next..first, GapReason::Deadline))
    }

    fn reorder_floor(&self) -> Option<u64> {
        Some(
            self.queue
                .last()?
                .saturating_sub(u64::from(self.limits.reorder)),
        )
    }
}

#[cfg(test)]
mod tests;
