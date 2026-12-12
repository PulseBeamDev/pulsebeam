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
    assert_eq!(
        encode(Fragment::at(sequence, b"abc", 0, 12).unwrap(), 12),
        (
            false,
            b"\x01\x02\x03\x04\x05\x06\x07\x08\x00\x00ab".to_vec()
        )
    );
    assert_eq!(
        encode(Fragment::at(sequence, b"abc", 2, 12).unwrap(), 12),
        (true, b"\x01\x02\x03\x04\x05\x06\x07\x08\x00\x02c".to_vec())
    );
    assert!(Fragment::at(sequence, b"x", 0, HEADER_BYTES).is_none());
    assert!(Fragment::at(sequence, b"", 0, HEADER_BYTES - 1).is_none());
    let (marker, mut payload) = encode(
        Fragment::at(sequence, b"", 0, HEADER_BYTES).unwrap(),
        HEADER_BYTES,
    );
    assert!(Fragment::read(false, &payload).is_none());
    assert_eq!(
        Assembler::default().push(9, marker, &payload).record,
        Some(Record {
            sequence,
            timestamp: 9,
            bytes: Vec::new(),
        })
    );
    payload[9] = 1;
    assert!(Fragment::read(true, &payload).is_none());
}

#[test]
fn fragments_allow_the_last_offset_at_u16_max_but_not_a_larger_record() {
    let bytes = vec![0; MAX_BYTES + 1];
    let last = Fragment::at(1, &bytes[..MAX_BYTES], 65535, 12).unwrap();
    assert_eq!(last.offset, u16::MAX);
    let (marker, mut payload) = encode(last, 12);
    assert!(marker);
    assert!(Fragment::read(true, &payload).is_some());
    assert!(Fragment::read(false, &payload).is_none());
    payload.push(1);
    assert!(Fragment::read(true, &payload).is_none());
    assert!(Fragment::at(1, &bytes, 0, 12).is_none());
    assert!(Fragment::at(1, &bytes[..MAX_BYTES], MAX_BYTES, 12).is_none());
}

#[test]
fn missing_payload_range_and_timestamp_change_do_not_complete_records() {
    let [
        (start, start_payload),
        (middle, middle_payload),
        (end, end_payload),
    ] = [0, 2, 4].map(|offset| encode(Fragment::at(10, b"abcdef", offset, 12).unwrap(), 12));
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
    let (marker, start) = encode(Fragment::at(1, b"abc", 0, 12).unwrap(), 12);
    let mut assembler = Assembler::default();
    assert_eq!(assembler.push(7, marker, &start), Assembly::default());
    let overlap = assembler.push(7, true, &start);
    assert!(overlap.discontinuity && overlap.record.is_none());
}

#[test]
fn equal_sampling_times_do_not_merge_a_missing_tail_and_successor() {
    let mut assembler = Assembler::default();
    let [(start, start_payload), (end, end_payload)] =
        [0, 2].map(|offset| encode(Fragment::at(1, b"abcd", offset, 12).unwrap(), 12));
    let (next, next_payload) = encode(Fragment::at(2, b"xy", 0, 12).unwrap(), 12);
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
    let (new, new_payload) = encode(Fragment::at(3, b"z", 0, 12).unwrap(), 12);
    let following = assembler.push(44, new, &new_payload).record.unwrap();
    assert_eq!(prior.timestamp, following.timestamp);
    assert_eq!((prior.sequence, following.sequence), (2, 3));
}
