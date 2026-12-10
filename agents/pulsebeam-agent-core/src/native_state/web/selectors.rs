use super::*;
use crate::lite_control::FAST_RETRY;
use wire::control_selector_page_result::Outcome as PageOutcome;

const RECHECK: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Reads {
    grant: u64,
    paused: bool,
    serial: u64,
    reads: BTreeMap<u64, Read>,
}

struct Read {
    revision: u64,
    request: u64,
    attempts: usize,
    due: Option<Duration>,
    cut: u64,
    offset: u32,
    completed: u64,
}

impl Read {
    fn restart(&mut self, due: Option<Duration>) {
        self.request = 0;
        self.attempts = 0;
        self.cut = 0;
        self.offset = 0;
        self.due = due;
    }
}

impl Reads {
    pub(super) fn pause(&mut self, now: Duration) {
        self.paused = true;
        for read in self.reads.values_mut() {
            read.restart(Some(now));
        }
    }

    pub(super) fn authorize(&mut self, grant: u64, now: Duration) -> Vec<(u64, u64)> {
        self.paused = false;
        if self.grant == grant {
            return Vec::new();
        }
        self.grant = grant;
        self.reads
            .iter_mut()
            .map(|(&reference, read)| {
                read.restart(Some(now));
                read.completed = 0;
                (reference, read.revision)
            })
            .collect()
    }

    pub(super) fn install(&mut self, reference: u64, revision: u64, now: Duration) {
        self.reads.insert(
            reference,
            Read {
                revision,
                request: 0,
                attempts: 0,
                due: Some(now),
                cut: 0,
                offset: 0,
                completed: 0,
            },
        );
    }

    pub(super) fn remove(&mut self, reference: u64) {
        self.reads.remove(&reference);
    }

    pub(super) fn deadline(&self) -> Option<Duration> {
        if self.paused || self.grant == 0 {
            return None;
        }
        self.reads.values().filter_map(|read| read.due).min()
    }

    pub(super) fn poll(&mut self, now: Duration) -> Result<Option<Vec<u8>>, SignalingError> {
        if self.paused || self.grant == 0 {
            return Ok(None);
        }
        let Some((_, &resource, read)) = self
            .reads
            .iter_mut()
            .filter_map(|(resource, read)| {
                let due = read.due?;
                (due <= now).then_some((due, resource, read))
            })
            .min_by_key(|(due, _, _)| *due)
        else {
            return Ok(None);
        };
        if read.attempts > FAST_RETRY.len() {
            read.restart(now.checked_add(RECHECK));
            return Ok(None);
        }
        if read.request == 0 {
            self.serial = self
                .serial
                .checked_add(1)
                .ok_or(SignalingError::Invalid("selector request space"))?;
            read.request = self.serial;
        }
        let payload = wire::datagram::encode_selector_page_request(
            &wire::ControlSelectorPageRequest {
                request: read.request,
                grant_revision: self.grant,
                resource,
                revision: read.revision,
                cut: read.cut,
                offset: read.offset,
            },
            MAX_CONTROL_BYTES,
        )
        .map_err(|_| SignalingError::Encode)?;
        read.due = now.checked_add(FAST_RETRY.get(read.attempts).copied().unwrap_or(RECHECK));
        read.attempts += 1;
        Ok(Some(payload))
    }

    pub(super) fn accept(
        &mut self,
        result: wire::ControlSelectorPageResult,
        now: Duration,
    ) -> Option<(u64, u64, PageOutcome)> {
        if self.paused || result.grant_revision != self.grant {
            return None;
        }
        let (&reference, read) = self
            .reads
            .iter_mut()
            .find(|(_, read)| read.request != 0 && read.request == result.request)?;
        let outcome = result.outcome?;
        match &outcome {
            PageOutcome::Page(page)
                if page.offset == read.offset && (read.cut == 0 || read.cut == page.cut) =>
            {
                if page.cut <= read.completed {
                    read.restart(now.checked_add(RECHECK));
                    return None;
                }
                read.request = 0;
                read.attempts = 0;
                read.cut = page.cut;
                read.offset += page.matches.len() as u32;
                read.due = Some(now);
            }
            PageOutcome::Page(_) => return None,
            PageOutcome::Restart(_) => {
                read.restart(now.checked_add(RECHECK));
            }
            PageOutcome::Pending(_) => {
                // A pending scan proves nothing about the previous completed cut.
                read.restart(now.checked_add(RECHECK));
            }
            PageOutcome::Refused(_) => {
                read.restart(now.checked_add(RECHECK));
                read.completed = 0;
            }
        }
        Some((reference, read.revision, outcome))
    }

    fn finish(&mut self, reference: u64, complete: Option<u64>, now: Duration) {
        if let Some(read) = self.reads.get_mut(&reference) {
            if let Some(cut) = complete {
                read.completed = cut;
            }
            read.restart(now.checked_add(RECHECK));
        }
    }
}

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
            .get(&reference)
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
            self.owned
                .get_mut(&reference)
                .expect("validated owned selector")
                .selector_revision = 0;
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
            self.web
                .as_mut()
                .expect("Web selector")
                .selectors
                .finish(reference, None, now);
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
            self.web
                .as_mut()
                .expect("Web selector")
                .selectors
                .finish(reference, Some(cut), now);
            self.apply_owned(reference, state)
        } else {
            if self.owned[&reference].selector_assembly.is_none() {
                self.web
                    .as_mut()
                    .expect("Web selector")
                    .selectors
                    .finish(reference, None, now);
            }
            Ok(None)
        }
    }
}
