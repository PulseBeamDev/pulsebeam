use crate::dd::bits::BitReader;
use std::borrow::Cow;

pub(super) mod references;
use references::{Marking, References};

pub(super) fn unescape(bytes: &[u8]) -> Option<Cow<'_, [u8]>> {
    if bytes.last().copied()? == 0 {
        return None;
    }
    let mut data = None;
    let mut zeros = 0_u8;
    for (i, &byte) in bytes.iter().enumerate() {
        if zeros == 2 && byte <= 3 {
            if byte != 3 || *bytes.get(i.checked_add(1)?)? > 3 {
                return None;
            }
            if data.is_none() {
                data = Some(bytes.get(..i)?.to_vec());
            }
            zeros = 0;
            continue;
        }
        if let Some(out) = &mut data {
            out.push(byte);
        }
        zeros = if byte == 0 { zeros.checked_add(1)? } else { 0 };
    }
    Some(data.map_or(Cow::Borrowed(bytes), Cow::Owned))
}

pub(super) fn sei(mut bytes: &[u8]) -> Option<()> {
    fn field(bytes: &mut &[u8]) -> Option<usize> {
        let mut value = 0_usize;
        loop {
            let (&b, rest) = bytes.split_first()?;
            *bytes = rest;
            value = value.checked_add(usize::from(b))?;
            if b != 255 {
                return Some(value);
            }
        }
    }
    loop {
        field(&mut bytes)?;
        let size = field(&mut bytes)?;
        bytes = bytes.get(size..)?;
        if bytes == [0x80] {
            return Some(());
        }
    }
}

struct Bits<'a>(BitReader<'a>);
impl Bits<'_> {
    fn read(&mut self, width: u32) -> Option<u32> {
        self.0.read_bits(width).ok()
    }
    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? != 0)
    }
    fn ue(&mut self, max: u32) -> Option<u32> {
        let mut zeros = 0_u32;
        while !self.flag()? {
            zeros = zeros.checked_add(1)?;
            if zeros > 30 {
                return None;
            }
        }
        let value = (1_u32 << zeros)
            .checked_sub(1)?
            .checked_add(self.read(zeros)?)?;
        (value <= max).then_some(value)
    }
    fn se(&mut self, min: i32, max: i32) -> Option<i32> {
        let code = self.ue(i32::MAX as u32)?;
        let magnitude = i32::try_from(code.div_ceil(2)).ok()?;
        let value = if code & 1 == 0 {
            magnitude.checked_neg()?
        } else {
            magnitude
        };
        (min..=max).contains(&value).then_some(value)
    }
    fn trailing(&mut self) -> Option<()> {
        let n = u32::try_from(self.0.remaining()).ok()?;
        if !(1..=8).contains(&n) || !self.flag()? || self.read(n.checked_sub(1)?)? != 0 {
            return None;
        }
        Some(())
    }
    fn vui(
        &mut self,
        refs: u32,
        max_dpb_frames: u32,
        macroblocks: u32,
        max_mbps: u32,
    ) -> Option<()> {
        if self.flag()? {
            match self.read(8)? {
                0..=16 => (),
                255 if self.read(16)? != 0 && self.read(16)? != 0 => (),
                _ => return None,
            }
        }
        if self.flag()? {
            self.flag()?;
        }
        if self.flag()? {
            if self.read(3)? > 5 {
                return None;
            }
            self.flag()?;
            if self.flag()? {
                self.read(24)?;
            }
        }
        if self.flag()? {
            self.ue(5)?;
            self.ue(5)?;
        }
        if self.flag()? {
            let ticks = u64::from(self.read(32)?);
            let scale = u64::from(self.read(32)?);
            let fixed = self.flag()?;
            // E.2.1, Table E-6: two ticks per progressive picture without
            // pic_struct. A variable-rate time base doesn't imply a cadence.
            if ticks == 0
                || scale == 0
                || (fixed
                    && scale.strict_mul(u64::from(macroblocks))
                        > ticks.strict_mul(2).strict_mul(u64::from(max_mbps)))
            {
                return None;
            }
        }
        // HRD timing and display-field repetition are outside this binding.
        if self.read(3)? != 0 {
            return None;
        }
        if self.flag()? {
            self.flag()?;
            for _ in 0..4 {
                self.ue(16)?;
            }
            self.ue(0)?;
            if self.ue(max_dpb_frames)? < refs {
                return None;
            }
        }
        Some(())
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Sps {
    id: u32,
    pub level: u8,
    pub width: u32,
    pub height: u32,
    macroblocks: u32,
    refs: u32,
    frame_bits: u32,
    gaps: bool,
    poc_bits: Option<u32>,
}

/// H.264 Annex A, Table A-1: (MaxFS, MaxDpbMbs, MaxMBPS).
pub(super) fn level_limits(level: u8, constraints: u8) -> Option<(u32, u32, u32)> {
    Some(match level {
        10 => (99, 396, 1485),
        11 if constraints & 16 != 0 => (99, 396, 1485),
        11 => (396, 900, 3000),
        12 => (396, 2376, 6000),
        13 | 20 => (396, 2376, 11880),
        21 => (792, 4752, 19800),
        22 => (1620, 8100, 20250),
        30 => (1620, 8100, 40500),
        31 => (3600, 18000, 108000),
        32 => (5120, 20480, 216000),
        40 | 41 => (8192, 32768, 245760),
        42 => (8704, 34816, 522240),
        50 => (22080, 110400, 589824),
        51 => (36864, 184320, 983040),
        52 => (36864, 184320, 2073600),
        60 => (139264, 696320, 4177920),
        61 => (139264, 696320, 8355840),
        62 => (139264, 696320, 16711680),
        _ => return None,
    })
}

impl Sps {
    pub fn read(rbsp: &[u8]) -> Option<Self> {
        let &[66, constraints, level, ref rest @ ..] = rbsp else {
            return None;
        };
        if constraints & 0x43 != 0x40 {
            return None;
        }
        let (max_fs, max_dpb_mbs, max_mbps) = level_limits(level, constraints)?;
        let mut b = Bits(BitReader::new(rest));
        let id = b.ue(31)?;
        let frame_bits = b.ue(12)?.checked_add(4)?;
        let poc_bits = match b.ue(2)? {
            0 => Some(b.ue(12)?.checked_add(4)?),
            2 => None,
            _ => return None,
        };
        let refs = b.ue(16)?;
        let gaps = b.flag()?;
        // Annex A limits apply to the coded picture before display cropping.
        let max_axis_minus_one = max_fs.strict_mul(8).isqrt().strict_sub(1);
        let columns = b.ue(max_axis_minus_one)?.checked_add(1)?;
        let rows = b.ue(max_axis_minus_one)?.checked_add(1)?;
        let macroblocks = columns.checked_mul(rows)?;
        let max_dpb_frames = max_dpb_mbs.checked_div(macroblocks)?.min(16);
        if macroblocks > max_fs || refs > max_dpb_frames || !b.flag()? {
            return None;
        }
        b.flag()?;
        let cropped = b.flag()?;
        let mut dimension = |blocks: u32| {
            let full = blocks.checked_mul(16)?;
            if !cropped {
                return Some(full);
            }
            let crop = b.ue(full)?.checked_add(b.ue(full)?)?.checked_mul(2)?;
            full.checked_sub(crop).filter(|&v| v != 0)
        };
        let width = dimension(columns)?;
        let height = dimension(rows)?;
        if b.flag()? {
            // A.3.1(b) also bounds the cadence of small pictures.
            let max_fps = if level >= 60 { 300 } else { 172 };
            let rate_limit = max_mbps.min(macroblocks.strict_mul(max_fps));
            b.vui(refs, max_dpb_frames, macroblocks, rate_limit)?;
        }
        b.trailing()?;
        Some(Self {
            id,
            level,
            width,
            height,
            macroblocks,
            refs,
            frame_bits,
            gaps,
            poc_bits,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Parameters {
    pub sps: Sps,
    id: u32,
    bottom_delta: bool,
    default_active: u32,
    deblock: bool,
    qp: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Slice {
    pub idr: Option<u32>,
    frame: u32,
    reference: bool,
    poc: u32,
    delta: i32,
}

// H.264 §§7.4.2.4 and 7.4.3. These constraints apply across slices,
// but slice type is not itself part of coded picture identity.
#[derive(Default)]
pub(super) struct SliceTypes {
    pub primary: Option<u8>,
    intra: bool,
    predicted: bool,
    uniform: bool,
}

impl SliceTypes {
    fn observe(&mut self, slice_type: u32, can_predict: bool) -> Option<bool> {
        let inter = match slice_type {
            0 | 5 if can_predict => true,
            2 | 7 => false,
            _ => return None,
        };
        self.intra |= !inter;
        self.predicted |= inter;
        self.uniform |= slice_type >= 5;
        if (self.uniform && self.intra && self.predicted)
            || matches!(self.primary, Some(3 | 4))
            || (inter && matches!(self.primary, Some(0 | 5)))
        {
            return None;
        }
        Some(inter)
    }
}

impl Parameters {
    pub fn read(sps: Sps, rbsp: &[u8]) -> Option<Self> {
        let mut b = Bits(BitReader::new(rbsp));
        let id = b.ue(255)?;
        if b.ue(31)? != sps.id || b.flag()? {
            return None;
        }
        let bottom_delta = b.flag()?;
        b.ue(0)?; // no flexible macroblock ordering
        let default_active = b.ue(31)?.strict_add(1);
        b.ue(31)?;
        if b.read(3)? != 0 {
            return None;
        }
        let qp = b.se(-26, 25)?.checked_add(26)?;
        b.se(-26, 25)?;
        b.se(-12, 12)?;
        let deblock = b.flag()?;
        b.flag()?;
        if b.flag()? {
            return None;
        }
        b.trailing()?;
        Some(Self {
            sps,
            id,
            bottom_delta,
            default_active,
            deblock,
            qp,
        })
    }

    pub fn slice(
        self,
        rbsp: &[u8],
        reference: bool,
        entry: bool,
        types: &mut SliceTypes,
        references: &mut References,
    ) -> Option<(u32, Slice, Marking)> {
        let mut b = Bits(BitReader::new(rbsp));
        let mb = b.ue(self.sps.macroblocks.checked_sub(1)?)?;
        let inter = types.observe(b.ue(9)?, !entry && self.sps.refs != 0)?;
        if b.ue(255)? != self.id {
            return None;
        }
        let frame = b.read(self.sps.frame_bits)?;
        let idr = if entry {
            if !reference || frame != 0 {
                return None;
            }
            Some(b.ue(65535)?)
        } else {
            None
        };
        let mut slice = Slice {
            idr,
            frame,
            reference,
            poc: 0,
            delta: 0,
        };
        if let Some(width) = self.sps.poc_bits {
            slice.poc = b.read(width)?;
            if self.bottom_delta {
                slice.delta = b.se(i32::MIN, i32::MAX)?;
            }
        }
        if mb == 0 && !entry {
            references.infer_gaps(self.sps, frame)?;
        }
        if inter {
            let active = if b.flag()? {
                b.ue(31)?.strict_add(1)
            } else {
                self.default_active
            };
            references.check_list(&mut b, self.sps, frame, active)?;
        }
        let marking = Marking::read(&mut b, self.sps, slice)?;
        let qp = self.qp.checked_add(b.se(-51, 51)?)?;
        if !(0..=51).contains(&qp) {
            return None;
        }
        if self.deblock && b.ue(2)? != 1 {
            b.se(-6, 6)?;
            b.se(-6, 6)?;
        }
        let trailing = rbsp.last()?.trailing_zeros().checked_add(1)?;
        (b.0.remaining() > usize::try_from(trailing).ok()?).then_some((mb, slice, marking))
    }
}
