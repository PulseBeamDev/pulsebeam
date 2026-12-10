use std::num::{NonZeroU64, NonZeroUsize};

use super::*;
use wire::{
    control_result::Outcome,
    resource::{Evaluation, Reducer, Refusal},
    resource_spec::Declaration,
};

impl NativeSession {
    pub(in crate::control) fn use_resource_wire(
        &mut self,
        generation: NonZeroU64,
        capacity: NonZeroUsize,
    ) {
        self.resource_wire = Some(Reducer::new(generation, capacity));
    }

    pub(in crate::control) fn use_web_resource_wire(
        &mut self,
        generation: NonZeroU64,
        capacity: NonZeroUsize,
    ) {
        self.use_resource_wire(generation, capacity);
        self.reserves_web_resource_keys = true;
    }

    pub(in crate::control::native) fn lookup_web_source<'a>(
        &self,
        request: wire::ControlSourceLookupRequest,
        unix_now: u64,
        resolve: impl FnOnce(&wire::LogicalSourceAddress) -> Option<super::super::ResolvedSource<'a>>,
    ) -> Option<wire::ControlSourceLookupResult> {
        use wire::control_source_lookup_result::Outcome;
        if !self.reserves_web_resource_keys || self.grant_revision != request.grant_revision {
            return None;
        }
        let source = request.source.as_ref()?;
        let outcome = if !self.authorization_current(unix_now)
            || !self.permissions.can_lookup_source(source)
        {
            Outcome::Refused(wire::FailureCode::PermissionDenied.into())
        } else if let Some(resolved) = resolve(source) {
            match track_descriptor(resolved.track) {
                Some(track) if validation::matches_source_address(&track, source) => {
                    Outcome::Track(track)
                }
                _ => Outcome::Refused(wire::FailureCode::Incompatible.into()),
            }
        } else {
            Outcome::Absent(true)
        };
        Some(wire::ControlSourceLookupResult {
            request: request.request,
            grant_revision: request.grant_revision,
            outcome: Some(outcome),
        })
    }

    pub(super) fn control_revision(&self, resource: u64) -> Option<u64> {
        self.resource_wire.as_ref()?.revision(resource)
    }

    pub(super) fn reject_control(
        &mut self,
        resource: u64,
        code: wire::FailureCode,
    ) -> Result<(), InputError> {
        let reducer = self
            .resource_wire
            .as_mut()
            .ok_or(OutputError::InvalidObservation)?;
        let pending = reducer
            .applying(resource)
            .ok_or(OutputError::InvalidObservation)?;
        reducer.refuse(pending, code);
        Ok(())
    }

    pub(crate) fn apply_control_intent(
        &mut self,
        request: wire::ResourceRequest,
        unix_now: u64,
        resolve: impl FnOnce(
            &wire::ResourceRequest,
            Option<NonZeroU64>,
        ) -> Result<wire::ResourceSpec, wire::FailureCode>,
    ) -> Result<(Option<ExecutionCommand>, Option<wire::ControlResult>), InputError> {
        if !self.authorization_current(unix_now) {
            return Err(OutputError::AuthorizationExpired.into());
        }
        let intent = request.intent.as_ref().ok_or(InputError::Revision)?;
        let resource = intent.resource;
        if self.reserves_web_resource_keys && !wire::datagram::is_web_resource_key(resource) {
            return Err(InputError::Resource(Refusal::Structure));
        }
        let revision = intent.revision;
        let key = Key::Owned(resource);
        let owned = self.rows.get(&key).and_then(|row| row.owned.as_ref());
        let has_binding = owned.is_some_and(|owned| !owned.retired);
        self.sync_resource_cutoff(resource)?;
        let reducer = self
            .resource_wire
            .as_mut()
            .ok_or(OutputError::InvalidObservation)?;
        let binding = NonZeroU64::new(resource).filter(|_| has_binding);
        let evaluation = reducer
            .evaluate(request, |request| resolve(request, binding))
            .map_err(InputError::Resource)?;
        use wire::desired_state::Value;
        let value = match evaluation {
            Evaluation::Apply(_, spec) => Some(Value::Present(Box::new(spec))),
            Evaluation::Cutoff(_) if has_binding => Some(Value::Absent(true)),
            Evaluation::Cutoff(op) => {
                reducer.settled(op);
                None
            }
            Evaluation::Replay(_) => None,
        };
        let mut command = None;
        if let Some(value) = value {
            if self.apply_desired(
                resource,
                wire::DesiredState {
                    revision,
                    value: Some(value),
                },
                DesiredInput::Datagram,
            )? {
                command = Some(self.retirement_command(resource)?);
            }
            if self.source_waits.contains_key(&resource) {
                self.source_wait_changed();
            }
            self.collect(&key)?;
        }
        Ok((command, self.control_result(resource, unix_now)?))
    }

    pub(crate) fn control_media_instance(&self, resource: u64) -> Option<wire::LiteRtpInstance> {
        let parameters = self.control_rtp_parameters(resource)?;
        let [encoding] = parameters.encodings.as_slice() else {
            return None;
        };
        Some(wire::LiteRtpInstance {
            mid: parameters.mid.clone(),
            primary: encoding.ssrc?,
            repair: encoding.rtx_ssrc,
            cname: parameters.rtcp.as_ref()?.cname.clone(),
        })
    }

    pub(crate) fn control_rtp_parameters(&self, resource: u64) -> Option<&wire::RtpParameters> {
        let wire::track_binding::Transport::Rtp(parameters) = self.control_transport(resource)?
        else {
            return None;
        };
        Some(parameters)
    }

    pub(crate) fn control_sctp_parameters(
        &self,
        resource: u64,
    ) -> Option<&wire::SctpDataV1Parameters> {
        let wire::track_binding::Transport::SctpDataV1(parameters) =
            self.control_transport(resource)?
        else {
            return None;
        };
        Some(parameters)
    }

    fn control_transport(&self, resource: u64) -> Option<&wire::track_binding::Transport> {
        use wire::publication_spec::Kind;
        let row = self.rows.get(&Key::Owned(resource))?.owned.as_ref()?;
        let binding = match row.declaration.declaration.as_ref()? {
            Declaration::Publication(publication) => match publication.kind.as_ref()? {
                Kind::Audio(audio) => audio.binding.as_ref()?,
                Kind::Video(video) => video.binding.as_ref()?,
                Kind::Data(data) => data.binding.as_ref()?,
            },
            Declaration::Subscription(subscription) => subscription.binding.as_ref()?,
            _ => return None,
        };
        binding.transport.as_ref()
    }

    // The row still owns worker execution and its cutoff. Publish only the
    // outcome of the exact latest revision, after the worker settles if terminal.
    pub(crate) fn control_result(
        &mut self,
        resource: u64,
        unix_now: u64,
    ) -> Result<Option<wire::ControlResult>, OutputError> {
        self.sync_resource_cutoff(resource)?;
        let authorized = self.authorization_current(unix_now) && self.owned_may_continue(resource);
        let Some(reducer) = self.resource_wire.as_mut() else {
            return Ok(None);
        };
        if let Some(row) = self.rows.get(&Key::Owned(resource))
            && !row.owned.as_ref().is_some_and(|owned| owned.retired)
            && reducer.revision(resource) == Some(row.value.evaluated_revision)
        {
            if let Some(rejection) = &row.value.rejection {
                reducer
                    .observe(
                        resource,
                        row.value.evaluated_revision,
                        Outcome::Failure(rejection.clone()),
                    )
                    .map_err(resource_output_error)?;
            } else if matches!(
                row.value.value.as_ref(),
                Some(wire::confirmed_state::Value::SubscriptionSelector(_))
            ) && authorized
            {
                reducer
                    .observe(
                        resource,
                        row.value.evaluated_revision,
                        Outcome::Selector(wire::control_result::SelectorAccepted {}),
                    )
                    .map_err(resource_output_error)?;
            } else if let Some(wire::confirmed_state::Value::Owned(live)) = row.value.value.as_ref()
            {
                let outcome = match live.execution() {
                    wire::ExecutionStatus::Installed | wire::ExecutionStatus::Disabled
                        if authorized =>
                    {
                        live.track.as_ref().map(|track| {
                            Outcome::Live(wire::ControlLive {
                                publication_id: track.publication_id.clone(),
                                binding_id: resource,
                                track: self.reserves_web_resource_keys.then(|| track.clone()),
                                activity: live.activity.filter(|_| self.reserves_web_resource_keys),
                            })
                        })
                    }
                    wire::ExecutionStatus::Failed => {
                        live.execution_failure.clone().map(Outcome::Failure)
                    }
                    _ => return Ok(None),
                };
                if let Some(outcome) = outcome {
                    reducer
                        .observe(resource, row.value.evaluated_revision, outcome)
                        .map_err(resource_output_error)?;
                }
            }
        }
        if self.closed {
            return Ok(None);
        }
        Ok(reducer
            .observation(resource)
            .and_then(|message| message.result)
            .filter(|result| {
                authorized
                    || !matches!(
                        result.outcome,
                        Some(Outcome::Live(_) | Outcome::Selector(_))
                    )
            }))
    }

    pub(super) fn sync_resource_cutoff(&mut self, resource: u64) -> Result<(), OutputError> {
        let Some(reducer) = self.resource_wire.as_mut() else {
            return Ok(());
        };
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

fn resource_output_error(refusal: Refusal) -> OutputError {
    match refusal {
        Refusal::Capacity => OutputError::Capacity,
        _ => OutputError::InvalidObservation,
    }
}
