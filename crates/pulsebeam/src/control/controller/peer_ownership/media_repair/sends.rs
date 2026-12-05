use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroU64},
};

use pulsebeam_link::BindingCutoff;
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::link::{
    routing::{
        relay::{LocatedRepair, MediaRepairLookup, MediaRepairParent},
        repair::MAX_REPAIR_LIFETIME,
    },
    wan_host::{ParentSend, WarmFence, WarmRepairPacket},
};

use super::{Demand, Ready};

const MAX_PENDING: usize = 32;
const MAX_REQUESTS: usize = 4096;

type RequestKey = (NonZeroU32, NonZeroU64, NonZeroU64);
pub(in crate::control::controller) enum Source {
    Shard(Box<MediaRepairParent>),
    Warm(WarmFence),
}

pub(in super::super) enum Receipt {
    Shard(oneshot::Receiver<Option<LocatedRepair>>),
    Warm(oneshot::Receiver<Option<WarmRepairPacket>>),
}

pub(in super::super) enum Packet {
    Shard(LocatedRepair),
    Warm(WarmRepairPacket),
}

impl From<LocatedRepair> for Packet {
    fn from(packet: LocatedRepair) -> Self {
        Self::Shard(packet)
    }
}

impl Packet {
    pub(in super::super) fn expires(&self) -> Instant {
        match self {
            Self::Shard(packet) => packet.expires,
            Self::Warm(packet) => packet.expires,
        }
    }

    fn limit(&mut self, deadline: Instant) {
        match self {
            Self::Shard(packet) => packet.expires = packet.expires.min(deadline),
            Self::Warm(packet) => packet.expires = packet.expires.min(deadline),
        }
    }
}

impl Receipt {
    fn try_recv(&mut self, position: u64) -> Result<Option<Packet>, oneshot::error::TryRecvError> {
        Ok(match self {
            Self::Shard(receipt) => receipt
                .try_recv()?
                .filter(|packet| packet.sequence == position)
                .map(Packet::Shard),
            Self::Warm(receipt) => receipt
                .try_recv()?
                .filter(|packet| packet.position == position)
                .map(Packet::Warm),
        })
    }
}

pub(in crate::control::controller) struct Grant {
    pub(in crate::control::controller) path: Source,
    pub(in crate::control::controller) parent: ParentSend,
    pub(in crate::control::controller) expires: Instant,
}

impl Grant {
    pub(in crate::control::controller) fn expires(&self) -> Instant {
        self.expires
    }

    pub(in crate::control::controller) fn apply_target_demand(
        self,
        io: &crate::control::peer_io::PeerIo,
        demand: super::super::target_demand::Demand,
        now: Instant,
    ) {
        use crate::link::routing::{
            LiveRelayChange, PublisherSendChange, relay::MediaRepairParent,
        };
        use pulsebeam_fabric::media::target_demand::VersionedUpdate;
        if self.parent.window.profile() != pulsebeam_core::fabric::Profile::Vp9 {
            return;
        }
        let Some(update) = demand.update(now, self.expires) else {
            return;
        };
        let update = VersionedUpdate {
            generation: demand.generation,
            update,
        };
        let Source::Shard(path) = self.path else {
            return;
        };
        match *path {
            MediaRepairParent::Publisher(route) => {
                let _ = crate::fabric_node::fabric_owner::FabricOwnerSender::change_publisher_send(
                    &io.fabric_owners,
                    PublisherSendChange::Demand(route, update),
                );
            }
            MediaRepairParent::Relay(route) => {
                let _ = crate::fabric_node::fabric_owner::FabricOwnerSender::change_live_relay(
                    &io.fabric_owners,
                    LiveRelayChange::Demand(route, update),
                );
            }
        }
    }

    pub(in crate::control::controller) fn into_refresh(
        self,
        demand: Demand,
    ) -> Option<MediaRepairLookup> {
        let Source::Shard(parent) = self.path else {
            return None;
        };
        crate::link::routing::repair::supports_media_refresh(self.parent.window.profile())
            .then_some(MediaRepairLookup {
                parent: *parent,
                position: demand.position,
            })
    }
}

#[derive(Default)]
pub(in super::super) struct RepairRequests {
    pending: Vec<Request>,
    // A request key is burned until its live label is retired. Repair timeout
    // is not permission to reopen the same request with another repair SSRC.
    seen: BTreeMap<RequestKey, BindingCutoff>,
}

struct Request {
    demand: Demand,
    parent: ParentSend,
    expires: Instant,
    locating: Receipt,
    located: Option<Packet>,
    ready: Option<Ready>,
}

impl RepairRequests {
    pub(in super::super) fn demand(
        &mut self,
        demand: Demand,
        grant: Grant,
        now: Instant,
        locate: impl FnOnce(Source) -> Option<Receipt>,
    ) {
        let key = (demand.live, demand.branch, demand.request);
        if self.pending.len() >= MAX_PENDING
            || self.seen.len() >= MAX_REQUESTS
            || self.seen.contains_key(&key)
            || !grant.parent.cutoff.is_live()
            || !demand.matches_parent(grant.parent.window)
        {
            return;
        }
        let Some(limit) = now.checked_add(MAX_REPAIR_LIFETIME) else {
            return;
        };
        let expires = limit.min(grant.expires);
        if expires <= now {
            return;
        }
        let Some(locating) = locate(grant.path) else {
            return;
        };
        self.seen.insert(key, grant.parent.cutoff.clone());
        self.pending.push(Request {
            demand,
            parent: grant.parent,
            expires,
            locating,
            located: None,
            ready: None,
        });
    }

    pub(in super::super) fn ready(&mut self, bytes: &[u8], demand: Demand, now: Instant) {
        let Some(request) = self.pending.iter_mut().find(|request| {
            request.demand == demand && now < request.expires && request.parent.cutoff.is_live()
        }) else {
            return;
        };
        if request.ready.is_none() {
            request.ready = Ready::decode(bytes, request.parent.window);
        }
    }

    pub(in super::super) fn flush(
        &mut self,
        now: Instant,
        mut handoff: impl FnMut(ParentSend, Ready, Packet),
    ) {
        self.seen.retain(|_, cutoff| cutoff.is_live());
        self.pending.retain_mut(|request| {
            if now >= request.expires || !request.parent.cutoff.is_live() {
                return false;
            }
            if request.located.is_none() {
                match request.locating.try_recv(request.demand.position) {
                    Ok(Some(mut located)) => {
                        located.limit(request.expires);
                        request.located = Some(located);
                    }
                    Err(oneshot::error::TryRecvError::Empty) => return true,
                    _ => return false,
                }
            }
            if request
                .located
                .as_ref()
                .is_some_and(|located| now >= located.expires())
            {
                return false;
            }
            if let Some(ready) = request.ready
                && let Some(located) = request.located.take()
            {
                handoff(request.parent.clone(), ready, located);
                return false;
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{ConnectionId, TrackKind},
        link::routing::{
            CompiledPublisherSend,
            relay::{MediaRepairLookup, PeerRepairLookup},
        },
        route::RoutePartition,
        route::publication::PublisherAnchor,
    };
    use pulsebeam_core::fabric::{Profile, wan::Window};
    use pulsebeam_fabric::{media::fanout::Emission, wan::relay::LiveNextHop};
    use pulsebeam_link::NodeRouteKey;
    use pulsebeam_runtime::time::Duration;

    #[test]
    fn media_ready_requires_a_live_single_use_demand_even_after_timeout() {
        let now = Instant::now();
        let expires = now + Duration::from_secs(5);
        let demand = Demand {
            live: NonZeroU32::MIN,
            source: NonZeroU64::MIN,
            branch: NonZeroU64::MIN,
            request: NonZeroU64::MIN,
            position: 0x18001,
        };
        let live = Window::new(Profile::H264, 0x18000, 0, demand.live, 0).unwrap();
        let (_fixture, peer, tx) = crate::link::wan_host::SendFixture::new(live, expires);
        let cutoff = tx.cutoff();
        let repair = live
            .repair_window(demand.position, NonZeroU32::new(2).unwrap())
            .unwrap();
        let connection = ConnectionId::from_bytes([7; 16]);
        let grant = || Grant {
            path: Source::Shard(Box::new(MediaRepairParent::Publisher(
                CompiledPublisherSend {
                    publisher: PublisherAnchor {
                        publication: connection.fixture_publication(TrackKind::Video, "camera"),
                        connection,
                        incarnation: demand.source,
                        emission: Emission::new(Profile::H264, &[]).unwrap(),
                    },
                    shard: RoutePartition::new(0),
                    next: LiveNextHop {
                        peer,
                        key: NodeRouteKey::from_bytes(demand.live.get().to_be_bytes()),
                    },
                    tx: tx.clone(),
                },
            ))),
            parent: ParentSend {
                cutoff: cutoff.clone(),
                window: live,
            },
            expires,
        };
        let mut book = RepairRequests::default();
        let wire = |demand| {
            Ready {
                demand,
                window: repair,
            }
            .encode(live)
            .unwrap()
        };
        let ready = wire(demand);
        book.ready(&ready, demand, now);
        let mut located = None;
        book.demand(demand, grant(), now, |source| {
            let Source::Shard(parent) = source else {
                panic!("expected shard")
            };
            let (result, receipt) = oneshot::channel();
            located = Some((
                result,
                LocatedRepair {
                    lookup: Box::new(PeerRepairLookup::Media(MediaRepairLookup {
                        parent: *parent,
                        position: demand.position,
                    })),
                    sequence: demand.position,
                    expires,
                },
            ));
            Some(Receipt::Shard(receipt))
        });
        let (result, packet) = located.unwrap();
        result.send(Some(packet)).unwrap();
        book.flush(now, |_, _, _| {
            panic!("unsolicited Ready must not be retained")
        });
        let changed = Demand {
            position: demand.position + 1,
            ..demand
        };
        book.demand(changed, grant(), now, |_| {
            panic!("one request cannot change position")
        });
        book.ready(&wire(changed), changed, now);
        book.flush(now, |_, _, _| panic!("changed position cannot send"));
        book.ready(&ready, demand, now);
        let mut sent = 0;
        book.flush(now, |parent, confirmed, located| {
            assert_eq!(parent.cutoff.id(), cutoff.id());
            assert_eq!(confirmed.demand, demand);
            assert_eq!(located.expires(), now + MAX_REPAIR_LIFETIME);
            sent += 1;
        });
        assert_eq!(sent, 1);
        let later = now + MAX_REPAIR_LIFETIME;
        book.ready(&ready, demand, later);
        book.demand(demand, grant(), later, |_| {
            panic!("expiry does not reopen a spent request")
        });
        book.flush(later, |_, _, _| panic!("one request cannot send twice"));
        cutoff.fence();
        let fresh = Demand {
            request: NonZeroU64::new(2).unwrap(),
            ..demand
        };
        book.demand(fresh, grant(), later, |_| {
            panic!("retired parent cannot locate a packet")
        });
    }
}
