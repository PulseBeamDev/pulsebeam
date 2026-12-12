use super::*;
use wire::control_selector_page_result::Outcome as PageOutcome;

impl NativeState {
    pub(super) fn reset_web_selector(
        &mut self,
        reference: u64,
        revision: u64,
        failure: Option<wire::FailureCode>,
    ) -> Result<Option<Change>, SignalingError> {
        self.take_selector_assembly(reference)?;
        let Some(owned) = self
            .owned
            .get_mut(&reference)
            .filter(|owned| !owned.retiring && owned.sent_revision == revision)
        else {
            return Ok(None);
        };
        owned.selector_revision = 0;
        let spec = owned.sent.clone();
        self.apply_owned(
            reference,
            wire::ConfirmedState {
                evaluated_revision: revision,
                rejection: failure.map(|code| wire::Failure {
                    code: code.into(),
                    diagnostic: String::new(),
                }),
                value: Some(wire::confirmed_state::Value::SubscriptionSelector(
                    Box::new(wire::SubscriptionSelectorState {
                        spec: Some(spec),
                        status: wire::SelectorMatchStatus::Pending.into(),
                        ..Default::default()
                    }),
                )),
            },
        )
    }

    pub(super) fn receive_selector_page(
        &mut self,
        reference: u64,
        revision: u64,
        outcome: PageOutcome,
        now: Duration,
    ) -> Result<Option<Change>, SignalingError> {
        let Some(owned) = self
            .owned
            .get_mut(&reference)
            .filter(|owned| !owned.retiring && owned.sent_revision == revision)
        else {
            return Ok(None);
        };
        let page = match outcome {
            PageOutcome::Page(page) => page,
            PageOutcome::Refused(code) => {
                return self.reset_web_selector(
                    reference,
                    revision,
                    Some(wire::FailureCode::try_from(code).map_err(|_| SignalingError::Malformed)?),
                );
            }
            PageOutcome::Pending(_) | PageOutcome::Restart(_) => {
                self.take_selector_assembly(reference)?;
                return Ok(None);
            }
        };
        let spec = owned.sent.clone();
        if page.offset == 0 {
            // A timed-out partial read may restart at the same still-current cut.
            owned.selector_revision = 0;
        }
        let cut = page.cut;
        let slice = wire::SubscriptionSelectorState {
            spec: Some(spec),
            status: page.status,
            matches: page.matches,
            membership: Some(wire::SelectorMembershipSpan {
                revision: cut,
                offset: page.offset,
                total: page.total,
            }),
        };
        if validation::validate_selector_state(&slice).is_err() {
            self.take_selector_assembly(reference)?;
            self.web_mut()?.control.sources.finish(reference, None, now);
            return Ok(None);
        }
        let state = self.stage_selector_slice(
            reference,
            wire::ConfirmedState {
                evaluated_revision: revision,
                rejection: None,
                value: Some(wire::confirmed_state::Value::SubscriptionSelector(
                    Box::new(slice),
                )),
            },
        )?;
        if let Some(state) = state {
            self.web_mut()?
                .control
                .sources
                .finish(reference, Some(cut), now);
            self.apply_owned(reference, state)
        } else {
            if self
                .owned
                .get(&reference)
                .is_none_or(|owned| owned.selector_assembly.is_none())
            {
                self.web_mut()?.control.sources.finish(reference, None, now);
            }
            Ok(None)
        }
    }
}
