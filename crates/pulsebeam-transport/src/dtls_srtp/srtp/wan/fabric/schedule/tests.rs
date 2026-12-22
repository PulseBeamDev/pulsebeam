use super::super::{Feedback, Limits, Reporting, Role};
use super::*;
use pulsebeam_core::{
    fabric::{
        Profile,
        canonical::{Budget, Dependencies, Original},
    },
    packet::RtcpCompound,
    rtcp::ccfb::{ArrivalOffset, Status},
};

fn peer(role: Role, start: Instant) -> Association {
    let mut media = Association::new(
        &[9; 56],
        role,
        "[::1]:5555".parse().unwrap(),
        Limits {
            active_bindings: 2,
            epoch_bindings: 4,
            packet_budget: Budget::new(512).unwrap(),
        },
        start,
        Reporting::new(NonZeroU64::new(100_000_000).unwrap(), 40, 120).unwrap(),
    )
    .unwrap();
    media.schedule.random = 42;
    media
}
fn original() -> Original<'static> {
    Original {
        position: 1_u32.into(),
        profile: Profile::Opus,
        marker: true,
        timestamp: 400,
        dd: Dependencies::NONE,
        payload: b"audio",
    }
}

#[test]
fn appendix_b_reporter_shares_include_paused_sources_and_expire_retirements() {
    let now = Instant::now();
    for (active, paused, tenths) in [
        (1, 0, 16667),
        (10, 0, 4167),
        (20, 0, 2273),
        (100, 0, 490),
        (1, 99, 371),
    ] {
        let mut rx = peer(Role::Server, now);
        let schedule = &mut rx.schedule;
        for id in 0..active + paused {
            schedule.add(now, id, Direction::Receive).unwrap();
            if id < active {
                schedule.rtp(now, id);
            }
        }
        let share = schedule.share();
        let nanos = share.interval(false, 125_000).as_nanos();
        let rate = 10_000_000_000_000u128.div_ceil(nanos);
        assert!(rate.abs_diff(tenths) <= 1);
        schedule.expire(now + Duration::from_secs(3));
        assert_eq!(schedule.share().senders, 0);
        for id in 0..active + paused {
            schedule.retire(now + Duration::from_secs(3), id);
        }
        schedule.expire(now + Duration::from_secs(27));
        assert_eq!(schedule.share().members, share.members);
        schedule.expire(now + Duration::from_secs(28));
        assert_eq!(schedule.share().members, 2);
    }
}

fn load_peer(role: Role, start: Instant, ceiling: u16) -> Association {
    let mut media = Association::new(
        &[9; 56],
        role,
        "[::1]:5555".parse().unwrap(),
        Limits {
            active_bindings: 100,
            epoch_bindings: 100,
            packet_budget: Budget::new(ceiling).unwrap(),
        },
        start,
        Reporting::new(NonZeroU64::new(100_000_000).unwrap(), 40, 120).unwrap(),
    )
    .unwrap();
    media.schedule.random = 42;
    media
}

#[test]
fn duplex_admission_includes_retired_members_and_paused_repairs() {
    let now = Instant::now();
    for ceiling in [512, 1232] {
        // At 100 Mbit/s with four SSRCs in each direction, the remaining
        // reporter allowance crosses 152 IP octets between 24 and 26 members.
        for epoch in [11, 12] {
            let mut left = load_peer(Role::Client, now, ceiling);
            let mut right = load_peer(Role::Server, now, ceiling);
            let allowed = left
                .collection
                .policy
                .supports_duplex(4, epoch, usize::from(ceiling));
            assert_eq!(allowed, epoch == 11);
            let churn = |tx: &mut Association, rx: &mut Association| {
                for _ in 4..epoch {
                    let b = rx.allocate(now, Profile::Opus, false).unwrap();
                    tx.install(now, Direction::Send, b).unwrap();
                    tx.retire(now, b.primary);
                    rx.retire(now, b.primary);
                }
                for _ in 0..2 {
                    let b = rx.allocate(now, Profile::Opus, true).unwrap();
                    tx.install(now, Direction::Send, b).unwrap();
                }
            };
            churn(&mut left, &mut right);
            churn(&mut right, &mut left);
            for session in [&mut left, &mut right] {
                assert_eq!(session.schedule.share().members, 2 + 2 * epoch as u64);
                assert_eq!(session.feedback_capacity() > 0, allowed);
                session.schedule.expire(now + Duration::from_secs(25));
                assert_eq!(session.schedule.share().members, 10);
                assert!(session.feedback_capacity() > 0);
            }
        }
    }
}

#[test]
fn appendix_b_sustained_offers_are_shed_before_protection_when_reporter_share_is_insufficient() {
    use super::super::Pressure;
    for ceiling in [512, 1232] {
        for (active, paused) in [(1, 0), (4, 2), (10, 0), (20, 0), (100, 0), (1, 99)] {
            let start = Instant::now();
            let mut tx = load_peer(Role::Client, start, ceiling);
            let mut rx = load_peer(Role::Server, start, ceiling);
            let mut ids = Vec::new();
            for _ in 0..active + paused {
                let binding = rx.allocate(start, Profile::Opus, false).unwrap();
                tx.install(start, Direction::Send, binding).unwrap();
                ids.push(binding.primary);
            }
            let capacity = tx.feedback_capacity();
            let expected = match (active, paused, ceiling) {
                (1, 0, 512) => 206,
                (1, 0, 1232) => 566,
                (4, 2, _) => 104,
                _ => 0,
            };
            assert_eq!(capacity, expected);
            let mut next_tx = tx.control_deadline(start).unwrap();
            let mut next_rx = rx.control_deadline(start).unwrap();
            let mut sent = 0;
            let mut observed = 0;
            let mut covered = BTreeMap::new();
            let mut peak = Duration::ZERO;
            let mut bytes = 0;
            let mut reports = 0;
            let mut refused = 0;
            // 25 collection intervals, then drain all still-useful feedback.
            for tick in 0..14_000 {
                let now = start + Duration::from_micros(tick * 80);
                if tick < 12500 {
                    let id = ids[usize::try_from(tick).unwrap() % active];
                    if let Some(packet) = tx.submit_primary(now, id, original()).unwrap() {
                        rx.open_rtp(now, rx.peer(), &packet.bytes).unwrap();
                        next_rx = next_rx.min(now + Duration::from_millis(40));
                        sent += 1;
                    } else {
                        assert_eq!(tx.pressure(id), Some(Pressure::Reporter));
                        refused += 1;
                    }
                }
                if now >= next_rx {
                    if let Some(p) = rx.poll_control(now, 0).unwrap().packet {
                        assert!(p.bytes.len() <= usize::from(ceiling));
                        let feedback = tx.open_rtcp(now, tx.peer(), &p.bytes).unwrap();
                        if !feedback.feedback.is_empty() {
                            bytes += p.bytes.len() + 48;
                            reports += 1;
                        }
                        for o in feedback.observations {
                            peak = peak.max(now.duration_since(o.sent));
                            *covered.entry(o.ssrc).or_insert(0usize) += 1;
                            observed += 1;
                        }
                    }
                    next_rx = rx.control_deadline(now).unwrap();
                }
                if now >= next_tx {
                    if let Some(p) = tx.poll_control(now, 0).unwrap().packet {
                        rx.open_rtcp(now, rx.peer(), &p.bytes).unwrap();
                    }
                    next_tx = tx.control_deadline(now).unwrap();
                }
            }
            eprintln!(
                "B={ceiling} active={active} paused={paused} limit={capacity} sent={sent} refused={refused} metrics={observed} peak={peak:?} reports={reports} bytes={bytes}"
            );
            assert_eq!(sent, 25 * 500.min(capacity * active));
            assert_eq!(sent + refused, 12500);
            assert_eq!(observed, sent);
            for id in ids.iter().take(active) {
                assert_eq!(covered.get(id).copied().unwrap_or_default(), sent / active);
            }
            assert!(peak < Duration::from_millis(120));
            assert!(tx.take_stops().is_empty());
        }
    }
}

#[test]
fn appendix_b_scheduled_coverage_and_staggered_admission_are_distinct() {
    for ceiling in [512, 1232] {
        for (active, paused, small, large) in [
            (1usize, 0usize, (3, 1444, 500), (1, 1148, 500)),
            (10, 0, (4, 1784, 500), (2, 1552, 500)),
            (20, 0, (4, 2144, 500), (2, 1912, 500)),
            (100, 0, (1, 556, 50), (1, 1260, 130)),
            (1, 99, (1, 560, 206), (1, 1148, 500)),
        ] {
            let start = Instant::now();
            let mut tx = load_peer(Role::Client, start, ceiling);
            let mut rx = load_peer(Role::Server, start, ceiling);
            for i in 0..active + paused {
                let binding = rx.allocate(start, Profile::Opus, false).unwrap();
                tx.install(start, Direction::Send, binding).unwrap();
                if i < active {
                    for _ in 0..500 / active {
                        let p = tx.seal_primary(start, binding.primary, original()).unwrap();
                        rx.open_rtp(start, rx.peer(), &p.bytes).unwrap();
                    }
                }
            }
            let capacity = tx.feedback_capacity();
            assert_eq!(
                capacity >= 500 / active,
                active == 1 && paused == 0 && ceiling == 1232
            );
            if active + paused >= 20 {
                assert_eq!(capacity, 0);
            }
            let mut now = start + Duration::from_millis(40);
            let mut last = None;
            let mut stats = (0usize, 0usize, 0usize);
            for _ in 0..1000 {
                if now >= start + Duration::from_millis(120) {
                    break;
                }
                if let Some(p) = rx.poll_control(now, 0).unwrap().packet {
                    let report = tx.open_rtcp(now, tx.peer(), &p.bytes).unwrap();
                    if !report.feedback.is_empty() {
                        assert!(last.is_none_or(|prev| prev < now));
                        last = Some(now);
                        stats.0 += 1;
                        stats.1 += p.bytes.len() + 48;
                        stats.2 += report.observations.len();
                    }
                }
                if stats.2 == 500 {
                    break;
                }
                now = now.max(rx.control_deadline(now).unwrap());
            }
            // A first batch may fit even when the reporter cannot sustain
            // that rate. In particular, paused members still consume share.
            let expected = if ceiling == 512 { small } else { large };
            assert_eq!(stats, expected);
        }
    }
}

#[test]
fn suppression_bounds_idle_traffic_and_does_not_delay_early_feedback_or_flush_splits() {
    let start = Instant::now();
    let mut rx = peer(Role::Server, start);
    let mut tx = peer(Role::Client, start);
    let mut now = start;
    let mut reports = 0u32;
    let mut last = None;
    let mut polls = 0usize;
    while reports < 5 {
        now = rx.control_deadline(now).unwrap();
        polls = polls.checked_add(1).unwrap();
        assert!(polls < 2000);
        if let Some(packet) = rx.poll_control(now, 0).unwrap().packet {
            assert_eq!(packet.bytes.len() + 48, 104);
            if let Some(previous) = last {
                assert!(now.duration_since(previous) >= Duration::from_millis(500));
            } else {
                assert!(now.duration_since(start) < Duration::from_millis(1));
            }
            tx.open_rtcp(now, tx.peer(), &packet.bytes).unwrap();
            last = Some(now);
            reports = reports.checked_add(1).unwrap();
        }
    }
    let binding = rx.allocate(now, Profile::Opus, true).unwrap();
    tx.install(now, Direction::Send, binding).unwrap();
    let mut first = 0;
    for i in 0..207 {
        let packet = tx.seal_rtp(now, binding.primary, original(), None).unwrap();
        if i == 0 {
            first = packet.index;
        }
        rx.open_rtp(now, rx.peer(), &packet.bytes).unwrap();
    }
    now = now.checked_add(Duration::from_millis(40)).unwrap();
    let batch = rx.poll_control(now, 0).unwrap();
    assert_eq!((batch.complete, batch.prefix), (0, 206));
    let packet = batch.packet.unwrap();
    assert_eq!(packet.bytes.len(), 512);
    assert_eq!(
        tx.open_rtcp(now, tx.peer(), &packet.bytes)
            .unwrap()
            .feedback
            .len(),
        206
    );
    assert!(rx.poll_control(now, 0).unwrap().packet.is_none());
    let due = rx.control_deadline(now).unwrap();
    assert!(due > now && due.duration_since(now) < Duration::from_millis(100));
    let next = rx.poll_control(due, 0).unwrap().packet.unwrap();
    let status = Status::Received {
        ecn: 0,
        arrival_offset: ArrivalOffset::from_delay(
            Duration::from_millis(40).saturating_add(due.duration_since(now)),
        ),
    };
    assert_eq!(
        tx.open_rtcp(due, tx.peer(), &next.bytes).unwrap().feedback,
        [Feedback::Metric {
            ssrc: binding.primary,
            index: first.checked_add(206).unwrap(),
            timestamp: 0,
            status
        }]
    );
    assert!(rx.control_deadline(due).unwrap() > due);
}

#[test]
fn protected_feedback_reports_socket_ecn_for_each_authenticated_arrival() {
    use super::super::Ecn;
    let start = Instant::now();
    let mut tx = peer(Role::Client, start);
    let mut rx = peer(Role::Server, start);
    let binding = rx.allocate(start, Profile::Opus, false).unwrap();
    tx.install(start, Direction::Send, binding).unwrap();
    for mark in [
        None,
        Some(Ecn::NotEct),
        Some(Ecn::Ect1),
        Some(Ecn::Ect0),
        Some(Ecn::Ce),
    ] {
        let wire = tx.seal_primary(start, binding.primary, original()).unwrap();
        rx.open_rtp_with_ecn(start, rx.peer(), &wire.bytes, mark)
            .unwrap();
        assert!(
            rx.open_rtp_with_ecn(start, rx.peer(), &wire.bytes, Some(Ecn::Ce))
                .is_err()
        );
    }
    let now = start + Duration::from_millis(40);
    let wire = rx.poll_control(now, 0).unwrap().packet.unwrap();
    let report = tx.open_rtcp(now, tx.peer(), &wire.bytes).unwrap();
    let marks = report
        .observations
        .iter()
        .map(|o| match o.status {
            Status::Received { ecn, .. } => ecn,
            Status::NotReceived => panic!(),
        })
        .collect::<Vec<_>>();
    assert_eq!(marks, [0, 0, 1, 2, 3]);
}

#[test]
fn only_unfilled_primary_transmission_gaps_trigger_one_nack() {
    let start = Instant::now();
    let mut tx = peer(Role::Client, start);
    let mut rx = peer(Role::Server, start);
    let binding = rx.allocate(start, Profile::Opus, true).unwrap();
    tx.install(start, Direction::Send, binding).unwrap();
    let mut first = 0;
    let mut held = None;
    for i in 0..5u32 {
        let packet = Original {
            position: (i * 10 + 1).into(),
            ..original()
        };
        let primary = tx.seal_rtp(start, binding.primary, packet, None).unwrap();
        if i == 0 {
            first = primary.index;
        }
        match i {
            1 => held = Some(primary),
            3 => {}
            _ => {
                rx.open_rtp(start, rx.peer(), &primary.bytes).unwrap();
            }
        }
        let repair = tx
            .seal_rtp(start, binding.primary, packet, Some(7))
            .unwrap();
        if i != 1 {
            rx.open_rtp(start, rx.peer(), &repair.bytes).unwrap();
        }
    }
    let early = start + Duration::from_millis(9);
    rx.open_rtp(early, rx.peer(), &held.unwrap().bytes).unwrap();
    assert!(rx.poll_control(early, 0).unwrap().packet.is_some());
    let due = start + Duration::from_millis(10);
    assert_eq!(rx.control_deadline(early), Some(due));
    let nack = rx.poll_control(due, 0).unwrap().packet.unwrap();
    let opened = tx.open_rtcp(due, tx.peer(), &nack.bytes).unwrap();
    assert_eq!(
        opened.feedback,
        [Feedback::Nack {
            ssrc: binding.primary,
            index: first.checked_add(3).unwrap()
        }]
    );
    let metrics = start + Duration::from_millis(40);
    assert_eq!(rx.control_deadline(due), Some(metrics));
    let wire = rx.poll_control(metrics, 0).unwrap().packet.unwrap();
    let opened = tx.open_rtcp(metrics, tx.peer(), &wire.bytes).unwrap();
    assert_eq!(opened.feedback.len(), 10);
    for ssrc in [binding.primary, binding.repair.unwrap()] {
        assert_eq!(opened.feedback.iter().filter(|item|matches!(item,Feedback::Metric{ssrc:id,status:Status::NotReceived,..} if *id==ssrc)).count(),1);
    }
    assert!(rx.control_deadline(metrics).unwrap() > start + Duration::from_millis(120));
}

#[test]
fn expired_and_retired_work_cannot_emit_or_erase_a_fresh_late_observation() {
    let start = Instant::now();
    let mut tx = peer(Role::Client, start);
    let mut rx = peer(Role::Server, start);
    let binding = rx.allocate(start, Profile::Opus, true).unwrap();
    tx.install(start, Direction::Send, binding).unwrap();
    let mut send = || {
        tx.seal_rtp(start, binding.primary, original(), None)
            .unwrap()
    };
    let first = send();
    let late = send();
    let third = send();
    for packet in [first, third] {
        rx.open_rtp(start, rx.peer(), &packet.bytes).unwrap();
    }
    let now = start + Duration::from_millis(130);
    rx.open_rtp(now, rx.peer(), &late.bytes).unwrap();
    let wire = rx.poll_control(now, 0).unwrap().packet.unwrap();
    let opened = tx.open_rtcp(now, tx.peer(), &wire.bytes).unwrap();
    assert_eq!(
        opened.feedback,
        [Feedback::Metric {
            ssrc: binding.primary,
            index: late.index,
            timestamp: 0,
            status: Status::Received {
                ecn: 0,
                arrival_offset: ArrivalOffset::Ticks(0)
            }
        }]
    );
    let at = rx.control_deadline(now).unwrap();
    assert!(rx.poll_control(at, 0).unwrap().packet.is_none());
    assert!(rx.control_deadline(at).unwrap() > at);
    let _lost = tx.seal_rtp(at, binding.primary, original(), None).unwrap();
    let newest = tx.seal_rtp(at, binding.primary, original(), None).unwrap();
    rx.open_rtp(at, rx.peer(), &newest.bytes).unwrap();
    assert_eq!(
        rx.control_deadline(at),
        Some(at + Duration::from_millis(10))
    );
    rx.retire(at, binding.primary);
    assert!(rx.control_deadline(at).unwrap() > at + Duration::from_millis(120));
}

#[test]
fn active_and_paused_local_sources_get_separate_regular_opportunities() {
    let now = Instant::now();
    let mut tx = peer(Role::Client, now);
    let mut rx = peer(Role::Server, now);
    let binding = rx.allocate(now, Profile::Opus, true).unwrap();
    tx.install(now, Direction::Send, binding).unwrap();
    tx.seal_rtp(now, binding.primary, original(), None).unwrap();
    let incoming = tx.allocate(now, Profile::Opus, false).unwrap();
    rx.install(now, Direction::Send, incoming).unwrap();
    for i in 0..3 {
        let wire = rx
            .seal_rtp(now, incoming.primary, original(), None)
            .unwrap();
        if i != 1 {
            tx.open_rtp(now, tx.peer(), &wire.bytes).unwrap();
        }
    }
    for seconds in [1, 4] {
        let at = now + Duration::from_secs(seconds);
        let mut kinds = BTreeMap::new();
        for _ in 0..3 {
            let packet = tx.poll_control(at, 0).unwrap().packet.unwrap();
            let opened = rx.open_rtcp(at, rx.peer(), &packet.bytes).unwrap();
            let head = RtcpCompound::parse(&opened.bytes)
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            let reporter = head.sender_ssrc().unwrap();
            let reports: Vec<_> = if let Some(sr) = head.sender_report().unwrap() {
                sr.reports().collect()
            } else {
                head.receiver_report().unwrap().unwrap().reports().collect()
            };
            if seconds == 1 {
                let remote = reports.iter().find(|b| b.ssrc == incoming.primary).unwrap();
                assert_eq!((remote.fraction_lost, remote.cumulative_lost), (85, 1));
                assert_eq!(
                    reports.iter().any(|b| b.ssrc == binding.primary),
                    reporter != binding.primary
                );
            } else {
                assert!(reports.is_empty());
            }
            kinds.insert(reporter, head.packet_type());
        }
        assert_eq!(kinds[&tx.reporter()], 201);
        assert_eq!(
            kinds[&binding.primary],
            if seconds == 1 { 200 } else { 201 }
        );
        assert_eq!(kinds[&binding.repair.unwrap()], 201);
        assert!(tx.poll_control(at, 0).unwrap().packet.is_none());
    }
}
