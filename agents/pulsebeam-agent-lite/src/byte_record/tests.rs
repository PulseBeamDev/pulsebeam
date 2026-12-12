use super::*;
use pulsebeam_agent_core::byte_record::{MAX_BYTES, Record};
use pulsebeam_proto::{native_lite::*, state as wire};
use pulsebeam_rtc::{
    ConnectionEntropy, ConnectionLimits, MID_EXTENSION, NetworkInput, Output, Transmit,
    TransmitKind, TransmitTarget, UdpRtpBootstrap, UdpRtpControl, UdpRtpRole,
};

const STEP: Duration = Duration::from_millis(10);
const CAP: usize = 1_200;
const CONTROL: UdpRtpControl = UdpRtpControl {
    client: [10, 11],
    edge: [12, 13],
    payload_type: 114,
    repair_payload_type: 115,
    mid_extension_id: 32,
};

#[test]
fn max_record_uses_protected_rtc_and_resumes_exactly_after_queue_pressure() {
    let at = Instant::now();
    let scope = MediaScope::new(1.try_into().unwrap());
    let stale_scope = MediaScope::new(2.try_into().unwrap());
    let lifetime = Lifetime {
        scope,
        clock_origin: at,
    };
    let (mut client, mut edge, profiles) = pair(at);
    let instance = LiteRtpInstance {
        mid: "bytes".into(),
        primary: 401,
        repair: Some(402),
        cname: "publisher".into(),
    };
    let first_sequence = u16::MAX - 1;
    let mut sender = profiles
        .install_byte_record_sender(
            &mut client,
            4,
            &instance,
            lifetime,
            SendConfig {
                first_sequence,
                max_udp_bytes: CAP,
            },
        )
        .unwrap();
    let receive = ReceiveConfig {
        mode: TopicMode::Ordered,
        reorder_delay: Duration::from_millis(60),
        reorder_distance: 64,
        buffered_packets: 64,
        buffered_bytes: 80_000,
        assembly_lifetime: Duration::from_secs(2),
    };
    assert!(matches!(
        profiles.install_byte_record_receiver(&mut edge, 4, &instance, lifetime, receive),
        Err(InstallError::Profile(_))
    ));
    let binding = profiles
        .binding(Direction::ClientToEdge, 4, &instance)
        .unwrap();
    // The peer installs the client-to-edge profile as RTC inbound.
    let mut receiver = Receiver::install(
        &mut edge,
        Direction::EdgeToClient,
        binding,
        lifetime,
        receive,
    )
    .unwrap();
    let mut now = at;
    let mut connected = 0;
    for _ in 0..100 {
        now += STEP;
        pump(&mut client, &mut edge, now, scope, |event| {
            connected += usize::from(matches!(event, Event::Connected));
        });
        if connected == 2 {
            break;
        }
    }
    assert_eq!(connected, 2);

    let bytes: Vec<_> = (0..=u8::MAX).cycle().take(MAX_BYTES).collect();
    let sampled_at = now;
    let expires = now + Duration::from_secs(10);
    let timestamp = u32::try_from(sampled_at.duration_since(at).as_millis() * 90).unwrap();
    sender.enqueue(bytes.clone(), sampled_at, expires).unwrap();
    assert!(matches!(
        sender.enqueue(Vec::new(), sampled_at, expires),
        Err(SendError::Refused(rtp_data::SendRefused::Busy))
    ));
    let mut blocked = false;
    let mut originals = 0;
    let mut next_sequence = first_sequence;
    let mut held = None;
    let mut records = Vec::new();
    let mut queued_second = false;
    for _ in 0..1_000 {
        for _ in 0..4 {
            match sender.poll_send(&mut client, now).unwrap() {
                SendStep::Admitted {
                    end_of_record: false,
                } => (),
                SendStep::Admitted {
                    end_of_record: true,
                } if !queued_second => {
                    sender.enqueue(vec![7], sampled_at, expires).unwrap();
                    queued_second = true;
                }
                SendStep::Admitted {
                    end_of_record: true,
                }
                | SendStep::Idle => break,
                SendStep::Blocked => {
                    blocked = true;
                    break;
                }
                step => panic!("unexpected local send step: {step:?}"),
            }
        }
        originals += pump(&mut client, &mut edge, now, scope, |event| {
            let Event::Rtp { mid, packet, .. } = &event else {
                return;
            };
            if next_sequence == first_sequence {
                assert_eq!(packet.payload.len(), CAP - (12 + 4 + 8 + 16 + 2));
            }
            assert_eq!(packet.header.sequence, next_sequence);
            next_sequence = next_sequence.wrapping_add(1);
            assert_eq!(packet.header.timestamp, timestamp);
            if held.is_none() {
                assert!(!receiver.push_event(stale_scope, now, &event).unwrap());
                let altered = |mid, rid, packet| Event::Rtp { mid, rid, packet };
                let mut repair = packet.clone();
                repair.header.ssrc = instance.repair.unwrap();
                let mut wrong_pt = packet.clone();
                wrong_pt.header.payload_type = 108;
                for wrong in [
                    altered("wrong-mid".into(), None, packet.clone()),
                    altered(mid.clone(), Some("rid".into()), packet.clone()),
                    altered(mid.clone(), None, repair),
                    altered(mid.clone(), None, wrong_pt),
                ] {
                    assert!(!receiver.push_event(scope, now, &wrong).unwrap());
                }
            }
            assert!(receiver.push_event(scope, now, &event).unwrap());
            held = Some(event);
        });
        loop {
            match receiver.poll(now).unwrap() {
                rtp_data::Step::Pending => break,
                rtp_data::Step::Packet(assembly) => {
                    assert!(!assembly.discontinuity);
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
    assert_eq!(
        originals,
        MAX_BYTES.div_ceil(CAP - (12 + 4 + 8 + 16 + 2 + 10)) + 1
    );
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

    sender.enqueue(vec![8], now, now + STEP).unwrap();
    now += STEP;
    assert_eq!(
        sender.poll_send(&mut client, now).unwrap(),
        SendStep::Expired
    );
    assert_eq!(sender.deadline(), None);

    sender.enqueue(vec![9], now, expires).unwrap();
    assert_eq!(
        sender.poll_send(&mut client, now).unwrap(),
        SendStep::Admitted {
            end_of_record: true
        }
    );
    let mut pending = None;
    for _ in 0..30 {
        match client.poll(now) {
            Output::Handoff { id, transmit, .. }
                if matches!(transmit.kind, TransmitKind::Original { .. }) =>
            {
                pending = Some(id);
                break;
            }
            Output::Handoff { id, .. } => {
                assert!(client.resolve_handoff(id, true));
            }
            _ => (),
        }
        now += STEP;
    }
    let pending = pending.expect("queued original offered for socket handoff");
    sender.retire(&mut client).unwrap();
    assert!(!client.handoff_pending(pending));
    assert!(!client.resolve_handoff(pending, true));
    assert!(matches!(
        sender.poll_send(&mut client, now),
        Err(SendError::Retired)
    ));
    receiver.retire(&mut edge).unwrap();
    assert!(!receiver.push_event(scope, now, &held.unwrap()).unwrap());
    assert!(matches!(
        receiver.poll(now).unwrap(),
        rtp_data::Step::Pending
    ));
    assert!(edge.rtp_receive_binding(instance.primary).is_none());
}

fn pair(at: Instant) -> (RtcConnection, RtcConnection, NegotiatedProfiles) {
    let directional = DirectionCapabilities {
        rtp: wire::RtpCapabilities {
            header_extensions: vec![MID_EXTENSION.into()],
            rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            ..Default::default()
        },
        extension_forms: vec![ExtensionForm::Mixed],
        byte_record: Some(ByteRecordCapability {
            clock_rate: 90_000,
            feedback: vec!["ack ccfb".into(), "nack".into()],
            rtx_supported: true,
        }),
    };
    let table = ProfileTable::new(vec![RtpProfile {
        id: 4,
        direction: Direction::ClientToEdge,
        format: PayloadFormat::ByteRecord { clock_rate: 90_000 },
        payload_type: 107,
        rtx_payload_type: Some(108),
        header_extensions: vec![wire::RtpHeaderExtensionParameters {
            id: 32,
            uri: MID_EXTENSION.into(),
        }],
        extension_form: ExtensionForm::Mixed,
        rtcp_mode: wire::RtcpMode::ReducedSize,
        feedback: directional.byte_record.as_ref().unwrap().feedback.clone(),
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
    let (client, _) = client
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
    (client, edge, profiles)
}

fn pump(
    client: &mut RtcConnection,
    edge: &mut RtcConnection,
    now: Instant,
    scope: MediaScope,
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
                    deliver(now, transmit, to);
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
