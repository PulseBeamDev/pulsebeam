use pulsebeam_fabric::{
    media::{expectation, fanout as local, target_demand},
    wan::relay::LiveNextHop,
};
use pulsebeam_runtime::time::Instant;

use crate::{
    route::RoutePartition,
    route::{NodeRouteAddress, publication::PublisherAnchor},
};

pub(crate) mod relay;
pub(crate) mod repair;

pub(crate) type LiveNetworkChild = pulsebeam_fabric::wan::LiveNetworkChild<NodeRouteAddress>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NetworkDataExpectation {
    pub(crate) parent: LiveNetworkChild,
    pub(crate) unit: local::DataExpectation,
    pub(crate) expires: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledPublisherSend {
    pub publisher: PublisherAnchor,
    pub shard: crate::route::RoutePartition,
    pub next: LiveNextHop,
    pub tx: crate::link::wan_host::WanTx,
}

impl expectation::Path for CompiledPublisherSend {
    fn matches(&self, other: &Self) -> bool {
        self.next == other.next
            && self.shard == other.shard
            && self.publisher == other.publisher
            && self.tx == other.tx
    }

    fn deadline(&self) -> Instant {
        self.tx.expires()
    }
}

pub(crate) type PublisherExpectation = expectation::Notice<CompiledPublisherSend>;
pub(crate) type PublisherExpectationStep = expectation::Step<CompiledPublisherSend>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PublisherInterest {
    pub shard: RoutePartition,
    pub publisher: PublisherAnchor,
    pub expires: Instant,
}

#[derive(Clone, Debug)]
pub(crate) struct PublisherObservation {
    pub route: CompiledPublisherSend,
    pub unit: local::DataExpectation,
    pub outcome: local::PropagationOutcome,
    pub expires: Instant,
}

#[derive(Debug)]
pub(crate) enum PublisherSendChange {
    Install {
        route: CompiledPublisherSend,
        lifetime: pulsebeam_link::BindingCutoff,
    },
    Retire(CompiledPublisherSend),
    Demand(CompiledPublisherSend, target_demand::VersionedUpdate),
}

impl PublisherSendChange {
    pub(crate) fn route(&self) -> &CompiledPublisherSend {
        match self {
            Self::Install { route, .. } | Self::Retire(route) | Self::Demand(route, _) => route,
        }
    }
}

pub(crate) type CompiledLiveRelay =
    pulsebeam_fabric::wan::relay::LiveRelay<NodeRouteAddress, crate::link::wan_host::WanTx>;

#[derive(Debug)]
pub(crate) enum LiveRelayChange {
    Install(CompiledLiveRelay),
    Retire(CompiledLiveRelay),
    Demand(CompiledLiveRelay, target_demand::VersionedUpdate),
}

impl LiveRelayChange {
    pub(crate) fn route(&self) -> &CompiledLiveRelay {
        match self {
            Self::Install(route) | Self::Retire(route) | Self::Demand(route, _) => route,
        }
    }
}
