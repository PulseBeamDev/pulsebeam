//! Transport adapters for the regional mesh.

use std::num::NonZeroU16;

#[cfg(not(all(test, feature = "cluster-tests")))]
use super::declarations::Role;

pub(super) use pulsebeam_fabric::mesh::MAX_MEMBERS;
#[cfg(not(all(test, feature = "cluster-tests")))]
pub(crate) use pulsebeam_fabric::mesh::{Exchange, Outbound};
pub(crate) use pulsebeam_fabric::regional::Member;

#[cfg(not(all(test, feature = "cluster-tests")))]
pub(crate) struct Port {
    pub(crate) sessions: pulsebeam_runtime::sync::mpsc::Receiver<pulsebeam_link::PeerControl>,
    pub(crate) roles: (Role, Role),
    pub(crate) cost: LinkCost,
}

#[cfg(not(all(test, feature = "cluster-tests")))]
pub(crate) enum LinkCost {
    #[cfg(not(feature = "sim"))]
    Fixed(NonZeroU16),
    #[cfg(feature = "sim")]
    Sim(SimLinkCost),
}

#[cfg(not(all(test, feature = "cluster-tests")))]
impl LinkCost {
    pub(crate) fn get(&self) -> NonZeroU16 {
        match self {
            #[cfg(not(feature = "sim"))]
            Self::Fixed(cost) => *cost,
            #[cfg(feature = "sim")]
            Self::Sim(cost) => cost.get(),
        }
    }
}

#[cfg(feature = "sim")]
#[derive(Clone)]
pub struct SimLinkCost(
    #[allow(
        clippy::disallowed_types,
        reason = "simulator and controller share one independently updated link cost, never packet state"
    )]
    std::sync::Arc<std::sync::atomic::AtomicU16>,
);

#[cfg(feature = "sim")]
impl SimLinkCost {
    #[allow(
        clippy::disallowed_types,
        reason = "allocates the shared simulator cost once, outside the packet path"
    )]
    pub fn new(cost: NonZeroU16) -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU16::new(
            cost.get(),
        )))
    }

    pub fn set(&self, cost: NonZeroU16) {
        self.0
            .store(cost.get(), std::sync::atomic::Ordering::Relaxed);
    }

    fn get(&self) -> NonZeroU16 {
        NonZeroU16::new(self.0.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or_else(default_link_cost)
    }
}

pub(super) const fn default_link_cost() -> NonZeroU16 {
    const { NonZeroU16::new(100).unwrap() }
}
