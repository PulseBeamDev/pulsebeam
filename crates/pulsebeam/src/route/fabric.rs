use pulsebeam_core::rtp_window::{Receipts, Repeated};
use std::num::NonZeroU64;

use pulsebeam_runtime::time::Instant;

use crate::{entity::PublicationKey, id::ShardId, route::NodeRouteAddress};

pub mod local;
pub(crate) mod network_repair;
pub(crate) mod relay;
pub(crate) mod subscriber;
pub(crate) mod target_demand;

/// The destination installs this exact source incarnation before accepting
/// in-process offers. No publishing or receiving shard handle crosses the lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShardBinding {
    pub destination: NodeRouteAddress,
    pub publication: PublicationKey,
    pub origin: ShardId,
    pub incarnation: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RtpSourceEncoding {
    pub primary: crate::media::Ssrc,
    pub rid: Option<crate::media::Rid>,
    pub payload_type: crate::media::Pt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DataPublisher {
    pub publication: crate::entity::PublicationKey,
    pub connection: crate::entity::ConnectionId,
    pub incarnation: NonZeroU64,
}

/// One destination of a live receive route. Association and full key are
/// supplied by Link; the remaining identity comes from the installed plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveNetworkChild {
    pub ingress: pulsebeam_link::FabricIngress,
    pub destination: NodeRouteAddress,
    pub publication: PublicationKey,
    pub incarnation: NonZeroU64,
    pub sequence_anchor: u64,
    pub emission: local::Emission,
    pub window: pulsebeam_core::fabric::wan::Window,
}

impl LiveNetworkChild {
    pub(crate) fn valid_window(self) -> bool {
        self.ingress.purpose == pulsebeam_link::FabricPurpose::Live
            && self.window.profile() == self.emission.profile()
            && self.window.emission() == self.emission.wire_profile().1
            && self.window.ssrc().get().to_be_bytes() == self.ingress.key.to_bytes()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowTiming {
    pub position: u64,
    timestamp: u32,
    capture: pulsebeam_clock::deadline::Timing,
}

impl local::Emission {
    pub(crate) fn capture_rate(self) -> Option<pulsebeam_clock::time::ClockRate> {
        if self.profile() == pulsebeam_core::fabric::Profile::Data {
            return None;
        }
        pulsebeam_clock::time::ClockRate::new(self.clock_rate)
    }
}

impl WindowTiming {
    pub(crate) fn new(
        position: u64,
        emission: local::Emission,
        capture: pulsebeam_clock::deadline::Timing,
    ) -> Option<Self> {
        let timestamp = emission.capture_rate()?.timestamp(capture.instant).ok()?.0;
        Some(Self {
            position,
            timestamp,
            capture,
        })
    }

    pub(crate) fn capture_for(
        self,
        position: u64,
        packet: &local::OwnedPacket,
    ) -> Option<pulsebeam_clock::deadline::Timing> {
        (self.position == position && self.timestamp == packet.header().timestamp)
            .then_some(self.capture)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LiveNextHop {
    pub peer: pulsebeam_link::NetworkId,
    pub key: pulsebeam_link::NodeRouteKey,
}

#[derive(Clone, Debug)]
pub(crate) struct CompiledPublisherSend {
    pub publisher: crate::shard_update::PublisherAnchor,
    pub shard: crate::id::ShardId,
    pub next: LiveNextHop,
    pub tx: crate::link::wan_host::WanTx,
}

impl CompiledPublisherSend {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.next == other.next
            && self.shard == other.shard
            && self.publisher == other.publisher
            && self.tx == other.tx
    }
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

#[derive(Clone, Debug)]
pub(crate) struct CompiledLiveRelay {
    pub input: LiveNetworkChild,
    pub next: LiveNextHop,
    pub tx: crate::link::wan_host::WanTx,
}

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

#[derive(Clone, Debug)]
pub(crate) struct ShardOffer {
    pub binding: ShardBinding,
    pub interests_through: u64,
    pub arrival: Instant,
    pub ready_at: Option<std::time::Instant>,
    pub sequence: u64,
    pub packet: local::OwnedPacket,
}

const POSITIONS: u64 = Receipts::<64>::SPAN as u64;

#[derive(Default)]
pub struct LiveAdmissions(Receipts<64>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveOffer {
    Enqueued,
    Refused,
    Duplicate,
    Stale,
    AheadOfSource,
}

impl LiveAdmissions {
    /// `source_high` is the canonical identity owner's validated high-water
    /// mark, not a wire sequence or a number supplied by the output. Advance
    /// retirement even when the queue is full, but consume this position only
    /// if `enqueue` returns true. The closure must not publish on refusal.
    pub fn offer(
        &mut self,
        source_high: u64,
        sequence: u64,
        enqueue: impl FnOnce() -> bool,
    ) -> LiveOffer {
        if sequence > source_high {
            return LiveOffer::AheadOfSource;
        }
        self.0.advance(source_high);
        match self.0.check(sequence) {
            Err(Repeated::Stale) => LiveOffer::Stale,
            Err(Repeated::Duplicate) => LiveOffer::Duplicate,
            Ok(()) if !enqueue() => LiveOffer::Refused,
            Ok(()) => {
                self.0.record(sequence);
                LiveOffer::Enqueued
            }
        }
    }
}

#[cfg(test)]
mod tests;
