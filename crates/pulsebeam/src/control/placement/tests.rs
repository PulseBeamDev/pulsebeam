#![allow(clippy::unwrap_used)]

use super::*;
use pulsebeam_runtime::rt::WorkerSnapshot;

// Rates are thousandths of one worker. Counters use microseconds, timestamps milliseconds.
fn cohort(base: Instant, millis: u64, layout: &[&[(usize, u64)]]) -> ExecutionSnapshot {
    let at = base + Duration::from_millis(millis);
    let epoch = millis + 1;
    ExecutionSnapshot {
        epoch,
        at,
        workers: layout
            .iter()
            .enumerate()
            .map(|(worker, services)| WorkerSnapshot {
                worker,
                epoch,
                scheduling_wait: Duration::ZERO,
                services: services
                    .iter()
                    .map(|&(id, rate)| ServiceSnapshot {
                        id,
                        kind: if id < layout.len() {
                            ServiceKind::Pinned
                        } else {
                            ServiceKind::Endpoint
                        },
                        affinity: None,
                        generation: 0,
                        at,
                        busy: Duration::from_micros(millis * rate),
                        scheduling_wait: Duration::ZERO,
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[test]
fn admission_counts_live_transports_including_uncommitted_reservations() {
    let mut core = ControllerCore::with_sockets(3);
    let now = Instant::now();
    let policy = Placement::default();
    let admit = |core: &ControllerCore| policy.admit(core, None, now).unwrap();
    let mut addresses = Vec::new();
    for index in 0..7 {
        let socket = admit(&core);
        assert_eq!(socket.index(), index % 3);
        addresses.push(core.reserve_transport(socket));
    }
    let released = addresses[2];
    core.release_transport(released);
    assert!(!core.reserved(released));
    assert_eq!(admit(&core), released.socket);
    let reused = core.reserve_transport(released.socket);
    assert_ne!(released, reused);
    core.release_transport(released);
    assert!(core.reserved(reused));
    assert_eq!(admit(&core), SocketId::new(1));
}

#[test]
fn measured_admission_prefers_a_quieter_worker_even_with_more_participants() {
    let mut core = ControllerCore::with_sockets(2);
    for _ in 0..10 {
        core.reserve_transport(SocketId::new(1));
    }
    let base = Instant::now();
    let layout: &[&[(usize, u64)]] = &[&[(0, 500), (2, 300)], &[(1, 50), (3, 50)]];
    let mut policy = Placement::default();
    for millis in (0..=10_000).step_by(500) {
        let snapshot = cohort(base, millis, layout);
        assert!(policy.rebalance(snapshot.at, &snapshot, 2).is_none());
    }
    let snapshot = cohort(base, 10_000, layout);
    assert_eq!(
        Placement::default().admit(&core, Some(&snapshot), snapshot.at),
        Some(SocketId::new(0))
    );
    assert_eq!(
        policy.admit(&core, Some(&snapshot), snapshot.at),
        Some(SocketId::new(1))
    );
    let stale_at = snapshot.at + MAX_OBSERVATION_AGE + Duration::from_millis(1);
    assert_eq!(
        policy.admit(&core, Some(&snapshot), stale_at),
        Some(SocketId::new(0))
    );
}

#[test]
fn unrelated_churn_does_not_disqualify_measured_workers() {
    let base = Instant::now();
    let mut policy = Placement::default();
    let mut core = ControllerCore::with_sockets(3);
    for index in [1, 2, 2] {
        core.reserve_transport(SocketId::new(index));
    }
    for millis in (0..=20_000).step_by(500) {
        let snapshot = cohort(
            base,
            millis,
            &[
                &[(0, 550), (3, 350)],
                &[(1, 50)],
                &[(2, 0), (4 + usize::try_from(millis).unwrap(), 0)],
            ],
        );
        let movement = policy.rebalance(snapshot.at, &snapshot, 3);
        if millis == 20_000 {
            assert_eq!(
                (movement, policy.admit(&core, Some(&snapshot), snapshot.at)),
                (
                    Some(ServiceMove {
                        id: 3,
                        source: 0,
                        destination: 1,
                    }),
                    Some(SocketId::new(1)),
                )
            );
        } else {
            assert!(movement.is_none());
        }
    }
}

#[test]
fn elapsed_time_not_sample_count_controls_demand_and_candidate_persistence() {
    let base = Instant::now();
    for cadence in [250, 1000] {
        let mut policy = Placement::default();
        for millis in (0..=20_000).step_by(cadence) {
            let snapshot = cohort(base, millis, &[&[(0, 550), (2, 350)], &[(1, 50)]]);
            let movement = policy.rebalance(snapshot.at, &snapshot, 2);
            if millis < 20_000 {
                assert!(movement.is_none());
            } else {
                assert_eq!(
                    movement,
                    Some(ServiceMove {
                        id: 2,
                        source: 0,
                        destination: 1
                    })
                );
            }
            assert!(policy.rebalance(snapshot.at, &snapshot, 2).is_none());
        }
    }
}

#[test]
fn a_publication_follows_its_moved_endpoint_only_after_settling_with_headroom() {
    let base = Instant::now();
    let endpoint = usize::MAX - 1;
    let publication = usize::MAX;
    for competing in [50, 270] {
        let mut policy = Placement::default();
        for millis in (0..=70_000).step_by(500) {
            let moved = millis > 20_000;
            let mut snapshot = if moved {
                cohort(
                    base,
                    millis,
                    &[
                        &[(0, 450), (publication, 100)],
                        &[(1, competing), (endpoint, 350)],
                    ],
                )
            } else {
                cohort(
                    base,
                    millis,
                    &[&[(0, 450), (publication, 100), (endpoint, 350)], &[(1, 50)]],
                )
            };
            for sample in snapshot.workers.iter_mut().flat_map(|w| &mut w.services) {
                if sample.id == publication {
                    sample.kind = ServiceKind::Publication;
                    sample.affinity = Some(endpoint);
                } else if sample.id == endpoint {
                    sample.generation = u64::from(moved);
                }
            }
            let decision = policy.rebalance(snapshot.at, &snapshot, 2);
            let expected = match millis {
                20_000 => Some(endpoint),
                70_000 if competing == 50 => Some(publication),
                _ => None,
            };
            assert_eq!(
                decision,
                expected.map(|id| ServiceMove {
                    id,
                    source: 0,
                    destination: 1
                }),
                "at {millis}ms, competing={competing}"
            );
            if millis == 20_000 {
                policy.attempted(snapshot.at);
            }
        }
        let retired = cohort(base, 70_500, &[&[(0, 450)], &[(1, competing)]]);
        assert!(policy.rebalance(retired.at, &retired, 2).is_none());
        assert_eq!(policy.history.len(), 2);
        assert!(policy.candidate.is_none());
    }
}

#[test]
fn lone_hot_services_weak_gains_and_busy_destinations_do_not_qualify() {
    let base = Instant::now();
    let cases: &[&[&[(usize, u64)]]] = &[
        &[&[(0, 900)], &[(1, 50)]],
        &[&[(0, 660), (2, 90)], &[(1, 300)]],
        &[&[(0, 550), (2, 350)], &[(1, 500)]],
        &[&[(0, 350), (2, 300)], &[(1, 50)]],
    ];
    for layout in cases {
        let mut policy = Placement::default();
        for millis in (0..=30_000).step_by(500) {
            let snapshot = cohort(base, millis, layout);
            assert!(
                policy
                    .rebalance(snapshot.at, &snapshot, layout.len())
                    .is_none()
            );
        }
    }
}

#[test]
fn an_isolated_media_burst_does_not_authorize_a_move() {
    let base = Instant::now();
    let mut policy = Placement::default();
    for millis in (0..=30_000).step_by(500) {
        let mut snapshot = cohort(base, millis, &[&[(0, 100), (2, 100)], &[(1, 50)]]);
        for service in &mut snapshot.workers[0].services {
            let extra = if service.id == 0 { 450 } else { 250 };
            service.busy += Duration::from_micros(millis.min(2000) * extra);
        }
        assert!(policy.rebalance(snapshot.at, &snapshot, 2).is_none());
    }
}

#[test]
fn partial_stale_and_reset_observations_cannot_reuse_qualified_history() {
    let base = Instant::now();
    let layout: &[&[(usize, u64)]] = &[&[(0, 550), (2, 350)], &[(1, 50)]];
    for bad_input in 0..7 {
        let mut policy = Placement::default();
        for millis in (0..=19_500).step_by(500) {
            let snapshot = cohort(base, millis, layout);
            assert!(policy.rebalance(snapshot.at, &snapshot, 2).is_none());
        }
        let mut snapshot = cohort(base, 20_000, layout);
        let now = match bad_input {
            0 => {
                snapshot.workers.pop();
                snapshot.at
            }
            1 => snapshot.at + MAX_OBSERVATION_AGE + Duration::from_millis(1),
            2 => {
                snapshot.workers[0].services[0].generation = 1;
                snapshot.at
            }
            3 => {
                snapshot.workers[0].services[0].busy = Duration::ZERO;
                snapshot.at
            }
            4 => {
                snapshot.workers[0].services[0].kind = ServiceKind::Endpoint;
                snapshot.at
            }
            5 => {
                snapshot.workers[0].services[0].id = 1;
                snapshot.workers[1].services[0].id = 0;
                snapshot.at
            }
            _ => {
                snapshot.workers[0].services[0].at -= Duration::from_secs(2);
                snapshot.at
            }
        };
        assert!(policy.rebalance(now, &snapshot, 2).is_none());
        assert!(policy.candidate.is_none());
        assert!(policy.history.is_empty());
    }
}

#[test]
fn attempted_moves_exclude_warmup_and_balanced_settled_work_stops_movement() {
    let base = Instant::now();
    let mut policy = Placement::default();
    for millis in (0..=20_000).step_by(500) {
        let snapshot = cohort(base, millis, &[&[(0, 550), (2, 350)], &[(1, 50)]]);
        let movement = policy.rebalance(snapshot.at, &snapshot, 2);
        if millis == 20_000 {
            assert!(movement.is_some());
        }
    }
    policy.attempted(base + Duration::from_secs(20));
    for millis in (20_500..50_000).step_by(500) {
        let snapshot = cohort(base, millis, &[&[(0, 550)], &[(2, 900), (1, 50)]]);
        assert!(policy.rebalance(snapshot.at, &snapshot, 2).is_none());
        assert!(policy.history.is_empty());
    }
    for millis in (50_000..=90_000).step_by(500) {
        let snapshot = cohort(base, millis, &[&[(0, 550)], &[(2, 350), (1, 50)]]);
        assert!(policy.rebalance(snapshot.at, &snapshot, 2).is_none());
    }
    assert!(policy.candidate.is_none());
}
