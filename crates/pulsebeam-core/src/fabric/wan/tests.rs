use std::num::NonZeroU16;

use super::*;
use crate::fabric::Extension;

const H264: [u8; 17] = [3, 2, 1, 2, 0, 0, 0, 0, 0, 1, 0x80, 0, 3, 5, 6, 7, 8];
const LIVE: [u8; 14] = [0x80, 0xe1, 0x80, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0x65, 0x88];

#[test]
fn live_packet_matches_literal_layout_and_uses_installed_position() {
    let window = Window::from_tuple(H264, 0).unwrap();
    let header = Header {
        profile: Profile::H264,
        marker: true,
        sequence: 0x18000,
        timestamp: 0x0102_0304,
    };
    let packet = FabricPacket::new(header, &[], [0x65, 0x88]).unwrap();
    let mut bytes = [0xff; 14];
    assert_eq!(window.write(0x18000, &packet, &mut bytes), Ok(14));
    assert_eq!(bytes, LIVE);
    let (position, decoded) = window.decode(&LIVE).unwrap();
    assert_eq!(position, 0x18000);
    assert!(decoded.same_content(&packet.as_view()));
    assert_eq!(window.position(0xffff), Ok(0x1ffff));
    assert_eq!(window.position(0), Err(WireError::Window));
    let mut next = H264;
    next[9..12].copy_from_slice(&[2, 0, 0]);
    next[16] = 9;
    let next = Window::from_tuple(next, 0).unwrap();
    assert_eq!(next.position(0), Ok(0x20000));
    assert_eq!(next.decode(&LIVE), Err(WireError::RouteKey));
}

#[test]
fn historical_core_extension_is_not_admitted() {
    let window = Window::from_tuple(H264, 1 << 2).unwrap();
    let legacy = [
        0x90, 0xe1, 0x80, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0xbe, 0xde, 0, 2, 0x16, 1, 2, 3, 4, 0, 1,
        0xc0, 0x65, 0x88,
    ];
    assert!(window.decode(&legacy).is_err());
}

#[test]
fn media_keeps_both_extension_forms_and_minimum_padding() {
    let window = Window::from_tuple(H264, 1 << 2).unwrap();
    for (block, expected_form) in [
        (&[0xbe, 0xde, 0, 1, 0x22, 0xc0, 0, 0][..], Form::One),
        (&[0x10, 0, 0, 2, 2, 3, 0xc0, 0, 0, 0, 0, 0][..], Form::Two),
    ] {
        let mut bytes = LIVE[..12].to_vec();
        bytes[0] = 0x90;
        bytes.extend_from_slice(block);
        bytes.extend_from_slice(&LIVE[12..]);
        let (position, decoded) = window.decode(&bytes).unwrap();
        assert_eq!(decoded.form, expected_form);
        let fresh = FabricPacket::pack(
            decoded.header(),
            &[Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: &[0xc0, 0, 0],
            }],
            decoded.payload(),
            Some(expected_form),
        )
        .unwrap();
        assert!(decoded.same_content(&fresh.as_view()));
        assert!(decoded.extensions().eq([Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &[0xc0, 0, 0],
        }]));
        let mut next = [0; 26];
        let len = window.write(position, &decoded, &mut next).unwrap();
        assert_eq!(next[..len], bytes);
        bytes[11] = 9;
        assert_eq!(window.decode(&bytes), Err(WireError::RouteKey));
    }
}

#[test]
fn selected_omission_run_is_not_part_of_the_fabric_image() {
    for (profile, marked_pt) in [(Profile::Vp9, 0xe5), (Profile::H264, 0xe1)] {
        check_omission_run(profile, marked_pt);
    }
}

fn check_omission_run(profile: Profile, marked_pt: u8) {
    let ssrc = NonZeroU32::new(0x0506_0708).unwrap();
    let window = Window::new(profile, 0x18000, 3, ssrc, 1 << 2).unwrap();
    let position = 0x18002;
    let header = Header {
        profile,
        marker: true,
        sequence: low32(position),
        timestamp: 0x0102_0304,
    };
    for (form, expected) in [
        (
            Form::One,
            [0xbe, 0xde, 0, 2, 0x22, 0xc0, 0, 0, 0xa0, 2, 0, 0],
        ),
        (Form::Two, [0x10, 0, 0, 2, 2, 3, 0xc0, 0, 0, 10, 1, 2]),
    ] {
        let packet = FabricPacket::pack(
            header,
            &[Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: &[0xc0, 0, 0],
            }],
            [0x65, 0x88],
            Some(form),
        )
        .unwrap();
        let run = OmissionRun::new(2).unwrap();
        let mut bytes = [0; 26];
        assert_eq!(
            window.write_projected(position, &packet, run, &mut bytes),
            Ok(26)
        );
        assert_eq!(
            Window::protected_len(&packet, Some(run)),
            Ok(26 + GCM_TAG_BYTES)
        );
        assert_eq!(
            bytes[..12],
            [0x90, marked_pt, 0x80, 2, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(bytes[12..24], expected);
        assert!(window.decode(&bytes).is_err());
        let (decoded_position, decoded, omission) = window.decode_projected(&bytes).unwrap();
        assert_eq!(decoded_position, position);
        assert!(decoded.same_content(&packet.as_view()));
        assert_eq!(
            omission.and_then(|run| run.positions(position)),
            Some(0x18000..position)
        );
        let count = if form == Form::One { 21 } else { 23 };
        for invalid in [0, OmissionRun::MAX + 1] {
            bytes[count] = invalid;
            assert!(window.decode_projected(&bytes).is_err());
        }
        bytes[count] = 3;
        assert!(matches!(
            window.decode_projected(&bytes),
            Err(WireError::Window)
        ));
        let mut ordinary = [0; 26];
        let len = window.write(position, &packet, &mut ordinary).unwrap();
        assert_eq!(
            Window::protected_len(&packet, None),
            Ok(len + GCM_TAG_BYTES)
        );
        assert!(
            window
                .decode_projected(&ordinary[..len])
                .unwrap()
                .2
                .is_none()
        );
        let vp8 = Window::new(Profile::Vp8, 0x18000, 3, ssrc, 1 << 2).unwrap();
        bytes[count] = 2;
        assert!(vp8.decode_projected(&bytes).is_err());
    }
}

#[test]
fn projected_carrier_cannot_exceed_the_plaintext_budget() {
    let window = Window::new(Profile::Vp9, 0, 1, NonZeroU32::MIN, 1 << 2).unwrap();
    let packet = FabricPacket::pack(
        Header {
            profile: Profile::Vp9,
            marker: true,
            sequence: 1,
            timestamp: 0,
        },
        &[Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &[0xc0, 0, 0],
        }],
        [1; MAX_WAN_RTP_BYTES - 20],
        Some(Form::One),
    )
    .unwrap();
    let mut bytes = [0; MAX_WAN_RTP_BYTES];
    assert_eq!(window.write(1, &packet, &mut bytes), Ok(MAX_WAN_RTP_BYTES));
    assert_eq!(
        window.write_projected(1, &packet, OmissionRun::new(1).unwrap(), &mut bytes),
        Err(WireError::Oversize)
    );
}

#[test]
fn protected_wan_primary_can_grow_within_the_path_envelope() {
    let window = Window::new(Profile::Opus, 0, 0, NonZeroU32::new(11).unwrap(), 0).unwrap();
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Opus,
            marker: false,
            sequence: 1,
            timestamp: 960,
        },
        &[],
        [0xf8, 0xff, 0xfe],
    )
    .unwrap();
    let mut out = [0; 64];
    let packet = packet.with_source_protected_bytes(NonZeroU16::new(30).unwrap());
    assert_eq!(window.write(1, &packet, &mut out), Ok(15));
}

#[test]
fn timing_revision_does_not_restore_the_retired_opus_budget_extension() {
    let window = Window::new(Profile::Opus, 0, 3, NonZeroU32::new(11).unwrap(), 1 << 4).unwrap();
    let tuple = window.to_tuple();
    assert_eq!(Window::from_tuple(tuple, window.emission()), Ok(window));
    assert_eq!(
        Window::from_tuple(tuple, window.emission() | (1 << 10)),
        Err(WireError::Window)
    );
}

#[test]
fn accepts_through_envelope_and_rejects_next_byte() {
    for (profile, cap) in [
        (Profile::H264, MAX_WAN_RTP_BYTES),
        (Profile::Data, MAX_WAN_RTP_BYTES - 2),
    ] {
        check_envelope(profile, cap);
    }
}

fn check_envelope(profile: Profile, cap: usize) {
    let window = Window::new(profile, 0x18000, 0, NonZeroU32::new(0x0506070b).unwrap(), 0).unwrap();
    let base = [
        0x80,
        window.payload_types()[0],
        0x80,
        0,
        1,
        2,
        3,
        4,
        5,
        6,
        7,
        0x0b,
    ];
    for (len, seq_low) in [(cap - 1, 0), (cap, 1), (cap + 1, 2)] {
        let mut image = base.to_vec();
        image[3] = seq_low;
        image.resize(len, 0x61);
        if len > cap {
            assert_eq!(window.decode(&image), Err(WireError::Oversize));
            let header = Header {
                sequence: 0x18002,
                profile,
                marker: false,
                timestamp: 0,
            };
            let packet = FabricPacket::new(header, &[], &image[12..]).unwrap();
            let mut out = [0; MAX_WAN_RTP_BYTES + 1];
            assert_eq!(
                window.write(0x18002, &packet, &mut out),
                Err(WireError::Oversize)
            );
        } else {
            let (position, packet) = window.decode(&image).unwrap();
            assert_eq!(packet.wan_plaintext_len(), len);
            assert_eq!(
                Window::protected_len(&packet, None),
                Ok(len + GCM_TAG_BYTES)
            );
            let mut out = [0; MAX_WAN_RTP_BYTES];
            assert_eq!(window.write(position, &packet, &mut out), Ok(len));
            let repair_label = NonZeroU32::new(12).unwrap();
            let repair = window.repair_window(position, repair_label).unwrap();
            let mut repaired = [0; MAX_WAN_RTP_BYTES];
            assert_eq!(repair.write(position, &packet, &mut repaired), Ok(len));

            assert_eq!(out[..len], image);
            image[8..12].copy_from_slice(&repair_label.get().to_be_bytes());
            assert_eq!(repaired[..len], image);
            assert_eq!(repair.decode(&repaired[..len]), window.decode(&out[..len]));
        }
    }
}

#[test]
fn each_profile_has_a_fixed_mux_safe_primary_and_rtx_mapping() {
    for (profile, id, primary, rtx) in [
        (Profile::Opus, 1, 96, 104),
        (Profile::H264, 2, 97, 105),
        (Profile::Av1, 3, 98, 106),
        (Profile::Data, 4, 99, 107),
        (Profile::Vp8, 5, 100, 108),
        (Profile::Vp9, 6, 101, 109),
    ] {
        let mut tuple = H264;
        tuple[3] = id;
        let window = Window::from_tuple(tuple, 0).unwrap();
        assert_eq!(window.to_tuple(), tuple);
        assert_eq!(window.payload_types(), [primary, rtx]);
        for marker in [0, 0x80] {
            let mut wire = LIVE;
            wire[1] = primary | marker;
            let (position, packet) = window.decode(&wire).unwrap();
            assert_eq!(packet.header().profile, profile);
            assert_eq!(packet.header().marker, marker != 0);
            let mut out = [0xff; LIVE.len()];
            assert_eq!(window.write(position, &packet, &mut out), Ok(LIVE.len()));
            assert_eq!(out, wire);
            wire[1] = rtx | marker;
            assert_eq!(window.decode(&wire), Err(WireError::PayloadType));
        }
    }
}

#[test]
fn window_and_packet_reject_unselected_or_malformed_wire() {
    for (at, value) in [(0, 2), (1, 1), (2, 0), (2, 2), (11, 1), (12, 4)] {
        let mut tuple = H264;
        tuple[at] = value;
        assert_eq!(Window::from_tuple(tuple, 0), Err(WireError::Window));
    }
    let window = Window::from_tuple(H264, 1 << 2).unwrap();
    for (at, value, error) in [
        (0, 0xa0, WireError::Header),
        (0, 0x81, WireError::Header),
        (1, 95, WireError::PayloadType),
        (1, 104, WireError::PayloadType),
        (1, 103, WireError::PayloadType),
        (2, 0, WireError::Window),
    ] {
        let mut packet = LIVE;
        packet[at] = value;
        assert_eq!(window.decode(&packet), Err(error));
    }
    for block in [
        &[0xbe, 0xde, 0, 1, 0x12, 0xc0, 0, 0][..],
        &[0x10, 1, 0, 1, 2, 2, 0xc0, 0][..],
        &[0xbe, 0xde, 0, 2, 0x22, 0xc0, 0, 0][..],
        &[0xbe, 0xde, 0, 1, 0, 0, 0, 0][..],
        &[0xbe, 0xde, 0, 2, 0x22, 0xc0, 0, 0, 0x22, 0xc0, 0, 0][..],
        &[0xbe, 0xde, 0, 2, 0x22, 0xc0, 0, 0, 0, 0, 0, 0][..],
    ] {
        let mut bytes = LIVE[..12].to_vec();
        bytes[0] = 0x90;
        bytes.extend_from_slice(block);
        assert_eq!(window.decode(&bytes), Err(WireError::ExtensionLayout));
    }
}
