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
    pub major: u8,
    pub revision: u8,
    pub sequence_anchor: u64,
    pub emission: local::Emission,
    pub window: Option<pulsebeam_core::fabric::wan::Window>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowTiming {
    pub position: u64,
    pub capture: pulsebeam_clock::deadline::Timing,
}

impl WindowTiming {
    pub(crate) fn capture_for(
        self,
        image: &NetworkPacket,
    ) -> Option<pulsebeam_clock::deadline::Timing> {
        use pulsebeam_clock::time::ClockRate;
        use pulsebeam_core::fabric::Profile;
        let rate = match image.window.profile() {
            Profile::Opus => ClockRate::OPUS,
            Profile::Av1 | Profile::H264 | Profile::Vp8 | Profile::Vp9 | Profile::ByteRecord => {
                ClockRate::VIDEO
            }
            Profile::Data => return None,
        };
        (self.position == image.position
            && rate.timestamp(self.capture.instant).ok()?.0 == image.packet.header().timestamp)
            .then_some(self.capture)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NetworkPacket {
    pub(crate) expires: Instant,
    pub(crate) window: pulsebeam_core::fabric::wan::Window,
    pub(crate) position: u64,
    pub(crate) packet: local::OwnedPacket,
    pub(crate) omitted: Option<pulsebeam_core::fabric::wan::OmissionRun>,
    pub(crate) capture: Option<pulsebeam_clock::deadline::Timing>,
}

impl From<pulsebeam_link::wan::Received<local::OwnedPacket, pulsebeam_core::fabric::wan::Window>>
    for NetworkPacket
{
    fn from(
        input: pulsebeam_link::wan::Received<
            local::OwnedPacket,
            pulsebeam_core::fabric::wan::Window,
        >,
    ) -> Self {
        Self {
            expires: Instant::from_std(input.expires),
            window: input.route.descriptor(),
            position: input.position,
            packet: input.packet,
            omitted: None,
            capture: None,
        }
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
