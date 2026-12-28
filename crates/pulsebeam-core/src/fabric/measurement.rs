//! Coalesced decoder observations shared by local and imported publications.
mod structure;
pub use structure::StreamFacts;

pub const MAX_LADDER_TARGETS: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecodeTargetRateContext {
    pub structure_origin: u64,
    pub active_targets: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DecodeTargetSample {
    #[default]
    None,
    Unknown {
        through: u64,
    },
    Measured {
        context: DecodeTargetRateContext,
        through: u64,
        bytes: [u64; MAX_LADDER_TARGETS],
        pictures: [u64; MAX_LADDER_TARGETS],
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredTargetLadder {
    pub context: DecodeTargetRateContext,
    pub through: u64,
    pub heights: [u16; MAX_LADDER_TARGETS],
    pub payload_bps: [u32; MAX_LADDER_TARGETS],
    pub fps: [u16; MAX_LADDER_TARGETS],
}

impl MeasuredTargetLadder {
    pub fn target(&self, index: usize) -> Option<(u16, u16, u32)> {
        Some((
            *self.heights.get(index)?,
            *self.fps.get(index)?,
            *self.payload_bps.get(index)?,
        ))
    }
}
