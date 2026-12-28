//! Staged AV1 reference slots. A shown key replaces all eight. A continuation
//! can invalidate slots even when it doesn't refresh any of them.
use super::syntax::Dimensions;
use crate::{
    dd::bits::BitReader,
    media::av1::sequence::{Sequence, flag},
};

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Reference {
    pub dimensions: Dimensions,
    pub id: u32,
    pub hint: u32,
    pub temporal: u8,
    pub valid: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct History {
    previous_id: u32,
    slots: [Reference; 8],
}

impl History {
    pub fn refresh(&mut self, current: Reference, mask: u8) {
        self.previous_id = current.id;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if mask & (1 << index) != 0 {
                *slot = current;
            }
        }
    }

    pub fn select(
        &mut self,
        bits: &mut BitReader<'_>,
        sequence: Sequence,
        current: Reference,
        resilient: bool,
    ) -> Option<[Dimensions; 7]> {
        let modulus = 1u32 << sequence.id_bits;
        let age = |id| current.id.wrapping_sub(id) & modulus.strict_sub(1);
        if sequence.id_bits != 0 && !(1..modulus / 2).contains(&age(self.previous_id)) {
            return None;
        }
        for slot in &mut self.slots {
            let mismatch = resilient && bits.read_bits(sequence.order_bits).ok()? != slot.hint;
            if mismatch || age(slot.id) > 1 << sequence.delta_bits {
                slot.valid = false;
            }
        }
        let short = sequence.order_bits != 0 && flag(bits)?;
        let indices = if short {
            self.short_indices(
                sequence.order_bits,
                current.hint,
                usize::from(bits.read_bits_u8(3).ok()?),
                usize::from(bits.read_bits_u8(3).ok()?),
            )?
        } else {
            [0; 7]
        };
        let mut selected = [Dimensions::default(); 7];
        for (index, reference) in indices.into_iter().zip(&mut selected) {
            let index = if short {
                index
            } else {
                usize::from(bits.read_bits_u8(3).ok()?)
            };
            let slot = self.slots.get(index)?;
            *reference = slot.dimensions;
            if !slot.valid || slot.temporal > current.temporal {
                return None;
            }
            if sequence.id_bits != 0 {
                let delta = bits
                    .read_bits(u32::try_from(sequence.delta_bits).ok()?)
                    .ok()?
                    .strict_add(1);
                if age(slot.id) != delta {
                    return None;
                }
            }
        }
        Some(selected)
    }

    // AV1 §7.8. Resolve against all stored hints before testing validity.
    // Latest breaks ties toward the last index, earliest toward the first.
    fn short_indices(&self, width: u32, hint: u32, last: usize, gold: usize) -> Option<[usize; 7]> {
        let half = 1u32 << width.checked_sub(1)?;
        let mask = half.strict_mul(2).strict_sub(1);
        let shifted = self
            .slots
            .map(|slot| (slot.hint.wrapping_sub(hint) & mask) ^ half);
        if *shifted.get(last)? >= half || *shifted.get(gold)? >= half {
            return None;
        }
        let mut order = [(0, 0); 8];
        for (index, (pair, value)) in order.iter_mut().zip(shifted).enumerate() {
            *pair = (value, index);
        }
        order.sort_unstable();
        let fallback = order.first()?.1;
        let unused = order.into_iter().filter(|&(_, i)| i != last && i != gold);
        let mut forward = unused.clone().rev().filter(|&(h, _)| h < half);
        let mut backward = unused.filter(|&(h, _)| h >= half);
        let alt = backward.next_back();
        let bwd = backward.next();
        let alt2 = backward.next();
        let mut fill = |chosen: Option<(u32, usize)>| {
            chosen
                .or_else(|| forward.next())
                .map_or(fallback, |(_, i)| i)
        };
        Some([
            last,
            fill(None),
            fill(None),
            gold,
            fill(bwd),
            fill(alt2),
            fill(alt),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_signaling_resolves_wrapped_ties_and_reuses_the_earliest_hint() {
        let mut history = History::default();
        let mut resolve = |hints: [u32; 8], hint, last, gold| {
            for (slot, order) in history.slots.iter_mut().zip(hints) {
                slot.hint = order;
            }
            history.short_indices(3, hint, last, gold).unwrap()
        };
        assert_eq!(resolve([0; 8], 1, 0, 0), [0, 7, 6, 0, 5, 4, 3]);
        // LAST and GOLDEN are the only forward frames. Fill LAST2/3
        // with the earliest of those after assigning backward references.
        assert_eq!(
            resolve([7, 6, 1, 1, 2, 2, 3, 3], 0, 0, 1),
            [0, 1, 1, 1, 2, 3, 7]
        );
    }
}
