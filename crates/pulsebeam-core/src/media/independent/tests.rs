use super::*;

const CODEC: Codec = Codec::Vp8 {
    width: 640,
    height: 360,
};

fn unit(slot: u8, sample: i64, entry: bool) -> Unit {
    Unit {
        slot,
        sample,
        entry,
        payloads: vec![Bytes::from_static(&[1])],
    }
}

fn reports() -> ((u8, Anchor), (u8, Anchor)) {
    (
        (
            2,
            Anchor {
                rtp: 90000,
                nanos: 0,
            },
        ),
        (
            0,
            Anchor {
                rtp: 42,
                nanos: 500_000_000,
            },
        ),
    )
}

#[test]
fn first_active_does_not_wait_and_alignment_never_steps_committed_time() {
    let mut p = Publisher::new(CODEC, Budget::MAX);
    let mut au = unit(2, 90000, true);
    au.payloads.push(Bytes::from_static(&[2]));
    let first = p.commit(au).unwrap();
    assert_eq!(first.sample(), 90000);
    for i in 0..2 {
        let fragment = first.packets()[i].original().unwrap();
        assert_eq!(fragment.profile, Profile::Vp8);
        assert_eq!(fragment.timestamp, 90000);
        assert_eq!(fragment.dd.count(), 3);
        assert_eq!(fragment.position.get(), i as u64);
        assert_eq!(fragment.marker, i == 1);
        assert_eq!(
            Picture::decode(fragment.dd.count(), fragment.marker, fragment.dd.bytes()),
            Some((first.picture(), i == 0))
        );
    }
    assert_eq!(first.packets().len(), 2);
    assert_eq!(
        p.commit(unit(0, 42, true)).unwrap_err(),
        Rejection::AwaitAlignment
    );
    assert_eq!(
        p.commit(unit(2, 93000, false)).unwrap().picture().distance,
        Some(1)
    );
    let (a, b) = reports();
    p.align(a, b, 0).unwrap();
    assert_eq!(
        p.commit(unit(0, 1042, false)).unwrap_err(),
        Rejection::NeedEntry
    );
    let other = p.commit(unit(0, 3042, true)).unwrap();
    assert_eq!(other.sample(), 138000);
    assert_eq!(other.first().get(), 3);
    let later = p.commit(unit(2, 96000, false)).unwrap();
    assert_eq!(later.picture().distance, Some(2));
    p.interrupt(2);
    let bad = (0, Anchor { rtp: 41, ..b.1 });
    p.align(a, bad, 1).unwrap();
    assert_eq!(p.commit(unit(0, 6042, false)).unwrap().sample(), 141000);
    assert_eq!(p.align(a, bad, 0), Err(Rejection::InvalidTime));
    assert_eq!(
        p.commit(unit(0, 9042, true)).unwrap_err(),
        Rejection::AwaitAlignment
    );
    p.align(a, b, 0).unwrap();
    assert_eq!(
        p.commit(unit(0, 12042, false)).unwrap_err(),
        Rejection::NeedEntry
    );
    assert_eq!(p.commit(unit(0, 15042, true)).unwrap().sample(), 150000);
}

#[test]
fn cold_transit_selects_a_middle_fragment_without_the_codec_or_picture_start() {
    use crate::fabric::canonical::Priority;
    let mut p = Publisher::new(CODEC, Budget::MAX);
    let mut au = unit(2, -1, true);
    au.payloads = vec![Bytes::from_static(&[1]); 3];
    let mut packets = p.commit(au).unwrap().into_packets();
    let middle = packets.remove(1);
    let original = middle.original().unwrap();
    assert_eq!(original.position.get(), 1);
    assert_eq!(original.timestamp, u32::MAX);
    assert!(!original.marker);
    let selection = original.dd.selection();
    assert_eq!(selection.select(4).unwrap().priority, Priority::Protect);
    assert_eq!(selection.select(1).unwrap().priority, Priority::Prune);
    assert_eq!(selection.select(5).unwrap().priority, Priority::Protect);
    assert!(selection.select(0).is_none());
}

#[test]
fn entire_range_must_fit_before_numbering_or_starting_a_clock() {
    for budget in [512, 1200, 1232] {
        let mut p = Publisher::new(CODEC, Budget::new(budget).unwrap());
        let limit = usize::from(budget) - 50;
        let mut bad = unit(1, 0, true);
        bad.payloads.push(Bytes::from(vec![0; limit + 1]));
        assert_eq!(p.commit(bad).unwrap_err(), Rejection::PacketLimit);
        assert!(!p.slots[1].picture_loss, "no established chain");
        let mut good = unit(0, 0, true);
        good.payloads = vec![Bytes::from(vec![0; limit]); 2];
        let accepted = p.commit(good).unwrap();
        assert_eq!(accepted.first().get(), 0);
        assert_eq!(accepted.picture().number, 0);
        assert_eq!(accepted.packets().len(), 2);
        p.next = (1 << 48) - 1;
        let mut overflow = unit(0, 1, true);
        overflow.payloads.push(Bytes::from_static(&[1]));
        assert_eq!(p.commit(overflow).unwrap_err(), Rejection::Exhausted);
        assert_eq!(
            p.commit(unit(0, 2, true)).unwrap_err(),
            Rejection::Exhausted
        );
    }
}

#[test]
fn sparse_slots_cannot_alias_an_old_predecessor() {
    for (ordinal, position, valid) in [
        (4096, 65535, true),
        (4097, 65535, false),
        (3, 65536, false),
        (65539, 65539, false),
    ] {
        let mut p = Publisher::new(CODEC, Budget::MAX);
        p.commit(unit(0, 0, true)).unwrap();
        p.ordinal = ordinal;
        p.next = position;
        let result = p.commit(unit(0, 1, false));
        assert_eq!(p.slots[0].picture_loss, !valid);
        if valid {
            assert_eq!(result.unwrap().picture().distance, Some(4096));
        } else {
            assert_eq!(result.unwrap_err(), Rejection::NeedEntry);
            let entry = p.commit(unit(0, 2, true)).unwrap();
            assert!(!p.slots[0].picture_loss, "entry supersedes pending loss");
            assert_eq!(entry.first().get(), position);
            assert_eq!(entry.picture().distance, None);
        }
    }
}
