use std::{num::NonZeroUsize, time::Duration};

use pulsebeam_fabric::declarations::MAX_INTERESTS;
use pulsebeam_link::{SendErrorKind, StreamControl};
use pulsebeam_runtime::time::timeout;

use super::super::Kind;
use super::*;

const LIVE: LinkTime = LinkTime::from_nanos(u64::MAX);
const FILLER: &[u8] = &[0];

struct End {
    exchange: Exchange,
    lane: PeerControl,
    stream: StreamControl,
}

impl End {
    fn new(local: Role, peer: Role) -> Self {
        let (lane, stream) =
            StreamControl::new_authenticated(NonZeroUsize::new(CONTROL_FRAME_BYTES).unwrap());
        Self {
            exchange: Exchange::new(local, peer),
            lane,
            stream,
        }
    }

    fn step(&mut self, desired: &BTreeSet<Declaration>, local: bool, now: Instant) {
        self.exchange
            .step(desired, |_| local, &self.lane, LIVE, now);
    }

    async fn next(&mut self) -> Box<[u8]> {
        timeout(Duration::ZERO, self.stream.directions().0.recv())
            .await
            .expect("expected declaration traffic")
            .expect("expected a live association")
            .0
    }

    async fn idle(&mut self) {
        assert!(
            timeout(Duration::ZERO, self.stream.directions().0.recv())
                .await
                .is_err()
        );
    }

    async fn deliver(&mut self, to: &mut Self, now: Instant) {
        let bytes = self.next().await;
        assert!(to.exchange.receive(&bytes, now));
    }

    fn fill(&self) -> usize {
        for slots in 0..=MAX_INTERESTS {
            match self.lane.try_send(FILLER.into(), LIVE) {
                Ok(()) => (),
                Err(SendErrorKind::Full) => return slots,
                Err(error) => panic!("failed to occupy live lane: {error:?}"),
            }
        }
        panic!("expected a bounded lane")
    }
}

fn declaration() -> Declaration {
    Declaration {
        project: ProjectId::new(),
        room: RoomId::new("watch").unwrap(),
        kind: Kind::Queryable,
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn full_lane_then_disconnect_before_final_and_fresh_reconnect() {
    let mut edge = End::new(Role::Edge, Role::Router);
    let mut router = End::new(Role::Router, Role::Edge);
    let watched = declaration();
    let desired = BTreeSet::from([watched]);
    let idle = BTreeSet::new();
    let now = Instant::now();

    let slots = edge.fill();
    assert!(slots > 1);
    edge.step(&desired, false, now);
    assert!(edge.exchange.ready(watched, now).is_none());
    for _ in 0..slots {
        assert_eq!(&*edge.next().await, FILLER);
    }
    edge.step(&desired, false, now);
    let interest = edge.next().await;
    assert!(matches!(
        serde_json::from_slice::<Frame>(interest.strip_prefix(TAG).unwrap()).unwrap(),
        Frame::Interest {
            id: Revision::MIN,
            ..
        }
    ));
    assert!(router.exchange.receive(&interest, now));
    assert!(edge.exchange.ready(watched, now).is_none());

    let slots = router.fill();
    assert!(slots > 1);
    router.step(&idle, true, now);
    let queryable = |router: &End| {
        router
            .exchange
            .published_queryable(Revision::MIN, watched.project, watched.room, now)
    };
    assert!(!queryable(&router));
    assert_eq!(&*router.next().await, FILLER);
    router.step(&idle, true, now);
    assert!(queryable(&router));
    for _ in 1..slots {
        assert_eq!(&*router.next().await, FILLER);
    }
    // Disconnect while the enqueued Final is still owned by the old lane.
    drop(edge.stream);
    drop(router.stream);
    assert!(edge.lane.is_closed() && router.lane.is_closed());
    assert!(edge.exchange.ready(watched, now).is_none());
    assert_eq!(
        router.lane.try_send(FILLER.into(), LIVE),
        Err(SendErrorKind::Closed)
    );

    let mut edge = End::new(Role::Edge, Role::Router);
    let mut router = End::new(Role::Router, Role::Edge);
    edge.step(&desired, false, now);
    edge.deliver(&mut router, now).await;
    assert!(edge.exchange.ready(watched, now).is_none());
    router.step(&idle, false, now);
    router.step(&idle, true, now);
    router.deliver(&mut edge, now).await;
    let cut = edge.exchange.ready(watched, now).unwrap();
    assert_eq!(
        (cut.interest, cut.changed_at, cut.present),
        (Revision::MIN, Revision::MIN, false)
    );
    router.deliver(&mut edge, now).await;
    let changed = edge.exchange.ready(watched, now).unwrap();
    assert_eq!(changed.changed_at.get(), 2);
    assert!(changed.present);
    router.idle().await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn exact_refresh_expiry_and_scoped_withdraw() {
    let mut edge = End::new(Role::Edge, Role::Router);
    let mut router = End::new(Role::Router, Role::Edge);
    let watched = declaration();
    let other_project = Declaration {
        project: ProjectId::new(),
        ..watched
    };
    let other_room = Declaration {
        room: RoomId::new("other").unwrap(),
        ..watched
    };
    let other_kind = Declaration {
        kind: Kind::Subscriber,
        ..watched
    };
    let others = BTreeSet::from([other_project, other_room, other_kind]);
    let mut desired = others.clone();
    desired.insert(watched);
    let idle = BTreeSet::new();
    let now = Instant::now();
    let announce = Duration::from_secs(2);
    let fresh = Duration::from_secs(6);
    let epsilon = Duration::from_nanos(1);

    edge.step(&desired, false, now);
    for _ in &desired {
        edge.deliver(&mut router, now).await;
    }
    router.step(&idle, true, now);
    for _ in &desired {
        router.deliver(&mut edge, now).await;
    }
    let old = edge.exchange.ready(watched, now).unwrap();
    assert_eq!(old.fresh_until, now + fresh);
    let entitled = |router: &End, id, scope: Declaration, at| {
        router
            .exchange
            .published_queryable(id, scope.project, scope.room, at)
    };
    assert!(entitled(&router, old.interest, watched, now));
    assert!(!entitled(&router, old.interest, other_room, now));
    assert!(!entitled(&router, old.interest, other_project, now));
    let subscriber = edge.exchange.ready(other_kind, now).unwrap();
    assert!(!entitled(&router, subscriber.interest, other_kind, now));

    edge.step(&desired, false, now + announce - epsilon);
    edge.idle().await;
    let refresh = now + announce;
    edge.step(&others, false, refresh);
    assert!(edge.exchange.ready(watched, refresh).is_none());
    assert!(entitled(&router, old.interest, watched, refresh));
    edge.deliver(&mut router, refresh).await; // Withdraw precedes refresh.
    assert!(!entitled(&router, old.interest, watched, refresh));
    for &scope in &others {
        let unchanged = edge.exchange.ready(scope, refresh).unwrap();
        assert!(unchanged.present);
        assert_eq!(unchanged.changed_at, Revision::MIN);
        assert_eq!(unchanged.fresh_until, now + fresh);
        assert_eq!(
            entitled(&router, unchanged.interest, scope, now + fresh - epsilon),
            scope.kind == Kind::Queryable,
        );
        assert!(!entitled(&router, unchanged.interest, scope, now + fresh));
        edge.deliver(&mut router, refresh).await;
    }
    edge.idle().await;
    router.step(&idle, true, refresh);
    for _ in &others {
        router.deliver(&mut edge, refresh).await;
    }
    let expiry = refresh + fresh;
    for &scope in &others {
        let latest = edge.exchange.ready(scope, expiry - epsilon).unwrap();
        assert!(latest.present);
        assert_eq!(latest.changed_at, Revision::MIN);
        assert_eq!(latest.fresh_until, expiry);
        assert!(edge.exchange.ready(scope, expiry).is_none());
        assert_eq!(
            entitled(&router, latest.interest, scope, expiry - epsilon),
            scope.kind == Kind::Queryable
        );
        assert!(!entitled(&router, latest.interest, scope, expiry));
    }
    router.exchange.step(
        &idle,
        |_| panic!("polled an expired interest"),
        &router.lane,
        LIVE,
        expiry,
    );
    router.idle().await;
    println!(
        "ASSOCIATION_SECONDS {} {}",
        (refresh - now).as_secs(),
        (expiry - refresh).as_secs()
    );
}
