//! Whole-source RTP sequence and sender-clock mapping per output SSRC.
//! Preparation is side-effect free; only a successful queue transaction may
//! install the returned state. Irrevocable SRTP indexes are RTC-owned.

use std::time::Instant;

const HALF_SEQUENCE_RANGE: u64 = 1 << 15;
const MAX_SRTP_INDEX: u64 = (1 << 48) - 1;

#[derive(Clone, Copy)]
pub enum Progress {
    /// Only actual handoffs advance the SRTP replay window and report floor.
    Srtp {
        primary: Option<u64>,
        issued: Option<u64>,
        sender_report: Option<u64>,
    },
    /// SCTP has no SRTP replay window. Keep projection local to the installation.
    Sctp,
}

#[derive(Clone, Copy)]
pub struct Input {
    pub sequence: u64,
    pub timestamp: u32,
}

/// The report reference advances with media, never with packet arrival time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Projected {
    pub sequence: u64,
    /// DD ordering history includes accepted proposals even when RTC later
    /// replaces their unprotected queue suffix.
    pub(super) descriptor_sequence: u64,
    pub timestamp: u32,
    pub clock: pulsebeam_rtc::RtpClockAnchor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    Stale,
    AmbiguousEpoch,
    IndexExhausted,
    Clock,
}

#[derive(Clone, Copy)]
struct Epoch<B> {
    source: B,
    input_sequence: u64,
    output_sequence: u64,
    timestamp_offset: u32,
    anchor_timestamp: u64,
    wallclock: Instant,
}

/// Bind `B` to an exact authorized source incarnation, never to an RTP SSRC.
/// `replay_positions` bounds late first transmissions in the qualified receiver.
#[derive(Clone, Copy)]
pub struct Timeline<B> {
    epoch: Option<Epoch<B>>,
    initial_sequence: u64,
    sequence_high: u64,
    discarded: u64,
    timestamp_high: u64,
    sample_interval: u64,
    clock_rate: u32,
    replay_positions: u16,
}

impl<B: Copy + Eq> Timeline<B> {
    /// Choose the seed sequence and RTP timestamp randomly for the first epoch.
    pub fn new(
        sequence: u16,
        timestamp: u32,
        clock_rate: u32,
        replay_positions: u16,
    ) -> Option<Self> {
        if clock_rate == 0 || !(1..=32768).contains(&replay_positions) {
            return None;
        }
        Some(Self {
            epoch: None,
            initial_sequence: u64::from(sequence),
            sequence_high: u64::from(sequence),
            discarded: 0,
            timestamp_high: u64::from(timestamp),
            sample_interval: 1,
            clock_rate,
            replay_positions,
        })
    }

    /// Insert another fragment of the same input at the live frontier.
    /// Never move an already projected suffix or alias an earlier input.
    pub(super) fn extend_packet(&mut self, input: u64) -> Result<(), Rejected> {
        let epoch = self.epoch.as_mut().ok_or(Rejected::Stale)?;
        let distance = input
            .checked_sub(epoch.input_sequence)
            .ok_or(Rejected::Stale)?;
        if epoch.output_sequence.checked_add(distance) != Some(self.sequence_high) {
            return Err(Rejected::Stale);
        }
        epoch.input_sequence = input;
        epoch.output_sequence = self
            .sequence_high
            .checked_add(1)
            .ok_or(Rejected::IndexExhausted)?;
        Ok(())
    }

    pub(super) fn committed_source(&self) -> Option<B> {
        self.epoch.map(|epoch| epoch.source)
    }

    /// `cut` is an authorized entry or source change. The caller fences
    /// previous queued work in the same transaction as accepting the new write.
    pub fn prepare(
        &self,
        source: B,
        input: Input,
        now: Instant,
        progress: Progress,
        cut: bool,
    ) -> Result<(Projected, Self), Rejected> {
        let (reference, report) = match progress {
            Progress::Srtp {
                primary,
                sender_report,
                ..
            } => (primary.unwrap_or(self.initial_sequence), sender_report),
            // Reserve one internal cycle so even a wire seed of zero has
            // room for an eligible primary that arrives after its suffix.
            Progress::Sctp if self.epoch.is_none() => (self.initial_sequence | (1 << 16), None),
            Progress::Sctp => (self.sequence_high, None),
        };
        let mut next = *self;
        let epoch = match self.epoch {
            Some(epoch) if epoch.source == source && !cut => epoch,
            Some(previous) if cut => {
                let ordinal = self
                    .sequence_high
                    .checked_add(1)
                    .ok_or(Rejected::IndexExhausted)?;
                if let Progress::Srtp { issued, .. } = progress {
                    let first = match issued {
                        Some(index) => index.checked_add(1).ok_or(Rejected::IndexExhausted)?,
                        None => self.initial_sequence,
                    };
                    next.discarded = ordinal.checked_sub(first).ok_or(Rejected::Stale)?;
                }
                if now < previous.wallclock {
                    return Err(Rejected::Clock);
                }
                if previous.source == source {
                    Epoch {
                        input_sequence: input.sequence,
                        output_sequence: ordinal,
                        ..previous
                    }
                } else {
                    let media_floor = self
                        .timestamp_high
                        .checked_add(self.sample_interval)
                        .ok_or(Rejected::Clock)?;
                    let floor = report.map_or(media_floor, |sr| sr.max(media_floor));
                    // The input is already in the global sample coordinate. If
                    // the old offset puts it behind a committed floor, splice at
                    // that floor instead of restarting an arrival-based mapper.
                    let continuous = timestamp_frontier(
                        input.timestamp.wrapping_add(previous.timestamp_offset),
                        floor,
                    )?;
                    start_epoch(source, input, ordinal, continuous, now)
                }
            }
            None if !cut && matches!(progress, Progress::Sctp) => {
                let mut epoch = start_epoch(source, input, reference, self.timestamp_high, now);
                let reserve = input
                    .sequence
                    .min(u64::from(self.replay_positions.saturating_sub(1)));
                epoch.input_sequence = input.sequence.saturating_sub(reserve);
                epoch.output_sequence = reference.saturating_sub(reserve);
                epoch
            }
            None if !cut => {
                start_epoch(source, input, self.sequence_high, self.timestamp_high, now)
            }
            _ => return Err(Rejected::Stale),
        };
        let position = input
            .sequence
            .checked_sub(epoch.input_sequence)
            .ok_or(Rejected::Stale)?;
        let descriptor_sequence = epoch
            .output_sequence
            .checked_add(position)
            .ok_or(Rejected::IndexExhausted)?;
        let sequence = descriptor_sequence
            .checked_sub(next.discarded)
            .filter(|index| *index <= MAX_SRTP_INDEX)
            .ok_or(Rejected::IndexExhausted)?;
        if sequence.saturating_sub(reference) >= HALF_SEQUENCE_RANGE {
            return Err(Rejected::AmbiguousEpoch);
        }
        if reference.saturating_sub(sequence) >= u64::from(self.replay_positions) {
            return Err(Rejected::Stale);
        }
        let timestamp = input.timestamp.wrapping_add(epoch.timestamp_offset);
        let extended =
            timestamp_frontier(timestamp, self.timestamp_high.max(epoch.anchor_timestamp))?;
        if extended > self.timestamp_high {
            if next.epoch.is_some_and(|old| old.source == epoch.source) {
                next.sample_interval = extended
                    .saturating_sub(self.timestamp_high)
                    .clamp(1, u64::from(self.clock_rate));
            }
            next.timestamp_high = extended;
        }
        next.sequence_high = self.sequence_high.max(descriptor_sequence);
        next.epoch = Some(epoch);
        Ok((
            Projected {
                sequence,
                descriptor_sequence,
                timestamp,
                // A report gap may span several wraps. Reordered media keeps
                // its own wire timestamp but cannot rewind the cycle reference.
                clock: pulsebeam_rtc::RtpClockAnchor {
                    timestamp: extended,
                    canonical_offset: epoch.timestamp_offset,
                },
            },
            next,
        ))
    }
}

fn timestamp_frontier(raw: u32, floor: u64) -> Result<u64, Rejected> {
    use pulsebeam_core::rtp_serial::{ExtensionError, extend_u32};

    match extend_u32(raw, floor) {
        Ok(tick) => Ok(tick.max(floor)),
        // A reordered sample may precede the randomly chosen client origin.
        // It has a unique residue but cannot advance the committed timeline.
        Err(ExtensionError::BeforeOrigin) => Ok(floor),
        Err(ExtensionError::Ambiguous) => Err(Rejected::AmbiguousEpoch),
        Err(ExtensionError::Overflow) => Err(Rejected::Clock),
    }
}

fn start_epoch<B>(
    source: B,
    input: Input,
    sequence: u64,
    timestamp: u64,
    wallclock: Instant,
) -> Epoch<B> {
    Epoch {
        source,
        input_sequence: input.sequence,
        output_sequence: sequence,
        timestamp_offset: low32(timestamp).wrapping_sub(input.timestamp),
        anchor_timestamp: timestamp,
        wallclock,
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "RTP carries only the low 32 clock bits"
)]
fn low32(timestamp: u64) -> u32 {
    timestamp as u32
}

#[cfg(test)]
mod tests;
