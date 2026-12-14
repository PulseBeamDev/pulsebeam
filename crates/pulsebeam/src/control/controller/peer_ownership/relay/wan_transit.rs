use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    task::Poll,
    time::Duration,
};

use pulsebeam_link::{BindingCutoff, NetworkId};
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::{
    control::controller::{
        ControllerActor,
        ownership::{observations::EndpointFact, receipt::Authority},
    },
    entity::EndpointKey,
    link::wan_host::{MAX_EPOCH_WINDOWS, PendingTx, WanTx},
    route::fabric::LiveNetworkChild,
};

use super::{fabric::WanLiveRouteAck, wan_source::WanSourceWindow};

pub(in crate::control) const SHARD: crate::id::ShardId = crate::id::ShardId::new(0);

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
            && self.source.lineage == other.source.lineage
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

#[derive(Default)]
pub(in crate::control) struct Sends {
    entries: BTreeMap<NonZeroU32, Entry>,
    used: BTreeSet<NonZeroU32>,
}

struct Entry {
    peer: NetworkId,
    input: LiveNetworkChild,
    ack: WanLiveRouteAck,
    expires: Instant,
    cutoff: BindingCutoff,
    phase: Phase,
    next_path_announcement: Instant,
}

enum Phase {
    Host(PendingTx, crate::fabric::Source),
    Installing(WanTx, oneshot::Receiver<bool>),
    Active(WanTx),
}

impl Sends {
    pub(in crate::control) fn retired(&self, label: NonZeroU32) -> bool {
        self.used.contains(&label) && !self.entries.contains_key(&label)
    }

    pub(in crate::control::controller) fn poll_path_input(
        &mut self,
        ack: WanLiveRouteAck,
        now: Instant,
        interval: Duration,
    ) -> Option<(LiveNetworkChild, Instant)> {
        let entry = self.entries.get_mut(&ack.window.ssrc())?;
        let Phase::Active(tx) = &entry.phase else {
            return None;
        };
        if entry.ack != ack
            || now < entry.next_path_announcement
            || now >= entry.expires
            || !tx.is_live()
        {
            return None;
        }
        entry.next_path_announcement = now.checked_add(interval)?;
        Some((entry.input, entry.expires.min(entry.next_path_announcement)))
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
        use super::super::media_repair::Grant;
        use crate::link::wan_host::ParentSend;
        let entry = self.entries.get(&label)?;
        let Phase::Active(tx) = &entry.phase else {
            return None;
        };
        let window = entry.ack.window;
        if entry.peer != peer
            || entry.input.incarnation != incarnation
            || window.profile() == pulsebeam_core::fabric::Profile::Data
            || now >= entry.expires
            || !tx.is_live()
        {
            return None;
        }
        Some(Grant {
            output: Some(tx.clone()),
            parent: ParentSend {
                cutoff: entry.cutoff.clone(),
                window,
            },
            expires: entry.expires,
        })
    }

    pub(in crate::control) fn step(
        &mut self,
        actor: &mut ControllerActor,
        peer: NetworkId,
        exports: &[Export],
        advertised: &[WanSourceWindow],
        remote: Option<(Instant, &[WanLiveRouteAck])>,
        now: Instant,
    ) {
        let mut desired = BTreeMap::new();
        if let Some((deadline, acks)) = remote.filter(|(deadline, _)| now < *deadline)
            && actor.receipt_trust.as_ref().is_some_and(Authority::ready)
        {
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
        self.reconcile(actor, peer, desired, now, false);
    }

    pub(in crate::control) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(in crate::control) fn reconcile(
        &mut self,
        actor: &mut ControllerActor,
        peer: NetworkId,
        mut desired: BTreeMap<NonZeroU32, (LiveNetworkChild, WanLiveRouteAck, Instant)>,
        now: Instant,
        routed: bool,
    ) {
        self.entries.retain(|ssrc, entry| {
            let keep = desired.remove(ssrc).is_some_and(|(input, ack, expires)| {
                entry.input == input
                    && entry.ack == ack
                    && now < entry.expires.min(expires)
                    && entry.cutoff.is_live()
                    && entry.peer == peer
                    && entry.advance()
                    && (!routed || entry.renew(now, expires))
            });
            if !keep {
                entry.retire(actor);
            }
            keep
        });
        let Some(links) = &mut actor.links else {
            return;
        };
        for (ssrc, (input, ack, expires)) in desired {
            if self.used.len() >= MAX_EPOCH_WINDOWS {
                break;
            }
            if now >= expires || self.used.contains(&ssrc) {
                continue;
            }
            if let Ok((cutoff, pending, source)) =
                links.stage_wan_relay_transport(peer, input, ack, expires, routed, now)
            {
                self.used.insert(ssrc);
                self.entries.insert(
                    ssrc,
                    Entry {
                        peer,
                        input,
                        ack,
                        expires,
                        cutoff,
                        phase: Phase::Host(pending, source),
                        next_path_announcement: now,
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
            Phase::Host(..) => return expires >= self.expires,
            Phase::Installing(tx, _) | Phase::Active(tx) => {
                if !tx.renew(now, expires) {
                    return false;
                }
            }
        }
        self.expires = expires;
        true
    }

    fn advance(&mut self) -> bool {
        match &mut self.phase {
            Phase::Host(pending, source) => match pending.poll() {
                Poll::Pending => true,
                Poll::Ready(None) => false,
                Poll::Ready(Some(tx)) => {
                    let (result, receipt) = oneshot::channel();
                    source.export(tx.clone(), result);
                    self.phase = Phase::Installing(tx, receipt);
                    true
                }
            },
            Phase::Installing(tx, receipt) => match receipt.try_recv() {
                Ok(true) if tx.is_live() => {
                    #[cfg(feature = "sim")]
                    if self.ack.window.profile() == pulsebeam_core::fabric::Profile::Opaque {
                        crate::sim_metrics::record_wan_data_send(
                            self.ack.publication.to_string(),
                            crate::sim_metrics::WanDataWriter::Relay,
                            self.cutoff.clone(),
                        );
                    }
                    self.phase = Phase::Active(tx.clone());
                    true
                }
                Err(oneshot::error::TryRecvError::Empty) => true,
                _ => false,
            },
            Phase::Active(tx) => tx.is_live(),
        }
    }

    fn retire(&self, actor: &mut ControllerActor) {
        self.cutoff.fence();
        if let Some(links) = &mut actor.links {
            links.retire_wan_send(&self.cutoff);
        }
    }
}
