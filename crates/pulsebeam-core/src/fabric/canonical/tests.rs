use super::*;
use Priority::*;

const BINDING: Binding = Binding {
    profile: Profile::Av1,
    primary: 7,
    repair: Some(8),
};
const MAX: Budget = Budget(1232);
const DD: &[u8] = &[0xc0, 0, 42, 0x22, 0x60];
#[path = "vectors.rs"]
mod vectors;
use vectors::{BARE, IMAGE, LONG, RTX};

#[test]
fn peer_binding_carries_source_gaps_without_spending_a_hop_sequence() {
    let route = Binding {
        profile: Profile::H264,
        primary: 1,
        repair: None,
    };
    let mut out = [0; 64];
    for (n, sequence) in [(100, 800), (102, 801), (101, 802)] {
        let image = crate::fabric::FabricPacket::new(
            Header {
                position: crate::fabric::canonical::Position::new(n).unwrap(),
                timestamp: 42,
                marker: false,
                profile: Profile::H264,
            },
            &[],
            [0x61],
        )
        .unwrap();
        let len = route
            .write(
                MAX,
                image.original().unwrap(),
                Transmission {
                    sequence,
                    osn: None,
                },
                &mut out,
            )
            .unwrap();
        assert_eq!(len, 25);
        let (received, hop) = route
            .decode_owned(MAX, Bytes::copy_from_slice(&out[..len]))
            .unwrap();
        assert_eq!(hop.sequence, sequence);
        assert_eq!(received.header(), image.header());
        assert_eq!(received.wan_received_bytes().unwrap().get(), 41);
        assert_eq!(received.payload(), image.payload());
    }
}

#[test]
fn described_input_requires_verified_target_count() {
    let route = Binding {
        profile: Profile::Opus,
        primary: 1,
        repair: None,
    };
    let image = crate::fabric::FabricPacket::new(
        Header {
            position: 42u32.into(),
            timestamp: 42,
            marker: true,
            profile: Profile::Opus,
        },
        &[Extension {
            kind: crate::fabric::ExtensionKind::DependencyDescriptor,
            value: &[0xc0, 0, 42, 0x22, 0x60],
        }],
        [0xf8],
    )
    .unwrap();
    let mut out = [0; 64];
    assert_eq!(image.original(), Err(WireError::ExtensionValue));
    let image = image.with_target_count(3).unwrap();
    let tx = Transmission {
        sequence: 800,
        osn: None,
    };
    assert_eq!(
        route.write(MAX, image.original().unwrap(), tx, &mut out[..32]),
        Err(WireError::OutputTooSmall)
    );
    let len = route
        .write(MAX, image.original().unwrap(), tx, &mut out)
        .unwrap();
    let (decoded, _) = route
        .decode_owned(MAX, Bytes::copy_from_slice(&out[..len]))
        .unwrap();
    assert_eq!(decoded.dependencies(), image.dependencies());
    assert_eq!(decoded.payload(), image.payload());
}

#[test]
fn local_rtp_clock_projects_from_one_anchor_through_rollover() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let clock = super::RtpAnchor::new(start, u32::MAX - 8, Profile::Opaque.clock_rate());
    assert_eq!(clock.timestamp(start), u32::MAX - 8);
    assert_eq!(clock.timestamp(start + Duration::from_micros(99)), u32::MAX);
    assert_eq!(clock.timestamp(start + Duration::from_micros(100)), 0);
    assert_eq!(clock.timestamp(start + Duration::from_secs(1)), 89_991);
    assert_eq!(
        clock.timestamp(start + Duration::from_secs(100_000)),
        410_065_399
    );
}

#[test]
fn endpoint_images_share_authenticated_payload_and_account_for_the_actual_transmission() {
    for wire in [BARE, IMAGE, RTX, LONG] {
        let bytes = Bytes::copy_from_slice(wire);
        let (expected, transmission) = BINDING.decode(MAX, &bytes).unwrap();
        let (image, tx) = BINDING.decode_owned(MAX, bytes.clone()).unwrap();
        assert_eq!(tx, transmission);
        assert_eq!(image.original().unwrap(), expected);
        assert_eq!(image.payload().as_ptr(), expected.payload.as_ptr());
        assert_eq!(
            usize::from(image.wan_received_bytes().unwrap().get()),
            wire.len() + 16
        );
        let local = expected.copy_packet().unwrap();
        assert!(image.same_content(&local));
        assert_eq!(local.wan_received_bytes(), None);
    }
}

#[test]
fn literal_blocks_and_independent_sequences() {
    let (packet, tx) = BINDING.decode(MAX, IMAGE).unwrap();
    assert_eq!(
        tx,
        Transmission {
            sequence: 800,
            osn: None
        }
    );
    assert_eq!(packet.position.get(), 42);
    assert_eq!(packet.dd, Dependencies::new(3, DD).unwrap());
    let mut out = [0xff; 1232];
    let len = BINDING.write(MAX, packet, tx, &mut out).unwrap();
    assert_eq!(&out[..len], IMAGE);
    let len = BINDING
        .write(
            MAX,
            Original {
                dd: Dependencies::NONE,
                ..packet
            },
            tx,
            &mut out,
        )
        .unwrap();
    assert_eq!(&out[..len], BARE);
    let (repair, rtx) = BINDING.decode(MAX, RTX).unwrap();
    assert_eq!(packet, repair);
    assert_eq!(
        rtx,
        Transmission {
            sequence: 12,
            osn: Some(800)
        }
    );
    let len = BINDING.write(MAX, repair, rtx, &mut out).unwrap();
    assert_eq!(&out[..len], RTX);
    let (middle, hop) = BINDING.decode(MAX, LONG).unwrap();
    assert!(!middle.marker);
    assert_eq!(middle.position.get(), (1 << 48) - 1);
    assert_eq!(middle.dd.bytes().len(), 17);
    assert_eq!(middle.dd.select(2).unwrap().priority, Prune);
    let len = BINDING.write(MAX, middle, hop, &mut out).unwrap();
    assert_eq!(&out[..len], LONG);
    assert_eq!(Position::new(1 << 48), None);
    for (pt, rtx) in [(96, 99), (97, 100), (98, 101), (102, 103)] {
        let profile = Profile::from_pt(pt).unwrap();
        let binding = Binding { profile, ..BINDING };
        assert_eq!(profile.clock_rate(), if pt == 96 { 48000 } else { 90000 });
        for dd in [
            Dependencies::NONE,
            packet.dd,
            Dependencies::new(32, &[0xff; 17]).unwrap(),
        ] {
            let packet = Original {
                profile,
                dd,
                position: Position::new((1 << 48) - 1).unwrap(),
                ..packet
            };
            for osn in [None, Some(800)] {
                let tx = Transmission { sequence: 12, osn };
                let len = binding.write(MAX, packet, tx, &mut out).unwrap();
                assert_eq!(out[1] & 127, if osn.is_some() { rtx } else { pt });
                if dd.bytes().len() == 17 {
                    assert_eq!(&out[12..18], &[16, 0, 0, 7, 1, 7]);
                }
                assert_eq!(binding.decode(MAX, &out[..len]), Ok((packet, tx)));
            }
        }
    }
    for pt in [95, 99, 100, 101, 103, 104, 106, 108, 110] {
        assert!(Profile::from_pt(pt).is_err());
    }
}

#[test]
fn described_application_fragments_keep_their_boundaries_on_primary_and_repair() {
    let binding = Binding {
        profile: Profile::Opaque,
        ..BINDING
    };
    let (original, _) = BINDING.decode(MAX, IMAGE).unwrap();
    let mut out = [0; 512];
    for osn in [None, Some(u16::MAX)] {
        let tx = Transmission { sequence: 7, osn };
        for flags in [0x80, 0, 0x40] {
            let raw = [flags, 0xff, 0xff, 0x26];
            let packet = Original {
                profile: Profile::Opaque,
                marker: flags == 0x40,
                dd: Dependencies::new(1, &raw).unwrap(),
                ..original
            };
            let len = binding.write(MAX, packet, tx, &mut out).unwrap();
            assert_eq!(binding.decode(MAX, &out[..len]), Ok((packet, tx)));
        }
        let bare = Original {
            profile: Profile::Opaque,
            marker: true,
            dd: Dependencies::NONE,
            ..original
        };
        let len = binding.write(MAX, bare, tx, &mut out).unwrap();
        out[1] &= 0x7f;
        assert_eq!(binding.decode(MAX, &out[..len]), Err(WireError::Header));
        assert_eq!(
            binding.write(
                MAX,
                Original {
                    marker: false,
                    ..bare
                },
                tx,
                &mut out
            ),
            Err(WireError::Header)
        );
    }
}

#[test]
fn cold_middle_fragment_keeps_its_identity_on_replacement_and_repair() {
    let (original, _) = BINDING.decode(MAX, LONG).unwrap();
    let replacement = Binding {
        primary: 17,
        repair: Some(18),
        ..BINDING
    };
    let mut out = [0; 1232];
    for tx in [
        Transmission {
            sequence: 4660,
            osn: None,
        },
        Transmission {
            sequence: 31,
            osn: Some(4660),
        },
    ] {
        let len = replacement.write(MAX, original, tx, &mut out).unwrap();
        let (received, hop) = replacement.decode(MAX, &out[..len]).unwrap();
        assert_eq!(hop, tx);
        assert_eq!(received, original);
        assert_eq!(received.dd.select(1).unwrap().priority, ShedFirst);
        assert_eq!(received.dd.select(4).unwrap().priority, Protect);
        assert_eq!(received.dd.select(2).unwrap().priority, Prune);
        assert!(BINDING.decode(MAX, &out[..len]).is_err());
    }
}

#[test]
fn invalid_envelope_does_not_produce_an_original() {
    for (offset, value) in [
        (0, 0x80),
        (0, 0xb0),
        (0, 0x91),
        (1, 96),
        (11, 9),
        (11, 8),
        (16, 0x15),
        (16, 0x36),
        (23, 0),
        (23, 33),
        (23, 6),
        (24, 0x14),
        (24, 0x21),
        (24, 0x2f),
        (30, 0x20),
    ] {
        let mut image = IMAGE.to_vec();
        image[offset] = value;
        assert!(BINDING.decode(MAX, &image).is_err(), "{offset} {value}");
    }
    for element in [&IMAGE[16..24], &IMAGE[24..32]] {
        let mut duplicate = IMAGE.to_vec();
        duplicate[15] = 6;
        duplicate.splice(32..32, element.iter().copied());
        assert_eq!(
            BINDING.decode(MAX, &duplicate),
            Err(WireError::ExtensionLayout)
        );
    }
    for end in [32, 33, 34] {
        assert!(BINDING.decode(MAX, &RTX[..end]).is_err());
    }
    let mut image = IMAGE.to_vec();
    image[30] = 0x30;
    assert_eq!(BINDING.decode(MAX, &image), BINDING.decode(MAX, IMAGE));
}

#[test]
fn protected_limits_include_both_extension_headers_and_osn() {
    assert!(Budget::new(511).is_err());
    assert!(Budget::new(1233).is_err());
    for (len, cap) in [
        (5, 1182),
        (8, 1178),
        (12, 1174),
        (16, 1170),
        (17, 1170),
        (255, 930),
    ] {
        let bytes = vec![0xff; len];
        let dd = Dependencies::new(3, &bytes).unwrap();
        for repair in [false, true] {
            let limit = if repair { cap } else { cap + 2 };
            assert_eq!(MAX.protected_len(dd, limit, repair), Ok(1232));
            assert!(MAX.protected_len(dd, limit + 1, repair).is_err());
        }
    }
    let short = Dependencies::new(3, DD).unwrap();
    let long = Dependencies::new(14, &[0xff; 8]).unwrap();
    assert_eq!(MAX.protected_len(short, 1180, false), Ok(1228));
    assert_eq!(MAX.protected_len(short, 1180, true), Ok(1230));
    assert_eq!(MAX.protected_len(long, 1180, false), Ok(1232));
    assert!(MAX.protected_len(long, 1180, true).is_err());
    for budget in [Budget::new(512).unwrap(), MAX] {
        let exact = usize::from(budget.0) - 52;
        assert_eq!(
            budget.admit(long, exact, Repair::Optional),
            Ok(Sizes {
                primary: usize::from(budget.0),
                repair: None
            })
        );
        assert_eq!(
            budget.admit(long, exact, Repair::Required),
            Err(WireError::Oversize)
        );
        assert_eq!(
            budget.admit(long, exact + 1, Repair::Optional),
            Err(WireError::Oversize)
        );
        assert_eq!(
            budget
                .admit(long, exact - 2, Repair::Required)
                .unwrap()
                .repair,
            Some(usize::from(budget.0))
        );
    }
    assert_eq!(
        Budget::new(512).unwrap().protected_len(
            Dependencies::new(1, &[0xff; 255]).unwrap(),
            210,
            true
        ),
        Ok(512)
    );
}

#[test]
fn selection_uses_original_slot_indices_and_only_this_fragment() {
    let dd = Dependencies::new(3, DD).unwrap();
    assert_eq!(dd.select(0), None);
    for (d, priority) in [
        (1, ShedFirst),
        (2, Prune),
        (4, Protect),
        (5, Protect),
        (8, Ordinary),
        (u32::MAX, Protect),
    ] {
        assert_eq!(
            dd.select(d),
            Some(Decision {
                priority,
                invalid_selection: d == 8
            })
        );
    }
    let suffix = &[0xc0, 3, 0xe8, 0x32, 0xc6, 0xa0];
    for (count, priority) in [(2, ShedFirst), (5, Protect)] {
        assert_eq!(
            Dependencies::new(count, suffix)
                .unwrap()
                .select(u32::MAX)
                .unwrap()
                .priority,
            priority
        );
    }
    for flags in [0x80, 0x67] {
        assert_eq!(
            Dependencies::new(3, &[0, 0, 42, flags, 0x40])
                .unwrap()
                .select(2)
                .unwrap()
                .priority,
            Protect
        );
    }
    for bytes in [&[0, 0, 42][..], &[0, 0, 42, 0]] {
        assert_eq!(
            Dependencies::new(3, bytes)
                .unwrap()
                .select(1)
                .unwrap()
                .priority,
            Ordinary
        );
    }
    let mut middle = [0; 12];
    middle[3] = 0x20;
    assert_eq!(
        Dependencies::new(32, &middle)
            .unwrap()
            .select(u32::MAX)
            .unwrap()
            .priority,
        Ordinary
    );
    middle[11] = 0x18;
    let dd = Dependencies::new(32, &middle).unwrap();
    assert_eq!(dd.select(0x80000002).unwrap().priority, Protect);
    assert_eq!(dd.select(0x40000002).unwrap().priority, Prune);
    assert!(Dependencies::new(32, &middle[..11]).is_err());
}
