use super::*;
use pulsebeam_core::rtcp::ccfb::{ArrivalOffset, Status};
use std::time::Duration;

fn pair(now: Instant) -> (Association, Association) {
    let mut tx = association(Role::Client, Budget::MAX);
    let mut rx = association(Role::Server, Budget::MAX);
    tx.install(now, Direction::Send, BINDING).unwrap();
    rx.install(now, Direction::Receive, BINDING).unwrap();
    tx.send
        .seed(NonZeroU32::new(BINDING.primary).unwrap(), 65534);
    (tx, rx)
}

#[test]
fn qualified_reordering_waits_for_late_primaries_without_delaying_metrics() {
    let mut tx = association(Role::Client, Budget::MAX);
    let mut rx = association(Role::Server, Budget::MAX);
    let now = Instant::now();
    let wait = Duration::from_millis(100);
    let policy = rx.collection.policy;
    assert!(policy.with_reorder(Duration::ZERO).is_none());
    assert!(policy.with_reorder(policy.max_age).is_none());
    rx.collection.policy = policy.with_reorder(wait).unwrap();
    tx.install(now, Direction::Send, BINDING).unwrap();
    rx.install(now, Direction::Receive, BINDING).unwrap();
    let id = BINDING.primary;
    let [first, late, lost, last] =
        std::array::from_fn(|_| tx.seal_primary(now, id, original(b"sample")).unwrap());
    for sent in [first, last] {
        rx.open_rtp(now, rx.peer(), &sent.bytes).unwrap();
    }
    let metrics = now + policy.interval;
    assert_eq!(rx.collection.next(now), Some((metrics, None)));
    let wire = rx.poll_control(metrics, 0).unwrap().packet.unwrap();
    let report = tx.open_rtcp(metrics, tx.peer(), &wire.bytes).unwrap();
    assert!(
        !report.feedback.is_empty()
            && report
                .feedback
                .iter()
                .all(|f| matches!(f, Feedback::Metric { .. }))
    );
    let before = now + wait - Duration::from_millis(1);
    rx.open_rtp(before, rx.peer(), &late.bytes).unwrap();
    assert_eq!(rx.collection.next(before), Some((now + wait, Some(id))));
    let wire = rx.poll_control(now + wait, 0).unwrap().packet.unwrap();
    let request = tx.open_rtcp(now + wait, tx.peer(), &wire.bytes).unwrap();
    assert_eq!(
        request.feedback,
        [Feedback::Nack {
            ssrc: id,
            index: lost.index
        }]
    );
}

#[test]
fn overtaking_metrics_carry_the_useful_gap_without_a_second_send_or_response() {
    let (mut tx, mut rx) = pair(Instant::now());
    let start = Instant::now();
    let id = BINDING.primary;
    let [first, missing, last] =
        std::array::from_fn(|_| tx.seal_primary(start, id, original(b"sound")).unwrap());
    for packet in [first, last] {
        rx.open_rtp(start, rx.peer(), &packet.bytes).unwrap();
    }
    let due = start + pulsebeam_core::rtp_nack::Timing::REORDER;
    let delayed = rx.emit_feedback(due, 0, Some(id)).unwrap().packet.unwrap();
    assert_eq!(
        rx.collection.next(due),
        Some((start + rx.collection.policy.interval, None))
    );
    let snapshot = |rx: &mut Association, now| {
        rx.seal_metrics(
            now,
            0,
            &[Metrics {
                ssrc: id,
                first: missing.index,
                statuses: &[Status::NotReceived],
            }],
        )
        .unwrap()
        .packet
        .unwrap()
    };
    let now = due + Duration::from_millis(1);
    for expected in [true, false] {
        let wire = snapshot(&mut rx, now);
        let control = tx.open_rtcp(now, tx.peer(), &wire.bytes).unwrap();
        assert!(control.feedback.contains(&Feedback::Nack {
            ssrc: id,
            index: missing.index
        }));
        assert_eq!(
            tx.repair(now, id, missing.index, u32::MAX, |_| true)
                .unwrap()
                .is_some(),
            expected
        );
    }
    assert!(tx.open_rtcp(now, tx.peer(), &delayed.bytes).is_err());
    let end = due + pulsebeam_core::rtp_nack::Timing::REORDER;
    let wire = snapshot(&mut rx, end);
    let report = tx.open_rtcp(end, tx.peer(), &wire.bytes).unwrap();
    assert!(matches!(
        report.feedback.as_slice(),
        [Feedback::Metric { .. }]
    ));
}

#[test]
fn repair_consumes_one_exact_nack_and_rechecks_selection_authority_age_and_budget() {
    let start = Instant::now();
    let (mut tx, mut rx) = pair(start);
    let id = BINDING.primary;
    let packet = Original {
        dd: Dependencies::new(3, &[0xc0, 0, 42, 0x22, 0x60]).unwrap(),
        ..original(b"fragment")
    };
    for i in 0..7 {
        let sent = tx.seal_primary(start, id, packet).unwrap();
        if i == 0 || i == 6 {
            rx.open_rtp(start, rx.peer(), &sent.bytes).unwrap();
        }
    }
    let now = start + Duration::from_millis(10);
    assert!(tx.repair(now, id, 65535, 1, |_| true).unwrap().is_none());
    let wire = rx.poll_control(now, 0).unwrap().packet.unwrap();
    let request = tx.open_rtcp(now, tx.peer(), &wire.bytes).unwrap();
    assert_eq!(request.feedback.len(), 5);
    let repaired = tx
        .repair(now, id, 65535, 1, |bytes| {
            assert_eq!(
                bytes,
                Budget::MAX
                    .protected_len(packet.dd, packet.payload.len(), true)
                    .unwrap()
            );
            true
        })
        .unwrap()
        .unwrap();
    let opened = rx.open_rtp(now, rx.peer(), &repaired.bytes).unwrap();
    let (actual, transmission) = BINDING.decode(Budget::MAX, &opened.bytes).unwrap();
    assert_eq!(actual, packet);
    assert_eq!(transmission.osn, Some(65535));
    assert_eq!(u64::from(transmission.sequence), repaired.index);
    assert!(
        tx.repair(now, id, 65536, 2, |_| panic!())
            .unwrap()
            .is_none()
    );
    assert!(tx.repair(now, id, 65537, 1, |_| false).unwrap().is_none());
    let repeat = rx
        .seal_nack(now, id, &[65535, 65536, 65537])
        .unwrap()
        .packet
        .unwrap();
    tx.open_rtcp(now, tx.peer(), &repeat.bytes).unwrap();
    for index in 65535..=65537 {
        assert!(tx.repair(now, id, index, 1, |_| true).unwrap().is_none());
    }
    tx.discard_repairs(id);
    assert!(tx.repair(now, id, 65538, 1, |_| true).unwrap().is_none());
    tx.retire(now, id);
    assert!(tx.repair(now, id, 65539, 1, |_| true).unwrap().is_none());
}

#[test]
fn overlapping_metrics_credit_only_retained_arrivals_and_never_infer_missing_ranges() {
    let start = Instant::now();
    let (mut tx, mut rx) = pair(start);
    let id = BINDING.primary;
    let mut lengths = Vec::new();
    for _ in 0..4 {
        let sent = tx.seal_primary(start, id, original(b"packet")).unwrap();
        rx.open_rtp(start, rx.peer(), &sent.bytes).unwrap();
        lengths.push(sent.bytes.len());
    }
    let mut report = |now, first, statuses: &[Status]| {
        let ranges = [Metrics {
            ssrc: id,
            first,
            statuses,
        }];
        let packet = rx.seal_metrics(now, 42, &ranges).unwrap().packet.unwrap();
        tx.open_rtcp(now, tx.peer(), &packet.bytes)
            .unwrap()
            .observations
    };
    let received = Status::Received {
        ecn: 0,
        arrival_offset: ArrivalOffset::Ticks(1),
    };
    let missing = Status::NotReceived;
    let now = start + Duration::from_millis(40);
    let initial = report(now, 65535, &[missing, received]);
    assert_eq!(initial.len(), 2);
    assert_eq!(initial[0].index, 65535);
    assert_eq!(initial[1].protected_bytes, lengths[2]);
    assert_eq!(initial[1].index, 65536);
    assert!(report(now, 65535, &[missing, received]).is_empty());
    let overlap = report(now, 65534, &[received, received, received]);
    assert_eq!(
        overlap.iter().map(|o| o.index).collect::<Vec<_>>(),
        [65534, 65535]
    );
    assert!(report(now, 65534, &[missing, missing, missing]).is_empty());
    let expired = start + Duration::from_millis(120);
    assert!(report(expired, 65537, &[received]).is_empty());
    let nack = rx.seal_nack(expired, id, &[65537]).unwrap().packet.unwrap();
    tx.open_rtcp(expired, tx.peer(), &nack.bytes).unwrap();
    assert!(
        tx.repair(expired, id, 65537, 1, |_| true)
            .unwrap()
            .is_none()
    );
}
