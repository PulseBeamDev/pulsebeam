use super::*;
use crate::entity::{ParticipantId, ProjectId, RoomId};
use pulsebeam_proto::{catalog as limits, state as wire};
use pulsebeam_runtime::time::Instant;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::control::controller) struct ReadScope {
    pub(in crate::control::controller) room: ProjectRoomKey,
    pub(in crate::control::controller) viewer: ConnectionId,
    pub(in crate::control::controller) authorization: u64,
}
mod cursor;
mod member;
pub(super) mod owner;
mod page;

#[cfg(test)]
mod tests;

const WATCH_WORK: usize = 16;
const CANDIDATE_WORK: usize = 64;
const CURSOR_LIFETIME: Duration = Duration::from_secs(60);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const ORDERING_VERSION: u8 = 1;
type WatchKey = (ConnectionId, u64);

#[derive(Clone, PartialEq, Eq)]
struct CatalogCut {
    connection: ConnectionId,
    authorization: u64,
    coverage: owner::Revision,
    member: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    project: ProjectId,
    endpoint: ParticipantId,
    room: String,
    query: u64,
}

#[derive(Clone)]
struct Position {
    after: Option<String>,
    rows: usize,
    view_revision: u64,
}

struct Build {
    position: Position,
    result: wire::ControlCatalogResult,
}

struct Watch {
    participant: ParticipantId,
    scope: Option<Scope>,
    cut: Option<CatalogCut>,
    coverage_after: Option<crate::entity::PublicationKey>,
    build: Option<Build>,
    interest: Option<ReadScope>,
    page: page::Query,
}

impl Watch {
    fn new(participant: ParticipantId, page: page::Query) -> Self {
        Self {
            participant,
            scope: None,
            cut: None,
            coverage_after: None,
            build: None,
            interest: None,
            page,
        }
    }
}

#[derive(Default)]
pub(super) struct CatalogRuntime {
    watches: BTreeMap<WatchKey, Watch>,
    member: member::Observations,
    page_cursors: Option<cursor::Codec>,
    stamp: (u64, u64),
    reconcile_at: Option<Instant>,
    cursor: Option<WatchKey>,
    active: bool,
    again: bool,
    incomplete: bool,
    view_serial: u64,
}
pub(super) fn reject_query(
    controller: &mut ControllerActor,
    connection: ConnectionId,
    request: &wire::ControlCatalogRequest,
    code: wire::FailureCode,
) {
    page::reject(controller, connection, request, code);
}

impl CatalogRuntime {
    pub(super) fn revoke_observations(&mut self, connection: ConnectionId) {
        self.member.remove(connection);
    }

    pub(super) fn remove_connection(&mut self, connection: ConnectionId) {
        self.member.remove(connection);
        let keys: Vec<_> = self
            .watches
            .range((connection, 0)..=(connection, u64::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            self.watches.remove(&key);
        }
    }
    pub(super) fn has_work(&self) -> bool {
        self.active
    }

    #[cfg(test)]
    pub(super) fn skip_change_wake(&mut self, presence: u64, publications: u64) {
        assert!(!self.active);
        self.stamp = (presence, publications);
    }

    pub(super) fn service(&mut self, controller: &mut ControllerActor) {
        let now = Instant::now();
        self.member.expire(now);
        if self.watches.is_empty() {
            self.reconcile_at = None;
        } else if self.reconcile_at.is_none_or(|deadline| now >= deadline) {
            self.reconcile_at = now.checked_add(RECONCILE_INTERVAL);
            self.active = true;
            self.again = true;
        }
        let stamp = (
            controller.core.registry.catalog_version(),
            controller.lifecycle.catalog_version(),
        );
        if stamp != self.stamp {
            self.stamp = stamp;
            self.active = true;
            self.again = true;
        }
        let mut candidates = CANDIDATE_WORK;
        for _ in 0..WATCH_WORK {
            if !self.active {
                break;
            }
            let next = match self.cursor {
                Some(cursor) => self.watches.range((Excluded(cursor), Unbounded)).next(),
                None => self.watches.first_key_value(),
            }
            .map(|(key, _)| *key);
            let Some(key) = next else {
                self.cursor = None;
                self.active = self.again || self.incomplete;
                self.again = false;
                self.incomplete = false;
                continue;
            };
            self.cursor = Some(key);
            let Some(mut watch) = self.watches.remove(&key) else {
                continue;
            };
            if !controller.native_connections.contains_key(&key.0) {
                continue;
            }
            match self.advance(controller, key, &mut watch, &mut candidates) {
                Ok(()) => {
                    self.incomplete |= watch.build.is_some();
                    if !watch.page.finished() {
                        self.watches.insert(key, watch);
                    }
                }
                Err(code) => {
                    page::reject(controller, key.0, &watch.page.request, code);
                }
            }
        }
    }

    fn advance(
        &mut self,
        controller: &mut ControllerActor,
        key: WatchKey,
        watch: &mut Watch,
        candidates: &mut usize,
    ) -> Result<(), wire::FailureCode> {
        let registry = &controller.core.registry;
        let meta = registry
            .get_incarnation(watch.participant, key.0)
            .ok_or(wire::FailureCode::ResourceGone)?;
        let lease = &meta.authorization;
        if lease.is_expired_at(SystemTime::now()) {
            return Err(wire::FailureCode::PermissionDenied);
        }
        let scope = Scope {
            project: lease.authority.project_id,
            endpoint: watch.participant,
            room: watch.page.request.room.clone(),
            query: watch.page.request.query,
        };
        let room = RoomId::new(&scope.room).map_err(|_| wire::FailureCode::InvalidConfiguration)?;
        let room_scope = ProjectRoomKey {
            project: scope.project,
            room,
        };
        let read_scope = ReadScope {
            room: room_scope,
            viewer: key.0,
            authorization: lease.revision,
        };
        let mut local = owner::RoomQuery::authorized(controller, read_scope, lease.permissions())?;
        let now = Instant::now();
        if now.duration_since(watch.page.started) >= RECONCILE_INTERVAL {
            return Err(wire::FailureCode::ResourceGone);
        }
        if watch.scope.is_none() {
            if !watch.page.request.cursor.is_empty() {
                let resume = self
                    .page_cursors
                    .as_ref()
                    .ok_or(wire::FailureCode::ResourceGone)?
                    .open(
                        &scope,
                        key.0.as_bytes(),
                        lease.revision,
                        &watch.page.request.cursor,
                        now,
                    )?;
                watch.page.resume = Some(resume);
            }
            watch.scope = Some(scope);
        } else if watch.scope.as_ref() != Some(&scope) {
            return Err(wire::FailureCode::InvalidConfiguration);
        }
        if watch.interest != Some(read_scope) {
            if watch.interest.is_some() {
                return Err(wire::FailureCode::ResourceGone);
            }
            watch.interest = Some(read_scope);
        }
        let reader = controller
            .lifecycle
            .member()
            .map(|_| self.member.observe(controller, read_scope, lease, now))
            .transpose()?;
        let state = reader.as_ref().map(|reader| reader.borrow());
        let member = match state.as_deref() {
            None => None,
            Some(member::State::Pending) => {
                // The router processes registrations on a separate turn. Do
                // not busy-poll an empty cut or call it a completed page.
                if let Some(retry) = now.checked_add(super::MAINTENANCE_INTERVAL) {
                    self.reconcile_at = Some(self.reconcile_at.map_or(retry, |due| due.min(retry)));
                }
                return Ok(());
            }
            Some(member::State::Incomplete) => {
                return self.coverage_unavailable(controller, key, watch);
            }
            Some(member::State::Ready(view)) => {
                local.include(view);
                Some(view.revision)
            }
        };
        let cut = CatalogCut {
            connection: key.0,
            authorization: lease.revision,
            coverage: local.revision(),
            member,
        };
        if let Some(resume) = &watch.page.resume {
            resume.require_current(
                self.page_cursors
                    .as_ref()
                    .ok_or(wire::FailureCode::ResourceGone)?,
                now,
                Some(&cut),
            )?;
        }
        if watch.cut.as_ref() != Some(&cut) {
            if watch.cut.is_some() {
                return Err(wire::FailureCode::ResourceGone);
            }
            watch.cut = Some(cut);
            watch.build = Some(watch.page.start(&mut self.view_serial)?);
        }
        let build = watch
            .build
            .as_mut()
            .ok_or(wire::FailureCode::InternalFailure)?;
        if let Some(member::State::Ready(view)) = state.as_deref() {
            match local.check_coverage(view, &mut watch.coverage_after, candidates) {
                std::task::Poll::Pending => return Ok(()),
                std::task::Poll::Ready(false) => {
                    return self.coverage_unavailable(controller, key, watch);
                }
                std::task::Poll::Ready(true) => {}
            }
        }
        match watch.page.scan(build, &local, candidates)? {
            page::Scan::Wait => Ok(()),
            page::Scan::Page { more } => self.finish_page(controller, key, watch, more, now),
        }
    }
}
