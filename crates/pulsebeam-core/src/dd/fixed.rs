//! Fabric Appendix D: the fixed structure is known only to the two video edges.
//! Transit uses the ordinary explicit DTIs without interpreting this structure.

use super::{
    bits::{BitReader, BitWriter},
    read_mandatory,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    pub slot: u8,
    pub number: u16,
    /// None denotes an entry picture. A continuation requires the previous AU in this slot.
    pub distance: Option<u16>,
}

impl Picture {
    pub const TARGETS: u8 = 3;

    pub fn encode(self, start: bool, end: bool, out: &mut [u8; 7]) -> Option<usize> {
        if self.slot >= Self::TARGETS || matches!(self.distance, Some(0 | 4097..)) {
            return None;
        }
        let mut bits = BitWriter::new(out);
        bits.write_bit(start).ok()?;
        bits.write_bit(end).ok()?;
        bits.write_bits(self.slot.into(), 5).ok()?;
        bits.write_bit(self.distance.is_some()).ok()?;
        bits.write_bits(self.number.into(), 16).ok()?;
        let custom = self.distance.filter(|&d| d != 3);
        bits.write_bits(if custom.is_some() { 0b00110 } else { 0b00100 }, 5)
            .ok()?;
        for target in 0..Self::TARGETS {
            let dti = match (target == self.slot, self.distance) {
                (false, _) => 0,
                (true, None) => 2,
                (true, Some(_)) => 3,
            };
            bits.write_bits(dti, 2).ok()?;
        }
        if let Some(d) = custom {
            let nibbles = match d {
                1..=16 => 1,
                17..=256 => 2,
                _ => 3,
            };
            bits.write_bits(nibbles, 2).ok()?;
            bits.write_bits(u32::from(d.checked_sub(1)?), nibbles << 2)
                .ok()?;
            bits.write_bits(0, 2).ok()?;
        }
        Some(bits.finish())
    }

    /// Return the AU identity and start flag. The end flag must match the RTP marker.
    pub fn decode(targets: u8, marker: bool, raw: &[u8]) -> Option<(Self, bool)> {
        if targets != Self::TARGETS || !(5..=7).contains(&raw.len()) {
            return None;
        }
        let header = read_mandatory(raw).ok()?;
        if header.end_of_frame != marker || header.template_id >= 6 {
            return None;
        }
        let slot = header.template_id >> 1;
        let entry = header.template_id & 1 == 0;
        let mut bits = BitReader::with_offset(raw, 24);
        let flags = bits.read_bits(5).ok()?;
        for target in 0..Self::TARGETS {
            let expected = match (target == slot, entry) {
                (false, _) => 0,
                (true, true) => 2,
                (true, false) => 3,
            };
            if bits.read_bits(2).ok()? != expected {
                return None;
            }
        }
        let distance = match (entry, flags) {
            (true, 0b00100) => None,
            (false, 0b00100) => Some(3),
            (false, 0b00110) => {
                let nibbles = bits.read_bits(2).ok()?;
                let delta = bits.read_bits_u16(nibbles << 2).ok()?;
                if !matches!(
                    (nibbles, delta),
                    (1, 0..=15) | (2, 16..=255) | (3, 256..=4095)
                ) || delta == 2
                    || bits.read_bits(2).ok()? != 0
                {
                    return None;
                }
                Some(delta.checked_add(1)?)
            }
            _ => return None,
        };
        let padding = u32::try_from(bits.remaining()).ok()?;
        if padding >= 8 || bits.read_bits(padding).ok()? != 0 {
            return None;
        }
        Some((
            Self {
                slot,
                number: header.frame_number,
                distance,
            },
            header.start_of_frame,
        ))
    }
}

#[cfg(test)]
mod tests;
