use pulsebeam_queue as mailbox;

use crate::shard_update::{ShardUpdate, ShardUpdateOp};

use super::core::ShardExecution;
use super::worker::INTEREST_BUDGET;

pub(crate) struct ShardUpdateApplication {
    shard_id: crate::id::ShardId,
    generation: u64,
    update_rx: mailbox::Receiver<Box<ShardUpdate>>,
    pending_update: Option<Box<ShardUpdate>>,
    next_interest: usize,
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
            next_interest: 0,
        }
    }

    pub(crate) fn apply(&mut self, execution: &mut ShardExecution, budget: usize) -> usize {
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
            for (connection, effect, lifetime) in delta.participant_effects.drain(..) {
                execution.apply_participant_effect(connection, effect, lifetime);
            }
            let operations = delta.revocations.len();
            let end = self
                .next_interest
                .saturating_add(INTEREST_BUDGET)
                .min(operations);
            for (grant, cutoff) in delta
                .revocations
                .get(self.next_interest..end)
                .unwrap_or_default()
            {
                execution.revoke(grant, *cutoff);
            }
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_work(
                "grant_revocations",
                end.saturating_sub(self.next_interest),
            );
            self.next_interest = end;
            if end < operations {
                self.pending_update = Some(delta);
                break;
            }
            for op in delta.lifecycle.iter().filter(|op| is_fabric_binding(op)) {
                execution.apply_lifecycle_op(op);
            }
            for op in delta.lifecycle.iter().filter(|op| is_retire(op)) {
                execution.apply_lifecycle_op(op);
            }
            self.generation = delta.generation;

            for (connection, ack) in delta.endpoint_cutoffs.drain(..) {
                execution.fence_retirement(connection, ack);
            }
            for (cutoff, ack) in delta.packet_cutoffs.drain(..) {
                execution.fence_packet_writers(cutoff, ack);
            }
            for ack in delta.cutoff_acks.drain(..) {
                let _ = ack.send(());
            }
            self.next_interest = 0;
            applied = applied.saturating_add(1);
        }
        applied
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.pending_update.is_some() || self.update_rx.readable().await
    }
}

fn is_fabric_binding(op: &ShardUpdateOp) -> bool {
    matches!(op, ShardUpdateOp::InstallDirectRtp { .. })
}

fn is_retire(op: &ShardUpdateOp) -> bool {
    matches!(
        op,
        ShardUpdateOp::RetireTransport { .. } | ShardUpdateOp::RemoveParticipant { .. }
    )
}
