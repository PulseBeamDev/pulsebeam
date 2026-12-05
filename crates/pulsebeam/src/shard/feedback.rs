//! Bounded, node-local delivery to one publication origin attempt.

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::time::Instant;

use crate::{
    id::ShardId, keys::TrackHandle, participant::reverse::ReversePacket,
    shard_update::PublicationSource,
};

const CAPACITY: NonZeroUsize = NonZeroUsize::new(32).unwrap();
const DEDUP_CAPACITY: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FeedbackOriginId {
    pub(crate) source: PublicationSource,
    pub(crate) shard: ShardId,
    pub(crate) serial: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct FeedbackTarget(Arc<FeedbackAttempt>);

#[derive(Debug)]
struct FeedbackAttempt {
    id: FeedbackOriginId,
    #[allow(
        clippy::disallowed_types,
        reason = "one revocation flag per publication attempt; only cutoff writes it, and queued requests carry the ID by value"
    )]
    live: AtomicBool,
}

impl FeedbackTarget {
    pub(crate) fn new(id: FeedbackOriginId) -> Self {
        Self(Arc::new(FeedbackAttempt {
            id,
            live: AtomicBool::new(true),
        }))
    }

    pub(crate) fn id(&self) -> FeedbackOriginId {
        self.0.id
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.live.load(Ordering::Acquire)
    }

    pub(crate) fn revoke(&self) {
        self.0.live.store(false, Ordering::Release);
    }
}

pub(crate) struct FeedbackLease(pub FeedbackTarget);

impl Drop for FeedbackLease {
    fn drop(&mut self) {
        self.0.revoke();
    }
}

struct FeedbackRequest {
    origin: FeedbackOriginId,
    track: TrackHandle,
    packet: ReversePacket,
}

pub(crate) struct FeedbackPort(mailbox::Sender<FeedbackRequest>);

pub(crate) struct FeedbackInbox {
    rx: mailbox::Receiver<FeedbackRequest>,
    installed: HashMap<TrackHandle, FeedbackInput>,
}

pub(crate) fn channel() -> (FeedbackPort, FeedbackInbox) {
    let (tx, rx) = mailbox::bounded(CAPACITY);
    (
        FeedbackPort(tx),
        FeedbackInbox {
            rx,
            installed: HashMap::new(),
        },
    )
}

impl FeedbackPort {
    // Only the exact transport link binds the publication to its resident inbox.
    pub(crate) fn bind(&self, track: TrackHandle, target: FeedbackTarget) -> FeedbackSender {
        FeedbackSender {
            target,
            track,
            tx: self.0.clone(),
        }
    }

    pub(crate) fn close(&self) {
        self.0.close();
    }
}

impl FeedbackInbox {
    pub(crate) fn install(&mut self, sender: &FeedbackSender) -> bool {
        let id = sender.target.id();
        if !sender.target.is_live()
            || self
                .installed
                .get(&sender.track)
                .is_some_and(|held| held.lease.0.id().serial >= id.serial)
        {
            return false;
        }
        self.installed.retain(|_, held| held.lease.0.is_live());
        self.installed.insert(
            sender.track,
            FeedbackInput {
                lease: FeedbackLease(sender.target.clone()),
                seen: VecDeque::new(),
            },
        );
        true
    }

    pub(crate) fn retire(&mut self, track: TrackHandle) {
        self.installed.remove(&track);
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.rx.readable().await
    }

    pub(crate) fn drain(
        &mut self,
        budget: usize,
        now: Instant,
        mut accept: impl FnMut(TrackHandle, &FeedbackTarget, ReversePacket),
    ) {
        for _ in 0..budget {
            let Ok(request) = self.rx.try_recv() else {
                break;
            };
            if let Some(input) = self.installed.get_mut(&request.track)
                && input.accept(&request, now)
            {
                accept(request.track, &input.lease.0, request.packet);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn try_take_fixture(&mut self) -> Option<ReversePacket> {
        self.rx.try_recv().ok().map(|request| request.packet)
    }
}

#[derive(Clone)]
pub(crate) struct FeedbackSender {
    target: FeedbackTarget,
    track: TrackHandle,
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

    pub(crate) fn track(&self) -> TrackHandle {
        self.track
    }

    pub(crate) fn try_send(&self, packet: ReversePacket) -> bool {
        self.target.is_live()
            && self
                .tx
                .try_send(FeedbackRequest {
                    origin: self.target.id(),
                    track: self.track,
                    packet,
                })
                .is_ok()
    }
}

struct FeedbackInput {
    lease: FeedbackLease,
    seen: VecDeque<(Instant, ReversePacket)>,
}

impl FeedbackInput {
    fn accept(&mut self, request: &FeedbackRequest, now: Instant) -> bool {
        // A send racing cutoff can still be queued. Reject it before touching
        // deduplication, especially when the publication key has been reused.
        if request.origin != self.lease.0.id() || !self.lease.0.is_live() {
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
