use super::*;
use crate::{id::ShardId, route::TransportRoute};
#[cfg(feature = "sim")]
use pulsebeam_runtime::io::AsyncWriteExt;

fn address(epoch: u16) -> NodeTransportAddress {
    NodeTransportAddress::new(TransportRoute::new(ShardId::new(0), 7), epoch)
}

fn stun(address: NodeTransportAddress) -> Vec<u8> {
    let server = IceUfrag::new(0, 0, address.route, address.epoch).encode();
    let value = format!("{server}:client");
    let padded = (value.len() + 3) & !3;
    let mut packet = Vec::new();
    packet.extend_from_slice(&[0, 1]);
    packet.extend_from_slice(&u16::try_from(4 + padded).unwrap().to_be_bytes());
    packet.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    packet.extend_from_slice(&[0; 12]);
    packet.extend_from_slice(&[0, 6]);
    packet.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
    packet.extend_from_slice(value.as_bytes());
    packet.resize(24 + padded, 0);
    packet
}

fn host() -> IpAddr {
    pulsebeam_runtime::testing::test_host_ip("192.168.250.101")
}

async fn start(limits: Limits) -> (Service, SocketAddr, Inbox) {
    let (sender, inbox) = inbox(limits.inbox_capacity, limits.max_frame_bytes).unwrap();
    let (service, bound) = Service::start(
        "127.0.0.1:0".parse().unwrap(),
        vec![],
        Routing {
            cluster_id: 0,
            node_id: 0,
            shard_count: 1,
        },
        limits,
        vec![sender],
        None,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    (service, bound, inbox)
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
        assert!(flow.try_send(b"reply".to_vec()));
        assert_eq!(&read.recv().await.unwrap().unwrap()[..], b"reply");
        drop(flow);
        assert!(
            matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed }) if closed == route)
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
        assert!(flow.try_send(b"fresh".to_vec()));
        let mut wire = [0; 7];
        client.read_exact(&mut wire).await.unwrap();
        assert_eq!(&wire, b"\0\x05fresh");
        let replacement = flow.route;
        drop(flow);
        assert!(
            matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed }) if closed == replacement)
        );
        assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
        service.finish().await.unwrap();
    });
}

#[cfg(not(feature = "sim"))]
#[test]
fn adopted_writer_is_fenced_by_socket_incarnation_at_every_small_split() {
    use std::{
        cell::{Cell, RefCell},
        future::pending,
        pin::{Pin, pin},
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
        remaining: usize,
        disposition: &'a Cell<Disposition>,
        closed: &'a Cell<bool>,
    }

    impl Drop for LocalWriter<'_> {
        fn drop(&mut self) {
            self.closed.set(true);
        }
    }

    impl pulsebeam_runtime::io::AsyncWrite for LocalWriter<'_> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let count = if self.remaining == 0 {
                match self.disposition.get() {
                    Disposition::Hold => return Poll::Pending,
                    Disposition::Resume => bytes.len(),
                    Disposition::Fail => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                }
            } else {
                let count = self.remaining.min(bytes.len());
                self.remaining -= count;
                count
            };
            self.wire.borrow_mut().extend_from_slice(&bytes[..count]);
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Ending {
        Resume,
        Close,
        Revoke,
        Fail,
    }

    pulsebeam_runtime::testing::run_local(host(), async {
        let local = SocketAddr::new(host(), 6000);
        let remote = SocketAddr::new(host(), 5000);
        let address = address(1);
        let mut cx = Context::from_waker(Waker::noop());
        let old_frame = b"\0\x03abc";
        let (permit, _, _owners) = crate::fabric::WritePermit::fixture();
        for cut in 0..=old_frame.len() {
            for ending in [Ending::Resume, Ending::Close, Ending::Revoke, Ending::Fail] {
                if cut == old_frame.len() && matches!(ending, Ending::Revoke | Ending::Fail) {
                    continue;
                }
                let (old, outgoing) = fixture(address, local, remote, 2);
                let old_wire = RefCell::new(Vec::new());
                let old_closed = Cell::new(false);
                let disposition = Cell::new(Disposition::Hold);
                let mut old_owner = pin!(drive_adopted(
                    tcp::Writer::new(
                        LocalWriter {
                            wire: &old_wire,
                            closed: &old_closed,
                            remaining: cut,
                            disposition: &disposition
                        },
                        32
                    )
                    .unwrap(),
                    outgoing,
                    pending(),
                    &old.cancel,
                    Duration::from_secs(2),
                ));
                let mut expired = old
                    .try_send_tracked(
                        b"expired".to_vec(),
                        crate::fabric::WritePermit {
                            receiver_expiry: Some(
                                pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(0),
                            ),
                            ..permit.clone()
                        },
                    )
                    .unwrap();
                let mut old_receipt = old
                    .try_send_tracked(b"abc".to_vec(), permit.clone())
                    .unwrap();
                assert!(old_owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(expired.try_recv(), Ok(false));
                if cut < old_frame.len() {
                    assert!(matches!(
                        old_receipt.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ));
                }
                assert_eq!(*old_wire.borrow(), &old_frame[..cut]);
                let mut queued_receipt = old
                    .try_send_tracked(b"queued".to_vec(), permit.clone())
                    .unwrap();

                // Reuse every routing component except the flow incarnation.
                let (replacement, outgoing) = fixture(address, local, remote, 2);
                assert_ne!(old.route.id, replacement.route.id);
                let fresh_wire = RefCell::new(Vec::new());
                let fresh_closed = Cell::new(false);
                let fresh_disposition = Cell::new(Disposition::Resume);
                let mut fresh_owner = pin!(drive_adopted(
                    tcp::Writer::new(
                        LocalWriter {
                            wire: &fresh_wire,
                            closed: &fresh_closed,
                            remaining: 0,
                            disposition: &fresh_disposition
                        },
                        32
                    )
                    .unwrap(),
                    outgoing,
                    pending(),
                    &replacement.cancel,
                    Duration::from_secs(2),
                ));
                let mut fresh_receipt = replacement
                    .try_send_tracked(b"new".to_vec(), permit.clone())
                    .unwrap();
                assert!(fresh_owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(fresh_receipt.try_recv(), Ok(true));
                assert_eq!(*fresh_wire.borrow(), b"\0\x03new");
                assert_eq!(*old_wire.borrow(), &old_frame[..cut]);

                let mut old_receipt = Some(old_receipt);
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
                        use pulsebeam_runtime::rt::EndpointWrites;
                        let mut writes = EndpointWrites::<u8, u8, (), TcpFlowId>::default();
                        let (closed, drained) = oneshot::channel();
                        let cancel = old.cancellation();
                        writes.track_flow_socket(1, old.route.id, drained, move || {
                            cancel.cancel();
                        });
                        assert!(writes.track_flow_frame(
                            1,
                            old.route.id,
                            1,
                            old_receipt.take().unwrap()
                        ));
                        let (fence, mut fenced) = oneshot::channel();
                        writes.fence_frame(
                            1,
                            |flow, ticket| *flow == old.route.id && *ticket == 1,
                            fence,
                        );
                        let mut outcome = None;
                        let mut poll =
                            |writes: &mut EndpointWrites<_, _, _, _>, cx: &mut Context<'_>| {
                                writes.poll(
                                    cx,
                                    |_| panic!("fenced frame must not recheck authority"),
                                    |_, accepted| outcome = Some(accepted),
                                    |_, _| unreachable!(),
                                )
                            };
                        poll(&mut writes, &mut cx);
                        let fully_written = cut == old_frame.len();
                        assert_eq!(fenced.try_recv().is_ok(), fully_written);
                        assert!(!old_closed.get());
                        if cut == 0 {
                            assert!(old_owner.as_mut().poll(&mut cx).is_pending());
                            assert!(poll(&mut writes, &mut cx));
                            assert!(fenced.try_recv().is_ok());
                            assert!(!old_closed.get());
                        }
                        if fully_written || cut == 0 {
                            old.cancel.cancel();
                            assert!(matches!(
                                old_owner.as_mut().poll(&mut cx),
                                Poll::Ready(Ok(()))
                            ));
                            drop(closed);
                        } else {
                            assert!(
                                matches!(old_owner.as_mut().poll(&mut cx), Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied)
                            );
                            assert!(!poll(&mut writes, &mut cx));
                            assert!(matches!(
                                fenced.try_recv(),
                                Err(oneshot::error::TryRecvError::Empty)
                            ));
                            closed.send(()).unwrap();
                            assert!(poll(&mut writes, &mut cx));
                            assert!(fenced.try_recv().is_ok());
                        }
                        assert!(old_closed.get());
                        assert_eq!(outcome, Some(fully_written));
                        &old_frame[..cut]
                    }
                    Ending::Revoke if cut == 0 => {
                        drop(old_receipt.take());
                        disposition.set(Disposition::Resume);
                        assert!(old_owner.as_mut().poll(&mut cx).is_pending());
                        assert!(!old_closed.get());
                        old.cancel.cancel();
                        assert!(matches!(
                            old_owner.as_mut().poll(&mut cx),
                            Poll::Ready(Ok(()))
                        ));
                        b"\0\x06queued".as_slice()
                    }
                    Ending::Revoke => {
                        drop(old_receipt.take());
                        disposition.set(Disposition::Resume);
                        let Poll::Ready(Err(error)) = old_owner.as_mut().poll(&mut cx) else {
                            panic!("revoked write resumed at {cut}");
                        };
                        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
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
                if let Some(mut receipt) = old_receipt {
                    assert_eq!(
                        receipt.try_recv() == Ok(true),
                        cut == old_frame.len() || matches!(ending, Ending::Resume)
                    );
                }
                assert_eq!(
                    queued_receipt.try_recv() == Ok(true),
                    matches!(ending, Ending::Resume)
                        || cut == 0 && matches!(ending, Ending::Revoke)
                );
                assert!(old_closed.get());
                assert!(!old.is_open());
                assert!(!old.try_send(b"queued".to_vec()));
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
        let (sender, mut inbox) = inbox(1, 128).unwrap();
        let packet = sender
            .packet(route, b"pending", ReceiveTime::now())
            .unwrap();
        assert!(sender.channel.try_send(TcpIngress::Frame(packet)).is_ok());
        let Some(TcpIngress::Frame(packet)) = inbox.receiver.recv().await else {
            panic!("missing packet");
        };
        assert!(
            sender
                .packet(route, b"overflow", ReceiveTime::now())
                .is_err()
        );
        let (accepted, _, _) = crate::control::application_only_test_connection_and_binding();
        let (mut transport, ingress) = crate::participant::transport::RtcDriver::new(
            std::task::Waker::noop().clone(),
            accepted.into(),
            pulsebeam_runtime::time::Instant::now(),
            #[cfg(feature = "sim")]
            tracing::Span::none(),
        );
        assert!(transport.bind_tcp_flow(flow));
        assert!(ingress.offer(pulsebeam_runtime::rt::EndpointInput::Tcp(packet)));
        // Removing an inbox item does not free its frame quota before RTC consumes it.
        assert!(
            sender
                .packet(route, b"overflow", ReceiveTime::now())
                .is_err()
        );
        transport.receive_pending(pulsebeam_runtime::time::Instant::now());
        let queued = sender
            .packet(route, b"deferred", ReceiveTime::now())
            .unwrap();
        assert!(ingress.offer(pulsebeam_runtime::rt::EndpointInput::Tcp(queued)));
        transport.disconnect();
        assert!(
            sender
                .packet(route, b"released", ReceiveTime::now())
                .is_ok()
        );
        let (flow, _outgoing) = fixture(address(1), local, remote, 1);
        assert!(flow.try_send(b"one".to_vec()));
        assert!(!flow.try_send(b"two".to_vec()));
        assert!(!flow.is_open());
        assert!(!flow.try_send(b"three".to_vec()));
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
                    matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed }) if closed == route)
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
                    matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed }) if closed == route)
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
        let routing = Routing {
            cluster_id: 0,
            node_id: 0,
            shard_count: 1,
        };
        let valid = stun(address(1));
        assert_eq!(routing.hint(&valid), Some(address(1)));
        assert!(
            Routing {
                cluster_id: 1,
                ..routing
            }
            .hint(&valid)
            .is_none()
        );
        assert!(
            Routing {
                node_id: 1,
                ..routing
            }
            .hint(&valid)
            .is_none()
        );
        assert!(
            Routing {
                shard_count: 0,
                ..routing
            }
            .hint(&valid)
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
    use pulsebeam_sim_net::{Config, Driver};

    let config = Config {
        // The STUN binding fits, but a maximum framed write cannot finish.
        tcp_window: std::num::NonZeroUsize::new(stun(address(1)).len() + 2),
        ..Config::default()
    };
    let mut sim = Driver::new(config, [(host(), None)]).unwrap();
    sim.start(host(), async {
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
                assert!(flow.try_send(vec![1; usize::from(u16::MAX)]));
            } else {
                client.write_all(&[0]).await.unwrap();
            }
            assert!(matches!(inbox.receiver.recv().await, Some(TcpIngress::Closed { route: closed }) if closed == route));
            assert!(!flow.is_open());
            service.finish().await.unwrap();
        }
        Ok(())
    }).unwrap();
    sim.run().unwrap();
}
