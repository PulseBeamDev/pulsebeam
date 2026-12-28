//! Fabric Appendix D: one shown profile-0 VP9 frame, without spatial prediction.

use crate::{
    dd::bits::BitReader,
    media::{
        PacketBudget, PacketizeError,
        vp9::{self, Descriptor, References},
    },
};
use bytes::Bytes;

pub fn starts_frame(payload: &[u8]) -> bool {
    Descriptor::parse(payload).is_some_and(|(d, _)| d.frame_start)
}

type Dimensions = (u16, u16);

#[derive(Clone, Copy, Debug)]
pub(super) struct History([Dimensions; 8]);

#[derive(Clone, Copy, Debug)]
enum Size {
    Explicit(Dimensions),
    Inherited(u8),
}

#[derive(Debug)]
struct Header {
    refresh: u8,
    references: [u8; 3],
    size: Size,
}

#[derive(Debug)]
pub struct Frame {
    data: Vec<u8>,
    predicted: bool,
    header: Header,
    signaled_size: Option<Dimensions>,
}

impl Frame {
    /// Input is a contiguous range of packets with the same extended timestamp.
    pub fn inspect<'a>(
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        max_bytes: usize,
    ) -> Option<Self> {
        Self::parse(packets, max_bytes, None)
    }

    pub fn receive<'a>(
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        entry: bool,
        max_bytes: usize,
    ) -> Option<Self> {
        Self::parse(packets, max_bytes, Some(entry))
    }

    fn parse<'a>(
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
        max_bytes: usize,
        normalized_entry: Option<bool>,
    ) -> Option<Self> {
        let mut data = Vec::new();
        let mut fields = None;
        let mut signaled_size = None;
        let mut ended = false;
        for (payload, marker) in packets {
            if ended {
                return None;
            }
            let (d, body) = Descriptor::parse(payload)?;
            if d.frame_start != data.is_empty()
                || d.frame_end != marker
                || d.layer.is_some_and(|layer| {
                    layer.spatial_id != 0
                        || layer.depends_on_lower_spatial
                        || (!d.predicted && layer.temporal_id != 0)
                })
                || normalized_entry.is_some_and(|entry| {
                    d.predicted == entry || payload.first().is_none_or(|flags| flags & !0x4c != 0)
                })
            {
                return None;
            }
            if let Some(ss) = d.scalability {
                if !d.frame_start || ss.spatial_layers != 1 || d.picture_id.is_none() {
                    return None;
                }
                if let Some(resolutions) = ss.resolutions {
                    let &(width, height) = resolutions.first()?;
                    if width == 0 || height == 0 {
                        return None;
                    }
                    signaled_size = Some((width, height));
                }
            }
            let current = (
                d.predicted,
                d.picture_id,
                d.layer,
                d.references,
                d.not_reference_for_upper_spatial,
            );
            if fields.replace(current).is_some_and(|old| old != current)
                || data.len().checked_add(body.len())? > max_bytes
            {
                return None;
            }
            data.extend_from_slice(body);
            ended = marker;
        }
        if !ended || has_superframe_index(&data) {
            return None;
        }
        let predicted = fields?.0;
        let header = inspect_header(&data, predicted)?;
        if let (Size::Explicit(actual), Some(declared)) = (header.size, signaled_size)
            && actual != declared
        {
            return None;
        }
        Some(Self {
            data,
            predicted,
            header,
            signaled_size,
        })
    }

    pub fn entry_dimensions(&self) -> Option<(u16, u16)> {
        match self.header.size {
            Size::Explicit(size) if !self.predicted => Some(size),
            _ => None,
        }
    }

    pub(super) fn next_history(
        &self,
        previous: Option<History>,
        limits: Dimensions,
    ) -> Option<History> {
        let header = &self.header;
        let dimensions = match header.size {
            Size::Inherited(slot) => *previous?.0.get(usize::from(slot))?,
            Size::Explicit(size) => size,
        };
        let (width, height) = dimensions;
        if width > limits.0
            || height > limits.1
            || self.signaled_size.is_some_and(|s| s != dimensions)
        {
            return None;
        }
        if !self.predicted {
            return Some(History([dimensions; 8]));
        }
        let mut slots = previous?.0;
        // VP9 §7.2.5 requires one selected reference satisfying both axes.
        let scales = |actual: u16, reference: u16| {
            let (a, r) = (u32::from(actual), u32::from(reference));
            a.strict_mul(2) >= r && a <= r.strict_mul(16)
        };
        if !header.references.iter().any(|&index| {
            slots
                .get(usize::from(index))
                .is_some_and(|&(w, h)| scales(width, w) && scales(height, h))
        }) {
            return None;
        }
        for (i, slot) in slots.iter_mut().enumerate() {
            if header.refresh & (1 << i) != 0 {
                *slot = dimensions;
            }
        }
        Some(History(slots))
    }

    pub fn packetize(&self, budget: PacketBudget) -> Result<Vec<Bytes>, PacketizeError> {
        let descriptor = Descriptor {
            predicted: self.predicted,
            picture_id: None,
            layer: None,
            references: References::Structured {
                tl0_picture_index: None,
            },
            frame_start: true,
            frame_end: true,
            scalability: None,
            not_reference_for_upper_spatial: false,
        };
        let packets = vp9::packetize(budget, 0, 0, true, &descriptor, &self.data)?;
        if self
            .data
            .len()
            .div_ceil(budget.payload_bytes().strict_sub(1))
            > usize::from(u16::MAX)
        {
            return Err(PacketizeError::TooLarge);
        }
        Ok(packets.map(|packet| Bytes::from(packet.payload)).collect())
    }
}

fn has_superframe_index(data: &[u8]) -> bool {
    let Some(&marker) = data.last() else {
        return false;
    };
    if marker & 0xe0 != 0xc0 {
        return false;
    }
    let frames = usize::from(marker & 7).strict_add(1);
    let width = usize::from((marker >> 3) & 3).strict_add(1);
    let size = frames.strict_mul(width).strict_add(2);
    data.len().checked_sub(size).and_then(|i| data.get(i)) == Some(&marker)
}

fn size(bits: &mut BitReader<'_>) -> Option<(u16, u16)> {
    Some((
        bits.read_bits_u16(16).ok()?.checked_add(1)?,
        bits.read_bits_u16(16).ok()?.checked_add(1)?,
    ))
}

fn inspect_header(data: &[u8], predicted: bool) -> Option<Header> {
    let mut bits = BitReader::new(data);
    // Frame marker 10, profile 00, show_existing_frame 0.
    if bits.read_bits(5).ok()? != 0b10000
        || (bits.read_bit().ok()? != 0) != predicted
        || bits.read_bit().ok()? == 0
    {
        return None;
    }
    let resilient = bits.read_bit().ok()? != 0;
    let mut refresh = u8::MAX;
    let mut references = [0; 3];
    let mut inherited = None;
    if predicted {
        if !resilient {
            bits.skip(2).ok()?;
        }
        refresh = bits.read_bits_u8(8).ok()?;
        for index in &mut references {
            *index = bits.read_bits_u8(3).ok()?;
            bits.skip(1).ok()?; // sign bias
        }
        for slot in references {
            if bits.read_bit().ok()? != 0 {
                inherited = Some(slot);
                break;
            }
        }
    } else {
        if bits.read_bits(24).ok()? != 0x498342 || bits.read_bits(3).ok()? == 7 {
            return None;
        }
        bits.skip(1).ok()?;
    }
    let size = match inherited {
        Some(slot) => Size::Inherited(slot),
        None => Size::Explicit(size(&mut bits)?),
    };
    if bits.read_bit().ok()? != 0 {
        bits.skip(32).ok()?; // render hint, not a reference size
    }
    if bits.remaining() < 8 {
        return None;
    }
    Some(Header {
        refresh,
        references,
        size,
    })
}

#[cfg(test)]
mod tests;
