use super::super::assembly::Assembly;
use super::*;
use crate::fabric::{Extension, ExtensionKind, Header, OwnedPacket};
const KEY: &[u8] = &[
    0x10, 0x70, 0, 0, 0x9d, 1, 0x2a, 0x80, 2, 0x68, 1, 0, 0, 0, 8,
];
const TOO_WIDE: &[u8] = &[
    0x10, 0x70, 0, 0, 0x9d, 1, 0x2a, 0x81, 2, 0x68, 1, 0, 0, 0, 8,
];
const INTER: &[u8] = &[0x10, 0x71, 0, 0, 0, 0, 0, 8];

fn output() -> Output {
    Output::new(
        Codec::Vp8 {
            width: 640,
            height: 360,
        },
        8,
        Usage {
            packets: 16,
            bytes: 1024,
        },
        Duration::from_secs(2),
        None,
    )
    .unwrap()
}

fn packet(c: Candidate, payload: &'static [u8], start: bool) -> OwnedPacket {
    let mut bytes = [0; 7];
    let len = c.picture.encode(start, true, &mut bytes).unwrap();
    OwnedPacket::new(
        Header {
            profile: output().codec.profile(),
            position: c.first,
            timestamp: u32::try_from(c.sample).unwrap(),
            marker: true,
        },
        &[Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &bytes[..len],
        }],
        Bytes::from_static(payload),
    )
    .unwrap()
    .with_target_count(3)
    .unwrap()
}

fn single(c: Candidate, payload: &'static [u8]) -> Complete {
    let packet = packet(c, payload, true);
    Assembly::new(
        output().codec,
        [Usage {
            packets: 1,
            bytes: 100,
        }; 3],
    )
    .push(c.expires - Duration::from_nanos(1), &packet, c.expires)
    .unwrap()
    .unwrap()
}

impl Output {
    fn offer<const N: usize>(
        &mut self,
        now: Instant,
        ready: [Candidate; N],
        reserve: impl FnOnce(Candidate) -> bool,
    ) -> Option<Candidate> {
        let complete = ready.map(|meta| {
            single(
                meta,
                if meta.picture.distance.is_none() {
                    KEY
                } else {
                    INTER
                },
            )
        });
        for unit in complete {
            self.push(now, unit).unwrap();
        }
        self.prepare(now, 16, |dd| {
            assert!(dd.is_none());
            PacketBudget::new(100)
        })?
        .commit(now, |meta, _| reserve(meta))
    }
}

fn au(slot: u8, n: u32, number: u16, distance: Option<u16>, expires: Instant) -> Candidate {
    Candidate {
        picture: Picture {
            slot,
            number,
            distance,
        },
        first: n.into(),
        sample: i64::from(n),
        expires,
    }
}

#[test]
fn client_dd_is_one_contiguous_target_across_filtered_positions_wrap_and_splice() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = output();
    out.next_client_frame = Some(u16::MAX);
    let mut reader = crate::media::descriptor::Reader::new();
    for (i, (unit, payload, budget)) in [
        (au(2, 10, 7, None, end), KEY, 6),
        (au(2, 24, 12, Some(5), end), INTER, 100),
        (au(0, 30, 14, None, end), KEY, 8),
    ]
    .into_iter()
    .enumerate()
    {
        out.request(now, Some(unit.picture.slot), true, end)
            .unwrap();
        out.push(now, single(unit, payload)).unwrap();
        assert!(out.prepare(now, 3, |_| None).is_none());
        let mut refused = Vec::new();
        for accept in [false, true] {
            let mut measured = 0;
            let proposal = out
                .prepare(now, 3, |dd| {
                    measured = dd.unwrap().len();
                    PacketBudget::new(budget)
                })
                .unwrap();
            let result = proposal.commit(now, |chosen, packets| {
                assert_eq!(chosen, unit);
                assert_eq!(packets.len(), [3, 1, 2][i]);
                assert_eq!(packets[0].descriptor.as_ref().unwrap().len(), measured);
                if !accept {
                    refused = packets;
                    return false;
                }
                assert_eq!(packets, refused);
                for (n, packet) in packets.iter().enumerate() {
                    let dd = reader.read(packet.descriptor.as_ref().unwrap()).unwrap();
                    assert_eq!(dd.frame_number, [u16::MAX, 0, 1][i]);
                    assert_eq!(dd.attached_structure.is_some(), i != 1 && n == 0);
                    assert_eq!(reader.active_decode_targets(), 1);
                    assert_eq!(dd.frame_dependencies.dtis.len(), 1);
                    assert_eq!(
                        dd.frame_dependencies.frame_diffs.as_slice(),
                        if i == 1 { &[1][..] } else { &[] }
                    );
                    assert_eq!(dd.start_of_frame, n == 0);
                    assert_eq!(dd.end_of_frame, n + 1 == packets.len());
                    assert_eq!(dd.end_of_frame, packet.marker);
                }
                true
            });
            assert_eq!(result, accept.then_some(unit));
        }
    }
}

#[test]
fn handoff_consumes_one_dd_frame_only_after_protection_and_fences_stale_receipts() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    for (handoff, next) in [
        (Handoff::Cancelled, u16::MAX),
        (Handoff::Refused, 0),
        (Handoff::Partial { accepted: 1 }, 0),
        (Handoff::Complete, 0),
    ] {
        let mut out = output();
        out.next_client_frame = Some(u16::MAX);
        out.request(now, None, false, end).unwrap();
        let first = au(0, 1, 0, None, end);
        let delta = au(0, 2, 1, Some(1), end);
        out.push(now, single(first, KEY)).unwrap();
        out.prepare(now, 3, |_| PacketBudget::new(6))
            .unwrap()
            .enqueue(now, |_, packets| packets.len() == 3)
            .unwrap();
        out.push(now, single(delta, INTER)).unwrap();
        assert!(!out.settle(now, delta.first, Handoff::Complete, end));
        assert!(out.prepare(now, 3, |_| PacketBudget::new(100)).is_none());
        assert!(out.settle(now, first.first, handoff, end));
        assert!(!out.settle(now, first.first, Handoff::Refused, end));
        assert_eq!(out.next_client_frame, Some(next));
        let expected = if handoff == Handoff::Complete {
            delta
        } else {
            assert!(out.prepare(now, 3, |_| PacketBudget::new(100)).is_none());
            let entry = au(0, 3, 2, None, end);
            out.push(now, single(entry, KEY)).unwrap();
            entry
        };
        let proposal = out.prepare(now, 3, |_| PacketBudget::new(100)).unwrap();
        assert_eq!(proposal.commit(now, |_, _| true), Some(expected));
    }
}

#[test]
fn a_staged_splice_expires_at_the_earlier_deadline_without_consuming_a_frame() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    let later = now + Duration::from_secs(1);
    for (acquisition, media) in [(due, later), (later, due)] {
        let mut out = output();
        out.next_client_frame = Some(17);
        out.request(now, None, false, acquisition).unwrap();
        out.push(now, single(au(0, 0, 0, None, media), KEY))
            .unwrap();
        let staged = out.prepare(now, 3, |_| PacketBudget::new(6)).unwrap();
        assert!(
            staged
                .commit(due, |_, _| panic!("late reservation"))
                .is_none()
        );
        assert_eq!(out.next_client_frame, Some(17));
        assert_eq!(out.expire(due), (acquisition == due).then_some(0));
    }
}

#[test]
fn client_packet_limit_does_not_let_an_oversized_splice_block_the_incumbent() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, end).unwrap();
    out.offer(now, [au(0, 0, 0, None, end)], |_| true).unwrap();
    out.request(now, Some(2), true, end).unwrap();
    let active = au(0, 1, 1, Some(1), end);
    let desired = Candidate {
        sample: active.sample,
        ..au(2, 2, 2, None, end)
    };
    out.push(now, single(active, INTER)).unwrap();
    out.push(now, single(desired, KEY)).unwrap();
    let proposal = out.prepare(now, 2, |_| PacketBudget::new(6)).unwrap();
    assert_eq!(
        proposal.commit(now, |_, packets| packets.len() == 2),
        Some(active)
    );
    assert_eq!(out.demand(), 5);
    assert!(out.ready.is_empty());
}

#[test]
fn oversized_entries_cannot_exhaust_a_pending_slot_before_a_fitting_splice() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = Output::new(
        output().codec,
        1,
        Usage {
            packets: 1,
            bytes: 100,
        },
        Duration::from_secs(2),
        Some(7),
    )
    .unwrap();
    out.request(now, Some(2), false, end).unwrap();
    // Seven VP8 bytes per packet. One extra byte needs a third client packet.
    const LARGE: &[u8] = &[
        0x10, 0x70, 0, 0, 0x9d, 1, 0x2a, 0x80, 2, 0x68, 1, 0, 0, 0, 8, 9,
    ];
    for n in 0..16_u16 {
        let entry = au(2, n.into(), n, None, end);
        out.push(now, single(entry, LARGE)).unwrap();
        assert!(out.prepare(now, 2, |_| PacketBudget::new(8)).is_none());
    }
    assert_eq!(out.demand(), 4);
    assert_eq!(out.deadline(), Some(end));
    assert_eq!(out.next_client_frame, Some(7));

    let fitting = au(2, 16, 16, None, end);
    out.push(now, single(fitting, KEY)).unwrap();
    for accepted in [false, true] {
        let proposal = out.prepare(now, 2, |_| PacketBudget::new(8)).unwrap();
        assert_eq!(
            proposal.commit(now, |_, packets| {
                assert_eq!(packets.len(), 2);
                accepted
            }),
            accepted.then_some(fitting)
        );
    }
    assert_eq!(out.next_client_frame, Some(8));
    assert_eq!(out.deadline(), None);
}

#[test]
fn switching_commits_only_after_reservation_and_prefers_the_new_sample() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut a = output();
    let mut b = output();
    a.request(now, Some(2), false, end).unwrap();
    b.request(now, None, false, end).unwrap();
    assert_eq!((a.demand(), b.demand(), a.demand() | b.demand()), (4, 1, 5));
    let first = au(2, 10, 7, None, end);
    assert_eq!(a.offer(now, [first], |_| true), Some(first));
    a.request(now, Some(1), true, end).unwrap();
    assert_eq!(a.demand(), 6);
    a.request(now, Some(0), true, end).unwrap();
    let old = au(2, 15, 10, Some(3), end);
    let next = Candidate {
        sample: old.sample,
        ..au(0, 14, 9, None, end)
    };
    assert_eq!(
        a.push(now, single(au(1, 11, 8, None, end), KEY)),
        Err(DropReason::Invalid)
    );
    assert_eq!(
        a.push(now, single(au(0, 13, 9, None, now), KEY)),
        Err(DropReason::Expired)
    );
    assert!(
        a.offer(now, [au(0, 12, 9, Some(1), end)], |_| true)
            .is_none()
    );
    assert!(
        a.offer(now, [old, next], |chosen| {
            assert_eq!(chosen, next);
            false
        })
        .is_none()
    );
    assert_eq!(a.demand(), 5);
    assert_eq!(a.offer(now, [], |_| true), Some(next));
    assert_eq!(a.demand(), 1);
    for stale in [old, next] {
        assert_eq!(a.push(now, single(stale, KEY)), Err(DropReason::Invalid));
    }
    a.suspend();
    assert_eq!(a.demand() | b.demand(), 1);
    a.request(now, Some(0), true, end).unwrap();
    assert!(
        a.offer(now, [au(0, 16, 10, Some(1), end)], |_| true)
            .is_none()
    );
}

#[test]
fn a_malformed_or_incompatible_desired_entry_cannot_starve_the_active_slot() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, end).unwrap();
    out.offer(now, [au(0, 0, 0, None, end)], |_| true).unwrap();
    out.request(now, Some(1), true, end).unwrap();
    let bad = single(au(1, 1, 1, None, end), INTER);
    let incompatible = single(au(1, 2, 2, None, end), TOO_WIDE);
    let good = single(au(0, 3, 3, Some(3), end), INTER);
    let budget = PacketBudget::new(5).unwrap();
    let expected = good.metadata();
    for unit in [bad, incompatible, good] {
        out.push(now, unit).unwrap();
    }
    assert_eq!(
        out.prepare(now, 2, |_| Some(budget))
            .unwrap()
            .commit(now, |_, packets| {
                assert_eq!(packets.len(), 2);
                packets
                    .iter()
                    .all(|p| p.payload.len() <= budget.payload_bytes() && p.descriptor.is_none())
            })
            .map(Candidate::wire),
        Some(expected)
    );
    assert_eq!(out.demand(), 3);
    assert!(out.ready.is_empty());
}

#[test]
fn a_rejected_switch_cannot_move_a_backward_entry_into_the_next_rtp_cycle() {
    check_rejected_switch_clock((1 << 31) - 1, true);
}

#[test]
fn a_stale_desired_entry_cannot_move_the_incumbent_back_one_rtp_cycle() {
    check_rejected_switch_clock((1 << 31) + 1, false);
}

fn check_rejected_switch_clock(offset: u32, offer_older: bool) {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = output();
    let mut assembly = Assembly::new(out.codec, [out.capacity; 3]);
    let mut unit = |slot, n, distance, timestamp, payload| {
        let meta = au(slot, n, u16::try_from(n).unwrap(), distance, end);
        let image = packet(meta, payload, true).with_admitted_media_timestamp(timestamp);
        assembly.push(now, &image, end).unwrap().unwrap()
    };
    let first = u32::MAX - 89;
    out.request(now, None, false, end).unwrap();
    out.push(now, unit(0, 0, None, first, KEY)).unwrap();
    assert_eq!(
        out.offer(now, [], |_| true).unwrap().sample,
        i64::from(first)
    );
    out.request(now, Some(1), true, end).unwrap();
    let bad = unit(1, 1, None, first.wrapping_add(offset), TOO_WIDE);
    if offer_older {
        out.push(now, bad).unwrap();
        assert!(out.offer(now, [], |_| true).is_none());
        let older = unit(1, 2, None, first - 2, KEY);
        let accepted = out.push(now, older);
        assert_eq!(out.offer(now, [], |_| true), None);
        assert_eq!(accepted, Err(DropReason::Invalid));
    } else {
        assert_eq!(out.push(now, bad), Err(DropReason::Invalid));
    }
    assert_eq!(out.demand(), 3);
    // The active slot advances 180 ticks across wrap, independently of
    // both the rejected rank and the publication frame-number gap.
    out.push(now, unit(0, 3, Some(3), 90, INTER)).unwrap();
    let active = out.offer(now, [], |_| true).unwrap();
    assert_eq!((active.picture.slot, active.sample), (0, (1 << 32) + 90));
}

#[test]
fn cold_and_playing_outputs_unwrap_the_same_au_against_their_own_commitments() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut playing = output();
    let mut cold = output();
    for receiver in [&mut playing, &mut cold] {
        receiver.request(now, None, false, end).unwrap();
    }
    let entry = |n, timestamp| {
        single(
            Candidate {
                sample: i64::from(timestamp),
                ..au(0, n, u16::try_from(n).unwrap(), None, end)
            },
            KEY,
        )
    };
    let post_wrap = entry(2, 1);
    // Both the later entry and its predecessor arrive before the
    // pre-wrap entry. A refused reservation cannot establish the cycle.
    playing.push(now, post_wrap.clone()).unwrap();
    assert!(playing.offer(now, [], |_| false).is_none());
    let delta = Candidate {
        sample: 0,
        ..au(0, 1, 1, Some(1), end)
    };
    playing.push(now, single(delta, INTER)).unwrap();
    playing.push(now, entry(0, u32::MAX)).unwrap();
    cold.push(now, post_wrap).unwrap();
    assert_eq!(cold.offer(now, [], |_| true).unwrap().sample, 1);
    for expected in [i64::from(u32::MAX), 1 << 32, (1 << 32) + 1] {
        assert_eq!(playing.offer(now, [], |_| true).unwrap().sample, expected);
    }
}

#[test]
fn half_cycle_ambiguity_requires_a_fresh_entry_only_on_the_affected_output() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, end).unwrap();
    out.offer(now, [au(0, 0, 0, None, end)], |_| true).unwrap();
    out.request(now, Some(1), true, end).unwrap();
    let ambiguous = |slot, n| {
        single(
            Candidate {
                sample: 1 << 31,
                ..au(slot, n, u16::try_from(n).unwrap(), None, end)
            },
            KEY,
        )
    };
    assert_eq!(out.push(now, ambiguous(1, 1)), Err(DropReason::Invalid));
    assert_eq!(out.recover_by, None);
    assert_eq!(out.push(now, ambiguous(0, 2)), Err(DropReason::Invalid));
    assert!(out.recover_by.is_some());
    assert!(
        out.offer(now, [au(0, 3, 3, Some(3), end)], |_| true)
            .is_none()
    );
    let replacement = au(1, 4, 4, None, end);
    assert_eq!(out.offer(now, [replacement], |_| true), Some(replacement));
}

#[test]
fn repeated_join_cannot_move_the_service_horizon() {
    let now = Instant::now();
    let end = now + Duration::from_secs(20);
    let mut out = output();
    out.request(now, None, false, end).unwrap();
    out.request(now + Duration::from_secs(3), None, false, end)
        .unwrap();
    let due = now + Duration::from_secs(5);
    assert_eq!(out.deadline(), Some(due));
    assert_eq!(out.expire(due), Some(0));
    assert_eq!(out.demand(), 0);
}

#[test]
fn filtered_gaps_are_not_missing_predecessors_and_wrap_cannot_alias() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, end).unwrap();
    let entry = au(0, 0, 65534, None, end);
    out.offer(now, [entry], |_| true).unwrap();
    assert!(
        out.offer(now, [au(0, 65539, 1, Some(3), end)], |_| true)
            .is_none()
    );
    let late = au(0, 3, 1, Some(3), end);
    let successor = au(0, 5, 2, Some(1), end);
    assert!(out.offer(now, [successor], |_| true).is_none());
    assert_eq!(out.offer(now, [late], |_| true), Some(late));
    assert_eq!(out.offer(now, [], |_| true), Some(successor));
    out.lose_continuity(now, late.first, end);
    assert_eq!(out.deadline(), None);
    assert_eq!(out.push(now, single(late, INTER)), Err(DropReason::Invalid));
}

#[test]
fn an_expired_orphan_interrupts_only_a_still_active_predecessor() {
    let now = Instant::now();
    let due = now + Duration::from_millis(30);
    let later = due + Duration::from_millis(20);
    let end = now + Duration::from_secs(4);
    let mut out = output();
    let mut assembly = Assembly::new(out.codec, [out.capacity; 3]);
    out.request(now, None, false, end).unwrap();
    out.offer(now, [au(0, 4, 2, None, end)], |_| true).unwrap();

    // An older tail and a different slot expire before the current tail.
    for meta in [
        au(0, 2, 1, Some(1), due),
        au(2, 7, 3, None, due),
        au(0, 10, 4, Some(2), later),
    ] {
        let tail = packet(meta, &[0, 7, 8], false);
        assert!(assembly.push(now, &tail, meta.expires).unwrap().is_none());
    }
    out.expire_assembly(due, &mut assembly);
    assert_eq!(out.deadline(), None);
    assert_eq!(assembly.deadline(), Some(later));
    let wake = later + Duration::from_millis(50);
    out.expire_assembly(wake, &mut assembly);
    assert_eq!(assembly.deadline(), None);
    let retry = later + Duration::from_secs(2);
    assert_eq!(out.deadline(), Some(retry));
    assert_eq!(out.expire(retry), Some(0));
    assert_eq!(out.demand(), 0);
}

#[test]
fn expiry_closes_only_the_affected_chain_and_a_later_entry_supersedes_it() {
    let now = Instant::now();
    let due = now + Duration::from_millis(30);
    let end = now + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, end).unwrap();
    out.offer(now, [au(0, 0, 0, None, end)], |_| true).unwrap();
    let blocked = au(0, 2, 2, Some(1), due);
    let successor = au(0, 3, 3, Some(1), end);
    assert!(out.offer(now, [blocked, successor], |_| panic!()).is_none());
    assert_eq!(
        out.push(
            now,
            single(
                Candidate {
                    expires: end,
                    ..blocked
                },
                INTER
            )
        ),
        Err(DropReason::Conflict)
    );
    assert_eq!(out.deadline(), Some(due));
    // The later orphan and the earlier blocked AU are collected in one turn.
    let delayed_poll = due + Duration::from_millis(10);
    let mut assembly = Assembly::new(out.codec, [out.capacity; 3]);
    let orphan = packet(au(0, 5, 4, Some(1), delayed_poll), &[0, 7], false);
    assert!(assembly.push(now, &orphan, delayed_poll).unwrap().is_none());
    out.expire_assembly(delayed_poll, &mut assembly);
    assert_eq!(out.expire(delayed_poll), None);
    assert_eq!(out.deadline(), Some(due + Duration::from_secs(2)));
    assert!(out.ready.is_empty());
    assert_eq!(out.demand(), 1);
    assert!(
        out.offer(delayed_poll, [au(0, 1, 1, Some(1), end)], |_| panic!())
            .is_none()
    );
    let fresh = au(0, 6, 5, None, end);
    assert_eq!(out.offer(delayed_poll, [fresh], |_| true), Some(fresh));
    assert_eq!(out.deadline(), None);
    let late = au(0, 8, 7, Some(1), end);
    let newer = au(0, 9, 8, None, end);
    assert_eq!(
        out.offer(delayed_poll, [late, newer], |_| true),
        Some(newer)
    );
    assert!(out.ready.is_empty());
}

#[test]
fn rejected_active_picture_starts_recovery_without_extending_a_switch() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    for (distance, payload, budget) in [
        (Some(1), KEY, 100), // contradicts continuation metadata
        (None, TOO_WIDE, 100),
        (None, KEY, 5),
        (Some(1), INTER, 5),
    ] {
        for switching in [false, true] {
            let mut out = output();
            out.request(now, None, false, end).unwrap();
            out.offer(now, [au(0, 0, 0, None, end)], |_| true).unwrap();
            if switching {
                out.request(now, Some(2), true, end).unwrap();
            }
            out.push(now, single(au(0, 1, 1, distance, end), payload))
                .unwrap();
            if switching {
                // The queued successor cannot use the rejected AU.
                out.push(now, single(au(0, 2, 2, Some(1), end), INTER))
                    .unwrap();
            }
            assert!(out.prepare(now, 1, |_| PacketBudget::new(budget)).is_none());
            assert!(out.ready.is_empty());
            let due = if switching {
                end
            } else {
                now + Duration::from_secs(2)
            };
            assert_eq!(out.deadline(), Some(due));
            assert_eq!(out.demand(), if switching { 5 } else { 1 });
            let later = now + Duration::from_millis(100);
            out.push(later, single(au(0, 3, 3, None, end), TOO_WIDE))
                .unwrap();
            assert!(out.prepare(later, 1, |_| PacketBudget::new(100)).is_none());
            assert_eq!(out.deadline(), Some(due));
            assert_eq!(out.expire(due), Some(if switching { 2 } else { 0 }));
            assert_eq!(out.demand(), 0);
            assert_eq!(out.expire(due), None);
        }
    }
}

#[test]
fn a_configuration_change_interrupts_only_the_incompatible_receiver() {
    let now = Instant::now();
    let end = now + Duration::from_secs(4);
    let mut narrow = output();
    let mut wide = output();
    wide.codec = Codec::Vp8 {
        width: 1280,
        height: 720,
    };
    let resized = au(0, 1, 1, None, end);
    let dependent = au(0, 2, 2, Some(1), end);
    let fresh = au(0, 3, 3, None, end);
    for out in [&mut narrow, &mut wide] {
        out.request(now, None, false, end).unwrap();
        out.offer(now, [au(0, 0, 0, None, end)], |_| true).unwrap();
        out.push(now, single(resized, TOO_WIDE)).unwrap();
        out.push(now, single(dependent, INTER)).unwrap();
    }
    assert_eq!(wide.offer(now, [], |_| true), Some(resized));
    assert_eq!(wide.offer(now, [], |_| true), Some(dependent));
    assert_eq!(wide.deadline(), None);

    // Refusal of the next fitting entry cannot undo the earlier loss.
    assert!(
        narrow
            .offer(now, [fresh], |unit| {
                assert_eq!(unit, fresh);
                false
            })
            .is_none()
    );
    assert_eq!(narrow.deadline(), Some(now + Duration::from_secs(2)));
    assert_eq!(narrow.offer(now, [], |_| true), Some(fresh));
    assert_eq!(narrow.deadline(), None);
    let next = au(0, 4, 4, Some(1), end);
    assert_eq!(narrow.offer(now, [next], |_| true), Some(next));
}

#[test]
fn a_fresh_entry_can_commit_while_its_slot_is_full_of_orphans() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    let later = due + Duration::from_millis(20);
    let mut out = output();
    out.request(now, None, false, later).unwrap();
    let mut assembly = Assembly::new(
        out.codec,
        [Usage {
            packets: 1,
            bytes: KEY.len(),
        }; 3],
    );
    let tail = packet(au(0, 1, 0, None, due), &[0, 8], false);
    assert!(assembly.push(now, &tail, due).unwrap().is_none());
    let entry = au(0, 2, 1, None, later);
    let fresh = packet(entry, KEY, true);
    let unit = assembly.push(now, &fresh, later).unwrap().unwrap();
    out.push(now, unit).unwrap();
    assert_eq!(out.offer(now, [], |_| false), None);
    assert_eq!(assembly.deadline(), Some(due));
    let committed = out.offer(now, [], |_| true).unwrap();
    assert_eq!(committed, entry);
    assembly.committed(committed);
    assert_eq!(assembly.deadline(), None);
}

#[test]
fn a_full_waiting_chain_makes_room_for_its_predecessor_or_a_fresh_entry() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    for (max_units, packets, bytes) in [(2, 4, 100), (2, 2, 100), (4, 4, 2 * INTER.len())] {
        let mut out = Output::new(
            output().codec,
            max_units,
            Usage { packets, bytes },
            Duration::from_secs(2),
            None,
        )
        .unwrap();
        out.request(now, None, false, end).unwrap();
        let initial = au(0, 0, 0, None, end);
        assert_eq!(out.offer(now, [initial], |_| true), Some(initial));
        out.request(now, Some(1), true, end).unwrap();
        let desired = au(1, 10, 10, None, end);
        out.push(now, single(desired, KEY)).unwrap();

        let blocked = au(0, 2, 2, Some(1), end);
        let later = au(0, 3, 3, Some(1), end);
        out.push(now, single(blocked, INTER)).unwrap();
        out.push(now, single(later, INTER)).unwrap();
        let repaired = au(0, 1, 1, Some(1), end);
        assert_eq!(out.offer(now, [repaired], |_| true), Some(repaired));
        assert_eq!(out.offer(now, [], |_| true), Some(blocked));

        // The dropped tail leaves this chain blocked. A fresh entry need
        // not wait for expiry; the other slot has its own reservation.
        for n in [4, 5] {
            out.push(
                now,
                single(au(0, n, n.try_into().unwrap(), Some(1), end), INTER),
            )
            .unwrap();
        }
        let entry = au(0, 6, 6, None, end);
        assert_eq!(out.offer(now, [entry], |_| true), Some(entry));
        assert_eq!(out.offer(now, [], |_| true), Some(desired));
        assert_eq!(out.deadline(), None);
    }
}

#[test]
fn pending_limits_and_cancellation_do_not_consume_the_incumbents_space() {
    let now = Instant::now();
    let due = now + Duration::from_millis(20);
    let end = now + Duration::from_secs(1);
    for (units, bytes) in [(1, 100), (2, KEY.len())] {
        let mut out = Output::new(
            output().codec,
            units,
            Usage { packets: 2, bytes },
            Duration::from_secs(2),
            None,
        )
        .unwrap();
        out.request(now, None, false, end).unwrap();
        out.offer(now, [au(0, 1, 1, None, end)], |_| true).unwrap();
        out.request(now, Some(1), true, end).unwrap();
        let pending = au(1, 3, 3, None, due);
        out.push(now, single(pending, KEY)).unwrap();
        assert_eq!(
            out.push(now, single(au(1, 4, 4, None, end), KEY)),
            Err(DropReason::Capacity)
        );
        let next = au(0, 2, 2, Some(1), end);
        out.push(now, single(next, INTER)).unwrap();
        assert_eq!(out.ready.len(), 2);
        assert_eq!(out.expire(due), None);
        assert_eq!(out.offer(due, [], |_| true), Some(next));
        out.push(due, single(au(1, 5, 5, None, end), KEY)).unwrap();
        out.request(due, Some(2), true, end).unwrap();
        assert!(out.ready.is_empty());
        assert_eq!(out.demand(), 5);
        out.push(due, single(au(2, 6, 6, None, end), KEY)).unwrap();
        out.suspend();
        assert_eq!(out.deadline(), None);
        assert!(out.ready.is_empty());
    }
}

#[test]
fn cancelling_a_switch_does_not_restart_recovery_of_the_interrupted_slot() {
    let now = Instant::now();
    let due = now + Duration::from_secs(2);
    let later = due + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, due).unwrap();
    let entry = au(0, 1, 0, None, due);
    out.offer(now, [entry], |_| true).unwrap();
    out.request(now, Some(2), true, due).unwrap();
    out.lose_continuity(now, entry.first, due);
    let cancel = now + Duration::from_secs(1);
    out.lose_continuity(cancel, entry.first, later);
    out.request(cancel, None, false, later).unwrap();
    assert_eq!(out.demand(), 1);
    assert_eq!(out.deadline(), Some(due));
    assert_eq!(out.expire(due), Some(0));
    assert_eq!(out.expire(due), None);
    assert_eq!(out.demand(), 0);
}

#[test]
fn retargeting_a_switch_cannot_commit_an_expired_recovery_or_cancel_the_new_target() {
    let now = Instant::now();
    let due = now + Duration::from_secs(2);
    let later = due + Duration::from_secs(1);
    let mut out = output();
    out.request(now, None, false, due).unwrap();
    let entry = au(0, 1, 0, None, due);
    out.offer(now, [entry], |_| true).unwrap();
    out.request(now, Some(2), true, due).unwrap();
    out.lose_continuity(now, entry.first, due);
    let change = now + Duration::from_secs(1);
    out.request(change, Some(1), true, later).unwrap();
    assert_eq!(out.demand(), 3);
    out.push(change, single(au(0, 2, 1, None, later), KEY))
        .unwrap();
    let proposal = out.prepare(change, 1, |_| PacketBudget::new(100)).unwrap();
    assert!(
        proposal
            .commit(due, |_, _| panic!("late recovery"))
            .is_none()
    );
    assert_eq!(out.deadline(), Some(due));
    assert_eq!(out.expire(due), Some(0));
    assert_eq!(out.demand(), 2);
    assert_eq!(out.deadline(), Some(later));
    let desired = au(1, 3, 2, None, later);
    assert_eq!(out.offer(due, [desired], |_| true), Some(desired));
    assert_eq!(out.deadline(), None);
}

#[test]
fn retries_never_extend_acquisition_and_unaffordable_overlap_stops_the_old_slot() {
    let now = Instant::now();
    let end = now + Duration::from_secs(1);
    let later = end + Duration::from_secs(1);
    let mut out = output();
    out.request(now, Some(2), true, end).unwrap();
    let entry = au(2, 1, 0, None, end);
    out.offer(now, [entry], |_| true).unwrap();
    out.request(now, None, true, end).unwrap();
    out.request(now, None, true, later).unwrap();
    assert_eq!(out.deadline(), Some(end));
    assert_eq!(out.expire(end), Some(0));
    assert_eq!(out.expire(end), None);
    assert_eq!(out.demand(), 4);
    out.request(now, None, true, later).unwrap();
    out.lose_continuity(now, entry.first, later);
    assert!(
        out.offer(end, [au(2, 2, 1, Some(1), later)], |_| true)
            .is_none()
    );
    let recovered = au(2, 3, 2, None, later);
    assert_eq!(out.offer(end, [recovered], |_| true), Some(recovered));
    assert_eq!(out.demand(), 5);
    out.request(end, None, false, later).unwrap();
    assert_eq!(out.demand(), 1);
    assert_eq!(out.expire(later), Some(0));
    assert_eq!(out.demand(), 0);
}
