use pulsebeam_endpoint::client::rtp::{
    admission::initialize, capabilities, codec_parameters, transport_capabilities,
};
use pulsebeam_proto::state as wire;
use pulsebeam_rtc::{RtpConfigurationError, RtpConfigurationPatch};
#[test]
fn typed_bootstrap_preserves_declared_formats_and_enters_strict_admission() {
    let defaults = capabilities();
    assert!(
        transport_capabilities(&defaults)
            .unwrap()
            .extensions
            .iter()
            .any(|uri| uri
                == "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00")
    );
    let default_h264 = defaults
        .codecs
        .into_iter()
        .find(|codec| {
            matches!(
                codec
                    .format
                    .as_ref()
                    .and_then(wire::CodecFormat::known_codec),
                Some(wire::codec_format::Codec::H264(_))
            )
        })
        .unwrap();
    assert_eq!(
        default_h264.scalability_modes,
        [
            wire::RtpScalabilityMode::L1t1.as_str(),
            wire::RtpScalabilityMode::L1t3.as_str(),
        ]
    );
    assert!(
        defaults.header_extensions.contains(
            &(wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor
                .as_str()
                .into())
        )
    );
    let opus = wire::codec_format::Codec::Opus(wire::OpusParameters {
        stereo: Some(false),
        source_stereo: Some(false),
        in_band_fec: Some(true),
        dtx: Some(false),
        constant_bitrate: Some(false),
        max_average_bitrate_bps: Some(64000),
        max_playback_rate_hz: Some(48000),
        max_capture_rate_hz: Some(48000),
        min_packet_time_ms: Some(10),
    });
    let opus = wire::CodecFormat::from(opus);
    let opus_parameters = codec_parameters(&opus).unwrap();
    assert_eq!(opus_parameters.clock_rate, 48000);
    assert_eq!(opus_parameters.channels, Some(2));
    for (key, value) in [
        ("stereo", "0"),
        ("sprop-stereo", "0"),
        ("useinbandfec", "1"),
        ("usedtx", "0"),
        ("cbr", "0"),
        ("maxaveragebitrate", "64000"),
        ("maxplaybackrate", "48000"),
        ("sprop-maxcapturerate", "48000"),
        ("minptime", "10"),
    ] {
        assert_eq!(
            opus_parameters.fmtp.get(key).map(String::as_str),
            Some(value)
        );
    }
    let formats = [
        opus,
        wire::CodecFormat::from(wire::codec_format::Codec::H264(wire::H264Parameters {
            profile_level_id: Some(0x42e01f),
            level_asymmetry_allowed: Some(true),
        })),
        wire::CodecFormat::from(wire::codec_format::Codec::Vp8(wire::Vp8Parameters {})),
        wire::CodecFormat::from(wire::codec_format::Codec::Vp9(wire::Vp9Parameters {
            profile_id: Some(2),
        })),
    ];
    let caps = wire::RtpCapabilities {
        codecs: formats
            .into_iter()
            .map(|format| {
                let rtx_supported = matches!(
                    format.known_codec(),
                    Some(wire::codec_format::Codec::Vp8(_))
                );
                wire::RtpCodecCapability {
                    format: Some(format),
                    feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()],
                    rtx_supported,
                    scalability_modes: vec![],
                }
            })
            .collect(),
        header_extensions: capabilities().header_extensions,
        rtcp_modes: vec![
            wire::RtcpMode::Compound.into(),
            wire::RtcpMode::ReducedSize.into(),
        ],
    };
    let mut accepted = crate::control::application_only_test_connection();
    initialize(&mut accepted.connection, &caps).unwrap();
    assert_eq!(
        accepted.connection.rtp_configuration(),
        Some(pulsebeam_rtc::RtpConfiguration::default())
    );
    let h264 = codec_parameters(caps.codecs.get(1).unwrap().format.as_ref().unwrap()).unwrap();
    assert_eq!(
        h264.fmtp.get("profile-level-id").map(String::as_str),
        Some("42e01f")
    );
    assert_eq!(
        h264.fmtp.get("packetization-mode").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        h264.fmtp.get("level-asymmetry-allowed").map(String::as_str),
        Some("1")
    );
    assert!(
        codec_parameters(caps.codecs.get(2).unwrap().format.as_ref().unwrap())
            .unwrap()
            .fmtp
            .is_empty()
    );
    let mut parameters =
        codec_parameters(caps.codecs.get(3).unwrap().format.as_ref().unwrap()).unwrap();
    parameters.feedback.insert("transport-cc".into());
    assert_eq!(
        parameters.fmtp.get("profile-id").map(String::as_str),
        Some("2")
    );
    let binding = pulsebeam_rtc::RtpBinding {
        extmap_allow_mixed: None,
        mid: "typed".into(),
        kind: pulsebeam_rtc::MediaKind::Video,
        codec: pulsebeam_rtc::RtpCodec {
            payload_type: 98,
            parameters,
            repair_payload_type: None,
        },
        rtcp: pulsebeam_rtc::RtcpParameters {
            cname: "prepared-test-source".into(),
            reduced_size: false,
        },
        extensions: vec![
            pulsebeam_rtc::RtpExtensionMapping {
                id: 1,
                uri: pulsebeam_rtc::MID_EXTENSION.into(),
            },
            pulsebeam_rtc::RtpExtensionMapping {
                id: 2,
                uri: pulsebeam_rtc::TWCC_EXTENSION.into(),
            },
            pulsebeam_rtc::RtpExtensionMapping {
                id: 3,
                uri: "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00"
                    .into(),
            },
        ],
        encodings: vec![pulsebeam_rtc::RtpEncoding {
            primary: 0,
            repair: None,
            rid: None,
            active: true,
        }],
    };
    let mut prohibited = binding.clone();
    prohibited.codec.repair_payload_type = Some(99);
    prohibited.encodings.first_mut().unwrap().repair = Some(1);
    assert_eq!(
        accepted.connection.update_rtp(RtpConfigurationPatch {
            inbound: vec![prohibited],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Unsupported)
    );
    assert_eq!(
        accepted.connection.rtp_configuration(),
        Some(pulsebeam_rtc::RtpConfiguration::default())
    );
    accepted
        .connection
        .update_rtp(RtpConfigurationPatch {
            inbound: vec![binding.clone()],
            ..Default::default()
        })
        .unwrap();
    let configured = Some(pulsebeam_rtc::RtpConfiguration {
        inbound: vec![binding],
        outbound: vec![],
    });
    assert_eq!(accepted.connection.rtp_configuration(), configured);
    let mut permitted = configured
        .as_ref()
        .unwrap()
        .inbound
        .first()
        .unwrap()
        .clone();
    permitted.mid = "permitted".into();
    permitted.codec.payload_type = 96;
    permitted.codec.parameters =
        codec_parameters(caps.codecs.get(2).unwrap().format.as_ref().unwrap()).unwrap();
    permitted
        .codec
        .parameters
        .feedback
        .insert("transport-cc".into());
    permitted.codec.repair_payload_type = Some(97);
    permitted.encodings.first_mut().unwrap().primary = 2;
    permitted.encodings.first_mut().unwrap().repair = Some(3);
    accepted
        .connection
        .update_rtp(RtpConfigurationPatch {
            inbound: vec![permitted.clone()],
            ..Default::default()
        })
        .unwrap();
    let configured = accepted.connection.rtp_configuration();
    assert_eq!(configured.as_ref().unwrap().inbound.len(), 2);
    assert!(configured.as_ref().unwrap().inbound.contains(&permitted));
    let mut invalid = caps;
    invalid.header_extensions.push(String::new());
    assert_eq!(
        initialize(&mut accepted.connection, &invalid),
        Err(RtpConfigurationError::Invalid)
    );
    assert_eq!(accepted.connection.rtp_configuration(), configured);
}
