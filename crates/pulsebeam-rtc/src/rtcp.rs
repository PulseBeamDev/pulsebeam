use std::time::Instant;

use crate::{
    PacketFeedbackKind,
    packet::{PacketError, RtcpCompound},
    transport::PathEpoch,
};

#[cfg(test)]
pub(crate) use pulsebeam_core::rtcp::ccfb::ArrivalOffset;
const MAX_FEEDBACK_STATUSES: usize = 8_192;
const MAX_REPORT_RECEIPTS: usize = 256;
use pulsebeam_core::rtcp::{FeedbackPacket, ReportBlock, TwccPacketStatus};
pub(crate) use pulsebeam_core::rtcp::{ccfb::Status as Rfc8888Status, compound};
#[cfg(test)]
use pulsebeam_core::{packet::RtcpPacket, rtcp::append_cname};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum LifecycleFact {
    SenderReport {
        ssrc: u32,
        ntp_seconds: u32,
        ntp_fraction: u32,
        rtp_timestamp: u32,
    },
    Cname {
        ssrc: u32,
        cname: Box<str>,
    },
    Bye {
        ssrc: u32,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FeedbackBatch {
    pub(crate) received_at: Instant,
    pub(crate) path_epoch: PathEpoch,
    pub(crate) sender_ssrc: u32,
    pub(crate) report: FeedbackReport,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Rfc8888Report {
    pub ssrc: u32,
    pub begin_sequence: u16,
    pub statuses: Box<[Rfc8888Status]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FeedbackReport {
    Twcc {
        media_ssrc: u32,
        base_sequence: u16,
        reference_time: u32,
        feedback_count: u8,
        statuses: Box<[TwccStatus]>,
    },
    Rfc8888 {
        reports: Box<[Rfc8888Report]>,
        report_timestamp: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TwccStatus {
    NotReceived,
    Received { delta_250us: i16 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PacketForm {
    Compound,
    Reduced,
}

pub(crate) struct ParsedRtcp {
    pub(crate) form: PacketForm,
    pub(crate) lifecycle: Vec<LifecycleFact>,
    pub(crate) feedback: Vec<FeedbackBatch>,
    pub(crate) repair: Vec<RepairRequest>,
    pub(crate) keyframes: Vec<KeyframeRequest>,
    pub(crate) receipts: Vec<ReportReceipt>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReportReceipt {
    pub(crate) ssrc: u32,
    pub(crate) highest_sequence: u32,
}

impl From<ReportBlock> for ReportReceipt {
    fn from(block: ReportBlock) -> Self {
        Self {
            ssrc: block.ssrc,
            highest_sequence: block.highest_sequence,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RepairRequest {
    pub(crate) media_ssrc: u32,
    pub(crate) sequence: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct KeyframeRequest {
    pub(crate) received_at: Instant,
    pub(crate) media_ssrc: u32,
    pub(crate) fir: Option<(u32, u8)>,
}

pub(crate) fn parse(
    bytes: &[u8],
    received_at: Instant,
    path_epoch: PathEpoch,
    mode: impl Into<Option<PacketFeedbackKind>>,
) -> Result<ParsedRtcp, PacketError> {
    let mode = mode.into();
    let mut lifecycle = Vec::new();
    let mut feedback = Vec::new();
    let mut repair = Vec::new();
    let mut keyframes = Vec::new();
    let mut receipts = Vec::new();
    let mut status_count = 0usize;
    let mut reporter = None;
    let mut reporter_cname = false;
    for (index, packet) in RtcpCompound::parse(bytes)?.enumerate() {
        let packet = packet?;
        if index == 0 && matches!(packet.packet_type(), 200 | 201) {
            reporter = Some(packet.sender_ssrc()?);
        }
        if let Some(report) = packet.sender_report()? {
            lifecycle.push(LifecycleFact::SenderReport {
                ssrc: report.sender_ssrc(),
                ntp_seconds: report.ntp_seconds(),
                ntp_fraction: report.ntp_fraction(),
                rtp_timestamp: report.rtp_timestamp(),
            });
            receipts.extend(report.reports().map(ReportReceipt::from));
        }
        if let Some(sdes) = packet.sdes()? {
            for chunk in sdes.chunks() {
                for item in chunk.items() {
                    if item.kind() == 1 {
                        let cname = std::str::from_utf8(item.value())
                            .ok()
                            .filter(|value| !value.is_empty())
                            .map(Box::<str>::from)
                            .ok_or(PacketError::InvalidValue)?;
                        reporter_cname |= reporter == Some(chunk.ssrc());
                        lifecycle.push(LifecycleFact::Cname {
                            ssrc: chunk.ssrc(),
                            cname,
                        });
                    }
                }
            }
        }
        if let Some(bye) = packet.bye()? {
            lifecycle.extend(bye.ssrcs().map(|ssrc| LifecycleFact::Bye { ssrc }));
        }
        if let Some(report) = packet.receiver_report()? {
            receipts.extend(report.reports().map(ReportReceipt::from));
        }
        match packet.feedback()? {
            Some(FeedbackPacket::Twcc(twcc)) => {
                if mode == Some(PacketFeedbackKind::TransportWide) {
                    let statuses = twcc
                        .statuses()
                        .map(|status| match status? {
                            TwccPacketStatus::NotReceived { .. } => Ok(TwccStatus::NotReceived),
                            TwccPacketStatus::Received { delta, .. } => Ok(TwccStatus::Received {
                                delta_250us: delta.ticks(),
                            }),
                        })
                        .collect::<Result<Vec<_>, PacketError>>()?;
                    status_count = status_count
                        .checked_add(statuses.len())
                        .ok_or(PacketError::TooManyItems)?;
                    if status_count > MAX_FEEDBACK_STATUSES {
                        return Err(PacketError::TooManyItems);
                    }
                    feedback.push(FeedbackBatch {
                        received_at,
                        path_epoch,
                        sender_ssrc: twcc.sender_ssrc(),
                        report: FeedbackReport::Twcc {
                            media_ssrc: twcc.media_ssrc(),
                            base_sequence: twcc.base_sequence(),
                            reference_time: twcc.reference_time().ticks(),
                            feedback_count: twcc.feedback_count(),
                            statuses: statuses.into(),
                        },
                    });
                }
            }
            Some(FeedbackPacket::Ccfb(report)) => {
                if mode == Some(PacketFeedbackKind::Rfc8888) {
                    status_count = status_count
                        .checked_add(report.status_count)
                        .ok_or(PacketError::TooManyItems)?;
                    if status_count > MAX_FEEDBACK_STATUSES {
                        return Err(PacketError::TooManyItems);
                    }
                    feedback.push(FeedbackBatch {
                        received_at,
                        path_epoch,
                        sender_ssrc: report.sender_ssrc,
                        report: FeedbackReport::Rfc8888 {
                            reports: report
                                .blocks()
                                .map(|block| Rfc8888Report {
                                    ssrc: block.ssrc,
                                    begin_sequence: block.begin_sequence,
                                    statuses: block.statuses().collect(),
                                })
                                .collect(),
                            report_timestamp: report.timestamp,
                        },
                    });
                }
            }
            Some(FeedbackPacket::Nack(nack)) => {
                for sequence in nack.sequences() {
                    if repair.len() >= MAX_FEEDBACK_STATUSES {
                        return Err(PacketError::TooManyItems);
                    }
                    repair.push(RepairRequest {
                        media_ssrc: nack.media_ssrc(),
                        sequence,
                    });
                }
            }
            Some(FeedbackPacket::Pli(pli)) => {
                keyframes.push(KeyframeRequest {
                    received_at,
                    media_ssrc: pli.media_ssrc(),
                    fir: None,
                });
            }
            Some(FeedbackPacket::Fir(fir)) => {
                for entry in fir.entries() {
                    keyframes.push(KeyframeRequest {
                        received_at,
                        media_ssrc: entry.ssrc(),
                        fir: Some((fir.sender_ssrc(), entry.sequence_number())),
                    });
                    if keyframes.len() > 256 {
                        return Err(PacketError::TooManyItems);
                    }
                }
            }
            None => {}
        }
        if receipts.len() > MAX_REPORT_RECEIPTS || keyframes.len() > 256 {
            return Err(PacketError::TooManyItems);
        }
    }
    Ok(ParsedRtcp {
        form: if reporter_cname {
            PacketForm::Compound
        } else {
            PacketForm::Reduced
        },
        lifecycle,
        feedback,
        repair,
        keyframes,
        receipts,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn at() -> Instant {
        Instant::now()
    }

    fn rfc8888(blocks: &[(u32, u16, Vec<u16>)], timestamp: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&9u32.to_be_bytes());
        for (ssrc, begin, metrics) in blocks {
            body.extend_from_slice(&ssrc.to_be_bytes());
            body.extend_from_slice(&begin.to_be_bytes());
            body.extend_from_slice(&(u16::try_from(metrics.len()).unwrap()).to_be_bytes());
            for metric in metrics {
                body.extend_from_slice(&metric.to_be_bytes());
            }
            if !metrics.len().is_multiple_of(2) {
                body.extend_from_slice(&0u16.to_be_bytes());
            }
        }
        body.extend_from_slice(&timestamp.to_be_bytes());
        let words = body
            .len()
            .checked_add(4)
            .and_then(|length| length.checked_div(4))
            .and_then(|words| words.checked_sub(1))
            .and_then(|words| u16::try_from(words).ok())
            .expect("bounded test packet has a valid RTCP length");
        let mut packet = vec![0x8b, 205];
        packet.extend_from_slice(&words.to_be_bytes());
        packet.extend_from_slice(&body);
        packet
    }
    #[test]
    fn validates_sender_and_receiver_reports() {
        let mut sr = vec![0x80, 200, 0, 6];
        sr.extend_from_slice(&[0; 24]);
        let mut rr = vec![0x80, 201, 0, 1];
        rr.extend_from_slice(&[0; 4]);
        let mut bytes = sr;
        bytes.extend_from_slice(&rr);
        let parsed = parse(&bytes, at(), PathEpoch::from_value(0), None).unwrap();
        assert!(matches!(
            parsed.lifecycle.as_slice(),
            [LifecycleFact::SenderReport { .. }]
        ));
        assert!(parsed.receipts.is_empty());
    }
    #[test]
    fn sender_and_receiver_report_blocks_publish_bounded_extension_receipts() {
        let mut block = Vec::new();
        block.extend_from_slice(&7_u32.to_be_bytes());
        block.extend_from_slice(&[0; 4]);
        block.extend_from_slice(&0x1_0002_u32.to_be_bytes());
        block.extend_from_slice(&[0; 12]);
        let mut sr = vec![0x81, 200, 0, 12];
        sr.extend_from_slice(&[0; 24]);
        sr.extend_from_slice(&block);
        let mut rr = vec![0x81, 201, 0, 7];
        rr.extend_from_slice(&[0; 4]);
        rr.extend_from_slice(&block);
        let mut compound = sr;
        compound.extend_from_slice(&rr);
        let parsed = parse(
            &compound,
            at(),
            PathEpoch::from_value(1),
            PacketFeedbackKind::TransportWide,
        )
        .expect("report blocks");
        assert_eq!(
            parsed.receipts,
            vec![
                ReportReceipt {
                    ssrc: 7,
                    highest_sequence: 0x1_0002
                };
                2
            ]
        );
        let mut large_rr = vec![0x9f, 201, 0, 187];
        large_rr.extend_from_slice(&[0; 4]);
        large_rr.extend_from_slice(&block.repeat(31));
        let over_bound = large_rr.repeat(9);
        assert!(matches!(
            parse(
                &over_bound,
                at(),
                PathEpoch::from_value(1),
                PacketFeedbackKind::TransportWide
            ),
            Err(PacketError::TooManyItems)
        ));
    }

    #[test]
    fn rejects_short_typed_feedback() {
        let bytes = [0x81, 205, 0, 1, 0, 0, 0, 0];
        assert!(
            parse(
                &bytes,
                at(),
                PathEpoch::from_value(0),
                PacketFeedbackKind::TransportWide
            )
            .is_err()
        );
    }

    #[test]
    fn rfc8888_preserves_reports_sentinels_and_path_epoch() {
        let bytes = rfc8888(&[(7, u16::MAX, vec![0, 0xe001, 0xbffe])], 11);
        let parsed = parse(
            &bytes,
            at(),
            PathEpoch::from_value(3),
            PacketFeedbackKind::Rfc8888,
        )
        .unwrap();
        assert!(parsed.lifecycle.is_empty());
        assert_eq!(parsed.feedback.len(), 1);
        let batch = &parsed.feedback[0];
        assert_eq!(batch.path_epoch, PathEpoch::from_value(3));
        assert_eq!(batch.sender_ssrc, 9);
        let FeedbackReport::Rfc8888 {
            reports,
            report_timestamp,
        } = &batch.report
        else {
            panic!("RFC 8888 mode publishes RFC 8888 facts");
        };
        assert_eq!(*report_timestamp, 11);
        assert_eq!(reports[0].ssrc, 7);
        assert_eq!(reports[0].begin_sequence, u16::MAX);
        let round_trip = pulsebeam_core::rtcp::ccfb::encode(
            batch.sender_ssrc,
            reports[0].ssrc,
            reports[0].begin_sequence,
            *report_timestamp,
            reports[0].statuses.len(),
            reports[0].statuses.iter().copied().enumerate(),
        )
        .unwrap();
        assert_eq!(round_trip, bytes);
        assert_eq!(
            reports[0].statuses.as_ref(),
            [
                Rfc8888Status::NotReceived,
                Rfc8888Status::Received {
                    ecn: 3,
                    arrival_offset: ArrivalOffset::Ticks(1),
                },
                Rfc8888Status::Received {
                    ecn: 1,
                    arrival_offset: ArrivalOffset::OverRange,
                },
            ]
        );
    }

    #[test]
    fn feedback_mode_filtering_and_input_limit_are_all_or_nothing() {
        let valid = rfc8888(&[(7, 1, vec![0])], 0);
        assert!(
            parse(
                &valid,
                at(),
                PathEpoch::from_value(1),
                PacketFeedbackKind::TransportWide,
            )
            .unwrap()
            .feedback
            .is_empty()
        );

        assert!(
            parse(&valid, at(), PathEpoch::from_value(1), None)
                .expect("feedback without an RTP mode")
                .feedback
                .is_empty()
        );
        let mut malformed = valid;
        malformed.extend(rfc8888(&[(7, 1, vec![0x8000]), (8, 2, vec![1])], 0));
        for mode in [None, Some(PacketFeedbackKind::Rfc8888)] {
            assert!(parse(&malformed, at(), PathEpoch::from_value(1), mode).is_err());
        }
        let oversized = rfc8888(&[(7, 1, vec![0; 8_192]), (8, 1, vec![0])], 0);
        assert!(matches!(
            parse(
                &oversized,
                at(),
                PathEpoch::from_value(1),
                PacketFeedbackKind::Rfc8888,
            ),
            Err(PacketError::TooManyItems)
        ));
    }

    #[test]
    fn rejects_empty_nack_and_fir_and_nonzero_fir_media_ssrc() {
        let nack = [0x81, 205, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(RtcpPacket::parse(&nack).unwrap().nack().is_err());
        let fir = [
            0x84, 206, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0,
        ];
        assert_eq!(
            RtcpPacket::parse(&fir)
                .unwrap()
                .fir()
                .unwrap()
                .unwrap()
                .entries()
                .count(),
            1
        );
        let mut nonzero = fir;
        nonzero[11] = 1;
        assert!(RtcpPacket::parse(&nonzero).unwrap().fir().is_err());
    }

    #[test]
    fn authenticated_nack_expands_bounded_repair_requests() {
        let nack = [0x81, 205, 0, 3, 0, 0, 0, 9, 0, 0, 0, 7, 0, 100, 0, 5];
        let parsed = parse(
            &nack,
            at(),
            PathEpoch::from_value(1),
            PacketFeedbackKind::TransportWide,
        )
        .expect("valid Generic NACK");
        assert_eq!(
            parsed.repair,
            [
                RepairRequest {
                    media_ssrc: 7,
                    sequence: 100,
                },
                RepairRequest {
                    media_ssrc: 7,
                    sequence: 101,
                },
                RepairRequest {
                    media_ssrc: 7,
                    sequence: 103,
                },
            ]
        );
    }

    #[test]
    fn repair_rtcp_keeps_receiver_retries_independent_across_wrap() {
        use crate::receive_stream::ReceiveStream;

        let start = at();
        let source = 7;
        let mut left = ReceiveStream::new(90_000, true);
        let mut right = ReceiveStream::new(90_000, true);
        for receiver in [&mut left, &mut right] {
            assert_eq!(receiver.accept(65_534, 0, start, false), Some(65_534));
        }
        assert_eq!(right.accept(65_535, 3_000, start, false), Some(65_535));
        for receiver in [&mut left, &mut right] {
            assert_eq!(receiver.accept(1, 9_000, start, false), Some(65_537));
        }

        let collect = |receiver: &mut ReceiveStream, now, reporter| {
            let mut requests = Vec::new();
            while let Some(control) = receiver.poll_control(now, reporter, source) {
                requests.extend(
                    parse(&control, now, PathEpoch::from_value(1), None)
                        .unwrap()
                        .repair,
                );
            }
            requests
        };
        let at_ms = |ms| start.checked_add(Duration::from_millis(ms)).unwrap();
        let missing = |sequence| RepairRequest {
            media_ssrc: source,
            sequence,
        };
        assert!(collect(&mut left, at_ms(9), 8).is_empty());
        assert!(collect(&mut right, at_ms(9), 9).is_empty());
        assert_eq!(
            collect(&mut left, at_ms(10), 8),
            [missing(65_535), missing(0)]
        );
        assert_eq!(collect(&mut right, at_ms(10), 9), [missing(0)]);

        assert_eq!(left.accept(65_535, 3_000, at_ms(11), true), Some(65_535));
        assert_eq!(left.accept(0, 6_000, at_ms(12), true), Some(65_536));
        assert_eq!(left.accept(0, 6_000, at_ms(13), false), None);
        assert!(collect(&mut right, at_ms(59), 9).is_empty());
        assert!(collect(&mut left, at_ms(60), 8).is_empty());
        assert_eq!(collect(&mut right, at_ms(60), 9), [missing(0)]);
        assert_eq!((left.received(), right.received()), (4, 3));

        assert_eq!(right.accept(0, 6_000, at_ms(61), true), Some(65_536));
        assert!(collect(&mut right, at_ms(110), 9).is_empty());
        assert_eq!(right.received(), 4);
    }

    #[test]
    fn keyframe_requests_preserve_pli_and_fir_targets_and_bound_compounds() {
        let pli = [0x81, 206, 0, 2, 0, 0, 0, 9, 0, 0, 0, 7];
        let fir = [
            0x84, 206, 0, 6, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 7, 255, 0, 0, 0, 0, 0, 0, 8, 3, 0, 0,
            0,
        ];
        let mut compound = pli.to_vec();
        compound.extend_from_slice(&fir);
        let received_at = at();
        let parsed = parse(&compound, received_at, PathEpoch::from_value(1), None).unwrap();
        assert_eq!(
            parsed.keyframes,
            [
                KeyframeRequest {
                    received_at,
                    media_ssrc: 7,
                    fir: None
                },
                KeyframeRequest {
                    received_at,
                    media_ssrc: 7,
                    fir: Some((9, 255))
                },
                KeyframeRequest {
                    received_at,
                    media_ssrc: 8,
                    fir: Some((9, 3))
                },
            ]
        );
        assert!(parse(&pli.repeat(257), at(), PathEpoch::from_value(1), None).is_err());
        let mut malformed = fir;
        malformed[19] = 1;
        assert!(parse(&malformed, at(), PathEpoch::from_value(1), None).is_err());
    }

    #[test]
    fn reports_feedback_and_pli_fields_are_typed() {
        let mut report = [0u8; 24];
        report[5..8].copy_from_slice(&[0xff, 0xff, 0xff]);
        assert_eq!(ReportBlock::parse(&report).unwrap().cumulative_lost, -1);
        let nack = [
            0x81, 205, 0, 3, 0, 0, 0, 1, 0, 0, 0, 2, 0x12, 0x34, 0xaa, 0x55,
        ];
        let pairs: Vec<_> = RtcpPacket::parse(&nack)
            .unwrap()
            .nack()
            .unwrap()
            .unwrap()
            .pairs()
            .collect();
        assert_eq!(pairs, vec![(0x1234, 0xaa55)]);
        let pli = [0x81, 206, 0, 2, 0, 0, 0, 1, 0, 0, 0, 2];
        assert!(RtcpPacket::parse(&pli).unwrap().pli().unwrap().is_some());
    }

    #[test]
    fn sdes_items_and_bye_reason_padding_are_typed() {
        for size in [1, 2, 3, 4, 255] {
            let cname = vec![b'a'; size];
            for (raw, members) in [
                (vec![0x80, 201, 0, 1, 0, 0, 0, 9], 2),
                (vec![0x81, 206, 0, 2, 0, 0, 0, 9, 0, 0, 0, 7], 3),
            ] {
                let output = compound(raw, 9, &cname).unwrap();
                assert_eq!(&output[..4], &[0x80, 201, 0, 1]);
                assert_eq!(
                    RtcpCompound::parse(&output)
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap()
                        .len(),
                    members
                );
                let parsed = parse(&output, at(), PathEpoch::from_value(0), None).unwrap();
                assert_eq!(
                    parsed.lifecycle,
                    vec![LifecycleFact::Cname {
                        ssrc: 9,
                        cname: String::from_utf8(cname.clone()).unwrap().into()
                    }]
                );
                assert_eq!(parsed.keyframes.len(), usize::from(members == 3));
            }
        }
        let report = vec![0x80, 201, 0, 1, 0, 0, 0, 9];
        for cname in [Vec::new(), vec![b'a'; 256]] {
            let mut unchanged = report.clone();
            assert!(append_cname(&mut unchanged, 9, &cname).is_none());
            assert_eq!(unchanged, report);
        }
        assert!(compound(report, 10, b"wrong-source").is_none());
        let sdes = [0x81, 202, 0, 3, 0, 0, 0, 9, 1, 3, b'a', b'b', b'c', 0, 0, 0];
        let packet = RtcpPacket::parse(&sdes).unwrap();
        let chunk = packet.sdes().unwrap().unwrap().chunks().next().unwrap();
        let item = chunk.items().next().unwrap();
        assert_eq!(item.kind(), 1);
        assert_eq!(item.value(), b"abc");
        let mut malformed = sdes;
        malformed[14] = 1;
        assert!(RtcpPacket::parse(&malformed).unwrap().sdes().is_err());

        let multiple = [
            0x82, 202, 0, 4, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert_eq!(
            RtcpPacket::parse(&multiple)
                .unwrap()
                .sdes()
                .unwrap()
                .unwrap()
                .chunks()
                .count(),
            2
        );

        let bye = [0x81, 203, 0, 2, 0, 0, 0, 9, 3, b'b', b'y', b'e'];
        let parsed = parse(&bye, at(), PathEpoch::from_value(0), None).unwrap();
        assert_eq!(parsed.lifecycle, vec![LifecycleFact::Bye { ssrc: 9 }]);
        let mut malformed = bye;
        malformed[8] = 4;
        assert!(parse(&malformed, at(), PathEpoch::from_value(0), None).is_err());
    }
}
