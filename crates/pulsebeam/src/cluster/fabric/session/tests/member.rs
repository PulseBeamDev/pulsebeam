use super::{Boot, Id, Publisher, loopback_link, loopback_manifest, reserve_link};
use crate::cluster::{
    MemberBoot,
    fabric::{
        PublicationId,
        edge::{Audience, Change, Grant, Target},
        interest::Selector,
        provision::{Endpoint, Event, MemberConfig, Worker},
        routing::{Input, Output},
    },
};
use pulsebeam_core::fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile};
use pulsebeam_runtime::{
    sync::{CancellationToken, Notify},
    time::{Instant, timeout},
};
use std::{
    cell::{Cell, RefCell},
    num::{NonZeroU16, NonZeroU64},
    time::Duration,
};

struct Receiver {
    worker: Worker,
    deliveries:
        pulsebeam_runtime::sync::mpsc::Sender<(pulsebeam_core::fabric::OwnedPacket, Audience)>,
}
impl Endpoint for Receiver {
    fn worker(&self) -> &Worker {
        &self.worker
    }
    fn deliver(&self, image: pulsebeam_core::fabric::OwnedPacket, _: Instant, audience: Audience) {
        assert!(self.deliveries.try_send((image, audience)).is_ok());
    }
}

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
    let image = |position: u32| {
        let descriptor = if position == 2 {
            &[0xc0, 0, 42, 0x22, 0x60]
        } else {
            &[0xc0, 0, 43, 0x27, 0xe0]
        };
        FabricPacket::new(
            Header {
                profile: Profile::Av1,
                position: position.into(),
                timestamp: 90000,
                marker: true,
            },
            &[Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: descriptor,
            }],
            b"live".as_slice(),
        )
        .unwrap()
        .copy_payload()
    };
    let qualified = |position| image(position).with_target_count(3).unwrap();
    let packet = qualified(1);
    let mask = Cell::new(0);
    let failures = Cell::new(0);
    let withdrawal = Cell::new(None);
    let received = RefCell::new(Vec::new());
    let installed = Cell::new(None);
    let copies = RefCell::new(Vec::new());
    let progress = Notify::new();
    let emit = |owner, event: Event<'_>| {
        match event {
            Event::Stopped {
                remote,
                ticket,
                error,
            } => {
                assert_eq!((owner, remote), (1, 3));
                assert!(withdrawal.replace(Some(ticket)).is_none());
                if failures.get() == 0 {
                    assert_eq!(
                        error.downcast_ref::<std::io::Error>().unwrap().kind(),
                        std::io::ErrorKind::AddrInUse
                    );
                } else {
                    assert!(error.to_string().contains("protected ceiling"));
                }
                failures.set(failures.get() + 1);
            }
            Event::Control(Output::Publisher(p, bits)) => {
                assert_eq!((owner, p), (1, id));
                mask.set(bits);
            }
            Event::Delivery(delivery, image) => {
                let actual = image.original().unwrap();
                assert_eq!(delivery.selected.publication, id);
                let expected = qualified(u32::try_from(actual.position.get()).unwrap());
                assert_eq!(actual, expected.original().unwrap());
                received.borrow_mut().push((owner, actual.position));
            }
            Event::Control(Output::Observed(key, items)) => {
                assert_eq!(owner, 1);
                for item in items {
                    assert!(matches!(
                        item.status,
                        pulsebeam_core::rtcp::ccfb::Status::Received { .. }
                    ));
                    copies.borrow_mut().push(key.peer());
                }
            }
            Event::Control(Output::Local(Change::Install(d))) if owner == 2 => {
                installed.set(Some(d));
            }
            Event::Control(Output::Local(_)) => {}
            other => panic!("{other:?}"),
        }
        progress.notify_one();
    };
    let publisher = origin
        .publish(
            root,
            Publisher(id, packet.header().profile, None, "live"),
            emit,
        )
        .unwrap();
    for (host, owner, selection) in [(&left, 2, 1), (&right, 3, 2)] {
        let selector = Selector::new("a".into(), "live".into(), Some(id)).unwrap();
        let target = Target {
            connection: pulsebeam_core::identity::ConnectionId::new(),
            receiver: Some(handle.get()),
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
        assert!(matches!(
            publisher.offer(image(1), Instant::now()),
            Err(crate::cluster::fabric::provision::Refusal::Invalid(_))
        ));
        publisher.offer(packet.clone(), Instant::now()).unwrap();
        while received.borrow().is_empty() {
            progress.notified().await;
        }
        assert_eq!(*received.borrow(), [(2, packet.header().position)]);
        assert_eq!(failures.get(), 1);
        assert!(origin.router(root).unwrap().region().session(3).is_none());
        let ticket = withdrawal.take().unwrap();
        origin.restore(ticket, 1232, 1232, emit).unwrap();
        while mask.get() != 3 {
            progress.notified().await;
        }
        // The second original belongs to target 0 only. The next is shared.
        publisher.offer(qualified(2), Instant::now()).unwrap();
        while received.borrow().len() < 2 {
            progress.notified().await;
        }
        assert_eq!(received.borrow()[1], (2, 2u32.into()));
        publisher.offer(qualified(3), Instant::now()).unwrap();
        while received.borrow().len() < 4 || copies.borrow().len() < 4 {
            progress.notified().await;
        }
        copies.borrow_mut().sort_unstable();
        assert_eq!(*copies.borrow(), [2, 2, 2, 3]);
        received.borrow_mut()[2..].sort_unstable();
        assert_eq!(received.borrow()[2..], [(2, 3u32.into()), (3, 3u32.into())]);
        let old = origin.router(root).unwrap().region().session(3).unwrap();
        assert_eq!(
            origin.router(root).unwrap().reject_mtu(old),
            Some(crate::cluster::fabric::routing::SubmissionResult::Mtu)
        );
        // No poll between the failed submission and the next original.
        publisher.offer(qualified(4), Instant::now()).unwrap();
        while mask.get() != 1 || failures.get() != 2 || received.borrow().len() < 5 {
            progress.notified().await;
        }
        assert_eq!(received.borrow()[4..], [(2, 4u32.into())]);
        let blocked = withdrawal.take().unwrap();
        assert!(origin.restore(ticket, 1232, 1232, emit).is_err());
        assert!(origin.restore(blocked, 1232, 1231, emit).is_err());
        assert!(origin.router(root).unwrap().region().session(3).is_none());
        origin.restore(blocked, 1232, 1232, emit).unwrap();
        while mask.get() != 3 {
            progress.notified().await;
        }
        assert_ne!(
            origin.router(root).unwrap().region().session(3).unwrap(),
            old
        );
        publisher.offer(qualified(5), Instant::now()).unwrap();
        while received.borrow().len() < 7 {
            progress.notified().await;
        }
        received.borrow_mut()[5..].sort_unstable();
        assert_eq!(received.borrow()[5..], [(2, 5u32.into()), (3, 5u32.into())]);
        right.submit(3, Input::Release(handle), emit).unwrap();
        while mask.get() != 1 {
            progress.notified().await;
        }
        assert_eq!(
            origin.router(root).unwrap().region().session(2),
            Some(continuing)
        );
        let cutoff = left
            .router(one)
            .unwrap()
            .edge()
            .cutoff(installed.get().unwrap())
            .unwrap();
        let (tx, mut rx) = pulsebeam_runtime::sync::mpsc::channel(1);
        let receiver = || Receiver {
            worker: Worker::default(),
            deliveries: tx.clone(),
        };
        assert!(cutoff.is_import());
        let mut owners = crate::cluster::fabric::edge::ImportOwners::default();
        let profile = packet.header().profile;
        let refused = owners.install(&cutoff, profile, Some, |_| None::<()>);
        assert_eq!(refused, None);
        let incarnation = owners
            .install(&cutoff, profile, Some, |value| Some(*value))
            .unwrap();
        assert_eq!(
            owners.install(
                &cutoff,
                profile,
                |_| panic!("second owner"),
                |value| Some(*value)
            ),
            Some(incarnation)
        );
        assert_eq!(
            owners.install(&cutoff, Profile::Opus, |_| panic!(), |_| Some(())),
            None
        );
        assert!(!cutoff.attach_import(Profile::Opus, receiver()));
        assert!(cutoff.attach_import(packet.header().profile, receiver()));
        assert!(!cutoff.attach_import(packet.header().profile, receiver()));
        publisher.offer(qualified(6), Instant::now()).unwrap();
        let (admitted, audience) = rx.recv().await.unwrap();
        assert!(audience.includes(&cutoff));
        assert_eq!(
            admitted.original().unwrap(),
            qualified(6).original().unwrap()
        );
        // Lose the publishing worker while the remaining child still requests P.
        // Its last queued original must not prolong the registration.
        let registration = publisher.registration().clone();
        publisher.offer(qualified(7), Instant::now()).unwrap();
        drop(publisher);
        while mask.get() != 0
            || left
                .router(one)
                .unwrap()
                .declarations()
                .supply(id)
                .is_some()
        {
            progress.notified().await;
        }
        assert!(!registration.is_live());
        assert!(!cutoff.is_live());
        owners.uninstall(id);
        assert_eq!(
            owners.install(&cutoff, profile, |_| panic!("retired supply"), |_| Some(())),
            None
        );
        assert!(rx.try_recv().is_err());
        assert!(left.router(one).unwrap().demands().upstream(id).is_none());
        assert_eq!(
            origin.router(root).unwrap().region().session(2),
            Some(continuing)
        );
        assert_eq!(received.borrow().len(), 7);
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
    assert_eq!((mask.get(), failures.get()), (0, 2));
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
