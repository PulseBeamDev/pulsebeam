#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "integration fixtures stop at the first violated protocol invariant"
)]

mod support;

use pulsebeam_rtc::{CloseReason, DataMessage, Output};
use std::time::Duration;
use support::{FixtureCoexistenceEvent, FixtureDataEvent, PeerFixture, control_packet};

#[test]
fn passive_tcp_peer_exchanges_authenticated_rtp_and_channels() {
    let mut fixture = PeerFixture::connected_tcp_datachannels();
    let mut channel = None;
    let mut peer_opened = false;
    while channel.is_none() || !peer_opened {
        match fixture.next_data_event() {
            FixtureDataEvent::ConnectionOpened(opened) => channel = Some(opened),
            FixtureDataEvent::PeerOpened => peer_opened = true,
            _ => {}
        }
    }
    let packet = fixture.send_source(b"tcp-media");
    fixture
        .write_rtp(support::rtp_write(packet, 1))
        .expect("write RTP");
    assert_eq!(fixture.receive_egress().1, b"tcp-media");
    fixture
        .connection
        .send_installed_data(
            fixture.at(),
            channel.expect("opened channel"),
            DataMessage::Binary(control_packet(2, b"tcp-channel")),
        )
        .expect("send TCP data");
    for _ in 0..32 {
        if let FixtureDataEvent::PeerMessage { binary, payload } = fixture.next_data_event() {
            assert!(binary);
            assert_eq!(payload, control_packet(2, b"tcp-channel"));
            return;
        }
    }
    panic!("native TCP peer did not receive its channel message");
}

#[test]
fn queued_control_reply_reaches_peer_during_bounded_graceful_close() {
    let mut fixture = PeerFixture::connected_datachannels();
    let mut channel = None;
    let mut peer_opened = false;
    while channel.is_none() || !peer_opened {
        match fixture.next_data_event() {
            FixtureDataEvent::ConnectionOpened(opened) => channel = Some(opened),
            FixtureDataEvent::PeerOpened => peer_opened = true,
            _ => {}
        }
    }
    let channel = channel.expect("control channel opened");
    fixture
        .connection
        .send_installed_data(
            fixture.at(),
            channel,
            DataMessage::Binary(control_packet(2, b"terminal-control-reply")),
        )
        .expect("send channel message");
    let deadline = fixture.at() + Duration::from_secs(1);
    fixture
        .connection
        .close(fixture.at(), deadline)
        .expect("close gracefully");
    for _ in 0..32 {
        if let FixtureDataEvent::PeerMessage { binary, payload } = fixture.next_data_event() {
            assert!(binary);
            assert_eq!(payload, control_packet(2, b"terminal-control-reply"));
            return;
        }
    }
    panic!("queued control reply was not drained to the connected peer");
}

#[test]
fn negotiated_control_exchanges_bounded_packets_and_fences_close() {
    const LIMIT: usize = 1216;
    let mut fixture = PeerFixture::connected_bounded_udp_datachannels(LIMIT);
    let mut installed = None;
    let mut opened = false;
    while installed.is_none() || !opened {
        match fixture.next_data_event() {
            FixtureDataEvent::ConnectionOpened(token) => installed = Some(token),
            FixtureDataEvent::PeerOpened => opened = true,
            _ => {}
        }
    }
    let installation = installed.expect("opened");
    fixture.assert_native_sctp_dtls13();
    assert!(
        fixture
            .take_udp_payload_peaks()
            .into_iter()
            .all(|size| (1..=LIMIT).contains(&size))
    );
    for body in [&[1][..], &[0xa3; 1024][..]] {
        let request = control_packet(1, body);
        fixture.peer_send(true, &request);
        assert!(
            matches!(fixture.next_data_event(),FixtureDataEvent::ConnectionMessage{channel,message:DataMessage::Binary(bytes)} if channel==installation && bytes==request)
        );
        let response = control_packet(2, body);
        fixture
            .connection
            .send_installed_data(
                fixture.at(),
                installation,
                DataMessage::Binary(response.clone()),
            )
            .expect("bounded reply");
        assert!(
            matches!(fixture.next_data_event(),FixtureDataEvent::PeerMessage{binary:true,payload} if payload==response)
        );
    }
    assert!(
        fixture
            .take_udp_payload_peaks()
            .into_iter()
            .all(|size| (1036..=LIMIT).contains(&size))
    );
    fixture
        .connection
        .cancel_data_channel_installation(fixture.at(), installation)
        .expect("cancel exact channel");
    let (mut local, mut peer) = (0, 0);
    while local == 0 || peer == 0 {
        match fixture.next_data_event() {
            FixtureDataEvent::ConnectionClosed(closed) if closed == installation => local += 1,
            FixtureDataEvent::PeerClosed => peer += 1,
            _ => {}
        }
    }
    assert_eq!((local, peer), (1, 1));
    assert!(
        fixture
            .take_udp_payload_peaks()
            .into_iter()
            .all(|size| size <= LIMIT)
    );
}

#[test]
fn packet_channels_and_rtp_share_service_without_cross_accounting_starvation() {
    let mut fixture = PeerFixture::connected_datachannels();
    let mut channel = None;
    let mut peer_opened = false;
    while channel.is_none() || !peer_opened {
        match fixture.next_data_event() {
            FixtureDataEvent::ConnectionOpened(id) => channel = Some(id),
            FixtureDataEvent::PeerOpened => peer_opened = true,
            _ => {}
        }
    }
    let channel = channel.expect("channel");
    fixture.configure_bottleneck(500_000);
    let packet = fixture.send_source(b"coexistence");
    const COUNT: u64 = 16;
    const REFUSED: u16 = 4;
    fixture.refuse_original_handoffs(1..=REFUSED);
    for index in 0..COUNT {
        let mut write = support::rtp_write(packet.clone(), index + 1);
        write.timestamp = write
            .timestamp
            .wrapping_add(u32::try_from(index).expect("short trace") * 960);
        fixture.write_rtp(write).expect("queue original RTP");
        for part in 0..4 {
            let id = u8::try_from(index * 4 + part).expect("packet index");
            fixture
                .connection
                .send_installed_data(
                    fixture.at(),
                    channel,
                    DataMessage::Binary(control_packet(2, &[id; 1024])),
                )
                .expect("queue full packet");
        }
    }
    let mut rtp = 0;
    let mut data = std::collections::BTreeSet::new();
    let expected_rtp = COUNT.saturating_sub(u64::from(REFUSED));
    while rtp < expected_rtp || data.len() < 64 {
        match fixture.next_coexistence_event() {
            FixtureCoexistenceEvent::Rtp(payload) => {
                assert_eq!(payload, b"coexistence");
                if rtp == 0 {
                    assert!(fixture.handoff_losses_consumed());
                    assert!(
                        fixture
                            .connection
                            .data_channel_queued_payload_bytes(channel.channel())
                            .is_some_and(|bytes| bytes > 0),
                        "RTP did not resume until the SCTP send queue drained"
                    );
                }
                rtp += 1;
            }
            FixtureCoexistenceEvent::Data { binary, payload } => {
                assert!(binary);
                let id = *payload.last().expect("body");
                assert!(id < 64 && data.insert(id));
                assert_eq!(payload, control_packet(2, &[id; 1024]));
            }
        }
    }
    assert_eq!((rtp, data.len()), (expected_rtp, 64));
    let stats = fixture.connection.stats().connection;
    assert!(stats.transmitted_sctp_bytes > stats.transmitted_rtp_bytes);
    assert!(
        stats.rtp_bytes_in_flight
            <= stats
                .transmitted_rtp_bytes
                .saturating_add(stats.transmitted_padding_bytes)
    );

    let at = fixture.at();
    fixture
        .connection
        .send_installed_data(
            at,
            channel,
            DataMessage::Binary(control_packet(2, b"pending")),
        )
        .expect("queue work before closing");
    assert!(fixture.connection.stats().connection.buffered_data_bytes >= b"pending".len());
    fixture.connection.abort();
    assert!(matches!(
        fixture.connection.poll(at),
        Output::Closed(CloseReason::Aborted)
    ));
    assert_eq!(fixture.connection.stats().connection.buffered_data_bytes, 0);
    assert!(matches!(
        fixture.connection.poll(at),
        Output::Idle { next_wakeup: None }
    ));
}
