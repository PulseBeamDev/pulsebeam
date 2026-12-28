use super::*;
use crate::{ConnectionConfig, ConnectionEntropy, LocalCandidate, RtcConnection, SdpOffer};
use std::time::Instant;

#[path = "patch_proof.rs"]
mod patch_proof;

fn codec() -> RtpCodecParameters {
    RtpCodecParameters {
        name: Some("vp8".into()),
        clock_rate: 90000,
        channels: None,
        fmtp: BTreeMap::new(),
        feedback: ["transport-cc".into(), "nack".into()].into_iter().collect(),
    }
}
fn capabilities() -> RtpCapabilities {
    RtpCapabilities {
        codecs: vec![RtpCodecCapability {
            parameters: codec(),
            repair: true,
        }],
        extensions: [
            MID_EXTENSION,
            TWCC_EXTENSION,
            RID_EXTENSION,
            REPAIRED_RID_EXTENSION,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        feedback: PacketFeedbackKind::TransportWide,
        limits: RtpConfigurationLimits::default(),
    }
}
fn binding(mid: &str, primary: u32) -> RtpBinding {
    RtpBinding {
        extmap_allow_mixed: None,
        mid: mid.into(),
        kind: MediaKind::Video,
        rtcp: RtcpParameters {
            cname: "typed-fixture".into(),
            reduced_size: false,
        },
        codec: RtpCodec {
            payload_type: 96,
            parameters: codec(),
            repair_payload_type: Some(97),
        },
        extensions: [
            MID_EXTENSION,
            TWCC_EXTENSION,
            RID_EXTENSION,
            REPAIRED_RID_EXTENSION,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, uri)| RtpExtensionMapping {
            id: u8::try_from(i.checked_add(1).unwrap()).unwrap(),
            uri: uri.into(),
        })
        .collect(),
        encodings: vec![RtpEncoding {
            primary,
            repair: primary.checked_add(1),
            rid: None,
            active: true,
        }],
    }
}
fn opaque_capabilities() -> RtpCapabilities {
    RtpCapabilities {
        codecs: vec![RtpCodecCapability {
            parameters: RtpCodecParameters::opaque(
                90_000,
                ["ack ccfb".into(), "nack".into()].into(),
            ),
            repair: true,
        }],
        extensions: [MID_EXTENSION.to_owned()].into(),
        feedback: PacketFeedbackKind::Rfc8888,
        limits: RtpConfigurationLimits::default(),
    }
}

fn opaque_binding() -> RtpBinding {
    let mut data = binding("data", 100);
    data.kind = MediaKind::Data;
    data.codec.parameters =
        RtpCodecParameters::opaque(90_000, ["ack ccfb".into(), "nack".into()].into());
    data.extensions.retain(|ext| ext.uri == MID_EXTENSION);
    data
}

#[test]
fn opaque_compiler_requires_exact_typed_format_and_rtx_feedback() {
    let caps = opaque_capabilities();
    assert!(matches!(
        ConnectionConfig {
            rtp_capabilities: Some(caps.clone()),
            ..Default::default()
        }
        .validate(),
        Err(crate::AcceptError::InvalidConfiguration)
    ));
    assert_eq!(
        connection().set_rtp_capabilities(caps.clone()),
        Err(RtpConfigurationError::Unsupported)
    );

    let compiler = RtpBindingCompiler::new(caps).unwrap();
    let mut data = opaque_binding();
    assert_eq!(
        data.codec.parameters.profile(),
        Some(crate::CodecProfile::Opaque)
    );
    assert!(compiler.compile(data.clone()).is_ok());

    for pt in [95, 126, 127] {
        let mut reserved = data.clone();
        reserved.codec.payload_type = pt;
        assert!(compiler.compile(reserved).is_err());
        let mut reserved = data.clone();
        reserved.codec.repair_payload_type = Some(pt);
        assert!(compiler.compile(reserved).is_err());
    }
    let mut extra = data.clone();
    extra.encodings.push(RtpEncoding {
        primary: 700,
        repair: Some(701),
        rid: None,
        active: true,
    });
    assert!(compiler.compile(extra).is_err());

    data.encodings[0].repair = None;
    data.codec.repair_payload_type = None;
    assert!(matches!(
        compiler.compile(data.clone()),
        Err(RtpConfigurationError::Invalid)
    ));
    data.codec.parameters = RtpCodecParameters::opaque(90_000, ["ack ccfb".into()].into());
    assert!(compiler.compile(data.clone()).is_ok());

    let mutations: [fn(&mut RtpCodecParameters); 5] = [
        |codec| codec.clock_rate = 44_100,
        |codec| codec.channels = Some(1),
        |codec| {
            codec.fmtp.insert("extra".to_owned(), "1".to_owned());
        },
        |codec| codec.feedback.clear(),
        |codec| {
            codec.feedback.insert("transport-cc".to_owned());
        },
    ];
    for mutate in mutations {
        let mut bad = data.clone();
        mutate(&mut bad.codec.parameters);
        assert!(matches!(
            compiler.compile(bad),
            Err(RtpConfigurationError::Unsupported)
        ));
    }
    data.kind = MediaKind::Video;
    assert!(matches!(
        compiler.compile(data),
        Err(RtpConfigurationError::Invalid)
    ));
}

#[test]
fn typed_udp_bootstrap_repairs_and_revokes_opaque_data_without_disturbing_control() {
    use crate::{
        BoundedRtp, CONTROL_MID, Event, NetworkInput, Output, RtpWrite, TransmitKind,
        TransmitTarget, UdpRtpBootstrap, UdpRtpControl, UdpRtpRole, WriteError,
    };
    use std::time::Duration;

    let tick = Duration::from_millis(10);
    let prepare = |address: &str, seed| {
        UdpRtpBootstrap::prepare(
            vec![address.parse().unwrap()],
            None,
            crate::ConnectionLimits {
                max_inbound_data_message_bytes: usize::MAX,
                max_buffered_data_bytes: usize::MAX,
                max_data_runtime_bytes: 0,
                ..Default::default()
            },
            ConnectionEntropy::new([seed; 32]),
        )
        .unwrap()
    };
    let a = prepare("192.0.2.1:50000", 1);
    let b = prepare("192.0.2.2:41000", 2);
    let a_params = a.parameters().clone();
    let b_params = b.parameters().clone();
    use pulsebeam_core::dd::WEBRTC_URI as DD;
    use pulsebeam_core::rtp_wire::ABS_CAPTURE_TIME_URI;
    let mut capabilities = opaque_capabilities();
    let mut video = binding("video", 200);
    video.codec.payload_type = 98;
    video.codec.repair_payload_type = Some(99);
    video.codec.parameters = ccfb_capabilities().codecs.remove(0).parameters;
    video
        .codec
        .parameters
        .feedback
        .extend(["ccm fir".into(), "nack pli".into()]);
    video
        .extensions
        .retain(|extension| extension.uri == MID_EXTENSION);
    video
        .extensions
        .extend(
            [(36, DD), (42, ABS_CAPTURE_TIME_URI)].map(|(id, uri)| RtpExtensionMapping {
                id,
                uri: uri.into(),
            }),
        );
    capabilities
        .extensions
        .extend([DD.into(), ABS_CAPTURE_TIME_URI.into()]);
    capabilities.codecs.push(RtpCodecCapability {
        parameters: video.codec.parameters.clone(),
        repair: true,
    });
    let mut now = Instant::now();
    let control = UdpRtpControl {
        client: [10, 11],
        edge: [12, 13],
        payload_type: 110,
        repair_payload_type: 111,
        mid_extension_id: 1,
    };
    let (mut client, mut client_control) = a
        .connect_with_control(
            b_params,
            UdpRtpRole::Client,
            capabilities.clone(),
            control,
            now,
        )
        .unwrap();
    let (mut edge, mut edge_control) = b
        .connect_with_control(a_params, UdpRtpRole::Edge, capabilities, control, now)
        .unwrap();
    client.assert_rtp_only();
    edge.assert_rtp_only();
    assert_eq!(
        edge.update_rtp(RtpConfigurationPatch {
            remove_encodings: [control.client[0]].into(),
            ..Default::default()
        }),
        Err(RtpConfigurationError::Invalid)
    );
    assert_eq!(
        edge.set_rtp_encoding_active(control.edge[0], false),
        Err(RtpConfigurationError::Invalid)
    );

    let data = opaque_binding();
    let mut reserved = data.clone();
    reserved.mid = CONTROL_MID.to_owned();
    assert_eq!(
        client.update_rtp(RtpConfigurationPatch {
            outbound: vec![reserved],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Invalid)
    );
    client
        .update_rtp(RtpConfigurationPatch {
            outbound: vec![data.clone()],
            ..Default::default()
        })
        .unwrap();
    edge.update_rtp(RtpConfigurationPatch {
        inbound: vec![data.clone()],
        ..Default::default()
    })
    .unwrap();
    let receive = edge.rtp_receive_binding(100).unwrap();
    assert_eq!(
        receive.primary_codec.profile,
        Some(crate::CodecProfile::Opaque)
    );
    assert_eq!(receive.declared_repair_ssrc, Some(101));

    let control_payloads = [b"edge".as_slice().into(), b"client".as_slice().into()];
    let mut control_sent = [false; 2];
    let mut control_received = [false; 2];
    const CAP: usize = 1_200;
    // RTP header, one-byte header-extension block containing MID "data", AEAD tag, RTX OSN.
    const WIRE_OVERHEAD: usize = 12 + 4 + 8 + 16 + 2;
    let payloads: [&[u8]; 6] = [
        &[0xfd; CAP - WIRE_OVERHEAD],
        b"\0\xff",
        &[0x42],
        &[0x81],
        &[0xfc],
        &[0x37],
    ];
    let sample = |sequence: u64| RtpWrite {
        sequence,
        timestamp: 90_000,
        marker: sequence == 102,
        payload: payloads[usize::try_from(sequence - 100).unwrap()].into(),
        extensions: Vec::new(),
    };
    let bounded = |max_wire_bytes| BoundedRtp {
        max_wire_bytes,
        max_primary_wire_bytes: None,
        clock: None,
        scope: None,
        replace_queued: false,
    };
    let mut sequence = 100;
    let mut received = Vec::new();
    let mut originals = 0_u8;
    let mut repaired = false;
    let mut stale = None;
    let mut sealed = None;
    let mut revoked = false;
    let after_revoke = b"still control".as_slice().into();
    let mut control_after_revoke = false;
    'data: for _ in 0..1_000 {
        now += tick;
        for (direction, from_client) in [true, false].into_iter().enumerate() {
            let (from, to, control_reader) = if from_client {
                (&mut client, &mut edge, &client_control)
            } else {
                (&mut edge, &mut client, &edge_control)
            };
            for _ in 0..32 {
                from.assert_rtp_only();
                let output = match from.poll_for_handoff(now, None) {
                    Output::Handoff { id, transmit, .. } => {
                        if matches!(transmit.kind, TransmitKind::Original { ssrc: 100 })
                            && originals == 4
                        {
                            assert!(!revoked);
                            sealed = Some(id);
                            break;
                        }
                        if matches!(transmit.kind, TransmitKind::Original { ssrc: 100 })
                            && originals == 2
                        {
                            assert!(from.submit_handoff(id));
                            let mut sibling = video.clone();
                            sibling.encodings[0].primary = 300;
                            sibling.encodings[0].repair = Some(301);
                            from.update_rtp(RtpConfigurationPatch {
                                outbound: vec![sibling],
                                ..Default::default()
                            })
                            .unwrap();
                            from.write_rtp_bounded(
                                now,
                                "video",
                                Some(300),
                                sample(100),
                                BoundedRtp {
                                    replace_queued: true,
                                    ..bounded(CAP)
                                },
                            )
                            .unwrap();
                            from.discard_pending_rtp("video").unwrap();
                            from.update_rtp(RtpConfigurationPatch {
                                remove_encodings: [300].into(),
                                ..Default::default()
                            })
                            .unwrap();
                            assert!(from.handoff_pending(id));
                        }
                        assert!(from.resolve_handoff(id, true));
                        Output::Transmit(transmit)
                    }
                    output => output,
                };
                match output {
                    Output::Transmit(tx) => {
                        let TransmitTarget::Udp { local, remote, ecn } = tx.target else {
                            panic!("typed bootstrap selected a non-UDP path");
                        };
                        let wire_bytes = tx.payload.len();
                        let input = NetworkInput::Udp {
                            local: remote,
                            remote: local,
                            ecn,
                            payload: tx.payload,
                        };
                        match tx.kind {
                            TransmitKind::Original { ssrc: 100 } => {
                                assert!(!revoked);
                                assert!(wire_bytes <= CAP);
                                originals += 1;
                                match originals {
                                    2 => continue,
                                    4 => {
                                        stale = Some(input);
                                        continue;
                                    }
                                    _ => (),
                                }
                            }
                            TransmitKind::Repair { ssrc: 101 } => {
                                assert!(!revoked);
                                assert!(wire_bytes <= CAP);
                                repaired = true;
                            }
                            _ => (),
                        }
                        to.receive(now, now, input).unwrap();
                    }
                    Output::Event(ref event @ Event::Rtp { ref mid, .. })
                        if mid.as_ref() == CONTROL_MID =>
                    {
                        let payload = control_reader.receive_payload(event).unwrap();
                        if revoked {
                            assert!(!from_client);
                            assert!(
                                to.test_feedback_received_packets() > 0,
                                "the client received CCFB"
                            );
                            assert_eq!(payload, &after_revoke);
                            control_after_revoke = true;
                            break 'data;
                        }
                        assert_eq!(payload, &control_payloads[direction]);
                        control_received[direction] = true;
                    }
                    Output::Event(Event::Rtp { mid, packet, .. }) => {
                        assert!(!from_client && !revoked);
                        assert_eq!(mid.as_ref(), "data");
                        assert_eq!(packet.header.ssrc, 100);
                        assert_eq!(packet.header.payload_type, 96);
                        let seq = u64::from(packet.header.sequence);
                        let expected = sample(seq);
                        assert_eq!(packet.payload, expected.payload);
                        assert_eq!(packet.header.timestamp, expected.timestamp);
                        assert_eq!(packet.header.marker, expected.marker);
                        received.push(seq);
                    }
                    Output::Event(Event::DataChannel(_)) => panic!("typed connection started SCTP"),
                    Output::Event(_) => (),
                    Output::Idle { .. } => break,
                    output => panic!("unexpected typed connection output: {output:?}"),
                }
            }
        }
        if revoked {
            continue;
        }
        if let Some(sealed) = sealed {
            let stale = stale.take().unwrap();
            assert!(client.handoff_pending(sealed));
            assert!(repaired);
            assert_eq!(received, [100, 102, 101]);
            assert_eq!(edge.request_keyframe(100), Err(WriteError::UnknownEncoding));
            assert_eq!(
                edge.retire_encoding(control.client[0]),
                Err(WriteError::InvalidState)
            );
            client
                .write_rtp_bounded(now, "data", Some(100), sample(105), bounded(CAP))
                .unwrap();
            for connection in [&mut client, &mut edge] {
                connection
                    .update_rtp(RtpConfigurationPatch {
                        remove_encodings: [100].into(),
                        ..Default::default()
                    })
                    .unwrap();
            }
            assert!(!client.handoff_pending(sealed));
            assert!(!client.resolve_handoff(sealed, true));
            assert!(edge.rtp_receive_binding(100).is_none());
            assert!(edge.rtp_ssrc_reserved(100) && edge.rtp_ssrc_reserved(101));
            assert_eq!(
                client
                    .write_rtp_bounded(now, "data", Some(100), sample(104), bounded(CAP))
                    .unwrap_err()
                    .reason,
                WriteError::UnknownStream
            );
            assert_eq!(
                edge.update_rtp(RtpConfigurationPatch {
                    inbound: vec![data.clone()],
                    ..Default::default()
                }),
                Err(RtpConfigurationError::Collision)
            );
            edge.receive(now, now, stale).unwrap();
            client_control
                .write_payload(&mut client, now, &after_revoke, CAP)
                .unwrap();
            revoked = true;
            continue;
        }
        for (direction, (writer, control)) in [
            (&mut edge, &mut edge_control),
            (&mut client, &mut client_control),
        ]
        .into_iter()
        .enumerate()
        {
            if !control_sent[direction] {
                match control.write_payload(writer, now, &control_payloads[direction], CAP) {
                    Ok(()) => control_sent[direction] = true,
                    Err(reason) => assert_eq!(reason, WriteError::InvalidState),
                }
            }
        }
        if sequence <= 103
            || sequence == 104 && received.len() == 3 && control_received == [true; 2]
        {
            if sequence == 100 && control_sent[1] {
                assert_eq!(
                    client
                        .write_rtp_bounded(
                            now,
                            "data",
                            Some(100),
                            sample(sequence),
                            bounded(CAP - 1)
                        )
                        .unwrap_err()
                        .reason,
                    WriteError::RtpTooLarge
                );
            }
            match client.write_rtp_bounded(now, "data", Some(100), sample(sequence), bounded(CAP)) {
                Ok(()) => sequence += 1,
                Err(error) => assert_eq!(error.reason, WriteError::InvalidState),
            }
        }
    }
    assert!(
        control_after_revoke,
        "typed UDP failed: repaired={repaired}, received={received:?}, revoked={revoked}"
    );
    let now = verify_protected_metadata(&mut client, &mut edge, now, video);
    for connection in [&mut client, &mut edge] {
        connection.assert_rtp_only();
        connection.abort();
        assert!(matches!(connection.poll(now), Output::Closed(_)));
        connection.assert_rtp_only();
    }
}

fn verify_protected_metadata(
    client: &mut RtcConnection,
    edge: &mut RtcConnection,
    mut now: Instant,
    binding: RtpBinding,
) -> Instant {
    use crate::{
        BoundedRtp, Event, NetworkInput, Output, RtpExtension, RtpWrite, TransmitKind,
        TransmitTarget, WriteError,
    };
    use pulsebeam_core::{fabric::MAX_UDP_PAYLOAD_BYTES, rtp_wire::ABS_CAPTURE_TIME_URI};
    use std::time::Duration;

    let mid = binding.mid.clone();
    let primary = binding.encodings[0].primary;
    let repair = binding.encodings[0].repair.unwrap();
    let dd = binding.extensions[1].uri.clone();
    client
        .update_rtp(RtpConfigurationPatch {
            outbound: vec![binding.clone()],
            ..Default::default()
        })
        .unwrap();
    const CAP: usize = MAX_UDP_PAYLOAD_BYTES as usize;
    // RTP, aligned two-byte MID/DD/ACT block, AEAD tag and RTX original sequence.
    const OVERHEAD: usize = 12 + 4 + 32 + 16 + 2;
    let sample = |sequence| RtpWrite {
        sequence,
        timestamp: 90_000,
        marker: true,
        payload: vec![0x71; if sequence == 101 { CAP - OVERHEAD } else { 8 }].into(),
        extensions: vec![
            RtpExtension {
                uri: dd.as_str().into(),
                value: b"\xc0\0\x01".as_slice().into(),
            },
            RtpExtension {
                uri: ABS_CAPTURE_TIME_URI.into(),
                value: [8; 16].as_slice().into(),
            },
        ],
    };
    let exact = sample(101);
    assert_eq!(
        binding.udp_payload_budget(primary, &exact.extensions, usize::MAX),
        Some(exact.payload.len())
    );
    assert_eq!(
        binding.udp_payload_budget(primary, &exact.extensions, CAP - 1),
        Some(exact.payload.len().checked_sub(1).unwrap())
    );
    edge.update_rtp(RtpConfigurationPatch {
        inbound: vec![binding],
        ..Default::default()
    })
    .unwrap();
    let scope = crate::MediaScope::new(std::num::NonZeroU128::MIN);
    let mut policy = BoundedRtp {
        max_wire_bytes: CAP - 1,
        max_primary_wire_bytes: None,
        clock: None,
        scope: Some(scope),
        replace_queued: false,
    };
    for uri in [pulsebeam_core::dd::URI, ABS_CAPTURE_TIME_URI] {
        let mut invalid = sample(100);
        invalid.extensions[0].uri = uri.into();
        invalid.extensions.truncate(1);
        let refused = client
            .write_rtp_bounded(now, &mid, Some(primary), invalid, policy)
            .unwrap_err();
        assert_eq!(refused.reason, WriteError::InvalidRtp);
        assert_eq!(refused.packet.extensions[0].uri.as_ref(), uri);
    }
    let retained = exact.payload.as_ptr();
    let refused = client
        .write_rtp_bounded(now, &mid, Some(primary), exact, policy)
        .unwrap_err();
    assert_eq!(refused.reason, WriteError::RtpTooLarge);
    assert_eq!(refused.packet.payload.as_ptr(), retained);
    policy.max_wire_bytes = CAP;
    for sequence in 100..=102 {
        client
            .write_rtp_bounded(now, &mid, Some(primary), sample(sequence), policy)
            .unwrap();
    }
    assert_eq!(
        client.stats().connection.feedback,
        Some(PacketFeedbackKind::Rfc8888)
    );
    let acknowledged = client.test_feedback_received_packets();
    let mut sent = 0_u8;
    let mut received = Vec::new();
    let mut protected_repair = false;
    let mut refresh = Vec::new();
    for _ in 0..20 {
        now = now.checked_add(Duration::from_millis(10)).unwrap();
        for from_client in [true, false] {
            let (from, to) = if from_client {
                (&mut *client, &mut *edge)
            } else {
                (&mut *edge, &mut *client)
            };
            for _ in 0..32 {
                let output = match from.poll(now) {
                    Output::Handoff {
                        id,
                        scope: offered,
                        transmit,
                    } => {
                        assert_eq!(offered, Some(scope));
                        // Loss below is after the protected send was accepted.
                        assert!(from.resolve_handoff(id, true));
                        Output::Transmit(transmit)
                    }
                    output => output,
                };
                match output {
                    Output::Transmit(tx) => {
                        match tx.kind {
                            TransmitKind::Original { ssrc } if ssrc == primary => {
                                sent = sent.checked_add(1).unwrap();
                                if sent == 2 {
                                    assert_eq!(tx.payload.len(), CAP - 2);
                                    continue;
                                }
                            }
                            TransmitKind::Repair { ssrc } if ssrc == repair => {
                                assert_eq!(tx.payload.len(), CAP);
                                protected_repair = true;
                            }
                            _ => (),
                        }
                        let TransmitTarget::Udp { local, remote, ecn } = tx.target else {
                            panic!("not a UDP path")
                        };
                        to.receive(
                            now,
                            now,
                            NetworkInput::Udp {
                                local: remote,
                                remote: local,
                                ecn,
                                payload: tx.payload,
                            },
                        )
                        .unwrap();
                    }
                    Output::Event(Event::Rtp { packet, .. }) if packet.header.ssrc == primary => {
                        let expected = sample(u64::from(packet.header.sequence));
                        assert_eq!(packet.payload, expected.payload);
                        assert_eq!(packet.extensions.len(), 3);
                        for extension in expected.extensions {
                            assert!(packet.extensions.contains(&extension));
                        }
                        received.push(packet.header.sequence);
                        if received.len() == 3 {
                            from.request_full_intra(now, primary).unwrap();
                            assert_eq!(
                                from.request_full_intra(now, primary),
                                Err(WriteError::WouldBlock)
                            );
                            from.request_keyframe(primary).unwrap();
                        }
                    }
                    Output::Event(Event::ScopedKeyframeRequested {
                        scope: target,
                        kind,
                        last_primary,
                    }) => {
                        assert!(from_client);
                        assert_eq!((target, last_primary), (scope, 102));
                        refresh.push(kind);
                    }
                    Output::Event(_) => (),
                    Output::Idle { .. } => break,
                    output => panic!("unexpected media output: {output:?}"),
                }
            }
        }
        if received.len() == 3
            && refresh.len() >= 2
            && client
                .test_feedback_received_packets()
                .saturating_sub(acknowledged)
                >= 3
        {
            break;
        }
    }
    assert_eq!(received, [100, 102, 101]);
    assert!(protected_repair);
    assert_eq!(refresh.len(), 2);
    assert!(refresh.contains(&crate::PictureRequest::Fir));
    assert!(refresh.contains(&crate::PictureRequest::Pli));
    assert!(
        client
            .test_feedback_received_packets()
            .saturating_sub(acknowledged)
            >= 3
    );
    // A pause discards the unissued tail, not the primary in the writer.
    // Even final removal cannot decide the disposition of the last send.
    for (sequence, written, remove) in [
        (103u64, false, false),
        (104, true, false),
        (105, true, true),
    ] {
        for index in [sequence, sequence.checked_add(1).unwrap()] {
            client
                .write_rtp_bounded(now, &mid, Some(primary), sample(index), policy)
                .unwrap();
        }
        let (id, transmit) = (0..20)
            .find_map(|_| {
                now = now.checked_add(Duration::from_millis(10)).unwrap();
                match client.poll(now) {
                    Output::Handoff { id, transmit, .. } => Some((id, transmit)),
                    _ => None,
                }
            })
            .expect("primary offered for retirement");
        assert_eq!(transmit.kind, TransmitKind::Original { ssrc: primary });
        assert!(client.submit_handoff(id));
        let committed = client.stats().connection.transmitted_rtp_bytes;
        if !written {
            let mut paused = client
                .rtp_configuration()
                .unwrap()
                .outbound
                .into_iter()
                .find(|binding| binding.mid == mid)
                .unwrap();
            paused.encodings[0].active = false;
            client
                .update_rtp(RtpConfigurationPatch {
                    outbound: vec![paused],
                    ..Default::default()
                })
                .unwrap();
        } else {
            client.discard_pending_rtp(&mid).unwrap();
            client.set_rtp_encoding_active(primary, false).unwrap();
        }
        let progress = client.rtp_egress_progress(&mid, Some(primary)).unwrap();
        assert_eq!(progress.issued, Some(sequence));
        if remove {
            client
                .update_rtp(RtpConfigurationPatch {
                    remove_encodings: [primary].into(),
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(client.resolve_handoff(id, written));
        assert!(!client.resolve_handoff(id, !written));
        let bytes = if written {
            transmit.payload.len() as u64
        } else {
            0
        };
        assert_eq!(
            client.stats().connection.transmitted_rtp_bytes,
            committed.checked_add(bytes).unwrap()
        );
        if remove {
            assert!(client.rtp_sender_mid(primary).is_none());
        } else {
            let settled = client.rtp_egress_progress(&mid, Some(primary)).unwrap();
            assert_eq!(
                settled.primary,
                if written {
                    Some(sequence)
                } else {
                    progress.primary
                }
            );
            assert_eq!(client.stats().connection.queued_media_bytes, 0);
            client.set_rtp_encoding_active(primary, true).unwrap();
        }
    }
    now
}

fn beyond_encoding_count() -> RtpConfiguration {
    let bindings = |prefix: &str, base: u32| {
        (0u32..257)
            .map(|index| {
                binding(
                    &format!("{prefix}{index}"),
                    base.checked_add(index.checked_mul(2).unwrap()).unwrap(),
                )
            })
            .collect()
    };
    RtpConfiguration {
        inbound: bindings("in", 10_000),
        outbound: bindings("out", 20_000),
    }
}
fn connection() -> RtcConnection {
    connection_with_limits(crate::ConnectionLimits::default())
}
fn connection_with_limits(limits: crate::ConnectionLimits) -> RtcConnection {
    let source = include_str!("../../tests/fixtures/chrome-representative.sdp");
    let (header, _) = source.split_once("m=audio").unwrap();
    let (_, application) = source.split_once("m=application").unwrap();
    let offer = format!(
        "{}m=application{}a=candidate:1 1 UDP 2130706431 192.0.2.1 50000 typ host\n",
        header.replace("BUNDLE audio video data", "BUNDLE data"),
        application
    );
    RtcConnection::accept(
        ConnectionConfig {
            local_candidates: vec![LocalCandidate::Udp("192.0.2.2:41000".parse().unwrap())],
            limits,
            ..ConnectionConfig::default()
        },
        SdpOffer::new(offer),
        Instant::now(),
        ConnectionEntropy::new([43; 32]),
    )
    .unwrap()
    .connection
}

fn ccfb_capabilities() -> RtpCapabilities {
    let mut capabilities = capabilities();
    capabilities.feedback = PacketFeedbackKind::Rfc8888;
    let feedback = &mut capabilities.codecs[0].parameters.feedback;
    feedback.remove("transport-cc");
    feedback.insert("ack ccfb".into());
    capabilities
}

#[test]
fn typed_rfc8888_bindings_require_ccfb_without_twcc() {
    let capabilities = ccfb_capabilities();
    let compiler = RtpBindingCompiler::new(capabilities.clone()).unwrap();
    let ccfb_binding = |mid, primary| {
        let mut binding = binding(mid, primary);
        binding.codec.parameters = capabilities.codecs[0].parameters.clone();
        binding.extensions.retain(|ext| ext.uri != TWCC_EXTENSION);
        binding
    };
    let mut inbound = ccfb_binding("in", 100);
    inbound.extensions.push(RtpExtensionMapping {
        id: 2,
        uri: TWCC_EXTENSION.into(),
    });
    assert!(matches!(
        compiler.compile(inbound),
        Err(RtpConfigurationError::Unsupported)
    ));
    let mut inbound = ccfb_binding("in", 100);
    inbound.codec.parameters.feedback.remove("ack ccfb");
    assert!(matches!(
        compiler.compile(inbound),
        Err(RtpConfigurationError::Unsupported)
    ));

    let mut connection = connection();
    connection
        .set_rtp_capabilities(capabilities.clone())
        .unwrap();
    connection
        .configure_compiled_rtp(
            compiler
                .compile_configuration(RtpConfiguration {
                    inbound: vec![ccfb_binding("in", 100)],
                    outbound: vec![ccfb_binding("out", 200)],
                })
                .unwrap(),
        )
        .unwrap();
    let receive = connection.rtp_receive_binding(100).unwrap();
    assert_eq!(receive.declared_repair_ssrc, Some(101));
    assert!(
        !receive
            .receive_extensions
            .iter()
            .any(|ext| ext.uri.as_ref() == TWCC_EXTENSION)
    );
    assert_eq!(
        connection.rtp_egress_extension_id("out", Some(200), TWCC_EXTENSION),
        None
    );
}

#[test]
fn typed_receive_binding_is_available_before_ingress_and_fenced_on_retirement() {
    let mut connection = connection();
    assert!(connection.rtp_receive_binding(100).is_none());
    connection.set_rtp_capabilities(capabilities()).unwrap();
    let mut inbound = binding("in", 100);
    inbound.encodings[0].active = false;
    let baseline = connection.test_receive_runtime_bytes();
    let guards = connection.test_inbound_guard_bytes();
    connection
        .configure_rtp(RtpConfiguration {
            inbound: vec![inbound.clone()],
            outbound: vec![binding("out", 200)],
        })
        .unwrap();
    let funded = connection.test_receive_runtime_bytes();
    assert!(funded > baseline);
    assert_eq!(connection.test_inbound_guard_bytes(), guards);
    let receive = connection.rtp_receive_binding(100).unwrap();
    assert_eq!(receive.mid, "in");
    assert_eq!(receive.primary_ssrc, 100);
    assert_eq!(receive.primary_codec.payload_type, 96);
    assert_eq!(receive.repair_payload_type, Some(97));
    assert_eq!(receive.declared_repair_ssrc, Some(101));
    assert!(
        receive
            .receive_extensions
            .iter()
            .any(|extension| { extension.id == 1 && extension.uri.as_ref() == MID_EXTENSION })
    );
    assert!(connection.rtp_receive_binding(101).is_none());
    assert!(connection.rtp_receive_binding(200).is_none());
    connection.set_rtp_encoding_active(100, true).unwrap();
    assert!(connection.rtp_receive_binding(100).is_some());
    assert_eq!(connection.test_receive_runtime_bytes(), funded);
    let retire = RtpConfigurationPatch {
        remove_encodings: [100].into_iter().collect(),
        ..Default::default()
    };
    connection.update_rtp(retire.clone()).unwrap();
    assert!(connection.rtp_receive_binding(100).is_none());
    let retained = connection.test_receive_runtime_bytes();
    assert!(retained < funded && retained > baseline);
    let fence_bytes = 2 * std::mem::size_of::<u32>();
    let fenced = (guards.0 + fence_bytes, guards.1 + fence_bytes);
    assert_eq!(connection.test_inbound_guard_bytes(), fenced);
    assert!(connection.rtp_ssrc_reserved(100) && connection.rtp_ssrc_reserved(101));
    connection.update_rtp(retire).unwrap();
    assert_eq!(
        connection.update_rtp(RtpConfigurationPatch {
            inbound: vec![inbound],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(connection.test_receive_runtime_bytes(), retained);
    assert_eq!(connection.test_inbound_guard_bytes(), fenced);
}

#[test]
fn ranked_receive_lookup_requires_the_installed_group_not_just_one_primary() {
    let mut connection = connection();
    let mut formats = capabilities();
    let mut vp9 = codec();
    vp9.name = Some("vp9".into());
    vp9.fmtp.insert("profile-id".into(), "0".into());
    formats.codecs.push(RtpCodecCapability {
        parameters: vp9.clone(),
        repair: true,
    });
    connection.set_rtp_capabilities(formats).unwrap();
    let compiler = connection.rtp_binding_compiler().unwrap();
    let mut group = binding("video", 400);
    group.encodings = [(400, "z"), (100, "a"), (200, "m")]
        .into_iter()
        .map(|(primary, rid)| RtpEncoding {
            primary,
            repair: Some(primary + 1),
            rid: Some(rid.into()),
            active: primary != 100,
        })
        .collect();
    let expected = compiler.compile(group.clone()).unwrap();
    connection
        .configure_compiled_rtp(CompiledRtpConfiguration {
            inbound: vec![expected.clone()],
            ..Default::default()
        })
        .unwrap();
    let check = |connection: &RtcConnection| {
        for (rank, encoding) in group.encodings.iter().enumerate() {
            let binding = connection.rtp_receive_binding_at(&expected, rank).unwrap();
            assert_eq!(binding.primary_ssrc, encoding.primary);
            assert_eq!(binding.rid, encoding.rid.as_deref());
            assert_eq!(binding.declared_repair_ssrc, encoding.repair);
            assert_eq!(binding.repair_payload_type, Some(97));
        }
        assert!(connection.rtp_receive_binding_at(&expected, 3).is_none());
    };
    check(&connection);
    connection.set_rtp_encoding_active(400, false).unwrap();
    connection.set_rtp_encoding_active(100, true).unwrap();
    check(&connection);

    let stale = |changed| {
        let other = compiler.compile(changed).unwrap();
        assert!(connection.rtp_receive_binding_at(&other, 2).is_none());
    };
    let mut changed = group.clone();
    changed.codec.parameters = vp9;
    stale(changed);
    let mut changed = group.clone();
    changed.encodings[0].repair = Some(501);
    stale(changed);
    let mut changed = group.clone();
    changed.extensions.swap(0, 1);
    let equivalent = compiler.compile(changed.clone()).unwrap();
    assert!(connection.rtp_receive_binding_at(&equivalent, 2).is_some());
    changed.extensions[0].id = 15;
    stale(changed);
    let mut reordered = group.clone();
    reordered.encodings.swap(0, 1);
    reordered.extensions.reverse();
    let replacement = compiler.compile(reordered).unwrap();
    connection
        .update_compiled_rtp(CompiledRtpConfigurationPatch {
            inbound: vec![replacement.clone()],
            ..Default::default()
        })
        .unwrap();
    // Even the unchanged third primary cannot carry the old slot meanings.
    assert!(connection.rtp_receive_binding(200).is_some());
    assert!(connection.rtp_receive_binding_at(&expected, 2).is_none());
    assert_eq!(
        connection
            .rtp_receive_binding_at(&replacement, 0)
            .unwrap()
            .primary_ssrc,
        100
    );
    connection
        .update_rtp(RtpConfigurationPatch {
            remove_encodings: [400].into_iter().collect(),
            ..Default::default()
        })
        .unwrap();
    assert!(connection.rtp_receive_binding_at(&replacement, 0).is_none());
}

#[test]
fn data_only_start_declares_feedback_and_atomic_duplex_encoding_configuration() {
    let mut disabled = connection();
    let mut unfunded = capabilities();
    unfunded.codecs.reserve(256);
    unfunded.limits.max_live_metadata_bytes = storage::capability_bytes(&unfunded).unwrap() - 1;
    assert_eq!(
        disabled.set_rtp_capabilities(unfunded),
        Err(RtpConfigurationError::Capacity)
    );
    assert_eq!(disabled.stats().connection.feedback, None);
    assert!(disabled.rtp_configuration().is_none());
    let mut empty = capabilities();
    empty.codecs.clear();
    empty.extensions.clear();
    disabled.set_rtp_capabilities(empty.clone()).unwrap();
    disabled
        .update_rtp(RtpConfigurationPatch::default())
        .unwrap();
    assert_eq!(
        disabled.rtp_configuration(),
        Some(RtpConfiguration::default())
    );
    assert_eq!(
        disabled.update_rtp(RtpConfigurationPatch {
            inbound: vec![binding("unadvertised", 0)],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Unsupported)
    );
    assert_eq!(
        disabled.rtp_configuration(),
        Some(RtpConfiguration::default())
    );
    assert_eq!(
        disabled.set_rtp_capabilities(capabilities()),
        Err(RtpConfigurationError::CapabilityState)
    );
    disabled.set_rtp_capabilities(empty).unwrap();
    let mut connection = connection();
    let mut many = beyond_encoding_count();
    many.outbound[0] = binding("duplex", 600);
    let mut caps = capabilities();
    caps.codecs.extend((0..128).map(|index| RtpCodecCapability {
        parameters: RtpCodecParameters {
            name: Some("opus".into()),
            clock_rate: 48000,
            channels: Some(2),
            fmtp: BTreeMap::from([(
                "maxaveragebitrate".into(),
                (6000 + index * 1000).to_string(),
            )]),
            feedback: BTreeSet::from(["transport-cc".into()]),
        },
        repair: false,
    }));
    caps.extensions
        .extend((0..257).map(|index| format!("urn:example:capability:{index}")));
    assert_eq!(caps.codecs.len(), 129);
    assert_eq!(caps.extensions.len(), 261);
    let mut installed_caps = caps.clone();
    let capability_bytes = storage::capability_bytes(&installed_caps).unwrap();
    caps.limits.max_live_metadata_bytes = many
        .inbound
        .iter()
        .map(|binding| (binding, false))
        .chain(many.outbound.iter().map(|binding| (binding, true)))
        .map(|(binding, outbound)| {
            storage::live_bytes(&CurrentBinding {
                binding: binding.clone(),
                extension_order: extension_order(binding),
                outbound,
                order: 0,
            })
            .unwrap()
        })
        .sum::<usize>()
        + capability_bytes;
    installed_caps.limits = caps.limits;
    assert_eq!(connection.stats().connection.feedback, None);
    let configured = RtpConfiguration {
        inbound: vec![binding("duplex", 0)],
        outbound: vec![binding("duplex", 200)],
    };
    assert_eq!(
        connection.configure_rtp(configured.clone()),
        Err(RtpConfigurationError::CapabilityState)
    );
    assert_eq!(
        connection.update_rtp(RtpConfigurationPatch::default()),
        Err(RtpConfigurationError::CapabilityState)
    );
    assert!(connection.rtp_configuration().is_none());
    connection.set_rtp_capabilities(installed_caps).unwrap();
    assert_eq!(
        connection.stats().connection.feedback,
        Some(PacketFeedbackKind::TransportWide)
    );
    connection
        .update_rtp(RtpConfigurationPatch::default())
        .unwrap();
    assert_eq!(
        connection.rtp_configuration(),
        Some(RtpConfiguration::default())
    );
    connection.configure_rtp(configured.clone()).unwrap();
    assert_eq!(connection.rtp_configuration().as_ref(), Some(&configured));
    let mut invalid = configured.clone();
    invalid.inbound.push(binding("extra", 200));
    assert_eq!(
        connection.configure_rtp(invalid),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(connection.rtp_configuration().as_ref(), Some(&configured));
    assert_eq!(connection.stats().senders[0].ssrc, 200);
    for outbound in [false, true] {
        for (feedback, extension) in [(false, true), (true, false), (false, false)] {
            let mut unsupported = binding("no-cc", 800);
            if !feedback {
                unsupported.codec.parameters.feedback.remove("transport-cc");
            }
            if !extension {
                unsupported
                    .extensions
                    .retain(|extension| extension.uri != TWCC_EXTENSION);
            }
            let patch = if outbound {
                RtpConfigurationPatch {
                    outbound: vec![unsupported],
                    ..Default::default()
                }
            } else {
                RtpConfigurationPatch {
                    inbound: vec![unsupported],
                    ..Default::default()
                }
            };
            assert_eq!(
                connection.update_rtp(patch),
                Err(RtpConfigurationError::Unsupported)
            );
            assert_eq!(connection.rtp_configuration().as_ref(), Some(&configured));
            assert_eq!(connection.stats().senders[0].ssrc, 200);
        }
    }
    connection.set_rtp_capabilities(caps.clone()).unwrap();
    let mut changed = caps;
    changed.feedback = PacketFeedbackKind::Rfc8888;
    assert!(connection.set_rtp_capabilities(changed).is_err());
    assert_eq!(connection.rtp_configuration().as_ref(), Some(&configured));

    for patch in [
        RtpConfigurationPatch {
            inbound: vec![binding("extra", 200)],
            remove_encodings: BTreeSet::from([0]),
            ..Default::default()
        },
        RtpConfigurationPatch {
            inbound: configured.inbound.clone(),
            remove_encodings: BTreeSet::from([0]),
            ..Default::default()
        },
        RtpConfigurationPatch {
            outbound: vec![binding("duplicate", 400), binding("duplicate", 600)],
            ..Default::default()
        },
    ] {
        assert!(connection.update_rtp(patch).is_err());
        assert_eq!(connection.rtp_configuration().as_ref(), Some(&configured));
        assert_eq!(connection.stats().senders[0].ssrc, 200);
    }

    let mut grouped = binding("group", 400);
    grouped.encodings[0].rid = Some("q".into());
    grouped.encodings.push(RtpEncoding {
        primary: 402,
        repair: Some(403),
        rid: Some("h".into()),
        active: true,
    });
    connection
        .update_rtp(RtpConfigurationPatch {
            inbound: vec![grouped.clone()],
            ..Default::default()
        })
        .unwrap();
    let mut accepted = configured.clone();
    accepted.inbound.push(grouped);
    assert_eq!(connection.rtp_configuration(), Some(accepted.clone()));
    connection
        .update_rtp(RtpConfigurationPatch {
            remove_encodings: BTreeSet::from([400]),
            ..Default::default()
        })
        .unwrap();
    accepted.inbound[1].encodings.remove(0);
    assert_eq!(connection.rtp_configuration(), Some(accepted.clone()));
    connection
        .update_rtp(RtpConfigurationPatch {
            outbound: vec![binding("duplex", 600)],
            remove_encodings: BTreeSet::from([200, 402]),
            ..Default::default()
        })
        .unwrap();
    accepted.inbound.pop();
    accepted.outbound[0] = binding("duplex", 600);
    assert_eq!(connection.rtp_configuration(), Some(accepted.clone()));
    for _ in 0..2 {
        connection
            .update_rtp(RtpConfigurationPatch {
                remove_encodings: BTreeSet::from([200, 400, 402]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(connection.rtp_configuration(), Some(accepted.clone()));
        assert_eq!(connection.stats().senders[0].ssrc, 600);
    }
    assert_eq!(
        connection.update_rtp(RtpConfigurationPatch {
            outbound: configured.outbound,
            ..Default::default()
        }),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(connection.rtp_configuration(), Some(accepted.clone()));
    let (ingress_guards, transport_guards) = connection.test_inbound_guard_bytes();
    assert_eq!(ingress_guards, 4 * std::mem::size_of::<u32>());
    assert_eq!(transport_guards, ingress_guards);
    connection
        .update_rtp(RtpConfigurationPatch {
            remove_encodings: BTreeSet::from([0]),
            ..Default::default()
        })
        .unwrap();
    accepted.inbound.clear();
    assert_eq!(
        connection.test_inbound_guard_bytes(),
        (
            ingress_guards + 2 * std::mem::size_of::<u32>(),
            transport_guards + 2 * std::mem::size_of::<u32>(),
        ),
        "unobserved primary zero and repair retire into both prepaid native fences"
    );
    let (ingress_guards, transport_guards) = connection.test_inbound_guard_bytes();
    assert_eq!(
        ingress_guards + transport_guards,
        6 * crate::ingress::SSRC_GUARD_BYTES
    );
    assert_eq!(connection.rtp_configuration(), Some(accepted));
    assert_eq!(connection.stats().senders[0].ssrc, 600);
    connection.configure_rtp(many.clone()).unwrap();
    assert_eq!(connection.rtp_configuration(), Some(many.clone()));
    assert_eq!(connection.stats().senders.len(), 257);
    assert_eq!(
        connection.update_rtp(RtpConfigurationPatch {
            inbound: vec![binding("new", 30_000)],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Capacity)
    );
    assert_eq!(connection.rtp_configuration(), Some(many.clone()));
    let replacement = binding("in0", 30_000);
    connection
        .update_rtp(RtpConfigurationPatch {
            inbound: vec![replacement.clone()],
            remove_encodings: BTreeSet::from([10_000]),
            ..Default::default()
        })
        .unwrap();
    many.inbound[0] = replacement;
    assert_eq!(connection.rtp_configuration(), Some(many.clone()));
    assert_eq!(connection.stats().senders.len(), 257);
    for primary in [600, 20_512] {
        assert!(
            connection
                .stats()
                .senders
                .iter()
                .any(|sender| sender.ssrc == primary)
        );
    }
}

#[test]
fn inactive_template_reserves_identity_without_installing_media() {
    let mut registry = RtpConfigurationState::with_capabilities(capabilities()).unwrap();
    let compiler = registry.compiler().unwrap();
    registry
        .reserve_audio_template("template".into(), Some(42))
        .unwrap();
    for outbound in [true, false] {
        for (mid, primary) in [("template", 60), ("fresh", 42), ("fresh", 41)] {
            let mut candidate = binding(mid, primary);
            candidate.encodings[0].active = false;
            let mut patch = RtpConfigurationPatch::default();
            if outbound {
                patch.outbound.push(candidate);
            } else {
                patch.inbound.push(candidate);
            }
            let compiled = compiler.compile_patch(patch).unwrap();
            assert!(matches!(
                registry.stage_compiled_patch(compiled),
                Err(RtpConfigurationError::Collision)
            ));
            assert!(registry.snapshot().is_none());
            assert_eq!(registry.issued.len(), 1);
        }
    }
    let config = RtpConfiguration {
        inbound: vec![binding("fresh", 60)],
        outbound: vec![binding("out", 80)],
    };
    let update = registry.stage(config.clone()).unwrap();
    registry.commit(update);
    assert_eq!(registry.snapshot(), Some(config));
    let update = registry.stage(RtpConfiguration::default()).unwrap();
    registry.commit(update);
    assert!(matches!(
        registry.stage(RtpConfiguration {
            inbound: vec![binding("later", 42)],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Collision)
    ));
}

#[test]
fn identity_storage_is_bounded_and_failed_updates_do_not_consume_it() {
    let mut connection = connection();
    let mut caps = capabilities();
    caps.limits = RtpConfigurationLimits {
        max_identity_guard_bytes: storage::identity_bytes(4).unwrap(),
        ..RtpConfigurationLimits::default()
    };
    connection.set_rtp_capabilities(caps).unwrap();
    let first = RtpConfiguration {
        inbound: vec![],
        outbound: vec![binding("v", 100)],
    };
    connection.configure_rtp(first.clone()).unwrap();
    connection
        .configure_rtp(RtpConfiguration::default())
        .unwrap();
    let second = RtpConfiguration {
        inbound: vec![],
        outbound: vec![binding("v", 200)],
    };
    connection.configure_rtp(second.clone()).unwrap();
    let third = RtpConfiguration {
        inbound: vec![],
        outbound: vec![binding("v", 300)],
    };
    assert_eq!(
        connection.configure_rtp(third.clone()),
        Err(RtpConfigurationError::Capacity)
    );
    assert_eq!(
        connection.configure_rtp(third),
        Err(RtpConfigurationError::Capacity)
    );
    assert_eq!(connection.rtp_configuration().as_ref(), Some(&second));
    assert_eq!(
        connection.configure_rtp(first),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(connection.rtp_configuration().as_ref(), Some(&second));
    assert_eq!(connection.stats().senders.len(), 1);
    assert_eq!(connection.stats().senders[0].ssrc, 200);

    for limits in [
        crate::ConnectionLimits {
            max_rtp_replay_state_bytes: 0,
            ..Default::default()
        },
        crate::ConnectionLimits {
            max_receive_runtime_bytes: 0,
            ..Default::default()
        },
        crate::ConnectionLimits {
            max_sent_history_bytes: 0,
            ..Default::default()
        },
    ] {
        let mut constrained = connection_with_limits(limits);
        if limits.max_receive_runtime_bytes == 0 || limits.max_sent_history_bytes == 0 {
            for _ in 0..2 {
                let declaration = capabilities();
                assert_eq!(
                    constrained.set_rtp_capabilities(declaration),
                    Err(RtpConfigurationError::Capacity)
                );
                assert_eq!(constrained.stats().connection.feedback, None);
                assert!(constrained.rtp_configuration().is_none());
                assert_eq!(
                    constrained.configure_rtp(RtpConfiguration::default()),
                    Err(RtpConfigurationError::CapabilityState)
                );
            }
            continue;
        }
        constrained.set_rtp_capabilities(capabilities()).unwrap();
        assert_eq!(
            constrained.configure_rtp(RtpConfiguration {
                inbound: vec![binding("in", 600)],
                outbound: vec![],
            }),
            Err(RtpConfigurationError::Capacity)
        );
        assert!(constrained.rtp_configuration().is_none());
        let out = RtpConfiguration {
            inbound: vec![],
            outbound: vec![binding("out", 600)],
        };
        constrained.configure_rtp(out.clone()).unwrap();
        for _ in 0..2 {
            assert_eq!(
                constrained.update_rtp(RtpConfigurationPatch {
                    inbound: vec![binding("in", 800)],
                    remove_encodings: BTreeSet::from([600]),
                    ..Default::default()
                }),
                Err(RtpConfigurationError::Capacity)
            );
            assert_eq!(constrained.rtp_configuration(), Some(out.clone()));
            assert_eq!(constrained.stats().senders[0].ssrc, 600);
        }
    }

    let mut formats = capabilities();
    let mut vp9 = codec();
    vp9.name = Some("vp9".into());
    vp9.fmtp.insert("profile-id".into(), "0".into());
    formats.codecs.push(RtpCodecCapability {
        parameters: vp9.clone(),
        repair: true,
    });
    let mut registry = RtpConfigurationState::with_capabilities(formats).unwrap();
    let mut inbound = binding("group", 0);
    inbound.encodings[0].rid = Some("q".into());
    inbound.encodings.push(RtpEncoding {
        primary: 2,
        repair: Some(3),
        rid: Some("h".into()),
        active: true,
    });
    let mut accepted = RtpConfiguration {
        inbound: vec![inbound],
        outbound: vec![binding("out", 10)],
    };
    let update = registry.stage(accepted.clone()).unwrap();
    assert_eq!(update.new_ssrcs.len(), 6);
    assert!(registry.snapshot().is_none() && registry.issued.is_empty());
    registry.commit(update);
    accepted.inbound[0].encodings.reverse();
    accepted.inbound[0].encodings[0].active = false;
    accepted.inbound[0].extensions.reverse();
    accepted.inbound.push(binding("new", 20));
    let abandoned = registry.stage(accepted.clone()).unwrap();
    assert_eq!(
        abandoned.new_ssrcs.keys().copied().collect::<Vec<_>>(),
        [20, 21]
    );
    drop(abandoned);
    assert_eq!(registry.issued.len(), 6);
    assert!(!registry.issued.contains_key(&20));
    let update = registry.stage(accepted.clone()).unwrap();
    registry.commit(update);
    accepted.inbound.reverse();
    let update = registry.stage(accepted.clone()).unwrap();
    assert!(update.new_ssrcs.is_empty());
    registry.commit(update);
    let update = registry.stage(accepted.clone()).unwrap();
    assert!(update.new_ssrcs.is_empty());
    assert_eq!(registry.live.len(), 4);
    let key = registry.by_mid[&(true, "out".into())];
    let mut paused = registry.records[&key].clone();
    paused.binding.encodings[0].active = false;
    let update = registry
        .stage_patch(RtpConfigurationPatch {
            outbound: vec![paused.binding.clone()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(update.changes.len(), 1);
    assert_eq!(update.bindings.len(), 1);
    assert!(update.new_ssrcs.is_empty());
    assert!(update.scope == ConfigurationScope::Scoped && update.inbound_membership.is_empty());
    assert!(update.removed_inbound.is_empty() && update.removed_outbound.is_empty());
    assert_eq!(registry.payload_types(&update, false).as_ref(), &[96, 97]);
    assert!(registry.payload_types(&update, true).is_empty());
    registry.commit(update);
    accepted.outbound[0].encodings[0].active = false;
    assert_eq!(registry.snapshot(), Some(accepted.clone()));
    let inbound_key = registry.by_mid[&(false, "new".into())];
    let mut inbound = registry.records[&inbound_key].clone();
    inbound.binding.encodings[0].active = false;
    let draft = registry
        .stage_patch(RtpConfigurationPatch {
            inbound: vec![inbound.binding],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        draft.inbound_membership,
        BTreeMap::from([(20, false), (21, false)])
    );
    assert!(draft.removed_inbound.is_empty());
    assert_eq!(registry.payload_types(&draft, false).as_ref(), &[96, 97]);
    drop(draft);
    // APT and primary formats are scoped to one direction. Unchanged siblings
    // in that direction retain their assignments even when a sender pauses.
    let mut remapped = binding("new", 30);
    remapped.extensions[1].id = 5;
    remapped.codec.payload_type = 97;
    remapped.codec.repair_payload_type = Some(96);
    let mut duplex = accepted.clone();
    duplex.outbound = vec![remapped];
    assert!(registry.stage(duplex).is_ok());
    let mut different_apt = registry.records[&inbound_key].clone();
    different_apt.binding.codec.payload_type = 98;
    different_apt.binding.encodings[0].primary = 30;
    different_apt.binding.encodings[0].repair = Some(31);
    assert!(matches!(
        registry.stage_changes(
            BTreeMap::from([(inbound_key, Some(different_apt))]),
            registry.next_record
        ),
        Err(RtpConfigurationError::Invalid)
    ));
    let mut changed = registry.records[&inbound_key].clone();
    changed.binding.codec.parameters = vp9.clone();
    changed.binding.encodings[0].primary = 30;
    changed.binding.encodings[0].repair = Some(31);
    assert!(matches!(
        registry.stage_changes(
            BTreeMap::from([(inbound_key, Some(changed))]),
            registry.next_record
        ),
        Err(RtpConfigurationError::Invalid)
    ));
    let mut changed = registry.records[&inbound_key].clone();
    changed.binding.extensions[1].id = 5;
    assert!(matches!(
        registry.stage_changes(
            BTreeMap::from([(inbound_key, Some(changed))]),
            registry.next_record
        ),
        Err(RtpConfigurationError::Invalid)
    ));
    let mut opposite = binding("out", 30);
    opposite.codec.parameters = vp9.clone();
    opposite.codec.payload_type = 98;
    opposite.codec.repair_payload_type = Some(99);
    let next = registry.next_record.unwrap();
    let opposite = CurrentBinding {
        outbound: false,
        order: next,
        extension_order: extension_order(&opposite),
        binding: opposite,
    };
    assert!(matches!(
        registry.stage_changes(
            BTreeMap::from([(next, Some(opposite))]),
            next.checked_add(1)
        ),
        Err(RtpConfigurationError::Invalid)
    ));
    assert_eq!(registry.snapshot(), Some(accepted.clone()));
    let update = registry.stage(RtpConfiguration::default()).unwrap();
    registry.commit(update);
    assert!(registry.live.is_empty());
    assert_eq!(registry.snapshot(), Some(RtpConfiguration::default()));
    assert_eq!(registry.issued.len(), 8);
    assert!(
        registry.payloads.is_empty()
            && registry.active_payloads.is_empty()
            && registry.extension_ids.is_empty()
            && registry.extension_uris.is_empty()
    );
    let mut fresh = binding("reassigned", 30);
    fresh.codec.parameters = vp9;
    assert!(
        registry
            .stage(RtpConfiguration {
                inbound: vec![fresh],
                outbound: vec![]
            })
            .is_ok()
    );
    let update = registry.stage(RtpConfiguration::default()).unwrap();
    let (reserved, new) = registry.inbound_reservation(&update);
    assert_eq!(reserved, 0);
    assert!(new.is_empty());
    let fresh = registry
        .stage(RtpConfiguration {
            inbound: vec![binding("fresh", 30)],
            outbound: vec![binding("other", 40)],
        })
        .unwrap();
    let (reserved, new) = registry.inbound_reservation(&fresh);
    assert_eq!(reserved, 2);
    assert_eq!(new, BTreeSet::from([30, 31]));
    assert_eq!(registry.inbound_reserved, 0);
    assert!(matches!(
        registry.stage(accepted.clone()),
        Err(RtpConfigurationError::Collision)
    ));
}

#[test]
fn metadata_storage_and_guard_budgets_replace_binding_and_lifetime_quotas() {
    assert!(storage::identity_bytes(usize::MAX).is_none());
    let caps = capabilities();
    let capability_bytes = storage::capability_bytes(&caps).unwrap();
    let mut registry = RtpConfigurationState::with_capabilities(caps).unwrap();
    let many = beyond_encoding_count();
    let update = registry.stage(many).unwrap();
    registry.commit(update);
    assert_eq!(registry.records.len(), 514);
    assert_eq!(
        registry.live_metadata_bytes,
        registry
            .records
            .values()
            .map(|record| storage::live_bytes(record).unwrap())
            .sum::<usize>()
            + capability_bytes
    );
    let update = registry.stage(RtpConfiguration::default()).unwrap();
    registry.commit(update);
    assert_eq!(registry.live_metadata_bytes, capability_bytes);
    assert_eq!(registry.issued.len(), 1028);

    let mut light = binding("solo", 700);
    light.codec.parameters.name = Some("vp9".into());
    light
        .codec
        .parameters
        .fmtp
        .insert("profile-id".into(), "0".into());
    let limit = storage::live_bytes(&CurrentBinding {
        outbound: false,
        order: 0,
        binding: light.clone(),
        extension_order: extension_order(&light),
    })
    .unwrap();
    let physical = PhysicalBinding {
        binding: light.clone(),
        outbound: false,
    };
    let ingress = physical.ingress_facts();
    assert_eq!(ingress.rtcp_cname.as_ref(), Some(&light.rtcp.cname));
    assert_eq!(ingress.rtcp_reduced_size, light.rtcp.reduced_size);
    assert_eq!(
        physical
            .egress_facts(crate::id::SenderId::new(1).unwrap())
            .unwrap()
            .rtcp
            .as_ref(),
        Some(&light.rtcp)
    );
    let mut caps = capabilities();
    caps.codecs.push(RtpCodecCapability {
        parameters: light.codec.parameters.clone(),
        repair: true,
    });
    type InflateCaps = fn(&mut RtpCapabilities);
    let cap_inflaters: [(&str, InflateCaps); 7] = [
        ("codec vector", |c| c.codecs.reserve(100)),
        ("codec name", |c| {
            c.codecs[0].parameters.name.as_mut().unwrap().reserve(4096);
        }),
        ("FMTP key", |c| {
            let fmtp = &mut c.codecs[1].parameters.fmtp;
            let (mut key, value) = fmtp.pop_first().unwrap();
            key.reserve(4096);
            fmtp.insert(key, value);
        }),
        ("FMTP value", |c| {
            c.codecs[1]
                .parameters
                .fmtp
                .values_mut()
                .next()
                .unwrap()
                .reserve(4096);
        }),
        ("feedback", |c| {
            let feedback = &mut c.codecs[0].parameters.feedback;
            let mut value = feedback.pop_first().unwrap();
            value.reserve(4096);
            feedback.insert(value);
        }),
        ("extension URI", |c| {
            let mut uri = c.extensions.pop_first().unwrap();
            uri.reserve(4096);
            c.extensions.insert(uri);
        }),
        ("extension entry", |c| {
            c.extensions.insert("urn:example:extra".into());
        }),
    ];
    for (field, inflate) in cap_inflaters {
        let mut heavy = caps.clone();
        heavy.limits.max_live_metadata_bytes = storage::capability_bytes(&heavy).unwrap();
        assert_eq!(heavy.validate(), Ok(heavy.limits.max_live_metadata_bytes));
        inflate(&mut heavy);
        assert_eq!(
            heavy.validate(),
            Err(RtpConfigurationError::Capacity),
            "unaccounted capability {field} storage"
        );
    }
    let mut short_caps = caps.clone();
    short_caps.limits.max_live_metadata_bytes =
        storage::capability_bytes(&short_caps).unwrap() + limit - 1;
    let short = RtpConfigurationState::with_capabilities(short_caps).unwrap();
    assert!(matches!(
        short.stage(RtpConfiguration {
            inbound: vec![light.clone()],
            outbound: vec![],
        }),
        Err(RtpConfigurationError::Capacity)
    ));
    assert!(short.snapshot().is_none() && short.issued.is_empty());
    let capability_bytes = storage::capability_bytes(&caps).unwrap();
    let limit = limit + capability_bytes;
    caps.limits.max_live_metadata_bytes = limit;
    caps.limits.max_identity_guard_bytes = storage::identity_bytes(3).unwrap();
    let mut registry = RtpConfigurationState::with_capabilities(caps).unwrap();
    type Inflate = fn(&mut RtpBinding);
    let inflaters: [(&str, Inflate); 10] = [
        ("MID", |b| b.mid.reserve(4096)),
        ("CNAME", |b| b.rtcp.cname.reserve(4096)),
        ("encodings", |b| b.encodings.reserve(100)),
        ("extensions", |b| b.extensions.reserve(100)),
        ("extension URI", |b| b.extensions[0].uri.reserve(4096)),
        ("RID", |b| {
            let mut rid = String::with_capacity(4096);
            rid.push('q');
            b.encodings[0].rid = Some(rid);
        }),
        ("codec name", |b| {
            b.codec.parameters.name.as_mut().unwrap().reserve(4096);
        }),
        ("FMTP key", |b| {
            let (mut key, value) = b.codec.parameters.fmtp.pop_first().unwrap();
            key.reserve(4096);
            b.codec.parameters.fmtp.insert(key, value);
        }),
        ("FMTP value", |b| {
            b.codec
                .parameters
                .fmtp
                .values_mut()
                .next()
                .unwrap()
                .reserve(4096);
        }),
        ("feedback", |b| {
            let mut value = b.codec.parameters.feedback.pop_first().unwrap();
            value.reserve(4096);
            b.codec.parameters.feedback.insert(value);
        }),
    ];
    for (field, inflate) in inflaters {
        let mut heavy = light.clone();
        inflate(&mut heavy);
        assert!(
            matches!(
                registry.stage(RtpConfiguration {
                    inbound: vec![heavy],
                    outbound: vec![]
                }),
                Err(RtpConfigurationError::Capacity)
            ),
            "unaccounted {field} storage"
        );
        assert!(registry.snapshot().is_none() && registry.issued.is_empty());
    }
    let update = registry
        .stage(RtpConfiguration {
            inbound: vec![light.clone()],
            outbound: vec![],
        })
        .unwrap();
    registry.commit(update);
    assert_eq!(registry.live_metadata_bytes, limit);
    let mut paused = light;
    paused.encodings[0].active = false;
    let update = registry
        .stage_patch(RtpConfigurationPatch {
            inbound: vec![paused],
            ..Default::default()
        })
        .unwrap();
    registry.commit(update);
    assert_eq!(registry.live_metadata_bytes, limit);
    let update = registry
        .stage_patch(RtpConfigurationPatch {
            remove_encodings: BTreeSet::from([700]),
            ..Default::default()
        })
        .unwrap();
    registry.commit(update);
    assert_eq!(registry.live_metadata_bytes, capability_bytes);
    assert_eq!(registry.issued.len(), 2);
    assert!(matches!(
        registry.stage(RtpConfiguration {
            inbound: vec![binding("solo", 702)],
            outbound: vec![],
        }),
        Err(RtpConfigurationError::Capacity)
    ));
    let mut bare = binding("solo", 702);
    bare.codec.repair_payload_type = None;
    bare.encodings[0].repair = None;
    let update = registry
        .stage(RtpConfiguration {
            inbound: vec![bare],
            outbound: vec![],
        })
        .unwrap();
    registry.commit(update);
    assert_eq!(registry.issued.len(), 3);
    let before = registry.snapshot();
    let bytes = registry.live_metadata_bytes;
    let mut fresh = binding("solo", 704);
    fresh.codec.repair_payload_type = None;
    fresh.encodings[0].repair = None;
    assert!(matches!(
        registry.stage(RtpConfiguration {
            inbound: vec![fresh],
            outbound: vec![],
        }),
        Err(RtpConfigurationError::Capacity)
    ));
    assert_eq!(registry.snapshot(), before);
    assert_eq!(registry.live_metadata_bytes, bytes);
}

#[test]
fn physical_mutation_and_cross_direction_reuse_are_not_fresh_bindings() {
    let mut connection = connection();
    assert!(!connection.rtp_ssrc_reserved(100));
    assert!(!connection.rtp_ssrc_reserved(101));
    connection.set_rtp_capabilities(capabilities()).unwrap();
    let first = RtpConfiguration {
        inbound: vec![binding("v", 100)],
        outbound: vec![],
    };
    connection.configure_rtp(first.clone()).unwrap();
    assert!(connection.rtp_ssrc_reserved(100));
    assert!(connection.rtp_ssrc_reserved(101));
    let mut extension_order = first.clone();
    extension_order.inbound[0].extensions.reverse();
    connection.configure_rtp(extension_order.clone()).unwrap();
    assert_eq!(
        connection.rtp_configuration().as_ref(),
        Some(&extension_order)
    );
    let mut changed_cname = extension_order.clone();
    changed_cname.inbound[0].rtcp.cname.push('x');
    let mut changed_mode = extension_order.clone();
    changed_mode.inbound[0].rtcp.reduced_size = true;
    for changed in [changed_cname, changed_mode] {
        assert_eq!(
            connection.configure_rtp(changed),
            Err(RtpConfigurationError::Collision)
        );
        assert_eq!(
            connection.rtp_configuration().as_ref(),
            Some(&extension_order)
        );
    }
    connection
        .configure_rtp(RtpConfiguration::default())
        .unwrap();
    assert!(connection.rtp_ssrc_reserved(100));
    assert!(connection.rtp_ssrc_reserved(101));
    let reversed = RtpConfiguration {
        inbound: vec![],
        outbound: first.inbound.clone(),
    };
    assert_eq!(
        connection.configure_rtp(reversed),
        Err(RtpConfigurationError::Collision)
    );
    let mut changed = first.clone();
    changed.inbound[0].mid = "reused".into();
    assert_eq!(
        connection.configure_rtp(changed),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(
        connection.configure_rtp(first),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(
        connection.rtp_configuration().as_ref(),
        Some(&RtpConfiguration::default())
    );
}

#[test]
fn malformed_and_unsupported_envelopes_cannot_partially_replace_accepted_media() {
    let mut connection = connection();
    connection.set_rtp_capabilities(capabilities()).unwrap();
    let configured = RtpConfiguration {
        inbound: vec![binding("v", 100)],
        outbound: vec![binding("a", 200)],
    };
    connection.configure_rtp(configured.clone()).unwrap();
    let mut boundary = binding("boundary", 400);
    boundary.rtcp.cname = format!("{}a", "é".repeat(127));
    boundary.rtcp.reduced_size = true;
    assert_eq!(boundary.rtcp.cname.len(), usize::from(u8::MAX));
    assert_eq!(validate_binding(&capabilities(), &boundary), Ok(()));
    let mut cases = Vec::new();
    for cname in [
        String::new(),
        "space name".into(),
        "control\0".into(),
        "line\r\n".into(),
        "x".repeat(256),
    ] {
        let mut next = configured.clone();
        next.outbound[0].rtcp.cname = cname;
        assert_eq!(
            validate_binding(&capabilities(), &next.outbound[0]),
            Err(RtpConfigurationError::Invalid)
        );
        cases.push(next);
    }
    let mut next = configured.clone();
    let mut different_apt = binding("other", 400);
    different_apt.codec.payload_type = 98;
    next.outbound.push(different_apt);
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].mid = "bad\r\na=ssrc:1".into();
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].codec.payload_type = 80;
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].codec.repair_payload_type = Some(96);
    cases.push(next);
    let mut next = configured.clone();
    next.inbound[0].codec.repair_payload_type = Some(95);
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].encodings[0].repair = None;
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].extensions[1].id = 1;
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].extensions.remove(1);
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].codec.parameters.name = Some("unknown".into());
    cases.push(next);
    let mut next = configured.clone();
    next.outbound[0].encodings[0].rid = Some("invalid rid".into());
    cases.push(next);
    for invalid in cases {
        assert!(connection.configure_rtp(invalid).is_err());
        assert_eq!(connection.rtp_configuration().as_ref(), Some(&configured));
        assert_eq!(connection.stats().senders.len(), 1);
    }
}

fn wire(
    primary: u32,
    payload_type: u8,
    sequence: u16,
    mid: &str,
    rid: Option<&str>,
    payload: &[u8],
) -> Vec<u8> {
    let mut bytes = vec![0x90, payload_type];
    bytes.extend_from_slice(&sequence.to_be_bytes());
    bytes.extend_from_slice(&1234u32.to_be_bytes());
    bytes.extend_from_slice(&primary.to_be_bytes());
    let length = |value: &str| {
        assert!((1..=16).contains(&value.len()));
        u8::try_from(value.len().checked_sub(1).unwrap()).unwrap()
    };
    let mut extensions = vec![0x10 | length(mid)];
    extensions.extend_from_slice(mid.as_bytes());
    if let Some(rid) = rid {
        extensions.push(0x30 | length(rid));
        extensions.extend_from_slice(rid.as_bytes());
    }
    while !extensions.len().is_multiple_of(4) {
        extensions.push(0);
    }
    bytes.extend_from_slice(&[0xbe, 0xde]);
    bytes.extend_from_slice(&u16::try_from(extensions.len() / 4).unwrap().to_be_bytes());
    bytes.extend(extensions);
    bytes.extend_from_slice(payload);
    bytes
}

#[test]
fn configured_ingress_admits_only_exact_primary_repair_mid_payload_and_rid() {
    for (primary, repair) in [(0, 1), (100, 0)] {
        let now = Instant::now();
        let mut ingress = crate::ingress::IngressOwner::new(
            Box::new([]),
            65536,
            crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES,
            9,
            [b'r'; 32],
            crate::receive_feedback::ReceiveFeedback::new(
                Some(PacketFeedbackKind::TransportWide),
                now,
            ),
        )
        .unwrap();
        let mut media = binding("v", primary);
        media.encodings[0].rid = Some("h".into());
        media.encodings[0].repair = Some(repair);
        let physical = PhysicalBinding {
            outbound: false,
            binding: media,
        };
        // Bootstrap narrowing keeps the real receiver, not a second physical lifetime.
        let mut bootstrap_facts = physical.ingress_facts();
        bootstrap_facts.allow_mixed_extensions = true;
        bootstrap_facts.extensions[0].attributes = Some("bootstrap-attributes".into());
        let mut extra = bootstrap_facts.payloads[0].clone();
        extra.payload_type = 98;
        let extra_payload_bytes = std::mem::size_of_val(&extra);
        bootstrap_facts.payloads =
            vec![bootstrap_facts.payloads[0].clone(), extra].into_boxed_slice();
        bootstrap_facts.ssrc_repairs = Box::new([]);
        let mut bootstrap = crate::ingress::IngressOwner::new(
            Box::new([bootstrap_facts]),
            65536,
            crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES,
            9,
            [b'r'; 32],
            crate::receive_feedback::ReceiveFeedback::new(None, now),
        )
        .unwrap();
        let mut future = physical.clone();
        future.binding.mid = "future".into();
        future.binding.encodings[0].primary = 300;
        future.binding.encodings[0].repair = Some(301);
        let mut first_facts = physical.ingress_facts();
        first_facts.rtcp_cname = None;
        let mut future_facts = future.ingress_facts();
        future_facts.rtcp_cname = None;
        let mut deferred = crate::ingress::IngressOwner::new(
            Box::new([first_facts, future_facts]),
            65536,
            crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES,
            9,
            [b'r'; 32],
            crate::receive_feedback::ReceiveFeedback::new(None, now),
        )
        .unwrap();
        let update = deferred
            .stage_configuration(
                &[(physical.clone(), true)],
                &[],
                ConfigurationScope::Bootstrap,
            )
            .unwrap();
        assert!(!deferred.retiring_ssrcs(&update).contains(&300));
        deferred.commit_configuration(update);
        deferred.accept_rtp(
            now,
            wire(300, 96, 1, "future", Some("h"), b"not-admitted"),
            None,
        );
        assert!(deferred.poll_event().is_none());
        let update = deferred
            .stage_configuration(&[(future.clone(), true)], &[], ConfigurationScope::Scoped)
            .unwrap();
        assert!(deferred.retiring_ssrcs(&update).is_empty());
        deferred.commit_configuration(update);
        deferred.accept_rtp(
            now,
            wire(300, 96, 1, "future", Some("h"), b"later-adopted"),
            None,
        );
        assert!(matches!(
            deferred.poll_event(),
            Some(crate::Event::EncodingDiscovered(_))
        ));
        assert!(
            matches!(deferred.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.payload.as_ref() == b"later-adopted")
        );
        let owner_index = std::mem::size_of::<(u32, u64)>();
        bootstrap.accept_rtp(
            now,
            wire(primary, 96, 1, "v", Some("h"), b"bootstrap"),
            None,
        );
        assert!(matches!(
            bootstrap.poll_event(),
            Some(crate::Event::EncodingDiscovered(_))
        ));
        assert!(matches!(
            bootstrap.poll_event(),
            Some(crate::Event::Rtp { .. })
        ));
        let mut learned_repair = wire(repair, 97, 50, "v", Some("h"), b"\0\x02bootstrap-repair");
        learned_repair[18] = 0x40;
        bootstrap.accept_rtp(now, learned_repair, None);
        assert!(matches!(
            bootstrap.poll_event(),
            Some(crate::Event::Rtp { .. })
        ));
        bootstrap.accept_rtp(
            now,
            wire(primary, 98, 3, "v", None, b"obsolete-format"),
            None,
        );
        let mut changed = physical.clone();
        changed.binding.encodings[0].repair = Some(299);
        assert!(matches!(
            bootstrap.stage_configuration(&[(changed, true)], &[], true),
            Err(RtpConfigurationError::Collision)
        ));
        for change_cname in [false, true] {
            let mut changed_rtcp = physical.clone();
            if change_cname {
                changed_rtcp.binding.rtcp.cname.push('x');
            } else {
                changed_rtcp.binding.rtcp.reduced_size = !changed_rtcp.binding.rtcp.reduced_size;
            }
            assert!(matches!(
                bootstrap.stage_configuration(
                    &[(changed_rtcp, true)],
                    &[],
                    ConfigurationScope::Bootstrap
                ),
                Err(RtpConfigurationError::Collision)
            ));
        }
        let mut changed_rid = physical.clone();
        changed_rid.binding.encodings[0].rid = Some("q".into());
        assert!(matches!(
            bootstrap.stage_configuration(&[(changed_rid, true)], &[], true),
            Err(RtpConfigurationError::Collision)
        ));
        let mut swapped = physical.clone();
        swapped.binding.encodings[0].primary = repair;
        swapped.binding.encodings[0].repair = Some(primary);
        assert!(matches!(
            bootstrap.stage_configuration(&[(swapped, true)], &[], true),
            Err(RtpConfigurationError::Collision)
        ));
        let exact = bootstrap.test_limit_runtime_to_current_usage();
        let bootstrap_reserved = bootstrap.test_runtime_bytes();
        let bootstrap_storage = bootstrap.test_media_bytes();
        assert_eq!(bootstrap_reserved, exact);
        let mut overflow = physical.clone();
        overflow.binding.mid = "overflow".into();
        overflow.binding.encodings[0].primary = 500;
        overflow.binding.encodings[0].repair = Some(501);
        assert!(matches!(
            bootstrap.stage_configuration(&[(physical.clone(), true), (overflow, true)], &[], true),
            Err(RtpConfigurationError::Capacity)
        ));
        assert_eq!(bootstrap.test_runtime_bytes(), bootstrap_reserved);
        assert_eq!(bootstrap.stats()[0].received_packets, 3);
        let update = bootstrap
            .stage_configuration(&[(physical.clone(), true)], &[], true)
            .unwrap();
        bootstrap.commit_configuration(update);
        assert_eq!(
            bootstrap.test_media_bytes(),
            bootstrap_storage + std::mem::size_of::<(u32, u32)>() + owner_index
                - extra_payload_bytes
        );
        assert_eq!(
            bootstrap.test_runtime_bytes(),
            bootstrap_reserved
                .checked_sub(bootstrap_storage)
                .unwrap()
                .checked_add(bootstrap.test_media_bytes())
                .unwrap()
                .checked_sub(owner_index)
                .unwrap()
        );
        assert_eq!(
            bootstrap.test_runtime_bytes(),
            exact + std::mem::size_of::<(u32, u32)>() - extra_payload_bytes
        );
        assert!(bootstrap.poll_event().is_none());
        assert_eq!(bootstrap.stats().len(), 1);
        assert_eq!(bootstrap.stats()[0].received_packets, 3);
        let mut observed = false;
        bootstrap.accept_rtp_observed(
            now,
            wire(primary, 96, 4, "v", None, b"continuing"),
            None,
            None,
            Some(&mut |rtp: crate::AuthenticatedRtp<'_>| {
                assert!(rtp.allow_mixed_extensions);
                assert_eq!(
                    rtp.receive_extensions[0].attributes.as_deref(),
                    Some("bootstrap-attributes")
                );
                observed = true;
            }),
        );
        assert!(observed);
        assert!(
            matches!(bootstrap.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.payload.as_ref() == b"continuing")
        );
        assert!(bootstrap.poll_event().is_none());
        bootstrap.accept_rtp(
            now,
            wire(repair, 97, 51, "v", None, b"\0\x05continuing-repair"),
            None,
        );
        assert!(
            matches!(bootstrap.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.header.ssrc == primary && packet.header.sequence == 5 && packet.payload.as_ref() == b"continuing-repair")
        );
        assert_eq!(bootstrap.stats()[0].received_packets, 5);
        ingress.accept_rtp(
            now,
            wire(primary, 96, 1, "v", Some("h"), b"undeclared"),
            None,
        );
        assert!(ingress.poll_event().is_none());
        let mut other = physical.clone();
        other.binding.mid = "other".into();
        other.binding.encodings[0].primary = 200;
        other.binding.encodings[0].repair = Some(201);
        let update = ingress
            .stage_configuration(
                &[(physical.clone(), true), (other.clone(), true)],
                &[],
                true,
            )
            .unwrap();
        ingress.commit_configuration(update);
        let reserved = ingress.test_runtime_bytes();
        assert!(
            ingress.stats().is_empty(),
            "declarations reserve future receivers"
        );
        let replacement_budget = reserved + 2 * crate::ingress::SSRC_GUARD_BYTES;
        let mut constrained = crate::ingress::IngressOwner::new(
            Box::new([]),
            65536,
            replacement_budget,
            9,
            [b'r'; 32],
            crate::receive_feedback::ReceiveFeedback::new(
                Some(PacketFeedbackKind::TransportWide),
                now,
            ),
        )
        .unwrap();
        let update = constrained
            .stage_configuration(
                &[(physical.clone(), true), (other.clone(), true)],
                &[],
                true,
            )
            .unwrap();
        constrained.commit_configuration(update);
        let stored = constrained.test_media_bytes();
        let mut future = physical.clone();
        future.binding.mid = "f".into();
        future.binding.encodings[0].primary = 400;
        future.binding.encodings[0].repair = Some(401);
        assert!(matches!(
            constrained.stage_configuration(&[(future.clone(), true)], &[], false),
            Err(RtpConfigurationError::Capacity)
        ));
        assert_eq!(constrained.test_runtime_bytes(), reserved);
        let mut larger = future.clone();
        larger.binding.mid = "future".into();
        assert!(matches!(
            constrained.stage_configuration(&[(larger, true)], &[primary], false),
            Err(RtpConfigurationError::Capacity)
        ));
        assert_eq!(constrained.test_runtime_bytes(), reserved);
        let update = constrained
            .stage_configuration(&[(physical.clone(), false)], &[], false)
            .unwrap();
        constrained.commit_configuration(update);
        assert_eq!(constrained.test_runtime_bytes(), reserved);
        assert_eq!(constrained.test_media_bytes(), stored);
        assert!(matches!(
            constrained.stage_configuration(&[(future.clone(), true)], &[], false),
            Err(RtpConfigurationError::Capacity)
        ));
        let update = constrained
            .stage_configuration(&[], &[primary], false)
            .unwrap();
        constrained.commit_configuration(update);
        assert!(constrained.test_runtime_bytes() < reserved);
        assert!(constrained.test_media_bytes() < stored);
        let update = constrained
            .stage_configuration(&[(future, true)], &[], false)
            .unwrap();
        constrained.commit_configuration(update);
        assert_eq!(constrained.test_runtime_bytes(), replacement_budget);
        assert_eq!(constrained.test_media_bytes(), stored);
        assert!(constrained.stats().is_empty());

        for invalid in [
            wire(700, 96, 1, "v", Some("h"), b"unknown"),
            wire(primary, 96, 1, "x", Some("h"), b"wrong-mid"),
            wire(primary, 98, 1, "v", Some("h"), b"wrong-pt"),
            wire(primary, 96, 1, "v", Some("l"), b"wrong-rid"),
            wire(repair, 96, 1, "v", None, b"wrong-primary"),
            wire(primary, 97, 50, "v", None, b"\0\x01wrong-repair"),
            wire(201, 97, 50, "v", None, b"\0\x01other-mid"),
            wire(repair, 97, 50, "v", None, b"\0\x01"),
        ] {
            ingress.accept_rtp(now, invalid, None);
            assert!(ingress.poll_event().is_none());
        }
        ingress.accept_rtp(
            now,
            wire(primary, 96, 1, "v", None, b"primary-source"),
            None,
        );
        assert!(matches!(
            ingress.poll_event(),
            Some(crate::Event::EncodingDiscovered(info)) if info.rid.as_deref() == Some("h")
        ));
        let Some(crate::Event::Rtp { mid, rid, packet }) = ingress.poll_event() else {
            panic!("configured primary")
        };
        assert_eq!(mid.as_ref(), "v");
        assert_eq!(rid.as_deref(), Some("h"));
        assert_eq!(packet.payload.as_ref(), b"primary-source");
        ingress.accept_rtp(
            now,
            wire(primary, 96, 2, "v", Some("l"), b"conflicting-rid"),
            None,
        );
        assert!(ingress.poll_event().is_none());
        // RTX is normalized to the configured primary, not admitted as a new source.
        ingress.accept_rtp(
            now,
            wire(repair, 97, 50, "v", None, b"\0\x02repair-source"),
            None,
        );
        let Some(crate::Event::Rtp { packet, .. }) = ingress.poll_event() else {
            panic!("configured repair")
        };
        assert_eq!(packet.header.ssrc, primary);
        assert_eq!(packet.header.sequence, 2);
        assert_eq!(packet.payload.as_ref(), b"repair-source");
        ingress.accept_rtp(now, wire(200, 96, 1, "other", Some("h"), b"other"), None);
        assert!(
            matches!(ingress.poll_event(), Some(crate::Event::EncodingDiscovered(info)) if info.ssrc == 200)
        );
        assert!(
            matches!(ingress.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.header.ssrc == 200)
        );
        assert!(matches!(
            ingress.stage_configuration(&[], &[repair], false),
            Err(RtpConfigurationError::Invalid)
        ));
        assert!(matches!(
            ingress.stage_configuration(&[(physical.clone(), false)], &[primary], false),
            Err(RtpConfigurationError::Invalid)
        ));
        let mut extra = physical.clone();
        extra.binding.mid = "extra".into();
        extra.binding.encodings[0].primary = 400;
        extra.binding.encodings[0].repair = Some(401);
        let staged = ingress
            .stage_configuration(&[(extra, true)], &[], false)
            .unwrap();
        drop(staged);
        assert_eq!(ingress.stats().len(), 2);
        let update = ingress
            .stage_configuration(&[(physical.clone(), false)], &[], false)
            .unwrap();
        ingress.commit_configuration(update);
        ingress.accept_rtp(now, wire(primary, 96, 3, "v", None, b"paused"), None);
        assert!(ingress.poll_event().is_none());
        assert!(ingress.stats()[0].retired);
        ingress.accept_rtp(now, wire(200, 96, 2, "other", None, b"unaffected"), None);
        assert!(
            matches!(ingress.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.header.ssrc == 200 && packet.payload.as_ref() == b"unaffected")
        );
        let update = ingress
            .stage_configuration(&[(physical.clone(), true)], &[], false)
            .unwrap();
        ingress.commit_configuration(update);
        ingress.accept_rtp(
            now,
            wire(primary, 96, 3, "v", Some("h"), b"re-admitted"),
            None,
        );
        let Some(crate::Event::Rtp { rid, packet, .. }) = ingress.poll_event() else {
            panic!("re-admitted primary without rediscovery")
        };
        assert_eq!(rid.as_deref(), Some("h"));
        assert_eq!(packet.payload.as_ref(), b"re-admitted");
        assert_eq!(ingress.stats()[0].received_packets, 3);
        ingress.accept_rtp(now, wire(primary, 96, 4, "v", None, b"queued-old"), None);
        let update = ingress.stage_configuration(&[], &[primary], false).unwrap();
        let retired = ingress.commit_configuration(update);
        ingress.test_runtime_bytes();
        assert!(retired.contains(&primary) && retired.contains(&repair));
        assert_eq!(ingress.stats().len(), 1);
        assert_eq!(ingress.stats()[0].ssrc, Some(200));
        assert_eq!(ingress.stats()[0].received_packets, 2);
        assert!(ingress.has_issued_ssrc(primary) && ingress.has_issued_ssrc(repair));
        assert!(
            matches!(ingress.poll_event(), Some(crate::Event::EncodingRetired { ssrc, .. }) if ssrc == primary)
        );
        assert!(ingress.poll_event().is_none());
        assert!(matches!(
            ingress.stage_configuration(&[(physical.clone(), true)], &[], false),
            Err(RtpConfigurationError::Collision)
        ));
        let mut replacement = physical;
        replacement.binding.encodings[0].primary = 300;
        replacement.binding.encodings[0].repair = Some(301);
        let update = ingress
            .stage_configuration(&[(replacement, true)], &[], false)
            .unwrap();
        ingress.commit_configuration(update);
        ingress.accept_rtp(now, wire(primary, 96, 5, "v", None, b"late-old"), None);
        ingress.accept_rtp(
            now,
            wire(repair, 97, 51, "v", None, b"\0\x05late-repair"),
            None,
        );
        assert!(ingress.poll_event().is_none());
        ingress.accept_rtp(now, wire(300, 96, 1, "v", Some("h"), b"replacement"), None);
        assert!(
            matches!(ingress.poll_event(), Some(crate::Event::EncodingDiscovered(info)) if info.ssrc == 300)
        );
        assert!(
            matches!(ingress.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.header.ssrc == 300 && packet.payload.as_ref() == b"replacement")
        );
        assert_eq!(ingress.stats().len(), 2);
        assert_eq!(ingress.stats()[0].ssrc, Some(200));
        assert_eq!(ingress.stats()[0].received_packets, 2);
        assert_eq!(ingress.stats()[1].received_packets, 1);
        ingress.retire(300).unwrap();
        assert!(matches!(
            ingress.poll_event(),
            Some(crate::Event::EncodingRetired { ssrc: 300, .. })
        ));
        let update = ingress.stage_configuration(&[], &[300], false).unwrap();
        let retired = ingress.commit_configuration(update);
        assert!(retired.contains(&300) && retired.contains(&301));
        assert_eq!(ingress.stats().len(), 1);
        let mut fresh = other;
        fresh.binding.mid = "fresh".into();
        fresh.binding.encodings[0].primary = 400;
        fresh.binding.encodings[0].repair = Some(401);
        let update = ingress
            .stage_configuration(&[(fresh, true)], &[], false)
            .unwrap();
        ingress.commit_configuration(update);
        let update = ingress.stage_configuration(&[], &[], true).unwrap();
        let retired = ingress.commit_configuration(update);
        assert!(
            [200, 201, 400, 401]
                .iter()
                .all(|ssrc| retired.contains(ssrc))
        );
        assert!(ingress.stats().is_empty());
        assert!(matches!(
            ingress.poll_event(),
            Some(crate::Event::EncodingRetired { ssrc: 200, .. })
        ));
        assert!(ingress.poll_event().is_none());
        if primary == 0 {
            let desired: Vec<_> = beyond_encoding_count()
                .inbound
                .into_iter()
                .map(|binding| {
                    (
                        PhysicalBinding {
                            outbound: false,
                            binding,
                        },
                        true,
                    )
                })
                .collect();
            let before = ingress.test_runtime_bytes();
            let staged = ingress.stage_configuration(&desired, &[], true).unwrap();
            ingress.commit_configuration(staged);
            assert!(ingress.test_runtime_bytes() > before);
            for index in [0usize, 256] {
                let binding = &desired[index].0.binding;
                let ssrc = binding.encodings[0].primary;
                ingress.accept_rtp(
                    now,
                    wire(ssrc, 96, 1, &binding.mid, None, b"later-source"),
                    None,
                );
                assert!(
                    matches!(ingress.poll_event(), Some(crate::Event::EncodingDiscovered(info)) if info.ssrc == ssrc)
                );
                assert!(
                    matches!(ingress.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.header.ssrc == ssrc && packet.payload.as_ref() == b"later-source")
                );
            }
            ingress.accept_rtp(now, wire(10_000, 96, 2, "in0", None, b"continuing"), None);
            assert!(
                matches!(ingress.poll_event(), Some(crate::Event::Rtp { packet, .. }) if packet.header.ssrc == 10_000 && packet.payload.as_ref() == b"continuing")
            );
            assert_eq!(ingress.stats().len(), 2);
            assert_eq!(ingress.stats()[0].received_packets, 2);
        }
    }
}

#[test]
#[allow(
    clippy::disallowed_types,
    reason = "exercise the immutable public RTP write payload contract"
)]
fn maximum_typed_namespaces_are_included_before_original_write_admission() {
    let now = Instant::now();
    let mut declared = binding(&"m".repeat(64), 0);
    declared.encodings[0].rid = Some("r".repeat(32));
    validate_binding(&capabilities(), &declared).unwrap();
    let mid = declared.mid.clone();
    let mut egress = crate::egress::MediaEgress::new(
        Box::new([]),
        false,
        &[7; 32],
        65536,
        65536,
        crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
        now,
    )
    .unwrap();
    let update = egress
        .stage_configuration(
            &[(
                PhysicalBinding {
                    outbound: true,
                    binding: declared,
                },
                true,
            )],
            &[7; 32],
            &[],
            true,
        )
        .unwrap();
    egress.commit_configuration(update, now);
    let write = |bytes| crate::RtpWrite {
        sequence: 0,
        timestamp: 0,
        marker: false,
        payload: vec![7; bytes].into(),
        extensions: vec![],
    };
    let before = egress.test_runtime_bytes();
    let input = write(usize::from(u16::MAX).checked_sub(96).unwrap());
    let pointer = input.payload.as_ptr();
    let (error, returned) = egress.admit(now, &mid, input).unwrap_err();
    assert_eq!(error, crate::WriteError::InvalidRtp);
    assert_eq!(returned.payload.as_ptr(), pointer);
    assert_eq!(egress.test_runtime_bytes(), before);
    assert_eq!(egress.stats().0.queued_transport_bytes, 0);
    // Base header 12 + extension preamble 4 + MID/RID/TWCC records 104.
    egress
        .admit(
            now,
            &mid,
            write(usize::from(u16::MAX).checked_sub(120).unwrap()),
        )
        .unwrap();
    assert_eq!(egress.stats().1[0].queued_packets, 1);
}

#[test]
#[allow(
    clippy::disallowed_types,
    reason = "exercise the immutable public RTP write payload contract"
)]
fn pause_preserves_egress_but_terminal_omission_requires_a_fresh_identity() {
    let now = Instant::now();
    let mut egress = crate::egress::MediaEgress::new(
        Box::new([]),
        false,
        &[7; 32],
        65536,
        65536,
        crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
        now,
    )
    .unwrap();
    let physical = PhysicalBinding {
        outbound: true,
        binding: binding("v", 0),
    };
    let id = crate::id::SenderId::new(1).unwrap();
    let (primary, repair, _) = crate::egress::sender_rtp_identity(&[7; 32], id);
    let mut bootstrap_binding = physical.clone();
    bootstrap_binding.binding.encodings[0].primary = primary;
    bootstrap_binding.binding.encodings[0].repair = Some(repair);
    let media_extensions = vec![
        (
            5,
            "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay",
        ),
        (6, crate::negotiation::DEPENDENCY_URIS[0]),
    ];
    bootstrap_binding
        .binding
        .extensions
        .extend(
            media_extensions
                .iter()
                .map(|&(id, uri)| RtpExtensionMapping {
                    id,
                    uri: uri.into(),
                }),
        );
    let expected = crate::negotiation::EgressSenderFacts {
        forwarded_extensions: media_extensions
            .into_iter()
            .map(|(id, uri)| (id, uri.into()))
            .collect(),
        ..bootstrap_binding.egress_facts(id).unwrap()
    };
    assert_eq!(bootstrap_binding.egress_facts(id).unwrap(), expected);
    let mut bootstrap = crate::egress::MediaEgress::new(
        Box::new([expected]),
        false,
        &[7; 32],
        65536,
        65536,
        crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
        now,
    )
    .unwrap();
    assert_eq!(
        bootstrap.declared_answer_fid("v", Some(primary)),
        Some([primary, repair])
    );
    // The same MID, PT, rate, SSRC pair and feedback cannot turn the
    // negotiated VP8 sender into a VP9 sender during typed adoption.
    let mut changed = bootstrap_binding.clone();
    changed.binding.codec.parameters.name = Some("vp9".into());
    assert!(matches!(
        bootstrap.stage_configuration(
            &[(changed, true)],
            &[7; 32],
            &[],
            ConfigurationScope::Scoped,
        ),
        Err(RtpConfigurationError::Collision)
    ));
    assert_eq!(
        bootstrap.profile("v", Some(primary)),
        Some(crate::CodecProfile::Vp8)
    );
    assert_eq!(bootstrap.profile("v", Some(repair)), None);
    let adopted = bootstrap
        .stage_configuration(
            &[(bootstrap_binding, true)],
            &[7; 32],
            &[],
            ConfigurationScope::Scoped,
        )
        .unwrap();
    assert_eq!(bootstrap.retiring_ssrcs(&adopted).count(), 0);
    bootstrap.commit_configuration(adopted, now);
    assert_eq!(bootstrap.stats().1.len(), 1);
    assert_eq!(bootstrap.stats().1[0].ssrc, primary);
    assert_eq!(
        bootstrap.declared_answer_fid("v", Some(primary)),
        Some([primary, repair])
    );
    let other = PhysicalBinding {
        outbound: true,
        binding: binding("other", 200),
    };
    let packet = || crate::RtpWrite {
        sequence: 65536,
        timestamp: 90000,
        marker: true,
        payload: bytes::Bytes::from_static(b"opaque-source"),
        extensions: vec![],
    };
    let update = egress
        .stage_configuration(
            &[(physical.clone(), true), (other.clone(), true)],
            &[7; 32],
            &[],
            true,
        )
        .unwrap();
    egress.commit_configuration(update, now);
    assert_eq!(egress.declared_answer_fid("other", Some(200)), None);
    let reserved = egress.test_runtime_bytes();
    let replacement_budget = reserved
        .checked_add(std::mem::size_of::<[(u32, u64); 2]>())
        .unwrap();
    let mut constrained = crate::egress::MediaEgress::new(
        Box::new([]),
        false,
        &[7; 32],
        65536,
        65536,
        replacement_budget,
        now,
    )
    .unwrap();
    let update = constrained
        .stage_configuration(
            &[(physical.clone(), true), (other, true)],
            &[7; 32],
            &[],
            true,
        )
        .unwrap();
    constrained.commit_configuration(update, now);
    let mut fresh = physical.clone();
    fresh.binding.encodings[0].primary = 100;
    fresh.binding.encodings[0].repair = Some(101);
    assert!(matches!(
        constrained.stage_configuration(&[(fresh.clone(), true)], &[7; 32], &[], false),
        Err(RtpConfigurationError::Capacity)
    ));
    assert_eq!(constrained.test_runtime_bytes(), reserved);
    let swap = constrained
        .stage_configuration(&[(fresh.clone(), true)], &[7; 32], &[0], false)
        .unwrap();
    assert_eq!(constrained.test_runtime_bytes(), reserved);
    drop(swap);
    let update = constrained
        .stage_configuration(&[(physical.clone(), false)], &[7; 32], &[], false)
        .unwrap();
    constrained.commit_configuration(update, now);
    assert_eq!(constrained.test_runtime_bytes(), reserved);
    let update = constrained
        .stage_configuration(&[], &[7; 32], &[0], false)
        .unwrap();
    constrained.commit_configuration(update, now);
    assert!(matches!(
        constrained.stage_configuration(&[(physical.clone(), true)], &[7; 32], &[], false),
        Err(RtpConfigurationError::Collision)
    ));
    let mut larger = fresh.clone();
    larger.binding.mid = "longermid".into();
    assert!(matches!(
        constrained.stage_configuration(&[(larger, true)], &[7; 32], &[], false),
        Err(RtpConfigurationError::Capacity)
    ));
    let update = constrained
        .stage_configuration(&[(fresh, true)], &[7; 32], &[], false)
        .unwrap();
    constrained.commit_configuration(update, now);
    assert_eq!(constrained.test_runtime_bytes(), replacement_budget);
    let replacement = PhysicalBinding {
        outbound: true,
        binding: binding("v", 300),
    };
    let update = constrained
        .stage_configuration(&[(replacement.clone(), true)], &[7; 32], &[], true)
        .unwrap();
    constrained.commit_configuration(update, now);
    constrained.admit(now, "v", packet()).unwrap();
    let update = constrained
        .stage_configuration(&[(replacement, false)], &[7; 32], &[], false)
        .unwrap();
    constrained.commit_configuration(update, now);
    assert!(constrained.test_runtime_bytes() <= replacement_budget);

    egress.admit(now, "v", packet()).unwrap();
    egress.admit(now, "other", packet()).unwrap();
    let charge = egress.stats().0.queued_transport_bytes;
    assert_eq!(egress.stats().1[0].queued_packets, 1);
    egress.set_encoding_active(0, false, now).unwrap();
    assert_eq!(egress.stats().1[0].queued_packets, 0);
    assert_eq!(egress.stats().1[1].ssrc, 200);
    assert_eq!(egress.stats().1[1].queued_packets, 1);
    assert_eq!(egress.stats().0.queued_transport_bytes, charge);
    assert_eq!(
        egress.admit(now, "v", packet()).unwrap_err().0,
        crate::WriteError::UnknownStream
    );
    assert!(matches!(
        egress.stage_configuration(&[], &[7; 32], &[1], false),
        Err(RtpConfigurationError::Invalid)
    ));
    assert!(matches!(
        egress.stage_configuration(&[(physical.clone(), true)], &[7; 32], &[0], false),
        Err(RtpConfigurationError::Invalid)
    ));
    let mut replacement = PhysicalBinding {
        outbound: true,
        binding: binding("v", 100),
    };
    replacement.binding.codec.repair_payload_type = None;
    replacement.binding.encodings[0].repair = None;
    let staged = egress
        .stage_configuration(&[(replacement.clone(), true)], &[7; 32], &[], false)
        .unwrap();
    drop(staged);
    assert_eq!(egress.stats().1.len(), 2);
    egress.set_encoding_active(0, true, now).unwrap();
    assert_eq!(egress.stats().1.len(), 2);
    assert_eq!(egress.stats().1[0].ssrc, 0);
    let next = |sequence| crate::RtpWrite {
        sequence,
        ..packet()
    };
    egress.admit(now, "v", next(65_537)).unwrap();
    assert_eq!(egress.stats().1[0].queued_packets, 1);
    egress.discard_pending("v").unwrap();
    assert_eq!(egress.stats().1[0].queued_packets, 0);
    assert_eq!(egress.stats().1[1].queued_packets, 1);
    egress.admit(now, "v", next(65_538)).unwrap();
    assert_eq!(egress.stats().1[0].queued_packets, 1);
    let update = egress
        .stage_configuration(&[], &[7; 32], &[0], false)
        .unwrap();
    assert_eq!(
        egress.retiring_ssrcs(&update).collect::<Vec<_>>(),
        vec![0, 1]
    );
    egress.commit_configuration(update, now);
    assert_eq!(egress.stats().1.len(), 1);
    assert_eq!(egress.stats().1[0].ssrc, 200);
    assert_eq!(egress.stats().1[0].queued_packets, 1);
    assert_eq!(
        egress.admit(now, "v", packet()).unwrap_err().0,
        crate::WriteError::UnknownStream
    );
    assert!(matches!(
        egress.stage_configuration(&[(physical, true)], &[7; 32], &[], false),
        Err(RtpConfigurationError::Collision)
    ));
    let update = egress
        .stage_configuration(&[(replacement, true)], &[7; 32], &[], false)
        .unwrap();
    egress.commit_configuration(update, now);
    assert_eq!(egress.stats().1.len(), 2);
    assert_eq!(egress.stats().1[1].ssrc, 100);
    assert_eq!(egress.stats().1[1].transmitted_packets, 0);
    egress.admit(now, "v", packet()).unwrap();
    assert_eq!(egress.stats().1[1].queued_packets, 1);
    assert_eq!(egress.stats().1[0].queued_packets, 1);
    let update = egress
        .stage_configuration(&[], &[7; 32], &[], true)
        .unwrap();
    assert_eq!(
        egress
            .retiring_ssrcs(&update)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([100, 200, 201])
    );
    egress.commit_configuration(update, now);
    assert!(egress.stats().1.is_empty());
    let desired: Vec<_> = beyond_encoding_count()
        .outbound
        .into_iter()
        .map(|binding| {
            (
                PhysicalBinding {
                    outbound: true,
                    binding,
                },
                true,
            )
        })
        .collect();
    let before = egress.test_runtime_bytes();
    let staged = egress
        .stage_configuration(&desired, &[7; 32], &[], true)
        .unwrap();
    egress.commit_configuration(staged, now);
    assert!(egress.test_runtime_bytes() > before);
    for index in [0usize, 256] {
        egress
            .admit(now, &desired[index].0.binding.mid, packet())
            .unwrap();
    }
    let mut next = packet();
    next.sequence = next.sequence.checked_add(1).unwrap();
    egress.admit(now, "out0", next).unwrap();
    assert_eq!(egress.stats().1.len(), 257);
    assert_eq!(egress.stats().1[0].queued_packets, 2);
    assert_eq!(egress.stats().1[256].ssrc, 20_512);
    assert_eq!(egress.stats().1[256].queued_packets, 1);
}

#[test]
fn sender_adoption_cannot_raise_h264_level_on_an_existing_ssrc() {
    let id = crate::id::SenderId::new(1).unwrap();
    let (primary, repair, _) = crate::egress::sender_rtp_identity(&[7; 32], id);
    let mut outbound = PhysicalBinding {
        outbound: true,
        binding: binding("screen", primary),
    };
    outbound.binding.encodings[0].repair = Some(repair);
    let params = &mut outbound.binding.codec.parameters;
    params.name = Some("h264".into());
    params.fmtp = [
        ("packetization-mode".into(), "1".into()),
        ("profile-level-id".into(), "42e01f".into()),
    ]
    .into();
    let current = params.profile().unwrap();
    let mut egress = crate::egress::MediaEgress::new(
        Box::new([outbound.egress_facts(id).unwrap()]),
        false,
        &[7; 32],
        65536,
        65536,
        crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
        Instant::now(),
    )
    .unwrap();
    let mut raised = outbound.clone();
    raised
        .binding
        .codec
        .parameters
        .fmtp
        .insert("profile-level-id".into(), "42e028".into());
    assert!(matches!(
        egress.stage_configuration(&[(raised, true)], &[7; 32], &[], ConfigurationScope::Scoped),
        Err(RtpConfigurationError::Collision)
    ));
    assert_eq!(egress.profile("screen", None), Some(current));
    let paused = egress
        .stage_configuration(
            &[(outbound, false)],
            &[7; 32],
            &[],
            ConfigurationScope::Scoped,
        )
        .unwrap();
    egress.commit_configuration(paused, Instant::now());
    assert_eq!(egress.profile("screen", None), None);
    assert_eq!(egress.profile("screen", Some(primary)), Some(current));
}

#[test]
fn compiled_bindings_share_static_validation_but_not_live_admission() {
    let caps = capabilities();
    let compiler = RtpBindingCompiler::new(caps.clone()).unwrap();
    let mut direct = connection();
    let mut compiled = connection();
    direct.set_rtp_capabilities(caps.clone()).unwrap();
    compiled.set_rtp_capabilities(caps).unwrap();
    let mut inbound = binding("in", 100);
    inbound.encodings.push(RtpEncoding {
        primary: 102,
        repair: Some(103),
        rid: None,
        active: true,
    });
    let mut desired = RtpConfiguration {
        inbound: vec![inbound],
        outbound: vec![binding("out", 200), binding("unrelated", 300)],
    };
    let mut description = compiler.compile_configuration(desired.clone()).unwrap();
    for active in [false, true] {
        description.inbound[0].set_active(active);
        for encoding in &mut desired.inbound[0].encodings {
            encoding.active = active;
        }
        direct.configure_rtp(desired.clone()).unwrap();
        compiled
            .configure_compiled_rtp(description.clone())
            .unwrap();
        assert_eq!(compiled.rtp_configuration(), Some(desired.clone()));
        assert_eq!(compiled.rtp_configuration(), direct.rtp_configuration());
    }

    let mut unsupported = binding("bad", 400);
    unsupported
        .codec
        .parameters
        .fmtp
        .insert("unknown".into(), "1".into());
    assert!(matches!(
        compiler.compile(unsupported),
        Err(RtpConfigurationError::Unsupported)
    ));
    let before = compiled.rtp_configuration();
    let mut different = capabilities();
    different.limits.max_identity_guard_bytes /= 2;
    let wrong_context = RtpBindingCompiler::new(different).unwrap();
    let mut wrong_context = wrong_context.compile(binding("out", 400)).unwrap();
    wrong_context.set_active(false);
    assert_eq!(
        compiled.update_compiled_rtp(CompiledRtpConfigurationPatch {
            outbound: vec![wrong_context],
            ..Default::default()
        }),
        Err(RtpConfigurationError::CapabilityState)
    );
    assert_eq!(compiled.rtp_configuration(), before);

    // Compilation cannot know whether a physical identity has already been issued.
    let mut collision = binding("out", 300);
    collision.encodings[0].repair = Some(301);
    let collision = compiler.compile(collision).unwrap();
    assert_eq!(
        compiled.update_compiled_rtp(CompiledRtpConfigurationPatch {
            outbound: vec![collision],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Collision)
    );
    assert_eq!(compiled.rtp_configuration(), before);

    let mut replacement = binding("out", 400);
    replacement.extensions.reverse();
    let replacement = compiler.compile(replacement).unwrap();
    assert!(replacement.extension_order.windows(2).all(|pair| {
        replacement.description().extensions[pair[0]].id
            < replacement.description().extensions[pair[1]].id
    }));
    compiled
        .update_compiled_rtp(CompiledRtpConfigurationPatch {
            outbound: vec![replacement.clone()],
            ..Default::default()
        })
        .unwrap();
    let installed = compiled.rtp_configuration().unwrap();
    assert_eq!(installed.outbound[0], *replacement.description());
    assert_eq!(installed.outbound[1], binding("unrelated", 300));
    compiled
        .update_compiled_rtp(CompiledRtpConfigurationPatch {
            remove_encodings: BTreeSet::from([400]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        compiled.update_compiled_rtp(CompiledRtpConfigurationPatch {
            outbound: vec![replacement],
            ..Default::default()
        }),
        Err(RtpConfigurationError::Collision)
    );
}

#[test]
fn installed_encoding_activity_updates_only_operational_membership() {
    let mut connection = connection();
    connection.set_rtp_capabilities(capabilities()).unwrap();
    let mut inbound = binding("in", 100);
    inbound.encodings.push(RtpEncoding {
        primary: 102,
        repair: Some(103),
        rid: None,
        active: true,
    });
    connection
        .update_rtp(RtpConfigurationPatch {
            inbound: vec![inbound],
            outbound: vec![binding("out", 200), binding("unrelated", 300)],
            ..Default::default()
        })
        .unwrap();
    let before = connection.rtp_configuration().unwrap();
    for primary in [100, 102, 200] {
        connection.set_rtp_encoding_active(primary, false).unwrap();
        connection.set_rtp_encoding_active(primary, false).unwrap();
    }
    let paused = connection.rtp_configuration().unwrap();
    assert!(
        paused.inbound[0]
            .encodings
            .iter()
            .all(|encoding| !encoding.active)
    );
    assert!(!paused.outbound[0].encodings[0].active);
    assert_eq!(paused.outbound[1], before.outbound[1]);
    assert_eq!(
        connection.set_rtp_encoding_active(101, true),
        Err(RtpConfigurationError::Invalid)
    );
    assert_eq!(
        connection.set_rtp_encoding_active(999, true),
        Err(RtpConfigurationError::Invalid)
    );
    assert_eq!(connection.rtp_configuration(), Some(paused));
    for primary in [100, 102, 200] {
        connection.set_rtp_encoding_active(primary, true).unwrap();
    }
    assert_eq!(connection.rtp_configuration(), Some(before));
    connection
        .update_rtp(RtpConfigurationPatch {
            remove_encodings: BTreeSet::from([100]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        connection.set_rtp_encoding_active(100, true),
        Err(RtpConfigurationError::Invalid)
    );
    assert!(connection.rtp_ssrc_reserved(100));
    connection.set_rtp_encoding_active(102, false).unwrap();
    connection.set_rtp_encoding_active(102, true).unwrap();
}

#[test]
fn codec_parameter_model_accepts_opus_vp8_h264_and_representative_vp9_without_enum_conversion() {
    let mut caps = capabilities();
    let mut opus = codec();
    opus.name = Some("opus".into());
    opus.clock_rate = 48000;
    opus.channels = Some(2);
    opus.fmtp.insert("useinbandfec".into(), "1".into());
    for refresh in ["nack pli", "ccm fir"] {
        let mut incompatible = opus.clone();
        incompatible.feedback.insert(refresh.into());
        assert!(incompatible.profile().is_none());
    }
    let mut h264 = codec();
    h264.name = Some("h264".into());
    h264.fmtp.insert("packetization-mode".into(), "1".into());
    h264.fmtp.insert("profile-level-id".into(), "42e01f".into());
    let mut vp9 = codec();
    vp9.name = Some("vp9".into());
    vp9.fmtp.insert("profile-id".into(), "0".into());
    let mut av1 = codec();
    av1.name = Some("av1".into());
    av1.fmtp.extend([
        ("profile".into(), "1".into()),
        ("level-idx".into(), "12".into()),
        ("tier".into(), "1".into()),
    ]);
    caps.codecs.extend(
        [opus, h264, vp9, av1]
            .into_iter()
            .map(|parameters| RtpCodecCapability {
                repair: parameters.name.as_deref() != Some("vp9"),
                parameters,
            }),
    );
    caps.validate().unwrap();
    for supported in &caps.codecs {
        let parameters = &supported.parameters;
        let mut media = binding("v", 100);
        media.kind = if parameters.name.as_deref() == Some("opus") {
            MediaKind::Audio
        } else {
            MediaKind::Video
        };
        media.codec.parameters = parameters.clone();
        let state = RtpConfigurationState::with_capabilities(caps.clone()).unwrap();
        if !supported.repair {
            assert!(matches!(
                state.stage(RtpConfiguration {
                    inbound: vec![media.clone()],
                    outbound: vec![]
                }),
                Err(RtpConfigurationError::Unsupported)
            ));
            media.codec.repair_payload_type = None;
            media.encodings[0].repair = None;
        }
        let config = RtpConfiguration {
            inbound: vec![media.clone()],
            outbound: vec![],
        };
        let update = state.stage(config).unwrap();
        let staged = &update.bindings;
        assert_eq!(staged[0].0.binding.codec.parameters, *parameters);
        let facts = staged[0].0.ingress_facts();
        let codec = &facts.payloads[0];
        assert_eq!(codec.payload_type, 96);
        assert_eq!(codec.clock_rate, parameters.clock_rate);
        assert_eq!(codec.channels, parameters.channels);
        assert_eq!(
            codec.profile,
            match parameters.name.as_deref().unwrap() {
                "vp8" => Some(crate::CodecProfile::Vp8),
                "vp9" => Some(crate::CodecProfile::Vp9 { profile_id: 0 }),
                "opus" => Some(crate::CodecProfile::Opus),
                "h264" => Some(crate::CodecProfile::H264 {
                    profile_level_id: Some(0x42e01f),
                    packetization_mode: 1,
                    level_asymmetry_allowed: false,
                }),
                "av1" => Some(crate::CodecProfile::Av1 {
                    profile: 1,
                    level_idx: 12,
                    tier: 1
                }),
                _ => None,
            }
        );
    }
}

#[test]
fn independent_limits_are_narrower_than_direct_codec_negotiation() {
    use crate::CodecProfile;
    use pulsebeam_core::media::independent::Codec;
    let adapt = |profile: CodecProfile| profile.independent_video(1280, 720);
    let h264 = |id, mode| CodecProfile::H264 {
        profile_level_id: Some(id),
        packetization_mode: mode,
        level_asymmetry_allowed: true,
    };
    let av1 = |profile, level_idx, tier| CodecProfile::Av1 {
        profile,
        level_idx,
        tier,
    };
    for unsupported in [
        CodecProfile::Opus,
        CodecProfile::Opaque,
        CodecProfile::Vp9 { profile_id: 2 },
        h264(0x42e01f, 0),
        h264(0x64001f, 1),
        h264(0x42e0ff, 1),
        h264(0x42f00b, 1),
        av1(1, 5, 0),
        av1(0, 31, 0),
        av1(0, 5, 2),
    ] {
        assert!(adapt(unsupported).is_none(), "{unsupported:?}");
    }
    assert!(CodecProfile::Vp8.independent_video(1280, 0).is_none());
    let Some(Codec::H264(h264)) = adapt(h264(0x4d8028, 1)) else {
        panic!("equivalent constrained baseline")
    };
    assert_eq!((h264.width, h264.height, h264.level_idc), (1280, 720, 40));
    let Some(Codec::Av1(main)) = adapt(av1(0, 12, 1)) else {
        panic!("main profile")
    };
    assert_eq!((main.width, main.height, main.level), (1280, 720, 12));
    assert!(main.high_tier && !main.ten_bit && !main.monochrome);
}

#[test]
fn av1_binding_does_not_borrow_advertisement_from_another_profile() {
    let mut caps = capabilities();
    let mut stock = codec();
    stock.name = Some("av1".into());
    stock.fmtp.extend([
        ("profile".into(), "0".into()),
        ("level-idx".into(), "5".into()),
        ("tier".into(), "0".into()),
    ]);
    caps.codecs.push(RtpCodecCapability {
        parameters: stock.clone(),
        repair: true,
    });
    let compiler = RtpBindingCompiler::new(caps).unwrap();
    let mut requested = binding("v", 100);
    requested.codec.parameters = stock;
    assert!(compiler.compile(requested.clone()).is_ok());
    requested
        .codec
        .parameters
        .fmtp
        .insert("profile".into(), "1".into());
    assert!(matches!(
        compiler.compile(requested),
        Err(RtpConfigurationError::Unsupported)
    ));
}

#[test]
fn av1_config_defaults_and_reserved_parameters() {
    assert_eq!(
        av1_profile(&BTreeMap::new()),
        Some(crate::CodecProfile::Av1 {
            profile: 0,
            level_idx: 5,
            tier: 0
        })
    );
    for (key, value) in [
        ("profile", "3"),
        ("level-idx", "24"),
        ("level-idx", "30"),
        ("level-idx", "32"),
        ("tier", "2"),
        ("tier", "+1"),
        ("unknown", "0"),
    ] {
        let mut params = codec();
        params.name = Some("av1".into());
        params.fmtp.insert(key.into(), value.into());
        assert_eq!(
            validate_codec(&params),
            Err(RtpConfigurationError::Unsupported)
        );
    }
}
