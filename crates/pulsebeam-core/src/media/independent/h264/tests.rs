use super::*;

// Header prefixes from the H264 L1T3 corpus. The codec matrix checks the complete slices.
const SPS: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1f, 0x8c, 0x6e, 0x04, 0x80, 0x5b, 0xa0, 0x1e, 0x11, 0x08, 0xdc,
];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0x65, 0xb8, 0, 4, 4, 0x3e, 0x30, 0x11, 0xc9];
const P: &[u8] = &[1, 0xe0, 0, 0x7e, 0x40, 0x87, 0x55, 0x11];
const LIMITS: Limits = Limits {
    width: 1152,
    height: 720,
    level_idc: 31,
};

fn packets<'a>(data: &'a [&'a [u8]]) -> impl Iterator<Item = (&'a [u8], bool)> {
    data.iter()
        .enumerate()
        .map(|(i, &p)| (p, i + 1 == data.len()))
}

fn stap() -> Vec<u8> {
    let mut data = vec![0x78];
    for nal in [SPS, PPS] {
        data.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
        data.extend_from_slice(nal);
    }
    data
}

#[test]
fn a_cold_or_abandoned_marked_tail_proves_only_the_contiguous_next_entry() {
    use crate::fabric::{canonical::Budget, media_source};
    use crate::media::independent::{
        Codec,
        ingress::{Ingress, Received, Refused, Transmission::*},
    };
    use std::time::{Duration, Instant};

    let now = Instant::now();
    let wait = Duration::from_millis(40);
    #[derive(Clone, Copy, PartialEq)]
    enum Start {
        Cold,
        LostHead,
        ExpiredPadding,
        SeparateExpiry,
        MissingBeforePadding,
    }
    use Start::*;
    for (start, repaired) in [
        Cold,
        LostHead,
        ExpiredPadding,
        SeparateExpiry,
        MissingBeforePadding,
    ]
    .into_iter()
    .flat_map(|start| [(start, false), (start, true)])
    {
        let expired = start == LostHead;
        let mut edge = Ingress::new(
            Codec::H264(LIMITS),
            Budget::new(512).unwrap(),
            &[expired.then_some(65532)],
            media_source::Limits {
                positions: 64.try_into().unwrap(),
                max_age: wait,
                max_idle: Duration::from_secs(2),
            },
            crate::rtp_window::Usage {
                packets: 8,
                bytes: 512,
            },
            wait,
        )
        .unwrap();
        let deliver =
            |edge: &mut Ingress, now: Instant, transmission, timestamp, marker, payload: &[u8]| {
                edge.admit(
                    0,
                    now,
                    Received {
                        transmission,
                        timestamp,
                        marker,
                        payload,
                        arrival: now,
                        expires: now + wait,
                    },
                )
                .unwrap();
                edge.poll(0, now)
            };

        let now = if expired {
            assert!(
                deliver(&mut edge, now, Primary(65532), 90, false, SPS)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(edge.poll(0, now + wait).unwrap_err(), Refused::Expired);
            now + wait
        } else {
            now
        };
        // Both tails can establish a boundary, never an IDR start across a hole.
        let sequence = if start == MissingBeforePadding {
            65533
        } else {
            65534
        };
        let tail = deliver(&mut edge, now, Primary(sequence), 90, true, P);
        if expired {
            assert_eq!(tail.unwrap_err(), Refused::InvalidPicture);
        } else {
            assert!(tail.unwrap().is_none());
        }
        let padding_at = if start == SeparateExpiry {
            now + wait / 2
        } else {
            now
        };
        assert!(
            deliver(&mut edge, padding_at, Padding(65535), 0, false, &[])
                .unwrap()
                .is_none()
        );
        let now = if matches!(
            start,
            ExpiredPadding | SeparateExpiry | MissingBeforePadding
        ) {
            // Expiring a cold tail and adjacent verified padding must not
            // force an AUD on the immediately following SPS across wrap.
            assert_eq!(edge.poll(0, now + wait).unwrap_err(), Refused::Expired);
            if start == SeparateExpiry {
                assert_eq!(
                    edge.poll(0, padding_at + wait).unwrap_err(),
                    Refused::Expired
                );
            }
            padding_at + wait
        } else {
            now
        };
        if start == MissingBeforePadding {
            let tx = if repaired { Repair(0) } else { Primary(65536) };
            assert_eq!(
                deliver(&mut edge, now, tx, 180, false, SPS).unwrap_err(),
                Refused::InvalidPicture
            );
            continue;
        }
        let mut send = |tx, ts, marker, payload: &[u8]| {
            deliver(&mut edge, now, tx, ts, marker, payload).unwrap()
        };
        if !repaired {
            assert!(send(Primary(65536), 180, false, SPS).is_none());
        }
        assert!(send(Primary(65537), 180, false, PPS).is_none());
        let marked = send(Primary(65538), 180, true, IDR);
        let entry = if repaired {
            assert!(marked.is_none());
            send(Repair(0), 180, false, SPS)
        } else {
            marked
        }
        .expect("do not expire the following IDR together with the cold tail");
        assert_eq!(
            (entry.first().get(), entry.sample(), entry.picture().number),
            (0, 180, 0)
        );
        assert_eq!(entry.picture().distance, None);
        // The previous marker cannot prove a start across missing 65539.
        // The repaired AUD proves it independently, including for STAP-A input.
        assert!(send(Primary(65541), 360, false, &stap()).is_none());
        assert!(send(Primary(65542), 360, true, IDR).is_none());
        let fresh = send(Repair(4), 360, false, &[9, 0x10]).unwrap();
        assert_eq!(fresh.first().get(), entry.packets().len() as u64);
        assert_eq!(
            (fresh.picture().number, fresh.picture().distance),
            (1, None)
        );
        // Position 65543 is lost. The orphaned marker proves the boundary
        // through padding, but the IDR still needs its own SPS and PPS.
        assert!(send(Primary(65544), 450, true, P).is_none());
        assert!(send(Primary(65546), 540, false, SPS).is_none());
        assert!(send(Primary(65547), 540, false, PPS).is_none());
        assert!(send(Primary(65548), 540, true, IDR).is_none());
        let recovered = send(Padding(65545), 0, false, &[])
            .expect("the marked tail is not part of the new entry");
        assert_eq!((recovered.picture().number, recovered.sample()), (2, 540));
        assert_eq!(recovered.picture().distance, None);
        assert_eq!(edge.deadline(), None);

        // A marker on a non-final FU-A is not boundary evidence.
        assert_eq!(
            edge.admit(
                0,
                now,
                Received {
                    transmission: Primary(65550),
                    timestamp: 630,
                    marker: true,
                    payload: &[0x7c, 0x05, 1],
                    arrival: now,
                    expires: now + wait,
                }
            ),
            Err(Refused::InvalidPicture)
        );
        assert_eq!(
            deliver(&mut edge, now, Primary(65551), 720, false, SPS).unwrap_err(),
            Refused::InvalidPicture
        );
    }
}

#[test]
fn refused_splice_does_not_consume_the_client_idr_identity() {
    use crate::fabric::{Extension, ExtensionKind, Header, OwnedPacket};
    use crate::media::independent::{
        Codec,
        assembly::Assembly,
        output::{Candidate, Handoff, Output},
    };
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let expires = now + Duration::from_secs(1);
    let codec = Codec::H264(LIMITS);
    let mut assembly = Assembly::new(
        codec,
        [crate::rtp_window::Usage {
            packets: 6,
            bytes: 256,
        }; 3],
    );
    let mut assemble = |slot, number, first: u32, distance, nals: &[&[u8]]| {
        let picture = crate::dd::fixed::Picture {
            slot,
            number,
            distance,
        };
        let mut complete = None;
        for (index, (payload, marker)) in packets(nals).enumerate() {
            let mut dd = [0; 7];
            let size = picture.encode(index == 0, marker, &mut dd).unwrap();
            let packet = OwnedPacket::new(
                Header {
                    position: (first + u32::try_from(index).unwrap()).into(),
                    timestamp: first,
                    marker,
                    profile: codec.profile(),
                },
                &[Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: &dd[..size],
                }],
                Bytes::copy_from_slice(payload),
            )
            .unwrap()
            .with_target_count(3)
            .unwrap();
            complete = assembly.push(now, &packet, expires).unwrap();
        }
        complete.unwrap()
    };
    let first = assemble(0, 0, 0, None, &[SPS, PPS, IDR]);
    let delta = assemble(0, 1, 3, Some(1), &[P]);
    let mut next_idr = IDR.to_vec();
    next_idr[3] = 6;
    let replacement = assemble(1, 2, 4, None, &[SPS, PPS, &next_idr]);
    let other = assemble(1, 3, 7, None, &[SPS, PPS, IDR]);
    let retry = assemble(1, 4, 10, None, &[SPS, PPS, &next_idr]);
    let budget = PacketBudget::new(512).unwrap();
    let new_output = || {
        Output::new(
            codec,
            2,
            crate::rtp_window::Usage {
                packets: 6,
                bytes: 256,
            },
            Duration::from_secs(1),
            None,
        )
        .unwrap()
    };
    let mut output = new_output();
    output.request(now, None, false, expires).unwrap();
    let entry = first.metadata();
    output.push(now, first.clone()).unwrap();
    assert!(
        output
            .prepare(now, 3, |_| Some(budget))
            .unwrap()
            .commit(now, |_, _| false)
            .is_none()
    );
    assert_eq!(
        output
            .prepare(now, 3, |_| Some(budget))
            .unwrap()
            .commit(now, |_, packets| packets.len() == 3)
            .map(Candidate::wire),
        Some(entry)
    );
    // A failed FU-A tail is not a complete intervening picture.
    let affected = delta.metadata().first;
    output.push(now, delta).unwrap();
    output
        .prepare(now, 3, |_| PacketBudget::new(5))
        .unwrap()
        .enqueue(now, |_, packets| packets.len() == 3)
        .unwrap();
    assert!(output.settle(now, affected, Handoff::Partial { accepted: 2 }, expires));
    output.request(now, Some(1), true, expires).unwrap();
    output.push(now, other.clone()).unwrap();
    assert!(output.prepare(now, 3, |_| Some(budget)).is_none());
    assert_eq!(output.demand(), 2);
    // The header-only prefix cannot displace the last IDR or consume
    // the replacement's identity. One more FU-A exposes the new slice.
    for accepted in [4, 5] {
        let mut out = new_output();
        out.request(now, None, false, expires).unwrap();
        out.push(now, first.clone()).unwrap();
        out.prepare(now, 3, |_| Some(budget))
            .unwrap()
            .commit(now, |_, _| true)
            .unwrap();
        out.request(now, Some(1), true, expires).unwrap();
        out.push(now, replacement.clone()).unwrap();
        out.prepare(now, 6, |_| PacketBudget::new(7))
            .unwrap()
            .enqueue(now, |_, packets| {
                assert_eq!(packets.len(), 6);
                assert_eq!(packets[4].payload[1], 0x85);
                true
            })
            .unwrap();
        assert!(out.settle(
            now,
            replacement.metadata().first,
            Handoff::Partial { accepted },
            expires
        ));
        out.push(now, other.clone()).unwrap();
        assert!(out.prepare(now, 3, |_| Some(budget)).is_none());
        out.push(now, retry.clone()).unwrap();
        assert_eq!(
            out.prepare(now, 3, |_| Some(budget)).is_some(),
            accepted == 4
        );
    }
    // A cold handoff can expose an IDR slice before any configuration
    // has committed. Reacquisition must still fence that IDR identity.
    let mut cold = new_output();
    cold.request(now, Some(1), false, expires).unwrap();
    cold.push(now, replacement.clone()).unwrap();
    cold.prepare(now, 6, |_| PacketBudget::new(7))
        .unwrap()
        .enqueue(now, |_, packets| packets.len() == 6)
        .unwrap();
    assert!(cold.settle(
        now,
        replacement.metadata().first,
        Handoff::Partial { accepted: 5 },
        expires
    ));
    cold.push(now, retry).unwrap();
    assert!(cold.prepare(now, 3, |_| Some(budget)).is_none());

    let mut sibling = new_output();
    sibling.request(now, Some(1), false, expires).unwrap();
    let meta = other.metadata();
    sibling.push(now, other).unwrap();
    assert_eq!(
        sibling
            .prepare(now, 3, |_| Some(budget))
            .unwrap()
            .commit(now, |_, _| true)
            .map(Candidate::wire),
        Some(meta)
    );
}

#[test]
fn split_configuration_and_splice_require_independent_evidence_on_each_leg() {
    let source = State::default();
    let entry = source
        .inspect(packets(&[SPS, PPS, IDR]), 128, LIMITS)
        .unwrap();
    assert_eq!(entry.idr_pic_id(), Some(1));
    assert!(source.inspect(packets(&[P]), 128, LIMITS).is_none());
    let configured = entry.next_state();
    let wire = entry.packetize(PacketBudget::new(6).unwrap()).unwrap();
    assert_eq!(&wire[0][..2], &[0x7c, 0x87]);
    let parts = wire.iter().map(Bytes::as_ref).collect::<Vec<_>>();
    let receiver = State::default();
    assert!(
        receiver
            .receive(packets(&parts), false, 128, LIMITS)
            .is_none()
    );
    assert!(
        receiver
            .receive(
                packets(&parts),
                true,
                128,
                Limits {
                    width: 1151,
                    ..LIMITS
                }
            )
            .is_none()
    );
    let lower_level = Limits::negotiated(Some(0x42e01e), 1280, 720).unwrap();
    assert!(
        receiver
            .receive(packets(&parts), true, 128, lower_level)
            .is_none()
    );
    let frame = receiver
        .receive(
            packets(&parts),
            true,
            128,
            Limits::negotiated(None, 1280, 720).unwrap(),
        )
        .unwrap();
    let committed = frame.next_state();
    assert_eq!(
        frame.packetize(PacketBudget::new(64).unwrap()).unwrap(),
        [SPS, PPS, IDR]
    );
    assert!(
        committed
            .receive(packets(&parts), true, 128, LIMITS)
            .is_none()
    );
    let mut next_idr = IDR.to_vec();
    next_idr[3] = 6;
    let replacement = committed
        .receive(packets(&[SPS, PPS, &next_idr]), true, 128, LIMITS)
        .unwrap();
    assert_eq!(replacement.idr_pic_id(), Some(2));
    let delta = configured.inspect(packets(&[P]), 128, LIMITS).unwrap();
    assert_eq!(delta.idr_pic_id(), None);
    let advanced = committed
        .receive(packets(&[P]), false, 128, LIMITS)
        .unwrap()
        .next_state();
    assert!(
        advanced
            .receive(packets(&parts), true, 128, LIMITS)
            .is_some()
    );
}

#[test]
fn stap_is_ingress_only_and_aud_is_positive_start_evidence() {
    let source = State::default();
    let sets = stap();
    assert!(starts_frame(&[9, 0x10]));
    assert!(starts_frame(&[0x78, 0, 2, 9, 0x30, 0, 2, 0x65, 1]));
    assert!(!starts_frame(IDR));
    assert!(!starts_frame(&[0x1c, 0x89, 0x10]));
    assert!(
        source
            .inspect(packets(&[&[9, 0x10], &sets, IDR]), 128, LIMITS)
            .is_some()
    );
    assert!(
        source
            .receive(packets(&[&sets, IDR]), true, 128, LIMITS)
            .is_none()
    );
    for size in 0..sets.len() {
        assert!(
            source
                .inspect(packets(&[&sets[..size], IDR]), 128, LIMITS)
                .is_none()
        );
    }
}

// x264 Baseline, level 1, 448x48 black at 1 fps, four references.
const WIDE_SPS: [u8; 23] = [
    0x67, 0x42, 0xc0, 10, 0xd9, 0x41, 0xc7, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0, 2, 0x0f, 0x12,
    0x26, 0x58,
];

const WIDE_PPS: &[u8] = &[0x68, 0xc9, 0x20, 0xf2, 0xc8];
const WIDE_IDR: &[u8] = &[0x65, 0x88, 0x84, 5, 0xff, 0xff, 0xff, 0x0f, 0x45];

fn check_wide(sps: &[u8], valid: bool) {
    let limits = Limits {
        level_idc: 62,
        ..LIMITS
    };
    // Only the IDR header prefix is needed for configuration validation.
    let au = [sps, WIDE_PPS, WIDE_IDR];
    let state = State::default();
    assert_eq!(state.inspect(packets(&au), 128, limits).is_some(), valid);
    assert_eq!(
        state.receive(packets(&au), true, 128, limits).is_some(),
        valid
    );
}

fn entry(sps: &[u8], idr: &[u8]) -> State {
    State::default()
        .inspect(packets(&[sps, WIDE_PPS, idr]), 128, LIMITS)
        .unwrap()
        .next_state()
}

fn accept(state: State, parts: &[&[u8]]) -> Option<State> {
    let send = state.inspect(packets(parts), 128, LIMITS);
    let receive = state.receive(packets(parts), false, 128, LIMITS);
    assert_eq!(send.is_some(), receive.is_some());
    receive.map(|frame| frame.next_state())
}

#[test]
fn reference_numbering_and_marking_follow_the_committed_picture_on_both_legs() {
    // P slice prefixes: first_mb=0, PPS 0, four-bit frame_num, default
    // list, sliding window for references, zero QP delta, deblocking off.
    let r = |frame: u8| [0x41, 0xe0 | (frame << 1), 0x2a, 0x80];
    let n = |frame: u8| [1, 0xe0 | (frame << 1), 0x55];
    let start = entry(&WIDE_SPS, WIDE_IDR);
    assert!(accept(start, &[&r(0)]).is_none());
    assert!(accept(start, &[&r(2)]).is_none());
    let nonref = accept(start, &[&n(1)]).unwrap();
    assert!(accept(nonref, &[&r(2)]).is_none());
    let first = accept(nonref, &[&r(1)]).unwrap();
    let mut state = first;
    for frame in (2..=15).chain(0..=1) {
        state = accept(state, &[&r(frame)]).unwrap();
    }
    let mut gap = WIDE_SPS;
    gap[5] |= 0x20;
    let skipped = accept(entry(&gap, WIDE_IDR), &[&n(2)]).unwrap();
    assert!(accept(skipped, &[&n(3)]).is_none()); // POC type 2
    assert!(accept(skipped, &[&r(1)]).is_none()); // inferred frame 1
    let second = accept(skipped, &[&r(2)]).unwrap();
    assert!(accept(second, &[&r(1)]).is_none()); // would skip retained 0
    // MMCO 5 changes the effective reference number, not coded identity.
    let reset = &[0x41, 0xe4, 0x4d, 0xaa];
    let next_slice = &[0x41, 0x59, 0x13, 0x6a, 0x80];
    assert!(accept(first, &[&r(2), next_slice]).is_none());
    let restarted = accept(first, &[reset, next_slice]).unwrap();
    assert!(accept(restarted, &[&r(3)]).is_none());
    assert!(accept(restarted, &[&r(1)]).is_some());
    assert!(accept(first, &[&[0x41, 0xe4, 0x4c, 0x6d, 0x50]]).is_none()); // 5,5
    assert!(accept(first, &[&[0x41, 0xe4, 0x54, 0xda, 0xa0]]).is_none()); // 1,5
}

#[test]
fn explicit_list_changes_and_marking_require_live_references() {
    let mut gap = WIDE_SPS;
    gap[5] |= 0x20;
    let start = entry(&gap, WIDE_IDR);
    // R2 can select short-term 0, but not inferred 1. MMCO 1 may
    // discard 1, whereas MMCO 3 cannot promote it to long-term 0.
    assert!(accept(start, &[&[0x41, 0xe4, 0xd1, 0x15, 0x40]]).is_some());
    assert!(accept(start, &[&[0x41, 0xe4, 0xe4, 0x55]]).is_none());
    assert!(accept(start, &[&[0x41, 0xe4, 0x57, 0x54]]).is_some());
    let promote = &[0x41, 0xe4, 0x4a, 0x89, 0xea, 0x80];
    assert!(accept(start, &[promote]).is_none());
    let first = accept(start, &[&[0x41, 0xe2, 0x2a, 0x80]]).unwrap();
    let promoted = accept(first, &[promote]).unwrap();
    let use_long = &[0x41, 0xe6, 0xb9, 0x15, 0x40];
    assert!(accept(promoted, &[use_long]).is_some());
    // MMCO 6 needs a long-term limit from MMCO 4. R2 then selects and
    // removes that same long-term reference with MMCO 2.
    assert!(accept(start, &[&[0x41, 0xe2, 0x4f, 0xd5]]).is_none());
    let stored = accept(start, &[&[0x41, 0xe2, 0x4a, 0x8f, 0xd5]]).unwrap();
    let removed = accept(stored, &[&[0x41, 0xe4, 0xb9, 0x2f, 0xaa]]).unwrap();
    assert!(accept(removed, &[use_long]).is_none());
}

#[test]
fn coded_identity_is_not_the_effective_reference_number_after_reset() {
    // WIDE_SPS geometry, 16-bit frame_num, gaps allowed, POC type 0.
    let sps = &[0x67, 0x42, 0xc0, 10, 0x8d, 0xcb, 0x0e, 0x3c, 0x80];
    let start = entry(sps, &[0x65, 0xb8, 0, 4, 0x0a, 0xa0]);
    let first = accept(start, &[&[1, 0xe0, 0, 0x24, 0x55]]).unwrap();
    let next = accept(first, &[&[1, 0xe0, 0, 0x28, 0x55]]).unwrap();
    let r1 = &[0x41, 0xe0, 0, 0x2c, 0x2a, 0x80];
    assert!(accept(next, &[r1]).is_some());
    let reset = accept(start, &[&[0x41, 0xe0, 0, 0x24, 0x4d, 0xaa]]).unwrap();
    assert!(accept(reset, &[&[0x41, 0xe0, 0, 0x24, 0x2a, 0x80]]).is_none());
    assert!(accept(reset, &[r1]).is_some());
    // Non-IDR I slice at frame 65535 after a large declared gap, then wrap.
    let last = accept(start, &[&[0x41, 0xbf, 0xff, 0xf9, 0x2a, 0x80]]).unwrap();
    assert!(accept(last, &[&[0x41, 0xe0, 0, 8, 0x2a, 0x80]]).is_some());
}

#[test]
fn fixed_progressive_cadence_must_fit_the_declared_level_on_both_legs() {
    let mut sps = WIDE_SPS;
    // 84 coded MBs at 495 / (2 * 14) fps exhaust level 1's 1485 MB/s.
    sps[13] = 14;
    sps[17..19].copy_from_slice(&495u16.to_be_bytes());
    sps[19] |= 0x80;
    check_wide(&sps, true);
    sps[18] += 1;
    check_wide(&sps, false);
    sps[2] = 0xd0;
    sps[3] = 11; // level 1b
    check_wide(&sps, false);
    sps[2] = 0xc0; // level 1.1
    check_wide(&sps, true);
    sps[3] = 10;
    sps[19] &= 0x7f; // variable cadence
    check_wide(&sps, true);

    for (level, cap) in [(31, 172u16), (60, 300)] {
        sps[3] = level;
        sps[13] = 1;
        sps[17..19].copy_from_slice(&(2 * cap).to_be_bytes());
        sps[19] |= 0x80;
        check_wide(&sps, true);
        sps[18] += 1;
        check_wide(&sps, false);
    }
    // Both 32-bit fields at maximum, without emulation prevention bytes.
    let mut wide = sps.to_vec();
    wide.splice(9..19, [0xff; 8]);
    wide[3] = 10;
    check_wide(&wide, true);
}

#[test]
fn coded_axes_and_decoder_storage_must_fit_the_declared_level_on_both_legs() {
    let mut sps = WIDE_SPS;
    check_wide(&sps, true);
    // 84 macroblocks fit four times in MaxDpbMbs=396, but not five.
    sps[22] = 0x68; // max_dec_frame_buffering=5, max_num_ref_frames still 4
    check_wide(&sps, false);
    sps[7] = 0x90; // omit VUI and end the RBSP here
    let short = &mut sps[..8];
    check_wide(short, true);
    short[5] = 0x81; // max_num_ref_frames=5
    check_wide(short, false);
    // Cropping 16 pixels off a coded 29x3 does not reduce the decoder load.
    check_wide(&[0x67, 0x42, 0xc0, 10, 0xd9, 0x41, 0xd7, 0xe2, 0x74], false);
    check_wide(&[0x67, 0x42, 0xc0, 11, 0xd9, 0x41, 0xd7, 0xe2, 0x74], true);
    // Levels 1.1 and 1.2 have the same MaxFS, but only 1.2 can store
    // three 22x18 pictures. The headers below omit VUI.
    for (level, valid) in [(11, false), (12, true)] {
        check_wide(
            &[0x67, 0x42, 0xc0, level, 0xd9, 0x01, 0x60, 0x96, 0x40],
            valid,
        );
    }
    // Both 28x3 and 29x3 fit MaxFS=99. Only 28 fits the per-axis bound.
    for (geometry, valid) in [
        ([0x41, 0xc7], true),
        ([0x41, 0xd7], false),
        ([0x4c, 0x39], true),
        ([0x4c, 0x3b], false),
    ] {
        short[5..7].copy_from_slice(&geometry);
        short[2] = 0xd0;
        short[3] = 11; // level 1b
        check_wide(short, valid);
        short[2] = 0xc0; // level 1.1 allows these dimensions
        check_wide(short, true);
    }
}

#[test]
fn delimiter_and_slice_type_promises_cover_the_whole_picture() {
    let configure = |sps: &[u8]| {
        State::default()
            .inspect(packets(&[sps, PPS, IDR]), 128, LIMITS)
            .unwrap()
            .next_state()
    };
    let configured = configure(SPS);
    let check = |state: State, parts: &[&[u8]], valid| {
        assert_eq!(state.inspect(packets(parts), 128, LIMITS).is_some(), valid);
        assert_eq!(
            state.receive(packets(parts), false, 128, LIMITS).is_some(),
            valid
        );
    };
    // Non-IDR slice header prefixes for PPS 0, frame_num 1. The second
    // slice starts at MB 1. Types 5 and 7 promise a uniform picture.
    let p = &[1, 0xe0, 0, 0x4a, 0xe0];
    let i = &[1, 0xb8, 0, 0x1a, 0xe0];
    let all_p = &[1, 0x9a, 0, 4, 0xae];
    let next_i = &[1, 0x4e, 0, 6, 0xb8];
    let next_all_i = &[1, 0x42, 0x20, 0, 0x6b, 0x80];
    let next_p = &[1, 0x58, 0, 0x12, 0xb8];
    check(configured, &[p, next_i], true);
    check(configured, &[all_p, next_p], true);
    check(configured, &[i, next_all_i], true);
    check(configured, &[p, next_all_i], false);
    check(configured, &[all_p, next_i], false);
    for primary in 0..8 {
        let aud = &[9, (primary << 5) | 0x10];
        check(configured, &[aud, i], !matches!(primary, 3 | 4));
        check(
            configured,
            &[aud, i, next_p],
            matches!(primary, 1 | 2 | 6 | 7),
        );
    }
    // The intra-only delimiter also constrains a fragmented P slice.
    let start = &[0x1c, 0x81, 0xe0];
    let end = &[0x1c, 0x41, 0, 0x4a, 0xe0];
    check(configured, &[&[9, 0x10], start, end], false);
    check(configured, &[&[9, 0x30], start, end], true);
    // Same coded dimensions and frame numbering, max_num_ref_frames=0.
    let no_refs = configure(&[0x67, 0x42, 0xc0, 31, 0x8c, 0x70, 0x12, 1, 0x6e, 0x40]);
    check(no_refs, &[i], true);
    check(no_refs, &[p], false);
}

#[test]
fn refuse_bad_parameter_sets_slice_identity_and_fragment_chains() {
    let source = State::default();
    let mut mismatch = PPS.to_vec();
    mismatch[1] = 0x4e;
    let mut main = SPS.to_vec();
    main[1] = 77;
    let mut embedded = IDR.to_vec();
    embedded.extend_from_slice(&[0, 0, 1, 0x65, 1]);
    for invalid in [
        vec![IDR],
        vec![SPS, IDR],
        vec![SPS, PPS, P],
        vec![SPS, &mismatch, IDR],
        vec![&main, PPS, IDR],
        vec![SPS, PPS, IDR, IDR],
        vec![SPS, PPS, &embedded],
        vec![SPS, PPS, &IDR[..4]],
        vec![SPS, PPS, &[0x7c, 0x85, 0xb8], &[0x3c, 0x45, 4]],
        vec![SPS, PPS, &[0x7c, 0x85, 0xb8]],
        vec![SPS, PPS, &[0x7c, 0xc5, 0xb8]],
        vec![SPS, PPS, &[0x7c, 0x45, 0xb8]],
        vec![&[0x78, 0, 2, 0x78, 1], SPS, PPS, IDR],
    ] {
        assert!(
            source.inspect(packets(&invalid), 128, LIMITS).is_none(),
            "{invalid:?}"
        );
    }
    assert!(
        source
            .inspect([(SPS, false), (PPS, false), (IDR, false)], 128, LIMITS)
            .is_none()
    );
    assert!(
        source
            .inspect(packets(&[SPS, PPS, IDR]), 0, LIMITS)
            .is_none()
    );
}
