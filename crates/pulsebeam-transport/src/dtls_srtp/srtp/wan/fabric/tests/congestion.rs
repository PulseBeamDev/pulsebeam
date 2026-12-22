use super::*;
use pulsebeam_core::rtcp::ccfb::{ArrivalOffset, Status};
use std::time::Duration;

fn pair(start: Instant, repair: bool) -> (Association, Association, Binding, Option<Binding>) {
    let mut tx = association(Role::Client, Budget::MAX);
    let mut rx = association(Role::Server, Budget::MAX);
    let mut install = || {
        let b = rx.allocate(start, Profile::Av1, repair).unwrap();
        tx.install(start, Direction::Send, b).unwrap();
        b
    };
    let a = install();
    let b = (!repair).then(install);
    (tx, rx, a, b)
}

fn credit(tx: &mut Association, rx: &mut Association, now: Instant, id: u32, wire: &Datagram) {
    rx.open_rtp(now, rx.peer(), &wire.bytes).unwrap();
    let ranges = [Metrics {
        ssrc: id,
        first: wire.index,
        statuses: &[Status::Received {
            ecn: 0,
            arrival_offset: ArrivalOffset::Ticks(1),
        }],
    }];
    for expected in [1, 0] {
        let report = rx.seal_metrics(now, 42, &ranges).unwrap().packet.unwrap();
        let control = tx.open_rtcp(now, tx.peer(), &report.bytes).unwrap();
        assert_eq!(control.observations.len(), expected);
    }
}

#[test]
fn an_unreported_source_stops_despite_overlapping_healthy_sibling_feedback() {
    let start = Instant::now();
    let (mut tx, mut rx, a, b) = pair(start, false);
    let silent = a.primary;
    let healthy = b.unwrap().primary;
    let packet = original(b"small");
    for step in 0..3 {
        let now = start + Duration::from_millis(200 * step);
        assert!(tx.submit_primary(now, silent, packet).unwrap().is_some());
        let sent = tx.submit_primary(now, healthy, packet).unwrap().unwrap();
        credit(&mut tx, &mut rx, now, healthy, &sent);
    }
    let now = start + Duration::from_secs(1);
    assert!(tx.submit_primary(now, silent, packet).unwrap().is_none());
    assert_eq!(tx.pressure(silent), Some(Pressure::Stopped));
    assert!(tx.submit_primary(now, healthy, packet).unwrap().is_some());
    assert_eq!(tx.pressure(healthy), None);
    let later = now + Duration::from_secs(60);
    assert!(tx.submit_primary(later, silent, packet).unwrap().is_none());
    tx.retire(later, silent);
    assert_eq!(tx.pressure(silent), None);
    rx.retire(later, silent);
    let fresh = rx.allocate(later, Profile::Av1, false).unwrap();
    tx.install(later, Direction::Send, fresh).unwrap();
    assert!(
        tx.submit_primary(later, fresh.primary, packet)
            .unwrap()
            .is_some()
    );
}

#[test]
fn primary_and_one_shot_repair_share_path_debt_without_spending_refused_indices() {
    let now = Instant::now();
    let (mut tx, mut rx, a, _) = pair(now, true);
    let id = a.primary;
    let packet = original(&[7; 1150]);
    let lost = tx.submit_primary(now, id, packet).unwrap().unwrap();
    let next = tx.submit_primary(now, id, packet).unwrap().unwrap();
    rx.open_rtp(now, rx.peer(), &next.bytes).unwrap();
    let nack = rx
        .seal_nack(now, id, &[lost.index])
        .unwrap()
        .packet
        .unwrap();
    tx.open_rtcp(now, tx.peer(), &nack.bytes).unwrap();
    assert!(
        tx.repair(now, id, lost.index, 1, |_| true)
            .unwrap()
            .is_none()
    );
    assert_eq!(tx.pressure(a.repair.unwrap()), Some(Pressure::Pacing));
    assert!(tx.submit_primary(now, id, packet).unwrap().is_none());
    assert_eq!(tx.pressure(id), Some(Pressure::Pacing));
    let later = now + Duration::from_millis(1);
    assert!(
        tx.repair(later, id, lost.index, 1, |_| true)
            .unwrap()
            .is_none()
    );
    let sent = tx.submit_primary(later, id, packet).unwrap().unwrap();
    assert_eq!(sent.index, next.index + 1);
    assert_eq!(tx.pressure(id), None);
}

#[test]
fn explicit_loss_and_ecn_marks_back_off_but_overlapping_corrections_count_once() {
    for (status, corrected, backoff) in [
        (Status::NotReceived, false, true),
        (Status::NotReceived, true, false),
        (
            Status::Received {
                ecn: 3,
                arrival_offset: ArrivalOffset::Ticks(1),
            },
            false,
            true,
        ),
    ] {
        let now = Instant::now();
        let (mut tx, mut rx, a, _) = pair(now, false);
        let id = a.primary;
        let wire = tx.submit_primary(now, id, original(b"a")).unwrap().unwrap();
        let next = tx.submit_primary(now, id, original(b"b")).unwrap().unwrap();
        credit(&mut tx, &mut rx, now, id, &next);
        if !matches!(status, Status::NotReceived) {
            rx.open_rtp(now, rx.peer(), &wire.bytes).unwrap();
        }
        let ranges = [Metrics {
            ssrc: id,
            first: wire.index,
            statuses: &[status],
        }];
        let report = rx.seal_metrics(now, 0, &ranges).unwrap().packet.unwrap();
        tx.open_rtcp(now, tx.peer(), &report.bytes).unwrap();
        if corrected {
            credit(&mut tx, &mut rx, now, id, &wire);
        }
        let at = now + Duration::from_millis(200);
        for i in 0..tx.feedback_capacity().div_ceil(2) {
            let time = at + Duration::from_micros(i as u64 * 20);
            assert!(
                tx.submit_primary(time, id, original(b"x"))
                    .unwrap()
                    .is_some()
            );
        }
        let submission = tx
            .submit_primary(at + Duration::from_millis(30), id, original(b"x"))
            .unwrap();
        assert_eq!(submission.is_none(), backoff);
        assert_eq!(tx.pressure(id), backoff.then_some(Pressure::Backoff));
    }
}

#[test]
fn sliding_position_limit_sheds_tiny_packets_and_halves_after_missing_feedback() {
    let start = Instant::now();
    let (mut tx, _, a, _) = pair(start, false);
    let capacity = tx.feedback_capacity();
    assert!(capacity > 0);
    for (step, limit, reason) in [
        (0, capacity, Pressure::Reporter),
        (1, capacity.div_ceil(2), Pressure::Backoff),
    ] {
        let at = start + Duration::from_millis(step * 200);
        for i in 0..limit {
            let now = at + Duration::from_micros(20 * i as u64);
            assert!(
                tx.submit_primary(now, a.primary, original(b"a"))
                    .unwrap()
                    .is_some()
            );
        }
        let end = at + Duration::from_millis(30);
        assert!(
            tx.submit_primary(end, a.primary, original(b"a"))
                .unwrap()
                .is_none()
        );
        assert_eq!(tx.pressure(a.primary), Some(reason));
    }
}
