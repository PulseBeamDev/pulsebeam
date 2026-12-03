//! Worker-owned work selection above the existing runtime. The worker arms
//! queue and timer readiness; protocol owners only run bounded synchronous work.

use std::{
    collections::{BTreeSet, HashMap},
    future::pending,
    hash::Hash,
    pin::pin,
};

use pulsebeam_queue::Receiver;

use crate::time::{Instant, sleep_until};

/// A driver's observation of currently actionable work. For example, a readable
/// input with no consumer capacity is not actionable until capacity returns.
#[derive(Clone, Copy, Debug, Default)]
pub struct Work {
    pub read: bool,
    pub write: bool,
    pub remaining: bool,
    pub deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ready {
    pub read: bool,
    pub write: bool,
    pub remaining: bool,
    pub timeout: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake<K> {
    Local(K, Ready),
    Readable,
    LaneClosed,
}

#[derive(Default)]
struct State {
    work: Work,
    timeout: bool,
    position: Option<u64>,
}

/// The ready and timer indexes contain only live entries. Registration and
/// cancellation are separate from readiness and never consume input.
pub struct Readiness<K> {
    owners: HashMap<K, State>,
    ready: BTreeSet<(u64, K)>,
    timers: BTreeSet<(Instant, K)>,
    sequence: u64,
    prefer_lane: bool,
}

impl<K> Default for Readiness<K> {
    fn default() -> Self {
        Self {
            owners: HashMap::new(),
            ready: BTreeSet::new(),
            timers: BTreeSet::new(),
            sequence: 0,
            prefer_lane: true,
        }
    }
}

impl<K: Copy + Ord + Hash> Readiness<K> {
    pub fn register(&mut self, owner: K) -> bool {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.owners.entry(owner) {
            entry.insert(State::default());
            return true;
        }
        false
    }

    pub fn update(&mut self, owner: K, work: Work) -> bool {
        let Some(state) = self.owners.get_mut(&owner) else {
            return false;
        };
        if state.work.deadline != work.deadline {
            if let Some(old) = state.work.deadline {
                self.timers.remove(&(old, owner));
            }
            if let Some(new) = work.deadline {
                self.timers.insert((new, owner));
            }
            state.timeout = false;
        }
        state.work = work;
        self.refresh(owner);
        true
    }

    pub fn retire(&mut self, owner: K) -> bool {
        let Some(state) = self.owners.remove(&owner) else {
            return false;
        };
        if let Some(at) = state.work.deadline {
            self.timers.remove(&(at, owner));
        }
        if let Some(position) = state.position {
            self.ready.remove(&(position, owner));
        }
        true
    }

    #[allow(
        clippy::expect_used,
        reason = "a driver cannot exhaust u64 ready positions and retain FIFO order"
    )]
    fn refresh(&mut self, owner: K) {
        let Some(state) = self.owners.get_mut(&owner) else {
            return;
        };
        if state.work.read || state.work.write || state.work.remaining || state.timeout {
            if state.position.is_none() {
                self.sequence = self
                    .sequence
                    .checked_add(1)
                    .expect("ready sequence exhausted");
                state.position = Some(self.sequence);
                self.ready.insert((self.sequence, owner));
            }
        } else if let Some(position) = state.position.take() {
            self.ready.remove(&(position, owner));
        }
    }

    /// Choose one owner. The driver calls `update` after its bounded step only
    /// if it has more work. The timeout is one-shot; readiness is not input.
    pub fn take(&mut self, now: Instant) -> Option<(K, Ready)> {
        // Promote at most one due timer per selected owner, behind work that
        // was already ready, even when a large cohort shares a deadline.
        if let Some(&(deadline, owner)) = self.timers.first()
            && deadline <= now
        {
            self.timers.pop_first();
            let state = self.owners.get_mut(&owner)?;
            state.work.deadline = None;
            state.timeout = true;
            self.refresh(owner);
        }
        let (_, owner) = self.ready.pop_first()?;
        let state = self.owners.get_mut(&owner)?;
        state.position = None;
        let ready = Ready {
            read: std::mem::take(&mut state.work.read),
            write: std::mem::take(&mut state.work.write),
            remaining: std::mem::take(&mut state.work.remaining),
            timeout: std::mem::take(&mut state.timeout),
        };
        Some((owner, ready))
    }

    /// Earliest time the owner can select work without waiting on input.
    pub fn next_action(&self, now: Instant) -> Option<Instant> {
        if self.ready.is_empty() {
            self.timers.first().map(|&(at, _)| at)
        } else {
            Some(now)
        }
    }

    async fn local(&mut self) -> Wake<K> {
        loop {
            if let Some((owner, ready)) = self.take(Instant::now()) {
                return Wake::Local(owner, ready);
            }
            match self.timers.first().map(|&(at, _)| at) {
                Some(at) => sleep_until(at).await,
                None => pending::<()>().await,
            }
        }
    }

    /// Select local work, an absolute protocol deadline, or a cross-worker
    /// input edge, without dequeueing. Pass `None` while that lane has no
    /// available consumer capacity. A closed lane should be detached.
    pub async fn wait<T>(&mut self, lane: Option<&mut Receiver<T>>) -> Wake<K> {
        let prefer_lane = self.prefer_lane;
        let lane = pin!(async move {
            match lane {
                Some(lane) => {
                    if lane.readable().await {
                        Wake::Readable
                    } else {
                        Wake::LaneClosed
                    }
                }
                None => pending().await,
            }
        });
        let result = {
            use futures::future::{Either, select};
            let local = pin!(self.local());
            if prefer_lane {
                match select(lane, local).await {
                    Either::Left((wake, _)) | Either::Right((wake, _)) => wake,
                }
            } else {
                match select(local, lane).await {
                    Either::Left((wake, _)) | Either::Right((wake, _)) => wake,
                }
            }
        };
        self.prefer_lane = matches!(result, Wake::Local(..));
        result
    }
}

#[cfg(test)]
#[path = "readiness_tests.rs"]
mod tests;
