//! Fixed emission capabilities of the existing Fabric packet format.

use pulsebeam_core::fabric::{ExtensionKind, FabricPacket, MAJOR, Profile, REGISTRY_REVISION};

/// Fixed at source installation. `extensions` describes the full possible
/// emission set even when a particular packet carries none of those hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emission {
    profile: Profile,
    mask: u16,
    minimum_revision: u8,
    required_av1_dd: bool,
}

impl Emission {
    pub const DATA: Self = Self {
        profile: Profile::Data,
        mask: 0,
        minimum_revision: 0,
        required_av1_dd: false,
    };

    pub const fn data(record_dd: bool) -> Self {
        if record_dd {
            let kind = ExtensionKind::DependencyDescriptor;
            Self {
                profile: Profile::Data,
                mask: kind.bit(),
                minimum_revision: kind.minimum_revision(),
                required_av1_dd: false,
            }
        } else {
            Self::DATA
        }
    }

    pub fn new(profile: Profile, extensions: &[ExtensionKind]) -> Option<Self> {
        let mut mask = 0;
        let mut minimum_revision = 0;
        for &kind in extensions {
            if !kind.is_permitted_on(profile) {
                return None;
            }
            mask |= kind.bit();
            minimum_revision = minimum_revision.max(kind.minimum_revision());
        }
        Some(Self {
            profile,
            mask,
            minimum_revision,
            required_av1_dd: false,
        })
    }

    pub const fn profile(self) -> Profile {
        self.profile
    }

    pub fn includes(self, kind: ExtensionKind) -> bool {
        self.mask & kind.bit() != 0
    }

    pub fn carries_video_dd(self) -> bool {
        self.profile.is_video() && self.includes(ExtensionKind::DependencyDescriptor)
    }

    pub fn with_required_av1_dd(mut self) -> Option<Self> {
        if self.profile != Profile::Av1 || !self.carries_video_dd() {
            return None;
        }
        self.required_av1_dd = true;
        Some(self)
    }

    pub fn selects_dd_encoding(self) -> bool {
        match self.profile {
            Profile::Av1 => self.required_av1_dd,
            Profile::H264 | Profile::Vp8 | Profile::Vp9 => self.carries_video_dd(),
            Profile::Data | Profile::Opus => false,
        }
    }

    pub fn supports_wan_rtp(self) -> bool {
        match self.profile {
            Profile::Opus | Profile::H264 => true,
            // WAN source metadata carries the extension set, not the AV1 DD guarantee.
            Profile::Av1 => !self.required_av1_dd,
            Profile::Vp8 => !self.carries_video_dd(),
            Profile::Vp9 => self.carries_video_dd(),
            Profile::Data => false,
        }
    }

    pub fn supports_wan_video_projection(self) -> bool {
        matches!(self.profile, Profile::H264 | Profile::Vp9) && self.carries_video_dd()
    }

    pub const fn wire_profile(self) -> (u8, u16) {
        (self.profile as u8, self.mask)
    }

    pub fn from_wire_profile(pt: u8, mask: u16, major: u8, revision: u8) -> Option<Self> {
        let profile = Profile::from_pt(pt).ok()?;
        let mut minimum_revision = 0;
        for id in 0_u8..16 {
            if mask & (1 << id) == 0 {
                continue;
            }
            let kind = ExtensionKind::from_id(id).ok()?;
            if !kind.is_permitted_on(profile) {
                return None;
            }
            minimum_revision = minimum_revision.max(kind.minimum_revision());
        }
        let emission = Self {
            profile,
            mask,
            minimum_revision,
            required_av1_dd: false,
        };
        emission.fits_registry(major, revision).then_some(emission)
    }

    pub fn fits_registry(self, major: u8, revision: u8) -> bool {
        major == MAJOR && (self.minimum_revision..=REGISTRY_REVISION).contains(&revision)
    }

    pub fn accepts<P: AsRef<[u8]>, E: AsRef<[u8]>>(self, packet: &FabricPacket<P, E>) -> bool {
        packet.header().profile == self.profile
            && packet.extensions().all(|ext| self.includes(ext.kind))
    }

    pub fn fits(self, receiver: Self) -> bool {
        self.profile == receiver.profile && self.mask & !receiver.mask == 0
    }
}
