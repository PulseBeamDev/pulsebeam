use super::*;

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
    let config = crate::participant::signaling::web_resource_config().unwrap();
    let installation = connection
        .transport
        .install_data_channel(config.clone())
        .unwrap();
    connection.handle_event(
        now,
        Event::DataChannel(DataChannelEvent::Opened {
            installation,
            config,
        }),
        &mut sink,
    );
    assert!(connection.data_owner(installation).is_none());
    assert_eq!(
        connection.transport.data_channel_installation(installation),
        None
    );
    assert!(sink.published().is_empty());
    assert!(sink.owned_subscriptions().is_empty());
    assert!(connection.disconnect_reason.is_none());
}
