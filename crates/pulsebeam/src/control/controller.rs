use std::{
    collections::{BTreeSet, VecDeque},
    future::{Future, poll_fn},
    io,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod catalog;
mod cutoff;
mod native_service;
pub(crate) mod operator;
pub(crate) mod ownership;
pub mod peer_ownership;
mod publisher_handoffs;
mod regional_routing;
mod standby_egress;
#[cfg(feature = "sim")]
pub use standby_egress::sim::SimStandbyControl;

use super::api::creation;
use super::native::handler::{DatagramResources, StateProtocolHandler};
use super::{MAX_NATIVE_SDP_BYTES, egress::CommandBacklog, placement};
use crate::{
    SocketId,
    control::{
        core::ControllerCore,
        lifecycle::{TrackLifecycle, TrackLifecycleOperation, TrackLifecycleOutcome},
        negotiator::{Negotiator, NegotiatorError},
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey, RoomId},
    log::{self, ConnectionEnd},
    socket::{
        driver::SocketCommand,
        endpoint::Control as EndpointControl,
        events::{ENDPOINT_EVENT_BUDGET, EndpointEvent, EndpointReport},
        participants::{EndpointChange, WriterFence},
    },
};
use pulsebeam_core::auth::{
    AuthorizationExpiry, TokenError, VerifiedAuthorization, VerifiedPrincipal,
};
#[cfg(test)]
use pulsebeam_core::auth::{KeyRegistry, authenticate_participant_token};
#[cfg(test)]
use pulsebeam_proto::state::CloseReason;
use pulsebeam_queue as mailbox;
use pulsebeam_rtc::LocalCandidate;
use pulsebeam_runtime::rt::{Migration, MigrationHandle};
use pulsebeam_runtime::sync::CancellationToken;
use pulsebeam_runtime::sync::oneshot;
use pulsebeam_runtime::time::Instant;

#[derive(Debug, Clone)]
pub struct ParticipantState {
    pub connection_id: ConnectionId,
    pub authorization: AuthorizationLease,
}

impl ParticipantState {
    pub(super) fn scope(&self) -> crate::entity::ConnectionScope {
        let authority = &self.authorization.authority;
        crate::entity::ConnectionScope {
            project: authority.project_id,
            room: authority.room_id,
        }
    }

    pub(super) fn participant_id(&self) -> ParticipantId {
        self.authorization.authority.participant_id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalingProtocol {
    /// The desired/confirmed state protocol bootstrapped by the native endpoint.
    State,
    Whip,
    Whep,
}

pub(super) const fn whep_reference(kind: crate::entity::TrackKind) -> Option<u64> {
    match kind {
        crate::entity::TrackKind::Audio => Some(1),
        crate::entity::TrackKind::Video => Some(2),
        crate::entity::TrackKind::Data => None,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum OwnershipMode {
    Unavailable,
    Standalone,
}

const AUTHORIZATION_TIMER_HORIZON: Duration = Duration::from_secs(365 * 24 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizationLease {
    authority: Box<VerifiedAuthorization>,
    permissions: super::permissions::ResourcePermissions,
    deadline: pulsebeam_runtime::time::Instant,
    revision: u64,
}

impl AuthorizationLease {
    #[cfg(test)]
    pub(crate) fn fixture(
        scope: crate::entity::ConnectionScope,
        participant_id: ParticipantId,
    ) -> Self {
        Self::from_verified(
            VerifiedAuthorization {
                token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                grants: replacement_tests::full_grants("*"),
                project_id: scope.project,
                room_id: scope.room,
                participant_id,
                expiry: AuthorizationExpiry::from_unix_seconds(i64::MAX as u64),
            },
            SystemTime::now(),
            Instant::now(),
        )
        .unwrap()
    }

    pub fn from_verified(
        authorization: VerifiedAuthorization,
        wall_now: SystemTime,
        runtime_now: pulsebeam_runtime::time::Instant,
    ) -> Result<Self, TokenError> {
        let permissions = super::permissions::ResourcePermissions::Grants {
            joined_room: authorization.room_id,
            grants: authorization.grants.clone(),
        };
        Self::from_authority(Box::new(authorization), permissions, wall_now, runtime_now)
    }

    fn from_authority(
        authority: Box<VerifiedAuthorization>,
        permissions: super::permissions::ResourcePermissions,
        wall_now: SystemTime,
        runtime_now: pulsebeam_runtime::time::Instant,
    ) -> Result<Self, TokenError> {
        let expiry = authority.expiry;
        let unix_now = wall_now
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        if expiry.is_expired_at(unix_now.as_secs()) {
            return Err(TokenError::Expired);
        }
        let remaining =
            Duration::from_secs(expiry.unix_seconds().saturating_sub(unix_now.as_secs()))
                .saturating_sub(Duration::from_nanos(u64::from(unix_now.subsec_nanos())));
        let delay = remaining.min(AUTHORIZATION_TIMER_HORIZON);
        Ok(Self {
            authority,
            permissions,
            deadline: runtime_now.checked_add(delay).unwrap_or(runtime_now),
            revision: 1,
        })
    }

    pub(super) fn is_expired_at(&self, wall_now: SystemTime) -> bool {
        let unix_now = wall_now
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        self.expiry().is_expired_at(unix_now.as_secs())
    }

    fn refresh_at(
        &self,
        wall_now: SystemTime,
        runtime_now: pulsebeam_runtime::time::Instant,
    ) -> Result<Self, TokenError> {
        let refreshed = Self::from_authority(
            self.authority.clone(),
            self.permissions.clone(),
            wall_now,
            runtime_now,
        )?;
        Ok(Self {
            revision: self.revision,
            ..refreshed
        })
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn permissions(&self) -> &super::permissions::ResourcePermissions {
        &self.permissions
    }

    fn allows_current_room(&self) -> bool {
        self.authority
            .room_id
            .as_ref()
            .is_none_or(|room| self.permissions.allows_join(room))
    }

    pub(crate) fn deadline(&self) -> pulsebeam_runtime::time::Instant {
        self.deadline
    }

    pub(crate) fn native_expiry(&self) -> Result<i64, TokenError> {
        i64::try_from(self.expiry().unix_seconds()).map_err(|_| TokenError::Invalid)
    }

    pub(crate) fn expiry(&self) -> AuthorizationExpiry {
        self.authority.expiry
    }

    fn matches_participant(&self, room: Option<RoomId>, participant: ParticipantId) -> bool {
        self.authority.room_id == room && self.authority.participant_id == participant
    }

    fn matches_endpoint(&self, room: ProjectRoomKey, participant: ParticipantId) -> bool {
        self.authority.project_id == room.project
            && self.matches_participant(Some(room.room), participant)
    }

    fn matches_scope(
        &self,
        scope: crate::entity::ConnectionScope,
        participant: ParticipantId,
    ) -> bool {
        self.authority.project_id == scope.project
            && self.authority.room_id == scope.room
            && self.authority.participant_id == participant
    }

    fn matches_identity(&self, authorization: &VerifiedAuthorization) -> bool {
        self.authority.project_id == authorization.project_id
            && self.authority.participant_id == authorization.participant_id
            && self.authority.room_id == authorization.room_id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AuthorizationExpiryWork {
    deadline: pulsebeam_runtime::time::Instant,
    participant_id: ParticipantId,
    connection_id: ConnectionId,
}

#[derive(Debug)]
pub enum ControllerCommand {
    InspectOwnership {
        reply: oneshot::Sender<bool>,
    },
    InspectMediaProtection {
        room: ProjectRoomKey,
        publication: PublicationKey,
        reply: oneshot::Sender<bool>,
    },
    DrainMediaRelay {
        room: ProjectRoomKey,
        publication: PublicationKey,
        relay: (pulsebeam_core::identity::NodeId, std::num::NonZeroU64),
        reply: oneshot::Sender<bool>,
    },
    Admission(AdmissionCommand),
    #[cfg(test)]
    PeerOwnership(peer_ownership::Command),
    PublisherHandoff(PublisherHandoffCommand),
    StandbyControl(StandbyControlCommand),
    CreateParticipant(
        Box<CreateParticipant>,
        oneshot::Sender<Result<CreateParticipantReply, ControllerError>>,
    ),
    DeleteSdpResource(DeleteSdpResource),
    DeleteNative(
        NativeResourceRequest,
        oneshot::Sender<Result<(), ControllerError>>,
    ),
    ReplaceAuthorization(
        NativeResourceRequest,
        u64,
        oneshot::Sender<Result<u64, ControllerError>>,
    ),
}

pub struct AdmissionCommand(Box<OwnedCreateCommand>);

pub(super) struct OwnedRtcCreate {
    pub state: ParticipantState,
    pub bootstrap: OwnedBootstrap,
}

pub(super) enum OwnedBootstrap {
    Web(pulsebeam_rtc::ValidatedOffer),
    Lite(Box<pulsebeam_proto::native_lite::Create>),
}

struct OwnedCreateCommand {
    message: OwnedRtcCreate,
    attempt: OwnershipAttempt,
    reply: OwnedReply,
}

impl std::fmt::Debug for AdmissionCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AdmissionCommand([redacted])")
    }
}

impl AdmissionCommand {
    pub(super) fn create_http(
        message: OwnedRtcCreate,
        key: uuid::Uuid,
        base_path: axum::http::HeaderValue,
        binding: ownership::RequestBinding,
        successor_receipt: Option<Vec<u8>>,
        reply: OwnedReply,
    ) -> Self {
        Self(Box::new(OwnedCreateCommand {
            message,
            attempt: OwnershipAttempt {
                key: ownership::AttemptId(key),
                binding,
                base_path,
                successor_receipt,
            },
            reply,
        }))
    }
}

#[derive(Debug)]
pub struct CreateParticipant {
    pub state: ParticipantState,
    pub(super) selection: super::sdp::Selection,
    pub offer: pulsebeam_rtc::ValidatedOffer,
}

#[derive(Debug)]
pub struct CreateParticipantReply {
    pub answer: String,
}

pub struct DeleteSdpResource {
    pub principal: VerifiedPrincipal,
    pub connection_id: ConnectionId,
    pub profile: SignalingProtocol,
}

impl std::fmt::Debug for DeleteSdpResource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("DeleteSdpResource([redacted])")
    }
}

pub struct NativeResourceRequest {
    pub principal: VerifiedPrincipal,
    pub connection_id: ConnectionId,
}

impl std::fmt::Debug for NativeResourceRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("NativeResourceRequest([redacted])")
    }
}

#[derive(Debug)]
pub struct PublisherHandoffCommand(Box<publisher_handoffs::Request>);

#[derive(Debug)]
pub struct StandbyControlCommand(Box<standby_egress::Request>);

#[derive(Debug)]
pub struct DeleteNative {
    pub authorization: VerifiedAuthorization,
    pub connection_id: ConnectionId,
}

#[derive(Debug)]
pub struct ReplaceAuthorization {
    pub authorization: VerifiedAuthorization,
    pub connection_id: ConnectionId,
    pub expected_revision: u64,
}

#[derive(thiserror::Error, Debug)]
pub enum ControllerError {
    #[error("sdp offer is rejected: {0}")]
    OfferRejected(#[from] NegotiatorError),
    #[error("server is busy, please try again later.")]
    ServiceUnavailable,
    #[error("participant connection was superseded")]
    Superseded,
    #[error("participant authorization expired")]
    AuthorizationExpired,
    #[error("native connection grant is gone")]
    GrantGone,
    #[error("joined recovery is no longer available")]
    RecoveryUnavailable,
    #[error("authorization cannot replace this connection grant")]
    AuthorizationRejected,
    #[error("authorization precondition does not match")]
    AuthorizationPrecondition { revision: u64 },
    #[error("requested receive source is unavailable")]
    SourceUnavailable,
    #[error("requested receive source is incompatible with the offer")]
    SourceIncompatible,
    #[error("IO error: {0}")]
    IOError(#[from] io::Error),
    #[error("unknown error: {0}")]
    Unknown(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControllerTurn {
    Work,
    Maintenance,
}

const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(250);
const API_COMMAND_BUDGET: usize = 16;
const MAX_PENDING_MATERIALIZATIONS: usize = API_COMMAND_BUDGET;
const SOCKET_COMMAND_EGRESS_BUDGET: usize = 64;
const PENDING_NATIVE_DELETE_BYTES: usize = 64 * 1024;
const CUTOFF_WRITER_BYTES: usize =
    std::mem::size_of::<(oneshot::Sender<()>, oneshot::Receiver<()>)>();
pub(super) const MAX_CUTOFF_WRITERS: usize = PENDING_NATIVE_DELETE_BYTES / CUTOFF_WRITER_BYTES;
const NATIVE_DELETE_TIMEOUT: Duration = Duration::from_secs(30);
type DeleteWaiters = arrayvec::ArrayVec<oneshot::Sender<()>, 4>;

enum NativeDeleteReply {
    Http(oneshot::Sender<Result<(), ControllerError>>),
    Publication {
        participant: ParticipantId,
        connection_id: ConnectionId,
        reference: u64,
    },
}

#[derive(Debug)]
struct PublicationCutoff {
    participant: ParticipantId,
    connection_id: ConnectionId,
    reference: u64,
    success: bool,
}

#[derive(Debug)]
struct NativeDeletionCompletion {
    bytes: usize,
    publication: Option<PublicationCutoff>,
    ownership: Option<cutoff::Completion>,
}

struct PendingMaterialization {
    native: Option<StateProtocolHandler>,
    command: Option<SocketCommand>,
    control: EndpointControl,
    ack: Option<oneshot::Receiver<ownership::Incarnation>>,
    participant: ParticipantId,
    claim: ownership::ClaimRank,
    authorization: AuthorizationLease,
    profile: SignalingProtocol,
    transport: crate::SocketBinding,
    scope: crate::entity::ConnectionScope,
    answer: StagedAnswer,
    whep_bindings: super::sdp::MediaTracks<super::negotiator::WhepBinding>,
    owned: Option<OwnedMaterialization>,
}

enum StagedAnswer {
    Whip(String),
    Whep(String),
    Web {
        capabilities: pulsebeam_proto::state::RtpCapabilities,
        answer: String,
        resources: Box<pulsebeam_proto::native_lite::WebResourceBootstrap>,
    },
    Lite(Box<pulsebeam_proto::native_lite::Bootstrap>),
}

struct OwnedMaterialization {
    ticket: ownership::Ticket,
    image: creation::Image,
    successor_receipt: Option<Vec<u8>>,
}

enum MaterializationSuccess {
    Answer(String),
    Owned(ownership::ResultBytes),
}

impl PendingMaterialization {
    fn connection_id(&self) -> ConnectionId {
        self.claim.connection()
    }

    fn endpoint(&self) -> Option<EndpointKey> {
        self.scope.endpoint(self.participant)
    }

    fn incarnation(&self) -> ownership::Incarnation {
        ownership::Incarnation {
            participant: self.participant,
            connection: self.connection_id(),
            transport: self.transport,
        }
    }
}

struct OwnershipAttempt {
    key: ownership::AttemptId,
    binding: ownership::RequestBinding,
    base_path: axum::http::HeaderValue,
    successor_receipt: Option<Vec<u8>>,
}

impl PendingMaterialization {
    fn creation_response(
        &self,
        base_path: &axum::http::HeaderValue,
    ) -> Result<creation::Image, OwnedAdmissionError> {
        let authority = &self.authorization.authority;
        let response = match &self.answer {
            StagedAnswer::Web {
                answer,
                resources,
                capabilities,
            } => creation::Image::native(
                base_path,
                authority,
                self.connection_id(),
                capabilities,
                answer,
                resources,
            ),
            StagedAnswer::Lite(bootstrap) => {
                creation::Image::encode(base_path, authority, self.connection_id(), 0, bootstrap)
            }
            StagedAnswer::Whip(_) | StagedAnswer::Whep(_) => {
                return Err(ControllerError::ServiceUnavailable.into());
            }
        };
        response.map_err(OwnedAdmissionError::Image)
    }
}

enum OwnedPreparation {
    Start(ownership::Ticket, Box<PendingMaterialization>),
    Replay(ownership::Ticket),
}

#[derive(Debug)]
pub(crate) enum OwnedAdmissionError {
    Request(ControllerError),
    Authority(ownership::Error),
    Image(creation::Error),
    PendingHttp,
}

impl From<ControllerError> for OwnedAdmissionError {
    fn from(error: ControllerError) -> Self {
        Self::Request(error)
    }
}

impl From<ownership::Error> for OwnedAdmissionError {
    fn from(error: ownership::Error) -> Self {
        Self::Authority(error)
    }
}

enum RequiredAction {
    Materialize {
        pending: PendingMaterialization,
        reply: MaterializationReply,
    },
}

struct MaterializationWork {
    pending: PendingMaterialization,
    reply: MaterializationReply,
    ack: oneshot::Receiver<ownership::Incarnation>,
    ready: Poll<Option<ownership::install::Applied<ownership::Incarnation>>>,
    awaiting_predecessor_cutoff: bool,
    superseded: bool,
    cutoffs: DeleteWaiters,
    started: pulsebeam_runtime::time::Instant,
}

impl MaterializationWork {
    fn observe(&mut self, receipt: Option<ownership::Incarnation>) {
        self.ready = Poll::Ready(
            ownership::install::InstallObservation(receipt).applied(self.pending.incarnation()),
        );
    }
    fn matches_native(
        &self,
        authorization: &VerifiedAuthorization,
        connection: ConnectionId,
    ) -> bool {
        let pending = &self.pending;
        pending.endpoint() == endpoint_for_authorization(authorization)
            && pending.connection_id() == connection
            && pending.profile == SignalingProtocol::State
            && pending.authorization.matches_identity(authorization)
    }
}

fn endpoint_for_authorization(authorization: &VerifiedAuthorization) -> Option<EndpointKey> {
    Some(EndpointKey {
        room: ProjectRoomKey {
            project: authorization.project_id,
            room: authorization.room_id?,
        },
        participant: authorization.participant_id,
    })
}

type PublisherAnchorSample<T> = (
    T,
    oneshot::Receiver<Option<crate::fabric::PublisherPosition>>,
);

type OwnedReply = oneshot::Sender<Result<creation::Delivery, super::api::ProblemResponse>>;

struct OwnedDelivery {
    reply: OwnedReply,
    permit: pulsebeam_runtime::sync::OwnedSemaphorePermit,
}

enum MaterializationReply {
    Create(oneshot::Sender<Result<CreateParticipantReply, ControllerError>>),
    Owned(Option<OwnedDelivery>),
}

struct NativeService {
    handler: StateProtocolHandler,
    deadline: Option<pulsebeam_runtime::time::Instant>,
}

pub struct ControllerActor {
    links: Option<super::link::Links>,
    core: ControllerCore,
    placement: placement::Placement,
    execution: Option<MigrationHandle>,
    migration: Option<(placement::ServiceMove, Migration)>,
    negotiator: Negotiator,
    cluster_id: u16,
    node_id: u16,
    egress_ready: bool,
    lifecycle: TrackLifecycle,
    command_backlog: CommandBacklog,
    authorization_expiries: BTreeSet<AuthorizationExpiryWork>,
    deletion_tx: pulsebeam_runtime::sync::mpsc::Sender<NativeDeletionCompletion>,
    deletion_rx: pulsebeam_runtime::sync::mpsc::Receiver<NativeDeletionCompletion>,
    deletion_bytes: usize,
    ownership: ownership::Authority,
    peer_ownership: ownership::observations::Observations,
    peer_selections: peer_ownership::Selections,
    provisioned_peers: Vec<peer_ownership::provisioned::Peer>,
    admitted_boots:
        Option<pulsebeam_runtime::sync::mpsc::Receiver<crate::cluster::admission::AdmittedBoot>>,
    regional_mesh: Option<crate::cluster::mesh::Exchange>,
    regional_routing: Option<regional_routing::Routing>,
    ownership_entropy: pulsebeam_runtime::rand::Rng,
    receipt_trust: Option<ownership::receipt::Authority>,
    publisher_handoffs: publisher_handoffs::PublisherHandoffs,
    standby_outbox: standby_egress::Outbox,
    delivery_budget: creation::DeliveryBudget,
    materializations: VecDeque<MaterializationWork>,
    native_connections: std::collections::HashMap<ConnectionId, NativeService>,
    // Removed from the live registry but still retaining a terminal transport.
    retiring_native: std::collections::HashMap<ConnectionId, native_service::RetiringNative>,
    source_lookup_index: native_service::SourceLookupIndex,
    catalog: catalog::CatalogRuntime,
    native_ready_tx: mailbox::Sender<ConnectionId>,
    native_ready_rx: mailbox::Receiver<ConnectionId>,
    native_deadlines: BTreeSet<(pulsebeam_runtime::time::Instant, ConnectionId)>,
}

impl ControllerActor {
    pub(crate) fn set_links(
        &mut self,
        links: pulsebeam_link::LinkControl,
        origin: pulsebeam_runtime::time::Instant,
    ) {
        self.links = Some(super::link::Links::new(links, origin));
    }

    pub(crate) fn set_link_node(&mut self, node: log::RelayNode) {
        if let Some(links) = &mut self.links {
            links.set_node(node);
        }
    }

    pub(crate) fn new(
        ownership_entropy: pulsebeam_runtime::rand::Rng,
        socket_commands: Vec<mailbox::Sender<SocketCommand>>,
        candidates: Vec<LocalCandidate>,
        publishers: Option<crate::cluster::fabric::provision::Registrar>,
    ) -> Self {
        let socket_count = socket_commands.len();
        let (native_ready_tx, native_ready_rx) =
            mailbox::bounded(const { std::num::NonZeroUsize::new(16_384).unwrap() });
        let (deletion_tx, deletion_rx) = pulsebeam_runtime::sync::mpsc::channel(API_COMMAND_BUDGET);
        Self {
            links: None,
            core: ControllerCore::with_sockets(socket_count),
            placement: placement::Placement::default(),
            execution: None,
            migration: None,
            negotiator: Negotiator::new(candidates),
            cluster_id: 0,
            node_id: 0,
            egress_ready: false,
            lifecycle: TrackLifecycle::with_publishers(publishers),
            command_backlog: CommandBacklog::new(socket_commands),
            authorization_expiries: BTreeSet::new(),
            deletion_tx,
            deletion_rx,
            deletion_bytes: 0,
            ownership: ownership::Authority::default(),
            peer_ownership: peer_ownership::new_observations(),
            peer_selections: peer_ownership::Selections::default(),
            provisioned_peers: Vec::new(),
            admitted_boots: None,
            regional_mesh: None,
            regional_routing: None,
            ownership_entropy,
            receipt_trust: None,
            publisher_handoffs: publisher_handoffs::PublisherHandoffs::default(),
            standby_outbox: standby_egress::Outbox::default(),
            delivery_budget: creation::DeliveryBudget::new(),
            materializations: VecDeque::new(),
            native_connections: std::collections::HashMap::new(),
            retiring_native: std::collections::HashMap::new(),
            source_lookup_index: native_service::SourceLookupIndex::default(),
            catalog: catalog::CatalogRuntime::default(),
            native_ready_tx,
            native_ready_rx,
            native_deadlines: BTreeSet::new(),
        }
    }

    pub(crate) fn set_publisher_handoff_store(
        &mut self,
        store: crate::cluster::handoff::Store,
    ) -> anyhow::Result<()> {
        self.publisher_handoffs.set_store(store)
    }

    pub(crate) fn set_ownership_mode(&mut self, mode: OwnershipMode) {
        self.receipt_trust = match mode {
            OwnershipMode::Unavailable => None,
            OwnershipMode::Standalone => Some(ownership::receipt::Authority::Local(Box::new(
                ownership::receipt::StandaloneTrust::new(&mut self.ownership_entropy),
            ))),
        };
    }

    pub(crate) fn set_execution(&mut self, execution: Option<MigrationHandle>) {
        self.execution = execution;
    }

    fn maintain_placement(&mut self, now: pulsebeam_runtime::time::Instant) {
        if let Some((_, migration)) = self.migration.as_mut() {
            match migration.try_complete() {
                Ok(false) => return,
                result => {
                    if let Some((movement, _)) = self.migration.take() {
                        self.placement.attempted(now);
                        if let Err(error) = result {
                            tracing::warn!(?movement, %error, "service move failed");
                        }
                    }
                }
            }
        }
        let Some(execution) = self.execution.as_ref() else {
            return;
        };
        let decision = execution.with_snapshot(|snapshot| {
            snapshot.and_then(|snapshot| {
                self.placement
                    .rebalance(
                        pulsebeam_runtime::time::Instant::now(),
                        snapshot,
                        self.command_backlog.socket_count(),
                    )
                    .and_then(|movement| {
                        Some((
                            movement,
                            snapshot.at.checked_add(placement::MAX_OBSERVATION_AGE)?,
                        ))
                    })
            })
        });
        if let Some((movement, adopt_by)) = decision {
            match execution.try_move_service(movement.id, movement.destination, adopt_by) {
                Ok(migration) => self.migration = Some((movement, migration)),
                Err(error) => {
                    self.placement.attempted(now);
                    tracing::warn!(?movement, %error, "service move unavailable");
                }
            }
        }
    }

    pub(crate) async fn run(
        mut self,
        mut command_rx: mailbox::Receiver<ControllerCommand>,
        mut endpoint_event_rx: mailbox::Receiver<EndpointReport>,
        shutdown: CancellationToken,
    ) {
        let mut poll_interval = pulsebeam_runtime::time::interval(MAINTENANCE_INTERVAL);
        poll_interval.set_missed_tick_behavior(pulsebeam_runtime::time::MissedTickBehavior::Skip);

        describe_controller_metrics();

        while let Some(turn) = self
            .wait_for_turn(
                &mut command_rx,
                &mut endpoint_event_rx,
                &shutdown,
                &mut poll_interval,
            )
            .await
        {
            #[cfg(feature = "sim")]
            crate::sim_metrics::wait_controller_stall().await;

            self.tick(&mut command_rx, &mut endpoint_event_rx, turn);
        }
    }

    async fn wait_for_turn(
        &mut self,
        command_rx: &mut mailbox::Receiver<ControllerCommand>,
        endpoint_event_rx: &mut mailbox::Receiver<EndpointReport>,
        shutdown: &CancellationToken,
        poll_interval: &mut pulsebeam_runtime::time::Interval,
    ) -> Option<ControllerTurn> {
        let authorization_deadline = self
            .authorization_expiries
            .first()
            .map(|work| work.deadline)
            .into_iter()
            .chain(self.native_deadlines.first().map(|(deadline, _)| *deadline))
            .chain(self.peer_ownership.deadline())
            .chain(self.peer_selections.deadline())
            .chain(
                self.provisioned_peers
                    .iter()
                    .map(peer_ownership::provisioned::Peer::deadline),
            )
            .min();
        let egress_ready = self.has_ready_egress();
        let trusted = self
            .receipt_trust
            .as_ref()
            .is_some_and(ownership::receipt::Authority::ready);
        pulsebeam_runtime::select! {
            biased;
            _ = shutdown.cancelled() => return None,
            _ = poll_interval.tick() => return Some(ControllerTurn::Maintenance),
            () = std::future::ready(()), if egress_ready => {},
            _ = pulsebeam_runtime::time::sleep_until(
                authorization_deadline.unwrap_or_else(pulsebeam_runtime::time::Instant::now)
            ), if authorization_deadline.is_some() => {},
            true = endpoint_event_rx.readable() => {},
            true = self.native_ready_rx.readable() => {},
            () = poll_fn(|cx| Self::poll_materializations(&mut self.materializations, cx)) => {},
            () = poll_fn(|cx| {
                let links = &mut self.links;
                let now = pulsebeam_runtime::time::Instant::now();
                if self.provisioned_peers.iter_mut().any(|peer| {
                        peer.poll_control(cx).is_ready() || (trusted && links.as_mut()
                            .is_some_and(|links| peer.poll_target_samples(links, now, cx)))
                    })
                {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }) => {},
            Some(bytes) = self.deletion_rx.recv() => {
                self.release_deletion(bytes);
            },
            result = self.publisher_handoffs.wait_for_write() => {
                self.publisher_handoffs.complete_write(result);
            },
            true = command_rx.readable() => {},
        }
        Some(ControllerTurn::Work)
    }

    fn tick(
        &mut self,
        command_rx: &mut mailbox::Receiver<ControllerCommand>,
        endpoint_event_rx: &mut mailbox::Receiver<EndpointReport>,
        turn: ControllerTurn,
    ) {
        let started = pulsebeam_runtime::time::Instant::now();
        for _ in 0..API_COMMAND_BUDGET {
            let Ok(bytes) = self.deletion_rx.try_recv() else {
                break;
            };
            self.release_deletion(bytes);
        }
        self.expire_authorizations(started, SystemTime::now());
        self.expire_peer_sources(started);
        self.drive_regional_boots(started);
        self.drive_provisioned_peers(started);
        self.advance_materializations();
        if let Some(links) = &mut self.links {
            links.reap();
        }
        let mut endpoint_events: usize = 0;
        for _ in 0..ENDPOINT_EVENT_BUDGET {
            let Ok(event) = endpoint_event_rx.try_recv() else {
                break;
            };
            endpoint_events = endpoint_events.saturating_add(1);
            self.handle_endpoint_event(event);
        }
        self.record_budget_hit("endpoint_events", endpoint_events, ENDPOINT_EVENT_BUDGET);

        if turn == ControllerTurn::Maintenance {
            self.ownership.expire(started, API_COMMAND_BUDGET);
            self.maintain_placement(pulsebeam_runtime::time::Instant::now());
        }

        let mut commands: usize = 0;
        for _ in 0..API_COMMAND_BUDGET {
            let Ok(command) = command_rx.try_recv() else {
                break;
            };
            commands = commands.saturating_add(1);
            if let Some(required) = self.process_command(command) {
                self.start_materialization(required);
            }
        }
        self.record_budget_hit("api_commands", commands, API_COMMAND_BUDGET);

        self.service_native_connections();
        let mut catalog = std::mem::take(&mut self.catalog);
        catalog.service(self);
        self.catalog = catalog;
        self.advance_incarnation_cutoffs();
        self.egress_ready = self.flush_command_backlog();
        metrics::histogram!("control_tick_us").record(started.elapsed().as_micros() as f64);
    }

    fn process_command(&mut self, command: ControllerCommand) -> Option<RequiredAction> {
        match command {
            ControllerCommand::InspectOwnership { reply } => {
                let ready = matches!(&self.receipt_trust,Some(ownership::receipt::Authority::Provisioned(trust)) if self.provisioned_claim_views_ready(trust,Instant::now()));
                let _ = reply.send(ready);
                None
            }
            ControllerCommand::InspectMediaProtection {
                room,
                publication,
                reply,
            } => {
                let protected = self.regional_routing.as_ref().is_some_and(|routing| {
                    routing.protected_media(self, room, publication, Instant::now())
                });
                let _ = reply.send(protected);
                None
            }
            ControllerCommand::DrainMediaRelay {
                room,
                publication,
                relay: (node, generation),
                reply,
            } => {
                let drained = self.regional_routing.take().is_some_and(|mut routing| {
                    let result = routing.drain_media_relay(
                        self,
                        room,
                        publication,
                        crate::cluster::mesh::Member { node, generation },
                        Instant::now(),
                    );
                    self.regional_routing = Some(routing);
                    result
                });
                let _ = reply.send(drained);
                None
            }
            ControllerCommand::Admission(command) => {
                self.process_admission(command, SystemTime::now());
                None
            }
            #[cfg(test)]
            ControllerCommand::PeerOwnership(command) => {
                self.process_peer_ownership(command);
                None
            }
            ControllerCommand::CreateParticipant(message, reply) => {
                if self.materializations.len() >= MAX_PENDING_MATERIALIZATIONS {
                    let _ = reply.send(Err(ControllerError::ServiceUnavailable));
                    return None;
                }
                match self.begin_create_participant(*message) {
                    Ok(pending) => Some(RequiredAction::Materialize {
                        pending,
                        reply: MaterializationReply::Create(reply),
                    }),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        None
                    }
                }
            }
            ControllerCommand::DeleteSdpResource(message) => {
                let wall_now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                if message.profile != SignalingProtocol::State
                    && !message.principal.expiry().is_expired_at(wall_now)
                {
                    let authorization = self
                        .sdp_resource_lease(message.connection_id, message.profile)
                        .and_then(|accepted| {
                            message
                                .principal
                                .authorize_existing(&accepted.authority)
                                .ok()
                        });
                    if let Some(authorization) = authorization {
                        for work in &mut self.materializations {
                            if work.pending.connection_id() == message.connection_id
                                && work.pending.endpoint()
                                    == endpoint_for_authorization(&authorization)
                                && work.pending.profile == message.profile
                            {
                                work.superseded = true;
                            }
                        }
                        self.remove_incarnation(
                            authorization.participant_id,
                            message.connection_id,
                        );
                    }
                }
                None
            }
            ControllerCommand::DeleteNative(message, reply) => {
                let wall_now = SystemTime::now();
                let connection_id = message.connection_id;
                let result =
                    self.authorize_native_resource(message, wall_now)
                        .and_then(|authorization| {
                            self.begin_native_delete(
                                DeleteNative {
                                    authorization,
                                    connection_id,
                                },
                                wall_now,
                            )
                        });
                match result {
                    Ok((bytes, acks)) => {
                        let completed = self.deletion_tx.clone();
                        pulsebeam_runtime::task::spawn(async move {
                            complete_native_delete(
                                acks,
                                NativeDeleteReply::Http(reply),
                                completed,
                                bytes,
                            )
                            .await;
                        });
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
                None
            }
            ControllerCommand::PublisherHandoff(command) => {
                self.process_publisher_handoff(*command.0, SystemTime::now());
                None
            }
            ControllerCommand::StandbyControl(command) => {
                self.process_standby_control(
                    *command.0,
                    pulsebeam_runtime::time::Instant::now(),
                    SystemTime::now(),
                );
                None
            }
            ControllerCommand::ReplaceAuthorization(message, expected_revision, reply) => {
                let wall_now = SystemTime::now();
                let connection_id = message.connection_id;
                let result =
                    self.authorize_native_resource(message, wall_now)
                        .and_then(|authorization| {
                            self.replace_authorization(
                                ReplaceAuthorization {
                                    authorization,
                                    connection_id,
                                    expected_revision,
                                },
                                wall_now,
                                pulsebeam_runtime::time::Instant::now(),
                            )
                        });
                let _ = reply.send(result);
                None
            }
        }
    }

    fn process_admission(&mut self, command: AdmissionCommand, wall_now: SystemTime) {
        let OwnedCreateCommand {
            message,
            attempt,
            reply,
        } = *command.0;
        if !reply.is_closed()
            && let Err((reply, error)) = self.submit_owned_create(message, attempt, reply, wall_now)
        {
            let _ = reply.send(Err(error.into()));
        }
    }

    fn submit_owned_create(
        &mut self,
        message: OwnedRtcCreate,
        attempt: OwnershipAttempt,
        reply: OwnedReply,
        wall_now: SystemTime,
    ) -> Result<ownership::Ticket, (OwnedReply, OwnedAdmissionError)> {
        let Some(permit) = self.delivery_budget.reserve() else {
            return Err((reply, ControllerError::ServiceUnavailable.into()));
        };
        let prepared = match self.begin_owned_create(message, attempt, wall_now) {
            Ok(prepared) => prepared,
            Err(error) => return Err((reply, error)),
        };
        match prepared {
            OwnedPreparation::Start(ticket, pending) => {
                self.start_materialization(RequiredAction::Materialize {
                    pending: *pending,
                    reply: MaterializationReply::Owned(Some(OwnedDelivery { reply, permit })),
                });
                Ok(ticket)
            }
            OwnedPreparation::Replay(ticket) => {
                let bytes = match self
                    .ownership
                    .result(&ticket, pulsebeam_runtime::time::Instant::now())
                {
                    Ok(bytes) => bytes,
                    Err(error) => return Err((reply, error.into())),
                };
                let _ = reply.send(Ok(creation::Delivery::new(bytes, permit)));
                Ok(ticket)
            }
        }
    }

    fn begin_owned_create(
        &mut self,
        message: OwnedRtcCreate,
        attempt: OwnershipAttempt,
        wall_now: SystemTime,
    ) -> Result<OwnedPreparation, OwnedAdmissionError> {
        let OwnershipAttempt {
            key,
            binding,
            successor_receipt,
            base_path,
        } = attempt;
        let OwnedRtcCreate {
            mut state,
            bootstrap,
        } = message;
        if let Some(connection) = endpoint_for_authorization(&state.authorization.authority)
            .and_then(|endpoint| self.reserved_handoff_connection(endpoint))
        {
            state.connection_id = connection;
        }
        if !self
            .receipt_trust
            .as_ref()
            .is_some_and(ownership::receipt::Authority::ready)
        {
            return Err(ControllerError::ServiceUnavailable.into());
        }
        let lease = &state.authorization;
        if !lease.allows_current_room() {
            return Err(ControllerError::AuthorizationRejected.into());
        }
        if lease.is_expired_at(wall_now) {
            return Err(ControllerError::AuthorizationExpired.into());
        }
        let principal = ownership::PrincipalKey::from_verified(&lease.authority).scoped(key);
        let now = pulsebeam_runtime::time::Instant::now();
        let eligible = match self.ownership.decide(&principal, key, binding, now)? {
            ownership::Admission::Pending => return Err(OwnedAdmissionError::PendingHttp),
            ownership::Admission::Replay(ticket) => return Ok(OwnedPreparation::Replay(ticket)),
            ownership::Admission::Start(prepared) => prepared,
        };
        let endpoint = endpoint_for_authorization(&lease.authority);
        let claim = self.admission_claim(
            endpoint,
            state.connection_id,
            successor_receipt.as_deref(),
            wall_now,
        )?;
        if let Some(endpoint) =
            endpoint.filter(|&endpoint| !self.candidate_is_newer(endpoint, claim))
        {
            if self.reserved_handoff_connection(endpoint) == Some(claim.connection()) {
                // The durable handoff can arrive before peer views reflect the predecessor cutoff.
                return Err(ownership::Error::QuiescencePending.into());
            }
            return Err(ControllerError::Superseded.into());
        }
        let handoff_target =
            endpoint.filter(|&endpoint| self.local_handoff_target(endpoint).is_some());
        if handoff_target.is_some_and(|endpoint| {
            self.reserved_handoff_connection(endpoint) != Some(state.connection_id)
        }) {
            return Err(ControllerError::Superseded.into());
        }
        if endpoint.is_some_and(|endpoint| {
            self.materializations.iter().any(|work| {
                work.awaiting_predecessor_cutoff && work.pending.endpoint() == Some(endpoint)
            })
        }) {
            return Err(ownership::Error::QuiescencePending.into());
        }
        if self.materializations.len() >= MAX_PENDING_MATERIALIZATIONS
            || self.materializations.try_reserve(1).is_err()
        {
            return Err(ControllerError::ServiceUnavailable.into());
        }
        let mut pending = match bootstrap {
            OwnedBootstrap::Web(offer) => self.begin_web_participant(state, offer),
            OwnedBootstrap::Lite(request) => self.begin_lite_participant(state, *request),
        }?;
        pending.claim = claim;
        let image = match pending.creation_response(&base_path) {
            Ok(image) => image,
            Err(error) => {
                self.discard_materialization(pending, DeleteWaiters::new());
                return Err(error);
            }
        };
        let claim_now = pulsebeam_runtime::time::Instant::now();
        let claim_wall = wall_now.checked_add(claim_now.saturating_duration_since(now));
        if claim_wall.is_none_or(|wall| pending.authorization.is_expired_at(wall)) {
            self.discard_materialization(pending, DeleteWaiters::new());
            return Err(ControllerError::AuthorizationExpired.into());
        }
        let ticket = match self.ownership.start(eligible, claim_now) {
            Ok(ticket) => ticket,
            Err(error) => {
                self.discard_materialization(pending, DeleteWaiters::new());
                return Err(error.into());
            }
        };
        let live = self.ownership.live_predecessor(&ticket);
        self.fence_predecessors(&ticket, claim, live);
        self.advance_materializations();
        let lease = &pending.authorization;
        if let Err(error) = self
            .ownership
            .bind(&ticket, &lease.authority, pending.incarnation())
        {
            drop(image);
            self.discard_materialization(pending, DeleteWaiters::new());
            self.ownership.retire(&ticket, claim_now);
            return Err(error.into());
        }
        if pending.endpoint().is_some() {
            tracing::trace!(target: log::ADMISSION_REFINEMENT,
                event = "reserved", project = %pending.scope.project,
                candidate = %pending.connection_id(), socket = pending.transport.socket.index(),
                transport = %pending.transport, owned = true,
                predecessor = live.as_ref().map(|prior| tracing::field::display(prior.connection)));
        }
        pending.owned = Some(OwnedMaterialization {
            ticket: ticket.clone(),
            image,
            successor_receipt,
        });
        if let Some(endpoint) = handoff_target {
            self.publisher_handoffs.consume_target(endpoint);
        }
        Ok(OwnedPreparation::Start(ticket, Box::new(pending)))
    }

    fn admission_claim(
        &self,
        endpoint: Option<EndpointKey>,
        connection: ConnectionId,
        successor: Option<&[u8]>,
        wall_now: SystemTime,
    ) -> Result<ownership::ClaimRank, OwnedAdmissionError> {
        if let Some(receipt) = successor {
            return self.successor_rank(receipt, endpoint, connection, wall_now);
        }
        if endpoint.is_some_and(|key| {
            self.core.registry.get_endpoint(key).is_some()
                    || self
                        .materializations
                        .iter()
                        .any(|work| work.pending.endpoint() == Some(key))
                    // A durable handoff reserves the exact candidate, but admission
                    // still waits for the remote claim to disappear from fresh views.
                    || (self.reserved_handoff_connection(key) != Some(connection)
                        && self
                            .peer_ownership
                            .highest(key, Instant::now(), |rank| {
                                !self.peer_lineage_retired(key, rank)
                            })
                            .is_some())
        }) {
            return Err(ControllerError::Superseded.into());
        }
        Ok(ownership::ClaimRank::root(connection))
    }

    fn successor_rank(
        &self,
        proof: &[u8],
        endpoint: Option<EndpointKey>,
        connection: ConnectionId,
        wall_now: SystemTime,
    ) -> Result<ownership::ClaimRank, OwnedAdmissionError> {
        use ownership::receipt::Error;
        let endpoint = endpoint.ok_or(ownership::Error::InvalidReceipt)?;
        let trust = self
            .receipt_trust
            .as_deref()
            .ok_or(ControllerError::ServiceUnavailable)?;
        let now = wall_now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let predecessor = ownership::receipt::validate_predecessor(trust, proof, endpoint, now)
            .map_err(|error| -> OwnedAdmissionError {
                match error {
                    Error::Invalid | Error::Scope => ownership::Error::InvalidReceipt.into(),
                    Error::Unfresh => ControllerError::ServiceUnavailable.into(),
                    Error::Expired | Error::NoAuthority => {
                        ControllerError::RecoveryUnavailable.into()
                    }
                    Error::Retired => ownership::Error::Replaced.into(),
                }
            })?;
        if self
            .core
            .registry
            .get_endpoint(endpoint)
            .is_some_and(|current| {
                current.connection_id != predecessor.connection()
                    || current.claim != Some(predecessor)
            })
        {
            return Err(ControllerError::Superseded.into());
        }
        predecessor
            .successor(connection)
            .ok_or_else(|| ownership::Error::InvalidReceipt.into())
    }

    fn validate_pending_successor(
        &self,
        pending: &PendingMaterialization,
        owned: Option<&OwnedMaterialization>,
        wall_now: SystemTime,
    ) -> Result<(), ControllerError> {
        if owned.is_some()
            && !self
                .receipt_trust
                .as_ref()
                .is_some_and(ownership::receipt::Authority::ready)
        {
            return Err(ControllerError::ServiceUnavailable);
        }
        let Some(proof) = owned.and_then(|owned| owned.successor_receipt.as_deref()) else {
            return Ok(());
        };
        match self.successor_rank(proof, pending.endpoint(), pending.connection_id(), wall_now) {
            Ok(rank) => ownership::install::confirm_rank(
                rank,
                pending.claim,
                ControllerError::RecoveryUnavailable,
            ),
            Err(OwnedAdmissionError::Authority(ownership::Error::Replaced)) => {
                Err(ControllerError::Superseded)
            }
            Err(OwnedAdmissionError::Request(error)) => Err(error),
            _ => Err(ControllerError::RecoveryUnavailable),
        }
    }

    fn retire_defeated_lineage(
        &mut self,
        previous: &crate::control::registry::ParticipantMeta,
        winner: ownership::ClaimRank,
    ) {
        if let (Some(endpoint), Some(previous), Some(trust)) = (
            previous.endpoint(),
            previous.claim,
            self.receipt_trust.as_deref_mut(),
        ) && previous.lineage() != winner.lineage()
        {
            trust.retire(endpoint, previous);
        }
    }

    fn fence_predecessors(
        &mut self,
        ticket: &ownership::Ticket,
        winner: ownership::ClaimRank,
        keep: Option<ownership::Incarnation>,
    ) {
        for incarnation in self.ownership.predecessors(ticket) {
            if keep == Some(incarnation) {
                continue;
            }
            for work in &mut self.materializations {
                if work.pending.incarnation() == incarnation {
                    work.superseded = true;
                }
            }
            let previous = self
                .core
                .registry
                .get_incarnation(incarnation.participant, incarnation.connection)
                .filter(|meta| meta.transport == incarnation.transport)
                .cloned();
            if let Some(meta) = previous {
                self.retire_defeated_lineage(&meta, winner);
                self.terminate_incarnation(
                    incarnation.participant,
                    meta,
                    None,
                    ConnectionEnd::Replaced(Some(winner.connection())),
                );
            }
            self.ownership.retry_retirement(incarnation);
        }
    }

    fn submit_materialization(
        &mut self,
        pending: &PendingMaterialization,
    ) -> Result<bool, ControllerError> {
        let matches_identity = match pending.command.as_ref() {
            Some(SocketCommand::MaterializeParticipant {
                transport, config, ..
            }) => {
                *transport == pending.transport
                    && config.connection_id == pending.connection_id()
                    && config.participant_id == pending.participant
                    && config.scope == pending.scope
                    && config.profile == pending.profile
            }
            _ => false,
        };
        if !matches_identity || !self.core.reserved(pending.transport) {
            return Err(ControllerError::ServiceUnavailable);
        }
        if pending.owned.is_some() && pending.authorization.is_expired_at(SystemTime::now()) {
            return Err(ControllerError::AuthorizationExpired);
        }
        if pending
            .endpoint()
            .is_some_and(|endpoint| !self.candidate_is_newer(endpoint, pending.claim))
        {
            return Err(ControllerError::Superseded);
        }
        let Some(owned) = &pending.owned else {
            return Ok(true);
        };
        match self
            .ownership
            .submit_bound(&owned.ticket, pending.incarnation())
        {
            Ok(()) => Ok(true),
            Err(ownership::Error::QuiescencePending) => Ok(false),
            Err(ownership::Error::Replaced) => Err(ControllerError::Superseded),
            Err(_) => Err(ControllerError::ServiceUnavailable),
        }
    }

    fn discard_materialization(
        &mut self,
        mut pending: PendingMaterialization,
        cutoffs: DeleteWaiters,
    ) {
        let Some(command) = pending.command.take() else {
            pulsebeam_runtime::fatal!("cannot locally discard an issued materialization");
        };
        drop(command);
        if let Some(owned) = pending.owned.take() {
            self.ownership.cancel_bound(
                &owned.ticket,
                pending.incarnation(),
                pulsebeam_runtime::time::Instant::now(),
            );
        }
        self.core.release_transport(pending.transport);
        for cutoff in cutoffs {
            let _ = cutoff.send(());
        }
    }

    fn issue_materialization(&mut self, pending: &mut PendingMaterialization) {
        let Some(command) = pending.command.take() else {
            pulsebeam_runtime::fatal!("materialization must retain its socket command");
        };
        tracing::trace!(target: log::ADMISSION_REFINEMENT,
            event = "submitted", candidate = %pending.connection_id(),
            socket = pending.transport.socket.index(), transport = %pending.transport,
            owned = pending.owned.is_some());
        self.command_backlog
            .push_back((pending.transport.socket, command));
    }

    fn start_materialization(&mut self, action: RequiredAction) {
        let RequiredAction::Materialize { mut pending, reply } = action;
        if pending.owned.is_none() && pending.endpoint().is_some() {
            tracing::trace!(target: log::ADMISSION_REFINEMENT,
                event = "reserved", project = %pending.scope.project,
                candidate = %pending.connection_id(), socket = pending.transport.socket.index(),
                transport = %pending.transport, owned = false);
        }
        let submitted = match self.submit_materialization(&pending) {
            Ok(submitted) => submitted,
            Err(error) => {
                self.discard_materialization(pending, DeleteWaiters::new());
                Self::reply_materialization(reply, Err(error));
                return;
            }
        };
        let Some(ack) = pending.ack.take() else {
            pulsebeam_runtime::fatal!("materialization must retain its acknowledgement receiver");
        };
        if submitted {
            self.issue_materialization(&mut pending);
        }
        self.materializations.push_back(MaterializationWork {
            pending,
            reply,
            ack,
            ready: Poll::Pending,
            awaiting_predecessor_cutoff: false,
            superseded: false,
            cutoffs: DeleteWaiters::new(),
            started: pulsebeam_runtime::time::Instant::now(),
        });
    }

    fn poll_materializations(
        work: &mut VecDeque<MaterializationWork>,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        for pending in work {
            if let MaterializationReply::Owned(slot) = &mut pending.reply
                && let Some(delivery) = slot
                && delivery.reply.poll_closed(cx).is_ready()
            {
                *slot = None;
            }
            if pending.awaiting_predecessor_cutoff {
                continue;
            }
            if pending.ready.is_ready() {
                return Poll::Ready(());
            }
            if let Poll::Ready(result) = Pin::new(&mut pending.ack).poll(cx) {
                pending.observe(result.ok());
                return Poll::Ready(());
            }
        }
        Poll::Pending
    }

    fn advance_materializations(&mut self) {
        for _ in 0..self.materializations.len().min(API_COMMAND_BUDGET) {
            let Some(mut work) = self.materializations.pop_front() else {
                break;
            };
            if work.awaiting_predecessor_cutoff {
                if work.superseded
                    || !work.cutoffs.is_empty()
                    || work
                        .pending
                        .owned
                        .as_ref()
                        .is_some_and(|owned| self.ownership.predecessors_retired(&owned.ticket))
                {
                    self.finish_materialization(work);
                } else {
                    self.materializations.push_back(work);
                }
                continue;
            }
            if work.pending.command.is_some() {
                let submitted = if work.superseded || !work.cutoffs.is_empty() {
                    Err(ControllerError::Superseded)
                } else {
                    self.submit_materialization(&work.pending)
                };
                match submitted {
                    Ok(false) => {
                        self.materializations.push_back(work);
                        continue;
                    }
                    Err(error) => {
                        self.discard_materialization(work.pending, work.cutoffs);
                        Self::reply_materialization(work.reply, Err(error));
                        continue;
                    }
                    Ok(true) => self.issue_materialization(&mut work.pending),
                }
            }
            if work.ready.is_pending() {
                match work.ack.try_recv() {
                    Ok(actual) => work.observe(Some(actual)),
                    Err(oneshot::error::TryRecvError::Closed) => work.observe(None),
                    Err(oneshot::error::TryRecvError::Empty) => {}
                }
            }
            if work.ready.is_pending()
                || (matches!(work.ready, Poll::Ready(Some(_)))
                    && self.begin_predecessor_cutoff(&mut work))
            {
                self.materializations.push_back(work);
            } else {
                self.finish_materialization(work);
            }
        }
    }

    fn begin_predecessor_cutoff(&mut self, work: &mut MaterializationWork) -> bool {
        let pending = &work.pending;
        let (Some(owned), Some(endpoint)) = (pending.owned.as_ref(), pending.endpoint()) else {
            return false;
        };
        let lease = &pending.authorization;
        let wall_now = SystemTime::now();
        if work.superseded
            || !work.cutoffs.is_empty()
            || !self.ownership.selected(&owned.ticket)
            || self.ownership.live_predecessor(&owned.ticket).is_none()
            || self
                .validate_pending_successor(pending, Some(owned), wall_now)
                .is_err()
            || lease.is_expired_at(wall_now)
            || !lease.matches_endpoint(endpoint.room, endpoint.participant)
            || !lease.allows_current_room()
            || (pending.profile == SignalingProtocol::State && lease.native_expiry().is_err())
            || !self.candidate_is_newer(endpoint, pending.claim)
            || !self.core.reserved(pending.transport)
        {
            return false;
        }
        self.fence_predecessors(&owned.ticket, pending.claim, None);
        work.awaiting_predecessor_cutoff = true;
        true
    }

    fn finish_materialization(&mut self, work: MaterializationWork) {
        let MaterializationWork {
            mut pending,
            reply,
            ready,
            started,
            superseded,
            cutoffs,
            ..
        } = work;
        // A prepared transport has its own inbox. The predecessor's writer must
        // still retire before ownership can commit the new connection.
        use ownership::install::{self, Finish};
        let incarnation = pending.incarnation();
        let Poll::Ready(applied) = ready else {
            pulsebeam_runtime::fatal!("installation must resolve before commitment");
        };
        let transport = pending.transport;
        let socket = transport.socket;
        let scope = pending.scope;
        let owned = pending.owned.take();
        let wall_now = SystemTime::now();
        let prepared = applied.is_some();
        let selected = match (applied, &owned) {
            (Some(receipt), Some(owned)) => {
                self.ownership
                    .select_install(&owned.ticket, receipt, ControllerError::Superseded)
            }
            (receipt, _) => Ok(receipt),
        };
        let validation = if superseded
            || !cutoffs.is_empty()
            || selected.is_err()
            || pending
                .endpoint()
                .is_some_and(|endpoint| !self.candidate_is_newer(endpoint, pending.claim))
        {
            Err(ControllerError::Superseded)
        } else {
            self.validate_pending_successor(&pending, owned.as_ref(), wall_now)
        };
        metrics::histogram!("control_materialization_wait_us")
            .record(started.elapsed().as_micros() as f64);
        let result = match install::finish(selected, validation) {
            Finish::Publish(publication) => {
                self.complete_materialization(pending, publication, wall_now)
            }
            Finish::Retry => {
                if let Some(owned) = &owned {
                    self.ownership.retry_failed_materialization(&owned.ticket);
                }
                Err(ControllerError::ServiceUnavailable)
            }
            Finish::Reject(error) => Err(error),
        };
        let committed = result.is_ok();
        let result = result.and_then(|(published, answer)| {
            let installed = published.into_target();
            let is_owned = owned.is_some();
            let success = if let Some(OwnedMaterialization { ticket, image, .. }) = owned {
                let now = pulsebeam_runtime::time::Instant::now();
                self.ownership
                    .commit_install(&ticket, installed, image, now)
                    .map_err(|_| ControllerError::ServiceUnavailable)?;
                let bytes = self.ownership.result(&ticket, now).unwrap_or_else(|_| {
                    pulsebeam_runtime::fatal!("committed ownership image must remain available");
                });
                MaterializationSuccess::Owned(bytes)
            } else {
                MaterializationSuccess::Answer(answer)
            };
            if scope.joined_room().is_some() {
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "committed", project = %scope.project,
                    candidate = %installed.connection, socket = socket.index(),
                    transport = %installed.transport, owned = is_owned);
            }
            Ok(success)
        });
        if result.is_err() {
            if committed {
                let meta = self
                    .core
                    .registry
                    .get_incarnation(incarnation.participant, incarnation.connection)
                    .cloned()
                    .unwrap_or_else(|| {
                        pulsebeam_runtime::fatal!("committed materialization lost its incarnation");
                    });
                self.terminate_incarnation(
                    incarnation.participant,
                    meta,
                    None,
                    ConnectionEnd::Closed,
                );
            } else if prepared || !cutoffs.is_empty() || self.ownership.has_incarnation(incarnation)
            {
                self.retire_transport(incarnation, cutoffs);
            } else {
                self.core.release_transport(transport);
            }
        }
        Self::reply_materialization(reply, result);
    }

    fn retire_transport(&mut self, incarnation: ownership::Incarnation, cutoffs: DeleteWaiters) {
        let ownership::Incarnation {
            connection,
            transport,
            ..
        } = incarnation;
        let socket = transport.socket;
        // Any ingress socket can learn a provisional alias before authentication.
        // Only the registered owner has an endpoint to drain and fence.
        for index in 0..self.command_backlog.socket_count() {
            let Ok(ingress) = SocketId::try_from(index) else {
                pulsebeam_runtime::fatal!("configured socket index exceeds SocketId");
            };
            self.command_backlog.push_back((
                ingress,
                SocketCommand::Retire {
                    connection,
                    address: transport,
                },
            ));
        }
        for ack in cutoffs {
            self.command_backlog
                .push_back((socket, SocketCommand::FenceEndpoint { connection, ack }));
        }
        self.core.release_transport(transport);
        self.ownership.queue_retirement(incarnation);
    }

    fn reply_materialization(
        reply: MaterializationReply,
        result: Result<MaterializationSuccess, ControllerError>,
    ) {
        match reply {
            MaterializationReply::Create(reply) => {
                let _ = reply.send(result.map(|success| {
                    let MaterializationSuccess::Answer(answer) = success else {
                        pulsebeam_runtime::fatal!(
                            "owned creation cannot return an uncharged answer"
                        );
                    };
                    CreateParticipantReply { answer }
                }));
            }
            MaterializationReply::Owned(None) => {}
            MaterializationReply::Owned(Some(OwnedDelivery { reply, permit })) => {
                let result = result
                    .map(|success| {
                        let MaterializationSuccess::Owned(bytes) = success else {
                            pulsebeam_runtime::fatal!("owned creation must return charged bytes");
                        };
                        creation::Delivery::new(bytes, permit)
                    })
                    .map_err(|error| super::api::ApiError::JoinError(error).into_problem());
                let _ = reply.send(result);
            }
        }
    }

    #[cfg(test)]
    fn current_incarnation(&self, participant: ParticipantId, connection_id: ConnectionId) -> bool {
        self.core
            .registry
            .get_incarnation(participant, connection_id)
            .is_some()
    }

    fn owns_local_publication(
        &self,
        connection: ConnectionId,
        track: &crate::track::TrackMeta,
    ) -> bool {
        let endpoint = EndpointKey {
            room: track.room,
            participant: track.origin,
        };
        self.core
            .registry
            .get_endpoint(endpoint)
            .is_some_and(|owner| {
                owner.connection_id == track.connection_id
                    && track.connection_id == connection
                    && owner
                        .claim
                        .is_none_or(|rank| !self.peer_lineage_retired(endpoint, rank))
            })
    }

    fn handle_endpoint_event(&mut self, (connection_id, event): EndpointReport) {
        match event {
            EndpointEvent::LocalFabricRtpSourceReady {
                meta,
                encoding,
                source,
            } => {
                if self.owns_local_publication(connection_id, &meta)
                    && let Some(outcome) = self.lifecycle.set_local_rtp_source_ready(
                        &meta,
                        encoding,
                        source,
                        &self.core.registry,
                    )
                {
                    self.publish_track_lifecycle(outcome);
                }
            }
            EndpointEvent::TrackPublished(track) => {
                if !self.owns_local_publication(connection_id, track.meta()) {
                    return;
                }
                if let Some(outcome) = self.lifecycle.publish(track.clone(), &self.core.registry) {
                    self.observe_native_source(track.meta(), true);
                    self.publish_track_lifecycle(outcome);
                }
            }
            EndpointEvent::OwnedTrackUnpublished { meta, reference } => {
                if self.owns_local_publication(connection_id, &meta) {
                    self.begin_owned_unpublish(meta, reference);
                }
            }
            EndpointEvent::TrackUnpublished(meta) => {
                if !self.owns_local_publication(connection_id, &meta) {
                    return;
                }
                if let Some(outcome) = self.lifecycle.unpublish(
                    EndpointKey {
                        room: meta.room,
                        participant: meta.origin,
                    },
                    meta.id,
                    &self.core.registry,
                ) {
                    self.observe_native_source(&meta, false);
                    self.publish_track_lifecycle(outcome);
                }
            }
            EndpointEvent::OwnedSubscriptionSet { request } => {
                if request.reference == 0
                    || !self
                        .core
                        .registry
                        .get_incarnation(request.subscriber, connection_id)
                        .is_some_and(|_| self.native_connections.contains_key(&connection_id))
                {
                    return;
                }
                if let Some(outcome) = self.lifecycle.set_owned_subscription(
                    connection_id,
                    request,
                    &self.core.registry,
                ) {
                    self.publish_track_lifecycle(outcome);
                }
            }
            EndpointEvent::OwnedSubscriptionRemoved {
                source_room,
                subscriber,
                reference,
            } => self.begin_owned_cutoff(subscriber, connection_id, reference, source_room, None),
            EndpointEvent::TransportAuthenticated {
                flow,
                source_socket,
            } => {
                let Some((_, endpoint)) = self.core.registry.get_connection(connection_id) else {
                    return;
                };
                let address = endpoint.transport;
                let owner_socket = address.socket;
                #[cfg(feature = "sim")]
                pulsebeam_runtime::net::install_steering_flow(
                    flow.source,
                    flow.destination,
                    owner_socket.get(),
                );
                if source_socket != owner_socket {
                    self.command_backlog.push_back((
                        owner_socket,
                        SocketCommand::AuthenticateTransport { flow, address },
                    ));
                }
                self.command_backlog.push_back((
                    source_socket,
                    SocketCommand::AuthenticateTransport { flow, address },
                ));
            }
            EndpointEvent::ParticipantClosed { participant } => {
                self.remove_incarnation(participant, connection_id);
            }
        }
    }

    fn release_deletion(&mut self, completed: NativeDeletionCompletion) {
        self.deletion_bytes = self
            .deletion_bytes
            .checked_sub(completed.bytes)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("native deletion credit released twice"));
        if let Some(result) = completed.ownership {
            let generation = result.generation;
            if let Some(incarnation) = result.finish(&mut self.ownership, Instant::now()) {
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "retired", predecessor = %incarnation.connection, generation);
                self.publisher_handoffs.cutoff_applied(incarnation);
            }
        }
        if let Some(result) = completed.publication
            && self
                .core
                .registry
                .get_incarnation(result.participant, result.connection_id)
                .is_some()
            && let Some(service) = self.native_connections.get_mut(&result.connection_id)
        {
            let queued = service.handler.cutoff(result.reference, result.success);
            self.finish_native_observation(result.connection_id, queued);
        }
    }

    fn begin_owned_unpublish(&mut self, meta: crate::track::TrackMeta, reference: u64) {
        self.begin_owned_cutoff(
            meta.origin,
            meta.connection_id,
            reference,
            meta.room,
            Some(meta),
        );
    }

    fn begin_owned_cutoff(
        &mut self,
        participant: ParticipantId,
        connection_id: ConnectionId,
        reference: u64,
        source_room: ProjectRoomKey,
        publication: Option<crate::track::TrackMeta>,
    ) {
        let Some(current) = self
            .core
            .registry
            .get_incarnation(participant, connection_id)
        else {
            return;
        };
        if current.scope.project != source_room.project
            || publication
                .as_ref()
                .is_some_and(|track| current.scope.joined_room() != Some(track.room))
        {
            return;
        }
        let Some(service) = self.native_connections.get_mut(&connection_id) else {
            return;
        };
        match service.handler.begin_cutoff(reference) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                self.finish_native_observation(connection_id, Err(error));
                return;
            }
        }
        let receiver_cutoff = publication.is_none();
        let outcome = if let Some(meta) = publication {
            let outcome = self.lifecycle.unpublish(
                EndpointKey {
                    room: meta.room,
                    participant: meta.origin,
                },
                meta.id,
                &self.core.registry,
            );
            if outcome.is_some() {
                self.observe_native_source(&meta, false);
            }
            outcome
        } else {
            self.lifecycle.unsubscribe_owned(
                source_room,
                connection_id,
                reference,
                &self.core.registry,
            )
        };
        let mut writers = Default::default();
        if let Some(mut outcome) = outcome {
            writers = std::mem::take(&mut outcome.writers);
            self.publish_track_lifecycle(outcome);
        }
        let mut acks = writers.pending;
        let bytes = acks
            .len()
            .saturating_add(usize::from(receiver_cutoff))
            .saturating_mul(CUTOFF_WRITER_BYTES)
            .saturating_add(std::mem::size_of::<NativeDeletionCompletion>().saturating_mul(2))
            .saturating_add(std::mem::size_of::<NativeDeleteReply>());
        let admitted = reference != 0
            && !writers.failed
            && self.deletion_bytes.saturating_add(bytes) <= PENDING_NATIVE_DELETE_BYTES
            && (!receiver_cutoff || acks.try_reserve_exact(1).is_ok());
        if !admitted {
            self.release_deletion(NativeDeletionCompletion {
                bytes: 0,
                ownership: None,
                publication: Some(PublicationCutoff {
                    participant,
                    connection_id,
                    reference,
                    success: false,
                }),
            });
            return;
        }
        if receiver_cutoff {
            // A disabled receiver may already have withdrawn its grant. Fence the
            // exact physical writer after all withdrawals on the same endpoint FIFO.
            let (tx, rx) = oneshot::channel();
            acks.push(rx);
            if let Some(control) = self.core.registry.control(connection_id) {
                control.offer(EndpointChange::Fence(WriterFence::Receiver(reference, tx)));
            }
        }
        self.deletion_bytes = self.deletion_bytes.saturating_add(bytes);
        let completed = self.deletion_tx.clone();
        pulsebeam_runtime::task::spawn(complete_native_delete(
            acks,
            NativeDeleteReply::Publication {
                participant,
                connection_id,
                reference,
            },
            completed,
            bytes,
        ));
    }

    fn sdp_resource_lease(
        &self,
        connection: ConnectionId,
        profile: SignalingProtocol,
    ) -> Option<&AuthorizationLease> {
        if let Some((participant, meta)) = self.core.registry.get_connection(connection)
            && meta.profile == profile
            && meta.authorization.matches_scope(meta.scope, participant)
        {
            return Some(&meta.authorization);
        }
        self.materializations.iter().find_map(|work| {
            let pending = &work.pending;
            let lease = &pending.authorization;
            (pending.connection_id() == connection
                && pending.profile == profile
                && lease.matches_scope(pending.scope, pending.participant))
            .then_some(lease)
        })
    }

    fn authorize_native_resource(
        &self,
        request: NativeResourceRequest,
        wall_now: SystemTime,
    ) -> Result<VerifiedAuthorization, ControllerError> {
        if request.principal.expiry().is_expired_at(
            wall_now
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        ) {
            return Err(ControllerError::AuthorizationExpired);
        }
        let accepted = self
            .native_resource_lease(request.connection_id)
            .ok_or(ControllerError::GrantGone)?;
        if request.principal.project_id() != accepted.authority.project_id
            || request.principal.participant_id() != &accepted.authority.participant_id
        {
            return Err(ControllerError::AuthorizationRejected);
        }
        let authorization = request
            .principal
            .authorize_existing(&accepted.authority)
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        if !accepted.matches_identity(&authorization) {
            return Err(ControllerError::AuthorizationRejected);
        }
        Ok(authorization)
    }

    fn begin_native_delete(
        &mut self,
        request: DeleteNative,
        wall_now: SystemTime,
    ) -> Result<(usize, Vec<oneshot::Receiver<()>>), ControllerError> {
        let verified = request.authorization;
        if verified.expiry.is_expired_at(
            wall_now
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        ) {
            return Err(ControllerError::AuthorizationExpired);
        }
        let connection = request.connection_id;
        let bytes = std::mem::size_of::<ControllerCommand>()
            .saturating_add(std::mem::size_of::<SocketCommand>().saturating_mul(2))
            .saturating_add(std::mem::size_of::<DeleteWaiters>())
            .saturating_add(std::mem::size_of::<oneshot::Receiver<()>>().saturating_mul(2));
        if self.deletion_bytes.saturating_add(bytes) > PENDING_NATIVE_DELETE_BYTES {
            return Err(ControllerError::ServiceUnavailable);
        }
        let pending = self
            .materializations
            .iter_mut()
            .find(|work| work.matches_native(&verified, connection));
        let matches = |meta: &crate::control::registry::ParticipantMeta| {
            meta.profile == SignalingProtocol::State
                && meta.scope.room == verified.room_id
                && meta.authorization.matches_identity(&verified)
        };
        let terminal = self
            .retiring_native
            .get_mut(&connection)
            .filter(|r| matches(&r.meta));
        let (transport, waiters) = if let Some(work) = pending {
            (work.pending.transport, Some(&mut work.cutoffs))
        } else if let Some(retiring) = terminal {
            (retiring.meta.transport, Some(&mut retiring.cutoffs))
        } else {
            let meta = self
                .core
                .registry
                .get_incarnation(verified.participant_id, connection)
                .filter(|meta| matches(meta))
                .ok_or(ControllerError::GrantGone)?;
            (meta.transport, None)
        };
        let socket = transport.socket;
        if self.command_backlog.is_closed(socket) {
            return Err(ControllerError::ServiceUnavailable);
        }
        let (tx, receipt) = oneshot::channel();
        if let Some(waiters) = waiters {
            waiters
                .try_push(tx)
                .map_err(|_| ControllerError::ServiceUnavailable)?;
        } else {
            self.remove_incarnation(verified.participant_id, connection);
            self.command_backlog.push_back((
                socket,
                SocketCommand::FenceEndpoint {
                    connection,
                    ack: tx,
                },
            ));
        }
        self.deletion_bytes = self.deletion_bytes.saturating_add(bytes);
        Ok((bytes, vec![receipt]))
    }

    fn replace_authorization(
        &mut self,
        request: ReplaceAuthorization,
        wall_now: SystemTime,
        runtime_now: pulsebeam_runtime::time::Instant,
    ) -> Result<u64, ControllerError> {
        let verified = request.authorization;
        let meta = self
            .core
            .registry
            .get_incarnation(verified.participant_id, request.connection_id)
            .ok_or(ControllerError::GrantGone)?;
        if meta.profile != SignalingProtocol::State {
            return Err(ControllerError::GrantGone);
        }
        if meta.scope.room != verified.room_id {
            return Err(ControllerError::AuthorizationRejected);
        }
        let previous = &meta.authorization;
        if !previous.matches_identity(&verified) {
            return Err(ControllerError::AuthorizationRejected);
        }
        if previous.is_expired_at(wall_now) {
            self.remove_incarnation(verified.participant_id, request.connection_id);
            return Err(ControllerError::GrantGone);
        }
        if previous.revision() != request.expected_revision {
            return Err(ControllerError::AuthorizationPrecondition {
                revision: previous.revision(),
            });
        }
        i64::try_from(verified.expiry.unix_seconds())
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        let participant = verified.participant_id;
        let connection_id = request.connection_id;
        let mut lease = AuthorizationLease::from_verified(verified, wall_now, runtime_now)
            .map_err(|_| ControllerError::AuthorizationExpired)?;
        lease.revision = previous
            .revision()
            .checked_add(1)
            .ok_or(ControllerError::ServiceUnavailable)?;
        if !lease.allows_current_room() {
            self.terminate_incarnation(
                participant,
                meta.clone(),
                None,
                ConnectionEnd::AuthorizationRevoked,
            );
            return Err(ControllerError::AuthorizationRejected);
        }
        let changed = (lease.authority != previous.authority)
            .then_some((lease.authority.project_id, lease.authority.token_id));
        let previous_deadline = previous.deadline();
        self.observe_native_authorization(connection_id, &lease)?;
        self.catalog.revoke_observations(connection_id);
        self.source_lookup_index.revoke_reads(connection_id);
        self.authorization_expiries
            .remove(&AuthorizationExpiryWork {
                deadline: previous_deadline,
                participant_id: participant,
                connection_id,
            });
        let revision = lease.revision();
        let deadline = lease.deadline();
        self.core
            .registry
            .update_authorization(&participant, connection_id, lease);
        self.authorization_expiries.insert(AuthorizationExpiryWork {
            deadline,
            participant_id: participant,
            connection_id,
        });
        if let Some((project, token)) = changed {
            log::credential_event(false, project, token, connection_id);
        }
        Ok(revision)
    }
}

impl ControllerActor {
    fn publish_track_lifecycle(&mut self, outcome: TrackLifecycleOutcome) {
        self.stage_lifecycle(outcome, None);
    }

    fn stage_lifecycle(
        &mut self,
        outcome: TrackLifecycleOutcome,
        displaced: Option<(ConnectionId, &EndpointControl)>,
    ) {
        if let Some(scope) = outcome.withdraw_import
            && let Some(links) = &mut self.links
        {
            links.withdraw_import(scope);
        }
        let mut operations = outcome.operations.into_iter().peekable();
        while let Some(operation) = operations.next() {
            let connection = operation.connection();
            // Replacement already removed the old registry row. Its FIFO still
            // owns any final writer disposition, never the winner's FIFO.
            let control = match (&operation, displaced) {
                (TrackLifecycleOperation::Revoke(..), Some((old, route))) if connection == old => {
                    Some(route)
                }
                _ => self.core.registry.control(connection),
            };
            if let Some(control) = control {
                let adjacent = std::iter::from_fn(|| {
                    operations.next_if(|next| {
                        next.connection() == connection
                            && (displaced.is_none_or(|(old, _)| old != connection)
                                || matches!(next, TrackLifecycleOperation::Revoke(..)))
                    })
                });
                control.offer_all(
                    std::iter::once(operation)
                        .chain(adjacent)
                        .filter_map(|op| self.endpoint_change(op)),
                );
            }
        }
    }

    fn endpoint_change(&self, op: TrackLifecycleOperation) -> Option<EndpointChange> {
        Some(match op {
            TrackLifecycleOperation::ParticipantEffect {
                effect, lifetime, ..
            } => EndpointChange::Effect(effect, lifetime),
            TrackLifecycleOperation::MatchImport(grant) => {
                let source = self
                    .links
                    .as_ref()?
                    .imported_source(grant.publication(), Instant::now())?;
                EndpointChange::install(grant, source, None)
            }
            TrackLifecycleOperation::Install {
                grant,
                source,
                selected_encoding,
            } => EndpointChange::install(grant, source, selected_encoding),
            TrackLifecycleOperation::Revoke(grant, done) => {
                debug_assert!(!grant.is_live());
                EndpointChange::Fence(WriterFence::Revoke(grant, done))
            }
        })
    }

    fn stage_peer_wan_live_receive(
        &mut self,
        now: pulsebeam_runtime::time::Instant,
        spec: super::link::wan::WanLiveReceiveSpec,
    ) -> Option<peer_ownership::relay::fabric::WanLiveRouteAck> {
        let publication = spec.source.publisher.publication;
        let scope = if spec.path.transit().is_some() {
            None
        } else {
            Some(self.lifecycle.import_scope(spec.source.room, publication)?)
        };
        let links = self.links.as_mut()?;
        let ack = links.stage_wan_live_receive(now, spec, scope).ok()?;
        if scope.is_some()
            && let Some(source) = links.imported_source(publication, now)
        {
            for grant in self.lifecycle.viewers(publication) {
                if let Some(control) = self.core.registry.control(grant.connection()) {
                    control.offer(EndpointChange::install(grant.clone(), source.clone(), None));
                }
            }
        }
        Some(ack)
    }

    fn receive_wan_video_budget(
        &mut self,
        network: pulsebeam_link::NetworkId,
        budget: peer_ownership::target_demand::Budget,
        now: pulsebeam_runtime::time::Instant,
    ) {
        let Some(expires) = budget.expires(now) else {
            return;
        };
        let Some((ack, cutoff, route_expires)) = self.links.as_mut().and_then(|links| {
            links.accept_wan_video_share(
                network,
                budget.label,
                budget.incarnation,
                budget.generation,
                now,
            )
        }) else {
            return;
        };
        if let Some(stats) = self
            .lifecycle
            .source_exact(ack.room, ack.publication)
            .and_then(crate::track::Track::stats)
        {
            stats.refresh_wan_video_budget(
                ack.incarnation,
                cutoff,
                budget.bps,
                expires.min(route_expires),
                now,
            );
        }
    }

    fn drive_wan_target_demands(
        &mut self,
        network: pulsebeam_link::NetworkId,
        lane: &pulsebeam_link::PeerControl,
        epoch: pulsebeam_runtime::time::Instant,
        now: pulsebeam_runtime::time::Instant,
    ) {
        use pulsebeam_runtime::time::Duration;
        if !lane.is_ready() {
            return;
        }
        let Some(links) = &mut self.links else { return };
        links.drive_wan_target_demands(network, now, |ack, generation, projection, expires| {
            let demand = peer_ownership::target_demand::Demand {
                label: ack.media_binding.ssrc(),
                incarnation: ack.incarnation,
                generation,
                projection,
                ttl_ms: if projection.is_some() {
                    crate::fabric::target_demand::LEASE_MS
                } else {
                    0
                },
            };
            let deadline = now
                .checked_add(Duration::from_millis(150))
                .unwrap_or(now)
                .min(expires);
            let Some(cutoff) = deadline
                .checked_duration_since(epoch)
                .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
                .map(pulsebeam_link::LinkTime)
            else {
                return false;
            };
            demand
                .encode()
                .is_some_and(|frame| lane.try_send(frame, cutoff).is_ok())
        });
    }

    fn sample_wan_publisher_anchors(
        &mut self,
        snapshot: &ownership::observations::Snapshot,
    ) -> Vec<PublisherAnchorSample<(ProjectRoomKey, crate::fabric::PublisherAnchor)>> {
        snapshot
            .iter()
            .flat_map(|(endpoint, fact)| {
                fact.publications.iter().filter_map(|publication| {
                    let connection = fact.claim.connection();
                    let key = publication
                        .data_publisher(connection)
                        .map(|publisher| publisher.publication)
                        .or_else(|| publication.wan_rtp_publication().map(|(key, _)| key))?;
                    Some((endpoint.room, key, connection))
                })
            })
            .take(peer_ownership::relay::LIMIT)
            .filter_map(|(room, publication, connection)| {
                let publisher =
                    self.lifecycle
                        .network_publisher(room, publication, &self.core.registry)?;
                (publisher.anchor.connection == connection)
                    .then(|| ((room, publisher.anchor), publisher.sample(None)))
            })
            .collect()
    }

    fn flush_command_backlog(&mut self) -> bool {
        let (attempts, progressed) = self.command_backlog.flush(SOCKET_COMMAND_EGRESS_BUDGET);
        self.record_budget_hit("socket_commands", attempts, SOCKET_COMMAND_EGRESS_BUDGET);
        progressed
    }

    fn has_ready_egress(&self) -> bool {
        self.source_lookup_index.has_wakes()
            || self.catalog.has_work()
            || self.egress_ready && !self.command_backlog.is_empty()
    }

    fn record_budget_hit(&self, phase: &'static str, used: usize, budget: usize) {
        debug_assert!(budget > 0);
        if used == budget {
            metrics::counter!("control_tick_budget_hit", "phase" => phase).increment(1);
        }
    }

    fn resolve_whep_sources(
        &self,
        sources: &super::sdp::MediaTracks<super::sdp::SourceAddress>,
        project: crate::entity::ProjectId,
        lease: &AuthorizationLease,
    ) -> Result<super::sdp::MediaTracks<super::negotiator::WhepBinding>, ControllerError> {
        use pulsebeam_core::auth::grants::{Action, TrackKind};
        use pulsebeam_rtc::MediaKind;
        if !sources.iter().all(|(kind, source)| {
            let kind = match kind {
                MediaKind::Audio => TrackKind::Audio,
                MediaKind::Video => TrackKind::Video,
                MediaKind::Data | MediaKind::Control => return false,
            };
            lease.permissions().allows_at_room(
                Action::Subscribe,
                source.room.as_str(),
                Some(source.participant.as_str()),
                Some(kind),
                Some(source.track.as_str()),
            )
        }) {
            return Err(ControllerError::AuthorizationRejected);
        }
        let mut bindings = super::sdp::MediaTracks::default();
        for (kind, source) in sources.iter() {
            let room = ProjectRoomKey {
                project,
                room: source.room,
            };
            let track_kind = match kind {
                MediaKind::Audio => crate::entity::TrackKind::Audio,
                MediaKind::Video => crate::entity::TrackKind::Video,
                MediaKind::Data | MediaKind::Control => {
                    return Err(NegotiatorError::InvalidResources.into());
                }
            };
            let publication = self
                .lifecycle
                .current_named_source(
                    EndpointKey {
                        room,
                        participant: source.participant,
                    },
                    track_kind,
                    source.track,
                    &self.core.registry,
                )
                .ok_or(ControllerError::SourceUnavailable)?;
            bindings
                .insert(
                    kind,
                    super::negotiator::WhepBinding {
                        room,
                        publication: publication.id(),
                        lifetime: self.lifecycle.lifetime(publication.id()),
                    },
                )
                .map_err(|_| NegotiatorError::InvalidResources)?;
        }
        Ok(bindings)
    }

    fn whep_offer(
        &self,
        offer: pulsebeam_rtc::ValidatedOffer,
        bindings: &super::sdp::MediaTracks<super::negotiator::WhepBinding>,
    ) -> Result<pulsebeam_rtc::ValidatedOffer, ControllerError> {
        let mut formats = super::sdp::MediaTracks::default();
        for (kind, binding) in bindings.iter() {
            let track = self
                .lifecycle
                .source_exact(binding.room, binding.publication)
                .ok_or(ControllerError::SourceUnavailable)?;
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
        Ok(offer.with_single_codec(move |codec, fmtp| {
            let Some(receiving) = super::sdp::offered_format(codec, fmtp) else {
                return false;
            };
            formats
                .get(codec.profile.kind())
                .is_some_and(|format| super::sdp::codec_compatible(format, &receiving))
        }))
    }

    fn select_socket(&self) -> Result<SocketId, ControllerError> {
        let choose = |snapshot: Option<&pulsebeam_runtime::rt::ExecutionSnapshot>| {
            self.placement.admit(
                &self.core,
                snapshot,
                pulsebeam_runtime::time::Instant::now(),
            )
        };
        let selected = if let Some(execution) = self.execution.as_ref() {
            execution.with_snapshot(choose)
        } else {
            choose(None)
        };
        selected.ok_or(ControllerError::ServiceUnavailable)
    }

    fn begin_create_participant(
        &mut self,
        message: CreateParticipant,
    ) -> Result<PendingMaterialization, ControllerError> {
        use super::sdp::Selection;
        let CreateParticipant {
            state,
            selection,
            offer,
        } = message;
        let scope = state.scope();
        if !state.authorization.allows_current_room() {
            return Err(ControllerError::AuthorizationRejected);
        }
        let bindings = match (&selection, scope.room) {
            (Selection::Whip(_), Some(_)) => Default::default(),
            (Selection::Whep(sources), None) => {
                self.resolve_whep_sources(sources, scope.project, &state.authorization)?
            }
            _ => return Err(ControllerError::AuthorizationRejected),
        };
        self.stage_rtc(state, bindings, |actor, _, bindings, creds, at| {
            let whep = matches!(selection, Selection::Whep(_));
            let offer = if whep {
                actor.whep_offer(offer, bindings)?
            } else {
                offer
            };
            let (rtc, answer, mut resources) = match actor
                .negotiator
                .answer_validated(offer, creds, at, None)
            {
                Err(NegotiatorError::Rtc(pulsebeam_rtc::AcceptError::NoMatchingCodec)) if whep => {
                    return Err(ControllerError::SourceIncompatible);
                }
                result => result?,
            };
            let answer = match selection {
                Selection::Whip(names) => {
                    resources.name_whip_tracks(&rtc.session, &names)?;
                    StagedAnswer::Whip(answer)
                }
                Selection::Whep(_) => {
                    resources.bind_whep(bindings)?;
                    if let Some(binding) = bindings.get(pulsebeam_rtc::MediaKind::Video) {
                        resources.whep_video = Some(Box::new(
                            actor
                                .lifecycle
                                .source_exact(binding.room, binding.publication)
                                .ok_or(ControllerError::SourceUnavailable)?
                                .clone(),
                        ));
                    }
                    StagedAnswer::Whep(answer)
                }
            };
            Ok((rtc.into(), answer, resources))
        })
    }

    fn begin_web_participant(
        &mut self,
        state: ParticipantState,
        offer: pulsebeam_rtc::ValidatedOffer,
    ) -> Result<PendingMaterialization, ControllerError> {
        if offer.as_str().len() > MAX_NATIVE_SDP_BYTES {
            return Err(NegotiatorError::InvalidResources.into());
        }
        state
            .authorization
            .native_expiry()
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        let capabilities = super::rtp::bootstrap_capabilities(&offer);
        let transport = super::rtp::transport_capabilities(&capabilities)
            .map_err(|_| NegotiatorError::InvalidResources)?;
        self.stage_rtc(state, Default::default(), |actor, state, _, creds, at| {
            let (mut rtc, answer, mut resources) =
                actor
                    .negotiator
                    .answer_validated(offer, creds, at, Some(transport))?;
            if answer.len() > MAX_NATIVE_SDP_BYTES {
                return Err(NegotiatorError::InvalidResources.into());
            }
            rtc.connection
                .update_rtp(pulsebeam_rtc::RtpConfigurationPatch::default())
                .map_err(|error| match error {
                    pulsebeam_rtc::RtpConfigurationError::Capacity => {
                        ControllerError::ServiceUnavailable
                    }
                    pulsebeam_rtc::RtpConfigurationError::CapabilityState
                    | pulsebeam_rtc::RtpConfigurationError::ConnectionState => {
                        ControllerError::Unknown("native RTP initialization failed".to_owned())
                    }
                    _ => NegotiatorError::InvalidResources.into(),
                })?;
            let resource = crate::participant::signaling::web_resource_config()
                .ok_or(NegotiatorError::InvalidResources)?;
            resources.web_resource_channel = Some(
                rtc.connection
                    .install_data_channel(at.into(), resource)
                    .map_err(|(reason, _)| match reason {
                        pulsebeam_rtc::WriteError::InvalidState => {
                            ControllerError::from(NegotiatorError::InvalidResources)
                        }
                        _ => ControllerError::ServiceUnavailable,
                    })?,
            );
            let profiles = super::rtp::web::bootstrap(
                state.connection_id,
                std::mem::take(&mut rtc.rtp_templates),
                rtc.connection
                    .data_message_limit()
                    .ok_or(NegotiatorError::InvalidResources)?,
            )
            .map_err(|_| NegotiatorError::InvalidResources)?;
            let answer = StagedAnswer::Web {
                capabilities,
                answer,
                resources: Box::new(profiles),
            };
            Ok((rtc.into(), answer, resources))
        })
    }

    fn begin_lite_participant(
        &mut self,
        state: ParticipantState,
        request: pulsebeam_proto::native_lite::Create,
    ) -> Result<PendingMaterialization, ControllerError> {
        let lease = &state.authorization;
        let room = lease
            .authority
            .room_id
            .ok_or(ControllerError::AuthorizationRejected)?;
        if room.as_str() != request.room {
            return Err(ControllerError::AuthorizationRejected);
        }
        lease
            .native_expiry()
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        let (profiles, capabilities) = super::rtp::lite::select(&request.capabilities)
            .map_err(|_| NegotiatorError::InvalidResources)?;
        self.stage_rtc(state, Default::default(), |actor, state, _, creds, at| {
            let (rtc, association, control, resources) =
                actor
                    .negotiator
                    .answer_lite(request.association, creds, at, capabilities)?;
            let answer = pulsebeam_proto::native_lite::Bootstrap {
                room_id: room.as_str().to_owned(),
                participant_id: state.participant_id().as_str().to_owned(),
                connection_id: state.connection_id.to_string(),
                association,
                control,
                profiles,
            };
            answer
                .validate()
                .map_err(|_| NegotiatorError::InvalidResources)?;
            Ok((rtc, StagedAnswer::Lite(Box::new(answer)), resources))
        })
    }

    fn stage_rtc(
        &mut self,
        state: ParticipantState,
        whep_bindings: super::sdp::MediaTracks<super::negotiator::WhepBinding>,
        bootstrap: impl FnOnce(
            &mut Self,
            &ParticipantState,
            &super::sdp::MediaTracks<super::negotiator::WhepBinding>,
            super::ufrag::IceCredentials,
            Instant,
        ) -> Result<
            (
                crate::participant::EndpointRtc,
                StagedAnswer,
                super::negotiator::NegotiatedResources,
            ),
            ControllerError,
        >,
    ) -> Result<PendingMaterialization, ControllerError> {
        let participant_id = state.participant_id();
        let scope = state.scope();
        let socket = self.select_socket()?;
        let at = Instant::now();
        let address = self.core.reserve_transport(socket);
        let creds = crate::control::ufrag::credentials(self.cluster_id, self.node_id, address);
        let (rtc, answer, mut resources) = match bootstrap(self, &state, &whep_bindings, creds, at)
        {
            Ok(value) => value,
            Err(error) => {
                self.core.release_transport(address);
                return Err(error);
            }
        };
        let (profile, bootstrap) = match &answer {
            StagedAnswer::Whip(_) => (SignalingProtocol::Whip, None),
            StagedAnswer::Whep(_) => (SignalingProtocol::Whep, None),
            StagedAnswer::Web {
                capabilities,
                resources,
                ..
            } => (
                SignalingProtocol::State,
                Some(
                    DatagramResources::web(resources)
                        .map(|applied| (capabilities.clone(), applied)),
                ),
            ),
            StagedAnswer::Lite(bootstrap) => (
                SignalingProtocol::State,
                Some(
                    bootstrap
                        .control
                        .resource_generation()
                        .ok_or(super::native::OutputError::InvalidObservation)
                        .and_then(|generation| {
                            DatagramResources::lite(generation, &bootstrap.profiles)
                        })
                        .map(|applied| {
                            (
                                super::rtp::lite::media_capabilities(&bootstrap.profiles),
                                applied,
                            )
                        }),
                ),
            ),
        };
        if !resources.publications_allowed(profile, state.authorization.permissions()) {
            self.core.release_transport(address);
            return Err(ControllerError::AuthorizationRejected);
        }
        let connection_id = state.connection_id;
        let native = if let Some(bootstrap) = bootstrap {
            let Ok((capabilities, applied)) = bootstrap else {
                self.core.release_transport(address);
                return Err(ControllerError::ServiceUnavailable);
            };
            let (control, endpoint) = super::native::handoff::pair(
                connection_id,
                self.native_ready_tx.clone(),
                state.authorization.expiry(),
            );
            resources.native_handoff = Some(endpoint);
            let mut native = StateProtocolHandler::new(
                participant_id,
                scope.room,
                Some(capabilities),
                control,
                applied,
            );
            let Ok(compiler) = rtc.connection.rtp_binding_compiler() else {
                self.core.release_transport(address);
                return Err(ControllerError::ServiceUnavailable);
            };
            native.attach_rtp_compiler(compiler);
            let lease = &state.authorization;
            let initialized = lease.native_expiry().ok().and_then(|expiry| {
                native
                    .model
                    .authorization(expiry, lease.revision, lease.permissions().clone())
                    .ok()
            });
            if initialized.is_none() {
                self.core.release_transport(address);
                return Err(ControllerError::AuthorizationRejected);
            }
            Some(native)
        } else {
            None
        };
        let config = ControllerCore::prepare_participant(rtc, resources, &state, profile);
        let (ack_tx, ack_rx) = oneshot::channel();
        let (control, inbox) = EndpointControl::pair();
        Ok(PendingMaterialization {
            native,
            control,
            command: Some(SocketCommand::MaterializeParticipant {
                transport: address,
                inbox,
                config: Box::new(config),
                ack: ack_tx,
            }),
            ack: Some(ack_rx),
            participant: participant_id,
            claim: ownership::ClaimRank::root(connection_id),
            authorization: state.authorization,
            profile,
            transport: address,
            scope,
            answer,
            whep_bindings,
            owned: None,
        })
    }

    fn complete_materialization(
        &mut self,
        pending: PendingMaterialization,
        publication: ownership::install::Publication<ownership::Incarnation>,
        wall_now: SystemTime,
    ) -> Result<
        (
            ownership::install::Published<ownership::Incarnation>,
            String,
        ),
        ControllerError,
    > {
        let installed = publication.target();
        let result = self.commit_applied_materialization(pending, installed, wall_now);
        publication.record(result)
    }

    #[cfg(test)]
    fn commit_materialization(
        &mut self,
        pending: PendingMaterialization,
        wall_now: SystemTime,
    ) -> Result<String, ControllerError> {
        let installed = pending.incarnation();
        self.commit_applied_materialization(pending, installed, wall_now)
    }

    fn commit_applied_materialization(
        &mut self,
        pending: PendingMaterialization,
        installed: ownership::Incarnation,
        wall_now: SystemTime,
    ) -> Result<String, ControllerError> {
        if pending.incarnation() != installed || !self.core.reserved(installed.transport) {
            return Err(ControllerError::Superseded);
        }
        let participant_id = installed.participant;
        for (
            _,
            &super::negotiator::WhepBinding {
                room,
                publication,
                lifetime,
            },
        ) in pending.whep_bindings.iter()
        {
            if self
                .lifecycle
                .network_source(room, publication, &self.core.registry)
                .is_none()
                || self.lifecycle.lifetime(publication) != lifetime
            {
                return Err(ControllerError::SourceUnavailable);
            }
        }
        if let Some(room) = pending.scope.joined_room() {
            self.commit_candidate(
                participant_id,
                room,
                (installed.transport, pending.control),
                pending.claim,
                pending.authorization,
                pending.profile,
                wall_now,
            )?;
        } else {
            let lease = pending.authorization;
            if !lease.matches_scope(pending.scope, participant_id) {
                return Err(ControllerError::AuthorizationRejected);
            }
            if lease.is_expired_at(wall_now) {
                return Err(ControllerError::AuthorizationExpired);
            }
            self.core
                .registry
                .commit_unjoined(
                    pending.scope.project,
                    participant_id,
                    (installed.transport, pending.control),
                    installed.connection,
                    pending.profile,
                    lease,
                )
                .map_err(|_| ControllerError::Superseded)?;
            self.record_admitted_authorization(installed.connection);
        }
        if let Some(mut native) = pending.native {
            native
                .model
                .identify(pending.scope.project, installed.connection);
            let _ = native.handoff.rearm();
            self.native_connections.insert(
                installed.connection,
                NativeService {
                    handler: native,
                    deadline: None,
                },
            );
        }
        for (
            _,
            &super::negotiator::WhepBinding {
                room: source_room,
                publication: track,
                lifetime,
            },
        ) in pending.whep_bindings.iter()
        {
            let Some(reference) = whep_reference(track.kind()) else {
                continue;
            };
            if let Some(outcome) = self.lifecycle.set_owned_subscription(
                installed.connection,
                super::topology::OwnedSubscription {
                    source_room,
                    lifetime,
                    subscriber: participant_id,
                    reference,
                    track,
                    enabled: true,
                },
                &self.core.registry,
            ) {
                self.publish_track_lifecycle(outcome);
            }
        }
        Ok(match pending.answer {
            StagedAnswer::Whip(answer)
            | StagedAnswer::Whep(answer)
            | StagedAnswer::Web { answer, .. } => answer,
            StagedAnswer::Lite(_) => String::new(),
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the commit fence checks one complete prepared connection incarnation"
    )]
    fn commit_candidate(
        &mut self,
        participant_id: ParticipantId,
        room: ProjectRoomKey,
        binding: (crate::SocketBinding, EndpointControl),
        claim: ownership::ClaimRank,
        authorization: AuthorizationLease,
        profile: SignalingProtocol,
        wall_now: SystemTime,
    ) -> Result<(), ControllerError> {
        let connection_id = claim.connection();
        if !authorization.matches_endpoint(room, participant_id)
            || !authorization.allows_current_room()
        {
            return Err(ControllerError::AuthorizationRejected);
        }
        if authorization.is_expired_at(wall_now) {
            return Err(ControllerError::AuthorizationExpired);
        }
        if profile == SignalingProtocol::State {
            authorization
                .native_expiry()
                .map_err(|_| ControllerError::AuthorizationRejected)?;
        }
        let endpoint = EndpointKey {
            room,
            participant: participant_id,
        };
        if !self.candidate_is_newer(endpoint, claim) {
            return Err(ControllerError::Superseded);
        }
        let previous = self
            .core
            .registry
            .commit_ranked_candidate(participant_id, room, binding, claim, profile, authorization)
            .map_err(|_| ControllerError::Superseded)?;
        self.record_admitted_authorization(connection_id);
        if let Some(previous) = previous {
            self.retire_defeated_lineage(&previous.meta, claim);
            self.terminate_incarnation(
                participant_id,
                previous.meta,
                Some(previous.control),
                ConnectionEnd::Replaced(Some(connection_id)),
            );
        }
        // The claim occupies the endpoint even before any source is ready.
        self.announce_ownership_change();
        self.reconcile_peer_source_changes(
            BTreeSet::from([endpoint]),
            pulsebeam_runtime::time::Instant::now(),
        );
        // Retain the fence with bounded in-flight work, even if the replacement
        // is removed before an older materialization acknowledges installation.
        for work in &mut self.materializations {
            if work.pending.endpoint() == Some(endpoint) && work.pending.claim < claim {
                work.superseded = true;
            }
        }
        Ok(())
    }

    fn announce_ownership_change(&mut self) {
        for peer in &mut self.provisioned_peers {
            peer.ownership_changed();
        }
    }

    fn record_admitted_authorization(&mut self, connection_id: ConnectionId) {
        let Some((participant_id, meta)) = self.core.registry.get_connection(connection_id) else {
            pulsebeam_runtime::fatal!("admitted connection missing from registry");
        };
        let lease = &meta.authorization;
        let deadline = lease.deadline();
        let project = lease.authority.project_id;
        let jti = lease.authority.token_id;
        self.authorization_expiries.insert(AuthorizationExpiryWork {
            deadline,
            participant_id,
            connection_id,
        });
        log::credential_event(true, project, jti, connection_id);
    }

    fn candidate_is_newer(&self, endpoint: EndpointKey, claim: ownership::ClaimRank) -> bool {
        let now = pulsebeam_runtime::time::Instant::now();
        let remote_allows_admission = match self.receipt_trust.as_ref() {
            // A newer connection ID or a successor receipt is not proof that a
            // remote publisher has stopped. Do not preempt a live remote claim.
            Some(ownership::receipt::Authority::Provisioned(trust)) => {
                use ownership::receipt::PeerTrust as _;
                self.handoff_permits(endpoint, trust.issuer(), claim.connection())
                    && self
                        .peer_ownership
                        .highest(endpoint, now, |_| true)
                        .is_none()
                    && self.check_provisioned_claim_views(trust, now, Some(claim.connection()))
            }
            _ => self
                .peer_ownership
                .highest(endpoint, now, |rank| {
                    !self.peer_lineage_retired(endpoint, rank)
                })
                .is_none_or(|remote| claim > remote),
        };
        !self.peer_lineage_retired(endpoint, claim)
            && remote_allows_admission
            && self
                .core
                .registry
                .get_endpoint(endpoint)
                .and_then(|current| current.claim)
                .is_none_or(|current| claim > current)
    }

    fn local_handoff_target(&self, endpoint: EndpointKey) -> Option<ConnectionId> {
        use ownership::receipt::PeerTrust as _;
        let ownership::receipt::Authority::Provisioned(trust) = self.receipt_trust.as_ref()? else {
            return None;
        };
        self.publisher_handoffs
            .local_target(endpoint, trust.issuer())
    }

    fn reserved_handoff_connection(&self, endpoint: EndpointKey) -> Option<ConnectionId> {
        use ownership::receipt::PeerTrust as _;
        let ownership::receipt::Authority::Provisioned(trust) = self.receipt_trust.as_ref()? else {
            return None;
        };
        self.publisher_handoffs
            .reserved_connection(endpoint, trust.issuer())
    }

    fn handoff_permits(
        &self,
        endpoint: EndpointKey,
        issuer: ownership::receipt::Issuer,
        connection: ConnectionId,
    ) -> bool {
        self.publisher_handoffs
            .permits(endpoint, issuer, connection)
    }

    fn provisioned_claim_views_ready(
        &self,
        trust: &ownership::receipt::epoch::Trust,
        now: pulsebeam_runtime::time::Instant,
    ) -> bool {
        self.check_provisioned_claim_views(trust, now, None)
    }

    fn check_provisioned_claim_views(
        &self,
        trust: &ownership::receipt::epoch::Trust,
        now: pulsebeam_runtime::time::Instant,
        candidate: Option<ConnectionId>,
    ) -> bool {
        trust.claim_views_ready(now, |node, incarnation, revision| {
            let fresh = self
                .peer_ownership
                .has_fresh_view(node, incarnation, revision, now);
            if let Some(candidate) = candidate {
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "peer_view", %candidate, peer = %node, incarnation = incarnation.get(),
                    revision = revision.get(), fresh);
            }
            fresh
        })
    }

    fn remove_incarnation(&mut self, participant: ParticipantId, connection_id: ConnectionId) {
        let Some(meta) = self
            .core
            .registry
            .get_incarnation(participant, connection_id)
            .cloned()
        else {
            return;
        };
        self.terminate_incarnation(participant, meta, None, ConnectionEnd::Closed);
    }

    fn terminate_incarnation(
        &mut self,
        participant: ParticipantId,
        meta: crate::control::registry::ParticipantMeta,
        displaced: Option<EndpointControl>,
        end: ConnectionEnd,
    ) {
        self.ownership.withdraw_incarnation(
            ownership::Incarnation {
                participant,
                connection: meta.connection_id,
                transport: meta.transport,
            },
            meta.endpoint().zip(meta.claim),
        );
        let native = self.retire_native_connection(meta.connection_id);
        self.authorization_expiries
            .remove(&AuthorizationExpiryWork {
                deadline: meta.authorization.deadline(),
                participant_id: participant,
                connection_id: meta.connection_id,
            });
        let (sources, outcomes) = self.lifecycle.remove_connection(
            meta.endpoint(),
            meta.connection_id,
            &self.core.registry,
        );
        // A replacement already owns the registry slot. Lifecycle removal
        // identifies the predecessor's exact withdrawals without a fresh lookup.
        for source in sources {
            self.notify_scoped_source_changed(&source);
        }
        for outcome in outcomes {
            self.stage_lifecycle(
                outcome,
                displaced.as_ref().map(|route| (meta.connection_id, route)),
            );
        }
        let remove_current = displaced.is_none();
        if remove_current {
            let _ = self
                .core
                .remove_incarnation(&participant, meta.connection_id);
        }
        if remove_current && let Some(endpoint) = meta.endpoint() {
            self.announce_ownership_change();
            self.reconcile_peer_source_changes(
                BTreeSet::from([endpoint]),
                pulsebeam_runtime::time::Instant::now(),
            );
        }
        log::connection_ended(meta.scope.project, meta.connection_id, end);
        if let (Some(native), Some(reason)) = (native, end.native_close())
            && self.begin_native_retirement(participant, meta.clone(), native.handler, reason)
        {
            return;
        }
        self.retire_participant_transport(participant, &meta, DeleteWaiters::new());
    }

    fn retire_participant_transport(
        &mut self,
        participant: ParticipantId,
        meta: &crate::control::registry::ParticipantMeta,
        cutoffs: DeleteWaiters,
    ) {
        self.retire_transport(
            ownership::Incarnation {
                participant,
                connection: meta.connection_id,
                transport: meta.transport,
            },
            cutoffs,
        );
    }

    fn expire_authorizations(
        &mut self,
        runtime_now: pulsebeam_runtime::time::Instant,
        wall_now: SystemTime,
    ) {
        while self
            .authorization_expiries
            .first()
            .is_some_and(|work| work.deadline <= runtime_now)
        {
            let Some(work) = self.authorization_expiries.pop_first() else {
                break;
            };
            let Some(meta) = self
                .core
                .registry
                .get_incarnation(work.participant_id, work.connection_id)
                .cloned()
            else {
                continue;
            };
            let lease = &meta.authorization;
            if lease.is_expired_at(wall_now) {
                self.terminate_incarnation(
                    work.participant_id,
                    meta,
                    None,
                    ConnectionEnd::AuthorizationExpired,
                );
            } else if let Ok(lease) = lease.refresh_at(wall_now, runtime_now) {
                let deadline = lease.deadline();
                self.core.registry.update_authorization(
                    &work.participant_id,
                    work.connection_id,
                    lease,
                );
                self.authorization_expiries
                    .insert(AuthorizationExpiryWork { deadline, ..work });
            }
        }
    }
}

fn describe_controller_metrics() {
    crate::control::native::handoff::describe_metrics();
    metrics::describe_histogram!(
        "control_tick_us",
        metrics::Unit::Microseconds,
        "how long one synchronous controller tick took"
    );
    metrics::describe_counter!(
        "control_tick_budget_hit",
        "controller ticks that exhausted a bounded work phase"
    );
    metrics::describe_histogram!(
        "control_materialization_wait_us",
        metrics::Unit::Microseconds,
        "how long required socket materialization admission and acknowledgement took"
    );
}

async fn drain_cutoffs(acks: &mut Vec<oneshot::Receiver<()>>) -> bool {
    let mut success = true;
    while let Some(ack) = acks.last_mut() {
        success &= ack.await.is_ok();
        acks.pop();
    }
    success
}

async fn complete_native_delete(
    mut acks: Vec<oneshot::Receiver<()>>,
    reply: NativeDeleteReply,
    completed: pulsebeam_runtime::sync::mpsc::Sender<NativeDeletionCompletion>,
    bytes: usize,
) {
    let success =
        pulsebeam_runtime::time::timeout(NATIVE_DELETE_TIMEOUT, drain_cutoffs(&mut acks)).await;
    match reply {
        NativeDeleteReply::Http(reply) => {
            let _ = reply.send(match success {
                Ok(true) => Ok(()),
                _ => Err(ControllerError::ServiceUnavailable),
            });
        }
        NativeDeleteReply::Publication {
            participant,
            connection_id,
            reference,
        } => {
            let _ = completed
                .send(NativeDeletionCompletion {
                    bytes: 0,
                    ownership: None,
                    publication: Some(PublicationCutoff {
                        participant,
                        connection_id,
                        reference,
                        success: matches!(success, Ok(true)),
                    }),
                })
                .await;
        }
    }
    // A timed-out caller does not free the credit for fences still retained in socket lanes.
    drain_cutoffs(&mut acks).await;
    let _ = completed
        .send(NativeDeletionCompletion {
            bytes,
            publication: None,
            ownership: None,
        })
        .await;
}

pub type ControllerSender = mailbox::Sender<ControllerCommand>;

#[cfg(test)]
mod replacement_tests {
    use super::*;
    use crate::{control::registry::CommitCandidateError, entity::RoomId};

    mod catalog_tests;
    mod permissions;

    impl ControllerActor {
        #[allow(
            clippy::too_many_arguments,
            reason = "test setup supplies the same complete incarnation as the production commit fence"
        )]
        fn commit_reserved_candidate(
            &mut self,
            participant_id: ParticipantId,
            room_id: RoomId,
            transport: crate::SocketBinding,
            connection_id: ConnectionId,
            authorization: AuthorizationLease,
            profile: SignalingProtocol,
            wall_now: SystemTime,
        ) -> Result<(), ControllerError> {
            let room = ProjectRoomKey {
                project: authorization.authority.project_id,
                room: room_id,
            };
            self.commit_candidate(
                participant_id,
                room,
                (transport, EndpointControl::pair().0),
                ownership::ClaimRank::root(connection_id),
                authorization,
                profile,
                wall_now,
            )
        }
    }

    fn actor() -> ControllerActor {
        actor_with_sockets(1)
    }

    impl ControllerActor {
        #[cfg(not(feature = "sim"))]
        pub(crate) fn fixture_remote_subscriptions(
            registrar: crate::cluster::fabric::provision::Registrar,
            boot: &crate::cluster::MemberBoot,
            track: &crate::track::Track,
            receiver: &crate::participant::Connection,
            reports: VecDeque<EndpointEvent>,
        ) -> (impl FnMut(u64) + use<>, crate::socket::endpoint::Inbox) {
            use ownership::observations::{EndpointFact, PublicationFact};
            use std::num::NonZeroU64;
            let mut owner = actor();
            owner.lifecycle = TrackLifecycle::with_publishers(Some(registrar));
            let registry = &mut owner.core.registry;
            let meta = track.meta();
            let endpoint = EndpointKey {
                room: meta.room,
                participant: meta.origin,
            };
            let connection = receiver.connection_id;
            registry
                .commit_candidate(
                    receiver.participant_id,
                    meta.room,
                    crate::SocketBinding::new(SocketId::new(0), 2),
                    connection,
                    SignalingProtocol::State,
                )
                .unwrap();
            let inbox = registry.capture(connection);
            let now = Instant::now();
            let session = owner
                .peer_ownership
                .open(
                    boot.node_id(),
                    NonZeroU64::new(boot.generation()).unwrap(),
                    None,
                )
                .unwrap();
            let fact = EndpointFact {
                claim: ownership::ClaimRank::root(meta.connection_id),
                publications: Box::new([PublicationFact::from_track(track).unwrap()]),
            };
            owner
                .peer_ownership
                .snapshot(
                    session,
                    NonZeroU64::MIN,
                    Box::new([(endpoint, fact)]),
                    now,
                    now + Duration::from_secs(30),
                )
                .unwrap();
            owner.reconcile_peer_sources(endpoint, now);
            assert!(
                owner
                    .lifecycle
                    .source_for_connection(meta.room, connection, meta.id, &owner.core.registry)
                    .is_some()
            );
            for event in reports {
                if let EndpointEvent::OwnedSubscriptionSet { request } = event {
                    let outcome = owner
                        .lifecycle
                        .set_owned_subscription(connection, request, &owner.core.registry)
                        .unwrap();
                    owner.publish_track_lifecycle(outcome);
                }
            }
            let room = meta.room;
            (
                move |reference| {
                    let outcome = owner
                        .lifecycle
                        .unsubscribe_owned(room, connection, reference, &owner.core.registry)
                        .unwrap();
                    owner.publish_track_lifecycle(outcome);
                },
                inbox,
            )
        }
    }

    pub(super) struct OriginFixture {
        _actor: crate::fabric::PublicationActor,
        _publisher: crate::fabric::Publisher,
        _driver: crate::fabric::Driver,
    }

    pub(super) fn regional_origin_publisher(
        now: pulsebeam_runtime::time::Instant,
        wall: SystemTime,
        expiry: u64,
    ) -> (
        ControllerActor,
        ProjectRoomKey,
        crate::fabric::PublisherAnchor,
        OriginFixture,
    ) {
        use crate::{entity::TrackKind, fabric::Emission, fabric::RtpSourceEncoding};

        let (mut actor, _receivers) = actor_with_receivers(1);
        let room = RoomId::new("stage").unwrap();
        let scope = ProjectRoomKey::fixture(room);
        let participant = ParticipantId::new("publisher").unwrap();
        let connection = connection_id(1);
        let socket = SocketId::new(0);
        let transport = actor.core.reserve_transport(socket);
        actor
            .commit_reserved_candidate(
                participant,
                room,
                transport,
                connection,
                authorization_lease(expiry, wall, now, "stage", room, participant),
                SignalingProtocol::State,
                wall,
            )
            .unwrap();
        let meta = crate::track::TrackMeta {
            room: scope,
            id: crate::entity::fixture_publication(connection, TrackKind::Audio, "feed"),
            origin: participant,
            connection_id: connection,
            track_id: Some(crate::entity::TrackId::new("feed").unwrap()),
        };
        let publication = meta.id;
        actor.handle_endpoint_event((
            connection,
            EndpointEvent::TrackPublished(crate::control::native::fixture::audio_track(
                meta.clone(),
            )),
        ));
        let (_control, publication_actor, _driver) = crate::fabric::Control::fixture(publication);
        let origin = publication_actor
            .publisher(
                Emission::new(pulsebeam_core::fabric::Profile::Opus, &[]).unwrap(),
                None,
            )
            .unwrap();
        assert!(
            actor
                .lifecycle
                .set_local_rtp_source_ready(
                    &meta,
                    RtpSourceEncoding {
                        primary: 73_u32.into(),
                        rid: None,
                        payload_type: 111_u8.into(),
                    },
                    origin.source(),
                    &actor.core.registry,
                )
                .is_some()
        );
        let publisher = actor
            .lifecycle
            .network_publisher(scope, publication, &actor.core.registry)
            .unwrap()
            .anchor;
        let owner = OriginFixture {
            _actor: publication_actor,
            _publisher: origin,
            _driver,
        };
        (actor, scope, publisher, owner)
    }

    fn actor_with_sockets(socket_count: usize) -> ControllerActor {
        actor_with_receivers(socket_count).0
    }

    fn actor_with_receivers(
        socket_count: usize,
    ) -> (ControllerActor, Vec<mailbox::Receiver<SocketCommand>>) {
        let (native_ready_tx, native_ready_rx) =
            mailbox::bounded(const { std::num::NonZeroUsize::new(16_384).unwrap() });
        let (deletion_tx, deletion_rx) = pulsebeam_runtime::sync::mpsc::channel(API_COMMAND_BUDGET);
        let mut contexts = Vec::new();
        let mut receivers = Vec::new();
        for _ in 0..socket_count {
            let (command_tx, command_rx) =
                mailbox::bounded(const { core::num::NonZeroUsize::new(4).unwrap() });
            receivers.push(command_rx);
            contexts.push(command_tx);
        }
        (
            ControllerActor {
                links: None,
                core: ControllerCore::with_sockets(socket_count),
                placement: placement::Placement::default(),
                execution: None,
                migration: None,
                negotiator: Negotiator::new(Vec::new()),
                cluster_id: 0,
                node_id: 0,
                egress_ready: false,
                lifecycle: TrackLifecycle::new(),
                command_backlog: CommandBacklog::new(contexts),
                authorization_expiries: BTreeSet::new(),
                deletion_tx,
                deletion_rx,
                deletion_bytes: 0,
                ownership: ownership::Authority::default(),
                peer_ownership: peer_ownership::new_observations(),
                peer_selections: peer_ownership::Selections::default(),
                provisioned_peers: Vec::new(),
                admitted_boots: None,
                regional_mesh: None,
                regional_routing: None,
                ownership_entropy: pulsebeam_runtime::rand::seeded_rng(19),
                receipt_trust: None,
                publisher_handoffs: publisher_handoffs::PublisherHandoffs::default(),
                standby_outbox: standby_egress::Outbox::default(),
                delivery_budget: creation::DeliveryBudget::new(),
                materializations: VecDeque::new(),
                native_connections: std::collections::HashMap::new(),
                retiring_native: std::collections::HashMap::new(),
                source_lookup_index: native_service::SourceLookupIndex::default(),
                catalog: catalog::CatalogRuntime::default(),
                native_ready_tx,
                native_ready_rx,
                native_deadlines: BTreeSet::new(),
            },
            receivers,
        )
    }

    const RECEIVER: u64 = pulsebeam_proto::state::datagram::WEB_RESOURCE_KEY_BIT + 1;

    fn receiver_resources() -> DatagramResources {
        use pulsebeam_proto::native_lite::{Direction, ExtensionForm, ResourceCarrier, RtpProfile};
        let (parameters, _) = crate::control::native::fixture::audio_receiver_parameters();
        let profile = RtpProfile::from_applied_media(
            1,
            Direction::EdgeToClient,
            ResourceCarrier::Web,
            ExtensionForm::OneByte,
            &parameters,
        )
        .unwrap();
        DatagramResources::web(&crate::control::native::fixture::web_bootstrap(vec![
            profile,
        ]))
        .unwrap()
    }

    fn receiver_request(track: &crate::track::Track) -> pulsebeam_proto::state::ResourceRequest {
        use pulsebeam_proto::state as wire;
        let room = track.meta().room.room.as_str();
        let (parameters, settings) = crate::control::native::fixture::audio_receiver_parameters();
        wire::ResourceRequest {
            generation: 1,
            intent: Some(wire::ControlIntent {
                resource: RECEIVER,
                revision: 1,
                action: Some(wire::control_intent::Action::Subscription(
                    wire::ControlSubscription {
                        profile_id: 1,
                        room: room.into(),
                        publication_id: track.id().as_str(),
                        settings: Some(settings),
                        ..Default::default()
                    },
                )),
            }),
            attachment: Some(wire::resource_request::Attachment::Web(
                wire::WebRtpInstance::try_from(&parameters).unwrap(),
            )),
        }
    }

    fn request_receiver(
        actor: &mut ControllerActor,
        endpoint: &crate::control::native::handoff::EndpointHandoff,
        request: &pulsebeam_proto::state::ResourceRequest,
    ) {
        use pulsebeam_proto::state::datagram;
        assert!(endpoint.input_datagram(
            &datagram::encode_resource_request(request, datagram::MAX_CONTROL_BYTES).unwrap()
        ));
        actor.service_native_connections();
    }

    fn receiver_result(
        endpoint: &mut crate::control::native::handoff::EndpointHandoff,
    ) -> pulsebeam_proto::state::ControlResult {
        use pulsebeam_proto::state::datagram;
        let bytes = endpoint.output_datagram().unwrap();
        let message =
            datagram::decode_resource_observation(&bytes, datagram::MAX_CONTROL_BYTES).unwrap();
        let result = message.result.unwrap();
        assert_eq!(
            (message.generation, result.resource, result.revision),
            (1, RECEIVER, 1)
        );
        result
    }

    fn confirm_receiver(
        actor: &mut ControllerActor,
        endpoint: &mut crate::control::native::handoff::EndpointHandoff,
        track: &crate::track::Track,
    ) {
        use crate::control::native::{
            ExecutionAction, ExecutionCompletion, PreparedResource, ReceiverPreparation,
            ResourceExecution, handoff,
        };
        use crate::participant::policy::{ReceiverExecution, ResourceObservation};
        use pulsebeam_proto::state::control_result::Outcome;
        let ExecutionAction::Prepare {
            work,
            resource: PreparedResource::Receiver(ReceiverPreparation::Ready(plan)),
        } = endpoint.command().unwrap().into_action()
        else {
            panic!("authoritative receiver preparation")
        };
        assert_eq!(plan.source.id(), track.id());
        assert_eq!(plan.source.meta().origin, track.meta().origin);
        assert_eq!(plan.source.meta().room, track.meta().room);
        assert_eq!(plan.source.meta().track_id, track.meta().track_id);
        let execution = ReceiverExecution {
            source: track.id(),
            enabled: true,
            ready: false,
        };
        assert!(
            endpoint.fact(handoff::Fact::Completion(ExecutionCompletion {
                work,
                result: Ok(ResourceExecution::Receiver(execution)),
                released: false,
                unix_now: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
            }))
        );
        actor.service_native_connections();
        let waiting = receiver_result(endpoint);
        let Some(Outcome::Waiting(binding)) = &waiting.outcome else {
            panic!("waiting receiver")
        };
        assert_eq!(binding.binding_id, RECEIVER);
        assert_eq!(
            binding.track,
            crate::control::native::track_descriptor(track)
        );
        request_receiver(actor, endpoint, &receiver_request(track));
        assert_eq!(receiver_result(endpoint), waiting);
        let mut version = waiting.version;
        for ready in [true, false, true] {
            let fact = || {
                handoff::Fact::Resource(ResourceObservation::Receiver {
                    binding: RECEIVER,
                    execution: ReceiverExecution { ready, ..execution },
                })
            };
            assert!(endpoint.fact(fact()));
            assert!(endpoint.fact(fact()));
            actor.service_native_connections();
            let changed = receiver_result(endpoint);
            assert!(changed.version > version);
            version = changed.version;
            assert_eq!(
                changed.outcome,
                Some(if ready {
                    Outcome::Live(binding.clone())
                } else {
                    Outcome::Waiting(binding.clone())
                })
            );
            assert!(endpoint.output_datagram().is_none());
            request_receiver(actor, endpoint, &receiver_request(track));
            assert_eq!(receiver_result(endpoint), changed);
            assert!(endpoint.command().is_none());
        }
    }

    fn finish_receiver_revocation(
        actor: &mut ControllerActor,
        endpoint: &mut crate::control::native::handoff::EndpointHandoff,
        revision: u64,
    ) {
        use crate::control::native::{ExecutionAction, handoff};
        use pulsebeam_proto::state::{FailureCode, control_result::Outcome};
        let ExecutionAction::Retire(scope) = endpoint.command().unwrap().into_action() else {
            panic!("Subscribe loss must retire the receiver")
        };
        assert_eq!((scope.binding, scope.authorization), (RECEIVER, revision));
        assert!(endpoint.output_datagram().is_none());
        assert!(endpoint.fact(handoff::Fact::Resource(
            crate::participant::policy::ResourceObservation::Released { binding: RECEIVER }
        )));
        actor.service_native_connections();
        assert_eq!(
            receiver_result(endpoint).outcome.unwrap(),
            Outcome::Gone(crate::control::native::failure(
                FailureCode::PermissionDenied
            ))
        );
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn native_exact_reception_and_discovery_scopes_use_authoritative_source_facts() {
        use crate::control::native::handoff;
        use crate::entity::{ParticipantId, TrackKind};

        let source_room = RoomId::new("source-authority").unwrap();
        let elsewhere = RoomId::new("subscriber-room").unwrap();
        for (source_published, room) in [
            (true, Some(source_room)),
            (true, Some(elsewhere)),
            (false, Some(source_room)),
            (false, Some(elsewhere)),
            (false, None),
        ] {
            let (mut actor, _receivers) = actor_with_receivers(2);
            let publisher = ParticipantId::new("server-publisher").unwrap();
            let subscriber = ParticipantId::new("subscriber").unwrap();
            for (participant, connection, socket, participant_room) in [
                (publisher, connection_id(1), 0, Some(source_room)),
                (subscriber, connection_id(3), 1, room),
            ] {
                let address = actor
                    .core
                    .reserve_transport(SocketId::try_from(socket).unwrap());
                if let Some(joined) = participant_room {
                    actor
                        .core
                        .registry
                        .commit_candidate(
                            participant,
                            ProjectRoomKey::fixture(joined),
                            address,
                            connection,
                            SignalingProtocol::State,
                        )
                        .unwrap();
                } else {
                    let project = ProjectRoomKey::fixture(source_room).project;
                    actor
                        .core
                        .registry
                        .commit_unjoined(
                            project,
                            participant,
                            (address, crate::socket::endpoint::Control::pair().0),
                            connection,
                            SignalingProtocol::State,
                            AuthorizationLease::fixture(
                                crate::entity::ConnectionScope {
                                    project,
                                    room: None,
                                },
                                participant,
                            ),
                        )
                        .unwrap();
                }
            }
            let track = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
                room: crate::entity::ProjectRoomKey::fixture(source_room),
                id: crate::entity::fixture_publication_at(
                    connection_id(1),
                    TrackKind::Audio,
                    "private-topic",
                    std::num::NonZeroU64::new(1).unwrap(),
                ),
                origin: publisher,
                connection_id: connection_id(1),
                track_id: Some(crate::entity::TrackId::new("private-topic").unwrap()),
            });
            let publisher_lease = authorization_lease(
                u64::MAX,
                UNIX_EPOCH,
                pulsebeam_runtime::time::Instant::now(),
                "source-authority",
                source_room,
                publisher,
            );
            actor
                .core
                .registry
                .update_authorization(&publisher, connection_id(1), publisher_lease);
            if source_published {
                actor.handle_endpoint_event((
                    connection_id(1),
                    EndpointEvent::TrackPublished(track.clone()),
                ));
            }
            let (controller, mut endpoint) = handoff::pair(
                connection_id(3),
                actor.native_ready_tx.clone(),
                crate::entity::fixture_authorization_expiry(),
            );
            let mut native = StateProtocolHandler::new(
                subscriber,
                room,
                Some(crate::control::rtp::capabilities()),
                controller,
                receiver_resources(),
            );
            native
                .model
                .authorization(
                    i64::MAX,
                    1,
                    crate::control::native::ResourcePermissions::Grants {
                        joined_room: room,
                        grants: full_grants("source-authority"),
                    },
                )
                .unwrap();
            actor.native_connections.insert(
                connection_id(3),
                NativeService {
                    handler: native,
                    deadline: None,
                },
            );
            let request = receiver_request(&track);
            request_receiver(&mut actor, &endpoint, &request);
            if source_published {
                confirm_receiver(&mut actor, &mut endpoint, &track);
                use pulsebeam_proto::state::{datagram, resource_refusal::Reason};
                let mut collision = request.clone();
                collision.attachment = None;
                request_receiver(&mut actor, &endpoint, &collision);
                let refusal = datagram::decode_resource_refusal(
                    &endpoint.output_datagram().unwrap(),
                    datagram::MAX_CONTROL_BYTES,
                )
                .unwrap();
                assert_eq!(
                    (refusal.resource, refusal.revision, refusal.reason()),
                    (RECEIVER, 1, Reason::Changed)
                );
                assert!(endpoint.command().is_none());
                let native = &mut actor
                    .native_connections
                    .get_mut(&connection_id(3))
                    .unwrap()
                    .handler;
                native
                    .model
                    .authorization(
                        i64::MAX,
                        2,
                        crate::control::native::ResourcePermissions::Denied,
                    )
                    .unwrap();
                assert!(native.handoff.schedule());
                request_receiver(&mut actor, &endpoint, &request);
                finish_receiver_revocation(&mut actor, &mut endpoint, 2);
                if room == Some(source_room) {
                    let discovery_scope = |discover| {
                        use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, TrackKind};
                        let mut grants = vec![
                            Grant::new(
                                vec!["source-authority".into()],
                                vec![Action::Join],
                                None,
                                None,
                                None,
                            )
                            .unwrap(),
                        ];
                        if discover {
                            grants.push(
                                Grant::new(
                                    vec!["source-authority".into()],
                                    vec![Action::Discover],
                                    None,
                                    Some(TrackKind::Audio),
                                    Some("private-topic".into()),
                                )
                                .unwrap(),
                            );
                        }
                        crate::control::native::ResourcePermissions::Grants {
                            joined_room: Some(RoomId::new("source-authority").unwrap()),
                            grants: GrantSet::new(grants).unwrap(),
                        }
                    };
                    assert!(
                        actor
                            .native_connections
                            .get_mut(&connection_id(3))
                            .unwrap()
                            .handler
                            .model
                            .authorization(i64::MAX, 3, discovery_scope(true))
                            .unwrap()
                    );
                    assert!(
                        actor.native_connections[&connection_id(3)]
                            .handler
                            .handoff
                            .schedule()
                    );
                    actor.service_native_connections();
                    assert!(
                        endpoint.output_datagram().is_none(),
                        "discovery is pull-only"
                    );
                    assert!(endpoint.command().is_none());
                }
            } else {
                assert!(endpoint.command().is_none());
                actor.handle_endpoint_event((
                    connection_id(1),
                    EndpointEvent::TrackPublished(track.clone()),
                ));
                actor.service_native_connections();
                confirm_receiver(&mut actor, &mut endpoint, &track);
            }
            assert!(endpoint.output_datagram().is_none());
        }
    }

    #[test]
    fn native_handler_rearms_bounded_source_lookups_until_drained() {
        use crate::control::native::handoff;
        use pulsebeam_proto::state::{self as wire, datagram};

        let connection = connection_id(37);
        let (ready_tx, mut ready_rx) = mailbox::bounded(std::num::NonZeroUsize::new(4).unwrap());
        let (handoff, mut endpoint) = handoff::pair(
            connection,
            ready_tx,
            crate::entity::fixture_authorization_expiry(),
        );
        let participant = crate::entity::fixture_participant_id();
        let room = RoomId::new("handler-room").unwrap();
        let mut handler = StateProtocolHandler::new(
            participant,
            Some(room),
            None,
            handoff,
            crate::control::native::fixture::web_resources(),
        );
        handler
            .model
            .authorization(
                10_000,
                1,
                crate::control::native::ResourcePermissions::RoomBound,
            )
            .unwrap();

        let lookup = |request| wire::ControlSourceLookupRequest {
            request,
            grant_revision: 1,
            source: Some(wire::LogicalSourceAddress {
                room: "handler-room".into(),
                participant_id: "publisher".into(),
                kind: wire::TrackKind::Data.into(),
                track_id: "label".into(),
            }),
        };
        for id in 1..=3 {
            assert!(
                endpoint.input_datagram(
                    &datagram::encode_source_lookup_request(
                        &lookup(id),
                        datagram::MAX_CONTROL_BYTES
                    )
                    .unwrap()
                )
            );
        }
        for id in 1..=3 {
            assert_eq!(ready_rx.try_recv().unwrap(), connection);
            assert!(ready_rx.try_recv().is_err());
            let mut calls = 0;
            handler
                .service(
                    1,
                    |_, _| None,
                    |address| {
                        calls += 1;
                        assert_eq!(Some(address), lookup(id).source.as_ref());
                        std::task::Poll::Ready(None)
                    },
                    |_, _, _, _| None,
                )
                .unwrap();
            assert_eq!(calls, 1);
            let response = endpoint.output_datagram().unwrap();
            let result =
                datagram::decode_source_lookup_result(&response, datagram::MAX_CONTROL_BYTES)
                    .unwrap();
            assert_eq!(result.request, id);
            assert_eq!(
                result.outcome,
                Some(wire::control_source_lookup_result::Outcome::Absent(true))
            );
        }
        assert!(!handler.model.preparation_pending(1));
        assert!(endpoint.command().is_none());
        assert!(ready_rx.try_recv().is_err());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn ready_work_does_not_mask_controller_maintenance_or_shutdown() {
        let mut actor = actor();
        let (_commands, mut commands) = mailbox::bounded(std::num::NonZeroUsize::MIN);
        let (_events, mut events) = mailbox::bounded(std::num::NonZeroUsize::MIN);
        let shutdown = CancellationToken::new();
        let mut interval = pulsebeam_runtime::time::interval(MAINTENANCE_INTERVAL);
        interval.tick().await;
        actor.native_ready_tx.try_send(connection_id(1)).unwrap();
        assert_eq!(
            actor
                .wait_for_turn(&mut commands, &mut events, &shutdown, &mut interval)
                .await,
            Some(ControllerTurn::Work)
        );
        pulsebeam_runtime::time::advance(MAINTENANCE_INTERVAL).await;
        assert_eq!(
            actor
                .wait_for_turn(&mut commands, &mut events, &shutdown, &mut interval)
                .await,
            Some(ControllerTurn::Maintenance)
        );
        actor.wake_lookup_cohort((1..=u8::MAX).map(connection_id));
        assert!(actor.has_ready_egress());
        shutdown.cancel();
        assert_eq!(
            actor
                .wait_for_turn(&mut commands, &mut events, &shutdown, &mut interval)
                .await,
            None
        );
    }

    #[test]
    fn native_readiness_overflow_retires_without_a_queued_wake_or_stale_deadline() {
        let mut actor = actor();
        let (sender, receiver) = mailbox::bounded(std::num::NonZeroUsize::MIN);
        actor.native_ready_tx = sender;
        actor.native_ready_rx = receiver;
        actor.native_ready_tx.try_send(connection_id(99)).unwrap();
        let participant = crate::entity::fixture_participant_id();
        let connection = connection_id(1);
        let room = RoomId::new("native-overflow").unwrap();
        let socket = SocketId::new(0);
        let transport = actor.core.reserve_transport(socket);
        actor
            .commit_reserved_candidate(
                participant,
                room,
                transport,
                connection,
                AuthorizationLease::fixture(ProjectRoomKey::fixture(room).into(), participant),
                SignalingProtocol::State,
                SystemTime::now(),
            )
            .unwrap();
        let mut endpoint = native_endpoint(&mut actor, connection, participant, room);
        let service = actor.native_connections.get_mut(&connection).unwrap();
        assert!(service.handler.model.deadline().is_none());
        let previous = pulsebeam_runtime::time::Instant::now() + Duration::from_secs(60);
        service.deadline = Some(previous);
        actor.native_deadlines.insert((previous, connection));

        let mut authorization = (*actor
            .core
            .registry
            .get_participant(&participant)
            .unwrap()
            .authorization
            .authority)
            .clone();
        authorization.token_id = "00000000-0000-4000-8000-000000000002".parse().unwrap();
        let result = actor.replace_authorization(
            ReplaceAuthorization {
                authorization,
                connection_id: connection,
                expected_revision: 1,
            },
            SystemTime::now(),
            pulsebeam_runtime::time::Instant::now(),
        );
        assert!(
            matches!(result, Err(ControllerError::GrantGone)),
            "{result:?}"
        );
        assert!(endpoint.failed());
        assert!(endpoint.grant_update().is_none());
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant)
                .unwrap()
                .authorization
                .revision(),
            1
        );
        actor.wake_lookup_cohort((1..=u8::MAX).map(connection_id));
        assert!(actor.has_ready_egress());
        assert_eq!(actor.native_deadlines.len(), 1);
        assert!(!actor.native_deadlines.contains(&(previous, connection)));
        actor.service_native_connections();
        assert!(!actor.native_connections.contains_key(&connection));
        assert!(actor.core.registry.get_participant(&participant).is_none());
        assert!(actor.native_deadlines.is_empty());
        assert!(!actor.has_ready_egress());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn replacement_and_join_loss_preserve_terminal_output_until_bounded_teardown() {
        use pulsebeam_proto::state::{ControlOwnershipRequest, datagram};
        for (blocked, revoke_join) in [(true, false), (false, false), (true, true), (false, true)] {
            let mut actor = actor();
            let participant = crate::entity::fixture_participant_id();
            let room = RoomId::new("terminal-replacement").unwrap();
            let wall = SystemTime::now();
            let now = pulsebeam_runtime::time::Instant::now();
            let lease = authorization_lease(
                i64::MAX as u64,
                wall,
                now,
                "terminal-replacement",
                room,
                participant,
            );
            let socket = SocketId::new(0);
            let old = connection_id(1);
            let winner = connection_id(2);
            let transport = actor.core.reserve_transport(socket);
            actor
                .commit_reserved_candidate(
                    participant,
                    room,
                    transport,
                    old,
                    lease.clone(),
                    SignalingProtocol::State,
                    wall,
                )
                .unwrap();
            let (handoff, mut endpoint) = super::super::native::handoff::pair(
                old,
                actor.native_ready_tx.clone(),
                crate::entity::fixture_authorization_expiry(),
            );
            let mut native = StateProtocolHandler::new(
                participant,
                Some(room),
                None,
                handoff,
                crate::control::native::fixture::web_resources(),
            );
            native
                .model
                .authorization(
                    lease.native_expiry().unwrap(),
                    lease.revision(),
                    lease.permissions().clone(),
                )
                .unwrap();
            actor.native_connections.insert(
                old,
                NativeService {
                    handler: native,
                    deadline: None,
                },
            );
            assert!(
                endpoint.input_datagram(
                    &datagram::encode_ownership_request(
                        &ControlOwnershipRequest { request: 1 },
                        datagram::MAX_CONTROL_BYTES
                    )
                    .unwrap()
                )
            );
            actor.service_native_connections();
            if !blocked {
                let initial = endpoint.output_datagram().unwrap();
                let result =
                    datagram::decode_ownership_result(&initial, datagram::MAX_CONTROL_BYTES)
                        .unwrap();
                assert_eq!((result.request, result.closed), (1, None));
            }
            let source = permissions::source(
                room,
                participant,
                old,
                crate::entity::TrackKind::Data,
                "cleanup",
            );
            let outcome = actor
                .lifecycle
                .publish(source, &actor.core.registry)
                .unwrap();
            actor.publish_track_lifecycle(outcome);
            assert_eq!(
                actor
                    .lifecycle
                    .sources_in_room(ProjectRoomKey::fixture(room))
                    .count(),
                1
            );
            let renew = |actor: &mut ControllerActor, grants, expected_revision| {
                actor.replace_authorization(
                    ReplaceAuthorization {
                        authorization: VerifiedAuthorization {
                            grants,
                            ..(*lease.authority).clone()
                        },
                        connection_id: old,
                        expected_revision,
                    },
                    wall,
                    now,
                )
            };
            let reason = if revoke_join {
                let joined = full_grants(room.as_str());
                let revision = renew(&mut actor, joined.clone(), lease.revision()).unwrap();
                let current = &actor
                    .core
                    .registry
                    .get_incarnation(participant, old)
                    .unwrap()
                    .authorization;
                assert_eq!(current.authority.grants, joined);
                assert_eq!(current.revision(), revision);
                assert!(matches!(
                    renew(&mut actor, full_grants("*"), lease.revision()),
                    Err(ControllerError::AuthorizationPrecondition { revision: actual }) if actual == revision
                ));
                assert!(actor.native_connections.contains_key(&old));
                assert_eq!(actor.authorization_expiries.len(), 1);
                assert!(matches!(
                    renew(&mut actor, Default::default(), revision),
                    Err(ControllerError::AuthorizationRejected)
                ));
                assert!(actor.core.registry.get_participant(&participant).is_none());
                assert!(matches!(
                    renew(&mut actor, full_grants("*"), lease.revision()),
                    Err(ControllerError::GrantGone)
                ));
                assert!(actor.core.registry.get_participant(&participant).is_none());
                assert!(endpoint.grant_update().is_none());
                CloseReason::AuthorizationRevoked
            } else {
                let replacement = actor.core.reserve_transport(socket);
                actor
                    .commit_reserved_candidate(
                        participant,
                        room,
                        replacement,
                        winner,
                        lease.clone(),
                        SignalingProtocol::State,
                        wall,
                    )
                    .unwrap();
                CloseReason::ParticipantReplaced
            };
            assert!(
                actor
                    .authorization_expiries
                    .iter()
                    .map(|work| work.connection_id)
                    .eq((!revoke_join).then_some(winner))
            );
            assert_eq!(
                actor
                    .lifecycle
                    .sources_in_room(ProjectRoomKey::fixture(room))
                    .count(),
                0
            );
            assert!(!actor.native_connections.contains_key(&old));
            assert!(actor.retiring_native.contains_key(&old));
            assert_eq!(
                actor.core.registry.connections().count(),
                usize::from(!revoke_join)
            );
            let cleanup_context = actor.native_resource_lease(old).unwrap();
            assert_eq!(cleanup_context.authority.room_id, Some(room));
            assert_eq!(cleanup_context.authority.participant_id, participant);
            assert!(
                !endpoint.failed(),
                "keep the old endpoint alive while handing off terminal output"
            );

            assert!(endpoint.execution_stopped());
            if blocked {
                assert!(
                    endpoint.output_datagram().is_none(),
                    "an unsubmitted ownership reply cannot survive cutoff"
                );
                actor.service_native_connections();
            }
            let terminal = endpoint
                .output_datagram()
                .expect("terminal ownership result");
            let result =
                datagram::decode_ownership_result(&terminal, datagram::MAX_CONTROL_BYTES).unwrap();
            assert_eq!((result.request, result.closed), (0, Some(reason as i32)));
            assert!(endpoint.output_datagram().is_none());
            actor.service_native_connections();
            assert!(
                !endpoint.failed(),
                "RTC admission must not abort buffered network output"
            );
            assert!(actor.retiring_native.contains_key(&old));
            pulsebeam_runtime::time::advance(Duration::from_millis(100)).await;
            actor.service_native_connections();
            assert!(actor.retiring_native.is_empty());
            assert!(actor.native_resource_lease(old).is_none());
            assert!(actor.native_deadlines.is_empty());
            assert!(endpoint.failed());
            if revoke_join {
                assert!(actor.core.registry.get_participant(&participant).is_none());
            } else {
                assert_eq!(
                    actor
                        .core
                        .registry
                        .get_participant(&participant)
                        .unwrap()
                        .connection_id,
                    winner
                );
                assert!(matches!(
                    renew(&mut actor, full_grants("*"), lease.revision()),
                    Err(ControllerError::GrantGone)
                ));
                actor.remove_incarnation(participant, old);
                assert_eq!(
                    actor
                        .core
                        .registry
                        .get_participant(&participant)
                        .unwrap()
                        .connection_id,
                    winner
                );
            }
            assert!(
                actor
                    .authorization_expiries
                    .iter()
                    .map(|work| work.connection_id)
                    .eq((!revoke_join).then_some(winner))
            );
        }
    }

    #[test]
    fn command_egress_services_ready_destinations_without_reordering_a_blocked_one() {
        let (mut actor, mut receivers) = actor_with_receivers(2);
        let blocked = SocketId::new(0);
        let ready = SocketId::new(1);
        let command = |epoch| SocketCommand::AuthenticateTransport {
            flow: crate::socket::demux::UdpFlow {
                source: "127.0.0.1:5000".parse().unwrap(),
                destination: "127.0.0.1:6000".parse().unwrap(),
            },
            address: crate::SocketBinding::new(ready, epoch),
        };
        for reference in 1..=4 {
            actor
                .command_backlog
                .push_back((blocked, command(reference)));
        }
        assert!(actor.flush_command_backlog());
        for (socket, reference) in [(blocked, 5), (ready, 7), (blocked, 6), (ready, 8)] {
            actor
                .command_backlog
                .push_back((socket, command(reference)));
        }
        assert!(actor.flush_command_backlog());
        for expected in [7, 8] {
            assert!(
                matches!(receivers[1].try_recv(), Ok(SocketCommand::AuthenticateTransport { address, .. }) if address.serial == expected)
            );
        }
        assert!(receivers[1].try_recv().is_err());
        assert_eq!(actor.command_backlog.len(), 2);
        assert!(
            !actor.flush_command_backlog(),
            "a full destination is not runnable progress"
        );
        for expected in 1..=4 {
            assert!(
                matches!(receivers[0].try_recv(), Ok(SocketCommand::AuthenticateTransport { address, .. }) if address.serial == expected)
            );
        }
        assert!(actor.flush_command_backlog());
        for expected in [5, 6] {
            assert!(
                matches!(receivers[0].try_recv(), Ok(SocketCommand::AuthenticateTransport { address, .. }) if address.serial == expected)
            );
        }
        assert!(actor.command_backlog.is_empty());
        assert_eq!(actor.command_backlog.len(), 0);
    }

    #[test]
    fn pending_materialization_does_not_block_other_completion_or_teardown() {
        let (mut actor, _receivers) = actor_with_receivers(2);
        let room_id = RoomId::new("materializations").unwrap();
        let wall = SystemTime::now();
        let unix = wall.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let keys = development_keys(*pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID);
        let principals = ["pending", "installed"].map(|name| {
            let credential = pulsebeam_server::sign_participant_token(
                &pulsebeam_server::insecure_dev_api_key().unwrap(),
                &full_grants(room_id.as_str()),
                name,
                unix + 300,
            )
            .unwrap();
            authenticate_participant_token(&keys, &credential.token, unix).unwrap()
        });
        let participants = principals
            .each_ref()
            .map(|principal| *principal.participant_id());
        let mut acknowledgements = VecDeque::new();
        let mut replies = Vec::new();
        for (index, participant) in participants.into_iter().enumerate() {
            let socket = SocketId::try_from(index).unwrap();
            let transport = actor.core.reserve_transport(socket);
            let (ack, receiver) = oneshot::channel();
            let (reply, response) = oneshot::channel();
            acknowledgements.push_back(ack);
            replies.push(response);
            actor.materializations.push_back(MaterializationWork {
                pending: PendingMaterialization {
                    control: EndpointControl::pair().0,
                    native: None,
                    command: None,
                    ack: None,
                    participant,
                    claim: ownership::ClaimRank::root(connection_id(
                        u8::try_from(index + 1).unwrap(),
                    )),
                    authorization: AuthorizationLease::from_verified(
                        principals[index].clone().authorize_room(room_id).unwrap(),
                        wall,
                        Instant::now(),
                    )
                    .unwrap(),
                    profile: SignalingProtocol::Whip,
                    transport,
                    scope: ProjectRoomKey::fixture(room_id).into(),
                    answer: StagedAnswer::Whip("answer".to_owned()),
                    whep_bindings: Default::default(),
                    owned: None,
                },
                reply: MaterializationReply::Create(reply),
                ack: receiver,
                ready: Poll::Pending,
                awaiting_predecessor_cutoff: false,
                superseded: false,
                cutoffs: DeleteWaiters::new(),
                started: pulsebeam_runtime::time::Instant::now(),
            });
        }
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            ControllerActor::poll_materializations(&mut actor.materializations, &mut cx)
                .is_pending()
        );
        let installed = actor.materializations.back().unwrap().pending.incarnation();
        acknowledgements
            .pop_back()
            .unwrap()
            .send(installed)
            .unwrap();
        assert!(
            ControllerActor::poll_materializations(&mut actor.materializations, &mut cx).is_ready()
        );
        let (command_tx, mut commands) =
            mailbox::bounded(const { core::num::NonZeroUsize::new(4).unwrap() });
        let (_event_tx, mut events) =
            mailbox::bounded(const { core::num::NonZeroUsize::new(4).unwrap() });
        actor.tick(&mut commands, &mut events, ControllerTurn::Work);
        assert_eq!(replies[1].try_recv().unwrap().unwrap().answer, "answer");
        assert!(matches!(
            replies[0].try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(actor.materializations.len(), 1);
        assert!(
            actor
                .core
                .registry
                .get_participant(&participants[0])
                .is_none()
        );
        assert!(
            actor
                .core
                .registry
                .get_participant(&participants[1])
                .is_some()
        );
        for profile in [SignalingProtocol::Whep, SignalingProtocol::Whip] {
            command_tx
                .try_send(ControllerCommand::DeleteSdpResource(DeleteSdpResource {
                    principal: principals[1].clone(),
                    connection_id: installed.connection,
                    profile,
                }))
                .unwrap();
            actor.tick(&mut commands, &mut events, ControllerTurn::Work);
            assert_eq!(
                actor
                    .core
                    .registry
                    .get_participant(&participants[1])
                    .is_some(),
                profile == SignalingProtocol::Whep,
            );
        }
        drop(acknowledgements);
        actor.tick(&mut commands, &mut events, ControllerTurn::Work);
        assert!(matches!(
            replies[0].try_recv().unwrap(),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert!(actor.materializations.is_empty());
    }

    #[cfg(feature = "sim")]
    #[test]
    fn authentication_pins_only_live_connections_and_updates_each_socket_once() {
        use pulsebeam_runtime::net::{UdpMode, bind_udp_socket, install_steering_flow};

        let host = pulsebeam_runtime::testing::test_host_ip("198.51.100.1");
        pulsebeam_runtime::testing::run_local(host, async move {
            let bind =
                |port, index| bind_udp_socket((host, port).into(), UdpMode::Scalar, None, index);
            let mut sockets = [
                bind(3478, 0).await.unwrap().activate().unwrap(),
                bind(3478, 1).await.unwrap().activate().unwrap(),
            ];
            let mut sender = bind(40000, 0).await.unwrap().activate().unwrap();
            let source = sender.local_addr();
            let destination = sockets[0].local_addr();
            let flow = crate::socket::demux::UdpFlow {
                source,
                destination,
            };
            let mut expect_delivery = async |index: u16| {
                let sent = sender.try_send_one(destination, b"media", None, false);
                assert_eq!(sent.accepted, 1);
                let selected = &mut sockets[usize::from(index)];
                pulsebeam_runtime::time::timeout(Duration::from_secs(1), selected.readable())
                    .await
                    .unwrap()
                    .unwrap();
                let batch = selected.try_recv_batch().unwrap();
                assert_eq!(batch.iter().next().unwrap().payload, b"media");
            };

            for (owner, ingress) in [(0, 0), (0, 1), (1, 0)] {
                let mut actor = actor_with_sockets(2);
                let owner_socket = SocketId::new(owner);
                let source_socket = SocketId::new(ingress);
                let address = crate::SocketBinding::new(owner_socket, 51);
                let participant = crate::entity::fixture_participant_id();
                let room = RoomId::new("steering").unwrap();
                actor
                    .core
                    .registry
                    .add_participant(participant, room, address);
                let connection = actor
                    .core
                    .registry
                    .get_participant(&participant)
                    .unwrap()
                    .connection_id;
                let authenticated = || {
                    (
                        connection,
                        EndpointEvent::TransportAuthenticated {
                            flow,
                            source_socket,
                        },
                    )
                };

                // Start with the opposite hint so a missing pin cannot pass by hash luck.
                let other = 1 - owner;
                assert!(install_steering_flow(source, destination, other));
                actor.handle_endpoint_event(authenticated());
                expect_delivery(owner).await;
                for target in std::iter::once(owner_socket)
                    .chain((source_socket != owner_socket).then_some(source_socket))
                {
                    assert!(matches!(
                        actor.command_backlog.pop_front(),
                        Some((socket, SocketCommand::AuthenticateTransport { flow: actual, address: binding }))
                            if socket == target && actual == flow && binding == address
                    ));
                }
                assert!(actor.command_backlog.is_empty());

                let replacement = crate::SocketBinding::new(SocketId::new(other), 52);
                actor
                    .core
                    .registry
                    .add_participant(participant, room, replacement);
                assert!(install_steering_flow(source, destination, other));
                actor.handle_endpoint_event(authenticated());
                assert!(actor.command_backlog.is_empty());
                expect_delivery(other).await;
            }
        });
    }

    fn native_endpoint(
        actor: &mut ControllerActor,
        connection: ConnectionId,
        participant_id: ParticipantId,
        room_id: RoomId,
    ) -> super::super::native::handoff::EndpointHandoff {
        let (handoff, endpoint) = super::super::native::handoff::pair(
            connection,
            actor.native_ready_tx.clone(),
            crate::entity::fixture_authorization_expiry(),
        );
        actor.native_connections.insert(
            connection,
            NativeService {
                handler: StateProtocolHandler::new(
                    participant_id,
                    Some(room_id),
                    None,
                    handoff,
                    crate::control::native::fixture::web_resources(),
                ),
                deadline: None,
            },
        );
        endpoint
    }

    fn connection_id(sequence: u8) -> ConnectionId {
        ConnectionId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, sequence])
    }

    fn development_keys(project: crate::entity::ProjectId) -> KeyRegistry {
        KeyRegistry::new(
            project,
            vec![pulsebeam_core::auth::KeyRegistryEntry {
                key_id: *pulsebeam_core::auth::DEVELOPMENT_API_KEY_ID,
                public_key: *pulsebeam_core::auth::DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )
        .unwrap()
    }

    pub(super) fn full_grants(room_pattern: &str) -> pulsebeam_core::auth::grants::GrantSet {
        serde_json::from_value(serde_json::json!([{"rooms":[room_pattern],"allow":["join","publish","discover","subscribe"]}])).unwrap()
    }

    pub(super) fn authorization_lease(
        expiry: u64,
        wall_now: SystemTime,
        runtime_now: pulsebeam_runtime::time::Instant,
        _room: &str,
        room_id: RoomId,
        participant_id: ParticipantId,
    ) -> AuthorizationLease {
        AuthorizationLease::from_verified(
            VerifiedAuthorization {
                token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                grants: full_grants("*"),
                project_id: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
                room_id: Some(room_id),
                participant_id,
                expiry: AuthorizationExpiry::from_unix_seconds(expiry),
            },
            wall_now,
            runtime_now,
        )
        .unwrap()
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn native_delete_fences_former_owners_without_touching_the_replacement() {
        let (mut actor, mut receivers) = actor_with_receivers(2);
        let mut former_rx = receivers.pop().unwrap();
        let mut current_rx = receivers.pop().unwrap();
        let room_id = RoomId::new("delete").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let now = Instant::now();
        let old_address = actor.core.reserve_transport(SocketId::new(1));
        actor
            .commit_reserved_candidate(
                participant_id,
                room_id,
                old_address,
                connection_id(1),
                authorization_lease(100, UNIX_EPOCH, now, "delete", room_id, participant_id),
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap();
        let _old = native_endpoint(&mut actor, connection_id(1), participant_id, room_id);
        let transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .commit_reserved_candidate(
                participant_id,
                room_id,
                transport,
                connection_id(2),
                authorization_lease(
                    100,
                    UNIX_EPOCH,
                    pulsebeam_runtime::time::Instant::now(),
                    "delete",
                    room_id,
                    participant_id,
                ),
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap();
        assert!(actor.retiring_native.contains_key(&connection_id(1)));
        let _current = native_endpoint(&mut actor, connection_id(2), participant_id, room_id);
        let authorization = VerifiedAuthorization {
            token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            grants: full_grants("*"),
            project_id: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room_id: Some(room_id),
            participant_id,
            expiry: AuthorizationExpiry::from_unix_seconds(100),
        };
        let request = || DeleteNative {
            authorization: authorization.clone(),
            connection_id: connection_id(1),
        };
        assert!(matches!(
            actor.begin_native_delete(request(), UNIX_EPOCH + Duration::from_secs(100)),
            Err(ControllerError::AuthorizationExpired)
        ));
        actor.deletion_bytes = PENDING_NATIVE_DELETE_BYTES;
        assert!(matches!(
            actor.begin_native_delete(request(), UNIX_EPOCH),
            Err(ControllerError::ServiceUnavailable)
        ));
        actor.deletion_bytes = 0;
        let (bytes, acks) = actor.begin_native_delete(request(), UNIX_EPOCH).unwrap();
        assert_eq!(acks.len(), 1);
        assert!(!actor.flush_command_backlog());
        assert!(current_rx.try_recv().is_err());
        assert!(former_rx.try_recv().is_err());
        pulsebeam_runtime::time::advance(Duration::from_millis(100)).await;
        actor.service_native_connections();
        assert!(actor.flush_command_backlog());
        assert!(
            matches!(former_rx.try_recv().unwrap(),SocketCommand::Retire{connection,address} if address==old_address && connection==connection_id(1))
        );
        assert!(
            matches!(current_rx.try_recv(), Ok(SocketCommand::Retire { connection, address })
            if connection == connection_id(1) && address == old_address)
        );
        let SocketCommand::FenceEndpoint { connection, ack } = former_rx.try_recv().unwrap() else {
            panic!("missing endpoint cutoff")
        };
        assert_eq!(connection, connection_id(1));
        assert!(former_rx.try_recv().is_err());
        let (reply, mut response) = oneshot::channel();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            acks,
            NativeDeleteReply::Http(reply),
            actor.deletion_tx.clone(),
            bytes,
        ));
        assert!(current_rx.try_recv().is_err());
        pulsebeam_runtime::task::yield_now().await;
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(
            actor
                .replace_authorization(
                    ReplaceAuthorization {
                        authorization: authorization.clone(),
                        connection_id: connection_id(2),
                        expected_revision: 1,
                    },
                    UNIX_EPOCH,
                    pulsebeam_runtime::time::Instant::now()
                )
                .unwrap(),
            2
        );
        ack.send(()).unwrap();
        assert!(response.await.unwrap().is_ok());
        task.await.unwrap();
        let released = actor.deletion_rx.recv().await.unwrap();
        actor.release_deletion(released);
        assert_eq!(actor.deletion_bytes, 0);
        assert!(actor.current_incarnation(participant_id, connection_id(2)));

        let (_, acks) = actor
            .begin_native_delete(
                DeleteNative {
                    authorization,
                    connection_id: connection_id(2),
                },
                UNIX_EPOCH,
            )
            .unwrap();
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        assert_eq!(acks.len(), 1);
        assert!(actor.flush_command_backlog());
        for rx in [&mut current_rx, &mut former_rx] {
            assert!(
                matches!(rx.try_recv(), Ok(SocketCommand::Retire { connection, address })
                if connection == connection_id(2) && address == transport)
            );
        }
        assert!(former_rx.try_recv().is_err());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn native_delete_waits_for_late_materialization_and_applied_cleanup() {
        let now = pulsebeam_runtime::time::Instant::now();
        let (mut actor, mut sockets) = actor_with_receivers(2);
        actor.core = ControllerCore::with_sockets(2);
        actor.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
            "127.0.0.1:6000".parse().unwrap(),
        )]);
        let mut bindings = Vec::new();
        for index in 0..2 {
            let socket = SocketId::try_from(index).unwrap();
            bindings.push(crate::socket::bindings::Bindings::fixture(socket, 2));
        }
        let apply = |socket: &mut crate::socket::bindings::Bindings,
                     rx: &mut mailbox::Receiver<SocketCommand>| {
            socket.apply_commands(rx, 64, &mut Context::from_waker(std::task::Waker::noop()))
        };
        let config = |participant_id, connection_id, room_id| {
            let mut resources = crate::control::NegotiatedResources::empty_for_test();
            let handoff =
                crate::control::native::fixture::execution_handoff(&mut resources, connection_id);
            let (rtc, offer) =
                crate::control::negotiator::application_only_test_connection_and_offer();
            (
                Box::new(crate::participant::ConnectionConfig {
                    scope: crate::entity::ProjectRoomKey::fixture(room_id).into(),
                    participant_id,

                    connection_id,
                    profile: SignalingProtocol::State,
                    authorization_expiry: crate::entity::fixture_authorization_expiry(),
                    rtc: rtc.into(),
                    resources,
                }),
                handoff,
                offer,
            )
        };
        let participant = ParticipantId::new("alice").unwrap();
        let room = RoomId::new("late-cutoff").unwrap();
        let connection = connection_id(1);
        let expiry = u64::try_from(i64::MAX).unwrap();
        let lease = authorization_lease(expiry, UNIX_EPOCH, now, "late-cutoff", room, participant);
        let authorization = lease.authority.as_ref().clone();
        let principal = ownership::PrincipalKey::from_verified(&authorization);
        let original = ownership::AttemptId(uuid::Uuid::from_u128(1));
        let transport = actor.core.reserve_transport(SocketId::new(0));
        let binding =
            ownership::RequestBinding::for_native(b"original offer", "original credential")
                .unwrap();
        let ownership::Admission::Start(prepared) = actor
            .ownership
            .decide(&principal, original, binding, now)
            .unwrap()
        else {
            panic!("expected original attempt");
        };
        let old_ticket = actor.ownership.start(prepared, now).unwrap();
        let incarnation = ownership::Incarnation {
            participant,
            connection,
            transport,
        };
        let mut wrong_scope = authorization.clone();
        wrong_scope.project_id = crate::entity::ProjectId::new();
        assert_eq!(
            actor.ownership.bind(&old_ticket, &wrong_scope, incarnation),
            Err(ownership::Error::InvalidTransition)
        );
        actor
            .ownership
            .bind(&old_ticket, &authorization, incarnation)
            .unwrap();
        assert_eq!(
            actor
                .ownership
                .bind(&old_ticket, &authorization, incarnation),
            Err(ownership::Error::InvalidTransition)
        );
        assert_eq!(
            actor.ownership.commit(&old_ticket, Vec::new(), now),
            Err(ownership::Error::InvalidTransition)
        );
        let (mut old_config, _old_handoff, native_offer) = config(participant, connection, room);
        old_config.scope = ProjectRoomKey {
            project: authorization.project_id,
            room,
        }
        .into();
        let offer = native_offer.clone();
        let (ack, received) = oneshot::channel();
        let (reply, mut old_response) = oneshot::channel();
        let (control, inbox) = EndpointControl::pair();
        actor.start_materialization(RequiredAction::Materialize {
            pending: PendingMaterialization {
                control,
                native: None,
                command: Some(SocketCommand::MaterializeParticipant {
                    transport,
                    inbox,
                    config: old_config,
                    ack,
                }),
                ack: Some(received),
                participant,

                claim: ownership::ClaimRank::root(connection),
                authorization: lease,
                profile: SignalingProtocol::State,
                transport,
                scope: ProjectRoomKey {
                    project: authorization.project_id,
                    room,
                }
                .into(),
                answer: StagedAnswer::Whip("late answer".to_owned()),
                whep_bindings: Default::default(),
                owned: Some(OwnedMaterialization {
                    ticket: old_ticket.clone(),
                    image: creation::Image::fixture(Vec::new()),
                    successor_receipt: None,
                }),
            },
            reply: MaterializationReply::Create(reply),
        });
        let (owner, old_command) = actor.command_backlog.pop_front().unwrap();
        assert_eq!(owner, SocketId::new(0));

        let other = crate::entity::fixture_participant_id();
        let other_room = RoomId::new("unblocked").unwrap();
        let other_transport = actor.core.reserve_transport(SocketId::new(1));
        let (other_config, _other_handoff, _) = config(other, connection_id(10), other_room);
        let (ack, other_ready) = oneshot::channel();
        bindings[1].on_command(SocketCommand::MaterializeParticipant {
            transport: other_transport,
            inbox: EndpointControl::pair().1,
            config: other_config,
            ack,
        });
        assert_eq!(other_ready.await.unwrap().transport, other_transport);
        actor
            .core
            .registry
            .add_participant(other, other_room, other_transport);
        assert_eq!(bindings[1].participant_count(), 1);

        let next_participant = participant;
        let next_lease = authorization_lease(
            expiry,
            UNIX_EPOCH,
            now,
            room.as_str(),
            room,
            next_participant,
        );
        assert_eq!(
            ownership::PrincipalKey::from_verified(&next_lease.authority),
            principal
        );
        let message = |connection_id, offer: &str| OwnedRtcCreate {
            state: ParticipantState {
                connection_id,
                authorization: next_lease.clone(),
            },
            bootstrap: OwnedBootstrap::Web(
                Negotiator::parse_native_web_offer(offer.to_owned()).unwrap(),
            ),
        };
        let one = uuid::Uuid::from_u128(2);
        let two = uuid::Uuid::from_u128(3);
        let wall_now = SystemTime::now();
        let attempt = |key, receipt| OwnershipAttempt {
            key: ownership::AttemptId(key),
            base_path: axum::http::HeaderValue::from_static("/api/v1"),
            successor_receipt: receipt,
            binding: ownership::RequestBinding::for_native(offer.as_bytes(), "next credential")
                .unwrap(),
        };
        actor.set_ownership_mode(OwnershipMode::Unavailable);
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), &offer),
                attempt(one, None),
                wall_now
            ),
            Err(OwnedAdmissionError::Request(
                ControllerError::ServiceUnavailable
            ))
        ));
        actor.set_ownership_mode(OwnershipMode::Standalone);
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), &offer),
                attempt(one, None),
                wall_now
            ),
            Err(OwnedAdmissionError::Request(ControllerError::Superseded))
        ));
        let receipt = ownership::receipt::issue_accepted(
            actor.receipt_trust.as_deref_mut().unwrap(),
            endpoint_for_authorization(&authorization).unwrap(),
            ownership::ClaimRank::root(connection),
            wall_now.duration_since(UNIX_EPOCH).unwrap().as_secs(),
        )
        .unwrap();
        let replacement = |key| attempt(key, Some(receipt.proof.clone()));
        let create = |message, key, reply| {
            let request = replacement(key);
            AdmissionCommand::create_http(
                message,
                key,
                request.base_path,
                request.binding,
                request.successor_receipt,
                reply,
            )
        };
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), &offer),
                OwnershipAttempt {
                    base_path: axum::http::HeaderValue::from_bytes(&vec![
                        b'x';
                        ownership::MAX_RESULT_BYTES
                    ],)
                    .unwrap(),
                    ..replacement(one)
                },
                wall_now,
            ),
            Err(OwnedAdmissionError::Image(creation::Error::TooLarge))
        ));
        assert!(!actor.materializations.front().unwrap().superseded);
        assert!(matches!(
            actor.ownership.decide(&principal, original, binding, now),
            Ok(ownership::Admission::Pending)
        ));
        assert!(
            !actor
                .materializations
                .iter()
                .any(|work| work.pending.connection_id() == connection_id(3))
        );

        let (reply, canceled) = oneshot::channel();
        drop(canceled);
        actor.process_admission(
            create(message(connection_id(3), &offer), one, reply),
            wall_now,
        );
        assert!(!actor.materializations.front().unwrap().superseded);
        assert!(matches!(
            actor.ownership.decide(&principal, original, binding, now),
            Ok(ownership::Admission::Pending)
        ));

        let saturated: Vec<_> = (0..creation::MAX_DELIVERIES)
            .map(|_| actor.delivery_budget.reserve().unwrap())
            .collect();
        let (reply, mut busy) = oneshot::channel();
        let command = create(message(connection_id(3), &offer), one, reply);
        assert_eq!(format!("{command:?}"), "AdmissionCommand([redacted])");
        actor.process_admission(command, wall_now);
        assert_eq!(
            busy.try_recv().unwrap().err().unwrap().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!actor.materializations.front().unwrap().superseded);
        assert!(matches!(
            actor.ownership.decide(&principal, original, binding, now),
            Ok(ownership::Admission::Pending)
        ));
        drop(saturated);
        let (reply, mut unsent_response) = oneshot::channel();
        actor.process_admission(
            create(message(connection_id(3), &offer), one, reply),
            wall_now,
        );
        let unsent_transport = actor.materializations.back().unwrap().pending.transport;
        assert_eq!(unsent_transport.socket, SocketId::new(0));
        assert!(
            actor.command_backlog.is_empty(),
            "old physical work blocks new socket commands"
        );
        assert!(
            actor.materializations.front().unwrap().superseded,
            "claim fences pending work before a client close"
        );
        let (reply, _duplicate) = oneshot::channel();
        assert!(matches!(
            actor.submit_owned_create(
                message(connection_id(99), &offer),
                replacement(one),
                reply,
                wall_now,
            ),
            Err((_, OwnedAdmissionError::PendingHttp))
        ));
        let (reply, mut next_response) = oneshot::channel();
        let next_ticket = actor
            .submit_owned_create(
                message(connection_id(2), &offer),
                replacement(two),
                reply,
                wall_now,
            )
            .unwrap();
        assert_eq!(
            unsent_response.try_recv().unwrap().unwrap_err().status(),
            axum::http::StatusCode::CONFLICT
        );
        let next = &actor.materializations.back().unwrap().pending;
        let next_transport = next.transport;
        assert_eq!(next_transport.socket, SocketId::new(1));
        assert!(!actor.core.reserved(unsent_transport));
        assert!(actor.core.reserved(next_transport));
        let expected_image = next.owned.as_ref().unwrap().image.as_ref().to_vec();
        let (reply, _duplicate) = oneshot::channel();
        assert!(matches!(
            actor.submit_owned_create(
                message(connection_id(99), &offer),
                replacement(two),
                reply,
                wall_now,
            ),
            Err((_, OwnedAdmissionError::PendingHttp))
        ));
        assert!(actor.command_backlog.is_empty());
        assert_eq!(actor.materializations.len(), 2);
        actor.ownership.retire(&old_ticket, now);
        assert!(actor.ownership.has_incarnation(incarnation));
        assert_eq!(
            actor.ownership.commit(&next_ticket, Vec::new(), now),
            Err(ownership::Error::InvalidTransition)
        );

        let (bytes, acks) = actor
            .begin_native_delete(
                DeleteNative {
                    authorization,
                    connection_id: connection,
                },
                UNIX_EPOCH,
            )
            .unwrap();
        assert_eq!(
            acks.len(),
            1,
            "only the delayed incarnation owns the cleanup"
        );
        let (reply, mut response) = oneshot::channel();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            acks,
            NativeDeleteReply::Http(reply),
            actor.deletion_tx.clone(),
            bytes,
        ));
        for (socket, rx) in bindings.iter_mut().zip(&mut sockets) {
            assert_eq!(apply(socket, rx), 0);
        }
        pulsebeam_runtime::task::yield_now().await;
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        actor.advance_materializations();
        assert!(actor.command_backlog.is_empty());

        bindings[0].on_command(old_command);
        assert_eq!(
            bindings[0].participant_count(),
            1,
            "an issued install must complete before cleanup"
        );
        actor.advance_materializations();
        assert!(matches!(
            old_response.try_recv().unwrap(),
            Err(ControllerError::Superseded)
        ));
        assert!(actor.flush_command_backlog());
        assert!(actor.command_backlog.is_empty());
        assert_eq!(apply(&mut bindings[1], &mut sockets[1]), 1);
        assert_eq!(bindings[1].participant_count(), 1);
        pulsebeam_runtime::task::yield_now().await;
        assert!(
            matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "queuing cleanup is not an applied receipt"
        );
        assert_eq!(apply(&mut bindings[0], &mut sockets[0]), 2);
        assert_eq!(bindings[0].participant_count(), 0);
        assert!(response.await.unwrap().is_ok());
        task.await.unwrap();
        let completed = actor.deletion_rx.recv().await.unwrap();
        actor.release_deletion(completed);
        assert_eq!(actor.deletion_bytes, 0);
        assert_eq!(actor.materializations.len(), 1);
        assert!(actor.ownership.has_incarnation(incarnation));
        actor.advance_materializations();
        assert!(
            actor.command_backlog.is_empty(),
            "native close alone does not release authority"
        );

        actor.ownership.start_retirement(&old_ticket);
        actor
            .ownership
            .finish_retirement(&old_ticket, incarnation, false, now);
        actor
            .ownership
            .finish_retirement(&old_ticket, incarnation, true, now);
        actor.ownership.retire(&old_ticket, now);
        assert!(actor.ownership.has_incarnation(incarnation));
        actor.ownership.queue_retirement(incarnation);
        actor.deletion_bytes = PENDING_NATIVE_DELETE_BYTES;
        actor.advance_incarnation_cutoffs();
        assert_eq!(
            actor.ownership.next_retirement(),
            Some((old_ticket.clone(), incarnation))
        );
        actor.deletion_bytes = 0;
        actor.advance_incarnation_cutoffs();
        assert!(actor.deletion_bytes > 0);
        assert!(actor.ownership.next_retirement().is_none());
        assert!(actor.flush_command_backlog());
        assert_eq!(apply(&mut bindings[1], &mut sockets[1]), 0);
        pulsebeam_runtime::task::yield_now().await;
        assert!(matches!(
            actor.deletion_rx.try_recv(),
            Err(pulsebeam_runtime::sync::mpsc::error::TryRecvError::Empty)
        ));
        actor.advance_materializations();
        assert!(
            actor.command_backlog.is_empty(),
            "an unrelated socket cannot issue replacement"
        );
        assert_eq!(bindings[1].participant_count(), 1);
        assert!(matches!(
            next_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(apply(&mut bindings[0], &mut sockets[0]), 2);
        let completed = actor.deletion_rx.recv().await.unwrap();
        let (ticket, predecessor, generation) = completed.ownership.as_ref().unwrap().binding();
        assert_eq!(ticket, &old_ticket);
        assert_eq!(predecessor, incarnation);
        assert!(generation > 0);
        actor.release_deletion(completed);
        assert!(!actor.ownership.has_incarnation(incarnation));
        assert!(
            actor.deletion_rx.try_recv().is_err(),
            "no second batch completion"
        );
        assert_eq!(actor.deletion_bytes, 0);
        actor
            .ownership
            .finish_retirement(&old_ticket, incarnation, true, now);
        actor.advance_materializations();
        let (destination, next_command) = actor.command_backlog.pop_front().unwrap();
        assert_eq!(destination, next_transport.socket);
        assert_eq!(bindings[0].participant_count(), 0);
        assert!(matches!(
            next_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            actor.ownership.result(&next_ticket, now),
            Err(ownership::Error::ReplayUnavailable)
        ));
        assert!(!actor.current_incarnation(next_participant, connection_id(2)));
        let held: Vec<_> = (1..creation::MAX_DELIVERIES)
            .map(|_| actor.delivery_budget.reserve().unwrap())
            .collect();
        assert!(actor.delivery_budget.reserve().is_none());
        drop(next_response);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            ControllerActor::poll_materializations(&mut actor.materializations, &mut cx)
                .is_pending()
        );
        assert!(actor.delivery_budget.reserve().is_some());
        drop(held);
        bindings[destination.index()].on_command(next_command);
        assert_eq!(bindings[0].participant_count(), 0);
        assert_eq!(bindings[1].participant_count(), 2);
        actor.advance_materializations();
        let delivered = actor.ownership.result(&next_ticket, now).unwrap();
        assert_eq!(
            delivered.as_ref(),
            expected_image,
            "cancellation only releases the delivery, not the admitted result"
        );
        assert!(actor.materializations.is_empty());
        assert!(actor.current_incarnation(next_participant, connection_id(2)));
        assert!(!actor.current_incarnation(participant, connection));
        let (reply, mut replayed) = oneshot::channel();
        let recovered = actor
            .submit_owned_create(
                message(connection_id(100), &offer),
                replacement(two),
                reply,
                UNIX_EPOCH,
            )
            .unwrap();
        assert_eq!(recovered, next_ticket);
        assert_eq!(
            replayed.try_recv().unwrap().unwrap().as_ref(),
            delivered.as_ref(),
            "cached replay replies in the same actor turn without new physical work"
        );
        let (reply, _expired) = oneshot::channel();
        assert!(matches!(
            actor.submit_owned_create(
                message(connection_id(101), &offer),
                replacement(two),
                reply,
                UNIX_EPOCH.checked_add(Duration::from_secs(expiry)).unwrap(),
            ),
            Err((
                _,
                OwnedAdmissionError::Request(ControllerError::AuthorizationExpired)
            ))
        ));
        assert!(actor.materializations.is_empty());
        assert!(actor.command_backlog.is_empty());
        assert_eq!(
            actor.ownership.result(&next_ticket, now).unwrap().as_ref(),
            delivered.as_ref()
        );
        assert_eq!(bindings[0].participant_count(), 0);
        assert_eq!(bindings[1].participant_count(), 2);

        {
            use axum::{
                body::{Body, to_bytes},
                http::{Request, StatusCode},
            };
            use tower::ServiceExt;

            async fn mutate(
                app: axum::Router,
                request: Request<Body>,
                commands: &mut mailbox::Receiver<ControllerCommand>,
                actor: &mut ControllerActor,
            ) -> axum::response::Response {
                let mut response = Box::pin(app.oneshot(request));
                let command = pulsebeam_runtime::select! {
                    command = commands.recv() => command.unwrap(),
                    _ = &mut response => panic!("mutation HTTP response preceded controller processing"),
                };
                assert!(actor.process_command(command).is_none());
                response.await.unwrap()
            }

            let expiry = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 60;
            let key = pulsebeam_server::insecure_dev_api_key().unwrap();
            let claim_token = pulsebeam_server::sign_participant_token(
                &key,
                &full_grants("http-target"),
                "http-native",
                expiry,
            )
            .unwrap()
            .token;
            let (controller, mut commands) =
                mailbox::bounded(const { std::num::NonZeroUsize::new(4).unwrap() });
            let registry = development_keys(*pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID);
            let app = super::super::api::owned_native_router(
                controller,
                super::super::api::ApiConfig {
                    base_path: "/api/v1".to_owned(),
                    default_host: "media.example".to_owned(),
                },
                registry.clone(),
            )
            .layer(tower_http::compression::CompressionLayer::new());
            let request = |path: &str, token: &str, body: Vec<u8>| {
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/{path}"))
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .header("accept-encoding", "zstd")
                    .header("x-forwarded-proto", "https")
                    .body(Body::from(body))
                    .unwrap()
            };
            let body = serde_json::to_vec(&serde_json::json!({
                "profile": pulsebeam_proto::state::PROFILE, "room": "http-target", "offer": native_offer,
            }))
            .unwrap();
            let create = |token: &str| {
                let mut request = request("native/webrtc", token, body.clone());
                request.headers_mut().insert(
                    "idempotency-key",
                    axum::http::HeaderValue::from_static("907f1be8-abbd-42eb-ae95-1083e264ffa3"),
                );
                request
            };
            let mut malformed = create(&claim_token);
            *malformed.body_mut() = Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "profile": pulsebeam_proto::state::PROFILE,
                    "room": "http-target",
                    "offer": "not SDP",
                }))
                .unwrap(),
            );
            let rejected = app.clone().oneshot(malformed).await.unwrap();
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
            assert!(commands.try_recv().is_err());
            assert!(actor.materializations.is_empty());
            assert!(actor.command_backlog.is_empty());

            let mut creating = Box::pin(app.clone().oneshot(create(&claim_token)));
            let command = pulsebeam_runtime::select! {
                command = commands.recv() => command.unwrap(),
                _ = &mut creating => panic!("creation HTTP response preceded controller processing"),
            };
            let ControllerCommand::Admission(command) = command else {
                panic!("expected owned creation")
            };
            actor.process_admission(command, SystemTime::now());
            let pending = &actor.materializations.back().unwrap().pending;
            let http_ticket = pending.owned.as_ref().unwrap().ticket.clone();
            let http_participant = pending.participant;
            let http_connection = pending.connection_id();
            let StagedAnswer::Web {
                answer, resources, ..
            } = &pending.answer
            else {
                panic!("expected a Native Web answer");
            };
            let expected_answer = answer.clone();
            let expected_resources = serde_json::to_value(resources).unwrap();
            assert_eq!(pending.profile, SignalingProtocol::State);
            assert!(
                pending
                    .authorization
                    .matches_scope(pending.scope, http_participant)
            );
            assert!(pending.native.is_some());
            assert!(!actor.native_connections.contains_key(&http_connection));
            let principal =
                pulsebeam_core::auth::authenticate_participant_token(&registry, &claim_token, 0)
                    .unwrap();
            let pending_authority = actor
                .authorize_native_resource(
                    NativeResourceRequest {
                        principal,
                        connection_id: http_connection,
                    },
                    SystemTime::now(),
                )
                .unwrap();
            assert_eq!(pending_authority.participant_id, http_participant);
            assert_eq!(
                pending_authority.room_id.as_ref().unwrap().as_str(),
                "http-target"
            );
            actor.advance_materializations();
            assert!(
                futures_lite::future::poll_once(&mut creating)
                    .await
                    .is_none()
            );
            assert!(!actor.current_incarnation(http_participant, http_connection));
            let mut retrying = Box::pin(app.clone().oneshot(create(&claim_token)));
            let command = pulsebeam_runtime::select! {
                command = commands.recv() => command.unwrap(),
                _ = &mut retrying => panic!("pending retry bypassed controller"),
            };
            assert!(actor.process_command(command).is_none());
            let pending_response = retrying.await.unwrap();
            assert_eq!(pending_response.status(), StatusCode::ACCEPTED);
            assert_eq!(pending_response.headers()["retry-after"], "1");
            assert_eq!(actor.materializations.len(), 1);
            let (destination, command) = actor.command_backlog.pop_front().unwrap();
            bindings[destination.index()].on_command(command);
            actor.advance_materializations();
            let lost_response = creating.await.unwrap();
            assert_eq!(lost_response.status(), StatusCode::CREATED);
            let expected_headers = lost_response.headers().clone();
            let lost_body = lost_response.into_body();
            assert!(actor.current_incarnation(http_participant, http_connection));
            let image = actor
                .ownership
                .result(&http_ticket, pulsebeam_runtime::time::Instant::now())
                .unwrap();
            let expected_body = to_bytes(lost_body, ownership::MAX_RESULT_BYTES)
                .await
                .unwrap();
            creation::check_delivery_lifetime(
                image,
                &format!("/api/v1/native/{http_connection}"),
                &expected_body,
            )
            .await;
            let state: serde_json::Value = serde_json::from_slice(&expected_body).unwrap();
            assert!(state.get("room_external_id").is_none());
            assert_eq!(state["room_id"], "http-target");
            assert!(state.get("participant_external_id").is_none());
            assert_eq!(state["connection_id"], http_connection.to_string());
            assert_eq!(state["participant_id"], http_participant.to_string());
            assert_eq!(state["profile"], pulsebeam_proto::state::PROFILE);
            assert_eq!(
                state["data_delivery"],
                serde_json::json!(["LATEST", "LOSSY", "ORDERED"])
            );
            assert_eq!(
                state["rtp_capabilities"],
                serde_json::to_value(crate::control::rtp::capabilities()).unwrap()
            );
            assert_eq!(state["answer"], expected_answer);
            assert_eq!(state["resources"], expected_resources);
            assert!(
                str0m::change::SdpAnswer::from_sdp_string(state["answer"].as_str().unwrap())
                    .is_ok()
            );
            assert_eq!(expected_headers["content-type"], "application/json");
            assert_eq!(expected_headers["cache-control"], "no-store");
            assert_eq!(
                expected_headers["location"],
                format!("/api/v1/native/{http_connection}")
            );
            let mut rejected_candidate = create(&claim_token);
            rejected_candidate.headers_mut().insert(
                "idempotency-key",
                axum::http::HeaderValue::from_static("e6309d90-49ec-4019-96ca-e01acbdf8fc8"),
            );
            let rejected = mutate(app.clone(), rejected_candidate, &mut commands, &mut actor).await;
            assert_eq!(rejected.status(), StatusCode::CONFLICT);
            assert!(actor.current_incarnation(http_participant, http_connection));
            assert!(actor.command_backlog.is_empty());
            let changed_token = pulsebeam_server::sign_participant_token(
                &key,
                &full_grants("http-target"),
                "http-native",
                expiry + 1,
            )
            .unwrap()
            .token;
            let mut changed_image = create(&claim_token);
            let mut reserialized = body.clone();
            reserialized.push(b' ');
            *changed_image.body_mut() = Body::from(reserialized);
            for (request, status) in [
                (create(&changed_token), StatusCode::CONFLICT),
                (changed_image, StatusCode::CONFLICT),
                (create(&claim_token), StatusCode::CREATED),
                (create(&claim_token), StatusCode::CREATED),
            ] {
                let mut retrying = Box::pin(app.clone().oneshot(request));
                let command = pulsebeam_runtime::select! {
                    command = commands.recv() => command.unwrap(),
                    _ = &mut retrying => panic!("replay HTTP response preceded controller processing"),
                };
                let ControllerCommand::Admission(command) = command else {
                    panic!("expected replay")
                };
                actor.process_admission(command, SystemTime::now());
                assert!(actor.materializations.is_empty());
                assert!(actor.command_backlog.is_empty());
                let replayed = retrying.await.unwrap();
                assert_eq!(replayed.status(), status);
                assert!(actor.current_incarnation(http_participant, http_connection));
                if status != StatusCode::CREATED {
                    continue;
                }
                assert_eq!(replayed.headers(), &expected_headers);
                assert_eq!(
                    to_bytes(replayed.into_body(), ownership::MAX_RESULT_BYTES)
                        .await
                        .unwrap(),
                    expected_body
                );
                assert!(actor.current_incarnation(http_participant, http_connection));
            }

            let mutation = |method: &str, token: &str, connection, tag: Option<&str>| {
                let mut request = Request::builder()
                    .method(method)
                    .uri(format!("/api/v1/native/{connection}"))
                    .header("authorization", format!("Bearer {token}"));
                if let Some(tag) = tag {
                    request = request.header("if-match", tag);
                }
                request.body(Body::empty()).unwrap()
            };
            let other_participant = pulsebeam_server::sign_participant_token(
                &key,
                &full_grants("http-target"),
                "http-other",
                expiry,
            )
            .unwrap()
            .token;
            let credit = actor.deletion_bytes;
            for (method, token, connection, tag, status) in [
                (
                    "PATCH",
                    &other_participant,
                    http_connection,
                    Some("\"auth-1\""),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "DELETE",
                    &other_participant,
                    http_connection,
                    None,
                    StatusCode::FORBIDDEN,
                ),
                (
                    "DELETE",
                    &claim_token,
                    ConnectionId::new(),
                    None,
                    StatusCode::GONE,
                ),
                (
                    "PATCH",
                    &changed_token,
                    http_connection,
                    Some("\"auth-9\""),
                    StatusCode::PRECONDITION_FAILED,
                ),
            ] {
                let response = mutate(
                    app.clone(),
                    mutation(method, token, connection, tag),
                    &mut commands,
                    &mut actor,
                )
                .await;
                assert_eq!(response.status(), status);
                assert!(
                    actor.current_incarnation(http_participant, http_connection),
                    "rejected {method} {tag:?} for {connection} removed the accepted incarnation"
                );
                assert_eq!(actor.deletion_bytes, credit);
                assert!(actor.command_backlog.is_empty());
            }
            let accepted = mutate(
                app.clone(),
                mutation("PATCH", &changed_token, http_connection, Some("\"auth-1\"")),
                &mut commands,
                &mut actor,
            )
            .await;
            assert_eq!(accepted.status(), StatusCode::NO_CONTENT);
            assert_eq!(accepted.headers()["etag"], "\"auth-2\"");
            assert_eq!(
                actor
                    .native_resource_lease(http_connection)
                    .unwrap()
                    .revision(),
                2
            );
            while let Some((destination, command)) = actor.command_backlog.pop_front() {
                bindings[destination.index()].on_command(command);
            }
            let stale = mutate(
                app.clone(),
                mutation("PATCH", &changed_token, http_connection, Some("\"auth-1\"")),
                &mut commands,
                &mut actor,
            )
            .await;
            assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
            assert_eq!(stale.headers()["etag"], "\"auth-2\"");

            let catalog_version = actor.core.registry.catalog_version();
            let mut unjoined = Vec::new();
            for key in [
                "38cfc1cf-b1f3-46d1-abb1-83ae19f89481",
                "6f334334-0cc2-411a-9057-b5034d782ded",
            ] {
                let mut create = request(
                    "native/webrtc",
                    &claim_token,
                    serde_json::to_vec(&serde_json::json!({
                        "profile": pulsebeam_proto::state::PROFILE, "offer": native_offer,
                    }))
                    .unwrap(),
                );
                create
                    .headers_mut()
                    .insert("idempotency-key", axum::http::HeaderValue::from_static(key));
                let mut creating = Box::pin(app.clone().oneshot(create));
                let command = pulsebeam_runtime::select! {
                    command = commands.recv() => command.unwrap(),
                    response = &mut creating => panic!("roomless bootstrap returned {} before controller placement", response.unwrap().status()),
                };
                let ControllerCommand::Admission(command) = command else {
                    panic!("expected admission")
                };
                actor.process_admission(command, SystemTime::now());
                assert_eq!(actor.materializations.len(), 1);
                actor.advance_materializations();
                let (destination, command) = actor.command_backlog.pop_front().unwrap();
                bindings[destination.index()].on_command(command);
                actor.advance_materializations();
                let created = creating.await.unwrap();
                assert_eq!(created.status(), StatusCode::CREATED);
                let body = to_bytes(created.into_body(), ownership::MAX_RESULT_BYTES)
                    .await
                    .unwrap();
                let state: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert!(state.get("room_id").is_none());
                assert_eq!(state["participant_id"], http_participant.to_string());
                let connection = state["connection_id"]
                    .as_str()
                    .unwrap()
                    .parse::<ConnectionId>()
                    .unwrap();
                let (_, meta) = actor.core.registry.get_connection(connection).unwrap();
                assert_eq!(meta.endpoint(), None);
                assert!(actor.native_resource_lease(connection).is_some());
                unjoined.push(connection);
            }
            assert_ne!(unjoined[0], unjoined[1]);
            assert!(
                unjoined
                    .iter()
                    .all(|connection| actor.current_incarnation(http_participant, *connection))
            );
            assert!(actor.current_incarnation(http_participant, http_connection));
            assert_eq!(actor.core.registry.catalog_version(), catalog_version);

            let owner = actor
                .core
                .registry
                .get_connection(http_connection)
                .unwrap()
                .1
                .transport
                .socket
                .index();
            let mut deleting =
                Box::pin(app.oneshot(mutation("DELETE", &claim_token, http_connection, None)));
            let command = pulsebeam_runtime::select! {
                command = commands.recv() => command.unwrap(),
                _ = &mut deleting => panic!("delete HTTP response preceded controller processing"),
            };
            assert!(actor.process_command(command).is_none());
            assert!(!actor.current_incarnation(http_participant, http_connection));
            assert!(
                futures_lite::future::poll_once(&mut deleting)
                    .await
                    .is_none()
            );
            assert!(actor.flush_command_backlog());
            assert_eq!(apply(&mut bindings[1 - owner], &mut sockets[1 - owner]), 1);
            pulsebeam_runtime::task::yield_now().await;
            assert!(
                futures_lite::future::poll_once(&mut deleting)
                    .await
                    .is_none()
            );
            assert_eq!(apply(&mut bindings[owner], &mut sockets[owner]), 2);
            assert_eq!(deleting.await.unwrap().status(), StatusCode::NO_CONTENT);
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
            assert_eq!(actor.deletion_bytes, credit);
        }
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn native_delete_failure_never_acknowledges_cutoff_or_releases_retained_work() {
        let (done, mut completed) = pulsebeam_runtime::sync::mpsc::channel(1);
        let (ack, pending) = oneshot::channel();
        let (reply, response) = oneshot::channel();
        drop(ack);
        complete_native_delete(
            vec![pending],
            NativeDeleteReply::Http(reply),
            done.clone(),
            7,
        )
        .await;
        assert!(matches!(
            response.await.unwrap(),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert_eq!(completed.recv().await.unwrap().bytes, 7);

        let (ack, pending) = oneshot::channel();
        let (reply, response) = oneshot::channel();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            vec![pending],
            NativeDeleteReply::Http(reply),
            done,
            11,
        ));
        pulsebeam_runtime::task::yield_now().await;
        pulsebeam_runtime::time::advance(NATIVE_DELETE_TIMEOUT).await;
        assert!(matches!(
            response.await.unwrap(),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert!(matches!(
            completed.try_recv(),
            Err(pulsebeam_runtime::sync::mpsc::error::TryRecvError::Empty)
        ));
        ack.send(()).unwrap();
        assert_eq!(completed.recv().await.unwrap().bytes, 11);
        task.await.unwrap();
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn owned_cutoff_waits_only_for_exact_endpoint_writers() {
        let mut actor = actor_with_sockets(3);
        let room_id = RoomId::new("owned-cutoff").unwrap();
        let publisher = crate::entity::fixture_participant_id();
        let subscriber = crate::entity::fixture_participant_id();
        let mut endpoints = Vec::new();
        for (participant, socket) in [(publisher, 0), (subscriber, 1)] {
            let connection = if socket == 0 {
                connection_id(1)
            } else {
                connection_id(3)
            };
            let address = actor
                .core
                .reserve_transport(SocketId::try_from(socket).unwrap());
            actor
                .core
                .registry
                .commit_candidate(
                    participant,
                    ProjectRoomKey::fixture(room_id),
                    address,
                    connection,
                    SignalingProtocol::State,
                )
                .unwrap();
            let (handoff, endpoint) = super::super::native::handoff::pair(
                connection,
                actor.native_ready_tx.clone(),
                crate::entity::fixture_authorization_expiry(),
            );
            let handler = StateProtocolHandler::new(
                participant,
                Some(room_id),
                None,
                handoff,
                crate::control::native::fixture::web_resources(),
            );
            actor.native_connections.insert(
                connection,
                NativeService {
                    handler,
                    deadline: None,
                },
            );
            endpoints.push(endpoint);
        }
        let make_track = |reference| {
            crate::track::Track::data_publication(
                crate::track::TrackMeta {
                    room: crate::entity::ProjectRoomKey::fixture(room_id),
                    id: crate::entity::fixture_publication_at(
                        connection_id(1),
                        crate::entity::TrackKind::Data,
                        "topic",
                        std::num::NonZeroU64::new(reference).unwrap(),
                    ),
                    origin: publisher,
                    connection_id: connection_id(1),
                    track_id: Some(crate::entity::TrackId::new("topic").unwrap()),
                },
                pulsebeam_proto::state::DataDelivery::Ordered,
            )
        };
        let mut subscriber_input = actor.core.registry.capture(connection_id(3));
        let first = make_track(1);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::TrackPublished(first.clone()),
        ));
        let mut set = |reference, enabled| {
            actor.handle_endpoint_event((
                connection_id(3),
                EndpointEvent::OwnedSubscriptionSet {
                    request: super::super::topology::OwnedSubscription {
                        source_room: ProjectRoomKey::fixture(room_id),
                        subscriber,
                        reference,
                        track: first.id(),
                        lifetime: actor.lifecycle.lifetime(first.id()),
                        enabled,
                    },
                },
            ));
        };
        set(1, true);
        set(1, false);
        for reference in 1..=65 {
            set(reference, reference <= 64);
        }
        let (previous, draining) = subscriber_input
            .changes()
            .find_map(|change| match change {
                EndpointChange::Fence(WriterFence::Revoke(grant, Some(done))) => {
                    Some((grant, done))
                }
                _ => None,
            })
            .unwrap();
        let control = actor.native_connections.remove(&connection_id(1)).unwrap();
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: first.meta().clone(),
                reference: 1,
            },
        ));
        assert_eq!(actor.deletion_bytes, 0);
        actor.native_connections.insert(connection_id(1), control);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: first.meta().clone(),
                reference: 1,
            },
        ));
        assert!(actor.deletion_bytes > 0);
        let credit = actor.deletion_bytes;
        let mut writers = Vec::new();
        let mut ended = Vec::new();
        for change in subscriber_input.changes() {
            match change {
                EndpointChange::Fence(WriterFence::Revoke(grant, Some(done))) => {
                    assert_eq!(grant.connection(), connection_id(3));
                    assert!(!grant.is_live());
                    writers.push((grant, done));
                }
                EndpointChange::Effect(
                    crate::participant::ParticipantEffect::NativeSourceRemoved {
                        reference, ..
                    },
                    _,
                ) => ended.push(reference),
                _ => panic!("unexpected subscriber change"),
            }
        }
        assert_eq!(ended, (1..=65).collect::<Vec<_>>());
        assert_eq!(writers.len(), 64);
        let mut writers = writers.into_iter();
        let (grant, done) = writers.next().unwrap();
        for (index, (grant, done)) in writers.enumerate() {
            assert_eq!(grant.target().receiver, Some(index as u64 + 2));
            done.send(()).unwrap();
        }
        assert!(!grant.is_live());
        assert!(!previous.same_grant(&grant));
        assert_eq!(previous.target(), grant.target());
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: first.meta().clone(),
                reference: 1,
            },
        ));
        assert_eq!(actor.deletion_bytes, credit);
        assert!(
            subscriber_input
                .changes()
                .all(|change| !matches!(change, EndpointChange::Fence(_)))
        );
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());

        done.send(()).unwrap();
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());
        draining.send(()).unwrap();
        for _ in 0..2 {
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
        }
        actor.service_native_connections();
        for _ in 0..2 {
            assert!(matches!(
                endpoints[0].command().unwrap().into_action(),
                crate::control::native::ExecutionAction::Cutoff {
                    reference: 1,
                    success: true
                }
            ));
        }
        assert_eq!(actor.deletion_bytes, 0);

        let received = make_track(2);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::TrackPublished(received.clone()),
        ));
        actor.handle_endpoint_event((
            connection_id(3),
            EndpointEvent::OwnedSubscriptionSet {
                request: super::super::topology::OwnedSubscription {
                    source_room: ProjectRoomKey::fixture(room_id),
                    subscriber,
                    reference: 2,
                    track: received.id(),
                    lifetime: actor.lifecycle.lifetime(received.id()),
                    enabled: true,
                },
            },
        ));
        actor.handle_endpoint_event((
            connection_id(3),
            EndpointEvent::OwnedSubscriptionRemoved {
                source_room: ProjectRoomKey::fixture(room_id),
                subscriber,
                reference: 2,
            },
        ));
        let done = subscriber_input
            .changes()
            .find_map(|change| match change {
                EndpointChange::Fence(WriterFence::Receiver(2, done)) => Some(done),
                _ => None,
            })
            .unwrap();
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());
        done.send(()).unwrap();
        for _ in 0..2 {
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
        }
        actor.service_native_connections();
        assert!(matches!(
            endpoints[1].command().unwrap().into_action(),
            crate::control::native::ExecutionAction::Cutoff {
                reference: 2,
                success: true
            }
        ));
        assert_eq!(actor.deletion_bytes, 0);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::TrackUnpublished(received.meta().clone()),
        ));

        let displaced = make_track(4);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::TrackPublished(displaced.clone()),
        ));
        actor.handle_endpoint_event((
            connection_id(3),
            EndpointEvent::OwnedSubscriptionSet {
                request: super::super::topology::OwnedSubscription {
                    source_room: ProjectRoomKey::fixture(room_id),
                    subscriber,
                    reference: 4,
                    track: displaced.id(),
                    lifetime: actor.lifecycle.lifetime(displaced.id()),
                    enabled: true,
                },
            },
        ));
        let address = actor.core.reserve_transport(SocketId::new(1));
        actor
            .commit_reserved_candidate(
                subscriber,
                room_id,
                address,
                connection_id(4),
                AuthorizationLease::fixture(ProjectRoomKey::fixture(room_id).into(), subscriber),
                SignalingProtocol::Whip,
                SystemTime::now(),
            )
            .unwrap();
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: displaced.meta().clone(),
                reference: 4,
            },
        ));
        let withdraw = subscriber_input
            .changes()
            .find_map(|change| match change {
                EndpointChange::Fence(WriterFence::Revoke(grant, Some(done)))
                    if grant.publication() == displaced.id() =>
                {
                    Some(done)
                }
                _ => None,
            })
            .unwrap();
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());
        withdraw.send(()).unwrap();
        for _ in 0..2 {
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
        }
        actor.service_native_connections();
        assert!(matches!(
            endpoints[0].command().unwrap().into_action(),
            crate::control::native::ExecutionAction::Cutoff {
                reference: 4,
                success: true
            }
        ));
        assert_eq!(actor.deletion_bytes, 0);

        let rejected = make_track(3);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::TrackPublished(rejected.clone()),
        ));
        actor.deletion_bytes = PENDING_NATIVE_DELETE_BYTES;
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: rejected.meta().clone(),
                reference: 3,
            },
        ));
        assert_eq!(actor.deletion_bytes, PENDING_NATIVE_DELETE_BYTES);
        actor.service_native_connections();
        assert!(matches!(
            endpoints[0].command().unwrap().into_action(),
            crate::control::native::ExecutionAction::Cutoff {
                reference: 3,
                success: false
            }
        ));
        assert!(
            actor
                .lifecycle
                .unpublish(
                    EndpointKey {
                        room: rejected.meta().room,
                        participant: publisher
                    },
                    rejected.id(),
                    &actor.core.registry,
                )
                .is_none()
        );
        actor.deletion_bytes = 0;

        let second = make_track(5);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::TrackPublished(second.clone()),
        ));
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: second.meta().clone(),
                reference: 5,
            },
        ));
        let address = actor.core.reserve_transport(SocketId::new(0));
        actor
            .core
            .registry
            .commit_candidate(
                publisher,
                ProjectRoomKey::fixture(room_id),
                address,
                connection_id(2),
                SignalingProtocol::State,
            )
            .unwrap();
        for change in subscriber_input.changes() {
            if let EndpointChange::Fence(WriterFence::Revoke(_, Some(done))) = change {
                done.send(()).unwrap();
            }
        }
        for _ in 0..2 {
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
        }
        actor.service_native_connections();
        assert!(endpoints[0].command().is_none());
        assert_eq!(actor.deletion_bytes, 0);
        actor.handle_endpoint_event((
            connection_id(1),
            EndpointEvent::OwnedTrackUnpublished {
                meta: second.meta().clone(),
                reference: 5,
            },
        ));
        assert_eq!(actor.deletion_bytes, 0);
        actor.service_native_connections();
        assert!(endpoints[0].command().is_none());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn owned_publication_timeout_reports_failure_but_retains_fence_credit() {
        let (ack, pending) = oneshot::channel();
        let (completed, mut results) = pulsebeam_runtime::sync::mpsc::channel(2);
        let participant = crate::entity::fixture_participant_id();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            vec![pending],
            NativeDeleteReply::Publication {
                participant,
                connection_id: connection_id(1),
                reference: 9,
            },
            completed,
            123,
        ));
        pulsebeam_runtime::task::yield_now().await;
        pulsebeam_runtime::time::advance(NATIVE_DELETE_TIMEOUT).await;
        let failure = results.recv().await.unwrap();
        assert_eq!(failure.bytes, 0);
        assert!(
            matches!(failure.publication, Some(PublicationCutoff { participant: current, reference: 9, success: false, .. }) if current == participant)
        );
        assert!(results.try_recv().is_err());
        ack.send(()).unwrap();
        let released = results.recv().await.unwrap();
        assert_eq!(released.bytes, 123);
        assert!(released.publication.is_none());
        task.await.unwrap();
    }

    #[test]
    fn preparation_crossing_authorization_expiry_cannot_commit() {
        let mut actor = actor();
        let room_id = RoomId::new("expired-prepare").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let transport = actor.core.reserve_transport(SocketId::new(0));
        let lease = authorization_lease(
            10,
            UNIX_EPOCH,
            runtime_now,
            "expiry",
            room_id,
            participant_id,
        );

        let result = actor.commit_reserved_candidate(
            participant_id,
            room_id,
            transport,
            connection_id(1),
            lease,
            SignalingProtocol::State,
            UNIX_EPOCH + Duration::from_secs(10),
        );

        assert!(matches!(result, Err(ControllerError::AuthorizationExpired)));
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        assert!(actor.authorization_expiries.is_empty());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn current_connection_closes_at_authorization_deadline_without_grace() {
        let mut actor = actor();
        let room_id = RoomId::new("expiry").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let transport = actor.core.reserve_transport(SocketId::new(0));
        let lease = authorization_lease(
            10,
            UNIX_EPOCH,
            runtime_now,
            "expiry",
            room_id,
            participant_id,
        );
        actor
            .commit_reserved_candidate(
                participant_id,
                room_id,
                transport,
                connection_id(1),
                lease,
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap();

        pulsebeam_runtime::time::advance(Duration::from_secs(10)).await;
        actor.expire_authorizations(
            pulsebeam_runtime::time::Instant::now(),
            UNIX_EPOCH + Duration::from_secs(10),
        );

        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        assert!(actor.authorization_expiries.is_empty());
    }

    #[test]
    fn correlation_follows_committed_connections_and_changed_credentials() {
        use std::io::{Read, Seek};

        let key = pulsebeam_server::insecure_dev_api_key().unwrap();
        let project = *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID;
        let registry = development_keys(project);
        let now = SystemTime::now();
        let unix_now = now.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let issue = |participant, expiry| {
            pulsebeam_server::sign_participant_token(&key, &full_grants("*"), participant, expiry)
                .unwrap()
        };
        let first = issue("correlation-subject", unix_now + 60);
        let renewed = issue("correlation-subject", unix_now + 120);
        let rejected = issue("not-the-subject", unix_now + 120);
        let authenticate = |token: &str| {
            pulsebeam_core::auth::authenticate_participant_token(&registry, token, unix_now)
                .unwrap()
        };
        let principal = authenticate(&first.token);
        let participant = *principal.participant_id();
        let room = RoomId::new("correlation-room").unwrap();
        let connection = connection_id(1);
        let other_connection = connection_id(2);
        let mut actor = actor();
        let mut trace = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(trace.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for (room, conn) in [
                (room, connection),
                (RoomId::new("other-room").unwrap(), other_connection),
            ] {
                let authorized = principal.clone().authorize_room(room).unwrap();
                let runtime_now = pulsebeam_runtime::time::Instant::now();
                let lease =
                    AuthorizationLease::from_verified(authorized, now, runtime_now).unwrap();
                let socket = SocketId::new(0);
                let transport = actor.core.reserve_transport(socket);
                actor
                    .commit_reserved_candidate(
                        participant,
                        room,
                        transport,
                        conn,
                        lease.clone(),
                        SignalingProtocol::State,
                        now,
                    )
                    .unwrap();
                assert!(
                    actor
                        .commit_reserved_candidate(
                            participant,
                            room,
                            transport,
                            conn,
                            lease,
                            SignalingProtocol::State,
                            now
                        )
                        .is_err()
                );
            }
            let _endpoint = native_endpoint(&mut actor, connection, participant, room);
            let mut finish = |token: &str| {
                let verified = authenticate(token).authorize_room(room).unwrap();
                let _ = actor.replace_authorization(
                    ReplaceAuthorization {
                        authorization: verified,
                        connection_id: connection,
                        expected_revision: 1,
                    },
                    now,
                    pulsebeam_runtime::time::Instant::now(),
                );
            };
            finish(&rejected.token);
            finish(&renewed.token);
            finish(&renewed.token);
            let verified = authenticate(&renewed.token).authorize_room(room).unwrap();
            actor
                .replace_authorization(
                    ReplaceAuthorization {
                        authorization: verified,
                        connection_id: connection,
                        expected_revision: 2,
                    },
                    now,
                    pulsebeam_runtime::time::Instant::now(),
                )
                .unwrap();
        });
        trace.rewind().unwrap();
        let mut output = String::new();
        trace.read_to_string(&mut output).unwrap();
        let events: Vec<_> = output
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|value| {
                matches!(
                    value["fields"]["event"].as_str(),
                    Some("connection_admitted" | "credential_renewed")
                )
            })
            .collect();
        assert_eq!(events.len(), 3);
        for (event, (name, conn, id)) in events.iter().zip([
            ("connection_admitted", connection, first.jti),
            ("connection_admitted", other_connection, first.jti),
            ("credential_renewed", connection, renewed.jti),
        ]) {
            assert!(event["timestamp"].is_string());
            let fields = event["fields"].as_object().unwrap();
            assert_eq!(fields.len(), 5);
            assert_eq!(fields["event"], name);
            assert_eq!(fields["project"], project.as_str());
            assert_eq!(fields["conn"], conn.to_string());
            assert_eq!(fields["jti"], id.to_string());
        }
    }

    #[test]
    fn renewal_rejects_identity_changes_but_removing_join_revokes_participation() {
        let mut actor = actor();
        let room_id = RoomId::new("renewal-room").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let connection = connection_id(1);
        let now = SystemTime::now();
        let unix_now = now.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let old_expiry = unix_now + 60;
        let old_lease = authorization_lease(
            old_expiry,
            now,
            pulsebeam_runtime::time::Instant::now(),
            "renewal-room",
            room_id,
            participant_id,
        );
        let transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .commit_reserved_candidate(
                participant_id,
                room_id,
                transport,
                connection,
                old_lease.clone(),
                SignalingProtocol::State,
                now,
            )
            .unwrap();
        let mut endpoint = native_endpoint(&mut actor, connection, participant_id, room_id);
        let verified = VerifiedAuthorization {
            token_id: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
            grants: full_grants("*"),
            project_id: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room_id: Some(room_id),
            participant_id,
            expiry: AuthorizationExpiry::from_unix_seconds(unix_now + 120),
        };
        let mut wrong_identity = verified.clone();
        wrong_identity.participant_id = crate::entity::ParticipantId::new("mallory").unwrap();
        let replace = |actor: &mut ControllerActor, authorization, expected_revision| {
            actor.replace_authorization(
                ReplaceAuthorization {
                    authorization,
                    connection_id: connection,
                    expected_revision,
                },
                now,
                pulsebeam_runtime::time::Instant::now(),
            )
        };
        let mut wrong_project = verified.clone();
        wrong_project.project_id = pulsebeam_core::identity::ProjectId::new();
        let mut wrong_room_name = verified.clone();
        wrong_room_name.room_id = Some(RoomId::new("other-room").unwrap());
        for invalid in [wrong_identity, wrong_project, wrong_room_name] {
            assert!(replace(&mut actor, invalid, 1).is_err());
        }
        assert!(actor.command_backlog.is_empty());
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .authorization,
            old_lease
        );
        assert_eq!(replace(&mut actor, verified.clone(), 1).unwrap(), 2);
        let accepted = &actor
            .core
            .registry
            .get_incarnation(participant_id, connection)
            .unwrap()
            .authorization;
        assert_eq!(accepted.expiry().unix_seconds(), unix_now + 120);
        assert_eq!(accepted.authority.token_id, verified.token_id);
        assert_eq!(actor.authorization_expiries.len(), 1);
        assert_eq!(endpoint.grant_update(), Some((2, verified.expiry)));
        let mut narrowed = verified.clone();
        narrowed.expiry = AuthorizationExpiry::from_unix_seconds(unix_now + 30);
        let request = || ReplaceAuthorization {
            authorization: narrowed.clone(),
            connection_id: connection,
            expected_revision: 2,
        };
        assert_eq!(
            actor
                .replace_authorization(request(), now, pulsebeam_runtime::time::Instant::now())
                .unwrap(),
            3
        );
        let current = actor
            .core
            .registry
            .get_participant(&participant_id)
            .unwrap()
            .authorization
            .clone();
        assert_eq!(current.revision(), 3);
        assert_eq!(current.expiry(), narrowed.expiry);
        assert_eq!(current.authority.as_ref(), &narrowed);
        let refreshed = current
            .refresh_at(now, pulsebeam_runtime::time::Instant::now())
            .unwrap();
        assert_eq!(refreshed.authority.as_ref(), &narrowed);
        assert_eq!(
            current
                .refresh_at(now, pulsebeam_runtime::time::Instant::now())
                .unwrap()
                .revision(),
            3
        );
        assert_eq!(actor.authorization_expiries.len(), 1);
        assert_eq!(endpoint.grant_update(), Some((3, narrowed.expiry)));
        assert!(matches!(
            actor.replace_authorization(request(), now, pulsebeam_runtime::time::Instant::now()),
            Err(ControllerError::AuthorizationPrecondition { revision: 3 })
        ));
        assert!(matches!(
            replace(&mut actor, verified.clone(), 1),
            Err(ControllerError::AuthorizationPrecondition { revision: 3 })
        ));
        assert!(endpoint.grant_update().is_none());
        let mut unrepresentable = request();
        unrepresentable.expected_revision = 3;
        unrepresentable.authorization.expiry = AuthorizationExpiry::from_unix_seconds(u64::MAX);
        assert!(matches!(
            actor.replace_authorization(
                unrepresentable,
                now,
                pulsebeam_runtime::time::Instant::now()
            ),
            Err(ControllerError::AuthorizationRejected)
        ));
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .authorization,
            current
        );
        assert!(endpoint.grant_update().is_none());
        for invalid in [
            {
                let mut value = request();
                value.authorization.project_id = pulsebeam_core::identity::ProjectId::new();
                value
            },
            {
                let mut value = request();
                value.authorization.room_id = Some(RoomId::new("other-room").unwrap());
                value
            },
        ] {
            assert!(matches!(
                actor.replace_authorization(invalid, now, pulsebeam_runtime::time::Instant::now()),
                Err(ControllerError::AuthorizationRejected)
            ));
        }
        let mut wrong = request();
        wrong.expected_revision = 3;
        wrong.authorization.room_id = Some(RoomId::new("other-room").unwrap());
        assert!(matches!(
            actor.replace_authorization(wrong, now, pulsebeam_runtime::time::Instant::now()),
            Err(ControllerError::AuthorizationRejected)
        ));
        let mut expired = request();
        expired.expected_revision = 3;
        expired.authorization.expiry = AuthorizationExpiry::from_unix_seconds(unix_now);
        assert!(matches!(
            actor.replace_authorization(expired, now, pulsebeam_runtime::time::Instant::now()),
            Err(ControllerError::AuthorizationExpired)
        ));
        let mut exhausted = current.clone();
        exhausted.revision = u64::MAX;
        actor
            .core
            .registry
            .update_authorization(&participant_id, connection, exhausted);
        assert!(matches!(
            replace(&mut actor, narrowed.clone(), u64::MAX),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert!(endpoint.grant_update().is_none());
        actor
            .core
            .registry
            .update_authorization(&participant_id, connection, current.clone());
        let mut stale = request();
        stale.connection_id = connection_id(2);
        assert!(matches!(
            actor.replace_authorization(stale, now, pulsebeam_runtime::time::Instant::now()),
            Err(ControllerError::GrantGone)
        ));
        assert!(endpoint.grant_update().is_none());
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .authorization,
            current
        );

        let mut no_join = verified;
        no_join.grants = full_grants("elsewhere");
        no_join.expiry = AuthorizationExpiry::from_unix_seconds(unix_now + 180);
        assert!(matches!(
            replace(&mut actor, no_join, 3),
            Err(ControllerError::AuthorizationRejected)
        ));
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        assert!(endpoint.grant_update().is_none());
    }

    #[test]
    fn a_receipt_for_an_earlier_incarnation_cannot_replace_its_live_successor() {
        use ownership::{ClaimRank, receipt};

        let mut actor = actor();
        actor.set_ownership_mode(OwnershipMode::Standalone);
        let wall = UNIX_EPOCH + Duration::from_secs(1000);
        let now = pulsebeam_runtime::time::Instant::now();
        let room = RoomId::new("successor").unwrap();
        let participant = ParticipantId::new("alice").unwrap();
        let lease = authorization_lease(2000, wall, now, room.as_str(), room, participant);
        let endpoint = EndpointKey {
            room: ProjectRoomKey {
                project: lease.authority.project_id,
                room,
            },
            participant,
        };
        let predecessor = ClaimRank::root(connection_id(1));
        let trust = actor.receipt_trust.as_deref_mut().unwrap();
        let first = receipt::issue_accepted(trust, endpoint, predecessor, 1000).unwrap();
        let successor = actor
            .successor_rank(&first.proof, Some(endpoint), connection_id(2), wall)
            .unwrap();
        let socket = SocketId::new(0);
        let transport = actor.core.reserve_transport(socket);
        actor
            .commit_candidate(
                participant,
                endpoint.room,
                (transport, EndpointControl::pair().0),
                successor,
                lease,
                SignalingProtocol::State,
                wall,
            )
            .unwrap();

        assert!(matches!(
            actor.successor_rank(&first.proof, Some(endpoint), connection_id(3), wall),
            Err(OwnedAdmissionError::Request(ControllerError::Superseded))
        ));
        let trust = actor.receipt_trust.as_deref_mut().unwrap();
        let second = receipt::issue_accepted(trust, endpoint, successor, 1000).unwrap();
        assert_eq!(
            actor
                .successor_rank(&second.proof, Some(endpoint), connection_id(3), wall)
                .unwrap(),
            successor.successor(connection_id(3)).unwrap()
        );
    }

    #[test]
    fn remote_receipt_needs_a_bound_request_and_fresh_authority() {
        use ownership::{Error, RequestBinding, receipt::tests::offline_issuer_fixture};

        let now = pulsebeam_runtime::time::Instant::now();
        let wall_now = UNIX_EPOCH + Duration::from_secs(1000);
        let room = RoomId::new("offline-issuer").unwrap();
        let participant = ParticipantId::new("alice").unwrap();
        let lease = authorization_lease(2000, wall_now, now, room.as_str(), room, participant);
        let endpoint = EndpointKey {
            room: ProjectRoomKey {
                project: lease.authority.project_id,
                room,
            },
            participant,
        };
        let predecessor = ownership::ClaimRank::root(connection_id(10));
        let candidate = connection_id(1);
        let (receipt, receiving_trust) = offline_issuer_fixture(endpoint, predecessor, 1000, 1030);
        let mut receiver = actor();
        receiver.ownership_entropy = pulsebeam_runtime::rand::seeded_rng(43);
        receiver.receipt_trust = Some(ownership::receipt::Authority::Local(receiving_trust));
        receiver.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
            "127.0.0.1:6000".parse().unwrap(),
        )]);
        let receiver_attempt = ownership::AttemptId(uuid::Uuid::from_u128(1));
        let (_, offer) = crate::control::negotiator::application_only_test_connection_and_offer();
        let message = || OwnedRtcCreate {
            state: ParticipantState {
                connection_id: candidate,
                authorization: lease.clone(),
            },
            bootstrap: OwnedBootstrap::Web(
                Negotiator::parse_native_web_offer(offer.clone()).unwrap(),
            ),
        };
        let attempt = |key, body: &[u8]| OwnershipAttempt {
            key,
            binding: RequestBinding::for_native(body, "credential").unwrap(),
            base_path: axum::http::HeaderValue::from_static("/api/v1"),
            successor_receipt: Some(receipt.proof.clone()),
        };
        let mut invalid = attempt(receiver_attempt, b"request");
        invalid.successor_receipt = Some(Vec::new());
        assert!(matches!(
            receiver.begin_owned_create(message(), invalid, wall_now),
            Err(OwnedAdmissionError::Authority(Error::InvalidReceipt))
        ));
        let OwnedPreparation::Start(_, pending) = receiver
            .begin_owned_create(message(), attempt(receiver_attempt, b"request"), wall_now)
            .unwrap()
        else {
            panic!("the receiving node must reserve a distinct attempt");
        };
        assert_eq!(pending.claim, predecessor.successor(candidate).unwrap());
        assert!(matches!(
            receiver.begin_owned_create(
                message(),
                attempt(receiver_attempt, b"changed request"),
                wall_now
            ),
            Err(OwnedAdmissionError::Authority(Error::ChangedAttempt))
        ));
        assert!(matches!(
            receiver.validate_pending_successor(
                &pending,
                pending.owned.as_ref(),
                wall_now + Duration::from_secs(31)
            ),
            Err(ControllerError::RecoveryUnavailable)
        ));
        assert!(receiver.core.registry.get_endpoint(endpoint).is_none());
        receiver.discard_materialization(*pending, DeleteWaiters::new());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn current_peer_snapshot_retires_only_the_local_loser() {
        use ownership::observations::Error;
        use std::num::{NonZeroU64, NonZeroUsize};

        let wall_now = SystemTime::now();
        let now = pulsebeam_runtime::time::Instant::now();
        let expiry = wall_now.duration_since(UNIX_EPOCH).unwrap().as_secs() + 60;
        let room = RoomId::new("peer-reconciliation").unwrap();
        let participant = crate::entity::fixture_participant_id();
        let admit = |actor: &mut ControllerActor, conn| {
            let lease = authorization_lease(
                expiry,
                wall_now,
                now,
                "peer-reconciliation",
                room,
                participant,
            );
            let socket = SocketId::new(0);
            let address = actor.core.reserve_transport(socket);
            actor
                .commit_reserved_candidate(
                    participant,
                    room,
                    address,
                    conn,
                    lease,
                    SignalingProtocol::State,
                    wall_now,
                )
                .unwrap();
        };
        let (mut left, mut left_sockets) = actor_with_receivers(2);
        let (mut right, mut right_sockets) = actor_with_receivers(1);
        let mut subscriber_commands = left_sockets.pop().unwrap();
        let mut left_commands = left_sockets.pop().unwrap();
        let mut right_commands = right_sockets.pop().unwrap();
        let link = pulsebeam_link::LinkControl::new().unwrap();
        left.links = Some(crate::control::link::Links::new(link, now));
        admit(&mut left, connection_id(1));
        let losing_address = left
            .core
            .registry
            .get_connection(connection_id(1))
            .unwrap()
            .1
            .transport;
        admit(&mut right, connection_id(2));
        let subscriber = ParticipantId::new("receiver").unwrap();
        let subscriber_connection = connection_id(3);
        let subscriber_socket = SocketId::new(1);
        let address = left.core.reserve_transport(subscriber_socket);
        left.commit_reserved_candidate(
            subscriber,
            room,
            address,
            subscriber_connection,
            AuthorizationLease::fixture(ProjectRoomKey::fixture(room).into(), subscriber),
            SignalingProtocol::State,
            wall_now,
        )
        .unwrap();
        let (handoff, _receiver_endpoint) = super::super::native::handoff::pair(
            subscriber_connection,
            left.native_ready_tx.clone(),
            crate::entity::fixture_authorization_expiry(),
        );
        let handler = StateProtocolHandler::new(
            subscriber,
            Some(room),
            None,
            handoff,
            crate::control::native::fixture::web_resources(),
        );
        left.native_connections.insert(
            subscriber_connection,
            NativeService {
                handler,
                deadline: None,
            },
        );
        let mut left_effects = left.core.registry.capture(connection_id(1));
        let mut right_effects = right.core.registry.capture(connection_id(2));
        let mut receiver_effects = left.core.registry.capture(subscriber_connection);
        let shutdown = CancellationToken::new();
        let start = |actor: ControllerActor| {
            let (command_tx, command_rx) = mailbox::bounded(NonZeroUsize::MIN);
            let (event_tx, event_rx) = mailbox::bounded(NonZeroUsize::new(4).unwrap());
            let task =
                pulsebeam_runtime::task::spawn(actor.run(command_rx, event_rx, shutdown.clone()));
            (peer_ownership::Control::new(command_tx), event_tx, task)
        };
        let (left, left_events, left_task) = start(left);
        let (right, right_events, right_task) = start(right);
        let left_view = left.read().await.unwrap();
        let right_view = right.read().await.unwrap();
        let [(same_endpoint, high)] = right_view.as_ref() else {
            panic!("one live right claim");
        };
        assert_eq!(left_view.len(), 2);
        let publisher_index = left_view
            .iter()
            .position(|(key, _)| key == same_endpoint)
            .unwrap();
        let (endpoint, low) = &left_view[publisher_index];
        assert!(low.claim < high.claim);
        let endpoint = *endpoint;
        let receiver = left_view[1 - publisher_index].clone();
        assert_eq!(receiver.0.participant, subscriber);
        assert!(receiver.1.publications.is_empty());
        let publish = |events: &mailbox::Sender<EndpointReport>, connection: ConnectionId| {
            let publication = crate::entity::fixture_publication_at(
                connection,
                crate::entity::TrackKind::Data,
                "feed",
                NonZeroU64::MIN,
            );
            let track = crate::track::Track::data_publication(
                crate::track::TrackMeta {
                    room: endpoint.room,
                    id: publication,
                    origin: participant,
                    connection_id: connection,
                    track_id: Some(crate::entity::TrackId::new("feed").unwrap()),
                },
                pulsebeam_proto::state::DataDelivery::Ordered,
            );
            assert!(
                events
                    .try_send((connection, EndpointEvent::TrackPublished(track)))
                    .is_ok()
            );
            publication
        };
        let low_publication = publish(&left_events, connection_id(1));
        let high_publication = publish(&right_events, connection_id(2));
        let left_node = pulsebeam_core::identity::NodeId::new();
        let right_node = pulsebeam_core::identity::NodeId::new();
        let one = NonZeroU64::MIN;
        let two = NonZeroU64::new(2).unwrap();
        let fresh_until = now + Duration::from_secs(10);
        let from_left = right.open(left_node, one).await.unwrap();
        let from_right = left.open(right_node, one).await.unwrap();
        use crate::participant::ParticipantEffect;
        let lifetime = left_effects.effects().find_map(|(effect,lifetime)| matches!(effect,ParticipantEffect::TrackPublished{publication_id} if publication_id==low_publication).then_some(lifetime)).unwrap();
        assert!(right_effects.effects().any(|(effect,_)|matches!(effect,ParticipantEffect::TrackPublished{publication_id} if publication_id==high_publication)));
        assert!(
            left_events
                .try_send((
                    subscriber_connection,
                    EndpointEvent::OwnedSubscriptionSet {
                        request: super::super::topology::OwnedSubscription {
                            source_room: endpoint.room,
                            subscriber,
                            reference: 1,
                            track: low_publication,
                            lifetime,
                            enabled: true
                        }
                    }
                ))
                .is_ok()
        );

        let left_view = left.read().await.unwrap();
        let right_view = right.read().await.unwrap();
        assert_eq!(left_view.len(), 2);
        assert_eq!(left_view[1 - publisher_index], receiver);
        assert_eq!(right_view.len(), 1);
        for ((published_endpoint, fact), publication) in [
            (&left_view[publisher_index], low_publication),
            (&right_view[0], high_publication),
        ] {
            assert_eq!(*published_endpoint, endpoint);
            assert!(matches!(fact.publications.as_ref(), [descriptor]
                if descriptor.descriptor.publication_id == publication.as_str() && descriptor.descriptor.track_id == "feed"));
        }
        assert_eq!(
            right
                .delta(
                    from_left,
                    one,
                    two,
                    (endpoint, Some(left_view[publisher_index].1.clone())),
                    fresh_until
                )
                .await,
            Err(Error::NeedsSnapshot)
        );
        right
            .snapshot(from_left, two, left_view, fresh_until)
            .await
            .unwrap();
        assert_eq!(right.read().await.unwrap(), right_view);
        left.snapshot(from_right, one, right_view.clone(), fresh_until)
            .await
            .unwrap();
        assert_eq!(
            left.read().await.unwrap().as_ref(),
            std::slice::from_ref(&receiver)
        );
        let mut withdrawn = false;
        for change in receiver_effects.changes() {
            match change {
                EndpointChange::Effect(
                    ParticipantEffect::NativeSourceRemoved {
                        publication_id,
                        reference: 1,
                    },
                    held,
                ) if held == lifetime && publication_id == low_publication => withdrawn = true,
                EndpointChange::Fence(WriterFence::Revoke(grant, _)) => assert!(!grant.is_live()),
                _ => {}
            }
        }
        assert!(
            matches!(subscriber_commands.try_recv(), Ok(SocketCommand::Retire { connection, address })
            if connection == connection_id(1) && address == losing_address)
        );
        assert!(subscriber_commands.try_recv().is_err());
        assert!(withdrawn, "local binding survived defeat");
        let removed_track=left_effects.effects().any(|(effect,_)|matches!(effect,ParticipantEffect::TrackUnpublished{publication_id} if publication_id==low_publication));
        let mut retired_transport = false;
        while let Ok(command) = left_commands.try_recv() {
            retired_transport |= matches!(command,SocketCommand::Retire{connection,..} if connection==connection_id(1));
        }
        assert!(
            removed_track && retired_transport,
            "defeat publishes a cutoff for the local publication and transport"
        );
        assert!(
            !right_effects
                .effects()
                .any(|(effect, _)| matches!(effect, ParticipantEffect::TrackUnpublished { .. }))
        );
        while let Ok(command) = right_commands.try_recv() {
            assert!(!matches!(command, SocketCommand::Retire { .. }));
        }

        left.close(from_right).await.unwrap();
        let reconnected = left.open(right_node, two).await.unwrap();
        assert_eq!(
            left.snapshot(from_right, two, right_view, fresh_until)
                .await,
            Err(Error::Stale)
        );
        left.snapshot(reconnected, one, Box::new([]), fresh_until)
            .await
            .unwrap();
        publish(&left_events, connection_id(1));
        assert_eq!(
            left.read().await.unwrap().as_ref(),
            std::slice::from_ref(&receiver)
        );
        assert!(
            left_commands.try_recv().is_err(),
            "late publication cannot recreate a defeated transport's state"
        );
        shutdown.cancel();
        left_task.await.unwrap();
        right_task.await.unwrap();
    }

    #[test]
    fn old_expiry_work_cannot_close_replacement() {
        let mut actor = actor();
        let room_id = RoomId::new("expiry-fence").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let old_id = connection_id(1);
        let current_id = connection_id(2);
        let old_lease = authorization_lease(
            10,
            UNIX_EPOCH,
            runtime_now,
            "expiry-fence",
            room_id,
            participant_id,
        );
        let old_transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .commit_reserved_candidate(
                participant_id,
                room_id,
                old_transport,
                old_id,
                old_lease,
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap();
        let old_work = *actor.authorization_expiries.first().unwrap();
        let current_lease = authorization_lease(
            20,
            UNIX_EPOCH,
            runtime_now,
            "expiry-fence",
            room_id,
            participant_id,
        );
        let current_transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .commit_reserved_candidate(
                participant_id,
                room_id,
                current_transport,
                current_id,
                current_lease,
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap();

        actor.authorization_expiries.insert(old_work);
        actor.expire_authorizations(
            runtime_now + Duration::from_secs(10),
            UNIX_EPOCH + Duration::from_secs(10),
        );

        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .connection_id,
            current_id
        );
        assert_eq!(actor.authorization_expiries.len(), 1);
    }

    #[test]
    fn distant_expiry_and_replacement_keep_bounded_live_state() {
        let mut actor = actor();
        let room_id = RoomId::new("bounded-expiry").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();

        for sequence in 1..=100 {
            let transport = actor.core.reserve_transport(SocketId::new(0));
            let lease = authorization_lease(
                i64::MAX.unsigned_abs(),
                UNIX_EPOCH,
                runtime_now,
                "bounded-expiry",
                room_id,
                participant_id,
            );
            actor
                .commit_reserved_candidate(
                    participant_id,
                    room_id,
                    transport,
                    connection_id(sequence),
                    lease,
                    SignalingProtocol::State,
                    UNIX_EPOCH,
                )
                .unwrap();
        }

        let current = actor
            .core
            .registry
            .get_participant(&participant_id)
            .unwrap();
        assert_eq!(current.connection_id, connection_id(100));
        let current_lease = current.authorization.clone();
        assert_eq!(current_lease.native_expiry(), Ok(i64::MAX));
        assert_eq!(actor.authorization_expiries.len(), 1);

        for (room, participant) in [
            (RoomId::new("other-room").unwrap(), participant_id),
            (room_id, ParticipantId::new("mallory").unwrap()),
        ] {
            let transport = actor.core.reserve_transport(SocketId::new(0));
            assert!(matches!(
                actor.commit_reserved_candidate(
                    participant,
                    room,
                    transport,
                    connection_id(101),
                    current_lease.clone(),
                    SignalingProtocol::State,
                    UNIX_EPOCH
                ),
                Err(ControllerError::AuthorizationRejected)
            ));
            actor.core.release_transport(transport);
        }

        let unrepresentable = authorization_lease(
            u64::MAX,
            UNIX_EPOCH,
            runtime_now,
            "bounded-expiry",
            room_id,
            participant_id,
        );
        assert_eq!(unrepresentable.expiry().unix_seconds(), u64::MAX);
        assert!(matches!(
            unrepresentable.native_expiry(),
            Err(TokenError::Invalid)
        ));
        assert!(matches!(
            actor.begin_web_participant(
                ParticipantState {
                    connection_id: connection_id(101),
                    authorization: unrepresentable.clone(),
                },
                Negotiator::parse_offer(
                    crate::control::negotiator::application_only_test_connection_and_offer().1
                )
                .unwrap(),
            ),
            Err(ControllerError::AuthorizationRejected)
        ));
        let transport = actor.core.reserve_transport(SocketId::new(0));
        assert!(matches!(
            actor.commit_reserved_candidate(
                participant_id,
                room_id,
                transport,
                connection_id(101),
                unrepresentable,
                SignalingProtocol::State,
                UNIX_EPOCH,
            ),
            Err(ControllerError::AuthorizationRejected)
        ));
        actor.core.release_transport(transport);
        let current = actor
            .core
            .registry
            .get_participant(&participant_id)
            .unwrap();
        assert_eq!(current.connection_id, connection_id(100));
        assert_eq!(current.authorization, current_lease);
        assert_eq!(actor.authorization_expiries.len(), 1);
    }

    #[test]
    fn controller_orders_commits_and_fences_every_stale_teardown_source() {
        let mut actor = actor();
        let room_id = RoomId::new("replacement").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let old = connection_id(1);
        let current = connection_id(3);
        let old_transport = actor.core.reserve_transport(SocketId::new(0));
        let current_transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .core
            .registry
            .commit_candidate(
                participant_id,
                ProjectRoomKey::fixture(room_id),
                old_transport,
                old,
                SignalingProtocol::State,
            )
            .unwrap();
        let prepared = |connection_id, transport| PendingMaterialization {
            control: EndpointControl::pair().0,
            native: None,
            command: None,
            ack: None,
            participant: participant_id,

            claim: ownership::ClaimRank::root(connection_id),
            authorization: AuthorizationLease::fixture(
                ProjectRoomKey::fixture(room_id).into(),
                participant_id,
            ),
            profile: SignalingProtocol::State,
            transport,
            scope: ProjectRoomKey::fixture(room_id).into(),
            answer: StagedAnswer::Whip("native-answer".to_owned()),
            whep_bindings: Default::default(),
            owned: None,
        };
        let pending_transport = actor.core.reserve_transport(SocketId::new(0));
        let (ack, receiver) = oneshot::channel();
        let (reply, mut response) = oneshot::channel();
        actor.materializations.push_back(MaterializationWork {
            pending: prepared(connection_id(2), pending_transport),
            reply: MaterializationReply::Create(reply),
            ack: receiver,
            ready: Poll::Pending,
            awaiting_predecessor_cutoff: false,
            superseded: false,
            cutoffs: DeleteWaiters::new(),
            started: pulsebeam_runtime::time::Instant::now(),
        });
        let complete = |actor: &mut ControllerActor, pending: PendingMaterialization| {
            use ownership::install::{self, Finish, InstallObservation};
            let applied =
                InstallObservation(Some(pending.incarnation())).applied(pending.incarnation());
            let Finish::Publish(publication) = install::finish(Ok(applied), Ok::<(), ()>(()))
            else {
                panic!("command applied the prepared incarnation");
            };
            actor
                .complete_materialization(pending, publication, UNIX_EPOCH)
                .map(|(_, answer)| answer)
        };
        assert_eq!(
            complete(&mut actor, prepared(current, current_transport)).unwrap(),
            "native-answer"
        );
        assert!(matches!(
            complete(&mut actor, prepared(old, old_transport)),
            Err(ControllerError::Superseded)
        ));

        assert_eq!(
            actor.core.registry.commit_candidate(
                participant_id,
                ProjectRoomKey::fixture(room_id),
                old_transport,
                old,
                SignalingProtocol::State,
            ),
            Err(CommitCandidateError::Superseded)
        );

        actor.remove_incarnation(participant_id, old);
        for _ in 0..3 {
            actor.handle_endpoint_event((
                old,
                EndpointEvent::ParticipantClosed {
                    participant: participant_id,
                },
            ));
        }
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .connection_id,
            current
        );

        actor.remove_incarnation(participant_id, current);
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        ack.send(ownership::Incarnation {
            participant: participant_id,
            connection: connection_id(2),
            transport: pending_transport,
        })
        .unwrap();
        actor.advance_materializations();
        assert!(matches!(
            response.try_recv().unwrap(),
            Err(ControllerError::Superseded)
        ));
        assert!(actor.materializations.is_empty());
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none(),
            "late installation cannot resurrect a superseded connection after its replacement was deleted"
        );
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn provisioned_handoff_waits_for_physical_cutoff_and_all_pinned_peers() {
        use ownership::{
            Admission, ClaimRank, Incarnation, PrincipalKey, RequestBinding,
            receipt::{Authority, Issuer, epoch::Trust},
        };
        use pulsebeam_core::{auth::ApiSigningKey, identity::NodeId};
        use std::num::NonZeroU64;

        let mut actor = actor();
        let now = pulsebeam_runtime::time::Instant::now();
        let wall_now = SystemTime::now();
        let expiry = wall_now.duration_since(UNIX_EPOCH).unwrap().as_secs() + 120;
        let local = Issuer {
            trust_domain: [1; 16],
            node: NodeId::new(),
            incarnation: NonZeroU64::MIN,
        };
        let remote = Issuer {
            node: NodeId::new(),
            ..local
        };
        let a = ApiSigningKey::from_seed([1; 32]);
        let b = ApiSigningKey::from_seed([2; 32]);
        let a_key = a.public_key();
        let b_key = b.public_key();
        let mut trust = Trust::new(local, a, remote, b_key).unwrap();
        let remote_trust = Trust::new(remote, b, local, a_key).unwrap();
        let witness_issuer = Issuer {
            node: NodeId::new(),
            ..local
        };
        let witness_key = ApiSigningKey::from_seed([3; 32]);
        trust
            .pin_peer(witness_issuer, witness_key.public_key())
            .unwrap();
        let mut witness_trust = Trust::new(witness_issuer, witness_key, local, a_key).unwrap();
        witness_trust.pin_peer(remote, b_key).unwrap();
        let sequence = NonZeroU64::MIN;
        let deadline = now + Duration::from_secs(1);
        let open_view = |actor: &mut ControllerActor, issuer: Issuer, endpoints| {
            let now = pulsebeam_runtime::time::Instant::now();
            let deadline = now + Duration::from_secs(1);
            let session = actor
                .peer_ownership
                .open(issuer.node, issuer.incarnation, None)
                .unwrap();
            actor
                .peer_ownership
                .snapshot(session, sequence, endpoints, now, deadline)
                .unwrap();
            session
        };
        let install_view = |trust: &mut Trust, issuer: Issuer, checkpoint| {
            let now = pulsebeam_runtime::time::Instant::now();
            let deadline = now + Duration::from_secs(1);
            let view = trust
                .validate_checkpoint(
                    (issuer.node, issuer.incarnation),
                    sequence,
                    checkpoint,
                    now,
                    deadline,
                )
                .unwrap();
            trust.install_checkpoint(view).unwrap();
        };
        install_view(&mut trust, witness_issuer, witness_trust.checkpoint());
        open_view(&mut actor, witness_issuer, Box::new([]));
        let snapshot = trust
            .validate_checkpoint(
                (remote.node, remote.incarnation),
                sequence,
                remote_trust.checkpoint(),
                now,
                deadline,
            )
            .unwrap();
        trust.install_checkpoint(snapshot).unwrap();
        let remote_session = actor
            .peer_ownership
            .open(remote.node, remote.incarnation, None)
            .unwrap();
        actor
            .peer_ownership
            .snapshot(remote_session, sequence, Box::new([]), now, deadline)
            .unwrap();
        actor.receipt_trust = Some(Authority::Provisioned(Box::new(trust)));

        use crate::cluster::handoff::{Owner, Store};
        use publisher_handoffs::Frame;
        let directory = tempfile::tempdir().unwrap();
        actor
            .set_publisher_handoff_store(Store::open(directory.path()).unwrap())
            .unwrap();
        let room = RoomId::new("cutoff-image").unwrap();
        let participant = ParticipantId::new("publisher").unwrap();
        let lease = authorization_lease(expiry, wall_now, now, room.as_str(), room, participant);
        let room = ProjectRoomKey {
            project: lease.authority.project_id,
            room,
        };
        let endpoint = EndpointKey { room, participant };
        let socket = SocketId::new(0);
        let connection = connection_id(7);
        let transport = actor.core.reserve_transport(socket);
        let incarnation = Incarnation {
            participant,
            connection,
            transport,
        };
        let rank = ClaimRank::root(connection);
        let principal = PrincipalKey::from_verified(&lease.authority);
        let key = ownership::AttemptId(uuid::Uuid::from_u128(7));
        let request = RequestBinding::for_native(b"offer", "credential").unwrap();
        let Admission::Start(prepared) = actor
            .ownership
            .decide(&principal, key, request, now)
            .unwrap()
        else {
            panic!("fresh attempt")
        };
        let ticket = actor.ownership.start(prepared, now).unwrap();
        actor
            .ownership
            .bind(&ticket, &lease.authority, incarnation)
            .unwrap();
        actor.ownership.submit(incarnation).unwrap();
        actor
            .ownership
            .commit(&ticket, b"answer".to_vec(), now)
            .unwrap();
        actor
            .core
            .registry
            .commit_candidate(
                participant,
                room,
                transport,
                connection,
                SignalingProtocol::State,
            )
            .unwrap();
        actor
            .core
            .registry
            .update_authorization(&participant, connection, lease);

        let image = |actor: &ControllerActor| {
            actor
                .local_endpoint_snapshot()
                .unwrap()
                .into_vec()
                .into_iter()
                .find(|(key, _)| *key == endpoint)
                .map(|(_, fact)| fact)
        };
        assert_eq!(image(&actor).unwrap().claim, rank);
        let mut successor = self::actor();
        let mut remote_trust = remote_trust;
        let remote_checkpoint = remote_trust.checkpoint();
        let issuer_checkpoint = || {
            let trust =
                Trust::new(local, ApiSigningKey::from_seed([1; 32]), remote, b_key).unwrap();
            trust.checkpoint()
        };
        install_view(&mut remote_trust, local, issuer_checkpoint());
        let session = open_view(&mut successor, local, Box::new([]));
        successor.receipt_trust = Some(Authority::Provisioned(Box::new(remote_trust)));
        let successor_dir = tempfile::tempdir().unwrap();
        successor
            .set_publisher_handoff_store(Store::open(successor_dir.path()).unwrap())
            .unwrap();
        let (handoff, _owner_endpoint) = super::super::native::handoff::pair(
            connection,
            actor.native_ready_tx.clone(),
            crate::entity::fixture_authorization_expiry(),
        );
        actor.native_connections.insert(
            connection,
            NativeService {
                handler: StateProtocolHandler::new(
                    participant,
                    Some(room.room),
                    None,
                    handoff,
                    crate::control::native::fixture::web_resources(),
                ),
                deadline: None,
            },
        );
        let keys = development_keys(room.project);
        let key = pulsebeam_server::insecure_dev_api_key().unwrap();
        let token_for = |subject: &str, room_pattern: &str| {
            pulsebeam_server::sign_participant_token(
                &key,
                &full_grants(room_pattern),
                subject,
                expiry,
            )
            .unwrap()
            .token
        };
        let principal_for = |subject: &str, room_pattern: &str| {
            authenticate_participant_token(&keys, &token_for(subject, room_pattern), expiry - 120)
                .unwrap()
        };
        struct PendingOperatorResponse(pulsebeam_runtime::task::JoinHandle<serde_json::Value>);
        let operate = async |actor: &mut ControllerActor, request: serde_json::Value| {
            let request = serde_json::to_vec(&request).unwrap();
            let (sender, mut commands) = mailbox::bounded(std::num::NonZeroUsize::MIN);
            let keys = keys.clone();
            let response = pulsebeam_runtime::task::spawn(async move {
                let response = operator::reply(&request, &keys, &sender).await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&response).unwrap()
            });
            let command = commands.recv().await.expect("operator dispatched handoff");
            assert!(actor.process_command(command).is_none());
            PendingOperatorResponse(response)
        };
        let prepare = serde_json::json!({
            "token": token_for(participant.as_str(), "*"),
            "action": {"operation": "prepare_handoff", "room": room.room},
        });
        let PendingOperatorResponse(prepared) = operate(&mut successor, prepare.clone()).await;
        let prepared = prepared.await.unwrap();
        assert_eq!(prepared["status"], "handoff_prepared");
        let PendingOperatorResponse(repeated) = operate(&mut successor, prepare).await;
        assert_eq!(repeated.await.unwrap(), prepared);
        let target: Owner = serde_json::from_value(prepared["successor"].clone()).unwrap();
        assert_eq!(target.node, remote.node);
        assert!(successor.reserved_handoff_connection(endpoint).is_none());
        let initiate = async |actor: &mut ControllerActor,
                              subject: &str,
                              room_pattern: &str,
                              connection_id: ConnectionId,
                              inspect: bool| {
            let mut action = serde_json::json!({
                "operation": if inspect { "handoff_status" } else { "handoff" },
                "successor": target,
                "sequence": sequence,
            });
            if inspect {
                action["room"] = serde_json::json!(room.room);
            }
            operate(actor, serde_json::json!({
                "token": token_for(subject, room_pattern), "connection": connection_id, "action": action,
            })).await
        };
        let status = async |actor: &mut ControllerActor,
                            subject: &str,
                            room_pattern: &str,
                            connection_id,
                            inspect| {
            let PendingOperatorResponse(response) =
                initiate(actor, subject, room_pattern, connection_id, inspect).await;
            response.await.unwrap()["status"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            status(&mut actor, "unrelated", "*", connection, false).await,
            "unauthorized"
        );
        assert_eq!(
            status(
                &mut actor,
                participant.as_str(),
                "unjoined",
                connection,
                false
            )
            .await,
            "unauthorized"
        );
        assert_eq!(
            status(
                &mut actor,
                participant.as_str(),
                "*",
                target.connection,
                false
            )
            .await,
            "rejected"
        );
        assert_eq!(image(&actor).unwrap().claim, rank);
        let publication = crate::entity::fixture_publication(
            connection,
            crate::entity::TrackKind::Audio,
            "microphone",
        );
        let track = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
            room,
            origin: participant,
            connection_id: connection,
            id: publication,
            track_id: Some(crate::entity::TrackId::new("microphone").unwrap()),
        });
        assert!(
            actor
                .lifecycle
                .publish(track, &actor.core.registry)
                .is_some()
        );
        let standby = |actor: &mut ControllerActor, subject, operation| {
            let (reply, receipt) = oneshot::channel();
            let command = StandbyControlCommand::new(standby_egress::Request {
                resource: NativeResourceRequest {
                    principal: principal_for(subject, "*"),
                    connection_id: connection,
                },
                publication,
                operation,
                reply,
            });
            assert!(
                actor
                    .process_command(ControllerCommand::StandbyControl(command))
                    .is_none()
            );
            receipt
        };
        let source = |label: &str| ownership::receipt::standby::Source {
            node: remote.node,
            generation: remote.incarnation,
            connection: target.connection,
            publication: crate::entity::fixture_publication(
                target.connection,
                crate::entity::TrackKind::Audio,
                label,
            ),
            track: crate::entity::TrackId::new(label).unwrap(),
        };
        let grant = |source, expires_at| standby_egress::Operation::Grant { source, expires_at };
        let grant_expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 20;
        let encoder = source("microphone");
        assert!(matches!(
            standby(&mut actor, "unrelated", grant(encoder, grant_expiry))
                .await
                .unwrap(),
            Err(ControllerError::AuthorizationRejected)
        ));
        assert!(matches!(
            standby(
                &mut actor,
                participant.as_str(),
                grant(source("other"), grant_expiry)
            )
            .await
            .unwrap(),
            Err(ControllerError::AuthorizationRejected)
        ));
        assert!(matches!(
            standby(&mut actor, participant.as_str(), grant(encoder, expiry + 1))
                .await
                .unwrap(),
            Err(ControllerError::AuthorizationExpired)
        ));
        let standby_egress::Receipt::Granted { owner, grant } = standby(
            &mut actor,
            participant.as_str(),
            grant(encoder, grant_expiry),
        )
        .await
        .unwrap()
        .unwrap() else {
            panic!("expected a grant, not queue admission")
        };
        assert_eq!(owner.endpoint, endpoint);
        assert_eq!(owner.rank, rank);
        assert!(actor.standby_outbox.is_empty());
        assert!(matches!(
            standby(
                &mut actor,
                participant.as_str(),
                standby_egress::Operation::Select {
                    revision: sequence,
                    delegated: Some((encoder, grant)),
                }
            )
            .await
            .unwrap(),
            Ok(standby_egress::Receipt::Queued)
        ));
        assert!(!actor.standby_outbox.is_empty());
        let PendingOperatorResponse(committed) =
            initiate(&mut actor, participant.as_str(), "*", connection, false).await;
        actor.refresh_standby_outbox(now, wall_now);
        assert!(actor.standby_outbox.is_empty());
        assert!(actor.core.registry.get_endpoint(endpoint).is_none());
        let retiring = image(&actor).unwrap();
        assert_eq!(retiring.claim, rank);
        assert!(retiring.publications.is_empty());
        assert!(actor.retiring_native.contains_key(&connection));
        assert!(actor.ownership.next_retirement().is_none());
        pulsebeam_runtime::time::advance(Duration::from_millis(100)).await;
        actor.service_native_connections();
        assert!(!actor.retiring_native.contains_key(&connection));
        assert_eq!(actor.ownership.next_retirement().unwrap().1, incarnation);
        let cutoff = |success| NativeDeletionCompletion {
            bytes: 0,
            publication: None,
            ownership: Some(cutoff::Completion::for_test(
                ticket.clone(),
                incarnation,
                success,
            )),
        };
        actor.ownership.start_retirement(&ticket);
        actor.release_deletion(cutoff(false));
        actor.release_deletion(cutoff(true));
        assert_eq!(image(&actor).unwrap().claim, rank);
        assert!(!committed.is_finished());
        actor.ownership.retry_retirement(incarnation);
        actor.ownership.start_retirement(&ticket);
        actor.release_deletion(cutoff(true));
        assert_eq!(image(&actor).unwrap().claim, rank);
        assert!(!committed.is_finished());
        let completion = actor.publisher_handoffs.wait_for_write().await;
        actor.publisher_handoffs.complete_write(completion);
        assert_eq!(
            status(&mut actor, participant.as_str(), "*", connection, true).await,
            "handoff_pending"
        );
        assert!(!committed.is_finished());
        assert_eq!(image(&actor).unwrap().claim, rank);
        assert!(!actor.candidate_is_newer(endpoint, ClaimRank::root(connection_id(9))));
        let target_origin = (remote.node, remote.incarnation);
        assert!(
            actor
                .publisher_handoffs
                .offer((remote.node, NonZeroU64::new(2).unwrap()), now)
                .is_none()
        );
        let offer = actor.publisher_handoffs.offer(target_origin, now).unwrap();
        let Some(Frame::Offer(proof)) = Frame::decode(&offer) else {
            panic!("handoff offer")
        };
        let handoff = proof.handoff;
        assert!(handoff.successor == target);
        assert!(actor.publisher_handoffs.offer(target_origin, now).is_none());

        pulsebeam_runtime::time::advance(Duration::from_secs(301)).await;
        assert!(matches!(
            successor.accept_publisher_handoff(session, *proof),
            Err(ownership::receipt::Error::Unfresh)
        ));
        let now = pulsebeam_runtime::time::Instant::now();
        let deadline = now + Duration::from_secs(1);
        let refreshed = NonZeroU64::new(2).unwrap();
        let Some(Authority::Provisioned(trust)) = successor.receipt_trust.as_mut() else {
            panic!("successor authority");
        };
        let view = trust
            .validate_checkpoint(
                (local.node, local.incarnation),
                refreshed,
                issuer_checkpoint(),
                now,
                deadline,
            )
            .unwrap();
        trust.install_checkpoint(view).unwrap();
        successor
            .peer_ownership
            .snapshot(session, refreshed, Box::new([]), now, deadline)
            .unwrap();

        let mut modified = *proof;
        modified.handoff.successor.connection = connection_id(9);
        assert!(matches!(
            successor.accept_publisher_handoff(session, modified),
            Err(ownership::receipt::Error::Invalid)
        ));
        assert!(
            successor
                .receive_publisher_handoff(session, Frame::decode(&offer).unwrap())
                .is_none()
        );
        let candidate = ClaimRank::root(target.connection);
        assert!(!successor.candidate_is_newer(endpoint, candidate));
        assert!(
            successor
                .receive_publisher_handoff(session, Frame::decode(&offer).unwrap())
                .is_none()
        );
        let result = successor.publisher_handoffs.wait_for_write().await;
        successor.publisher_handoffs.complete_write(result);
        let trust = actor.receipt_trust.take();
        drop(actor);
        assert_eq!(committed.await.unwrap()["status"], "outcome_unknown");
        let mut actor = self::actor();
        actor.receipt_trust = trust;
        actor
            .set_publisher_handoff_store(Store::open(directory.path()).unwrap())
            .unwrap();
        assert_eq!(
            status(&mut actor, participant.as_str(), "*", connection, true).await,
            "handoff_pending"
        );
        let remote_session = actor
            .peer_ownership
            .open(remote.node, remote.incarnation, None)
            .unwrap();
        actor
            .peer_ownership
            .snapshot(remote_session, sequence, Box::new([]), now, deadline)
            .unwrap();
        assert_eq!(image(&actor).unwrap().claim, rank);
        assert!(!actor.candidate_is_newer(endpoint, ClaimRank::root(connection_id(9))));
        let retry = actor
            .publisher_handoffs
            .offer(target_origin, now + Duration::from_millis(250))
            .unwrap();
        assert_eq!(retry, offer);
        let witness_session = open_view(&mut actor, witness_issuer, Box::new([]));
        let retry_on_wire = protected_ownership_lane(now)(retry);
        let ack = successor
            .receive_publisher_handoff(session, Frame::decode(&retry_on_wire).unwrap())
            .unwrap();
        let wrong = Frame::Committed([0; 64]);
        actor.receive_publisher_handoff(remote_session, wrong);
        assert_eq!(image(&actor).unwrap().claim, rank);
        actor.receive_publisher_handoff(remote_session, Frame::decode(&ack).unwrap());
        assert_eq!(image(&actor).unwrap().claim, rank);
        assert!(
            actor
                .publisher_handoffs
                .offer(target_origin, now + Duration::from_secs(1))
                .is_none()
        );

        let mut witness = self::actor();
        install_view(&mut witness_trust, local, issuer_checkpoint());
        install_view(&mut witness_trust, remote, remote_checkpoint);
        let predecessor_view = open_view(
            &mut witness,
            local,
            image(&actor)
                .into_iter()
                .map(|fact| (endpoint, fact))
                .collect(),
        );
        open_view(&mut witness, remote, Box::new([]));
        witness.receipt_trust = Some(Authority::Provisioned(Box::new(witness_trust)));
        let witness_dir = tempfile::tempdir().unwrap();
        witness
            .set_publisher_handoff_store(Store::open(witness_dir.path()).unwrap())
            .unwrap();
        let witness_origin = (witness_issuer.node, witness_issuer.incarnation);
        let witness_offer = actor.publisher_handoffs.offer(witness_origin, now).unwrap();
        let ungranted = ClaimRank::root(connection_id(9));
        assert!(!witness.candidate_is_newer(endpoint, ungranted));
        assert!(
            witness
                .receive_publisher_handoff(predecessor_view, Frame::decode(&witness_offer).unwrap())
                .is_none()
        );
        let result = witness.publisher_handoffs.wait_for_write().await;
        witness.publisher_handoffs.complete_write(result);
        let witness_ack = witness
            .receive_publisher_handoff(predecessor_view, Frame::decode(&witness_offer).unwrap())
            .unwrap();
        actor.receive_publisher_handoff(witness_session, Frame::decode(&witness_ack).unwrap());
        assert_eq!(image(&actor).unwrap().claim, rank);
        let confirmed = actor.publisher_handoffs.wait_for_write().await;
        actor.publisher_handoffs.complete_write(confirmed);
        assert_eq!(
            status(&mut actor, participant.as_str(), "*", connection, true).await,
            "handoff_completed"
        );
        assert_eq!(
            status(&mut actor, "unrelated", "*", connection, true).await,
            "handoff_not_found"
        );
        assert_eq!(
            status(
                &mut actor,
                participant.as_str(),
                "unjoined",
                connection,
                true
            )
            .await,
            "unauthorized"
        );

        let withdrawn = NonZeroU64::new(2).unwrap();
        let Some(Authority::Provisioned(trust)) = witness.receipt_trust.as_mut() else {
            panic!("witness authority")
        };
        let view = trust
            .validate_checkpoint(
                (local.node, local.incarnation),
                withdrawn,
                issuer_checkpoint(),
                now,
                deadline,
            )
            .unwrap();
        trust.install_checkpoint(view).unwrap();
        witness
            .peer_ownership
            .snapshot(predecessor_view, withdrawn, Box::new([]), now, deadline)
            .unwrap();
        let Some(Authority::Provisioned(trust)) = witness.receipt_trust.as_ref() else {
            panic!("witness authority")
        };
        assert!(witness.provisioned_claim_views_ready(trust, now));
        assert!(!witness.candidate_is_newer(endpoint, ungranted));
        drop(witness);
        assert!(!Store::load_fences(witness_dir.path()).unwrap().allows(
            handoff.scope,
            Owner {
                domain: witness_issuer.trust_domain,
                node: witness_issuer.node,
                generation: witness_issuer.incarnation,
                connection: ungranted.connection(),
            }
        ));
        assert!(
            actor
                .publisher_handoffs
                .offer(target_origin, now + Duration::from_secs(1))
                .is_none()
        );
        assert!(image(&actor).is_none());
        drop(actor);
        let store = Store::open(directory.path()).unwrap();
        assert!(store.current(handoff.scope).unwrap() == Some(handoff));
        assert!(store.pending().is_none());
        assert!(successor.candidate_is_newer(endpoint, candidate));
        assert!(!successor.candidate_is_newer(endpoint, ClaimRank::root(connection_id(9))));
        successor.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
            "127.0.0.1:6000".parse().unwrap(),
        )]);
        let (_, offer) = crate::control::negotiator::application_only_test_connection_and_offer();
        let proposed = connection_id(9);
        let message = || OwnedRtcCreate {
            state: ParticipantState {
                connection_id: proposed,
                authorization: authorization_lease(
                    expiry,
                    wall_now,
                    now,
                    room.room.as_str(),
                    room.room,
                    participant,
                ),
            },
            bootstrap: OwnedBootstrap::Web(
                Negotiator::parse_native_web_offer(offer.clone()).unwrap(),
            ),
        };
        let admit = |successor: &mut ControllerActor, key| {
            successor.begin_owned_create(
                message(),
                OwnershipAttempt {
                    key: ownership::AttemptId(uuid::Uuid::from_u128(key)),
                    binding: RequestBinding::for_native(b"successor offer", "credential").unwrap(),
                    base_path: axum::http::HeaderValue::from_static("/api/v1"),
                    successor_receipt: None,
                },
                wall_now,
            )
        };
        let OwnedPreparation::Start(_, pending) = admit(&mut successor, 1).unwrap() else {
            panic!("fresh target admission");
        };
        assert_eq!(pending.connection_id(), target.connection);
        let retained = pending.owned.as_ref().unwrap().image.as_ref();
        assert!(retained.starts_with(format!("/api/v1/native/{}", target.connection).as_bytes()));
        assert!(
            successor
                .receive_publisher_handoff(session, Frame::Offer(proof))
                .is_some()
        );
        assert!(successor.reserved_handoff_connection(endpoint).is_none());
        assert!(matches!(
            admit(&mut successor, 2),
            Err(OwnedAdmissionError::Request(ControllerError::Superseded))
        ));
        drop(successor);
        let fences = Store::load_fences(successor_dir.path()).unwrap();
        assert!(fences.allows(handoff.scope, target));
        assert!(!fences.allows(
            handoff.scope,
            Owner {
                generation: NonZeroU64::new(2).unwrap(),
                ..target
            }
        ));
    }

    #[test]
    fn provisioned_admission_cannot_preempt_a_live_remote_owner_without_a_route() {
        use ownership::{
            ClaimRank,
            observations::EndpointFact,
            receipt::{Authority, Issuer, epoch::Trust},
        };
        use pulsebeam_core::{auth::ApiSigningKey, identity::NodeId};
        use std::num::NonZeroU64;

        let mut actor = actor();
        let now = pulsebeam_runtime::time::Instant::now();
        let deadline = now + Duration::from_secs(1);
        let epoch = NonZeroU64::MIN;
        let local = Issuer {
            trust_domain: [1; 16],
            node: NodeId::new(),
            incarnation: epoch,
        };
        let remote = Issuer {
            node: NodeId::new(),
            ..local
        };
        let a = ApiSigningKey::from_seed([1; 32]);
        let b = ApiSigningKey::from_seed([2; 32]);
        let a_key = a.public_key();
        let b_key = b.public_key();
        let local_trust = Trust::new(local, a, remote, b_key).unwrap();
        let remote_trust = Trust::new(remote, b, local, a_key).unwrap();
        actor.receipt_trust = Some(Authority::Provisioned(Box::new(local_trust)));
        let endpoint = EndpointKey {
            room: ProjectRoomKey::fixture(RoomId::new("authority").unwrap()),
            participant: ParticipantId::new("publisher").unwrap(),
        };
        let owner = ClaimRank::root(connection_id(1));
        let ungranted = ClaimRank::root(connection_id(2));
        let successor = owner.successor(connection_id(3)).unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));

        let session = actor.peer_ownership.open(remote.node, epoch, None).unwrap();
        let Some(Authority::Provisioned(trust)) = actor.receipt_trust.as_mut() else {
            unreachable!()
        };
        let checkpoint = trust
            .validate_checkpoint(
                (remote.node, epoch),
                epoch,
                remote_trust.checkpoint(),
                now,
                deadline,
            )
            .unwrap();
        trust.install_checkpoint(checkpoint).unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));
        actor
            .peer_ownership
            .snapshot(session, epoch, Box::new([]), now, deadline)
            .unwrap();
        assert!(actor.candidate_is_newer(endpoint, ungranted));
        actor
            .peer_ownership
            .snapshot(
                session,
                NonZeroU64::new(2).unwrap(),
                Box::new([(
                    endpoint,
                    EndpointFact {
                        claim: owner,
                        publications: Box::new([]),
                    },
                )]),
                now,
                deadline,
            )
            .unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));
        assert!(!actor.candidate_is_newer(endpoint, successor));

        // An empty newer image does not establish absence unless the retirement
        // checkpoint names the same cut.
        let revision = NonZeroU64::new(3).unwrap();
        actor
            .peer_ownership
            .snapshot(session, revision, Box::new([]), now, deadline)
            .unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));
        let Some(Authority::Provisioned(trust)) = actor.receipt_trust.as_mut() else {
            unreachable!()
        };
        let checkpoint = trust
            .validate_checkpoint(
                (remote.node, epoch),
                revision,
                remote_trust.checkpoint(),
                now,
                deadline,
            )
            .unwrap();
        trust.install_checkpoint(checkpoint).unwrap();
        assert!(actor.candidate_is_newer(endpoint, ungranted));

        use crate::cluster::handoff::{Handoff, Owner, Scope, Store};
        let directory = tempfile::tempdir().unwrap();
        let transferred = Handoff {
            scope: Scope {
                project: endpoint.room.project,
                room: endpoint.room.room,
                participant: endpoint.participant,
            },
            sequence: epoch,
            predecessor: Owner {
                domain: local.trust_domain,
                node: local.node,
                generation: epoch,
                connection: owner.connection(),
            },
            successor: Owner {
                domain: remote.trust_domain,
                node: remote.node,
                generation: epoch,
                connection: successor.connection(),
            },
        };
        Store::open(directory.path())
            .unwrap()
            .commit(transferred)
            .unwrap();
        actor
            .publisher_handoffs
            .restore(Store::load_fences(directory.path()).unwrap());
        assert!(!actor.candidate_is_newer(endpoint, ungranted));
        assert!(!actor.candidate_is_newer(endpoint, successor));

        let returned = Handoff {
            sequence: NonZeroU64::new(2).unwrap(),
            predecessor: transferred.successor,
            successor: Owner {
                connection: ungranted.connection(),
                ..transferred.predecessor
            },
            ..transferred
        };
        Store::open(directory.path())
            .unwrap()
            .commit(returned)
            .unwrap();
        actor
            .publisher_handoffs
            .restore(Store::load_fences(directory.path()).unwrap());
        assert!(actor.candidate_is_newer(endpoint, ungranted));
        assert!(!actor.candidate_is_newer(endpoint, successor));
        actor.peer_ownership.close(session).unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));
    }

    #[test]
    fn standby_control_fences_selection_across_authenticated_lanes() {
        use crate::control::controller::ownership::{
            ClaimRank,
            observations::{EndpointFact, PublicationFact},
            receipt::{
                Error,
                standby::{Owner, Source, wire::Frame},
            },
        };
        use crate::entity::{TrackId, TrackKind};
        use std::num::NonZeroU64;

        let mut actor = actor();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let room = RoomId::new("studio").unwrap();
        let participant = ParticipantId::new("publisher").unwrap();
        let endpoint = EndpointKey {
            room: ProjectRoomKey {
                project: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
                room,
            },
            participant,
        };
        let connection = connection_id(1);
        let encoder = connection_id(2);
        let source = Source {
            node: pulsebeam_core::identity::NodeId::new(),
            generation: std::num::NonZeroU64::MIN,
            connection: encoder,
            publication: crate::entity::fixture_publication(
                encoder,
                TrackKind::Audio,
                "microphone",
            ),
            track: TrackId::new("microphone").unwrap(),
        };
        let wall_now = UNIX_EPOCH + Duration::from_secs(100);
        actor.set_ownership_mode(OwnershipMode::Standalone);
        let trust = actor.receipt_trust.as_deref().unwrap();
        let issuer = trust.issuer();
        let owner = Owner {
            endpoint,
            issuer,
            rank: ClaimRank::root(connection),
            authorization: 1,
            expires_at: 120,
        };
        let grant = owner.issue(trust, source, 110, 100).unwrap();
        let alternate_connection = connection_id(4);
        let alternate = Source {
            node: pulsebeam_core::identity::NodeId::new(),
            connection: alternate_connection,
            publication: crate::entity::fixture_publication(
                alternate_connection,
                TrackKind::Audio,
                "microphone",
            ),
            ..source
        };
        let alternate_grant = owner.issue(trust, alternate, 110, 100).unwrap();
        let primary = Source {
            node: issuer.node,
            generation: issuer.incarnation,
            connection,
            publication: crate::entity::fixture_publication(
                connection,
                TrackKind::Audio,
                "microphone",
            ),
            ..source
        };
        let encoder_publisher = ParticipantId::new("independent-encoder").unwrap();
        let encoder_endpoint = EndpointKey {
            participant: encoder_publisher,
            ..endpoint
        };
        let publication = |source: Source, origin| {
            PublicationFact::from_track(&crate::control::native::fixture::audio_track(
                crate::track::TrackMeta {
                    room: endpoint.room,
                    id: source.publication,
                    origin,
                    connection_id: source.connection,
                    track_id: Some(source.track),
                },
            ))
            .unwrap()
        };
        let primary_publication = publication(primary, participant);
        let standby_publication = publication(source, encoder_publisher);
        let alternate_publisher = ParticipantId::new("alternate-encoder").unwrap();
        let alternate_endpoint = EndpointKey {
            participant: alternate_publisher,
            ..endpoint
        };
        let mut links = pulsebeam_link::LinkControl::new().unwrap();
        let primary_route = links.reserve_network_id().unwrap();
        let standby_route = links.reserve_network_id().unwrap();
        let alternate_route = links.reserve_network_id().unwrap();
        let authority_session = actor
            .peer_ownership
            .open(issuer.node, issuer.incarnation, Some(primary_route))
            .unwrap();
        let standby_session = actor
            .peer_ownership
            .open(source.node, source.generation, Some(standby_route))
            .unwrap();
        actor
            .peer_ownership
            .snapshot(
                authority_session,
                NonZeroU64::MIN,
                Box::new([(
                    endpoint,
                    EndpointFact {
                        claim: owner.rank,
                        publications: Box::new([primary_publication]),
                    },
                )]),
                runtime_now,
                runtime_now + Duration::from_secs(15),
            )
            .unwrap();
        let note_encoder =
            |actor: &mut ControllerActor, session, endpoint, source: Source, fact| {
                actor
                    .peer_ownership
                    .snapshot(
                        session,
                        NonZeroU64::MIN,
                        Box::new([(
                            endpoint,
                            EndpointFact {
                                claim: ClaimRank::root(source.connection),
                                publications: Box::new([fact]),
                            },
                        )]),
                        runtime_now,
                        runtime_now + Duration::from_secs(15),
                    )
                    .unwrap();
                actor.reconcile_peer_sources(endpoint, runtime_now);
            };
        note_encoder(
            &mut actor,
            standby_session,
            encoder_endpoint,
            source,
            standby_publication.clone(),
        );
        let alternate_session = actor
            .peer_ownership
            .open(alternate.node, alternate.generation, Some(alternate_route))
            .unwrap();
        note_encoder(
            &mut actor,
            alternate_session,
            alternate_endpoint,
            alternate,
            publication(alternate, alternate_publisher),
        );
        assert_eq!(actor.lifecycle.ingress_sources(encoder_endpoint).count(), 1);
        actor.reconcile_peer_sources(endpoint, runtime_now);
        let installed = |actor: &ControllerActor| {
            actor
                .lifecycle
                .ingress_sources(endpoint)
                .map(|(track, route)| (track.id(), track.meta().connection_id, route))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            installed(&actor),
            [(primary.publication, connection, primary_route)]
        );
        let mut authority_lane = protected_ownership_lane(runtime_now);
        let mut encoder_lane = protected_ownership_lane(runtime_now);
        let accept = |actor: &mut ControllerActor, session, wire: Box<[u8]>| {
            actor.receive_standby_control(
                session,
                Frame::decode(&wire).unwrap(),
                runtime_now,
                wall_now,
            )
        };
        let mut receive = |actor: &mut ControllerActor, session, frame: Frame| {
            let wire = frame.encode().unwrap();
            let delivered = if session == authority_session {
                authority_lane(wire)
            } else {
                encoder_lane(wire)
            };
            accept(actor, session, delivered)
        };
        let advertise = |publisher| Frame::Encoder {
            owner,
            source,
            grant,
            publisher,
        };
        let select_at = |revision, delegated| Frame::Select {
            owner,
            primary,
            revision,
            delegated,
        };
        let select = |delegated| select_at(NonZeroU64::MIN, delegated);
        assert_eq!(
            receive(&mut actor, authority_session, advertise(encoder_publisher)),
            Err(Error::Scope)
        );
        assert_eq!(
            receive(&mut actor, standby_session, advertise(participant)),
            Err(Error::Scope)
        );
        receive(&mut actor, standby_session, advertise(encoder_publisher)).unwrap();
        assert_eq!(
            installed(&actor),
            [(primary.publication, connection, primary_route)]
        );
        assert_eq!(
            receive(&mut actor, standby_session, select(Some((source, grant)))),
            Err(Error::Scope)
        );
        receive(&mut actor, authority_session, select(Some((source, grant)))).unwrap();
        assert_eq!(
            installed(&actor),
            [(source.publication, encoder, standby_route)]
        );
        assert_eq!(actor.lifecycle.ingress_sources(encoder_endpoint).count(), 0);
        actor.reconcile_peer_sources(encoder_endpoint, runtime_now);
        assert_eq!(actor.lifecycle.ingress_sources(encoder_endpoint).count(), 0);
        let advertise_alternate = Frame::Encoder {
            owner,
            source: alternate,
            grant: alternate_grant,
            publisher: alternate_publisher,
        };
        accept(
            &mut actor,
            alternate_session,
            protected_ownership_lane(runtime_now)(advertise_alternate.encode().unwrap()),
        )
        .unwrap();
        assert_eq!(
            installed(&actor),
            [(source.publication, encoder, standby_route)]
        );
        receive(
            &mut actor,
            authority_session,
            select_at(
                NonZeroU64::new(2).unwrap(),
                Some((alternate, alternate_grant)),
            ),
        )
        .unwrap();
        assert_eq!(
            installed(&actor),
            [(alternate.publication, alternate_connection, alternate_route)]
        );
        assert_eq!(actor.lifecycle.ingress_sources(encoder_endpoint).count(), 1);
        assert_eq!(
            actor.lifecycle.ingress_sources(alternate_endpoint).count(),
            0
        );
        receive(
            &mut actor,
            authority_session,
            select_at(NonZeroU64::new(3).unwrap(), None),
        )
        .unwrap();
        assert_eq!(
            installed(&actor),
            [(primary.publication, connection, primary_route)]
        );
        assert_eq!(actor.lifecycle.ingress_sources(encoder_endpoint).count(), 1);
        receive(
            &mut actor,
            authority_session,
            select_at(NonZeroU64::new(4).unwrap(), Some((source, grant))),
        )
        .unwrap();
        assert_eq!(
            installed(&actor),
            [(source.publication, encoder, standby_route)]
        );
        assert_eq!(actor.lifecycle.ingress_sources(encoder_endpoint).count(), 0);
        actor.close_link_peer(standby_route);
        assert!(installed(&actor).is_empty());
        actor.reconcile_peer_sources(endpoint, runtime_now);
        assert!(
            installed(&actor).is_empty(),
            "neither a reachable primary nor another granted encoder may replace the selection"
        );

        let replacement_route = links.reserve_network_id().unwrap();
        let replacement_session = actor
            .peer_ownership
            .open(source.node, source.generation, Some(replacement_route))
            .unwrap();
        let mut replacement_lane = protected_ownership_lane(runtime_now);
        assert_eq!(
            receive(&mut actor, standby_session, advertise(encoder_publisher)),
            Err(Error::NoAuthority)
        );
        assert_eq!(
            accept(
                &mut actor,
                replacement_session,
                replacement_lane(advertise(encoder_publisher).encode().unwrap()),
            ),
            Err(Error::Scope)
        );
        // Reopening the same origin needs a new snapshot revision.
        let replacement_revision = NonZeroU64::new(2).unwrap();
        actor
            .peer_ownership
            .snapshot(
                replacement_session,
                replacement_revision,
                Box::new([(
                    encoder_endpoint,
                    EndpointFact {
                        claim: ClaimRank::root(encoder),
                        publications: Box::new([standby_publication]),
                    },
                )]),
                runtime_now,
                runtime_now + Duration::from_secs(15),
            )
            .unwrap();
        accept(
            &mut actor,
            replacement_session,
            replacement_lane(advertise(encoder_publisher).encode().unwrap()),
        )
        .unwrap();
        assert_eq!(
            installed(&actor),
            [(source.publication, encoder, replacement_route)]
        );

        assert_eq!(
            receive(&mut actor, authority_session, select(None)),
            Err(Error::Invalid)
        );

        // A newer authenticated encoder claim fences the selected incarnation
        // even when that claim has no route of its own.
        let rival = actor
            .peer_ownership
            .open(
                pulsebeam_core::identity::NodeId::new(),
                NonZeroU64::MIN,
                None,
            )
            .unwrap();
        actor
            .peer_ownership
            .snapshot(
                rival,
                NonZeroU64::MIN,
                Box::new([(
                    encoder_endpoint,
                    EndpointFact {
                        claim: ClaimRank::root(encoder)
                            .successor(connection_id(3))
                            .unwrap(),
                        publications: Box::new([]),
                    },
                )]),
                runtime_now,
                runtime_now + Duration::from_secs(15),
            )
            .unwrap();
        actor.reconcile_peer_source_changes(
            std::collections::BTreeSet::from([encoder_endpoint]),
            runtime_now,
        );
        assert!(installed(&actor).is_empty());

        actor.peer_ownership.close(rival).unwrap();
        actor.reconcile_peer_source_changes(
            std::collections::BTreeSet::from([encoder_endpoint]),
            runtime_now,
        );
        assert_eq!(
            installed(&actor),
            [(source.publication, encoder, replacement_route)]
        );
        actor
            .peer_ownership
            .snapshot(
                replacement_session,
                NonZeroU64::new(3).unwrap(),
                Box::new([]),
                runtime_now,
                runtime_now + Duration::from_secs(15),
            )
            .unwrap();
        actor.reconcile_peer_source_changes(
            std::collections::BTreeSet::from([encoder_endpoint]),
            runtime_now,
        );
        assert!(installed(&actor).is_empty());
        actor.expire_peer_sources(runtime_now + Duration::from_secs(10));
        assert!(installed(&actor).is_empty());
        assert!(
            actor
                .peer_ownership
                .endpoint(
                    authority_session,
                    endpoint,
                    runtime_now + Duration::from_secs(10)
                )
                .is_some()
        );
    }

    fn protected_ownership_lane(
        now: pulsebeam_runtime::time::Instant,
    ) -> impl FnMut(Box<[u8]>) -> Box<[u8]> {
        use std::num::NonZeroU64;

        use pulsebeam_link::{LinkTime, wan};

        let now = now.into_std();
        let client_key = wan::LocalIdentity::generate().unwrap();
        let server_key = wan::LocalIdentity::generate().unwrap();
        let client_pin = client_key.fingerprint();
        let server_pin = server_key.fingerprint();
        let mut links = pulsebeam_link::LinkControl::new().unwrap();
        let mut build = |role, credential, expected_peer, port| {
            wan::Driver::with_pinned_peer(
                pulsebeam_link::NetworkPeer {
                    endpoint: ([127, 0, 0, 1], port).into(),
                    role,
                    credential,
                    expected_peer,
                },
                links.reserve_network_id().unwrap(),
                NonZeroU64::MIN,
                wan::Limits {
                    packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
                    active_bindings: 1,
                    epoch_bindings: 1,
                },
                now,
                now,
            )
            .unwrap()
        };
        let (mut client, tx) = build(wan::Role::Client, client_key, server_pin, 10001);
        let (mut server, mut rx) = build(wan::Role::Server, server_key, client_pin, 10002);
        let mut pump = move || {
            let mut wire = std::collections::VecDeque::new();
            let enqueue = |wire: &mut std::collections::VecDeque<_>,
                           to: std::net::SocketAddr,
                           bytes: &[u8]| {
                wire.push_back((to, bytes.to_vec()));
                wan::SocketOutcome::Accepted { bytes: bytes.len() }
            };
            client
                .tick(now, &mut |to, bytes| enqueue(&mut wire, to, bytes))
                .unwrap();
            server
                .tick(now, &mut |to, bytes| enqueue(&mut wire, to, bytes))
                .unwrap();
            for _ in 0..64 {
                let Some((to, packet)) = wire.pop_front() else {
                    return;
                };
                let target = if to.port() == 10001 {
                    &mut server
                } else {
                    &mut client
                };
                assert!(
                    target
                        .receive(now, target.binding(), &packet, None, &mut |to, bytes| {
                            enqueue(&mut wire, to, bytes)
                        })
                        .unwrap()
                        .is_none()
                );
            }
            panic!("WAN control exchange did not quiesce");
        };
        pump();
        assert!(tx.is_ready() && rx.is_ready());
        move |bytes| {
            tx.try_send(bytes, LinkTime(u64::MAX)).unwrap();
            pump();
            rx.try_recv().unwrap()
        }
    }

    #[test]
    fn media_events_require_the_current_endpoint_and_originating_connection() {
        let mut actor = actor();
        let room_id = RoomId::new("media-fence").unwrap();
        let participant = crate::entity::fixture_participant_id();
        let stale = connection_id(1);
        let current = connection_id(2);
        for connection_id in [stale, current] {
            let address = actor.core.reserve_transport(SocketId::new(0));
            actor
                .core
                .registry
                .commit_candidate(
                    participant,
                    ProjectRoomKey::fixture(room_id),
                    address,
                    connection_id,
                    SignalingProtocol::State,
                )
                .unwrap();
        }
        let make_track = |room: RoomId, connection_id: ConnectionId| {
            crate::track::Track::data_publication(
                crate::track::TrackMeta {
                    room: crate::entity::ProjectRoomKey::fixture(room),
                    id: crate::entity::fixture_publication(
                        connection_id,
                        crate::entity::TrackKind::Data,
                        "rt/chat",
                    ),
                    origin: participant,
                    connection_id,
                    track_id: Some(crate::entity::TrackId::new("chat").unwrap()),
                },
                pulsebeam_proto::state::DataDelivery::Latest,
            )
        };
        let stale_track = make_track(room_id, stale);
        let stale_meta = stale_track.meta().clone();
        let endpoint = EndpointKey {
            room: stale_meta.room,
            participant,
        };
        let publication_id =
            crate::entity::fixture_publication(current, crate::entity::TrackKind::Data, "rt/chat");

        actor.handle_endpoint_event((stale, EndpointEvent::TrackPublished(stale_track)));
        assert!(
            actor
                .lifecycle
                .unpublish(endpoint, stale_meta.id, &actor.core.registry,)
                .is_none(),
            "a retired connection cannot add a publication"
        );

        for (origin, room) in [
            (stale, room_id),
            (current, RoomId::new("other-room").unwrap()),
        ] {
            let track = make_track(room, current);
            let wrong_endpoint = EndpointKey {
                room: track.meta().room,
                participant,
            };
            actor.handle_endpoint_event((origin, EndpointEvent::TrackPublished(track)));
            assert!(
                actor
                    .lifecycle
                    .publisher_sources(wrong_endpoint.room, participant, current)
                    .next()
                    .is_none()
            );
        }

        let track = make_track(room_id, current);
        let live_meta = track.meta().clone();
        actor.handle_endpoint_event((current, EndpointEvent::TrackPublished(track)));
        actor.handle_endpoint_event((stale, EndpointEvent::TrackUnpublished(stale_meta)));
        actor.handle_endpoint_event((stale, EndpointEvent::TrackUnpublished(live_meta)));
        assert!(
            actor
                .lifecycle
                .unpublish(endpoint, publication_id, &actor.core.registry,)
                .is_some(),
            "the replacement's publication must survive stale teardown"
        );
    }
}
