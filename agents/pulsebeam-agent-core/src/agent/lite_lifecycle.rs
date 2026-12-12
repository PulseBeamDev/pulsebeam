use core::num::NonZeroU64;

use super::*;
use crate::{LiteEffect, LiteEvent, resource_control::SuccessorProof};
use pulsebeam_proto::{native_lite::Create, state::control_result::Outcome};

pub(super) fn parse_bootstrap(
    response: &HttpResponse,
    generation: Generation,
) -> Result<(SessionIdentity, Effect), String> {
    if credentials::authorization_etag(response) != Some(1) {
        return Err("invalid initial Lite authorization revision".into());
    }
    if response.body.len() > crate::MAX_LITE_ANSWER_BYTES {
        return Err("oversized Lite bootstrap".into());
    }
    let bootstrap: pulsebeam_proto::native_lite::Bootstrap =
        serde_json::from_slice(&response.body).map_err(|_| "invalid Lite bootstrap")?;
    bootstrap
        .validate()
        .map_err(|_| "invalid Lite association")?;
    let connection = crate::ConnectionId::from_native_response(bootstrap.connection_id.clone())
        .ok_or("invalid Lite connection")?;
    Ok((
        SessionIdentity {
            connection_id: connection.clone(),
            room_id: Some(bootstrap.room_id.clone()),
            participant_id: bootstrap.participant_id.clone(),
        },
        Effect::Lite(LiteEffect::ApplyBootstrap {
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
    /// Drive a Lite association with the same HTTPS and generation policy as WebRTC.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_lite(config: AgentConfig) -> Result<Self, AgentError> {
        if !config.endpoint.starts_with("https://") {
            return Err(ValidationError::Endpoint.into());
        }
        let mut agent = Self::new(config)?;
        agent.transport = Transport::Lite;
        Ok(agent)
    }

    pub(super) fn handle_lite(&mut self, event: LiteEvent) -> Result<(), AgentError> {
        match event {
            LiteEvent::Prepared {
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
                            message: "missing or expired Lite ownership proof".into(),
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
                        message: "invalid Lite association offer".into(),
                    });
                    return Ok(());
                };
                self.submit_create(HttpRequest {
                    method: HttpMethod::Post,
                    uri: format!("{}/api/v1/native/lite", self.config.endpoint),
                    headers: admission_headers(&self.config.token),
                    body,
                });
            }
            LiteEvent::Ready {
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
                        Session::Lite(Box::new(installed)),
                        attempt.join_revision,
                    );
                    self.lite_authorization(generation, Some(NonZeroU64::MIN));
                    self.request_reconciliation();
                }
            }
            LiteEvent::Successor {
                generation,
                connection,
                grant_revision,
                proof,
            } => {
                if let Some(Session::Lite(lite)) = self.active.as_mut()
                    && lite.scope.generation == generation
                    && lite.scope.connection_id == connection
                    && !lite.scope.signaling_terminal
                    && lite.grant == Some(grant_revision)
                {
                    lite.scope.successor = proof.map(SuccessorProof::into_receipt);
                }
            }
            LiteEvent::Lost { generation, class } => {
                if self
                    .attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.generation == generation)
                {
                    self.fail_attempt(Failure {
                        class,
                        message: "Lite candidate transport lost".into(),
                    });
                } else {
                    self.retry_lost_transport(
                        generation,
                        Failure {
                            class,
                            message: "Lite transport lost".into(),
                        },
                    );
                }
            }
            LiteEvent::Closed { generation } => self.transport_closed(generation),
        }
        Ok(())
    }

    pub(super) fn lite_authorization(
        &mut self,
        generation: Generation,
        revision: Option<NonZeroU64>,
    ) {
        let disclosure = if let Some(Session::Lite(lite)) = self.active.as_mut()
            && lite.scope.generation == generation
        {
            if lite.grant != revision {
                lite.grant = revision;
                lite.scope.successor = None;
            }
            revision.and_then(|_| lite.catalog_disclosure.clone())
        } else {
            None
        };
        self.effects
            .push_back(Effect::Lite(LiteEffect::Authorization {
                generation,
                revision,
                disclosure,
            }));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
