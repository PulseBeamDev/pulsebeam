use std::{
    collections::{BTreeSet, HashMap},
    hash::Hash,
};

use crate::time::Instant;

/// Local worker turn selection. Wakes coalesce, and a runnable rejoins the tail
/// after taking a turn. Neither a wake nor a deadline carries input authority.
pub struct EndpointSchedule<K> {
    entries: HashMap<K, Entry>,
    ready: BTreeSet<(u64, K)>,
    deadlines: BTreeSet<(Instant, K)>,
    sequence: u64,
}

#[derive(Default)]
struct Entry {
    position: Option<u64>,
    deadline: Option<Instant>,
}

impl<K> Default for EndpointSchedule<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            ready: BTreeSet::new(),
            deadlines: BTreeSet::new(),
            sequence: 0,
        }
    }
}

impl<K: Copy + Ord + Hash> EndpointSchedule<K> {
    pub fn wake(&mut self, key: K) {
        let entry = self.entries.entry(key).or_default();
        if entry.position.is_none() {
            self.sequence = self
                .sequence
                .checked_add(1)
                .unwrap_or_else(|| crate::fatal!("worker runnable sequence exhausted"));
            entry.position = Some(self.sequence);
            self.ready.insert((self.sequence, key));
        }
    }

    pub fn arm(&mut self, key: K, at: Instant) {
        let entry = self.entries.entry(key).or_default();
        if entry.deadline == Some(at) {
            return;
        }
        if let Some(previous) = entry.deadline.replace(at) {
            self.deadlines.remove(&(previous, key));
        }
        self.deadlines.insert((at, key));
    }

    pub fn retire(&mut self, key: K) {
        if let Some(entry) = self.entries.remove(&key) {
            if let Some(position) = entry.position {
                self.ready.remove(&(position, key));
            }
            if let Some(at) = entry.deadline {
                self.deadlines.remove(&(at, key));
            }
        }
    }

    /// A bounded phase takes a snapshot after folding due timers into the
    /// same FIFO as input, so a continuously ready endpoint cannot starve them.
    pub fn begin(&mut self, now: Instant, budget: usize) -> usize {
        for _ in 0..budget {
            let Some(&(at, key)) = self.deadlines.first().filter(|&&(at, _)| at <= now) else {
                break;
            };
            self.deadlines.remove(&(at, key));
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.deadline = None;
            }
            self.wake(key);
        }
        self.ready.len().min(budget)
    }

    /// Taking a turn consumes its hints. The endpoint reports its next deadline
    /// from current state, including any pending deadline that did not fire.
    pub fn pop(&mut self) -> Option<K> {
        let (_, key) = self.ready.first().copied()?;
        self.retire(key);
        Some(key)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|&(at, _)| at)
    }

    pub fn has_ready(&self) -> bool {
        !self.ready.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn input_and_deadline_coalesce_and_busy_endpoint_cannot_starve_timer() {
        let mut queue = EndpointSchedule::default();
        let now = Instant::now();
        let future = now + Duration::from_micros(30);
        queue.arm(1, future);
        assert_eq!(queue.begin(now, 1), 0);
        assert_eq!(queue.next_deadline(), Some(future));
        assert_eq!(queue.begin(future, 1), 1);
        assert_eq!(queue.pop(), Some(1));
        queue.arm(1, future);
        queue.wake(0);
        queue.wake(0);
        assert_eq!(queue.begin(now, 1), 1);
        assert_eq!(queue.pop(), Some(0));
        assert_eq!(queue.pop(), None);
        queue.wake(0);
        assert_eq!(queue.begin(future, 1), 1);
        assert_eq!(queue.pop(), Some(0));
        queue.wake(0);
        queue.wake(1);
        assert_eq!(queue.begin(future, 1), 1);
        assert_eq!(queue.pop(), Some(1));
        queue.retire(0);
        assert_eq!(queue.pop(), None);
        assert_eq!(queue.next_deadline(), None);
    }
}
