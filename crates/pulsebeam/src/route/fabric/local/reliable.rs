use pulsebeam_fabric::media::reliable::{self, Bindings};

use super::{FabricBranchHandle, MAX_BRANCHES};
use crate::keys::ParticipantHandle;

pub(crate) use reliable::LIFETIME;
#[cfg(test)]
pub(super) use reliable::RETRY;

pub(crate) type PropagationStep = reliable::PropagationStep<FabricBranchHandle, ParticipantHandle>;
pub(super) type Expectations = reliable::Expectations<ShardPaths>;

pub(crate) struct ShardPaths;

impl Bindings for ShardPaths {
    type Branch = FabricBranchHandle;
    type Destination = ParticipantHandle;

    const MAX_RECEIVERS: usize = MAX_BRANCHES;
    const MAX_FRAGMENTS: u16 = pulsebeam_proto::data_record::MAX_FRAGMENTS;
}
