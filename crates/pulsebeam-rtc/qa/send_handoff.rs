//! Local send traces starting after path admission and key export. Prepared
//! bytes never leave the local owner/adapter boundary.

use super::*;
use std::num::NonZeroU128;

const MID: &str = "video";
const FIRST: u64 = 65_535;
const SECOND: u64 = FIRST + 1;
const PAYLOAD_BYTES: usize = 64;

pub(super) fn local_send_owner() -> (Instant, RtcConnection) {
    send_owner(PAYLOAD_BYTES)
}

fn send_owner(max_queued_media_bytes: usize) -> (Instant, RtcConnection) {
    let now = Instant::now();
    let local = "192.0.2.2:41000".parse().unwrap();
    let remote = "192.0.2.1:50000".parse().unwrap();
    let (media, _) = include_str!("../tests/fixtures/chrome-representative.sdp")
        .split_once("m=application")
        .unwrap();
    let offer = media
        .replace("BUNDLE audio video data", "BUNDLE audio video")
        .replace("a=sendonly", "a=recvonly");
    let mut rtc = RtcConnection::accept(
        ConnectionConfig {
            local_candidates: vec![crate::LocalCandidate::Udp(local)],
            limits: crate::ConnectionLimits {
                max_queued_media_bytes,
                ..crate::ConnectionLimits::default()
            },
            ..ConnectionConfig::default()
        },
        SdpOffer::new(offer),
        now,
        ConnectionEntropy::new([43; 32]),
    )
    .unwrap()
    .connection;
    rtc.transport
        .install_local_send_path_for_test(local, remote)
        .unwrap();
    for _ in 0..8 {
        match rtc.poll(now) {
            Output::Event(Event::Connected) => {
                assert!(rtc.commit.history.test_active_epoch().is_some());
                return (now, rtc);
            }
            Output::Event(_) | Output::Idle { .. } => {}
            output => panic!("unexpected fixture initialization output: {output:?}"),
        }
    }
    panic!("fixture did not consume the connected event");
}

fn packet(sequence: u64) -> RtpWrite {
    RtpWrite {
        sequence,
        timestamp: 9000,
        marker: true,
        payload: vec![7; PAYLOAD_BYTES].into(),
        extensions: vec![],
    }
}

fn sender(rtc: &RtcConnection) -> crate::SenderStats {
    rtc.stats()
        .senders
        .into_iter()
        .find(|sender| sender.mid.as_ref() == MID)
        .unwrap()
}

fn next_output(rtc: &mut RtcConnection, now: Instant, defer: bool) -> Output {
    for _ in 0..8 {
        let output = if defer {
            rtc.poll_for_handoff(now, None)
        } else {
            rtc.poll(now)
        };
        if !matches!(output, Output::Event(_)) {
            return output;
        }
    }
    panic!("send owner did not reach an output or idle after draining events");
}

#[derive(Debug, PartialEq, Eq)]
struct Accounting {
    wire_bytes: u64,
    flight: u64,
    pacing_charge: u128,
    next_twcc: u64,
    primary_index: Option<u64>,
    sender_packets: u64,
    sender_payload_bytes: u64,
}

fn accounting(rtc: &RtcConnection) -> Accounting {
    let (pacing_charge, next_twcc) = rtc.egress.test_handoff_accounting();
    let sender = sender(rtc);
    Accounting {
        wire_bytes: rtc.commit.counters.rtp_bytes,
        flight: rtc.commit.history.controller_inputs().bytes_in_flight,
        pacing_charge,
        next_twcc,
        primary_index: rtc.rtp_egress_progress(MID, None).unwrap().primary,
        sender_packets: sender.transmitted_packets,
        sender_payload_bytes: sender.transmitted_payload_bytes,
    }
}

fn accepted(before: Accounting, index: u64, wire_len: usize) -> Accounting {
    let bytes = u64::try_from(wire_len).unwrap();
    Accounting {
        wire_bytes: before.wire_bytes.checked_add(bytes).unwrap(),
        flight: before.flight.checked_add(bytes).unwrap(),
        pacing_charge: before.pacing_charge.checked_add(u128::from(bytes)).unwrap(),
        next_twcc: before.next_twcc.checked_add(1).unwrap(),
        primary_index: Some(index),
        sender_packets: before.sender_packets.checked_add(1).unwrap(),
        sender_payload_bytes: before
            .sender_payload_bytes
            .checked_add(u64::try_from(PAYLOAD_BYTES).unwrap())
            .unwrap(),
    }
}

fn assert_original(rtc: &RtcConnection, transmit: &Transmit, index: u64) {
    assert_eq!(
        transmit.kind,
        crate::TransmitKind::Original {
            ssrc: sender(rtc).ssrc,
        }
    );
    // On this UDP/GCM path the RTP base header is still in the clear.
    assert_eq!(
        u64::from(u16::from_be_bytes(
            transmit.payload[2..4].try_into().unwrap()
        )),
        index & 0xffff
    );
    assert!(transmit.payload.len() >= PAYLOAD_BYTES + 12 + 16);
}

// Use the next available feedback sequence so the duplicate rejection tests
// the primary identity, not merely the already committed TWCC position.
fn assert_committed_history_identity(
    rtc: &RtcConnection,
    at: Instant,
    index: u64,
    wire_len: usize,
) {
    let (_, next_twcc) = rtc.egress.test_handoff_accounting();
    assert_eq!(
        rtc.commit.history.preflight_commit(TransmitCommitContext {
            at,
            kind: DatagramKind::Rtp,
            wire_len,
            path_epoch: rtc.transport.authenticated_rtp_epoch(),
            rtp: Some(PreparedRtpIdentity {
                ssrc: sender(rtc).ssrc,
                sequence: u16::try_from(index & 0xffff).unwrap(),
                index,
                twcc_sequence: Some(u16::try_from(next_twcc & 0xffff).unwrap()),
                service: RtpService::Original,
            }),
        }),
        Err(HistoryError::InvalidCommit)
    );
}

fn repair_retained(rtc: &RtcConnection, index: u64) -> bool {
    let sequence = u16::try_from(index & 0xffff).unwrap();
    rtc.egress
        .test_retained_repair_pending(sender(rtc).ssrc, sequence)
        .is_some()
}

#[test]
fn transmit_commit_survives_local_loss_and_queue_discard() {
    for defer in [false, true] {
        let (now, mut rtc) = local_send_owner();
        let before = accounting(&rtc);
        rtc.write_rtp(now, MID, packet(FIRST)).unwrap();
        let transmit = match next_output(&mut rtc, now, defer) {
            Output::Transmit(transmit) if !defer => transmit,
            Output::Handoff { id, transmit, .. } if defer => {
                assert!(rtc.handoff_pending(id));
                assert_eq!(accounting(&rtc), before);
                assert!(!repair_retained(&rtc, FIRST));
                assert_eq!(sender(&rtc).queued_packets, 1);
                let prepared = &rtc.handoff.as_ref().unwrap().prepared;
                assert_eq!(prepared.rtp.unwrap().index, FIRST);
                assert_eq!(prepared.wire_len, transmit.payload.len());
                rtc.discard_pending_rtp("audio").unwrap();
                assert!(!rtc.resolve_handoff(id + 1, true), "wrong ID");
                assert!(rtc.handoff_pending(id));
                assert!(matches!(
                    rtc.poll(now),
                    Output::Idle { next_wakeup: Some(at) } if at == now
                ));
                assert_eq!(accounting(&rtc), before);
                assert!(rtc.resolve_handoff(id, true));
                assert!(!rtc.handoff_pending(id));
                assert!(!rtc.resolve_handoff(id, true), "duplicate acceptance");
                assert!(!rtc.resolve_handoff(id, false), "late refusal");
                transmit
            }
            output => panic!("defer={defer}: expected the local original, got {output:?}"),
        };
        assert_original(&rtc, &transmit, FIRST);
        let wire_len = transmit.payload.len();
        let expected = accepted(before, FIRST, wire_len);
        assert_eq!(accounting(&rtc), expected);
        assert_committed_history_identity(&rtc, now, FIRST, wire_len);
        assert!(repair_retained(&rtc, FIRST));

        // The adapter loses the owned transmit locally. Discard a different
        // queued write too, to reach actual queue removal after the commit.
        drop(transmit);
        rtc.write_rtp(now, MID, packet(SECOND)).unwrap();
        assert_eq!(sender(&rtc).queued_packets, 1);
        rtc.discard_pending_rtp(MID).unwrap();
        assert_eq!(sender(&rtc).queued_packets, 0);
        assert_eq!(accounting(&rtc), expected);
        assert_committed_history_identity(&rtc, now, FIRST, wire_len);
        assert!(repair_retained(&rtc, FIRST));
    }
}

#[derive(Clone, Copy, Debug)]
enum Refusal {
    Adapter,
    ScopeDiscard,
    MidDiscard,
    StalePath,
}

#[test]
fn declined_or_cancelled_protection_gets_no_send_credit() {
    let scope = crate::MediaScope::new(NonZeroU128::MIN);
    for refusal in [
        Refusal::Adapter,
        Refusal::ScopeDiscard,
        Refusal::MidDiscard,
        Refusal::StalePath,
    ] {
        let (now, mut rtc) = local_send_owner();
        rtc.write_rtp_bounded(
            now,
            MID,
            None,
            packet(FIRST),
            crate::BoundedRtp {
                max_wire_bytes: usize::MAX,
                max_primary_wire_bytes: None,
                clock: None,
                replace_queued: false,
                scope: Some(scope),
            },
        )
        .unwrap();
        let before = accounting(&rtc);
        let Output::Handoff {
            id,
            scope: offered_scope,
            transmit,
        } = next_output(&mut rtc, now, false)
        else {
            panic!("scoped write must await the adapter");
        };
        assert_eq!(offered_scope, Some(scope));
        assert!(rtc.handoff_pending(id));
        let prepared = &rtc.handoff.as_ref().unwrap().prepared;
        assert_eq!(prepared.rtp.unwrap().index, FIRST);
        assert_eq!(prepared.wire_len, transmit.payload.len());
        let bytes = transmit.payload.as_ptr();
        assert_original(&rtc, &transmit, FIRST);
        assert_eq!(accounting(&rtc), before);

        match refusal {
            Refusal::Adapter => assert!(rtc.resolve_handoff(id, false)),
            Refusal::ScopeDiscard => rtc.discard_pending_rtp_scope(scope).unwrap(),
            Refusal::MidDiscard => rtc.discard_pending_rtp(MID).unwrap(),
            Refusal::StalePath => {
                rtc.transport.reselect_path_for_test().unwrap();
                assert!(!rtc.handoff_pending(id));
                assert!(rtc.resolve_handoff(id, true), "consumed, but not committed");
            }
        }
        assert!(
            !rtc.resolve_handoff(id, true),
            "late acceptance: {refusal:?}"
        );
        assert!(!rtc.handoff_pending(id));
        assert_eq!(sender(&rtc).queued_packets, 0);
        assert_eq!(accounting(&rtc), before);
        assert!(!repair_retained(&rtc, FIRST));
        assert_eq!(transmit.payload.as_ptr(), bytes);
        assert_original(&rtc, &transmit, FIRST);
        drop(transmit);

        // Protection used the first index; it is never assigned to new bytes.
        // The next extended index wraps on the wire and is the only send credit.
        rtc.write_rtp(now, MID, packet(SECOND)).unwrap();
        let Output::Transmit(next) = next_output(&mut rtc, now, false) else {
            panic!("next unscoped write must progress after {refusal:?}");
        };
        assert_original(&rtc, &next, SECOND);
        assert_eq!(
            accounting(&rtc),
            accepted(before, SECOND, next.payload.len())
        );
        assert!(repair_retained(&rtc, SECOND));
        assert!(!repair_retained(&rtc, FIRST));
    }
}

#[test]
fn submitted_primary_keeps_its_disposition_through_scope_retirement() {
    let scope = crate::MediaScope::new(NonZeroU128::MIN);
    for written in [false, true] {
        let (now, mut rtc) = send_owner(2 * PAYLOAD_BYTES);
        let before = accounting(&rtc);
        for sequence in [FIRST, SECOND] {
            rtc.write_rtp_bounded(
                now,
                MID,
                None,
                packet(sequence),
                crate::BoundedRtp {
                    max_wire_bytes: usize::MAX,
                    max_primary_wire_bytes: None,
                    clock: None,
                    replace_queued: false,
                    scope: Some(scope),
                },
            )
            .unwrap();
        }
        let Output::Handoff { id, transmit, .. } = next_output(&mut rtc, now, false) else {
            panic!("expected primary handoff")
        };
        assert!(rtc.submit_handoff(id));
        assert!(!rtc.submit_handoff(id));
        rtc.discard_pending_rtp_scope(scope).unwrap();
        rtc.retire_rtp_scope(scope).unwrap();
        assert_eq!(sender(&rtc).queued_packets, 1);
        assert_eq!(accounting(&rtc), before);
        assert!(rtc.resolve_handoff(id, written));
        assert!(!rtc.resolve_handoff(id, !written));
        assert_eq!(sender(&rtc).queued_packets, 0);
        assert_eq!(repair_retained(&rtc, FIRST), written);
        if written {
            assert_eq!(
                accounting(&rtc),
                accepted(before, FIRST, transmit.payload.len())
            );
            assert_committed_history_identity(&rtc, now, FIRST, transmit.payload.len());

            // A submitted primary still gets send credit, but a replacement
            // on this SSRC cannot revive its retired repair authorization.
            let at = now + std::time::Duration::from_millis(20);
            rtc.write_rtp(at, MID, packet(SECOND)).unwrap();
            let Output::Transmit(next) = next_output(&mut rtc, at, false) else {
                panic!("replacement did not resume after retirement");
            };
            assert_original(&rtc, &next, SECOND);
            let ssrc = sender(&rtc).ssrc;
            rtc.egress.request_repair(at, ssrc, u16::MAX);
            rtc.egress.request_repair(at, ssrc, 0);
            assert_eq!(
                rtc.egress.test_retained_repair_pending(ssrc, u16::MAX),
                Some(false)
            );
            assert_eq!(rtc.egress.test_retained_repair_pending(ssrc, 0), Some(true));
        } else {
            assert_eq!(accounting(&rtc), before);
        }
    }
}

#[test]
fn pending_handoff_holds_media_charge_until_abort() {
    let (now, mut rtc) = local_send_owner();
    let before = accounting(&rtc);
    rtc.write_rtp(now, MID, packet(FIRST)).unwrap();
    let admitted_runtime = rtc.egress.test_runtime_bytes();
    let Output::Handoff { id, transmit, .. } = next_output(&mut rtc, now, true) else {
        panic!("expected an unresolved local media handoff");
    };
    assert_original(&rtc, &transmit, FIRST);
    assert!(rtc.handoff_pending(id));
    assert_eq!(sender(&rtc).queued_payload_bytes, PAYLOAD_BYTES);
    assert_eq!(rtc.egress.test_runtime_bytes(), admitted_runtime);
    assert_eq!(accounting(&rtc), before);

    let input = packet(SECOND);
    let payload = input.payload.as_ptr();
    let rejected = rtc.write_rtp(now, MID, input).unwrap_err();
    assert_eq!(rejected.reason, WriteError::WouldBlock);
    assert_eq!(rejected.packet.sequence, SECOND);
    assert_eq!(rejected.packet.payload.as_ptr(), payload);
    assert_eq!(rtc.egress.test_runtime_bytes(), admitted_runtime);

    rtc.abort();
    assert!(!rtc.handoff_pending(id));
    assert!(!rtc.resolve_handoff(id, true));
    assert_eq!(sender(&rtc).queued_payload_bytes, 0);
    assert!(rtc.egress.test_runtime_bytes() < admitted_runtime);
    assert_eq!(accounting(&rtc), before);
    assert!(!repair_retained(&rtc, FIRST));
    // The adapter already owns the returned transmit, even when the owner aborts.
    assert_original(&rtc, &transmit, FIRST);
    let closed = rtc.write_rtp(now, MID, rejected.packet).unwrap_err();
    assert_eq!(closed.reason, WriteError::Closed);
    assert_eq!(closed.packet.payload.as_ptr(), payload);

    assert!(matches!(
        rtc.poll(now),
        Output::Closed(CloseReason::Aborted)
    ));
    rtc.abort();
    assert!(matches!(rtc.poll(now), Output::Idle { next_wakeup: None }));
}

#[test]
fn backpressure_preserves_both_caller_write_and_queued_index() {
    let (now, mut rtc) = local_send_owner();
    let before = accounting(&rtc);
    rtc.write_rtp(now, MID, packet(FIRST)).unwrap();
    let input = packet(SECOND);
    let pointer = input.payload.as_ptr();
    let rejected = rtc.write_rtp(now, MID, input).unwrap_err();
    assert_eq!(rejected.reason, WriteError::WouldBlock);
    assert_eq!(rejected.packet.sequence, SECOND);
    assert_eq!(rejected.packet.payload.as_ptr(), pointer);
    assert_eq!(sender(&rtc).queued_packets, 1);
    assert_eq!(accounting(&rtc), before);

    let limit = rtc.transport.replace_empty_output_limit_for_test(0);
    let history_bytes = rtc.commit.history.assert_storage();
    assert!(matches!(
        next_output(&mut rtc, now, true),
        Output::Idle { .. }
    ));
    assert!(rtc.handoff.is_none());
    assert!(rtc.transport.poll_prepared().is_none());
    assert_eq!(rtc.commit.history.assert_storage(), history_bytes);
    assert_eq!(sender(&rtc).queued_packets, 1);
    assert_eq!(accounting(&rtc), before);

    rtc.transport.replace_empty_output_limit_for_test(limit);
    let Output::Transmit(transmit) = next_output(&mut rtc, now, false) else {
        panic!("capacity recovery must send the original queued write");
    };
    assert_original(&rtc, &transmit, FIRST);
    let first = accepted(before, FIRST, transmit.payload.len());
    assert_eq!(accounting(&rtc), first);
    rtc.write_rtp(now, MID, rejected.packet).unwrap();
    let later = now + std::time::Duration::from_millis(100);
    let Output::Transmit(next) = next_output(&mut rtc, later, false) else {
        panic!("the caller's returned write must be retryable");
    };
    assert_original(&rtc, &next, SECOND);
    assert_eq!(
        accounting(&rtc),
        accepted(first, SECOND, next.payload.len())
    );
}
