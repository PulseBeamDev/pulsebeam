use super::*;

type Case = [u64; 9];
type View = ([u64; 9], Vec<u64>);

fn member(node: u8, generation: u64) -> Member {
    fixture_member(node, NonZeroU64::new(generation).unwrap())
}

fn code(member: Member) -> u64 {
    u64::from(member.node.as_bytes()[0])
        .checked_mul(10)
        .and_then(|node| node.checked_add(member.generation.get()))
        .unwrap()
}

fn links(node: u8, claim: u64) -> BTreeMap<Member, NonZeroU16> {
    (claim != 0)
        .then(|| (member(node, claim), default_link_cost()))
        .into_iter()
        .collect()
}

fn frame(origin: Member, role: Role, revision: u64, claim: u64, fresh_ms: u16) -> Vec<u8> {
    let mut bytes = TAG.to_vec();
    serde_json::to_writer(
        &mut bytes,
        &[Report {
            origin,
            role,
            revision: NonZeroU64::new(revision).unwrap(),
            fresh_ms,
            links: links(
                if origin.node == member(1, 1).node {
                    2
                } else {
                    1
                },
                claim,
            )
            .into_iter()
            .collect(),
        }],
    )
    .unwrap();
    serde_json::from_slice::<Vec<Report>>(&bytes[TAG.len()..]).expect("canonical fixture report");
    bytes
}

fn view(exchange: &Exchange, now: Instant) -> View {
    let claim = |record: &Record| {
        record
            .advertisement
            .neighbors
            .keys()
            .next()
            .map_or(0, |peer| peer.generation.get())
    };
    let local = exchange.records.get(&exchange.local.node);
    let mut state = [
        exchange.local.generation.get(),
        local.map_or(0, |record| record.revision.get()),
        local.map_or(0, claim),
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    let mut remote = exchange
        .records
        .values()
        .filter(|record| record.learned_from.is_some());
    if let Some(record) = remote.next() {
        let (generation, revision) = record.stamp();
        state[3..].copy_from_slice(&[
            generation.get(),
            revision.get(),
            claim(record),
            match record.advertisement.role {
                Role::Router => 1,
                Role::Edge => 2,
                Role::Gateway => 3,
            },
            record.learned_from.map_or(0, code),
            u64::try_from(
                record
                    .fresh_until
                    .saturating_duration_since(now)
                    .as_millis(),
            )
            .unwrap(),
        ]);
        assert_eq!(record.advertisement.origin.node, member(2, 1).node);
    }
    assert!(remote.next().is_none());
    let graph = Exchange::live_graph(&exchange.records, now).unwrap();
    let mut edges = Vec::new();
    for from in graph.0.values() {
        for to in graph.0.values() {
            if Graph::cost(from, to).is_some() {
                edges.push(
                    code(from.origin)
                        .checked_mul(100)
                        .and_then(|from| from.checked_add(code(to.origin)))
                        .unwrap(),
                );
            }
        }
    }
    edges.sort_unstable();
    (state, edges)
}

fn edge(key: Case, now: Instant) {
    let [
        operation,
        local_claim,
        prior,
        pin,
        offered,
        revision,
        claim,
        freshness,
        source,
    ] = key;
    let local_role = if source == 5 {
        Role::Edge
    } else {
        Role::Router
    };
    let mut exchange = Exchange::new(member(1, 1), local_role, now);
    exchange.reconcile(links(2, local_claim), now);
    let tick = Duration::from_millis(1);
    let step_delay = if operation == 2 && revision == 1 {
        ANNOUNCE
    } else {
        tick
    };
    let step_at = now.checked_add(step_delay).unwrap();
    let prior_reports = [
        None,
        Some((1, 1, 1)),
        Some((1, 1, 2)),
        Some((1, 2, 1)),
        Some((1, 2, 2)),
        Some((2, 1, 1)),
        Some((2, 1, 2)),
        Some((2, 2, 1)),
        Some((2, 2, 2)),
    ];
    if let Some((generation, revision, fresh_ms)) = prior_reports[usize::try_from(prior).unwrap()] {
        let remote = member(2, generation);
        assert!(exchange.receive(
            &Outbound::new(remote, Role::Router),
            &frame(remote, Role::Router, revision, 1, fresh_ms),
            step_at.checked_sub(tick).unwrap(),
        ));
    }
    let before = view(&exchange, step_at);
    let mut end = step_at;
    let action = match operation {
        0 => {
            let (sender, pinned_role, claimed_role) = match source {
                0 | 6 => (member(2, pin), Role::Router, Role::Router),
                1 => (member(2, pin), Role::Edge, Role::Router),
                2 | 5 => (member(2, pin), Role::Edge, Role::Edge),
                3 => (member(3, 1), Role::Router, Role::Router),
                4 => (member(3, 1), Role::Edge, Role::Router),
                _ => panic!("unknown exchange source fixture {source}"),
            };
            let origin = member(if source == 6 { 1 } else { 2 }, offered);
            let beyond_window = FRESH.checked_add(tick).unwrap();
            let fresh_ms = [0, 2, u16::try_from(beyond_window.as_millis()).unwrap()]
                [usize::try_from(freshness).unwrap()];
            assert!(exchange.receive(
                &Outbound::new(sender, pinned_role),
                &frame(origin, claimed_role, revision, claim, fresh_ms),
                step_at,
            ));
            "Accept"
        }
        1 => {
            end = end.checked_add(tick).unwrap();
            "Expire"
        }
        2 => {
            exchange.reconcile(links(2, pin.checked_mul(offered).unwrap()), step_at);
            "Publish"
        }
        3 => {
            exchange = Exchange::new(member(1, 2), local_role, step_at);
            "Reboot"
        }
        _ => panic!("unknown exchange operation fixture {operation}"),
    };
    let after = view(&exchange, end);
    let label = if before == after { "Stutter" } else { action };
    println!(
        "MESH_EDGE {}",
        serde_json::to_string(&(key, label, before, after)).unwrap()
    );
}

#[test]
fn exchange_owner_edges() {
    let now = Instant::now();
    for local in 0..=2 {
        for prior in 0..=8 {
            for pin in 1..=2 {
                if prior > 4 && pin == 1 {
                    continue;
                }
                for generation in 1..=2 {
                    for revision in 1..=2 {
                        for claim in 0..=2 {
                            edge(
                                [0, local, prior, pin, generation, revision, claim, 1, 0],
                                now,
                            );
                        }
                    }
                }
            }
            edge([1, local, prior, 0, 0, 0, 0, 0, 0], now);
            edge([3, local, prior, 0, 0, 0, 0, 0, 0], now);
        }
        for reachable in 0..=1 {
            for due in 0..=1 {
                edge([2, local, 0, 2, reachable, due, 0, 0, 0], now);
            }
        }
    }
    // Envelope alternatives at the new, duplicate-at-expiry and reboot boundaries.
    for prior in [0, 1, 2] {
        for (generation, revision) in [(1, 1), (1, 2), (2, 1)] {
            for freshness in 0..=2 {
                for source in 0..=6 {
                    if freshness == 1 && source == 0 {
                        continue; // Already in the direct-lane matrix.
                    }
                    edge(
                        [
                            0, 1, prior, generation, generation, revision, 1, freshness, source,
                        ],
                        now,
                    );
                }
            }
        }
    }
}
