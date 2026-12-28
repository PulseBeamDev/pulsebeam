#![allow(
    dead_code,
    reason = "immutable protocol facts are consumed by subsequent plans"
)]
#![allow(
    clippy::disallowed_types,
    reason = "the public immutable session contract uses Arc-backed values"
)]

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
    time::Instant,
};

use p256::ecdsa::{DerSignature, SigningKey, signature::Signer};
use sha2::{Digest, Sha256};
use str0m::sdp::{MediaAttribute, MediaType, Proto, Sdp, SessionAttribute, Setup};

use crate::id::SenderId;
use crate::{
    AcceptError, ConnectionConfig, ConnectionLimits, InboundMediaInfo, LocalCandidate,
    PacketFeedbackKind, SdpAnswer, SdpOffer, SenderInfo, SessionInfo, connection::EntropyConsumer,
};
use crate::{MediaDirection as Direction, MediaSectionKind as SectionKind, OfferedMediaSection};

const MAX_SDP_BYTES: usize = 1024 * 1024;
const MAX_MEDIA_SECTIONS: usize = 256;
const MAX_SECTION_ATTRIBUTES: usize = 1024;
const MAX_PAYLOAD_TYPES: usize = 256;
const MAX_EXTENSIONS: usize = 256;
const MAX_RIDS: usize = 256;
const MAX_RID_TOKEN_BYTES: usize = 32;
const MAX_SSRC_ATTRIBUTES: usize = 1024;
const MAX_SSRC_GROUPS: usize = 256;
const MAX_CANDIDATES: usize = 512;
const MAX_SESSION_ATTRIBUTES: usize = 2048;

pub(crate) const TWCC_URIS: [&str; 2] = [
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
    "http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
];
pub(crate) use pulsebeam_core::dd::URIS as DEPENDENCY_URIS;
pub(crate) const PLAYOUT_DELAY_URI: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";
const MID_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";

pub(crate) struct NegotiationResult {
    pub(crate) answer: SdpAnswer,
    pub(crate) session: SessionInfo,
    pub(crate) rtp_templates: Vec<crate::RtpTemplate>,
    pub(crate) audio_template: Option<(Box<str>, Option<u32>)>,
    pub(crate) facts: NegotiatedSessionFacts,
}

#[allow(
    dead_code,
    reason = "immutable protocol facts are consumed by subsequent plans"
)]
pub(crate) struct NegotiatedSessionFacts {
    pub(crate) local_ice: IceCredentials,
    pub(crate) local_candidates: Box<[is::Candidate]>,
    pub(crate) remote_ice: IceCredentials,
    pub(crate) remote_candidates: Box<[String]>,
    pub(crate) local_fingerprint: Fingerprint,
    pub(crate) remote_fingerprint: Fingerprint,
    pub(crate) local_dtls_role: DtlsRole,
    pub(crate) dtls_identity: str0m::crypto::dtls::DtlsCert,
    protocol_randomness: [u8; 32],
    media: Box<[NegotiatedMediaSection]>,
    feedback: Option<PacketFeedbackKind>,
    inbound_feedback: Option<PacketFeedbackKind>,
    limits: ConnectionLimits,
    accepted_at: Instant,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct IngressMediaFacts {
    pub(crate) kind: crate::MediaKind,
    pub(crate) rtcp_cname: Option<String>,
    pub(crate) rtcp_reduced_size: bool,
    pub(crate) mid: Box<str>,
    pub(crate) payloads: Box<[crate::RtpReceiveCodec]>,
    pub(crate) repairs: Box<[(u8, u8)]>,
    pub(crate) ssrc_repairs: Box<[(u32, u32)]>,
    pub(crate) ssrcs: Box<[u32]>,
    pub(crate) rids: Box<[Box<str>]>,
    pub(crate) extensions: Box<[crate::RtpReceiveExtension]>,
    pub(crate) allow_mixed_extensions: bool,
}

impl IngressMediaFacts {
    pub(crate) fn payload(&self, pt: u8) -> Option<&crate::RtpReceiveCodec> {
        self.payloads.iter().find(|codec| codec.payload_type == pt)
    }

    pub(crate) fn declared_repair_ssrc(&self, ssrc: u32) -> Option<u32> {
        self.ssrc_repairs
            .iter()
            .find_map(|&(repair, primary)| (primary == ssrc).then_some(repair))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EgressSenderFacts {
    pub(crate) id: SenderId,
    pub(crate) profile: crate::CodecProfile,
    pub(crate) rtcp: Option<crate::RtcpParameters>,
    pub(crate) mid: Box<str>,
    pub(crate) payload_type: u8,
    pub(crate) retransmission_payload_type: Option<u8>,
    pub(crate) nack: bool,
    pub(crate) pli: bool,
    pub(crate) fir: bool,
    pub(crate) clock_rate: u32,
    pub(crate) mid_extension_id: Option<u8>,
    pub(crate) twcc_extension_id: Option<u8>,

    pub(crate) allow_mixed_extensions: bool,
    pub(crate) forwarded_extensions: Box<[(u8, Box<str>)]>,
}

#[derive(Clone, Copy)]
pub(crate) struct SctpSessionFacts {
    pub(crate) port: u16,
    pub(crate) max_message_size: Option<usize>,
    pub(crate) unlimited_message_size: bool,
}

impl NegotiatedSessionFacts {
    pub(crate) const fn feedback(&self) -> Option<PacketFeedbackKind> {
        self.feedback
    }

    // validate_bundle requires the first section to be the accepted BUNDLE tag.
    // rtcp-rsize there applies to the transport (RFC 8859 §5.10, RFC 9143 §7.1.3).
    pub(crate) fn bundle_reduced_size(&self) -> bool {
        self.media.first().is_some_and(|tag| tag.rtcp_reduced_size)
    }

    pub(crate) const fn inbound_feedback(&self) -> Option<PacketFeedbackKind> {
        self.inbound_feedback
    }

    pub(crate) fn sctp(&self) -> Option<SctpSessionFacts> {
        self.media.iter().find_map(|section| {
            section.sctp.as_ref().map(|sctp| SctpSessionFacts {
                port: sctp.port,
                max_message_size: sctp.max_message_size,
                unlimited_message_size: sctp.unlimited_message_size,
            })
        })
    }

    pub(crate) fn ingress_media(&self) -> Box<[IngressMediaFacts]> {
        self.media
            .iter()
            .filter(|section| section.direction.allows_receive())
            .filter_map(|section| {
                let kind = match section.kind {
                    SectionKind::Audio => crate::MediaKind::Audio,
                    SectionKind::Video => crate::MediaKind::Video,
                    SectionKind::Application => return None,
                };
                Some(IngressMediaFacts {
                    kind,
                    rtcp_cname: None,
                    rtcp_reduced_size: section.rtcp_reduced_size,
                    mid: section.mid.clone().into_boxed_str(),
                    payloads: section
                        .codecs
                        .iter()
                        .filter_map(|codec| {
                            if matches!(
                                codec.profile,
                                crate::CodecProfile::Control | crate::CodecProfile::Opaque
                            ) {
                                return None;
                            }
                            Some(crate::RtpReceiveCodec {
                                feedback: crate::RtpReceiveFeedback {
                                    congestion: self
                                        .inbound_feedback
                                        .is_some_and(|mode| codec.supports_feedback(mode)),
                                    nack: codec.nack,
                                    pli: codec.pli,
                                    fir: codec.fir,
                                },
                                payload_type: codec.payload_type,
                                clock_rate: codec.clock_rate,
                                channels: codec.channels.map(u16::from),
                                profile: Some(codec.profile),
                            })
                        })
                        .collect(),
                    repairs: section
                        .codecs
                        .iter()
                        .filter_map(|codec| {
                            codec
                                .retransmission_payload_type
                                .map(|repair| (repair, codec.payload_type))
                        })
                        .collect(),
                    ssrc_repairs: section
                        .ssrc_groups
                        .iter()
                        .filter(|group| group.semantics.eq_ignore_ascii_case("FID"))
                        .filter_map(|group| Some((*group.members.get(1)?, *group.members.first()?)))
                        .collect(),
                    ssrcs: section.ssrcs.clone(),
                    rids: section
                        .inbound_rids
                        .iter()
                        .map(|rid| Box::from(rid.id.as_str()))
                        .collect(),
                    extensions: section
                        .extensions
                        .iter()
                        .filter(|extension| extension.direction.allows_receive())
                        .map(|extension| crate::RtpReceiveExtension {
                            id: extension.id,
                            uri: extension.uri.clone().into_boxed_str(),
                            attributes: extension.attributes.as_deref().map(Box::from),
                        })
                        .collect(),
                    allow_mixed_extensions: section.allow_mixed_extensions,
                })
            })
            .collect()
    }

    pub(crate) fn egress_senders(&self) -> Box<[EgressSenderFacts]> {
        let cname: String = self.local_cname().into_iter().map(char::from).collect();
        let mut next_id = 1_u64;
        self.media
            .iter()
            .filter(|section| {
                section.kind != SectionKind::Application && section.direction.allows_send()
            })
            .filter_map(|section| {
                let codec = section.codecs.first()?;
                let id = SenderId::new(next_id)?;
                next_id = next_id.checked_add(1).unwrap_or(next_id);
                let extension_id = |uri: &str| {
                    section
                        .extensions
                        .iter()
                        .find(|extension| extension.direction.allows_send() && extension.uri == uri)
                        .map(|extension| extension.id)
                };
                Some(EgressSenderFacts {
                    id,
                    rtcp: Some(crate::RtcpParameters {
                        cname: cname.clone(),
                        reduced_size: section.rtcp_reduced_size,
                    }),
                    profile: codec.profile,
                    mid: section.mid.clone().into_boxed_str(),
                    payload_type: codec.payload_type,
                    retransmission_payload_type: codec.retransmission_payload_type,
                    nack: codec.nack,
                    pli: codec.pli,
                    fir: codec.fir,
                    clock_rate: codec.clock_rate,
                    mid_extension_id: extension_id(MID_URI),
                    twcc_extension_id: TWCC_URIS.iter().find_map(|uri| extension_id(uri)),

                    allow_mixed_extensions: section.allow_mixed_extensions,
                    forwarded_extensions: section
                        .extensions
                        .iter()
                        .filter(|extension| extension.direction.allows_send() && extension.forward)
                        .map(|extension| (extension.id, extension.uri.clone().into_boxed_str()))
                        .collect(),
                })
            })
            .collect()
    }

    pub(crate) fn inbound_payload_types(&self) -> Box<[u8]> {
        self.media
            .iter()
            .filter(|section| section.direction.allows_receive())
            .flat_map(|section| &section.codecs)
            .flat_map(|codec| {
                std::iter::once(codec.payload_type).chain(codec.retransmission_payload_type)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn outbound_payload_types(&self) -> Box<[u8]> {
        self.egress_senders()
            .iter()
            .flat_map(|sender| {
                std::iter::once(sender.payload_type).chain(sender.retransmission_payload_type)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn local_cname(&self) -> [u8; 32] {
        local_cname(&self.protocol_randomness)
    }

    pub(crate) const fn protocol_randomness(&self) -> &[u8; 32] {
        &self.protocol_randomness
    }
}

pub(crate) struct IceCredentials {
    pub(crate) ufrag: String,
    pub(crate) password: String,
}

pub(crate) struct Fingerprint {
    pub(crate) algorithm: &'static str,
    pub(crate) value: Box<[u8]>,
}

pub(crate) use pulsebeam_transport::dtls_srtp::DtlsRole;

impl Direction {
    const fn allows_send(self) -> bool {
        matches!(self, Self::SendOnly | Self::Bidirectional)
    }

    const fn allows_receive(self) -> bool {
        matches!(self, Self::ReceiveOnly | Self::Bidirectional)
    }

    const fn is_subset_of(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Inactive, _)
                | (Self::SendOnly, Self::SendOnly | Self::Bidirectional)
                | (Self::ReceiveOnly, Self::ReceiveOnly | Self::Bidirectional)
                | (Self::Bidirectional, Self::Bidirectional)
        )
    }
}

const fn inherited_extension_direction(media: Direction) -> Direction {
    if matches!(media, Direction::Inactive) {
        Direction::Bidirectional
    } else {
        media
    }
}

struct HeaderExtensionFacts {
    id: u8,
    uri: String,
    direction: Direction,
    attributes: Option<String>,
    forward: bool,
}

struct SsrcGroupFacts {
    semantics: String,
    members: Box<[u32]>,
}

struct SctpFacts {
    port: u16,
    max_message_size: Option<usize>,
    unlimited_message_size: bool,
}

struct NegotiatedMediaSection {
    media_index: u32,
    mid: String,
    kind: SectionKind,
    direction: Direction,
    disabled: bool,
    codecs: Box<[crate::CodecInfo]>,
    extensions: Box<[HeaderExtensionFacts]>,
    allow_mixed_extensions: bool,
    inbound_rids: Box<[InboundRid]>,
    ssrcs: Box<[u32]>,
    ssrc_groups: Box<[SsrcGroupFacts]>,
    rtcp_reduced_size: bool,
    sctp: Option<SctpFacts>,
}

struct SectionBuild {
    facts: NegotiatedMediaSection,
    ranks: Vec<Vec<RidOffer>>,
    accepted_payloads: Vec<u8>,
    single_codec: bool,
}

impl crate::CodecInfo {
    fn supports_feedback(&self, mode: PacketFeedbackKind) -> bool {
        match mode {
            PacketFeedbackKind::TransportWide => self.twcc,
            PacketFeedbackKind::Rfc8888 => self.rfc8888,
        }
    }
}

impl SectionBuild {
    fn supports_feedback(&self, mode: PacketFeedbackKind, outbound: bool) -> bool {
        let supports = |codec: &crate::CodecInfo| codec.supports_feedback(mode);
        if self.single_codec && outbound {
            self.facts.codecs.iter().any(supports)
        } else {
            self.facts.codecs.iter().all(supports)
        }
    }

    fn commit_codec(
        &mut self,
        outbound: Option<PacketFeedbackKind>,
    ) -> Result<(), NegotiationError> {
        if !self.single_codec || self.facts.codecs.is_empty() {
            return Ok(());
        }
        let selected = self
            .facts
            .codecs
            .iter()
            .copied()
            .find(|codec| {
                !self.facts.direction.allows_send()
                    || outbound.is_none_or(|mode| codec.supports_feedback(mode))
            })
            .ok_or(NegotiationError(AcceptError::MissingPacketFeedback))?;
        self.accepted_payloads.retain(|pt| {
            *pt == selected.payload_type || Some(*pt) == selected.retransmission_payload_type
        });
        self.facts.codecs = Box::new([selected]);
        Ok(())
    }

    fn commit_rids(&mut self) -> Result<(), NegotiationError> {
        let primary = match self.facts.codecs.as_ref() {
            [codec] if self.single_codec && self.facts.direction.allows_receive() => {
                Some(codec.payload_type)
            }
            _ => None,
        };
        self.facts.inbound_rids = select_rids(std::mem::take(&mut self.ranks), primary)?;
        Ok(())
    }

    fn uses_feedback(
        &self,
        feedback: [Option<PacketFeedbackKind>; 2],
        mode: PacketFeedbackKind,
    ) -> bool {
        let [outbound, inbound] = feedback;
        self.facts.direction.allows_send() && outbound == Some(mode)
            || self.facts.direction.allows_receive() && inbound == Some(mode)
    }

    fn answer_ccfb(&self, feedback: [Option<PacketFeedbackKind>; 2]) -> bool {
        self.uses_feedback(feedback, PacketFeedbackKind::Rfc8888)
    }

    fn answer_payload_feedback(
        &self,
        codec: &crate::CodecInfo,
        feedback: [Option<PacketFeedbackKind>; 2],
    ) -> impl Iterator<Item = &'static str> {
        let twcc = (self.facts.direction == Direction::Inactive
            && self.facts.kind == SectionKind::Audio
            && self
                .facts
                .extensions
                .iter()
                .any(|ext| TWCC_URIS.contains(&ext.uri.as_str())))
            || self.uses_feedback(feedback, PacketFeedbackKind::TransportWide);
        [
            (codec.nack, "nack"),
            (codec.pli, "nack pli"),
            (codec.fir, "ccm fir"),
            (codec.twcc && twcc, "transport-cc"),
        ]
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
    }

    fn append_rtp_templates(
        &self,
        raw: &[String],
        config: &ConnectionConfig,
        feedback: [Option<PacketFeedbackKind>; 2],
        templates: &mut Vec<crate::RtpTemplate>,
    ) -> Result<(), NegotiationError> {
        let facts = &self.facts;
        let Some(capabilities) = config.rtp_capabilities.as_ref() else {
            return Ok(());
        };
        if facts.disabled || facts.kind == SectionKind::Application {
            return Ok(());
        }
        let directions = match facts.direction {
            Direction::SendOnly => &[Direction::SendOnly][..],
            Direction::ReceiveOnly => &[Direction::ReceiveOnly],
            Direction::Bidirectional => &[Direction::SendOnly, Direction::ReceiveOnly],
            Direction::Inactive if inactive_audio_template(self, config) => {
                &[Direction::SendOnly, Direction::ReceiveOnly]
            }
            Direction::Inactive => return Ok(()),
        };
        for codec in &facts.codecs {
            let name = match codec.profile {
                crate::CodecProfile::Opus => "opus",
                crate::CodecProfile::H264 { .. } => "h264",
                crate::CodecProfile::Av1 { .. } => "av1",
                crate::CodecProfile::Vp8 => "vp8",
                crate::CodecProfile::Vp9 { .. } => "vp9",
                _ => return Err(NegotiationError::unsupported()),
            };
            let payload_feedback = self
                .answer_payload_feedback(codec, feedback)
                .chain(self.answer_ccfb(feedback).then_some("ack ccfb"))
                .map(str::to_owned)
                .collect();
            let codec = crate::RtpCodec {
                payload_type: codec.payload_type,
                repair_payload_type: codec.retransmission_payload_type,
                parameters: crate::RtpCodecParameters {
                    name: Some(name.to_owned()),
                    clock_rate: codec.clock_rate,
                    channels: codec.channels.map(u16::from),
                    fmtp: negotiated_fmtp(raw, codec.payload_type, name, capabilities)?,
                    feedback: payload_feedback,
                },
            };
            for &direction in directions {
                let extensions = facts
                    .extensions
                    .iter()
                    .filter(|ext| match direction {
                        Direction::SendOnly => ext.direction.allows_send(),
                        Direction::ReceiveOnly => ext.direction.allows_receive(),
                        _ => false,
                    })
                    .map(|ext| crate::RtpExtensionMapping {
                        id: ext.id,
                        uri: ext.uri.clone(),
                    })
                    .collect();
                templates.push(crate::RtpTemplate {
                    direction,
                    codec: codec.clone(),
                    extensions,
                    allow_mixed_extensions: facts.allow_mixed_extensions,
                    reduced_size_rtcp: facts.rtcp_reduced_size,
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct NegotiationError(AcceptError);

impl NegotiationError {
    const fn invalid() -> Self {
        Self(AcceptError::InvalidOffer)
    }
    const fn unsupported() -> Self {
        Self(AcceptError::UnsupportedSessionProfile)
    }
    const fn conflict() -> Self {
        Self(AcceptError::CapabilityConflict)
    }
    const fn limit() -> Self {
        Self(AcceptError::SessionLimitExceeded)
    }
}

impl From<NegotiationError> for AcceptError {
    fn from(value: NegotiationError) -> Self {
        value.0
    }
}

type CodecFilter = dyn Fn(crate::CodecInfo, BTreeMap<String, String>) -> bool + Send + Sync;

/// A bounded SDP parse shared by preflight, capability selection and negotiation.
pub struct ValidatedOffer {
    offer: SdpOffer,
    parsed: Sdp,
    raw: RawSdp,
    media: Box<[OfferedMediaSection]>,
    codec_filter: Option<Box<CodecFilter>>,
}

impl ValidatedOffer {
    pub fn parse(offer: SdpOffer) -> Result<Self, AcceptError> {
        Self::parse_inner(offer).map_err(Into::into)
    }

    pub fn as_str(&self) -> &str {
        self.offer.as_str()
    }

    pub fn media(&self) -> &[OfferedMediaSection] {
        &self.media
    }

    /// Offered parameters for a payload, scoped to its original media section.
    pub fn codec_fmtp(
        &self,
        media_index: u32,
        payload: u8,
    ) -> Result<BTreeMap<String, String>, AcceptError> {
        let index = usize::try_from(media_index).map_err(|_| AcceptError::InvalidOffer)?;
        let raw = self
            .raw
            .sections
            .get(index)
            .ok_or(AcceptError::InvalidOffer)?;
        codec_fmtp(raw, payload).map_err(Into::into)
    }

    /// The sole payload of an inactive Web audio template, if offered.
    /// Normal codec, feedback and binding validation still applies.
    pub fn audio_template_fmtp(&self) -> Option<BTreeMap<String, String>> {
        let template = self.media.iter().find(|section| {
            section.kind == SectionKind::Audio
                && section.direction == Direction::Inactive
                && !section.disabled
        })?;
        let line = self
            .parsed
            .media_lines
            .get(usize::try_from(template.media_index).ok()?)?;
        let [pt] = line.pts.as_slice() else {
            return None;
        };
        self.codec_fmtp(template.media_index, **pt).ok()
    }

    /// Select one primary per RTP section, in offer order, for a fixed-format
    /// publication. Incoming RTX also requires a signaled FID pair.
    pub fn with_single_codec(
        mut self,
        accept: impl Fn(crate::CodecInfo, BTreeMap<String, String>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.codec_filter = Some(Box::new(accept));
        self
    }

    fn parse_inner(offer: SdpOffer) -> Result<Self, NegotiationError> {
        let (parsed, raw) = parse_offer(&offer)?;
        let mids = validate_bundle(&parsed, &raw)?;
        let media = parsed
            .media_lines
            .iter()
            .zip(&raw.sections)
            .zip(mids)
            .enumerate()
            .map(|(index, ((line, section), mid))| {
                let disabled = is_rejected_port(section)
                    && !section.iter().any(|value| value == "a=bundle-only");
                let kind = match line.typ {
                    MediaType::Audio => SectionKind::Audio,
                    MediaType::Video => SectionKind::Video,
                    MediaType::Application => SectionKind::Application,
                    MediaType::Unknown(_) => return Err(NegotiationError::unsupported()),
                };
                if kind != SectionKind::Application
                    && !disabled
                    && line
                        .pts
                        .iter()
                        .any(|pt| !crate::packet::mux_payload_type(**pt))
                {
                    return Err(NegotiationError::invalid());
                }
                let direction = if disabled {
                    Direction::Inactive
                } else if kind == SectionKind::Application {
                    Direction::Bidirectional
                } else {
                    match line.direction() {
                        str0m::media::Direction::SendOnly => Direction::ReceiveOnly,
                        str0m::media::Direction::RecvOnly => Direction::SendOnly,
                        str0m::media::Direction::SendRecv => Direction::Bidirectional,
                        str0m::media::Direction::Inactive => Direction::Inactive,
                    }
                };
                Ok(OfferedMediaSection {
                    media_index: u32::try_from(index).map_err(|_| NegotiationError::limit())?,
                    mid: Arc::from(mid),
                    kind,
                    direction,
                    disabled,
                })
            })
            .collect::<Result<_, NegotiationError>>()?;
        Ok(Self {
            offer,
            parsed,
            raw,
            media,
            codec_filter: None,
        })
    }
}

impl std::fmt::Debug for ValidatedOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedOffer")
            .field("offer", &self.offer)
            .finish_non_exhaustive()
    }
}

fn raw_direction(lines: &[String]) -> Result<Option<&str>, NegotiationError> {
    let mut directions = lines.iter().map(String::as_str).filter(|value| {
        matches!(
            *value,
            "a=sendonly" | "a=recvonly" | "a=sendrecv" | "a=inactive"
        )
    });
    let direction = directions.next();
    if directions.next().is_some() {
        return Err(NegotiationError::invalid());
    }
    Ok(direction)
}

pub(crate) fn negotiate(
    config: &ConnectionConfig,
    offer: &ValidatedOffer,
    at: Instant,
    entropy: &mut EntropyConsumer,
) -> Result<NegotiationResult, AcceptError> {
    negotiate_validated(config, offer, at, entropy).map_err(Into::into)
}

fn parse_offer(offer: &SdpOffer) -> Result<(Sdp, RawSdp), NegotiationError> {
    if offer.as_str().len() > MAX_SDP_BYTES {
        return Err(NegotiationError::limit());
    }
    let raw = RawSdp::parse(offer.as_str())?;
    if raw.sections.len() > MAX_MEDIA_SECTIONS {
        return Err(NegotiationError::limit());
    }
    // str0m requires one direction attribute on every RTP m-line. Expand
    // session-level inheritance for that parser without changing the wire offer.
    let inherited = raw_direction(&raw.session)?;
    let mut supplements = Vec::new();
    for (index, section) in raw.sections.iter().enumerate() {
        let rtp = mline_field(section, 2) == Some("UDP/TLS/RTP/SAVPF");
        if rtp && raw_direction(section)?.is_none() {
            let direction = if is_rejected_port(section)
                && !section.iter().any(|line| line == "a=bundle-only")
            {
                "a=inactive"
            } else {
                inherited.ok_or_else(NegotiationError::invalid)?
            };
            supplements.push((index, direction));
        }
    }
    let parsed = if supplements.is_empty() {
        Sdp::parse(offer.as_str())
    } else {
        let mut expanded = String::with_capacity(offer.as_str().len());
        let mut additions = supplements.into_iter().peekable();
        for line in &raw.session {
            expanded.push_str(line);
            expanded.push_str("\r\n");
        }
        for (index, section) in raw.sections.iter().enumerate() {
            for line in section {
                expanded.push_str(line);
                expanded.push_str("\r\n");
            }
            if let Some((_, direction)) = additions.next_if(|(section, _)| *section == index) {
                expanded.push_str(direction);
                expanded.push_str("\r\n");
            }
        }
        Sdp::parse(&expanded)
    }
    .map_err(|_| NegotiationError::invalid())?;
    if raw.sections.is_empty() || raw.sections.len() != parsed.media_lines.len() {
        return Err(NegotiationError::invalid());
    }
    if parsed.session.attrs.len() > MAX_SESSION_ATTRIBUTES {
        return Err(NegotiationError::limit());
    }
    if parsed
        .media_lines
        .iter()
        .any(|line| line.attrs.len() > MAX_SECTION_ATTRIBUTES || line.pts.len() > MAX_PAYLOAD_TYPES)
    {
        return Err(NegotiationError::limit());
    }

    Ok((parsed, raw))
}

pub(crate) fn matches_single_video_rfc8888_offer(
    offer: &ValidatedOffer,
    capabilities: &crate::RtpCapabilities,
) -> bool {
    let mut media = offer
        .parsed
        .media_lines
        .iter()
        .zip(&offer.raw.sections)
        .zip(offer.media())
        .filter(|(_, section)| !section.disabled && section.kind != SectionKind::Application);
    let Some(((line, raw), offered)) = media.next() else {
        return false;
    };
    if media.next().is_some() || offered.kind != SectionKind::Video {
        return false;
    }
    let Ok(section) = parse_section(
        line,
        raw,
        offered,
        true,
        Some(capabilities),
        offer.codec_filter.as_deref(),
    ) else {
        return false;
    };
    let facts = &section.facts;
    let [codec] = facts.codecs.as_ref() else {
        return false;
    };
    matches!(
        facts.direction,
        Direction::ReceiveOnly | Direction::SendOnly
    ) && !raw.iter().any(|line| line.starts_with("a=rid:"))
        && codec.rfc8888
        && codec.nack
        && codec.pli
        && codec.retransmission_payload_type.is_some()
        && !(codec_feedback(raw, codec.payload_type, "transport-cc")
            && facts.extensions.iter().any(|extension| {
                TWCC_URIS.contains(&extension.uri.as_str())
                    && if facts.direction.allows_send() {
                        extension.direction.allows_send()
                    } else {
                        extension.direction.allows_receive()
                    }
            }))
}

#[cfg(test)]
fn negotiate_inner(
    config: &ConnectionConfig,
    offer: &SdpOffer,
    at: Instant,
    entropy: &mut EntropyConsumer,
) -> Result<NegotiationResult, NegotiationError> {
    let offer = ValidatedOffer::parse_inner(offer.clone())?;
    negotiate_validated(config, &offer, at, entropy)
}

fn negotiate_validated(
    config: &ConnectionConfig,
    offer: &ValidatedOffer,
    at: Instant,
    entropy: &mut EntropyConsumer,
) -> Result<NegotiationResult, NegotiationError> {
    let ValidatedOffer {
        parsed, raw, media, ..
    } = offer;
    if parsed.session.ice_lite() || raw.session.iter().any(|line| line == "a=ice-lite") {
        return Err(NegotiationError::unsupported());
    }
    validate_transport(parsed)?;
    let remote_ice = remote_ice(parsed)?;
    let remote_fingerprint = remote_fingerprint(parsed)?;
    let setup = parsed.setup().ok_or_else(NegotiationError::invalid)?;
    let (answer_setup, local_dtls_role) = match setup {
        Setup::Passive => (Setup::Active, DtlsRole::Active),
        Setup::ActPass | Setup::Active => (Setup::Passive, DtlsRole::Passive),
    };
    let allow_mixed = parsed.session.attrs.iter().any(|attribute| {
        matches!(attribute, SessionAttribute::AllowMixedExts)
            || matches!(attribute, SessionAttribute::Unused(value) if value == "extmap-allow-mixed")
    });

    let mut builds = Vec::with_capacity(raw.sections.len());
    for ((line, section), offered) in parsed
        .media_lines
        .iter()
        .zip(&raw.sections)
        .zip(media.iter())
    {
        builds.push(parse_section(
            line,
            section,
            offered,
            allow_mixed,
            config.rtp_capabilities.as_ref(),
            offer.codec_filter.as_deref(),
        )?);
    }
    let InitialMedia {
        sections: builds,
        session,
        inbound_feedback,
    } = lower_initial_media(builds, config)?;
    let feedback = session.feedback;
    let (dtls_identity, local_fingerprint) = dtls_identity(entropy)?;
    let local_ice = local_ice(config.local_ice_credentials.as_ref(), entropy);
    let protocol_randomness = entropy.take::<32>(b"protocol randomness");
    let local_candidates = local_candidates(config)?;
    let remote_candidates = remote_candidates(offer.as_str())?;

    let cname: String = local_cname(&protocol_randomness)
        .into_iter()
        .map(char::from)
        .collect();
    let answer_sections = builds
        .iter()
        .zip(&raw.sections)
        .enumerate()
        .map(|(index, (section, raw))| {
            let mut answer = format_answer_section(
                raw,
                section,
                &local_ice,
                &local_fingerprint,
                &local_candidates,
                answer_setup,
                index == 0,
                [feedback, inbound_feedback],
            );
            if section.facts.sctp.is_some() {
                answer.push_str(&format!(
                    "a=max-message-size:{}\r\n",
                    crate::sctp::receive_message_bytes(config.limits)
                ));
            }
            if let Some(sender) = session
                .senders
                .iter()
                .find(|sender| sender.receiver_index == section.facts.media_index)
            {
                let (ssrc, rtx_ssrc, _) =
                    crate::egress::sender_rtp_identity(&protocol_randomness, sender.id);
                // Declare the primary before any RTX-only probe: an RTX SSRC
                // cannot identify its primary through MID and apt alone.
                answer.push_str(&format!("a=ssrc:{ssrc} cname:{cname}\r\n"));
                if sender.codec.retransmission_payload_type.is_some() {
                    answer.push_str(&format!(
                        "a=ssrc-group:FID {ssrc} {rtx_ssrc}\r\na=ssrc:{rtx_ssrc} cname:{cname}\r\n"
                    ));
                }
            }
            answer
        })
        .collect::<Vec<_>>();
    let answer_text = format_answer(media, &answer_sections, allow_mixed);
    let answer = Sdp::parse(&answer_text)
        .map_err(|_| NegotiationError(AcceptError::CryptographicFailure))?;
    answer
        .assert_consistency()
        .map_err(|_| NegotiationError(AcceptError::CryptographicFailure))?;

    let mut rtp_templates = Vec::new();
    let mut audio_template = None;
    for (section, raw) in builds.iter().zip(&raw.sections) {
        if inactive_audio_template(section, config) {
            if audio_template.is_some() {
                return Err(NegotiationError::conflict());
            }
            audio_template = Some((
                section.facts.mid.as_str().into(),
                section.facts.ssrcs.first().copied(),
            ));
        }
        section.append_rtp_templates(
            raw,
            config,
            [feedback, inbound_feedback],
            &mut rtp_templates,
        )?;
    }
    Ok(NegotiationResult {
        answer: SdpAnswer::new(answer_text),
        session,
        rtp_templates,
        audio_template,
        facts: NegotiatedSessionFacts {
            local_ice,
            local_candidates: local_candidates.into_boxed_slice(),
            remote_ice,
            remote_candidates: remote_candidates.into_boxed_slice(),
            local_fingerprint,
            remote_fingerprint,
            local_dtls_role,
            dtls_identity,
            protocol_randomness,
            media: builds
                .into_iter()
                .map(|section| section.facts)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            feedback,
            inbound_feedback,
            limits: config.limits,
            accepted_at: at,
        },
    })
}

struct InitialMedia {
    sections: Vec<SectionBuild>,
    session: SessionInfo,
    inbound_feedback: Option<PacketFeedbackKind>,
}

fn inactive_audio_template(section: &SectionBuild, config: &ConnectionConfig) -> bool {
    section.facts.kind == SectionKind::Audio
        && section.facts.direction == Direction::Inactive
        && !section.facts.disabled
        && section.supports_feedback(PacketFeedbackKind::TransportWide, false)
        && section.facts.extensions.iter().any(|ext| {
            ext.direction == Direction::Bidirectional && TWCC_URIS.contains(&ext.uri.as_str())
        })
        && section
            .facts
            .extensions
            .iter()
            .any(|ext| ext.direction == Direction::Bidirectional && ext.uri == MID_URI)
        && config
            .rtp_capabilities
            .as_ref()
            .is_some_and(|caps| caps.feedback == PacketFeedbackKind::TransportWide)
}

// Section-local facts have already passed the syntax/profile checks. This is
// the bundle-wide transition shared by the public snapshot and the runtime.
fn lower_initial_media(
    mut builds: Vec<SectionBuild>,
    config: &ConnectionConfig,
) -> Result<InitialMedia, NegotiationError> {
    for section in &mut builds {
        section.facts.extensions = std::mem::take(&mut section.facts.extensions)
            .into_vec()
            .into_iter()
            .filter_map(|mut extension| {
                if extension.uri == PLAYOUT_DELAY_URI {
                    return None;
                }
                if config
                    .rtp_capabilities
                    .as_ref()
                    .is_some_and(|capabilities| !capabilities.extensions.contains(&extension.uri))
                {
                    return None;
                }
                if !supported_extension(&extension.uri) {
                    return None;
                }
                extension.forward = forward_extension(&extension.uri);
                Some(extension)
            })
            .collect();
    }
    validate_bundle_namespaces(&builds)?;
    if builds.iter().any(|section| {
        config.rtp_capabilities.is_some()
            && section.facts.kind == SectionKind::Audio
            && section.facts.direction == Direction::Inactive
            && !section.facts.disabled
            && !inactive_audio_template(section, config)
    }) {
        return Err(NegotiationError(AcceptError::MissingPacketFeedback));
    }

    let active = builds
        .iter()
        .filter(|section| {
            section.facts.kind != SectionKind::Application
                && section.facts.direction != Direction::Inactive
        })
        .collect::<Vec<_>>();
    if active.is_empty()
        && builds
            .iter()
            .any(|section| section.facts.kind != SectionKind::Application)
        && !builds
            .iter()
            .any(|section| inactive_audio_template(section, config))
    {
        return Err(NegotiationError(AcceptError::MissingPacketFeedback));
    }
    let outbound = active
        .iter()
        .copied()
        .filter(|section| {
            matches!(
                section.facts.direction,
                Direction::SendOnly | Direction::Bidirectional
            )
        })
        .collect::<Vec<_>>();
    let require_ccfb = config
        .rtp_capabilities
        .as_ref()
        .is_some_and(|caps| caps.feedback == PacketFeedbackKind::Rfc8888);
    let feedback = if outbound.is_empty() {
        None
    } else {
        Some(
            select_feedback(&outbound, true, require_ccfb)
                .ok_or(NegotiationError(AcceptError::MissingPacketFeedback))?,
        )
    };
    // A bidirectional section may discard an earlier primary for lack of
    // outbound feedback. Only the committed PT can select its publisher RIDs
    // or participate in the inbound feedback intersection.
    for section in &mut builds {
        section.commit_codec(feedback)?;
        section.commit_rids()?;
    }
    let inbound = builds
        .iter()
        .filter(|section| {
            section.facts.kind != SectionKind::Application
                && section.facts.direction.allows_receive()
        })
        .collect::<Vec<_>>();
    let inbound_feedback = select_feedback(&inbound, false, require_ccfb);
    if require_ccfb && !inbound.is_empty() && inbound_feedback.is_none() {
        return Err(NegotiationError(AcceptError::MissingPacketFeedback));
    }
    for section in &mut builds {
        // An inactive template has no feedback runtime; keep its negotiated
        // mapping so libwebrtc can offer it again on a fresh audio MID.
        let template = inactive_audio_template(section, config);
        section.facts.extensions = std::mem::take(&mut section.facts.extensions)
            .into_vec()
            .into_iter()
            .filter_map(|mut extension| {
                if TWCC_URIS.contains(&extension.uri.as_str()) && !template {
                    let send = feedback == Some(PacketFeedbackKind::TransportWide)
                        && section.facts.direction.allows_send()
                        && extension.direction.allows_send();
                    let receive = inbound_feedback == Some(PacketFeedbackKind::TransportWide)
                        && section.facts.direction.allows_receive()
                        && extension.direction.allows_receive();
                    extension.direction = match (send, receive) {
                        (true, true) => Direction::Bidirectional,
                        (true, false) => Direction::SendOnly,
                        (false, true) => Direction::ReceiveOnly,
                        (false, false) => return None,
                    };
                }
                Some(extension)
            })
            .collect();
    }

    let inbound_media = builds
        .iter()
        .filter(|section| {
            section.facts.kind != SectionKind::Application
                && section.facts.direction.allows_receive()
        })
        .filter_map(|section| {
            let kind = match section.facts.kind {
                SectionKind::Audio => crate::MediaKind::Audio,
                SectionKind::Video => crate::MediaKind::Video,
                SectionKind::Application => return None,
            };
            Some(InboundMediaInfo {
                sender_index: section.facts.media_index,
                kind,
                mid: Arc::from(section.facts.mid.as_str()),
                codecs: Arc::from(section.facts.codecs.as_ref()),
                receives_dependency_descriptor: section.facts.extensions.iter().any(|extension| {
                    extension.direction.allows_receive()
                        && DEPENDENCY_URIS.contains(&extension.uri.as_str())
                }),
                primary_ssrcs: section
                    .facts
                    .ssrcs
                    .iter()
                    .copied()
                    .filter(|ssrc| {
                        !section.facts.ssrc_groups.iter().any(|group| {
                            group.semantics.eq_ignore_ascii_case("FID")
                                && group.members.get(1) == Some(ssrc)
                        })
                    })
                    .collect(),
                rids: section
                    .facts
                    .inbound_rids
                    .iter()
                    .map(|rid| Arc::from(rid.id.as_str()))
                    .collect(),
            })
        })
        .collect::<Vec<_>>();
    let mut senders = Vec::new();
    for section in &builds {
        if section.facts.kind == SectionKind::Application
            || !matches!(
                section.facts.direction,
                Direction::SendOnly | Direction::Bidirectional
            )
        {
            continue;
        }
        let codec = section
            .facts
            .codecs
            .first()
            .ok_or_else(NegotiationError::conflict)?;
        let ordinal = senders
            .len()
            .checked_add(1)
            .ok_or_else(NegotiationError::limit)?;
        let id = u64::try_from(ordinal).map_err(|_| NegotiationError::limit())?;
        let kind = match section.facts.kind {
            SectionKind::Audio => crate::MediaKind::Audio,
            SectionKind::Video => crate::MediaKind::Video,
            SectionKind::Application => continue,
        };
        senders.push(SenderInfo {
            id: SenderId::new(id).ok_or_else(NegotiationError::limit)?,
            receiver_index: section.facts.media_index,
            kind,
            mid: Arc::from(section.facts.mid.as_str()),
            codec: *codec,
            extensions: section
                .facts
                .extensions
                .iter()
                .filter(|extension| extension.direction.allows_send())
                .map(|extension| crate::RtpExtensionInfo {
                    id: extension.id,
                    uri: Arc::from(extension.uri.as_str()),
                })
                .collect(),
            signals_playout_delay: section.facts.extensions.iter().any(|extension| {
                extension.direction.allows_send() && extension.uri == PLAYOUT_DELAY_URI
            }),
        });
    }
    let session = SessionInfo {
        offered_media: builds
            .iter()
            .map(|section| OfferedMediaSection {
                media_index: section.facts.media_index,
                mid: Arc::from(section.facts.mid.as_str()),
                kind: section.facts.kind,
                direction: section.facts.direction,
                disabled: section.facts.disabled,
            })
            .collect(),
        feedback,
        inbound_media: Arc::from(inbound_media),
        senders: Arc::from(senders),
    };
    Ok(InitialMedia {
        sections: builds,
        session,
        inbound_feedback,
    })
}

struct RawSdp {
    session: Vec<String>,
    sections: Vec<Vec<String>>,
}

impl RawSdp {
    fn parse(value: &str) -> Result<Self, NegotiationError> {
        let mut session = Vec::new();
        let mut sections = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for raw in value.lines() {
            let line = raw.trim_end_matches('\r').trim().to_owned();
            if line.starts_with("m=")
                && let Some(section) = current.replace(Vec::new())
            {
                sections.push(section);
            }
            if let Some(section) = &mut current {
                section.push(line);
            } else {
                session.push(line);
            }
        }
        if let Some(section) = current {
            sections.push(section);
        }
        if sections
            .iter()
            .any(|section| section.len() > MAX_SECTION_ATTRIBUTES + 1)
        {
            return Err(NegotiationError::limit());
        }
        Ok(Self { session, sections })
    }
}

fn mline_field(section: &[String], index: usize) -> Option<&str> {
    section.first()?.split_ascii_whitespace().nth(index)
}

fn is_rejected_port(section: &[String]) -> bool {
    mline_field(section, 1).and_then(|port| port.split('/').next()) == Some("0")
}

fn validate_bundle(sdp: &Sdp, raw: &RawSdp) -> Result<Vec<String>, NegotiationError> {
    let groups = sdp
        .session
        .attrs
        .iter()
        .filter_map(|attribute| match attribute {
            SessionAttribute::Group { typ, mids } if typ == "BUNDLE" => {
                Some(mids.iter().map(ToString::to_string).collect::<Vec<_>>())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [mids] = groups.as_slice() else {
        return Err(NegotiationError::invalid());
    };
    let unique = mids.iter().collect::<HashSet<_>>();
    if mids.is_empty()
        || unique.len() != mids.len()
        || mids.len() != raw.sections.len()
        || raw.session.iter().any(|line| line.starts_with("a=mid:"))
        || !raw.sections.iter().zip(mids).zip(&sdp.media_lines).all(|((section, expected), parsed)| {
            // The structured parser can normalize MID tokens. Require the exact
            // raw identity, once per section, before using it in the answer.
            let mut values = section.iter().filter_map(|line| line.strip_prefix("a=mid:"));
            values.next().is_some_and(|mid| {
                mid == expected && *parsed.mid() == *mid && !mid.is_empty() && mid.bytes().all(|byte| matches!(byte,
                    0x21 | 0x23..=0x27 | 0x2a..=0x2b | 0x2d..=0x2e | 0x30..=0x39 | 0x41..=0x5a | 0x5e..=0x7e
                ))
            }) && values.next().is_none()
        })
        || raw.sections.first().is_some_and(|section| is_rejected_port(section))
    {
        return Err(NegotiationError::invalid());
    }
    Ok(mids.clone())
}

fn validate_transport(sdp: &Sdp) -> Result<(), NegotiationError> {
    let ice = sdp.ice_creds().ok_or_else(NegotiationError::invalid)?;
    let fingerprint = sdp.fingerprint().ok_or_else(NegotiationError::invalid)?;
    let setup = sdp.setup().ok_or_else(NegotiationError::invalid)?;
    for line in &sdp.media_lines {
        if let Some(section) = line.ice_creds()
            && (section.ufrag != ice.ufrag || section.pass != ice.pass)
        {
            return Err(NegotiationError::conflict());
        }
        if let Some(section) = line.fingerprint()
            && (!section
                .hash_func
                .eq_ignore_ascii_case(&fingerprint.hash_func)
                || section.bytes != fingerprint.bytes)
        {
            return Err(NegotiationError::conflict());
        }
        if line.setup().is_some_and(|section| section != setup) {
            return Err(NegotiationError::conflict());
        }
    }
    Ok(())
}

fn remote_ice(sdp: &Sdp) -> Result<IceCredentials, NegotiationError> {
    let value = sdp.ice_creds().ok_or_else(NegotiationError::invalid)?;
    if !(4..=256).contains(&value.ufrag.len())
        || !(22..=256).contains(&value.pass.len())
        || !value.ufrag.bytes().all(ice_char)
        || !value.pass.bytes().all(ice_char)
    {
        return Err(NegotiationError::invalid());
    }
    Ok(IceCredentials {
        ufrag: value.ufrag,
        password: value.pass,
    })
}

fn ice_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')
}

fn remote_fingerprint(sdp: &Sdp) -> Result<Fingerprint, NegotiationError> {
    let value = sdp.fingerprint().ok_or_else(NegotiationError::invalid)?;
    let (algorithm, expected) = match value.hash_func.to_ascii_lowercase().as_str() {
        "sha-256" => ("sha-256", 32),
        "sha-384" => ("sha-384", 48),
        "sha-512" => ("sha-512", 64),
        _ => return Err(NegotiationError::unsupported()),
    };
    if value.bytes.len() != expected {
        return Err(NegotiationError::invalid());
    }
    Ok(Fingerprint {
        algorithm,
        value: value.bytes.into_boxed_slice(),
    })
}

fn parse_section(
    line: &str0m::sdp::MediaLine,
    raw: &[String],
    offered: &OfferedMediaSection,
    allow_mixed: bool,
    capabilities: Option<&crate::RtpCapabilities>,
    codec_filter: Option<&CodecFilter>,
) -> Result<SectionBuild, NegotiationError> {
    let OfferedMediaSection {
        media_index,
        ref mid,
        kind,
        direction,
        disabled,
    } = *offered;
    if kind != SectionKind::Application && !disabled && line.proto != Proto::Srtp {
        return Err(NegotiationError::unsupported());
    }
    if kind != SectionKind::Application
        && !disabled
        && !line.attrs.iter().any(|attribute| {
            matches!(
                attribute,
                MediaAttribute::RtcpMux | MediaAttribute::RtcpMuxOnly
            )
        })
    {
        return Err(NegotiationError::invalid());
    }
    let allow_mixed = allow_mixed || raw.iter().any(|line| line == "a=extmap-allow-mixed");
    let (mut codecs, accepted_payloads) = if disabled || kind == SectionKind::Application {
        (Vec::new(), Vec::new())
    } else {
        parse_codecs(line, raw, kind, capabilities, codec_filter.is_some())?
    };
    let extensions = if disabled || kind == SectionKind::Application {
        Vec::new()
    } else {
        parse_extensions(raw, direction)?
    };
    if kind != SectionKind::Application
        && !disabled
        && !extensions
            .iter()
            .any(|extension| extension.uri == "urn:ietf:params:rtp-hdrext:sdes:mid")
    {
        return Err(NegotiationError::conflict());
    }
    validate_rids(raw, kind)?;
    validate_simulcast(raw, kind)?;
    let ranks = inbound_rids(raw)?;
    if capabilities.is_some()
        && !disabled
        && kind == SectionKind::Audio
        && direction == Direction::Inactive
    {
        validate_audio_template(raw, &codecs)?;
    }
    let (ssrcs, groups) = parse_ssrcs(raw, kind)?;
    if let Some(accept) = codec_filter
        && !codecs.is_empty()
    {
        codecs.retain(|codec| {
            codec_fmtp(raw, codec.payload_type).is_ok_and(|fmtp| accept(*codec, fmtp))
        });
        if direction.allows_receive() {
            codecs.retain(|codec| {
                ranks
                    .iter()
                    .all(|rank| rank.iter().any(|rid| rid.accepts(codec.payload_type)))
            });
        }
        if codecs.is_empty() {
            return Err(NegotiationError(AcceptError::NoMatchingCodec));
        }
        codecs.sort_by_key(|codec| line.pts.iter().position(|pt| **pt == codec.payload_type));
        if !direction.allows_send() {
            codecs.truncate(1);
        }
        if direction.allows_receive()
            && !groups
                .iter()
                .any(|group| group.semantics.eq_ignore_ascii_case("FID"))
        {
            for codec in &mut codecs {
                codec.retransmission_payload_type = None;
            }
        }
    }
    let sctp = parse_sctp(line, raw, kind, disabled)?;
    Ok(SectionBuild {
        facts: NegotiatedMediaSection {
            media_index,
            mid: mid.to_string(),
            kind,
            direction,
            disabled,
            codecs: codecs.into_boxed_slice(),
            extensions: extensions.into_boxed_slice(),
            allow_mixed_extensions: allow_mixed,
            inbound_rids: Box::default(),
            ssrcs: ssrcs.into_boxed_slice(),
            ssrc_groups: groups.into_boxed_slice(),
            rtcp_reduced_size: raw.iter().any(|line| line == "a=rtcp-rsize"),
            sctp,
        },
        accepted_payloads,
        ranks,
        single_codec: codec_filter.is_some(),
    })
}

fn parse_codecs(
    line: &str0m::sdp::MediaLine,
    raw: &[String],
    kind: SectionKind,
    capabilities: Option<&crate::RtpCapabilities>,
    single_codec: bool,
) -> Result<(Vec<crate::CodecInfo>, Vec<u8>), NegotiationError> {
    let params = line
        .rtp_params()
        .into_iter()
        .filter(|parameter| line.pts.contains(&parameter.pt()))
        .collect::<Vec<_>>();
    if params.is_empty() || params.len() > MAX_PAYLOAD_TYPES {
        return Err(NegotiationError::invalid());
    }
    let mut codecs = Vec::new();
    let mut payloads = Vec::new();
    let mut repairable = BTreeSet::new();
    for parameter in &params {
        let pt = *parameter.pt();
        let spec = parameter.spec();
        let clock_rate = u32::from(std::num::NonZeroU32::from(spec.clock_rate));
        use str0m::format::Codec;
        let name = match (kind, spec.codec, clock_rate, spec.channels) {
            (SectionKind::Audio, Codec::Opus, 48_000, Some(2)) => Some("opus"),
            (SectionKind::Video, Codec::H264, 90_000, None) => Some("h264"),
            (SectionKind::Video, Codec::Av1, 90_000, None) if capabilities.is_some() => Some("av1"),
            (SectionKind::Video, Codec::Vp8, 90_000, None) if capabilities.is_some() => Some("vp8"),
            (SectionKind::Video, Codec::Vp9, 90_000, None) if capabilities.is_some() => Some("vp9"),
            _ => None,
        };
        if let Some(name) = name {
            let capability = if let Some(capabilities) = capabilities {
                let fmtp = negotiated_fmtp(raw, pt, name, capabilities)?;
                let Some(capability) = capabilities.codecs.iter().find(|capability| {
                    let parameters = &capability.parameters;
                    parameters
                        .name
                        .as_ref()
                        .is_some_and(|value| value.eq_ignore_ascii_case(name))
                        && parameters.clock_rate == clock_rate
                        && parameters.channels == spec.channels.map(u16::from)
                        && parameters.fmtp == fmtp
                }) else {
                    continue;
                };
                Some(capability)
            } else {
                None
            };
            let allows_feedback = |name: &str| {
                capability.is_none_or(|capability| capability.parameters.feedback.contains(name))
            };
            if capability.is_none_or(|capability| capability.repair) {
                repairable.insert(pt);
            }
            let profile = if let Some(capability) = capability {
                capability
                    .parameters
                    .profile()
                    .ok_or_else(NegotiationError::unsupported)?
            } else {
                match parse_codec_profile(raw, pt, kind) {
                    Err(NegotiationError(AcceptError::UnsupportedSessionProfile))
                        if single_codec =>
                    {
                        continue;
                    }
                    profile => profile?,
                }
            };
            payloads.push(pt);
            codecs.push(crate::CodecInfo {
                payload_type: pt,
                profile,
                clock_rate,
                channels: spec.channels,
                retransmission_payload_type: None,
                nack: allows_feedback("nack") && codec_feedback(raw, pt, "nack"),
                twcc: allows_feedback("transport-cc") && codec_feedback(raw, pt, "transport-cc"),
                rfc8888: allows_feedback("ack ccfb") && codec_feedback(raw, pt, "ack ccfb"),
                pli: kind == SectionKind::Video
                    && allows_feedback("nack pli")
                    && codec_feedback(raw, pt, "nack pli"),
                fir: kind == SectionKind::Video
                    && allows_feedback("ccm fir")
                    && codec_feedback(raw, pt, "ccm fir"),
            });
        }
    }
    if codecs.is_empty() {
        return Err(if single_codec {
            NegotiationError(AcceptError::NoMatchingCodec)
        } else {
            NegotiationError::conflict()
        });
    }
    // str0m rejects conflicting apt values for one RTX PT, but folds multiple
    // RTX PTs for one primary into a single resend mapping.
    for mapping in raw.iter().filter_map(|line| line.strip_prefix("a=rtpmap:")) {
        let mut fields = mapping.split_whitespace();
        let Some(payload) = fields.next().and_then(|value| value.parse::<u8>().ok()) else {
            continue;
        };
        if !line.pts.iter().any(|offered| **offered == payload)
            || !fields
                .next()
                .is_some_and(|codec| codec.eq_ignore_ascii_case("rtx/90000"))
        {
            continue;
        }
        let Some(apt) =
            fmtp_parameter(raw, payload, "apt")?.and_then(|value| value.parse::<u8>().ok())
        else {
            continue;
        };
        if let Some(primary) = codecs.iter_mut().find(|codec| codec.payload_type == apt) {
            if !repairable.contains(&apt) {
                continue;
            }
            if primary.retransmission_payload_type.is_some() || payloads.contains(&payload) {
                return Err(NegotiationError::conflict());
            }
            primary.retransmission_payload_type = Some(payload);
            payloads.push(payload);
        }
    }
    Ok((codecs, payloads))
}

fn negotiated_fmtp(
    raw: &[String],
    payload: u8,
    name: &str,
    capabilities: &crate::RtpCapabilities,
) -> Result<BTreeMap<String, String>, NegotiationError> {
    let offered = codec_fmtp(raw, payload)?;
    if name != "av1" || !offered.is_empty() {
        return Ok(offered);
    }
    // AOMedia AV1 RTP §7.2. Keep the raw offer/answer implicit, but use
    // the advertised representation for capability matching and templates.
    let mut av1 = capabilities
        .codecs
        .iter()
        .map(|c| &c.parameters)
        .filter(|p| {
            p.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case("av1"))
        });
    if av1.clone().any(|p| p.fmtp.is_empty()) {
        return Ok(offered);
    }
    let defaults = crate::rtp_config::av1_profile(&offered);
    Ok(av1
        .find(|p| p.fmtp.len() == 3 && p.profile() == defaults)
        .map_or(offered, |p| p.fmtp.clone()))
}

fn codec_fmtp(raw: &[String], payload: u8) -> Result<BTreeMap<String, String>, NegotiationError> {
    let mut fmtp = BTreeMap::new();
    for value in raw.iter().filter_map(|line| line.strip_prefix("a=fmtp:")) {
        let Some((pt, parameters)) = value.split_once(char::is_whitespace) else {
            if value.parse::<u8>() == Ok(payload) {
                return Err(NegotiationError::invalid());
            }
            continue;
        };
        if pt.parse::<u8>() != Ok(payload) {
            continue;
        }
        for parameter in parameters.split(';') {
            let Some((key, value)) = parameter.trim().split_once('=') else {
                return Err(NegotiationError::invalid());
            };
            let value = value.trim().to_owned();
            if fmtp
                .insert(key.trim().to_ascii_lowercase(), value.clone())
                .is_some_and(|old| old != value)
            {
                return Err(NegotiationError::conflict());
            }
        }
    }
    Ok(fmtp)
}

fn codec_feedback(raw: &[String], payload: u8, feedback: &str) -> bool {
    raw.iter()
        .filter_map(|line| line.strip_prefix("a=rtcp-fb:"))
        .filter_map(|value| value.split_once(char::is_whitespace))
        .any(|(pt, name)| (pt == "*" || pt.parse::<u8>() == Ok(payload)) && name.trim() == feedback)
}

fn select_feedback(
    sections: &[&SectionBuild],
    outbound: bool,
    require_ccfb: bool,
) -> Option<PacketFeedbackKind> {
    if sections.is_empty() {
        return None;
    }
    if !require_ccfb
        && sections.iter().all(|section| {
            section.supports_feedback(PacketFeedbackKind::TransportWide, outbound)
                && section.facts.extensions.iter().any(|extension| {
                    TWCC_URIS.contains(&extension.uri.as_str())
                        && if outbound {
                            extension.direction.allows_send()
                        } else {
                            extension.direction.allows_receive()
                        }
                })
        })
    {
        Some(PacketFeedbackKind::TransportWide)
    } else if sections
        .iter()
        .all(|section| section.supports_feedback(PacketFeedbackKind::Rfc8888, outbound))
    {
        Some(PacketFeedbackKind::Rfc8888)
    } else {
        None
    }
}

fn parse_codec_profile(
    raw: &[String],
    payload: u8,
    kind: SectionKind,
) -> Result<crate::CodecProfile, NegotiationError> {
    if kind == SectionKind::Audio {
        return Ok(crate::CodecProfile::Opus);
    }
    let packetization_mode = match fmtp_parameter(raw, payload, "packetization-mode")? {
        None | Some("0") => 0,
        Some("1") => 1,
        Some("2") => return Err(NegotiationError::unsupported()),
        Some(_) => return Err(NegotiationError::invalid()),
    };
    let profile_level_id = fmtp_parameter(raw, payload, "profile-level-id")?
        .map(|value| {
            if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(NegotiationError::invalid());
            }
            u32::from_str_radix(value, 16).map_err(|_| NegotiationError::invalid())
        })
        .transpose()?;
    let level_asymmetry_allowed = match fmtp_parameter(raw, payload, "level-asymmetry-allowed")? {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => return Err(NegotiationError::invalid()),
    };
    Ok(crate::CodecProfile::H264 {
        profile_level_id,
        packetization_mode,
        level_asymmetry_allowed,
    })
}

fn fmtp_parameter<'a>(
    raw: &'a [String],
    payload: u8,
    key: &str,
) -> Result<Option<&'a str>, NegotiationError> {
    let mut found = None;
    for value in raw.iter().filter_map(|line| line.strip_prefix("a=fmtp:")) {
        let Some((pt, parameters)) = value.split_once(char::is_whitespace) else {
            continue;
        };
        if pt.parse::<u8>().ok() != Some(payload) {
            continue;
        }
        for parameter in parameters.split(';') {
            let Some((candidate, value)) = parameter.trim().split_once('=') else {
                return Err(NegotiationError::invalid());
            };
            if candidate.eq_ignore_ascii_case(key)
                && found.replace(value).is_some_and(|old| old != value)
            {
                return Err(NegotiationError::conflict());
            }
        }
    }
    Ok(found)
}

fn parse_extensions(
    raw: &[String],
    media_direction: Direction,
) -> Result<Vec<HeaderExtensionFacts>, NegotiationError> {
    let mut ids = HashSet::new();
    let mut uris = HashSet::new();
    let mut result = Vec::new();
    for (index, value) in raw
        .iter()
        .filter_map(|line| line.strip_prefix("a=extmap:"))
        .enumerate()
    {
        if index >= MAX_EXTENSIONS {
            return Err(NegotiationError::limit());
        }
        let Some((id, value)) = value.split_once(char::is_whitespace) else {
            return Err(NegotiationError::invalid());
        };
        let (uri, attributes) = match value.split_once(char::is_whitespace) {
            Some((uri, attributes)) => (uri, Some(attributes.trim().to_owned())),
            None => (value, None),
        };
        let mut parts = id.split('/');
        let id = parts
            .next()
            .and_then(|value| value.parse::<u8>().ok())
            .filter(|id| *id != 0)
            .ok_or_else(NegotiationError::invalid)?;
        let direction = match parts.next() {
            None => inherited_extension_direction(media_direction),
            Some("sendrecv") => Direction::Bidirectional,
            Some("sendonly") => Direction::ReceiveOnly,
            Some("recvonly") => Direction::SendOnly,
            Some("inactive") => Direction::Inactive,
            Some(_) => return Err(NegotiationError::invalid()),
        };
        if parts.next().is_some() || !ids.insert(id) || !uris.insert(uri) {
            return Err(NegotiationError::conflict());
        }
        if media_direction != Direction::Inactive && !direction.is_subset_of(media_direction) {
            if uri == MID_URI || TWCC_URIS.contains(&uri) {
                return Err(NegotiationError::invalid());
            }
            // Firefox advertises recvonly playout-delay on sendonly media. An
            // unusable optional mapping is omitted, never answered as usable.
            continue;
        }
        result.push(HeaderExtensionFacts {
            id,
            uri: uri.to_owned(),
            direction,
            attributes,
            forward: false,
        });
    }
    result.sort_by_key(|extension| extension.id);
    Ok(result)
}

fn supported_extension(uri: &str) -> bool {
    uri == "urn:ietf:params:rtp-hdrext:sdes:mid"
        || uri == "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id"
        || uri == "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id"
        || uri == "urn:ietf:params:rtp-hdrext:ssrc-audio-level"
        || uri == "urn:3gpp:video-orientation"
        || uri == pulsebeam_core::rtp_wire::ABS_CAPTURE_TIME_URI
        || TWCC_URIS.contains(&uri)
        || DEPENDENCY_URIS.contains(&uri)
        || uri.contains("video-layers-allocation")
        || uri == PLAYOUT_DELAY_URI
}

pub(crate) fn forward_extension(uri: &str) -> bool {
    !matches!(
        uri,
        "urn:ietf:params:rtp-hdrext:sdes:mid"
            | "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id"
            | "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id"
            | "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time"
    ) && !TWCC_URIS.contains(&uri)
}

fn validate_rids(raw: &[String], kind: SectionKind) -> Result<(), NegotiationError> {
    let mut seen = HashSet::new();
    for value in raw.iter().filter_map(|line| line.strip_prefix("a=rid:")) {
        if kind != SectionKind::Video || seen.len() >= MAX_RIDS {
            return Err(NegotiationError::limit());
        }
        let mut fields = value.split_whitespace();
        let id = fields.next().unwrap_or_default();
        let direction = fields.next().unwrap_or_default();
        if id.is_empty()
            || id.len() > MAX_RID_TOKEN_BYTES
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || !seen.insert(id)
            || !matches!(direction, "send" | "recv")
        {
            return Err(NegotiationError::invalid());
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct InboundRid {
    id: String,
    paused: bool,
}

struct RidOffer {
    rid: InboundRid,
    dependent: bool,
    payloads: Option<BTreeSet<u8>>,
}

impl RidOffer {
    fn accepts(&self, primary: u8) -> bool {
        // A fixed-format rank must decode without any other RID (RFC 8851 §5).
        !self.dependent
            && self
                .payloads
                .as_ref()
                .is_none_or(|pts| pts.contains(&primary))
    }
}

// Commas separate alternatives, not ranks. Prefer the first running alternative
// in offer order; a wholly paused rank still reserves its selected identity.
fn select_rids(
    ranks: Vec<Vec<RidOffer>>,
    primary: Option<u8>,
) -> Result<Box<[InboundRid]>, NegotiationError> {
    ranks
        .into_iter()
        .map(|rank| {
            rank.into_iter()
                .filter(|offer| primary.is_none_or(|pt| offer.accepts(pt)))
                .map(|offer| offer.rid)
                .min_by_key(|rid| rid.paused)
                .ok_or(NegotiationError(AcceptError::NoMatchingCodec))
        })
        .collect()
}

fn inbound_rids(raw: &[String]) -> Result<Vec<Vec<RidOffer>>, NegotiationError> {
    let mut declared = BTreeMap::new();
    let mut order = Vec::new();
    for value in raw.iter().filter_map(|line| line.strip_prefix("a=rid:")) {
        let mut fields = value.split_whitespace();
        let id = fields.next().ok_or_else(NegotiationError::invalid)?;
        if fields.next() != Some("send") {
            continue;
        }
        if declared.len() >= MAX_RIDS {
            return Err(NegotiationError::limit());
        }
        let mut payloads = None;
        let mut dependent = false;
        for param in fields.flat_map(|field| field.split(';')) {
            dependent |= param.starts_with("depend=");
            let Some(list) = param.strip_prefix("pt=") else {
                continue;
            };
            if payloads.is_some() {
                return Err(NegotiationError::invalid());
            }
            let pts = list
                .split(',')
                .map(str::parse::<u8>)
                .collect::<Result<BTreeSet<_>, _>>()
                .map_err(|_| NegotiationError::invalid())?;
            if pts.iter().any(|pt| *pt > 127) {
                return Err(NegotiationError::invalid());
            }
            payloads = Some(pts);
        }
        declared.insert(id, (payloads, dependent));
        order.push(id);
    }
    let mut topology = None;
    for value in raw
        .iter()
        .filter_map(|line| line.strip_prefix("a=simulcast:"))
    {
        let fields = value.split_whitespace().collect::<Vec<_>>();
        for pair in fields.as_chunks::<2>().0 {
            if let ["send", list] = pair
                && topology.replace(*list).is_some()
            {
                return Err(NegotiationError::invalid());
            }
        }
    }
    let mut take = |token: &str| {
        let id = token.strip_prefix('~').unwrap_or(token);
        let (id, (payloads, dependent)) = declared
            .remove_entry(id)
            .ok_or_else(NegotiationError::invalid)?;
        Ok(RidOffer {
            rid: InboundRid {
                id: id.to_owned(),
                paused: token.starts_with('~'),
            },
            dependent,
            payloads,
        })
    };
    match topology {
        Some(list) => list
            .split(';')
            .map(|rank| rank.split(',').map(&mut take).collect())
            .collect(),
        None => order
            .into_iter()
            .map(|id| take(id).map(|rid| vec![rid]))
            .collect(),
    }
}

fn validate_simulcast(raw: &[String], kind: SectionKind) -> Result<(), NegotiationError> {
    for value in raw
        .iter()
        .filter_map(|line| line.strip_prefix("a=simulcast:"))
    {
        if kind != SectionKind::Video {
            return Err(NegotiationError::invalid());
        }
        let fields = value.split_whitespace().collect::<Vec<_>>();
        if fields.is_empty()
            || fields.len() % 2 != 0
            || fields.as_chunks::<2>().0.iter().any(|pair| {
                let [direction, alternatives] = pair;
                !matches!(*direction, "send" | "recv") || alternatives.is_empty()
            })
        {
            return Err(NegotiationError::invalid());
        }
    }
    Ok(())
}

// Firefox declares a local CNAME on the inactive Opus MID. It is an
// identity reservation, not permission to send media or configure repair.
fn validate_audio_template(
    raw: &[String],
    accepted: &[crate::CodecInfo],
) -> Result<(), NegotiationError> {
    // Native offers alternatives (RED, DTMF, etc.). Only the selected
    // Opus coordinate may be used for the two dynamic profiles.
    if accepted.len() != 1 {
        return Err(NegotiationError::conflict());
    }
    let mut declared = false;
    for attribute in raw {
        if let Some(value) = attribute.strip_prefix("a=ssrc:") {
            let (id, cname) = value
                .split_once(" cname:")
                .ok_or_else(NegotiationError::invalid)?;
            if declared
                || !id.bytes().all(|b| b.is_ascii_digit())
                || !id.parse::<u32>().is_ok_and(|id| id != 0)
                || cname.is_empty()
                || cname.len() > usize::from(u8::MAX)
                || cname.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(NegotiationError::invalid());
            }
            declared = true;
        } else if ["a=ssrc-group:", "a=rid:", "a=simulcast:", "a=msid:"]
            .iter()
            .any(|prefix| attribute.starts_with(prefix))
            || attribute
                .strip_prefix("a=rtpmap:")
                .and_then(|value| value.split_ascii_whitespace().nth(1))
                .and_then(|codec| codec.split_once('/'))
                .is_some_and(|(name, _)| name.eq_ignore_ascii_case("rtx"))
        {
            return Err(NegotiationError::conflict());
        }
    }
    Ok(())
}

fn parse_ssrcs(
    raw: &[String],
    kind: SectionKind,
) -> Result<(Vec<u32>, Vec<SsrcGroupFacts>), NegotiationError> {
    if raw
        .iter()
        .filter(|line| line.starts_with("a=ssrc:"))
        .count()
        > MAX_SSRC_ATTRIBUTES
    {
        return Err(NegotiationError::limit());
    }
    let mut ssrcs = Vec::new();
    let mut seen = HashSet::new();
    for value in raw.iter().filter_map(|line| line.strip_prefix("a=ssrc:")) {
        let id = value
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u32>().ok())
            .ok_or_else(NegotiationError::invalid)?;
        if id != 0 && seen.insert(id) {
            ssrcs.push(id);
        }
    }
    let mut groups = Vec::new();
    let mut fid_members = HashSet::new();
    for value in raw
        .iter()
        .filter_map(|line| line.strip_prefix("a=ssrc-group:"))
    {
        if groups.len() >= MAX_SSRC_GROUPS {
            return Err(NegotiationError::limit());
        }
        let mut fields = value.split_whitespace();
        let semantics = fields.next().ok_or_else(NegotiationError::invalid)?;
        let members = fields
            .map(|value| {
                value
                    .parse::<u32>()
                    .map_err(|_| NegotiationError::invalid())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let valid = (semantics.eq_ignore_ascii_case("FID")
            && members.len() == 2
            && members.iter().all(|id| fid_members.insert(*id)))
            || (semantics.eq_ignore_ascii_case("SIM")
                && kind == SectionKind::Video
                && members.len() >= 2);
        if !valid || members.iter().any(|member| !ssrcs.contains(member)) {
            return Err(NegotiationError::invalid());
        }
        groups.push(SsrcGroupFacts {
            semantics: semantics.to_ascii_uppercase(),
            members: members.into_boxed_slice(),
        });
    }
    let mut simulcast = groups.iter().filter(|group| group.semantics == "SIM");
    if let Some(group) = simulcast.next() {
        let repairs = groups
            .iter()
            .filter(|group| group.semantics == "FID")
            .filter_map(|group| group.members.get(1).copied())
            .collect::<HashSet<_>>();
        let mut primaries = ssrcs
            .iter()
            .copied()
            .filter(|id| !repairs.contains(id))
            .collect::<HashSet<_>>();
        if simulcast.next().is_some()
            || group.members.iter().any(|id| !primaries.remove(id))
            || !primaries.is_empty()
        {
            return Err(NegotiationError::invalid());
        }
        // SSRC attributes are unordered. Only SIM declares the primary ranks.
        ssrcs.retain(|id| repairs.contains(id));
        ssrcs.splice(..0, group.members.iter().copied());
    }
    Ok((ssrcs, groups))
}

fn parse_sctp(
    line: &str0m::sdp::MediaLine,
    raw: &[String],
    kind: SectionKind,
    disabled: bool,
) -> Result<Option<SctpFacts>, NegotiationError> {
    if kind != SectionKind::Application || disabled {
        return Ok(None);
    }
    let mline = raw.first().map(String::as_str).unwrap_or_default();
    if line.proto != Proto::Sctp
        || !mline.contains("UDP/DTLS/SCTP")
        || !mline.ends_with("webrtc-datachannel")
    {
        return Err(NegotiationError::unsupported());
    }
    let ports = raw
        .iter()
        .filter_map(|line| line.strip_prefix("a=sctp-port:"))
        .collect::<Vec<_>>();
    let [port] = ports.as_slice() else {
        return Err(NegotiationError::invalid());
    };
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(NegotiationError::invalid)?;
    let maxes = raw
        .iter()
        .filter_map(|line| line.strip_prefix("a=max-message-size:"))
        .collect::<Vec<_>>();
    if maxes.len() > 1 {
        return Err(NegotiationError::conflict());
    }
    let max = maxes
        .first()
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| NegotiationError::invalid())
        })
        .transpose()?;
    Ok(Some(SctpFacts {
        port,
        max_message_size: max.filter(|value| *value != 0),
        unlimited_message_size: max == Some(0),
    }))
}

fn validate_bundle_namespaces(sections: &[SectionBuild]) -> Result<(), NegotiationError> {
    let mut payloads = std::collections::HashMap::<u8, (crate::MediaKind, u32, Option<u8>)>::new();
    let mut extensions = std::collections::HashMap::<u8, &str>::new();
    let mut mid_extension = None;
    let mut global_ssrcs = HashSet::new();
    for section in sections {
        for codec in &section.facts.codecs {
            let signature = (codec.profile.kind(), codec.clock_rate, codec.channels);
            if payloads
                .insert(codec.payload_type, signature)
                .is_some_and(|old| old != signature)
            {
                return Err(NegotiationError::conflict());
            }
        }
        let mut section_mid = None;
        for extension in &section.facts.extensions {
            if extensions
                .insert(extension.id, &extension.uri)
                .is_some_and(|old| old != extension.uri)
            {
                return Err(NegotiationError::conflict());
            }
            if extension.uri == "urn:ietf:params:rtp-hdrext:sdes:mid" {
                section_mid = Some(extension.id);
            }
        }
        if section.facts.kind != SectionKind::Application
            && section.facts.direction != Direction::Inactive
        {
            let id = section_mid.ok_or_else(NegotiationError::conflict)?;
            if mid_extension.replace(id).is_some_and(|old| old != id) {
                return Err(NegotiationError::conflict());
            }
        }
        for ssrc in &section.facts.ssrcs {
            if !global_ssrcs.insert(*ssrc) {
                return Err(NegotiationError::conflict());
            }
        }
    }
    Ok(())
}

pub(crate) fn local_candidates(
    config: &ConnectionConfig,
) -> Result<Vec<is::Candidate>, NegotiationError> {
    config
        .local_candidates
        .iter()
        .map(|candidate| match candidate {
            LocalCandidate::Udp(std::net::SocketAddr::V4(address))
                if address.ip().is_link_local() =>
            {
                Ok(ipv4_link_local_candidate(
                    std::net::SocketAddr::V4(*address),
                    *address.ip(),
                    false,
                ))
            }
            LocalCandidate::Udp(address) => is::Candidate::builder().udp().host(*address).build(),
            LocalCandidate::TcpPassive(std::net::SocketAddr::V4(address))
                if address.ip().is_link_local() =>
            {
                Ok(ipv4_link_local_candidate(
                    std::net::SocketAddr::V4(*address),
                    *address.ip(),
                    true,
                ))
            }
            LocalCandidate::TcpPassive(address) => is::Candidate::builder()
                .tcp()
                .host(*address)
                .tcptype(str0m::net::TcpType::Passive)
                .build(),
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| NegotiationError(AcceptError::InvalidConfiguration))
}

fn ipv4_link_local_candidate(
    address: std::net::SocketAddr,
    ip: std::net::Ipv4Addr,
    tcp: bool,
) -> is::Candidate {
    let (protocol, tcp_type, type_preference, transport) = if tcp {
        (
            str0m::net::Protocol::Tcp,
            Some(str0m::net::TcpType::Passive),
            90_u32,
            "tcp",
        )
    } else {
        (str0m::net::Protocol::Udp, None, 126_u32, "udp")
    };
    let priority = type_preference << 24 | 65_534 << 8 | 255;
    is::Candidate::from_parts(
        format!("pb-{transport}-{:08x}", u32::from(ip)),
        1,
        protocol,
        priority,
        address,
        is::CandidateKind::Host,
        None,
        tcp_type,
        None,
    )
}

fn remote_candidates(offer: &str) -> Result<Vec<String>, NegotiationError> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for value in offer.lines().filter_map(|line| {
        line.trim_end_matches('\r')
            .trim()
            .strip_prefix("a=candidate:")
    }) {
        let candidate = format!("candidate:{value}");
        let parsed = str0m::Candidate::from_sdp_string(&candidate)
            .map_err(|_| NegotiationError::invalid())?;
        let canonical = parsed.to_sdp_string();
        if seen.insert(canonical.clone()) {
            if result.len() >= MAX_CANDIDATES {
                return Err(NegotiationError::limit());
            }
            result.push(canonical);
        }
    }
    Ok(result)
}

pub(crate) fn local_ice(
    credentials: Option<&crate::LocalIceCredentials>,
    entropy: &mut EntropyConsumer,
) -> IceCredentials {
    match credentials {
        Some(credentials) => IceCredentials {
            ufrag: credentials.ufrag().to_owned(),
            password: credentials.password().to_owned(),
        },
        None => IceCredentials {
            ufrag: token(&entropy.take::<12>(b"ice ufrag")),
            password: token(&entropy.take::<24>(b"ice password")),
        },
    }
}

pub(crate) fn local_cname(randomness: &[u8; 32]) -> [u8; 32] {
    let digest: [u8; 32] = Sha256::new()
        .chain_update(b"pulsebeam rtc cname v1")
        .chain_update(randomness)
        .finalize()
        .into();
    digest.map(token_byte)
}

fn token_byte(byte: u8) -> u8 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    ALPHABET
        .get(usize::from(byte & 63))
        .copied()
        .unwrap_or(b'A')
}

fn token(bytes: &[u8]) -> String {
    bytes
        .iter()
        .copied()
        .map(token_byte)
        .map(char::from)
        .collect()
}

struct DeterministicP256Key {
    signing_key: SigningKey,
    public_key: Box<[u8]>,
}

impl DeterministicP256Key {
    fn new(seed: &[u8; 32]) -> Result<Self, NegotiationError> {
        let signing_key = SigningKey::from_slice(seed)
            .map_err(|_| NegotiationError(AcceptError::CryptographicFailure))?;
        let public_key = signing_key
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .into();
        Ok(Self {
            signing_key,
            public_key,
        })
    }
}

impl rcgen::PublicKeyData for DeterministicP256Key {
    fn der_bytes(&self) -> &[u8] {
        &self.public_key
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for DeterministicP256Key {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let signature: DerSignature = self.signing_key.sign(message);
        Ok(signature.as_bytes().to_vec())
    }
}

pub(crate) fn dtls_identity(
    entropy: &mut EntropyConsumer,
) -> Result<(str0m::crypto::dtls::DtlsCert, Fingerprint), NegotiationError> {
    const P256_PKCS8_PREFIX: [u8; 35] = [
        0x30, 0x41, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
        0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x27, 0x30, 0x25,
        0x02, 0x01, 0x01, 0x04, 0x20,
    ];
    let mut seed = entropy.take::<32>(b"dtls identity");
    if let Some(first) = seed.first_mut() {
        *first &= 0x7f;
    }
    if seed.iter().all(|byte| *byte == 0)
        && let Some(last) = seed.last_mut()
    {
        *last = 1;
    }
    let mut private_key = Vec::with_capacity(P256_PKCS8_PREFIX.len().saturating_add(seed.len()));
    private_key.extend_from_slice(&P256_PKCS8_PREFIX);
    private_key.extend_from_slice(&seed);
    let key_pair = rcgen::KeyPair::try_from(private_key)
        .map_err(|_| NegotiationError(AcceptError::CryptographicFailure))?;
    let signing_key = DeterministicP256Key::new(&seed)?;
    let certificate = rcgen::CertificateParams::default()
        .self_signed(&signing_key)
        .map_err(|_| NegotiationError(AcceptError::CryptographicFailure))?;
    let certificate = certificate.der().to_vec();
    let fingerprint = Fingerprint {
        algorithm: "sha-256",
        value: Sha256::digest(&certificate).to_vec().into_boxed_slice(),
    };
    Ok((
        str0m::crypto::dtls::DtlsCert {
            certificate,
            private_key: key_pair.serialize_der(),
        },
        fingerprint,
    ))
}

#[allow(
    clippy::too_many_arguments,
    reason = "answer formatting consumes one immutable negotiated tuple"
)]
fn format_answer_section(
    raw: &[String],
    section: &SectionBuild,
    ice: &IceCredentials,
    fingerprint: &Fingerprint,
    local_candidates: &[is::Candidate],
    setup: Setup,
    bundle_tag: bool,
    feedback: [Option<PacketFeedbackKind>; 2],
) -> String {
    let disabled = raw.first().and_then(|line| line.split_whitespace().nth(1)) == Some("0")
        && !raw.iter().any(|line| line == "a=bundle-only");
    let fields = raw
        .first()
        .and_then(|line| line.strip_prefix("m="))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>();
    // Rejected sections still need mappings for their offered dynamic payloads.
    let payloads = if disabled {
        fields
            .iter()
            .skip(3)
            .filter_map(|value| value.parse::<u8>().ok())
            .collect::<Vec<_>>()
    } else {
        section.accepted_payloads.clone()
    };
    let mut output = String::new();
    if section.facts.kind == SectionKind::Application {
        output.push_str(&format!(
            "m=application {} UDP/DTLS/SCTP webrtc-datachannel\r\n",
            if disabled { 0 } else { 9 }
        ));
    } else {
        output.push_str(&format!(
            "m={} {} {}",
            fields.first().copied().unwrap_or("audio"),
            if disabled { 0 } else { 9 },
            fields.get(2).copied().unwrap_or("UDP/TLS/RTP/SAVPF")
        ));
        for payload in &payloads {
            output.push_str(&format!(" {payload}"));
        }
        output.push_str("\r\n");
    }
    output.push_str("c=IN IP4 0.0.0.0\r\n");
    for line in raw.iter().skip(1) {
        let keep_payload = line
            .strip_prefix("a=rtpmap:")
            .or_else(|| line.strip_prefix("a=fmtp:"))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse::<u8>().ok())
            .is_some_and(|payload| payloads.contains(&payload));
        let keep_extension = line
            .strip_prefix("a=extmap:")
            .and_then(|value| value.split_whitespace().nth(1))
            .is_some_and(|uri| {
                section
                    .facts
                    .extensions
                    .iter()
                    .any(|extension| extension.uri == uri)
            });
        let keep = line.starts_with("a=mid:")
            || line == "a=rtcp-mux"
            || line == "a=rtcp-mux-only"
            || line == "a=extmap-allow-mixed"
            || line == "a=rtcp-rsize"
            || line.starts_with("a=rid:")
            || line.starts_with("a=simulcast:")
            || line.starts_with("a=sctp-port:")
            || keep_payload
            || keep_extension;
        if keep {
            let copied = if line == "a=rtcp-mux-only" {
                "a=rtcp-mux".to_owned()
            } else if line.starts_with("a=extmap:") {
                let uri = line.split_whitespace().nth(1).unwrap_or_default();
                section
                    .facts
                    .extensions
                    .iter()
                    .find(|extension| extension.uri == uri)
                    .map(|extension| format_extension(extension, section.facts.direction))
                    .unwrap_or_else(|| line.clone())
            } else if line.starts_with("a=rid:") || line.starts_with("a=simulcast:") {
                let Some(answer) = answer_rid_or_simulcast(line, section) else {
                    continue;
                };
                answer
            } else {
                line.clone()
            };
            output.push_str(&copied);
            output.push_str("\r\n");
        }
    }
    if !disabled {
        let ccfb = section.answer_ccfb(feedback);
        let wildcard = raw.iter().any(|line| line == "a=rtcp-fb:* ack ccfb");
        if ccfb {
            if wildcard {
                output.push_str("a=rtcp-fb:* ack ccfb\r\n");
            } else {
                // libwebrtc requires agreement on every accepted PT, including RTX.
                for &pt in &section.accepted_payloads {
                    if codec_feedback(raw, pt, "ack ccfb") {
                        output.push_str(&format!("a=rtcp-fb:{pt} ack ccfb\r\n"));
                    }
                }
            }
        }
        for codec in &section.facts.codecs {
            for name in section.answer_payload_feedback(codec, feedback) {
                output.push_str(&format!("a=rtcp-fb:{} {name}\r\n", codec.payload_type));
            }
        }
    }
    output.push_str(&format!(
        "a=ice-ufrag:{}\r\na=ice-pwd:{}\r\na=fingerprint:{} {}\r\na=setup:{}\r\n",
        ice.ufrag,
        ice.password,
        fingerprint.algorithm,
        fingerprint
            .value
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join(":"),
        setup
    ));
    output.push_str(match section.facts.direction {
        Direction::SendOnly => "a=sendonly\r\n",
        Direction::ReceiveOnly => "a=recvonly\r\n",
        Direction::Bidirectional => "a=sendrecv\r\n",
        Direction::Inactive => "a=inactive\r\n",
    });
    if bundle_tag {
        for candidate in local_candidates {
            output.push_str("a=");
            output.push_str(&candidate.to_sdp_string());
            output.push_str("\r\n");
        }
        output.push_str("a=end-of-candidates\r\n");
    }
    output
}

fn answer_rid_or_simulcast(line: &str, section: &SectionBuild) -> Option<String> {
    // Fixed-format output has one sender, not a negotiated RID ladder.
    // A sendrecv offer can still advertise independent publisher ranks.
    let answer_direction = |offered: &str| match offered {
        "send" if !section.single_codec || section.facts.direction.allows_receive() => Some("recv"),
        "recv" if !section.single_codec => Some("send"),
        _ => None,
    };
    if let Some(value) = line.strip_prefix("a=rid:") {
        let mut fields = value.split_whitespace();
        let id = fields.next()?;
        let direction = answer_direction(fields.next()?)?;
        if direction == "recv"
            && !section
                .facts
                .inbound_rids
                .iter()
                .any(|chosen| chosen.id == id)
        {
            return None;
        }
        let mut restrictions = fields.collect::<Vec<_>>().join(" ");
        if section.single_codec
            && let [codec] = section.facts.codecs.as_ref()
        {
            let selected = format!("pt={}", codec.payload_type);
            restrictions = restrictions
                .split(';')
                .map(|param| {
                    if param.trim_start().starts_with("pt=") {
                        selected.as_str()
                    } else {
                        param
                    }
                })
                .collect::<Vec<_>>()
                .join(";");
        }
        return Some(if restrictions.is_empty() {
            format!("a=rid:{id} {direction}")
        } else {
            format!("a=rid:{id} {direction} {restrictions}")
        });
    }
    let value = line.strip_prefix("a=simulcast:")?;
    let fields = value.split_whitespace().collect::<Vec<_>>();
    let mut output = String::new();
    for [direction, alternatives] in fields.as_chunks::<2>().0 {
        let Some(answer) = answer_direction(direction) else {
            continue;
        };
        if output.is_empty() {
            output.push_str("a=simulcast:");
        } else {
            output.push(' ');
        }
        output.push_str(answer);
        output.push(' ');
        if *direction == "send" {
            for (i, rid) in section.facts.inbound_rids.iter().enumerate() {
                if i != 0 {
                    output.push(';');
                }
                if rid.paused {
                    output.push('~');
                }
                output.push_str(&rid.id);
            }
        } else {
            output.push_str(alternatives);
        }
    }
    (!output.is_empty()).then_some(output)
}

fn format_extension(extension: &HeaderExtensionFacts, media_direction: Direction) -> String {
    let direction = if extension.direction == inherited_extension_direction(media_direction) {
        ""
    } else {
        match extension.direction {
            Direction::SendOnly => "/sendonly",
            Direction::ReceiveOnly => "/recvonly",
            Direction::Bidirectional => "/sendrecv",
            Direction::Inactive => "/inactive",
        }
    };
    let attributes = extension
        .attributes
        .as_deref()
        .map(|value| format!(" {value}"))
        .unwrap_or_default();
    format!(
        "a=extmap:{}{} {}{}",
        extension.id, direction, extension.uri, attributes
    )
}

fn format_answer(media: &[OfferedMediaSection], sections: &[String], allow_mixed: bool) -> String {
    let mut output = "v=0\r\no=- 0 2 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\na=group:BUNDLE".to_owned();
    for section in media {
        output.push(' ');
        output.push_str(&section.mid);
    }
    output.push_str("\r\na=ice-lite\r\n");
    if allow_mixed {
        output.push_str("a=extmap-allow-mixed\r\n");
    }
    for section in sections {
        output.push_str(section);
    }
    output
}

#[cfg(test)]
#[path = "negotiation/fact_proof.rs"]
mod fact_proof;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConnectionEntropy, RtcConnection};
    use std::{net::SocketAddr, time::Instant};

    fn at() -> Instant {
        Instant::now()
    }

    fn config() -> ConnectionConfig {
        ConnectionConfig {
            local_candidates: vec![LocalCandidate::Udp(SocketAddr::from((
                [192, 0, 2, 1],
                5000,
            )))],
            ..ConnectionConfig::default()
        }
    }
    fn fixture(name: &str) -> SdpOffer {
        SdpOffer::new(if name == "chrome" {
            include_str!("../tests/fixtures/chrome-representative.sdp")
        } else {
            include_str!("../tests/fixtures/firefox-representative.sdp")
        })
    }

    #[test]
    fn ice_lite_accepts_candidate_free_offers() {
        for name in ["chrome", "firefox"] {
            let value = fixture(name)
                .as_str()
                .lines()
                .filter(|line| !line.starts_with("a=candidate:"))
                .collect::<Vec<_>>()
                .join("\r\n");
            assert!(!value.contains("a=candidate:"));
            let result = RtcConnection::accept(
                config(),
                SdpOffer::new(value),
                at(),
                ConnectionEntropy::new([8; 32]),
            )
            .expect("ICE-lite accepts candidate-free browser offers");
            assert_eq!(result.session.offered_media.len(), 3);
        }
    }

    #[test]
    fn mux_rejects_conflicting_primary_and_repair_types_before_negotiation() {
        let offer = fixture("chrome");
        for (original, reserved) in [("102", "64"), ("121", "95")] {
            let invalid = SdpOffer::new(offer.as_str().replace(original, reserved));
            assert!(ValidatedOffer::parse(invalid).is_err());
        }
    }

    #[test]
    fn offered_rtx_mapping_survives_primary_codec_normalization() {
        let offer = SdpOffer::new(
            fixture("chrome")
                .as_str()
                .replace("a=sendonly", "a=sendrecv"),
        );
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([8; 32]));
        let fid = "a=ssrc-group:FID 11111111 22222222";
        for group in [
            "a=ssrc-group:FID 11111111 11111111",
            "a=ssrc-group:FID 11111111 22222222\na=ssrc-group:FID 22222222 11111111",
        ] {
            let invalid = SdpOffer::new(offer.as_str().replace(fid, group));
            assert!(negotiate_inner(&config(), &invalid, at(), &mut entropy).is_err());
        }
        let result = negotiate_inner(&config(), &offer, at(), &mut entropy).expect("negotiate RTX");
        assert!(
            result
                .answer
                .as_str()
                .contains("m=video 9 UDP/TLS/RTP/SAVPF 102 121")
        );
        assert!(result.answer.as_str().contains("a=rtpmap:121 rtx/90000"));
        assert!(result.answer.as_str().contains("a=fmtp:121 apt=102"));
        assert!(result.answer.as_str().contains("a=rtcp-fb:102 nack"));

        let mixed = h264_alternatives();
        let ordered = mixed.replace("108 109 102 121", "102 121 108 109");
        let interleaved = mixed.replacen("packetization-mode=1", "packetization-mode=2", 1);
        let restricted = ordered.replace("a=rid:q send", "a=rid:q send pt=108,102;max-width=640");
        let feedback = mixed.replace("a=rtcp-fb:108 transport-cc\n", "");
        let m_lines = [
            interleaved,
            ordered.clone(),
            ordered.replace("a=rid:q send", "a=rid:q send pt=108"),
            feedback,
            ordered.replace("a=rid:q send", "a=rid:q send pt=120"),
        ]
        .map(|sdp| {
            select_fixed(&sdp).map(|selected| {
                selected
                    .answer
                    .as_str()
                    .lines()
                    .find_map(|line| line.strip_prefix("m=video 9 UDP/TLS/RTP/SAVPF "))
                    .unwrap()
                    .to_owned()
            })
        });
        assert_eq!(
            m_lines,
            [
                Ok("102 121".into()),
                Ok("102 121".into()),
                Ok("108 109".into()),
                Ok("102 121".into()),
                Err(AcceptError::NoMatchingCodec),
            ]
        );
        assert!(
            select_fixed(&restricted)
                .unwrap()
                .answer
                .as_str()
                .contains("a=rid:q recv pt=102;max-width=640")
        );
        let capabilities = h264_capabilities();
        for repair in [false, true] {
            let mut capabilities = capabilities.clone();
            capabilities.codecs[1].repair = repair;
            let mut accepted = RtcConnection::accept(
                ConnectionConfig {
                    rtp_capabilities: Some(capabilities.clone()),
                    ..config()
                },
                SdpOffer::new(mixed.clone()),
                at(),
                ConnectionEntropy::new([8; 32]),
            )
            .expect("typed bootstrap envelope");
            let answer = accepted.answer.as_str();
            assert!(answer.contains(if repair {
                "m=video 9 UDP/TLS/RTP/SAVPF 102 121\r\n"
            } else {
                "m=video 9 UDP/TLS/RTP/SAVPF 102\r\n"
            }));
            assert!(!answer.contains("a=rtpmap:108"));
            assert!(!answer.contains("a=fmtp:108"));
            assert!(!answer.contains("a=rtpmap:109"));
            assert_eq!(answer.contains("a=rtpmap:121 rtx/90000"), repair);
            assert_eq!(answer.contains("a=fmtp:121 apt=102"), repair);
            assert!(!answer.contains("a=rtcp-fb:102 nack"));
            assert!(answer.contains("a=rtcp-fb:102 transport-cc"));
            assert!(!answer.contains("abs-capture-time"));
            assert!(!answer.contains("video-dependency-descriptor"));
            assert!(answer.contains("a=simulcast:recv q;h;f"));
            accepted
                .connection
                .set_rtp_capabilities(capabilities.clone())
                .unwrap();
            capabilities.codecs[1].repair = !repair;
            assert_eq!(
                accepted.connection.set_rtp_capabilities(capabilities),
                Err(crate::RtpConfigurationError::CapabilityState)
            );
        }
    }

    fn h264_alternatives() -> String {
        fixture("chrome").as_str().replace("a=sendonly", "a=sendrecv")
            .replace("m=video 9 UDP/TLS/RTP/SAVPF 102 121", "m=video 9 UDP/TLS/RTP/SAVPF 108 109 102 121")
            .replace("a=rtpmap:102 H264/90000", concat!(
                "a=rtpmap:108 H264/90000\n",
                "a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\n",
                "a=rtpmap:109 rtx/90000\n",
                "a=fmtp:109 apt=108\n",
                "a=rtcp-fb:108 transport-cc\n",
                "a=rtpmap:102 H264/90000",
            ))
    }

    fn select_fixed(sdp: &str) -> Result<crate::AcceptedConnection, AcceptError> {
        let offer =
            ValidatedOffer::parse(SdpOffer::new(sdp.to_owned()))?.with_single_codec(|_, _| true);
        RtcConnection::accept_validated(config(), offer, at(), ConnectionEntropy::new([8; 32]))
    }

    fn h264_capabilities() -> crate::RtpCapabilities {
        crate::RtpCapabilities {
            codecs: vec![
                crate::RtpCodecCapability {
                    parameters: crate::RtpCodecParameters {
                        name: Some("opus".into()),
                        clock_rate: 48000,
                        channels: Some(2),
                        fmtp: BTreeMap::new(),
                        feedback: ["transport-cc".into()].into(),
                    },
                    repair: false,
                },
                crate::RtpCodecCapability {
                    parameters: crate::RtpCodecParameters {
                        name: Some("h264".into()),
                        clock_rate: 90000,
                        channels: None,
                        fmtp: [
                            ("level-asymmetry-allowed".into(), "1".into()),
                            ("packetization-mode".into(), "1".into()),
                            ("profile-level-id".into(), "42e01f".into()),
                        ]
                        .into(),
                        feedback: ["transport-cc".into()].into(),
                    },
                    repair: true,
                },
            ],
            extensions: [
                "urn:ietf:params:rtp-hdrext:sdes:mid",
                TWCC_URIS[0],
                TWCC_URIS[1],
            ]
            .map(str::to_owned)
            .into(),
            feedback: PacketFeedbackKind::TransportWide,
            limits: crate::RtpConfigurationLimits::default(),
        }
    }

    #[test]
    fn fixed_format_ranks_follow_the_feedback_selected_payload() {
        let alternatives = h264_alternatives()
            .replace("a=rid:q send", "a=rid:q send pt=108;max-width=320")
            .replace("a=rid:h send", "a=rid:h send pt=102;max-width=640")
            .replace("a=simulcast:send q;h;f", "a=simulcast:send ~f;q,h");
        let fallback = alternatives.replace("a=rtcp-fb:108 transport-cc\n", "");
        let constrained = alternatives.replace("a=rid:f send", "a=rid:f send pt=102");
        for offer in [&constrained, &fallback] {
            let resolved = select_fixed(offer).unwrap();
            let video = resolved
                .session
                .inbound_media
                .iter()
                .find(|m| m.kind == crate::MediaKind::Video)
                .unwrap();
            assert_eq!(video.codecs[0].payload_type, 102);
            assert_eq!(video.codecs[0].retransmission_payload_type, Some(121));
            assert_eq!(
                video.rids.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
                ["f", "h"]
            );
            let answer = resolved.answer.as_str();
            assert!(answer.contains("a=simulcast:recv ~f;h"));
            assert!(answer.contains("a=rid:h recv pt=102;max-width=640"));
            assert!(!answer.contains("a=rid:q recv"));
            assert!(answer.contains(&format!("a=extmap:4 {}", TWCC_URIS[1])));
        }
        let dependent = fallback.replace("a=rid:f send", "a=rid:f send depend=q");
        assert!(matches!(
            select_fixed(&dependent),
            Err(AcceptError::NoMatchingCodec)
        ));
        let independent = dependent
            .replace("a=rid:f send", "a=rid:g send pt=102\na=rid:f send")
            .replace("~f;q,h", "f,~g;q,h");
        let resolved = select_fixed(&independent).unwrap();
        assert!(resolved.answer.as_str().contains("a=simulcast:recv ~g;h"));
        assert!(!resolved.answer.as_str().contains("depend=q"));
    }

    #[test]
    fn fixed_format_feedback_respects_the_configured_ccfb_leg() {
        // Both payloads support CCFB. Discarding 108 must not let the
        // remaining primary's receive-only TWCC override the configured leg.
        let mut ccfb = h264_capabilities();
        ccfb.feedback = PacketFeedbackKind::Rfc8888;
        for codec in &mut ccfb.codecs {
            codec.parameters.feedback.insert("ack ccfb".into());
        }
        let only_ccfb = h264_alternatives()
            .replace("108 109 102 121", "102 121 108 109")
            .replace("42001f", "42e01f")
            .replace("a=extmap:4 ", "a=extmap:4/sendonly ")
            .replace("a=rtcp-fb:108 transport-cc", "a=rtcp-fb:* ack ccfb")
            .replace(
                "a=rtcp-fb:111 transport-cc",
                "a=rtcp-fb:111 transport-cc\na=rtcp-fb:111 ack ccfb",
            );
        let offer = ValidatedOffer::parse(SdpOffer::new(only_ccfb))
            .unwrap()
            .with_single_codec(|_, _| true);
        let accepted = RtcConnection::accept_validated(
            ConnectionConfig {
                rtp_capabilities: Some(ccfb),
                ..config()
            },
            offer,
            at(),
            ConnectionEntropy::new([8; 32]),
        )
        .expect("configured CCFB in both directions");
        assert_eq!(accepted.session.feedback, Some(PacketFeedbackKind::Rfc8888));
        assert!(accepted.answer.as_str().contains("a=rtcp-fb:* ack ccfb"));
        assert!(!accepted.answer.as_str().contains("transport-cc"));
    }

    #[test]
    fn vp_sdp_selection_requires_an_explicit_matching_capability() {
        for (name, fmtp, profile) in [
            ("VP8", "", crate::CodecProfile::Vp8),
            (
                "VP9",
                "a=fmtp:102 profile-id=0",
                crate::CodecProfile::Vp9 { profile_id: 0 },
            ),
        ] {
            let offer = SdpOffer::new(fixture("chrome").as_str()
                .replace("a=rtpmap:102 H264/90000", &format!("a=rtpmap:102 {name}/90000"))
                .replace("a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f", fmtp)
                .replace("\n\n", "\n"));
            let accept = |config| {
                RtcConnection::accept(
                    config,
                    SdpOffer::new(offer.as_str().to_owned()),
                    at(),
                    ConnectionEntropy::new([8; 32]),
                )
            };
            assert!(accept(config()).is_err());
            let video = crate::RtpCodecParameters {
                name: Some(name.to_ascii_lowercase()),
                clock_rate: 90_000,
                channels: None,
                fmtp: if fmtp.is_empty() {
                    BTreeMap::new()
                } else {
                    [("profile-id".into(), "0".into())].into()
                },
                feedback: ["transport-cc".into()].into(),
            };
            let capabilities = crate::RtpCapabilities {
                codecs: vec![
                    crate::RtpCodecCapability {
                        parameters: crate::RtpCodecParameters {
                            name: Some("opus".into()),
                            clock_rate: 48_000,
                            channels: Some(2),
                            fmtp: BTreeMap::new(),
                            feedback: ["transport-cc".into()].into(),
                        },
                        repair: false,
                    },
                    crate::RtpCodecCapability {
                        parameters: video,
                        repair: false,
                    },
                ],
                extensions: [
                    "urn:ietf:params:rtp-hdrext:sdes:mid".into(),
                    TWCC_URIS[0].into(),
                    TWCC_URIS[1].into(),
                ]
                .into(),
                feedback: PacketFeedbackKind::TransportWide,
                limits: crate::RtpConfigurationLimits::default(),
            };
            assert_eq!(capabilities.codecs[1].parameters.profile(), Some(profile));
            let select = |raw: String| {
                let offer =
                    ValidatedOffer::parse(SdpOffer::new(raw))?.with_single_codec(|_, _| true);
                RtcConnection::accept_validated(
                    ConnectionConfig {
                        rtp_capabilities: Some(capabilities.clone()),
                        ..config()
                    },
                    offer,
                    at(),
                    ConnectionEntropy::new([8; 32]),
                )
            };
            let both = offer.as_str().replace("a=sendonly", "a=sendrecv");
            let restricted = if fmtp.is_empty() {
                both.replace(
                    "a=rtpmap:121",
                    "a=fmtp:102 max-fs=3600;max-fr=30\na=rtpmap:121",
                )
            } else {
                both.replace(fmtp, &format!("{fmtp};max-fs=3600;max-fr=30"))
            };
            assert!(matches!(
                select(restricted.clone()),
                Err(AcceptError::NoMatchingCodec)
            ));
            // Do not silently drop a format restriction or promise an outgoing
            // RID. The second payload supports a single receiver stream.
            let receiver = restricted
                .replace("SAVPF 102 121", "SAVPF 102 121 110")
                .replace(
                    "a=rtpmap:102",
                    &format!(
                        "a=rtpmap:110 {name}/90000\n{}a=rtcp-fb:110 transport-cc\na=rtpmap:102",
                        if fmtp.is_empty() {
                            String::new()
                        } else {
                            format!("{}\n", fmtp.replace("102", "110"))
                        }
                    ),
                )
                .replace(
                    "a=simulcast:send q;h;f",
                    "a=rid:small recv pt=102;max-width=320\na=simulcast:recv small send q;h;f",
                );
            let selected = select(receiver).expect("one receiver output and three inbound ranks");
            let sender = selected
                .session
                .senders
                .iter()
                .find(|sender| sender.kind == crate::MediaKind::Video)
                .unwrap();
            assert_eq!(
                (sender.codec.profile, sender.codec.payload_type),
                (profile, 110)
            );
            let answer = selected.answer.as_str();
            assert!(!answer.contains("a=rtpmap:102"));
            assert!(!answer.contains("a=rid:small send"));
            assert!(answer.contains("a=simulcast:recv q;h;f\r\n"));
            let accepted = accept(ConnectionConfig {
                rtp_capabilities: Some(capabilities),
                ..config()
            })
            .expect("explicit VP format");
            assert!(
                accepted
                    .answer
                    .as_str()
                    .contains(&format!("a=rtpmap:102 {name}/90000"))
            );
            assert!(!accepted.answer.as_str().contains("a=rtpmap:121"));
        }
    }

    #[test]
    fn negotiated_extensions_keep_media_values_and_regenerate_transport_values() {
        const AUDIO_LEVEL: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
        const ENCRYPT: &str = "urn:ietf:params:rtp-hdrext:encrypt";
        let offer = SdpOffer::new(
            fixture("chrome")
                .as_str()
                .replace("a=sendonly", "a=sendrecv")
                .replace("m=audio", "a=extmap-allow-mixed\nm=audio")
                .replace(
                    &format!("a=extmap:1 {AUDIO_LEVEL}"),
                    &format!("a=extmap:1 {AUDIO_LEVEL} vad=off"),
                )
                .replace(
                    "a=mid:audio",
                    concat!(
                        "a=mid:audio\n",
                        "a=extmap:10 urn:example:opaque\n",
                        "a=extmap:11 urn:3gpp:video-orientation\n",
                        "a=extmap:12 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\n",
                        "a=extmap:13/sendonly urn:example:receive-only\n",
                        "a=extmap:14/recvonly urn:example:send-only\n",
                        "a=extmap:16/sendonly urn:ietf:params:rtp-hdrext:encrypt urn:example:encrypted",
                    ),
                ),
        );
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([8; 32]));
        let result =
            negotiate_inner(&config(), &offer, at(), &mut entropy).expect("negotiate extensions");
        assert!(!result.answer.as_str().contains("urn:example:opaque"));
        assert!(
            result
                .answer
                .as_str()
                .contains("urn:3gpp:video-orientation")
        );
        let receiving = result.facts.ingress_media();
        let audio_rx = receiving
            .iter()
            .find(|media| media.kind == crate::MediaKind::Audio)
            .expect("audio ingress");
        let rx_ext = |uri: &str| {
            audio_rx
                .extensions
                .iter()
                .find(|ext| ext.uri.as_ref() == uri)
        };
        assert!(audio_rx.allow_mixed_extensions);
        assert_eq!(
            rx_ext(AUDIO_LEVEL).and_then(|ext| ext.attributes.as_deref()),
            Some("vad=off")
        );
        assert!(rx_ext("urn:example:receive-only").is_none());
        assert!(rx_ext("urn:example:send-only").is_none());
        assert!(rx_ext(ENCRYPT).is_none());
        let senders = result.facts.egress_senders();
        let audio = senders
            .iter()
            .find(|sender| sender.profile.kind() == crate::MediaKind::Audio)
            .expect("audio sender");
        let forwarded = |uri: &str| {
            audio
                .forwarded_extensions
                .iter()
                .any(|(_, candidate)| &**candidate == uri)
        };
        assert!(!forwarded("urn:example:opaque"));
        assert!(forwarded("urn:ietf:params:rtp-hdrext:ssrc-audio-level"));
        assert!(forwarded("urn:3gpp:video-orientation"));
        assert!(forwarded(
            "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time"
        ));
        assert!(!forwarded("urn:example:receive-only"));
        assert!(!forwarded(
            "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time"
        ));
        assert!(!forwarded(MID_URI));
        assert!(!forwarded(TWCC_URIS[0]));
        assert!(senders.iter().all(|sender| {
            sender
                .forwarded_extensions
                .iter()
                .all(|(_, uri)| &**uri != MID_URI && !TWCC_URIS.contains(&uri.as_ref()))
        }));
        let video = senders
            .iter()
            .find(|sender| sender.profile.kind() == crate::MediaKind::Video)
            .expect("video sender");
        for uri in [
            DEPENDENCY_URIS[1],
            "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00",
        ] {
            assert!(
                video
                    .forwarded_extensions
                    .iter()
                    .any(|(_, value)| value.as_ref() == uri)
            );
        }
        let cname = result.facts.local_cname();
        for sender in &senders {
            let rtcp = sender.rtcp.as_ref().unwrap();
            assert_eq!(rtcp.cname.as_bytes(), cname);
            let section = result
                .facts
                .media
                .iter()
                .find(|section| section.mid.as_str() == sender.mid.as_ref())
                .unwrap();
            assert_eq!(rtcp.reduced_size, section.rtcp_reduced_size);
            let (ssrc, _, _) =
                crate::egress::sender_rtp_identity(result.facts.protocol_randomness(), sender.id);
            assert!(
                result
                    .answer
                    .as_str()
                    .contains(&format!("a=ssrc:{ssrc} cname:{}\r\n", rtcp.cname))
            );
        }
        assert!(receiving.iter().all(|media| media.rtcp_cname.is_none()));
    }

    #[test]
    fn application_only_offer_has_no_rtp_feedback_or_senders() {
        let source = fixture("chrome");
        let (header, _) = source
            .as_str()
            .split_once("m=audio")
            .expect("session header");
        let (_, application) = source
            .as_str()
            .split_once("m=application")
            .expect("SCTP section");
        let offer = SdpOffer::new(format!(
            "{}m=application{}a=candidate:1 1 UDP 2130706431 192.0.2.1 50000 typ host\n",
            header.replace("a=group:BUNDLE audio video data", "a=group:BUNDLE data"),
            application,
        ));
        let mut local = config();
        local.limits.max_inbound_data_message_bytes = 0;
        local.limits.max_buffered_data_bytes = 0;
        let accepted = RtcConnection::accept(local, offer, at(), ConnectionEntropy::new([7; 32]))
            .expect("application-only admission");
        assert_eq!(accepted.session.feedback, None);
        assert!(accepted.session.inbound_media.is_empty());
        assert!(accepted.session.senders.is_empty());
        assert_eq!(accepted.connection.stats().connection.feedback, None);
        assert!(accepted.answer.as_str().contains("a=sctp-port:"));
        assert_eq!(
            accepted
                .answer
                .as_str()
                .lines()
                .filter(|line| line.starts_with("a=max-message-size:"))
                .collect::<Vec<_>>(),
            ["a=max-message-size:1"]
        );
        assert!(!accepted.answer.as_str().contains("m=audio"));
        assert!(!accepted.answer.as_str().contains("m=video"));
        assert!(!accepted.answer.as_str().contains("transport-cc"));
    }

    #[test]
    fn validated_offer_rejects_missing_duplicate_and_invalid_raw_mids() {
        let offer = fixture("chrome");
        let original = offer
            .as_str()
            .lines()
            .find(|line| line.starts_with("a=mid:"))
            .unwrap();
        for modified in [
            String::new(),
            format!("{original}\r\na=mid:second"),
            "a=mid:two words".to_owned(),
            "a=mid:".to_owned(),
        ] {
            assert!(matches!(
                ValidatedOffer::parse(SdpOffer::new(
                    offer.as_str().replacen(original, &modified, 1)
                )),
                Err(AcceptError::InvalidOffer)
            ));
        }
    }

    #[test]
    fn representative_browser_offers_are_accepted() {
        for (name, expected_feedback) in [
            ("chrome", None),
            ("firefox", Some(PacketFeedbackKind::TransportWide)),
        ] {
            let result = RtcConnection::accept(
                config(),
                fixture(name),
                at(),
                ConnectionEntropy::new([7; 32]),
            );
            let accepted = match result {
                Ok(accepted) => accepted,
                Err(error) => panic!("representative offer failed: {error}"),
            };
            assert_eq!(accepted.session.feedback, expected_feedback);
            assert!(accepted.answer.as_str().contains("a=ice-lite"));
            assert!(accepted.answer.as_str().contains("a=setup:passive"));
            assert!(accepted.answer.as_str().contains("a=end-of-candidates"));
            for sender in accepted.connection.stats().senders {
                assert!(
                    accepted
                        .answer
                        .as_str()
                        .contains(&format!("a=ssrc:{} cname:", sender.ssrc))
                );
                let negotiated = accepted
                    .session
                    .senders
                    .iter()
                    .find(|info| info.mid == sender.mid)
                    .unwrap();
                if negotiated.codec.retransmission_payload_type.is_some() {
                    assert!(
                        accepted
                            .answer
                            .as_str()
                            .contains(&format!("a=ssrc-group:FID {} ", sender.ssrc))
                    );
                }
            }
        }
    }

    #[test]
    fn h264_profile_facts_preserve_omission_and_reject_invalid_wire_parameters() {
        assert_eq!(
            parse_codec_profile(&[], 102, SectionKind::Video).unwrap(),
            crate::CodecProfile::H264 {
                profile_level_id: None,
                packetization_mode: 0,
                level_asymmetry_allowed: false,
            }
        );
        for parameter in [
            "profile-level-id=+12345",
            "packetization-mode=2",
            "level-asymmetry-allowed=2",
        ] {
            let raw = vec![format!("a=fmtp:102 {parameter}")];
            assert!(parse_codec_profile(&raw, 102, SectionKind::Video).is_err());
        }
    }

    #[test]
    fn session_resources_use_global_media_section_coordinates() {
        let offer = SdpOffer::new(
            fixture("firefox")
                .as_str()
                .replace(
                    "a=group:BUNDLE 0 1 2",
                    "a=group:BUNDLE audioIn videoOut data",
                )
                .replace("a=mid:0", "a=mid:audioIn")
                .replace("a=mid:1", "a=mid:videoOut")
                .replace("a=mid:2", "a=mid:data"),
        );
        let accepted =
            RtcConnection::accept(config(), offer, at(), ConnectionEntropy::new([8; 32])).unwrap();

        assert_eq!(accepted.session.inbound_media.len(), 1);
        let media = accepted.session.inbound_for_sender_index(0).unwrap();
        assert_eq!(media.sender_index, 0);
        assert_eq!(media.kind, crate::MediaKind::Audio);
        assert_eq!(media.mid.as_ref(), "audioIn");
        assert!(media.rids.is_empty());
        let sender = accepted.session.senders.first().unwrap();
        assert_eq!(sender.mid.as_ref(), "videoOut");
        assert_eq!(sender.receiver_index, 1);
        assert_eq!(Some(sender.receiver_index), Some(1));
        assert_eq!(accepted.answer.as_str().matches("\nm=").count(), 3);
    }

    #[test]
    fn acceptance_requires_candidates_before_offer_parsing() {
        assert_eq!(
            RtcConnection::accept(
                ConnectionConfig::default(),
                SdpOffer::new("not an SDP offer"),
                at(),
                ConnectionEntropy::new([7; 32]),
            )
            .err(),
            Some(AcceptError::InvalidConfiguration)
        );
    }

    #[test]
    fn local_candidates_are_converted_once_retained_and_advertised_in_order() {
        let configured = vec![
            LocalCandidate::Udp(SocketAddr::from(([192, 0, 2, 10], 5000))),
            LocalCandidate::TcpPassive(SocketAddr::from((
                "2001:db8::10".parse::<std::net::Ipv6Addr>().unwrap(),
                5001,
            ))),
            LocalCandidate::Udp(SocketAddr::from((
                "2001:db8::11".parse::<std::net::Ipv6Addr>().unwrap(),
                5002,
            ))),
            LocalCandidate::TcpPassive(SocketAddr::from(([169, 254, 1, 1], 5003))),
        ];
        let mixed_config = ConnectionConfig {
            local_candidates: configured.clone(),
            ..ConnectionConfig::default()
        };
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([8; 32]));
        let result =
            negotiate_inner(&mixed_config, &fixture("firefox"), at(), &mut entropy).unwrap();
        assert_eq!(result.facts.local_candidates.len(), configured.len());

        let advertised = result
            .answer
            .as_str()
            .lines()
            .filter_map(|line| line.strip_prefix("a=candidate:"))
            .map(|line| format!("candidate:{line}"))
            .collect::<Vec<_>>();
        let retained = result
            .facts
            .local_candidates
            .iter()
            .map(is::Candidate::to_sdp_string)
            .collect::<Vec<_>>();
        assert_eq!(advertised, retained);
        let (before_end, after_end) = result
            .answer
            .as_str()
            .split_once("a=end-of-candidates")
            .unwrap();
        assert!(before_end.contains("a=candidate:"));
        assert!(!after_end.contains("a=candidate:"));

        for (candidate, configured) in result
            .facts
            .local_candidates
            .iter()
            .zip(configured.iter().copied())
        {
            assert_eq!(candidate.kind(), is::CandidateKind::Host);
            assert_eq!(
                candidate.to_sdp_string().split_whitespace().nth(1),
                Some("1")
            );
            assert_eq!(candidate.addr(), configured.address());
            match configured {
                LocalCandidate::Udp(_) => {
                    assert_eq!(candidate.proto(), str0m::net::Protocol::Udp);
                    assert_eq!(candidate.tcptype(), None);
                }
                LocalCandidate::TcpPassive(_) => {
                    assert_eq!(candidate.proto(), str0m::net::Protocol::Tcp);
                    assert_eq!(candidate.tcptype(), Some(str0m::net::TcpType::Passive));
                }
            }
        }
        let ufrag = format!("a=ice-ufrag:{}", result.facts.local_ice.ufrag);
        let password = format!("a=ice-pwd:{}", result.facts.local_ice.password);
        assert_eq!(result.answer.as_str().matches(ufrag.as_str()).count(), 3);
        assert_eq!(result.answer.as_str().matches(password.as_str()).count(), 3);

        let tcp_only = ConnectionConfig {
            local_candidates: vec![configured[1]],
            ..ConnectionConfig::default()
        };
        let accepted = RtcConnection::accept(
            tcp_only,
            fixture("chrome"),
            at(),
            ConnectionEntropy::new([8; 32]),
        )
        .unwrap();
        assert!(accepted.answer.as_str().contains(" tcptype passive"));

        let sixteen = ConnectionConfig {
            local_candidates: (0..16)
                .map(|offset| {
                    LocalCandidate::Udp(SocketAddr::from(([192, 0, 2, 20], 6000 + offset)))
                })
                .collect(),
            ..ConnectionConfig::default()
        };
        let accepted = RtcConnection::accept(
            sixteen,
            fixture("firefox"),
            at(),
            ConnectionEntropy::new([8; 32]),
        )
        .unwrap();
        assert_eq!(
            accepted
                .answer
                .as_str()
                .lines()
                .filter(|line| line.starts_with("a=candidate:"))
                .count(),
            16
        );

        let relay_offer = SdpOffer::new(fixture("chrome").as_str().replace(
            "a=candidate:1 1 UDP 2130706431 192.0.2.1 50000 typ host",
            "a=candidate:2 1 udp 16777215 203.0.113.10 3478 typ relay raddr 192.0.2.1 rport 50000",
        ));
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([8; 32]));
        let result = negotiate_inner(&config(), &relay_offer, at(), &mut entropy).unwrap();
        assert!(
            result.facts.remote_candidates[0]
                .split_whitespace()
                .any(|field| field == "relay")
        );
    }

    #[test]
    fn incompatible_optional_extensions_are_omitted_without_weakening_structure() {
        let optional = format!("a=extmap:6/recvonly {PLAYOUT_DELAY_URI}");
        let raw = vec![optional.clone(), format!("a=extmap:1 {MID_URI}")];
        let extensions = parse_extensions(&raw, Direction::ReceiveOnly).unwrap();
        assert_eq!(extensions.len(), 1);
        assert_eq!(extensions[0].uri, MID_URI);
        for invalid in [
            format!("a=extmap:6 {MID_URI}"),
            format!("a=extmap:7 {PLAYOUT_DELAY_URI}"),
            format!("a=extmap:7/invalid {PLAYOUT_DELAY_URI}"),
            format!("a=extmap:7/recvonly/extra {PLAYOUT_DELAY_URI}"),
            format!("a=extmap:0/recvonly {PLAYOUT_DELAY_URI}"),
        ] {
            assert!(
                parse_extensions(&[optional.clone(), invalid.clone()], Direction::ReceiveOnly)
                    .is_err(),
                "{invalid}"
            );
        }
        for uri in [MID_URI, TWCC_URIS[0], TWCC_URIS[1]] {
            assert!(
                parse_extensions(
                    &[format!("a=extmap:6/recvonly {uri}")],
                    Direction::ReceiveOnly,
                )
                .is_err(),
                "{uri}"
            );
        }
    }

    #[test]
    fn firefox_unusable_playout_mapping_is_absent_from_the_answer() {
        let offer = SdpOffer::new(fixture("firefox").as_str().replace(
            "a=sendonly",
            &format!("a=sendonly\na=extmap:6/recvonly {PLAYOUT_DELAY_URI}"),
        ));
        let accepted =
            RtcConnection::accept(config(), offer, at(), ConnectionEntropy::new([10; 32])).unwrap();
        assert!(
            !accepted
                .answer
                .as_str()
                .split("m=video")
                .next()
                .unwrap()
                .contains(PLAYOUT_DELAY_URI)
        );
    }

    #[test]
    fn extension_directions_control_twcc_and_answer_serialization() {
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([9; 32]));
        let inherited =
            negotiate_inner(&config(), &fixture("firefox"), at(), &mut entropy).unwrap();
        assert!(
            inherited.facts.media[0]
                .extensions
                .iter()
                .all(|extension| extension.direction == Direction::ReceiveOnly)
        );
        assert!(
            inherited.facts.media[1]
                .extensions
                .iter()
                .all(|extension| extension.direction == Direction::SendOnly)
        );

        let base = fixture("firefox").as_str().replace(
            "a=recvonly\na=rtcp-mux\na=rtpmap:120",
            "a=sendrecv\na=rtcp-mux\na=rtpmap:120",
        );
        let direction_base = base
            .replace(
                "a=rtcp-fb:109 transport-cc",
                "a=rtcp-fb:109 transport-cc\na=rtcp-fb:109 ack ccfb",
            )
            .replace(
                "a=rtcp-fb:120 transport-cc",
                "a=rtcp-fb:120 transport-cc\na=rtcp-fb:120 ack ccfb",
            );
        for (offered, answered, expected) in [
            ("", "", Direction::Bidirectional),
            ("/sendrecv", "", Direction::Bidirectional),
            ("/sendonly", "/recvonly", Direction::ReceiveOnly),
            ("/recvonly", "/sendonly", Direction::SendOnly),
            ("/inactive", "/inactive", Direction::Inactive),
        ] {
            let offer = SdpOffer::new(direction_base.replace(
                "a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/video-dependency-descriptor",
                &format!("a=extmap:5{offered} http://www.webrtc.org/experiments/rtp-hdrext/video-dependency-descriptor"),
            ));
            let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([9; 32]));
            let result = negotiate_inner(&config(), &offer, at(), &mut entropy).unwrap();
            let extension = result.facts.media[1]
                .extensions
                .iter()
                .find(|extension| {
                    extension.uri
                        == "http://www.webrtc.org/experiments/rtp-hdrext/video-dependency-descriptor"
                })
                .unwrap();
            assert_eq!(extension.direction, expected);
            let sender = result
                .session
                .senders
                .iter()
                .find(|sender| sender.receiver_index == 1)
                .unwrap();
            let mapping = sender
                .extensions
                .iter()
                .find(|mapping| mapping.uri.as_ref() == extension.uri);
            assert_eq!(
                mapping.map(|mapping| mapping.id),
                expected.allows_send().then_some(5)
            );
            assert!(
                result.answer.as_str().contains(&format!(
                    "a=extmap:5{answered} http://www.webrtc.org/experiments/rtp-hdrext/video-dependency-descriptor"
                )),
                "offered {offered}, answered {answered}: {}",
                result.answer.as_str()
            );
        }

        for direction in ["sendonly", "inactive"] {
            let without_fallback = SdpOffer::new(base.replace(
                "a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
                &format!("a=extmap:3/{direction} http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01"),
            ));
            assert_eq!(
                RtcConnection::accept(
                    config(),
                    without_fallback,
                    at(),
                    ConnectionEntropy::new([10; 32])
                )
                .err(),
                Some(AcceptError::MissingPacketFeedback)
            );

            let with_fallback = SdpOffer::new(
                base.replace(
                    "a=rtcp-fb:109 transport-cc",
                    "a=rtcp-fb:109 transport-cc\na=rtcp-fb:109 ack ccfb",
                )
                .replace(
                    "a=rtcp-fb:120 transport-cc",
                    "a=rtcp-fb:120 transport-cc\na=rtcp-fb:120 ack ccfb",
                )
                .replace(
                    "a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
                    &format!("a=extmap:3/{direction} http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01"),
                ),
            );
            let accepted = RtcConnection::accept(
                config(),
                with_fallback,
                at(),
                ConnectionEntropy::new([10; 32]),
            )
            .unwrap();
            assert_eq!(accepted.session.feedback, Some(PacketFeedbackKind::Rfc8888));
        }

        let incompatible = SdpOffer::new(fixture("firefox").as_str().replace(
            "a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
            "a=extmap:3/sendonly http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
        ));
        assert_eq!(
            RtcConnection::accept(
                config(),
                incompatible,
                at(),
                ConnectionEntropy::new([10; 32])
            )
            .err(),
            Some(AcceptError::InvalidOffer)
        );

        let one_ineligible = SdpOffer::new(
            base.replace("a=sendonly\na=rtcp-mux", "a=recvonly\na=rtcp-mux")
                .replace(
                    "a=rtcp-fb:109 transport-cc",
                    "a=rtcp-fb:109 transport-cc\na=rtcp-fb:109 ack ccfb",
                )
                .replace(
                    "a=rtcp-fb:120 transport-cc",
                    "a=rtcp-fb:120 transport-cc\na=rtcp-fb:120 ack ccfb",
                )
                .replacen(
                    "a=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time",
                    "a=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time\na=extmap:3/inactive http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
                    1,
                ),
        );
        let accepted = RtcConnection::accept(
            config(),
            one_ineligible,
            at(),
            ConnectionEntropy::new([10; 32]),
        )
        .unwrap();
        assert_eq!(accepted.session.feedback, Some(PacketFeedbackKind::Rfc8888));

        let no_active_rtp = SdpOffer::new(
            fixture("chrome")
                .as_str()
                .replace("a=sendonly", "a=inactive"),
        );
        assert_eq!(
            RtcConnection::accept(
                config(),
                no_active_rtp,
                at(),
                ConnectionEntropy::new([10; 32])
            )
            .err(),
            Some(AcceptError::MissingPacketFeedback)
        );

        let inactive_inheritance = SdpOffer::new(fixture("firefox").as_str().replacen(
            "a=sendonly",
            "a=inactive",
            1,
        ));
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([10; 32]));
        let result = negotiate_inner(&config(), &inactive_inheritance, at(), &mut entropy).unwrap();
        assert_eq!(
            result.facts.media[0].extensions[0].direction,
            Direction::Bidirectional
        );
    }

    #[test]
    fn sim_ranks_are_a_permutation_of_primaries_not_repair_sources() {
        let parse = |topology: &str| {
            let raw = format!(
                "a=ssrc:11\na=ssrc:22\na=ssrc:33\na=ssrc-group:SIM {topology}\na=ssrc-group:FID 11 22"
            );
            parse_ssrcs(
                &raw.lines().map(String::from).collect::<Vec<_>>(),
                SectionKind::Video,
            )
        };
        assert_eq!(parse("33 11").unwrap().0, [33, 11, 22]);
        for invalid in [
            "11 22",
            "11 11",
            "33 11 22",
            "33 11\na=ssrc-group:SIM 11 33",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn inbound_rids_preserve_send_topology_order_and_paused_alternatives() {
        let raw = [
            "a=rid:f send",
            "a=rid:q send",
            "a=rid:h send",
            "a=rid:remote recv",
            "a=simulcast:recv remote send q;~h,f",
        ]
        .map(str::to_owned);
        let chosen = |lines: &[String]| {
            select_rids(inbound_rids(lines).unwrap(), None)
                .unwrap()
                .into_vec()
                .into_iter()
                .map(|rid| rid.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(chosen(&raw), ["q", "f"]);
        assert_eq!(chosen(&raw[..4]), ["f", "q", "h"]);
        assert!(inbound_rids(&raw[3..4]).unwrap().is_empty());
    }

    #[test]
    fn inbound_simulcast_rejects_undeclared_and_wrong_direction_rids() {
        for topology in [
            "q;phantom",
            "q;remote",
            "q;",
            "~~q",
            "q;q",
            "q,~q",
            "q send q",
        ] {
            let raw = vec![
                "a=rid:q send".to_owned(),
                "a=rid:remote recv".to_owned(),
                format!("a=simulcast:send {topology}"),
            ];
            assert!(inbound_rids(&raw).is_err(), "{topology}");
        }
        let raw = (0..=MAX_RIDS)
            .map(|index| format!("a=rid:r{index} send"))
            .collect::<Vec<_>>();
        assert!(inbound_rids(&raw).is_err());
    }

    #[test]
    fn rid_and_every_simulcast_direction_group_are_inverted_by_syntax() {
        let chrome = RtcConnection::accept(
            config(),
            fixture("chrome"),
            at(),
            ConnectionEntropy::new([11; 32]),
        )
        .unwrap();
        assert!(chrome.answer.as_str().contains("a=rid:q recv"));
        assert!(chrome.answer.as_str().contains("a=simulcast:recv q;h;f"));
        let video = chrome
            .session
            .inbound_media
            .iter()
            .find(|media| media.kind == crate::MediaKind::Video)
            .unwrap();
        assert_eq!(
            video.rids.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
            ["q", "h", "f"]
        );
        assert_eq!(video.primary_ssrcs.as_ref(), [11_111_111]);

        let firefox = fixture("firefox");
        let two_directions = SdpOffer::new(
            firefox
                .as_str()
                .replace("a=recvonly", "a=sendrecv")
                .replace("a=rid:low recv", "a=rid:sender_recv recv max-width=1280")
                .replace("a=rid:high recv", "a=rid:receiver_send send max-width=640")
                .replace(
                    "a=simulcast:recv low;high",
                    "a=simulcast:recv sender_recv send ~receiver_send",
                ),
        );
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([12; 32]));
        let accepted = negotiate_inner(&config(), &two_directions, at(), &mut entropy).unwrap();
        let receiving = accepted.facts.ingress_media();
        let video = receiving
            .iter()
            .find(|media| media.kind == crate::MediaKind::Video)
            .unwrap();
        assert_eq!(
            video.rids.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
            ["receiver_send"]
        );
        assert!(
            accepted
                .answer
                .as_str()
                .contains("a=rid:sender_recv send max-width=1280")
        );
        assert!(
            accepted
                .answer
                .as_str()
                .contains("a=rid:receiver_send recv max-width=640")
        );
        assert!(
            accepted
                .answer
                .as_str()
                .contains("a=simulcast:send sender_recv recv ~receiver_send")
        );
    }

    #[test]
    fn deterministic_entropy_produces_deterministic_secret_safe_answers() {
        let first_result = RtcConnection::accept(
            config(),
            fixture("chrome"),
            at(),
            ConnectionEntropy::new([11; 32]),
        );
        let first = match first_result {
            Ok(accepted) => accepted,
            Err(error) => panic!("first acceptance failed: {error}"),
        };
        let second_result = RtcConnection::accept(
            config(),
            fixture("chrome"),
            at(),
            ConnectionEntropy::new([11; 32]),
        );
        let second = match second_result {
            Ok(accepted) => accepted,
            Err(error) => panic!("second acceptance failed: {error}"),
        };
        let different_result = RtcConnection::accept(
            config(),
            fixture("chrome"),
            at(),
            ConnectionEntropy::new([12; 32]),
        );
        let different = match different_result {
            Ok(accepted) => accepted,
            Err(error) => panic!("different-entropy acceptance failed: {error}"),
        };
        assert_eq!(first.answer, second.answer);
        assert_ne!(first.answer, different.answer);
        assert!(!format!("{:?}", first.answer).contains("ice-pwd"));
        assert!(!format!("{:?}", fixture("chrome")).contains("chromeufrag"));
    }

    #[test]
    fn feedback_modes_and_twcc_extension_directions_are_independent() {
        for (offered, outbound, inbound, extension_direction) in [
            (
                "sendonly",
                PacketFeedbackKind::Rfc8888,
                PacketFeedbackKind::TransportWide,
                Direction::ReceiveOnly,
            ),
            (
                "recvonly",
                PacketFeedbackKind::TransportWide,
                PacketFeedbackKind::Rfc8888,
                Direction::SendOnly,
            ),
        ] {
            let offer = SdpOffer::new(
                fixture("chrome")
                    .as_str()
                    .replace("a=sendonly", "a=sendrecv")
                    .replace(
                        "a=rtcp-fb:111 transport-cc",
                        "a=rtcp-fb:111 transport-cc\na=rtcp-fb:111 ack ccfb",
                    )
                    .replace(
                        "a=rtcp-fb:102 transport-cc",
                        "a=rtcp-fb:102 transport-cc\na=rtcp-fb:102 ack ccfb",
                    )
                    .replace("a=extmap:3 ", &format!("a=extmap:3/{offered} "))
                    .replace("a=extmap:4 ", &format!("a=extmap:4/{offered} ")),
            );
            let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([9; 32]));
            let negotiated = negotiate_inner(&config(), &offer, at(), &mut entropy).unwrap();
            assert_eq!(negotiated.facts.feedback(), Some(outbound));
            assert_eq!(negotiated.facts.inbound_feedback(), Some(inbound));
            let extensions = negotiated
                .facts
                .media
                .iter()
                .flat_map(|media| media.extensions.iter())
                .filter(|extension| TWCC_URIS.contains(&extension.uri.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(extensions.len(), 2);
            assert!(
                extensions
                    .iter()
                    .all(|extension| extension.direction == extension_direction)
            );
            assert!(
                negotiated
                    .answer
                    .as_str()
                    .contains("a=rtcp-fb:102 transport-cc")
            );
            assert!(
                negotiated
                    .answer
                    .as_str()
                    .contains("a=rtcp-fb:102 ack ccfb")
            );
            assert!(negotiated.answer.as_str().contains(&format!(
                "a=extmap:4/{} ",
                if offered == "sendonly" {
                    "recvonly"
                } else {
                    "sendonly"
                }
            )));
        }
    }

    #[test]
    fn feedback_selection_prefers_twcc_then_rfc8888() {
        let source = fixture("firefox");
        let both = SdpOffer::new(source.as_str().replace(
            "a=rtcp-fb:120 transport-cc",
            "a=rtcp-fb:120 transport-cc\r\na=rtcp-fb:120 ack ccfb\r\na=rtcp-fb:* ccm tmmbr",
        ));
        let both_result =
            RtcConnection::accept(config(), both, at(), ConnectionEntropy::new([1; 32]));
        let accepted = match both_result {
            Ok(accepted) => accepted,
            Err(error) => panic!("both modes failed: {error}"),
        };
        assert_eq!(
            accepted.session.feedback,
            Some(PacketFeedbackKind::TransportWide)
        );
        assert!(!accepted.answer.as_str().contains("ack ccfb"));
        assert!(!accepted.answer.as_str().contains("tmmbr"));
        let rfc = SdpOffer::new(
            source
                .as_str()
                .replace("a=rtcp-fb:120 transport-cc", "a=rtcp-fb:120 ack ccfb"),
        );
        let rfc_result =
            RtcConnection::accept(config(), rfc, at(), ConnectionEntropy::new([2; 32]));
        let accepted = match rfc_result {
            Ok(accepted) => accepted,
            Err(error) => panic!("RFC 8888 failed: {error}"),
        };
        assert_eq!(accepted.session.feedback, Some(PacketFeedbackKind::Rfc8888));
        assert!(accepted.answer.as_str().contains("a=rtcp-fb:120 ack ccfb"));
        assert!(!accepted.answer.as_str().contains("transport-cc"));
    }

    #[test]
    fn rfc8888_uses_standard_ack_feedback_including_wildcard() {
        let source = fixture("firefox");
        let accept = |feedback: &str| {
            RtcConnection::accept(
                config(),
                SdpOffer::new(
                    source
                        .as_str()
                        .replace("a=rtcp-fb:120 transport-cc", feedback),
                ),
                at(),
                ConnectionEntropy::new([2; 32]),
            )
        };
        let accepted = accept("a=rtcp-fb:* ack ccfb").expect("standard wildcard CCFB");
        assert_eq!(accepted.session.feedback, Some(PacketFeedbackKind::Rfc8888));
        assert!(accepted.answer.as_str().contains("a=rtcp-fb:* ack ccfb"));
        for invalid in ["a=rtcp-fb:120 ccfb", "a=rtcp-fb:120 ack ccfb extra"] {
            assert_eq!(
                accept(invalid).err(),
                Some(AcceptError::MissingPacketFeedback)
            );
        }
    }

    #[test]
    fn rejected_video_preserves_dynamic_payload_mappings() {
        let source = fixture("chrome");
        assert!(source.as_str().contains("m=video 9 "));
        let offer = SdpOffer::new(source.as_str().replace("m=video 9 ", "m=video 0 "));
        let accepted =
            RtcConnection::accept(config(), offer, at(), ConnectionEntropy::new([14; 32]))
                .expect("a rejected media section is a valid initial offer");
        let answer = accepted.answer.as_str();
        assert!(answer.contains("m=video 0 UDP/TLS/RTP/SAVPF 102 121"));
        assert!(answer.contains("a=rtpmap:102"));
        assert!(answer.contains("a=rtpmap:121"));
        Sdp::parse(answer).expect("the answer retains mappings for rejected dynamic payloads");
    }

    #[test]
    fn accepts_zero_port_bundle_only_sections() {
        let offer = SdpOffer::new(fixture("firefox").as_str().replace(
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\nc=IN IP4 0.0.0.0",
            "m=application 0 UDP/DTLS/SCTP webrtc-datachannel\nc=IN IP4 0.0.0.0\na=bundle-only",
        ));
        let accepted =
            RtcConnection::accept(config(), offer, at(), ConnectionEntropy::new([13; 32]))
                .expect("BUNDLE-only sections use the shared transport despite port zero");
        assert!(
            accepted
                .answer
                .as_str()
                .contains("m=application 9 UDP/DTLS/SCTP webrtc-datachannel")
        );
    }

    #[test]
    fn rejects_missing_feedback_and_transport_requirements() {
        let source = fixture("firefox");
        let chrome = fixture("chrome");
        let no_feedback = SdpOffer::new(
            chrome
                .as_str()
                .lines()
                .filter(|line| !line.starts_with("a=rtcp-fb:"))
                .map(|line| {
                    if line == "a=sendonly" {
                        "a=recvonly"
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\r\n")
                + "\r\n",
        );
        assert_eq!(
            RtcConnection::accept(config(), no_feedback, at(), ConnectionEntropy::new([3; 32]))
                .err(),
            Some(AcceptError::MissingPacketFeedback)
        );
        let no_bundle = SdpOffer::new(source.as_str().replace("a=group:BUNDLE 0 1 2", ""));
        assert!(matches!(
            RtcConnection::accept(config(), no_bundle, at(), ConnectionEntropy::new([3; 32])),
            Err(AcceptError::InvalidOffer)
        ));
        let remote_lite = SdpOffer::new(
            source
                .as_str()
                .replace("a=setup:actpass", "a=setup:actpass\r\na=ice-lite"),
        );
        assert!(matches!(
            RtcConnection::accept(config(), remote_lite, at(), ConnectionEntropy::new([3; 32])),
            Err(AcceptError::UnsupportedSessionProfile)
        ));
    }

    #[test]
    fn input_bounds_are_enforced() {
        let oversized = SdpOffer::new("x".repeat(MAX_SDP_BYTES + 1));
        assert!(matches!(
            RtcConnection::accept(config(), oversized, at(), ConnectionEntropy::new([0; 32])),
            Err(AcceptError::SessionLimitExceeded)
        ));
    }

    #[test]
    fn rejects_missing_rtcp_mux_and_dtls_fingerprint() {
        let source = fixture("chrome");
        let no_mux = SdpOffer::new(source.as_str().replacen("a=rtcp-mux", "", 1));
        assert_eq!(
            RtcConnection::accept(config(), no_mux, at(), ConnectionEntropy::new([4; 32])).err(),
            Some(AcceptError::InvalidOffer)
        );
        let no_fingerprint = SdpOffer::new(
            source
                .as_str()
                .replace("a=fingerprint:sha-256 01:02:03:04:05:06:07:08:09:0a:0b:0c:0d:0e:0f:10:11:12:13:14:15:16:17:18:19:1a:1b:1c:1d:1e:1f:20", ""),
        );
        assert_eq!(
            RtcConnection::accept(
                config(),
                no_fingerprint,
                at(),
                ConnectionEntropy::new([4; 32])
            )
            .err(),
            Some(AcceptError::InvalidOffer)
        );
    }

    #[test]
    fn immutable_facts_retain_sctp_and_selected_limits() {
        let mut config = config();
        config.limits.max_inbound_data_message_bytes = 192 * 1024;
        let mut entropy = EntropyConsumer::new(ConnectionEntropy::new([5; 32]));
        let result = match negotiate_inner(&config, &fixture("firefox"), at(), &mut entropy) {
            Ok(result) => result,
            Err(error) => panic!("firefox negotiation failed: {error:?}"),
        };
        let Some(sctp) = result
            .facts
            .media
            .iter()
            .find_map(|section| section.sctp.as_ref())
        else {
            panic!("SCTP facts missing");
        };
        assert_eq!(sctp.port, 5000);
        assert_eq!(sctp.max_message_size, Some(65_536));
        assert!(!sctp.unlimited_message_size);
        assert_eq!(
            result
                .answer
                .as_str()
                .lines()
                .filter(|line| line.starts_with("a=max-message-size:"))
                .collect::<Vec<_>>(),
            ["a=max-message-size:196608"]
        );
        let offer = fixture("firefox");
        let parsed = Sdp::parse(offer.as_str()).unwrap();
        let application = parsed.media_lines.last().unwrap();
        for (attribute, maximum, unlimited) in [
            (None, None, false),
            (Some("a=max-message-size:0"), None, true),
            (Some("a=max-message-size:1"), Some(1), false),
            (Some("a=max-message-size:65536"), Some(65_536), false),
        ] {
            let mut raw = vec![
                "m=application 9 UDP/DTLS/SCTP webrtc-datachannel".to_owned(),
                "a=sctp-port:5000".to_owned(),
            ];
            if let Some(attribute) = attribute {
                raw.push(attribute.to_owned());
            }
            let facts = parse_sctp(application, &raw, SectionKind::Application, false)
                .unwrap()
                .unwrap();
            assert_eq!(facts.max_message_size, maximum);
            assert_eq!(facts.unlimited_message_size, unlimited);
        }
        assert_eq!(result.facts.limits, config.limits);
        assert_eq!(
            result.facts.feedback,
            Some(PacketFeedbackKind::TransportWide)
        );
        assert!(!result.facts.dtls_identity.certificate.is_empty());
        assert!(!result.facts.dtls_identity.private_key.is_empty());
        let expected = Sha256::digest(&result.facts.dtls_identity.certificate);
        let expected: &[u8] = expected.as_ref();
        assert_eq!(result.facts.local_fingerprint.value.as_ref(), expected);
    }
}
