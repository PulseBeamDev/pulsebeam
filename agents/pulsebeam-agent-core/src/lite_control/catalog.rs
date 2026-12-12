use super::{Error, Retry, next_serial};
use pulsebeam_core::grants::{DiscoverScope, TrackKind};
use pulsebeam_proto::state::{
    ControlCatalogPage, ControlCatalogRecord, ControlCatalogRequest, ControlCatalogResult, Failure,
    FailureCode, control_catalog_page::Progress, control_catalog_result::Outcome, datagram,
};
use pulsebeam_proto::state::{control_catalog_record::Value, track};
use std::time::Duration;

const RECHECK: Duration = Duration::from_secs(15);
const RESTART: Duration = Duration::from_secs(1);
// Bound both stored rows and work, even for a scan returning only empty pages.
pub(super) const MAX_PAGES: usize = 64;

/// Whole rows from one exact query and view revision, never a merge of cuts.
#[derive(Debug, PartialEq)]
pub struct CatalogView {
    pub view_revision: u64,
    pub records: Vec<ControlCatalogRecord>,
}

#[derive(Debug)]
pub struct CatalogSnapshot<'a> {
    /// The last complete cut under the current verified scope.
    pub completed: Option<&'a CatalogView>,
    pub stale: bool,
    /// Fresh rows from only the current, incomplete cut. They can revalidate
    /// individual rows, but cannot establish absence. Do not merge these two
    /// views into a placement snapshot.
    pub collecting: Option<&'a CatalogView>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CatalogProblem {
    Rejected(Failure),
    InvalidCut,
    Capacity,
    Codec(datagram::Error),
}

#[derive(Debug)]
pub(super) struct Query {
    completed: Option<CatalogView>,
    hidden: Option<CatalogView>,
    stale: bool,
    collecting: Option<CatalogView>,
    pages: usize,
    start: Option<Duration>,
    pending: Option<Request>,
}

#[derive(Debug)]
struct Request {
    query: u64,
    request: u64,
    cursor: Vec<u8>,
    retry: Retry,
}

impl Query {
    pub(super) fn new(start: Option<Duration>) -> Self {
        Self {
            completed: None,
            hidden: None,
            stale: false,
            collecting: None,
            pages: 0,
            start,
            pending: None,
        }
    }

    pub(super) fn reset(&mut self, start: Option<Duration>, clear: bool) {
        if clear {
            self.completed = None;
        }
        self.stale = self.completed.is_some();
        self.collecting = None;
        self.pages = 0;
        self.start = start;
        self.pending = None;
    }

    pub(super) fn conceal(&mut self) {
        let mut view = self.completed.take();
        if let Some(collecting) = self.collecting.take() {
            if let Some(old) = &mut view {
                for row in collecting.records {
                    if let Some(previous) = old
                        .records
                        .iter_mut()
                        .find(|previous| same_row(previous, &row))
                    {
                        *previous = row;
                    } else if old.records.len() < MAX_PAGES * datagram::MAX_CATALOG_ROWS {
                        old.records.push(row);
                    }
                }
            } else {
                view = Some(collecting);
            }
        }
        if view.is_some() {
            self.hidden = view;
        }
        self.reset(None, true);
    }

    pub(super) fn disclose(&mut self, start: Option<Duration>, scope: Option<&DiscoverScope>) {
        self.reset(start, true);
        if let Some((mut view, scope)) = self.hidden.take().zip(scope) {
            view.records.retain(|row| match &row.value {
                Some(Value::Participant(row)) => {
                    scope.allows_presence(&row.room_id, &row.participant_id)
                }
                Some(Value::Track(row)) => {
                    let kind = match row.kind {
                        Some(track::Kind::Audio(_)) => TrackKind::Audio,
                        Some(track::Kind::Video(_)) => TrackKind::Video,
                        Some(track::Kind::Data(_)) => TrackKind::Data,
                        None => return false,
                    };
                    scope.allows_track(&row.room_id, &row.participant_id, kind, &row.track_id)
                }
                None => false,
            });
            if !view.records.is_empty() {
                self.completed = Some(view);
                self.stale = true;
            }
        }
    }

    pub(super) fn snapshot(&self) -> CatalogSnapshot<'_> {
        CatalogSnapshot {
            completed: self.completed.as_ref(),
            stale: self.stale,
            collecting: self.collecting.as_ref(),
        }
    }

    pub(super) fn hint(&mut self, now: Duration) {
        if self.pending.is_none()
            && let Some(start) = &mut self.start
        {
            *start = (*start).min(now.saturating_add(RESTART));
        }
    }

    pub(super) fn deadline(&self) -> Option<Duration> {
        self.pending
            .as_ref()
            .and_then(|request| request.retry.deadline)
            .or(self.start)
    }

    pub(super) fn poll(
        &mut self,
        room: &str,
        now: Duration,
        budget: usize,
        serial: &mut u64,
    ) -> Result<Vec<u8>, Error> {
        if let Some(request) = &mut self.pending
            && !request.retry.fast_exhausted()
        {
            return Ok(request.retry.offer(now, RESTART));
        }
        // On timeout or periodic recheck discard the pending cut, including
        // every continuation. The next offer is a new query from page one.
        self.reset(None, false);
        let id = next_serial(serial)?;
        let mut request = Request::new(id, id, room, Vec::new(), now, budget)?;
        let payload = request.retry.offer(now, RESTART);
        self.pending = Some(request);
        Ok(payload)
    }

    pub(super) fn expects(&self, room: &str, result: &ControlCatalogResult) -> bool {
        if matches!(&result.outcome, Some(Outcome::Page(page)) if page.room != room) {
            return false;
        }
        self.pending.as_ref().is_some_and(|request| {
            request.query == result.query
                && request.request == result.request
                && request.retry.attempts != 0
        })
    }

    pub(super) fn apply(
        &mut self,
        room: &str,
        result: ControlCatalogResult,
        now: Duration,
        budget: usize,
        serial: &mut u64,
    ) -> Option<CatalogProblem> {
        let request = self.pending.take()?;
        let problem = match result.outcome? {
            Outcome::Failure(failure) => {
                let code = failure.code();
                let delay = if code == FailureCode::ResourceGone {
                    RESTART
                } else {
                    RECHECK
                };
                self.reset(
                    now.checked_add(delay),
                    code == FailureCode::PermissionDenied,
                );
                return Some(CatalogProblem::Rejected(failure));
            }
            Outcome::Page(page) => self.apply_page(room, request, page, now, budget, serial),
        };
        if let Some(problem) = &problem {
            let delay = if *problem == CatalogProblem::InvalidCut {
                RESTART
            } else {
                RECHECK
            };
            self.reset(now.checked_add(delay), false);
        }
        problem
    }

    fn apply_page(
        &mut self,
        room: &str,
        request: Request,
        page: ControlCatalogPage,
        now: Duration,
        budget: usize,
        serial: &mut u64,
    ) -> Option<CatalogProblem> {
        if self
            .collecting
            .as_ref()
            .is_some_and(|view| view.view_revision != page.view_revision)
        {
            return Some(CatalogProblem::InvalidCut);
        }
        self.pages = self.pages.saturating_add(1);
        match page.progress {
            Some(Progress::Complete(_)) => {
                let mut view = self.collecting.take().unwrap_or_else(|| CatalogView {
                    view_revision: page.view_revision,
                    records: Vec::new(),
                });
                view.records.extend(page.records);
                // A quiet watcher has no resource hints. Recheck single pages like
                // literal lookups, but keep full traversals on the slower cadence.
                let delay = if self.pages == 1 {
                    super::DISCOVERY_RECHECK
                } else {
                    RECHECK
                };
                self.reset(now.checked_add(delay), false);
                self.completed = Some(view);
                self.stale = false;
            }
            Some(Progress::NextCursor(cursor)) => {
                if cursor == request.cursor {
                    return Some(CatalogProblem::InvalidCut);
                }
                if self.pages >= MAX_PAGES {
                    return Some(CatalogProblem::Capacity);
                }
                let Ok(id) = next_serial(serial) else {
                    return Some(CatalogProblem::Capacity);
                };
                match Request::new(request.query, id, room, cursor, now, budget) {
                    Ok(next) => self.pending = Some(next),
                    Err(Error::Codec(error)) => return Some(CatalogProblem::Codec(error)),
                    Err(_) => return Some(CatalogProblem::InvalidCut),
                }
                self.collecting
                    .get_or_insert_with(|| CatalogView {
                        view_revision: page.view_revision,
                        records: Vec::new(),
                    })
                    .records
                    .extend(page.records);
            }
            None => return Some(CatalogProblem::InvalidCut),
        }
        None
    }
}

fn same_row(a: &ControlCatalogRecord, b: &ControlCatalogRecord) -> bool {
    match (&a.value, &b.value) {
        (Some(Value::Participant(a)), Some(Value::Participant(b))) => {
            a.participant_id == b.participant_id
        }
        (Some(Value::Track(a)), Some(Value::Track(b))) => a.publication_id == b.publication_id,
        _ => false,
    }
}

impl Request {
    fn new(
        query: u64,
        request: u64,
        room: &str,
        cursor: Vec<u8>,
        now: Duration,
        budget: usize,
    ) -> Result<Self, Error> {
        let wire = ControlCatalogRequest {
            query,
            request,
            room: room.to_owned(),
            cursor,
        };
        let bytes = datagram::encode_catalog_request(&wire, budget).map_err(Error::Codec)?;
        Ok(Self {
            query,
            request,
            cursor: wire.cursor,
            retry: Retry::new(bytes, now),
        })
    }
}
