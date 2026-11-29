use super::*;

#[cfg(feature = "str0m")]
mod native_fixture;
#[cfg(feature = "str0m")]
use native_fixture::from_native;

const SPARSE: &[u8] = &[
    0x60, 0x21, 0x40, 0x54, 1, 2, 3, 4, 5, 6, 0x02, 0x7f, 0x01, 0x67, 30, 0x04, 0xff, 0x02, 0xcf,
    30, 0x07, 0x7f, 0x04, 0x37, 60,
];

fn layer(rates: &[u64], size: Option<(u32, u32, u8)>) -> SpatialLayerAllocation {
    SpatialLayerAllocation {
        temporal_layers: rates
            .iter()
            .map(|rate| TemporalLayerAllocation {
                cumulative_kbps: *rate,
            })
            .collect(),
        resolution_and_framerate: size.map(|(width, height, framerate)| ResolutionAndFramerate {
            width,
            height,
            framerate,
        }),
    }
}

#[test]
fn sparse_spatial_positions_and_optional_dimensions() -> Result<(), VlaReadError> {
    let mut expected = VideoLayersAllocation {
        current_simulcast_stream_index: 1,
        simulcast_streams: vec![
            SimulcastStreamAllocation {
                spatial_layers: vec![layer(&[], None), layer(&[1, 2], Some((640, 360, 30)))],
            },
            SimulcastStreamAllocation {
                spatial_layers: vec![layer(&[3, 4], Some((1280, 720, 30)))],
            },
            SimulcastStreamAllocation {
                spatial_layers: vec![
                    layer(&[], None),
                    layer(&[], None),
                    layer(&[5, 6], Some((1920, 1080, 60))),
                ],
            },
        ],
    };
    assert_eq!(VideoLayersAllocation::parse(SPARSE), Ok(expected.clone()));
    for stream in &mut expected.simulcast_streams {
        for spatial in &mut stream.spatial_layers {
            spatial.resolution_and_framerate = None;
        }
    }
    let no_dimensions = SPARSE.get(..10).ok_or(VlaReadError::Truncated)?;
    assert_eq!(VideoLayersAllocation::parse(no_dimensions), Ok(expected));
    for length in 0..SPARSE.len() {
        if length != 10 {
            let prefix = SPARSE.get(..length).ok_or(VlaReadError::Truncated)?;
            assert!(
                VideoLayersAllocation::parse(prefix).is_err(),
                "prefix {length}"
            );
        }
    }
    Ok(())
}

#[test]
fn inactive_allocations() {
    assert_eq!(
        VideoLayersAllocation::parse(&[0]),
        Ok(VideoLayersAllocation {
            current_simulcast_stream_index: 0,
            simulcast_streams: Vec::new(),
        })
    );
    assert_eq!(
        VideoLayersAllocation::parse(&[0x20, 0, 0]),
        Ok(VideoLayersAllocation {
            current_simulcast_stream_index: 0,
            simulcast_streams: vec![
                SimulcastStreamAllocation {
                    spatial_layers: Vec::new()
                };
                3
            ],
        })
    );
}

#[test]
fn rate_and_dimension_boundaries() {
    let mut wire = vec![1, 0];
    wire.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x8f, 0x80, 0x80, 0]);
    wire.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 255]);
    assert_eq!(
        VideoLayersAllocation::parse(&wire),
        Ok(VideoLayersAllocation {
            current_simulcast_stream_index: 0,
            simulcast_streams: vec![SimulcastStreamAllocation {
                spatial_layers: vec![layer(&[u64::from(u32::MAX)], Some((65536, 65536, 255)))],
            }],
        })
    );
    assert_eq!(validate(&wire), Ok(()));
    for rate in [
        &[0x80, 0x80, 0x80, 0x80, 0x10][..], // u32::MAX + 1
        &[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0][..],
    ] {
        let mut wire = vec![1, 0];
        wire.extend_from_slice(rate);
        assert_eq!(
            VideoLayersAllocation::parse(&wire),
            Err(VlaReadError::Invalid)
        );
        assert_eq!(validate(&wire), Err(VlaReadError::Invalid));
    }
}

#[test]
fn rejects_invalid_counts_rates_and_tails() {
    for wire in [&[][..], &[1], &[1, 0], &[1, 0, 0x80]] {
        assert_eq!(
            VideoLayersAllocation::parse(wire),
            Err(VlaReadError::Truncated)
        );
    }
    for wire in [[0, 0x11, 0, 1], [1, 0x01, 1, 0]] {
        assert_eq!(
            VideoLayersAllocation::parse(&wire),
            Err(VlaReadError::Invalid)
        );
        assert_eq!(validate(&wire), Err(VlaReadError::Invalid));
    }
    assert_eq!(
        VideoLayersAllocation::parse(&[0xc1, 0, 1]),
        Err(VlaReadError::Invalid)
    );
    assert_eq!(
        VideoLayersAllocation::parse(&[0, 0, 1]),
        Err(VlaReadError::TrailingBytes)
    );
    assert_eq!(
        VideoLayersAllocation::parse(&[0; MAX_VLA_LEN + 1]),
        Err(VlaReadError::TooLong)
    );
}

#[cfg(feature = "str0m")]
#[test]
fn existing_decoder_agrees_on_sparse_positions() -> Result<(), VlaReadError> {
    use str0m::rtp::{ExtensionSerializer, ExtensionValues, vla as native};
    let mut fixtures = vec![SPARSE.to_vec()];
    for mask in 1u8..16 {
        let mut wire = vec![mask, 0];
        wire.extend(1..=u8::try_from(mask.count_ones()).map_err(|_| VlaReadError::Invalid)?);
        fixtures.push(wire);
    }
    for wire in fixtures {
        let expected = VideoLayersAllocation::parse(&wire)?;
        let mut values = ExtensionValues::default();
        assert!(native::Serializer.parse_value(&wire, &mut values));
        assert_eq!(
            values
                .user_values
                .get::<native::VideoLayersAllocation>()
                .map(from_native),
            Some(expected)
        );
    }
    Ok(())
}
