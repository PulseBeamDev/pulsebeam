//! Progressive frame numbering and decoded reference picture marking (H.264
//! §§7.4.3, 8.2.5). Only the committed picture installs its proposed history.
use super::{Bits, Slice, Sps};

#[derive(Debug, Eq, PartialEq)]
pub enum Operation {
    ForgetShort(u32),
    ForgetLong(u32),
    Promote(u32, u32),
    Limit(u32),
    Reset,
    Store(u32),
}

#[derive(Debug, Default, Eq, PartialEq)]
pub enum Marking {
    #[default]
    NonReference,
    Idr(u32),
    Sliding,
    Adaptive(Vec<Operation>),
}

impl Marking {
    pub(super) fn read(b: &mut Bits<'_>, sps: Sps, slice: Slice) -> Option<Self> {
        if !slice.reference {
            return Some(Self::NonReference);
        }
        if slice.idr.is_some() {
            let flags = b.read(2)?;
            return (flags & 1 == 0 || sps.refs != 0).then_some(Self::Idr(flags));
        }
        if !b.flag()? {
            return Some(Self::Sliding);
        }
        let mut commands = Vec::new();
        let mut seen = 0u8;
        loop {
            let op = b.ue(6)?;
            if op == 0 {
                return Some(Self::Adaptive(commands));
            }
            let bit = 1u8 << op;
            if commands.len() == 32
                || (op >= 4 && seen & bit != 0)
                || (op == 5 && seen & 0b100_1110 != 0)
                || (op <= 3 && seen & (1 << 5) != 0)
            {
                return None;
            }
            seen |= bit;
            commands.push(match op {
                1 => Operation::ForgetShort(b.ue(sps.frame_mask())?),
                2 => Operation::ForgetLong(b.ue(15)?),
                3 => Operation::Promote(b.ue(sps.frame_mask())?, b.ue(15)?),
                4 => Operation::Limit(b.ue(sps.refs)?),
                5 => Operation::Reset,
                6 => Operation::Store(b.ue(15)?),
                _ => return None,
            });
        }
    }
}

impl Sps {
    fn frame_mask(self) -> u32 {
        (1u32 << self.frame_bits).strict_sub(1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Short {
    frame: u16,
    missing: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct References {
    previous: u32,
    short: [Option<Short>; 16],
    long: u32,
    long_limit: u32,
}

impl References {
    fn store_short(&mut self, sps: Sps, missing: bool, sliding: bool) -> Option<()> {
        let available = sps.refs.max(1).checked_sub(self.long.count_ones())?;
        let slots = self.short.get_mut(..usize::try_from(available).ok()?)?;
        let free = slots.iter().position(Option::is_none);
        if free.is_none() && !sliding {
            return None;
        }
        // Oldest first, including inferred non-existing frames.
        let at = match free {
            Some(at) => at,
            None => {
                let last = slots.len().checked_sub(1)?;
                slots.rotate_left(1);
                last
            }
        };
        *slots.get_mut(at)? = Some(Short {
            frame: u16::try_from(self.previous).ok()?,
            missing,
        });
        Some(())
    }

    // List 0 modifications refer to the window after gap inference and
    // before this picture's marking commands (8.2.4.3).
    pub(super) fn check_list(
        &self,
        b: &mut Bits<'_>,
        sps: Sps,
        mut prediction: u32,
        active: u32,
    ) -> Option<()> {
        if !b.flag()? {
            return Some(());
        }
        for index in 0..=active {
            let op = b.ue(3)?;
            if op == 3 {
                return (index != 0).then_some(());
            }
            if index == active {
                return None;
            }
            if op == 2 {
                if self.long & (1 << b.ue(15)?) == 0 {
                    return None;
                }
            } else {
                let delta = b.ue(sps.frame_mask())?.strict_add(1);
                prediction = if op == 0 {
                    prediction.wrapping_sub(delta)
                } else {
                    prediction.wrapping_add(delta)
                } & sps.frame_mask();
                if !self
                    .short
                    .iter()
                    .flatten()
                    .any(|r| !r.missing && u32::from(r.frame) == prediction)
                {
                    return None;
                }
            }
        }
        None
    }

    pub(super) fn infer_gaps(&mut self, sps: Sps, frame: u32) -> Option<()> {
        let mask = sps.frame_mask();
        let distance = |n: u32| n.wrapping_sub(self.previous) & mask;
        let gap = distance(frame).checked_sub(1)?;
        if gap != 0
            && (!sps.gaps
                || self
                    .short
                    .iter()
                    .flatten()
                    .any(|r| (1..=gap).contains(&distance(u32::from(r.frame)))))
        {
            return None;
        }
        // The sliding window can retain at most 16 inferred references,
        // regardless of the size of the signalled jump.
        for back in (1..=gap.min(16)).rev() {
            self.previous = frame.wrapping_sub(back) & mask;
            self.store_short(sps, true, true)?;
        }
        Some(())
    }

    pub fn after(
        mut self,
        sps: Sps,
        last: Option<Slice>,
        slice: Slice,
        marking: &Marking,
    ) -> Option<Self> {
        if let Marking::Idr(flags) = marking {
            self = Self::default();
            if flags & 1 != 0 {
                self.long_limit = 1;
                self.long = 1;
            } else {
                self.store_short(sps, false, false)?;
            }
            return Some(self);
        }
        if sps.poc_bits.is_none() && !slice.reference && !last?.reference {
            return None;
        }
        if !slice.reference {
            return Some(self);
        }
        self.previous = slice.frame;
        let mut current_long = 0;
        if let Marking::Adaptive(commands) = marking {
            for command in commands {
                match *command {
                    Operation::ForgetShort(diff) | Operation::Promote(diff, _) => {
                        let frame = slice.frame.wrapping_sub(diff.strict_add(1)) & sps.frame_mask();
                        if frame == slice.frame {
                            return None;
                        }
                        let index = self
                            .short
                            .iter()
                            .position(|r| r.is_some_and(|r| u32::from(r.frame) == frame))?;
                        let removed = self.short.get_mut(index)?.take()?;
                        self.short.get_mut(index..)?.rotate_left(1);
                        if let Operation::Promote(_, slot) = *command {
                            if removed.missing
                                || slot >= self.long_limit
                                || current_long == 1 << slot
                            {
                                return None;
                            }
                            self.long |= 1 << slot;
                        }
                    }
                    Operation::ForgetLong(slot) => {
                        let bit = 1 << slot;
                        if self.long & bit == 0 || current_long == bit {
                            return None;
                        }
                        self.long &= !bit;
                    }
                    Operation::Limit(limit) => {
                        self.long_limit = limit;
                        self.long &= (1u32 << limit).strict_sub(1);
                        if current_long & !self.long != 0 {
                            return None;
                        }
                    }
                    Operation::Reset => self = Self::default(),
                    Operation::Store(slot) => {
                        if slot >= self.long_limit {
                            return None;
                        }
                        current_long = 1 << slot;
                        self.long |= current_long;
                    }
                }
            }
        }
        if current_long == 0 {
            self.store_short(sps, false, matches!(marking, Marking::Sliding))?;
        } else if self
            .short
            .iter()
            .flatten()
            .count()
            .strict_add(self.long.count_ones() as usize)
            > sps.refs as usize
        {
            return None;
        }
        Some(self)
    }
}
