//! AV1 sequence_header_obu(), shared by native and independent encodings.
use crate::dd::bits::BitReader;

/// The three AV1 receiver ceilings in RTP Payload Format for AV1 §7.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuration {
    pub profile: u8,
    pub level_idx: u8,
    pub tier: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct Sequence {
    pub required: Configuration,
    pub still: bool,
    pub reduced: bool,
    pub decoder_model: bool,
    pub multiple_points: bool,
    pub operating_point: u32,
    pub ten_bit: bool,
    pub monochrome: bool,
    pub width: u32,
    pub height: u32,
    pub width_bits: u32,
    pub height_bits: u32,
    pub id_bits: u32,
    pub delta_bits: usize,
    pub order_bits: u32,
    pub screen_tools: Option<bool>,
    pub integer_mv: Option<bool>,
    pub superres: bool,
}

pub fn flag(bits: &mut BitReader<'_>) -> Option<bool> {
    Some(bits.read_bit().ok()? != 0)
}
fn choice(bits: &mut BitReader<'_>) -> Option<Option<bool>> {
    if flag(bits)? {
        Some(None)
    } else {
        Some(Some(flag(bits)?))
    }
}
pub fn size(bits: &mut BitReader<'_>, width: u32) -> Option<u32> {
    bits.read_bits(width).ok()?.checked_add(1)
}

fn decoder_delay_bits(b: &mut BitReader<'_>) -> Option<Option<usize>> {
    if !flag(b)? {
        return Some(None);
    }
    if b.read_bits(32).ok()? == 0 || b.read_bits(32).ok()? == 0 {
        return None;
    }
    if flag(b)? {
        let mut zeros = 0_usize;
        while !flag(b)? {
            zeros = zeros.checked_add(1)?;
            if zeros > 31 {
                return None;
            }
        }
        b.skip(zeros).ok()?;
    }
    if !flag(b)? {
        return Some(None);
    }
    let bits = usize::from(b.read_bits_u8(5).ok()?) + 1;
    if b.read_bits(32).ok()? == 0 {
        return None;
    }
    b.skip(10).ok()?;
    Some(Some(bits))
}

impl Sequence {
    pub fn read(body: &[u8]) -> Option<Self> {
        let mut b = BitReader::new(body);
        let profile = b.read_bits_u8(3).ok()?;
        let still = flag(&mut b)?;
        let reduced = flag(&mut b)?;
        if profile > 2 || reduced && !still {
            return None;
        }
        let delay_bits = if reduced {
            None
        } else {
            decoder_delay_bits(&mut b)?
        };
        let delay = !reduced && flag(&mut b)?;
        let last = if reduced { 0 } else { b.read_bits(5).ok()? };
        let mut operating_point = 0;
        let mut level_idx = 0;
        let mut tier = 0;
        for index in 0..=last {
            let op = if reduced { 0 } else { b.read_bits(12).ok()? };
            // RTP §5 requires successively nested operating points.
            if index != 0 && op & operating_point != op {
                return None;
            }
            operating_point = op;
            let level = b.read_bits_u8(5).ok()?;
            if (24..31).contains(&level) {
                return None;
            }
            level_idx = level_idx.max(level);
            if !reduced && level > 7 {
                tier = tier.max(b.read_bits_u8(1).ok()?);
            }
            if let Some(bits) = delay_bits
                && flag(&mut b)?
            {
                b.skip(bits.checked_mul(2)?.checked_add(1)?).ok()?;
            }
            if delay && flag(&mut b)? && b.read_bits(4).ok()? > 9 {
                return None;
            }
        }
        let width_bits = size(&mut b, 4)?;
        let height_bits = size(&mut b, 4)?;
        let width = size(&mut b, width_bits)?;
        let height = size(&mut b, height_bits)?;
        let (id_bits, delta_bits) = if !reduced && flag(&mut b)? {
            let delta = b.read_bits(4).ok()?.checked_add(2)?;
            let total = delta.checked_add(size(&mut b, 3)?)?;
            if total > 16 {
                return None;
            }
            (total, usize::try_from(delta).ok()?)
        } else {
            (0, 0)
        };
        b.skip(3).ok()?;
        let (order_bits, screen_tools, integer_mv) = if reduced {
            (0, None, None)
        } else {
            b.skip(4).ok()?;
            let order = flag(&mut b)?;
            if order {
                b.skip(2).ok()?;
            }
            let screen_tools = choice(&mut b)?;
            let integer_mv = if screen_tools == Some(false) {
                Some(false)
            } else {
                choice(&mut b)?
            };
            let order_bits = if order { size(&mut b, 3)? } else { 0 };
            (order_bits, screen_tools, integer_mv)
        };
        let superres = flag(&mut b)?;
        b.skip(2).ok()?;
        let (ten_bit, monochrome) = color_config(&mut b, profile)?;
        b.skip(1).ok()?;
        if !flag(&mut b)?
            || b.remaining() > 7
            || b.read_bits(u32::try_from(b.remaining()).ok()?).ok()? != 0
        {
            return None;
        }
        Some(Self {
            required: Configuration {
                profile,
                level_idx,
                tier,
            },
            reduced,
            decoder_model: delay_bits.is_some(),
            multiple_points: last != 0,
            operating_point,
            ten_bit,
            monochrome,
            width,
            height,
            width_bits,
            height_bits,
            id_bits,
            delta_bits,
            order_bits,
            screen_tools,
            integer_mv,
            superres,
            still,
        })
    }
}

fn color_config(b: &mut BitReader<'_>, profile: u8) -> Option<(bool, bool)> {
    let high_depth = flag(b)?;
    let twelve_bit = profile == 2 && high_depth && flag(b)?;
    let monochrome = profile != 1 && flag(b)?;
    let description = if flag(b)? {
        b.read_bits(24).ok()?
    } else {
        0x020202
    };
    if monochrome {
        b.skip(1).ok()?;
    } else {
        let (sub_x, sub_y) = if description == 0x010d00 {
            if profile != 1 && !twelve_bit {
                return None;
            }
            (false, false)
        } else {
            b.skip(1).ok()?;
            match profile {
                0 => (true, true),
                2 if twelve_bit => {
                    let x = flag(b)?;
                    (x, x && flag(b)?)
                }
                2 => (true, false),
                _ => (false, false),
            }
        };
        if sub_x && sub_y && b.read_bits(2).ok()? == 3 || description & 255 == 0 && sub_x {
            return None;
        }
        b.skip(1).ok()?;
    }
    Some((high_depth && !twelve_bit, monochrome))
}
