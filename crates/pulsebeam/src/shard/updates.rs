use pulsebeam_queue as mailbox;

use crate::shard_update::ShardUpdate;

use super::core::ShardExecution;

pub(crate) struct ShardUpdateApplication {
    shard_id: crate::id::ShardId,
    generation: u64,
    update_rx: mailbox::Receiver<Box<ShardUpdate>>,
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
        }
    }

    pub(crate) fn apply(&mut self, execution: &mut ShardExecution, budget: usize) -> usize {
        debug_assert!(budget > 0);
        let mut applied = 0;
        while applied < budget {
            let Ok(mut delta) = self.update_rx.try_recv() else {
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
            for op in delta.lifecycle.drain(..) {
                execution.apply_lifecycle_op(op);
            }
            self.generation = delta.generation;

            for (connection, ack) in delta.endpoint_cutoffs.drain(..) {
                execution.fence_retirement(connection, ack);
            }
            for (address, ack) in delta.socket_cutoffs.drain(..) {
                execution.fence_socket(address, ack);
            }
            applied = applied.saturating_add(1);
        }
        applied
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.update_rx.readable().await
    }
}
