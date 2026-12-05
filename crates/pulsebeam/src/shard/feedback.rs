//! Bounded, node-local delivery to one publication origin attempt.

use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::time::Instant;

use crate::{id::ShardId, participant::reverse::ReversePacket, shard_update::PublicationSource};

const CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const DEDUP_CAPACITY: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FeedbackOriginId {
    pub(crate) source: PublicationSource,
    pub(crate) shard: ShardId,
    pub(crate) serial: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct FeedbackTarget {
    id: FeedbackOriginId,
    #[allow(
        clippy::disallowed_types,
        reason = "one revocation flag per publication attempt; only cutoff writes it, and queued requests carry the ID by value"
    )]
    live: Arc<AtomicBool>,
}

impl FeedbackTarget {
    pub(crate) fn new(id: FeedbackOriginId) -> Self {
        Self {
            id,
            live: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(crate) fn id(&self) -> FeedbackOriginId {
        self.id
    }

    pub(crate) fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub(crate) fn revoke(&self) {
        self.live.store(false, Ordering::Release);
    }
}

pub(crate) struct FeedbackRequest {
    pub(super) origin: FeedbackOriginId,
    pub(super) packet: ReversePacket,
}

pub(crate) struct FeedbackPort {
    shard: ShardId,
    tx: mailbox::Sender<FeedbackRequest>,
}

pub(crate) fn channel(shard: ShardId) -> (FeedbackPort, mailbox::Receiver<FeedbackRequest>) {
    let (tx, rx) = mailbox::bounded(CAPACITY);
    (FeedbackPort { shard, tx }, rx)
}

impl FeedbackPort {
    pub(crate) fn bind(&self, target: FeedbackTarget) -> Option<FeedbackSender> {
        (self.shard == target.id.shard).then(|| FeedbackSender {
            target,
            tx: self.tx.clone(),
        })
    }
}

#[derive(Clone)]
pub(crate) struct FeedbackSender {
    target: FeedbackTarget,
    tx: mailbox::Sender<FeedbackRequest>,
}

impl std::fmt::Debug for FeedbackSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FeedbackSender").field(&self.target).finish()
    }
}

impl FeedbackSender {
    pub(crate) fn target(&self) -> &FeedbackTarget {
        &self.target
    }

    pub(crate) fn try_send(&self, packet: ReversePacket) -> bool {
        self.target.is_live()
            && self
                .tx
                .try_send(FeedbackRequest {
                    origin: self.target.id,
                    packet,
                })
                .is_ok()
    }
}

pub(super) struct FeedbackInput {
    target: FeedbackTarget,
    seen: VecDeque<(Instant, ReversePacket)>,
}

impl FeedbackInput {
    pub(super) fn new(target: FeedbackTarget) -> Self {
        Self {
            target,
            seen: VecDeque::new(),
        }
    }

    pub(super) fn target(&self) -> &FeedbackTarget {
        &self.target
    }

    pub(super) fn accept(&mut self, request: &FeedbackRequest, now: Instant) -> bool {
        // A send racing cutoff can still be queued. Reject it before touching
        // deduplication, especially when the publication key has been reused.
        if request.origin != self.target.id || !self.target.is_live() {
            return false;
        }
        self.seen.retain(|(expires, _)| now < *expires);
        if self
            .seen
            .iter()
            .any(|(_, packet)| *packet == request.packet)
        {
            return false;
        }
        if self.seen.len() == DEDUP_CAPACITY {
            let _ = self.seen.pop_front();
        }
        let expires = now
            .checked_add(crate::track::KEYFRAME_DEBOUNCE)
            .unwrap_or(now);
        self.seen.push_back((expires, request.packet));
        true
    }
}

impl Drop for FeedbackInput {
    fn drop(&mut self) {
        self.target.revoke();
    }
}
