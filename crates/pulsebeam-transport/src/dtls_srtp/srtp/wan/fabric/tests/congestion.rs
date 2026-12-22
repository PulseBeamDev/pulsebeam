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
fn replicated_media_and_reports_share_ip_debt_across_association_replacement() {
    let start = Instant::now();
    let path = Egress::new(std::num::NonZeroU64::new(400_000_000).unwrap(), Budget::MAX);
    let branch = || {
        let (tx, _, a, _) = pair(start, true);
        (tx.with_egress(path.clone()), a.primary)
    };
    let (mut left, a) = branch();
    let (mut right, b) = branch();
    let mut reporter = association(Role::Server, Budget::MAX).with_egress(path.clone());
    let mut waiting = association(Role::Server, Budget::MAX).with_egress(path.clone());
    let now = Instant::now() + Duration::from_millis(100);
    let packet = original(&[1; 1180]);
    let first = left.submit_primary(now, a, packet).unwrap().unwrap();
    let second = right.submit_primary(now, b, packet).unwrap().unwrap();
    let (mut replacement, c) = branch();
    assert!(
        replacement
            .submit_primary(now, c, packet)
            .unwrap()
            .is_none()
    );
    assert_eq!(replacement.pressure(c), Some(Pressure::Pacing));
    let report = reporter.poll_control(now, 0).unwrap().packet.unwrap();
    let bytes = first.bytes.len() + second.bytes.len() + report.bytes.len() + 3 * 48;
    let ready = now + Duration::from_nanos(((bytes - 2 * 1280) * 20) as u64);
    assert!(ready > now);
    assert_eq!(waiting.control_deadline(now), Some(ready));
    assert!(
        waiting
            .poll_control(ready - Duration::from_nanos(1), 0)
            .unwrap()
            .packet
            .is_none()
    );
    assert_eq!(
        waiting
            .poll_control(ready, 0)
            .unwrap()
            .packet
            .unwrap()
            .index,
        0
    );
    let (mut isolated, _, binding, _) = pair(start, true);
    assert!(
        isolated
            .submit_primary(now, binding.primary, packet)
            .unwrap()
            .is_some()
    );
    assert!(
        replacement
            .submit_primary(now + Duration::from_millis(1), c, packet)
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
    let wrong = Original {
        profile: Profile::Opus,
        ..packet
    };
    assert!(matches!(
        tx.submit_primary(now, id, wrong),
        Err(Error::Binding)
    ));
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
fn authenticated_unchanged_rr_stops_only_a_source_with_unreported_progress() {
    let start = Instant::now();
    let (mut tx, mut rx, a, b) = pair(start, false);
    let b = b.unwrap();
    for id in [a.primary, b.primary] {
        let first = tx
            .submit_primary(start, id, original(b"x"))
            .unwrap()
            .unwrap();
        rx.open_rtp(start, rx.peer(), &first.bytes).unwrap();
    }
    tx.submit_primary(start, a.primary, original(b"lost"))
        .unwrap()
        .unwrap();
    for n in 0..=5 {
        let now = start + Duration::from_millis(n);
        let rr = rx
            .seal_regular(now, 0, rx.reporter(), false, &[a.primary, b.primary])
            .unwrap();
        tx.open_rtcp(now, tx.peer(), &rr.bytes).unwrap();
        assert!(tx.open_rtcp(now, tx.peer(), &rr.bytes).is_err());
        assert_eq!(
            tx.circuit_breaker(a.primary),
            (n == 5).then_some(Trip::MediaTimeout)
        );
        assert_eq!(tx.circuit_breaker(b.primary), None);
    }
    let now = start + Duration::from_millis(10);
    assert!(
        tx.submit_primary(now, a.primary, original(b"x"))
            .unwrap()
            .is_none()
    );
    assert_eq!(tx.pressure(a.primary), Some(Pressure::Stopped));
    assert!(
        tx.submit_primary(now, b.primary, original(b"x"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn rtcp_timeout_requires_matching_reports_and_does_not_expire_a_pause() {
    let start = Instant::now();
    let (mut tx, mut rx, a, b) = pair(start, false);
    let b = b.unwrap();
    for id in [a.primary, b.primary] {
        let sent = tx.seal_primary(start, id, original(b"first")).unwrap();
        rx.open_rtp(start, rx.peer(), &sent.bytes).unwrap();
    }
    for n in 1..15 {
        let now = start + Duration::from_secs(n);
        tx.seal_primary(now, a.primary, original(b"silent"))
            .unwrap();
        let report = rx
            .seal_regular(now, 0, rx.reporter(), false, &[b.primary])
            .unwrap();
        tx.open_rtcp(now, tx.peer(), &report.bytes).unwrap();
        assert!(!tx.halted(now, a.primary));
    }
    assert!(tx.halted(start + Duration::from_secs(15), a.primary));
    assert_eq!(tx.circuit_breaker(a.primary), Some(Trip::ReportTimeout));
    assert!(!tx.halted(start + Duration::from_secs(60), b.primary));
}

#[test]
fn congestion_compares_duration_weighted_report_loss_with_sender_rate() {
    for (rate, trip) in [(100, false), (500, true)] {
        let start = Instant::now();
        let (mut tx, mut rx, a, _) = pair(start, false);
        let id = a.primary;
        // Isolate the RTCP safety limit from faster CCFB shedding.
        for second in 1..=4 {
            let now = start + Duration::from_secs(second);
            for n in 0..rate {
                let time = now - Duration::from_micros((rate - n) * 1_000_000 / rate);
                let wire = tx.seal_primary(time, id, original(b"x")).unwrap();
                if n % 4 != 0 {
                    rx.open_rtp(time, rx.peer(), &wire.bytes).unwrap();
                }
            }
            let sent = now - Duration::from_millis(100);
            let sr = tx.seal_sender_report(sent, second << 32, id, &[]).unwrap();
            rx.open_rtcp(now, rx.peer(), &sr.bytes).unwrap();
            let rr = rx
                .seal_regular(now, 0, rx.reporter(), false, &[id])
                .unwrap();
            tx.open_rtcp(now, tx.peer(), &rr.bytes).unwrap();
            if second < 4 {
                assert_eq!(tx.circuit_breaker(id), None);
            }
        }
        assert_eq!(tx.circuit_breaker(id), trip.then_some(Trip::Congestion));
    }
}

#[test]
fn early_reports_extend_but_never_shorten_a_running_media_timeout() {
    use super::super::breaker::{Breaker, Intervals};
    let now = Instant::now();
    let timing = Intervals {
        td: Duration::from_millis(20),
        receiver: Duration::from_millis(20),
        regular: Duration::from_secs(1),
    };
    let mut circuit = Breaker::new(now, timing);
    circuit.sent(now, 1, original(b"a"), 100);
    circuit.receive(now, 1, 0, None, timing);
    let at = now + Duration::from_millis(40);
    circuit.sent(at, 2, original(b"b"), 100);
    circuit.receive(at, 1, 0, None, timing);
    let slower = Intervals {
        receiver: Duration::from_millis(50),
        ..timing
    };
    for n in 2..=10 {
        circuit.receive(at + Duration::from_millis(n), 1, 0, None, slower);
        assert_eq!(circuit.trip, (n == 10).then_some(Trip::MediaTimeout));
    }
}

#[test]
fn a_short_loss_spike_and_a_sustained_loss_report_have_different_weight() {
    use super::super::breaker::{Breaker, Intervals};
    let start = Instant::now();
    let timing = Intervals {
        td: Duration::from_secs(1),
        receiver: Duration::from_secs(1),
        regular: Duration::from_secs(1),
    };
    for (loss, trip) in [(1, false), (3, true)] {
        let mut circuit = Breaker::new(start, timing);
        circuit.sent(start, 0, original(b"a"), 100);
        circuit.receive(start, 0, 0, Some(Duration::from_millis(100)), timing);
        for index in 1..=500 {
            let now = start + Duration::from_millis(index * 2);
            circuit.sent(now, index, original(b"a"), 100);
            if let Some(n) = [5, 10, 500].iter().position(|&i| i == index) {
                circuit.receive(now, index, if loss == n + 1 { 64 } else { 0 }, None, timing);
            }
        }
        assert_eq!(circuit.trip, trip.then_some(Trip::Congestion));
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
