use super::*;
use wire::control_source_lookup_result::Outcome as LookupOutcome;

const RECHECK: Duration = Duration::from_secs(2);
use crate::lite_control::FAST_RETRY;

#[derive(Default)]
pub(super) struct Lookups {
    grant: u64,
    serial: u64,
    entries: BTreeMap<u64, Query>,
}

struct Query {
    address: wire::LogicalSourceAddress,
    request: u64,
    attempts: usize,
    due: Option<Duration>,
}

impl Lookups {
    pub(super) fn reset(&mut self, grant: u64, now: Duration) {
        if self.grant != grant {
            self.grant = grant;
            for query in self.entries.values_mut() {
                query.request = 0;
                query.attempts = 0;
                query.due = Some(now);
            }
        }
    }

    pub(super) fn stage(
        &mut self,
        reference: u64,
        address: wire::LogicalSourceAddress,
        now: Duration,
    ) {
        self.entries.entry(reference).or_insert(Query {
            address,
            request: 0,
            attempts: 0,
            due: Some(now),
        });
    }

    pub(super) fn retire(&mut self, reference: u64) {
        self.entries.remove(&reference);
    }

    pub(super) fn deadline(&self) -> Option<Duration> {
        (self.grant != 0)
            .then(|| self.entries.values().filter_map(|query| query.due).min())
            .flatten()
    }

    pub(super) fn poll(&mut self, now: Duration) -> Result<Option<Vec<u8>>, SignalingError> {
        if self.grant == 0 {
            return Ok(None);
        }
        let Some(query) = self
            .entries
            .values_mut()
            .filter_map(|query| Some((query.due?, query)))
            .min_by_key(|(due, _)| *due)
            .filter(|(due, _)| *due <= now)
            .map(|(_, query)| query)
        else {
            return Ok(None);
        };
        if query.request == 0 {
            self.serial = self
                .serial
                .checked_add(1)
                .ok_or(SignalingError::Invalid("source lookup request space"))?;
            query.request = self.serial;
        }
        let payload = wire::datagram::encode_source_lookup_request(
            &wire::ControlSourceLookupRequest {
                request: query.request,
                source: Some(query.address.clone()),
                grant_revision: self.grant,
            },
            MAX_CONTROL_BYTES,
        )
        .map_err(|_| SignalingError::Encode)?;
        query.due = now.checked_add(FAST_RETRY.get(query.attempts).copied().unwrap_or(RECHECK));
        query.attempts = query.attempts.saturating_add(1).min(FAST_RETRY.len());
        Ok(Some(payload))
    }

    pub(super) fn receive(
        &mut self,
        result: wire::ControlSourceLookupResult,
        now: Duration,
    ) -> Option<(u64, LookupOutcome)> {
        if result.grant_revision != self.grant || result.request == 0 {
            return None;
        }
        let (&reference, query) = self
            .entries
            .iter_mut()
            .find(|(_, query)| query.request == result.request)?;
        let outcome = result.outcome?;
        if let LookupOutcome::Track(track) = &outcome
            && !validation::matches_source_address(track, &query.address)
        {
            return None;
        }
        query.request = 0;
        query.attempts = 0;
        query.due = now.checked_add(RECHECK);
        Some((reference, outcome))
    }
}

impl NativeState {
    pub(super) fn stage_web_lookups(&mut self, now: Duration) -> Result<bool, SignalingError> {
        for _ in 0..codec::MAX_RECORDS {
            if let Some(reference) = self.retiring.iter().copied().find(|reference| {
                self.owned
                    .get(reference)
                    .is_some_and(|owned| self.uses_web_lookup(&owned.resource))
            }) {
                let resource = self.owned[&reference].resource.clone();
                let revision = self.next_revision()?;
                self.mark_desired_sent(reference, revision, &resource, None, true)?;
                self.web
                    .as_mut()
                    .expect("Web lookup")
                    .lookups
                    .retire(reference);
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
            let target = &self.targets[&resource];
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
            self.web
                .as_mut()
                .expect("Web lookup")
                .lookups
                .stage(reference, address, now);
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
        use wire::logical_subscription_state::Execution;
        let (source, execution) = match outcome {
            LookupOutcome::Track(track) => (Some(track), None),
            LookupOutcome::Absent(_) => (None, None),
            LookupOutcome::Refused(code) => (
                None,
                Some(Execution::Failure(wire::Failure {
                    code,
                    diagnostic: String::new(),
                })),
            ),
        };
        let source_revision = match owned.confirmed.as_ref().and_then(logical_state) {
            Some(old) if old.source == source && old.execution == execution => old.source_revision,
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
                        execution,
                        ..Default::default()
                    },
                ))),
                rejection: None,
            },
        )
    }
}
