use super::*;
use serde_json::{Value, json};

fn attempt() -> ClientAttempt {
    ClientAttempt::prepare(
        vec![
            "192.0.2.1:50000".parse().unwrap(),
            "[2001:db8::1]:50001".parse().unwrap(),
        ],
        ConnectionLimits::default(),
        ConnectionEntropy::new([1; 32]),
    )
    .unwrap()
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
    let offer = serde_json::to_value(attempt().offer()).unwrap();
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
    let client = attempt();
    let reflected = serde_json::from_value(serde_json::to_value(client.offer()).unwrap()).unwrap();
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
