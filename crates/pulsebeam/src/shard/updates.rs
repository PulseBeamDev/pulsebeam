use pulsebeam_queue as mailbox;

use crate::shard_update::ShardUpdate;

use super::core::ShardExecution;

pub(crate) struct ShardUpdateApplication {
    shard_id: crate::id::ShardId,
    generation: u64,
    update_rx: mailbox::Receiver<Box<ShardUpdate>>,
    pending_update: Option<Box<ShardUpdate>>,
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
            for _ in 0..super::worker::SHARD_UPDATE_OP_BUDGET {
                let Some((key, receipt)) = delta.receipts.pop_front() else {
                    break;
                };
                execution.await_writer(key, receipt);
            }
            if !delta.receipts.is_empty() {
                self.pending_update = Some(delta);
                break;
            }
            for op in delta.lifecycle.drain(..) {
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
            applied = applied.saturating_add(1);
        }
        applied
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.pending_update.is_some() || self.update_rx.readable().await
    }
}
