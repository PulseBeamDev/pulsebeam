//! Exhaustive over the domain enumerated in `bounded_fact_transition`. Inputs
//! begin after SDP recognition, transport checks (ICE/DTLS/BUNDLE tag), and
//! section-local validation (including RTCP mux). Distinct ordered MIDs, one
//! primary codec per RTP section, and default codec capabilities are premises.
//! The public acceptance tests exercise that preceding boundary with real SDP.

#![allow(clippy::unwrap_used, reason = "proof assertions and bounded fixtures")]

use super::*;
use crate::{CodecInfo, CodecProfile, UnknownExtensionPolicy};

const SEND: u8 = 1;
const RECEIVE: u8 = 2;
const TWCC: u8 = 1;
const CCFB: u8 = 2;
const BOTH: u8 = 3;
const DIRECTIONS: [Direction; 4] = [
    Direction::Inactive,
    Direction::SendOnly,
    Direction::ReceiveOnly,
    Direction::Bidirectional,
];
const MID_NAMES: [&str; 2] = ["first", "second"];
const OPAQUE_URI: &str = "urn:test:opaque";

#[derive(Clone, Copy, Debug)]
enum Shape {
    Application,
    Disabled,
    Rtp {
        direction: u8,
        modes: u8,
        twcc: Option<u8>,
        repair: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    Distinct,
    PrimaryPtAlias,
    MidIdMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MediaKind {
    Audio,
    Video,
}

impl MediaKind {
    const fn rtc(self) -> crate::MediaKind {
        match self {
            Self::Audio => crate::MediaKind::Audio,
            Self::Video => crate::MediaKind::Video,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Section {
    kind: MediaKind,
    shape: Shape,
}

impl Section {
    fn domain(kind: MediaKind) -> Vec<Self> {
        let mut result = vec![
            Self {
                kind,
                shape: Shape::Application,
            },
            Self {
                kind,
                shape: Shape::Disabled,
            },
        ];
        for direction in 0..=BOTH {
            for modes in 0..=BOTH {
                for twcc in [None, Some(0), Some(SEND), Some(RECEIVE), Some(BOTH)] {
                    if direction != 0 && twcc.is_some_and(|mask| mask & !direction != 0) {
                        continue;
                    }
                    for &repair in if kind == MediaKind::Video {
                        &[false, true][..]
                    } else {
                        &[false][..]
                    } {
                        result.push(Self {
                            kind,
                            shape: Shape::Rtp {
                                direction,
                                modes,
                                twcc,
                                repair,
                            },
                        });
                    }
                }
            }
        }
        result
    }

    fn public_shape(self) -> (SectionKind, Direction, bool) {
        let rtp_kind = match self.kind {
            MediaKind::Audio => SectionKind::Audio,
            MediaKind::Video => SectionKind::Video,
        };
        match self.shape {
            Shape::Application => (SectionKind::Application, Direction::Bidirectional, false),
            Shape::Disabled => (rtp_kind, Direction::Inactive, true),
            Shape::Rtp { direction, .. } => (rtp_kind, direction_for_mask(direction), false),
        }
    }

    fn rtp_mask(self) -> u8 {
        match self.shape {
            Shape::Rtp { direction, .. } => direction,
            Shape::Application | Shape::Disabled => 0,
        }
    }

    fn codec(self, layout: Layout) -> Option<CodecInfo> {
        let Shape::Rtp { modes, repair, .. } = self.shape else {
            return None;
        };
        let (profile, pt, clock_rate, channels) = match self.kind {
            MediaKind::Audio => (CodecProfile::Opus, 111, 48_000, Some(2)),
            MediaKind::Video => (
                CodecProfile::H264 {
                    profile_level_id: Some(0x42e01f),
                    packetization_mode: 1,
                    level_asymmetry_allowed: true,
                },
                102,
                90_000,
                None,
            ),
        };
        Some(CodecInfo {
            payload_type: if matches!(layout, Layout::PrimaryPtAlias) {
                111
            } else {
                pt
            },
            profile,
            clock_rate,
            channels,
            retransmission_payload_type: repair.then_some(121),
            nack: repair,
            twcc: modes & TWCC != 0,
            rfc8888: modes & CCFB != 0,
            pli: false,
            fir: false,
        })
    }

    fn mid_id(slot: usize, layout: Layout) -> u8 {
        if slot == 1 && matches!(layout, Layout::MidIdMismatch) {
            2
        } else {
            1
        }
    }

    fn section_build(self, slot: usize, layout: Layout) -> SectionBuild {
        let (kind, direction, disabled) = self.public_shape();
        let codec = self.codec(layout);
        let extension = |id, uri: &str, direction| HeaderExtensionFacts {
            id,
            uri: uri.to_owned(),
            direction,
            attributes: None,
            forward: false,
        };
        let mut extensions = Vec::new();
        let mut twcc_capable = false;
        if let Shape::Rtp { twcc, modes, .. } = self.shape {
            let inherited = if self.rtp_mask() == 0 {
                Direction::Bidirectional
            } else {
                direction
            };
            extensions.push(extension(Self::mid_id(slot, layout), MID_URI, inherited));
            if let Some(mask) = twcc {
                twcc_capable = modes & TWCC != 0;
                extensions.push(extension(3, TWCC_URIS[0], direction_for_mask(mask)));
            }
            if self.kind == MediaKind::Video {
                extensions.push(extension(4, DEPENDENCY_URIS[0], inherited));
            }
            extensions.push(extension(5, OPAQUE_URI, inherited));
        }
        SectionBuild {
            facts: NegotiatedMediaSection {
                media_index: u32::try_from(slot).unwrap(),
                mid: (*MID_NAMES.get(slot).unwrap()).to_owned(),
                kind,
                direction,
                disabled,
                codecs: codec.into_iter().collect(),
                extensions: extensions.into_boxed_slice(),
                allow_mixed_extensions: false,
                rids: Box::default(),
                inbound_rids: Box::default(),
                ssrcs: Box::default(),
                ssrc_groups: Box::default(),
                rtcp_reduced_size: false,
                sctp: matches!(self.shape, Shape::Application).then_some(SctpFacts {
                    port: 5000,
                    max_message_size: None,
                    unlimited_message_size: false,
                }),
            },
            accepted_payloads: codec
                .into_iter()
                .flat_map(|codec| {
                    std::iter::once(codec.payload_type).chain(codec.retransmission_payload_type)
                })
                .collect(),
            explicit_capabilities: false,
            twcc: twcc_capable,
            rfc8888: codec.is_none_or(|codec| codec.rfc8888),
        }
    }
}

fn direction_for_mask(mask: u8) -> Direction {
    *DIRECTIONS.get(usize::from(mask)).unwrap()
}

// Meet in the feedback-capability bitset for each flow, independently of the
// lowerer's section lists, candidate priority, and extension rewriting code.
fn expected_feedback(bundle: [Section; 2], direction: u8) -> (bool, Option<PacketFeedbackKind>) {
    let mut seen = false;
    let mut supported = BOTH;
    for section in bundle {
        if let Shape::Rtp {
            direction: mask,
            modes,
            twcc,
            ..
        } = section.shape
            && mask & direction != 0
        {
            seen = true;
            supported &= if twcc.unwrap_or(0) & direction == 0 {
                modes & CCFB
            } else {
                modes
            };
        }
    }
    (
        seen,
        match (seen, supported) {
            (true, TWCC | BOTH) => Some(PacketFeedbackKind::TransportWide),
            (true, CCFB) => Some(PacketFeedbackKind::Rfc8888),
            _ => None,
        },
    )
}

fn expected_error(
    bundle: [Section; 2],
    layout: Layout,
    feedback: (bool, Option<PacketFeedbackKind>),
) -> Option<AcceptError> {
    let has_rtp_codec = |section: Section| matches!(section.shape, Shape::Rtp { .. });
    if matches!(layout, Layout::PrimaryPtAlias) && bundle.into_iter().all(has_rtp_codec)
        || matches!(layout, Layout::MidIdMismatch)
            && bundle.into_iter().all(|section| section.rtp_mask() != 0)
    {
        return Some(AcceptError::CapabilityConflict);
    }
    let (has_senders, outbound) = feedback;
    let has_active_rtp = bundle.into_iter().any(|section| section.rtp_mask() != 0);
    let application_only = bundle
        .into_iter()
        .all(|section| matches!(section.shape, Shape::Application));
    ((has_senders && outbound.is_none()) || (!has_active_rtp && !application_only))
        .then_some(AcceptError::MissingPacketFeedback)
}

fn check_bundle(bundle: [Section; 2], layout: Layout, policy: UnknownExtensionPolicy) {
    let outgoing = expected_feedback(bundle, SEND);
    let (_, incoming) = expected_feedback(bundle, RECEIVE);
    let input = bundle
        .into_iter()
        .enumerate()
        .map(|(slot, section)| section.section_build(slot, layout))
        .collect();
    let result = lower_initial_media(
        input,
        &ConnectionConfig {
            unknown_extension_policy: policy,
            ..ConnectionConfig::default()
        },
    );
    let expected_error = expected_error(bundle, layout, outgoing);
    assert_eq!(
        result.as_ref().err().map(|error| error.0),
        expected_error,
        "{bundle:?}, {layout:?}, {policy:?}"
    );
    let Ok(initial) = result else { return };
    let session = &initial.session;
    assert_eq!(
        (session.feedback, initial.inbound_feedback),
        (outgoing.1, incoming)
    );
    assert_eq!(session.offered_media.len(), 2);
    assert_eq!(initial.sections.len(), 2);
    let mut senders = session.senders.iter();
    let mut receivers = session.inbound_media.iter();
    let mut identities = 1;
    for (slot, (((section, mid), offered), lowered)) in bundle
        .into_iter()
        .zip(MID_NAMES)
        .zip(&*session.offered_media)
        .zip(&initial.sections)
        .enumerate()
    {
        let index = u32::try_from(slot).unwrap();
        assert_eq!((offered.media_index, offered.mid.as_ref()), (index, mid));
        let facts = &lowered.facts;
        assert_eq!((facts.media_index, facts.mid.as_str()), (index, mid));
        assert_eq!(
            (facts.kind, facts.direction, facts.disabled),
            section.public_shape()
        );
        assert_eq!(
            (offered.kind, offered.direction, offered.disabled),
            section.public_shape()
        );
        let codec = section.codec(layout);
        assert!(facts.codecs.iter().copied().eq(codec));
        assert!(
            lowered.accepted_payloads.iter().copied().eq(codec
                .into_iter()
                .flat_map(|codec| std::iter::once(codec.payload_type)
                    .chain(codec.retransmission_payload_type)))
        );
        assert_eq!(
            lowered.facts.sctp.is_some(),
            matches!(section.shape, Shape::Application)
        );

        let mut mappings = Vec::new();
        if let Shape::Rtp {
            direction, twcc, ..
        } = section.shape
        {
            let inherited = if direction == 0 { BOTH } else { direction };
            mappings.push((Section::mid_id(slot, layout), MID_URI, inherited, false));
            let selected = [(outgoing.1, SEND), (incoming, RECEIVE)]
                .into_iter()
                .filter(|(mode, _)| *mode == Some(PacketFeedbackKind::TransportWide))
                .map(|(_, bit)| bit)
                .fold(0, |a, b| a | b);
            let twcc_mask = selected & direction & twcc.unwrap_or(0);
            if twcc_mask != 0 {
                mappings.push((3, TWCC_URIS[0], twcc_mask, false));
            }
            if section.kind == MediaKind::Video {
                mappings.push((4, DEPENDENCY_URIS[0], inherited, true));
            }
            if policy == UnknownExtensionPolicy::Opaque {
                mappings.push((5, OPAQUE_URI, inherited, true));
            }
        }
        assert!(
            lowered
                .facts
                .extensions
                .iter()
                .map(|ext| (ext.id, ext.uri.as_str(), ext.direction, ext.forward))
                .eq(mappings.iter().map(|&(id, uri, mask, forwards)| (
                    id,
                    uri,
                    direction_for_mask(mask),
                    forwards
                )))
        );
        if section.rtp_mask() & SEND != 0 {
            let sender = senders.next().unwrap();
            assert_eq!(
                (sender.receiver_index, sender.mid.as_ref(), sender.kind),
                (index, mid, section.kind.rtc())
            );
            assert_eq!(Some(sender.codec), codec);
            assert_eq!(sender.id, SenderId::new(identities).unwrap());
            identities = identities.checked_add(1).unwrap();
            assert!(
                sender
                    .extensions
                    .iter()
                    .map(|ext| (ext.id, ext.uri.as_ref()))
                    .eq(mappings
                        .iter()
                        .filter_map(|&(id, uri, mask, _)| (mask & SEND != 0).then_some((id, uri))))
            );
            assert!(!sender.signals_playout_delay);
        }
        if section.rtp_mask() & RECEIVE != 0 {
            let inbound = receivers.next().unwrap();
            assert_eq!(
                (inbound.sender_index, inbound.mid.as_ref(), inbound.kind),
                (index, mid, section.kind.rtc())
            );
            assert!(inbound.codecs.iter().copied().eq(codec));
            assert_eq!(
                inbound.receives_dependency_descriptor,
                section.kind == MediaKind::Video
            );
            assert!(inbound.rids.is_empty() && inbound.primary_ssrcs.is_empty());
        }
    }
    assert!(senders.next().is_none() && receivers.next().is_none());
}

#[test]
fn bounded_fact_transition() {
    let audio = Section::domain(MediaKind::Audio);
    let video = Section::domain(MediaKind::Video);
    let mut checked = 0_u32;
    for (first, second) in [(&audio, &video), (&video, &audio)] {
        for &left in first {
            // The validated BUNDLE tag cannot be a disabled section.
            if matches!(left.shape, Shape::Disabled) {
                continue;
            }
            for &right in second {
                for layout in [
                    Layout::Distinct,
                    Layout::PrimaryPtAlias,
                    Layout::MidIdMismatch,
                ] {
                    for policy in [UnknownExtensionPolicy::Drop, UnknownExtensionPolicy::Opaque] {
                        check_bundle([left, right], layout, policy);
                        checked = checked.checked_add(1).unwrap();
                    }
                }
            }
        }
    }
    assert_eq!(checked, 101_784);
}
