use crate::control::ufrag::IceCredentials;
use crate::media::{Direction, MediaKind, Mid};
use crate::participant::EndpointRtc;
use pulsebeam_proto::native_lite::{AssociationRole, ControlBinding, UdpAssociation};
use pulsebeam_rtc::{
    AcceptError, AcceptedConnection, ConnectionConfig, ConnectionEntropy, LocalCandidate,
    LocalIceCredentials, MediaSectionKind, OfferedMediaSection, RtcConnection, SdpOffer,
    SessionInfo, UdpRtpBootstrap, UdpRtpControl, UdpRtpParameters, UdpRtpRole, ValidatedOffer,
};
use pulsebeam_runtime::rand::RngCore;
use pulsebeam_runtime::time::Instant;

pub const MAX_RECV_VIDEO_SLOTS: usize = 32;
pub const MAX_RECV_AUDIO_SLOTS: usize = 32;
pub const MAX_SEND_VIDEO_SLOTS: usize = 32;
pub const MAX_SEND_AUDIO_SLOTS: usize = 32;
pub const MAX_DATA_CHANNELS: usize = 1;

#[derive(Debug)]
pub enum MediaType {
    Video,
    Audio,
    Application,
}

impl std::fmt::Display for MediaType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Application => "application",
        })
    }
}

#[derive(thiserror::Error, Debug)]
pub enum NegotiatorError {
    #[error("invalid SDP offer: {0}")]
    InvalidOffer(String),
    #[error("RTC negotiation failed: {0}")]
    Rtc(AcceptError),
    #[error("RTC initialization failed: {0}")]
    Initialization(AcceptError),
    #[error("{0} {1} slots limit exceeded (max {2})")]
    SlotsLimit(MediaType, Direction, usize),
    #[error("SendRecv or inactive direction is not supported for {0}")]
    DirectionNotSupported(MediaType),
    #[error("negotiated media resources are inconsistent")]
    InvalidResources,
}

impl NegotiatorError {
    pub(super) fn from_accept(error: AcceptError) -> Self {
        match error {
            AcceptError::InvalidOffer => Self::InvalidOffer(error.to_string()),
            AcceptError::UnsupportedSessionProfile
            | AcceptError::MissingPacketFeedback
            | AcceptError::NoMatchingCodec
            | AcceptError::CapabilityConflict
            | AcceptError::SessionLimitExceeded => Self::Rtc(error),
            _ => Self::Initialization(error),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NegotiatedMedia {
    pub media_index: u32,
    pub mid: Mid,
    pub kind: MediaKind,
    pub direction: Direction,
    pub(crate) publish_audio: Option<Box<pulsebeam_proto::state::CodecFormat>>,
    pub(crate) publish_name: Option<crate::entity::TrackId>,
    pub(crate) receive_publication: Option<crate::entity::PublicationKey>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct WhepBinding {
    pub room: crate::entity::ProjectRoomKey,
    pub publication: crate::entity::PublicationKey,
    pub lifetime: crate::keys::PublicationLifetime,
}

#[derive(Debug)]
pub struct NegotiatedResources {
    pub(crate) whep_video: Option<Box<crate::track::Track>>,
    media: Vec<NegotiatedMedia>,
    pub(crate) web_resource_channel: Option<pulsebeam_rtc::DataChannelInstallation>,
    pub(crate) native_handoff: Option<super::native::handoff::EndpointHandoff>,
}

impl NegotiatedResources {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            media: Vec::new(),
            web_resource_channel: None,
            whep_video: None,
            native_handoff: None,
        }
    }
    pub fn media(&self, mid: Mid) -> Option<&NegotiatedMedia> {
        self.media.iter().find(|media| media.mid == mid)
    }
    pub(crate) fn media_sections(&self) -> &[NegotiatedMedia] {
        &self.media
    }

    pub(crate) fn name_whip_tracks(
        &mut self,
        session: &SessionInfo,
        overrides: &super::sdp::MediaTracks<crate::entity::TrackId>,
    ) -> Result<(), NegotiatorError> {
        if self.media.is_empty()
            || overrides
                .iter()
                .any(|(kind, _)| !self.media.iter().any(|media| media.kind == kind))
        {
            return Err(NegotiatorError::InvalidResources);
        }
        for media in &mut self.media {
            if media.direction != Direction::RecvOnly {
                return Err(NegotiatorError::InvalidResources);
            }
            let section = session
                .offered_media
                .iter()
                .find(|section| section.media_index == media.media_index)
                .ok_or(NegotiatorError::InvalidResources)?;
            let inbound = session
                .inbound_for_sender_index(media.media_index)
                .ok_or(NegotiatorError::InvalidResources)?;
            if inbound.rids.len() > 1 || inbound.primary_ssrcs.len() > 1 {
                return Err(NegotiatorError::InvalidResources);
            }

            media.publish_name = Some(match overrides.get(media.kind) {
                Some(name) => *name,
                None => crate::entity::TrackId::new(&section.mid)
                    .map_err(|_| NegotiatorError::InvalidResources)?,
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn bind_fixture_receiver(&mut self, publication: crate::entity::PublicationKey) {
        let [media] = self.media.as_mut_slice() else {
            panic!("fixture needs one receiver");
        };
        assert_eq!(media.direction, Direction::SendOnly);
        media.receive_publication = Some(publication);
    }

    pub(super) fn bind_whep(
        &mut self,
        bindings: &super::sdp::MediaTracks<WhepBinding>,
    ) -> Result<(), NegotiatorError> {
        if self.media.is_empty() || bindings.iter().count() != self.media.len() {
            return Err(NegotiatorError::InvalidResources);
        }
        for media in &mut self.media {
            if media.direction != Direction::SendOnly {
                return Err(NegotiatorError::InvalidResources);
            }
            media.receive_publication = Some(
                bindings
                    .get(media.kind)
                    .ok_or(NegotiatorError::InvalidResources)?
                    .publication,
            );
        }
        Ok(())
    }

    pub(super) fn publications_allowed(
        &self,
        profile: super::controller::SignalingProtocol,
        permissions: &super::permissions::ResourcePermissions,
    ) -> bool {
        use super::controller::SignalingProtocol;
        use pulsebeam_core::auth::grants::{Action, TrackKind};
        match profile {
            SignalingProtocol::State => true,
            SignalingProtocol::Whep => self
                .media
                .iter()
                .all(|media| media.direction == Direction::SendOnly),
            SignalingProtocol::Whip => self.media.iter().all(|media| {
                if media.direction != Direction::RecvOnly {
                    return false;
                }
                let kind = match media.kind {
                    MediaKind::Audio => TrackKind::Audio,
                    MediaKind::Video => TrackKind::Video,
                    MediaKind::Data | MediaKind::Control => return false,
                };
                media.publish_name.is_some_and(|id| {
                    permissions.allows(Action::Publish, None, Some(kind), Some(id.as_str()))
                })
            }),
        }
    }
    pub(crate) fn without_bootstrap_media(mut self) -> Self {
        self.media.clear();
        self
    }
    #[cfg(test)]
    fn as_slice(&self) -> &[NegotiatedMedia] {
        &self.media
    }
}

pub struct Negotiator {
    candidates: Vec<LocalCandidate>,
    #[cfg(test)]
    pub(crate) limits: pulsebeam_rtc::ConnectionLimits,
}

impl Negotiator {
    pub fn new(candidates: Vec<LocalCandidate>) -> Self {
        Self {
            candidates,
            #[cfg(test)]
            limits: Default::default(),
        }
    }

    pub(super) fn parse_offer(offer: String) -> Result<ValidatedOffer, NegotiatorError> {
        Self::parse_offer_with_audio_template(offer, false)
    }

    pub(super) fn parse_native_web_offer(offer: String) -> Result<ValidatedOffer, NegotiatorError> {
        Self::parse_offer_with_audio_template(offer, true)
    }

    fn parse_offer_with_audio_template(
        offer: String,
        allow_audio_template: bool,
    ) -> Result<ValidatedOffer, NegotiatorError> {
        let offer =
            ValidatedOffer::parse(SdpOffer::new(offer)).map_err(NegotiatorError::from_accept)?;
        Self::enforce_media_lines(offer.media(), allow_audio_template)?;
        Ok(offer)
    }

    #[cfg(test)]
    pub(crate) fn create_answer(
        &mut self,
        offer: String,
        creds: IceCredentials,
        at: Instant,
        rtp_capabilities: Option<pulsebeam_rtc::RtpCapabilities>,
    ) -> Result<(AcceptedConnection, String, NegotiatedResources), NegotiatorError> {
        self.answer_validated(Self::parse_offer(offer)?, creds, at, rtp_capabilities)
    }

    pub(super) fn answer_validated(
        &mut self,
        offer: ValidatedOffer,
        creds: IceCredentials,
        at: Instant,
        rtp_capabilities: Option<pulsebeam_rtc::RtpCapabilities>,
    ) -> Result<(AcceptedConnection, String, NegotiatedResources), NegotiatorError> {
        let credentials = LocalIceCredentials::new(creds.ufrag, creds.pass)
            .map_err(NegotiatorError::Initialization)?;
        let mut seed = [0; 32];
        pulsebeam_runtime::rand::os_rng().fill_bytes(&mut seed);
        #[cfg(test)]
        let limits = self.limits;
        #[cfg(not(test))]
        let limits = pulsebeam_rtc::ConnectionLimits::default();
        let publishing = rtp_capabilities.is_none()
            && offer
                .media()
                .iter()
                .any(|media| Direction::from(media.direction) == Direction::RecvOnly);
        let offer = if publishing {
            offer.with_single_codec(|codec, fmtp| super::sdp::offered_format(codec, fmtp).is_some())
        } else {
            offer
        };
        let accepted = RtcConnection::accept_validated(
            ConnectionConfig {
                local_candidates: self.candidates.clone(),
                local_ice_credentials: Some(credentials),
                limits: pulsebeam_rtc::ConnectionLimits {
                    max_inbound_data_message_bytes:
                        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES.into(),
                    ..limits
                },
                rtp_capabilities,
            },
            &offer,
            at.into(),
            ConnectionEntropy::new(seed),
        )
        .map_err(NegotiatorError::from_accept)?;
        let mut resources = Self::negotiated_resources(&accepted.session)?;
        if publishing {
            for media in &mut resources.media {
                if media.kind != MediaKind::Audio || media.direction != Direction::RecvOnly {
                    continue;
                }
                let inbound = accepted
                    .session
                    .inbound_for_sender_index(media.media_index)
                    .ok_or(NegotiatorError::InvalidResources)?;
                let [codec] = inbound.codecs.as_ref() else {
                    return Err(NegotiatorError::InvalidResources);
                };
                let fmtp = offer
                    .codec_fmtp(media.media_index, codec.payload_type)
                    .map_err(NegotiatorError::from_accept)?;
                let format = super::sdp::offered_format(*codec, fmtp)
                    .ok_or(NegotiatorError::InvalidResources)?;
                media.publish_audio = Some(Box::new(format));
            }
        }
        let answer = accepted.answer.as_str().to_owned();
        Ok((accepted, answer, resources))
    }

    pub(super) fn answer_lite(
        &self,
        offer: UdpAssociation,
        creds: IceCredentials,
        at: Instant,
        capabilities: pulsebeam_rtc::RtpCapabilities,
    ) -> Result<
        (
            EndpointRtc,
            UdpAssociation,
            ControlBinding,
            NegotiatedResources,
        ),
        NegotiatorError,
    > {
        if offer.role() != AssociationRole::Client {
            return Err(NegotiatorError::InvalidOffer("invalid Lite role".into()));
        }
        let (ufrag, password, fingerprint, candidates) = offer.into_parameters();
        let peer = UdpRtpParameters {
            ice: LocalIceCredentials::new(ufrag, password).map_err(|_| {
                NegotiatorError::InvalidOffer("invalid Lite ICE credentials".into())
            })?,
            candidates,
            fingerprint,
        };
        let local_credentials = LocalIceCredentials::new(creds.ufrag, creds.pass)
            .map_err(NegotiatorError::Initialization)?;
        let local_candidates = self
            .candidates
            .iter()
            .filter_map(|candidate| match *candidate {
                LocalCandidate::Udp(addr) => Some(addr),
                LocalCandidate::TcpPassive(_) => None,
            })
            .collect();
        let mut rng = pulsebeam_runtime::rand::os_rng();
        let mut seed = [0; 32];
        rng.fill_bytes(&mut seed);
        let bootstrap = UdpRtpBootstrap::prepare(
            local_candidates,
            Some(local_credentials),
            Default::default(),
            ConnectionEntropy::new(seed),
        )
        .map_err(NegotiatorError::Initialization)?;
        let local = bootstrap.parameters();
        let answer = UdpAssociation::new(
            AssociationRole::Edge,
            local.ice.ufrag().to_owned(),
            local.ice.password().to_owned(),
            local.fingerprint,
            local.candidates.clone(),
        )
        .map_err(|_| NegotiatorError::InvalidResources)?;
        let mut ssrcs = [0; 4];
        let mut used = std::collections::BTreeSet::new();
        for ssrc in &mut ssrcs {
            *ssrc = (0..8)
                .map(|_| rng.next_u32())
                .find(|value| *value != 0 && used.insert(*value))
                .ok_or(NegotiatorError::InvalidResources)?;
        }
        let [client_primary, client_repair, edge_primary, edge_repair] = ssrcs;
        let control = ControlBinding {
            client: [client_primary, client_repair],
            edge: [edge_primary, edge_repair],
            payload_type: ControlBinding::PRIMARY_PT,
            repair_payload_type: ControlBinding::REPAIR_PT,
            mid_extension_id: super::rtp::lite::MID_EXTENSION_ID,
        };
        let connection = bootstrap
            .connect_with_control(
                peer,
                UdpRtpRole::Edge,
                capabilities,
                UdpRtpControl {
                    client: control.client,
                    edge: control.edge,
                    payload_type: control.payload_type,
                    repair_payload_type: control.repair_payload_type,
                    mid_extension_id: control.mid_extension_id,
                },
                at.into(),
            )
            .map_err(|error| match error {
                AcceptError::InvalidConfiguration => {
                    NegotiatorError::InvalidOffer("invalid Lite association".into())
                }
                other => NegotiatorError::from_accept(other),
            })?;
        Ok((
            connection.into(),
            answer,
            control,
            NegotiatedResources {
                media: Vec::new(),
                web_resource_channel: None,
                whep_video: None,
                native_handoff: None,
            },
        ))
    }

    fn negotiated_resources(session: &SessionInfo) -> Result<NegotiatedResources, NegotiatorError> {
        let mut media = Vec::new();
        for section in session
            .offered_media
            .iter()
            .filter(|section| !section.disabled)
        {
            let kind = match section.kind {
                MediaSectionKind::Audio => MediaKind::Audio,
                MediaSectionKind::Video => MediaKind::Video,
                MediaSectionKind::Application => continue,
            };
            let direction = Direction::from(section.direction);
            if kind == MediaKind::Audio && direction == Direction::Inactive {
                continue;
            }
            if !matches!(direction, Direction::SendOnly | Direction::RecvOnly) {
                return Err(NegotiatorError::InvalidResources);
            }
            let mid = Mid::new(&section.mid).map_err(|_| NegotiatorError::InvalidResources)?;
            if session
                .inbound_media
                .iter()
                .filter(|info| info.mid == section.mid)
                .any(|info| {
                    info.rids
                        .iter()
                        .any(|rid| crate::media::Rid::new(rid).is_err())
                })
            {
                return Err(NegotiatorError::InvalidResources);
            }
            if media
                .iter()
                .any(|resource: &NegotiatedMedia| resource.mid == mid)
            {
                return Err(NegotiatorError::InvalidResources);
            }
            let accepted = match direction {
                Direction::RecvOnly => session.inbound_media.iter().any(|value| {
                    value.sender_index == section.media_index
                        && value.mid == section.mid
                        && value.kind == kind
                }),
                Direction::SendOnly => session.senders.iter().any(|value| {
                    value.receiver_index == section.media_index
                        && value.mid == section.mid
                        && value.kind == kind
                }),
                _ => false,
            };
            if !accepted {
                return Err(NegotiatorError::InvalidResources);
            }
            media.push(NegotiatedMedia {
                media_index: section.media_index,
                mid,
                kind,
                direction,
                publish_audio: None,
                publish_name: None,
                receive_publication: None,
            });
        }
        Ok(NegotiatedResources {
            media,
            web_resource_channel: None,
            whep_video: None,
            native_handoff: None,
        })
    }

    fn enforce_media_lines(
        media: &[OfferedMediaSection],
        allow_audio_template: bool,
    ) -> Result<(), NegotiatorError> {
        let (mut video_recv, mut video_send, mut audio_recv, mut audio_send, mut application) =
            (0usize, 0usize, 0usize, 0usize, 0usize);
        let mut audio_template = false;
        for section in media.iter().filter(|section| !section.disabled) {
            let dir = Direction::from(section.direction);
            if allow_audio_template
                && section.kind == MediaSectionKind::Audio
                && dir == Direction::Inactive
                && !std::mem::replace(&mut audio_template, true)
            {
                continue;
            }
            if matches!(dir, Direction::SendRecv | Direction::Inactive)
                && section.kind != MediaSectionKind::Application
            {
                return Err(NegotiatorError::DirectionNotSupported(match section.kind {
                    MediaSectionKind::Audio => MediaType::Audio,
                    _ => MediaType::Video,
                }));
            }
            let (count, limit, kind, offered_direction) = match (section.kind, dir) {
                (MediaSectionKind::Video, Direction::RecvOnly) => (
                    &mut video_recv,
                    MAX_RECV_VIDEO_SLOTS,
                    MediaType::Video,
                    Direction::SendOnly,
                ),
                (MediaSectionKind::Video, Direction::SendOnly) => (
                    &mut video_send,
                    MAX_SEND_VIDEO_SLOTS,
                    MediaType::Video,
                    Direction::RecvOnly,
                ),
                (MediaSectionKind::Audio, Direction::RecvOnly) => (
                    &mut audio_recv,
                    MAX_RECV_AUDIO_SLOTS,
                    MediaType::Audio,
                    Direction::SendOnly,
                ),
                (MediaSectionKind::Audio, Direction::SendOnly) => (
                    &mut audio_send,
                    MAX_SEND_AUDIO_SLOTS,
                    MediaType::Audio,
                    Direction::RecvOnly,
                ),
                (MediaSectionKind::Application, _) => (
                    &mut application,
                    MAX_DATA_CHANNELS,
                    MediaType::Application,
                    dir,
                ),
                _ => return Err(NegotiatorError::InvalidResources),
            };
            *count = count.saturating_add(1);
            if *count > limit {
                return Err(NegotiatorError::SlotsLimit(kind, offered_direction, limit));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn application_only_test_connection() -> AcceptedConnection {
    application_only_test_pair().0
}

#[cfg(test)]
pub(crate) fn application_only_test_connection_and_offer() -> (AcceptedConnection, String) {
    let (connection, _, _, offer) = application_only_test_pair();
    (connection, offer)
}

#[cfg(test)]
pub(crate) fn application_only_test_connection_and_binding()
-> (AcceptedConnection, NegotiatedResources, Vec<u8>) {
    let (accepted, resources, mut peer, _) = application_only_test_pair();
    let binding = (0..64)
        .find_map(|_| match peer.poll_output().unwrap() {
            str0m::Output::Transmit(tx) => {
                assert_eq!(tx.source, "127.0.0.1:5000".parse().unwrap());
                assert_eq!(tx.destination, "127.0.0.1:6000".parse().unwrap());
                Some(tx.contents.to_vec())
            }
            str0m::Output::Timeout(at) => {
                peer.handle_input(str0m::Input::Timeout(at)).unwrap();
                None
            }
            _ => None,
        })
        .expect("native peer must emit its ICE binding request");
    (accepted, resources, binding)
}

#[cfg(test)]
fn application_only_test_pair() -> (AcceptedConnection, NegotiatedResources, str0m::Rtc, String) {
    let mut peer = str0m::RtcConfig::new().build(std::time::Instant::now());
    peer.add_local_candidate(
        str0m::Candidate::builder()
            .udp()
            .host("127.0.0.1:5000".parse().unwrap())
            .build()
            .unwrap(),
    );
    let mut changes = peer.sdp_api();
    changes.add_channel("test".to_owned());
    let (offer, pending) = changes.apply().unwrap();
    let offer = offer.to_sdp_string();
    let local = "127.0.0.1:6000".parse().unwrap();
    let (accepted, answer, resources) = Negotiator::new(vec![
        LocalCandidate::Udp(local),
        LocalCandidate::TcpPassive(local),
    ])
    .create_answer(
        offer.clone(),
        crate::control::ufrag::test_credentials(),
        Instant::now(),
        None,
    )
    .unwrap();
    peer.sdp_api()
        .accept_answer(
            pending,
            str0m::change::SdpAnswer::from_sdp_string(&answer).unwrap(),
        )
        .unwrap();
    (accepted, resources, peer, offer)
}

#[cfg(test)]
mod tests {
    // Tests assert by panicking; the process ending is the mechanism.

    use super::*;
    use crate::control::ufrag::test_credentials;
    use str0m::{
        RtcConfig,
        change::SdpOffer,
        media::{Direction, MediaKind},
        rtp::Extension,
    };

    fn with_candidate(mut rtc: str0m::Rtc) -> str0m::Rtc {
        rtc.add_local_candidate(
            str0m::Candidate::builder()
                .udp()
                .host("127.0.0.1:5000".parse().unwrap())
                .build()
                .unwrap(),
        );
        rtc
    }

    fn negotiator() -> Negotiator {
        Negotiator::new(vec![LocalCandidate::Udp("127.0.0.1:6000".parse().unwrap())])
    }

    fn chrome_like_offer(direction: Direction) -> String {
        let mut config = RtcConfig::new()
            .clear_codecs()
            // Chrome's usual ids: dependency descriptor collides with str0m's
            // default video-orientation slot.
            .set_extension(13, crate::rtp::dd_extension())
            .set_extension(14, Extension::VideoOrientation);
        config.codec_config().enable_h264(true);
        let mut rtc = with_candidate(config.build(std::time::Instant::now()));

        let mut change = rtc.sdp_api();
        change.add_media(MediaKind::Video, direction, None, None, None);
        change.apply().unwrap().0.to_sdp_string()
    }

    fn answer_sdp() -> String {
        let mut negotiator = negotiator();
        let (_, answer, _) = negotiator
            .create_answer(
                chrome_like_offer(Direction::SendOnly),
                test_credentials(),
                Instant::now(),
                None,
            )
            .unwrap();
        answer
    }

    #[test]
    fn inactive_audio_template_is_native_web_only_and_not_a_media_resource() {
        let offer = |templates| {
            let mut rtc = with_candidate(RtcConfig::new().build(std::time::Instant::now()));
            let mut change = rtc.sdp_api();
            change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
            for _ in 0..templates {
                change.add_media(MediaKind::Audio, Direction::Inactive, None, None, None);
            }
            change.apply().unwrap().0.to_sdp_string()
        };
        let single = offer(1);
        assert!(Negotiator::parse_offer(single.clone()).is_err());
        assert!(Negotiator::parse_native_web_offer(offer(2)).is_err());
        let (_, answer, resources) = negotiator()
            .answer_validated(
                Negotiator::parse_native_web_offer(single).unwrap(),
                test_credentials(),
                Instant::now(),
                None,
            )
            .unwrap();
        assert_eq!(resources.media.len(), 1);
        let audio = answer.split_once("m=audio ").unwrap().1;
        assert!(audio.contains("a=inactive\r\n"));
        assert!(!audio.contains("a=ssrc:"));
    }

    #[test]
    fn native_bootstrap_keeps_mixed_video_payloads_and_transport_feedback() {
        let base = chrome_like_offer(Direction::SendOnly);
        let (session, _) = base.split_once("m=video ").expect("video offer");
        let session = session
            .lines()
            .map(|line| {
                if line.starts_with("a=group:BUNDLE") {
                    "a=group:BUNDLE h264 av1"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        // Retain the actual transport fields generated by the fixture. Supply
        // distinct video PT/RTX pairs to detect cross-section remapping.
        let transport = base
            .lines()
            .filter(|line| {
                ["a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:", "a=setup:"]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        let section = |mid, direction, pt, repair, codec, fmtp| {
            format!(
                concat!(
                    "m=video 9 UDP/TLS/RTP/SAVPF {pt} {repair}\r\n",
                    "c=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na={direction}\r\na=rtcp-mux\r\n",
                    "{transport}\r\n",
                    "a=rtpmap:{pt} {codec}/90000\r\na=fmtp:{pt} {fmtp}\r\n",
                    "a=rtpmap:{repair} rtx/90000\r\na=fmtp:{repair} apt={pt}\r\n",
                    "a=rtcp-fb:{pt} transport-cc\r\na=rtcp-fb:{pt} nack\r\n",
                    "a=rtcp-fb:{pt} nack pli\r\na=extmap:1 {mid_uri}\r\na=extmap:3 {twcc_uri}\r\n",
                ),
                transport = transport,
                pt = pt,
                repair = repair,
                mid = mid,
                direction = direction,
                codec = codec,
                fmtp = fmtp,
                mid_uri = pulsebeam_rtc::MID_EXTENSION,
                twcc_uri = pulsebeam_rtc::TWCC_EXTENSION
            )
        };
        let offer = format!(
            "{session}\r\n{}{}",
            section(
                "h264",
                "sendonly",
                102,
                103,
                "H264",
                "profile-level-id=42e01f;packetization-mode=1;level-asymmetry-allowed=1",
            ),
            section(
                "av1",
                "recvonly",
                110,
                111,
                "AV1",
                "profile=0;level-idx=5;tier=0"
            )
        );
        let validated = Negotiator::parse_offer(offer.clone()).unwrap();
        let capabilities = crate::control::rtp::bootstrap_capabilities(&validated);
        let transport = crate::control::rtp::transport_capabilities(&capabilities).unwrap();
        assert_eq!(
            transport.feedback,
            pulsebeam_rtc::PacketFeedbackKind::TransportWide
        );
        let (accepted, answer, resources) = negotiator()
            .create_answer(offer, test_credentials(), Instant::now(), Some(transport))
            .unwrap();
        assert_eq!(resources.as_slice().len(), 2);
        assert_eq!(
            accepted.session.feedback,
            Some(pulsebeam_rtc::PacketFeedbackKind::TransportWide)
        );
        assert!(answer.contains("a=rtpmap:102 H264/90000"));
        assert!(answer.contains("a=rtpmap:110 AV1/90000"));
        assert!(answer.contains("a=fmtp:103 apt=102"));
        assert!(answer.contains("a=fmtp:111 apt=110"));
        assert!(answer.contains("a=rtcp-fb:102 transport-cc"));
        assert!(answer.contains("a=rtcp-fb:110 transport-cc"));
    }

    #[test]
    fn answers_invert_strict_unidirectional_offers() {
        for (offer_direction, answer_direction) in [
            (Direction::SendOnly, "a=recvonly"),
            (Direction::RecvOnly, "a=sendonly"),
        ] {
            let mut negotiator = negotiator();
            let (rtc, answer, mut resources) = negotiator
                .create_answer(
                    chrome_like_offer(offer_direction),
                    test_credentials(),
                    Instant::now(),
                    None,
                )
                .unwrap();
            assert!(answer.contains(answer_direction));
            if offer_direction == Direction::SendOnly {
                resources
                    .name_whip_tracks(&rtc.session, &Default::default())
                    .unwrap();
            }
            for profile in [
                super::super::controller::SignalingProtocol::Whip,
                super::super::controller::SignalingProtocol::Whep,
            ] {
                let expected = match profile {
                    super::super::controller::SignalingProtocol::Whip => {
                        offer_direction == Direction::SendOnly
                    }
                    _ => offer_direction == Direction::RecvOnly,
                };
                assert_eq!(
                    resources.publications_allowed(
                        profile,
                        &super::super::permissions::ResourcePermissions::RoomBound
                    ),
                    expected
                );
            }
        }
    }

    #[test]
    fn whip_requires_a_forwardable_codec_before_publication() {
        let offer = chrome_like_offer(Direction::SendOnly);
        for parameters in [
            "packetization-mode=0",
            "packetization-mode=1;sprop-parameter-sets=Z0IAHw==,aM4G4g==",
        ] {
            let incompatible = offer.replace("packetization-mode=1", parameters);
            assert!(
                matches!(
                    negotiator().create_answer(
                        incompatible,
                        test_credentials(),
                        Instant::now(),
                        None
                    ),
                    Err(NegotiatorError::Rtc(AcceptError::NoMatchingCodec))
                ),
                "{parameters}"
            );
        }
    }

    #[test]
    fn whip_rejects_multiple_encodings_even_with_dependency_descriptors() {
        let offer = chrome_like_offer(Direction::SendOnly).replace(
            "a=sendonly\r\n",
            "a=sendonly\r\na=rid:q send\r\na=rid:f send\r\na=simulcast:send q;f\r\n",
        );
        for dd in [true, false] {
            let offer = offer
                .split_inclusive('\n')
                .filter(|line| dd || !line.contains(pulsebeam_core::dd::URI))
                .collect();
            let (rtc, _, mut resources) = negotiator()
                .create_answer(offer, test_credentials(), Instant::now(), None)
                .unwrap();
            let [video] = rtc.session.inbound_media.as_ref() else {
                panic!("expected one negotiated video section");
            };
            assert_eq!(video.rids.len(), 2);
            assert_eq!(video.receives_dependency_descriptor, dd);
            assert!(matches!(
                resources.name_whip_tracks(&rtc.session, &Default::default()),
                Err(NegotiatorError::InvalidResources)
            ));
        }
    }

    #[test]
    fn resources_preserve_media_positions_across_data_sections() {
        let mut rtc = with_candidate(RtcConfig::new().build(std::time::Instant::now()));
        let mut change = rtc.sdp_api();
        change.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        change.add_channel("signal".to_owned());
        change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let offer = change.apply().unwrap().0.to_sdp_string();
        let mut negotiator = negotiator();
        let (_, _, resources) = negotiator
            .create_answer(offer, test_credentials(), Instant::now(), None)
            .unwrap();

        assert_eq!(
            resources
                .as_slice()
                .iter()
                .map(|resource| (resource.media_index, resource.kind, resource.direction))
                .collect::<Vec<_>>(),
            vec![
                (
                    0,
                    crate::media::MediaKind::Audio,
                    crate::media::Direction::RecvOnly
                ),
                (
                    2,
                    crate::media::MediaKind::Video,
                    crate::media::Direction::SendOnly
                ),
            ]
        );
    }

    fn with_unique_media_identities(offer: SdpOffer) -> String {
        // Pending MID collisions also reuse the first pending media's SSRCs in str0m.
        fn remap_ssrc(
            value: &str,
            section: &mut std::collections::HashMap<String, u32>,
            next: &mut u32,
        ) -> u32 {
            *section.entry(value.to_owned()).or_insert_with(|| {
                let assigned = *next;
                *next = next.saturating_add(1);
                assigned
            })
        }
        let sdp = offer.to_sdp_string();
        let bundle = sdp
            .lines()
            .filter(|line| line.starts_with("a=mid:"))
            .enumerate()
            .map(|(index, _)| format!("m{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut index = 0;
        let mut ssrcs = std::collections::HashMap::new();
        let mut next_ssrc = 1;
        let lines = sdp
            .lines()
            .map(|line| {
                if line.starts_with("m=") {
                    ssrcs.clear();
                }
                if line.starts_with("a=group:BUNDLE ") {
                    format!("a=group:BUNDLE {bundle}")
                } else if line.starts_with("a=mid:") {
                    let mid = format!("a=mid:m{index}");
                    index += 1;
                    mid
                } else if let Some(group) = line.strip_prefix("a=ssrc-group:") {
                    let (semantics, sources) = group.split_once(' ').expect("native SSRC group");
                    let sources = sources
                        .split_whitespace()
                        .map(|value| remap_ssrc(value, &mut ssrcs, &mut next_ssrc).to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!("a=ssrc-group:{semantics} {sources}")
                } else if let Some(attribute) = line.strip_prefix("a=ssrc:") {
                    let (value, attribute) =
                        attribute.split_once(' ').expect("native SSRC attribute");
                    let ssrc = remap_ssrc(value, &mut ssrcs, &mut next_ssrc);
                    format!("a=ssrc:{ssrc} {attribute}")
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>();
        lines.join("\r\n") + "\r\n"
    }

    #[test]
    fn negotiated_capacity_is_independent_per_kind_and_direction() {
        let mut rtc = with_candidate(RtcConfig::new().build(std::time::Instant::now()));
        let mut change = rtc.sdp_api();
        for (kind, direction) in [
            (MediaKind::Audio, Direction::SendOnly),
            (MediaKind::Video, Direction::SendOnly),
            (MediaKind::Audio, Direction::RecvOnly),
            (MediaKind::Video, Direction::RecvOnly),
        ] {
            for _ in 0..32 {
                change.add_media(kind, direction, None, None, None);
            }
        }
        change.add_channel("signal".to_owned());
        let offer = with_unique_media_identities(change.apply().unwrap().0);
        let mut negotiator = negotiator();
        negotiator
            .create_answer(offer, test_credentials(), Instant::now(), None)
            .unwrap();
    }

    #[test]
    fn rejects_thirty_third_video_receiver() {
        let mut rtc = with_candidate(RtcConfig::new().build(std::time::Instant::now()));
        let mut change = rtc.sdp_api();
        for _ in 0..33 {
            change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        }
        let offer = with_unique_media_identities(change.apply().unwrap().0);
        let mut negotiator = negotiator();
        assert!(matches!(
            negotiator.create_answer(offer, test_credentials(), Instant::now(), None),
            Err(NegotiatorError::SlotsLimit(
                MediaType::Video,
                crate::media::Direction::RecvOnly,
                32
            ))
        ));
    }

    #[test]
    fn port_zero_rtp_sections_do_not_fail_direction_validation() {
        let mut rtc = with_candidate(RtcConfig::new().build(std::time::Instant::now()));
        let mut change = rtc.sdp_api();
        change.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        let offer = change
            .apply()
            .unwrap()
            .0
            .to_sdp_string()
            .replacen("m=video 9", "m=video 0", 1);
        let mut negotiator = negotiator();
        assert!(
            negotiator
                .create_answer(offer, test_credentials(), Instant::now(), None)
                .is_ok()
        );
    }

    #[test]
    fn only_subscribers_require_packet_feedback_including_audio_only() {
        for direction in [Direction::SendOnly, Direction::RecvOnly] {
            let mut peer = with_candidate(RtcConfig::new().build(std::time::Instant::now()));
            let mut change = peer.sdp_api();
            change.add_media(MediaKind::Audio, direction, None, None, None);
            let offer = change
                .apply()
                .unwrap()
                .0
                .to_sdp_string()
                .lines()
                .filter(|line| {
                    !line.starts_with("a=rtcp-fb:") && !line.contains("transport-wide-cc")
                })
                .collect::<Vec<_>>()
                .join("\r\n")
                + "\r\n";
            let result =
                negotiator().create_answer(offer, test_credentials(), Instant::now(), None);
            match direction {
                Direction::SendOnly => assert!(result.is_ok()),
                Direction::RecvOnly => assert!(matches!(
                    result,
                    Err(NegotiatorError::Rtc(AcceptError::MissingPacketFeedback))
                )),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn answer_negotiates_the_dependency_descriptor() {
        assert!(
            answer_sdp().contains(pulsebeam_core::dd::URI),
            "answer did not carry the dependency descriptor extmap"
        );
    }

    #[test]
    fn dependency_descriptor_does_not_evict_video_orientation() {
        let sdp = answer_sdp();
        let dd_line = sdp
            .lines()
            .find(|l| l.contains(pulsebeam_core::dd::URI))
            .expect("dependency descriptor extmap");
        let cvo_line = sdp
            .lines()
            .find(|l| l.contains("urn:3gpp:video-orientation"))
            .expect("video orientation extmap");

        assert_ne!(dd_line, cvo_line);
        for line in [dd_line, cvo_line] {
            let id: u8 = line
                .trim_start_matches("a=extmap:")
                .split([' ', '/'])
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(id <= 14, "{line} exceeds the one-byte extension form");
        }
    }
}
