//! Appendix D mode 1. A candidate never changes parameter sets on a failed splice.
use crate::{
    h264::{Depacketizer, MAX_ACCESS_UNIT_SIZE, Packetizer},
    media::{PacketBudget, PacketizeError},
};
use bytes::Bytes;

mod syntax;
use syntax::{
    Parameters, Slice, SliceTypes, Sps,
    references::{Marking, References},
};

#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    parameters: Option<Parameters>,
    previous: Option<Slice>,
    references: References,
    partial_idr: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
}

impl Limits {
    /// Mode 1 has already been checked by the endpoint. A level 1b limit
    /// cannot be represented by comparing level_idc alone.
    pub fn negotiated(profile_level_id: Option<u32>, width: u16, height: u16) -> Option<Self> {
        let id = profile_level_id.unwrap_or(0x42e01f);
        let [_, _, flags, level_idc] = id.to_be_bytes();
        if !crate::h264::supports_constrained_baseline(id) || (level_idc == 11 && flags & 16 != 0) {
            return None;
        }
        syntax::level_limits(level_idc, flags)?;
        Some(Self {
            level_idc,
            width: width.into(),
            height: height.into(),
        })
    }
}

pub struct Frame {
    data: Vec<u8>,
    next: State,
}

pub use crate::h264::starts_with_aud as starts_frame;

impl State {
    /// On this leg the packetizer emits only single NALs or FU-A. Locate
    /// the first IDR slice after any delimiter, parameter sets and SEI.
    pub(super) fn idr_start<'a>(
        &self,
        mut packets: impl Iterator<Item = &'a [u8]>,
    ) -> Option<usize> {
        self.previous?.idr?;
        packets.position(|packet| match packet {
            [h, fu, ..] if h & 31 == 28 => *fu == 0x85,
            [h, ..] => h & 31 == 5,
            [] => false,
        })
    }

    /// Guard an exposed slice without installing incomplete parameter sets
    /// or displacing the previous complete picture.
    pub(super) fn expose_idr(&mut self, proposed: Self) {
        self.partial_idr = proposed.previous.and_then(|slice| slice.idr);
    }

    /// Input must be a contiguous primary range with a proved start and one sample time.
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
        if max_bytes == 0 {
            return None;
        }
        let mut reader =
            Depacketizer::with_max_access_unit_size(max_bytes.min(MAX_ACCESS_UNIT_SIZE));
        let mut picture = Picture {
            parameters: self.parameters,
            references: self.references,
            ..Picture::default()
        };
        let mut complete = None;
        for (index, (packet, marker)) in packets.into_iter().enumerate() {
            let header = *packet.first()?;
            let stap = header & 31 == 24;
            if complete.is_some() || index >= usize::from(u16::MAX) || (stap && expected.is_some())
            {
                return None;
            }
            let mut priority = 0;
            let mut valid = true;
            complete = reader
                .push_observed(packet, index == 0, marker, |nal| {
                    if let Some(&byte) = nal.first() {
                        priority = priority.max(byte & 0x60);
                    }
                    valid = valid && picture.observe(nal).is_some();
                })
                .ok()?;
            if !valid || (stap && priority != header & 0x60) {
                return None;
            }
        }
        let slice = picture.slice?;
        let sps = picture.parameters?.sps;
        if sps.level > limits.level_idc
            || sps.width > limits.width
            || sps.height > limits.height
            || expected.is_some_and(|entry| entry != slice.idr.is_some())
            || self.partial_idr.is_some_and(|id| slice.idr == Some(id))
            || self
                .previous
                .is_some_and(|old| old == slice || (old.idr.is_some() && old.idr == slice.idr))
        {
            return None;
        }
        Some(Frame {
            data: complete?.data,
            next: State {
                parameters: picture.parameters,
                previous: Some(slice),
                references: picture.references.after(
                    sps,
                    self.previous,
                    slice,
                    &picture.marking,
                )?,
                partial_idr: None,
            },
        })
    }
}

impl Frame {
    /// Install only after committing the complete AU on this leg.
    pub fn next_state(&self) -> State {
        self.next
    }

    pub fn idr_pic_id(&self) -> Option<u32> {
        self.next.previous?.idr
    }

    pub fn packetize(self, budget: PacketBudget) -> Result<Vec<Bytes>, PacketizeError> {
        if budget.payload_bytes() < 3 {
            return Err(PacketizeError::TooLarge);
        }
        let mut packets = Vec::new();
        for chunk in Packetizer::new(budget.payload_bytes()).into_packets(self.data) {
            if packets.len() >= usize::from(u16::MAX) {
                return Err(PacketizeError::TooLarge);
            }
            packets.push(Bytes::from(chunk.payload));
        }
        Ok(packets)
    }
}

#[derive(Default)]
struct Picture {
    types: SliceTypes,
    marking: Marking,
    references: References,
    sps: Option<Sps>,
    parameters: Option<Parameters>,
    configured: bool,
    sei: bool,
    slice: Option<Slice>,
    last_mb: u32,
}

impl Picture {
    fn observe(&mut self, nal: &[u8]) -> Option<()> {
        let (&header, body) = nal.split_first()?;
        let reference = header & 0x60 != 0;
        let kind = header & 31;
        let rbsp = syntax::unescape(body)?;
        match kind {
            9 if self.types.primary.is_none()
                && self.sps.is_none()
                && !self.sei
                && self.slice.is_none()
                && starts_frame(nal) =>
            {
                self.types.primary = Some(body.first()? >> 5);
            }
            7 if reference && self.sps.is_none() && !self.sei && self.slice.is_none() => {
                self.sps = Some(Sps::read(&rbsp)?);
            }
            8 if reference && !self.configured && !self.sei && self.slice.is_none() => {
                self.parameters = Some(Parameters::read(self.sps?, &rbsp)?);
                self.configured = true;
            }
            6 if !reference && self.slice.is_none() && (self.sps.is_none() || self.configured) => {
                syntax::sei(&rbsp)?;
                self.sei = true;
            }
            1 | 5 if (kind == 5) == self.configured && self.configured == self.sps.is_some() => {
                let (mb, slice, marking) = self.parameters?.slice(
                    &rbsp,
                    reference,
                    kind == 5,
                    &mut self.types,
                    &mut self.references,
                )?;
                if self.slice.map_or(mb != 0, |old| {
                    old != slice || self.marking != marking || mb <= self.last_mb
                }) {
                    return None;
                }
                self.marking = marking;
                self.slice = Some(slice);
                self.last_mb = mb;
            }
            _ => return None,
        }
        Some(())
    }
}

#[cfg(test)]
mod tests;
