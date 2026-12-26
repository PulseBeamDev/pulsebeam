use super::*;
use crate::{
    control::permissions::{Component, SubscriptionSelector},
    entity::{ProjectId, SourceName as SourceLookupKey, TrackId, TrackKind},
};
use pulsebeam_proto::state::CloseReason;

mod member;

const NATIVE_BUDGET: usize = 32;
const MAX_TERMINAL_HANDOFFS: usize = 256;
const TERMINAL_HANDOFF_TIMEOUT: Duration = Duration::from_millis(100);
const LOOKUP_WAKE_BUDGET: usize = 32;

impl SourceLookupKey {
    pub(in crate::control) fn from_address(
        project: ProjectId,
        address: &pulsebeam_proto::state::LogicalSourceAddress,
    ) -> Option<Self> {
        Some(Self {
            room: ProjectRoomKey {
                project,
                room: crate::entity::RoomId::new(&address.room).ok()?,
            },
            participant: ParticipantId::new(&address.participant_id).ok()?,
            kind: crate::control::native::track_kind(address.kind)?,
            track_id: TrackId::new(&address.track_id).ok()?,
        })
    }

    fn selector_keys(self) -> impl Iterator<Item = InterestKey> {
        [Component::Any, Component::Literal(self.room.room)]
            .into_iter()
            .flat_map(move |room| {
                [Component::Any, Component::Literal(self.participant)]
                    .into_iter()
                    .flat_map(move |participant| {
                        [Component::Any, Component::Literal(self.kind)]
                            .into_iter()
                            .flat_map(move |kind| {
                                [Component::Any, Component::Literal(self.track_id)]
                                    .into_iter()
                                    .map(move |track| {
                                        InterestKey::Selector(
                                            self.room.project,
                                            SubscriptionSelector {
                                                project: Component::Any,
                                                room,
                                                participant,
                                                kind,
                                                track,
                                            },
                                        )
                                    })
                            })
                    })
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum InterestKey {
    Exact(SourceLookupKey),
    Waiting(ProjectRoomKey, crate::entity::PublicationKey),
    Read {
        source: SourceLookupKey,
        grant: u64,
        expires: Instant,
    },
    Selector(ProjectId, SubscriptionSelector),
}

impl InterestKey {
    fn project_selector(self) -> Option<(ProjectId, SubscriptionSelector)> {
        Some(match self {
            Self::Waiting(..) => return None,
            Self::Exact(key) | Self::Read { source: key, .. } => (
                key.room.project,
                SubscriptionSelector {
                    project: Component::Literal(key.room.project),
                    room: Component::Literal(key.room.room),
                    participant: Component::Literal(key.participant),
                    kind: Component::Literal(key.kind),
                    track: Component::Literal(key.track_id),
                },
            ),
            Self::Selector(project, selector) => (project, selector),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum InterestOwner {
    Resource(u64),
    Preparation(u64),
    Read(u64),
}

impl InterestOwner {
    fn wants_media(self, model: &crate::control::native::NativeSession) -> bool {
        match self {
            Self::Resource(reference) => model.wants_media(reference),
            Self::Preparation(_) => false,
            // This exact Subscribe grant may wake an idle encoder for a fresh
            // anchor. Installing a receiver still needs a separate live grant.
            Self::Read(_) => true,
        }
    }
}

pub(super) type MediaInterestId = (ConnectionId, InterestOwner);

/// The owner and revision remain local. The peer receives the attenuated
/// Subscribe scope and a deadline, not the viewer's token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MediaInterest {
    pub(super) owner: MediaInterestId,
    pub(super) authorization: u64,
    pub(super) expires_unix: u64,
    pub(super) wants_media: bool,
    pub(super) project: ProjectId,
    pub(super) selector: SubscriptionSelector,
    pub(super) scope: pulsebeam_core::auth::grants::SubscribeScope,
}

/// Search or renewal position, never a cached authorization. None for the
/// installed receiver index, then the fixed exact and selector key order.
pub(super) struct DirectInterestCursor {
    lifetime: crate::keys::PublicationLifetime,
    lookup: Option<usize>,
    owner: (ConnectionId, u64),
}

#[derive(Default)]
pub(super) struct SourceLookupIndex {
    by_source:
        std::collections::BTreeMap<InterestKey, std::collections::BTreeSet<(ConnectionId, u64)>>,
    by_owner: std::collections::BTreeMap<MediaInterestId, InterestKey>,
    next_read: u64,
    member_reads: std::collections::BTreeMap<MediaInterestId, member::Read>,
    selector_refs: std::collections::HashMap<ConnectionId, Vec<u64>>,
    wake_queue: std::collections::VecDeque<InterestKey>,
    wake_queued: std::collections::BTreeSet<InterestKey>,
    wake_cursor: std::collections::BTreeMap<InterestKey, (ConnectionId, u64)>,
    wake_again: std::collections::BTreeSet<InterestKey>,
}

impl SourceLookupIndex {
    // Literal datagrams can precede any resource. Retries share one short read
    // lease, never a subscription. A pending preparation can wake but grants no media.
    fn reads(connection: ConnectionId) -> std::ops::RangeInclusive<MediaInterestId> {
        (connection, InterestOwner::Read(0))..=(connection, InterestOwner::Read(u64::MAX))
    }

    fn read_owner(
        &self,
        connection: ConnectionId,
        key: SourceLookupKey,
        revision: u64,
        now: Instant,
    ) -> Option<MediaInterestId> {
        self.by_owner.range(Self::reads(connection)).find_map(|(&id, entry)| {
            matches!(entry, InterestKey::Read { source, grant, expires } if *source == key && *grant == revision && now < *expires).then_some(id)
        })
    }

    fn refresh_reads(
        &mut self,
        connection: ConnectionId,
        revision: u64,
        now: Instant,
        requested: Vec<(
            SourceLookupKey,
            Option<crate::cluster::fabric::edge::Publication>,
        )>,
        member: Option<(
            &crate::control::lifecycle::TrackLifecycle,
            &AuthorizationLease,
        )>,
    ) -> Option<Instant> {
        let mut deadline = None;
        let mut count = 0_usize;
        let mut expired = Vec::new();
        for (&id, entry) in self.by_owner.range(Self::reads(connection)) {
            if let InterestKey::Read { grant, expires, .. } = entry
                && *grant == revision
                && now < *expires
            {
                deadline = Some(deadline.map_or(*expires, |old: Instant| old.min(*expires)));
                count = count.saturating_add(1);
            } else {
                expired.push(id);
            }
        }
        for id in expired {
            self.by_owner.remove(&id);
            self.member_reads.remove(&id);
        }
        for (source, delegated) in requested {
            if let Some(id) = self.read_owner(connection, source, revision, now) {
                if let Some(read) = self.member_reads.get(&id)
                    && read.delegated != delegated.as_ref().map(|p| p.id)
                {
                    self.by_owner.remove(&id);
                    self.member_reads.remove(&id);
                    count = count.saturating_sub(1);
                } else {
                    // Do not renew a rejected registration indefinitely. The
                    // original read deadline bounds refusal and admission retry.
                    if self.member_reads.get(&id).is_some_and(member::Read::active)
                        && let Some(InterestKey::Read { expires, .. }) = self.by_owner.get_mut(&id)
                        && let Some(until) =
                            now.checked_add(super::regional_routing::ROUTED_READ_TTL)
                    {
                        *expires = until;
                    }
                    continue;
                }
            }
            if count >= LOOKUP_WAKE_BUDGET {
                break;
            }
            let Some(next) = self.next_read.checked_add(1) else {
                break;
            };
            let Some(expires) = now.checked_add(super::regional_routing::ROUTED_READ_TTL) else {
                break;
            };
            let owner = (connection, InterestOwner::Read(next));
            if let Some((lifecycle, lease)) = member {
                let Some(read) = member::Read::open(lifecycle, source, lease, delegated) else {
                    continue;
                };
                self.member_reads.insert(owner, read);
            }
            self.next_read = next;
            self.by_owner.insert(
                owner,
                InterestKey::Read {
                    source,
                    grant: revision,
                    expires,
                },
            );
            count = count.saturating_add(1);
            deadline.get_or_insert(expires);
        }
        deadline
    }

    fn set_owner(&mut self, owner: (ConnectionId, u64), next: Option<InterestKey>) {
        self.set_interest(owner.0, InterestOwner::Resource(owner.1), next);
    }

    fn set_interest(
        &mut self,
        connection: ConnectionId,
        kind: InterestOwner,
        next: Option<InterestKey>,
    ) {
        let id = (connection, kind);
        let owner = match kind {
            InterestOwner::Resource(reference) | InterestOwner::Preparation(reference) => {
                (connection, reference)
            }
            InterestOwner::Read(_) => return,
        };
        if self.by_owner.get(&id).copied() == next {
            return;
        }
        self.member_reads.remove(&id);
        if let Some(previous) = self.by_owner.remove(&id)
            && let Some(owners) = self.by_source.get_mut(&previous)
        {
            owners.remove(&owner);
            if owners.is_empty() {
                self.by_source.remove(&previous);
            }
        }
        if let Some(key) = next {
            self.by_source.entry(key).or_default().insert(owner);
            self.by_owner.insert(id, key);
        }
    }

    fn sync_selectors(
        &mut self,
        connection: ConnectionId,
        project: ProjectId,
        active: impl Iterator<Item = (u64, SubscriptionSelector)>,
    ) {
        let mut refs = Vec::new();
        for (reference, mut selector) in active {
            // Exact-project and project-any queries have the same authenticated scope.
            selector.project = Component::Any;
            self.set_owner(
                (connection, reference),
                Some(InterestKey::Selector(project, selector)),
            );
            refs.push(reference);
        }
        for previous in self.selector_refs.remove(&connection).into_iter().flatten() {
            if !refs.contains(&previous) {
                self.set_owner((connection, previous), None);
            }
        }
        if !refs.is_empty() {
            self.selector_refs.insert(connection, refs);
        }
    }

    pub(super) fn revoke_reads(&mut self, connection: ConnectionId) {
        for &reference in self.selector_refs.get(&connection).into_iter().flatten() {
            self.member_reads
                .remove(&(connection, InterestOwner::Resource(reference)));
        }
        let owners: Vec<_> = self
            .by_owner
            .range(Self::reads(connection))
            .map(|(&id, _)| id)
            .collect();
        for id in owners {
            self.by_owner.remove(&id);
            self.member_reads.remove(&id);
        }
    }

    pub(super) fn remove_connection(&mut self, connection: ConnectionId) {
        self.selector_refs.remove(&connection);
        let owners = self
            .by_owner
            .range(
                (connection, InterestOwner::Resource(0))
                    ..=(connection, InterestOwner::Read(u64::MAX)),
            )
            .map(|(owner, _)| *owner)
            .collect::<Vec<_>>();
        for owner in owners {
            match owner.1 {
                InterestOwner::Resource(_) | InterestOwner::Preparation(_) => {
                    self.set_interest(connection, owner.1, None);
                }
                InterestOwner::Read(_) => {
                    self.by_owner.remove(&owner);
                    self.member_reads.remove(&owner);
                }
            }
        }
    }

    fn source_changed(&mut self, source: SourceLookupKey) {
        for key in source.selector_keys() {
            self.queue_wake(key);
        }
    }

    pub(super) fn has_wakes(&self) -> bool {
        !self.wake_queue.is_empty()
    }

    fn queue_wake(&mut self, key: InterestKey) {
        if !self.by_source.contains_key(&key) {
            return;
        }
        if self.wake_queued.insert(key) {
            self.wake_queue.push_back(key);
        } else {
            self.wake_again.insert(key);
        }
    }
}

pub(super) struct RetiringNative {
    handler: StateProtocolHandler,
    pub(super) meta: crate::control::registry::ParticipantMeta,
    deadline: pulsebeam_runtime::time::Instant,
    pub(super) cutoffs: DeleteWaiters,
}

impl ControllerActor {
    fn active_media_lease(
        &self,
        connection: ConnectionId,
        project: ProjectId,
        wall_now: SystemTime,
    ) -> Option<&AuthorizationLease> {
        let native = self.native_connections.get(&connection)?;
        let meta = self
            .core
            .registry
            .get_incarnation(native.handler.participant, connection)?;
        let lease = &meta.authorization;
        (meta.profile == SignalingProtocol::State
            && meta.scope.project == project
            && !lease.is_expired_at(wall_now)
            && lease.allows_current_room()
            && lease.matches_scope(meta.scope, native.handler.participant))
        .then_some(lease)
    }

    fn media_interest_lease(
        &self,
        owner: MediaInterestId,
        wall_now: SystemTime,
    ) -> Option<(ProjectId, SubscriptionSelector, &AuthorizationLease)> {
        let key = *self.source_lookup_index.by_owner.get(&owner)?;
        let (project, selector) = key.project_selector()?;
        let lease = self.active_media_lease(owner.0, project, wall_now)?;
        if matches!(key, InterestKey::Read { grant, expires, .. } if grant != lease.revision() || Instant::now() >= expires)
        {
            return None;
        }
        Some((project, selector, lease))
    }

    fn media_interest(
        &self,
        owner: MediaInterestId,
        wall_now: SystemTime,
    ) -> Option<MediaInterest> {
        let (project, selector, lease) = self.media_interest_lease(owner, wall_now)?;
        Some(MediaInterest {
            owner,
            authorization: lease.revision(),
            expires_unix: lease.expiry().unix_seconds(),
            wants_media: owner
                .1
                .wants_media(&self.native_connections.get(&owner.0)?.handler.model),
            project,
            selector,
            scope: lease
                .permissions()
                .export_subscribe_scope(project, selector)?,
        })
    }

    pub(super) fn media_interest_current(
        &self,
        sent: &MediaInterest,
        wall_now: SystemTime,
    ) -> bool {
        self.media_interest_lease(sent.owner, wall_now)
            .is_some_and(|(project, selector, lease)| {
                (project, selector, lease.revision())
                    == (sent.project, sent.selector, sent.authorization)
                    && self
                        .native_connections
                        .get(&sent.owner.0)
                        .is_some_and(|native| {
                            sent.owner.1.wants_media(&native.handler.model) == sent.wants_media
                        })
            })
    }

    pub(super) fn installed_media_interest(
        &self,
        connection: ConnectionId,
        endpoint: EndpointKey,
        kind: TrackKind,
        track_id: TrackId,
        publication: &str,
    ) -> Option<MediaInterestId> {
        let key = InterestKey::Exact(SourceLookupKey {
            room: endpoint.room,
            participant: endpoint.participant,
            kind,
            track_id,
        });
        let native = self.native_connections.get(&connection)?;
        self.source_lookup_index
            .by_source
            .get(&key)?
            .range((connection, 0)..=(connection, u64::MAX))
            .find(|&&(_, reference)| {
                native
                    .handler
                    .model
                    .receives_publication(reference, publication)
            })
            .map(|&(_, reference)| (connection, InterestOwner::Resource(reference)))
    }

    pub(super) fn media_interest_matches(
        &self,
        owner: MediaInterestId,
        endpoint: EndpointKey,
        kind: TrackKind,
        track: TrackId,
        wall_now: SystemTime,
    ) -> bool {
        let source = SourceLookupKey {
            room: endpoint.room,
            participant: endpoint.participant,
            kind,
            track_id: track,
        };
        self.matching_media_lease(owner, source, wall_now).is_some()
    }

    fn matching_media_lease(
        &self,
        owner: MediaInterestId,
        source: SourceLookupKey,
        wall_now: SystemTime,
    ) -> Option<&AuthorizationLease> {
        let (project, selector, lease) = self.media_interest_lease(owner, wall_now)?;
        lease
            .permissions()
            .allows_selector_match(project, selector, source)
            .then_some(lease)
    }

    pub(super) fn direct_media_interest_expiry(
        &self,
        track: &crate::track::Track,
        wall_now: SystemTime,
        limit_ms: u64,
        cursor: &mut Option<DirectInterestCursor>,
        remaining: &mut usize,
    ) -> Option<u64> {
        use std::ops::Bound::{Included, Unbounded};
        let lifetime = self.lifecycle.lifetime(track.id());
        let resume = cursor.take().filter(|c| c.lifetime == lifetime);
        let start = |lookup| {
            resume
                .as_ref()
                .filter(|c| c.lookup == lookup)
                .map_or(Unbounded, |c| Included(c.owner))
        };
        let meta = track.meta();
        let source = SourceLookupKey {
            room: meta.room,
            participant: meta.origin,
            kind: track.id().kind(),
            track_id: meta.track_id?,
        };
        let lookup = resume.as_ref().and_then(|c| c.lookup);
        let installed = lookup
            .is_none()
            .then(|| self.lifecycle.exact_subscribers_from(track, start(None)))
            .into_iter()
            .flatten()
            .map(|(connection, reference, enabled)| (None, (connection, reference), enabled));
        let indexed = std::iter::once(InterestKey::Exact(source))
            .chain(source.selector_keys())
            .enumerate()
            .skip(lookup.unwrap_or(0))
            .filter_map(|(index, key)| {
                self.source_lookup_index
                    .by_source
                    .get(&key)
                    .map(|owners| (index, owners))
            })
            .flat_map(|(index, owners)| {
                owners
                    .range((start(Some(index)), Unbounded))
                    .map(move |&owner| (Some(index), owner, true))
            });

        let mut latest = None;
        for (lookup, owner, enabled) in installed.chain(indexed) {
            let position = DirectInterestCursor {
                lifetime,
                lookup,
                owner,
            };
            let Some(left) = remaining.checked_sub(1) else {
                if latest.is_none() {
                    *cursor = Some(position);
                }
                break;
            };
            *remaining = left;
            if !enabled {
                continue;
            }
            let (connection, reference) = owner;
            let lease = if lookup.is_some() {
                let id = (connection, InterestOwner::Resource(reference));
                self.matching_media_lease(id, source, wall_now).filter(|_| {
                    self.native_connections
                        .get(&connection)
                        .is_some_and(|native| native.handler.model.wants_media(reference))
                })
            } else {
                self.active_media_lease(connection, source.room.project, wall_now)
                    .filter(|lease| {
                        lease.permissions().allows_source_at_room(
                            pulsebeam_core::auth::grants::Action::Subscribe,
                            source.room.room.as_str(),
                            Some(source.participant.as_str()),
                            track,
                        )
                    })
            };
            if let Some(lease) = lease {
                let expiry = lease.expiry().unix_seconds().saturating_mul(1_000);
                if latest.is_none_or(|prior| expiry > prior) {
                    *cursor = Some(position);
                    if expiry >= limit_ms {
                        return Some(limit_ms);
                    }
                    latest = Some(expiry);
                }
            }
        }
        latest
    }

    pub(super) fn media_interest_page(
        &self,
        after: Option<MediaInterestId>,
        wall_now: SystemTime,
    ) -> (Vec<MediaInterest>, Option<MediaInterestId>) {
        use std::ops::Bound::{Excluded, Unbounded};
        let mut owners = self
            .source_lookup_index
            .by_owner
            .range((after.map_or(Unbounded, Excluded), Unbounded));
        let mut result = Vec::new();
        let mut last = None;
        for (&owner, _) in owners.by_ref().take(LOOKUP_WAKE_BUDGET) {
            last = Some(owner);
            result.extend(self.media_interest(owner, wall_now));
        }
        (result, last.filter(|_| owners.next().is_some()))
    }

    fn source_room(&self, connection: ConnectionId, room: &str) -> Option<ProjectRoomKey> {
        let room = crate::entity::RoomId::new(room).ok()?;
        let (_, meta) = self.core.registry.get_connection(connection)?;
        Some(ProjectRoomKey {
            project: meta.scope.project,
            room,
        })
    }

    pub(super) fn native_resource_lease(
        &self,
        connection: ConnectionId,
    ) -> Option<&AuthorizationLease> {
        if let Some(native) = self.native_connections.get(&connection)
            && let Some(meta) = self
                .core
                .registry
                .get_incarnation(native.handler.participant, connection)
            && meta.profile == SignalingProtocol::State
            && meta
                .authorization
                .matches_scope(meta.scope, native.handler.participant)
        {
            return Some(&meta.authorization);
        }
        // Terminal metadata can authorize exact cleanup, never prove quiescence.
        if let Some(retiring) = self.retiring_native.get(&connection)
            && retiring.meta.connection_id == connection
            && retiring.meta.profile == SignalingProtocol::State
            && retiring
                .meta
                .authorization
                .matches_scope(retiring.meta.scope, retiring.handler.participant)
        {
            return Some(&retiring.meta.authorization);
        }
        self.materializations.iter().find_map(|work| {
            let pending = &work.pending;
            let lease = &pending.authorization;
            (pending.connection_id() == connection
                && pending.profile == SignalingProtocol::State
                && lease.matches_scope(pending.scope, pending.participant))
            .then_some(lease)
        })
    }

    pub(super) fn service_native_connections(&mut self) {
        self.service_lookup_wakes();
        for _ in 0..NATIVE_BUDGET {
            let Some(&(deadline, connection)) = self.native_deadlines.first() else {
                break;
            };
            if deadline > pulsebeam_runtime::time::Instant::now() {
                break;
            }
            self.native_deadlines.remove(&(deadline, connection));
            self.service_native_connection(connection);
        }
        for _ in 0..NATIVE_BUDGET {
            let Ok(connection) = self.native_ready_rx.try_recv() else {
                break;
            };
            self.service_native_connection(connection);
        }
    }

    pub(super) fn needs_empty_proof(&self, owner: MediaInterestId) -> bool {
        matches!(
            self.source_lookup_index.by_owner.get(&owner),
            Some(InterestKey::Selector(..) | InterestKey::Read { .. })
        )
    }

    pub(super) fn observe_regional_selector_coverage(&mut self, owner: MediaInterestId) {
        if let Some(key @ InterestKey::Selector(..)) =
            self.source_lookup_index.by_owner.get(&owner).copied()
        {
            self.source_lookup_index.queue_wake(key);
        }
    }

    #[cfg(test)]
    pub(super) fn wake_lookup_cohort(&mut self, connections: impl Iterator<Item = ConnectionId>) {
        let room = ProjectRoomKey::fixture(crate::entity::RoomId::new("native-overflow").unwrap());
        let publication =
            crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Data, "topic");
        let key = InterestKey::Waiting(room, publication);
        for connection in connections.take(LOOKUP_WAKE_BUDGET.saturating_add(1)) {
            self.source_lookup_index.set_interest(
                connection,
                InterestOwner::Preparation(1),
                Some(key),
            );
        }
        self.source_lookup_index.queue_wake(key);
        self.service_lookup_wakes();
    }

    fn service_lookup_wakes(&mut self) {
        for _ in 0..LOOKUP_WAKE_BUDGET {
            let Some(key) = self.source_lookup_index.wake_queue.pop_front() else {
                break;
            };
            if !self.source_lookup_index.wake_queued.contains(&key) {
                continue;
            }
            let cursor = self.source_lookup_index.wake_cursor.get(&key).copied();
            let next = self
                .source_lookup_index
                .by_source
                .get(&key)
                .and_then(|owners| {
                    owners
                        .range((
                            cursor.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
                            std::ops::Bound::Unbounded,
                        ))
                        .next()
                        .copied()
                });
            let Some(owner) = next else {
                if self.source_lookup_index.wake_again.remove(&key) {
                    self.source_lookup_index.wake_cursor.remove(&key);
                    self.source_lookup_index.wake_queue.push_back(key);
                    continue;
                }
                self.source_lookup_index.wake_queued.remove(&key);
                self.source_lookup_index.wake_cursor.remove(&key);
                continue;
            };
            let (connection, reference) = owner;
            let Some(service) = self.native_connections.get_mut(&connection) else {
                self.source_lookup_index.remove_connection(connection);
                self.source_lookup_index.wake_queue.push_back(key);
                continue;
            };
            match key {
                InterestKey::Waiting(..) => service.handler.model.wake_source_wait(reference),
                InterestKey::Exact(_) | InterestKey::Read { .. } => {}
                InterestKey::Selector(..) => {
                    service.handler.model.selector_source_changed(reference);
                }
            }
            self.finish_native_observation(connection, Ok(()));
            self.source_lookup_index.wake_cursor.insert(key, owner);
            let more = self
                .source_lookup_index
                .by_source
                .get(&key)
                .is_some_and(|owners| {
                    owners
                        .range((std::ops::Bound::Excluded(owner), std::ops::Bound::Unbounded))
                        .next()
                        .is_some()
                });
            if more {
                self.source_lookup_index.wake_queue.push_back(key);
            } else if self.source_lookup_index.wake_again.remove(&key) {
                self.source_lookup_index.wake_cursor.remove(&key);
                self.source_lookup_index.wake_queue.push_back(key);
            } else {
                self.source_lookup_index.wake_queued.remove(&key);
                self.source_lookup_index.wake_cursor.remove(&key);
            }
        }
    }

    fn receipt_claim(
        &self,
        meta: &crate::control::registry::ParticipantMeta,
        wall_now: SystemTime,
    ) -> Option<(EndpointKey, ownership::ClaimRank)> {
        if self.receipt_trust.is_none() || meta.profile != SignalingProtocol::State {
            return None;
        }
        let endpoint = meta.endpoint()?;
        let claim = meta.claim?;
        let lease = &meta.authorization;
        if claim.connection() != meta.connection_id
            || lease.is_expired_at(wall_now)
            || !lease.allows_current_room()
            || self
                .core
                .registry
                .get_endpoint(endpoint)
                .is_none_or(|current| current.connection_id != meta.connection_id)
            || !self.ownership.accepted_incarnation(ownership::Incarnation {
                participant: endpoint.participant,
                connection: meta.connection_id,
                transport: meta.transport,
            })
        {
            return None;
        }
        Some((endpoint, claim))
    }

    fn service_native_connection(&mut self, connection: ConnectionId) {
        if let Some(retiring) = self.retiring_native.remove(&connection) {
            self.service_native_retirement(connection, retiring);
            return;
        }
        let Some(NativeService {
            handler: mut native,
            deadline,
        }) = self.native_connections.remove(&connection)
        else {
            return;
        };
        if let Some(deadline) = deadline {
            self.native_deadlines.remove(&(deadline, connection));
        }
        let participant = native.participant;
        let Some(meta) = self
            .core
            .registry
            .get_incarnation(participant, connection)
            .filter(|meta| meta.scope.room == native.room)
        else {
            self.catalog.remove_connection(connection);
            self.source_lookup_index.remove_connection(connection);
            return;
        };
        let project = meta.scope.project;
        let wall_now = SystemTime::now();
        let unix_now = wall_now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let now = pulsebeam_runtime::time::Instant::now();
        let mut refresh = Ok(());
        if native
            .successor_refresh
            .is_none_or(|deadline| deadline <= now)
        {
            native.successor_refresh = None;
            if let Some((endpoint, claim)) = self.receipt_claim(meta, wall_now)
                && let Some(trust) = self.receipt_trust.as_deref_mut()
            {
                if let Ok(receipt) =
                    ownership::receipt::issue_accepted(trust, endpoint, claim, unix_now)
                {
                    refresh = native.model.successor_receipt(receipt);
                }
                native.successor_refresh = now.checked_add(Duration::from_secs(60));
            }
        }
        let revision = meta.authorization.revision();
        if self.lifecycle.member().is_some() {
            self.source_lookup_index
                .refresh_member_views(connection, &mut native.model);
        }
        let mut reads = Vec::new();
        match refresh
            .map_err(crate::control::native::InputError::from)
            .and_then(|()| {
                native.service(
                    unix_now,
                    |source_room, track| {
                        let source_room = self.source_room(connection, source_room)?;
                        self.lifecycle
                            .source_for_connection(
                                source_room,
                                connection,
                                track,
                                &self.core.registry,
                            )
                            .map(|source| (source, self.lifecycle.lifetime(track)))
                    },
                    |address| {
                        use std::task::Poll;
                        let Some(source) = SourceLookupKey::from_address(project, address) else {
                            return Poll::Pending;
                        };
                        let track = self.lifecycle.resolve_named_source(
                            source,
                            connection,
                            &self.core.registry,
                        );
                        if self.lifecycle.member().is_some()
                            && track.is_none_or(|track| self.lifecycle.member_import(track))
                        {
                            reads.push((
                                source,
                                track.and_then(|t| self.lifecycle.delegated_publication(t)),
                            ));
                            return self
                                .source_lookup_index
                                .read_owner(connection, source, revision, now)
                                .and_then(|id| self.source_lookup_index.member_reads.get(&id))
                                .map_or(Poll::Pending, |read| {
                                    read.resolve(&self.lifecycle, track)
                                });
                        }
                        if track.is_some() {
                            return Poll::Ready(track);
                        }
                        if self.regional_routing.is_none() {
                            return Poll::Ready(None);
                        }
                        if let Some(owner) = self
                            .source_lookup_index
                            .read_owner(connection, source, revision, now)
                        {
                            if self.regional_selector_empty_confirmed(owner, revision, now) {
                                return Poll::Ready(None);
                            }
                        } else {
                            reads.push((source, None));
                        }
                        Poll::Pending
                    },
                    |reference, permissions, selector, after| {
                        let mut page = self.lifecycle.scan_selector(
                            connection,
                            permissions,
                            selector,
                            after,
                            &self.core.registry,
                        )?;
                        let owner = (connection, InterestOwner::Resource(reference));
                        if self.lifecycle.member().is_some() {
                            if !self.source_lookup_index.filter_member_page(
                                owner,
                                project,
                                selector,
                                &self.lifecycle,
                                &mut page,
                            ) {
                                page.sources.clear();
                                page.next = None;
                                page.empty_confirmed = false;
                            }
                        } else {
                            page.empty_confirmed =
                                self.regional_selector_empty_confirmed(owner, revision, now);
                        }
                        Some(page)
                    },
                )
            }) {
            Ok(()) => {
                for (reference, name, waiting) in native.model.take_lookup_changes() {
                    self.source_lookup_index.set_interest(
                        connection,
                        InterestOwner::Preparation(reference),
                        waiting.map(|(room, publication)| {
                            InterestKey::Waiting(ProjectRoomKey { project, room }, publication)
                        }),
                    );
                    let next = name.map(|name| {
                        InterestKey::Exact(SourceLookupKey {
                            room: ProjectRoomKey {
                                project,
                                room: name.room,
                            },
                            participant: name.participant,
                            kind: name.kind,
                            track_id: name.track,
                        })
                    });
                    self.source_lookup_index
                        .set_owner((connection, reference), next);
                }
                self.source_lookup_index.sync_selectors(
                    connection,
                    project,
                    native.model.selector_interests(),
                );
                if self.lifecycle.member().is_some() {
                    self.source_lookup_index.register_member_selectors(
                        connection,
                        &self.lifecycle,
                        &meta.authorization,
                        &native.handoff,
                    );
                }
                let deadline = native
                    .model
                    .deadline()
                    .into_iter()
                    .chain(native.successor_refresh)
                    .chain(
                        self.source_lookup_index.refresh_reads(
                            connection,
                            revision,
                            now,
                            reads,
                            self.lifecycle
                                .member()
                                .map(|_| (&self.lifecycle, &meta.authorization)),
                        ),
                    )
                    .min();
                if let Some(deadline) = deadline {
                    self.native_deadlines.insert((deadline, connection));
                }
                let catalog_request = native.take_catalog_request();
                self.native_connections.insert(
                    connection,
                    NativeService {
                        handler: native,
                        deadline,
                    },
                );
                if let Some(request) = catalog_request
                    && let Err(code) = self.catalog.query(connection, participant, &request)
                {
                    catalog::reject_query(self, connection, &request, code);
                }
            }
            Err(error) => {
                tracing::warn!(?error, connection_id = %connection, "native controller connection failed");
                self.catalog.remove_connection(connection);
                self.source_lookup_index.remove_connection(connection);
                self.remove_incarnation(participant, connection);
            }
        }
    }

    pub(super) fn retire_native_connection(
        &mut self,
        connection: ConnectionId,
    ) -> Option<NativeService> {
        let native = self.native_connections.remove(&connection)?;
        self.catalog.remove_connection(connection);
        self.source_lookup_index.remove_connection(connection);
        if let Some(deadline) = native.deadline {
            self.native_deadlines.remove(&(deadline, connection));
        }
        Some(native)
    }

    pub(super) fn begin_native_retirement(
        &mut self,
        participant: ParticipantId,
        meta: crate::control::registry::ParticipantMeta,
        mut handler: StateProtocolHandler,
        reason: CloseReason,
    ) -> bool {
        if self.retiring_native.len() >= MAX_TERMINAL_HANDOFFS || handler.close(reason).is_err() {
            return false;
        }
        debug_assert_eq!(handler.participant, participant);
        let connection = meta.connection_id;
        let now = pulsebeam_runtime::time::Instant::now();
        let deadline = now.checked_add(TERMINAL_HANDOFF_TIMEOUT).unwrap_or(now);
        self.native_deadlines.insert((deadline, connection));
        self.service_native_retirement(
            connection,
            RetiringNative {
                handler,
                meta,
                deadline,
                cutoffs: DeleteWaiters::new(),
            },
        );
        true
    }

    fn service_native_retirement(
        &mut self,
        connection: ConnectionId,
        mut retiring: RetiringNative,
    ) {
        let now = pulsebeam_runtime::time::Instant::now();
        // Ownership and media plans have already been revoked. Only the old
        // session's bounded output handoff survives, never a retry/admission fence.
        let result = retiring.handler.service_terminal();
        // RTC admission is not a network flush. Keep the handoff alive for the
        // bounded grace period so dropping it cannot abort queued terminal bytes.
        let finished = result.is_err() || now >= retiring.deadline;
        if finished {
            self.native_deadlines
                .remove(&(retiring.deadline, connection));
            self.retire_participant_transport(
                retiring.handler.participant,
                &retiring.meta,
                retiring.cutoffs,
            );
            return;
        }
        self.retiring_native.insert(connection, retiring);
    }

    pub(super) fn finish_native_observation(
        &mut self,
        connection: ConnectionId,
        result: Result<(), crate::control::native::OutputError>,
    ) -> Option<&StateProtocolHandler> {
        let service = self.native_connections.get_mut(&connection)?;
        let native = &service.handler;
        if result.is_err() || !native.handoff.schedule() {
            tracing::warn!(?result, connection_id = %connection, "native controller observation failed");
            native.handoff.stop();
            if let Some(deadline) = service.deadline.take() {
                self.native_deadlines.remove(&(deadline, connection));
            }
            // A full readiness lane cannot carry its own failure notice.
            let deadline = pulsebeam_runtime::time::Instant::now();
            service.deadline = Some(deadline);
            self.native_deadlines.insert((deadline, connection));
            return None;
        }
        Some(native)
    }

    pub(super) fn observe_native_source(&mut self, meta: &crate::track::TrackMeta, appeared: bool) {
        let Some((participant, publisher)) = self.core.registry.get_connection(meta.connection_id)
        else {
            return;
        };
        if participant != meta.origin || publisher.scope.joined_room() != Some(meta.room) {
            return;
        }
        self.announce_ownership_change();
        self.notify_scoped_source_changed(meta);
        if appeared {
            self.wake_exact_source_waits(meta);
        }
    }

    pub(super) fn wake_exact_source_waits(&mut self, meta: &crate::track::TrackMeta) {
        self.source_lookup_index
            .queue_wake(InterestKey::Waiting(meta.room, meta.id));
    }

    pub(super) fn notify_scoped_source_changed(&mut self, meta: &crate::track::TrackMeta) {
        if let Some(track_id) = meta.track_id {
            self.source_lookup_index.source_changed(SourceLookupKey {
                room: meta.room,
                participant: meta.origin,
                kind: meta.id.kind(),
                track_id,
            });
        }
    }

    pub(super) fn observe_native_authorization(
        &mut self,
        connection: ConnectionId,
        lease: &AuthorizationLease,
    ) -> Result<(), ControllerError> {
        let native = self
            .native_connections
            .get_mut(&connection)
            .ok_or(ControllerError::GrantGone)?;
        let result = match lease.native_expiry() {
            Ok(expiry) => native.handler.model.authorization(
                expiry,
                lease.revision,
                lease.permissions().clone(),
            ),
            Err(_) => Err(crate::control::native::OutputError::InvalidObservation),
        };
        // Fence held packets before the new expiry can extend worker authority.
        if result.is_ok()
            && let Some(endpoint) = super::endpoint_for_authorization(&lease.authority)
        {
            self.lifecycle
                .fence_denied_publications(endpoint, connection, lease.permissions());
        }
        let native = self
            .finish_native_observation(connection, result.map(|_| ()))
            .ok_or(ControllerError::GrantGone)?;
        native
            .handoff
            .replace_grant(lease.revision(), lease.expiry());
        Ok(())
    }
}

#[cfg(test)]
mod source_lookup_index_tests {
    use super::*;

    #[test]
    fn selector_wakes_are_project_scoped_and_match_all_literal_components() {
        let mut index = SourceLookupIndex::default();
        let owner = ConnectionId::new();
        let project = ProjectId::new();
        let id = TrackId::new("camera").unwrap();
        let selector = SubscriptionSelector {
            project: Component::Literal(project),
            room: Component::Any,
            participant: Component::Any,
            kind: Component::Literal(TrackKind::Video),
            track: Component::Literal(id),
        };
        index.sync_selectors(owner, project, [(1, selector)].into_iter());
        let key = SourceLookupKey {
            room: ProjectRoomKey {
                project,
                room: crate::entity::RoomId::new("stage").unwrap(),
            },
            participant: ParticipantId::new("publisher").unwrap(),
            kind: TrackKind::Video,
            track_id: id,
        };
        index.source_changed(SourceLookupKey {
            room: ProjectRoomKey {
                project: ProjectId::new(),
                ..key.room
            },
            ..key
        });
        index.source_changed(SourceLookupKey {
            kind: TrackKind::Audio,
            ..key
        });
        index.source_changed(SourceLookupKey {
            track_id: TrackId::new("slides").unwrap(),
            ..key
        });
        assert!(index.wake_queue.is_empty());
        index.source_changed(key);
        index.source_changed(SourceLookupKey {
            room: ProjectRoomKey {
                room: crate::entity::RoomId::new("studio").unwrap(),
                ..key.room
            },
            ..key
        });
        assert_eq!(index.wake_queue.len(), 1);
        assert!(index.wake_again.contains(index.wake_queue.front().unwrap()));
        assert_eq!(
            index.by_source.values().next().unwrap().first(),
            Some(&(owner, 1))
        );
        index.sync_selectors(owner, project, std::iter::empty());
        assert!(index.by_source.is_empty());
        assert!(index.by_owner.is_empty());
        assert!(index.selector_refs.is_empty());
    }

    #[test]
    fn lookup_interest_wakes_coalesce_and_cleanup_with_owner_lifetimes() {
        let mut index = SourceLookupIndex::default();
        let first = ConnectionId::new();
        let second = ConnectionId::new();
        let address = pulsebeam_proto::state::LogicalSourceAddress {
            room: String::from("source-room"),
            participant_id: String::from("publisher"),
            kind: pulsebeam_proto::state::TrackKind::Data as i32,
            track_id: String::from("topic"),
        };
        let room = ProjectRoomKey {
            project: crate::entity::ProjectId::new(),
            room: crate::entity::RoomId::new(&address.room).unwrap(),
        };
        let other_project_room = ProjectRoomKey {
            project: crate::entity::ProjectId::new(),
            ..room
        };
        let key = SourceLookupKey::from_address(room.project, &address).unwrap();
        let now = Instant::now();
        let expires = index
            .refresh_reads(first, 1, now, vec![(key, None), (key, None)], None)
            .unwrap();
        let read = index.read_owner(first, key, 1, now).unwrap();
        assert_eq!(index.by_owner.len(), 1);
        assert!(index.by_source.is_empty());
        assert!(index.read_owner(first, key, 2, now).is_none());
        assert!(index.read_owner(first, key, 1, expires).is_none());
        index.set_owner((first, 1), Some(InterestKey::Exact(key)));
        index.refresh_reads(first, 1, expires, vec![(key, None)], None);
        assert_ne!(index.read_owner(first, key, 1, expires).unwrap(), read);
        assert_eq!(index.by_owner.len(), 2);
        assert_eq!(index.refresh_reads(first, 2, expires, vec![], None), None);
        index.set_owner((second, 2), Some(InterestKey::Exact(key)));
        index.source_changed(SourceLookupKey {
            room: other_project_room,
            ..key
        });
        index.source_changed(SourceLookupKey {
            kind: TrackKind::Video,
            ..key
        });
        assert!(index.wake_queue.is_empty());
        index.source_changed(key);
        assert!(!index.has_wakes());
        assert_eq!(index.by_source.values().next().unwrap().len(), 2);
        let (project, selector) = index.by_owner[&(first, InterestOwner::Resource(1))]
            .project_selector()
            .unwrap();
        assert_eq!(project, room.project);
        assert_eq!(selector.room.literal(), Some(room.room));
        assert_eq!(selector.participant.literal(), Some(key.participant));
        assert_eq!(selector.kind.literal(), Some(key.kind));
        assert_eq!(selector.track.literal(), Some(key.track_id));

        index.set_owner((first, 1), None);
        assert_eq!(index.by_source.values().next().unwrap().len(), 1);
        let publication = crate::entity::fixture_publication(first, TrackKind::Data, "topic");
        let waiting = InterestKey::Waiting(room, publication);
        assert!(waiting.project_selector().is_none());
        index.set_interest(second, InterestOwner::Preparation(2), Some(waiting));
        index.queue_wake(InterestKey::Waiting(other_project_room, publication));
        assert!(!index.has_wakes());
        index.queue_wake(waiting);
        index.queue_wake(waiting);
        assert_eq!(index.wake_queue.len(), 1);
        assert!(index.wake_again.contains(&waiting));
        index.remove_connection(second);
        assert!(index.by_source.is_empty());
        assert!(index.by_owner.is_empty());
    }
}
