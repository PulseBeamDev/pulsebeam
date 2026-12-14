use super::*;
use crate::control::native::page::push_row;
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
    work_left: usize,
    pub(super) resume: Option<cursor::Resume>,
    finished: bool,
}

pub(super) enum Scan {
    Wait,
    Refill,
    Page { more: bool },
}

impl Query {
    pub(super) fn finished(&self) -> bool {
        self.finished
    }

    pub(super) fn start(&self, serial: &mut u64) -> Result<Build, wire::FailureCode> {
        let position = if let Some(resume) = &self.resume {
            resume.position.clone()
        } else {
            *serial = serial
                .checked_add(1)
                .ok_or(wire::FailureCode::CapacityExceeded)?;
            Position {
                after: None,
                rows: 0,
                view_revision: *serial,
            }
        };
        // Reserve the largest cursor once, before measuring any rows.
        let result = response(
            &self.request,
            Outcome::Page(wire::ControlCatalogPage {
                room: self.request.room.clone(),
                view_revision: position.view_revision,
                records: Vec::new(),
                progress: Some(Progress::NextCursor(vec![0; cursor::MAX_BYTES])),
            }),
        );
        Ok(Build { position, result })
    }

    pub(super) fn scan(
        &mut self,
        build: &mut Build,
        responders: &responders::Responders<'_>,
        candidates: &mut usize,
    ) -> Result<Scan, wire::FailureCode> {
        let cost = responders.scan_cost();
        while self.work_left >= cost && *candidates >= cost {
            self.work_left = self.work_left.saturating_sub(cost);
            *candidates = candidates.saturating_sub(cost);
            let owner::Candidate { canonical, entry } =
                match responders.next(build.position.after.as_deref())? {
                    responders::ReadStep::Exhausted if build.position.rows == 0 => {
                        return Ok(Scan::Page { more: false });
                    }
                    responders::ReadStep::Exhausted => return Err(wire::FailureCode::ResourceGone),
                    responders::ReadStep::Refill => return Ok(Scan::Refill),
                    responders::ReadStep::Row(row) => row,
                };
            let offset = build.position.rows;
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
                    if !push_row(
                        &mut build.result,
                        |reply| match &mut reply.outcome {
                            Some(Outcome::Page(page)) => Some(&mut page.records),
                            _ => None,
                        },
                        wire::ControlCatalogRecord { value: Some(value) },
                        MAX_CATALOG_ROWS,
                        MAX_CONTROL_BYTES,
                    )? {
                        build.position.rows = index;
                        return Ok(Scan::Page { more: true });
                    }
                }
            } else if offset != 0 {
                return Err(wire::FailureCode::ResourceGone);
            }
            build.position.rows = 0;
            build.position.after = Some(canonical);
        }
        if self.work_left < cost {
            return if self.work_left < CANDIDATE_WORK {
                Ok(Scan::Page { more: true })
            } else {
                Err(wire::FailureCode::InternalFailure)
            };
        }
        Ok(Scan::Wait)
    }
}

fn response(request: &wire::ControlCatalogRequest, outcome: Outcome) -> wire::ControlCatalogResult {
    wire::ControlCatalogResult {
        query: request.query,
        request: request.request,
        outcome: Some(outcome),
    }
}

pub(super) fn reject(
    controller: &mut ControllerActor,
    connection: ConnectionId,
    request: &wire::ControlCatalogRequest,
    code: wire::FailureCode,
) {
    let outcome = Outcome::Failure(crate::control::native::failure(code));
    send_result(controller, connection, response(request, outcome));
}

fn send_result(
    controller: &mut ControllerActor,
    connection: ConnectionId,
    result: wire::ControlCatalogResult,
) {
    if let Some(native) = controller.native_connections.get(&connection)
        && native.handler.output_catalog_page(&result)
        && native.handler.handoff.wake_endpoint()
    {
        controller.wake_native_endpoint(connection);
    }
}

impl CatalogRuntime {
    pub(in crate::control::controller) fn query(
        &mut self,
        connection: ConnectionId,
        participant: ParticipantId,
        request: &wire::ControlCatalogRequest,
    ) -> Result<(), wire::FailureCode> {
        let key = (connection, request.request);
        if let Some(watch) = self.watches.get(&key) {
            if watch.participant != participant || &watch.page.request != request {
                return Err(wire::FailureCode::InvalidConfiguration);
            }
        } else {
            if self
                .watches
                .range((connection, 0)..=(connection, u64::MAX))
                .count()
                >= QUERY_SLOTS
            {
                return Err(wire::FailureCode::CapacityExceeded);
            }
            let watch = Watch::new(
                participant,
                Query {
                    request: request.clone(),
                    started: Instant::now(),
                    work_left: CANDIDATE_WORK,
                    resume: None,
                    finished: false,
                },
            );
            self.watches.insert(key, watch);
        }
        self.active = true;
        self.again = true;
        Ok(())
    }

    pub(super) fn coverage_unavailable(
        &mut self,
        controller: &mut ControllerActor,
        key: WatchKey,
        watch: &mut Watch,
    ) -> Result<(), wire::FailureCode> {
        let empty = watch.page.start(&mut self.view_serial)?;
        watch.build = None;
        self.send_page(
            controller,
            key,
            watch,
            empty.result,
            Progress::CoverageUnavailable(wire::control_catalog_page::CoverageUnavailable {}),
        )
    }

    pub(super) fn finish_page(
        &mut self,
        controller: &mut ControllerActor,
        key: WatchKey,
        watch: &mut Watch,
        more: bool,
        now: Instant,
    ) -> Result<(), wire::FailureCode> {
        let Build { position, result } = watch
            .build
            .take()
            .ok_or(wire::FailureCode::InternalFailure)?;
        let progress = if more {
            let scope = watch
                .scope
                .as_ref()
                .ok_or(wire::FailureCode::InternalFailure)?;
            let cut = watch
                .cut
                .as_ref()
                .ok_or(wire::FailureCode::InternalFailure)?;
            if self.page_cursors.is_none() {
                self.page_cursors =
                    Some(cursor::Codec::new(now, &mut controller.ownership_entropy)?);
            }
            let cursors = self
                .page_cursors
                .as_mut()
                .ok_or(wire::FailureCode::InternalFailure)?;
            Progress::NextCursor(cursors.issue(scope, cut, &position, now)?)
        } else {
            Progress::Complete(Complete {})
        };
        self.send_page(controller, key, watch, result, progress)
    }

    fn send_page(
        &mut self,
        controller: &mut ControllerActor,
        key: WatchKey,
        watch: &mut Watch,
        mut result: wire::ControlCatalogResult,
        progress: Progress,
    ) -> Result<(), wire::FailureCode> {
        let Some(Outcome::Page(page)) = &mut result.outcome else {
            return Err(wire::FailureCode::InternalFailure);
        };
        page.progress = Some(progress);
        self.regional.remove(&key);
        watch.page.finished = true;
        send_result(controller, key.0, result);
        Ok(())
    }
}
