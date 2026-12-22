use super::*;
use crate::cluster::fabric::{Demand, Links};
use pulsebeam_runtime::{
    net::tcp::{self, TcpListener},
    time::timeout,
};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;

fn neighbors(
    remote: SocketAddr,
    wrong_client: bool,
    wrong_server: bool,
) -> Result<(Neighbor, Neighbor)> {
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
    pulsebeam_runtime::join!(client.dial(), async {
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
        assert!(client.dial().await.is_err());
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
    use pulsebeam_transport::dtls_srtp::wan::Direction;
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
        let mut remote = b.association(4, 8).unwrap();
        let (_keep, rx) = mpsc::channel(1);
        a.unwrap()
            .run_protected(
                4,
                8,
                rx,
                |_| Ok(()),
                async |local| {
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
                            receiver.install(Direction::Receive, binding).unwrap();
                            sender.install(Direction::Send, binding).unwrap();
                            let peer = sender.peer();
                            let transmit = |bytes: &[u8]| {
                                assert_eq!(src.send_to(bytes, peer).unwrap(), bytes.len());
                                let mut buffer = [0; 1232];
                                let (len, from) = dst.recv_from(&mut buffer).unwrap();
                                assert_eq!(from, src.local_addr().unwrap());
                                (from, buffer.get(..len).unwrap().to_vec())
                            };
                            if let Some((rtp, rtcp)) = previous.take() {
                                let (from, wire) = transmit(&rtp);
                                assert!(receiver.open_rtp(from, &wire).is_err());
                                let (from, wire) = transmit(&rtcp);
                                assert!(receiver.open_rtcp(from, &wire).is_err());
                            }
                            let original = Original {
                                position: Position::new(8).unwrap(),
                                profile: Profile::Opus,
                                marker: true,
                                timestamp: 700,
                                dd: Dependencies::NONE,
                                payload: b"voice",
                            };
                            let rtp = sender.seal_rtp(binding.primary, original, None).unwrap();
                            let (from, wire) = transmit(&rtp.bytes);
                            let clear = receiver.open_rtp(from, &wire).unwrap();
                            assert_eq!(clear.index, rtp.index);
                            assert_eq!(
                                binding.decode(Budget::MAX, &clear.bytes).unwrap().0,
                                original
                            );
                            assert!(receiver.open_rtp(from, &wire).is_err());
                            let id = sender.reporter().to_be_bytes();
                            let report = [
                                [0x80, 201, 0, 1],
                                id,
                                [0x81, 202, 0, 2],
                                id,
                                [1, 1, b'x', 0],
                            ]
                            .concat();
                            let rtcp = sender.seal_rtcp(&report).unwrap();
                            let (from, wire) = transmit(&rtcp.bytes);
                            let clear = receiver.open_rtcp(from, &wire).unwrap();
                            assert_eq!(clear.index, 0);
                            assert_eq!(clear.bytes, report);
                            assert!(receiver.open_rtcp(from, &wire).is_err());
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
        declaration::Declarations,
        demand::{
            Change, Demands,
            forwarding::{Context, Destination},
        },
        interest::{Interests, Port, Selector},
        topology::{Region, Roster},
    };
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Dependencies, Original},
    };
    use std::{collections::BTreeMap, net::UdpSocket, num::NonZeroUsize};

    async fn exchange(sender: &mut Session, receiver: &mut Session, body: Body) -> Body {
        timeout(Duration::from_secs(2), async {
            write_frame(&mut sender.stream, body).await.unwrap();
            read_frame(&mut receiver.stream, &mut receiver.inbound)
                .await
                .unwrap()
        })
        .await
        .unwrap()
    }

    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (mut client, mut server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    let left = UdpSocket::bind("[::1]:0").unwrap();
    let right = UdpSocket::bind("[::1]:0").unwrap();
    for sock in [&left, &right] {
        sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    }
    client.policy.local.udp_port = NonZeroU16::new(left.local_addr().unwrap().port()).unwrap();
    server.policy.peer = client.policy.local;
    server.policy.local.udp_port = NonZeroU16::new(right.local_addr().unwrap().port()).unwrap();
    client.policy.peer = server.policy.local;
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
        let (a, b) = pair(&listener, &client, &server).await;
        let (mut origin, mut edge, tx, rx) = if reverse {
            (b.unwrap(), a.unwrap(), &right, &left)
        } else {
            (a.unwrap(), b.unwrap(), &left, &right)
        };
        let region = |session: &Session| {
            Region::new(
                Roster::new(&[10, 20], &[(10, 20)], &[]).unwrap(),
                session.policy.local.id.get(),
                NonZeroU64::MIN,
            )
            .unwrap()
        };
        let mut home = region(&origin);
        let mut leaf = region(&edge);
        let (child, _) = home.activate(leaf.local().owner, 1).unwrap();
        let (parent, _) = leaf.activate(home.local().owner, 1).unwrap();
        let mut outgoing = BTreeMap::from([(child, origin.association(2, 8).unwrap())]);
        let mut incoming = BTreeMap::from([(parent, edge.association(2, 8).unwrap())]);
        let Body::Links(snapshot) =
            exchange(&mut origin, &mut edge, Body::Links(home.local().clone())).await
        else {
            panic!()
        };
        assert!(leaf.receive(parent, snapshot).unwrap().changed);
        let Body::Links(snapshot) =
            exchange(&mut edge, &mut origin, Body::Links(leaf.local().clone())).await
        else {
            panic!()
        };
        assert!(home.receive(child, snapshot).unwrap().changed);

        let [mut hi, mut li] =
            std::array::from_fn(|_| Interests::new(NonZeroUsize::new(2).unwrap()));
        let [mut hd, mut ld] = std::array::from_fn(|_| Declarations::new(NonZeroUsize::MIN));
        let [mut send, mut receive] = std::array::from_fn(|_| Demands::default());
        let mut publisher = Context::new(id);
        let mut consumer = Context::new(id);
        assert!(
            hd.publish(
                &mut home,
                &hi,
                id,
                "a".into(),
                "events/x".into(),
                Profile::Opaque
            )
            .unwrap()
            .0
            .is_empty()
        );
        let selector = Selector::new("a".into(), "events/*".into(), None).unwrap();
        let observer = NonZeroU64::MIN;
        let viewer = NonZeroU64::new(2).unwrap();
        for present in [true, false] {
            let interests = if present {
                li.acquire(&mut leaf, observer, selector.clone()).unwrap()
            } else {
                li.release(&mut leaf, observer)
            };
            let [(port, interest)] = interests.0.try_into().unwrap();
            assert_eq!(port, Port::Peer(parent));
            let Body::Interest(record) =
                exchange(&mut edge, &mut origin, Body::Interest(interest)).await
            else {
                panic!()
            };
            assert!(
                hi.receive(&mut home, Port::Peer(child), record)
                    .unwrap()
                    .0
                    .is_empty()
            );
            let [(port, declare)] = hd.reconcile(&mut home, &hi).unwrap().0.try_into().unwrap();
            assert_eq!(port, Port::Peer(child));
            assert_eq!(declare.present, present);
            let Body::Declare(record) =
                exchange(&mut origin, &mut edge, Body::Declare(declare)).await
            else {
                panic!()
            };
            assert!(
                ld.receive(&mut leaf, &li, Port::Peer(parent), record)
                    .unwrap()
                    .0
                    .is_empty()
            );
            assert_eq!(ld.available().count(), usize::from(present));
            assert!(
                receive
                    .reconcile(&ld, [], &mut incoming, true)
                    .ordered
                    .is_empty()
            );
            assert!(publisher.local(&hd, &send, packet, Budget::MAX).is_none());
            if !present {
                break;
            }
            for mask in [u32::MAX, 0] {
                let changes = if mask != 0 {
                    li.acquire(&mut leaf, viewer, selector.clone()).unwrap()
                } else {
                    li.release(&mut leaf, viewer)
                };
                assert!(changes.0.is_empty());
                assert!(ld.reconcile(&mut leaf, &li).unwrap().0.is_empty());
                let request = receive.reconcile(&ld, [(id, mask)], &mut incoming, true);
                assert!(request.failures.is_empty());
                let [Change::Peer(key, demand)] = request.ordered.as_slice() else {
                    panic!()
                };
                assert_eq!(*key, parent);
                let Body::Demand(record) =
                    exchange(&mut edge, &mut origin, Body::Demand(*demand)).await
                else {
                    panic!()
                };
                send.receive(&hd, child, outgoing.get_mut(&child).unwrap(), record)
                    .unwrap();
                assert_eq!(
                    send.reconcile(&hd, [], &mut outgoing, true).ordered,
                    [Change::Publisher(id, mask)]
                );
                if mask == 0 {
                    assert!(send.child(id, Port::Peer(child)).is_none());
                    assert!(receive.upstream(id).is_none());
                    assert_eq!(ld.available().count(), 1);
                    continue;
                }
                let mut sent = 0;
                publisher
                    .local(&hd, &send, packet, Budget::MAX)
                    .unwrap()
                    .visit(|destination, _, _| {
                        let Destination::Peer(work) = destination else {
                            panic!()
                        };
                        let wire = work.protect(&hd, &send, &mut outgoing).unwrap().unwrap();
                        sent += 1;
                        assert_eq!(
                            tx.send_to(&wire.bytes, origin.remote_udp()).unwrap(),
                            wire.bytes.len()
                        );
                    });
                assert_eq!(sent, 1);
                let mut data = [0; 1232];
                let (n, from) = rx.recv_from(&mut data).unwrap();
                let arrival = receive
                    .open(&mut incoming, parent, from, &data[..n], Budget::MAX)
                    .unwrap();
                let mut delivered = 0;
                consumer
                    .network(&ld, &receive, &arrival, Budget::MAX)
                    .unwrap()
                    .visit(|destination, actual, _| {
                        assert!(matches!(destination, Destination::Local));
                        assert_eq!(actual, packet);
                        delivered += 1;
                    });
                assert_eq!(delivered, 1);
            }
        }
        assert!(hd.exported(Port::Peer(child), id).is_none());
        assert!(ld.supply(id).is_none());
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
            assert!(client.dial().await.is_err());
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
async fn setup_deadline_survives_tls_and_partial_hello() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (client, server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    let Role::Listen(acceptor) = &server.role else {
        panic!("expected listener")
    };
    let start = Instant::now();
    let dial = client.dial();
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
