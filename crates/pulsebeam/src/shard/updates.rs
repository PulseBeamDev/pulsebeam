use std::collections::VecDeque;

use pulsebeam_queue as mailbox;

use crate::entity::ConnectionId;
use crate::participant::ParticipantEffect;
use crate::shard_update::{ShardUpdate, ShardUpdateOp};

use super::core::ShardExecution;
use super::worker::SHARD_PLAN_OPERATION_BUDGET;

pub(crate) struct ShardUpdateApplication {
    shard_id: crate::id::ShardId,
    generation: u64,
    update_rx: mailbox::Receiver<Box<ShardUpdate>>,
    pending_update: Option<Box<ShardUpdate>>,
    pending_update_lifecycle: bool,
    pending_plan_index: usize,
    pending_participant_effects: VecDeque<(ConnectionId, ParticipantEffect)>,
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
            pending_plan_index: 0,
            pending_participant_effects: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn apply(&mut self, execution: &mut ShardExecution, budget: usize) -> usize {
        self.apply_with_retirement(execution, budget, |_, _| None)
    }

    pub(super) fn apply_with_retirement(
        &mut self,
        execution: &mut ShardExecution,
        budget: usize,
        mut retire: impl FnMut(ConnectionId, crate::route::NodeTransportAddress) -> Option<u64>,
    ) -> usize {
        debug_assert!(budget > 0);
        let mut applied = 0;
        while applied < budget {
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
                self.apply_pending_participant_effects(execution);
                for (connection, effect) in &delta.participant_effects {
                    if !execution.apply_participant_effect(*connection, effect.clone()) {
                        self.pending_participant_effects
                            .push_back((*connection, effect.clone()));
                    }
                }
                for op in delta
                    .lifecycle
                    .iter()
                    .filter(|op| matches!(op, ShardUpdateOp::InsertTrackRuntime { .. }))
                {
                    self.apply_lifecycle_op(execution, op, delta.generation);
                }
                for op in delta.lifecycle.iter().filter(|op| {
                    !is_retire(op)
                        && !is_fabric_binding(op)
                        && !matches!(op, ShardUpdateOp::InsertTrackRuntime { .. })
                }) {
                    self.apply_lifecycle_op(execution, op, delta.generation);
                }
                self.pending_update_lifecycle = true;
            }
            let mut touched = 0usize;
            let interests = delta.interests.len();
            let operations = interests.saturating_add(delta.plans.len());
            let end = self
                .pending_plan_index
                .saturating_add(SHARD_PLAN_OPERATION_BUDGET)
                .min(operations);
            for interest in delta
                .interests
                .get(self.pending_plan_index.min(interests)..end.min(interests))
                .unwrap_or_default()
            {
                touched = touched.saturating_add(
                    execution.apply_fabric_interests_at(interest, delta.generation),
                );
            }
            for plan in delta
                .plans
                .get(
                    self.pending_plan_index.saturating_sub(interests)
                        ..end.saturating_sub(interests),
                )
                .unwrap_or_default()
            {
                touched = touched.saturating_add(execution.apply_plan(plan));
            }
            self.pending_plan_index = end;
            #[cfg(not(feature = "sim"))]
            let _ = touched;
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_work("plan_entries_touched", touched);
            if end < operations {
                self.pending_update = Some(delta);
                break;
            }
            for op in delta.lifecycle.iter().filter(|op| is_fabric_binding(op)) {
                self.apply_lifecycle_op(execution, op, delta.generation);
            }
            for op in delta.lifecycle.iter().filter(|op| is_retire(op)) {
                if let ShardUpdateOp::RemoveParticipant {
                    connection,
                    address,
                } = op
                    && let Some(handle) = retire(*connection, *address)
                {
                    execution.retire_quic_endpoint(*connection, handle);
                }
                self.apply_lifecycle_op(execution, op, delta.generation);
            }
            self.generation = delta.generation;
            self.apply_pending_participant_effects(execution);
            // This fences lifecycle/plan cutoff, not delivery of observation effects.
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
            for (connection, ack) in delta.endpoint_cutoffs.drain(..) {
                execution.fence_retirement(connection, ack);
            }
            for (cutoff, ack) in delta.packet_cutoffs.drain(..) {
                execution.fence_packet_writers(cutoff, ack);
            }
            for ack in delta.cutoff_acks.drain(..) {
                let _ = ack.send(());
            }
            self.reset_pending();
            applied = applied.saturating_add(1);
        }
        applied
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.pending_update.is_some() || self.update_rx.readable().await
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

    fn apply_lifecycle_op(
        &mut self,
        execution: &mut ShardExecution,
        op: &ShardUpdateOp,
        generation: u64,
    ) {
        execution.apply_lifecycle_op_at(op, generation);
        if let ShardUpdateOp::RemoveParticipant { connection, .. } = op {
            self.pending_participant_effects
                .retain(|(pending, _)| *pending != *connection);
        }
    }

    fn reset_pending(&mut self) {
        self.pending_update = None;
        self.pending_update_lifecycle = false;
        self.pending_plan_index = 0;
    }
}

fn is_fabric_binding(op: &ShardUpdateOp) -> bool {
    matches!(
        op,
        ShardUpdateOp::InstallDirectRtp { .. }
            | ShardUpdateOp::InstallShardFabricSource { .. }
            | ShardUpdateOp::BindShardFabricDestination { .. }
            | ShardUpdateOp::SetShardDataReceiver { .. }
    )
}

fn is_retire(op: &ShardUpdateOp) -> bool {
    matches!(
        op,
        ShardUpdateOp::RetireRoute { .. }
            | ShardUpdateOp::RetireTransport { .. }
            | ShardUpdateOp::RemoveParticipant { .. }
            | ShardUpdateOp::RemoveTrackRuntime { .. }
    )
}
