use super::*;
use std::time::Duration;

const WIDTH: u16 = 64;
const HEIGHT: u16 = 34;
const LUMA_SIZE: usize = WIDTH as usize * HEIGHT as usize;
const CHROMA_SIZE: usize = LUMA_SIZE / 4;

fn picture(luma: u8, timestamp_us: i64) -> I420Frame {
    let mut data = vec![luma; LUMA_SIZE];
    data.extend(std::iter::repeat_n(96, CHROMA_SIZE));
    data.extend(std::iter::repeat_n(160, CHROMA_SIZE));
    I420Frame {
        width: u32::from(WIDTH),
        height: u32::from(HEIGHT),
        timestamp_us,
        data,
        rotation_degrees: 90,
    }
}

#[test]
fn stock_h264_roundtrip_preserves_timing_and_produces_independent_requested_keyframe() {
    let _serial = crate::native_media::NATIVE_TEST_SERIAL.lock().unwrap();
    let clock = rtc::ManualClock::new(Duration::from_secs(1)).unwrap();
    let environment = rtc::Environment::builder().clock(&clock).build().unwrap();
    let mut encoder = H264InputCodec::i420(&environment, WIDTH, HEIGHT, 30, 300).unwrap();
    let mut units = Vec::new();
    for (index, luma) in [48, 104, 176, 120].into_iter().enumerate() {
        let timestamp_us = i64::try_from(clock.now().as_micros()).unwrap();
        let sampling_timestamp =
            (u32::MAX - 1499).wrapping_add(u32::try_from(index).unwrap() * 3000);
        let frame = picture(luma, timestamp_us);
        if index == 2 {
            let mut short = frame.clone();
            short.data.pop();
            assert!(matches!(
                encoder.encode(InputFrame::I420 { frame: short }, sampling_timestamp, true),
                Err(Error::InvalidInput(_))
            ));
        }
        let unit = encoder
            .encode(InputFrame::I420 { frame }, sampling_timestamp, false)
            .unwrap()
            .unwrap();
        assert_eq!(unit.sampling_timestamp, sampling_timestamp);
        assert_eq!(unit.rotation_degrees, 90);
        assert_eq!(unit.frame.timestamp_us, timestamp_us);
        assert_eq!((unit.frame.width, unit.frame.height), (WIDTH, HEIGHT));
        assert_eq!(unit.frame.keyframe, matches!(index, 0 | 2));
        assert_eq!(unit.frame.temporal_index, None);
        assert!(!unit.frame.payload.is_empty());
        units.push((unit, luma));
        clock.advance(Duration::from_micros(33_333)).unwrap();
    }
    drop(encoder);

    let mut decoder = H264Decoder::new(&environment).unwrap();
    let mut pictures = Vec::new();
    for (unit, luma) in units {
        if luma == 176 {
            // A fresh decoder has none of the first picture's parameter sets
            // or reference frames. This proves the request produced usable bytes.
            decoder = H264Decoder::new(&environment).unwrap();
        }
        let (decoded, metadata) = decoder
            .decode(
                unit.sampling_timestamp,
                unit.frame.payload,
                unit.frame.timestamp_us,
                unit.rotation_degrees,
            )
            .unwrap();
        assert_eq!(metadata.rtp_timestamp, Some(unit.sampling_timestamp));
        let OutputFrame::I420 { frame } = decoded else {
            panic!("expected a decoded I420 picture")
        };
        assert_eq!(frame.timestamp_us, unit.frame.timestamp_us);
        assert_eq!(frame.rotation_degrees, unit.rotation_degrees);
        assert_eq!(
            (frame.width, frame.height),
            (u32::from(WIDTH), u32::from(HEIGHT))
        );
        pictures.push((frame.data, luma));
    }
    drop(decoder);

    for (pixels, luma) in pictures {
        assert_eq!(pixels.len(), LUMA_SIZE + 2 * CHROMA_SIZE);
        let (y, chroma) = pixels.split_at(LUMA_SIZE);
        let (u, v) = chroma.split_at(CHROMA_SIZE);
        for (plane, expected) in [(y, luma), (u, 96), (v, 160)] {
            assert!(plane.iter().all(|&sample| sample.abs_diff(expected) <= 8));
        }
    }
}

#[test]
fn encoded_h264_ingress_moves_payload_and_metadata_without_inspection() {
    let mut codec = H264InputCodec::encoded();
    let frame = H264Frame {
        width: WIDTH,
        height: HEIGHT,
        timestamp_us: 1_234_567,
        keyframe: false,
        temporal_index: Some(2),
        base_layer_sync: true,
        // Deliberately not an access unit. Validation belongs downstream.
        payload: vec![0x81, 0x43, 0x11],
    };
    let expected = frame.clone();
    let allocation = frame.payload.as_ptr();
    let unit = codec
        .encode(InputFrame::H264 { frame }, 17, true)
        .unwrap()
        .unwrap();
    assert_eq!(unit.sampling_timestamp, 17);
    assert_eq!(unit.rotation_degrees, 0);
    assert_eq!(unit.frame, expected);
    assert_eq!(unit.frame.payload.as_ptr(), allocation);
    assert!(matches!(
        codec.encode(
            InputFrame::H264Simulcast {
                frames: vec![expected]
            },
            18,
            false
        ),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn callback_slot_accepts_one_matching_output_only_during_the_call() {
    let slot = CallbackSlot::default();
    assert!(!slot.store(9, || 1));
    assert!(
        slot.call(9, "test", || {
            assert!(!slot.store(8, || 2));
            assert!(slot.store(9, || 3));
            assert!(!slot.store(9, || 4));
            Ok(-1)
        })
        .is_err()
    );
    assert!(!slot.store(9, || 5));
    assert_eq!(slot.call(9, "test", || Ok(0)).unwrap(), None);
    assert_eq!(
        slot.call(9, "test", || {
            assert!(slot.store(9, || 6));
            Ok(0)
        })
        .unwrap(),
        Some(6)
    );
}
