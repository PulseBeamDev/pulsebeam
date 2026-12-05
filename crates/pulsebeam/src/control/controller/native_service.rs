use super::*;
use crate::{
    control::permissions::SubscriptionSelector,
    entity::{ProjectId, TrackId, TrackKind},
};
use pulsebeam_fabric::selector::{SourceWatch, SourceWatches};
use pulsebeam_proto::state::CloseReason;

const NATIVE_BUDGET: usize = 32;
const MAX_TERMINAL_HANDOFFS: usize = 256;
const TERMINAL_HANDOFF_TIMEOUT: Duration = Duration::from_millis(100);
const LOOKUP_WAKE_BUDGET: usize = 32;

type NativeSourceWatch =
    SourceWatch<ProjectId, crate::entity::RoomId, ParticipantId, TrackKind, TrackId>;
pub(super) type NativeSourceWatches = SourceWatches<ConnectionId, NativeSourceWatch>;

fn lookup_name(
    room: ProjectRoomKey,
    address: &pulsebeam_proto::state::LogicalSourceAddress,
) -> Option<crate::control::topology::NamedTrack> {
    Some(crate::control::topology::NamedTrack {
        room: room.room,
        participant: ParticipantId::new(&address.participant_id).ok()?,
        kind: crate::control::native::track_kind(address.kind)?,
        track: TrackId::new(&address.track_id).ok()?,
    })
}

pub(super) type MediaInterestId = (ConnectionId, u64);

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

pub(super) struct RetiringNative {
    handler: StateProtocolHandler,
    meta: crate::control::registry::ParticipantMeta,
    deadline: pulsebeam_runtime::time::Instant,
}

impl ControllerActor<'_> {
    fn media_interest_lease(
        &self,
        owner: MediaInterestId,
        wall_now: SystemTime,
    ) -> Option<(ProjectId, SubscriptionSelector, &AuthorizationLease)> {
        let (project, selector) = self.source_watches.watch(owner)?.scope();
        let native = self.native_connections.get(&owner.0)?;
        let meta = self
            .core
            .registry
            .get_incarnation(native.handler.participant, owner.0)?;
        let lease = meta.authorization.as_ref()?;
        if meta.profile != SignalingProtocol::State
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
            wants_media: self
                .native_connections
                .get(&owner.0)?
                .handler
                .model
                .wants_media(owner.1),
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
                            native.handler.model.wants_media(sent.owner.1) == sent.wants_media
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
        let room = track.meta().room;
        let source = crate::control::topology::named_track(track)?;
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
                && meta.scope.project == room.project
                && !lease.is_expired_at(wall_now)
                && lease.allows_current_room()
                && lease.matches_scope(meta.scope, native.handler.participant)
                && lease.permissions().allows_source_at_room(
                    pulsebeam_core::auth::grants::Action::Subscribe,
                    room.room.as_str(),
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
        for owner in self
            .source_watches
            .matching_owners(room.project, source, LOOKUP_WAKE_BUDGET)
        {
            let Some((project, selector, lease)) = self.media_interest_lease(owner, wall_now)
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
                    room,
                    source.participant,
                    source.kind,
                    source.track,
                )
            {
                let expiry = lease.expiry().unix_seconds().saturating_mul(1_000);
                if expiry >= limit_ms {
                    return Some(limit_ms);
                }
                latest = latest.max(Some(expiry));
            }
        }
        latest
    }

    pub(super) fn media_interest_page(
        &self,
        after: Option<MediaInterestId>,
        wall_now: SystemTime,
    ) -> (Vec<MediaInterest>, Option<MediaInterestId>) {
        let mut owners = self.source_watches.owners_after(after);
        let mut result = Vec::new();
        let mut last = None;
        for owner in owners.by_ref().take(LOOKUP_WAKE_BUDGET) {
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
            let Some(connection) = self
                .native_ready
                .as_mut()
                .and_then(|lane| lane.rx.try_recv().ok())
            else {
                break;
            };
            self.service_native_connection(connection);
        }
    }

    pub(super) fn is_regional_selector_interest(&self, owner: MediaInterestId) -> bool {
        matches!(
            self.source_watches.watch(owner),
            Some(SourceWatch::Selector(..))
        )
    }

    pub(super) fn observe_regional_selector_coverage(&mut self, owner: MediaInterestId) {
        self.source_watches.observe_selector_coverage(owner);
    }

    fn service_lookup_wakes(&mut self) {
        for _ in 0..LOOKUP_WAKE_BUDGET {
            let mut missing = None;
            if !self
                .source_watches
                .service_next(|(connection, reference), watch| {
                    let Some(service) = self.native_connections.get_mut(&connection) else {
                        missing = Some(connection);
                        return true;
                    };
                    match watch {
                        SourceWatch::Exact(..) => {
                            service.handler.model.source_lookup_changed();
                            service.handler.model.source_wait_changed();
                        }
                        SourceWatch::Selector(..) => {
                            service.handler.model.selector_source_changed(reference);
                        }
                    }
                    service.handler.handoff.schedule()
                })
            {
                break;
            }
            if let Some(connection) = missing {
                self.source_watches.remove_connection(connection);
            }
        }
    }

    fn receipt_claim(
        &self,
        meta: &crate::control::registry::ParticipantMeta,
        wall_now: SystemTime,
    ) -> Option<(EndpointKey, ownership::ClaimRank)> {
        if self.network.receipt_trust.is_none() || meta.profile != SignalingProtocol::State {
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
            self.source_watches.remove_connection(connection);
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
                && let Some(trust) = self.network.receipt_trust.as_deref_mut()
            {
                if let Ok(receipt) =
                    ownership::receipt::issue_accepted(trust, endpoint, claim, unix_now)
                {
                    refresh = native.model.successor_receipt(receipt);
                }
                native.successor_refresh = now.checked_add(Duration::from_secs(60));
            }
        }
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
                        let source_room = self.source_room(connection, &address.room)?;
                        let track = self.lifecycle.source_by_address(
                            source_room,
                            connection,
                            address,
                            &self.core.registry,
                        )?;
                        Some(crate::control::native::ResolvedSource {
                            track,
                            publisher: &track.meta().origin,
                        })
                    },
                    |reference, permissions, selector, after| {
                        let mut page = self.lifecycle.scan_selector(
                            connection,
                            permissions,
                            selector,
                            after,
                            &self.core.registry,
                        )?;
                        let revision = meta
                            .authorization
                            .as_ref()
                            .map_or(0, AuthorizationLease::revision);
                        page.empty_confirmed = self.regional_selector_empty_confirmed(
                            (connection, reference),
                            revision,
                            now,
                        );
                        Some(page)
                    },
                )
            }) {
            Ok(wake) => {
                self.catalog.sync(
                    connection,
                    participant,
                    native.model.catalog.requests().cloned().collect(),
                );
                for change in native.model.take_lookup_changes() {
                    if let Some(source_room) = self.source_room(connection, &change.address.room) {
                        let name = change
                            .active
                            .then(|| lookup_name(source_room, &change.address))
                            .flatten();
                        self.source_watches.set_exact(
                            (connection, change.reference),
                            source_room.project,
                            name,
                        );
                    }
                }
                self.source_watches.sync_selectors(
                    connection,
                    project,
                    native.model.selector_interests(),
                );
                let deadline = native
                    .model
                    .deadline()
                    .into_iter()
                    .chain(native.successor_refresh)
                    .min();
                if let Some(deadline) = deadline {
                    self.native_deadlines.insert((deadline, connection));
                }
                self.native_connections.insert(
                    connection,
                    NativeService {
                        handler: native,
                        deadline,
                    },
                );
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
                self.source_watches.remove_connection(connection);
                self.remove_incarnation(participant, connection);
            }
        }
    }

    fn wake_native_endpoint(&mut self, connection_id: ConnectionId) {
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
        self.source_watches.remove_connection(connection);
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
            let Some(service) = self.native_connections.get_mut(&connection) else {
                continue;
            };
            if service.handler.model.notify_waiting_source(meta.id) {
                self.finish_native_observation(connection, Ok(()));
            }
        }
    }

    pub(super) fn notify_scoped_source_changed(&mut self, meta: &crate::track::TrackMeta) {
        if let Some(track_id) = meta.track_id {
            self.source_watches.observe_source(
                meta.room.project,
                crate::control::topology::NamedTrack {
                    room: meta.room.room,
                    participant: meta.origin,
                    kind: meta.id.kind(),
                    track: track_id,
                },
            );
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
