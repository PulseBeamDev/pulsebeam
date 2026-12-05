use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::sync::oneshot;

use crate::{
    entity::{ProjectRoomKey, PublicationKey},
    id::ShardId,
    shard::feedback::{FeedbackOriginId, FeedbackPort, FeedbackSender, FeedbackTarget},
    shard_update::{LocalFeedbackUpdate, ShardUpdateWriter},
};

use super::PublisherOrigin;

type OriginKey = (ShardId, ProjectRoomKey, PublicationKey);

impl PublisherOrigin {
    fn key(self) -> OriginKey {
        (self.origin, self.room, self.source.publication)
    }
}

#[derive(Default)]
pub(in crate::control) struct PublisherFeedback {
    ports: Vec<FeedbackPort>,
    origins: HashMap<OriginKey, Registration>,
    pending: HashMap<OriginKey, PendingInstallation>,
    last_attempt: u64,
}

struct Registration {
    sender: FeedbackSender,
    ready: bool,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.sender.target().revoke();
    }
}

struct PendingInstallation {
    receipt: oneshot::Receiver<()>,
    applied: Option<bool>,
    consumers: BTreeSet<ShardId>,
}

impl PendingInstallation {
    fn poll(&mut self, cx: Option<&mut Context<'_>>) -> Option<bool> {
        if self.applied.is_none() {
            self.applied = match cx {
                Some(cx) => match Pin::new(&mut self.receipt).poll(cx) {
                    Poll::Ready(result) => Some(result.is_ok()),
                    Poll::Pending => None,
                },
                None => match self.receipt.try_recv() {
                    Ok(()) => Some(true),
                    Err(oneshot::error::TryRecvError::Closed) => Some(false),
                    Err(oneshot::error::TryRecvError::Empty) => None,
                },
            };
        }
        self.applied
    }
}

impl PublisherFeedback {
    pub(in crate::control) fn set_ports(&mut self, ports: Vec<FeedbackPort>) {
        debug_assert!(self.origins.is_empty());
        self.ports = ports;
    }

    pub(in crate::control) fn stage(
        &mut self,
        publisher: PublisherOrigin,
        consumer: ShardId,
        generation: u64,
        writer: &mut ShardUpdateWriter,
    ) {
        let key = publisher.key();
        if consumer == publisher.origin
            && self.origins.get(&key).is_none_or(|entry| {
                entry.sender.target().id().source != publisher.source
                    || !entry.sender.target().is_live()
            })
        {
            let Some(port) = self.ports.get(publisher.origin.index()) else {
                return;
            };
            self.last_attempt = self.last_attempt.checked_add(1).unwrap_or_else(|| {
                pulsebeam_runtime::fatal!("publisher feedback attempt exhausted")
            });
            let target = FeedbackTarget::new(FeedbackOriginId {
                source: publisher.source,
                shard: publisher.origin,
                serial: self.last_attempt,
            });
            let Some(sender) = port.bind(target.clone()) else {
                pulsebeam_runtime::fatal!("feedback port must target its owning shard");
            };
            let (applied, receipt) = oneshot::channel();
            self.origins.insert(
                key,
                Registration {
                    sender,
                    ready: false,
                },
            );
            self.pending.insert(
                key,
                PendingInstallation {
                    receipt,
                    applied: None,
                    consumers: BTreeSet::new(),
                },
            );
            writer
                .stage_local_feedback(generation, LocalFeedbackUpdate::Install { target, applied });
        }
        let Some(entry) = self.origins.get(&key) else {
            return;
        };
        let target = entry.sender.target();
        if target.id().source != publisher.source || !target.is_live() {
            return;
        }
        writer.stage_local_feedback(generation, LocalFeedbackUpdate::Await(target.clone()));
        if entry.ready {
            writer
                .stage_local_feedback(generation, LocalFeedbackUpdate::Bind(entry.sender.clone()));
        } else if let Some(pending) = self.pending.get_mut(&key) {
            pending.consumers.insert(consumer);
        }
    }

    pub(in crate::control) fn end(&mut self, publisher: PublisherOrigin) {
        let key = publisher.key();
        if self
            .origins
            .get(&key)
            .is_some_and(|entry| entry.sender.target().id().source == publisher.source)
        {
            self.origins.remove(&key);
            self.pending.remove(&key);
        }
    }

    pub(super) fn poll_ready(&mut self, cx: &mut Context<'_>) -> bool {
        let mut ready = false;
        for pending in self.pending.values_mut() {
            ready |= pending.poll(Some(cx)).is_some();
        }
        ready
    }

    pub(in crate::control) fn take_ready(&mut self) -> Vec<(ShardId, LocalFeedbackUpdate)> {
        let mut ready = Vec::new();
        self.pending.retain(|key, pending| {
            let Some(applied) = pending.poll(None) else {
                return true;
            };
            let Some(entry) = self.origins.get_mut(key) else {
                return false;
            };
            if !applied || !entry.sender.target().is_live() {
                self.origins.remove(key);
                return false;
            }
            entry.ready = true;
            ready.extend(pending.consumers.iter().map(|&consumer| {
                (
                    entry.sender.target().id().serial,
                    consumer,
                    LocalFeedbackUpdate::Bind(entry.sender.clone()),
                )
            }));
            false
        });
        ready.sort_unstable_by_key(|(serial, consumer, _)| (*serial, *consumer));
        ready
            .into_iter()
            .map(|(_, consumer, update)| (consumer, update))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{ConnectionId, RoomId, TrackKind},
        media::KeyframeRequestKind,
        participant::reverse::ReversePacket,
        shard::feedback::channel,
        shard_update::{PublicationSource, new_shard_update},
    };

    #[test]
    fn publisher_feedback_waits_for_install_and_revokes_exact_attempt() {
        let shard = ShardId::new(0);
        let consumer = ShardId::new(1);
        let (port, mut rx) = channel(shard);
        let mut feedback = PublisherFeedback::default();
        feedback.set_ports(vec![port]);
        let publisher = ConnectionId::from_bytes([3; 16]);
        let origin = PublisherOrigin {
            origin: shard,
            room: ProjectRoomKey::fixture(RoomId::new("room").unwrap()),
            source: PublicationSource {
                publication: publisher.fixture_publication(TrackKind::Video, "camera"),
                publisher,
            },
        };
        let (mut writer, mut updates) = new_shard_update(shard);
        let (mut consumer_writer, mut consumer_updates) = new_shard_update(consumer);
        let mut stage = |feedback: &mut PublisherFeedback, generation| {
            feedback.stage(origin, shard, generation, &mut writer);
            feedback.stage(origin, consumer, generation, &mut consumer_writer);
            assert_eq!(writer.publish(), Some(generation));
            assert_eq!(consumer_writer.publish(), Some(generation));
            let origin_updates: [LocalFeedbackUpdate; 2] = updates
                .try_recv()
                .unwrap()
                .local_feedback
                .try_into()
                .unwrap();
            let [
                LocalFeedbackUpdate::Install { target, applied },
                LocalFeedbackUpdate::Await(on_origin),
            ] = origin_updates
            else {
                panic!("expected installation and pending origin");
            };
            let consumer_updates: [LocalFeedbackUpdate; 1] = consumer_updates
                .try_recv()
                .unwrap()
                .local_feedback
                .try_into()
                .unwrap();
            let [LocalFeedbackUpdate::Await(on_consumer)] = consumer_updates else {
                panic!("expected pending consumer");
            };
            assert_eq!(on_origin.id(), target.id());
            assert_eq!(on_consumer.id(), target.id());
            assert!(feedback.take_ready().is_empty());
            (target, applied)
        };

        let (cancelled, late_ack) = stage(&mut feedback, 1);
        feedback.end(origin);
        assert!(!cancelled.is_live());
        assert!(late_ack.send(()).is_err());
        let (first, installed) = stage(&mut feedback, 2);
        installed.send(()).unwrap();
        let ready: [(ShardId, LocalFeedbackUpdate); 2] = feedback.take_ready().try_into().unwrap();
        let [
            (at_origin, LocalFeedbackUpdate::Bind(_)),
            (at_consumer, LocalFeedbackUpdate::Bind(old)),
        ] = ready
        else {
            panic!("expected binding at both origin and consumer");
        };
        assert_eq!((at_origin, at_consumer), (shard, consumer));
        assert_eq!(old.target().id(), first.id());

        feedback.end(PublisherOrigin {
            source: PublicationSource {
                publisher: ConnectionId::from_bytes([9; 16]),
                ..origin.source
            },
            ..origin
        });
        assert!(first.is_live());
        let packet = ReversePacket::keyframe(None, KeyframeRequestKind::Pli);
        // Feedback cannot grow the queue or wait on a slow destination.
        let queued = (0..1024).take_while(|_| old.try_send(packet)).count();
        assert!((1..1024).contains(&queued));
        assert!(rx.try_recv().is_ok());
        assert!(old.try_send(packet));
        feedback.end(origin);
        while rx.try_recv().is_ok() {}
        assert!(!old.try_send(packet));

        let (replacement, installed) = stage(&mut feedback, 3);
        installed.send(()).unwrap();
        assert_ne!(replacement.id(), first.id());
        assert!(replacement.is_live());
        let ready = feedback.take_ready();
        assert_eq!(ready.len(), 2);
        assert!(ready.iter().all(|(_, update)| {
            matches!(update, LocalFeedbackUpdate::Bind(sender) if sender.target().id() == replacement.id())
        }));
    }
}
