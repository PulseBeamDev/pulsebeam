use crate::media::reliable::{self, Bindings};

use super::{FabricBranchHandle, MAX_BRANCHES};
use crate::distribution::Subscriber;

pub use reliable::LIFETIME;
#[cfg(test)]
pub(super) use reliable::RETRY;

pub type PropagationStep = reliable::PropagationStep<FabricBranchHandle, Subscriber>;
pub(super) type Expectations = reliable::Expectations<LocalPaths>;

pub struct LocalPaths;

impl Bindings for LocalPaths {
    type Branch = FabricBranchHandle;
    type Destination = Subscriber;

    const MAX_RECEIVERS: usize = MAX_BRANCHES;
    const MAX_FRAGMENTS: u16 = pulsebeam_proto::data_record::MAX_FRAGMENTS;
}
