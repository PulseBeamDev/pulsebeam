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
        if !matches!(owned.resource, Resource::SubscriptionSelector(_))
            || self
                .session
                .as_ref()
                .and_then(|session| session.authorization.as_ref())
                .is_none()
        {
            return Err(SignalingError::Invalid("selector membership authority"));
        }
        let prior = owned
            .selector_assembly
            .as_ref()
            .filter(|_| page.offset != 0);
        // ResourceControl has already correlated the request, cut and offset.
        let contiguous = prior.map_or(page.offset == 0, |base| {
            base.total == page.total
                && base.status == page.status
                && base.matches.len() == page.offset as usize
        });
        if !contiguous
            || !validation::selector_page_matches(
                &owned.sent,
                prior.and_then(|base| base.matches.last()),
                &page,
            )
        {
            self.take_selector_assembly(reference)?;
            self.web.control.sources.finish(reference, None, now);
            return Ok(None);
        }
        let cut = page.cut;
        let total = page.total as usize;
        if page.offset == 0 && owned.selector_assembly.is_some() {
            self.take_selector_assembly(reference)?;
        }
        if (page.offset as usize).saturating_add(page.matches.len()) < total {
            let mut charge = page.matches.iter().map(Message::encoded_len).sum::<usize>();
            if page.offset == 0 {
                charge = charge
                    .saturating_add(total.saturating_mul(size_of::<wire::LogicalSourceAddress>()));
            }
            self.account(0, charge)?;
            let owned = self
                .owned
                .get_mut(&reference)
                .ok_or(SignalingError::Malformed)?;
            let assembly = owned
                .selector_assembly
                .get_or_insert_with(|| SelectorAssembly {
                    total: page.total,
                    status: page.status,
                    matches: Vec::with_capacity(total),
                    bytes: 0,
                });
            assembly.bytes = assembly.bytes.saturating_add(charge);
            assembly.matches.extend(page.matches);
            return Ok(None);
        }
        let matches = if let Some(mut assembly) = self.take_selector_assembly(reference)? {
            assembly.matches.extend(page.matches);
            assembly.matches
        } else {
            page.matches
        };
        let spec = self
            .owned
            .get(&reference)
            .ok_or(SignalingError::Malformed)?
            .sent
            .clone();
        self.web.control.sources.finish(reference, Some(cut), now);
        self.apply_owned(
            reference,
            wire::ConfirmedState {
                evaluated_revision: revision,
                rejection: None,
                value: Some(wire::confirmed_state::Value::SubscriptionSelector(
                    Box::new(wire::SubscriptionSelectorState {
                        spec: Some(spec),
                        status: page.status,
                        matches,
                    }),
                )),
            },
        )
    }
}
