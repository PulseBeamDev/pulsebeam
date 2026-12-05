use std::num::NonZeroU64;

pub(crate) use pulsebeam_fabric::media::worker::{
    MediaAdmission as WorkerMediaCutoff, MediaBindingId as WorkerMediaBindingId,
    MediaOwner as WorkerMediaOwner,
};

use pulsebeam_fabric::media::{
    expectation,
    reliable::{ReceiverObligation, WireReceiverToken},
};
pub(crate) use pulsebeam_fabric::media::{target_demand, timing::WindowTiming};
use pulsebeam_runtime::time::Instant;

use crate::{entity::PublicationKey, id::ShardId, route::NodeRouteAddress};

pub use pulsebeam_fabric::media::fanout as local;
pub(crate) mod membership;
pub(crate) mod network_repair;
pub(crate) mod relay;

/// The destination installs this exact source incarnation before accepting
/// in-process offers. No publishing or receiving shard handle crosses the lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerMediaRelation {
    pub destination: ShardId,
    pub publication: PublicationKey,
    pub origin: ShardId,
    pub incarnation: NonZeroU64,
}

#[allow(
    clippy::large_enum_variant,
    reason = "control-plane requests are boxed on the Fabric owner lane"
)]
#[derive(Debug, Clone)]
pub(crate) enum WorkerMediaInstall {
    Receiver {
        binding: WorkerMediaRelation,
        encoding: Option<RtpSourceEncoding>,
        emission: local::Emission,
        replica: Option<pulsebeam_fabric::media::worker::Replica>,
        control: WorkerMediaControl,
    },
    Sender {
        binding: WorkerMediaRelation,
        group: Option<pulsebeam_fabric::media::worker::PreparedMediaGroup>,
        control: WorkerMediaControl,
    },
}

impl WorkerMediaInstall {
    pub(crate) fn cutoff(&self) -> &WorkerMediaCutoff {
        match self {
            Self::Sender { control, .. } | Self::Receiver { control, .. } => &control.cutoff,
        }
    }

    pub(crate) fn shard(&self) -> ShardId {
        match self {
            Self::Receiver { binding, .. } => binding.destination,
            Self::Sender { binding, .. } => binding.origin,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaInstallReceipt {
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) cutoff: WorkerMediaCutoff,
    pub(crate) side: WorkerMediaOwner,
    pub(crate) installed: bool,
}

impl WorkerMediaInstallReceipt {
    pub(crate) fn shard(&self) -> ShardId {
        match self.side {
            WorkerMediaOwner::Sender => self.binding.origin,
            WorkerMediaOwner::Receiver => self.binding.destination,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaRetirement {
    pub(crate) publisher: crate::entity::ConnectionId,
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) replica: Option<pulsebeam_fabric::media::worker::Replica>,
    pub(crate) cutoff: WorkerMediaCutoff,
}

#[derive(Debug)]
pub(crate) struct WorkerMediaWithdrawal {
    pub(crate) retirement: WorkerMediaRetirement,
    pub(crate) owner: WorkerMediaOwner,
}

impl WorkerMediaWithdrawal {
    pub(crate) fn shard(&self) -> ShardId {
        match self.owner {
            WorkerMediaOwner::Sender => self.retirement.binding.origin,
            WorkerMediaOwner::Receiver => self.retirement.binding.destination,
        }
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
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) port: pulsebeam_fabric::distribution::ChildPort,
    pub(crate) receiver: ShardDataReceiver,
    pub(crate) reference: u64,
}

#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "one admission and drain word per issued ordered receiver"
)]
pub(crate) struct OrderedReceiverPermit {
    target: ShardDataReady,
    issued_at: u64,
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl OrderedReceiverPermit {
    const LIVE: u8 = 0;
    const FENCED: u8 = 1;
    const DRAINED: u8 = 2;

    pub(crate) fn new(target: ShardDataReady, issued_at: u64) -> Self {
        Self {
            target,
            issued_at,
            state: Default::default(),
        }
    }

    pub(crate) fn target(&self) -> ShardDataReady {
        self.target
    }

    pub(crate) fn issued_at(&self) -> u64 {
        self.issued_at
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Acquire) == Self::LIVE
    }

    pub(crate) fn fence(&self) {
        self.state
            .fetch_max(Self::FENCED, std::sync::atomic::Ordering::AcqRel);
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Acquire) == Self::DRAINED
    }

    pub(crate) fn confirm_drained(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.state
            .compare_exchange(
                Self::FENCED,
                Self::DRAINED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShardDataReceipt {
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) unit: local::DataExpectation,
    pub(crate) branch: NonZeroU64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ShardDataRepair {
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) receiver: ShardDataReceiver,
    pub(crate) request: local::RepairRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DataPublisher {
    pub publication: crate::entity::PublicationKey,
    pub connection: crate::entity::ConnectionId,
    pub incarnation: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PublisherAnchor {
    pub publication: crate::entity::PublicationKey,
    pub connection: crate::entity::ConnectionId,
    pub incarnation: NonZeroU64,
    pub emission: local::Emission,
}

impl PublisherAnchor {
    pub(crate) fn data_publisher(self) -> Option<DataPublisher> {
        (self.emission == local::Emission::DATA).then_some(DataPublisher {
            publication: self.publication,
            connection: self.connection,
            incarnation: self.incarnation,
        })
    }
}

impl From<DataPublisher> for PublisherAnchor {
    fn from(publisher: DataPublisher) -> Self {
        Self {
            publication: publisher.publication,
            connection: publisher.connection,
            incarnation: publisher.incarnation,
            emission: local::Emission::DATA,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PublisherPosition {
    pub sequence: u64,
    pub timing: Option<pulsebeam_clock::domain::Projection>,
    pub ladder: Option<crate::rtp::monitor::MeasuredTargetLadder>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PublicationHolder {
    pub shard: ShardId,
    pub publication: crate::entity::PublicationKey,
    pub publisher: crate::entity::ConnectionId,
}

impl PublicationHolder {
    pub(crate) fn source(self) -> PublicationSource {
        PublicationSource {
            publication: self.publication,
            publisher: self.publisher,
        }
    }
}

#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "share one monotonic physical drain counter across generations of an issued publication holder"
)]
pub(crate) struct PublicationResidence {
    pub holder: PublicationHolder,
    pub issued_at: u64,
    drained_through: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl PublicationResidence {
    pub(crate) fn new(holder: PublicationHolder, issued_at: u64) -> Self {
        Self {
            holder,
            issued_at,
            drained_through: Default::default(),
        }
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.drained_through
            .load(std::sync::atomic::Ordering::Acquire)
            >= self.issued_at
    }

    pub(crate) fn confirm_drained(&self, generation: u64) {
        debug_assert!(generation >= self.issued_at);
        self.drained_through
            .fetch_max(generation, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PublicationSource {
    pub publication: crate::entity::PublicationKey,
    pub publisher: crate::entity::ConnectionId,
}

impl From<&crate::track::Track> for PublicationSource {
    fn from(track: &crate::track::Track) -> Self {
        Self {
            publication: track.id(),
            publisher: track.meta().connection_id,
        }
    }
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
    pub publisher: PublisherAnchor,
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct PublisherInterest {
    pub shard: ShardId,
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

pub use pulsebeam_fabric::wan::live::{LiveAdmissions, LiveOffer};
