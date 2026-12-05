use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::sync::oneshot;

use crate::{
    entity::{ProjectRoomKey, PublicationKey},
    fabric_node::{
        fabric_owner::{FabricOwnerSender, FeedbackAdmission, LocalFeedback},
        feedback::{FeedbackLease, FeedbackOriginId, FeedbackSender, FeedbackTarget},
    },
    route::RoutePartition,
};

use super::PublisherOrigin;

type OriginKey = (RoutePartition, ProjectRoomKey, PublicationKey);

impl PublisherOrigin {
    fn key(self) -> OriginKey {
        (self.origin, self.room, self.source.publication)
    }
}

#[derive(Default)]
pub(in crate::control) struct PublisherFeedback {
    origins: HashMap<OriginKey, Registration>,
    pending: BTreeMap<u64, Pending>,
    last_attempt: u64,
}

struct Registration {
    lease: FeedbackLease,
    sender: Option<FeedbackSender>,
}

struct Pending {
    key: OriginKey,
    install: Option<Installation>,
    consumers: BTreeMap<RoutePartition, Consumer>,
}

type Installation = Pin<Box<dyn Future<Output = Option<FeedbackSender>> + Send>>;

struct Consumer {
    after: u64,
    phase: Phase,
}

enum Phase {
    Await(FeedbackAdmission),
    Awaited,
    Bind(FeedbackAdmission),
}

impl Consumer {
    fn poll(
        &mut self,
        shard: RoutePartition,
        owner: &FabricOwnerSender,
        sender: Option<&FeedbackSender>,
        cx: &mut Context<'_>,
    ) -> bool {
        if let Phase::Await(admission) = &mut self.phase {
            match admission.as_mut().poll(cx) {
                Poll::Pending => return false,
                Poll::Ready(false) => return true, // The exact resident is gone.
                Poll::Ready(true) => self.phase = Phase::Awaited,
            }
        }
        if matches!(self.phase, Phase::Awaited)
            && let Some(sender) = sender
        {
            self.phase = Phase::Bind(owner.send_feedback(
                shard,
                self.after,
                LocalFeedback::Bind(sender.clone()),
            ));
        }
        if let Phase::Bind(admission) = &mut self.phase {
            admission.as_mut().poll(cx).is_ready()
        } else {
            false
        }
    }
}

impl PublisherFeedback {
    pub(in crate::control) fn demand(
        &mut self,
        publisher: PublisherOrigin,
        consumer: RoutePartition,
        after: u64,
        owner: &FabricOwnerSender,
    ) {
        let key = publisher.key();
        if consumer == publisher.origin
            && self.origins.get(&key).is_none_or(|entry| {
                entry.lease.0.id().source != publisher.source || !entry.lease.0.is_live()
            })
        {
            self.last_attempt = self.last_attempt.checked_add(1).unwrap_or_else(|| {
                pulsebeam_runtime::fatal!("publisher feedback attempt exhausted")
            });
            let target = FeedbackTarget::new(FeedbackOriginId {
                source: publisher.source,
                shard: publisher.origin,
                serial: self.last_attempt,
            });
            let (applied, install) = oneshot::channel();
            let admission = owner.send_feedback(
                consumer,
                after,
                LocalFeedback::Install {
                    target: target.clone(),
                    applied,
                },
            );
            if let Some(replaced) = self.origins.insert(
                key,
                Registration {
                    lease: FeedbackLease(target),
                    sender: None,
                },
            ) {
                self.pending.remove(&replaced.lease.0.id().serial);
            }
            self.pending.insert(
                self.last_attempt,
                Pending {
                    key,
                    install: Some(Box::pin(async move {
                        if admission.await {
                            install.await.ok()
                        } else {
                            None
                        }
                    })),
                    consumers: BTreeMap::new(),
                },
            );
        }
        let Some(entry) = self.origins.get(&key) else {
            return;
        };
        let target = &entry.lease.0;
        if target.id().source != publisher.source || !target.is_live() {
            return;
        }
        // Coalesce by publication attempt and resident rather than queueing
        // retries. A newer demand supersedes the old residence's pending work.
        let consumers = &mut self
            .pending
            .entry(target.id().serial)
            .or_insert_with(|| Pending {
                key,
                install: None,
                consumers: BTreeMap::new(),
            })
            .consumers;
        if consumers
            .get(&consumer)
            .is_none_or(|held| held.after < after)
        {
            consumers.insert(
                consumer,
                Consumer {
                    after,
                    phase: Phase::Await(owner.send_feedback(
                        consumer,
                        after,
                        LocalFeedback::Await(target.clone()),
                    )),
                },
            );
        }
    }

    pub(in crate::control) fn end(&mut self, publisher: PublisherOrigin) {
        let key = publisher.key();
        if let Some(entry) = self.origins.get(&key)
            && entry.lease.0.id().source == publisher.source
        {
            self.pending.remove(&entry.lease.0.id().serial);
            self.origins.remove(&key);
        }
    }

    pub(in crate::control) fn poll(&mut self, owners: &[FabricOwnerSender], cx: &mut Context<'_>) {
        self.pending.retain(|_, pending| {
            let key = &pending.key;
            let Some(entry) = self.origins.get_mut(key) else {
                return false;
            };
            let target = &entry.lease.0;
            if !target.is_live() {
                self.origins.remove(key);
                return false;
            }
            if let Some(install) = &mut pending.install
                && let Poll::Ready(result) = install.as_mut().poll(cx)
            {
                let Some(sender) =
                    result.filter(|sender| target.id() == sender.target().id() && target.is_live())
                else {
                    self.origins.remove(key);
                    return false;
                };
                entry.sender = Some(sender);
                pending.install = None;
            }
            pending.consumers.retain(|&shard, consumer| {
                owners
                    .get(shard.index())
                    .is_some_and(|owner| !consumer.poll(shard, owner, entry.sender.as_ref(), cx))
            });
            pending.install.is_some() || !pending.consumers.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Wake, Waker},
    };

    use super::*;
    use crate::{
        entity::{ConnectionId, RoomId, TrackKind},
        fabric_node::{
            fabric_owner::{self, FabricOwnerReceiver},
            feedback::channel,
        },
        media::KeyframeRequestKind,
        participant::reverse::ReversePacket,
        route::publication::PublicationSource,
    };

    #[derive(Default)]
    struct CapacityWake(AtomicBool);

    impl Wake for CapacityWake {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn take_at(
        owner: &mut FabricOwnerReceiver,
        shard: RoutePartition,
        after: u64,
    ) -> LocalFeedback {
        let (resident, frontier, request) = owner.take_feedback().unwrap();
        assert_eq!((resident, frontier), (shard, after));
        request
    }

    #[test]
    fn publisher_feedback_waits_for_install_and_revokes_exact_attempt() {
        let shard = RoutePartition::new(0);
        let consumer = RoutePartition::new(1);
        let (origin_owner, mut origin_rx) = fabric_owner::channel();
        let (consumer_owner, mut consumer_rx) = fabric_owner::channel();
        let owners = [origin_owner, consumer_owner];
        let (port, mut rx) = channel();
        let mut feedback = PublisherFeedback::default();
        let track = crate::keys::TrackHandle::default();
        let publisher = ConnectionId::from_bytes([3; 16]);
        let origin = PublisherOrigin {
            origin: shard,
            room: ProjectRoomKey::fixture(RoomId::new("room").unwrap()),
            source: PublicationSource {
                publication: publisher.fixture_publication(TrackKind::Video, "camera"),
                publisher,
            },
        };
        let waker = Arc::new(CapacityWake::default());
        let notify = Waker::from(waker.clone());
        let mut cx = Context::from_waker(&notify);
        let demand = |feedback: &mut PublisherFeedback,
                      cx: &mut Context<'_>,
                      origin_rx: &mut FabricOwnerReceiver,
                      consumer_rx: &mut FabricOwnerReceiver,
                      after| {
            feedback.demand(origin, shard, after, &owners[0]);
            feedback.demand(origin, consumer, after + 1, &owners[1]);
            feedback.poll(&owners, cx);
            let LocalFeedback::Install { target, applied } = take_at(origin_rx, shard, after)
            else {
                panic!("expected install at the origin");
            };
            for request in [
                take_at(origin_rx, shard, after),
                take_at(consumer_rx, consumer, after + 1),
            ] {
                assert!(
                    matches!(request, LocalFeedback::Await(waiting) if waiting.id() == target.id())
                );
            }
            assert!(origin_rx.take_feedback().is_none());
            assert!(consumer_rx.take_feedback().is_none());
            (target, applied)
        };

        let (cancelled, late_ack) =
            demand(&mut feedback, &mut cx, &mut origin_rx, &mut consumer_rx, 1);
        feedback.end(origin);
        assert!(!cancelled.is_live());
        assert!(late_ack.send(port.bind(track, cancelled)).is_err());
        let (first, installed) =
            demand(&mut feedback, &mut cx, &mut origin_rx, &mut consumer_rx, 3);

        // Fill the consumer mailbox after its await but before acknowledging
        // installation. Its bind must survive Full without blocking the origin.
        let mut queued = 0;
        for _ in 0..1024 {
            let mut filler =
                owners[1].send_feedback(consumer, 0, LocalFeedback::Await(first.clone()));
            if filler.as_mut().poll(&mut cx).is_pending() {
                break;
            }
            queued += 1;
        }
        assert!((1..1024).contains(&queued));
        installed.send(port.bind(track, first.clone())).unwrap();
        feedback.poll(&owners, &mut cx);
        assert!(matches!(
            take_at(&mut origin_rx, shard, 3),
            LocalFeedback::Bind(_)
        ));
        assert!(!feedback.pending.is_empty());
        waker.0.store(false, Ordering::Relaxed);
        assert!(matches!(
            take_at(&mut consumer_rx, consumer, 0),
            LocalFeedback::Await(_)
        ));
        assert!(
            waker.0.load(Ordering::Relaxed),
            "capacity wakes the pending bind"
        );
        feedback.poll(&owners, &mut cx);
        for _ in 1..queued {
            assert!(matches!(
                take_at(&mut consumer_rx, consumer, 0),
                LocalFeedback::Await(_)
            ));
        }
        let LocalFeedback::Bind(old) = take_at(&mut consumer_rx, consumer, 4) else {
            panic!("live bind must be admitted on capacity");
        };
        assert_eq!(old.target().id(), first.id());
        assert!(feedback.pending.is_empty());

        feedback.end(PublisherOrigin {
            source: PublicationSource {
                publisher: ConnectionId::from_bytes([9; 16]),
                ..origin.source
            },
            ..origin
        });
        assert!(first.is_live());
        let packet = ReversePacket::keyframe(None, KeyframeRequestKind::Pli);
        let queued = (0..1024).take_while(|_| old.try_send(packet)).count();
        assert!((1..1024).contains(&queued));
        assert_eq!(rx.try_take_fixture(), Some(packet));
        assert!(old.try_send(packet));
        feedback.end(origin);
        while rx.try_take_fixture().is_some() {}
        assert!(!old.try_send(packet));

        let (replacement, installed) =
            demand(&mut feedback, &mut cx, &mut origin_rx, &mut consumer_rx, 5);
        installed
            .send(port.bind(track, replacement.clone()))
            .unwrap();
        assert_ne!(replacement.id(), first.id());
        feedback.poll(&owners, &mut cx);
        for request in [
            take_at(&mut origin_rx, shard, 5),
            take_at(&mut consumer_rx, consumer, 6),
        ] {
            assert!(
                matches!(request, LocalFeedback::Bind(sender) if sender.target().id() == replacement.id())
            );
        }
    }
}
