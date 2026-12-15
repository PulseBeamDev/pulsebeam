//! Immutable packet capabilities shared by local and imported publications.

use pulsebeam_core::fabric::{ExtensionKind, MAJOR, Profile, REGISTRY_REVISION};
use pulsebeam_runtime::time::Duration;

pub use pulsebeam_core::fabric::OwnedPacket;

pub(crate) const MAX_BRANCHES: usize = 64;
pub(crate) const MAX_AGE: Duration = Duration::from_millis(120);

/// Fixed at source installation. `extensions` describes the full possible
/// emission set even when a particular packet carries none of those hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emission {
    profile: Profile,
    mask: u16,
    minimum_revision: u8,
    selectable: bool,
    pub(crate) clock_rate: u32,
    pub(crate) service: pulsebeam_core::fabric::PacketService,
    pub(crate) require_capture_time: bool,
    pub(crate) portable_bytes: Option<u16>,
}

impl Emission {
    #[cfg(test)]
    pub(crate) const OPAQUE: Self = Self {
        profile: Profile::Opaque,
        clock_rate: 90_000,
        service: pulsebeam_core::fabric::PacketService::Normal,
        require_capture_time: false,
        portable_bytes: None,
        mask: 0,
        minimum_revision: 0,
        selectable: false,
    };

    pub fn new(profile: Profile, extensions: &[ExtensionKind]) -> Option<Self> {
        let mut mask = 0;
        let mut minimum_revision = 0;
        for &kind in extensions {
            if !kind.is_permitted_on(profile) {
                return None;
            }
            mask |= bit(kind);
            minimum_revision = minimum_revision.max(kind.minimum_revision());
        }
        Some(Self {
            profile,
            mask,
            minimum_revision,
            clock_rate: profile.clock_rate(),
            service: profile.default_service(),
            require_capture_time: false,
            portable_bytes: None,
            selectable: matches!(profile, Profile::H264 | Profile::Vp8 | Profile::Vp9)
                && mask & bit(ExtensionKind::DependencyDescriptor) != 0,
        })
    }

    pub(crate) fn opaque(facts: pulsebeam_proto::state::DataTrack) -> Option<Self> {
        if !matches!(facts.clock_rate, 48_000 | 90_000)
            || facts.require_descriptor && !facts.dependency_descriptor
            || facts.require_capture_time && !facts.capture_time
        {
            return None;
        }
        let mut extensions = arrayvec::ArrayVec::<_, 2>::new();
        if facts.dependency_descriptor {
            extensions.push(ExtensionKind::DependencyDescriptor);
        }
        if facts.capture_time {
            extensions.push(ExtensionKind::AbsoluteCaptureTime);
        }
        let mut emission = Self::new(Profile::Opaque, &extensions)?;
        emission.selectable = facts.require_descriptor;
        emission.clock_rate = facts.clock_rate;
        emission.require_capture_time = facts.require_capture_time;
        if let Some(bytes) = facts.portable_bytes {
            emission.portable_bytes = Some(pulsebeam_proto::state::channel_limit(bytes)?);
        }
        if facts.low_delay {
            emission.service = pulsebeam_core::fabric::PacketService::LowDelay;
        }
        Some(emission)
    }

    pub(crate) const fn profile(self) -> Profile {
        self.profile
    }

    pub(crate) fn includes(self, kind: ExtensionKind) -> bool {
        self.mask & bit(kind) != 0
    }

    pub(crate) fn carries_video_dd(self) -> bool {
        self.selectable
            || (self.profile == Profile::Av1 && self.includes(ExtensionKind::DependencyDescriptor))
    }

    pub(crate) fn with_required_av1_dd(mut self) -> Option<Self> {
        if self.profile != Profile::Av1 || !self.carries_video_dd() {
            return None;
        }
        self.selectable = true;
        Some(self)
    }

    pub(crate) fn selects_dd_encoding(self) -> bool {
        self.selectable
    }

    pub(crate) fn supports_wan_rtp(self) -> bool {
        match self.profile {
            Profile::Opus | Profile::H264 | Profile::Opaque => true,
            // WAN source metadata carries the extension set, not the AV1 DD guarantee.
            Profile::Av1 => !self.selectable,
            Profile::Vp8 => !self.carries_video_dd(),
            Profile::Vp9 => self.carries_video_dd(),
        }
    }

    pub(crate) const fn wire_profile(self) -> (u8, u16) {
        (self.profile as u8, self.mask)
    }

    pub(crate) fn from_wire_profile(pt: u8, mask: u16, major: u8, revision: u8) -> Option<Self> {
        let profile = Profile::from_pt(pt).ok()?;
        let mut extensions = arrayvec::ArrayVec::<_, 8>::new();
        for id in 0_u8..16 {
            if mask & (1 << id) != 0 {
                extensions.try_push(ExtensionKind::from_id(id).ok()?).ok()?;
            }
        }
        let emission = Self::new(profile, &extensions)?;
        emission.fits_registry(major, revision).then_some(emission)
    }

    pub(crate) fn fits_registry(self, major: u8, revision: u8) -> bool {
        major == MAJOR && (self.minimum_revision..=REGISTRY_REVISION).contains(&revision)
    }

    pub(crate) fn accepts(self, packet: &OwnedPacket) -> bool {
        if packet.header().profile != self.profile {
            return false;
        }
        let mut descriptor = false;
        let mut capture = None;
        for ext in packet.extensions() {
            if !self.includes(ext.kind) {
                return false;
            }
            match ext.kind {
                ExtensionKind::DependencyDescriptor => descriptor = true,
                ExtensionKind::AbsoluteCaptureTime => capture = Some(ext.value.len()),
                _ => {}
            }
        }
        self.check_packet(
            self.profile == Profile::Opaque && self.selectable,
            packet.payload().len(),
            descriptor,
            capture,
        )
        .is_ok()
    }
}

fn bit(kind: ExtensionKind) -> u16 {
    1 << kind as u8
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    Binding,
    Stale,
    Conflict,
}

#[cfg(test)]
mod tests;
