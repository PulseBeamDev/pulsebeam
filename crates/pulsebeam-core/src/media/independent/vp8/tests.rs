use super::*;
use crate::fabric::canonical::Budget;
use crate::media::independent::{Publisher, Unit};

// Header-only examples test framing, not entropy decoding or client compatibility.
const KEY: &[u8] = &[
    0x10, 0x70, 0, 0, 0x9d, 1, 0x2a, 0x80, 2, 0x68, 1, 0, 0, 0, 8,
];

// libvpx, ffmpeg 9.0.2: -f lavfi -i color=black:s=32x128:r=1 -frames:v 2
// -c:v libvpx -slices 2 (key) or 4 (inter) -threads 1 -f ivf, without IVF headers.
const TWO: &[u8] = &[
    0xf0, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0x20, 0x00, 0x80, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85, 0x88,
    0x99, 0x84, 0x88, 0x42, 0x02, 0x00, 0x06, 0x70, 0x3c, 0x42, 0x60, 0x0a, 0xb2, 0x20, 0xf7, 0x30,
    0x00, 0x05, 0x00, 0x00, 0xfe, 0xff, 0xab, 0x50, 0x80, 0x00,
];
const FOUR: &[u8] = &[
    0x31, 0x02, 0x00, 0x05, 0x14, 0xac, 0x00, 0x18, 0x00, 0x19, 0xd7, 0xf4, 0x0c, 0x00, 0x01, 0x2c,
    0x06, 0x00, 0xa6, 0x00, 0x04, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0xfe, 0xf6, 0xb9,
    0x00, 0x00, 0x00, 0x00,
];

#[test]
fn strip_extensions_serialize_and_repacketize_for_a_different_leg() {
    let mut first = vec![0x90, 0xf0, 0x92, 0x67, 7, 8];
    first.extend_from_slice(&TWO[..36]);
    let mut second = vec![0x91, 0x80, 0x92, 0x67];
    second.extend_from_slice(&TWO[36..]);
    assert!(starts_frame(&first));
    assert!(!starts_frame(&second));
    let input = [(first.as_slice(), false), (second.as_slice(), true)];
    let frame = Frame::inspect(input, TWO.len()).unwrap();
    assert_eq!(frame.entry_dimensions(), Some((32, 128)));
    assert!(Frame::receive(input, true, TWO.len()).is_none());
    let mut publisher = Publisher::new(
        crate::media::independent::Codec::Vp8 {
            width: 640,
            height: 360,
        },
        Budget::MAX,
    );
    let au = publisher
        .commit(Unit {
            slot: 2,
            sample: 90000,
            entry: frame.entry_dimensions().is_some(),
            payloads: frame.packetize(PacketBudget::new(15).unwrap()).unwrap(),
        })
        .unwrap();
    assert_eq!(au.packets().len(), 3);
    let packets = au.packets().iter().enumerate().map(|(i, packet)| {
        let part = packet.original().unwrap();
        assert_eq!(part.payload[0], if i == 0 { 0x10 } else { 0 });
        (part.payload, part.marker)
    });
    let decoded = Frame::receive(packets, au.picture().distance.is_none(), TWO.len()).unwrap();
    assert_eq!(
        decoded.packetize(PacketBudget::new(1200).unwrap()).unwrap(),
        [Bytes::from([&[0x10][..], TWO].concat())]
    );
}

#[test]
fn explicit_partition_labels_must_describe_the_first_payload_byte() {
    let accepts = |data: &[u8], starts: &[(usize, u8)]| {
        let packets: Vec<_> = starts
            .iter()
            .enumerate()
            .map(|(i, &(offset, descriptor))| {
                let end = starts.get(i + 1).map_or(data.len(), |&(next, _)| next);
                [&[descriptor][..], &data[offset..end]].concat()
            })
            .collect();
        Frame::inspect(
            packets
                .iter()
                .enumerate()
                .map(|(i, p)| (p.as_slice(), i + 1 == packets.len())),
            data.len(),
        )
        .is_some()
    };
    assert!(!accepts(&KEY[1..], &[(0, 0x10), (11, 0x12)]));
    // The control partition ends at 33; its size table occupies 33..36.
    for offset in [33, 35, 37] {
        assert!(!accepts(TWO, &[(0, 0x10), (offset, 0x11)]));
    }
    assert!(accepts(TWO, &[(0, 0x10), (37, 1), (41, 0x12)]));
    assert!(!accepts(TWO, &[(0, 0x10), (37, 0), (41, 0x12)]));
    let mut empty = TWO.to_vec();
    empty[33] = 0;
    assert!(!accepts(&empty, &[(0, 0x10), (36, 0x11)]));
    assert!(accepts(&empty, &[(0, 0x10), (36, 0x12)]));
    assert!(!accepts(TWO, &[(0, 0x10), (41, 0x13)]));
    assert!(!accepts(TWO, &[(0, 0x10), (36, 0x11), (40, 0x12)]));
    assert!(!accepts(TWO, &[(0, 0x10), (36, 0x11), (41, 1)]));
    assert!(accepts(
        FOUR,
        &[(0, 0x10), (29, 0x11), (34, 0x13), (35, 0x14)]
    ));
    assert!(!accepts(FOUR, &[(0, 0x10), (29, 0x11), (34, 0x12)]));
    assert!(!accepts(&FOUR[..28], &[(0, 0x10), (26, 0x11)]));
    // The same encoder with -slices 1 and 8 changes only byte 19 of
    // the keyframe control prefix. Coefficient bodies need not be inspected.
    let mut prefix = TWO[10..33].to_vec();
    for (byte, count) in [(0x02, 1), (0xc2, 8)] {
        prefix[9] = byte;
        assert_eq!(coefficient_partitions(&prefix, true), Some(count));
    }
    let mut bad = FOUR.to_vec();
    bad[25] = 0xff;
    assert!(!accepts(&bad, &[(0, 0x10), (29, 0x11)]));
}

#[test]
fn flat_packets_still_require_a_complete_coded_partition_table() {
    let check = |frame: &[u8], split: usize, valid| {
        let first = [&[0x10][..], &frame[..split]].concat();
        let last = [&[0][..], &frame[split..]].concat();
        let packets = [(first.as_slice(), false), (last.as_slice(), true)];
        assert_eq!(Frame::inspect(packets, 64).is_some(), valid);
        assert_eq!(
            Frame::receive(packets, frame[0] & 1 == 0, 64).is_some(),
            valid
        );
    };
    // PID zero remains legal even for packets beginning in token data.
    for split in [36, 37, 41] {
        check(TWO, split, true);
    }
    // Size fields and the last partition's remainder can be zero.
    let mut empty = TWO.to_vec();
    empty[33] = 0;
    check(&empty, 36, true);
    empty[33] = 6;
    check(&empty, 36, true);
    check(FOUR, 30, true);
    check(&TWO[..35], 34, false);
    check(&FOUR[..28], 20, false);
    let mut overrun = TWO.to_vec();
    overrun[33] = 7; // six bytes available for both partitions
    check(&overrun, 36, false);
    let mut later = FOUR.to_vec();
    later[25] = 0xff;
    check(&later, 22, false);
    check(&[0x31, 0, 0, 0, 0, 0, 0], 3, false); // truncated control, not token bits
}

#[test]
fn no_false_entry_or_partial_frame() {
    let inter: &[u8] = &[0x10, 0x71, 0, 0, 0, 0, 0, 8];
    assert!(Frame::receive([(inter, true)], false, 7).is_some());
    assert!(Frame::receive([(inter, true)], true, 7).is_none());
    assert!(Frame::inspect([(KEY, false)], 14).is_none());
    assert!(Frame::inspect([(KEY, true)], 13).is_none());
    for (index, value) in [(0, 0x11), (1, 0x20), (1, 0x10), (2, 1), (4, 0), (8, 0)] {
        let mut bad = KEY.to_vec();
        bad[index] = value;
        if index == 8 {
            bad[7] = 0;
        }
        assert!(Frame::inspect([(bad.as_slice(), true)], 14).is_none());
    }
    for n in 0..=6 {
        assert!(!starts_frame(&[0x90, 0xf0, 0x80, 3, 4, 5][..n]));
    }
    let mut first = vec![0x90, 0x80, 1];
    first.extend_from_slice(&KEY[1..14]);
    for second in [&[0x80, 0x80, 2, 8][..], &[0x10, 8], &[0x90, 0x80, 1, 8]] {
        assert!(Frame::inspect([(first.as_slice(), false), (second, true)], 14).is_none());
    }
}
