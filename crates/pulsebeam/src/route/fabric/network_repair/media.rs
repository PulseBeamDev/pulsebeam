use std::{collections::VecDeque, num::NonZeroU64};

use pulsebeam_runtime::time::{Duration, Instant};

use super::{super::LiveNetworkChild, MAX_REPAIR_LIFETIME};

const REORDER_GRACE: Duration = Duration::from_millis(25);
const GAP_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MediaInterest {
    pub(crate) parent: LiveNetworkChild,
    pub(crate) branch: NonZeroU64,
    pub(crate) position: u64,
    pub(crate) expires: Instant,
}

#[derive(Default)]
pub(crate) struct MediaGaps {
    highest: Option<u64>,
    pending: VecDeque<Gap>,
}

struct Gap {
    position: u64,
    due: Instant,
    expires: Instant,
}

impl MediaGaps {
    /// Turn a small hole in one installed receive window into an exact request
    /// hint. This does not declare transport loss or stall media forwarding.
    pub(crate) fn observe(&mut self, position: u64, now: Instant) -> Option<(u64, Instant)> {
        self.pending
            .retain(|gap| gap.position != position && now < gap.expires);
        if self.highest.is_none_or(|highest| position > highest) {
            let previous = self.highest.replace(position);
            if let Some(start) = previous.and_then(|highest| highest.checked_add(1)) {
                let missing = position.saturating_sub(start);
                if missing > GAP_LIMIT as u64 {
                    self.pending.clear();
                } else if missing != 0 {
                    let due = now.checked_add(REORDER_GRACE)?;
                    let expires = now.checked_add(MAX_REPAIR_LIFETIME)?;
                    let room = GAP_LIMIT.saturating_sub(self.pending.len());
                    self.pending
                        .extend((start..position).take(room).map(|position| Gap {
                            position,
                            due,
                            expires,
                        }));
                }
            }
        }
        self.pending.front().filter(|gap| now >= gap.due)?;
        let gap = self.pending.pop_front()?;
        Some((gap.position, gap.expires))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_gap_hint_tolerates_reordering_without_reopening() {
        let now = Instant::now();
        let mut gaps = MediaGaps::default();
        assert_eq!(gaps.observe(0x18000, now), None);
        assert_eq!(gaps.observe(0x18004, now), None);
        assert_eq!(gaps.observe(0x18001, now), None);
        assert_eq!(gaps.observe(0x18002, now), None);
        assert_eq!(
            gaps.observe(0x18005, now + REORDER_GRACE),
            Some((0x18003, now + MAX_REPAIR_LIFETIME))
        );
        assert_eq!(gaps.observe(0x18006, now + REORDER_GRACE), None);
        assert_eq!(gaps.observe(0x1ffff, now + REORDER_GRACE), None);
        assert_eq!(gaps.observe(0x1ffff, now + Duration::from_secs(1)), None);
    }
}
