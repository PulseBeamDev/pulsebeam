use super::*;
use pulsebeam_core::rtcp::ccfb::{ArrivalOffset, Status};

const SEEN: Status = Status::Received {
    ecn: 1,
    arrival_offset: ArrivalOffset::Ticks(42),
};

fn source(tx: &mut Association, rx: &mut Association, id: u32, high: u64) {
    let binding = Binding {
        primary: id,
        repair: None,
        ..BINDING
    };
    tx.install(Instant::now(), Direction::Send, binding)
        .unwrap();
    rx.install(Instant::now(), Direction::Receive, binding)
        .unwrap();
    tx.send.seed(NonZeroU32::new(id).unwrap(), 0);
    let Some(Stream::Send { counter, .. }) = tx.send.active_mut(id) else {
        panic!()
    };
    *counter = super::super::super::Counter::at(high.checked_add(1).unwrap());
    let Some(Stream::Receive(seen)) = rx.receive.active_mut(id) else {
        panic!()
    };
    assert!(seen.record(high));
    rx.receivers
        .get_mut(&id)
        .unwrap()
        .record(Instant::now(), high, 0);
}

#[test]
fn appendix_b_batches_pack_complete_sources_and_round_trip_every_metric() {
    for (budget, active, compounds, octets) in [
        (1232, 1, 1, 1148),
        (1232, 10, 2, 1552),
        (1232, 20, 2, 1912),
        (1232, 100, 4, 4864),
        (512, 100, 10, 5560),
    ] {
        let make = |role| {
            Association::new(
                &[7; 56],
                role,
                "[::1]:5000".parse().unwrap(),
                Limits {
                    active_bindings: 100,
                    epoch_bindings: 100,
                    packet_budget: Budget::new(budget).unwrap(),
                },
                Instant::now(),
                Reporting::new(std::num::NonZeroU64::new(100_000_000).unwrap(), 40, 120).unwrap(),
            )
            .unwrap()
        };
        let mut tx = make(Role::Client);
        let mut rx = make(Role::Server);
        let statuses = vec![SEEN; 500usize.checked_div(active).unwrap()];
        let ranges: Vec<_> = (0..active)
            .map(|i| {
                let id = 0x8000_0002u32
                    .checked_add(u32::try_from(i).unwrap())
                    .unwrap();
                source(&mut tx, &mut rx, id, 499);
                Metrics {
                    ssrc: id,
                    first: 0,
                    statuses: &statuses,
                }
            })
            .collect();
        let mut rest = &ranges[..];
        let mut bytes = 0usize;
        let mut metrics = 0usize;
        for expected in 0..compounds {
            let batch = rx.seal_metrics(Instant::now(), 99, rest).unwrap();
            assert_eq!(batch.prefix, 0);
            let packet = batch.packet.unwrap();
            assert_eq!(packet.index, expected);
            bytes = bytes.checked_add(packet.bytes.len() + 48).unwrap();
            let control = tx
                .open_rtcp(Instant::now(), tx.peer(), &packet.bytes)
                .unwrap();
            let (sent, pending) = rest.split_at(batch.complete);
            rest = pending;
            let expected: Vec<_> = sent
                .iter()
                .flat_map(|range| {
                    (0u64..)
                        .zip(range.statuses)
                        .map(|(index, &status)| Feedback::Metric {
                            ssrc: range.ssrc,
                            index,
                            timestamp: 99,
                            status,
                        })
                })
                .collect();
            assert_eq!(control.feedback, expected);
            metrics = metrics.checked_add(control.feedback.len()).unwrap();
        }
        assert!(rest.is_empty());
        assert_eq!((bytes, metrics), (octets, 500));
    }
}

#[test]
fn delayed_nack_pairs_unchanged_authenticated_highest_and_excludes_old_aliases() {
    let mut tx = association(Role::Client, Budget::MAX);
    let mut rx = association(Role::Server, Budget::MAX);
    tx.install(Instant::now(), Direction::Send, BINDING)
        .unwrap();
    rx.install(Instant::now(), Direction::Receive, BINDING)
        .unwrap();
    let id = BINDING.primary;
    tx.send.seed(NonZeroU32::new(id).unwrap(), 65530);
    for index in 65530..=65540 {
        let packet = tx
            .seal_rtp(Instant::now(), id, original(b"packet"), None)
            .unwrap();
        if matches!(index, 65530 | 65540) {
            rx.open_rtp(Instant::now(), rx.peer(), &packet.bytes)
                .unwrap();
        }
    }
    let metrics = Metrics {
        first: 65540,
        ssrc: id,
        statuses: &[SEEN],
    };
    let first = rx
        .seal_metrics(Instant::now(), 1, &[metrics])
        .unwrap()
        .packet
        .unwrap();
    tx.open_rtcp(Instant::now(), tx.peer(), &first.bytes)
        .unwrap();
    assert!(
        rx.seal_nack(Instant::now(), id, &[2])
            .unwrap()
            .packet
            .is_none()
    );
    assert!(rx.seal_nack(Instant::now(), id, &[65541]).is_err());
    assert!(rx.seal_nack(Instant::now(), u32::MAX, &[65535]).is_err());
    let batch = rx
        .seal_nack(Instant::now(), id, &[2, 65535, 65536, 65538])
        .unwrap();
    assert_eq!(batch.complete, 4);
    let packet = batch.packet.unwrap();
    assert_eq!(packet.index, 1);
    let feedback = tx
        .open_rtcp(Instant::now(), tx.peer(), &packet.bytes)
        .unwrap()
        .feedback;
    assert_eq!(
        feedback,
        [65535, 65536, 65538].map(|index| Feedback::Nack { ssrc: id, index })
    );
}

#[test]
fn one_opportunity_protects_one_split_and_rechecks_the_full_window() {
    for (ceiling, limit) in [(512, 206), (1232, 566), (1231, 564)] {
        let budget = Budget::new(ceiling).unwrap();
        let mut tx = association(Role::Client, budget);
        let mut rx = association(Role::Server, budget);
        let id = BINDING.primary;
        source(&mut tx, &mut rx, id, 65540);
        let idle = rx
            .seal_regular(Instant::now(), 0, rx.reporter(), false, &[])
            .unwrap();
        assert_eq!(idle.bytes.len() + 48, 104);
        assert!(
            tx.open_rtcp(Instant::now(), tx.peer(), &idle.bytes)
                .unwrap()
                .feedback
                .is_empty()
        );
        let mut range = Metrics {
            ssrc: id,
            first: 2,
            statuses: &[SEEN; 3],
        };
        let stale = rx
            .seal_metrics(Instant::now(), 1, std::slice::from_ref(&range))
            .unwrap();
        assert!(stale.packet.is_none());
        assert_eq!(stale.complete, 1);
        range.statuses = &[SEEN; 577];
        let batch = rx
            .seal_metrics(Instant::now(), 2, std::slice::from_ref(&range))
            .unwrap();
        assert_eq!((batch.complete, batch.prefix), (0, limit + 3));
        let packet = batch.packet.unwrap();
        assert_eq!(packet.index, 1);
        assert_eq!(packet.bytes.len(), budget.bytes() / 4 * 4);
        let opened = tx
            .open_rtcp(Instant::now(), tx.peer(), &packet.bytes)
            .unwrap();
        assert_eq!(opened.feedback.len(), limit);
        assert_eq!(
            opened.feedback[0],
            Feedback::Metric {
                ssrc: id,
                index: 5,
                timestamp: 2,
                status: SEEN
            }
        );
        range.first = 2 + u64::try_from(batch.prefix).unwrap();
        range.statuses = &range.statuses[batch.prefix..];
        let remaining = rx
            .seal_metrics(Instant::now(), 3, &[range])
            .unwrap()
            .packet
            .unwrap();
        assert_eq!(remaining.index, 2);
        let opened = tx
            .open_rtcp(Instant::now(), tx.peer(), &remaining.bytes)
            .unwrap();
        assert_eq!(
            opened.feedback[0],
            Feedback::Metric {
                ssrc: id,
                index: 5 + u64::try_from(limit).unwrap(),
                timestamp: 3,
                status: SEEN
            }
        );
    }
}
