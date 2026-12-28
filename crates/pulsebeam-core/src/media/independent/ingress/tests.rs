use super::*;

const KEY: &[u8] = &[
    0x10, 0x70, 0, 0, 0x9d, 1, 0x2a, 0x80, 2, 0x68, 1, 0, 0, 0, 8,
];
const INTER: &[u8] = &[0x10, 0x71, 0, 0, 0, 0, 0, 8];
const WAIT: Duration = Duration::from_millis(40);
const LIMIT: Usage = Usage {
    packets: 4,
    bytes: 32,
};

fn edge(starts: &[Option<u64>]) -> Ingress {
    Ingress::new(
        Codec::Vp8 {
            width: 640,
            height: 360,
        },
        Budget::new(512).unwrap(),
        starts,
        Limits {
            positions: 64.try_into().unwrap(),
            max_age: Duration::from_millis(120),
            max_idle: Duration::from_secs(2),
        },
        LIMIT,
        WAIT,
    )
    .unwrap()
}

fn packet(arrival: Instant, sequence: u64, sample: i64, marker: bool, payload: &[u8]) -> Input {
    Input {
        sequence,
        arrival,
        expires: arrival + Duration::from_secs(30),
        content: Content::Media {
            sample,
            marker,
            payload: payload.to_vec().into(),
        },
    }
}

fn received(
    now: Instant,
    transmission: Transmission,
    timestamp: u32,
    marker: bool,
    payload: &[u8],
) -> Received<'_> {
    Received {
        transmission,
        timestamp,
        marker,
        payload,
        arrival: now,
        expires: now + WAIT,
    }
}

#[test]
fn exhausted_input_discards_a_queued_picture_but_a_window_jump_does_not() {
    use Transmission::Primary;
    let now = Instant::now();
    let mut edge = edge(&[None]);
    edge.admit(0, now, received(now, Primary(1), 90, true, KEY))
        .unwrap();
    for (position, queued) in [(4098, 1), (1 << 48, 0)] {
        assert_eq!(
            edge.admit(0, now, received(now, Primary(position), 180, true, KEY)),
            Err(Refused::Source(Rejected::Epoch))
        );
        assert_eq!(edge.usage(0).unwrap().packets, queued);
    }
    assert!(edge.poll(0, now).unwrap().is_none());
    assert!(edge.deadline().is_none());
}

#[test]
fn conflicting_repair_fences_pending_input_without_affecting_siblings() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[None, None]);
    assert_eq!(
        edge.admit(0, now, received(now, Repair(3), 90, false, KEY)),
        Err(Refused::Source(Rejected::PreOrigin))
    );
    edge.admit(0, now, received(now, Primary(3), 90, false, KEY))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    edge.admit(0, now, received(now, Primary(5), 90, true, &[0, 8]))
        .unwrap();
    assert_eq!(
        edge.admit(0, now, received(now, Repair(3), 90, false, INTER)),
        Err(Refused::Source(Rejected::Conflict))
    );
    assert_eq!(edge.usage(0), Some(Usage::default()));
    assert_eq!(
        edge.admit(0, now, received(now, Primary(6), 180, true, KEY)),
        Err(Refused::Source(Rejected::Fenced))
    );
    edge.admit(1, now, received(now, Primary(3), 90, true, KEY))
        .unwrap();
    assert_eq!(edge.poll(1, now).unwrap().unwrap().first().get(), 0);
    let anchor = report(90, 0, now + WAIT);
    assert_eq!(
        edge.align(now, (1, anchor), (0, anchor), 0),
        Err(Rejection::InvalidTime)
    );
    assert_eq!(edge.deadline(), None);
}

#[test]
fn padding_and_repaired_primary_complete_a_single_range_without_a_sibling_barrier() {
    let mut edge = edge(&[Some(1), None, Some(65534)]);
    let now = Instant::now();
    edge.push(0, now, packet(now, 2, 90, true, KEY)).unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    for p in [
        received(now, Transmission::Primary(65537), 900, true, &[0, 8]),
        received(now, Transmission::Primary(65534), 900, false, &KEY[..10]),
        received(now, Transmission::Padding(65535), 0, false, &[]),
    ] {
        edge.admit(2, now, p).unwrap();
        assert!(edge.poll(2, now).unwrap().is_none());
    }
    assert_eq!(
        edge.usage(2),
        Some(Usage {
            packets: 2,
            bytes: 12
        })
    );
    let repair = received(now, Transmission::Repair(0), 900, false, &[0, 1, 0, 0, 0]);
    edge.admit(2, now, repair).unwrap();
    let frame = edge.poll(2, now).unwrap().unwrap();
    assert_eq!(
        (
            frame.first().get(),
            frame.picture().slot,
            frame.picture().number
        ),
        (0, 2, 0)
    );
    assert_eq!(frame.packets()[0].payload(), KEY);
    assert_eq!(
        edge.admit(
            2,
            now,
            received(
                now,
                Transmission::Primary(65536),
                900,
                false,
                &[0, 1, 0, 0, 0]
            )
        ),
        Err(Refused::Stale)
    );
    edge.push(0, now, packet(now, 1, 30, true, KEY)).unwrap();
    assert_eq!(
        edge.poll(0, now).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    edge.push(2, now, packet(now, 65538, 990, true, INTER))
        .unwrap();
    let delta = edge.poll(2, now).unwrap().unwrap();
    assert_eq!(delta.picture().distance, Some(1));
    assert_eq!(delta.first().get(), 1);
}

fn report(rtp: i64, nanos: i64, expires: Instant) -> Report {
    Report {
        anchor: Anchor { rtp, nanos },
        expires,
    }
}

#[test]
fn reordered_entry_and_successor_cross_sequence_and_timestamp_wrap() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let before = u32::MAX - 999;
    for head in [Primary(65535), Repair(65535)] {
        let mut edge = edge(&[Some(65535), Some(1)]);
        edge.admit(0, now, received(now, Primary(65536), 2000, true, INTER))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        let later = now + WAIT / 2;
        edge.admit(0, later, received(later, head, before, true, KEY))
            .unwrap();
        let entry = edge.poll(0, later).unwrap().unwrap();
        assert_eq!((entry.first().get(), entry.sample()), (0, -1000));
        assert_eq!(entry.packets()[0].header().timestamp, before);
        let next = edge.poll(0, later).unwrap().unwrap();
        assert_eq!((next.first().get(), next.sample()), (1, 2000));
        assert_eq!(next.picture().distance, Some(1));
        assert_eq!(edge.deadline(), None);
        assert!(!edge.take_picture_loss(0));

        // A paired report for the same instant must select the entry's cycle.
        let a = report(i64::from(before), 0, later + WAIT);
        let b = report(90_000, 0, later + WAIT);
        edge.align(later, (0, a), (1, b), 0).unwrap();
        edge.admit(1, later, received(later, Primary(1), 90_000, true, KEY))
            .unwrap();
        assert_eq!(
            edge.poll(1, later).unwrap().unwrap().sample(),
            entry.sample()
        );
    }
}

#[test]
fn an_earlier_repair_exactly_half_a_timestamp_cycle_away_is_ambiguous() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[Some(65535)]);
    edge.admit(0, now, received(now, Primary(65536), 0, true, INTER))
        .unwrap();
    assert_eq!(
        edge.admit(0, now, received(now, Repair(65535), 1 << 31, true, KEY)),
        Err(Refused::Publication(Rejection::InvalidTime))
    );
    assert!(edge.poll(0, now).unwrap().is_none());
    assert_eq!(edge.origin_slot(), None);
    assert_eq!(edge.deadline(), Some(now + WAIT));
}

#[test]
fn first_report_after_media_uses_the_same_cycle_as_the_queued_entry() {
    use Transmission::Primary;
    let now = Instant::now();
    let due = now + WAIT;
    let mut edge = edge(&[Some(1); 2]);
    edge.admit(1, now, received(now, Primary(1), 90_000, true, KEY))
        .unwrap();
    edge.poll(1, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Primary(1), 2000, true, KEY))
        .unwrap();
    assert_eq!(
        edge.poll(0, now).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    assert_eq!(edge.deadline(), Some(due));

    let wrap = 1_i64 << 32;
    let a = report(90_000, 0, due);
    let b = report(wrap - 1000, 500_000_000, due);
    edge.align(now, (1, a), (0, b), 0).unwrap();
    let first = edge.poll(0, now).unwrap().unwrap();
    assert_eq!((first.first().get(), first.sample()), (1, 138_000));

    let next = report(wrap + 8000, 600_000_000, due);
    edge.align(now, (1, a), (0, next), 0).unwrap();
    edge.admit(0, now, received(now, Primary(2), 8000, true, INTER))
        .unwrap();
    assert_eq!(edge.poll(0, now).unwrap().unwrap().sample(), 144_000);
}

#[test]
fn common_origin_crosses_wrap_before_or_after_the_candidate_arrives() {
    use Transmission::Primary;
    let now = Instant::now();
    let before = u32::MAX - 999;
    for (first, candidate, expected) in
        [(before, 2000, (1_i64 << 32) + 2000), (2000, before, -1000)]
    {
        let mut edge = edge(&[Some(1); 3]);
        edge.admit(2, now, received(now, Primary(1), first, true, KEY))
            .unwrap();
        edge.poll(2, now).unwrap().unwrap();
        edge.common_origin(0).unwrap();
        for slot in [0, 1] {
            edge.admit(slot, now, received(now, Primary(1), candidate, true, KEY))
                .unwrap();
            edge.common_origin(slot).unwrap();
            assert_eq!(edge.poll(slot, now).unwrap().unwrap().sample(), expected);
        }
    }
}

#[test]
fn ambiguous_cycle_does_not_release_or_extend_a_waiting_entry() {
    use Transmission::Primary;
    let now = Instant::now();
    let due = now + WAIT;
    let mut edge = edge(&[Some(1); 2]);
    for (slot, timestamp) in [(0, 0), (1, 1 << 31)] {
        edge.admit(slot, now, received(now, Primary(1), timestamp, true, KEY))
            .unwrap();
    }
    assert_eq!(edge.poll(0, now).unwrap().unwrap().sample(), 0);
    let anchor = report(0, 0, due);
    assert_eq!(edge.common_origin(1), Err(Rejection::InvalidTime));
    assert_eq!(
        edge.align(now, (0, anchor), (1, anchor), 0),
        Err(Rejection::InvalidTime)
    );
    assert_eq!(
        edge.poll(1, now + WAIT / 2).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    assert_eq!(edge.deadline(), Some(due));
    assert_eq!(edge.poll(1, due).unwrap_err(), Refused::Expired);
    assert_eq!(edge.usage(1), Some(Usage::default()));
    assert_eq!(edge.deadline(), None);
    edge.admit(0, due, received(due, Primary(2), 3000, true, INTER))
        .unwrap();
    let next = edge.poll(0, due).unwrap().unwrap();
    assert_eq!((next.first().get(), next.picture().distance), (1, Some(1)));
}

#[test]
fn a_contradicted_reference_fences_only_slots_still_using_it() {
    use Transmission::Primary;
    let now = Instant::now();
    let due = now + Duration::from_secs(1);
    let a = report(0, 0, due);
    let b = report(50, 0, due);
    let c = report(100, 0, due);
    for (direct, drift) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut edge = edge(&[Some(1); 3]);
        edge.admit(2, now, received(now, Primary(1), 0, true, KEY))
            .unwrap();
        edge.poll(2, now).unwrap().unwrap();
        edge.align(now, (2, a), (0, b), 1).unwrap();
        edge.align(now, (0, b), (1, c), 1).unwrap();
        edge.admit(1, now, received(now, Primary(1), 100, true, KEY))
            .unwrap();
        edge.poll(1, now).unwrap().unwrap();
        edge.admit(1, now, received(now, Primary(2), 190, true, INTER))
            .unwrap();
        if direct {
            edge.align(now, (2, a), (1, c), 1).unwrap();
        }
        if drift {
            let bad = report(952, 10_000_000, due);
            assert_eq!(
                edge.align(now, (2, a), (0, bad), 1),
                Err(Rejection::InvalidTime)
            );
        } else {
            edge.withdraw_alignment(0);
        }
        if direct {
            let next = edge.poll(1, now).unwrap().unwrap();
            assert_eq!((next.sample(), next.picture().distance), (90, Some(1)));
        } else {
            assert_eq!(edge.usage(1), Some(Usage::default()));
            assert_eq!(edge.deadline(), None);
            edge.admit(1, now, received(now, Primary(3), 280, true, INTER))
                .unwrap();
            assert_eq!(
                edge.poll(1, now).unwrap_err(),
                Refused::Publication(Rejection::AwaitAlignment)
            );
            edge.align(now, (2, a), (1, c), 1).unwrap();
            assert_eq!(
                edge.poll(1, now).unwrap_err(),
                Refused::Publication(Rejection::NeedEntry)
            );
            edge.admit(1, now, received(now, Primary(4), 370, true, KEY))
                .unwrap();
            let next = edge.poll(1, now).unwrap().unwrap();
            assert_eq!(
                (next.first().get(), next.sample(), next.picture().distance),
                (2, 270, None)
            );
        }
    }
}

#[test]
fn fenced_source_cannot_restore_alignment_by_replaying_or_refreshing_reports() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let initial = report(0, 0, now + WAIT);
    let fresh = report(900, 10_000_000, now + WAIT);
    let mut edge = edge(&[Some(1); 3]);
    edge.admit(2, now, received(now, Primary(1), 0, true, KEY))
        .unwrap();
    edge.poll(2, now).unwrap().unwrap();
    edge.common_origin(1).unwrap();
    edge.align(now, (2, initial), (0, initial), 0).unwrap();
    assert_eq!(
        edge.admit(2, now, received(now, Repair(1), 0, true, INTER)),
        Err(Refused::Source(Rejected::Conflict))
    );
    assert_eq!(edge.deadline(), None);
    for anchor in [initial, fresh] {
        assert_eq!(
            edge.align(now, (2, anchor), (0, anchor), 0),
            Err(Rejection::InvalidTime)
        );
    }
    edge.admit(0, now, received(now, Primary(1), 900, true, KEY))
        .unwrap();
    assert_eq!(
        edge.poll(0, now).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    edge.admit(1, now, received(now, Primary(1), 900, true, KEY))
        .unwrap();
    assert_eq!(edge.poll(1, now).unwrap().unwrap().sample(), 900);
    edge.align(now, (1, fresh), (0, fresh), 0).unwrap();
    assert_eq!(edge.poll(0, now).unwrap().unwrap().sample(), 900);
}

#[test]
fn paired_deadlines_follow_shorter_proof_but_not_implicit_renewal() {
    let now = Instant::now();
    let due = now + WAIT;
    let later = due + WAIT;
    let mut edge = edge(&[Some(1); 3]);
    edge.admit(
        2,
        now,
        received(now, Transmission::Primary(1), 0, true, KEY),
    )
    .unwrap();
    edge.poll(2, now).unwrap().unwrap();
    let initial = report(0, 0, later);
    edge.align(now, (2, initial), (0, initial), 0).unwrap();
    edge.align(now, (0, initial), (1, initial), 0).unwrap();
    let shorter = report(900, 10_000_000, due);
    edge.align(now, (2, shorter), (0, shorter), 0).unwrap();
    let renewed = report(1800, 20_000_000, later);
    edge.align(now, (2, renewed), (0, renewed), 0).unwrap();
    assert_eq!(edge.deadline(), Some(due));
    assert_eq!(
        edge.poll(1, due).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    assert_eq!(edge.deadline(), Some(later));
    edge.align(due, (0, renewed), (1, renewed), 0).unwrap();
    edge.withdraw_alignment(2);
    assert_eq!(edge.deadline(), None);
}

#[test]
fn a_common_origin_survives_withdrawal_of_its_report_for_another_slot() {
    let now = Instant::now();
    let mut edge = edge(&[Some(1); 3]);
    edge.admit(
        2,
        now,
        received(now, Transmission::Primary(1), 0, true, KEY),
    )
    .unwrap();
    edge.poll(2, now).unwrap().unwrap();
    edge.common_origin(0).unwrap();
    let anchor = report(0, 0, now + WAIT);
    edge.align(now, (0, anchor), (1, anchor), 0).unwrap();
    edge.withdraw_alignment(2);
    assert_eq!(edge.deadline(), Some(now + WAIT));
    edge.withdraw_alignment(0);
    assert_eq!(edge.deadline(), None);
    edge.admit(
        0,
        now,
        received(now, Transmission::Primary(1), 90, true, KEY),
    )
    .unwrap();
    assert_eq!(edge.poll(0, now).unwrap().unwrap().sample(), 90);
}

#[test]
fn paired_alignment_expires_without_renewal_by_replay_or_a_dependent_slot() {
    let now = Instant::now();
    let due = now + Duration::from_secs(1);
    let later = due + Duration::from_secs(1);
    let mut edge = edge(&[Some(1); 3]);
    let wrap = 1_i64 << 32;
    let a = report(90_000, 0, due);
    let b = report(wrap - 1000, 500_000_000, later);
    let c = report(0, 500_000_000, later);
    assert_eq!(
        edge.align(now, (2, a), (0, b), 1),
        Err(Rejection::AwaitAlignment)
    );
    edge.admit(
        2,
        now,
        received(now, Transmission::Primary(1), 90_000, true, KEY),
    )
    .unwrap();
    assert_eq!(edge.poll(2, now).unwrap().unwrap().first().get(), 0);
    edge.align(now, (2, a), (0, b), 1).unwrap();
    edge.align(now, (0, b), (1, c), 1).unwrap();
    assert_eq!(
        edge.align(now, (1, c), (0, b), 1),
        Err(Rejection::InvalidTime)
    );
    edge.admit(
        0,
        now,
        received(now, Transmission::Primary(1), 2000, true, KEY),
    )
    .unwrap();
    let first = edge.poll(0, now).unwrap().unwrap();
    assert_eq!((first.first().get(), first.sample()), (1, 138_000));
    let replay = Report {
        expires: later,
        ..a
    };
    edge.align(now, (2, replay), (0, b), 1).unwrap();
    assert_eq!(edge.deadline(), Some(due));

    let before = due - Duration::from_millis(1);
    edge.admit(
        0,
        before,
        received(before, Transmission::Primary(2), 5000, false, &INTER[..4]),
    )
    .unwrap();
    assert!(edge.poll(0, before).unwrap().is_none());
    for slot in [0, 1] {
        assert_eq!(
            edge.poll(slot, due).unwrap_err(),
            Refused::Publication(Rejection::AwaitAlignment)
        );
        assert_eq!(edge.usage(slot), Some(Usage::default()));
    }
    assert_eq!(edge.deadline(), None);
    assert_eq!(
        edge.align(due, (2, replay), (0, b), 1),
        Err(Rejection::AwaitAlignment)
    );
    edge.admit(
        2,
        due,
        received(due, Transmission::Primary(2), 180_000, true, INTER),
    )
    .unwrap();
    assert_eq!(
        edge.poll(2, due).unwrap().unwrap().picture().distance,
        Some(2)
    );

    let next_a = report(180_000, 1_000_000_000, later);
    let next_b = report(wrap + 89_001, 1_500_000_000, later);
    edge.align(due, (2, next_a), (0, next_b), 1).unwrap();
    edge.admit(
        0,
        due,
        received(due, Transmission::Primary(3), 92_000, true, INTER),
    )
    .unwrap();
    assert_eq!(
        edge.poll(0, due).unwrap_err(),
        Refused::Publication(Rejection::NeedEntry)
    );
    edge.admit(
        0,
        due,
        received(due, Transmission::Primary(4), 95_000, true, KEY),
    )
    .unwrap();
    let resumed = edge.poll(0, due).unwrap().unwrap();
    assert_eq!((resumed.first().get(), resumed.sample()), (3, 231_000));
}

#[test]
fn an_entry_after_alignment_expiry_can_still_use_a_fresh_pair_before_its_deadline() {
    let mut edge = edge(&[Some(1); 2]);
    let now = Instant::now();
    let due = now + WAIT;
    let later = due + WAIT;
    let a = report(0, 0, due);
    let b = report(50, 0, due);
    let admit = |edge: &mut Ingress, slot, at, n, timestamp, payload: &[u8]| {
        edge.admit(
            slot,
            at,
            received(at, Transmission::Primary(n), timestamp, true, payload),
        )
        .unwrap();
    };
    admit(&mut edge, 1, now, 1, 0, KEY);
    edge.poll(1, now).unwrap().unwrap();
    edge.align(now, (1, a), (0, b), 0).unwrap();
    admit(&mut edge, 0, now, 1, 50, KEY);
    edge.poll(0, now).unwrap().unwrap();

    // The first packet after expiry can arrive before the timer is serviced.
    admit(&mut edge, 0, due, 2, 3650, KEY);
    assert_eq!(
        edge.poll(0, due).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    assert_eq!(
        edge.align(due, (1, a), (0, b), 0),
        Err(Rejection::AwaitAlignment)
    );
    assert_eq!(edge.deadline(), Some(later));
    admit(&mut edge, 1, due, 2, 3600, INTER);
    assert_eq!(edge.poll(1, due).unwrap().unwrap().first().get(), 2);

    let before = later - Duration::from_millis(1);
    edge.align(
        before,
        (1, report(5400, 60_000_000, later)),
        (0, report(5450, 60_000_000, later)),
        0,
    )
    .unwrap();
    let entry = edge.poll(0, before).unwrap().unwrap();
    assert_eq!(
        (
            entry.first().get(),
            entry.sample(),
            entry.picture().distance
        ),
        (3, 3600, None)
    );
}

#[test]
fn drift_fences_only_the_affected_slot_and_cannot_be_undone_by_an_old_pair() {
    let mut edge = edge(&[Some(1); 3]);
    let now = Instant::now();
    let due = now + WAIT;
    let a = report(0, 0, due);
    let b = report(50, 0, due);
    edge.admit(
        1,
        now,
        received(now, Transmission::Primary(1), 0, true, KEY),
    )
    .unwrap();
    edge.poll(1, now).unwrap().unwrap();
    edge.common_origin(2).unwrap();
    edge.align(now, (1, a), (0, b), 1).unwrap();
    edge.admit(
        0,
        now,
        received(now, Transmission::Primary(1), 50, true, KEY),
    )
    .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    let bad = report(952, 10_000_000, due);
    assert_eq!(
        edge.align(now, (1, a), (0, bad), 1),
        Err(Rejection::InvalidTime)
    );
    assert_eq!(
        edge.align(now, (1, a), (0, b), 1),
        Err(Rejection::InvalidTime)
    );
    assert_eq!(edge.common_origin(0), Err(Rejection::InvalidTime));
    edge.admit(
        0,
        now,
        received(now, Transmission::Primary(2), 1000, true, KEY),
    )
    .unwrap();
    assert_eq!(
        edge.poll(0, now).unwrap_err(),
        Refused::Publication(Rejection::AwaitAlignment)
    );
    assert_eq!(edge.deadline(), Some(due));
    assert_eq!(edge.usage(0).unwrap().packets, 1);
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    assert_eq!(edge.usage(0), Some(Usage::default()));
    edge.admit(
        2,
        due,
        received(due, Transmission::Primary(1), 3600, true, KEY),
    )
    .unwrap();
    let sibling = edge.poll(2, due).unwrap().unwrap();
    assert_eq!((sibling.first().get(), sibling.sample()), (2, 3600));
}

#[test]
fn first_arrival_anchors_expiry_even_when_the_head_is_repaired() {
    let mut edge = edge(&[Some(10)]);
    let now = Instant::now();
    edge.push(0, now, packet(now, 10, 0, true, KEY)).unwrap();
    edge.poll(0, now).unwrap().unwrap();
    let due = now + WAIT;
    edge.push(0, now, packet(now, 13, 90, true, &[0, 8]))
        .unwrap();
    let later = now + WAIT / 2;
    edge.push(0, later, packet(later, 11, 90, false, &INTER[..4]))
        .unwrap();
    assert!(edge.poll(0, later).unwrap().is_none());
    assert_eq!(
        edge.push(0, later, packet(later, 13, 90, true, &[0, 8])),
        Err(Refused::Stale)
    );
    assert_eq!(edge.deadline(), Some(due));
    assert!(!edge.take_picture_loss(0));
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    assert!(edge.take_picture_loss(0));
    assert!(!edge.take_picture_loss(0));
    assert_eq!(edge.usage(0), Some(Usage::default()));
    assert_eq!(
        edge.push(0, due, packet(due, 12, 90, false, &[0, 7])),
        Err(Refused::Stale)
    );
    edge.push(0, due, packet(due, 14, 180, true, INTER))
        .unwrap();
    assert_eq!(
        edge.poll(0, due).unwrap_err(),
        Refused::Publication(Rejection::NeedEntry)
    );
    edge.push(0, due, packet(due, 15, 270, true, KEY)).unwrap();
    assert_eq!(edge.poll(0, due).unwrap().unwrap().first().get(), 1);
}

#[test]
fn sparse_jumps_suppression_and_capacity_never_allocate_or_reopen_a_hole() {
    let now = Instant::now();
    let mut edge = edge(&[Some(10), None]);
    let far = 1 << 46;
    for i in 0..4 {
        edge.push(0, now, packet(now, far + i, 0, false, &[0, 1]))
            .unwrap();
    }
    assert_eq!(edge.usage(0).unwrap().packets, 4);
    assert_eq!(
        edge.push(0, now, packet(now, far + 4, 0, true, KEY)),
        Err(Refused::Capacity)
    );
    assert_eq!(edge.usage(0), Some(Usage::default()));
    assert_eq!(
        edge.push(0, now, packet(now, 10, 0, true, KEY)),
        Err(Refused::Stale)
    );
    edge.push(1, now, packet(now, 99, 0, true, KEY)).unwrap();
    assert!(edge.poll(1, now).unwrap().is_some());
    edge.interrupt(1, 100);
    edge.push(1, now, packet(now, 101, 90, true, INTER))
        .unwrap();
    assert_eq!(
        edge.poll(1, now).unwrap_err(),
        Refused::Publication(Rejection::NeedEntry)
    );
}

#[test]
fn contiguous_padding_neither_consumes_picture_capacity_nor_signals_loss() {
    use Transmission::{Padding, Primary};
    let now = Instant::now();
    let mut edge = edge(&[Some(65534)]);
    edge.admit(0, now, received(now, Primary(65534), 0, true, KEY))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();

    // A single delivery turn can exceed the slot's four-packet AU budget.
    for n in 65535..65543 {
        edge.admit(0, now, received(now, Padding(n), 0, false, &[]))
            .unwrap();
    }
    assert_eq!(edge.usage(0), Some(Usage::default()));
    assert_eq!(edge.deadline(), None);
    edge.admit(0, now, received(now, Primary(65543), 90, true, INTER))
        .unwrap();
    let next = edge.poll(0, now).unwrap().unwrap();
    assert_eq!((next.first().get(), next.picture().distance), (1, Some(1)));
    assert!(!edge.take_picture_loss(0));
}

#[test]
fn reordered_padding_releases_only_the_proven_prefix_even_at_capacity() {
    use Transmission::{Padding, Primary};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    for n in [11, 12, 13, 15] {
        edge.admit(0, now, received(now, Padding(n), 0, false, &[]))
            .unwrap();
    }
    let later = now + WAIT / 2;
    edge.admit(0, later, received(later, Padding(10), 0, false, &[]))
        .unwrap();
    assert_eq!(edge.usage(0).unwrap().packets, 1);
    assert_eq!(edge.deadline(), Some(now + WAIT));
    edge.admit(0, later, received(later, Primary(14), 0, false, &KEY[..14]))
        .unwrap();
    assert!(edge.poll(0, later).unwrap().is_none());
    assert_eq!(edge.deadline(), Some(later + WAIT));
    let due = now + WAIT;
    edge.admit(0, due, received(due, Primary(16), 0, true, &[0, 8]))
        .unwrap();
    let entry = edge.poll(0, due).unwrap().unwrap();
    assert_eq!(entry.packets()[0].payload(), KEY);
    assert_eq!(edge.deadline(), None);
}

#[test]
fn contiguous_padding_behind_a_repaired_marker_has_no_picture_deadline() {
    use Transmission::{Padding, Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 0, false, &KEY[..14]))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    for n in [13, 12] {
        edge.admit(0, now, received(now, Padding(n), 0, false, &[]))
            .unwrap();
    }
    assert_eq!(edge.deadline(), Some(now + WAIT));
    edge.admit(0, now, received(now, Repair(11), 0, true, &[0, 8]))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    // The next service turn need not run until the continuation arrives.
    let later = now + WAIT;
    edge.admit(0, later, received(later, Primary(14), 90, true, INTER))
        .unwrap();
    let next = edge.poll(0, later).unwrap().unwrap();
    assert_eq!((next.first().get(), next.picture().distance), (1, Some(1)));
    assert!(!edge.take_picture_loss(0));
}

#[test]
fn expiring_padding_cannot_reopen_discarded_media_at_the_same_time() {
    use Transmission::{Padding, Primary};
    let now = Instant::now();
    let later = now + WAIT / 2;
    let due = now + WAIT;
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Padding(13), 90, false, &[]))
        .unwrap();
    edge.admit(
        0,
        later,
        received(later, Primary(12), 90, false, &KEY[..14]),
    )
    .unwrap();
    assert!(edge.poll(0, later).unwrap().is_none());
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    edge.admit(0, due, received(due, Primary(14), 90, true, KEY))
        .unwrap();
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::InvalidPicture);
    edge.admit(0, due, received(due, Primary(15), 180, true, KEY))
        .unwrap();
    let entry = edge.poll(0, due).unwrap().unwrap();
    assert_eq!((entry.first().get(), entry.sample()), (1, 180));
}

#[test]
fn discarded_marker_cannot_prove_a_boundary_across_missing_input() {
    use Transmission::{Padding, Primary};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Padding(14), 90, false, &[]))
        .unwrap();
    let later = now + WAIT / 2;
    edge.admit(0, later, received(later, Primary(12), 90, true, INTER))
        .unwrap();
    let due = now + WAIT;
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    let source = &edge.sources[0];
    assert_eq!(source.abandoned, Some(90));
    assert_eq!(source.marked, None);
}

#[test]
fn a_new_start_flag_does_not_reopen_an_expired_sample() {
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.push(0, now, packet(now, 10, 90, false, &KEY[..8]))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    let due = now + WAIT;
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    edge.push(0, due, packet(due, 11, 90, true, KEY)).unwrap();
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::InvalidPicture);
    edge.push(0, due, packet(due, 12, 180, true, KEY)).unwrap();
    assert_eq!(edge.poll(0, due).unwrap().unwrap().first().get(), 0);
}

#[test]
fn refused_queue_and_pause_do_not_issue_numbers_or_join_a_broken_chain() {
    let mut edge = edge(&[None; 2]);
    let now = Instant::now();
    let admit = |edge: &mut Ingress, n, payload: &[u8]| {
        edge.admit(
            1,
            now,
            received(
                now,
                Transmission::Primary(n),
                u32::try_from(n * 90).unwrap(),
                true,
                payload,
            ),
        )
        .unwrap();
    };
    admit(&mut edge, 1, KEY);
    assert_eq!(
        edge.poll_reserved(1, now, |count, expires| {
            assert_eq!((count, expires), (1, now + WAIT));
            None::<()>
        })
        .unwrap_err(),
        Refused::Capacity
    );
    assert!(!edge.take_picture_loss(1), "no established chain");
    admit(&mut edge, 2, KEY);
    let (first, credit) = edge
        .poll_reserved(1, now, |_, _| Some(41))
        .unwrap()
        .unwrap();
    assert_eq!(
        (first.first().get(), first.picture().number, credit),
        (0, 0, 41)
    );
    admit(&mut edge, 3, INTER);
    edge.pause(1);
    assert_eq!(edge.usage(1), Some(Usage::default()));
    admit(&mut edge, 4, INTER);
    assert_eq!(
        edge.poll(1, now).unwrap_err(),
        Refused::Publication(Rejection::NeedEntry)
    );
    assert!(!edge.take_picture_loss(1), "pause is not loss");
    admit(&mut edge, 5, KEY);
    let next = edge.poll(1, now).unwrap().unwrap();
    assert_eq!((next.first().get(), next.picture().number), (1, 1));
    admit(&mut edge, 6, INTER);
    assert_eq!(
        edge.poll_reserved(1, now, |_, _| None::<()>).unwrap_err(),
        Refused::Capacity
    );
    assert!(!edge.take_picture_loss(0));
    admit(&mut edge, 7, KEY);
    edge.poll(1, now).unwrap().unwrap();
    assert!(!edge.take_picture_loss(1), "entry supersedes unsent loss");
}

#[test]
fn cold_padding_neither_proves_a_start_nor_obstructs_one() {
    use Transmission::{Padding, Primary};
    let now = Instant::now();
    for padding in [9, 11] {
        let mut edge = edge(&[None]);
        edge.admit(0, now, received(now, Padding(padding), 0, false, &[]))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        let tail = if padding == 9 { 11 } else { 12 };
        edge.admit(0, now, received(now, Primary(tail), 90, true, &[0, 8]))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        edge.admit(0, now, received(now, Primary(10), 90, false, &KEY[..14]))
            .unwrap();
        let picture = edge.poll(0, now).unwrap().unwrap();
        assert_eq!(picture.packets()[0].payload(), KEY);
        assert_eq!(edge.usage(0), Some(Usage::default()));
    }
}

#[test]
fn lost_first_tail_does_not_block_slot_two_from_establishing_the_timeline() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[None, None, Some(10)]);
    edge.admit(
        2,
        now,
        received(now, Primary(10), u32::MAX - 89, false, &KEY[..14]),
    )
    .unwrap();
    assert!(edge.poll(2, now).unwrap().is_none());
    edge.admit(2, now, received(now, Primary(12), 90, true, KEY))
        .unwrap();
    let entry = edge.poll(2, now).unwrap().unwrap();
    assert_eq!(edge.origin_slot(), Some(2));
    assert_eq!((entry.first().get(), entry.picture().number), (0, 0));
    assert_eq!(entry.sample(), (1_i64 << 32) + 90);
    assert!(!edge.take_picture_loss(2));
    assert_eq!(
        edge.admit(
            2,
            now,
            received(now, Repair(11), u32::MAX - 89, true, &[0, 8])
        ),
        Err(Refused::Stale)
    );
}

#[test]
fn a_sibling_committing_first_requires_alignment_before_tail_bypass() {
    use Transmission::Primary;
    let now = Instant::now();
    let mut edge = edge(&[Some(10), None, Some(20)]);
    edge.admit(0, now, received(now, Primary(10), 90, false, &KEY[..14]))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    edge.admit(2, now, received(now, Primary(20), 90, true, KEY))
        .unwrap();
    edge.poll(2, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Primary(12), 180, true, KEY))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    assert_eq!(edge.deadline(), Some(now + WAIT));
    edge.common_origin(0).unwrap();
    let entry = edge.poll(0, now).unwrap().unwrap();
    assert_eq!(edge.origin_slot(), Some(2));
    assert_eq!((entry.first().get(), entry.sample()), (1, 180));
    assert_eq!(edge.deadline(), None);
}

#[test]
fn intact_entry_can_supersede_a_lost_tail_before_their_shared_deadline() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Primary(11), 90, false, &INTER[..7]))
        .unwrap();
    edge.admit(0, now, received(now, Primary(13), 180, true, KEY))
        .unwrap();
    let (entry, expires) = edge
        .poll_reserved(0, now, |_, due| Some(due))
        .unwrap()
        .unwrap();
    assert_eq!((entry.sample(), expires), (180, now + WAIT));
    assert_eq!((entry.first().get(), entry.picture().distance), (1, None));
    assert_eq!(edge.usage(0), Some(Usage::default()));
    assert_eq!(edge.deadline(), None);
    assert_eq!(
        edge.admit(0, now, received(now, Repair(12), 90, true, &[0, 8])),
        Err(Refused::Stale)
    );
}

#[test]
fn an_unproved_or_nonadvancing_entry_cannot_displace_a_repairable_partial() {
    for (sample, payload) in [(90, KEY), (45, KEY), (180, INTER), (180, &KEY[..8])] {
        let now = Instant::now();
        let mut edge = edge(&[Some(10)]);
        edge.push(0, now, packet(now, 10, 0, true, KEY)).unwrap();
        edge.poll(0, now).unwrap().unwrap();
        edge.push(0, now, packet(now, 11, 90, false, &INTER[..7]))
            .unwrap();
        edge.push(0, now, packet(now, 13, sample, true, payload))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        let later = now + WAIT / 2;
        edge.push(0, later, packet(later, 12, 90, true, &[0, 8]))
            .unwrap();
        let repaired = edge.poll(0, later).unwrap().unwrap();
        assert_eq!(
            (repaired.sample(), repaired.picture().distance),
            (90, Some(1))
        );
    }
}

#[test]
fn expired_partial_does_not_strand_a_later_entry_behind_the_lost_tail() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Primary(11), 90, false, &INTER[..4]))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    let later = now + WAIT / 2;
    edge.admit(
        0,
        later,
        received(later, Primary(13), 180, false, &KEY[..14]),
    )
    .unwrap();
    assert!(edge.poll(0, later).unwrap().is_none());
    let due = now + WAIT;
    edge.admit(0, due, received(due, Primary(14), 180, true, &[0, 8]))
        .unwrap();
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    let entry = edge.poll(0, due).unwrap().unwrap();
    assert_eq!((entry.first().get(), entry.picture().distance), (1, None));
    assert_eq!(edge.deadline(), None);
    assert_eq!(
        edge.admit(0, due, received(due, Repair(12), 90, true, &[0, 7, 8])),
        Err(Refused::Stale)
    );
}

#[test]
fn expired_fragment_does_not_leave_its_own_tail_blocking_the_next_entry() {
    use Transmission::{Padding, Primary, Repair};
    for marked in [false, true] {
        let now = Instant::now();
        let mut edge = edge(&[Some(10)]);
        edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
            .unwrap();
        edge.poll(0, now).unwrap().unwrap();
        edge.admit(0, now, received(now, Primary(11), 90, false, &INTER[..4]))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        let later = now + WAIT / 2;
        for packet in [
            received(later, Primary(15), 180, true, KEY),
            received(later, Padding(13), 90, false, &[]),
            received(later, Primary(14), 90, marked, &[0, 8]),
        ] {
            edge.admit(0, later, packet).unwrap();
        }
        let due = now + WAIT;
        let entry = if marked {
            edge.poll(0, later)
                .unwrap()
                .expect("proven entry after marked tail")
        } else {
            assert!(edge.poll(0, later).unwrap().is_none());
            assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
            assert_eq!(edge.poll(0, due).unwrap_err(), Refused::InvalidPicture);
            edge.poll(0, due).unwrap().unwrap()
        };
        assert_eq!(
            (
                entry.first().get(),
                entry.picture().number,
                entry.picture().distance
            ),
            (1, 1, None)
        );
        assert_eq!(entry.sample(), 180);
        assert_eq!(edge.deadline(), None);
        assert_eq!(edge.usage(0), Some(Usage::default()));
        assert_eq!(
            edge.admit(0, due, received(due, Repair(12), 90, false, &[0, 0, 0, 0])),
            Err(Refused::Stale)
        );
    }
}

#[test]
fn an_unrelated_tail_after_expiry_still_waits_for_repair() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 0, false, &KEY[..4]))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    let later = now + WAIT / 2;
    edge.admit(0, later, received(later, Primary(12), 90, true, &[0, 8]))
        .unwrap();
    edge.admit(0, later, received(later, Primary(13), 180, true, KEY))
        .unwrap();
    let due = now + WAIT;
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    assert!(edge.poll(0, due).unwrap().is_none());
    assert_eq!(edge.deadline(), Some(later + WAIT));
    edge.admit(0, due, received(due, Repair(11), 90, false, &KEY[..14]))
        .unwrap();
    for sample in [90, 180] {
        assert_eq!(edge.poll(0, due).unwrap().unwrap().sample(), sample);
    }
}

#[test]
fn a_complete_entry_can_supersede_a_missing_picture_across_wrap() {
    use Transmission::{Padding, Primary, Repair};
    let mut edge = edge(&[Some(65534)]);
    let now = Instant::now();
    edge.admit(
        0,
        now,
        received(now, Primary(65534), u32::MAX - 89, true, KEY),
    )
    .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    // 65535 never arrived. The next picture's own gap still needs repair.
    edge.admit(0, now, received(now, Primary(65538), 90, true, &[0, 8]))
        .unwrap();
    let later = now + WAIT / 2;
    edge.admit(0, later, received(later, Repair(0), 90, false, &KEY[..14]))
        .unwrap();
    assert!(edge.poll(0, later).unwrap().is_none());
    edge.admit(0, later, received(later, Padding(65537), 90, false, &[]))
        .unwrap();
    let (entry, expires) = edge
        .poll_reserved(0, later, |_, due| Some(due))
        .unwrap()
        .unwrap();
    assert_eq!(expires, now + WAIT);
    assert_eq!(
        (
            entry.first().get(),
            entry.picture().number,
            entry.picture().distance
        ),
        (1, 1, None)
    );
    assert_eq!(entry.sample(), (1_i64 << 32) + 90);
    assert_eq!(edge.usage(0), Some(Usage::default()));
    assert!(!edge.take_picture_loss(0));
    assert_eq!(
        edge.admit(0, later, received(later, Repair(65535), 0, true, INTER)),
        Err(Refused::Stale)
    );
    edge.admit(0, later, received(later, Primary(65539), 180, true, INTER))
        .unwrap();
    assert_eq!(
        edge.poll(0, later).unwrap().unwrap().picture().distance,
        Some(1)
    );
}

#[test]
fn reverse_entry_scan_visits_each_continuation_only_at_arrival_and_completion() {
    let now = Instant::now();
    let mut packets: Vec<_> = (0..64)
        .map(|n| packet(now, n, 90, n == 63, &[0, 8]))
        .collect();
    packets[0].content = Content::Padding;
    packets[1] = packet(now, 1, 90, false, KEY);
    let mut scan = EntryScan {
        first: 63,
        sample: None,
        next: Some(63),
    };
    let mut visits = 0;
    for first in (0..64).rev() {
        let entry = scan.complete(
            first,
            |position| {
                visits += 1;
                packets.get(usize::try_from(position).unwrap())
            },
            |_, payload| super::super::vp8::starts_frame(payload),
        );
        assert_eq!(entry.is_some(), first == 1);
        if first > 1 {
            assert!(visits <= 2 * (64 - first));
        }
    }
    assert!(visits <= 3 * 64);
}

#[test]
fn repaired_entry_does_not_wait_for_the_following_picture() {
    use Transmission::{Padding, Primary, Repair};
    for successor in [Padding(14), Primary(14), Primary(15)] {
        let now = Instant::now();
        let later = now + WAIT / 2;
        let mut edge = edge(&[Some(10)]);
        edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
            .unwrap();
        edge.poll(0, now).unwrap().unwrap();
        edge.admit(0, now, received(now, Primary(12), 180, false, &KEY[..14]))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        let tail = match successor {
            Padding(_) => received(later, successor, 270, false, &[]),
            Primary(14) => received(later, successor, 270, false, &INTER[..7]),
            _ => received(later, successor, 270, true, &[0, 8]),
        };
        edge.admit(0, later, tail).unwrap();
        assert!(edge.poll(0, later).unwrap().is_none());
        edge.admit(0, later, received(later, Repair(13), 180, true, &[0, 8]))
            .unwrap();
        let (entry, due) = edge
            .poll_reserved(0, later, |_, at| Some(at))
            .unwrap()
            .unwrap();
        assert_eq!((entry.sample(), due), (180, now + WAIT));
        assert!(edge.poll(0, later).unwrap().is_none());
        let next = match successor {
            Padding(_) => received(later, Primary(15), 270, true, INTER),
            Primary(14) => received(later, Primary(15), 270, true, &[0, 8]),
            _ => received(later, Repair(14), 270, false, &INTER[..7]),
        };
        edge.admit(0, later, next).unwrap();
        let next = edge.poll(0, later).unwrap().unwrap();
        assert_eq!((next.sample(), next.picture().distance), (270, Some(1)));
        assert_eq!(edge.deadline(), None);
    }
}

#[test]
fn refusal_of_a_gap_entry_fences_the_hole_without_issuing_a_range() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.admit(0, now, received(now, Primary(10), 90, true, KEY))
        .unwrap();
    edge.poll(0, now).unwrap().unwrap();
    edge.admit(0, now, received(now, Primary(12), 270, true, KEY))
        .unwrap();
    assert_eq!(
        edge.poll_reserved(0, now, |_, _| None::<()>).unwrap_err(),
        Refused::Capacity
    );
    assert!(edge.take_picture_loss(0));
    assert_eq!(
        edge.admit(0, now, received(now, Repair(11), 180, true, INTER)),
        Err(Refused::Stale)
    );
    edge.admit(0, now, received(now, Primary(13), 360, true, INTER))
        .unwrap();
    assert_eq!(
        edge.poll(0, now).unwrap_err(),
        Refused::Publication(Rejection::NeedEntry)
    );
    edge.admit(0, now, received(now, Primary(14), 450, true, KEY))
        .unwrap();
    let fresh = edge.poll(0, now).unwrap().unwrap();
    assert_eq!((fresh.first().get(), fresh.picture().number), (1, 1));
}

#[test]
fn an_unproved_entry_after_a_gap_does_not_cancel_repair() {
    for (sample, payload) in [
        (180, INTER),
        (180, &KEY[..8]),
        (180, &[0, 8][..]),
        (0, KEY),
        (-90, KEY),
        (1 << 31, KEY),
    ] {
        let mut edge = edge(&[Some(10)]);
        let now = Instant::now();
        edge.push(0, now, packet(now, 10, 0, true, KEY)).unwrap();
        edge.poll(0, now).unwrap().unwrap();
        edge.push(0, now, packet(now, 12, sample, true, payload))
            .unwrap();
        // Even a contiguous successor needs independent entry evidence
        // and a distinct sample from the orphaned marker.
        let successor = if sample == 180 { KEY } else { INTER };
        edge.push(0, now, packet(now, 13, 180, true, successor))
            .unwrap();
        let later = now + WAIT / 2;
        for at in [now, later] {
            assert!(edge.poll(0, at).unwrap().is_none());
            assert_eq!(edge.deadline(), Some(now + WAIT));
        }
        edge.push(0, later, packet(later, 11, 90, true, INTER))
            .unwrap();
        let repaired = edge.poll(0, later).unwrap().unwrap();
        assert_eq!(
            (repaired.sample(), repaired.picture().distance),
            (90, Some(1))
        );
    }
}

#[test]
fn earlier_repairs_do_not_reschedule_a_rejected_successor() {
    let now = Instant::now();
    let mut edge = edge(&[Some(0)]);
    edge.push(0, now, packet(now, 0, 0, true, KEY)).unwrap();
    edge.poll(0, now).unwrap().unwrap();
    for (n, sample, marker, payload) in [
        (50, 50, true, &[0, 8][..]),
        (52, 51, true, &[0, 8][..]),
        (51, 51, false, &INTER[..7]),
    ] {
        edge.push(0, now, packet(now, n, sample, marker, payload))
            .unwrap();
    }
    assert_eq!(edge.sources[0].boundaries.ready.len(), 1);
    assert!(edge.poll(0, now).unwrap().is_none());
    for n in 1u32..49 {
        edge.push(0, now, packet(now, n.into(), n.into(), true, INTER))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_some());
        let boundaries = &edge.sources[0].boundaries;
        assert!(boundaries.ready.is_empty());
        assert_eq!(boundaries.waiting.len(), 1);
        assert!(edge.poll(0, now).unwrap().is_none());
    }
    assert_eq!(edge.poll(0, now + WAIT).unwrap_err(), Refused::Expired);
    assert!(edge.sources[0].boundaries.waiting.is_empty());
}

#[test]
fn a_rejected_successor_cannot_block_a_later_independent_entry() {
    let now = Instant::now();
    let mut edge = edge(&[Some(10)]);
    edge.push(0, now, packet(now, 10, 0, true, KEY)).unwrap();
    edge.poll(0, now).unwrap().unwrap();
    for (n, sample, payload) in [(12, 90, &[0, 8][..]), (13, 180, INTER)] {
        edge.push(0, now, packet(now, n, sample, true, payload))
            .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
    }
    edge.push(0, now, packet(now, 14, 270, true, KEY)).unwrap();
    let recovered = edge.poll(0, now).unwrap().unwrap();
    assert_eq!(
        (recovered.sample(), recovered.picture().distance),
        (270, None)
    );
    assert_eq!(edge.deadline(), None);
}

#[test]
fn a_closed_slot_can_reenter_beyond_a_gap_without_reopening_a_refused_sample() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    for orphan in [false, true] {
        let mut edge = edge(&[Some(10)]);
        edge.admit(0, now, received(now, Primary(10), 0, true, KEY))
            .unwrap();
        edge.poll(0, now).unwrap().unwrap();
        edge.admit(0, now, received(now, Primary(11), 90, true, INTER))
            .unwrap();
        assert_eq!(
            edge.poll_reserved(0, now, |_, _| None::<()>).unwrap_err(),
            Refused::Capacity
        );
        if orphan {
            // A repeated start at the refused sample is not a new entry.
            edge.admit(0, now, received(now, Primary(13), 90, true, KEY))
                .unwrap();
            assert!(edge.poll(0, now).unwrap().is_none());
        }
        let first = if orphan { 14 } else { 13 };
        edge.admit(
            0,
            now,
            received(now, Primary(first + 1), 270, true, &[0, 8]),
        )
        .unwrap();
        assert!(edge.poll(0, now).unwrap().is_none());
        let later = now + WAIT / 2;
        edge.admit(
            0,
            later,
            received(later, Primary(first), 270, false, &KEY[..14]),
        )
        .unwrap();
        let entry = edge.poll(0, later).unwrap().expect("complete re-entry");
        assert_eq!(
            (
                entry.first().get(),
                entry.sample(),
                entry.picture().distance
            ),
            (1, 270, None)
        );
        assert_eq!(edge.deadline(), None);
        assert!(!edge.take_picture_loss(0));
        assert_eq!(
            edge.admit(0, later, received(later, Repair(12), 180, true, INTER)),
            Err(Refused::Stale)
        );
    }
}

#[test]
fn a_marked_boundary_keeps_the_next_entry_repairable_while_closed() {
    use Transmission::{Primary, Repair};
    let mut edge = edge(&[Some(10)]);
    let now = Instant::now();
    edge.admit(0, now, received(now, Primary(10), 90, true, INTER))
        .unwrap();
    assert_eq!(
        edge.poll(0, now).unwrap_err(),
        Refused::Publication(Rejection::NeedEntry)
    );
    edge.admit(0, now, received(now, Primary(12), 270, true, INTER))
        .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    edge.admit(0, now, received(now, Repair(11), 180, true, KEY))
        .unwrap();
    let entry = edge.poll(0, now).unwrap().unwrap();
    let next = edge.poll(0, now).unwrap().unwrap();
    assert_eq!((entry.sample(), next.sample()), (180, 270));
    assert_eq!(next.picture().distance, Some(1));
}

#[test]
fn a_second_marker_does_not_forfeit_a_repairable_cold_entry() {
    use Transmission::{Primary, Repair};
    let now = Instant::now();
    for (sequence, payload) in [(12, INTER), (12, &KEY[..8]), (13, &[0, 8][..])] {
        let mut edge = edge(&[None]);
        edge.admit(0, now, received(now, Primary(11), 90, true, &[0, 8]))
            .unwrap();
        let later = now + WAIT / 2;
        edge.admit(
            0,
            later,
            received(later, Primary(sequence), 180, true, payload),
        )
        .unwrap();
        assert!(edge.poll(0, later).unwrap().is_none());
        assert_eq!(edge.deadline(), Some(now + WAIT));
        edge.admit(0, later, received(later, Repair(10), 90, false, &KEY[..14]))
            .unwrap();
        let first = edge.poll(0, later).unwrap().unwrap();
        assert_eq!((first.sample(), first.first().get()), (90, 0));
        if payload == INTER {
            let next = edge.poll(0, later).unwrap().unwrap();
            assert_eq!((next.sample(), next.picture().distance), (180, Some(1)));
        }
    }
}

#[test]
fn a_complete_successor_can_start_a_cold_slot_across_an_orphaned_marker() {
    use Transmission::{Padding, Primary, Repair};
    let now = Instant::now();
    for initial in [None, Some(10)] {
        let mut edge = edge(&[None, None, initial]);
        for input in [
            received(now, Primary(11), 90, true, &[0, 8]),
            received(now, Primary(13), 180, true, KEY),
        ] {
            edge.admit(2, now, input).unwrap();
            assert!(edge.poll(2, now).unwrap().is_none());
        }
        edge.admit(2, now, received(now, Padding(12), 90, false, &[]))
            .unwrap();
        let entry = edge.poll(2, now).unwrap().unwrap();
        assert_eq!(
            (entry.sample(), entry.first().get(), entry.picture().number),
            (180, 0, 0)
        );
        assert_eq!(edge.origin_slot(), Some(2));
        assert_eq!(edge.deadline(), None);
        assert_eq!(
            edge.admit(2, now, received(now, Repair(10), 90, false, &KEY[..14])),
            Err(Refused::Stale)
        );
    }
}

#[test]
fn two_cold_markers_before_poll_do_not_displace_a_provable_start() {
    let now = Instant::now();
    let mut edge = edge(&[None]);
    for (sequence, sample, payload) in [(10, 0, KEY), (11, 90, INTER)] {
        edge.admit(
            0,
            now,
            received(now, Transmission::Primary(sequence), sample, true, payload),
        )
        .unwrap();
    }
    let first = edge.poll(0, now).unwrap().unwrap();
    let second = edge.poll(0, now).unwrap().unwrap();
    assert_eq!((first.sample(), second.sample()), (0, 90));
    assert_eq!(second.picture().distance, Some(1));
}

#[test]
fn cold_tail_is_not_a_start_and_earlier_media_expiry_wins() {
    let mut edge = edge(&[None]);
    let now = Instant::now();
    let due = now + Duration::from_millis(5);
    edge.push(
        0,
        now,
        Input {
            expires: due,
            ..packet(now, 20, 0, true, &[0, 8])
        },
    )
    .unwrap();
    assert!(edge.poll(0, now).unwrap().is_none());
    assert_eq!(edge.deadline(), Some(due));
    assert_eq!(edge.poll(0, due).unwrap_err(), Refused::Expired);
    edge.push(0, due, packet(due, 21, 90, true, KEY)).unwrap();
    assert!(edge.poll(0, due).unwrap().is_some());
}
