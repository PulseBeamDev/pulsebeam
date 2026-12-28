//! PT 110 only. Native AV1 retains the SDK's general OBU and DD support.
use crate::{
    h264::MAX_ACCESS_UNIT_SIZE,
    media::{
        PacketBudget, PacketizeError,
        av1::{self, Aggregation, Error, Layer, Reconstruction},
    },
};
use bytes::Bytes;

mod references;
mod syntax;
use av1::sequence::Sequence;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub width: u32,
    pub height: u32,
    pub level: u8,
    pub high_tier: bool,
    pub ten_bit: bool,
    pub monochrome: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    sequence: Option<Sequence>,
    history: references::History,
}

pub struct Frame {
    data: Vec<u8>,
    entry: bool,
    next: State,
}

pub fn starts_frame(payload: &[u8]) -> bool {
    Aggregation::parse(payload).is_ok_and(|header| header.new_sequence)
}

impl State {
    /// The assembler has already proved start, primary continuity and one sample time.
    pub fn inspect<'a>(
        &self,
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        max_bytes: usize,
        limits: Limits,
    ) -> Option<Frame> {
        self.parse(packets, max_bytes, limits, None)
    }

    pub fn receive<'a>(
        &self,
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        entry: bool,
        max_bytes: usize,
        limits: Limits,
    ) -> Option<Frame> {
        self.parse(packets, max_bytes, limits, Some(entry))
    }

    fn parse<'a>(
        &self,
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        max_bytes: usize,
        limits: Limits,
        expected: Option<bool>,
    ) -> Option<Frame> {
        let mut remaining = max_bytes.min(MAX_ACCESS_UNIT_SIZE);
        let mut reader = Reconstruction::new(remaining);
        let mut unit = Unit {
            next: *self,
            ..Unit::default()
        };
        for (i, (payload, marker)) in packets.into_iter().enumerate() {
            if unit.frame || i >= usize::from(u16::MAX) {
                return None;
            }
            let header = Aggregation::parse(payload).ok()?;
            let (&flags, elements) = payload.split_first()?;
            remaining = remaining.checked_sub(elements.len())?;
            if i == 0 {
                unit.entry = header.new_sequence;
            } else if header.new_sequence {
                return None;
            }
            if expected.is_some() {
                if flags & 0x37 != 0x10 {
                    return None;
                }
                if !header.continuation {
                    let byte = *elements.first()?;
                    if byte & 2 != 0 || (byte & 4 != 0 && elements.len() < 2) {
                        return None;
                    }
                }
            }
            reader
                .append_checked(header, |byte, layer, body| {
                    unit.observe(byte, layer, body, limits, expected.is_some())
                        .ok_or(Error::Framing)
                })
                .ok()?;
            if marker != unit.frame || (marker && header.continues) {
                return None;
            }
        }
        if !unit.frame || expected.is_some_and(|entry| entry != unit.entry) {
            return None;
        }
        Some(Frame {
            data: reader.finish().ok()?.data,
            entry: unit.entry,
            next: unit.next,
        })
    }
}

#[derive(Default)]
struct Unit {
    delimiter: bool,
    next: State,
    attached: bool,
    frame: bool,
    entry: bool,
}

impl Unit {
    fn observe(
        &mut self,
        byte: u8,
        layer: Option<Layer>,
        body: &[u8],
        limits: Limits,
        normalized: bool,
    ) -> Option<()> {
        if self.frame || layer.is_some_and(|l| l.spatial_id != 0) {
            return None;
        }
        match (byte >> 3) & 15 {
            2 if !normalized
                && !self.delimiter
                && !self.attached
                && body.is_empty()
                && layer.is_none() =>
            {
                self.delimiter = true;
            }
            1 if self.entry && !self.attached && layer.is_none() => {
                self.next.sequence = Some(Sequence::independent(body)?);
                self.attached = true;
            }
            6 if self.entry == self.attached => {
                self.next.sequence?.check(
                    body,
                    self.entry,
                    layer,
                    limits,
                    &mut self.next.history,
                )?;
                self.frame = true;
            }
            _ => return None,
        }
        Some(())
    }
}

impl Frame {
    pub fn entry(&self) -> bool {
        self.entry
    }
    /// Retain only after the full picture commits on this leg.
    pub fn next_state(&self) -> State {
        self.next
    }
    pub fn packetize(&self, budget: PacketBudget) -> Result<Vec<Bytes>, PacketizeError> {
        // The first fragment must contain both octets of an extended OBU header.
        if budget.payload_bytes() < 3 {
            return Err(PacketizeError::TooLarge);
        }
        let stream = av1::packetize(budget, 0, 0, self.entry, true, &self.data)?;
        let mut packets = Vec::new();
        for packet in stream.single_elements() {
            if packets.len() >= usize::from(u16::MAX) {
                return Err(PacketizeError::TooLarge);
            }
            packets.push(Bytes::from(packet.payload));
        }
        Ok(packets)
    }
}

#[cfg(test)]
mod tests;
