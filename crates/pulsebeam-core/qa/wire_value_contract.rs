#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "bounded, test-only wire oracles"
)]

#[path = "../src/dd/bits.rs"]
mod bits;
#[path = "../src/vla/tests/native_fixture.rs"]
mod native_fixture;

use bits::{BitReader, BitWriter};
use pulsebeam_auth::identity::{decode_uuid, encode_uuid};
use pulsebeam_core::identity::ConnectionId;
use pulsebeam_core::vla::{
    MAX_VLA_LEN, ResolutionAndFramerate, SimulcastStreamAllocation, SpatialLayerAllocation,
    TemporalLayerAllocation, VideoLayersAllocation,
};

use str0m::rtp::{ExtensionSerializer, ExtensionValues, vla as native};
use uuid::Uuid;

fn prefix<const N: usize>(input: &[u8]) -> [u8; N] {
    let mut bytes = [0; N];
    for (dst, src) in bytes.iter_mut().zip(input) {
        *dst = *src;
    }
    bytes
}

fn uuid_values(mut bytes: [u8; 16]) {
    let uuid = Uuid::from_bytes(bytes);
    assert_eq!(decode_uuid(&encode_uuid(uuid)), Ok(uuid));
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let connection = ConnectionId::from_bytes(bytes);
    let decoded: ConnectionId = connection.as_str().parse().unwrap();
    assert_eq!(decoded.as_bytes(), &bytes);
}

fn bit_fields_match(input: &[u8], expected_max_width: u32) -> bool {
    let fields = input.chunks(5).take(23).map(|chunk| {
        let [width, a, b, c, d] = prefix(chunk);
        let width = u32::from(width % 33);
        let mask = u32::MAX.checked_shr(32 - width).unwrap_or(0);
        (width, u32::from_be_bytes([a, b, c, d]) & mask)
    });
    let mut written = [0xff; 92];
    let mut writer = BitWriter::new(&mut written);
    let mut reference = Vec::new();
    for (width, value) in fields.clone() {
        writer.write_bits(value, width).unwrap();
        // A per-bit, MSB-first reference independent of the production chunking.
        reference.extend(
            (0..width.min(expected_max_width))
                .rev()
                .map(|bit| (value >> bit) & 1 != 0),
        );
        if writer.bits_written() != reference.len() {
            return false;
        }
    }
    let length = writer.finish();
    let expected: Vec<_> = reference
        .chunks(8)
        .map(|bits| {
            bits.iter()
                .enumerate()
                .fold(0, |byte, (i, &bit)| byte | (u8::from(bit) << (7 - i)))
        })
        .collect();
    if written[..length] != expected {
        return false;
    }

    let mut reader = BitReader::new(&expected);
    let mut offset = 0;
    for (width, value) in fields {
        offset += width as usize;
        if reader.read_bits(width) != Ok(value) || reader.bits_read() != offset {
            return false;
        }
    }
    true
}

fn bit_reader_operations(input: &[u8]) {
    let (ops, bytes) = input.split_at((input.len() / 2).min(39));
    let bytes = &bytes[..bytes.len().min(63)];
    let mut reader = BitReader::new(bytes);
    for &op in ops {
        let width = u32::from((op >> 1) % 33);
        let start = reader.bits_read();
        if op & 1 == 0 {
            let advanced = if reader.read_bits(width).is_ok() {
                width as usize
            } else {
                0
            };
            assert_eq!(reader.bits_read(), start + advanced);
        } else if let Ok(value) = reader.read_ns(width.max(1)) {
            assert!(value < width.max(1));
        }
        assert!(reader.bits_read() <= bytes.len() * 8);
    }
}

fn vla_wire_values(wire: &[u8]) {
    if let Ok(value) = VideoLayersAllocation::parse(wire) {
        assert!(wire.len() <= MAX_VLA_LEN);
        assert!(value.simulcast_streams.len() <= 4);
        for stream in value.simulcast_streams {
            assert!(stream.spatial_layers.len() <= 4);
            for spatial in stream.spatial_layers {
                assert!(spatial.temporal_layers.len() <= 4);
                for temporal in spatial.temporal_layers {
                    assert!(u32::try_from(temporal.cumulative_kbps).is_ok());
                }
                if let Some(size) = spatial.resolution_and_framerate {
                    assert!((1..=65536).contains(&size.width));
                    assert!((1..=65536).contains(&size.height));
                }
            }
        }
    }
}

fn native_vla_values(input: [u8; 7]) {
    let [mask, streams, current, layers, base_hi, base_lo, dimensions] = input;
    let mask = mask % 15 + 1;
    let streams = streams % 4 + 1;
    let layers = layers % 4 + 1;
    let base = u16::from_be_bytes([base_hi, base_lo]) % 4001;
    // The old native writer misencodes explicit masks for 3+ streams.
    // The authored SPARSE fixture independently covers explicit masks.
    let allocation = native::VideoLayersAllocation {
        current_simulcast_stream_index: (current % 4).min(streams - 1),
        simulcast_streams: (0..streams)
            .map(|stream| native::SimulcastStreamAllocation {
                spatial_layers: (0..u8::BITS - mask.leading_zeros())
                    .map(|spatial| {
                        let active = mask & (1 << spatial) != 0;
                        let count = (u32::from(layers) + spatial + u32::from(stream)) % 4 + 1;
                        native::SpatialLayerAllocation {
                            temporal_layers: if active {
                                (1..=count)
                                    .map(|temporal| native::TemporalLayerAllocation {
                                        cumulative_kbps: u64::from(base) * u64::from(temporal),
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            },
                            resolution_and_framerate: (active && dimensions & 1 != 0).then_some(
                                native::ResolutionAndFramerate {
                                    width: 640,
                                    height: 360,
                                    framerate: 30,
                                },
                            ),
                        }
                    })
                    .collect(),
            })
            .collect(),
    };
    let expected = native_fixture::from_native(&allocation);
    let mut values = ExtensionValues::default();
    values.user_values.set(allocation);
    let mut bytes = [0; MAX_VLA_LEN];
    let length = native::Serializer.write_to(&mut bytes, &values);
    let wire = &bytes[..length];
    assert_eq!(VideoLayersAllocation::parse(wire), Ok(expected));
    vla_wire_values(wire);
}

fn core_value_predicates(family: u8, bytes: &[u8]) {
    match family % 3 {
        0 => uuid_values(prefix(bytes)),
        1 => {
            assert!(bit_fields_match(bytes, 32), "bit width/offset wire oracle");
            bit_reader_operations(bytes);
        }
        _ => {
            vla_wire_values(bytes);
            native_vla_values(prefix(bytes));
        }
    }
}

#[test]
fn generated_wire_values() {
    bolero::check!()
        .with_iterations(768)
        .with_max_len(301)
        .for_each(|input| {
            if let Some((&family, bytes)) = input.split_first() {
                core_value_predicates(family, bytes);
            }
        });
}

#[test]
fn native_corpus_reaches_each_semantic_predicate() {
    let expected: [&[u8]; 3] = [
        include_bytes!("__fuzz__/core_values/corpus/uuid"),
        include_bytes!("__fuzz__/core_values/corpus/bit-widths"),
        include_bytes!("__fuzz__/core_values/corpus/vla-native"),
    ];
    let mut seen = [false; 3];
    bolero::check!(name = "core_values")
        .with_iterations(0)
        .for_each(|input| {
            let context = bolero::current_context().unwrap();
            if context.input.file.is_none() {
                return;
            }
            let (&family, bytes) = input.split_first().unwrap();
            core_value_predicates(family, bytes);
            if let Some(index) = expected.iter().position(|&case| input == case) {
                if family == 1 {
                    assert!(
                        !bit_fields_match(bytes, 31),
                        "wrong 31-bit oracle must reject the 32-bit fixture"
                    );
                }
                seen[index] = true;
            }
        });
    assert_eq!(
        seen, [true; 3],
        "mandatory native corpus cases did not reach their predicates"
    );
}
