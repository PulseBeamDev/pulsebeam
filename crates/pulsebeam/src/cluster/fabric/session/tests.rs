use super::*;
use pulsebeam_core::fabric::selector::Selector;
mod member;
struct Publisher(
    pulsebeam_core::identity::PublicationId,
    pulsebeam_core::fabric::Profile,
    Option<pulsebeam_runtime::sync::mpsc::Sender<crate::cluster::fabric::routing::Need>>,
    &'static str,
);
impl crate::cluster::fabric::routing::PublishingEdge for Publisher {
    fn publisher_picture(
        &self,
        command: crate::cluster::fabric::routing::PublisherPicture,
    ) -> bool {
        assert_eq!(command.publication(), self.0);
        assert!(self.1.is_video() && command.is_live());
        assert!(
            self.2
                .as_ref()
                .is_some_and(|sender| sender.try_send(command.need()).is_ok())
        );
        true
    }
}
impl crate::cluster::fabric::provision::OriginAuthority for Publisher {
    fn declaration(&self) -> Option<crate::cluster::fabric::routing::Input<'static>> {
        Some(crate::cluster::fabric::routing::Input::Publish {
            id: self.0,
            profile: self.1,
            namespace: "a".into(),
            key: self.3.into(),
        })
    }
    fn can_publish(
        &self,
        id: pulsebeam_core::identity::PublicationId,
        profile: pulsebeam_core::fabric::Profile,
    ) -> bool {
        self.0 == id && self.1 == profile
    }
}
use super::fixture::identities;
use crate::cluster::fabric::{Demand, Links};
use pulsebeam_runtime::{
    net::tcp::{self, TcpListener},
    time::timeout,
};

fn neighbors(
    remote: SocketAddr,
    wrong_client: bool,
    wrong_server: bool,
) -> Result<(Neighbor, Neighbor)> {
    let (dial, listen) = identities(wrong_client, wrong_server)?;
    with_identities(remote, dial, listen)
}

fn with_identities(
    remote: SocketAddr,
    dial: Identity,
    listen: Identity,
) -> Result<(Neighbor, Neighbor)> {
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

use crate::cluster::fabric::provision::{Credentials, Id, Link, Manifest, Router as Provisioned};
use crate::cluster::identity::Identity as Boot;
use std::num::NonZeroUsize;

async fn loopback_link(low: Id, high: Id) -> Result<Link> {
    Ok(reserve_link(low, high).await?.0)
}

use super::fixture::reserve_link;

fn loopback_manifest(
    link: Link,
    dirs: &[tempfile::TempDir; 2],
    members: [pulsebeam_core::identity::NodeId; 2],
    restart: bool,
) -> Result<(Manifest, [Credentials; 2])> {
    fixture::manifest(
        link,
        dirs.each_ref().map(tempfile::TempDir::path),
        members,
        restart,
    )
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn discovery_and_receiver_demand_drive_protected_udp_in_either_tls_role() {
    use crate::cluster::fabric::routing::{Media, Recipient, SubmissionResult};
    use crate::cluster::fabric::{
        PublicationId,
        demand::forwarding::{Context, Destination},
        edge::{Grant, Target},
        interest::Port,
        routing::{Input, Output, Routing, Updates},
    };
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Dependencies, Original},
    };
    use pulsebeam_core::rtcp::ccfb::Status;
    use pulsebeam_runtime::sync::Notify;
    use std::cell::{Cell, RefCell};

    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let members = dirs
        .each_ref()
        .map(|dir| Boot::allocate(dir.path()).unwrap().node_id);
    let low = Id(NonZeroU64::MIN);
    let high = Id(NonZeroU64::MAX);
    let link = loopback_link(low, high).await.unwrap();
    let packet = Original {
        position: 1_u32.into(),
        profile: Profile::Opaque,
        marker: true,
        timestamp: 1234,
        dd: Dependencies::NONE,
        payload: b"event",
    };
    for reverse in [false, true] {
        let (manifest, [left_files, right_files]) =
            loopback_manifest(link, &dirs, members, reverse).unwrap();
        let plan = manifest.validate().unwrap();
        let prepare =
            |credentials: &Credentials| plan.prepare(members[0], std::slice::from_ref(credentials));
        assert!(plan.prepare(members[0], &[]).is_err());
        assert!(prepare(&right_files).is_err());
        assert!(
            prepare(&Credentials {
                private_key_pem: right_files.private_key_pem.clone(),
                ..left_files.clone()
            })
            .is_err()
        );
        assert!(
            prepare(&Credentials {
                certificate_pem: right_files.certificate_pem.clone(),
                private_key_pem: right_files.private_key_pem.clone(),
                ..left_files.clone()
            })
            .is_err()
        );
        assert!(
            plan.prepare(members[0], &[left_files.clone(), left_files.clone()])
                .is_err()
        );
        let duplicate = dirs[0].path().join("duplicate.pem");
        let key = std::fs::read(&left_files.private_key_pem).unwrap();
        std::fs::write(&duplicate, key.repeat(2)).unwrap();
        assert!(
            prepare(&Credentials {
                private_key_pem: duplicate,
                ..left_files.clone()
            })
            .is_err()
        );
        let mut client = prepare(&left_files).unwrap();
        let mut server = plan.prepare(members[1], &[right_files]).unwrap();
        let client = &client
            .remove(&low)
            .unwrap()
            .remove(&high)
            .unwrap()
            .activate(&mut Default::default())
            .unwrap();
        let server = &server
            .remove(&high)
            .unwrap()
            .remove(&low)
            .unwrap()
            .activate(&mut Default::default())
            .unwrap();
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
        let (home, leaf, origin, edge) = if reverse {
            (second, first, server, client)
        } else {
            (first, second, client, server)
        };
        let arrivals = RefCell::new(std::collections::VecDeque::new());
        let observations = RefCell::new(Vec::new());
        let home_id = home.borrow().region().local().owner;
        let leaf_id = leaf.borrow().region().local().owner;
        let limit = NonZeroU16::new(8).unwrap();
        let progress = Notify::new();
        let publisher_mask = Cell::new(0);
        let renewal = Cell::new(None);
        let send = |updates: Updates| {
            for update in updates.0 {
                match update {
                    Output::Local(_) => {}
                    Output::Media(arrival) => arrivals.borrow_mut().push_back(arrival),
                    Output::Observed(_, items) => observations.borrow_mut().extend(items),
                    Output::Fence(crate::cluster::fabric::demand::Error::Media(
                        key,
                        pulsebeam_transport::dtls_srtp::wan::Error::Exhausted,
                    )) => {
                        assert!(renewal.replace(Some(key)).is_none());
                    }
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
        let observer = NonZeroU64::MIN;
        let viewer = NonZeroU64::new(2).unwrap();
        let selector = Selector::new("a".into(), "events/*".into(), None).unwrap();
        let local = |input| {
            send(leaf.borrow_mut().submit(input).unwrap());
        };
        let scenario = async {
            send(
                home.borrow_mut()
                    .submit(Input::Publish {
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
            assert!(leaf.borrow().region().session(home_id).is_some());
            assert_eq!(publisher_mask.get(), 0);
            assert!(leaf.borrow().demands().upstream(id).is_none());
            assert!(
                home.borrow()
                    .demands()
                    .child(id, Port::Peer(child))
                    .is_none()
            );
            let target = Target {
                connection: pulsebeam_core::identity::ConnectionId::from_bytes(
                    0x019a01bd1e2770008000000000000001_u128.to_be_bytes(),
                ),
                receiver: Some(viewer.get()),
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
                pending.pop().unwrap()
            };
            let receive = async || loop {
                if let Some(arrival) = arrivals.borrow_mut().pop_front() {
                    break arrival;
                }
                progress.notified().await;
            };
            let registration = home.borrow().declarations().publisher(id).unwrap();
            let originate = |position: u32| {
                let original = Original {
                    position: position.into(),
                    ..packet
                };
                assert!(
                    home.borrow_mut()
                        .originate(&registration, original, |_, _| panic!())
                        .unwrap()
                        .0
                        .is_empty()
                );
            };
            let deliver = |media: Media, position: u32| {
                let mut delivered = 0;
                media.deliver(&leaf.borrow(), |recipient, actual| {
                    let Recipient::Local(delivery) = recipient else {
                        panic!()
                    };
                    assert_eq!(delivery.target, target);
                    assert_eq!(
                        actual,
                        Original {
                            position: position.into(),
                            timestamp: actual.timestamp,
                            ..packet
                        }
                    );
                    delivered += 1;
                });
                assert_eq!(delivered, 1);
            };
            originate(1);
            originate(1);
            let first = receive().await;
            let index = first.arrival.index();
            let primary = first.arrival.ssrc;
            let sequence = first.arrival.transmission.sequence;
            let bytes = Budget::MAX
                .protected_len(packet.dd, packet.payload.len(), false)
                .unwrap();
            deliver(first, 1);
            while observations.borrow().is_empty() {
                progress.notified().await;
            }
            {
                let observed = observations.borrow();
                assert_eq!(observed.len(), 1);
                assert_eq!(
                    (
                        observed[0].index,
                        observed[0].ssrc,
                        observed[0].protected_bytes
                    ),
                    (index, primary, bytes)
                );
                assert!(matches!(observed[0].status, Status::Received { .. }));
            }

            // Withhold one committed send. The host must schedule a NACK
            // and send the repair without any application feedback pump.
            let held = send_original(2);
            let lost = home.borrow_mut().protect(held).unwrap().unwrap();
            originate(3);
            let third = receive().await;
            assert_eq!(third.arrival.index(), lost.index.checked_add(1).unwrap());
            let repaired = receive().await;
            assert!(
                home.borrow_mut()
                    .repair(child, primary, lost.index, |_| true)
                    .unwrap()
                    .is_none()
            );
            assert_ne!(repaired.arrival.ssrc, primary);
            assert_eq!(
                repaired.arrival.transmission.osn,
                Some(sequence.wrapping_add(1))
            );
            deliver(repaired, 2);
            assert!(matches!(
                home.borrow().release_delayed(child, &lost),
                Some(SubmissionResult::Submitted { .. })
            ));
            // The late original cannot precede the next admitted packet.
            originate(7);
            deliver(receive().await, 7);
            let other = NonZeroU64::new(3).unwrap();
            let second_target = Target {
                connection: pulsebeam_core::identity::ConnectionId::from_bytes(
                    0x019a01bd1e2870008000000000000001_u128.to_be_bytes(),
                ),
                ..target
            };
            let join = || {
                local(Input::Acquire(
                    other,
                    Grant::subscribe(selector.clone(), second_target, 1, |_| true),
                ));
            };
            join();
            originate(9);
            let shared = receive().await;
            assert_eq!(shared.arrival.ssrc, primary);
            let mut targets = Vec::new();
            shared.deliver(&leaf.borrow(), |recipient, actual| {
                let Recipient::Local(delivery) = recipient else {
                    panic!()
                };
                assert_eq!(actual.position, 9_u32.into());
                targets.push(delivery.target);
            });
            assert_eq!(targets, [target, second_target]);
            originate(10);
            let queued = receive().await;
            local(Input::Release(other));
            join();
            deliver(queued, 10);
            local(Input::Release(other));
            assert_eq!(publisher_mask.get(), u32::MAX);
            let unsent = send_original(4);
            let delayed = send_original(5);
            let old_wire = home.borrow_mut().protect(delayed).unwrap().unwrap();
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
            // Keep discovery live so this rejoin only replaces the binding.
            local(Input::Acquire(
                viewer,
                Grant::subscribe(selector.clone(), target, 1, |_| true),
            ));
            while publisher_mask.get() != 1 {
                progress.notified().await;
            }
            let replacement = leaf
                .borrow()
                .demands()
                .upstream(id)
                .unwrap()
                .1
                .binding
                .unwrap()
                .primary;
            assert_ne!(replacement, primary);
            third.deliver(&leaf.borrow(), |_, _| {
                panic!("held output crossed binding replacement")
            });
            assert!(home.borrow_mut().send(unsent).unwrap().is_none());
            assert!(matches!(
                home.borrow().release_delayed(child, &old_wire),
                Some(SubmissionResult::Submitted { .. })
            ));
            originate(8);
            let received = receive().await;
            assert_eq!(received.arrival.ssrc, replacement);
            deliver(received, 8);

            // Both pairs in the association history are spent. A third
            // subscription must survive a full handshake, not reuse a slot.
            let previous = leaf.borrow().region().session(home_id).unwrap();
            local(Input::Release(viewer));
            while publisher_mask.get() != 0 {
                progress.notified().await;
            }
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
            local(Input::Acquire(
                viewer,
                Grant::subscribe(selector, target, 1, |_| true),
            ));
            while publisher_mask.get() != 1 {
                progress.notified().await;
            }
            assert_eq!(renewal.get(), Some(previous));
            assert_ne!(leaf.borrow().region().session(home_id).unwrap(), previous);
            let new_child = home.borrow().region().session(leaf_id).unwrap();
            assert_ne!(new_child, child);
            assert!(home.borrow().release_delayed(child, &old_wire).is_none());
            assert!(matches!(
                home.borrow().release_delayed(new_child, &old_wire),
                Some(SubmissionResult::Submitted { .. })
            ));
            originate(11);
            deliver(receive().await, 11);
        };
        timeout(Duration::from_secs(3),async {
            pulsebeam_runtime::select! {
                result=Routing::maintain(&home,origin,limit,|changes|send(changes.unwrap()))=>panic!("home stopped: {result:?}"),
                result=Routing::maintain(&leaf,edge,limit,|changes|send(changes.unwrap()))=>panic!("leaf stopped: {result:?}"),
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
async fn member_hosts_cross_a_live_gateway_and_share_one_duplex_association() {
    use crate::cluster::fabric::{
        PublicationId,
        edge::{Change, Grant, Target},
        provision::Event,
        routing::{Input, Output},
    };
    use pulsebeam_core::fabric::{
        Profile,
        canonical::{Dependencies, Original},
    };
    use pulsebeam_runtime::sync::Notify;
    use pulsebeam_transport::dtls_srtp::wan::fabric::Need;
    use std::cell::{Cell, RefCell};

    for profile in [Profile::Opus, Profile::Av1] {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let boots = dirs.each_ref().map(|d| Boot::allocate(d.path()).unwrap());
        let members = boots.each_ref().map(|b| b.node_id);
        drop(boots);
        let start = async |i: usize| {
            use crate::cluster::{BootPolicy, MembershipOptions};
            let listen = std::net::UdpSocket::bind("[::1]:0")
                .unwrap()
                .local_addr()
                .unwrap();
            let (membership, boot) = MembershipOptions {
                cluster_id: "fabric-member".into(),
                listen,
                advertise: listen,
                seeds: vec![],
                data_dir: dirs[i].path().to_owned(),
            }
            .start(BootPolicy::Fixed((members[i], NonZeroU64::new(2).unwrap())))
            .await
            .unwrap();
            assert_eq!(boot.node_id(), members[i]);
            assert_eq!(boot.generation(), 2);
            (membership, boot)
        };
        let low = Id(NonZeroU64::MIN);
        let high = Id(NonZeroU64::MAX);
        let gateway = Id(NonZeroU64::new(2).unwrap());
        let link = loopback_link(low, high).await.unwrap();
        let (mut manifest, files) = loopback_manifest(link, &dirs, members, false).unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["gateway.test".into()]).unwrap();
        manifest.routers[1].edge = false;
        manifest.routers.push(Provisioned {
            id: gateway,
            member: members[1],
            edge: true,
            region: gateway.0,
            name: "gateway.test".into(),
            certificate_der: cert.cert.der().clone(),
        });
        manifest.gateways.push([high, gateway]);
        let old_leaf = manifest.routers[0].certificate_der.clone();
        manifest.declarations = NonZeroUsize::new(8).unwrap();
        manifest.interests = NonZeroUsize::new(8).unwrap();
        let setup = |credentials: Credentials| crate::cluster::fabric::provision::MemberConfig {
            roster: manifest.clone(),
            credentials: vec![credentials],
        };
        let wrong = Credentials {
            private_key_pem: files[1].private_key_pem.clone(),
            ..files[0].clone()
        };
        assert!(setup(wrong).prepare(members[0]).await.is_err());
        let left = setup(files[0].clone()).prepare(members[0]).await.unwrap();
        let right = setup(files[1].clone()).prepare(members[1]).await.unwrap();
        let (first, client) = start(0).await;
        let (second, server) = start(1).await;
        let left = left.activate(client).unwrap();
        let right = right.activate(server).unwrap();
        let origin = left.registrar().unwrap();
        assert_eq!(origin.origin(members[1]), Some(gateway));
        assert_eq!(origin.origin(members[0]), None);
        assert_eq!(right.registrar().unwrap().origin(members[0]), Some(low));
        assert_eq!(right.registrar().unwrap().origin(members[1]), None);
        assert_eq!(left.router(low).unwrap().region().local().incarnation, 2);
        for id in [high, gateway] {
            assert_eq!(right.router(id).unwrap().region().local().incarnation, 2);
        }
        let a = low.0.get();
        let b = high.0.get();
        let c = gateway.0.get();
        assert_eq!(left.neighbors().collect::<Vec<_>>(), [(a, b)]);
        assert_eq!(right.neighbors().collect::<Vec<_>>(), [(b, a)]);
        let sent = PublicationId::mint();
        let back = PublicationId::mint();
        let forward = Cell::new(0);
        let reverse = Cell::new(0);
        let visible = Cell::new(false);
        let arrivals = RefCell::new(Vec::new());
        let copies = RefCell::new(Vec::new());
        let (feedback, mut pictures) = pulsebeam_runtime::sync::mpsc::channel(4);
        let local_output = RefCell::new(None);
        let gateway_output = RefCell::new(None);
        let progress = Notify::new();
        let observer = NonZeroU64::MIN;
        let viewer = NonZeroU64::new(2).unwrap();
        let target = Target {
            connection: pulsebeam_core::identity::ConnectionId::new(),
            receiver: Some(viewer.get()),
        };
        let packet = Original {
            profile,
            position: 1u32.into(),
            marker: true,
            timestamp: if profile.is_video() { 90000 } else { 48000 },
            dd: Dependencies::NONE,
            payload: if profile.is_video() {
                b"video"
            } else {
                b"audio"
            },
        };
        let reply = Original {
            profile: Profile::Opaque,
            payload: b"event",
            ..packet
        };
        let image = |original: Original<'_>| original.copy_packet().unwrap();
        let emit = |owner, event: Event<'_>| {
            match event {
                Event::Control(Output::Publisher(id, mask)) if id == sent => {
                    assert_eq!(owner, a);
                    forward.set(mask);
                }
                Event::Control(Output::Publisher(id, mask)) if id == back => {
                    assert_eq!(owner, c);
                    reverse.set(mask);
                }
                Event::Control(Output::Local(change)) => match change {
                    Change::Install(d) if owner == b => {
                        *local_output.borrow_mut() =
                            Some(right.router(high).unwrap().edge().cutoff(d).unwrap());
                    }
                    Change::Install(d) if owner == c => {
                        *gateway_output.borrow_mut() =
                            Some(right.router(gateway).unwrap().edge().cutoff(d).unwrap());
                    }
                    Change::Available(ticket) if ticket.handle == observer => visible.set(true),
                    Change::Unavailable(ticket) if ticket.handle == observer => visible.set(false),
                    Change::Incomplete(_) => panic!("incomplete discovery"),
                    _ => {}
                },
                Event::Control(Output::Observed(key, items)) => {
                    assert_eq!(key.peer(), if owner == a { b } else { a });
                    for item in items {
                        assert!(matches!(
                            item.status,
                            pulsebeam_core::rtcp::ccfb::Status::Received { .. }
                        ));
                        copies.borrow_mut().push((owner, item.ssrc, item.index));
                    }
                }
                Event::Delivery(delivery, image) => {
                    let actual = image.original().unwrap();
                    assert_eq!(
                        usize::from(image.wan_received_bytes().unwrap().get()),
                        Budget::MAX.packet_len(actual, false).unwrap()
                    );
                    assert_eq!(delivery.target, target);
                    let (expected, id) = if owner == a {
                        (reply, back)
                    } else {
                        (packet, sent)
                    };
                    assert_eq!(delivery.selected.publication, id);
                    assert_eq!(
                        actual,
                        Original {
                            position: actual.position,
                            timestamp: if owner == a {
                                actual.timestamp
                            } else {
                                expected.timestamp
                            },
                            ..expected
                        }
                    );
                    arrivals.borrow_mut().push((owner, actual.position));
                }
                other => panic!("{other:?}"),
            }
            progress.notify_one();
        };
        let select = |id| Selector::new("a".into(), "same/key".into(), Some(id)).unwrap();
        let subscribe =
            |id, mask| Input::Acquire(viewer, Grant::subscribe(select(id), target, mask, |_| true));
        let scenario = async {
            let outbound = left
                .publish(
                    low,
                    Publisher(sent, packet.profile, Some(feedback), "same/key"),
                    emit,
                )
                .unwrap();
            let inbound = right
                .publish(
                    gateway,
                    Publisher(back, reply.profile, None, "same/key"),
                    emit,
                )
                .unwrap();
            right
                .submit(
                    c,
                    Input::Acquire(observer, Grant::observe(select(sent), |_| true)),
                    emit,
                )
                .unwrap();
            while !visible.get() {
                progress.notified().await;
            }
            assert_eq!((forward.get(), reverse.get()), (0, 0));
            right.submit(b, subscribe(sent, 1), emit).unwrap();
            right.submit(c, subscribe(sent, 2), emit).unwrap();
            left.submit(a, subscribe(back, 1), emit).unwrap();
            while (forward.get(), reverse.get()) != (3, 1) {
                progress.notified().await;
            }
            let session = left.router(low).unwrap().region().session(b).unwrap();
            outbound.offer(image(packet), Instant::now()).unwrap();
            inbound.offer(image(reply), Instant::now()).unwrap();
            while arrivals.borrow().len() < 3 || copies.borrow().len() < 2 {
                progress.notified().await;
            }
            arrivals.borrow_mut().sort_unstable();
            assert_eq!(
                *arrivals.borrow(),
                [
                    (a, reply.position),
                    (c, packet.position),
                    (b, packet.position)
                ]
            );
            copies.borrow_mut().sort_unstable();
            assert_eq!(copies.borrow().len(), 2);
            assert_eq!(copies.borrow()[0].0, a);
            assert_eq!(copies.borrow()[1].0, b);
            let picture = |owner, cutoff: &crate::cluster::fabric::edge::OutputCutoff, need| {
                right
                    .submit(owner, Input::Picture(cutoff, need), emit)
                    .unwrap();
            };
            let drained = gateway_output.borrow().clone().unwrap();
            // No scheduler turn between queueing the FIR and removing its
            // only contributor. The local viewer still holds the same binding.
            picture(c, &drained, Need::Refresh);
            right.attachment(b, c, false, emit).unwrap();
            assert!(
                local_output
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .request_picture(Need::Loss, || true)
            );
            while (forward.get(), reverse.get()) != (1, 0) {
                progress.notified().await;
            }
            assert!(!visible.get());
            assert_eq!(left.router(low).unwrap().region().session(b), Some(session));
            let during = Original {
                position: 2u32.into(),
                ..packet
            };
            outbound.offer(image(during), Instant::now()).unwrap();
            while arrivals.borrow().len() < 4 {
                progress.notified().await;
            }
            assert_eq!(arrivals.borrow()[3], (b, during.position));
            if profile.is_video() {
                assert_eq!(pictures.recv().await, Some(Need::Loss));
            }
            right.attachment(b, c, true, emit).unwrap();
            while (forward.get(), reverse.get()) != (3, 1) {
                progress.notified().await;
            }
            assert!(visible.get());
            let after = Original {
                position: 3u32.into(),
                ..packet
            };
            let restored = gateway_output.borrow().clone().unwrap();
            assert!(!drained.is_live());
            assert!(restored.is_live());
            picture(c, &drained, Need::Refresh);
            assert!(restored.request_picture(Need::Refresh, || true));
            assert!(
                local_output
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .request_picture(Need::Refresh, || true)
            );
            if profile.is_video() {
                assert_eq!(pictures.recv().await, Some(Need::Refresh));
            }
            outbound.offer(image(after), Instant::now()).unwrap();
            while arrivals.borrow().len() < 6 || copies.borrow().len() < 4 {
                progress.notified().await;
            }
            arrivals.borrow_mut()[4..].sort_unstable();
            assert_eq!(
                arrivals.borrow()[4..],
                [(c, after.position), (b, after.position)]
            );
            copies.borrow_mut().sort_unstable();
            {
                let copies = copies.borrow();
                let (source, ssrc, index) = copies[0];
                assert_eq!(source, a);
                assert_eq!(copies[1..3], [(a, ssrc, index + 1), (a, ssrc, index + 2)]);
                assert_eq!(copies[3].0, b);
            }
            let dialer = left.operator();
            let listener = right.operator();
            // Do not poll the member between these submissions. Cancel the
            // first caller after enqueue: its credit still belongs to the FIFO.
            pulsebeam_runtime::select! {
                biased;
                _ = listener.status(b, a) => panic!("status completed without the driver"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(
                listener.costs(b, &[(a, 1)]).await.unwrap_err().to_string(),
                "Fabric operator busy"
            );
            let old = listener.disable(b, a).await.unwrap();
            assert!(right.router(high).unwrap().region().session(a).is_none());
            assert!(!visible.get());
            assert_eq!(reverse.get(), 0);
            while forward.get() != 0 {
                progress.notified().await;
            }
            let ticket = right.disable(b, a, emit).unwrap();
            assert!(right.restore(old, 1232, 1232, emit).is_err());
            assert!(right.restore(ticket, 1231, 1232, emit).is_err());
            assert!(right.restore(ticket, 1232, 1231, emit).is_err());
            let dial = left.disable(a, b, emit).unwrap();
            left.submit(a, Input::Costs(&[(b, 73)]), emit).unwrap();
            assert!(
                left.router(low)
                    .unwrap()
                    .region()
                    .local()
                    .neighbor
                    .is_empty()
            );
            right.restore(ticket, 1232, 1232, emit).unwrap();
            assert!(right.restore(ticket, 1232, 1232, emit).is_err());
            left.restore(dial, 1232, 1232, emit).unwrap();
            while (forward.get(), reverse.get()) != (3, 1) {
                progress.notified().await;
            }
            let restored_session = left.router(low).unwrap().region().session(b).unwrap();
            assert_ne!(session, restored_session);
            assert_eq!(left.router(low).unwrap().region().local().cost, [73]);
            left.submit(a, Input::Costs(&[(b, 28)]), emit).unwrap();
            let old_material = files[0].load().unwrap();
            dialer.revoke(low).await.unwrap();
            listener.revoke(low).await.unwrap();
            assert!(!dialer.status(a, b).await.unwrap().authorized);
            assert!(!listener.status(b, a).await.unwrap().authorized);
            assert!(left.router(low).unwrap().region().session(b).is_none());
            assert!(right.router(high).unwrap().region().session(a).is_none());
            assert_eq!((forward.get(), reverse.get()), (0, 0));
            assert!(!visible.get());
            assert!(
                left.replace_credential(low, old_leaf.clone(), std::slice::from_ref(&old_material))
                    .is_err()
            );
            let (next, keys) = loopback_manifest(link, &dirs, members, false).unwrap();
            let dial_leaf = next.routers[0].certificate_der.clone();
            let listen_leaf = next.routers[1].certificate_der.clone();
            assert!(
                dialer
                    .replace_credential(low, dial_leaf.clone(), vec![keys[1].load().unwrap()])
                    .await
                    .is_err()
            );
            for host in [&left, &right] {
                host.revoke(high, emit).unwrap();
            }
            dialer
                .replace_credential(low, dial_leaf.clone(), vec![keys[0].load().unwrap()])
                .await
                .unwrap();
            listener
                .replace_credential(low, dial_leaf, vec![])
                .await
                .unwrap();
            pulsebeam_runtime::task::yield_now().await;
            assert!(right.router(high).unwrap().region().session(a).is_none());
            dialer
                .replace_credential(high, listen_leaf.clone(), vec![keys[0].load().unwrap()])
                .await
                .unwrap();
            listener
                .replace_credential(high, listen_leaf, vec![keys[1].load().unwrap()])
                .await
                .unwrap();
            while (forward.get(), reverse.get()) != (3, 1) {
                progress.notified().await;
            }
            let renewed = left.router(low).unwrap().region().session(b).unwrap();
            assert_ne!(restored_session, renewed);
            assert_eq!(left.router(low).unwrap().region().local().cost, [28]);
            assert_eq!(
                right
                    .router(high)
                    .unwrap()
                    .region()
                    .snapshot(a)
                    .unwrap()
                    .cost,
                [28]
            );
            assert!(!restored.is_live());
            assert!(gateway_output.borrow().as_ref().unwrap().is_live());
            // A retired viewing ticket cannot request a picture on the new
            // association. The replacement must accept its own first FIR.
            assert!(!restored.request_picture(Need::Loss, || true));
            assert!(
                gateway_output
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .request_picture(Need::Refresh, || true)
            );
            if profile.is_video() {
                assert_eq!(pictures.recv().await, Some(Need::Refresh));
            }
            outbound.offer(image(after), Instant::now()).unwrap();
            let fresh = Original {
                position: 4u32.into(),
                ..packet
            };
            outbound.offer(image(fresh), Instant::now()).unwrap();
            // The repeated original must not consume a transmission on the new
            // association. Only the fresh original crosses, once for both viewers.
            while arrivals.borrow().len() < 8 || copies.borrow().len() < 5 {
                progress.notified().await;
            }
            arrivals.borrow_mut()[6..].sort_unstable();
            assert_eq!(
                arrivals.borrow()[6..],
                [(c, fresh.position), (b, fresh.position)]
            );
            left.submit(a, Input::Release(viewer), emit).unwrap();
            for owner in [b, c] {
                right.submit(owner, Input::Release(viewer), emit).unwrap();
            }
            while (forward.get(), reverse.get()) != (0, 0) {
                progress.notified().await;
            }
            assert!(visible.get());
            right.submit(c, Input::Release(observer), emit).unwrap();
            while right
                .router(high)
                .unwrap()
                .declarations()
                .supply(sent)
                .is_some()
            {
                progress.notified().await;
            }
            while left
                .router(low)
                .unwrap()
                .declarations()
                .exported(crate::cluster::fabric::interest::Port::Peer(renewed), sent)
                .is_some()
            {
                pulsebeam_runtime::task::yield_now().await;
            }
            assert_eq!(arrivals.borrow().len(), 8);
            assert_eq!(copies.borrow().len(), 5);
            assert_eq!(copies.borrow()[4].0, a);
            assert!(pictures.try_recv().is_err());
            left.revoke(low, emit).unwrap();
            assert!(
                left.replace_credential(low, old_leaf, &[old_material])
                    .is_err()
            );
            assert!(left.router(low).unwrap().region().session(b).is_none());
        };
        timeout(Duration::from_secs(3), async {
        pulsebeam_runtime::select! {
            result=left.run(pulsebeam_runtime::sync::CancellationToken::new(),emit)=>panic!("dialer stopped: {result:?}"),
            result=right.run(pulsebeam_runtime::sync::CancellationToken::new(),emit)=>panic!("listener stopped: {result:?}"),
            ()=scenario=>{}
        }
    })
    .await
    .unwrap();
        assert!(left.operator().status(a, b).await.is_err());
        assert!(right.operator().disable(b, a).await.is_err());
        first.finish().await.unwrap();
        second.finish().await.unwrap();
        for dir in &dirs {
            assert!(Boot::allocate(dir.path()).is_err());
        }
        drop((left, right));
        for dir in &dirs {
            assert_eq!(Boot::allocate(dir.path()).unwrap().generation, 3);
        }
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn client_certificate_expiry_bounds_both_roles_and_cancels_protected_media() {
    use std::time::SystemTime;
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let issue = |expiry| {
        let (dial, listen) = fixture::issue_identities(false, false, Some(expiry))?;
        with_identities(addr, dial, listen)
    };
    assert!(issue(SystemTime::now() - Duration::from_secs(60)).is_err());
    let (client, server) = issue(SystemTime::now() + Duration::from_secs(600)).unwrap();
    assert_eq!(client.not_after, server.not_after);
    let (a, b) = pair(&listener, &client, &server).await;
    let mut a = a.unwrap();
    let mut b = b.unwrap();
    // Expiry, not silence, must retire the active client. Keep the peer
    // connected and delay its exporter until after the same credential lapses.
    a.policy.idle = Duration::from_secs(700);
    a.policy.silence = Duration::from_secs(800);
    b.policy.silence = a.policy.silence;
    pulsebeam_runtime::time::pause();
    let remaining = a.expires.duration_since(Instant::now());
    assert!((Duration::from_secs(540)..=Duration::from_secs(600)).contains(&remaining));
    let (_keep, rx) = mpsc::channel(1);
    let (held, mut cancelled) = pulsebeam_runtime::sync::oneshot::channel::<()>();
    let error = a
        .run_protected(
            2,
            4,
            Reporting::new(NonZeroU64::new(100_000).unwrap(), 1, 120).unwrap(),
            rx,
            |_| Ok(()),
            async move |_| {
                let _held = held;
                std::future::pending().await
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Fabric credential expired");
    assert_eq!(client.slot.available_permits(), 1);
    assert!(matches!(
        cancelled.try_recv(),
        Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Closed)
    ));
    pulsebeam_runtime::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        b.export_srtp(&mut [0; 56]).unwrap_err().to_string(),
        "Fabric credential expired"
    );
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
async fn setup_timeout_releases_the_slot_during_connect_and_tls() {
    let listener = tcp::bind("[::1]:0".parse().unwrap()).await.unwrap();
    let (client, server) = neighbors(listener.local_addr().unwrap(), false, false).unwrap();
    pulsebeam_runtime::time::pause();
    let start = Instant::now();
    let Err(error) = client.establish(start, std::future::pending()).await else {
        panic!("activated during connect")
    };
    assert!(error.to_string().contains("setup expired"));
    assert!(start.elapsed() >= client.policy.setup);
    assert_eq!(client.slot.available_permits(), 1);
    pulsebeam_runtime::time::resume();
    let (raw, accepted) = pulsebeam_runtime::join!(
        tcp::connect_from(client.policy.remote.ip(), client.policy.remote),
        listener.accept()
    );
    let _silent_peer = raw.unwrap();
    let (tcp, _) = accepted.unwrap();
    pulsebeam_runtime::time::pause();
    let accepted_at = Instant::now();
    pulsebeam_runtime::time::advance(Duration::from_secs(2)).await;
    let Err(error) = server.accept(tcp, accepted_at).await else {
        panic!("activated during TLS")
    };
    assert!(error.to_string().contains("setup expired"));
    assert!((server.policy.setup..Duration::from_millis(3005)).contains(&accepted_at.elapsed()));
    assert_eq!(server.slot.available_permits(), 1);
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn setup_requires_both_hellos_before_the_original_deadline() {
    use pulsebeam_runtime::time::{pause, sleep};
    #[derive(Debug, Clone, Copy)]
    enum Stall {
        Withhold,
        Prefix,
        Trickle,
        Write,
        Invalid,
    }
    let (client, _) = neighbors("[::1]:1234".parse().unwrap(), false, false).unwrap();
    let policy = client.policy;
    pause();
    for stall in [
        Stall::Withhold,
        Stall::Prefix,
        Stall::Trickle,
        Stall::Write,
        Stall::Invalid,
    ] {
        let start = Instant::now();
        let deadline = start.checked_add(policy.setup).unwrap();
        let (stream, mut peer) = pulsebeam_runtime::io::duplex(4);
        let setup = exchange(policy, deadline, async {
            sleep(Duration::from_secs(2)).await;
            Ok(stream)
        });
        let other = async {
            use prost::Message;
            let body = Body::Hello(Hello {
                version: u32::from(matches!(stall, Stall::Invalid)),
                node: policy.peer.id.get(),
                udp_port: policy.peer.udp_port.get().into(),
                receive_limit: 1232,
            });
            let message = super::super::wire::Envelope { body: Some(body) };
            let mut hello = u32::try_from(message.encoded_len())
                .unwrap()
                .to_be_bytes()
                .to_vec();
            message.encode(&mut hello).unwrap();
            if matches!(stall, Stall::Write | Stall::Invalid) {
                // Do not drain the local Hello. Its prefix fills the pipe.
                peer.write_all(&hello).await.unwrap();
                return;
            }
            let mut input = Inbound::new(policy.local.id, policy.local.udp_port, policy.ceiling);
            read_frame(&mut peer, &mut input).await.unwrap();
            if matches!(stall, Stall::Withhold) {
                return;
            }
            peer.write_all(&hello[..4]).await.unwrap();
            if matches!(stall, Stall::Trickle) {
                for byte in &hello[4..8] {
                    sleep(Duration::from_millis(200)).await;
                    peer.write_all(&[*byte]).await.unwrap();
                }
            }
        };
        let (result, ()) = pulsebeam_runtime::join!(setup, other);
        let Err(error) = result else {
            panic!("activated: {stall:?}")
        };
        if matches!(stall, Stall::Invalid) {
            assert!(error.to_string().contains("invalid incoming record"));
            assert!(Instant::now() < deadline);
        } else {
            assert!(
                error.to_string().contains("setup expired"),
                "{stall:?}: {error}"
            );
            assert!((policy.setup..Duration::from_millis(3005)).contains(&start.elapsed()));
        }
    }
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
