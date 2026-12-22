//! One Fabric v0 UDP association keyed by a completed neighbor handshake.

use super::super::{MAX_SRTP_INDEX, RTCP_REPLAY_STATE_BYTES, srtcp_tx::MAX_SRTCP_PACKETS};
use super::{
    Direction, Error, KeyingMaterial, Limits, MAX_DATAGRAM_BYTES, RTCP_TRAILER_BYTES,
    RTP_TAG_BYTES, ReplayLimits, SrtpError, SrtpLayer, SrtpProfile, Stream, Windows, decrypt_rtp,
    rtp_header,
};
use pulsebeam_core::fabric::{
    Profile,
    canonical::{Binding, Original, Transmission},
};
use std::{collections::BTreeMap, net::SocketAddr, num::NonZeroU32};

mod breaker;
mod collection;
pub use breaker::Trip;
mod congestion;
pub use congestion::{Egress, Pressure};
mod correlation;
mod history;
mod picture;
pub use history::Observation;
pub use picture::{Need, Picture};
mod reports;
mod schedule;
mod statistics;
pub use collection::Reporting;
pub use correlation::{Control, Feedback};
pub use pulsebeam_feedback::Ecn;
pub use reports::Batch;
use reports::Metrics;
use statistics::{Receiver, Sender};
use std::time::Instant;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

impl Role {
    pub const fn reporter(self) -> u32 {
        match self {
            Self::Client => 1,
            Self::Server => 0x8000_0001,
        }
    }
    fn opposite(self) -> Self {
        match self {
            Self::Client => Self::Server,
            Self::Server => Self::Client,
        }
    }
    pub fn owns(self, ssrc: u32) -> bool {
        (ssrc & 0x7fff_ffff) > 1 && (ssrc >> 31) == (self.reporter() >> 31)
    }
}

pub struct Association {
    schedule: schedule::Schedule,
    history: history::History,
    pictures: picture::Pictures,
    collection: collection::Collection,
    role: Role,
    peer: SocketAddr,
    limits: Limits,
    crypto: SrtpLayer,
    send: Windows,
    receive: Windows,
    sent: u64,
    received: u64,
    received_reports: u32,
    last_snapshot: Option<u32>,
    cname: [u8; 16],
    source_exhausted: bool,
    bindings: BTreeMap<u32, Binding>,
    senders: BTreeMap<u32, Sender>,
    stops: BTreeMap<u32, (Trip, std::time::Duration)>,
    receivers: BTreeMap<u32, Receiver>,
}

#[derive(Debug)]
pub struct Datagram {
    pub bytes: Vec<u8>,
    pub index: u64,
}

impl Association {
    /// `exporter` is the 56-byte regular TLS exporter in client/server order.
    pub fn new(
        exporter: &[u8; 56],
        role: Role,
        peer: SocketAddr,
        limits: Limits,
        activated: Instant,
        reporting: Reporting,
    ) -> Result<Self, Error> {
        if limits.active_bindings == 0
            || limits.active_bindings > limits.epoch_bindings
            || peer.port() == 0
            || peer.ip().is_unspecified()
        {
            return Err(Error::Binding);
        }
        let rtcp_bytes = limits
            .active_bindings
            .checked_add(1)
            .and_then(|n| n.checked_mul(RTCP_REPLAY_STATE_BYTES))
            .ok_or(Error::Exhausted)?;
        let crypto = SrtpLayer::new(
            KeyingMaterial::new(exporter),
            SrtpProfile::AEAD_AES_128_GCM,
            role == Role::Client,
            &str0m::crypto::from_feature_flags(),
            ReplayLimits {
                rtp_bytes: 0,
                rtcp_bytes,
            },
            0,
        )?;
        let mut cname = [0; 16];
        getrandom::fill(&mut cname).map_err(|_| Error::Exhausted)?;
        // Opaque printable CNAME, independent of the membership and certificate identities.
        for byte in &mut cname {
            *byte = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
                .get(usize::from(*byte & 63))
                .copied()
                .ok_or(Error::Exhausted)?;
        }
        Ok(Self {
            schedule: schedule::Schedule::new(
                activated,
                reporting.session_bps,
                role.reporter(),
                peer.is_ipv6(),
            )?,
            pictures: picture::Pictures::default(),
            history: history::History::new(reporting, limits.packet_budget, peer.is_ipv6()),
            collection: collection::Collection::new(activated, reporting),
            cname,
            role,
            peer,
            limits,
            crypto,
            send: Windows::default(),
            receive: Windows::default(),
            sent: 0,
            received: 0,
            received_reports: 0,
            last_snapshot: None,
            source_exhausted: false,
            bindings: BTreeMap::new(),
            senders: BTreeMap::new(),
            stops: BTreeMap::new(),
            receivers: BTreeMap::new(),
        })
    }

    pub fn peer(&self) -> SocketAddr {
        self.peer
    }
    pub fn reporter(&self) -> u32 {
        self.role.reporter()
    }

    /// Reserve the receive mapping before the caller can advertise Demand.
    pub fn allocate(
        &mut self,
        now: Instant,
        profile: Profile,
        repair: bool,
    ) -> Result<Binding, Error> {
        let primary = self.unused_ssrc(None)?;
        let binding = Binding {
            profile,
            primary,
            repair: repair
                .then(|| self.unused_ssrc(Some(primary)))
                .transpose()?,
        };
        self.install(now, Direction::Receive, binding)?;
        Ok(binding)
    }

    fn unused_ssrc(&self, exclude: Option<u32>) -> Result<u32, Error> {
        let partition = self.role.reporter() & 0x8000_0000;
        // Bound rejection sampling even if the association is near exhaustion.
        for _ in 0..32 {
            let random = getrandom::u32().map_err(|_| Error::Exhausted)?;
            let candidate = partition | (random & 0x7fff_ffff);
            if self.role.owns(candidate)
                && Some(candidate) != exclude
                && !self.receive.entries.contains_key(&candidate)
            {
                return Ok(candidate);
            }
        }
        Err(Error::Exhausted)
    }

    /// The child chooses both SSRCs. Install the whole pair or neither.
    pub fn install(
        &mut self,
        now: Instant,
        direction: Direction,
        binding: Binding,
    ) -> Result<(), Error> {
        if self.exhausted() {
            return Err(Error::Exhausted);
        }
        let (owner, windows) = match direction {
            Direction::Receive => (self.role, &mut self.receive),
            Direction::Send => (self.role.opposite(), &mut self.send),
        };
        if !owner.owns(binding.primary)
            || binding
                .repair
                .is_some_and(|r| !owner.owns(r) || r == binding.primary)
            || binding.profile.payload_types().is_err()
        {
            return Err(Error::Binding);
        }
        let primary = NonZeroU32::new(binding.primary).ok_or(Error::Binding)?;
        // A fresh association can reclaim retired slots, never active capacity.
        // Reject reuse before considering renewal, including the second SSRC.
        if [Some(binding.primary), binding.repair]
            .into_iter()
            .flatten()
            .any(|id| windows.entries.contains_key(&id))
        {
            return Err(Error::Binding);
        }
        let needed = 1_usize.saturating_add(usize::from(binding.repair.is_some()));
        if windows.active.saturating_add(needed) > self.limits.active_bindings {
            return Err(Error::Exhausted);
        }
        if windows.entries.len().saturating_add(needed) > self.limits.epoch_bindings {
            self.source_exhausted = true;
            return Err(Error::Exhausted);
        }
        let pending = if direction == Direction::Receive {
            let policy = self.collection.policy;
            let primary =
                collection::Source::new(policy, binding.primary, binding.repair.is_some())?;
            let repair = binding
                .repair
                .map(|id| collection::Source::new(policy, id, false))
                .transpose()?;
            Some((primary, repair))
        } else {
            None
        };
        windows.install(primary, direction, self.limits)?;
        if let Some(repair) = binding.repair.and_then(NonZeroU32::new)
            && let Err(error) = windows.install(repair, direction, self.limits)
        {
            windows.entries.remove(&binding.primary);
            windows.active = windows.active.saturating_sub(1);
            return Err(error);
        }
        for id in [Some(binding.primary), binding.repair]
            .into_iter()
            .flatten()
        {
            self.receivers
                .insert(id, Receiver::new(binding.profile.clock_rate()));
            if let Err(error) = self.schedule.add(now, id, direction) {
                self.source_exhausted = true;
                return Err(error);
            }
        }
        if let Some((primary, repair)) = pending {
            self.collection.sources.insert(binding.primary, primary);
            if let Some((id, source)) = binding.repair.zip(repair) {
                self.collection.sources.insert(id, source);
            }
        }
        self.bindings.insert(binding.primary, binding);
        Ok(())
    }

    pub fn retire(&mut self, now: Instant, primary: u32) {
        let Some(binding) = self.bindings.remove(&primary) else {
            return;
        };
        self.pictures.retire(primary);
        let direction = if self.role.owns(primary) {
            Direction::Receive
        } else {
            Direction::Send
        };
        for id in [Some(binding.primary), binding.repair]
            .into_iter()
            .flatten()
        {
            let Some(ssrc) = NonZeroU32::new(id) else {
                continue;
            };
            self.schedule.retire(now, id);
            self.receivers.remove(&id);
            match direction {
                Direction::Receive => {
                    self.collection.sources.remove(&id);
                    self.receive.retire(ssrc);
                    self.crypto.receive.rtcp_rx_last.remove(&id);
                }
                Direction::Send => {
                    for stats in self.receivers.values_mut() {
                        stats.forget(id);
                    }
                    self.history.retire(id);
                    self.senders.remove(&id);
                    self.stops.remove(&id);
                    self.send.retire(ssrc);
                }
            }
        }
    }

    pub fn exhausted(&self) -> bool {
        self.source_exhausted
            || self.sent >= MAX_SRTP_INDEX
            || self.received >= MAX_SRTP_INDEX
            || self.received_reports >= MAX_SRTCP_PACKETS
            || self.crypto.tx_rtcp_packets >= MAX_SRTCP_PACKETS
    }

    fn seal_rtp(
        &mut self,
        now: Instant,
        primary: u32,
        packet: Original<'_>,
        osn: Option<u16>,
    ) -> Result<Datagram, Error> {
        if self.exhausted() {
            return Err(Error::Exhausted);
        }
        let binding = self.bindings.get(&primary).ok_or(Error::Binding)?;
        let id = if osn.is_some() {
            binding.repair.ok_or(Error::Binding)?
        } else {
            binding.primary
        };
        let Some(Stream::Send {
            counter, anchor, ..
        }) = self.send.active_mut(id)
        else {
            return Err(Error::Binding);
        };
        let index = counter.peek().ok_or(Error::Exhausted)?;
        if index
            .checked_sub(*anchor)
            .is_none_or(|delta| delta >= 1 << 32)
        {
            self.source_exhausted = true;
            return Err(Error::Exhausted);
        }
        let [.., hi, lo] = index.to_be_bytes();
        let tx = Transmission {
            sequence: u16::from_be_bytes([hi, lo]),
            osn,
        };
        let mut buffer = [0; MAX_DATAGRAM_BYTES];
        let size = binding
            .write(self.limits.packet_budget, packet, tx, &mut buffer)
            .map_err(|error| match error {
                pulsebeam_core::fabric::WireError::Oversize => SrtpError::OutputTooLarge,
                _ => SrtpError::InvalidPacket,
            })?;
        let clear = buffer.get(..size).ok_or(SrtpError::InvalidPacket)?;
        let layout = self
            .crypto
            .rtp_layout(size)?
            .check_limit(Some(self.limits.packet_budget.bytes()))?;
        self.crypto.reserve_output(layout)?;
        // Neither an AEAD failure nor a later socket refusal refunds these positions.
        let index = counter.spend().ok_or(Error::Exhausted)?;
        self.source_exhausted = counter.peek().is_none();
        self.sent = self.sent.checked_add(1).ok_or(Error::Exhausted)?;
        let bytes = self.crypto.seal_rtp(clear, index)?;
        let cacheable = osn.is_none()
            && binding.repair.is_some()
            && self
                .limits
                .packet_budget
                .protected_len(packet.dd, packet.payload.len(), true)
                .is_ok();
        self.history
            .record(now, (id, index), bytes.len(), cacheable.then_some(clear));
        self.schedule.rtp(now, id);
        self.receivers
            .get_mut(&id)
            .ok_or(Error::Binding)?
            .record(now, index, packet.timestamp);
        let octets = u32::try_from(packet.payload.len())
            .map_err(|_| Error::Binding)?
            .saturating_add(if osn.is_some() { 2 } else { 0 });
        let sender = self.senders.entry(id).or_insert_with(|| {
            Sender::new(
                now,
                packet.timestamp,
                packet.profile.clock_rate(),
                self.schedule.breaker_intervals(false),
            )
        });
        sender.record(octets);
        sender.breaker.sent(now, index, packet, bytes.len());
        Ok(Datagram { index, bytes })
    }

    fn check_source(&self, from: SocketAddr, bytes: &[u8]) -> Result<(), Error> {
        if self.exhausted() {
            return Err(Error::Exhausted);
        }
        if from != self.peer {
            return Err(Error::Binding);
        }
        if bytes.len() > self.limits.packet_budget.bytes() {
            return Err(SrtpError::OutputTooLarge.into());
        }
        Ok(())
    }

    pub fn open_rtp(
        &mut self,
        now: Instant,
        from: SocketAddr,
        sealed: &[u8],
    ) -> Result<Datagram, Error> {
        self.open_rtp_with_ecn(now, from, sealed, None)
    }

    pub fn open_rtp_with_ecn(
        &mut self,
        now: Instant,
        from: SocketAddr,
        sealed: &[u8],
        ecn: Option<Ecn>,
    ) -> Result<Datagram, Error> {
        self.check_source(from, sealed)?;
        let header = rtp_header(sealed, RTP_TAG_BYTES)?;
        let previous = self.highest(header.ssrc);
        let (index, bytes) = self
            .receive
            .admit_receive(header.ssrc, header.sequence, |index| {
                decrypt_rtp(&mut self.crypto.rx, sealed, &header, index)
            })?;
        self.receivers
            .get_mut(&header.ssrc)
            .ok_or(Error::Binding)?
            .record(now, index, header.timestamp);
        self.received = self.received.checked_add(1).ok_or(Error::Exhausted)?;
        self.collection
            .observe(now, header.ssrc, index, previous, ecn)?;
        self.schedule.rtp(now, header.ssrc);
        self.source_exhausted = index == MAX_SRTP_INDEX - 1;
        Ok(Datagram { index, bytes })
    }

    // A regular SR uses its transmitting SSRC. Paired feedback and idle
    // compounds use the permanent reporter. Check before replay allocation.
    fn check_report(&self, direction: Direction, bytes: &[u8]) -> Result<(), Error> {
        let [_, kind, _, _, a, b, c, d, ..] = bytes else {
            return Err(SrtpError::InvalidPacket.into());
        };
        let id = u32::from_be_bytes([*a, *b, *c, *d]);
        let (sender, windows) = match direction {
            Direction::Send => (self.role, &self.send),
            Direction::Receive => (self.role.opposite(), &self.receive),
        };
        match kind {
            201 if id == sender.reporter() => Ok(()),
            200 | 201 if matches!(windows.entries.get(&id), Some(Some(_))) => Ok(()),
            _ => Err(Error::Binding),
        }
    }

    fn seal_rtcp(&mut self, compound: &[u8]) -> Result<Datagram, Error> {
        if self.exhausted() {
            return Err(Error::Exhausted);
        }
        self.check_report(Direction::Send, compound)?;
        let layout = self
            .crypto
            .rtcp_layout(compound.len())?
            .check_limit(Some(self.limits.packet_budget.bytes()))?;
        self.crypto.reserve_output(layout)?;
        let index = u64::from(self.crypto.tx_rtcp_packets);
        let bytes = self.crypto.seal_rtcp(compound)?;
        self.schedule.observe(bytes.len());
        Ok(Datagram { index, bytes })
    }

    pub fn open_rtcp(
        &mut self,
        now: Instant,
        from: SocketAddr,
        sealed: &[u8],
    ) -> Result<Control, Error> {
        self.check_source(from, sealed)?;
        if sealed.len() < 8 + RTCP_TRAILER_BYTES {
            return Err(SrtpError::InvalidPacket.into());
        }
        self.check_report(Direction::Receive, sealed)?;
        let (_, trailer) = sealed
            .split_last_chunk::<4>()
            .ok_or(SrtpError::InvalidPacket)?;
        let index = u32::from_be_bytes(*trailer);
        if index & 0x8000_0000 == 0 {
            return Err(SrtpError::InvalidPacket.into());
        }
        let bytes = self.crypto.unprotect_rtcp(sealed)?;
        self.received_reports = self
            .received_reports
            .checked_add(1)
            .ok_or(Error::Exhausted)?;
        self.source_exhausted = index == u32::MAX;
        let index = index & 0x7fff_ffff;
        let report = self.correlate(now, index, bytes)?;
        self.schedule.observe(sealed.len());
        Ok(report)
    }
}
