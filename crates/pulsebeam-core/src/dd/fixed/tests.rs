use super::Picture;
use crate::fabric::canonical::{Dependencies, Priority};

#[test]
fn appendix_e_vectors() {
    let cases: &[(Option<u16>, &[u8])] = &[
        (None, &[0x24, 0]),
        (Some(1), &[0x36, 8, 0]),
        (Some(2), &[0x36, 8, 0x80]),
        (Some(3), &[0x26, 0]),
        (Some(4), &[0x36, 9, 0x80]),
        (Some(16), &[0x36, 15, 0x80]),
        (Some(17), &[0x36, 16, 0x80]),
        (Some(256), &[0x36, 0x17, 0xf8]),
        (Some(257), &[0x36, 0x18, 0x80, 0]),
        (Some(4096), &[0x36, 0x1f, 0xff, 0x80]),
    ];
    let mut buf = [0xff; 7];
    for &(distance, suffix) in cases {
        let picture = Picture {
            slot: 0,
            number: 42,
            distance,
        };
        let len = picture.encode(true, true, &mut buf).unwrap();
        assert_eq!(&buf[3..len], suffix);
        assert_eq!(Picture::decode(3, true, &buf[..len]), Some((picture, true)));
    }
    for (entry, bytes) in [
        (true, &[0x84, 0, 41, 0x20, 0x40][..]),
        (false, &[0xc5, 0, 42, 0x30, 0x68, 0][..]),
    ] {
        let picture = Picture {
            slot: 2,
            number: if entry { 41 } else { 42 },
            distance: (!entry).then_some(1),
        };
        assert_eq!(Picture::decode(3, !entry, bytes), Some((picture, true)));
        let len = picture.encode(true, !entry, &mut buf).unwrap();
        assert_eq!(&buf[..len], bytes);
    }
}

#[test]
fn every_distance_is_selectable_from_a_middle_fragment() {
    for slot in 0..3 {
        for d in 1..=4096 {
            let picture = Picture {
                slot,
                number: 0,
                distance: Some(d),
            };
            let mut buf = [0xff; 7];
            let len = picture.encode(false, false, &mut buf).unwrap();
            let raw = &buf[..len];
            assert_eq!(Picture::decode(3, false, raw), Some((picture, false)));
            let dd = Dependencies::new(3, raw).unwrap();
            assert_eq!(dd.select(1 << slot).unwrap().priority, Priority::Protect);
            assert_eq!(
                dd.select(7 ^ (1 << slot)).unwrap().priority,
                Priority::Prune
            );
        }
    }
}

#[test]
fn reject_noncanonical_or_conflicting_descriptors() {
    for (slot, distance) in [(3, None), (0, Some(0)), (1, Some(4097))] {
        assert_eq!(
            Picture {
                slot,
                number: 1,
                distance
            }
            .encode(true, true, &mut [0; 7]),
            None
        );
    }
    let valid = &[0xc1, 0, 42, 0x36, 8, 0];
    assert!(Picture::decode(2, true, valid).is_none());
    assert!(Picture::decode(3, false, valid).is_none());
    let invalid: &[&[u8]] = &[
        &[0xc4, 0, 42, 0x30, 0x68, 0], // entry with a distance
        &[0xc1, 0, 42, 0x36, 8],
        &[0xc1, 0, 42, 0x36, 8, 0, 0],
        &[0xc1, 0, 42, 0x36, 8, 1],    // padding
        &[0xc1, 0, 42, 0x36, 8, 0x20], // second distance
        &[0xc1, 0, 42, 0x36, 9, 0],    // explicit default
        &[0xc1, 0, 42, 0x36, 16, 0],   // nonminimal width
        &[0xc1, 0, 42, 0x26, 0x40],    // unrelated DTI
        &[0xc7, 0, 42, 0x26, 0],
    ];
    for raw in invalid {
        assert_eq!(Picture::decode(3, true, raw), None, "{raw:x?}");
    }
}
