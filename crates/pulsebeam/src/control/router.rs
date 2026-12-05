use crate::{id::ShardId, shard::worker::ShardCommand};
use pulsebeam_queue as mailbox;

pub struct ShardRouter {
    commands: Vec<mailbox::Sender<ShardCommand>>,
}

impl ShardRouter {
    pub fn new(commands: Vec<mailbox::Sender<ShardCommand>>) -> Self {
        assert!(!commands.is_empty(), "missing shard command senders");
        Self { commands }
    }

    #[cfg(test)]
    pub fn shard_count(&self) -> usize {
        self.commands.len()
    }

    pub fn try_send(
        &mut self,
        shard_id: ShardId,
        cmd: ShardCommand,
    ) -> Result<(), Box<mailbox::TrySendError<ShardCommand>>> {
        let Some(tx) = self.commands.get_mut(shard_id.index()) else {
            pulsebeam_runtime::fatal!(
                "shard {} is not in this node's shard table",
                shard_id.index()
            )
        };
        // A shard that has gone away cannot be told anything; the controller
        // keeps serving the others rather than following it down.
        tx.try_send(cmd).map_err(Box::new)
    }
}
