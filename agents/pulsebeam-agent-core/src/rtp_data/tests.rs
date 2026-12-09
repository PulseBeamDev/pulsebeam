use super::*;
use pulsebeam_core::packet::RtpPacket;

const NOW: Duration = Duration::ZERO;
const HOLD: Duration = Duration::from_millis(10);

fn receiver(stream: ByteStream) -> Receiver {
    Receiver::new(stream, HOLD, 64, 64, 64 * 1024).unwrap()
}

fn fragments(stream: ByteStream, first: u16, record: u64, data: &[u8]) -> Vec<Vec<u8>> {
    let mut payload = vec![0; stream.0.payload_budget()];
    stream
        .fragments(record, data)
        .unwrap()
        .enumerate()
        .map(|(index, fragment)| {
            let mut out = Vec::with_capacity(stream.0.wire_budget());
            assert!(stream.encode(
                first.wrapping_add(u16::try_from(index).unwrap()),
                44,
                &fragment,
                &mut payload,
                &mut out,
            ));
            out
        })
        .collect()
}

fn decoded(rx: &mut Receiver, now: Duration) -> Assembly {
    let Step::Packet(assembly) = rx.poll(now).unwrap() else {
        panic!("expected ordered byte-record fragment");
    };
    assembly
}

#[test]
fn bounded_rtp_round_trip_preserves_a_full_record_across_sequence_wrap() {
    const PLAINTEXT_BUDGET: u16 = 1216;
    let stream = ByteStream::new(15, 103, PLAINTEXT_BUDGET).unwrap();
    let mut rx = receiver(stream);
    let bytes: Vec<_> = (0..=u16::MAX).map(|n| n.to_be_bytes()[1]).collect();
    let packets = fragments(stream, u16::MAX, 8, &bytes);
    let count = packets.len();
    let mut record = None;
    for (i, encoded) in packets.into_iter().enumerate() {
        assert!(encoded.len() <= usize::from(PLAINTEXT_BUDGET));
        let rtp = RtpPacket::parse(&encoded).unwrap();
        assert_eq!(rtp.marker(), i == count - 1);
        assert_eq!(rtp.sequence(), u16::MAX.wrapping_add(i.try_into().unwrap()));
        rx.push(NOW, NOW, &encoded).unwrap();
        let assembly = decoded(&mut rx, NOW);
        assert!(!assembly.discontinuity);
        assert_eq!(assembly.record.is_some(), rtp.marker());
        record = assembly.record;
    }
    let record = record.unwrap();
    assert_eq!((record.sequence, record.timestamp), (8, 44));
    assert_eq!(record.bytes, bytes);
    assert_eq!(rx.deadline(), None);
}

#[test]
fn initial_suffix_can_wait_for_its_reordered_prefix_across_wrap() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    let packets = fragments(stream, u16::MAX, 7, b"abcd");
    let early = HOLD / 2;
    for push in [Receiver::push, Receiver::push_latest] {
        let mut rx = receiver(stream);
        push(&mut rx, NOW, NOW, &packets[1]).unwrap();
        assert_eq!(rx.deadline(), Some(HOLD));
        assert!(matches!(rx.poll(early).unwrap(), Step::Pending));
        push(&mut rx, early, early, &packets[0]).unwrap();
        assert_eq!(rx.deadline(), Some(early));
        assert!(decoded(&mut rx, early).record.is_none());
        assert_eq!(decoded(&mut rx, early).record.unwrap().bytes, b"abcd");
        assert_eq!(rx.deadline(), None);
    }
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
    let mut rx = receiver(stream);
    let packets = fragments(stream, 100, 1, b"abcdef");
    let next_record = fragments(stream, 103, 2, b"xy");
    rx.push(NOW, NOW, &packets[0]).unwrap();
    assert!(decoded(&mut rx, NOW).record.is_none());
    rx.push(NOW, NOW, &packets[2]).unwrap();
    assert_eq!(rx.deadline(), Some(HOLD));
    assert!(matches!(rx.poll(NOW).unwrap(), Step::Pending));
    assert!(matches!(rx.poll(HOLD).unwrap(), Step::Gap(range) if range == (101..102)));
    assert!(decoded(&mut rx, HOLD).record.is_none());
    assert_eq!(rx.deadline(), None);
    assert_eq!(
        rx.push(HOLD, HOLD, &packets[1]),
        Err(Refused::Ordering(jitter::Rejected::Late))
    );
    assert!(matches!(rx.poll(HOLD).unwrap(), Step::Pending));
    rx.push(HOLD, HOLD, &next_record[0]).unwrap();
    assert_eq!(decoded(&mut rx, HOLD).record.unwrap().bytes, b"xy");
}

#[test]
fn wrong_scope_and_oversize_packets_do_not_establish_an_ordering_origin() {
    let stream = ByteStream::new(15, 103, 24).unwrap();
    assert!(ByteStream::new(15, 79, 24).is_none());
    let mut rx = receiver(stream);
    for wrong in [
        ByteStream::new(14, 103, 24).unwrap(),
        ByteStream::new(15, 104, 24).unwrap(),
    ] {
        let datagram = fragments(wrong, 900, 1, b"x");
        assert_eq!(rx.push(NOW, NOW, &datagram[0]), Err(Refused::Binding));
    }
    let wide = ByteStream::new(15, 103, 32).unwrap();
    let datagram = fragments(wide, 900, 1, b"abcd");
    assert_eq!(rx.push(NOW, NOW, &datagram[0]), Err(Refused::Wire));
    assert_eq!(rx.deadline(), None);
    let datagram = fragments(stream, 100, 1, b"ok");
    rx.push(NOW, NOW, &datagram[0]).unwrap();
    assert_eq!(decoded(&mut rx, NOW).record.unwrap().bytes, b"ok");
}
