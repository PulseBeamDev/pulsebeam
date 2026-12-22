use super::super::{Limits, Role};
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
        NonZeroU64::new(100_000_000).unwrap(),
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
        now = rx.control_deadline(now, false).unwrap();
        polls = polls.checked_add(1).unwrap();
        assert!(polls < 2000);
        if let Some(packet) = rx.poll_control(now, 0, Pending::None).unwrap().packet {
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
    let statuses = [Status::Received {
        ecn: 0,
        arrival_offset: ArrivalOffset::Ticks(3),
    }; 207];
    let mut ranges = [Metrics {
        ssrc: binding.primary,
        first,
        statuses: &statuses,
    }];
    let batch = rx.poll_control(now, 0, Pending::Metrics(&ranges)).unwrap();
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
    ranges[0].first = first.checked_add(206).unwrap();
    ranges[0].statuses = &statuses[206..];
    assert!(
        rx.poll_control(now, 0, Pending::Metrics(&ranges))
            .unwrap()
            .packet
            .is_none()
    );
    let due = rx.control_deadline(now, true).unwrap();
    assert!(due > now && due.duration_since(now) < Duration::from_millis(100));
    let next = rx
        .poll_control(due, 0, Pending::Metrics(&ranges))
        .unwrap()
        .packet
        .unwrap();
    assert_eq!(
        tx.open_rtcp(due, tx.peer(), &next.bytes)
            .unwrap()
            .feedback
            .len(),
        1
    );
    assert!(rx.control_deadline(due, false).unwrap() > due);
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
            let packet = tx
                .poll_control(at, 0, Pending::None)
                .unwrap()
                .packet
                .unwrap();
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
        assert!(
            tx.poll_control(at, 0, Pending::None)
                .unwrap()
                .packet
                .is_none()
        );
    }
}
