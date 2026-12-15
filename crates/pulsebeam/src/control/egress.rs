use std::collections::VecDeque;

use crate::{SocketId, socket::driver::SocketCommand};
use pulsebeam_queue as mailbox;

pub(super) struct CommandBacklog {
    queues: Vec<SocketQueue>,
    pending: VecDeque<SocketId>,
}

struct SocketQueue {
    tx: mailbox::Sender<SocketCommand>,
    pending: VecDeque<SocketCommand>,
}

impl CommandBacklog {
    pub(super) fn socket_count(&self) -> usize {
        self.queues.len()
    }

    pub(super) fn is_closed(&self, owner: SocketId) -> bool {
        self.queues
            .get(owner.index())
            .is_none_or(|queue| queue.tx.is_closed())
    }

    pub(super) fn new(sockets: Vec<mailbox::Sender<SocketCommand>>) -> Self {
        assert!(!sockets.is_empty());
        Self {
            queues: sockets
                .into_iter()
                .map(|tx| SocketQueue {
                    tx,
                    pending: VecDeque::new(),
                })
                .collect(),
            pending: VecDeque::new(),
        }
    }

    pub(super) fn push_back(&mut self, (shard, command): (SocketId, SocketCommand)) {
        let Some(queue) = self.queues.get_mut(shard.index()) else {
            pulsebeam_runtime::fatal!("command must target a configured shard");
        };
        if queue.pending.is_empty() {
            self.pending.push_back(shard);
        }
        queue.pending.push_back(command);
    }

    pub(super) fn flush(&mut self, budget: usize) -> (usize, bool) {
        let mut attempts: usize = 0;
        let mut progressed = false;
        let mut blocked = Vec::new();
        for _ in 0..budget {
            let Some(shard) = self.pending.pop_front() else {
                break;
            };
            let Some(queue) = self.queues.get_mut(shard.index()) else {
                pulsebeam_runtime::fatal!("scheduled command must target a configured shard");
            };
            let Some(command) = queue.pending.pop_front() else {
                pulsebeam_runtime::fatal!("scheduled command queue must not be empty");
            };
            attempts = attempts.saturating_add(1);
            match queue.tx.try_send(command) {
                Ok(()) => progressed = true,
                Err(mailbox::TrySendError::Full(command)) => {
                    queue.pending.push_front(command);
                    blocked.push(shard);
                    continue;
                }
                Err(mailbox::TrySendError::Closed(_)) => {
                    tracing::warn!(%shard,"socket command mailbox closed");
                    progressed = true;
                }
            }
            if !queue.pending.is_empty() {
                self.pending.push_back(shard);
            }
        }
        self.pending.extend(blocked);
        (attempts, progressed)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    #[cfg(test)]
    pub(super) fn pop_front(&mut self) -> Option<(SocketId, SocketCommand)> {
        let shard = self.pending.pop_front()?;
        let queue = self.queues.get_mut(shard.index())?;
        let command = queue.pending.pop_front()?;
        if !queue.pending.is_empty() {
            self.pending.push_back(shard);
        }
        Some((shard, command))
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.queues.iter().map(|queue| queue.pending.len()).sum()
    }
}
