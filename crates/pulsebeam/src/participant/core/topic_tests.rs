use super::*;
use crate::media::{ChannelConfig, Reliability};

#[test]
fn unowned_topic_channels_cannot_create_routes() {
    let (mut connection, _) = Connection::new(
        ConnectionConfig {
            scope: crate::entity::ProjectRoomKey::fixture(entity::RoomId::new("topics").unwrap())
                .into(),
            participant_id: crate::entity::fixture_participant_id(),
            connection_id: entity::ConnectionId::new(),
            profile: SignalingProtocol::Whip,
            authorization_expiry: crate::entity::fixture_authorization_expiry(),
            rtc: crate::control::application_only_test_connection().into(),
            resources: NegotiatedResources::empty_for_test(),
        },
        std::task::Waker::noop().clone(),
    );
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &connection);
    let now = Instant::now();
    for (id, label) in [(1, "v2/latest/pub/chat"), (2, "v2/latest/sub/chat")] {
        let channel = crate::media::ChannelId::from_value(id);
        connection.handle_event(
            now,
            Event::DataChannel(DataChannelEvent::Opened {
                channel,
                config: ChannelConfig {
                    label: label.into(),
                    ordered: false,
                    reliability: Reliability::MaxRetransmits(0),
                    negotiated: false,
                    framing: pulsebeam_rtc::DataChannelFraming::Messages,
                    id: None,
                    priority: pulsebeam_rtc::DataChannelPriority::MEDIUM,
                    protocol: "".into(),
                },
            }),
            &mut sink,
        );
        assert!(!connection.owns_data_channel(channel));
    }
    assert!(sink.published().is_empty());
    assert!(sink.owned_subscriptions().is_empty());
    assert!(connection.disconnect_reason.is_none());
}
