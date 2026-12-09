//! The endpoint byte-record profile over ordinary RTP. The transport resolves
//! the authenticated, installed lifetime and normalizes negotiated RTX before
//! feeding a primary packet to this stage.

use std::{num::NonZeroUsize, ops::Range, time::Duration};

use pulsebeam_core::rtp_wire::{BareRtp, BareRtpError};

use crate::{
    byte_record::{self, Assembler, Assembly, Fragment, Fragments},
    jitter::{self, Buffer, ClockWentBackwards, Input, Limits, Output, Push},
};

/// An extension-free byte-record stream. The budget is RTP plaintext, after
/// any carrier protection and additional negotiated repair overhead.
#[derive(Clone, Copy)]
pub struct ByteStream(BareRtp);

impl ByteStream {
    pub fn new(ssrc: u32, payload_type: u8, plaintext_bytes: u16) -> Option<Self> {
        Self::from_rtp(BareRtp::new(ssrc, payload_type, plaintext_bytes)?)
    }

    pub fn from_rtp(wire: BareRtp) -> Option<Self> {
        (wire.payload_budget() > byte_record::HEADER_BYTES).then_some(Self(wire))
    }

    pub fn fragments(self, record: u64, bytes: &[u8]) -> Option<Fragments<'_>> {
        Fragments::new(record, bytes, self.0.payload_budget())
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
    sequence: u16,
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

impl Sender {
    pub fn new(stream: ByteStream, sequence: u16) -> Self {
        Self {
            stream,
            sequence,
            next_record: Some(0),
            record: None,
            scratch: vec![0; stream.0.payload_budget()],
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

    pub fn next_packet(&mut self, now: Duration) -> Option<Vec<u8>> {
        self.expire(now);
        let record = self.record.as_mut()?;
        let fragment = self
            .stream
            .fragments(record.id, &record.bytes)?
            .at(record.offset)?;
        let mut packet = Vec::with_capacity(self.stream.0.wire_budget());
        if !self.stream.encode(
            self.sequence,
            record.timestamp,
            &fragment,
            &mut self.scratch,
            &mut packet,
        ) {
            return None;
        }
        self.sequence = self.sequence.wrapping_add(1);
        if fragment.marker() {
            self.record = None;
        } else {
            record.offset = fragment.end();
        }
        Some(packet)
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
        self.push_packet(now, arrived_at, primary, false)
    }

    pub fn push_latest(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
    ) -> Result<(), Refused> {
        self.push_packet(now, arrived_at, primary, true)
    }

    fn push_packet(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
        latest: bool,
    ) -> Result<(), Refused> {
        let packet = self.stream.0.parse(primary).map_err(|error| match error {
            BareRtpError::Wire => Refused::Wire,
            BareRtpError::Scope => Refused::Binding,
        })?;
        let payload = packet.payload();
        let retained_bytes = NonZeroUsize::new(payload.len()).ok_or(Refused::Wire)?;
        let sequence = u32::from(packet.sequence());
        let prefix =
            Fragment::read(packet.marker(), payload).map(|fragment| fragment.starts_record());
        let input = Input {
            source: (),
            sequence,
            timestamp: packet.timestamp(),
            arrived_at,
            retained_bytes,
            packet: OrderedFragment {
                marker: packet.marker(),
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
                    if latest {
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
