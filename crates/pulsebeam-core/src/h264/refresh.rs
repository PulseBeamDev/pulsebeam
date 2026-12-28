use super::{
    FU_END_MASK, FU_START_MASK, FUA_NALU_TYPE, IDR_NALU_TYPE, NALU_TYPE_MASK, PPS_NALU_TYPE,
    SPS_NALU_TYPE, STAPA_NALU_TYPE, fu_parts, walk_stap,
};

/// In-band evidence for ending refresh retries on a mode 1 output.
/// Observe only admitted packets. This neither buffers nor authorizes media.
#[derive(Default)]
pub struct RefreshEntry {
    next: u64,
    timestamp: u32,
    fragment: Option<u8>,
    progress: Progress,
}

#[derive(Default, PartialEq)]
enum Progress {
    #[default]
    Empty,
    Sps,
    Configured,
    Idr,
}

impl RefreshEntry {
    pub fn observe(&mut self, position: u64, timestamp: u32, marker: bool, payload: &[u8]) -> bool {
        if self.next != position || self.timestamp != timestamp {
            *self = Self::default();
        }
        let valid = self.packet(payload);
        if !valid || marker {
            let complete = valid && self.fragment.is_none() && self.progress == Progress::Idr;
            *self = Self::default();
            return complete;
        }
        self.next = position.saturating_add(1);
        self.timestamp = timestamp;
        false
    }

    fn packet(&mut self, payload: &[u8]) -> bool {
        let Some(&first) = payload.first().filter(|&&byte| byte & 0x80 == 0) else {
            return false;
        };
        let kind = first & NALU_TYPE_MASK;
        if kind == FUA_NALU_TYPE {
            let Some((header, _)) = fu_parts(payload) else {
                return false;
            };
            let unit = (first & 0x60) | (header & NALU_TYPE_MASK);
            if header & FU_START_MASK != 0 {
                return self.fragment.replace(unit).is_none();
            }
            if self.fragment != Some(unit) {
                return false;
            }
            if header & FU_END_MASK != 0 {
                self.fragment = None;
                self.note(unit & NALU_TYPE_MASK);
            }
            return true;
        }
        if self.fragment.is_some() {
            return false;
        }
        if kind == STAPA_NALU_TYPE {
            return walk_stap(payload, |header, unit| {
                if unit.len() < 2 {
                    return Err(super::DepacketizationError::InvalidStapA);
                }
                self.note(header & NALU_TYPE_MASK);
                Ok(())
            })
            .is_ok();
        }
        if !(1..=23).contains(&kind) || payload.len() < 2 {
            return false;
        }
        self.note(kind);
        true
    }

    fn note(&mut self, kind: u8) {
        use Progress::*;
        self.progress = match kind {
            SPS_NALU_TYPE => Sps,
            PPS_NALU_TYPE if matches!(self.progress, Sps | Configured) => Configured,
            IDR_NALU_TYPE if matches!(self.progress, Configured | Idr) => Idr,
            6 | 9 | 12 => return,
            _ => Empty,
        };
    }
}

#[test]
fn only_a_contiguous_in_band_entry_settles_refresh() {
    const SETS: &[u8] = &[0x78, 0, 4, 0x67, 66, 0xc0, 31, 0, 2, 0x68, 1];
    let mut entry = RefreshEntry::default();
    let begin = |entry: &mut RefreshEntry| {
        assert!(!entry.observe(7, 99, false, SETS));
        assert!(!entry.observe(8, 99, false, &[0x7c, 0x85, 1]));
    };
    for (n, time, tail) in [
        (10, 99, &[0x7c, 0x45, 1][..]),
        (9, 100, &[0x7c, 0x45, 1]),
        (9, 99, &[0x7c, 0x41, 1]),
        (9, 99, &[0x5c, 0x45, 1]),
        (9, 99, &[0x7c, 5, 1]),
        (9, 99, &[0x65, 1]),
    ] {
        begin(&mut entry);
        assert!(!entry.observe(n, time, true, tail));
    }
    begin(&mut entry);
    assert!(entry.observe(9, 99, true, &[0x7c, 0x45, 1]));
    assert!(!entry.observe(10, 99, true, &[0x65, 1]));
    assert!(!entry.observe(11, 100, false, SETS));
    assert!(!entry.observe(12, 100, false, &[0x61, 1]));
    assert!(!entry.observe(13, 100, true, &[0x65, 1]));
    assert!(entry.observe(14, 101, true, &[SETS, &[0, 2, 0x65, 1]].concat()));
}
