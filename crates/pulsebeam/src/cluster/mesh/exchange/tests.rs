use pulsebeam_link::StreamControl;
use std::num::NonZeroUsize;

use super::*;

fn member() -> Member {
    Member {
        node: NodeId::new(),
        generation: NonZeroU64::MIN,
    }
}

async fn send(exchange: &Exchange, peer: &mut Outbound, now: Instant) -> Box<[u8]> {
    let (lane, mut stream) =
        StreamControl::new_authenticated(NonZeroUsize::new(MAX_FRAME).unwrap());
    exchange.flush(peer, &lane, LinkTime::from_nanos(u64::MAX), now);
    pulsebeam_runtime::time::timeout(Duration::ZERO, stream.directions().0.recv())
        .await
        .expect("expected a queued mesh report")
        .unwrap()
        .0
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn mesh_member_limit_preserves_routes_and_known_member_recovery() {
    assert_eq!(MAX_MEMBERS, 64);
    let now = Instant::now();
    let local = member();
    let known = member();
    let extra = member();
    let cost = default_link_cost();
    let links = BTreeMap::from([(known, cost), (extra, cost)]);
    let mut exchange = Exchange::new(local, Role::Router, now);
    let mut known_exchange = Exchange::new(known, Role::Gateway, now);
    let mut known_lane = Outbound::new(local, Role::Router);
    let known_inbound = Outbound::new(known, Role::Gateway);
    let back = BTreeMap::from([(local, cost)]);
    known_exchange.reconcile(back.clone(), now);
    assert!(exchange.receive(
        &known_inbound,
        &send(&known_exchange, &mut known_lane, now).await,
        now
    ));
    exchange.reconcile(links.clone(), now);
    assert_eq!(exchange.path(known), Some([known].as_slice()));

    // Ordinary announcements fill the table. The local advertisement counts
    // toward the limit even though the rest arrived over adjacent lanes.
    let mut extra_exchange = Exchange::new(extra, Role::Gateway, now);
    for admitted in 3..=MAX_MEMBERS {
        let origin = member();
        let mut sender = Exchange::new(origin, Role::Gateway, now);
        sender.reconcile(BTreeMap::new(), now);
        let frame = send(&sender, &mut Outbound::new(local, Role::Router), now).await;
        assert!(exchange.receive(&Outbound::new(origin, Role::Gateway), &frame, now));
        assert_eq!(exchange.records.len(), admitted);
    }
    extra_exchange.reconcile(back.clone(), now);
    let frame = send(
        &extra_exchange,
        &mut Outbound::new(local, Role::Router),
        now,
    )
    .await;
    assert!(exchange.receive(&Outbound::new(extra, Role::Gateway), &frame, now));
    exchange.reconcile(links.clone(), now);
    assert_eq!(exchange.records.len(), MAX_MEMBERS);
    assert!(!exchange.records.contains_key(&extra.node));
    assert_eq!(exchange.path(extra), None);
    assert_eq!(exchange.path(known), Some([known].as_slice()));

    let later = now + FRESH;
    exchange.reconcile(links.clone(), later);
    assert_eq!(exchange.path(known), None);
    known_exchange.reconcile(back, later);
    assert!(exchange.receive(
        &known_inbound,
        &send(&known_exchange, &mut known_lane, later).await,
        later
    ));
    exchange.reconcile(links, later);
    assert_eq!(exchange.path(known), Some([known].as_slice()));
    assert_eq!(exchange.records.len(), MAX_MEMBERS);
    assert_eq!(
        exchange
            .records
            .values()
            .filter(|record| record.fresh_until > later)
            .count(),
        2
    );
}

#[test]
fn protection_does_not_use_an_expired_standby_between_reconciliations() {
    let (publisher, relay, edge) = (member(), member(), member());
    let now = Instant::now();
    let cost = default_link_cost();
    let links = BTreeMap::from([(relay, cost), (edge, cost)]);
    let mut exchange = Exchange::new(publisher, Role::Router, now);
    for (origin, role, fresh_ms, links) in [
        (
            relay,
            Role::Router,
            50,
            vec![(publisher, cost), (edge, cost)],
        ),
        (
            edge,
            Role::Edge,
            100,
            vec![(publisher, cost), (relay, cost)],
        ),
    ] {
        let mut frame = TAG.to_vec();
        serde_json::to_writer(
            &mut frame,
            &[Report {
                origin,
                role,
                revision: NonZeroU64::MIN,
                fresh_ms,
                links,
            }],
        )
        .unwrap();
        assert!(exchange.receive(&Outbound::new(origin, role), &frame, now));
    }
    exchange.reconcile(links, now);
    assert_eq!(
        exchange.protection_paths(edge, now),
        Some(([edge].as_slice(), vec![relay, edge]))
    );
    assert_eq!(
        exchange.protection_paths(edge, now + Duration::from_millis(50)),
        None
    );
    assert_eq!(exchange.path(edge), Some([edge].as_slice()));
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn router_relays_fresh_bilateral_links_but_a_replay_cannot_extend_them() {
    let (p, r, a) = (member(), member(), member());
    let now = Instant::now();
    let cost = default_link_cost();
    let mut publisher = Exchange::new(p, Role::Router, now);
    let mut router = Exchange::new(r, Role::Router, now);
    let mut edge = Exchange::new(a, Role::Edge, now);
    publisher.reconcile(BTreeMap::from([(r, cost)]), now);
    router.reconcile(BTreeMap::from([(p, cost), (a, cost)]), now);
    edge.reconcile(BTreeMap::from([(r, cost)]), now);

    let mut edge_to_router = Outbound::new(r, Role::Router);
    let router_from_edge = Outbound::new(a, Role::Edge);
    assert!(router.receive(
        &router_from_edge,
        &send(&edge, &mut edge_to_router, now).await,
        now
    ));

    let mut router_to_publisher = Outbound::new(p, Role::Router);
    let frame = send(&router, &mut router_to_publisher, now).await;
    let publisher_from_router = Outbound::new(r, Role::Router);
    assert!(publisher.receive(&publisher_from_router, &frame, now));
    publisher.reconcile(BTreeMap::from([(r, cost)]), now);
    assert_eq!(publisher.path(a), Some([r, a].as_slice()));
    assert_eq!(publisher.protection_paths(a, now), None);

    let nearly_expired = now + FRESH - RECHECK;
    assert!(publisher.receive(&publisher_from_router, &frame, nearly_expired));
    publisher.reconcile(BTreeMap::from([(r, cost)]), now + FRESH);
    assert!(publisher.path(a).is_none());
    assert!(publisher.path(r).is_none());

    let mut forged = TAG.to_vec();
    serde_json::to_writer(
        &mut forged,
        &[Report {
            origin: p,
            role: Role::Router,
            revision: NonZeroU64::MAX,
            fresh_ms: 1000,
            links: vec![(r, cost)],
        }],
    )
    .unwrap();
    assert!(router.receive(&router_from_edge, &forged, now));
    router.reconcile(BTreeMap::from([(p, cost), (a, cost)]), now);
    assert!(
        router.path(p).is_none(),
        "an edge cannot attest another origin"
    );

    let recovered_at = now + FRESH + RECHECK;
    edge.reconcile(BTreeMap::from([(r, cost)]), recovered_at);
    assert!(router.receive(
        &router_from_edge,
        &send(&edge, &mut edge_to_router, recovered_at).await,
        recovered_at,
    ));
    router.reconcile(BTreeMap::from([(p, cost), (a, cost)]), recovered_at);
    // The previous lane accepted the fresh report but ended before delivery.
    drop(send(&router, &mut router_to_publisher, recovered_at).await);
    let (lane, mut stream) =
        StreamControl::new_authenticated(NonZeroUsize::new(MAX_FRAME).unwrap());
    let live = LinkTime::from_nanos(u64::MAX);
    router.flush(&mut router_to_publisher, &lane, live, recovered_at);
    assert!(
        pulsebeam_runtime::time::timeout(Duration::ZERO, stream.directions().0.recv())
            .await
            .is_err()
    );
    let mut replacement = Outbound::new(p, Role::Router);
    router.flush(&mut replacement, &lane, live, recovered_at);
    let (fresh, _) = pulsebeam_runtime::time::timeout(Duration::ZERO, stream.directions().0.recv())
        .await
        .expect("fresh stream must re-advertise even a previously enqueued revision")
        .unwrap();
    assert!(publisher.receive(&publisher_from_router, &fresh, recovered_at));
    publisher.reconcile(BTreeMap::from([(r, cost)]), recovered_at);
    assert_eq!(publisher.path(a), Some([r, a].as_slice()));
}
