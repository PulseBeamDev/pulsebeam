//! Exact regional repair tickets and admission on an installed branch.

use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_core::{
    fabric::{Profile, wan::Window},
    identity::{ConnectionId, PublicationKey, TrackKind},
};
use pulsebeam_link::FabricIngress;
use pulsebeam_runtime::time::{Duration, Instant};

use crate::media::{
    emission::Emission,
    repair::{RepairFragment, RepairRequest},
};

use super::{LiveNetworkChild, NetworkPacket, OwnedPacket};

const PENDING_LIMIT: usize = 32;
pub const MAX_REPAIR_LIFETIME: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaInterest<A> {
    pub parent: LiveNetworkChild<A>,
    pub branch: NonZeroU64,
    pub position: u64,
    pub expires: Instant,
}

pub const fn supports_media_refresh(profile: Profile) -> bool {
    matches!(profile, Profile::H264 | Profile::Vp9)
}

/// Repair authority is separate from live relay authority: it names one
/// authenticated ingress, source incarnation, and destination branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepairRoute {
    pub ingress: FabricIngress,
    pub publication: PublicationKey,
    pub source: NonZeroU64,
    pub branch: NonZeroU64,
    pub major: u8,
    pub revision: u8,
    pub emission: Emission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Demand {
    pub request: RepairRequest,
    pub sequence: u64,
    pub expires: Instant,
}

impl Demand {
    pub fn wire_sequence(self) -> u32 {
        let [a, b, c, d, ..] = self.sequence.to_le_bytes();
        u32::from_le_bytes([a, b, c, d])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interest<A> {
    pub parent: LiveNetworkChild<A>,
    pub receiver: ConnectionId,
    pub branch: NonZeroU64,
    pub request: RepairRequest,
    pub expires: Instant,
}

#[derive(Debug)]
pub enum InterestEvent<A> {
    Request(Interest<A>),
    Cancel(Interest<A>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepairChild<A> {
    pub parent: FabricIngress,
    pub route: RepairRoute,
    pub destination: A,
    pub receiver: ConnectionId,
    pub demand: Demand,
    pub window: Option<Window>,
}

impl<A: Copy + Eq> RepairChild<A> {
    pub fn matches_parent(self, parent: LiveNetworkChild<A>) -> bool {
        let route = self.route;
        parent.ingress == self.parent
            && parent.destination == self.destination
            && parent.publication == route.publication
            && parent.incarnation == route.source
            && parent.emission == route.emission
            && parent.major == route.major
            && parent.revision == route.revision
            && parent.ingress.association == route.ingress.association
            && parent.ingress.key != route.ingress.key
            && parent.ingress.purpose == pulsebeam_link::FabricPurpose::Live
            && route.ingress.purpose == pulsebeam_link::FabricPurpose::RepairOnly
            && match (parent.window, self.window) {
                (None, None) => true,
                (Some(live), Some(repair)) => {
                    repair.ssrc().get().to_be_bytes() == route.ingress.key.to_bytes()
                        && live.repair_window(self.demand.sequence, repair.ssrc()).ok()
                            == Some(repair)
                }
                _ => false,
            }
    }

    pub fn accept_image(self, image: NetworkPacket) -> Option<OwnedPacket> {
        (self.window == Some(image.window) && image.position == self.demand.sequence)
            .then_some(image.packet)
    }
}

/// A WAN-only receive ticket for one exact RTP source position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaRepairChild<A> {
    pub parent: LiveNetworkChild<A>,
    pub window: Window,
    pub position: u64,
    pub expires: Instant,
}

impl<A: Copy + Eq> MediaRepairChild<A> {
    pub fn valid(self) -> bool {
        self.parent.ingress.purpose == pulsebeam_link::FabricPurpose::Live
            && self.parent.window.is_some_and(|live| {
                live.profile() != Profile::Data
                    && live.contains(self.position)
                    && live.repair_window(self.position, self.window.ssrc()).ok()
                        == Some(self.window)
            })
    }

    pub fn ingress(self) -> FabricIngress {
        FabricIngress {
            association: self.parent.ingress.association,
            key: pulsebeam_link::NodeRouteKey::from_bytes(self.window.ssrc().get().to_be_bytes()),
            purpose: pulsebeam_link::FabricPurpose::RepairOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Installed,
    Replay,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Pending,
    Acknowledged,
    Claimed,
}

struct Entry {
    demand: Demand,
    phase: Phase,
}

pub struct RepairIngress {
    route: RepairRoute,
    expires: Instant,
    last: Option<NonZeroU64>,
    entries: BTreeMap<RepairFragment, Entry>,
}

impl RepairIngress {
    pub fn new(route: RepairRoute, expires: Instant) -> Option<Self> {
        (route.publication.kind() == TrackKind::Data
            && route.ingress.purpose == pulsebeam_link::FabricPurpose::RepairOnly
            && route.ingress.key != pulsebeam_link::NodeRouteKey::from_bytes([0; 4])
            && route.emission.profile() == Profile::Data
            && route.emission.fits_registry(route.major, route.revision))
        .then(|| Self {
            route,
            expires,
            last: None,
            entries: BTreeMap::new(),
        })
    }

    pub fn install(&mut self, route: RepairRoute, demand: Demand, now: Instant) -> Admission {
        if route != self.route
            || now >= self.expires
            || now >= demand.expires
            || demand.expires > self.expires
            || demand.request.fragment.index >= pulsebeam_proto::data_record::MAX_FRAGMENTS
        {
            return Admission::Refused;
        }
        self.entries.retain(|_, entry| now < entry.demand.expires);
        let fragment = demand.request.fragment;
        if self
            .entries
            .get(&fragment)
            .is_some_and(|entry| entry.demand == demand)
        {
            return Admission::Replay;
        }
        if self.last.is_some_and(|last| demand.request.id <= last) {
            return Admission::Refused;
        }
        self.last = Some(demand.request.id);
        if self.entries.contains_key(&fragment) || self.entries.len() >= PENDING_LIMIT {
            return Admission::Refused;
        }
        self.entries.insert(
            fragment,
            Entry {
                demand,
                phase: Phase::Pending,
            },
        );
        Admission::Installed
    }

    fn current(&mut self, route: RepairRoute, demand: Demand, now: Instant) -> Option<&mut Entry> {
        if route != self.route || now >= self.expires || now >= demand.expires {
            return None;
        }
        self.entries
            .get_mut(&demand.request.fragment)
            .filter(|entry| entry.demand == demand)
    }

    pub fn acknowledge(&mut self, route: RepairRoute, demand: Demand, now: Instant) -> bool {
        let Some(entry) = self.current(route, demand, now) else {
            return false;
        };
        if entry.phase == Phase::Pending {
            entry.phase = Phase::Acknowledged;
        }
        true
    }

    /// The caller supplies the identity of a validated DATA record, not its
    /// wire SSRC or a unit inferred from ordering. Only this route's exact
    /// pending demand can claim the packet.
    pub fn claim(
        &mut self,
        ingress: FabricIngress,
        fragment: RepairFragment,
        sequence: u64,
        now: Instant,
    ) -> Option<Demand> {
        let entry = self.entries.get_mut(&fragment)?;
        if ingress != self.route.ingress
            || now >= entry.demand.expires
            || now >= self.expires
            || entry.demand.sequence != sequence
            || entry.phase != Phase::Acknowledged
        {
            return None;
        }
        entry.phase = Phase::Claimed;
        Some(entry.demand)
    }

    pub fn release(&mut self, route: RepairRoute, demand: Demand, now: Instant) -> bool {
        let Some(entry) = self
            .current(route, demand, now)
            .filter(|entry| entry.phase == Phase::Claimed)
        else {
            return false;
        };
        entry.phase = Phase::Acknowledged;
        true
    }

    pub fn handoff(
        &mut self,
        route: RepairRoute,
        demand: Demand,
        now: Instant,
        write: impl FnOnce() -> bool,
    ) -> bool {
        if self
            .current(route, demand, now)
            .is_none_or(|entry| entry.phase != Phase::Claimed)
            || !write()
        {
            return false;
        }
        self.entries.remove(&demand.request.fragment);
        true
    }

    #[cfg(test)]
    fn cancel(&mut self, route: RepairRoute, demand: Demand, now: Instant) -> bool {
        if self.current(route, demand, now).is_none() {
            return false;
        }
        self.entries.remove(&demand.request.fragment);
        true
    }
}

#[cfg(test)]
mod tests;
