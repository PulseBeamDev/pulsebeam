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

pub struct NackSchedule {
    holes: VecDeque<Hole>,
    timing: Timing,
}

struct Hole {
    position: u64,
    due: Instant,
    expires: Option<Instant>,
    attempts: u8,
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
        let floor = position.saturating_sub(Self::WINDOW.saturating_sub(1) as u64);
        self.holes.retain(|hole| {
            hole.position >= floor
                && hole.position != position
                && hole.expires.is_none_or(|expires| now < expires)
        });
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
            });
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.holes.iter().map(|hole| hole.due).min()
    }

    /// Take one Generic NACK PID/BLP pair. Nearby holes coalesce only if each
    /// is already due. Polling consumes an attempt, even if the carrier drops
    /// the feedback, so a blocked writer cannot spin.
    pub fn poll(&mut self, now: Instant) -> Option<(u16, u16)> {
        let mut first = None;
        let mut lost = 0;
        self.holes.retain_mut(|hole| {
            if hole.expires.is_some_and(|expires| now >= expires) {
                return false;
            }
            if hole.due > now {
                return true;
            }
            if let Some(pid) = first {
                let offset = hole.position.saturating_sub(pid);
                if !(1..=16).contains(&offset) {
                    return true;
                }
                lost |= 1 << offset.saturating_sub(1);
            } else {
                first = Some(hole.position);
            }
            hole.attempts = hole.attempts.saturating_add(1);
            let Some(next) = now.checked_add(self.timing.retry) else {
                return false;
            };
            hole.due = next;
            hole.attempts < self.timing.attempts
                && hole.expires.is_none_or(|expires| next < expires)
        });
        let [.., a, b] = first?.to_be_bytes();
        Some((u16::from_be_bytes([a, b]), lost))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
