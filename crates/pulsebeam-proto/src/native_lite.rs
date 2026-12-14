//! Typed Native Lite HTTPS bootstrap. The HTTP owner enforces the body byte
//! limit and supplies authenticated identity and lifecycle facts. Neither UDP
//! parameters nor an agreed RTP profile confer authority or slot readiness.

use std::{fmt, net::SocketAddr};

use serde::{Deserialize, Deserializer, Serialize};

mod bootstrap;
mod profile;
pub use profile::{AppliedProfiles, ResourceCarrier, WebResourceBootstrap};
#[cfg(test)]
mod tests;

pub use bootstrap::{Bootstrap, Create, InvalidBootstrap};
pub use profile::{
    ByteRecordCapability, CCFB, Direction, DirectionCapabilities, DirectionalCapabilities,
    ExtensionForm, InvalidProfile, MAX_RTP_PROFILES, OpaqueClock, OpaqueForwarding, OpaqueProfile,
    OpaqueRequirements, OpaqueService, PayloadFormat, ProfileTable, RtpProfile,
};

pub const MAX_UDP_CANDIDATES: usize = 16;

/// HTTPS answer facts for the agreed control RTP profile. The role pairs
/// contain the primary and repair SSRC, in that order.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlBinding {
    pub client: [u32; 2],
    pub edge: [u32; 2],
    pub payload_type: u8,
    pub repair_payload_type: u8,
    pub mid_extension_id: u8,
}

impl ControlBinding {
    pub const PRIMARY_PT: u8 = 126;
    pub const REPAIR_PT: u8 = 127;
    pub const MEDIA_TYPES: std::ops::Range<u8> = 96..Self::PRIMARY_PT;

    /// Connection-local wire epoch derived from the authenticated answer's
    /// protected edge identities. The carrier still authenticates each packet.
    pub fn resource_generation(&self) -> Option<core::num::NonZeroU64> {
        let [primary, repair] = self.edge;
        core::num::NonZeroU64::new((u64::from(primary) << u32::BITS) | u64::from(repair))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssociationRole {
    /// Full controlling ICE, active DTLS.
    Client,
    /// Controlled ICE-Lite, passive DTLS.
    Edge,
}

/// Transport facts for one ICE/DTLS attempt, not a complete HTTPS request or
/// response. The HTTP owner must cap the enclosing body before deserializing.
/// Keep ICE credentials out of diagnostics, including enclosing host effects.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct UdpAssociation(Fields);

impl core::fmt::Debug for UdpAssociation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("UdpAssociation([REDACTED])")
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    role: AssociationRole,
    ice_ufrag: String,
    ice_password: String,
    fingerprint_sha256: [u8; 32],
    candidates: Vec<SocketAddr>,
}

impl UdpAssociation {
    pub fn new(
        role: AssociationRole,
        ice_ufrag: String,
        ice_password: String,
        fingerprint_sha256: [u8; 32],
        candidates: Vec<SocketAddr>,
    ) -> Result<Self, InvalidAssociationFacts> {
        Self::validate(Fields {
            role,
            ice_ufrag,
            ice_password,
            fingerprint_sha256,
            candidates,
        })
    }

    fn validate(fields: Fields) -> Result<Self, InvalidAssociationFacts> {
        if !(4..=256).contains(&fields.ice_ufrag.len())
            || !(22..=256).contains(&fields.ice_password.len())
            || !(1..=MAX_UDP_CANDIDATES).contains(&fields.candidates.len())
            // SocketAddr's wire form does not preserve flowinfo.
            || fields
                .candidates
                .iter()
                .any(|addr| matches!(addr, SocketAddr::V6(v6) if v6.flowinfo() != 0))
        {
            return Err(InvalidAssociationFacts);
        }
        Ok(Self(fields))
    }

    pub const fn role(&self) -> AssociationRole {
        self.0.role
    }

    /// Split off the transport data for validation and use by the RTC owner:
    /// ICE username fragment and password, SHA-256 fingerprint, UDP addresses.
    pub fn into_parameters(self) -> (String, String, [u8; 32], Vec<SocketAddr>) {
        let Fields {
            ice_ufrag,
            ice_password,
            fingerprint_sha256,
            candidates,
            ..
        } = self.0;
        (ice_ufrag, ice_password, fingerprint_sha256, candidates)
    }
}

impl<'de> Deserialize<'de> for UdpAssociation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::validate(Fields::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidAssociationFacts;

impl fmt::Display for InvalidAssociationFacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid Native Lite UDP association facts")
    }
}

impl std::error::Error for InvalidAssociationFacts {}
