//! Authenticated declaration exchange on Link, with reachability reduced in Fabric.

mod exchange;

pub(crate) use exchange::Exchange;
pub use pulsebeam_fabric::declarations::Role;
pub(crate) use pulsebeam_fabric::declarations::{Declaration, Kind};
#[cfg(not(all(test, feature = "cluster-tests")))]
pub(crate) use pulsebeam_fabric::declarations::{Finalized, MAX_INTERESTS};
