use super::{audio_egress, *};
use crate::{BoundedRtp, RtpClockAnchor, SenderReportTime, TransmitKind, TransmitTarget};

#[test]
fn sender_report_correspondence_preserves_wire_facts() {
    let start = Instant::now();
    let mut egress = audio_egress(start);
    let reporter = egress.senders[&1].ssrc;
    let clock = RtpClockAnchor {
        timestamp: u64::from(u32::MAX) - 11_999,
        canonical_offset: 5,
    };
    let time = SenderReportTime {
        opus_rtp: 11_995,
        video_rtp: 42,
        ntp_seconds: 0x83aa_7e91,
        ntp_fraction: 0xc000_0000,
    };
    assert!(canonical_report(&egress.senders[&1], time).is_none());
    for (sequence, payload_len) in [(1, 123), (2, 654), (3, 80), (4, 91)] {
        // A clockless primary (for example, Native control) has no SR to send.
        // The second commit supplies the clock; rejected or queued writes cannot replace it.
        let accepted = sequence <= 2;
        let packet_clock = if accepted {
            clock
        } else {
            RtpClockAnchor {
                timestamp: clock.timestamp,
                canonical_offset: 99,
            }
        };
        egress
            .admit_with_policy(
                start,
                "audio",
                None,
                RtpWrite {
                    sequence,
                    timestamp: wire_u32(packet_clock.timestamp),
                    marker: false,
                    payload: vec![7; payload_len].into(),
                    extensions: vec![],
                },
                BoundedRtp {
                    max_wire_bytes: usize::MAX,
                    max_primary_wire_bytes: None,
                    clock: (sequence != 1).then_some(packet_clock),
                    replace_queued: false,
                    scope: None,
                },
                MediaLayout::STANDARD,
            )
            .unwrap();
        if sequence == 4 {
            break; // Still queued when the report is generated.
        }
        // Model the protected-output boundary; exercise the real owner commit/refusal.
        let packet = std::mem::take(&mut egress.original_workspace);
        let sequence_on_wire = wire_u16(sequence);
        egress.pending = Some(PendingTransmit::Original {
            sender: 1,
            sequence: sequence_on_wire,
            timestamp: wire_u32(packet_clock.timestamp),
            twcc: None,
            packet,
        });
        if accepted {
            let wire_len = 64 + payload_len;
            egress.commit(
                start,
                &PreparedTransmit {
                    target: TransmitTarget::Udp {
                        local: "192.0.2.1:5000".parse().unwrap(),
                        remote: "192.0.2.2:5000".parse().unwrap(),
                        ecn: None,
                    },
                    classification: TransmitKind::Original { ssrc: reporter },
                    bytes: Vec::new(),
                    kind: DatagramKind::Rtp,
                    wire_len,
                    path_epoch: Some(PathEpoch::from_value(1)),
                    rtp: Some(PreparedRtpIdentity {
                        ssrc: reporter,
                        sequence: sequence_on_wire,
                        index: sequence,
                        twcc_sequence: None,
                        service: RtpService::Original,
                    }),
                },
                wire_len as u64,
            );
            if sequence == 1 {
                assert!(egress.rtcp_senders.is_empty());
                egress.set_sender_active(1, false, start);
                egress.set_sender_active(1, true, start);
                assert!(egress.rtcp_senders.is_empty());
            } else {
                assert!(egress.rtcp_senders.contains(&1));
            }
        } else {
            egress.reject_protected(start, true);
        }
    }

    let (timestamp, packet) = canonical_report(&egress.senders[&1], time).unwrap();
    assert_eq!(timestamp, (1_u64 << 32) + 12_000);
    let id = reporter.to_be_bytes();
    let mut expected = vec![0x80, 200, 0, 6];
    expected.extend_from_slice(&id);
    expected.extend_from_slice(&[
        0x83, 0xaa, 0x7e, 0x91, 0xc0, 0, 0, 0, // NTP
        0, 0, 0x2e, 0xe0, // RTP time after wrap
        0, 0, 0, 2, 0, 0, 3, 9, // Two committed primaries, 777 payload octets
        0x81, 202, 0, 5, // SDES, one chunk
    ]);
    expected.extend_from_slice(&id);
    expected.extend_from_slice(b"\x01\x0btest-egress\0\0\0");
    assert_eq!(packet, expected);

    let arrival = start + Duration::from_secs(2);
    let mut ingress = crate::ingress::IngressOwner::new(
        Box::new([crate::negotiation::IngressMediaFacts {
            kind: MediaKind::Audio,
            rtcp_cname: Some("test-egress".into()),
            rtcp_reduced_size: false,
            mid: "audio".into(),
            payloads: Box::new([crate::RtpReceiveCodec {
                feedback: crate::RtpReceiveFeedback {
                    congestion: false,
                    nack: false,
                    pli: false,
                    fir: false,
                },
                payload_type: 111,
                clock_rate: 48_000,
                channels: Some(2),
                profile: Some(crate::CodecProfile::Opus),
            }]),
            ssrcs: Box::new([reporter]),
            repairs: Box::new([]),
            ssrc_repairs: Box::new([]),
            rids: Box::new([]),
            extensions: Box::new([]),
            allow_mixed_extensions: false,
        }]),
        4_096,
        crate::ConnectionLimits::DEFAULT_MAX_RECEIVE_RUNTIME_BYTES,
        99,
        [b'r'; 32],
        crate::receive_feedback::ReceiveFeedback::new(None, start),
    )
    .unwrap();
    let receive = |ingress: &mut crate::ingress::IngressOwner, bytes| {
        ingress.accept_rtcp(arrival, bytes, PathEpoch::from_value(1), None, |control| {
            egress.filter_rtcp(control);
        });
    };
    let mut truncated = packet.clone();
    truncated.extend_from_slice(&[0x83, 205, 0, 0]);
    receive(&mut ingress, truncated);
    assert!(ingress.poll_event().is_none());
    receive(&mut ingress, packet);
    assert!(
        matches!(ingress.poll_event(), Some(Event::SenderReport(report))
        if report.ssrc == reporter && report.arrival == arrival
            && report.ntp_seconds == 0x83aa_7e91 && report.ntp_fraction == 0xc000_0000
            && report.rtp_timestamp == 12_000)
    );
    assert!(ingress.poll_event().is_none());
}
