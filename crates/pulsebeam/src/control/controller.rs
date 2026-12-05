use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod capacity;
mod catalog;
mod cutoff;
mod native_service;
pub(crate) mod operator;
mod ordered_retirement;
pub(crate) mod ownership;
pub mod peer_ownership;
mod publication_retirement;
mod publisher_handoffs;
mod quic_placement;
pub(crate) mod quic_redeem;
mod regional_routing;
mod standby_egress;
mod transport_retirement;
#[cfg(feature = "sim")]
pub use standby_egress::sim::SimStandbyControl;

use super::api::creation;
use super::native::{handler::StateProtocolHandler, handoff::TransportResult};
use super::{MAX_NATIVE_SDP_BYTES, placement};
use crate::control::steering::Steering;
#[cfg(test)]
use crate::track::{SelectionPolicy, TrackSelector};
use crate::{
    control::{
        core::ControllerCore,
        fabric_bindings::PublicationDemandChanges,
        lifecycle::{TrackLifecycle, TrackLifecycleOutcome},
        negotiator::{Negotiator, NegotiatorError},
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectRoomKey, PublicationKey, RoomId},
    fabric_node::routing_port::{RoutingFact, RoutingFactMessage},
    log::{self, ConnectionEnd},
    participant::rtc_install,
    route::RoutePartition,
    route::TransportCutoffTarget,
};
use pulsebeam_core::auth::{
    AuthorizationExpiry, KeyRegistry, MAX_COMPACT_TOKEN_LEN, TokenError, VerifiedAuthorization,
    VerifiedPrincipal, authenticate_participant_token,
};
#[cfg(test)]
use pulsebeam_proto::state::CloseReason;
use pulsebeam_queue as mailbox;
use pulsebeam_rtc::LocalCandidate;
use pulsebeam_runtime::sync::oneshot;
use pulsebeam_runtime::time::Instant;

#[derive(Debug, Clone)]
pub struct ParticipantState {
    pub(crate) selection: super::sdp::Selection,
    pub room_id: Option<RoomId>,
    pub participant_id: ParticipantId,
    pub connection_id: ConnectionId,
    pub old_connection_id: Option<ConnectionId>,
    pub authorization: Option<AuthorizationLease>,
    pub profile: SignalingProtocol,
    pub rtp_capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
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

impl OwnershipMode {
    fn receipt_trust(
        self,
        entropy: &mut pulsebeam_runtime::rand::Rng,
    ) -> Option<ownership::receipt::Authority> {
        match self {
            Self::Unavailable => None,
            Self::Standalone => Some(ownership::receipt::Authority::Local(Box::new(
                ownership::receipt::StandaloneTrust::new(entropy),
            ))),
        }
    }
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

    fn is_expired_at(&self, wall_now: SystemTime) -> bool {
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

    fn replacing(
        &self,
        authorization: VerifiedAuthorization,
        wall_now: SystemTime,
        runtime_now: pulsebeam_runtime::time::Instant,
    ) -> Result<Self, ControllerError> {
        if !self.matches_identity(&authorization) {
            return Err(ControllerError::AuthorizationRejected);
        }
        let mut next = Self::from_verified(authorization, wall_now, runtime_now)
            .map_err(|_| ControllerError::AuthorizationExpired)?;
        next.revision = self
            .revision
            .checked_add(1)
            .ok_or(ControllerError::ServiceUnavailable)?;
        Ok(next)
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

#[derive(Debug, derive_more::From)]
pub enum ControllerCommand {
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
    PeerOwnership(peer_ownership::Command),
    PublisherHandoff(PublisherHandoffCommand),
    StandbyControl(StandbyControlCommand),
    CreateParticipant(
        CreateParticipant,
        oneshot::Sender<Result<CreateParticipantReply, ControllerError>>,
    ),
    DeleteParticipant(DeleteParticipant),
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
    PatchParticipant(
        PatchParticipant,
        oneshot::Sender<Result<PatchParticipantReply, ControllerError>>,
    ),
}

pub struct AdmissionCommand(AdmissionAction);

enum AdmissionAction {
    Issue(Box<IssueOwnershipCommand>),
    IssueQuic(Box<IssueQuicCommand>),
    RedeemQuic(Box<quic_redeem::Command>),
    Create(Box<OwnedCreateCommand>),
}

struct IssueOwnershipCommand {
    principal: VerifiedPrincipal,
    room: Option<RoomId>,
    reply: oneshot::Sender<Result<ownership::Proof, ControllerError>>,
}

struct IssueQuicCommand {
    principal: VerifiedPrincipal,
    room: Option<RoomId>,
    continuation: Option<QuicContinuation>,
    reply: oneshot::Sender<Result<QuicAdmission, ControllerError>>,
}

pub(crate) struct QuicContinuation {
    pub proof: ownership::Proof,
    pub successor: Vec<u8>,
}

pub(crate) struct QuicAdmission {
    pub proof: ownership::Proof,
    pub host: String,
    pub port: u16,
    pub valid_for_ms: u32,
    pub initial_dcid: pulsebeam_agent_quic::quiche_edge::dispatch::PlacementCid,
    bootstrap: crate::quic_routes::BootstrapId,
    new_lease: bool,
}

struct OwnedCreateCommand {
    message: CreateParticipant,
    attempt: OwnershipAttempt,
    reply: OwnedReply,
}

impl std::fmt::Debug for AdmissionCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AdmissionCommand([redacted])")
    }
}

impl AdmissionCommand {
    pub(crate) fn redeem_quic(command: quic_redeem::Command) -> Self {
        Self(AdmissionAction::RedeemQuic(Box::new(command)))
    }

    pub(crate) fn issue(
        principal: VerifiedPrincipal,
        room: Option<RoomId>,
        reply: oneshot::Sender<Result<ownership::Proof, ControllerError>>,
    ) -> Self {
        Self(AdmissionAction::Issue(Box::new(IssueOwnershipCommand {
            principal,
            room,
            reply,
        })))
    }

    pub(crate) fn issue_quic(
        principal: VerifiedPrincipal,
        room: Option<RoomId>,
        continuation: Option<QuicContinuation>,
        reply: oneshot::Sender<Result<QuicAdmission, ControllerError>>,
    ) -> Self {
        Self(AdmissionAction::IssueQuic(Box::new(IssueQuicCommand {
            principal,
            room,
            continuation,
            reply,
        })))
    }

    pub(crate) fn create(
        message: CreateParticipant,
        proof: ownership::Proof,
        sequence: std::num::NonZeroU64,
        location: axum::http::HeaderValue,
        binding: ownership::RequestBinding,
        successor_receipt: Option<Vec<u8>>,
        reply: OwnedReply,
    ) -> Self {
        Self(AdmissionAction::Create(Box::new(OwnedCreateCommand {
            message,
            attempt: OwnershipAttempt {
                proof,
                sequence,
                binding,
                location,
                successor_receipt,
            },
            reply,
        })))
    }
}

#[derive(Debug)]
pub struct CreateParticipant {
    pub state: ParticipantState,
    pub offer: String,
}

#[derive(Debug)]
pub struct CreateParticipantReply {
    pub answer: String,
}

#[derive(Debug)]
pub struct DeleteParticipant {
    pub room_id: RoomId,
    pub participant_id: ParticipantId,
    pub connection_id: ConnectionId,
    pub profile: SignalingProtocol,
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

#[derive(Debug)]
pub struct PatchParticipant {
    pub state: ParticipantState,
    pub offer: String,
}

#[derive(Debug)]
pub struct PatchParticipantReply {
    pub answer: String,
}

#[derive(thiserror::Error, Debug)]
pub enum ControllerError {
    #[error("sdp offer is rejected: {0}")]
    OfferRejected(#[from] NegotiatorError),
    #[error("server is busy, please try again later.")]
    ServiceUnavailable,
    #[error("node connection limit reached")]
    ConnectionCapacity,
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

const SHARD_LOAD_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SHARD_EVENT_BUDGET: usize = 1_024;
const API_COMMAND_BUDGET: usize = 16;
const SHARD_UPDATE_EGRESS_BUDGET: usize = 64;
const PENDING_NATIVE_DELETE_BYTES: usize = 64 * 1024;
const NATIVE_DELETE_TIMEOUT: Duration = Duration::from_secs(30);
type MaterializationCutoffs = arrayvec::ArrayVec<oneshot::Sender<()>, 4>;

enum NativeCutoffReceipt {
    Shard(oneshot::Receiver<()>),
    Ordered {
        target: crate::fabric_node::fabric_owner::worker_media::ShardDataReady,
        applied: oneshot::Receiver<crate::fabric_node::fabric_owner::worker_media::ShardDataReady>,
    },
}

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

enum MaterializationRequest {
    Rtc(rtc_install::Request),
    Quic(
        crate::native_quic::owner::InstallPort,
        Box<crate::native_quic::owner::Install>,
    ),
}

struct PendingMaterialization {
    native: Option<StateProtocolHandler>,
    shard: RoutePartition,
    request: Option<MaterializationRequest>,
    ack: Option<oneshot::Receiver<bool>>,
    participant: ParticipantId,
    claim: ownership::ClaimRank,
    authorization: Option<AuthorizationLease>,
    profile: SignalingProtocol,
    transport: crate::route::NodeTransportAddress,
    scope: crate::entity::ConnectionScope,
    answer: String,
    whep_bindings: super::sdp::MediaTracks<(ProjectRoomKey, crate::entity::PublicationKey)>,
    owned: Option<OwnedMaterialization>,
}

struct OwnedMaterialization {
    ticket: ownership::Ticket,
    image: Vec<u8>,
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
    proof: ownership::Proof,
    sequence: std::num::NonZeroU64,
    binding: ownership::RequestBinding,
    location: axum::http::HeaderValue,
    successor_receipt: Option<Vec<u8>>,
}

struct RtcAdmissionProjection<'a> {
    location: &'a axum::http::HeaderValue,
    capabilities: Option<&'a pulsebeam_proto::state::RtpCapabilities>,
}

impl RtcAdmissionProjection<'_> {
    fn validate<'a>(
        &'a self,
        pending: &'a PendingMaterialization,
    ) -> Result<creation::PreparedCreation<'a>, OwnedAdmissionError> {
        let response = if pending.profile == SignalingProtocol::State {
            let Some(capabilities) = self.capabilities else {
                pulsebeam_runtime::fatal!("prepared native creation lost protocol capabilities");
            };
            let Some(lease) = pending.authorization.as_ref() else {
                pulsebeam_runtime::fatal!("owned creation lost verified authorization");
            };
            creation::CreationResponse::native(
                self.location,
                &lease.authority,
                pending.connection_id(),
                capabilities,
                &pending.answer,
            )
        } else {
            creation::CreationResponse::sdp(self.location, &pending.answer)
        };
        response.validate().map_err(OwnedAdmissionError::Image)
    }
}

enum AdmissionProjection<'a> {
    Rtc(RtcAdmissionProjection<'a>),
    Quic,
}

enum PreparedAdmission<'a> {
    Rtc(creation::PreparedCreation<'a>),
    Quic(Vec<u8>),
}

impl AdmissionProjection<'_> {
    fn validate<'a>(
        &'a self,
        pending: &'a PendingMaterialization,
    ) -> Result<PreparedAdmission<'a>, OwnedAdmissionError> {
        match self {
            Self::Rtc(projection) => projection.validate(pending).map(PreparedAdmission::Rtc),
            Self::Quic => {
                use pulsebeam_agent_quic::records::{Accepted, encode_admit_result};
                use pulsebeam_proto::prelude::Message;
                let capabilities = pending
                    .native
                    .as_ref()
                    .and_then(StateProtocolHandler::rtp_capabilities)
                    .map(Message::encode_to_vec)
                    .unwrap_or_default();
                let result = Accepted {
                    fabric: pulsebeam_agent_quic::data_bindings::FabricOffer::CURRENT
                        .with_data_record_dd(),
                    connection: *pending.connection_id().as_bytes(),
                    participant: pending.participant.as_str(),
                    room: pending.scope.room.as_ref().map(RoomId::as_str),
                    capabilities: &capabilities,
                };
                encode_admit_result(Ok(result))
                    .map(PreparedAdmission::Quic)
                    .map_err(|_| ControllerError::ServiceUnavailable.into())
            }
        }
    }
}

struct AttemptKey {
    proof: ownership::Proof,
    sequence: std::num::NonZeroU64,
    binding: ownership::RequestBinding,
    successor_receipt: Option<Vec<u8>>,
}

enum OwnedPreparation {
    Start(ownership::Ticket, Box<PendingMaterialization>),
    Pending(ownership::Ticket),
    Replay(ownership::Ticket),
}

#[derive(Debug)]
pub(crate) enum OwnedAdmissionError {
    Request(ControllerError),
    Authority(ownership::Error),
    Image(creation::Error),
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

struct RtcInstall {
    activation: Option<rtc_install::Activation>,
    receipt: oneshot::Receiver<rtc_install::Receipt>,
    applied: Option<Option<rtc_install::Receipt>>,
}

impl RtcInstall {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.applied.is_some() {
            return Poll::Ready(());
        }
        Pin::new(&mut self.receipt).poll(cx).map(|result| {
            self.applied = Some(result.ok());
        })
    }

    fn is_ready(&mut self) -> bool {
        use oneshot::error::TryRecvError::*;
        if self.applied.is_none() {
            self.applied = match self.receipt.try_recv() {
                Ok(receipt) => Some(Some(receipt)),
                Err(Closed) => Some(None),
                Err(Empty) => None,
            };
        }
        self.applied.is_some()
    }
}

struct RtcPredecessorBarrier {
    endpoint: EndpointKey,
    target: TransportCutoffTarget,
    drained: Option<bool>,
    phase: RtcReplacementPhase,
}

enum RtcReplacementPhase {
    Preparing,
    Draining,
    Activating,
}

struct MaterializationWork {
    pending: PendingMaterialization,
    reply: MaterializationReply,
    ack: oneshot::Receiver<bool>,
    rtc_install: Option<RtcInstall>,
    ready: Option<bool>,
    awaiting_predecessor_cutoff: bool,
    rtc_barrier: Option<RtcPredecessorBarrier>,
    superseded: bool,
    cutoffs: MaterializationCutoffs,
    started: pulsebeam_runtime::time::Instant,
}

impl MaterializationWork {
    fn matches_native(
        &self,
        authorization: &VerifiedAuthorization,
        connection: ConnectionId,
    ) -> bool {
        let pending = &self.pending;
        pending.endpoint() == endpoint_for_authorization(authorization)
            && pending.connection_id() == connection
            && pending.profile == SignalingProtocol::State
            && pending
                .authorization
                .as_ref()
                .is_some_and(|lease| lease.matches_identity(authorization))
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

const MAX_PENDING_RENEWALS: usize = 32;

struct RenewalResult {
    participant: ParticipantId,
    connection_id: ConnectionId,
    request: std::num::NonZeroU64,
    expected_revision: u64,
    verified: Option<VerifiedAuthorization>,
}

type PublisherAnchorSample<T> = (
    T,
    oneshot::Receiver<Option<crate::route::publication::PublisherPosition>>,
);

type OwnedReply = oneshot::Sender<Result<creation::Delivery, super::api::ProblemResponse>>;

struct OwnedWaiter {
    reply: OwnedReply,
    permit: pulsebeam_runtime::sync::OwnedSemaphorePermit,
}

type OwnedReplies = arrayvec::ArrayVec<OwnedWaiter, { ownership::MAX_WAITERS }>;

enum MaterializationReply {
    Create(oneshot::Sender<Result<CreateParticipantReply, ControllerError>>),
    Patch(oneshot::Sender<Result<PatchParticipantReply, ControllerError>>),
    Owned(Box<OwnedReplies>),
    Quic(
        quic_redeem::Reply,
        pulsebeam_runtime::sync::OwnedSemaphorePermit,
    ),
}

impl MaterializationReply {
    fn owned(reply: OwnedWaiter) -> Self {
        let mut replies = OwnedReplies::new();
        replies.push(reply);
        Self::Owned(Box::new(replies))
    }
}

struct NativeService {
    handler: StateProtocolHandler,
    deadline: Option<pulsebeam_runtime::time::Instant>,
}

struct NativeReadyLane {
    tx: mailbox::Sender<ConnectionId>,
    rx: mailbox::Receiver<ConnectionId>,
}

impl NativeReadyLane {
    fn new() -> Self {
        let (tx, rx) = mailbox::bounded(const { std::num::NonZeroUsize::new(16_384).unwrap() });
        Self { tx, rx }
    }
}

mod fabric_runtime;
use fabric_runtime::PeerTurn;
pub(crate) use fabric_runtime::{FabricRuntime, PeerNetwork};

pub struct ControllerActor<'fabric> {
    network: &'fabric mut PeerNetwork,
    pub(super) peer: &'fabric mut super::peer_io::PeerIo,
    fabric_workers: Option<super::fabric_workers::FabricWorkers>,
    core: ControllerCore,
    rtc_admissions: Option<placement::Admissions>,
    rtc_installs: Vec<rtc_install::Port>,
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    admission_placement: Option<crate::node::AdmissionPlacement>,
    negotiator: Negotiator,
    clock: crate::clock::WallAnchor,
    cluster_id: u16,
    node_id: u16,
    egress_ready: bool,
    lifecycle: TrackLifecycle,
    authorization_expiries: BTreeSet<AuthorizationExpiryWork>,
    key_registry: Option<KeyRegistry>,
    renewal_tx: pulsebeam_runtime::sync::mpsc::Sender<RenewalResult>,
    renewal_rx: pulsebeam_runtime::sync::mpsc::Receiver<RenewalResult>,
    renewals_inflight: usize,
    deletion_tx: pulsebeam_runtime::sync::mpsc::Sender<NativeDeletionCompletion>,
    deletion_rx: pulsebeam_runtime::sync::mpsc::Receiver<NativeDeletionCompletion>,
    deletion_bytes: usize,
    ownership: ownership::Authority,
    quic_placements: quic_placement::Placements,
    quic_authority: Option<(String, u16)>,
    quic_routes: Option<crate::quic_routes::QuicRoutes>,
    quic_bootstraps: Vec<crate::socket_ingress::SocketAddress>,
    ownership_entropy: pulsebeam_runtime::rand::Rng,
    standby_outbox: standby_egress::Outbox,
    delivery_budget: creation::DeliveryBudget,
    steering: Option<Box<dyn Steering>>,
    max_connections: Option<std::num::NonZeroUsize>,
    materializations: VecDeque<MaterializationWork>,
    rtc_settlements:
        std::collections::HashMap<EndpointKey, oneshot::Receiver<TransportCutoffTarget>>,
    retiring_transports: transport_retirement::RetiringTransports,
    ordered_holders: ordered_retirement::OrderedReceiverHolds,
    publication_holders: publication_retirement::PublicationHolders,
    native_connections: std::collections::HashMap<ConnectionId, NativeService>,
    // Removed from the live registry but still retaining a terminal transport.
    retiring_native: std::collections::HashMap<ConnectionId, native_service::RetiringNative>,
    source_watches: native_service::NativeSourceWatches,
    data_branches: super::native::DataBranchIds,
    catalog: catalog::CatalogRuntime,
    native_ready: Option<NativeReadyLane>,
    native_deadlines: BTreeSet<(pulsebeam_runtime::time::Instant, ConnectionId)>,
}

impl<'fabric> ControllerActor<'fabric> {
    pub(crate) fn for_edge(
        ownership_entropy: pulsebeam_runtime::rand::Rng,
        candidates: Vec<LocalCandidate>,
        fabric: &'fabric mut FabricRuntime,
    ) -> Self {
        let (network, peer) = fabric.parts();
        let shard_count = peer.updates.len();
        let core = ControllerCore::with_shards(shard_count);
        let lifecycle = TrackLifecycle::new(peer.sequence.clone());
        let native_ready = Some(NativeReadyLane::new());
        let (renewal_tx, renewal_rx) = pulsebeam_runtime::sync::mpsc::channel(MAX_PENDING_RENEWALS);
        let (deletion_tx, deletion_rx) = pulsebeam_runtime::sync::mpsc::channel(API_COMMAND_BUDGET);
        Self {
            peer,
            fabric_workers: None,
            core,
            rtc_admissions: None,
            rtc_installs: Vec::new(),
            #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
            admission_placement: None,
            negotiator: Negotiator::new(candidates),
            clock: crate::clock::WallAnchor::from(pulsebeam_runtime::net::ReceiveTime::now()),
            cluster_id: 0,
            node_id: 0,
            egress_ready: false,
            lifecycle,
            authorization_expiries: BTreeSet::new(),
            key_registry: None,
            renewal_tx,
            renewal_rx,
            renewals_inflight: 0,
            deletion_tx,
            deletion_rx,
            deletion_bytes: 0,
            ownership: ownership::Authority::default(),
            quic_placements: quic_placement::Placements::default(),
            quic_authority: None,
            quic_routes: None,
            quic_bootstraps: Vec::new(),
            network,
            ownership_entropy,
            standby_outbox: standby_egress::Outbox::default(),
            delivery_budget: creation::DeliveryBudget::new(),
            steering: None,
            max_connections: None,
            materializations: VecDeque::new(),
            rtc_settlements: std::collections::HashMap::new(),
            retiring_transports: transport_retirement::RetiringTransports::new(shard_count),
            ordered_holders: ordered_retirement::OrderedReceiverHolds::default(),
            publication_holders: publication_retirement::PublicationHolders::default(),
            native_connections: std::collections::HashMap::new(),
            retiring_native: std::collections::HashMap::new(),
            source_watches: Default::default(),
            data_branches: super::native::DataBranchIds::default(),
            catalog: catalog::CatalogRuntime::default(),
            native_ready,
            native_deadlines: BTreeSet::new(),
        }
    }

    fn native_ready_tx(&self) -> mailbox::Sender<ConnectionId> {
        self.native_ready
            .as_ref()
            .unwrap_or_else(|| {
                pulsebeam_runtime::fatal!("native readiness requires edge authority")
            })
            .tx
            .clone()
    }

    pub(crate) fn set_ice_aliases(&mut self, aliases: crate::ice_aliases::IceAliases) {
        self.core.set_ice_aliases(aliases);
    }

    pub(crate) fn set_max_connections(&mut self, limit: Option<std::num::NonZeroUsize>) {
        self.max_connections = limit;
    }

    fn check_connection_capacity(&self) -> Result<(), ControllerError> {
        // The actor owns all three stores. Prepared work is enqueued or rolled
        // back before handling another admission; a successful commit moves its
        // unit to the registry without charging it twice.
        if capacity::allows_connection(
            self.max_connections.map(std::num::NonZeroUsize::get),
            self.core.registry.connection_count(),
            self.materializations.len(),
            self.retiring_transports.reserved_count(),
        ) {
            Ok(())
        } else {
            Err(ControllerError::ConnectionCapacity)
        }
    }

    pub(crate) fn set_quic_authority(
        &mut self,
        authority: Option<(String, u16)>,
        routes: crate::quic_routes::QuicRoutes,
        bootstraps: Vec<crate::socket_ingress::SocketAddress>,
    ) {
        self.quic_authority = authority;
        self.quic_routes = Some(routes);
        self.quic_bootstraps = bootstraps;
    }

    #[cfg(test)]
    fn set_ownership_mode(&mut self, mode: OwnershipMode) {
        self.network.receipt_trust = mode.receipt_trust(&mut self.ownership_entropy);
    }

    pub(crate) fn set_rtc_admissions(
        &mut self,
        registrar: pulsebeam_runtime::rt::RunnableRegistrar,
        workers: Vec<usize>,
        installs: Vec<rtc_install::Port>,
    ) {
        self.rtc_admissions = Some(placement::Admissions::new(registrar, workers));
        self.rtc_installs = installs;
    }

    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    pub(crate) fn set_admission_placement(
        &mut self,
        placement: Option<crate::node::AdmissionPlacement>,
    ) {
        self.admission_placement = placement;
    }

    pub(crate) fn set_key_registry(&mut self, registry: Option<KeyRegistry>) {
        self.key_registry = registry;
    }

    pub(crate) fn set_steering(&mut self, steering: Option<Box<dyn Steering>>) {
        self.steering = steering;
    }

    fn pin_socket_affinity(
        &mut self,
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        shard: u16,
    ) {
        let Some(steering) = self.steering.as_mut() else {
            return;
        };
        steering.pin_socket_affinity(source, destination, shard);
    }

    async fn begin_shutdown(&mut self) {
        // Already-issued installs still own cleanup obligations, but must never
        // publish a new incarnation after the admission lane is closed.
        for work in &mut self.materializations {
            work.superseded = true;
        }
        #[expect(
            clippy::needless_collect,
            reason = "termination mutates the registry being snapshotted"
        )]
        let live: Vec<_> = self.core.registry.connections().cloned().collect();
        for (index, meta) in live.into_iter().enumerate() {
            if index != 0 && index % API_COMMAND_BUDGET == 0 {
                pulsebeam_runtime::task::yield_now().await;
            }
            self.terminate_incarnation(meta.participant_id(), meta, true, ConnectionEnd::Shutdown);
        }
    }

    fn shutdown_drained(&self) -> bool {
        self.materializations.is_empty()
            && self.rtc_settlements.is_empty()
            && self.retiring_native.is_empty()
            && self.retiring_transports.reserved_count() == 0
            && self.deletion_bytes == 0
            && self.ownership.next_retirement().is_none()
    }

    fn tick(
        &mut self,
        command_rx: Option<&mut mailbox::Receiver<ControllerCommand>>,
        shard_event_rx: &mut mailbox::Receiver<RoutingFactMessage>,
        maintenance_due: bool,
    ) {
        let started = pulsebeam_runtime::time::Instant::now();
        for _ in 0..API_COMMAND_BUDGET {
            let Ok(bytes) = self.deletion_rx.try_recv() else {
                break;
            };
            self.release_deletion(bytes);
        }
        self.quic_placements.expire(started, API_COMMAND_BUDGET);
        self.expire_authorizations(started, SystemTime::now());
        PeerTurn::Edge(self).advance(started);
        self.advance_materializations();
        self.peer.reap_links();
        let mut shard_events: usize = 0;
        for _ in 0..SHARD_EVENT_BUDGET {
            let Ok(event) = shard_event_rx.try_recv() else {
                break;
            };
            shard_events = shard_events.saturating_add(1);
            self.handle_shard_event(event);
        }
        self.record_budget_hit("shard_events", shard_events, SHARD_EVENT_BUDGET);

        if maintenance_due {
            self.ownership.expire(started, API_COMMAND_BUDGET);
        }

        if let Some(command_rx) = command_rx {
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
        }

        self.service_native_connections();
        let mut catalog = std::mem::take(&mut self.catalog);
        catalog.service(self);
        self.catalog = catalog;
        self.advance_incarnation_cutoffs();
        self.egress_ready = self.flush_update_backlogs();
        self.flush_worker_media();
        metrics::histogram!("control_tick_us").record(started.elapsed().as_micros() as f64);
    }

    fn process_command(&mut self, command: ControllerCommand) -> Option<RequiredAction> {
        match command {
            ControllerCommand::InspectMediaProtection {
                room,
                publication,
                reply,
            } => {
                let protected = self
                    .network
                    .regional_routing
                    .as_ref()
                    .is_some_and(|routing| {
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
                let drained = self
                    .network
                    .regional_routing
                    .take()
                    .is_some_and(|mut routing| {
                        let result = routing.drain_media_relay(
                            self,
                            room,
                            publication,
                            crate::cluster::mesh::Member { node, generation },
                            Instant::now(),
                        );
                        self.network.regional_routing = Some(routing);
                        result
                    });
                let _ = reply.send(drained);
                None
            }
            ControllerCommand::Admission(command) => {
                self.process_admission(command, SystemTime::now());
                None
            }
            ControllerCommand::PeerOwnership(command) => {
                self.process_peer_ownership(command);
                None
            }
            ControllerCommand::CreateParticipant(message, reply) => {
                if self.materializations_full() {
                    let _ = reply.send(Err(ControllerError::ServiceUnavailable));
                    return None;
                }
                match self.begin_create_participant(message.state, message.offer) {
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
            ControllerCommand::DeleteParticipant(message) => {
                if self
                    .core
                    .registry
                    .get_incarnation(message.participant_id, message.connection_id)
                    .is_some_and(|meta| {
                        meta.scope.room == Some(message.room_id) && meta.profile == message.profile
                    })
                {
                    self.remove_incarnation(message.participant_id, message.connection_id);
                }
                None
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
            ControllerCommand::PatchParticipant(message, reply) => {
                if self.materializations_full() {
                    let _ = reply.send(Err(ControllerError::ServiceUnavailable));
                    return None;
                }
                match self.begin_patch_participant(message.state, message.offer) {
                    Ok(pending) => Some(RequiredAction::Materialize {
                        pending,
                        reply: MaterializationReply::Patch(reply),
                    }),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        None
                    }
                }
            }
        }
    }

    fn process_admission(&mut self, command: AdmissionCommand, wall_now: SystemTime) {
        match command.0 {
            AdmissionAction::Issue(command) => {
                let IssueOwnershipCommand {
                    principal,
                    room,
                    reply,
                } = *command;
                if !reply.is_closed() {
                    let result = self.issue_ownership(&principal, room, wall_now);
                    let _ = reply.send(result);
                }
            }
            AdmissionAction::IssueQuic(command) => {
                let IssueQuicCommand {
                    principal,
                    room,
                    continuation,
                    reply,
                } = *command;
                if !reply.is_closed() {
                    let result = self.issue_quic_placement(principal, room, continuation, wall_now);
                    if let Err(Ok(issuance)) = reply.send(result) {
                        if let Some(routes) = &self.quic_routes {
                            routes.withdraw_placement(issuance.initial_dcid, issuance.bootstrap);
                        }
                        if issuance.new_lease {
                            self.quic_placements
                                .take(issuance.proof, issuance.bootstrap);
                        }
                    }
                }
            }
            AdmissionAction::RedeemQuic(command) => self.submit_quic_redeem(*command, wall_now),
            AdmissionAction::Create(command) => {
                let OwnedCreateCommand {
                    message,
                    attempt,
                    reply,
                } = *command;
                if !reply.is_closed()
                    && let Err((reply, error)) =
                        self.submit_owned_create(message, attempt, reply, wall_now)
                {
                    let _ = reply.send(Err(error.into()));
                }
            }
        }
    }

    fn issue_ownership(
        &mut self,
        principal: &VerifiedPrincipal,
        room: Option<RoomId>,
        wall_now: SystemTime,
    ) -> Result<ownership::Proof, ControllerError> {
        self.issue_ownership_for(principal, room, wall_now, ownership::Carrier::Rtc)
    }

    fn issue_ownership_for(
        &mut self,
        principal: &VerifiedPrincipal,
        room: Option<RoomId>,
        wall_now: SystemTime,
        carrier: ownership::Carrier,
    ) -> Result<ownership::Proof, ControllerError> {
        if !self
            .network
            .receipt_trust
            .as_ref()
            .is_some_and(ownership::receipt::Authority::ready)
        {
            return Err(ControllerError::ServiceUnavailable);
        }
        let unix_now = wall_now
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        if principal.expiry().is_expired_at(unix_now.as_secs()) {
            return Err(ControllerError::AuthorizationExpired);
        }
        let key = ownership::PrincipalKey::from_principal(principal, room);
        let now = pulsebeam_runtime::time::Instant::now();
        match (room, carrier) {
            (None, _) => {
                self.ownership
                    .issue_roomless(key, carrier, now, &mut self.ownership_entropy)
            }
            (Some(_), ownership::Carrier::Rtc) => {
                self.ownership.issue(key, now, &mut self.ownership_entropy)
            }
            (Some(_), ownership::Carrier::Quic) => {
                self.ownership
                    .issue_for(key, carrier, now, &mut self.ownership_entropy)
            }
        }
        .map_err(|_| ControllerError::ServiceUnavailable)
    }

    fn issue_quic_placement(
        &mut self,
        principal: VerifiedPrincipal,
        room: Option<RoomId>,
        continuation: Option<QuicContinuation>,
        wall_now: SystemTime,
    ) -> Result<QuicAdmission, ControllerError> {
        let (host, port) = self
            .quic_authority
            .clone()
            .ok_or(ControllerError::ServiceUnavailable)?;
        let verified = principal
            .clone()
            .authorize_presence(room)
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        let scope = crate::entity::ConnectionScope {
            project: verified.project_id,
            room,
        };
        let endpoints = self.quic_bootstraps.len();
        let now = Instant::now();
        let routes = self
            .quic_routes
            .clone()
            .ok_or(ControllerError::ServiceUnavailable)?;
        let initial_dcid = pulsebeam_agent_quic::quiche_edge::dispatch::mint_placement()
            .map_err(|_| ControllerError::ServiceUnavailable)?;
        let connection = scope
            .endpoint(verified.participant_id)
            .and_then(|endpoint| self.reserved_handoff_connection(endpoint))
            .unwrap_or_default();
        let (proof, successor) = if let Some(QuicContinuation { proof, successor }) = continuation {
            let key = ownership::PrincipalKey::from_verified(&verified);
            if !self
                .ownership
                .can_continue(&key, proof, ownership::Carrier::Quic, now)
                || self
                    .successor_rank(
                        &successor,
                        scope.endpoint(verified.participant_id),
                        connection,
                        wall_now,
                    )
                    .is_err()
                || verified.expiry.is_expired_at(
                    wall_now
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                )
            {
                return Err(ControllerError::AuthorizationRejected);
            }
            (proof, Some(successor))
        } else {
            if !self.quic_placements.has_capacity(endpoints) {
                return Err(ControllerError::ServiceUnavailable);
            }
            (
                self.issue_ownership_for(&principal, room, wall_now, ownership::Carrier::Quic)?,
                None,
            )
        };
        let (bootstrap, new_lease) = self.quic_placements.issue(
            proof,
            quic_placement::Lease {
                target: quic_placement::Target {
                    scope,
                    participant: verified.participant_id,
                },
                connection,
                successor,
            },
            endpoints,
            now,
            |endpoint, bootstrap, expires| {
                self.quic_bootstraps
                    .get(endpoint.index())
                    .is_some_and(|port| {
                        routes.insert_placement(initial_dcid, port.clone(), bootstrap, expires, now)
                    })
            },
        )?;
        Ok(QuicAdmission {
            proof,
            host,
            port,
            valid_for_ms: quic_placement::VALID_FOR_MS,
            initial_dcid,
            bootstrap,
            new_lease,
        })
    }

    fn submit_owned_create(
        &mut self,
        message: CreateParticipant,
        attempt: OwnershipAttempt,
        reply: OwnedReply,
        wall_now: SystemTime,
    ) -> Result<ownership::Ticket, (OwnedReply, OwnedAdmissionError)> {
        self.prune_owned_waiters();
        let Some(permit) = self.delivery_budget.reserve() else {
            return Err((reply, ControllerError::ServiceUnavailable.into()));
        };
        let waiter = OwnedWaiter { reply, permit };
        let prepared = match self.begin_owned_create(message, attempt, wall_now) {
            Ok(prepared) => prepared,
            Err(error) => return Err((waiter.reply, error)),
        };
        match prepared {
            OwnedPreparation::Start(ticket, pending) => {
                self.start_materialization(RequiredAction::Materialize {
                    pending: *pending,
                    reply: MaterializationReply::owned(waiter),
                });
                Ok(ticket)
            }
            OwnedPreparation::Pending(ticket) => {
                self.attach_owned_waiter(&ticket, waiter)
                    .map_err(|(waiter, error)| (waiter.reply, error.into()))?;
                Ok(ticket)
            }
            OwnedPreparation::Replay(ticket) => {
                let bytes = match self
                    .ownership
                    .result(&ticket, pulsebeam_runtime::time::Instant::now())
                {
                    Ok(bytes) => bytes,
                    Err(error) => return Err((waiter.reply, error.into())),
                };
                let _ = waiter
                    .reply
                    .send(Ok(creation::Delivery::new(bytes, waiter.permit)));
                Ok(ticket)
            }
        }
    }

    fn begin_owned_create(
        &mut self,
        message: CreateParticipant,
        attempt: OwnershipAttempt,
        wall_now: SystemTime,
    ) -> Result<OwnedPreparation, OwnedAdmissionError> {
        let OwnershipAttempt {
            proof,
            sequence,
            binding,
            successor_receipt,
            location,
        } = attempt;
        let CreateParticipant { mut state, offer } = message;
        let location = match state
            .authorization
            .as_ref()
            .and_then(|lease| {
                lease.authority.room_id.map(|room| EndpointKey {
                    room: ProjectRoomKey {
                        project: lease.authority.project_id,
                        room,
                    },
                    participant: lease.authority.participant_id,
                })
            })
            .and_then(|endpoint| self.reserved_handoff_connection(endpoint))
        {
            Some(connection) => {
                let suffix = format!("/{}", state.connection_id);
                let prefix = location
                    .to_str()
                    .ok()
                    .and_then(|location| location.strip_suffix(&suffix))
                    .ok_or(ControllerError::ServiceUnavailable)?;
                let location = axum::http::HeaderValue::from_str(&format!("{prefix}/{connection}"))
                    .map_err(|_| ControllerError::ServiceUnavailable)?;
                state.connection_id = connection;
                location
            }
            None => location,
        };
        let capabilities = state.rtp_capabilities.clone();
        let project = AdmissionProjection::Rtc(RtcAdmissionProjection {
            location: &location,
            capabilities: capabilities.as_ref(),
        });
        let attempt = AttemptKey {
            proof,
            sequence,
            binding,
            successor_receipt,
        };
        self.prepare_owned_attempt(
            state,
            attempt,
            wall_now,
            |actor, state| actor.begin_create_participant(state, offer),
            &project,
        )
    }

    fn prepare_owned_attempt(
        &mut self,
        state: ParticipantState,
        attempt: AttemptKey,
        wall_now: SystemTime,
        materialize: impl FnOnce(
            &mut Self,
            ParticipantState,
        ) -> Result<PendingMaterialization, ControllerError>,
        project: &AdmissionProjection<'_>,
    ) -> Result<OwnedPreparation, OwnedAdmissionError> {
        if !self
            .network
            .receipt_trust
            .as_ref()
            .is_some_and(ownership::receipt::Authority::ready)
        {
            return Err(ControllerError::ServiceUnavailable.into());
        }
        let lease = state
            .authorization
            .as_ref()
            .ok_or(ControllerError::AuthorizationRejected)?;
        if !lease.matches_participant(state.room_id, state.participant_id)
            || !lease.allows_current_room()
        {
            return Err(ControllerError::AuthorizationRejected.into());
        }
        if lease.is_expired_at(wall_now) {
            return Err(ControllerError::AuthorizationExpired.into());
        }
        let principal = ownership::PrincipalKey::from_verified(&lease.authority);
        let principal = if state.room_id.is_none() {
            principal.roomless(attempt.proof)
        } else {
            principal
        };
        let now = pulsebeam_runtime::time::Instant::now();
        let AttemptKey {
            proof,
            sequence,
            binding,
            successor_receipt,
        } = attempt;
        let preview = self
            .ownership
            .preview(&principal, proof, sequence, binding, now)?;
        if !matches!(preview, ownership::Admission::Start(_)) {
            return match self
                .ownership
                .begin(&principal, proof, sequence, binding, now)?
            {
                ownership::Admission::Pending(ticket) => Ok(OwnedPreparation::Pending(ticket)),
                ownership::Admission::Replay(ticket) => Ok(OwnedPreparation::Replay(ticket)),
                ownership::Admission::Start(_) => {
                    pulsebeam_runtime::fatal!("ownership preview changed without a transition")
                }
            };
        }
        let endpoint = lease.authority.room_id.map(|room| EndpointKey {
            room: ProjectRoomKey {
                project: lease.authority.project_id,
                room,
            },
            participant: lease.authority.participant_id,
        });
        let claim = if let Some(proof) = successor_receipt.as_deref() {
            self.successor_rank(proof, endpoint, state.connection_id, wall_now)?
        } else {
            ownership::ClaimRank::root(state.connection_id)
        };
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
                (work.awaiting_predecessor_cutoff
                    || work.rtc_barrier.as_ref().is_some_and(|barrier| {
                        !matches!(barrier.phase, RtcReplacementPhase::Preparing)
                    }))
                    && work.pending.endpoint() == Some(endpoint)
            })
        }) {
            return Err(ownership::Error::QuiescencePending.into());
        }
        if self.materializations_full() || self.materializations.try_reserve(1).is_err() {
            return Err(ControllerError::ServiceUnavailable.into());
        }
        self.ownership.reserve_binding(&principal)?;
        let mut pending = materialize(self, state)?;
        pending.claim = claim;
        let prepared = match project.validate(&pending) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.discard_materialization(pending, MaterializationCutoffs::new());
                return Err(error);
            }
        };
        let claim_now = pulsebeam_runtime::time::Instant::now();
        let claim_wall = wall_now.checked_add(claim_now.saturating_duration_since(now));
        if claim_wall.is_none_or(|wall| {
            pending
                .authorization
                .as_ref()
                .is_none_or(|lease| lease.is_expired_at(wall))
        }) {
            self.discard_materialization(pending, MaterializationCutoffs::new());
            return Err(ControllerError::AuthorizationExpired.into());
        }
        let ticket = match self
            .ownership
            .begin(&principal, proof, sequence, binding, claim_now)
        {
            Ok(ownership::Admission::Start(ticket)) => ticket,
            Err(error) => {
                self.discard_materialization(pending, MaterializationCutoffs::new());
                return Err(error.into());
            }
            Ok(_) => {
                pulsebeam_runtime::fatal!("prepared ownership claim changed without a transition")
            }
        };
        let image = match prepared {
            PreparedAdmission::Rtc(image) => image.encode(),
            PreparedAdmission::Quic(image) => image,
        };
        let live = self.ownership.live_predecessor(&ticket);
        self.fence_predecessors(&ticket, claim, live);
        self.advance_materializations();
        let Some(lease) = pending.authorization.as_ref() else {
            pulsebeam_runtime::fatal!("owned admission lost verified authorization");
        };
        if let Err(error) = self
            .ownership
            .bind(&ticket, &lease.authority, pending.incarnation())
        {
            drop(image);
            self.discard_materialization(pending, MaterializationCutoffs::new());
            self.ownership.retire(&ticket, claim_now);
            return Err(error.into());
        }
        if pending.endpoint().is_some() {
            tracing::trace!(target: log::ADMISSION_REFINEMENT,
                event = "reserved", project = %pending.scope.project,
                candidate = %pending.connection_id(), shard = pending.shard.index(),
                transport = %pending.transport, sequence = ticket.sequence().get(),
                predecessor = live.as_ref().map(|prior| tracing::field::display(prior.connection)));
        }
        pending.owned = Some(OwnedMaterialization {
            ticket: ticket.clone(),
            image,
            successor_receipt,
        });
        if let Some(endpoint) = handoff_target {
            self.network.publisher_handoffs.consume_target(endpoint);
        }
        Ok(OwnedPreparation::Start(ticket, Box::new(pending)))
    }

    fn prune_owned_waiters(&mut self) {
        for work in &mut self.materializations {
            let Some(owned) = work.pending.owned.as_ref() else {
                continue;
            };
            if let MaterializationReply::Owned(replies) = &mut work.reply {
                replies.retain(|waiter| {
                    if waiter.reply.is_closed() {
                        self.ownership.detach_waiter(&owned.ticket);
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }

    fn attach_owned_waiter(
        &mut self,
        ticket: &ownership::Ticket,
        reply: OwnedWaiter,
    ) -> Result<(), (OwnedWaiter, ownership::Error)> {
        let work = self.materializations.iter_mut().find(|work| {
            work.pending
                .owned
                .as_ref()
                .is_some_and(|owned| &owned.ticket == ticket)
        });
        let Some(work) = work else {
            self.ownership.detach_waiter(ticket);
            return Err((reply, ownership::Error::ReplayUnavailable));
        };
        let MaterializationReply::Owned(replies) = &mut work.reply else {
            self.ownership.detach_waiter(ticket);
            return Err((reply, ownership::Error::ReplayUnavailable));
        };
        if replies.is_full() {
            self.ownership.detach_waiter(ticket);
            return Err((reply, ownership::Error::Capacity));
        }
        replies.push(reply);
        Ok(())
    }

    fn successor_rank(
        &self,
        proof: &[u8],
        endpoint: Option<EndpointKey>,
        connection: ConnectionId,
        wall_now: SystemTime,
    ) -> Result<ownership::ClaimRank, OwnedAdmissionError> {
        use ownership::receipt::Error;
        let endpoint = endpoint.ok_or(ownership::Error::InvalidProof)?;
        let trust = self
            .network
            .receipt_trust
            .as_deref()
            .ok_or(ControllerError::ServiceUnavailable)?;
        let now = wall_now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        ownership::receipt::validate_successor(trust, proof, endpoint, connection, now).map_err(
            |error| {
                match error {
                    Error::Invalid | Error::Scope => ownership::Error::InvalidProof,
                    Error::Unfresh => return ControllerError::ServiceUnavailable.into(),
                    Error::Expired | Error::NoAuthority => {
                        return ControllerError::RecoveryUnavailable.into();
                    }
                    Error::Retired => ownership::Error::Replaced,
                }
                .into()
            },
        )
    }

    fn validate_pending_successor(
        &self,
        pending: &PendingMaterialization,
        owned: Option<&OwnedMaterialization>,
        wall_now: SystemTime,
    ) -> Result<(), ControllerError> {
        if owned.is_some()
            && !self
                .network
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
            self.network.receipt_trust.as_deref_mut(),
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
                .filter(|meta| meta.transport == Some(incarnation.transport))
                .cloned();
            if let Some(meta) = previous {
                self.retire_defeated_lineage(&meta, winner);
                self.terminate_incarnation(
                    incarnation.participant,
                    meta,
                    true,
                    ConnectionEnd::Replaced(Some(winner.connection())),
                );
            }
            self.ownership.retry_retirement(incarnation);
        }
    }

    fn submit_materialization(
        &mut self,
        pending: &PendingMaterialization,
        newly_queued: bool,
    ) -> Result<Option<transport_retirement::Submission>, ControllerError> {
        let matches_identity = match pending.request.as_ref() {
            Some(MaterializationRequest::Rtc(rtc_install::Request {
                transport, config, ..
            })) => {
                *transport == pending.transport
                    && config.connection_id == pending.connection_id()
                    && config.participant_id == pending.participant
                    && config.scope == pending.scope
                    && config.profile == pending.profile
            }
            Some(MaterializationRequest::Quic(_, install)) => {
                install.transport == pending.transport
                    && install.connection == pending.connection_id()
                    && install.participant == pending.participant
                    && install.scope == pending.scope
            }
            _ => false,
        };
        if !matches_identity || pending.shard != pending.transport.partition() {
            return Err(ControllerError::ServiceUnavailable);
        }
        if pending.owned.is_some()
            && pending
                .authorization
                .as_ref()
                .is_none_or(|lease| lease.is_expired_at(SystemTime::now()))
        {
            return Err(ControllerError::AuthorizationExpired);
        }
        if pending
            .endpoint()
            .is_some_and(|endpoint| !self.candidate_is_newer(endpoint, pending.claim))
        {
            return Err(ControllerError::Superseded);
        }
        if pending.endpoint().is_some_and(|endpoint| {
            self.rtc_settlements.contains_key(&endpoint)
                || self.materializations.iter().any(|work| {
                    (newly_queued || work.pending.request.is_none())
                        && work.pending.endpoint() == Some(endpoint)
                })
        }) {
            // Select a predecessor only after earlier issued work for this
            // endpoint has become the incumbent or has been cleaned up.
            return Ok(None);
        }
        let submission = if let Some(endpoint) = pending.endpoint() {
            let incumbent = self.core.registry.get_endpoint(endpoint).and_then(|meta| {
                Some(TransportCutoffTarget {
                    connection: meta.connection_id,
                    transport: meta.transport?,
                })
            });
            self.retiring_transports.submission(endpoint, incumbent)?
        } else {
            Some(transport_retirement::Submission { predecessor: None })
        };
        let Some(submission) = submission else {
            return Ok(None);
        };
        if submission.predecessor.is_some_and(|prior| {
            prior.connection == pending.connection_id() || prior.transport == pending.transport
        }) {
            return Err(ControllerError::Superseded);
        }
        let Some(owned) = pending.owned.as_ref() else {
            return Ok(Some(submission));
        };
        match self
            .ownership
            .submit_bound(&owned.ticket, pending.incarnation())
        {
            Ok(()) => Ok(Some(submission)),
            Err(ownership::Error::QuiescencePending) => Ok(None),
            Err(ownership::Error::Replaced) => Err(ControllerError::Superseded),
            Err(_) => Err(ControllerError::ServiceUnavailable),
        }
    }

    fn discard_materialization(
        &mut self,
        mut pending: PendingMaterialization,
        cutoffs: MaterializationCutoffs,
    ) {
        let Some(request) = pending.request.take() else {
            pulsebeam_runtime::fatal!("cannot locally discard an issued materialization");
        };
        drop(request);
        if let Some(owned) = pending.owned.take() {
            self.ownership.cancel_bound(
                &owned.ticket,
                pending.incarnation(),
                pulsebeam_runtime::time::Instant::now(),
            );
        }
        self.core
            .release_transport(pending.transport, pulsebeam_runtime::time::Instant::now());
        for cutoff in cutoffs {
            let _ = cutoff.send(());
        }
    }

    fn rtc_predecessor_barrier(
        pending: &PendingMaterialization,
        submission: &transport_retirement::Submission,
    ) -> Option<RtcPredecessorBarrier> {
        if !matches!(pending.request, Some(MaterializationRequest::Rtc(_))) {
            return None;
        }
        Some(RtcPredecessorBarrier {
            endpoint: pending.endpoint()?,
            target: submission.predecessor?,
            drained: None,
            phase: RtcReplacementPhase::Preparing,
        })
    }

    fn issue_materialization(
        &mut self,
        pending: &mut PendingMaterialization,
        defer_rtc: bool,
    ) -> Option<RtcInstall> {
        let Some(request) = pending.request.take() else {
            pulsebeam_runtime::fatal!("materialization must retain its install request");
        };
        let association = match &request {
            MaterializationRequest::Quic(_, install) => Some(install.association.get()),
            MaterializationRequest::Rtc(_) => None,
        };
        tracing::trace!(target: log::ADMISSION_REFINEMENT,
            event = "submitted", candidate = %pending.connection_id(), association,
            shard = pending.shard.index(), transport = %pending.transport,
            sequence = pending.owned.as_ref().map(|owned| owned.ticket.sequence().get()));
        match request {
            MaterializationRequest::Quic(port, install) => {
                port.offer(install);
                None
            }
            MaterializationRequest::Rtc(request) => {
                let (applied, receipt) = oneshot::channel();
                let activation = self
                    .rtc_installs
                    .get(pending.shard.index())
                    .and_then(|owner| owner.offer(request, applied, defer_rtc));
                Some(RtcInstall {
                    activation,
                    receipt,
                    applied: None,
                })
            }
        }
    }

    fn start_materialization(&mut self, action: RequiredAction) {
        let RequiredAction::Materialize { mut pending, reply } = action;
        if pending.owned.is_none() && pending.endpoint().is_some() {
            tracing::trace!(target: log::ADMISSION_REFINEMENT,
                event = "reserved", project = %pending.scope.project,
                candidate = %pending.connection_id(), shard = pending.shard.index(),
                transport = %pending.transport);
        }
        let submitted = match self.submit_materialization(&pending, true) {
            Ok(submitted) => submitted,
            Err(error) => {
                self.discard_materialization(pending, MaterializationCutoffs::new());
                Self::reply_materialization(reply, Err(error));
                return;
            }
        };
        let Some(ack) = pending.ack.take() else {
            pulsebeam_runtime::fatal!("materialization must retain its acknowledgement receiver");
        };
        let rtc_barrier = submitted
            .as_ref()
            .and_then(|submission| Self::rtc_predecessor_barrier(&pending, submission));
        let rtc_install =
            submitted.and_then(|_| self.issue_materialization(&mut pending, rtc_barrier.is_some()));
        self.materializations.push_back(MaterializationWork {
            pending,
            reply,
            ack,
            rtc_install,
            ready: None,
            awaiting_predecessor_cutoff: false,
            rtc_barrier,
            superseded: false,
            cutoffs: MaterializationCutoffs::new(),
            started: pulsebeam_runtime::time::Instant::now(),
        });
    }

    fn poll_materializations(
        work: &mut VecDeque<MaterializationWork>,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        for pending in work {
            if let Some(barrier) = &mut pending.rtc_barrier {
                match &mut barrier.phase {
                    RtcReplacementPhase::Preparing => {}
                    RtcReplacementPhase::Draining => continue,
                    RtcReplacementPhase::Activating => {
                        if pending
                            .rtc_install
                            .as_mut()
                            .is_none_or(|receipt| receipt.poll(cx).is_ready())
                        {
                            return Poll::Ready(());
                        }
                        continue;
                    }
                }
            }
            if pending.awaiting_predecessor_cutoff {
                continue;
            }
            if pending.ready.is_none()
                && let Poll::Ready(result) = Pin::new(&mut pending.ack).poll(cx)
            {
                pending.ready = Some(result.unwrap_or(false));
            }
            if let Some(prepared) = pending.ready
                && (!prepared
                    || pending.superseded
                    || pending.rtc_barrier.is_some()
                    || pending
                        .rtc_install
                        .as_mut()
                        .is_none_or(|install| install.poll(cx).is_ready()))
            {
                return Poll::Ready(());
            }
        }
        Poll::Pending
    }

    fn materializations_full(&self) -> bool {
        self.materializations
            .len()
            .saturating_add(self.rtc_settlements.len())
            >= rtc_install::PENDING_LIMIT
    }

    fn advance_materializations(&mut self) {
        for _ in 0..API_COMMAND_BUDGET {
            let Some((endpoint, target, applied)) =
                self.retiring_transports.next_local_cutoff(None)
            else {
                break;
            };
            self.observe_local_transport_cutoff(endpoint, target, applied);
        }
        self.rtc_settlements.retain(|_, receipt| {
            matches!(receipt.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        });
        for _ in 0..self.materializations.len().min(API_COMMAND_BUDGET) {
            let Some(mut work) = self.materializations.pop_front() else {
                break;
            };
            if work
                .rtc_barrier
                .as_ref()
                .is_some_and(|barrier| !matches!(barrier.phase, RtcReplacementPhase::Preparing))
            {
                self.advance_rtc_replacement(work);
                continue;
            }
            if work.awaiting_predecessor_cutoff {
                if work.superseded
                    || !work.cutoffs.is_empty()
                    || work
                        .pending
                        .owned
                        .as_ref()
                        .is_some_and(|owned| self.ownership.predecessors_retired(&owned.ticket))
                {
                    self.finish_materialization(work, true);
                } else {
                    self.materializations.push_back(work);
                }
                continue;
            }
            if work.pending.request.is_some() {
                let submitted = if work.superseded {
                    Err(ControllerError::Superseded)
                } else {
                    self.submit_materialization(&work.pending, false)
                };
                match submitted {
                    Ok(None) => {
                        self.materializations.push_back(work);
                        continue;
                    }
                    Err(error) => {
                        self.discard_materialization(work.pending, work.cutoffs);
                        Self::reply_materialization(work.reply, Err(error));
                        continue;
                    }
                    Ok(Some(submission)) => {
                        work.rtc_barrier =
                            Self::rtc_predecessor_barrier(&work.pending, &submission);
                        work.rtc_install = self
                            .issue_materialization(&mut work.pending, work.rtc_barrier.is_some());
                    }
                }
            }
            let ready = work.ready.or_else(|| match work.ack.try_recv() {
                Ok(result) => Some(result),
                Err(oneshot::error::TryRecvError::Closed) => Some(false),
                Err(oneshot::error::TryRecvError::Empty) => None,
            });
            work.ready = ready;
            if let Some(materialized) = ready {
                if materialized && work.rtc_barrier.is_some() {
                    self.fence_rtc_predecessor(&mut work);
                    self.advance_rtc_replacement(work);
                } else if materialized
                    && ((!work.superseded
                        && work
                            .rtc_install
                            .as_mut()
                            .is_some_and(|install| !install.is_ready()))
                        || (work.rtc_install.as_ref().is_none_or(|install| {
                            install
                                .applied
                                .flatten()
                                .is_some_and(|(connection, transport, _)| {
                                    connection == work.pending.connection_id()
                                        && transport == work.pending.transport
                                })
                        }) && self.begin_predecessor_cutoff(&mut work)))
                {
                    self.materializations.push_back(work);
                } else {
                    self.finish_materialization(work, materialized);
                }
            } else {
                self.materializations.push_back(work);
            }
        }
    }

    fn fence_rtc_predecessor(&mut self, work: &mut MaterializationWork) {
        let Some(barrier) = &mut work.rtc_barrier else {
            return;
        };
        barrier.phase = RtcReplacementPhase::Draining;
        if barrier.drained.is_some() || work.superseded || !work.cutoffs.is_empty() {
            return;
        }
        let pending = &work.pending;
        if !self.rtc_successor_is_current(pending, barrier.endpoint) {
            barrier.drained = Some(false);
            return;
        }
        if let Some(meta) = self
            .core
            .registry
            .get_endpoint(barrier.endpoint)
            .filter(|meta| {
                meta.connection_id == barrier.target.connection
                    && meta.transport == Some(barrier.target.transport)
            })
            .cloned()
        {
            self.retire_defeated_lineage(&meta, pending.claim);
            self.terminate_incarnation(
                barrier.endpoint.participant,
                meta,
                true,
                ConnectionEnd::Replaced(Some(pending.connection_id())),
            );
        }
        if !self
            .retiring_transports
            .contains(barrier.endpoint, barrier.target)
        {
            barrier.drained = Some(false);
        }
    }

    fn rtc_successor_is_current(
        &self,
        pending: &PendingMaterialization,
        endpoint: EndpointKey,
    ) -> bool {
        let now = SystemTime::now();
        self.candidate_is_newer(endpoint, pending.claim)
            && pending
                .owned
                .as_ref()
                .is_none_or(|owned| self.ownership.selected(&owned.ticket))
            && pending.authorization.as_ref().is_none_or(|lease| {
                !lease.is_expired_at(now)
                    && lease.matches_endpoint(endpoint.room, endpoint.participant)
                    && lease.allows_current_room()
                    && (pending.profile != SignalingProtocol::State
                        || lease.native_expiry().is_ok())
            })
            && self
                .validate_pending_successor(pending, pending.owned.as_ref(), now)
                .is_ok()
    }

    fn advance_rtc_replacement(&mut self, mut work: MaterializationWork) {
        let Some(barrier) = &mut work.rtc_barrier else {
            return;
        };
        match &mut barrier.phase {
            RtcReplacementPhase::Preparing => {}
            RtcReplacementPhase::Draining => {
                if work.superseded || !work.cutoffs.is_empty() || barrier.drained == Some(false) {
                    self.finish_materialization(work, true);
                    return;
                }
                if barrier.drained == Some(true) {
                    if !self.rtc_successor_is_current(&work.pending, barrier.endpoint) {
                        self.finish_materialization(work, true);
                        return;
                    }
                    if work
                        .pending
                        .owned
                        .as_ref()
                        .is_none_or(|owned| self.ownership.predecessors_retired(&owned.ticket))
                    {
                        let Some(activation) = work
                            .rtc_install
                            .as_mut()
                            .and_then(|install| install.activation.take())
                        else {
                            self.finish_materialization(work, true);
                            return;
                        };
                        activation.release();
                        barrier.phase = RtcReplacementPhase::Activating;
                    }
                }
            }
            RtcReplacementPhase::Activating => {
                if work.superseded
                    || !work.cutoffs.is_empty()
                    || work.rtc_install.as_mut().is_none_or(RtcInstall::is_ready)
                {
                    self.finish_materialization(work, true);
                    return;
                }
            }
        }
        self.materializations.push_back(work);
    }

    fn begin_predecessor_cutoff(&mut self, work: &mut MaterializationWork) -> bool {
        let pending = &work.pending;
        let (Some(owned), Some(endpoint), Some(lease)) = (
            pending.owned.as_ref(),
            pending.endpoint(),
            pending.authorization.as_ref(),
        ) else {
            return false;
        };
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
        {
            return false;
        }
        self.fence_predecessors(&owned.ticket, pending.claim, None);
        work.awaiting_predecessor_cutoff = true;
        true
    }

    fn finish_materialization(&mut self, work: MaterializationWork, prepared: bool) {
        let MaterializationWork {
            mut pending,
            reply,
            rtc_install,
            started,
            superseded,
            cutoffs,
            ..
        } = work;
        use ownership::install::{self, Finish, InstallObservation};
        let incarnation = pending.incarnation();
        let endpoint = pending.endpoint();
        let settle_rtc = endpoint.filter(|_| rtc_install.is_some());
        let receipt = rtc_install
            .as_ref()
            .and_then(|install| install.applied.flatten());
        let observation = if rtc_install.is_some() {
            InstallObservation::Rtc {
                prepared,
                applied: receipt.map(|(connection, transport, _)| ownership::Incarnation {
                    participant: incarnation.participant,
                    connection,
                    transport,
                }),
            }
        } else {
            InstallObservation::Quic(prepared)
        };
        #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
        let admission_shard =
            (pending.profile == SignalingProtocol::State).then_some(pending.shard);
        let (shard, transport) = (pending.shard, pending.transport);
        let scope = pending.scope;
        let owned = pending.owned.take();
        let wall_now = SystemTime::now();
        let applied = observation.applied(incarnation);
        let selected = match (applied, &owned) {
            (Some(receipt), Some(owned)) => {
                self.ownership
                    .select_install(&owned.ticket, receipt, ControllerError::Superseded)
            }
            (receipt, _) => Ok(receipt),
        };
        let validation = if superseded
            || matches!(&reply, MaterializationReply::Quic(waiter, _) if waiter.is_closed())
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
            let (success, sequence) = if let Some(OwnedMaterialization { ticket, image, .. }) =
                owned
            {
                let now = pulsebeam_runtime::time::Instant::now();
                self.ownership
                    .commit_install(&ticket, installed, image, now)
                    .map_err(|_| ControllerError::ServiceUnavailable)?;
                let bytes = self.ownership.result(&ticket, now).unwrap_or_else(|_| {
                    pulsebeam_runtime::fatal!("committed ownership image must remain available");
                });
                (
                    MaterializationSuccess::Owned(bytes),
                    Some(ticket.sequence().get()),
                )
            } else {
                (MaterializationSuccess::Answer(answer), None)
            };
            if scope.joined_room().is_some() {
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "committed", project = %scope.project,
                    candidate = %installed.connection, shard = shard.index(),
                    transport = %installed.transport, sequence);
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
                    true,
                    ConnectionEnd::Closed,
                );
            } else if prepared || !cutoffs.is_empty() || self.ownership.has_incarnation(incarnation)
            {
                self.cleanup_materialization(
                    incarnation,
                    shard,
                    cutoffs,
                    settle_rtc.filter(|_| prepared),
                );
            } else {
                self.core
                    .release_transport(transport, pulsebeam_runtime::time::Instant::now());
            }
        }
        match result {
            Ok(success) => {
                #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
                if let Some(shard) = admission_shard {
                    self.observe_admission_residence(
                        shard,
                        incarnation.connection,
                        receipt.and_then(|(_, _, id)| id),
                    );
                }
                self.reply_installed(incarnation, reply, success);
            }
            Err(error) => Self::reply_materialization(reply, Err(error)),
        }
    }

    fn reply_installed(
        &mut self,
        incarnation: ownership::Incarnation,
        reply: MaterializationReply,
        success: MaterializationSuccess,
    ) {
        if !matches!(reply, MaterializationReply::Quic(..))
            && !self.core.activate_ice_alias(crate::ice_aliases::Target {
                address: incarnation.transport,
                connection: incarnation.connection,
            })
        {
            self.remove_incarnation(incarnation.participant, incarnation.connection);
            Self::reply_materialization(reply, Err(ControllerError::ServiceUnavailable));
        } else {
            Self::reply_materialization(reply, Ok(success));
        }
    }

    fn cleanup_materialization(
        &mut self,
        incarnation: ownership::Incarnation,
        shard: RoutePartition,
        cutoffs: MaterializationCutoffs,
        settle_rtc: Option<EndpointKey>,
    ) {
        let ownership::Incarnation {
            connection,
            transport,
            ..
        } = incarnation;
        self.publish_staged();
        let generation = self.lifecycle.next_generation();
        let Some(update) = self.peer.updates.get_mut(shard.index()) else {
            pulsebeam_runtime::fatal!("materialization cleanup has no owning shard");
        };
        let target = TransportCutoffTarget {
            connection,
            transport,
        };
        self.retiring_transports.retain(target);
        update.stage_participant_retirement(generation, target);
        let removed = update.stage_transport_cutoff(generation, target);
        let ack = (!cutoffs.is_empty() || settle_rtc.is_some())
            .then(|| update.stage_transport_cutoff(generation, target));
        self.retiring_transports.expect_local_cutoff(
            None,
            target,
            removed,
            Some(cutoff::HolderProofs::default()),
        );
        self.mark_update_touched(shard);
        self.publish_staged();
        self.ownership.queue_retirement(incarnation);
        let Some(ack) = ack else {
            return;
        };
        if cutoffs.is_empty() {
            if let Some(endpoint) = settle_rtc {
                self.rtc_settlements.insert(endpoint, ack);
            }
            return;
        }
        let settled = settle_rtc.map(|endpoint| {
            let (applied, receipt) = oneshot::channel();
            self.rtc_settlements.insert(endpoint, receipt);
            applied
        });
        pulsebeam_runtime::task::spawn(async move {
            if ack.await.is_ok_and(|applied| applied == target) {
                if let Some(settled) = settled {
                    let _ = settled.send(target);
                }
                for cutoff in cutoffs {
                    let _ = cutoff.send(());
                }
            }
        });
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
            MaterializationReply::Patch(reply) => {
                let _ = reply.send(result.map(|success| {
                    let MaterializationSuccess::Answer(answer) = success else {
                        pulsebeam_runtime::fatal!("owned creation cannot return a patch answer");
                    };
                    PatchParticipantReply { answer }
                }));
            }
            MaterializationReply::Quic(reply, permit) => {
                let result = result
                    .and_then(|success| match success {
                        MaterializationSuccess::Owned(bytes) => {
                            Ok(creation::Delivery::new(bytes, permit))
                        }
                        MaterializationSuccess::Answer(_) => {
                            Err(ControllerError::ServiceUnavailable)
                        }
                    })
                    .map_err(|error| quic_redeem::denial(&OwnedAdmissionError::Request(error)));
                let _ = reply.send(result);
            }
            MaterializationReply::Owned(replies) => {
                let result = result
                    .map(|success| {
                        let MaterializationSuccess::Owned(bytes) = success else {
                            pulsebeam_runtime::fatal!("owned creation must return charged bytes");
                        };
                        bytes
                    })
                    .map_err(|error| super::api::ApiError::JoinError(error).into_problem());
                for waiter in *replies {
                    let result = result
                        .clone()
                        .map(|image| creation::Delivery::new(image, waiter.permit));
                    let _ = waiter.reply.send(result);
                }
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
        shard: RoutePartition,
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
                    && owner.shard_id == shard
                    && owner
                        .claim
                        .is_none_or(|rank| !self.peer_lineage_retired(endpoint, rank))
            })
    }

    fn handle_shard_event(&mut self, (shard, event): RoutingFactMessage) {
        match event {
            event @ (RoutingFact::NetworkMediaRefresh(_)
            | RoutingFact::NetworkMediaRepair(_)
            | RoutingFact::NetworkDataRepair(_)
            | RoutingFact::PublisherDataExpectation(_)) => {
                let alternate = match &event {
                    RoutingFact::NetworkMediaRepair(interest)
                        if interest.parent.destination.partition() == shard =>
                    {
                        self.network.regional_routing.as_ref().and_then(|routing| {
                            routing.independent_media_repair(self, **interest, Instant::now())
                        })
                    }
                    _ => None,
                };
                self.network
                    .handle_fabric_event(self.peer, (shard, event), alternate);
            }
            RoutingFact::LocalFabricRtpSourceReady {
                meta,
                encoding,
                incarnation,
                emission,
            } => {
                if self.owns_local_publication(shard, &meta)
                    && let Some(outcome) = self.lifecycle.set_local_rtp_source(
                        &meta,
                        encoding,
                        incarnation,
                        emission,
                        &self.core.registry,
                        pulsebeam_runtime::time::Instant::now(),
                    )
                {
                    self.publish_track_lifecycle(outcome);
                }
            }
            RoutingFact::WorkerMediaInstalled(receipt) => {
                self.apply_worker_media_install(shard, receipt);
            }
            RoutingFact::WorkerMediaDrained(receipt) => {
                if let Some(retired) = self
                    .fabric_workers
                    .as_mut()
                    .and_then(|workers| workers.observe_drained(shard, &receipt))
                {
                    let super::fabric_workers::WorkerMediaRetired {
                        publisher,
                        relation,
                        id,
                        retry,
                    } = retired;
                    tracing::trace!(%publisher, ?relation, ?id, "Fabric worker binding retired");
                    if !retry.is_empty() {
                        self.retry_worker_media(publisher, retry);
                    }
                    self.complete_transport_holder_cutoff(publisher);
                }
            }
            RoutingFact::PublicationResidenceDrained(drained) => {
                let connection = drained.holder.publisher;
                if self.publication_holders.observe(shard, drained) {
                    self.complete_transport_holder_cutoff(connection);
                }
            }
            RoutingFact::OrderedReceiverDrained(drained) => {
                let connection = drained.target().receiver.connection;
                if self.ordered_holders.observe(shard, drained) {
                    self.retry_ordered_receivers(connection);
                    self.complete_transport_holder_cutoff(connection);
                }
            }
            RoutingFact::ShardDataReceiverReady(ready) => {
                let Some(source_room) = self.ordered_source_room(shard, ready) else {
                    return;
                };
                let Some(accepted) = self
                    .lifecycle
                    .interests
                    .record_ordered_receiver(source_room, ready)
                else {
                    return;
                };
                let generation = self.lifecycle.next_generation();
                if let Some(previous) = accepted.previous {
                    self.stage_ordered_withdrawal(generation, previous, false);
                }
                self.stage_ordered_grant(generation, ready);
                self.publish_staged();
            }
            RoutingFact::TrackPublished(track) => {
                if !self.owns_local_publication(shard, track.meta()) {
                    return;
                }
                if let Some(outcome) = self.lifecycle.publish(
                    track.clone(),
                    &self.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                ) {
                    self.observe_native_source(track.meta(), true);
                    self.publish_track_lifecycle(outcome);
                }
            }
            RoutingFact::OwnedTrackUnpublished { meta, reference } => {
                if self.owns_local_publication(shard, &meta) {
                    self.begin_owned_unpublish(meta, reference);
                }
            }
            RoutingFact::TrackUnpublished(meta) => {
                if !self.owns_local_publication(shard, &meta) {
                    return;
                }
                if let Some(outcome) = self.lifecycle.unpublish(
                    EndpointKey {
                        room: meta.room,
                        participant: meta.origin,
                    },
                    meta.id,
                    &self.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                ) {
                    self.observe_native_source(&meta, false);
                    self.apply_track_lifecycle(outcome);
                    self.publish_staged();
                }
            }
            RoutingFact::OwnedSubscriptionSet {
                connection_id,
                request,
            } => {
                if request.reference == 0
                    || !self
                        .core
                        .registry
                        .get_incarnation(request.subscriber, connection_id)
                        .is_some_and(|_| self.native_connections.contains_key(&connection_id))
                {
                    return;
                }
                if !request.enabled
                    && let Some(ready) = self
                        .lifecycle
                        .interests
                        .withdraw_ordered_receiver(connection_id, request.reference)
                {
                    let generation = self.lifecycle.next_generation();
                    self.stage_ordered_withdrawal(generation, ready, false);
                    self.publish_staged();
                }
                let outcomes = self.lifecycle.set_owned_subscription(
                    connection_id,
                    request,
                    &self.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                );
                for outcome in outcomes {
                    self.publish_track_lifecycle(outcome);
                }
            }
            RoutingFact::OwnedSubscriptionRemoved {
                source_room,
                subscriber,
                connection_id,
                reference,
            } => self.begin_owned_cutoff(subscriber, connection_id, reference, source_room, None),
            RoutingFact::TrackSubscribed {
                subscriber,
                connection_id,
                track,
                ..
            } => {
                let Some(endpoint) = self
                    .core
                    .registry
                    .get_incarnation(subscriber, connection_id)
                    .and_then(super::registry::ParticipantMeta::endpoint)
                else {
                    return;
                };
                let outcome = self.lifecycle.activate(
                    track.room,
                    track.origin,
                    track.id,
                    endpoint,
                    &self.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                );
                self.publish_track_lifecycle(outcome);
            }
            RoutingFact::TrackUnsubscribed {
                subscriber,
                connection_id,
                track,
                ..
            } => {
                let Some(endpoint) = self
                    .core
                    .registry
                    .get_incarnation(subscriber, connection_id)
                    .and_then(super::registry::ParticipantMeta::endpoint)
                else {
                    return;
                };
                let outcome = self.lifecycle.deactivate(
                    track.room,
                    track.origin,
                    track.id,
                    endpoint,
                    &self.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                );
                self.publish_track_lifecycle(outcome);
            }
            #[cfg(test)]
            RoutingFact::TrackSubscriptionAdded {
                room_id,
                subscriber,
                connection_id,
                selector,
                selection,
            } => {
                if !self.current_incarnation(subscriber, connection_id) {
                    return;
                }
                let outcomes = self.lifecycle.subscribe(
                    room_id,
                    subscriber,
                    selector,
                    selection,
                    &self.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                );
                for outcome in outcomes {
                    self.publish_track_lifecycle(outcome);
                }
            }
            RoutingFact::TransportAuthenticated {
                source,
                destination,
                source_shard,
                target,
            } => {
                if target.address.partition() != shard
                    || !self.core.authenticate_ice_tuple(
                        source,
                        destination,
                        target,
                        Instant::now(),
                    )
                {
                    return;
                }
                if let Ok(socket) = u16::try_from(source_shard.index()) {
                    self.pin_socket_affinity(source, destination, socket);
                }
            }
            RoutingFact::ParticipantClosed {
                participant,
                connection_id,
            } => {
                self.remove_incarnation(participant, connection_id);
            }
            RoutingFact::RenewAuthorization {
                participant,
                connection_id,
                request,
                token,
            } => self.begin_renewal(shard, participant, connection_id, request, token.0),
        }
    }

    fn release_deletion(&mut self, completed: NativeDeletionCompletion) {
        self.deletion_bytes = self
            .deletion_bytes
            .checked_sub(completed.bytes)
            .unwrap_or_else(|| pulsebeam_runtime::fatal!("native deletion credit released twice"));
        if let Some(result) = completed.ownership {
            let generation = result.generation;
            let endpoint = result.ticket.principal.endpoint();
            let retiring = result.incarnation;
            if let Some(incarnation) = result.finish(&mut self.ownership, Instant::now()) {
                if let Some(endpoint) = endpoint {
                    self.complete_transport_retirement(
                        endpoint,
                        TransportCutoffTarget {
                            connection: incarnation.connection,
                            transport: incarnation.transport,
                        },
                    );
                }
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "retired", predecessor = %incarnation.connection, generation);
                self.network.publisher_handoffs.cutoff_applied(incarnation);
            } else if let Some(endpoint) = endpoint
                && self.ownership.retirement_failed(retiring)
            {
                self.observe_local_transport_cutoff(
                    Some(endpoint),
                    TransportCutoffTarget {
                        connection: retiring.connection,
                        transport: retiring.transport,
                    },
                    transport_retirement::LocalCutoffResult::Failed,
                );
            }
        }
        if let Some(result) = completed.publication
            && self
                .core
                .registry
                .get_incarnation(result.participant, result.connection_id)
                .is_some()
        {
            self.deliver_transport_result(
                result.connection_id,
                TransportResult::PublicationCutoff {
                    reference: result.reference,
                    success: result.success,
                },
            );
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
        let Some(shard) = self
            .core
            .registry
            .get_incarnation(participant, connection_id)
            .and_then(|current| {
                (current.scope.project == source_room.project
                    && publication
                        .as_ref()
                        .is_none_or(|track| current.scope.joined_room() == Some(track.room))
                    && self.native_connections.contains_key(&connection_id))
                .then_some(current.shard_id)
            })
        else {
            return;
        };
        let bytes = self
            .peer
            .updates
            .len()
            .saturating_mul(
                std::mem::size_of::<crate::fabric_node::fabric_owner::revision::TopologyRevision>()
                    .saturating_add(std::mem::size_of::<NativeCutoffReceipt>())
                    .saturating_add(std::mem::size_of::<bool>()),
            )
            .saturating_add(std::mem::size_of::<NativeDeletionCompletion>().saturating_mul(2))
            .saturating_add(std::mem::size_of::<NativeDeleteReply>());
        let mut acks = Vec::new();
        let mut affected = Vec::new();
        let reserved = self.reserve_transport_result(connection_id);
        if !reserved {
            // Local release already fenced this resource. Withdraw its topology below,
            // but stop this lifetime if we cannot admit its settlement.
            self.finish_native_observation(
                connection_id,
                Err(super::native::OutputError::Capacity),
            );
        }
        let admitted = reserved
            && reference != 0
            && self.deletion_bytes.saturating_add(bytes) <= PENDING_NATIVE_DELETE_BYTES
            && !self
                .peer
                .updates
                .iter()
                .any(crate::fabric_node::fabric_owner::revision::TopologyWriter::is_closed)
            && acks.try_reserve_exact(self.peer.updates.len()).is_ok()
            && affected.try_reserve_exact(self.peer.updates.len()).is_ok();
        if admitted {
            affected.resize(self.peer.updates.len(), false);
        }
        self.publish_staged();
        let ordered = publication
            .is_none()
            .then(|| {
                self.lifecycle
                    .interests
                    .withdraw_ordered_receiver(connection_id, reference)
            })
            .flatten();
        let outcomes = if let Some(meta) = publication {
            let outcome = self.lifecycle.unpublish(
                EndpointKey {
                    room: meta.room,
                    participant: meta.origin,
                },
                meta.id,
                &self.core.registry,
                pulsebeam_runtime::time::Instant::now(),
            );
            if outcome.is_some() {
                self.observe_native_source(&meta, false);
            }
            outcome.into_iter().collect()
        } else {
            self.lifecycle.unsubscribe_owned(
                source_room,
                super::topology::Subscriber::Connection(connection_id),
                reference,
                &self.core.registry,
                pulsebeam_runtime::time::Instant::now(),
            )
        };
        let generation = outcomes
            .last()
            .map(|outcome| outcome.generation)
            .unwrap_or_else(|| self.lifecycle.next_generation());
        for outcome in outcomes {
            if admitted {
                for shard in outcome.affected_shards() {
                    if let Some(touched) = affected.get_mut(shard.index()) {
                        *touched = true;
                    }
                }
                self.apply_track_lifecycle_recording(outcome, &mut affected);
            } else {
                self.apply_track_lifecycle(outcome);
            }
        }
        if !admitted {
            if let Some(ready) = ordered {
                self.stage_ordered_withdrawal(generation, ready, false);
            }
            // Local execution is fenced; withdraw topology even if receipt credit is unavailable.
            self.publish_staged();
            if reserved {
                self.deliver_transport_result(
                    connection_id,
                    TransportResult::PublicationCutoff {
                        reference,
                        success: false,
                    },
                );
            }
            return;
        }
        // Cover previously staged local work even when this withdrawal is already satisfied.
        if let Some(touched) = affected.get_mut(shard.index()) {
            *touched = true;
        }
        for (index, touched) in affected.into_iter().enumerate() {
            let writer_shard = RoutePartition::new(index);
            if let Some(target) = ordered.filter(|ready| ready.binding.origin == writer_shard) {
                let Some(applied) = self.stage_ordered_withdrawal(generation, target, true) else {
                    pulsebeam_runtime::fatal!(
                        "ordered receiver withdrawal requires an owner receipt"
                    );
                };
                acks.push(NativeCutoffReceipt::Ordered { target, applied });
            } else if touched && let Some(writer) = self.peer.updates.get_mut(index) {
                acks.push(NativeCutoffReceipt::Shard(writer.stage_cutoff(generation)));
                self.mark_update_touched(writer_shard);
            }
        }
        self.deletion_bytes = self.deletion_bytes.saturating_add(bytes);
        self.publish_staged();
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
            && let Some(lease) = &meta.authorization
            && lease.matches_scope(meta.scope, participant)
        {
            return Some(lease);
        }
        self.materializations.iter().find_map(|work| {
            let pending = &work.pending;
            let lease = pending.authorization.as_ref()?;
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
    ) -> Result<(usize, Vec<NativeCutoffReceipt>), ControllerError> {
        let verified = request.authorization;
        if verified.expiry.is_expired_at(
            wall_now
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        ) {
            return Err(ControllerError::AuthorizationExpired);
        }
        let pending = self
            .materializations
            .iter()
            .filter(|work| work.matches_native(&verified, request.connection_id))
            .count();
        let bytes = self
            .peer
            .updates
            .len()
            .saturating_mul(
                std::mem::size_of::<crate::fabric_node::fabric_owner::revision::TopologyRevision>()
                    .saturating_add(std::mem::size_of::<NativeCutoffReceipt>()),
            )
            .saturating_add(std::mem::size_of::<ControllerCommand>())
            .saturating_add(
                pending.saturating_mul(
                    std::mem::size_of::<crate::fabric_node::fabric_owner::revision::TopologyRevision>()
                        .saturating_add(std::mem::size_of::<NativeCutoffReceipt>().saturating_add(
                            std::mem::size_of::<oneshot::Receiver<TransportCutoffTarget>>(),
                        ))
                        .saturating_add(std::mem::size_of::<MaterializationCutoffs>()),
                ),
            );
        if self.deletion_bytes.saturating_add(bytes) > PENDING_NATIVE_DELETE_BYTES
            || self.materializations.iter().any(|work| {
                work.matches_native(&verified, request.connection_id) && work.cutoffs.is_full()
            })
            || self
                .peer
                .updates
                .iter()
                .any(crate::fabric_node::fabric_owner::revision::TopologyWriter::is_closed)
        {
            return Err(ControllerError::ServiceUnavailable);
        }
        let mut acks = Vec::new();
        acks.try_reserve_exact(self.peer.updates.len().saturating_add(pending))
            .map_err(|_| ControllerError::ServiceUnavailable)?;
        for work in &mut self.materializations {
            if work.matches_native(&verified, request.connection_id) {
                let (done, receipt) = oneshot::channel();
                work.cutoffs.push(done);
                work.superseded = true;
                acks.push(NativeCutoffReceipt::Shard(receipt));
            }
        }
        if self
            .core
            .registry
            .get_incarnation(verified.participant_id, request.connection_id)
            .is_some_and(|meta| {
                meta.scope.room == verified.room_id
                    && meta
                        .authorization
                        .as_ref()
                        .is_some_and(|lease| lease.matches_identity(&verified))
                    && meta.profile == SignalingProtocol::State
            })
        {
            self.remove_incarnation(verified.participant_id, request.connection_id);
        }
        // Fence every writer: an old Location may already have teardown queued on a former shard.
        self.publish_staged();
        let generation = self.lifecycle.next_generation();
        for (index, writer) in self.peer.updates.iter_mut().enumerate() {
            acks.push(NativeCutoffReceipt::Shard(writer.stage_cutoff(generation)));
            if let Some(touched) = self.peer.update_touched.get_mut(index) {
                *touched = true;
            }
        }
        self.deletion_bytes = self.deletion_bytes.saturating_add(bytes);
        self.publish_staged();
        Ok((bytes, acks))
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
        let previous = meta
            .authorization
            .clone()
            .ok_or(ControllerError::GrantGone)?;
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
        let expiry = i64::try_from(verified.expiry.unix_seconds())
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        let participant = verified.participant_id;
        let lease = previous.replacing(verified, wall_now, runtime_now)?;
        let revision = lease.revision();
        if !self.native_connections.contains_key(&request.connection_id) {
            return Err(ControllerError::GrantGone);
        }
        if !self.reserve_transport_result(request.connection_id) {
            return Err(ControllerError::ServiceUnavailable);
        }
        if let Err(error) =
            self.install_authorization(participant, request.connection_id, &previous, lease)
        {
            if let Some(native) = self.native_connections.get_mut(&request.connection_id) {
                native.handler.handoff.cancel_result();
            }
            return Err(error);
        }
        self.deliver_transport_result(
            request.connection_id,
            TransportResult::Authorization {
                request: None,
                revision,
                expiry: Some(expiry),
            },
        );
        Ok(revision)
    }

    fn install_authorization(
        &mut self,
        participant: ParticipantId,
        connection_id: ConnectionId,
        previous: &AuthorizationLease,
        lease: AuthorizationLease,
    ) -> Result<(), ControllerError> {
        let meta = self
            .core
            .registry
            .get_incarnation(participant, connection_id)
            .filter(|meta| meta.authorization.as_ref() == Some(previous))
            .ok_or(ControllerError::GrantGone)?;
        if !previous.matches_identity(&lease.authority) {
            return Err(ControllerError::AuthorizationRejected);
        }
        if !lease.allows_current_room() {
            self.terminate_incarnation(
                participant,
                meta.clone(),
                true,
                ConnectionEnd::AuthorizationRevoked,
            );
            return Err(ControllerError::AuthorizationRejected);
        }
        self.authorization_expiries
            .remove(&AuthorizationExpiryWork {
                deadline: previous.deadline(),
                participant_id: participant,
                connection_id,
            });
        self.core
            .registry
            .update_authorization(&participant, connection_id, lease.clone());
        self.authorization_expiries.insert(AuthorizationExpiryWork {
            deadline: lease.deadline(),
            participant_id: participant,
            connection_id,
        });
        if lease.authority != previous.authority {
            log::credential_event(
                false,
                lease.authority.project_id,
                lease.authority.token_id,
                connection_id,
            );
        }
        self.observe_native_authorization(connection_id, &lease);
        Ok(())
    }

    fn begin_renewal(
        &mut self,
        shard: RoutePartition,
        participant: ParticipantId,
        connection_id: ConnectionId,
        request: std::num::NonZeroU64,
        token: String,
    ) {
        let Some(meta) = self
            .core
            .registry
            .get_incarnation(participant, connection_id)
        else {
            return;
        };
        if meta.shard_id != shard {
            return;
        }
        let Some(accepted) = meta.authorization.as_ref() else {
            return;
        };
        let expected_revision = accepted.revision();
        let accepted = accepted.authority.clone();
        if !self.reserve_transport_result(connection_id) {
            self.finish_native_observation(
                connection_id,
                Err(super::native::OutputError::Capacity),
            );
            return;
        }
        let registry = self.key_registry.clone().filter(|_| {
            token.len() <= MAX_COMPACT_TOKEN_LEN && self.renewals_inflight < MAX_PENDING_RENEWALS
        });
        let Some(registry) = registry else {
            self.deliver_transport_result(
                connection_id,
                TransportResult::Authorization {
                    request: Some(request),
                    revision: expected_revision,
                    expiry: None,
                },
            );
            return;
        };
        self.renewals_inflight = self.renewals_inflight.saturating_add(1);
        let tx = self.renewal_tx.clone();
        pulsebeam_runtime::task::spawn_blocking(move || {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO)
                .as_secs();
            let verified = authenticate_participant_token(&registry, &token, now)
                .ok()
                .and_then(|principal| principal.authorize_existing(&accepted).ok());
            let _ = tx.blocking_send(RenewalResult {
                participant,
                connection_id,
                request,
                expected_revision,
                verified,
            });
        });
    }

    fn finish_renewal(&mut self, result: RenewalResult) {
        self.renewals_inflight = self.renewals_inflight.saturating_sub(1);
        let Some(meta) = self
            .core
            .registry
            .get_incarnation(result.participant, result.connection_id)
        else {
            return;
        };
        if meta.profile != SignalingProtocol::State
            || self
                .native_connections
                .get(&result.connection_id)
                .is_none_or(|native| native.handler.handoff.failed())
        {
            return;
        }
        let previous = meta.authorization.clone();
        let wall_now = SystemTime::now();
        let expiry = result.verified.and_then(|verified| {
            if verified.participant_id != result.participant
                || verified.room_id != meta.scope.room
                || previous.as_ref().is_none_or(|lease| {
                    !lease.matches_identity(&verified)
                        || lease.revision() != result.expected_revision
                        || lease.is_expired_at(wall_now)
                        || verified.expiry.unix_seconds() <= lease.expiry().unix_seconds()
                })
            {
                return None;
            }
            i64::try_from(verified.expiry.unix_seconds()).ok()?;
            previous
                .as_ref()?
                .replacing(verified, wall_now, pulsebeam_runtime::time::Instant::now())
                .ok()
        });
        let revision = expiry
            .as_ref()
            .map_or(result.expected_revision, AuthorizationLease::revision);
        let mut unix_expiry = expiry
            .as_ref()
            .and_then(|lease| i64::try_from(lease.expiry().unix_seconds()).ok());
        if let (Some(lease), Some(previous)) = (expiry, previous)
            && self
                .install_authorization(result.participant, result.connection_id, &previous, lease)
                .is_err()
        {
            unix_expiry = None;
        }
        self.deliver_transport_result(
            result.connection_id,
            TransportResult::Authorization {
                request: Some(result.request),
                revision,
                expiry: unix_expiry,
            },
        );
    }

    fn reserve_transport_result(&mut self, connection: ConnectionId) -> bool {
        self.native_connections
            .get_mut(&connection)
            .is_some_and(|native| native.handler.handoff.reserve_result())
    }

    fn deliver_transport_result(&mut self, connection: ConnectionId, result: TransportResult) {
        if let Some(native) = self.native_connections.get_mut(&connection) {
            native.handler.handoff.complete_result(result);
        }
    }
}

impl ControllerActor<'_> {
    pub(crate) fn set_fabric_workers(
        &mut self,
        mesh: pulsebeam_fabric::media::worker::MediaMesh,
        workers: Vec<usize>,
    ) {
        self.fabric_workers = Some(super::fabric_workers::FabricWorkers::new(mesh, workers));
    }

    fn apply_track_lifecycle(&mut self, outcome: TrackLifecycleOutcome) {
        self.apply_track_lifecycle_recording(outcome, &mut []);
    }

    fn apply_track_lifecycle_recording(
        &mut self,
        outcome: TrackLifecycleOutcome,
        affected: &mut [bool],
    ) {
        let TrackLifecycleOutcome {
            generation,
            signals,
            demand,
        } = outcome;
        for signal in signals {
            self.stage_participant_at(signal.shard, generation, signal.connection, signal.effect);
        }
        self.apply_publication_demand(generation, demand, affected);
    }

    fn apply_publication_demand(
        &mut self,
        generation: u64,
        demand: PublicationDemandChanges,
        affected: &mut [bool],
    ) {
        let mut worker_changes = match (self.fabric_workers.as_mut(), demand.local_source) {
            (Some(workers), Some((room, source))) => workers.reconcile_demand(
                source,
                self.lifecycle
                    .worker_media_offers(room, source, &self.core.registry),
                self.lifecycle.worker_destinations(room, source),
            ),
            _ => super::fabric_workers::WorkerMediaChanges::default(),
        };
        if let Some(workers) = self.fabric_workers.as_mut() {
            for source in demand.ended_sources {
                let ended = workers.reconcile_demand(source, None, std::iter::empty());
                debug_assert!(ended.installs.is_empty());
                worker_changes.retirements.extend(ended.retirements);
            }
        }
        for origin in demand.local_installs {
            let Some(writer) = self.peer.updates.get_mut(origin.origin.index()) else {
                pulsebeam_runtime::fatal!("publication install must target its source owner");
            };
            writer.stage_local_publication_install(generation, origin.source);
            self.mark_update_touched(origin.origin);
        }
        for holder in demand.mirror_installs {
            let Some(writer) = self.peer.updates.get_mut(holder.shard.index()) else {
                pulsebeam_runtime::fatal!("publication mirror must target its exact owner");
            };
            self.publication_holders.issue(holder, generation);
            writer.stage_publication_mirror(generation, holder);
            self.mark_update_touched(holder.shard);
        }
        for ingress in demand.ingress {
            if let (Some(links), Some(writer)) = (
                self.peer.links.as_mut(),
                self.peer.updates.get_mut(ingress.shard.index()),
            ) && links.stage_wan_ingress_demand(ingress, generation, writer)
            {
                self.mark_update_touched(ingress.shard);
            }
        }
        for (shard, update) in demand.receiver_demand {
            self.stage_receiver_update_at(shard, generation, update);
        }
        for end in demand.local_ends {
            let Some(writer) = self.peer.updates.get_mut(end.origin.index()) else {
                pulsebeam_runtime::fatal!("publication end must target its source shard");
            };
            if let Some(links) = self.peer.links.as_mut() {
                links.feedback.end(end);
            }
            writer.stage_local_publication_end(generation, end.source);
            self.mark_update_touched(end.origin);
        }
        for holder in demand.mirror_ends {
            self.stage_mirror_withdrawal(generation, holder);
        }
        self.stage_worker_media_changes(worker_changes, affected);
        for feedback in demand.feedback {
            self.peer.demand_feedback(feedback);
        }
    }

    fn retry_worker_media(&mut self, publisher: ConnectionId, deferred: Vec<PublicationKey>) {
        let Some((_, owner)) = self.core.registry.get_connection(publisher) else {
            return;
        };
        let Some(room) = owner.scope.joined_room() else {
            return;
        };
        let origin = owner.shard_id;
        let mut changed = false;
        for publication in deferred {
            let source = crate::route::publication::PublicationSource {
                publication,
                publisher,
            };
            if !self
                .lifecycle
                .source_exact(room, publication)
                .is_some_and(|track| {
                    track.meta().connection_id == publisher
                        && self.owns_local_publication(origin, track.meta())
                })
            {
                continue;
            }
            let Some(workers) = self.fabric_workers.as_mut() else {
                return;
            };
            let offers = self
                .lifecycle
                .worker_media_offers(room, source, &self.core.registry);
            let changes = workers.reconcile_demand(
                source,
                offers,
                self.lifecycle.worker_destinations(room, source),
            );
            if !changes.is_empty() {
                changed = true;
                self.stage_worker_media_changes(changes, &mut []);
            }
        }
        if changed {
            self.publish_staged();
        }
    }

    fn apply_worker_media_install(
        &mut self,
        shard: RoutePartition,
        receipt: crate::fabric_node::fabric_owner::worker_media::WorkerMediaInstallReceipt,
    ) {
        use super::fabric_workers::WorkerMediaProgress;
        let Some(progress) = self
            .fabric_workers
            .as_mut()
            .and_then(|workers| workers.observe_install(shard, &receipt))
        else {
            return;
        };
        match progress {
            WorkerMediaProgress::PrepareReceiver(install) => self.peer.stage_worker_media(install),
            WorkerMediaProgress::Fence(retirement) => {
                self.peer.stage_worker_media_retirement(retirement);
            }
            WorkerMediaProgress::Active {
                publisher,
                relation,
                id,
            } => {
                tracing::trace!(%publisher, ?relation, ?id, "Fabric worker binding active");
                return;
            }
        }
        self.publish_staged();
    }

    fn stage_worker_media_changes(
        &mut self,
        changes: super::fabric_workers::WorkerMediaChanges,
        affected: &mut [bool],
    ) {
        for retirement in changes.retirements {
            for shard in [retirement.binding.origin, retirement.binding.destination] {
                if let Some(touched) = affected.get_mut(shard.index()) {
                    *touched = true;
                }
            }
            self.peer.stage_worker_media_retirement(retirement);
        }
        for install in changes.installs {
            if let Some(touched) = affected.get_mut(install.partition().index()) {
                *touched = true;
            }
            self.peer.stage_worker_media(install);
        }
    }

    fn publish_track_lifecycle(&mut self, outcome: TrackLifecycleOutcome) {
        self.apply_track_lifecycle(outcome);
        self.publish_staged();
    }

    fn ordered_source_room(
        &self,
        shard: RoutePartition,
        ready: crate::fabric_node::fabric_owner::worker_media::ShardDataReady,
    ) -> Option<ProjectRoomKey> {
        if ready.reference == 0
            || ready.binding.destination != shard
            || ready.binding.origin == shard
            || !self
                .core
                .registry
                .get_connection(ready.receiver.connection)
                .is_some_and(|(_, owner)| owner.shard_id == shard && owner.materialized)
            || !self
                .native_connections
                .contains_key(&ready.receiver.connection)
        {
            return None;
        }
        let publisher = self.fabric_workers.as_ref()?.ordered_publisher(ready)?;
        self.core
            .registry
            .get_connection(publisher)?
            .1
            .scope
            .joined_room()
    }

    fn retry_ordered_receivers(&mut self, connection: ConnectionId) {
        let desired: Vec<_> = self
            .lifecycle
            .interests
            .ordered_receivers(connection)
            .filter(|ready| {
                self.ordered_source_room(ready.binding.destination, *ready)
                    .is_some_and(|room| {
                        self.lifecycle
                            .interests
                            .ordered_receiver_is_desired(room, *ready)
                    })
            })
            .collect();
        for ready in desired {
            let generation = self.lifecycle.next_generation();
            self.stage_ordered_grant(generation, ready);
            self.publish_staged();
        }
    }

    fn stage_ordered_grant(
        &mut self,
        generation: u64,
        ready: crate::fabric_node::fabric_owner::worker_media::ShardDataReady,
    ) {
        let shard = ready.binding.origin;
        let Some(writer) = self.peer.updates.get_mut(shard.index()) else {
            debug_assert!(false, "ordered receiver install must target its owner");
            return;
        };
        if let Some(permit) = self.ordered_holders.issue(ready, generation) {
            writer.stage_ordered_receiver_install(generation, permit);
            self.mark_update_touched(shard);
        }
    }

    fn stage_ordered_withdrawal(
        &mut self,
        generation: u64,
        ready: crate::fabric_node::fabric_owner::worker_media::ShardDataReady,
        require_receipt: bool,
    ) -> Option<oneshot::Receiver<crate::fabric_node::fabric_owner::worker_media::ShardDataReady>>
    {
        let proof = self.ordered_holders.withdraw(ready);
        if proof.is_none() && !require_receipt {
            return None;
        }
        let shard = ready.binding.origin;
        let writer = self.peer.updates.get_mut(shard.index())?;
        let receipt =
            writer.stage_ordered_receiver_cutoff(generation, ready, proof, require_receipt);
        self.mark_update_touched(shard);
        receipt
    }

    fn stage_mirror_withdrawal(
        &mut self,
        generation: u64,
        holder: crate::route::publication::PublicationHolder,
    ) {
        let Some(residence) = self.publication_holders.withdrawal(holder) else {
            return;
        };
        let Some(writer) = self.peer.updates.get_mut(holder.shard.index()) else {
            pulsebeam_runtime::fatal!("publication withdrawal must target its issued shard");
        };
        writer.stage_publication_cutoff(generation, residence);
        self.mark_update_touched(holder.shard);
    }

    fn stage_receiver_update_at(
        &mut self,
        shard: RoutePartition,
        generation: u64,
        receiver_update: crate::fabric_node::fabric_owner::membership::ReceiverUpdate,
    ) {
        let Some(update) = self.peer.updates.get_mut(shard.index()) else {
            debug_assert!(false, "receiver updates must target a live shard");
            return;
        };
        update.stage_receiver_updates(generation, vec![receiver_update]);
        self.mark_update_touched(shard);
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
        let Some((ack, cutoff, route_expires)) = self.peer.links.as_mut().and_then(|links| {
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
        if let Some(crate::track::Track::Video(video)) =
            self.lifecycle.source_exact(ack.room, ack.publication)
        {
            video.refresh_wan_video_budget(
                ack.incarnation,
                cutoff,
                budget.bps,
                expires.min(route_expires),
                now,
            );
        }
    }

    fn sample_wan_publisher_anchors(
        &mut self,
        snapshot: &ownership::observations::Snapshot,
    ) -> Vec<PublisherAnchorSample<(ProjectRoomKey, crate::route::publication::PublisherAnchor)>>
    {
        let candidates = snapshot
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
                let (shard, publisher) = self.lifecycle.network_publisher_anchor(
                    room,
                    publication,
                    &self.core.registry,
                )?;
                (publisher.connection == connection).then_some((
                    shard,
                    publisher,
                    None,
                    (room, publisher),
                ))
            })
            .collect::<Vec<_>>();
        self.read_publisher_anchors(candidates)
    }

    fn read_publisher_anchors<T>(
        &mut self,
        candidates: Vec<(
            RoutePartition,
            crate::route::publication::PublisherAnchor,
            Option<pulsebeam_runtime::time::Instant>,
            T,
        )>,
    ) -> Vec<PublisherAnchorSample<T>> {
        self.publish_staged();
        candidates
            .into_iter()
            .filter_map(|(shard, anchor, expires, publisher)| {
                let (owner, after) = self.peer.fabric_owner_at(shard)?;
                if let Some(expires) = expires.filter(|_| anchor.emission.supports_wan_rtp()) {
                    owner.offer_publisher_interest(
                        after,
                        crate::link::routing::PublisherInterest {
                            shard,
                            publisher: anchor,
                            expires,
                        },
                    );
                }
                Some((publisher, owner.publisher_anchor(after, anchor)))
            })
            .collect()
    }

    fn stage_participant_at(
        &mut self,
        shard: RoutePartition,
        generation: u64,
        connection: ConnectionId,
        effect: crate::participant::ParticipantEffect,
    ) {
        let Some(update) = self.peer.updates.get_mut(shard.index()) else {
            debug_assert!(false, "participant effects must target a live shard");
            return;
        };
        update.stage_participant_effect(generation, connection, effect);
        self.mark_update_touched(shard);
    }

    fn publish_staged(&mut self) {
        self.peer.publish_staged();
        self.flush_worker_media();
    }

    fn flush_worker_media(&mut self) {
        let Some(workers) = &mut self.fabric_workers else {
            return;
        };
        let retirements = self
            .peer
            .worker_media_owner_losses()
            .into_iter()
            .flat_map(|shard| workers.lose_owner(shard))
            .collect::<Vec<_>>();
        if !retirements.is_empty() {
            self.peer.publish_staged();
            for retirement in retirements {
                self.peer.stage_worker_media_retirement(retirement);
            }
            self.peer.publish_staged();
        }
        self.peer.flush_worker_media(SHARD_UPDATE_EGRESS_BUDGET);
    }

    fn mark_update_touched(&mut self, shard: RoutePartition) {
        self.peer.mark_update_touched(shard);
    }

    fn flush_update_backlogs(&mut self) -> bool {
        let (attempts, progressed) = self.peer.flush_update_backlogs(SHARD_UPDATE_EGRESS_BUDGET);
        self.record_budget_hit("shard_updates", attempts, SHARD_UPDATE_EGRESS_BUDGET);
        progressed
    }

    fn has_ready_egress(&self) -> bool {
        self.catalog.has_work()
            || self.peer.worker_media_ready
            || self.egress_ready && self.peer.has_update_backlog()
    }

    fn record_budget_hit(&self, phase: &'static str, used: usize, budget: usize) {
        debug_assert!(budget > 0);
        if used == budget {
            metrics::counter!("control_tick_budget_hit", "phase" => phase).increment(1);
        }
    }

    fn admission_room(
        room: RoomId,
        authorization: Option<&AuthorizationLease>,
    ) -> Result<ProjectRoomKey, ControllerError> {
        if let Some(lease) = authorization {
            return Ok(ProjectRoomKey {
                project: lease.authority.project_id,
                room,
            });
        }
        #[cfg(test)]
        return Ok(ProjectRoomKey::fixture(room));
        #[cfg(not(test))]
        Err(ControllerError::AuthorizationRejected)
    }

    fn resolve_whep_sources(
        &self,
        sources: &super::sdp::MediaTracks<super::sdp::SourceAddress>,
        project: crate::entity::ProjectId,
        lease: &AuthorizationLease,
    ) -> Result<
        super::sdp::MediaTracks<(ProjectRoomKey, crate::entity::PublicationKey)>,
        ControllerError,
    > {
        use pulsebeam_core::auth::grants::{Action, TrackKind};
        use pulsebeam_rtc::MediaKind;
        let kind_for = |kind| match kind {
            MediaKind::Audio => TrackKind::Audio,
            MediaKind::Video => TrackKind::Video,
        };
        if !sources.iter().all(|(kind, source)| {
            lease.permissions().allows_at_room(
                Action::Subscribe,
                source.room.as_str(),
                Some(source.participant.as_str()),
                Some(kind_for(kind)),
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
                .insert(kind, (room, publication.id()))
                .map_err(|_| NegotiatorError::InvalidResources)?;
        }
        Ok(bindings)
    }

    fn validate_whep_codecs(
        &self,
        session: &pulsebeam_rtc::SessionInfo,
        bindings: &super::sdp::MediaTracks<(ProjectRoomKey, crate::entity::PublicationKey)>,
    ) -> Result<(), ControllerError> {
        for (kind, &(room, publication)) in bindings.iter() {
            let receiver = session
                .senders
                .iter()
                .find(|sender| sender.kind == kind)
                .ok_or(NegotiatorError::InvalidResources)?;
            let track = self
                .lifecycle
                .source_exact(room, publication)
                .ok_or(ControllerError::SourceUnavailable)?;
            let format = match track {
                crate::track::Track::Audio(audio) => audio.format.as_ref(),
                crate::track::Track::Video(video) => video.format.as_ref(),
                crate::track::Track::Data(_) => None,
            };
            if !format.is_some_and(|format| super::sdp::codec_compatible(format, receiver.codec)) {
                return Err(ControllerError::SourceIncompatible);
            }
        }
        Ok(())
    }

    fn reserve_rtc_residence(
        &mut self,
        _profile: SignalingProtocol,
    ) -> Result<
        (
            RoutePartition,
            Option<pulsebeam_runtime::rt::ResidentReservation>,
        ),
        ControllerError,
    > {
        #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
        let forced = if _profile == SignalingProtocol::State {
            self.admission_placement
                .as_mut()
                .map(|placement| {
                    placement
                        .order
                        .pop_front()
                        .ok_or(ControllerError::ServiceUnavailable)
                })
                .transpose()?
        } else {
            None
        };
        #[cfg(not(any(feature = "sim", all(test, feature = "transport-conformance"))))]
        let forced = None;
        if let Some(admissions) = &mut self.rtc_admissions {
            return admissions
                .reserve(forced)
                .map(|(shard, reservation)| (shard, Some(reservation)))
                .map_err(|_| ControllerError::ServiceUnavailable);
        }
        #[cfg(test)]
        if !self.peer.updates.is_empty() {
            let mut live = vec![0usize; self.peer.updates.len()];
            for connection in self.core.registry.connections() {
                if let Some(count) = live.get_mut(connection.shard_id.index()) {
                    *count += 1;
                }
            }
            if let Some((index, _)) = live.into_iter().enumerate().min_by_key(|&(_, count)| count) {
                return Ok((RoutePartition::new(index), None));
            }
        }
        Err(ControllerError::ServiceUnavailable)
    }

    fn begin_create_participant(
        &mut self,
        mut state: ParticipantState,
        offer: String,
    ) -> Result<PendingMaterialization, ControllerError> {
        if state.authorization.as_ref().is_some_and(|lease| {
            !lease.matches_participant(state.room_id, state.participant_id)
                || !lease.allows_current_room()
        }) {
            return Err(ControllerError::AuthorizationRejected);
        }
        let control_capabilities = if state.profile == SignalingProtocol::State {
            if offer.len() > MAX_NATIVE_SDP_BYTES {
                return Err(NegotiatorError::InvalidResources.into());
            }
            if let Some(lease) = state.authorization.as_ref() {
                lease
                    .native_expiry()
                    .map_err(|_| ControllerError::AuthorizationRejected)?;
            }
            Some(
                state
                    .rtp_capabilities
                    .take()
                    .ok_or(NegotiatorError::InvalidResources)?,
            )
        } else {
            None
        };
        let scope = match state.room_id {
            Some(room) => Self::admission_room(room, state.authorization.as_ref())?.into(),
            None if state.profile != SignalingProtocol::Whip => crate::entity::ConnectionScope {
                project: state
                    .authorization
                    .as_ref()
                    .ok_or(ControllerError::AuthorizationRejected)?
                    .authority
                    .project_id,
                room: None,
            },
            None => return Err(ControllerError::AuthorizationRejected),
        };
        let participant_id = state.participant_id;
        let whep_bindings = match (&state.selection, state.profile) {
            (super::sdp::Selection::Native, SignalingProtocol::State)
            | (super::sdp::Selection::Whip(_), SignalingProtocol::Whip) => Default::default(),
            (super::sdp::Selection::Whep(sources), SignalingProtocol::Whep)
                if scope.room.is_none() =>
            {
                self.resolve_whep_sources(
                    sources,
                    scope.project,
                    state
                        .authorization
                        .as_ref()
                        .ok_or(ControllerError::AuthorizationRejected)?,
                )?
            }
            _ => return Err(NegotiatorError::InvalidResources.into()),
        };
        self.check_connection_capacity()?;
        let (shard, residence) = self.reserve_rtc_residence(state.profile)?;
        let at = self
            .clock
            .observe_execution(pulsebeam_runtime::net::ReceiveTime::now());
        let now = at.monotonic;
        let rtp_capabilities = control_capabilities
            .as_ref()
            .map(crate::control::rtp::transport_capabilities)
            .transpose()
            .map_err(|_| NegotiatorError::InvalidResources)?;
        let address = self.core.reserve_transport(shard, now);
        let Some(ufrag) = self.core.reserve_ice_ufrag(
            self.cluster_id,
            self.node_id,
            crate::ice_aliases::Target {
                address,
                connection: state.connection_id,
            },
            now,
        ) else {
            self.core.release_transport(address, now);
            return Err(ControllerError::ServiceUnavailable);
        };
        let creds = ufrag.into_ice_creds();
        let (mut rtc, answer, mut resources) =
            match self
                .negotiator
                .create_answer(offer, creds, at, rtp_capabilities)
            {
                Ok(value) => value,
                Err(error) => {
                    self.core.release_transport(address, now);
                    return Err(error.into());
                }
            };
        let selected_media = match &state.selection {
            super::sdp::Selection::Native => Ok(()),
            super::sdp::Selection::Whip(overrides) => resources
                .name_whip_tracks(&rtc.session, overrides)
                .map_err(Into::into),
            super::sdp::Selection::Whep(_) => resources
                .bind_whep(&whep_bindings)
                .map_err(ControllerError::from)
                .and_then(|()| self.validate_whep_codecs(&rtc.session, &whep_bindings)),
        };
        if let Err(error) = selected_media {
            self.core.release_transport(address, now);
            return Err(error);
        }
        if !resources.publications_allowed(
            state.profile,
            state.authorization.as_ref().map_or(
                &super::permissions::ResourcePermissions::Denied,
                AuthorizationLease::permissions,
            ),
        ) {
            self.core.release_transport(address, now);
            return Err(ControllerError::AuthorizationRejected);
        }
        if control_capabilities.is_some() && answer.len() > MAX_NATIVE_SDP_BYTES {
            self.core.release_transport(address, now);
            return Err(NegotiatorError::InvalidResources.into());
        }
        if let Some(capabilities) = control_capabilities {
            if let Err(error) = rtc
                .connection
                .update_rtp(pulsebeam_rtc::RtpConfigurationPatch::default())
            {
                self.core.release_transport(address, now);
                return Err(match error {
                    pulsebeam_rtc::RtpConfigurationError::Capacity => {
                        ControllerError::ServiceUnavailable
                    }
                    pulsebeam_rtc::RtpConfigurationError::CapabilityState
                    | pulsebeam_rtc::RtpConfigurationError::ConnectionState => {
                        ControllerError::Unknown("native RTP initialization failed".to_owned())
                    }
                    _ => NegotiatorError::InvalidResources.into(),
                });
            }
            resources.native_rtp_capabilities = Some(capabilities);
            let signaling = crate::participant::signaling::native_signaling_config();
            resources.signaling_channel = Some(
                crate::participant::signaling::SignalingChannel::compile(&signaling),
            );
            if let Err((reason, _)) = rtc.connection.open_data_channel(now.into(), signaling) {
                self.core.release_transport(address, now);
                return Err(match reason {
                    pulsebeam_rtc::WriteError::InvalidState => {
                        NegotiatorError::InvalidResources.into()
                    }
                    _ => ControllerError::ServiceUnavailable,
                });
            }
        }
        let connection_id = state.connection_id;
        let authorization = state.authorization.clone();
        let profile = state.profile;
        let native = if let Some(capabilities) = resources.native_rtp_capabilities.take() {
            let (control, endpoint) =
                super::native::handoff::pair(connection_id, self.native_ready_tx());
            resources.native_handoff = Some(endpoint);
            let Ok(mut native) = StateProtocolHandler::new(
                participant_id,
                state.room_id,
                Some(capabilities),
                control,
            ) else {
                self.core.release_transport(address, now);
                return Err(ControllerError::ServiceUnavailable);
            };
            if let Some(lease) = authorization.as_ref() {
                let initialized = lease.native_expiry().ok().and_then(|expiry| {
                    native
                        .model
                        .authorization(expiry, lease.revision, lease.permissions().clone())
                        .ok()
                });
                if initialized.is_none() {
                    self.core.release_transport(address, now);
                    return Err(ControllerError::AuthorizationRejected);
                }
            }
            Some(native)
        } else {
            None
        };
        let ingress = self.core.ice_ingress(crate::ice_aliases::Target {
            address,
            connection: state.connection_id,
        });
        let mut config = self.core.prepare_participant(rtc, resources, state, scope);
        config.residence = residence;
        let (ack_tx, ack_rx) = oneshot::channel();
        Ok(PendingMaterialization {
            native,
            shard,
            request: Some(MaterializationRequest::Rtc(rtc_install::Request {
                transport: address,
                ingress,
                config: Box::new(config),
                ack: ack_tx,
            })),
            ack: Some(ack_rx),
            participant: participant_id,
            claim: ownership::ClaimRank::root(connection_id),
            authorization,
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
        let result = self.commit_applied_materialization(pending, publication.target(), wall_now);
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
        mut pending: PendingMaterialization,
        installed: ownership::Incarnation,
        wall_now: SystemTime,
    ) -> Result<String, ControllerError> {
        let participant_id = installed.participant;
        for (_, &(room, publication)) in pending.whep_bindings.iter() {
            if self
                .lifecycle
                .network_source(room, publication, &self.core.registry)
                .is_none()
            {
                return Err(ControllerError::SourceUnavailable);
            }
        }
        let previous = if let Some(room) = pending.scope.joined_room() {
            self.commit_candidate(
                participant_id,
                room,
                pending.shard,
                installed.transport,
                pending.claim,
                pending.authorization.take(),
                pending.profile,
                wall_now,
            )?
        } else {
            let lease = pending
                .authorization
                .take()
                .ok_or(ControllerError::AuthorizationRejected)?;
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
                    pending.shard,
                    installed.transport,
                    installed.connection,
                    pending.profile,
                )
                .map_err(|_| ControllerError::Superseded)?;
            self.record_admitted_authorization(participant_id, pending.connection_id(), lease);
            None
        };
        if let Some(previous) = previous {
            self.retire_defeated_lineage(&previous, pending.claim);
            self.terminate_incarnation(
                participant_id,
                previous,
                false,
                ConnectionEnd::Replaced(Some(pending.connection_id())),
            );
        }
        if let Some(mut native) = pending.native.take() {
            native
                .model
                .identify(pending.scope.project, pending.connection_id());
            let _ = native.handoff.rearm();
            self.native_connections.insert(
                pending.connection_id(),
                NativeService {
                    handler: native,
                    deadline: None,
                },
            );
        }
        self.publish_staged();
        let now = pulsebeam_runtime::time::Instant::now();
        for (_, &(source_room, track)) in pending.whep_bindings.iter() {
            let Some(reference) = whep_reference(track.kind()) else {
                continue;
            };
            let outcomes = self.lifecycle.set_owned_subscription(
                pending.connection_id(),
                super::topology::OwnedSubscription {
                    source_room,
                    subscriber: participant_id,
                    reference,
                    track,
                    enabled: true,
                },
                &self.core.registry,
                now,
            );
            for outcome in outcomes {
                self.publish_track_lifecycle(outcome);
            }
        }
        Ok(pending.answer)
    }

    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    fn observe_admission_residence(
        &self,
        shard: RoutePartition,
        connection: ConnectionId,
        rtc_resident: Option<usize>,
    ) {
        if let Some(placement) = &self.admission_placement
            && let Some(port) = placement.ports.iter().find(|port| port.route == shard)
        {
            let _ = placement.active.try_send(crate::node::AdmissionResidence {
                connection,
                service: port.service,
                worker: port.worker,
                socket_service: port.socket_service,
                rtc_resident,
            });
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the commit fence checks one complete prepared connection incarnation"
    )]
    fn commit_candidate(
        &mut self,
        participant_id: ParticipantId,
        room: ProjectRoomKey,
        shard: RoutePartition,
        transport: crate::route::NodeTransportAddress,
        claim: ownership::ClaimRank,
        authorization: Option<AuthorizationLease>,
        profile: SignalingProtocol,
        wall_now: SystemTime,
    ) -> Result<Option<crate::control::registry::ParticipantMeta>, ControllerError> {
        let connection_id = claim.connection();
        if authorization.as_ref().is_some_and(|lease| {
            lease.authority.project_id != room.project
                || !lease.matches_endpoint(room, participant_id)
                || !lease.allows_current_room()
        }) {
            return Err(ControllerError::AuthorizationRejected);
        }
        if authorization
            .as_ref()
            .is_some_and(|lease| lease.is_expired_at(wall_now))
        {
            return Err(ControllerError::AuthorizationExpired);
        }
        if profile == SignalingProtocol::State
            && let Some(lease) = authorization.as_ref()
        {
            lease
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
            .commit_ranked_candidate(participant_id, room, shard, transport, claim, profile)
            .map_err(|_| ControllerError::Superseded)?;
        if let Some(lease) = authorization {
            self.record_admitted_authorization(participant_id, connection_id, lease);
        }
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
        Ok(previous)
    }

    fn record_admitted_authorization(
        &mut self,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        lease: AuthorizationLease,
    ) {
        let deadline = lease.deadline();
        let project = lease.authority.project_id;
        let jti = lease.authority.token_id;
        self.core
            .registry
            .update_authorization(&participant_id, connection_id, lease);
        self.authorization_expiries.insert(AuthorizationExpiryWork {
            deadline,
            participant_id,
            connection_id,
        });
        log::credential_event(true, project, jti, connection_id);
    }

    fn candidate_is_newer(&self, endpoint: EndpointKey, claim: ownership::ClaimRank) -> bool {
        let now = pulsebeam_runtime::time::Instant::now();
        let remote_allows_admission = match self.network.receipt_trust.as_ref() {
            // A newer connection ID or a successor receipt is not proof that a
            // remote publisher has stopped. Do not preempt a live remote claim.
            Some(ownership::receipt::Authority::Provisioned(trust)) => {
                use ownership::receipt::PeerTrust as _;
                self.handoff_permits(endpoint, trust.issuer(), claim.connection())
                    && self
                        .network
                        .observations
                        .highest(endpoint, now, |_| true)
                        .is_none()
                    && self.network.check_provisioned_claim_views(
                        trust,
                        now,
                        Some(claim.connection()),
                    )
            }
            _ => self
                .network
                .observations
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
        let ownership::receipt::Authority::Provisioned(trust) =
            self.network.receipt_trust.as_ref()?
        else {
            return None;
        };
        self.network
            .publisher_handoffs
            .local_target(endpoint, trust.issuer())
    }

    fn reserved_handoff_connection(&self, endpoint: EndpointKey) -> Option<ConnectionId> {
        use ownership::receipt::PeerTrust as _;
        let ownership::receipt::Authority::Provisioned(trust) =
            self.network.receipt_trust.as_ref()?
        else {
            return None;
        };
        self.network
            .publisher_handoffs
            .reserved_connection(endpoint, trust.issuer())
    }

    fn handoff_permits(
        &self,
        endpoint: EndpointKey,
        issuer: ownership::receipt::Issuer,
        connection: ConnectionId,
    ) -> bool {
        self.network
            .publisher_handoffs
            .permits(endpoint, issuer, connection)
    }

    fn begin_patch_participant(
        &mut self,
        state: ParticipantState,
        offer: String,
    ) -> Result<PendingMaterialization, ControllerError> {
        let current = self
            .core
            .registry
            .get_endpoint(EndpointKey {
                room: Self::admission_room(
                    state
                        .room_id
                        .ok_or(ControllerError::AuthorizationRejected)?,
                    state.authorization.as_ref(),
                )?,
                participant: state.participant_id,
            })
            .map(|meta| meta.connection_id);
        if current != state.old_connection_id {
            return Err(ControllerError::Superseded);
        }
        self.begin_create_participant(state, offer)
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
        self.terminate_incarnation(participant, meta, true, ConnectionEnd::Closed);
    }

    fn terminate_incarnation(
        &mut self,
        participant: ParticipantId,
        meta: crate::control::registry::ParticipantMeta,
        remove_current: bool,
        end: ConnectionEnd,
    ) {
        if let Some(transport) = meta.transport {
            self.core.withdraw_ice_alias(crate::ice_aliases::Target {
                address: transport,
                connection: meta.connection_id,
            });
            let target = TransportCutoffTarget {
                connection: meta.connection_id,
                transport,
            };
            self.retiring_transports.retain(target);
            if let Some(endpoint) = meta.endpoint() {
                self.retiring_transports.withdraw(endpoint, target);
            }
            self.ownership.withdraw_incarnation(
                ownership::Incarnation {
                    participant,
                    connection: meta.connection_id,
                    transport,
                },
                meta.endpoint().zip(meta.claim),
            );
        }
        let ordered = self
            .lifecycle
            .interests
            .withdraw_ordered_connection(meta.connection_id);
        if !ordered.is_empty() {
            self.publish_staged();
            let generation = self.lifecycle.next_generation();
            for ready in ordered {
                self.stage_ordered_withdrawal(generation, ready, false);
            }
            self.publish_staged();
        }
        let native = self.retire_native_connection(meta.connection_id);
        if let Some(lease) = meta.authorization.as_ref() {
            self.authorization_expiries
                .remove(&AuthorizationExpiryWork {
                    deadline: lease.deadline(),
                    participant_id: participant,
                    connection_id: meta.connection_id,
                });
        }
        let sources: Vec<_> = meta
            .scope
            .joined_room()
            .into_iter()
            .flat_map(|room| {
                self.lifecycle
                    .publisher_sources(room, participant, meta.connection_id)
            })
            .map(|track| track.meta().clone())
            .collect();
        let mut outcomes = self.lifecycle.remove_connection(
            meta.endpoint(),
            meta.connection_id,
            &self.core.registry,
            pulsebeam_runtime::time::Instant::now(),
        );
        for source in sources {
            self.observe_native_source(&source, false);
        }
        let generation = outcomes
            .first()
            .map(|outcome| outcome.generation)
            .unwrap_or_else(|| self.lifecycle.next_generation());
        if let Some(outcome) = outcomes.first()
            && outcome.generation == generation
        {
            let outcome = outcomes.remove(0);
            self.apply_track_lifecycle(outcome);
        }
        if remove_current {
            let _ = self
                .core
                .remove_incarnation(&participant, meta.connection_id);
        }
        self.publish_staged();
        for outcome in outcomes {
            self.publish_track_lifecycle(outcome);
        }
        if remove_current && let Some(endpoint) = meta.endpoint() {
            self.reconcile_peer_source_changes(
                BTreeSet::from([endpoint]),
                pulsebeam_runtime::time::Instant::now(),
            );
        }
        if meta.authorization.is_some() {
            log::connection_ended(meta.scope.project, meta.connection_id, end);
        }
        if let (Some(native), Some(reason)) = (native, end.native_close())
            && self.begin_native_retirement(participant, meta.clone(), native.handler, reason)
        {
            return;
        }
        self.retire_participant_transport(participant, &meta);
    }

    fn retire_participant_transport(
        &mut self,
        participant: ParticipantId,
        meta: &crate::control::registry::ParticipantMeta,
    ) {
        let Some(address) = meta.transport else {
            return;
        };
        let incarnation = ownership::Incarnation {
            participant,
            connection: meta.connection_id,
            transport: address,
        };
        let target = TransportCutoffTarget {
            connection: incarnation.connection,
            transport: address,
        };
        let retained = meta
            .endpoint()
            .filter(|&endpoint| self.retiring_transports.contains(endpoint, target));
        let owned = self.ownership.has_incarnation(incarnation);
        let local_cutoff = !owned || retained.is_none();
        let holders = if local_cutoff {
            self.snapshot_holders(incarnation).map(|(_, proofs)| proofs)
        } else {
            None
        };
        let generation = self.lifecycle.next_generation();
        if let Some(update) = self.peer.updates.get_mut(meta.shard_id.index()) {
            update.stage_participant_retirement(generation, target);
            if local_cutoff {
                // This receipt belongs to the same generation as the exact removal.
                let applied = update.stage_transport_cutoff(generation, target);
                self.retiring_transports
                    .expect_local_cutoff(retained, target, applied, holders);
            }
            self.mark_update_touched(meta.shard_id);
            self.publish_staged();
        }
        self.ownership.queue_retirement(incarnation);
    }

    fn complete_transport_holder_cutoff(&mut self, connection: ConnectionId) {
        if let Some((endpoint, target)) = self.retiring_transports.confirm_holders(connection) {
            self.complete_local_transport_cutoff(endpoint, target);
        }
    }

    fn observe_local_transport_cutoff(
        &mut self,
        endpoint: Option<EndpointKey>,
        target: TransportCutoffTarget,
        result: transport_retirement::LocalCutoffResult,
    ) {
        use transport_retirement::LocalCutoffResult;
        match result {
            LocalCutoffResult::Drained => self.complete_local_transport_cutoff(endpoint, target),
            LocalCutoffResult::Failed => {
                if let Some(endpoint) = endpoint
                    && self.retiring_transports.reject(endpoint, target)
                {
                    self.observe_rtc_predecessor(endpoint, target, false);
                }
            }
            LocalCutoffResult::WaitingForHolders => {}
        }
    }

    fn complete_local_transport_cutoff(
        &mut self,
        endpoint: Option<EndpointKey>,
        target: TransportCutoffTarget,
    ) {
        if let Some(endpoint) = endpoint {
            self.complete_transport_retirement(endpoint, target);
        } else {
            self.release_retiring_transport(target);
        }
    }

    fn complete_transport_retirement(
        &mut self,
        endpoint: EndpointKey,
        target: TransportCutoffTarget,
    ) {
        if self.retiring_transports.complete(endpoint, target) {
            self.release_retiring_transport(target);
            self.observe_rtc_predecessor(endpoint, target, true);
        }
    }

    fn release_retiring_transport(&mut self, target: TransportCutoffTarget) {
        if self.retiring_transports.release(target) {
            self.core
                .release_transport(target.transport, Instant::now());
        }
    }

    fn observe_rtc_predecessor(
        &mut self,
        endpoint: EndpointKey,
        target: TransportCutoffTarget,
        drained: bool,
    ) {
        for work in &mut self.materializations {
            if let Some(barrier) = &mut work.rtc_barrier
                && barrier.endpoint == endpoint
                && barrier.target == target
                && barrier.drained.is_none()
            {
                barrier.drained = Some(drained);
            }
        }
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
            let Some(lease) = meta.authorization.as_ref() else {
                continue;
            };
            if lease.is_expired_at(wall_now) {
                self.terminate_incarnation(
                    work.participant_id,
                    meta,
                    true,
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
        "how long required shard materialization admission and acknowledgement took"
    );
}

async fn drain_cutoffs(acks: &mut Vec<NativeCutoffReceipt>) -> bool {
    let mut success = true;
    while let Some(ack) = acks.last_mut() {
        success &= match ack {
            NativeCutoffReceipt::Shard(applied) => applied.await.is_ok(),
            NativeCutoffReceipt::Ordered { target, applied } => {
                applied.await.is_ok_and(|retired| retired == *target)
            }
        };
        acks.pop();
    }
    success
}

async fn complete_native_delete(
    mut acks: Vec<NativeCutoffReceipt>,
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
    // A timed-out caller does not free the credit for fences still retained in shard lanes.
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
    use crate::{
        control::registry::CommitCandidateError, entity::RoomId,
        fabric_node::fabric_owner::revision::revision_channel,
    };

    mod catalog_tests;
    mod cross_residence;
    mod permissions;

    impl ControllerActor<'_> {
        #[allow(
            clippy::too_many_arguments,
            reason = "test setup supplies the same complete incarnation as the production commit fence"
        )]
        fn commit_fixture_candidate(
            &mut self,
            participant_id: ParticipantId,
            room_id: RoomId,
            shard: RoutePartition,
            transport: crate::route::NodeTransportAddress,
            connection_id: ConnectionId,
            authorization: Option<AuthorizationLease>,
            profile: SignalingProtocol,
            wall_now: SystemTime,
        ) -> Result<Option<crate::control::registry::ParticipantMeta>, ControllerError> {
            let room = Self::admission_room(room_id, authorization.as_ref())?;
            self.commit_candidate(
                participant_id,
                room,
                shard,
                transport,
                ownership::ClaimRank::root(connection_id),
                authorization,
                profile,
                wall_now,
            )
        }
    }

    pub(super) fn fixture_fabric(shard_count: usize) -> FabricRuntime {
        let updates = (0..shard_count)
            .map(|index| revision_channel(RoutePartition::new(index)).0)
            .collect();
        FabricRuntime::new(
            PeerNetwork::new(),
            crate::control::peer_io::PeerIo::new(updates),
        )
    }

    fn actor(fabric: &mut FabricRuntime) -> ControllerActor<'_> {
        actor_with_shards(fabric, 1)
    }

    pub(super) fn regional_origin_publisher(
        fabric: &mut FabricRuntime,
        now: pulsebeam_runtime::time::Instant,
        wall: SystemTime,
        expiry: u64,
    ) -> (
        ControllerActor<'_>,
        ProjectRoomKey,
        crate::route::publication::PublisherAnchor,
    ) {
        use crate::{
            entity::TrackKind, fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
        };
        use pulsebeam_fabric::media::fanout::Emission;

        let mut actor = actor_with_shards(fabric, 1);
        let room = RoomId::new("stage").unwrap();
        let scope = ProjectRoomKey::fixture(room);
        let participant = ParticipantId::new("publisher").unwrap();
        let connection = connection_id(1);
        let shard = RoutePartition::new(0);
        let transport = actor.core.reserve_transport(shard, now);
        actor
            .commit_fixture_candidate(
                participant,
                room,
                shard,
                transport,
                connection,
                Some(authorization_lease(
                    expiry,
                    wall,
                    now,
                    "stage",
                    room,
                    participant,
                )),
                SignalingProtocol::State,
                wall,
            )
            .unwrap();
        actor.core.registry.mark_materialized(&participant);
        let meta = crate::track::TrackMeta {
            room: scope,
            id: connection.fixture_publication(TrackKind::Audio, "feed"),
            origin: participant,
            connection_id: connection,
            track_id: Some(crate::entity::TrackId::new("feed").unwrap()),
        };
        let publication = meta.id;
        actor.handle_shard_event((
            shard,
            RoutingFact::TrackPublished(crate::control::native::fixture::audio_track(meta.clone())),
        ));
        assert!(
            actor
                .lifecycle
                .set_local_rtp_source(
                    &meta,
                    RtpSourceEncoding {
                        primary: 73_u32.into(),
                        rid: None,
                        payload_type: 111_u8.into(),
                    },
                    std::num::NonZeroU64::MIN,
                    Emission::new(pulsebeam_core::fabric::Profile::Opus, &[]).unwrap(),
                    &actor.core.registry,
                    now,
                )
                .is_some()
        );
        let (_, publisher) = actor
            .lifecycle
            .network_publisher_anchor(scope, publication, &actor.core.registry)
            .unwrap();
        (actor, scope, publisher)
    }

    #[test]
    fn quic_bootstrap_is_exact_and_does_not_charge_connection_capacity() {
        use crate::native_quic::owner::{AdmissionStep, InstallPort};

        let rendezvous = || {
            let (sender, resident) = mailbox::bounded(std::num::NonZeroUsize::MIN);
            (InstallPort::new(&sender), resident)
        };
        let mut actor_fabric = fixture_fabric(1);
        let (mut actor, mut shards) = actor_with_receivers(&mut actor_fabric, 1);
        actor.set_max_connections(std::num::NonZeroUsize::new(1));
        let shard_rx = shards.first_mut().unwrap();
        let now = pulsebeam_runtime::time::Instant::now();
        let wall = SystemTime::now();
        let issued_at = wall.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let room = RoomId::new("stage").unwrap();
        let scope = ProjectRoomKey::fixture(room);
        let registry = KeyRegistry::new(
            scope.project,
            vec![pulsebeam_core::auth::KeyRegistryEntry {
                key_id: *pulsebeam_core::auth::DEVELOPMENT_API_KEY_ID,
                public_key: *pulsebeam_core::auth::DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )
        .unwrap();
        let sign = |name| {
            pulsebeam_server::sign_participant_token(
                &pulsebeam_server::insecure_dev_api_key().unwrap(),
                &full_grants("stage"),
                name,
                issued_at.saturating_add(3_600),
            )
            .unwrap()
            .token
        };
        let token = sign("alice");
        let spare_token = sign("bob");
        let principal = authenticate_participant_token(&registry, &token, issued_at).unwrap();
        let spare_principal =
            authenticate_participant_token(&registry, &spare_token, issued_at).unwrap();
        assert!(matches!(
            actor.issue_quic_placement(principal.clone(), Some(room), None, wall),
            Err(ControllerError::ServiceUnavailable)
        ));
        actor.set_ownership_mode(OwnershipMode::Standalone);
        let shard = RoutePartition::new(0);
        let (writer, updates) = revision_channel(shard);
        actor.peer.updates[0] = writer;
        let mut execution = crate::fabric_node::core::RoutingFixture::new(
            shard,
            4,
            1,
            crate::clock::WallAnchor::new(wall, now),
            updates,
        );
        actor.set_quic_authority(
            Some(("edge.example".to_owned(), 9443)),
            crate::quic_routes::QuicRoutes::new(),
            vec![
                crate::socket_ingress::SocketAddress::prepare(core::num::NonZeroUsize::MIN)
                    .unwrap(),
            ],
        );
        let participant = *principal.participant_id();
        let result = actor
            .issue_quic_placement(principal.clone(), Some(room), None, wall)
            .unwrap();
        assert_eq!((result.host.as_str(), result.port), ("edge.example", 9443));
        assert_eq!(actor.core.registry.room_catalog_version(scope), 0);
        assert_eq!(actor.core.registry.connections().count(), 0);
        assert!(
            actor.check_connection_capacity().is_ok(),
            "a placement is not a connection"
        );
        let expiry = actor.quic_placements.deadline().unwrap();
        assert!(expiry > now);
        actor.set_key_registry(Some(registry));
        let proof_text = result.proof.encode();
        let request = pulsebeam_agent_quic::records::Admit {
            fabric: pulsebeam_agent_quic::data_bindings::FabricOffer::CURRENT,
            attempt: std::num::NonZeroU64::MIN,
            room: Some("stage"),
            owner: &proof_text,
            token: &token,
            successor: None,
        };
        use pulsebeam_agent_quic::records::Denial;
        let body = request.encode().unwrap();
        let admitted = actor
            .preflight_quic_redeem(result.bootstrap, &body, wall, now)
            .unwrap();
        assert_eq!(admitted.target.scope, scope.into());
        assert_eq!(admitted.target.participant, participant);
        assert_eq!(admitted.proof, result.proof);
        assert_eq!(admitted.sequence, request.attempt);
        assert!(admitted.lease.matches_participant(Some(room), participant));
        assert_eq!(
            admitted.binding,
            ownership::RequestBinding::for_quic(&body).unwrap()
        );
        assert!(admitted.successor_receipt.is_none());

        let spare = actor
            .issue_quic_placement(spare_principal, Some(room), None, wall)
            .unwrap();
        assert_ne!(spare.bootstrap, result.bootstrap);

        assert_eq!(
            actor
                .preflight_quic_redeem(spare.bootstrap, &body, wall, now)
                .err(),
            Some(Denial::Placement)
        );
        assert_eq!(
            actor
                .preflight_quic_redeem(result.bootstrap, &body, wall, expiry)
                .err(),
            Some(Denial::Placement)
        );
        let wrong_room = pulsebeam_agent_quic::records::Admit {
            fabric: pulsebeam_agent_quic::data_bindings::FabricOffer::CURRENT,
            room: Some("other"),
            ..request
        }
        .encode()
        .unwrap();
        assert_eq!(
            actor
                .preflight_quic_redeem(result.bootstrap, &wrong_room, wall, now)
                .err(),
            Some(Denial::Denied)
        );
        assert_eq!(actor.core.registry.connections().count(), 0);
        let (reply, mut result_rx) = oneshot::channel();
        let (install, mut resident) = rendezvous();
        let command = AdmissionCommand::redeem_quic(quic_redeem::Command {
            shard,
            association: std::num::NonZeroU64::MIN,
            bootstrap: result.bootstrap,
            body: body.clone(),
            install,
            reply,
        });
        actor.process_admission(command, wall);
        assert!(matches!(
            result_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(actor.materializations.len(), 1);
        assert_eq!(actor.core.registry.connections().count(), 0);
        assert!(matches!(
            actor.check_connection_capacity(),
            Err(ControllerError::ConnectionCapacity)
        ));
        let spare_body = pulsebeam_agent_quic::records::Admit {
            owner: &spare.proof.encode(),
            token: &spare_token,
            ..request
        }
        .encode()
        .unwrap();
        let (reply, mut at_limit) = oneshot::channel();
        actor.process_admission(
            AdmissionCommand::redeem_quic(quic_redeem::Command {
                shard,
                association: std::num::NonZeroU64::new(3).unwrap(),
                bootstrap: spare.bootstrap,
                body: spare_body.clone(),
                install: rendezvous().0,
                reply,
            }),
            wall,
        );
        assert!(matches!(
            at_limit.try_recv().unwrap(),
            Err(Denial::Capacity)
        ));
        assert!(
            actor
                .preflight_quic_redeem(spare.bootstrap, &spare_body, wall, now)
                .is_ok()
        );
        let (reply, mut retry) = oneshot::channel();
        actor.process_admission(
            AdmissionCommand::redeem_quic(quic_redeem::Command {
                shard,
                association: std::num::NonZeroU64::new(2).unwrap(),
                bootstrap: result.bootstrap,
                body,
                install: rendezvous().0,
                reply,
            }),
            wall,
        );
        assert!(matches!(retry.try_recv().unwrap(), Err(Denial::Placement)));
        let Ok(AdmissionStep::Install(install)) = resident.try_recv() else {
            panic!("install was not offered to the redeeming association");
        };
        assert_eq!(install.association, std::num::NonZeroU64::MIN);
        assert_eq!(install.bootstrap, result.bootstrap);
        drop(install); // Residence disappeared before acknowledging installation.
        actor.advance_materializations();
        assert!(matches!(
            result_rx.try_recv().unwrap(),
            Err(Denial::Capacity)
        ));
        assert!(matches!(
            actor.check_connection_capacity(),
            Err(ControllerError::ConnectionCapacity)
        ));
        execution.apply_updates(usize::MAX);
        actor.advance_materializations();
        assert!(actor.check_connection_capacity().is_ok());
        assert!(
            actor
                .preflight_quic_redeem(spare.bootstrap, &spare_body, wall, now)
                .is_ok()
        );
        let spare_expiry = actor.quic_placements.deadline().unwrap();
        actor.quic_placements.expire(spare_expiry, 1);
        assert!(actor.quic_placements.deadline().is_none());
        assert_eq!(actor.core.registry.room_catalog_version(scope), 0);

        let (failed_ticket, failed_incarnation) = actor.ownership.next_retirement().unwrap();
        actor.ownership.start_retirement(&failed_ticket);
        actor
            .ownership
            .finish_retirement(&failed_ticket, failed_incarnation, true, now);
        let next = actor
            .issue_quic_placement(principal, Some(room), None, wall)
            .unwrap();
        let owner = next.proof.encode();
        let attempt = pulsebeam_agent_quic::records::Admit {
            fabric: pulsebeam_agent_quic::data_bindings::FabricOffer::CURRENT,
            owner: &owner,
            ..request
        }
        .encode()
        .unwrap();
        let (reply, mut accepted) = oneshot::channel();
        let (install, mut resident) = rendezvous();
        let association = std::num::NonZeroU64::new(3).unwrap();
        actor.process_admission(
            AdmissionCommand::redeem_quic(quic_redeem::Command {
                shard,
                association,
                bootstrap: next.bootstrap,
                body: attempt.clone(),
                install,
                reply,
            }),
            wall,
        );
        assert!(
            shard_rx.take().is_none(),
            "QUIC uses its association rendezvous"
        );
        let Ok(AdmissionStep::Install(request)) = resident.try_recv() else {
            panic!("install was not offered to the new association");
        };
        assert_eq!(request.association, association);
        assert_eq!(request.bootstrap, next.bootstrap);
        let crate::native_quic::owner::Install {
            connection, ack, ..
        } = *request;
        actor.advance_materializations();
        assert!(matches!(
            accepted.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            actor
                .core
                .registry
                .get_incarnation(participant, connection)
                .is_none()
        );
        let _ = ack.send(true);
        actor.advance_materializations();
        let result = accepted.try_recv().unwrap().unwrap();
        let result = pulsebeam_agent_quic::records::decode_admit_result(result.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(result.connection, *connection.as_bytes());
        assert_eq!(result.room, Some("stage"));
        assert!(
            actor
                .core
                .registry
                .get_incarnation(participant, connection)
                .is_some()
        );
        let (reply, mut replay) = oneshot::channel();
        actor.process_admission(
            AdmissionCommand::redeem_quic(quic_redeem::Command {
                shard,
                association: std::num::NonZeroU64::new(4).unwrap(),
                bootstrap: next.bootstrap,
                body: attempt,
                install: rendezvous().0,
                reply,
            }),
            wall,
        );
        assert!(matches!(replay.try_recv().unwrap(), Err(Denial::Placement)));
        actor.handle_shard_event((
            shard,
            RoutingFact::ParticipantClosed {
                participant,
                connection_id: connection,
            },
        ));
        assert!(
            actor
                .core
                .registry
                .get_incarnation(participant, connection)
                .is_none()
        );
    }

    fn actor_with_shards(fabric: &mut FabricRuntime, shard_count: usize) -> ControllerActor<'_> {
        assert_eq!(fabric.parts().1.updates.len(), shard_count);
        ControllerActor::for_edge(pulsebeam_runtime::rand::seeded_rng(19), Vec::new(), fabric)
    }

    fn actor_with_receivers(
        fabric: &mut FabricRuntime,
        shard_count: usize,
    ) -> (ControllerActor<'_>, Vec<rtc_install::Resident>) {
        let (ports, installs) = (0..shard_count).map(|_| rtc_install::rendezvous()).unzip();
        let mut actor = actor_with_shards(fabric, shard_count);
        actor.rtc_installs = ports;
        (actor, installs)
    }

    fn take_rtc_offer(residents: &mut [rtc_install::Resident]) -> (usize, rtc_install::Offer) {
        residents
            .iter_mut()
            .enumerate()
            .find_map(|(index, resident)| resident.take().map(|offer| (index, offer)))
            .expect("missing RTC install offer")
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn native_exact_reception_and_discovery_scopes_use_authoritative_source_facts() {
        use crate::control::native::{
            ExecutionAction, ExecutionCompletion, PreparedResource, ReceiverPreparation,
            ResourceExecution, handoff,
        };
        use crate::entity::{ParticipantId, TrackKind};
        use crate::participant::policy::ReceiverExecution;
        use crate::participant::signaling::SignalingProgress;
        use pulsebeam_proto::state::{self as wire, codec};

        for (source_published, same_room) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut actor_fabric = fixture_fabric(2);
            let mut actor = actor_with_shards(&mut actor_fabric, 2);
            let room = RoomId::new(if same_room {
                "source-authority"
            } else {
                "subscriber-room"
            })
            .unwrap();
            let source_room = RoomId::new("source-authority").unwrap();
            let publisher = ParticipantId::new("server-publisher").unwrap();
            let subscriber = ParticipantId::new("subscriber").unwrap();
            for (participant, connection, shard, participant_room) in [
                (publisher, connection_id(1), 0, source_room),
                (subscriber, connection_id(3), 1, room),
            ] {
                let address = actor.core.reserve_transport(
                    RoutePartition::new(shard),
                    pulsebeam_runtime::time::Instant::now(),
                );
                actor
                    .core
                    .registry
                    .commit_candidate(
                        participant,
                        ProjectRoomKey::fixture(participant_room),
                        RoutePartition::new(shard),
                        address,
                        connection,
                        SignalingProtocol::State,
                    )
                    .unwrap();
                actor.core.registry.mark_materialized(&participant);
            }
            let track = crate::control::native::fixture::audio_track(crate::track::TrackMeta {
                room: crate::entity::ProjectRoomKey::fixture(source_room),
                id: connection_id(1).fixture_publication_at(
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
                actor.handle_shard_event((
                    RoutePartition::new(0),
                    RoutingFact::TrackPublished(track.clone()),
                ));
            }
            let (controller, mut endpoint) =
                handoff::pair(connection_id(3), actor.native_ready_tx());
            let mut native = StateProtocolHandler::new(
                subscriber,
                Some(room),
                Some(crate::control::rtp::capabilities()),
                controller,
            )
            .unwrap();
            native
                .model
                .authorization(
                    i64::MAX,
                    1,
                    crate::control::native::ResourcePermissions::RoomBound,
                )
                .unwrap();
            actor.native_connections.insert(
                connection_id(3),
                NativeService {
                    handler: native,
                    deadline: None,
                },
            );
            assert!(endpoint.opened(handoff::Opened {
                channel: crate::media::ChannelId::from_value(0),
                at: pulsebeam_runtime::time::Instant::now()
            }));
            let request = wire::ClientStateBatch {
                records: vec![wire::ClientStateRecord {
                    owned: 1,
                    execution: None,
                    desired: Some(wire::DesiredState {
                        revision: 1,
                        value: Some(wire::desired_state::Value::Present(Box::new(
                            crate::control::native::fixture::audio_receiver(
                                track.id(),
                                "source-authority",
                            ),
                        ))),
                    }),
                }],
                ..Default::default()
            };
            assert!(endpoint.input(codec::encode_client(&request).unwrap()));
            actor.service_native_connections();
            let output = endpoint.output().unwrap();
            let mut records = codec::decode_server(&output.bytes).unwrap().records;
            if source_published {
                let ExecutionAction::Prepare {
                    work,
                    resource: PreparedResource::Receiver(ReceiverPreparation::Ready(plan)),
                } = endpoint.command().unwrap().into_action()
                else {
                    panic!("authoritative receiver preparation")
                };
                assert_eq!(plan.source.id(), track.id());
                assert_eq!(plan.source.meta().origin, publisher);
                assert_eq!(plan.source.meta().track_id, track.meta().track_id);
                assert!(endpoint.progress(SignalingProgress {
                    sequence: output.sequence,
                    cid: output.cid,
                    at: pulsebeam_runtime::time::Instant::now()
                }));
                assert!(
                    endpoint.fact(handoff::Fact::Completion(ExecutionCompletion {
                        work,
                        result: Ok(ResourceExecution::Receiver(ReceiverExecution {
                            source: track.id(),
                            enabled: true,
                            ready: false,
                            failed: false
                        })),
                        released: false,
                        unix_now: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_secs(),
                    }))
                );
                actor.service_native_connections();
                let confirmed = endpoint.output().unwrap();
                let batch = codec::decode_server(&confirmed.bytes).unwrap();
                let live = batch
                    .records
                    .iter()
                    .find_map(|record| match record.confirmed.as_ref()?.value.as_ref()? {
                        wire::confirmed_state::Value::Owned(live) => Some(live),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(
                    live.participant.as_ref().unwrap().participant_id,
                    publisher.as_str()
                );
                assert_eq!(
                    live.participant.as_ref().unwrap().room_id,
                    track.meta().room.room.as_str()
                );
                assert_eq!(live.track, crate::control::native::track_descriptor(&track));
                records.extend(batch.records);
                assert!(endpoint.progress(SignalingProgress {
                    sequence: confirmed.sequence,
                    cid: confirmed.cid,
                    at: pulsebeam_runtime::time::Instant::now(),
                }));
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
                actor.service_native_connections();
                let ExecutionAction::Retire(scope) = endpoint.command().unwrap().into_action()
                else {
                    panic!("permission reduction must dispatch retirement")
                };
                assert_eq!(scope.binding, 1);
                assert_eq!(scope.authorization, 2);
                let authorization = endpoint.output().unwrap();
                let batch = codec::decode_server(&authorization.bytes).unwrap();
                assert!(batch.records.iter().all(|record| !matches!(
                    record.key.as_ref().and_then(|key| key.key.as_ref()),
                    Some(wire::resource_key::Key::Owned(1))
                )));
                records.extend(batch.records);
                assert!(endpoint.progress(SignalingProgress {
                    sequence: authorization.sequence,
                    cid: authorization.cid,
                    at: pulsebeam_runtime::time::Instant::now()
                }));
                assert!(endpoint.fact(handoff::Fact::Resource(
                    crate::participant::policy::ResourceObservation::Released { binding: 1 }
                )));
                actor.service_native_connections();
                let revoked = endpoint.output().unwrap();
                let batch = codec::decode_server(&revoked.bytes).unwrap();
                assert!(batch.records.iter().any(|record| record.confirmed.as_ref().is_some_and(|value| matches!(&value.value, Some(wire::confirmed_state::Value::Absent(absent)) if absent.reason == wire::AbsenceReason::PermissionRevoked as i32))));
                records.extend(batch.records);
                assert!(endpoint.progress(SignalingProgress {
                    sequence: revoked.sequence,
                    cid: revoked.cid,
                    at: pulsebeam_runtime::time::Instant::now()
                }));
                if same_room {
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
                    let output = endpoint.output().unwrap();
                    let state = codec::decode_server(&output.bytes).unwrap();
                    assert!(state.records.iter().all(|record| !matches!(
                        record.key.as_ref().and_then(|key| key.key.as_ref()),
                        Some(wire::resource_key::Key::Publication(_))
                    )));
                    assert!(state.records.iter().all(|record| !matches!(
                        record.key.as_ref().and_then(|key| key.key.as_ref()),
                        Some(wire::resource_key::Key::Participant(id)) if id.participant_id == publisher.as_str()
                    )));
                    assert!(endpoint.command().is_none());
                }
            } else {
                assert!(endpoint.command().is_none());
            }
            assert!(records.iter().all(|record| !matches!(
                record.key.as_ref().and_then(|key| key.key.as_ref()),
                Some(wire::resource_key::Key::Publication(_))
            )));
            assert!(records.iter().all(|record| {
                match record.key.as_ref().and_then(|key| key.key.as_ref()) {
                    Some(wire::resource_key::Key::Participant(id)) => {
                        id.participant_id != publisher.as_str()
                    }
                    _ => true,
                }
            }));
        }
    }

    #[test]
    fn native_handler_rearms_bounded_source_lookup_refresh_until_drained() {
        use crate::control::native::handoff;
        use pulsebeam_proto::state::{self as wire, codec};

        let connection = connection_id(37);
        let (ready_tx, mut ready_rx) = mailbox::bounded(std::num::NonZeroUsize::new(4).unwrap());
        let (handoff, mut endpoint) = handoff::pair(connection, ready_tx);
        let participant = crate::entity::fixture_participant_id();
        let room = RoomId::new("handler-room").unwrap();
        let mut handler =
            StateProtocolHandler::new(participant, Some(room), None, handoff).unwrap();
        handler
            .model
            .authorization(
                10_000,
                1,
                crate::control::native::ResourcePermissions::RoomBound,
            )
            .unwrap();

        for start in (1_u64..=48).step_by(16) {
            let records = (start..start + 16)
                .map(|reference| wire::ClientStateRecord {
                    owned: reference,
                    execution: None,
                    desired: Some(wire::DesiredState {
                        revision: reference,
                        value: Some(wire::desired_state::Value::Present(Box::new(
                            wire::ResourceSpec {
                                settings: Some(wire::ResourceSettings {
                                    enabled: Some(true),
                                    receive: None,
                                }),
                                declaration: Some(
                                    wire::resource_spec::Declaration::LogicalSubscription(
                                        wire::LogicalSubscriptionSpec {
                                            source: Some(wire::LogicalSourceAddress {
                                                room: "handler-room".into(),
                                                participant_id: "publisher".into(),
                                                kind: wire::TrackKind::Data as i32,
                                                track_id: "label".into(),
                                            }),
                                        },
                                    ),
                                ),
                            },
                        ))),
                    }),
                })
                .collect();
            let bytes = codec::encode_client(&wire::ClientStateBatch {
                records,
                ..Default::default()
            })
            .unwrap();
            assert!(bytes.len() <= codec::MAX_FRAME_SIZE);
            assert!(handler.model.receive_input(&bytes, 1).unwrap().is_empty());
        }

        assert!(handler.handoff.schedule());
        assert_eq!(ready_rx.try_recv().unwrap(), connection);
        let branches = crate::control::native::DataBranchIds::default();
        handler
            .service(
                1,
                &branches,
                |_| None,
                |_, _| None,
                |_| None,
                |_, _, _, _| None,
            )
            .unwrap();
        assert!(handler.model.lookup_refresh_pending());
        assert_eq!(ready_rx.try_recv().unwrap(), connection);
        handler
            .service(
                1,
                &branches,
                |_| None,
                |_, _| None,
                |_| None,
                |_, _, _, _| None,
            )
            .unwrap();
        assert!(!handler.model.lookup_refresh_pending());
        assert!(!handler.model.preparation_pending(1));
        assert!(endpoint.command().is_none());
        assert!(ready_rx.try_recv().is_err());
    }

    #[test]
    fn native_readiness_overflow_retires_without_a_queued_wake_or_stale_deadline() {
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let (sender, receiver) = mailbox::bounded(std::num::NonZeroUsize::MIN);
        actor.native_ready = Some(NativeReadyLane {
            tx: sender,
            rx: receiver,
        });
        actor.native_ready_tx().try_send(connection_id(99)).unwrap();
        let participant = crate::entity::fixture_participant_id();
        let connection = connection_id(1);
        let room = RoomId::new("native-overflow").unwrap();
        let shard = RoutePartition::new(0);
        let transport = actor
            .core
            .reserve_transport(shard, pulsebeam_runtime::time::Instant::now());
        actor
            .commit_fixture_candidate(
                participant,
                room,
                shard,
                transport,
                connection,
                None,
                SignalingProtocol::State,
                SystemTime::now(),
            )
            .unwrap();
        let (handoff, endpoint) =
            super::super::native::handoff::pair(connection, actor.native_ready_tx());
        let native = StateProtocolHandler::new(participant, Some(room), None, handoff).unwrap();
        assert!(native.model.deadline().is_none());
        let previous = pulsebeam_runtime::time::Instant::now() + Duration::from_secs(60);
        actor.native_connections.insert(
            connection,
            NativeService {
                handler: native,
                deadline: Some(previous),
            },
        );
        actor.native_deadlines.insert((previous, connection));

        actor.finish_native_observation(connection, Ok(()));
        assert!(endpoint.failed());
        assert_eq!(actor.native_deadlines.len(), 1);
        assert!(!actor.native_deadlines.contains(&(previous, connection)));
        actor.service_native_connections();
        assert!(!actor.native_connections.contains_key(&connection));
        assert!(actor.core.registry.get_participant(&participant).is_none());
        assert!(actor.native_deadlines.is_empty());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn replacement_join_loss_and_shutdown_preserve_terminal_output_until_bounded_teardown() {
        use crate::participant::signaling::SignalingProgress;
        use pulsebeam_proto::state::{self, codec};

        for (acknowledge, revoke_join, shutdown) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (false, true, false),
            (true, false, true),
        ] {
            let mut actor_fabric = fixture_fabric(1);
            let mut actor = actor(&mut actor_fabric);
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
            let shard = RoutePartition::new(0);
            let old = connection_id(1);
            let winner = connection_id(2);
            let transport = actor
                .core
                .reserve_transport(shard, pulsebeam_runtime::time::Instant::now());
            actor
                .commit_fixture_candidate(
                    participant,
                    room,
                    shard,
                    transport,
                    old,
                    Some(lease.clone()),
                    SignalingProtocol::State,
                    wall,
                )
                .unwrap();
            let (handoff, mut endpoint) =
                super::super::native::handoff::pair(old, actor.native_ready_tx());
            let mut native =
                StateProtocolHandler::new(participant, Some(room), None, handoff).unwrap();
            native
                .model
                .authorization(
                    lease.native_expiry().unwrap(),
                    lease.revision(),
                    lease.permissions().clone(),
                )
                .unwrap();
            native.model.set_cid(
                crate::media::ChannelId::from_value(0),
                pulsebeam_runtime::time::Instant::now(),
            );
            native
                .service(
                    0,
                    &crate::control::native::DataBranchIds::default(),
                    |_| None,
                    |_, _| None,
                    |_| None,
                    |_, _, _, _| None,
                )
                .unwrap();
            let initial = endpoint.output().expect("initial session output in flight");
            assert_eq!(endpoint.take_wakeup().unwrap().try_recv(), Ok(()));
            actor.native_connections.insert(
                old,
                NativeService {
                    handler: native,
                    deadline: None,
                },
            );

            let source = permissions::source(
                room,
                participant,
                old,
                crate::entity::TrackKind::Data,
                "cleanup",
            );
            let outcome = actor
                .lifecycle
                .publish(source, &actor.core.registry, now)
                .unwrap();
            actor.publish_track_lifecycle(outcome);
            assert_eq!(
                actor
                    .lifecycle
                    .sources_in_room(ProjectRoomKey::fixture(room))
                    .count(),
                1
            );
            let (writer, updates) = revision_channel(shard);
            actor.peer.updates[0] = writer;
            let mut execution = crate::fabric_node::core::RoutingFixture::new(
                shard,
                4,
                1,
                crate::clock::WallAnchor::new(wall, now),
                updates,
            );
            let scope = EndpointKey {
                room: ProjectRoomKey::fixture(room),
                participant,
            };
            let retired = TransportCutoffTarget {
                connection: old,
                transport,
            };
            // A replacement requires a second unit, but revocation leaves only
            // the bounded terminal transport.
            let removes_current = revoke_join || shutdown;
            actor.set_max_connections(std::num::NonZeroUsize::new(if removes_current {
                1
            } else {
                2
            }));
            assert_eq!(actor.check_connection_capacity().is_ok(), !removes_current);
            let reason = if shutdown {
                actor.begin_shutdown().await;
                assert!(!actor.shutdown_drained());
                CloseReason::ReconstructionRequired
            } else if revoke_join {
                use pulsebeam_core::auth::grants::{Action, Grant, GrantSet};
                let mut joined = lease
                    .replacing((*lease.authority).clone(), wall, now)
                    .unwrap();
                joined.permissions = crate::control::permissions::ResourcePermissions::Grants {
                    joined_room: Some(RoomId::new("terminal-replacement").unwrap()),
                    grants: GrantSet::new(vec![
                        Grant::new(
                            vec!["terminal-replacement".into()],
                            vec![
                                Action::Join,
                                Action::Publish,
                                Action::Discover,
                                Action::Subscribe,
                            ],
                            None,
                            None,
                            None,
                        )
                        .unwrap(),
                    ])
                    .unwrap(),
                };
                actor
                    .install_authorization(participant, old, &lease, joined.clone())
                    .unwrap();
                assert_eq!(
                    actor
                        .core
                        .registry
                        .get_participant(&participant)
                        .unwrap()
                        .authorization
                        .as_ref(),
                    Some(&joined)
                );
                assert!(matches!(
                    actor.install_authorization(participant, old, &lease, lease.clone()),
                    Err(ControllerError::GrantGone)
                ));
                assert!(actor.native_connections.contains_key(&old));
                assert_eq!(actor.authorization_expiries.len(), 1);
                let mut next = joined
                    .replacing((*lease.authority).clone(), wall, now)
                    .unwrap();
                next.permissions = crate::control::permissions::ResourcePermissions::Grants {
                    joined_room: Some(RoomId::new("terminal-replacement").unwrap()),
                    grants: pulsebeam_core::auth::grants::GrantSet::default(),
                };
                assert!(matches!(
                    actor.install_authorization(participant, old, &joined, next),
                    Err(ControllerError::AuthorizationRejected)
                ));
                assert!(actor.core.registry.get_participant(&participant).is_none());
                actor.finish_renewal(RenewalResult {
                    participant,
                    connection_id: old,
                    request: std::num::NonZeroU64::MIN,
                    expected_revision: lease.revision(),
                    verified: Some((*lease.authority).clone()),
                });
                assert!(actor.core.registry.get_participant(&participant).is_none());
                assert!(endpoint.result().is_none());
                CloseReason::AuthorizationRevoked
            } else {
                let replacement = actor.core.reserve_transport(shard, now);
                let previous = actor
                    .commit_fixture_candidate(
                        participant,
                        room,
                        shard,
                        replacement,
                        winner,
                        None,
                        SignalingProtocol::State,
                        wall,
                    )
                    .unwrap()
                    .unwrap();
                actor.terminate_incarnation(
                    participant,
                    previous,
                    false,
                    ConnectionEnd::Replaced(None),
                );
                CloseReason::ParticipantReplaced
            };
            assert!(actor.authorization_expiries.is_empty());
            assert_eq!(
                actor
                    .lifecycle
                    .sources_in_room(ProjectRoomKey::fixture(room))
                    .count(),
                0
            );
            assert!(!actor.native_connections.contains_key(&old));
            assert!(actor.retiring_native.contains_key(&old));
            execution.apply_updates(usize::MAX);
            actor.advance_materializations();
            assert!(actor.retiring_transports.contains(scope, retired));
            assert_eq!(
                actor.core.registry.connection_count(),
                usize::from(!removes_current)
            );
            assert!(matches!(
                actor.check_connection_capacity(),
                Err(ControllerError::ConnectionCapacity)
            ));
            let cleanup_context = actor.native_resource_lease(old).unwrap();
            assert_eq!(cleanup_context.authority.room_id, Some(room));
            assert_eq!(cleanup_context.authority.participant_id, participant);
            assert!(
                !endpoint.failed(),
                "keep the old endpoint alive while handing off terminal output"
            );

            assert!(endpoint.progress(SignalingProgress {
                sequence: initial.sequence,
                cid: initial.cid,
                at: pulsebeam_runtime::time::Instant::now()
            }));
            actor.service_native_connections();
            assert!(
                actor.retiring_native.contains_key(&old),
                "an earlier send is not terminal progress"
            );
            let terminal = endpoint.output().expect("terminal session output");
            let batch = codec::decode_server(&terminal.bytes).unwrap();
            assert!(batch.records.iter().any(|record| matches!(
                record.confirmed.as_ref().and_then(|value| value.value.as_ref()),
                Some(state::confirmed_state::Value::Session(session))
                    if session.closed == Some(reason as i32)
            )));
            if acknowledge {
                assert!(endpoint.progress(SignalingProgress {
                    sequence: terminal.sequence,
                    cid: terminal.cid,
                    at: pulsebeam_runtime::time::Instant::now()
                }));
            }
            actor.service_native_connections();
            assert!(
                !endpoint.failed(),
                "RTC admission must not abort buffered network output"
            );
            assert!(actor.retiring_native.contains_key(&old));
            pulsebeam_runtime::time::advance(Duration::from_millis(100)).await;
            actor.service_native_connections();
            assert!(actor.retiring_native.is_empty());
            assert!(matches!(
                actor.check_connection_capacity(),
                Err(ControllerError::ConnectionCapacity)
            ));
            assert!(actor.native_resource_lease(old).is_none());
            assert!(actor.native_deadlines.is_empty());
            assert!(endpoint.failed());
            assert!(
                actor.retiring_transports.contains(scope, retired),
                "terminal drain is not applied removal"
            );
            if shutdown {
                assert!(
                    !actor.shutdown_drained(),
                    "terminal drain is not writer cutoff"
                );
            }
            assert!(execution.apply_updates(usize::MAX) > 0);
            actor.advance_materializations();
            assert!(!actor.retiring_transports.contains(scope, retired));
            assert!(actor.check_connection_capacity().is_ok());
            if shutdown {
                assert!(actor.shutdown_drained());
            }
            if removes_current {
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
                    actor.install_authorization(participant, old, &lease, lease.clone()),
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
            assert!(actor.authorization_expiries.is_empty());
        }
    }

    #[test]
    fn result_egress_services_ready_endpoints_without_reordering_a_blocked_one() {
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let room = RoomId::new("result-egress").unwrap();
        let (blocked, ready) = (connection_id(1), connection_id(2));
        let (blocked_participant, ready_participant) = (
            ParticipantId::new("blocked").unwrap(),
            ParticipantId::new("ready").unwrap(),
        );
        let now = Instant::now();
        let wall = SystemTime::now();
        let expiry = wall.duration_since(UNIX_EPOCH).unwrap().as_secs() + 60;
        let mut setup = |connection, participant| {
            let lease = authorization_lease(expiry, wall, now, "result-egress", room, participant);
            let authorization = lease.authority.as_ref().clone();
            let shard = RoutePartition::new(0);
            let transport = actor.core.reserve_transport(shard, now);
            actor
                .commit_fixture_candidate(
                    participant,
                    room,
                    shard,
                    transport,
                    connection,
                    Some(lease),
                    SignalingProtocol::State,
                    wall,
                )
                .unwrap();
            let endpoint = fixture_native_endpoint(&mut actor, participant, room, connection);
            (
                endpoint,
                ReplaceAuthorization {
                    authorization,
                    connection_id: connection,
                    expected_revision: 1,
                },
            )
        };
        let (mut blocked_endpoint, blocked_replacement) = setup(blocked, blocked_participant);
        let (mut ready_endpoint, ready_replacement) = setup(ready, ready_participant);
        let cutoff = |reference| TransportResult::PublicationCutoff {
            reference,
            success: true,
        };
        let mut reference = 1;
        loop {
            if !actor.reserve_transport_result(blocked) {
                break;
            }
            actor.deliver_transport_result(blocked, cutoff(reference));
            reference += 1;
            assert!(reference < 1024, "result credit must be bounded");
        }
        assert!(matches!(
            actor.replace_authorization(blocked_replacement, wall, now),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert_eq!(
            actor
                .core
                .registry
                .get_incarnation(blocked_participant, blocked)
                .unwrap()
                .authorization
                .as_ref()
                .unwrap()
                .revision(),
            1
        );
        assert_eq!(
            actor
                .replace_authorization(ready_replacement, wall, now)
                .unwrap(),
            2
        );
        assert_eq!(
            ready_endpoint.result(),
            Some(TransportResult::Authorization {
                request: None,
                revision: 2,
                expiry: Some(expiry.try_into().unwrap()),
            })
        );
        actor.service_native_connections();
        assert!(!actor.native_connections[&blocked].handler.handoff.failed());
        assert!(
            !actor.reserve_transport_result(blocked),
            "a full endpoint does not release credit"
        );
        let mut expected = 1;
        while blocked_endpoint.result().is_some_and(|result| {
            assert_eq!(result, cutoff(expected));
            expected += 1;
            true
        }) {}
        assert!(
            expected < reference,
            "some credited results must be retained behind the full lane"
        );
        while expected < reference {
            actor.service_native_connections();
            assert_eq!(blocked_endpoint.result(), Some(cutoff(expected)));
            expected += 1;
        }
        assert!(blocked_endpoint.result().is_none());
        assert!(actor.reserve_transport_result(blocked));
        assert!(actor.materializations.is_empty());
    }

    #[test]
    fn pending_materialization_does_not_block_other_completion_or_teardown() {
        let mut actor_fabric = fixture_fabric(2);
        let (mut actor, mut residents) = actor_with_receivers(&mut actor_fabric, 2);
        let shard = RoutePartition::new(1);
        let (writer, updates) = revision_channel(shard);
        actor.peer.updates[shard.index()] = writer;
        let mut execution = crate::fabric_node::core::RoutingFixture::new(
            shard,
            4,
            2,
            crate::clock::WallAnchor::new(SystemTime::UNIX_EPOCH, Instant::now()),
            updates,
        );
        actor.set_max_connections(std::num::NonZeroUsize::new(2));
        assert!(actor.check_connection_capacity().is_ok());
        let room_id = RoomId::new("materializations").unwrap();
        let room = ProjectRoomKey::fixture(room_id);
        let participants = [
            crate::entity::fixture_participant_id(),
            crate::entity::fixture_participant_id(),
        ];
        let [mut stalled, mut ready] = std::array::from_fn(|index| {
            cross_residence::start(
                &mut actor,
                room,
                participants[index],
                RoutePartition::new(index),
                connection_id(1),
            )
            .2
        });
        assert!(matches!(
            actor.check_connection_capacity(),
            Err(ControllerError::ConnectionCapacity)
        ));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            ControllerActor::poll_materializations(&mut actor.materializations, &mut cx)
                .is_pending()
        );
        assert_eq!(execution.drain_rtc_installs(&mut residents[1]), 1);
        assert!(
            ControllerActor::poll_materializations(&mut actor.materializations, &mut cx).is_ready()
        );
        let (command_tx, mut commands) =
            mailbox::bounded(const { core::num::NonZeroUsize::new(4).unwrap() });
        let (_event_tx, mut events) =
            mailbox::bounded(const { core::num::NonZeroUsize::new(4).unwrap() });
        actor.tick(Some(&mut commands), &mut events, false);
        assert_eq!(ready.try_recv().unwrap().unwrap().answer, "answer");
        assert!(matches!(
            actor.check_connection_capacity(),
            Err(ControllerError::ConnectionCapacity)
        ));
        assert!(matches!(
            stalled.try_recv(),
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
        command_tx
            .try_send(
                DeleteParticipant {
                    room_id,
                    participant_id: participants[1],
                    connection_id: connection_id(1),
                    profile: SignalingProtocol::Whip,
                }
                .into(),
            )
            .unwrap();
        actor.tick(Some(&mut commands), &mut events, false);
        assert!(matches!(
            actor.check_connection_capacity(),
            Err(ControllerError::ConnectionCapacity)
        ));
        execution.apply_updates(usize::MAX);
        actor.advance_materializations();
        assert!(actor.check_connection_capacity().is_ok());
        assert!(
            actor
                .core
                .registry
                .get_participant(&participants[1])
                .is_none()
        );
        drop(residents[0].take().unwrap());
        actor.tick(Some(&mut commands), &mut events, false);
        assert!(matches!(
            stalled.try_recv().unwrap(),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert!(actor.materializations.is_empty());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn unowned_replacements_follow_the_applied_incumbent_and_reject_stale_work() {
        exercise_unowned_replacements(UnownedReplacement::Sequential).await;
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn rejoin_after_delete_waits_for_predecessor_removal() {
        exercise_unowned_replacements(UnownedReplacement::DeleteBeforeRejoin).await;
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn unowned_replacement_with_a_mismatched_receipt_is_not_advertised() {
        exercise_unowned_replacements(UnownedReplacement::MismatchedReceipt).await;
    }

    enum UnownedReplacement {
        Sequential,
        DeleteBeforeRejoin,
        MismatchedReceipt,
    }

    async fn exercise_unowned_replacements(mode: UnownedReplacement) {
        let shard = RoutePartition::new(0);
        let mut actor_fabric = fixture_fabric(2);
        let (mut actor, mut residents) = actor_with_receivers(&mut actor_fabric, 2);
        let resident = &mut residents[shard.index()];
        let (writer, updates) = revision_channel(shard);
        actor.peer.updates[0] = writer;
        let now = Instant::now();
        let mut execution = crate::fabric_node::core::RoutingFixture::new(
            shard,
            4,
            1,
            crate::clock::WallAnchor::new(UNIX_EPOCH, now),
            updates,
        );
        let room = ProjectRoomKey::fixture(RoomId::new("sequential-replacements").unwrap());
        let participant = crate::entity::fixture_participant_id();
        let aliases = crate::ice_aliases::IceAliases::new();
        actor.set_ice_aliases(aliases.clone());
        let lookup =
            |ufrag: crate::control::ufrag::IceUfrag| aliases.lookup(ufrag.token(), ufrag.epoch());
        let start = |actor: &mut ControllerActor<'_>, connection| {
            cross_residence::start(actor, room, participant, shard, connection)
        };

        let first = connection_id(1);
        let (first_address, first_alias, mut response) = start(&mut actor, first);
        let mut offer = resident.take().unwrap();
        let (capture, mut applied) = oneshot::channel();
        let controller = std::mem::replace(&mut offer.installed, capture);
        execution.prepare_rtc(offer);
        actor.advance_materializations();
        assert!(!actor.current_incarnation(participant, first));
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        controller.send(applied.try_recv().unwrap()).unwrap();
        actor.advance_materializations();
        assert!(response.await.unwrap().is_ok());
        assert_eq!(
            lookup(first_alias).map(|target| target.connection),
            Some(first)
        );
        assert!(actor.current_incarnation(participant, first));

        if matches!(mode, UnownedReplacement::MismatchedReceipt) {
            let second = connection_id(3);
            let (_, alias, mut response) = start(&mut actor, second);
            let mut offer = resident.take().unwrap();
            let (actual, _unused) = oneshot::channel();
            let original = std::mem::replace(&mut offer.installed, actual);
            execution.prepare_rtc(offer);
            actor.advance_materializations();
            assert!(execution.apply_updates(usize::MAX) > 0);
            actor.advance_materializations();
            assert_eq!(execution.drain_rtc_installs(resident), 1);
            original.send((first, first_address, None)).unwrap();
            actor.advance_materializations();
            assert!(matches!(
                response.try_recv().unwrap(),
                Err(ControllerError::ServiceUnavailable)
            ));
            assert_eq!(lookup(alias), None);
            assert!(!actor.current_incarnation(participant, second));
            return;
        }

        if matches!(mode, UnownedReplacement::DeleteBeforeRejoin) {
            let remote = RoutePartition::new(1);
            let (writer, updates) = revision_channel(remote);
            actor.peer.updates[1] = writer;
            let mut remote_execution = crate::fabric_node::core::RoutingFixture::new(
                remote,
                4,
                1,
                crate::clock::WallAnchor::new(UNIX_EPOCH, now),
                updates,
            );
            let publication_id =
                first.fixture_publication(crate::entity::TrackKind::Audio, "remote-holder");
            let generation = actor.lifecycle.next_generation();
            remote_execution.fixture_mirror(crate::route::publication::PublicationSource {
                publication: publication_id,
                publisher: first,
            });
            actor.publication_holders.issue(
                crate::route::publication::PublicationHolder {
                    shard: remote,
                    publication: publication_id,
                    publisher: first,
                },
                generation,
            );
            let generation = actor.lifecycle.next_generation();
            actor.stage_mirror_withdrawal(
                generation,
                crate::route::publication::PublicationHolder {
                    shard: remote,
                    publication: publication_id,
                    publisher: first,
                },
            );
            actor.publish_staged();
            actor.remove_incarnation(participant, first);
            assert!(!actor.current_incarnation(participant, first));
            let second = connection_id(3);
            let (_, alias, mut response) = start(&mut actor, second);
            // The offer reaches the resident before it applies the old removal.
            let offer = resident.take().unwrap();
            let retired = TransportCutoffTarget {
                connection: first,
                transport: first_address,
            };
            assert!(offer.activation.is_some());
            execution.prepare_rtc(offer);
            actor.advance_materializations();
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(lookup(alias), None);
            assert_eq!(lookup(first_alias), None);
            assert_eq!(
                execution.participant_count(),
                1,
                "old RTC has not retired yet"
            );
            let endpoint = EndpointKey { room, participant };
            assert!(actor.retiring_transports.contains(endpoint, retired));
            assert!(execution.apply_updates(usize::MAX) > 0);
            actor.advance_materializations();
            assert!(
                actor.retiring_transports.contains(endpoint, retired),
                "a local receipt alone cannot recycle the predecessor transport"
            );
            assert_eq!(lookup(alias), None);
            assert_eq!(execution.drain_rtc_installs(resident), 0);
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(remote_execution.apply_updates(1), 1);
            let event = remote_execution.pop_shard_event().unwrap();
            assert!(matches!(event, RoutingFact::PublicationResidenceDrained(_)));
            actor.handle_shard_event((remote, event));
            assert!(!actor.retiring_transports.contains(endpoint, retired));
            actor.advance_materializations();
            assert_eq!(execution.drain_rtc_installs(resident), 1);
            actor.advance_materializations();
            assert_eq!(lookup(alias).map(|target| target.connection), Some(second));
            assert!(response.await.unwrap().is_ok());
            assert_eq!(execution.participant_count(), 1);
            return;
        }

        let second = connection_id(3);
        let (_, second_alias, mut response) = start(&mut actor, second);
        let (_, _, stale) = start(&mut actor, connection_id(2));
        let third = connection_id(4);
        let (_, third_alias, mut third_response) = start(&mut actor, third);
        let replacing = resident.take().unwrap();
        assert!(replacing.activation.is_some());
        execution.prepare_rtc(replacing);
        actor.advance_materializations();
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(lookup(second_alias), None);
        assert_eq!(lookup(first_alias), None);
        assert!(!actor.current_incarnation(participant, second));
        assert!(matches!(
            third_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(execution.drain_rtc_installs(resident), 0);
        assert_eq!(execution.participant_count(), 1);

        // The third offer cannot be prepared against an uninstalled incumbent.
        assert!(execution.apply_updates(usize::MAX) > 0);
        actor.advance_materializations();
        assert_eq!(execution.drain_rtc_installs(resident), 1);
        actor.advance_materializations();
        assert_eq!(
            lookup(second_alias).map(|target| target.connection),
            Some(second)
        );
        assert!(response.await.unwrap().is_ok());
        assert!(matches!(
            stale.await.unwrap(),
            Err(ControllerError::Superseded)
        ));
        let replacing = resident.take().unwrap();
        assert!(replacing.activation.is_some());
        execution.prepare_rtc(replacing);
        actor.advance_materializations();
        assert!(matches!(
            third_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(lookup(third_alias), None);
        assert!(!actor.current_incarnation(participant, third));
        assert!(execution.apply_updates(usize::MAX) > 0);
        actor.advance_materializations();
        assert_eq!(execution.drain_rtc_installs(resident), 1);
        actor.advance_materializations();
        assert_eq!(
            lookup(third_alias).map(|target| target.connection),
            Some(third)
        );
        assert!(third_response.await.unwrap().is_ok());
        assert_eq!(execution.participant_count(), 1);
    }

    struct RecordingSteering(
        pulsebeam_runtime::sync::mpsc::Sender<(std::net::SocketAddr, std::net::SocketAddr, u16)>,
    );

    impl Steering for RecordingSteering {
        fn pin_socket_affinity(
            &mut self,
            source: std::net::SocketAddr,
            destination: std::net::SocketAddr,
            shard: u16,
        ) {
            self.0.try_send((source, destination, shard)).unwrap();
        }
    }

    #[test]
    fn authenticated_tuples_reach_every_socket_and_late_proofs_cannot_replace_a_live_binding() {
        use crate::ice_aliases::{IceAliases, Target};

        let source = "203.0.113.7:40000".parse().unwrap();
        let destination = "198.51.100.1:3478".parse().unwrap();
        let owner = RoutePartition::new(0);
        let ingress = RoutePartition::new(1);
        let mut actor_fabric = fixture_fabric(3);
        let mut actor = actor_with_shards(&mut actor_fabric, 3);
        let aliases = IceAliases::new();
        let other_socket = aliases.clone();
        actor.set_ice_aliases(aliases);
        let (pins, mut received) = pulsebeam_runtime::sync::mpsc::channel(2);
        actor.set_steering(Some(Box::new(RecordingSteering(pins))));
        let now = Instant::now();
        let first = Target {
            address: actor.core.reserve_transport(owner, now),
            connection: connection_id(1),
        };
        let replacement = Target {
            address: actor.core.reserve_transport(owner, now),
            connection: connection_id(2),
        };
        for target in [first, replacement] {
            assert!(actor.core.reserve_ice_ufrag(0, 0, target, now).is_some());
            assert!(actor.core.activate_ice_alias(target));
        }
        let report = |actor: &mut ControllerActor<'_>, target| {
            actor.handle_shard_event((
                owner,
                RoutingFact::TransportAuthenticated {
                    source,
                    destination,
                    source_shard: ingress,
                    target,
                },
            ));
        };

        report(&mut actor, first);
        assert_eq!(other_socket.resolve_tuple(source, destination), Some(first));
        assert_eq!(received.try_recv().unwrap(), (source, destination, 1));
        actor.core.withdraw_ice_alias(first);
        assert_eq!(other_socket.resolve_tuple(source, destination), None);

        report(&mut actor, replacement);
        report(&mut actor, first);
        actor.core.release_transport(first.address, now);
        assert_eq!(
            other_socket.resolve_tuple(source, destination),
            Some(replacement)
        );
        assert_eq!(received.try_recv().unwrap(), (source, destination, 1));
        assert!(received.try_recv().is_err());
        assert!(actor.materializations.is_empty());
    }

    fn fixture_native_endpoint(
        actor: &mut ControllerActor<'_>,
        participant: ParticipantId,
        room: RoomId,
        connection: ConnectionId,
    ) -> super::super::native::handoff::EndpointHandoff {
        let (handoff, endpoint) =
            super::super::native::handoff::pair(connection, actor.native_ready_tx());
        let handler = StateProtocolHandler::new(participant, Some(room), None, handoff).unwrap();
        assert!(
            actor
                .native_connections
                .insert(
                    connection,
                    NativeService {
                        handler,
                        deadline: None
                    }
                )
                .is_none()
        );
        endpoint
    }

    fn finish_fixture_renewal(actor: &mut ControllerActor<'_>, result: RenewalResult) {
        if actor.native_connections.contains_key(&result.connection_id) {
            assert!(actor.reserve_transport_result(result.connection_id));
        }
        actor.finish_renewal(result);
    }

    fn connection_id(sequence: u8) -> ConnectionId {
        ConnectionId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, sequence])
    }

    fn full_grants(room_pattern: &str) -> pulsebeam_core::auth::grants::GrantSet {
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
        let mut actor_fabric = fixture_fabric(2);
        let mut actor = actor_with_shards(&mut actor_fabric, 2);
        let (writer, mut current_rx) = revision_channel(RoutePartition::new(0));
        let (former_writer, mut former_rx) = revision_channel(RoutePartition::new(1));
        actor.peer.updates = vec![writer, former_writer];
        let room_id = RoomId::new("delete").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let transport = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        actor
            .commit_fixture_candidate(
                participant_id,
                room_id,
                RoutePartition::new(0),
                transport,
                connection_id(2),
                Some(authorization_lease(
                    100,
                    UNIX_EPOCH,
                    pulsebeam_runtime::time::Instant::now(),
                    "delete",
                    room_id,
                    participant_id,
                )),
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap();
        let mut endpoint =
            fixture_native_endpoint(&mut actor, participant_id, room_id, connection_id(2));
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
        let old_generation = actor.lifecycle.next_generation();
        let old_address = crate::route::NodeTransportAddress::new(
            crate::route::TransportRoute::new(RoutePartition::new(1), 8),
            1,
        );
        let old_target = TransportCutoffTarget {
            connection: connection_id(2),
            transport: old_address,
        };
        actor.peer.updates[1].stage_participant_retirement(old_generation, old_target);
        actor.mark_update_touched(RoutePartition::new(1));
        actor.publish_staged();
        let (bytes, acks) = actor.begin_native_delete(request(), UNIX_EPOCH).unwrap();
        assert_eq!(acks.len(), 2);
        let mut current = current_rx.try_recv().unwrap();
        let old = former_rx.try_recv().unwrap();
        assert_eq!(old.participant_retirements, [old_target]);
        let mut former = former_rx.try_recv().unwrap();
        assert!(former.generation > old.generation);
        let (reply, mut response) = oneshot::channel();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            acks,
            NativeDeleteReply::Http(reply),
            actor.deletion_tx.clone(),
            bytes,
        ));
        for ack in current.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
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
        assert_eq!(
            endpoint.result(),
            Some(TransportResult::Authorization {
                request: None,
                revision: 2,
                expiry: Some(100)
            })
        );
        for ack in former.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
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
        assert_eq!(acks.len(), 2);
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn worker_drain_retries_only_live_desired_relations_after_credit_exhaustion() {
        use crate::{
            control::{
                fabric_workers::{FabricWorkers, MediaPolicy},
                topology::{OwnedSubscription, Subscriber},
            },
            entity::TrackKind,
            fabric_node::fabric_owner::{
                self, WithdrawalBatch,
                worker_media::{WorkerMediaControl, WorkerMediaInstall, WorkerMediaRelation},
            },
            track::{DataLane, Track},
        };
        use pulsebeam_fabric::media::worker::MediaMesh;
        use pulsebeam_fabric::media::{fanout::Emission, worker::MediaOwner as WorkerMediaOwner};
        use std::num::{NonZeroU64, NonZeroUsize};

        for desired in [true, false] {
            let mut actor_fabric = fixture_fabric(2);
            let mut actor = actor_with_shards(&mut actor_fabric, 2);
            let origin = RoutePartition::new(0);
            let destination = RoutePartition::new(1);
            let (sender, mut sender_updates) = revision_channel(origin);
            let (receiver, _receiver_updates) = revision_channel(destination);
            actor.peer.updates = vec![sender, receiver];
            let (sender, mut sender_owner) = fabric_owner::channel();
            let (receiver, mut receiver_owner) = fabric_owner::channel();
            actor.peer.set_fabric_owners(vec![sender, receiver]);
            let (mesh, _inboxes) = MediaMesh::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
            let mut workers =
                FabricWorkers::new(mesh, vec![0, 1]).with_holder_limit(NonZeroUsize::MIN);
            let publisher = ParticipantId::new("publisher").unwrap();
            let viewer = ParticipantId::new("viewer").unwrap();
            let publisher_connection = connection_id(1);
            let viewer_connection = connection_id(2);
            let room = RoomId::new("worker-credit").unwrap();
            let scope = ProjectRoomKey::fixture(room);
            let now = pulsebeam_runtime::time::Instant::now();
            for (participant, connection, shard) in [
                (publisher, publisher_connection, origin),
                (viewer, viewer_connection, destination),
            ] {
                let transport = actor.core.reserve_transport(shard, now);
                actor
                    .commit_fixture_candidate(
                        participant,
                        room,
                        shard,
                        transport,
                        connection,
                        None,
                        SignalingProtocol::State,
                        UNIX_EPOCH,
                    )
                    .unwrap();
            }
            let previous = publisher_connection.fixture_publication(TrackKind::Data, "old");
            let binding = WorkerMediaRelation {
                destination,
                publication: previous,
                origin,
                incarnation: NonZeroU64::MIN,
            };
            workers
                .prepare(
                    publisher_connection,
                    binding,
                    MediaPolicy::Unsequenced,
                    None,
                    Emission::data(false),
                )
                .unwrap();
            let retired = workers
                .retire(
                    destination,
                    origin,
                    crate::route::publication::PublicationSource {
                        publication: previous,
                        publisher: publisher_connection,
                    },
                )
                .pop()
                .unwrap();
            actor.fabric_workers = Some(workers);
            let stub = permissions::source(
                room,
                publisher,
                publisher_connection,
                TrackKind::Data,
                "desired",
            );
            let publication = stub.id();
            let track = Track::native_data_publication(
                stub.meta().clone(),
                DataLane::Lossy,
                Some(NonZeroU64::MAX),
                None,
                false,
            );
            let outcome = actor
                .lifecycle
                .publish(track, &actor.core.registry, now)
                .unwrap();
            actor.publish_track_lifecycle(outcome);
            let changes = actor.lifecycle.set_owned_subscription(
                viewer_connection,
                OwnedSubscription {
                    source_room: scope,
                    subscriber: viewer,
                    reference: 1,
                    track: publication,
                    enabled: true,
                },
                &actor.core.registry,
                now,
            );
            assert!(!changes.is_empty());
            for outcome in changes {
                actor.publish_track_lifecycle(outcome);
            }
            if !desired {
                for outcome in actor.lifecycle.unsubscribe_owned(
                    scope,
                    Subscriber::Connection(viewer_connection),
                    1,
                    &actor.core.registry,
                    now,
                ) {
                    actor.publish_track_lifecycle(outcome);
                }
            }
            assert!(sender_owner.take_worker_media().is_none());
            let filler = WorkerMediaInstall::Sender {
                binding,
                group: None,
                control: WorkerMediaControl {
                    cutoff: retired.cutoff.clone(),
                    prepared: pulsebeam_fabric::media::worker::PreparedMediaControl::Unsequenced,
                },
            };
            let mut filled = 0;
            while actor.peer.fabric_owners[0]
                .try_install_worker_media(0, &filler)
                .is_ok()
            {
                filled += 1;
            }
            assert!(filled > 0);

            // Exhaust the reserved lane on one owner as well. Its companion
            // continues, but the co-staged cutoff must wait for exact admission.
            while sender_updates.try_recv().is_ok() {}
            while actor.peer.fabric_owners[0]
                .try_withdraw_worker_media(WithdrawalBatch {
                    after: 0,
                    requests: Vec::new(),
                })
                .is_ok()
            {}
            let generation = actor.lifecycle.next_generation();
            let _shard_cutoff = actor.peer.updates[0].stage_cutoff(generation);
            actor.mark_update_touched(origin);
            actor.peer.stage_worker_media_retirement(retired.clone());
            actor.publish_staged();
            assert!(!retired.cutoff.is_live());
            assert!(sender_updates.try_recv().is_err());
            let receiver_batch = receiver_owner.take_withdrawals().unwrap();
            assert_eq!(receiver_batch.requests.len(), 1);
            assert_eq!(receiver_batch.requests[0].owner, WorkerMediaOwner::Receiver);
            assert!(
                receiver_batch.requests[0]
                    .retirement
                    .cutoff
                    .same_lifetime(&retired.cutoff)
            );
            assert!(!actor.flush_update_backlogs());
            while let Some(batch) = sender_owner.take_withdrawals() {
                assert!(batch.requests.is_empty());
            }
            assert!(actor.flush_update_backlogs());
            let sender_batch = sender_owner.take_withdrawals().unwrap();
            assert_eq!(sender_batch.after, generation);
            assert_eq!(sender_batch.requests.len(), 1);
            assert_eq!(sender_batch.requests[0].owner, WorkerMediaOwner::Sender);
            assert!(
                sender_batch.requests[0]
                    .retirement
                    .cutoff
                    .same_lifetime(&retired.cutoff)
            );
            assert_eq!(sender_updates.try_recv().unwrap().generation, generation);
            assert!(
                !retired
                    .cutoff
                    .confirm_owner_drained(WorkerMediaOwner::Sender)
            );
            assert!(
                retired
                    .cutoff
                    .confirm_owner_drained(WorkerMediaOwner::Receiver)
            );
            actor.handle_shard_event((destination, RoutingFact::WorkerMediaDrained(retired)));
            for _ in 0..filled {
                assert_eq!(sender_owner.take_worker_media().unwrap().0, 0);
            }
            assert!(sender_owner.take_worker_media().is_none());
            let frontier = actor.peer.updates[0].published_through();
            actor.flush_worker_media();
            let offer = sender_owner.take_worker_media();
            assert_eq!(offer.is_some(), desired);
            if let Some((after, install)) = offer {
                assert_eq!(after, frontier);
                assert!(after > 0);
                let WorkerMediaInstall::Sender {
                    binding, control, ..
                } = *install
                else {
                    panic!("expected sender install on the origin owner");
                };
                assert_eq!(binding.publication, publication);

                drop(sender_owner);
                actor.flush_worker_media();
                assert!(!control.cutoff.is_live());
                assert!(!control.cutoff.is_drained());
                assert!(
                    actor
                        .fabric_workers
                        .as_ref()
                        .unwrap()
                        .holders(publisher_connection)
                        .unwrap()
                        .contains_key(&control.cutoff.id())
                );
                let survivor = receiver_owner.take_withdrawals().unwrap();
                assert_eq!(survivor.requests.len(), 1);
                assert_eq!(survivor.requests[0].owner, WorkerMediaOwner::Receiver);
                assert!(
                    survivor.requests[0]
                        .retirement
                        .cutoff
                        .same_lifetime(&control.cutoff)
                );
                assert!(!control.cutoff.owner_drained(WorkerMediaOwner::Sender));
                assert!(actor.peer.updates[0].is_closed());
            }
        }
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn materialization_cleanup_cannot_acknowledge_another_transport_incarnation() {
        use crate::route::{NodeTransportAddress, TransportRoute};

        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let shard = RoutePartition::new(0);
        let (writer, mut updates) = revision_channel(shard);
        actor.peer.updates[0] = writer;
        let incarnation = ownership::Incarnation {
            participant: crate::entity::fixture_participant_id(),
            connection: connection_id(1),
            transport: NodeTransportAddress::new(TransportRoute::new(shard, 1), 1),
        };
        let (done, result) = oneshot::channel();
        let mut cutoffs = MaterializationCutoffs::new();
        cutoffs.push(done);
        actor.cleanup_materialization(incarnation, shard, cutoffs, None);
        let cutoff = updates.try_recv().unwrap();
        let target = TransportCutoffTarget {
            connection: incarnation.connection,
            transport: incarnation.transport,
        };
        assert_eq!(cutoff.participant_retirements, [target]);
        assert!(cutoff.cutoff_acks.is_empty());
        assert_eq!(cutoff.transport_cutoffs.len(), 2);
        for receipt in cutoff.transport_cutoffs {
            assert_eq!(receipt.target, target);
            receipt
                .applied
                .send(TransportCutoffTarget {
                    connection: incarnation.connection,
                    transport: NodeTransportAddress::new(incarnation.transport.route, 2),
                })
                .unwrap();
        }
        assert!(result.await.is_err());
        assert_eq!(
            actor.retiring_transports.next_local_cutoff(None),
            Some((
                None,
                TransportCutoffTarget {
                    connection: incarnation.connection,
                    transport: incarnation.transport,
                },
                transport_retirement::LocalCutoffResult::Failed
            ))
        );
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn native_delete_waits_for_late_materialization_and_applied_cleanup() {
        let now = pulsebeam_runtime::time::Instant::now();
        let mut actor_fabric = fixture_fabric(3);
        let (mut actor, mut residents) = actor_with_receivers(&mut actor_fabric, 3);
        actor.core = ControllerCore::with_shards(3);
        actor.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
            "127.0.0.1:6000".parse().unwrap(),
        )]);
        actor.peer.updates.clear();
        let mut shards = Vec::new();
        for index in 0..3 {
            let shard = RoutePartition::new(index);
            let (writer, updates) = revision_channel(shard);
            actor.peer.updates.push(writer);
            shards.push(crate::fabric_node::core::RoutingFixture::new(
                shard,
                4,
                2,
                crate::clock::WallAnchor::new(UNIX_EPOCH, now),
                updates,
            ));
        }
        let config = |participant_id, connection_id, room_id| {
            let mut resources = crate::control::NegotiatedResources::empty_for_test();
            let handoff =
                crate::control::native::fixture::execution_handoff(&mut resources, connection_id);
            let (rtc, offer) =
                crate::control::negotiator::application_only_test_connection_and_offer();
            (
                Box::new(crate::participant::ConnectionConfig {
                    residence: None,
                    scope: crate::entity::ProjectRoomKey::fixture(room_id).into(),
                    participant_id,

                    connection_id,
                    profile: SignalingProtocol::State,
                    authorization_expiry: None,
                    rtc,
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
        let credential = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key().unwrap(),
            &full_grants("capability-only"),
            "alice",
            2_000,
        )
        .unwrap()
        .token;
        let registry = KeyRegistry::new(
            *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            vec![pulsebeam_core::auth::KeyRegistryEntry {
                key_id: *pulsebeam_core::auth::DEVELOPMENT_API_KEY_ID,
                public_key: *pulsebeam_core::auth::DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )
        .unwrap();
        let authenticated =
            pulsebeam_core::auth::authenticate_participant_token(&registry, &credential, 1_000)
                .unwrap();
        let wall_now = UNIX_EPOCH + Duration::from_secs(1_000);
        let issue = |actor: &mut ControllerActor<'_>, wall_now| {
            let (reply, mut received) = oneshot::channel();
            let command = AdmissionCommand::issue(authenticated.clone(), Some(room), reply);
            assert_eq!(format!("{command:?}"), "AdmissionCommand([redacted])");
            actor.process_admission(command, wall_now);
            received.try_recv().unwrap()
        };
        assert!(matches!(
            issue(&mut actor, wall_now),
            Err(ControllerError::ServiceUnavailable)
        ));
        actor.set_ownership_mode(OwnershipMode::Standalone);
        let (reply, canceled) = oneshot::channel();
        drop(canceled);
        actor.process_admission(
            AdmissionCommand::issue(authenticated.clone(), Some(room), reply),
            wall_now,
        );
        assert!(matches!(
            issue(&mut actor, UNIX_EPOCH + Duration::from_secs(2_000)),
            Err(ControllerError::AuthorizationExpired)
        ));
        let proofs: [ownership::Proof; 4] =
            std::array::from_fn(|_| issue(&mut actor, wall_now).unwrap());
        assert!(matches!(
            issue(&mut actor, wall_now),
            Err(ControllerError::ServiceUnavailable)
        ));
        assert!(actor.core.registry.get_participant(&participant).is_none());
        assert!(actor.materializations.is_empty());
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none())
        );
        let principal = ownership::PrincipalKey::from_principal(&authenticated, Some(room));
        assert_eq!(
            principal,
            ownership::PrincipalKey::from_verified(&authorization)
        );
        let original = proofs[0];
        let transport = actor.core.reserve_transport(RoutePartition::new(0), now);
        let binding = ownership::RequestBinding::for_request(
            SignalingProtocol::State,
            authorization.room_id.as_ref().unwrap(),
            "original offer",
            "original credential",
        )
        .unwrap();
        let one = std::num::NonZeroU64::new(1).unwrap();
        let ownership::Admission::Start(old_ticket) = actor
            .ownership
            .begin(&principal, original, one, binding, now)
            .unwrap()
        else {
            panic!("expected original attempt");
        };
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
        let offer = permissions::publishing_offer();
        let (ack, received) = oneshot::channel();
        let (reply, mut old_response) = oneshot::channel();
        actor.start_materialization(RequiredAction::Materialize {
            pending: PendingMaterialization {
                native: None,
                shard: RoutePartition::new(0),
                request: Some(MaterializationRequest::Rtc(rtc_install::Request {
                    transport,
                    ingress: None,
                    config: old_config,
                    ack,
                })),
                ack: Some(received),
                participant,

                claim: ownership::ClaimRank::root(connection),
                authorization: Some(lease),
                profile: SignalingProtocol::State,
                transport,
                scope: ProjectRoomKey {
                    project: authorization.project_id,
                    room,
                }
                .into(),
                answer: "late answer".to_owned(),
                whep_bindings: Default::default(),
                owned: Some(OwnedMaterialization {
                    ticket: old_ticket.clone(),
                    image: Vec::new(),
                    successor_receipt: None,
                }),
            },
            reply: MaterializationReply::Create(reply),
        });
        let (owner, old_offer) = take_rtc_offer(&mut residents);
        assert_eq!(owner, 0);

        let other = crate::entity::fixture_participant_id();
        let other_room = RoomId::new("unblocked").unwrap();
        let other_transport = actor.core.reserve_transport(RoutePartition::new(1), now);
        let (other_config, _other_handoff, _) = config(other, connection_id(10), other_room);
        let (ack, other_ready) = oneshot::channel();
        shards[1].prepare_rtc(rtc_install::Offer {
            request: rtc_install::Request {
                transport: other_transport,
                ingress: None,
                config: other_config,
                ack,
            },
            activation: None,
            installed: oneshot::channel().0,
        });
        assert!(other_ready.await.unwrap());
        actor.core.registry.add_participant(
            other,
            other_room,
            RoutePartition::new(1),
            Some(other_transport),
        );
        assert_eq!(shards[1].participant_count(), 1);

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
        let message = |connection_id, offer: &str| CreateParticipant {
            state: ParticipantState {
                room_id: Some(room),
                participant_id: next_participant,

                connection_id,
                old_connection_id: None,
                authorization: Some(next_lease.clone()),
                selection: super::super::sdp::Selection::Whip(Default::default()),
                profile: SignalingProtocol::Whip,
                rtp_capabilities: None,
            },
            offer: offer.to_owned(),
        };
        let proof = issue(&mut actor, wall_now).unwrap();
        assert_eq!(
            actor
                .ownership
                .preview(&principal, original, one, binding, now),
            Ok(ownership::Admission::Pending(old_ticket.clone()))
        );
        let attempt = |proof, sequence, offer: &str| OwnershipAttempt {
            proof,
            sequence,
            location: axum::http::HeaderValue::from_static("https://edge.test/whip/first"),
            successor_receipt: None,
            binding: ownership::RequestBinding::for_request(
                SignalingProtocol::Whip,
                next_lease.authority.room_id.as_ref().unwrap(),
                offer,
                "next credential",
            )
            .unwrap(),
        };
        let create = |message: CreateParticipant, sequence, reply| {
            let attempt = attempt(proof, sequence, &message.offer);
            AdmissionCommand::create(
                message,
                attempt.proof,
                attempt.sequence,
                attempt.location,
                attempt.binding,
                attempt.successor_receipt,
                reply,
            )
        };
        actor.set_ownership_mode(OwnershipMode::Unavailable);
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), &offer),
                attempt(proof, one, &offer),
                UNIX_EPOCH
            ),
            Err(OwnedAdmissionError::Request(
                ControllerError::ServiceUnavailable
            ))
        ));
        actor.set_ownership_mode(OwnershipMode::Standalone);
        let unknown = ownership::Proof::parse(&"0".repeat(52)).unwrap();
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), &offer),
                attempt(unknown, one, &offer),
                UNIX_EPOCH
            ),
            Err(OwnedAdmissionError::Authority(_))
        ));
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), "invalid SDP"),
                attempt(proof, one, "invalid SDP"),
                UNIX_EPOCH
            ),
            Err(OwnedAdmissionError::Request(_))
        ));
        assert!(matches!(
            actor.begin_owned_create(
                message(connection_id(3), &offer),
                OwnershipAttempt {
                    location: axum::http::HeaderValue::from_bytes(&vec![
                        b'x';
                        ownership::MAX_RESULT_BYTES
                    ],)
                    .unwrap(),
                    ..attempt(proof, one, &offer)
                },
                UNIX_EPOCH,
            ),
            Err(OwnedAdmissionError::Image(creation::Error::TooLarge))
        ));
        assert!(!actor.materializations.front().unwrap().superseded);
        assert_eq!(
            actor
                .ownership
                .preview(&principal, original, one, binding, now),
            Ok(ownership::Admission::Pending(old_ticket.clone()))
        );

        let (reply, canceled) = oneshot::channel();
        drop(canceled);
        actor.process_admission(
            create(message(connection_id(3), &offer), one, reply),
            UNIX_EPOCH,
        );
        assert!(!actor.materializations.front().unwrap().superseded);
        assert_eq!(
            actor
                .ownership
                .preview(&principal, original, one, binding, now),
            Ok(ownership::Admission::Pending(old_ticket.clone()))
        );

        let saturated: Vec<_> = (0..creation::MAX_DELIVERIES)
            .map(|_| actor.delivery_budget.reserve().unwrap())
            .collect();
        let (reply, mut busy) = oneshot::channel();
        let command = create(message(connection_id(3), &offer), one, reply);
        assert_eq!(format!("{command:?}"), "AdmissionCommand([redacted])");
        actor.process_admission(command, UNIX_EPOCH);
        assert_eq!(
            busy.try_recv().unwrap().err().unwrap().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(!actor.materializations.front().unwrap().superseded);
        assert_eq!(
            actor
                .ownership
                .preview(&principal, original, one, binding, now),
            Ok(ownership::Admission::Pending(old_ticket.clone()))
        );
        drop(saturated);
        let (reply, mut unsent_response) = oneshot::channel();
        actor.process_admission(
            create(message(connection_id(3), &offer), one, reply),
            UNIX_EPOCH,
        );
        let first_next = actor
            .materializations
            .back()
            .unwrap()
            .pending
            .owned
            .as_ref()
            .unwrap()
            .ticket
            .clone();
        assert_eq!(
            actor.materializations.back().unwrap().pending.shard,
            RoutePartition::new(0)
        );
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none()),
            "old physical work blocks new RTC offers"
        );
        assert!(
            actor.materializations.front().unwrap().superseded,
            "claim fences pending work before a client close"
        );
        let (reply, mut duplicate_response) = oneshot::channel();
        let duplicate = actor
            .submit_owned_create(
                message(connection_id(99), &offer),
                attempt(proof, one, &offer),
                reply,
                UNIX_EPOCH,
            )
            .unwrap();
        assert_eq!(duplicate, first_next);
        let two = std::num::NonZeroU64::new(2).unwrap();
        let (reply, mut next_response) = oneshot::channel();
        let next_ticket = actor
            .submit_owned_create(
                message(connection_id(2), &offer),
                attempt(proof, two, &offer),
                reply,
                UNIX_EPOCH,
            )
            .unwrap();
        assert_eq!(
            unsent_response.try_recv().unwrap().unwrap_err().status(),
            axum::http::StatusCode::CONFLICT
        );
        assert_eq!(
            duplicate_response.try_recv().unwrap().unwrap_err().status(),
            axum::http::StatusCode::CONFLICT
        );
        let expected_image = actor
            .materializations
            .back()
            .unwrap()
            .pending
            .owned
            .as_ref()
            .unwrap()
            .image
            .clone();
        let mut duplicates = Vec::new();
        for _ in 1..ownership::MAX_WAITERS {
            let (reply, response) = oneshot::channel();
            let ticket = actor
                .submit_owned_create(
                    message(connection_id(99), &offer),
                    attempt(proof, two, &offer),
                    reply,
                    UNIX_EPOCH,
                )
                .unwrap();
            assert_eq!(ticket, next_ticket);
            duplicates.push(response);
        }
        let (reply, _rejected) = oneshot::channel();
        assert!(matches!(
            actor.submit_owned_create(
                message(connection_id(99), &offer),
                attempt(proof, two, &offer),
                reply,
                UNIX_EPOCH,
            ),
            Err((
                _,
                OwnedAdmissionError::Authority(ownership::Error::Capacity)
            ))
        ));
        drop(duplicates.pop().unwrap());
        let (reply, response) = oneshot::channel();
        let ticket = actor
            .submit_owned_create(
                message(connection_id(99), &offer),
                attempt(proof, two, &offer),
                reply,
                UNIX_EPOCH,
            )
            .unwrap();
        assert_eq!(ticket, next_ticket);
        duplicates.push(response);
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none())
        );
        assert_eq!(actor.materializations.len(), 2);
        actor.ownership.retire(&old_ticket, now);
        assert!(actor.ownership.has_incarnation(incarnation));
        assert_eq!(
            actor.ownership.commit(&next_ticket, Vec::new(), now),
            Err(ownership::Error::InvalidTransition)
        );

        let remote = RoutePartition::new(1);
        let publication_id =
            connection.fixture_publication(crate::entity::TrackKind::Audio, "remote-residence");
        let generation = actor.lifecycle.next_generation();
        shards[1].fixture_mirror(crate::route::publication::PublicationSource {
            publication: publication_id,
            publisher: connection,
        });
        actor.publication_holders.issue(
            crate::route::publication::PublicationHolder {
                shard: remote,
                publication: publication_id,
                publisher: connection,
            },
            generation,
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
            4,
            "three prior shard fences plus delayed incarnation"
        );
        let (reply, mut response) = oneshot::channel();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            acks,
            NativeDeleteReply::Http(reply),
            actor.deletion_tx.clone(),
            bytes,
        ));
        for shard in &mut shards {
            assert_eq!(shard.apply_updates(1), 1);
        }
        pulsebeam_runtime::task::yield_now().await;
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        actor.advance_materializations();
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none())
        );

        shards[0].prepare_rtc(old_offer);
        assert_eq!(
            shards[0].participant_count(),
            1,
            "early fence did not prevent delayed install"
        );
        actor.advance_materializations();
        assert!(matches!(
            old_response.try_recv().unwrap(),
            Err(ControllerError::Superseded)
        ));
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none())
        );
        assert_eq!(shards[1].apply_updates(1), 0);
        pulsebeam_runtime::task::yield_now().await;
        assert!(
            matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "queued retirement is not an applied owner receipt"
        );
        assert_eq!(shards[0].participant_count(), 1);
        assert_eq!(shards[0].apply_updates(1), 1);
        assert_eq!(shards[0].participant_count(), 0);
        assert!(response.await.unwrap().is_ok());
        task.await.unwrap();
        let completed = actor.deletion_rx.recv().await.unwrap();
        actor.release_deletion(completed);
        assert_eq!(actor.deletion_bytes, 0);
        assert_eq!(actor.materializations.len(), 1);
        assert!(actor.ownership.has_incarnation(incarnation));
        actor.advance_materializations();
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none()),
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
        let generation = actor.lifecycle.next_generation();
        actor.stage_mirror_withdrawal(
            generation,
            crate::route::publication::PublicationHolder {
                shard: remote,
                publication: publication_id,
                publisher: connection,
            },
        );
        actor.publish_staged();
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
        assert_eq!(
            shards[2].apply_updates(1),
            0,
            "a shard with no issued permit is not a cutoff owner"
        );
        assert_eq!(shards[0].apply_updates(1), 1);
        pulsebeam_runtime::task::yield_now().await;
        assert!(matches!(
            actor.deletion_rx.try_recv(),
            Err(pulsebeam_runtime::sync::mpsc::error::TryRecvError::Empty)
        ));
        actor.advance_materializations();
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none()),
            "transport retirement cannot replace an earlier remote withdrawal's drain"
        );
        assert_eq!(shards[1].participant_count(), 1);
        assert!(matches!(
            next_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(shards[1].apply_updates(1), 1);
        assert_eq!(shards[1].apply_updates(1), 1);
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
        let (destination, next_offer) = take_rtc_offer(&mut residents);
        assert_eq!(destination, 0);
        assert_eq!(shards[0].participant_count(), 0);
        assert!(matches!(
            next_response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            actor.ownership.result(&next_ticket, now),
            Err(ownership::Error::ReplayUnavailable)
        ));
        assert!(!actor.current_incarnation(next_participant, connection_id(2)));
        shards[0].prepare_rtc(next_offer);
        assert_eq!(shards[0].participant_count(), 1);
        assert_eq!(shards[1].participant_count(), 1);
        actor.advance_materializations();
        let delivered = next_response.try_recv().unwrap().unwrap();
        assert_eq!(delivered.as_ref(), expected_image);
        for response in &mut duplicates {
            assert_eq!(
                response.try_recv().unwrap().unwrap().as_ref(),
                delivered.as_ref()
            );
        }
        assert_eq!(
            actor.ownership.result(&next_ticket, now).unwrap().as_ref(),
            delivered.as_ref(),
            "the complete image is cached before the first success is visible"
        );
        assert!(actor.materializations.is_empty());
        assert!(actor.current_incarnation(next_participant, connection_id(2)));
        assert!(!actor.current_incarnation(participant, connection));
        let (reply, mut replayed) = oneshot::channel();
        let recovered = actor
            .submit_owned_create(
                message(connection_id(100), &offer),
                attempt(proof, two, &offer),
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
                attempt(proof, two, &offer),
                reply,
                UNIX_EPOCH.checked_add(Duration::from_secs(expiry)).unwrap(),
            ),
            Err((
                _,
                OwnedAdmissionError::Request(ControllerError::AuthorizationExpired)
            ))
        ));
        assert!(actor.materializations.is_empty());
        assert!(
            residents
                .iter_mut()
                .all(|resident| resident.take().is_none())
        );
        assert_eq!(
            actor.ownership.result(&next_ticket, now).unwrap().as_ref(),
            delivered.as_ref()
        );
        assert_eq!(shards[0].participant_count(), 1);
        assert_eq!(shards[1].participant_count(), 1);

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
                actor: &mut ControllerActor<'_>,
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
            let issue_token = pulsebeam_server::sign_participant_token(
                &key,
                &full_grants("unselected"),
                "http-native",
                expiry,
            )
            .unwrap()
            .token;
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
            let mut scoped_request = br#"{"room":"http-target"}"#.to_vec();
            scoped_request.resize(1_024, b' ');
            let mut issuing = Box::pin(app.clone().oneshot(request(
                "native/admissions",
                &issue_token,
                scoped_request,
            )));
            let command = pulsebeam_runtime::select! {
                command = commands.recv() => command.unwrap(),
                _ = &mut issuing => panic!("capability HTTP response preceded controller processing"),
            };
            let ControllerCommand::Admission(command) = command else {
                panic!("expected issuance")
            };
            actor.process_admission(command, SystemTime::now());
            let issued = issuing.await.unwrap();
            assert_eq!(issued.status(), StatusCode::OK);
            assert_eq!(issued.headers()["cache-control"], "no-store");
            assert_eq!(issued.headers()["content-encoding"], "identity");
            assert!(actor.materializations.is_empty());
            assert!(
                residents
                    .iter_mut()
                    .all(|resident| resident.take().is_none())
            );
            let issued = to_bytes(issued.into_body(), 1_024).await.unwrap();
            let issued: serde_json::Value = serde_json::from_slice(&issued).unwrap();
            let owner = issued["owner"].as_str().unwrap();
            let body = serde_json::to_vec(&serde_json::json!({
                "profile": pulsebeam_proto::state::PROFILE, "room": "http-target", "offer": native_offer,
            }))
            .unwrap();
            let create = |token: &str| {
                let mut request = request("native", token, body.clone());
                request.headers_mut().insert(
                    "pulsebeam-owner",
                    axum::http::HeaderValue::from_str(owner).unwrap(),
                );
                request.headers_mut().insert(
                    "pulsebeam-attempt",
                    axum::http::HeaderValue::from_static("2"),
                );
                request
            };
            let mut malformed = create(&claim_token);
            malformed.headers_mut().insert(
                "pulsebeam-attempt",
                axum::http::HeaderValue::from_static("1"),
            );
            *malformed.body_mut() = Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "profile": pulsebeam_proto::state::PROFILE,
                    "room": "http-target",
                    "offer": "not SDP",
                }))
                .unwrap(),
            );
            let mut malformed = Box::pin(app.clone().oneshot(malformed));
            let command = pulsebeam_runtime::select! {
                command = commands.recv() => command.unwrap(),
                _ = &mut malformed => panic!("malformed offer response preceded owned admission"),
            };
            let ControllerCommand::Admission(command) = command else {
                panic!("expected owned admission for malformed offer")
            };
            actor.process_admission(command, SystemTime::now());
            let rejected = malformed.await.unwrap();
            assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
            assert!(actor.materializations.is_empty());
            assert!(
                residents
                    .iter_mut()
                    .all(|resident| resident.take().is_none())
            );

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
            let expected_answer = pending.answer.clone();
            assert_eq!(pending.profile, SignalingProtocol::State);
            assert!(pending.authorization.is_some());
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
            let (destination, offer) = take_rtc_offer(&mut residents);
            shards[destination].prepare_rtc(offer);
            actor.advance_materializations();
            let lost_response = creating.await.unwrap();
            assert_eq!(lost_response.status(), StatusCode::CREATED);
            let expected_headers = lost_response.headers().clone();
            drop(lost_response);
            assert!(actor.current_incarnation(http_participant, http_connection));
            let image = actor
                .ownership
                .result(&http_ticket, pulsebeam_runtime::time::Instant::now())
                .unwrap();
            let expected = crate::control::api::creation::into_response(creation::Delivery::new(
                image,
                actor.delivery_budget.reserve().unwrap(),
            ))
            .unwrap();
            let expected_body = to_bytes(expected.into_body(), ownership::MAX_RESULT_BYTES)
                .await
                .unwrap();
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
            assert!(
                str0m::change::SdpAnswer::from_sdp_string(state["answer"].as_str().unwrap())
                    .is_ok()
            );
            assert_eq!(expected_headers["content-type"], "application/json");
            assert_eq!(
                expected_headers["location"],
                format!("https://media.example/api/v1/native/{http_connection}")
            );
            let mut rejected_candidate = create(&claim_token);
            rejected_candidate.headers_mut().insert(
                "pulsebeam-attempt",
                axum::http::HeaderValue::from_static("3"),
            );
            let mut replacing = Box::pin(app.clone().oneshot(rejected_candidate));
            let command = pulsebeam_runtime::select! {
                command = commands.recv() => command.unwrap(),
                _ = &mut replacing => panic!("replacement bypassed materialization"),
            };
            let ControllerCommand::Admission(command) = command else {
                panic!("expected owned creation");
            };
            actor.process_admission(command, SystemTime::now());
            let (_, refused) = take_rtc_offer(&mut residents);
            assert!(refused.activation.is_some());
            let ack = refused.request.ack;
            assert!(actor.current_incarnation(http_participant, http_connection));
            ack.send(false).unwrap();
            actor.advance_materializations();
            assert_eq!(
                replacing.await.unwrap().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert!(actor.current_incarnation(http_participant, http_connection));
            actor.advance_incarnation_cutoffs();
            for shard in &mut shards {
                shard.apply_updates(usize::MAX);
            }
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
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
                (create(&changed_token), StatusCode::BAD_REQUEST),
                (changed_image, StatusCode::BAD_REQUEST),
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
                assert!(
                    residents
                        .iter_mut()
                        .all(|resident| resident.take().is_none())
                );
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
                assert!(
                    residents
                        .iter_mut()
                        .all(|resident| resident.take().is_none())
                );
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
            for (resident, shard) in residents.iter_mut().zip(&mut shards) {
                shard.drain_rtc_installs(resident);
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
            let installed = actor.core.registry.connection_count();
            actor.set_max_connections(std::num::NonZeroUsize::new(installed + 2));
            let mut unjoined = Vec::new();
            for index in 0..3 {
                let mut issuing = Box::pin(app.clone().oneshot(request(
                    "native/admissions",
                    &issue_token,
                    b"{}".to_vec(),
                )));
                let command = pulsebeam_runtime::select! {
                    command = commands.recv() => command.unwrap(),
                    _ = &mut issuing => panic!("roomless ticket bypassed the controller"),
                };
                let ControllerCommand::Admission(command) = command else {
                    panic!("expected issuance")
                };
                actor.process_admission(command, SystemTime::now());
                let issued = issuing.await.unwrap();
                assert_eq!(issued.status(), StatusCode::OK);
                let issued: serde_json::Value =
                    serde_json::from_slice(&to_bytes(issued.into_body(), 1_024).await.unwrap())
                        .unwrap();
                let mut create = request(
                    "native",
                    &issue_token,
                    serde_json::to_vec(&serde_json::json!({
                        "profile": pulsebeam_proto::state::PROFILE, "offer": native_offer,
                    }))
                    .unwrap(),
                );
                create.headers_mut().insert(
                    "pulsebeam-owner",
                    issued["owner"].as_str().unwrap().parse().unwrap(),
                );
                create.headers_mut().insert(
                    "pulsebeam-attempt",
                    axum::http::HeaderValue::from_static("1"),
                );
                let mut creating = Box::pin(app.clone().oneshot(create));
                let command = pulsebeam_runtime::select! {
                    command = commands.recv() => command.unwrap(),
                    response = &mut creating => panic!("roomless bootstrap returned {} before controller placement", response.unwrap().status()),
                };
                let ControllerCommand::Admission(command) = command else {
                    panic!("expected admission")
                };
                actor.process_admission(command, SystemTime::now());
                if index == 2 {
                    let denied = creating.await.unwrap();
                    assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert!(actor.materializations.is_empty());
                    assert_eq!(actor.core.registry.connection_count(), installed + 2);
                    break;
                }
                assert_eq!(actor.materializations.len(), 1);
                assert_eq!(actor.check_connection_capacity().is_ok(), index == 0);
                actor.advance_materializations();
                let (destination, offer) = take_rtc_offer(&mut residents);
                shards[destination].prepare_rtc(offer);
                actor.advance_materializations();
                assert_eq!(actor.check_connection_capacity().is_ok(), index == 0);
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
                .shard_id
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
            while shards[owner].apply_updates(64) != 0 {}
            pulsebeam_runtime::task::yield_now().await;
            assert!(
                futures_lite::future::poll_once(&mut deleting)
                    .await
                    .is_none()
            );
            for (index, shard) in shards.iter_mut().enumerate() {
                if index != owner {
                    while shard.apply_updates(64) != 0 {}
                }
            }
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
            vec![NativeCutoffReceipt::Shard(pending)],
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
            vec![NativeCutoffReceipt::Shard(pending)],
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
    async fn owned_publication_cutoff_waits_for_only_affected_shards_and_fences_replacements() {
        let mut actor_fabric = fixture_fabric(3);
        let mut actor = actor_with_shards(&mut actor_fabric, 3);
        actor.peer.updates.clear();
        let mut receivers = Vec::new();
        for index in 0..3 {
            let (writer, receiver) = revision_channel(RoutePartition::new(index));
            actor.peer.updates.push(writer);
            receivers.push(receiver);
        }
        let room_id = RoomId::new("owned-cutoff").unwrap();
        let publisher = crate::entity::fixture_participant_id();
        let subscriber = crate::entity::fixture_participant_id();
        let mut endpoints = Vec::new();
        for (participant, shard) in [(publisher, 0), (subscriber, 1)] {
            let connection = if shard == 0 {
                connection_id(1)
            } else {
                connection_id(3)
            };
            let address = actor.core.reserve_transport(
                RoutePartition::new(shard),
                pulsebeam_runtime::time::Instant::now(),
            );
            actor
                .core
                .registry
                .commit_candidate(
                    participant,
                    ProjectRoomKey::fixture(room_id),
                    RoutePartition::new(shard),
                    address,
                    connection,
                    SignalingProtocol::State,
                )
                .unwrap();
            actor.core.registry.mark_materialized(&participant);
            let (handoff, endpoint) =
                super::super::native::handoff::pair(connection, actor.native_ready_tx());
            let handler =
                StateProtocolHandler::new(participant, Some(room_id), None, handoff).unwrap();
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
            crate::track::Track::data(
                crate::track::TrackMeta {
                    room: crate::entity::ProjectRoomKey::fixture(room_id),
                    id: connection_id(1).fixture_publication_at(
                        crate::entity::TrackKind::Data,
                        "topic",
                        std::num::NonZeroU64::new(reference).unwrap(),
                    ),
                    origin: publisher,
                    connection_id: connection_id(1),
                    track_id: Some(crate::entity::TrackId::new("topic").unwrap()),
                },
                crate::track::Topic::for_test("topic"),
                crate::track::DataLane::Ordered,
            )
        };
        let first = make_track(1);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackSubscriptionAdded {
                room_id: ProjectRoomKey::fixture(room_id),
                subscriber,
                connection_id: connection_id(3),
                selector: TrackSelector::track(first.id()),
                selection: SelectionPolicy::All,
            },
        ));
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackPublished(first.clone()),
        ));
        for receiver in &mut receivers {
            while receiver.try_recv().is_ok() {}
        }
        let control = actor.native_connections.remove(&connection_id(1)).unwrap();
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::OwnedTrackUnpublished {
                meta: first.meta().clone(),
                reference: 1,
            },
        ));
        assert_eq!(actor.deletion_bytes, 0);
        actor.native_connections.insert(connection_id(1), control);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::OwnedTrackUnpublished {
                meta: first.meta().clone(),
                reference: 1,
            },
        ));
        assert!(actor.deletion_bytes > 0);
        let mut origin = receivers[0].try_recv().unwrap();
        let mut destination = receivers[1].try_recv().unwrap();
        assert!(receivers[2].try_recv().is_err());
        assert_eq!(origin.generation, destination.generation);
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());
        for ack in origin.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());
        for ack in destination.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
        let completed = actor.deletion_rx.recv().await.unwrap();
        actor.release_deletion(completed);
        assert_eq!(
            endpoints[0].result(),
            Some(TransportResult::PublicationCutoff {
                reference: 1,
                success: true
            })
        );
        assert!(endpoints[1].result().is_none());
        let released = actor.deletion_rx.recv().await.unwrap();
        actor.release_deletion(released);
        assert_eq!(actor.deletion_bytes, 0);

        let received = make_track(2);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackPublished(received.clone()),
        ));
        actor.handle_shard_event((
            RoutePartition::new(1),
            RoutingFact::OwnedSubscriptionSet {
                connection_id: connection_id(3),
                request: super::super::topology::OwnedSubscription {
                    source_room: ProjectRoomKey::fixture(room_id),
                    subscriber,
                    reference: 2,
                    track: received.id(),
                    enabled: true,
                },
            },
        ));
        for receiver in &mut receivers {
            while receiver.try_recv().is_ok() {}
        }
        actor.handle_shard_event((
            RoutePartition::new(1),
            RoutingFact::OwnedSubscriptionRemoved {
                source_room: ProjectRoomKey::fixture(room_id),
                subscriber,
                connection_id: connection_id(3),
                reference: 2,
            },
        ));
        let mut origin = receivers[0].try_recv().unwrap();
        let mut destination = receivers[1].try_recv().unwrap();
        assert!(receivers[2].try_recv().is_err());
        for ack in origin.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
        pulsebeam_runtime::task::yield_now().await;
        assert!(actor.deletion_rx.try_recv().is_err());
        for ack in destination.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
        for _ in 0..2 {
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
        }
        assert_eq!(
            endpoints[1].result(),
            Some(TransportResult::PublicationCutoff {
                reference: 2,
                success: true
            })
        );
        assert!(endpoints[0].result().is_none());
        assert_eq!(actor.deletion_bytes, 0);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackUnpublished(received.meta().clone()),
        ));
        for receiver in &mut receivers {
            while receiver.try_recv().is_ok() {}
        }

        let rejected = make_track(3);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackPublished(rejected.clone()),
        ));
        actor.deletion_bytes = PENDING_NATIVE_DELETE_BYTES;
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::OwnedTrackUnpublished {
                meta: rejected.meta().clone(),
                reference: 3,
            },
        ));
        assert_eq!(actor.deletion_bytes, PENDING_NATIVE_DELETE_BYTES);
        assert_eq!(
            endpoints[0].result(),
            Some(TransportResult::PublicationCutoff {
                reference: 3,
                success: false
            })
        );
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
                    pulsebeam_runtime::time::Instant::now()
                )
                .is_none()
        );
        actor.deletion_bytes = 0;
        for receiver in &mut receivers {
            while receiver.try_recv().is_ok() {}
        }

        let second = make_track(5);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackPublished(second.clone()),
        ));
        for receiver in &mut receivers {
            while receiver.try_recv().is_ok() {}
        }
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::OwnedTrackUnpublished {
                meta: second.meta().clone(),
                reference: 5,
            },
        ));
        let address = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        actor
            .core
            .registry
            .commit_candidate(
                publisher,
                ProjectRoomKey::fixture(room_id),
                RoutePartition::new(0),
                address,
                connection_id(2),
                SignalingProtocol::State,
            )
            .unwrap();
        let successor = fixture_native_endpoint(&mut actor, publisher, room_id, connection_id(2));
        endpoints.push(successor);
        for receiver in &mut receivers {
            while let Ok(mut update) = receiver.try_recv() {
                for ack in update.cutoff_acks.drain(..) {
                    ack.send(()).unwrap();
                }
            }
        }
        for _ in 0..2 {
            let completed = actor.deletion_rx.recv().await.unwrap();
            actor.release_deletion(completed);
        }
        assert!(
            endpoints
                .iter_mut()
                .all(|endpoint| endpoint.result().is_none())
        );
        assert!(actor.materializations.is_empty());
        assert_eq!(actor.deletion_bytes, 0);
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::OwnedTrackUnpublished {
                meta: second.meta().clone(),
                reference: 5,
            },
        ));
        assert_eq!(actor.deletion_bytes, 0);
        assert!(actor.materializations.is_empty());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn owned_publication_timeout_reports_failure_but_retains_fence_credit() {
        let (ack, pending) = oneshot::channel();
        let (completed, mut results) = pulsebeam_runtime::sync::mpsc::channel(2);
        let participant = crate::entity::fixture_participant_id();
        let task = pulsebeam_runtime::task::spawn(complete_native_delete(
            vec![NativeCutoffReceipt::Shard(pending)],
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
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let room_id = RoomId::new("expired-prepare").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let transport = actor
            .core
            .reserve_transport(RoutePartition::new(0), runtime_now);
        let lease = authorization_lease(
            10,
            UNIX_EPOCH,
            runtime_now,
            "expiry",
            room_id,
            participant_id,
        );

        let result = actor.commit_fixture_candidate(
            participant_id,
            room_id,
            RoutePartition::new(0),
            transport,
            connection_id(1),
            Some(lease),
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
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let room_id = RoomId::new("expiry").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let transport = actor
            .core
            .reserve_transport(RoutePartition::new(0), runtime_now);
        let lease = authorization_lease(
            10,
            UNIX_EPOCH,
            runtime_now,
            "expiry",
            room_id,
            participant_id,
        );
        actor
            .commit_fixture_candidate(
                participant_id,
                room_id,
                RoutePartition::new(0),
                transport,
                connection_id(1),
                Some(lease),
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
        let registry = KeyRegistry::new(
            project,
            vec![pulsebeam_core::auth::KeyRegistryEntry {
                key_id: *pulsebeam_core::auth::DEVELOPMENT_API_KEY_ID,
                public_key: *pulsebeam_core::auth::DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )
        .unwrap();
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
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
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
                let shard = RoutePartition::new(0);
                let transport = actor.core.reserve_transport(shard, runtime_now);
                actor
                    .commit_fixture_candidate(
                        participant,
                        room,
                        shard,
                        transport,
                        conn,
                        Some(lease.clone()),
                        SignalingProtocol::State,
                        now,
                    )
                    .unwrap();
                assert!(
                    actor
                        .commit_fixture_candidate(
                            participant,
                            room,
                            shard,
                            transport,
                            conn,
                            Some(lease),
                            SignalingProtocol::State,
                            now
                        )
                        .is_err()
                );
            }
            let _endpoint = fixture_native_endpoint(&mut actor, participant, room, connection);
            let mut finish = |token: &str| {
                let verified = authenticate(token).authorize_room(room).unwrap();
                finish_fixture_renewal(
                    &mut actor,
                    RenewalResult {
                        participant,
                        connection_id: connection,
                        request: std::num::NonZeroU64::MIN,
                        expected_revision: 1,
                        verified: Some(verified),
                    },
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
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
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
        let transport = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        actor
            .commit_fixture_candidate(
                participant_id,
                room_id,
                RoutePartition::new(0),
                transport,
                connection,
                Some(old_lease.clone()),
                SignalingProtocol::State,
                now,
            )
            .unwrap();
        let verified = VerifiedAuthorization {
            token_id: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
            grants: full_grants("*"),
            project_id: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room_id: Some(room_id),
            participant_id,
            expiry: AuthorizationExpiry::from_unix_seconds(unix_now + 120),
        };
        let mut endpoint = fixture_native_endpoint(&mut actor, participant_id, room_id, connection);
        let renewal_request = std::num::NonZeroU64::MIN;
        let rejected = |revision| TransportResult::Authorization {
            request: Some(renewal_request),
            revision,
            expiry: None,
        };
        let mut wrong_identity = verified.clone();
        wrong_identity.participant_id = crate::entity::ParticipantId::new("mallory").unwrap();
        finish_fixture_renewal(
            &mut actor,
            RenewalResult {
                participant: participant_id,
                connection_id: connection,
                request: renewal_request,
                expected_revision: 1,
                verified: Some(wrong_identity),
            },
        );
        let mut wrong_project = verified.clone();
        wrong_project.project_id = pulsebeam_core::identity::ProjectId::new();
        let mut wrong_room_name = verified.clone();
        wrong_room_name.room_id = Some(RoomId::new("other-room").unwrap());
        for invalid in [wrong_project, wrong_room_name] {
            finish_fixture_renewal(
                &mut actor,
                RenewalResult {
                    participant: participant_id,
                    connection_id: connection,
                    request: renewal_request,
                    expected_revision: 1,
                    verified: Some(invalid),
                },
            );
        }
        let mut shorter = verified.clone();
        shorter.expiry = AuthorizationExpiry::from_unix_seconds(old_expiry);
        finish_fixture_renewal(
            &mut actor,
            RenewalResult {
                participant: participant_id,
                connection_id: connection,
                request: renewal_request,
                expected_revision: 1,
                verified: Some(shorter),
            },
        );
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .authorization,
            Some(old_lease)
        );
        assert_eq!(actor.authorization_expiries.len(), 1);
        for _ in 0..4 {
            assert_eq!(endpoint.result(), Some(rejected(1)));
        }
        assert!(endpoint.result().is_none());

        finish_fixture_renewal(
            &mut actor,
            RenewalResult {
                participant: participant_id,
                connection_id: connection,
                request: renewal_request,
                expected_revision: 1,
                verified: Some(verified.clone()),
            },
        );
        let accepted = actor
            .core
            .registry
            .get_incarnation(participant_id, connection)
            .unwrap()
            .authorization
            .as_ref()
            .unwrap();
        assert_eq!(accepted.expiry().unix_seconds(), unix_now + 120);
        assert_eq!(accepted.authority.token_id, verified.token_id);
        assert_eq!(actor.authorization_expiries.len(), 1);
        assert_eq!(
            endpoint.result(),
            Some(TransportResult::Authorization {
                request: Some(renewal_request),
                revision: 2,
                expiry: Some((unix_now + 120).try_into().unwrap()),
            })
        );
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
            .clone()
            .unwrap();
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
        assert_eq!(
            endpoint.result(),
            Some(TransportResult::Authorization {
                request: None,
                revision: 3,
                expiry: Some((unix_now + 30).try_into().unwrap()),
            })
        );
        assert!(matches!(
            actor.replace_authorization(request(), now, pulsebeam_runtime::time::Instant::now()),
            Err(ControllerError::AuthorizationPrecondition { revision: 3 })
        ));
        finish_fixture_renewal(
            &mut actor,
            RenewalResult {
                participant: participant_id,
                connection_id: connection,
                request: renewal_request,
                expected_revision: 1,
                verified: Some(verified.clone()),
            },
        );
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .authorization,
            Some(current.clone())
        );
        assert_eq!(endpoint.result(), Some(rejected(1)));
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
            Some(current.clone())
        );
        assert!(endpoint.result().is_none());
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
        assert!(matches!(
            exhausted.replacing(
                narrowed.clone(),
                now,
                pulsebeam_runtime::time::Instant::now()
            ),
            Err(ControllerError::ServiceUnavailable)
        ));
        let mut stale = request();
        stale.connection_id = connection_id(2);
        assert!(matches!(
            actor.replace_authorization(stale, now, pulsebeam_runtime::time::Instant::now()),
            Err(ControllerError::GrantGone)
        ));
        finish_fixture_renewal(
            &mut actor,
            RenewalResult {
                participant: participant_id,
                connection_id: connection_id(2),
                request: renewal_request,
                expected_revision: 1,
                verified: None,
            },
        );
        assert!(endpoint.result().is_none());
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .unwrap()
                .authorization,
            Some(current)
        );

        let mut no_join = verified;
        no_join.grants = full_grants("elsewhere");
        no_join.expiry = AuthorizationExpiry::from_unix_seconds(unix_now + 180);
        finish_fixture_renewal(
            &mut actor,
            RenewalResult {
                participant: participant_id,
                connection_id: connection,
                request: renewal_request,
                expected_revision: 3,
                verified: Some(no_join),
            },
        );
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        assert!(
            endpoint.result().is_none(),
            "revocation fences the old result lane"
        );
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn renewal_verifies_jwt_off_control_loop_and_commits_only_current_identity() {
        use pulsebeam_core::auth::{
            DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID,
            KeyRegistryEntry,
        };
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        actor.set_key_registry(Some(
            KeyRegistry::new(
                *DEVELOPMENT_PROJECT_ID,
                vec![KeyRegistryEntry {
                    key_id: *DEVELOPMENT_API_KEY_ID,
                    public_key: *DEVELOPMENT_API_PUBLIC_KEY,
                }],
            )
            .unwrap(),
        ));
        let room = RoomId::new("renewal-room").unwrap();
        let external = crate::entity::ParticipantId::new("alice").unwrap();
        let room_id = room;
        let participant = external;
        let connection = connection_id(1);
        let now = SystemTime::now();
        let unix_now = now.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let previous = authorization_lease(
            unix_now + 60,
            now,
            pulsebeam_runtime::time::Instant::now(),
            "renewal-room",
            room_id,
            participant,
        );
        let transport = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        actor
            .commit_fixture_candidate(
                participant,
                room_id,
                RoutePartition::new(0),
                transport,
                connection,
                Some(previous),
                SignalingProtocol::State,
                now,
            )
            .unwrap();
        let mut endpoint = fixture_native_endpoint(&mut actor, participant, room, connection);
        let request = std::num::NonZeroU64::MIN;
        let token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key().unwrap(),
            &full_grants((room).as_str()),
            (external).as_str(),
            unix_now + 120,
        )
        .unwrap()
        .token;
        assert!(
            !format!(
                "{:?}",
                RoutingFact::RenewAuthorization {
                    participant,
                    connection_id: connection,
                    request,
                    token: crate::fabric_node::routing_port::RenewalToken(token.clone()),
                }
            )
            .contains(&token)
        );
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::RenewAuthorization {
                participant,
                connection_id: connection,
                request,
                token: crate::fabric_node::routing_port::RenewalToken(token),
            },
        ));
        let result =
            pulsebeam_runtime::time::timeout(Duration::from_secs(2), actor.renewal_rx.recv())
                .await
                .unwrap()
                .unwrap();
        actor.finish_renewal(result);
        assert_eq!(
            actor
                .core
                .registry
                .get_participant(&participant)
                .unwrap()
                .authorization
                .as_ref()
                .unwrap()
                .expiry()
                .unix_seconds(),
            unix_now + 120
        );
        assert_eq!(actor.authorization_expiries.len(), 1);
        assert_eq!(
            endpoint.result(),
            Some(TransportResult::Authorization {
                request: Some(request),
                revision: 2,
                expiry: Some((unix_now + 120).try_into().unwrap()),
            })
        );
    }

    #[test]
    fn remote_receipt_needs_a_local_attempt_and_fresh_authority() {
        use ownership::{Error, RequestBinding, receipt::tests::offline_issuer_fixture};
        use std::num::NonZeroU64;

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
        let mut issuer_fabric = fixture_fabric(1);
        let mut issuer = actor(&mut issuer_fabric);
        let mut receiver_fabric = fixture_fabric(1);
        let mut receiver = actor(&mut receiver_fabric);
        receiver.ownership_entropy = pulsebeam_runtime::rand::seeded_rng(43);
        receiver.network.receipt_trust =
            Some(ownership::receipt::Authority::Local(receiving_trust));
        receiver.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
            "127.0.0.1:6000".parse().unwrap(),
        )]);
        let principal = ownership::PrincipalKey::from_verified(&lease.authority);
        let issuer_attempt = issuer
            .ownership
            .issue(principal.clone(), now, &mut issuer.ownership_entropy)
            .unwrap();
        let receiver_attempt = receiver
            .ownership
            .issue(principal, now, &mut receiver.ownership_entropy)
            .unwrap();
        let (_, offer) = crate::control::negotiator::application_only_test_connection_and_offer();
        let message = || CreateParticipant {
            state: ParticipantState {
                room_id: Some(room),
                participant_id: participant,
                connection_id: candidate,
                old_connection_id: None,
                authorization: Some(lease.clone()),
                selection: super::super::sdp::Selection::Native,
                profile: SignalingProtocol::State,
                rtp_capabilities: Some(crate::control::rtp::capabilities()),
            },
            offer: offer.clone(),
        };
        let attempt = |proof, body: &[u8]| OwnershipAttempt {
            proof,
            sequence: NonZeroU64::MIN,
            binding: RequestBinding::for_native(body, "credential").unwrap(),
            location: axum::http::HeaderValue::from_static("https://receiver.test/native/resource"),
            successor_receipt: Some(receipt.proof.clone()),
        };
        drop(issuer);
        assert!(matches!(
            receiver.begin_owned_create(message(), attempt(issuer_attempt, b"request"), wall_now),
            Err(OwnedAdmissionError::Authority(Error::UnknownProof))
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
        receiver.discard_materialization(*pending, MaterializationCutoffs::new());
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
        let admit = |actor: &mut ControllerActor<'_>, conn| {
            let lease = authorization_lease(
                expiry,
                wall_now,
                now,
                "peer-reconciliation",
                room,
                participant,
            );
            let shard = RoutePartition::new(0);
            let address = actor.core.reserve_transport(shard, now);
            actor
                .commit_fixture_candidate(
                    participant,
                    room,
                    shard,
                    address,
                    conn,
                    Some(lease),
                    SignalingProtocol::State,
                    wall_now,
                )
                .unwrap();
        };
        let mut left_fabric = fixture_fabric(2);
        let mut left = actor_with_shards(&mut left_fabric, 2);
        let mut right_fabric = fixture_fabric(1);
        let mut right = actor(&mut right_fabric);
        admit(&mut left, connection_id(1));
        admit(&mut right, connection_id(2));
        let subscriber = ParticipantId::new("receiver").unwrap();
        let subscriber_connection = connection_id(3);
        let subscriber_shard = RoutePartition::new(1);
        let address = left.core.reserve_transport(subscriber_shard, now);
        left.commit_fixture_candidate(
            subscriber,
            room,
            subscriber_shard,
            address,
            subscriber_connection,
            None,
            SignalingProtocol::State,
            wall_now,
        )
        .unwrap();
        let (writer, reader) = revision_channel(subscriber_shard);
        left.peer.updates[1] = writer;
        let mut subscriber_core = crate::fabric_node::core::RoutingFixture::new(
            subscriber_shard,
            4,
            2,
            crate::clock::WallAnchor::new(wall_now, now),
            reader,
        );
        let mut resources = crate::control::NegotiatedResources::empty_for_test();
        let _handoff = crate::control::native::fixture::execution_handoff(
            &mut resources,
            subscriber_connection,
        );
        let (ack, received) = pulsebeam_runtime::sync::oneshot::channel();
        subscriber_core.prepare_rtc(rtc_install::Offer {
            request: rtc_install::Request {
                transport: address,
                ingress: None,
                config: Box::new(crate::participant::ConnectionConfig {
                    residence: None,
                    scope: ProjectRoomKey::fixture(room).into(),
                    participant_id: subscriber,
                    connection_id: subscriber_connection,
                    profile: SignalingProtocol::State,
                    authorization_expiry: None,
                    rtc: crate::control::application_only_test_connection(),
                    resources,
                }),
                ack,
            },
            activation: None,
            installed: oneshot::channel().0,
        });
        assert!(received.await.unwrap());
        let shutdown = pulsebeam_runtime::sync::CancellationToken::new();
        let shard = RoutePartition::new(0);
        let channels = |peer: &mut crate::control::peer_io::PeerIo| {
            let (update_writer, updates) = revision_channel(shard);
            peer.updates[0] = update_writer;
            let (command_tx, command_rx) = mailbox::bounded(NonZeroUsize::MIN);
            let (event_tx, event_rx) = mailbox::bounded(NonZeroUsize::new(4).unwrap());
            (
                peer_ownership::Control::new(command_tx),
                event_tx,
                updates,
                command_rx,
                event_rx,
            )
        };
        let (left_control, left_events, mut left_updates, left_commands, mut left_rx) =
            channels(left.peer);
        let (right_control, right_events, mut right_updates, right_commands, mut right_rx) =
            channels(right.peer);
        let left_run = FabricRuntime::run_edge(left, left_commands, &mut left_rx, shutdown.clone());
        let right_run = FabricRuntime::run_edge(right, right_commands, &mut right_rx, shutdown);
        let scenario = async {
            let (left, right) = (left_control, right_control);
            let left_view = left.read().await.unwrap();
            let right_view = right.read().await.unwrap();
            let [(endpoint, low)] = left_view.as_ref() else {
                panic!("one live left claim");
            };
            let [(same_endpoint, high)] = right_view.as_ref() else {
                panic!("one live right claim");
            };
            assert_eq!(endpoint, same_endpoint);
            assert!(low.claim < high.claim);
            let endpoint = *endpoint;
            let publish = |events: &mailbox::Sender<RoutingFactMessage>,
                           connection: ConnectionId| {
                let publication = connection.fixture_publication_at(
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
                    crate::track::DataLane::Ordered,
                );
                assert!(
                    events
                        .try_send((shard, RoutingFact::TrackPublished(track)))
                        .is_ok()
                );
                publication
            };
            let low_publication = publish(&left_events, connection_id(1));
            let high_publication = publish(&right_events, connection_id(2));
            assert!(
                left_events
                    .try_send((
                        subscriber_shard,
                        RoutingFact::TrackSubscriptionAdded {
                            room_id: endpoint.room,
                            subscriber,
                            connection_id: subscriber_connection,
                            selector: TrackSelector::track(low_publication),
                            selection: SelectionPolicy::All,
                        }
                    ))
                    .is_ok()
            );
            let left_node = pulsebeam_core::identity::NodeId::new();
            let right_node = pulsebeam_core::identity::NodeId::new();
            let one = NonZeroU64::MIN;
            let two = NonZeroU64::new(2).unwrap();
            let fresh_until = now + Duration::from_secs(10);
            let from_left = right.open(left_node, one).await.unwrap();
            let from_right = left.open(right_node, one).await.unwrap();
            subscriber_core.apply_updates(16);
            assert!(
                subscriber_core.has_publication_receiver(low_publication, subscriber_connection),
                "the exact subscription must exist before defeat"
            );
            for (updates, publication) in [
                (&mut left_updates, low_publication),
                (&mut right_updates, high_publication),
            ] {
                let mut installed = false;
                while let Ok(update) = updates.try_recv() {
                    installed |= update
                        .local_publication_installs
                        .iter()
                        .any(|source| source.publication == publication);
                }
                assert!(
                    installed,
                    "both isolated publishers must receive publication acceptance before reconciliation"
                );
            }

            let left_view = left.read().await.unwrap();
            let right_view = right.read().await.unwrap();
            for (snapshot, publication) in [
                (&left_view, low_publication),
                (&right_view, high_publication),
            ] {
                assert_eq!(snapshot.len(), 1);
                let (published_endpoint, fact) = &snapshot[0];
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
                        (endpoint, Some(left_view[0].1.clone())),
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
            assert!(left.read().await.unwrap().is_empty());
            subscriber_core.apply_updates(16);
            assert!(
                !subscriber_core.has_publication_receiver(low_publication, subscriber_connection),
                "the subscription to the defeated publication survived"
            );
            let mut removed_track = false;
            let mut retired_transport = false;
            while let Ok(update) = left_updates.try_recv() {
                removed_track |= update.local_publication_ends.iter().any(|end| {
                    end.publication == low_publication && end.publisher == connection_id(1)
                });
                retired_transport |= update
                    .participant_retirements
                    .iter()
                    .any(|target| target.connection == connection_id(1));
            }
            assert!(
                removed_track && retired_transport,
                "defeat publishes a cutoff for the local publication and transport"
            );
            while let Ok(update) = right_updates.try_recv() {
                assert!(update.local_publication_ends.is_empty());
                assert!(update.participant_retirements.is_empty());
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
            assert!(left.read().await.unwrap().is_empty());
            assert!(
                left_updates.try_recv().is_err(),
                "late publication cannot recreate a defeated transport's state"
            );
        };
        // The fixture models the peer exchange, not every shard's cutoff acks.
        pulsebeam_runtime::select! {
            _ = left_run => panic!("left controller exited during the peer exchange"),
            _ = right_run => panic!("right controller exited during the peer exchange"),
            _ = scenario => {},
        }
    }

    #[test]
    fn old_expiry_work_cannot_close_replacement() {
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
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
        let old_transport = actor
            .core
            .reserve_transport(RoutePartition::new(0), runtime_now);
        actor
            .commit_fixture_candidate(
                participant_id,
                room_id,
                RoutePartition::new(0),
                old_transport,
                old_id,
                Some(old_lease),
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
        let current_transport = actor
            .core
            .reserve_transport(RoutePartition::new(0), runtime_now);
        let previous = actor
            .commit_fixture_candidate(
                participant_id,
                room_id,
                RoutePartition::new(0),
                current_transport,
                current_id,
                Some(current_lease),
                SignalingProtocol::State,
                UNIX_EPOCH,
            )
            .unwrap()
            .unwrap();
        actor.terminate_incarnation(
            participant_id,
            previous,
            false,
            ConnectionEnd::Replaced(None),
        );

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
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let room_id = RoomId::new("bounded-expiry").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let runtime_now = pulsebeam_runtime::time::Instant::now();
        let shard = RoutePartition::new(0);
        let (writer, updates) = revision_channel(shard);
        actor.peer.updates[0] = writer;
        let mut execution = crate::fabric_node::core::RoutingFixture::new(
            shard,
            4,
            1,
            crate::clock::WallAnchor::new(UNIX_EPOCH, runtime_now),
            updates,
        );

        for sequence in 1..=100 {
            let transport = actor
                .core
                .reserve_transport(RoutePartition::new(0), runtime_now);
            let lease = authorization_lease(
                i64::MAX.unsigned_abs(),
                UNIX_EPOCH,
                runtime_now,
                "bounded-expiry",
                room_id,
                participant_id,
            );
            let previous = actor
                .commit_fixture_candidate(
                    participant_id,
                    room_id,
                    RoutePartition::new(0),
                    transport,
                    connection_id(sequence),
                    Some(lease),
                    SignalingProtocol::State,
                    UNIX_EPOCH,
                )
                .unwrap();
            if let Some(previous) = previous {
                actor.terminate_incarnation(
                    participant_id,
                    previous,
                    false,
                    ConnectionEnd::Replaced(None),
                );
                assert!(execution.apply_updates(usize::MAX) > 0);
                actor.advance_materializations();
            }
        }

        let current = actor
            .core
            .registry
            .get_participant(&participant_id)
            .unwrap();
        assert_eq!(current.connection_id, connection_id(100));
        let current_lease = current.authorization.clone().unwrap();
        assert_eq!(current_lease.native_expiry(), Ok(i64::MAX));
        assert_eq!(actor.authorization_expiries.len(), 1);

        for (room, participant) in [
            (RoomId::new("other-room").unwrap(), participant_id),
            (room_id, ParticipantId::new("mallory").unwrap()),
        ] {
            assert!(matches!(
                actor.begin_create_participant(
                    ParticipantState {
                        room_id: Some(room),
                        participant_id: participant,

                        connection_id: connection_id(101),
                        old_connection_id: None,
                        authorization: Some(current_lease.clone()),
                        selection: super::super::sdp::Selection::Native,
                        profile: SignalingProtocol::State,
                        rtp_capabilities: Some(crate::control::rtp::capabilities()),
                    },
                    String::new(),
                ),
                Err(ControllerError::AuthorizationRejected)
            ));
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
            actor.begin_create_participant(
                ParticipantState {
                    room_id: Some(room_id),
                    participant_id,

                    connection_id: connection_id(101),
                    old_connection_id: None,
                    authorization: Some(unrepresentable.clone()),
                    selection: super::super::sdp::Selection::Native,
                    profile: SignalingProtocol::State,
                    rtp_capabilities: Some(crate::control::rtp::capabilities()),
                },
                String::new(),
            ),
            Err(ControllerError::AuthorizationRejected)
        ));
        let transport = actor
            .core
            .reserve_transport(RoutePartition::new(0), runtime_now);
        assert!(matches!(
            actor.commit_fixture_candidate(
                participant_id,
                room_id,
                RoutePartition::new(0),
                transport,
                connection_id(101),
                Some(unrepresentable),
                SignalingProtocol::State,
                UNIX_EPOCH,
            ),
            Err(ControllerError::AuthorizationRejected)
        ));
        actor.core.release_transport(transport, runtime_now);
        let current = actor
            .core
            .registry
            .get_participant(&participant_id)
            .unwrap();
        assert_eq!(current.connection_id, connection_id(100));
        assert_eq!(current.authorization, Some(current_lease));
        assert_eq!(actor.authorization_expiries.len(), 1);
    }

    #[test]
    fn controller_orders_commits_and_fences_every_stale_teardown_source() {
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let room_id = RoomId::new("replacement").unwrap();
        let participant_id = crate::entity::fixture_participant_id();
        let old = connection_id(1);
        let current = connection_id(3);
        let old_transport = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        let current_transport = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        actor
            .core
            .registry
            .commit_candidate(
                participant_id,
                ProjectRoomKey::fixture(room_id),
                RoutePartition::new(0),
                old_transport,
                old,
                SignalingProtocol::State,
            )
            .unwrap();
        let prepared = |connection_id, transport| PendingMaterialization {
            native: None,
            shard: RoutePartition::new(0),
            request: None,
            ack: None,
            participant: participant_id,

            claim: ownership::ClaimRank::root(connection_id),
            authorization: None,
            profile: SignalingProtocol::State,
            transport,
            scope: ProjectRoomKey::fixture(room_id).into(),
            answer: "native-answer".to_owned(),
            whep_bindings: Default::default(),
            owned: None,
        };
        let pending_transport = actor.core.reserve_transport(
            RoutePartition::new(0),
            pulsebeam_runtime::time::Instant::now(),
        );
        let (ack, receiver) = oneshot::channel();
        let (reply, mut response) = oneshot::channel();
        actor.materializations.push_back(MaterializationWork {
            pending: prepared(connection_id(2), pending_transport),
            reply: MaterializationReply::Create(reply),
            ack: receiver,
            rtc_install: None,
            ready: None,
            awaiting_predecessor_cutoff: false,
            rtc_barrier: None,
            superseded: false,
            cutoffs: MaterializationCutoffs::new(),
            started: pulsebeam_runtime::time::Instant::now(),
        });
        let complete = |actor: &mut ControllerActor<'_>, pending: PendingMaterialization| {
            use ownership::install::{self, Finish, InstallObservation};
            let applied = InstallObservation::Quic(true).applied(pending.incarnation());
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
                RoutePartition::new(0),
                old_transport,
                old,
                SignalingProtocol::State,
            ),
            Err(CommitCandidateError::Superseded)
        );

        actor.process_command(
            DeleteParticipant {
                room_id,
                participant_id,
                connection_id: old,
                profile: SignalingProtocol::State,
            }
            .into(),
        );
        for _ in 0..3 {
            actor.handle_shard_event((
                RoutePartition::new(0),
                RoutingFact::ParticipantClosed {
                    participant: participant_id,
                    connection_id: old,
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

        actor.process_command(
            DeleteParticipant {
                room_id,
                participant_id,
                connection_id: current,
                profile: SignalingProtocol::Whip,
            }
            .into(),
        );
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_some()
        );

        actor.process_command(
            DeleteParticipant {
                room_id,
                participant_id,
                connection_id: current,
                profile: SignalingProtocol::State,
            }
            .into(),
        );
        assert!(
            actor
                .core
                .registry
                .get_participant(&participant_id)
                .is_none()
        );
        ack.send(true).unwrap();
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

        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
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
        let open_view = |network: &mut PeerNetwork, issuer: Issuer, endpoints| {
            let now = pulsebeam_runtime::time::Instant::now();
            let deadline = now + Duration::from_secs(1);
            let session = network
                .observations
                .open(issuer.node, issuer.incarnation, None)
                .unwrap();
            network
                .observations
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
        open_view(actor.network, witness_issuer, Box::new([]));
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
            .network
            .observations
            .open(remote.node, remote.incarnation, None)
            .unwrap();
        actor
            .network
            .observations
            .snapshot(remote_session, sequence, Box::new([]), now, deadline)
            .unwrap();
        actor.network.receipt_trust = Some(Authority::Provisioned(Box::new(trust)));

        use crate::cluster::handoff::{Owner, Store};
        use publisher_handoffs::Frame;
        let directory = tempfile::tempdir().unwrap();
        actor
            .network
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
        let shard = RoutePartition::new(0);
        let connection = connection_id(7);
        let transport = actor.core.reserve_transport(shard, now);
        let incarnation = Incarnation {
            participant,
            connection,
            transport,
        };
        let rank = ClaimRank::root(connection);
        let principal = PrincipalKey::from_verified(&lease.authority);
        let proof = actor
            .ownership
            .issue(principal.clone(), now, &mut actor.ownership_entropy)
            .unwrap();
        let request = RequestBinding::for_native(b"offer", "credential").unwrap();
        let Admission::Start(ticket) = actor
            .ownership
            .begin(&principal, proof, NonZeroU64::MIN, request, now)
            .unwrap()
        else {
            panic!("fresh attempt")
        };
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
                shard,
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
        let mut successor_fabric = fixture_fabric(1);
        let mut successor = self::actor(&mut successor_fabric);
        let mut remote_trust = remote_trust;
        let remote_checkpoint = remote_trust.checkpoint();
        let issuer_checkpoint = || {
            let trust =
                Trust::new(local, ApiSigningKey::from_seed([1; 32]), remote, b_key).unwrap();
            trust.checkpoint()
        };
        install_view(&mut remote_trust, local, issuer_checkpoint());
        let session = open_view(successor.network, local, Box::new([]));
        successor.network.receipt_trust = Some(Authority::Provisioned(Box::new(remote_trust)));
        let successor_dir = tempfile::tempdir().unwrap();
        successor
            .network
            .set_publisher_handoff_store(Store::open(successor_dir.path()).unwrap())
            .unwrap();
        let (handoff, _owner_endpoint) =
            super::super::native::handoff::pair(connection, actor.native_ready_tx());
        actor.native_connections.insert(
            connection,
            NativeService {
                handler: StateProtocolHandler::new(participant, Some(room.room), None, handoff)
                    .unwrap(),
                deadline: None,
            },
        );
        let keys = KeyRegistry::new(
            room.project,
            vec![pulsebeam_core::auth::KeyRegistryEntry {
                key_id: *pulsebeam_core::auth::DEVELOPMENT_API_KEY_ID,
                public_key: *pulsebeam_core::auth::DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )
        .unwrap();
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
        let operate = async |actor: &mut ControllerActor<'_>, request: serde_json::Value| {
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
        let initiate = async |actor: &mut ControllerActor<'_>,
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
        let status = async |actor: &mut ControllerActor<'_>,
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
        let publication =
            connection.fixture_publication(crate::entity::TrackKind::Audio, "microphone");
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
                .publish(track, &actor.core.registry, now)
                .is_some()
        );
        let standby = |actor: &mut ControllerActor<'_>, subject, operation| {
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
            publication: target
                .connection
                .fixture_publication(crate::entity::TrackKind::Audio, label),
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
        let completion = actor.network.publisher_handoffs.wait_for_write().await;
        actor.network.publisher_handoffs.complete_write(completion);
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
                .network
                .publisher_handoffs
                .offer((remote.node, NonZeroU64::new(2).unwrap()), now)
                .is_none()
        );
        let offer = actor
            .network
            .publisher_handoffs
            .offer(target_origin, now)
            .unwrap();
        let Some(Frame::Offer(proof)) = Frame::decode(&offer) else {
            panic!("handoff offer")
        };
        let handoff = proof.handoff;
        assert!(handoff.successor == target);
        assert!(
            actor
                .network
                .publisher_handoffs
                .offer(target_origin, now)
                .is_none()
        );

        pulsebeam_runtime::time::advance(Duration::from_secs(301)).await;
        assert!(matches!(
            successor
                .network
                .accept_publisher_handoff(session, *proof, |endpoint| {
                    successor.core.registry.get_endpoint(endpoint).is_some()
                }),
            Err(ownership::receipt::Error::Unfresh)
        ));
        let now = pulsebeam_runtime::time::Instant::now();
        let deadline = now + Duration::from_secs(1);
        let refreshed = NonZeroU64::new(2).unwrap();
        let Some(Authority::Provisioned(trust)) = successor.network.receipt_trust.as_mut() else {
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
            .network
            .observations
            .snapshot(session, refreshed, Box::new([]), now, deadline)
            .unwrap();

        let mut modified = *proof;
        modified.handoff.successor.connection = connection_id(9);
        assert!(matches!(
            successor
                .network
                .accept_publisher_handoff(session, modified, |endpoint| {
                    successor.core.registry.get_endpoint(endpoint).is_some()
                }),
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
        let result = successor.network.publisher_handoffs.wait_for_write().await;
        successor.network.publisher_handoffs.complete_write(result);
        let trust = actor.network.receipt_trust.take();
        drop(actor);
        drop(actor_fabric);
        assert_eq!(committed.await.unwrap()["status"], "outcome_unknown");
        let mut restarted_fabric = fixture_fabric(1);
        let mut actor = self::actor(&mut restarted_fabric);
        actor.network.receipt_trust = trust;
        actor
            .network
            .set_publisher_handoff_store(Store::open(directory.path()).unwrap())
            .unwrap();
        assert_eq!(
            status(&mut actor, participant.as_str(), "*", connection, true).await,
            "handoff_pending"
        );
        let remote_session = actor
            .network
            .observations
            .open(remote.node, remote.incarnation, None)
            .unwrap();
        actor
            .network
            .observations
            .snapshot(remote_session, sequence, Box::new([]), now, deadline)
            .unwrap();
        assert_eq!(image(&actor).unwrap().claim, rank);
        assert!(!actor.candidate_is_newer(endpoint, ClaimRank::root(connection_id(9))));
        let retry = actor
            .network
            .publisher_handoffs
            .offer(target_origin, now + Duration::from_millis(250))
            .unwrap();
        assert_eq!(retry, offer);
        let witness_session = open_view(actor.network, witness_issuer, Box::new([]));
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
                .network
                .publisher_handoffs
                .offer(target_origin, now + Duration::from_secs(1))
                .is_none()
        );

        let mut witness = FabricRuntime::new(
            PeerNetwork::new(),
            crate::control::peer_io::PeerIo::new(Vec::new()),
        );
        install_view(&mut witness_trust, local, issuer_checkpoint());
        install_view(&mut witness_trust, remote, remote_checkpoint);
        let mut turn = PeerTurn::Transit(&mut witness);
        let network = turn.parts().0;
        let predecessor_view = open_view(
            network,
            local,
            image(&actor)
                .into_iter()
                .map(|fact| (endpoint, fact))
                .collect(),
        );
        open_view(network, remote, Box::new([]));
        network.receipt_trust = Some(Authority::Provisioned(Box::new(witness_trust)));
        let witness_dir = tempfile::tempdir().unwrap();
        network
            .set_publisher_handoff_store(Store::open(witness_dir.path()).unwrap())
            .unwrap();
        let witness_origin = (witness_issuer.node, witness_issuer.incarnation);
        let witness_offer = actor
            .network
            .publisher_handoffs
            .offer(witness_origin, now)
            .unwrap();
        assert_eq!(
            turn.network().observations.highest(endpoint, now, |_| true),
            Some(rank)
        );
        let frame = Frame::decode(&witness_offer).unwrap();
        assert!(
            turn.receive_publisher_handoff(predecessor_view, frame)
                .is_none()
        );
        let handoffs = &mut turn.parts().0.publisher_handoffs;
        let result = handoffs.wait_for_write().await;
        handoffs.complete_write(result);
        let witness_ack = turn
            .receive_publisher_handoff(predecessor_view, Frame::decode(&witness_offer).unwrap())
            .unwrap();
        actor.receive_publisher_handoff(witness_session, Frame::decode(&witness_ack).unwrap());
        assert_eq!(image(&actor).unwrap().claim, rank);
        let confirmed = actor.network.publisher_handoffs.wait_for_write().await;
        actor.network.publisher_handoffs.complete_write(confirmed);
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
        let network = turn.parts().0;
        let Some(Authority::Provisioned(trust)) = network.receipt_trust.as_mut() else {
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
        network
            .observations
            .snapshot(predecessor_view, withdrawn, Box::new([]), now, deadline)
            .unwrap();
        let Some(Authority::Provisioned(trust)) = network.receipt_trust.as_ref() else {
            panic!("witness authority")
        };
        assert!(network.provisioned_claim_views_ready(trust, now));
        let ungranted = ClaimRank::root(connection_id(9));
        assert!(!network.publisher_handoffs.permits(
            endpoint,
            witness_issuer,
            ungranted.connection()
        ));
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
                .network
                .publisher_handoffs
                .offer(target_origin, now + Duration::from_secs(1))
                .is_none()
        );
        assert!(image(&actor).is_none());
        drop(actor);
        drop(restarted_fabric);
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
        let message = || CreateParticipant {
            state: ParticipantState {
                room_id: Some(room.room),
                participant_id: participant,
                connection_id: proposed,
                old_connection_id: None,
                authorization: Some(authorization_lease(
                    expiry,
                    wall_now,
                    now,
                    room.room.as_str(),
                    room.room,
                    participant,
                )),
                selection: super::super::sdp::Selection::Native,
                profile: SignalingProtocol::State,
                rtp_capabilities: Some(crate::control::rtp::capabilities()),
            },
            offer: offer.clone(),
        };
        let principal = principal_for(participant.as_str(), "*");
        let admit = |successor: &mut ControllerActor| {
            let proof = successor
                .issue_ownership(&principal, Some(room.room), wall_now)
                .unwrap();
            successor.begin_owned_create(
                message(),
                OwnershipAttempt {
                    proof,
                    sequence,
                    binding: RequestBinding::for_native(b"successor offer", "credential").unwrap(),
                    location: axum::http::HeaderValue::from_str(&format!(
                        "https://receiver.test/native/{proposed}"
                    ))
                    .unwrap(),
                    successor_receipt: None,
                },
                wall_now,
            )
        };
        let OwnedPreparation::Start(_, pending) = admit(&mut successor).unwrap() else {
            panic!("fresh target admission");
        };
        assert_eq!(pending.connection_id(), target.connection);
        assert!(
            successor
                .receive_publisher_handoff(session, Frame::Offer(proof))
                .is_some()
        );
        assert!(successor.reserved_handoff_connection(endpoint).is_none());
        assert!(matches!(
            admit(&mut successor),
            Err(OwnedAdmissionError::Request(ControllerError::Superseded))
        ));
        drop(successor);
        drop(successor_fabric);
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

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn provisioned_admission_cannot_preempt_a_live_remote_owner_without_a_route() {
        use ownership::{
            ClaimRank,
            observations::EndpointFact,
            receipt::{Authority, Issuer, epoch::Trust},
        };
        use pulsebeam_core::{auth::ApiSigningKey, identity::NodeId};
        use std::num::NonZeroU64;

        let mut actor_fabric = fixture_fabric(1);
        let actor = actor(&mut actor_fabric);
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
        actor.network.receipt_trust = Some(Authority::Provisioned(Box::new(local_trust)));
        let endpoint = EndpointKey {
            room: ProjectRoomKey::fixture(RoomId::new("authority").unwrap()),
            participant: ParticipantId::new("publisher").unwrap(),
        };
        let owner = ClaimRank::root(connection_id(1));
        let ungranted = ClaimRank::root(connection_id(2));
        let successor = owner.successor(connection_id(3)).unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));

        let session = actor
            .network
            .observations
            .open(remote.node, epoch, None)
            .unwrap();
        let Some(Authority::Provisioned(trust)) = actor.network.receipt_trust.as_mut() else {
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
            .network
            .observations
            .snapshot(session, epoch, Box::new([]), now, deadline)
            .unwrap();
        assert!(actor.candidate_is_newer(endpoint, ungranted));
        actor
            .network
            .observations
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
            .network
            .observations
            .snapshot(session, revision, Box::new([]), now, deadline)
            .unwrap();
        assert!(!actor.candidate_is_newer(endpoint, ungranted));
        let Some(Authority::Provisioned(trust)) = actor.network.receipt_trust.as_mut() else {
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
            .network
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
            .network
            .publisher_handoffs
            .restore(Store::load_fences(directory.path()).unwrap());
        assert!(actor.candidate_is_newer(endpoint, ungranted));
        assert!(!actor.candidate_is_newer(endpoint, successor));
        actor.network.observations.close(session).unwrap();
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

        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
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
            publication: encoder.fixture_publication(TrackKind::Audio, "microphone"),
            track: TrackId::new("microphone").unwrap(),
        };
        let wall_now = UNIX_EPOCH + Duration::from_secs(100);
        actor.set_ownership_mode(OwnershipMode::Standalone);
        let trust = actor.network.receipt_trust.as_deref().unwrap();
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
            publication: alternate_connection.fixture_publication(TrackKind::Audio, "microphone"),
            ..source
        };
        let alternate_grant = owner.issue(trust, alternate, 110, 100).unwrap();
        let primary = Source {
            node: issuer.node,
            generation: issuer.incarnation,
            connection,
            publication: connection.fixture_publication(TrackKind::Audio, "microphone"),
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
        let mut links =
            pulsebeam_link::LinkControl::<()>::new(|| pulsebeam_link::LinkTime::from_nanos(0))
                .unwrap();
        let primary_route = links.reserve_network_id().unwrap();
        let standby_route = links.reserve_network_id().unwrap();
        let alternate_route = links.reserve_network_id().unwrap();
        let authority_session = actor
            .network
            .observations
            .open(issuer.node, issuer.incarnation, Some(primary_route))
            .unwrap();
        let standby_session = actor
            .network
            .observations
            .open(source.node, source.generation, Some(standby_route))
            .unwrap();
        actor
            .network
            .observations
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
            |actor: &mut ControllerActor<'_>, session, endpoint, source: Source, fact| {
                actor
                    .network
                    .observations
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
            .network
            .observations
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
        let accept = |actor: &mut ControllerActor<'_>, session, wire: Box<[u8]>| {
            actor.receive_standby_control(
                session,
                Frame::decode(&wire).unwrap(),
                runtime_now,
                wall_now,
            )
        };
        let mut receive = |actor: &mut ControllerActor<'_>, session, frame: Frame| {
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
            .network
            .observations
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
            .network
            .observations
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
            .network
            .observations
            .open(
                pulsebeam_core::identity::NodeId::new(),
                NonZeroU64::MIN,
                None,
            )
            .unwrap();
        actor
            .network
            .observations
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

        actor.network.observations.close(rival).unwrap();
        actor.reconcile_peer_source_changes(
            std::collections::BTreeSet::from([encoder_endpoint]),
            runtime_now,
        );
        assert_eq!(
            installed(&actor),
            [(source.publication, encoder, replacement_route)]
        );
        actor
            .network
            .observations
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
                .network
                .observations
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

        use pulsebeam_fabric::wan::codec::FabricWanCodec;
        use pulsebeam_link::{LinkTime, wan};

        let now = now.into_std();
        let client_key = wan::LocalIdentity::generate().unwrap();
        let server_key = wan::LocalIdentity::generate().unwrap();
        let build = |role, local: &wan::LocalIdentity, remote: &wan::LocalIdentity, port| {
            wan::Driver::with_control(
                wan::Config {
                    binding: wan::Binding {
                        epoch: NonZeroU64::MIN,
                        generation: NonZeroU64::MIN,
                        peer: ([127, 0, 0, 1], port).into(),
                    },
                    role,
                    local,
                    peer: remote.fingerprint(),
                    bootstrap_mtu: 1200,
                    limits: wan::Limits {
                        active_windows: 1,
                        epoch_windows: 1,
                    },
                },
                FabricWanCodec::default(),
                now,
            )
            .unwrap()
        };
        let (mut client, tx) = build(wan::Role::Client, &client_key, &server_key, 10001);
        let (mut server, mut rx) = build(wan::Role::Server, &server_key, &client_key, 10002);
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
                        .receive(now, target.binding(), &packet, &mut |to, bytes| enqueue(
                            &mut wire, to, bytes
                        ))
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
    fn media_events_require_the_current_endpoint_and_shard() {
        let mut actor_fabric = fixture_fabric(1);
        let mut actor = actor(&mut actor_fabric);
        let room_id = RoomId::new("media-fence").unwrap();
        let participant = crate::entity::fixture_participant_id();
        let stale = connection_id(1);
        let current = connection_id(2);
        for connection_id in [stale, current] {
            let address = actor.core.reserve_transport(
                RoutePartition::new(0),
                pulsebeam_runtime::time::Instant::now(),
            );
            actor
                .core
                .registry
                .commit_candidate(
                    participant,
                    ProjectRoomKey::fixture(room_id),
                    RoutePartition::new(0),
                    address,
                    connection_id,
                    SignalingProtocol::State,
                )
                .unwrap();
        }
        let make_track = |room: RoomId, connection_id: ConnectionId| {
            crate::track::Track::data(
                crate::track::TrackMeta {
                    room: crate::entity::ProjectRoomKey::fixture(room),
                    id: connection_id
                        .fixture_publication(crate::entity::TrackKind::Data, "rt/chat"),
                    origin: participant,
                    connection_id,
                    track_id: Some(crate::entity::TrackId::new("chat").unwrap()),
                },
                crate::track::Topic::for_test("chat"),
                crate::track::DataLane::Latest,
            )
        };
        let stale_track = make_track(room_id, stale);
        let stale_meta = stale_track.meta().clone();
        let endpoint = EndpointKey {
            room: stale_meta.room,
            participant,
        };
        let publication_id = current.fixture_publication(crate::entity::TrackKind::Data, "rt/chat");

        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackPublished(stale_track),
        ));
        assert!(
            actor
                .lifecycle
                .unpublish(
                    endpoint,
                    stale_meta.id,
                    &actor.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                )
                .is_none(),
            "a retired connection cannot add a publication"
        );

        for (shard, room) in [
            (RoutePartition::new(1), room_id),
            (RoutePartition::new(0), RoomId::new("other-room").unwrap()),
        ] {
            let track = make_track(room, current);
            let wrong_endpoint = EndpointKey {
                room: track.meta().room,
                participant,
            };
            actor.handle_shard_event((shard, RoutingFact::TrackPublished(track)));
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
        actor.handle_shard_event((RoutePartition::new(0), RoutingFact::TrackPublished(track)));
        actor.handle_shard_event((
            RoutePartition::new(0),
            RoutingFact::TrackUnpublished(stale_meta),
        ));
        actor.handle_shard_event((
            RoutePartition::new(1),
            RoutingFact::TrackUnpublished(live_meta),
        ));
        assert!(
            actor
                .lifecycle
                .unpublish(
                    endpoint,
                    publication_id,
                    &actor.core.registry,
                    pulsebeam_runtime::time::Instant::now(),
                )
                .is_some(),
            "the replacement's publication must survive stale teardown"
        );
    }
}
