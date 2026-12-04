use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use pulsebeam_fabric::media::{
    expectation,
    reliable::{ReceiverObligation, WireReceiverToken},
};
pub(crate) use pulsebeam_fabric::media::{target_demand, timing::WindowTiming};
use pulsebeam_runtime::time::Instant;

use crate::{entity::PublicationKey, id::ShardId, route::NodeRouteAddress};

pub use pulsebeam_fabric::media::fanout as local;
pub(crate) mod network_repair;
pub(crate) mod relay;

/// The destination installs this exact source incarnation before accepting
/// in-process offers. No publishing or receiving shard handle crosses the lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShardBinding {
    pub destination: NodeRouteAddress,
    pub publication: PublicationKey,
    pub origin: ShardId,
    pub incarnation: NonZeroU64,
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaCutoff(Arc<AtomicBool>);

impl WorkerMediaCutoff {
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub(crate) fn fence(&self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaControl {
    pub(crate) cutoff: WorkerMediaCutoff,
    pub(crate) prepared: pulsebeam_fabric::media::worker::PreparedMediaControl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RtpSourceEncoding {
    pub primary: crate::media::Ssrc,
    pub rid: Option<crate::media::Rid>,
    pub payload_type: crate::media::Pt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShardDataReceiver {
    pub(crate) connection: crate::entity::ConnectionId,
    pub(crate) branch: NonZeroU64,
}

impl ShardDataReceiver {
    pub(crate) fn obligation(self) -> ReceiverObligation {
        ReceiverObligation {
            receiver: WireReceiverToken(*self.connection.as_bytes()),
            generation: self.branch,
        }
    }

    pub(crate) fn from_obligation(obligation: ReceiverObligation) -> Self {
        Self {
            connection: crate::entity::ConnectionId::from_bytes(obligation.receiver.0),
            branch: obligation.generation,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShardDataReady {
    pub(crate) binding: ShardBinding,
    pub(crate) receiver: ShardDataReceiver,
    pub(crate) reference: u64,
}

#[cfg(any(test, feature = "sim"))]
pub(crate) type ShardDataExpectation =
    pulsebeam_fabric::media::reliable::ShardNotice<ShardBinding, ShardDataReceiver>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShardDataReceipt {
    pub(crate) binding: ShardBinding,
    pub(crate) unit: local::DataExpectation,
    pub(crate) branch: NonZeroU64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ShardDataRepair {
    pub(crate) binding: ShardBinding,
    pub(crate) receiver: ShardDataReceiver,
    pub(crate) request: local::RepairRequest,
}

#[derive(Clone, Debug)]
pub(crate) struct ShardDataRepairImage {
    pub(crate) repair: ShardDataRepair,
    pub(crate) sequence: u64,
    pub(crate) packet: local::OwnedPacket,
    pub(crate) expires: pulsebeam_runtime::time::Instant,
}

impl ShardDataRepairImage {
    pub(crate) fn into_worker(self) -> pulsebeam_fabric::media::worker::OrderedRepairImage {
        pulsebeam_fabric::media::worker::OrderedRepairImage {
            receiver: self.repair.receiver.obligation(),
            request: self.repair.request,
            sequence: self.sequence,
            packet: self.packet,
            expires: self.expires,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DataPublisher {
    pub publication: crate::entity::PublicationKey,
    pub connection: crate::entity::ConnectionId,
    pub incarnation: NonZeroU64,
}

pub(crate) use pulsebeam_fabric::wan::NetworkPacket;
pub(crate) type LiveNetworkChild = pulsebeam_fabric::wan::LiveNetworkChild<NodeRouteAddress>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NetworkDataExpectation {
    pub(crate) parent: LiveNetworkChild,
    pub(crate) unit: local::DataExpectation,
    pub(crate) expires: Instant,
}

pub(crate) use pulsebeam_fabric::wan::relay::LiveNextHop;

#[derive(Clone, Debug)]
pub(crate) struct CompiledPublisherSend {
    pub publisher: crate::shard_update::PublisherAnchor,
    pub shard: crate::id::ShardId,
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

#[derive(Debug)]
pub(crate) struct PublisherObservation {
    pub route: CompiledPublisherSend,
    pub unit: local::DataExpectation,
    pub outcome: local::PropagationOutcome,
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

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct ShardOffer {
    pub binding: ShardBinding,
    pub arrival: Instant,
    pub ready_at: Option<std::time::Instant>,
    pub sequence: u64,
    pub sender_ntp: Option<u64>,
    pub packet: local::OwnedPacket,
}

pub use pulsebeam_fabric::wan::live::{LiveAdmissions, LiveOffer};
