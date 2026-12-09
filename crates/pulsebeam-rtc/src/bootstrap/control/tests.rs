use std::time::Duration;

use super::*;
use crate::{
    ConnectionEntropy, ConnectionLimits, MID_EXTENSION, NetworkInput, Output, PacketFeedbackKind,
    RtpCapabilities, TransmitKind, TransmitTarget, UdpRtpBootstrap,
};

const CAP: usize = 1_200;
const CONTROL: UdpRtpControl = UdpRtpControl {
    client: [10, 11],
    edge: [12, 13],
    payload_type: 110,
    repair_payload_type: 111,
    mid_extension_id: 42,
};

#[test]
fn control_stream_preserves_payload_and_numbering_through_bounded_srtp() {
    let prepare = |address: &str, seed| {
        UdpRtpBootstrap::prepare(
            vec![address.parse().unwrap()],
            None,
            ConnectionLimits {
                max_queued_media_bytes: 2_000,
                ..Default::default()
            },
            ConnectionEntropy::new([seed; 32]),
        )
        .unwrap()
    };
    let client = prepare("192.0.2.1:50000", 1);
    let edge = prepare("192.0.2.2:41000", 2);
    let client_peer = edge.parameters().clone();
    let edge_peer = client.parameters().clone();
    let caps = || RtpCapabilities {
        feedback: PacketFeedbackKind::Rfc8888,
        codecs: Vec::new(),
        extensions: Default::default(),
        limits: Default::default(),
    };
    let mut now = Instant::now();
    let (mut client, mut send) = client
        .connect_with_control(client_peer, UdpRtpRole::Client, caps(), CONTROL, now)
        .unwrap();
    let (mut edge, recv) = edge
        .connect_with_control(edge_peer, UdpRtpRole::Edge, caps(), CONTROL, now)
        .unwrap();
    send.next_sequence = u64::from(u16::MAX);

    // Two-byte MID layout: base header + extension header + MID (padded) + AEAD tag.
    const OVERHEAD: usize = 12 + 4 + 12 + 16;
    let payload = Bytes::from_static(&[0x11; CAP - OVERHEAD - 2]);
    assert_eq!(
        send.write_payload(&mut client, now, &payload, CAP),
        Err(WriteError::InvalidState),
    );
    assert_eq!(
        send.check_payload(&client, &payload, CAP),
        Err(WriteError::InvalidState)
    );
    let mut connected = 0;
    for _ in 0..100 {
        now += Duration::from_millis(10);
        pump(&mut client, &mut edge, now, |event| {
            if matches!(event, Event::Connected) {
                connected += 1;
            }
        });
        if connected == 2 {
            break;
        }
    }
    assert_eq!(connected, 2);
    // With a one-byte narrower budget, the primary fits but the RTX OSN does not.
    assert_eq!(
        send.check_payload(&client, &payload, CAP - 1),
        Err(WriteError::RtpTooLarge)
    );
    assert_eq!(send.check_payload(&client, &payload, CAP), Ok(()));
    assert_eq!(
        send.write_payload(&mut client, now, &payload, CAP - 1),
        Err(WriteError::RtpTooLarge),
    );
    let first_at = now;
    let initial_ticks =
        u32::try_from(first_at.duration_since(send.clock_origin).as_millis() * 90).unwrap();
    send.initial_timestamp = u32::MAX - initial_ticks;
    send.write_payload(&mut client, now, &payload, CAP).unwrap();
    assert_eq!(
        send.write_payload(&mut client, now, &payload, CAP),
        Err(WriteError::WouldBlock),
    );

    for sequence in [u16::MAX, 0] {
        let mut received = Vec::new();
        let written_at = now;
        for _ in 0..100 {
            now += Duration::from_millis(10);
            pump(&mut client, &mut edge, now, |event| {
                if matches!(event, Event::Rtp { .. }) {
                    received.push(event);
                }
            });
            if !received.is_empty() {
                break;
            }
        }
        let [event @ Event::Rtp { packet, .. }] = received.as_slice() else {
            panic!("expected one RTP packet, received {received:?}");
        };
        assert_eq!(recv.receive_payload(event), Some(&payload));
        assert_eq!(send.receive_payload(event), None);
        assert_eq!(packet.header.sequence, sequence);
        assert!(packet.header.marker);
        assert_eq!(packet.extensions.len(), 1);
        assert_eq!(packet.extensions[0].uri.as_ref(), MID_EXTENSION);
        assert_eq!(packet.extensions[0].value.as_ref(), CONTROL_MID.as_bytes());
        let ticks = u32::try_from(written_at.duration_since(first_at).as_millis() * 90).unwrap();
        assert_eq!(packet.header.timestamp, u32::MAX.wrapping_add(ticks));

        let mut wrong_pt = packet.clone();
        wrong_pt.header.payload_type = CONTROL.repair_payload_type;
        for event in [
            Event::Rtp {
                mid: "video".into(),
                rid: None,
                packet: packet.clone(),
            },
            Event::Rtp {
                mid: CONTROL_MID.into(),
                rid: None,
                packet: wrong_pt,
            },
        ] {
            assert_eq!(recv.receive_payload(&event), None);
        }

        if sequence == u16::MAX {
            send.write_payload(&mut client, now, &payload, CAP).unwrap();
        }
    }
}

fn pump(
    client: &mut RtcConnection,
    edge: &mut RtcConnection,
    now: Instant,
    mut observe: impl FnMut(Event),
) {
    for from_client in [true, false] {
        let (from, to) = if from_client {
            (&mut *client, &mut *edge)
        } else {
            (&mut *edge, &mut *client)
        };
        for _ in 0..32 {
            match from.poll(now) {
                Output::Transmit(tx) => {
                    if matches!(tx.kind, TransmitKind::Original { .. }) {
                        assert_eq!(tx.payload.len(), CAP - 2);
                    }
                    let TransmitTarget::Udp { local, remote, ecn } = tx.target else {
                        panic!("unexpected non-UDP transport");
                    };
                    to.receive(
                        now,
                        now,
                        NetworkInput::Udp {
                            local: remote,
                            remote: local,
                            ecn,
                            payload: tx.payload,
                        },
                    )
                    .unwrap();
                }
                Output::Event(event) => observe(event),
                Output::Idle { .. } => break,
                output => panic!("unexpected output: {output:?}"),
            }
        }
    }
}
