use pulsebeam_core::auth::{
    KeyRegistry, TokenError, VerifiedPrincipal, authenticate_participant_token,
};

use media::{Direction, MediaKind, Mid};
use pulsebeam_rtc::{AcceptError, LocalCandidate};
pub mod bitrate;
pub mod datagram;
pub mod egress;
pub mod incident;
pub mod ingress;
mod lifecycle;
pub mod monitor;
pub mod policy;
pub mod track;
pub use lifecycle::{Connection, DisconnectReason, MAX_UPSTREAM_SLOT_PER_TYPE};
pub mod media;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalingProtocol {
    /// The desired/confirmed state protocol bootstrapped by the native endpoint.
    State,
    Whip,
    Whep,
}
pub struct IceCredentials {
    pub ufrag: String,
    pub pass: String,
}

pub struct TransportSetup<'a> {
    pub candidates: &'a [LocalCandidate],
    pub credentials: IceCredentials,
    pub at: std::time::Instant,
    pub seed: [u8; 32],
}

pub struct EndpointRtc {
    pub connection: pulsebeam_rtc::RtcConnection,
    pub sdp: Option<pulsebeam_rtc::SessionInfo>,
    pub native_control: Option<pulsebeam_rtc::UdpRtpControlStream>,
}

impl From<pulsebeam_rtc::AcceptedConnection> for EndpointRtc {
    fn from(accepted: pulsebeam_rtc::AcceptedConnection) -> Self {
        Self {
            connection: accepted.connection,
            sdp: Some(accepted.session),
            native_control: None,
        }
    }
}

impl
    From<(
        pulsebeam_rtc::RtcConnection,
        pulsebeam_rtc::UdpRtpControlStream,
    )> for EndpointRtc
{
    fn from(
        (connection, control): (
            pulsebeam_rtc::RtcConnection,
            pulsebeam_rtc::UdpRtpControlStream,
        ),
    ) -> Self {
        Self {
            connection,
            sdp: None,
            native_control: Some(control),
        }
    }
}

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
    pub publish_audio: Option<Box<pulsebeam_proto::state::CodecFormat>>,
    pub publish_name: Option<pulsebeam_core::identity::TrackId>,
    pub receive_publication: Option<pulsebeam_core::identity::PublicationKey>,
}

#[derive(Debug, Default)]
pub struct Slots {
    pub(crate) media: Vec<NegotiatedMedia>,
    publishers: Vec<(Mid, pulsebeam_app::owner::Publisher)>,
    pub web_resource_channel: Option<pulsebeam_rtc::DataChannelInstallation>,
}
impl Slots {
    pub fn media(&self, mid: Mid) -> Option<&NegotiatedMedia> {
        self.media.iter().find(|media| media.mid == mid)
    }
    pub fn media_sections(&self) -> &[NegotiatedMedia] {
        &self.media
    }

    pub fn publisher(&self, mid: Mid) -> Option<&pulsebeam_app::owner::Publisher> {
        self.publishers
            .iter()
            .find_map(|(id, slot)| (*id == mid).then_some(slot))
    }

    pub fn prepare_media(
        &mut self,
        profile: SignalingProtocol,
        owner: &pulsebeam_app::owner::Owner,
        now: u64,
    ) -> Option<()> {
        use pulsebeam_core::identity::TrackKind;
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
    pub fn without_bootstrap_media(mut self) -> Self {
        self.media.clear();
        self
    }
}

pub mod native;
pub mod request;
pub mod rtp;
pub mod timeline;
pub mod webrtc;

/// A single, unambiguous credential for both authentication and attempt binding.
pub fn bearer<'a>(
    mut values: impl Iterator<Item = &'a [u8]>,
) -> Result<Option<&'a str>, TokenError> {
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(TokenError::Malformed);
    }
    let value = std::str::from_utf8(value).map_err(|_| TokenError::Malformed)?;
    let (scheme, token) = value.split_once(' ').ok_or(TokenError::Malformed)?;
    if !scheme.eq_ignore_ascii_case("Bearer")
        || token.is_empty()
        || !token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(TokenError::Malformed);
    }
    Ok(Some(token))
}

pub fn authenticate(
    registry: &KeyRegistry,
    token: &str,
    now: u64,
) -> Result<VerifiedPrincipal, TokenError> {
    authenticate_participant_token(registry, token, now)
}
