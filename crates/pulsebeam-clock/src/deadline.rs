//! Stateless timing evidence, not a routing or drop decision.

use crate::{
    Error,
    domain::{Projection, Quality},
    time::{ClockRate, GlobalInstant, RtpTimestamp},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timing {
    pub instant: GlobalInstant,
    /// A conservative radius if known. Heuristic errors must not be used here.
    pub absolute_uncertainty_ns: Option<u64>,
    pub quality: Quality,
}

/// Capture evidence applies only to the anchored packet, not its neighbors.
#[derive(Clone, Copy, Debug)]
pub struct PacketTiming {
    position: u64,
    timestamp: RtpTimestamp,
    capture: Timing,
}

impl PacketTiming {
    pub fn new(position: u64, rate: ClockRate, capture: Timing) -> Result<Self, Error> {
        Ok(Self {
            position,
            timestamp: rate.timestamp(capture.instant)?,
            capture,
        })
    }

    pub fn position(self) -> u64 {
        self.position
    }

    pub fn capture_for(self, position: u64, timestamp: u32) -> Option<Timing> {
        (self.position == position && self.timestamp.0 == timestamp).then_some(self.capture)
    }
}

impl From<Projection> for Timing {
    fn from(value: Projection) -> Self {
        Self {
            instant: value.global,
            // Sender reports establish cadence, not absolute synchronization.
            absolute_uncertainty_ns: None,
            quality: value.quality,
        }
    }
}
