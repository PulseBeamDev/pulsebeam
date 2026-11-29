pub(super) const SEQUENCE_HALF: u16 = 0x8000;
pub(super) const POSITION_MASK: u64 = 0x7fff;
pub(super) const BITMAP_WORDS: usize = 512;

pub(super) fn window_half(start: u64) -> Option<bool> {
    (start & POSITION_MASK == 0).then_some(start & u64::from(SEQUENCE_HALF) != 0)
}

pub(super) fn original_index(start: u64, sequence: u16) -> Option<u64> {
    let position = (start & !0xffff) | u64::from(sequence);
    (position & !POSITION_MASK == start).then_some(position)
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum SlotError {
    WrongHalf,
    Used,
}

pub(super) struct Position<'a> {
    sequence: u16,
    word: &'a mut u64,
    mask: u64,
}

/// Sequence of a position already spent in the owning window.
pub(super) struct SpentSequence(u16);

impl SpentSequence {
    pub(super) const fn get(&self) -> u16 {
        self.0
    }
}

impl<'a> Position<'a> {
    pub(super) fn unused(
        upper: bool,
        sequence: u16,
        bitmap: &'a mut [u64; BITMAP_WORDS],
    ) -> Result<Self, SlotError> {
        if upper != (sequence & SEQUENCE_HALF != 0) {
            return Err(SlotError::WrongHalf);
        }
        let offset = usize::from(sequence & !SEQUENCE_HALF);
        let word = bitmap.get_mut(offset / 64).ok_or(SlotError::WrongHalf)?;
        let mask = 1 << (offset % 64);
        if *word & mask != 0 {
            return Err(SlotError::Used);
        }
        Ok(Self {
            sequence,
            word,
            mask,
        })
    }

    pub(super) fn commit(self) -> SpentSequence {
        *self.word |= self.mask;
        SpentSequence(self.sequence)
    }
}
