//! Admitted regional authority, separate from declarations and route discovery.

use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_core::identity::NodeId;

#[derive(Clone, Debug)]
pub struct AdmittedBoots {
    local: (NodeId, NonZeroU64),
    remote: BTreeMap<NodeId, NonZeroU64>,
}

impl AdmittedBoots {
    pub fn new(node: NodeId, generation: NonZeroU64) -> Self {
        Self {
            local: (node, generation),
            remote: BTreeMap::new(),
        }
    }

    /// Install an authenticated boot for an enrolled remote node.
    pub fn admit(&mut self, node: NodeId, generation: NonZeroU64, floor: NonZeroU64) -> bool {
        if node == self.local.0
            || generation < floor
            || self.remote.get(&node).is_some_and(|old| *old > generation)
        {
            return false;
        }
        self.remote.insert(node, generation);
        true
    }

    pub fn current(&self, node: NodeId) -> Option<NonZeroU64> {
        if node == self.local.0 {
            Some(self.local.1)
        } else {
            self.remote.get(&node).copied()
        }
    }

    pub fn withdraw(&mut self, node: NodeId, generation: NonZeroU64) {
        if self.remote.get(&node) == Some(&generation) {
            self.remote.remove(&node);
        }
    }
}
