use super::*;
use crate::cluster::fabric::{Demand, Links};
use pulsebeam_runtime::{
    net::tcp::{self, TcpListener},
    time::timeout,
};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;

fn identities(wrong_client: bool, wrong_server: bool) -> Result<(Identity, Identity)> {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate()?;
    let mut roots = RootCertStore::empty();
    roots.add(ca.self_signed(&key)?.der().clone())?;
    let issuer = Issuer::from_params(&ca, key);
    let issue = |usage| -> Result<_> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["neighbor.test".into()])?;
        params.extended_key_usages.push(usage);
        let cert = params.signed_by(&key, &issuer)?;
        Ok((
            cert.der().clone(),
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        ))
    };
    let (a, ak) = issue(ExtendedKeyUsagePurpose::ClientAuth)?;
    let (b, bk) = issue(ExtendedKeyUsagePurpose::ServerAuth)?;
    let dial = Identity {
        chain: vec![a.clone()],
        key: ak,
        roots: roots.clone(),
        peer_leaf: if wrong_server {
            issue(ExtendedKeyUsagePurpose::ServerAuth)?.0
        } else {
            b.clone()
        },
    };
    let listen = Identity {
        chain: vec![b],
        key: bk,
        roots,
        peer_leaf: if wrong_client {
            issue(ExtendedKeyUsagePurpose::ClientAuth)?.0
        } else {
            a
        },
    };
    Ok((dial, listen))
}

fn neighbors(
    remote: SocketAddr,
    wrong_client: bool,
    wrong_server: bool,
) -> Result<(Neighbor, Neighbor)> {
    let (dial, listen) = identities(wrong_client, wrong_server)?;
    let client = Router {
        id: NonZeroU64::new(10).context("nonzero fixture")?,
        udp_port: NonZeroU16::new(5000).context("nonzero fixture")?,
    };
    let server = Router {
        id: NonZeroU64::new(20).context("nonzero fixture")?,
        udp_port: NonZeroU16::new(5001).context("nonzero fixture")?,
    };
    let policy = Policy {
        local: client,
        peer: server,
        remote,
        ceiling: Budget::MAX,
        setup: Duration::from_secs(3),
        idle: Duration::from_secs(1),
        silence: Duration::from_secs(5),
    };
    let name = ServerName::try_from("neighbor.test")?;
    Ok((
        Neighbor::new(policy, dial, name.clone())?,
        Neighbor::new(
            Policy {
                local: server,
                peer: client,
                ..policy
            },
            listen,
            name,
        )?,
    ))
}

async fn pair(
    listener: &TcpListener,
    client: &Neighbor,
    server: &Neighbor,
) -> (Result<Session>, Result<Session>) {
    pulsebeam_runtime::join!(client.dial(client.policy.remote.ip()), async {
        let (tcp, _) = listener.accept().await?;
        server.accept(tcp, Instant::now()).await
    })
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn fresh_mutual_tls_binds_one_export_and_transfers_ordered_frames() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, server) = neighbors(addr, false, false).unwrap();
    assert_eq!(
        exporter_context(client.policy.local, server.policy.local),
        [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 0, 0, 20, 0x13, 0x88, 0x13, 0x89, 0, 7
        ]
    );
    let mut previous = [0; 56];
    for _ in 0..2 {
        let (a, b) = pair(&listener, &client, &server).await;
        let (mut a, mut b) = (a.unwrap(), b.unwrap());
        assert!(client.dial(client.policy.remote.ip()).await.is_err());
        assert_eq!(a.remote_udp().port(), 5001);
        assert_eq!(b.remote_udp().port(), 5000);
        assert!(a.stream.get_ref().0.nodelay().unwrap() && b.stream.get_ref().0.nodelay().unwrap());
        let mut x = [0; 56];
        let mut y = [0; 56];
        a.export_srtp(&mut x).unwrap();
        b.export_srtp(&mut y).unwrap();
        assert!(x == y && x != previous);
        assert!(a.export_srtp(&mut x).is_err());
        previous = x;
        let records = [
            Body::Links(Links {
                owner: 10,
                incarnation: 1,
                serial: 1,
                ..Default::default()
            }),
            Body::Demand(Demand {
                declaration_id: 1,
                selection: 1,
                primary_ssrc: 2,
                rtx_ssrc: 3,
            }),
        ];
        let (send, rx) = mpsc::channel(2);
        let (_keep, other) = mpsc::channel(1);
        for body in &records {
            send.try_send(body.clone()).unwrap();
        }
        let mut received = Vec::new();
        timeout(Duration::from_secs(2),async {
            pulsebeam_runtime::select! {
                result = a.run(rx, |_| Ok(())) => result.unwrap(),
                result = b.run(other, |body| {received.push(body); if received.len()==2 {anyhow::bail!("done")} Ok(())}) => assert_eq!(result.unwrap_err().to_string(),"done"),
            }
        }).await.unwrap();
        assert_eq!(received, records);
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn protected_udp_uses_the_current_tls_epoch_in_both_directions() {
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Binding, Dependencies, Original, Position},
    };
    use pulsebeam_core::rtcp::ccfb::{ArrivalOffset, Status};
    use pulsebeam_transport::dtls_srtp::wan::{Direction, fabric::Feedback};
    use std::net::UdpSocket;

    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (mut client, mut server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    let left = UdpSocket::bind("[::1]:0").unwrap();
    let right = UdpSocket::bind("[::1]:0").unwrap();
    for sock in [&left, &right] {
        sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    }
    let client_port = NonZeroU16::new(left.local_addr().unwrap().port()).unwrap();
    let server_port = NonZeroU16::new(right.local_addr().unwrap().port()).unwrap();
    client.policy.local.udp_port = client_port;
    server.policy.peer.udp_port = client_port;
    server.policy.local.udp_port = server_port;
    client.policy.peer.udp_port = server_port;
    let mut old = [None, None];
    for _ in 0..2 {
        let (a, b) = pair(&listener, &client, &server).await;
        let mut b = b.unwrap();
        let mut remote = b
            .association(
                4,
                8,
                Reporting::new(NonZeroU64::new(100_000).unwrap(), 1, 120).unwrap(),
            )
            .unwrap();
        let (_keep, rx) = mpsc::channel(1);
        a.unwrap()
            .run_protected(
                4,
                8,
                Reporting::new(NonZeroU64::new(100_000).unwrap(), 1, 120).unwrap(),
                rx,
                |_| Ok(()),
                async |local| {
                    let now = Instant::now().into_std();
                    let deliver =
                        |sender: &mut Association,
                         receiver: &mut Association,
                         src: &UdpSocket,
                         dst: &UdpSocket,
                         previous: &mut Option<(Vec<u8>, Vec<u8>)>| {
                            let binding = Binding {
                                profile: Profile::Opus,
                                primary: receiver.reporter() + 1,
                                repair: None,
                            };
                            receiver.install(now, Direction::Receive, binding).unwrap();
                            sender.install(now, Direction::Send, binding).unwrap();
                            assert_eq!(sender.peer(), dst.local_addr().unwrap());
                            assert_eq!(receiver.peer(), src.local_addr().unwrap());
                            let transmit = |src: &UdpSocket, dst: &UdpSocket, bytes: &[u8]| {
                                assert_eq!(
                                    src.send_to(bytes, dst.local_addr().unwrap()).unwrap(),
                                    bytes.len()
                                );
                                let mut buffer = [0; 1232];
                                let (len, from) = dst.recv_from(&mut buffer).unwrap();
                                assert_eq!(from, src.local_addr().unwrap());
                                (from, buffer.get(..len).unwrap().to_vec())
                            };
                            if let Some((rtp, rtcp)) = previous.take() {
                                let (from, wire) = transmit(src, dst, &rtp);
                                assert!(receiver.open_rtp(now, from, &wire).is_err());
                                let (from, wire) = transmit(dst, src, &rtcp);
                                assert!(sender.open_rtcp(now, from, &wire).is_err());
                            }
                            let original = Original {
                                position: Position::new(8).unwrap(),
                                profile: Profile::Opus,
                                marker: true,
                                timestamp: 700,
                                dd: Dependencies::NONE,
                                payload: b"voice",
                            };
                            let rtp = sender.seal_primary(now, binding.primary, original).unwrap();
                            let (from, wire) = transmit(src, dst, &rtp.bytes);
                            let clear = receiver.open_rtp(now, from, &wire).unwrap();
                            assert_eq!(clear.index, rtp.index);
                            assert_eq!(
                                binding.decode(Budget::MAX, &clear.bytes).unwrap().0,
                                original
                            );
                            assert!(receiver.open_rtp(now, from, &wire).is_err());
                            let status = Status::Received {
                                ecn: 0,
                                arrival_offset: ArrivalOffset::Ticks(1),
                            };

                            let now = now.checked_add(Duration::from_millis(1)).unwrap();
                            let rtcp = receiver
                                .poll_control(now, 42 << 16)
                                .unwrap()
                                .packet
                                .unwrap();
                            let (from, wire) = transmit(dst, src, &rtcp.bytes);
                            let clear = sender.open_rtcp(now, from, &wire).unwrap();
                            assert_eq!(clear.index, 0);
                            assert_eq!(
                                clear.feedback,
                                [Feedback::Metric {
                                    ssrc: binding.primary,
                                    index: rtp.index,
                                    timestamp: 42,
                                    status
                                }]
                            );
                            assert!(sender.open_rtcp(now, from, &wire).is_err());
                            *previous = Some((rtp.bytes, rtcp.bytes));
                        };
                    let [forward, reverse] = &mut old;
                    deliver(local, &mut remote, &left, &right, forward);
                    deliver(&mut remote, local, &right, &left, reverse);
                    Ok(())
                },
            )
            .await
            .unwrap();
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn discovery_and_receiver_demand_drive_protected_udp_in_either_tls_role() {
    use crate::cluster::fabric::{
        PublicationId,
        demand::forwarding::{Context, Destination},
        edge::{Grant, Target},
        interest::{Port, Selector},
        provision::{End, Id, Link, Manifest, Router as Provisioned},
        routing::{Input, Output, Routing, Updates},
    };
    use crate::cluster::identity::Identity as Boot;
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Dependencies, Original},
    };
    use pulsebeam_core::rtcp::ccfb::Status;
    use pulsebeam_runtime::sync::Notify;
    use pulsebeam_transport::dtls_srtp::wan::fabric::Feedback;
    use std::{
        cell::{Cell, RefCell},
        net::UdpSocket,
        num::{NonZeroU32, NonZeroUsize},
    };

    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (dial, listen) = identities(false, false).unwrap();
    let left = UdpSocket::bind("[::1]:0").unwrap();
    let right = UdpSocket::bind("[::1]:0").unwrap();
    for sock in [&left, &right] {
        sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    }
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let members = dirs
        .each_ref()
        .map(|dir| Boot::allocate(dir.path()).unwrap().node_id);
    let low = Id(NonZeroU64::MIN);
    let high = Id(NonZeroU64::MAX);
    let entry = |id, member, identity: &Identity| Provisioned {
        id,
        member,
        region: NonZeroU64::MIN,
        name: "neighbor.test".into(),
        certificate_der: identity.chain[0].clone(),
    };
    let rate = NonZeroU64::new(100_000_000).unwrap();
    let end = |router, tcp, udp: &UdpSocket| End {
        router,
        tcp,
        udp_port: NonZeroU16::new(udp.local_addr().unwrap().port()).unwrap(),
        cost: 1,
        qualified_payload: 1232,
        qualified_bps: rate,
    };
    let local = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let link = Link {
        ends: [
            end(low, local.local_addr().unwrap(), &left),
            end(high, listener.local_addr().unwrap(), &right),
        ],
        session_bps: rate,
        feedback_ms: NonZeroU32::new(40).unwrap(),
        feedback_age_ms: NonZeroU32::new(1000).unwrap(),
        setup_ms: NonZeroU32::new(3000).unwrap(),
        idle_ms: NonZeroU32::new(1000).unwrap(),
        silence_ms: NonZeroU32::new(5000).unwrap(),
        active_ssrcs: NonZeroUsize::new(2).unwrap(),
        epoch_ssrcs: NonZeroUsize::new(8).unwrap(),
    };
    let plan = Manifest {
        ceiling: 1232,
        namespaces: vec!["a".into()],
        routers: vec![
            entry(low, members[0], &dial),
            entry(high, members[1], &listen),
        ],
        links: vec![link],
        gateways: vec![],
        normal_bps: rate,
        failover_bps: rate,
        interests: NonZeroUsize::new(2).unwrap(),
        declarations: NonZeroUsize::MIN,
        repair: true,
    }
    .validate()
    .unwrap();
    let client = plan.adjacency(low, high, dial).unwrap();
    let server = plan.adjacency(high, low, listen).unwrap();
    let packet = Original {
        position: 1_u32.into(),
        profile: Profile::Opaque,
        marker: true,
        timestamp: 1234,
        dd: Dependencies::NONE,
        payload: b"event",
    };
    for reverse in [false, true] {
        let id = PublicationId::mint();
        let boots = [0, 1].map(|i| Boot::allocate_enrolled(dirs[i].path(), members[i]).unwrap());
        let router = |id, boot: &Boot| {
            let incarnation = NonZeroU64::new(boot.generation).unwrap();
            let routing = plan.start(id, boot.node_id, incarnation).unwrap();
            assert_eq!(
                routing.region().local().incarnation,
                if reverse { 3 } else { 2 }
            );
            RefCell::new(routing)
        };
        let first = router(low, &boots[0]);
        let second = router(high, &boots[1]);
        let (a, b) = pair(&listener, &client.neighbor, &server.neighbor).await;
        let (origin, edge, tx, rx, home, leaf, out_limits, in_limits) = if reverse {
            (
                b.unwrap(),
                a.unwrap(),
                &right,
                &left,
                second,
                first,
                server.limits,
                client.limits,
            )
        } else {
            (
                a.unwrap(),
                b.unwrap(),
                &left,
                &right,
                first,
                second,
                client.limits,
                server.limits,
            )
        };
        let peer = origin.remote_udp();
        let home_id = origin.policy.local.id.get();
        let leaf_id = edge.policy.local.id.get();
        let (outgoing, home_rx) = mpsc::channel(8);
        let (incoming, leaf_rx) = mpsc::channel(8);
        let progress = Notify::new();
        let publisher_mask = Cell::new(0);
        let send = |out: &mpsc::Sender<Body>, updates: Updates| {
            for update in updates.0 {
                match update {
                    Output::Record(_, body) => out.try_send(body).unwrap(),
                    Output::Local(_) => {}
                    Output::Publisher(publication, mask) => {
                        assert_eq!(publication, id);
                        publisher_mask.set(mask);
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            progress.notify_one();
        };
        let mut publisher = Context::new(id);
        let mut consumer = Context::new(id);
        let observer = NonZeroU64::MIN;
        let viewer = NonZeroU64::new(2).unwrap();
        let selector = Selector::new("a".into(), "events/*".into(), None).unwrap();
        let local = |input| {
            send(&incoming, leaf.borrow_mut().apply(input).unwrap());
        };
        let scenario = async {
            send(
                &outgoing,
                home.borrow_mut()
                    .apply(Input::Publish {
                        id,
                        namespace: "a".into(),
                        key: "events/x".into(),
                        profile: Profile::Opaque,
                    })
                    .unwrap(),
            );
            local(Input::Acquire(
                observer,
                Grant::observe(selector.clone(), |_| true),
            ));
            while leaf.borrow().declarations().available().count() != 1 {
                progress.notified().await;
            }
            let child = home.borrow().region().session(leaf_id).unwrap();
            let parent = leaf.borrow().region().session(home_id).unwrap();
            assert_eq!(publisher_mask.get(), 0);
            assert!(leaf.borrow().demands().upstream(id).is_none());
            assert!(
                home.borrow()
                    .demands()
                    .child(id, Port::Peer(child))
                    .is_none()
            );
            let target = Target {
                consumer: viewer,
                output: viewer,
            };
            local(Input::Acquire(
                viewer,
                Grant::subscribe(selector.clone(), target, u32::MAX, |_| true),
            ));
            while publisher_mask.get() != u32::MAX {
                progress.notified().await;
            }
            let mut send_original = |position: u32| {
                let packet = Original {
                    position: position.into(),
                    ..packet
                };
                let mut pending = Vec::new();
                {
                    let router = home.borrow();
                    publisher
                        .local(router.declarations(), router.demands(), packet, Budget::MAX)
                        .unwrap()
                        .visit(|target, _, _| {
                            let Destination::Peer(work) = target else {
                                panic!()
                            };
                            pending.push(work);
                        });
                }
                assert_eq!(pending.len(), 1);
                home.borrow_mut()
                    .protect(pending.pop().unwrap())
                    .unwrap()
                    .unwrap()
            };
            let wire = send_original(1);
            assert_eq!(tx.send_to(&wire.bytes, peer).unwrap(), wire.bytes.len());
            let mut data = [0; 1232];
            let (n, from) = rx.recv_from(&mut data).unwrap();
            let arrival = leaf.borrow_mut().open(parent, from, &data[..n]).unwrap();
            {
                let router = leaf.borrow();
                let mut delivered = 0;
                consumer
                    .network(
                        router.declarations(),
                        router.demands(),
                        &arrival,
                        Budget::MAX,
                    )
                    .unwrap()
                    .visit(|destination, actual, _| {
                        assert!(matches!(destination, Destination::Local));
                        assert_eq!(actual, packet);
                        router.edge().deliver(id, actual, |delivery| {
                            assert_eq!(delivery.target, target);
                            delivered += 1;
                        });
                    });
                assert_eq!(delivered, 1);
            }
            let feedback = async || {
                let mut data = [0; 1232];
                loop {
                    let (deadline, key) = leaf.borrow().control_deadline().unwrap();
                    assert_eq!(key, parent);
                    pulsebeam_runtime::time::sleep_until(deadline).await;
                    let Some((address, packet)) =
                        leaf.borrow_mut().poll_control(key, 42 << 16).unwrap()
                    else {
                        continue;
                    };
                    assert_eq!(
                        rx.send_to(&packet.bytes, address).unwrap(),
                        packet.bytes.len()
                    );
                    let (n, from) = tx.recv_from(&mut data).unwrap();
                    let (report, updates) = home
                        .borrow_mut()
                        .open_control(child, from, &data[..n])
                        .unwrap();
                    assert!(updates.0.is_empty());
                    if report.feedback.is_empty() {
                        continue;
                    }

                    break report;
                }
            };
            let report = feedback().await;
            assert!(
                matches!(report.feedback.as_slice(),[Feedback::Metric{ssrc,index,timestamp:42,status:Status::Received{..}}] if *ssrc==arrival.ssrc && *index==wire.index)
            );
            assert_eq!(report.observations.len(), 1);
            assert_eq!(report.observations[0].protected_bytes, wire.bytes.len());

            let lost = send_original(2);
            let next = send_original(3);
            assert_eq!(tx.send_to(&next.bytes, peer).unwrap(), next.bytes.len());
            let (n, from) = rx.recv_from(&mut data).unwrap();
            leaf.borrow_mut().open(parent, from, &data[..n]).unwrap();
            let report = feedback().await;
            assert_eq!(
                report.feedback,
                [Feedback::Nack {
                    ssrc: arrival.ssrc,
                    index: lost.index
                }]
            );
            let (address, repair) = home
                .borrow_mut()
                .repair(child, arrival.ssrc, lost.index, |size| {
                    size <= Budget::MAX.bytes()
                })
                .unwrap()
                .unwrap();
            assert!(
                home.borrow_mut()
                    .repair(child, arrival.ssrc, lost.index, |_| true)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                tx.send_to(&repair.bytes, address).unwrap(),
                repair.bytes.len()
            );
            let (n, from) = rx.recv_from(&mut data).unwrap();
            let repaired = leaf.borrow_mut().open(parent, from, &data[..n]).unwrap();
            assert_ne!(repaired.ssrc, arrival.ssrc);
            assert_eq!(
                repaired.transmission.osn,
                Some(arrival.transmission.sequence.wrapping_add(1))
            );
            {
                let router = leaf.borrow();
                let mut deliveries = 0;
                consumer
                    .network(
                        router.declarations(),
                        router.demands(),
                        &repaired,
                        Budget::MAX,
                    )
                    .unwrap()
                    .visit(|destination, actual, _| {
                        assert!(matches!(destination, Destination::Local));
                        assert_eq!(
                            actual,
                            Original {
                                position: 2_u32.into(),
                                ..packet
                            }
                        );
                        deliveries += 1;
                    });
                assert_eq!(deliveries, 1);
            }
            assert_eq!(tx.send_to(&lost.bytes, peer).unwrap(), lost.bytes.len());
            let (n, from) = rx.recv_from(&mut data).unwrap();
            let late = leaf.borrow_mut().open(parent, from, &data[..n]).unwrap();
            {
                let router = leaf.borrow();
                assert!(
                    consumer
                        .network(router.declarations(), router.demands(), &late, Budget::MAX)
                        .is_none()
                );
            }
            local(Input::Release(viewer));
            while publisher_mask.get() != 0 {
                progress.notified().await;
            }
            assert!(
                home.borrow()
                    .demands()
                    .child(id, Port::Peer(child))
                    .is_none()
            );
            assert!(leaf.borrow().demands().upstream(id).is_none());
            assert_eq!(leaf.borrow().declarations().available().count(), 1);
            local(Input::Release(observer));
            while home
                .borrow()
                .declarations()
                .exported(Port::Peer(child), id)
                .is_some()
            {
                progress.notified().await;
            }
            assert!(leaf.borrow().declarations().supply(id).is_none());
            // Cancel both control drivers with a new live subscription. No
            // explicit release or observer is involved in this teardown.
            local(Input::Acquire(
                viewer,
                Grant::subscribe(selector, target, 1, |_| true),
            ));
            while publisher_mask.get() != 1 {
                progress.notified().await;
            }
            assert_ne!(
                leaf.borrow()
                    .demands()
                    .upstream(id)
                    .unwrap()
                    .1
                    .binding
                    .unwrap()
                    .primary,
                arrival.ssrc
            );
        };
        timeout(Duration::from_secs(3),async {
            pulsebeam_runtime::select! {
                result=Routing::serve(&home,origin,out_limits,home_rx,|changes|send(&outgoing,changes.unwrap()))=>panic!("home stopped: {result:?}"),
                result=Routing::serve(&leaf,edge,in_limits,leaf_rx,|changes|send(&incoming,changes.unwrap()))=>panic!("leaf stopped: {result:?}"),
                ()=scenario=>{}
            }
        }).await.unwrap();
        assert!(home.borrow().region().session(leaf_id).is_none());
        assert!(leaf.borrow().region().session(home_id).is_none());
        assert!(leaf.borrow().control_deadline().is_none());
        assert!(home.borrow().control_deadline().is_none());
        assert!(leaf.borrow().declarations().supply(id).is_none());
        assert!(leaf.borrow().demands().upstream(id).is_none());
        assert_eq!(publisher_mask.get(), 0);
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn control_eof_cancels_media_before_the_session_slot_reopens() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (client, server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    let (a, b) = pair(&listener, &client, &server).await;
    let (_keep, rx) = mpsc::channel(1);
    let (started, ready) = pulsebeam_runtime::sync::oneshot::channel();
    let (pending, mut cancelled) = pulsebeam_runtime::sync::oneshot::channel::<()>();
    let running = a.unwrap().run_protected(
        2,
        4,
        Reporting::new(NonZeroU64::new(100_000).unwrap(), 1, 120).unwrap(),
        rx,
        |_| Ok(()),
        async move |media| {
            assert_eq!(media.reporter(), 1);
            started.send(()).unwrap();
            let _pending = pending;
            std::future::pending().await
        },
    );
    let (closed, ()) = timeout(Duration::from_secs(2), async {
        pulsebeam_runtime::join!(running, async {
            ready.await.unwrap();
            assert!(client.dial(client.policy.remote.ip()).await.is_err());
            drop(b.unwrap());
        })
    })
    .await
    .unwrap();
    assert!(closed.is_err());
    assert!(matches!(
        cancelled.try_recv(),
        Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert_eq!(client.slot.available_permits(), 1);
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn maintained_adjacency_rejects_live_duplicates_rekeys_after_eof_and_stops_on_refusal() {
    use pulsebeam_runtime::sync::Notify;
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, server) = neighbors(addr, false, false).unwrap();
    let live = Notify::new();
    let duplicate_rejected = Notify::new();
    let mut attempts = 0u32;
    let mut accepted = 0u32;
    let mut previous = [0; 56];
    let mut closed = None;
    let dial = client.maintain(addr, async |mut session| {
        attempts = attempts.saturating_add(1);
        let mut keys = [0; 56];
        session.export_srtp(&mut keys)?;
        assert!(keys != previous);
        previous = keys;
        if let Some(at) = closed {
            assert!(Instant::now().saturating_duration_since(at) >= Duration::from_millis(50));
            anyhow::bail!("ordered state refused");
        }
        live.notify_one();
        let (_tx, rx) = mpsc::channel(1);
        let result = session.run(rx, |_| Ok(())).await;
        closed = Some(Instant::now());
        result
    });
    let listen = server.listen(listener, async |mut session| {
        accepted = accepted.saturating_add(1);
        if accepted == 1 {
            duplicate_rejected.notified().await;
            session.stream.shutdown().await?;
            return Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset).into());
        }
        Ok(())
    });
    let duplicate = async {
        live.notified().await;
        let mut socket = TcpStream::connect(addr).await.unwrap();
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        assert_eq!(server.slot.available_permits(), 0);
        duplicate_rejected.notify_one();
    };
    let (client_result, server_result, ()) =
        timeout_at(Instant::now() + Duration::from_secs(5), async {
            pulsebeam_runtime::join!(dial, listen, duplicate)
        })
        .await
        .unwrap();
    assert_eq!(
        client_result.unwrap_err().to_string(),
        "ordered state refused"
    );
    server_result.unwrap();
    assert_eq!((attempts, accepted), (2, 2));
    assert_eq!(
        (
            client.slot.available_permits(),
            server.slot.available_permits()
        ),
        (1, 1)
    );
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn setup_deadline_survives_tls_and_partial_hello() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (client, server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    let Role::Listen(acceptor) = &server.role else {
        panic!("expected listener")
    };
    let start = Instant::now();
    let dial = client.dial(client.policy.remote.ip());
    pulsebeam_runtime::pin!(dial);
    let mut tls = pulsebeam_runtime::select! {
        _ = &mut dial => panic!("activated without peer Hello"),
        tls = async {
            let (tcp,_) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut incoming = Inbound::new(client.policy.local.id,client.policy.local.udp_port,Budget::MAX);
            read_frame(&mut tls,&mut incoming).await.unwrap();
            tls
        } => tls,
    };
    pulsebeam_runtime::time::pause();
    let due = start.checked_add(client.policy.setup).unwrap();
    pulsebeam_runtime::time::advance(
        due.saturating_duration_since(Instant::now())
            .checked_div(2)
            .unwrap(),
    )
    .await;
    tls.write_all(b"\0\0\0\x0a\x0a").await.unwrap();
    tls.flush().await.unwrap();
    let Err(error) = dial.await else {
        panic!("accepted partial Hello")
    };
    assert!(error.to_string().contains("setup expired"));
    assert!(Instant::now() <= due.checked_add(Duration::from_millis(10)).unwrap());
    assert_eq!(client.slot.available_permits(), 1);
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn blocked_output_still_services_complete_input_and_expires_on_partial_progress() {
    let (client, _) = neighbors("[::1]:1234".parse().unwrap(), false, false).unwrap();
    let policy = client.policy;
    let mut inbound = Inbound::new(policy.peer.id, policy.peer.udp_port, policy.ceiling);
    inbound
        .accept(Body::Hello(Hello {
            version: 0,
            node: policy.peer.id.get(),
            udp_port: policy.peer.udp_port.get().into(),
            receive_limit: 1232,
        }))
        .unwrap();
    let record = Body::Links(Links {
        owner: policy.peer.id.get(),
        incarnation: 1,
        serial: 1,
        ..Default::default()
    });
    let (tx, rx) = mpsc::channel(1);
    tx.try_send(record.clone()).unwrap();
    // The outgoing prefix alone fills the pipe. Nothing reads it until
    // after expiry; the other half remains independently writable.
    let (mut stream, mut peer) = pulsebeam_runtime::io::duplex(4);
    pulsebeam_runtime::time::pause();
    let activated = Instant::now();
    let mut applied = 0usize;
    let input = async {
        pulsebeam_runtime::time::sleep(Duration::from_secs(4)).await;
        write_frame(&mut peer, record.clone()).await.unwrap();
        pulsebeam_runtime::time::sleep(Duration::from_secs(4)).await;
        peer.write_all(&[0, 0, 0, 2, 0x12]).await.unwrap();
    };
    let (result, ()) = pulsebeam_runtime::join!(
        control(&mut stream, policy, activated, &mut inbound, rx, |body| {
            assert_eq!(body, record);
            applied = applied.saturating_add(1);
            Ok(())
        }),
        input
    );
    assert_eq!(result.unwrap_err().to_string(), "control silence");
    assert_eq!(applied, 1);
    assert_eq!(tx.capacity(), 1);
    assert_eq!(
        peer.read_u32().await.unwrap() as usize,
        encode(record).unwrap().len().checked_sub(4).unwrap()
    );
    assert!((Duration::from_secs(9)..Duration::from_millis(9005)).contains(&activated.elapsed()));
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn outbound_alive_and_inbound_partial_frame_do_not_renew_silence() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (client, server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    let (a, b) = pair(&listener, &client, &server).await;
    let mut a = a.unwrap();
    let mut b = b.unwrap();
    let due = a.activated.checked_add(a.policy.silence).unwrap();
    let (_keep, rx) = mpsc::channel(1);
    pulsebeam_runtime::time::pause();
    b.stream.write_all(b"\0\0\0\x02\x12").await.unwrap();
    b.stream.flush().await.unwrap();
    let err = a
        .run(rx, |_| panic!("applied incomplete record"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("control silence"));
    assert!(
        Instant::now() >= due
            && Instant::now() <= due.checked_add(Duration::from_millis(2)).unwrap()
    );
    pulsebeam_runtime::time::resume();
    assert!(matches!(
        read_frame(&mut b.stream, &mut b.inbound).await.unwrap(),
        Body::Alive(_)
    ));
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn same_ca_wrong_leaf_and_wrong_hello_cannot_activate_both_ends() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    for (wrong_client, wrong_server) in [(true, false), (false, true), (false, false)] {
        let (client, mut server) =
            neighbors(listener.local_addr().unwrap(), wrong_client, wrong_server).unwrap();
        if !wrong_client && !wrong_server {
            server.policy.peer.udp_port = NonZeroU16::MIN;
        }
        let (a, b) = pair(&listener, &client, &server).await;
        assert!(b.is_err());
        if wrong_client || wrong_server {
            assert!(a.is_err());
        }
    }
}
