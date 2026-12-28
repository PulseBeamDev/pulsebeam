use super::*;

// Header prefixes from pulsebeam-testdata/fixtures/vp9-v1/L1T1/wire.bin,
// RTP packets at offsets 40 and 7746. These tests do not cover entropy decoding.
const KEY: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0, 0x47, 0xf0, 0x2c, 0xf4, 0x76, 0x38, 0x24, 0x1c,
];
const INTER: &[u8] = &[
    0x86, 0, 0x40, 0x92, 0x62, 0x71, 0x68, 0x0d, 0xa5, 0xc0, 0x40, 0x58,
];

#[test]
fn external_ss_and_picture_ids_do_not_survive_normalization() {
    let mut first = vec![0x8b, 0x80, 0x33, 0x18, 4, 0x80, 2, 0xd0, 1, 0x14, 1];
    first.extend_from_slice(&KEY[..5]);
    let mut last = vec![0x85, 0x80, 0x33];
    last.extend_from_slice(&KEY[5..]);
    let packets = [(first.as_slice(), false), (last.as_slice(), true)];
    assert!(starts_frame(&first));
    assert!(!starts_frame(&last));
    let frame = Frame::inspect(packets, KEY.len()).unwrap();
    assert_eq!(frame.entry_dimensions(), Some((1152, 720)));
    assert!(Frame::receive(packets, true, KEY.len()).is_none());
    let normalized = frame.packetize(PacketBudget::new(6).unwrap()).unwrap();
    assert_eq!(
        normalized.iter().map(|p| p[0]).collect::<Vec<_>>(),
        [8, 0, 4]
    );
    let fragments = normalized.iter().map(|p| (p.as_ref(), p[0] & 4 != 0));
    assert!(Frame::receive(fragments.clone(), false, KEY.len()).is_none());
    let out = Frame::receive(fragments, true, KEY.len())
        .unwrap()
        .packetize(PacketBudget::new(64).unwrap())
        .unwrap();
    assert_eq!(out, [Bytes::from([&[12][..], KEY].concat())]);
    last[2] = 0x34;
    assert!(
        Frame::inspect(
            [(first.as_slice(), false), (last.as_slice(), true)],
            KEY.len()
        )
        .is_none()
    );
}

#[test]
fn flexible_interframe_requires_references_but_emits_no_indices() {
    let packet = [&[0xdc, 2, 2][..], INTER].concat();
    let frame = Frame::inspect([(packet.as_slice(), true)], INTER.len()).unwrap();
    assert_eq!(frame.entry_dimensions(), None);
    let normalized = frame.packetize(PacketBudget::new(64).unwrap()).unwrap();
    assert_eq!(normalized, [Bytes::from([&[0x4c][..], INTER].concat())]);
    assert!(Frame::receive([(normalized[0].as_ref(), true)], false, INTER.len()).is_some());
    assert!(frame.packetize(PacketBudget::new(1).unwrap()).is_err());
}

fn inter(refresh: u8, slots: [u8; 3], size: Result<(u16, u16), usize>) -> Vec<u8> {
    let mut data = [0; 16];
    let mut b = crate::dd::bits::BitWriter::new(&mut data);
    b.write_bits(0x4c87, 16).unwrap(); // single packet, resilient inter
    b.write_bits(refresh.into(), 8).unwrap();
    for index in slots {
        b.write_bits(index.into(), 3).unwrap();
        b.write_bit(true).unwrap();
    }
    for i in 0..3 {
        b.write_bit(size == Err(i)).unwrap();
        if size == Err(i) {
            break;
        }
    }
    if let Ok((w, h)) = size {
        b.write_bits(u32::from(w - 1), 16).unwrap();
        b.write_bits(u32::from(h - 1), 16).unwrap();
    }
    b.write_bit(false).unwrap();
    b.write_bits(0x55, 8).unwrap();
    let n = b.finish();
    data[..n].to_vec()
}

#[test]
fn scaling_needs_one_selected_reference_that_fits_both_axes() {
    use crate::media::independent::{Codec, Configuration};
    let codec = Codec::Vp9 {
        width: 2048,
        height: 2048,
    };
    let mut key = [&[12][..], KEY].concat();
    key[5..10].copy_from_slice(&[0, 3, 0xf0, 3, 0xf4]); // 64x64
    for normalized in [false, true] {
        let apply = |state: &mut Configuration, packet: &[u8]| {
            codec
                .adapt(
                    state,
                    [(packet, true)],
                    normalized.then_some(packet[0] & 64 == 0),
                    64,
                    PacketBudget::new(64).unwrap(),
                )
                .is_some()
        };
        let mut state = Configuration::default();
        assert!(!apply(&mut state, &inter(0, [0; 3], Ok((64, 64)))));
        assert!(apply(&mut state, &key));
        for (w, h, valid) in [
            (32, 32, true),
            (31, 32, false),
            (32, 31, false),
            (1024, 1024, true),
            (1025, 1024, false),
            (1024, 1025, false),
        ] {
            assert_eq!(apply(&mut state, &inter(0, [7; 3], Ok((w, h)))), valid);
        }
        assert!(apply(&mut state, &inter(0x82, [7; 3], Ok((128, 32)))));
        assert!(apply(&mut state, &inter(1, [6; 3], Ok((32, 128)))));
        assert!(!apply(&mut state, &inter(0, [7, 0, 1], Ok((32, 32)))));
        assert!(apply(&mut state, &inter(0, [7, 0, 6], Ok((32, 32)))));
        // Copy slot 7 into slot 6 through the third reference, then
        // overwrite slot 7 from the second. Read before refreshing.
        assert!(apply(&mut state, &inter(64, [0, 6, 7], Err(2))));
        assert!(apply(&mut state, &inter(128, [7, 0, 6], Err(1))));
        assert!(!apply(&mut state, &inter(0, [6; 3], Ok((32, 64)))));
        assert!(apply(&mut state, &inter(0, [7; 3], Ok((32, 64)))));
        if !normalized {
            let inherited = inter(0, [6; 3], Err(0));
            let mut ss = [&[0xce, 1, 0x10, 0, 128, 0, 32][..], &inherited[1..]].concat();
            assert!(apply(&mut state, &ss));
            ss[4] = 127;
            assert!(!apply(&mut state, &ss));
        }
        assert!(apply(&mut state, &key));
        assert!(apply(&mut state, &inter(0, [6; 3], Ok((32, 64)))));
    }
}

#[test]
fn refused_switch_does_not_replace_the_active_reference_window() {
    use crate::{
        fabric::{Extension, ExtensionKind, Header, OwnedPacket},
        media::independent::{Codec, Picture, assembly::Assembly, output::Output},
        rtp_window::Usage,
    };
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let wait = Duration::from_secs(1);
    let end = now + wait;
    let codec = Codec::Vp9 {
        width: 1280,
        height: 720,
    };
    let room = Usage {
        packets: 8,
        bytes: 512,
    };
    let mut assembly = Assembly::new(codec, [room; 3]);
    let mut picture = |slot, number: u16, distance, payload: Vec<u8>| {
        let mut dd = [0; 7];
        let len = Picture {
            slot,
            number,
            distance,
        }
        .encode(true, true, &mut dd)
        .unwrap();
        let packet = OwnedPacket::new(
            Header {
                profile: codec.profile(),
                position: u32::from(number).into(),
                timestamp: number.into(),
                marker: true,
            },
            &[Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: &dd[..len],
            }],
            payload.into(),
        )
        .unwrap()
        .with_target_count(3)
        .unwrap();
        assembly.push(now, &packet, end).unwrap().unwrap()
    };
    let mut output = Output::new(codec, 4, room, wait, None).unwrap();
    let budget = |_: Option<&Bytes>| PacketBudget::new(64);
    output.request(now, None, false, end).unwrap();
    let large = [&[12][..], KEY].concat();
    let mut small = large.clone();
    small[5..10].copy_from_slice(&[0, 3, 0xf0, 3, 0xf4]);
    output.push(now, picture(0, 0, None, small)).unwrap();
    output
        .prepare(now, 4, budget)
        .unwrap()
        .commit(now, |_, _| true)
        .unwrap();
    output.request(now, Some(1), true, end).unwrap();
    output.push(now, picture(1, 1, None, large)).unwrap();
    assert!(
        output
            .prepare(now, 4, budget)
            .unwrap()
            .commit(now, |_, _| false)
            .is_none()
    );
    output.request(now, Some(0), true, end).unwrap();
    let delta = inter(1, [7; 3], Ok((32, 32)));
    output.push(now, picture(0, 2, Some(2), delta)).unwrap();
    let chosen = output
        .prepare(now, 4, budget)
        .unwrap()
        .commit(now, |_, _| true)
        .unwrap();
    assert_eq!(chosen.picture.number, 2);
}

#[test]
fn resized_continuations_obey_both_edge_limits_without_becoming_entries() {
    use crate::media::independent::{Codec, Configuration};

    // INTER prefix with all three found_ref bits clear, explicit 1280x720
    // coded size and render_and_frame_size_different clear.
    let packet = [0x4c, 0x86, 0, 0x40, 0x90, 0x02, 0x7f, 0x81, 0x67, 0x80, 0];
    // Same coded size with a separate 1920x1080 render size.
    let rendered = [&packet[..9], &[0xc1, 0xdf, 0xc1, 0x0d, 0xc0, 0]].concat();
    let max_render = [&packet[..9], &[0xff, 0xff, 0xff, 0xff, 0xc0, 0]].concat();
    for expected in [None, Some(false)] {
        let adapt = |packet: &[u8], width, height| {
            let codec = Codec::Vp9 { width, height };
            let mut state = Configuration::default();
            let mut key = [&[12][..], KEY].concat();
            key[8] = 0x2b; // 704 pixels high, below both height limits
            codec
                .adapt(
                    &mut state,
                    [(key.as_slice(), true)],
                    expected.map(|_| true),
                    64,
                    PacketBudget::new(64).unwrap(),
                )
                .unwrap();
            codec.adapt(
                &mut state,
                [(packet, true)],
                expected,
                64,
                PacketBudget::new(64).unwrap(),
            )
        };
        for input in [
            packet.as_slice(),
            rendered.as_slice(),
            max_render.as_slice(),
        ] {
            assert!(adapt(input, 1279, 720).is_none());
            assert!(adapt(input, 1280, 719).is_none());
            let (entry, packets) = adapt(input, 1280, 720).unwrap();
            assert!(!entry);
            assert_eq!(packets, [Bytes::copy_from_slice(input)]);
        }
    }
    let ss = [&[0xce, 1, 0x10, 5, 0, 2, 0xd0][..], &packet[1..]].concat();
    assert!(Frame::inspect([(ss.as_slice(), true)], 64).is_some());
    let mut conflicting = ss;
    conflicting[4] = 1;
    assert!(Frame::inspect([(conflicting.as_slice(), true)], 64).is_none());
}

#[test]
fn reject_contradictory_headers_and_unsupported_frames() {
    let accepts = |descriptor: &[u8], data: &[u8], marker| {
        let packet = [descriptor, data].concat();
        Frame::inspect([(packet.as_slice(), marker)], 64).is_some()
    };
    for header in [
        &[0x0c][..],
        &[0x2c, 2, 0],
        &[0x2c, 1, 0],
        &[0x8e, 1, 0x20],
        &[0x1c],
        &[0x08],
        &[0x04],
    ] {
        assert!(!accepts(header, INTER, true));
    }
    for header in [
        &[0x2c, 2, 0][..],
        &[0x2c, 1, 0],
        &[0x8e, 1, 0x20],
        &[0x1c],
        &[0x08],
        &[0x04],
        &[0x4c],
    ] {
        assert!(!accepts(header, KEY, true));
    }
    assert!(!accepts(&[12], KEY, false));
    for (i, byte) in [
        (0, 0x80),
        (0, 0x8a),
        (0, 0xa2),
        (0, 0xc2),
        (1, 0),
        (4, 0xe0),
    ] {
        let mut data = KEY.to_vec();
        data[i] = byte;
        assert!(!accepts(&[12], &data, true));
    }
    for n in 0..10 {
        assert!(!accepts(&[12], &KEY[..n], true));
    }
    assert!(!accepts(&[12], &[KEY, &[0xc1, 1, 2, 0xc1]].concat(), true));
}
