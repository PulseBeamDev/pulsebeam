use pulsebeam_webrtc_sys::{AudioCodecInfo, AudioDecoderFactory, CodecError, SdpAudioFormat};

#[test]
fn audio_format_native_matching_and_parameter_identity() {
    let mut left = SdpAudioFormat::new(b"OpUs".to_vec(), 48_000, 2);
    let mut right = SdpAudioFormat::new(b"opus".to_vec(), 48_000, 2);
    left.parameters
        .insert(b"UseInbandFec".to_vec(), b"1".to_vec());
    right
        .parameters
        .insert(b"useinbandfec".to_vec(), b"1".to_vec());
    assert!(left.matches(&right));
    assert_ne!(left, right);
    right.parameters = left.parameters.clone();
    assert_eq!(left, right);
    right.num_channels = 1;
    assert!(!left.matches(&right));
}

#[test]
fn builtin_decoder_query_rejects_aborting_or_overflowing_configurations() {
    let factory = AudioDecoderFactory::builtin().unwrap();
    for format in [
        SdpAudioFormat::new(b"PCMU".to_vec(), 8000, usize::MAX),
        SdpAudioFormat::new(b"PCMA".to_vec(), 8000, 17),
        SdpAudioFormat::new(b"L16".to_vec(), 48_000, usize::MAX),
        SdpAudioFormat::new(b"unknown".to_vec(), 48_000, usize::MAX),
    ] {
        assert_eq!(
            factory.is_supported_decoder(&format),
            Err(CodecError::InvalidConfiguration)
        );
    }
    let mut multi = SdpAudioFormat::new(b"multiopus".to_vec(), 48_000, 1);
    multi
        .parameters
        .insert(b"num_streams".to_vec(), i32::MAX.to_string().into_bytes());
    multi.parameters.insert(
        b"coupled_streams".to_vec(),
        i32::MAX.to_string().into_bytes(),
    );
    multi
        .parameters
        .insert(b"channel_mapping".to_vec(), b"0".to_vec());
    assert_eq!(
        factory.is_supported_decoder(&multi),
        Err(CodecError::InvalidConfiguration)
    );
    // Ordinary Opus resolves first and must ignore those irrelevant parameters.
    let mut ordinary = SdpAudioFormat::new(b"opus".to_vec(), 48_000, 2);
    ordinary.parameters = multi.parameters;
    ordinary
        .parameters
        .insert(b"channel_mapping".to_vec(), b"0,1".to_vec());
    assert_eq!(factory.is_supported_decoder(&ordinary), Ok(true));

    let opus_only = AudioDecoderFactory::builtin_opus().unwrap();
    // This factory filters names before entering the builtin parser at all.
    assert_eq!(
        opus_only.is_supported_decoder(&SdpAudioFormat::new(b"PCMU".to_vec(), 8000, usize::MAX)),
        Ok(false)
    );
}

#[test]
fn builtin_decoder_queries_return_complete_native_opus_spec() {
    for factory in [
        AudioDecoderFactory::builtin().unwrap(),
        AudioDecoderFactory::builtin_opus().unwrap(),
    ] {
        let specs = factory.supported_decoders();
        let opus = specs
            .iter()
            .find(|s| s.format.name.eq_ignore_ascii_case(b"opus"))
            .unwrap();
        assert_eq!(opus.format.clockrate_hz, 48_000);
        assert_eq!(opus.format.num_channels, 2);
        assert_eq!(
            opus.format.parameters.get(b"minptime".as_slice()).unwrap(),
            b"10"
        );
        assert_eq!(
            opus.format
                .parameters
                .get(b"useinbandfec".as_slice())
                .unwrap(),
            b"1"
        );
        assert_eq!(
            opus.info,
            AudioCodecInfo {
                sample_rate_hz: 48_000,
                num_channels: 1,
                default_bitrate_bps: 64_000,
                min_bitrate_bps: 6_000,
                max_bitrate_bps: 510_000,
                allow_comfort_noise: false,
                supports_network_adaption: true,
            }
        );
        assert_eq!(factory.is_supported_decoder(&opus.format), Ok(true));
        assert_eq!(
            factory.is_supported_decoder(&SdpAudioFormat::new(b"not-a-codec".to_vec(), 48_000, 2)),
            Ok(false)
        );
        let retained = specs.clone();
        drop(factory);
        assert_eq!(retained, specs);
    }
}
