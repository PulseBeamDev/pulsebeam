use super::*;
use wire::{
    control_catalog_page::{Complete, Progress},
    control_catalog_record::Value,
    control_catalog_result::Outcome,
    datagram::{MAX_CATALOG_ROWS, MAX_CONTROL_BYTES},
};

const QUERY_SLOTS: usize = 8;

pub(super) struct Query {
    pub(super) request: wire::ControlCatalogRequest,
    pub(super) started: Instant,
    pub(super) row_offset: usize,
    work_left: usize,
    advanced: bool,
    reply: Option<(Instant, Outcome)>,
    resend: bool,
}

pub(super) enum Scan {
    Wait,
    Refill,
    Page(Option<Position>),
}

impl Query {
    pub(super) fn expired(&self, now: Instant) -> bool {
        self.reply
            .as_ref()
            .is_some_and(|(sent, _)| now.duration_since(*sent) >= CURSOR_LIFETIME)
    }

    pub(super) fn idle(&self) -> bool {
        self.reply.is_some() && !self.resend
    }

    fn can_continue(&self, request: &wire::ControlCatalogRequest) -> bool {
        self.request.room == request.room
            && matches!(&self.reply, Some((_, Outcome::Page(page)))
                if matches!(&page.progress, Some(Progress::NextCursor(cursor)) if *cursor == request.cursor))
    }

    pub(super) fn replay(
        &mut self,
        controller: &ControllerActor,
        now: Instant,
        local: &owner::RoomQuery<'_>,
        cut: Option<&CatalogCut>,
        fresh_until: Option<Instant>,
    ) -> Option<Outcome> {
        let (_, reply) = self.reply.as_mut()?;
        let scope = local.scope();
        if matches!(reply, Outcome::Page(_))
            && !cut.is_some_and(|cut| {
                cut.authorization == scope.authorization
                    && cut.coverage.local == local.revision()
                    && fresh_until.is_none_or(|until| now < until)
                    && declarations_match(controller, cut, scope.room, now)
            })
        {
            *reply = failure(wire::FailureCode::ResourceGone);
        }
        self.resend = false;
        Some(reply.clone())
    }

    pub(super) fn scan(
        &mut self,
        build: &mut Build,
        responders: &responders::Responders<'_>,
        candidates: &mut usize,
        view_revision: u64,
    ) -> Result<Scan, wire::FailureCode> {
        let cost = responders.scan_cost();
        while self.work_left >= cost && *candidates >= cost {
            self.work_left = self.work_left.saturating_sub(cost);
            *candidates = candidates.saturating_sub(cost);
            let owner::Candidate { canonical, entry } =
                match responders.next(build.scanned.as_deref())? {
                    responders::ReadStep::Exhausted if build.row_offset == 0 => {
                        return Ok(Scan::Page(None));
                    }
                    responders::ReadStep::Exhausted => return Err(wire::FailureCode::ResourceGone),
                    responders::ReadStep::Refill => return Ok(Scan::Refill),
                    responders::ReadStep::Row(row) => row,
                };
            let offset = build.row_offset;
            if let Some(entry) = entry {
                let Some(participant) = entry.participant else {
                    return Err(wire::FailureCode::InternalFailure);
                };
                if offset > entry.tracks.len() {
                    return Err(wire::FailureCode::ResourceGone);
                }
                let rows = std::iter::once(Value::Participant(participant))
                    .chain(entry.tracks.into_iter().map(Value::Track));
                for (index, value) in rows.enumerate().skip(offset) {
                    if !push_row(&self.request, view_revision, &mut build.lite_rows, value)? {
                        if build.lite_rows.is_empty() {
                            return Err(wire::FailureCode::CapacityExceeded);
                        }
                        // A continuation may resume within a participant, never within a row.
                        build.row_offset = index;
                        return Ok(Scan::Page(Some(build.position(view_revision))));
                    }
                }
            } else if offset != 0 {
                return Err(wire::FailureCode::ResourceGone);
            }
            build.row_offset = 0;
            build.scanned = Some(canonical);
            self.advanced = true;
        }
        if self.work_left < cost {
            return if self.advanced {
                Ok(Scan::Page(Some(build.position(view_revision))))
            } else {
                Err(wire::FailureCode::InternalFailure)
            };
        }
        Ok(Scan::Wait)
    }
}

impl Build {
    fn position(&self, view_revision: u64) -> Position {
        Position {
            after: self.scanned.clone(),
            rows: self.row_offset,
            view_revision,
        }
    }
}

fn push_row(
    request: &wire::ControlCatalogRequest,
    view_revision: u64,
    records: &mut Vec<wire::ControlCatalogRecord>,
    value: Value,
) -> Result<bool, wire::FailureCode> {
    if records.len() == MAX_CATALOG_ROWS {
        return Ok(false);
    }
    let valid = match &value {
        Value::Participant(row) => {
            row.room_id == request.room && wire::validation::validate_participant(row).is_ok()
        }
        Value::Track(row) => {
            row.room_id == request.room && wire::validation::validate_track(row).is_ok()
        }
    };
    if !valid {
        return Err(wire::FailureCode::InternalFailure);
    }
    records.push(wire::ControlCatalogRecord { value: Some(value) });
    // Reserve room for a real opaque cursor before admitting the whole row.
    let mut result = response(
        request,
        Outcome::Page(wire::ControlCatalogPage {
            room: request.room.clone(),
            view_revision,
            records: std::mem::take(records),
            progress: Some(Progress::NextCursor(vec![0; size_of::<Token>()])),
        }),
    );
    let fits = result.encoded_len() <= MAX_CONTROL_BYTES;
    if let Some(Outcome::Page(page)) = result.outcome.as_mut() {
        *records = std::mem::take(&mut page.records);
    }
    if !fits {
        records.pop();
    }
    Ok(fits)
}

fn response(request: &wire::ControlCatalogRequest, outcome: Outcome) -> wire::ControlCatalogResult {
    wire::ControlCatalogResult {
        query: request.query,
        request: request.request,
        outcome: Some(outcome),
    }
}

pub(super) fn failure(code: wire::FailureCode) -> Outcome {
    Outcome::Failure(wire::Failure {
        code: code.into(),
        diagnostic: String::new(),
    })
}

pub(super) fn send(
    controller: &mut ControllerActor,
    connection: ConnectionId,
    request: &wire::ControlCatalogRequest,
    outcome: Outcome,
) {
    let result = response(request, outcome);
    if let Some(native) = controller.native_connections.get(&connection)
        && native.handler.output_lite_catalog(&result)
        && native.handler.handoff.wake_endpoint()
    {
        controller.wake_native_endpoint(connection);
    }
}

pub(super) fn settle(
    controller: &mut ControllerActor,
    key: WatchKey,
    watch: &mut Watch,
    outcome: Outcome,
    now: Instant,
) {
    let Some(lite) = &mut watch.lite else {
        return;
    };
    lite.reply = Some((now, outcome.clone()));
    lite.resend = false;
    watch.build = None;
    watch.interest = None;
    watch.remote = None;
    watch.prior = None;
    send(controller, key.0, &lite.request, outcome);
}

impl CatalogRuntime {
    pub(in crate::control::controller) fn query(
        &mut self,
        connection: ConnectionId,
        participant: ParticipantId,
        request: &wire::ControlCatalogRequest,
    ) -> Result<(), wire::FailureCode> {
        let key = (connection, request.request);
        if let Some(watch) = self.watches.get_mut(&key) {
            let lite = watch
                .lite
                .as_mut()
                .filter(|lite| &lite.request == request)
                .ok_or(wire::FailureCode::InvalidConfiguration)?;
            lite.resend = lite.reply.is_some();
        } else {
            let slots = self.watches.range((connection, 0)..=(connection, u64::MAX));
            let prior = slots.clone().find_map(|(key, watch)| {
                let lite = watch
                    .lite
                    .as_ref()
                    .filter(|lite| lite.request.query == request.query)?;
                Some((*key, lite))
            });
            if let Some((key, prior)) = prior {
                if !prior.can_continue(request) {
                    return Err(wire::FailureCode::ResourceGone);
                }
                // Keep only the retry state for the one current page in a query.
                self.watches.remove(&key);
            } else if slots.clone().count() >= QUERY_SLOTS {
                let evict = slots
                    .filter_map(|(key, watch)| {
                        let (at, _) = watch.lite.as_ref()?.reply.as_ref()?;
                        Some((*at, *key))
                    })
                    .min()
                    .ok_or(wire::FailureCode::CapacityExceeded)?
                    .1;
                self.watches.remove(&evict);
            }
            let mut watch = Watch::new(
                participant,
                wire::CatalogPageRequest {
                    watch_id: request.request,
                    room: request.room.clone(),
                    participant_limit: 0,
                    cursor: request.cursor.clone(),
                },
            );
            watch.lite = Some(Query {
                request: request.clone(),
                started: Instant::now(),
                row_offset: 0,
                work_left: CANDIDATE_WORK,
                advanced: false,
                reply: None,
                resend: false,
            });
            self.watches.insert(key, watch);
        }
        self.active = true;
        self.again = true;
        Ok(())
    }

    pub(super) fn finish_lite(
        &mut self,
        controller: &mut ControllerActor,
        key: WatchKey,
        watch: &mut Watch,
        next: Option<Position>,
        now: Instant,
    ) -> Result<(), wire::FailureCode> {
        let progress = if let Some(position) = next {
            let scope = watch
                .scope
                .clone()
                .ok_or(wire::FailureCode::InternalFailure)?;
            let cut = watch
                .cut
                .clone()
                .ok_or(wire::FailureCode::InternalFailure)?;
            let token =
                self.cursors
                    .issue(scope, cut, position, now, &mut controller.ownership_entropy)?;
            Progress::NextCursor(token.to_vec())
        } else {
            Progress::Complete(Complete {})
        };
        let build = watch
            .build
            .take()
            .ok_or(wire::FailureCode::InternalFailure)?;
        let outcome = Outcome::Page(wire::ControlCatalogPage {
            room: watch.request.room.clone(),
            view_revision: watch.revision,
            records: build.lite_rows,
            progress: Some(progress),
        });
        self.regional.remove(&key);
        settle(controller, key, watch, outcome, now);
        Ok(())
    }
}
