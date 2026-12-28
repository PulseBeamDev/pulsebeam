use super::handler::StateProtocolHandler;
use super::handoff::{self, EndpointHandoff};
use super::{InputError, NativeSession};
use crate::entity::{ConnectionId, ParticipantId, PublicationKey, RoomId};
use crate::track::{Track, TrackMeta};
use pulsebeam_proto::state as wire;

fn opus() -> wire::CodecFormat {
    pulsebeam_endpoint::client::rtp::capabilities().codecs[0]
        .format
        .clone()
        .unwrap()
}

pub(crate) fn audio_track(meta: TrackMeta) -> Track {
    let Track::Audio(mut audio) = Track::audio(meta) else {
        unreachable!()
    };
    audio.format = Some(opus());
    Track::Audio(audio)
}

pub(crate) fn audio_receiver(publication: PublicationKey, room: &str) -> wire::ResourceSpec {
    let (parameters, settings) = audio_receiver_parameters();
    wire::ResourceSpec {
        settings: Some(settings),
        declaration: Some(wire::resource_spec::Declaration::Subscription(
            wire::SubscriptionSpec {
                publication_id: publication.as_str(),
                kind: wire::TrackKind::Audio as i32,
                source_room: room.into(),
                binding: Some(wire::TrackBinding {
                    transport: Some(wire::track_binding::Transport::Rtp(parameters)),
                }),
            },
        )),
    }
}

pub(crate) fn audio_receiver_parameters() -> (wire::RtpParameters, wire::ResourceSettings) {
    let settings = wire::ResourceSettings {
        enabled: Some(true),
        receive: Some(wire::resource_settings::Receive::Audio(
            wire::AudioReceiveOptions::default(),
        )),
    };
    let parameters = wire::RtpParameters {
        extmap_allow_mixed: None,
        mid: "audio".into(),
        codec: Some(wire::RtpCodecParameters {
            payload_type: Some(111),
            rtx_payload_type: None,
            feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()],
            format: Some(opus().into()),
        }),
        header_extensions: [
            wire::RtpHeaderExtensionType::RtpHeaderExtensionMid,
            wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, uri)| wire::RtpHeaderExtensionParameters {
            uri: uri.as_str().into(),
            id: u32::try_from(index).unwrap() + 1,
        })
        .collect(),
        encodings: vec![wire::RtpEncodingParameters {
            ssrc: Some(7),
            ..Default::default()
        }],
        rtcp: Some(wire::RtcpParameters {
            cname: "receiver".into(),
            reduced_size: false,
        }),
    };
    (parameters, settings)
}

pub(crate) fn sctp_binding(stream: u32) -> wire::TrackBinding {
    wire::SctpRtpInstance {
        stream_id: stream,
        primary: 3,
        rtcp_sender: 99,
    }
    .install(90_000, 1058)
    .track_binding()
}

pub(crate) fn execution_handoff(
    resources: &mut crate::control::NegotiatedResources,
    connection: ConnectionId,
) -> (
    handoff::ControllerHandoff,
    pulsebeam_queue::Receiver<ConnectionId>,
) {
    let (sender, receiver) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
    let (controller, endpoint) = handoff::pair(
        connection,
        sender,
        crate::entity::fixture_authorization_expiry(),
    );
    resources.native_handoff = Some(endpoint);
    (controller, receiver)
}

pub(crate) struct NativeControl {
    owner: pulsebeam_app::owner::Owner,
    handler: StateProtocolHandler,
    ready: pulsebeam_queue::Receiver<ConnectionId>,
}

pub(crate) fn web_bootstrap(
    profiles: Vec<pulsebeam_proto::native::RtpProfile>,
) -> pulsebeam_proto::native::WebResourceBootstrap {
    pulsebeam_proto::native::WebResourceBootstrap {
        generation: std::num::NonZeroU64::MIN,
        sctp_packet_bytes: std::num::NonZeroU16::new(1058).unwrap(),
        media_packet_bytes: std::num::NonZeroU16::new(1200).unwrap(),
        profiles,
    }
}

pub(in crate::control) fn web_resources() -> pulsebeam_endpoint::client::request::DatagramResources
{
    pulsebeam_endpoint::client::request::DatagramResources::web(&web_bootstrap(Vec::new())).unwrap()
}

pub(in crate::control) fn owner() -> pulsebeam_app::owner::Owner {
    let room = RoomId::new("fixture").unwrap();
    crate::control::controller::AuthorizationLease::fixture(
        crate::entity::ProjectRoomKey::fixture(room).into(),
        crate::entity::fixture_participant_id(),
    )
    .bind_owner(ConnectionId::new())
    .unwrap()
}

pub(in crate::control) fn permissions() -> super::ResourcePermissions {
    super::ResourcePermissions::Grants {
        default_room: Some(RoomId::new("fixture").unwrap()),
        grants: owner().authority().grants.clone(),
    }
}

impl NativeControl {
    pub(crate) fn new(
        participant: ParticipantId,
        connection: ConnectionId,
        room: RoomId,
        capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
        expiry: u64,
    ) -> (Self, EndpointHandoff) {
        let (sender, ready) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let (controller, endpoint) = handoff::pair(
            connection,
            sender,
            pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(expiry),
        );
        let mut handler = StateProtocolHandler::new(
            participant,
            Some(room),
            capabilities,
            controller,
            web_resources(),
        );
        handler
            .model
            .authorization(
                i64::try_from(expiry).unwrap(),
                1,
                crate::control::native::fixture::permissions(),
            )
            .unwrap();
        let owner = crate::control::controller::AuthorizationLease::fixture(
            crate::entity::ProjectRoomKey::fixture(room).into(),
            participant,
        )
        .bind_owner(connection)
        .unwrap();
        (
            Self {
                owner,
                handler,
                ready,
            },
            endpoint,
        )
    }

    pub(crate) fn web_profiles(&mut self, profiles: Vec<pulsebeam_proto::native::RtpProfile>) {
        self.handler.profiles = web_bootstrap(profiles).applied_profiles().unwrap();
    }
    pub(crate) fn replace_grant(&self, revision: u64, expiry: u64) {
        self.handler.handoff.replace_grant(
            revision,
            pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(expiry),
        );
    }

    pub(crate) fn command(&self, command: super::ExecutionCommand) {
        assert!(self.handler.handoff.command(command).is_ok());
    }

    pub(crate) fn begin_terminal(
        &mut self,
        reason: pulsebeam_proto::state::CloseReason,
    ) -> Result<(), InputError> {
        self.handler.close(reason)?;
        self.handler.service_terminal()
    }

    pub(crate) fn service<'a>(
        &mut self,
        source: impl Fn(PublicationKey) -> Option<&'a Track>,
    ) -> Result<(), InputError> {
        while self.ready.try_recv().is_ok() {}
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self.handler.service(
            &self.owner,
            now,
            |_, id| source(id).map(|track| (track, crate::keys::PublicationLifetime(1))),
            |_| std::task::Poll::Ready(None),
            |_, _, _, _| None,
        )
    }
}

impl std::ops::Deref for NativeControl {
    type Target = NativeSession;

    fn deref(&self) -> &Self::Target {
        &self.handler.model
    }
}

impl std::ops::DerefMut for NativeControl {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handler.model
    }
}
