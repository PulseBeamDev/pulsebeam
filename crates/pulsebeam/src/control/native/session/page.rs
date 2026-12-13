use super::*;

// Size the complete correlated response, including its continuation. A page
// that cannot make progress is not an empty result.
pub(in crate::control) fn push_row<M: Message, T>(
    reply: &mut M,
    rows: fn(&mut M) -> Option<&mut Vec<T>>,
    row: T,
    limit: usize,
    budget: usize,
) -> Result<bool, wire::FailureCode> {
    use wire::FailureCode::{CapacityExceeded, InternalFailure};
    let items = rows(reply).ok_or(InternalFailure)?;
    if items.len() >= limit {
        return Ok(false);
    }
    items.push(row);
    if reply.encoded_len() <= budget.min(wire::datagram::MAX_CONTROL_BYTES) {
        return Ok(true);
    }
    let items = rows(reply).ok_or(InternalFailure)?;
    items.pop();
    if items.is_empty() {
        return Err(CapacityExceeded);
    }
    Ok(false)
}

impl NativeSession {
    // Silently fence the old grant; answer an expired current grant with
    // refusal, never with absence.
    fn source_read(&self, grant: u64, unix_now: u64) -> Option<bool> {
        (self.resource_wire.is_some() && self.grant_revision == grant)
            .then(|| self.authorization_current(unix_now))
    }

    pub(in crate::control::native) fn lookup_source<'a>(
        &self,
        request: wire::ControlSourceLookupRequest,
        unix_now: u64,
        resolve: impl FnOnce(
            &wire::LogicalSourceAddress,
        ) -> std::task::Poll<Option<super::super::ResolvedSource<'a>>>,
    ) -> Option<wire::ControlSourceLookupResult> {
        use wire::control_source_lookup_result::Outcome;
        let source = request.source.as_ref()?;
        let outcome = if !self.source_read(request.grant_revision, unix_now)?
            || !self.permissions.can_lookup_source(source)
        {
            Outcome::Refused(wire::FailureCode::PermissionDenied.into())
        } else {
            use std::task::Poll;
            match resolve(source) {
                Poll::Pending => return None,
                Poll::Ready(None) => Outcome::Absent(true),
                Poll::Ready(Some(resolved)) => match track_descriptor(resolved.track) {
                    Some(track) if validation::matches_source_address(&track, source) => {
                        Outcome::Track(track)
                    }
                    _ => Outcome::Refused(wire::FailureCode::Incompatible.into()),
                },
            }
        };
        Some(wire::ControlSourceLookupResult {
            request: request.request,
            grant_revision: request.grant_revision,
            outcome: Some(outcome),
        })
    }

    pub(in crate::control::native) fn selector_page(
        &self,
        request: wire::ControlSelectorPageRequest,
        unix_now: u64,
        budget: usize,
    ) -> Option<wire::ControlSelectorPageResult> {
        use wire::control_selector_page_result::Outcome;
        if !self.reserves_web_resource_keys
            || !wire::datagram::is_web_resource_key(request.resource)
        {
            return None;
        }
        let authorized = self.source_read(request.grant_revision, unix_now)?;
        let reply = |outcome| wire::ControlSelectorPageResult {
            request: request.request,
            grant_revision: request.grant_revision,
            outcome: Some(outcome),
        };
        let denied = || {
            Some(reply(Outcome::Refused(
                wire::FailureCode::PermissionDenied.into(),
            )))
        };
        let gone = || {
            Some(reply(Outcome::Refused(
                wire::FailureCode::ResourceGone.into(),
            )))
        };
        if !authorized {
            return denied();
        }
        let Some(row) = self.rows.get(&Key::Owned(request.resource)) else {
            if self.control_revision(request.resource).is_some() {
                return gone();
            }
            return Some(reply(Outcome::Pending(true)));
        };
        let Some(owned) = row.owned.as_ref().filter(|owned| !owned.retired) else {
            return gone();
        };
        let Some(selector) = selector_spec(&owned.declaration) else {
            return gone();
        };
        if !self.permits_owned_intent(&owned.declaration) {
            return denied();
        }
        if request.cut != 0 && request.cut != row.version {
            return Some(reply(Outcome::Restart(true)));
        }
        if row.value.evaluated_revision != request.revision {
            return Some(reply(if request.cut == 0 {
                Outcome::Pending(true)
            } else {
                Outcome::Restart(true)
            }));
        }
        let Some(wire::confirmed_state::Value::SubscriptionSelector(state)) = &row.value.value
        else {
            return gone();
        };
        if state.status() == wire::SelectorMatchStatus::Pending {
            return Some(reply(Outcome::Pending(true)));
        }
        let Some(matches) = state.matches.get(request.offset as usize..) else {
            return Some(reply(Outcome::Restart(true)));
        };
        if request.cut != 0 && matches.is_empty() {
            return Some(reply(Outcome::Restart(true)));
        }
        let total = u32::try_from(state.matches.len()).ok()?;
        let mut result = reply(Outcome::Page(wire::ControlSelectorPage {
            cut: row.version,
            offset: request.offset,
            total,
            status: state.status,
            matches: Vec::new(),
        }));
        for source in matches.iter().take(validation::MAX_SELECTOR_SLICE_MATCHES) {
            if !selector.matches_address(source) || !self.permissions.can_lookup_source(source) {
                return denied();
            }
            match push_row(
                &mut result,
                |reply| match &mut reply.outcome {
                    Some(Outcome::Page(page)) => Some(&mut page.matches),
                    _ => None,
                },
                source.clone(),
                validation::MAX_SELECTOR_SLICE_MATCHES,
                budget,
            ) {
                Ok(true) => (),
                Ok(false) => break,
                Err(_) => return None,
            }
        }

        (result.encoded_len() <= budget).then_some(result)
    }
}
