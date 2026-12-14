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
    let arrival = Forwarding::default().receive(
        &destination,
        destination.links.link(b).unwrap(),
        &bytes,
        retry,
    );
    let Some(Arrival::Request(ticket, payload)) = arrival else {
        panic!("the repaired next hop should reach the owner");
    };
    assert_eq!(payload, b"query");
    assert!(destination.reply(ticket, b"row", retry));
    let reply = destination.links.take(b);
    forwarding[1].withdraw_member(c);
    assert!(
        forwarding[1]
            .receive(relay, relay.links.link(target).unwrap(), &reply, retry)
            .is_none()
    );
    let delayed = relay.links.take(a);
    forwarding[0].withdraw_member(target);
    assert!(
        forwarding[0]
            .receive(start, start.links.link(b).unwrap(), &delayed, retry)
            .is_none()
    );
}
