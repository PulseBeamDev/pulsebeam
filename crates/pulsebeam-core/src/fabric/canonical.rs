//! Fabric v0 normalized originals and per-binding RTP images (Fabric RFC §11).
use super::{
    Extension, ExtensionKind, Header, MAX_UDP_PAYLOAD_BYTES, OwnedPacket, SRTP_GCM_TAG_BYTES,
    WireError,
};
use crate::packet::{RtpPacket, split_rtx};
use bytes::Bytes;

use super::Profile;
use std::time::Instant;

/// A local RTP clock projection. The anchor is not a capture-time or
/// synchronization claim. Always project from it to avoid cumulative rounding.
pub struct RtpAnchor {
    at: Instant,
    timestamp: u32,
    rate: u32,
}

impl RtpAnchor {
    pub fn new(at: Instant, timestamp: u32, rate: u32) -> Self {
        Self {
            at,
            timestamp,
            rate,
        }
    }

    pub fn timestamp(&self, now: Instant) -> u32 {
        let nanos = now.saturating_duration_since(self.at).as_nanos();
        let ticks = nanos.saturating_mul(u128::from(self.rate)) / 1_000_000_000;
        let [.., a, b, c, d] = ticks.to_be_bytes();
        self.timestamp
            .wrapping_add(u32::from_be_bytes([a, b, c, d]))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position([u8; 6]);

impl From<u32> for Position {
    fn from(value: u32) -> Self {
        let [a, b, c, d] = value.to_be_bytes();
        Self([0, 0, a, b, c, d])
    }
}

impl Position {
    pub const fn new(n: u64) -> Option<Self> {
        match n.to_be_bytes() {
            [0, 0, a, b, c, d, e, f] => Some(Self([a, b, c, d, e, f])),
            _ => None,
        }
    }

    pub const fn get(self) -> u64 {
        let [a, b, c, d, e, f] = self.0;
        u64::from_be_bytes([0, 0, a, b, c, d, e, f])
    }
}

mod selection;
use selection::Classification;
pub use selection::{Decision, Priority, Selection};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dependencies<'a> {
    count: u8,
    bytes: &'a [u8],
    classification: Classification,
}

impl<'a> Dependencies<'a> {
    pub const NONE: Self = Self {
        count: 0,
        bytes: &[],
        classification: Classification::Ordinary,
    };

    pub fn new(count: u8, bytes: &'a [u8]) -> Result<Self, WireError> {
        if !(1..=32).contains(&count) || !(3..=255).contains(&bytes.len()) {
            return Err(WireError::ExtensionValue);
        }
        let classification = match bytes.get(3) {
            Some(flags) if flags & 0xc0 != 0 => Classification::Carrier,
            Some(flags) if flags & 0x20 != 0 => {
                // Unpack once per original, not once per output. Only the 001xx
                // prefix puts the vector immediately after the flags.
                let mut discardable = 0;
                let mut protected = 0;
                let mut bits = bytes
                    .iter()
                    .flat_map(|byte| (0..8).rev().map(move |bit| (byte >> bit) & 1))
                    .skip(29);
                for i in 0..count {
                    let high = bits.next().ok_or(WireError::ExtensionValue)?;
                    let low = bits.next().ok_or(WireError::ExtensionValue)?;
                    if high != 0 {
                        protected |= 1u32 << i;
                    } else if low != 0 {
                        discardable |= 1u32 << i;
                    }
                }
                Classification::Explicit {
                    discardable,
                    protected,
                }
            }
            _ => Classification::Ordinary,
        };
        Ok(Self {
            count,
            bytes,
            classification,
        })
    }

    pub const fn count(self) -> u8 {
        self.count
    }
    pub const fn bytes(self) -> &'a [u8] {
        self.bytes
    }

    pub const fn selection(self) -> Selection {
        Selection {
            count: self.count,
            classification: self.classification,
        }
    }

    pub fn select(self, demand: u32) -> Option<Decision> {
        self.selection().select(demand)
    }

    fn element_bytes(self) -> usize {
        match self.bytes.len() {
            0 => 8,
            n @ 1..=16 => n.strict_add(9),
            n => n.strict_add(11),
        }
        .next_multiple_of(4)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget(u16);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Repair {
    Disabled,
    Optional,
    Required,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sizes {
    pub primary: usize,
    pub repair: Option<usize>,
}

impl Budget {
    pub const MAX: Self = Self(MAX_UDP_PAYLOAD_BYTES);
    pub fn new(bytes: u16) -> Result<Self, WireError> {
        (512..=MAX_UDP_PAYLOAD_BYTES)
            .contains(&bytes)
            .then_some(Self(bytes))
            .ok_or(WireError::Oversize)
    }

    pub const fn bytes(self) -> usize {
        self.0 as usize
    }

    fn check(self, plaintext: usize) -> Result<usize, WireError> {
        let protected = plaintext
            .checked_add(SRTP_GCM_TAG_BYTES)
            .ok_or(WireError::Oversize)?;
        (protected <= usize::from(self.0))
            .then_some(protected)
            .ok_or(WireError::Oversize)
    }

    /// Decide admission and cache eligibility before allocating an original position.
    pub fn admit(
        self,
        dd: Dependencies<'_>,
        payload: usize,
        repair: Repair,
    ) -> Result<Sizes, WireError> {
        let primary = self.protected_len(dd, payload, false)?;
        let repair = match repair {
            Repair::Disabled => None,
            Repair::Required => Some(self.protected_len(dd, payload, true)?),
            Repair::Optional => self.protected_len(dd, payload, true).ok(),
        };
        Ok(Sizes { primary, repair })
    }

    /// Validate a normalized original before spending admission or pacing state.
    pub fn packet_len(self, packet: Original<'_>, repair: bool) -> Result<usize, WireError> {
        packet.profile.payload_types()?;
        self.registered_len(packet, repair)
    }

    // Registry vectors also exercise unqualified profiles. Publication
    // and routing admission must use packet_len, not the wire layout alone.
    fn registered_len(self, packet: Original<'_>, repair: bool) -> Result<usize, WireError> {
        if packet.profile == Profile::Opaque && !packet.marker && packet.dd == Dependencies::NONE {
            return Err(WireError::Header);
        }
        self.protected_len(packet.dd, packet.payload.len(), repair)
    }

    pub fn protected_len(
        self,
        dd: Dependencies<'_>,
        payload: usize,
        repair: bool,
    ) -> Result<usize, WireError> {
        if payload == 0 {
            return Err(WireError::PayloadLength);
        }
        let header = dd.element_bytes().strict_add(if repair { 18 } else { 16 });
        self.check(payload.checked_add(header).ok_or(WireError::Oversize)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Original<'a> {
    pub position: Position,
    pub profile: Profile,
    pub marker: bool,
    pub timestamp: u32,
    pub dd: Dependencies<'a>,
    pub payload: &'a [u8],
}

impl OwnedPacket {
    /// Retain only canonical fields on an in-process Fabric crossing. Local
    /// transport extensions and byte counters are not part of the original.
    pub fn canonical_image(&self, timestamp: u32) -> Result<Self, WireError> {
        let mut original = self.original()?;
        original.timestamp = timestamp;
        original.image(self.shared_payload())
    }
}

impl Original<'_> {
    fn image(self, payload: Bytes) -> Result<OwnedPacket, WireError> {
        let dd = (self.dd.count() != 0).then_some(Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: self.dd.bytes(),
        });
        let mut packet = OwnedPacket::new(
            Header {
                profile: self.profile,
                marker: self.marker,
                position: self.position,
                timestamp: self.timestamp,
            },
            dd.as_slice(),
            payload,
        )?;
        packet.target_count = self.dd.count();
        Ok(packet)
    }

    pub fn copy_packet(self) -> Result<OwnedPacket, WireError> {
        self.image(Bytes::copy_from_slice(self.payload))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transmission {
    pub sequence: u16,
    /// The primary hop sequence, only for a repair.
    pub osn: Option<u16>,
}

/// Supplied by the authenticated association for one publication and direction.
#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub profile: Profile,
    pub primary: u32,
    pub repair: Option<u32>,
}

impl Binding {
    fn stream(self, repair: bool) -> Result<(u32, u8), WireError> {
        let [primary_pt, rtx_pt] = self.profile.registered_payload_types();
        if self.repair == Some(self.primary) {
            return Err(WireError::RouteKey);
        }
        if repair {
            Ok((self.repair.ok_or(WireError::RouteKey)?, rtx_pt))
        } else {
            Ok((self.primary, primary_pt))
        }
    }

    pub fn write(
        self,
        budget: Budget,
        packet: Original<'_>,
        tx: Transmission,
        out: &mut [u8],
    ) -> Result<usize, WireError> {
        use bytes::BufMut;
        if packet.profile != self.profile {
            return Err(WireError::PayloadType);
        }
        let repair = tx.osn.is_some();
        let (ssrc, pt) = self.stream(repair)?;
        let dd = packet.dd;
        let size = budget
            .registered_len(packet, repair)?
            .strict_sub(SRTP_GCM_TAG_BYTES);
        let length = u8::try_from(dd.bytes.len()).map_err(|_| WireError::ExtensionValue)?;
        let words =
            u16::try_from(dd.element_bytes() / 4).map_err(|_| WireError::ExtensionLayout)?;
        let mut out = out.get_mut(..size).ok_or(WireError::OutputTooSmall)?;
        out.put_u8(0x90);
        out.put_u8(pt | (u8::from(packet.marker) << 7));
        out.put_u16(tx.sequence);
        out.put_u32(packet.timestamp);
        out.put_u32(ssrc);
        let two = length > 16;
        out.put_u16(if two { 0x1000 } else { 0xbede });
        out.put_u16(words);
        if two {
            out.put_slice(&[1, 7]);
        } else {
            out.put_u8(0x16);
        }
        out.put_slice(&packet.position.0);
        out.put_u8(dd.count);
        if length != 0 {
            if two {
                out.put_slice(&[2, length]);
            } else {
                out.put_u8(0x20 | length.strict_sub(1));
            }
            out.put_slice(dd.bytes);
        }
        let body = packet.payload.len().strict_add(if repair { 2 } else { 0 });
        out.put_bytes(0, out.len().strict_sub(body));
        if let Some(osn) = tx.osn {
            out.put_u16(osn);
        }
        out.put_slice(packet.payload);
        debug_assert!(out.is_empty());
        Ok(size)
    }

    /// Keep the authenticated allocation for endpoint fanout. The payload
    /// excludes the RTX OSN, but the received size includes it and the tag.
    pub fn decode_owned(
        self,
        budget: Budget,
        bytes: Bytes,
    ) -> Result<(OwnedPacket, Transmission), WireError> {
        let (original, tx) = self.decode(budget, &bytes)?;
        let mut packet = original.image(bytes.slice_ref(original.payload))?;
        let protected = u16::try_from(bytes.len().strict_add(SRTP_GCM_TAG_BYTES))
            .map_err(|_| WireError::Oversize)?;
        packet.wan_received_bytes = std::num::NonZeroU16::new(protected);
        Ok((packet, tx))
    }

    /// Decode after authentication and transport replay checks.
    pub fn decode(
        self,
        budget: Budget,
        bytes: &[u8],
    ) -> Result<(Original<'_>, Transmission), WireError> {
        budget.check(bytes.len())?;
        let rtp = RtpPacket::parse(bytes).map_err(|_| WireError::Header)?;
        if bytes.first() != Some(&0x90) || !matches!(rtp.extension_profile(), Some(0xbede | 0x1000))
        {
            return Err(WireError::Header);
        }
        let repair = rtp.ssrc() != self.primary;
        let (ssrc, pt) = self.stream(repair)?;
        if ssrc != rtp.ssrc() {
            return Err(WireError::RouteKey);
        }
        if pt != rtp.payload_type() {
            return Err(WireError::PayloadType);
        }
        let mut identity = None;
        let mut descriptor = None;
        for element in rtp.extensions().map_err(|_| WireError::ExtensionLayout)? {
            match element.id() {
                1 if identity.is_none() => identity = Some(element.value()),
                2 if descriptor.is_none() => descriptor = Some(element.value()),
                0..=2 => return Err(WireError::ExtensionLayout),
                _ => (),
            }
        }
        let Some(&[a, b, c, d, e, f, count]) = identity else {
            return Err(WireError::ExtensionLayout);
        };
        let dd = match (count, descriptor) {
            (0, None) => Dependencies::NONE,
            (_, Some(value)) => Dependencies::new(count, value)?,
            _ => return Err(WireError::ExtensionValue),
        };
        if self.profile == Profile::Opaque && !rtp.marker() && dd == Dependencies::NONE {
            return Err(WireError::Header);
        }
        let (osn, payload) = if repair {
            let (osn, payload) = split_rtx(rtp.payload()).ok_or(WireError::PayloadLength)?;
            (Some(osn), payload)
        } else {
            (None, rtp.payload())
        };
        if payload.is_empty() {
            return Err(WireError::PayloadLength);
        }
        Ok((
            Original {
                position: Position([a, b, c, d, e, f]),
                profile: self.profile,
                marker: rtp.marker(),
                timestamp: rtp.timestamp(),
                dd,
                payload,
            },
            Transmission {
                sequence: rtp.sequence(),
                osn,
            },
        ))
    }
}

#[cfg(test)]
mod tests;
