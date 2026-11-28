#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "Fixed protocol fixtures must decode and have their asserted fields"
)]

use pulsebeam_proto::state::{
    CodecFormat, DataDelivery, OpusParameters, RtcpFeedback, RtcpMode, RtpCapabilities,
    RtpCodecCapability, RtpHeaderExtensionType, ServerStateBatch, Vp9Parameters,
    codec::{DecodeError, decode_client, decode_server, encode_server},
    codec_format, validation,
    validation::ValidationError,
};
use serde_json::{Value, from_str, from_value, json, to_value};

#[test]
fn literal_server_marker_is_directional_and_must_be_true() {
    let wire = [0x10, 1];
    let marker = ServerStateBatch {
        initial_complete: true,
        ..Default::default()
    };
    assert_eq!(encode_server(&marker), Ok(wire.to_vec()));
    assert_eq!(decode_server(&wire), Ok(marker));
    assert_eq!(
        decode_client(&wire),
        Err(DecodeError::Validation(ValidationError::Batch))
    );

    let mut missing_marker = wire;
    missing_marker[1] = 0;
    assert_eq!(
        decode_server(&missing_marker),
        Err(DecodeError::Validation(ValidationError::Batch))
    );
}

fn capabilities() -> (RtpCapabilities, Value) {
    let caps = RtpCapabilities {
        codecs: vec![RtpCodecCapability {
            format: Some(CodecFormat::from(codec_format::Codec::Vp9(Vp9Parameters {
                profile_id: None,
            }))),
            feedback: vec![RtcpFeedback::TransportCc.into()],
            rtx_supported: false,
            scalability_modes: vec![],
        }],
        header_extensions: vec![
            RtpHeaderExtensionType::RtpHeaderExtensionMid.into(),
            RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.into(),
            RtpHeaderExtensionType::RtpHeaderExtensionVideoLayersAllocation.into(),
        ],
        rtcp_modes: vec![RtcpMode::Compound.into()],
    };
    let encoded = to_value(&caps).unwrap();
    (caps, encoded)
}

#[test]
fn bootstrap_json_preserves_names_and_explicit_typed_defaults() {
    let (caps, encoded) = capabilities();
    assert_eq!(validation::validate_capabilities(&caps), Ok(()));
    assert_eq!(
        encoded["codecs"][0]["format"],
        json!({"mime_type":"video/vp9","clock_rate":90000})
    );
    assert_eq!(encoded["codecs"][0]["feedback"], json!(["transport-cc"]));
    assert_eq!(encoded["rtcp_modes"], json!(["compound"]));
    assert_eq!(from_value::<RtpCapabilities>(encoded).unwrap(), caps);
    assert_eq!(to_value(RtpCapabilities::default()).unwrap(), json!({}));

    let explicit = CodecFormat::from(codec_format::Codec::Vp9(Vp9Parameters {
        profile_id: Some(0),
    }));
    let explicit_json = to_value(&explicit).unwrap();
    assert_eq!(
        explicit_json["parameters"],
        json!([{"name":"profile-id","value":"0"}])
    );
    assert_eq!(from_value::<CodecFormat>(explicit_json).unwrap(), explicit);

    let opus = CodecFormat::from(codec_format::Codec::Opus(OpusParameters {
        stereo: Some(false),
        source_stereo: Some(false),
        in_band_fec: Some(false),
        dtx: Some(false),
        constant_bitrate: Some(false),
        ..Default::default()
    }));
    let opus_json = to_value(&opus).unwrap();
    let parameters = opus_json["parameters"].as_array().unwrap();
    assert_eq!(parameters.len(), 5);
    assert!(parameters.iter().all(|parameter| parameter["value"] == "0"));
    assert_eq!(from_value::<CodecFormat>(opus_json).unwrap(), opus);

    let deliveries = [
        DataDelivery::Latest,
        DataDelivery::Lossy,
        DataDelivery::Ordered,
    ];
    let names = json!(["LATEST", "LOSSY", "ORDERED"]);
    assert_eq!(to_value(deliveries).unwrap(), names);
    assert_eq!(from_value::<[DataDelivery; 3]>(names).unwrap(), deliveries);
}

#[test]
fn bootstrap_json_distinguishes_ignorable_fields_parse_errors_and_invalid_capabilities() {
    let (caps, mut encoded) = capabilities();
    encoded["future_optional"] = json!({"enabled":true});
    assert_eq!(
        from_value::<RtpCapabilities>(encoded.clone()).unwrap(),
        caps
    );

    assert!(
        from_str::<RtpCapabilities>(r#"{"rtcp_modes":["compound"],"rtcp_modes":["reduced-size"]}"#)
            .is_err()
    );
    assert!(from_str::<RtpCapabilities>("{} {}").is_err());
    assert!(from_str::<RtpCapabilities>(r#"{"rtcp_modes":false}"#).is_err());

    encoded["header_extensions"][0] = json!("");
    assert_eq!(
        validation::validate_capabilities(&from_value::<RtpCapabilities>(encoded).unwrap()),
        Err(ValidationError::Capability)
    );
}
