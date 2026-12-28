use crate::client::{
    MediaType, NegotiatedMedia, NegotiatorError, Slots, TransportSetup,
    media::{Direction, MediaKind, Mid, Rid},
};
use pulsebeam_core::identity::{PublicationKey, TrackId};
use pulsebeam_rtc::{
    AcceptedConnection, ConnectionConfig, ConnectionEntropy, LocalIceCredentials, MediaSectionKind,
    OfferedMediaSection, RtcConnection, SdpOffer, SessionInfo, ValidatedOffer,
};
pub const MAX_RECV_VIDEO_SLOTS: usize = 32;
pub const MAX_RECV_AUDIO_SLOTS: usize = 32;
pub const MAX_SEND_VIDEO_SLOTS: usize = 32;
pub const MAX_SEND_AUDIO_SLOTS: usize = 32;
pub const MAX_DATA_CHANNELS: usize = 1;

pub fn parse_offer(offer: String) -> Result<ValidatedOffer, NegotiatorError> {
    parse_offer_with_audio_template(offer, false)
}

pub fn parse_webrtc_offer(offer: String) -> Result<ValidatedOffer, NegotiatorError> {
    parse_offer_with_audio_template(offer, true)
}

fn parse_offer_with_audio_template(
    offer: String,
    allow_audio_template: bool,
) -> Result<ValidatedOffer, NegotiatorError> {
    let offer =
        ValidatedOffer::parse(SdpOffer::new(offer)).map_err(NegotiatorError::from_accept)?;
    enforce_media_lines(offer.media(), allow_audio_template)?;
    Ok(offer)
}

impl Slots {
    #[cfg(feature = "test-utils")]
    pub fn bind_fixture_receiver(&mut self, publication: PublicationKey) {
        let [media] = self.media_sections() else {
            panic!("fixture needs a single receiver")
        };
        let mut bindings = super::MediaTracks::default();
        bindings.insert(media.kind, publication).unwrap();
        self.bind_whep(&bindings).unwrap();
    }

    pub fn name_whip_tracks(
        &mut self,
        session: &SessionInfo,
        overrides: &super::MediaTracks<TrackId>,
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
                None => {
                    TrackId::new(&section.mid).map_err(|_| NegotiatorError::InvalidResources)?
                }
            });
        }
        Ok(())
    }

    pub fn bind_whep(
        &mut self,
        bindings: &super::MediaTracks<PublicationKey>,
    ) -> Result<(), NegotiatorError> {
        if self.media.is_empty() || bindings.iter().count() != self.media.len() {
            return Err(NegotiatorError::InvalidResources);
        }
        for media in &mut self.media {
            if media.direction != Direction::SendOnly {
                return Err(NegotiatorError::InvalidResources);
            }
            media.receive_publication = Some(
                *bindings
                    .get(media.kind)
                    .ok_or(NegotiatorError::InvalidResources)?,
            );
        }
        Ok(())
    }
}
pub fn select_formats(
    offer: ValidatedOffer,
    formats: super::MediaTracks<pulsebeam_proto::state::CodecFormat>,
) -> ValidatedOffer {
    offer.with_single_codec(move |codec, fmtp| {
        let Some(receiving) = super::offered_format(codec, fmtp) else {
            return false;
        };
        formats
            .get(codec.profile.kind())
            .is_some_and(|format| super::codec_compatible(format, &receiving))
    })
}
pub fn answer(
    setup: TransportSetup<'_>,
    offer: ValidatedOffer,
    rtp_capabilities: Option<pulsebeam_rtc::RtpCapabilities>,
    limits: pulsebeam_rtc::ConnectionLimits,
) -> Result<(AcceptedConnection, String, Slots), NegotiatorError> {
    let TransportSetup {
        credentials: creds,
        candidates,
        at,
        seed,
    } = setup;
    let credentials = LocalIceCredentials::new(creds.ufrag, creds.pass)
        .map_err(NegotiatorError::Initialization)?;
    let publishing = rtp_capabilities.is_none()
        && offer
            .media()
            .iter()
            .any(|media| Direction::from(media.direction) == Direction::RecvOnly);
    let offer = if publishing {
        offer.with_single_codec(|codec, fmtp| super::offered_format(codec, fmtp).is_some())
    } else {
        offer
    };
    let accepted = RtcConnection::accept_validated(
        ConnectionConfig {
            local_candidates: candidates.to_vec(),
            local_ice_credentials: Some(credentials),
            limits: pulsebeam_rtc::ConnectionLimits {
                max_inbound_data_message_bytes:
                    pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES.into(),
                ..limits
            },
            rtp_capabilities,
        },
        &offer,
        at,
        ConnectionEntropy::new(seed),
    )
    .map_err(NegotiatorError::from_accept)?;
    let mut resources = negotiated_resources(&accepted.session)?;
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
            let format =
                super::offered_format(*codec, fmtp).ok_or(NegotiatorError::InvalidResources)?;
            media.publish_audio = Some(Box::new(format));
        }
    }
    let answer = accepted.answer.as_str().to_owned();
    Ok((accepted, answer, resources))
}

fn negotiated_resources(session: &SessionInfo) -> Result<Slots, NegotiatorError> {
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
            .any(|info| info.rids.iter().any(|rid| Rid::new(rid).is_err()))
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

    Ok(Slots {
        media,
        ..Slots::default()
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
