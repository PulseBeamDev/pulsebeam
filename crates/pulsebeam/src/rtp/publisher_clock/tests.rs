use std::time::Duration;

use super::*;
use pulsebeam_clock::{
    domain::{Provenance, Quality},
    time::{DomainId, Generation},
};

#[test]
fn datagram_ticks_share_an_instant_and_wrap_without_rounding_each_step() {
    let origin = Instant::now();
    let clock = DatagramClock {
        origin,
        offset: u32::MAX - 1,
    };
    for (nanos, expected) in [
        (0, u32::MAX - 1),
        (11_111, u32::MAX - 1),
        (11_112, u32::MAX),
        (22_223, 0),
        (1_000_000_000, 89_998),
    ] {
        assert_eq!(
            clock.timestamp(origin + Duration::from_nanos(nanos)),
            expected
        );
    }
}

fn clock(at: Instant, source: u64, generation: u64) -> PublisherClock {
    PublisherClock::with_verified_members(
        Binding {
            domain: DomainId(source),
            generation: Generation(generation),
        },
        &[(5, ClockRate::VIDEO)],
        at,
        GlobalInstant::from_nanos(2_085_978_494_000_000_000),
    )
    .unwrap()
}

fn paired_clock(at: Instant) -> PublisherClock {
    PublisherClock::with_verified_members(
        Binding {
            domain: DomainId(2),
            generation: Generation(1),
        },
        &[(5, ClockRate::VIDEO), (6, ClockRate::OPUS)],
        at,
        GlobalInstant::from_nanos(2_085_978_494_000_000_000),
    )
    .unwrap()
}

fn report(at: Instant, seconds: u32, tick: u32) -> pulsebeam_rtc::SenderReport {
    pulsebeam_rtc::SenderReport {
        arrival: at.into(),
        ssrc: 5,
        ntp_seconds: seconds,
        ntp_fraction: 0,
        rtp_timestamp: tick,
    }
}

#[test]
fn picture_reports_unfold_on_the_input_clock_not_the_arrival_clock() {
    let now = Instant::now();
    let first = picture_report(now, report(now, u32::MAX, u32::MAX - 44999), None, None).unwrap();
    let other = picture_report(now, report(now, 0, 300), None, Some(first)).unwrap();
    assert_eq!(
        other.evidence.anchor.nanos - first.evidence.anchor.nanos,
        1_000_000_000
    );
    let later = now + std::time::Duration::from_millis(10);
    let next = picture_report(later, report(later, 0, 45000), Some(first), None).unwrap();
    assert_eq!(next.evidence.anchor.rtp - first.evidence.anchor.rtp, 90000);
    assert_eq!(next.evidence.anchor.nanos, other.evidence.anchor.nanos);
    // A replay cannot extend validity, but a different RTP coordinate at
    // that same sender instant contradicts the active mapping.
    for (tick, reason) in [
        (45000, Error::Stale),
        (36000, Error::OutOfWindow),
        (54000, Error::OutOfWindow),
        (45000 + (1 << 31), Error::Ambiguous),
    ] {
        assert_eq!(
            picture_report(later, report(later, 0, tick), Some(next), None).unwrap_err(),
            reason
        );
    }
    assert!(picture_report(later, report(later, 1, 150000), Some(next), None).is_err());
    assert!(picture_report(later, report(later, 1 << 31, 0), None, Some(next)).is_err());
    assert!(
        picture_report(
            Instant::from_std(first.evidence.expires),
            report(now, 0, 5),
            None,
            None
        )
        .is_err()
    );
}

#[test]
fn a_rank_clock_can_pause_for_ten_minutes_but_cannot_jump_there_in_one_turn() {
    let now = Instant::now();
    let first = picture_report(now, report(now, 0, 126000), None, None).unwrap();
    let later = now + Duration::from_secs(600);
    let jump = report(now, 600, 54_126_000);
    assert_eq!(
        picture_report(now, jump, Some(first), None).unwrap_err(),
        Error::OutOfWindow
    );
    let resumed = picture_report(later, report(later, 600, 54_126_000), Some(first), None).unwrap();
    // Delayed dispatch of an older socket observation must not withdraw
    // the newer mapping, even if the old report was contradictory.
    let older = later - Duration::from_millis(1);
    assert_eq!(
        picture_report(later, report(older, 600, 54_126_001), Some(resumed), None).unwrap_err(),
        Error::Stale
    );
}

#[test]
fn deferred_report_stays_inside_the_admitted_lifetime_and_unfolds_across_era() {
    let at = Instant::now();
    let mut active = clock(at, 2, 1);
    let mut unrelated = clock(at, 3, 1);
    let early = report(at + Duration::from_secs(1), u32::MAX, 90_000);
    active.report(early, at + Duration::from_secs(1)).unwrap();
    assert_eq!(unrelated.encodings[0].pending_report, None);

    let start = at + Duration::from_secs(2);
    let first = active.assign_sample(0, 180_000, start, start);
    let first_point = first.timing_at(&active, start).unwrap();
    assert_eq!(
        first_point.source.unwrap().as_nanos(),
        2_085_978_496_000_000_000
    );
    let cadence = unrelated.assign_sample(0, 180_000, start, start);
    assert_eq!(first.timestamp, cadence.timestamp);
    assert_eq!(cadence.timing_at(&unrelated, start).unwrap().source, None);
    assert_eq!(
        active.encodings[0].last_report.unwrap().1.as_nanos(),
        2_085_978_495_000_000_000
    );
    active.report(report(start, 0, 180_000), start).unwrap();
    assert_eq!(
        active.encodings[0].last_report.unwrap().1.as_nanos(),
        2_085_978_496_000_000_000
    );

    for (second, generation, locked, quality) in [
        (0, 1, true, Quality::Acquiring),
        (1, 1, false, Quality::Degraded),
        (2, 2, true, Quality::Degraded),
        (3, 2, true, Quality::Recovering),
    ] {
        let now = start + Duration::from_secs(second);
        active.host_reference(now, generation, locked).unwrap();
        let tick = 180_000 + u32::try_from(second).unwrap() * 90_000;
        let (projection, sender) = active.media(0, tick, now, now).unwrap();
        assert!(sender.is_some());
        assert_eq!(projection.quality, quality);
        assert_eq!(projection.provenance, Provenance::SenderReport);
        assert_eq!(
            projection.global.as_nanos(),
            2_085_978_496_000_000_000 + i64::try_from(second).unwrap() * 1_000_000_000
        );
        assert_eq!(
            pulsebeam_clock::deadline::Timing::from(projection).absolute_uncertainty_ns,
            None
        );
    }

    let mut replacement = clock(start, 2, 2);
    assert_eq!(first.timing_at(&replacement, start), None);
    assert_eq!(replacement.report(early, start), Err(Error::Stale));
    assert_eq!(replacement.encodings[0].pending_report, None);
    let (projected, sender_time) = unrelated.media(0, 180_000, start, start).unwrap();
    assert_eq!(projected.provenance, Provenance::ArrivalEstimate);
    assert_eq!(sender_time, None);
}

#[test]
fn a_replayed_member_of_a_tied_batch_cannot_bootstrap_source_time() {
    let at = Instant::now();
    let retry = at + Duration::from_millis(1);
    let fresh = at + Duration::from_millis(500);
    let older = report(at, u32::MAX - 1, 0);
    let newest = report(at, 0, 180_000);
    let middle = report(at, u32::MAX, 90_000);
    for batch in [
        [older, newest, middle],
        [newest, middle, older],
        [middle, older, newest],
    ] {
        // First primary before the last tied report, after the batch,
        // or only after all the replays.
        for bootstrap in [Some(2), Some(3), None] {
            let mut active = clock(at, 2, 1);
            for (index, observation) in batch.into_iter().enumerate() {
                let _ = active.report(observation, at);
                if bootstrap == Some(index + 1) {
                    active.assign_sample(0, 180_000, at, at);
                }
            }
            for observation in batch {
                let copy = pulsebeam_rtc::SenderReport {
                    arrival: retry.into(),
                    ..observation
                };
                assert_eq!(active.report(copy, retry), Err(Error::Stale));
            }
            let held = active.assign_sample(0, 180_090, retry, retry);
            assert_eq!(held.timing_at(&active, retry).unwrap().source, None);
            let later = pulsebeam_rtc::SenderReport {
                ntp_fraction: 1 << 31,
                ..report(fresh, 0, 225_000)
            };
            active.report(later, fresh).unwrap();
            let resumed = active.assign_sample(0, 225_000, fresh, fresh);
            assert!(resumed.timing_at(&active, fresh).unwrap().source.is_some());
        }
    }
}

#[test]
fn ordered_startup_replays_cannot_reacquire_expired_source_time() {
    let start = Instant::now();
    let batch = [
        report(start, u32::MAX - 1, 0),
        report(start + Duration::from_secs(1), u32::MAX, 90_000),
        report(start + Duration::from_secs(2), 0, 180_000),
    ];
    let now = start + Duration::from_secs(13);
    for claim in [start, now] {
        for primary_first in [false, true] {
            let reference = crate::clock::reference::MediaClock::fixture(
                start,
                GlobalInstant::from_nanos(2_085_978_494_000_000_000),
            )
            .now(claim)
            .unwrap();
            let mut pending = None;
            if claim == now {
                for sr in batch {
                    DeferredReport::record(&mut pending, sr).unwrap();
                }
            }
            let mut active = PublisherClock::admit(
                Binding {
                    domain: DomainId(1),
                    generation: Generation(1),
                },
                5,
                ClockRate::VIDEO,
                claim,
                &reference,
                pending,
            )
            .unwrap();
            if claim == start {
                for sr in batch {
                    active.report(sr, sr.arrival.into()).unwrap();
                }
            }
            if primary_first {
                active.assign_sample(0, 180_000, now, now);
            }
            for sr in batch {
                let elapsed = sr.arrival.duration_since(start.into_std());
                let replay = now + elapsed;
                let copy = pulsebeam_rtc::SenderReport {
                    arrival: replay.into(),
                    ..sr
                };
                assert_eq!(active.report(copy, replay), Err(Error::Stale));
            }
            let at = now + Duration::from_secs(2);
            let tick = if primary_first { 360_000 } else { 180_001 };
            let held = active.assign_sample(0, tick, at, at);
            assert_eq!(
                held.timing_at(&active, at).unwrap().source,
                None,
                "late claim {}, primary first {primary_first}",
                claim == now
            );

            let fresh = at + Duration::from_secs(1);
            active
                .report(report(fresh, 14, tick + 90_000), fresh)
                .unwrap();
            let resumed = active.assign_sample(0, tick + 90_000, fresh, fresh);
            assert!(resumed.timing_at(&active, fresh).unwrap().source.is_some());
            assert_eq!(resumed.timestamp.wrapping_sub(held.timestamp), 90_000);
        }
    }
}

#[test]
fn a_regressing_startup_label_cannot_hide_a_contradictory_rtp_tick() {
    let start = Instant::now();
    let later = start + Duration::from_secs(1);
    for seconds in [0, u32::MAX] {
        let mut active = clock(start, 2, 1);
        active.report(report(start, 0, 0), start).unwrap();
        assert_eq!(
            active.report(report(later, seconds, 90_000), later),
            Err(Error::Ambiguous)
        );
        let held = active.assign_sample(0, 90_000, later, later);
        assert_eq!(held.timing_at(&active, later).unwrap().source, None);

        let fresh = start + Duration::from_secs(2);
        active.report(report(fresh, 2, 180_000), fresh).unwrap();
        let resumed = active.assign_sample(0, 180_000, fresh, fresh);
        assert!(resumed.timing_at(&active, fresh).unwrap().source.is_some());
    }
}

#[test]
fn repeated_pre_media_coordinates_do_not_renew_expired_evidence() {
    let start = Instant::now();
    let mut active = clock(start, 2, 1);
    let first = report(start, u32::MAX - 1, 0);
    active.report(first, start).unwrap();
    let replay = start + Duration::from_secs(1);
    let copy = pulsebeam_rtc::SenderReport {
        arrival: replay.into(),
        ..first
    };
    assert_eq!(active.report(copy, replay), Err(Error::Stale));
    let now = start + Duration::from_nanos(EVIDENCE_AGE_NS + 1);
    let sample = active.assign_sample(0, 900_000, now, now);
    assert_eq!(sample.timing_at(&active, now).unwrap().source, None);
}

#[test]
fn unqualified_arrival_cadence_crosses_rtp_wrap_without_source_evidence() {
    let at = Instant::now();
    let mut clock = clock(at, 2, 1);
    clock.host_reference(at, 0, false).unwrap();
    let (first, sender_time) = clock.media(0, u32::MAX - 44_999, at, at).unwrap();
    assert_eq!(sender_time, None);
    let now = at + Duration::from_secs(1);
    clock.host_reference(now, 1, false).unwrap();
    let (next, sender_time) = clock.media(0, 45_000, now, now).unwrap();
    assert_eq!(sender_time, None);
    assert_eq!(next.provenance, Provenance::ArrivalEstimate);
    assert_eq!(next.rtp.0.wrapping_sub(first.rtp.0), 90_000);
    assert_eq!(
        clock.media(0, 2_147_528_648, now, now).err(),
        Some(Error::Ambiguous)
    );
}

#[test]
fn assigned_samples_survive_reorder_and_holdover_without_exporting_sender_ticks() {
    let at = Instant::now();
    let mut clock = clock(at, 2, 1);
    let a = clock.assign_sample(0, 200, at, at);
    let next = at + Duration::from_millis(20);
    let b = clock.assign_sample(0, 2_000, next, next);
    assert_ne!(a.timestamp, 200);
    assert_eq!(b.timestamp.wrapping_sub(a.timestamp), 1_800);
    assert_eq!(b.projection.unwrap().1.rtp.0, b.timestamp);
    clock.host_reference(next, 1, false).unwrap();
    let later = next + Duration::from_millis(15);
    let reordered = clock.assign_sample(0, 200, later, later);
    let duplicate = clock.assign_sample(0, 2_000, later, later);
    assert_eq!(reordered.timestamp, a.timestamp);
    assert_eq!(reordered.projection, a.projection);
    assert_eq!(duplicate.timestamp, b.timestamp);
    assert_eq!(duplicate.projection, b.projection);
    let fallback = clock.assign_sample(0, 0x8000_07d0, later, later);
    assert_eq!(fallback.timestamp, b.timestamp.wrapping_add(1_350));
    assert!(fallback.projection.is_none());
}

fn anchored_pair(at: Instant, base: u32) -> PublisherClock {
    let mut shared = paired_clock(at);
    for (slot, ssrc) in [(0, 5), (1, 6)] {
        shared.media(slot, base, at, at).unwrap();
        shared
            .report(
                pulsebeam_rtc::SenderReport {
                    ssrc,
                    ..report(at, u32::MAX - 1, base)
                },
                at,
            )
            .unwrap();
    }
    shared
}

#[test]
fn related_publications_keep_source_time_when_only_video_changes_parent() {
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Binding as Hop, Budget, Dependencies, Original, RtpAnchor, Transmission},
    };
    use pulsebeam_endpoint::client::timeline::{Input, Progress, Timeline};

    // B.3 supplies the association and source anchors, not a common hop clock.
    let at = Instant::now();
    let base = u32::MAX - 1000;
    let mut shared = anchored_pair(at, base);
    let mut wire = [0; 512];
    let mut outputs = [
        Timeline::new(200, u32::MAX - 500, 90_000, 128).unwrap(),
        Timeline::new(200, 700, 48_000, 128).unwrap(),
    ];
    let mut offsets = [None; 2];
    let mut hop_clocks = [
        RtpAnchor::new(at.into(), 77, 90_000),
        RtpAnchor::new(at.into(), 555, 48_000),
    ];
    for (n, tenths) in [(0u32, 0u32), (1, 1), (2, 102)] {
        let produced = at + Duration::from_millis(100 * u64::from(tenths));
        let video = if n == 0 {
            (41, 800, 10)
        } else {
            (93, 1 + n, 70)
        };
        if n == 1 {
            hop_clocks[0] = RtpAnchor::new(produced.into(), 1_234_567, 90_000);
        }
        for (slot, profile, seed, (primary, sequence, delay), payload) in [
            (0, Profile::H264, u32::MAX - 500, video, &[0x61, 0x80][..]),
            (
                1,
                Profile::Opus,
                700,
                (17, 800 + n, 25),
                &[0xf8, 0xff, 0xfe][..],
            ),
        ] {
            let arrived = produced + Duration::from_millis(delay);
            let ticks = profile.clock_rate() / 10 * tenths;
            let sample = shared.assign_sample(slot, base.wrapping_add(ticks), produced, produced);
            let original = Original {
                position: n.into(),
                profile,
                timestamp: sample.timestamp,
                marker: true,
                dd: Dependencies::NONE,
                payload,
            };
            let hop = Hop {
                profile,
                primary,
                repair: None,
            };
            let tx = Transmission {
                sequence: u16::try_from(sequence).unwrap(),
                osn: None,
            };
            let len = hop.write(Budget::MAX, original, tx, &mut wire).unwrap();
            let (received, _) = hop.decode(Budget::MAX, &wire[..len]).unwrap();
            let progress = Progress::Srtp {
                primary: None,
                issued: None,
                sender_report: None,
            };
            let input = Input {
                sequence: received.position.get(),
                timestamp: received.timestamp,
            };
            let (client, next) = outputs[slot]
                .prepare(slot, input, arrived.into(), progress, false)
                .unwrap();
            outputs[slot] = next;
            assert_eq!(client.sequence, 200 + u64::from(n));
            assert_eq!(client.clock.timestamp, u64::from(seed) + u64::from(ticks));
            let rewrite = *offsets[slot].get_or_insert(client.clock.canonical_offset);
            let point = sample.timing_at(&shared, arrived).unwrap();
            assert_eq!(client.timestamp.wrapping_sub(rewrite), point.rtp.0);
            assert_ne!(point.rtp.0, hop_clocks[slot].timestamp(arrived.into()));
            if n == 2 {
                // Independent cadence survives expiry, not the common-clock claim.
                assert_eq!(point.source, None);
            } else {
                let expected = 2_085_978_494_000_000_000 + i64::from(tenths) * 100_000_000;
                assert_eq!(point.source.unwrap().as_nanos(), expected);
                assert_eq!(point.global.as_nanos(), expected);
            }
        }
    }
}

#[test]
fn cache_hits_cannot_renew_alignment_across_expiry_and_reacquisition() {
    let at = Instant::now();
    let base = u32::MAX - 1000;
    let mut shared = anchored_pair(at, base);
    let limit = at + Duration::from_nanos(EVIDENCE_AGE_NS);
    let tick = base.wrapping_add(900_000);
    let first = shared.assign_sample(0, tick, limit, limit);
    assert!(first.timing_at(&shared, limit).unwrap().source.is_some());
    let later = limit + Duration::from_nanos(1);
    let cached = shared.assign_sample(0, tick, later, later);
    let held = cached.timing_at(&shared, later).unwrap();
    assert_eq!(held.rtp.0, first.timestamp);
    assert_eq!(held.source, None);
    assert_eq!(held.quality, Quality::Holdover);
    shared.report(report(later, 8, tick), later).unwrap();
    assert_eq!(
        shared
            .assign_sample(0, tick, later, later)
            .timing_at(&shared, later)
            .unwrap()
            .source,
        None
    );
    let next = later + Duration::from_millis(100);
    let fresh = shared
        .assign_sample(0, tick.wrapping_add(9000), next, next)
        .timing_at(&shared, next)
        .unwrap();
    assert_eq!(fresh.source.unwrap().as_nanos(), 2_085_978_504_100_000_000);
    let stale = shared
        .assign_sample(1, base.wrapping_add(484_800), next, next)
        .timing_at(&shared, next)
        .unwrap();
    assert_eq!(stale.source, None);
}

#[test]
fn paired_reports_keep_source_time_separate_from_unequal_arrival_bridges() {
    let at = Instant::now();
    let mut shared = paired_clock(at);
    let base = u32::MAX - 1000;
    let tracks = [(0, 5, 10, 9000), (1, 6, 75, 4800)];
    for (slot, ssrc, delay, _) in tracks {
        let arrival = at + Duration::from_millis(delay);
        shared.assign_sample(slot, base, arrival, arrival);
        shared
            .report(
                pulsebeam_rtc::SenderReport {
                    ssrc,
                    ..report(arrival, u32::MAX - 1, base)
                },
                arrival,
            )
            .unwrap();
    }
    let points = tracks.map(|(slot, _, delay, ticks)| {
        let next = at + Duration::from_millis(delay + 100);
        let sample = shared.assign_sample(slot, base.wrapping_add(ticks), next, next);
        sample.timing_at(&shared, next).unwrap()
    });
    assert_ne!(points[0].global, points[1].global);
    for point in points {
        assert_eq!(point.source.unwrap().as_nanos(), 2_085_978_494_100_000_000);
    }
}

#[test]
fn contradictory_reports_fence_cached_and_new_claims_until_fresh_evidence() {
    let at = Instant::now();
    let now = at + Duration::from_secs(1);
    for (conflict, reason) in [
        (report(now, u32::MAX, 0), Error::OutOfWindow),
        (report(now, u32::MAX, u32::MAX), Error::OutOfWindow),
        (report(now, u32::MAX, 91_000), Error::OutOfWindow),
        (report(now, u32::MAX, 90_000 + (1 << 31)), Error::Ambiguous),
        (report(at, u32::MAX, 0), Error::OutOfWindow),
        (report(at, u32::MAX - 1, 90_000), Error::OutOfWindow),
    ] {
        let mut active = paired_clock(at);
        for (slot, ssrc) in [(0, 5), (1, 6)] {
            active.assign_sample(slot, 0, at, at);
            active
                .report(
                    pulsebeam_rtc::SenderReport {
                        ssrc,
                        ..report(at, u32::MAX - 1, 0)
                    },
                    at,
                )
                .unwrap();
        }
        let first = active.assign_sample(0, 90_000, now, now);
        let replay = report(at, u32::MAX - 1, 0);
        assert_eq!(active.report(replay, now), Err(Error::Stale));
        assert!(first.timing_at(&active, now).unwrap().source.is_some());
        assert_eq!(active.report(conflict, now), Err(reason));
        assert_eq!(active.report(replay, now), Err(Error::Stale));
        let healthy = active.assign_sample(1, 48_000, now, now);
        assert_eq!(
            healthy
                .timing_at(&active, now)
                .unwrap()
                .source
                .unwrap()
                .as_nanos(),
            2_085_978_495_000_000_000
        );
        let held = first.timing_at(&active, now).unwrap();
        assert_eq!(held.rtp.0, first.timestamp);
        assert_eq!((held.quality, held.source), (Quality::Holdover, None));
        let later = now + Duration::from_millis(100);
        let second = active.assign_sample(0, 99_000, later, later);
        assert_eq!(second.timing_at(&active, later).unwrap().source, None);
        let renewed = now + Duration::from_secs(1);
        active.report(report(renewed, 0, 180_000), renewed).unwrap();
        assert_eq!(first.timing_at(&active, renewed).unwrap().source, None);
        assert_eq!(second.timing_at(&active, renewed).unwrap().source, None);
        let fresh = active.assign_sample(0, 180_000, renewed, renewed);
        assert_eq!(
            fresh
                .timing_at(&active, renewed)
                .unwrap()
                .source
                .unwrap()
                .as_nanos(),
            2_085_978_496_000_000_000
        );
        assert_eq!(fresh.timestamp.wrapping_sub(first.timestamp), 90_000);
    }
}

#[test]
fn verified_members_share_a_domain_but_keep_independent_rtp_coordinates() {
    let at = Instant::now();
    let binding = Binding {
        domain: DomainId(2),
        generation: Generation(1),
    };
    let mut shared = paired_clock(at);
    let early = report(at, u32::MAX - 1, 90_000);
    shared.report(early, at).unwrap();
    let (audio, audio_sender_time) = shared.media(1, 1_000, at, at).unwrap();
    let (video, _) = shared.media(0, 90_000, at, at).unwrap();
    assert_eq!(audio_sender_time, None);
    assert_eq!(audio.binding, binding);
    assert_eq!(video.binding, binding);
    assert_ne!(audio.rtp, video.rtp);
    assert_eq!(audio.global, video.global);
    assert!(shared.encodings[0].last_report.is_some());
    assert!(shared.encodings[1].last_report.is_none());
    assert_eq!(
        shared.report(pulsebeam_rtc::SenderReport { ssrc: 7, ..early }, at),
        Err(Error::WrongBinding)
    );
    assert_eq!(shared.media(2, 1_000, at, at), Err(Error::WrongBinding));
}
