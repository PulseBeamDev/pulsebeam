//! The endpoint byte-record profile over ordinary RTP. The transport resolves
//! the authenticated, installed lifetime and normalizes negotiated RTX before
//! feeding a primary packet to this stage.

use std::{num::NonZeroUsize, ops::Range, time::Duration};

use pulsebeam_core::rtp_wire::{BareRtp, BareRtpError, RTP_HEADER_BYTES, RtpHeader};

use crate::{
    TopicMode,
    byte_record::{self, Assembler, Assembly, Fragment, Fragments},
    jitter::{self, Buffer, ClockWentBackwards, Input, Limits, Output, Push},
};

/// Exact primary SSRC and payload type, with the effective RTP payload ceiling.
#[derive(Clone, Copy)]
pub struct ByteStream(BareRtp);

impl ByteStream {
    /// Construct from the plaintext datagram budget of a bare RTP carrier.
    pub fn new(ssrc: u32, payload_type: u8, plaintext_bytes: u16) -> Option<Self> {
        Self::from_rtp(BareRtp::new(ssrc, payload_type, plaintext_bytes)?)
    }

    pub fn from_rtp(wire: BareRtp) -> Option<Self> {
        (wire.payload_budget() > byte_record::HEADER_BYTES).then_some(Self(wire))
    }

    /// Construct from an installed primary's effective payload budget, after
    /// the carrier accounts for RTP headers, extensions, protection and RTX.
    /// The budget includes the byte-record fragment header.
    pub fn from_payload_budget(ssrc: u32, payload_type: u8, payload_bytes: usize) -> Option<Self> {
        let bare_bytes = u16::try_from(payload_bytes.checked_add(RTP_HEADER_BYTES)?).ok()?;
        Self::new(ssrc, payload_type, bare_bytes)
    }

    pub fn payload_budget(self) -> usize {
        self.0.payload_budget()
    }

    pub fn fragments(self, record: u64, bytes: &[u8]) -> Option<Fragments<'_>> {
        Fragments::new(record, bytes, self.payload_budget())
    }

    /// The pacing owner supplies the primary sequence and a single sampling
    /// timestamp shared by every fragment of this record.
    pub fn encode(
        self,
        sequence: u16,
        timestamp: u32,
        fragment: &Fragment<'_>,
        payload: &mut [u8],
        packet: &mut Vec<u8>,
    ) -> bool {
        let capacity = self.0.payload_budget().min(payload.len());
        let Some(payload) = payload
            .get_mut(..capacity)
            .and_then(|buffer| fragment.write(buffer).and_then(|len| buffer.get(..len)))
        else {
            return false;
        };
        self.0
            .write(sequence, timestamp, fragment.marker(), payload, packet)
    }
}

/// Packetizes one admitted record at a time. The carrier owns pacing and
/// supplies the first RTP sequence and each record's sampling time/deadline.
pub struct Sender {
    stream: ByteStream,
    sequence: Option<u64>,
    next_record: Option<u64>,
    record: Option<Outgoing>,
    scratch: Vec<u8>,
}

struct Outgoing {
    id: u64,
    timestamp: u32,
    bytes: Vec<u8>,
    offset: usize,
    expires: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendRefused {
    TooLarge,
    Busy,
    Exhausted,
}

/// One primary packet ready for the carrier to write. Its sequence is not
/// truncated to the 16-bit RTP wire field.
pub struct SendPacket<'a> {
    pub sequence: u64,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: &'a [u8],
}

impl Sender {
    pub fn new(stream: ByteStream, sequence: u16) -> Self {
        Self::new_extended(stream, u64::from(sequence))
    }

    pub fn new_extended(stream: ByteStream, sequence: u64) -> Self {
        Self {
            stream,
            sequence: Some(sequence),
            next_record: Some(0),
            record: None,
            scratch: vec![0; stream.payload_budget()],
        }
    }

    pub fn enqueue(
        &mut self,
        bytes: Vec<u8>,
        sampled_at: Duration,
        expires: Duration,
    ) -> Result<(), SendRefused> {
        self.expire(sampled_at);
        if bytes.len() > byte_record::MAX_BYTES {
            return Err(SendRefused::TooLarge);
        }
        if self.record.is_some() {
            return Err(SendRefused::Busy);
        }
        let id = self.next_record.ok_or(SendRefused::Exhausted)?;
        let sequence = self.sequence.ok_or(SendRefused::Exhausted)?;
        let fragment_bytes = self
            .stream
            .payload_budget()
            .saturating_sub(byte_record::HEADER_BYTES);
        let additional = bytes.len().div_ceil(fragment_bytes).saturating_sub(1);
        let additional = u64::try_from(additional).map_err(|_| SendRefused::Exhausted)?;
        sequence
            .checked_add(additional)
            .ok_or(SendRefused::Exhausted)?;
        self.next_record = id.checked_add(1);
        // 90 kHz RTP sampling time, modulo the wire timestamp space.
        let ticks = sampled_at.as_nanos().saturating_mul(9) / 100_000;
        let timestamp = u32::try_from(ticks & u128::from(u32::MAX)).unwrap_or_default();
        self.record = Some(Outgoing {
            id,
            timestamp,
            bytes,
            offset: 0,
            expires,
        });
        Ok(())
    }

    /// Bare RTP projection for the browser carrier.
    pub fn next_packet(&mut self, now: Duration) -> Option<Vec<u8>> {
        let wire = self.stream.0;
        let output = self.next_payload(now)?;
        let sequence = u16::try_from(output.sequence & u64::from(u16::MAX)).ok()?;
        let mut packet = Vec::with_capacity(wire.wire_budget());
        wire.write(
            sequence,
            output.timestamp,
            output.marker,
            output.payload,
            &mut packet,
        )
        .then_some(packet)
    }

    /// Consume one paced fragment without serializing an RTP header. The
    /// payload is borrowed from sender scratch until the next mutable call.
    pub fn next_payload(&mut self, now: Duration) -> Option<SendPacket<'_>> {
        self.expire(now);
        let sequence = self.sequence?;
        let record = self.record.as_mut()?;
        let fragment = self
            .stream
            .fragments(record.id, &record.bytes)?
            .at(record.offset)?;
        let len = fragment.write(&mut self.scratch)?;
        let payload = self.scratch.get(..len)?;
        let timestamp = record.timestamp;
        let marker = fragment.marker();
        self.sequence = sequence.checked_add(1);
        if marker {
            self.record = None;
        } else {
            record.offset = fragment.end();
        }
        Some(SendPacket {
            sequence,
            timestamp,
            marker,
            payload,
        })
    }

    pub fn deadline(&self) -> Option<Duration> {
        self.record.as_ref().map(|record| record.expires)
    }

    pub fn expire(&mut self, now: Duration) {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.discard();
        }
    }

    pub fn discard(&mut self) {
        self.record = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Wire,
    Binding,
    Ordering(jitter::Rejected),
}

pub enum Step {
    Pending,
    Packet(Assembly),
    Gap(Range<u64>),
    /// A proven but incomplete byte record has expired, not an inferred RTP tail gap.
    RecordExpired(u64),
}

struct OrderedFragment {
    marker: bool,
    payload: Box<[u8]>,
}

/// One bounded reorder window and assembly per installed receive lifetime.
/// Application policy decides how to surface incomplete-record and gap events.
pub struct Receiver {
    stream: ByteStream,
    order: Buffer<(), OrderedFragment>,
    assembly: Assembler,
    assembly_lifetime: Option<Duration>,
    assembly_deadline: Option<Duration>,
}

impl Receiver {
    pub fn new(
        stream: ByteStream,
        delay: Duration,
        reorder: u16,
        packets: usize,
        bytes: usize,
    ) -> Option<Self> {
        Some(Self {
            stream,
            order: Buffer::new((), Limits::for_rtp(delay, reorder, packets, bytes)?),
            assembly: Assembler::default(),
            assembly_lifetime: None,
            assembly_deadline: None,
        })
    }

    pub fn with_assembly_lifetime(mut self, lifetime: Duration) -> Self {
        self.assembly_lifetime = Some(lifetime);
        self
    }

    pub fn push(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
    ) -> Result<(), Refused> {
        self.push_packet(now, arrived_at, primary, TopicMode::Ordered)
    }

    pub fn push_latest(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
    ) -> Result<(), Refused> {
        self.push_packet(now, arrived_at, primary, TopicMode::Latest)
    }

    fn push_packet(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
        mode: TopicMode,
    ) -> Result<(), Refused> {
        let packet = self.stream.0.parse(primary).map_err(|error| match error {
            BareRtpError::Wire => Refused::Wire,
            BareRtpError::Scope => Refused::Binding,
        })?;
        let position = match self.order.next_position() {
            Some(next) => pulsebeam_core::rtp_serial::extend_u16(packet.sequence(), next)
                .map_err(|error| Refused::Ordering(jitter::Rejected::Sequence(error)))?,
            None => {
                // A cold suffix can precede the prefix on the wire across a wrap.
                let suffix = Fragment::read(packet.marker(), packet.payload())
                    .is_some_and(|fragment| !fragment.starts_record());
                u64::from(packet.sequence()) | if suffix { 1 << 16 } else { 0 }
            }
        };
        self.push_primary(
            now,
            arrived_at,
            position,
            RtpHeader::from(&packet),
            packet.payload(),
            mode,
        )
    }

    /// Accept parsed primary RTP for this receiver's installed lifetime. The
    /// carrier must verify that lifetime and normalize any RTX before calling.
    /// The stage checks the primary SSRC, PT and effective payload ceiling
    /// before the packet can affect the reorder window.
    pub fn push_primary(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        sequence: u64,
        header: RtpHeader,
        payload: &[u8],
        mode: TopicMode,
    ) -> Result<(), Refused> {
        if !self
            .stream
            .0
            .matches_primary(header.ssrc, header.payload_type)
        {
            return Err(Refused::Binding);
        }
        if sequence & 0xffff != u64::from(header.sequence)
            || payload.len() > self.stream.payload_budget()
        {
            return Err(Refused::Wire);
        }
        let retained_bytes = NonZeroUsize::new(payload.len()).ok_or(Refused::Wire)?;
        let prefix =
            Fragment::read(header.marker, payload).map(|fragment| fragment.starts_record());
        let input = Input {
            source: (),
            sequence,
            timestamp: header.timestamp,
            arrived_at,
            retained_bytes,
            packet: OrderedFragment {
                marker: header.marker,
                payload: payload.into(),
            },
        };
        let push = if prefix == Some(false) {
            self.order.push_waiting_for_prefix(now, input)
        } else {
            self.order.push(now, input)
        };
        match push {
            Push::Queued | Push::Evicted(_) => {
                if prefix == Some(true) {
                    if mode == TopicMode::Latest {
                        self.order.supersede_before(sequence);
                    } else {
                        self.order.confirm_prefix(sequence);
                    }
                }
                Ok(())
            }
            Push::Rejected { reason, .. } => Err(Refused::Ordering(reason)),
        }
    }

    pub fn deadline(&self) -> Option<Duration> {
        self.order
            .deadline()
            .into_iter()
            .chain(self.assembly_deadline)
            .min()
    }

    pub fn partial_sequence(&self) -> Option<u64> {
        self.assembly.partial_sequence()
    }

    pub fn poll(&mut self, now: Duration) -> Result<Step, ClockWentBackwards> {
        if self
            .assembly_deadline
            .is_some_and(|deadline| now >= deadline)
            && let Some(record) = self.assembly.partial_sequence()
        {
            self.order.advance_clock(now)?;
            self.assembly.discard_partial();
            self.assembly_deadline = None;
            return Ok(Step::RecordExpired(record));
        }
        Ok(match self.order.poll(now)? {
            None => Step::Pending,
            Some(Output::Packet { input, .. }) => {
                let previous = self.assembly.partial_sequence();
                let assembly =
                    self.assembly
                        .push(input.timestamp, input.packet.marker, &input.packet.payload);
                match self.assembly.partial_sequence() {
                    None => self.assembly_deadline = None,
                    Some(record) if previous != Some(record) => {
                        self.assembly_deadline = self
                            .assembly_lifetime
                            .map(|lifetime| input.arrived_at.saturating_add(lifetime));
                    }
                    Some(_) => (),
                }
                Step::Packet(assembly)
            }
            Some(Output::Gap { sequence, .. }) => {
                self.assembly.discard_partial();
                self.assembly_deadline = None;
                Step::Gap(sequence)
            }
        })
    }
}

#[cfg(test)]
mod tests;
