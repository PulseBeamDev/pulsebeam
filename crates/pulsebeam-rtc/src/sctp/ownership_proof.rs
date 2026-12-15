use super::{
    CHANNEL_NOTIFICATIONS,
    ownership::{self, Delivery, Generation, StreamUse},
};

fn streams(allow_reserved: bool, ignore_peer_count: bool) -> (usize, usize) {
    let mut cases = 0;
    let mut differences = 0;
    for count in [None, Some(0), Some(1), Some(8), Some(u16::MAX)] {
        for sid in 0..=u16::MAX {
            let valid = (1..u16::MAX).contains(&sid);
            for (kind, expect) in [
                (StreamUse::Declare, valid && count.is_none_or(|n| sid < n)),
                (
                    StreamUse::ActivateDeclaration,
                    valid && count.is_some_and(|n| sid < n),
                ),
            ] {
                let actual = match kind {
                    StreamUse::Declare if allow_reserved => count.is_none_or(|n| sid < n),
                    StreamUse::ActivateDeclaration if ignore_peer_count => valid && count.is_some(),
                    _ => ownership::admits_stream(sid, count, kind),
                };
                cases += 1;
                differences += usize::from(actual != expect);
            }
        }
    }
    (cases, differences)
}

fn limits(swap_directions: bool) -> (usize, usize) {
    let mut cases = 0;
    let mut differences = 0;
    let bytes = [
        0,
        1,
        11,
        12,
        13,
        65_535,
        65_536,
        65_537,
        1036,
        1058,
        usize::MAX,
    ];
    for n in bytes {
        for peer in bytes {
            for local in bytes {
                for buffered in [0, 1, 65_536, usize::MAX] {
                    let expected = (
                        (1..=peer.min(buffered)).contains(&n),
                        (1..=local).contains(&n),
                    );
                    let actual = (
                        ownership::fits_outbound(
                            n,
                            if swap_directions { local } else { peer },
                            buffered,
                        ),
                        ownership::fits_inbound(n, local),
                    );
                    cases += 1;
                    differences += usize::from(actual != expected);
                }
            }
        }
    }
    (cases, differences)
}

fn resets(one_sided: bool, skip_fifo: bool) -> (usize, usize) {
    let mut differences = 0;
    for bits in 0..64 {
        let [incoming, outgoing, failed, connecting, event, message] =
            [1, 2, 4, 8, 16, 32].map(|mask| bits & mask != 0);
        let confirmed = if one_sided {
            outgoing && !failed
        } else {
            ownership::reset_confirmed(incoming, outgoing, failed)
        };
        let drained = ownership::native_drained(connecting, event, message && !skip_fifo);
        // The only reusable state has both confirmations and no pending native work.
        differences += usize::from((confirmed && drained) != (bits == 3));
    }
    (64, differences)
}

fn notifications(ignore_generation: bool, ignore_queued_credit: bool) -> (usize, usize) {
    let mut cases = 0;
    let mut differences = 0;
    let generations = [None, Generation::new(1), Generation::new(2)];
    for queued in generations {
        for current in generations {
            for open in [false, true] {
                for (kind, expected) in [
                    (
                        Delivery::OpenChannel,
                        matches!((queued, current), (Some(q), Some(c)) if q == c) && open,
                    ),
                    (
                        Delivery::Terminal,
                        match current {
                            None => true,
                            Some(c) => queued == Some(c),
                        },
                    ),
                ] {
                    let actual = kind.allows(
                        if ignore_generation && current.is_some() {
                            current
                        } else {
                            queued
                        },
                        current,
                        open,
                    );
                    cases += 1;
                    differences += usize::from(actual != expected);
                }
            }
        }
    }
    let max = usize::from(CHANNEL_NOTIFICATIONS);
    for queued in [0, 1, max - 1, max, 2 * max, usize::MAX] {
        for future in [0, 1, max - 1, max, 2 * max, usize::MAX] {
            for extra in [0, 1, max] {
                let expected =
                    usize::try_from(queued as u128 + future as u128 + extra as u128).ok();
                let actual = ownership::required_event_slots(
                    if ignore_queued_credit { 0 } else { queued },
                    future,
                    extra,
                );
                cases += 1;
                differences += usize::from(actual != expected);
                // Emitting a prepaid notification transfers one credit, not two.
                if future > 0 && queued < usize::MAX {
                    assert_eq!(
                        ownership::required_event_slots(queued + 1, future - 1, extra),
                        expected
                    );
                }
            }
        }
    }
    (cases, differences)
}

#[test]
fn bounded_owner_relation_rejects_semantic_controls() {
    println!();
    for (property, (cases, differences)) in [
        ("stream_admission", streams(false, false)),
        ("directional_limits", limits(false)),
        ("reset_and_native_drain", resets(false, false)),
        (
            "notifications_and_event_credit",
            notifications(false, false),
        ),
    ] {
        assert!(cases > 0);
        assert_eq!(differences, 0, "{property}");
        println!("sctp-owner-cases {property} {cases}");
    }
    for (mutation, (_, differences)) in [
        ("allow_reserved_streams", streams(true, false)),
        ("skip_peer_capacity_recheck", streams(false, true)),
        ("use_local_bound_for_outbound", limits(true)),
        ("accept_one_sided_reset", resets(true, false)),
        ("skip_native_receive_drain", resets(false, true)),
        ("ignore_notification_generation", notifications(true, false)),
        ("forget_unconsumed_event_credit", notifications(false, true)),
    ] {
        assert!(differences > 0, "control did not falsify {mutation}");
        println!("sctp-owner-control {mutation} {differences}");
    }
}
