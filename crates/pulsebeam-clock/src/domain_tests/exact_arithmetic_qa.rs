use super::*;

#[test]
fn minimum_tick_can_be_bridged_without_moving_assignment() {
    let mut clock = domain(78);
    let track = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let first = sample(track, i128::MIN);
    let now = at(1_000_000_000);
    clock.bootstrap_track(first, now, now).unwrap();
    let before = clock.project_rtp(first, now).unwrap();
    clock
        .observe_sender_report(sr(first, 1_000_000_000, now.as_nanos()), first.tick, now)
        .unwrap();
    assert_eq!(clock.project_rtp(first, now).unwrap().global, before.global);
}

#[test]
fn valid_rtp_reports_are_invariant_to_extreme_extended_tick_origins() {
    for origin in [0, i128::MAX - 4_800, i128::MIN] {
        let mut clock = domain(67);
        let track = clock.bind_track(0, ClockRate::OPUS).unwrap();
        let first = sample(track, origin);
        let second = sample(track, origin + 4_800);
        let now = at(1_130_000_000);
        clock
            .observe_sender_report(
                sr(first, 1_000_000_000, 1_030_000_000),
                first.tick,
                at(1_030_000_000),
            )
            .unwrap();
        let old = clock.project_rtp(first, now).unwrap();
        let frontier = clock.project_rtp(second, now).unwrap();
        // Both reports and the full 100 ms between them are representable.
        assert_eq!(
            clock.observe_sender_report(
                sr(second, 1_100_000_000, now.as_nanos()),
                second.tick,
                now
            ),
            Ok(()),
            "shifting the tick origin to {origin} must not invalidate a nominal-rate report"
        );
        assert_eq!(clock.project_rtp(first, now).unwrap().global, old.global);
        assert_eq!(
            clock.project_rtp(second, now).unwrap().global,
            frontier.global
        );
    }
}

#[test]
fn sender_report_intervals_keep_prior_drift_constraints() {
    // The middle report is compatible with the first only on a smaller
    // interval than its stated uncertainty. The last exact report must
    // be reachable from that intersection, not the entire middle interval.
    for (offset, expected) in [(200_000, Ok(())), (200_001, Err(Error::OutOfWindow))] {
        let mut clock = domain(69);
        let track = clock.bind_track(0, ClockRate::OPUS).unwrap();
        let first = sample(track, 0);
        let middle = sample(track, 4_800);
        let last = sample(track, 9_600);
        let mut b = sr(middle, 1_100_150_000, 1_130_000_000);
        b.uncertainty_ns = 75_000;
        for report in [sr(first, 1_000_000_000, 1_030_000_000), b] {
            clock
                .observe_sender_report(report, report.sample.tick, report.received_at)
                .unwrap();
        }
        let now = at(1_230_000_000);
        let before = clock.project_rtp(last, now).unwrap();
        assert_eq!(
            clock.observe_sender_report(
                sr(last, 1_200_000_000 + offset, now.as_nanos()),
                last.tick,
                now
            ),
            expected
        );
        let after = clock.project_rtp(last, now).unwrap();
        assert_eq!(after.global, before.global);
        if expected.is_err() {
            assert_eq!(after, before);
        }
    }
}
