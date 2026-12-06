use std::num::NonZeroU64;
use std::time::{Duration, SystemTime};

use pulsebeam_agent_quic::{data_bindings::FabricOffer, records::Denial};
use pulsebeam_core::identity::{ConnectionId, ParticipantId};
use pulsebeam_proto::native_quic;
use pulsebeam_runtime::{sync::oneshot, time::Instant};
use rand::Rng;
use sha3::{Digest, Sha3_256};

use super::{
    AdmissionProjection, AttemptKey, AuthorizationLease, ControllerActor, ControllerError,
    MaterializationReply, OwnedAdmissionError, OwnedPreparation, OwnedReply, ParticipantState,
    PendingMaterialization, RequiredAction, SignalingProtocol, ownership,
};
use crate::{
    control::{
        api::creation,
        native::{handler::StateProtocolHandler, handoff},
        sdp::Selection,
    },
    entity::ConnectionScope,
    id::ShardId,
    shard::worker::ShardCommand,
};

pub(crate) type Reply = oneshot::Sender<Result<creation::Delivery, Denial>>;

pub(crate) struct Command {
    pub shard: ShardId,
    pub association: NonZeroU64,
    pub bootstrap: pulsebeam_agent_quic::transport::server::Bootstrap,
    pub reply: Reply,
}

pub(super) fn denial(error: &OwnedAdmissionError) -> Denial {
    match error {
        OwnedAdmissionError::Request(
            ControllerError::AuthorizationRejected | ControllerError::AuthorizationExpired,
        ) => Denial::Denied,
        OwnedAdmissionError::Authority(ownership::Error::Capacity)
        | OwnedAdmissionError::Request(ControllerError::ServiceUnavailable)
        | OwnedAdmissionError::Image(_) => Denial::Capacity,
        _ => Denial::AttemptUnavailable,
    }
}

/// An authenticated admission candidate, not authorization to attach to any
/// transport. Only the controller's ownership transaction may commit it.
/// Never derive Debug: the successor proof is a credential.
const VALID_FOR_MS: u32 = 10_000;

struct Target {
    scope: ConnectionScope,
    participant: ParticipantId,
    shard: ShardId,
}

pub(super) struct Redeem {
    target: Target,
    pub(super) connection: ConnectionId,
    pub(super) partition: Option<usize>,
    pub(super) lease: AuthorizationLease,
    pub(super) proof: ownership::Proof,
    pub(super) sequence: NonZeroU64,
    pub(super) binding: ownership::RequestBinding,
    pub(super) successor_receipt: Option<Vec<u8>>,
    fabric: FabricOffer,
    bootstrap_deadline: Instant,
}

pub(crate) struct Create {
    pub authorization: pulsebeam_core::auth::VerifiedAuthorization,
    pub key: uuid::Uuid,
    pub binding: ownership::RequestBinding,
    pub base_path: String,
    pub request: native_quic::Create,
    pub reply: OwnedReply,
}

impl ControllerActor {
    pub(super) fn submit_quic_bootstrap(&mut self, command: Create, wall_now: SystemTime) {
        let Create {
            authorization,
            key,
            binding,
            base_path,
            request,
            reply,
        } = command;
        if reply.is_closed() {
            return;
        }
        let result =
            self.create_quic_bootstrap(authorization, key, binding, &base_path, request, wall_now);
        let _ = reply.send(result.map_err(Into::into));
    }

    fn create_quic_bootstrap(
        &mut self,
        authorization: pulsebeam_core::auth::VerifiedAuthorization,
        key: uuid::Uuid,
        binding: ownership::RequestBinding,
        base_path: &str,
        request: native_quic::Create,
        wall_now: SystemTime,
    ) -> Result<creation::Delivery, OwnedAdmissionError> {
        let Some((host, port)) = self.quic_authority.clone() else {
            return Err(ControllerError::ServiceUnavailable.into());
        };
        let pin = self
            .quic_leaf_pin
            .ok_or(ControllerError::ServiceUnavailable)?;
        if !self
            .receipt_trust
            .as_ref()
            .is_some_and(ownership::receipt::Authority::ready)
        {
            return Err(ControllerError::ServiceUnavailable.into());
        }
        let permit = self
            .delivery_budget
            .reserve()
            .ok_or(ControllerError::ServiceUnavailable)?;
        let now = Instant::now();
        let scope = ConnectionScope {
            project: authorization.project_id,
            room: authorization.room_id,
        };
        let participant = authorization.participant_id;
        let principal = ownership::PrincipalKey::from_verified(&authorization);
        let lease = AuthorizationLease::from_verified(authorization, wall_now, now)
            .map_err(|_| ControllerError::AuthorizationExpired)?;
        lease
            .native_expiry()
            .map_err(|_| ControllerError::AuthorizationRejected)?;
        let ticket = self
            .ownership
            .http_attempt(principal, key, binding, now)
            .map_err(|e| match e {
                ownership::Error::ChangedAttempt => OwnedAdmissionError::ChangedHttp,
                other => other.into(),
            })?;
        if let Some(bytes) = self.ownership.bootstrap_response(&ticket, now)? {
            return Ok(creation::Delivery::new(bytes, permit));
        }
        let fabric = FabricOffer::CURRENT
            .with_data_record_dd()
            .select(FabricOffer::decode(request.fabric))
            .map_err(|_| ControllerError::SourceIncompatible)?;
        let endpoint = scope.endpoint(participant);
        let connection = endpoint
            .and_then(|endpoint| self.reserved_handoff_connection(endpoint))
            .unwrap_or_default();
        let claim = self.admission_claim(
            endpoint,
            connection,
            request.successor_receipt.as_deref(),
            true,
            wall_now,
        )?;
        if endpoint.is_some_and(|endpoint| !self.candidate_is_newer(endpoint, claim)) {
            return Err(ControllerError::Superseded.into());
        }
        let (_, shard) = self.select_placement(scope, participant)?;
        let route =
            u16::try_from(shard.index()).map_err(|_| ControllerError::ServiceUnavailable)?;
        let initial = pulsebeam_agent_quic::transport::routing::mint(route)
            .map_err(|_| ControllerError::ServiceUnavailable)?;
        let mut attach_ticket = [0; native_quic::ATTACH_BYTES];
        self.ownership_entropy.fill_bytes(&mut attach_ticket);
        let remaining = lease
            .deadline()
            .saturating_duration_since(now)
            .min(Duration::from_millis(u64::from(VALID_FOR_MS)));
        let valid_for_ms = u32::try_from(remaining.as_millis())
            .map_err(|_| ControllerError::ServiceUnavailable)?;
        if valid_for_ms == 0 {
            return Err(ControllerError::AuthorizationExpired.into());
        }
        let deadline = now
            .checked_add(remaining)
            .ok_or(ControllerError::ServiceUnavailable)?;
        let location =
            axum::http::HeaderValue::from_str(&format!("{base_path}/native/{connection}"))
                .map_err(|_| ControllerError::ServiceUnavailable)?;
        let bootstrap = native_quic::Bootstrap {
            profile: native_quic::PROFILE.to_owned(),
            host,
            port,
            valid_for_ms,
            initial_dcid: initial,
            leaf_sha256: pin,
            attach_ticket,
            fabric: fabric.encode(),
        };
        let image = creation::CreationResponse::quic(&location, &bootstrap)
            .validate()
            .map_err(OwnedAdmissionError::Image)?
            .encode();
        let bytes = self.ownership.store_bootstrap(
            &ticket,
            ownership::QuicBootstrapFacts {
                initial,
                connection,
                deadline,
                lease,
                fabric,
                successor: request.successor_receipt,
                secret_hash: Sha3_256::digest(attach_ticket).into(),
            },
            image,
        )?;
        Ok(creation::Delivery::new(bytes, permit))
    }
    pub(super) fn submit_quic_redeem(&mut self, command: Command, wall_now: SystemTime) {
        let Command {
            shard,
            association,
            bootstrap,
            reply,
        } = command;
        if reply.is_closed() {
            return;
        }
        let Some(permit) = self.delivery_budget.reserve() else {
            let _ = reply.send(Err(Denial::Capacity));
            return;
        };
        let now = Instant::now();
        let result = self
            .preflight_quic_bootstrap(shard, bootstrap.initial, &bootstrap.ticket, now)
            .and_then(|redeem| self.begin_quic_redeem(association, redeem, wall_now, now));
        match result {
            Ok(OwnedPreparation::Start(_, pending)) => {
                self.start_materialization(RequiredAction::Materialize {
                    pending: *pending,
                    reply: MaterializationReply::Quic(reply, permit),
                });
            }
            // A new QUIC association cannot attach to pending or accepted work.
            Ok(_) => {
                let _ = reply.send(Err(Denial::AttemptUnavailable));
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    fn begin_quic_redeem(
        &mut self,
        association: NonZeroU64,
        redeem: Redeem,
        wall_now: SystemTime,
        now: Instant,
    ) -> Result<OwnedPreparation, Denial> {
        let Redeem {
            target,
            connection,
            partition,
            lease,
            proof,
            sequence,
            binding,
            successor_receipt,
            fabric,
            bootstrap_deadline,
        } = redeem;
        let shard = target.shard;
        let directional_video_dd = FabricOffer::CURRENT.supports_directional_video_dd(fabric);
        let state = ParticipantState {
            selection: Selection::Native,
            room_id: target.scope.room,
            participant_id: target.participant,
            connection_id: connection,
            old_connection_id: None,
            authorization: Some(lease),
            profile: SignalingProtocol::State,
            rtp_capabilities: Some(crate::control::rtp::quic_capabilities(directional_video_dd)),
        };
        let prepared = self
            .prepare_owned_attempt(
                state,
                AttemptKey {
                    proof,
                    sequence,
                    binding,
                    successor_receipt,
                },
                wall_now,
                |actor, mut state| {
                    let authorization = state
                        .authorization
                        .take()
                        .ok_or(ControllerError::AuthorizationRejected)?;
                    let (control, handoff) =
                        handoff::pair(connection, actor.native_ready_tx.clone());
                    let mut native = StateProtocolHandler::with_binding_profile(
                        target.participant,
                        target.scope.room,
                        state.rtp_capabilities.take(),
                        control,
                        pulsebeam_proto::state::validation::BindingProfile::Quic,
                    )
                    .map_err(|_| ControllerError::ServiceUnavailable)?;
                    let expiry = authorization
                        .native_expiry()
                        .map_err(|_| ControllerError::AuthorizationRejected)?;
                    native
                        .model
                        .authorization(
                            expiry,
                            authorization.revision(),
                            authorization.permissions().clone(),
                        )
                        .map_err(|_| ControllerError::AuthorizationRejected)?;
                    if let (Some(room), Some(slot)) = (target.scope.joined_room(), partition) {
                        if actor.core.registry.partition_reserved(
                            room,
                            target.participant,
                            connection,
                            shard,
                            slot,
                        ) {
                            return Err(ControllerError::Superseded);
                        }
                        actor.core.registry.reserve_partition(
                            room,
                            target.participant,
                            connection,
                            shard,
                            slot,
                        );
                    }
                    let transport = actor.core.reserve_transport(shard, now);
                    let (ack_tx, ack_rx) = oneshot::channel();
                    Ok(PendingMaterialization {
                        native: Some(native),
                        shard,
                        partition_index: partition,
                        command: Some(ShardCommand::MaterializeQuic {
                            association,
                            connection,
                            participant: target.participant,
                            transport,
                            handoff: Box::new(handoff),
                            grant: crate::shard::participants::QuicGrant {
                                revision: authorization.revision(),
                                expiry: authorization.expiry(),
                            },
                            scope: target.scope,
                            fabric,
                            ack: ack_tx,
                        }),
                        ack: Some(ack_rx),
                        participant: target.participant,
                        claim: ownership::ClaimRank::root(connection),
                        authorization: Some(authorization),
                        profile: state.profile,
                        transport,
                        scope: target.scope,
                        answer: String::new(),
                        whep_bindings: Default::default(),
                        owned: None,
                        bootstrap_deadline: Some(bootstrap_deadline),
                    })
                },
                &AdmissionProjection::Quic(fabric),
            )
            .map_err(|error| denial(&error))?;
        if let OwnedPreparation::Start(ticket, _) = &prepared {
            self.ownership.claim_bootstrap(ticket);
        }
        Ok(prepared)
    }

    pub(super) fn preflight_quic_bootstrap(
        &self,
        shard: ShardId,
        initial: ownership::InitialCid,
        secret: &[u8; native_quic::ATTACH_BYTES],
        now: Instant,
    ) -> Result<Redeem, Denial> {
        let (ticket, binding, facts) = self
            .ownership
            .authenticate_bootstrap(initial, Sha3_256::digest(secret).into(), now)
            .map_err(|_| Denial::AttemptUnavailable)?;
        let scope = ConnectionScope {
            project: facts.lease.authority.project_id,
            room: facts.lease.authority.room_id,
        };
        let participant = facts.lease.authority.participant_id;
        let (partition, selected) = self
            .select_placement(scope, participant)
            .map_err(|_| Denial::Capacity)?;
        // A hint never reserves a participant worker. If its logical shard no longer
        // owns this partition, the client must create a new HTTPS attempt.
        if selected != shard && scope.room.is_some() {
            return Err(Denial::Placement);
        }
        Ok(Redeem {
            target: Target {
                scope,
                participant,
                shard,
            },
            connection: facts.connection,
            partition,
            lease: facts.lease,
            proof: ticket.proof,
            sequence: ticket.sequence,
            binding,
            successor_receipt: facts.successor,
            fabric: facts.fabric,
            bootstrap_deadline: facts.deadline,
        })
    }
}
