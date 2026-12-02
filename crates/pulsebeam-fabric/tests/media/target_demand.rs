use std::num::NonZeroU64;

use pulsebeam_core::dd::evidence::{ProjectionContext, TargetSet};
use pulsebeam_fabric::media::target_demand::{
    Advertisement, Demand, MAX_LEASE, Observation, Projection, Receipt, SummaryTx, Update,
};
use pulsebeam_runtime::{
    sync::oneshot,
    time::{Duration, Instant},
};

const TURN: Duration = Duration::from_millis(150);

#[test]
fn unions_only_comparable_evidence_and_respects_whole_demand() {
    let context = ProjectionContext {
        attachment: 1,
        active_targets: 0b111,
    };
    let make = |context, mask| Projection::targets(context, TargetSet::new(mask).unwrap());
    let base = make(context, 0b100).unwrap();
    let other = make(context, 0b001).unwrap();
    assert_eq!(base.union(other), make(context, 0b101).unwrap());
    assert_eq!(base.union(Projection::Whole), Projection::Whole);
    let replacement = ProjectionContext {
        attachment: 9,
        ..context
    };
    assert_eq!(
        base.union(make(replacement, 0b001).unwrap()),
        Projection::Whole
    );
    assert_eq!(make(context, 0b1000), None);
}

#[test]
fn refresh_extends_only_the_current_generation_and_replay_cannot_change_it() {
    let mut demand = Demand::default();
    let now = Instant::now();
    let refresh = now + MAX_LEASE / 2;
    let route_expires = now + MAX_LEASE * 2;
    let context = ProjectionContext {
        attachment: 100,
        active_targets: 0b11,
    };
    let base = Projection::targets(context, TargetSet::new(0b01).unwrap()).unwrap();
    let lease = |projection, expires| Update::Lease {
        projection,
        expires,
    };
    let first = NonZeroU64::MIN;
    let next = NonZeroU64::new(2).unwrap();

    assert!(demand.apply(now, route_expires, first, lease(base, now + MAX_LEASE)));
    assert!(demand.apply(
        refresh,
        route_expires,
        next,
        lease(base, refresh + MAX_LEASE)
    ));
    assert_eq!(demand.live(now + MAX_LEASE), Some(base));
    assert!(!demand.apply(
        refresh,
        route_expires,
        first,
        lease(Projection::Whole, refresh + MAX_LEASE)
    ));
    assert!(!demand.apply(refresh, route_expires, next, Update::Withdraw));
    assert_eq!(demand.live(refresh), Some(base));
    assert_eq!(demand.live(refresh + MAX_LEASE), None);
}

#[test]
fn expiration_and_withdrawal_do_not_reopen_an_old_generation() {
    let mut demand = Demand::default();
    let now = Instant::now();
    let lease_expires = now + MAX_LEASE;
    let route_expires = now + MAX_LEASE * 3;
    let generation = |n| NonZeroU64::new(n).unwrap();
    let lease = |expires| Update::Lease {
        projection: Projection::Whole,
        expires,
    };

    assert!(!demand.apply(now, route_expires, generation(10), lease(route_expires)));
    assert!(demand.apply(now, route_expires, generation(1), lease(lease_expires)));
    assert_eq!(demand.live(now), Some(Projection::Whole));
    assert_eq!(demand.live(lease_expires), None);
    let renewed = lease(lease_expires + MAX_LEASE);
    assert!(!demand.apply(lease_expires, route_expires, generation(1), renewed));
    assert!(demand.apply(lease_expires, route_expires, generation(2), renewed));
    assert!(demand.apply(
        lease_expires,
        route_expires,
        generation(3),
        Update::Withdraw
    ));
    assert!(!demand.apply(lease_expires, route_expires, generation(2), renewed));
    assert_eq!(demand.live(lease_expires), None);
    assert!(!demand.apply(
        route_expires,
        route_expires,
        generation(4),
        Update::Withdraw
    ));
}

fn targets(mask: u32) -> Projection {
    let context = ProjectionContext {
        attachment: 100,
        active_targets: 0b11,
    };
    Projection::targets(
        context,
        TargetSet::new(mask).expect("nonempty fixture mask"),
    )
    .expect("mask belongs to this context")
}

fn receipt(projection: Option<Projection>, expires: Instant) -> Receipt {
    let (reply, receipt) = oneshot::channel();
    reply
        .send(Observation {
            projection,
            expires,
        })
        .expect("sample receiver is live");
    receipt
}

fn send(tx: &mut SummaryTx, now: Instant, route_expires: Instant) -> Advertisement {
    let mut sent = None;
    tx.step(
        now,
        route_expires,
        |_| panic!("unexpected summary transition"),
        |update| {
            assert!(sent.replace(update).is_none());
            true
        },
    );
    sent.expect("summary should advertise a value")
}

#[test]
fn sibling_samples_refresh_and_withdraw_without_accepting_stale_budget() {
    let mut tx = SummaryTx::default();
    let origin = Instant::now();
    let route_expires = origin + 10 * TURN;
    let [base, upper, union] = [Some(targets(1)), Some(targets(2)), Some(targets(3))];
    let sample = |tx: &mut SummaryTx, n: u32, siblings: [Option<Projection>; 2], expected| {
        let now = origin + TURN * (n - 1);
        tx.step(
            now,
            route_expires,
            |expires| {
                siblings
                    .map(|projection| receipt(projection, expires))
                    .into()
            },
            |_| panic!("unexpected summary transition"),
        );
        let update = send(tx, now, route_expires);
        assert_eq!(
            (update.generation.get(), update.projection),
            (u64::from(n), expected)
        );
        now
    };
    let budget = |n| NonZeroU64::new(n).expect("budget generation is nonzero");

    sample(&mut tx, 1, [base, upper], union);
    sample(&mut tx, 2, [base, upper], union);
    let now = sample(&mut tx, 3, [base, None], base);
    assert!(!tx.accepts_budget(now, budget(1)), "two samples behind");
    assert!(tx.accepts_budget(now, budget(2)), "one sample behind");
    assert!(!tx.accepts_budget(now, budget(2)), "replayed feedback");
    assert!(tx.accepts_budget(now, budget(3)));
    let now = sample(&mut tx, 4, [None, None], None);
    assert!(!tx.accepts_budget(now, budget(3)), "demand withdrawn");
    let now = sample(&mut tx, 5, [base, None], base);
    assert!(
        !tx.accepts_budget(now, budget(4)),
        "preceding targeting run"
    );
    assert!(tx.accepts_budget(now, budget(5)));
}

#[test]
fn completed_sample_wakes_early_but_backpressure_does_not_spin() {
    let origin = Instant::now();
    let route_expires = origin + 10 * TURN;
    let mut tx = SummaryTx::default();
    tx.step(
        origin,
        route_expires,
        |expires| vec![receipt(Some(targets(1)), expires)],
        |_| panic!("unexpected summary transition"),
    );
    let targeted = send(&mut tx, origin, route_expires);

    let now = origin + TURN;
    let (reply, pending) = oneshot::channel();
    tx.step(
        now,
        route_expires,
        |_| vec![pending],
        |_| panic!("unexpected summary transition"),
    );
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(!tx.poll_delivery(&mut cx));
    reply
        .send(Observation {
            projection: None,
            expires: now + 2 * TURN,
        })
        .expect("sample receiver is live");
    assert!(tx.poll_delivery(&mut cx));
    tx.step(
        now,
        route_expires,
        |_| panic!("unexpected summary transition"),
        |update| {
            assert_eq!(update.generation.get(), 2);
            assert_eq!(update.projection, None);
            false
        },
    );
    assert!(!tx.poll_delivery(&mut cx));
    assert!(
        !tx.accepts_budget(now, targeted.generation),
        "observed withdrawal fences feedback even while the lane is full"
    );
    let update = send(&mut tx, now + TURN, route_expires);
    assert_eq!(update.generation.get(), 2);
    assert_eq!(update.projection, None);
    assert!(!tx.delivery_ready());
}

#[test]
fn delayed_siblings_and_backpressure_share_one_effective_expiry() {
    let origin = Instant::now();
    let route_expires = origin + 10 * TURN;
    let mut tx = SummaryTx::default();
    let absence_expires = origin + Duration::from_millis(240);
    let (reply, pending) = oneshot::channel();
    tx.step(
        origin,
        route_expires,
        |_| vec![receipt(None, absence_expires), pending],
        |_| panic!("unexpected summary transition"),
    );
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(!tx.poll_delivery(&mut cx));
    reply
        .send(Observation {
            projection: Some(targets(1)),
            expires: route_expires,
        })
        .expect("sample receiver is live");
    assert!(tx.poll_delivery(&mut cx));
    tx.step(
        origin + TURN / 2,
        route_expires,
        |_| panic!("unexpected summary transition"),
        |_| false,
    );
    let update = send(&mut tx, origin + TURN, route_expires);
    assert_eq!(update.projection, Some(targets(1)));
    assert_eq!(update.send_before + update.ttl, absence_expires);
    assert!(!tx.accepts_budget(absence_expires, update.generation));

    let now = absence_expires;
    let child_expires = now + TURN / 2;
    tx.step(
        now,
        route_expires,
        |_| {
            vec![
                receipt(Some(targets(1)), route_expires),
                receipt(Some(targets(2)), child_expires),
            ]
        },
        |_| panic!("unexpected summary transition"),
    );
    tx.step(
        now,
        route_expires,
        |_| panic!("unexpected summary transition"),
        |update| {
            assert_eq!(update.projection, Some(targets(3)));
            assert_eq!(update.send_before + update.ttl, child_expires);
            false
        },
    );
    let fallback = send(&mut tx, child_expires, route_expires);
    assert_eq!(fallback.projection, Some(Projection::Whole));
    assert_eq!(
        fallback.generation.get(),
        2,
        "blocked targets never advanced the fence"
    );
}

#[test]
fn a_lost_child_discards_unread_observations_and_fences_feedback() {
    let origin = Instant::now();
    let route_expires = origin + 10 * TURN;
    let mut tx = SummaryTx::default();
    tx.step(
        origin,
        route_expires,
        |expires| vec![receipt(Some(targets(1)), expires)],
        |_| panic!("unexpected summary transition"),
    );
    let targeted = send(&mut tx, origin, route_expires);
    let now = origin + TURN;
    let (reply, pending) = oneshot::channel();
    tx.step(
        now,
        route_expires,
        |_| vec![pending],
        |_| panic!("unexpected summary transition"),
    );
    tx.invalidate(now, route_expires, |update| {
        assert_eq!(update.projection, Some(Projection::Whole));
        false
    });
    assert!(
        reply
            .send(Observation {
                projection: Some(targets(2)),
                expires: route_expires
            })
            .is_err()
    );
    assert!(!tx.delivery_ready());
    assert!(!tx.accepts_budget(now, targeted.generation));
    tx.invalidate(now + TURN, route_expires, |update| {
        assert_eq!(update.generation.get(), 2);
        assert_eq!(update.projection, Some(Projection::Whole));
        true
    });
}
