use std::num::NonZeroU64;

use crate::{entity::PublicationKey, route::NodeRouteAddress};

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
    pub emission: crate::fabric::Emission,
    pub window: pulsebeam_core::fabric::wan::Window,
}

impl LiveInput {
    pub(crate) fn valid_window(self) -> bool {
        self.window.profile() == self.emission.profile()
            && self.window.emission() == self.emission.wire_profile().1
            && self.window.ssrc().get().to_be_bytes() == self.ingress.key.to_bytes()
    }
}
