#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_types,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "boundary fixtures intentionally construct exact limit-plus-one values"
)]

mod support;

use pulsebeam_rtc::{AcceptError, ConnectionLimits, DataMessage, WriteError};
use support::{FixtureDataEvent, PeerFixture, rtp_write};

#[test]
fn byte_allowances_respect_native_sctp_buffer_widths() {
    let defaults = ConnectionLimits::default();
    assert_eq!(defaults.validate(), Ok(defaults));
    let large = ConnectionLimits {
        allow_dcep: true,
        max_inbound_data_message_bytes: 32 * 1024 * 1024,
        max_buffered_data_bytes: 128 * 1024 * 1024,
        max_data_runtime_bytes: usize::MAX,
        max_queued_media_bytes: usize::MAX,
        max_retransmission_bytes: usize::MAX,
        max_receive_runtime_bytes: usize::MAX,
        max_send_runtime_bytes: usize::MAX,
        max_sent_history_bytes: usize::MAX,
        max_transport_output_bytes: usize::MAX,
        max_rtp_replay_state_bytes: usize::MAX,
        max_rtcp_replay_state_bytes: usize::MAX,
    };
    assert_eq!(large.validate(), Ok(large));
    for invalid in [
        ConnectionLimits {
            max_inbound_data_message_bytes: usize::MAX,
            ..large
        },
        ConnectionLimits {
            max_buffered_data_bytes: usize::MAX,
            ..large
        },
    ] {
        assert_eq!(invalid.validate(), Err(AcceptError::InvalidConfiguration));
    }
}

#[test]
fn media_queue_admission_is_exact_and_preserves_ownership_and_index_on_retry() {
    let mut source = PeerFixture::connected();
    let mut fixture = PeerFixture::connected_with_media_limit(2);
    let packet = source.send_source(&[0xf8]);
    let mid = fixture.sender_mid.clone();
    for id in 1..=2 {
        fixture
            .connection
            .write_rtp(fixture.at(), &mid, rtp_write(packet.clone(), id))
            .expect("one-byte queue slot");
    }
    let write = rtp_write(packet, 3);
    let storage = write.payload.as_ptr();
    let expected = write.clone();
    let rejected = fixture
        .connection
        .write_rtp(fixture.at(), &mid, write)
        .expect_err("full queue");
    assert_eq!(rejected.reason, WriteError::WouldBlock);
    assert_eq!(rejected.packet, expected);
    assert_eq!(rejected.packet.payload.as_ptr(), storage);
    assert_eq!(
        fixture.connection.stats().senders[0].queued_payload_bytes,
        2
    );
    fixture.drive_for(std::time::Duration::from_millis(50));
    assert_eq!(
        fixture.connection.stats().senders[0].queued_payload_bytes,
        0
    );
    fixture
        .connection
        .write_rtp(fixture.at(), &mid, rejected.packet)
        .expect("retry the original owned index");
    assert_eq!(
        fixture.connection.stats().senders[0].queued_payload_bytes,
        1
    );
    fixture
        .connection
        .discard_pending_rtp(&mid)
        .expect("discard the uncommitted retry");
    assert_eq!(
        fixture.connection.stats().senders[0].queued_payload_bytes,
        0
    );
}

#[test]
fn data_channel_admission_is_independent_of_buffered_payload_backpressure() {
    let limits = ConnectionLimits {
        max_buffered_data_bytes: 1036,
        ..ConnectionLimits::default()
    };
    let mut fixture = PeerFixture::connected_with_limits(limits, true);
    let channel = loop {
        if let FixtureDataEvent::ConnectionOpened(channel) = fixture.next_data_event() {
            break channel;
        }
    };
    fixture
        .connection
        .send_installed_data(
            fixture.at(),
            channel,
            DataMessage::Binary(support::control_packet(2, &[7; 1024])),
        )
        .expect("exact buffer capacity");
    assert_eq!(
        fixture.connection.stats().connection.buffered_data_bytes,
        1036
    );
    let one_more = support::control_packet(2, b"x");
    let storage = one_more.as_ptr();
    let rejected = fixture
        .connection
        .send_installed_data(fixture.at(), channel, DataMessage::Binary(one_more))
        .expect_err("data buffer full");
    assert_eq!(rejected.reason, WriteError::WouldBlock);
    let DataMessage::Binary(payload) = &rejected.message else {
        panic!("message kind preserved");
    };
    assert_eq!(payload.as_ref(), support::control_packet(2, b"x").as_ref());
    assert_eq!(payload.as_ptr(), storage);
    let wire = pulsebeam_rtc::PrimaryRtp::new(7, 102, 1036).expect("primary");
    let config = pulsebeam_rtc::DataChannelConfig {
        id: Some(pulsebeam_rtc::DataChannelId::from_value(2)),
        label: "second".into(),
        protocol: "".into(),
        ordered: false,
        negotiated: true,
        priority: pulsebeam_rtc::DataChannelPriority::MEDIUM,
        reliability: pulsebeam_rtc::DataReliability::MaxRetransmits(0),
        framing: pulsebeam_rtc::DataChannelFraming::Primary(
            pulsebeam_rtc::RtpDirection::Send,
            pulsebeam_rtc::ChannelWire::new(wire, 9, true).expect("channel"),
        ),
    };
    let second = fixture
        .connection
        .install_data_channel(fixture.at(), config)
        .expect("another funded channel is independent of full caller-payload credit");
    assert!(matches!(
        fixture.connection.data_channel_installation(second),
        Some(pulsebeam_rtc::DataChannelInstallationState::Open { .. })
    ));
    fixture.connection.abort();
    let rejected = fixture
        .connection
        .send_installed_data(fixture.at(), channel, rejected.message)
        .expect_err("closed connection");
    assert_eq!(rejected.reason, WriteError::Closed);
    let DataMessage::Binary(payload) = rejected.message else {
        panic!("message kind preserved");
    };
    assert_eq!(payload.as_ref(), support::control_packet(2, b"x").as_ref());
    assert_eq!(payload.as_ptr(), storage);
}
