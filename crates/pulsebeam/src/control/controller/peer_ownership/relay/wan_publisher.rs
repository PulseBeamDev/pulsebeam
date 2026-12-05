use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU32, NonZeroU64},
    task::Poll,
};

use pulsebeam_fabric::media::expectation::Path;
use pulsebeam_link::{BindingCutoff, NetworkId, NodeRouteKey};
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::{
    cluster::mesh::Member,
    control::{
        controller::{
            ControllerActor,
            ownership::{ClaimRank, receipt::Authority},
            peer_ownership::fabric_data,
        },
        link::Links,
    },
    fabric_node::fabric_owner::FabricOwnerSender,
    link::{
        routing::{
            CompiledPublisherSend, PublisherExpectation, PublisherObservation, PublisherSendChange,
            relay::{PeerRepairLookup, RepairLookup},
        },
        wan_host::{MAX_EPOCH_WINDOWS, ParentSend, PendingTx},
    },
    route::RoutePartition,
};
use pulsebeam_fabric::wan::relay::LiveNextHop;

use super::{fabric::WanLiveRouteAck, wan_source::WanSourceWindow};

#[derive(Default)]
pub(in crate::control) struct PublisherSends {
    entries: BTreeMap<NonZeroU32, Entry>,
    used: BTreeSet<NonZeroU32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::control::controller) struct RegionalGrant {
    pub claim: ClaimRank,
    pub downstream: Member,
    pub stream: NonZeroU64,
}

#[derive(Clone, Copy)]
pub(in crate::control::controller) struct SendPermit {
    pub source: WanSourceWindow,
    pub ack: WanLiveRouteAck,
    pub protected_wire_bps: Option<NonZeroU64>,
    pub regional: Option<RegionalGrant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::control::controller) enum Admission {
    Ready,
    RetainInstalled,
}

#[derive(Clone, Copy)]
struct Permit {
    send: SendPermit,
    shard: RoutePartition,
}

impl Permit {
    fn same_route(self, other: Self) -> bool {
        self.shard == other.shard
            && self.send.ack == other.send.ack
            && self.send.protected_wire_bps == other.send.protected_wire_bps
            && self.send.source.same_window(other.send.source)
    }
}

struct Entry {
    permit: Permit,
    expires: Instant,
    cutoff: BindingCutoff,
    phase: Phase,
}

enum Phase {
    Host(PendingTx),
    Prepared(CompiledPublisherSend),
    Installing {
        route: CompiledPublisherSend,
        receipt: oneshot::Receiver<bool>,
    },
    Installed(CompiledPublisherSend),
}

impl PublisherSends {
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
        use crate::link::routing::relay::MediaRepairParent;
        let entry = self.entries.get(&label)?;
        let Phase::Installed(route) = &entry.phase else {
            return None;
        };
        let window = entry.permit.send.ack.window;
        if entry.permit.send.protected_wire_bps.is_some()
            || route.next.peer != peer
            || route.publisher.incarnation != incarnation
            || window.profile() == pulsebeam_core::fabric::Profile::Data
            || now >= entry.expires
            || !entry.cutoff.is_live()
            || !route.tx.is_live()
        {
            return None;
        }
        Some(Grant {
            path: Source::Shard(Box::new(MediaRepairParent::Publisher(route.clone()))),
            parent: ParentSend {
                cutoff: entry.cutoff.clone(),
                window,
            },
            expires: entry.expires,
        })
    }

    fn active_data_binding(
        &self,
        peer: NetworkId,
        scope: fabric_data::Scope,
        now: Instant,
    ) -> Option<(&Entry, &CompiledPublisherSend)> {
        let label = NonZeroU32::new(u32::from_be_bytes(scope.key.to_bytes()))?;
        let entry = self.entries.get(&label)?;
        let Phase::Installed(route) = &entry.phase else {
            return None;
        };
        (now < entry.expires
            && entry.cutoff.is_live()
            && route.next.peer == peer
            && route.publisher.incarnation == scope.source
            && route.publisher.emission.profile() == pulsebeam_core::fabric::Profile::Data)
            .then_some((entry, route))
    }

    pub(in crate::control) fn repair_lookup(
        &self,
        peer: NetworkId,
        frame: fabric_data::RepairFrame,
        now: Instant,
    ) -> Option<PeerRepairLookup> {
        let (_, route) = self.active_data_binding(peer, frame.scope, now)?;
        matches!(frame.action, fabric_data::RepairAction::Lookup).then(|| {
            PeerRepairLookup::Publisher(RepairLookup {
                route: route.clone(),
                branch: frame.branch,
                request: frame.request,
            })
        })
    }

    pub(in crate::control) fn repair_parent(
        &self,
        peer: NetworkId,
        scope: fabric_data::Scope,
        now: Instant,
    ) -> Option<(&CompiledPublisherSend, ParentSend)> {
        let (entry, route) = self.active_data_binding(peer, scope, now)?;
        Some((
            route,
            ParentSend {
                cutoff: entry.cutoff.clone(),
                window: entry.permit.send.ack.window,
            },
        ))
    }

    pub(in crate::control) fn allows_data_expectation(
        &self,
        notice: &PublisherExpectation,
        now: Instant,
    ) -> bool {
        now < notice.expires && self.matches_active_data_route(&notice.route, now)
    }

    pub(in crate::control) fn data_observation(
        &self,
        peer: NetworkId,
        frame: fabric_data::Frame,
        now: Instant,
    ) -> Option<PublisherObservation> {
        let fabric_data::Action::Observed(outcome) = frame.action else {
            return None;
        };
        let (entry, route) = self.active_data_binding(peer, frame.scope, now)?;
        let expires = entry.expires.min(route.tx.expires());
        (now < expires && route.tx.is_live()).then(|| PublisherObservation {
            route: route.clone(),
            unit: frame.unit,
            outcome,
            expires,
        })
    }

    pub(in crate::control) fn allows_data_observation(
        &self,
        observation: &PublisherObservation,
        now: Instant,
    ) -> bool {
        let route = &observation.route;
        now < observation.expires
            && route.tx.is_live()
            && now < route.tx.expires()
            && self.matches_active_data_route(route, now)
    }

    fn matches_active_data_route(&self, route: &CompiledPublisherSend, now: Instant) -> bool {
        self.active_data_binding(
            route.next.peer,
            fabric_data::Scope {
                key: route.next.key,
                source: route.publisher.incarnation,
            },
            now,
        )
        .is_some_and(|(_, installed)| installed.matches(route))
    }

    pub(in crate::control) fn step(
        &mut self,
        actor: &mut ControllerActor<'_>,
        peer: NetworkId,
        sources: &[WanSourceWindow],
        remote: Option<(Instant, &[WanLiveRouteAck])>,
        now: Instant,
    ) {
        let (expires, acknowledged) = remote
            .filter(|(expires, _)| now < *expires)
            .filter(|_| {
                actor
                    .network
                    .receipt_trust
                    .as_ref()
                    .is_some_and(Authority::ready)
            })
            .unwrap_or((now, &[]));
        self.reconcile(
            actor,
            peer,
            acknowledged.iter().filter_map(|&ack| {
                let &source = sources.iter().find(|source| source.matches_ack(ack))?;
                Some((
                    SendPermit {
                        source,
                        ack,
                        protected_wire_bps: None,
                        regional: None,
                    },
                    expires,
                ))
            }),
            now,
            Admission::Ready,
        );
    }

    pub(in crate::control) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(in crate::control::controller) fn reconcile(
        &mut self,
        actor: &mut ControllerActor<'_>,
        peer: NetworkId,
        permits: impl IntoIterator<Item = (SendPermit, Instant)>,
        now: Instant,
        admission: Admission,
    ) {
        let mut desired = BTreeMap::new();
        for (send, expires) in permits {
            let SendPermit { source, ack, .. } = send;
            if now >= expires || !source.matches_ack(ack) {
                continue;
            }
            let Some((shard, publisher)) = actor.lifecycle.network_publisher_anchor(
                source.room,
                source.publisher.publication,
                &actor.core.registry,
            ) else {
                continue;
            };
            if publisher == source.publisher {
                desired.insert(ack.window.ssrc(), (Permit { send, shard }, expires));
            }
        }
        let links = &mut actor.peer.links;
        let owners = &actor.peer.fabric_owners;
        self.entries.retain(|ssrc, entry| {
            let retained = desired.remove(ssrc).is_some_and(|(permit, expires)| {
                if !permit.same_route(entry.permit)
                    || now >= expires.min(entry.expires)
                    || !entry.cutoff.is_live()
                {
                    return false;
                }
                match admission {
                    Admission::Ready => {
                        if !entry.advance(owners, peer) || !entry.renew(now, expires) {
                            return false;
                        }
                        entry.permit = permit;
                        true
                    }
                    Admission::RetainInstalled => {
                        entry.retain_installed(peer, permit, now, expires)
                    }
                }
            });
            if !retained {
                entry.retire(links.as_mut(), owners);
            }
            retained
        });
        if admission == Admission::RetainInstalled {
            return;
        }
        let Some(links) = links else {
            return;
        };
        for (ssrc, (permit, expires)) in desired {
            if self.used.len() >= MAX_EPOCH_WINDOWS {
                break;
            }
            if self.used.contains(&ssrc) {
                continue;
            }
            let SendPermit {
                source,
                ack,
                protected_wire_bps,
                ..
            } = permit.send;
            if let Ok((cutoff, pending)) = links.stage_wan_publisher_transport(
                peer,
                source,
                ack,
                expires,
                now,
                protected_wire_bps,
            ) {
                self.used.insert(ssrc);
                self.entries.insert(
                    ssrc,
                    Entry {
                        permit,
                        expires,
                        cutoff,
                        phase: Phase::Host(pending),
                    },
                );
            }
        }
    }
}

#[cfg(test)]
impl PublisherSends {
    pub(in crate::control::controller) fn insert_test_route(
        &mut self,
        peer: NetworkId,
        send: SendPermit,
        expires: Instant,
        tx: crate::link::wan_host::WanTx,
        installing: bool,
    ) -> Option<oneshot::Sender<bool>> {
        let shard = RoutePartition::new(0);
        let window = send.ack.window;
        let cutoff = tx.cutoff();
        let route = CompiledPublisherSend {
            publisher: send.source.publisher,
            shard,
            next: LiveNextHop {
                peer,
                key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
            },
            tx,
        };
        let (phase, installed) = if installing {
            let (sender, receipt) = oneshot::channel();
            (Phase::Installing { route, receipt }, Some(sender))
        } else {
            (Phase::Installed(route), None)
        };
        assert!(self.used.insert(window.ssrc()));
        assert!(
            self.entries
                .insert(
                    window.ssrc(),
                    Entry {
                        permit: Permit { send, shard },
                        expires,
                        cutoff,
                        phase,
                    }
                )
                .is_none()
        );
        installed
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.cutoff.fence();
    }
}

impl Entry {
    fn retain_installed(
        &mut self,
        peer: NetworkId,
        permit: Permit,
        now: Instant,
        expires: Instant,
    ) -> bool {
        let Phase::Installed(route) = &self.phase else {
            return false;
        };
        if permit.send.regional.is_none()
            || permit.send.regional != self.permit.send.regional
            || route.next.peer != peer
            || !route.tx.is_live()
        {
            return false;
        }
        let current = route.tx.expires();
        let limit = expires.min(self.expires).min(current);
        if now >= limit || (limit < current && !route.tx.renew(now, limit)) {
            return false;
        }
        self.expires = limit;
        true
    }

    fn renew(&mut self, now: Instant, expires: Instant) -> bool {
        match &self.phase {
            Phase::Host(_) => return expires >= self.expires,
            Phase::Prepared(route) | Phase::Installing { route, .. } | Phase::Installed(route) => {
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
                Poll::Ready(Some(tx)) => Phase::Prepared(CompiledPublisherSend {
                    publisher: self.permit.send.source.publisher,
                    shard: self.permit.shard,
                    next: LiveNextHop {
                        peer,
                        key: NodeRouteKey::from_bytes(
                            self.permit.send.ack.window.ssrc().get().to_be_bytes(),
                        ),
                    },
                    tx,
                }),
            };
        }
        match &mut self.phase {
            Phase::Host(_) | Phase::Installed(_) => true,
            Phase::Prepared(route) => match FabricOwnerSender::change_publisher_send(
                owners,
                PublisherSendChange::Install {
                    route: route.clone(),
                    lifetime: self.cutoff.clone(),
                },
            ) {
                Ok(receipt) => {
                    self.phase = Phase::Installing {
                        route: route.clone(),
                        receipt,
                    };
                    true
                }
                Err(pulsebeam_queue::TrySendError::Full(())) => true,
                Err(pulsebeam_queue::TrySendError::Closed(())) => false,
            },
            Phase::Installing { route, receipt } => match receipt.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => true,
                Ok(true) => {
                    self.phase = Phase::Installed(route.clone());
                    true
                }
                _ => false,
            },
        }
    }

    fn retire(&self, links: Option<&mut Links>, owners: &[FabricOwnerSender]) {
        self.cutoff.fence();
        if let Some(links) = links {
            links.retire_wan_send(&self.cutoff);
        }
        if let Phase::Installed(route) | Phase::Installing { route, .. } = &self.phase {
            let _ = FabricOwnerSender::change_publisher_send(
                owners,
                PublisherSendChange::Retire(route.clone()),
            );
        }
    }
}
