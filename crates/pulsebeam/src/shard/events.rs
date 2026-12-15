use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll, ready},
};

use super::worker::{SHARD_EVENT_BUDGET, ShardError, ShardEvent, ShardEventMessage};
use crate::entity::{ConnectionId, ParticipantId};
use crate::id::ShardId;
use crate::participant::event::ParticipantSink;
use crate::track::{Track, TrackMeta};

type PendingEvent =
    Pin<Box<dyn Future<Output = Result<(), pulsebeam_queue::SendError<ShardEventMessage>>> + Send>>;

pub(super) struct EventPort {
    origin: ShardId,
    tx: pulsebeam_queue::Sender<ShardEventMessage>,
    blocked: Option<PendingEvent>,
}

impl EventPort {
    pub(super) fn new(origin: ShardId, tx: pulsebeam_queue::Sender<ShardEventMessage>) -> Self {
        Self {
            origin,
            tx,
            blocked: None,
        }
    }

    pub(super) fn poll_flush(
        &mut self,
        cx: &mut Context<'_>,
        events: &mut VecDeque<ShardEvent>,
    ) -> Poll<Result<(), ShardError>> {
        use pulsebeam_queue::TrySendError;
        for _ in 0..SHARD_EVENT_BUDGET {
            if let Some(send) = &mut self.blocked {
                ready!(send.as_mut().poll(cx)).map_err(|_| ShardError::ManagerDisconnected)?;
                self.blocked = None;
                continue;
            }
            let Some(event) = events.pop_front() else {
                return Poll::Ready(Ok(()));
            };
            match self.tx.try_send((self.origin, event)) {
                Ok(()) => {}
                Err(TrySendError::Full(event)) => {
                    let tx = self.tx.clone();
                    self.blocked = Some(Box::pin(async move { tx.send(event).await }));
                }
                Err(TrySendError::Closed(_)) => {
                    return Poll::Ready(Err(ShardError::ManagerDisconnected));
                }
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

pub(crate) struct PipelineSinkRef<'a> {
    id: ParticipantId,
    connection_id: ConnectionId,
    events: &'a mut VecDeque<ShardEvent>,
}

impl<'a> PipelineSinkRef<'a> {
    pub(super) fn new(
        events: &'a mut VecDeque<ShardEvent>,
        owner: &crate::participant::Connection,
    ) -> Self {
        Self {
            id: owner.participant_id,
            connection_id: owner.connection_id,
            events,
        }
    }
}

impl<'a> ParticipantSink for PipelineSinkRef<'a> {
    #[inline]
    fn connected(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        source_shard: crate::id::ShardId,
    ) {
        self.events.push_back(ShardEvent::TransportAuthenticated {
            connection_id: self.connection_id,
            flow: super::demux::UdpFlow {
                source,
                destination,
            },
            source_shard,
        });
    }

    #[inline]
    fn activate_track(&mut self, track: TrackMeta) {
        self.events.push_back(ShardEvent::TrackSubscribed {
            subscriber: self.id,
            connection_id: self.connection_id,
            track,
        });
    }

    #[inline]
    fn deactivate_track(&mut self, track: TrackMeta) {
        self.events.push_back(ShardEvent::TrackUnsubscribed {
            subscriber: self.id,
            connection_id: self.connection_id,
            track,
        });
    }

    #[inline]
    fn publish_track(&mut self, track: Track) {
        debug_assert_eq!(track.meta().origin, self.id);
        debug_assert_eq!(track.meta().connection_id, self.connection_id);
        self.events.push_back(ShardEvent::TrackPublished(track));
    }

    #[inline]
    fn unpublish_track(&mut self, meta: TrackMeta) {
        debug_assert_eq!(meta.origin, self.id);
        debug_assert_eq!(meta.connection_id, self.connection_id);
        self.events.push_back(ShardEvent::TrackUnpublished(meta));
    }

    #[inline]
    fn unpublish_owned_track(&mut self, meta: TrackMeta, reference: u64) {
        debug_assert_eq!(meta.origin, self.id);
        debug_assert_eq!(meta.connection_id, self.connection_id);
        self.events
            .push_back(ShardEvent::OwnedTrackUnpublished { meta, reference });
    }

    fn set_owned_subscription(
        &mut self,
        reference: u64,
        source_room: crate::entity::ProjectRoomKey,
        track: crate::entity::PublicationKey,
        enabled: bool,
    ) {
        self.events.push_back(ShardEvent::OwnedSubscriptionSet {
            connection_id: self.connection_id,
            request: crate::control::topology::OwnedSubscription {
                source_room,
                subscriber: self.id,
                reference,
                track,
                enabled,
            },
        });
    }

    fn unsubscribe_owned(&mut self, reference: u64, source_room: crate::entity::ProjectRoomKey) {
        self.events.push_back(ShardEvent::OwnedSubscriptionRemoved {
            source_room,
            subscriber: self.id,
            connection_id: self.connection_id,
            reference,
        });
    }

    #[inline]
    fn exit(&mut self) {
        self.events.push_back(ShardEvent::ParticipantClosed {
            participant: self.id,
            connection_id: self.connection_id,
        });
    }

    fn source_ready(
        &mut self,
        meta: TrackMeta,
        encoding: crate::route::fabric::RtpSourceEncoding,
        source: crate::fabric::Source,
    ) {
        self.events
            .push_back(ShardEvent::LocalFabricRtpSourceReady {
                meta,
                encoding,
                source,
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Wakes(std::sync::atomic::AtomicUsize);

    impl std::task::Wake for Wakes {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn exit_follows_subscription_with_the_exact_connection_incarnation() {
        let mut events = VecDeque::new();
        let id = crate::entity::fixture_participant_id();
        let connection_id = ConnectionId::new();
        let mut sink = PipelineSinkRef {
            id,
            connection_id,
            events: &mut events,
        };
        let publication =
            connection_id.fixture_publication(crate::entity::TrackKind::Audio, "voice");
        sink.set_owned_subscription(
            1,
            crate::entity::ProjectRoomKey::fixture(crate::entity::RoomId::new("room").unwrap()),
            publication,
            true,
        );
        sink.exit();
        let (tx, mut rx) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let origin = ShardId::new(2);
        let mut port = EventPort::new(origin, tx);
        let woke = std::sync::Arc::new(Wakes::default());
        let waker = std::task::Waker::from(woke.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(port.poll_flush(&mut cx, &mut events).is_pending());
        assert_eq!(woke.0.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(
            matches!(rx.try_recv(), Ok((shard, ShardEvent::OwnedSubscriptionSet { connection_id: actual, request })) if shard == origin && actual == connection_id && request.track == publication)
        );
        assert!(woke.0.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert!(matches!(
            port.poll_flush(&mut cx, &mut events),
            Poll::Ready(Ok(()))
        ));
        assert!(
            matches!(rx.try_recv(), Ok((shard, ShardEvent::ParticipantClosed { participant, connection_id: actual })) if shard == origin && participant == id && actual == connection_id)
        );
        assert!(rx.try_recv().is_err());
        assert!(events.is_empty());
    }
}
