use super::*;

#[test]
fn track_switch_is_continuous_and_keeps_fallback_reordering() {
    let mut clock = domain(12);
    let audio = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let first = sample(audio, 0);
    let frontier = sample(audio, 4_800);
    clock
        .bootstrap_track(first, at(100_000_000), at(100_000_000))
        .unwrap();
    let now = at(200_000_000);
    let before = clock.project_rtp(frontier, now).unwrap();
    let preceding = sample(audio, frontier.tick - 1);
    let old = [first, preceding].map(|sample| clock.project_rtp(sample, now).unwrap());
    let report = sr(frontier, 160_000_000, at(180_000_000).as_nanos());
    clock
        .observe_sender_report(report, frontier.tick, now)
        .unwrap();
    assert_eq!(
        clock.project_rtp(frontier, now).unwrap().global,
        before.global
    );
    assert_eq!(
        [first, preceding].map(|sample| clock.project_rtp(sample, now).unwrap()),
        old
    );
    assert!(old[1].global < before.global);
    assert!(
        clock
            .project_rtp(sample(audio, frontier.tick + 1), now)
            .unwrap()
            .global
            > before.global
    );
    let mut last = before;
    for n in 1_i128..=40 {
        let tick = 4_800 + n * 2_400;
        let elapsed = u64::try_from(n).unwrap() * 50_000_000;
        let item = clock
            .project_rtp(sample(audio, tick), at(200_000_000 + elapsed))
            .unwrap();
        let cadence = item.global.duration_since(last.global).unwrap().as_nanos();
        assert!((49_500_000..=50_000_000).contains(&cadence));
        last = item;
    }
    assert_eq!(last.source, Some(SourceTime::from_nanos(2_160_000_000)));
    assert_eq!(last.global.as_nanos(), 102_160_000_000);
}

#[test]
fn noisy_sender_report_pairs_respect_physical_intervals_and_composed_reorder() {
    let mut clock = domain(18);
    let audio = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let first = SenderReport {
        uncertainty_ns: 1_000_000,
        ..sr(sample(audio, 0), 1_000_000_000, 1_000_000_000)
    };
    clock
        .observe_sender_report(first, 0, first.received_at)
        .unwrap();
    let second = SenderReport {
        uncertainty_ns: 1_000_000,
        ..sr(sample(audio, 48_000), 2_002_000_000, 2_000_000_000)
    };
    clock
        .observe_sender_report(second, 0, second.received_at)
        .unwrap();
    let old = clock.project_rtp(first.sample, second.received_at).unwrap();
    let bad = SenderReport {
        uncertainty_ns: 1_000_000,
        ..sr(sample(audio, 96_000), 3_020_000_000, 3_000_000_000)
    };
    assert_eq!(
        clock.observe_sender_report(bad, 96_000, bad.received_at),
        Err(Error::OutOfWindow)
    );
    assert_eq!(
        clock
            .project_rtp(first.sample, bad.received_at)
            .unwrap()
            .global,
        old.global
    );

    let recent = sr(sample(audio, 144_000), 4_004_000_000, 4_030_000_000);
    clock
        .observe_sender_report(recent, 144_000, recent.received_at)
        .unwrap();
    let frontier = clock
        .project_rtp(recent.sample, recent.received_at)
        .unwrap()
        .source
        .unwrap();
    assert!(frontier.as_nanos() - first.source.as_nanos() > 3_000_000_000);
    assert_eq!(
        clock
            .project_rtp(first.sample, recent.received_at)
            .unwrap()
            .global,
        old.global
    );
    assert_eq!(
        clock.project_rtp(sample(audio, -1), recent.received_at),
        Err(Error::Unresolved)
    );
}

#[test]
fn report_order_distinguishes_replays_from_inconsistent_time() {
    let mut clock = domain(5);
    let track = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let current = sample(track, 48_000);
    let mut first = sr(current, 1_000_000_000, 1_000_000_000);
    first.uncertainty_ns = 100;
    clock
        .observe_sender_report(first, current.tick, first.received_at)
        .unwrap();
    let now = at(1_100_000_000);
    let before = clock.project_rtp(current, now).unwrap();
    for (tick, ns, reason) in [
        (43_200, 900_000_000, Error::Stale),
        (48_000, 1_000_000_000, Error::Stale),
        (48_000, 1_000_000_200, Error::Stale),
        (48_000, 1_000_000_201, Error::OutOfWindow),
        (47_999, 1_000_000_000, Error::OutOfWindow),
        (52_800, 1_000_000_000, Error::OutOfWindow),
    ] {
        for receipt in [first.received_at, now] {
            let mut later = sr(sample(track, tick), ns, receipt.as_nanos());
            later.uncertainty_ns = 100;
            assert_eq!(
                clock.observe_sender_report(later, current.tick, now),
                Err(reason),
                "{tick} at {ns} received at {receipt:?}"
            );
            assert_eq!(clock.project_rtp(current, now).unwrap(), before);
        }
    }
    let consistent = sr(
        sample(track, 52_800),
        1_100_000_000,
        first.received_at.as_nanos(),
    );
    assert_eq!(
        clock.observe_sender_report(consistent, current.tick, now),
        Err(Error::Stale)
    );
}

#[test]
fn capacity_refusal_preserves_the_frontier_and_reset_fences_the_old_track() {
    let mut clock = ClockDomain::new(
        Config {
            history_capacity: 2,
            ..CONFIG
        },
        Binding {
            domain: DomainId(5),
            generation: Generation(1),
        },
        LocalOrigin {
            at: at(0),
            global: GlobalInstant::from_nanos(0),
        },
    )
    .unwrap();
    let audio = clock.bind_track(0, ClockRate::OPUS).unwrap();
    for (tick, ns) in [(0, 0), (4_800, 100_050_000)] {
        let report = sr(sample(audio, tick), ns, u64::try_from(ns).unwrap());
        clock
            .observe_sender_report(report, tick, report.received_at)
            .unwrap();
    }
    let last = sample(audio, 9_600);
    let now = at(200_000_000);
    let before = clock.project_rtp(last, now).unwrap();
    assert_eq!(
        clock.observe_sender_report(sr(last, 200_000_000, now.as_nanos()), last.tick, now),
        Err(Error::Capacity)
    );
    assert_eq!(clock.project_rtp(last, now).unwrap(), before);
    let fresh = Binding {
        generation: Generation(2),
        ..clock.binding()
    };
    clock.reset_generation(fresh, now).unwrap();
    assert_eq!(clock.project_rtp(last, now), Err(Error::WrongBinding));
    let current = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let old = sr(sample(current, 0), 0, now.as_nanos() - 1);
    assert_eq!(clock.observe_sender_report(old, 0, now), Err(Error::Stale));
    assert_eq!(clock.project_rtp(old.sample, now), Err(Error::Unresolved));
}

#[test]
fn unwrapped_sender_reports_keep_cadence_across_multiple_wire_wraps() {
    for rate in [
        ClockRate::OPUS,
        ClockRate::VIDEO,
        ClockRate::new(44_100).unwrap(),
    ] {
        let mut clock = domain(17);
        let track = clock.bind_track(0, rate).unwrap();
        let report = sr(sample(track, 0), -10, 20_000_000);
        clock
            .observe_sender_report(report, 0, report.received_at)
            .unwrap();
        for seconds in [1, 100_000, 500_000] {
            let tick = i128::from(rate.hz()) * i128::from(seconds);
            let now = at(seconds * 1_000_000_000 + 20_000_000);
            let sample = sample(track, tick);
            let projected = clock.project_rtp(sample, now).unwrap();
            assert_eq!(
                projected.global.as_nanos(),
                100_000_000_000 + i64::try_from(seconds).unwrap() * 1_000_000_000
            );
            assert_eq!(
                projected.rtp,
                RtpTimestamp::from_ticks(tick + 100 * i128::from(rate.hz())).unwrap()
            );
            assert_eq!(
                crate::deadline::Timing::from(projected).absolute_uncertainty_ns,
                None
            );
            if seconds > 1 {
                assert_eq!(clock.sender_report_time(sample, now), Err(Error::Stale));
            }
        }
    }
}
