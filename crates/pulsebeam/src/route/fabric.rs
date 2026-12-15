use std::num::NonZeroU64;

use crate::{entity::PublicationKey, route::NodeRouteAddress};

pub mod local;
pub(crate) mod network_repair;
pub(crate) mod relay;
pub(crate) mod subscriber;
pub(crate) mod target_demand;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RtpSourceEncoding {
    pub primary: crate::media::Ssrc,
    pub rid: Option<crate::media::Rid>,
    pub payload_type: crate::media::Pt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveNetworkChild {
    pub input: LiveInput,
    pub destination: NodeRouteAddress,
}

/// Authenticated receive coordinates, independent of local delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveInput {
    pub ingress: pulsebeam_link::FabricIngress,
    pub publication: PublicationKey,
    pub incarnation: NonZeroU64,
    pub sequence_anchor: u64,
    pub emission: local::Emission,
    pub window: pulsebeam_core::fabric::wan::Window,
}

impl LiveInput {
    pub(crate) fn valid_window(self) -> bool {
        self.window.profile() == self.emission.profile()
            && self.window.emission() == self.emission.wire_profile().1
            && self.window.ssrc().get().to_be_bytes() == self.ingress.key.to_bytes()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowTiming {
    pub position: u64,
    timestamp: u32,
    capture: pulsebeam_clock::deadline::Timing,
}

impl local::Emission {
    pub(crate) fn capture_rate(self) -> Option<pulsebeam_clock::time::ClockRate> {
        pulsebeam_clock::time::ClockRate::new(self.clock_rate)
    }
}

impl WindowTiming {
    pub(crate) fn new(
        position: u64,
        emission: local::Emission,
        capture: pulsebeam_clock::deadline::Timing,
    ) -> Option<Self> {
        let timestamp = emission.capture_rate()?.timestamp(capture.instant).ok()?.0;
        Some(Self {
            position,
            timestamp,
            capture,
        })
    }

    pub(crate) fn capture_for(
        self,
        position: u64,
        packet: &local::OwnedPacket,
    ) -> Option<pulsebeam_clock::deadline::Timing> {
        (self.position == position && self.timestamp == packet.header().timestamp)
            .then_some(self.capture)
    }
}
