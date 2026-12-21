//! One PBFB APP packet per protected control datagram. The association owns
//! role, challenge lifetime and capability agreement, never the wire decoder.
use std::num::{NonZeroU32, NonZeroU64};

use pulsebeam_core::packet::RtcpPacket;

use super::capability::Capability;
use super::{PacketBudget, RTCP_TRAILER_BYTES, SrtpError};

const NAME: &[u8; 4] = b"PBFB";
const HEADER: usize = 16;
pub(super) fn probe_bytes(budget: PacketBudget) -> usize {
    // SRTCP adds a word-aligned trailer to a word-aligned compound packet.
    budget.bytes() & !3
}
fn challenge_length(budget: PacketBudget) -> usize {
    probe_bytes(budget).strict_sub(RTCP_TRAILER_BYTES + HEADER)
}

pub(super) fn owner_control(bytes: &[u8]) -> bool {
    bytes.len() <= 1024 && matches!(bytes, [1, _, ..])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum App<'a> {
    Capability(Capability),
    Challenge(NonZeroU64),
    Reply(NonZeroU64),
    Owner(&'a [u8]),
}

impl<'a> App<'a> {
    pub fn encode(
        self,
        sender: NonZeroU32,
        out: &mut [u8],
        budget: PacketBudget,
    ) -> Result<&[u8], SrtpError> {
        let id;
        let capability;
        let (kind, payload): (u8, &[u8]) = match self {
            Self::Capability(value) => {
                capability = value.encode();
                (u8::from(value == Capability::Accept), &capability)
            }
            Self::Challenge(value) | Self::Reply(value) => {
                id = value.get().to_be_bytes();
                (
                    if matches!(self, Self::Challenge(_)) {
                        2
                    } else {
                        3
                    },
                    &id,
                )
            }
            Self::Owner(bytes) if owner_control(bytes) => (4, bytes),
            Self::Owner(_) => return Err(SrtpError::InvalidPacket),
        };
        // The challenge fill belongs to the payload. Only word alignment is excluded.
        let len = if kind == 2 {
            challenge_length(budget)
        } else {
            payload.len()
        };
        let size = HEADER.saturating_add(len.next_multiple_of(4));
        let words =
            u16::try_from((size / 4).saturating_sub(1)).map_err(|_| SrtpError::OutputTooLarge)?;
        let length = u16::try_from(len).map_err(|_| SrtpError::OutputTooLarge)?;
        let out = out.get_mut(..size).ok_or(SrtpError::OutputFull)?;
        let (header, body) = out
            .split_first_chunk_mut::<HEADER>()
            .ok_or(SrtpError::OutputFull)?;
        let [w, x] = words.to_be_bytes();
        let [a, b, c, d] = sender.get().to_be_bytes();
        let [p, q, r, s] = *NAME;
        let [h, l] = length.to_be_bytes();
        *header = [0x80 | kind, 204, w, x, a, b, c, d, p, q, r, s, h, l, 0, 0];
        let (data, fill) = body
            .split_at_mut_checked(payload.len())
            .ok_or(SrtpError::OutputFull)?;
        data.copy_from_slice(payload);
        fill.fill(0);
        Ok(out)
    }

    pub fn parse(plaintext: &'a [u8], sender: NonZeroU32, budget: PacketBudget) -> Option<Self> {
        let packet = RtcpPacket::parse(plaintext).ok()?;
        if packet.packet_type() != 204 || packet.padding() != 0 {
            return None;
        }
        let (ssrc, rest) = packet.body().split_first_chunk()?;
        if u32::from_be_bytes(*ssrc) != sender.get() {
            return None;
        }
        let (length, rest) = rest.strip_prefix(NAME)?.split_first_chunk()?;
        let length = usize::from(u16::from_be_bytes(*length));
        let rest = rest.strip_prefix(&[0, 0])?;
        if rest.len() != length.next_multiple_of(4) {
            return None;
        }
        let (payload, pad) = rest.split_at_checked(length)?;
        if pad.iter().any(|&b| b != 0) {
            return None;
        }
        match packet.count() {
            0 if Capability::decode(payload) == Some(Capability::Offer) => {
                Some(Self::Capability(Capability::Offer))
            }
            1 if Capability::decode(payload) == Some(Capability::Accept) => {
                Some(Self::Capability(Capability::Accept))
            }
            2 if length == challenge_length(budget) => {
                let (id, fill) = payload.split_first_chunk()?;
                if fill.iter().any(|&b| b != 0) {
                    return None;
                }
                Some(Self::Challenge(NonZeroU64::new(u64::from_be_bytes(*id))?))
            }
            3 => Some(Self::Reply(NonZeroU64::new(u64::from_be_bytes(
                payload.try_into().ok()?,
            ))?)),
            4 if owner_control(payload) => Some(Self::Owner(payload)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_app_images_reject_cross_subtypes_lengths_and_fill() {
        let sender = NonZeroU32::MIN;
        let id = NonZeroU64::MIN;
        let mut out = [0xff; PacketBudget::MAX.bytes() - RTCP_TRAILER_BYTES];
        let mut owner = [1; 1025];
        owner[1] = 2;
        for (value, kind, len) in [
            (App::Capability(Capability::Offer), 0, 6u16),
            (App::Capability(Capability::Accept), 1, 6),
            (App::Challenge(id), 2, 1196),
            (App::Reply(id), 3, 8),
            (App::Owner(&[1, 3]), 4, 2),
            (App::Owner(&owner[..1024]), 4, 1024),
        ] {
            let mut bytes = value
                .encode(sender, &mut out, PacketBudget::MAX)
                .unwrap()
                .to_vec();
            assert_eq!(bytes.len(), 16 + usize::from(len).next_multiple_of(4));
            assert_eq!(&bytes[..2], &[0x80 | kind, 204]);
            assert_eq!(&bytes[4..12], b"\0\0\0\x01PBFB");
            assert_eq!(&bytes[12..14], &len.to_be_bytes());
            assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), Some(value));
            assert_eq!(
                App::parse(&bytes, sender.saturating_add(1), PacketBudget::MAX),
                None
            );
            for index in [1, 3, 8, 12, 14, 15] {
                bytes[index] ^= 1;
                assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), None);
                bytes[index] ^= 1;
            }
            bytes[0] |= 0x1f;
            assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), None);
            bytes[0] = 0x80 | kind;
            if kind < 4 {
                bytes[0] ^= 1;
                assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), None);
                bytes[0] ^= 1;
            }
            if matches!(kind, 2 | 3) {
                bytes[23] = 0;
                assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), None);
                bytes[23] = 1;
            }
            if !len.is_multiple_of(4) || kind == 2 {
                *bytes.last_mut().unwrap() = 1;
                assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), None);
                bytes[0] |= 0x20;
                assert_eq!(App::parse(&bytes, sender, PacketBudget::MAX), None);
            }
        }
        for invalid in [&owner[..], &[1], &[0, 3]] {
            assert!(
                App::Owner(invalid)
                    .encode(sender, &mut out, PacketBudget::MAX)
                    .is_err()
            );
        }
    }
}
