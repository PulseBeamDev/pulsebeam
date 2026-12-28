use std::time::Duration;

use super::*;
const FRESH: Progress = Progress::Srtp {
    primary: None,
    issued: None,
    sender_report: None,
};

fn input(sequence: u64, timestamp: u32) -> Input {
    Input {
        sequence,
        timestamp,
    }
}

#[test]
fn gaps_and_late_primary_keep_the_same_time_offset() {
    let at = Instant::now();
    let mut timeline = Timeline::new(500, 1500, 90_000, 128).unwrap();
    for (index, timestamp, expected, reference) in [
        (100, 1000, (500, 1500), 1500),
        (102, 1600, (502, 2100), 2100),
        (101, 1300, (501, 1800), 2100),
    ] {
        let (out, next) = timeline
            .prepare(1, input(index, timestamp), at, FRESH, false)
            .unwrap();
        assert_eq!((out.sequence, out.timestamp), expected);
        assert_eq!(out.clock.canonical_offset, 500);
        assert_eq!(out.clock.timestamp, reference);
        assert_eq!(next.epoch.unwrap().wallclock, at);
        timeline = next;
    }

    let initial = Timeline::new(0, 1500, 90_000, 64).unwrap();
    let (suffix, timeline) = initial
        .prepare(1, input(1, 100), at, Progress::Sctp, false)
        .unwrap();
    let (prefix, _) = timeline
        .prepare(1, input(0, 100), at, Progress::Sctp, false)
        .unwrap();
    assert_eq!(prefix.sequence, u64::from(u16::MAX));
    assert_eq!(prefix.sequence + 1, suffix.sequence);
    assert_eq!(prefix.timestamp, suffix.timestamp);
}

#[test]
fn direct_reports_reacquire_the_media_cycle_after_a_clock_gap() {
    let at = Instant::now();
    for rate in [48_000, 90_000] {
        let mut timeline = Timeline::new(500, 1500, rate, 128).unwrap();
        // No fresh report since the first handoff. Media itself never makes
        // an ambiguous jump, even when a repair follows the newest primary.
        let mut progress = FRESH;
        let half = 1_u64 << 31;
        for (n, ticks, frontier) in [
            (0, 0, 0),
            (1, half / 2, half / 2),
            (3, half, half),
            (2, half - 100, half),
            (4, half + 1, half + 1),
            (5, half + half / 2, half + half / 2),
            (6, 2 * half, 2 * half),
        ] {
            let now = at + Duration::from_secs(frontier / u64::from(rate));
            let (out, next) = timeline
                .prepare(1, input(n, low32(1000 + ticks)), now, progress, false)
                .unwrap();
            assert_eq!(out.timestamp, low32(1500 + ticks));
            assert_eq!(out.clock.canonical_offset, 500);
            assert_eq!(out.clock.timestamp, 1500 + frontier);
            progress = Progress::Srtp {
                primary: Some(next.sequence_high),
                issued: Some(next.sequence_high),
                sender_report: Some(1500),
            };
            timeline = next;
        }
    }
}

#[test]
fn receiver_fragment_expansion_advances_only_the_uncommitted_suffix() {
    let at = Instant::now();
    let initial = Timeline::new(u16::MAX, 1500, 90_000, 128).unwrap();
    let (head, mut staged) = initial
        .prepare(1, input(100, 1000), at, FRESH, false)
        .unwrap();
    staged.extend_packet(100).unwrap();
    let (tail, committed) = staged
        .prepare(1, input(100, 1000), at, FRESH, false)
        .unwrap();
    assert_eq!((tail.sequence, tail.timestamp), (65536, head.timestamp));
    let (next, mut later) = committed
        .prepare(1, input(102, 1600), at, FRESH, false)
        .unwrap();
    assert_eq!((next.sequence, next.timestamp), (65538, 2100));
    assert_eq!(later.extend_packet(101), Err(Rejected::Stale));
    let (late, _) = later
        .prepare(1, input(101, 1300), at, FRESH, false)
        .unwrap();
    assert_eq!((late.sequence, late.timestamp), (65537, 1800));
    assert_eq!(
        initial
            .prepare(1, input(100, 1000), at, FRESH, false)
            .unwrap()
            .0,
        head
    );
}

#[test]
fn source_cut_continues_sequence_and_reanchors_after_the_sr_floor() {
    let at = Instant::now();
    let timeline = Timeline::new(500, 1500, 90_000, 128).unwrap();
    let (_, timeline) = timeline
        .prepare(1, input(100, 1000), at, FRESH, false)
        .unwrap();
    let (_, timeline) = timeline
        .prepare(1, input(102, 1600), at, FRESH, false)
        .unwrap();
    let cut = at.checked_add(Duration::from_millis(250)).unwrap();
    let transmitted = Progress::Srtp {
        primary: Some(502),
        issued: Some(502),
        sender_report: Some(24001),
    };
    let (planned, new_timeline) = timeline
        .prepare(2, input(3, u32::MAX), cut, transmitted, true)
        .unwrap();
    assert_eq!(
        (
            planned.sequence,
            planned.timestamp,
            planned.clock.timestamp,
            new_timeline.epoch.unwrap().wallclock
        ),
        (503, 24001, 24001, cut)
    );
    // Dropping a refused proposal neither allocates 503 nor activates source 2.
    let (retry, _) = timeline
        .prepare(2, input(3, u32::MAX), cut, transmitted, true)
        .unwrap();
    assert_eq!(retry, planned);
    assert!(matches!(
        new_timeline.prepare(1, input(103, 1700), cut, transmitted, false),
        Err(Rejected::Stale)
    ));
    let (next, _) = new_timeline
        .prepare(2, input(5, 3), cut, transmitted, false)
        .unwrap();
    assert_eq!((next.sequence, next.timestamp), (505, 24005));
}

#[test]
fn replacement_burns_protected_indices_but_not_queued_suffix_across_wrap() {
    let at = Instant::now();
    let mut timeline = Timeline::new(65534, 1500, 90_000, 128).unwrap();
    for position in 0..5 {
        (_, timeline) = timeline
            .prepare(1, input(position, 1000), at, FRESH, false)
            .unwrap();
    }
    // The second protected primary failed handoff. Three later writes never
    // reached protection and are replaced atomically by an independent entry.
    let progress = Progress::Srtp {
        primary: Some(65534),
        issued: Some(65535),
        sender_report: None,
    };
    for source in [1, 2] {
        let (head, mut next) = timeline
            .prepare(source, input(5, 4000), at, progress, true)
            .unwrap();
        assert_eq!((head.sequence, head.descriptor_sequence), (65536, 65539));
        assert_eq!(head.timestamp, 4500);
        next.extend_packet(5).unwrap();
        let (tail, next) = next
            .prepare(source, input(5, 4000), at, progress, false)
            .unwrap();
        assert_eq!((tail.sequence, tail.descriptor_sequence), (65537, 65540));
        let (retry, _) = next
            .prepare(source, input(6, 7000), at, progress, true)
            .unwrap();
        assert_eq!((retry.sequence, retry.descriptor_sequence), (65536, 65541));
    }
}

#[test]
fn half_cycle_does_not_commit_a_sample_or_splice_at_the_report_floor() {
    let at = Instant::now();
    let (_, timeline) = Timeline::new(500, 10, 90_000, 128)
        .unwrap()
        .prepare(1, input(100, 1000), at, FRESH, false)
        .unwrap();
    let half = 1_u32 << 31;
    assert!(matches!(
        timeline.prepare(1, input(101, 1000 + half), at, FRESH, false),
        Err(Rejected::AmbiguousEpoch)
    ));

    // A late sample can wrap below zero on the client leg without moving
    // the reference for the next source change.
    let (late, timeline) = timeline
        .prepare(1, input(101, 980), at, FRESH, false)
        .unwrap();
    assert_eq!(late.timestamp, 10_u32.wrapping_sub(20));
    let sent = Progress::Srtp {
        primary: Some(late.sequence),
        issued: Some(late.sequence),
        sender_report: Some((1_u64 << 32) + 510),
    };
    assert!(matches!(
        timeline.prepare(2, input(0, 1500 + half), at, sent, true),
        Err(Rejected::AmbiguousEpoch)
    ));
    let (cut, _) = timeline.prepare(2, input(0, 1501), at, sent, true).unwrap();
    assert_eq!(cut.sequence, 502);
    assert_eq!(cut.clock.timestamp, (1_u64 << 32) + 511);
    assert_eq!(cut.timestamp, 511);
    assert_eq!(cut.clock.canonical_offset, late.clock.canonical_offset);
}

#[test]
fn queued_progress_cannot_extend_the_receiver_window() {
    let at = Instant::now();
    let timeline = Timeline::new(500, 1500, 90_000, 64).unwrap();
    let (_, timeline) = timeline
        .prepare(1, input(0, 1000), at, FRESH, false)
        .unwrap();
    let (_, timeline) = timeline
        .prepare(1, input(32767, 1000), at, FRESH, false)
        .unwrap();
    assert!(matches!(
        timeline.prepare(1, input(32768, 1000), at, FRESH, false),
        Err(Rejected::AmbiguousEpoch)
    ));
    // Replacing an entirely unissued queue reclaims even its first position.
    let (replacement, _) = timeline
        .prepare(2, input(0, 1000), at, FRESH, true)
        .unwrap();
    assert_eq!(replacement.sequence, 500);
    let transmitted = Progress::Srtp {
        primary: Some(565),
        issued: Some(565),
        sender_report: None,
    };
    assert!(matches!(
        timeline.prepare(1, input(1, 1000), at, transmitted, false),
        Err(Rejected::Stale)
    ));
    assert!(
        timeline
            .prepare(1, input(2, 1000), at, transmitted, false)
            .is_ok()
    );
}
