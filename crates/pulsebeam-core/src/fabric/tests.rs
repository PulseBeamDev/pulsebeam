#![allow(
    clippy::unwrap_used,
    reason = "fixture assertions establish construction invariants"
)]

use super::*;
use ExtensionKind::*;
use Profile::*;

#[test]
fn source_content_includes_timestamp_and_full_position() {
    let header = Header {
        profile: H264,
        marker: true,
        position: 55u32.into(),
        timestamp: 99,
    };
    let packet = FabricPacket::new(header, &[], [42]).unwrap();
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
    let later_cycle = FabricPacket::new(
        Header {
            position: canonical::Position::new((1 << 32) + 55).unwrap(),
            ..header
        },
        &[],
        [42],
    )
    .unwrap();
    assert!(!packet.same_content(&later_cycle));
}

#[test]
fn only_verified_dependency_metadata_crosses_the_peer_boundary() {
    use canonical::{Binding, Budget, Transmission};

    // The constructor sorts the reversed input before RTP projection.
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
    let mut rtp = [0xff; MAX_GCM_RTP_BYTES];
    for (profile, permitted) in [
        (Opus, 0b0000_0111),
        (Opaque, 0b0000_0011),
        (H264, 0b1111_1011),
        (Av1, 0b1111_1011),
    ] {
        let payload = &[0x65; 22][..];
        for position in [0xffff_ffff, 0x1_0000_0000, (1 << 48) - 1] {
            let header = Header {
                profile,
                marker: profile == Opaque || position % 2 == 0,
                position: crate::fabric::canonical::Position::new(position).unwrap(),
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
                    assert!(source.extensions().eq(expected.iter().copied()));
                    let described = mask & 1 != 0;
                    let source = source
                        .with_target_count(if described { 3 } else { 0 })
                        .unwrap();
                    let binding = Binding {
                        profile,
                        primary: 1,
                        repair: None,
                    };
                    let tx = Transmission {
                        sequence: 800,
                        osn: None,
                    };
                    let len = binding
                        .write(Budget::MAX, source.original().unwrap(), tx, &mut rtp)
                        .unwrap();
                    let (image, received) = binding
                        .decode_owned(Budget::MAX, bytes::Bytes::copy_from_slice(&rtp[..len]))
                        .unwrap();
                    assert_eq!(received.sequence, 800);
                    assert_eq!(image.header(), header);
                    assert_eq!(image.payload(), payload);
                    assert_eq!(image.dependencies(), source.dependencies());
                    assert!(
                        image.extensions().eq(expected
                            .iter()
                            .copied()
                            .filter(|ext| ext.kind == DependencyDescriptor))
                    );
                    assert_eq!(
                        len + SRTP_GCM_TAG_BYTES,
                        Budget::MAX
                            .protected_len(source.dependencies().unwrap(), payload.len(), false)
                            .unwrap()
                    );
                }
            }
        }
    }
}

#[test]
fn rejects_invalid_source_extension_values_and_duplicate_kinds() {
    let header = Header {
        profile: H264,
        marker: false,
        position: 0u32.into(),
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
