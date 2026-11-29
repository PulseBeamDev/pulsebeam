#![allow(
    clippy::unwrap_used,
    reason = "fixture assertions establish construction invariants"
)]

use super::*;
use ExtensionKind::*;
use Profile::*;

#[test]
fn source_content_ignores_hop_budget_but_not_timestamp() {
    let header = Header {
        profile: H264,
        marker: true,
        sequence: 55,
        timestamp: 99,
    };
    let packet = FabricPacket::new(header, &[], [42]).unwrap();
    assert!(
        packet
            .arrival_view(0)
            .unwrap()
            .same_content(&packet.arrival_view(6).unwrap())
    );
    let conflict = FabricPacket::new(
        Header {
            timestamp: 100,
            ..header
        },
        &[],
        [42],
    )
    .unwrap();
    assert!(!packet.same_content(&conflict));
}

#[test]
fn projections_preserve_every_legal_extension_subset() {
    use std::num::NonZeroU32;

    // Test the actual codecs after the constructor sorts reversed input.
    // Profile masks below are independent of the production registry lookup.
    let kinds = [
        DependencyDescriptor,
        AbsoluteCaptureTime,
        AudioLevel,
        VideoOrientation,
        VideoLayersAllocation,
        VideoContentType,
        ColorSpace,
        PlayoutDelay,
    ];
    let mut native = [0xff; packet::MAX_PACKET_BYTES];
    let mut rtp = [0xff; MAX_WAN_RTP_BYTES];
    for (profile, permitted) in [
        (Opus, 0b0000_0111),
        (Data, 0b0000_0011),
        (H264, 0b1111_1011),
        (Av1, 0b1111_1011),
        (Vp8, 0b1111_1011),
        (Vp9, 0b1111_1011),
    ] {
        let offer = packet::Offer::current(profile, 0);
        let agreement = packet::Agreement::negotiate(profile, offer, offer).unwrap();
        assert_eq!(agreement.extension_mask(), permitted << 2);
        let payload = &[0x65; 22][..];
        for position in [0xffff_ffff, 0x1_0000_0000, u64::MAX] {
            let header = Header {
                profile,
                marker: position % 2 == 0,
                sequence: u32::try_from(position & u64::from(u32::MAX)).unwrap(),
                timestamp: 0xf234_5678,
            };
            for dd in [16, 17] {
                let values: [&[u8]; 8] = [
                    &[0xe0; 17][..dd],
                    &[0xca; 16],
                    &[0xaa],
                    &[0x0f],
                    &[0],
                    &[1],
                    &[0; 4],
                    &[0, 0, 1],
                ];
                for mask in 0..=permitted {
                    if mask & !permitted != 0 {
                        continue;
                    }
                    let mut expected = kinds
                        .iter()
                        .zip(values)
                        .enumerate()
                        .filter_map(|(i, (&kind, value))| {
                            (mask & (1 << i) != 0).then_some(Extension { kind, value })
                        })
                        .collect::<Vec<_>>();
                    expected.reverse();
                    let source = FabricPacket::new(header, &expected, payload).unwrap();
                    expected.reverse();
                    let two = dd == 17 && mask & 1 != 0;
                    let width = if two { 2_u8 } else { 1 };
                    let metadata: usize = expected
                        .iter()
                        .map(|ext| usize::from(width) + ext.value.len())
                        .sum();
                    let native_len = agreement.write(&source, &mut native).unwrap();
                    assert_eq!(native_len, 12 + metadata + payload.len());
                    assert_eq!(native[1], u8::from(header.marker) + if two { 2 } else { 0 });
                    let decoded = agreement.decode(&native[..native_len]).unwrap();
                    assert_eq!(decoded.header(), header);
                    assert_eq!(decoded.payload(), payload);
                    assert!(decoded.extensions().eq(expected.iter().copied()));

                    let window = wan::Window::new(
                        profile,
                        wan::Window::start_for(position),
                        width,
                        NonZeroU32::MIN,
                        mask << 2,
                    )
                    .unwrap();
                    let len = window.write(position, &decoded, &mut rtp).unwrap();
                    assert_eq!(rtp[0], if mask == 0 { 0x80 } else { 0x90 });
                    assert_eq!(rtp[1], if header.marker { 0xe6 } else { 0x66 });
                    if mask != 0 {
                        let rtp_profile = if two { [0x10, 0] } else { [0xbe, 0xde] };
                        let words = metadata.div_ceil(4);
                        assert_eq!(rtp[12..14], rtp_profile);
                        assert_eq!(rtp[14..16], u16::try_from(words).unwrap().to_be_bytes());
                        assert_eq!(rtp[16..16 + metadata], native[12..12 + metadata]);
                        assert!(
                            rtp[16 + metadata..16 + 4 * words]
                                .iter()
                                .all(|byte| *byte == 0)
                        );
                        assert_eq!(len, 16 + 4 * words + payload.len());
                    } else {
                        assert_eq!(len, 12 + payload.len());
                    }
                    let (received, image) = window.decode(&rtp[..len]).unwrap();
                    assert_eq!(received, position);
                    assert!(image.same_content(&decoded));
                    assert_eq!(image.remaining_hops(), 6);
                }
            }
        }
    }
}

#[test]
fn both_decoders_reject_duplicate_or_descending_ids_in_both_forms() {
    use std::num::NonZeroU32;

    let offer = packet::Offer::current(Data, 0);
    let agreement = packet::Agreement::negotiate(Data, offer, offer).unwrap();
    let window = wan::Window::new(Data, 0, 3, NonZeroU32::MIN, 0x000c).unwrap();
    for (two, block) in [
        (false, &[0x22, 0, 0, 0, 0x22, 0, 0, 0][..]),
        (false, &[0x37, 0, 0, 0, 0, 0, 0, 0, 0, 0x22, 0, 0, 0][..]),
        (
            true,
            &[2, 17]
                .into_iter()
                .chain([0; 17])
                .chain([2, 3, 0, 0, 0])
                .collect::<Vec<_>>(),
        ),
        (
            true,
            &[3, 8]
                .into_iter()
                .chain([0; 8])
                .chain([2, 17])
                .chain([0; 17])
                .collect::<Vec<_>>(),
        ),
        // An otherwise valid short DD is non-minimal in DATA, not in media.
        (true, &[2, 3, 0, 0, 0][..]),
    ] {
        let mut native = vec![99, if two { 2 } else { 0 }, 0, 0, 0, 0, 0, 0, 0, 0];
        native.extend(u16::try_from(block.len()).unwrap().to_be_bytes());
        native.extend_from_slice(block);
        native.extend([0; 22]);
        assert_eq!(agreement.decode(&native), Err(WireError::ExtensionLayout));

        let words = block.len().div_ceil(4);
        let mut rtp = vec![0x90, 0x66, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        rtp.extend(if two { [0x10, 0] } else { [0xbe, 0xde] });
        rtp.extend(u16::try_from(words).unwrap().to_be_bytes());
        rtp.extend_from_slice(block);
        rtp.resize(16 + words * 4 + 22, 0);
        assert_eq!(window.decode(&rtp), Err(WireError::ExtensionLayout));
    }
}

#[test]
fn rejects_invalid_source_extension_values_and_duplicate_kinds() {
    let header = Header {
        profile: H264,
        marker: false,
        sequence: 0,
        timestamp: 0,
    };
    for (kind, value) in [
        (DependencyDescriptor, &[0; 2][..]),
        (AbsoluteCaptureTime, &[0; 9][..]),
        (VideoOrientation, &[0x10][..]),
        (VideoLayersAllocation, &[0x01, 0, 0x80][..]), // incomplete LEB128
        (VideoLayersAllocation, &[0x01, 0, 0, 0, 0][..]), // incomplete geometry
        (VideoLayersAllocation, &[0xc1, 0, 0][..]),    // stream index out of range
        (
            VideoLayersAllocation,
            &[1, 0, 0x80, 0x80, 0x80, 0x80, 0x10][..],
        ), // bitrate overflow
        (
            VideoLayersAllocation,
            &[1, 0, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0][..],
        ), // ninth LEB128 byte
        (VideoContentType, &[0x02][..]),
        (ColorSpace, &[0; 26][..]),
        (PlayoutDelay, &[0x01, 0, 0][..]),
    ] {
        assert_eq!(
            FabricPacket::new(header, &[Extension { kind, value }], [1]),
            Err(WireError::ExtensionValue)
        );
    }
    let same = Extension {
        kind: VideoOrientation,
        value: &[0],
    };
    assert_eq!(
        FabricPacket::new(header, &[same, same], [1]),
        Err(WireError::ExtensionLayout)
    );
    assert_eq!(
        FabricPacket::new(header, &[], []),
        Err(WireError::PayloadLength)
    );
}
