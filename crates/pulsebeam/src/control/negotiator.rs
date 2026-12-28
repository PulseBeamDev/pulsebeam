use crate::control::ufrag::IceCredentials;
use crate::media::{Direction, MediaKind, Mid};
use crate::participant::EndpointRtc;
use pulsebeam_proto::native::{AssociationRole, ControlBinding, UdpAssociation};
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
    #[error("WHIP requires a single primary encoding; offer one RID and at most one primary SSRC")]
    MultipleWhipEncodings,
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
    publishers: Vec<(Mid, pulsebeam_app::owner::Publisher)>,
    pub(crate) web_resource_channel: Option<pulsebeam_rtc::DataChannelInstallation>,
    pub(crate) native_handoff: Option<super::native::handoff::EndpointHandoff>,
}

impl NegotiatedResources {
    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            publishers: Vec::new(),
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
        overrides: &pulsebeam_endpoint::client::webrtc::MediaTracks<crate::entity::TrackId>,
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
                return Err(NegotiatorError::MultipleWhipEncodings);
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
        bindings: &pulsebeam_endpoint::client::webrtc::MediaTracks<WhepBinding>,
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

    pub(crate) fn publisher(&self, mid: Mid) -> Option<&pulsebeam_app::owner::Publisher> {
        self.publishers
            .iter()
            .find_map(|(id, slot)| (*id == mid).then_some(slot))
    }

    pub(crate) fn prepare_media(
        &mut self,
        profile: super::controller::SignalingProtocol,
        owner: &pulsebeam_app::owner::Owner,
        now: u64,
    ) -> Option<()> {
        use super::controller::SignalingProtocol;
        use crate::entity::TrackKind;
        match profile {
            SignalingProtocol::State => Some(()),
            SignalingProtocol::Whep => self
                .media
                .iter()
                .all(|media| media.direction == Direction::SendOnly)
                .then_some(()),
            SignalingProtocol::Whip => {
                let mut publishers = Vec::with_capacity(self.media.len());
                for media in &self.media {
                    if media.direction != Direction::RecvOnly {
                        return None;
                    }
                    let kind = match media.kind {
                        MediaKind::Audio => TrackKind::Audio,
                        MediaKind::Video => TrackKind::Video,
                        MediaKind::Data | MediaKind::Control => return None,
                    };
                    let address = pulsebeam_app::Address {
                        room: owner.authority().room_id?,
                        participant: owner.authority().participant_id,
                        kind,
                        track: media.publish_name?,
                    };
                    publishers.push((media.mid, owner.publisher(address, now).ok()?));
                }
                self.publishers = publishers;
                Some(())
            }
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

    pub(super) fn parse_webrtc_offer(offer: String) -> Result<ValidatedOffer, NegotiatorError> {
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

    #[cfg(test)]
    pub(crate) fn create_whep_answer(
        &mut self,
        offer: String,
        creds: IceCredentials,
        at: Instant,
        track: &crate::track::Track,
    ) -> Result<(AcceptedConnection, String, NegotiatedResources), super::controller::ControllerError>
    {
        let kind = match track {
            crate::track::Track::Audio(_) => MediaKind::Audio,
            crate::track::Track::Video(_) => MediaKind::Video,
            crate::track::Track::Data(_) => return Err(NegotiatorError::InvalidResources.into()),
        };
        let mut bindings = pulsebeam_endpoint::client::webrtc::MediaTracks::default();
        bindings
            .insert(
                kind,
                WhepBinding {
                    room: track.meta().room,
                    publication: track.id(),
                    lifetime: crate::keys::PublicationLifetime(1),
                },
            )
            .map_err(|_| NegotiatorError::InvalidResources)?;
        self.answer_whep(Self::parse_offer(offer)?, creds, at, &bindings, |_| {
            Some(track)
        })
    }

    pub(super) fn answer_whep<'a>(
        &mut self,
        offer: ValidatedOffer,
        creds: IceCredentials,
        at: Instant,
        bindings: &pulsebeam_endpoint::client::webrtc::MediaTracks<WhepBinding>,
        resolve: impl Fn(&WhepBinding) -> Option<&'a crate::track::Track>,
    ) -> Result<(AcceptedConnection, String, NegotiatedResources), super::controller::ControllerError>
    {
        use super::controller::ControllerError;
        let mut formats = pulsebeam_endpoint::client::webrtc::MediaTracks::default();
        let mut video = None;
        for (kind, binding) in bindings.iter() {
            let track = resolve(binding).ok_or(ControllerError::SourceUnavailable)?;
            if kind == MediaKind::Video {
                video = Some(track);
            }
            let format = match track {
                crate::track::Track::Audio(audio) => audio.format.as_ref(),
                crate::track::Track::Video(video) => video.format.as_ref(),
                crate::track::Track::Data(_) => None,
            }
            .ok_or(ControllerError::SourceIncompatible)?;
            formats
                .insert(kind, format.clone())
                .map_err(|_| NegotiatorError::InvalidResources)?;
        }
        let offer = offer.with_single_codec(move |codec, fmtp| {
            let Some(receiving) = pulsebeam_endpoint::client::webrtc::offered_format(codec, fmtp)
            else {
                return false;
            };
            formats.get(codec.profile.kind()).is_some_and(|format| {
                pulsebeam_endpoint::client::webrtc::codec_compatible(format, &receiving)
            })
        });
        let (rtc, answer, mut resources) = match self.answer_validated(offer, creds, at, None) {
            Err(NegotiatorError::Rtc(AcceptError::NoMatchingCodec)) => {
                return Err(ControllerError::SourceIncompatible);
            }
            result => result?,
        };
        resources.bind_whep(bindings)?;
        resources.whep_video = video.cloned().map(Box::new);
        Ok((rtc, answer, resources))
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
            offer.with_single_codec(|codec, fmtp| {
                pulsebeam_endpoint::client::webrtc::offered_format(codec, fmtp).is_some()
            })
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
                let format = pulsebeam_endpoint::client::webrtc::offered_format(*codec, fmtp)
                    .ok_or(NegotiatorError::InvalidResources)?;
                media.publish_audio = Some(Box::new(format));
            }
        }
        let answer = accepted.answer.as_str().to_owned();
        Ok((accepted, answer, resources))
    }

    pub(super) fn answer_native(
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
            return Err(NegotiatorError::InvalidOffer("invalid Native role".into()));
        }
        let (ufrag, password, fingerprint, candidates) = offer.into_parameters();
        let peer = UdpRtpParameters {
            ice: LocalIceCredentials::new(ufrag, password).map_err(|_| {
                NegotiatorError::InvalidOffer("invalid Native ICE credentials".into())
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
            mid_extension_id: pulsebeam_endpoint::client::native::rtp::MID_EXTENSION_ID,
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
                    NegotiatorError::InvalidOffer("invalid Native association".into())
                }
                other => NegotiatorError::from_accept(other),
            })?;
        Ok((
            connection.into(),
            answer,
            control,
            NegotiatedResources {
                publishers: Vec::new(),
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
            publishers: Vec::new(),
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
        assert!(Negotiator::parse_webrtc_offer(offer(2)).is_err());
        let (_, answer, resources) = negotiator()
            .answer_validated(
                Negotiator::parse_webrtc_offer(single).unwrap(),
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

    fn bootstrap_transport(bundle: &str) -> (String, String) {
        let base = chrome_like_offer(Direction::SendOnly);
        let (session, _) = base.split_once("m=video ").unwrap();
        let session = session
            .lines()
            .map(|line| {
                if line.starts_with("a=group:BUNDLE") {
                    bundle
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        let transport = base
            .lines()
            .filter(|line| {
                ["a=ice-ufrag:", "a=ice-pwd:", "a=fingerprint:", "a=setup:"]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        (session, transport)
    }

    #[test]
    fn web_opus_template_selects_one_exact_format_in_both_directions() {
        use pulsebeam_endpoint::client::rtp;
        use pulsebeam_rtc::{MID_EXTENSION, MediaDirection, TWCC_EXTENSION};
        let (session, transport) = bootstrap_transport("a=group:BUNDLE v a");
        let shared = format!(
            "c=IN IP4 0.0.0.0\r\n{transport}\r\na=rtcp-mux\r\na=extmap:1 {MID_EXTENSION}\r\na=extmap:3 {TWCC_EXTENSION}\r\n"
        );
        let video = format!(
            "m=video 9 UDP/TLS/RTP/SAVPF 102\r\n{shared}a=mid:v\r\na=sendonly\r\na=rtpmap:102 H264/90000\r\na=fmtp:102 profile-level-id=42e01f;packetization-mode=1;level-asymmetry-allowed=1\r\na=rtcp-fb:102 transport-cc\r\na=ssrc:20 cname:video\r\n"
        );
        let offer = |fmtp, source| {
            format!(
                "{session}\r\n{video}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n{shared}a=mid:a\r\na=inactive\r\na=rtpmap:111 opus/48000/2\r\na=rtcp-fb:111 transport-cc\r\na=fmtp:111 {fmtp}\r\n{source}"
            )
        };
        let accept = |sdp| {
            let validated = Negotiator::parse_webrtc_offer(sdp)?;
            let capabilities =
                pulsebeam_endpoint::client::webrtc::rtp::bootstrap_capabilities(&validated);
            let transport = rtp::transport_capabilities(&capabilities).unwrap();
            negotiator().answer_validated(
                validated,
                test_credentials(),
                Instant::now(),
                Some(transport),
            )
        };
        let stock = "minptime=10;useinbandfec=1";
        let stereo = "maxplaybackrate=48000;stereo=1;useinbandfec=1";
        let cname = "a=ssrc:42 cname:voice\r\n";
        let native = offer(stock, "a=rtpmap:63 red/48000/2\r\na=fmtp:63 111/111\r\n")
            .replace("SAVPF 111", "SAVPF 111 63");
        for (fmtp, sdp) in [
            (stock, native),
            (stock, offer(stock, "")),
            (stereo, offer(stereo, cname)),
        ] {
            let (accepted, answer, resources) = accept(sdp).unwrap();
            assert_eq!(resources.media.len(), 1);
            let audio = answer.split_once("m=audio ").unwrap().1;
            assert!(!audio.contains("a=ssrc:"));
            assert!(!audio.contains("red/48000"));
            assert!(audio.contains("a=inactive\r\n"));
            let expected = fmtp
                .split(';')
                .map(|field| {
                    let (name, value) = field.split_once('=').unwrap();
                    assert!(audio.contains(field));
                    (name.to_owned(), value.to_owned())
                })
                .collect::<std::collections::BTreeMap<_, _>>();
            for direction in [MediaDirection::SendOnly, MediaDirection::ReceiveOnly] {
                let template = accepted
                    .rtp_templates
                    .iter()
                    .find(|t| t.direction == direction && t.codec.payload_type == 111)
                    .unwrap();
                assert_eq!(template.codec.parameters.fmtp, expected);
                assert_eq!(template.codec.repair_payload_type, None);
            }
        }
        for bad in [
            offer(stereo, "a=ssrc:20 cname:voice\r\n"),
            offer(stereo, "a=ssrc:0 cname:voice\r\n"),
            offer(stereo, "a=ssrc:42 msid:stream track\r\n"),
            offer(stereo, "a=ssrc:42 cname:two words\r\n"),
            offer(stereo, "a=ssrc:42 cname:x\r\na=ssrc:42 cname:x\r\n"),
            offer(stereo, "a=ssrc:42 cname:x\r\na=ssrc:43 cname:x\r\n"),
            offer(stereo, "a=ssrc-group:FID 42 43\r\n"),
            offer(stereo, "a=rid:q send\r\n"),
            offer(stereo, cname).replace("stereo=1", "stereo=0"),
            offer(stereo, cname).replace("a=rtcp-fb:111 transport-cc\r\n", ""),
            offer(stock, "a=rtpmap:112 rtx/48000\r\na=fmtp:112 apt=111\r\n")
                .replace("SAVPF 111", "SAVPF 111 112"),
        ] {
            assert!(accept(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn web_av1_without_fmtp_binds_stock_parameters_and_exact_repair() {
        use pulsebeam_endpoint::client::rtp;
        use pulsebeam_rtc::{MID_EXTENSION, TWCC_EXTENSION};
        let (session, transport) = bootstrap_transport("a=group:BUNDLE v");
        let offer = |direction, source| {
            format!(
                "{session}\r\nm=video 9 UDP/TLS/RTP/SAVPF 99 100\r\nc=IN IP4 0.0.0.0\r\n{transport}\r\n\
             a=mid:v\r\na={direction}\r\na=rtcp-mux\r\na=extmap:3 {MID_EXTENSION}\r\na=extmap:7 {TWCC_EXTENSION}\r\n\
             a=rtpmap:99 AV1/90000\r\na=rtpmap:100 rtx/90000\r\na=fmtp:100 apt=99\r\n\
             a=rtcp-fb:99 transport-cc\r\na=rtcp-fb:99 nack\r\na=rtcp-fb:99 nack pli\r\n{source}"
            )
        };
        let accept = |sdp| {
            let validated = Negotiator::parse_webrtc_offer(sdp)?;
            let caps = rtp::transport_capabilities(
                &pulsebeam_endpoint::client::webrtc::rtp::bootstrap_capabilities(&validated),
            )
            .unwrap();
            negotiator().answer_validated(validated, test_credentials(), Instant::now(), Some(caps))
        };
        for sdp in [
            offer(
                "sendonly",
                "a=ssrc:20 cname:sender\r\na=ssrc:21 cname:sender\r\na=ssrc-group:FID 20 21\r\n",
            ),
            offer("recvonly", ""),
        ] {
            let (accepted, answer, _) = accept(sdp).unwrap();
            assert!(!answer.contains("a=fmtp:99"));
            assert!(answer.contains("a=fmtp:100 apt=99"));
            let [template] = accepted.rtp_templates.as_slice() else {
                panic!("expected one AV1 template")
            };
            assert_eq!(template.codec.payload_type, 99);
            assert_eq!(template.codec.repair_payload_type, Some(100));
            assert!(rtp::is_stock_av1(&template.codec.parameters));
            assert!(template.codec.parameters.feedback.contains("transport-cc"));
        }
        for bad in [
            "a=fmtp:99",
            "a=fmtp:99 profile=5;tier=0",
            "a=fmtp:99 profile=0",
            "a=fmtp:99 profile=0;level-idx=6;tier=0",
        ] {
            assert!(
                accept(format!("{}{bad}\r\n", offer("recvonly", ""))).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn native_bootstrap_keeps_mixed_video_payloads_and_transport_feedback() {
        let (session, transport) = bootstrap_transport("a=group:BUNDLE h264 av1 screen");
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
            "{session}\r\n{}{}{}",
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
            ),
            section(
                "screen",
                "recvonly",
                114,
                115,
                "H264",
                "profile-level-id=42e028;packetization-mode=1;level-asymmetry-allowed=1",
            )
        );
        let validated = Negotiator::parse_offer(offer.clone()).unwrap();
        let capabilities =
            pulsebeam_endpoint::client::webrtc::rtp::bootstrap_capabilities(&validated);
        let transport =
            pulsebeam_endpoint::client::rtp::transport_capabilities(&capabilities).unwrap();
        assert_eq!(
            transport.feedback,
            pulsebeam_rtc::PacketFeedbackKind::TransportWide
        );
        let (accepted, answer, resources) = negotiator()
            .create_answer(offer, test_credentials(), Instant::now(), Some(transport))
            .unwrap();
        assert_eq!(resources.as_slice().len(), 3);
        assert_eq!(
            accepted.session.feedback,
            Some(pulsebeam_rtc::PacketFeedbackKind::TransportWide)
        );
        assert!(answer.contains("a=rtpmap:102 H264/90000"));
        assert!(answer.contains("a=rtpmap:110 AV1/90000"));
        assert!(answer.contains("a=fmtp:103 apt=102"));
        assert!(answer.contains("a=fmtp:111 apt=110"));
        assert!(answer.contains("a=fmtp:115 apt=114"));
        for (pt, profile) in [(102, "42e01f"), (114, "42e028")] {
            let prefix = format!("a=fmtp:{pt} ");
            let parameters = answer
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .unwrap();
            assert!(
                parameters.contains(&format!("profile-level-id={profile}")),
                "{parameters}"
            );
        }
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
                    resources
                        .prepare_media(profile, &super::super::native::fixture::owner(), 1)
                        .is_some(),
                    expected
                );
            }
        }
    }

    #[test]
    fn whep_rejects_an_otherwise_valid_offer_for_a_different_source_codec() {
        use crate::control::controller::ControllerError;
        use pulsebeam_proto::state::{Vp8Parameters, codec_format::Codec};

        let (_, mut track) = crate::track::test_utils::make_video_track(
            crate::entity::ParticipantId::new("publisher").unwrap(),
            crate::entity::ConnectionId::new(),
            Mid::new("video").unwrap(),
            Vec::new(),
        );
        let crate::track::Track::Video(video) = &mut track else {
            unreachable!()
        };
        video.format = Some(Codec::Vp8(Vp8Parameters {}).into());
        let offer = chrome_like_offer(Direction::RecvOnly);
        let mut negotiator = negotiator();
        let now = Instant::now();
        negotiator
            .create_answer(offer.clone(), test_credentials(), now, None)
            .unwrap();
        assert!(matches!(
            negotiator.create_whep_answer(offer, test_credentials(), now, &track),
            Err(ControllerError::SourceIncompatible)
        ));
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
                Err(NegotiatorError::MultipleWhipEncodings)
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
