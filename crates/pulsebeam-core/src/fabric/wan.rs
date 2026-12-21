//! Authenticated peer media. The association resolves the publication and
//! restores RTX framing before delivering a normalized primary.

use std::num::{NonZeroU16, NonZeroU32};

use super::{
    Extension, ExtensionKind, FabricPacket, Header, OwnedPacket, Profile, SRTP_GCM_TAG_BYTES,
    WireError,
    canonical::{Binding, Budget, Position, Transmission},
};

mod window_bits;

pub use window_bits::WINDOW_SPAN;

pub const TIMING_REVISION: u8 = 1;
pub const WINDOW_TUPLE_BYTES: usize = 17;
pub const WINDOW_REVISION: u8 = 2;
/// Wire facts for an installed primary. The association owns the RTX pairing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    start: Position,
    ssrc: NonZeroU32,
    profile: Profile,
    repair_pt: u8,
    forms: u8,
    emission: u16,
}

impl Window {
    pub fn from_tuple(tuple: [u8; WINDOW_TUPLE_BYTES], emission: u16) -> Result<Self, WireError> {
        let [
            3,
            WINDOW_REVISION,
            TIMING_REVISION,
            profile,
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            forms,
            i,
            j,
            k,
            l,
        ] = tuple
        else {
            return Err(WireError::Window);
        };
        let profile = match profile {
            1 => Profile::Opus,
            2 => Profile::H264,
            3 => Profile::Av1,
            5 => Profile::Vp8,
            6 => Profile::Vp9,
            7 => Profile::Opaque,
            _ => return Err(WireError::PayloadType),
        };
        let start = u64::from_be_bytes([a, b, c, d, e, f, g, h]);
        let ssrc = u32::from_be_bytes([i, j, k, l]);
        Self::new(
            profile,
            start,
            forms,
            NonZeroU32::new(ssrc).ok_or(WireError::RouteKey)?,
            emission,
        )
    }

    pub fn new(
        profile: Profile,
        start: u64,
        forms: u8,
        ssrc: NonZeroU32,
        emission: u16,
    ) -> Result<Self, WireError> {
        if Self::start_for(start) != start || !window_bits::valid_policy(forms, emission) {
            return Err(WireError::Window);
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
            start: Position::new(start).ok_or(WireError::Window)?,
            ssrc,
            profile,
            forms,
            emission,
        })
    }

    pub const fn to_tuple(self) -> [u8; WINDOW_TUPLE_BYTES] {
        let profile = match self.profile {
            Profile::Opus => 1,
            Profile::H264 => 2,
            Profile::Av1 => 3,
            Profile::Vp8 => 5,
            Profile::Vp9 => 6,
            Profile::Opaque => 7,
        };
        let [a, b, c, d, e, f, g, h] = self.start().to_be_bytes();
        let [i, j, k, l] = self.ssrc.get().to_be_bytes();
        [
            3,
            WINDOW_REVISION,
            TIMING_REVISION,
            profile,
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            self.forms,
            i,
            j,
            k,
            l,
        ]
    }

    pub const fn ssrc(self) -> NonZeroU32 {
        self.ssrc
    }

    pub const fn start_for(position: u64) -> u64 {
        window_bits::start_for(position)
    }

    pub const fn forms(self) -> u8 {
        self.forms
    }

    pub const fn start(self) -> u64 {
        self.start.get()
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

    /// Resolve a sequence against the installed window, without ROC inference.
    pub fn position(self, sequence: u16) -> Result<u64, WireError> {
        window_bits::position(self.start(), sequence).ok_or(WireError::Window)
    }

    pub const fn contains(self, position: u64) -> bool {
        Self::start_for(position) == self.start()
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
        transmission: u64,
        packet: &FabricPacket<P, E>,
        output: &mut [u8],
    ) -> Result<usize, WireError> {
        if !self.contains(transmission) {
            return Err(WireError::Window);
        }
        let [.., a, b] = transmission.to_be_bytes();
        let tx = Transmission {
            sequence: u16::from_be_bytes([a, b]),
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
