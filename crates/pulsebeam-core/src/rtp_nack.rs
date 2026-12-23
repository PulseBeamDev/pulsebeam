//! Bounded repair scheduling for one installed primary RTP sequence space.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
pub struct Timing {
    pub reorder: Duration,
    pub retry: Duration,
    pub attempts: u8,
}

impl Timing {
    pub const REORDER: Duration = Duration::from_millis(10);
}

pub struct NackSchedule {
    holes: VecDeque<Hole>,
    timing: Timing,
}

struct Hole {
    position: u64,
    due: Instant,
    expires: Option<Instant>,
    attempts: u8,
    requested: bool,
    reported: bool,
}

impl NackSchedule {
    pub const WINDOW: usize = 256;

    pub fn new(timing: Timing) -> Self {
        Self {
            holes: VecDeque::with_capacity(Self::WINDOW),
            timing,
        }
    }

    pub const fn storage_bytes() -> Option<usize> {
        std::mem::size_of::<Hole>().checked_mul(Self::WINDOW)
    }

    /// The caller unwraps sequence numbers, rejects duplicates and owns the
    /// highest observed position. Only a proven gap schedules feedback.
    pub fn observe(
        &mut self,
        highest: Option<u64>,
        position: u64,
        now: Instant,
        expires: Option<Instant>,
    ) {
        let floor = Self::floor(highest.map_or(position, |highest| highest.max(position)));
        if self.holes.front().is_some_and(|hole| hole.position < floor) {
            // A projected output may evict payload long after ingress reorder
            // has advanced. Its authorized request has its own earlier expiry.
            self.holes.retain(|hole| {
                hole.position >= floor
                    || (hole.requested
                        && Self::pending(hole, self.timing.attempts)
                        && hole.expires.is_some_and(|end| now < end))
            });
        }
        self.fill(position);
        let Some(highest) = highest.filter(|highest| *highest < position) else {
            return;
        };
        let Some(due) = now.checked_add(self.timing.reorder) else {
            return;
        };
        if self.timing.attempts == 0 || expires.is_some_and(|expires| due >= expires) {
            return;
        }
        for position in highest.saturating_add(1).max(floor)..position {
            if self.holes.len() == Self::WINDOW {
                self.holes.pop_front();
            }
            self.holes.push_back(Hole {
                position,
                due,
                expires,
                attempts: 0,
                requested: false,
                reported: false,
            });
        }
    }

    /// An RTX OSN can close a known hole but is not a new primary observation.
    pub fn fill(&mut self, position: u64) {
        if let Ok(index) = self
            .holes
            .binary_search_by_key(&position, |hole| hole.position)
            && let Some(hole) = self.holes.get_mut(index)
        {
            hole.attempts = self.timing.attempts;
            hole.reported = false;
        }
    }

    /// Consume a one-shot request without creating another send deadline.
    /// Keep it available for piggybacking until the reverse reorder horizon.
    pub fn reported(&mut self, position: u64, now: Instant) {
        if let Ok(index) = self
            .holes
            .binary_search_by_key(&position, |hole| hole.position)
            && let Some(hole) = self.holes.get_mut(index)
            && Self::pending(hole, self.timing.attempts)
            && hole.due <= now
        {
            hole.attempts = self.timing.attempts;
            hole.reported = true;
            hole.due = now;
        }
    }

    pub fn recent_reports(&self, now: Instant) -> impl Iterator<Item = u64> + '_ {
        self.holes.iter().filter_map(move |hole| {
            (hole.reported
                && now.saturating_duration_since(hole.due) < self.timing.reorder
                && hole.expires.is_none_or(|end| now < end))
            .then_some(hole.position)
        })
    }

    fn floor(highest: u64) -> u64 {
        highest.saturating_sub(Self::WINDOW.saturating_sub(1) as u64)
    }

    /// Coalesce an authorized downstream cache miss into this sequence space.
    /// A repeated miss cannot restart the retry budget or extend expiry.
    pub fn request(&mut self, highest: u64, position: u64, now: Instant, expires: Instant) -> bool {
        if position > highest
            || highest.saturating_sub(position) >= 1 << 15
            || now >= expires
            || self.timing.attempts == 0
        {
            return false;
        }
        let index = match self
            .holes
            .binary_search_by_key(&position, |hole| hole.position)
        {
            Ok(index) => {
                return self.holes.get(index).is_some_and(|hole| {
                    hole.requested
                        && hole.expires.is_some_and(|end| now < end)
                        && Self::pending(hole, self.timing.attempts)
                });
            }
            Err(index) => index,
        };
        if self.holes.len() == Self::WINDOW {
            return false;
        }
        self.holes.insert(
            index,
            Hole {
                position,
                due: now,
                expires: Some(expires),
                attempts: 0,
                requested: true,
                reported: false,
            },
        );
        true
    }

    fn pending(hole: &Hole, attempts: u8) -> bool {
        hole.attempts < attempts && hole.expires.is_none_or(|expires| hole.due < expires)
    }

    /// Full positions for a compound feedback scheduler. Only consume the
    /// positions that fit a granted send opportunity, using `fill` for one-shot requests.
    pub fn live_positions(&self, now: Instant) -> impl Iterator<Item = (u64, Instant)> + '_ {
        self.holes
            .iter()
            .filter(move |hole| {
                Self::pending(hole, self.timing.attempts)
                    && hole.expires.is_none_or(|end| now < end)
            })
            .map(|hole| (hole.position, hole.due))
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.holes
            .iter()
            .filter(|hole| Self::pending(hole, self.timing.attempts))
            .map(|hole| hole.due)
            .min()
    }

    /// Take one Generic NACK PID/BLP pair. Nearby holes coalesce only if each
    /// is already due. Polling consumes an attempt, even if the carrier drops
    /// the feedback, so a blocked writer cannot spin.
    pub fn poll(&mut self, now: Instant) -> Option<(u16, u16)> {
        self.poll_authorized(now, |_| true)
    }

    /// Only downstream requests need a live waiter. Loss observed on this
    /// leg remains independent of any downstream subscriber.
    pub fn poll_authorized(
        &mut self,
        now: Instant,
        authorized: impl Fn(u64) -> bool,
    ) -> Option<(u16, u16)> {
        let mut first = None;
        let mut lost = 0;
        for hole in &mut self.holes {
            if hole.expires.is_some_and(|expires| now >= expires) {
                hole.attempts = self.timing.attempts;
            }
            if !Self::pending(hole, self.timing.attempts) || hole.due > now {
                continue;
            }
            if hole.requested && !authorized(hole.position) {
                hole.attempts = self.timing.attempts;
                continue;
            }
            if let Some(pid) = first {
                let offset = hole.position.saturating_sub(pid);
                if !(1..=16).contains(&offset) {
                    continue;
                }
                lost |= 1 << offset.saturating_sub(1);
            } else {
                first = Some(hole.position);
            }
            hole.attempts = hole.attempts.saturating_add(1);
            if let Some(next) = now.checked_add(self.timing.retry) {
                hole.due = next;
            } else {
                hole.attempts = self.timing.attempts;
            }
        }
        let [.., a, b] = first?.to_be_bytes();
        Some((u16::from_be_bytes([a, b]), lost))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downstream_misses_share_the_existing_retry_budget_and_expiry() {
        let now = Instant::now();
        let delay = Duration::from_millis(10);
        let expires = now + delay * 3;
        let mut schedule = NackSchedule::new(Timing {
            reorder: delay,
            retry: delay,
            attempts: 1,
        });
        schedule.observe(Some(100), 103, now, Some(expires));
        schedule.request(103, 101, now, expires);
        schedule.request(103, 104, now, expires);
        schedule.request(103, 100, now, expires);
        assert_eq!(schedule.poll(now), Some((100, 0)));
        assert_eq!(schedule.poll(now + delay), Some((101, 1)));
        schedule.request(103, 100, now + delay, expires);
        schedule.request(103, 101, now + delay, expires);
        assert_eq!(schedule.next_deadline(), None);
        assert_eq!(schedule.poll(expires), None);

        let end = expires + delay;
        assert!(schedule.request(500, 90, expires, end));
        assert!(schedule.request(500, 90, expires, end));
        assert!(schedule.request(500, 91, expires, end));
        schedule.observe(Some(500), 501, expires, None);
        assert_eq!(
            schedule.poll_authorized(expires, |p| p == 90),
            Some((90, 0))
        );
        assert_eq!(schedule.next_deadline(), None);
    }

    #[test]
    fn only_due_and_unexpired_positions_are_coalesced() {
        let now = Instant::now();
        let ms = |n| now + Duration::from_millis(n);
        let mut schedule = NackSchedule::new(Timing {
            reorder: Duration::from_millis(10),
            retry: Duration::from_millis(15),
            attempts: 5,
        });
        schedule.observe(Some(65_534), 65_537, now, Some(ms(21)));
        schedule.observe(Some(65_537), 65_539, ms(4), Some(ms(40)));
        assert_eq!(schedule.next_deadline(), Some(ms(10)));
        assert_eq!(schedule.poll(ms(10)), Some((65_535, 1)));
        assert_eq!(schedule.poll(ms(10)), None);
        assert_eq!(schedule.poll(ms(14)), Some((2, 0)));
        assert_eq!(schedule.next_deadline(), Some(ms(29)));
        schedule.observe(Some(65_539), 65_538, ms(20), None);
        assert_eq!(schedule.next_deadline(), None);
        assert_eq!(schedule.poll(ms(40)), None);
    }
}
