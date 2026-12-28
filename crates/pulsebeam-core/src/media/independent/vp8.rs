//! RFC 7741 input and Fabric Appendix D VP8 normalization.

use crate::dd::bits::BitReader;
use crate::media::{
    PacketBudget, PacketizeError,
    vp8::{self, Descriptor},
};
use bytes::Bytes;

pub fn starts_frame(payload: &[u8]) -> bool {
    Descriptor::parse(payload).is_some_and(|(d, _)| d.starts_frame())
}

#[derive(Debug)]
pub struct Frame {
    data: Vec<u8>,
    dimensions: Option<(u16, u16)>,
}

impl Frame {
    /// Input is one contiguous, timestamp-checked range after transport repair.
    pub fn inspect<'a>(
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        max_bytes: usize,
    ) -> Option<Self> {
        Self::parse(packets, max_bytes, false)
    }

    fn parse<'a>(
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        max_bytes: usize,
        normalized: bool,
    ) -> Option<Self> {
        let mut data = Vec::new();
        let mut picture_id = None;
        let mut partition = 0;
        let mut labels = [None; 8];
        let mut marked = false;
        for (payload, marker) in packets {
            if marked {
                return None;
            }
            if normalized && *payload.first()? != if data.is_empty() { 0x10 } else { 0 } {
                return None;
            }
            let (d, body) = Descriptor::parse(payload)?;
            if (data.is_empty() && !d.starts_frame()) || d.partition_id < partition {
                return None;
            }
            partition = d.partition_id;
            let label = labels.get_mut(usize::from(partition))?;
            match label {
                Some(_) if d.partition_start => return None,
                Some(Label { last, .. }) => *last = data.len(),
                None => {
                    *label = Some(Label {
                        first: data.len(),
                        last: data.len(),
                        start: d.partition_start,
                    });
                }
            }
            if let Some(id) = d.picture_id {
                if picture_id.is_some_and(|old| old != id) {
                    return None;
                }
                picture_id = Some(id);
            }
            if data.len().checked_add(body.len())? > max_bytes {
                return None;
            }
            data.extend_from_slice(body);
            marked = marker;
        }
        let &[a, b, c, ..] = data.as_slice() else {
            return None;
        };
        if !marked || a & 0x10 == 0 || a & 8 != 0 {
            return None;
        }
        let length = usize::try_from(u32::from_le_bytes([a, b, c, 0]) >> 5).ok()?;
        let dimensions = if a & 1 == 0 {
            let &[0x9d, 1, 0x2a, wl, wh, hl, hh, ..] = data.get(3..)? else {
                return None;
            };
            let width = u16::from_le_bytes([wl, wh]) & 0x3fff;
            let height = u16::from_le_bytes([hl, hh]) & 0x3fff;
            if width == 0 || height == 0 {
                return None;
            }
            Some((width, height))
        } else {
            None
        };
        let header = if dimensions.is_some() { 10 } else { 3 };
        let end = length.checked_add(header)?;
        if length == 0 || end >= data.len() {
            return None;
        }
        let count = coefficient_partitions(data.get(header..end)?, dimensions.is_some())?;
        if usize::from(partition) > count {
            return None;
        }
        // A flat RTP stream has no partition offsets to compare, but its
        // coded size table must still fit the assembled frame on both legs.
        let explicit = (partition != 0).then_some(&labels[..]);
        check_partitions(explicit, &data, end, count)?;
        Some(Self { data, dimensions })
    }

    /// Recheck the normalized payload against the private descriptor before a splice.
    pub fn receive<'a>(
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        entry: bool,
        max_bytes: usize,
    ) -> Option<Self> {
        let frame = Self::parse(packets, max_bytes, true)?;
        (frame.dimensions.is_some() == entry).then_some(frame)
    }

    /// A continuation inherits the slot's previous verified configuration.
    pub fn entry_dimensions(&self) -> Option<(u16, u16)> {
        self.dimensions
    }

    pub fn packetize(&self, budget: PacketBudget) -> Result<Vec<Bytes>, PacketizeError> {
        let partitions = [self.data.as_slice()];
        if self
            .data
            .len()
            .div_ceil(budget.payload_bytes().saturating_sub(1).max(1))
            > usize::from(u16::MAX)
        {
            return Err(PacketizeError::TooLarge);
        }
        Ok(vp8::packetize(budget, 0, 0, &partitions)?
            .map(|packet| Bytes::from(packet.payload))
            .collect())
    }
}

// PIDs are monotone. Only the first and last packet offsets for each PID
// are needed, even when a packet spans several partitions.
#[derive(Clone, Copy)]
struct Label {
    first: usize,
    last: usize,
    start: bool,
}

fn check_partitions(
    labels: Option<&[Option<Label>]>,
    data: &[u8],
    table: usize,
    count: usize,
) -> Option<()> {
    let mut offset = table.checked_add(count.checked_sub(1)?.checked_mul(3)?)?;
    let (sizes, _) = data.get(table..offset)?.as_chunks::<3>();
    let mut sizes = sizes.iter();
    if let Some(labels) = labels
        && labels.first()?.as_ref()?.last >= offset
    {
        return None;
    }
    for pid in 1..=count {
        let end = if pid == count {
            data.len()
        } else {
            let &[a, b, c] = sizes.next()?;
            offset.checked_add(usize::try_from(u32::from_le_bytes([a, b, c, 0])).ok()?)?
        };
        // An empty token partition cannot have a packet starting in it.
        if end > data.len() {
            return None;
        }
        if let Some(Some(label)) = labels.and_then(|labels| labels.get(pid))
            && (label.first < offset || label.last >= end || (label.start && label.first != offset))
        {
            return None;
        }
        offset = end;
    }
    Some(())
}

// RFC 6386 §§7, 9.2–9.5. Through the partition count, all coded header
// literals use probability 128. Never read past the control partition.
fn coefficient_partitions(control: &[u8], key: bool) -> Option<usize> {
    let mut bits = BitReader::new(control);
    let mut range = 255_u32;
    let mut value = bits.read_bits(8).ok()?;
    if value >= range {
        return None;
    }
    let mut literal = |width: usize| {
        let mut result = 0_u32;
        for _ in 0..width {
            if range < 128 {
                range <<= 1;
                value = (value << 1) | bits.read_bit().ok()?;
            }
            let split = range.div_ceil(2);
            result <<= 1;
            if value >= split {
                range = range.strict_sub(split);
                value = value.strict_sub(split);
                result |= 1;
            } else {
                range = split;
            }
        }
        Some(result)
    };
    if key {
        literal(2)?; // color space and clamping
    }
    if literal(1)? != 0 {
        let update_map = literal(1)? != 0;
        if literal(1)? != 0 {
            literal(1)?; // segment feature mode
            for width in [8, 7] {
                for _ in 0..4 {
                    if literal(1)? != 0 {
                        literal(width)?;
                    }
                }
            }
        }
        if update_map {
            for _ in 0..3 {
                if literal(1)? != 0 {
                    literal(8)?;
                }
            }
        }
    }
    literal(10)?; // filter type, level and sharpness
    if literal(1)? != 0 && literal(1)? != 0 {
        for _ in 0..8 {
            if literal(1)? != 0 {
                literal(7)?; // signed reference and mode deltas
            }
        }
    }
    Some(1 << literal(2)?)
}

#[cfg(test)]
mod tests;
