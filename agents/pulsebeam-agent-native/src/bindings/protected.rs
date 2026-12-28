use super::*;
use crate::{NegotiatedProfiles, bindings};
use pulsebeam_agent_core::{
    DataDelivery,
    message::{ByteStream, MAX_BYTES, Record, SendStep},
};
use pulsebeam_proto::{native::*, state as wire};
use pulsebeam_rtc::{
    ConnectionEntropy, ConnectionLimits, MID_EXTENSION, NetworkInput, Output, Transmit,
    TransmitKind, TransmitTarget, UdpRtpBootstrap, UdpRtpControl, UdpRtpRole,
};
use wire::NativeRtpInstance;

const STEP: Duration = Duration::from_millis(10);
const CAP: usize = 1_200;
const CONTROL: UdpRtpControl = UdpRtpControl {
    client: [10, 11],
    edge: [12, 13],
    payload_type: 126,
    repair_payload_type: 127,
    mid_extension_id: 32,
};

#[test]
fn max_record_uses_protected_rtc_and_resumes_exactly_after_queue_pressure() {
    let at = Instant::now();
    let scope = MediaScope::new(1.try_into().unwrap());
    let (mut client, mut edge, profiles, control) = pair(at);
    let instance = NativeRtpInstance {
        require_descriptor: false,
        mid: "bytes".into(),
        primary: 401,
        repair: Some(402),
        cname: "publisher".into(),
    };
    let first_sequence = u16::MAX - 1;
    let binding = profiles
        .binding(Direction::ClientToEdge, 4, &instance)
        .unwrap();
    let mut sender = message::Sender::default();
    let mut next = u64::from(first_sequence);
    bindings::install(&mut client, Direction::ClientToEdge, binding.clone()).unwrap();
    let stream = ByteStream::from_payload_budget(
        instance.primary,
        binding.codec.payload_type,
        binding
            .udp_payload_budget(instance.primary, &[], CAP)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stream.payload_budget(), CAP - (12 + 4 + 8 + 16 + 2));
    let topic_payload = pulsebeam_core::rtp_wire::channel::projected_payload_budget(
        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
        true,
        None,
    )
    .unwrap();
    assert!(topic_payload < stream.payload_budget());
    let mut receiver = message::Receiver::new(
        stream,
        DataDelivery::Reliable,
        jitter::Limits::for_rtp(Duration::from_millis(60), 64, 64, 80_000).unwrap(),
        Duration::from_secs(2),
    );
    assert!(
        profiles
            .binding(Direction::EdgeToClient, 4, &instance)
            .is_err()
    );
    bindings::install(&mut edge, Direction::EdgeToClient, binding.clone()).unwrap();
    let facts = wire::DataTrack::topic(wire::DataDelivery::Latest);
    let mut submit = |client: &mut RtcConnection, now: Instant, sender: &mut message::Sender| {
        Sender {
            rtc: client,
            installed: Some(SendLeg {
                rtp: &binding,
                instance: &instance,
                facts: Some(&facts),
                scope,
                next: &mut next,
            }),
            max_udp_bytes: CAP,
        }
        .submit_message(now, now.duration_since(at), sender)
    };
    let mut now = connect(&mut client, &mut edge, at, scope);

    let bytes: Vec<_> = (0..=u8::MAX).cycle().take(MAX_BYTES).collect();
    let sampled_at = now.duration_since(at);
    let expires = sampled_at + Duration::from_secs(10);
    let timestamp = u32::try_from(sampled_at.as_millis() * 90).unwrap();
    sender.enqueue(bytes.clone(), sampled_at, expires).unwrap();
    assert!(matches!(
        sender.enqueue(vec![1], sampled_at, expires),
        Err(message::SendRefused::Busy)
    ));
    let mut blocked = false;
    let mut originals = 0;
    // Lose the primary immediately before wrap. A zero-delay consumer and a
    // message receiver see the same repaired packet with different deadlines.
    let lost = u64::from(u16::MAX);
    let mut immediate = jitter::Buffer::new(
        scope,
        jitter::Limits::for_rtp(Duration::ZERO, 8, 4, 8192).unwrap(),
    );
    let mut positions = std::collections::BTreeSet::new();
    let mut repaired = false;
    let mut expired = false;
    let mut budget = false;
    let mut records = Vec::new();
    let mut queued_second = false;
    for _ in 0..1_000 {
        for _ in 0..4 {
            match submit(&mut client, now, &mut sender) {
                Ok(SendStep::Admitted { marker: false }) => (),
                Ok(SendStep::Admitted { marker: true }) if !queued_second => {
                    sender.enqueue(vec![7], sampled_at, expires).unwrap();
                    queued_second = true;
                }
                Ok(SendStep::Admitted { marker: true } | SendStep::Idle) => break,
                Err(WriteError::WouldBlock) => {
                    blocked = true;
                    break;
                }
                step => panic!("unexpected local send step: {step:?}"),
            }
        }
        originals += pump(
            &mut client,
            &mut edge,
            now,
            scope,
            |tx| match tx.kind {
                TransmitKind::Original { .. } => tx.payload[2..4] != u16::MAX.to_be_bytes(),
                TransmitKind::Repair { ssrc } => {
                    assert_eq!(Some(ssrc), instance.repair);
                    repaired = true;
                    true
                }
                _ => true,
            },
            |event| {
                if let Event::BandwidthEstimate(rate) = &event {
                    budget |= rate.as_bps() > 0;
                }
                let Event::Rtp { mid, packet, .. } = &event else {
                    return;
                };
                assert!(positions.insert(packet.position));
                if packet.position == u64::from(first_sequence) {
                    assert_eq!(packet.payload.len(), topic_payload);
                }
                assert_eq!(u64::from(packet.header.sequence), packet.position & 0xffff);
                let input = Primary {
                    scope,
                    resource: 1,
                    packet,
                }
                .jitter_input();
                let result = immediate.push(now, input);
                if packet.position == lost {
                    assert!(
                        expired
                            && matches!(
                                result,
                                jitter::Push::Rejected {
                                    reason: jitter::Rejected::Late,
                                    ..
                                }
                            )
                    );
                } else {
                    assert!(matches!(result, jitter::Push::Queued));
                    while let Some(output) = immediate.poll(now).unwrap() {
                        if let jitter::Output::Gap { sequence, .. } = output {
                            assert_eq!(sequence, lost..lost + 1);
                            expired = true;
                        }
                    }
                }
                assert_eq!(packet.header.timestamp, timestamp);
                assert_eq!(mid.as_ref(), instance.mid);
                receiver
                    .push_primary(
                        now.duration_since(at),
                        packet.arrival.duration_since(at),
                        packet.position,
                        packet.header,
                        &packet.payload,
                        packet
                            .extensions
                            .iter()
                            .find(|ext| ext.uri.as_ref() == pulsebeam_core::dd::WEBRTC_URI)
                            .unwrap()
                            .value
                            .as_ref(),
                    )
                    .unwrap();
            },
        );
        loop {
            match receiver.poll(now.duration_since(at)).unwrap() {
                message::Step::Pending => break,
                message::Step::Progress(assembly) => {
                    assert!(assembly.gap.is_none());
                    records.extend(assembly.record);
                }
                _ => panic!("unexpected receive gap or expiry"),
            }
        }
        if records.len() == 2 {
            break;
        }
        now += STEP;
    }
    assert!(blocked);
    assert!(budget && repaired && expired);
    assert_eq!(positions.len(), originals);
    assert!(
        positions
            .into_iter()
            .eq((u64::from(first_sequence)..).take(originals))
    );
    assert_eq!(originals, MAX_BYTES.div_ceil(topic_payload) + 1);
    assert_eq!(
        records,
        [
            Record {
                sequence: 0,
                timestamp,
                bytes
            },
            Record {
                sequence: 1,
                timestamp,
                bytes: vec![7]
            },
        ]
    );

    sender.enqueue(vec![8], now - at, now - at + STEP).unwrap();
    now += STEP;
    assert_eq!(
        submit(&mut client, now, &mut sender).unwrap(),
        SendStep::Expired
    );
    assert_eq!(sender.deadline(), None);
    sender.enqueue(vec![9], now - at, expires).unwrap();
    assert_eq!(
        submit(&mut client, now, &mut sender).unwrap(),
        SendStep::Admitted { marker: true }
    );
    let mut session = ClientSession {
        generation: 1.try_into().unwrap(),
        resource_generation: 1.try_into().unwrap(),
        rtc: client,
        profiles,
        control,
        pending: None,
    };
    let mut original = None;
    for _ in 0..30 {
        if let pump::Output::Send(write) = session.poll_authorized(now, |s| s == scope).unwrap() {
            let packet = write.datagram().unwrap();
            if packet
                .payload
                .get(1)
                .is_some_and(|pt| pt & 127 == binding.codec.payload_type)
            {
                original = Some(packet.payload.to_vec());
                write.complete(false).unwrap();
                break;
            }
            write.complete(true).unwrap();
        }
        now += STEP;
    }
    let original = original.expect("protected write offered");
    let pump::Output::Send(retry) = session.poll_authorized(now, |s| s == scope).unwrap() else {
        panic!("lost blocked protected write");
    };
    assert_eq!(retry.datagram().unwrap().payload, original);
    retry.complete(false).unwrap();
    bindings::retire(&mut session.rtc, instance.primary).unwrap();
    assert!(matches!(
        session.poll_authorized(now, |_| true).unwrap(),
        pump::Output::Discarded
    ));
    assert!(session.pending.is_none());
    let mut bindings = Bindings::new(Box::new(session));
    bindings.disconnect().unwrap();
    assert!(matches!(
        bindings.poll_output(now).unwrap(),
        pump::Output::Closed(pump::CloseReason::Aborted)
    ));
    bindings::retire(&mut edge, instance.primary).unwrap();
    assert!(edge.rtp_receive_binding(instance.primary).is_none());
}

#[test]
fn opaque_refresh_can_overtake_first_activation_but_not_cross_a_pause_or_retirement() {
    let at = Instant::now();
    let (mut client, mut edge, profiles, _) = pair(at);
    let scope = MediaScope::new(1.try_into().unwrap());
    let mut now = connect(&mut client, &mut edge, at, scope);
    for primary in [401, 403, 405, 407] {
        let instance = NativeRtpInstance {
            require_descriptor: false,
            mid: format!("data{primary}"),
            primary,
            repair: Some(primary + 1),
            cname: "publisher".into(),
        };
        let mut binding = profiles
            .binding(Direction::ClientToEdge, 4, &instance)
            .unwrap();
        bindings::install(&mut edge, Direction::EdgeToClient, binding.clone()).unwrap();
        binding.encodings[0].active = false;
        bindings::install(&mut client, Direction::ClientToEdge, binding).unwrap();
    }
    let drain = |client: &mut RtcConnection, edge: &mut RtcConnection, now| {
        let mut events = Vec::new();
        for _ in 0..3 {
            pump(
                client,
                edge,
                now,
                scope,
                |_| true,
                |event| {
                    if let Event::KeyframeRequested { ssrc, kind } = event {
                        assert_eq!(kind, pulsebeam_rtc::PictureRequest::Pli);
                        events.push(ssrc);
                    }
                },
            );
        }
        events
    };

    // 403 has been live before. 405 will be retired, 407 will time out.
    client.set_rtp_encoding_active(403, true).unwrap();
    client.set_rtp_encoding_active(403, false).unwrap();
    for _ in 0..2 {
        now += Duration::from_millis(500);
        for primary in [401, 403, 405, 407] {
            edge.request_keyframe(primary).unwrap();
        }
        assert!(drain(&mut client, &mut edge, now).is_empty());
    }
    bindings::retire(&mut client, 405).unwrap();
    for primary in [401, 403] {
        client.set_rtp_encoding_active(primary, true).unwrap();
    }
    assert_eq!(drain(&mut client, &mut edge, now), [401]);
    now += Duration::from_millis(4500);
    client.set_rtp_encoding_active(407, true).unwrap();
    assert!(drain(&mut client, &mut edge, now).is_empty());
    edge.request_keyframe(403).unwrap();
    assert_eq!(drain(&mut client, &mut edge, now), [403]);
}

fn connect(
    client: &mut RtcConnection,
    edge: &mut RtcConnection,
    mut now: Instant,
    scope: MediaScope,
) -> Instant {
    let mut connected = 0_usize;
    for _ in 0..100 {
        now = now.checked_add(STEP).unwrap();
        pump(
            client,
            edge,
            now,
            scope,
            |_| true,
            |event| {
                if matches!(event, Event::Connected) {
                    connected = connected.checked_add(1).unwrap();
                }
            },
        );
        if connected == 2 {
            break;
        }
    }
    assert_eq!(connected, 2);
    now
}

fn pair(
    at: Instant,
) -> (
    RtcConnection,
    RtcConnection,
    NegotiatedProfiles,
    pulsebeam_rtc::UdpRtpControlStream,
) {
    let directional = DirectionCapabilities {
        rtp: wire::RtpCapabilities {
            header_extensions: vec![MID_EXTENSION.into(), pulsebeam_core::dd::WEBRTC_URI.into()],
            rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            ..Default::default()
        },
        extension_forms: vec![ExtensionForm::Mixed],
        opaque: vec![OpaqueCapability {
            clock_rate: Default::default(),
            feedback: vec!["ack ccfb".into(), "nack".into(), "nack pli".into()],
            rtx_supported: true,
        }],
    };
    let table = ProfileTable::new(vec![RtpProfile {
        id: 4,
        direction: Direction::ClientToEdge,
        format: PayloadFormat::Opaque {
            clock_rate: Default::default(),
        },
        payload_type: 107,
        rtx_payload_type: Some(108),
        header_extensions: vec![
            wire::RtpHeaderExtensionParameters {
                id: 32,
                uri: MID_EXTENSION.into(),
            },
            wire::RtpHeaderExtensionParameters {
                id: 4,
                uri: pulsebeam_core::dd::WEBRTC_URI.into(),
            },
        ],
        extension_form: ExtensionForm::Mixed,
        rtcp_mode: wire::RtcpMode::ReducedSize,
        feedback: directional.opaque.first().unwrap().feedback.clone(),
    }])
    .unwrap();
    let profiles = NegotiatedProfiles::check(
        table,
        &DirectionalCapabilities {
            client_to_edge: directional.clone(),
            edge_to_client: directional,
        },
    )
    .unwrap();
    let prepare = |address: &str, seed| {
        UdpRtpBootstrap::prepare(
            vec![address.parse().unwrap()],
            None,
            ConnectionLimits {
                max_queued_media_bytes: 2_000,
                ..Default::default()
            },
            ConnectionEntropy::new([seed; 32]),
        )
        .unwrap()
    };
    let client = prepare("192.0.2.1:50000", 1);
    let edge = prepare("192.0.2.2:41000", 2);
    let client_peer = edge.parameters().clone();
    let edge_peer = client.parameters().clone();
    let (client, control) = client
        .connect_with_control(
            client_peer,
            UdpRtpRole::Client,
            profiles.capabilities().unwrap(),
            CONTROL,
            at,
        )
        .unwrap();
    let (edge, _) = edge
        .connect_with_control(
            edge_peer,
            UdpRtpRole::Edge,
            profiles.capabilities().unwrap(),
            CONTROL,
            at,
        )
        .unwrap();
    (client, edge, profiles, control)
}

fn pump(
    client: &mut RtcConnection,
    edge: &mut RtcConnection,
    now: Instant,
    scope: MediaScope,
    mut forward: impl FnMut(&Transmit) -> bool,
    mut observe: impl FnMut(Event),
) -> usize {
    let mut originals = 0_usize;
    for from_client in [true, false] {
        let (from, to) = if from_client {
            (&mut *client, &mut *edge)
        } else {
            (&mut *edge, &mut *client)
        };
        for _ in 0..32 {
            match from.poll(now) {
                Output::Transmit(tx) => deliver(now, tx, to),
                Output::Handoff {
                    id,
                    scope: actual_scope,
                    transmit,
                } => {
                    assert_eq!(actual_scope, Some(scope));
                    assert!(from.handoff_pending(id));
                    if matches!(transmit.kind, TransmitKind::Original { .. }) {
                        assert!(transmit.payload.len() <= CAP - 2);
                        originals = originals.saturating_add(1);
                    }
                    if forward(&transmit) {
                        deliver(now, transmit, to);
                    }
                    assert!(from.resolve_handoff(id, true));
                }
                Output::Event(event) => observe(event),
                Output::Idle { .. } => break,
                output => panic!("unexpected output: {output:?}"),
            }
        }
    }
    originals
}

fn deliver(now: Instant, tx: Transmit, to: &mut RtcConnection) {
    let TransmitTarget::Udp { local, remote, ecn } = tx.target else {
        panic!("expected UDP");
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
