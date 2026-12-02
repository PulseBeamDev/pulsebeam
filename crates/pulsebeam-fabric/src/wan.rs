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
use pulsebeam_link::{FabricIngress, wan::Received};

use crate::media::emission::Emission;

pub mod live;
pub mod relay;
pub mod repair;

pub type OwnedPacket = FabricPacket<Box<[u8]>>;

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
