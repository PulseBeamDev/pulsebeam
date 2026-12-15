use super::*;

fn entry(payload: &[u8], segment: Option<u16>) -> SendDatagram<'_> {
    SendDatagram {
        destination: "127.0.0.1:9".parse().unwrap(),
        payload,
        gso_segment_size: segment.and_then(NonZeroU16::new),
    }
}

#[test]
fn submission_stops_at_exact_prefix_for_short_blocked_and_fatal_results() {
    let entries = [
        entry(b"abc", None),
        entry(b"def", None),
        entry(b"ghi", Some(2)),
    ];
    for count in [0, 1] {
        let mut calls = 0;
        let report = submit_prefix(&entries, BATCH_SIZE, |group| {
            calls += 1;
            assert_eq!(group.len(), 2);
            Ok(count)
        });
        assert_eq!(report.accepted, count);
        assert!(matches!(report.stop, Some(SendStop::Blocked)));
        assert_eq!(calls, 1);
    }
    for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::PermissionDenied] {
        let mut calls = 0;
        let report = submit_prefix(&entries, BATCH_SIZE, |group| {
            calls += 1;
            if calls == 1 {
                Ok(group.len())
            } else {
                Err(io::Error::from(kind))
            }
        });
        assert_eq!(report.accepted, 2);
        match report.stop {
            Some(SendStop::Blocked) => assert_eq!(kind, io::ErrorKind::WouldBlock),
            Some(SendStop::Error(error)) => assert_eq!(error.kind(), kind),
            None => panic!("missing send stop"),
        }
        assert_eq!(calls, 2);
    }
    let report = submit_prefix(&[], BATCH_SIZE, |_| panic!("empty send submitted"));
    assert_eq!(report.accepted, 0);
    assert!(report.stop.is_none());
    let report = submit_prefix(&entries, 1, |group| Ok(group.len()));
    assert_eq!(report.accepted, entries.len());
    assert!(report.stop.is_none());
    let large = [entry(b"a", None); BATCH_SIZE + 1];
    let report = submit_prefix(&large, BATCH_SIZE, |group| Ok(group.len()));
    assert_eq!(report.accepted, BATCH_SIZE);
    assert!(matches!(report.stop, Some(SendStop::Blocked)));
}

#[test]
fn gso_formation_keeps_the_first_buffer_and_stops_at_a_short_tail() {
    let to = entry(&[], None).destination;
    let first = b"DE".to_vec();
    let ptr = first.as_ptr();
    let mut group = SendEntry::new(to, first);
    assert_eq!(group.datagram().payload.as_ptr(), ptr);
    assert!(group.datagram().gso_segment_size.is_none());
    assert!(!group.try_append(to, b"FG", 1));
    assert!(!group.try_append("127.0.0.1:8".parse().unwrap(), b"FG", 3));
    assert!(!group.try_append(to, b"FGH", 3));
    assert!(group.try_append(to, b"FG", 3));
    assert!(!group.try_append(to, b"H", 2));
    assert!(group.try_append(to, b"H", 3));
    assert!(!group.try_append(to, b"I", 4));
    assert_eq!(group.datagram().payload, b"DEFGH");
    assert_eq!(group.datagram().gso_segment_size, NonZeroU16::new(2));
    let mut segment = vec![0; 32768];
    let mut large = SendEntry::new(to, segment.clone());
    assert!(!large.try_append(to, &segment, 2));
    segment.pop();
    assert!(large.try_append(to, &segment, 2));
}

#[test]
fn gso_validation_is_whole_input_and_never_implicitly_falls_back() {
    let caps = Capabilities {
        max_batch_messages: BATCH_SIZE,
        gro: true,
        max_gso_segments: MAX_GSO_SEGMENTS,
    };
    assert!(validate_send(&[entry(b"abcde", Some(2))], caps, MAX_DATAGRAM_BYTES).is_ok());
    for (payload, segment) in [(vec![0; 65], 1), (vec![0; 2], 2), (vec![0; 65_536], 1200)] {
        assert!(
            validate_send(
                &[entry(b"valid", None), entry(&payload, Some(segment))],
                caps,
                MAX_DATAGRAM_BYTES,
            )
            .is_err()
        );
    }
    let scalar = Capabilities {
        max_gso_segments: 1,
        gro: false,
        max_batch_messages: 1,
    };
    assert_eq!(
        validate_send(&[entry(b"abc", Some(2))], scalar, MAX_DATAGRAM_BYTES)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert!(validate_send(&[entry(&[], None)], scalar, MAX_DATAGRAM_BYTES).is_ok());
    assert!(
        validate_send(
            &[entry(&vec![0; MAX_DATAGRAM_BYTES + 1], None)],
            caps,
            MAX_DATAGRAM_BYTES
        )
        .is_err()
    );
    let aggregate = [0; 2434];
    assert!(validate_send(&[entry(&aggregate, Some(1216))], caps, 1216).is_ok());
    assert!(validate_send(&[entry(&aggregate, Some(1217))], caps, 1216).is_err());
}

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[tokio::test]
async fn nonfragmenting_policy_allows_1216_and_rejects_1217_before_socket_submission() {
    fn datagram(destination: SocketAddr, payload: &[u8]) -> SendDatagram<'_> {
        SendDatagram {
            destination,
            ..entry(payload, None)
        }
    }
    for addr in ["127.0.0.1:0", "[::1]:0"] {
        let mut options = BindOptions::new(addr.parse().unwrap());
        options.nonfragmenting_max_datagram_bytes = NonZeroU16::new(1216);
        options.mode = Mode::Scalar;
        let mut socket = bind(options).await.unwrap().activate().unwrap();
        let receiver = tokio::net::UdpSocket::bind(addr).await.unwrap();
        let destination = receiver.local_addr().unwrap();
        assert_eq!(
            socket.nonfragmenting_max_datagram_bytes(),
            NonZeroU16::new(1216)
        );
        assert_eq!(
            socket
                .try_send_batch(&[
                    datagram(destination, &[0; 1215]),
                    datagram(destination, &[0; 1217])
                ])
                .accepted,
            0
        );
        assert_eq!(socket.counters().submitted_datagrams, 0);
        for bytes in [1215, 1216] {
            socket.writable().await.unwrap();
            let image = vec![0x7b; bytes];
            let report = socket.try_send_batch(&[datagram(destination, &image)]);
            assert_eq!(report.accepted, 1);
            assert!(report.stop.is_none());
            let mut received = [0; 1217];
            let (len, _) = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                receiver.recv_from(&mut received),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(received[..len], image);
        }
        assert_eq!(socket.counters().submitted_datagrams, 2);
    }
}

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[tokio::test]
async fn ecn_preserves_ip_codepoints_without_dscp_in_scalar_and_batch_receive() {
    use nix::sys::socket::{setsockopt, sockopt};

    for addr in ["127.0.0.1:0", "[::1]:0"] {
        for mode in [Mode::Scalar, Mode::Batch] {
            let mut options = BindOptions::new(addr.parse().unwrap());
            options.mode = mode;
            options.receive_ecn = true;
            let mut receiver = bind(options).await.unwrap().activate().unwrap();
            let sender = std::net::UdpSocket::bind(addr).unwrap();
            let traffic_class = 0xa3;
            if receiver.local_addr().is_ipv4() {
                setsockopt(&sender, sockopt::Ipv4Tos, &traffic_class).unwrap();
            } else {
                setsockopt(&sender, sockopt::Ipv6TClass, &traffic_class).unwrap();
            }
            sender.send_to(b"mark", receiver.local_addr()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(1), receiver.readable())
                .await
                .unwrap()
                .unwrap();
            let batch = receiver.try_recv_batch().unwrap();
            let datagram = batch.iter().next().unwrap();
            assert_eq!(datagram.payload, b"mark");
            assert_eq!(datagram.ecn, Some(Ecn::Ce));

            let destination = receiver.local_addr();
            for (payload, ecn) in [
                (b"media".as_slice(), Ecn::Ect0),
                (b"control".as_slice(), Ecn::NotEct),
            ] {
                let report = if ecn == Ecn::Ect0 {
                    receiver.try_send_one(destination, payload, None, true)
                } else {
                    receiver.try_send_batch(&[SendDatagram {
                        destination,
                        payload,
                        gso_segment_size: None,
                    }])
                };
                assert_eq!(report.accepted, 1);
                tokio::time::timeout(std::time::Duration::from_secs(1), receiver.readable())
                    .await
                    .unwrap()
                    .unwrap();
                let batch = receiver.try_recv_batch().unwrap();
                let datagram = batch.iter().next().unwrap();
                assert_eq!(datagram.payload, payload);
                assert_eq!(datagram.ecn, Some(ecn));
            }
        }
    }
}

#[test]
fn borrowed_receive_splits_short_gro_tail_and_zero_length_datagrams() {
    let mut arena = ReceiveArena::new(2048, true);
    arena
        .bytes
        .get_mut(..7)
        .unwrap()
        .copy_from_slice(b"abcdefg");
    let source = "127.0.0.1:1".parse().unwrap();
    let destination = "127.0.0.1:2".parse().unwrap();
    let received_at = ReceiveTime::now();
    arena.entries[0] = Some(Received {
        source,
        destination,
        received_at,
        ecn: Some(Ecn::Ce),
        len: 7,
        stride: 3,
    });
    arena.entries[1] = Some(Received {
        source,
        destination,
        received_at,
        ecn: None,
        len: 0,
        stride: 1,
    });
    let batch = RecvBatch { arena: &arena };
    let datagrams: Vec<_> = batch.iter().collect();
    assert_eq!(
        datagrams.iter().map(|d| d.ecn).collect::<Vec<_>>(),
        [Some(Ecn::Ce), Some(Ecn::Ce), Some(Ecn::Ce), None]
    );
    assert_eq!(
        datagrams.iter().map(|d| d.payload).collect::<Vec<_>>(),
        [b"abc".as_slice(), b"def", b"g", b""]
    );
    for datagram in datagrams {
        assert_eq!(datagram.source, source);
        assert_eq!(datagram.destination, destination);
        assert_eq!(datagram.received_at, received_at);
        let pointer = datagram.payload.as_ptr() as usize;
        assert!(pointer >= arena.bytes.as_ptr() as usize);
        assert!(pointer < (arena.bytes.as_ptr() as usize).saturating_add(arena.bytes.len()));
    }
}

#[cfg(not(feature = "sim"))]
#[test]
fn production_socket_can_move_with_its_single_owner_between_workers() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<BoundUdpSocket>();
    send_sync::<UdpSocket>();
}

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[test]
fn detached_socket_moves_between_reactors_and_recovers_failed_registration() {
    use std::os::fd::{AsFd, AsRawFd};
    use std::time::Duration;

    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let first = runtime();
    let (detached, address, caps) = first.block_on(async {
        let mut options = BindOptions::new("127.0.0.1:0".parse().unwrap());
        options.reuse_port = true;
        let socket = bind(options).await.unwrap().activate().unwrap();
        let address = socket.local_addr();
        let caps = socket.capabilities();
        (socket.detach(), address, caps)
    });
    let fd = detached.as_fd().as_raw_fd();
    drop(first);
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    sender.set_nonblocking(true).unwrap();
    sender.send_to(b"queued", address).unwrap();

    let failed_runtime = runtime();
    let handle = failed_runtime.handle().clone();
    drop(failed_runtime);
    let detached = {
        let _guard = handle.enter();
        match detached.activate() {
            Ok(_) => panic!("registration on a stopped reactor succeeded"),
            Err((detached, _)) => detached,
        }
    };
    assert_eq!(detached.as_fd().as_raw_fd(), fd);
    assert!(
        nix::sys::socket::getsockopt(&*detached, nix::sys::socket::sockopt::ReusePort).unwrap()
    );

    let second = runtime();
    second.block_on(async {
        let mut socket = match detached.activate() {
            Ok(socket) => socket,
            Err((_, error)) => panic!("reactivation failed: {error}"),
        };
        assert_eq!(socket.local_addr(), address);
        assert_eq!(socket.capabilities(), caps);
        // No reactor poll has populated readiness since reactivation.
        let report = socket.try_send_batch(&[SendDatagram {
            destination: sender.local_addr().unwrap(),
            payload: b"reactivated",
            gso_segment_size: None,
        }]);
        assert_eq!(report.accepted, 1);
        assert!(report.stop.is_none());
        let mut reply = [0; 16];
        let (len, source) = sender.recv_from(&mut reply).unwrap();
        assert_eq!(&reply[..len], b"reactivated");
        assert_eq!(source, address);
        tokio::time::timeout(Duration::from_secs(2), socket.readable())
            .await
            .unwrap()
            .unwrap();
        let batch = socket.try_recv_batch().unwrap();
        let packet = batch.iter().next().unwrap();
        assert_eq!(packet.payload, b"queued");
        assert_eq!(packet.source, sender.local_addr().unwrap());
        assert_eq!(packet.destination, address);
        assert!(packet.received_at.wall <= SystemTime::now());
        assert_eq!(
            socket.try_recv_batch().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        sender.send_to(b"rearmed", address).unwrap();
        tokio::time::timeout(Duration::from_secs(2), socket.readable())
            .await
            .unwrap()
            .unwrap();
        let batch = socket.try_recv_batch().unwrap();
        assert_eq!(batch.iter().next().unwrap().payload, b"rearmed");
        let detached = socket.detach();
        assert_eq!(detached.as_fd().as_raw_fd(), fd);
    });
}

#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn native_modes_receive_limits_mixed_destinations_and_reuse() {
    for mode in [Mode::Auto, Mode::Scalar] {
        let mut options = BindOptions::new("127.0.0.1:0".parse().unwrap());
        options.mode = mode;
        options.max_datagram_bytes = 4096;
        let mut socket = bind(options.clone()).await.unwrap().activate().unwrap();
        let bound = socket.local_addr();
        let first = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let data = vec![42; 2048];
        let destinations = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        for _ in 0..8 {
            socket.writable().await.unwrap();
            let send = [
                SendDatagram {
                    destination: destinations[0],
                    payload: &data,
                    gso_segment_size: None,
                },
                SendDatagram {
                    destination: destinations[1],
                    payload: b"short",
                    gso_segment_size: None,
                },
            ];
            let report = socket.try_send_batch(&send);
            assert_eq!(report.accepted, 2);
            assert!(report.stop.is_none());
            let mut bytes = vec![0; 4097];
            assert_eq!(first.recv_from(&mut bytes).await.unwrap().0, data.len());
            assert_eq!(&bytes[..data.len()], &data);
            assert_eq!(second.recv_from(&mut bytes).await.unwrap().0, 5);
            first.send_to(&data, socket.local_addr()).await.unwrap();
            socket.readable().await.unwrap();
            let batch = socket.try_recv_batch().unwrap();
            let received: Vec<_> = batch.iter().collect();
            assert_eq!(received.len(), 1);
            assert_eq!(received[0].payload, &data);
            assert_eq!(received[0].source, destinations[0]);
            assert_eq!(received[0].destination, bound);
        }
        first
            .send_to(&vec![0; 4097], socket.local_addr())
            .await
            .unwrap();
        socket.readable().await.unwrap();
        assert_eq!(socket.try_recv_batch().unwrap().iter().count(), 0);
        let counters = socket.counters();
        assert_eq!(counters.received_datagrams, 8);
        assert_eq!(counters.submitted_datagrams, 16);
        assert_eq!(
            counters.truncated_drops + counters.invalid_metadata_drops,
            1
        );
        first.send_to(&[], socket.local_addr()).await.unwrap();
        socket.readable().await.unwrap();
        assert_eq!(
            socket
                .try_recv_batch()
                .unwrap()
                .iter()
                .next()
                .unwrap()
                .payload,
            &[]
        );
    }
}

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[tokio::test]
async fn dual_stack_preserves_actual_ipv4_and_ipv6_reply_addresses() {
    for mode in [Mode::Batch, Mode::Scalar] {
        let mut options = BindOptions::new("[::]:0".parse().unwrap());
        options.mode = mode;
        let mut socket = bind(options)
            .await
            .expect("Linux transport host requires dual-stack loopback")
            .activate()
            .unwrap();
        let port = socket.local_addr().port();
        let v4 = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let v6 = tokio::net::UdpSocket::bind("[::1]:0").await.unwrap();
        // Alternate families across reused payload storage and kernel metadata.
        for _ in 0..8 {
            for (sender, destination) in [
                (&v4, SocketAddr::from(([127, 0, 0, 2], port))),
                (&v6, SocketAddr::new("::1".parse().unwrap(), port)),
            ] {
                sender.send_to(b"destination", destination).await.unwrap();
                socket.readable().await.unwrap();
                let batch = socket.try_recv_batch().unwrap();
                let datagram = batch.iter().next().unwrap();
                assert_eq!(datagram.source, sender.local_addr().unwrap());
                assert_eq!(datagram.destination, destination);
                let source = datagram.source;
                let local = datagram.destination;
                socket.writable().await.unwrap();
                let report = socket.try_send_one(source, b"reply", Some(local.ip()), true);
                assert_eq!(report.accepted, 1, "{report:?}");
                assert!(report.stop.is_none());
                let mut reply = [0; 5];
                let (len, actual) = sender.recv_from(&mut reply).await.unwrap();
                assert_eq!(&reply[..len], b"reply");
                assert_eq!(actual, destination);
            }
            let outbound = [
                SendDatagram {
                    destination: v4.local_addr().unwrap(),
                    payload: b"v4",
                    gso_segment_size: None,
                },
                SendDatagram {
                    destination: v6.local_addr().unwrap(),
                    payload: b"v6",
                    gso_segment_size: None,
                },
            ];
            socket.writable().await.unwrap();
            let report = socket.try_send_batch(&outbound);
            assert_eq!(report.accepted, 2, "{report:?}");
            assert!(report.stop.is_none());
            let mut bytes = [0; 8];
            for (receiver, payload) in [(&v4, b"v4"), (&v6, b"v6")] {
                let (len, source) = receiver.recv_from(&mut bytes).await.unwrap();
                assert_eq!(&bytes[..len], payload);
                assert_eq!(source.port(), port);
                assert_eq!(source.is_ipv4(), receiver.local_addr().unwrap().is_ipv4());
            }
        }
    }
}

#[cfg(all(
    target_os = "linux",
    not(any(feature = "sim", feature = "portable-scalar"))
))]
#[tokio::test]
async fn committed_prefix_matches_raw_loopback_transcript() {
    #[derive(Clone, Copy, Debug)]
    enum Disposition {
        Short,
        WouldBlock,
        Fatal,
    }

    async fn expect_phase(
        sender: &mut UdpSocket,
        receiver: &tokio::net::UdpSocket,
        expected: &[&[&[u8]]],
    ) {
        // Fence each phase on the same local socket. No silence window, and an
        // early suffix or a replay cannot be mistaken for the next phase.
        let fence = b"phase fence";
        let report = sender.try_send_batch(&[SendDatagram {
            destination: receiver.local_addr().unwrap(),
            ..entry(fence, None)
        }]);
        assert_eq!(report.accepted, 1);
        assert!(report.stop.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let mut buf = [0; 64];
            for bytes in expected
                .iter()
                .flat_map(|group| group.iter().copied())
                .chain([fence.as_slice()])
            {
                let (n, from) = receiver.recv_from(&mut buf).await.unwrap();
                assert_eq!(from, sender.local_addr());
                assert_eq!(&buf[..n], bytes);
            }
        })
        .await
        .expect("missing loopback datagram");
        assert_eq!(
            receiver.try_recv_from(&mut [0; 64]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    fn submitted(socket: &UdpSocket) -> (u64, u64) {
        let counters = socket.counters();
        (counters.submitted_datagrams, counters.submitted_bytes)
    }

    fn assert_accounted(socket: &UdpSocket, before: (u64, u64), phase: &[&[&[u8]]]) {
        let (datagrams, bytes) = submitted(socket);
        let logical: Vec<_> = phase.iter().flat_map(|group| group.iter()).collect();
        assert_eq!(datagrams - before.0, logical.len() as u64);
        assert_eq!(
            bytes - before.1,
            logical.iter().map(|part| part.len() as u64).sum::<u64>()
        );
    }

    let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let destination = receiver.local_addr().unwrap();
    let mut options = BindOptions::new("127.0.0.1:0".parse().unwrap());
    options.mode = Mode::Batch;
    let mut sender = bind(options).await.unwrap().activate().unwrap();
    let caps = sender.capabilities();
    assert!(
        caps.max_batch_messages >= 2 && caps.max_gso_segments >= 3,
        "loopback must support UDP batch and GSO"
    );

    let to = |payload, segment| SendDatagram {
        destination,
        ..entry(payload, segment)
    };
    let entries = [
        to(b"ab", None),
        to(b"c", None),
        to(b"DEFGH", Some(2)),
        to(b"ijkl", Some(2)),
        to(b"mn", None),
    ];
    // Literal receive-side oracle, independent of the send grouping and GSO arithmetic.
    let wire: [&[&[u8]]; 5] = [
        &[b"ab"],
        &[b"c"],
        &[b"DE", b"FG", b"H"],
        &[b"ij", b"kl"],
        &[b"mn"],
    ];
    // Short success can end inside a group; an errno can only occur at a
    // submission boundary (sendmmsg returns a count after any success).
    let cases = (0..=entries.len())
        .map(|split| (split, Disposition::Short))
        .chain([0, 2, 4].into_iter().flat_map(|split| {
            [
                (split, Disposition::WouldBlock),
                (split, Disposition::Fatal),
            ]
        }));
    for (split, disposition) in cases {
        let before = submitted(&sender);
        let blocked = sender.counters().blocked_submissions;
        let errors = sender.counters().io_errors;
        let mut remaining = split;
        let report = sender.try_send_with(&entries, None, |backend, entries| {
            backend.send_with(entries, |backend, group| {
                if remaining == 0 {
                    return match disposition {
                        Disposition::Short => Ok(0),
                        Disposition::WouldBlock => Err(io::ErrorKind::WouldBlock.into()),
                        Disposition::Fatal => Err(io::ErrorKind::PermissionDenied.into()),
                    };
                }
                let prefix = remaining.min(group.len());
                let committed = backend.send_group(&group[..prefix])?;
                assert_eq!(committed, prefix, "unexpected native loopback short send");
                remaining -= committed;
                Ok(committed)
            })
        });
        assert_eq!(remaining, 0);
        assert_eq!(report.accepted, split, "{disposition:?}");
        match (disposition, report.stop) {
            (Disposition::Fatal, Some(SendStop::Error(error))) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(sender.counters().io_errors, errors + 1);
                assert_eq!(sender.counters().blocked_submissions, blocked);
            }
            (Disposition::Short | Disposition::WouldBlock, Some(SendStop::Blocked))
                if split < entries.len() =>
            {
                assert_eq!(sender.counters().io_errors, errors);
                assert_eq!(sender.counters().blocked_submissions, blocked + 1);
            }
            (Disposition::Short, None) if split == entries.len() => {
                assert_eq!(sender.counters().io_errors, errors);
                assert_eq!(sender.counters().blocked_submissions, blocked);
            }
            stop => panic!("split {split}: unexpected stop {stop:?}"),
        }
        assert_accounted(&sender, before, &wire[..split]);
        expect_phase(&mut sender, &receiver, &wire[..split]).await;

        let before = submitted(&sender);
        let retry = sender.try_send_batch(&entries[report.accepted..]);
        assert_eq!(retry.accepted, entries.len() - split);
        assert!(retry.stop.is_none());
        assert_accounted(&sender, before, &wire[split..]);
        expect_phase(&mut sender, &receiver, &wire[split..]).await;
    }
}

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[tokio::test]
async fn gso_gro_preserves_a_full_segment_batch() {
    let mut receiver = bind(BindOptions::new("127.0.0.1:0".parse().unwrap()))
        .await
        .unwrap()
        .activate()
        .unwrap();
    let mut sender = bind(BindOptions::new("127.0.0.1:0".parse().unwrap()))
        .await
        .unwrap()
        .activate()
        .unwrap();
    assert!(
        receiver.capabilities().gro,
        "Linux transport host requires UDP GRO"
    );
    assert_eq!(
        sender.capabilities().max_gso_segments,
        MAX_GSO_SEGMENTS,
        "Linux transport host requires UDP GSO"
    );
    let segment_size = 800;
    let aggregate = (0..MAX_GSO_SEGMENTS)
        .flat_map(|index| {
            vec![
                u8::try_from(index).unwrap();
                if index == MAX_GSO_SEGMENTS - 1 {
                    237
                } else {
                    segment_size
                }
            ]
        })
        .collect::<Vec<_>>();
    // Larger than the previous GSO segment: a stale cmsg would split this.
    let ordinary = vec![7; 1200];
    for _ in 0..8 {
        sender.writable().await.unwrap();
        let entries = [
            SendDatagram {
                destination: receiver.local_addr(),
                payload: &aggregate,
                gso_segment_size: NonZeroU16::new(u16::try_from(segment_size).unwrap()),
            },
            SendDatagram {
                destination: receiver.local_addr(),
                payload: &ordinary,
                gso_segment_size: None,
            },
        ];
        let report = sender.try_send_batch(&entries);
        assert_eq!(report.accepted, 2, "{report:?}");
        assert!(report.stop.is_none());
        let mut received = Vec::new();
        while received.len() < MAX_GSO_SEGMENTS + 1 {
            receiver.readable().await.unwrap();
            let batch = receiver.try_recv_batch().unwrap();
            received.extend(batch.iter().map(|datagram| datagram.payload.to_vec()));
        }
        for (index, payload) in received.iter().take(MAX_GSO_SEGMENTS).enumerate() {
            assert_eq!(
                payload.as_slice(),
                vec![
                    u8::try_from(index).unwrap();
                    if index == MAX_GSO_SEGMENTS - 1 {
                        237
                    } else {
                        segment_size
                    }
                ]
            );
        }
        assert_eq!(received.last().unwrap(), &ordinary);
    }
}
