use std::num::NonZeroU64;

use pulsebeam_fabric::media::fanout::Emission;

use crate::route::RoutePartition;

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
    pub emission: Emission,
}

impl PublisherAnchor {
    pub(crate) fn data_publisher(self) -> Option<DataPublisher> {
        (self.emission == Emission::DATA).then_some(DataPublisher {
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
            emission: Emission::DATA,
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
    pub shard: RoutePartition,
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
