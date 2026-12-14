//! Exact capability images inside authenticated SRTCP APP offer and accept packets.

use pulsebeam_core::fabric::wan::{TIMING_REVISION, WINDOW_REVISION};

const OFFER: [u8; 6] = [3, WINDOW_REVISION, 1, TIMING_REVISION, 0, 8];
const ACCEPT: [u8; 6] = [3, WINDOW_REVISION, 2, TIMING_REVISION, 0, 8];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Capability {
    Offer,
    Accept,
}

impl Capability {
    pub const fn encode(self) -> [u8; 6] {
        match self {
            Self::Offer => OFFER,
            Self::Accept => ACCEPT,
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let image: [u8; 6] = bytes.try_into().ok()?;
        match image {
            OFFER => Some(Self::Offer),
            ACCEPT => Some(Self::Accept),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Capability;

    #[test]
    fn capability_has_exact_offer_and_accept_images() {
        for (message, expected) in [
            (Capability::Offer, [0x03, 0x02, 0x01, 0x01, 0x00, 0x08]),
            (Capability::Accept, [0x03, 0x02, 0x02, 0x01, 0x00, 0x08]),
        ] {
            assert_eq!(message.encode(), expected);
            assert_eq!(Capability::decode(&expected), Some(message));
        }
    }

    #[test]
    fn capability_rejects_incompatible_scheme_revision_profile_and_length() {
        let invalid: &[&[u8]] = &[
            &[2, 1, 1, 4, 128],
            &[2, 1, 2, 4, 128],
            &[2, 1, 1, 1, 4, 128],
            &[3, 2, 1, 0, 0, 8],
            &[3, 2, 2, 0, 0, 8],
            &[3, 1, 1, 1, 0, 8],
            &[3, 2, 0, 1, 0, 8],
            &[3, 2, 1, 2, 0, 8],
            &[3, 2, 2, 1, 0, 7],
            &[3, 2, 1, 1, 0],
            &[3, 2, 1, 1, 0, 8, 0],
        ];
        for image in invalid {
            assert_eq!(Capability::decode(image), None);
        }
    }
}
