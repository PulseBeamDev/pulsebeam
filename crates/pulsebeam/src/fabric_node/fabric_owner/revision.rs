#![deny(clippy::arithmetic_side_effects)]
#![deny(clippy::manual_find, clippy::manual_flatten)]

use std::{collections::VecDeque, num::NonZeroUsize};

// Separate from ordinary requests: those may wait for this revision to apply.
const CAPACITY: usize = 1024;
pub(crate) type RevisionInbox = mailbox::Receiver<Box<TopologyRevision>>;

use crate::entity::ConnectionId;
use crate::fabric_node::fabric_owner::membership::ReceiverUpdate;
use crate::route::RoutePartition;
use crate::route::{InstalledLinkRoute, LinkRouteAttempt, LinkRouteSpec, TransportCutoffTarget};
use crate::{
    fabric_node::fabric_owner::worker_media::{OrderedReceiverPermit, ShardDataReady},
    route::publication::{PublicationHolder, PublicationResidence, PublicationSource},
};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::sync::oneshot;

#[derive(Debug)]
pub(crate) enum LinkRouteChange {
    Install {
        target: LinkRouteSpec,
        transit: Option<PublicationSource>,
        applied: oneshot::Sender<InstalledLinkRoute>,
    },
    Transit {
        attempt: LinkRouteAttempt,
        source: PublicationSource,
        enabled: bool,
    },
    Cutoff(LinkRouteCutoff),
}

impl LinkRouteChange {
    fn validate_for(&self, shard: RoutePartition) -> bool {
        match self {
            Self::Install { target, .. } => target.attempt.shard == shard,
            Self::Transit { attempt, .. } => attempt.shard == shard,
            Self::Cutoff(receipt) => receipt.target.shard == shard,
        }
    }
}

#[derive(Debug)]
pub(crate) struct TransportCutoff {
    pub target: TransportCutoffTarget,
    pub applied: oneshot::Sender<TransportCutoffTarget>,
}

#[derive(Debug)]
pub(crate) struct LinkRouteCutoff {
    pub target: LinkRouteAttempt,
    pub applied: oneshot::Sender<LinkRouteAttempt>,
}

#[derive(Debug)]
pub(crate) enum OrderedReceiverChange {
    Install(OrderedReceiverPermit),
    Withdraw(OrderedReceiverCutoff),
}

impl OrderedReceiverChange {
    fn target(&self) -> ShardDataReady {
        match self {
            Self::Install(permit) => permit.target(),
            Self::Withdraw(cutoff) => cutoff.target,
        }
    }
}

#[derive(Debug)]
pub(crate) struct OrderedReceiverCutoff {
    pub target: ShardDataReady,
    pub tracked: Option<OrderedReceiverPermit>,
    pub applied: Option<oneshot::Sender<ShardDataReady>>,
}

#[derive(Debug)]
pub(crate) struct TopologyRevision {
    pub shard: RoutePartition,
    pub generation: u64,
    pub participant_effects: Vec<(ConnectionId, crate::participant::ParticipantEffect)>,
    pub ordered_receivers: Vec<OrderedReceiverChange>,
    pub participant_retirements: Vec<TransportCutoffTarget>,
    pub receiver_updates: Vec<ReceiverUpdate>,
    pub cutoff_acks: Vec<pulsebeam_runtime::sync::oneshot::Sender<()>>,
    pub transport_cutoffs: Vec<TransportCutoff>,
    pub link_routes: Vec<LinkRouteChange>,
    pub local_publication_installs: Vec<PublicationSource>,
    pub local_publication_ends: Vec<PublicationSource>,
    pub publication_mirrors: Vec<PublicationHolder>,
    pub publication_cutoffs: Vec<PublicationResidence>,
}

impl TopologyRevision {
    fn new(shard: RoutePartition, generation: u64) -> Self {
        Self {
            shard,
            generation,
            participant_effects: Vec::new(),
            ordered_receivers: Vec::new(),
            participant_retirements: Vec::new(),
            receiver_updates: Vec::new(),
            cutoff_acks: Vec::new(),
            transport_cutoffs: Vec::new(),
            link_routes: Vec::new(),
            local_publication_installs: Vec::new(),
            local_publication_ends: Vec::new(),
            publication_mirrors: Vec::new(),
            publication_cutoffs: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.participant_effects.is_empty()
            && self.ordered_receivers.is_empty()
            && self.participant_retirements.is_empty()
            && self.receiver_updates.is_empty()
            && self.cutoff_acks.is_empty()
            && self.transport_cutoffs.is_empty()
            && self.link_routes.is_empty()
            && self.local_publication_installs.is_empty()
            && self.local_publication_ends.is_empty()
            && self.publication_mirrors.is_empty()
            && self.publication_cutoffs.is_empty()
    }

    pub(crate) fn validate_for(&self, shard: RoutePartition, current_revision: u64) -> bool {
        self.shard == shard
            && self.generation > current_revision
            && self
                .ordered_receivers
                .iter()
                .all(|change| change.target().binding.origin == shard)
            && self
                .participant_retirements
                .iter()
                .all(|target| target.transport.partition() == shard)
            && self
                .transport_cutoffs
                .iter()
                .all(|cutoff| cutoff.target.transport.partition() == shard)
            && self
                .link_routes
                .iter()
                .all(|change| change.validate_for(shard))
            && self
                .publication_mirrors
                .iter()
                .all(|holder| holder.shard == shard)
            && self.publication_cutoffs.iter().all(|residence| {
                residence.holder.shard == shard && residence.issued_at <= self.generation
            })
    }
}

pub(crate) struct TopologyWriter {
    shard: RoutePartition,
    tx: mailbox::Sender<Box<TopologyRevision>>,
    staged: Option<Box<TopologyRevision>>,
    published_through: u64,
    backlog: VecDeque<Box<TopologyRevision>>,
    closed: bool,
}

impl TopologyWriter {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    // A causal frontier includes queued updates, but must not invent a generation
    // for an owner whose demand did not produce an update.
    pub(crate) fn staged_through(&self) -> u64 {
        self.staged
            .as_ref()
            .map_or(self.published_through, |commit| commit.generation)
    }

    pub(crate) fn published_through(&self) -> u64 {
        self.published_through
    }

    pub(crate) fn stage_cutoff(
        &mut self,
        generation: u64,
    ) -> pulsebeam_runtime::sync::oneshot::Receiver<()> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a cutoff fence must have its own shard generation");
        }
        let (tx, rx) = oneshot::channel();
        commit.cutoff_acks.push(tx);
        rx
    }

    pub(crate) fn stage_transport_cutoff(
        &mut self,
        generation: u64,
        target: TransportCutoffTarget,
    ) -> oneshot::Receiver<TransportCutoffTarget> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation || target.transport.partition() != self.shard {
            pulsebeam_runtime::fatal!(
                "transport cutoff must target the generation and transport owner"
            );
        }
        let (applied, receipt) = oneshot::channel();
        commit
            .transport_cutoffs
            .push(TransportCutoff { target, applied });
        receipt
    }

    pub(crate) fn stage_ordered_receiver_install(
        &mut self,
        generation: u64,
        permit: OrderedReceiverPermit,
    ) {
        self.stage_ordered_receiver_change(generation, OrderedReceiverChange::Install(permit));
    }

    fn stage_ordered_receiver_change(&mut self, generation: u64, change: OrderedReceiverChange) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation || change.target().binding.origin != self.shard {
            pulsebeam_runtime::fatal!("ordered receiver change must target its shard generation");
        }
        commit.ordered_receivers.push(change);
    }

    pub(crate) fn stage_ordered_receiver_cutoff(
        &mut self,
        generation: u64,
        target: ShardDataReady,
        tracked: Option<OrderedReceiverPermit>,
        require_receipt: bool,
    ) -> Option<oneshot::Receiver<ShardDataReady>> {
        if tracked
            .as_ref()
            .is_some_and(|proof| proof.target() != target)
        {
            pulsebeam_runtime::fatal!("ordered receiver cutoff must match its issued branch");
        }
        let (applied, receipt) = if require_receipt {
            let (applied, receipt) = oneshot::channel();
            (Some(applied), Some(receipt))
        } else {
            (None, None)
        };
        self.stage_ordered_receiver_change(
            generation,
            OrderedReceiverChange::Withdraw(OrderedReceiverCutoff {
                target,
                tracked,
                applied,
            }),
        );
        receipt
    }

    pub(crate) fn stage_local_publication_install(
        &mut self,
        generation: u64,
        source: PublicationSource,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("publication install must use the current shard generation");
        }
        commit.local_publication_installs.push(source);
    }

    pub(crate) fn stage_publication_mirror(&mut self, generation: u64, holder: PublicationHolder) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation || holder.shard != self.shard {
            pulsebeam_runtime::fatal!(
                "publication mirror install must target its owner and generation"
            );
        }
        commit.publication_mirrors.push(holder);
    }

    pub(crate) fn stage_local_publication_end(&mut self, generation: u64, end: PublicationSource) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!(
                "local publication end must use the current shard generation"
            );
        }
        commit.local_publication_ends.push(end);
    }

    pub(crate) fn stage_link_transit(
        &mut self,
        generation: u64,
        attempt: LinkRouteAttempt,
        source: PublicationSource,
        enabled: bool,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation || attempt.shard != self.shard {
            pulsebeam_runtime::fatal!("WAN transit must target the ordered route owner");
        }
        commit.link_routes.push(LinkRouteChange::Transit {
            attempt,
            source,
            enabled,
        });
    }

    pub(crate) fn stage_publication_cutoff(
        &mut self,
        generation: u64,
        residence: PublicationResidence,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!(
                "publication withdrawal must use the current shard generation"
            );
        }
        commit.publication_cutoffs.push(residence);
    }

    pub(crate) fn stage_link_route_install(
        &mut self,
        generation: u64,
        target: LinkRouteSpec,
    ) -> oneshot::Receiver<InstalledLinkRoute> {
        self.stage_link_route_with_transit(generation, target, None)
    }

    pub(crate) fn stage_link_route_with_transit(
        &mut self,
        generation: u64,
        target: LinkRouteSpec,
        transit: Option<PublicationSource>,
    ) -> oneshot::Receiver<InstalledLinkRoute> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a Link install must use the current shard generation");
        }
        let (applied, receipt) = oneshot::channel();
        commit.link_routes.push(LinkRouteChange::Install {
            target,
            transit,
            applied,
        });
        receipt
    }

    pub(crate) fn stage_link_route_cutoff(
        &mut self,
        generation: u64,
        target: LinkRouteAttempt,
    ) -> oneshot::Receiver<LinkRouteAttempt> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a Link cutoff must use the current shard generation");
        }
        let (applied, receipt) = oneshot::channel();
        commit
            .link_routes
            .push(LinkRouteChange::Cutoff(LinkRouteCutoff { target, applied }));
        receipt
    }

    pub(crate) fn stage_participant_retirement(
        &mut self,
        generation: u64,
        target: TransportCutoffTarget,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation || target.transport.partition() != self.shard {
            pulsebeam_runtime::fatal!("participant retirement must target its shard generation");
        }
        commit.participant_retirements.push(target);
    }

    pub fn stage_participant_effect(
        &mut self,
        generation: u64,
        connection: ConnectionId,
        effect: crate::participant::ParticipantEffect,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a shard generation cannot mix participant effects");
        }
        if matches!(
            effect,
            crate::participant::ParticipantEffect::TrackPublished { .. }
        ) {
            pulsebeam_runtime::fatal!("publication acceptance must come from the origin install");
        }
        commit.participant_effects.push((connection, effect));
    }

    pub fn stage_receiver_updates(&mut self, generation: u64, updates: Vec<ReceiverUpdate>) {
        if updates.is_empty() {
            return;
        }
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(TopologyRevision::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a shard generation cannot mix receiver update generations");
        }
        commit.receiver_updates.extend(updates);
    }

    // An independently owned operation can hold later deltas in the ordinary
    // backlog until its owner has accepted the operation.
    pub(crate) fn publish_up_to(&mut self, through: u64) -> Option<u64> {
        let commit = self.staged.take()?;
        if commit.is_empty() || self.closed {
            return None;
        }
        let generation = commit.generation;
        self.published_through = generation;
        if generation > through || !self.flush_backlog() {
            self.backlog.push_back(commit);
            return None;
        }
        match self.tx.try_send(commit) {
            Ok(()) => Some(generation),
            Err(mailbox::TrySendError::Full(commit)) => {
                self.backlog.push_back(commit);
                Some(generation)
            }
            Err(mailbox::TrySendError::Closed(commit)) => {
                self.backlog.push_back(commit);
                self.closed = true;
                None
            }
        }
    }

    #[cfg(test)]
    pub fn publish(&mut self) -> Option<u64> {
        self.publish_up_to(u64::MAX)
    }

    #[cfg(test)]
    pub fn enqueue(&mut self) -> Option<u64> {
        let commit = self.staged.take()?;
        if commit.is_empty() {
            return None;
        }
        let generation = commit.generation;
        self.backlog.push_back(commit);
        Some(generation)
    }

    pub(crate) fn flush_one_up_to(&mut self, through: u64) -> bool {
        if self.closed
            || self
                .backlog
                .front()
                .is_some_and(|delta| delta.generation > through)
        {
            return false;
        }
        let Some(commit) = self.backlog.pop_front() else {
            return true;
        };
        match self.tx.try_send(commit) {
            Ok(()) => true,
            Err(mailbox::TrySendError::Full(commit)) => {
                self.backlog.push_front(commit);
                false
            }
            Err(mailbox::TrySendError::Closed(commit)) => {
                self.backlog.push_front(commit);
                self.closed = true;
                false
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn flush_one(&mut self) -> bool {
        self.flush_one_up_to(u64::MAX)
    }

    pub(crate) fn close(&mut self) {
        self.tx.close();
        self.closed = true;
        self.staged = None;
        self.backlog.clear();
    }

    fn flush_backlog(&mut self) -> bool {
        if self.closed {
            return false;
        }
        while let Some(commit) = self.backlog.pop_front() {
            match self.tx.try_send(commit) {
                Ok(()) => {}
                Err(mailbox::TrySendError::Full(commit)) => {
                    self.backlog.push_front(commit);
                    return false;
                }
                Err(mailbox::TrySendError::Closed(commit)) => {
                    self.backlog.push_front(commit);
                    self.closed = true;
                    return false;
                }
            }
        }
        true
    }

    pub fn has_backlog(&self) -> bool {
        !self.backlog.is_empty()
    }
}

pub(crate) fn revision_channel(shard: RoutePartition) -> (TopologyWriter, RevisionInbox) {
    let (tx, rx) = mailbox::bounded(const { NonZeroUsize::new(CAPACITY).unwrap() });
    (
        TopologyWriter {
            shard,
            tx,
            staged: None,
            published_through: 0,
            backlog: VecDeque::new(),
            closed: false,
        },
        rx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver_update() -> (PublicationSource, Vec<ReceiverUpdate>) {
        let publisher = ConnectionId::new();
        let publication = publisher.fixture_publication(crate::entity::TrackKind::Audio, "audio");
        let source = PublicationSource {
            publication,
            publisher,
        };
        let update = ReceiverUpdate::install(source, [ConnectionId::new()]);
        (source, vec![update])
    }

    #[test]
    fn one_track_has_at_most_one_entry_per_local_connection() {
        let receiver = crate::entity::ConnectionId::new();
        let (source, _) = receiver_update();
        use crate::fabric_node::fabric_owner::membership::ReceiverChange;

        let mut plan = ReceiverUpdate {
            source,
            receiver_changes: vec![
                ReceiverChange::Install(receiver),
                ReceiverChange::Withdraw(receiver),
            ],
            remote_demand_change: None,
        };
        assert!(!plan.is_valid());
        plan.receiver_changes.pop();
        assert!(plan.is_valid());
    }

    #[test]
    fn transit_and_receiver_changes_share_one_ordered_generation() {
        let shard = RoutePartition::new(1);
        let (mut writer, mut rx) = revision_channel(shard);
        let (source, receiver_updates) = receiver_update();
        writer.stage_link_transit(7, LinkRouteAttempt { shard, serial: 1 }, source, true);
        writer.stage_receiver_updates(7, receiver_updates);
        assert_eq!(writer.publish(), Some(7));

        let commit = rx.try_recv().unwrap();
        assert_eq!(commit.shard, shard);
        assert_eq!(commit.generation, 7);
        assert_eq!(commit.link_routes.len(), 1);
        assert_eq!(commit.receiver_updates.len(), 1);
    }

    #[test]
    fn queued_generations_remain_in_order() {
        let shard = RoutePartition::new(0);
        let (mut writer, mut rx) = revision_channel(shard);
        let (source, _) = receiver_update();
        for generation in 1..=(CAPACITY + 1) as u64 {
            writer.stage_local_publication_end(generation, source);
            assert_eq!(writer.publish(), Some(generation));
        }
        let fence_generation = (CAPACITY + 2) as u64;
        let mut cutoff = writer.stage_cutoff(fence_generation);
        assert_eq!(writer.publish(), None);
        assert!(matches!(
            cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        for expected in 1..=CAPACITY as u64 {
            assert_eq!(rx.try_recv().unwrap().generation, expected);
        }
        assert!(writer.flush_one());
        assert_eq!(rx.try_recv().unwrap().generation, (CAPACITY + 1) as u64);
        assert!(writer.flush_one());
        let mut fence = rx.try_recv().unwrap();
        assert_eq!(fence.generation, fence_generation);
        assert!(matches!(
            cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        for ack in fence.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
        assert_eq!(cutoff.try_recv(), Ok(()));
    }

    #[test]
    fn one_flush_attempt_never_drains_multiple_generations() {
        let shard = RoutePartition::new(0);
        let (mut writer, mut rx) = revision_channel(shard);
        let (source, _) = receiver_update();
        writer.stage_local_publication_end(1, source);
        assert_eq!(writer.enqueue(), Some(1));
        writer.stage_local_publication_end(2, source);
        assert_eq!(writer.enqueue(), Some(2));

        assert!(writer.flush_one());
        assert_eq!(rx.try_recv().unwrap().generation, 1);
        assert!(writer.has_backlog());
        assert!(matches!(rx.try_recv(), Err(mailbox::TryRecvError::Empty)));

        assert!(writer.flush_one());
        assert_eq!(rx.try_recv().unwrap().generation, 2);
        assert!(!writer.has_backlog());
    }

    #[test]
    fn shard_update_validation_requires_new_owned_revision() {
        let shard = RoutePartition::new(2);
        let valid = TopologyRevision::new(shard, 4);
        assert!(valid.validate_for(shard, 3));
        assert!(!valid.validate_for(shard, 4));
        assert!(!valid.validate_for(RoutePartition::new(3), 3));
    }
}
