//! Authorized regional packet identities independent of edge routing slots.

use std::num::NonZeroU64;

use pulsebeam_clock::deadline::Timing;
use pulsebeam_core::{
    fabric::{
        FabricPacket,
        wan::{OmissionRun, Window},
    },
    identity::PublicationKey,
};
use pulsebeam_link::{
    FabricIngress, NetworkId,
    wan::{LiveDeadline, Received},
};
use pulsebeam_runtime::sync::CancellationToken;

use crate::media::emission::Emission;

pub mod codec;
pub mod egress;
pub mod live;
mod protection;
pub mod relay;
pub mod repair;
pub mod schedule;
pub mod service;
pub mod socket;

pub type OwnedPacket = FabricPacket<Box<[u8]>>;

/// A revocable parent permit for an exact admitted warm receive window.
#[derive(Clone)]
pub struct WarmFence {
    peer: NetworkId,
    window: Window,
    authority: NonZeroU64,
    deadline: LiveDeadline,
    revoked: CancellationToken,
}

impl WarmFence {
    pub fn new(
        peer: NetworkId,
        window: Window,
        authority: NonZeroU64,
        expires: std::time::Instant,
    ) -> Self {
        Self {
            peer,
            window,
            authority,
            deadline: LiveDeadline::new(expires),
            revoked: CancellationToken::new(),
        }
    }

    pub fn window(&self) -> Window {
        self.window
    }

    pub fn authority(&self) -> NonZeroU64 {
        self.authority
    }

    pub fn deadline(&self) -> &LiveDeadline {
        &self.deadline
    }

    pub fn revoke(&self) {
        self.revoked.cancel();
    }

    pub fn peer(&self) -> NetworkId {
        self.peer
    }

    pub fn is_live(&self) -> bool {
        !self.revoked.is_cancelled()
    }

    pub fn expires(&self) -> std::time::Instant {
        self.deadline.expires()
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.peer == other.peer && self.window == other.window && self.authority == other.authority
    }
}

/// One destination of a live receive route. Association and full key are
/// supplied by Link; the remaining identity comes from the installed plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveNetworkChild<A> {
    pub ingress: FabricIngress,
    pub destination: A,
    pub publication: PublicationKey,
    pub incarnation: NonZeroU64,
    pub major: u8,
    pub revision: u8,
    pub sequence_anchor: u64,
    pub emission: Emission,
    pub window: Option<Window>,
}

#[derive(Clone, Debug)]
pub struct NetworkPacket {
    pub window: Window,
    pub position: u64,
    pub packet: OwnedPacket,
    pub omitted: Option<OmissionRun>,
    pub capture: Option<Timing>,
}

impl From<Received<OwnedPacket, Window>> for NetworkPacket {
    fn from(input: Received<OwnedPacket, Window>) -> Self {
        Self {
            window: input.route.descriptor(),
            position: input.position,
            packet: input.packet,
            omitted: None,
            capture: None,
        }
    }
}
