use pulsebeam_runtime::sync::oneshot;

use pulsebeam_queue as mailbox;

use crate::entity::ConnectionId;
use crate::fabric_node::fabric_owner::revision::{
    LinkRouteChange, LinkRouteCutoff, OrderedReceiverChange, OrderedReceiverCutoff,
    TopologyRevision, TransportCutoff,
};
use crate::ice_tcp::{WriterRetirement, WriterRetirementWake};
use crate::participant::ParticipantEffect;
use crate::route::publication::PublicationResidence;

use super::{
    core::RoutingState, fabric_owner::FabricOwnerReceiver,
    routing_port::SHARD_RECEIVER_UPDATE_BUDGET,
};

pub(crate) struct RevisionApplication {
    shard_id: crate::route::RoutePartition,
    generation: u64,
    update_rx: mailbox::Receiver<Box<TopologyRevision>>,
    pending_update: Option<Box<TopologyRevision>>,
    pending_update_prepared: bool,
    pending_receiver_index: usize,
    pending_cutoff: Option<CutoffAcknowledgements>,
}

pub(crate) enum QuicUpdate {
    Retire(ConnectionId, crate::route::NodeTransportAddress),
    FenceOutput,
}

#[derive(Default)]
struct CutoffAcknowledgements {
    _residences: Vec<pulsebeam_runtime::rt::ResidentReservation>,
    writers: Vec<WriterRetirement>,
    wake: WriterRetirementWake,
    replies: Vec<oneshot::Sender<()>>,
    transports: Vec<TransportCutoff>,
    link_routes: Vec<(LinkRouteCutoff, Option<crate::link::routes::RouteDrain>)>,
    publications: Vec<PublicationResidence>,
    ordered_receivers: Vec<OrderedReceiverCutoff>,
    owner_withdrawals: bool,
    quic: Vec<oneshot::Receiver<()>>,
}

impl CutoffAcknowledgements {
    fn active_writer(&self) -> Option<&WriterRetirement> {
        self.writers.iter().find(|writer| !writer.is_retired())
    }
}

impl RevisionApplication {
    pub(crate) fn new(
        shard_id: crate::route::RoutePartition,
        update_rx: mailbox::Receiver<Box<TopologyRevision>>,
    ) -> Self {
        Self {
            shard_id,
            generation: 0,
            update_rx,
            pending_update: None,
            pending_update_prepared: false,
            pending_receiver_index: 0,
            pending_cutoff: None,
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(crate) fn apply(&mut self, execution: &mut RoutingState, budget: usize) -> usize {
        self.apply_with_retirement(execution, budget, None, |_, _| None)
    }

    pub(super) fn apply_with_retirement(
        &mut self,
        execution: &mut RoutingState,
        budget: usize,
        mut owner: Option<&mut FabricOwnerReceiver>,
        mut quic_update: impl FnMut(QuicUpdate, &mut RoutingState) -> Option<oneshot::Receiver<()>>,
    ) -> usize {
        debug_assert!(budget > 0);
        let mut applied = 0;
        while applied < budget
            && execution.finish_registered_udp_cutoff()
            && execution.finish_registered_rtc_retirement()
            && self.finish_cutoff(execution, owner.as_deref_mut())
        {
            if self.pending_update.is_none()
                && let Ok(delta) = self.update_rx.try_recv()
            {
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
            // Check after receiving the next delta too: the sender publishes
            // its owner work first, including standalone work at our frontier.
            if !self.pending_update_prepared
                && owner
                    .as_deref_mut()
                    .is_some_and(|resident| resident.begin_withdrawals(execution, self.generation))
            {
                self.start_cutoff(
                    execution,
                    CutoffAcknowledgements {
                        owner_withdrawals: true,
                        ..Default::default()
                    },
                    &mut quic_update,
                );
                self.try_finish_cutoff(execution, owner.as_deref_mut());
                applied = applied.saturating_add(1);
                continue;
            }
            let Some(mut delta) = self.pending_update.take() else {
                break;
            };
            if !self.pending_update_prepared {
                for &source in &delta.local_publication_installs {
                    execution.install_publication_origin(source);
                }
                for holder in delta.publication_mirrors.drain(..) {
                    execution.install_publication_mirror(holder.source(), delta.generation);
                }
                for source in delta.local_publication_installs.drain(..) {
                    execution.apply_participant_effect(
                        source.publisher,
                        ParticipantEffect::TrackPublished {
                            publication_id: source.publication,
                        },
                    );
                }
                execution
                    .deferred_effects
                    .withdraw_candidates(&delta.participant_effects);
                execution.retry_participant_effects();
                for (connection, effect) in &delta.participant_effects {
                    if !matches!(effect, ParticipantEffect::TrackCandidateRemoved { .. })
                        && !execution.apply_participant_effect(*connection, effect.clone())
                    {
                        execution
                            .deferred_effects
                            .defer(*connection, effect.clone());
                    }
                }
                for change in &delta.link_routes {
                    match change {
                        LinkRouteChange::Install {
                            target, transit, ..
                        } => {
                            execution.prepare_link_route(*target, *transit);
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
                    execution
                        .deferred_effects
                        .defer(*connection, effect.clone());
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
                    LinkRouteChange::Cutoff(receipt) => {
                        let drain = execution.withdraw_link_route(receipt.target);
                        link_cutoffs.push((receipt, drain));
                    }
                }
            }
            let mut local_publication_ended = false;
            for &end in &delta.local_publication_ends {
                if execution.end_local_publication(end) {
                    execution.deferred_effects.end_publication(end.publication);
                    local_publication_ended = true;
                }
            }
            for residence in &delta.publication_cutoffs {
                let source = residence.holder.source();
                if execution.end_mirror(source) {
                    execution
                        .deferred_effects
                        .end_publication(source.publication);
                } else {
                    execution
                        .deferred_effects
                        .end_mirror(source.publication, source.publisher);
                }
            }
            // Same-frontier owner withdrawals run after membership and
            // publication removal and join this delta's physical cutoff.
            let owner_withdrawals = owner
                .as_deref_mut()
                .is_some_and(|resident| resident.begin_withdrawals(execution, delta.generation));
            let mut retiring_writers = Vec::new();
            let mut residences = Vec::new();
            let mut quic_cutoffs = Vec::new();
            for target in delta.participant_retirements.drain(..) {
                quic_cutoffs.extend(quic_update(
                    QuicUpdate::Retire(target.connection, target.transport),
                    execution,
                ));
                let retired = execution.retire_participant(target);
                retiring_writers.extend(retired.writers);
                residences.extend(retired.residence);
                execution
                    .deferred_effects
                    .retire_connection(target.connection);
            }
            self.generation = delta.generation;
            execution.retry_participant_effects();
            for (target, applied) in link_installs {
                if let Some(receipt) = execution.runtime.link_route_installed(target) {
                    let _ = applied.send(receipt);
                }
            }
            if local_publication_ended
                || !delta.cutoff_acks.is_empty()
                || !delta.transport_cutoffs.is_empty()
                || !link_cutoffs.is_empty()
                || !delta.publication_cutoffs.is_empty()
                || !ordered_receivers.is_empty()
                || owner_withdrawals
                || !retiring_writers.is_empty()
                || !residences.is_empty()
                || !quic_cutoffs.is_empty()
            {
                self.start_cutoff(
                    execution,
                    CutoffAcknowledgements {
                        _residences: residences,
                        writers: retiring_writers,
                        wake: Default::default(),
                        replies: std::mem::take(&mut delta.cutoff_acks),
                        transports: std::mem::take(&mut delta.transport_cutoffs),
                        link_routes: link_cutoffs,
                        publications: std::mem::take(&mut delta.publication_cutoffs),
                        ordered_receivers,
                        owner_withdrawals,
                        quic: quic_cutoffs,
                    },
                    &mut quic_update,
                );
                self.try_finish_cutoff(execution, owner.as_deref_mut());
            }
            self.reset_pending();
            applied = applied.saturating_add(1);
        }
        applied
    }

    fn start_cutoff(
        &mut self,
        execution: &mut RoutingState,
        mut cutoff: CutoffAcknowledgements,
        quic_update: &mut impl FnMut(QuicUpdate, &mut RoutingState) -> Option<oneshot::Receiver<()>>,
    ) {
        execution.fence_udp_writes();
        cutoff.writers.extend(execution.fence_tcp_writes());
        cutoff
            .quic
            .extend(quic_update(QuicUpdate::FenceOutput, execution));
        self.pending_cutoff = Some(cutoff);
    }

    fn try_finish_cutoff(
        &mut self,
        execution: &mut RoutingState,
        owner: Option<&mut FabricOwnerReceiver>,
    ) {
        if execution.finish_registered_udp_cutoff() && execution.finish_registered_rtc_retirement()
        {
            self.finish_cutoff(execution, owner);
        }
    }

    fn finish_cutoff(
        &mut self,
        execution: &mut RoutingState,
        owner: Option<&mut FabricOwnerReceiver>,
    ) -> bool {
        if let Some(cutoff) = &mut self.pending_cutoff {
            if cutoff.active_writer().is_some() || (cutoff.owner_withdrawals && owner.is_none()) {
                return false;
            }
            while let Some(quic) = cutoff.quic.last_mut() {
                if quic.try_recv().is_err() {
                    return false;
                }
                cutoff.quic.pop();
            }
        }
        if let Some(cutoff) = self.pending_cutoff.take() {
            if cutoff.owner_withdrawals
                && let Some(resident) = owner
            {
                resident.finish_withdrawals(execution);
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
            for (LinkRouteCutoff { target, applied }, drain) in cutoff.link_routes {
                if execution
                    .runtime
                    .confirm_link_route_drain(target, drain, now)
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
            while let Some(quic) = cutoff.quic.last_mut() {
                if quic.await.is_err() {
                    // Losing the exact barrier receipt cannot acknowledge a cutoff.
                    return std::future::pending().await;
                }
                cutoff.quic.pop();
            }
            let writer = cutoff.writers.iter().find(|writer| !writer.is_retired());
            std::future::poll_fn(|cx| cutoff.wake.poll(cx, writer)).await;
            return true;
        }
        self.pending_update.is_some() || self.update_rx.readable().await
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
        use crate::fabric_node::fabric_owner::worker_media::{
            WorkerMediaRelation, WorkerMediaRetirement, WorkerMediaWithdrawal,
        };
        use crate::fabric_node::fabric_owner::{self, WithdrawalBatch};
        use pulsebeam_fabric::media::worker::{
            MediaAdmission as WorkerMediaCutoff, MediaOwner as WorkerMediaOwner,
        };
        use std::num::NonZeroU64;

        pulsebeam_runtime::testing::run_local(
            pulsebeam_runtime::testing::test_host_ip("192.168.250.195"),
            async {
                let (_tx, rx) = mailbox::bounded(NonZeroUsize::MIN);
                let shard = crate::route::RoutePartition::new(0);
                let mut updates = RevisionApplication::new(shard, rx);
                let mut execution = RoutingState::new(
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
                let target = crate::route::TransportCutoffTarget {
                    connection: ConnectionId::new(),
                    transport: crate::route::NodeTransportAddress::new(
                        crate::route::TransportRoute::new(crate::route::RoutePartition::new(0), 1),
                        1,
                    ),
                };
                let route = crate::route::LinkRouteAttempt { shard, serial: 1 };
                let publication = target
                    .connection
                    .fixture_publication(crate::entity::TrackKind::Video, "cutoff");
                execution.runtime.install_track(publication, None);
                execution.prepare_link_route(
                    crate::route::LinkRouteSpec {
                        attempt: route,
                        publication,
                    },
                    None,
                );
                let route_drain = execution.withdraw_link_route(route).unwrap();
                let (route_applied, mut route_retired) = oneshot::channel();
                let cutoff = WorkerMediaCutoff::default();
                cutoff.fence();
                let (port, mut resident) = fabric_owner::channel();
                assert!(
                    port.try_withdraw_worker_media(WithdrawalBatch {
                        after: 0,
                        requests: vec![WorkerMediaWithdrawal {
                            owner: WorkerMediaOwner::Sender,
                            retirement: WorkerMediaRetirement {
                                publisher: target.connection,
                                binding: WorkerMediaRelation {
                                    origin: shard,
                                    destination: crate::route::RoutePartition::new(1),
                                    publication,
                                    incarnation: NonZeroU64::MIN,
                                },
                                replica: None,
                                cutoff: cutoff.clone(),
                            },
                        }],
                    })
                    .is_ok()
                );
                let owner_withdrawals = resident.begin_withdrawals(&mut execution, 0);
                assert!(owner_withdrawals);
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
                        Some(route_drain),
                    )],
                    publications: Vec::new(),
                    ordered_receivers: Vec::new(),
                    owner_withdrawals,
                    quic: Vec::new(),
                });

                assert!(!updates.finish_cutoff(&mut execution, Some(&mut resident)));
                assert!(matches!(
                    result.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                stopped_first.cancel();
                assert!(!updates.finish_cutoff(&mut execution, Some(&mut resident)));
                assert!(!cutoff.owner_drained(WorkerMediaOwner::Sender));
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
                assert!(!updates.finish_cutoff(&mut execution, None));
                assert!(!cutoff.owner_drained(WorkerMediaOwner::Sender));
                assert!(updates.finish_cutoff(&mut execution, Some(&mut resident)));
                assert!(cutoff.owner_drained(WorkerMediaOwner::Sender));
                assert!(!cutoff.owner_drained(WorkerMediaOwner::Receiver));
                assert_eq!(result.try_recv(), Ok(()));
                assert_eq!(retired.try_recv(), Ok(target));
                assert_eq!(route_retired.try_recv(), Ok(route));
            },
        );
    }
}
