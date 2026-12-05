use std::cell::RefCell;

use pulsebeam_core::identity::NodeId;
use serde_json::json;

use super::*;

fn member() -> Member {
    Member {
        node: NodeId::new(),
        generation: NonZeroU64::MIN,
    }
}

fn slot(member: Member, role: &str) -> serde_json::Value {
    json!({"node": member.node, "generation": member.generation, "role": role})
}

#[derive(Default)]
struct Wires {
    routes: BTreeMap<Member, Member>,
    lanes: BTreeMap<Member, NonZeroU64>,
    sent: RefCell<Vec<(Link, Box<[u8]>)>>,
}

impl Wires {
    fn new(routes: &[(Member, Member)], lanes: &[Member]) -> Self {
        Self {
            routes: routes.iter().copied().collect(),
            lanes: lanes
                .iter()
                .map(|&peer| (peer, NonZeroU64::new(2).unwrap()))
                .collect(),
            ..Self::default()
        }
    }

    fn take(&self, expected: Member) -> Box<[u8]> {
        let mut sent = self.sent.borrow_mut();
        let (link, bytes) = sent.pop().expect("one forwarded frame");
        assert_eq!(link.member, expected);
        assert!(sent.is_empty(), "a request must not fork");
        bytes
    }
}

impl Links for Wires {
    fn first_local_hop(&self, destination: Member) -> Option<Member> {
        self.routes.get(&destination).copied()
    }

    fn link(&self, to: Member) -> Option<Link> {
        Some(Link {
            member: to,
            stream: *self.lanes.get(&to)?,
        })
    }

    fn send(&self, link: Link, bytes: Box<[u8]>, _expires: Instant) -> bool {
        self.sent.borrow_mut().push((link, bytes));
        true
    }
}

#[test]
fn inconsistent_local_routes_run_out_of_budget_without_forking() {
    let [a, b, c, target] = std::array::from_fn(|_| member());
    let tree: RegionTree = serde_json::from_value(json!({
        "regions": [{"name": "local", "parent": null, "members": [
            slot(a, "router"), slot(b, "router"), slot(c, "router"), slot(target, "edge"),
        ]}],
        "borders": [],
    }))
    .unwrap();
    let mut routes = [
        Router {
            local: a,
            tree: &tree,
            links: Wires::new(&[(target, b)], &[b, c]),
        },
        Router {
            local: b,
            tree: &tree,
            links: Wires::new(&[(target, c)], &[a, c]),
        },
        Router {
            local: c,
            tree: &tree,
            links: Wires::new(&[(target, a)], &[a, b]),
        },
    ];
    let now = Instant::now();
    let mut forwarding: [Forwarding; 3] = std::array::from_fn(|_| Forwarding::default());
    forwarding[0]
        .request(&routes[0], target, 0, b"query", now, ROUTED_READ_TTL)
        .unwrap();
    for (index, budget) in (1..=HOPS).rev().enumerate() {
        let from = index % routes.len();
        let to = (index + 1) % routes.len();
        let bytes = routes[from].links.take(routes[to].local);
        let Some(Frame::Request(_, request)) = Frame::decode(&bytes) else {
            panic!("expected a routed request");
        };
        assert_eq!(request.budget, budget);
        assert_eq!(request.target, target);
        assert!(request.border.is_none());
        let incoming = routes[to].links.link(routes[from].local).unwrap();
        assert!(
            forwarding[to]
                .receive(&routes[to], incoming, &bytes, now)
                .is_none()
        );
    }
    assert!(
        routes
            .iter()
            .all(|router| router.links.sent.borrow().is_empty())
    );

    // Only B learns the repaired last hop. A and C keep their old views.
    routes[1].links.routes.insert(target, target);
    routes[1].links.lanes.insert(target, NonZeroU64::MIN);
    let destination = Router {
        local: target,
        tree: &tree,
        links: Wires::new(&[], &[b]),
    };
    let start = &routes[0];
    let relay = &routes[1];
    assert!(!destination.can_transit());
    assert!(relay.can_transit());
    let retry = now.checked_add(ROUTED_READ_TTL).unwrap();
    forwarding[0]
        .request(start, target, 1, b"query", retry, ROUTED_READ_TTL)
        .unwrap();
    let bytes = start.links.take(b);
    let prior = Link {
        member: a,
        stream: NonZeroU64::MIN,
    };
    assert!(forwarding[1].receive(relay, prior, &bytes, retry).is_none());
    assert!(relay.links.sent.borrow().is_empty());
    let current = relay.links.link(a).unwrap();
    assert!(
        forwarding[1]
            .receive(relay, current, &bytes, retry)
            .is_none()
    );
    let bytes = relay.links.take(target);
    let mut forwarding = Forwarding::default();
    let arrival = forwarding.receive(
        &destination,
        destination.links.link(b).unwrap(),
        &bytes,
        retry,
    );
    let Some(Arrival::Request(_, payload)) = arrival else {
        panic!("the repaired next hop should reach the owner");
    };
    assert_eq!(payload, b"query");
}

#[test]
fn only_the_admitted_boot_can_complete_a_routed_flight() {
    let [local, replaced, other] = std::array::from_fn(|_| member());
    let mut tree: RegionTree = serde_json::from_value(json!({
        "regions": [{"name": "local", "parent": null, "members": [
            slot(local, "router"), slot(replaced, "edge"), slot(other, "edge"),
        ]}],
        "borders": [],
    }))
    .unwrap();
    tree.begin_boot_admission(local).unwrap();
    assert!(tree.admit_boot(replaced));
    assert!(tree.admit_boot(other));
    let now = Instant::now();
    let mut forwarding = Forwarding::default();
    let (links, [(stale, stale_reply), (live, live_reply)]) = {
        let router = Router {
            local,
            tree: &tree,
            links: Wires::new(&[(replaced, replaced), (other, other)], &[replaced, other]),
        };
        let replies = [replaced, other].map(|owner| {
            forwarding
                .request(&router, owner, 0, b"query", now, ROUTED_READ_TTL)
                .unwrap();
            let request = router.links.take(owner);
            let Some(Frame::Request(id, _)) = Frame::decode(&request) else {
                panic!("expected request");
            };
            (
                router.links.link(owner).unwrap(),
                Frame::Reply(id, b"reply").encode().unwrap(),
            )
        });
        (router.links, replies)
    };
    let replacement = Member {
        generation: NonZeroU64::new(2).unwrap(),
        ..replaced
    };
    assert!(tree.admit_boot(replacement));
    let router = Router {
        local,
        tree: &tree,
        links,
    };
    assert!(
        forwarding
            .receive(&router, stale, &stale_reply, now)
            .is_none()
    );
    assert!(
        matches!(forwarding.receive(&router, live, &live_reply, now), Some(Arrival::Reply(owner, b"reply")) if owner == other)
    );
}
