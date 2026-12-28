//! Classifying H.264 RTP payloads by the NAL units they carry.
//!
//! Overflow is explicit here: `#![deny(clippy::arithmetic_side_effects)]`. A
//! STAP-A aggregate carries 16-bit lengths chosen by the sender, so every
//! `offset + size` is an offset a peer picked against a buffer it did not. With
//! `overflow-checks` off in release a wrap would not stop — it would read a
//! NAL type from the wrong place and the switcher would treat a payload as a
//! keyframe that is not one.

mod configuration;
mod refresh;
pub use configuration::ReceiverConfiguration;
pub(crate) use configuration::supports_constrained_baseline;
pub use refresh::RefreshEntry;

const NALU_TYPE_MASK: u8 = 0x1F;

const IDR_NALU_TYPE: u8 = 5;
const SPS_NALU_TYPE: u8 = 7;
const PPS_NALU_TYPE: u8 = 8;
const STAPA_NALU_TYPE: u8 = 24;
const FUA_NALU_TYPE: u8 = 28;
const FUB_NALU_TYPE: u8 = 29;

const STAPA_HEADER_SIZE: usize = 1;
const STAPA_NALU_LENGTH_SIZE: usize = 2;
const FUA_HEADER_SIZE: usize = 2;
const FUB_HEADER_SIZE: usize = 4;

const FU_START_MASK: u8 = 0x80;
const FU_END_MASK: u8 = 0x40;
const FU_RESERVED_MASK: u8 = 0x20;
const ANNEX_B_START_CODE: [u8; 4] = [0, 0, 0, 1];
pub const MAX_ACCESS_UNIT_SIZE: usize = 16 * 1024 * 1024;

const FLAG_SPS: u8 = 1 << 0;
const FLAG_PPS: u8 = 1 << 1;
const FLAG_IDR: u8 = 1 << 2;

/// A complete leading access unit delimiter identifies an AU start, not a decoder entry.
pub fn starts_with_aud(payload: &[u8]) -> bool {
    let nal = match payload {
        [h, 0, 2, nal @ ..] if h & 0x9f == STAPA_NALU_TYPE => nal.get(..2),
        _ => Some(payload),
    };
    matches!(nal, Some([9, byte]) if byte & 31 == 16)
}

/// Which of the NAL units relevant to stream switching a payload carries.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct NalFlags(u8);

impl NalFlags {
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn sps(self) -> bool {
        self.0 & FLAG_SPS != 0
    }

    #[inline]
    pub const fn pps(self) -> bool {
        self.0 & FLAG_PPS != 0
    }

    #[inline]
    pub const fn idr(self) -> bool {
        self.0 & FLAG_IDR != 0
    }

    #[inline]
    fn set(&mut self, flag: u8) {
        self.0 |= flag;
    }

    #[inline]
    fn note_nalu_type(&mut self, nalu_type: u8) {
        match nalu_type {
            IDR_NALU_TYPE => self.set(FLAG_IDR),
            SPS_NALU_TYPE => self.set(FLAG_SPS),
            PPS_NALU_TYPE => self.set(FLAG_PPS),
            _ => {}
        }
    }
}

impl std::fmt::Debug for NalFlags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts: Vec<&str> = [
            (self.sps(), "sps"),
            (self.pps(), "pps"),
            (self.idr(), "idr"),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect();
        if parts.is_empty() {
            f.write_str("NalFlags(-)")
        } else {
            write!(f, "NalFlags({})", parts.join("+"))
        }
    }
}

/// Classify a single RTP payload (no RTP header) into the NAL units it carries.
///
/// Only the FU start fragment reliably carries the original NAL type, so a
/// fragmented unit is attributed entirely to its first packet.
pub fn classify(payload: &[u8]) -> NalFlags {
    let mut flags = NalFlags::empty();
    let Some(&first) = payload.first() else {
        return flags;
    };

    match first & NALU_TYPE_MASK {
        // Single NAL unit packet or raw Annex-B NALU (types 1-23).
        1..=23 => flags.note_nalu_type(first & NALU_TYPE_MASK),

        STAPA_NALU_TYPE => {
            let _ = walk_stap(payload, |header, _| {
                flags.note_nalu_type(header & NALU_TYPE_MASK);
                Ok(())
            });
        }

        ty @ (FUA_NALU_TYPE | FUB_NALU_TYPE) => {
            let header_size = if ty == FUA_NALU_TYPE {
                FUA_HEADER_SIZE
            } else {
                FUB_HEADER_SIZE
            };
            if payload.len() < header_size {
                return flags;
            }
            let Some(&fu_header) = payload.get(1) else {
                return flags;
            };
            if fu_header & FU_START_MASK != 0 {
                flags.note_nalu_type(fu_header & NALU_TYPE_MASK);
            }
        }

        _ => {}
    }

    flags
}

/// Height declared by a progressive baseline SPS, not evidence of frame entry.
/// A mode-1 sender can carry the parameter set alone or in a STAP-A.
pub fn declared_height(payload: &[u8]) -> Option<u32> {
    match payload.first()? & NALU_TYPE_MASK {
        SPS_NALU_TYPE => baseline_height(payload),
        STAPA_NALU_TYPE => {
            let mut height = None;
            walk_stap(payload, |header, unit| {
                if header & NALU_TYPE_MASK == SPS_NALU_TYPE {
                    let value = baseline_height(unit).ok_or(DepacketizationError::InvalidStapA)?;
                    height = Some(value.max(height.unwrap_or_default()));
                }
                Ok(())
            })
            .ok()?;
            height
        }
        _ => None,
    }
}

fn baseline_height(unit: &[u8]) -> Option<u32> {
    use crate::dd::bits::BitReader;

    fn ue(bits: &mut BitReader<'_>) -> Option<u32> {
        let mut zeros = 0_u32;
        while bits.read_bit().ok()? == 0 {
            zeros = zeros.checked_add(1)?;
            if zeros > 15 {
                return None;
            }
        }
        (1_u32 << zeros)
            .checked_sub(1)?
            .checked_add(bits.read_bits(zeros).ok()?)
    }

    let [header, 66, _, _, data @ ..] = unit else {
        return None;
    };
    if header & 0x80 != 0 || header & 0x60 == 0 {
        return None;
    }
    // Only the bounded prefix through frame_cropping_flag and its offsets is needed.
    let mut rbsp = arrayvec::ArrayVec::<u8, 48>::new();
    let mut zeros = 0_u8;
    for &byte in data.iter().take(rbsp.capacity()) {
        if zeros == 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 {
            zeros.saturating_add(1)
        } else {
            0
        };
        rbsp.push(byte);
    }
    let mut bits = BitReader::new(&rbsp);
    if ue(&mut bits)? > 31 || ue(&mut bits)? > 12 {
        return None;
    }
    match ue(&mut bits)? {
        0 if ue(&mut bits)? <= 12 => (),
        2 => (),
        _ => return None,
    }
    ue(&mut bits)?; // max_num_ref_frames
    bits.read_bit().ok()?;
    let width = ue(&mut bits)?.checked_add(1)?.checked_mul(16)?;
    let height = ue(&mut bits)?.checked_add(1)?.checked_mul(16)?;
    if bits.read_bit().ok()? == 0 {
        return None;
    }
    bits.read_bit().ok()?;
    if bits.read_bit().ok()? == 0 {
        return Some(height);
    }
    let mut crop = || ue(&mut bits)?.checked_add(ue(&mut bits)?)?.checked_mul(2);
    if crop()? >= width {
        return None;
    }
    height.checked_sub(crop()?).filter(|v| *v != 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketizedChunk {
    pub payload: Vec<u8>,
    pub start_of_frame: bool,
    pub end_of_frame: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepacketizationError {
    EmptyPayload,
    InvalidNalType(u8),
    InvalidStapA,
    InvalidFuA,
    UnexpectedFuA,
    IncompleteFuA,
    UnexpectedFrameBoundary,
    AccessUnitTooLarge,
}

/// Validate a single mode 1 payload without requiring the rest of its AU.
/// A marker can end an AU only at a NAL boundary.
pub fn valid_mode_one_packet(payload: &[u8], marker: bool) -> bool {
    let Some(&indicator) = payload.first().filter(|&&byte| byte & 0x80 == 0) else {
        return false;
    };
    match indicator & NALU_TYPE_MASK {
        1..=23 => true,
        STAPA_NALU_TYPE => walk_stap(payload, |_, _| Ok(())).is_ok(),
        FUA_NALU_TYPE => {
            fu_parts(payload).is_some_and(|(header, _)| !marker || header & FU_END_MASK != 0)
        }
        _ => false,
    }
}

fn fu_parts(payload: &[u8]) -> Option<(u8, &[u8])> {
    let (&header, body) = payload.get(1..)?.split_first()?;
    let boundaries = FU_START_MASK | FU_END_MASK;
    (!body.is_empty()
        && header & boundaries != boundaries
        && header & FU_RESERVED_MASK == 0
        && (1..=23).contains(&(header & NALU_TYPE_MASK)))
    .then_some((header, body))
}

/// RFC 6184 mode 1: preserve NRI, NAL type and any existing FU boundaries.
pub fn split_payload(payload: &[u8]) -> Option<[Vec<u8>; 2]> {
    let (&header, rest) = payload.split_first()?;
    if header & 0x80 != 0 {
        return None;
    }
    let (flags, body) = match header & 31 {
        kind @ 1..=23 => (kind | 0xc0, rest),
        STAPA_NALU_TYPE => {
            let mut left = vec![STAPA_NALU_TYPE];
            let mut right = vec![STAPA_NALU_TYPE];
            walk_stap(payload, |header, unit| {
                use DepacketizationError::InvalidStapA;
                // Keep whole NALs together, with at least one on each side.
                let side = if left.len() == STAPA_HEADER_SIZE
                    || right.len() == STAPA_HEADER_SIZE
                        && left
                            .len()
                            .saturating_add(unit.len())
                            .saturating_add(STAPA_NALU_LENGTH_SIZE)
                            <= payload.len() / 2
                {
                    &mut left
                } else {
                    &mut right
                };
                let indicator = side.first_mut().ok_or(InvalidStapA)?;
                *indicator = (*indicator).max(STAPA_NALU_TYPE | (header & 0x60));
                let len = u16::try_from(unit.len()).map_err(|_| InvalidStapA)?;
                side.extend_from_slice(&len.to_be_bytes());
                side.extend_from_slice(unit);
                Ok(())
            })
            .ok()?;
            if right.len() == STAPA_HEADER_SIZE {
                return split_payload(left.get(STAPA_HEADER_SIZE + STAPA_NALU_LENGTH_SIZE..)?);
            }
            return Some([left, right]);
        }
        FUA_NALU_TYPE => fu_parts(payload)?,
        _ => return None,
    };
    if body.len() < 2 {
        return None;
    }
    let (head, tail) = body.split_at(body.len() / 2);
    let fragment = |flags, data: &[u8]| {
        let mut bytes = Vec::with_capacity(data.len().saturating_add(2));
        bytes.extend_from_slice(&[(header & 0x60) | 28, flags]);
        bytes.extend_from_slice(data);
        bytes
    };
    Some([fragment(flags & !0x40, head), fragment(flags & !0x80, tail)])
}

fn walk_stap(
    payload: &[u8],
    mut visit: impl FnMut(u8, &[u8]) -> Result<(), DepacketizationError>,
) -> Result<(), DepacketizationError> {
    use DepacketizationError::InvalidStapA;
    let mut rest = payload.get(STAPA_HEADER_SIZE..).ok_or(InvalidStapA)?;
    loop {
        let (length, data) = rest
            .split_first_chunk::<STAPA_NALU_LENGTH_SIZE>()
            .ok_or(InvalidStapA)?;
        let (unit, tail) = data
            .split_at_checked(usize::from(u16::from_be_bytes(*length)))
            .ok_or(InvalidStapA)?;
        let header = *unit.first().ok_or(InvalidStapA)?;
        if header & 0x80 != 0 || !(1..=23).contains(&(header & NALU_TYPE_MASK)) {
            return Err(InvalidStapA);
        }
        visit(header, unit)?;
        if tail.is_empty() {
            return Ok(());
        }
        rest = tail;
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub flags: NalFlags,
}

#[derive(Debug)]
pub struct Depacketizer {
    frame: Vec<u8>,
    fua: Option<(u8, usize)>,
    flags: NalFlags,
    started: bool,
    max_access_unit_size: usize,
}

impl Default for Depacketizer {
    fn default() -> Self {
        Self {
            frame: Vec::new(),
            fua: None,
            flags: NalFlags::empty(),
            started: false,
            max_access_unit_size: MAX_ACCESS_UNIT_SIZE,
        }
    }
}

impl Depacketizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_access_unit_size(max_access_unit_size: usize) -> Self {
        debug_assert!(max_access_unit_size > 0);
        Self {
            max_access_unit_size: max_access_unit_size.max(1),
            ..Self::default()
        }
    }

    pub fn reset(&mut self) {
        self.frame.clear();
        self.flags = NalFlags::empty();
        self.fua = None;
        self.started = false;
    }

    pub fn push(
        &mut self,
        payload: &[u8],
        start_of_frame: bool,
        end_of_frame: bool,
    ) -> Result<Option<AccessUnit>, DepacketizationError> {
        self.push_observed(payload, start_of_frame, end_of_frame, |_| {})
    }

    /// Report complete NALs at their transport boundaries, before any Annex B scan.
    pub(crate) fn push_observed(
        &mut self,
        payload: &[u8],
        start_of_frame: bool,
        end_of_frame: bool,
        mut observe: impl FnMut(&[u8]),
    ) -> Result<Option<AccessUnit>, DepacketizationError> {
        if start_of_frame {
            self.reset();
            self.started = true;
        } else if !self.started {
            return Err(self.fail(DepacketizationError::UnexpectedFrameBoundary));
        }
        let result = self.push_payload(payload, &mut observe);
        if let Err(error) = result {
            self.reset();
            return Err(error);
        }
        if end_of_frame {
            if self.fua.is_some() {
                self.reset();
                return Err(DepacketizationError::IncompleteFuA);
            }
            if self.frame.is_empty() {
                self.reset();
                return Err(DepacketizationError::EmptyPayload);
            }
            let frame = std::mem::take(&mut self.frame);
            self.started = false;
            return Ok(Some(AccessUnit {
                data: frame,
                flags: self.flags,
            }));
        }
        Ok(None)
    }

    fn push_payload(
        &mut self,
        payload: &[u8],
        observe: &mut impl FnMut(&[u8]),
    ) -> Result<(), DepacketizationError> {
        let Some(&indicator) = payload.first() else {
            return Err(DepacketizationError::EmptyPayload);
        };
        match indicator & NALU_TYPE_MASK {
            1..=23 => {
                if self.fua.is_some() || indicator & 0x80 != 0 {
                    return Err(DepacketizationError::UnexpectedFuA);
                }
                self.append_nal(indicator, payload)?;
                observe(payload);
            }
            STAPA_NALU_TYPE => {
                if self.fua.is_some() || indicator & 0x80 != 0 {
                    return Err(DepacketizationError::InvalidStapA);
                }
                walk_stap(payload, |header, unit| {
                    self.append_nal(header, unit)?;
                    observe(unit);
                    Ok(())
                })?;
            }
            FUA_NALU_TYPE => self.push_fua(payload, indicator, observe)?,
            FUB_NALU_TYPE => return Err(DepacketizationError::InvalidFuA),
            nalu_type => return Err(DepacketizationError::InvalidNalType(nalu_type)),
        }
        Ok(())
    }

    fn append_nal(&mut self, header: u8, bytes: &[u8]) -> Result<(), DepacketizationError> {
        self.ensure_capacity(ANNEX_B_START_CODE.len().saturating_add(bytes.len()))?;
        self.flags.note_nalu_type(header & NALU_TYPE_MASK);
        self.frame.extend_from_slice(&ANNEX_B_START_CODE);
        self.frame.extend_from_slice(bytes);
        Ok(())
    }

    fn push_fua(
        &mut self,
        payload: &[u8],
        indicator: u8,
        observe: &mut impl FnMut(&[u8]),
    ) -> Result<(), DepacketizationError> {
        let (fu_header, body) = fu_parts(payload).ok_or(DepacketizationError::InvalidFuA)?;
        let nalu_type = fu_header & NALU_TYPE_MASK;
        if indicator & 0x80 != 0 {
            return Err(DepacketizationError::InvalidFuA);
        }
        let is_start = fu_header & FU_START_MASK != 0;
        let is_end = fu_header & FU_END_MASK != 0;
        let header = (indicator & 0xe0) | nalu_type;
        if is_start && self.fua.is_none() {
            self.append_nal(header, &[header])?;
            self.fua = Some((header, self.frame.len().saturating_sub(1)));
        } else if is_start || self.fua.map(|(byte, _)| byte) != Some(header) {
            return Err(DepacketizationError::InvalidFuA);
        }
        self.ensure_capacity(body.len())?;
        self.frame.extend_from_slice(body);
        if is_end {
            let (_, start) = self.fua.take().ok_or(DepacketizationError::InvalidFuA)?;
            observe(
                self.frame
                    .get(start..)
                    .ok_or(DepacketizationError::InvalidFuA)?,
            );
        }
        Ok(())
    }

    fn fail(&mut self, error: DepacketizationError) -> DepacketizationError {
        self.reset();
        error
    }

    fn ensure_capacity(&self, additional: usize) -> Result<(), DepacketizationError> {
        let size = self
            .frame
            .len()
            .checked_add(additional)
            .ok_or(DepacketizationError::AccessUnitTooLarge)?;
        debug_assert!(size >= self.frame.len());
        if size > self.max_access_unit_size {
            return Err(DepacketizationError::AccessUnitTooLarge);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Packetizer {
    mtu: usize,
}

/// A single owned Annex-B access unit. Iteration allocates only the next RTP
/// payload; a backpressured caller can retain that payload and resume later.
pub struct Packetization {
    packetizer: Packetizer,
    access_unit: Vec<u8>,
    cursor: PacketCursor,
}

#[derive(Default)]
struct PacketCursor {
    scan: usize,
    nalu: Option<core::ops::Range<usize>>,
    next_fragment: usize,
    started: bool,
}

impl Packetizer {
    pub fn new(mtu: usize) -> Self {
        debug_assert!(
            mtu > FUA_HEADER_SIZE,
            "H.264 RTP payload budget must fit FU-A headers"
        );
        Self {
            mtu: mtu.max(FUA_HEADER_SIZE.saturating_add(1)),
        }
    }

    pub fn into_packets(self, access_unit: Vec<u8>) -> Packetization {
        Packetization {
            packetizer: self,
            access_unit,
            cursor: PacketCursor::default(),
        }
    }

    pub fn packetize(&self, access_unit: &[u8]) -> Vec<PacketizedChunk> {
        let mut cursor = PacketCursor::default();
        core::iter::from_fn(|| self.next_packet(access_unit, &mut cursor)).collect()
    }

    fn next_packet(
        &self,
        access_unit: &[u8],
        cursor: &mut PacketCursor,
    ) -> Option<PacketizedChunk> {
        if cursor.nalu.is_none() {
            cursor.nalu = next_annex_b_nalu(access_unit, &mut cursor.scan);
        }
        let nalu = access_unit.get(cursor.nalu.clone()?)?;
        let (payload, last_fragment) = if nalu.len() <= self.mtu {
            (nalu.to_vec(), true)
        } else {
            let (&header, body) = nalu.split_first()?;
            let start = cursor.next_fragment;
            let end = start
                .saturating_add(self.mtu.saturating_sub(FUA_HEADER_SIZE))
                .min(body.len());
            let fragment = body.get(start..end)?;
            let last = end == body.len();
            let mut payload = Vec::with_capacity(fragment.len().saturating_add(FUA_HEADER_SIZE));
            payload.push((header & 0xe0) | FUA_NALU_TYPE);
            payload.push(
                (header & NALU_TYPE_MASK)
                    | if start == 0 { FU_START_MASK } else { 0 }
                    | if last { FU_END_MASK } else { 0 },
            );
            payload.extend_from_slice(fragment);
            cursor.next_fragment = end;
            (payload, last)
        };
        if last_fragment {
            cursor.next_fragment = 0;
            cursor.nalu = next_annex_b_nalu(access_unit, &mut cursor.scan);
        }
        let start_of_frame = !cursor.started;
        cursor.started = true;
        Some(PacketizedChunk {
            payload,
            start_of_frame,
            end_of_frame: last_fragment && cursor.nalu.is_none(),
        })
    }
}

impl Iterator for Packetization {
    type Item = PacketizedChunk;

    fn next(&mut self) -> Option<Self::Item> {
        self.packetizer
            .next_packet(&self.access_unit, &mut self.cursor)
    }
}

fn next_annex_b_nalu(access_unit: &[u8], scan: &mut usize) -> Option<core::ops::Range<usize>> {
    while let Some((_, start)) = annex_b_start(access_unit, *scan) {
        let end = annex_b_start(access_unit, start).map_or(access_unit.len(), |(prefix, _)| prefix);
        *scan = end;
        if start < end {
            return Some(start..end);
        }
    }
    *scan = access_unit.len();
    None
}

fn annex_b_start(access_unit: &[u8], mut offset: usize) -> Option<(usize, usize)> {
    while let Some(remaining) = access_unit.get(offset..) {
        match remaining {
            [0, 0, 1, ..] => return Some((offset, offset.saturating_add(3))),
            [0, 0, 0, 1, ..] => return Some((offset, offset.saturating_add(4))),
            [_, _, _, ..] => offset = offset.saturating_add(1),
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A STAP-A aggregate: header byte, then `(u16 length, payload)` pairs.
    fn stapa(units: &[&[u8]]) -> Vec<u8> {
        let mut v = vec![STAPA_NALU_TYPE];
        for u in units {
            let len = u16::try_from(u.len()).expect("test NAL unit fits a STAP-A length field");
            v.extend_from_slice(&len.to_be_bytes());
            v.extend_from_slice(u);
        }
        v
    }

    fn nal(ty: u8) -> Vec<u8> {
        vec![ty & NALU_TYPE_MASK]
    }

    #[test]
    fn an_empty_payload_carries_nothing() {
        assert_eq!(classify(&[]), NalFlags::empty());
    }

    #[test]
    fn single_nal_units_are_classified_by_type() {
        assert!(classify(&nal(IDR_NALU_TYPE)).idr());
        assert!(classify(&nal(SPS_NALU_TYPE)).sps());
        assert!(classify(&nal(PPS_NALU_TYPE)).pps());
        let other = classify(&nal(1));
        assert!(!other.idr() && !other.sps() && !other.pps());
    }

    #[test]
    fn baseline_geometry_is_declared_by_the_parameter_set_only() {
        let sps = [
            0x67, 0x42, 0xc0, 0x15, 0x8c, 0x68, 0x14, 0x1f, 0x20, 0x1e, 0x11, 0x08, 0xd4,
        ];
        assert_eq!(declared_height(&sps), Some(240));
        let aggregate = stapa(&[&sps, &nal(IDR_NALU_TYPE)]);
        assert_eq!(declared_height(&aggregate), Some(240));
        assert_eq!(
            declared_height(&aggregate[..aggregate.len().saturating_sub(1)]),
            None
        );
        assert_eq!(declared_height(&sps[..6]), None);
        assert_eq!(declared_height(&nal(IDR_NALU_TYPE)), None);
    }

    #[test]
    fn h264_receiver_split_preserves_start_end_and_nal_content() {
        for (header, flags, start, end) in [
            (0x65, None, 0x85, 0x45),
            (0x7c, Some(0x85), 0x85, 5),
            (0x7c, Some(5), 5, 5),
            (0x7c, Some(0x45), 5, 0x45),
        ] {
            let mut input = vec![header];
            input.extend(flags);
            input.extend([1, 2, 3, 4, 5]);
            let [a, b] = split_payload(&input).unwrap();
            assert_eq!(a.as_slice(), &[0x7c, start, 1, 2]);
            assert_eq!(b.as_slice(), &[0x7c, end, 3, 4, 5]);
        }
        for invalid in [0, 24, 0x25, 0xc5] {
            assert!(split_payload(&[0x7c, invalid, 1, 2]).is_none());
        }
        assert!(split_payload(&[0x65, 1]).is_none());
        assert!(split_payload(&[0x78, 0, 1, 0x65]).is_none());
    }

    #[test]
    fn split_stap_preserves_nal_order_and_recomputes_each_priority() {
        let [left, right] =
            split_payload(&[0x78, 0, 2, 0x21, 1, 0, 2, 0x41, 2, 0, 2, 0x61, 3]).unwrap();
        assert_eq!(left, [0x38, 0, 2, 0x21, 1]);
        assert_eq!(right, [0x78, 0, 2, 0x41, 2, 0, 2, 0x61, 3]);
        assert_eq!(
            split_payload(&[0x78, 0, 3, 0x61, 1, 2]),
            split_payload(&[0x61, 1, 2])
        );
        for bad in [0x80, 0x78, 0x7c, 0x00] {
            assert!(split_payload(&[0x78, 0, 1, 0x61, 0, 1, bad]).is_none());
        }
        assert!(split_payload(&[0x78, 0, 1, 0x61, 0, 2, 0x61]).is_none());
    }

    #[test]
    fn a_stapa_reports_every_unit_it_aggregates() {
        let f = classify(&stapa(&[
            &nal(SPS_NALU_TYPE),
            &nal(PPS_NALU_TYPE),
            &nal(IDR_NALU_TYPE),
        ]));
        assert!(f.sps() && f.pps() && f.idr());
    }

    /// The length field is the sender's, the buffer is ours. Each of these
    /// walks the aggregate off the end a different way.
    #[test]
    fn a_stapa_never_reads_past_its_buffer() {
        // Length field claiming more than remains.
        let mut over = vec![STAPA_NALU_TYPE, 0x00, 0x40];
        over.push(SPS_NALU_TYPE);
        assert_eq!(classify(&over), NalFlags::empty(), "claimed 64, sent 1");

        // Zero length terminates rather than looping.
        let zero = vec![STAPA_NALU_TYPE, 0x00, 0x00, SPS_NALU_TYPE];
        assert_eq!(classify(&zero), NalFlags::empty());

        // Length field itself truncated to one byte.
        assert_eq!(classify(&[STAPA_NALU_TYPE, 0x00]), NalFlags::empty());

        // Header only.
        assert_eq!(classify(&[STAPA_NALU_TYPE]), NalFlags::empty());

        // The maximum a 16-bit field can claim, against a tiny buffer.
        let huge = vec![STAPA_NALU_TYPE, 0xff, 0xff, SPS_NALU_TYPE];
        assert_eq!(classify(&huge), NalFlags::empty());
    }

    /// A unit ending exactly at the buffer end is valid and must be read;
    /// one byte shorter must not be.
    #[test]
    fn a_stapa_unit_ending_exactly_at_the_end_is_still_read() {
        let mut exact = stapa(&[&nal(IDR_NALU_TYPE)]);
        assert!(classify(&exact).idr());

        exact.pop();
        let short = exact;
        assert_eq!(classify(&short), NalFlags::empty());
    }

    #[test]
    fn every_prefix_of_a_valid_stapa_is_safe() {
        let full = stapa(&[&nal(SPS_NALU_TYPE), &nal(PPS_NALU_TYPE)]);
        for cut in 0..=full.len() {
            let _ = classify(&full[..cut]);
        }
        let f = classify(&full);
        assert!(f.sps() && f.pps());
    }

    #[test]
    fn only_the_start_fragment_of_a_fua_is_attributed() {
        let start = [FUA_NALU_TYPE, FU_START_MASK | IDR_NALU_TYPE];
        assert!(classify(&start).idr());

        let middle = [FUA_NALU_TYPE, IDR_NALU_TYPE];
        assert!(!classify(&middle).idr(), "a continuation is not a keyframe");
    }

    #[test]
    fn annex_b_access_units_become_mode_one_h264_rtp_payloads() {
        let mut access_unit = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f];
        access_unit.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x06]);
        access_unit.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        access_unit.extend(std::iter::repeat_n(0x55, 2_500));

        let chunks = Packetizer::new(1_100).packetize(&access_unit);
        assert!(chunks.first().is_some_and(|chunk| chunk.start_of_frame));
        assert!(chunks.last().is_some_and(|chunk| chunk.end_of_frame));
        assert!(chunks.iter().all(|chunk| chunk.payload.len() <= 1_100));
        assert!(
            chunks
                .iter()
                .all(|chunk| !chunk.payload.starts_with(&[0, 0, 1]))
        );
        assert!(classify(&chunks[0].payload).sps());
        assert!(classify(&chunks[1].payload).pps());

        let idr = &chunks[2..];
        assert!(
            idr.first()
                .is_some_and(|chunk| classify(&chunk.payload).idr())
        );
        assert!(
            idr.iter()
                .all(|chunk| chunk.payload[0] & NALU_TYPE_MASK == FUA_NALU_TYPE)
        );
        assert!(
            idr.first()
                .is_some_and(|chunk| chunk.payload[1] & FU_START_MASK != 0)
        );
        assert!(
            idr.last()
                .is_some_and(|chunk| chunk.payload[1] & FU_END_MASK != 0)
        );
    }

    #[test]
    fn owned_packetization_streams_large_access_units_one_packet_at_a_time() {
        let mut access_unit = vec![0, 0, 0, 1, 0x65];
        access_unit.resize(48 * 1024, 0xa5);
        let mut depacketizer = Depacketizer::new();
        let mut output = None;
        let mut count = 0_usize;
        for chunk in Packetizer::new(1_100).into_packets(access_unit.clone()) {
            assert!(chunk.payload.len() <= 1_100);
            assert_eq!(chunk.start_of_frame, count == 0);
            count = count.saturating_add(1);
            output = depacketizer
                .push(&chunk.payload, chunk.start_of_frame, chunk.end_of_frame)
                .unwrap();
            assert_eq!(chunk.end_of_frame, output.is_some());
        }
        assert!(count > 32);
        assert_eq!(output.unwrap().data, access_unit);
        assert!(
            Packetizer::new(1_100)
                .into_packets(vec![0, 0, 1])
                .next()
                .is_none()
        );
    }

    #[test]
    fn packetizer_depacketizer_round_trip() {
        let mut access_unit = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f];
        access_unit.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x06]);
        access_unit.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        access_unit.extend(std::iter::repeat_n(0x55, 2_500));
        let chunks = Packetizer::new(1_100).packetize(&access_unit);
        let mut depacketizer = Depacketizer::new();
        let mut result = None;
        for chunk in chunks {
            result = depacketizer
                .push(&chunk.payload, chunk.start_of_frame, chunk.end_of_frame)
                .expect("valid H.264 packetization");
        }
        assert_eq!(result.unwrap().data, access_unit);
    }

    #[test]
    fn stap_a_depacketizes_to_annex_b() {
        let payload = stapa(&[&[0x67, 0x42], &[0x68, 0xce], &[0x65, 0x80]]);
        let expected = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x80,
        ];
        let mut depacketizer = Depacketizer::new();
        let result = depacketizer
            .push(&payload, true, true)
            .expect("valid STAP-A");
        assert_eq!(result.unwrap().data, expected);
    }

    #[test]
    fn malformed_stap_and_fu_reset_state() {
        let mut depacketizer = Depacketizer::new();
        assert_eq!(
            depacketizer.push(&[STAPA_NALU_TYPE, 0, 4, 0x67], true, true),
            Err(DepacketizationError::InvalidStapA)
        );
        assert_eq!(
            depacketizer.push(
                &[FUA_NALU_TYPE, FU_START_MASK | IDR_NALU_TYPE, 1],
                true,
                false
            ),
            Ok(None)
        );
        assert_eq!(
            depacketizer.push(&[FUA_NALU_TYPE, IDR_NALU_TYPE, 2], false, true),
            Err(DepacketizationError::IncompleteFuA)
        );
        assert_eq!(
            depacketizer.push(&[FUA_NALU_TYPE, IDR_NALU_TYPE, 2], false, true),
            Err(DepacketizationError::UnexpectedFrameBoundary)
        );
        assert_eq!(
            Depacketizer::new().push(
                &[
                    FUA_NALU_TYPE,
                    FU_START_MASK | FU_END_MASK | IDR_NALU_TYPE,
                    1
                ],
                true,
                true,
            ),
            Err(DepacketizationError::InvalidFuA)
        );
        assert_eq!(
            Depacketizer::new().push(
                &[
                    FUA_NALU_TYPE,
                    FU_START_MASK | FU_RESERVED_MASK | IDR_NALU_TYPE,
                    1
                ],
                true,
                false,
            ),
            Err(DepacketizationError::InvalidFuA)
        );
    }

    #[test]
    fn access_unit_limit_resets_fragment_state() {
        assert_eq!(Depacketizer::new().max_access_unit_size, 16_777_216);
        let mut depacketizer = Depacketizer::with_max_access_unit_size(7);
        assert_eq!(
            depacketizer.push(
                &[FUA_NALU_TYPE, FU_START_MASK | IDR_NALU_TYPE, 1],
                true,
                false
            ),
            Ok(None)
        );
        assert_eq!(
            depacketizer.push(&[FUA_NALU_TYPE, IDR_NALU_TYPE, 1, 2, 3], false, false),
            Err(DepacketizationError::AccessUnitTooLarge)
        );
        let valid = [0x65, 0x80];
        let result = depacketizer.push(&valid, true, true).expect("state reset");
        assert_eq!(result.unwrap().data, [0, 0, 0, 1, 0x65, 0x80]);

        let mut depacketizer = Depacketizer::with_max_access_unit_size(7);
        assert_eq!(depacketizer.push(&[0x67, 0x42], true, false), Ok(None));
        assert_eq!(
            depacketizer.push(
                &[FUA_NALU_TYPE, FU_START_MASK | IDR_NALU_TYPE, 1],
                false,
                false
            ),
            Err(DepacketizationError::AccessUnitTooLarge)
        );
    }

    #[test]
    fn generated_access_units_preserve_classification_and_frame_state() {
        bolero::check!()
            .with_iterations(512)
            .with_type::<(bool, bool, bool, u8, Vec<u8>)>()
            .for_each(|(sps, pps, idr, size, tail)| {
                let mut access_unit = Vec::new();
                if *sps {
                    access_unit.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42]);
                }
                if *pps {
                    access_unit.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce]);
                }
                access_unit.extend_from_slice(&[0, 0, 0, 1, if *idr { 0x65 } else { 0x61 }, 0x80]);
                // Payload values cannot introduce a second Annex B delimiter while shrinking.
                access_unit.extend(tail.iter().map(|byte| byte | 0x80));
                let mtu = usize::from((*size % 64).saturating_add(3));
                let chunks = Packetizer::new(mtu).packetize(&access_unit);
                assert!(!chunks.is_empty());
                let mut depacketizer = Depacketizer::new();
                let mut seen = [false; 3];
                for chunk in chunks {
                    let flags = classify(&chunk.payload);
                    seen[0] |= flags.sps();
                    seen[1] |= flags.pps();
                    seen[2] |= flags.idr();
                    let output = depacketizer
                        .push(&chunk.payload, chunk.start_of_frame, chunk.end_of_frame)
                        .expect("a complete valid packetization");
                    assert_eq!(output.is_some(), chunk.end_of_frame);
                    if let Some(output) = output {
                        assert_eq!(output.data, access_unit);
                        let flags = output.flags;
                        assert_eq!(seen, [flags.sps(), flags.pps(), flags.idr()]);
                    }
                }
                assert_eq!(seen, [*sps, *pps, *idr]);
            });
    }

    #[test]
    fn fragment_headers_shorter_than_their_type_requires_are_ignored() {
        assert_eq!(classify(&[FUA_NALU_TYPE]), NalFlags::empty());
        assert_eq!(classify(&[FUB_NALU_TYPE]), NalFlags::empty());
        // FU-B needs four bytes; three is short even though index 1 exists.
        assert_eq!(
            classify(&[FUB_NALU_TYPE, FU_START_MASK | IDR_NALU_TYPE, 0x00]),
            NalFlags::empty()
        );
    }

    #[test]
    fn short_payloads_are_handled_by_both_h264_consumers() {
        bolero::check!()
            .with_iterations(4_000)
            .with_max_len(32)
            .for_each(|payload| {
                let _ = classify(payload);
                let _ = Depacketizer::new().push(payload, true, true);
            });
    }
}
