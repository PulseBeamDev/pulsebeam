use super::*;
use replay::Evaluation;
use wire::control_result::Outcome;

impl NativeSession {
    pub(super) fn control_revision(&self, resource: u64) -> Option<u64> {
        self.replay.revision(resource)
    }

    pub(crate) fn apply_control_intent(
        &mut self,
        request: wire::ResourceRequest,
        unix_now: u64,
        resolve: impl FnOnce(
            &wire::ResourceRequest,
            Option<&wire::ResourceSpec>,
        ) -> Result<wire::ResourceSpec, wire::FailureCode>,
    ) -> Result<(Option<ExecutionCommand>, Option<wire::ControlResult>), InputError> {
        if !self.authorization_current(unix_now) {
            return Err(OutputError::AuthorizationExpired.into());
        }
        let intent = request
            .intent
            .as_ref()
            .ok_or(InputError::Resource(Refusal::Structure))?;
        let resource = intent.resource;
        if self.carrier == ResourceCarrier::Web && !wire::datagram::is_web_resource_key(resource) {
            return Err(InputError::Resource(Refusal::Structure));
        }
        let key = Key::Owned(resource);
        let binding = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .filter(|owned| !owned.retired)
            .map(|owned| &owned.declaration);
        let evaluation = self
            .replay
            .evaluate(request, |request| resolve(request, binding))
            .map_err(InputError::Resource)?;
        let change = match evaluation {
            Evaluation::Apply(operation, spec) => Some((operation, Some(spec))),
            Evaluation::Cutoff(operation) if binding.is_some() => Some((operation, None)),
            Evaluation::Cutoff(operation) => {
                self.replay.settled(operation);
                None
            }
            Evaluation::Replay => None,
        };
        let mut command = None;
        if let Some((operation, spec)) = change {
            if self.apply_change(operation, spec)? {
                command = Some(self.retirement_command(resource)?);
            }
            if self.source_waits.contains_key(&resource) {
                self.source_wait_changed();
            }
            self.collect(&key)?;
        }
        Ok((command, self.control_result(resource, unix_now)))
    }

    pub(super) fn publish_result(&mut self, resource: u64) -> Result<(), OutputError> {
        let web = self.carrier == ResourceCarrier::Web;
        if let Some(row) = self.rows.get(&Key::Owned(resource))
            && let Some(owned) = row.owned.as_ref().filter(|owned| !owned.retired)
            && owned.change.revision() == row.value.evaluated_revision
        {
            let outcome = match (&row.value.rejection, row.value.value.as_ref()) {
                (Some(failure), _) => Some(Outcome::Failure(failure.clone())),
                (_, Some(wire::confirmed_state::Value::SubscriptionSelector(_))) => {
                    Some(Outcome::Selector(wire::control_result::SelectorAccepted {}))
                }
                (_, Some(wire::confirmed_state::Value::Owned(live))) => {
                    let project = match live.execution() {
                        wire::ExecutionStatus::Installed | wire::ExecutionStatus::Disabled => {
                            Outcome::Live
                        }
                        wire::ExecutionStatus::WaitingForSource
                            if matches!(
                                owned.declaration.declaration,
                                Some(wire::resource_spec::Declaration::Subscription(_))
                            ) && owned
                                .declaration
                                .settings
                                .is_some_and(|settings| settings.enabled == Some(true)) =>
                        {
                            Outcome::Waiting
                        }
                        _ => return Err(OutputError::InvalidObservation),
                    };
                    live.track.as_ref().map(|track| {
                        project(wire::ControlLive {
                            publication_id: track.publication_id.clone(),
                            binding_id: resource,
                            track: (web || matches!(track.kind, Some(wire::track::Kind::Data(_))))
                                .then(|| track.clone()),
                            activity: live.activity.filter(|_| web),
                        })
                    })
                }
                _ => None,
            };
            if let Some(outcome) = outcome {
                self.replay
                    .observe(owned.change, outcome)
                    .map_err(resource_output_error)?;
            }
        }
        Ok(())
    }

    pub(in crate::control::native) fn published_version(&self, resource: u64) -> Option<u64> {
        self.replay.result(resource).map(|result| result.version)
    }

    pub(crate) fn control_result(
        &self,
        resource: u64,
        unix_now: u64,
    ) -> Option<wire::ControlResult> {
        if self.closed {
            return None;
        }
        self.replay
            .result(resource)
            .filter(|result| {
                !matches!(
                    result.outcome,
                    Some(Outcome::Live(_) | Outcome::Waiting(_) | Outcome::Selector(_))
                ) || (self.authorization_current(unix_now) && self.owned_may_continue(resource))
            })
            .cloned()
    }

    pub(super) fn sync_resource_cutoff(&mut self, resource: u64) -> Result<(), OutputError> {
        let reducer = &mut self.replay;
        let Some(row) = self.rows.get(&Key::Owned(resource)) else {
            return Ok(());
        };
        let Some(owned) = row.owned.as_ref().filter(|owned| owned.retired) else {
            return Ok(());
        };
        let code = match owned.cutoff_reason {
            wire::AbsenceReason::PermissionRevoked => wire::FailureCode::PermissionDenied,
            _ => row
                .value
                .rejection
                .as_ref()
                .map_or(wire::FailureCode::ResourceGone, wire::Failure::code),
        };
        let cutoff = if let Some(pending) = reducer.cutoff(resource) {
            Some(pending)
        } else {
            reducer
                .revoke(resource, code)
                .map_err(resource_output_error)?
        };
        if !owned.cutoff_pending
            && let Some(cutoff) = cutoff
        {
            reducer.settled(cutoff);
        }
        Ok(())
    }
}

pub(super) fn resource_output_error(refusal: Refusal) -> OutputError {
    match refusal {
        Refusal::Capacity => OutputError::Capacity,
        _ => OutputError::InvalidObservation,
    }
}
