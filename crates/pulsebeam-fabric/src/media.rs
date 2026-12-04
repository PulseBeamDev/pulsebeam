//! Bounded media state independent of transport and branch authority.

use std::{collections::VecDeque, ops::Range};

use pulsebeam_runtime::time::{Duration, Instant};

const REORDER_GRACE: Duration = Duration::from_millis(25);
const GAP_LIMIT: usize = 16;

pub mod branch_lease;
pub mod dependency;
pub mod emission;
pub mod expectation;
pub mod fanout;
pub mod fate;
pub mod reliable;
pub mod repair;
pub mod target_demand;
pub mod timing;
pub mod worker;

/// Source-scoped reduction of refresh requests from authorized branches.
#[derive(Default)]
pub struct RefreshGate {
    last: Option<Instant>,
    followed_up: bool,
}

impl RefreshGate {
    /// A failed issue never consumes the shared cooldown.
    pub fn try_issue<T>(
        &mut self,
        now: Instant,
        cooldown: Duration,
        issue: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < cooldown)
        {
            return None;
        }
        let issued = issue()?;
        self.last = Some(now);
        self.followed_up = false;
        Some(issued)
    }

    pub fn followup_at(
        &self,
        now: Instant,
        spacing: Duration,
        cooldown: Duration,
    ) -> Option<Instant> {
        let last = self.last?;
        let at = last.checked_add(spacing)?;
        (!self.followed_up && at.max(now) < last.checked_add(cooldown)?).then_some(at)
    }

    /// Allow one successful follow-up without moving the ordinary retry deadline.
    pub fn try_followup<T>(
        &mut self,
        now: Instant,
        spacing: Duration,
        cooldown: Duration,
        issue: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        if self.followup_at(now, spacing, cooldown)? > now {
            return None;
        }
        let issued = issue()?;
        self.followed_up = true;
        Some(issued)
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;

    #[test]
    fn followup_is_coalesced_and_does_not_move_the_normal_retry() {
        let start = Instant::now();
        let spacing = Duration::from_millis(200);
        let cooldown = Duration::from_millis(500);
        let followup = start + spacing;
        let retry = start + cooldown;
        let mut gate = RefreshGate::default();
        assert_eq!(gate.followup_at(start, spacing, cooldown), None);
        assert_eq!(gate.try_issue(start, cooldown, || Some(1)), Some(1));
        assert_eq!(gate.followup_at(start, spacing, cooldown), Some(followup));
        assert_eq!(
            gate.try_followup(start, spacing, cooldown, || Some(2)),
            None
        );
        assert_eq!(
            gate.try_followup::<()>(followup, spacing, cooldown, || None),
            None
        );
        assert_eq!(
            gate.try_followup(followup, spacing, cooldown, || Some(2)),
            Some(2)
        );
        assert_eq!(
            gate.try_followup(followup, spacing, cooldown, || Some(3)),
            None
        );
        assert_eq!(gate.try_issue(followup, cooldown, || Some(3)), None);
        assert_eq!(gate.try_issue(retry, cooldown, || Some(3)), Some(3));
        assert_eq!(
            gate.followup_at(retry, spacing, cooldown),
            Some(retry + spacing)
        );
    }
}

#[derive(Default)]
pub struct MediaGaps {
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
    /// hint. A qualified omission range excludes known skipped positions.
    /// The caller sets retention for its authorized repair window.
    pub fn observe(
        &mut self,
        position: u64,
        skipped: Option<Range<u64>>,
        now: Instant,
        hint_lifetime: Duration,
        mut already_admitted: impl FnMut(u64) -> bool,
    ) -> Option<(u64, Instant)> {
        let skipped = skipped.filter(|range| range.end == position && range.start < position);
        self.pending.retain(|gap| {
            gap.position != position
                && now < gap.expires
                && skipped
                    .as_ref()
                    .is_none_or(|range| !range.contains(&gap.position))
        });
        if self.highest.is_none_or(|highest| position > highest) {
            let previous = self.highest.replace(position);
            if let Some(start) = previous.and_then(|highest| highest.checked_add(1)) {
                let end = skipped.as_ref().map_or(position, |range| range.start);
                let missing = end.saturating_sub(start);
                if missing > GAP_LIMIT as u64 {
                    self.pending.clear();
                } else if missing != 0 {
                    let due = now.checked_add(REORDER_GRACE)?;
                    let expires = now.checked_add(hint_lifetime)?;
                    let room = GAP_LIMIT.saturating_sub(self.pending.len());
                    self.pending.extend(
                        (start..end)
                            .filter(|&missing| !already_admitted(missing))
                            .take(room)
                            .map(|position| Gap {
                                position,
                                due,
                                expires,
                            }),
                    );
                }
            }
        }
        while self.pending.front().is_some_and(|gap| now >= gap.due) {
            let gap = self.pending.pop_front()?;
            if !already_admitted(gap.position) {
                return Some((gap.position, gap.expires));
            }
        }
        None
    }
}
