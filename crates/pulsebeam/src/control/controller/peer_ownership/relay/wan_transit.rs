use pulsebeam_link::NetworkId;
use pulsebeam_runtime::time::Instant;

use crate::{
    control::controller::ownership::observations::EndpointFact, entity::EndpointKey,
    route::fabric::LiveNetworkChild,
};

use super::wan_source::WanSourceWindow;

pub(in crate::control) const SHARD: crate::id::ShardId = crate::id::ShardId::new(0);

pub(in crate::control) struct Advertisement {
    pub(in crate::control) source: WanSourceWindow,
    pub(in crate::control) endpoint: (EndpointKey, EndpointFact),
    pub(in crate::control) upstream: NetworkId,
    pub(in crate::control) upstream_cut: Option<std::num::NonZeroU64>,
    pub(in crate::control) expires: Instant,
}

impl Advertisement {
    pub(in crate::control) fn same_source(&self, other: &Self) -> bool {
        self.source.same_window(other.source)
            && self.source.origin == other.source.origin
            && self.source.lineage == other.source.lineage
            && self.endpoint == other.endpoint
            && self.upstream == other.upstream
            && self.upstream_cut == other.upstream_cut
    }
}

pub(in crate::control) struct Export {
    pub(in crate::control) source: WanSourceWindow,
    pub(in crate::control) input: LiveNetworkChild,
    pub(in crate::control) expires: Instant,
}
