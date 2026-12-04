use std::collections::{HashSet, VecDeque};

use pulsebeam_runtime::sync::oneshot;

use pulsebeam_queue as mailbox;

use crate::entity::ConnectionId;
use crate::ice_tcp::{WriterRetirement, WriterRetirementWake};
use crate::participant::ParticipantEffect;
use crate::route::fabric::{WorkerMediaOwner, WorkerMediaRetirement};
use crate::shard_update::{
    InstallLinkRoute, LinkRouteCutoff, OrderedReceiverCutoff, PublicationResidence, ShardUpdate,
    ShardUpdateOp, TransportCutoff,
};

use super::core::ShardExecution;
use super::worker::SHARD_RECEIVER_UPDATE_BUDGET;

pub(crate) struct ShardUpdateApplication {
    shard_id: crate::id::ShardId,
    generation: u64,
    update_rx: mailbox::Receiver<Box<ShardUpdate>>,
    pending_update: Option<Box<ShardUpdate>>,
    pending_update_lifecycle: bool,
    pending_receiver_index: usize,
    pending_participant_effects: VecDeque<(ConnectionId, ParticipantEffect)>,
    pending_cutoff: Option<CutoffAcknowledgements>,
}

pub(super) enum QuicUpdate {
    Retire(ConnectionId, crate::route::NodeTransportAddress),
    FenceOutput,
}

struct CutoffAcknowledgements {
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
            pending_update_lifecycle: false,
            pending_receiver_index: 0,
            pending_participant_effects: VecDeque::new(),
            pending_cutoff: None,
        }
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
            if !self.pending_update_lifecycle {
                // Establish exact local origins before any candidate can acquire a mirror.
                // A publication acceptance for an absent owner is never retried.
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
                // A transit-only shard needs the source before its receive route can bind.
                for demand in delta.wan_transit.iter().filter(|demand| demand.enabled) {
                    execution.runtime.set_wan_transit(demand.source, true);
                }
                for install in &delta.link_route_installs {
                    execution.install_link_route(install.target);
                }
                self.pending_update_lifecycle = true;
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
            for op in delta
                .lifecycle
                .iter()
                .filter(|op| phase(op) == LifecyclePhase::Binding)
            {
                self.apply_lifecycle_op(execution, op);
            }
            // Decide whether ingress still has local demand after receiver changes apply.
            for demand in delta.wan_transit.iter().filter(|demand| !demand.enabled) {
                execution.runtime.set_wan_transit(demand.source, false);
            }
            let link_routes: Vec<_> = delta
                .link_route_cutoffs
                .drain(..)
                .map(|cutoff| {
                    let address = execution.retire_link_route(cutoff.target);
                    (cutoff, address)
                })
                .collect();
            let mut local_publication_ended = false;
            for &end in &delta.local_publication_ends {
                if execution.end_local_publication(end) {
                    self.discard_publication_effects(end.publication);
                    local_publication_ended = true;
                }
            }
            for source in delta.mirror_ends.iter().copied().chain(
                delta
                    .publication_cutoffs
                    .iter()
                    .map(|residence| residence.holder.source()),
            ) {
                if execution.end_mirror(source) {
                    self.discard_publication_effects(source.publication);
                } else {
                    self.pending_participant_effects.retain(|(_, effect)| {
                        !matches!(effect, ParticipantEffect::TrackCandidateAdded { track }
                            if track.id() == source.publication && track.meta().connection_id == source.publisher)
                    });
                }
            }
            for op in delta
                .lifecycle
                .iter()
                .filter(|op| phase(op) == LifecyclePhase::Retire)
            {
                if let ShardUpdateOp::RemoveParticipant {
                    connection,
                    address,
                } = op
                {
                    quic_update(QuicUpdate::Retire(*connection, *address));
                }
                self.apply_lifecycle_op(execution, op);
            }
            self.generation = delta.generation;
            self.apply_pending_participant_effects(execution);
            // This fences lifecycle and receiver cutoff, not delivery of observation effects.
            for binding in delta.cutoff_bindings.drain(..) {
                binding.fence();
            }
            let now = pulsebeam_runtime::time::Instant::now();
            for interest in delta.publisher_interests.drain(..) {
                execution.renew_publisher_interest(interest, now);
            }
            for sample in delta.source_anchors.drain(..) {
                let _ = sample.result.send(execution.sample_publisher_anchor(
                    sample.publisher,
                    pulsebeam_runtime::time::Instant::now(),
                ));
            }
            for install in delta.fabric_children.drain(..) {
                let _ = install
                    .result
                    .send(execution.install_live_network_child(install.child, install.lifetime));
            }
            for install in delta.media_repair_children.drain(..) {
                let _ = install
                    .result
                    .send(execution.install_media_repair_child(install.child, install.lifetime));
            }
            for observation in delta.publisher_observations.drain(..) {
                execution.observe_publisher_data_expectation(observation);
            }
            for expectation in delta.data_expectations.drain(..) {
                let _ = expectation
                    .result
                    .send(execution.accept_network_data_expectation(expectation.notice));
            }
            for lookup in delta.repair_lookups.drain(..) {
                execution.begin_peer_repair_lookup(lookup);
            }
            for handoff in delta.repair_handoffs.drain(..) {
                execution.send_peer_repair(handoff);
            }
            for interest in delta.repair_unavailable.drain(..) {
                execution.settle_unavailable_network_repair(interest);
            }
            for repair in delta.repair_children.drain(..) {
                let _ = repair
                    .result
                    .send(execution.install_repair_network_child(repair.child, repair.lifetime));
            }
            for update in delta.publisher_sends.drain(..) {
                let _ = update
                    .result
                    .send(execution.update_publisher_send(update.change));
            }
            for update in delta.fabric_relays.drain(..) {
                let _ = update
                    .result
                    .send(execution.update_live_relay(update.change));
            }
            for sample in delta.viewer_projections.drain(..) {
                execution.sample_viewer_projection(sample);
            }
            for InstallLinkRoute { target, applied } in delta.link_route_installs.drain(..) {
                if let Some(receipt) = execution.link_route_installed(target) {
                    let _ = applied.send(receipt);
                }
            }
            let media = delta
                .lifecycle
                .iter()
                .filter_map(|op| {
                    let (retirement, owner) = match op {
                        ShardUpdateOp::RetireWorkerMediaSender(retirement) => {
                            (retirement, WorkerMediaOwner::Sender)
                        }
                        ShardUpdateOp::RetireWorkerMediaReceiver(retirement) => {
                            (retirement, WorkerMediaOwner::Receiver)
                        }
                        _ => return None,
                    };
                    (!retirement.cutoff.is_live() && !retirement.cutoff.owner_drained(owner))
                        .then(|| (retirement.clone(), owner))
                })
                .collect::<Vec<_>>();
            if local_publication_ended
                || !delta.mirror_ends.is_empty()
                || !delta.cutoff_acks.is_empty()
                || !delta.transport_cutoffs.is_empty()
                || !link_routes.is_empty()
                || !delta.publication_cutoffs.is_empty()
                || !delta.ordered_receiver_cutoffs.is_empty()
                || !media.is_empty()
            {
                execution.fence_udp_writes();
                let quic = quic_update(QuicUpdate::FenceOutput);
                self.pending_cutoff = Some(CutoffAcknowledgements {
                    writers: execution.fence_tcp_writes(),
                    wake: Default::default(),
                    replies: std::mem::take(&mut delta.cutoff_acks),
                    transports: std::mem::take(&mut delta.transport_cutoffs),
                    link_routes,
                    publications: std::mem::take(&mut delta.publication_cutoffs),
                    ordered_receivers: std::mem::take(&mut delta.ordered_receiver_cutoffs),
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

    fn apply_lifecycle_op(&mut self, execution: &mut ShardExecution, op: &ShardUpdateOp) {
        execution.apply_lifecycle_op(op);
        if let ShardUpdateOp::RemoveParticipant { connection, .. } = op {
            self.pending_participant_effects
                .retain(|(pending, _)| *pending != *connection);
        }
    }

    fn discard_publication_effects(&mut self, publication: crate::entity::PublicationKey) {
        self.pending_participant_effects
            .retain(|(_, effect)| effect.publication_id() != publication);
    }

    fn reset_pending(&mut self) {
        self.pending_update = None;
        self.pending_update_lifecycle = false;
        self.pending_receiver_index = 0;
    }
}

#[derive(PartialEq, Eq)]
enum LifecyclePhase {
    Binding,
    Retire,
}

fn phase(op: &ShardUpdateOp) -> LifecyclePhase {
    match op {
        ShardUpdateOp::ExpectLocalFeedback { .. }
        | ShardUpdateOp::InstallLocalFeedback { .. }
        | ShardUpdateOp::UpdateNetworkReverse(_)
        | ShardUpdateOp::InstallOrderedWorkerReceiver(_)
        | ShardUpdateOp::RemoveOrderedWorkerReceiver(_)
        | ShardUpdateOp::InstallWorkerMediaReceiver { .. }
        | ShardUpdateOp::InstallWorkerMediaSender { .. } => LifecyclePhase::Binding,
        ShardUpdateOp::RetireWorkerMediaSender(_)
        | ShardUpdateOp::RetireWorkerMediaReceiver(_)
        | ShardUpdateOp::RetireTransport { .. }
        | ShardUpdateOp::RemoveParticipant { .. } => LifecyclePhase::Retire,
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
