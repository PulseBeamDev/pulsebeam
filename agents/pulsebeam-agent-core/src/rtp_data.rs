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
        })
    }

    pub fn push(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
    ) -> Result<(), Refused> {
        let packet = self.stream.0.parse(primary).map_err(|error| match error {
            BareRtpError::Wire => Refused::Wire,
            BareRtpError::Scope => Refused::Binding,
        })?;
        let payload = packet.payload();
        let retained_bytes = NonZeroUsize::new(payload.len()).ok_or(Refused::Wire)?;
        let input = Input {
            source: (),
            sequence: packet.sequence().into(),
            timestamp: packet.timestamp(),
            arrived_at,
            retained_bytes,
            packet: OrderedFragment {
                marker: packet.marker(),
                payload: payload.into(),
            },
        };
        match self.order.push(now, input) {
            Push::Queued | Push::Evicted(_) => Ok(()),
            Push::Rejected { reason, .. } => Err(Refused::Ordering(reason)),
        }
    }

    pub fn deadline(&self) -> Option<Duration> {
        self.order.deadline()
    }

    pub fn poll(&mut self, now: Duration) -> Result<Step, ClockWentBackwards> {
        Ok(match self.order.poll(now)? {
            None => Step::Pending,
            Some(Output::Packet { input, .. }) => Step::Packet(self.assembly.push(
                input.timestamp,
                input.packet.marker,
                &input.packet.payload,
            )),
            Some(Output::Gap { sequence, .. }) => {
                self.assembly.discard_partial();
                Step::Gap(sequence)
            }
        })
    }
}

#[cfg(test)]
mod tests;
