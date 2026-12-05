use std::collections::BTreeSet;

use pulsebeam_runtime::time::Instant;
use slotmap::SecondaryMap;

use crate::keys::ParticipantHandle;

/// Schedules the inline RTC fixture. Production owners use runtime deadlines.
pub(in crate::fabric_node::core) struct FixtureTimers {
    now: Instant,
    deadlines: BTreeSet<(Instant, ParticipantHandle)>,
    by_owner: SecondaryMap<ParticipantHandle, Instant>,
}

impl FixtureTimers {
    pub(in crate::fabric_node::core) fn new(capacity: usize) -> Self {
        Self {
            now: Instant::now(),
            deadlines: BTreeSet::new(),
            by_owner: SecondaryMap::with_capacity(capacity),
        }
    }

    pub(in crate::fabric_node::core) fn cancel(&mut self, owner: ParticipantHandle) {
        if let Some(previous) = self.by_owner.remove(owner) {
            self.deadlines.remove(&(previous, owner));
        }
    }

    pub(in crate::fabric_node::core) fn schedule(&mut self, owner: ParticipantHandle, at: Instant) {
        self.cancel(owner);
        let at = at.max(self.now);
        self.by_owner.insert(owner, at);
        self.deadlines.insert((at, owner));
    }

    pub(in crate::fabric_node::core) fn wake(&mut self, owner: ParticipantHandle) {
        self.schedule(owner, self.now);
    }

    pub(in crate::fabric_node::core) fn next_deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|&(at, _)| at)
    }

    pub(in crate::fabric_node::core) fn drain_expired(
        &mut self,
        now: Instant,
        mut deliver: impl FnMut(ParticipantHandle),
    ) {
        debug_assert!(now >= self.now, "fixture timer clock moved backwards");
        self.now = now;
        while let Some(&(deadline, owner)) = self.deadlines.first() {
            if deadline > now {
                break;
            }
            self.cancel(owner);
            deliver(owner);
        }
    }
}
