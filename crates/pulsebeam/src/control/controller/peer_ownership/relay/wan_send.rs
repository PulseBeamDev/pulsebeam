//! An association consumes an outgoing label once, whether its publication
//! originated here or arrived over another Link.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU32, NonZeroU64},
    task::Poll,
    time::Duration,
};

use pulsebeam_link::{BindingCutoff, NetworkId};
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::{
    cluster::mesh::Member,
    control::{
        controller::{
            ControllerActor,
            ownership::{ClaimRank, receipt::Authority},
        },
        link::wan::PublisherSendSpec,
    },
    id::ShardId,
    link::wan_host::{MAX_EPOCH_WINDOWS, PendingTx, SendPolicy, WanTx},
    route::fabric::LiveInput,
    shard_update::PublisherAnchor,
};

use super::{fabric::WanLiveRouteAck, wan_source::WanSourceWindow, wan_transit::Export};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::control::controller) struct RegionalGrant {
    pub claim: ClaimRank,
    pub downstream: Member,
    pub stream: NonZeroU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parent {
    Publisher {
        shard: ShardId,
        publisher: PublisherAnchor,
        protected_wire_bps: Option<NonZeroU64>,
        regional: Option<RegionalGrant>,
    },
    Transit {
        input: LiveInput,
        stream: Option<NonZeroU64>,
        protected_wire_bps: Option<NonZeroU64>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Route {
    ack: WanLiveRouteAck,
    parent: Parent,
}

#[derive(Clone, Copy)]
pub(in crate::control::controller) struct SendPermit<'a> {
    pub source: &'a WanSourceWindow,
    pub ack: WanLiveRouteAck,
    pub protected_wire_bps: Option<NonZeroU64>,
    pub regional: Option<RegionalGrant>,
}

impl SendPermit<'_> {
    fn route(self, shard: ShardId) -> Route {
        Route {
            ack: self.ack,
            parent: Parent::Publisher {
                shard,
                publisher: self.source.publisher,
                protected_wire_bps: self.protected_wire_bps,
                regional: self.regional,
            },
        }
    }
}

enum Candidate<'a> {
    Publisher(SendPermit<'a>, ShardId),
    Transit(
        LiveInput,
        WanLiveRouteAck,
        Option<NonZeroU64>,
        Option<NonZeroU64>,
    ),
}

impl Candidate<'_> {
    fn route(&self) -> Route {
        match *self {
            Self::Publisher(send, shard) => send.route(shard),
            Self::Transit(input, ack, stream, protected_wire_bps) => Route {
                ack,
                parent: Parent::Transit {
                    input,
                    stream,
                    protected_wire_bps,
                },
            },
        }
    }
}

#[derive(Default)]
pub(in crate::control::controller) struct Plan<'a> {
    desired: BTreeMap<NonZeroU32, (Candidate<'a>, Instant)>,
}

impl<'a> Plan<'a> {
    pub(in crate::control::controller) fn publisher(
        &mut self,
        actor: &ControllerActor,
        send: SendPermit<'a>,
        expires: Instant,
    ) {
        let source = send.source;
        let Some((shard, publisher)) = actor.lifecycle.network_publisher_anchor(
            source.room,
            source.publisher.publication,
            &actor.core.registry,
        ) else {
            return;
        };
        if publisher != source.publisher || !source.matches_ack(send.ack) {
            return;
        }
        let ordered = matches!(actor.lifecycle.source_exact(source.room, publisher.publication),
            Some(crate::track::Track::Data(data)) if data.facts.topic_delivery == Some(pulsebeam_proto::state::DataDelivery::Ordered as i32));
        if send.ack.rtx.is_some() == ordered {
            self.desired.insert(
                send.ack.window.ssrc(),
                (Candidate::Publisher(send, shard), expires),
            );
        }
    }

    pub(in crate::control::controller) fn transit(
        &mut self,
        input: LiveInput,
        ack: WanLiveRouteAck,
        stream: Option<NonZeroU64>,
        protected_wire_bps: Option<NonZeroU64>,
        expires: Instant,
    ) {
        self.desired.insert(
            ack.window.ssrc(),
            (
                Candidate::Transit(input, ack, stream, protected_wire_bps),
                expires,
            ),
        );
    }
}

#[derive(Default)]
pub(in crate::control::controller) struct Sends {
    entries: BTreeMap<NonZeroU32, Entry>,
    used: BTreeSet<NonZeroU32>,
}

struct Entry {
    peer: NetworkId,
    route: Route,
    cutoff: BindingCutoff,
    phase: Phase,
    next_path_announcement: Instant,
}

enum Phase {
    Host(PendingTx, Instant, Option<crate::fabric::Source>),
    Installing(WanTx, oneshot::Receiver<bool>),
    Installed(WanTx),
}

impl Sends {
    pub(in crate::control::controller) fn has_entries(&self) -> bool {
        !self.entries.is_empty()
    }

    pub(in crate::control::controller) fn retired(&self, label: NonZeroU32) -> bool {
        self.used.contains(&label) && !self.entries.contains_key(&label)
    }

    pub(in crate::control::controller) fn poll_path_input(
        &mut self,
        ack: WanLiveRouteAck,
        stream: NonZeroU64,
        now: Instant,
        interval: Duration,
    ) -> Option<(LiveInput, Instant)> {
        let entry = self.entries.get_mut(&ack.window.ssrc())?;
        let Parent::Transit {
            input,
            stream: Some(installed),
            protected_wire_bps: None,
        } = entry.route.parent
        else {
            return None;
        };
        if installed != stream || entry.route.ack != ack || now < entry.next_path_announcement {
            return None;
        }
        let expires = entry.installed(now)?.expires();
        entry.next_path_announcement = now.checked_add(interval)?;
        Some((input, expires.min(entry.next_path_announcement)))
    }

    pub(in crate::control::controller) fn live_output(
        &self,
        actor: &ControllerActor,
        peer: NetworkId,
        label: NonZeroU32,
        incarnation: NonZeroU64,
        now: Instant,
    ) -> Option<&WanTx> {
        let entry = self.entries.get(&label)?;
        let ack = entry.route.ack;
        if entry.peer != peer
            || ack.incarnation != incarnation
            || ack.window.profile() == pulsebeam_core::fabric::Profile::Data
        {
            return None;
        }
        if let Parent::Publisher {
            protected_wire_bps,
            regional,
            ..
        } = entry.route.parent
            && (protected_wire_bps.is_some()
                || regional.is_some()
                    && !actor.receipt_trust.as_ref().is_some_and(Authority::ready))
        {
            return None;
        }
        entry.installed(now)
    }

    pub(in crate::control::controller) fn step(
        &mut self,
        actor: &mut ControllerActor,
        peer: NetworkId,
        exports: &[Export],
        sources: &[WanSourceWindow],
        remote: Option<(Instant, &[WanLiveRouteAck])>,
        now: Instant,
    ) {
        let mut plan = Plan::default();
        if let Some((expires, acks)) = remote.filter(|(deadline, _)| now < *deadline)
            && actor.receipt_trust.as_ref().is_some_and(Authority::ready)
        {
            for &ack in acks {
                let Some(source) = sources.iter().find(|source| source.matches_ack(ack)) else {
                    continue;
                };
                if let Some(export) = exports.iter().find(|export| {
                    now < export.expires
                        && export.source.same_window(*source)
                        && export.source.matches_ack(ack)
                }) {
                    plan.transit(export.input, ack, None, None, expires.min(export.expires));
                } else {
                    plan.publisher(
                        actor,
                        SendPermit {
                            source,
                            ack,
                            protected_wire_bps: None,
                            regional: None,
                        },
                        expires,
                    );
                }
            }
        }
        self.reconcile(actor, peer, plan, now, true);
    }

    pub(in crate::control::controller) fn reconcile(
        &mut self,
        actor: &mut ControllerActor,
        peer: NetworkId,
        mut plan: Plan<'_>,
        now: Instant,
        admit_publishers: bool,
    ) {
        self.entries.retain(|ssrc, entry| {
            let keep = plan
                .desired
                .remove(ssrc)
                .is_some_and(|(candidate, expires)| {
                    entry.peer == peer
                        && entry.route == candidate.route()
                        && entry.cutoff.is_live()
                        && now < expires
                        && entry.advance(actor, now, expires, admit_publishers)
                });
            if !keep && let Some(links) = &mut actor.links {
                links.retire_wan_send(&entry.cutoff);
            }
            keep
        });
        let Some(links) = &mut actor.links else {
            return;
        };
        for (ssrc, (candidate, expires)) in plan.desired {
            if self.used.len() >= MAX_EPOCH_WINDOWS {
                break;
            }
            if now >= expires || self.used.contains(&ssrc) {
                continue;
            }
            let route = candidate.route();
            let staged = match candidate {
                Candidate::Publisher(send, _) if admit_publishers => links
                    .stage_wan_publisher_transport(
                        peer,
                        PublisherSendSpec {
                            source: *send.source,
                            ack: send.ack,
                            expires,
                            protected_wire_bps: send.protected_wire_bps,
                        },
                        now,
                    )
                    .map(|(cutoff, pending)| (cutoff, pending, None)),
                Candidate::Publisher(..) => continue,
                Candidate::Transit(input, ack, stream, protected_wire_bps) => links
                    .stage_wan_relay_transport(
                        peer,
                        input,
                        ack,
                        expires,
                        match (stream, protected_wire_bps) {
                            (Some(_), Some(wire_bps)) => SendPolicy::Protected { wire_bps },
                            (Some(_), None) => SendPolicy::Renewable,
                            (None, None) => SendPolicy::Fixed,
                            (None, Some(_)) => continue,
                        },
                        now,
                    )
                    .map(|(cutoff, pending, source)| (cutoff, pending, Some(source))),
            };
            if let Ok((cutoff, pending, source)) = staged {
                self.used.insert(ssrc);
                self.entries.insert(
                    ssrc,
                    Entry {
                        peer,
                        route,
                        cutoff,
                        phase: Phase::Host(pending, expires, source),
                        next_path_announcement: now,
                    },
                );
            }
        }
    }

    #[cfg(test)]
    pub(in crate::control::controller) fn insert_test_route(
        &mut self,
        peer: NetworkId,
        send: SendPermit<'_>,
        tx: WanTx,
        installing: bool,
    ) -> Option<oneshot::Sender<bool>> {
        let label = send.ack.window.ssrc();
        let cutoff = tx.cutoff();
        let next_path_announcement = tx.expires();
        let (phase, result) = if installing {
            let (sender, receipt) = oneshot::channel();
            (Phase::Installing(tx, receipt), Some(sender))
        } else {
            (Phase::Installed(tx), None)
        };
        assert!(self.used.insert(label));
        assert!(
            self.entries
                .insert(
                    label,
                    Entry {
                        peer,
                        route: send.route(ShardId::new(0)),
                        cutoff,
                        phase,
                        next_path_announcement
                    }
                )
                .is_none()
        );
        result
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.cutoff.fence();
    }
}

impl Entry {
    fn installed(&self, now: Instant) -> Option<&WanTx> {
        let Phase::Installed(tx) = &self.phase else {
            return None;
        };
        (tx.is_live() && now < tx.expires()).then_some(tx)
    }

    fn advance(
        &mut self,
        actor: &mut ControllerActor,
        now: Instant,
        expires: Instant,
        admit_publishers: bool,
    ) -> bool {
        if !admit_publishers && let Parent::Publisher { regional, .. } = self.route.parent {
            let Some(tx) = self.installed(now) else {
                return false;
            };
            return regional.is_some() && (expires >= tx.expires() || tx.renew(now, expires));
        }
        match &mut self.phase {
            Phase::Host(pending, deadline, source) => {
                if now >= *deadline {
                    return false;
                }
                let tx = match pending.poll() {
                    Poll::Pending => return expires >= *deadline,
                    Poll::Ready(None) => return false,
                    Poll::Ready(Some(tx)) => tx,
                };
                let receipt = match (self.route.parent, source) {
                    (
                        Parent::Publisher {
                            shard, publisher, ..
                        },
                        None,
                    ) => {
                        let Some(receipt) =
                            actor.stage_publisher_send(shard, publisher, tx.clone())
                        else {
                            return false;
                        };
                        receipt
                    }
                    (Parent::Transit { .. }, Some(source)) => {
                        let (result, receipt) = oneshot::channel();
                        source.export(tx.clone(), result);
                        receipt
                    }
                    _ => return false,
                };
                self.phase = Phase::Installing(tx, receipt);
            }
            Phase::Installing(tx, receipt) => match receipt.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => (),
                Ok(true) if tx.is_live() => {
                    #[cfg(feature = "sim")]
                    if self.route.ack.window.profile() == pulsebeam_core::fabric::Profile::Opaque {
                        use crate::sim_metrics::{WanDataWriter, record_wan_data_send};
                        record_wan_data_send(
                            self.route.ack.publication.to_string(),
                            match self.route.parent {
                                Parent::Publisher { .. } => WanDataWriter::Publisher,
                                Parent::Transit { .. } => WanDataWriter::Relay,
                            },
                            tx.cutoff(),
                        );
                    }
                    self.phase = Phase::Installed(tx.clone());
                }
                _ => return false,
            },
            Phase::Installed(_) => (),
        }
        let (Phase::Installing(tx, _) | Phase::Installed(tx)) = &self.phase else {
            return false;
        };
        match self.route.parent {
            Parent::Transit { stream: None, .. } => tx.is_live() && now < tx.expires(),
            _ => tx.renew(now, expires),
        }
    }
}
