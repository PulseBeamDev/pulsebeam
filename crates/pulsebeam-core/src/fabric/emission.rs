//! Immutable packet capabilities shared by local and imported publications.

use crate::fabric::OwnedPacket;
use crate::fabric::{ExtensionKind, Profile};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Whole,
    Described,
    Independent,
}

/// Fixed at source installation. `extensions` describes the full possible
/// emission set even when a particular packet carries none of those hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emission {
    profile: Profile,
    mask: u16,
    minimum_revision: u8,
    selection: Selection,
    pub admission_clock: bool,
    pub ordered: bool,
    pub peer_refresh: bool,
    pub clock_rate: u32,
    pub service: crate::fabric::PacketService,
    pub require_capture_time: bool,
    pub portable_bytes: Option<u16>,
}

impl Emission {
    pub const OPAQUE: Self = Self {
        profile: Profile::Opaque,
        clock_rate: 90_000,
        service: crate::fabric::PacketService::Normal,
        require_capture_time: false,
        portable_bytes: None,
        mask: 0,
        minimum_revision: 0,
        selection: Selection::Whole,
        admission_clock: false,
        ordered: false,
        peer_refresh: false,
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
            peer_refresh: matches!(profile, Profile::H264 | Profile::Av1 | Profile::Vp9),
            service: profile.default_service(),
            require_capture_time: false,
            portable_bytes: None,
            admission_clock: false,
            ordered: false,
            selection: if matches!(profile, Profile::H264 | Profile::Vp8 | Profile::Vp9)
                && mask & bit(ExtensionKind::DependencyDescriptor) != 0
            {
                Selection::Described
            } else {
                Selection::Whole
            },
        })
    }

    pub fn pictures(profile: Profile) -> Option<Self> {
        match profile {
            Profile::H264Independent | Profile::Vp8 | Profile::Vp9 | Profile::Av1Independent => {
                let mut emission = Self::new(profile, &[ExtensionKind::DependencyDescriptor])?;
                emission.selection = Selection::Independent;
                emission.peer_refresh = true;
                Some(emission)
            }
            _ => None,
        }
    }

    pub fn independent_pictures(self) -> bool {
        self.selection == Selection::Independent
    }

    pub fn opaque(facts: Opaque) -> Option<Self> {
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
        if facts.require_descriptor {
            emission.selection = Selection::Described;
        }

        emission.admission_clock = facts.admission_clock;
        emission.ordered = facts.ordered;
        emission.peer_refresh = facts.refreshable;
        emission.clock_rate = facts.clock_rate;
        emission.require_capture_time = facts.require_capture_time;

        emission.portable_bytes = facts.portable_bytes;
        if facts.low_delay {
            emission.service = crate::fabric::PacketService::LowDelay;
        }
        Some(emission)
    }

    pub fn datagram_limit(self) -> Option<u16> {
        if self.profile() != Profile::Opaque {
            return None;
        }
        // A UDP-only client has no SCTP limit. Its complete application RTP
        // message is still subject to the independent protected WAN budget.
        self.portable_bytes
            .or_else(|| u16::try_from(crate::fabric::MAX_GCM_RTP_BYTES).ok())
    }

    pub const fn profile(self) -> Profile {
        self.profile
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn fits(self, kind: crate::identity::TrackKind) -> bool {
        use crate::identity::TrackKind;
        match kind {
            TrackKind::Audio => self.profile == Profile::Opus,
            TrackKind::Video => self.profile.is_video(),
            TrackKind::Data => self.profile == Profile::Opaque,
        }
    }

    pub fn includes(self, kind: ExtensionKind) -> bool {
        self.mask & bit(kind) != 0
    }

    pub fn carries_video_dd(self) -> bool {
        self.selection != Selection::Whole
            || (self.profile == Profile::Av1 && self.includes(ExtensionKind::DependencyDescriptor))
    }

    pub fn with_required_av1_dd(mut self) -> Option<Self> {
        if self.profile != Profile::Av1 || !self.carries_video_dd() {
            return None;
        }
        self.selection = Selection::Described;
        Some(self)
    }

    pub fn selects_dd_encoding(self) -> bool {
        self.selection == Selection::Described
    }

    pub fn spatial_targets(self) -> bool {
        self.selects_dd_encoding()
            && matches!(self.profile, Profile::Vp9 | Profile::Av1 | Profile::Opaque)
    }

    /// Fixed rows have stable indices without a measured spatial ladder.
    pub fn projects_targets(self) -> bool {
        self.independent_pictures() || self.selects_dd_encoding()
    }

    pub fn supports_wan_rtp(self) -> bool {
        self.profile.payload_types().is_ok()
            && (self.datagram_limit().is_some()
                || (self.clock_rate == self.profile.clock_rate() && !self.require_capture_time))
    }

    pub const fn wire_profile(self) -> (u8, u16) {
        (self.profile as u8, self.mask)
    }

    pub fn accepts(self, packet: &OwnedPacket) -> bool {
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
            self.profile == Profile::Opaque && self.selects_dd_encoding()
                || self.independent_pictures(),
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

pub struct Opaque {
    pub clock_rate: u32,
    pub require_descriptor: bool,
    pub dependency_descriptor: bool,
    pub require_capture_time: bool,
    pub capture_time: bool,
    pub admission_clock: bool,
    pub ordered: bool,
    pub refreshable: bool,
    pub portable_bytes: Option<u16>,
    pub low_delay: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    MissingDependencyDescriptor,
    MissingCaptureTime,
    ProjectionTooLarge,
}
impl Emission {
    pub fn check_packet(
        self,
        required_dd: bool,
        payload: usize,
        descriptor: bool,
        capture: Option<usize>,
    ) -> Result<(), Rejection> {
        if payload != 0 && required_dd && !descriptor {
            return Err(Rejection::MissingDependencyDescriptor);
        }
        if payload != 0 && self.require_capture_time && capture.is_none() {
            return Err(Rejection::MissingCaptureTime);
        }
        if let Some(limit) = self.portable_bytes
            && crate::rtp_wire::channel::projected_payload_budget(limit, descriptor, capture)
                .is_none_or(|n| payload > n)
        {
            return Err(Rejection::ProjectionTooLarge);
        }
        Ok(())
    }
}
