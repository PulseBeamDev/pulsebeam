use super::*;
use crate::entity::{ParticipantId, ProjectId, RoomId};
use pulsebeam_proto::{catalog as limits, state as wire};
use pulsebeam_runtime::time::Instant;
use std::collections::{BTreeMap, BTreeSet};
use std::{
    num::NonZeroU64,
    ops::Bound::{Excluded, Unbounded},
};

use neighbor::client;

mod cursor;
mod member;
pub(super) mod neighbor;
pub(super) mod owner;
mod page;
pub(super) mod responders;

#[cfg(test)]
mod tests;

const WATCH_WORK: usize = 16;
const REGIONAL_WATCHES: usize = 2 * crate::cluster::declarations::MAX_INTERESTS;
const CANDIDATE_WORK: usize = 64;
const CURSOR_LIFETIME: Duration = Duration::from_secs(60);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const ORDERING_VERSION: u8 = 1;
type WatchKey = (ConnectionId, u64);

#[derive(Clone, PartialEq, Eq)]
struct CatalogCut {
    connection: ConnectionId,
    authorization: u64,
    coverage: responders::Cut,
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

/// Request to keep current and future declarations for one authorized watch.
/// This is a subscription key, not an authorization credential.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CurrentFuture {
    pub(super) watch_id: u64,
    pub(super) scope: responders::ReadScope,
}

struct Watch {
    participant: ParticipantId,
    scope: Option<Scope>,
    cut: Option<CatalogCut>,
    coverage_after: Option<crate::entity::PublicationKey>,
    build: Option<Build>,
    interest: Option<responders::ReadScope>,
    gap: bool,
    remote: Option<RemoteScan>,
    page: page::Query,
}

struct RemoteScan {
    round: NonZeroU64,
    after: Option<ParticipantId>,
    missing_since: Option<Instant>,
    revision_changed: bool,
    waiting: bool,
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
            gap: false,
            remote: None,
            page,
        }
    }

    fn demand(&self, watch_id: u64, peer: responders::Peer) -> Option<client::Demand> {
        let remote = self.remote.as_ref()?;
        let pinned = self.build.as_ref().and(self.cut.as_ref());
        let revision = pinned.and_then(|cut| {
            cut.coverage.peers.iter().find_map(|(id, read)| {
                if *id == peer
                    && let Some(responders::ReadyRevision::Catalog { catalog, .. }) = read
                {
                    return Some(*catalog);
                }
                None
            })
        });
        Some(client::Demand {
            watch: CurrentFuture {
                watch_id,
                scope: self.interest?,
            },
            round: remote.round,
            after: remote.after,
            revision,
        })
    }

    fn page_start(&self) -> Result<Option<ParticipantId>, wire::FailureCode> {
        self.page
            .resume
            .as_ref()
            .and_then(|resume| resume.position.after.as_deref())
            .map(ParticipantId::new)
            .transpose()
            .map_err(|_| wire::FailureCode::InvalidConfiguration)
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
    remote_serial: u64,
    view_serial: u64,
    regional: BTreeSet<WatchKey>,
}

fn expected_responders(controller: &ControllerActor) -> Vec<responders::Peer> {
    if controller.lifecycle.member().is_some() {
        // Ownership peers do not serve Fabric discovery.
        return Vec::new();
    }
    if let Some(routing) = &controller.regional_routing {
        return routing
            .catalog_coverage_members()
            .map(|member| (member.node, member.generation))
            .collect();
    }
    controller
        .provisioned_peers
        .iter()
        .map(super::peer_ownership::provisioned::Peer::catalog_responder)
        .collect()
}

fn regional_observations<'a>(
    controller: &'a ControllerActor,
    watch_id: u64,
    watch: &Watch,
    scope: responders::ReadScope,
    expected: &[responders::Peer],
    now: Instant,
) -> Vec<responders::Observation<'a>> {
    if let Some(routing) = &controller.regional_routing {
        let declaration = super::regional_routing::ROUTED;
        let observations: Vec<_> = routing
            .catalog_members()
            .filter_map(|member| {
                let peer = (member.node, member.generation);
                let demand = watch.demand(watch_id, peer)?;
                let view = routing.window(
                    member,
                    client::Order {
                        demand,
                        declaration,
                    },
                    now,
                )?;
                Some(responders::Observation::Ready(responders::Reply {
                    peer,
                    declaration,
                    fresh_until: view.fresh_until(),
                    view,
                }))
            })
            .collect();
        // A local partial page must not consume a suffix whose predecessor could
        // still arrive from a missing owner.
        return if observations.len() == expected.len() {
            observations
        } else {
            Vec::new()
        };
    }
    let mut observations: Vec<_> = controller
        .provisioned_peers
        .iter()
        .filter_map(|peer| {
            let peer_id = peer.catalog_responder();
            if !expected.contains(&peer_id) {
                return None;
            }
            let (declaration, cut) = peer.catalog_declaration(scope.room, now)?;
            if !cut.present {
                return Some(responders::Observation::Empty {
                    peer: peer_id,
                    scope,
                    stream: declaration.stream,
                    interest: declaration.interest,
                    changed_at: declaration.changed_at,
                    fresh_until: cut.fresh_until,
                });
            }
            let demand = watch.demand(watch_id, peer_id)?;
            let view = peer.catalog_window(
                client::Order {
                    demand,
                    declaration,
                },
                now,
            )?;
            Some(responders::Observation::Ready(responders::Reply {
                peer: peer_id,
                declaration,
                fresh_until: cut.fresh_until.min(view.fresh_until()),
                view,
            }))
        })
        .collect();
    // Serve a local partial page while the remote heads are being primed. Do not
    // consume any remote suffix until we can merge against every responder.
    if observations.len() != expected.len() {
        observations
            .retain(|observation| matches!(observation, responders::Observation::Empty { .. }));
    }
    observations
}

fn declarations_match(
    controller: &ControllerActor,
    previous: &CatalogCut,
    room: ProjectRoomKey,
    now: Instant,
) -> bool {
    let expected = expected_responders(controller);
    if expected.len() != previous.coverage.peers.len() {
        return false;
    }
    if controller.regional_routing.is_some() {
        return previous.coverage.peers.iter().all(|(peer, old)| {
            expected.contains(peer) && matches!(old, Some(responders::ReadyRevision::Catalog { declaration, .. }) if *declaration == super::regional_routing::ROUTED)
        });
    }
    previous.coverage.peers.iter().all(|&(peer, ref old)| {
        let Some((id, cut)) = controller
            .provisioned_peers
            .iter()
            .find(|configured| configured.catalog_responder() == peer)
            .and_then(|configured| configured.catalog_declaration(room, now))
        else {
            return false;
        };
        match old {
            Some(responders::ReadyRevision::Empty {
                stream,
                interest,
                changed_at,
            }) => {
                !cut.present
                    && (id.stream, id.interest, id.changed_at) == (*stream, *interest, *changed_at)
            }
            Some(responders::ReadyRevision::Catalog { declaration, .. }) => {
                cut.present && *declaration == id
            }
            None => false,
        }
    })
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
            self.regional.remove(&key);
        }
    }

    #[cfg(test)]
    pub(super) fn current_future_interests(&self) -> impl Iterator<Item = CurrentFuture> + '_ {
        self.watches.iter().filter_map(|(&(_, watch_id), watch)| {
            watch
                .interest
                .map(|scope| CurrentFuture { watch_id, scope })
        })
    }

    pub(super) fn declaration_rooms(
        &self,
        controller: &ControllerActor,
    ) -> BTreeSet<ProjectRoomKey> {
        let mut rooms = BTreeSet::new();
        for &(connection, watch_id) in &self.regional {
            let Some(scope) = self
                .watches
                .get(&(connection, watch_id))
                .and_then(|watch| watch.interest)
            else {
                continue;
            };
            if self
                .live_lease(controller, CurrentFuture { watch_id, scope })
                .is_some()
            {
                rooms.insert(scope.room);
                if rooms.len() == crate::cluster::declarations::MAX_INTERESTS {
                    break;
                }
            }
        }
        rooms
    }

    fn begin_remote(&mut self, watch: &mut Watch) -> Result<(), wire::FailureCode> {
        let round = self
            .remote_serial
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(wire::FailureCode::CapacityExceeded)?;
        self.remote_serial = round.get();
        watch.remote = Some(RemoteScan {
            round,
            after: watch.page_start()?,
            missing_since: None,
            revision_changed: false,
            waiting: false,
        });
        Ok(())
    }

    pub(super) fn demands<'a>(
        &'a self,
        controller: &'a ControllerActor,
        peer: responders::Peer,
    ) -> impl Iterator<Item = client::Demand> + 'a {
        self.regional.iter().filter_map(move |key| {
            let demand = self.watches.get(key)?.demand(key.1, peer)?;
            self.live_lease(controller, demand.watch)?;
            Some(demand)
        })
    }

    pub(super) fn discover_for(
        &self,
        controller: &ControllerActor,
        interest: CurrentFuture,
    ) -> Option<pulsebeam_core::auth::grants::RoomDiscover> {
        let lease = self.live_lease(controller, interest)?;
        match lease.permissions() {
            crate::control::permissions::ResourcePermissions::Grants { grants, .. } => {
                grants.room_discover(interest.scope.room.room.as_str())
            }
            _ => None,
        }
    }

    fn live_lease<'a>(
        &self,
        controller: &'a ControllerActor,
        interest: CurrentFuture,
    ) -> Option<&'a AuthorizationLease> {
        let watch = self
            .watches
            .get(&(interest.scope.viewer, interest.watch_id))?;
        if watch.interest != Some(interest.scope)
            || watch.gap
            || !controller
                .native_connections
                .contains_key(&interest.scope.viewer)
        {
            return None;
        }
        let lease = &controller
            .core
            .registry
            .get_incarnation(watch.participant, interest.scope.viewer)?
            .authorization;
        (lease.revision == interest.scope.authorization
            && lease.authority.project_id == interest.scope.room.project
            && !lease.is_expired_at(SystemTime::now()))
        .then_some(lease)
    }

    pub(super) fn receive_remote(
        &mut self,
        interest: CurrentFuture,
        result: Result<(), wire::FailureCode>,
    ) {
        if result == Err(wire::FailureCode::ResourceGone)
            && let Some(watch) = self
                .watches
                .get_mut(&(interest.scope.viewer, interest.watch_id))
            && watch.interest == Some(interest.scope)
            && let Some(read) = &mut watch.remote
        {
            read.revision_changed = true;
        }
        self.notify(interest);
    }

    pub(super) fn notify(&mut self, interest: CurrentFuture) -> bool {
        self.notify_inner(interest, false)
    }

    #[cfg(test)]
    pub(super) fn notify_gap(&mut self, interest: CurrentFuture) -> bool {
        self.notify_inner(interest, true)
    }

    /// Coalesce hints in the bounded watch table. Losing a hint is harmless
    /// because periodic reconciliation rereads the owners; losing a gap is not.
    fn notify_inner(&mut self, interest: CurrentFuture, gap: bool) -> bool {
        let key = (interest.scope.viewer, interest.watch_id);
        let Some(watch) = self.watches.get_mut(&key) else {
            return false;
        };
        if watch.interest != Some(interest.scope) {
            return false;
        }
        watch.gap |= gap;
        self.active = true;
        self.again = true;
        true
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
        self.service_with_coverage(controller, &expected_responders(controller), &[]);
    }

    pub(super) fn service_with_coverage(
        &mut self,
        controller: &mut ControllerActor,
        expected: &[responders::Peer],
        observations: &[responders::Observation<'_>],
    ) {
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
                self.regional.remove(&key);
                continue;
            }
            match self.advance(
                controller,
                key,
                &mut watch,
                &mut candidates,
                expected,
                observations,
            ) {
                Ok(()) => {
                    self.incomplete |= watch.build.is_some()
                        && !watch.remote.as_ref().is_some_and(|remote| remote.waiting);
                    if !watch.page.finished() {
                        self.watches.insert(key, watch);
                    }
                }
                Err(code) => {
                    self.regional.remove(&key);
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
        expected: &[responders::Peer],
        observations: &[responders::Observation<'_>],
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
        let read_scope = responders::ReadScope {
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
        if controller
            .regional_routing
            .as_ref()
            .is_some_and(super::regional_routing::Routing::missing_catalog_boot)
        {
            return self.coverage_unavailable(controller, key, watch);
        }
        if !expected.is_empty() && watch.remote.is_none() && self.regional.len() < REGIONAL_WATCHES
        {
            self.begin_remote(watch)?;
            self.regional.insert(key);
        }
        if watch.gap
            || watch
                .remote
                .as_ref()
                .is_some_and(|read| read.revision_changed)
        {
            return Err(wire::FailureCode::ResourceGone);
        }
        let remote = regional_observations(controller, key.1, watch, read_scope, expected, now);
        let responders = responders::Responders::at_cut(
            &local,
            expected.iter().copied(),
            observations.iter().copied().chain(remote),
            now,
        )?;
        let cut = CatalogCut {
            connection: key.0,
            authorization: lease.revision,
            coverage: responders.cut().clone(),
            member,
        };
        let partial = cut.coverage.partial();
        if let Some(resume) = &watch.page.resume {
            resume.require_current(
                self.page_cursors
                    .as_ref()
                    .ok_or(wire::FailureCode::ResourceGone)?,
                now,
                (!partial).then_some(&cut),
            )?;
        }
        if partial
            && let Some(build) = &watch.build
            && let Some(old) = &watch.cut
            && !old.coverage.partial()
            && old.connection == cut.connection
            && old.authorization == cut.authorization
            && old.coverage.local == cut.coverage.local
            && declarations_match(controller, old, room_scope, now)
            && let Some(read) = &mut watch.remote
            && now.duration_since(*read.missing_since.get_or_insert(now)) < RECONCILE_INTERVAL
        {
            // Preserve the prefix only while revalidating every owner at the same cut.
            read.after = build
                .position
                .after
                .as_deref()
                .map(ParticipantId::new)
                .transpose()
                .map_err(|_| wire::FailureCode::InternalFailure)?;
            read.waiting = true;
            return Ok(());
        }
        if partial {
            if let Some(previous) = &watch.cut
                && (previous.authorization != cut.authorization
                    || previous.coverage.local != cut.coverage.local
                    || !declarations_match(controller, previous, room_scope, now))
            {
                return Err(wire::FailureCode::ResourceGone);
            }
            return if self.regional.contains(&key) {
                Ok(())
            } else {
                Err(wire::FailureCode::InternalFailure)
            };
        }
        if let Some(read) = &mut watch.remote {
            read.waiting = false;
            read.missing_since = None;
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
        match watch.page.scan(build, &responders, candidates)? {
            page::Scan::Wait => Ok(()),
            page::Scan::Refill => Self::refill(watch),
            page::Scan::Page { more } => self.finish_page(controller, key, watch, more, now),
        }
    }

    fn refill(watch: &mut Watch) -> Result<(), wire::FailureCode> {
        let read = watch
            .remote
            .as_mut()
            .ok_or(wire::FailureCode::InternalFailure)?;
        read.after = watch
            .build
            .as_ref()
            .and_then(|build| build.position.after.as_deref())
            .map(ParticipantId::new)
            .transpose()
            .map_err(|_| wire::FailureCode::InternalFailure)?;
        read.waiting = true;
        Ok(())
    }
}
