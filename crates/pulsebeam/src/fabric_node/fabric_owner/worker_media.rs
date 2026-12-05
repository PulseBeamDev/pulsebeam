use std::num::NonZeroU64;

use pulsebeam_fabric::media::worker::{MediaAdmission, MediaOwner};
use pulsebeam_fabric::media::{
    fanout as local,
    reliable::{ReceiverObligation, WireReceiverToken},
};

use crate::{entity::PublicationKey, route::RoutePartition};

/// The destination installs this exact source incarnation before accepting
/// in-process offers. No publishing or receiving shard handle crosses the lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WorkerMediaRelation {
    pub destination: RoutePartition,
    pub publication: PublicationKey,
    pub origin: RoutePartition,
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
    pub(crate) fn cutoff(&self) -> &MediaAdmission {
        match self {
            Self::Sender { control, .. } | Self::Receiver { control, .. } => &control.cutoff,
        }
    }

    pub(crate) fn partition(&self) -> RoutePartition {
        match self {
            Self::Receiver { binding, .. } => binding.destination,
            Self::Sender { binding, .. } => binding.origin,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaInstallReceipt {
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) cutoff: MediaAdmission,
    pub(crate) side: MediaOwner,
    pub(crate) installed: bool,
}

impl WorkerMediaInstallReceipt {
    pub(crate) fn partition(&self) -> RoutePartition {
        match self.side {
            MediaOwner::Sender => self.binding.origin,
            MediaOwner::Receiver => self.binding.destination,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaRetirement {
    pub(crate) publisher: crate::entity::ConnectionId,
    pub(crate) binding: WorkerMediaRelation,
    pub(crate) replica: Option<pulsebeam_fabric::media::worker::Replica>,
    pub(crate) cutoff: MediaAdmission,
}

#[derive(Debug)]
pub(crate) struct WorkerMediaWithdrawal {
    pub(crate) retirement: WorkerMediaRetirement,
    pub(crate) owner: MediaOwner,
}

impl WorkerMediaWithdrawal {
    pub(crate) fn partition(&self) -> RoutePartition {
        match self.owner {
            MediaOwner::Sender => self.retirement.binding.origin,
            MediaOwner::Receiver => self.retirement.binding.destination,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkerMediaControl {
    pub(crate) cutoff: MediaAdmission,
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
