use alloc::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    format,
    string::{String, ToString},
    vec::Vec,
};
use core::time::Duration;
use pulsebeam_core::rtp_wire::resource::{SCTP_RESOURCE_CHANNEL, SCTP_RESOURCE_LABEL};

use crate::native_state::NativeState;
use serde::{Deserialize, Serialize};

use crate::{
    AgentConfig, ChannelId, ConnectionState, DataChannelEffect, DataChannelEvent,
    DataChannelReliability, DataChannelSpec, DesiredState, Effect, Failure, FailureClass,
    Generation, HostEvent, HttpEffect, HttpEvent, HttpHeader, HttpMethod, HttpRequest,
    HttpResponse, MediaSlot, Notification, OfferResources, OperationId, RtcEffect, RtcEvent,
    SlotBinding, Snapshot, TimerEffect, TimerEvent, TimerId, TopicError, TopicSend, TrackOwner,
    ValidationError, id::IdGenerator, signaling::SignalingError,
};

const CONTENT_TYPE: &str = "Content-Type";
const JSON_CONTENT_TYPE: &str = "application/json";
const SIGNAL_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_EARLY_SIGNALING_MESSAGES: usize = 64;
const DATA_ADMISSION_WINDOW: Duration = Duration::from_secs(10);

/// Receipt issued before an owned SDK send enters its host mailbox.
#[derive(Clone, Copy, Debug)]
pub struct DataSendReceipt {
    pub(crate) owner: crate::TrackOwner,
    pub(crate) join_revision: u64,
    pub(crate) ticket: u64,
}

struct PendingDataSend {
    value: TopicSend,
    options: crate::ffi::DataSendOptions,
    join_revision: u64,
    receipt: Option<DataSendReceipt>,
    timer: TimerId,
    deadline: Duration,
}
pub(crate) const MAX_ORPHANED_CREATES: usize = 32;

macro_rules! agent_log {
    ($agent:expr, $level:ident, $($message:tt)*) => {
        if $agent.config.log_level.allows(log::Level::$level) {
            $agent.logs.write(log::Level::$level, module_path!(), format_args!($($message)*));
        }
    };
}

mod admission;
mod credentials;
mod lite;
mod lite_lifecycle;
pub use lite::LiteResource;
pub(crate) use lite::LiteTarget;
mod quic;
#[doc(hidden)]
pub use quic::{QuicRtpPublication, QuicRtpReceiver};
mod native;
mod publication;
mod selectors;
mod subscription;

pub use selectors::{
    AdmittedMedia, AdmittedMediaSnapshot, CollectionStatus, SelectorMatch, SelectorState,
    SelectorStatus, SelectorTrackKind, SubscriptionSelector, TrackFilter,
};

use admission::{CreateRequest, OrphanedCreate};

#[derive(Clone, PartialEq, Eq)]
pub enum AgentCommand {
    ReplaceDesired(DesiredState),
    RenewAuthorization(String),
    Join(String),
    LeaveRoom,
    Connect,
    Disconnect,
    Reconnect,
    SendTopic(TopicSend),
}

impl core::fmt::Debug for AgentCommand {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ReplaceDesired(desired) => formatter
                .debug_tuple("ReplaceDesired")
                .field(desired)
                .finish(),
            Self::RenewAuthorization(_) => formatter.write_str("RenewAuthorization([REDACTED])"),
            Self::Join(room) => formatter.debug_tuple("Join").field(room).finish(),
            Self::LeaveRoom => formatter.write_str("LeaveRoom"),
            Self::Connect => formatter.write_str("Connect"),
            Self::Disconnect => formatter.write_str("Disconnect"),
            Self::Reconnect => formatter.write_str("Reconnect"),
            Self::SendTopic(send) => formatter.debug_tuple("SendTopic").field(send).finish(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("operation failed: {0:?}")]
    OperationFailed(crate::ffi::ErrorInfo),
    #[error(transparent)]
    InvalidConfiguration(#[from] ValidationError),
    #[error("desired revision {received} is older than accepted revision {accepted}")]
    StaleDesiredRevision { received: u64, accepted: u64 },
    #[error("desired revision {0} was reused with different state")]
    ConflictingDesiredRevision(u64),
    #[error("authorization token is invalid")]
    InvalidAuthorizationToken,
    #[error("participant ownership was replaced")]
    Replaced,
    #[error("credential revision space is exhausted")]
    CredentialRevisionExhausted,
    #[error("authorization renewal is already in flight")]
    RenewalBusy,
    #[error("signaling is not ready for authorization renewal")]
    RenewalNotReady,
    #[error("could not initialize Native request identities")]
    RequestIdentityUnavailable,
    #[error("host offer resources are invalid: {0}")]
    InvalidOffer(&'static str),
    #[error(transparent)]
    InvalidSignaling(#[from] SignalingError),
    #[error(transparent)]
    InvalidTopic(#[from] TopicError),
    #[error(transparent)]
    InvalidResource(#[from] crate::TrackResourceError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceReadiness {
    Ready,
    Preparing,
    Failed,
}

/// Producer acquisition waits only for physical changes to its own local slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePreparation<'a> {
    pub target: Option<&'a str>,
    pub readiness: SourceReadiness,
}

#[derive(Clone)]
struct Credential {
    token: String,
    revision: u64,
}

enum Session {
    Legacy(Box<LegacySession>),
    Lite(Box<lite_lifecycle::Installed>),
}

struct SessionScope {
    resource_uri: String,
    credential: Credential,
    create_receipts: Option<admission::AcceptedReceipts>,
    generation: Generation,
    connection_id: crate::ConnectionId,
    participant_id: String,
    room_id: Option<String>,
    pending_renewal: Option<credentials::Renewal>,
    authorization_revision: u64,
    successor: Option<pulsebeam_proto::state::SuccessorReceipt>,
    signaling_terminal: bool,
}

impl core::ops::Deref for Session {
    type Target = SessionScope;

    fn deref(&self) -> &SessionScope {
        match self {
            Self::Legacy(legacy) => &legacy.scope,
            Self::Lite(lite) => &lite.scope,
        }
    }
}

impl core::ops::DerefMut for Session {
    fn deref_mut(&mut self) -> &mut SessionScope {
        match self {
            Self::Legacy(legacy) => &mut legacy.scope,
            Self::Lite(lite) => &mut lite.scope,
        }
    }
}

impl Session {
    fn legacy(&self) -> Option<&LegacySession> {
        match self {
            Self::Legacy(legacy) => Some(legacy),
            Self::Lite(_) => None,
        }
    }

    fn legacy_mut(&mut self) -> Option<&mut LegacySession> {
        match self {
            Self::Legacy(legacy) => Some(legacy),
            Self::Lite(_) => None,
        }
    }
}

#[cfg(test)]
trait LegacyFixture {
    fn legacy_fixture(&self) -> &LegacySession;
    fn legacy_fixture_mut(&mut self) -> &mut LegacySession;
}

#[cfg(test)]
impl LegacyFixture for Option<Session> {
    fn legacy_fixture(&self) -> &LegacySession {
        self.as_ref().and_then(Session::legacy).unwrap()
    }

    fn legacy_fixture_mut(&mut self) -> &mut LegacySession {
        self.as_mut().and_then(Session::legacy_mut).unwrap()
    }
}

struct LegacySession {
    scope: SessionScope,
    coordinates: BTreeMap<MediaSlot, Option<SlotBinding>>,
    bootstrap_slots: BTreeMap<MediaSlot, SlotBinding>,
    bootstrap_anchor: Option<String>,
    state: NativeState,
    payloads: BTreeMap<ChannelId, native::PayloadChannel>,
    payload_resources: BTreeMap<crate::native_state::Resource, ChannelId>,
    next_stream: u32,
    reusable_streams: BTreeSet<u16>,
    media_leases: BTreeMap<MediaSlot, native::MediaLease>,
    media_retirement: Option<native::MediaRetirement>,
    media_allocation: Option<native::MediaAllocation>,
    media_wanted: BTreeMap<MediaSlot, native::MediaWant>,
    media_blocked: BTreeMap<MediaSlot, native::MediaBlocked>,
    media_capacity: native::MediaCapacity,

    quic_directional_video_dd: bool,
    quic_data_record_dd: bool,
    authorization_expires_at: Option<i64>,
    reliable_data_enabled: bool,
    signaling_channel: ChannelId,
    web_resource_channel: Option<ChannelId>,
    data_preparations: BTreeMap<ChannelId, Result<crate::PreparedDataChannel, String>>,
    capabilities: crate::BootstrapCapabilities,
    media_preparation:
        Option<Result<crate::rtc_preparation::PreparedMedia, crate::client_sdp::Error>>,
}

impl core::ops::Deref for LegacySession {
    type Target = SessionScope;

    fn deref(&self) -> &SessionScope {
        &self.scope
    }
}

impl core::ops::DerefMut for LegacySession {
    fn deref_mut(&mut self) -> &mut SessionScope {
        &mut self.scope
    }
}

struct SessionIdentity {
    connection_id: crate::ConnectionId,
    participant_id: String,
    room_id: Option<String>,
}

impl SessionScope {
    fn new(
        generation: Generation,
        credential: Credential,
        identity: SessionIdentity,
        resource_uri: String,
    ) -> Self {
        Self {
            resource_uri,
            generation,
            credential,
            connection_id: identity.connection_id,
            participant_id: identity.participant_id,
            room_id: identity.room_id,
            create_receipts: None,
            pending_renewal: None,
            authorization_revision: 0,
            successor: None,
            signaling_terminal: false,
        }
    }
}

impl LegacySession {
    fn new(
        scope: SessionScope,
        state: NativeState,
        signaling_channel: ChannelId,
        capabilities: crate::BootstrapCapabilities,
    ) -> Self {
        Self {
            scope,
            state,
            signaling_channel,
            web_resource_channel: None,
            coordinates: BTreeMap::new(),
            bootstrap_slots: BTreeMap::new(),
            bootstrap_anchor: None,
            payloads: BTreeMap::new(),
            payload_resources: BTreeMap::new(),
            next_stream: if capabilities.web_resources.is_some() {
                u32::from(SCTP_RESOURCE_CHANNEL).saturating_add(1)
            } else {
                1
            },
            reusable_streams: BTreeSet::new(),
            media_leases: BTreeMap::new(),
            media_retirement: None,
            media_allocation: None,
            media_wanted: BTreeMap::new(),
            media_blocked: BTreeMap::new(),
            media_capacity: native::MediaCapacity::default(),
            quic_directional_video_dd: false,
            quic_data_record_dd: false,
            authorization_expires_at: None,
            reliable_data_enabled: false,
            data_preparations: BTreeMap::new(),
            media_preparation: None,
            capabilities,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttemptMode {
    Fresh,
    Replace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttemptStage {
    Offering,
    Attaching,
    Requesting,
    ApplyingAnswer,
}

struct Candidate {
    catalog_disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    scope: SessionScope,
    web: Option<crate::BootstrapCapabilities>,
}

#[derive(Serialize)]
struct NativeRequest<'a> {
    profile: &'static str,
    offer: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    room: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    successor_receipt: Option<&'a [u8]>,
}

#[derive(Deserialize)]
struct NativeResponse {
    profile: String,
    connection_id: String,
    rtp_capabilities: pulsebeam_proto::state::RtpCapabilities,
    data_delivery: Vec<serde_json::Value>,
    room_id: Option<String>,
    participant_id: String,
    answer: String,
    resources: Option<pulsebeam_proto::native_lite::WebResourceBootstrap>,
}

struct Attempt {
    quic: Option<quic::Attempt>,
    generation: Generation,
    join_revision: u64,
    room: Option<String>,
    mode: AttemptMode,
    stage: AttemptStage,
    bootstrap_anchor: Option<String>,
    resources: Option<OfferResources>,
    request: Option<CreateRequest>,
    candidate: Option<Candidate>,
    transport_connected: bool,
    signaling_open: bool,
    early_signaling: VecDeque<Vec<u8>>,
    topic_registrations: crate::TopicRegistrations,
    open_channels: BTreeSet<ChannelId>,
    media_preparation:
        Option<Result<crate::rtc_preparation::PreparedMedia, crate::client_sdp::Error>>,
    data_preparations: BTreeMap<ChannelId, Result<crate::PreparedDataChannel, String>>,
}

#[derive(Clone, Copy, Debug)]
enum RetryTarget {
    Connection(AttemptMode),
    Creation,
}

struct Retry {
    timer: TimerId,
    target: RetryTarget,
}

struct PendingSignal {
    operation: OperationId,
    generation: Generation,
    channel: ChannelId,
    payload: Vec<u8>,
    retryable: bool,
    retrying: bool,
}

impl PendingSignal {
    fn matches(&self, generation: Generation, operation: OperationId) -> bool {
        // The pending entry itself is cleared when its signaling lifetime is fenced.
        crate::session_effect::completion_matches(
            true,
            self.generation.get(),
            self.operation.get(),
            generation.get(),
            operation.get(),
        )
    }
}

#[derive(Default)]
struct Closing {
    generations: BTreeSet<Generation>,
    deletes: BTreeSet<OperationId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Sdp,
    Quic,
    Lite,
}

pub struct Agent {
    transport: Transport,
    quic_fabric: [u8; 6],
    quic_publication_profiles: BTreeMap<String, quic::PublicationProfile>,
    config: AgentConfig,
    config_credential_revision: u64,
    admission_denial: Option<credentials::AdmissionDenial>,
    logs: crate::logging::LogBuffer,
    desired: DesiredState,
    declared: DesiredState,
    resources: crate::TrackResources,
    catalogs: crate::catalog::Catalogs,
    selectors: selectors::Selectors,
    local_bindings: BTreeMap<MediaSlot, String>,
    snapshot: Snapshot,
    ids: IdGenerator,
    effects: VecDeque<Effect>,
    notifications: VecDeque<Notification>,
    published_notifications: VecDeque<Notification>,
    active: Option<Session>,
    request_namespace: [u8; 16],
    latest_create: Option<Generation>,
    attempt: Option<Attempt>,
    retry: Option<Retry>,
    retry_attempts: u8,
    pending_signal: Option<PendingSignal>,
    native_probe: Option<(Generation, u64, Duration)>,
    signal_retry: Option<TimerId>,
    data_now: Duration,
    data_expiry: Option<(TimerId, Duration)>,
    reconciliation_wake: Option<TimerId>,
    intent_dirty: bool,
    closing: Option<Closing>,
    orphaned_creates: Vec<OrphanedCreate>,
    pending_data_sends: BTreeMap<OperationId, PendingDataSend>,
}

impl Agent {
    pub fn new(config: AgentConfig) -> Result<Self, AgentError> {
        let mut namespace = [0; 16];
        getrandom::fill(&mut namespace).map_err(|_| AgentError::RequestIdentityUnavailable)?;
        Self::with_request_namespace(config, namespace)
    }

    /// Construct the state machine with host-provided request identity entropy.
    pub fn with_request_namespace(
        mut config: AgentConfig,
        namespace: [u8; 16],
    ) -> Result<Self, AgentError> {
        config.validate()?;
        Ok(Self {
            transport: Transport::Sdp,
            quic_fabric: [0; 6],
            quic_publication_profiles: BTreeMap::new(),
            config,
            config_credential_revision: 0,
            admission_denial: None,
            logs: Default::default(),
            desired: DesiredState::default(),
            declared: DesiredState::default(),
            resources: crate::TrackResources::default(),
            catalogs: crate::catalog::Catalogs::default(),
            selectors: selectors::Selectors::default(),
            local_bindings: BTreeMap::new(),
            snapshot: Snapshot::default(),
            ids: IdGenerator::new(),
            effects: VecDeque::new(),
            notifications: VecDeque::new(),
            published_notifications: VecDeque::new(),
            active: None,
            request_namespace: namespace,
            latest_create: None,
            attempt: None,
            retry: None,
            retry_attempts: 0,
            pending_signal: None,
            native_probe: None,
            signal_retry: None,
            data_now: Duration::ZERO,
            data_expiry: None,
            reconciliation_wake: None,
            intent_dirty: false,
            closing: None,
            orphaned_creates: Vec::new(),
            pending_data_sends: BTreeMap::new(),
        })
    }

    pub fn defer_logs(&mut self) {
        self.logs.defer();
    }

    pub fn drain_logs(&mut self) -> Vec<crate::DeferredLog> {
        self.logs.drain()
    }

    pub fn set_log_level(&mut self, level: crate::LogLevel) {
        if self.config.log_level == level {
            return;
        }
        self.config.log_level = level;
    }

    pub fn command(&mut self, command: AgentCommand) -> Result<(), AgentError> {
        self.command_at(command, self.data_now)
    }

    pub fn command_at(&mut self, command: AgentCommand, now: Duration) -> Result<(), AgentError> {
        self.data_now = self.data_now.max(now);
        let result = match command {
            AgentCommand::ReplaceDesired(desired) => self.replace_desired(desired),
            AgentCommand::RenewAuthorization(token) => self.renew_authorization(token),
            AgentCommand::Join(room) => self.set_presence(Some(room)),
            AgentCommand::LeaveRoom => self.set_presence(None),
            AgentCommand::Connect => self.connect(),
            AgentCommand::Disconnect => self.disconnect(),
            AgentCommand::Reconnect => {
                self.reconnect();
                Ok(())
            }
            AgentCommand::SendTopic(send) => {
                Err(TopicError::PublisherUnavailable(send.publisher.topic).into())
            }
        };
        let flushed = self.flush_notifications();
        let result = result.and(flushed);
        if let Err(error) = &result {
            agent_log!(
                self,
                Warn,
                "agent command rejected: code={:?}",
                crate::ffi::ErrorInfo::from(error).code
            );
        }
        result
    }

    pub fn handle(&mut self, event: HostEvent) -> Result<(), AgentError> {
        self.handle_at(event, self.data_now)
    }

    /// Handle a host event with elapsed time from the host's monotonic clock.
    pub fn handle_at(&mut self, event: HostEvent, now: Duration) -> Result<(), AgentError> {
        self.data_now = self.data_now.max(now);
        let result = match event {
            HostEvent::Rtc(event) if self.transport == Transport::Sdp => self.handle_rtc(event),
            HostEvent::Quic(event)
                if !cfg!(target_arch = "wasm32") && self.transport == Transport::Quic =>
            {
                self.handle_quic(event)
            }
            HostEvent::Lite(event) if self.transport == Transport::Lite => self.handle_lite(event),
            HostEvent::Http(event) => self.handle_http(event),
            HostEvent::Timer(event) => self.handle_timer(event),
            HostEvent::DataChannel(event) if self.transport != Transport::Lite => {
                self.handle_data_channel(event)
            }
            HostEvent::Rtc(_)
            | HostEvent::Quic(_)
            | HostEvent::Lite(_)
            | HostEvent::DataChannel(_) => Ok(()),
        };
        if self.intent_dirty {
            self.request_reconciliation();
        }
        let flushed = self.flush_notifications();
        let result = result.and(flushed);
        if let Err(error) = &result {
            agent_log!(
                self,
                Warn,
                "host event rejected: code={:?}",
                crate::ffi::ErrorInfo::from(error).code
            );
        }
        result
    }

    pub fn host_failed(&mut self, failure: Failure) -> Result<(), AgentError> {
        self.fail_terminal(failure);
        self.flush_notifications()
    }

    pub fn send_data(
        &mut self,
        spec: crate::TrackSpec,
        payload: Vec<u8>,
    ) -> Result<OperationId, AgentError> {
        self.send_data_at(spec, payload, self.data_now)
    }

    /// Admit a send using the same host monotonic clock as [`Self::handle_at`].
    pub fn send_data_at(
        &mut self,
        spec: crate::TrackSpec,
        payload: Vec<u8>,
        now: Duration,
    ) -> Result<OperationId, AgentError> {
        self.send_data_with_options_at(spec, payload, None, now)
    }

    pub fn send_data_with_options_at(
        &mut self,
        spec: crate::TrackSpec,
        payload: Vec<u8>,
        options: Option<crate::ffi::DataSendOptions>,
        now: Duration,
    ) -> Result<OperationId, AgentError> {
        self.send_data_inner(spec, payload, options, now, None)
    }

    pub fn begin_owned_data_send(
        &mut self,
        owner: u64,
        bytes: usize,
        options: Option<&crate::ffi::DataSendOptions>,
    ) -> Result<DataSendReceipt, AgentError> {
        let options = if self.transport == Transport::Quic {
            options
        } else {
            native::rtp::reject_metadata(options.is_some_and(native::rtp::has_metadata))?;
            None
        };
        let owner = crate::TrackOwner(owner);
        let ticket = self.resources.begin_data_send(owner, bytes, options)?;
        Ok(DataSendReceipt {
            owner,
            join_revision: self.snapshot.join_revision,
            ticket,
        })
    }

    pub fn owned_data_mailbox_full(&mut self, receipt: DataSendReceipt) -> crate::ffi::ErrorInfo {
        let error = crate::ffi::ErrorInfo::new(
            crate::ffi::ErrorCode::CapacityExceeded,
            "Data operation mailbox is full",
        );
        self.settle_owned_data_send(receipt, Some(error.clone()));
        error
    }

    /// Admit an owned send and indicate whether its diagnostic changed synchronously.
    pub fn send_owned_data_at(
        &mut self,
        receipt: DataSendReceipt,
        payload: Vec<u8>,
        options: Option<crate::ffi::DataSendOptions>,
        now: Duration,
    ) -> (Result<OperationId, AgentError>, bool) {
        if receipt.join_revision != self.snapshot.join_revision {
            return (Err(crate::TrackResourceError::NotConnected.into()), false);
        }
        let Some((track_id, delivery)) = self.resources.data_publication(receipt.owner) else {
            return (Err(crate::TrackResourceError::Released.into()), false);
        };
        let pending = self.active.is_none();
        let spec = crate::TrackSpec::Data {
            track_id: track_id.into(),
            delivery,
        };
        let result = self.send_data_inner(spec, payload, options, now, Some(receipt));
        let changed = match &result {
            Ok(_) if !pending => self.settle_owned_data_send(receipt, None),
            Err(
                error @ AgentError::InvalidTopic(
                    TopicError::SendQueueFull(_) | TopicError::SequenceExhausted(_),
                ),
            ) => self.settle_owned_data_send(receipt, Some(error.into())),
            _ => false,
        };
        (result, changed)
    }

    fn settle_owned_data_send(
        &mut self,
        receipt: DataSendReceipt,
        error: Option<crate::ffi::ErrorInfo>,
    ) -> bool {
        receipt.join_revision == self.snapshot.join_revision
            && self.desired.connected
            && self.snapshot.terminal_failure.is_none()
            && self.resources.settle_data_send(receipt, error)
    }

    fn send_data_inner(
        &mut self,
        spec: crate::TrackSpec,
        payload: Vec<u8>,
        options: Option<crate::ffi::DataSendOptions>,
        now: Duration,
        receipt: Option<DataSendReceipt>,
    ) -> Result<OperationId, AgentError> {
        self.data_now = self.data_now.max(now);
        let options = options.unwrap_or_default();
        if self.transport != Transport::Quic {
            native::rtp::reject_metadata(native::rtp::has_metadata(&options))?;
        }
        if let Some(failure) = &self.snapshot.terminal_failure {
            return Err(AgentError::OperationFailed(failure.into()));
        }
        if !self.desired.connected {
            return Err(crate::TrackResourceError::NotConnected.into());
        }
        let publisher = spec.publisher()?;
        if payload.len() > crate::MAX_TOPIC_PAYLOAD_BYTES {
            return Err(TopicError::PayloadTooLarge {
                actual: payload.len(),
                maximum: crate::MAX_TOPIC_PAYLOAD_BYTES,
            }
            .into());
        }
        let connecting = self.active.is_none();
        if connecting
            && self
                .pending_data_sends
                .values()
                .filter(|pending| pending.value.publisher == publisher)
                .count()
                >= crate::TOPIC_SEND_QUEUE_CAPACITY
        {
            return Err(TopicError::SendQueueFull(publisher.topic).into());
        }
        self.resource_command(crate::ResourceCommand::RetainProducer { spec })?;
        let send = self.ids.operation();
        if connecting {
            let timer = self.ids.timer();
            self.pending_data_sends.insert(
                send,
                PendingDataSend {
                    value: TopicSend { publisher, payload },
                    options,
                    join_revision: self.snapshot.join_revision,
                    receipt,
                    timer,
                    deadline: self.data_now.saturating_add(DATA_ADMISSION_WINDOW),
                },
            );
            self.effects.push_back(Effect::Timer(TimerEffect::Schedule {
                timer,
                after: DATA_ADMISSION_WINDOW,
            }));
        } else {
            self.enqueue_data(send, &publisher, payload, options)?;
            self.notifications
                .push_back(Notification::DataSendFinished { send, error: None });
        }
        self.flush_notifications()?;
        Ok(send)
    }

    pub fn resource(
        &mut self,
        command: crate::ResourceCommand,
    ) -> Result<crate::ResourceResult, AgentError> {
        let result = self.resource_command(command);
        let flushed = self.flush_notifications();
        result.and_then(|value| flushed.map(|()| value))
    }

    fn resource_command(
        &mut self,
        command: crate::ResourceCommand,
    ) -> Result<crate::ResourceResult, AgentError> {
        use crate::{ResourceCommand, ResourceResult, TrackOwner, TrackResourceError};
        let releasing = matches!(&command, ResourceCommand::Release { .. });
        let result = match command {
            ResourceCommand::ClaimPublication { spec, options } => {
                spec.validate()?;
                let kind = spec.media_kind().ok_or(TrackResourceError::WrongKind)?;
                if self.resources.has_publication(&spec) {
                    return Err(TrackResourceError::AlreadyOwned.into());
                }
                if self
                    .local_bindings
                    .iter()
                    .any(|(slot, track_id)| slot.kind() == kind && track_id == spec.track_id())
                {
                    return Err(TrackResourceError::AlreadyOwned.into());
                }
                if self.resources.owned_publication_capacity_exceeded() {
                    return Err(TrackResourceError::PublicationCapacityExceeded.into());
                }
                let occupied = self
                    .local_bindings
                    .keys()
                    .filter_map(|slot| match slot {
                        MediaSlot::LocalVideo(name) | MediaSlot::LocalAudio(name) => {
                            Some(name.clone())
                        }
                        _ => None,
                    })
                    .collect();
                let owner = self.resources.new_owner()?;
                let slot = self
                    .resources
                    .claim_publication(owner, spec, options, &occupied)?;
                let after_generation = None;
                ResourceResult::Publication {
                    owner: owner.id(),
                    slot,
                    after_generation,
                }
            }
            ResourceCommand::DeclareDataPublication {
                spec,
                capture_clock,
                record_dd,
            } => {
                if self.transport != Transport::Quic {
                    native::rtp::reject_metadata(record_dd || capture_clock.is_some())?;
                }
                self.resources.validate_data_publication_claim(&spec)?;
                let mut owned = self.resources.registrations();
                owned.publishers.push(spec.publisher()?);
                self.merged_topics(owned)?;
                let owner = self.resources.new_owner()?;
                self.resources
                    .declare_data_publication(owner, &spec, capture_clock, record_dd)?;
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::UpdatePublication { owner, present } => {
                let owner = TrackOwner(owner);
                let spec = self
                    .resources
                    .publication_spec(owner)
                    .ok_or(TrackResourceError::Released)?;
                self.resources.update_publication(owner, &spec, present)?;
                ResourceResult::Updated
            }
            ResourceCommand::AttachPublicationInput { owner } => {
                let (operation, state) =
                    self.resources.attach_publication_input(TrackOwner(owner))?;
                ResourceResult::PublicationInput { operation, state }
            }
            ResourceCommand::DetachPublicationInput { input } => {
                match self.resources.detach_publication_input(input) {
                    Some((operation, state)) => {
                        ResourceResult::PublicationInput { operation, state }
                    }
                    None => return Ok(ResourceResult::Superseded),
                }
            }
            ResourceCommand::BeginPublicationInput {
                owner,
                input,
                present,
                muted,
            } => {
                let (operation, state) = self.resources.begin_publication_input(
                    TrackOwner(owner),
                    input,
                    present,
                    muted.unwrap_or(self.resources.publication_muted(TrackOwner(owner))?),
                )?;
                ResourceResult::PublicationInput { operation, state }
            }
            ResourceCommand::AuthorizePublicationInput { operation } => {
                return Ok(if self.resources.publication_input_current(&operation) {
                    ResourceResult::Updated
                } else {
                    ResourceResult::Superseded
                });
            }
            ResourceCommand::CompletePublicationInput { operation, result } => {
                match self
                    .resources
                    .complete_publication_input(&operation, result)
                {
                    Some(state) => ResourceResult::PublicationInputState(state),
                    None => return Ok(ResourceResult::Superseded),
                }
            }
            ResourceCommand::CompletePublicationInputTarget { control, result } => {
                if control.target.is_none()
                    || control.operation.input().is_none()
                    || !self.publication_input_control_current(&control)
                    || !self.resources.complete_input_control(&control)
                {
                    return Ok(ResourceResult::Superseded);
                }
                match result {
                    Ok(()) => ResourceResult::Updated,
                    Err(code) => match self
                        .resources
                        .fail_publication_input(&control.operation, code)
                    {
                        Some(state) => ResourceResult::PublicationInputState(state),
                        None => return Ok(ResourceResult::Superseded),
                    },
                }
            }
            ResourceCommand::ConfigureMediaPublication { owner, options } => {
                use crate::ffi::{ErrorCode, ErrorInfo, VideoCodec};
                let owner = TrackOwner(owner);
                let spec = self
                    .resources
                    .publication_spec(owner)
                    .ok_or(TrackResourceError::Released)?;
                let enabled = match (spec, options) {
                    (
                        crate::TrackSpec::Video { track_id },
                        crate::MediaPublishOptions::Video(options),
                    ) => {
                        let requested = options.codec.map(|codec| match codec {
                            VideoCodec::H264 => crate::VideoCodecRequirement::H264,
                            VideoCodec::Av1 => crate::VideoCodecRequirement::Av1,
                        });
                        if requested.is_some()
                            && requested != self.resources.publication_video_codec(&track_id)
                        {
                            return Err(AgentError::OperationFailed(ErrorInfo::new(
                                ErrorCode::Unsupported,
                                "A publication's codec cannot change",
                            )));
                        }
                        options.enabled
                    }
                    (
                        crate::TrackSpec::Audio { .. },
                        crate::MediaPublishOptions::Audio(options),
                    ) => options.enabled,
                    _ => return Err(TrackResourceError::WrongKind.into()),
                };
                ResourceResult::PublicationInputState(
                    self.resources.set_publication_muted(owner, !enabled)?,
                )
            }
            ResourceCommand::SetPublicationMuted { owner, muted } => {
                ResourceResult::PublicationInputState(
                    self.resources
                        .set_publication_muted(TrackOwner(owner), muted)?,
                )
            }
            ResourceCommand::ClaimVideo { selector } => {
                if !self.declared.video.is_empty() {
                    return Err(TrackResourceError::AlreadyOwned.into());
                }
                let owner = self.resources.new_owner()?;
                self.resources.claim_video(owner, selector)?;
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::ObserveVideo { owner, observation } => {
                self.resources
                    .observe_video(TrackOwner(owner), observation)?;
                ResourceResult::Updated
            }
            ResourceCommand::ClaimAudio => {
                let owner = self.resources.new_owner()?;
                self.resources.claim_audio(owner)?;
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::ClaimAudioSubscription { selector } => {
                if self.declared.audio.has_demand() {
                    return Err(TrackResourceError::AlreadyOwned.into());
                }
                let owner = self.resources.new_owner()?;
                self.resources.claim_audio_subscription(owner, selector)?;
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::ClaimAudioPolicy { policy } => {
                if self.declared.audio.has_demand() {
                    return Err(TrackResourceError::AlreadyOwned.into());
                }
                let owner = self.resources.new_owner()?;
                self.resources.claim_audio_policy(owner, policy)?;
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::ConfigureAudioPolicy { owner, policy } => {
                self.resources
                    .configure_audio_policy(TrackOwner(owner), policy)?;
                ResourceResult::Updated
            }
            ResourceCommand::BeginMediaObservation { owner } => ResourceResult::MediaObservation(
                self.resources.begin_media_observation(TrackOwner(owner))?,
            ),
            ResourceCommand::BeginAudioSourceObservation { owner, source } => {
                ResourceResult::MediaObservation(
                    self.resources
                        .begin_audio_source_observation(TrackOwner(owner), source)?,
                )
            }
            ResourceCommand::OpenMediaCollection { room, kind, filter } => {
                let owner = self
                    .open_media_collection(room, kind, filter)
                    .map_err(AgentError::OperationFailed)?;
                return Ok(ResourceResult::Owned { owner: owner.id() });
            }
            ResourceCommand::BeginAdmittedMediaObservation { admission } => {
                if !self.admitted_media_current(&admission) {
                    return Err(AgentError::OperationFailed(crate::ffi::ErrorInfo::new(
                        crate::ffi::ErrorCode::Replaced,
                        "Collection track admission has ended",
                    )));
                }
                ResourceResult::MediaObservation(
                    self.resources.begin_admitted_media_observation(admission)?,
                )
            }
            ResourceCommand::AuthorizeMediaObservation { control } => {
                return Ok(if self.resources.observation_control_current(&control) {
                    ResourceResult::Updated
                } else {
                    ResourceResult::Superseded
                });
            }
            ResourceCommand::CompleteMediaObservation { control, succeeded } => {
                if !self
                    .resources
                    .complete_observation_control(&control, succeeded)
                {
                    return Ok(ResourceResult::Superseded);
                }
                ResourceResult::Updated
            }
            ResourceCommand::EndMediaObservation { control } => {
                if !self.resources.end_observation_control(&control) {
                    return Ok(ResourceResult::Superseded);
                }
                ResourceResult::Updated
            }
            ResourceCommand::RetainProducer { spec } => {
                if !self.desired.connected {
                    return Err(TrackResourceError::NotConnected.into());
                }
                let mut owned = self.resources.registrations();
                owned.publishers.push(spec.publisher()?);
                self.merged_topics(owned)?;
                self.resources.retain_producer(&spec)?;
                ResourceResult::Updated
            }
            ResourceCommand::ReceiveData { spec, source } => {
                let mut owned = self.resources.registrations();
                owned.subscribers.push(spec.subscriber(&source)?);
                self.merged_topics(owned)?;
                let owner = self.resources.new_owner()?;
                self.resources.receive(owner, &spec, source)?;
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::OpenDataSet { room, filter } => {
                let owner = self
                    .open_media_collection(room, SelectorTrackKind::Data, filter)
                    .map_err(AgentError::OperationFailed)?;
                if let Err(error) = self.resources.open_data_set(owner) {
                    self.close_subscription_selector(owner);
                    return Err(error.into());
                }
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::ReceiveInheritedData { source } => {
                let owner = self.resources.receive_inherited_data(source)?;
                self.intent_dirty = true;
                self.request_reconciliation();
                ResourceResult::Owned { owner: owner.id() }
            }
            ResourceCommand::ReadData { owner } => {
                return Ok(ResourceResult::Event {
                    event: self.resources.read(TrackOwner(owner))?,
                });
            }
            ResourceCommand::Release { owner } => {
                self.close_subscription_selector(TrackOwner(owner));
                if let Some(mut control) = self.resources.release_input_control(TrackOwner(owner)) {
                    control.effect = Some(self.ids.operation());
                    self.effects.push_back(Effect::PublicationInput(control));
                }
                for mut control in self
                    .resources
                    .release_observation_controls(TrackOwner(owner))
                {
                    control.effect = Some(self.ids.operation());
                    self.effects.push_back(Effect::MediaObservation(control));
                }
                let inherited_data = self.resources.is_inherited_data_reader(TrackOwner(owner));
                self.resources.release(TrackOwner(owner));
                if inherited_data {
                    self.intent_dirty = true;
                    self.request_reconciliation();
                }
                ResourceResult::Updated
            }
        };
        self.refresh_resources()?;
        if releasing
            && let Some(active) = self
                .active
                .as_mut()
                .and_then(Session::legacy_mut)
                .filter(|active| !active.signaling_terminal)
        {
            let demand = self.selectors.receiver_demand(&active.state, &self.desired);
            native::fence_unwanted_media(active, &demand, &mut self.ids, &mut self.effects)?;
            if native::project_retired_receivers(active, &mut self.snapshot) {
                self.snapshot.version = self.snapshot.version.saturating_add(1);
                self.notifications.push_back(Notification::SnapshotChanged);
            }
        }
        Ok(result)
    }

    pub fn next_effect(&mut self) -> Option<Effect> {
        self.effects.pop_front().or_else(|| self.next_data_effect())
    }

    fn data_sender(
        &mut self,
        publisher: &crate::TopicPublisher,
    ) -> Option<&mut native::PayloadSender> {
        let resource = crate::native_state::Resource::Publication {
            kind: pulsebeam_proto::state::TrackKind::Data,
            track_id: publisher.topic.clone(),
        };
        let active = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|session| !session.signaling_terminal)?;
        let live = active.state.eligible(&resource)?;
        let channel = *active.payload_resources.get(&resource)?;
        let prepared = active
            .data_preparations
            .get(&channel)
            .and_then(|result| result.as_ref().ok());
        let physical = active.payloads.get_mut(&channel)?;
        if !matches!(&physical.registration, crate::TopicChannel::Publisher(current) if current == publisher)
        {
            return None;
        }
        let control = if active.reliable_data_enabled {
            active
                .state
                .reference(&resource)
                .and_then(core::num::NonZeroU64::new)
                .map(|owned| (owned, active.signaling_channel))
        } else {
            None
        };
        physical.data_publisher(active.scope.generation, channel, live, prepared, control)
    }

    fn enqueue_data(
        &mut self,
        send: OperationId,
        publisher: &crate::TopicPublisher,
        payload: Vec<u8>,
        options: crate::ffi::DataSendOptions,
    ) -> Result<(), AgentError> {
        use crate::data_v1::Error;
        let unavailable = || TopicError::PublisherUnavailable(publisher.topic.clone());
        let now = self.data_now;
        let generation = self
            .active
            .as_ref()
            .map(|active| active.generation)
            .ok_or_else(unavailable)?;
        let map_error = |error| match error {
            Error::Capacity => TopicError::SendQueueFull(publisher.topic.clone()),
            Error::Exhausted => TopicError::SequenceExhausted(publisher.topic.clone()),
            _ => unavailable(),
        };
        let sender = match self.data_sender(publisher).ok_or_else(unavailable)? {
            native::PayloadSender::Rtp(sender) => {
                use crate::rtp_data::SendRefused;
                let actual = payload.len();
                return sender.enqueue(payload, now).map_err(|error| {
                    match error {
                        SendRefused::Busy => TopicError::SendQueueFull(publisher.topic.clone()),
                        SendRefused::Exhausted => {
                            TopicError::SequenceExhausted(publisher.topic.clone())
                        }
                        SendRefused::TooLarge => TopicError::PayloadTooLarge {
                            actual,
                            maximum: crate::MAX_TOPIC_PAYLOAD_BYTES,
                        },
                    }
                    .into()
                });
            }
            native::PayloadSender::Quic(sender) => sender,
        };
        let unit_seq = sender.admit(payload, options, now).map_err(map_error)?;
        if let Some(source) = sender.reliable_source() {
            self.notifications.push_back(Notification::ReliableData {
                track_id: publisher.topic.clone(),
                generation,
                source: source.get(),
                event: crate::ffi::ReliablePublishEvent::LocallyAdmitted {
                    send: send.get(),
                    unit_seq,
                },
            });
        }
        Ok(())
    }

    fn progress_pending_data_sends(&mut self) {
        use crate::DataSendFailure;
        let pending = core::mem::take(&mut self.pending_data_sends);
        for (send, entry) in pending {
            let error = if !self.desired.connected {
                Some(DataSendFailure::Disconnected)
            } else if let Some(failure) = &self.snapshot.terminal_failure {
                Some(DataSendFailure::TerminalFailure {
                    error: failure.into(),
                })
            } else if entry.join_revision != self.snapshot.join_revision {
                Some(DataSendFailure::TransportReplaced)
            } else if self.transport != Transport::Quic && self.data_now >= entry.deadline {
                Some(DataSendFailure::TimedOut)
            } else if self.data_sender(&entry.value.publisher).is_some() {
                self.enqueue_data(
                    send,
                    &entry.value.publisher,
                    entry.value.payload,
                    entry.options,
                )
                .err()
                .map(|error| match error {
                    AgentError::InvalidTopic(TopicError::SendQueueFull(_)) => {
                        DataSendFailure::QueueFull
                    }
                    AgentError::InvalidTopic(TopicError::SequenceExhausted(_)) => {
                        DataSendFailure::SequenceExhausted
                    }
                    _ => DataSendFailure::ChannelFailed,
                })
            } else {
                self.pending_data_sends.insert(send, entry);
                continue;
            };
            self.finish_pending_data_send(send, entry.timer, entry.receipt, error);
        }
    }

    fn finish_pending_data_send(
        &mut self,
        send: OperationId,
        timer: TimerId,
        receipt: Option<DataSendReceipt>,
        error: Option<crate::DataSendFailure>,
    ) {
        use crate::DataSendFailure::*;
        if let Some(receipt) = receipt {
            match error.as_ref() {
                None => {
                    self.settle_owned_data_send(receipt, None);
                }
                Some(error @ (QueueFull | SequenceExhausted)) => {
                    self.settle_owned_data_send(receipt, Some(error.into()));
                }
                Some(error @ (TimedOut | ChannelFailed | HostRejected)) => {
                    if self
                        .data_publication_state(receipt.owner.id())
                        .is_ok_and(|state| state.error.is_none() && state.execution_error.is_none())
                    {
                        self.settle_owned_data_send(receipt, Some(error.into()));
                    }
                }
                Some(Disconnected | TransportReplaced | TerminalFailure { .. } | Superseded) => (),
            }
        }
        self.effects
            .push_back(Effect::Timer(TimerEffect::Cancel { timer }));
        self.notifications
            .push_back(Notification::DataSendFinished { send, error });
    }

    fn next_data_effect(&mut self) -> Option<Effect> {
        use native::PayloadSender;
        let active = self.active.as_mut().and_then(Session::legacy_mut)?;
        for physical in active.payloads.values_mut() {
            let current = !active.scope.signaling_terminal
                && active
                    .state
                    .eligible(&physical.resource)
                    .is_some_and(|live| {
                        physical.current_data_publisher(active.scope.generation, live)
                    })
                && matches!(&physical.registration, crate::TopicChannel::Publisher(publisher) if self.desired.topics.publishers.contains(publisher));
            if !current {
                continue;
            }
            let effect = match (&mut physical.sender, physical.data_v1) {
                (Some(PayloadSender::Rtp(sender)), _) if sender.deadline().is_some() => sender
                    .next_effect(self.ids.operation(), self.data_now)
                    .map(Effect::DataChannel),
                (
                    Some(PayloadSender::Quic(sender)),
                    pulsebeam_proto::state::DataV1Binding::Quic(parameters),
                ) if sender.deadline().is_some() => {
                    let binding =
                        core::num::NonZeroU16::new(u16::try_from(parameters.binding_id).ok()?)?;
                    sender
                        .next_effect(self.ids.operation(), self.data_now)
                        .ok()
                        .flatten()
                        .map(|effect| {
                            let DataChannelEffect::Send {
                                operation,
                                generation,
                                channel,
                                payload,
                                ..
                            } = effect;
                            Effect::Quic(crate::QuicEffect::SendData(crate::QuicDataSend {
                                generation,
                                channel,
                                binding,
                                record_dd: parameters.record_dd,
                                operation,
                                payload,
                            }))
                        })
                }
                _ => None,
            };
            if effect.is_some() {
                self.schedule_data_expiry();
                return effect;
            }
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn test_native_owned(
        &self,
        reference: u64,
    ) -> Option<&pulsebeam_proto::state::ConfirmedState> {
        let state = &self.active.as_ref().and_then(Session::legacy)?.state;
        state
            .resources()
            .find(|resource| state.reference(resource) == Some(reference))
            .and_then(|resource| state.confirmed(resource))
    }

    /// True until both transport retirement and the physical DELETEs settle.
    /// A newer join can start in the same turn that clears this barrier.
    pub fn close_pending(&self) -> bool {
        self.closing.is_some()
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Whether accepted desired state publishes this local sender slot.
    /// Media silence/blanking is a host operation, not publication withdrawal.
    pub fn is_publishing(&self, slot: &MediaSlot) -> bool {
        let name = match slot {
            MediaSlot::LocalVideo(name) | MediaSlot::LocalAudio(name) => name,
            MediaSlot::RemoteVideo(_) | MediaSlot::RemoteAudio(_) => return false,
        };
        self.desired.publications.iter().any(|publication| {
            publication.slot == *name && publication.kind == slot.kind() && publication.active
        })
    }

    pub fn next_notification(&mut self) -> Option<Notification> {
        self.published_notifications.pop_front()
    }

    /// Query attachment authority across registration work and connection incarnations.
    pub fn publication_input_state(
        &self,
        input: crate::PublicationInputId,
    ) -> Option<crate::PublicationInputState> {
        self.resources.publication_input_state(input)
    }

    pub fn publication_input_control_current(
        &self,
        control: &crate::PublicationInputControl,
    ) -> bool {
        control.effect.is_some() && self.resources.input_control_current(control)
    }

    fn input_control(
        &self,
        mut control: crate::PublicationInputControl,
    ) -> crate::PublicationInputControl {
        if !self.desired.connected || control.operation.input().is_none() {
            return control;
        }
        let slot = match self
            .resources
            .publication_spec(crate::TrackOwner(control.operation.owner()))
            .and_then(|spec| spec.media_kind())
        {
            Some(crate::MediaKind::Video) => MediaSlot::LocalVideo(control.operation.slot().into()),
            Some(crate::MediaKind::Audio) => MediaSlot::LocalAudio(control.operation.slot().into()),
            None => return control,
        };
        // A replacement attempt owns a new graph, even while the old session drains.
        let target = if let Some(attempt) = &self.attempt {
            attempt
                .resources
                .as_ref()
                .and_then(|resources| {
                    resources.slots.iter().find(|binding| {
                        binding.slot == slot && !resources.reserved_mids.contains(&binding.mid)
                    })
                })
                .map(|binding| crate::PublicationInputTarget {
                    generation: attempt.generation,
                    binding: binding.clone(),
                })
        } else {
            self.active
                .as_ref()
                .and_then(Session::legacy)
                .filter(|_| self.source_preparation(&slot).readiness == SourceReadiness::Ready)
                .and_then(|active| {
                    active
                        .coordinates
                        .get(&slot)
                        .and_then(Option::as_ref)
                        .map(|binding| crate::PublicationInputTarget {
                            generation: active.generation,
                            binding: binding.clone(),
                        })
                })
        };
        control.target = target;
        control
    }

    fn deliver_completed_data(
        resources: &mut crate::track::TrackResources,
        selectors: &selectors::Selectors,
        state: &NativeState,
        notifications: &mut VecDeque<Notification>,
        subscriber: &crate::TopicSubscriber,
        publication_id: &str,
        unit: crate::data_v1::AssembledUnit,
    ) {
        let owners =
            resources.receive_admitted_data_v1(subscriber, publication_id, unit, |owner| {
                selectors.contains_data_match(owner, state, subscriber)
            });
        if !owners.is_empty() {
            notifications.push_back(Notification::DataReady { owners });
        }
    }

    fn project_topic_bindings(&mut self) {
        let session = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .filter(|session| self.closing.is_none() && !session.signaling_terminal);
        let mut changed = false;
        for status in &mut self.snapshot.topics.publishers {
            let registration = &status.registration;
            let ready = session.and_then(|session| {
                let resource = crate::native_state::Resource::Publication {
                    kind: pulsebeam_proto::state::TrackKind::Data,
                    track_id: registration.topic.clone(),
                };
                let live = session.state.eligible(&resource)?;
                let channel = *session.payload_resources.get(&resource)?;
                let physical = session.payloads.get(&channel)?;
                if !matches!(&physical.registration, crate::TopicChannel::Publisher(current) if current == registration) {
                    return None;
                }
                let prepared = session.data_preparations.get(&channel).and_then(|result| result.as_ref().ok());
                let has_control = session.reliable_data_enabled
                    && session.state.reference(&resource).is_some_and(|reference| reference != 0);
                physical.prepared_publisher(session.generation, channel, live, prepared, has_control)?;
                Some((channel, live.track.as_ref()?.publication_id.as_str()))
            });
            let channel = ready.map(|(channel, _)| channel);
            let publication = ready.map(|(_, publication)| publication);
            if status.channel != channel || status.publication_id.as_deref() != publication {
                status.channel = channel;
                status.publication_id = publication.map(String::from);
                changed = true;
            }
        }
        for status in &mut self.snapshot.topics.subscribers {
            let channel = session.and_then(|session| {
                let registration = &status.registration;
                let selector = crate::TrackSelector {
                    room: registration.room.clone(),
                    participant_id: registration.participant_id.clone(),
                    track_id: registration.topic.clone(),
                };
                let resource = if session.state.web_byte_receivers() {
                    crate::native_state::Resource::ByteReception(selector)
                } else {
                    crate::native_state::Resource::LogicalData(selector)
                };
                let channel = *session.payload_resources.get(&resource)?;
                let physical = session.payloads.get(&channel)?;
                (matches!(&physical.registration, crate::TopicChannel::Subscriber(current) if current == registration)
                    && native::logical_payload_ready(session, &resource))
                .then_some(channel)
            });
            if status.channel != channel {
                status.channel = channel;
                status.publishers = usize::from(channel.is_some());
                changed = true;
            }
        }
        if changed {
            self.bump_snapshot();
            self.notifications.push_back(Notification::SnapshotChanged);
        }
    }

    fn flush_notifications(&mut self) -> Result<(), AgentError> {
        if self.transport != Transport::Lite {
            self.project_topic_bindings();
        }
        self.progress_pending_data_sends();
        let failed_sets: Vec<_> = self.resources.failed_data_set_owners().collect();
        for owner in failed_sets {
            self.close_subscription_selector(owner);
        }
        self.publish_notifications();
        if self.transport == Transport::Lite {
            self.schedule_data_expiry();
            return Ok(());
        }
        // Failed notification processing must not retain stale input grants.
        self.reconcile_input_controls();
        self.reconcile_observation_controls();
        if let Some(active) = self.active.as_mut().and_then(Session::legacy_mut) {
            for physical in active
                .payloads
                .values_mut()
                .filter(|physical| physical.sender.is_some())
            {
                let current = !active.scope.signaling_terminal
                    && active
                        .state
                        .eligible(&physical.resource)
                        .is_some_and(|live| {
                            physical.current_data_publisher(active.scope.generation, live)
                        })
                    && matches!(&physical.registration, crate::TopicChannel::Publisher(publisher) if self.desired.topics.publishers.contains(publisher));
                physical.settle_data_sender(
                    active.scope.generation,
                    self.data_now,
                    !current,
                    &mut self.published_notifications,
                );
            }
        }
        self.schedule_data_expiry();
        Ok(())
    }

    fn publish_notifications(&mut self) {
        while let Some(notification) = self.notifications.pop_front() {
            if matches!(notification, Notification::SnapshotChanged)
                && self
                    .published_notifications
                    .contains(&Notification::SnapshotChanged)
            {
                continue;
            }
            self.published_notifications.push_back(notification);
        }
    }

    fn reconcile_input_controls(&mut self) {
        let controls: Vec<_> = self
            .resources
            .publication_inputs()
            .map(|control| self.input_control(control))
            .collect();
        for mut control in controls {
            if self.resources.input_control_changed(&control) {
                control.effect = Some(self.ids.operation());
                self.resources.update_input_control(&control);
                self.effects.push_back(Effect::PublicationInput(control));
            }
        }
    }

    /// Resolve the current receiver for a live exact subscription, without attaching playback.
    pub fn exact_subscription_receiver(&self, owner: u64) -> Option<crate::MediaObservationTarget> {
        let owner = TrackOwner(owner);
        self.resources
            .named_video_selector(owner)
            .and_then(|selector| self.named_video_observation_target(selector))
            .or_else(|| {
                self.resources
                    .named_audio_selector(owner)
                    .and_then(|selector| self.audio_observation_target(selector))
            })
    }

    fn reconcile_observation_controls(&mut self) {
        for id in self.resources.observation_requests() {
            let source = self.resources.audio_observation_source(id);
            let admission = self.resources.observation_admission(id);
            let authorized = if let Some(admission) = admission {
                self.admitted_media_current(admission)
            } else {
                source.is_none_or(|source| self.audio_source_authorized(id.owner(), source))
            };
            let target = if !authorized {
                None
            } else if let Some(admission) = admission {
                Some(admission.target.clone())
            } else if let Some(source) = source {
                self.audio_source_observation_target(source)
            } else {
                self.exact_subscription_receiver(id.owner())
            };
            let Some(mut control) = self.resources.observation_control(id, target) else {
                continue;
            };
            if !authorized {
                control.closed = true;
                control.target = None;
            }
            if self.resources.observation_control_changed(&control) {
                control.effect = Some(self.ids.operation());
                self.resources.update_observation_control(&control);
                self.effects.push_back(Effect::MediaObservation(control));
            }
        }
    }

    fn advance_credential_revision(&mut self) -> Result<u64, AgentError> {
        let revision = self
            .snapshot
            .credential_revision
            .checked_add(1)
            .ok_or(AgentError::CredentialRevisionExhausted)?;
        self.snapshot.credential_revision = revision;
        self.bump_snapshot();
        self.notifications.push_back(Notification::SnapshotChanged);
        Ok(revision)
    }

    fn replace_desired(&mut self, mut desired: DesiredState) -> Result<(), AgentError> {
        desired.normalize();
        desired.validate()?;
        if desired.revision < self.declared.revision {
            return Err(AgentError::StaleDesiredRevision {
                received: desired.revision,
                accepted: self.declared.revision,
            });
        }
        if desired.revision == self.declared.revision {
            return if desired == self.declared {
                Ok(())
            } else {
                Err(AgentError::ConflictingDesiredRevision(desired.revision))
            };
        }
        let owned_slots = self.resources.publication_slots();
        for publication in &desired.publications {
            let spec = match publication.kind {
                crate::MediaKind::Video => crate::TrackSpec::Video {
                    track_id: publication.track_id.clone(),
                },
                crate::MediaKind::Audio => crate::TrackSpec::Audio {
                    track_id: publication.track_id.clone(),
                },
            };
            if owned_slots.contains(&publication.slot) || self.resources.has_publication(&spec) {
                return Err(crate::TrackResourceError::AlreadyOwned.into());
            }
        }
        if !desired.video.is_empty() && self.resources.has_video()
            || desired.audio.has_demand() && self.resources.has_audio_subscriptions()
        {
            return Err(crate::TrackResourceError::AlreadyOwned.into());
        }
        let effective = self.effective_desired(&desired)?;
        self.local_bindings.clear();
        for publication in &desired.publications {
            self.local_bindings
                .insert(publication.media_slot(), publication.track_id.clone());
        }
        self.declared = desired;
        self.apply_desired(effective)
    }

    fn merged_topics(
        &self,
        mut owned: crate::TopicRegistrations,
    ) -> Result<crate::TopicRegistrations, AgentError> {
        owned
            .publishers
            .extend(self.declared.topics.publishers.iter().cloned());
        owned
            .subscribers
            .extend(self.declared.topics.subscribers.iter().cloned());
        owned.normalize();
        owned.publishers.dedup();
        owned.subscribers.dedup();
        owned.validate()?;
        Ok(owned)
    }

    fn effective_desired(&mut self, declared: &DesiredState) -> Result<DesiredState, AgentError> {
        let mut desired = declared.clone();
        desired.publications.extend(self.resources.publications());
        let owned = self.resources.registrations();
        desired.topics.publishers.extend(owned.publishers);
        desired.topics.subscribers.extend(owned.subscribers);
        desired.normalize();
        desired.topics.publishers.dedup();
        desired.topics.subscribers.dedup();
        if self.resources.has_video() {
            desired.video = self.resources.video_projection()?;
        }
        if self.resources.has_audio_subscriptions() {
            desired.audio = self.resources.audio_projection();
        }
        desired.validate()?;
        Ok(desired)
    }

    fn refresh_resources(&mut self) -> Result<(), AgentError> {
        if self.resources.is_empty() && self.desired == self.declared {
            return Ok(());
        }
        let effective = self.effective_desired(&self.declared.clone())?;
        self.apply_desired(effective)
    }

    fn apply_desired(&mut self, desired: DesiredState) -> Result<(), AgentError> {
        if self.desired == desired {
            return Ok(());
        }
        let video_changed = self.desired.video != desired.video;
        let intent_changed = self.desired.publications != desired.publications
            || video_changed
            || self.desired.audio != desired.audio
            || self.desired.rtp_sources != desired.rtp_sources;
        let topics_changed = self.desired.topics != desired.topics;
        let previous_video_count = self.desired.video.len();
        self.desired = desired;
        self.snapshot.desired_revision = self.desired.revision;
        self.bump_snapshot();
        if video_changed {
            agent_log!(
                self,
                Debug,
                "desired video subscriptions changed revision={} previous_count={} current_count={}",
                self.desired.revision,
                previous_video_count,
                self.desired.video.len(),
            );
        }
        agent_log!(
            self,
            Debug,
            "accepted desired state revision={} connected={} publications={} video_subscriptions={} pinned_audio={}",
            self.desired.revision,
            self.desired.connected,
            self.desired.publications.len(),
            self.desired.video.len(),
            self.desired.audio.pinned.len(),
        );
        if topics_changed {
            crate::TopicSnapshot::publish(&self.desired.topics, &mut self.snapshot);
        }
        if intent_changed || topics_changed {
            self.intent_dirty = true;
        }

        if self.desired.connected {
            if self.closing.is_none() && self.attempt.is_none() && self.retry.is_none() {
                if self.snapshot.terminal_failure.is_some() {
                    return Ok(());
                } else if self.active.is_none() {
                    if self.snapshot.desired_room.is_some() {
                        self.start_attempt(AttemptMode::Fresh);
                    }
                } else if self.intent_dirty {
                    self.request_reconciliation();
                }
            } else if self.intent_dirty {
                self.request_reconciliation();
            }
        } else {
            self.set_connection_recovery(None);
            self.begin_close();
        }
        Ok(())
    }

    fn set_presence(&mut self, room: Option<String>) -> Result<(), AgentError> {
        if self.participant_superseded() {
            return Err(AgentError::Replaced);
        }
        if let Some(room) = room.as_deref() {
            crate::validate_room_name(room)?;
        }
        let unchanged = self.snapshot.desired_room == room;
        if unchanged && self.snapshot.terminal_failure.is_none() {
            if room.is_some() && !self.desired.connected {
                self.connect()?;
            }
            return Ok(());
        }
        if !unchanged {
            self.latest_create = None;
        }
        let previous_failure = if unchanged && room.is_some() {
            self.snapshot.terminal_failure.take()
        } else {
            None
        };
        self.snapshot.desired_room = room;
        self.snapshot.join_revision = self.snapshot.join_revision.saturating_add(1);
        self.snapshot.connection_recovery =
            previous_failure.map(|failure| crate::ConnectionRecovery {
                join_revision: self.snapshot.join_revision,
                failure,
            });
        self.snapshot.room_id = None;
        self.snapshot.accepted_join_revision = None;
        self.clear_observed_state();
        self.notifications.push_back(Notification::SnapshotChanged);
        if !self.desired.connected {
            if self.snapshot.desired_room.is_some() {
                self.connect()?;
            }
        } else {
            self.snapshot.terminal_failure = None;
            self.begin_close();
        }
        Ok(())
    }

    fn connect(&mut self) -> Result<(), AgentError> {
        if self.participant_superseded() {
            return Err(AgentError::Replaced);
        }
        if !self.desired.connected {
            let mut desired = self.declared.clone();
            desired.revision = desired.revision.saturating_add(1);
            desired.connected = true;
            self.replace_desired(desired)?;
        }
        if self.snapshot.terminal_failure.is_some() {
            self.reconnect();
        } else if self.active.is_none()
            && self.attempt.is_none()
            && self.closing.is_none()
            && self.retry.is_none()
        {
            self.start_attempt(AttemptMode::Fresh);
        }
        Ok(())
    }

    fn participant_superseded(&self) -> bool {
        self.snapshot
            .terminal_failure
            .as_ref()
            .is_some_and(|failure| failure.class == FailureClass::ParticipantSuperseded)
    }

    fn disconnect(&mut self) -> Result<(), AgentError> {
        if self.desired.connected {
            let mut desired = self.declared.clone();
            desired.revision = desired.revision.saturating_add(1);
            desired.connected = false;
            self.replace_desired(desired)?;
        }
        Ok(())
    }

    fn reconnect(&mut self) {
        if self.participant_superseded() {
            return;
        }
        if !self.desired.connected || self.closing.is_some() || self.attempt.is_some() {
            return;
        }
        if let Some(retry) = self.retry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
        }
        self.snapshot.terminal_failure = None;
        self.retry_attempts = 0;
        let mode = if let Some(active) = self.active.as_ref() {
            self.fence_signaling(active.generation);
            AttemptMode::Replace
        } else {
            AttemptMode::Fresh
        };
        self.start_attempt(mode);
    }

    fn successor(&self) -> Option<&pulsebeam_proto::state::SuccessorReceipt> {
        let active = self.active.as_ref()?;
        if active.room_id != self.snapshot.desired_room || active.room_id.is_none() {
            return None;
        }
        active.successor.as_ref()
    }

    fn start_attempt(&mut self, mode: AttemptMode) {
        self.admission_denial = None;
        if self.snapshot.terminal_failure.is_some()
            || (self.transport == Transport::Lite && self.snapshot.desired_room.is_none())
        {
            return;
        }
        if self.replacing_joined(mode) && self.successor().is_none() {
            self.fail_terminal(Failure {
                class: FailureClass::ResourceExpired,
                message: "joined recovery receipt unavailable; rejoin explicitly".into(),
            });
            return;
        }
        // Retain late-response cleanup fences rather than evicting unknown admissions.
        if admission::cleanup_capacity(&self.orphaned_creates) == 0 {
            self.fail_terminal(Failure {
                class: FailureClass::InvalidConfiguration,
                message: "pending admission cleanup capacity exhausted".into(),
            });
            return;
        }
        debug_assert!(self.attempt.is_none());
        let generation = self.ids.generation();
        let topic_registrations = self.desired.topics.clone();
        agent_log!(
            self,
            Info,
            "starting connection attempt mode={mode:?} generation={}",
            generation.get()
        );
        self.attempt = Some(Attempt {
            quic: None,
            generation,
            join_revision: self.snapshot.join_revision,
            room: self.snapshot.desired_room.clone(),
            mode,
            stage: AttemptStage::Offering,
            bootstrap_anchor: None,
            resources: None,
            request: None,
            candidate: None,
            transport_connected: false,
            signaling_open: false,
            early_signaling: VecDeque::new(),
            topic_registrations,
            open_channels: BTreeSet::new(),
            media_preparation: None,
            data_preparations: BTreeMap::new(),
        });
        if self.transport == Transport::Quic {
            self.start_quic_bootstrap(generation);
            return;
        }
        if self.transport == Transport::Lite {
            self.effects
                .push_back(Effect::Lite(crate::LiteEffect::Prepare { generation }));
            if self.active.is_none() {
                self.snapshot.generation = Some(generation);
            }
            self.update_attempt_state();
            return;
        }
        let data_channels = vec![DataChannelSpec {
            label: SCTP_RESOURCE_LABEL.to_string(),
            ordered: false,
            reliability: DataChannelReliability::MaxRetransmits(0),
            negotiated_id: Some(SCTP_RESOURCE_CHANNEL),
        }];
        self.effects.push_back(Effect::Rtc(RtcEffect::CreateOffer {
            generation,
            data_channels,
        }));
        if mode == AttemptMode::Fresh && self.active.is_none() {
            self.snapshot.generation = Some(generation);
            self.set_connection_state(ConnectionState::CreatingOffer);
        } else {
            self.set_connection_state(ConnectionState::Reconnecting);
        }
    }

    fn handle_rtc(&mut self, event: RtcEvent) -> Result<(), AgentError> {
        match event {
            RtcEvent::OfferCreated {
                generation,
                offer,
                resources,
            } => self.offer_created(generation, offer, resources),
            RtcEvent::AnswerApplied {
                generation,
                preparation,
            } => {
                if let Some(attempt) = self.attempt.as_mut()
                    && attempt.generation == generation
                    && attempt.stage == AttemptStage::ApplyingAnswer
                    && attempt.media_preparation.is_none()
                {
                    attempt.media_preparation = Some(preparation.and_then(|bindings| {
                        let resources = attempt
                            .resources
                            .as_ref()
                            .ok_or(crate::client_sdp::Error::Observation)?;
                        let candidate = attempt
                            .candidate
                            .as_ref()
                            .and_then(|candidate| candidate.web.as_ref())
                            .ok_or(crate::client_sdp::Error::Observation)?;
                        crate::rtc_preparation::prepare_bootstrap_bindings(
                            bindings,
                            &resources.slots,
                            &candidate.rtp,
                        )
                    }));
                    self.update_attempt_state();
                    self.try_activate()?;
                }
                Ok(())
            }
            RtcEvent::MediaPrepared {
                generation,
                operation,
                slots,
                outcome,
                preparation,
            } => {
                if self
                    .active
                    .as_ref()
                    .and_then(Session::legacy)
                    .and_then(|active| active.media_allocation.as_ref())
                    .is_some_and(|pending| pending.operation == operation)
                {
                    self.media_allocated(generation, operation, slots, outcome, preparation);
                } else {
                    self.media_retired(generation, operation, outcome, preparation);
                }
                Ok(())
            }
            RtcEvent::MediaObserved {
                generation,
                bindings,
            } => {
                self.media_observed(generation, bindings);
                Ok(())
            }
            RtcEvent::BootstrapRejected {
                generation,
                message,
            } => {
                if self.attempt.as_ref().is_some_and(|attempt| {
                    attempt.generation == generation
                        && attempt.stage == AttemptStage::ApplyingAnswer
                        && attempt.media_preparation.is_none()
                }) {
                    self.fail_attempt(Failure::protocol(message));
                }
                Ok(())
            }
            RtcEvent::InitializationFailed { generation, class } => {
                if self.attempt.as_ref().is_some_and(|attempt| {
                    attempt.generation == generation && attempt.stage == AttemptStage::Offering
                }) {
                    let message = match class {
                        FailureClass::Unsupported => "required WebRTC features are unavailable",
                        FailureClass::Initialization => "WebRTC setup failed",
                        _ => return Ok(()),
                    };
                    self.fail_attempt(Failure {
                        class,
                        message: message.into(),
                    });
                }
                Ok(())
            }
            RtcEvent::Connected { generation } => {
                if let Some(attempt) = self.attempt.as_mut()
                    && attempt.generation == generation
                {
                    attempt.transport_connected = true;
                    self.update_attempt_state();
                    self.try_activate()?;
                }
                Ok(())
            }
            RtcEvent::Disconnected { generation } => {
                if self
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.generation == generation)
                {
                    self.fail_attempt(Failure::transient("candidate transport disconnected"));
                } else if self.active.as_ref().is_some_and(|session| {
                    session.generation == generation && !session.signaling_terminal
                }) {
                    self.fence_signaling(generation);
                    if self.desired.connected
                        && self.snapshot.terminal_failure.is_none()
                        && self.attempt.is_none()
                        && self.retry.is_none()
                    {
                        self.set_connection_recovery(Some(Failure::transient(
                            "transport disconnected",
                        )));
                        self.start_attempt(AttemptMode::Replace);
                    }
                }
                Ok(())
            }
            RtcEvent::Failed { generation, .. } => {
                if self
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.generation == generation)
                {
                    self.fail_attempt(Failure::transient("candidate transport failed"));
                } else {
                    self.retry_lost_transport(generation, Failure::transient("transport failed"));
                }
                Ok(())
            }
            RtcEvent::Closed { generation } => {
                self.transport_closed(generation);
                Ok(())
            }
        }
    }

    fn cancel_renewal(&mut self, generation: Generation) {
        if let Some(renewal) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation)
            .and_then(|active| active.pending_renewal.take())
        {
            self.cancel_credential_work(renewal);
        }
    }

    fn cancel_media(&mut self, generation: Generation) {
        if let Some(pending) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| active.generation == generation)
            .and_then(|active| active.media_allocation.take())
        {
            self.effects
                .push_back(Effect::Rtc(RtcEffect::CancelMediaPreparation {
                    generation,
                    operation: pending.operation,
                }));
        }
        if let Some(pending) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| active.generation == generation)
            .and_then(|active| active.media_retirement.take())
        {
            self.effects
                .push_back(Effect::Rtc(RtcEffect::CancelMediaPreparation {
                    generation,
                    operation: pending.operation,
                }));
        }
    }

    fn retry_lost_transport(&mut self, generation: Generation, failure: Failure) {
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.generation == generation && !active.signaling_terminal)
        {
            return;
        }
        if failure.class != FailureClass::Transient {
            self.fail_terminal(failure);
            return;
        }
        self.fence_signaling(generation);
        if self.desired.connected
            && self.snapshot.terminal_failure.is_none()
            && self.attempt.is_none()
            && self.retry.is_none()
        {
            self.notify_failure(failure.clone());
            self.set_connection_recovery(Some(failure));
            self.start_attempt(AttemptMode::Replace);
        }
    }

    fn retire_attempt_transport(&mut self, attempt: &Attempt) -> bool {
        if self.transport == Transport::Quic && attempt.quic.is_none() {
            return false;
        }
        self.close_transport(attempt.generation);
        true
    }

    fn close_transport(&mut self, generation: Generation) {
        self.effects.push_back(match self.transport {
            Transport::Sdp => Effect::Rtc(RtcEffect::Close { generation }),
            Transport::Quic => Effect::Quic(crate::QuicEffect::Close { generation }),
            Transport::Lite => Effect::Lite(crate::LiteEffect::Close { generation }),
        });
    }

    fn transport_closed(&mut self, generation: Generation) {
        if let Some(closing) = self.closing.as_mut() {
            let _ = closing.generations.remove(&generation);
            self.finish_close_if_ready();
        }
    }

    fn fence_signaling(&mut self, generation: Generation) {
        self.cancel_renewal(generation);
        self.cancel_media(generation);
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation)
        {
            if matches!(active, Session::Lite(_)) && !active.signaling_terminal {
                self.effects
                    .push_back(Effect::Lite(crate::LiteEffect::Fence { generation }));
            }
            active.signaling_terminal = true;
            if let Some(legacy) = active.legacy_mut() {
                for physical in legacy.payloads.values_mut() {
                    physical.rtp_receiver = None;
                }
            }
            self.hide_catalog();
        }
        self.pending_signal = None;
        self.cancel_signal_retry();
        self.cancel_reconciliation();
    }

    fn offer_created(
        &mut self,
        generation: Generation,
        offer: String,
        resources: OfferResources,
    ) -> Result<(), AgentError> {
        let Some(attempt) = self.attempt.as_ref() else {
            return Ok(());
        };
        if attempt.generation != generation || attempt.stage != AttemptStage::Offering {
            return Ok(());
        }
        validate_offer(&offer, &resources, &attempt.topic_registrations)?;
        let request = self.create_request(&offer)?;
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.bootstrap_anchor = crate::effect::bundle_anchor(&offer).map(str::to_owned);
            attempt.resources = Some(resources);
        }
        self.submit_create(request);
        Ok(())
    }

    fn submit_create(&mut self, mut request: HttpRequest) {
        let Some(attempt) = self.attempt.as_mut() else {
            return;
        };
        let generation = attempt.generation;
        request.headers.push(admission::idempotency_header(
            self.request_namespace,
            generation,
        ));
        let predecessor = self
            .active
            .as_ref()
            .map(|session| session.resource_uri.clone());
        let operation = self.ids.operation();
        let credential = Credential {
            token: self.config.token.clone(),
            revision: self.config_credential_revision,
        };
        let maximum_attempts = self
            .config
            .retry
            .maximum_attempts
            .min(admission::cleanup_capacity(&self.orphaned_creates));
        match CreateRequest::capture(
            operation,
            credential,
            generation,
            request,
            predecessor,
            maximum_attempts,
        ) {
            Ok((mut request, effect)) => {
                request.issued_at = self.data_now;
                self.latest_create = Some(generation);
                attempt.stage = AttemptStage::Requesting;
                attempt.request = Some(request);
                self.effects.push_back(Effect::Http(effect));
                self.update_attempt_state();
            }
            Err(_) => self.fail_attempt(Failure {
                class: FailureClass::RetryExhausted,
                message: "native admission request cannot be claimed".into(),
            }),
        }
    }

    fn retry_creation(&mut self) {
        let operation = self.ids.operation();
        let result = self
            .attempt
            .as_mut()
            .filter(|attempt| attempt.stage == AttemptStage::Requesting)
            .and_then(|attempt| attempt.request.as_mut())
            .map(|request| request.retry(operation));
        match result {
            Some(Ok(effect)) => {
                self.effects.push_back(Effect::Http(effect));
                self.update_attempt_state();
            }
            Some(Err(_)) => self.fail_attempt(Failure {
                class: FailureClass::RetryExhausted,
                message: "native admission retry budget exhausted".into(),
            }),
            None => {}
        }
    }

    fn retry_uncertain_creation(&mut self, revision: u64, failure: Failure) {
        self.credential_outcome(
            revision,
            crate::CredentialStatus::Uncertain,
            Some(failure.clone()),
        );
        self.notify_failure(failure.clone());
        self.set_connection_recovery(Some(failure));
        if self
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.request.as_ref())
            .is_some_and(CreateRequest::can_retry)
        {
            self.schedule_retry_target(RetryTarget::Creation, Duration::ZERO);
        } else {
            self.fail_attempt(Failure {
                class: FailureClass::RetryExhausted,
                message: "native admission retry budget exhausted".into(),
            });
        }
    }

    fn handle_http(&mut self, event: HttpEvent) -> Result<(), AgentError> {
        match event {
            HttpEvent::Cancelled { operation } => {
                self.orphaned_creates.retain_mut(|claim| {
                    claim.operations.retain(|alias| *alias != operation);
                    !claim.operations.is_empty()
                });
                Ok(())
            }
            HttpEvent::Response {
                operation,
                response,
            } => self.http_response(operation, response),
            HttpEvent::Failed { operation, .. } => {
                if self.credential_http_failed(operation) {
                    return Ok(());
                }
                if self.remove_delete(operation) {
                    return Ok(());
                }
                if let Some(revision) = self
                    .attempt
                    .as_mut()
                    .filter(|attempt| attempt.stage == AttemptStage::Requesting)
                    .and_then(|attempt| attempt.request.as_mut())
                    .and_then(|request| {
                        request
                            .failed(operation)
                            .then_some(request.credential.revision)
                    })
                {
                    self.retry_uncertain_creation(
                        revision,
                        Failure::transient("native admission outcome is uncertain"),
                    );
                }
                Ok(())
            }
        }
    }

    fn handle_unavailable_attempt(&mut self, operation: OperationId) -> bool {
        let has_successor = self.successor().is_some();
        if let Some(attempt) = self.attempt.as_mut()
            && let Some(request) = attempt.request.as_mut()
            && request.is_latest_receipt(operation, self.latest_create)
        {
            if attempt.candidate.is_some() {
                // The authenticated 201 already settled this receipt family.
                return true;
            }
            if attempt.mode != AttemptMode::Replace || attempt.room.is_none() || !has_successor {
                return false;
            }
            let answered = request.responded(operation, true).is_some();
            if attempt.stage == AttemptStage::Requesting
                && request.operation == operation
                && answered
            {
                let revision = request.credential.revision;
                if let Some(retry) = self.retry.take() {
                    self.effects
                        .push_back(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
                }
                self.fail_uncertain_admission(
                    revision,
                    Failure::transient("pinned native attempt is unavailable"),
                );
            }
            return true;
        }
        self.active.as_ref().is_some_and(|active| {
            active
                .create_receipts
                .as_ref()
                .is_some_and(|receipts| receipts.is_latest_receipt(operation, self.latest_create))
        })
    }

    fn http_response(
        &mut self,
        operation: OperationId,
        response: HttpResponse,
    ) -> Result<(), AgentError> {
        if self.credential_http_response(operation, &response) {
            return Ok(());
        }
        if self.remove_delete(operation) {
            return Ok(());
        }
        if let Some(request) = self
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.request.as_ref())
            && request.is_latest_receipt(operation, self.latest_create)
            && !response.direct(&request.request.uri)
        {
            return self.handle_http(HttpEvent::Failed {
                operation,
                message: "admission response did not come from the requested endpoint".into(),
            });
        }
        if let Some(receipts) = self
            .active
            .as_ref()
            .and_then(|active| active.create_receipts.as_ref())
            && receipts.is_latest_receipt(operation, self.latest_create)
            && !response.direct(&receipts.endpoint)
        {
            return Ok(());
        }
        if admission::attempt_unavailable(&response) && self.handle_unavailable_attempt(operation) {
            return Ok(());
        }
        if matches!(response.status, 409 | 410)
            && (self
                .attempt
                .as_ref()
                .and_then(|attempt| attempt.request.as_ref())
                .is_some_and(|request| request.is_latest_receipt(operation, self.latest_create))
                || self.active.as_ref().is_some_and(|active| {
                    active.create_receipts.as_ref().is_some_and(|receipts| {
                        receipts.is_latest_receipt(operation, self.latest_create)
                    })
                }))
        {
            if let Some(failure) = classify_http_failure(response.status) {
                if let Some(request) = self
                    .attempt
                    .as_mut()
                    .and_then(|attempt| attempt.request.as_mut())
                {
                    let _ = request.responded(operation, true);
                }
                let revision = self
                    .attempt
                    .as_ref()
                    .and_then(|attempt| attempt.request.as_ref())
                    .map(|request| request.credential.revision);
                if let Some(revision) = revision {
                    self.fail_uncertain_admission(revision, failure);
                } else {
                    self.fail_terminal(failure);
                }
            }
            return Ok(());
        }
        if let Some(index) = self
            .orphaned_creates
            .iter()
            .position(|claim| claim.operations.contains(&operation))
        {
            let mut orphan = self.orphaned_creates.swap_remove(index);
            if let Ok(uri) = session_location(&orphan.endpoint, &response)
                && orphan.predecessor.as_ref() != Some(&uri)
                && self
                    .active
                    .as_ref()
                    .is_none_or(|active| active.resource_uri != uri)
                && self
                    .attempt
                    .as_ref()
                    .and_then(|a| a.candidate.as_ref())
                    .is_none_or(|c| c.scope.resource_uri != uri)
            {
                // All retries of this claim name the same physical resource.
                self.emit_untracked_delete(uri, orphan.credential.token);
            } else {
                orphan.operations.retain(|alias| *alias != operation);
                if !orphan.operations.is_empty() {
                    self.orphaned_creates.push(orphan);
                }
            }
            return Ok(());
        }
        let pending = response.status == 202;
        let failure = (!pending)
            .then(|| classify_http_failure(response.status))
            .flatten();
        let (mode, generation, credential, uncertain, current) = match self.attempt.as_mut() {
            Some(attempt) if attempt.stage == AttemptStage::Requesting => {
                let Some(request) = attempt.request.as_mut() else {
                    return Ok(());
                };
                let Some(uncertain) = request.responded(
                    operation,
                    pending
                        || failure
                            .as_ref()
                            .is_some_and(|failure| failure.class != FailureClass::Authorization),
                ) else {
                    return Ok(());
                };
                (
                    attempt.mode,
                    attempt.generation,
                    request.credential.clone(),
                    uncertain,
                    request.operation == operation,
                )
            }
            Some(_) | None => return Ok(()),
        };
        agent_log!(
            self,
            Debug,
            "received native response mode={mode:?} generation={} operation={} status={}",
            generation.get(),
            operation.get(),
            response.status,
        );
        let credential_revision = credential.revision;
        if pending {
            if current {
                // The edge has not completed this request. Keep the exact POST
                // and use the server's minimum retry interval, not a new claim.
                self.schedule_retry_target(RetryTarget::Creation, Duration::from_secs(1));
            }
            return Ok(());
        }
        if let Some(failure) = failure {
            if !current
                && !matches!(
                    failure.class,
                    FailureClass::ParticipantSuperseded | FailureClass::ResourceExpired
                )
            {
                return Ok(());
            }
            if failure.class == FailureClass::Authorization && !uncertain {
                self.reject_admission_credential(credential_revision, mode, failure);
            } else if failure.class == FailureClass::Transient {
                self.retry_uncertain_creation(credential_revision, failure);
            } else {
                self.fail_uncertain_admission(credential_revision, failure);
            }
            return Ok(());
        }
        if self.transport == Transport::Quic {
            let result = self.quic_bootstrap_response(&response, credential);
            match result {
                Ok(()) => {
                    if let Some(retry) = self.retry.take() {
                        self.effects
                            .push_front(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
                    }
                    if let Some(request) = self
                        .attempt
                        .as_mut()
                        .and_then(|attempt| attempt.request.as_mut())
                    {
                        for operation in request.accept() {
                            self.effects
                                .push_front(Effect::Http(HttpEffect::Cancel { operation }));
                        }
                    }
                }
                Err(message) if message == "QUIC bootstrap expired" => {
                    self.fail_attempt(Failure::transient(message));
                }
                Err(message) => {
                    self.fail_uncertain_admission(credential_revision, Failure::protocol(message));
                }
            }
            return Ok(());
        }
        let Some(attempt) = &self.attempt else {
            return Ok(());
        };
        let Some(post) = &attempt.request else {
            return Ok(());
        };
        let uri = match session_location(&post.request.uri, &response) {
            Ok(uri) if post.predecessor.as_ref() != Some(&uri) => uri,
            result => {
                let message = result
                    .err()
                    .unwrap_or_else(|| "create reused the current resource".into());
                self.fail_uncertain_admission(credential_revision, Failure::protocol(message));
                return Ok(());
            }
        };
        let parsed = parse_create_response(
            self.transport,
            &response,
            generation,
            credential.clone(),
            uri.clone(),
        );
        let (mut candidate, effect) = match parsed {
            Ok((candidate, effect))
                if candidate.scope.room_id == attempt.room
                    && self.active.as_ref().is_none_or(|prior| {
                        candidate.scope.connection_id != prior.connection_id
                            && (attempt.mode != AttemptMode::Replace
                                || candidate.scope.participant_id == prior.participant_id)
                    }) =>
            {
                (candidate, effect)
            }
            result => {
                let message = result.err().unwrap_or_else(|| {
                    "create response does not match requested physical identity".into()
                });
                self.accept_create();
                self.emit_untracked_delete(uri, credential.token);
                self.fail_uncertain_admission(credential_revision, Failure::protocol(message));
                return Ok(());
            }
        };
        candidate.scope.create_receipts = Some(post.accepted_receipts());
        self.accept_create();
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.candidate = Some(candidate);
        }
        self.effects.push_back(effect);
        self.update_attempt_state();
        Ok(())
    }

    fn accept_create(&mut self) {
        // Even an unusable answer can start predecessor drain.
        if let Some(active) = &mut self.active {
            active.successor = None;
        }
        if let Some(retry) = self.retry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
        }
        if let Some(attempt) = self.attempt.as_mut() {
            if let Some(request) = attempt.request.as_mut() {
                for operation in request.accept() {
                    self.effects
                        .push_back(Effect::Http(HttpEffect::Cancel { operation }));
                }
            }
            attempt.stage = AttemptStage::ApplyingAnswer;
        }
    }

    fn schedule_data_expiry(&mut self) {
        let receipt = if self.pending_signal.is_none() && self.signal_retry.is_none() {
            self.active
                .as_ref()
                .and_then(Session::legacy)
                .and_then(LegacySession::reliable_subscriber_control_deadline)
        } else {
            None
        };
        let due = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .into_iter()
            .flat_map(|session| session.payloads.values())
            .filter(|physical| physical.state == native::PayloadState::Active)
            .flat_map(|physical| {
                [
                    physical
                        .data_v1_receiver
                        .as_ref()
                        .and_then(|receiver| receiver.assembly_deadline()),
                    physical
                        .rtp_receiver
                        .as_ref()
                        .and_then(|receiver| receiver.deadline()),
                    physical
                        .sender
                        .as_ref()
                        .and_then(|sender| sender.wake_deadline(self.data_now)),
                ]
                .into_iter()
                .flatten()
            })
            .chain(receipt)
            .chain(
                self.active
                    .as_ref()
                    .and_then(Session::legacy)
                    .filter(|session| !session.signaling_terminal)
                    .and_then(|session| session.state.control_deadline()),
            )
            .min();
        if self.data_expiry.map(|(_, deadline)| deadline) == due {
            return;
        }
        if let Some((timer, _)) = self.data_expiry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer }));
        }
        if let Some(deadline) = due {
            let timer = self.ids.timer();
            self.data_expiry = Some((timer, deadline));
            self.effects.push_back(Effect::Timer(TimerEffect::Schedule {
                timer,
                after: deadline.saturating_sub(self.data_now),
            }));
        }
    }

    fn handle_timer(&mut self, event: TimerEvent) -> Result<(), AgentError> {
        match event {
            TimerEvent::Fired { timer } => {
                if let Some((pending, deadline)) = self.data_expiry
                    && timer == pending
                {
                    self.data_expiry = None;
                    self.data_now = self.data_now.max(deadline);
                    let mut rtp_due = Vec::new();
                    if let Some(active) = self.active.as_mut().and_then(Session::legacy_mut) {
                        for (&channel, physical) in &mut active.payloads {
                            if let Some(receiver) = &mut physical.data_v1_receiver {
                                receiver.expire(self.data_now);
                            }
                            if physical.state == native::PayloadState::Active
                                && physical
                                    .rtp_receiver
                                    .as_ref()
                                    .and_then(|receiver| receiver.deadline())
                                    .is_some_and(|ready| ready <= self.data_now)
                            {
                                rtp_due.push(channel);
                            }
                        }
                    }
                    for channel in rtp_due {
                        self.progress_rtp_receiver(channel, None);
                    }
                    if self
                        .active
                        .as_ref()
                        .and_then(Session::legacy)
                        .and_then(|session| session.state.control_deadline())
                        .is_some_and(|ready| ready <= self.data_now)
                    {
                        self.request_reconciliation();
                    }
                    if self.pending_signal.is_none()
                        && self
                            .active
                            .as_ref()
                            .and_then(Session::legacy)
                            .and_then(LegacySession::reliable_subscriber_control_deadline)
                            .is_some_and(|ready| ready <= self.data_now)
                    {
                        self.reconcile_current();
                    }
                    return Ok(());
                }
                if self.credential_timer(timer) {
                    return Ok(());
                }
                if self
                    .retry
                    .as_ref()
                    .is_some_and(|retry| retry.timer == timer)
                {
                    if let Some(retry) = self.retry.take()
                        && self.desired.connected
                    {
                        match retry.target {
                            RetryTarget::Connection(mode) => self.start_attempt(mode),
                            RetryTarget::Creation => self.retry_creation(),
                        }
                    }
                } else if self.reconciliation_wake == Some(timer) {
                    self.reconciliation_wake = None;
                    self.reconcile_current();
                } else if self.signal_retry == Some(timer) {
                    self.signal_retry = None;
                    self.request_reconciliation();
                } else if let Some(send) = self
                    .pending_data_sends
                    .iter()
                    .find_map(|(send, entry)| (entry.timer == timer).then_some(*send))
                    && let Some(entry) = self.pending_data_sends.remove(&send)
                {
                    self.finish_pending_data_send(
                        send,
                        timer,
                        entry.receipt,
                        Some(crate::DataSendFailure::TimedOut),
                    );
                }
            }
        }
        Ok(())
    }

    fn handle_data_channel(&mut self, event: DataChannelEvent) -> Result<(), AgentError> {
        if let DataChannelEvent::Sent {
            generation,
            channel,
            ..
        }
        | DataChannelEvent::SendFailed {
            generation,
            channel,
            ..
        } = &event
            && let Some(active) = self
                .active
                .as_mut()
                .and_then(Session::legacy_mut)
                .filter(|session| session.generation == *generation)
            && let Some(physical) = active.payloads.get_mut(channel)
        {
            match &mut physical.sender {
                Some(native::PayloadSender::Quic(sender)) => {
                    sender.handle(&event, self.data_now);
                }
                Some(native::PayloadSender::Rtp(sender)) => sender.settle(&event, self.data_now),
                None => (),
            }
            return Ok(());
        }
        match event {
            DataChannelEvent::Prepared {
                generation,
                channel,
                preparation,
            } => {
                let preparation = preparation.and_then(|properties| {
                    properties.validate().map_err(str::to_string)?;
                    Ok(properties)
                });
                let preparations = if let Some(attempt) = self.attempt.as_mut()
                    && attempt.generation == generation
                    && attempt.resources.as_ref().is_some_and(|resources| {
                        resources.signaling_channel == channel
                            || resources
                                .data_channels
                                .iter()
                                .any(|binding| binding.channel == channel)
                    }) {
                    Some(&mut attempt.data_preparations)
                } else if let Some(active) = self.active.as_mut().and_then(Session::legacy_mut)
                    && active.generation == generation
                    && !active.signaling_terminal
                    && (active.signaling_channel == channel
                        || active.payloads.contains_key(&channel))
                {
                    Some(&mut active.data_preparations)
                } else {
                    None
                };
                if let Some(preparations) = preparations {
                    let preparation = match (preparations.get(&channel), preparation) {
                        (Some(Err(error)), _) => Err(error.clone()),
                        (Some(Ok(old)), Ok(mut next)) => {
                            if old.stream_id != next.stream_id
                                || old.negotiated != next.negotiated
                                || old.ordered != next.ordered
                                || old.reliability != next.reliability
                                || matches!((old.association_max_channels, next.association_max_channels), (Some(old), Some(next)) if next < old)
                            {
                                Err("prepared channel identity changed".to_string())
                            } else {
                                next.association_max_channels = next
                                    .association_max_channels
                                    .or(old.association_max_channels);
                                Ok(next)
                            }
                        }
                        (_, preparation) => preparation,
                    };
                    let changed = preparations.get(&channel) != Some(&preparation);
                    preparations.insert(channel, preparation);
                    if changed
                        && let Some(active) = self
                            .active
                            .as_mut()
                            .and_then(Session::legacy_mut)
                            .filter(|active| {
                                active.generation == generation && !active.signaling_terminal
                            })
                    {
                        self.intent_dirty = true;
                        if active.signaling_channel != channel
                            && let Some(error) = active
                                .data_preparations
                                .get(&channel)
                                .and_then(|value| value.as_ref().err())
                                .cloned()
                            && let Some(physical) = active
                                .payloads
                                .get_mut(&channel)
                                .filter(|physical| physical.state == native::PayloadState::Active)
                        {
                            physical.clear_receiver();
                            physical.state = native::PayloadState::Closing;
                            if let Some(offer) = physical.offer.filter(|_| {
                                !matches!(
                                    physical.resource,
                                    crate::native_state::Resource::ByteReception(_)
                                )
                            }) {
                                active.state.report_logical_receiver(&physical.resource, offer,
                                    pulsebeam_proto::state::logical_receiver_report::Outcome::Failure(
                                        pulsebeam_proto::state::Failure { code: pulsebeam_proto::state::FailureCode::InternalFailure as i32, ..Default::default() }
                                    ))?;
                            } else if active.payload_resources.get(&physical.resource)
                                == Some(&channel)
                            {
                                active.state.stage(physical.resource.clone(), None)?;
                            }
                            self.intent_dirty = true;
                            self.effects
                                .push_back(Effect::Rtc(RtcEffect::CloseDataChannel {
                                    generation,
                                    channel,
                                }));
                            self.notifications
                                .push_back(Notification::ServerError(error));
                        }
                    }
                }
            }
            DataChannelEvent::Opened {
                generation,
                channel,
            } => {
                if let Some(attempt) = self.attempt.as_mut()
                    && attempt.generation == generation
                {
                    let recognized = if attempt
                        .resources
                        .as_ref()
                        .is_some_and(|resources| resources.signaling_channel == channel)
                    {
                        attempt.signaling_open = true;
                        true
                    } else if attempt.resources.as_ref().is_some_and(|resources| {
                        resources
                            .data_channels
                            .iter()
                            .any(|binding| binding.channel == channel)
                    }) {
                        let _ = attempt.open_channels.insert(channel);
                        true
                    } else {
                        false
                    };
                    if !recognized {
                        return Err(TopicError::UnknownChannel.into());
                    }
                    self.update_attempt_state();
                    self.try_activate()?;
                } else if self
                    .active
                    .as_ref()
                    .and_then(Session::legacy)
                    .is_some_and(|active| active.generation == generation)
                    && !self
                        .active
                        .as_ref()
                        .and_then(Session::legacy)
                        .is_some_and(|active| {
                            active.signaling_channel == channel
                                || active.web_resource_channel == Some(channel)
                                || active.payloads.contains_key(&channel)
                        })
                {
                    return Ok(());
                }
            }
            DataChannelEvent::Closed {
                generation,
                channel,
                reset_complete,
            } => {
                let signaling_closed =
                    self.active
                        .as_ref()
                        .and_then(Session::legacy)
                        .is_some_and(|active| {
                            active.generation == generation
                                && (active.signaling_channel == channel
                                    || active.web_resource_channel == Some(channel))
                                && !active.signaling_terminal
                        });
                if let Some(attempt) = self
                    .attempt
                    .as_mut()
                    .filter(|attempt| attempt.generation == generation)
                {
                    attempt.data_preparations.remove(&channel);
                }
                if let Some(active) = self
                    .active
                    .as_mut()
                    .and_then(Session::legacy_mut)
                    .filter(|active| active.generation == generation)
                {
                    active.data_preparations.remove(&channel);
                    if let Some(physical) = active.payloads.get_mut(&channel) {
                        physical.clear_receiver();
                        physical.settle_data_sender(
                            generation,
                            self.data_now,
                            true,
                            &mut self.notifications,
                        );
                        physical.sender = None;
                        if physical.state == native::PayloadState::Active {
                            physical.restart = !active.state.retaining(&physical.resource);
                        }
                        let previous_reset = matches!(
                            physical.state,
                            native::PayloadState::Closed {
                                reset_complete: true
                            }
                        );
                        let closed = native::PayloadState::Closed {
                            reset_complete: previous_reset || reset_complete,
                        };
                        if physical.state != closed {
                            physical.state = closed;
                            if let Some(offer) = physical.offer.filter(|_| {
                                !matches!(
                                    physical.resource,
                                    crate::native_state::Resource::ByteReception(_)
                                )
                            }) {
                                active.state.report_logical_receiver(&physical.resource, offer,
                                    pulsebeam_proto::state::logical_receiver_report::Outcome::Failure(
                                        pulsebeam_proto::state::Failure { code: pulsebeam_proto::state::FailureCode::ResourceGone as i32, ..Default::default() }
                                    ))?;
                            } else if active.payload_resources.get(&physical.resource)
                                == Some(&channel)
                            {
                                active.state.stage(physical.resource.clone(), None)?;
                            }
                            self.intent_dirty = true;
                        }
                        if active.payload_resources.get(&physical.resource) != Some(&channel) {
                            let resource = physical.resource.clone();
                            native::release_payload(active, &resource, channel);
                        }
                    }
                }
                if signaling_closed {
                    self.fence_signaling(generation);
                }
                let candidate_channel = self.attempt.as_ref().is_some_and(|attempt| {
                    attempt.generation == generation
                        && attempt.resources.as_ref().is_some_and(|resources| {
                            resources.signaling_channel == channel
                                || resources
                                    .data_channels
                                    .iter()
                                    .any(|binding| binding.channel == channel)
                        })
                });
                if candidate_channel {
                    self.fail_attempt(Failure::transient("candidate data channel closed"));
                    return Ok(());
                }
                if signaling_closed
                    && self.desired.connected
                    && self.snapshot.terminal_failure.is_none()
                    && self.attempt.is_none()
                    && self.retry.is_none()
                {
                    self.set_connection_recovery(Some(Failure::transient(
                        "signaling channel closed",
                    )));
                    self.start_attempt(AttemptMode::Replace);
                }
            }
            DataChannelEvent::Message {
                generation,
                channel,
                binary,
                payload,
            } => {
                if !binary {
                    return Ok(());
                }
                if let Some(attempt) = self.attempt.as_mut()
                    && attempt.generation == generation
                    && attempt
                        .resources
                        .as_ref()
                        .is_some_and(|resources| resources.signaling_channel == channel)
                {
                    if attempt.early_signaling.len() == MAX_EARLY_SIGNALING_MESSAGES {
                        self.fail_attempt(Failure::transient("early signaling buffer exhausted"));
                        return Ok(());
                    }
                    attempt.early_signaling.push_back(payload);
                    return Ok(());
                }
                let Some(active) = self.active.as_mut().and_then(Session::legacy_mut) else {
                    return Ok(());
                };
                if !crate::session_effect::session_matches(
                    !active.signaling_terminal,
                    active.generation.get(),
                    generation.get(),
                ) {
                    return Ok(());
                }
                if active.web_resource_channel == Some(channel) {
                    let changes = active.state.receive_web(&payload, self.data_now)?;
                    self.apply_native_changes(changes)?;
                    self.schedule_data_expiry();
                    return Ok(());
                }
                if active.signaling_channel != channel {
                    if let Some(physical) = active.payloads.get_mut(&channel) {
                        if matches!(
                            physical.data_v1,
                            pulsebeam_proto::state::DataV1Binding::Sctp(_)
                        ) {
                            self.progress_rtp_receiver(channel, Some(&payload));
                            return Ok(());
                        }
                        if physical.state == native::PayloadState::Active
                            && let Some(receiver) = &mut physical.data_v1_receiver
                            && let crate::TopicChannel::Subscriber(subscriber) =
                                &physical.registration
                            && let Some((offer, logical)) =
                                active.state.logical_offer(&physical.resource)
                            && physical.offer == Some(offer)
                            && let Some(source) = &logical.source
                            && let Ok(Some(unit)) =
                                receiver.offer_binary(generation, channel, &payload, self.data_now)
                        {
                            Self::deliver_completed_data(
                                &mut self.resources,
                                &self.selectors,
                                &active.state,
                                &mut self.notifications,
                                subscriber,
                                &source.publication_id,
                                unit,
                            );
                        }
                        return Ok(());
                    }
                    return Ok(());
                }
                if cfg!(target_arch = "wasm32") || active.web_resource_channel.is_some() {
                    return Ok(());
                }
                if let Err(error) = self.apply_native(&payload) {
                    self.fail_terminal(Failure::protocol(error.to_string()));
                    return Err(error);
                }
            }
            DataChannelEvent::Sent {
                operation,
                generation,
                channel,
            } => {
                if self.pending_signal.as_ref().is_some_and(|pending| {
                    pending.matches(generation, operation) && pending.channel == channel
                }) {
                    agent_log!(
                        self,
                        Debug,
                        "native control sent generation={} operation={} channel={}",
                        generation.get(),
                        operation.get(),
                        channel.get(),
                    );
                    self.pending_signal = None;
                    self.set_connection_recovery(None);
                    self.request_reconciliation();
                }
            }
            DataChannelEvent::SendFailed {
                operation,
                generation,
                channel,
                ..
            } => {
                if let Some(pending) = self.pending_signal.as_mut().filter(|pending| {
                    pending.matches(generation, operation) && pending.channel == channel
                }) {
                    if pending.retryable {
                        pending.retrying = true;
                        let failure = Failure::transient("could not send connection signaling");
                        self.notify_failure(failure.clone());
                        self.set_connection_recovery(Some(failure));
                        self.schedule_signal_retry();
                    } else {
                        self.pending_signal = None;
                        self.request_reconciliation();
                    }
                }
            }
        }
        Ok(())
    }

    fn try_activate(&mut self) -> Result<(), AgentError> {
        let ready = self.attempt.as_ref().is_some_and(|attempt| {
            attempt.candidate.is_some()
                && attempt.resources.is_some()
                && attempt.media_preparation.is_some()
                && attempt.transport_connected
                && attempt.signaling_open
                && attempt.resources.as_ref().is_some_and(|resources| {
                    resources
                        .data_channels
                        .iter()
                        .all(|binding| attempt.open_channels.contains(&binding.channel))
                })
        });
        if !ready {
            return Ok(());
        }
        let Some(mut attempt) = self.attempt.take() else {
            return Ok(());
        };
        let Some(candidate) = attempt.candidate.take() else {
            debug_assert!(false, "ready attempt must have candidate metadata");
            return Ok(());
        };
        let Some(resources) = attempt.resources.take() else {
            debug_assert!(false, "ready attempt must have offer resources");
            return Ok(());
        };
        let (reserved, bound): (Vec<_>, _) = resources
            .slots
            .into_iter()
            .partition(|binding| resources.reserved_mids.contains(&binding.mid));
        let bootstrap_slots = reserved
            .into_iter()
            .map(|binding| (binding.slot.clone(), binding))
            .collect();
        let coordinates = bound
            .into_iter()
            .map(|binding| (binding.slot.clone(), Some(binding)))
            .collect();
        let mut state =
            NativeState::new(
                native::STATE_MEMORY_BYTES,
                candidate.scope.room_id.as_ref().map(|room_id| {
                    pulsebeam_proto::state::Participant {
                        participant_id: candidate.scope.participant_id.clone(),
                        room_id: room_id.clone(),
                    }
                }),
            )?;
        let Some(capabilities) = candidate.web else {
            return Err(AgentError::InvalidOffer("missing WebRTC capabilities"));
        };
        if let Some(bootstrap) = &capabilities.web_resources {
            use pulsebeam_proto::native_lite::Direction;
            for direction in [Direction::ClientToEdge, Direction::EdgeToClient] {
                bootstrap.select_byte_record(direction).map_err(|_| {
                    crate::SignalingError::Invalid("missing Web byte-record profile")
                })?;
            }
            state.enable_web(attempt.generation.get(), bootstrap.clone(), self.data_now)?;
            state.refresh_web_session(self.data_now);
        }
        let reliable_data_enabled = capabilities
            .data_delivery
            .contains(&pulsebeam_proto::state::DataDelivery::Ordered);
        let control_channel = resources.signaling_channel;
        let web_resource_channel = capabilities
            .web_resources
            .is_some()
            .then_some(control_channel);
        let mut session = LegacySession::new(candidate.scope, state, control_channel, capabilities);
        session.web_resource_channel = web_resource_channel;
        session.coordinates = coordinates;
        session.bootstrap_slots = bootstrap_slots;
        session.bootstrap_anchor = attempt.bootstrap_anchor;
        session.reliable_data_enabled = reliable_data_enabled;
        session.data_preparations = attempt.data_preparations;
        session.media_preparation = attempt.media_preparation;
        let web_catalog = session.web_resource_channel.is_some();
        self.activate_session(Session::Legacy(Box::new(session)), attempt.join_revision);
        if web_catalog {
            self.disclose_web_catalog(candidate.catalog_disclosure);
        }
        for payload in attempt.early_signaling {
            self.handle_data_channel(DataChannelEvent::Message {
                generation: attempt.generation,
                channel: control_channel,
                binary: true,
                payload,
            })?;
        }
        self.refresh_resources()?;
        self.request_reconciliation();
        Ok(())
    }

    fn activate_session(&mut self, session: Session, join_revision: u64) {
        let generation = session.generation;
        self.retry_attempts = 0;
        self.snapshot.connection_recovery = None;
        self.snapshot.evaluated_join_revision = join_revision;
        self.snapshot.accepted_join_revision = Some(join_revision);
        let previous_generation = self.active.as_ref().map(|session| session.generation);
        if let Some(mut previous) = self.active.replace(session)
            && previous.generation != generation
        {
            self.hide_catalog();
            self.settle_session_senders(&mut previous);
            if let Some(renewal) = previous.pending_renewal.take() {
                self.cancel_credential_work(renewal);
            }
            self.close_transport(previous.generation);
        }
        agent_log!(
            self,
            Info,
            "activated connection generation={} replaced_generation={:?}",
            generation.get(),
            previous_generation.map(Generation::get),
        );
        self.pending_signal = None;
        self.cancel_signal_retry();
        self.clear_observed_state();
        self.intent_dirty = true;
        if let Some(active) = &self.active {
            self.snapshot.generation = Some(active.generation);
            self.snapshot.connection_id = Some(active.connection_id.clone());
            self.snapshot.participant_id = Some(active.participant_id.clone());
            self.snapshot.room_id = active.room_id.clone();
            self.snapshot.authorization_expires_at = None;
            self.snapshot.accepted_credential_revision = Some(active.credential.revision);
        }
        if let Some(revision) = self.snapshot.accepted_credential_revision {
            self.credential_accepted(revision);
        }
        self.set_connection_state(ConnectionState::Connected);
    }

    fn update_attempt_state(&mut self) {
        if self.active.is_some() {
            self.set_connection_state(ConnectionState::Reconnecting);
            return;
        }
        let Some(attempt) = self.attempt.as_ref() else {
            return;
        };
        let state = match attempt.stage {
            AttemptStage::Offering if self.transport == Transport::Lite => ConnectionState::Joining,
            AttemptStage::Offering => ConnectionState::CreatingOffer,
            AttemptStage::Attaching | AttemptStage::Requesting => ConnectionState::Joining,
            AttemptStage::ApplyingAnswer if self.transport == Transport::Lite => {
                ConnectionState::WaitingForTransport
            }
            AttemptStage::ApplyingAnswer if attempt.media_preparation.is_none() => {
                ConnectionState::ApplyingAnswer
            }
            AttemptStage::ApplyingAnswer if !attempt.transport_connected => {
                ConnectionState::WaitingForTransport
            }
            AttemptStage::ApplyingAnswer => ConnectionState::WaitingForSignaling,
        };
        self.set_connection_state(state);
    }

    fn fail_attempt(&mut self, mut failure: Failure) {
        let Some(mut attempt) = self.attempt.take() else {
            return;
        };
        if attempt.mode == AttemptMode::Replace
            && attempt.room.is_some()
            && attempt.candidate.is_some()
            && failure.class == FailureClass::Transient
        {
            failure.class = FailureClass::ResourceExpired;
        }
        self.snapshot.evaluated_join_revision = attempt.join_revision;
        if let Some(retry) = self.retry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
        }
        agent_log!(
            self,
            Warn,
            "connection attempt failed mode={:?} generation={} class={:?}",
            attempt.mode,
            attempt.generation.get(),
            failure.class,
        );
        self.retire_attempt_transport(&attempt);
        if let Some((uri, token)) = Self::take_quic_resource(&mut attempt) {
            self.emit_untracked_delete(uri, token);
        }
        if let Some(request) = attempt.request.take() {
            self.retire_creation(request);
        }
        if let Some(candidate) = attempt.candidate.take() {
            self.emit_untracked_delete(
                candidate.scope.resource_uri,
                candidate.scope.credential.token,
            );
        }
        self.pending_signal = None;
        self.intent_dirty = true;
        if failure.class == FailureClass::Authorization && self.retry_denied_admission() {
            return;
        }
        match failure.class {
            FailureClass::Transient => {
                self.notify_failure(failure.clone());
                if attempt.join_revision == self.snapshot.join_revision {
                    self.set_connection_recovery(Some(failure));
                }
                self.schedule_retry(attempt.mode);
            }
            FailureClass::InvalidConfiguration
            | FailureClass::Authorization
            | FailureClass::ParticipantSuperseded
            | FailureClass::Protocol
            | FailureClass::ResourceExpired
            | FailureClass::RetryExhausted
            | FailureClass::Unsupported
            | FailureClass::Initialization => self.fail_terminal(failure),
        }
    }

    fn fail_terminal(&mut self, failure: Failure) {
        if failure.class != FailureClass::Authorization {
            self.admission_denial = None;
        }
        if self.snapshot.terminal_failure.is_some() {
            return;
        }
        if matches!(
            failure.class,
            FailureClass::ParticipantSuperseded | FailureClass::ResourceExpired
        ) && let Some(active) = &mut self.active
        {
            active.successor = None;
        }
        if self.attempt.is_some() {
            self.fail_attempt(failure);
            return;
        }
        if let Some(retry) = self.retry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
        }
        self.pending_signal = None;
        self.cancel_signal_retry();
        if let Some(active) = self.active.as_ref() {
            self.fence_signaling(active.generation);
        }
        if self.transport == Transport::Lite
            || matches!(
                failure.class,
                FailureClass::ParticipantSuperseded | FailureClass::ResourceExpired
            )
        {
            if let Some(active) = self.active.as_ref() {
                self.close_transport(active.generation);
            }
            self.snapshot.connection_id = None;
            self.snapshot.room_id = None;
            self.snapshot.accepted_join_revision = None;
            self.clear_observed_state();
        }
        self.notify_failure(failure.clone());
        self.snapshot.terminal_failure = Some(failure);
        self.set_connection_state(ConnectionState::TerminalFailure);
    }

    fn schedule_retry(&mut self, mode: AttemptMode) {
        self.schedule_retry_target(RetryTarget::Connection(mode), Duration::ZERO);
    }

    fn schedule_retry_target(&mut self, target: RetryTarget, minimum_delay: Duration) {
        if self.retry.is_some() {
            return;
        }
        self.retry_attempts = self.retry_attempts.saturating_add(1);
        if self.retry_attempts >= self.config.retry.maximum_attempts {
            let message = match target {
                RetryTarget::Connection(_) => "connection retry budget exhausted",
                RetryTarget::Creation => "native admission retry budget exhausted",
            };
            self.fail_terminal(Failure {
                class: FailureClass::RetryExhausted,
                message: message.into(),
            });
            return;
        }
        let shift = u32::from(self.retry_attempts.saturating_sub(1).min(10));
        let multiplier = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let ceiling = self.config.retry.maximum_delay.min(Duration::from_secs(10));
        let base = self
            .config
            .retry
            .initial_delay
            .checked_mul(multiplier)
            .unwrap_or(ceiling)
            .min(ceiling);
        let timer = self.ids.timer();
        let mut entropy = timer.get().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        entropy ^= entropy >> 30;
        entropy = entropy.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        entropy ^= entropy >> 27;
        let jitter = u64::try_from(
            u128::from(entropy & u64::from(u32::MAX))
                .saturating_mul(base.as_millis().saturating_div(2).saturating_add(1))
                .checked_div(u128::from(u32::MAX).saturating_add(1))
                .unwrap_or_default(),
        )
        .unwrap_or_default();
        let delay = base
            .checked_div(2)
            .unwrap_or_default()
            .saturating_add(Duration::from_millis(jitter))
            .max(minimum_delay);
        agent_log!(
            self,
            Info,
            "scheduled connection retry target={target:?} attempt={} timer={} delay_ms={}",
            self.retry_attempts,
            timer.get(),
            delay.as_millis(),
        );
        self.retry = Some(Retry { timer, target });
        self.effects.push_back(Effect::Timer(TimerEffect::Schedule {
            timer,
            after: delay,
        }));
        self.set_connection_state(ConnectionState::RetryWaiting {
            attempt: self.retry_attempts,
            after: delay,
        });
    }

    fn request_reconciliation(&mut self) {
        if self.reconciliation_wake.is_some()
            || self.snapshot.terminal_failure.is_some()
            || self.closing.is_some()
            || self
                .active
                .as_ref()
                .is_none_or(|active| active.signaling_terminal)
        {
            return;
        }
        let timer = self.ids.timer();
        self.reconciliation_wake = Some(timer);
        self.effects.push_back(Effect::Timer(TimerEffect::Schedule {
            timer,
            after: Duration::ZERO,
        }));
    }

    fn cancel_reconciliation(&mut self) {
        if let Some(timer) = self.reconciliation_wake.take() {
            let queued = self.effects.iter().position(|effect| {
                matches!(effect, Effect::Timer(TimerEffect::Schedule { timer: pending, .. }) if *pending == timer)
            });
            if let Some(index) = queued {
                self.effects.remove(index);
            } else {
                self.effects
                    .push_back(Effect::Timer(TimerEffect::Cancel { timer }));
            }
        }
    }

    pub fn catalog_watch(
        &mut self,
        room: String,
        config: crate::ffi::WatchConfig,
    ) -> Result<crate::TrackOwner, crate::ffi::ErrorInfo> {
        let owner = self.resources.new_owner().map_err(|_| {
            crate::ffi::ErrorInfo::new(
                crate::ffi::ErrorCode::CapacityExceeded,
                "catalog owner identity exhausted",
            )
        })?;
        self.catalogs.open(owner, room.clone(), config)?;
        let view = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .filter(|active| !active.signaling_terminal)
            .and_then(|active| active.state.catalog_control())
            .and_then(|control| control.catalog(&room));
        if let Some(view) =
            view.filter(|view| view.completed.is_some() || view.collecting.is_some())
        {
            for (owner, state) in self.catalogs.apply_shared(&room, view, None) {
                self.notify_catalog_watch(owner, state);
            }
        }
        self.request_reconciliation();
        Ok(owner)
    }

    pub fn catalog_watch_state(&self, owner: crate::TrackOwner) -> Option<crate::ffi::WatchState> {
        self.catalogs.state(owner).or_else(|| {
            self.notifications
                .iter()
                .chain(self.published_notifications.iter())
                .find_map(|notification| match notification {
                    Notification::CatalogWatchTerminated {
                        owner: ended,
                        state,
                    } if *ended == owner.id() => Some(state.clone()),
                    _ => None,
                })
        })
    }

    pub fn close_catalog_watch(
        &mut self,
        owner: crate::TrackOwner,
    ) -> Option<crate::ffi::WatchState> {
        let state = self.catalogs.close(owner)?;
        self.request_reconciliation();
        Some(state)
    }

    pub fn open_subscription_selector(
        &mut self,
        selector: SubscriptionSelector,
    ) -> Result<crate::TrackOwner, crate::ffi::ErrorInfo> {
        let owner = self.resources.new_owner().map_err(|_| {
            crate::ffi::ErrorInfo::new(
                crate::ffi::ErrorCode::CapacityExceeded,
                "selector owner identity exhausted",
            )
        })?;
        self.selectors.insert(owner, selector)?;
        self.request_reconciliation();
        Ok(owner)
    }

    pub fn subscription_selector_state(&self, owner: crate::TrackOwner) -> Option<SelectorState> {
        let native = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .filter(|active| !active.signaling_terminal)
            .map(|active| &active.state);
        self.selectors.state(owner, native)
    }

    pub fn open_media_collection(
        &mut self,
        room: String,
        kind: SelectorTrackKind,
        filter: TrackFilter,
    ) -> Result<TrackOwner, crate::ffi::ErrorInfo> {
        self.open_subscription_selector(SubscriptionSelector {
            project_id: None,
            room: Some(room),
            kind: Some(kind),
            participant_id: filter.participant_id,
            track_id: filter.track_id,
        })
    }

    pub fn admitted_media_snapshot(&self, owner: TrackOwner) -> Option<AdmittedMediaSnapshot> {
        let SelectorState {
            status,
            matches,
            error,
        } = self.subscription_selector_state(owner)?;
        let matching = matches.len();
        let capacity_limited = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .is_some_and(|active| active.media_capacity.limits(&active.state, &matches));
        let error = error.or_else(|| {
            matches
                .iter()
                .find_map(|source| subscription::collection_receiver_error(self, source))
        });
        let tracks: Vec<_> = matches
            .into_iter()
            .filter_map(|matched| {
                let membership = self.selectors.membership(owner, &matched)?;
                let target = self.selector_media_target(owner, &matched)?;
                Some(AdmittedMedia::new(owner, matched, membership, target))
            })
            .collect();
        let status = match status {
            SelectorStatus::Complete if matching == tracks.len() => CollectionStatus::Live,
            SelectorStatus::Complete if capacity_limited => CollectionStatus::Limited,
            SelectorStatus::Complete | SelectorStatus::Pending => CollectionStatus::Waiting,
            SelectorStatus::Overflow => CollectionStatus::Limited,
            SelectorStatus::Rejected => CollectionStatus::Rejected,
        };
        Some(AdmittedMediaSnapshot {
            observation_revision: 0,
            status,
            tracks,
            error,
        })
    }

    pub fn media_collection_state(&self, owner: u64) -> Result<AdmittedMediaSnapshot, AgentError> {
        self.admitted_media_snapshot(TrackOwner(owner))
            .ok_or_else(|| crate::TrackResourceError::Released.into())
    }

    pub fn admitted_media_current(&self, admission: &AdmittedMedia) -> bool {
        self.selectors
            .membership(admission.owner, &admission.matched)
            == Some(admission.membership)
            && self
                .selector_media_target(admission.owner, &admission.matched)
                .as_ref()
                == Some(&admission.target)
    }

    fn selector_media_target(
        &self,
        owner: TrackOwner,
        source: &SelectorMatch,
    ) -> Option<crate::MediaObservationTarget> {
        let active = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .filter(|active| !active.signaling_terminal)?;
        if !self.selectors.contains_match(owner, source, &active.state) {
            return None;
        }
        if active.web_resource_channel.is_some() && source.kind == SelectorTrackKind::Audio {
            let address = source.address();
            let selector = crate::TrackSelector {
                room: address.room,
                participant_id: address.participant_id,
                track_id: address.track_id,
            };
            return self.audio_observation_target(&selector);
        }
        let kind = match source.kind {
            SelectorTrackKind::Audio => pulsebeam_proto::state::TrackKind::Audio,
            SelectorTrackKind::Video => pulsebeam_proto::state::TrackKind::Video,
            SelectorTrackKind::Data => return None,
        };
        let crate::native_state::Resource::LogicalReception(slot) =
            native::logical_resource(active, &source.address(), kind)?
        else {
            return None;
        };
        let track = native::receiver_track(active, slot)?;
        if track.room_id != source.room
            || track.participant_id != source.participant_id
            || track.track_id != source.track_id
        {
            return None;
        }
        self.media_observation_target(slot)
    }

    pub fn close_subscription_selector(&mut self, owner: crate::TrackOwner) -> bool {
        if !self.selectors.remove(owner) {
            return false;
        }
        for mut control in self.resources.release_observation_controls(owner) {
            control.effect = Some(self.ids.operation());
            self.effects.push_back(Effect::MediaObservation(control));
        }
        self.intent_dirty = true;
        self.request_reconciliation();
        true
    }

    #[cfg(test)]
    pub(crate) fn enable_shared_catalog(&mut self, generation: Generation) -> ChannelId {
        use pulsebeam_proto::native_lite::WebResourceBootstrap;
        use std::num::{NonZeroU16, NonZeroU64};

        let channel = self.ids.channel();
        let active = self.active.legacy_fixture_mut();
        active.web_resource_channel = Some(channel);
        active
            .state
            .enable_web(
                generation.get(),
                WebResourceBootstrap {
                    generation: NonZeroU64::MIN,
                    media_packet_bytes: NonZeroU16::new(1200).unwrap(),
                    profiles: Vec::new(),
                },
                self.data_now,
            )
            .unwrap();
        active
            .state
            .catalog_control_mut()
            .unwrap()
            .set_catalog_scope(generation.get(), Some(NonZeroU64::MIN), self.data_now)
            .unwrap();
        channel
    }

    fn reconcile_current(&mut self) {
        if self.snapshot.terminal_failure.is_some() || self.closing.is_some() {
            return;
        }
        self.reconcile_credentials();
        if let Some(Session::Lite(lite)) = self.active.as_ref() {
            if !lite.scope.signaling_terminal {
                self.intent_dirty = false;
                self.effects
                    .push_back(Effect::Lite(crate::LiteEffect::Reconcile {
                        generation: lite.scope.generation,
                    }));
            }
            return;
        }
        let Some(active) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| !active.signaling_terminal)
        else {
            return;
        };
        let catalog = active
            .state
            .catalog_control_mut()
            .map_or(Ok(()), |control| {
                self.catalogs.reconcile_shared(control, self.data_now)
            });
        if let Err(error) = catalog.and_then(|()| self.selectors.reconcile(&mut active.state)) {
            self.fail_terminal(Failure::protocol(error.to_string()));
            return;
        }
        if self.intent_dirty {
            self.intent_dirty = false;
            let demand = self.selectors.receiver_demand(&active.state, &self.desired);
            if let Err(error) = native::reconcile(
                active,
                &mut self.logs,
                &demand,
                &self.resources,
                &self.quic_publication_profiles,
                &mut self.ids,
                &mut self.effects,
            ) {
                self.notifications
                    .push_back(Notification::ServerError(error.to_string()));
            }
            if native::project_retired_receivers(active, &mut self.snapshot) {
                self.snapshot.version = self.snapshot.version.saturating_add(1);
                self.notifications.push_back(Notification::SnapshotChanged);
            }
        }
        if let Some(channel) = active.web_resource_channel {
            match active.state.poll_web(self.data_now) {
                Ok(Some(payload)) => self.effects.push_back(signal_effect(
                    false,
                    self.ids.operation(),
                    active.generation,
                    channel,
                    payload,
                )),
                Ok(None) => {}
                Err(error) => {
                    self.fail_terminal(Failure::protocol(error.to_string()));
                    return;
                }
            }
            self.schedule_data_expiry();
            return;
        }
        if cfg!(target_arch = "wasm32") {
            return;
        }
        if self.signal_retry.is_some() {
            self.schedule_data_expiry();
            return;
        }
        if let Some(pending) = self.pending_signal.as_mut() {
            if !pending.retrying {
                self.schedule_data_expiry();
                return;
            }
            pending.operation = self.ids.operation();
            pending.retrying = false;
            self.effects.push_back(signal_effect(
                self.transport == Transport::Quic,
                pending.operation,
                pending.generation,
                pending.channel,
                pending.payload.clone(),
            ));
            self.schedule_data_expiry();
            return;
        }
        match active.state.poll_quic_catalog(self.data_now) {
            Ok(Some(payload)) => {
                let (generation, channel) = (active.generation, active.signaling_channel);
                self.send_native_signal(generation, channel, payload, false);
                self.schedule_data_expiry();
                return;
            }
            Ok(None) => {}
            Err(error) => {
                self.fail_terminal(Failure::protocol(error.to_string()));
                return;
            }
        }
        let (payload, retryable) = match active.state.next_frame() {
            Ok(Some(payload)) => (payload, true),
            Ok(None) => match active.next_reliable_subscriber_control(self.data_now) {
                Some(crate::data_v1::ReceiverReceipt::Send(control)) => {
                    let Ok(payload) = pulsebeam_proto::state::codec::encode_data_control(&control)
                    else {
                        return;
                    };
                    (payload, false)
                }
                Some(crate::data_v1::ReceiverReceipt::Unconfirmed { unit_seq }) => {
                    agent_log!(
                        self,
                        Debug,
                        "Reliable DATA assembly receipt unconfirmed unit_seq={}",
                        unit_seq
                    );
                    return;
                }
                None => {
                    self.schedule_data_expiry();
                    return;
                }
            },
            Err(error) => {
                self.fail_terminal(Failure::protocol(error.to_string()));
                return;
            }
        };
        let (generation, channel) = (active.generation, active.signaling_channel);
        self.send_native_signal(generation, channel, payload, retryable);
        self.schedule_data_expiry();
    }

    fn send_native_signal(
        &mut self,
        generation: Generation,
        channel: ChannelId,
        payload: Vec<u8>,
        retryable: bool,
    ) {
        let operation = self.ids.operation();
        let retained = if retryable {
            payload.clone()
        } else {
            Vec::new()
        };
        self.effects.push_back(signal_effect(
            self.transport == Transport::Quic,
            operation,
            generation,
            channel,
            payload,
        ));
        self.pending_signal = Some(PendingSignal {
            operation,
            generation,
            channel,
            payload: retained,
            retryable,
            retrying: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn enable_reliable_data_fixture(&mut self) {
        if let Some(active) = self.active.as_mut().and_then(Session::legacy_mut) {
            active.reliable_data_enabled = true;
            self.intent_dirty = true;
            self.request_reconciliation();
        }
    }

    fn schedule_signal_retry(&mut self) {
        if self.signal_retry.is_some() || self.active.is_none() {
            return;
        }
        let timer = self.ids.timer();
        agent_log!(
            self,
            Info,
            "scheduled signaling retry timer={} delay_ms={}",
            timer.get(),
            SIGNAL_RETRY_DELAY.as_millis(),
        );
        self.signal_retry = Some(timer);
        self.effects.push_back(Effect::Timer(TimerEffect::Schedule {
            timer,
            after: SIGNAL_RETRY_DELAY,
        }));
    }

    fn cancel_signal_retry(&mut self) {
        if let Some(timer) = self.signal_retry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer }));
        }
    }

    fn hide_catalog(&mut self) {
        for owner in self.catalogs.disconnect() {
            self.notifications
                .push_back(Notification::CatalogWatchChanged { owner: owner.id() });
        }
    }

    fn begin_close(&mut self) {
        self.hide_catalog();
        self.admission_denial = None;
        if self.closing.is_some() {
            return;
        }
        agent_log!(
            self,
            Info,
            "closing agent session active={} candidate={} retry_pending={}",
            self.active.is_some(),
            self.attempt.is_some(),
            self.retry.is_some(),
        );
        if let Some(retry) = self.retry.take() {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer: retry.timer }));
        }
        self.cancel_signal_retry();
        self.cancel_reconciliation();
        self.pending_signal = None;
        let mut closing = Closing::default();
        if let Some(mut attempt) = self.attempt.take() {
            if self.retire_attempt_transport(&attempt) {
                let _ = closing.generations.insert(attempt.generation);
            }
            if let Some(request) = attempt.request.take() {
                self.retire_creation(request);
            }
            if let Some((uri, token)) = Self::take_quic_resource(&mut attempt) {
                self.track_delete(uri, token, &mut closing);
            }
            if let Some(candidate) = attempt.candidate.take() {
                self.track_delete(
                    candidate.scope.resource_uri,
                    candidate.scope.credential.token,
                    &mut closing,
                );
            }
        }
        if let Some(mut active) = self.active.take() {
            self.settle_session_senders(&mut active);
            if let Some(renewal) = active.pending_renewal.take() {
                self.cancel_credential_work(renewal);
            }
            if closing.generations.insert(active.generation) {
                self.close_transport(active.generation);
            }
            let scope = match active {
                Session::Lite(lite) => lite.scope,
                Session::Legacy(legacy) => legacy.scope,
            };
            self.track_delete(scope.resource_uri, scope.credential.token, &mut closing);
        }
        self.retry_attempts = 0;
        if closing.generations.is_empty() && closing.deletes.is_empty() {
            self.finish_disconnected();
        } else {
            self.closing = Some(closing);
            if !self.participant_superseded() {
                self.set_connection_state(ConnectionState::Closing);
            }
        }
    }

    fn settle_session_senders(&mut self, session: &mut Session) {
        let generation = session.generation;
        if let Some(legacy) = session.legacy_mut() {
            for physical in legacy.payloads.values_mut() {
                physical.settle_data_sender(
                    generation,
                    self.data_now,
                    true,
                    &mut self.notifications,
                );
            }
        }
    }

    fn retire_creation(&mut self, request: CreateRequest) {
        if let Some(orphan) = request.into_orphan(|operation| {
            self.effects
                .push_back(Effect::Http(HttpEffect::Cancel { operation }));
        }) {
            self.orphaned_creates.push(orphan);
        }
    }

    fn track_delete(&mut self, resource_uri: String, token: String, closing: &mut Closing) {
        let _ = closing
            .deletes
            .insert(self.emit_delete(delete_request(resource_uri, &token)));
    }

    fn emit_untracked_delete(&mut self, resource_uri: String, token: String) {
        self.emit_delete(delete_request(resource_uri, &token));
    }

    fn emit_delete(&mut self, request: HttpRequest) -> OperationId {
        let operation = self.ids.operation();
        self.effects.push_back(Effect::Http(HttpEffect::Request {
            operation,
            generation: None,
            request,
        }));
        operation
    }

    fn remove_delete(&mut self, operation: OperationId) -> bool {
        let Some(closing) = self.closing.as_mut() else {
            return false;
        };
        if !closing.deletes.remove(&operation) {
            return false;
        }
        self.finish_close_if_ready();
        true
    }

    fn finish_close_if_ready(&mut self) {
        let ready = self
            .closing
            .as_ref()
            .is_some_and(|closing| closing.generations.is_empty() && closing.deletes.is_empty());
        if ready {
            self.closing = None;
            self.finish_disconnected();
        }
    }

    fn finish_disconnected(&mut self) {
        agent_log!(self, Info, "agent session disconnected");
        self.hide_catalog();
        self.active = None;
        self.attempt = None;
        self.retry = None;
        self.pending_signal = None;
        self.snapshot.generation = None;
        self.snapshot.connection_id = None;
        self.snapshot.participant_id = None;
        self.snapshot.room_id = None;
        self.snapshot.accepted_join_revision = None;
        self.snapshot.authorization_expires_at = None;
        self.snapshot.accepted_credential_revision = None;
        self.clear_observed_state();
        if self.participant_superseded() {
            self.set_connection_state(ConnectionState::TerminalFailure);
            return;
        }
        self.snapshot.terminal_failure = None;
        self.set_connection_state(ConnectionState::Disconnected);
        if self.desired.connected {
            self.start_attempt(AttemptMode::Fresh);
        }
    }

    fn clear_observed_state(&mut self) {
        self.notifications.push_back(Notification::SnapshotChanged);
        self.snapshot.catalog_revision = 0;
        self.snapshot.accepted_intent_revision = 0;
        self.snapshot.video_mapping.clear();
        self.snapshot.audio_mapping.clear();
        self.snapshot.participants.clear();
        self.snapshot.publications.clear();
        self.snapshot.remote_tracks.clear();
        self.bump_snapshot();
    }

    fn replacing_joined(&self, mode: AttemptMode) -> bool {
        mode == AttemptMode::Replace && self.snapshot.desired_room.is_some()
    }

    fn create_request(&self, offer: &str) -> Result<HttpRequest, AgentError> {
        let body = serde_json::to_vec(&NativeRequest {
            profile: pulsebeam_proto::state::PROFILE,
            offer,
            room: self
                .attempt
                .as_ref()
                .and_then(|attempt| attempt.room.as_deref()),
            successor_receipt: self
                .attempt
                .as_ref()
                .filter(|attempt| self.replacing_joined(attempt.mode))
                .and_then(|_| self.successor())
                .map(|receipt| receipt.proof.as_slice()),
        })
        .map_err(|_| AgentError::InvalidOffer("SDP offer could not be encoded"))?;
        if body.len() > admission::MAX_CREATE_BODY_BYTES {
            return Err(AgentError::InvalidOffer("native JSON request is too large"));
        }
        Ok(HttpRequest {
            method: HttpMethod::Post,
            uri: format!("{}/api/v1/native/webrtc", self.config.endpoint),
            headers: admission_headers(&self.config.token),
            body,
        })
    }

    fn notify_failure(&mut self, failure: Failure) {
        self.notifications.push_back(Notification::Failure(failure));
    }

    fn set_connection_recovery(&mut self, failure: Option<Failure>) {
        let recovery = failure.map(|failure| crate::ConnectionRecovery {
            join_revision: self.snapshot.join_revision,
            failure,
        });
        if self.snapshot.connection_recovery != recovery {
            self.snapshot.connection_recovery = recovery;
            self.bump_snapshot();
            self.notifications.push_back(Notification::SnapshotChanged);
        }
    }

    fn set_connection_state(&mut self, state: ConnectionState) {
        if self.snapshot.connection == state {
            return;
        }
        let from = self.snapshot.connection.clone();
        agent_log!(
            self,
            Debug,
            "connection state changed from={from:?} to={state:?}"
        );
        self.snapshot.connection = state.clone();
        self.snapshot.version = self.snapshot.version.saturating_add(1);
        self.notifications
            .push_back(Notification::ConnectionStateChanged { from, to: state });
    }

    fn bump_snapshot(&mut self) {
        self.snapshot.version = self.snapshot.version.saturating_add(1);
    }
}

impl Failure {
    fn transient(message: impl Into<String>) -> Self {
        Self {
            class: FailureClass::Transient,
            message: message.into(),
        }
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self {
            class: FailureClass::Protocol,
            message: message.into(),
        }
    }
}

fn signal_effect(
    quic: bool,
    operation: OperationId,
    generation: Generation,
    channel: ChannelId,
    payload: Vec<u8>,
) -> Effect {
    if quic {
        Effect::Quic(crate::QuicEffect::SendControl {
            generation,
            operation,
            payload,
        })
    } else {
        Effect::DataChannel(DataChannelEffect::Send {
            generation,
            operation,
            channel,
            binary: true,
            payload,
        })
    }
}

fn validate_offer(
    offer: &str,
    resources: &OfferResources,
    _registrations: &crate::TopicRegistrations,
) -> Result<(), AgentError> {
    const MAX_SDP_BYTES: usize = 131_072;
    if offer.is_empty() || offer.len() > MAX_SDP_BYTES {
        return Err(AgentError::InvalidOffer("SDP offer is empty or too large"));
    }
    let mut actual = BTreeSet::new();
    let mut mids = BTreeSet::new();
    for SlotBinding { slot, mid, .. } in &resources.slots {
        if mid.is_empty()
            || mid.len() > crate::MAX_MID_BYTES
            || mid.chars().any(char::is_control)
            || mid.contains('/')
        {
            return Err(AgentError::InvalidOffer("negotiated mid is invalid"));
        }
        if !actual.insert(slot.clone()) {
            return Err(AgentError::InvalidOffer("slot is mapped more than once"));
        }
        if !mids.insert(mid.as_str()) {
            return Err(AgentError::InvalidOffer("mid is mapped more than once"));
        }
    }
    let mut reserved = BTreeSet::new();
    if resources
        .reserved_mids
        .iter()
        .any(|mid| !mids.contains(mid.as_str()) || !reserved.insert(mid))
    {
        return Err(AgentError::InvalidOffer(
            "bootstrap reservation does not identify a unique offered MID",
        ));
    }
    let actual_bindings = crate::negotiated_slot_bindings(
        offer,
        resources
            .slots
            .iter()
            .map(|binding| (binding.slot.clone(), binding.mid.clone())),
    )
    .map_err(AgentError::InvalidOffer)?;
    let expected_bindings: BTreeMap<_, _> = actual_bindings
        .into_iter()
        .map(|binding| (binding.slot.clone(), binding))
        .collect();
    if resources
        .slots
        .iter()
        .any(|binding| expected_bindings.get(&binding.slot) != Some(binding))
    {
        return Err(AgentError::InvalidOffer(
            "negotiated media coordinates do not match the SDP offer",
        ));
    }
    let mut actual_labels = BTreeSet::new();
    let mut channels = BTreeSet::new();
    let _ = channels.insert(resources.signaling_channel);
    for binding in &resources.data_channels {
        if binding.label != SCTP_RESOURCE_LABEL {
            return Err(AgentError::InvalidOffer(
                "unexpected bootstrap data channel",
            ));
        }
        if !actual_labels.insert(binding.label.clone()) {
            return Err(AgentError::InvalidOffer(
                "data channel label is mapped more than once",
            ));
        }
        if !channels.insert(binding.channel) {
            return Err(AgentError::InvalidOffer(
                "data channel is mapped more than once",
            ));
        }
    }
    Ok(())
}

fn delete_request(resource_uri: String, token: &str) -> HttpRequest {
    HttpRequest {
        method: HttpMethod::Delete,
        uri: resource_uri,
        headers: request_headers(token, false),
        body: vec![],
    }
}

fn admission_headers(token: &str) -> Vec<HttpHeader> {
    let mut headers = request_headers(token, true);
    headers.push(HttpHeader {
        name: "Accept-Encoding".into(),
        value: "identity".into(),
    });
    headers
}

fn request_headers(token: &str, json: bool) -> Vec<HttpHeader> {
    let mut headers = vec![HttpHeader {
        name: "Authorization".to_string(),
        value: format!("Bearer {token}"),
    }];
    if json {
        headers.push(HttpHeader {
            name: CONTENT_TYPE.to_string(),
            value: JSON_CONTENT_TYPE.to_string(),
        });
    }
    headers
}

fn classify_http_failure(status: u16) -> Option<Failure> {
    if status == 201 {
        return None;
    }
    let (class, message) = match status {
        401 | 403 => (FailureClass::Authorization, "server rejected authorization"),
        409 => (
            FailureClass::ParticipantSuperseded,
            "participant session was superseded",
        ),
        408 | 425 | 429 | 500..=599 => (FailureClass::Transient, "transient HTTP failure"),
        410 => (
            FailureClass::ResourceExpired,
            "admission recovery is unavailable",
        ),
        400 | 404 | 412 | 422 => (
            FailureClass::InvalidConfiguration,
            "server rejected session configuration",
        ),
        _ => (FailureClass::Protocol, "unexpected HTTP status"),
    };
    Some(Failure {
        class,
        message: format!("{message}: {status}"),
    })
}

fn session_location(endpoint: &str, response: &HttpResponse) -> Result<String, String> {
    if response.status != 201 || !response.direct(endpoint) {
        return Err("expected a direct 201 create response".into());
    }
    let resource_uri = unique_header(response, "Location")?
        .ok_or_else(|| "create response is missing Location".to_string())?;
    crate::http::resolve_location(endpoint, response.effective_uri.as_deref(), resource_uri)
}

fn parse_create_response(
    transport: Transport,
    response: &HttpResponse,
    generation: Generation,
    credential: Credential,
    resource_uri: String,
) -> Result<(Candidate, Effect), String> {
    let (identity, effect) = match transport {
        Transport::Lite => lite_lifecycle::parse_bootstrap(response, generation)?,
        Transport::Sdp => parse_web_answer(response, generation)?,
        Transport::Quic => return Err("unexpected QUIC admission".into()),
    };
    let web = match &effect {
        Effect::Rtc(RtcEffect::ApplyAnswer { capabilities, .. }) => Some(capabilities.clone()),
        _ => None,
    };
    Ok((
        Candidate {
            catalog_disclosure: parse_catalog_disclosure(response, &identity.participant_id),
            scope: SessionScope::new(generation, credential, identity, resource_uri),
            web,
        },
        effect,
    ))
}

fn parse_web_answer(
    response: &HttpResponse,
    generation: Generation,
) -> Result<(SessionIdentity, Effect), String> {
    const MAX_RESPONSE_BYTES: usize = 1_064_960;
    if response.body.is_empty() || response.body.len() > MAX_RESPONSE_BYTES {
        return Err("create response contains invalid JSON".to_string());
    }
    let body: NativeResponse = serde_json::from_slice(&response.body)
        .map_err(|_| "create response contains invalid JSON".to_string())?;
    if body.profile != pulsebeam_proto::state::PROFILE {
        return Err("unsupported native profile".to_string());
    }
    let connection_id = crate::ConnectionId::from_native_response(body.connection_id)
        .ok_or_else(|| "create response contains invalid connection ID".to_string())?;
    pulsebeam_proto::state::validation::validate_capabilities(&body.rtp_capabilities)
        .map_err(|_| "create response contains invalid RTP capabilities".to_string())?;
    let data_delivery = supported_data_delivery(&body.data_delivery)?;
    if let Some(resources) = &body.resources {
        resources
            .applied_profiles()
            .map_err(|_| "create response contains invalid resource profiles".to_string())?;
    }
    validate_answer(&body.answer)?;
    if let Some(room) = body.room_id.as_deref() {
        crate::validate_room_name(room)
            .map_err(|_| "create response contains invalid room ID".to_string())?;
    }
    crate::validate_participant_id(&body.participant_id)
        .map_err(|_| "create response contains invalid participant ID".to_string())?;
    if !cfg!(test) && body.resources.is_none() {
        return Err("native resource bootstrap does not match the local channel".into());
    }
    Ok((
        SessionIdentity {
            connection_id,
            room_id: body.room_id,
            participant_id: body.participant_id,
        },
        Effect::Rtc(RtcEffect::ApplyAnswer {
            generation,
            answer: body.answer,
            capabilities: crate::BootstrapCapabilities {
                rtp: body.rtp_capabilities,
                data_delivery,
                web_resources: body.resources,
            },
        }),
    ))
}

fn parse_catalog_disclosure(
    response: &HttpResponse,
    subject: &str,
) -> Option<pulsebeam_core::disclosure::CatalogDisclosure> {
    use pulsebeam_core::disclosure::{
        CATALOG_DISCLOSURE_HEADER, CatalogDisclosure, MAX_CATALOG_DISCLOSURE_BYTES,
    };
    let header = unique_header(response, CATALOG_DISCLOSURE_HEADER)
        .ok()
        .flatten()?;
    if header.len() > MAX_CATALOG_DISCLOSURE_BYTES {
        return None;
    }
    let disclosure: CatalogDisclosure = serde_json::from_str(header).ok()?;
    (disclosure.subject == subject).then_some(disclosure)
}

fn supported_data_delivery(
    advertised: &[serde_json::Value],
) -> Result<Vec<pulsebeam_proto::state::DataDelivery>, String> {
    use pulsebeam_proto::state::DataDelivery;
    let invalid = || "create response contains invalid data capabilities".to_string();
    if advertised.is_empty() || advertised.len() > 32 {
        return Err(invalid());
    }
    let mut seen = BTreeSet::new();
    let mut supported = Vec::new();
    for value in advertised {
        let mode = match value {
            serde_json::Value::String(name)
                if !name.is_empty()
                    && name.len() <= 64
                    && !name.chars().any(|c| c.is_whitespace() || c.is_control()) =>
            {
                DataDelivery::from_str_name(name)
            }
            serde_json::Value::Number(number) => {
                let number = number
                    .as_i64()
                    .and_then(|value| i32::try_from(value).ok())
                    .ok_or_else(invalid)?;
                DataDelivery::try_from(number).ok()
            }
            _ => return Err(invalid()),
        };
        if let Some(mode) = mode {
            if mode == DataDelivery::Unspecified || !seen.insert(mode as i32) {
                return Err(invalid());
            }
            supported.push(mode);
        }
    }
    Ok(supported)
}

fn validate_answer(answer: &str) -> Result<(), String> {
    const MAX_SDP_BYTES: usize = 1_048_576;
    if answer.is_empty() || answer.len() > MAX_SDP_BYTES {
        return Err("create response contains invalid SDP".to_string());
    }
    Ok(())
}

fn unique_header<'a>(response: &'a HttpResponse, name: &str) -> Result<Option<&'a str>, String> {
    let mut matching = response
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name));
    let first = matching.next();
    if matching.next().is_some() {
        return Err(format!("response contains duplicate {name} headers"));
    }
    if first.is_some_and(|header| header.value.chars().any(char::is_control)) {
        return Err(format!("response {name} header is invalid"));
    }
    Ok(first.map(|header| header.value.as_str()))
}

#[cfg(test)]
mod preparation_tests {
    use super::*;
    use crate::{DataChannelReliability, PreparedDataChannel, tests::RunReconciliation};

    fn facts() -> PreparedDataChannel {
        PreparedDataChannel {
            stream_id: 0,
            negotiated: true,
            ordered: true,
            reliability: DataChannelReliability::Reliable,
            association_max_channels: None,
        }
    }

    fn prepare(
        agent: &mut Agent,
        generation: Generation,
        channel: ChannelId,
        facts: PreparedDataChannel,
    ) {
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::Prepared {
                generation,
                channel,
                preparation: Ok(facts),
            }))
            .unwrap();
    }

    #[test]
    fn preparation_is_generation_scoped_and_does_not_invent_capacity() {
        let (mut agent, generation, channel) =
            crate::tests::native_connection::connected(Default::default());
        let stale = agent.ids.generation();
        prepare(&mut agent, stale, channel, facts());
        prepare(
            &mut agent,
            generation,
            ChannelId::new(u64::MAX).unwrap(),
            facts(),
        );
        assert!(agent.active.legacy_fixture().data_preparations.is_empty());
        prepare(&mut agent, generation, channel, facts());
        assert_eq!(
            agent.active.legacy_fixture().data_preparations[&channel],
            Ok(facts())
        );
        let mut known = facts();
        known.association_max_channels = Some(128);
        prepare(&mut agent, generation, channel, known.clone());
        prepare(&mut agent, generation, channel, facts());
        assert_eq!(
            agent.active.legacy_fixture().data_preparations[&channel],
            Ok(known)
        );
        assert!(agent.attempt.is_none());
        assert!(agent.next_effect_after_turn().is_none());
    }

    #[test]
    fn changed_identity_is_latched_until_the_channel_is_retired() {
        let (mut agent, generation, channel) =
            crate::tests::native_connection::connected(Default::default());
        prepare(&mut agent, generation, channel, facts());
        let mut changed = facts();
        changed.stream_id = 1;
        prepare(&mut agent, generation, channel, changed);
        prepare(&mut agent, generation, channel, facts());
        assert!(agent.active.legacy_fixture().data_preparations[&channel].is_err());
        assert!(agent.attempt.is_none());
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::Closed {
                generation,
                channel,
                reset_complete: true,
            }))
            .unwrap();
        prepare(&mut agent, generation, channel, facts());
        assert!(agent.active.legacy_fixture().data_preparations.is_empty());
        assert!(agent.active.legacy_fixture().signaling_terminal);
    }

    #[test]
    fn bootstrap_rtp_callbacks_cannot_retarget_an_active_or_future_generation() {
        let (mut agent, generation, _) =
            crate::tests::native_connection::connected(Default::default());
        let applied = agent.active.legacy_fixture().media_preparation.clone();
        assert!(matches!(applied, Some(Ok(_))));
        agent
            .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
                generation,
                preparation: Err(crate::client_sdp::Error::Observation),
            }))
            .unwrap();
        assert_eq!(agent.active.legacy_fixture().media_preparation, applied);
        agent.command(AgentCommand::Reconnect).unwrap();
        let candidate = agent.attempt.as_ref().unwrap().generation;
        for generation in [generation, candidate] {
            agent
                .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
                    generation,
                    preparation: Err(crate::client_sdp::Error::Observation),
                }))
                .unwrap();
        }
        assert!(agent.attempt.as_ref().unwrap().media_preparation.is_none());
        assert_eq!(agent.active.legacy_fixture().media_preparation, applied);
    }

    #[test]
    fn prepared_streams_must_fit_actual_association_capacity() {
        let mut prepared = facts();
        for (stream_id, capacity, valid) in [
            (0, None, true),
            (0, Some(0), false),
            (127, Some(128), true),
            (128, Some(128), false),
            (65_534, Some(65_536), true),
            (65_535, Some(65_536), false),
            (0, Some(65_537), false),
        ] {
            prepared.stream_id = stream_id;
            prepared.association_max_channels = capacity;
            assert_eq!(prepared.validate().is_ok(), valid);
        }
    }
}

#[cfg(test)]
mod response_tests {
    use alloc::{string::ToString, vec};

    use super::*;

    fn response(body: serde_json::Value) -> HttpResponse {
        HttpResponse {
            effective_uri: None,
            status: 201,
            headers: vec![HttpHeader {
                name: "Location".to_string(),
                value: "https://elsewhere.test/exact%2Fopaque?x=a%2Fb".to_string(),
            }],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    #[test]
    fn native_response_accepts_the_full_codec_mode_inventory() {
        use pulsebeam_proto::state::{
            CodecFormat, CodecParameter, RtpCapabilities, RtpCodecCapability, RtpScalabilityMode,
            STOCK_AV1_PARAMETERS, VideoMode,
        };

        let codecs = ["video/av1", "video/vp9", "video/vp8", "video/h264"]
            .into_iter()
            .map(|mime_type| {
                let parameters: &[(&str, &str)] = match mime_type {
                    "video/av1" => &STOCK_AV1_PARAMETERS,
                    "video/h264" => &[("packetization-mode", "1"), ("profile-level-id", "42e01f")],
                    _ => &[],
                };
                let format = CodecFormat {
                    mime_type: mime_type.into(),
                    clock_rate: 90_000,
                    channels: None,
                    parameters: parameters
                        .iter()
                        .map(|&(name, value)| CodecParameter {
                            name: name.into(),
                            value: value.into(),
                        })
                        .collect(),
                };
                let scalability_modes = RtpScalabilityMode::ALL
                    .iter()
                    .map(|mode| mode.as_str())
                    .filter(|mode| VideoMode::for_format(&format, mode).is_ok())
                    .map(String::from)
                    .collect();
                RtpCodecCapability {
                    format: Some(format),
                    scalability_modes,
                    ..Default::default()
                }
            })
            .collect();
        let capabilities = RtpCapabilities {
            codecs,
            ..Default::default()
        };
        const NATIVE_SDP_LIMIT: usize = 131_072;
        let prefix = "v=0\r\n";
        let line = "a=x\r\n";
        let answer =
            prefix.to_string() + &line.repeat((NATIVE_SDP_LIMIT - prefix.len()) / line.len());
        let (candidate, effect) = parse_create_response(
            Transport::Sdp,
            &response(serde_json::json!({
                "participant_id": "Stage_Participant",
                "connection_id": "conn_0065WZSB8G1XN31RDHP9883WVRC",
                "profile": "pulsebeam.media.v1",
                "rtp_capabilities": capabilities,
                "data_delivery": ["LATEST", "LOSSY", "ORDERED"],
                "answer": answer,
            })),
            IdGenerator::new().generation(),
            Credential {
                token: "request-token".into(),
                revision: 17,
            },
            "https://elsewhere.test/resource".into(),
        )
        .unwrap();
        let web = candidate.web.unwrap();
        assert_eq!(web.rtp, capabilities);
        assert!(
            matches!(effect, Effect::Rtc(RtcEffect::ApplyAnswer {answer: parsed, ..}) if parsed == answer)
        );
        assert_eq!(
            web.rtp
                .codecs
                .iter()
                .map(|codec| codec.scalability_modes.len())
                .sum::<usize>(),
            78,
        );
    }

    #[test]
    fn native_response_requires_canonical_names_and_keeps_location_opaque() {
        let complete = serde_json::json!({
            "room_id": "Stage_9",
            "participant_id": "Stage_Participant",
            "connection_id": "conn_0065WZSB8G1XN31RDHP9883WVRC",
            "profile": "pulsebeam.media.v1",
            "rtp_capabilities": {},
            "data_delivery": ["LATEST", "LOSSY", "ORDERED"],
            "answer": "v=0\r\n",
            "future": {"ignored": true},
            "token": "not-a-request-credential",
        });
        let parse = |response: &HttpResponse| {
            parse_create_response(
                Transport::Sdp,
                response,
                IdGenerator::new().generation(),
                Credential {
                    token: "request-token".into(),
                    revision: 17,
                },
                session_location("https://elsewhere.test", response)?,
            )
        };
        let (candidate, answer) = parse(&response(complete.clone())).unwrap();
        assert_eq!(candidate.scope.credential.token, "request-token");
        assert_eq!(candidate.scope.credential.revision, 17);
        assert_eq!(
            candidate.scope.resource_uri,
            "https://elsewhere.test/exact%2Fopaque?x=a%2Fb"
        );
        assert_eq!(candidate.scope.room_id.as_deref(), Some("Stage_9"));
        assert_eq!(candidate.scope.participant_id, "Stage_Participant");
        assert_eq!(
            candidate.scope.connection_id.as_str(),
            "conn_0065WZSB8G1XN31RDHP9883WVRC"
        );
        assert!(
            matches!(answer, Effect::Rtc(RtcEffect::ApplyAnswer {answer, ..}) if answer == "v=0\r\n")
        );

        let mut roomless = complete.as_object().unwrap().clone();
        let _ = roomless.remove("room_id");
        assert!(
            parse(&response(roomless.into()))
                .unwrap()
                .0
                .scope
                .room_id
                .is_none()
        );

        for field in [
            "participant_id",
            "connection_id",
            "profile",
            "rtp_capabilities",
            "data_delivery",
            "answer",
        ] {
            let mut missing = complete.as_object().unwrap().clone();
            let _ = missing.remove(field);
            assert!(parse(&response(missing.into())).is_err());
        }

        for (field, value) in [
            ("profile", serde_json::json!(true)),
            ("participant_id", serde_json::json!("not / a name")),
            (
                "connection_id",
                serde_json::json!("https://private.test/Sentinel"),
            ),
            ("profile", serde_json::json!("legacy")),
            ("rtp_capabilities", serde_json::json!({"codecs": [{}]})),
            ("rtp_capabilities", serde_json::json!({"rtcp_modes": [""]})),
            ("data_delivery", serde_json::json!([])),
            ("data_delivery", serde_json::json!(["LATEST", "LATEST"])),
            (
                "data_delivery",
                serde_json::json!(["DATA_DELIVERY_UNSPECIFIED"]),
            ),
            ("data_delivery", serde_json::json!([true])),
            ("data_delivery", serde_json::json!([""])),
            ("data_delivery", serde_json::json!([1.5])),
            ("data_delivery", serde_json::json!(["LATEST", 1])),
        ] {
            let mut invalid = complete.as_object().unwrap().clone();
            invalid.insert(field.to_string(), value);
            assert!(parse(&response(invalid.into())).is_err(), "{field}");
        }

        for (modes, supported) in [
            (
                serde_json::json!(["LATEST", "FUTURE_MODE", 99]),
                vec![pulsebeam_proto::state::DataDelivery::Latest],
            ),
            (serde_json::json!(["FUTURE_MODE"]), vec![]),
        ] {
            let mut future = complete.as_object().unwrap().clone();
            future.insert("data_delivery".to_string(), modes);
            let (candidate, _) = parse(&response(future.into())).unwrap();
            assert_eq!(candidate.web.unwrap().data_delivery, supported);
        }
        let mut missing_location = response(complete.clone());
        missing_location.headers.clear();
        assert!(parse(&missing_location).is_err());

        let mut relative_location = response(complete);
        relative_location.headers[0].value = "/api/v1/native/relative".to_string();
        let (candidate, _) = parse(&relative_location).unwrap();
        assert_eq!(
            candidate.scope.resource_uri,
            "https://elsewhere.test/api/v1/native/relative"
        );
        relative_location.headers[0].value = "https://different.test/api/v1/native/relative".into();
        assert!(parse(&relative_location).is_err());
        relative_location.headers[0].value = "/api/v1/native/relative".into();
        relative_location.effective_uri = Some("https://different.test/create".into());
        assert!(parse(&relative_location).is_err());
    }
}
