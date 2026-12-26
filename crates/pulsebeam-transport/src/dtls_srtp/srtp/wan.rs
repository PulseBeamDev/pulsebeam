//! Fabric SRTP state belongs to exactly one authenticated TLS session.

use std::{collections::BTreeMap, num::NonZeroU32};

pub mod fabric;
mod index;

use self::index::Counter;
use super::{
    KeyingMaterial, ReplayLimits, RtpHeaderFacts, SrtpError, SrtpLayer, SrtpProfile, decrypt_rtp,
};
use pulsebeam_core::{rtp_serial::extend_u16, rtp_window::Receipts};

pub use pulsebeam_core::fabric::canonical::Budget as PacketBudget;
pub const MAX_DATAGRAM_BYTES: usize = pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES as usize;
const RTP_TAG_BYTES: usize = 16;
const RTCP_TRAILER_BYTES: usize = 20;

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

    #[cfg(test)]
    fn next(&self, ssrc: u32) -> Option<u64> {
        let Stream::Send { counter, .. } = self.entries.get(&ssrc)?.as_ref()? else {
            return None;
        };
        counter.peek()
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
