use super::{fixture_ingress::Inbox, *};
use crate::{
    ice_aliases::{IceAliasWriter, Target},
    route::RoutePartition,
    route::TransportRoute,
};
#[cfg(feature = "sim")]
use pulsebeam_runtime::io::AsyncWriteExt;

fn address(epoch: u16) -> NodeTransportAddress {
    NodeTransportAddress::new(TransportRoute::new(RoutePartition::new(0), 7), epoch)
}

fn stun(address: NodeTransportAddress) -> Vec<u8> {
    crate::ice_aliases::fixture_stun_request(pulsebeam_steer::IceUfrag::new(
        0,
        0,
        pulsebeam_steer::WireIceToken::from_raw(u32::from(address.epoch - 1)),
        0,
    ))
}

fn host() -> IpAddr {
    pulsebeam_runtime::testing::test_host_ip("192.168.250.101")
}

async fn start(limits: Limits) -> (Service, SocketAddr, Inbox) {
    start_with_admission(limits, CancellationToken::new()).await
}

async fn start_with_admission(
    limits: Limits,
    stop: CancellationToken,
) -> (Service, SocketAddr, Inbox) {
    let aliases = IceAliases::new();
    let mut writer = IceAliasWriter::new(aliases.clone());
    let ports: Vec<_> = (1..=2)
        .map(|epoch| {
            let target = Target {
                address: address(epoch),
                connection: ConnectionId::new(),
            };
            let (token, wire_epoch) = writer.reserve(target, time::Instant::now()).unwrap();
            assert_eq!((token.get(), wire_epoch), (u32::from(epoch - 1), 0));
            assert!(writer.activate(target));
            writer.ingress(target).unwrap()
        })
        .collect();
    let inbox = Inbox::attach(limits.inbox_capacity, ports).await;
    let (service, bound) = Service::start(
        "127.0.0.1:0".parse().unwrap(),
        vec![],
        Routing {
            cluster_id: 0,
            node_id: 0,
            aliases,
        },
        limits,
        1,
        None,
        stop,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    (service, bound, inbox)
}

#[test]
fn admission_shutdown_closes_pending_sockets_but_preserves_claimed_writer() {
    pulsebeam_runtime::testing::run_local(host(), async {
        let stop = CancellationToken::new();
        let limits = Limits {
            first_stun_timeout: Duration::from_secs(30),
            ..Limits::default()
        };
        let (service, bound, mut inbox) = start_with_admission(limits, stop.clone()).await;
        let connect = async || {
            let client = TcpStream::connect(bound).await.unwrap();
            tcp::split(client, 1500).unwrap()
        };
        let (mut pending, _pending_write) = connect().await;
        let (mut queued, mut queued_write) = connect().await;
        queued_write.send(&stun(address(1))).await.unwrap();
        let Some(TcpIngress::Adopt {
            flow: mut queued_flow,
            reply: queued_reply,
            ..
        }) = inbox.receiver.recv().await
        else {
            panic!("missing queued adoption");
        };
        let (mut adopted, mut adopted_write) = connect().await;
        adopted_write.send(&stun(address(1))).await.unwrap();
        let Some(TcpIngress::Adopt {
            mut flow, reply, ..
        }) = inbox.receiver.recv().await
        else {
            panic!("missing adoption");
        };
        assert!(flow.claim_admission());
        stop.cancel();
        assert!(!queued_flow.claim_admission());
        time::timeout(Duration::from_secs(1), async {
            assert!(pending.recv().await.unwrap().is_none());
            assert!(queued.recv().await.unwrap().is_none());
        })
        .await
        .expect("pending sockets must close without waiting for first STUN or adoption reply");
        drop(queued_reply);
        reply.send(true).unwrap();
        assert!(flow.try_send(b"drain"));
        let payload = time::timeout(Duration::from_secs(1), adopted.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload.as_deref(), Some(b"drain".as_slice()));
        service.finish().await.unwrap();
    });
}

#[test]
fn first_stun_is_delivered_once_and_ack_fences_following_frames() {
    pulsebeam_runtime::testing::run_local(host(), async {
        let limits = Limits {
            max_frame_bytes: 128,
            inbox_capacity: 2,
            stalled_io_timeout: Duration::from_millis(50),
            ..Limits::default()
        };
        let (service, bound, mut inbox) = start(limits).await;
        let client = TcpStream::connect(bound).await.unwrap();
        let (mut read, mut write) = pulsebeam_runtime::net::tcp::split(client, 128).unwrap();
        let binding = stun(address(1));
        write.send(&[]).await.unwrap();
        write.send(&binding).await.unwrap();
        write.send(b"next").await.unwrap();
        let Some(TcpIngress::Adopt {
            flow,
            first_stun,
            reply,
        }) = inbox.receiver.recv().await
        else {
            panic!("missing adoption");
        };
        assert_eq!(first_stun.packet, binding);
        assert_eq!(first_stun.route.address, address(1));
        let route = flow.route;
        drop(first_stun);
        assert!(
            pulsebeam_runtime::time::timeout(Duration::from_millis(1), inbox.receiver.recv())
                .await
                .is_err()
        );
        reply.send(true).unwrap();
        let Some(TcpIngress::Frame(packet)) = inbox.receiver.recv().await else {
            panic!("missing following frame");
        };
        assert_eq!(packet.route, route);
        assert_eq!(packet.packet, b"next");
        drop(packet);
        // An idle authenticated flow is not a stalled partial frame.
        pulsebeam_runtime::time::sleep(Duration::from_millis(120)).await;
        assert!(flow.is_open());
        let ticket = Handoff {
            destination: route.address,
            branch: crate::fabric_node::router::FabricLocalBranch::from_scope(
                pulsebeam_rtc::MediaScope::new(std::num::NonZeroU128::MIN),
            )
            .unwrap(),
            ingress: None,
            id: 7,
        };
        let prepared = flow.prepare_write(b"reply", ticket).unwrap();
        assert_eq!(prepared.route, route);
        assert_eq!(prepared.ticket, ticket);
        assert!(
            pulsebeam_runtime::time::timeout(Duration::from_millis(1), read.recv())
                .await
                .is_err()
        );
        assert!(prepared.submit().is_some());
        assert_eq!(&read.recv().await.unwrap().unwrap()[..], b"reply");
        let Some(TcpIngress::WriteCompleted {
            route: completed,
            completion,
        }) = inbox.receiver.recv().await
        else {
            panic!("missing write completion");
        };
        assert_eq!(completed, route);
        assert_eq!(
            completion,
            WriteCompletion {
                ticket,
                outcome: tcp::WriteOutcome::Written
            }
        );
        let stale = flow
            .prepare_write(b"stale", Handoff { id: 8, ..ticket })
            .unwrap();
        let retirement = flow.retirement();
        assert!(!retirement.is_retired());
        retirement.cancel();
        let mut wake = WriterRetirementWake::default();
        std::future::poll_fn(|cx| wake.poll(cx, Some(&retirement))).await;
        assert!(read.recv().await.unwrap().is_none());
        drop(flow);
        assert!(
            matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed, .. }) if closed == route)
        );

        use pulsebeam_runtime::io::{AsyncReadExt, AsyncWriteExt};
        let mut client = TcpStream::connect(bound).await.unwrap();
        client
            .write_all(&u16::try_from(binding.len()).unwrap().to_be_bytes())
            .await
            .unwrap();
        client.write_all(&binding).await.unwrap();
        let Some(TcpIngress::Adopt {
            flow,
            first_stun,
            reply,
        }) = inbox.receiver.recv().await
        else {
            panic!("missing replacement adoption");
        };
        assert_eq!(first_stun.packet, binding);
        drop(first_stun);
        assert_eq!(flow.route.address, route.address);
        assert_ne!(flow.route.id, route.id);
        reply.send(true).unwrap();
        assert!(stale.submit().is_none());
        assert!(flow.try_send(b"fresh"));
        let mut wire = [0; 7];
        client.read_exact(&mut wire).await.unwrap();
        assert_eq!(&wire, b"\0\x05fresh");
        let replacement = flow.route;
        drop(flow);
        assert!(
            matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed, .. }) if closed == replacement)
        );
        assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
        service.finish().await.unwrap();
    });
}

#[cfg(not(feature = "sim"))]
async fn drive_adopted<W>(
    writer: W,
    outgoing: mpsc::Receiver<WriteFrame<Handoff>>,
    read: impl Future<Output = io::Result<()>>,
    cancel: &CancellationToken,
    timeout: Duration,
    send: impl AsyncFnMut(&mut W, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let exit = tcp::drive_writer(writer, outgoing, read, cancel, timeout, send, |_| false).await;
    assert!(exit.completions.is_empty());
    exit.result
}

#[cfg(not(feature = "sim"))]
#[test]
fn adopted_writer_is_fenced_by_socket_incarnation_at_every_small_split() {
    use std::{
        cell::{Cell, RefCell},
        future::{pending, poll_fn},
        pin::pin,
        task::{Context, Poll, Waker},
    };

    #[derive(Clone, Copy, Debug)]
    enum Disposition {
        Hold,
        Resume,
        Fail,
    }

    struct LocalWriter<'a> {
        wire: &'a RefCell<Vec<u8>>,
        split: Option<usize>,
        disposition: &'a Cell<Disposition>,
        closed: &'a Cell<bool>,
    }

    impl Drop for LocalWriter<'_> {
        fn drop(&mut self) {
            self.closed.set(true);
        }
    }

    impl LocalWriter<'_> {
        async fn send(&mut self, packet: &[u8]) -> io::Result<()> {
            // Script a prefix from the local writer. Real short byte writes and
            // framing are checked independently against raw bytes in pulsebeam-tcp.
            let wire = match packet {
                b"abc" => b"\0\x03abc".as_slice(),
                b"queued" => b"\0\x06queued",
                b"new" => b"\0\x03new",
                _ => panic!("unexpected queued packet: {packet:?}"),
            };
            let cut = self.split.take().unwrap_or(wire.len());
            self.wire.borrow_mut().extend_from_slice(&wire[..cut]);
            if cut < wire.len() {
                poll_fn(|_| match self.disposition.get() {
                    Disposition::Hold => Poll::Pending,
                    Disposition::Resume => Poll::Ready(Ok(())),
                    Disposition::Fail => {
                        Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))
                    }
                })
                .await?;
                self.wire.borrow_mut().extend_from_slice(&wire[cut..]);
            }
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Resume,
        Close,
        Fail,
    }

    pulsebeam_runtime::testing::run_local(host(), async {
        let local = SocketAddr::new(host(), 6000);
        let remote = SocketAddr::new(host(), 5000);
        let address = address(1);
        let mut cx = Context::from_waker(Waker::noop());
        let old_frame = b"\0\x03abc";
        for cut in 0..=old_frame.len() {
            for ending in [Ending::Resume, Ending::Close, Ending::Fail] {
                if cut == old_frame.len() && matches!(ending, Ending::Fail) {
                    continue;
                }
                let (old, outgoing) = fixture(address, local, remote, 2);
                let old_wire = RefCell::new(Vec::new());
                let old_closed = Cell::new(false);
                let disposition = Cell::new(Disposition::Hold);
                let mut old_owner = pin!(drive_adopted(
                    LocalWriter {
                        wire: &old_wire,
                        closed: &old_closed,
                        split: Some(cut),
                        disposition: &disposition
                    },
                    outgoing,
                    pending(),
                    &old.cancel,
                    Duration::from_secs(2),
                    async |socket: &mut LocalWriter<'_>, packet| socket.send(packet).await,
                ));
                assert!(old.try_send(b"abc"));
                assert!(old_owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(*old_wire.borrow(), &old_frame[..cut]);
                assert!(old.try_send(b"queued"));

                // Reuse every routing component except the flow incarnation.
                let (replacement, outgoing) = fixture(address, local, remote, 2);
                assert_ne!(old.route.id, replacement.route.id);
                let fresh_wire = RefCell::new(Vec::new());
                let fresh_closed = Cell::new(false);
                let fresh_disposition = Cell::new(Disposition::Resume);
                let mut fresh_owner = pin!(drive_adopted(
                    LocalWriter {
                        wire: &fresh_wire,
                        closed: &fresh_closed,
                        split: None,
                        disposition: &fresh_disposition
                    },
                    outgoing,
                    pending(),
                    &replacement.cancel,
                    Duration::from_secs(2),
                    async |socket: &mut LocalWriter<'_>, packet| socket.send(packet).await,
                ));
                assert!(replacement.try_send(b"new"));
                assert!(fresh_owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(*fresh_wire.borrow(), b"\0\x03new");
                assert_eq!(*old_wire.borrow(), &old_frame[..cut]);

                let expected = match ending {
                    Ending::Resume => {
                        disposition.set(Disposition::Resume);
                        assert!(old_owner.as_mut().poll(&mut cx).is_pending());
                        assert!(!old_closed.get());
                        old.cancel.cancel();
                        assert!(matches!(
                            old_owner.as_mut().poll(&mut cx),
                            Poll::Ready(Ok(()))
                        ));
                        b"\0\x03abc\0\x06queued".as_slice()
                    }
                    Ending::Close => {
                        old.cancel.cancel();
                        assert!(matches!(
                            old_owner.as_mut().poll(&mut cx),
                            Poll::Ready(Ok(()))
                        ));
                        &old_frame[..cut]
                    }
                    Ending::Fail => {
                        disposition.set(Disposition::Fail);
                        let Poll::Ready(Err(error)) = old_owner.as_mut().poll(&mut cx) else {
                            panic!("missing injected write failure at {cut}");
                        };
                        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                        &old_frame[..cut]
                    }
                };
                assert_eq!(*old_wire.borrow(), expected, "{ending:?} at {cut}");
                assert!(old_closed.get());
                assert!(!old.is_open());
                assert!(!old.try_send(b"queued"));
                assert!(replacement.is_open());
                assert!(fresh_owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(*fresh_wire.borrow(), b"\0\x03new");
                replacement.cancel.cancel();
                assert!(matches!(
                    fresh_owner.as_mut().poll(&mut cx),
                    Poll::Ready(Ok(()))
                ));
                assert!(fresh_closed.get());
            }
        }
    });
}

#[test]
fn frame_quota_follows_deferred_input_and_egress_full_retires_flow() {
    pulsebeam_runtime::testing::run_local(host(), async {
        let local = SocketAddr::new(host(), 6000);
        let remote = SocketAddr::new(host(), 5000);
        let (flow, _outgoing) = fixture(address(1), local, remote, 1);
        let route = flow.route;
        let sender = FrameBudget::new(1);
        let packet = sender
            .packet(route, b"pending", ReceiveTime::now())
            .unwrap();
        assert!(
            sender
                .packet(route, b"overflow", ReceiveTime::now())
                .is_err()
        );
        let (accepted, _, _) = crate::control::application_only_test_connection_and_binding();
        let mut transport = crate::participant::transport::RtcDriver::new(
            accepted,
            route.address,
            8,
            pulsebeam_runtime::time::Instant::now(),
            #[cfg(feature = "sim")]
            tracing::Span::none(),
        );
        assert!(transport.bind_tcp_flow(flow));
        assert!(transport.enqueue_tcp(packet));
        // The accepted packet still owns its frame quota while deferred inside RTC.
        assert!(
            sender
                .packet(route, b"overflow", ReceiveTime::now())
                .is_err()
        );
        transport.receive_pending(pulsebeam_runtime::time::Instant::now());
        assert!(
            sender
                .packet(route, b"released", ReceiveTime::now())
                .is_ok()
        );
        let (flow, _outgoing) = fixture(address(1), local, remote, 1);
        assert!(flow.try_send(b"one"));
        assert!(!flow.try_send(b"two"));
        assert!(!flow.is_open());
        assert!(!flow.try_send(b"three"));
    });
}

#[test]
fn full_inbox_releases_socket_before_fifo_close_and_shutdown_cancels_notice_wait() {
    pulsebeam_runtime::testing::run_local(host(), async {
        for shutdown_while_full in [false, true] {
            let limits = Limits {
                max_frame_bytes: 128,
                inbox_capacity: 2,
                ..Limits::default()
            };
            let (service, bound, mut inbox) = start(limits).await;
            let client = TcpStream::connect(bound).await.unwrap();
            let (mut read, mut write) = pulsebeam_runtime::net::tcp::split(client, 128).unwrap();
            write.send(&stun(address(1))).await.unwrap();
            let Some(TcpIngress::Adopt {
                flow,
                first_stun,
                reply,
            }) = inbox.receiver.recv().await
            else {
                panic!("missing adoption");
            };
            let route = flow.route;
            drop(first_stun);
            reply.send(true).unwrap();
            for packet in [b"one".as_slice(), b"two", b"overflow"] {
                write.send(packet).await.unwrap();
            }
            // No consumer space is available for Closed yet, but the socket is already retired.
            assert!(matches!(read.recv().await, Ok(None) | Err(_)));
            assert!(!flow.is_open());
            if shutdown_while_full {
                service.finish().await.unwrap();
            } else {
                for expected in [b"one".as_slice(), b"two"] {
                    let Some(TcpIngress::Frame(packet)) = inbox.receiver.recv().await else {
                        panic!("missing accepted frame");
                    };
                    assert_eq!(packet.route, route);
                    assert_eq!(packet.packet, expected);
                }
                assert!(
                    matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed, .. }) if closed == route)
                );
                service.finish().await.unwrap();
            }
        }
    });
}

#[test]
fn admission_caps_and_first_stun_deadline_release_capacity() {
    pulsebeam_runtime::testing::run_local(host(), async {
        for (pending_cap, ip_cap, active_cap) in [(1, 8, 8), (8, 1, 8), (8, 8, 1)] {
            let limits = Limits {
                max_pending: pending_cap,
                max_per_ip: ip_cap,
                max_connections: active_cap,
                first_stun_timeout: Duration::from_secs(1),
                max_frame_bytes: 128,
                ..Limits::default()
            };
            let (service, bound, mut inbox) = start(limits).await;
            let client = TcpStream::connect(bound).await.unwrap();
            let (mut first_read, mut first_write) =
                pulsebeam_runtime::net::tcp::split(client, 128).unwrap();
            let flow = if active_cap == 1 {
                first_write.send(&stun(address(1))).await.unwrap();
                let Some(TcpIngress::Adopt {
                    flow,
                    first_stun,
                    reply,
                }) = inbox.receiver.recv().await
                else {
                    panic!("missing adoption");
                };
                drop(first_stun);
                reply.send(true).unwrap();
                Some(flow)
            } else {
                // Keep one connection pending, without a complete first STUN.
                first_write.send(&[]).await.unwrap();
                None
            };
            let second = TcpStream::connect(bound).await.unwrap();
            let (mut second_read, mut second_write) =
                pulsebeam_runtime::net::tcp::split(second, 128).unwrap();
            let _ = second_write.send(&stun(address(1))).await;
            assert!(matches!(second_read.recv().await, Ok(None) | Err(_)));
            if active_cap == 1 {
                let route = flow.as_ref().unwrap().route;
                drop(flow);
                assert!(
                    matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed, .. }) if closed == route)
                );
            } else {
                assert!(matches!(first_read.recv().await, Ok(None) | Err(_)));
            }
            let third = TcpStream::connect(bound).await.unwrap();
            let (_, mut third_write) = pulsebeam_runtime::net::tcp::split(third, 128).unwrap();
            third_write.send(&stun(address(2))).await.unwrap();
            let Some(TcpIngress::Adopt {
                first_stun,
                reply,
                flow,
            }) = inbox.receiver.recv().await
            else {
                panic!("capacity was not released");
            };
            assert_eq!(flow.route.address, address(2));
            drop(first_stun);
            reply.send(true).unwrap();
            drop(flow);
            service.finish().await.unwrap();
        }
    });
}

#[test]
fn routing_hint_and_pre_auth_nulls_are_untrusted_and_bounded() {
    pulsebeam_runtime::testing::run_local(host(), async {
        let limits = Limits {
            max_frame_bytes: 128,
            ..Limits::default()
        };
        let (service, bound, mut inbox) = start(limits).await;
        let aliases = IceAliases::new();
        let mut writer = crate::ice_aliases::IceAliasWriter::new(aliases.clone());
        let target = crate::ice_aliases::Target {
            address: address(1),
            connection: ConnectionId::new(),
        };
        let (token, epoch) = writer.reserve(target, time::Instant::now()).unwrap();
        assert!(writer.activate(target));
        let routing = Routing {
            cluster_id: 0,
            node_id: 0,
            aliases,
        };
        let valid = crate::ice_aliases::fixture_stun_request(pulsebeam_steer::IceUfrag::new(
            0, 0, token, epoch,
        ));
        assert_eq!(
            routing.candidate(&valid).map(|candidate| candidate.target),
            Some(target)
        );
        assert!(
            Routing {
                cluster_id: 1,
                ..routing.clone()
            }
            .candidate(&valid)
            .is_none()
        );
        assert!(
            Routing {
                node_id: 1,
                ..routing.clone()
            }
            .candidate(&valid)
            .is_none()
        );
        assert!(
            Routing {
                aliases: IceAliases::new(),
                ..routing
            }
            .candidate(&valid)
            .is_none()
        );
        for excess_nulls in [false, true] {
            let client = TcpStream::connect(bound).await.unwrap();
            let (mut read, mut write) = pulsebeam_runtime::net::tcp::split(client, 128).unwrap();
            if excess_nulls {
                for _ in 0..9 {
                    let _ = write.send(&[]).await;
                }
            } else {
                write.send(b"not STUN").await.unwrap();
            }
            assert!(matches!(read.recv().await, Ok(None) | Err(_)));
            assert!(inbox.receiver.try_recv().is_err());
        }
        service.finish().await.unwrap();
    });
}

#[cfg(feature = "sim")]
#[test]
fn stalled_partial_reader_and_writer_close_with_virtual_time() {
    let mut sim = turmoil::Builder::new().tcp_capacity(1).build();
    sim.client(host(), async {
        for stalled_writer in [false, true] {
            let limits = Limits {
                max_frame_bytes: usize::from(u16::MAX),
                stalled_io_timeout: Duration::from_millis(50),
                ..Limits::default()
            };
            let (service, bound, mut inbox) = start(limits).await;
            let mut client = TcpStream::connect(bound).await.unwrap();
            let binding = stun(address(1));
            client.write_all(&u16::try_from(binding.len()).unwrap().to_be_bytes()).await.unwrap();
            client.write_all(&binding).await.unwrap();
            let Some(TcpIngress::Adopt { flow, first_stun, reply }) = inbox.receiver.recv().await else { panic!("missing adoption"); };
            let route = flow.route;
            drop(first_stun);
            reply.send(true).unwrap();
            if stalled_writer {
                assert!(flow.try_send(&vec![1; usize::from(u16::MAX)]));
            } else {
                client.write_all(&[0]).await.unwrap();
            }
            assert!(matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed, .. }) if closed == route));
            assert!(!flow.is_open());
            service.finish().await.unwrap();
        }
        Ok(())
    });
    sim.run().unwrap();
}
