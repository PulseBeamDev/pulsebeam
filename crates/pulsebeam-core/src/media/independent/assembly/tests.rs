use super::*;
use std::time::Duration;

use crate::fabric::{Extension, ExtensionKind, Header};

const CODEC: Codec = Codec::Vp8 {
    width: 640,
    height: 360,
};

fn packet(n: u32, dd: &[u8]) -> OwnedPacket {
    OwnedPacket::new(
        Header {
            position: n.into(),
            timestamp: 1,
            marker: dd[0] & 0x40 != 0,
            profile: CODEC.profile(),
        },
        &[Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: dd,
        }],
        Bytes::copy_from_slice(&n.to_be_bytes()),
    )
    .unwrap()
    .with_target_count(3)
    .unwrap()
}

fn limits(packets: usize, bytes: usize) -> [Usage; 3] {
    [Usage { packets, bytes }; 3]
}

const START: &[u8] = &[0x80, 0, 0, 0x24, 0];
const MIDDLE: &[u8] = &[0, 0, 0, 0x24, 0];
const END: &[u8] = &[0x40, 0, 0, 0x24, 0];

#[test]
fn every_repair_order_yields_one_ordered_picture_with_the_earliest_deadline() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 2, 0],
        [1, 0, 2],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut a = Assembly::new(CODEC, limits(3, 12));
        // The final arrival must release the AU even with no orphan space left.
        let later = end + Duration::from_secs(1);
        assert!(a.push(now, &packet(8, END), later).unwrap().is_none());
        for (step, index) in order.into_iter().enumerate() {
            let dd = [START, MIDDLE, END][index];
            let out = a
                .push(
                    now,
                    &packet(u32::try_from(index).unwrap(), dd),
                    end + Duration::from_millis(step as u64),
                )
                .unwrap();
            if step != 2 {
                assert!(out.is_none());
                continue;
            }
            let unit = out.unwrap();
            assert_eq!(unit.metadata().expires, end);
            assert_eq!(unit.metadata().first.get(), 0);
            assert_eq!(unit.packets().len(), 3);
            for (i, (data, marker)) in unit.packets().enumerate() {
                assert_eq!(data, u32::try_from(i).unwrap().to_be_bytes());
                assert_eq!(marker, i == 2);
            }
            assert_eq!(a.deadline(), Some(later));
            assert_eq!(a.expire(later), 1);
            assert_eq!(a.used, [Usage::default(); 3]);
        }
    }
}

fn fragment(slot: u8, n: u32, start: bool, end: bool) -> OwnedPacket {
    let mut dd = [0; 7];
    let picture = Picture {
        slot,
        number: u16::from(slot),
        distance: None,
    };
    let size = picture.encode(start, end, &mut dd).unwrap();
    packet(n, &dd[..size])
}

#[test]
fn withdrawing_overlap_releases_orphans_but_keeps_the_other_ranks_repair_deadline() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    let later = due + Duration::from_millis(20);
    let mut a = Assembly::new(CODEC, limits(3, 12));
    a.set_demand(5);
    for n in [1, 3] {
        assert!(
            a.push(now, &fragment(2, n, n == 1, n == 3), due)
                .unwrap()
                .is_none()
        );
    }
    assert!(
        a.push(now, &fragment(0, 5, false, true), later)
            .unwrap()
            .is_none()
    );
    assert_eq!(a.deadline(), Some(due));
    a.set_demand(1);
    assert_eq!(a.deadline(), Some(later));
    assert_eq!(a.used[2], Usage::default());
    assert_eq!(
        a.push(now, &fragment(2, 2, false, false), due).err(),
        Some(DropReason::Unselected)
    );
    a.set_demand(5);
    let retained = a
        .push(
            now,
            &fragment(0, 4, true, false),
            later + Duration::from_secs(1),
        )
        .unwrap()
        .unwrap();
    assert_eq!(retained.metadata().expires, later);
    for n in 6..=8 {
        let unit = a.push(now, &fragment(2, n, n == 6, n == 8), later).unwrap();
        assert_eq!(unit.is_some(), n == 8);
    }
    assert_eq!(a.used, [Usage::default(); 3]);
    assert_eq!(a.deadline(), None);
}

#[test]
fn a_commit_reclaims_only_its_own_superseded_fragments() {
    let now = Instant::now();
    let due = now + Duration::from_millis(30);
    let later = due + Duration::from_millis(20);
    let mut a = Assembly::new(CODEC, limits(3, 12));
    for (slot, n, end) in [(0, 3, due), (2, 6, later), (0, 11, later)] {
        assert!(
            a.push(now, &fragment(slot, n, false, true), end)
                .unwrap()
                .is_none()
        );
    }
    let entry = a
        .push(now, &fragment(0, 8, true, true), later)
        .unwrap()
        .unwrap();
    assert_eq!(a.deadline(), Some(due));
    a.committed(entry.metadata());
    assert_eq!(a.deadline(), Some(later));
    assert_eq!(
        a.push(now, &fragment(0, 2, true, false), due).err(),
        Some(DropReason::Superseded)
    );
    // Both sides of the new frontier can still complete on their own ranks.
    for (slot, n, tail) in [(2, 5, 6), (0, 9, 11)] {
        let mut ready = None;
        for i in n..tail {
            ready = a
                .push(now, &fragment(slot, i, i == n, false), later)
                .unwrap();
        }
        assert_eq!(ready.unwrap().metadata().first.get(), u64::from(n));
    }
    assert_eq!(a.deadline(), None);
    assert_eq!(a.used, [Usage::default(); 3]);
}

#[test]
fn a_full_orphan_queue_can_release_but_not_retain_another_fragment() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    let later = due + Duration::from_millis(20);
    for (packets, bytes) in [(3, 16), (4, 12)] {
        let mut a = Assembly::new(CODEC, limits(packets, bytes));
        for (n, dd, expires) in [(4, START, later), (6, END, due), (10, END, later)] {
            assert!(a.push(now, &packet(n, dd), expires).unwrap().is_none());
        }
        assert_eq!(
            a.push(now, &packet(9, MIDDLE), later).err(),
            Some(DropReason::Capacity)
        );
        assert_eq!(
            a.push(now, &fragment(0, 5, true, true), later).err(),
            Some(DropReason::Conflict)
        );
        let fresh = a
            .push(now, &fragment(0, 15, true, true), later)
            .unwrap()
            .unwrap();
        assert_eq!(fresh.packets().len(), 1);
        assert_eq!(
            a.used[0],
            Usage {
                packets: 3,
                bytes: 12
            }
        );
        assert_eq!(a.deadline(), Some(due));
        // A complete candidate is not yet a commitment. Older runs remain repairable.
        let repaired = a.push(now, &packet(5, MIDDLE), later).unwrap().unwrap();
        assert_eq!(repaired.packets().len(), 3);
        assert_eq!(repaired.metadata().expires, due);
        assert_eq!(
            a.used[0],
            Usage {
                packets: 1,
                bytes: 4
            }
        );
        assert_eq!(a.deadline(), Some(later));
        a.committed(fresh.metadata());
        assert_eq!(a.used, [Usage::default(); 3]);
        assert_eq!(a.deadline(), None);
    }
}

#[test]
fn completing_a_range_cannot_exceed_its_own_packet_or_byte_limit() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    for (packets, bytes) in [(0, 4), (1, 0)] {
        let mut a = Assembly::new(CODEC, limits(packets, bytes));
        assert_eq!(
            a.push(now, &fragment(0, 1, true, true), due).err(),
            Some(DropReason::Capacity)
        );
    }
    for (packets, bytes) in [(2, 12), (3, 11)] {
        let mut a = Assembly::new(CODEC, limits(packets, bytes));
        assert!(a.push(now, &packet(4, START), due).unwrap().is_none());
        assert!(a.push(now, &packet(6, END), due).unwrap().is_none());
        assert_eq!(
            a.push(now, &packet(5, MIDDLE), due).err(),
            Some(DropReason::Capacity)
        );
        assert_eq!(a.expire(due), 2);
    }
}

#[test]
fn orphan_pressure_on_one_slot_cannot_prevent_sibling_repair() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    let later = due + Duration::from_millis(20);
    for (packets, bytes) in [(2, 12), (3, 8)] {
        let mut a = Assembly::new(CODEC, limits(packets, bytes));
        for n in [12, 24] {
            assert!(
                a.push(now, &fragment(2, n, false, true), due)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            a.push(now, &fragment(2, 36, false, true), later).err(),
            Some(DropReason::Capacity)
        );
        let end = fragment(0, 2, false, true).with_admitted_media_timestamp(u32::MAX);
        let start = fragment(0, 1, true, false).with_admitted_media_timestamp(u32::MAX);
        assert!(a.push(now, &end, later).unwrap().is_none());
        assert_eq!(
            a.used,
            [
                Usage {
                    packets: 1,
                    bytes: 4
                },
                Usage::default(),
                Usage {
                    packets: 2,
                    bytes: 8
                }
            ]
        );
        let complete = a.push(now, &start, later).unwrap().unwrap();
        assert_eq!(complete.packets().len(), 2);
        let next = a
            .push(now, &fragment(1, 3, true, true), later)
            .unwrap()
            .unwrap();
        assert_eq!(next.metadata().sample, 1);
        assert_eq!(a.expire(due), 2);
        assert_eq!(a.used, [Usage::default(); 3]);
        assert!(
            a.push(due, &fragment(2, 50, true, true), later)
                .unwrap()
                .is_some()
        );
        assert_eq!(a.deadline(), None);
    }
}

#[test]
fn assembly_preserves_wire_samples_in_repair_order() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut a = Assembly::new(CODEC, limits(4, 16));
    let whole = |n, t| packet(n, &[0xc0, 0, 0, 0x24, 0]).with_admitted_media_timestamp(t);
    let first = whole(1, u32::MAX);
    let unit = a.push(now, &first, end).unwrap().unwrap();
    assert_eq!(unit.metadata().sample, u32::MAX);
    assert!(std::ptr::eq(
        unit.packets().next().unwrap().0,
        first.payload()
    ));
    assert!(a.push(now, &packet(8, MIDDLE), end).unwrap().is_none());
    let after = a.push(now, &whole(4, 1), end).unwrap().unwrap();
    assert_eq!(after.metadata().sample, 1);
    let late = a.push(now, &whole(2, 0), end).unwrap().unwrap();
    assert_eq!(late.metadata().sample, 0);

    let other = Codec::Vp9 {
        width: 640,
        height: 360,
    };
    let mut wrong = Assembly::new(other, limits(4, 16));
    assert_eq!(
        wrong.push(now, &first, end).err(),
        Some(DropReason::Invalid)
    );
    assert!(wrong.deadline().is_none());
}

#[test]
fn conflicting_or_expired_fragments_never_reopen_an_assembly() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let later = end + Duration::from_secs(1);
    let mut a = Assembly::new(CODEC, limits(4, 12));
    assert!(a.push(now, &packet(0, START), end).unwrap().is_none());
    assert!(a.push(now, &packet(2, END), later).unwrap().is_none());
    for bad in [
        packet(1, START),
        packet(1, END),
        packet(1, &[0x04, 0, 0, 0x20, 0x40]),
        packet(0, START),
    ] {
        assert_eq!(a.push(now, &bad, later).err(), Some(DropReason::Conflict));
    }
    assert!(
        a.push(now, &packet(u32::MAX, END), later)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        a.push(now, &packet(100, START), end).err(),
        Some(DropReason::Capacity)
    );
    assert_eq!(a.expire(end), 1);
    assert!(a.push(end, &packet(1, MIDDLE), later).unwrap().is_none());
    assert_eq!(a.expire(later), 3);
    assert_eq!(a.deadline(), None);
}
