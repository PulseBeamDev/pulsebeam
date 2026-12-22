use super::*;
use pulsebeam::cluster::{Deployment, MembershipOptions, Service, fabric::edge::Grant};
use pulsebeam_core::fabric::canonical::Budget;

// Router 2 has no application edge. Only the receiver grants on 3 and 4
// can ask it to import and replicate the publisher's image.
#[test]
fn shared_hop_keeps_one_binding_and_one_copy_when_a_branch_reconnects() -> anyhow::Result<()> {
    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [1, 2, 3, 4].map(|i| subnet_ip(subnet, i));
    let dirs = [
        cluster_dir()?,
        cluster_dir()?,
        cluster_dir()?,
        cluster_dir()?,
    ];
    let members = simulated_region(
        dirs.each_ref().map(tempfile::TempDir::path),
        ips,
        &[(0, 1), (1, 2), (1, 3)],
    )?;
    let mut sim = pulsebeam_sim_net::Config {
        seed,
        stop: Duration::from_secs(15),
        latency: Duration::from_millis(2)..=Duration::from_millis(6),
        ..Default::default()
    }
    .hosts(ips)?;
    let publication = Publication {
        name: SourceName {
            room: ProjectRoomKey {
                project: ProjectId::new(),
                room: RoomId::new("stage").unwrap(),
            },
            participant: ParticipantId::new("source").unwrap(),
            kind: TrackKind::Audio,
            track_id: TrackId::new("mic").unwrap(),
        },
        key: PublicationKey::new(TrackKind::Audio, PublicationId::mint()),
        profile: Profile::Opus,
        payload: b"multicast",
    };
    let barrier = Rc::new(Barrier::new(members.len()));
    for (index, (mut config, boot)) in members.into_iter().enumerate() {
        config.roster.routers[1].edge = false;
        config.roster.namespaces = vec![publication.name.room.fabric_namespace()];
        config.roster.interests = NonZeroUsize::new(8).unwrap();
        let id = config.roster.routers[index].id;
        let barrier = barrier.clone();
        let data_dir = dirs[index].path().to_owned();
        sim.start(ips[index], async move {
            let (host, service) = if config.roster.routers[index].edge {
                (config.start(boot).await?, None)
            } else {
                let member = boot.node_id();
                let generation = boot.generation();
                drop(boot);
                let listen = (ips[index], 7946).into();
                let active = Deployment {
                    fabric: config,
                    transit_member: Some(member),
                    ownership: None,
                    boot_admission: false,
                }
                .prepare()
                .await?
                .start(MembershipOptions {
                    cluster_id: "multicast".into(),
                    listen,
                    advertise: listen,
                    seeds: vec![],
                    data_dir,
                })
                .await?;
                assert_eq!(active.host.boot().generation(), generation + 1);
                assert!(active.host.registrar().is_err() && active.peers.is_empty());
                (active.host, Some(active.membership))
            };
            branch(&host, service, id, publication, &barrier).await?;
            Ok(())
        })?;
    }
    run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("Fabric multicast: {e}"))
}

async fn branch(
    host: &Host,
    service: Option<Service>,
    id: Id,
    source: Publication,
    phases: &Barrier,
) -> anyhow::Result<()> {
    let local = id.0.get();
    let publication = source.key.publication_id();
    let observer = NonZeroU64::MIN;
    let viewer = NonZeroU64::new(2).unwrap();
    let visible = Cell::new(false);
    let activity = RefCell::new(Vec::new());
    let received = RefCell::new(Vec::new());
    let sent = RefCell::new(Vec::new());
    let router = || host.router(id).unwrap();
    let packet = |n: u32| {
        FabricPacket::new(
            Header {
                profile: source.profile,
                position: n.into(),
                marker: true,
                timestamp: n * 960,
            },
            &[],
            &source.payload[..n as usize],
        )
        .unwrap()
        .copy_payload()
    };
    let emit = |owner, event: Event<'_>| {
        assert_eq!(owner, local);
        match event {
            Event::Control(Output::Publisher(p, mask)) => {
                assert_eq!((local, p), (1, publication));
                activity.borrow_mut().push(mask);
            }
            Event::Control(Output::Local(Change::Available(ticket)))
                if ticket.handle == observer =>
            {
                assert_eq!(ticket.publication, publication);
                assert!(!visible.replace(true));
            }
            Event::Control(Output::Local(
                Change::Unavailable(ticket) | Change::Revoked(ticket),
            )) if ticket.handle == observer => {
                assert!(visible.replace(false));
            }
            Event::Control(Output::Local(Change::Incomplete(_))) => panic!("incomplete view"),
            Event::Control(Output::Local(_)) => (),
            Event::Delivery(d, image) => {
                assert_eq!(
                    (d.selected.handle, d.selected.publication),
                    (viewer, publication)
                );
                let original = image.original().unwrap();
                let n = u32::try_from(original.position.get()).unwrap();
                let expected = packet(n);
                assert_eq!(original, expected.original().unwrap());
                received.borrow_mut().push(n);
            }
            Event::Control(Output::Observed(session, reports)) => {
                for report in reports {
                    assert!(matches!(report.status, Status::Received { .. }));
                    sent.borrow_mut()
                        .push((session.peer(), report.protected_bytes));
                }
            }
            other => panic!("router {local}: {other:?}"),
        }
    };
    let scenario = async {
        let (requests, _pictures) = tokio::sync::mpsc::channel(1);
        let publisher =
            (local == 1).then(|| host.publish(id, Publisher(source, requests), emit).unwrap());
        let selector = |exact| {
            TrackPattern {
                participant: Some(source.name.participant),
                kind: Some(source.name.kind),
                track: Some(source.name.track_id),
            }
            .selector(source.name.room, exact)
            .unwrap()
        };
        let leaf = local >= 3;
        let watch = leaf.then(|| {
            let interest = selector(None);
            host.registrar()
                .unwrap()
                .acquire(observer, move |_| {
                    Ok(Grant::observe(interest, move |p| p.id == publication))
                })
                .unwrap()
        });
        let mut subscription = None;
        let operator = host.operator();
        let mut disabled = None;
        let mut continuing = None;
        let mut expected_sent = Vec::new();
        let mut expected_received = Vec::new();
        let child = |peer| {
            let r = router();
            r.demands()
                .child(publication, Port::Peer(r.region().session(peer)?))
        };
        // A barrier orders client actions, not session work. Wait for each
        // host's actual bindings and authenticated CCFB before advancing.
        for (step, [left, right]) in [
            [false, false],
            [true, true],
            [true, false],
            [true, true],
            [false, true],
            [false, false],
        ]
        .into_iter()
        .enumerate()
        {
            match (local, step) {
                (3 | 4, 1) => {
                    let interest = selector(Some(source.key));
                    let target = pulsebeam_core::identity::ConnectionId::new().into();
                    subscription = Some(
                        host.registrar()
                            .unwrap()
                            .acquire(viewer, move |_| {
                                Ok(Grant::subscribe(interest, target, 1, move |p| {
                                    p.id == publication
                                }))
                            })
                            .unwrap(),
                    );
                }
                (2, 2) => {
                    let ticket = operator.disable(2, 4).await?;
                    assert_eq!(operator.status(2, 4).await?.withdrawal, Some(ticket));
                    assert!(operator.status(2, 3).await?.connected);
                    disabled = Some(ticket);
                }
                (2, 3) => {
                    operator
                        .restore(disabled.take().unwrap(), 1232, 1232)
                        .await?;
                }
                (3, 4) | (4, 5) => drop(subscription.take()),
                _ => {}
            }
            let active = match local {
                3 => left,
                4 => right,
                _ => left || right,
            };
            let connected = !(local == 4 && step == 2);
            let settled = || {
                let r = router();
                r.demands().upstream(publication).is_some() == active
                    && r.declarations().supply(publication).is_some() == connected
                    && (!leaf || visible.get() == connected)
                    && (local != 2 || (child(3).is_some() == left && child(4).is_some() == right))
            };
            tokio::time::timeout(Duration::from_secs(3), async {
                while !settled() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("router {local} did not settle at {step}"));
            if active && matches!(local, 2 | 3) {
                let binding = router()
                    .demands()
                    .upstream(publication)
                    .unwrap()
                    .1
                    .binding
                    .unwrap();
                let pair = (binding.primary, binding.repair);
                assert_eq!(*continuing.get_or_insert(pair), pair);
            }
            phases.wait().await;
            let n = u32::try_from(step + 1)?;
            let image = packet(n);
            let size = Budget::MAX
                .packet_len(image.original().unwrap(), false)
                .unwrap();
            if let Some(port) = &publisher {
                port.offer(image, tokio::time::Instant::now()).unwrap();
                if active {
                    expected_sent.push((2, size));
                }
            } else if local == 2 {
                if left {
                    expected_sent.push((3, size));
                }
                if right {
                    expected_sent.push((4, size));
                }
            } else if active {
                expected_received.push(n);
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while sent.borrow().len() < expected_sent.len()
                    || received.borrow().len() < expected_received.len()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("router {local} step {step}: {sent:?}, {received:?}"));
            phases.wait().await;
            sent.borrow_mut().sort_unstable();
            expected_sent.sort_unstable();
            assert_eq!(*sent.borrow(), expected_sent);
            assert_eq!(*received.borrow(), expected_received);
            phases.wait().await;
        }
        drop(watch);
        let retained = || {
            let r = router();
            if local == 1 {
                r.declarations()
                    .exported(Port::Peer(r.region().session(2).unwrap()), publication)
                    .is_some()
            } else {
                r.declarations().supply(publication).is_some()
            }
        };
        while retained() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        phases.wait().await;
        if local == 1 {
            assert_eq!(*activity.borrow(), [1, 0]);
            assert_eq!(sent.borrow().len(), 4);
        }
        println!(
            "[fabric-multicast] router={local} copies={} bytes={} delivered={expected_received:?}",
            expected_sent.len(),
            expected_sent.iter().map(|(_, n)| n).sum::<usize>()
        );
        anyhow::Ok(())
    };
    let shutdown = CancellationToken::new();
    let driver = async {
        match service {
            Some(service) => service.run_transit(host, shutdown.clone(), emit).await,
            None => host.run(shutdown.clone(), emit).await,
        }
    };
    tokio::pin!(driver);
    tokio::select! {
        result = &mut driver => anyhow::bail!("Fabric driver stopped: {result:?}"),
        result = scenario => result?,
    }
    shutdown.cancel();
    driver.await
}
