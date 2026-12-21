use std::{collections::VecDeque, num::NonZeroU64, time::Duration};

use super::*;

use pulsebeam_core::fabric::{Header, Profile};

#[path = "../../../pulsebeam-core/src/fabric/canonical/vectors.rs"]
mod vectors;

#[test]
fn peer_binding_reprojects_rfc_originals_without_a_source_cursor() {
    use pulsebeam_core::fabric::canonical::Binding as WireBinding;
    let route = MediaBinding::new(Profile::Av1, 1, NonZeroU32::new(7).unwrap(), 4).unwrap();
    let pair = WireBinding {
        profile: Profile::Av1,
        primary: 7,
        repair: Some(8),
    };
    let (repair, tx) = pair.decode(PacketBudget::MAX, vectors::RTX).unwrap();
    for wire in [vectors::LONG, vectors::BARE, vectors::IMAGE] {
        let (sequence, image) = route.decode(wire).unwrap();
        let mut output = [0; 64];
        let n = route.write(sequence, &image, &mut output).unwrap();
        assert_eq!(&output[..n], wire);
        if wire == vectors::IMAGE {
            assert_eq!(Some(sequence), tx.osn);
            assert_eq!(image.original().unwrap(), repair);
        }
    }
}

fn sample(position: u64, value: u8) -> OwnedPacket {
    OwnedPacket::new(
        Header {
            profile: Profile::Opaque,
            position: pulsebeam_core::fabric::canonical::Position::new(position).unwrap(),
            timestamp: 0x01020304,
            marker: true,
        },
        &[],
        vec![value].into(),
    )
    .unwrap()
}

type Wire = VecDeque<(SocketAddr, Vec<u8>)>;

fn link_pair(now: Instant, limits: Limits) -> ((Driver, PeerControl), (Driver, PeerControl)) {
    let client = LocalIdentity::generate().unwrap();
    let server = LocalIdentity::generate().unwrap();
    let pin = client.fingerprint();
    pinned_pair(now, limits, client, server, pin)
}

fn pinned_pair(
    now: Instant,
    limits: Limits,
    client: LocalIdentity,
    server: LocalIdentity,
    client_pin: Fingerprint,
) -> ((Driver, PeerControl), (Driver, PeerControl)) {
    let mut links = crate::LinkControl::new().unwrap();
    let mut build = |role, credential, expected_peer, port| {
        Driver::with_pinned_peer(
            crate::NetworkPeer {
                endpoint: SocketAddr::from(([127, 0, 0, 1], port)),
                role,
                credential,
                expected_peer,
            },
            links.reserve_network_id().unwrap(),
            NonZeroU64::MIN,
            limits,
            now,
            now,
        )
        .unwrap()
    };
    (
        build(Role::Client, client, server.fingerprint(), 10001),
        build(Role::Server, server, client_pin, 10002),
    )
}

fn capture(wire: &mut Wire) -> impl FnMut(SocketAddr, &[u8]) -> SocketOutcome + '_ {
    |destination, bytes| {
        wire.push_back((destination, bytes.to_vec()));
        SocketOutcome::Accepted { bytes: bytes.len() }
    }
}

fn deliver(
    tx: &mut Driver,
    rx: &mut Driver,
    now: Instant,
    wire: &mut Wire,
    limit: usize,
) -> Result<(), Error> {
    for _ in 0..64 {
        let Some((destination, packet)) = wire.pop_front() else {
            break;
        };
        if packet.len() > limit {
            continue;
        }
        let target = if destination.port() == 10001 {
            &mut *rx
        } else {
            &mut *tx
        };
        assert!(
            target
                .receive(now, target.binding(), &packet, None, &mut capture(wire))?
                .is_none()
        );
    }
    assert!(wire.is_empty());
    Ok(())
}

fn open_pair(tx: &mut Driver, rx: &mut Driver, now: Instant, wire: &mut Wire) {
    tx.tick(now, &mut capture(wire)).unwrap();
    rx.tick(now, &mut capture(wire)).unwrap();
    deliver(tx, rx, now, wire, tx.packet_budget().bytes()).unwrap();
    assert!(tx.lease(now).is_some());
    assert!(rx.lease(now).is_some());
}

#[test]
fn replacement_pin_rejects_retired_credential_before_control_or_media() {
    let now = Instant::now();
    let limits = Limits {
        packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
        active_bindings: 1,
        epoch_bindings: 2,
    };
    let client = LocalIdentity::generate().unwrap();
    let replacement = LocalIdentity::generate().unwrap();
    let server = LocalIdentity::generate().unwrap();
    let pin = replacement.fingerprint();
    let ((mut tx, _tx_lane), (mut rx, lane)) =
        pinned_pair(now, limits, client, server.clone(), pin);
    let mut wire = Wire::new();
    tx.tick(now, &mut capture(&mut wire)).unwrap();
    rx.tick(now, &mut capture(&mut wire)).unwrap();
    assert!(matches!(
        deliver(&mut tx, &mut rx, now, &mut wire, MAX_DATAGRAM_BYTES),
        Err(Error::Transport(
            pulsebeam_transport::dtls_srtp::wan::session::Error::Dtls(_)
        ))
    ));
    assert!(rx.is_closed() && lane.is_closed() && rx.lease(now).is_none());
    let ((mut tx, _tx_lane), (mut rx, current)) =
        pinned_pair(now, limits, replacement, server, pin);
    open_pair(&mut tx, &mut rx, now, &mut Wire::new());
    assert!(current.is_ready() && lane.is_closed());
}

#[test]
fn exact_binding_gates_link_delivery_of_full_position() {
    let now = Instant::now();
    let ((mut tx, tx_control), (mut rx, mut rx_control)) = link_pair(
        now,
        Limits {
            packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
            active_bindings: 1,
            epoch_bindings: 2,
        },
    );
    let ownership: Box<[u8]> = Box::new([1, 11, 0x55]);
    assert_eq!(
        tx_control.try_send(ownership.clone(), LinkTime(u64::MAX)),
        Err(crate::SendErrorKind::NotReady)
    );
    let mut wire = Wire::new();
    let binding =
        MediaBinding::new(Profile::Opaque, 1, NonZeroU32::new(0x05060708).unwrap(), 0).unwrap();
    let position = (1u64 << 47) | 0x1ffff;
    let spec = BindingSpec {
        authority: NonZeroU64::MIN,
        direction: Direction::Send,
        ssrc: binding.ssrc(),
        purpose: Purpose::Live,
        expires: now.checked_add(Duration::from_secs(4)).unwrap(),
    };
    assert!(tx.stage(now, tx.binding(), spec, binding, None).is_err());
    tx.tick(now, &mut capture(&mut wire)).unwrap();
    rx.tick(now, &mut capture(&mut wire)).unwrap();
    deliver(&mut tx, &mut rx, now, &mut wire, 1200).unwrap();
    assert!(tx_control.is_ready() && rx_control.is_ready());
    assert!(tx.lease(now).is_none() && rx.lease(now).is_none());
    assert!(tx.stage(now, tx.binding(), spec, binding, None).is_err());
    assert!(tx.send_budget(now).is_none());
    let mut full = vec![1; 1024].into_boxed_slice();
    full[1] = 2;
    assert_eq!(
        tx_control.try_send(vec![1; 1025].into_boxed_slice(), LinkTime(u64::MAX)),
        Err(crate::SendErrorKind::TooLarge)
    );
    tx_control
        .try_send(full.clone(), LinkTime(u64::MAX))
        .unwrap();
    tx.tick(now, &mut |_, bytes| {
        assert_eq!(&bytes[..2], &[0x84, 204]);
        SocketOutcome::WouldBlock
    })
    .unwrap();
    assert!(tx.control_write_blocked());
    tx.tick(now, &mut capture(&mut wire)).unwrap();
    assert!(!tx.control_write_blocked());
    let (_, control) = wire.pop_front().unwrap();
    assert_eq!(&control[..2], &[0x84, 204]);
    assert_eq!(control.len(), 16 + 1024 + 20);
    assert!(
        rx.receive(now, rx.binding(), &control, None, &mut |to, bytes| {
            wire.push_back((to, bytes.to_vec()));
            SocketOutcome::Accepted { bytes: bytes.len() }
        })
        .unwrap()
        .is_none()
    );
    assert_eq!(rx_control.try_recv(), Some(full));
    assert!(
        rx.receive(now, rx.binding(), &control, None, &mut capture(&mut wire))
            .is_err()
    );
    assert!(rx_control.try_recv().is_none());
    tx_control.try_send(ownership.clone(), LinkTime(1)).unwrap();
    tx.tick(now, &mut |_, _| SocketOutcome::WouldBlock).unwrap();
    assert!(tx.control_write_blocked());
    tx.tick(now + Duration::from_nanos(1), &mut capture(&mut wire))
        .unwrap();
    assert!(!tx.control_write_blocked());
    assert!(wire.is_empty());
    let now = now + Duration::from_secs(2);
    open_pair(&mut tx, &mut rx, now, &mut wire);
    let send = tx.stage(now, tx.binding(), spec, binding, None).unwrap();
    let receive_spec = BindingSpec {
        direction: Direction::Receive,
        ..spec
    };
    let receive = rx
        .stage(now, rx.binding(), receive_spec, binding, None)
        .unwrap();
    let wrong = MediaBinding::new(Profile::Opaque, 2, binding.ssrc(), 0).unwrap();
    assert!(matches!(
        tx.stage(now, tx.binding(), spec, binding, None),
        Err(Error::Scope)
    ));
    assert!(matches!(
        tx.stage(now, tx.binding(), spec, wrong, None),
        Err(Error::Scope)
    ));
    assert!(matches!(
        tx.activate(now, send, wrong, spec, None),
        Err(Error::Scope)
    ));
    assert!(matches!(
        tx.activate(
            now,
            send,
            binding,
            BindingSpec {
                authority: NonZeroU64::MIN.saturating_add(1),
                ..spec
            },
            None
        ),
        Err(Error::Scope)
    ));
    assert!(tx.prepare(now, send, &sample(position, 42)).is_err());
    tx.activate(now, send, binding, spec, None).unwrap();
    assert!(tx.activate(now, send, binding, spec, None).is_err());
    let image = sample(position, 42);
    let mut rtp = [0; 25];
    assert_eq!(binding.write(u16::MAX, &image, &mut rtp).unwrap(), 25);
    assert_eq!(
        rtp,
        [
            0x90, 0xe2, 0xff, 0xff, 1, 2, 3, 4, 5, 6, 7, 8, 0xbe, 0xde, 0, 2, 0x16, 0x80, 0, 0, 1,
            0xff, 0xff, 0, 42
        ]
    );
    let sealed = tx.prepare(now, send, &image).unwrap();
    let mut attempted = None;
    let Submission::Retry(sealed) = tx.submit(now, sealed, 0, &mut |destination, bytes| {
        attempted = Some((destination, bytes.to_vec()));
        SocketOutcome::WouldBlock
    }) else {
        panic!("definite zero socket progress must retain the datagram");
    };
    let (expected_destination, expected_datagram) = attempted.unwrap();
    assert!(tx.lease(now).is_some());
    assert!(matches!(
        tx.submit(now, sealed, 0, &mut |destination, bytes| {
            assert_eq!(destination, expected_destination);
            assert_eq!(bytes, expected_datagram);
            wire.push_back((destination, bytes.to_vec()));
            SocketOutcome::Accepted { bytes: bytes.len() }
        }),
        Submission::Accepted { bytes: 41, .. }
    ));
    let (_, packet) = wire.pop_front().unwrap();
    let mut collect = |destination, bytes: &[u8]| {
        wire.push_back((destination, bytes.to_vec()));
        SocketOutcome::Accepted { bytes: bytes.len() }
    };
    assert!(
        rx.receive(now, rx.binding(), &packet, None, &mut collect)
            .is_err()
    );
    rx.activate(now, receive, binding, receive_spec, None)
        .unwrap();
    let Ingress::Media(opened) = rx
        .receive(now, rx.binding(), &packet, None, &mut collect)
        .unwrap()
        .unwrap()
    else {
        panic!("media expected");
    };
    assert_eq!(opened.packet.header().position.get(), position);
    assert_eq!(opened.route, receive);
    assert_eq!(opened.packet.payload(), &[42]);
    assert_eq!(opened.route.spec(), receive_spec);
    assert!(wire.is_empty());
    tx_control.try_send(ownership, LinkTime(u64::MAX)).unwrap();
    let feedback_at = now + Duration::from_millis(20);
    rx.tick(feedback_at, &mut |destination, bytes| {
        wire.push_back((destination, bytes.to_vec()));
        SocketOutcome::Accepted { bytes: bytes.len() }
    })
    .unwrap();
    for (_, feedback) in wire.drain(..) {
        tx.receive(
            feedback_at,
            tx.binding(),
            &feedback,
            None,
            &mut |_, bytes| SocketOutcome::Accepted { bytes: bytes.len() },
        )
        .unwrap();
    }
    let budget = tx
        .send_budget(feedback_at)
        .expect("fresh outbound feedback");
    assert_eq!(budget.feedback_at, feedback_at);
    assert!(budget.pacing_bps > 0);
    assert!(rx.send_budget(feedback_at).is_none());
    assert!(
        tx.send_budget(feedback_at + Duration::from_millis(500))
            .is_none()
    );
    assert!(rx.retire(receive));
    assert!(
        rx.activate(feedback_at, receive, binding, receive_spec, None)
            .is_err()
    );
    assert!(
        rx.receive(
            feedback_at,
            rx.binding(),
            &packet,
            None,
            &mut capture(&mut wire)
        )
        .is_err()
    );
    assert!(tx.retire(send));
    let next_position = position.saturating_sub(1);
    let next_key = binding.ssrc().saturating_add(1);
    let next_binding = MediaBinding::new(Profile::Opaque, 1, next_key, 0).unwrap();
    let next_spec = BindingSpec {
        ssrc: next_key,
        ..spec
    };
    let staged = tx
        .stage(feedback_at, tx.binding(), next_spec, next_binding, None)
        .unwrap();
    tx.activate(feedback_at, staged, next_binding, next_spec, None)
        .unwrap();
    let sealed = tx
        .prepare(feedback_at, staged, &sample(next_position, 43))
        .unwrap();
    let expected_len = sealed.wire_len();
    let mut mtu_attempts = 0_usize;
    let result = tx.submit(feedback_at, sealed, 0, &mut |destination, bytes| {
        assert_eq!(destination, expected_destination);
        assert_eq!(bytes.len(), expected_len);
        mtu_attempts = mtu_attempts.saturating_add(1);
        SocketOutcome::Mtu
    });
    assert!(matches!(result, Submission::Dropped(Dropped::Mtu)));
    assert_eq!(mtu_attempts, 1);
    assert!(wire.is_empty());
    assert!(tx.lease(feedback_at).is_none());
    assert!(tx_control.is_ready());
    assert!(
        tx.prepare(feedback_at, staged, &sample(next_position, 43))
            .is_err()
    );

    let binding = Binding {
        generation: NonZeroU64::MIN.saturating_add(1),
        ..tx.binding()
    };
    assert!(tx.replace_path(feedback_at, binding));
    assert!(tx.send_budget(feedback_at).is_none());
    assert!(tx_control.is_closed());
}

#[test]
fn protected_nack_resolves_to_the_writer_and_rtx_reenters_the_primary() {
    for ceiling in [512, 513, 1232] {
        exercise_protected_repair(PacketBudget::new(ceiling).unwrap());
    }
}

fn exercise_protected_repair(packet_budget: PacketBudget) {
    let now = Instant::now();
    let ((mut tx, _), (mut rx, _)) = link_pair(
        now,
        Limits {
            packet_budget,
            active_bindings: 2,
            epoch_bindings: 3,
        },
    );
    let mut wire = Wire::new();
    open_pair(&mut tx, &mut rx, now, &mut wire);
    let binding = MediaBinding::new(Profile::Opaque, 1, NonZeroU32::MIN, 0).unwrap();
    let spec = BindingSpec {
        authority: NonZeroU64::MIN,
        direction: Direction::Send,
        ssrc: binding.ssrc(),
        purpose: Purpose::Live,
        expires: now.checked_add(Duration::from_millis(5)).unwrap(),
    };
    let tx_deadline = LiveDeadline::new(spec.expires);
    let rx_deadline = LiveDeadline::new(spec.expires);
    let send = tx
        .stage(now, tx.binding(), spec, binding, Some(tx_deadline.clone()))
        .unwrap();
    let receive_spec = BindingSpec {
        direction: Direction::Receive,
        ..spec
    };
    let receive = rx
        .stage(
            now,
            rx.binding(),
            receive_spec,
            binding,
            Some(rx_deadline.clone()),
        )
        .unwrap();
    let alias = NonZeroU32::MIN.saturating_add(1);
    let collision = MediaBinding::new(Profile::Opaque, 1, alias.saturating_add(1), 0).unwrap();
    let other = BindingSpec {
        ssrc: collision.ssrc(),
        ..spec
    };
    let rejected = tx.stage(now, tx.binding(), other, collision, None).unwrap();
    assert!(
        tx.activate(now, rejected, collision, other, Some(binding.ssrc()))
            .is_err()
    );
    assert!(!tx.retire(rejected));
    assert!(tx.stage(now, tx.binding(), other, collision, None).is_err());
    let stream = tx
        .activate(now, send, binding, spec, Some(alias))
        .unwrap()
        .unwrap();
    rx.activate(now, receive, binding, receive_spec, Some(alias))
        .unwrap();
    let expires = now.checked_add(Duration::from_secs(1)).unwrap();
    assert!(tx_deadline.renew(now, expires));
    assert!(rx_deadline.renew(now, expires));

    // Transport-authenticated RTP with a payload type outside the installed binding.
    let wrong_pt = [
        0x90, 0xe0, 0x80, 0, 1, 2, 3, 4, 0, 0, 0, 1, 0xbe, 0xde, 0, 2, 0x16, 0, 0, 0, 1, 0x80, 0,
        0, 42,
    ];
    let first = tx
        .session
        .prepare_media(now, send.route, &wrong_pt)
        .unwrap();
    assert!(matches!(
        tx.submit(now, first, 0, &mut capture(&mut wire)),
        Submission::Accepted { .. }
    ));
    let (_, primary) = wire.pop_front().unwrap();
    assert!(matches!(
        rx.receive(now, rx.binding(), &primary, None, &mut capture(&mut wire)),
        Err(Error::Wire(WireError::PayloadType))
    ));
    let at = now.checked_add(Duration::from_millis(10)).unwrap();
    rx.tick(at, &mut capture(&mut wire)).unwrap();
    let (_, report) = wire.pop_front().unwrap();
    tx.receive(at, tx.binding(), &report, None, &mut capture(&mut wire))
        .unwrap();
    assert_eq!(
        tx.send_budget(at).unwrap().feedback_at,
        at,
        "local refusal cannot erase an authenticated hop receipt"
    );
    let image =
        |size| OwnedPacket::new(sample(102, 42).header(), &[], vec![42; size].into()).unwrap();
    let primary_limit = packet_budget.bytes().strict_sub(40);
    assert!(
        tx.prepare(at, send, &image(primary_limit.strict_add(1)))
            .is_err()
    );
    assert_eq!(
        tx.prepare(at, send, &image(primary_limit))
            .unwrap()
            .wire_len(),
        packet_budget.bytes()
    );
    let original = image(primary_limit.strict_sub(2));
    let mut indices = Vec::new();
    for packet in [sample(100, 41), original.clone()] {
        let prepared = tx.prepare(at, send, &packet).unwrap();
        let Submission::Accepted {
            index: Some(index), ..
        } = tx.submit(at, prepared, 0, &mut capture(&mut wire))
        else {
            panic!("expected primary")
        };
        let (_, primary) = wire.pop_front().unwrap();
        assert_eq!(
            index,
            u64::from(u16::from_be_bytes([primary[2], primary[3]]))
        );
        indices.push(index);
    }
    assert_eq!(indices[1], indices[0].strict_add(1));
    let lost = u16::try_from(indices[1]).unwrap();
    assert!(
        rx.send_nack(at, receive, (lost, 0), &mut capture(&mut wire))
            .unwrap()
    );
    let (_, nack) = wire.pop_front().unwrap();
    let Ingress::Feedback(requests) = tx
        .receive(at, tx.binding(), &nack, None, &mut capture(&mut wire))
        .unwrap()
        .unwrap()
    else {
        panic!("authenticated NACK must reach the writer");
    };
    let [Feedback::Nack(request)] = requests.as_slice() else {
        panic!("expected one missing position");
    };
    assert!(rx.send_pli(at, receive, &mut capture(&mut wire)).unwrap());
    let (_, pli) = wire.pop_front().unwrap();
    let Some(Ingress::Feedback(feedback)) = tx
        .receive(at, tx.binding(), &pli, None, &mut capture(&mut wire))
        .unwrap()
    else {
        panic!("expected protected PLI")
    };
    assert_eq!(feedback, [Feedback::Pli(send)]);
    assert_eq!(request.primary(), send);
    assert_eq!(request.position(), indices[1]);
    let prepared = tx
        .prepare_repair(at, stream, *request, expires, &original)
        .unwrap();
    assert!(matches!(
        tx.submit(at, prepared, 0, &mut capture(&mut wire)),
        Submission::Accepted { .. }
    ));
    let (_, repair) = wire.pop_front().unwrap();
    assert_eq!(repair.len(), packet_budget.bytes());
    let Ingress::Media(opened) = rx
        .receive(at, rx.binding(), &repair, None, &mut capture(&mut wire))
        .unwrap()
        .unwrap()
    else {
        panic!("RTX must reenter as primary media");
    };
    assert!(opened.repaired);
    assert_eq!(opened.route, receive);
    assert_eq!(opened.hop_position, request.position());
    assert_eq!(
        opened.packet.header().position.get(),
        original.header().position.get()
    );
    assert_eq!(opened.packet.payload(), original.payload());

    let held = tx
        .prepare_repair(at, stream, *request, expires, &original)
        .unwrap();
    assert!(tx.retire(send));
    assert!(matches!(
        tx.submit(at, held, 0, &mut |_, _| panic!(
            "retired writer submitted RTX"
        )),
        Submission::Dropped(Dropped::Stale)
    ));
    assert!(matches!(
        tx.prepare_repair(at, stream, *request, expires, &original),
        Err(Error::Scope)
    ));
}
