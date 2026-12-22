use super::{Boot, Id, loopback_link, loopback_manifest, reserve_link};
use crate::cluster::{
    MemberBoot,
    fabric::{
        PublicationId,
        edge::{Grant, Target},
        interest::Selector,
        provision::{Event, MemberConfig},
        routing::{Input, Output},
    },
};
use pulsebeam_core::fabric::{
    Profile,
    canonical::{Dependencies, Original},
};
use pulsebeam_runtime::{
    sync::{CancellationToken, Notify},
    time::timeout,
};
use std::{
    cell::{Cell, RefCell},
    num::{NonZeroU16, NonZeroU64},
    time::Duration,
};

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn failed_bind_stays_isolated_until_requalified_then_joins_live_fanout() {
    let dirs = || [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let first = dirs();
    let second = dirs();
    let [a, b, c] =
        [&first[0], &first[1], &second[1]].map(|dir| Boot::allocate(dir.path()).unwrap());
    let [root, one, two] = [1, 2, 3].map(|n| Id(NonZeroU64::new(n).unwrap()));
    let (second_link, tcp, [blocked, listener]) = reserve_link(root, two).await.unwrap();
    let first_link = loopback_link(root, one).await.unwrap();
    drop((tcp, listener));
    let (mut roster, [publisher, subscriber]) =
        loopback_manifest(first_link, &first, [a.node_id, b.node_id], false).unwrap();
    let (mut extra, [_, joining]) =
        loopback_manifest(second_link, &second, [a.node_id, c.node_id], false).unwrap();
    roster.links.push(second_link);
    roster.routers.push(extra.routers.pop().unwrap());
    // The fixtures use separate issuers. Both listeners verify the same dialer;
    // the dialer verifies each listener against its own configured leaf.
    let root_ca = std::fs::read(&publisher.peer_ca_pem).unwrap();
    let other_ca = std::fs::read(&joining.peer_ca_pem).unwrap();
    std::fs::write(&joining.peer_ca_pem, &root_ca).unwrap();
    std::fs::write(&publisher.peer_ca_pem, [root_ca, other_ca].concat()).unwrap();
    let setup = |credential| MemberConfig {
        roster: roster.clone(),
        credentials: vec![credential],
    };
    let origin = setup(publisher).start(MemberBoot(a)).await.unwrap();
    let left = setup(subscriber).start(MemberBoot(b)).await.unwrap();
    let right = setup(joining).start(MemberBoot(c)).await.unwrap();
    let id = PublicationId::mint();
    let handle = NonZeroU64::MIN;
    let packet = Original {
        profile: Profile::Opus,
        position: 1u32.into(),
        timestamp: 48000,
        marker: true,
        dd: Dependencies::NONE,
        payload: b"live",
    };
    let mask = Cell::new(0);
    let failures = Cell::new(0);
    let received = RefCell::new(Vec::new());
    let progress = Notify::new();
    let emit = |owner, event: Event<'_>| {
        match event {
            Event::Stopped { remote, error } => {
                assert_eq!((owner, remote), (1, 3));
                assert_eq!(
                    error.downcast_ref::<std::io::Error>().unwrap().kind(),
                    std::io::ErrorKind::AddrInUse
                );
                failures.set(failures.get() + 1);
            }
            Event::Control(Output::Publisher(p, bits)) => {
                assert_eq!((owner, p), (1, id));
                mask.set(bits);
            }
            Event::Delivery(delivery, actual) => {
                assert_eq!(delivery.selected.publication, id);
                assert_eq!(
                    actual,
                    Original {
                        position: actual.position,
                        ..packet
                    }
                );
                received.borrow_mut().push((owner, actual.position));
            }
            Event::Control(Output::Local(_) | Output::Observed(..)) => {}
            other => panic!("{other:?}"),
        }
        progress.notify_one();
    };
    origin
        .submit(
            1,
            Input::Publish {
                id,
                namespace: "a".into(),
                key: "live".into(),
                profile: packet.profile,
            },
            emit,
        )
        .unwrap();
    for (host, owner, selection) in [(&left, 2, 1), (&right, 3, 2)] {
        let selector = Selector::new("a".into(), "live".into(), Some(id)).unwrap();
        let target = Target {
            consumer: handle,
            output: handle,
        };
        host.submit(
            owner,
            Input::Acquire(
                handle,
                Grant::subscribe(selector, target, selection, |_| true),
            ),
            emit,
        )
        .unwrap();
    }
    let stop = CancellationToken::new();
    let limit = NonZeroU16::new(32).unwrap();
    let scenario = async {
        while mask.get() != 1 || failures.get() == 0 {
            progress.notified().await;
        }
        assert!(origin.run(limit, stop.clone(), emit).await.is_err());
        let continuing = origin.router(root).unwrap().region().session(2).unwrap();
        drop(blocked);
        origin.originate(1, id, packet, emit).unwrap();
        while received.borrow().is_empty() {
            progress.notified().await;
        }
        assert_eq!(*received.borrow(), [(2, packet.position)]);
        assert_eq!(failures.get(), 1);
        assert!(origin.router(root).unwrap().region().session(3).is_none());
        let ticket = origin.disable(1, 3, emit).unwrap();
        origin.restore(ticket, 1232, 1232, emit).unwrap();
        while mask.get() != 3 {
            progress.notified().await;
        }
        let next = Original {
            position: 2u32.into(),
            ..packet
        };
        origin.originate(1, id, next, emit).unwrap();
        while received.borrow().len() < 3 {
            progress.notified().await;
        }
        received.borrow_mut()[1..].sort_unstable();
        assert_eq!(
            received.borrow()[1..],
            [(2, next.position), (3, next.position)]
        );
        right.submit(3, Input::Release(handle), emit).unwrap();
        while mask.get() != 1 {
            progress.notified().await;
        }
        assert_eq!(
            origin.router(root).unwrap().region().session(2),
            Some(continuing)
        );
        stop.cancel();
    };
    timeout(Duration::from_secs(3), async {
        let (a, b, c, ()) = pulsebeam_runtime::join!(
            origin.run(limit, stop.clone(), emit),
            left.run(limit, stop.clone(), emit),
            right.run(limit, stop.clone(), emit),
            scenario
        );
        a.unwrap();
        b.unwrap();
        c.unwrap();
    })
    .await
    .unwrap();
    assert_eq!((mask.get(), failures.get()), (0, 1));
    for peer in [2, 3] {
        assert!(
            origin
                .router(root)
                .unwrap()
                .region()
                .session(peer)
                .is_none()
        );
    }
}
