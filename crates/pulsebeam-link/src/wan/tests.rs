use std::{collections::VecDeque, num::NonZeroU64, time::Duration};

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TestWindow {
    key: NonZeroU32,
    start: u64,
    forms: u8,
}

struct TestCodec;

impl Codec<u8> for TestCodec {
    type Window = TestWindow;

    fn route(&self, window: TestWindow) -> (NonZeroU32, u64) {
        (window.key, window.start)
    }

    fn encode(
        &self,
        window: TestWindow,
        position: u64,
        value: &u8,
        dst: &mut [u8],
    ) -> Result<usize, CodecError> {
        let [_, _, _, _, _, _, high, low] = position.to_be_bytes();
        let [a, b, c, d] = window.key.get().to_be_bytes();
        let out = dst.get_mut(..13).ok_or(CodecError::TooLarge)?;
        out.copy_from_slice(&[0x80, 0x66, high, low, 1, 2, 3, 4, a, b, c, d, *value]);
        Ok(out.len())
    }

    fn decode(&self, window: TestWindow, plaintext: &[u8]) -> Result<(u64, u8), CodecError> {
        let [0x80, 0x66, high, low, .., payload] = plaintext else {
            return Err(CodecError::Malformed);
        };
        Ok((
            (window.start & !0xffff) | u64::from(u16::from_be_bytes([*high, *low])),
            *payload,
        ))
    }
}

type Link = Driver<TestCodec, TestWindow>;
type Wire = VecDeque<(SocketAddr, Vec<u8>)>;

fn link_pair(now: Instant, limits: Limits) -> ((Link, PeerControl), (Link, PeerControl)) {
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
) -> ((Link, PeerControl), (Link, PeerControl)) {
    let mut links = crate::LinkControl::<()>::new(|| LinkTime(0)).unwrap();
    let mut build = |role, credential, expected_peer, port| {
        Link::with_pinned_peer(
            crate::NetworkPeer {
                endpoint: SocketAddr::from(([127, 0, 0, 1], port)),
                role,
                credential,
                expected_peer,
            },
            links.reserve_network_id().unwrap(),
            NonZeroU64::MIN,
            limits,
            TestCodec,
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
    tx: &mut Link,
    rx: &mut Link,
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
                .receive(now, target.binding(), &packet, &mut capture(wire))?
                .is_none()
        );
    }
    assert!(wire.is_empty());
    Ok(())
}

fn open_pair(tx: &mut Link, rx: &mut Link, now: Instant, wire: &mut Wire) {
    tx.tick(now, &mut capture(wire)).unwrap();
    rx.tick(now, &mut capture(wire)).unwrap();
    deliver(tx, rx, now, wire, MAX_DATAGRAM_BYTES).unwrap();
    assert!(tx.lease(now).is_some());
    assert!(rx.lease(now).is_some());
}

#[test]
fn replacement_pin_rejects_retired_credential_before_control_or_media() {
    let now = Instant::now();
    let limits = Limits {
        active_windows: 1,
        epoch_windows: 2,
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
fn exact_window_ack_gates_link_delivery_of_full_position() {
    let now = Instant::now();
    let ((mut tx, tx_control), (mut rx, mut rx_control)) = link_pair(
        now,
        Limits {
            active_windows: 1,
            epoch_windows: 2,
        },
    );
    let ownership: Box<[u8]> = Box::new([1, 11, 0x55]);
    assert_eq!(
        tx_control.try_send(ownership.clone(), LinkTime(u64::MAX)),
        Err(crate::SendErrorKind::NotReady)
    );
    let mut wire = Wire::new();
    let window = TestWindow {
        start: (1 << 48) | 0x18000,
        key: NonZeroU32::new(0x05060708).unwrap(),
        forms: 1,
    };
    let position = window.start | 0x7fff;
    let spec = WindowSpec {
        authority: NonZeroU64::MIN,
        direction: Direction::Send,
        start: window.start,
        ssrc: window.key,
        purpose: Purpose::Repair { position },
        expires: now.checked_add(Duration::from_secs(4)).unwrap(),
    };
    assert!(tx.stage(now, tx.binding(), spec, window).is_err());
    tx.tick(now, &mut capture(&mut wire)).unwrap();
    rx.tick(now, &mut capture(&mut wire)).unwrap();
    deliver(&mut tx, &mut rx, now, &mut wire, 1200).unwrap();
    assert!(tx_control.is_ready() && rx_control.is_ready());
    assert!(tx.lease(now).is_none() && rx.lease(now).is_none());
    assert!(tx.stage(now, tx.binding(), spec, window).is_err());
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
        rx.receive(now, rx.binding(), &control, &mut |to, bytes| {
            wire.push_back((to, bytes.to_vec()));
            SocketOutcome::Accepted { bytes: bytes.len() }
        })
        .unwrap()
        .is_none()
    );
    assert_eq!(rx_control.try_recv(), Some(full));
    assert!(
        rx.receive(now, rx.binding(), &control, &mut capture(&mut wire))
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
    let send = tx.stage(now, tx.binding(), spec, window).unwrap();
    let receive_spec = WindowSpec {
        direction: Direction::Receive,
        ..spec
    };
    let receive = rx.stage(now, rx.binding(), receive_spec, window).unwrap();
    let wrong = TestWindow { forms: 2, ..window };
    assert!(matches!(
        tx.stage(now, tx.binding(), spec, window),
        Err(Error::Scope)
    ));
    assert!(matches!(
        tx.stage(now, tx.binding(), spec, wrong),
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
            window,
            WindowSpec {
                authority: NonZeroU64::MIN.saturating_add(1),
                ..spec
            },
            None
        ),
        Err(Error::Scope)
    ));
    assert!(tx.prepare(now, send, position, &42).is_err());
    tx.activate(now, send, window, spec, None).unwrap();
    assert!(tx.activate(now, send, window, spec, None).is_err());
    let sealed = tx
        .prepare_with(now, send, position, |codec, staged, dst| {
            assert_eq!(staged, send);
            codec.encode(staged.descriptor(), position, &42, dst)
        })
        .unwrap();
    let mut attempted = None;
    let Submission::Retry(sealed) = tx.submit(now, sealed, &mut |destination, bytes| {
        attempted = Some((destination, bytes.to_vec()));
        SocketOutcome::WouldBlock
    }) else {
        panic!("definite zero socket progress must retain the datagram");
    };
    let (expected_destination, expected_datagram) = attempted.unwrap();
    assert!(tx.lease(now).is_some());
    assert!(matches!(
        tx.submit(now, sealed, &mut |destination, bytes| {
            assert_eq!(destination, expected_destination);
            assert_eq!(bytes, expected_datagram);
            wire.push_back((destination, bytes.to_vec()));
            SocketOutcome::Accepted { bytes: bytes.len() }
        }),
        Submission::Accepted { bytes: 29 }
    ));
    let (_, packet) = wire.pop_front().unwrap();
    let mut collect = |destination, bytes: &[u8]| {
        wire.push_back((destination, bytes.to_vec()));
        SocketOutcome::Accepted { bytes: bytes.len() }
    };
    assert!(
        rx.receive_with_decoder::<()>(
            now,
            rx.binding(),
            &packet,
            None,
            &mut collect,
            |_, _, _| panic!("inactive receive ticket")
        )
        .is_err()
    );
    rx.activate(now, receive, window, receive_spec, None)
        .unwrap();
    let Ingress::Media(opened) = rx
        .receive_with_decoder(
            now,
            rx.binding(),
            &packet,
            None,
            &mut collect,
            |codec, staged, bytes| {
                assert_eq!(staged, receive);
                let (position, value) = codec.decode(staged.descriptor(), bytes)?;
                Ok((position, (value, staged.spec().purpose)))
            },
        )
        .unwrap()
        .unwrap()
    else {
        panic!("media expected");
    };
    assert_eq!(opened.position, position);
    assert_eq!(opened.route, receive);
    assert_eq!(opened.packet, (42, Purpose::Repair { position }));
    assert!(rx.retire(receive));
    assert!(
        rx.activate(now, receive, window, receive_spec, None)
            .is_err()
    );
    assert!(
        rx.receive(now, rx.binding(), &packet, &mut collect)
            .is_err()
    );
    assert!(wire.is_empty());
    tx_control.try_send(ownership, LinkTime(u64::MAX)).unwrap();
    let feedback_at = now + Duration::from_millis(20);
    rx.tick(feedback_at, &mut |destination, bytes| {
        wire.push_back((destination, bytes.to_vec()));
        SocketOutcome::Accepted { bytes: bytes.len() }
    })
    .unwrap();
    for (_, feedback) in wire.drain(..) {
        tx.receive(feedback_at, tx.binding(), &feedback, &mut |_, bytes| {
            SocketOutcome::Accepted { bytes: bytes.len() }
        })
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
    assert!(tx.retire(send));
    let next_position = position.saturating_sub(1);
    let next_key = window.key.saturating_add(1);
    let next_window = TestWindow {
        key: next_key,
        ..window
    };
    let next_spec = WindowSpec {
        ssrc: next_key,
        purpose: Purpose::Repair {
            position: next_position,
        },
        ..spec
    };
    let staged = tx
        .stage(feedback_at, tx.binding(), next_spec, next_window)
        .unwrap();
    tx.activate(feedback_at, staged, next_window, next_spec, None)
        .unwrap();
    let sealed = tx.prepare(feedback_at, staged, next_position, &43).unwrap();
    let expected_len = sealed.wire_len();
    let mut mtu_attempts = 0_usize;
    let result = tx.submit(feedback_at, sealed, &mut |destination, bytes| {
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
    assert!(tx.prepare(feedback_at, staged, next_position, &43).is_err());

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
    let now = Instant::now();
    let ((mut tx, _), (mut rx, _)) = link_pair(
        now,
        Limits {
            active_windows: 2,
            epoch_windows: 3,
        },
    );
    let mut wire = Wire::new();
    open_pair(&mut tx, &mut rx, now, &mut wire);
    let window = TestWindow {
        key: NonZeroU32::MIN,
        start: 0x18000,
        forms: 1,
    };
    let spec = WindowSpec {
        authority: NonZeroU64::MIN,
        direction: Direction::Send,
        start: window.start,
        ssrc: window.key,
        purpose: Purpose::Live,
        expires: now + Duration::from_millis(5),
    };
    let tx_deadline = LiveDeadline::new(spec.expires);
    let rx_deadline = LiveDeadline::new(spec.expires);
    let send = tx
        .stage_with_deadline(now, tx.binding(), spec, window, Some(tx_deadline.clone()))
        .unwrap();
    let receive_spec = WindowSpec {
        direction: Direction::Receive,
        ..spec
    };
    let receive = rx
        .stage_with_deadline(
            now,
            rx.binding(),
            receive_spec,
            window,
            Some(rx_deadline.clone()),
        )
        .unwrap();
    let alias = NonZeroU32::MIN.saturating_add(1);
    let apt = [102, 111];
    let collision = TestWindow {
        key: alias.saturating_add(1),
        ..window
    };
    let other = WindowSpec {
        ssrc: collision.key,
        ..spec
    };
    let rejected = tx.stage(now, tx.binding(), other, collision).unwrap();
    assert!(
        tx.activate(now, rejected, collision, other, Some((window.key, apt)))
            .is_err()
    );
    assert!(!tx.retire(rejected));
    assert!(tx.stage(now, tx.binding(), other, collision).is_err());
    let stream = tx
        .activate(now, send, window, spec, Some((alias, apt)))
        .unwrap()
        .unwrap();
    rx.activate(now, receive, window, receive_spec, Some((alias, apt)))
        .unwrap();
    let expires = now + Duration::from_secs(1);
    assert!(tx_deadline.renew(now, expires));
    assert!(rx_deadline.renew(now, expires));

    let first = tx.prepare(now, send, window.start, &41).unwrap();
    assert!(matches!(
        tx.submit(now, first, &mut capture(&mut wire)),
        Submission::Accepted { .. }
    ));
    let (_, primary) = wire.pop_front().unwrap();
    assert!(matches!(
        rx.receive_with_decoder::<u8>(
            now,
            rx.binding(),
            &primary,
            None,
            &mut capture(&mut wire),
            |_, _, _| Err(CodecError::TooLarge),
        ),
        Err(Error::Codec(CodecError::TooLarge))
    ));
    let at = now + Duration::from_millis(10);
    rx.tick(at, &mut capture(&mut wire)).unwrap();
    let (_, report) = wire.pop_front().unwrap();
    tx.receive(at, tx.binding(), &report, &mut capture(&mut wire))
        .unwrap();
    assert_eq!(
        tx.send_budget(at).unwrap().feedback_at,
        at,
        "local refusal cannot erase an authenticated hop receipt"
    );
    assert!(
        rx.send_nack(at, receive, (0x8001, 0), &mut capture(&mut wire))
            .unwrap()
    );
    let (_, nack) = wire.pop_front().unwrap();
    let Ingress::Feedback(requests) = tx
        .receive(at, tx.binding(), &nack, &mut capture(&mut wire))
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
        .receive(at, tx.binding(), &pli, &mut capture(&mut wire))
        .unwrap()
    else {
        panic!("expected protected PLI")
    };
    assert_eq!(feedback, [Feedback::Pli(send)]);
    assert_eq!(request.primary(), send);
    assert_eq!(request.position(), window.start + 1);
    let encode = |codec: &TestCodec, primary: Staged<TestWindow>, dst: &mut [u8]| {
        assert_eq!(primary, send);
        codec.encode(primary.descriptor(), request.position(), &42, dst)
    };
    let prepared = tx
        .prepare_repair_with(at, stream, *request, 0, expires, encode)
        .unwrap();
    assert!(matches!(
        tx.submit(at, prepared, &mut capture(&mut wire)),
        Submission::Accepted { .. }
    ));
    let (_, repair) = wire.pop_front().unwrap();
    let Ingress::Media(opened) = rx
        .receive(at, rx.binding(), &repair, &mut capture(&mut wire))
        .unwrap()
        .unwrap()
    else {
        panic!("RTX must reenter as primary media");
    };
    assert!(opened.repaired);
    assert_eq!(opened.route, receive);
    assert_eq!(opened.position, request.position());
    assert_eq!(opened.packet, 42);

    let held = tx
        .prepare_repair_with(at, stream, *request, 1, expires, encode)
        .unwrap();
    assert!(tx.retire(send));
    assert!(matches!(
        tx.submit(at, held, &mut |_, _| panic!("retired writer submitted RTX")),
        Submission::Dropped(Dropped::Stale)
    ));
    assert!(matches!(
        tx.prepare_repair_with(at, stream, *request, 2, expires, encode),
        Err(Error::Scope)
    ));
}
