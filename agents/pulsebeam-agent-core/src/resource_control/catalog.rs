use super::{
    Error,
    read::{RESTART, Walk},
};
use pulsebeam_core::grants::{DiscoverScope, TrackKind};
use pulsebeam_proto::state::{
    ControlCatalogPage, ControlCatalogRecord, ControlCatalogRequest, ControlCatalogResult, Failure,
    FailureCode, control_catalog_page::Progress, control_catalog_result::Outcome, datagram,
};
use pulsebeam_proto::state::{control_catalog_record::Value, track};
use std::time::Duration;

const RECHECK: Duration = Duration::from_secs(15);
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
    walk: Walk,
    query: u64,
    cursor: Vec<u8>,
}

impl Query {
    pub(super) fn new(start: Option<Duration>) -> Self {
        Self {
            completed: None,
            hidden: None,
            stale: false,
            collecting: None,
            pages: 0,
            walk: Walk::Due(start),
            query: 0,
            cursor: Vec::new(),
        }
    }

    pub(super) fn reset(&mut self, start: Option<Duration>, clear: bool) {
        if clear {
            self.completed = None;
        }
        self.stale = self.completed.is_some();
        self.collecting = None;
        self.pages = 0;
        self.walk = Walk::Due(start);
        self.cursor.clear();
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
        if let Walk::Due(Some(start)) = &mut self.walk {
            *start = (*start).min(now.saturating_add(RESTART));
        }
    }

    pub(super) fn deadline(&self) -> Option<Duration> {
        self.walk.deadline()
    }

    pub(super) fn poll(
        &mut self,
        room: &str,
        now: Duration,
        budget: usize,
        serial: &mut u64,
    ) -> Result<Vec<u8>, Error> {
        self.walk.poll(serial, now, |request, _| {
            self.query = request;
            self.collecting = None;
            self.pages = 0;
            self.cursor.clear();
            self.stale = self.completed.is_some();
            datagram::encode_catalog_request(
                &ControlCatalogRequest {
                    query: request,
                    request,
                    room: room.to_owned(),
                    cursor: Vec::new(),
                },
                budget,
            )
        })
    }

    pub(super) fn expects(&self, room: &str, result: &ControlCatalogResult) -> bool {
        if matches!(&result.outcome, Some(Outcome::Page(page)) if page.room != room) {
            return false;
        }
        self.query == result.query && self.walk.expects(result.request)
    }

    pub(super) fn apply(
        &mut self,
        room: &str,
        result: ControlCatalogResult,
        now: Duration,
        budget: usize,
        serial: &mut u64,
    ) -> Option<CatalogProblem> {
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
            Outcome::Page(page) => self.apply_page(room, page, now, budget, serial),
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
            Some(Progress::CoverageUnavailable(_)) => {
                self.reset(now.checked_add(RESTART), true);
                self.collecting = Some(CatalogView {
                    view_revision: page.view_revision,
                    records: Vec::new(),
                });
            }
            Some(Progress::Complete(_)) => {
                let mut view = self.collecting.take().unwrap_or_else(|| CatalogView {
                    view_revision: page.view_revision,
                    records: Vec::new(),
                });
                view.records.extend(page.records);
                self.reset(now.checked_add(super::DISCOVERY_RECHECK), false);
                self.completed = Some(view);
                self.stale = false;
            }
            Some(Progress::NextCursor(cursor)) => {
                if cursor == self.cursor {
                    return Some(CatalogProblem::InvalidCut);
                }
                if self.pages >= MAX_PAGES {
                    return Some(CatalogProblem::Capacity);
                }
                match Walk::prepare(serial, now, |request| {
                    datagram::encode_catalog_request(
                        &ControlCatalogRequest {
                            query: self.query,
                            request,
                            room: room.to_owned(),
                            cursor: cursor.clone(),
                        },
                        budget,
                    )
                }) {
                    Ok(next) => self.walk = next,
                    Err(Error::Codec(error)) => return Some(CatalogProblem::Codec(error)),
                    Err(_) => return Some(CatalogProblem::Capacity),
                }
                self.cursor = cursor;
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
