use std::num::NonZeroU64;

use pulsebeam_core::{dd::evidence::ProjectionEvidence, fabric::wan::OmissionRun};
use pulsebeam_runtime::time::Instant;

use super::dependency::BasePacket;
use crate::wan::{OwnedPacket, live::MAX_AGE};

/// One retained packet with the timing and qualification evidence shared by its readers.
pub struct MediaFate {
    pub packet: OwnedPacket,
    pub capture: Option<pulsebeam_clock::deadline::Timing>,
    pub sender_ntp: Option<u64>,
    pub live_arrival: Option<Instant>,
    pub ready_at: Option<std::time::Instant>,
    pub live_ingress: Option<NonZeroU64>,
    pub omitted: Option<OmissionRun>,
    pub projection: Option<ProjectionEvidence>,
    pub h264_base: BasePacket,
    pub endpoint_original: bool,
}

impl MediaFate {
    pub fn live(&self, now: Instant) -> bool {
        self.live_arrival.is_some_and(|arrival| {
            now >= arrival && now.saturating_duration_since(arrival) < MAX_AGE
        })
    }
}
