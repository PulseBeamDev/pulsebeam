use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    task::Poll,
};

use pulsebeam_link::{BindingCutoff, NetworkId, NodeRouteKey};
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::{
    control::{controller::ownership::observations::EndpointFact, link::Links},
    entity::EndpointKey,
    fabric_node::fabric_owner::FabricOwnerSender,
    link::{
        routing::{CompiledLiveRelay, LiveNetworkChild, LiveRelayChange},
        wan_host::{MAX_EPOCH_WINDOWS, PendingTx},
    },
};
use pulsebeam_fabric::wan::relay::LiveNextHop;

use super::{fabric::WanLiveRouteAck, wan_source::WanSourceWindow};

pub(in crate::control) const SHARD: crate::route::RoutePartition =
    crate::route::RoutePartition::new(0);

pub(in crate::control) struct Advertisement {
    pub(in crate::control) source: WanSourceWindow,
    pub(in crate::control) endpoint: (EndpointKey, EndpointFact),
    pub(in crate::control) upstream: NetworkId,
    pub(in crate::control) upstream_cut: Option<std::num::NonZeroU64>,
    pub(in crate::control) expires: Instant,
}

impl Advertisement {
    pub(in crate::control) fn same_source(&self, other: &Self) -> bool {
        self.source.same_window(other.source)
            && self.source.origin == other.source.origin
            && self.endpoint == other.endpoint
            && self.upstream == other.upstream
            && self.upstream_cut == other.upstream_cut
    }
}

pub(in crate::control) struct Export {
    pub(in crate::control) source: WanSourceWindow,
    pub(in crate::control) input: LiveNetworkChild,
    pub(in crate::control) expires: Instant,
}

pub(in crate::control) type Desired =
    BTreeMap<NonZeroU32, (LiveNetworkChild, WanLiveRouteAck, Instant)>;

pub(in crate::control) fn acknowledged_relays(
    exports: &[Export],
    advertised: &[WanSourceWindow],
    remote: Option<(Instant, &[WanLiveRouteAck])>,
    now: Instant,
) -> Desired {
    let mut desired = BTreeMap::new();
    if let Some((deadline, acks)) = remote.filter(|(deadline, _)| now < *deadline) {
        for &ack in acks {
            if let Some(export) = exports.iter().find(|export| {
                now < export.expires
                    && export.source.matches_ack(ack)
                    && advertised
                        .iter()
                        .any(|source| source.same_window(export.source))
            }) {
                desired.insert(
                    ack.window.ssrc(),
                    (export.input, ack, deadline.min(export.expires)),
                );
            }
        }
    }
    desired
}

#[derive(Default)]
pub(in crate::control) struct Sends {
    entries: BTreeMap<NonZeroU32, Entry>,
    used: BTreeSet<NonZeroU32>,
}

struct Entry {
    input: LiveNetworkChild,
    ack: WanLiveRouteAck,
    expires: Instant,
    cutoff: BindingCutoff,
    phase: Phase,
}

enum Phase {
    Host(PendingTx),
    Prepared(CompiledLiveRelay),
    Shard(CompiledLiveRelay, oneshot::Receiver<bool>),
    Active(CompiledLiveRelay),
}

impl Sends {
    pub(in crate::control) fn retired(&self, label: NonZeroU32) -> bool {
        self.used.contains(&label) && !self.entries.contains_key(&label)
    }

    pub(in crate::control::controller) fn media_repair_grant(
        &self,
        peer: NetworkId,
        demand: super::super::media_repair::Demand,
        now: Instant,
    ) -> Option<super::super::media_repair::Grant> {
        let grant = self.live_media_grant(peer, demand.live, demand.source, now)?;
        demand.matches_parent(grant.parent.window).then_some(grant)
    }

    pub(in crate::control::controller) fn live_media_grant(
        &self,
        peer: NetworkId,
        label: NonZeroU32,
        incarnation: std::num::NonZeroU64,
        now: Instant,
    ) -> Option<super::super::media_repair::Grant> {
        use super::super::media_repair::{Grant, Source};
        use crate::link::{routing::relay::MediaRepairParent, wan_host::ParentSend};
        let entry = self.entries.get(&label)?;
        let Phase::Active(route) = &entry.phase else {
            return None;
        };
        let window = entry.ack.window;
        if route.next.peer != peer
            || route.input.incarnation != incarnation
            || window.profile() == pulsebeam_core::fabric::Profile::Data
            || now >= entry.expires
            || !entry.cutoff.is_live()
            || !route.tx.is_live()
        {
            return None;
        }
        Some(Grant {
            path: Source::Shard(Box::new(MediaRepairParent::Relay(route.clone()))),
            parent: ParentSend {
                cutoff: entry.cutoff.clone(),
                window,
            },
            expires: entry.expires,
        })
    }

    pub(in crate::control) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(in crate::control) fn reconcile(
        &mut self,
        links: &mut Links,
        owners: &[FabricOwnerSender],
        peer: NetworkId,
        mut desired: Desired,
        now: Instant,
        routed: bool,
    ) {
        self.entries.retain(|ssrc, entry| {
            let keep = desired.remove(ssrc).is_some_and(|(input, ack, expires)| {
                entry.input == input
                    && entry.ack == ack
                    && now < entry.expires.min(expires)
                    && entry.cutoff.is_live()
                    && entry.advance(owners, peer)
                    && (!routed || entry.renew(now, expires))
            });
            if !keep {
                entry.retire(links, owners);
            }
            keep
        });
        for (ssrc, (input, ack, expires)) in desired {
            if self.used.len() >= MAX_EPOCH_WINDOWS {
                break;
            }
            if now >= expires || self.used.contains(&ssrc) {
                continue;
            }
            if let Ok((cutoff, pending)) =
                links.stage_wan_relay_transport(peer, input, ack, expires, routed, now)
            {
                self.used.insert(ssrc);
                self.entries.insert(
                    ssrc,
                    Entry {
                        input,
                        ack,
                        expires,
                        cutoff,
                        phase: Phase::Host(pending),
                    },
                );
            }
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.cutoff.fence();
    }
}

impl Entry {
    fn renew(&mut self, now: Instant, expires: Instant) -> bool {
        match &self.phase {
            Phase::Host(_) => return expires >= self.expires,
            Phase::Prepared(route) | Phase::Shard(route, _) | Phase::Active(route) => {
                if !route.tx.renew(now, expires) {
                    return false;
                }
            }
        }
        self.expires = expires;
        true
    }

    fn advance(&mut self, owners: &[FabricOwnerSender], peer: NetworkId) -> bool {
        if let Phase::Host(pending) = &mut self.phase {
            self.phase = match pending.poll() {
                Poll::Pending => return true,
                Poll::Ready(None) => return false,
                Poll::Ready(Some(tx)) => Phase::Prepared(CompiledLiveRelay {
                    input: self.input,
                    next: LiveNextHop {
                        peer,
                        key: NodeRouteKey::from_bytes(self.ack.window.ssrc().get().to_be_bytes()),
                    },
                    tx,
                }),
            };
        }
        match &mut self.phase {
            Phase::Host(_) | Phase::Active(_) => true,
            Phase::Prepared(route) => match FabricOwnerSender::change_live_relay(
                owners,
                LiveRelayChange::Install(route.clone()),
            ) {
                Ok(receipt) => {
                    self.phase = Phase::Shard(route.clone(), receipt);
                    true
                }
                Err(pulsebeam_queue::TrySendError::Full(())) => true,
                Err(pulsebeam_queue::TrySendError::Closed(())) => false,
            },
            Phase::Shard(route, receipt) => match receipt.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => true,
                Ok(true) => {
                    self.phase = Phase::Active(route.clone());
                    true
                }
                _ => false,
            },
        }
    }

    fn retire(&self, links: &mut Links, owners: &[FabricOwnerSender]) {
        self.cutoff.fence();
        links.retire_wan_send(&self.cutoff);
        if let Phase::Shard(route, _) | Phase::Active(route) = &self.phase {
            let _ = FabricOwnerSender::change_live_relay(
                owners,
                LiveRelayChange::Retire(route.clone()),
            );
        }
    }
}
