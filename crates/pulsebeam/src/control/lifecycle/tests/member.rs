use super::*;
use crate::{
    cluster::fabric::{
        edge::{Change, Grant as EdgeGrant},
        provision::{Event, Id},
        routing::Output,
        session::fixture::loopback_pair,
    },
    entity::{SourceName, TrackPattern, TrackScope},
    fabric::{Control, Import, Packet, subscriber::Subscriber},
};
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_core::fabric::{FabricPacket, Header, Profile};
use pulsebeam_runtime::{
    rt::ManagedService,
    sync::{CancellationToken, Notify},
    time::{Instant, timeout},
};
use std::{cell::Cell, num::NonZeroU64, time::Duration};

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn canceled_and_refused_registrations_never_install_or_use_direct_ingress() {
    use crate::cluster::fabric::provision::{Refusal, tests::isolated};
    let (_, registry) = setup(&[(1, 1, 0)]);
    let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
    meta.connection_id = registry.get_endpoint(endpoint(1, 1)).unwrap().connection_id;
    let directory = tempfile::tempdir().unwrap();
    let host = isolated(directory.path(), meta.room.fabric_namespace())
        .await
        .unwrap();
    let local = Id(NonZeroU64::MIN);
    let registrar = host.registrar().unwrap();
    let (_control, actor, _driver) = Control::fixture(meta.id);
    let publisher = || {
        actor
            .publisher(Emission::new(Profile::Opus, &[]).unwrap(), None)
            .unwrap()
    };
    let pending = publisher();
    let refused = publisher();
    let source = |capability| LocalRtpSource {
        activity: None,
        capability,
        encoding: RtpSourceEncoding {
            primary: 1_u32.into(),
            rid: None,
            payload_type: 96_u8.into(),
        },
        name: crate::control::topology::named_track(&Track::audio(meta.clone()))
            .map(|name| name.in_project(meta.room.project)),
    };
    let lease = registrar.register(source(pending.source())).unwrap();
    assert!(!lease.active());
    while let Ok(canceled) = registrar.acquire(NonZeroU64::MIN, move |_| {
        Ok(EdgeGrant::observe(
            Selector::new(meta.room.fabric_namespace(), "**".into(), None)?,
            |_| true,
        ))
    }) {
        drop(canceled);
    }
    assert!(matches!(
        registrar.register(source(refused.source())),
        Err(Refusal::Full)
    ));
    for audio in [&pending, &refused] {
        let before = audio.origin().available_ingress();
        let image = FabricPacket::new(
            Header {
                position: 1_u32.into(),
                profile: Profile::Opus,
                marker: true,
                timestamp: 1,
            },
            &[],
            b"voice".as_slice(),
        )
        .unwrap()
        .copy_payload();
        audio.publish_rtp(Packet::local(image, 1, Instant::now()).into(), 1);
        assert_eq!(audio.origin().available_ingress(), before);
    }
    drop(lease);
    let driver = host.run(CancellationToken::new(), |_, e| panic!("{e:?}"));
    pulsebeam_runtime::pin!(driver);
    assert!(futures_lite::future::poll_once(&mut driver).await.is_none());
    assert!(pending.origin().worker().assigned().is_none());
    assert!(
        host.router(local)
            .unwrap()
            .declarations()
            .publisher(meta.id.publication_id())
            .is_none()
    );
    let replacement = publisher();
    let current = registrar.register(source(replacement.source())).unwrap();
    assert!(futures_lite::future::poll_once(&mut driver).await.is_none());
    assert!(current.active());
    drop(current);
    assert!(futures_lite::future::poll_once(&mut driver).await.is_none());
    assert!(
        host.router(local)
            .unwrap()
            .declarations()
            .publisher(meta.id.publication_id())
            .is_none()
    );
}

fn native_endpoint(
    registry: &mut RoomRegistry,
    seed: u8,
) -> (ConnectionId, crate::socket::endpoint::Inbox) {
    use crate::control::controller::{AuthorizationLease, ownership::ClaimRank};
    let connection = ConnectionId::new();
    let (control, changes) = crate::socket::endpoint::Control::pair();
    registry
        .commit_ranked_candidate(
            participant(seed),
            room(1),
            (
                crate::SocketBinding::new(
                    SocketId::try_from(usize::from(seed - 1)).unwrap(),
                    seed.into(),
                ),
                control,
                AuthorizationLease::fixture(room(1).into(), participant(seed))
                    .bind_owner(connection)
                    .unwrap(),
            ),
            ClaimRank::root(connection),
            SignalingProtocol::State,
            AuthorizationLease::fixture(room(1).into(), participant(seed)),
        )
        .unwrap();
    (connection, changes)
}

fn activity(
    inbox: &mut crate::socket::endpoint::Inbox,
    publication: PublicationKey,
    lifetime: crate::keys::PublicationLifetime,
) -> Option<bool> {
    let mut effects = inbox.effects();
    let (
        ParticipantEffect::LocalDemand {
            publication_id,
            active,
        },
        key,
    ) = effects.next()?
    else {
        panic!("unexpected publisher effect")
    };
    assert_eq!((publication_id, key), (publication, lifetime));
    assert!(effects.next().is_none());
    Some(active)
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn controller_subscriptions_install_only_after_member_admission_in_either_order() {
    use crate::socket::participants::EndpointChange;
    for viewer_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let room = room(1);
        let host =
            crate::cluster::fabric::provision::tests::isolated(dir.path(), room.fabric_namespace())
                .await
                .unwrap();
        let local = Id(NonZeroU64::MIN);
        let mut lifecycle = TrackLifecycle::with_publishers(Some(host.registrar().unwrap()));
        let mut registry = RoomRegistry::new();
        let (publisher, mut publisher_inbox) = native_endpoint(&mut registry, 1);
        let (viewer, mut changes) = native_endpoint(&mut registry, 2);
        let mut meta = track(TrackKind::Audio, 1, 1, "voice").meta().clone();
        meta.connection_id = publisher;
        lifecycle
            .publish(
                crate::control::native::fixture::audio_track(meta.clone()),
                &registry,
            )
            .unwrap();
        let (fabric, actor, driver) = Control::fixture(meta.id);
        let audio = actor
            .publisher(Emission::new(Profile::Opus, &[]).unwrap(), None)
            .unwrap();
        let subscribe = |lifecycle: &mut TrackLifecycle, reference| {
            let outcome = lifecycle
                .set_owned_subscription(
                    viewer,
                    crate::control::topology::OwnedSubscription {
                        subscriber: participant(2),
                        source_room: room,
                        lifetime: lifecycle.lifetime(meta.id),
                        reference,
                        track: meta.id,
                        enabled: true,
                    },
                    &registry,
                )
                .unwrap();
            assert!(!outcome.operations.iter().any(|op| matches!(
                op,
                TrackLifecycleOperation::Install { .. }
                    | TrackLifecycleOperation::ParticipantEffect {
                        effect: ParticipantEffect::LocalDemand { .. },
                        ..
                    }
            )));
        };
        if viewer_first {
            subscribe(&mut lifecycle, 1);
        }
        let ready = lifecycle
            .set_local_rtp_source_ready(
                &meta,
                RtpSourceEncoding {
                    primary: 1_u32.into(),
                    rid: None,
                    payload_type: 96_u8.into(),
                },
                audio.source(),
                &registry,
            )
            .unwrap();
        assert!(
            !ready
                .operations
                .iter()
                .any(|op| matches!(op, TrackLifecycleOperation::Install { .. }))
        );
        if !viewer_first {
            subscribe(&mut lifecycle, 1);
        }
        let lifetime = lifecycle.lifetime(meta.id);
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        let stop = CancellationToken::new();
        let refused = Cell::new(0);
        let output_refused = Cell::new(0);
        let denied = Cell::new(false);
        let enumerated = Cell::new(None);
        let run = host.run(stop.clone(), |_, event| match event {
            Event::Control(Output::Local(Change::Available(ticket)))
                if ticket.handle == NonZeroU64::MAX =>
            {
                assert!(enumerated.replace(Some(ticket)).is_none());
            }
            Event::Control(Output::Local(_) | Output::Publisher(..)) => {}
            Event::InterestRefused {
                error:
                    crate::cluster::fabric::routing::Error::Interest(
                        crate::cluster::fabric::interest::Error::Denied,
                    ),
                handle,
            } if handle.get() == u64::MAX - 1 => denied.set(true),
            Event::InterestRefused {
                error:
                    crate::cluster::fabric::routing::Error::Interest(
                        crate::cluster::fabric::interest::Error::Capacity,
                    ),
                ..
            } => refused.set(refused.get() + 1),
            Event::InterestRefused {
                error:
                    crate::cluster::fabric::routing::Error::Interest(
                        crate::cluster::fabric::interest::Error::OutputRefused,
                    ),
                ..
            } => output_refused.set(output_refused.get() + 1),
            other => panic!("{other:?}"),
        });
        pulsebeam_runtime::pin!(run);
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        // Holding the endpoint mailbox cannot start the publisher.
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        assert!(
            host.router(local)
                .unwrap()
                .demands()
                .upstream(meta.id.publication_id())
                .is_none()
        );
        let (sink, mut inbox) = fabric.subscriber(viewer, None).unwrap();
        let prepare = |changes: &mut crate::socket::endpoint::Inbox| {
            let Some(EndpointChange::Install {
                grant,
                source,
                input: crate::participant::DirectInput::Member(None, attempt),
            }) = changes.changes().next()
            else {
                panic!("missing member preparation");
            };
            assert!(changes.changes().next().is_none());
            assert!(attempt.grant().same_grant(&grant));
            assert_eq!(grant.cutoff().demand(), None);
            assert!(fabric.try_install(&source, &sink, grant.clone()).is_none());
            (grant, fabric.try_install_member(&source, &sink, attempt))
        };
        let (grant, authority) = prepare(&mut changes);
        let authority = authority.unwrap();
        assert!(!authority.is_live());
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        let mut service = ManagedService::without_socket(driver);
        crate::fabric::turn(&mut service);
        assert!(!authority.is_live());
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert!(authority.is_live());
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(true)
        );
        assert_eq!(grant.cutoff().demand(), Some(u32::MAX));
        assert!(lifecycle.is_current_fabric_grant(&grant));
        // No publication turn between admission and the first eligible packet.
        let image = FabricPacket::new(
            Header {
                position: 1u32.into(),
                profile: Profile::Opus,
                marker: true,
                timestamp: 1,
            },
            &[],
            b"voice".as_slice(),
        )
        .unwrap()
        .copy_payload();
        audio.publish_rtp(Packet::local(image, 1, Instant::now()).into(), 1);
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        crate::fabric::turn(&mut service);
        assert_eq!(
            inbox.try_receive().unwrap().packet.image.payload(),
            b"voice"
        );
        // One healthy output continues through both synchronous queue
        // refusal and asynchronous interest-capacity refusal.
        let registrar = host.registrar().unwrap();
        let observe = |n| {
            registrar.acquire(NonZeroU64::new(n).unwrap(), move |_| {
                Ok(EdgeGrant::observe(
                    Selector::new(room.fabric_namespace(), "other".into(), None)?,
                    |_| true,
                ))
            })
        };
        let other = Target {
            connection: viewer,
            receiver: Some(2),
        };
        // All three authorized selectors fit as a unit. Two overlap on
        // the publication, and none authorizes delivery.
        let grants: pulsebeam_core::auth::grants::GrantSet =
            serde_json::from_value(serde_json::json!([
                {"rooms":["*"],"allow":["discover"],"participant":"participant-1"},
                {"rooms":["*"],"allow":["discover"],"kind":"audio"},
                {"rooms":["*"],"allow":["discover"],"kind":"video"}
            ]))
            .unwrap();
        let discovery = grants.clone();
        let observers = registrar
            .acquire(NonZeroU64::MAX, move |scope| {
                Ok(TrackPattern::default().observe(
                    TrackScope::Project(room.project, scope),
                    None,
                    &discovery,
                    |_, _| true,
                )?)
            })
            .unwrap();
        let _forbidden = registrar
            .acquire(NonZeroU64::new(u64::MAX - 1).unwrap(), move |_| {
                Ok(TrackPattern::default().subscribe(
                    TrackScope::Room(room),
                    None,
                    &grants,
                    other,
                    1,
                    |_, _| true,
                )?)
            })
            .unwrap();
        while let Ok(canceled) = observe(u64::MAX) {
            drop(canceled);
        }
        subscribe(&mut lifecycle, 2);
        let (full, declined) = prepare(&mut changes);
        let declined = declined.unwrap();
        crate::fabric::turn(&mut service);
        assert_eq!(
            declined.install_state(),
            crate::fabric::InstallState::Refused
        );
        assert!(!full.is_live());
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(refused.get(), 0);
        assert!(denied.get());
        let ticket = enumerated.get().unwrap();
        assert_eq!(
            host.router(local)
                .unwrap()
                .edge()
                .resolve(ticket)
                .unwrap()
                .id,
            meta.id.publication_id()
        );
        subscribe(&mut lifecycle, 2);
        let (pending, candidate) = prepare(&mut changes);
        let candidate = candidate.unwrap();
        crate::fabric::turn(&mut service);
        assert!(!pending.same_grant(&full));
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(refused.get(), 1);
        assert!(!pending.is_live() && authority.is_live());
        assert_eq!(
            candidate.install_state(),
            crate::fabric::InstallState::Refused
        );
        assert_eq!(lifecycle.viewers(meta.id).count(), 1);
        assert!(changes.changes().next().is_none());
        drop(observers);
        assert!(host.router(local).unwrap().edge().resolve(ticket).is_none());
        subscribe(&mut lifecycle, 2);
        let (retry, reinstalled) = prepare(&mut changes);
        let reinstalled = reinstalled.unwrap();
        crate::fabric::turn(&mut service);
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert!(reinstalled.is_live());
        assert!(retry.is_live() && !retry.same_grant(&pending));
        assert!(!pending.is_live() && !full.is_live());
        lifecycle
            .unsubscribe_owned(room, viewer, 2, &registry)
            .unwrap();
        assert!(!retry.is_live() && authority.is_live());
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        let closed = lifecycle
            .unsubscribe_owned(room, viewer, 1, &registry)
            .unwrap();
        assert!(!closed.operations.iter().any(|op| matches!(
            op,
            TrackLifecycleOperation::ParticipantEffect {
                effect: ParticipantEffect::LocalDemand { .. },
                ..
            }
        )));
        assert!(!authority.is_live());
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert!(
            host.router(local)
                .unwrap()
                .demands()
                .upstream(meta.id.publication_id())
                .is_none()
        );
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(false)
        );
        // The publisher reserved an ordinal but the endpoint closed before
        // the member could activate it. No positive activity may escape.
        subscribe(&mut lifecycle, 1);
        let (revoked, reservation) = prepare(&mut changes);
        let reservation = reservation.unwrap();
        crate::fabric::turn(&mut service);
        assert_eq!(
            reservation.install_state(),
            crate::fabric::InstallState::Pending
        );
        reservation.revoke();
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(output_refused.get(), 1);
        assert!(!revoked.is_live());
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        assert!(
            host.router(local)
                .unwrap()
                .demands()
                .upstream(meta.id.publication_id())
                .is_none()
        );

        // Release before the member turn cancels even a reserved output.
        subscribe(&mut lifecycle, 1);
        let (released, canceled) = prepare(&mut changes);
        let canceled = canceled.unwrap();
        crate::fabric::turn(&mut service);
        lifecycle
            .unsubscribe_owned(room, viewer, 1, &registry)
            .unwrap();
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert!(!released.is_live());
        assert_eq!(
            canceled.install_state(),
            crate::fabric::InstallState::Refused
        );
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        subscribe(&mut lifecycle, 1);
        let (queued, waiting) = prepare(&mut changes);
        let waiting = waiting.unwrap();
        crate::fabric::turn(&mut service);
        assert!(futures_lite::future::poll_once(&mut run).await.is_none());
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(true)
        );
        assert!(queued.is_live());
        stop.cancel();
        run.await.unwrap();
        assert!(!queued.is_live());
        crate::fabric::turn(&mut service);
        assert!(!waiting.is_live());
        assert!(
            host.router(local)
                .unwrap()
                .demands()
                .upstream(meta.id.publication_id())
                .is_none()
        );
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(false)
        );
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn committed_audio_reaches_every_admitted_subscriber_over_one_protected_hop() {
    let mut registry = RoomRegistry::new();
    let (publisher, mut publisher_inbox) = native_endpoint(&mut registry, 1);
    let mut meta = track(TrackKind::Audio, 1, 1, "audio").meta().clone();
    meta.connection_id = publisher;
    let namespace = meta.room.fabric_namespace();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let [origin, leaf] = loopback_pair(
        dirs.each_ref().map(tempfile::TempDir::path),
        namespace.clone(),
        std::num::NonZeroUsize::new(crate::fabric::MAX_BRANCHES + 2).unwrap(),
        false,
    )
    .await
    .unwrap();
    let observer = NonZeroU64::MIN;
    let low = Id(NonZeroU64::MIN);
    let mut lifecycle = TrackLifecycle::with_publishers(Some(origin.registrar().unwrap()));
    lifecycle
        .publish(Track::audio(meta.clone()), &registry)
        .unwrap();
    let emission = Emission::new(Profile::Opus, &[]).unwrap();
    let (_publisher_control, actor, _publisher_driver) = Control::fixture(meta.id);
    let audio = actor.publisher(emission, None).unwrap();
    lifecycle
        .set_local_rtp_source_ready(
            &meta,
            RtpSourceEncoding {
                primary: 1_u32.into(),
                rid: None,
                payload_type: 96_u8.into(),
            },
            audio.source(),
            &registry,
        )
        .unwrap();
    let track = lifecycle
        .network_source(meta.room, meta.id, &registry)
        .unwrap();
    assert!(lifecycle.local_network_source(track).is_none());
    let lifetime = lifecycle.lifetime(meta.id);
    let high = Id(NonZeroU64::new(2).unwrap());
    let id = meta.id.publication_id();
    let mut control = Control::new();
    let mut launched = control.capture_publication_actor();
    let connections = [ConnectionId::new(), ConnectionId::new()];
    let [(a, mut first), (b, mut second)] =
        connections.map(|connection| control.subscriber(connection, None).unwrap());
    let visible = Cell::new(false);
    let discovered = std::cell::RefCell::new(None);
    let refused = Cell::new(None);
    let mask = Cell::new(0);
    let copies = Cell::new(0);
    let right_match = Cell::new(None);
    let extra_installed = Cell::new(0);
    let progress = Notify::new();
    let emit = |owner, event: Event<'_>| {
        match event {
            Event::Control(Output::Publisher(p, m)) => {
                assert_eq!((owner, p), (1, id));
                mask.set(m);
            }
            Event::Control(Output::Observed(_, items)) => copies.set(copies.get() + items.len()),
            Event::Control(Output::Local(change)) => match change {
                Change::Available(ticket) if ticket.handle == observer => {
                    let router = leaf.router(high).unwrap();
                    let published = router.edge().resolve(ticket).unwrap();
                    assert_eq!(published.id, id);
                    assert_eq!(published.key, "participant-1/audio/audio");
                    discovered.replace(Some(published.clone()));
                    visible.set(true);
                }
                Change::Unavailable(ticket) if ticket.handle == observer => visible.set(false),
                Change::Install(d) => {
                    if d.target.connection == connections[1] {
                        right_match.set(Some(d.selected));
                    } else if d.target.connection != connections[0] {
                        extra_installed.set(extra_installed.get() + 1);
                    }
                }
                Change::Incomplete(_) => panic!("unexpected incomplete view"),
                _ => {}
            },
            Event::InterestRefused {
                handle,
                error:
                    crate::cluster::fabric::routing::Error::Interest(
                        crate::cluster::fabric::interest::Error::OutputRefused,
                    ),
            } => refused.set(Some(handle.get())),
            other => panic!("unexpected member output: {other:?}"),
        }
        progress.notify_one();
    };
    let grants: pulsebeam_core::auth::grants::GrantSet =
        serde_json::from_value(serde_json::json!([{
            "rooms": ["*"],
            "allow": ["discover", "subscribe"],
            "participant": "participant-1",
            "kind": "audio",
            "label": "audio"
        }]))
        .unwrap();
    let send = |n: u32| {
        let image = FabricPacket::new(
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
        audio.publish_rtp(Packet::local(image, n.into(), Instant::now()).into(), 1);
    };
    let scenario = async {
        assert!(audio.origin().worker().claimed());
        let registrar = leaf.registrar().unwrap();
        let discovery = grants.clone();
        let observation = registrar
            .acquire(observer, move |scope| {
                Ok(TrackPattern::default().observe(
                    TrackScope::Project(meta.room.project, scope),
                    None,
                    &discovery,
                    |_, _| true,
                )?)
            })
            .unwrap();
        while !visible.get() {
            progress.notified().await;
        }
        assert_eq!(mask.get(), 0);
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        assert!(leaf.router(high).unwrap().demands().upstream(id).is_none());
        assert!(launched.try_recv().is_err());
        send(1);
        let remote = discovered.borrow().clone().unwrap();
        let name = SourceName::resolve(meta.room, &remote).unwrap();
        let subscribe = |n, connection: ConnectionId, sink: &crate::fabric::Sink, selection| {
            let grants = grants.clone();
            let remote = remote.clone();
            let factory = control.clone();
            let control = control.clone();
            let sink = sink.clone();
            registrar
                .acquire(NonZeroU64::new(n).unwrap(), move |_| {
                    TrackPattern {
                        kind: Some(name.kind),
                        participant: Some(name.participant),
                        track: Some(name.track_id),
                    }
                    .subscribe(
                        TrackScope::Room(name.room),
                        Some(meta.id),
                        &grants,
                        connection.into(),
                        selection,
                        |_, _| true,
                    )?
                    .with_import(
                        remote,
                        move |incarnation| {
                            Import::new(&factory, meta.id, emission, incarnation, None)
                        },
                        move |owner, cutoff| {
                            let grant = Subscriber::for_output(name.kind, cutoff);
                            control
                                .try_install(owner.publisher().origin(), &sink, grant)
                                .is_some()
                        },
                    )
                })
                .unwrap()
        };
        let left = subscribe(2, connections[0], &a, 1);
        let retired = ConnectionId::new();
        let (closed, inbox) = control.subscriber(retired, None).unwrap();
        drop(inbox);
        let rejected = subscribe(4, retired, &closed, 1);
        while refused.get() != Some(4) {
            progress.notified().await;
        }
        drop(rejected);
        let right = subscribe(3, connections[1], &b, 1);
        while right_match.get().is_none() {
            progress.notified().await;
        }
        // Hold the publication worker across more than a full lifecycle
        // batch. No admitted subscriber may miss the first original.
        let mut extra = Vec::new();
        for i in 2..crate::fabric::MAX_BRANCHES {
            let connection = ConnectionId::new();
            let (sink, inbox) = control.subscriber(connection, None).unwrap();
            extra.push((
                subscribe(u64::try_from(i).unwrap() + 3, connection, &sink, 1),
                inbox,
            ));
        }
        while extra_installed.get() != extra.len() || mask.get() != 1 {
            progress.notified().await;
        }
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(true)
        );
        let overflow = ConnectionId::new();
        let (sink, mut rejected_inbox) = control.subscriber(overflow, None).unwrap();
        let excess = subscribe(u64::MAX, overflow, &sink, 2);
        while refused.get() != Some(u64::MAX) {
            progress.notified().await;
        }
        drop(excess);
        assert_eq!(mask.get(), 1);
        let initial = leaf.router(high).unwrap().region().session(1).unwrap();
        let driver = launched.try_recv().unwrap();
        assert!(launched.try_recv().is_err());
        send(2);
        while copies.get() == 0 {
            progress.notified().await;
        }
        let mut service = ManagedService::without_socket(driver);
        pulsebeam_runtime::select! {
            result = &mut service => panic!("import ended: {result:?}"),
            ready = first.readable() => assert!(ready),
        }
        for (_, inbox) in &mut extra {
            pulsebeam_runtime::select! {
                result = &mut service => panic!("import ended: {result:?}"),
                ready = inbox.readable() => assert!(ready),
            }
        }
        assert!(rejected_inbox.try_receive().is_none());
        let receive = |inbox: &mut crate::fabric::Subscriber, n: u64| {
            let delivery = inbox.try_receive().unwrap();
            assert!(delivery.authority.is_live());
            assert_eq!(delivery.packet.position, n);
            assert_eq!(delivery.packet.image.payload(), b"voice");
            assert!(delivery.packet.image.wan_received_bytes().is_some());
            assert!(inbox.try_receive().is_none());
            delivery.authority
        };
        let held = receive(&mut first, 2);
        let sibling = receive(&mut second, 2);
        assert!(held.source().same_installation(sibling.source()));
        for (_, mut inbox) in extra {
            assert!(
                receive(&mut inbox, 2)
                    .source()
                    .same_installation(held.source())
            );
        }
        assert_eq!(copies.get(), 1);
        let ticket = leaf.disable(2, 1, emit).unwrap();
        assert!(!held.is_live() && !visible.get());
        assert!(!held.source().is_live());
        drop(service);
        while mask.get() != 0 {
            progress.notified().await;
        }
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(false)
        );
        let dial = origin.disable(1, 2, emit).unwrap();
        leaf.restore(ticket, 1232, 1232, emit).unwrap();
        origin.restore(dial, 1232, 1232, emit).unwrap();
        while mask.get() != 1 {
            progress.notified().await;
        }
        assert_ne!(
            leaf.router(high).unwrap().region().session(1).unwrap(),
            initial
        );
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(true)
        );
        send(2);
        send(3);
        let driver = launched.try_recv().unwrap();
        assert!(launched.try_recv().is_err());
        let mut service = ManagedService::without_socket(driver);
        pulsebeam_runtime::select! {
            result = &mut service => panic!("import ended: {result:?}"),
            ready = first.readable() => assert!(ready),
        }
        let one = receive(&mut first, 3);
        let two = receive(&mut second, 3);
        assert_ne!(held.source().incarnation(), one.source().incarnation());
        assert!(!held.source().same_installation(one.source()));
        assert!(one.source().is_live());
        assert!(one.source().same_installation(two.source()));
        drop(left);
        assert!(!one.is_live() && two.is_live());
        assert!(two.source().is_live());
        right.select(right_match.get().unwrap(), u32::MAX).unwrap();
        while mask.get() != u32::MAX {
            progress.notified().await;
        }
        assert_eq!(activity(&mut publisher_inbox, meta.id, lifetime), None);
        assert!(!two.is_live() && two.source().is_live());
        drop(right);
        assert!(!two.is_live());
        while mask.get() != 0 {
            progress.notified().await;
        }
        assert_eq!(
            activity(&mut publisher_inbox, meta.id, lifetime),
            Some(false)
        );
        assert!(!two.is_live() && visible.get());
        assert!(!two.source().is_live());
        assert!(leaf.router(high).unwrap().demands().upstream(id).is_none());
        drop(observation);
        while leaf
            .router(high)
            .unwrap()
            .declarations()
            .supply(id)
            .is_some()
        {
            progress.notified().await;
        }
        lifecycle
            .unpublish(endpoint(1, 1), meta.id, &registry)
            .unwrap();
        assert!(!audio.origin().authorized());
        while origin
            .router(low)
            .unwrap()
            .declarations()
            .publisher(id)
            .is_some()
        {
            pulsebeam_runtime::task::yield_now().await;
        }
    };
    let stop = CancellationToken::new();
    // Reconnect must queue Links and replay the retained Interest together.
    timeout(Duration::from_secs(8), async {
        pulsebeam_runtime::select! {
            result=origin.run(stop.clone(),emit)=>panic!("origin stopped: {result:?}"),
            result=leaf.run(stop.clone(),emit)=>panic!("leaf stopped: {result:?}"),
            ()=scenario=>{}
        }
    })
    .await
    .unwrap();
}
