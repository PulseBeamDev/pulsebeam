//! Bounded initial-offer properties at the public acceptance boundary. The pinned
//! str0m SDP parser supplies syntax recognition, not a proof of SDP conformance.
//! No peer applies the answer here.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "proof assertions")]

use std::{
    fmt::Write,
    time::{Instant, UNIX_EPOCH},
};

use MediaDirection::{Bidirectional, Inactive, ReceiveOnly, SendOnly};
use PacketFeedbackKind::{Rfc8888, TransportWide};
use pulsebeam_rtc::{
    AcceptError, AcceptedConnection, CodecInfo, CodecProfile, ConnectionConfig, ConnectionEntropy,
    LocalCandidate, MediaDirection, MediaKind, MediaSectionKind, PacketFeedbackKind, RtcConnection,
    SdpOffer,
};

const MID: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
const TWCC: &str = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";
const DD: &str =
    "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension";
const UNKNOWN: &str = "urn:example:unnegotiated";
const REMOTE_UFRAG: &str = "peer";
const REMOTE_PASSWORD: &str = "AbCdEfGhIjKlMnOpQrStUvWxY";
const REMOTE_FINGERPRINT: &str = "sha-256 01:02:03:04:05:06:07:08:09:0A:0B:0C:0D:0E:0F:10:11:12:13:14:15:16:17:18:19:1A:1B:1C:1D:1E:1F:20";

fn accept(offer: &str, at: Instant, seed: u8) -> Result<AcceptedConnection, AcceptError> {
    RtcConnection::accept(
        ConnectionConfig {
            local_candidates: vec![LocalCandidate::Udp(([192, 0, 2, 1], 5000).into())],
            ..ConnectionConfig::default()
        },
        SdpOffer::new(offer),
        at,
        UNIX_EPOCH,
        ConnectionEntropy::new([seed; 32]),
    )
}

#[derive(Clone, Copy)]
enum Track {
    Audio,
    Video,
    RejectedVideo,
}

#[derive(Clone, Copy)]
struct Section {
    mid: &'static str,
    track: Track,
    local_direction: MediaDirection,
}

impl Section {
    fn offer_direction(self) -> &'static str {
        match self.local_direction {
            ReceiveOnly => "sendonly",
            SendOnly => "recvonly",
            Bidirectional => "sendrecv",
            Inactive => "inactive",
        }
    }

    fn answer_direction(self) -> &'static str {
        match self.local_direction {
            ReceiveOnly => "a=recvonly",
            SendOnly => "a=sendonly",
            Bidirectional => "a=sendrecv",
            Inactive => "a=inactive",
        }
    }

    fn disabled(self) -> bool {
        matches!(self.track, Track::RejectedVideo)
    }

    fn kind(self) -> (MediaSectionKind, MediaKind) {
        match self.track {
            Track::Audio => (MediaSectionKind::Audio, MediaKind::Audio),
            Track::Video | Track::RejectedVideo => (MediaSectionKind::Video, MediaKind::Video),
        }
    }

    fn payloads(self) -> (u8, Option<u8>) {
        match self.track {
            Track::Audio => (111, None),
            Track::Video | Track::RejectedVideo => (102, Some(121)),
        }
    }

    fn check_codec(self, codec: &CodecInfo) {
        assert_eq!(
            (codec.payload_type, codec.retransmission_payload_type),
            self.payloads()
        );
        let (profile, clock_rate, channels) = match self.track {
            Track::Audio => (CodecProfile::Opus, 48_000, Some(2)),
            Track::Video | Track::RejectedVideo => (
                CodecProfile::H264 {
                    profile_level_id: Some(0x42e01f),
                    packetization_mode: 1,
                    level_asymmetry_allowed: true,
                },
                90_000,
                None,
            ),
        };
        assert_eq!(
            (codec.profile, codec.clock_rate, codec.channels),
            (profile, clock_rate, channels)
        );
    }
}

fn offer(sections: &[Section], feedback: PacketFeedbackKind, newline: &str) -> String {
    let mids = sections
        .iter()
        .map(|section| section.mid)
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = format!(
        "v=0\no=- 1 1 IN IP4 0.0.0.0\ns=-\nt=0 0\na=group:BUNDLE {mids}\n\
         a=ice-ufrag:{REMOTE_UFRAG}\na=ice-pwd:{REMOTE_PASSWORD}\n\
         a=fingerprint:{REMOTE_FINGERPRINT}\na=setup:actpass\n"
    );
    for section in sections {
        let (pt, _) = section.payloads();
        let media = match section.track {
            Track::Audio => "audio 9 UDP/TLS/RTP/SAVPF 111",
            Track::Video => "video 9 UDP/TLS/RTP/SAVPF 102 121",
            Track::RejectedVideo => "video 0 UDP/TLS/RTP/SAVPF 102 121",
        };
        writeln!(
            text,
            "m={media}\nc=IN IP4 0.0.0.0\na=mid:{}\na={}",
            section.mid,
            section.offer_direction()
        )
        .unwrap();
        match section.track {
            Track::Audio => text.push_str("a=rtpmap:111 opus/48000/2\n"),
            Track::Video | Track::RejectedVideo => text.push_str(concat!(
                "a=rtpmap:102 H264/90000\n",
                "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\n",
                "a=rtpmap:121 rtx/90000\n",
                "a=fmtp:121 apt=102\n",
            )),
        }
        if section.disabled() {
            continue;
        }
        writeln!(text, "a=rtcp-mux\na=extmap:1 {MID}\na=extmap:5 {UNKNOWN}").unwrap();
        if matches!(section.track, Track::Video) {
            writeln!(
                text,
                "a=extmap:4 {DD}\na=rtcp-fb:102 nack\na=rtcp-fb:102 nack pli"
            )
            .unwrap();
        }
        match feedback {
            TransportWide => {
                writeln!(text, "a=extmap:3 {TWCC}\na=rtcp-fb:{pt} transport-cc").unwrap();
            }
            Rfc8888 => text.push_str("a=rtcp-fb:* ack ccfb\n"),
        }
    }
    text.replace('\n', newline)
}

fn exactly_one<'a>(text: &'a str, prefix: &str) -> &'a str {
    let mut matches = text.lines().filter_map(|line| line.strip_prefix(prefix));
    let value = matches.next().expect(prefix);
    assert!(matches.next().is_none(), "duplicate {prefix}");
    value
}

fn answer_parts(text: &str) -> (&str, Vec<&str>) {
    let mut parts = text.split("\r\nm=");
    (parts.next().unwrap(), parts.collect())
}

fn check_acceptance(
    accepted: &AcceptedConnection,
    sections: &[Section],
    feedback: PacketFeedbackKind,
) {
    let session = &accepted.session;
    let (header, media) = answer_parts(accepted.answer.as_str());
    assert_eq!(
        header.lines().filter(|line| *line == "a=ice-lite").count(),
        1
    );
    assert!(
        media
            .iter()
            .all(|text| !text.lines().any(|line| line == "a=ice-lite"))
    );
    assert!(
        exactly_one(header, "a=group:BUNDLE ")
            .split_whitespace()
            .eq(sections.iter().map(|section| section.mid))
    );
    assert_eq!(media.len(), sections.len());
    assert_eq!(session.offered_media.len(), sections.len());

    let local_ice = |text| {
        (
            exactly_one(text, "a=ice-ufrag:"),
            exactly_one(text, "a=ice-pwd:"),
        )
    };
    let tag = media.first().expect("BUNDLE tag section");
    let (ufrag, password) = local_ice(tag);
    assert_ne!(ufrag, REMOTE_UFRAG);
    assert_ne!(password, REMOTE_PASSWORD);
    assert!((4..=256).contains(&ufrag.len()) && (22..=256).contains(&password.len()));
    let fingerprint = exactly_one(tag, "a=fingerprint:");
    assert_ne!(fingerprint, REMOTE_FINGERPRINT);
    let hex = fingerprint.strip_prefix("sha-256 ").unwrap();
    assert_eq!(hex.split(':').count(), 32);
    assert!(
        hex.split(':')
            .all(|octet| octet.len() == 2 && u8::from_str_radix(octet, 16).is_ok())
    );

    let mut inbound = session.inbound_media.iter();
    let mut outbound = session.senders.iter();
    for (index, ((section, row), wire)) in sections
        .iter()
        .zip(session.offered_media.iter())
        .zip(media)
        .enumerate()
    {
        let index = u32::try_from(index).unwrap();
        let (kind, media_kind) = section.kind();
        let direction = section.local_direction;
        let disabled = section.disabled();
        let (pt, repair) = section.payloads();
        assert_eq!(
            (
                row.media_index,
                row.mid.as_ref(),
                row.kind,
                row.direction,
                row.disabled
            ),
            (index, section.mid, kind, direction, disabled)
        );
        assert_eq!(exactly_one(wire, "a=mid:"), section.mid);
        assert_eq!(exactly_one(wire, "a=setup:"), "passive");
        assert_eq!(local_ice(wire), (ufrag, password));
        assert_eq!(exactly_one(wire, "a=fingerprint:"), fingerprint);
        assert!(wire.lines().any(|line| line == section.answer_direction()));
        let m_line = wire.lines().next().unwrap().split_whitespace();
        assert_eq!(
            m_line.clone().nth(1),
            Some(if disabled { "0" } else { "9" })
        );
        let expected_pts = std::iter::once(pt).chain(repair);
        assert!(
            m_line
                .skip(3)
                .map(|pt| pt.parse::<u8>().unwrap())
                .eq(expected_pts)
        );
        if repair.is_some() {
            assert_eq!(exactly_one(wire, "a=rtpmap:121 "), "rtx/90000");
            assert_eq!(exactly_one(wire, "a=fmtp:121 "), "apt=102");
        }
        assert_eq!(
            wire.lines().filter(|line| *line == "a=rtcp-mux").count(),
            usize::from(!disabled)
        );
        assert!(!wire.contains(UNKNOWN));
        if !disabled && direction != Inactive {
            assert!(wire.contains(&format!("a=extmap:1 {MID}")));
            assert_eq!(wire.contains(TWCC), feedback == TransportWide);
            assert_eq!(wire.contains(" transport-cc"), feedback == TransportWide);
            assert_eq!(wire.contains(" ack ccfb"), feedback == Rfc8888);
        }
        if matches!(direction, ReceiveOnly | Bidirectional) {
            let receiver = inbound.next().unwrap();
            assert_eq!(session.inbound_for_sender_index(index), Some(receiver));
            assert_eq!(
                (receiver.sender_index, receiver.mid.as_ref(), receiver.kind),
                (index, section.mid, media_kind)
            );
            assert_eq!(receiver.codecs.len(), 1);
            section.check_codec(receiver.codecs.first().unwrap());
            assert_eq!(
                receiver.receives_dependency_descriptor,
                matches!(section.track, Track::Video)
            );
        } else {
            assert!(session.inbound_for_sender_index(index).is_none());
        }
        if matches!(direction, SendOnly | Bidirectional) {
            let sender = outbound.next().unwrap();
            assert_eq!(
                (sender.receiver_index, sender.mid.as_ref(), sender.kind),
                (index, section.mid, media_kind)
            );
            section.check_codec(&sender.codec);
            let mut expected_extensions = vec![(1, MID)];
            if feedback == TransportWide {
                expected_extensions.push((3, TWCC));
            }
            if matches!(section.track, Track::Video) {
                expected_extensions.push((4, DD));
            }
            assert!(
                sender
                    .extensions
                    .iter()
                    .map(|ext| (ext.id, ext.uri.as_ref()))
                    .eq(expected_extensions)
            );
        }
    }
    assert!(inbound.next().is_none() && outbound.next().is_none());
    assert_eq!(
        session.feedback,
        (!session.senders.is_empty()).then_some(feedback)
    );
}

const REJECTED: Section = Section {
    mid: "gone",
    track: Track::RejectedVideo,
    local_direction: Inactive,
};
const AUDIO: Section = Section {
    mid: "mic",
    track: Track::Audio,
    local_direction: ReceiveOnly,
};
const VIDEO: Section = Section {
    mid: "camera",
    track: Track::Video,
    local_direction: SendOnly,
};

#[test]
fn structured_offers_project_coherent_public_sessions_and_answers() {
    let at = Instant::now();
    for audio in [ReceiveOnly, SendOnly, Bidirectional, Inactive] {
        for video in [ReceiveOnly, SendOnly, Bidirectional] {
            for feedback in [TransportWide, Rfc8888] {
                let a = Section {
                    local_direction: audio,
                    ..AUDIO
                };
                let v = Section {
                    local_direction: video,
                    ..VIDEO
                };
                for (sections, newline) in [([a, REJECTED, v], "\n"), ([v, REJECTED, a], "\r\n")] {
                    let text = offer(&sections, feedback, newline);
                    let accepted = accept(&text, at, 9).expect("structured offer must be accepted");
                    check_acceptance(&accepted, &sections, feedback);
                }
            }
        }
    }
}

#[test]
fn acceptance_uses_fresh_identity_and_does_not_reuse_previous_media_facts() {
    let at = Instant::now();
    let sections = [AUDIO, VIDEO];
    let text = offer(&sections, TransportWide, "\n");
    let first = accept(&text, at, 1).unwrap();
    let repeat = accept(&text, at, 2).unwrap();
    assert_eq!(first.session, repeat.session);
    let (_, first_sections) = answer_parts(first.answer.as_str());
    let (_, repeat_sections) = answer_parts(repeat.answer.as_str());
    for prefix in ["a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:"] {
        assert_ne!(
            exactly_one(first_sections.first().unwrap(), prefix),
            exactly_one(repeat_sections.first().unwrap(), prefix),
        );
    }
    let changed_sections = [Section {
        mid: "deck",
        local_direction: ReceiveOnly,
        ..VIDEO
    }];
    let changed = accept(&offer(&changed_sections, Rfc8888, "\r\n"), at, 3).unwrap();
    check_acceptance(&changed, &changed_sections, Rfc8888);
    check_acceptance(&first, &sections, TransportWide);
}

#[test]
fn bounded_invalid_offers_cannot_produce_an_accepted_connection() {
    let at = Instant::now();
    for text in ["", "not SDP", "v=0\r\n", "v=0\no=- 1 1 IN IP4"] {
        assert_eq!(accept(text, at, 4).err(), Some(AcceptError::InvalidOffer));
    }

    let valid = offer(&[AUDIO, VIDEO], TransportWide, "\n");
    for (description, old, replacement, expected) in [
        (
            "missing BUNDLE",
            "a=group:BUNDLE mic camera\n",
            "",
            AcceptError::InvalidOffer,
        ),
        (
            "wrong BUNDLE order",
            "a=group:BUNDLE mic camera",
            "a=group:BUNDLE camera mic",
            AcceptError::InvalidOffer,
        ),
        ("missing MID", "a=mid:mic\n", "", AcceptError::InvalidOffer),
        (
            "missing direction",
            "a=recvonly\n",
            "",
            AcceptError::InvalidOffer,
        ),
        (
            "missing RTCP mux",
            "a=rtcp-mux\n",
            "",
            AcceptError::InvalidOffer,
        ),
        (
            "remote ICE-lite",
            "a=setup:actpass\n",
            "a=setup:actpass\na=ice-lite\n",
            AcceptError::UnsupportedSessionProfile,
        ),
        (
            "short ICE ufrag",
            "a=ice-ufrag:peer",
            "a=ice-ufrag:x",
            AcceptError::InvalidOffer,
        ),
        (
            "wrong fingerprint length",
            REMOTE_FINGERPRINT,
            "sha-256 00",
            AcceptError::InvalidOffer,
        ),
        (
            "missing MID extension",
            "a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\n",
            "",
            AcceptError::CapabilityConflict,
        ),
        (
            "duplicate extension ID",
            "a=extmap:5 urn:example:unnegotiated",
            "a=extmap:1 urn:example:unnegotiated",
            AcceptError::CapabilityConflict,
        ),
        (
            "inconsistent RTX apt",
            "a=fmtp:121 apt=102",
            "a=fmtp:121 apt=102;apt=111",
            AcceptError::CapabilityConflict,
        ),
        (
            "no outbound packet feedback",
            "a=rtcp-fb:102 transport-cc\n",
            "",
            AcceptError::MissingPacketFeedback,
        ),
    ] {
        assert!(
            valid.contains(old),
            "missing mutation target: {description}"
        );
        let text = valid.replacen(old, replacement, 1);
        assert_eq!(accept(&text, at, 4).err(), Some(expected), "{description}");
    }
    check_acceptance(
        &accept(&valid, at, 4).unwrap(),
        &[AUDIO, VIDEO],
        TransportWide,
    );
}
