use super::*;
use serde_json::{Value, json};

fn prepare_with(offered: DirectionalCapabilities) -> (ClientAttempt, UdpAssociation) {
    ClientAttempt::prepare(
        1,
        offered,
        vec![
            "192.0.2.1:50000".parse().unwrap(),
            "[2001:db8::1]:50001".parse().unwrap(),
        ],
        ConnectionLimits::default(),
        ConnectionEntropy::new([1; 32]),
    )
    .unwrap()
}

fn prepare() -> (ClientAttempt, UdpAssociation) {
    let direction = native_lite::DirectionCapabilities {
        rtp: Default::default(),
        extension_forms: vec![],
        byte_record: None,
    };
    prepare_with(DirectionalCapabilities {
        client_to_edge: direction.clone(),
        edge_to_client: direction,
    })
}

fn attempt() -> ClientAttempt {
    prepare().0
}

fn edge_facts() -> Value {
    let fingerprint = [2_u8; 32];
    json!({
        "role": "edge",
        "ice_ufrag": "edge",
        "ice_password": "abcdefghijklmnopqrstuvwxyz",
        "fingerprint_sha256": fingerprint,
        "candidates": ["192.0.2.2:41000"],
    })
}

#[test]
fn transport_facts_decode_with_fixed_shape_and_bounds() {
    let (_, association) = prepare();
    assert_eq!(format!("{association:?}"), "UdpAssociation([REDACTED])");
    let offer = serde_json::to_value(association).unwrap();
    assert_eq!(offer["role"], "client");
    assert_eq!(
        offer["candidates"],
        json!(["192.0.2.1:50000", "[2001:db8::1]:50001"])
    );
    assert!(serde_json::from_value::<UdpAssociation>(offer).is_ok());

    for (key, malformed) in [
        ("ice_ufrag", json!("a".repeat(257))),
        ("ice_password", json!("short")),
        ("fingerprint_sha256", json!([1, 2])),
        ("candidates", json!([])),
        ("candidates", json!(vec!["192.0.2.2:41000"; 17])),
        ("role", json!("actpass")),
        ("profile", json!("unsupported")),
    ] {
        let mut facts = edge_facts();
        facts[key] = malformed;
        assert!(
            serde_json::from_value::<UdpAssociation>(facts).is_err(),
            "{key}"
        );
    }
}

#[test]
fn connect_consumes_edge_facts_and_requires_rfc8888() {
    let capabilities = |feedback| RtpCapabilities {
        codecs: Vec::new(),
        extensions: Default::default(),
        feedback,
        limits: Default::default(),
    };
    let at = Instant::now();
    let control = ControlBinding {
        client: [10, 11],
        edge: [12, 13],
        payload_type: 114,
        repair_payload_type: 115,
        mid_extension_id: 1,
    };
    let (client, reflected) = prepare();
    assert!(matches!(
        client.connect(
            reflected,
            control,
            capabilities(PacketFeedbackKind::Rfc8888),
            at
        ),
        Err(BootstrapError::UnexpectedRole)
    ));

    let edge = || serde_json::from_value(edge_facts()).unwrap();
    assert!(matches!(
        attempt().connect(
            edge(),
            control,
            capabilities(PacketFeedbackKind::TransportWide),
            at
        ),
        Err(BootstrapError::UnsupportedFeedback)
    ));
    for invalid in [
        ControlBinding {
            mid_extension_id: 0,
            ..control
        },
        ControlBinding {
            client: [0, 11],
            ..control
        },
        ControlBinding {
            edge: [12, 10],
            ..control
        },
        ControlBinding {
            repair_payload_type: 114,
            ..control
        },
        ControlBinding {
            payload_type: 65,
            ..control
        },
    ] {
        assert!(
            attempt()
                .connect(
                    edge(),
                    invalid,
                    capabilities(PacketFeedbackKind::Rfc8888),
                    at
                )
                .is_err()
        );
    }
    let (rtc, _) = attempt()
        .connect(
            edge(),
            control,
            capabilities(PacketFeedbackKind::Rfc8888),
            at,
        )
        .unwrap();
    let config = rtc.rtp_configuration().unwrap();
    assert_eq!(config.outbound[0].encodings[0].primary, control.client[0]);
    assert_eq!(config.inbound[0].encodings[0].primary, control.edge[0]);
    assert_eq!(config.inbound[0].codec.payload_type, control.payload_type);
}

#[test]
fn establishes_only_offered_profiles_and_installs_exact_byte_record_facts() {
    use pulsebeam_proto::{
        native_lite::{
            ByteRecordCapability, Direction, DirectionCapabilities, ExtensionForm, PayloadFormat,
            ProfileTable, RtpProfile,
        },
        state as wire,
    };
    let feedback = ["ack ccfb".to_owned(), "nack".to_owned()].to_vec();
    let directional = DirectionCapabilities {
        rtp: wire::RtpCapabilities {
            header_extensions: vec![pulsebeam_rtc::MID_EXTENSION.into()],
            rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            ..Default::default()
        },
        extension_forms: vec![ExtensionForm::OneByte],
        byte_record: Some(ByteRecordCapability {
            clock_rate: 90_000,
            feedback: feedback.clone(),
            rtx_supported: true,
        }),
    };
    let mut offered = DirectionalCapabilities {
        client_to_edge: directional.clone(),
        edge_to_client: DirectionCapabilities {
            byte_record: None,
            ..directional
        },
    };
    let profile = RtpProfile {
        id: 4,
        direction: Direction::ClientToEdge,
        format: PayloadFormat::ByteRecord { clock_rate: 90_000 },
        payload_type: 107,
        rtx_payload_type: Some(108),
        header_extensions: vec![wire::RtpHeaderExtensionParameters {
            id: 3,
            uri: pulsebeam_rtc::MID_EXTENSION.into(),
        }],
        extension_form: ExtensionForm::OneByte,
        rtcp_mode: wire::RtcpMode::ReducedSize,
        feedback,
    };
    let answer = |profile| Bootstrap {
        room_id: "room".into(),
        participant_id: "alice".into(),
        connection_id: "connection".into(),
        association: serde_json::from_value(edge_facts()).unwrap(),
        control: ControlBinding {
            client: [10, 11],
            edge: [12, 13],
            payload_type: 114,
            repair_payload_type: 115,
            mid_extension_id: 3,
        },
        profiles: ProfileTable::new(vec![profile]).unwrap(),
    };
    let at = Instant::now();
    assert!(matches!(
        prepare_with(offered.clone()).0.establish(
            1,
            answer(RtpProfile {
                direction: Direction::EdgeToClient,
                ..profile.clone()
            }),
            at
        ),
        Err(BootstrapError::Profiles(_))
    ));
    offered
        .client_to_edge
        .byte_record
        .as_mut()
        .unwrap()
        .rtx_supported = false;
    assert!(matches!(
        prepare_with(offered.clone())
            .0
            .establish(1, answer(profile.clone()), at),
        Err(BootstrapError::Profiles(_))
    ));
    offered
        .client_to_edge
        .byte_record
        .as_mut()
        .unwrap()
        .rtx_supported = true;
    assert!(matches!(
        prepare_with(offered.clone())
            .0
            .establish(2, answer(profile.clone()), at),
        Err(BootstrapError::Generation)
    ));
    let ClientSession {
        mut rtc, profiles, ..
    } = prepare_with(offered)
        .0
        .establish(1, answer(profile), at)
        .unwrap();
    let instance = wire::LiteRtpInstance {
        mid: "bytes".into(),
        primary: 401,
        repair: Some(402),
        cname: "alice".into(),
    };
    assert!(
        profiles
            .binding(Direction::EdgeToClient, 4, &instance)
            .is_err()
    );
    let binding = profiles
        .binding(Direction::ClientToEdge, 4, &instance)
        .unwrap();
    let mut short = binding.clone();
    short.mid = "abc".into();
    // A three-byte MID consumes exactly one aligned word in one-byte form.
    assert_eq!(
        short.udp_payload_budget(instance.primary, &[], 1_232),
        Some(1_232 - 12 - 4 - 4 - 16 - 2)
    );
    let lifetime = byte_record::Lifetime {
        scope: pulsebeam_rtc::MediaScope::new(1.try_into().unwrap()),
        clock_origin: at,
    };
    let config = byte_record::SendConfig {
        first_sequence: 10,
        max_udp_bytes: 1_232,
    };
    assert!(matches!(
        profiles.install_byte_record_sender(
            &mut rtc,
            4,
            &instance,
            lifetime,
            byte_record::SendConfig {
                max_udp_bytes: 40,
                ..config
            },
        ),
        Err(byte_record::InstallError::Budget)
    ));
    let mut sender = profiles
        .install_byte_record_sender(&mut rtc, 4, &instance, lifetime, config)
        .unwrap();
    assert!(matches!(
        profiles.install_byte_record_sender(
            &mut rtc,
            4,
            &wire::LiteRtpInstance {
                primary: 501,
                repair: Some(502),
                ..instance.clone()
            },
            lifetime,
            config,
        ),
        Err(byte_record::InstallError::Collision)
    ));
    assert_eq!(
        rtc.rtp_configuration()
            .unwrap()
            .outbound
            .iter()
            .find(|current| current.mid == "bytes"),
        Some(&binding)
    );
    sender.retire(&mut rtc).unwrap();
    assert!(matches!(
        profiles.install_byte_record_sender(&mut rtc, 4, &instance, lifetime, config),
        Err(byte_record::InstallError::Collision)
    ));
}
