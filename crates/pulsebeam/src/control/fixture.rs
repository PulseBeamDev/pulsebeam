use crate::entity::{ConnectionId, ParticipantId, PublicationKey, RoomId};
use crate::track::Track;
use pulsebeam_endpoint::client::native::{
    ExecutionCommand, InputError, NativeSession, OutputError, Preparation,
    handler::StateProtocolHandler,
    handoff::{self, EndpointHandoff},
};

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
            crate::participant::Connection::execution_storage(),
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
                pulsebeam_endpoint::client::native::fixture::permissions(),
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

    pub(crate) fn command(&self, command: ExecutionCommand) {
        assert!(self.handler.handoff.command(command).is_ok());
    }

    pub(crate) fn begin_terminal(
        &mut self,
        reason: pulsebeam_proto::state::CloseReason,
    ) -> Result<(), InputError> {
        self.handler.close(reason)?;
        self.handler.service_terminal()
    }

    pub(crate) fn prepare_execution<'a>(
        &mut self,
        work: &Preparation,
        unix_now: u64,
        capabilities: Option<&pulsebeam_proto::state::RtpCapabilities>,
        source: impl FnOnce(PublicationKey) -> Option<&'a Track>,
    ) -> Result<Option<ExecutionCommand>, OutputError> {
        self.handler.model.prepare_execution_in_room(
            &self.owner,
            work,
            unix_now,
            capabilities.map(pulsebeam_endpoint::client::rtp::admission::Admission::fixture),
            |_, id| source(id).map(|track| (track, crate::keys::PublicationLifetime(1))),
        )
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
