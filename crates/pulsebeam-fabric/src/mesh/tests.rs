use std::time::Duration;

use std::num::NonZeroU64;

use super::*;

const HOLD: Duration = Duration::from_secs(1);

fn member() -> Member {
    Member {
        node: NodeId::new(),
        generation: NonZeroU64::MIN,
    }
}

fn report(origin: Member, role: Role, neighbors: &[(Member, u16)]) -> Advertisement {
    Advertisement {
        origin,
        role,
        neighbors: neighbors
            .iter()
            .map(|&(peer, cost)| (peer, NonZeroU16::new(cost).unwrap()))
            .collect(),
    }
}

#[test]
fn bilateral_max_and_hold_select_alternate_route_without_holding_a_dead_path() {
    let (publisher, relay, viewer) = (member(), member(), member());
    let p = report(
        publisher,
        Role::Router,
        &[(viewer, default_link_cost().get()), (relay, 20)],
    );
    let a = report(viewer, Role::Router, &[(publisher, 90), (relay, 40)]);
    let slow = report(relay, Role::Router, &[(publisher, 80), (viewer, 20)]);
    let fast = report(relay, Role::Router, &[(publisher, 30), (viewer, 20)]);
    let now = Instant::now();
    let mut routes = Routes::default();
    routes.reconcile(
        publisher,
        &Graph::from_reports([&p, &a, &slow]).unwrap(),
        now,
    );
    assert_eq!(routes.path(viewer), Some([viewer].as_slice()));
    let graph = Graph::from_reports([&p, &a, &fast]).unwrap();
    assert_eq!(
        graph.standby_for(publisher, &[viewer]),
        Some(vec![relay, viewer])
    );
    routes.reconcile(publisher, &graph, now);
    assert_eq!(routes.path(viewer), Some([viewer].as_slice()));
    routes.reconcile(publisher, &graph, now + HOLD);
    assert_eq!(routes.path(viewer), Some([relay, viewer].as_slice()));
    routes.reconcile(
        publisher,
        &Graph::from_reports([&p, &a]).unwrap(),
        now + HOLD,
    );
    assert_eq!(routes.path(viewer), Some([viewer].as_slice()));
}

#[test]
fn changing_preference_restarts_hold_even_after_a_reconcile_gap() {
    let (p, r, s, a) = (member(), member(), member(), member());
    let publisher = report(p, Role::Router, &[(a, 30), (r, 10), (s, 10)]);
    let viewer = report(a, Role::Edge, &[(p, 30), (r, 5), (s, 5)]);
    let slow_r = report(r, Role::Router, &[(p, 10), (a, 50)]);
    let fast_r = report(r, Role::Router, &[(p, 10), (a, 5)]);
    let slow_s = report(s, Role::Router, &[(p, 10), (a, 50)]);
    let fast_s = report(s, Role::Router, &[(p, 10), (a, 5)]);
    let graph = |r, s| Graph::from_reports([&publisher, &viewer, r, s]).unwrap();
    let via_r = graph(&fast_r, &slow_s);
    let via_s = graph(&slow_r, &fast_s);
    let just_direct = Graph::from_reports([&publisher, &viewer]).unwrap();
    assert_eq!(just_direct.standby_for(p, &[a]), None);
    let start = Instant::now();
    let mut routes = Routes::default();
    routes.reconcile(p, &graph(&slow_r, &slow_s), start);
    routes.reconcile(p, &via_r, start);
    for (millis, graph) in [
        (2_000, &via_s),
        (2_800, &via_r),
        (3_000, &via_s),
        (3_999, &via_s),
    ] {
        routes.reconcile(p, graph, start + Duration::from_millis(millis));
        assert_eq!(routes.path(a), Some([a].as_slice()));
    }
    routes.reconcile(p, &via_s, start + Duration::from_millis(4_000));
    assert_eq!(routes.path(a), Some([s, a].as_slice()));
    routes.reconcile(p, &via_r, start + Duration::from_millis(4_100));
    assert_eq!(routes.path(a), Some([s, a].as_slice()));
    let lost_s = Graph::from_reports([&publisher, &viewer, &fast_r]).unwrap();
    routes.reconcile(p, &lost_s, start + Duration::from_millis(4_101));
    assert_eq!(routes.path(a), Some([r, a].as_slice()));
}

#[test]
fn diamond_ties_are_stable_and_edges_cannot_forward_between_routers() {
    let (p, r, s, a, edge) = (member(), member(), member(), member(), member());
    let reports = [
        report(p, Role::Router, &[(s, 10), (r, 10), (edge, 1)]),
        report(r, Role::Router, &[(p, 10), (a, 10)]),
        report(s, Role::Router, &[(p, 10), (a, 10)]),
        report(a, Role::Router, &[(r, 10), (s, 10), (edge, 1)]),
        report(edge, Role::Edge, &[(p, 1), (a, 1)]),
    ];
    let mut routes = Routes::default();
    let graph = Graph::from_reports(reports.iter().rev()).unwrap();
    routes.reconcile(p, &graph, Instant::now());
    assert_eq!(routes.path(a), Some([r.min(s), a].as_slice()));
    assert_eq!(routes.path(edge), Some([edge].as_slice()));
    routes.reconcile(edge, &graph, Instant::now());
    assert_eq!(routes.path(a), Some([a].as_slice()));
}

#[test]
fn protection_skips_cheaper_routes_through_the_same_relay() {
    let (p, shared, detour, standby, a) = (member(), member(), member(), member(), member());
    let reports = [
        report(p, Role::Router, &[(shared, 5), (detour, 10), (standby, 40)]),
        report(shared, Role::Router, &[(p, 5), (detour, 10), (a, 5)]),
        report(detour, Role::Router, &[(p, 10), (shared, 10)]),
        report(a, Role::Edge, &[(shared, 5), (standby, 40)]),
        report(standby, Role::Router, &[(p, 40), (a, 40)]),
    ];
    let active = [shared, a];
    let graph = Graph::from_reports(&reports).unwrap();
    assert_eq!(
        graph.shortest_paths(p).get(&a).map(Vec::as_slice),
        Some(active.as_slice())
    );
    assert_eq!(graph.standby_for(p, &active), Some(vec![standby, a]));

    let no_standby = Graph::from_reports(&reports[..4]).unwrap();
    assert_eq!(no_standby.standby_for(p, &active), None);
    let no_primary = Graph::from_reports(reports.iter().filter(|r| r.origin != shared)).unwrap();
    assert_eq!(no_primary.standby_for(p, &active), None);
}

#[test]
fn every_four_member_route_matches_simple_path_enumeration() {
    #[derive(Clone, Copy)]
    enum Oracle {
        Exact,
        ReverseTie,
        MinimumCost,
        IgnoreGeneration,
    }

    fn routes(
        reports: &[Advertisement; 4],
        source: usize,
        permits: &impl Fn(Member, Member) -> bool,
        oracle: Oracle,
    ) -> BTreeMap<Member, Vec<Member>> {
        fn visit(
            reports: &[Advertisement; 4],
            path: &mut Vec<usize>,
            distance: u32,
            permits: &impl Fn(Member, Member) -> bool,
            oracle: Oracle,
            best: &mut BTreeMap<Member, (u32, Vec<Member>)>,
        ) {
            let origin = &reports[*path.last().unwrap()];
            if path.len() > 1 {
                let hops: Vec<_> = path[1..].iter().map(|&i| reports[i].origin).collect();
                let candidate = (distance, hops);
                let slot = best
                    .entry(origin.origin)
                    .or_insert_with(|| candidate.clone());
                if candidate.0 < slot.0
                    || (candidate.0 == slot.0
                        && if matches!(oracle, Oracle::ReverseTie) {
                            candidate.1 > slot.1
                        } else {
                            candidate.1 < slot.1
                        })
                {
                    *slot = candidate;
                }
                if origin.role != Role::Router {
                    return;
                }
            }
            let weight = |ad: &Advertisement, to: Member| {
                ad.neighbors
                    .iter()
                    .find(|(peer, _)| {
                        **peer == to
                            || (matches!(oracle, Oracle::IgnoreGeneration) && peer.node == to.node)
                    })
                    .map(|(_, cost)| u32::from(cost.get()))
            };
            for (index, next) in reports.iter().enumerate() {
                if path.contains(&index)
                    || (origin.role != Role::Router && next.role != Role::Router)
                    || !permits(origin.origin, next.origin)
                {
                    continue;
                }
                let (Some(outbound), Some(inbound)) =
                    (weight(origin, next.origin), weight(next, origin.origin))
                else {
                    continue;
                };
                let edge = if matches!(oracle, Oracle::MinimumCost) {
                    outbound.min(inbound)
                } else {
                    outbound.max(inbound)
                };
                path.push(index);
                visit(reports, path, distance + edge, permits, oracle, best);
                path.pop();
            }
        }

        let mut best = BTreeMap::new();
        visit(reports, &mut vec![source], 0, permits, oracle, &mut best);
        best.into_iter()
            .map(|(dest, (_, hops))| (dest, hops))
            .collect()
    }

    const PAIRS: [(usize, usize); 6] = [(0, 1), (0, 2), (0, 3), (1, 2), (1, 3), (2, 3)];
    let mut current = [member(), member(), member(), member()];
    current.sort_unstable();
    for member in &mut current {
        member.generation = NonZeroU64::new(2).unwrap();
    }
    let mut controls = [false; 3];
    let pair_count = u32::try_from(PAIRS.len()).unwrap();
    for encoding in 0..5u32.pow(pair_count) {
        let roles = match encoding % 3 {
            0 => [Role::Router; 4],
            1 => [Role::Router, Role::Edge, Role::Router, Role::Gateway],
            _ => [Role::Gateway, Role::Router, Role::Router, Role::Edge],
        };
        let mut reports = std::array::from_fn(|i| report(current[i], roles[i], &[]));
        let mut digits = encoding;
        for (a, b) in PAIRS {
            let option = digits % 5;
            digits /= 5;
            if option == 0 {
                continue;
            }
            let peer = if option == 4 {
                Member {
                    generation: NonZeroU64::MIN,
                    ..current[b]
                }
            } else {
                current[b]
            };
            reports[a].neighbors.insert(peer, NonZeroU16::MIN);
            if option != 3 {
                let cost = if option == 2 { 3 } else { 1 };
                reports[b]
                    .neighbors
                    .insert(current[a], NonZeroU16::new(cost).unwrap());
            }
        }
        let graph = Graph::from_reports(reports.iter().rev()).unwrap();
        for (source, &member) in current.iter().enumerate() {
            let permits = |from, to| encoding % 2 == 0 || (from, to) != (current[1], current[2]);
            let expected = routes(&reports, source, &permits, Oracle::Exact);
            assert_eq!(
                graph.shortest_paths_with(member, permits),
                expected,
                "graph={encoding}, source={source}"
            );
            for (rejected, fault) in controls.iter_mut().zip([
                Oracle::ReverseTie,
                Oracle::MinimumCost,
                Oracle::IgnoreGeneration,
            ]) {
                if !*rejected {
                    *rejected = routes(&reports, source, &permits, fault) != expected;
                }
            }
        }
    }
    assert_eq!(controls, [true; 3]);
}

#[test]
fn incident_links_require_mutual_current_generations() {
    let (p, a) = (member(), member());
    let p0 = report(p, Role::Router, &[(a, 10)]);
    let a0 = report(a, Role::Edge, &[(p, 10)]);
    let replacement = Member {
        generation: NonZeroU64::new(2).unwrap(),
        ..a
    };
    let a1 = report(replacement, Role::Edge, &[(p, 10)]);
    assert!(Graph::from_reports([&p0, &a0, &a1]).is_none());
    let mut routes = Routes::default();
    let now = Instant::now();
    routes.reconcile(p, &Graph::from_reports([&p0, &a0]).unwrap(), now);
    assert!(routes.path(a).is_some());
    routes.reconcile(p, &Graph::from_reports([&p0, &a1]).unwrap(), now);
    assert!(routes.path(a).is_none());
    assert!(routes.path(replacement).is_none());
    let p1 = report(p, Role::Router, &[(replacement, 10)]);
    routes.reconcile(p, &Graph::from_reports([&p1, &a1]).unwrap(), now);
    assert!(routes.path(replacement).is_some());
}
