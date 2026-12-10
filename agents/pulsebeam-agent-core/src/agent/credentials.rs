use super::*;
use crate::{CredentialOutcome, CredentialStatus};
use core::num::NonZeroU64;

pub(super) struct Renewal {
    pub credential: Credential,
    pub operation: Option<OperationId>,
    pub expected_revision: u64,
    pub accepted: bool,
    pub catalog_disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    pub retry: Option<TimerId>,
    pub attempts: u8,
    pub uncertain: bool,
    pub issued: bool,
}

enum RenewalTarget<'a> {
    Legacy(&'a str),
    Lite(&'a crate::lite_http::Session),
}

impl RenewalTarget<'_> {
    fn request(&self, pending: &Renewal) -> Option<HttpRequest> {
        let prior = pending.expected_revision.saturating_sub(1);
        let token = &pending.credential.token;
        match self {
            Self::Lite(http) => http.patch(token, NonZeroU64::new(prior)?).ok(),
            Self::Legacy(uri) => Some(HttpRequest {
                method: HttpMethod::Patch,
                uri: (*uri).into(),
                headers: vec![
                    HttpHeader {
                        name: "Authorization".into(),
                        value: format!("Bearer {token}"),
                    },
                    HttpHeader {
                        name: "If-Match".into(),
                        value: format!("\"auth-{prior}\""),
                    },
                ],
                body: Vec::new(),
            }),
        }
    }
}

pub(super) fn authorization_etag(response: &HttpResponse) -> Option<u64> {
    let mut headers = response
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("etag"));
    let value = &headers.next()?.value;
    if headers.next().is_some() {
        return None;
    }
    let value = value.strip_prefix("\"auth-")?.strip_suffix('"')?;
    let revision = value.parse::<u64>().ok()?;
    (value == revision.to_string()).then_some(revision)
}

pub(super) struct AdmissionDenial {
    revision: u64,
    join_revision: u64,
    mode: AttemptMode,
}

impl Agent {
    pub(super) fn reject_admission_credential(
        &mut self,
        revision: u64,
        mode: AttemptMode,
        failure: Failure,
    ) {
        self.admission_denial = Some(AdmissionDenial {
            revision,
            join_revision: self.snapshot.join_revision,
            mode,
        });
        self.credential_outcome(revision, CredentialStatus::Rejected, Some(failure.clone()));
        self.fail_attempt(failure);
    }

    pub(super) fn fail_uncertain_admission(&mut self, revision: u64, failure: Failure) {
        self.admission_denial = None;
        self.credential_outcome(revision, CredentialStatus::Uncertain, Some(failure.clone()));
        self.fail_attempt(failure);
    }

    pub(super) fn retry_denied_admission(&mut self) -> bool {
        if !self.desired.connected
            || self.attempt.is_some()
            || self.closing.is_some()
            || self
                .snapshot
                .terminal_failure
                .as_ref()
                .is_some_and(|failure| failure.class != FailureClass::Authorization)
        {
            return false;
        }
        let Some(denial) = self.admission_denial.as_ref().filter(|denial| {
            denial.revision < self.config_credential_revision
                && denial.join_revision == self.snapshot.join_revision
        }) else {
            return false;
        };
        let mode = denial.mode;
        self.admission_denial = None;
        self.snapshot.terminal_failure = None;
        self.retry_attempts = 0;
        self.start_attempt(mode);
        true
    }

    pub(super) fn renew_authorization(&mut self, token: String) -> Result<(), AgentError> {
        if self.participant_superseded() {
            return Err(AgentError::Replaced);
        }
        crate::model::validate_authorization_token(&token)
            .map_err(|_| AgentError::InvalidAuthorizationToken)?;
        let pending = self
            .active
            .as_ref()
            .and_then(|active| active.pending_renewal.as_ref());
        let retry_settled = pending.is_none()
            && self
                .snapshot
                .credential_outcome
                .as_ref()
                .is_some_and(|outcome| {
                    outcome.revision == self.config_credential_revision
                        && outcome.status != CredentialStatus::Accepted
                });
        if self.config.token != token || retry_settled {
            self.config_credential_revision = self.advance_credential_revision()?;
            self.config.token = token;
        }
        if let Some(pending) = self
            .active
            .as_mut()
            .and_then(|active| active.pending_renewal.as_mut())
            && pending.operation.is_none()
            && !pending.accepted
            && pending.attempts >= self.config.retry.maximum_attempts
        {
            pending.attempts = 0;
        }
        self.retry_denied_admission();
        self.request_reconciliation();
        Ok(())
    }

    pub(super) fn credential_outcome(
        &mut self,
        revision: u64,
        status: CredentialStatus,
        error: Option<Failure>,
    ) {
        if self
            .snapshot
            .credential_outcome
            .as_ref()
            .is_some_and(|current| current.revision > revision)
        {
            return;
        }
        let outcome = CredentialOutcome {
            revision,
            join_revision: self.snapshot.join_revision,
            status,
            error,
        };
        if self.snapshot.credential_outcome.as_ref() != Some(&outcome) {
            self.snapshot.credential_outcome = Some(outcome);
            self.bump_snapshot();
            self.notifications.push_back(Notification::SnapshotChanged);
        }
    }

    pub(super) fn credential_accepted(&mut self, revision: u64) {
        self.credential_outcome(revision, CredentialStatus::Accepted, None);
    }

    pub(super) fn reconcile_credentials(&mut self) {
        if !self.desired.connected {
            return;
        }
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| !active.signaling_terminal)
        else {
            return;
        };
        if active.pending_renewal.is_none() {
            if active.credential.revision == self.config_credential_revision
                || self
                    .snapshot
                    .credential_outcome
                    .as_ref()
                    .is_some_and(|outcome| outcome.revision == self.config_credential_revision)
            {
                return;
            }
            let observed = match active {
                Session::Lite(lite) => lite.scope.authorization_revision,
                Session::Legacy(legacy) => {
                    let Some(grant) = legacy
                        .state
                        .session()
                        .and_then(|session| session.authorization.as_ref())
                    else {
                        return;
                    };
                    grant.revision.max(legacy.authorization_revision)
                }
            };
            let Some(expected_revision) = observed.checked_add(1) else {
                self.credential_outcome(
                    self.config_credential_revision,
                    CredentialStatus::Uncertain,
                    Some(Failure {
                        class: FailureClass::RetryExhausted,
                        message: "authorization revision space is exhausted".into(),
                    }),
                );
                return;
            };
            active.pending_renewal = Some(Renewal {
                credential: Credential {
                    token: self.config.token.clone(),
                    revision: self.config_credential_revision,
                },
                operation: None,
                expected_revision,
                accepted: false,
                catalog_disclosure: None,
                retry: None,
                attempts: 0,
                uncertain: false,
                issued: false,
            });
        }
        let generation = active.generation;
        let (scope, target) = match active {
            Session::Legacy(legacy) => (
                &mut legacy.scope,
                RenewalTarget::Legacy(&legacy.resource_uri),
            ),
            Session::Lite(lite) => (&mut lite.scope, RenewalTarget::Lite(&lite.http)),
        };
        let Some(pending) = scope.pending_renewal.as_mut() else {
            return;
        };
        if !pending.issued && pending.credential.revision != self.config_credential_revision {
            pending.credential = Credential {
                token: self.config.token.clone(),
                revision: self.config_credential_revision,
            };
            pending.uncertain = false;
            pending.attempts = 0;
        }
        if pending.accepted
            || pending.operation.is_some()
            || pending.retry.is_some()
            || pending.attempts >= self.config.retry.maximum_attempts
        {
            return;
        }
        let Some(request) = target.request(pending) else {
            return;
        };
        let operation = self.ids.operation();
        pending.operation = Some(operation);
        pending.issued = true;
        let first = pending.attempts == 0;
        pending.attempts = pending.attempts.saturating_add(1);
        if first && matches!(target, RenewalTarget::Lite(_)) {
            self.lite_authorization(generation, None);
        }
        self.effects.push_back(Effect::Http(HttpEffect::Request {
            operation,
            generation: Some(generation),
            request,
        }));
    }

    fn reject_credential(&mut self) {
        let Some(pending) = self
            .active
            .as_mut()
            .and_then(|active| active.pending_renewal.take())
        else {
            return;
        };
        if !pending.uncertain
            && let Some(Session::Lite(lite)) = self.active.as_ref()
        {
            self.lite_authorization(
                lite.scope.generation,
                NonZeroU64::new(lite.scope.authorization_revision),
            );
        }
        let status = if pending.uncertain {
            CredentialStatus::Uncertain
        } else {
            CredentialStatus::Rejected
        };
        self.credential_outcome(
            pending.credential.revision,
            status,
            Some(Failure {
                class: FailureClass::Authorization,
                message: "authorization replacement rejected".into(),
            }),
        );
        self.request_reconciliation();
    }

    pub(super) fn credential_http_failed(&mut self, operation: OperationId) -> bool {
        let Some(pending) = self
            .active
            .as_mut()
            .and_then(|active| active.pending_renewal.as_mut())
            .filter(|pending| pending.operation == Some(operation))
        else {
            return false;
        };
        pending.operation = None;
        pending.uncertain = true;
        self.retry_credential();
        true
    }

    pub(super) fn credential_http_response(
        &mut self,
        operation: OperationId,
        response: &HttpResponse,
    ) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let wrong_location = matches!(active, Session::Lite(lite)
            if !crate::lite_http::direct_response(lite.http.location(), response));
        let lite = matches!(active, Session::Lite(_));
        let observed = active.authorization_revision;
        let disclosure = match active {
            Session::Lite(lite) if !wrong_location => {
                parse_catalog_disclosure(response, &lite.scope.participant_id)
            }
            Session::Legacy(session)
                if session.web_resource_channel.is_some()
                    && crate::lite_http::direct_response(&session.resource_uri, response) =>
            {
                parse_catalog_disclosure(response, &session.participant_id)
            }
            _ => None,
        };
        let Some(pending) = active
            .pending_renewal
            .as_mut()
            .filter(|pending| pending.operation == Some(operation))
        else {
            return false;
        };
        pending.operation = None;
        if wrong_location {
            pending.uncertain = true;
            self.retry_credential();
        } else if response.status == 204
            && response.body.is_empty()
            && authorization_etag(response) == Some(pending.expected_revision)
        {
            pending.accepted = true;
            pending.catalog_disclosure = disclosure;
            if let Some(web) = active
                .legacy_mut()
                .filter(|legacy| legacy.web_resource_channel.is_some())
            {
                web.state.refresh_web_session(self.data_now);
                self.request_reconciliation();
            }
            self.commit_renewal();
        } else if response.status == 412 {
            // Only the controller's monotonic precondition fence permits rebasing an unknown request.
            let current = authorization_etag(response)
                .filter(|revision| *revision >= pending.expected_revision)
                .map(|revision| revision.max(observed));
            if let Some(current) = current.and_then(|current| current.checked_add(1)) {
                let revision = pending.credential.revision;
                active.authorization_revision = observed.max(current.saturating_sub(1));
                self.credential_outcome(
                    revision,
                    CredentialStatus::Uncertain,
                    Some(Failure::transient(
                        "authorization precondition changed; credential acceptance is uncertain",
                    )),
                );
                if let Some(pending) = self
                    .active
                    .as_mut()
                    .and_then(|active| active.pending_renewal.as_mut())
                {
                    pending.expected_revision = current;
                    pending.issued = false;
                    if pending.credential.revision != self.config_credential_revision {
                        pending.credential = Credential {
                            token: self.config.token.clone(),
                            revision: self.config_credential_revision,
                        };
                        pending.uncertain = false;
                        pending.attempts = 0;
                    }
                    pending.uncertain |= lite;
                }
            } else {
                pending.uncertain = true;
            }
            self.retry_credential();
        } else if (400..500).contains(&response.status) && !matches!(response.status, 408 | 429) {
            self.reject_credential();
        } else {
            pending.uncertain = true;
            self.retry_credential();
        }
        true
    }

    fn retry_credential(&mut self) {
        let Some(pending) = self
            .active
            .as_mut()
            .and_then(|active| active.pending_renewal.as_mut())
        else {
            return;
        };
        let revision = pending.credential.revision;
        let exhausted = pending.attempts >= self.config.retry.maximum_attempts;
        if !exhausted && pending.retry.is_none() {
            let timer = self.ids.timer();
            pending.retry = Some(timer);
            let multiplier = 1u32
                .checked_shl(u32::from(pending.attempts.saturating_sub(1).min(10)))
                .unwrap_or(u32::MAX);
            let after = self
                .config
                .retry
                .initial_delay
                .checked_mul(multiplier)
                .unwrap_or(self.config.retry.maximum_delay)
                .min(self.config.retry.maximum_delay);
            self.effects
                .push_back(Effect::Timer(TimerEffect::Schedule { timer, after }));
        }
        if !pending.uncertain && !exhausted {
            return;
        }
        self.credential_outcome(
            revision,
            CredentialStatus::Uncertain,
            Some(Failure {
                class: if exhausted {
                    FailureClass::RetryExhausted
                } else {
                    FailureClass::Transient
                },
                message: if exhausted {
                    "authorization replacement retry budget exhausted; outcome is uncertain"
                } else {
                    "authorization replacement outcome is uncertain"
                }
                .into(),
            }),
        );
    }

    pub(super) fn credential_timer(&mut self, timer: TimerId) -> bool {
        let Some(pending) = self
            .active
            .as_mut()
            .and_then(|active| active.pending_renewal.as_mut())
            .filter(|pending| pending.retry == Some(timer))
        else {
            return false;
        };
        pending.retry = None;
        self.request_reconciliation();
        true
    }

    pub(super) fn commit_renewal(&mut self) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let Some(renewal) = active.pending_renewal.as_ref() else {
            return;
        };
        let grant_ready = match active.legacy() {
            None => true,
            Some(legacy) => legacy
                .state
                .session()
                .and_then(|session| session.authorization.as_ref())
                .is_some_and(|grant| grant.revision >= renewal.expected_revision),
        };
        if renewal.accepted
            && grant_ready
            && let Some(renewal) = active.pending_renewal.take()
        {
            let revision = renewal.credential.revision;
            self.snapshot.accepted_credential_revision = Some(revision);
            active.credential = renewal.credential;
            if let Some(legacy) = active.legacy_mut() {
                legacy.state.accept_subscription_grant(revision);
                if legacy.web_resource_channel.is_some() {
                    let exact = legacy
                        .state
                        .session()
                        .and_then(|session| session.authorization.as_ref())
                        .is_some_and(|grant| grant.revision == renewal.expected_revision);
                    self.disclose_web_catalog(renewal.catalog_disclosure.filter(|_| exact));
                }
            } else {
                if let Session::Lite(lite) = active {
                    lite.catalog_disclosure = renewal.catalog_disclosure;
                }
                active.authorization_revision = renewal.expected_revision;
                let generation = active.generation;
                self.lite_authorization(generation, NonZeroU64::new(renewal.expected_revision));
            }
            self.bump_snapshot();
            self.notifications.push_back(Notification::SnapshotChanged);
            self.credential_accepted(revision);
            self.request_reconciliation();
        }
    }

    pub(super) fn cancel_credential_work(&mut self, pending: Renewal) {
        if self.transport != Transport::Quic
            && let Some(operation) = pending.operation
        {
            self.effects
                .push_back(Effect::Http(HttpEffect::Cancel { operation }));
        }
        if let Some(timer) = pending.retry {
            self.effects
                .push_back(Effect::Timer(TimerEffect::Cancel { timer }));
        }
    }
}
