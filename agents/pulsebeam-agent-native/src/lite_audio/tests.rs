use super::*;
use crate::PcmFrame;
use std::time::Duration;

#[test]
fn stock_opus_preserves_sampling_timestamps_and_owned_audio() {
    let _serial = crate::native_media::NATIVE_TEST_SERIAL.lock().unwrap();
    let clock = rtc::ManualClock::new(Duration::from_secs(1)).unwrap();
    let environment = rtc::Environment::builder().clock(&clock).build().unwrap();
    let mut format = rtc::SdpAudioFormat::new(b"opus", 48_000, 2);
    format.parameters.insert(b"ptime".to_vec(), b"20".to_vec());
    let mut encoder = OpusInputCodec::new(&environment, &format, 109, AudioInput::Pcm).unwrap();
    let mut passthrough = OpusInputCodec::new(
        &environment,
        &format,
        109,
        AudioInput::EncodedOpus { channels: 1 },
    )
    .unwrap();
    let mut decoder = OpusDecoder::new(&environment, &format).unwrap();

    let start = u32::MAX - 239;
    let mut sampling = start;
    let mut observed = Vec::new();
    for block in 0..4 {
        let pcm = PcmFrame {
            sample_rate_hz: 48_000,
            channels: 1,
            timestamp_us: i64::try_from(clock.now().as_micros()).unwrap(),
            samples: (0..480).map(|i| ((i % 48) - 24) * 400).collect(),
        };
        if block == 0 {
            let mut invalid = pcm.clone();
            invalid.samples.pop();
            assert!(matches!(
                encoder.encode(InputFrame::Pcm { frame: invalid }, sampling),
                Err(Error::InvalidInput(_))
            ));
        }
        let packet = encoder
            .encode(InputFrame::Pcm { frame: pcm }, sampling)
            .unwrap();
        sampling = sampling.wrapping_add(480);
        clock.advance(Duration::from_millis(10)).unwrap();
        if block % 2 == 0 {
            assert!(
                packet.is_none(),
                "20 ms packets must buffer their first block"
            );
            continue;
        }
        let mut packet = packet.unwrap();
        assert_eq!(packet.samples_per_channel, 960);
        packet.audio_level = Some(12);
        packet.voice_activity = true;
        let expected = packet.clone();
        if block == 1 {
            for invalid in [
                OpusFrame {
                    samples_per_channel: 480,
                    ..expected.clone()
                },
                OpusFrame {
                    audio_level: Some(128),
                    ..expected.clone()
                },
                OpusFrame {
                    payload: vec![expected.payload[0] ^ 4],
                    ..expected.clone()
                },
                // Two 10 ms CELT frames with an absent VBR size field. The
                // stock duration query still reports 960 for this header.
                OpusFrame {
                    payload: vec![0x92],
                    ..expected.clone()
                },
            ] {
                assert!(matches!(
                    passthrough.encode(InputFrame::Opus { frame: invalid }, 0),
                    Err(Error::InvalidInput(_)),
                ));
            }
            assert!(matches!(
                decoder.decode(packet.timestamp, vec![0x92]),
                Err(Error::InvalidInput(_)),
            ));
        }
        let bytes = packet.payload.as_ptr();
        let packet = passthrough
            .encode(InputFrame::Opus { frame: packet }, 0)
            .unwrap()
            .unwrap();
        assert_eq!(packet, expected);
        assert_eq!(packet.payload.as_ptr(), bytes);

        let (output, metadata) = decoder.decode(packet.timestamp, packet.payload).unwrap();
        assert_eq!(metadata.rtp_timestamp, Some(packet.timestamp));
        assert_eq!(metadata.samples_per_channel, Some(960));
        assert_eq!(metadata.capture_time_us, None);
        let OutputFrame::Pcm {
            sample_rate_hz,
            channels,
            samples,
        } = output
        else {
            panic!("expected owned decoded PCM");
        };
        assert_eq!((sample_rate_hz, channels, samples.len()), (48_000, 1, 960));
        assert!(samples.iter().any(|sample| sample.unsigned_abs() > 200));
        observed.push(packet.timestamp);
    }
    assert_eq!(observed, [start, 720]);
}

#[test]
fn nonstandard_rate_and_source_layout_changes_keep_stereo_and_rtp_time() {
    let _serial = crate::native_media::NATIVE_TEST_SERIAL.lock().unwrap();
    let clock = rtc::ManualClock::new(Duration::from_secs(1)).unwrap();
    let environment = rtc::Environment::builder().clock(&clock).build().unwrap();
    let mut format = rtc::SdpAudioFormat::new(b"opus", 48_000, 2);
    format.parameters.insert(b"stereo".to_vec(), b"1".to_vec());
    format.parameters.insert(b"ptime".to_vec(), b"20".to_vec());
    let mut encoder = OpusInputCodec::new(&environment, &format, 109, AudioInput::Pcm).unwrap();
    let mut decoder = OpusDecoder::new(&environment, &format).unwrap();

    for (block, channels) in [1, 1, 2, 2, 4, 4, 6, 6, 8, 8].into_iter().enumerate() {
        // Change source layout without replacing the negotiated product or
        // altering the 48 kHz timeline.
        let block = u32::try_from(block).unwrap();
        let frame = PcmFrame {
            sample_rate_hz: 44_101,
            channels,
            timestamp_us: i64::try_from(clock.now().as_micros()).unwrap(),
            samples: (0..441)
                .flat_map(|i| {
                    let left = ((i % 49) - 24) * 400;
                    let right = ((i % 29) - 14) * 500;
                    [left, right, 30000, -30000, 28000, -28000, 26000, -26000]
                        .into_iter()
                        .take(usize::from(channels))
                })
                .collect(),
        };
        let packet = encoder
            .encode(InputFrame::Pcm { frame }, 48_000 + block * 480)
            .unwrap();
        clock.advance(Duration::from_millis(10)).unwrap();
        if block % 2 == 0 {
            assert!(packet.is_none());
            continue;
        }
        let packet = packet.unwrap();
        let expected_timestamp = 48_000 + (block - 1) * 480;
        assert_eq!(packet.timestamp, expected_timestamp);
        let (output, metadata) = decoder.decode(packet.timestamp, packet.payload).unwrap();
        assert_eq!(metadata.rtp_timestamp, Some(expected_timestamp));
        assert_eq!(metadata.samples_per_channel, Some(960));
        let OutputFrame::Pcm {
            sample_rate_hz,
            channels,
            samples,
        } = output
        else {
            panic!("expected owned PCM");
        };
        assert_eq!((sample_rate_hz, channels, samples.len()), (48_000, 2, 1920));
        for channel in 0..2 {
            assert!(
                samples
                    .iter()
                    .skip(channel)
                    .step_by(2)
                    .any(|sample| sample.unsigned_abs() > 200)
            );
        }
    }
}

#[test]
fn pcm_layout_matches_encoding_the_expected_mono_or_stereo_signal() {
    let _serial = crate::native_media::NATIVE_TEST_SERIAL.lock().unwrap();
    let environment = rtc::Environment::builder().build().unwrap();
    for stereo in [false, true] {
        let mut format = rtc::SdpAudioFormat::new(b"opus", 48_000, 2);
        format.parameters.insert(b"ptime".to_vec(), b"10".to_vec());
        if stereo {
            format.parameters.insert(b"stereo".to_vec(), b"1".to_vec());
        }
        let encode = |channels, signal: [i16; 8]| {
            let mut codec =
                OpusInputCodec::new(&environment, &format, 109, AudioInput::Pcm).unwrap();
            let frame = PcmFrame {
                sample_rate_hz: 48_000,
                channels,
                timestamp_us: 0,
                samples: (0..480)
                    .flat_map(|i| {
                        let sign = if i % 48 < 24 { 1 } else { -1 };
                        signal
                            .into_iter()
                            .take(usize::from(channels))
                            .map(move |v| v * sign)
                    })
                    .collect(),
            };
            codec.encode(InputFrame::Pcm { frame }, 0).unwrap().unwrap()
        };
        let signal = [2000, -1000, 3000, 4000, 5000, 6000, 7000, 8000];
        let duplicate = [2000, 2000, 0, 0, 0, 0, 0, 0];
        let average = [500, 0, 0, 0, 0, 0, 0, 0];
        let expected = if stereo {
            assert_eq!(encode(1, signal), encode(2, duplicate));
            encode(2, signal)
        } else {
            assert_eq!(encode(2, signal), encode(1, average));
            encode(1, signal)
        };
        for channels in [4, 6, 8] {
            assert_eq!(encode(channels, signal), expected);
        }
    }
}

#[test]
fn minimum_and_nonstandard_rates_encode_every_block_with_a_continuous_rtp_clock() {
    let _serial = crate::native_media::NATIVE_TEST_SERIAL.lock().unwrap();
    let clock = rtc::ManualClock::new(Duration::from_secs(1)).unwrap();
    let environment = rtc::Environment::builder().clock(&clock).build().unwrap();
    let mut format = rtc::SdpAudioFormat::new(b"opus", 48_000, 2);
    format.parameters.insert(b"ptime".to_vec(), b"20".to_vec());
    let mut encoder = OpusInputCodec::new(&environment, &format, 109, AudioInput::Pcm).unwrap();
    let mut decoder = OpusDecoder::new(&environment, &format).unwrap();

    let mut timestamp = u32::MAX - 959;
    for sample_rate_hz in [100, 4899, 4900, 7999, 8000, 8001, 47_999] {
        for block in 0..4 {
            let frames = sample_rate_hz as usize / 100;
            // At 100 Hz only one sample is provided per channel per block.
            // An alternating input must survive normalization and Opus.
            let samples = (0..frames)
                .map(|i| {
                    if (block + i / 7) % 2 == 0 {
                        12000
                    } else {
                        -12000
                    }
                })
                .collect();
            let frame = PcmFrame {
                sample_rate_hz,
                channels: 1,
                timestamp_us: i64::try_from(clock.now().as_micros()).unwrap(),
                samples,
            };
            let packet = encoder
                .encode(InputFrame::Pcm { frame }, timestamp)
                .unwrap();
            clock.advance(Duration::from_millis(10)).unwrap();
            if block % 2 == 0 {
                assert!(packet.is_none());
            } else {
                let packet = packet.unwrap();
                assert_eq!(packet.timestamp, timestamp.wrapping_sub(480));
                assert_eq!(packet.samples_per_channel, 960);
                let (output, metadata) = decoder.decode(packet.timestamp, packet.payload).unwrap();
                assert_eq!(metadata.rtp_timestamp, Some(packet.timestamp));
                assert_eq!(metadata.samples_per_channel, Some(960));
                let OutputFrame::Pcm {
                    sample_rate_hz: 48_000,
                    channels: 1,
                    samples,
                } = output
                else {
                    panic!("expected owned mono PCM at 48 kHz");
                };
                assert_eq!(samples.len(), 960);
                assert!(
                    samples.iter().any(|sample| sample.unsigned_abs() > 200),
                    "{sample_rate_hz} Hz"
                );
            }
            timestamp = timestamp.wrapping_add(480);
        }
    }
}
