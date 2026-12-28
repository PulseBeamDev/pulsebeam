use super::*;
use crate::cluster::fabric::{
    Interest, Links,
    interest::Interests,
    topology::{Region, Roster},
};
use pulsebeam_core::fabric::canonical::{Budget, Dependencies, Original};
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_runtime::time::Instant;
use pulsebeam_transport::dtls_srtp::wan::{Limits, fabric::Role};
use std::num::{NonZeroU64, NonZeroUsize};

const P: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes());
fn association(role: Role) -> Association {
    Association::new(
        &[17; 56],
        role,
        "127.0.0.1:8000".parse().unwrap(),
        Limits {
            active_bindings: 2,
            epoch_bindings: 12,
            packet_budget: Budget::MAX,
        },
        pulsebeam_runtime::time::Instant::now().into_std(),
        pulsebeam_transport::dtls_srtp::wan::fabric::Reporting::new(
            std::num::NonZeroU64::new(100_000_000).unwrap(),
            40,
            120,
        )
        .unwrap(),
    )
    .unwrap()
}
fn links(owner: u64, neighbor: Vec<u64>) -> Links {
    Links {
        owner,
        neighbor,
        serial: 1,
        incarnation: 1,
        ..Default::default()
    }
}
fn interest(owner: u64) -> Interest {
    Interest {
        owner,
        namespace_id: "a".into(),
        expression: "**".into(),
        present: true,
        ..Default::default()
    }
}
fn imported() -> Declare {
    Declare {
        origin: 1,
        ingress: 0,
        declaration_id: 1,
        publication_id: P.as_bytes().to_vec(),
        namespace_id: "a".into(),
        key: "mic".into(),
        primary_pt: 96,
        present: true,
    }
}
fn single(changes: Changes) -> Change {
    assert!(changes.failures.is_empty());
    let [one] = changes.ordered.try_into().unwrap();
    one
}
fn peer(changes: Changes, key: SessionKey) -> Demand {
    let Change::Peer(actual, demand) = single(changes) else {
        panic!("expected peer")
    };
    assert_eq!(actual, key);
    demand
}
fn unchanged(changes: Changes) {
    assert!(changes.ordered.is_empty() && changes.failures.is_empty());
}
fn selector() -> Selector {
    Selector::new("a".into(), "**".into(), None).unwrap()
}

#[test]
fn shared_route_installs_before_first_packet_and_last_release_keeps_discovery() {
    let roster = Roster::new(&[1, 2, 3], &[(1, 2), (2, 3)], &[]).unwrap();
    let mut region = Region::new(roster, 2, NonZeroU64::MIN).unwrap();
    let (parent, _) = region.activate(1, 1).unwrap();
    let (child, _) = region.activate(3, 1).unwrap();
    for key in [parent, child] {
        assert!(
            region
                .receive(key, links(key.peer(), vec![2]))
                .unwrap()
                .changed
        );
    }
    let mut sessions = BTreeMap::from([
        (parent, association(Role::Server)),
        (child, association(Role::Client)),
    ]);
    let mut origin = association(Role::Client);
    let mut interests = Interests::new(NonZeroUsize::new(3).unwrap());
    let _ = interests
        .acquire(&mut region, NonZeroU64::MIN, selector())
        .unwrap();
    let _ = interests
        .receive(&mut region, Port::Peer(child), interest(3))
        .unwrap();
    let mut declarations = Declarations::new(NonZeroUsize::MIN);
    assert_eq!(
        declarations
            .receive(&mut region, &interests, Port::Peer(parent), imported())
            .unwrap()
            .0,
        [(Port::Peer(child), imported())]
    );
    let mut demands = Demands::default();
    unchanged(demands.reconcile(&declarations, [], &mut sessions, true));
    let downstream = Demand {
        declaration_id: 1,
        primary_ssrc: 0x8000_0010,
        rtx_ssrc: 0x8000_0011,
        selection: 4,
    };
    demands
        .receive(
            &declarations,
            child,
            sessions.get_mut(&child).unwrap(),
            downstream,
        )
        .unwrap();
    let first = peer(
        demands.reconcile(&declarations, [(P, 1), (P, 1)], &mut sessions, true),
        parent,
    );
    assert_eq!(first.selection, 5);
    let binding = demands.upstream(P).unwrap().1.binding.unwrap();
    assert_eq!(
        (binding.primary, binding.repair),
        (first.primary_ssrc, Some(first.rtx_ssrc))
    );
    origin
        .install(
            pulsebeam_runtime::time::Instant::now().into_std(),
            Direction::Send,
            binding,
        )
        .unwrap();
    let packet = Original {
        position: 42_u32.into(),
        profile: Profile::Opus,
        marker: true,
        timestamp: 123,
        dd: Dependencies::NONE,
        payload: b"hello",
    };
    let sealed = origin
        .seal_primary(Instant::now().into_std(), binding.primary, packet)
        .unwrap();
    use forwarding::{Context, Destination};
    let mut context = Context::new(P);
    let from = sessions[&parent].peer();
    let arrival = demands
        .open(&mut sessions, parent, from, &sealed.bytes, Budget::MAX)
        .unwrap();
    let mut leaf = association(Role::Server);
    let branch = demands
        .child(P, Port::Peer(child))
        .unwrap()
        .binding
        .unwrap();
    leaf.install(
        pulsebeam_runtime::time::Instant::now().into_std(),
        Direction::Receive,
        branch,
    )
    .unwrap();
    let mut copies = (0, 0);
    context
        .network(&declarations, &demands, &arrival, Budget::MAX)
        .unwrap()
        .visit(|target, original, _| {
            assert_eq!(original, packet);
            match target {
                Destination::Local => copies.0 += 1,
                Destination::Peer(work) => {
                    assert_eq!(work.key(), child);
                    let sent = work
                        .protect(&declarations, &demands, &mut sessions)
                        .unwrap()
                        .unwrap();
                    let clear = leaf
                        .open_rtp(Instant::now().into_std(), leaf.peer(), &sent.bytes)
                        .unwrap();
                    assert_eq!(branch.decode(Budget::MAX, &clear.bytes).unwrap().0, packet);
                    copies.1 += 1;
                }
                Destination::Handoff { .. } => panic!("unexpected handoff"),
            }
        });
    assert_eq!(copies, (1, 1));
    // A lost transmission is repaired on this leg only. Its original was
    // already admitted, so a successful RTX must not deliver it twice.
    let now = Instant::now().into_std();
    let missing = origin.seal_primary(now, binding.primary, packet).unwrap();
    let after = origin
        .seal_primary(
            now,
            binding.primary,
            Original {
                position: 44_u32.into(),
                ..packet
            },
        )
        .unwrap();
    demands
        .open(&mut sessions, parent, from, &after.bytes, Budget::MAX)
        .unwrap();
    let at = Instant::now()
        .into_std()
        .checked_add(std::time::Duration::from_millis(10))
        .unwrap();
    let request = sessions
        .get_mut(&parent)
        .unwrap()
        .poll_control(at, 0)
        .unwrap()
        .packet
        .unwrap();
    origin.open_rtcp(at, origin.peer(), &request.bytes).unwrap();
    let repair = origin
        .repair(at, binding.primary, missing.index, first.selection, |_| {
            true
        })
        .unwrap()
        .unwrap();
    let repaired = demands
        .open(&mut sessions, parent, from, &repair.bytes, Budget::MAX)
        .unwrap();
    assert_eq!(
        repaired.transmission.osn,
        Some(arrival.transmission.sequence.wrapping_add(1))
    );
    assert!(
        context
            .network(&declarations, &demands, &repaired, Budget::MAX)
            .is_none()
    );
    unchanged(demands.reconcile(&declarations, [(P, 5)], &mut sessions, true));
    assert_eq!(
        peer(
            demands.reconcile(&declarations, [], &mut sessions, true),
            parent
        ),
        Demand {
            selection: 4,
            ..first
        }
    );
    let zero = Demand {
        declaration_id: 1,
        ..Default::default()
    };
    let next = Original {
        position: 43_u32.into(),
        ..packet
    };
    let held = origin
        .seal_primary(Instant::now().into_std(), binding.primary, next)
        .unwrap();
    let pending = demands
        .open(&mut sessions, parent, from, &held.bytes, Budget::MAX)
        .unwrap();
    let mut queued = None;
    context
        .network(&declarations, &demands, &pending, Budget::MAX)
        .unwrap()
        .visit(|target, _, _| {
            let Destination::Peer(work) = target else {
                panic!("no local subscribers")
            };
            queued = Some(work);
        });
    let late = origin
        .seal_primary(Instant::now().into_std(), binding.primary, packet)
        .unwrap();
    demands
        .receive(
            &declarations,
            child,
            sessions.get_mut(&child).unwrap(),
            zero,
        )
        .unwrap();
    assert_eq!(
        peer(
            demands.reconcile(&declarations, [], &mut sessions, true),
            parent
        ),
        zero
    );
    let rx = sessions.get_mut(&parent).unwrap();
    assert!(
        rx.open_rtp(Instant::now().into_std(), rx.peer(), &late.bytes)
            .is_err()
    );
    assert!(
        queued
            .unwrap()
            .protect(&declarations, &demands, &mut sessions)
            .unwrap()
            .is_none()
    );
    assert!(demands.upstream(P).is_none());
    assert!(demands.child(P, Port::Peer(child)).is_none());
    assert_eq!(declarations.available().count(), 1);
    assert!(declarations.exported(Port::Peer(child), P).is_some());
    let fresh = peer(
        demands.reconcile(&declarations, [(P, 1)], &mut sessions, true),
        parent,
    );
    assert_ne!(first.primary_ssrc, fresh.primary_ssrc);
    assert_ne!(first.rtx_ssrc, fresh.rtx_ssrc);
    let _ = declarations
        .receive(
            &mut region,
            &interests,
            Port::Peer(parent),
            Declare {
                present: false,
                ..imported()
            },
        )
        .unwrap();
    unchanged(demands.reconcile(&declarations, [(P, 1)], &mut sessions, true));
    assert!(demands.upstream(P).is_none());
    // A crossed request against the withdrawn declaration is stale, even
    // though its SSRCs would be illegal to reuse on a live declaration.
    demands
        .receive(
            &declarations,
            child,
            sessions.get_mut(&child).unwrap(),
            downstream,
        )
        .unwrap();
    assert!(demands.child(P, Port::Peer(child)).is_none());
    for declaration_id in [0, 2] {
        assert_eq!(
            demands.receive(
                &declarations,
                child,
                sessions.get_mut(&child).unwrap(),
                Demand {
                    declaration_id,
                    ..downstream
                }
            ),
            Err(Error::Invalid(Port::Peer(child)))
        );
    }
}

#[test]
fn cost_flip_stops_live_parent_before_replacement_and_fences_delayed_media() {
    let roster = Roster::new(&[1, 2, 3], &[(1, 2), (2, 3), (1, 3)], &[]).unwrap();
    let mut region = Region::new(roster, 3, NonZeroU64::MIN).unwrap();
    let (direct, _) = region.activate(1, 1).unwrap();
    let (via, _) = region.activate(2, 1).unwrap();
    let mut sessions = BTreeMap::from([
        (direct, association(Role::Server)),
        (via, association(Role::Server)),
    ]);
    let mut interests = Interests::new(NonZeroUsize::MIN);
    let mut declarations = Declarations::new(NonZeroUsize::new(2).unwrap());
    let _ = interests
        .acquire(&mut region, NonZeroU64::MIN, selector())
        .unwrap();
    for (key, neighbors) in [(direct, vec![2, 3]), (via, vec![1, 3])] {
        assert!(
            region
                .receive(
                    key,
                    Links {
                        cost: vec![1, 1],
                        ..links(key.peer(), neighbors)
                    }
                )
                .unwrap()
                .changed
        );
        let _ = interests.reconcile(&mut region);
        let _ = declarations
            .receive(&mut region, &interests, Port::Peer(key), imported())
            .unwrap();
    }
    let mut demands = Demands::default();
    let first = peer(
        demands.reconcile(&declarations, [(P, 5)], &mut sessions, true),
        direct,
    );
    let mut origin = association(Role::Client);
    origin
        .install(
            pulsebeam_runtime::time::Instant::now().into_std(),
            Direction::Send,
            demands.upstream(P).unwrap().1.binding.unwrap(),
        )
        .unwrap();
    let packet = Original {
        position: 42_u32.into(),
        profile: Profile::Opus,
        marker: true,
        timestamp: 123,
        dd: Dependencies::NONE,
        payload: b"in flight",
    };
    let mut context = forwarding::Context::new(P);
    let initial = origin
        .seal_primary(Instant::now().into_std(), first.primary_ssrc, packet)
        .unwrap();
    let from = sessions[&direct].peer();
    let arrival = demands
        .open(&mut sessions, direct, from, &initial.bytes, Budget::MAX)
        .unwrap();
    assert!(
        context
            .network(&declarations, &demands, &arrival, Budget::MAX)
            .is_some()
    );
    let delayed = origin
        .seal_primary(Instant::now().into_std(), first.primary_ssrc, packet)
        .unwrap();
    origin.retire(
        pulsebeam_runtime::time::Instant::now().into_std(),
        first.primary_ssrc,
    );
    let mut alternate = association(Role::Client);
    for (cost, old, new) in [(10, direct, via), (1, via, direct)] {
        assert!(region.costs(&[(1, cost)]).unwrap().changed);
        let _ = interests.reconcile(&mut region);
        let _ = declarations.reconcile(&mut region, &interests).unwrap();
        let changes = demands.reconcile(&declarations, [(P, 5)], &mut sessions, true);
        assert!(changes.failures.is_empty());
        let [Change::Peer(stopped, zero), Change::Peer(started, fresh)] =
            changes.ordered.as_slice()
        else {
            panic!("expected ordered replacement")
        };
        assert_eq!((*stopped, *started), (old, new));
        assert_eq!(
            *zero,
            Demand {
                declaration_id: 1,
                ..Default::default()
            }
        );
        assert_eq!(fresh.selection, 5);
        assert_eq!(
            demands.upstream(P).unwrap().0,
            Source::Remote(Port::Peer(new))
        );
        if new == direct {
            assert_ne!(first.primary_ssrc, fresh.primary_ssrc);
            assert_ne!(first.rtx_ssrc, fresh.rtx_ssrc);
        }
        let rx = sessions.get_mut(&direct).unwrap();
        assert!(
            rx.open_rtp(Instant::now().into_std(), rx.peer(), &delayed.bytes)
                .is_err()
        );
        let sender = if new == direct {
            &mut origin
        } else {
            &mut alternate
        };
        sender
            .install(
                pulsebeam_runtime::time::Instant::now().into_std(),
                Direction::Send,
                demands.upstream(P).unwrap().1.binding.unwrap(),
            )
            .unwrap();
        let duplicate = sender
            .seal_primary(Instant::now().into_std(), fresh.primary_ssrc, packet)
            .unwrap();
        let arrival = demands
            .open(&mut sessions, new, from, &duplicate.bytes, Budget::MAX)
            .unwrap();
        assert!(
            context
                .network(&declarations, &demands, &arrival, Budget::MAX)
                .is_none()
        );
        let next = Original {
            position: if new == direct { 44_u32 } else { 43_u32 }.into(),
            ..packet
        };
        let wire = sender
            .seal_primary(Instant::now().into_std(), fresh.primary_ssrc, next)
            .unwrap();
        let arrival = demands
            .open(&mut sessions, new, from, &wire.bytes, Budget::MAX)
            .unwrap();
        assert!(
            context
                .network(&declarations, &demands, &arrival, Budget::MAX)
                .is_some()
        );
    }
}

#[test]
fn live_demand_replaces_a_complete_pair_at_capacity_and_rejects_reuse() {
    let mut region = Region::new(
        Roster::new(&[1, 2], &[(1, 2)], &[]).unwrap(),
        2,
        NonZeroU64::MIN,
    )
    .unwrap();
    let (child, _) = region.activate(1, 1).unwrap();
    assert!(region.receive(child, links(1, vec![2])).unwrap().changed);
    let mut interests = Interests::new(NonZeroUsize::MIN);
    let _ = interests
        .receive(&mut region, Port::Peer(child), interest(1))
        .unwrap();
    let mut declarations = Declarations::new(NonZeroUsize::MIN);
    let _ = declarations
        .publish(
            &mut region,
            &interests,
            P,
            "a".into(),
            "mic".into(),
            Profile::Opus,
        )
        .unwrap();
    let mut media = association(Role::Server);
    let mut demands = Demands::default();
    let install = Demand {
        declaration_id: 1,
        primary_ssrc: 0x12345678,
        rtx_ssrc: 0x12345679,
        selection: 4,
    };
    let select = Demand {
        selection: 5,
        ..install
    };
    let replace = Demand {
        primary_ssrc: 0x23456789,
        rtx_ssrc: 0x2345678a,
        ..select
    };
    for (demand, installation) in [(install, 1), (select, 1), (replace, 2)] {
        demands
            .receive(&declarations, child, &mut media, demand)
            .unwrap();
        let branch = demands.child(P, Port::Peer(child)).unwrap();
        assert_eq!(branch.selection, demand.selection);
        assert_eq!(branch.installed, installation);
        assert_eq!(branch.binding.unwrap().primary, demand.primary_ssrc);
    }
    demands
        .receive(
            &declarations,
            child,
            &mut media,
            Demand {
                declaration_id: 1,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(demands.child(P, Port::Peer(child)).is_none());
    assert_eq!(
        demands.receive(&declarations, child, &mut media, install),
        Err(Error::Media(child, MediaError::Binding))
    );
}

#[test]
fn shared_egress_waits_for_each_failed_neighbor_not_each_source() {
    use std::time::Duration;
    let path = Admission::default();
    let mut a = Path {
        stopped: path.clone(),
        restriction: None,
    };
    let mut b = Path {
        stopped: path,
        restriction: None,
    };
    for _ in 0..2 {
        a.stop(Duration::ZERO);
    }
    assert!(b.blocked());
    b.stop(Duration::ZERO);
    assert!(a.requalify());
    assert!(a.requalify());
    assert!(a.blocked());
    assert!(b.requalify());
    assert!(!a.blocked());
    assert!(!b.blocked());
}

#[test]
fn paced_video_rechecks_selection_and_expiry_before_spending_indices() {
    use forwarding::{Context, Destination, Queue};
    use std::time::Duration;

    let mut region = Region::new(
        Roster::new(&[1, 2], &[(1, 2)], &[]).unwrap(),
        1,
        NonZeroU64::MIN,
    )
    .unwrap();
    let (key, _) = region.activate(2, 1).unwrap();
    let _ = region.receive(key, links(2, vec![1])).unwrap();
    let mut interests = Interests::new(NonZeroUsize::MIN);
    let _ = interests
        .receive(&mut region, Port::Peer(key), interest(2))
        .unwrap();
    let mut declarations = Declarations::new(NonZeroUsize::MIN);
    let _ = declarations
        .publish(
            &mut region,
            &interests,
            P,
            "a".into(),
            "camera".into(),
            Profile::Av1,
        )
        .unwrap();
    let mut sessions = BTreeMap::from([(key, association(Role::Client))]);
    let mut demands = Demands::default();
    let request = |selection| Demand {
        selection,
        declaration_id: 1,
        primary_ssrc: 0x80000002,
        rtx_ssrc: 0,
    };
    demands
        .receive(
            &declarations,
            key,
            sessions.get_mut(&key).unwrap(),
            request(1),
        )
        .unwrap();
    let _ = demands.reconcile(&declarations, [], &mut sessions, false);
    let binding = demands.child(P, Port::Peer(key)).unwrap().binding.unwrap();
    let mut leaf = association(Role::Server);
    let start = Instant::now();
    leaf.install(start.into_std(), Direction::Receive, binding)
        .unwrap();

    let mut queue = Queue::default();
    let mut context = Context::new(P);
    let mut sent = Vec::new();
    let mut offer = |n: u32,
                     now: Instant,
                     queue: &mut Queue,
                     demands: &Demands,
                     sessions: &mut BTreeMap<_, _>| {
        let packet = Original {
            position: n.into(),
            profile: Profile::Av1,
            timestamp: n,
            marker: true,
            dd: if n == 20 {
                Dependencies::NONE
            } else {
                Dependencies::new(3, &[0xc0, 0, 42, 0x22, 0x60]).unwrap()
            },
            payload: &[1; 1100],
        };
        let mut sent = None;
        context
            .local(&declarations, demands, packet, Budget::MAX)
            .unwrap()
            .visit(|to, _, _| {
                let Destination::Peer(work) = to else {
                    panic!("only one child")
                };
                sent = queue
                    .offer(now, work, &declarations, demands, sessions)
                    .unwrap();
            });
        sent
    };
    for n in 1..=20 {
        if let Some(packet) = offer(n, start, &mut queue, &demands, &mut sessions) {
            sent.push((start, packet));
        }
    }
    assert_eq!(sent.len(), 2);
    while let Some(at) = queue.deadline() {
        assert!(at < start.checked_add(Duration::from_millis(2)).unwrap());
        if let Some(wire) = queue
            .poll(at, &declarations, &demands, &mut sessions)
            .unwrap()
        {
            sent.push((at, wire));
        }
    }
    // Two immediate attempts and sixteen deferred. The last ordinary
    // packet displaced a discardable fragment without spending its index.
    assert_eq!(sent.len(), 18);
    let first = sent[0].1.index;
    for ((at, wire), n) in sent.into_iter().zip((1..=17).chain([20])) {
        let clear = leaf
            .open_rtp(at.into_std(), leaf.peer(), &wire.bytes)
            .unwrap();
        let (packet, _) = binding.decode(Budget::MAX, &clear.bytes).unwrap();
        assert_eq!(packet.position.get(), n);
    }

    for (delay, n, mask, offset) in [(30, 21_u32, 1, 18), (60, 24, 2, 20)] {
        let now = start.checked_add(Duration::from_millis(delay)).unwrap();
        for j in 0..3 {
            let n = n.strict_add(j);
            let sent = offer(n, now, &mut queue, &demands, &mut sessions);
            if j < 2 {
                assert_eq!(
                    sent.unwrap().index,
                    first.strict_add(offset).strict_add(j.into())
                );
            } else {
                assert!(sent.is_none());
            }
        }
        let ready = queue.deadline().unwrap();
        demands
            .receive(
                &declarations,
                key,
                sessions.get_mut(&key).unwrap(),
                request(mask),
            )
            .unwrap();
        let _ = demands.reconcile(&declarations, [], &mut sessions, false);
        let check = if mask == 1 {
            now.checked_add(Duration::from_millis(20)).unwrap()
        } else {
            ready
        };
        assert!(
            queue
                .poll(check, &declarations, &demands, &mut sessions)
                .unwrap()
                .is_none()
        );
        assert!(queue.deadline().is_none());
    }
}

#[test]
fn video_fanout_prunes_per_child_and_rechecks_selection_before_sealing() {
    let mut region = Region::new(
        Roster::new(&[1, 2, 3], &[(1, 2), (1, 3)], &[]).unwrap(),
        1,
        NonZeroU64::MIN,
    )
    .unwrap();
    let mut interests = Interests::new(NonZeroUsize::new(2).unwrap());
    let mut declarations = Declarations::new(NonZeroUsize::MIN);
    let mut sessions = BTreeMap::new();
    for id in [2, 3] {
        let (key, _) = region.activate(id, 1).unwrap();
        assert!(region.receive(key, links(id, vec![1])).unwrap().changed);
        let _ = interests
            .receive(&mut region, Port::Peer(key), interest(id))
            .unwrap();
        sessions.insert(key, association(Role::Client));
    }
    let _ = declarations
        .publish(
            &mut region,
            &interests,
            P,
            "a".into(),
            "camera".into(),
            Profile::Av1,
        )
        .unwrap();
    let mut demands = Demands::default();
    let request = |selection| Demand {
        selection,
        declaration_id: 1,
        primary_ssrc: 0x80000002,
        rtx_ssrc: 0,
    };
    let a = region.session(2).unwrap();
    let b = region.session(3).unwrap();
    let path = Admission::default();
    demands.share_path(a.peer(), path.clone());
    demands.share_path(b.peer(), path);
    let mut before_b = 0;
    for (key, mask) in [(a, 1), (b, 2)] {
        if key == b {
            before_b = demands.installations.current();
        }
        demands
            .receive(
                &declarations,
                key,
                sessions.get_mut(&key).unwrap(),
                request(mask),
            )
            .unwrap();
    }
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, false)),
        Change::Publisher(P, 3)
    );
    let packet = Original {
        position: 1_u32.into(),
        profile: Profile::Av1,
        marker: true,
        timestamp: 123,
        dd: Dependencies::new(3, &[0xc0, 0, 42, 0x22, 0x60]).unwrap(),
        payload: b"fragment",
    };
    let mut context = forwarding::Context::new(P);
    let mut queued = Vec::new();
    context
        .local(&declarations, &demands, packet, Budget::MAX)
        .unwrap()
        .visit(|target, _, _| {
            let forwarding::Destination::Peer(work) = target else {
                panic!("unexpected output")
            };
            queued.push(work);
        });
    assert_eq!(queued.len(), 1);
    let held = queued.pop().unwrap();
    assert_eq!(held.key(), a);
    demands
        .receive(&declarations, a, sessions.get_mut(&a).unwrap(), request(2))
        .unwrap();
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, false)),
        Change::Publisher(P, 2)
    );
    assert!(
        held.protect(&declarations, &demands, &mut sessions)
            .unwrap()
            .is_none()
    );
    for (key, mask) in [(a, 1), (b, 4)] {
        demands
            .receive(
                &declarations,
                key,
                sessions.get_mut(&key).unwrap(),
                request(mask),
            )
            .unwrap();
    }
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, false)),
        Change::Publisher(P, 5)
    );
    assert!(
        context
            .local(&declarations, &demands, packet, Budget::MAX)
            .is_none()
    );
    let mut sent = Vec::new();
    let next = Original {
        position: 2_u32.into(),
        ..packet
    };
    context
        .local(&declarations, &demands, next, Budget::MAX)
        .unwrap()
        .visit(|target, _, _| {
            let forwarding::Destination::Peer(work) = target else {
                panic!("unexpected output")
            };
            sent.push(work.key());
            assert!(
                work.protect(&declarations, &demands, &mut sessions)
                    .unwrap()
                    .is_some()
            );
        });
    assert_eq!(sent, [a, b]);
    // Selection changes preserved A's mapping. B was not installed at offer.
    let queued = Original {
        position: 3_u32.into(),
        ..packet
    };
    sent.clear();
    context
        .local(&declarations, &demands, queued, Budget::MAX)
        .unwrap()
        .visit_at(before_b, |target, _, _| {
            let forwarding::Destination::Peer(work) = target else {
                panic!("unexpected output")
            };
            sent.push(work.key());
        });
    assert_eq!(sent, [a]);
    assert!(
        context
            .local(&declarations, &demands, queued, Budget::MAX)
            .is_none()
    );
    let primary = demands
        .child(P, Port::Peer(a))
        .unwrap()
        .binding
        .unwrap()
        .primary;
    assert_eq!(
        demands.restrict(a, primary, std::time::Duration::ZERO),
        Some(P)
    );
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, false)),
        Change::Publisher(P, 4)
    );
    assert!(demands.child(P, Port::Peer(a)).is_none());
    assert_eq!(demands.child(P, Port::Peer(b)).unwrap().selection, 4);
    let replace = Demand {
        primary_ssrc: 0x80000003,
        ..request(2)
    };
    demands
        .receive(&declarations, b, sessions.get_mut(&b).unwrap(), replace)
        .unwrap();
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, false)),
        Change::Publisher(P, 0)
    );
    assert!(demands.child(P, Port::Peer(b)).is_none());
    demands
        .receive(
            &declarations,
            a,
            sessions.get_mut(&a).unwrap(),
            Demand {
                declaration_id: 1,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(demands.requalify(a.peer()));
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, false)),
        Change::Publisher(P, 2)
    );
    assert_eq!(
        demands
            .child(P, Port::Peer(b))
            .unwrap()
            .binding
            .unwrap()
            .primary,
        replace.primary_ssrc
    );
}

#[test]
fn local_and_gateway_contributions_reach_publisher_without_media_bindings() {
    use crate::cluster::fabric::topology::Attachment;
    let pair = Attachment {
        local: 1,
        remote: 2,
        boundary: NonZeroU64::MIN,
    };
    let mut region =
        Region::new(Roster::new(&[1], &[], &[pair]).unwrap(), 1, NonZeroU64::MIN).unwrap();
    assert!(region.attachments(vec![2]).unwrap().changed);
    let mut interests = Interests::new(NonZeroUsize::new(2).unwrap());
    let _ = interests
        .acquire(&mut region, NonZeroU64::MIN, selector())
        .unwrap();
    let _ = interests
        .receive(&mut region, Port::Handoff(2), interest(2))
        .unwrap();
    let mut declarations = Declarations::new(NonZeroUsize::MIN);
    let _ = declarations
        .publish(
            &mut region,
            &interests,
            P,
            "a".into(),
            "mic".into(),
            Profile::Opus,
        )
        .unwrap();
    let mut demands = Demands::default();
    let mut sessions = BTreeMap::<SessionKey, Association>::new();
    demands.handoff(&declarations, 2, 1, 4).unwrap();
    assert_eq!(
        single(demands.reconcile(&declarations, [(P, 1)], &mut sessions, true)),
        Change::Publisher(P, 5)
    );
    assert!(
        demands
            .child(P, Port::Handoff(2))
            .unwrap()
            .binding
            .is_none()
    );
    assert!(region.attachments(vec![]).unwrap().changed);
    let _ = interests.reconcile(&mut region);
    let _ = declarations.reconcile(&mut region, &interests).unwrap();
    assert_eq!(
        single(demands.reconcile(&declarations, [(P, 1)], &mut sessions, true)),
        Change::Publisher(P, 1)
    );
    assert_eq!(
        single(demands.reconcile(&declarations, [], &mut sessions, true)),
        Change::Publisher(P, 0)
    );
    unchanged(demands.reconcile(&declarations, [], &mut sessions, true));
}
