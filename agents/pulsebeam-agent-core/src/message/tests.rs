use super::*;
use pulsebeam_core::{
    packet::RtpPacket,
    rtp_wire::{PacketLayout, RtpExtensionForm},
};
use pulsebeam_proto::data_endpoint::{SCTP_RTP_PAYLOAD_TYPE, SCTP_RTP_PLAINTEXT_BYTES};

const NOW: Duration = Duration::ZERO;
const HOLD: Duration = Duration::from_millis(10);

fn receiver(stream: ByteStream) -> Receiver {
    with_mode(stream, DataDelivery::Unreliable)
}
fn with_mode(stream: ByteStream, mode: DataDelivery) -> Receiver {
    Receiver::new(
        stream,
        mode,
        Limits::for_rtp(HOLD, 64, 64, 64 * 1024).unwrap(),
        HOLD * 2,
    )
}

fn fragments(stream: ByteStream, first: u16, record: u64, data: &[u8]) -> Vec<Vec<u8>> {
    let mut sequence = first;
    let mut sender = Sender {
        next_record: Some(record),
        ..Default::default()
    };
    sender.enqueue(data.to_vec(), NOW, HOLD).unwrap();
    std::iter::from_fn(|| sender.next_packet(NOW, stream, &mut sequence)).collect()
}

fn decoded(rx: &mut Receiver, now: Duration) -> Assembly {
    let Step::Progress(assembly) = rx.poll(now).unwrap() else {
        panic!("expected ordered byte-record fragment");
    };
    assembly
}

fn push_typed(
    rx: &mut Receiver,
    now: Duration,
    arrived_at: Duration,
    primary: &[u8],
) -> Result<(), Refused> {
    let packet = RtpPacket::parse(primary).unwrap();
    rx.push_primary(
        now,
        arrived_at,
        u64::from(packet.sequence()),
        RtpHeader::from(&packet),
        packet.payload(),
    )
}

#[test]
fn typed_and_bare_adapters_cross_a_full_record_and_sequence_wrap() {
    // Match the protected ByteRecord RTC loopback: 1200 bytes including MID
    // "data", the 16-byte AEAD tag and room for a 2-byte RTX OSN.
    const PROTECTED_CAP: usize = 1200;
    let header_bytes = PacketLayout::new(
        0,
        [(1, b"data".len())].into_iter(),
        RtpExtensionForm::OneByte,
    )
    .unwrap()
    .wire_bytes();
    let overhead = header_bytes + 16 + 2;
    let bare = ByteStream::new(15, SCTP_RTP_PAYLOAD_TYPE, SCTP_RTP_PLAINTEXT_BYTES).unwrap();
    let typed_receive =
        ByteStream::from_payload_budget(15, SCTP_RTP_PAYLOAD_TYPE, PROTECTED_CAP - overhead)
            .unwrap();
    // Opaque packets must also fit the browser leg without refragmenting.
    let payload_budget = typed_receive.payload_budget().min(bare.payload_budget());
    let bytes: Vec<_> = (0..=u16::MAX).map(|n| n.to_be_bytes()[1]).collect();
    let count = bytes.len().div_ceil(payload_budget - HEADER_BYTES);
    let sampled_at = Duration::from_secs(1);
    let expires = sampled_at + HOLD;
    for from_typed in [true, false] {
        let mut tx = Sender::default();
        let mut sequence = u16::MAX;
        let mut rx = receiver(if from_typed { bare } else { typed_receive });
        let push = |rx: &mut Receiver, now, index: usize, wire: &[u8]| {
            if from_typed {
                return rx.push(now, now, wire);
            }
            let packet = RtpPacket::parse(wire).unwrap();
            rx.push_primary(
                now,
                now,
                u64::from(u16::MAX) + index as u64,
                RtpHeader::from(&packet),
                packet.payload(),
            )
        };
        let mut next = |tx: &mut Sender| {
            if !from_typed {
                return tx.next_packet(sampled_at, bare, &mut sequence).unwrap();
            }
            let mut packet = Vec::with_capacity(bare.0.wire_budget());
            tx.try_send(sampled_at, payload_budget, |output| {
                assert!(bare.0.write(
                    ChannelPacket {
                        sequence,
                        timestamp: output.timestamp,
                        marker: output.marker,
                        payload: &output.payload,
                        ..Default::default()
                    },
                    &mut packet
                ));
                sequence = sequence.wrapping_add(1);
                Ok::<_, ()>(())
            })
            .unwrap();
            packet
        };
        tx.enqueue(bytes.clone(), sampled_at, expires).unwrap();
        let packets: Vec<_> = (0..count).map(|_| next(&mut tx)).collect();
        assert_eq!(
            tx.try_send::<()>(sampled_at, payload_budget, |_| Err(())),
            Ok(SendStep::Idle)
        );
        assert_eq!(tx.deadline(), None);
        for (i, encoded) in packets.iter().enumerate() {
            let rtp = RtpPacket::parse(encoded).unwrap();
            assert_eq!(rtp.sequence(), u16::MAX.wrapping_add(i.try_into().unwrap()));
            assert_eq!(rtp.timestamp(), 90_000);
            assert_eq!(rtp.marker(), i == count - 1);
            assert!(rtp.payload().len() + overhead <= PROTECTED_CAP);
            assert!(encoded.len() <= usize::from(SCTP_RTP_PLAINTEXT_BYTES));
            if !rtp.marker() {
                assert_eq!(rtp.payload().len(), payload_budget);
            }
        }

        // Begin with the suffix just after rollover. A duplicate cannot
        // replace it, and the cold window must wait for the prefix.
        push(&mut rx, sampled_at, 1, &packets[1]).unwrap();
        assert_eq!(rx.deadline(), Some(expires));
        assert_eq!(
            push(&mut rx, sampled_at, 1, &packets[1]),
            Err(Refused::Ordering(jitter::Rejected::Duplicate))
        );
        let early = sampled_at + HOLD / 2;
        assert!(matches!(rx.poll(early).unwrap(), Step::Pending));
        push(&mut rx, early, 0, &packets[0]).unwrap();
        assert!(decoded(&mut rx, early).record.is_none());
        assert!(decoded(&mut rx, early).record.is_none());
        let mut record = None;
        for (i, encoded) in packets.iter().enumerate().skip(2) {
            push(&mut rx, early, i, encoded).unwrap();
            let assembly = decoded(&mut rx, early);
            assert!(assembly.gap.is_none());
            assert_eq!(assembly.record.is_some(), i == count - 1);
            record = assembly.record;
        }
        let record = record.unwrap();
        assert_eq!((record.sequence, record.timestamp), (0, 90_000));
        assert_eq!(record.bytes, bytes);
        assert_eq!(rx.deadline(), None);

        tx.enqueue(b"next".to_vec(), sampled_at, expires).unwrap();
        push(&mut rx, early, count, &next(&mut tx)).unwrap();
        let next = decoded(&mut rx, early).record.unwrap();
        assert_eq!((next.sequence, next.timestamp), (1, record.timestamp));
        assert_eq!(next.bytes, b"next");
    }
}

#[test]
fn latest_can_wait_for_its_reordered_initial_prefix_across_wrap() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    let packets = fragments(stream, u16::MAX, 7, b"abcd");
    let early = HOLD / 2;
    let mut rx = with_mode(stream, DataDelivery::Latest);
    rx.push(NOW, NOW, &packets[1]).unwrap();
    assert_eq!(rx.deadline(), Some(HOLD));
    assert!(matches!(rx.poll(early).unwrap(), Step::Pending));
    rx.push(early, early, &packets[0]).unwrap();
    assert_eq!(rx.deadline(), Some(early));
    assert!(decoded(&mut rx, early).record.is_none());
    assert_eq!(decoded(&mut rx, early).record.unwrap().bytes, b"abcd");
    assert_eq!(rx.deadline(), None);
}

#[test]
fn initial_suffix_expires_without_inventing_a_preceding_gap() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    let mut rx = receiver(stream);
    let packets = fragments(stream, 99, 7, b"abcd");
    rx.push(NOW, NOW, &packets[1]).unwrap();
    assert_eq!(
        rx.push(HOLD, HOLD, &packets[0]),
        Err(Refused::Ordering(jitter::Rejected::Late))
    );
    let rejected_suffix = decoded(&mut rx, HOLD);
    assert!(rejected_suffix.record.is_none());
    assert_eq!(rx.deadline(), None);
    assert!(matches!(rx.poll(HOLD).unwrap(), Step::Pending));
    let next = fragments(stream, 101, 8, b"xy");
    rx.push(HOLD, HOLD, &next[0]).unwrap();
    assert_eq!(decoded(&mut rx, HOLD).record.unwrap().bytes, b"xy");
}

#[test]
fn rtp_reorder_settles_one_gap_without_more_input_and_cannot_reopen_it() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    let packets = fragments(stream, 100, 1, b"abcdef");
    let next_record = fragments(stream, 103, 2, b"xy");
    for push in [Receiver::push, push_typed] {
        let mut repaired = receiver(stream);
        push(&mut repaired, NOW, NOW, &packets[0]).unwrap();
        assert!(decoded(&mut repaired, NOW).record.is_none());
        assert_eq!(
            repaired.deadline(),
            Some(HOLD * 2),
            "only the message expiry"
        );
        push(&mut repaired, NOW, NOW, &packets[2]).unwrap();
        assert_eq!(repaired.deadline(), Some(HOLD));
        let before_expiry = HOLD - Duration::from_nanos(1);
        push(&mut repaired, before_expiry, before_expiry, &packets[1]).unwrap();
        assert!(decoded(&mut repaired, before_expiry).record.is_none());
        assert_eq!(
            decoded(&mut repaired, before_expiry).record.unwrap().bytes,
            b"abcdef"
        );
        assert_eq!(repaired.deadline(), None);

        let mut rx = receiver(stream);
        push(&mut rx, NOW, NOW, &packets[0]).unwrap();
        assert!(decoded(&mut rx, NOW).record.is_none());
        push(&mut rx, NOW, NOW, &packets[2]).unwrap();
        assert_eq!(rx.deadline(), Some(HOLD));
        assert!(matches!(rx.poll(NOW).unwrap(), Step::Pending));
        assert_eq!(decoded(&mut rx, HOLD), Assembly::default());
        assert_eq!(decoded(&mut rx, HOLD).gap, Some(1..=1));
        assert_eq!(rx.deadline(), None);
        assert_eq!(
            push(&mut rx, HOLD, HOLD, &packets[1]),
            Err(Refused::Ordering(jitter::Rejected::Late))
        );
        assert!(matches!(rx.poll(HOLD).unwrap(), Step::Pending));
        push(&mut rx, HOLD, HOLD, &next_record[0]).unwrap();
        assert_eq!(decoded(&mut rx, HOLD).record.unwrap().bytes, b"xy");
    }
}

#[test]
fn contiguous_projected_sequence_cannot_hide_a_missing_fragment() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    let mut packets = fragments(stream, 100, 1, b"abcdef");
    packets[2][2..4].copy_from_slice(&101_u16.to_be_bytes());
    for push in [Receiver::push, push_typed] {
        let mut rx = receiver(stream);
        push(&mut rx, NOW, NOW, &packets[0]).unwrap();
        assert!(decoded(&mut rx, NOW).record.is_none());
        push(&mut rx, NOW, NOW, &packets[2]).unwrap();
        assert_eq!(
            decoded(&mut rx, NOW),
            Assembly {
                gap: Some(1..=1),
                record: None
            }
        );
        assert_eq!(rx.deadline(), None);
        let next = fragments(stream, 102, 2, b"");
        push(&mut rx, NOW, NOW, &next[0]).unwrap();
        let record = decoded(&mut rx, NOW).record.unwrap();
        assert_eq!((record.sequence, record.timestamp), (2, 0));
        assert!(record.bytes.is_empty());
    }
}

#[test]
fn only_message_evidence_settles_loss_and_only_for_this_lifetime() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    let mut reliable = with_mode(stream, DataDelivery::Reliable);
    let mut lossy = with_mode(stream, DataDelivery::Unreliable);
    let mut latest = with_mode(stream, DataDelivery::Latest);
    let first = fragments(stream, 30, 7, b"ab");
    let prefix = fragments(stream, 32, 8, b"cdef");
    let successor = fragments(stream, 33, 10, b"gh");
    for rx in [&mut reliable, &mut lossy, &mut latest] {
        rx.push(NOW, NOW, &first[0]).unwrap();
        let initial = decoded(rx, NOW);
        assert_eq!(initial.gap, None);
        assert_eq!(initial.record.unwrap().sequence, 7);
        rx.push(NOW, NOW, &prefix[0]).unwrap();
    }
    for rx in [&mut reliable, &mut lossy] {
        // Position 31 is absent, but no application bytes are missing yet.
        assert_eq!(decoded(rx, HOLD), Assembly::default());
        assert_eq!(decoded(rx, HOLD), Assembly::default());
    }
    for rx in [&mut reliable, &mut lossy, &mut latest] {
        rx.push(HOLD, HOLD, &successor[0]).unwrap();
    }
    assert!(matches!(reliable.poll(HOLD), Ok(Step::Failed)));
    assert_eq!(reliable.deadline(), None);
    assert_eq!(
        reliable.push(HOLD, HOLD, &successor[0]),
        Err(Refused::Closed)
    );
    for (rx, missing) in [(&mut lossy, Some(8..=9)), (&mut latest, None)] {
        let output = decoded(rx, HOLD);
        assert_eq!(output.gap, missing);
        assert_eq!(output.record.unwrap().bytes, b"gh");
        assert_eq!(rx.deadline(), None);
        assert!(matches!(rx.poll(HOLD * 10), Ok(Step::Pending)));
    }
    // Reusing all packet coordinates in a fresh installation starts cold.
    let mut fresh = with_mode(stream, DataDelivery::Reliable);
    fresh.push(HOLD, HOLD, &successor[0]).unwrap();
    assert_eq!(decoded(&mut fresh, HOLD).record.unwrap().sequence, 10);
}

#[test]
fn wrong_scope_and_oversize_packets_do_not_establish_an_ordering_origin() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    assert!(ByteStream::new(15, 79, 24).is_none());
    for push in [Receiver::push, push_typed] {
        let mut rx = receiver(stream);
        for wrong in [
            ByteStream::new(14, 103, 24).unwrap(),
            ByteStream::new(15, 104, 24).unwrap(),
        ] {
            let datagram = fragments(wrong, 900, 1, b"x");
            assert_eq!(push(&mut rx, NOW, NOW, &datagram[0]), Err(Refused::Binding));
        }
        let wide = ByteStream::new(15, 103, 32).unwrap();
        let datagram = fragments(wide, 900, 1, b"abcd");
        assert_eq!(push(&mut rx, NOW, NOW, &datagram[0]), Err(Refused::Wire));
        assert_eq!(rx.deadline(), None);
        let datagram = fragments(stream, 100, 1, b"ok");
        push(&mut rx, NOW, NOW, &datagram[0]).unwrap();
        assert_eq!(decoded(&mut rx, NOW).record.unwrap().bytes, b"ok");
    }
}

#[test]
fn sctp_compound_feedback_never_establishes_a_byte_receive_origin() {
    use pulsebeam_core::{
        rtcp::{self, ReportBlock},
        rtp_wire::channel::{
            ChannelMessage, ChannelWire,
            RtpDirection::{Receive, Send},
        },
    };
    let stream = ByteStream::new(42, 103, 128).unwrap();
    let mut rx = receiver(stream);
    let wire = ChannelWire::new(stream.0, 15, true).unwrap();
    let no_refresh = ChannelWire::new(stream.0, 15, false).unwrap();
    let receipt = ReportBlock {
        ssrc: 42,
        fraction_lost: 1,
        cumulative_lost: 2,
        highest_sequence: 65_537,
        jitter: 3,
        last_sender_report: 4,
        delay_since_last_sender_report: 5,
    };
    let rr = wire
        .receiver_report("viewer", Some(receipt), false)
        .unwrap();
    let request = wire.receiver_report("viewer", Some(receipt), true).unwrap();
    assert!(
        no_refresh
            .receiver_report("viewer", Some(receipt), true)
            .is_none()
    );
    for (scope, allowed) in [(wire, true), (no_refresh, false)] {
        let ChannelMessage::Control(control) = scope.parse(Receive, &request).unwrap() else {
            panic!()
        };
        assert_eq!(control.refresh, allowed);
        assert_eq!(control.receipt, Some(receipt));
        assert_eq!(control.cname, "viewer");
    }
    assert!(wire.parse(Send, &request).is_err());
    let mut wrong = request;
    *wrong.last_mut().unwrap() = 43;
    assert!(wire.parse(Receive, &wrong).is_err());
    let mut sender = rtcp::sender_report(42, 1, 2, 3, 4, 5, b"camera").unwrap();
    sender.extend_from_slice(&[0x81, 203, 0, 1, 0, 0, 0, 42]);
    let ChannelMessage::Control(control) = wire.parse(Send, &sender).unwrap() else {
        panic!()
    };
    assert!(control.bye);
    assert_eq!(control.sender.unwrap().rtp_timestamp(), 3);
    assert!(wire.parse(Receive, &sender).is_err());
    let feedback: [(&str, &[u8]); 7] = [
        (
            "NACK",
            &[0x81, 205, 0, 3, 0, 0, 0, 15, 0, 0, 0, 42, 0, 1, 0, 0],
        ),
        (
            "FIR",
            &[
                0x84, 206, 0, 4, 0, 0, 0, 15, 0, 0, 0, 0, 0, 0, 0, 42, 1, 0, 0, 0,
            ],
        ),
        (
            "TWCC",
            &[
                0x8f, 205, 0, 4, 0, 0, 0, 15, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1,
            ],
        ),
        (
            "CCFB",
            &[
                0x8b, 205, 0, 5, 0, 0, 0, 15, 0, 0, 0, 42, 0, 1, 0, 1, 0x80, 1, 0, 0, 0, 0, 0, 1,
            ],
        ),
        (
            "TMMBR",
            &[
                0x83, 205, 0, 4, 0, 0, 0, 15, 0, 0, 0, 0, 0, 0, 0, 15, 0, 0, 2, 0,
            ],
        ),
        ("TMMBN", &[0x84, 205, 0, 2, 0, 0, 0, 15, 0, 0, 0, 0]),
        (
            "REMB",
            &[
                0x8f, 206, 0, 5, 0, 0, 0, 15, 0, 0, 0, 0, b'R', b'E', b'M', b'B', 1, 0, 2, 0, 0, 0,
                0, 15,
            ],
        ),
    ];
    for (name, member) in feedback {
        let compound = [rr.as_slice(), member].concat();
        let ChannelMessage::Control(reports) = wire
            .parse(Receive, &compound)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"))
        else {
            panic!()
        };
        assert_eq!(reports.receipt, Some(receipt), "{name}");
        assert!(
            !reports.refresh && !reports.bye && reports.sender.is_none(),
            "{name}"
        );
        assert!(wire.parse(Receive, member).is_err());
        assert!(
            wire.parse(Receive, &compound[..compound.len() - 1])
                .is_err()
        );
        for wire in [compound.as_slice(), member] {
            assert!(rx.push(NOW, NOW, wire).is_err(), "{name}");
        }
    }
    assert_eq!(rx.deadline(), None);
    let record = fragments(stream, u16::MAX, 1, b"ok");
    rx.push(NOW, NOW, &record[0]).unwrap();
    assert_eq!(decoded(&mut rx, NOW).record.unwrap().bytes, b"ok");
}

#[test]
fn typed_sender_and_receiver_expire_a_partial_record_without_a_tail_gap() {
    let stream = ByteStream::from_payload_budget(15, 103, 12).unwrap();
    let mut tx = Sender::default();
    let mut rx = Receiver::new(stream, DataDelivery::Unreliable, Limits::default(), HOLD);
    tx.enqueue(b"abcd".to_vec(), NOW, HOLD).unwrap();
    tx.try_send(NOW, stream.payload_budget(), |prefix| {
        assert!(!prefix.marker);
        rx.push_primary(
            NOW,
            NOW,
            0x1_ffff,
            RtpHeader {
                sequence: u16::MAX,
                timestamp: prefix.timestamp,
                ssrc: 15,
                payload_type: 103,
                marker: prefix.marker,
            },
            &prefix.payload,
        )
    })
    .unwrap();
    assert!(decoded(&mut rx, NOW).record.is_none());
    assert_eq!(tx.deadline(), Some(HOLD));
    assert_eq!(rx.deadline(), Some(HOLD));
    assert_eq!(
        tx.try_send::<()>(HOLD, 12, |_| Err(())),
        Ok(SendStep::Expired)
    );
    assert_eq!(decoded(&mut rx, HOLD).gap, Some(0..=0));
    assert!(matches!(rx.poll(HOLD).unwrap(), Step::Pending));
    assert_eq!(tx.deadline(), None);
    assert_eq!(rx.deadline(), None);
    tx.enqueue(b"ok".to_vec(), HOLD, HOLD * 2).unwrap();
    assert_eq!(
        tx.try_send::<()>(HOLD, 12, |packet| {
            assert_eq!(&packet.payload[0..8], &1_u64.to_be_bytes());
            Ok(())
        }),
        Ok(SendStep::Admitted { marker: true })
    );
}

#[test]
fn refusal_preserves_the_cursor_across_budget_changes_and_the_final_message_id() {
    let mut tx = Sender {
        next_record: Some(u64::MAX),
        record: None,
    };
    tx.enqueue(b"abcd".to_vec(), NOW, HOLD).unwrap();
    assert_eq!(
        tx.try_send::<()>(NOW, 10, |_| Err(())),
        Ok(SendStep::TooSmall)
    );
    assert_eq!(
        tx.try_send(NOW, 13, |packet| Err(packet.payload)),
        Err([&u64::MAX.to_be_bytes()[..], b"\0\0abc"].concat())
    );
    for (budget, expected) in [(11, &b"\0\0a"[..]), (13, &b"\0\x01bcd"[..])] {
        tx.try_send(NOW, budget, |packet| {
            assert_eq!(&packet.payload[..8], &u64::MAX.to_be_bytes());
            assert_eq!(&packet.payload[8..], expected);
            Ok::<_, ()>(())
        })
        .unwrap();
    }
    assert_eq!(
        tx.enqueue(Vec::new(), NOW, HOLD),
        Err(SendRefused::Exhausted)
    );
}
