use super::*;

fn encode(fragment: Fragment<'_>, capacity: usize) -> (bool, Vec<u8>) {
    let mut out = vec![0; capacity];
    let len = fragment.write(&mut out).unwrap();
    out.truncate(len);
    (fragment.marker(), out)
}

#[test]
fn exact_wire_header_and_empty_record() {
    let sequence = 0x0102_0304_0506_0708;
    let mut fragments = Fragments::new(sequence, b"abc", 12).unwrap();
    assert_eq!(
        encode(fragments.next().unwrap(), 12),
        (
            false,
            b"\x01\x02\x03\x04\x05\x06\x07\x08\x00\x00ab".to_vec()
        )
    );
    assert_eq!(
        encode(fragments.next().unwrap(), 12),
        (true, b"\x01\x02\x03\x04\x05\x06\x07\x08\x00\x02c".to_vec())
    );
    assert!(fragments.next().is_none());
    assert!(Fragments::new(sequence, b"x", HEADER_BYTES).is_none());
    assert!(Fragments::new(sequence, b"", HEADER_BYTES - 1).is_none());
    let mut empty = Fragments::new(sequence, b"", HEADER_BYTES).unwrap();
    let (marker, payload) = encode(empty.next().unwrap(), HEADER_BYTES);
    assert!(empty.next().is_none());
    assert_eq!(
        Assembler::default().push(9, marker, &payload).record,
        Some(Record {
            sequence,
            timestamp: 9,
            bytes: Vec::new(),
        })
    );
}

#[test]
fn assembles_maximum_record_with_last_offset_at_u16_max() {
    let bytes = (0..=u16::MAX)
        .map(|position| position.to_be_bytes()[1])
        .collect::<Vec<_>>();
    const PAYLOAD_LIMIT: usize = 1_179;
    let mut assembler = Assembler::default();
    let mut complete = None;
    for fragment in Fragments::new(1, &bytes, PAYLOAD_LIMIT).unwrap() {
        let (marker, payload) = encode(fragment, PAYLOAD_LIMIT);
        let result = assembler.push(0, marker, &payload);
        assert!(!result.discontinuity);
        assert_eq!(result.record.is_some(), marker);
        complete = result.record;
    }
    assert_eq!(complete.unwrap().bytes, bytes);
    let last = Fragments::new(1, &bytes, HEADER_BYTES + 21_845)
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(last.offset, u16::MAX);
    assert!(last.marker());
    assert!(Fragments::new(1, &vec![0; MAX_BYTES + 1], PAYLOAD_LIMIT).is_none());
}

#[test]
fn missing_payload_range_and_timestamp_change_do_not_complete_records() {
    let mut fragments = Fragments::new(10, b"abcdef", 12)
        .unwrap()
        .map(|f| encode(f, 12));
    let (start, start_payload) = fragments.next().unwrap();
    let (middle, middle_payload) = fragments.next().unwrap();
    let (end, end_payload) = fragments.next().unwrap();
    let mut assembler = Assembler::default();
    assert_eq!(assembler.push(7, end, &end_payload), Assembly::default());
    assert_eq!(
        assembler.push(7, start, &start_payload),
        Assembly::default()
    );
    let hole = assembler.push(7, end, &end_payload);
    assert!(hole.discontinuity && hole.record.is_none());
    assert_eq!(
        assembler.push(7, middle, &middle_payload),
        Assembly::default()
    );
    assert_eq!(
        assembler.push(7, start, &start_payload),
        Assembly::default()
    );
    let mut assembler = Assembler::default();
    assert_eq!(
        assembler.push(7, start, &start_payload),
        Assembly::default()
    );
    let timestamp_changed = assembler.push(8, middle, &middle_payload);
    assert!(timestamp_changed.discontinuity && timestamp_changed.record.is_none());
}

#[test]
fn overlapping_start_cannot_complete_a_record() {
    let (marker, start) = encode(Fragments::new(1, b"abc", 12).unwrap().next().unwrap(), 12);
    let mut assembler = Assembler::default();
    assert_eq!(assembler.push(7, marker, &start), Assembly::default());
    let overlap = assembler.push(7, true, &start);
    assert!(overlap.discontinuity && overlap.record.is_none());
}

#[test]
fn equal_sampling_times_do_not_merge_a_missing_tail_and_successor() {
    let mut assembler = Assembler::default();
    let mut first = Fragments::new(1, b"abcd", 12).unwrap();
    let (start, start_payload) = encode(first.next().unwrap(), 12);
    let (end, end_payload) = encode(first.next().unwrap(), 12);
    let mut second = Fragments::new(2, b"xy", 12).unwrap();
    let (next, next_payload) = encode(second.next().unwrap(), 12);
    assert_eq!(
        assembler.push(44, start, &start_payload),
        Assembly::default()
    );
    let result = assembler.push(44, next, &next_payload);
    assert!(result.discontinuity);
    let prior = result.record.unwrap();
    assert_eq!(prior.bytes, b"xy");
    assert_eq!(assembler.push(44, end, &end_payload), Assembly::default());
    assert_eq!(assembler.push(44, next, &next_payload), Assembly::default());
    let (new, new_payload) = encode(Fragments::new(3, b"z", 12).unwrap().next().unwrap(), 12);
    let following = assembler.push(44, new, &new_payload).record.unwrap();
    assert_eq!(prior.timestamp, following.timestamp);
    assert_eq!((prior.sequence, following.sequence), (2, 3));
}
