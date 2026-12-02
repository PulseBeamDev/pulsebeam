use std::num::NonZeroU64;

use pulsebeam_fabric::media::reliable::{self, Bindings};

use super::{FabricBranchHandle, MAX_BRANCHES};
use crate::{
    keys::ParticipantHandle,
    route::fabric::{ShardBinding, ShardDataReceiver},
    shard_update::CompiledRoute,
};

pub(crate) use reliable::LIFETIME;
#[cfg(test)]
pub(super) use reliable::RETRY;

pub(crate) type ShardDataCohort = reliable::ShardCohort<ShardPaths>;
pub(crate) type PropagationStep = reliable::PropagationStep<FabricBranchHandle, ParticipantHandle>;
pub(super) type Expectations = reliable::Expectations<ShardPaths>;

pub(crate) struct ShardPaths;

impl Bindings for ShardPaths {
    type Branch = FabricBranchHandle;
    type Destination = ParticipantHandle;
    type Shard = ShardBinding;
    type Route = CompiledRoute;
    type Receiver = ShardDataReceiver;

    const MAX_RECEIVERS: usize = MAX_BRANCHES;
    const MAX_FRAGMENTS: u16 = pulsebeam_proto::data_record::MAX_FRAGMENTS;

    fn route_is_live(route: &CompiledRoute) -> bool {
        route.tx.is_live()
    }

    fn incarnation(receiver: &ShardDataReceiver) -> NonZeroU64 {
        receiver.branch
    }

    #[cfg(feature = "sim")]
    fn reclaimed_shard_unit(sequence: u64) {
        crate::sim_metrics::record_expired_shard_data_reclaimed(sequence);
    }
}
