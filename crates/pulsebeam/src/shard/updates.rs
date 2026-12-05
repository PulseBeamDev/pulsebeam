use std::collections::{HashSet, VecDeque};

use pulsebeam_runtime::sync::oneshot;

use pulsebeam_queue as mailbox;

use crate::entity::ConnectionId;
use crate::ice_tcp::{WriterRetirement, WriterRetirementWake};
use crate::participant::ParticipantEffect;
use crate::route::fabric::{WorkerMediaOwner, WorkerMediaRetirement};
use crate::shard_update::{
    LinkRouteChange, LinkRouteCutoff, OrderedReceiverChange, OrderedReceiverCutoff,
    PublicationResidence, ShardUpdate, TransportCutoff,
};

use super::core::ShardExecution;
use super::worker::SHARD_RECEIVER_UPDATE_BUDGET;

pub(crate) struct ShardUpdateApplication {
    shard_id: crate::id::ShardId,
    generation: u64,
    update_rx: mailbox::Receiver<Box<ShardUpdate>>,
    pending_update: Option<Box<ShardUpdate>>,
    pending_update_prepared: bool,
    pending_receiver_index: usize,
    pending_participant_effects: VecDeque<(ConnectionId, ParticipantEffect)>,
    pending_cutoff: Option<CutoffAcknowledgements>,
}

pub(super) enum QuicUpdate {
    Retire(ConnectionId, crate::route::NodeTransportAddress),
    FenceOutput,
}

struct CutoffAcknowledgements {
    _residences: Vec<pulsebeam_runtime::rt::ResidentReservation>,
    writers: Vec<WriterRetirement>,
    wake: WriterRetirementWake,
    replies: Vec<oneshot::Sender<()>>,
    transports: Vec<TransportCutoff>,
    link_routes: Vec<(LinkRouteCutoff, Option<crate::route::NodeRouteAddress>)>,
    publications: Vec<PublicationResidence>,
    ordered_receivers: Vec<OrderedReceiverCutoff>,
    media: Vec<(WorkerMediaRetirement, WorkerMediaOwner)>,
    quic: Option<oneshot::Receiver<()>>,
}

impl CutoffAcknowledgements {
    fn active_writer(&self) -> Option<&WriterRetirement> {
        self.writers.iter().find(|writer| !writer.is_retired())
    }
}

impl ShardUpdateApplication {
    pub(crate) fn new(
        shard_id: crate::id::ShardId,
        update_rx: mailbox::Receiver<Box<ShardUpdate>>,
    ) -> Self {
        Self {
            shard_id,
            generation: 0,
            update_rx,
            pending_update: None,
            pending_update_prepared: false,
            pending_receiver_index: 0,
            pending_participant_effects: VecDeque::new(),
            pending_cutoff: None,
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) fn apply(&mut self, execution: &mut ShardExecution, budget: usize) -> usize {
        self.apply_with_retirement(execution, budget, |_| None)
    }

    pub(super) fn apply_with_retirement(
        &mut self,
        execution: &mut ShardExecution,
        budget: usize,
        mut quic_update: impl FnMut(QuicUpdate) -> Option<oneshot::Receiver<()>>,
    ) -> usize {
        debug_assert!(budget > 0);
        let mut applied = 0;
        while applied < budget
            && execution.finish_registered_udp_cutoff()
            && execution.finish_registered_rtc_retirement()
            && self.finish_cutoff(execution)
        {
            if self.pending_update.is_none() {
                let Ok(delta) = self.update_rx.try_recv() else {
                    break;
                };
                if !delta.validate_for(self.shard_id, self.generation) {
                    debug_assert_eq!(delta.shard, self.shard_id);
                    debug_assert!(
                        delta.generation > self.generation,
                        "update generations arrive strictly newer"
                    );
                    continue;
                }
                self.pending_update = Some(delta);
            }
            let Some(mut delta) = self.pending_update.take() else {
                debug_assert!(false, "a readable view delta must be retained");
                break;
            };
            if !self.pending_update_prepared {
                for source in delta.local_publication_installs.drain(..) {
                    execution.install_publication_origin(source);
                }
                for holder in delta.publication_mirrors.drain(..) {
                    execution.install_publication_mirror(holder.source());
                }
                for (connection, effect) in &delta.participant_effects {
                    if matches!(effect, ParticipantEffect::TrackPublished { .. }) {
                        execution.apply_participant_effect(*connection, effect.clone());
                    }
                }
                self.cancel_withdrawn_candidates(&delta.participant_effects);
                self.apply_pending_participant_effects(execution);
                for (connection, effect) in &delta.participant_effects {
                    if !matches!(
                        effect,
                        ParticipantEffect::TrackPublished { .. }
                            | ParticipantEffect::TrackCandidateRemoved { .. }
                    ) && !execution.apply_participant_effect(*connection, effect.clone())
                    {
                        self.pending_participant_effects
                            .push_back((*connection, effect.clone()));
                    }
                }
                for change in &delta.link_routes {
                    match change {
                        LinkRouteChange::Install {
                            target, transit, ..
                        } => {
                            if let Some(source) = transit {
                                execution.install_transit_route(*target, *source);
                            } else {
                                execution.install_link_route(*target);
                            }
                        }
                        LinkRouteChange::Transit {
                            attempt,
                            source,
                            enabled: true,
                        } => {
                            execution
                                .runtime
                                .update_transit_route(*attempt, *source, true);
                        }
                        _ => {}
                    }
                }
                self.pending_update_prepared = true;
            }
            let end = self
                .pending_receiver_index
                .saturating_add(SHARD_RECEIVER_UPDATE_BUDGET)
                .min(delta.receiver_updates.len());
            let operations = delta
                .receiver_updates
                .get(self.pending_receiver_index..end)
                .unwrap_or_default();
            let touched = operations.iter().fold(0usize, |touched, operation| {
                touched.saturating_add(execution.apply_receiver_update(operation))
            });
            self.pending_receiver_index = end;
            #[cfg(not(feature = "sim"))]
            let _ = touched;
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_work("receiver_changes_touched", touched);
            if self.pending_receiver_index < delta.receiver_updates.len() {
                self.pending_update = Some(delta);
                break;
            }
            // Membership withdrawals revoke the old binding while its candidate still exists.
            for (connection, effect) in &delta.participant_effects {
                if matches!(effect, ParticipantEffect::TrackCandidateRemoved { .. })
                    && !execution.apply_participant_effect(*connection, effect.clone())
                {
                    self.pending_participant_effects
                        .push_back((*connection, effect.clone()));
                }
            }
            let mut ordered_receivers = Vec::new();
            for change in delta.ordered_receivers.drain(..) {
                match change {
                    OrderedReceiverChange::Install(permit) => {
                        execution.runtime.install_ordered_worker_receiver(permit);
                    }
                    OrderedReceiverChange::Withdraw(cutoff) => {
                        execution
                            .runtime
                            .remove_ordered_worker_receiver(cutoff.target);
                        if cutoff.tracked.is_some() || cutoff.applied.is_some() {
                            ordered_receivers.push(cutoff);
                        }
                    }
                }
            }
            for install in delta.worker_media_installs.drain(..) {
                execution.install_worker_media(&install);
            }
            for feedback in delta.local_feedback.drain(..) {
                execution.runtime.update_local_feedback(&feedback);
            }
            for feedback in delta.network_feedback.drain(..) {
                execution.runtime.update_network_feedback(&feedback);
            }
            let mut link_installs = Vec::new();
            let mut link_cutoffs = Vec::new();
            for change in delta.link_routes.drain(..) {
                match change {
                    LinkRouteChange::Install {
                        target, applied, ..
                    } => {
                        link_installs.push((target, applied));
                    }
                    LinkRouteChange::Transit {
                        attempt,
                        source,
                        enabled,
                    } => {
                        execution
                            .runtime
                            .update_transit_route(attempt, source, enabled);
                    }
                    LinkRouteChange::Cutoff {
                        receipt,
                        bindings,
                        reverse,
                    } => {
                        if let Some(update) = reverse
                            && execution.runtime.routes.address(receipt.target)
                                == Some(update.owner)
                        {
                            execution.runtime.update_network_feedback(&update);
                        }
                        for binding in bindings {
                            binding.fence();
                        }
                        let address = execution.retire_link_route(receipt.target);
                        link_cutoffs.push((receipt, address));
                    }
                }
            }
            let mut local_publication_ended = false;
            for &end in &delta.local_publication_ends {
                if execution.end_local_publication(end) {
                    self.discard_publication_effects(end.publication);
                    local_publication_ended = true;
                }
            }
            for residence in &delta.publication_cutoffs {
                let source = residence.holder.source();
                if execution.end_mirror(source) {
                    self.discard_publication_effects(source.publication);
                } else {
                    self.pending_participant_effects.retain(|(_, effect)| {
                        !matches!(effect, ParticipantEffect::TrackCandidateAdded { track }
                            if track.id() == source.publication && track.meta().connection_id == source.publisher)
                    });
                }
            }
            for request in &delta.worker_media_retirements {
                execution.retire_worker_media(request);
            }
            for address in delta.transport_alias_retirements.drain(..) {
                execution.retire_transport_alias(address);
            }
            let mut retiring_writers = Vec::new();
            let mut residences = Vec::new();
            for target in delta.participant_retirements.drain(..) {
                quic_update(QuicUpdate::Retire(target.connection, target.transport));
                let retired = execution.retire_participant(target);
                retiring_writers.extend(retired.writers);
                residences.extend(retired.residence);
                self.pending_participant_effects
                    .retain(|(pending, _)| *pending != target.connection);
            }
            self.generation = delta.generation;
            self.apply_pending_participant_effects(execution);
            let now = pulsebeam_runtime::time::Instant::now();
            for interest in delta.publisher_interests.drain(..) {
                execution.renew_publisher_interest(interest, now);
            }
            for observation in delta.publisher_observations.drain(..) {
                execution.observe_publisher_data_expectation(observation);
            }
            for expectation in delta.data_expectations.drain(..) {
                let _ = expectation
                    .result
                    .send(execution.accept_network_data_expectation(expectation.notice));
            }
            for interest in delta.repair_unavailable.drain(..) {
                execution.settle_unavailable_network_repair(interest);
            }
            for (target, applied) in link_installs {
                if let Some(receipt) = execution.link_route_installed(target) {
                    let _ = applied.send(receipt);
                }
            }
            let media = delta
                .worker_media_retirements
                .drain(..)
                .filter_map(|request| {
                    let retirement = request.retirement;
                    let owner = request.owner;
                    (!retirement.cutoff.is_live() && !retirement.cutoff.owner_drained(owner))
                        .then_some((retirement, owner))
                })
                .collect::<Vec<_>>();
            if local_publication_ended
                || !delta.cutoff_acks.is_empty()
                || !delta.transport_cutoffs.is_empty()
                || !link_cutoffs.is_empty()
                || !delta.publication_cutoffs.is_empty()
                || !ordered_receivers.is_empty()
                || !media.is_empty()
                || !retiring_writers.is_empty()
                || !residences.is_empty()
            {
                execution.fence_udp_writes();
                retiring_writers.extend(execution.fence_tcp_writes());
                let quic = quic_update(QuicUpdate::FenceOutput);
                self.pending_cutoff = Some(CutoffAcknowledgements {
                    _residences: residences,
                    writers: retiring_writers,
                    wake: Default::default(),
                    replies: std::mem::take(&mut delta.cutoff_acks),
                    transports: std::mem::take(&mut delta.transport_cutoffs),
                    link_routes: link_cutoffs,
                    publications: std::mem::take(&mut delta.publication_cutoffs),
                    ordered_receivers,
                    media,
                    quic,
                });
                if execution.finish_registered_udp_cutoff()
                    && execution.finish_registered_rtc_retirement()
                {
                    self.finish_cutoff(execution);
                }
            }
            self.reset_pending();
            applied = applied.saturating_add(1);
        }
        applied
    }

    fn finish_cutoff(&mut self, execution: &mut ShardExecution) -> bool {
        if let Some(cutoff) = &mut self.pending_cutoff {
            if cutoff.active_writer().is_some() {
                return false;
            }
            if let Some(quic) = &mut cutoff.quic {
                if quic.try_recv().is_err() {
                    return false;
                }
                cutoff.quic = None;
            }
        }
        if let Some(cutoff) = self.pending_cutoff.take() {
            for (retirement, owner) in cutoff.media {
                execution.confirm_worker_media_drain(retirement, owner);
            }
            for reply in cutoff.replies {
                let _ = reply.send(());
            }
            for OrderedReceiverCutoff {
                target,
                tracked,
                applied,
            } in cutoff.ordered_receivers
            {
                if execution.runtime.holds_ordered_receiver(target) {
                    continue;
                }
                if let Some(permit) = tracked {
                    execution.confirm_ordered_receiver_drain(permit);
                }
                if let Some(applied) = applied {
                    let _ = applied.send(target);
                }
            }
            for residence in cutoff.publications {
                execution.confirm_publication_drain(residence, self.generation);
            }
            let now = pulsebeam_runtime::time::Instant::now();
            for (LinkRouteCutoff { target, applied }, address) in cutoff.link_routes {
                if execution.runtime.routes.address(target).is_none()
                    && address
                        .is_none_or(|address| execution.runtime.routes.confirm_closed(address, now))
                {
                    let _ = applied.send(target);
                }
            }
            for TransportCutoff { target, applied } in cutoff.transports {
                if execution.transport_cutoff_applied(target) {
                    let _ = applied.send(target);
                }
            }
        }
        true
    }

    pub(crate) async fn readable(&mut self) -> bool {
        if let Some(cutoff) = &mut self.pending_cutoff {
            if let Some(quic) = &mut cutoff.quic {
                if quic.await.is_err() {
                    // Losing the exact barrier receipt cannot acknowledge a cutoff.
                    return std::future::pending().await;
                }
                cutoff.quic = None;
            }
            let writer = cutoff.writers.iter().find(|writer| !writer.is_retired());
            std::future::poll_fn(|cx| cutoff.wake.poll(cx, writer)).await;
            return true;
        }
        self.pending_update.is_some() || self.update_rx.readable().await
    }

    fn cancel_withdrawn_candidates(&mut self, effects: &[(ConnectionId, ParticipantEffect)]) {
        if self.pending_participant_effects.is_empty() {
            return;
        }
        let withdrawals: HashSet<_> = effects
            .iter()
            .filter_map(|(connection, effect)| {
                matches!(effect, ParticipantEffect::TrackCandidateRemoved { .. })
                    .then_some((*connection, effect.publication_id()))
            })
            .collect();
        if !withdrawals.is_empty() {
            self.pending_participant_effects
                .retain(|(connection, effect)| {
                    !matches!(effect, ParticipantEffect::TrackCandidateAdded { .. })
                        || !withdrawals.contains(&(*connection, effect.publication_id()))
                });
        }
    }

    pub(crate) fn apply_pending_participant_effects(&mut self, execution: &mut ShardExecution) {
        let pending = std::mem::take(&mut self.pending_participant_effects);
        for (connection, effect) in pending {
            if !execution.apply_participant_effect(connection, effect.clone()) {
                self.pending_participant_effects
                    .push_back((connection, effect));
            }
        }
    }

    fn discard_publication_effects(&mut self, publication: crate::entity::PublicationKey) {
        self.pending_participant_effects
            .retain(|(_, effect)| effect.publication_id() != publication);
    }

    fn reset_pending(&mut self) {
        self.pending_update = None;
        self.pending_update_prepared = false;
        self.pending_receiver_index = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsebeam_runtime::sync::oneshot;
    use std::{
        future::Future,
        num::NonZeroUsize,
        pin::pin,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Wake, Waker},
    };

    struct Signal(AtomicBool);

    #[allow(
        clippy::disallowed_types,
        reason = "the standard Wake interface requires Arc"
    )]
    impl Wake for Signal {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_types,
        reason = "record a wake without polling the shard again"
    )]
    fn cutoff_receipt_waits_for_physical_writer_retirement() {
        pulsebeam_runtime::testing::run_local(
            pulsebeam_runtime::testing::test_host_ip("192.168.250.195"),
            async {
                let (_tx, rx) = mailbox::bounded(NonZeroUsize::MIN);
                let shard = crate::id::ShardId::new(0);
                let mut updates = ShardUpdateApplication::new(shard, rx);
                let mut execution = ShardExecution::new(
                    shard,
                    1,
                    1,
                    crate::clock::WallAnchor::new(
                        std::time::SystemTime::UNIX_EPOCH,
                        pulsebeam_runtime::time::Instant::now(),
                    ),
                );
                let (first, stopped_first) = WriterRetirement::fixture();
                let (second, stopped_second) = WriterRetirement::fixture();
                let (reply, mut result) = oneshot::channel();
                let (applied, mut retired) = oneshot::channel();
                let target = super::super::worker::RtcPredecessor {
                    connection: ConnectionId::new(),
                    transport: crate::route::NodeTransportAddress::new(
                        crate::route::TransportRoute::new(crate::id::ShardId::new(0), 1),
                        1,
                    ),
                };
                let route = crate::route::LinkRouteAttempt { shard, serial: 1 };
                let publication = target
                    .connection
                    .fixture_publication(crate::entity::TrackKind::Video, "cutoff");
                execution.runtime.install_track(publication, None);
                execution.install_link_route(crate::shard_update::LinkRouteSpec {
                    attempt: route,
                    publication,
                    kind: crate::link::ReceiveKind::Reverse,
                });
                let address = execution.retire_link_route(route).unwrap();
                let (route_applied, mut route_retired) = oneshot::channel();
                first.cancel();
                second.cancel();
                updates.pending_cutoff = Some(CutoffAcknowledgements {
                    _residences: Vec::new(),
                    writers: vec![first, second],
                    wake: Default::default(),
                    replies: vec![reply],
                    transports: vec![TransportCutoff { target, applied }],
                    link_routes: vec![(
                        LinkRouteCutoff {
                            target: route,
                            applied: route_applied,
                        },
                        Some(address),
                    )],
                    publications: Vec::new(),
                    ordered_receivers: Vec::new(),
                    media: Vec::new(),
                    quic: None,
                });

                assert!(!updates.finish_cutoff(&mut execution));
                assert!(matches!(
                    result.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                stopped_first.cancel();
                assert!(!updates.finish_cutoff(&mut execution));
                assert_eq!(retired.try_recv(), Err(oneshot::error::TryRecvError::Empty));
                assert_eq!(
                    route_retired.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                );
                let signal = std::sync::Arc::new(Signal(AtomicBool::new(false)));
                let waker = Waker::from(signal.clone());
                assert!(
                    pin!(updates.readable())
                        .poll(&mut Context::from_waker(&waker))
                        .is_pending()
                );
                assert!(!signal.0.load(Ordering::Relaxed));
                stopped_second.cancel();
                assert!(
                    signal.0.load(Ordering::Relaxed),
                    "writer retirement wakes a parked shard"
                );
                assert!(updates.finish_cutoff(&mut execution));
                assert_eq!(result.try_recv(), Ok(()));
                assert_eq!(retired.try_recv(), Ok(target));
                assert_eq!(route_retired.try_recv(), Ok(route));
            },
        );
    }
}
