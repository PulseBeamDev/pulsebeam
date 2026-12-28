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
    let direction = native::DirectionCapabilities {
        rtp: Default::default(),
        extension_forms: vec![],
        opaque: vec![],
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
        payload_type: 126,
        repair_payload_type: 127,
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
            repair_payload_type: 126,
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
fn establishes_only_offered_profiles_and_installs_exact_opaque_facts() {
    use pulsebeam_proto::{
        native::{
            Direction, DirectionCapabilities, ExtensionForm, OpaqueCapability, PayloadFormat,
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
        opaque: vec![OpaqueCapability {
            clock_rate: Default::default(),
            feedback: feedback.clone(),
            rtx_supported: true,
        }],
    };
    let mut offered = DirectionalCapabilities {
        client_to_edge: directional.clone(),
        edge_to_client: DirectionCapabilities {
            opaque: vec![],
            ..directional
        },
    };
    let profile = RtpProfile {
        id: 4,
        direction: Direction::ClientToEdge,
        format: PayloadFormat::Opaque {
            clock_rate: Default::default(),
        },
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
            payload_type: 126,
            repair_payload_type: 127,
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
        .opaque
        .first_mut()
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
        .opaque
        .first_mut()
        .unwrap()
        .rtx_supported = true;
    assert!(matches!(
        prepare_with(offered.clone())
            .0
            .establish(2, answer(profile.clone()), at),
        Err(BootstrapError::Generation)
    ));
    let mut session = prepare_with(offered)
        .0
        .establish(1, answer(profile), at)
        .unwrap();
    let pump::Output::Send(first) = session.poll_output(at).unwrap() else {
        panic!("controlling ICE must start without a consumer");
    };
    let request = first.datagram().unwrap();
    assert_eq!(request.payload.get(..2), Some([0, 1].as_slice()));
    assert_eq!(
        request.payload.get(4..8),
        Some([0x21, 0x12, 0xa4, 0x42].as_slice())
    );
    let oversized = pump::Datagram {
        local: request.local,
        remote: request.remote,
        ecn: None,
        payload: &[0; 1233],
    };
    let original = request.payload.to_vec();
    first.complete(false).unwrap();
    for accept in [false, true] {
        let pump::Output::Send(retry) = session.poll_output(at).unwrap() else {
            panic!("blocked writer lost ICE check");
        };
        let packet = retry.datagram().unwrap();
        assert_eq!(
            (packet.local, packet.remote),
            (oversized.local, oversized.remote)
        );
        assert_eq!(packet.payload, original);
        if accept {
            retry.complete(true).unwrap();
        }
    }
    assert!(matches!(
        session.receive_udp(at, at, oversized),
        Err(pump::ReceiveError::InputLimitExceeded)
    ));
    let wake = (0..16).find_map(|_| match session.poll_output(at).unwrap() {
        pump::Output::Idle(Some(wake)) if wake > at => Some(wake),
        pump::Output::Idle(Some(_)) => None,
        pump::Output::Send(write) => {
            assert_ne!(write.datagram().unwrap().payload, original);
            write.complete(true).unwrap();
            None
        }
        pump::Output::Event(event) => panic!("unexpected startup event {event:?}"),
        _ => panic!("ICE checks stopped before receiving any reply"),
    });
    assert!(wake.is_some(), "startup did not yield to its ICE timer");
    let ClientSession {
        mut rtc, profiles, ..
    } = session;
    let instance = wire::NativeRtpInstance {
        require_descriptor: false,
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
    assert!(
        binding
            .udp_payload_budget(instance.primary, &[], 40)
            .is_none()
    );
    bindings::install(&mut rtc, Direction::ClientToEdge, binding.clone()).unwrap();
    let duplicate = profiles
        .binding(
            Direction::ClientToEdge,
            4,
            &wire::NativeRtpInstance {
                primary: 501,
                repair: Some(502),
                ..instance.clone()
            },
        )
        .unwrap();
    assert!(matches!(
        bindings::install(&mut rtc, Direction::ClientToEdge, duplicate),
        Err(bindings::Error::Collision)
    ));
    assert_eq!(
        rtc.rtp_configuration()
            .unwrap()
            .outbound
            .iter()
            .find(|current| current.mid == "bytes"),
        Some(&binding)
    );
    bindings::retire(&mut rtc, instance.primary).unwrap();
    assert!(matches!(
        bindings::install(&mut rtc, Direction::ClientToEdge, binding),
        Err(bindings::Error::Collision)
    ));
}
