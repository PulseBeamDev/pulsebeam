use std::collections::VecDeque;

use super::routing_port::RoutingFact;
use crate::entity::{ConnectionId, ParticipantId};
use crate::keys::ParticipantHandle;
use crate::keys::TrackHandle;
#[cfg(test)]
use crate::participant::event::FabricPublication;
use crate::participant::event::{
    DataPublisherInput, FabricSubscriberFeedback, ParticipantSink, PublisherInput,
    PublisherInputKind,
};
use crate::participant::reverse::ReversePacket;
use crate::track::{Track, TrackMeta};

/// The shard-local binding of the participant emitting into the pipeline.
///
/// A sink is built per participant in the dirty loop, which already holds
/// both the handle and stable identity, so carrying both costs nothing and
/// lets hot events use the handle while lifecycle events keep using the ID.
#[derive(Clone, Copy)]
pub(crate) struct ParticipantBinding {
    pub participant_id: ParticipantId,
    pub connection_id: ConnectionId,
    pub handle: ParticipantHandle,
}

pub enum ParticipantEvent {
    Binding(ParticipantBindingEvent),
    Lifecycle(ParticipantLifecycleEvent),
    Control(RoutingFact),
    Internal(ShardInternalEvent),
}

pub enum ParticipantBindingEvent {
    Activated {
        subscriber: ParticipantId,
        connection_id: ConnectionId,
        track: TrackMeta,
    },
    Deactivated {
        subscriber: ParticipantId,
        connection_id: ConnectionId,
        track: TrackMeta,
    },
}

pub enum ParticipantLifecycleEvent {
    Connected {
        participant_key: ParticipantHandle,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        source_shard: crate::route::RoutePartition,
    },
    Exited {
        participant_id: ParticipantId,
        connection_id: ConnectionId,
    },
}

pub enum ShardInternalEvent {
    FabricSubscriberFeedback {
        destination: ParticipantHandle,
        feedback: FabricSubscriberFeedback,
    },
    StageFabricReceiver {
        receiver: ParticipantHandle,
        stage: Box<crate::participant::data_fabric::ReceiverStage>,
    },
    StageLocalRtpReceiver {
        receiver: ParticipantHandle,
        fact: crate::participant::event::ReadyRtpReceiver,
    },
    StageFabricPublisher {
        publisher: ParticipantHandle,
        stage: Box<crate::participant::data_fabric::PublisherStage>,
    },
    SettleFabricPublisher {
        publisher: ParticipantHandle,
        settlement: Box<crate::participant::data_fabric::PublisherSettlement>,
    },
    FenceFabricSource {
        publisher: ParticipantHandle,
        source: crate::fabric_node::router::FabricSourceHandle,
    },
    FabricReaderRefresh {
        destination: ParticipantHandle,
        branch: crate::fabric_node::router::FabricLocalBranch,
    },
    ReverseRequested {
        stream: TrackHandle,
        packet: ReversePacket,
    },
}

pub(super) enum QueuedPublication {
    #[cfg(test)]
    Fabric {
        publisher: ParticipantHandle,
        publication: FabricPublication,
    },
    Publisher {
        publisher: ParticipantHandle,
        input: PublisherInput,
        data_time: crate::participant::data_fabric::DataTime,
        reference: Option<crate::clock::reference::Estimate>,
    },
    FabricMedia {
        publisher: ParticipantHandle,
        source: crate::fabric_node::router::FabricSourceHandle,
        input: crate::rtp::fabric_ingress::MediaIngress,
    },
}

pub(crate) struct EventPipeline {
    participant_events: VecDeque<ParticipantEvent>,
    track_queue: VecDeque<QueuedPublication>,
    shard_events: VecDeque<RoutingFact>,
    packet_capacity: usize,
}

impl EventPipeline {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            participant_events: VecDeque::with_capacity(cap),
            track_queue: VecDeque::with_capacity(cap),
            shard_events: VecDeque::with_capacity(cap),
            packet_capacity: cap,
        }
    }

    pub(crate) fn new_bounded(packet_capacity: usize) -> Self {
        Self {
            participant_events: VecDeque::new(),
            track_queue: VecDeque::new(),
            shard_events: VecDeque::new(),
            packet_capacity,
        }
    }

    pub fn participant_sink(&mut self, who: ParticipantBinding) -> PipelineSinkRef<'_> {
        PipelineSinkRef {
            id: who.participant_id,
            connection_id: who.connection_id,
            key: who.handle,
            pipeline: self,
            data_time: Default::default(),
            media_clock: None,
        }
    }

    pub(super) fn absorb_registered_rtc_output(&mut self, output: &mut Self) {
        self.participant_events
            .extend(output.participant_events.drain(..).filter(|event| {
                !matches!(
                    event,
                    ParticipantEvent::Lifecycle(ParticipantLifecycleEvent::Exited { .. })
                )
            }));
        self.shard_events.append(&mut output.shard_events);
        while let Some(packet) = output.pop_publication() {
            self.push_packet(packet);
        }
    }

    pub(crate) fn settle_fabric_publisher(
        &mut self,
        publisher: ParticipantHandle,
        settlement: crate::participant::data_fabric::PublisherSettlement,
    ) {
        self.participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::SettleFabricPublisher {
                    publisher,
                    settlement: Box::new(settlement),
                },
            ));
    }

    pub(super) fn registered_rtc_closed(&mut self, who: ParticipantBinding) {
        self.participant_events
            .push_back(ParticipantEvent::Lifecycle(
                ParticipantLifecycleEvent::Exited {
                    participant_id: who.participant_id,
                    connection_id: who.connection_id,
                },
            ));
    }

    pub fn pop_participant_event(&mut self) -> Option<ParticipantEvent> {
        self.participant_events.pop_front()
    }

    fn push_packet(&mut self, packet: QueuedPublication) -> bool {
        if self.track_queue.len() >= self.packet_capacity {
            metrics::counter!("routing_drop", "lane" => "packet", "stage" => "pipeline", "origin" => "local").increment(1);
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_drop("packet", "pipeline", "local");
            return false;
        }
        self.track_queue.push_back(packet);
        true
    }

    pub(super) fn push_publisher_data_expectation(
        &mut self,
        expectation: crate::link::routing::PublisherExpectation,
    ) {
        if self.shard_events.len() < self.packet_capacity {
            self.push_shard_event(RoutingFact::PublisherDataExpectation(expectation));
        }
    }

    pub(super) fn push_network_data_repair(
        &mut self,
        event: crate::link::routing::repair::InterestEvent,
    ) {
        if self.shard_events.len() < self.packet_capacity {
            self.push_shard_event(RoutingFact::NetworkDataRepair(Box::new(event)));
        }
    }

    pub(super) fn push_network_media_repair(
        &mut self,
        interest: crate::link::routing::repair::MediaInterest,
    ) {
        if self.shard_events.len() < self.packet_capacity {
            self.push_shard_event(RoutingFact::NetworkMediaRepair(Box::new(interest)));
        }
    }

    pub(super) fn request_fabric_refresh(
        &mut self,
        destination: ParticipantHandle,
        branch: crate::fabric_node::router::FabricLocalBranch,
    ) {
        if self.participant_events.len() < self.packet_capacity {
            self.participant_events
                .push_back(ParticipantEvent::Internal(
                    ShardInternalEvent::FabricReaderRefresh {
                        destination,
                        branch,
                    },
                ));
        }
    }

    pub fn push_shard_event(&mut self, ev: RoutingFact) {
        self.shard_events.push_back(ev);
    }

    pub(super) fn pop_publication(&mut self) -> Option<QueuedPublication> {
        self.track_queue.pop_front()
    }

    pub fn pop_shard_event(&mut self) -> Option<RoutingFact> {
        self.shard_events.pop_front()
    }

    pub fn has_pending(&self) -> bool {
        !self.participant_events.is_empty()
            || !self.track_queue.is_empty()
            || !self.shard_events.is_empty()
    }
}

pub struct PipelineSinkRef<'a> {
    id: ParticipantId,
    connection_id: ConnectionId,
    key: ParticipantHandle,
    pipeline: &'a mut EventPipeline,
    pub(super) data_time: crate::participant::data_fabric::DataTime,
    pub(super) media_clock: Option<&'a crate::clock::reference::Snapshot>,
}

impl<'a> PipelineSinkRef<'a> {
    pub(crate) fn set_clock(
        &mut self,
        data_time: crate::participant::data_fabric::DataTime,
        media_clock: Option<&'a crate::clock::reference::Snapshot>,
    ) {
        self.data_time = data_time;
        self.media_clock = media_clock;
    }
}

impl<'a> ParticipantSink for PipelineSinkRef<'a> {
    fn sender_report_time(
        &self,
        at: pulsebeam_runtime::time::Instant,
    ) -> Option<pulsebeam_rtc::SenderReportTime> {
        self.media_clock?.sender_report_time(at)
    }

    #[inline]
    fn connected(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        source_shard: crate::route::RoutePartition,
    ) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Lifecycle(
                ParticipantLifecycleEvent::Connected {
                    participant_key: self.key,
                    source,
                    destination,
                    source_shard,
                },
            ));
    }

    #[inline]
    fn activate_track(&mut self, track: TrackMeta) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Binding(
                ParticipantBindingEvent::Activated {
                    subscriber: self.id,
                    connection_id: self.connection_id,
                    track,
                },
            ));
    }

    #[inline]
    fn deactivate_track(&mut self, track: TrackMeta) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Binding(
                ParticipantBindingEvent::Deactivated {
                    subscriber: self.id,
                    connection_id: self.connection_id,
                    track,
                },
            ));
    }

    #[inline]
    fn publish_track(&mut self, track: Track) {
        debug_assert_eq!(track.meta().origin, self.id);
        debug_assert_eq!(track.meta().connection_id, self.connection_id);
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Control(RoutingFact::TrackPublished(
                track,
            )));
    }

    #[inline]
    fn unpublish_track(&mut self, meta: TrackMeta) {
        debug_assert_eq!(meta.origin, self.id);
        debug_assert_eq!(meta.connection_id, self.connection_id);
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Control(RoutingFact::TrackUnpublished(
                meta,
            )));
    }

    #[inline]
    fn unpublish_owned_track(&mut self, meta: TrackMeta, reference: u64) {
        debug_assert_eq!(meta.origin, self.id);
        debug_assert_eq!(meta.connection_id, self.connection_id);
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Control(
                RoutingFact::OwnedTrackUnpublished { meta, reference },
            ));
    }

    fn set_owned_subscription(
        &mut self,
        reference: u64,
        source_room: crate::entity::ProjectRoomKey,
        track: crate::entity::PublicationKey,
        enabled: bool,
    ) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Control(
                RoutingFact::OwnedSubscriptionSet {
                    connection_id: self.connection_id,
                    request: crate::control::topology::OwnedSubscription {
                        source_room,
                        subscriber: self.id,
                        reference,
                        track,
                        enabled,
                    },
                },
            ));
    }

    fn unsubscribe_owned(&mut self, reference: u64, source_room: crate::entity::ProjectRoomKey) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Control(
                RoutingFact::OwnedSubscriptionRemoved {
                    source_room,
                    subscriber: self.id,
                    connection_id: self.connection_id,
                    reference,
                },
            ));
    }

    #[inline]
    fn request_fabric_refresh(&mut self, branch: crate::fabric_node::router::FabricLocalBranch) {
        self.pipeline.request_fabric_refresh(self.key, branch);
    }

    fn request_reverse(&mut self, stream: TrackHandle, packet: ReversePacket) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::ReverseRequested { stream, packet },
            ));
    }

    #[inline]
    fn exit(&mut self) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Lifecycle(
                ParticipantLifecycleEvent::Exited {
                    participant_id: self.id,
                    connection_id: self.connection_id,
                },
            ));
    }

    #[inline]
    #[cfg(test)]
    fn publish_fabric_packet(&mut self, publication: FabricPublication) {
        self.pipeline.push_packet(QueuedPublication::Fabric {
            publisher: self.key,
            publication,
        });
    }

    fn publisher_input(&mut self, input: PublisherInput) {
        let reference = if matches!(
            &input.kind,
            PublisherInputKind::Data(_, DataPublisherInput::Clock(_))
        ) {
            self.media_clock.and_then(|clock| clock.at(input.at))
        } else {
            None
        };
        self.pipeline.push_packet(QueuedPublication::Publisher {
            publisher: self.key,
            input,
            data_time: self.data_time,
            reference,
        });
    }

    fn publish_fabric_media(
        &mut self,
        source: crate::fabric_node::router::FabricSourceHandle,
        input: crate::rtp::fabric_ingress::MediaIngress,
    ) {
        self.pipeline.push_packet(QueuedPublication::FabricMedia {
            publisher: self.key,
            source,
            input,
        });
    }

    fn observe_fabric_subscriber(&mut self, feedback: FabricSubscriberFeedback) {
        if self.pipeline.participant_events.len() >= self.pipeline.packet_capacity {
            return;
        }
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::FabricSubscriberFeedback {
                    destination: self.key,
                    feedback,
                },
            ));
    }

    fn stage_fabric_receiver(&mut self, stage: crate::participant::data_fabric::ReceiverStage) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::StageFabricReceiver {
                    receiver: self.key,
                    stage: Box::new(stage),
                },
            ));
    }

    fn stage_local_rtp_receiver(&mut self, fact: crate::participant::event::ReadyRtpReceiver) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::StageLocalRtpReceiver {
                    receiver: self.key,
                    fact,
                },
            ));
    }

    fn stage_fabric_publisher(&mut self, stage: crate::participant::data_fabric::PublisherStage) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::StageFabricPublisher {
                    publisher: self.key,
                    stage: Box::new(stage),
                },
            ));
    }

    fn fence_fabric_source(&mut self, source: crate::fabric_node::router::FabricSourceHandle) {
        self.pipeline
            .participant_events
            .push_back(ParticipantEvent::Internal(
                ShardInternalEvent::FenceFabricSource {
                    publisher: self.key,
                    source,
                },
            ));
    }
}

#[cfg(test)]
mod tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;
    use pulsebeam_core::fabric::{FabricPacket, Header, Profile};

    fn packet(sequence: u32) -> FabricPublication {
        FabricPublication {
            source: Default::default(),
            arrival: pulsebeam_runtime::time::Instant::now(),
            sequence: u64::from(sequence),
            reliable: None,
            packet: FabricPacket::new(
                Header {
                    profile: Profile::Opus,
                    marker: false,
                    sequence,
                    timestamp: 480,
                },
                &[],
                Box::<[u8]>::from([0xf8, 0xff, 0xfe]),
            )
            .unwrap(),
        }
    }

    fn identity() -> ParticipantBinding {
        ParticipantBinding {
            participant_id: crate::entity::fixture_participant_id(),
            connection_id: ConnectionId::new(),
            handle: ParticipantHandle::default(),
        }
    }

    #[test]
    fn every_event_lands_in_its_own_queue() {
        let mut pipeline = EventPipeline::with_capacity(4);
        let who = identity();

        let mut sink = pipeline.participant_sink(who);
        sink.publish_fabric_packet(packet(1));
        sink.exit();

        assert!(
            pipeline.pop_publication().is_some(),
            "RTP went to the track queue"
        );
        assert!(
            pipeline.pop_participant_event().is_some(),
            "lifecycle went to participant events"
        );

        assert!(pipeline.pop_publication().is_none());
        assert!(pipeline.pop_participant_event().is_none());
    }

    #[test]
    fn registered_close_follows_final_path_observation_once() {
        let who = identity();
        let source = "127.0.0.1:2345".parse().unwrap();
        let destination = "127.0.0.1:3456".parse().unwrap();
        let mut final_output = EventPipeline::with_capacity(2);
        let mut sink = final_output.participant_sink(who);
        sink.connected(source, destination, crate::route::RoutePartition::new(0));
        sink.exit();

        let mut pipeline = EventPipeline::with_capacity(2);
        pipeline.absorb_registered_rtc_output(&mut final_output);
        pipeline.registered_rtc_closed(who);
        assert!(pipeline.pop_shard_event().is_none());
        assert!(matches!(
            pipeline.pop_participant_event(),
            Some(ParticipantEvent::Lifecycle(ParticipantLifecycleEvent::Connected {
                source: observed, ..
            })) if observed == source
        ));
        assert!(matches!(
            pipeline.pop_participant_event(),
            Some(ParticipantEvent::Lifecycle(ParticipantLifecycleEvent::Exited {
                connection_id, ..
            })) if connection_id == who.connection_id
        ));
        assert!(pipeline.pop_participant_event().is_none());
    }

    #[test]
    fn exit_carries_the_exact_connection_incarnation() {
        let mut pipeline = EventPipeline::with_capacity(1);
        let who = identity();

        pipeline.participant_sink(who).exit();

        assert!(matches!(
            pipeline.pop_participant_event(),
            Some(ParticipantEvent::Lifecycle(
                ParticipantLifecycleEvent::Exited {
                    participant_id,
                    connection_id,
                }
            )) if participant_id == who.participant_id && connection_id == who.connection_id
        ));
    }

    #[test]
    fn the_publication_queue_bounds_packets_and_preserves_sender_report_order() {
        let mut pipeline = EventPipeline::with_capacity(3);
        let who = identity();
        let mut sink = pipeline.participant_sink(who);
        let at = pulsebeam_runtime::time::Instant::now();
        let report = pulsebeam_rtc::SenderReport {
            arrival: at.into(),
            ssrc: 20,
            ntp_seconds: 3_900_000_000,
            ntp_fraction: 0,
            rtp_timestamp: 480,
        };
        sink.publish_fabric_packet(packet(1));
        sink.publisher_input(PublisherInput {
            source: Default::default(),
            at,
            kind: PublisherInputKind::SenderReport(report),
        });
        sink.publish_fabric_packet(packet(2));
        sink.publish_fabric_packet(packet(3));

        let next = |pipeline: &mut EventPipeline, sequence| {
            assert!(matches!(pipeline.pop_publication(),
                Some(QueuedPublication::Fabric { publication, .. })
                    if publication.sequence == sequence
            ));
        };
        next(&mut pipeline, 1);
        assert!(matches!(pipeline.pop_publication(),
            Some(QueuedPublication::Publisher { publisher, input, .. })
                if publisher == who.handle && input.at == at
                    && matches!(input.kind, PublisherInputKind::SenderReport(observed) if observed == report)
        ));
        next(&mut pipeline, 2);
        assert!(pipeline.pop_publication().is_none());
    }

    /// `has_pending` decides whether the shard loops again, so it has to agree with every queue.
    /// One it does not check is work the shard parks on until something else happens to wake it.
    #[test]
    fn has_pending_agrees_with_every_queue() {
        let who = identity();

        let mut pipeline = EventPipeline::with_capacity(2);
        assert!(!pipeline.has_pending(), "an empty pipeline has no work");

        pipeline.push_shard_event(RoutingFact::ParticipantClosed {
            participant: who.participant_id,
            connection_id: who.connection_id,
        });
        assert!(pipeline.has_pending(), "a shard event is work");
        assert!(pipeline.pop_shard_event().is_some());
        assert!(!pipeline.has_pending());

        pipeline
            .participant_sink(who)
            .publish_fabric_packet(packet(1));
        assert!(pipeline.has_pending(), "so is a Fabric packet");
        assert!(pipeline.pop_publication().is_some());
        assert!(!pipeline.has_pending(), "and draining it clears the flag");
    }
}
