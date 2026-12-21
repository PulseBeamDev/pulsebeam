//! Authenticated peer media. The association resolves the publication and
//! restores RTX framing before delivering a normalized primary.

use std::num::{NonZeroU16, NonZeroU32};

use super::{
    Extension, ExtensionKind, FabricPacket, Header, OwnedPacket, Profile, SRTP_GCM_TAG_BYTES,
    WireError,
    canonical::{Binding, Budget, Transmission},
};

pub const TIMING_REVISION: u8 = 1;
pub const BINDING_BYTES: usize = 6;
/// Wire facts for an installed primary. The association owns the RTX pairing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaBinding {
    ssrc: NonZeroU32,
    profile: Profile,
    repair_pt: u8,
    forms: u8,
    emission: u16,
}

impl MediaBinding {
    pub fn from_tuple(tuple: [u8; BINDING_BYTES], emission: u16) -> Result<Self, WireError> {
        let [pt, forms, i, j, k, l] = tuple;
        let profile = Profile::from_pt(pt)?;
        let ssrc = u32::from_be_bytes([i, j, k, l]);
        Self::new(
            profile,
            forms,
            NonZeroU32::new(ssrc).ok_or(WireError::RouteKey)?,
            emission,
        )
    }

    pub fn new(
        profile: Profile,
        forms: u8,
        ssrc: NonZeroU32,
        emission: u16,
    ) -> Result<Self, WireError> {
        if forms & !3 != 0 || emission & !0x03fc != 0 || (forms == 0 && emission != 0) {
            return Err(WireError::MediaBinding);
        }
        for id in 2..=9 {
            let kind = ExtensionKind::from_id(id)?;
            if emission & extension_bit(id) != 0 && !kind.is_permitted_on(profile) {
                return Err(WireError::ExtensionProfile);
            }
        }
        let [_, repair_pt] = profile.payload_types()?;
        Ok(Self {
            repair_pt,
            ssrc,
            profile,
            forms,
            emission,
        })
    }

    pub const fn to_tuple(self) -> [u8; BINDING_BYTES] {
        let [a, b, c, d] = self.ssrc.get().to_be_bytes();
        [self.profile as u8, self.forms, a, b, c, d]
    }

    pub const fn ssrc(self) -> NonZeroU32 {
        self.ssrc
    }

    pub const fn forms(self) -> u8 {
        self.forms
    }

    pub const fn profile(self) -> Profile {
        self.profile
    }

    /// The immutable primary PT and its RFC 4588 RTX mapping.
    pub const fn payload_types(self) -> [u8; 2] {
        [self.profile as u8, self.repair_pt]
    }

    pub const fn emission(self) -> u16 {
        self.emission
    }

    fn binding(self) -> Binding {
        Binding {
            profile: self.profile,
            primary: self.ssrc.get(),
            repair: None,
        }
    }

    /// The received RTP sequence names a transmission, not a publication position.
    pub fn decode(self, bytes: &[u8]) -> Result<(u16, OwnedPacket), WireError> {
        let (original, tx) = self.binding().decode(Budget::MAX, bytes)?;
        let dd = (original.dd.count() != 0).then_some(Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: original.dd.bytes(),
        });
        let mut packet = FabricPacket::new(
            Header {
                profile: original.profile,
                marker: original.marker,
                position: original.position,
                timestamp: original.timestamp,
            },
            dd.as_slice(),
            bytes::Bytes::copy_from_slice(original.payload),
        )?;
        packet.target_count = original.dd.count();
        packet.wan_received_bytes = u16::try_from(bytes.len().strict_add(SRTP_GCM_TAG_BYTES))
            .ok()
            .and_then(NonZeroU16::new);
        Ok((tx.sequence, packet))
    }

    pub fn protected_len<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        packet: &FabricPacket<P, E>,
    ) -> Result<usize, WireError> {
        Budget::MAX.protected_len(packet.dependencies()?, packet.payload().len(), false)
    }

    pub fn write<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        self,
        sequence: u16,
        packet: &FabricPacket<P, E>,
        output: &mut [u8],
    ) -> Result<usize, WireError> {
        let tx = Transmission {
            sequence,
            osn: None,
        };
        self.binding()
            .write(Budget::MAX, packet.original()?, tx, output)
    }
}

fn extension_bit(id: u8) -> u16 {
    1_u16.checked_shl(u32::from(id)).unwrap_or(0)
}

#[cfg(test)]
mod tests;
