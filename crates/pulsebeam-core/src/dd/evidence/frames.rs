//! Bounded frame consistency evidence, independent of any branch decision.

use std::{collections::BTreeMap, sync::atomic::Ordering};

use arrayvec::ArrayVec;

use super::{MAX_DECODE_TARGETS, Qualified};
use crate::dd::FrameDependencyTemplate;

pub const FRAME_HISTORY: u64 = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameStatus {
    Resolved(u64),
    Unresolved,
    Contradictory(u64),
}

/// A held projection's dependency on a resolved frame in one source history.
/// Absence of a proof is uncertainty, not contradiction.
#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "held projections share a frame-local, one-way contradiction flag across workers"
)]
pub struct FrameProof(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl FrameProof {
    pub fn is_contradicted(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub struct Frames {
    high: Option<u64>,
    frames: BTreeMap<u64, Frame>,
}

struct Frame {
    structure_origin: u64,
    dependencies: FrameDependencyTemplate,
    target_chains: ArrayVec<u8, MAX_DECODE_TARGETS>,
    first_seen: u64,
    last_seen: u64,
    start: Option<u64>,
    end: Option<u64>,
    contradictory: bool,
    proof: Option<FrameProof>,
}

impl Frames {
    pub fn with_anchor(anchor: u64) -> Self {
        Self {
            high: Some(anchor),
            frames: BTreeMap::new(),
        }
    }

    pub fn observe(&mut self, sequence: u64, evidence: &Qualified) -> FrameStatus {
        let raw = u64::from(evidence.descriptor.frame_number);
        let Some(number) = self.high.map_or(Some(raw), |high| extend_frame(high, raw)) else {
            return FrameStatus::Unresolved;
        };
        let high = self.high.map_or(number, |high| high.max(number));
        let oldest = high.saturating_sub(FRAME_HISTORY.saturating_sub(1));
        if number < oldest {
            return FrameStatus::Unresolved;
        }
        self.high = Some(high);
        while self
            .frames
            .first_key_value()
            .is_some_and(|(&frame, _)| frame < oldest)
        {
            self.frames.pop_first();
        }
        let frame = self.frames.entry(number).or_insert_with(|| Frame {
            structure_origin: evidence.structure_origin,
            dependencies: evidence.descriptor.frame_dependencies.clone(),
            target_chains: evidence.target_chains.clone(),
            first_seen: sequence,
            last_seen: sequence,
            start: None,
            end: None,
            contradictory: false,
            proof: None,
        });
        frame.observe(sequence, evidence);
        frame.status(number)
    }

    /// Check behind the forwarding frontier without establishing a new frame
    /// or advancing the frame-number anchor.
    pub fn observe_late(&mut self, sequence: u64, evidence: &Qualified) -> FrameStatus {
        let number = self
            .high
            .and_then(|high| extend_frame(high, u64::from(evidence.descriptor.frame_number)));
        let Some((number, frame)) = number.and_then(|n| self.frames.get_mut(&n).map(|f| (n, f)))
        else {
            return FrameStatus::Unresolved;
        };
        frame.observe(sequence, evidence);
        frame.status(number)
    }

    /// Share evidence only for work that will cross a deferred admission boundary.
    #[allow(
        clippy::disallowed_types,
        reason = "at most one flag for each exported frame, allocated on demand"
    )]
    pub fn proof(&mut self, number: u64, structure_origin: u64) -> Option<FrameProof> {
        let frame = self.frames.get_mut(&number)?;
        if frame.contradictory || frame.structure_origin != structure_origin {
            return None;
        }
        Some(
            frame
                .proof
                .get_or_insert_with(|| FrameProof(std::sync::Arc::default()))
                .clone(),
        )
    }

    pub fn is_consistent(&self, number: u64) -> bool {
        self.frames
            .get(&number)
            .is_some_and(|frame| !frame.contradictory)
    }
}

impl Frame {
    fn observe(&mut self, sequence: u64, evidence: &Qualified) {
        let descriptor = &evidence.descriptor;
        self.first_seen = self.first_seen.min(sequence);
        self.last_seen = self.last_seen.max(sequence);
        if descriptor.start_of_frame {
            self.start.get_or_insert(sequence);
        }
        if descriptor.end_of_frame {
            self.end.get_or_insert(sequence);
        }
        self.contradictory |= self.structure_origin != evidence.structure_origin
            || self.dependencies != descriptor.frame_dependencies
            || self.target_chains != evidence.target_chains
            || self.start.is_some_and(|start| {
                start != self.first_seen || (sequence == start) != descriptor.start_of_frame
            })
            || self.end.is_some_and(|end| {
                end != self.last_seen || (sequence == end) != descriptor.end_of_frame
            });
        if self.contradictory
            && let Some(proof) = self.proof.take()
        {
            proof.0.store(true, Ordering::Release);
        }
    }

    fn status(&self, number: u64) -> FrameStatus {
        if self.contradictory {
            FrameStatus::Contradictory(number)
        } else {
            FrameStatus::Resolved(number)
        }
    }
}

fn extend_frame(anchor: u64, raw: u64) -> Option<u64> {
    const CYCLE: u64 = 1 << 16;
    let ahead = raw.wrapping_sub(anchor) & u64::from(u16::MAX);
    match ahead.cmp(&(CYCLE / 2)) {
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Less => anchor.checked_add(ahead),
        std::cmp::Ordering::Greater => anchor.checked_sub(CYCLE.saturating_sub(ahead)),
    }
}
