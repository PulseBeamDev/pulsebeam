//! Fabric WAN protection for one authenticated DTLS-SRTP key epoch.
//!
//! This does not select a carrier, authorize a route, qualify a path, or submit
//! to a socket. The association owner must retire all windows with the epoch.

use std::{collections::BTreeMap, num::NonZeroU32};

use pulsebeam_core::packet::RtcpCompound;

mod app;
mod capability;
mod feedback;
pub mod handoff;
mod index;
pub mod path;
pub mod session;
mod write;

use self::index::{BITMAP_WORDS, Position, SEQUENCE_HALF, SlotError, SpentSequence, window_half};
use super::{
    CryptoProvider, KeyingMaterial, ReplayLimits, RtpHeaderFacts, SrtpError, SrtpLayer,
    SrtpProfile, decrypt_rtp,
};

pub const MAX_DATAGRAM_BYTES: usize = pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES as usize;
const BOOTSTRAP_BYTES: usize = 1200;
const RTP_TAG_BYTES: usize = 16;
const RTCP_TRAILER_BYTES: usize = 20;

/// The top four SSRCs are reserved across both primary and repair namespaces.
pub const MAX_MEDIA_SSRC: u32 = u32::MAX - 4;

#[derive(Clone, Copy)]
struct Senders {
    control: NonZeroU32,
    reporter: NonZeroU32,
}

impl Senders {
    const CLIENT: Self = Self {
        control: NonZeroU32::MAX,
        reporter: NonZeroU32::new(u32::MAX - 1).unwrap(),
    };
    const SERVER: Self = Self {
        control: NonZeroU32::new(u32::MAX - 2).unwrap(),
        reporter: NonZeroU32::new(u32::MAX - 3).unwrap(),
    };

    fn check_header(self, bytes: &[u8]) -> Result<(), Error> {
        let [_, kind, _, _, a, b, c, d, ..] = bytes else {
            return Err(SrtpError::InvalidPacket.into());
        };
        let expected = match kind {
            204 => self.control,
            205 | 206 => self.reporter,
            _ => return Err(SrtpError::InvalidPacket.into()),
        };
        if u32::from_be_bytes([*a, *b, *c, *d]) != expected.get() {
            return Err(Error::Binding);
        }
        Ok(())
    }

    fn check_compound(self, plaintext: &[u8]) -> Result<(), Error> {
        let invalid = |_| SrtpError::InvalidPacket;
        for packet in RtcpCompound::parse(plaintext).map_err(invalid)? {
            let packet = packet.map_err(invalid)?;
            self.check_header(packet.as_bytes())?;
            if packet.packet_type() == 204 && packet.as_bytes().len() != plaintext.len() {
                return Err(Error::Binding);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Direction {
    Send,
    Receive,
}

/// Independent per-direction quotas. Retired SSRCs still count against the
/// epoch quota even though their bitmaps are released.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub active_windows: usize,
    pub epoch_windows: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    Binding,
    Exhausted,
    Protection(SrtpError),
}

impl From<SrtpError> for Error {
    fn from(value: SrtpError) -> Self {
        Self::Protection(value)
    }
}

struct SendRoute {
    ssrc: u32,
    spent: SpentSequence,
}

pub struct Protector {
    crypto: SrtpLayer,
    local: Senders,
    remote: Senders,
    send: Windows,
    receive: Windows,
    limits: Limits,
}

impl Protector {
    /// Consume the authenticated exporter output from the configured Fabric WAN
    /// association. Do not recreate the protector on a path change.
    pub fn from_dtls_exporter(
        exporter: pulsebeam_dtls::KeyingMaterial,
        profile: pulsebeam_dtls::SrtpProfile,
        role: pulsebeam_dtls::Role,
        limits: Limits,
    ) -> Result<Self, Error> {
        if profile != pulsebeam_dtls::SrtpProfile::AEAD_AES_256_GCM {
            return Err(SrtpError::UnsupportedProfile.into());
        }
        Self::new(
            &exporter,
            SrtpProfile::AEAD_AES_256_GCM,
            role == pulsebeam_dtls::Role::Client,
            &str0m::crypto::from_feature_flags(),
            limits,
        )
    }

    fn new(
        exporter: &[u8],
        profile: SrtpProfile,
        active: bool,
        provider: &CryptoProvider,
        limits: Limits,
    ) -> Result<Self, Error> {
        if profile != SrtpProfile::AEAD_AES_256_GCM {
            return Err(SrtpError::UnsupportedProfile.into());
        }
        if exporter.len() != profile.keying_material_len() {
            return Err(SrtpError::InvalidPacket.into());
        }
        if limits.active_windows == 0 || limits.active_windows > limits.epoch_windows {
            return Err(Error::Binding);
        }
        Ok(Self {
            local: if active {
                Senders::CLIENT
            } else {
                Senders::SERVER
            },
            remote: if active {
                Senders::SERVER
            } else {
                Senders::CLIENT
            },
            crypto: SrtpLayer::new(
                KeyingMaterial::new(exporter),
                profile,
                active,
                provider,
                ReplayLimits {
                    rtp_bytes: 0,
                    rtcp_bytes: 2 * super::RTCP_REPLAY_STATE_BYTES,
                },
                0,
            )?,
            send: Windows::default(),
            receive: Windows::default(),
            limits,
        })
    }

    pub fn install(
        &mut self,
        direction: Direction,
        ssrc: NonZeroU32,
        start: u64,
    ) -> Result<(), Error> {
        if ssrc.get() > MAX_MEDIA_SSRC {
            return Err(Error::Binding);
        }
        let limits = self.limits;
        self.windows(direction).install(ssrc, start, limits)
    }

    pub fn retire(&mut self, direction: Direction, ssrc: NonZeroU32) {
        self.windows(direction).retire(ssrc);
    }

    fn windows(&mut self, direction: Direction) -> &mut Windows {
        match direction {
            Direction::Send => &mut self.send,
            Direction::Receive => &mut self.receive,
        }
    }

    #[cfg(test)]
    fn seal_rtp(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        self.seal_rtp_with_route(plaintext).map(|(bytes, _)| bytes)
    }

    fn seal_rtp_with_route(&mut self, plaintext: &[u8]) -> Result<(Vec<u8>, SendRoute), Error> {
        let layout = self
            .crypto
            .rtp_layout(plaintext.len())?
            .check_limit(Some(MAX_DATAGRAM_BYTES))?;
        let header = rtp_header(plaintext, 0)?;
        let position = self.send.unused_position(header.ssrc, header.sequence)?;
        self.crypto.reserve_output(layout)?;
        // The nonce is spent when attempting AEAD, regardless of later handoff.
        let spent = position.commit();
        let output = self.crypto.seal_rtp(plaintext, u64::from(spent.get()))?;
        Ok((
            output,
            SendRoute {
                ssrc: header.ssrc,
                spent,
            },
        ))
    }

    #[cfg(test)]
    fn open_rtp(&mut self, sealed: &[u8]) -> Result<Vec<u8>, Error> {
        if sealed.len() > MAX_DATAGRAM_BYTES {
            return Err(SrtpError::OutputTooLarge.into());
        }
        self.open_parsed_rtp(sealed, &rtp_header(sealed, RTP_TAG_BYTES)?)
    }

    fn open_parsed_rtp(
        &mut self,
        sealed: &[u8],
        header: &RtpHeaderFacts<'_>,
    ) -> Result<Vec<u8>, Error> {
        self.receive
            .admit_receive(header.ssrc, header.sequence, || {
                decrypt_rtp(
                    &mut self.crypto.rx,
                    sealed,
                    header,
                    u64::from(header.sequence),
                )
            })
    }

    fn rtcp_limit(packet: &[u8]) -> usize {
        if matches!(packet, [0x82, 204, ..]) {
            MAX_DATAGRAM_BYTES
        } else {
            BOOTSTRAP_BYTES
        }
    }

    fn seal_rtcp(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        self.local.check_compound(plaintext)?;
        let layout = self
            .crypto
            .rtcp_layout(plaintext.len())?
            .check_limit(Some(Self::rtcp_limit(plaintext)))?;
        self.crypto.reserve_output(layout)?;
        Ok(self.crypto.seal_rtcp(plaintext)?)
    }

    fn open_rtcp(&mut self, sealed: &[u8]) -> Result<(Vec<u8>, u32), Error> {
        if sealed.len() > Self::rtcp_limit(sealed) {
            return Err(SrtpError::OutputTooLarge.into());
        }
        if sealed.len() < 8 + RTCP_TRAILER_BYTES {
            return Err(SrtpError::InvalidPacket.into());
        }
        let (_, index) = sealed.split_last_chunk().ok_or(SrtpError::InvalidPacket)?;
        let index = u32::from_be_bytes(*index);
        if index & 0x8000_0000 == 0 {
            return Err(SrtpError::InvalidPacket.into());
        }
        // Reject unknown cleartext senders before they can claim replay storage.
        self.remote.check_header(sealed)?;
        let plaintext = self.crypto.unprotect_rtcp(sealed)?;
        self.remote.check_compound(&plaintext)?;
        Ok((plaintext, index & 0x7fff_ffff))
    }
}

#[derive(Default)]
struct Windows {
    entries: BTreeMap<u32, Option<Window>>,
    active: usize,
}

struct Window {
    upper: bool,
    used: Box<[u64; BITMAP_WORDS]>,
}

impl Windows {
    fn install(&mut self, ssrc: NonZeroU32, start: u64, limits: Limits) -> Result<(), Error> {
        let upper = window_half(start).ok_or(Error::Binding)?;
        if self.entries.contains_key(&ssrc.get()) {
            return Err(Error::Binding);
        }
        if self.active >= limits.active_windows || self.entries.len() >= limits.epoch_windows {
            return Err(Error::Exhausted);
        }
        self.entries.insert(
            ssrc.get(),
            Some(Window {
                upper,
                used: Box::new([0; BITMAP_WORDS]),
            }),
        );
        self.active = self.active.saturating_add(1);
        Ok(())
    }

    fn retire(&mut self, ssrc: NonZeroU32) {
        if self
            .entries
            .get_mut(&ssrc.get())
            .and_then(Option::take)
            .is_some()
        {
            self.active = self.active.saturating_sub(1);
        }
    }

    fn admit_receive<T>(
        &mut self,
        ssrc: u32,
        sequence: u16,
        authenticate: impl FnOnce() -> Result<T, SrtpError>,
    ) -> Result<T, Error> {
        let position = self.unused_position(ssrc, sequence)?;
        let result = authenticate()?;
        position.commit();
        Ok(result)
    }

    fn unused_position(&mut self, ssrc: u32, sequence: u16) -> Result<Position<'_>, Error> {
        let window = self
            .entries
            .get_mut(&ssrc)
            .and_then(Option::as_mut)
            .ok_or(Error::Binding)?;
        Position::unused(window.upper, sequence, &mut window.used).map_err(|error| match error {
            SlotError::WrongHalf => Error::Binding,
            SlotError::Used => SrtpError::Replay.into(),
        })
    }
}

fn rtp_header(packet: &[u8], trailer: usize) -> Result<RtpHeaderFacts<'_>, SrtpError> {
    let body_len = packet
        .len()
        .checked_sub(trailer)
        .ok_or(SrtpError::InvalidPacket)?;
    let body = packet.get(..body_len).ok_or(SrtpError::InvalidPacket)?;
    if !matches!(body.first(), Some(0x80 | 0x90)) {
        return Err(SrtpError::InvalidPacket);
    }
    RtpHeaderFacts::parse(body).map_err(|_| SrtpError::InvalidPacket)
}

#[cfg(test)]
mod tests;
