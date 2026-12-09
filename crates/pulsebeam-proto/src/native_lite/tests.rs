#![allow(
    clippy::indexing_slicing,
    reason = "inspect and edit well-known JSON test fixture paths"
)]

use serde_json::{Value, json};

use crate::state::{
    CodecFormat, MAX_SUCCESSOR_RECEIPT_BYTES, OpusParameters, RtcpMode, RtpCapabilities,
    RtpCodecCapability, RtpHeaderExtensionParameters, codec_format,
};

use super::{profile::MID_URI, *};

fn media(id: u32, direction: Direction) -> RtpProfile {
    RtpProfile {
        id,
        direction,
        format: PayloadFormat::Media {
            codec: CodecFormat::from(codec_format::Codec::Opus(OpusParameters::default())),
        },
        payload_type: 111,
        rtx_payload_type: Some(112),
        header_extensions: vec![RtpHeaderExtensionParameters {
            uri: MID_URI.into(),
            id: 3,
        }],
        extension_form: ExtensionForm::Mixed,
        rtcp_mode: RtcpMode::ReducedSize,
        feedback: vec![CCFB.into(), "nack".into()],
    }
}

fn byte_record(id: u32, direction: Direction) -> RtpProfile {
    RtpProfile {
        format: PayloadFormat::ByteRecord { clock_rate: 90_000 },
        ..media(id, direction)
    }
}

#[test]
fn exact_profiles_round_trip_without_reinterpreting_direction()
-> Result<(), Box<dyn std::error::Error>> {
    let upload = media(17, Direction::ClientToEdge);
    let download = byte_record(3, Direction::EdgeToClient);
    let table = ProfileTable::new(vec![upload.clone(), download.clone()])?;
    let json = serde_json::to_value(&table)?;
    assert_eq!(json[0]["direction"], "edge_to_client");
    assert_eq!(
        json[0]["format"],
        json!({"kind": "byte_record", "clock_rate": 90000})
    );
    assert_eq!(json[1]["format"]["codec"]["mime_type"], "audio/opus");
    assert_eq!(
        json[1]["header_extensions"],
        json!([{"uri": MID_URI, "id": 3}])
    );
    assert_eq!(json[1]["extension_form"], "mixed");
    assert_eq!(json[1]["rtcp_mode"], "reduced-size");
    assert_eq!(json[1]["feedback"], json!(["ack ccfb", "nack"]));
    let received: ProfileTable = serde_json::from_value(json)?;
    assert_eq!(received, table);
    assert_eq!(received.get(17, Direction::ClientToEdge), Some(&upload));
    assert_eq!(received.get(3, Direction::EdgeToClient), Some(&download));
    assert_eq!(received.get(17, Direction::EdgeToClient), None);
    assert_eq!(received.get(3, Direction::ClientToEdge), None);
    assert_eq!(received.get(0, Direction::ClientToEdge), None);
    assert_eq!(received.get(18, Direction::ClientToEdge), None);
    assert_eq!(received.for_direction(Direction::EdgeToClient).count(), 1);
    let media = received
        .get(17, Direction::ClientToEdge)
        .and_then(RtpProfile::media_capability);
    assert_eq!(media, upload.media_capability());
    assert!(media.is_some_and(|capability| capability.rtx_supported));
    assert_eq!(download.media_capability(), None);
    Ok(())
}

#[test]
fn table_rejects_ambiguous_ids_and_mappings() -> Result<(), Box<dyn std::error::Error>> {
    let upload = media(17, Direction::ClientToEdge);
    assert_eq!(
        ProfileTable::new(vec![media(0, Direction::ClientToEdge)]),
        Err(InvalidProfile)
    );
    assert_eq!(
        ProfileTable::new(vec![upload.clone(), media(17, Direction::EdgeToClient)]),
        Err(InvalidProfile)
    );
    assert_eq!(
        ProfileTable::new(vec![
            upload.clone(),
            byte_record(3, Direction::ClientToEdge)
        ]),
        Err(InvalidProfile)
    );
    assert_eq!(
        ProfileTable::new(vec![
            upload.clone(),
            RtpProfile {
                payload_type: 112,
                rtx_payload_type: None,
                ..media(3, Direction::ClientToEdge)
            }
        ]),
        Err(InvalidProfile)
    );
    assert_eq!(
        ProfileTable::new(vec![
            upload,
            RtpProfile {
                header_extensions: vec![RtpHeaderExtensionParameters {
                    uri: MID_URI.into(),
                    id: 4
                }],
                ..media(3, Direction::ClientToEdge)
            }
        ]),
        Err(InvalidProfile)
    );
    let too_many = (1..=u32::try_from(MAX_RTP_PROFILES.saturating_add(1))?)
        .map(|id| media(id, Direction::ClientToEdge))
        .collect::<Vec<_>>();
    let (_, limit) = too_many.split_last().ok_or("profile fixture is nonempty")?;
    assert!(ProfileTable::new(limit.to_vec()).is_ok());
    assert!(serde_json::from_value::<ProfileTable>(serde_json::to_value(&too_many)?).is_err());
    assert_eq!(ProfileTable::new(too_many), Err(InvalidProfile));
    Ok(())
}

#[test]
fn selected_profiles_reject_missing_or_inconsistent_wire_facts()
-> Result<(), Box<dyn std::error::Error>> {
    let profile = media(7, Direction::EdgeToClient);
    let mut invalid_uri = profile.clone();
    invalid_uri
        .header_extensions
        .push(RtpHeaderExtensionParameters {
            uri: "not a URI".into(),
            id: 8,
        });
    let mut twcc = profile.clone();
    twcc.header_extensions.push(RtpHeaderExtensionParameters {
        uri: "http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01".into(),
        id: 8,
    });
    for invalid in [
        invalid_uri,
        twcc,
        RtpProfile {
            payload_type: 80,
            ..profile.clone()
        },
        RtpProfile {
            rtx_payload_type: Some(111),
            ..profile.clone()
        },
        RtpProfile {
            header_extensions: vec![],
            ..profile.clone()
        },
        RtpProfile {
            feedback: vec!["transport-cc".into(), CCFB.into()],
            ..profile.clone()
        },
        RtpProfile {
            feedback: vec!["nack".into()],
            ..profile.clone()
        },
        RtpProfile {
            rtcp_mode: RtcpMode::Unspecified,
            ..profile.clone()
        },
        RtpProfile {
            extension_form: ExtensionForm::OneByte,
            header_extensions: vec![RtpHeaderExtensionParameters {
                uri: MID_URI.into(),
                id: 15,
            }],
            ..profile.clone()
        },
        RtpProfile {
            format: PayloadFormat::Media {
                codec: CodecFormat::default(),
            },
            ..profile
        },
    ] {
        assert!(serde_json::from_value::<ProfileTable>(serde_json::to_value([invalid])?).is_err());
    }
    let mut live = serde_json::to_value([media(7, Direction::EdgeToClient)])?;
    live[0]["mid"] = json!("not a profile field");
    assert!(serde_json::from_value::<ProfileTable>(live).is_err());
    Ok(())
}

fn offer() -> Value {
    json!({
        "room": "Stage",
        "association": association("client"),
        "capabilities": {
            "client_to_edge": {
                "rtp": {
                    "codecs": [{
                        "format": {"mime_type": "audio/opus", "clock_rate": 48000, "channels": 2},
                        "feedback": ["ack ccfb", "nack"],
                        "rtx_supported": true
                    }],
                    "header_extensions": [MID_URI],
                    "rtcp_modes": ["compound", "reduced-size"]
                },
                "extension_forms": ["one_byte", "mixed"]
            },
            "edge_to_client": {
                "rtp": {"header_extensions": [MID_URI], "rtcp_modes": ["compound"]},
                "extension_forms": ["one_byte"],
                "byte_record": {"clock_rate": 90000, "feedback": ["ack ccfb"], "rtx_supported": false}
            }
        }
    })
}

fn association(role: &str) -> Value {
    json!({
        "role": role,
        "ice_ufrag": "test",
        "ice_password": "validlengthpasswordvalue",
        "fingerprint_sha256": vec![83; 32],
        "candidates": ["192.0.2.1:4567", "[2001:db8::1]:4567"]
    })
}

#[test]
fn request_requires_room_and_bounds_the_proof_and_capabilities()
-> Result<(), Box<dyn std::error::Error>> {
    let base = offer();
    let mut wire = base.clone();
    wire["successor_receipt"] = json!(vec![17; MAX_SUCCESSOR_RECEIPT_BYTES]);
    let mut request: Create = serde_json::from_value(wire)?;
    request.validate()?;
    assert_eq!(request.room, "Stage");
    assert_eq!(
        request.successor_receipt.as_deref().map(<[u8]>::len),
        Some(MAX_SUCCESSOR_RECEIPT_BYTES)
    );
    assert!(
        request
            .capabilities
            .get(Direction::ClientToEdge)
            .byte_record
            .is_none()
    );
    assert!(
        request
            .capabilities
            .get(Direction::EdgeToClient)
            .byte_record
            .is_some()
    );
    request.capabilities.client_to_edge.rtp = RtpCapabilities {
        codecs: vec![RtpCodecCapability::default()],
        ..Default::default()
    };
    assert_eq!(request.validate(), Err(InvalidBootstrap::Rtp));

    let mut wire = base.clone();
    wire["association"] = association("edge");
    assert_eq!(
        serde_json::from_value::<Create>(wire)?.validate(),
        Err(InvalidBootstrap::Role)
    );
    let mut wire = base.clone();
    wire["room"] = json!("");
    assert_eq!(
        serde_json::from_value::<Create>(wire)?.validate(),
        Err(InvalidBootstrap::Identity)
    );
    let mut wire = base.clone();
    wire["room"] = Value::Null;
    assert!(serde_json::from_value::<Create>(wire).is_err());
    let mut wire = base.clone();
    wire.as_object_mut()
        .ok_or("offer is an object")?
        .remove("room");
    assert!(serde_json::from_value::<Create>(wire).is_err());
    for size in [0, MAX_SUCCESSOR_RECEIPT_BYTES.saturating_add(1)] {
        let mut wire = base.clone();
        wire["successor_receipt"] = json!(vec![17; size]);
        assert!(serde_json::from_value::<Create>(wire).is_err());
    }
    let request: Create = serde_json::from_value(base.clone())?;
    request.validate()?;
    assert_eq!(serde_json::to_value(request)?, base);
    Ok(())
}

#[test]
fn answer_carries_physical_identity_and_reserves_the_control_mapping()
-> Result<(), Box<dyn std::error::Error>> {
    let base = json!({
        "room_id": "Stage",
        "participant_id": "alice",
        "connection_id": "conn_opaque",
        "association": association("edge"),
        "control": {
            "client": [1001, 1002], "edge": [2001, 2002], "mid_extension_id": 3,
            "payload_type": 120, "repair_payload_type": 121
        },
        "profiles": [media(4, Direction::ClientToEdge)]
    });
    let mut answer: Bootstrap = serde_json::from_value(base.clone())?;
    answer.validate()?;
    assert_eq!(serde_json::to_value(&answer)?, base);
    let edge = answer.control.edge;
    answer.control.edge = answer.control.client;
    assert_eq!(answer.validate(), Err(InvalidBootstrap::Control));
    answer.control.edge = edge;
    answer.control.payload_type = 112;
    assert_eq!(answer.validate(), Err(InvalidBootstrap::Control));
    answer.control.payload_type = 120;
    answer.control.mid_extension_id = 2;
    assert_eq!(answer.validate(), Err(InvalidBootstrap::Control));
    Ok(())
}
