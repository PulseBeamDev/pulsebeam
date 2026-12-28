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

fn opaque(id: u32, direction: Direction) -> RtpProfile {
    RtpProfile {
        format: PayloadFormat::Opaque {
            clock_rate: Default::default(),
        },
        ..media(id, direction)
    }
}

#[test]
fn web_template_uses_only_the_applied_rtp_envelope() {
    let PayloadFormat::Media { codec } = media(1, Direction::ClientToEdge).format else {
        panic!()
    };
    let mut applied = crate::state::RtpParameters {
        extmap_allow_mixed: Some(true),
        mid: "reserved".into(),
        codec: Some(crate::state::RtpCodecParameters {
            payload_type: Some(109),
            rtx_payload_type: Some(110),
            format: Some(codec.into()),
            feedback: vec!["transport-cc".into()],
        }),
        header_extensions: vec![RtpHeaderExtensionParameters {
            id: 16,
            uri: "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01".into(),
        }],
        encodings: vec![crate::state::RtpEncodingParameters {
            ssrc: Some(7),
            rtx_ssrc: Some(9),
            ..Default::default()
        }],
        rtcp: Some(crate::state::RtcpParameters {
            cname: "reserved".into(),
            reduced_size: true,
        }),
    };
    let profile = |applied| {
        RtpProfile::from_applied_media(
            1,
            Direction::ClientToEdge,
            ResourceCarrier::Web,
            ExtensionForm::Mixed,
            applied,
        )
    };
    let selected = profile(&applied).unwrap();
    assert_eq!(selected.payload_type, 109);
    assert_eq!(selected.rtx_payload_type, Some(110));
    assert_eq!(selected.feedback, ["transport-cc"]);
    assert_eq!(selected.header_extensions, applied.header_extensions);
    assert_eq!(selected.rtcp_mode, RtcpMode::ReducedSize);
    assert!(selected.validate().is_err()); // not a Native template
    applied.mid = "different".into();
    applied.encodings.clear();
    assert_eq!(profile(&applied), Ok(selected.clone()));

    let selected = RtpProfile {
        header_extensions: vec![RtpHeaderExtensionParameters {
            id: 3,
            uri: MID_URI.into(),
        }],
        ..selected
    };
    let mut instance = crate::state::WebRtpInstance {
        mid: "cold".into(),
        cname: "physical".into(),
        encodings: vec![crate::state::web_rtp_instance::Encoding {
            primary: 41,
            repair: Some(42),
            rid: None,
            scalability_mode: None,
        }],
    };
    let attached = selected.attach_web_media(&instance).unwrap();
    assert_eq!(attached.mid, "cold");
    assert_eq!(attached.encodings[0].rtx_ssrc, Some(42));
    assert_eq!(attached.rtcp.as_ref().unwrap().cname, "physical");
    assert_eq!(profile(&attached), Ok(selected.clone()));
    assert_eq!(
        crate::state::WebRtpInstance::try_from(&attached),
        Ok(instance.clone())
    );
    let mut browser = WebResourceBootstrap {
        generation: 1_u64.try_into().unwrap(),
        sctp_packet_bytes: std::num::NonZeroU16::new(1058).unwrap(),
        media_packet_bytes: 1216_u16.try_into().unwrap(),
        profiles: vec![RtpProfile {
            payload_type: 45,
            rtx_payload_type: Some(46),
            ..selected.clone()
        }],
    };
    assert!(browser.applied_profiles().is_ok());
    let prepared = browser.profiles[0].attach_web_media(&instance).unwrap();
    assert_eq!(
        browser.select_media(Direction::ClientToEdge, &prepared),
        Ok(&browser.profiles[0])
    );
    assert!(
        browser
            .select_media(Direction::EdgeToClient, &prepared)
            .is_err()
    );
    browser.profiles[0].rtx_payload_type = Some(64);
    assert!(browser.applied_profiles().is_err());
    assert!(
        browser
            .select_media(Direction::ClientToEdge, &prepared)
            .is_err()
    );
    for repair in [None, Some(0), Some(41)] {
        instance.encodings[0].repair = repair;
        assert!(selected.attach_web_media(&instance).is_err());
    }
}

#[test]
fn applied_profiles_hold_direction_carrier_format_and_packet_budget() {
    use crate::state::{
        ControlIntent, ControlPublication, NativeRtpInstance, ResourceRequest, ResourceSettings,
        control_intent::Action, resource_request::Attachment,
    };
    use std::num::NonZeroUsize;

    let budget = NonZeroUsize::new(1152).unwrap();
    let upload = media(1, Direction::ClientToEdge);
    let profiles = AppliedProfiles::new(
        ResourceCarrier::Native,
        vec![
            (upload.clone(), budget),
            (media(2, Direction::EdgeToClient), budget),
        ],
    )
    .unwrap();
    let mut request = ResourceRequest {
        generation: 1,
        intent: Some(ControlIntent {
            resource: 1,
            revision: 1,
            action: Some(Action::Publication(ControlPublication {
                name: "voice".into(),
                profile_id: 1,
                settings: Some(ResourceSettings {
                    enabled: Some(true),
                    receive: None,
                }),
                ..ControlPublication::default()
            })),
        }),
        attachment: Some(Attachment::Native(NativeRtpInstance {
            require_descriptor: false,
            mid: "cold".into(),
            primary: 7,
            repair: Some(8),
            cname: "applied".into(),
        })),
    };
    assert_eq!(profiles.resolve(&request), Ok((&upload, budget)));
    let mut described = request.clone();
    let Some(Attachment::Native(instance)) = &mut described.attachment else {
        panic!()
    };
    instance.require_descriptor = true;
    assert!(profiles.resolve(&described).is_err());
    let mut video = upload.clone();
    video.format = PayloadFormat::Media {
        codec: CodecFormat::stock_h264(),
    };
    let resolve = |profile| {
        AppliedProfiles::new(ResourceCarrier::Native, vec![(profile, budget)])
            .unwrap()
            .resolve(&described)
            .is_ok()
    };
    assert!(!resolve(video.clone()));
    video.header_extensions.push(RtpHeaderExtensionParameters {
        id: 5,
        uri: crate::state::RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor
            .into(),
    });
    assert!(resolve(video));
    let web = AppliedProfiles::new(ResourceCarrier::Web, vec![(upload, budget)]).unwrap();
    assert!(web.resolve(&request).is_err());
    let Some(Attachment::Native(instance)) = &mut request.attachment else {
        panic!()
    };
    instance.repair = None;
    assert!(profiles.resolve(&request).is_err());
    request.attachment = None;
    let Some(Action::Publication(value)) = request
        .intent
        .as_mut()
        .and_then(|intent| intent.action.as_mut())
    else {
        panic!()
    };
    value.profile_id = 2;
    assert!(profiles.resolve(&request).is_err());
}

#[test]
fn channel_templates_are_scoped_by_direction_and_clock_not_sdp_payload_type() {
    use crate::state::{RtcpFeedback, RtpHeaderExtensionType};
    let mut sdp = media(1, Direction::ClientToEdge);
    sdp.payload_type = crate::data_endpoint::SCTP_RTP_PAYLOAD_TYPE;
    let mut browser = WebResourceBootstrap {
        generation: 1_u64.try_into().unwrap(),
        sctp_packet_bytes: std::num::NonZeroU16::new(1058).unwrap(),
        media_packet_bytes: 1216_u16.try_into().unwrap(),
        profiles: vec![sdp],
    };
    browser
        .profiles
        .extend(RtpProfile::sctp_templates(1).unwrap());
    assert!(browser.applied_profiles().is_ok());
    for direction in [Direction::ClientToEdge, Direction::EdgeToClient] {
        for clock in [OpaqueClock::Khz48, OpaqueClock::Khz90] {
            let profile = browser.select_sctp(direction, clock).unwrap();
            assert_eq!(profile.direction, direction);
            assert_eq!(profile.format, PayloadFormat::Opaque { clock_rate: clock });
            assert_eq!(profile.rtx_payload_type, None);
            assert_eq!(profile.feedback, [RtcpFeedback::NackPli.as_str()]);
            assert_eq!(profile.extension_form, ExtensionForm::TwoByte);
            for ext in [
                RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor,
                RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime,
            ] {
                assert!(
                    profile
                        .header_extensions
                        .iter()
                        .any(|mapping| mapping.uri == ext.as_str())
                );
            }
        }
    }
    for (size, valid) in [(1036, true), (1058, true), (1059, false), (12, false)] {
        browser.sctp_packet_bytes = std::num::NonZeroU16::new(size).unwrap();
        assert_eq!(browser.applied_profiles().is_ok(), valid);
    }
    browser.sctp_packet_bytes = std::num::NonZeroU16::new(1058).unwrap();
    let channel = browser.profiles[1].clone();
    browser.profiles[1].header_extensions[0] = channel.header_extensions[1].clone();
    assert!(browser.applied_profiles().is_err());
    browser.profiles[1] = channel.clone();
    browser.profiles[1].feedback.push(CCFB.into());
    assert!(browser.applied_profiles().is_err());
    browser.profiles[1] = channel.clone();
    browser.profiles.push(RtpProfile { id: 6, ..channel });
    assert!(browser.applied_profiles().is_err());
}

#[test]
fn exact_profiles_round_trip_without_reinterpreting_direction()
-> Result<(), Box<dyn std::error::Error>> {
    let upload = media(17, Direction::ClientToEdge);
    let download = opaque(3, Direction::EdgeToClient);
    let table = ProfileTable::new(vec![upload.clone(), download.clone()])?;
    let json = serde_json::to_value(&table)?;
    assert_eq!(json[0]["direction"], "edge_to_client");
    assert_eq!(
        json[0]["format"],
        json!({"kind": "opaque", "clock_rate": 90000})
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
fn opaque_choices_are_independent_of_the_sampling_clock() {
    use crate::state::RtpHeaderExtensionType::{
        RtpHeaderExtensionAbsoluteCaptureTime as Act,
        RtpHeaderExtensionWebRtcDependencyDescriptor as Dd,
    };
    let mut data = opaque(1, Direction::ClientToEdge);
    let budget = std::num::NonZeroUsize::new(1216).unwrap();
    let requirements = OpaqueRequirements {
        portable_bytes: None,
        service: OpaqueService::LowDelay,
        forwarding: OpaqueForwarding::Described,
        capture_time: true,
        refreshable: true,
    };
    for (rate, clock) in [(48_000, OpaqueClock::Khz48), (90_000, OpaqueClock::Khz90)] {
        data.format = PayloadFormat::Opaque {
            clock_rate: OpaqueClock::try_from(rate).unwrap(),
        };
        let bare = data.opaque(ResourceCarrier::Native, budget).unwrap();
        assert_eq!(bare.clock, clock);
        assert!(bare.permits(OpaqueRequirements::default(), OpaqueService::Normal));
        assert!(!bare.permits(requirements, OpaqueService::LowDelay));
        let mut described = data.clone();
        described.feedback.push("nack pli".into());
        for (id, extension) in [(4, Dd), (5, Act)] {
            assert!(
                !described
                    .opaque(ResourceCarrier::Native, budget)
                    .unwrap()
                    .permits(requirements, OpaqueService::LowDelay)
            );
            described
                .header_extensions
                .push(RtpHeaderExtensionParameters {
                    id,
                    uri: extension.into(),
                });
        }
        let profile = described.opaque(ResourceCarrier::Native, budget).unwrap();
        assert!(profile.permits(requirements, OpaqueService::LowDelay));
        assert!(!profile.permits(requirements, OpaqueService::Normal));
        assert!(
            described
                .opaque(
                    ResourceCarrier::Native,
                    std::num::NonZeroUsize::new(1217).unwrap()
                )
                .is_err()
        );
        described.rtx_payload_type = None;
        assert!(described.validate().is_err());
    }
    assert!(
        serde_json::from_value::<PayloadFormat>(json!({"kind":"opaque","clock_rate":44100}))
            .is_err()
    );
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
        ProfileTable::new(vec![upload.clone(), opaque(3, Direction::ClientToEdge)]),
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
    for pt in [0, 63, 95, 126, 127] {
        let mut invalid = profile.clone();
        invalid.payload_type = pt;
        assert!(invalid.validate().is_err());
        invalid.payload_type = 111;
        invalid.rtx_payload_type = Some(pt);
        assert!(invalid.validate().is_err());
    }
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
                "opaque": [{"clock_rate": 90000, "feedback": ["ack ccfb"], "rtx_supported": false}]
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
            .opaque
            .is_empty()
    );
    assert!(
        request
            .capabilities
            .get(Direction::EdgeToClient)
            .opaque
            .first()
            .is_some_and(|capability| capability.clock_rate == OpaqueClock::Khz90)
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
            "payload_type": 126, "repair_payload_type": 127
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
    answer.control.payload_type = 126;
    answer.control.mid_extension_id = 2;
    assert_eq!(answer.validate(), Err(InvalidBootstrap::Control));
    Ok(())
}
