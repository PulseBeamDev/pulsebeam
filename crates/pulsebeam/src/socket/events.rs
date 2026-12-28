use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll, ready},
};

use crate::SocketId;
use crate::entity::{ConnectionId, ParticipantId};
use crate::track::{Track, TrackMeta};

pub(crate) const ENDPOINT_EVENT_CAPACITY: usize = 65_536;
pub(crate) const ENDPOINT_EVENT_BUDGET: usize = 1024;
pub(crate) type EndpointReport = (crate::entity::ConnectionId, EndpointEvent);

/// Observations from a single endpoint lifetime.
#[derive(Debug)]
pub(crate) enum EndpointEvent {
    LocalFabricRtpSourceReady {
        meta: crate::track::TrackMeta,
        encoding: pulsebeam_endpoint::client::ingress::RtpSourceEncoding,
        source: crate::fabric::Source,
    },
    TransportAuthenticated {
        flow: super::demux::UdpFlow,
        source_socket: SocketId,
    },
    ParticipantClosed {
        participant: ParticipantId,
    },
    OwnedSubscriptionSet {
        request: crate::control::topology::OwnedSubscription,
    },
    OwnedSubscriptionRemoved {
        source_room: crate::entity::ProjectRoomKey,
        subscriber: ParticipantId,
        reference: u64,
    },
    TrackPublished(Track),
    TrackUnpublished(crate::track::TrackMeta),
    OwnedTrackUnpublished {
        meta: crate::track::TrackMeta,
        reference: u64,
    },
}

type PendingEvent =
    Pin<Box<dyn Future<Output = Result<(), pulsebeam_queue::SendError<EndpointReport>>> + Send>>;

pub(super) struct EventPort {
    origin: ConnectionId,
    tx: pulsebeam_queue::Sender<EndpointReport>,
    blocked: Option<PendingEvent>,
}

impl EventPort {
    pub(super) fn new(origin: ConnectionId, tx: pulsebeam_queue::Sender<EndpointReport>) -> Self {
        Self {
            origin,
            tx,
            blocked: None,
        }
    }

    pub(super) fn cancel_pending(&mut self) {
        self.blocked = None;
    }
    pub(super) fn poll_flush(
        &mut self,
        cx: &mut Context<'_>,
        events: &mut VecDeque<EndpointEvent>,
    ) -> Poll<std::io::Result<()>> {
        use pulsebeam_queue::TrySendError;
        for _ in 0..ENDPOINT_EVENT_BUDGET {
            if let Some(send) = &mut self.blocked {
                ready!(send.as_mut().poll(cx)).map_err(|_| std::io::ErrorKind::BrokenPipe)?;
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
                    return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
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
    events: &'a mut VecDeque<EndpointEvent>,
}

impl<'a> PipelineSinkRef<'a> {
    pub(crate) fn new(
        events: &'a mut VecDeque<EndpointEvent>,
        owner: &crate::participant::Connection,
    ) -> Self {
        Self {
            id: owner.participant_id,
            connection_id: owner.connection_id,
            events,
        }
    }

    #[inline]
    pub(crate) fn connected(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        source_socket: crate::SocketId,
    ) {
        self.events
            .push_back(EndpointEvent::TransportAuthenticated {
                flow: super::demux::UdpFlow {
                    source,
                    destination,
                },
                source_socket,
            });
    }

    #[inline]
    pub(crate) fn publish_track(&mut self, track: Track) {
        debug_assert_eq!(track.meta().origin, self.id);
        debug_assert_eq!(track.meta().connection_id, self.connection_id);
        self.events.push_back(EndpointEvent::TrackPublished(track));
    }

    #[inline]
    pub(crate) fn unpublish_track(&mut self, meta: TrackMeta) {
        debug_assert_eq!(meta.origin, self.id);
        debug_assert_eq!(meta.connection_id, self.connection_id);
        self.events.push_back(EndpointEvent::TrackUnpublished(meta));
    }

    #[inline]
    pub(crate) fn unpublish_owned_track(&mut self, meta: TrackMeta, reference: u64) {
        debug_assert_eq!(meta.origin, self.id);
        debug_assert_eq!(meta.connection_id, self.connection_id);
        self.events
            .push_back(EndpointEvent::OwnedTrackUnpublished { meta, reference });
    }

    pub(crate) fn set_owned_subscription(
        &mut self,
        reference: u64,
        source_room: crate::entity::ProjectRoomKey,
        track: crate::entity::PublicationKey,
        lifetime: crate::keys::PublicationLifetime,
        enabled: bool,
    ) {
        self.events.push_back(EndpointEvent::OwnedSubscriptionSet {
            request: crate::control::topology::OwnedSubscription {
                source_room,
                subscriber: self.id,
                reference,
                track,
                lifetime,
                enabled,
            },
        });
    }

    pub(crate) fn unsubscribe_owned(
        &mut self,
        reference: u64,
        source_room: crate::entity::ProjectRoomKey,
    ) {
        self.events
            .push_back(EndpointEvent::OwnedSubscriptionRemoved {
                source_room,
                subscriber: self.id,
                reference,
            });
    }

    #[inline]
    pub(crate) fn exit(&mut self) {
        self.events.push_back(EndpointEvent::ParticipantClosed {
            participant: self.id,
        });
    }

    pub(crate) fn source_ready(
        &mut self,
        meta: TrackMeta,
        encoding: pulsebeam_endpoint::client::ingress::RtpSourceEncoding,
        source: crate::fabric::Source,
    ) {
        self.events
            .push_back(EndpointEvent::LocalFabricRtpSourceReady {
                meta,
                encoding,
                source,
            });
    }
}

#[cfg(test)]
impl PipelineSinkRef<'_> {
    pub(crate) fn published(&self) -> Vec<crate::entity::PublicationKey> {
        self.events
            .iter()
            .filter_map(|event| match event {
                EndpointEvent::TrackPublished(track) => Some(track.id()),
                _ => None,
            })
            .collect()
    }
    pub(crate) fn unpublished(&self) -> Vec<crate::entity::PublicationKey> {
        self.events
            .iter()
            .filter_map(|event| match event {
                EndpointEvent::TrackUnpublished(meta)
                | EndpointEvent::OwnedTrackUnpublished { meta, .. } => Some(meta.id),
                _ => None,
            })
            .collect()
    }
    pub(crate) fn owned_subscriptions(&self) -> Vec<(u64, crate::entity::PublicationKey, bool)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                EndpointEvent::OwnedSubscriptionSet { request } => {
                    Some((request.reference, request.track, request.enabled))
                }
                _ => None,
            })
            .collect()
    }
    pub(crate) fn owned_unsubscribes(&self) -> Vec<u64> {
        self.events
            .iter()
            .filter_map(|event| match event {
                EndpointEvent::OwnedSubscriptionRemoved { reference, .. } => Some(*reference),
                _ => None,
            })
            .collect()
    }
    pub(crate) fn authenticated(
        &self,
    ) -> Vec<(std::net::SocketAddr, std::net::SocketAddr, SocketId)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                EndpointEvent::TransportAuthenticated {
                    flow,
                    source_socket,
                } => Some((flow.source, flow.destination, *source_socket)),
                _ => None,
            })
            .collect()
    }
    pub(crate) fn exit_count(&self) -> usize {
        self.events
            .iter()
            .filter(|event| matches!(event, EndpointEvent::ParticipantClosed { .. }))
            .count()
    }
    pub(crate) fn has_sources(&self) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event, EndpointEvent::LocalFabricRtpSourceReady { .. }))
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
        let publication = crate::entity::fixture_publication(
            connection_id,
            crate::entity::TrackKind::Audio,
            "voice",
        );
        sink.set_owned_subscription(
            1,
            crate::entity::ProjectRoomKey::fixture(crate::entity::RoomId::new("room").unwrap()),
            publication,
            crate::keys::PublicationLifetime(1),
            true,
        );
        sink.exit();
        let (tx, mut rx) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let mut port = EventPort::new(connection_id, tx);
        let woke = std::sync::Arc::new(Wakes::default());
        let waker = std::task::Waker::from(woke.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(port.poll_flush(&mut cx, &mut events).is_pending());
        assert_eq!(woke.0.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(
            matches!(rx.try_recv(), Ok((actual, EndpointEvent::OwnedSubscriptionSet { request })) if actual == connection_id && request.track == publication)
        );
        assert!(woke.0.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert!(matches!(
            port.poll_flush(&mut cx, &mut events),
            Poll::Ready(Ok(()))
        ));
        assert!(
            matches!(rx.try_recv(), Ok((actual, EndpointEvent::ParticipantClosed { participant })) if participant == id && actual == connection_id)
        );
        assert!(rx.try_recv().is_err());
        assert!(events.is_empty());
    }
}
