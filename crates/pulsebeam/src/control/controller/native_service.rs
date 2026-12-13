use super::*;
use crate::{
    control::permissions::{Component, SubscriptionSelector},
    entity::{ProjectId, TrackId, TrackKind},
};
use pulsebeam_proto::state::CloseReason;

const NATIVE_BUDGET: usize = 32;
const MAX_TERMINAL_HANDOFFS: usize = 256;
const TERMINAL_HANDOFF_TIMEOUT: Duration = Duration::from_millis(100);
const LOOKUP_WAKE_BUDGET: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SourceLookupKey {
    room: ProjectRoomKey,
    participant: ParticipantId,
    kind: TrackKind,
    track_id: TrackId,
}

impl SourceLookupKey {
    fn from_address(
        room: ProjectRoomKey,
        address: &pulsebeam_proto::state::LogicalSourceAddress,
    ) -> Option<Self> {
        Some(Self {
            room,
            participant: ParticipantId::new(&address.participant_id).ok()?,
            kind: crate::control::native::track_kind(address.kind)?,
            track_id: TrackId::new(&address.track_id).ok()?,
        })
    }

    fn interest_keys(self) -> impl Iterator<Item = InterestKey> {
        std::iter::once(InterestKey::Exact(self)).chain(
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
                }),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum InterestKey {
    Exact(SourceLookupKey),
    Read {
        source: SourceLookupKey,
        grant: u64,
        expires: Instant,
    },
    Selector(ProjectId, SubscriptionSelector),
}

impl InterestKey {
    fn project_selector(self) -> (ProjectId, SubscriptionSelector) {
        match self {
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
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum InterestOwner {
    Resource(u64),
    Read(u64),
}

impl InterestOwner {
    fn wants_media(self, model: &crate::control::native::NativeSession) -> bool {
        match self {
            Self::Resource(reference) => model.wants_media(reference),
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

#[derive(Default)]
pub(super) struct SourceLookupIndex {
    by_source:
        std::collections::BTreeMap<InterestKey, std::collections::BTreeSet<(ConnectionId, u64)>>,
    by_owner: std::collections::BTreeMap<MediaInterestId, InterestKey>,
    next_read: u64,
    selector_refs: std::collections::HashMap<ConnectionId, Vec<u64>>,
    wake_queue: std::collections::VecDeque<InterestKey>,
    wake_queued: std::collections::BTreeSet<InterestKey>,
    wake_cursor: std::collections::BTreeMap<InterestKey, (ConnectionId, u64)>,
    wake_again: std::collections::BTreeSet<InterestKey>,
}

impl SourceLookupIndex {
    // Literal datagrams can precede any resource. Retries share one short read
    // lease, never a subscription. Only installed resources enter the wake index.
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
        requested: Vec<SourceLookupKey>,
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
        }
        for source in requested {
            if count >= LOOKUP_WAKE_BUDGET {
                break;
            }
            if self.read_owner(connection, source, revision, now).is_some() {
                continue;
            }
            let Some(next) = self.next_read.checked_add(1) else {
                break;
            };
            let Some(expires) = now.checked_add(super::regional_routing::ROUTED_READ_TTL) else {
                break;
            };
            self.next_read = next;
            self.by_owner.insert(
                (connection, InterestOwner::Read(next)),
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

    fn change(
        &mut self,
        connection: ConnectionId,
        source_room: ProjectRoomKey,
        change: crate::control::native::LookupInterestChange,
    ) {
        let next = change
            .active
            .then(|| SourceLookupKey::from_address(source_room, &change.address))
            .flatten()
            .map(InterestKey::Exact);
        self.set_owner((connection, change.reference), next);
    }

    fn set_owner(&mut self, owner: (ConnectionId, u64), next: Option<InterestKey>) {
        let id = (owner.0, InterestOwner::Resource(owner.1));
        if self.by_owner.get(&id).copied() == next {
            return;
        }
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
                InterestOwner::Resource(reference) => self.set_owner((connection, reference), None),
                InterestOwner::Read(_) => {
                    self.by_owner.remove(&owner);
                }
            }
        }
    }

    fn source_changed(&mut self, source: SourceLookupKey) {
        for key in source.interest_keys() {
            self.queue_wake(key);
        }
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
    meta: crate::control::registry::ParticipantMeta,
    deadline: pulsebeam_runtime::time::Instant,
}

impl ControllerActor {
    fn media_interest_lease(
        &self,
        owner: MediaInterestId,
        wall_now: SystemTime,
    ) -> Option<(ProjectId, SubscriptionSelector, &AuthorizationLease)> {
        let key = *self.source_lookup_index.by_owner.get(&owner)?;
        let (project, selector) = key.project_selector();
        let native = self.native_connections.get(&owner.0)?;
        let meta = self
            .core
            .registry
            .get_incarnation(native.handler.participant, owner.0)?;
        let lease = meta.authorization.as_ref()?;
        if matches!(key, InterestKey::Read { grant, expires, .. } if grant != lease.revision() || Instant::now() >= expires)
            || meta.profile != SignalingProtocol::State
            || !meta.materialized
            || meta.scope.project != project
            || lease.is_expired_at(wall_now)
            || !lease.allows_current_room()
            || !lease.matches_scope(meta.scope, native.handler.participant)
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

    pub(super) fn media_interest_matches(
        &self,
        owner: MediaInterestId,
        revision: u64,
        endpoint: EndpointKey,
        kind: TrackKind,
        track: TrackId,
        wall_now: SystemTime,
    ) -> bool {
        self.media_interest_lease(owner, wall_now)
            .is_some_and(|(project, selector, lease)| {
                lease.revision() == revision
                    && lease.permissions().allows_selector_match(
                        project,
                        selector,
                        endpoint.room,
                        endpoint.participant,
                        kind,
                        track,
                    )
            })
    }

    pub(super) fn direct_media_interest_expiry(
        &self,
        track: &crate::track::Track,
        wall_now: SystemTime,
        limit_ms: u64,
    ) -> Option<u64> {
        let meta = track.meta();
        let source = SourceLookupKey {
            room: meta.room,
            participant: meta.origin,
            kind: track.id().kind(),
            track_id: meta.track_id?,
        };
        let mut latest = None;
        for connection in self.lifecycle.enabled_exact_subscribers(track) {
            let Some(native) = self.native_connections.get(&connection) else {
                continue;
            };
            let Some(meta) = self
                .core
                .registry
                .get_incarnation(native.handler.participant, connection)
            else {
                continue;
            };
            if let Some(lease) = meta.authorization.as_ref()
                && meta.profile == SignalingProtocol::State
                && meta.materialized
                && meta.scope.project == source.room.project
                && !lease.is_expired_at(wall_now)
                && lease.allows_current_room()
                && lease.matches_scope(meta.scope, native.handler.participant)
                && lease.permissions().allows_source_at_room(
                    pulsebeam_core::auth::grants::Action::Subscribe,
                    source.room.room.as_str(),
                    Some(source.participant.as_str()),
                    track,
                )
            {
                let expiry = lease.expiry().unix_seconds().saturating_mul(1_000);
                if expiry >= limit_ms {
                    return Some(limit_ms);
                }
                latest = latest.max(Some(expiry));
            }
        }
        for key in source.interest_keys() {
            let Some(owners) = self.source_lookup_index.by_source.get(&key) else {
                continue;
            };
            for &owner in owners.iter().take(LOOKUP_WAKE_BUDGET) {
                let Some((project, selector, lease)) = self
                    .media_interest_lease((owner.0, InterestOwner::Resource(owner.1)), wall_now)
                else {
                    continue;
                };
                if self
                    .native_connections
                    .get(&owner.0)
                    .is_some_and(|native| native.handler.model.wants_media(owner.1))
                    && lease.permissions().allows_selector_match(
                        project,
                        selector,
                        source.room,
                        source.participant,
                        source.kind,
                        source.track_id,
                    )
                {
                    let expiry = lease.expiry().unix_seconds().saturating_mul(1_000);
                    if expiry >= limit_ms {
                        return Some(limit_ms);
                    }
                    latest = latest.max(Some(expiry));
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
        let external = crate::entity::RoomId::new(room).ok()?;
        let (_, meta) = self.core.registry.get_connection(connection)?;
        let project = meta.scope.project;
        let room = match &meta.authorization {
            Some(_) => external,
            #[cfg(test)]
            None => external,
            #[cfg(not(test))]
            None => return None,
        };
        Some(ProjectRoomKey { project, room })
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
            && let Some(lease) = &meta.authorization
            && lease.matches_scope(meta.scope, native.handler.participant)
        {
            return Some(lease);
        }
        // Terminal metadata can authorize exact cleanup, never prove quiescence.
        if let Some(retiring) = self.retiring_native.get(&connection)
            && retiring.meta.connection_id == connection
            && retiring.meta.profile == SignalingProtocol::State
            && let Some(lease) = &retiring.meta.authorization
            && lease.matches_scope(retiring.meta.scope, retiring.handler.participant)
        {
            return Some(lease);
        }
        if let Some(lease) = self
            .ownership
            .pending_bootstrap_lease(connection, pulsebeam_runtime::time::Instant::now())
        {
            return Some(lease);
        }
        self.materializations.iter().find_map(|work| {
            let pending = &work.pending;
            let lease = pending.authorization.as_ref()?;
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
                InterestKey::Exact(_) | InterestKey::Read { .. } => {
                    service.handler.model.source_lookup_changed();
                    service.handler.model.source_wait_changed();
                }
                InterestKey::Selector(..) => {
                    service.handler.model.selector_source_changed(reference);
                }
            }
            if !service.handler.handoff.schedule() {
                self.source_lookup_index.wake_queue.push_back(key);
                continue;
            }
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
        let lease = meta.authorization.as_ref()?;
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
                transport: meta.transport?,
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
        let room = meta.scope.joined_room();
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
        let revision = meta
            .authorization
            .as_ref()
            .map_or(0, AuthorizationLease::revision);
        let mut reads = Vec::new();
        match refresh
            .map_err(crate::control::native::InputError::from)
            .and_then(|()| {
                native.service(
                    unix_now,
                    &self.data_branches,
                    |track| {
                        let track = self.lifecycle.source_for_connection(
                            room?,
                            connection,
                            track,
                            &self.core.registry,
                        )?;
                        Some(crate::control::native::ResolvedSource {
                            track,
                            publisher: &track.meta().origin,
                        })
                    },
                    |source_room, track| {
                        let source_room = self.source_room(connection, source_room)?;
                        let track = self.lifecycle.source_for_connection(
                            source_room,
                            connection,
                            track,
                            &self.core.registry,
                        )?;
                        Some(crate::control::native::ResolvedSource {
                            track,
                            publisher: &track.meta().origin,
                        })
                    },
                    |address| {
                        use std::task::Poll;
                        let Some(room) = self.source_room(connection, &address.room) else {
                            return Poll::Pending;
                        };
                        if let Some(track) = self.lifecycle.source_by_address(
                            room,
                            connection,
                            address,
                            &self.core.registry,
                        ) {
                            return Poll::Ready(Some(crate::control::native::ResolvedSource {
                                track,
                                publisher: &track.meta().origin,
                            }));
                        }
                        if self.regional_routing.is_none() {
                            return Poll::Ready(None);
                        }
                        let Some(source) = SourceLookupKey::from_address(room, address) else {
                            return Poll::Pending;
                        };
                        if let Some(owner) = self
                            .source_lookup_index
                            .read_owner(connection, source, revision, now)
                        {
                            if self.regional_selector_empty_confirmed(owner, revision, now) {
                                return Poll::Ready(None);
                            }
                        } else {
                            reads.push(source);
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
                        page.empty_confirmed = self.regional_selector_empty_confirmed(
                            (connection, InterestOwner::Resource(reference)),
                            revision,
                            now,
                        );
                        Some(page)
                    },
                )
            }) {
            Ok(wake) => {
                for change in native.model.take_lookup_changes() {
                    if let Some(source_room) = self.source_room(connection, &change.address.room) {
                        self.source_lookup_index
                            .change(connection, source_room, change);
                    }
                }
                self.source_lookup_index.sync_selectors(
                    connection,
                    project,
                    native.model.selector_interests(),
                );
                let deadline = native
                    .model
                    .deadline()
                    .into_iter()
                    .chain(native.successor_refresh)
                    .chain(
                        self.source_lookup_index
                            .refresh_reads(connection, revision, now, reads),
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
                if wake {
                    self.wake_native_endpoint(connection);
                }
            }
            Err(error) => {
                if matches!(
                    error,
                    crate::control::native::InputError::Output(
                        crate::control::native::OutputError::ProgressExpired
                    )
                ) {
                    metrics::counter!("native_signaling_handoff_failure", "lane" => "output_deadline")
                        .increment(1);
                }
                tracing::warn!(?error, connection_id = %connection, "native controller connection failed");
                self.catalog.remove_connection(connection);
                self.source_lookup_index.remove_connection(connection);
                self.remove_incarnation(participant, connection);
            }
        }
    }

    pub(super) fn wake_native_endpoint(&mut self, connection_id: ConnectionId) {
        if let Some((_, meta)) = self.core.registry.get_connection(connection_id) {
            self.command_backlog
                .push_back((meta.shard_id, ShardCommand::NativeReady { connection_id }));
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
        if self.retiring_native.len() >= MAX_TERMINAL_HANDOFFS
            || meta.transport.is_none()
            || handler.close(reason).is_err()
        {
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
            self.retire_participant_transport(retiring.handler.participant, &retiring.meta);
            return;
        }
        if matches!(result, Ok(true)) {
            // Wake terminal output by the retained location, even after registry removal.
            self.command_backlog.push_back((
                retiring.meta.shard_id,
                ShardCommand::NativeReady {
                    connection_id: connection,
                },
            ));
        }
        self.retiring_native.insert(connection, retiring);
    }

    pub(super) fn finish_native_observation(
        &mut self,
        connection: ConnectionId,
        result: Result<(), crate::control::native::OutputError>,
    ) {
        let Some(service) = self.native_connections.get_mut(&connection) else {
            return;
        };
        let native = &service.handler;
        if result.is_err() || !native.handoff.schedule() {
            tracing::warn!(?result, connection_id = %connection, "native controller observation failed");
            native.handoff.stop();
            let wake = native.handoff.wake_endpoint();
            if let Some(deadline) = service.deadline.take() {
                self.native_deadlines.remove(&(deadline, connection));
            }
            // A full readiness lane cannot carry its own failure notice.
            let deadline = pulsebeam_runtime::time::Instant::now();
            service.deadline = Some(deadline);
            self.native_deadlines.insert((deadline, connection));
            if wake {
                self.wake_native_endpoint(connection);
            }
        }
    }

    pub(super) fn observe_native_source(&mut self, meta: &crate::track::TrackMeta, appeared: bool) {
        let Some((participant, publisher)) = self.core.registry.get_connection(meta.connection_id)
        else {
            return;
        };
        if participant != meta.origin || publisher.scope.joined_room() != Some(meta.room) {
            return;
        }
        self.notify_scoped_source_changed(meta);
        if appeared {
            self.wake_exact_source_waits(meta);
        }
    }

    pub(super) fn wake_exact_source_waits(&mut self, meta: &crate::track::TrackMeta) {
        let connections: Vec<_> = self
            .core
            .registry
            .ordered_participants_in_room(&meta.room, None)
            .map(|(_, _, peer)| peer.connection_id)
            .collect();
        for connection in connections {
            self.wake_exact_receiver(connection, meta);
        }
    }

    pub(super) fn wake_exact_receiver(
        &mut self,
        connection: ConnectionId,
        meta: &crate::track::TrackMeta,
    ) {
        if let Some(service) = self.native_connections.get_mut(&connection)
            && service.handler.model.notify_waiting_source(meta.id)
        {
            self.finish_native_observation(connection, Ok(()));
        }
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
    ) {
        let Some(NativeService {
            handler: native, ..
        }) = self.native_connections.get_mut(&connection)
        else {
            return;
        };
        let result = match lease.native_expiry() {
            Ok(expiry) => {
                native
                    .model
                    .authorization(expiry, lease.revision, lease.permissions().clone())
            }
            Err(_) => Err(crate::control::native::OutputError::InvalidObservation),
        };
        self.finish_native_observation(connection, result.map(|_| ()));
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
        let change = |reference, active| crate::control::native::LookupInterestChange {
            reference,
            address: address.clone(),
            active,
        };

        let room = ProjectRoomKey {
            project: crate::entity::ProjectId::new(),
            room: crate::entity::RoomId::new(&address.room).unwrap(),
        };
        let other_project_room = ProjectRoomKey {
            project: crate::entity::ProjectId::new(),
            ..room
        };
        let key = SourceLookupKey::from_address(room, &address).unwrap();
        let now = Instant::now();
        let expires = index.refresh_reads(first, 1, now, vec![key, key]).unwrap();
        let read = index.read_owner(first, key, 1, now).unwrap();
        assert_eq!(index.by_owner.len(), 1);
        assert!(index.by_source.is_empty());
        assert!(index.read_owner(first, key, 2, now).is_none());
        assert!(index.read_owner(first, key, 1, expires).is_none());
        index.change(first, room, change(1, true));
        index.refresh_reads(first, 1, expires, vec![key]);
        assert_ne!(index.read_owner(first, key, 1, expires).unwrap(), read);
        assert_eq!(index.by_owner.len(), 2);
        assert_eq!(index.refresh_reads(first, 2, expires, vec![]), None);
        index.change(second, room, change(2, true));
        index.source_changed(SourceLookupKey {
            room: other_project_room,
            ..key
        });
        index.source_changed(SourceLookupKey {
            kind: TrackKind::Video,
            ..key
        });
        assert!(index.wake_queue.is_empty());
        for _ in 0..2 {
            index.source_changed(key);
        }
        assert_eq!(index.wake_queue.len(), 1);
        assert!(index.wake_again.contains(index.wake_queue.front().unwrap()));
        assert_eq!(index.by_source.values().next().unwrap().len(), 2);
        let (project, selector) =
            index.by_owner[&(first, InterestOwner::Resource(1))].project_selector();
        assert_eq!(project, room.project);
        assert_eq!(selector.room.literal(), Some(room.room));
        assert_eq!(selector.participant.literal(), Some(key.participant));
        assert_eq!(selector.kind.literal(), Some(key.kind));
        assert_eq!(selector.track.literal(), Some(key.track_id));

        index.change(first, room, change(1, false));
        assert_eq!(index.by_source.values().next().unwrap().len(), 1);
        index.remove_connection(second);
        assert!(index.by_source.is_empty());
        assert!(index.by_owner.is_empty());
    }
}
