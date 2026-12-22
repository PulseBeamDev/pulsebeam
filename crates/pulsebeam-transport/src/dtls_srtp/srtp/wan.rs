//! Fabric WAN protection for one authenticated DTLS-SRTP key epoch.
//!
//! This does not select a carrier, authorize a route, qualify a path, or submit
//! to a socket. The association owner must retire all windows with the epoch.

use std::{collections::BTreeMap, num::NonZeroU32};

use pulsebeam_core::packet::RtcpCompound;

mod app;
mod capability;
pub mod fabric;
mod feedback;
pub mod handoff;
mod index;
pub mod path;
pub mod session;
mod write;

use self::index::Counter;
use super::{
    CryptoProvider, KeyingMaterial, ReplayLimits, RtpHeaderFacts, SrtpError, SrtpLayer,
    SrtpProfile, decrypt_rtp,
};
use pulsebeam_core::{rtp_serial::extend_u16, rtp_window::Receipts};

pub use pulsebeam_core::fabric::canonical::Budget as PacketBudget;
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
    pub packet_budget: PacketBudget,
    pub active_bindings: usize,
    pub epoch_bindings: usize,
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
    spent: Option<u64>,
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
        if limits.active_bindings == 0 || limits.active_bindings > limits.epoch_bindings {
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

    pub fn install(&mut self, direction: Direction, ssrc: NonZeroU32) -> Result<(), Error> {
        if ssrc.get() > MAX_MEDIA_SSRC {
            return Err(Error::Binding);
        }
        let limits = self.limits;
        self.windows(direction).install(ssrc, direction, limits)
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

    fn seal_rtp(&mut self, plaintext: &mut [u8]) -> Result<(Vec<u8>, u64), Error> {
        let layout = self
            .crypto
            .rtp_layout(plaintext.len())?
            .check_limit(Some(self.limits.packet_budget.bytes()))?;
        let ssrc = rtp_header(plaintext, 0)?.ssrc;
        let Some(Stream::Send { counter, .. }) = self.send.active_mut(ssrc) else {
            return Err(Error::Binding);
        };
        self.crypto.reserve_output(layout)?;
        // Spend before AEAD, even if protection or local submission fails.
        let index = counter.spend().ok_or(Error::Exhausted)?;
        let [.., hi, lo] = index.to_be_bytes();
        plaintext
            .get_mut(2..4)
            .ok_or(Error::Binding)?
            .copy_from_slice(&[hi, lo]);
        Ok((self.crypto.seal_rtp(plaintext, index)?, index))
    }

    #[cfg(test)]
    fn open_rtp(&mut self, sealed: &[u8]) -> Result<Vec<u8>, Error> {
        if sealed.len() > self.limits.packet_budget.bytes() {
            return Err(SrtpError::OutputTooLarge.into());
        }
        self.open_parsed_rtp(sealed, &rtp_header(sealed, RTP_TAG_BYTES)?)
            .map(|(_, clear)| clear)
    }

    fn open_parsed_rtp(
        &mut self,
        sealed: &[u8],
        header: &RtpHeaderFacts<'_>,
    ) -> Result<(u64, Vec<u8>), Error> {
        self.receive
            .admit_receive(header.ssrc, header.sequence, |index| {
                decrypt_rtp(&mut self.crypto.rx, sealed, header, index)
            })
    }

    fn rtcp_limit(&self, packet: &[u8]) -> usize {
        if matches!(packet, [0x82, 204, ..]) {
            self.limits.packet_budget.bytes()
        } else {
            BOOTSTRAP_BYTES.min(self.limits.packet_budget.bytes())
        }
    }

    fn seal_rtcp(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        self.local.check_compound(plaintext)?;
        let layout = self
            .crypto
            .rtcp_layout(plaintext.len())?
            .check_limit(Some(self.rtcp_limit(plaintext)))?;
        self.crypto.reserve_output(layout)?;
        Ok(self.crypto.seal_rtcp(plaintext)?)
    }

    fn open_rtcp(&mut self, sealed: &[u8]) -> Result<(Vec<u8>, u32), Error> {
        if sealed.len() > self.rtcp_limit(sealed) {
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
    entries: BTreeMap<u32, Option<Stream>>,
    active: usize,
}

enum Stream {
    Send {
        first: u64,
        anchor: u64,
        counter: Counter,
    },
    Receive(Box<Receipts<64>>),
}

impl Windows {
    fn install(
        &mut self,
        ssrc: NonZeroU32,
        direction: Direction,
        limits: Limits,
    ) -> Result<(), Error> {
        if self.entries.contains_key(&ssrc.get()) {
            return Err(Error::Binding);
        }
        if self.active >= limits.active_bindings || self.entries.len() >= limits.epoch_bindings {
            return Err(Error::Exhausted);
        }
        let stream = match direction {
            Direction::Send => {
                let mut random = [0; 2];
                getrandom::fill(&mut random).map_err(|_| Error::Exhausted)?;
                let counter = Counter::new(u16::from_be_bytes(random));
                let first = counter.peek().ok_or(Error::Exhausted)?;
                Stream::Send {
                    first,
                    anchor: first,
                    counter,
                }
            }
            Direction::Receive => Stream::Receive(Box::default()),
        };
        self.entries.insert(ssrc.get(), Some(stream));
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

    fn active_mut(&mut self, ssrc: u32) -> Option<&mut Stream> {
        self.entries.get_mut(&ssrc)?.as_mut()
    }

    fn next(&self, ssrc: u32) -> Option<u64> {
        let Stream::Send { counter, .. } = self.entries.get(&ssrc)?.as_ref()? else {
            return None;
        };
        counter.peek()
    }

    fn sent_index(&self, ssrc: u32, sequence: u16) -> Option<u64> {
        let Stream::Send { counter, first, .. } = self.entries.get(&ssrc)?.as_ref()? else {
            return None;
        };
        let highest = counter.peek().unwrap_or(1 << 48).checked_sub(1)?;
        let index = extend_u16(sequence, highest).ok()?;
        (*first..=highest).contains(&index).then_some(index)
    }

    fn received_index(&self, ssrc: u32, sequence: u16) -> Option<u64> {
        let Stream::Receive(seen) = self.entries.get(&ssrc)?.as_ref()? else {
            return None;
        };
        let index = match seen.highest() {
            Some(high) => extend_u16(sequence, high).ok()?,
            None => u64::from(sequence),
        };
        (index < 1 << 48).then_some(index)
    }

    fn admit_receive<T>(
        &mut self,
        ssrc: u32,
        sequence: u16,
        authenticate: impl FnOnce(u64) -> Result<T, SrtpError>,
    ) -> Result<(u64, T), Error> {
        let index = self.received_index(ssrc, sequence).ok_or(Error::Binding)?;
        let Some(Stream::Receive(seen)) = self.active_mut(ssrc) else {
            return Err(Error::Binding);
        };
        seen.check(index).map_err(|_| SrtpError::Replay)?;
        let result = authenticate(index)?;
        if !seen.record(index) {
            return Err(SrtpError::Replay.into());
        }
        Ok((index, result))
    }

    #[cfg(test)]
    fn seed(&mut self, ssrc: NonZeroU32, index: u64) {
        let Some(Stream::Send {
            counter,
            first,
            anchor,
        }) = self.active_mut(ssrc.get())
        else {
            panic!("not installed")
        };
        *first = index;
        *anchor = index;
        *counter = Counter::at(index);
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
