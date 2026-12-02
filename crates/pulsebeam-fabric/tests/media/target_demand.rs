use std::num::NonZeroU64;

use pulsebeam_core::dd::evidence::{ProjectionContext, TargetSet};
use pulsebeam_fabric::media::target_demand::{Demand, MAX_LEASE, Projection, Update};
use pulsebeam_runtime::time::Instant;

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
