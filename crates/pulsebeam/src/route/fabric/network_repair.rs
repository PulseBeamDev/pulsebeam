mod media;

pub(crate) use media::{MediaGaps, MediaInterest};

use pulsebeam_core::fabric::{Profile, wan::Window};
use pulsebeam_link::FabricIngress;
use pulsebeam_runtime::time::{Duration, Instant};

pub(crate) const MAX_REPAIR_LIFETIME: Duration = Duration::from_secs(2);

pub(crate) const fn supports_media_refresh(profile: Profile) -> bool {
    matches!(profile, Profile::H264 | Profile::Vp9)
}

/// A WAN-only receive ticket for one exact RTP source position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MediaRepairChild {
    pub(crate) parent: super::LiveNetworkChild,
    pub(crate) window: Window,
    pub(crate) position: u64,
    pub(crate) expires: Instant,
}

impl MediaRepairChild {
    pub(crate) fn valid(self) -> bool {
        self.parent.ingress.purpose == pulsebeam_link::FabricPurpose::Live
            && self.parent.window.is_some_and(|live| {
                live.profile() != Profile::Data
                    && live.contains(self.position)
                    && live.repair_window(self.position, self.window.ssrc()).ok()
                        == Some(self.window)
            })
    }

    pub(crate) fn ingress(self) -> FabricIngress {
        FabricIngress {
            association: self.parent.ingress.association,
            key: pulsebeam_link::NodeRouteKey::from_bytes(self.window.ssrc().get().to_be_bytes()),
            purpose: pulsebeam_link::FabricPurpose::RepairOnly,
        }
    }
}
