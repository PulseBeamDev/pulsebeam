//! Optional messages over normalized primary packets. Each installation owns
//! its own message sequence, reorder window and bounded assembly. Other packet
//! consumers do not require or interpret this framing.

mod wire;
use wire::{Assembler, Fragment, HEADER_BYTES};
pub use wire::{Assembly, MAX_BYTES, Record};

use std::{num::NonZeroUsize, time::Duration};

use pulsebeam_core::rtp_wire::{
    ChannelPacket, PrimaryError, PrimaryRtp, RTP_HEADER_BYTES, RtpHeader,
};

use crate::{
    DataDelivery,
    jitter::{self, Buffer, ClockWentBackwards, Input, Limits, Output, Push},
};

/// Exact primary SSRC and payload type, with the effective RTP payload ceiling.
#[derive(Clone, Copy)]
pub struct ByteStream(PrimaryRtp);

impl ByteStream {
    /// Construct from the plaintext datagram budget of a bare RTP carrier.
    pub fn new(ssrc: u32, payload_type: u8, plaintext_bytes: u16) -> Option<Self> {
        Self::from_rtp(PrimaryRtp::new(ssrc, payload_type, plaintext_bytes)?)
    }

    pub fn from_rtp(wire: PrimaryRtp) -> Option<Self> {
        (wire.payload_budget() > HEADER_BYTES).then_some(Self(wire))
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
}

/// One admitted message per publication. The carrier owns pacing, RTP
/// sequence and identity. Recompute the payload budget before each attempt.
pub struct Sender {
    next_record: Option<u64>,
    record: Option<Outgoing>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStep {
    Idle,
    Expired,
    TooSmall,
    Admitted { marker: bool },
}

pub struct SendPacket {
    pub timestamp: u32,
    pub marker: bool,
    pub payload: Vec<u8>,
}

impl Default for Sender {
    fn default() -> Self {
        Self {
            next_record: Some(0),
            record: None,
        }
    }
}

impl Sender {
    pub fn enqueue(
        &mut self,
        bytes: Vec<u8>,
        sampled_at: Duration,
        expires: Duration,
    ) -> Result<(), SendRefused> {
        self.expire(sampled_at);
        if bytes.len() > MAX_BYTES {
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

    /// Attempt one fragment. Only local acceptance advances the cursor.
    /// A refusal leaves the entire unsent suffix in place, not a second packet queue.
    pub fn try_send<E>(
        &mut self,
        now: Duration,
        budget: usize,
        submit: impl FnOnce(SendPacket) -> Result<(), E>,
    ) -> Result<SendStep, E> {
        self.try_fragment(now, budget, |timestamp, fragment| {
            submit(SendPacket {
                timestamp,
                marker: fragment.marker(),
                payload: fragment.encode(),
            })
        })
    }

    fn try_fragment<E>(
        &mut self,
        now: Duration,
        budget: usize,
        submit: impl FnOnce(u32, &Fragment<'_>) -> Result<(), E>,
    ) -> Result<SendStep, E> {
        let Some(record) = self.record.as_mut() else {
            return Ok(SendStep::Idle);
        };
        if now >= record.expires {
            self.discard();
            return Ok(SendStep::Expired);
        }
        let Some(fragment) = Fragment::at(record.id, &record.bytes, record.offset, budget) else {
            return Ok(SendStep::TooSmall);
        };
        let marker = fragment.marker();
        submit(record.timestamp, &fragment)?;
        if marker {
            self.record = None;
        } else {
            record.offset = fragment.end();
        }
        Ok(SendStep::Admitted { marker })
    }

    pub(crate) fn next_packet(
        &mut self,
        now: Duration,
        stream: ByteStream,
        sequence: &mut u16,
    ) -> Option<Vec<u8>> {
        let mut packet = Vec::new();
        let sent = self
            .try_fragment(now, stream.payload_budget(), |timestamp, fragment| {
                packet.reserve(stream.0.wire_budget());
                stream
                    .0
                    .write(
                        ChannelPacket {
                            sequence: *sequence,
                            timestamp,
                            marker: fragment.marker(),
                            ..Default::default()
                        },
                        &mut packet,
                    )
                    .then_some(())
                    .ok_or(())?;
                fragment.append_to(&mut packet);
                Ok::<_, ()>(())
            })
            .ok()?;
        if !matches!(sent, SendStep::Admitted { .. }) {
            return None;
        }
        *sequence = sequence.wrapping_add(1);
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
    Closed,
    Wire,
    Binding,
    Ordering(jitter::Rejected),
}

pub enum Step {
    Pending,
    /// Poll again even if this step produced no application output.
    Progress(Assembly),
    /// Reliable continuity was lost. This installation cannot be reopened.
    Failed,
}

struct OrderedFragment {
    marker: bool,
    payload: Box<[u8]>,
}

/// One bounded reorder window and assembly per installed receive lifetime.
/// A shared receiver preserves gaps for individual readers.
pub struct Receiver {
    stream: ByteStream,
    order: Buffer<(), OrderedFragment>,
    assembly: Assembler,
    mode: Option<DataDelivery>,
    assembly_lifetime: Duration,
    assembly_deadline: Option<Duration>,
}

impl Receiver {
    pub fn new(
        stream: ByteStream,
        mode: DataDelivery,
        limits: Limits,
        assembly_lifetime: Duration,
    ) -> Self {
        Self {
            stream,
            order: Buffer::new((), limits),
            assembly: Assembler::default(),
            mode: Some(mode),
            assembly_lifetime,
            assembly_deadline: None,
        }
    }

    /// Only supersede a missing prefix if every current reader wants latest.
    /// Reliable failure belongs to each reader, not to their shared channel.
    pub(crate) fn share(&mut self, mode: DataDelivery, gap_delay: Duration) {
        if self.mode.is_some() {
            self.order.set_gap_delay(gap_delay);
            self.mode = Some(if mode == DataDelivery::Latest {
                mode
            } else {
                DataDelivery::Unreliable
            });
        }
    }

    pub fn push(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        primary: &[u8],
    ) -> Result<(), Refused> {
        let packet = self.stream.0.parse(primary).map_err(|error| match error {
            PrimaryError::Wire => Refused::Wire,
            PrimaryError::Scope => Refused::Binding,
        })?;
        self.push_packet(now, arrived_at, packet)
    }

    pub(crate) fn push_packet(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        packet: ChannelPacket<'_>,
    ) -> Result<(), Refused> {
        let position = match self.order.next_position() {
            Some(next) => pulsebeam_core::rtp_serial::extend_u16(packet.sequence, next)
                .map_err(|error| Refused::Ordering(jitter::Rejected::Sequence(error)))?,
            None => {
                // A cold suffix can precede the prefix on the wire across a wrap.
                let suffix = Fragment::read(packet.marker, packet.payload)
                    .is_some_and(|fragment| !fragment.starts_record());
                u64::from(packet.sequence) | if suffix { 1 << 16 } else { 0 }
            }
        };
        self.push_primary(
            now,
            arrived_at,
            position,
            self.stream.0.header(packet),
            packet.payload,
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
    ) -> Result<(), Refused> {
        let mode = self.mode.ok_or(Refused::Closed)?;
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
                    if mode == DataDelivery::Latest {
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

    pub fn poll(&mut self, now: Duration) -> Result<Step, ClockWentBackwards> {
        let Some(mode) = self.mode else {
            return Ok(Step::Pending);
        };
        let mut release = if self
            .assembly_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.order.advance_clock(now)?;
            self.assembly_deadline = None;
            self.assembly.expire()
        } else {
            match self.order.poll(now)? {
                None => return Ok(Step::Pending),
                // A projected packet hole alone cannot name a missing message.
                // The next released offset, message ID or expiry settles it.
                Some(Output::Gap { .. }) => return Ok(Step::Progress(Assembly::default())),
                Some(Output::Packet { input, .. }) => {
                    let previous = self.assembly.partial_sequence();
                    let assembly = self.assembly.push(
                        input.timestamp,
                        input.packet.marker,
                        &input.packet.payload,
                    );
                    match self.assembly.partial_sequence() {
                        None => self.assembly_deadline = None,
                        Some(record) if previous != Some(record) => {
                            self.assembly_deadline =
                                Some(input.arrived_at.saturating_add(self.assembly_lifetime));
                        }
                        Some(_) => (),
                    }
                    assembly
                }
            }
        };
        match mode {
            DataDelivery::Reliable if release.gap.is_some() => {
                self.mode = None;
                self.order.replace_source(());
                self.assembly = Assembler::default();
                self.assembly_deadline = None;
                return Ok(Step::Failed);
            }
            DataDelivery::Latest => release.gap = None,
            DataDelivery::Reliable | DataDelivery::Unreliable => (),
        }
        Ok(Step::Progress(release))
    }
}

#[cfg(test)]
mod tests;
