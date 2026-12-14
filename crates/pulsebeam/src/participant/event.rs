use super::reverse::ReversePacket;
use crate::entity::PublicationKey;
use crate::keys::TrackHandle;
use crate::track::{Track, TrackMeta};

#[cfg(test)]
pub(crate) struct FabricPublication {
    pub source: crate::shard::router::FabricSourceHandle,
    pub arrival: pulsebeam_runtime::time::Instant,
    pub sequence: u64,
    pub packet: crate::route::fabric::local::OwnedPacket,
}

pub(crate) trait ParticipantSink {
    fn connected(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        source_shard: crate::id::ShardId,
    );
    fn activate_track(&mut self, track: TrackMeta);
    fn deactivate_track(&mut self, track: TrackMeta);
    fn publish_track(&mut self, track: Track);
    fn unpublish_track(&mut self, meta: TrackMeta);
    // The caller must fence local execution before requesting the compiled-plan cutoff.
    fn unpublish_owned_track(&mut self, meta: TrackMeta, reference: u64);
    fn set_owned_subscription(
        &mut self,
        reference: u64,
        source_room: crate::entity::ProjectRoomKey,
        track: crate::entity::PublicationKey,
        enabled: bool,
    );
    fn unsubscribe_owned(&mut self, reference: u64, source_room: crate::entity::ProjectRoomKey);
    fn request_reverse(&mut self, stream: TrackHandle, packet: ReversePacket);
    fn request_fabric_refresh(&mut self, scope: pulsebeam_rtc::MediaScope);
    fn exit(&mut self);

    #[cfg(test)]
    fn publish_fabric_packet(&mut self, publication: FabricPublication);
    fn relay_direct_data(
        &mut self,
        source: crate::shard::router::FabricSourceHandle,
        packet: &crate::fabric::SharedPacket,
    );
    fn publish_fabric_media(
        &mut self,
        source: crate::shard::router::FabricSourceHandle,
        now: pulsebeam_runtime::time::Instant,
        input: crate::rtp::fabric_ingress::MediaIngress<'_>,
    ) -> Result<(), crate::route::fabric::local::Rejection>;
    fn media_clock(&self) -> Option<&crate::clock::reference::ShardClock> {
        None
    }

    fn observe_fabric_sender_report(
        &mut self,
        _source: crate::shard::router::FabricSourceHandle,
        _now: pulsebeam_runtime::time::Instant,
        _report: pulsebeam_rtc::SenderReport,
    ) {
    }
    fn fence_fabric_source(&mut self, source: crate::shard::router::FabricSourceHandle);
    fn stage_fabric_receiver(&mut self, work: crate::control::native::Preparation);
    fn stage_local_rtp_receiver(&mut self, reference: u64);
    fn stage_fabric_publisher(
        &mut self,
        work: crate::control::native::Preparation,
        publication: PublicationKey,
    );
}

#[cfg(test)]
pub mod test_utils {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    #[derive(Debug, Default)]
    pub struct MockParticipantSink {
        pub connected_calls: Vec<(
            std::net::SocketAddr,
            std::net::SocketAddr,
            crate::id::ShardId,
        )>,
        pub activate_track_calls: Vec<TrackMeta>,
        pub deactivate_track_calls: Vec<TrackMeta>,
        pub publish_track_calls: Vec<PublicationKey>,
        pub unpublish_track_calls: Vec<PublicationKey>,
        pub owned_subscriptions: Vec<(u64, PublicationKey, bool)>,
        pub owned_unsubscribes: Vec<u64>,
        pub reverse_requests: Vec<TrackHandle>,
        pub reverse_packets: Vec<ReversePacket>,
        pub exit_count: usize,
        pub fabric_media: Vec<(crate::shard::router::FabricSourceHandle, usize)>,
        pub fabric_publications: Vec<(crate::control::native::Preparation, PublicationKey)>,
    }

    impl MockParticipantSink {
        pub fn new() -> Self {
            Self::default()
        }
    }

    impl ParticipantSink for MockParticipantSink {
        fn connected(
            &mut self,
            source: std::net::SocketAddr,
            destination: std::net::SocketAddr,
            source_shard: crate::id::ShardId,
        ) {
            self.connected_calls
                .push((source, destination, source_shard));
        }

        fn activate_track(&mut self, track: TrackMeta) {
            self.activate_track_calls.push(track);
        }

        fn deactivate_track(&mut self, track: TrackMeta) {
            self.deactivate_track_calls.push(track);
        }

        fn publish_track(&mut self, track: Track) {
            self.publish_track_calls.push(track.id());
        }

        fn unpublish_track(&mut self, meta: TrackMeta) {
            self.unpublish_track_calls.push(meta.id);
        }

        fn unpublish_owned_track(&mut self, meta: TrackMeta, _reference: u64) {
            self.unpublish_track(meta);
        }

        fn set_owned_subscription(
            &mut self,
            reference: u64,
            _source_room: crate::entity::ProjectRoomKey,
            track: PublicationKey,
            enabled: bool,
        ) {
            self.owned_subscriptions.push((reference, track, enabled));
        }
        fn unsubscribe_owned(
            &mut self,
            reference: u64,
            _source_room: crate::entity::ProjectRoomKey,
        ) {
            self.owned_unsubscribes.push(reference);
        }

        fn request_fabric_refresh(&mut self, _scope: pulsebeam_rtc::MediaScope) {}

        fn request_reverse(&mut self, stream: TrackHandle, packet: ReversePacket) {
            self.reverse_requests.push(stream);
            self.reverse_packets.push(packet);
        }

        fn exit(&mut self) {
            self.exit_count = self.exit_count.saturating_add(1);
        }

        fn publish_fabric_packet(&mut self, _publication: FabricPublication) {
            panic!("Fabric publications need a shard-owned sink");
        }

        fn relay_direct_data(
            &mut self,
            _source: crate::shard::router::FabricSourceHandle,
            _packet: &crate::fabric::SharedPacket,
        ) {
        }

        fn publish_fabric_media(
            &mut self,
            source: crate::shard::router::FabricSourceHandle,
            _now: pulsebeam_runtime::time::Instant,
            input: crate::rtp::fabric_ingress::MediaIngress<'_>,
        ) -> Result<(), crate::route::fabric::local::Rejection> {
            if let pulsebeam_core::fabric::media_source::Input::Media(media) = input.input() {
                self.fabric_media.push((source, media.payload.len()));
            }
            Ok(())
        }

        fn fence_fabric_source(&mut self, _source: crate::shard::router::FabricSourceHandle) {
            panic!("Fabric publications need a shard-owned sink");
        }

        fn stage_fabric_receiver(&mut self, _work: crate::control::native::Preparation) {}

        fn stage_local_rtp_receiver(&mut self, _reference: u64) {}

        fn stage_fabric_publisher(
            &mut self,
            work: crate::control::native::Preparation,
            publication: PublicationKey,
        ) {
            self.fabric_publications.push((work, publication));
        }
    }
}
