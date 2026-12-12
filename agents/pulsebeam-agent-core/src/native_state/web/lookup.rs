use super::*;
use wire::control_source_lookup_result::Outcome as LookupOutcome;

impl NativeState {
    pub(super) fn stage_web_lookups(&mut self, now: Duration) -> Result<bool, SignalingError> {
        for _ in 0..codec::MAX_RECORDS {
            if let Some((reference, resource)) = self.retiring.iter().find_map(|&reference| {
                let resource = &self.owned.get(&reference)?.resource;
                self.uses_web_lookup(resource)
                    .then(|| (reference, resource.clone()))
            }) {
                let revision = self.next_revision()?;
                self.mark_desired_sent(reference, revision, &resource, None, true)?;
                self.web_mut()?.control.sources.remove(reference);
                self.apply_owned(
                    reference,
                    wire::ConfirmedState {
                        evaluated_revision: revision,
                        value: Some(wire::confirmed_state::Value::Absent(wire::AbsentState {
                            reason: wire::AbsenceReason::Removed.into(),
                        })),
                        rejection: None,
                    },
                )?;
                continue;
            }
            let Some(resource) = self
                .dirty
                .iter()
                .find(|resource| self.uses_web_lookup(resource))
                .cloned()
            else {
                return Ok(false);
            };
            let revision = self.next_revision()?;
            let target = self
                .targets
                .get(&resource)
                .ok_or(SignalingError::Invalid("missing lookup target"))?;
            let reference = target.reference.unwrap_or(revision);
            let spec = target.spec.clone();
            let Some(Declaration::LogicalSubscription(lookup)) = &spec.declaration else {
                return Err(SignalingError::Invalid("source lookup declaration"));
            };
            let address = lookup
                .source
                .clone()
                .ok_or(SignalingError::Invalid("source lookup address"))?;
            self.mark_desired_sent(reference, revision, &resource, Some(spec), false)?;
            self.web_mut()?
                .control
                .sources
                .lookup(reference, address, now);
        }
        Ok(true)
    }

    pub(super) fn receive_web_lookup(
        &mut self,
        reference: u64,
        outcome: LookupOutcome,
    ) -> Result<Option<Change>, SignalingError> {
        let Some(owned) = self
            .owned
            .get(&reference)
            .filter(|owned| !owned.retiring && self.uses_web_lookup(&owned.resource))
        else {
            return Ok(None);
        };
        let source = match outcome {
            LookupOutcome::Track(track) => Some(track),
            LookupOutcome::Absent(_) => None,
            LookupOutcome::Refused(code) => {
                let evaluated_revision = owned.sent_revision;
                self.web_mut()?.control.sources.remove(reference);
                return self.apply_owned(
                    reference,
                    wire::ConfirmedState {
                        evaluated_revision,
                        value: Some(wire::confirmed_state::Value::Absent(wire::AbsentState {
                            reason: wire::AbsenceReason::CreateRejected.into(),
                        })),
                        rejection: Some(wire::Failure {
                            code,
                            diagnostic: String::new(),
                        }),
                    },
                );
            }
        };
        let source_revision = match owned.confirmed.as_ref().and_then(logical_state) {
            Some(old) if old.source == source => old.source_revision,
            Some(old) => old
                .source_revision
                .checked_add(1)
                .ok_or(SignalingError::Invalid("source lookup revision space"))?,
            None => 1,
        };
        self.apply_owned(
            reference,
            wire::ConfirmedState {
                evaluated_revision: owned.sent_revision,
                value: Some(wire::confirmed_state::Value::LogicalSubscription(Box::new(
                    wire::LogicalSubscriptionState {
                        spec: Some(owned.sent.clone()),
                        source_revision,
                        source,
                        ..Default::default()
                    },
                ))),
                rejection: None,
            },
        )
    }
}
