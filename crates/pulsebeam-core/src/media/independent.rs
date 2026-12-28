//! Publication-wide serialization of complete independent video pictures (Fabric Appendix D).

use crate::media::PacketBudget;
use crate::{
    dd::fixed::Picture,
    fabric::{
        Extension, ExtensionKind, Header, OwnedPacket, Profile,
        canonical::{Budget, Position, Repair},
    },
};
use bytes::Bytes;

pub mod assembly;
pub mod av1;
pub mod h264;
pub mod ingress;
pub mod output;
pub mod vp8;
pub mod vp9;

const SERVICE_HORIZON: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy)]
pub enum Codec {
    H264(h264::Limits),
    Av1(av1::Limits),
    Vp8 { width: u16, height: u16 },
    Vp9 { width: u16, height: u16 },
}

#[derive(Clone, Copy, Default)]
enum Configuration {
    #[default]
    Empty,
    Av1(av1::State),
    H264(h264::State),
    Vp9(vp9::History),
}

impl Codec {
    pub const fn profile(self) -> Profile {
        match self {
            Self::H264(_) => Profile::H264Independent,
            Self::Vp8 { .. } => Profile::Vp8,
            Self::Vp9 { .. } => Profile::Vp9,
            Self::Av1(_) => Profile::Av1Independent,
        }
    }

    fn starts(self, payload: &[u8]) -> bool {
        match self {
            Self::H264(_) => h264::starts_frame(payload),
            Self::Av1(_) => av1::starts_frame(payload),
            Self::Vp8 { .. } => vp8::starts_frame(payload),
            Self::Vp9 { .. } => vp9::starts_frame(payload),
        }
    }

    fn adapt<'a>(
        self,
        state: &mut Configuration,
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        expected: Option<bool>,
        limit: usize,
        budget: PacketBudget,
    ) -> Option<(bool, Vec<Bytes>)> {
        let result = match self {
            Self::H264(limits) => {
                let current = match state {
                    Configuration::Empty => h264::State::default(),
                    Configuration::H264(s) => *s,
                    _ => return None,
                };
                let frame = match expected {
                    Some(entry) => current.receive(packets, entry, limit, limits)?,
                    None => current.inspect(packets, limit, limits)?,
                };
                *state = Configuration::H264(frame.next_state());
                (frame.idr_pic_id().is_some(), frame.packetize(budget).ok()?)
            }
            Self::Av1(limits) => {
                let current = match state {
                    Configuration::Empty => av1::State::default(),
                    Configuration::Av1(s) => *s,
                    _ => return None,
                };
                let frame = match expected {
                    Some(entry) => current.receive(packets, entry, limit, limits)?,
                    None => current.inspect(packets, limit, limits)?,
                };
                *state = Configuration::Av1(frame.next_state());
                (frame.entry(), frame.packetize(budget).ok()?)
            }
            Self::Vp8 { width, height } => {
                let frame = match expected {
                    Some(entry) => vp8::Frame::receive(packets, entry, limit)?,
                    None => vp8::Frame::inspect(packets, limit)?,
                };
                if frame
                    .entry_dimensions()
                    .is_some_and(|(w, h)| w > width || h > height)
                {
                    return None;
                }
                (
                    frame.entry_dimensions().is_some(),
                    frame.packetize(budget).ok()?,
                )
            }
            Self::Vp9 { width, height } => {
                let frame = match expected {
                    Some(entry) => vp9::Frame::receive(packets, entry, limit)?,
                    None => vp9::Frame::inspect(packets, limit)?,
                };
                let previous = match state {
                    Configuration::Empty => None,
                    Configuration::Vp9(history) => Some(*history),
                    _ => return None,
                };
                *state = Configuration::Vp9(frame.next_history(previous, (width, height))?);
                (
                    frame.entry_dimensions().is_some(),
                    frame.packetize(budget).ok()?,
                )
            }
        };
        Some(result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    UnknownSlot,
    AwaitAlignment,
    InvalidTime,
    NeedEntry,
    PacketLimit,
    /// The publication must be retired before assigning another position.
    Exhausted,
}

/// The caller verifies the reports belong to the same source clock. RTP values
/// are extended within each input; wall time is relative to their shared epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Anchor {
    pub rtp: i64,
    pub nanos: i64,
}

#[derive(Clone, Copy)]
struct Previous {
    ordinal: u64,
    first: u64,
}

#[derive(Default)]
struct Slot {
    offset: Option<i64>,
    last_time: Option<i64>,
    previous: Option<Previous>,
    picture_loss: bool,
    needs_alignment: bool,
}

impl Slot {
    fn publication_offset(&self, ordinal: u64) -> Result<i64, Rejection> {
        if self.needs_alignment {
            return Err(Rejection::AwaitAlignment);
        }
        if ordinal == 0 {
            Ok(0)
        } else {
            self.offset.ok_or(Rejection::AwaitAlignment)
        }
    }

    fn project(&self, sample: i64, offset: i64) -> Result<i64, Rejection> {
        let sample = sample.checked_add(offset).ok_or(Rejection::InvalidTime)?;
        if self
            .last_time
            .is_some_and(|last| sample <= last || sample.abs_diff(last) >= 1 << 31)
        {
            return Err(Rejection::InvalidTime);
        }
        Ok(sample)
    }

    fn interrupt(&mut self) {
        self.picture_loss |= self.previous.take().is_some();
    }

    fn reset_prediction(&mut self) {
        self.previous = None;
        self.picture_loss = false;
    }

    fn lose_alignment(&mut self) {
        self.reset_prediction();
        self.needs_alignment = true;
    }
}

struct Publisher {
    codec: Codec,
    budget: Budget,
    slots: [Slot; 3],
    next: u64,
    ordinal: u64,
}

struct Unit {
    pub slot: u8,
    pub sample: i64,
    pub entry: bool,
    /// Validated codec payloads in decoding order, including leading configuration.
    pub payloads: Vec<Bytes>,
}

#[derive(Debug)]
pub struct Committed {
    picture: Picture,
    sample: i64,
    first: Position,
    packets: Vec<OwnedPacket>,
}

impl Committed {
    pub fn first(&self) -> Position {
        self.first
    }
    pub fn picture(&self) -> Picture {
        self.picture
    }
    pub fn sample(&self) -> i64 {
        self.sample
    }
    pub fn packets(&self) -> &[OwnedPacket] {
        &self.packets
    }

    pub fn into_packets(self) -> Vec<OwnedPacket> {
        self.packets
    }
}

impl Publisher {
    pub fn new(codec: Codec, budget: Budget) -> Self {
        Self {
            codec,
            budget,
            slots: Default::default(),
            next: 0,
            ordinal: 0,
        }
    }

    /// Only losing a running prediction chain constitutes picture loss.
    pub fn interrupt(&mut self, slot: u8) {
        if let Some(state) = self.slots.get_mut(usize::from(slot)) {
            state.interrupt();
        }
    }

    pub fn align(
        &mut self,
        reference: (u8, Anchor),
        candidate: (u8, Anchor),
        tolerance_ticks: u64,
    ) -> Result<(), Rejection> {
        let (a, ra) = reference;
        let (b, rb) = candidate;
        let origin = self
            .slots
            .get(usize::from(a))
            .ok_or(Rejection::UnknownSlot)?;
        if origin.needs_alignment {
            return Err(Rejection::AwaitAlignment);
        }
        if a == b {
            return Err(Rejection::InvalidTime);
        }
        let origin = origin.offset.ok_or(Rejection::AwaitAlignment)?;
        let state = self
            .slots
            .get_mut(usize::from(b))
            .ok_or(Rejection::UnknownSlot)?;
        // 90 kHz = 9 ticks per 100000 ns. Euclidean division rounds negative ties upward too.
        let nanos = i128::from(rb.nanos).strict_sub(i128::from(ra.nanos));
        let ticks = nanos.strict_mul(9).strict_add(50000).div_euclid(100000);
        let offset = i128::from(origin)
            .strict_add(ra.rtp.into())
            .strict_add(ticks)
            .strict_sub(rb.rtp.into());
        let Ok(offset) = i64::try_from(offset) else {
            state.lose_alignment();
            return Err(Rejection::InvalidTime);
        };
        if state
            .offset
            .is_some_and(|old| old.abs_diff(offset) > tolerance_ticks)
        {
            state.lose_alignment();
            return Err(Rejection::InvalidTime);
        }
        state.offset.get_or_insert(offset);
        state.needs_alignment = false;
        Ok(())
    }

    /// Called once for the ready head of any slot. No other slot needs to be ready.
    pub fn commit(&mut self, unit: Unit) -> Result<Committed, Rejection> {
        let first = Position::new(self.next).ok_or(Rejection::Exhausted)?;
        let state = self
            .slots
            .get_mut(usize::from(unit.slot))
            .ok_or(Rejection::UnknownSlot)?;
        // Only a complete commit restores prediction and cancels the loss indication.
        let previous = state.previous;
        state.interrupt();
        let offset = state.publication_offset(self.ordinal)?;
        let sample = state.project(unit.sample, offset)?;
        let distance = if unit.entry {
            None
        } else {
            let prior = previous.ok_or(Rejection::NeedEntry)?;
            let d = self.ordinal.strict_sub(prior.ordinal);
            if d > 4096 || self.next.strict_sub(prior.first) > u64::from(u16::MAX) {
                return Err(Rejection::NeedEntry);
            }
            Some(u16::try_from(d).map_err(|_| Rejection::NeedEntry)?)
        };
        let [.., hi, lo] = self.ordinal.to_be_bytes();
        let picture = Picture {
            slot: unit.slot,
            number: u16::from_be_bytes([hi, lo]),
            distance,
        };
        let count = u16::try_from(unit.payloads.len())
            .ok()
            .filter(|&n| n != 0)
            .ok_or(Rejection::PacketLimit)?;
        let next = self.next.strict_add(u64::from(count));
        if next > 1 << 48 {
            // Fence all slots, including a smaller AU that would still fit.
            self.next = 1 << 48;
            return Err(Rejection::Exhausted);
        }
        // Prepare every immutable original before committing either counter.
        let [.., a, b, c, d] = sample.to_be_bytes();
        let timestamp = u32::from_be_bytes([a, b, c, d]);
        let mut packets = Vec::with_capacity(unit.payloads.len());
        for (index, payload) in unit.payloads.into_iter().enumerate() {
            let marker = index.strict_add(1) == usize::from(count);
            let mut raw = [0; 7];
            let len = picture
                .encode(index == 0, marker, &mut raw)
                .ok_or(Rejection::PacketLimit)?;
            let packet = OwnedPacket::new(
                Header {
                    position: Position::new(first.get().strict_add(index as u64))
                        .ok_or(Rejection::Exhausted)?,
                    timestamp,
                    profile: self.codec.profile(),
                    marker,
                },
                &[Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: raw.get(..len).ok_or(Rejection::PacketLimit)?,
                }],
                payload,
            )
            .and_then(|packet| packet.with_target_count(Picture::TARGETS))
            .map_err(|_| Rejection::PacketLimit)?;
            self.budget
                .admit(
                    packet.dependencies().map_err(|_| Rejection::PacketLimit)?,
                    packet.payload().len(),
                    Repair::Required,
                )
                .map_err(|_| Rejection::PacketLimit)?;
            packets.push(packet);
        }
        state.offset = Some(offset);
        state.last_time = Some(sample);
        state.picture_loss = false;
        state.previous = Some(Previous {
            ordinal: self.ordinal,
            first: self.next,
        });
        self.next = next;
        self.ordinal = self.ordinal.strict_add(1);
        Ok(Committed {
            picture,
            sample,
            first,
            packets,
        })
    }
}

#[cfg(test)]
mod tests;
