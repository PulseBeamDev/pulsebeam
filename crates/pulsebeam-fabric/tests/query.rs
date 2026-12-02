use pulsebeam_fabric::query::{Cancellation, Coverage, CoverageError, DispatchBudget, Requests};

use super::{Duration, Instant, LocalFabric, NonZeroUsize, packet, subscribe};

#[test]
fn withdrawn_and_late_replies_do_not_occupy_an_independent_delivery_lane() {
    let mut fabric = LocalFabric::default();
    let source = fabric.provision_source();
    let reader = fabric.provision_subscriber();
    let subscription = subscribe(&mut fabric, reader, source, NonZeroUsize::MIN);
    let mut lane = Requests::default();
    let now = Instant::now();
    let ttl = Duration::from_secs(1);
    let scopes = [(1, "A"), (2, "B")];
    let send = |_, scope| Some(scope);
    assert_eq!(lane.dispatch(now, ttl, scopes, |_, _| None), None);
    let first = lane.dispatch(now, ttl, scopes, send).unwrap();
    assert_eq!(first.get(), 1);
    assert_eq!(lane.dispatch(now, ttl, scopes, send), None);
    source.publish(&mut fabric, packet(17)).unwrap();
    let delivery = reader.try_recv(&mut fabric).unwrap().unwrap();
    assert_eq!(delivery.subscription, subscription);
    assert_eq!(delivery.payload, packet(17));
    assert_eq!(
        lane.cancel(now, |scope| scope == "B"),
        Some(Cancellation::Withdrawn("A"))
    );

    let next = lane.dispatch(now, ttl, scopes, send).unwrap();
    assert_ne!(next, first);
    assert_eq!(lane.resolve(first, now, |_| true), None);
    assert_eq!(lane.resolve(next, now, |_| true), Some(("B", "B")));

    let expired = lane.dispatch(now, ttl, scopes, send).unwrap();
    assert_eq!(lane.resolve(expired, now + ttl, |_| true), None);
    let current = lane.dispatch(now + ttl, ttl, scopes, send).unwrap();
    assert_eq!(lane.resolve(current, now + ttl, |_| false), None);
}

#[test]
fn coverage_requires_a_fresh_reply_from_each_distinct_expected_incarnation() {
    let mut cut = Coverage::new(3, [(1, 7), (2, 8), (2, 8), (3, 8)]).unwrap();
    let now = Instant::now();
    let near = now + Duration::from_secs(1);
    let far = now + Duration::from_secs(2);
    assert_eq!(cut.observe(&1, &7, now, far, "present"), Ok(true));
    assert_eq!(cut.observe(&2, &7, now, far, "stale epoch"), Ok(false));
    assert_eq!(cut.observe(&2, &8, now, now, "expired"), Ok(false));
    assert_eq!(cut.observe(&3, &8, now, near, "explicit empty"), Ok(true));
    assert_eq!(
        cut.observe(&3, &8, now, far, "duplicate"),
        Err(CoverageError::Conflict)
    );
    assert_eq!(cut.fresh_until(), Some(near));
    assert_eq!(
        cut.into_entries().collect::<Vec<_>>(),
        [
            ((1, 7), Some("present")),
            ((2, 8), None),
            ((3, 8), Some("explicit empty"))
        ],
    );
}

#[test]
fn rejected_queryable_dispatch_still_respects_the_drain_budget() {
    let mut queryables = DispatchBudget::new(2);
    assert_eq!(queryables.dispatch(|| None::<u8>), None);
    assert_eq!(queryables.dispatch(|| Some(1)), Some(1));
    assert_eq!(
        queryables.dispatch(|| panic!("budget exhausted")),
        None::<u8>
    );
}
