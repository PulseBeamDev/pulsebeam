use core::num::NonZeroU64;

use super::*;
use crate::{NativeEffect, NativeEvent, resource_control::SuccessorProof};
use pulsebeam_proto::{native::Create, state::control_result::Outcome};

pub(super) fn parse_bootstrap(
    response: &HttpResponse,
    generation: Generation,
) -> Result<(SessionIdentity, Effect), String> {
    if credentials::authorization_etag(response) != Some(1) {
        return Err("invalid initial Native authorization revision".into());
    }
    if response.body.len() > crate::MAX_NATIVE_ANSWER_BYTES {
        return Err("oversized Native bootstrap".into());
    }
    let bootstrap: pulsebeam_proto::native::Bootstrap =
        serde_json::from_slice(&response.body).map_err(|_| "invalid Native bootstrap")?;
    bootstrap
        .validate()
        .map_err(|_| "invalid Native association")?;
    let connection = crate::ConnectionId::from_native_response(bootstrap.connection_id.clone())
        .ok_or("invalid Native connection")?;
    Ok((
        SessionIdentity {
            connection_id: connection.clone(),
            room_id: Some(bootstrap.room_id.clone()),
            participant_id: bootstrap.participant_id.clone(),
        },
        Effect::Native(NativeEffect::ApplyBootstrap {
            generation,
            connection,
            bootstrap: Box::new(bootstrap),
        }),
    ))
}

pub(super) struct Installed {
    pub(super) scope: SessionScope,
    pub(super) catalog_disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    pub(super) grant: Option<NonZeroU64>,
    pub(super) data_publications: BTreeMap<TrackOwner, DataPublication>,
}

pub(super) struct DataPublication {
    pub(super) resource: u64,
    pub(super) revision: u64,
    pub(super) version: Option<u64>,
    pub(super) outcome: Outcome,
}

impl Agent {
    /// Drive a Native association with the same HTTPS and generation policy as WebRTC.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_native(config: AgentConfig) -> Result<Self, AgentError> {
        if !config.endpoint.starts_with("https://") {
            return Err(ValidationError::Endpoint.into());
        }
        let mut agent = Self::new(config)?;
        agent.transport = Transport::Native;
        Ok(agent)
    }

    pub(super) fn handle_native(&mut self, event: NativeEvent) -> Result<(), AgentError> {
        match event {
            NativeEvent::Prepared {
                generation,
                association,
                capabilities,
                unix_now,
            } => {
                let Some(attempt) = self.attempt.as_ref().filter(|attempt| {
                    attempt.generation == generation
                        && attempt.stage == AttemptStage::Offering
                        && attempt.join_revision == self.snapshot.join_revision
                }) else {
                    return Ok(());
                };
                let Some(room) = attempt.room.clone() else {
                    return Ok(());
                };
                let successor_receipt = if attempt.mode == AttemptMode::Fresh {
                    None
                } else {
                    let Some(receipt) = self
                        .successor()
                        .filter(|receipt| unix_now < receipt.expires_at_unix_seconds)
                    else {
                        self.fail_attempt(Failure {
                            class: FailureClass::ResourceExpired,
                            message: "missing or expired Native ownership proof".into(),
                        });
                        return Ok(());
                    };
                    Some(receipt.proof.clone())
                };
                let create = Create {
                    room,
                    association,
                    capabilities: *capabilities,
                    successor_receipt,
                };
                let Some(body) = create
                    .validate()
                    .ok()
                    .and_then(|()| serde_json::to_vec(&create).ok())
                else {
                    self.fail_attempt(Failure {
                        class: FailureClass::InvalidConfiguration,
                        message: "invalid Native association offer".into(),
                    });
                    return Ok(());
                };
                self.submit_create(HttpRequest {
                    method: HttpMethod::Post,
                    uri: format!("{}/api/v1/native/rtp", self.config.endpoint),
                    headers: admission_headers(&self.config.token),
                    body,
                });
            }
            NativeEvent::Ready {
                generation,
                connection,
            } => {
                if self.attempt.as_ref().is_some_and(|attempt| {
                    attempt.generation == generation
                        && attempt.stage == AttemptStage::ApplyingAnswer
                        && attempt.join_revision == self.snapshot.join_revision
                        && attempt
                            .candidate
                            .as_ref()
                            .is_some_and(|candidate| candidate.scope.connection_id == connection)
                }) && let Some(attempt) = self.attempt.take()
                    && let Some(candidate) = attempt.candidate
                {
                    let catalog_disclosure = candidate.catalog_disclosure;
                    let mut scope = candidate.scope;
                    scope.authorization_revision = 1;
                    let installed = Installed {
                        scope,
                        catalog_disclosure,
                        grant: None,
                        data_publications: BTreeMap::new(),
                    };
                    self.activate_session(
                        Session::Native(Box::new(installed)),
                        attempt.join_revision,
                    );
                    self.native_authorization(generation, Some(NonZeroU64::MIN));
                    self.request_reconciliation();
                }
            }
            NativeEvent::Successor {
                generation,
                connection,
                grant_revision,
                proof,
            } => {
                if let Some(Session::Native(native)) = self.active.as_mut()
                    && native.scope.generation == generation
                    && native.scope.connection_id == connection
                    && !native.scope.signaling_terminal
                    && native.grant == Some(grant_revision)
                {
                    native.scope.successor = proof.map(SuccessorProof::into_receipt);
                }
            }
            NativeEvent::Lost { generation, class } => {
                if self
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.generation == generation)
                {
                    self.fail_attempt(Failure {
                        class,
                        message: "Native candidate transport lost".into(),
                    });
                } else {
                    self.retry_lost_transport(
                        generation,
                        Failure {
                            class,
                            message: "Native transport lost".into(),
                        },
                    );
                }
            }
            NativeEvent::Closed { generation } => self.transport_closed(generation),
        }
        Ok(())
    }

    pub(super) fn native_authorization(
        &mut self,
        generation: Generation,
        revision: Option<NonZeroU64>,
    ) {
        let disclosure = if let Some(Session::Native(native)) = self.active.as_mut()
            && native.scope.generation == generation
        {
            if native.grant != revision {
                native.grant = revision;
                native.scope.successor = None;
            }
            revision.and_then(|_| native.catalog_disclosure.clone())
        } else {
            None
        };
        self.effects
            .push_back(Effect::Native(NativeEffect::Authorization {
                generation,
                revision,
                disclosure,
            }));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
