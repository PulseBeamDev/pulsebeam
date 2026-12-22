use super::*;
use crate::fabric::{Extension, Header};

#[test]
fn peer_binding_carries_source_gaps_without_spending_a_hop_sequence() {
    let route = MediaBinding::new(Profile::H264, 0, NonZeroU32::MIN, 0).unwrap();
    let mut out = [0; 64];
    for (n, sequence) in [(100, 800), (102, 801), (101, 802)] {
        let image = FabricPacket::new(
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
        let len = route.write(sequence, &image, &mut out).unwrap();
        assert_eq!(len, 25);
        let (hop, received) = route.decode(&out[..len]).unwrap();
        assert_eq!(hop, sequence);
        assert_eq!(received.header(), image.header());
        assert_eq!(received.wan_received_bytes().unwrap().get(), 41);
        assert_eq!(received.payload(), image.payload());
    }
}

#[test]
fn described_input_requires_verified_target_count() {
    let route = MediaBinding::new(Profile::Opus, 1, NonZeroU32::MIN, 4).unwrap();
    let image = FabricPacket::new(
        Header {
            position: 42u32.into(),
            timestamp: 42,
            marker: true,
            profile: Profile::Opus,
        },
        &[Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &[0xc0, 0, 42, 0x22, 0x60],
        }],
        [0xf8],
    )
    .unwrap();
    let mut out = [0; 64];
    assert_eq!(
        route.write(800, &image, &mut out),
        Err(WireError::ExtensionValue)
    );
    let image = image.with_target_count(3).unwrap();
    assert_eq!(
        route.write(800, &image, &mut out[..32]),
        Err(WireError::OutputTooSmall)
    );
    let len = route.write(800, &image, &mut out).unwrap();
    let (_, decoded) = route.decode(&out[..len]).unwrap();
    assert_eq!(decoded.dependencies(), image.dependencies());
    assert_eq!(decoded.payload(), image.payload());
}
