use pulsebeam_core::identity::NodeId;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
pub(super) mod search;
/// A restart changes every incident link, even when a node keeps its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Member {
    pub(crate) node: NodeId,
    pub(crate) generation: NonZeroU64,
}
impl Member {
    pub(crate) fn meets_floor(self, floor: NonZeroU64) -> bool {
        self.generation >= floor
    }
}
