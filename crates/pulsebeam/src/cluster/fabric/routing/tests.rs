use super::super::{declaration::Source, topology::Roster};
use super::*;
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
    )
    .unwrap()
}

// RFC Appendix B, six-router circular Demand regression. Hold independent
// ordered directions, including records generated while draining a path.
struct Ring {
    nodes: BTreeMap<u64, Routing>,
    queues: BTreeMap<(u64, u64), VecDeque<Body>>,
    masks: [u32; 7],
    publisher: u32,
}

impl Ring {
    fn new() -> Self {
        let nodes = (A..=R)
            .map(|id| {
                let roster = Roster::new(&[A, B, C, D, E, R], &EDGES, &[]).unwrap();
                let region = Region::new(roster, id, NonZeroU64::MIN).unwrap();
                (
                    id,
                    Routing::new(
                        region,
                        NonZeroUsize::new(32).unwrap(),
                        NonZeroUsize::new(8).unwrap(),
                        Budget::MAX,
                        false,
                    ),
                )
            })
            .collect();
        let mut ring = Self {
            nodes,
            queues: BTreeMap::new(),
            masks: [0; 7],
            publisher: 0,
        };
        for (x, y) in EDGES {
            for (from, to) in [(x, y), (y, x)] {
                let cost = if from == R && to != A { 100 } else { 1 };
                let (_, updates) = ring
                    .nodes
                    .get_mut(&from)
                    .unwrap()
                    .activate(to, cost, association(from, to), |_| 0)
                    .unwrap();
                ring.enqueue(from, updates);
            }
        }
        ring.drain(0);
        for id in A..=E {
            let selector = Selector::new("a".into(), "camera".into(), None).unwrap();
            ring.apply(id, Input::Acquire(NonZeroU64::MIN, selector.clone()));
            ring.masks[usize::try_from(id).unwrap()] = 1;
            ring.apply(id, Input::Acquire(VIEWER, selector));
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
                Output::Record(key, body) => self
                    .queues
                    .entry((from, key.peer()))
                    .or_default()
                    .push_back(body),
                Output::Publisher(P, mask) => {
                    assert_eq!(from, R);
                    self.publisher = mask;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    fn apply(&mut self, id: u64, input: Input<'_>) {
        let mask = self.masks[usize::try_from(id).unwrap()];
        let updates = self
            .nodes
            .get_mut(&id)
            .unwrap()
            .apply(input, |_| mask)
            .unwrap();
        self.enqueue(id, updates);
    }
    fn deliver(&mut self, from: u64, to: u64) {
        let queue = self.queues.get_mut(&(from, to)).unwrap();
        let record = queue.pop_front().unwrap();
        if queue.is_empty() {
            self.queues.remove(&(from, to));
        }
        let key = self.nodes[&to].region().session(from).unwrap();
        self.apply(to, Input::Record(key, record));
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

#[test]
fn six_router_fifo_converges_after_all_viewers_leave_one_survives_or_origin_withdraws() {
    let mut max_drain = 0;
    for seed in 0..100 {
        for (keep_b, present) in [(false, true), (true, true), (true, false)] {
            let mut ring = Ring::new();
            ring.churn();
            for id in A..=E {
                if id != B || !keep_b {
                    ring.masks[usize::try_from(id).unwrap()] = 0;
                    ring.apply(id, Input::Release(VIEWER));
                }
            }
            if !present {
                ring.apply(R, Input::Unpublish(P));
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
