use std::task::{Wake, Waker};

use pulsebeam_core::{
    fabric::{Extension, ExtensionKind, Header},
    identity::TrackKind,
};
use pulsebeam_runtime::rt::ManagedService;

use super::*;

impl Driver {
    pub(crate) fn apply_changes(&mut self) {
        while let Ok(change) = self.changes.try_recv() {
            self.change(change);
        }
    }
}

#[cfg(feature = "transport-conformance")]
impl Driver {
    pub(crate) fn try_import(&mut self) -> Option<SharedPacket> {
        let Ingress::Media(input) = self.packets.try_recv().ok()? else {
            panic!("imported padding");
        };
        Some(input.packet)
    }

    pub(crate) async fn wait_import(&mut self) {
        assert!(self.packets.readable().await);
    }

    pub(crate) async fn next_import(&mut self) -> SharedPacket {
        self.wait_import().await;
        self.try_import().unwrap()
    }
}

fn h264() -> Emission {
    Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap()
}

fn publication() -> PublicationKey {
    crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Video, "source")
}

fn grant(source: &Source, sink: &Sink) -> Grant {
    Grant::new(sink.connection, source.0.publication)
}

impl WritePermit {
    pub(crate) fn fixture() -> (
        Self,
        crate::control::native::handoff::ControllerHandoff,
        impl Sized,
    ) {
        let (control, actor, mut driver) = Control::fixture(publication());
        let connection = ConnectionId::new();
        let (tx, _rx) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        let (controller, endpoint) = crate::control::native::handoff::pair(
            connection,
            tx,
            crate::entity::fixture_authorization_expiry(),
        );
        let (sink, subscriber) = control
            .subscriber(
                connection,
                Some(EndpointOwner {
                    wake: Waker::noop().clone(),
                    grant: EndpointGrant::Renewable(endpoint.execution_guard()),
                }),
            )
            .unwrap();
        let publisher = actor.publisher(h264(), None).unwrap();
        let source = publisher.source();
        let authority = control
            .try_install(&source, &sink, grant(&source, &sink))
            .unwrap();
        driver.apply_changes();
        assert!(authority.is_live());
        let permit = Self {
            authority,
            parent: None,
            expires: None,
        };
        (
            permit,
            controller,
            (control, actor, driver, publisher, subscriber, endpoint, _rx),
        )
    }
}

fn packet(position: u32, raw: Option<&[u8]>) -> SharedPacket {
    let dd = raw.map(|value| Extension {
        kind: ExtensionKind::DependencyDescriptor,
        value,
    });
    Packet::local(
        pulsebeam_core::fabric::FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: true,
                position: position.into(),
                timestamp: 1000,
            },
            dd.as_slice(),
            bytes::Bytes::from_static(&[0xff, 0x00, 0x17]),
        )
        .unwrap(),
        u64::from(position),
        Instant::now(),
    )
    .into()
}

#[test]
fn losing_subscription_owner_fences_final_write_without_explicit_release() {
    let key = publication();
    let (control, actor, mut driver) = Control::fixture(key);
    let publisher = actor.publisher(h264(), None).unwrap();
    let connection = ConnectionId::new();
    let (sink, _receiver) = control.subscriber(connection, None).unwrap();
    let mut interests = subscriber::Interests::default();
    let grant = interests
        .replace(key, &[connection.into()].into())
        .opened
        .pop()
        .unwrap();
    let authority = control
        .try_install(publisher.origin(), &sink, grant)
        .unwrap();
    driver.apply_changes();
    let permit = WritePermit {
        authority,
        parent: None,
        expires: None,
    };
    assert!(permit.is_live());
    drop(interests);
    assert!(
        !permit.is_live(),
        "queued write outlived its subscription owner"
    );
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn changing_fabric_selection_fences_installed_matches_and_queued_writes() {
    use crate::cluster::fabric::{
        edge::{Change, Grant as Subscription, Target},
        interest::Selector,
        routing::{Input, Output, Recipient, Routing},
    };
    let key = publication();
    let id = key.publication_id();
    let mut router = Routing::isolated(vec!["room".into()], 1, 1);
    let handle = NonZeroU64::MIN;
    let connection = ConnectionId::new();
    let target = Target::from(connection);
    let mut requests = router.take_picture_requests().unwrap();
    let subscription = Subscription::subscribe(
        Selector::new("room".into(), "camera".into(), Some(id)).unwrap(),
        target,
        1,
        |_| true,
    );
    let _ = router.submit(Input::Acquire(handle, subscription)).unwrap();
    let updates = router
        .submit(Input::Publish {
            id,
            namespace: "room".into(),
            key: "camera".into(),
            profile: Profile::H264,
        })
        .unwrap();
    let (control, actor, driver) = Control::fixture(key);
    let (signal, mut refresh) = RefreshInbox::channel(Waker::noop().clone(), true, false, false);
    let publisher = actor.publisher(h264(), Some(signal)).unwrap();
    let mut service = ManagedService::without_socket(driver);
    let (sink, mut receiver) = control.subscriber(connection, None).unwrap();
    let [
        Output::Local(Change::Available(ticket)),
        Output::Local(Change::Install(first)),
        Output::Publisher(_, 1),
    ] = updates.0.as_slice()
    else {
        panic!("{updates:?}")
    };
    let ticket = *ticket;
    assert!(publisher.origin().can_publish(id, Profile::H264));
    assert!(!publisher.origin().can_publish(id, Profile::Av1));
    assert!(publisher.origin().accepts(&packet(1, None).image));
    assert!(
        !publisher
            .origin()
            .can_publish(publication().publication_id(), Profile::H264)
    );
    let registration = router.declarations().publisher(id).unwrap();
    let install = |router: &mut Routing, delivery, position| {
        let cutoff = router.edge().cutoff(delivery).unwrap();
        let grant = Grant::for_output(key.kind(), cutoff);
        let authority = control
            .try_install(publisher.origin(), &sink, grant)
            .unwrap();
        let original = packet(position, None);
        let _ = router
            .originate(
                &registration,
                original.image.original().unwrap(),
                |recipient, admitted| {
                    assert!(matches!(recipient, Recipient::Local(current) if current == delivery));
                    assert_eq!(admitted, original.image.original().unwrap());
                    publisher.publish(original.clone());
                },
            )
            .unwrap();
        WritePermit {
            authority,
            parent: None,
            expires: None,
        }
    };
    let old = install(&mut router, *first, 1);
    turn(&mut service);
    let queued = receiver.try_receive().unwrap();
    assert!(old.is_live());
    assert!(
        !refresh.take(0, || false),
        "join requested a publication-wide refresh"
    );
    assert!(requests.try_recv().is_err());
    assert!(queued.authority.request_refresh());
    let paused = router.submit(Input::Select(ticket, 0)).unwrap();
    assert!(matches!(paused.0.as_slice(), [
        Output::Local(Change::Uninstall(d)), Output::Publisher(_, 0)
    ] if d == first));
    assert!(!old.is_live());
    assert!(!queued.authority.is_live());
    assert!(!refresh.take(0, || false), "withdrawn request escaped");
    assert!(requests.try_recv().unwrap().current().is_none());
    assert!(router.edge().active(target, ticket).is_none());
    let resumed = router.submit(Input::Select(ticket, u32::MAX)).unwrap();
    let [
        Output::Local(Change::Install(next)),
        Output::Publisher(_, u32::MAX),
    ] = resumed.0.as_slice()
    else {
        panic!("{resumed:?}")
    };
    let fresh = install(&mut router, *next, 2);
    turn(&mut service);
    assert!(fresh.is_live());
    assert!(
        !refresh.take(0, || false),
        "resume requested a publication-wide refresh"
    );
    let received = receiver.try_receive().unwrap();
    assert_eq!(received.packet.position, 2);
    assert!(!queued.authority.request_loss());
    assert!(received.authority.request_loss());
    let (cutoff, need) = requests.try_recv().unwrap().current().unwrap();
    let dispatch = |router: &mut Routing, cutoff: &_, need| {
        let mut updates = router.submit(Input::Picture(cutoff, need)).unwrap();
        let Some(Output::Picture(command)) = updates.0.pop() else {
            panic!("{updates:?}")
        };
        assert_eq!((command.publication(), command.need()), (id, need));
        assert!(publisher.origin().publisher_picture(command));
    };
    assert_eq!(need, Need::Loss);
    dispatch(&mut router, &cutoff, need);
    assert!(!refresh.take(0, || true));
    assert!(refresh.take(0, || false));
    // A skipped original is not evidence that a picture was lost on this output.
    publisher.publish(packet(4, None));
    turn(&mut service);
    assert!(receiver.try_receive().is_none());
    pulsebeam_runtime::time::sleep(REORDER_WAIT).await;
    turn(&mut service);
    assert_eq!(receiver.try_receive().unwrap().packet.position, 4);
    assert!(!refresh.take(0, || false));
    assert!(requests.try_recv().is_err());
    assert!(received.authority.request_refresh());
    assert!(
        !refresh.take(0, || false),
        "routed request bypassed the Fabric owner"
    );
    let (cutoff, need) = requests.try_recv().unwrap().current().unwrap();
    assert_eq!(need, Need::Refresh);
    dispatch(&mut router, &cutoff, need);
    assert!(!refresh.take(0, || true));
    assert!(received.authority.request_loss());
    assert!(received.authority.request_refresh());
    assert!(
        !received.authority.request_loss(),
        "full feedback queue accepted work"
    );
    received.authority.revoke();
    assert!(cutoff.is_live());
    assert!(requests.try_recv().unwrap().current().is_none());
    assert!(requests.try_recv().unwrap().current().is_none());
    assert!(!old.is_live());
    let _ = router.submit(Input::Release(handle)).unwrap();
    assert!(!fresh.is_live());
    assert!(
        !refresh.take(0, || false),
        "retired contributor woke the publisher"
    );
    publisher.fence();
    assert!(!publisher.origin().can_publish(id, Profile::H264));
}

#[test]
fn queued_original_cannot_cross_a_fabric_output_reinstallation() {
    use crate::cluster::fabric::{
        edge::{Change, Grant as Subscription, Target},
        interest::Selector,
        routing::{Input, Output, Recipient, Routing},
    };
    let key = publication();
    let id = key.publication_id();
    let mut router = Routing::isolated(vec!["room".into()], 2, 1);
    let _ = router
        .submit(Input::Publish {
            id,
            namespace: "room".into(),
            key: "camera".into(),
            profile: Profile::H264,
        })
        .unwrap();
    let registration = router.declarations().publisher(id).unwrap();
    let (control, actor, driver) = Control::fixture(key);
    let publisher = actor.publisher(h264(), None).unwrap();
    let mut service = ManagedService::without_socket(driver);
    let connection = ConnectionId::new();
    let (sink, mut receiver) = control.subscriber(connection, None).unwrap();
    let join = |router: &mut Routing, n| {
        let grant = Subscription::subscribe(
            Selector::new("room".into(), "camera".into(), Some(id)).unwrap(),
            Target {
                connection,
                receiver: Some(n),
            },
            1,
            |_| true,
        );
        let updates = router
            .submit(Input::Acquire(NonZeroU64::new(n).unwrap(), grant))
            .unwrap();
        let cutoff = updates
            .0
            .into_iter()
            .find_map(|change| match change {
                Output::Local(Change::Install(d)) => router.edge().cutoff(d),
                _ => None,
            })
            .unwrap();
        control
            .try_install(
                publisher.origin(),
                &sink,
                Grant::for_output(key.kind(), cutoff),
            )
            .unwrap()
    };
    let send = |router: &mut Routing, n| {
        let image = packet(n, None);
        let mut selected = 0;
        let _ = router
            .originate(
                &registration,
                image.image.original().unwrap(),
                |recipient, _| {
                    assert!(matches!(recipient, Recipient::Local(_)));
                    selected += 1;
                },
            )
            .unwrap();
        assert_eq!(selected, 2);
        publisher.publish(image);
    };
    let old = join(&mut router, 1);
    let continuing = join(&mut router, 2);
    turn(&mut service);
    send(&mut router, 1);
    send(&mut router, 2);
    let _ = router.submit(Input::Release(NonZeroU64::MIN)).unwrap();
    let replacement = join(&mut router, 1);
    assert!(!old.is_live());
    send(&mut router, 3);
    turn(&mut service);
    let mut seen = Vec::new();
    while let Some(item) = receiver.try_receive() {
        seen.push((item.packet.position, item.authority.id()));
    }
    assert_eq!(
        seen,
        [
            (1, continuing.id()),
            (2, continuing.id()),
            (3, continuing.id()),
            (3, replacement.id()),
        ]
    );
}

#[test]
fn shared_actor_offers_only_the_originals_selected_for_each_fabric_output() {
    use crate::cluster::fabric::{
        edge::{Change, Grant as Subscription, Target},
        interest::Selector,
        routing::{Input, Output, Recipient, Routing},
    };
    let key = publication();
    let id = key.publication_id();
    let mut router = Routing::isolated(vec!["room".into()], 2, 1);
    let _ = router
        .submit(Input::Publish {
            id,
            namespace: "room".into(),
            key: "camera".into(),
            profile: Profile::H264,
        })
        .unwrap();
    let (control, actor, driver) = Control::fixture(key);
    let publisher = actor.publisher(h264(), None).unwrap();
    let mut service = ManagedService::without_socket(driver);
    let connection =
        ConnectionId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes());
    let other = ConnectionId::from_bytes(0x019a01bd1e2870008000000000000001_u128.to_be_bytes());
    let (wrong_sink, _other_receiver) = control.subscriber(other, None).unwrap();
    let (sink, mut receiver) = control.subscriber(connection, None).unwrap();
    for mask in [1u32, 2] {
        let output = NonZeroU64::new(mask.into()).unwrap();
        let subscription = Subscription::subscribe(
            Selector::new("room".into(), "camera".into(), Some(id)).unwrap(),
            Target {
                connection,
                receiver: Some(output.get()),
            },
            mask,
            |_| true,
        );
        let updates = router.submit(Input::Acquire(output, subscription)).unwrap();
        let delivery = updates
            .0
            .iter()
            .find_map(|change| match change {
                Output::Local(Change::Install(d)) => Some(*d),
                _ => None,
            })
            .unwrap();
        let grant = Grant::for_output(key.kind(), router.edge().cutoff(delivery).unwrap());
        assert_eq!(grant.target(), delivery.target);
        assert!(
            control
                .try_install(publisher.origin(), &wrong_sink, grant.clone())
                .is_none()
        );
        control
            .try_install(publisher.origin(), &sink, grant)
            .unwrap();
    }
    turn(&mut service);
    let registration = router.declarations().publisher(id).unwrap();
    // The first two originals each omit a different target. The third is
    // common to both outputs, even though the actor receives only one copy.
    for (n, dtis, expected) in [
        (42u8, [0x22, 0x60], &[1u64][..]),
        (43, [0x20, 0xe0], &[2]),
        (44, [0x22, 0xe0], &[1, 2]),
    ] {
        let mut original = packet(n.into(), Some(&[0xc0, 0, n, dtis[0], dtis[1]]));
        SharedPacket::make_mut(&mut original).image =
            original.image.clone().with_target_count(3).unwrap();
        let mut selected = Vec::new();
        let _ = router
            .originate(
                &registration,
                original.image.original().unwrap(),
                |recipient, _| {
                    let Recipient::Local(d) = recipient else {
                        panic!()
                    };
                    selected.push(d.target.receiver.unwrap());
                },
            )
            .unwrap();
        assert_eq!(selected, expected);
        publisher.publish(original);
        turn(&mut service);
        let mut received = Vec::new();
        while let Some(item) = receiver.try_receive() {
            assert_eq!(item.packet.position, u64::from(n));
            received.push(item.authority.grant().target().receiver.unwrap());
        }
        assert_eq!(received, selected);
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn remote_member_shares_one_actor_across_outputs_and_fences_replaced_supply() {
    use crate::cluster::fabric::{
        edge::{Change, Grant as Subscription},
        interest::Selector,
        provision::{
            Event, Id,
            tests::{Authority as PublisherGrant, gateways},
        },
        routing::{Input, Output},
    };
    use pulsebeam_runtime::sync::{CancellationToken, watch};
    let dir = tempfile::tempdir().unwrap();
    let (host, _) = gateways(dir.path(), "allowed".into()).await;
    let key = crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Audio, "voice");
    let id = key.publication_id();
    let leaf = Id(NonZeroU64::new(3).unwrap());
    let (_allow, grant) = watch::channel(true);
    let port = host
        .publish(
            Id(NonZeroU64::MIN),
            PublisherGrant(grant, id, "voice", Profile::Opus),
            |_, _| {},
        )
        .unwrap();
    let mut control = Control::new();
    let mut launched = control.capture_publication_actor();
    let emission = Emission::new(Profile::Opus, &[]).unwrap();
    let owner = Import::new(&control, key, emission, NonZeroU64::MIN, None).unwrap();
    let source = owner.publisher();
    let mut service = ManagedService::without_socket(launched.try_recv().unwrap());
    let blocked = Import::new(&control, key, emission, NonZeroU64::MIN, None).unwrap();
    let mut stopped = launched.try_recv().unwrap();
    stopped.packets.close();
    let competing = Import::new(
        &control,
        key,
        Emission::new(Profile::Opus, &[]).unwrap(),
        NonZeroU64::MIN,
        None,
    )
    .unwrap();
    let refused = std::cell::RefCell::new(launched.try_recv().unwrap());
    let available = source.origin().available_ingress();
    let (a, mut first) = control.subscriber(ConnectionId::new(), None).unwrap();
    let (b, mut second) = control.subscriber(ConnectionId::new(), None).unwrap();
    let install = |_, event: Event<'_>| {
        if let Event::Control(Output::Local(Change::Install(delivery))) = event {
            let cutoff = host.router(leaf).unwrap().edge().cutoff(delivery).unwrap();
            assert!(cutoff.is_import());
            let sink = if delivery.target.connection == a.connection {
                &a
            } else {
                &b
            };
            let grant = Grant::for_output(TrackKind::Audio, cutoff);
            let rival = competing.publisher();
            // A failed ordered submission must not claim the shared destination.
            assert!(
                control
                    .try_install(blocked.publisher().origin(), sink, grant.clone())
                    .is_none()
            );
            control
                .try_install(source.origin(), sink, grant.clone())
                .unwrap();
            assert!(control.try_install(rival.origin(), sink, grant).is_none());
            let Ingress::Install(route) = refused.borrow_mut().packets.try_recv().unwrap() else {
                panic!()
            };
            refused.borrow_mut().install(route);
            assert_eq!(refused.borrow().branches, 0);
        }
    };
    for (handle, sink) in [(1, &a), (2, &b)] {
        let selector = Selector::new("allowed".into(), "voice".into(), Some(id)).unwrap();
        host.submit(
            3,
            Input::Acquire(
                NonZeroU64::new(handle).unwrap(),
                Subscription::subscribe(selector, sink.connection.into(), 1, |_| true),
            ),
            install,
        )
        .unwrap();
    }
    // Demand may reach the origin before the subscriber worker first polls.
    let send = |n: u32| {
        let image = pulsebeam_core::fabric::FabricPacket::new(
            Header {
                position: n.into(),
                profile: Profile::Opus,
                marker: true,
                timestamp: n,
            },
            &[],
            b"voice".as_slice(),
        )
        .unwrap()
        .copy_payload();
        port.offer(image, Instant::now()).unwrap();
    };
    let stop = CancellationToken::new();
    let driver = host.run(stop.clone(), |_, event| {
        panic!("unexpected duplicate or failure: {event:?}")
    });
    let (result, ()) = pulsebeam_runtime::join!(driver, async {
        let settle = || pulsebeam_runtime::time::sleep(std::time::Duration::from_millis(1));
        send(1);
        settle().await;
        assert_eq!(source.origin().available_ingress(), available - 1);
        turn(&mut service);
        let held = first.try_receive().unwrap();
        assert!(held.authority.is_live() && held.packet.remote());
        assert_eq!(held.packet.position, 1);
        assert_eq!(second.try_receive().unwrap().packet.position, 1);
        send(2);
        settle().await;
        host.attachment(1, 2, false, install).unwrap();
        assert!(!held.authority.is_live());
        host.attachment(1, 2, true, install).unwrap();
        send(2);
        send(3);
        settle().await;
        turn(&mut service);
        let [removed, continuing] = [&mut first, &mut second].map(|inbox| {
            let next = inbox.try_receive().unwrap();
            assert_eq!(next.packet.position, 3);
            assert!(next.authority.is_live());
            assert!(inbox.try_receive().is_none());
            next.authority
        });
        // The second subscriber keeps the actor alive but no more packets
        // or new installs should be needed to free the first branch.
        host.submit(3, Input::Release(NonZeroU64::MIN), install)
            .unwrap();
        assert!(!removed.is_live());
        turn(&mut service);
        assert_eq!(removed.install_state(), InstallState::Revoked);
        assert!(continuing.is_live());
        stop.cancel();
    });
    result.unwrap();
}

#[test]
fn imported_refresh_follows_the_granted_source_not_its_packet_profile() {
    let publication =
        crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Data, "source");
    for refreshable in [false, true] {
        let emission = Emission::opaque(pulsebeam_proto::state::DataTrack {
            clock_rate: 90_000,
            refreshable,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(emission.wire_profile(), Emission::OPAQUE.wire_profile());
        let mut control = Control::new();
        let _driver = control.capture_publication_actor();
        let import = Import::new(&control, publication, emission, NonZeroU64::MIN, None).unwrap();
        assert_eq!(import.refresh().is_some(), refreshable);
        assert_eq!(
            import.independent(None).unwrap().refresh().is_some(),
            refreshable
        );
    }
}

#[test]
fn bounded_prefetch_keeps_siblings_moving_and_refusal_is_not_replayed() {
    let (control, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let (slow_sink, mut slow) = control.subscriber(ConnectionId::new(), None).unwrap();
    let (fast_sink, mut fast) = control.subscriber(ConnectionId::new(), None).unwrap();
    let publisher = actor.publisher(h264(), None).unwrap();
    let source = publisher.source();
    control
        .try_install(&source, &slow_sink, grant(&source, &slow_sink))
        .unwrap();
    control
        .try_install(&source, &fast_sink, grant(&source, &fast_sink))
        .unwrap();
    publisher.publish(packet(1, None));
    turn(&mut service);
    {
        let mut readable = pin!(slow.readable());
        assert_eq!(
            readable
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(true)
        );
    }
    let shared = fast.try_receive().unwrap().packet;
    // The consumer can hold one more deferred head outside this prefetch and ring.
    let last = 32;
    let signal = Arc::new(Signal(AtomicBool::new(false)));
    let waker = Waker::from(signal.clone());
    for position in 2..=last {
        publisher.publish(packet(position, None));
        signal.0.store(false, Ordering::Relaxed);
        assert!(
            pin!(&mut service)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert!(
            !signal.0.load(Ordering::Relaxed),
            "a full sink is not runnable work"
        );
        assert_eq!(
            fast.try_receive().unwrap().packet.position,
            u64::from(position)
        );
    }
    assert!(Arc::ptr_eq(&slow.try_receive().unwrap().packet, &shared));
    assert_eq!(shared.image.payload(), [0xff, 0x00, 0x17]);
    for position in 2..last {
        assert_eq!(
            slow.try_receive().unwrap().packet.position,
            u64::from(position)
        );
    }
    assert!(slow.try_receive().is_none());

    let (late_sink, mut late) = control.subscriber(ConnectionId::new(), None).unwrap();
    control
        .try_install(&source, &late_sink, grant(&source, &late_sink))
        .unwrap();
    publisher.publish(packet(last, None));
    turn(&mut service);
    assert!(slow.try_receive().is_none());
    assert!(fast.try_receive().is_none());
    assert!(late.try_receive().is_none());
    drop(fast);
    assert!(!fast_sink.is_live());
    publisher.publish(packet(last + 1, None));
    turn(&mut service);
    assert_eq!(
        slow.try_receive().unwrap().packet.position,
        u64::from(last + 1)
    );
    assert_eq!(
        late.try_receive().unwrap().packet.position,
        u64::from(last + 1)
    );
}

#[test]
fn expired_endpoint_grants_do_not_queue_media_for_a_future_renewal() {
    use crate::control::native::handoff;
    use pulsebeam_core::auth::AuthorizationExpiry;
    let expired = AuthorizationExpiry::from_unix_seconds(0);
    let valid = AuthorizationExpiry::from_unix_seconds(crate::clock::unix_now() + 3600);
    let endpoint = || {
        let (tx, rx) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        let (controller, endpoint) = handoff::pair(ConnectionId::new(), tx, valid);
        let owner = EndpointOwner {
            grant: EndpointGrant::Renewable(endpoint.execution_guard()),
            wake: Waker::noop().clone(),
        };
        (controller, owner, (rx, endpoint))
    };
    let (publishing, owner, _publisher_lifetime) = endpoint();
    let (receiving, viewer, _viewer_lifetime) = endpoint();
    let mut control = Control::new();
    let mut spawned = control.capture_publication_actor();
    let (port, _requests) = PublisherPort::pair(owner);
    let actor = control
        .publication_actor(publication(), Some(port))
        .unwrap();
    let mut driver = ManagedService::without_socket(spawned.try_recv().unwrap());
    let publisher = actor.publisher(h264(), None).unwrap();
    let source = publisher.source();
    let (sink, mut inbox) = control
        .subscriber(ConnectionId::new(), Some(viewer))
        .unwrap();
    let (sibling, mut other) = control.subscriber(ConnectionId::new(), None).unwrap();
    let held = control
        .try_install(&source, &sink, grant(&source, &sink))
        .unwrap();
    let _other = control
        .try_install(&source, &sibling, grant(&source, &sibling))
        .unwrap();
    turn(&mut driver);

    publishing.replace_grant(2, expired);
    let free = source.available_ingress();
    publisher.publish(packet(10, None));
    publisher.padding(11, Instant::now());
    assert_eq!(source.available_ingress(), free);
    publishing.replace_grant(3, valid);
    turn(&mut driver);
    assert!(inbox.try_receive().is_none() && other.try_receive().is_none());

    let (late, _late_inbox) = control.subscriber(ConnectionId::new(), None).unwrap();
    let pending = control
        .try_install(&source, &late, grant(&source, &late))
        .unwrap();
    publisher.publish(packet(12, None));
    publishing.replace_grant(4, expired);
    turn(&mut driver);
    assert!(inbox.try_receive().is_none() && other.try_receive().is_none());
    publishing.replace_grant(5, valid);
    assert_eq!(pending.install_state(), InstallState::Refused);

    receiving.replace_grant(2, expired);
    assert!(!held.is_live_at(crate::clock::unix_now()));
    assert!(
        control
            .try_install(&source, &sink, grant(&source, &sink))
            .is_none()
    );
    publisher.publish(packet(13, None));
    turn(&mut driver);
    assert_eq!(other.try_receive().unwrap().packet.position, 13);
    receiving.replace_grant(3, valid);
    assert!(inbox.try_receive().is_none());
    publisher.publish(packet(14, None));
    turn(&mut driver);
    assert_eq!(inbox.try_receive().unwrap().packet.position, 14);
    assert_eq!(other.try_receive().unwrap().packet.position, 14);
}

#[test]
fn encodings_share_one_actor_but_retire_independently() {
    let mut control = Control::new();
    let mut spawned = control.capture_publication_actor();
    let expiry = pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds;
    let now = crate::clock::unix_now();
    let (tx, _rx) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
    let (controller, endpoint) =
        crate::control::native::handoff::pair(ConnectionId::new(), tx, expiry(now + 10));
    let (port, _requests) = PublisherPort::pair(EndpointOwner {
        grant: EndpointGrant::Renewable(endpoint.execution_guard()),
        wake: Waker::noop().clone(),
    });
    let actor = control
        .publication_actor(publication(), Some(port))
        .unwrap();
    let mut driver = ManagedService::without_socket(spawned.try_recv().unwrap());
    let low = actor.publisher(h264(), None).unwrap();
    let high = actor
        .publisher(Emission::new(Profile::H264, &[]).unwrap(), None)
        .unwrap();
    assert!(spawned.try_recv().is_err());

    let (sink, mut receiver) = control.subscriber(ConnectionId::new(), None).unwrap();
    let low_source = low.source();
    let high_source = high.source();
    let low_match = control
        .try_install(&low_source, &sink, grant(&low_source, &sink))
        .unwrap();
    let high_match = control
        .try_install(&high_source, &sink, grant(&high_source, &sink))
        .unwrap();
    low.publish(packet(10, None));
    high.publish(packet(10, None));
    turn(&mut driver);
    assert_ne!(low_match.id(), high_match.id());
    assert_eq!(
        receiver.try_receive().unwrap().authority.id(),
        low_match.id()
    );
    assert_eq!(
        receiver.try_receive().unwrap().authority.id(),
        high_match.id()
    );

    let media_binding = pulsebeam_core::fabric::wan::MediaBinding::new(
        Profile::H264,
        0,
        std::num::NonZeroU32::MIN,
        0,
    )
    .unwrap();
    let (mut wire, peer, template) =
        crate::link::wan_host::SendFixture::new(media_binding, Instant::now() + MAX_AGE);
    let tx = wire.publisher(peer, &template);
    let (result, mut receipt) = oneshot::channel();
    high_source.export(tx.clone(), result);
    turn(&mut driver);
    assert!(receipt.try_recv().unwrap());
    let permit = WritePermit {
        authority: high_match.clone(),
        parent: None,
        expires: None,
    };
    controller.replace_grant(1, expiry(now + 100));
    assert!(!high_match.is_live_at(now + 10));
    controller.replace_grant(2, expiry(now + 60));
    controller.replace_grant(1, expiry(now));
    assert!(low_match.is_live_at(now + 10));
    assert!(high_match.is_live_at(now + 59));
    assert!(!high_match.is_live_at(now + 60));
    assert!(permit.is_live() && tx.is_live());

    drop(low);
    assert!(!low_match.is_live());
    high.publish(packet(11, None));
    turn(&mut driver);
    let delivery = receiver.try_receive().unwrap();
    assert_eq!(delivery.packet.position, 11);
    assert!(delivery.authority.is_live());
    controller.replace_grant(3, expiry(now));
    assert!(!permit.is_live());
    assert!(!tx.is_live());
    controller.stop_execution();
    controller.replace_grant(4, expiry(now + 100));
    assert!(!permit.is_live());
    assert!(!tx.is_live());
    assert!(!high_source.authorized());
    assert!(!delivery.authority.is_live());
    drop(actor);
    drop(high);
    assert!(!delivery.authority.is_live());
    assert!(
        pin!(driver)
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    );
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn relay_admits_once_in_arrival_order_before_edge_reordering() {
    use pulsebeam_core::fabric::{FabricPacket, wan::MediaBinding};
    use std::num::{NonZeroU32, NonZeroUsize};
    let now = Instant::now();
    let (control, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let publisher = actor.publisher(h264(), None).unwrap();
    let source = publisher.source();
    let (sink, _viewer) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _grant = control
        .try_install(&source, &sink, grant(&source, &sink))
        .unwrap();
    let media_binding = MediaBinding::new(Profile::H264, 1, NonZeroU32::MIN, 4).unwrap();
    let (mut wire, peer, template) = crate::link::wan_host::SendFixture::with_capacity(
        media_binding,
        now + MAX_AGE,
        NonZeroUsize::MIN,
    );
    let install = |service: &mut ManagedService<Driver>, tx: &WanTx| {
        let (result, mut receipt) = oneshot::channel();
        source.export(tx.clone(), result);
        turn(service);
        assert!(receipt.try_recv().unwrap());
    };
    let first = wire.publisher(peer, &template);
    install(&mut service, &first);
    let send = |service: &mut ManagedService<Driver>, position: u32| {
        let image = FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: false,
                position: position.into(),
                timestamp: 7,
            },
            &[Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: &[0, 0, 7],
            }],
            bytes::Bytes::from_static(&[0x7c, 0x05, 0xaa]),
        )
        .unwrap()
        .with_target_count(1)
        .unwrap();
        publisher.publish(Packet::local(image, position.into(), now).into());
        turn(service);
    };
    for n in [100, 102, 101] {
        send(&mut service, n);
        assert_eq!(wire.take(), Some(n.into()));
    }
    send(&mut service, 103);
    send(&mut service, 104);
    assert_eq!(wire.take(), Some(103));
    first.retire_publisher();
    let replacement = wire.publisher(peer, &template);
    install(&mut service, &replacement);
    for n in [101, 104] {
        send(&mut service, n);
        assert_eq!(wire.take(), None);
    }
    for (n, expected) in [
        (10000, Some(10000)),
        (5904, None),
        (5905, Some(5905)),
        (5905, None),
        (102, None),
    ] {
        send(&mut service, n);
        assert_eq!(wire.take(), expected);
    }
    assert_eq!(Instant::now(), now);
}

#[test]
fn member_data_accepts_a_reordered_first_prefix_only_for_the_original_audience() {
    let key = crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Data, "topic");
    let (_control, actor, _driver) = Control::fixture(key);
    let source = actor
        .imported_publisher(Emission::OPAQUE, NonZeroU64::MIN, None)
        .unwrap();
    let mut history = History::default();
    let start = Instant::now();
    let mut observe = |n: u32, at: Instant, audience| {
        let image = OwnedPacket::new(
            Header {
                position: n.into(),
                marker: true,
                timestamp: 42,
                profile: Profile::Opaque,
            },
            &[],
            bytes::Bytes::from_static(b"fragment"),
        )
        .unwrap();
        let mut original = Packet::local(image, n.into(), at);
        original.remote = true;
        let mut frontier = Frontier {
            issued: audience,
            applied: audience,
            member: None,
        };
        let (projected, _, fill) = history
            .observe(
                &mut original.into(),
                &mut frontier,
                false,
                &source.origin().0,
                at,
            )
            .ok()?;
        Some((projected, fill, frontier.issued, frontier.applied))
    };
    let later = start + REORDER_WAIT;
    assert_eq!(observe(65_536, start, 1), Some((65_536, false, 1, 1)));
    assert_eq!(observe(65_535, later, 2), Some((65_535, true, 1, 1)));
    assert_eq!(observe(65_535, later, 2), None);
    assert_eq!(
        observe(65_535 - u32::try_from(REORDER_PACKETS).unwrap(), later, 2),
        None
    );
    assert_eq!(observe(65_534, start + MAX_AGE, 2), None);

    // An ordinary gap after the first record also remembers its own frontier.
    let next = start + MAX_AGE;
    assert_eq!(observe(65_538, next, 2), Some((65_538, false, 2, 2)));
    assert_eq!(
        observe(65_537, next + MAX_AGE, 3),
        Some((65_537, true, 2, 2))
    );
    let end = next + MAX_REPAIR_LIFETIME;
    assert_eq!(observe(65_540, end, 3), Some((65_540, false, 3, 3)));
    assert_eq!(observe(65_539, end + MAX_REPAIR_LIFETIME, 3), None);
}

#[test]
fn portable_data_keeps_the_inner_record_boundary_across_transit_and_local_fanout() {
    check_datagram_fanout(false);
    check_datagram_fanout(true);
}

fn check_datagram_fanout(layered: bool) {
    use crate::link::wan_host::SendFixture;
    use pulsebeam_core::fabric::{Extension, FabricPacket, Header, wan::MediaBinding};
    use pulsebeam_proto::state::{DataDelivery, DataTrack};

    let key = crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Data, "topic");
    let (control, actor, driver) = Control::fixture(key);
    let mut service = ManagedService::without_socket(driver);
    let facts = if layered {
        DataTrack {
            clock_rate: 90_000,
            dependency_descriptor: true,
            require_descriptor: true,
            ..Default::default()
        }
    } else {
        DataTrack::topic(DataDelivery::Ordered)
    };
    let emission = Emission::opaque(facts).unwrap();
    let publisher = actor.publisher(emission, None).unwrap();
    let source = publisher.source();
    let binding = MediaBinding::new(
        Profile::Opaque,
        1,
        std::num::NonZeroU32::MIN,
        emission.wire_profile().1,
    )
    .unwrap();
    let (mut wire, peer, template) = SendFixture::new(binding, Instant::now() + MAX_AGE);
    let writer = wire.publisher(peer, &template);
    let (result, mut receipt) = oneshot::channel();
    source.export(writer, result);
    let (sink, mut receiver) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _authority = control
        .try_install(&source, &sink, grant(&source, &sink))
        .unwrap();
    turn(&mut service);
    assert!(receipt.try_recv().unwrap());

    for (n, marker) in [(65535u32, false), (65536, true)] {
        let header = Header {
            position: n.into(),
            marker,
            timestamp: 77,
            profile: Profile::Opaque,
        };
        let dd = layered.then_some(Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: if marker {
                &[0x40, 0, 10]
            } else {
                &[0x80, 0, 10, 0x80, 0, 0x3b, 0x40, 0]
            },
        });
        let image = FabricPacket::new(
            header,
            dd.as_slice(),
            bytes::Bytes::from_static(b"fragment"),
        )
        .unwrap();
        let original: SharedPacket = Packet::local(image, n.into(), Instant::now()).into();
        publisher.publish_rtp(original.clone(), 42);
        turn(&mut service);
        let (position, forwarded) = wire.take_packet().unwrap();
        assert_eq!(position, u64::from(n));
        assert!(forwarded.header().marker);
        let dependencies = forwarded.dependencies().unwrap();
        if let Some(dd) = dd {
            assert_eq!(dependencies.bytes(), dd.value);
            assert_eq!(dependencies.count(), 1);
            let inconsistent = FabricPacket::new(
                forwarded.header(),
                &[Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: &[0xc0, 0, 11],
                }],
                forwarded.shared_payload(),
            )
            .unwrap();
            assert!(emission.client_image(&inconsistent).is_none());
        } else {
            assert_eq!(dependencies.count(), 0);
            assert_eq!(
                forwarded.payload().len(),
                12 + original.image.payload().len()
            );
        }
        let received = receiver.try_receive().unwrap();
        assert_eq!(received.packet.image.header(), header);
        assert_eq!(received.packet.image.payload(), original.image.payload());
        assert_eq!(emission.client_image(&forwarded).unwrap().header(), header);
        assert!(receiver.try_receive().is_none());
        assert!(wire.take().is_none());
    }
}

#[test]
fn local_viewers_share_one_peer_copy_even_with_a_saturated_sibling() {
    use crate::link::wan_host::SendFixture;
    use pulsebeam_core::fabric::wan::MediaBinding;
    use std::num::NonZeroU32;

    let (control, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let publisher = actor.publisher(h264(), None).unwrap();
    let source = publisher.source();
    let mut install = |label| {
        let binding =
            MediaBinding::new(Profile::H264, 1, NonZeroU32::new(label).unwrap(), 4).unwrap();
        let (mut wire, peer, template) = SendFixture::new(binding, Instant::now() + MAX_AGE);
        let writer = wire.publisher(peer, &template);
        let (result, mut receipt) = oneshot::channel();
        source.export(writer.clone(), result);
        turn(&mut service);
        assert!(receipt.try_recv().unwrap());
        (wire, writer)
    };
    let (mut blocked, _slow) = install(1);
    let (mut shared, _fast) = install(2);
    let mut viewers = Vec::new();
    for n in 1..=8 {
        let (sink, receiver) = control.subscriber(ConnectionId::new(), None).unwrap();
        let authority = control
            .try_install(&source, &sink, grant(&source, &sink))
            .unwrap();
        viewers.push((authority, receiver));
        turn(&mut service);
        let original = packet(n, None);
        publisher.publish(original.clone());
        turn(&mut service);
        assert_eq!(shared.take(), Some(u64::from(n)));
        assert_eq!(shared.take(), None);
        for (_, viewer) in &mut viewers {
            assert!(Arc::ptr_eq(
                &viewer.try_receive().unwrap().packet,
                &original
            ));
            assert!(viewer.try_receive().is_none());
        }
    }
    assert_eq!(blocked.take(), Some(1));
    assert_eq!(blocked.take(), None);
}

#[test]
fn sibling_demand_prunes_one_shared_egress_without_attachment_translation() {
    use crate::fabric::target_demand::{MAX_LEASE, Projection, Update};
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate, MAX_DD_LEN,
            TemplateDependencyStructure,
            evidence::{DecodeTarget, ProjectionContext},
        },
        fabric::{FabricPacket, wan::MediaBinding},
    };
    use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

    let now = Instant::now();
    let dd = ExtensionKind::DependencyDescriptor;
    let emission = Emission::new(Profile::Av1, &[dd])
        .unwrap()
        .with_required_av1_dd()
        .unwrap();
    let media_binding = MediaBinding::new(Profile::Av1, 1, NonZeroU32::MIN, dd.bit()).unwrap();
    let (mut wire, peer, template) = crate::link::wan_host::SendFixture::with_capacity(
        media_binding,
        now + MAX_LEASE * 2,
        NonZeroUsize::new(4).unwrap(),
    );
    let (_, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let publisher = actor.publisher(emission, None).unwrap();
    let install = |service: &mut ManagedService<Driver>, tx: &WanTx| {
        let (result, mut receipt) = oneshot::channel();
        publisher.source().export(tx.clone(), result);
        turn(service);
        assert!(receipt.try_recv().unwrap());
    };
    let tx = wire.publisher(peer, &template);
    install(&mut service, &tx);

    let mut writer = DependencyDescriptorWriter::new();
    let base = FrameDependencyTemplate {
        dtis: [Switch, Switch].into_iter().collect(),
        ..Default::default()
    };
    let enhancement = FrameDependencyTemplate {
        temporal_id: 1,
        dtis: [NotPresent, Switch].into_iter().collect(),
        ..Default::default()
    };
    let mut ingest =
        |service: &mut ManagedService<Driver>, position: u16, offset, attach: bool, upper: bool| {
            let descriptor = DependencyDescriptor {
                start_of_frame: true,
                end_of_frame: true,
                template_id: offset + u8::from(upper),
                frame_number: position,
                attached_structure: attach.then(|| {
                    Box::new(TemplateDependencyStructure {
                        template_id_offset: offset,
                        decode_target_count: 2,
                        templates: [base.clone(), enhancement.clone()].into_iter().collect(),
                        ..Default::default()
                    })
                }),
                frame_dependencies: if upper {
                    enhancement.clone()
                } else {
                    base.clone()
                },
                ..Default::default()
            };
            let mut raw = [0; MAX_DD_LEN];
            let mut descriptor = descriptor;
            descriptor.fields.set_custom_dtis(!attach);
            let len = writer.write(&descriptor, &mut raw).unwrap();
            let packet = FabricPacket::new(
                Header {
                    profile: Profile::Av1,
                    marker: true,
                    position: u32::from(position).into(),
                    timestamp: u32::from(position) * 3000,
                },
                &[Extension {
                    kind: dd,
                    value: &raw[..len],
                }],
                bytes::Bytes::from_static(b"opaque"),
            )
            .unwrap()
            .with_target_count(2)
            .unwrap();

            let packet: SharedPacket = Packet::local(packet, position.into(), now).into();
            if position == 100 {
                publisher.publish(packet.clone());
            }
            publisher.publish(packet);
            turn(service);
        };
    let viewer = |attachment, target| {
        Projection::viewer(
            ProjectionContext {
                attachment,
                active_targets: 0b11,
            },
            DecodeTarget::new(target).unwrap(),
            None,
            None,
        )
    };
    let lease = |generation, projection| VersionedUpdate {
        generation: NonZeroU64::new(generation).unwrap(),
        update: Update::Lease {
            projection,
            expires: now + MAX_LEASE,
        },
    };

    ingest(&mut service, 100, 5, true, false);
    assert_eq!(wire.take(), Some(100));
    assert_eq!(wire.take(), None);
    let mut downstream = Control::new();
    let mut spawned = downstream.capture_publication_actor();
    let import = Import::new(&downstream, publication(), emission, NonZeroU64::MIN, None).unwrap();
    let mut viewers = ManagedService::without_socket(spawned.try_recv().unwrap());
    let source = import.publisher().source();
    let subscribe = || {
        let (sink, receiver) = downstream.subscriber(ConnectionId::new(), None).unwrap();
        let authority = downstream
            .try_install(&source, &sink, grant(&source, &sink))
            .unwrap();
        assert!(authority.samples_viewer());
        (authority, receiver)
    };
    let (base_match, _base) = subscribe();
    let (upper_match, _upper) = subscribe();
    turn(&mut viewers);
    let low = viewer(100, 0);
    let parent = tx.cutoff().id();
    let scoped = |projection| {
        Some(Viewer {
            parent: Some(parent),
            projection,
        })
    };
    base_match.publish_viewer(scoped(low));
    upper_match.publish_viewer(scoped(viewer(100, 1)));
    let mut sample = import.sample(parent);
    turn(&mut viewers);
    let both = sample.try_recv().unwrap().unwrap();
    assert_eq!(both, low.union(viewer(100, 1)));
    tx.update_demand(lease(1, both));
    ingest(&mut service, 101, 5, false, true);
    assert_eq!(
        wire.take(),
        Some(101),
        "the upper sibling still needs this frame"
    );

    let mut unrelated = import.sample(template.cutoff().id());
    turn(&mut viewers);
    assert_eq!(unrelated.try_recv().unwrap(), Some(Projection::Whole));
    let mut sample = import.sample(parent);
    upper_match.revoke();
    turn(&mut viewers);
    let remaining = sample.try_recv().unwrap().unwrap();
    assert_eq!(remaining, low, "cutoff precedes queued retirement");
    tx.update_demand(lease(2, remaining));
    tx.update_demand(lease(1, Projection::Whole));
    ingest(&mut service, 102, 5, false, true);
    assert_eq!(wire.take(), None);
    ingest(&mut service, 103, 5, false, false);
    assert_eq!(wire.take_projection(), Some((103, 103)));

    ingest(&mut service, 104, 5, true, false);
    ingest(&mut service, 105, 5, false, true);
    assert_eq!(wire.take(), Some(104));
    assert_eq!(wire.take(), None, "a repeated template preserves demand");

    ingest(&mut service, 106, 8, true, false);
    ingest(&mut service, 107, 8, false, true);
    assert_eq!(wire.take_projection(), Some((106, 106)));
    assert_eq!(
        wire.take(),
        None,
        "an explicit vector needs no template history"
    );

    let changed = viewer(104, 0);
    tx.update_demand(lease(3, changed));
    ingest(&mut service, 108, 8, false, true);
    assert_eq!(wire.take(), None);
    tx.retire_publisher();
    let replacement = wire.publisher(peer, &template);
    install(&mut service, &replacement);
    tx.update_demand(lease(4, changed));
    ingest(&mut service, 109, 8, false, true);
    assert_eq!(
        wire.take_projection(),
        Some((109, 109)),
        "replacement starts without old demand or held packets"
    );
    replacement.update_demand(lease(1, changed));
    replacement.update_demand(VersionedUpdate {
        generation: NonZeroU64::new(2).unwrap(),
        update: Update::Withdraw,
    });
    replacement.update_demand(lease(1, changed));
    ingest(&mut service, 110, 8, false, true);
    assert_eq!(wire.take(), None, "withdrawal stops the branch");
    assert_eq!(wire.take(), None);
}

#[cfg(feature = "sim")]
#[test]
fn partial_fanout_keeps_its_frontier_and_pending_revoke_across_workers() {
    use pulsebeam_runtime::testing::{MoveStamp, Runnable};
    let (control, actor, driver) = Control::fixture(publication());
    let mut service = Runnable::initial(1, 0, Box::pin(ManagedService::without_socket(driver)), ());
    let publisher = actor
        .publisher(Emission::new(Profile::H264, &[]).unwrap(), None)
        .unwrap();
    let source = publisher.source();
    let mut branches = (0..=FANOUT_BATCH)
        .map(|_| {
            let (sink, subscriber) = control.subscriber(ConnectionId::new(), None).unwrap();
            let authority = control
                .try_install(&source, &sink, grant(&source, &sink))
                .unwrap();
            (authority, sink, subscriber)
        })
        .collect::<Vec<_>>();
    let media_binding = pulsebeam_core::fabric::wan::MediaBinding::new(
        Profile::H264,
        0,
        std::num::NonZeroU32::MIN,
        0,
    )
    .unwrap();
    let (mut wire, peer, tx) =
        crate::link::wan_host::SendFixture::new(media_binding, Instant::now() + MAX_AGE);
    let install = |tx| {
        let (result, receipt) = oneshot::channel();
        source.export(tx, result);
        receipt
    };
    let tx = wire.publisher(peer, &tx);
    let mut installed = install(tx.clone());
    publisher.padding(2, Instant::now());
    publisher.publish(packet(1, None));
    publisher.publish(packet(3, None));
    turn(service.future_mut());
    let outbound = service
        .depart(
            MoveStamp {
                id: 1,
                source: 0,
                destination: 1,
                generation: 1,
            },
            (),
        )
        .unwrap();
    assert!(installed.try_recv().unwrap());
    assert_eq!(wire.take(), Some(1), "peer dispatch precedes edge ordering");
    tx.retire_publisher();
    let replacement = wire.publisher(peer, &tx);
    let mut replaced = install(replacement.clone());
    let ((old, sink, subscriber), visited) = branches.split_last_mut().unwrap();
    let (pending, dispatched) = visited.split_last_mut().unwrap();
    for (_, _, receiver) in dispatched {
        assert_eq!(receiver.try_receive().unwrap().packet.position, 1);
    }
    assert!(pending.2.try_receive().is_none());
    assert!(subscriber.try_receive().is_none());
    old.revoke();
    let successor = control
        .try_install(&source, sink, grant(&source, sink))
        .unwrap();
    // Roll back with a pending revoke and a prefetched packet. Move the
    // next partial fanout without another input or an install replay.
    let mut service = outbound.rollback().unwrap().install(0, true).unwrap();
    turn(service.future_mut());
    assert_eq!(successor.install_state(), InstallState::Installed);
    assert!(replaced.try_recv().unwrap());
    assert_eq!(pending.2.try_receive().unwrap().packet.position, 1);
    let mut adopted = service
        .depart(
            MoveStamp {
                id: 1,
                source: 0,
                destination: 1,
                generation: 2,
            },
            (),
        )
        .unwrap()
        .install(1, true)
        .unwrap();
    let service = adopted.future_mut();
    turn(service);
    assert!(wire.take().is_none());
    assert!(subscriber.try_receive().is_none());
    for (_, _, visited) in visited {
        assert_eq!(visited.try_receive().unwrap().packet.position, 3);
        assert!(visited.try_receive().is_none());
    }
    publisher.publish(packet(4, None));
    turn(service);
    turn(service);
    let delivery = subscriber.try_receive().unwrap();
    assert_eq!(delivery.authority.id(), successor.id());
    assert_eq!(delivery.packet.position, 4);
    assert_eq!(wire.take(), Some(4));
    assert!(wire.take().is_none());
    drop(publisher);
    assert!(!replacement.is_live());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn reordered_primary_only_fills_a_live_hole_for_continuous_matches() {
    let (control, actor, driver) = Control::fixture(publication());
    let (signal, mut refresh) = RefreshInbox::channel(Waker::noop().clone(), true, false, false);
    let publisher = actor.publisher(h264(), Some(signal)).unwrap();
    let source = publisher.source();
    let install = |sink: &Sink| {
        control
            .try_install(&source, sink, grant(&source, sink))
            .unwrap()
    };
    let (sink, mut stable) = control.subscriber(ConnectionId::new(), None).unwrap();
    let (other, mut replaced) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _live = install(&sink);
    let old = install(&other);

    let mut service = ManagedService::without_socket(driver);
    publisher.publish(packet(65_534, Some(&[0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0])));
    publisher.publish(packet(65_536, Some(&[0xc0, 0, 12])));
    turn(&mut service);
    assert!(stable.try_receive().unwrap().dd.is_some());
    assert!(replaced.try_receive().unwrap().dd.is_some());
    assert!(stable.try_receive().is_none());

    old.revoke();
    let successor = install(&other);
    publisher.publish(packet(65_535, Some(&[0xc0, 0, 11])));
    publisher.publish(packet(65_535, Some(&[0xc0, 0, 11])));
    publisher.publish(packet(65_537, Some(&[0xc0, 0, 13])));
    turn(&mut service);
    assert!(successor.is_live());
    for frame in 11..=13 {
        let delivery = stable.try_receive().unwrap();
        assert_eq!(delivery.dd.unwrap().frame, frame);
    }
    assert!(stable.try_receive().is_none());
    assert_eq!(replaced.try_receive().unwrap().packet.position, 65_537);
    assert!(replaced.try_receive().is_none());
    assert!(refresh.take(0, || false));
    assert!(!refresh.take(0, || false));

    // With no more input, settle the missing position on the actor deadline.
    let start = Instant::now();
    publisher.publish(packet(65_539, Some(&[0xc0, 0, 15])));
    pulsebeam_runtime::select! {
        result = &mut service => panic!("publication stopped: {result:?}"),
        ready = pulsebeam_runtime::time::timeout(MAX_AGE, stable.readable()) => assert!(ready.unwrap()),
    }
    assert_eq!(
        Instant::now().saturating_duration_since(start),
        REORDER_WAIT
    );
    let released = stable.try_receive().unwrap();
    assert_eq!(released.packet.position, 65_539);
    assert!(released.dd.is_none());
    assert!(refresh.take(0, || false));
    publisher.publish(packet(65_538, Some(&[0xc0, 0, 14])));
    turn(&mut service);
    assert!(stable.try_receive().is_none());

    // A whole stream has no metadata to signal reordering. One missing
    // primary cannot consume the reorder budget and drop the rest of a burst.
    let burst = u32::try_from(REORDER_PACKETS).unwrap();
    let mut head = 65_540;
    for fill_hole in [true, false] {
        for position in head + 1..=head + burst {
            publisher.publish(packet(position, None));
        }
        for _ in 0..REORDER_PACKETS.div_ceil(INGRESS_BATCH) {
            turn(&mut service);
        }
        assert!(stable.try_receive().is_none());
        let overflow = head + burst + 1;
        publisher.publish(packet(if fill_hole { head } else { overflow }, None));
        assert!(IngressSlot::acquire(&source).is_none());
        let first = if fill_hole { head } else { head + 1 };
        for position in first..=first + burst {
            turn(&mut service);
            assert_eq!(
                stable.try_receive().unwrap().packet.position,
                u64::from(position)
            );
        }
        assert!(stable.try_receive().is_none());
        assert!(!refresh.take(0, || false));
        head = first + burst + 1;
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn imported_repairs_retain_their_original_parent_and_deadline() {
    let (control, actor, driver) = Control::fixture(publication());
    let publisher = actor
        .imported_publisher(h264(), NonZeroU64::MIN, None)
        .unwrap();
    let source = publisher.source();
    let install = |sink: &Sink| {
        control
            .try_install(&source, sink, grant(&source, sink))
            .unwrap()
    };
    let (sink, mut stable) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _live = install(&sink);
    let mut service = ManagedService::without_socket(driver);
    let head = 100u32;

    // An matching SSRC on a replacement binding cannot renew a held image.
    use pulsebeam_core::fabric::wan::MediaBinding;
    use pulsebeam_link::LinkControl;
    let mut link = LinkControl::new().unwrap();
    let media_binding = MediaBinding::new(Profile::H264, 0, std::num::NonZeroU32::MIN, 0).unwrap();
    let association = link.reserve_network_id().unwrap();
    let imported = |position, cutoff, age: std::time::Duration| {
        let local = packet(position, None);
        Packet::imported(
            local.image.clone(),
            local.position,
            local.arrival,
            Parent {
                hop_position: 0,
                ingress: pulsebeam_link::FabricIngress {
                    association,
                    key: pulsebeam_link::NodeRouteKey::from_bytes(
                        media_binding.ssrc().get().to_be_bytes(),
                    ),
                },
                media_binding,
                path: crate::link::wan_host::ReceiveGate::fixture(cutoff),
                expires: local.arrival + age,
                capture: None,
                domain: crate::fabric::InputDomain::Full,
            },
        )
        .into()
    };
    let first = link.reserve_wan_binding(association).unwrap();
    let local = actor.publisher(h264(), None).unwrap();
    let (local_sink, mut local_inbox) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _local = control
        .try_install(
            &local.source(),
            &local_sink,
            grant(&local.source(), &local_sink),
        )
        .unwrap();
    let original: SharedPacket = imported(head - 1, first.clone(), MAX_AGE);
    local.publish(original.clone());
    publisher.publish(packet(head - 1, None));
    turn(&mut service);
    assert!(local_inbox.try_receive().is_none());
    assert!(stable.try_receive().is_none());

    publisher.publish(original);
    turn(&mut service);
    assert_eq!(
        stable.try_receive().unwrap().packet.position,
        u64::from(head - 1)
    );
    publisher.publish(imported(head + 1, first.clone(), MAX_AGE));
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    link.unbind(first.id());
    let parent = link.reserve_wan_binding(association).unwrap();
    publisher.publish(imported(head, parent.clone(), MAX_AGE));
    turn(&mut service);
    assert_eq!(
        stable.try_receive().unwrap().packet.position,
        u64::from(head)
    );
    assert!(stable.try_receive().is_none());

    let short = std::time::Duration::from_millis(1);
    publisher.publish(imported(head + 2, parent.clone(), short));
    turn(&mut service);
    pulsebeam_runtime::time::sleep(short).await;
    publisher.publish(imported(head + 1, parent.clone(), MAX_AGE));
    turn(&mut service);
    assert_eq!(
        stable.try_receive().unwrap().packet.position,
        u64::from(head + 1)
    );
    assert!(stable.try_receive().is_none());

    // The same earlier lease applies to an on-time fill, before the reorder timer.
    let ahead = imported(head + 3, parent.clone(), short);
    let early = ahead.live_deadline();
    publisher.publish(ahead);
    turn(&mut service);
    publisher.publish(imported(head + 2, parent.clone(), MAX_AGE));
    turn(&mut service);
    for position in [head + 2, head + 3] {
        let packet = stable.try_receive().unwrap().packet;
        assert_eq!(packet.position, u64::from(position));
        assert_eq!(packet.live_deadline(), early);
    }
    let head = head + 2;
    let lease = MAX_AGE * 2;
    let mut high = imported(head + 3, parent.clone(), lease);
    Arc::get_mut(&mut high).unwrap().image =
        packet(head + 3, Some(&[0xc0, 0, 31, 0x80, 0, 0x3b, 0x40, 0]))
            .image
            .clone();
    let hole_expires = high.parent().unwrap().expires;
    publisher.publish(high);
    turn(&mut service);
    let (late_sink, mut late) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _late_match = install(&late_sink);
    // Repeating the preceding primary on a new binding cannot join the open gap.
    let unrelated = link.reserve_wan_binding(association).unwrap();
    publisher.publish(imported(head + 1, unrelated.clone(), MAX_AGE));
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    publisher.publish(imported(head + 2, unrelated.clone(), MAX_AGE));
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    pulsebeam_runtime::time::sleep(REORDER_WAIT).await;
    turn(&mut service);
    assert_eq!(
        stable.try_receive().unwrap().packet.position,
        u64::from(head + 3)
    );

    // An equal position on the newly installed base is not the full path's
    // missing packet. It still establishes the protected DD context.
    let base = link.reserve_wan_binding(association).unwrap();
    let protected = |position, raw: &[u8]| {
        let mut image = imported(position, base.clone(), MAX_AGE);
        let input = Arc::get_mut(&mut image).unwrap();
        input.image = packet(position, Some(raw)).image.clone();
        let protection = input.parent.as_mut().unwrap();
        protection.domain = InputDomain::Protected;
        image
    };
    publisher.publish(protected(head + 2, &[0xc0, 0, 30, 0x80, 0, 0x3b, 0x40, 0]));
    publisher.publish(protected(head + 3, &[0xc0, 0, 31]));
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    assert!(late.try_receive().is_none());

    // The base sequence is compact even when the DD frame number jumps.
    publisher.publish(protected(head + 4, &[0xc0, 0, 34]));
    turn(&mut service);
    for inbox in [&mut stable, &mut late] {
        let next = inbox.try_receive().unwrap();
        assert_eq!(next.packet.position, u64::from(head + 4));
        assert_eq!(next.projected, u64::from(head + 4));
        assert_eq!(
            next.dd.unwrap().qualified.structure_sequence,
            u64::from(head + 2)
        );
    }

    publisher.publish(imported(head + 2, unrelated.clone(), short));
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    // A lease renewed during the gap cannot extend its lifetime.
    pulsebeam_runtime::time::sleep(MAX_AGE).await;
    let renewed = imported(head + 2, parent.clone(), lease);
    assert!(renewed.parent().unwrap().expires > hole_expires);
    publisher.publish(renewed);
    turn(&mut service);
    let repair = stable.try_receive().unwrap();
    publisher.publish(imported(head + 2, parent, short));
    turn(&mut service);
    assert!(repair.fills_hole);
    assert_eq!(repair.packet.position, u64::from(head + 2));
    assert_eq!(repair.packet.parent().unwrap().expires, hole_expires);
    assert_eq!(repair.projected, repair.packet.position);
    assert!(stable.try_receive().is_none());
    assert!(late.try_receive().is_none());
}

#[test]
fn duplicate_and_late_revocation_never_fence_the_successor() {
    let (control, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let (signal, mut refresh) = RefreshInbox::channel(Waker::noop().clone(), true, false, false);
    let publisher = actor.publisher(h264(), Some(signal)).unwrap();
    let source = publisher.source();
    let (sink, mut subscriber) = control.subscriber(ConnectionId::new(), None).unwrap();
    assert!(
        control
            .try_install(&source, &sink, Grant::new(sink.connection, publication()))
            .is_none()
    );
    assert!(
        control
            .try_install(
                &source,
                &sink,
                Grant::new(ConnectionId::new(), source.0.publication)
            )
            .is_none()
    );
    let grant = grant(&source, &sink);
    let original = control.try_install(&source, &sink, grant.clone()).unwrap();
    // The same numerical allocation in another authority domain is unrelated.
    let (other, other_actor, _driver) = Control::fixture(source.0.publication);
    let other_publisher = other_actor.publisher(h264(), None).unwrap();
    let other_source = other_publisher.source();
    let (other_sink, _receiver) = other.subscriber(sink.connection, None).unwrap();
    let other_match = other
        .try_install(&other_source, &other_sink, grant.clone())
        .unwrap();
    assert_eq!(original.id(), other_match.id());
    assert!(!original.covers(&other_source, &grant));
    assert!(
        control
            .try_install(&source, &other_sink, grant.clone())
            .is_none()
    );
    assert!(
        control
            .try_install(&other_source, &sink, grant.clone())
            .is_none()
    );
    let duplicate = control.try_install(&source, &sink, grant.clone()).unwrap();
    assert_eq!(original.install_state(), InstallState::Pending);
    assert!(!original.is_live());
    publisher.publish(packet(1, None));
    turn(&mut service);
    assert_eq!(original.install_state(), InstallState::Installed);
    assert_eq!(duplicate.install_state(), InstallState::Refused);
    assert!(refresh.take(0, || false));
    original.request_refresh();
    assert!(!refresh.take(0, || true));
    original.request_refresh();
    assert!(refresh.take(0, || false));
    assert!(!refresh.take(0, || false));
    original.request_refresh();
    assert!(!refresh.take(0, || true));
    let held = subscriber.try_receive().unwrap();
    assert_eq!(held.authority.id(), original.id());
    assert!(subscriber.try_receive().is_none());

    // Enqueue a replacement first; the following old retirement record must
    // not remove the new match that the driver has installed for the pair.
    let replacement = control.try_install(&source, &sink, grant.clone()).unwrap();
    // Leave an old request in the slot until the new installation asks for entry.
    original.request_refresh();
    original.revoke();
    assert!(!held.authority.is_live());
    publisher.publish(packet(2, None));
    turn(&mut service);
    assert!(replacement.is_live());
    assert_ne!(replacement.id(), held.authority.id());
    original.request_refresh();
    assert!(refresh.take(0, || false));
    assert!(!refresh.take(0, || false));
    replacement.request_refresh();
    assert!(!refresh.take(0, || true));
    assert_eq!(
        subscriber.try_receive().unwrap().authority.id(),
        replacement.id()
    );

    drop(publisher);
    assert!(!source.is_live());
    assert!(!replacement.is_live());
    assert!(!refresh.take(0, || false));
    assert!(control.try_install(&source, &sink, grant.clone()).is_none());
    let successor = actor.publisher(h264(), None).unwrap();
    assert_ne!(successor.source().0.key, source.0.key);
    let pending = control
        .try_install(&successor.source(), &sink, grant)
        .unwrap();
    drop(subscriber);
    assert!(!sink.is_live());
    turn(&mut service);
    assert_eq!(pending.install_state(), InstallState::Refused);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn revoke_fences_a_held_delivery_with_full_publication_ingress() {
    let id = crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Data, "topic");
    let (control, actor, driver) = Control::fixture(id);
    let mut service = ManagedService::without_socket(driver);
    let limit = usize::from(pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES);
    let publisher = actor
        .create_publisher(Emission::OPAQUE, None, Some(0), limit, None)
        .unwrap();
    let record = |sequence: u32, bytes: usize| {
        Packet::local(
            pulsebeam_core::fabric::FabricPacket::new(
                Header {
                    profile: Profile::Opaque,
                    marker: true,
                    position: sequence.into(),
                    timestamp: 1_000,
                },
                &[],
                vec![7; bytes - pulsebeam_core::rtp_wire::RTP_HEADER_BYTES].into(),
            )
            .unwrap(),
            u64::from(sequence),
            Instant::now(),
        )
        .into()
    };
    let source = publisher.source();
    let (sink, mut subscriber) = control.subscriber(ConnectionId::new(), None).unwrap();
    let authority = control
        .try_install(&source, &sink, grant(&source, &sink))
        .unwrap();
    publisher.publish_rtp(record(1, limit + 1), 42);
    publisher.publish_rtp(record(1, limit), 42);
    turn(&mut service);
    assert!(subscriber.try_receive().is_none());
    publisher.publish_rtp(record(0, limit), 42);
    turn(&mut service);
    assert_eq!(subscriber.try_receive().unwrap().packet.position, 0);
    let held = subscriber.try_receive().unwrap();
    assert_eq!(held.packet.position, 1);
    assert_eq!(held.packet.image.rtp_plaintext_len(), limit);
    // Thirty-one queued or prefetched packets and one active fanout.
    for position in 2..=32 {
        publisher.publish_rtp(record(position, limit), 42);
    }
    assert!(IngressSlot::acquire(&source).is_none());
    authority.revoke();
    assert!(!held.authority.is_live());
    turn(&mut service);
    assert!(subscriber.try_receive().is_none());
}

#[test]
fn bounded_visits_and_exact_cutoffs_survive_full_lifecycle_and_branch_capacity() {
    let (control, actor, mut driver) = Control::fixture(publication());
    let publisher = actor.publisher(h264(), None).unwrap();
    let source = publisher.source();
    let sibling = actor.publisher(h264(), None).unwrap();
    let (sink, mut subscriber) = control.subscriber(ConnectionId::new(), None).unwrap();
    let install = |source: &Source, sink: &Sink| {
        control
            .try_install(source, sink, grant(source, sink))
            .unwrap()
    };
    let mut live = Vec::new();
    for _ in 0..MAX_BRANCHES - 1 {
        let (target, inbox) = control.subscriber(ConnectionId::new(), None).unwrap();
        live.push((install(&source, &target), inbox));
    }
    let last = install(&source, &sink);
    let overflow = install(&sibling.source(), &sink);
    driver.apply_changes();
    assert!(last.is_live());
    assert_eq!(driver.branches, 64);
    assert_eq!(overflow.install_state(), InstallState::Refused);
    for _ in 0..=MAX_BRANCHES {
        driver.sweep();
        if driver.sweep.is_none() {
            break;
        }
    }
    assert!(driver.sweep.is_none());
    assert!(!actor.lifecycle.dirty.load(Ordering::Acquire));
    assert_eq!(driver.branches, MAX_BRANCHES);
    for _ in 0..LIFECYCLE_RING.get() {
        install(&source, &sink);
    }
    assert!(
        control
            .try_install(&source, &sink, grant(&source, &sink))
            .is_none()
    );
    for (authority, _) in &live {
        authority.revoke();
        assert!(!authority.is_live());
    }
    assert!(actor.lifecycle.dirty.load(Ordering::Acquire));
    publisher.publish(packet(1, None));
    let Ingress::Media(input) = driver.packets.try_recv().unwrap() else {
        panic!("expected media");
    };
    let frontier = Frontier {
        member: input.slot.member,
        issued: input.slot.issued,
        applied: driver.frontier,
    };
    driver.forward(input, Instant::now(), frontier, false);
    for visited in (FANOUT_BATCH..=MAX_BRANCHES).step_by(FANOUT_BATCH) {
        let mut budget = FANOUT_BATCH;
        assert!(subscriber.try_receive().is_none());
        assert_eq!(driver.drain_fanout(&mut budget), visited == MAX_BRANCHES);
        assert_eq!(budget, 0);
    }
    assert_eq!(subscriber.try_receive().unwrap().authority.id(), last.id());
    driver.sweep();
    assert_eq!(driver.branches, MAX_BRANCHES - SWEEP_BATCH);
    drop(publisher);
    assert!(!last.is_live());
    for _ in 0..=MAX_BRANCHES {
        driver.sweep();
        if driver.sweep.is_none() && !actor.lifecycle.dirty.load(Ordering::Acquire) {
            break;
        }
    }
    assert!(driver.sweep.is_none());
    assert!(!driver.sources.contains_key(&source.0.key));
    assert_eq!(driver.branches, 0);
    driver.apply_changes();
    let fresh = install(&sibling.source(), &sink);
    let mut service = ManagedService::without_socket(driver);
    turn(&mut service);
    assert!(fresh.is_live());
}

struct Signal(AtomicBool);
impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn one_delivery_wakes_a_parked_subscriber() {
    let (control, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let publisher = actor.publisher(h264(), None).unwrap();
    let (sink, mut sub) = control.subscriber(ConnectionId::new(), None).unwrap();
    control
        .try_install(
            &publisher.source(),
            &sink,
            grant(&publisher.source(), &sink),
        )
        .unwrap();
    let signal = Arc::new(Signal(AtomicBool::new(false)));
    let waker = Waker::from(signal.clone());
    let mut cx = Context::from_waker(&waker);
    {
        let mut readable = pin!(sub.readable());
        assert!(readable.as_mut().poll(&mut cx).is_pending());
        publisher.publish(packet(1, None));
        turn(&mut service);
        assert!(signal.0.load(Ordering::Relaxed));
        assert_eq!(readable.as_mut().poll(&mut cx), Poll::Ready(true));
    }
    assert_eq!(sub.try_receive().unwrap().packet.position, 1);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn late_padding_releases_only_the_original_frontier_and_never_bridges_loss() {
    let (control, actor, driver) = Control::fixture(publication());
    let (signal, mut refresh) = RefreshInbox::channel(Waker::noop().clone(), true, false, false);
    let publisher = actor.publisher(h264(), Some(signal)).unwrap();
    let source = publisher.source();
    let (sink, mut stable) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _live = control
        .try_install(&source, &sink, grant(&source, &sink))
        .unwrap();
    let mut service = ManagedService::without_socket(driver);
    publisher.publish(packet(65_534, Some(&[0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0])));
    publisher.publish(packet(65_537, Some(&[0xc0, 0, 11])));
    turn(&mut service);
    assert!(stable.try_receive().unwrap().dd.is_some());
    assert!(stable.try_receive().is_none());
    assert!(refresh.take(0, || false));

    let (other, mut late) = control.subscriber(ConnectionId::new(), None).unwrap();
    let _later = control
        .try_install(&source, &other, grant(&source, &other))
        .unwrap();
    publisher.padding(65_536, Instant::now());
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    refresh.take(0, || false);
    publisher.padding(65_535, Instant::now());
    turn(&mut service);
    let delivered = stable.try_receive().unwrap();
    assert_eq!(delivered.packet.position, 65_537);
    assert_eq!(delivered.dd.unwrap().frame, 11);
    assert!(late.try_receive().is_none());
    assert!(!refresh.take(0, || false));

    publisher.padding(65_538, Instant::now());
    publisher.publish(packet(65_540, Some(&[0xc0, 0, 12])));
    turn(&mut service);
    assert!(stable.try_receive().is_none());
    pulsebeam_runtime::time::sleep(REORDER_WAIT).await;
    turn(&mut service);
    assert!(stable.try_receive().unwrap().dd.is_none());
    publisher.padding(65_539, Instant::now());
    publisher.publish(packet(65_541, Some(&[0xc0, 0, 13])));
    turn(&mut service);
    assert!(stable.try_receive().unwrap().dd.is_none());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn expired_or_refused_padding_cannot_close_a_gap() {
    for saturated in [false, true] {
        let (control, actor, driver) = Control::fixture(publication());
        let publisher = actor.publisher(h264(), None).unwrap();
        let source = publisher.source();
        let (sink, mut viewer) = control.subscriber(ConnectionId::new(), None).unwrap();
        let _live = control
            .try_install(&source, &sink, grant(&source, &sink))
            .unwrap();
        let mut service = ManagedService::without_socket(driver);
        publisher.publish(packet(100, Some(&[0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0])));
        turn(&mut service);
        assert!(viewer.try_receive().unwrap().dd.is_some());
        let capacity = source.available_ingress();
        if saturated {
            for position in 103..103 + u64::try_from(capacity).unwrap() {
                publisher.padding(position, Instant::now());
            }
            assert_eq!(source.available_ingress(), 0);
        }
        publisher.padding(101, Instant::now());
        turn(&mut service);
        if saturated {
            assert_eq!(source.available_ingress(), INGRESS_BATCH);
            for _ in 1..capacity.div_ceil(INGRESS_BATCH) {
                turn(&mut service);
            }
        } else {
            pulsebeam_runtime::time::sleep(MAX_AGE).await;
        }
        assert_eq!(source.available_ingress(), capacity);
        publisher.publish(packet(102, Some(&[0xc0, 0, 11])));
        turn(&mut service);
        assert!(viewer.try_receive().is_none());
        pulsebeam_runtime::time::sleep(REORDER_WAIT).await;
        turn(&mut service);
        let delivery = viewer.try_receive().unwrap();
        assert_eq!(delivery.packet.position, 102);
        assert!(delivery.dd.is_none());
    }
}

#[test]
fn credible_late_dd_invalidates_held_evidence_without_rewinding() {
    let (control, actor, driver) = Control::fixture(publication());
    let mut service = ManagedService::without_socket(driver);
    let publisher = actor.publisher(h264(), None).unwrap();
    let (sink, mut sub) = control.subscriber(ConnectionId::new(), None).unwrap();
    control
        .try_install(
            &publisher.source(),
            &sink,
            grant(&publisher.source(), &sink),
        )
        .unwrap();
    publisher.publish(packet(100, Some(&[0xc0, 0, 10, 0x80, 0, 0x3b, 0x40, 0])));
    turn(&mut service);
    let held = sub.try_receive().unwrap().dd.unwrap();
    assert_eq!(held.frame, 10);
    assert_eq!(held.qualified.structure_sequence, 100);
    publisher.publish(packet(98, Some(&[0xc0, 0, 10])));
    publisher.publish(packet(97, None));
    turn(&mut service);
    assert!(!held.proof.is_contradicted());
    assert!(sub.try_receive().is_none());

    publisher.publish(packet(99, Some(&[0x80, 0, 10, 0x80, 0, 0x3b, 0x40, 0])));
    turn(&mut service);
    assert!(held.proof.is_contradicted());
    assert!(sub.try_receive().is_none());
    publisher.publish(packet(101, Some(&[0xc0, 0, 11])));
    turn(&mut service);
    let next = sub.try_receive().unwrap();
    assert_eq!(next.packet.position, 101);
    let dd = next.dd.unwrap();
    assert_eq!(dd.frame, 11);
    assert_eq!(dd.qualified.structure_sequence, 100);
    assert!(!dd.proof.is_contradicted());
}
