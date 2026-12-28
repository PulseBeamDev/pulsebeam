use super::{
    Layer, Limits,
    references::{History, Reference},
};
use crate::{
    dd::bits::BitReader,
    media::av1::sequence::{Sequence, flag, size},
};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Dimensions {
    width: u32,
    height: u32,
    render_width: u32,
    render_height: u32,
}

impl Dimensions {
    // AV1 A.3: constrain the upscaled luma area and axes. Undefined
    // levels and the unbounded maximum-parameters level are not PT 110.
    fn fits_level(self, level: u8) -> bool {
        let (area, width, height) = match level {
            0 => (147_456, 2048, 1152),
            1 => (278_784, 2816, 1584),
            4 => (665_856, 4352, 2448),
            5 => (1_065_024, 5504, 3096),
            8 | 9 => (2_359_296, 6144, 3456),
            12..=15 => (8_912_896, 8192, 4352),
            16..=19 => (35_651_584, 16384, 8704),
            _ => return false,
        };
        self.width <= width && self.height <= height && self.width.strict_mul(self.height) <= area
    }

    fn read(
        b: &mut BitReader<'_>,
        sequence: Sequence,
        limits: Limits,
        references: &[Self],
        override_size: bool,
        resilient: bool,
    ) -> Option<Self> {
        let mut inherited = None;
        if override_size && !resilient {
            for &reference in references {
                if flag(b)? {
                    inherited = Some(reference);
                    break;
                }
            }
        }
        let mut picture = if let Some(previous) = inherited {
            previous
        } else {
            let (width, height) = if override_size {
                (
                    size(b, sequence.width_bits)?,
                    size(b, sequence.height_bits)?,
                )
            } else {
                (sequence.width, sequence.height)
            };
            Self {
                width,
                height,
                render_width: width,
                render_height: height,
            }
        };
        if picture.width > sequence.width
            || picture.height > sequence.height
            || !picture.fits_level(sequence.required.level_idx)
        {
            return None;
        }

        // Only the upscaled size is inherited. Recompute the coded width
        // with this frame's denominator, including AV1's rounding step.
        let coded = if sequence.superres && flag(b)? {
            let denom = b.read_bits(3).ok()?.strict_add(9);
            picture
                .width
                .strict_mul(8)
                .strict_add(denom / 2)
                .checked_div(denom)?
        } else {
            picture.width
        };
        if inherited.is_none() && flag(b)? {
            picture.render_width = size(b, 16)?;
            picture.render_height = size(b, 16)?;
        }
        let scales = |actual: u32, previous: u32| {
            actual.strict_mul(2) >= previous && actual <= previous.strict_mul(16)
        };
        (coded >= 16
            && picture.height >= 16
            && picture.render_width <= limits.width
            && picture.render_height <= limits.height
            && references
                .iter()
                .all(|r| scales(coded, r.width) && scales(picture.height, r.height)))
        .then_some(picture)
    }
}

impl Sequence {
    pub(super) fn independent(body: &[u8]) -> Option<Self> {
        let sequence = Self::read(body)?;
        let op = sequence.operating_point;
        if sequence.required.profile != 0
            || sequence.reduced
            || sequence.decoder_model
            || sequence.multiple_points
            || op != 0 && (op >> 8 != 1 || op & 1 == 0)
        {
            return None;
        }
        Some(sequence)
    }

    pub(super) fn check(
        self,
        body: &[u8],
        entry: bool,
        layer: Option<Layer>,
        limits: Limits,
        history: &mut History,
    ) -> Option<()> {
        let temporal = layer.map_or(0, |l| l.temporal_id);
        if self.width > limits.width
            || self.height > limits.height
            || self.required.level_idx > limits.level
            || self.required.tier != 0 && !limits.high_tier
            || self.ten_bit && !limits.ten_bit
            || self.monochrome && !limits.monochrome
            || self.still && !entry
            || entry && temporal != 0
            || layer.is_some() != (self.operating_point != 0)
            || self.operating_point != 0 && self.operating_point & (1 << temporal) == 0
        {
            return None;
        }
        let mut b = BitReader::new(body);
        if flag(&mut b)? || b.read_bits(2).ok()? != u32::from(!entry) || !flag(&mut b)? {
            return None;
        }
        let resilient = entry || flag(&mut b)?;
        b.skip(1).ok()?;
        let screen = match self.screen_tools {
            Some(value) => value,
            None => flag(&mut b)?,
        };
        if screen && self.integer_mv.is_none() {
            b.skip(1).ok()?;
        }
        let id = b.read_bits(self.id_bits).ok()?;
        let override_size = flag(&mut b)?;
        let mut current = Reference {
            id,
            hint: b.read_bits(self.order_bits).ok()?,
            temporal,
            valid: true,
            dimensions: Dimensions::default(),
        };
        if !resilient {
            b.skip(3).ok()?;
        }
        let (refresh, selected) = if entry {
            (u8::MAX, None)
        } else {
            let refresh = b.read_bits_u8(8).ok()?;
            (
                refresh,
                Some(history.select(&mut b, self, current, resilient)?),
            )
        };
        current.dimensions = Dimensions::read(
            &mut b,
            self,
            limits,
            selected.as_ref().map_or(&[], |r| r.as_slice()),
            override_size,
            resilient,
        )?;
        // An OBU_FRAME must still have coded data beyond the uncompressed prefix.
        if b.remaining() < 8 {
            return None;
        }
        history.refresh(current, refresh);
        Some(())
    }
}
