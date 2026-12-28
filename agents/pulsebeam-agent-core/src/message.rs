//! Application messages are independent DD frames. The carrier owns RTP
//! sequence numbers, delivery order and repair.

use std::{num::NonZeroUsize, time::Duration};

use pulsebeam_core::{
    dd::{
        self, DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate,
        TemplateDependencyStructure,
    },
    rtp_wire::{ChannelPacket, PrimaryError, PrimaryRtp, RtpHeader},
};
use pulsebeam_proto::data_endpoint::{SCTP_ACT_ID, SCTP_DD_ID};

use crate::{
    DataDelivery,
    assembly::Assembler,
    jitter::{self, Buffer, ClockWentBackwards, Input, Limits, Output, Push},
};

pub const MAX_BYTES: usize = 65_536;
pub const MAX_DESCRIPTOR_BYTES: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    /// Extended DD frame number in this installation.
    pub sequence: u64,
    pub timestamp: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Assembly {
    pub gap: Option<std::ops::RangeInclusive<u64>>,
    pub record: Option<Record>,
}

#[derive(Clone, Copy)]
pub struct ByteStream(PrimaryRtp, usize);

impl ByteStream {
    pub fn new(ssrc: u32, payload_type: u8, plaintext_bytes: u16) -> Option<Self> {
        Self::from_rtp(
            PrimaryRtp::new(ssrc, payload_type, plaintext_bytes)?
                .with_metadata(SCTP_DD_ID, SCTP_ACT_ID)?,
        )
    }

    pub fn from_rtp(wire: PrimaryRtp) -> Option<Self> {
        let dd = [0; MAX_DESCRIPTOR_BYTES];
        let overhead = wire
            .layout(ChannelPacket {
                descriptor: Some(&dd),
                ..Default::default()
            })?
            .wire_bytes();
        // A portable topic can cross a leg that attaches a full DD structure.
        let portable = pulsebeam_core::rtp_wire::channel::projected_payload_budget(
            pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
            true,
            None,
        )?;
        let payload = wire.wire_budget().checked_sub(overhead)?.min(portable);
        (payload > 0).then_some(Self(wire, payload))
    }

    /// The installed RTP writer already accounted for DD, protection and RTX.
    pub fn from_payload_budget(ssrc: u32, payload_type: u8, payload_bytes: usize) -> Option<Self> {
        let wire = PrimaryRtp::new(ssrc, payload_type, u16::MAX)?;
        (payload_bytes > 0 && payload_bytes <= wire.payload_budget())
            .then_some(Self(wire, payload_bytes))
    }

    pub fn payload_budget(self) -> usize {
        self.1
    }
}

#[derive(Default)]
pub struct Sender {
    next_frame: u16,
    record: Option<Outgoing>,
    writer: DependencyDescriptorWriter,
}

struct Outgoing {
    frame: u16,
    timestamp: u32,
    bytes: Vec<u8>,
    cursor: usize,
    expires: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendRefused {
    TooLarge,
    Busy,
    Empty,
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
    pub descriptor: Vec<u8>,
    pub payload: Vec<u8>,
}

pub(crate) fn descriptor(
    frame_number: u16,
    start_of_frame: bool,
    end_of_frame: bool,
) -> DependencyDescriptor {
    let mut row = FrameDependencyTemplate::default();
    row.dtis.push(dd::DecodeTargetIndication::Switch);
    let attached_structure = start_of_frame.then(|| {
        let mut structure = Box::new(TemplateDependencyStructure {
            decode_target_count: 1,
            ..Default::default()
        });
        structure.templates.push(row.clone());
        structure
    });
    DependencyDescriptor {
        frame_number,
        start_of_frame,
        end_of_frame,
        attached_structure,
        frame_dependencies: row,
        ..Default::default()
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
        if bytes.is_empty() {
            return Err(SendRefused::Empty);
        }
        if bytes.len() > MAX_BYTES {
            return Err(SendRefused::TooLarge);
        }
        if self.record.is_some() {
            return Err(SendRefused::Busy);
        }
        let ticks = sampled_at.as_nanos().saturating_mul(9) / 100_000;
        let timestamp = u32::try_from(ticks & u128::from(u32::MAX)).unwrap_or_default();
        self.record = Some(Outgoing {
            frame: self.next_frame,
            timestamp,
            bytes,
            cursor: 0,
            expires,
        });
        self.next_frame = self.next_frame.wrapping_add(1);
        Ok(())
    }

    pub fn try_send<E>(
        &mut self,
        now: Duration,
        budget: usize,
        submit: impl FnOnce(SendPacket) -> Result<(), E>,
    ) -> Result<SendStep, E> {
        let Some(record) = self.record.as_mut() else {
            return Ok(SendStep::Idle);
        };
        if now >= record.expires {
            self.discard();
            return Ok(SendStep::Expired);
        }
        let end = record.cursor.saturating_add(budget).min(record.bytes.len());
        let marker = end == record.bytes.len();
        let Some(payload) = record
            .bytes
            .get(record.cursor..end)
            .filter(|bytes| !bytes.is_empty())
        else {
            return Ok(SendStep::TooSmall);
        };
        let dd = descriptor(record.frame, record.cursor == 0, marker);
        let mut raw = [0; MAX_DESCRIPTOR_BYTES];
        let Ok(size) = self.writer.write(&dd, &mut raw) else {
            return Ok(SendStep::TooSmall);
        };
        submit(SendPacket {
            timestamp: record.timestamp,
            marker,
            descriptor: raw.into_iter().take(size).collect(),
            payload: payload.to_vec(),
        })?;
        if marker {
            self.record = None;
        } else {
            record.cursor = end;
        }
        Ok(SendStep::Admitted { marker })
    }

    pub(crate) fn next_packet(
        &mut self,
        now: Duration,
        stream: ByteStream,
        sequence: &mut u16,
    ) -> Option<Vec<u8>> {
        let mut packet = Vec::with_capacity(stream.0.wire_budget());
        let sent = self
            .try_send(now, stream.payload_budget(), |fragment| {
                stream
                    .0
                    .write(
                        ChannelPacket {
                            sequence: *sequence,
                            timestamp: fragment.timestamp,
                            marker: fragment.marker,
                            descriptor: Some(&fragment.descriptor),
                            payload: &fragment.payload,
                            ..Default::default()
                        },
                        &mut packet,
                    )
                    .then_some(())
                    .ok_or(())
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
    descriptor: Box<[u8]>,
    payload: Box<[u8]>,
}

pub struct Receiver {
    stream: ByteStream,
    live: Option<ReceiveState>,
}

struct ReceiveState {
    mode: DataDelivery,
    order: Buffer<(), OrderedFragment>,
    assembly: Assembler<(), Box<[u8]>>,
    next_frame: Option<u64>,
    pending: Option<u64>,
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
            live: Some(ReceiveState {
                mode,
                order: Buffer::new((), limits),
                assembly: Assembler::new(
                    (),
                    jitter::Usage {
                        packets: 128,
                        bytes: MAX_BYTES,
                    },
                    assembly_lifetime,
                ),
                next_frame: None,
                pending: None,
            }),
        }
    }

    /// Only supersede a missing prefix if every current reader wants latest.
    /// Reliable failure belongs to each reader, not to their shared channel.
    pub(crate) fn share(&mut self, mode: DataDelivery, gap_delay: Duration) {
        if let Some(live) = &mut self.live {
            live.order.set_gap_delay(gap_delay);
            live.mode = if mode == DataDelivery::Latest {
                mode
            } else {
                DataDelivery::Unreliable
            };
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
        let live = self.live.as_ref().ok_or(Refused::Closed)?;
        let position = match live.order.next_position() {
            Some(next) => pulsebeam_core::rtp_serial::extend_u16(packet.sequence, next)
                .map_err(|error| Refused::Ordering(jitter::Rejected::Sequence(error)))?,
            None => {
                // A cold suffix can precede the prefix on the wire across a wrap.

                let suffix = packet
                    .descriptor
                    .and_then(|raw| dd::read_mandatory(raw).ok())
                    .is_some_and(|dd| !dd.start_of_frame);
                u64::from(packet.sequence) | if suffix { 1 << 16 } else { 0 }
            }
        };
        self.push_primary(
            now,
            arrived_at,
            position,
            self.stream.0.header(packet),
            packet.payload,
            packet.descriptor.ok_or(Refused::Wire)?,
        )
    }

    pub fn push_primary(
        &mut self,
        now: Duration,
        arrived_at: Duration,
        sequence: u64,
        header: RtpHeader,
        payload: &[u8],
        descriptor: &[u8],
    ) -> Result<(), Refused> {
        let live = self.live.as_mut().ok_or(Refused::Closed)?;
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

        let mandatory = dd::read_mandatory(descriptor).map_err(|_| Refused::Wire)?;
        if descriptor.len() > dd::MAX_DD_LEN || mandatory.end_of_frame != header.marker {
            return Err(Refused::Wire);
        }
        let retained_bytes = NonZeroUsize::new(payload.len()).ok_or(Refused::Wire)?;
        let input = Input {
            source: (),
            sequence,
            timestamp: header.timestamp,
            arrived_at,
            retained_bytes,
            packet: OrderedFragment {
                marker: header.marker,
                descriptor: descriptor.into(),
                payload: payload.into(),
            },
        };
        if mandatory.start_of_frame && live.mode == DataDelivery::Latest {
            return live
                .order
                .push_latest(now, input)
                .map_err(Refused::Ordering);
        }
        let push = if !mandatory.start_of_frame {
            live.order.push_waiting_for_prefix(now, input)
        } else {
            live.order.push(now, input)
        };
        match push {
            Push::Queued | Push::Evicted(_) => {
                if mandatory.start_of_frame {
                    live.order.confirm_prefix(sequence);
                }
                Ok(())
            }
            Push::Rejected { reason, .. } => Err(Refused::Ordering(reason)),
        }
    }

    pub fn deadline(&self) -> Option<Duration> {
        let live = self.live.as_ref()?;
        live.order
            .deadline()
            .into_iter()
            .chain(live.assembly.deadline())
            .min()
    }

    pub fn poll(&mut self, now: Duration) -> Result<Step, ClockWentBackwards> {
        let Some(live) = &mut self.live else {
            return Ok(Step::Pending);
        };
        let Some(mut release) = live.poll(now)? else {
            return Ok(Step::Pending);
        };
        match live.mode {
            DataDelivery::Reliable if release.gap.is_some() => {
                self.live = None;
                return Ok(Step::Failed);
            }
            DataDelivery::Latest => release.gap = None,
            _ => (),
        }
        Ok(Step::Progress(release))
    }
}

impl ReceiveState {
    fn failed_frame(&mut self) -> Assembly {
        let gap = self.pending.take().map(|number| {
            self.next_frame = number.checked_add(1);
            number..=number
        });
        Assembly { gap, record: None }
    }

    fn release(&mut self, now: Duration, input: Input<(), OrderedFragment>) -> Assembly {
        let mut out = Assembly::default();
        let Ok(fields) = dd::read_mandatory(&input.packet.descriptor) else {
            return self.failed_frame();
        };
        if fields.start_of_frame {
            let number = match self.next_frame {
                Some(next) => {
                    match pulsebeam_core::rtp_serial::extend_u16(fields.frame_number, next) {
                        Ok(number) if number >= next => number,
                        _ => return out,
                    }
                }
                None => u64::from(fields.frame_number),
            };
            if self.pending == Some(number) {
                self.assembly.restart();
                return self.failed_frame();
            }
            self.assembly.restart();
            if let Some(next) = self.next_frame.filter(|next| *next < number) {
                out.gap = Some(next..=number.saturating_sub(1));
            }
            self.next_frame = Some(number);
            self.pending = Some(number);
        }
        let Some(number) = self.pending else {
            return out;
        };
        let payload = Input {
            source: (),
            sequence: input.sequence,
            timestamp: input.timestamp,
            arrived_at: input.arrived_at,
            retained_bytes: input.retained_bytes,
            packet: input.packet.payload,
        };
        match self
            .assembly
            .push(now, payload, input.packet.marker, &input.packet.descriptor)
        {
            Ok(Some(picture))
                if picture.frames.len() == 1
                    && picture.frames.first().is_some_and(|frame| {
                        let deps = &frame.start.frame_dependencies;
                        deps.frame_diffs.is_empty()
                            && deps.chain_diffs.iter().all(|&diff| diff == 0)
                            && frame.start.is_in_decode_target(0)
                    }) =>
            {
                self.pending = None;
                self.next_frame = number.checked_add(1);
                out.record = Some(Record {
                    sequence: number,
                    timestamp: picture.timestamp,
                    bytes: picture
                        .frames
                        .into_iter()
                        .flat_map(|frame| frame.fragments)
                        .flatten()
                        .collect(),
                });
            }
            Ok(None) => (),
            _ => {
                let start = out.gap.as_ref().map_or(number, |range| *range.start());
                self.pending = None;
                self.next_frame = number.checked_add(1);
                out.gap = Some(start..=number);
            }
        }
        out
    }

    fn poll(&mut self, now: Duration) -> Result<Option<Assembly>, ClockWentBackwards> {
        self.order.advance_clock(now)?;
        let release = if self.assembly.poll(now).is_err() {
            self.failed_frame()
        } else {
            match self.order.poll(now)? {
                None => return Ok(None),
                Some(Output::Gap { sequence, .. }) => {
                    self.assembly.gap(sequence);
                    self.failed_frame()
                }
                Some(Output::Packet { input, .. }) => self.release(now, input),
            }
        };
        Ok(Some(release))
    }
}

#[cfg(test)]
mod tests;
