use super::*;
use wire::{
    control_selector_page_result::Outcome as Page, control_source_lookup_result::Outcome as Lookup,
};

pub(super) const RESTART: Duration = Duration::from_secs(1);

/// At most one correlated packet per walk. A timed-out continuation
/// restarts at the head, never at an offset in a different cut.
#[derive(Debug)]
pub(super) enum Walk {
    Due(Option<Duration>),
    Pending { request: u64, retry: Retry },
}

impl Walk {
    pub(super) fn deadline(&self) -> Option<Duration> {
        match self {
            Self::Due(at) => *at,
            Self::Pending { retry, .. } => retry.deadline,
        }
    }

    pub(super) fn expects(&self, id: u64) -> bool {
        matches!(self, Self::Pending { request, retry } if *request == id && retry.attempts != 0)
    }

    pub(super) fn prepare(
        serial: &mut u64,
        now: Duration,
        encode: impl FnOnce(u64) -> Result<Vec<u8>, datagram::Error>,
    ) -> Result<Self, Error> {
        let request = next_serial(serial)?;
        let bytes = encode(request).map_err(Error::Codec)?;
        Ok(Self::Pending {
            request,
            retry: Retry::new(bytes, now),
        })
    }

    pub(super) fn poll(
        &mut self,
        serial: &mut u64,
        now: Duration,
        encode: impl FnOnce(u64, bool) -> Result<Vec<u8>, datagram::Error>,
    ) -> Result<Vec<u8>, Error> {
        let restart = matches!(self, Self::Pending { retry, .. } if retry.fast_exhausted());
        if restart || matches!(self, Self::Due(_)) {
            *self = Self::prepare(serial, now, |id| encode(id, restart))?;
        }
        match self {
            Self::Pending { retry, .. } => Ok(retry.offer(now, RESTART)),
            Self::Due(_) => Err(Error::Capacity),
        }
    }
}

#[derive(Default, Debug)]
pub(crate) struct Sources {
    grant: u64,
    paused: bool,
    entries: BTreeMap<u64, Source>,
}

#[derive(Debug)]
struct Source {
    walk: Walk,
    query: Query,
}

#[derive(Debug)]
enum Query {
    Literal {
        address: wire::LogicalSourceAddress,
        resolved: Option<Box<Lookup>>,
    },
    Selector {
        revision: u64,
        cut: u64,
        offset: u32,
        completed: u64,
    },
}

impl Source {
    fn reset(&mut self, due: Option<Duration>) {
        self.walk = Walk::Due(due);
        if let Query::Selector { cut, offset, .. } = &mut self.query {
            *cut = 0;
            *offset = 0;
        }
    }
}

impl ResourceControl {
    pub(crate) fn reconcile_lookups(
        &mut self,
        mut wanted: Vec<wire::LogicalSourceAddress>,
        now: Duration,
    ) -> Result<(), Error> {
        let Some(grant) = self.catalog_scope else {
            self.sources.pause();
            return Ok(());
        };
        if wanted.len() > MAX_RESOURCES {
            return Err(Error::Capacity);
        }
        self.sources.authorize(grant.get(), now);
        self.sources.entries.retain(|_, read| {
            let Query::Literal { address, .. } = &read.query else {
                return false;
            };
            let Some(index) = wanted.iter().position(|name| name == address) else {
                return false;
            };
            wanted.swap_remove(index);
            true
        });
        for name in wanted {
            self.sources
                .lookup(next_serial(&mut self.read_serial)?, name, now);
        }
        Ok(())
    }
}

impl Sources {
    pub(crate) fn pause(&mut self) {
        self.paused = true;
    }

    pub(crate) fn authorize(&mut self, grant: u64, now: Duration) -> Vec<(u64, u64)> {
        let resumed = std::mem::take(&mut self.paused);
        if self.grant == grant {
            if resumed {
                for read in self.entries.values_mut() {
                    read.reset(Some(now));
                }
            }
            return Vec::new();
        }
        self.grant = grant;
        self.entries
            .iter_mut()
            .filter_map(|(&reference, read)| {
                read.reset(Some(now));
                match &mut read.query {
                    Query::Selector {
                        revision,
                        completed,
                        ..
                    } => {
                        *completed = 0;
                        Some((reference, *revision))
                    }
                    Query::Literal { resolved, .. } => {
                        *resolved = None;
                        None
                    }
                }
            })
            .collect()
    }

    pub(crate) fn recheck(&mut self, reference: u64, now: Duration) {
        if let Some(read) = self.entries.get_mut(&reference) {
            read.reset(Some(now));
        }
    }

    pub(crate) fn lookup(
        &mut self,
        reference: u64,
        address: wire::LogicalSourceAddress,
        now: Duration,
    ) {
        self.entries.insert(
            reference,
            Source {
                walk: Walk::Due(Some(now)),
                query: Query::Literal {
                    address,
                    resolved: None,
                },
            },
        );
    }

    pub(crate) fn selector(&mut self, reference: u64, revision: u64, now: Duration) {
        self.entries.insert(
            reference,
            Source {
                walk: Walk::Due(Some(now)),
                query: Query::Selector {
                    revision,
                    cut: 0,
                    offset: 0,
                    completed: 0,
                },
            },
        );
    }

    pub(crate) fn remove(&mut self, reference: u64) {
        self.entries.remove(&reference);
    }

    pub(super) fn next(&self) -> Option<(Duration, u64)> {
        if self.paused || self.grant == 0 {
            return None;
        }
        self.entries
            .iter()
            .filter_map(|(&id, read)| Some((read.walk.deadline()?, id)))
            .min()
    }

    pub(super) fn poll(
        &mut self,
        resource: u64,
        now: Duration,
        budget: usize,
        serial: &mut u64,
    ) -> Result<Vec<u8>, Error> {
        let read = self.entries.get_mut(&resource).ok_or(Error::Capacity)?;
        let grant_revision = self.grant;
        read.walk
            .poll(serial, now, |request, restart| match &mut read.query {
                Query::Literal { address, .. } => datagram::encode_source_lookup_request(
                    &wire::ControlSourceLookupRequest {
                        request,
                        source: Some(address.clone()),
                        grant_revision,
                    },
                    budget,
                ),
                Query::Selector {
                    revision,
                    cut,
                    offset,
                    ..
                } => {
                    if restart {
                        *cut = 0;
                        *offset = 0;
                    }
                    datagram::encode_selector_page_request(
                        &wire::ControlSelectorPageRequest {
                            request,
                            grant_revision,
                            resource,
                            revision: *revision,
                            cut: *cut,
                            offset: *offset,
                        },
                        budget,
                    )
                }
            })
    }

    fn pending(&mut self, grant: u64, request: u64) -> Option<(u64, &mut Source)> {
        if self.paused || grant != self.grant {
            return None;
        }
        self.entries
            .iter_mut()
            .find_map(|(&id, source)| source.walk.expects(request).then_some((id, source)))
    }

    pub(crate) fn receive_lookup(
        &mut self,
        result: wire::ControlSourceLookupResult,
        now: Duration,
    ) -> Option<(u64, Lookup)> {
        let (reference, read) = self.pending(result.grant_revision, result.request)?;
        let Query::Literal { address, .. } = &read.query else {
            return None;
        };
        let outcome = result.outcome?;
        if let Lookup::Track(track) = &outcome
            && !wire::validation::matches_source_address(track, address)
        {
            return None;
        }
        read.reset(now.checked_add(DISCOVERY_RECHECK));
        Some((reference, outcome))
    }

    pub(super) fn observe(
        &mut self,
        result: wire::ControlSourceLookupResult,
        now: Duration,
    ) -> Option<Update> {
        let (reference, outcome) = self.receive_lookup(result, now)?;
        let Query::Literal { resolved, .. } = &mut self.entries.get_mut(&reference)?.query else {
            return None;
        };
        if resolved.as_deref() == Some(&outcome) {
            return None;
        }
        *resolved = Some(Box::new(outcome));
        Some(Update::Source)
    }

    pub(crate) fn resolved(&self, address: &wire::LogicalSourceAddress) -> Option<&wire::Track> {
        if self.paused {
            return None;
        }
        self.entries.values().find_map(|read| match &read.query {
            Query::Literal {
                address: name,
                resolved,
            } if address == name => match resolved.as_deref() {
                Some(Lookup::Track(track)) => Some(track),
                _ => None,
            },
            _ => None,
        })
    }

    pub(crate) fn receive_selector(
        &mut self,
        result: wire::ControlSelectorPageResult,
        now: Duration,
    ) -> Option<(u64, u64, Page)> {
        let (reference, read) = self.pending(result.grant_revision, result.request)?;
        let Query::Selector {
            revision,
            cut,
            offset,
            completed,
        } = &mut read.query
        else {
            return None;
        };
        let revision = *revision;
        let outcome = result.outcome?;
        match &outcome {
            Page::Page(page) => {
                if page.offset != *offset || (*cut != 0 && *cut != page.cut) {
                    return None;
                }
                if page.cut <= *completed {
                    read.reset(now.checked_add(DISCOVERY_RECHECK));
                    return None;
                }
                *offset = offset.checked_add(u32::try_from(page.matches.len()).ok()?)?;
                *cut = page.cut;
                read.walk = Walk::Due(Some(now));
            }
            Page::Restart(_) | Page::Pending(_) | Page::Refused(_) => {
                if matches!(outcome, Page::Refused(_)) {
                    *completed = 0;
                }
                read.reset(now.checked_add(DISCOVERY_RECHECK));
            }
        }
        Some((reference, revision, outcome))
    }

    pub(crate) fn finish(&mut self, reference: u64, complete: Option<u64>, now: Duration) {
        if let Some(read) = self.entries.get_mut(&reference) {
            if let Some(cut) = complete
                && let Query::Selector { completed, .. } = &mut read.query
            {
                *completed = cut;
            }
            read.reset(now.checked_add(DISCOVERY_RECHECK));
        }
    }
}
