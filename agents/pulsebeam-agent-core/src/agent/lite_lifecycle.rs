use core::num::NonZeroU64;

use super::*;
use crate::{LiteEffect, LiteEvent, lite_control::SuccessorProof, lite_http};
use pulsebeam_proto::{native_lite::Create, state::control_result::Outcome};

pub(super) struct Installed {
    pub(super) scope: SessionScope,
    pub(super) http: lite_http::Session,
    pub(super) catalog_disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    grant: Option<NonZeroU64>,
    successor: Option<SuccessorProof>,
    pub(super) data_publications: BTreeMap<TrackOwner, DataPublication>,
}

pub(super) struct DataPublication {
    pub(super) resource: u64,
    pub(super) revision: u64,
    pub(super) version: Option<u64>,
    pub(super) outcome: Outcome,
}

impl Installed {
    pub(super) fn delete(&self) -> HttpRequest {
        // All installed credentials have already passed bearer validation.
        delete_request(self.http.location().into(), &self.scope.credential.token)
    }
}

impl Agent {
    /// Construct the existing agent for the Native Lite actor. The current
    /// Native entrypoint still constructs its legacy SDP agent.
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    pub fn new_lite(config: AgentConfig) -> Result<Self, AgentError> {
        let mut agent = Self::new(config)?;
        agent.transport = Transport::Lite;
        Ok(agent)
    }

    pub(super) fn clear_lite_successor(&mut self) {
        if let Some(Session::Lite(lite)) = self.active.as_mut() {
            lite.successor = None;
        }
    }

    pub(super) fn has_successor(&self) -> bool {
        if self.transport == Transport::Lite {
            matches!(&self.active, Some(Session::Lite(lite)) if lite.successor.is_some())
        } else {
            self.joined_successor.is_some()
        }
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
                let Ok(association) = association.try_into() else {
                    self.fail_attempt(Failure::protocol("invalid Lite client association"));
                    return Ok(());
                };
                let create = Create {
                    room,
                    association,
                    capabilities: *capabilities,
                    successor_receipt: None,
                };
                let key = admission::idempotency_header(self.request_namespace, generation).value;
                let request = if attempt.mode == AttemptMode::Fresh {
                    lite_http::CreateAttempt::new(
                        &self.config.endpoint,
                        &self.config.token,
                        None,
                        &key,
                        create,
                    )
                } else if let Some(Session::Lite(predecessor)) = self.active.as_ref()
                    && let Some(proof) = predecessor.successor.clone()
                {
                    predecessor.http.successor(
                        lite_http::AuthenticatedOwnership {
                            connection: &predecessor.scope.connection_id,
                            proof,
                        },
                        unix_now,
                        &self.config.token,
                        &key,
                        create,
                    )
                } else {
                    Err(lite_http::Error::Predecessor)
                };
                match request {
                    Ok(request) => self.submit_create(admission::Request::Lite(Box::new(request))),
                    Err(error) => self.fail_attempt(Failure {
                        class: if error == lite_http::Error::Predecessor {
                            FailureClass::ResourceExpired
                        } else {
                            FailureClass::InvalidConfiguration
                        },
                        message: error.to_string(),
                    }),
                }
            }
            LiteEvent::Ready {
                generation,
                connection,
            } => {
                if !self.attempt.as_ref().is_some_and(|attempt| {
                    attempt.generation == generation
                        && attempt.stage == AttemptStage::ApplyingAnswer
                        && attempt.join_revision == self.snapshot.join_revision
                        && attempt
                            .lite
                            .as_ref()
                            .is_some_and(|lite| lite.scope.connection_id == connection)
                }) {
                    return Ok(());
                }
                if let Some(mut attempt) = self.attempt.take()
                    && let Some(lite) = attempt.lite.take()
                {
                    let revision = NonZeroU64::new(lite.scope.authorization_revision);
                    self.activate_session(Session::Lite(lite), attempt.join_revision);
                    self.lite_authorization(generation, revision);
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
                    lite.successor = proof;
                }
            }
            LiteEvent::Lost { generation, class } => {
                if let Some(attempt) = self
                    .attempt
                    .as_ref()
                    .filter(|attempt| attempt.generation == generation)
                {
                    // After a successor 201 the previous owner may already have
                    // been drained. Never spend its proof again to repair UDP.
                    let class = if attempt.mode == AttemptMode::Replace && attempt.lite.is_some() {
                        FailureClass::ResourceExpired
                    } else {
                        class
                    };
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

    pub(super) fn lite_bootstrap_response(
        &mut self,
        response: &HttpResponse,
        credential: Credential,
    ) -> Result<(), AgentError> {
        let Some(attempt) = self.attempt.as_ref() else {
            return Ok(());
        };
        let Some(request) = attempt.request.as_ref() else {
            return Ok(());
        };
        let admission::Request::Lite(post) = &request.request else {
            return Ok(());
        };
        let revision = credentials::authorization_etag(response).filter(|revision| *revision == 1);
        let created = post.accept(response);
        let (created, revision) = match (created, revision) {
            (Ok(created), Some(revision)) => (created, revision),
            (created, _) => {
                let message = match created {
                    Err(error) => error.to_string(),
                    Ok(_) => "invalid initial Lite authorization revision".into(),
                };
                if let Ok(location) = post.accept_location(response) {
                    self.emit_untracked_delete(location, credential.token.clone());
                }
                self.fail_uncertain_admission(credential.revision, Failure::protocol(message));
                return Ok(());
            }
        };
        let generation = attempt.generation;
        let connection_id = created.session.connection_id().clone();
        let mut scope = SessionScope::new(
            generation,
            credential,
            SessionIdentity {
                connection_id: connection_id.clone(),
                participant_id: created.bootstrap.participant_id.clone(),
                room_id: Some(created.bootstrap.room_id.clone()),
            },
        );
        scope.authorization_revision = revision;
        scope.create_receipts = Some(request.accepted_receipts());
        self.clear_lite_successor();
        self.accept_create();
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.lite = Some(Box::new(Installed {
                scope,
                http: created.session,
                catalog_disclosure: parse_catalog_disclosure(
                    response,
                    &created.bootstrap.participant_id,
                ),
                grant: None,
                successor: None,
                data_publications: BTreeMap::new(),
            }));
        }
        self.effects
            .push_back(Effect::Lite(LiteEffect::ApplyBootstrap {
                generation,
                bootstrap: Box::new(crate::LiteBootstrap::from_created(
                    created.bootstrap,
                    connection_id,
                )),
            }));
        self.update_attempt_state();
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
                lite.successor = None;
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
