use super::*;

// Main sequence and frame prefixes from the AV1 corpus. The matrix replays whole frames.
const SEQ: &[u8] = &[8, 0, 0, 0, 0x2d, 0x4c, 0x7f, 0xb3, 0xc0, 0x1a, 0, 0x80];
const KEY: &[u8] = &[0x30, 0x10, 0x4f, 0xb0, 0x3f, 0xff, 0xff, 0xc5];
const INTER: &[u8] = &[
    0x34, 0x40, 0x30, 0xc0, 0x40, 0xfd, 0xf8, 0x24, 0xb2, 0x0d, 0, 0xef,
];
const LIMITS: Limits = Limits {
    width: 1152,
    height: 720,
    level: 5,
    high_tier: false,
    ten_bit: false,
    monochrome: false,
};

fn aggregate() -> Vec<u8> {
    let mut input = vec![0x38, 1, 0x10, 12];
    input.extend_from_slice(SEQ);
    input.extend_from_slice(KEY);
    input
}

fn inspect(data: &[u8]) -> Option<Frame> {
    State::default().inspect([(data, true)], 256, LIMITS)
}

// Minimal Main sequence headers, 64x64, three-bit order hints. The first
// also signals three-bit frame IDs with two-bit reference deltas.
const IDS: &[u8] = &[0, 0, 0, 2, 0xaf, 0xff, 0xc0, 0, 0x82, 0, 0x10];
const HINTS: &[u8] = &[0, 0, 0, 2, 0xaf, 0xff, 0x80, 0x41, 0, 8];

fn check(state: State, sequence: Option<&[u8]>, body: &[u8]) -> Option<State> {
    let seq = sequence.map(|s| [&[0x18, 8][..], s].concat());
    let frame = [&[0x10, 0x30][..], body].concat();
    let packets = || {
        seq.iter()
            .map(|s| (s.as_slice(), false))
            .chain([(frame.as_slice(), true)])
    };
    let input = state.inspect(packets(), 256, LIMITS);
    let output = state.receive(packets(), sequence.is_some(), 256, LIMITS);
    assert_eq!(input.is_some(), output.is_some());
    output.map(|frame| frame.next_state())
}

fn prefix(write: impl FnOnce(&mut crate::dd::bits::BitWriter<'_>)) -> Vec<u8> {
    let mut data = vec![0; 32];
    let mut bits = crate::dd::bits::BitWriter::new(&mut data);
    write(&mut bits);
    bits.write_bits(0x55, 8).unwrap(); // coded data beyond the header prefix
    let length = bits.finish();
    data.truncate(length);
    data
}

// Level 2.0, max 1024x512, no order hints, superres enabled. The level
// constrains actual upscaled pictures, not the product of sequence maxima.
const RESIZE: &[u8] = &[0, 0, 0, 4, 0xc7, 0xff, 0xff, 0, 0x10, 2];

fn resized(key: bool, dimensions: Option<(u32, u32)>, last_slot: u32, superres: bool) -> Vec<u8> {
    prefix(|b| {
        if key {
            b.write_bits(0b000101, 6).unwrap(); // shown key with size override
        } else {
            b.write_bits(0b0011001000, 10).unwrap(); // inter with size override, primary 0
            b.write_bits(1, 8).unwrap(); // refresh only slot 0
            b.write_bits(0, 18).unwrap();
            b.write_bits(last_slot, 3).unwrap();
            if dimensions.is_some() {
                b.write_bits(0, 7).unwrap();
            } else {
                b.write_bit(true).unwrap(); // inherit from the first reference
            }
        }
        if let Some((width, height)) = dimensions {
            b.write_bits(width - 1, 10).unwrap();
            b.write_bits(height - 1, 9).unwrap();
        }
        b.write_bit(superres).unwrap();
        if superres {
            b.write_bits(7, 3).unwrap(); // denominator 16
        }
        if dimensions.is_some() {
            b.write_bit(false).unwrap(); // render at upscaled size
        }
    })
}

#[test]
fn limits_apply_to_upscaled_samples_and_minimum_coded_size() {
    for (width, height, superres, valid) in [
        (512, 288, false, true),
        (513, 288, false, false),
        (1024, 288, true, false),
        (31, 16, true, true),
        (30, 16, true, false),
        (32, 15, true, false),
    ] {
        let key = resized(true, Some((width, height)), 0, superres);
        assert_eq!(
            check(State::default(), Some(RESIZE), &key).is_some(),
            valid,
            "{width}x{height}"
        );
    }
    let mut undefined = RESIZE.to_vec();
    undefined[3] |= 2 << 3; // undefined level 2.2
    let key = resized(true, Some((512, 288)), 0, false);
    assert!(check(State::default(), Some(&undefined), &key).is_none());
}

#[test]
fn level_axes_and_inherited_render_limits_are_independent_of_luma_area() {
    // Level 2.0, 2049x1153 sequence maxima, no order hints, superres enabled.
    let seq = &[0x18, 8, 0, 0, 0, 5, 0xd4, 0, 0x48, 0, 1, 0, 0x20];
    let limits = Limits {
        width: 2049,
        height: 1153,
        ..LIMITS
    };
    for (width, height, valid) in [
        (2048u32, 16u32, true),
        (2049, 16, false),
        (16, 1152, true),
        (16, 1153, false),
    ] {
        let body = prefix(|b| {
            b.write_bits(0b000101, 6).unwrap();
            b.write_bits(width - 1, 12).unwrap();
            b.write_bits(height - 1, 11).unwrap();
            b.write_bits(0, 2).unwrap();
        });
        let frame = [&[0x10, 0x30][..], &body].concat();
        let packets = [(seq.as_slice(), false), (frame.as_slice(), true)];
        assert_eq!(
            State::default().inspect(packets, 256, limits).is_some(),
            valid
        );
        assert_eq!(
            State::default()
                .receive(packets, true, 256, limits)
                .is_some(),
            valid
        );
    }

    let body = prefix(|b| {
        b.write_bits(0b000101, 6).unwrap();
        b.write_bits(511, 10).unwrap();
        b.write_bits(287, 9).unwrap();
        b.write_bits(1, 2).unwrap(); // no superres, explicit render size
        b.write_bits(1151, 16).unwrap();
        b.write_bits(719, 16).unwrap();
    });
    let start = check(State::default(), Some(RESIZE), &body).unwrap();
    let delta = [&[0x10, 0x30][..], &resized(false, None, 0, false)].concat();
    let packets = [(delta.as_slice(), true)];
    assert!(start.receive(packets, false, 256, LIMITS).is_some());
    let narrower = Limits {
        width: 1151,
        ..LIMITS
    };
    assert!(start.receive(packets, false, 256, narrower).is_none());
}

#[test]
fn inherited_sizes_and_superres_must_scale_against_all_seven_references() {
    let entry = |w, h| {
        check(
            State::default(),
            Some(RESIZE),
            &resized(true, Some((w, h)), 0, false),
        )
        .unwrap()
    };
    let inter = |s, size, slot, sr| check(s, None, &resized(false, size, slot, sr));
    let start = entry(512, 288);
    assert!(inter(start, Some((255, 144)), 0, false).is_none());
    assert!(inter(start, Some((256, 143)), 0, false).is_none());
    let half = inter(start, Some((256, 144)), 0, false).unwrap();
    assert!(inter(half, None, 1, false).is_some());
    assert!(inter(half, None, 1, true).is_none());
    let quarter = inter(half, Some((128, 72)), 0, false).unwrap();
    assert!(inter(quarter, None, 0, false).is_some());
    assert!(inter(quarter, None, 1, false).is_none());
    let small = entry(16, 16);
    assert!(inter(small, Some((256, 256)), 0, false).is_some());
    assert!(inter(small, Some((257, 256)), 0, false).is_none());
    assert!(inter(small, Some((256, 257)), 0, false).is_none());
    // Refresh stores the upscaled width, not the coded width.
    let wide = inter(small, Some((512, 144)), 0, true).unwrap();
    assert!(inter(wide, Some((128, 72)), 0, false).is_none());
}

#[test]
fn frame_ids_track_the_previous_picture_and_each_live_reference_across_wrap() {
    let key = |id: u8| check(State::default(), Some(IDS), &[0x10 | id, 0, 0x55]).unwrap();
    let inter = |state, id, refresh, slot, delta: u32| {
        let body = prefix(|b| {
            b.write_bits(0b001100, 6).unwrap();
            b.write_bits(id, 3).unwrap();
            b.write_bits(0, 7).unwrap(); // no override, hint 0, primary 0
            b.write_bits(refresh, 8).unwrap();
            b.write_bit(false).unwrap();
            for _ in 0..7 {
                b.write_bits(slot, 3).unwrap();
                b.write_bits(delta - 1, 2).unwrap();
            }
            b.write_bit(false).unwrap();
        });
        check(state, None, &body)
    };
    let start = inter(key(7), 0, 0xff, 0, 1).unwrap();
    assert!(inter(start, 0, 0, 0, 1).is_none());
    assert!(inter(start, 4, 0, 0, 4).is_none());
    assert!(inter(start, 3, 0, 0, 2).is_none());
    let no_refresh = inter(start, 3, 0, 0, 3).unwrap();
    assert!(inter(no_refresh, 2, 0, 0, 2).is_none());
    let three = inter(start, 3, 2, 0, 3).unwrap();
    let five = inter(three, 5, 2, 1, 2).unwrap();
    let seven = inter(five, 7, 2, 1, 2).unwrap();
    // Slot 0 expired at ID 5; a modular match must not revive it.
    assert!(inter(seven, 1, 0, 0, 1).is_none());
    assert!(inter(seven, 1, 0, 1, 2).is_some());
}

#[test]
fn resilient_hint_loss_persists_until_refresh_including_short_references() {
    let key = check(State::default(), Some(HINTS), &[0x10, 0, 0x55]).unwrap();
    let inter = |state, hint, mismatch, refresh, short, slot| {
        let body = prefix(|b| {
            b.write_bits(0x1c, 7).unwrap(); // shown resilient inter, no override
            b.write_bits(hint, 3).unwrap();
            b.write_bits(refresh, 8).unwrap();
            b.write_bits(u32::from(mismatch), 24).unwrap(); // final slot hint
            b.write_bit(short).unwrap();
            for _ in 0..if short { 2 } else { 7 } {
                b.write_bits(slot, 3).unwrap();
            }
            b.write_bit(false).unwrap();
        });
        check(state, None, &body)
    };
    assert!(inter(key, 1, false, 0, true, 0).is_some());
    assert!(inter(key, 0, false, 0, true, 0).is_none());
    assert!(inter(key, 1, true, 0, false, 7).is_none());
    let stale = inter(key, 1, true, 0, false, 0).unwrap();
    assert!(inter(stale, 2, false, 0, false, 7).is_none());
    // At equal hints LAST=GOLDEN=0 picks slot 7 for LAST2, not a substitute.
    assert!(inter(stale, 2, false, 0, true, 0).is_none());
    let restored = inter(stale, 0, false, 128, false, 0).unwrap();
    assert!(inter(restored, 1, false, 0, true, 0).is_some());
}

#[test]
fn discard_delimiter_and_rebuild_each_obu_across_two_payload_limits() {
    let input = aggregate();
    assert!(starts_frame(&input));
    assert!(!starts_frame(&[0x10, 0x30, 0x10]));
    let frame = inspect(&input).unwrap();
    assert!(frame.entry());
    let wire = frame.packetize(PacketBudget::new(6).unwrap()).unwrap();
    assert_eq!(
        wire.iter().map(|p| p[0]).collect::<Vec<_>>(),
        [0x58, 0xd0, 0x90, 0x50, 0x90]
    );
    let packets = || {
        wire.iter()
            .enumerate()
            .map(|(i, p)| (p.as_ref(), i + 1 == wire.len()))
    };
    let cold = State::default();
    assert!(cold.receive(packets(), false, 256, LIMITS).is_none());
    assert!(
        cold.receive(packets(), true, 256, Limits { level: 4, ..LIMITS })
            .is_none()
    );
    let received = cold.receive(packets(), true, 256, LIMITS).unwrap();
    let client = received.packetize(PacketBudget::new(100).unwrap()).unwrap();
    assert_eq!(client.len(), 2);
    assert_eq!(&client[0][1..], SEQ);
    assert_eq!(&client[1][1..], KEY);
    // Operating point zero requires an unextended frame OBU.
    let delta = [&[0x10, 0x30][..], &INTER[2..]].concat();
    assert!(inspect(&delta).is_none());
    let next = received
        .next_state()
        .receive([(delta.as_slice(), true)], false, 256, LIMITS)
        .unwrap();
    assert_eq!(
        next.packetize(PacketBudget::new(100).unwrap()).unwrap()[0],
        delta
    );
}

#[test]
fn temporal_extensions_match_the_operating_point_and_survive_both_legs() {
    let key = [&[0x10, 0x34, 0][..], &KEY[1..]].concat();
    let mut seq = [&[0x18][..], SEQ].concat();
    let start = |seq: &[u8], key: &[u8]| {
        let packets = [(seq, false), (key, true)];
        let input = State::default().inspect(packets, 256, LIMITS);
        let output = State::default().receive(packets, true, 256, LIMITS);
        assert_eq!(input.is_some(), output.is_some());
        output.map(|frame| frame.next_state())
    };
    assert!(start(&seq, &key).is_none());
    seq[3..5].copy_from_slice(&[1, 7]); // one spatial, three temporal layers
    assert!(start(&seq, &[&[0x10][..], KEY].concat()).is_none());
    let mut enhanced_key = key.clone();
    enhanced_key[2] = 0x20;
    assert!(start(&seq, &enhanced_key).is_none());
    let state = start(&seq, &key).unwrap();
    let inter = [&[0x10][..], INTER].concat();
    let frame = state
        .inspect([(inter.as_slice(), true)], 256, LIMITS)
        .unwrap();
    let wire = frame.packetize(PacketBudget::new(100).unwrap()).unwrap();
    let received = state
        .receive([(wire[0].as_ref(), true)], false, 256, LIMITS)
        .unwrap();
    assert_eq!(
        received.packetize(PacketBudget::new(100).unwrap()).unwrap()[0],
        inter
    );
}

#[test]
fn internal_lengths_must_match_and_disappear_on_the_normalized_leg() {
    let mut input = vec![0x28, 13, 10, 11];
    input.extend_from_slice(&SEQ[1..]);
    input.extend_from_slice(KEY);
    let wire = inspect(&input)
        .unwrap()
        .packetize(PacketBudget::new(64).unwrap())
        .unwrap();
    assert_eq!(&wire[0][1..], SEQ);
    input[3] = 12;
    assert!(inspect(&input).is_none());
    let mut sized = vec![0x18, 10, 11];
    sized.extend_from_slice(&SEQ[1..]);
    assert!(
        State::default()
            .receive(
                [(sized.as_slice(), false), (&wire[1], true)],
                true,
                256,
                LIMITS
            )
            .is_none()
    );
}

#[test]
fn reject_ambiguous_layouts_hidden_pictures_and_broken_fragments() {
    for (i, value) in [
        (0, 0x30),
        (0, 0xb8),
        (0, 0x78),
        (1, 0),
        (3, 127),
        (4, 0x28),
        (5, 0x20),
        (5, 8),
        (6, 1),
        (16, 0x18),
        (17, 0x80),
        (17, 0),
        (17, 0x30),
    ] {
        let mut altered = aggregate();
        altered[i] = value;
        assert!(inspect(&altered).is_none(), "byte {i} = {value}");
    }
    assert!(inspect(&[&[0x18][..], KEY].concat()).is_none());
    assert!(inspect(&[0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_none());
    let input = aggregate();
    let mut head = input[..19].to_vec();
    head[0] |= 64;
    let mut tail = [&[0x90][..], &input[19..]].concat();
    for (flags, valid) in [(0x90, true), (0x10, false), (0x98, false), (0xd0, false)] {
        tail[0] = flags;
        assert_eq!(
            State::default()
                .inspect(
                    [(head.as_slice(), false), (tail.as_slice(), true)],
                    256,
                    LIMITS
                )
                .is_some(),
            valid
        );
    }
}
