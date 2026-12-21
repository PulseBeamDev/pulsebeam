use std::{
    collections::VecDeque,
    num::{NonZeroU32, NonZeroU64},
};

use super::*;

const LIMITS: Limits = Limits {
    packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
    active_bindings: 3,
    epoch_bindings: 4,
};

fn binding(client: bool) -> Binding {
    Binding {
        epoch: NonZeroU64::MIN,
        generation: NonZeroU64::MIN,
        peer: if client {
            "127.0.0.1:10001"
        } else {
            "127.0.0.1:10002"
        }
        .parse()
        .unwrap(),
    }
}

fn session(role: Role, local: &LocalIdentity, peer: &LocalIdentity, now: Instant) -> Session {
    Session::new(
        Config {
            binding: binding(role == Role::Client),
            role,
            local,
            peer: peer.fingerprint(),
            limits: LIMITS,
        },
        now,
    )
    .unwrap()
}

#[derive(Default)]
struct Wire {
    frames: VecDeque<(bool, Vec<u8>)>,
    drop_accept: bool,
    drop_offer: bool,
    probes: [usize; 2],
}

impl Wire {
    fn send(&mut self, server: bool) -> impl FnMut(SocketAddr, &[u8]) -> SocketOutcome + '_ {
        move |destination, bytes| {
            assert_eq!(destination, binding(!server).peer);
            if bytes.len() == super::super::MAX_DATAGRAM_BYTES {
                assert_eq!(&bytes[..2], &[0x82, 204]);
                assert_eq!(bytes.len(), 1280 - 40 - 8);
                let count = &mut self.probes[usize::from(server)];
                *count = count.checked_add(1).unwrap();
            } else {
                assert!(bytes.len() <= 1200);
            }
            let drop = match bytes {
                [0x80, 204, ..] if !server => std::mem::take(&mut self.drop_offer),
                [0x81, 204, ..] if server => std::mem::take(&mut self.drop_accept),
                _ => false,
            };
            if !drop {
                self.frames.push_back((server, bytes.to_vec()));
            }
            SocketOutcome::Accepted { bytes: bytes.len() }
        }
    }

    fn deliver(&mut self, now: Instant, client: &mut Session, server: &mut Session) {
        for _ in 0..64 {
            let Some((from_server, bytes)) = self.frames.pop_front() else {
                return;
            };
            let receiver = if from_server {
                &mut *client
            } else {
                &mut *server
            };
            assert!(
                receiver
                    .receive(
                        now,
                        binding(from_server),
                        &bytes,
                        &mut self.send(!from_server)
                    )
                    .unwrap()
            );
        }
        panic!("WAN exchange did not quiesce");
    }
}

#[test]
fn authenticated_offer_retries_lost_accept_and_each_direction_proves_its_path() {
    let client_id = LocalIdentity::generate().unwrap();
    let server_id = LocalIdentity::generate().unwrap();
    let start = Instant::now();
    let mut client = session(Role::Client, &client_id, &server_id, start);
    let mut server = session(Role::Server, &server_id, &client_id, start);
    let mut wire = Wire {
        drop_accept: true,
        drop_offer: true,
        ..Wire::default()
    };
    client.tick(start, &mut wire.send(false)).unwrap();
    server.tick(start, &mut wire.send(true)).unwrap();
    wire.deliver(start, &mut client, &mut server);
    assert!(!wire.drop_offer && wire.drop_accept);
    assert!(!client.control_ready() && !server.control_ready());
    let start = start + RETRY;
    client.tick(start, &mut wire.send(false)).unwrap();
    let (_, offer) = wire.frames.front().unwrap();
    assert_eq!(offer.len(), 44);
    let wrong = Binding {
        generation: NonZeroU64::MIN.saturating_add(1),
        ..binding(false)
    };
    assert!(
        !server
            .receive(start, wrong, offer, &mut |_, _| panic!("wrong path"))
            .unwrap()
    );
    let mut corrupt = offer.clone();
    corrupt[12] ^= 1;
    assert!(
        server
            .receive(start, binding(false), &corrupt, &mut |_, _| panic!(
                "bad tag"
            ))
            .is_err()
    );
    wire.deliver(start, &mut client, &mut server);
    assert!(!wire.drop_accept);
    assert!(server.control_ready());
    assert!(!client.control_ready());
    assert!(client.protector.is_some());
    server
        .send_control(start, &[1, 11, 1], &mut wire.send(true))
        .unwrap();
    wire.deliver(start, &mut client, &mut server);
    assert!(client.take_control().is_none());
    assert_eq!(wire.probes, [0, 0]);
    assert!(server.lease(start).is_none());
    assert!(client.lease(start).is_none());

    let retry = start + RETRY;
    client.tick(retry, &mut wire.send(false)).unwrap();
    wire.deliver(retry, &mut client, &mut server);
    assert!(server.control_ready() && client.control_ready());
    assert_eq!(wire.probes, [1, 1]);
    assert!(server.lease(retry).is_some());
    assert!(client.lease(retry).is_some());
    exercise_bindings(&mut client, &mut server, retry);
    let expired = retry + Duration::from_secs(6);
    assert!(server.lease(expired).is_none());
    assert!(client.lease(expired).is_none());
}

#[test]
fn live_deadline_renewal_keeps_binding_without_extending_prepared_packets() {
    use crate::dtls_srtp::wan::{
        Direction,
        handoff::{Dropped, Submission},
    };

    let client_id = LocalIdentity::generate().unwrap();
    let server_id = LocalIdentity::generate().unwrap();
    let now = Instant::now();
    let mut client = session(Role::Client, &client_id, &server_id, now);
    let mut server = session(Role::Server, &server_id, &client_id, now);
    let mut wire = Wire::default();
    client.tick(now, &mut wire.send(false)).unwrap();
    server.tick(now, &mut wire.send(true)).unwrap();
    wire.deliver(now, &mut client, &mut server);

    let expires = now + Duration::from_millis(100);
    let renewed_until = now + Duration::from_millis(200);
    let outbound = LiveDeadline::new(expires);
    let inbound = LiveDeadline::new(expires);
    let spec = BindingSpec {
        authority: NonZeroU64::MIN,
        direction: Direction::Send,
        ssrc: NonZeroU32::MIN,
        purpose: Purpose::Live,
        expires,
    };
    let send = client
        .stage_binding_with_deadline(now, binding(true), spec, Some(outbound.clone()))
        .unwrap();
    let receive = server
        .stage_binding_with_deadline(
            now,
            binding(false),
            BindingSpec {
                direction: Direction::Receive,
                ..spec
            },
            Some(inbound.clone()),
        )
        .unwrap();
    client.activate_binding(now, send).unwrap();
    server.activate_binding(now, receive).unwrap();

    let rtp = |seq| [0x80, 0xe6, 0, seq, 1, 2, 3, 4, 0, 0, 0, 1, 0x65, 0x88];
    let queued = client.prepare_media(now, send, &rtp(1)).unwrap();
    assert!(outbound.renew(now, renewed_until));
    assert!(inbound.renew(now, renewed_until));
    assert!(matches!(
        client.submit_media(expires, queued, &mut |_, _| panic!(
            "expired prepared packet"
        )),
        Submission::Dropped(Dropped::Stale)
    ));

    let packet = client.prepare_media(expires, send, &rtp(2)).unwrap();
    assert!(matches!(
        client.submit_media(expires, packet, &mut wire.send(false)),
        Submission::Accepted { .. }
    ));
    let (_, sealed) = wire.frames.pop_front().unwrap();
    let opened = server.open_media(expires, binding(false), &sealed).unwrap();
    assert_eq!(opened.ticket, receive);
    assert_eq!(opened.expires, renewed_until);
    assert!(matches!(
        server.open_media(expires, binding(false), &sealed),
        Err(Error::Protection(_))
    ));
    let shortened_until = expires + Duration::from_millis(20);
    assert!(inbound.renew(expires, shortened_until));
    assert!(matches!(
        server.open_media(shortened_until, binding(false), &sealed),
        Err(Error::MediaBinding)
    ));
    assert!(!inbound.renew(shortened_until, renewed_until));
    assert!(!outbound.renew(renewed_until, renewed_until + Duration::from_secs(1)));
    assert!(matches!(
        client.prepare_media(renewed_until, send, &rtp(3)),
        Err(Error::MediaBinding)
    ));
    assert!(matches!(
        server.open_media(renewed_until, binding(false), &sealed),
        Err(Error::MediaBinding)
    ));
}

fn feedback_wire(session: &mut Session, now: Instant) -> Vec<u8> {
    let mut feedback = None;
    session
        .tick(now, &mut |_, bytes| {
            if bytes[1] == 205 {
                assert!(feedback.replace(bytes.to_vec()).is_none());
            }
            SocketOutcome::Accepted { bytes: bytes.len() }
        })
        .unwrap();
    feedback.expect("expected one protected CCFB report")
}

#[test]
fn srtcp_accounts_for_accepted_loss_not_unsent_holes() {
    use crate::dtls_srtp::wan::{Direction, handoff::Submission};

    let client_id = LocalIdentity::generate().unwrap();
    let server_id = LocalIdentity::generate().unwrap();
    let now = Instant::now();
    let mut client = session(Role::Client, &client_id, &server_id, now);
    let mut server = session(Role::Server, &server_id, &client_id, now);
    let mut wire = Wire::default();
    client.tick(now, &mut wire.send(false)).unwrap();
    server.tick(now, &mut wire.send(true)).unwrap();
    wire.deliver(now, &mut client, &mut server);
    let spec = BindingSpec {
        authority: NonZeroU64::MIN,
        ssrc: NonZeroU32::new(0x0506_0708).unwrap(),
        direction: Direction::Send,
        purpose: Purpose::Live,
        expires: now + Duration::from_secs(5),
    };
    let send_binding = client.stage_binding(now, binding(true), spec).unwrap();
    client.activate_binding(now, send_binding).unwrap();
    client.protector.as_mut().unwrap().send.seed(spec.ssrc, 0);
    let receive_binding = server
        .stage_binding(
            now,
            binding(false),
            BindingSpec {
                direction: Direction::Receive,
                ..spec
            },
        )
        .unwrap();
    server.activate_binding(now, receive_binding).unwrap();
    let mut delayed = Vec::new();
    // 1 is a burned but ambiguous submission; 2 was accepted and delayed.
    for slot in [0u8, 1, 2, 3] {
        let data = [0x80, 0xe6, 0x80, slot, 1, 2, 3, 4, 5, 6, 7, 8, slot];
        let prepared = client.prepare_media(now, send_binding, &data).unwrap();
        let mut sealed = Vec::new();
        let result = client.submit_media(now, prepared, &mut |_, bytes| {
            if slot == 1 {
                return SocketOutcome::Unknown;
            }
            sealed.extend_from_slice(bytes);
            SocketOutcome::AcceptedEct0 { bytes: bytes.len() }
        });
        assert_eq!(
            matches!(result, Submission::Accepted { bytes: 29, .. }),
            slot != 1
        );
        if slot == 2 {
            delayed = sealed;
        } else if slot != 1 {
            let ecn = if slot == 3 { Ecn::Ce } else { Ecn::Ect0 };
            server
                .open_media_with_ecn(now, binding(false), &sealed, Some(ecn))
                .unwrap();
        }
    }
    let report_at = now + Duration::from_millis(10);
    let feedback = feedback_wire(&mut server, report_at);
    assert_eq!(client.history.send.observations().bytes_in_flight, 87);
    assert_eq!(client.history.charged_bytes(), 87);
    client
        .receive_feedback(report_at, binding(true), &feedback)
        .unwrap();
    let reported = &client.history.send.observations().feedback;
    assert_eq!(reported.iter().filter(|entry| entry.received).count(), 2);
    assert!(reported.iter().all(|entry| entry.packet.0 != 1));
    assert!(client.ecn_marking_allowed());
    assert!(
        reported
            .iter()
            .any(|entry| entry.packet.0 == 3 && entry.ecn == Some(Ecn::Ce))
    );
    assert!(
        reported
            .iter()
            .any(|entry| entry.packet.0 == 0 && entry.ecn == Some(Ecn::Ect0))
    );
    assert!(
        client
            .receive_feedback(report_at, binding(true), &feedback)
            .is_err()
    );
    assert_eq!(client.history.charged_bytes(), 87);
    let loss_at = report_at + Duration::from_millis(31);
    client
        .tick(loss_at, &mut |_, bytes| SocketOutcome::Accepted {
            bytes: bytes.len(),
        })
        .unwrap();
    let loss = &client.history.send.observations().synthetic;
    assert_eq!(loss.len(), 1);
    assert_eq!(loss[0].packet.0, 2);
    assert_eq!(loss[0].transport_bytes, 29);
    assert_eq!(client.history.send.observations().bytes_in_flight, 0);

    server
        .open_media(loss_at, binding(false), &delayed)
        .unwrap();
    let recovery_at = loss_at + Duration::from_millis(10);
    let feedback = feedback_wire(&mut server, recovery_at);
    client
        .receive_feedback(recovery_at, binding(true), &feedback)
        .unwrap();
    let observations = &client.history.send.observations().feedback;
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].packet.0, 2);
    assert!(observations[0].recovered);
    assert!(
        !client.ecn_marking_allowed(),
        "bleached ECT(0) disables marking for the lease"
    );
    assert_eq!(client.history.send.observations().bytes_in_flight, 0);

    let mut reports = Vec::new();
    let mut at = recovery_at;
    for slot in [4u8, 5, 6] {
        let data = [0x80, 0xe6, 0x80, slot, 1, 2, 3, 4, 5, 6, 7, 8, slot];
        let prepared = client.prepare_media(at, send_binding, &data).unwrap();
        assert!(matches!(
            client.submit_media(at, prepared, &mut |_, bytes| {
                server.open_media(at, binding(false), bytes).unwrap();
                SocketOutcome::Accepted { bytes: bytes.len() }
            }),
            Submission::Accepted { bytes: 29, .. }
        ));
        at += Duration::from_millis(10);
        reports.push(feedback_wire(&mut server, at));
    }
    for (slot, report) in [6, 5, 4].into_iter().zip(reports.iter().rev()) {
        if slot == 4 {
            at += Duration::from_millis(501);
            assert!(client.send_budget(at).is_none());
        }
        client.receive_feedback(at, binding(true), report).unwrap();
        let input = client.history.send.observations();
        let received: Vec<_> = input
            .feedback
            .iter()
            .filter(|entry| entry.received)
            .collect();
        if slot == 4 {
            assert!(received.is_empty());
            assert!(!input.fresh_network_feedback);
            assert!(client.send_budget(at).is_none());
        } else {
            assert_eq!(received.len(), 1);
            assert_eq!(received[0].packet.0, slot);
            assert_eq!(received[0].recovered, slot == 5);
            assert!(client.send_budget(at).is_some());
        }
        assert_eq!(input.bytes_in_flight, 0);
        assert!(client.receive_feedback(at, binding(true), report).is_err());
    }

    let after_idle = at + Duration::from_secs(2);
    client
        .tick(after_idle, &mut |_, bytes| SocketOutcome::Accepted {
            bytes: bytes.len(),
        })
        .unwrap();
    assert!(
        !client.is_closed(),
        "feedback is not required for idle sessions"
    );
    let prepared = client
        .prepare_media(
            after_idle,
            send_binding,
            &[0x80, 0xe6, 0x80, 7, 1, 2, 3, 4, 5, 6, 7, 8, 7],
        )
        .unwrap();
    assert!(matches!(
        client.submit_media(after_idle, prepared, &mut |_, bytes| {
            SocketOutcome::Accepted { bytes: bytes.len() }
        }),
        Submission::Accepted { .. }
    ));
    let timeout = after_idle + Duration::from_secs(2);
    client
        .tick(timeout, &mut |_, bytes| {
            assert_eq!(
                bytes[1], 204,
                "only control can leave after feedback expiry"
            );
            SocketOutcome::Accepted { bytes: bytes.len() }
        })
        .unwrap();
    assert!(client.control_ready());
    assert!(client.lease(timeout).is_none());
    assert!(client.send_budget(timeout).is_none());
}

#[test]
fn srtcp_nack_and_rtx_use_the_exact_live_primary_in_both_directions() {
    use pulsebeam_core::rtp_nack::{NackSchedule, Timing};

    use crate::dtls_srtp::wan::{
        Direction,
        handoff::{Dropped, Submission},
    };

    let client_id = LocalIdentity::generate().unwrap();
    let server_id = LocalIdentity::generate().unwrap();
    let now = Instant::now();
    let mut client = session(Role::Client, &client_id, &server_id, now);
    let mut server = session(Role::Server, &server_id, &client_id, now);
    let mut wire = Wire::default();
    client.tick(now, &mut wire.send(false)).unwrap();
    server.tick(now, &mut wire.send(true)).unwrap();
    wire.deliver(now, &mut client, &mut server);
    let spec = BindingSpec {
        authority: NonZeroU64::MIN,
        ssrc: NonZeroU32::new(0x0506_0708).unwrap(),
        direction: Direction::Send,
        purpose: Purpose::Live,
        expires: now + Duration::from_secs(2),
    };
    let rtx_spec = BindingSpec {
        ssrc: NonZeroU32::new(0x0506_0709).unwrap(),
        purpose: Purpose::Rtx(Rtx {
            primary: spec.ssrc,
            primary_pt: 102,
            repair_pt: 111,
        }),
        ..spec
    };
    assert!(matches!(
        client.stage_binding(now, binding(true), rtx_spec),
        Err(Error::MediaBinding)
    ));
    let install = |session: &mut Session, client: bool, spec| {
        let ticket = session.stage_binding(now, binding(client), spec).unwrap();
        session.activate_binding(now, ticket).unwrap();
        ticket
    };
    let primary_tx = install(&mut client, true, spec);
    let primary_rx = install(
        &mut server,
        false,
        BindingSpec {
            direction: Direction::Receive,
            ..spec
        },
    );
    let repair_tx = install(&mut client, true, rtx_spec);
    install(
        &mut server,
        false,
        BindingSpec {
            direction: Direction::Receive,
            ..rtx_spec
        },
    );
    client.protector.as_mut().unwrap().send.seed(spec.ssrc, 800);
    let original = |sequence| {
        [
            0x80,
            0xe6,
            3,
            sequence + 32,
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            8,
            sequence,
        ]
    };
    let reorder = Duration::from_millis(10);
    let mut holes = NackSchedule::new(Timing {
        reorder,
        retry: Duration::from_millis(15),
        attempts: 3,
    });
    let mut highest = None;
    for sequence in [0_u8, 1, 2] {
        let position = 800 + u64::from(sequence);
        let prepared = client
            .prepare_media(now, primary_tx, &original(sequence))
            .unwrap();
        assert!(matches!(
            client.submit_media(now, prepared, &mut |_, bytes| {
                if sequence != 1 {
                    let received = server.open_media(now, binding(false), bytes).unwrap();
                    assert!(!received.repaired);
                    assert_eq!(received.position, position);
                    holes.observe(highest, received.position, now, Some(spec.expires));
                    highest = Some(received.position);
                }
                SocketOutcome::Accepted { bytes: bytes.len() }
            }),
            Submission::Accepted { .. }
        ));
    }

    assert_eq!(holes.poll(now), None);
    let at = now + reorder;
    let pair = holes.poll(at).unwrap();
    let mut nack = Vec::new();
    let mut capture = |_, bytes: &[u8]| {
        nack.extend_from_slice(bytes);
        SocketOutcome::Accepted { bytes: bytes.len() }
    };
    assert_eq!(pair, (801, 0));
    assert!(
        server
            .send_nack(at, primary_rx, pair, &mut capture)
            .unwrap()
    );
    assert_eq!(nack.get(0..2), Some([0x81, 205].as_slice()));
    let requests = client.receive_feedback(at, binding(true), &nack).unwrap();
    let [Feedback::Nack(request)] = requests.as_slice() else {
        panic!("one missing position expected");
    };
    assert_eq!(
        *request,
        RepairRequest {
            ticket: primary_tx,
            position: 801
        }
    );
    assert!(client.receive_feedback(at, binding(true), &nack).is_err());
    let mut pli = Vec::new();
    assert!(
        server
            .send_pli(at, primary_tx, &mut |_, _| panic!(
                "wrong-direction PLI reached writer"
            ))
            .is_err()
    );
    assert!(
        server
            .send_pli(at, primary_rx, &mut |_, bytes| {
                pli.extend_from_slice(bytes);
                SocketOutcome::Accepted { bytes: bytes.len() }
            })
            .unwrap()
    );
    assert_eq!(pli[..4], [0x81, 206, 0, 2]);
    assert!(client.receive_feedback(at, binding(false), &pli).is_err());
    assert_eq!(
        client.receive_feedback(at, binding(true), &pli).unwrap(),
        [Feedback::Pli(primary_tx)]
    );
    assert!(client.receive_feedback(at, binding(true), &pli).is_err());
    assert!(client.history.send.observations().feedback.is_empty());
    client
        .receive_feedback(at, binding(true), &feedback_wire(&mut server, at))
        .unwrap();

    assert!(matches!(
        client.prepare_rtx(at, repair_tx, *request, &original(2), spec.expires),
        Err(Error::MediaBinding)
    ));
    let prepared = client
        .prepare_rtx(at, repair_tx, *request, &original(1), spec.expires)
        .unwrap();
    let mut repair_wire = Vec::new();
    assert!(matches!(
        client.submit_media(at, prepared, &mut |_, bytes| {
            repair_wire.extend_from_slice(bytes);
            SocketOutcome::Accepted { bytes: bytes.len() }
        }),
        Submission::Accepted { .. }
    ));
    let repaired = server.open_media(at, binding(false), &repair_wire).unwrap();
    assert!(repaired.repaired);
    assert_eq!(repaired.ticket, primary_rx);
    assert_eq!(repaired.position, request.position);
    assert_eq!(repaired.plaintext, original(1));
    holes.observe(highest, repaired.position, at, Some(spec.expires));
    assert_eq!(holes.next_deadline(), None);

    let at = at + Duration::from_millis(20);
    client
        .receive_feedback(at, binding(true), &feedback_wire(&mut server, at))
        .unwrap();
    assert!(client.history.send.observations().fresh_network_feedback);

    let expires = at + Duration::from_millis(1);
    let expired = client
        .prepare_rtx(at, repair_tx, *request, &original(1), expires)
        .unwrap();
    assert!(matches!(
        client.submit_media(expires, expired, &mut |_, _| panic!(
            "expired original emitted RTX"
        )),
        Submission::Dropped(Dropped::Stale)
    ));
    let held = client
        .prepare_rtx(expires, repair_tx, *request, &original(1), spec.expires)
        .unwrap();
    assert!(client.retire_binding(primary_tx));
    assert!(
        client
            .feedback_binding(Direction::Send, repair_tx.spec().ssrc, expires)
            .is_none()
    );
    assert!(client.activate_binding(expires, repair_tx).is_err());
    assert!(matches!(
        client.submit_media(expires, held, &mut |_, _| panic!(
            "retired primary emitted RTX"
        )),
        Submission::Dropped(Dropped::Stale)
    ));
    assert!(server.retire_binding(primary_rx));
    assert!(matches!(
        server.open_media(at, binding(false), &repair_wire),
        Err(Error::MediaBinding)
    ));
}

#[test]
fn feedback_timeout_tracks_only_authorized_send_bindings() {
    use crate::dtls_srtp::wan::{Direction, handoff::Submission};

    let client_id = LocalIdentity::generate().unwrap();
    let server_id = LocalIdentity::generate().unwrap();
    for (expire, other_in_flight) in [(false, false), (true, false), (false, true)] {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(2);
        let mut client = session(Role::Client, &client_id, &server_id, now);
        let mut server = session(Role::Server, &server_id, &client_id, now);
        let mut wire = Wire::default();
        client.tick(now, &mut wire.send(false)).unwrap();
        server.tick(now, &mut wire.send(true)).unwrap();
        wire.deliver(now, &mut client, &mut server);
        let mut install = |label, expires, send| {
            let spec = BindingSpec {
                authority: NonZeroU64::MIN,
                ssrc: NonZeroU32::new(u32::from(label)).unwrap(),
                direction: Direction::Send,
                purpose: Purpose::Live,
                expires,
            };
            let ticket = client.stage_binding(now, binding(true), spec).unwrap();
            client.activate_binding(now, ticket).unwrap();
            if send {
                let data = [0x80, 0xe6, 0x80, 0, 1, 2, 3, 4, 0, 0, 0, label, 1];
                let prepared = client.prepare_media(now, ticket, &data).unwrap();
                assert!(matches!(
                    client.submit_media(now, prepared, &mut |_, bytes| {
                        SocketOutcome::Accepted { bytes: bytes.len() }
                    }),
                    Submission::Accepted { .. }
                ));
            }
            ticket
        };
        let retired = install(
            1u8,
            if expire {
                deadline
            } else {
                deadline + Duration::from_secs(1)
            },
            true,
        );
        install(2u8, deadline + Duration::from_secs(1), other_in_flight);
        if !expire {
            assert!(client.retire_binding(retired));
        }
        let original = client.lease(now).unwrap();
        client.tick(deadline, &mut wire.send(false)).unwrap();
        if other_in_flight {
            assert!(client.lease(deadline).is_none());
            assert!(client.control_ready());
            wire.deliver(deadline, &mut client, &mut server);
            assert_ne!(client.lease(deadline).unwrap(), original);
            assert!(
                client
                    .feedback_binding(Direction::Send, NonZeroU32::new(2).unwrap(), deadline)
                    .is_none()
            );
        } else {
            assert_eq!(client.lease(deadline), Some(original));
        }
    }
}

fn exercise_bindings(client: &mut Session, server: &mut Session, now: Instant) {
    use crate::dtls_srtp::wan::{
        Direction,
        handoff::{Dropped, Submission},
    };

    fn rtp(ssrc: u32, sequence: u16) -> [u8; 14] {
        let [hi, lo] = sequence.to_be_bytes();
        let [a, b, c, d] = ssrc.to_be_bytes();
        [0x80, 0xe6, hi, lo, 1, 2, 3, 4, a, b, c, d, 0x65, 0x88]
    }

    let mut bindings = Vec::new();
    for (sequence, id) in [(0xffff, 0x05060708), (0, 0x05060709), (0xfffd, 0x0506070a)] {
        let spec = BindingSpec {
            authority: NonZeroU64::MIN,
            direction: Direction::Send,
            ssrc: NonZeroU32::new(id).unwrap(),
            purpose: Purpose::Live,
            expires: now.checked_add(Duration::from_secs(30)).unwrap(),
        };
        let position = u64::from(sequence);
        let send = client.stage_binding(now, binding(true), spec).unwrap();
        let receive = server
            .stage_binding(
                now,
                binding(false),
                BindingSpec {
                    direction: Direction::Receive,
                    ..spec
                },
            )
            .unwrap();
        assert_eq!(
            client.stage_binding(now, binding(true), spec).unwrap(),
            send
        );
        client
            .protector
            .as_mut()
            .unwrap()
            .send
            .seed(spec.ssrc, position);
        let clear = rtp(id, sequence);
        assert!(matches!(
            client.prepare_media(now, send, &clear),
            Err(Error::MediaBinding)
        ));
        assert!(matches!(
            client.activate_binding(now, receive),
            Err(Error::MediaBinding)
        ));
        client.activate_binding(now, send).unwrap();
        let prepared = client.prepare_media(now, send, &clear).unwrap();
        let mut wire = Vec::new();
        assert!(matches!(
            client.submit_media(now, prepared, &mut |_, bytes| {
                wire.extend_from_slice(bytes);
                SocketOutcome::Accepted { bytes: bytes.len() }
            }),
            Submission::Accepted { bytes: 30, .. }
        ));
        assert!(matches!(
            server.open_media(now, binding(false), &wire),
            Err(Error::MediaBinding)
        ));
        server.activate_binding(now, receive).unwrap();
        let mut wrong = wire.clone();
        wrong[6] ^= 1;
        assert!(matches!(
            server.open_media(now, binding(false), &wrong),
            Err(Error::Protection(_))
        ));
        let received = server.open_media(now, binding(false), &wire).unwrap();
        assert_eq!(received.ticket, receive);
        assert_eq!(received.position, position);
        assert_eq!(received.plaintext, clear);
        assert!(matches!(
            server.open_media(now, binding(false), &wire),
            Err(Error::Protection(_))
        ));
        let receipt = server
            .history
            .receive
            .receipt(
                history::space(spec.ssrc),
                pulsebeam_feedback::PacketId(position),
            )
            .unwrap();
        assert_eq!(receipt.tag, position);
        bindings.push(send);
    }
    assert_eq!(client.history.send.observations().bytes_in_flight, 90);
    assert_eq!(server.history.receive.len(), 3);

    let ssrc = bindings[0].spec().ssrc.get();
    let accepted_at = now.checked_add(Duration::from_millis(1)).unwrap();
    for (seq, outcome) in [
        (0x8000, SocketOutcome::Unknown),
        (0x8001, SocketOutcome::Accepted { bytes: 29 }),
        (0x8002, SocketOutcome::Failed),
        (0x8003, SocketOutcome::WouldBlock),
    ] {
        let prepared = client
            .prepare_media(now, bindings[0], &rtp(ssrc, seq))
            .unwrap();
        let result = client.submit_media(now, prepared, &mut |_, _| outcome);
        assert_eq!(client.history.send.observations().bytes_in_flight, 90);
        assert_eq!(client.history.charged_bytes(), 90);
        if let Submission::Retry(retry) = result {
            assert!(matches!(
                client.submit_media(accepted_at, retry, &mut |_, bytes| {
                    SocketOutcome::Accepted { bytes: bytes.len() }
                }),
                Submission::Accepted { bytes: 30, .. }
            ));
        }
    }
    assert_eq!(client.history.send.observations().bytes_in_flight, 120);
    assert_eq!(client.history.charged_bytes(), 120);
    let now = accepted_at;
    let old = bindings[0];
    let earlier = rtp(old.spec().ssrc.get(), 0x8004);
    let queued = client.prepare_media(now, old, &earlier).unwrap();
    assert!(client.retire_binding(old));
    assert!(matches!(
        client.submit_media(now, queued, &mut |_, _| panic!(
            "retired binding reached the socket"
        )),
        Submission::Dropped(Dropped::Stale)
    ));
    assert!(matches!(
        client.stage_binding(now, binding(true), old.spec()),
        Err(Error::Protection(_))
    ));
    let next = bindings[1];
    let now = now.checked_add(Duration::from_millis(20)).unwrap();
    let mut full = rtp(next.spec().ssrc.get(), 1).to_vec();
    full.resize(1200, 0x61);
    let prepared = client.prepare_media(now, next, &full).unwrap();
    assert!(matches!(
        client.submit_media(now, prepared, &mut |_, payload| {
            assert_eq!(
                server
                    .open_media(now, binding(false), payload)
                    .unwrap()
                    .plaintext,
                full
            );
            SocketOutcome::Accepted {
                bytes: payload.len(),
            }
        }),
        Submission::Accepted { bytes: 1216, .. }
    ));
    let queued = client
        .prepare_media(now, next, &rtp(next.spec().ssrc.get(), 1))
        .unwrap();
    let changed = Binding {
        generation: NonZeroU64::MIN.saturating_add(1),
        ..binding(true)
    };
    assert!(client.replace_path(now, changed));
    assert_eq!(client.history.send.observations().bytes_in_flight, 0);
    assert!(matches!(
        client.activate_binding(now, next),
        Err(Error::MediaBinding)
    ));
    assert!(matches!(
        client.submit_media(now, queued, &mut |_, _| panic!(
            "old path reached the socket"
        )),
        Submission::Dropped(Dropped::Stale)
    ));
}

#[test]
fn exporter_without_authenticated_offer_times_out_on_both_ends() {
    let now = Instant::now();
    let a = LocalIdentity::generate().unwrap();
    let b = LocalIdentity::generate().unwrap();
    let mut client = session(Role::Client, &a, &b, now);
    let mut server = session(Role::Server, &b, &a, now);
    let mut wire = Wire {
        drop_offer: true,
        ..Wire::default()
    };
    client.tick(now, &mut wire.send(false)).unwrap();
    server.tick(now, &mut wire.send(true)).unwrap();
    wire.deliver(now, &mut client, &mut server);
    assert!(!wire.drop_offer);
    for side in [&mut client, &mut server] {
        assert!(side.protector.is_some());
        assert!(!side.control_ready());
        assert!(side.lease(now).is_none());
        let expired = now + CAPABILITY_TIMEOUT;
        assert!(matches!(
            side.tick(expired, &mut |_, _| panic!("expired capability retry")),
            Err(Error::Incompatible)
        ));
        assert!(side.is_closed() && side.protector.is_none());
    }
}
