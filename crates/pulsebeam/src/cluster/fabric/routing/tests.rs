use super::super::edge::{Change, Match, Target};
use super::super::{declaration::Source, topology::Roster};
use super::*;
use pulsebeam_core::fabric::selector::Selector;
const TARGET: Target = Target {
    connection: pulsebeam_core::identity::ConnectionId::from_bytes(
        0x019a01bd1e2770008000000000000001_u128.to_be_bytes(),
    ),
    receiver: Some(VIEWER.get()),
};
fn subscribe(selector: Selector) -> Input<'static> {
    Input::Acquire(VIEWER, Grant::subscribe(selector, TARGET, 1, |_| true))
}
use pulsebeam_core::fabric::canonical::Budget;
use pulsebeam_runtime::rand::{RngCore, seeded_rng};
use pulsebeam_transport::dtls_srtp::wan::{Limits, fabric::Role};
use std::collections::VecDeque;

const P: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes());
const A: u64 = 1;
const B: u64 = 2;
const C: u64 = 3;
const D: u64 = 4;
const E: u64 = 5;
const R: u64 = 6;
const EDGES: [(u64, u64); 10] = [
    (A, B),
    (B, C),
    (C, D),
    (D, E),
    (E, A),
    (A, R),
    (B, R),
    (C, R),
    (D, R),
    (E, R),
];
const VIEWER: NonZeroU64 = NonZeroU64::MAX;

#[test]
fn idle_registration_rejects_pre_join_originals_without_creating_demand() {
    use pulsebeam_core::fabric::canonical::{Dependencies, Original};
    let mut router = Routing::new(
        Region::new(Roster::new(&[R], &[], &[]).unwrap(), R, NonZeroU64::MIN).unwrap(),
        NonZeroUsize::MIN,
        NonZeroUsize::MIN,
        Budget::MAX,
        false,
        Transit::new(vec!["a".into()]).unwrap(),
    );
    assert!(router.declarations().publisher(P).is_none());
    let publish = |router: &mut Routing| {
        let _ = router
            .submit(Input::Publish {
                id: P,
                namespace: "a".into(),
                key: "camera".into(),
                profile: Profile::Av1,
            })
            .unwrap();
        router.declarations().publisher(P).unwrap()
    };
    let publisher = publish(&mut router);
    let offer = |router: &mut Routing, publisher: &_, n: u32, profile| {
        let mut copies = 0;
        let packet = Original {
            position: n.into(),
            profile,
            marker: true,
            timestamp: n,
            dd: Dependencies::NONE,
            payload: b"packet",
        };
        assert!(
            router
                .originate(publisher, packet, |_, _| copies += 1)
                .unwrap()
                .0
                .is_empty()
        );
        copies
    };
    assert!(router.admission.is_empty());
    let selector = Selector::new("a".into(), "camera".into(), None).unwrap();
    for n in [1, 4] {
        assert!(router.demands().upstream(P).is_none());
        assert_eq!(offer(&mut router, &publisher, n, Profile::Av1), 0);
        assert_eq!(offer(&mut router, &publisher, n + 1, Profile::Opus), 0);
        let _ = router.submit(subscribe(selector.clone())).unwrap();
        assert_eq!(offer(&mut router, &publisher, n, Profile::Av1), 0);
        assert_eq!(offer(&mut router, &publisher, n + 1, Profile::Av1), 1);
        assert_eq!(offer(&mut router, &publisher, n + 2, Profile::Av1), 1);
        let _ = router.submit(Input::Release(VIEWER)).unwrap();
    }
    let _ = router.submit(Input::Unpublish(publisher.clone())).unwrap();
    assert!(!publisher.is_live());
    assert!(router.admission.is_empty());
    let replacement = publish(&mut router);
    let _ = router.submit(subscribe(selector)).unwrap();
    let mut sibling = Routing::isolated(vec!["a".into()], 1, 1);
    let other = publish(&mut sibling);
    assert!(other.is_live());
    assert_eq!(offer(&mut router, &other, 7, Profile::Av1), 0);
    let _ = router.submit(Input::Unpublish(other.clone())).unwrap();
    assert!(other.is_live());
    drop(sibling);
    assert!(!other.is_live());
    let _ = router.submit(Input::Unpublish(publisher.clone())).unwrap();
    assert!(replacement.is_live());
    assert_eq!(offer(&mut router, &publisher, 7, Profile::Av1), 0);
    assert_eq!(offer(&mut router, &replacement, 7, Profile::Av1), 1);
}

fn association(local: u64, peer: u64) -> Association {
    let role = if local < peer {
        Role::Client
    } else {
        Role::Server
    };
    Association::new(
        &[1; 56],
        role,
        "127.0.0.1:5000".parse().unwrap(),
        Limits {
            packet_budget: Budget::MAX,
            active_bindings: 2,
            epoch_bindings: 64,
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

// RFC Appendix B, six-router circular Demand regression. Hold independent
// ordered directions, including records generated while draining a path.
struct Ring {
    nodes: BTreeMap<u64, Routing>,
    queues: BTreeMap<(u64, u64), VecDeque<Input<'static>>>,
    viewers: BTreeMap<u64, Match>,
    publisher: u32,
}

impl Ring {
    fn connected(
        edges: &[(u64, u64)],
        roster: impl Fn(u64) -> Roster,
        cost: impl Fn(u64, u64) -> u16,
    ) -> Self {
        let nodes = (A..=R)
            .map(|id| {
                let roster = roster(id);
                let region = Region::new(roster, id, NonZeroU64::MIN).unwrap();
                (
                    id,
                    Routing::new(
                        region,
                        NonZeroUsize::new(32).unwrap(),
                        NonZeroUsize::new(8).unwrap(),
                        Budget::MAX,
                        false,
                        Transit::new(vec!["a".into()]).unwrap(),
                    ),
                )
            })
            .collect();
        let mut ring = Self {
            nodes,
            queues: BTreeMap::new(),
            viewers: BTreeMap::new(),
            publisher: 0,
        };
        let mut pending = Vec::new();
        for &(x, y) in edges {
            for (from, to) in [(x, y), (y, x)] {
                let cost = cost(from, to);
                let router = ring.nodes.get_mut(&from).unwrap();
                let (_, initial) = router.attach(to, cost, association(from, to)).unwrap();
                let updates = router.replay(initial).unwrap();
                pending.push((from, updates));
            }
        }
        for (from, updates) in pending {
            ring.enqueue(from, updates);
        }
        ring.drain(0);
        ring
    }
    fn new() -> Self {
        let mut ring = Self::connected(
            &EDGES,
            |_| Roster::new(&[A, B, C, D, E, R], &EDGES, &[]).unwrap(),
            |from, to| if from == R && to != A { 100 } else { 1 },
        );
        for id in A..=E {
            let selector = Selector::new("a".into(), "camera".into(), None).unwrap();
            ring.apply(
                id,
                Input::Acquire(NonZeroU64::MIN, Grant::observe(selector.clone(), |_| true)),
            );
            ring.apply(id, subscribe(selector));
        }
        ring.drain(0);
        ring.apply(
            R,
            Input::Publish {
                id: P,
                namespace: "a".into(),
                key: "camera".into(),
                profile: Profile::Av1,
            },
        );
        ring.drain(0);
        ring.check([R, A, B, E, A], [1; 6], true);
        ring
    }
    fn enqueue(&mut self, from: u64, updates: Updates) {
        for output in updates.0 {
            match output {
                Output::Record(key, body) => {
                    let to = key.peer();
                    let incoming = self.nodes[&to].region().session(from).unwrap();
                    self.queues
                        .entry((from, to))
                        .or_default()
                        .push_back(Input::Record(incoming, body));
                }
                Output::Handoff(to, record) => {
                    let incoming = self.nodes[&to].handoff(from).unwrap();
                    self.queues
                        .entry((from, to))
                        .or_default()
                        .push_back(Input::Handoff(incoming, record));
                }
                Output::Local(Change::Available(ticket)) if ticket.handle == VIEWER => {
                    self.viewers.insert(from, ticket);
                }
                Output::Local(Change::Incomplete(_)) => panic!("unexpected capacity refusal"),
                Output::Local(_) => {}
                Output::Publisher(P, mask) => {
                    assert_eq!(from, R);
                    self.publisher = mask;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    fn apply(&mut self, id: u64, input: Input<'_>) {
        let updates = self.nodes.get_mut(&id).unwrap().apply(input).unwrap();
        self.enqueue(id, updates);
    }
    fn deliver(&mut self, from: u64, to: u64) {
        let queue = self.queues.get_mut(&(from, to)).unwrap();
        let record = queue.pop_front().unwrap();
        if queue.is_empty() {
            self.queues.remove(&(from, to));
        }
        self.apply(to, record);
    }
    fn path(&mut self, path: &[u64]) {
        for (&from, &to) in path.iter().zip(path.iter().skip(1)) {
            while self.queues.contains_key(&(from, to)) {
                self.deliver(from, to);
            }
        }
    }
    fn drain(&mut self, seed: u64) -> usize {
        let mut rng = seeded_rng(seed);
        let mut count = 0_usize;
        while !self.queues.is_empty() {
            let index = usize::try_from(rng.next_u32())
                .unwrap()
                .checked_rem(self.queues.len())
                .unwrap();
            let &(from, to) = self.queues.keys().nth(index).unwrap();
            self.deliver(from, to);
            count = count.strict_add(1);
            assert!(count < 4096, "undrained FIFO seed {seed}");
        }
        count
    }
    fn churn(&mut self) {
        self.apply(A, Input::Costs(&[(R, 30)]));
        self.path(&[A, E, D, C]);
        self.apply(A, Input::Costs(&[(R, 1)]));
        self.apply(R, Input::Costs(&[(B, 10)]));
        self.path(&[R, C, D, C]);
        self.apply(R, Input::Costs(&[(B, 100), (C, 10)]));
        self.path(&[R, D, E, D]);
        self.apply(R, Input::Costs(&[(C, 100), (D, 20)]));
        self.path(&[R, E, A]);
        self.apply(E, Input::Costs(&[(R, 100)]));
        self.apply(R, Input::Costs(&[(A, 30), (E, 10)]));
        self.path(&[R, E]);
        self.path(&[R, A, E]);
    }
    fn check(&mut self, parents: [u64; 5], expected: [u32; 6], present: bool) {
        assert!(self.queues.is_empty());
        assert_eq!(self.publisher, expected[0]);
        let parent_of = |id: u64| parents[usize::try_from(id.strict_sub(A)).unwrap()];
        for (id, mask) in [R, A, B, C, D, E].into_iter().zip(expected) {
            let node = &self.nodes[&id];
            assert_eq!(node.declarations().supply(P).is_some(), present);
            assert_eq!(
                node.demands().upstream(P).map_or(0, |(_, r)| r.selection),
                mask,
                "router {id}"
            );
            if id != R && present {
                let parent = parent_of(id);
                let incoming = node.region().session(parent).unwrap();
                let source = Source::Remote(Port::Peer(incoming));
                let supply = node.declarations().supply(P).unwrap();
                assert_eq!(supply.source, source);
                assert!(supply.local_match);
                let upstream = &self.nodes[&parent];
                let port = Port::Peer(upstream.region().session(id).unwrap());
                assert_eq!(
                    upstream.declarations().exported(port, P),
                    Some(&supply.record)
                );
                if mask != 0 {
                    let (selected, request) = node.demands().upstream(P).unwrap();
                    assert_eq!(selected, source);
                    assert_eq!(request.declaration_id, supply.record.declaration_id);
                    let output = upstream.demands().child(P, port).unwrap();
                    assert_eq!(
                        (output.declaration_id, output.selection),
                        (request.declaration_id, mask)
                    );
                    assert_eq!(
                        request.binding.unwrap().primary,
                        output.binding.unwrap().primary
                    );
                }
            }
            for &peer in &node.region().local().neighbor {
                let port = Port::Peer(node.region().session(peer).unwrap());
                let is_child = peer != R && parent_of(peer) == id;
                assert_eq!(
                    node.declarations().exported(port, P).is_some(),
                    present && is_child
                );
                assert_eq!(
                    node.demands().child(P, port).is_some(),
                    is_child && expected[usize::try_from(peer).unwrap()] != 0
                );
            }
        }
        for id in A..=E {
            let region = &mut self.nodes.get_mut(&id).unwrap().region;
            assert_eq!(region.tree(R).unwrap().parent(id), Some(parent_of(id)));
        }
    }
}

impl Ring {
    async fn sender_report(&mut self, from: u64, to: u64) -> Updates {
        let key = self.nodes[&from].region.session(to).unwrap();
        let remote = self.nodes[&to].region.session(from).unwrap();
        // Past the maximum randomized trr-int but still an active sender.
        pulsebeam_runtime::time::advance(std::time::Duration::from_millis(1500)).await;
        for _ in 0..3 {
            let at = self.nodes[&from].sessions[&key]
                .control_deadline(Instant::now().into_std())
                .unwrap();
            pulsebeam_runtime::time::advance(
                at.saturating_duration_since(Instant::now().into_std()),
            )
            .await;
            let Some((addr, wire)) = self
                .nodes
                .get_mut(&from)
                .unwrap()
                .poll_control(key, 0)
                .unwrap()
            else {
                continue;
            };
            let (control, updates) = self
                .nodes
                .get_mut(&to)
                .unwrap()
                .open_control(remote, addr, &wire.bytes)
                .unwrap();
            if control.bytes.get(1) == Some(&200) {
                return updates;
            }
            assert!(updates.0.is_empty());
        }
        panic!("missing sender report")
    }
    fn output(&self, id: u64) -> edge::OutputCutoff {
        let edge = self.nodes[&id].edge();
        edge.cutoff(edge.active(TARGET, self.viewers[&id]).unwrap())
            .unwrap()
    }
    fn picture(&mut self, id: u64, need: Need) {
        let cutoff = self.output(id);
        self.apply(id, Input::Picture(&cutoff, need));
    }
    fn pending(&self, from: u64, need: Need) -> bool {
        let node = &self.nodes[&from];
        let (Source::Remote(Port::Peer(key)), request) = node.demands.upstream(P).unwrap() else {
            panic!()
        };
        node.sessions[&key].picture_pending(pulsebeam_transport::dtls_srtp::wan::fabric::Picture {
            primary: request.binding.unwrap().primary,
            need,
        })
    }
    async fn forward_picture(&mut self, from: u64, to: u64, need: Need) -> Updates {
        assert!(self.pending(from, need));
        let key = self.nodes[&from].region.session(to).unwrap();
        let incoming = self.nodes[&to].region.session(from).unwrap();
        for _ in 0..12 {
            let at = self.nodes[&from].sessions[&key]
                .control_deadline(Instant::now().into_std())
                .unwrap();
            pulsebeam_runtime::time::advance(
                at.saturating_duration_since(Instant::now().into_std()),
            )
            .await;
            let Some((addr, wire)) = self
                .nodes
                .get_mut(&from)
                .unwrap()
                .poll_control(key, 0)
                .unwrap()
            else {
                continue;
            };
            let (report, updates) = self
                .nodes
                .get_mut(&to)
                .unwrap()
                .open_control(incoming, addr, &wire.bytes)
                .unwrap();
            if !report.pictures.is_empty() {
                assert_eq!(report.pictures.len(), 1);
                assert_eq!(report.pictures[0].need, need);
                assert!(!self.pending(from, need));
                return updates;
            }
            assert!(updates.0.is_empty());
        }
        panic!("scheduled request did not reach next hop");
    }
}

#[test]
fn refused_import_never_contributes_to_ordered_demand() {
    let mut ring = Ring::new();
    let router = ring.nodes.get_mut(&D).unwrap();
    for existing in [true, false] {
        if !existing {
            let _ = router.apply(Input::Release(VIEWER)).unwrap();
        }
        let snapshot = |r: &Routing| {
            r.demands.upstream(P).map(|(source, r)| {
                (
                    source,
                    r.selection,
                    r.binding.map(|b| (b.primary, b.repair)),
                )
            })
        };
        let before = snapshot(router);
        assert_eq!(before.is_some(), existing);
        let grant = Grant::subscribe(
            Selector::new("a".into(), "camera".into(), Some(P)).unwrap(),
            Target {
                receiver: Some(7),
                ..TARGET
            },
            2,
            |_| true,
        )
        .with_import(
            edge::Publication {
                id: P,
                origin: R,
                namespace: "a".into(),
                key: "camera".into(),
                profile: Profile::Av1,
            },
            Some,
            |_, _| false,
        )
        .unwrap();
        let updates = router
            .apply(Input::Acquire(NonZeroU64::new(2).unwrap(), grant))
            .unwrap();
        assert!(
            !updates
                .0
                .iter()
                .any(|event| matches!(event, Output::Record(_, Body::Demand(_)))),
            "{updates:?}"
        );
        assert!(
            updates
                .0
                .iter()
                .any(|event| matches!(event, Output::Refused(handle) if handle.get()==2))
        );
        assert_eq!(before, snapshot(router));
        let _ = router
            .apply(Input::Release(NonZeroU64::new(2).unwrap()))
            .unwrap();
    }
}

#[test]
fn ordered_overflow_fences_only_the_refused_generation_and_preserves_withdrawal_space() {
    use std::num::NonZeroU16;
    let mut ring = Ring::new();
    let node = ring.nodes.get_mut(&A).unwrap();
    let blocked = node.region.session(B).unwrap();
    let sibling = node.region.session(E).unwrap();
    let parent = node.region.session(R).unwrap();
    let continuing = node
        .demands
        .child(P, Port::Peer(sibling))
        .unwrap()
        .binding
        .unwrap()
        .primary;
    let upstream = node.demands.upstream(P).unwrap().1.binding.unwrap().primary;
    let mut readers = BTreeMap::new();
    for &key in node.sessions.keys() {
        let limit = if key == blocked {
            NonZeroU16::MIN
        } else {
            NonZeroU16::new(32).unwrap()
        };
        let (writer, rx, closed) = ordered::Writer::new(limit);
        node.writers.insert(key, writer);
        readers.insert(key, (rx, closed));
    }
    let record = Body::Links(node.region.local().clone());
    let mut withdrawn = node
        .declarations
        .exported(Port::Peer(blocked), P)
        .unwrap()
        .clone();
    withdrawn.present = false;
    let withdrawal = Body::Declare(withdrawn);
    let updates = node
        .dispatch(Updates(vec![
            Output::Record(blocked, record.clone()),
            Output::Record(blocked, withdrawal.clone()),
        ]))
        .unwrap();
    assert!(updates.0.is_empty());
    let updates = node
        .dispatch(Updates(vec![Output::Record(blocked, record.clone())]))
        .unwrap();
    assert!(matches!(updates.0.as_slice(),[Output::Overflow(key)] if *key==blocked));
    let (mut rx, mut closed) = readers.remove(&blocked).unwrap();
    assert!(matches!(
        closed.try_recv(),
        Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert_eq!(rx.try_recv().unwrap(), record);
    assert_eq!(rx.try_recv().unwrap(), withdrawal);
    assert!(rx.try_recv().is_err());
    assert!(node.region.session(B).is_none());
    assert!(!node.sessions.contains_key(&blocked));
    assert!(node.demands.child(P, Port::Peer(blocked)).is_none());
    assert_eq!(
        node.demands
            .child(P, Port::Peer(sibling))
            .unwrap()
            .binding
            .unwrap()
            .primary,
        continuing
    );
    assert_eq!(
        node.demands.upstream(P).unwrap().1.binding.unwrap().primary,
        upstream
    );
    assert!(
        matches!(readers.get_mut(&parent).unwrap().0.try_recv(),Ok(Body::Links(l)) if !l.neighbor.contains(&B))
    );
    let (fresh, initial) = node.attach(B, 1, association(A, B)).unwrap();
    let replay = node.replay(initial).unwrap();
    assert_ne!(fresh, blocked);
    let (writer, mut reader, _closed) = ordered::Writer::new(NonZeroU16::new(32).unwrap());
    node.writers.insert(fresh, writer);
    assert!(
        node.dispatch(Updates(vec![Output::Record(blocked, record)]))
            .unwrap()
            .0
            .is_empty()
    );
    assert!(reader.try_recv().is_err());
    assert!(node.dispatch(replay).unwrap().0.is_empty());
    assert!(matches!(reader.try_recv(), Ok(Body::Links(_))));
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn silent_udp_stops_demand_without_losing_discovery_or_restarting_on_tls_replacement() {
    use pulsebeam_core::fabric::canonical::{Dependencies, Original};
    use pulsebeam_transport::dtls_srtp::wan::fabric::Trip;
    pulsebeam_runtime::time::pause();
    let edges = [(A, R)];
    let mut ring = Ring::connected(
        &edges,
        |_| Roster::new(&[A, B, C, D, E, R], &edges, &[]).unwrap(),
        |_, _| 1,
    );
    let selector = Selector::new("a".into(), "camera".into(), None).unwrap();
    ring.apply(
        A,
        Input::Acquire(NonZeroU64::MIN, Grant::observe(selector.clone(), |_| true)),
    );
    ring.apply(A, subscribe(selector.clone()));
    ring.apply(
        R,
        Input::Publish {
            id: P,
            namespace: "a".into(),
            key: "camera".into(),
            profile: Profile::Av1,
        },
    );
    ring.drain(1);
    let key = ring.nodes[&R].region.session(A).unwrap();
    let source = ring.nodes.get_mut(&R).unwrap();
    let mut delivered = Updates::default();
    let primary = source
        .demands
        .child(P, Port::Peer(key))
        .unwrap()
        .binding
        .unwrap()
        .primary;
    let publisher = source.declarations().publisher(P).unwrap();
    for n in 1u32..=4 {
        let packet = Original {
            position: n.into(),
            profile: Profile::Av1,
            marker: true,
            timestamp: n,
            dd: Dependencies::NONE,
            payload: b"video",
        };
        let updates = source
            .originate(&publisher, packet, |_, _| panic!())
            .unwrap();
        if n < 4 {
            assert!(updates.0.is_empty());
        } else {
            assert!(
                matches!(updates.0.as_slice(),[Output::Stopped(k,P,ssrc,Trip::Feedback),Output::Publisher(P,0)] if (*k,*ssrc)==(key,primary))
            );
            delivered.0.extend(updates.0.into_iter().skip(1));
        }
        pulsebeam_runtime::time::advance(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(source.region.session(A), Some(key));
    assert!(source.demands.child(P, Port::Peer(key)).is_none());
    assert!(source.demands.upstream(P).is_none());
    ring.enqueue(R, delivered);
    assert_eq!(ring.publisher, 0);
    assert!(ring.nodes[&A].declarations.supply(P).is_some());
    ring.apply(A, Input::Release(VIEWER));
    ring.drain(2);
    ring.apply(A, subscribe(selector));
    ring.drain(3);
    assert_eq!(ring.publisher, 0);
    let replacement = ring.nodes[&A]
        .demands
        .upstream(P)
        .unwrap()
        .1
        .binding
        .unwrap()
        .primary;
    assert_ne!(primary, replacement);
    for qualified in [false, true] {
        for (local, peer) in [(A, R), (R, A)] {
            let key = ring.nodes[&local].region.session(peer).unwrap();
            ring.apply(local, Input::Disconnected(key));
        }
        if qualified {
            assert!(ring.nodes[&R].demands.needs_requalification(A));
            assert!(!ring.nodes.get_mut(&R).unwrap().requalify(A));
            pulsebeam_runtime::time::advance(std::time::Duration::from_millis(400)).await;
            assert!(ring.nodes.get_mut(&R).unwrap().requalify(A));
            assert!(!ring.nodes[&R].demands.needs_requalification(A));
        }
        let mut pending = Vec::new();
        for (local, peer) in [(A, R), (R, A)] {
            let node = ring.nodes.get_mut(&local).unwrap();
            let (_, initial) = node.attach(peer, 1, association(local, peer)).unwrap();
            pending.push((local, node.replay(initial).unwrap()));
        }
        for (local, updates) in pending {
            ring.enqueue(local, updates);
        }
        ring.drain(4);
        assert_eq!(ring.publisher, u32::from(qualified));
        assert!(ring.nodes[&A].declarations.supply(P).is_some());
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn stalled_sender_reports_replace_one_receive_binding_and_preserve_admission() {
    use super::super::demand::forwarding::Context;
    use pulsebeam_core::fabric::canonical::{Dependencies, Original};
    pulsebeam_runtime::time::pause();
    let mut ring = Ring::new();
    let parent = ring.nodes[&A].region.session(R).unwrap();
    let child = ring.nodes[&R].region.session(A).unwrap();
    let binding = |ring: &Ring, id| {
        ring.nodes[&id]
            .demands
            .upstream(P)
            .unwrap()
            .1
            .binding
            .unwrap()
    };
    let before = binding(&ring, A);
    let branch = binding(&ring, B);
    ring.apply(A, Input::Release(VIEWER));
    let grant = Grant::subscribe(
        Selector::new("a".into(), "camera".into(), Some(P)).unwrap(),
        TARGET,
        3,
        |_| true,
    )
    .with_import(
        edge::Publication {
            id: P,
            origin: R,
            namespace: "a".into(),
            key: "camera".into(),
            profile: Profile::Av1,
        },
        Some,
        |_, _| true,
    )
    .unwrap();
    ring.apply(A, Input::Acquire(VIEWER, grant));
    ring.output(A).project(std::num::NonZeroU32::MIN);
    ring.apply(A, Input::Reauthorize);
    ring.drain(0);
    assert_eq!(before.primary, binding(&ring, A).primary);
    let queued = |ring: &Ring, id| {
        let edge = ring.nodes[&id].edge();
        let delivery = edge.active(TARGET, ring.viewers[&id]).unwrap();
        (delivery, edge.cutoff(delivery).unwrap())
    };
    let (held, retired) = queued(&ring, A);
    let (continuing, installed) = queued(&ring, B);
    let send = |ring: &mut Ring, primary| {
        let session = ring
            .nodes
            .get_mut(&R)
            .unwrap()
            .sessions
            .get_mut(&child)
            .unwrap();
        let packet = Original {
            profile: Profile::Av1,
            position: 42u32.into(),
            marker: true,
            timestamp: 900,
            dd: Dependencies::NONE,
            payload: b"video",
        };
        let wire = session
            .seal_primary(Instant::now().into_std(), primary, packet)
            .unwrap();
        (session.peer(), wire)
    };
    let mut context = Context::new(P);
    let (addr, first) = send(&mut ring, before.primary);
    let relay = ring.nodes.get_mut(&A).unwrap();
    let arrival = relay.open(parent, addr, &first.bytes).unwrap();
    assert!(
        context
            .network(&relay.declarations, &relay.demands, &arrival, Budget::MAX)
            .is_some()
    );
    assert!(ring.sender_report(R, A).await.0.is_empty());
    for _ in 0..32767 {
        send(&mut ring, before.primary);
    }
    let (_, late) = send(&mut ring, before.primary);
    let updates = ring.sender_report(R, A).await;
    let after = binding(&ring, A);
    assert_ne!(after.primary, before.primary);
    assert_eq!(branch.primary, binding(&ring, B).primary);
    assert!(!retired.is_live());
    assert!(!ring.nodes[&A].edge().current(held));
    let (_, replacement) = queued(&ring, A);
    assert_eq!(replacement.demand(), Some(1));
    assert_eq!(replacement.target(), retired.target());
    assert!(installed.is_live());
    assert!(ring.nodes[&B].edge().current(continuing));
    assert!(matches!(updates.0.as_slice(),[
            Output::Local(Change::Uninstall(old)),
            Output::Local(Change::Install(new)),
            Output::Record(key,Body::Demand(d))
        ] if *old == held && ring.nodes[&A].edge().current(*new) && new.target == old.target && new.selected == old.selected
            && *key==parent && d.primary_ssrc==after.primary && d.selection==1));
    ring.enqueue(A, updates);
    ring.drain(0);
    // A new receive binding inherits the selected mask, not a narrower grant.
    retired.project(std::num::NonZeroU32::new(2).unwrap());
    ring.apply(A, Input::Reauthorize);
    assert_eq!(replacement.demand(), Some(1));
    replacement.project(std::num::NonZeroU32::new(2).unwrap());
    ring.apply(A, Input::Reauthorize);
    ring.drain(0);
    assert!(replacement.is_live());
    assert_eq!(replacement.demand(), Some(2));
    assert_eq!(after.primary, binding(&ring, A).primary);
    ring.apply(A, Input::Picture(&retired, Need::Loss));
    assert!(!ring.pending(A, Need::Loss));
    ring.apply(A, Input::Picture(&installed, Need::Loss));
    assert!(!ring.pending(A, Need::Loss), "another router's live output");
    ring.apply(A, Input::Picture(&replacement, Need::Loss));
    assert!(ring.pending(A, Need::Loss));
    let (_, again) = send(&mut ring, after.primary);
    let relay = ring.nodes.get_mut(&A).unwrap();
    assert!(relay.open(parent, addr, &late.bytes).is_none());
    let arrival = relay.open(parent, addr, &again.bytes).unwrap();
    assert!(
        context
            .network(&relay.declarations, &relay.demands, &arrival, Budget::MAX)
            .is_none()
    );
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn only_continuing_contributors_drive_one_upstream_picture_command() {
    pulsebeam_runtime::time::pause();
    let mut ring = Ring::new();
    for id in [B, E] {
        ring.picture(id, Need::Refresh);
        assert!(
            ring.forward_picture(id, A, Need::Refresh)
                .await
                .0
                .is_empty()
        );
    }
    ring.picture(B, Need::Loss);
    assert!(ring.forward_picture(B, A, Need::Loss).await.0.is_empty());
    assert!(ring.pending(A, Need::Loss));
    ring.apply(C, Input::Release(VIEWER));
    ring.apply(B, Input::Release(VIEWER));
    ring.drain(0);
    assert!(!ring.pending(A, Need::Loss));
    assert!(ring.pending(A, Need::Refresh));
    ring.apply(E, Input::Select(ring.viewers[&E], 2));
    ring.drain(1);
    let updates = ring.forward_picture(A, R, Need::Refresh).await;
    let [Output::Picture(command)] = updates.0.as_slice() else {
        panic!("{updates:?}")
    };
    assert_eq!((command.publication(), command.need()), (P, Need::Refresh));
    assert_eq!(command.selection(), 3);
    ring.apply(
        R,
        subscribe(Selector::new("a".into(), "camera".into(), Some(P)).unwrap()),
    );
    // A second contributor at the publisher must share the existing command.
    ring.picture(R, Need::Refresh);
    ring.picture(A, Need::Refresh);
    assert!(!ring.pending(A, Need::Refresh));
    ring.picture(A, Need::Loss);
    assert!(ring.pending(A, Need::Loss));
    let before = ring.output(A);
    ring.apply(A, Input::Select(ring.viewers[&A], 2));
    assert!(ring.pending(A, Need::Loss));
    let current = ring.output(A);
    ring.apply(A, Input::Release(VIEWER));
    ring.apply(A, Input::Picture(&before, Need::Loss));
    ring.apply(A, Input::Picture(&current, Need::Loss));
    assert!(!ring.pending(A, Need::Loss));
    pulsebeam_runtime::time::advance(std::time::Duration::from_secs(2)).await;
    assert!(!ring.pending(A, Need::Refresh));
    ring.drain(2);
    assert!(command.is_live());
    ring.apply(E, Input::Release(VIEWER));
    ring.drain(3);
    assert_eq!(command.selection(), 1); // D still uses the same A-R binding.
    ring.apply(D, Input::Release(VIEWER));
    ring.drain(4);
    assert!(command.is_live());
    ring.apply(R, Input::Select(ring.viewers[&R], 2));
    assert_eq!(command.selection(), 2);
    ring.apply(R, Input::Select(ring.viewers[&R], 4));
    let current = ring.output(R);
    let updates = ring
        .nodes
        .get_mut(&R)
        .unwrap()
        .submit(Input::Picture(&current, Need::Refresh))
        .unwrap();
    let [Output::Picture(fresh)] = updates.0.as_slice() else {
        panic!("{updates:?}");
    };
    // The original suppression interval elapsed before the new request.
    assert_eq!(fresh.additional(), None);
    assert!(!command.is_live());
    ring.apply(R, Input::Select(ring.viewers[&R], 6));
    let current = ring.output(R);
    let updates = ring
        .nodes
        .get_mut(&R)
        .unwrap()
        .submit(Input::Picture(&current, Need::Refresh))
        .unwrap();
    let [Output::Picture(extra)] = updates.0.as_slice() else {
        panic!("{updates:?}");
    };
    assert_eq!(extra.additional(), Some(2));
    assert_eq!(extra.selection(), 2);
    ring.apply(R, Input::Select(ring.viewers[&R], 4));
    assert!(!extra.is_live());
    assert!(fresh.is_live());
    ring.apply(R, Input::Release(VIEWER));
    assert!(!fresh.is_live());
    assert!(!command.is_live());
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn paired_gateway_drain_changes_one_crossing_and_fences_pre_drain_selections() {
    pulsebeam_runtime::time::pause();
    use topology::Attachment;
    let pair = |local, remote| Attachment {
        local,
        remote,
        boundary: NonZeroU64::MIN,
    };
    let north = [(A, B), (A, C)];
    let south = [(R, D), (R, E)];
    let mut network = Ring::connected(
        &[north, south].concat(),
        |id| {
            if id <= C {
                Roster::new(&[A, B, C], &north, &[pair(B, D), pair(C, E)])
            } else {
                Roster::new(&[D, E, R], &south, &[pair(D, B), pair(E, C)])
            }
            .unwrap()
        },
        |from, to| if (from, to) == (R, E) { 2 } else { 1 },
    );
    for (local, remote) in [(B, D), (D, B), (C, E), (E, C)] {
        network.apply(local, Input::Attachments(vec![remote]));
    }
    network.drain(0);
    let backbone = network.nodes[&D].region().session(R).unwrap();
    let selector = Selector::new("a".into(), "camera".into(), None).unwrap();
    network.apply(A, subscribe(selector));
    network.drain(1);
    network.apply(
        R,
        Input::Publish {
            id: P,
            namespace: "a".into(),
            key: "camera".into(),
            profile: Profile::Av1,
        },
    );
    network.drain(2);
    let check = |network: &Ring, active, mask| {
        assert_eq!(network.publisher, mask);
        for (local, remote) in [(D, B), (E, C)] {
            let source = &network.nodes[&local];
            let destination = &network.nodes[&remote];
            let handoff = Port::Handoff(remote);
            assert_eq!(
                source.declarations().exported(handoff, P).is_some(),
                active == local
            );
            assert_eq!(
                source.demands().child(P, handoff).map(|r| r.selection),
                (active == local).then_some(mask)
            );
            if local == active {
                let (from, request) = destination.demands().upstream(P).unwrap();
                assert_eq!(from, Source::Remote(Port::Handoff(local)));
                assert!(request.binding.is_none());
                assert_eq!(request.selection, mask);
            }
        }
        assert_eq!(network.nodes[&D].region().session(R), Some(backbone));
        assert_eq!(network.nodes[&A].declarations().available().count(), 1);
    };
    check(&network, D, 1);
    network.picture(A, Need::Loss);
    let updates = network.forward_picture(A, B, Need::Loss).await;
    network.enqueue(B, updates);
    network.path(&[B, D]);
    let delivered = network.forward_picture(D, R, Need::Loss).await;
    assert!(matches!(
        delivered.0.as_slice(),
        [Output::Picture(command)] if command.publication() == P && command.need() == Need::Loss && command.is_live()
    ));
    network.picture(A, Need::Refresh);
    let updates = network.forward_picture(A, B, Need::Refresh).await;
    network.enqueue(B, updates);
    network.path(&[B, D]);
    assert!(network.pending(D, Need::Refresh));
    let old = network.nodes[&D].handoff(B).unwrap();
    let old_media = network.nodes[&B].handoff(D).unwrap();
    let serial = network.nodes[&B]
        .demands()
        .upstream(P)
        .unwrap()
        .1
        .declaration_id;
    let before = network.nodes[&A]
        .demands()
        .upstream(P)
        .unwrap()
        .1
        .binding
        .unwrap();
    network.apply(A, Input::Select(network.viewers[&A], 4));
    network.path(&[A, B]);
    let delayed = network.queues.remove(&(B, D)).unwrap();
    assert_eq!(delayed.len(), 1);
    network.apply(B, Input::Attachments(vec![]));
    network.apply(D, Input::Attachments(vec![]));
    network.drain(3);
    check(&network, E, 4);
    assert!(!network.pending(E, Need::Refresh));
    assert!(!network.pending(A, Need::Refresh));
    network.apply(A, Input::Select(network.viewers[&A], 2));
    network.drain(4);
    check(&network, E, 2);
    network.apply(D, Input::Attachments(vec![B]));
    network.apply(B, Input::Attachments(vec![D]));
    network.drain(5);
    assert_ne!(network.nodes[&D].handoff(B), Some(old));
    check(&network, D, 2);
    let after = network.nodes[&A]
        .demands()
        .upstream(P)
        .unwrap()
        .1
        .binding
        .unwrap();
    assert_ne!(before.primary, after.primary);
    let packet = pulsebeam_core::fabric::canonical::Original {
        position: 7_u32.into(),
        profile: Profile::Av1,
        marker: true,
        timestamp: 42,
        dd: pulsebeam_core::fabric::canonical::Dependencies::NONE,
        payload: b"held",
    };
    network.apply(
        B,
        subscribe(Selector::new("a".into(), "camera".into(), None).unwrap()),
    );
    network.drain(6);
    let gateway = network.nodes.get_mut(&B).unwrap();
    let fresh = gateway.handoff(D).unwrap();
    let current = gateway.demands().upstream(P).unwrap().1.declaration_id;
    let mut delivered = 0;
    for (key, sequence, expected) in [
        (old_media, serial, 0),
        (old_media, current, 0),
        (fresh, current, 1),
        (fresh, current, 1),
    ] {
        let updates = gateway
            .import(P, key, sequence, packet, |recipient, actual| {
                assert!(matches!(recipient, Recipient::Local(_)));
                assert_eq!(actual, packet);
                delivered += 1;
            })
            .unwrap();
        assert!(updates.0.is_empty());
        assert_eq!(delivered, expected);
    }
    network.apply(B, Input::Release(VIEWER));
    network.drain(7);
    for input in delayed {
        network.apply(D, input);
    }
    assert!(network.queues.is_empty());
    check(&network, D, 2);
    network.apply(A, Input::Release(VIEWER));
    network.drain(6);
    assert_eq!(network.publisher, 0);
    for router in network.nodes.values() {
        assert!(router.demands().upstream(P).is_none());
        assert!(router.declarations().supply(P).is_none());
    }
}

#[test]
fn six_router_fifo_converges_after_all_viewers_leave_one_survives_or_origin_withdraws() {
    let mut max_drain = 0;
    for seed in 0..100 {
        for (keep_b, present) in [(false, true), (true, true), (true, false)] {
            let mut ring = Ring::new();
            ring.churn();
            for id in A..=E {
                if id != B || !keep_b {
                    ring.apply(id, Input::Release(VIEWER));
                }
            }
            if !present {
                let publisher = ring.nodes[&R].declarations().publisher(P).unwrap();
                ring.apply(R, Input::Unpublish(publisher));
            }
            max_drain = max_drain.max(ring.drain(seed));
            let expected = if keep_b && present {
                [1, 0, 1, 1, 1, 0]
            } else {
                [0; 6]
            };
            ring.check([E, C, D, R, D], expected, present);
        }
    }
    eprintln!("FIFO seeds 0..99, 300 final drains: max {max_drain} records");
}
