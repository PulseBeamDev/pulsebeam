//! Admitted regional authority, separate from declarations and route discovery.

use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_core::identity::NodeId;
use pulsebeam_runtime::time::{Duration, Instant};
use serde::{Deserialize, Serialize};

pub mod forwarding;
pub mod frames;
pub mod routes;
pub mod topology;

pub use topology::RegionTree;

/// A restart changes every incident link, even when a node keeps its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Member {
    pub node: NodeId,
    pub generation: NonZeroU64,
}

#[derive(Default)]
pub struct ControlEpoch(u64);

impl ControlEpoch {
    /// Advance only when a lane is installed. Exhaustion must not consume a replacement.
    pub fn install<T>(&mut self, open: impl FnOnce() -> Option<T>) -> Option<(NonZeroU64, T)> {
        let next = self.0.checked_add(1).and_then(NonZeroU64::new)?;
        let lane = open()?;
        self.0 = next.get();
        Some((next, lane))
    }
}

pub struct AssociationLease(Instant);

impl AssociationLease {
    pub fn new(now: Instant, lifetime: Duration) -> Self {
        Self(now.checked_add(lifetime).unwrap_or(now))
    }

    pub fn is_live(&self, now: Instant) -> bool {
        now < self.0
    }

    pub fn must_retire(&self, now: Instant, regional: bool, control_closed: bool) -> bool {
        !self.is_live(now) || (!regional && control_closed)
    }

    pub fn has_view(
        &self,
        now: Instant,
        control_ready: bool,
        regional_view: Option<Instant>,
    ) -> bool {
        self.is_live(now) && (control_ready || regional_view.is_some_and(|until| now < until))
    }
}

#[derive(Clone, Debug)]
pub struct AdmittedBoots {
    local: Member,
    remote: BTreeMap<NodeId, NonZeroU64>,
}

impl AdmittedBoots {
    pub fn new(local: Member) -> Self {
        Self {
            local,
            remote: BTreeMap::new(),
        }
    }

    /// Install an authenticated boot for an enrolled remote node.
    pub fn admit(&mut self, member: Member, floor: NonZeroU64) -> bool {
        let Member { node, generation } = member;
        if node == self.local.node
            || generation < floor
            || self.remote.get(&node).is_some_and(|old| *old > generation)
        {
            return false;
        }
        self.remote.insert(node, generation);
        true
    }

    pub fn current(&self, node: NodeId) -> Option<Member> {
        if node == self.local.node {
            Some(self.local)
        } else {
            Some(Member {
                node,
                generation: *self.remote.get(&node)?,
            })
        }
    }

    pub fn withdraw(&mut self, member: Member) {
        if self.remote.get(&member.node) == Some(&member.generation) {
            self.remote.remove(&member.node);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_control_lane_does_not_revoke_a_fresh_regional_view() {
        let now = Instant::now();
        let view_until = now.checked_add(Duration::from_secs(1)).unwrap();
        let lease = AssociationLease::new(now, Duration::from_secs(2));
        assert!(lease.has_view(now, false, Some(view_until)));
        assert!(!lease.must_retire(now, true, true));
        assert!(lease.must_retire(now, false, true));
        assert!(!lease.has_view(view_until, false, Some(view_until)));
        let finally = now.checked_add(Duration::from_secs(2)).unwrap();
        assert!(lease.must_retire(finally, true, false));
    }

    #[test]
    fn control_epoch_only_advances_on_install() {
        let mut epochs = ControlEpoch::default();
        assert_eq!(epochs.install(|| None::<()>), None);
        assert_eq!(epochs.install(|| Some(())), Some((NonZeroU64::MIN, ())));
        assert_eq!(epochs.install(|| None::<()>), None);
        assert_eq!(
            epochs.install(|| Some(())),
            Some((NonZeroU64::new(2).unwrap(), ()))
        );

        let mut exhausted = ControlEpoch(u64::MAX);
        assert_eq!(
            exhausted.install::<()>(|| panic!("exhausted epoch consumed a lane")),
            None
        );
    }
}
