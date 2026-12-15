use std::collections::VecDeque;

use super::worker::ShardEvent;
use crate::entity::{ConnectionId, ParticipantId};
use crate::participant::event::ParticipantSink;
use crate::track::{Track, TrackMeta};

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
        assert!(
            matches!(events.pop_front(), Some(ShardEvent::OwnedSubscriptionSet { connection_id: actual, request }) if actual == connection_id && request.track == publication)
        );
        assert!(
            matches!(events.pop_front(), Some(ShardEvent::ParticipantClosed { participant, connection_id: actual }) if participant == id && actual == connection_id)
        );
        assert!(events.is_empty());
    }
}
