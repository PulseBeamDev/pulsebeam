use pulsebeam_proto::native::ResourceCarrier;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Bound::{Excluded, Unbounded};

use pulsebeam_proto::prelude::Message;
use pulsebeam_proto::state::{self as wire, validation};

use crate::entity::{ConnectionId, ProjectId, PublicationKey};
use crate::track::Track;

use super::{ExecutionDisposition, ResourceExecution, ResourcePermissions};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Session,
    Owned(u64),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InputError {
    #[error("resource request refused: {0:?}")]
    Resource(Refusal),
    #[error("native execution command failed: {0}")]
    Output(#[from] OutputError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OutputError {
    #[error("required source or execution facts are unavailable")]
    InvalidObservation,
    #[error("retained control work exhausted")]
    Capacity,
    #[error("current grant has expired")]
    AuthorizationExpired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Preparation {
    pub(crate) reference: u64,
    pub(crate) revision: u64,
    grant_revision: u64,
    sequence: u64,
    started_at: pulsebeam_runtime::time::Instant,
}

impl Preparation {
    pub(crate) fn scope(self) -> crate::participant::policy::ExecutionScope {
        crate::participant::policy::ExecutionScope {
            binding: self.reference,
            sequence: self.sequence,
            authorization: self.grant_revision,
        }
    }

    fn stamp(self) -> (u64, u64, u64) {
        (self.revision, self.grant_revision, self.sequence)
    }

    fn bytes() -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(crate::participant::Connection::native_execution_metadata_bytes())
    }
}

pub(crate) struct ExecutionCommand {
    action: ExecutionAction,
    prior_storage: Option<u64>,
}

pub(crate) enum ExecutionAction {
    Prepare {
        work: Preparation,
        resource: crate::control::native::PreparedResource,
    },
    Retire(crate::participant::policy::ExecutionScope),
    Cutoff {
        reference: u64,
        success: bool,
    },
}

impl ExecutionCommand {
    pub(crate) fn into_action(self) -> ExecutionAction {
        self.action
    }

    pub(super) fn cutoff(reference: u64, success: bool) -> Self {
        Self::restrictive(ExecutionAction::Cutoff { reference, success })
    }

    fn restrictive(action: ExecutionAction) -> Self {
        Self {
            action,
            prior_storage: None,
        }
    }

    pub(super) fn storage_released(&mut self, binding: u64, sequence: u64) {
        if let ExecutionAction::Prepare { work, .. } = &self.action
            && work.reference == binding
            && self.prior_storage == Some(sequence)
        {
            self.prior_storage = None;
        }
    }
}

struct ProjectedExecution {
    work: Preparation,
    live: wire::LiveResource,
}

struct ReceiverSource {
    participant: wire::Participant,
    track: wire::Track,
}

impl ReceiverSource {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.participant.encoded_len())
            .saturating_add(self.track.encoded_len())
    }
}

struct Owned {
    receiver_source: Option<Box<ReceiverSource>>,
    receiver_binding: Option<crate::participant::policy::ReceiverBinding>,
    declaration: wire::ResourceSpec,
    change: replay::Operation,
    active: Option<(u64, u64, u64)>,
    queued: bool,
    retired: bool,
    cutoff_pending: bool,
    cutoff_reason: wire::AbsenceReason,
    execution_bytes: usize,
    // Paid command ownership, not an installed or applied revision.
    storage_sequence: u64,
}

struct Row {
    value: wire::ConfirmedState,
    owned: Option<Owned>,
    ordinal: u64,
    version: u64,
}

impl Row {
    fn subscription(&self) -> Option<&wire::SubscriptionSpec> {
        match self.owned.as_ref()?.declaration.declaration.as_ref()? {
            wire::resource_spec::Declaration::Subscription(spec) => Some(spec),
            _ => None,
        }
    }

    fn receiver_source(&self) -> Option<(&wire::Participant, &wire::Track)> {
        // Preparation releases its source reservation once the confirmed row owns it.
        if let Some(source) = self.owned.as_ref()?.receiver_source.as_ref() {
            return Some((&source.participant, &source.track));
        }
        match &self.value.value {
            Some(wire::confirmed_state::Value::Owned(live)) => {
                live.participant.as_ref().zip(live.track.as_ref())
            }
            _ => None,
        }
    }
}

mod datagram;
mod incident;
pub(in crate::control) mod page;
use pulsebeam_endpoint::client::native::{
    failure,
    replay::{self, Refusal},
};
mod revocation;
mod selectors;
mod source_wait;
use revocation::PermissionSweep;
use source_wait::SourceWait;

// Shared storage budget for retained control work and standalone lifetime history.
const STATE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PUBLICATIONS: usize = 64;
const SELECT_WORK: usize = 32;

pub(crate) struct NativeSession {
    connection_identity: Option<(ProjectId, ConnectionId)>,
    selectors: selectors::Selectors,
    rows: BTreeMap<Key, Row>,
    order: BTreeMap<u64, Key>,
    publications: BTreeMap<(i32, String), u64>,
    replay: replay::Reducer,
    successor: Option<wire::SuccessorReceipt>,
    carrier: ResourceCarrier,
    preparations: VecDeque<u64>,
    source_waits: BTreeMap<u64, SourceWait>,
    source_deadlines: BTreeSet<(pulsebeam_runtime::time::Instant, u64)>,
    source_ready: BTreeSet<u64>,
    source_scan: bool,
    source_rescan: bool,
    source_cursor: Option<u64>,
    execution_sequence: u64,
    version: u64,
    ordinal: u64,
    lookup_changes: BTreeSet<u64>,
    grant_revision: u64,
    permissions: ResourcePermissions,
    permission_sweep: Option<PermissionSweep>,
    closed: bool,
    retained_bytes: usize,
}

impl NativeSession {
    pub(super) fn new(
        generation: NonZeroU64,
        capacity: NonZeroUsize,
        carrier: ResourceCarrier,
    ) -> Self {
        Self {
            connection_identity: None,
            selectors: Default::default(),
            rows: BTreeMap::new(),
            order: BTreeMap::new(),
            publications: BTreeMap::new(),
            replay: replay::Reducer::new(generation, capacity),
            successor: None,
            carrier,
            preparations: VecDeque::new(),
            source_waits: BTreeMap::new(),
            source_deadlines: BTreeSet::new(),
            source_ready: BTreeSet::new(),
            source_scan: false,
            source_rescan: false,
            source_cursor: None,
            execution_sequence: 0,
            version: 0,
            ordinal: 0,
            lookup_changes: BTreeSet::new(),
            grant_revision: 0,
            permissions: ResourcePermissions::Denied,
            permission_sweep: None,
            closed: false,
            retained_bytes: 0,
        }
    }

    pub(super) fn generation(&self) -> NonZeroU64 {
        self.replay.generation()
    }

    fn charge(&mut self, previous: usize, next: usize) -> Result<(), OutputError> {
        let bytes = self
            .retained_bytes
            .checked_sub(previous)
            .and_then(|bytes| bytes.checked_add(next))
            .ok_or(OutputError::Capacity)?;
        if bytes > STATE_BYTES {
            return Err(OutputError::Capacity);
        }
        self.retained_bytes = bytes;
        Ok(())
    }

    fn next_version(&mut self) -> Result<u64, OutputError> {
        self.version = self.version.checked_add(1).ok_or(OutputError::Capacity)?;
        Ok(self.version)
    }

    fn put(&mut self, key: Key, value: wire::ConfirmedState) -> Result<(), OutputError> {
        let row = self.rows.get(&key);
        if row.is_some_and(|row| row.value == value) {
            return Ok(());
        }
        let previous = row.map_or(0, |row| confirmed_bytes(&row.value));
        let overhead = if row.is_some() { 0 } else { ROW_BYTES };
        let changed = match (&key, row) {
            (Key::Owned(reference), Some(row))
                if row.subscription().is_some()
                    && active_execution(&row.value) != active_execution(&value)
                    && !self.lookup_changes.contains(reference) =>
            {
                Some(*reference)
            }
            _ => None,
        };
        if matches!(key, Key::Session) {
            self.source_wait_changed();
        }
        let pending = changed.map_or(0, |_| size_of::<u64>());
        self.charge(
            previous,
            confirmed_bytes(&value)
                .saturating_add(overhead)
                .saturating_add(pending),
        )?;
        if let Some(reference) = changed {
            self.lookup_changes.insert(reference);
        }
        let version = self.next_version()?;
        if let Some(row) = self.rows.get_mut(&key) {
            if let (Some(context), Key::Owned(owned)) = (self.connection_identity, &key) {
                incident::subscription_changed(context, *owned, row, &value);
            }
            row.value = value;
            row.version = version;
            if let Key::Owned(resource) = key {
                self.publish_result(resource)?;
            }
            return Ok(());
        }
        self.ordinal = self.ordinal.checked_add(1).ok_or(OutputError::Capacity)?;
        self.order.insert(self.ordinal, key.clone());
        self.rows.insert(
            key,
            Row {
                value,
                owned: None,
                ordinal: self.ordinal,
                version,
            },
        );
        Ok(())
    }

    fn receiver_status(
        execution: &crate::participant::policy::ReceiverExecution,
    ) -> wire::ExecutionStatus {
        if !execution.enabled {
            wire::ExecutionStatus::Disabled
        } else if execution.ready {
            wire::ExecutionStatus::Installed
        } else {
            wire::ExecutionStatus::WaitingForSource
        }
    }
    fn observe_receiver_execution(
        &mut self,
        reference: u64,
        execution: &crate::participant::policy::ReceiverExecution,
    ) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        let Some(row) = self.rows.get(&key) else {
            return Ok(());
        };
        let Some(owned) = row.owned.as_ref().filter(|owned| !owned.retired) else {
            return Ok(());
        };
        if !super::receiver_target(&owned.declaration)
            .is_ok_and(|target| target.source == execution.source)
            || active_execution(&row.value) != execution.enabled
        {
            return Ok(());
        }
        let mut value = row.value.clone();
        let Some(wire::confirmed_state::Value::Owned(live)) = &mut value.value else {
            return Ok(());
        };
        live.execution = Self::receiver_status(execution) as i32;
        self.put(key, value)
    }

    pub(crate) fn observe_resource(
        &mut self,
        observation: crate::participant::policy::ResourceObservation,
    ) -> Result<Option<ExecutionCommand>, OutputError> {
        use crate::participant::policy::ResourceObservation;
        let binding = match &observation {
            ResourceObservation::Activity { binding, .. }
            | ResourceObservation::Receiver { binding, .. }
            | ResourceObservation::ReceiverBinding { binding, .. }
            | ResourceObservation::Ended { binding }
            | ResourceObservation::Released { binding }
            | ResourceObservation::StorageReleased { binding, .. } => *binding,
        };
        if !self
            .rows
            .get(&Key::Owned(binding))
            .is_some_and(|row| row.owned.is_some())
        {
            return Ok(None);
        }
        match observation {
            ResourceObservation::Activity { binding, active } => {
                self.observe_activity(binding, active)?;
            }
            ResourceObservation::Receiver { binding, execution } => {
                self.observe_receiver_execution(binding, &execution)?;
            }
            ResourceObservation::ReceiverBinding { binding, state } => {
                if let Some(owned) = self
                    .rows
                    .get_mut(&Key::Owned(binding))
                    .and_then(|row| row.owned.as_mut())
                {
                    owned.receiver_binding = if owned.retired { None } else { state };
                }
            }
            ResourceObservation::Ended { binding } => {
                if self
                    .rows
                    .get(&Key::Owned(binding))
                    .and_then(|row| row.owned.as_ref())
                    .is_some_and(|owned| owned.retired)
                {
                    return Ok(None);
                }
                self.source_ended(binding)?;
                return self.retirement_command(binding).map(Some);
            }
            ResourceObservation::Released { binding } => {
                self.reserve_execution(binding, 0)?;
                self.cutoff_complete(binding)?;
            }
            ResourceObservation::StorageReleased { binding, sequence } => {
                if sequence != 0
                    && self
                        .rows
                        .get(&Key::Owned(binding))
                        .and_then(|row| row.owned.as_ref())
                        .is_some_and(|owned| owned.storage_sequence == sequence)
                {
                    self.reserve_execution(binding, 0)?;
                }
            }
        }
        Ok(None)
    }

    fn observe_activity(&mut self, reference: u64, active: bool) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        let Some(row) = self.rows.get(&key) else {
            return Ok(());
        };
        if row.owned.as_ref().is_none_or(|owned| owned.retired) {
            return Ok(());
        }
        let mut value = row.value.clone();
        let Some(wire::confirmed_state::Value::Owned(live)) = &mut value.value else {
            return Ok(());
        };
        if live.activity.is_none() {
            return Err(OutputError::InvalidObservation);
        }
        live.activity = Some(if active {
            wire::MediaActivity::Active
        } else {
            wire::MediaActivity::Idle
        } as i32);
        self.put(key, value)
    }

    pub(crate) fn authorization(
        &mut self,
        expires: i64,
        revision: u64,
        permissions: ResourcePermissions,
    ) -> Result<bool, OutputError> {
        if self.closed || revision <= self.grant_revision {
            return Ok(false);
        }
        let changed = self.permissions != permissions;
        if changed {
            self.permissions = permissions;
            self.permissions_changed();
            self.reset_selector_scans()?;
        }
        self.grant_revision = revision;
        self.put(
            Key::Session,
            confirmed(wire::confirmed_state::Value::Session(wire::SessionState {
                authorization: Some(wire::Authorization {
                    expires_at_unix_seconds: expires,
                    revision,
                }),
                closed: None,
                diagnostic: String::new(),
                successor_receipt: None,
            })),
        )?;
        Ok(changed)
    }

    pub(super) fn session_state(&self) -> Option<&wire::SessionState> {
        match self.rows.get(&Key::Session)?.value.value.as_ref()? {
            wire::confirmed_state::Value::Session(session) => Some(session),
            _ => None,
        }
    }

    pub(crate) fn current_successor_receipt(
        &self,
        unix_now: u64,
    ) -> Option<&wire::SuccessorReceipt> {
        if !self.authorization_current(unix_now) {
            return None;
        }
        self.successor
            .as_ref()
            .filter(|receipt| unix_now < receipt.expires_at_unix_seconds)
    }

    pub(crate) fn successor_receipt(
        &mut self,
        receipt: wire::SuccessorReceipt,
    ) -> Result<(), OutputError> {
        if self.closed || self.session_state().is_none() {
            return Err(OutputError::InvalidObservation);
        }
        self.successor = Some(receipt);
        Ok(())
    }

    pub(crate) fn close(&mut self, reason: wire::CloseReason) -> Result<(), OutputError> {
        self.closed = true;
        self.successor = None;
        let Some(row) = self.rows.get(&Key::Session) else {
            return Ok(());
        };
        let Some(wire::confirmed_state::Value::Session(mut session)) = row.value.value.clone()
        else {
            return Err(OutputError::InvalidObservation);
        };
        session.closed = Some(reason as i32);
        self.put(
            Key::Session,
            confirmed(wire::confirmed_state::Value::Session(session)),
        )
    }

    fn apply_change(
        &mut self,
        change: replay::Operation,
        spec: Option<wire::ResourceSpec>,
    ) -> Result<bool, OutputError> {
        let reference = change.resource();
        let revision = change.revision();
        let key = Key::Owned(reference);
        let Some(spec) = spec else {
            let owned = self
                .rows
                .get_mut(&key)
                .and_then(|row| row.owned.as_mut())
                .ok_or(OutputError::InvalidObservation)?;
            owned.change = change;
            if selector_spec(&owned.declaration).is_some() {
                self.finish_selector(reference, wire::AbsenceReason::Removed)?;
                return Ok(false);
            }
            owned.retired = true;
            owned.cutoff_pending = true;
            owned.cutoff_reason = wire::AbsenceReason::Removed;
            return Ok(true);
        };
        let existing = self.rows.get(&key).and_then(|row| row.owned.as_ref());
        let invalid = validation::validate_spec(&spec).is_err()
            || matches!(
                spec.declaration.as_ref(),
                Some(wire::resource_spec::Declaration::Subscription(subscription))
                    if crate::entity::RoomId::new(&subscription.source_room).is_err()
            )
            || existing.is_some_and(|owned| {
                !validation::declarations_equivalent(&owned.declaration, &spec)
            });
        if invalid {
            self.reject_change(change, wire::FailureCode::InvalidConfiguration)?;
            return Ok(false);
        }
        if !self.permits_owned_intent(&spec) {
            if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
                owned.change = change;
                if selector_spec(&owned.declaration).is_some() {
                    self.finish_selector(reference, wire::AbsenceReason::PermissionRevoked)?;
                } else {
                    self.revoke(reference)?;
                    return Ok(true);
                }
            } else {
                self.reject_change(change, wire::FailureCode::PermissionDenied)?;
            }
            return Ok(false);
        }
        let is_new = existing.is_none();
        if let Some(label) = publication_key(&spec)
            && self
                .publications
                .get(&label)
                .is_some_and(|owner| *owner != reference)
        {
            self.reject_change(change, wire::FailureCode::InvalidConfiguration)?;
            return Ok(false);
        }
        if (selector_spec(&spec).is_some() && is_new && self.selectors.full())
            || (publication_key(&spec).is_some()
                && is_new
                && self.publications.len() >= MAX_PUBLICATIONS)
        {
            self.reject_change(change, wire::FailureCode::CapacityExceeded)?;
            return Ok(false);
        }
        let selector = selector_spec(&spec).is_some();
        let previous = existing.map_or(0, |owned| owned.declaration.encoded_len());
        self.charge(previous, spec.encoded_len())?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.change = change;
            owned.declaration = spec;
        } else {
            self.put(key.clone(), absence(0, wire::AbsenceReason::Gone, None))?;
            if let Some(label) = publication_key(&spec) {
                self.publications.insert(label, reference);
            }
            let row = self
                .rows
                .get_mut(&key)
                .ok_or(OutputError::InvalidObservation)?;
            row.owned = Some(Owned {
                receiver_source: None,
                receiver_binding: None,
                declaration: spec,
                change,
                active: None,
                queued: false,
                retired: false,
                cutoff_pending: false,
                cutoff_reason: wire::AbsenceReason::Removed,
                execution_bytes: 0,
                storage_sequence: 0,
            });
        }
        if selector {
            self.project_selector(reference, revision)?;
        } else {
            self.queue_preparation(reference);
        }
        Ok(false)
    }

    fn finish_selector(
        &mut self,
        reference: u64,
        reason: wire::AbsenceReason,
    ) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        self.selectors.remove(reference);
        let owned = self
            .rows
            .get_mut(&key)
            .and_then(|row| row.owned.as_mut())
            .ok_or(OutputError::InvalidObservation)?;
        let revision = owned.change.revision();
        owned.retired = true;
        owned.cutoff_pending = false;
        owned.cutoff_reason = reason;
        self.put(key.clone(), absence(revision, reason, None))?;
        self.collect(&key)
    }

    // A rejected policy change leaves the prior installation and its demand intact.
    fn active_receiver(&self, reference: u64) -> Option<(&wire::Track, crate::entity::TrackKind)> {
        let row = self.rows.get(&Key::Owned(reference))?;
        let owned = row.owned.as_ref()?;
        if owned.retired || !active_execution(&row.value) {
            return None;
        }
        let subscription = row.subscription()?;
        let wire::confirmed_state::Value::Owned(live) = row.value.value.as_ref()? else {
            return None;
        };
        let track = live.track.as_ref()?;
        if track.publication_id != subscription.publication_id
            || track.room_id != subscription.source_room
            || !self.permissions.can_subscribe(
                &subscription.source_room,
                live.participant.as_ref()?,
                track,
            )
        {
            return None;
        }
        Some((track, super::track_kind(subscription.kind)?))
    }

    #[cfg(test)]
    pub(in crate::control) fn receives_publication(
        &self,
        reference: u64,
        publication: &str,
    ) -> bool {
        self.active_receiver(reference)
            .is_some_and(|(track, _)| track.publication_id == publication)
    }

    #[cfg(test)]
    pub(in crate::control) fn wants_media(&self, reference: u64) -> bool {
        self.active_receiver(reference).is_some()
            || self.rows.get(&Key::Owned(reference)).is_some_and(|row| {
                row.owned.as_ref().is_some_and(|owned| !owned.retired)
                    && matches!(
                        row.value.value,
                        Some(wire::confirmed_state::Value::SubscriptionSelector(_))
                    )
            })
    }

    fn mark_lookup_change(&mut self, reference: u64) -> Result<(), OutputError> {
        if !self.lookup_changes.contains(&reference) {
            self.charge(0, size_of::<u64>())?;
            self.lookup_changes.insert(reference);
        }
        Ok(())
    }

    pub(in crate::control) fn take_lookup_changes(
        &mut self,
    ) -> impl Iterator<
        Item = (
            u64,
            Option<crate::control::topology::NamedTrack>,
            Option<(crate::entity::RoomId, PublicationKey)>,
        ),
    > + '_ {
        let changes = std::mem::take(&mut self.lookup_changes);
        self.retained_bytes = self
            .retained_bytes
            .saturating_sub(changes.len().saturating_mul(size_of::<u64>()));
        changes.into_iter().map(|reference| {
            let name = self.active_receiver(reference).and_then(|(track, kind)| {
                Some(crate::control::topology::NamedTrack {
                    room: crate::entity::RoomId::new(&track.room_id).ok()?,
                    participant: crate::entity::ParticipantId::new(&track.participant_id).ok()?,
                    kind,
                    track: crate::entity::TrackId::new(&track.track_id).ok()?,
                })
            });
            let waiting = self
                .source_waits
                .get(&reference)
                .map(|wait| (wait.source_room, wait.source));
            (reference, name, waiting)
        })
    }

    fn project_selector(&mut self, reference: u64, revision: u64) -> Result<(), OutputError> {
        use wire::confirmed_state::Value;
        let key = Key::Owned(reference);
        let row = self.rows.get(&key).ok_or(OutputError::InvalidObservation)?;
        let spec = row
            .owned
            .as_ref()
            .ok_or(OutputError::InvalidObservation)?
            .declaration
            .clone();
        let previous = match row.value.value.as_ref() {
            Some(Value::SubscriptionSelector(previous)) => Some(previous.as_ref()),
            _ => None,
        };
        let state = self.selectors.project(reference, spec, previous);
        let mut value = confirmed(Value::SubscriptionSelector(Box::new(state)));
        value.evaluated_revision = revision;
        self.put(key, value)
    }
    fn reject_change(
        &mut self,
        change: replay::Operation,
        code: wire::FailureCode,
    ) -> Result<(), OutputError> {
        self.replay
            .observe(
                change,
                wire::control_result::Outcome::Failure(failure(code)),
            )
            .map_err(datagram::resource_output_error)
    }
    fn queue_preparation(&mut self, reference: u64) {
        let revision = self.control_revision(reference);
        if let Some(row) = self.rows.get_mut(&Key::Owned(reference))
            && let Some(owned) = &mut row.owned
            && revision == Some(owned.change.revision())
            && !owned.retired
            && owned.active.is_none()
            && !owned.queued
            && row.value.evaluated_revision < owned.change.revision()
        {
            owned.queued = true;
            self.preparations.push_back(reference);
        }
    }

    fn next_execution_sequence(&self) -> Result<u64, OutputError> {
        self.execution_sequence
            .checked_add(1)
            .ok_or(OutputError::Capacity)
    }

    fn execution_scope(
        &mut self,
        reference: u64,
    ) -> Result<crate::participant::policy::ExecutionScope, OutputError> {
        let sequence = self.next_execution_sequence()?;
        self.execution_sequence = sequence;
        Ok(crate::participant::policy::ExecutionScope {
            binding: reference,
            sequence,
            authorization: self.grant_revision,
        })
    }

    pub(crate) fn retirement_command(
        &mut self,
        reference: u64,
    ) -> Result<ExecutionCommand, OutputError> {
        Ok(ExecutionCommand::restrictive(ExecutionAction::Retire(
            self.execution_scope(reference)?,
        )))
    }

    pub(crate) fn preparation_pending(&self, unix_now: u64) -> bool {
        self.source_scan
            || !self.source_ready.is_empty()
            || (!self.preparations.is_empty() && self.authorization_current(unix_now))
    }

    pub(crate) fn take_preparation(&mut self) -> Result<Option<Preparation>, OutputError> {
        if self.closed || self.grant_revision == 0 {
            return Ok(None);
        }
        for _ in 0..SELECT_WORK {
            let Some(reference) = self.preparations.pop_front() else {
                break;
            };
            let key = Key::Owned(reference);
            let Some(row) = self.rows.get_mut(&key) else {
                continue;
            };
            let Some(owned) = &mut row.owned else {
                continue;
            };
            owned.queued = false;
            if owned.retired || owned.active.is_some() {
                continue;
            }
            let revision = owned.change.revision();
            if row.value.evaluated_revision >= revision
                || self.control_revision(reference) != Some(revision)
            {
                continue;
            }
            let sequence = self.next_execution_sequence()?;
            let work = Preparation {
                reference,
                revision,
                grant_revision: self.grant_revision,
                sequence,
                started_at: pulsebeam_runtime::time::Instant::now(),
            };
            self.charge(0, Preparation::bytes())?;
            let owned = self
                .rows
                .get_mut(&key)
                .and_then(|row| row.owned.as_mut())
                .ok_or(OutputError::InvalidObservation)?;
            owned.active = Some(work.stamp());
            self.execution_sequence = sequence;
            return Ok(Some(work));
        }
        Ok(None)
    }

    pub(crate) fn authorization_current(&self, unix_now: u64) -> bool {
        !self.closed
            && self
                .rows
                .get(&Key::Session)
                .and_then(|row| row.value.value.as_ref())
                .is_some_and(|value| {
                    let wire::confirmed_state::Value::Session(session) = value else {
                        return false;
                    };
                    session.authorization.as_ref().is_some_and(|grant| {
                        u64::try_from(grant.expires_at_unix_seconds)
                            .is_ok_and(|expiry| unix_now < expiry)
                    })
                })
    }

    fn defer_preparation(&mut self, work: Preparation) -> Result<(), OutputError> {
        let key = Key::Owned(work.reference);
        let Some(owned) = self.rows.get(&key).and_then(|row| row.owned.as_ref()) else {
            return Ok(());
        };
        if owned.active != Some(work.stamp()) {
            return Ok(());
        }
        self.charge(Preparation::bytes(), 0)?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.active = None;
        }
        self.queue_preparation(work.reference);
        self.collect(&key)?;
        Ok(())
    }

    pub(crate) fn preparation_spec(&self, work: &Preparation) -> Option<&wire::ResourceSpec> {
        let owned = self.rows.get(&Key::Owned(work.reference))?.owned.as_ref()?;
        if self.closed
            || owned.retired
            || owned.active != Some(work.stamp())
            || owned.change.revision() != work.revision
            || self.control_revision(work.reference) != Some(work.revision)
            || self.grant_revision != work.grant_revision
        {
            return None;
        }
        Some(&owned.declaration)
    }

    #[cfg(test)]
    pub(crate) fn prepare_execution<'a>(
        &mut self,
        work: &Preparation,
        unix_now: u64,
        capabilities: Option<&wire::RtpCapabilities>,
        source: impl FnOnce(PublicationKey) -> Option<&'a Track>,
    ) -> Result<Option<ExecutionCommand>, OutputError> {
        self.prepare_execution_in_room(
            &super::fixture::owner(),
            work,
            unix_now,
            capabilities.map(crate::control::rtp::Admission::fixture),
            |_, track| source(track).map(|source| (source, crate::keys::PublicationLifetime(1))),
        )
    }

    pub(crate) fn prepare_execution_in_room<'a>(
        &mut self,
        owner: &pulsebeam_app::owner::Owner,
        work: &Preparation,
        unix_now: u64,
        rtp: Option<crate::control::rtp::Admission<'_>>,
        source: impl FnOnce(
            &str,
            PublicationKey,
        ) -> Option<(&'a Track, crate::keys::PublicationLifetime)>,
    ) -> Result<Option<ExecutionCommand>, OutputError> {
        match self.compile_execution_in_room(owner, unix_now, work, rtp, source) {
            Ok(ExecutionCommand {
                action:
                    ExecutionAction::Prepare {
                        work,
                        resource:
                            super::PreparedResource::Receiver(super::ReceiverPreparation::Waiting(
                                source,
                            )),
                    },
                ..
            }) => {
                let source_room = self
                    .preparation_spec(&work)
                    .and_then(|spec| match spec.declaration.as_ref() {
                        Some(wire::resource_spec::Declaration::Subscription(subscription)) => {
                            crate::entity::RoomId::new(&subscription.source_room).ok()
                        }
                        _ => None,
                    })
                    .ok_or(OutputError::InvalidObservation)?;
                self.retain_source_wait(work, source, source_room)?;
                Ok(None)
            }
            Ok(command) => Ok(Some(command)),
            Err(error) => {
                if error.code == wire::FailureCode::PermissionDenied as i32 {
                    self.revoke(work.reference)?;
                    self.defer_preparation(*work)?;
                    return self.retirement_command(work.reference).map(Some);
                }
                self.complete_projected(*work, Err(error), unix_now)?;
                Ok(None)
            }
        }
    }

    #[cfg(test)]
    fn compile_execution<'a>(
        &mut self,
        work: &Preparation,
        capabilities: Option<&wire::RtpCapabilities>,
        source: impl FnOnce(PublicationKey) -> Option<&'a Track>,
    ) -> Result<ExecutionCommand, wire::Failure> {
        self.compile_execution_in_room(
            &super::fixture::owner(),
            1,
            work,
            capabilities.map(crate::control::rtp::Admission::fixture),
            |_, track| source(track).map(|source| (source, crate::keys::PublicationLifetime(1))),
        )
    }

    fn compile_execution_in_room<'a>(
        &mut self,
        owner: &pulsebeam_app::owner::Owner,
        unix_now: u64,
        work: &Preparation,
        rtp: Option<crate::control::rtp::Admission<'_>>,
        source: impl FnOnce(
            &str,
            PublicationKey,
        ) -> Option<(&'a Track, crate::keys::PublicationLifetime)>,
    ) -> Result<ExecutionCommand, wire::Failure> {
        use crate::control::native::PreparedResource;
        self.preparation_spec(work)
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let prior_storage = self
            .rows
            .get(&Key::Owned(work.reference))
            .and_then(|row| row.owned.as_ref())
            .map(|owned| owned.storage_sequence)
            .filter(|&sequence| sequence != 0);
        if !self.owned_may_continue(work.reference) {
            return Err(failure(wire::FailureCode::PermissionDenied));
        }
        let resource = if let Some(publication) = self.prepare_publication(work, rtp)? {
            let (track, kind) = match &publication {
                super::Publication::Data(data) => (data.track_id, crate::entity::TrackKind::Data),
                super::Publication::Rtp(rtp) => (rtp.track_id, rtp.kind),
            };
            let auth = owner.authority();
            let address = pulsebeam_app::Address {
                room: auth
                    .room_id
                    .ok_or_else(|| failure(wire::FailureCode::PermissionDenied))?,
                participant: auth.participant_id,
                kind,
                track,
            };
            let binding = owner
                .prepare_publication(address, unix_now)
                .map_err(|_| failure(wire::FailureCode::PermissionDenied))?;
            PreparedResource::Publication(publication, binding)
        } else {
            PreparedResource::Receiver(self.prepare_receiver(work, rtp, source)?)
        };
        if let Some(owned) = self
            .rows
            .get_mut(&Key::Owned(work.reference))
            .and_then(|row| row.owned.as_mut())
            && owned.execution_bytes != 0
        {
            owned.storage_sequence = work.scope().sequence;
        }
        Ok(ExecutionCommand {
            action: ExecutionAction::Prepare {
                work: *work,
                resource,
            },
            prior_storage,
        })
    }

    fn prepare_publication(
        &mut self,
        work: &Preparation,
        rtp: Option<crate::control::rtp::Admission<'_>>,
    ) -> Result<Option<crate::control::native::Publication>, wire::Failure> {
        let spec = self
            .preparation_spec(work)
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let Some((plan, bytes)) =
            crate::control::native::publication(spec, rtp).map_err(failure)?
        else {
            return Ok(None);
        };
        let reserved = self
            .rows
            .get(&Key::Owned(work.reference))
            .and_then(|row| row.owned.as_ref())
            .is_some_and(|owned| owned.execution_bytes != 0);
        if !reserved {
            self.reserve_execution(work.reference, bytes)
                .map_err(|_| failure(wire::FailureCode::CapacityExceeded))?;
        }
        Ok(Some(plan))
    }

    fn prepare_receiver<'a>(
        &mut self,
        work: &Preparation,
        rtp: Option<crate::control::rtp::Admission<'_>>,
        source: impl FnOnce(
            &str,
            PublicationKey,
        ) -> Option<(&'a Track, crate::keys::PublicationLifetime)>,
    ) -> Result<crate::control::native::ReceiverPreparation, wire::Failure> {
        use crate::control::native::{Receiver, ReceiverPreparation};
        let spec = self
            .preparation_spec(work)
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let target = crate::control::native::receiver_target(spec).map_err(failure)?;
        if let Some(row) = self.rows.get(&Key::Owned(work.reference))
            && let Some(binding) = row.owned.as_ref().and_then(|owned| owned.receiver_binding)
        {
            if !binding.available {
                return Err(failure(wire::FailureCode::Incompatible));
            }
            let described = matches!(
                row.receiver_source().and_then(|(_,track)|track.kind.as_ref()),
                Some(wire::track::Kind::Data(data)) if data.require_descriptor
            );
            let policy = crate::control::native::receiver_policy(spec, binding.rtp, described)
                .map_err(failure)?;
            let preview = crate::participant::policy::ReceiverExecution {
                source: target.source,
                enabled: policy.enabled,
                ready: false,
            };
            self.project_receiver(work, &preview)?;
            return Ok(ReceiverPreparation::Policy(policy));
        }
        let source = source(&target.source_room, target.source);
        if source
            .as_ref()
            .is_some_and(|(source, _)| source.id() != target.source)
        {
            return Err(failure(wire::FailureCode::Incompatible));
        }
        let Some((source, track, lifetime)) = source.and_then(|(source, lifetime)| {
            track_descriptor(source).map(|track| (source, track, lifetime))
        }) else {
            self.reserve_execution(work.reference, 4096)
                .map_err(|_| failure(wire::FailureCode::CapacityExceeded))?;
            return Ok(ReceiverPreparation::Waiting(target.source));
        };
        let participant = wire::Participant {
            participant_id: track.participant_id.clone(),
            room_id: track.room_id.clone(),
        };
        validation::validate_participant(&participant)
            .and_then(|_| validation::validate_track(&track))
            .map_err(|_| failure(wire::FailureCode::Incompatible))?;
        if !self
            .permissions
            .can_subscribe(&target.source_room, &participant, &track)
        {
            return Err(failure(wire::FailureCode::PermissionDenied));
        }
        let (transport, policy) = super::receiver(
            spec,
            source,
            &track,
            rtp,
            self.carrier == ResourceCarrier::Web,
        )
        .map_err(|code| wire::Failure {
            diagnostic: "native receiver transport preparation failed".to_owned(),
            ..failure(code)
        })?;
        let plan = Receiver {
            lifetime,
            source_room: source.meta().room,
            source: source.clone(),
            source_id: track.publication_id.clone(),
            transport,
            policy,
        };
        let bytes = crate::participant::Connection::native_receiver_execution_bytes(
            &track.track_id,
            &plan.source_id,
            plan.policy.video.is_some(),
        );
        self.reserve_receiver_source(work, bytes, participant, track)
            .map_err(|_| failure(wire::FailureCode::CapacityExceeded))?;
        Ok(ReceiverPreparation::Ready(Box::new(plan)))
    }

    pub(crate) fn preparation_current(
        &self,
        work: &Preparation,
        unix_now: u64,
    ) -> Result<bool, OutputError> {
        if self.preparation_spec(work).is_none() {
            return Ok(false);
        }
        if !self.authorization_current(unix_now) {
            return Err(OutputError::AuthorizationExpired);
        }
        Ok(true)
    }

    // Disposal belongs to the paid attempt, not merely the binding.
    fn release_preparation_storage(
        &mut self,
        work: Preparation,
        released: bool,
    ) -> Result<(), OutputError> {
        if released
            && self
                .rows
                .get(&Key::Owned(work.reference))
                .and_then(|row| row.owned.as_ref())
                .is_some_and(|owned| {
                    owned.active == Some(work.stamp())
                        || owned.storage_sequence == work.scope().sequence
                })
        {
            self.reserve_execution(work.reference, 0)?;
        }
        Ok(())
    }

    pub(super) fn command_current(
        &mut self,
        command: &ExecutionCommand,
        unix_now: u64,
    ) -> Result<bool, OutputError> {
        let ExecutionAction::Prepare { work, .. } = &command.action else {
            return Ok(true);
        };
        if self.authorization_current(unix_now)
            && self.preparation_spec(work).is_some()
            && self.owned_may_continue(work.reference)
        {
            return Ok(true);
        }
        // This command never reached the endpoint. A previous installation can
        // still own its reservation; defer without releasing that charge.
        self.observe_deferral(super::ExecutionDeferral {
            work: *work,
            retained_sequence: command.prior_storage,
        })?;
        Ok(false)
    }

    pub(crate) fn observe_deferral(
        &mut self,
        deferral: super::ExecutionDeferral,
    ) -> Result<(), OutputError> {
        metrics::histogram!("native_signaling_execution_observation_us").record(
            pulsebeam_runtime::time::Instant::now()
                .saturating_duration_since(deferral.work.started_at)
                .as_micros() as f64,
        );
        if let Some(sequence) = deferral.retained_sequence {
            if let Some(owned) = self
                .rows
                .get_mut(&Key::Owned(deferral.work.reference))
                .and_then(|row| row.owned.as_mut())
                && owned.active == Some(deferral.work.stamp())
                && owned.execution_bytes != 0
            {
                // Rejected admission leaves the surviving object's storage with its previous owner.
                owned.storage_sequence = sequence;
            }
        } else {
            self.release_preparation_storage(deferral.work, true)?;
        }
        self.defer_preparation(deferral.work)
    }

    pub(crate) fn observe_completion(
        &mut self,
        completion: super::ExecutionCompletion,
    ) -> Result<(), OutputError> {
        let super::ExecutionCompletion {
            work,
            result,
            released,
            unix_now,
        } = completion;
        let executed = result.is_ok();
        metrics::histogram!("native_signaling_execution_observation_us").record(
            pulsebeam_runtime::time::Instant::now()
                .saturating_duration_since(work.started_at)
                .as_micros() as f64,
        );
        if executed && released {
            return Err(OutputError::InvalidObservation);
        }
        self.release_preparation_storage(work, released)?;
        let rejected = matches!(
            self.complete_execution(work, result, unix_now)?,
            ExecutionDisposition::Rejected
        );
        if executed && rejected {
            // A prepaid, scoped execution fact cannot be rejected as an ordinary proposal.
            return Err(OutputError::InvalidObservation);
        }
        Ok(())
    }

    fn complete_execution(
        &mut self,
        work: Preparation,
        result: Result<ResourceExecution, crate::participant::policy::ExecutionFailure>,
        unix_now: u64,
    ) -> Result<ExecutionDisposition, OutputError> {
        let projected = result
            .map_err(super::execution_failure)
            .and_then(|execution| match execution {
                ResourceExecution::Publication(execution) => {
                    self.project_publication(&work, &execution)
                }
                ResourceExecution::Receiver(execution) => self.project_receiver(&work, &execution),
            });
        let rejected = projected.is_err();
        if !self.complete_projected(work, projected, unix_now)? {
            return Ok(ExecutionDisposition::Deferred);
        }
        Ok(if rejected {
            ExecutionDisposition::Rejected
        } else {
            ExecutionDisposition::Accepted
        })
    }

    fn complete_projected(
        &mut self,
        work: Preparation,
        result: Result<ProjectedExecution, wire::Failure>,
        now: u64,
    ) -> Result<bool, OutputError> {
        let result = match result {
            Ok(projected) => {
                if projected.work != work {
                    return Err(OutputError::InvalidObservation);
                }
                Ok(projected.live)
            }
            Err(error) => Err(error),
        };
        self.complete(work, result, now)
    }

    fn complete(
        &mut self,
        work: Preparation,
        result: Result<wire::LiveResource, wire::Failure>,
        unix_now: u64,
    ) -> Result<bool, OutputError> {
        let key = Key::Owned(work.reference);
        let Some(owned) = self.rows.get(&key).and_then(|row| row.owned.as_ref()) else {
            return Ok(false);
        };
        if owned.active != Some(work.stamp()) {
            return Ok(false);
        }
        let current = self.preparation_current(&work, unix_now);
        if matches!(current, Ok(false) | Err(OutputError::AuthorizationExpired)) {
            self.defer_preparation(work)?;
            return Ok(false);
        }
        current?;
        if let Ok(live) = &result {
            let target = self
                .preparation_spec(&work)
                .ok_or(OutputError::InvalidObservation)?;
            if live.spec.as_ref().is_none_or(|spec| {
                !validation::declarations_equivalent(target, spec)
                    || !matches!((&target.settings, &spec.settings), (Some(requested), Some(accepted)) if validation::settings_equivalent(requested, accepted))
            }) {
                return Err(OutputError::InvalidObservation);
            }
        }
        self.charge(Preparation::bytes(), 0)?;
        let Some(row) = self.rows.get_mut(&key) else {
            return Ok(false);
        };
        let Some(owned) = &mut row.owned else {
            return Ok(false);
        };
        owned.active = None;
        let value = match result {
            Ok(mut live) => {
                live.spec = None;
                wire::ConfirmedState {
                    evaluated_revision: work.revision,
                    rejection: None,
                    value: Some(wire::confirmed_state::Value::Owned(Box::new(live))),
                }
            }
            Err(rejection) => {
                let mut value = row.value.clone();
                value.evaluated_revision = work.revision;
                value.rejection = Some(rejection);
                if !matches!(value.value, Some(wire::confirmed_state::Value::Owned(_))) {
                    owned.retired = true;
                    value.value = Some(wire::confirmed_state::Value::Absent(wire::AbsentState {
                        reason: wire::AbsenceReason::CreateRejected as i32,
                    }));
                }
                value
            }
        };
        self.put(key, value)?;
        self.release_receiver_source(work.reference)?;
        self.release_label(work.reference);
        self.collect(&Key::Owned(work.reference))?;
        Ok(true)
    }

    fn reserve_execution(&mut self, reference: u64, bytes: usize) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        let owned = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .ok_or(OutputError::InvalidObservation)?;
        let source_bytes = if bytes == 0 {
            owned
                .receiver_source
                .as_ref()
                .map_or(0, |source| source.bytes())
        } else {
            0
        };
        let previous = owned.execution_bytes.saturating_add(source_bytes);
        self.charge(previous, bytes)?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.execution_bytes = bytes;
            if bytes == 0 {
                owned.storage_sequence = 0;
                owned.receiver_source = None;
                owned.receiver_binding = None;
            }
        }
        self.collect(&key)?;
        Ok(())
    }

    fn reserve_receiver_source(
        &mut self,
        work: &Preparation,
        bytes: usize,
        participant: wire::Participant,
        track: wire::Track,
    ) -> Result<(), OutputError> {
        self.preparation_spec(work)
            .ok_or(OutputError::InvalidObservation)?;
        let key = Key::Owned(work.reference);
        let owned = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .ok_or(OutputError::InvalidObservation)?;
        let previous = owned.execution_bytes.saturating_add(
            owned
                .receiver_source
                .as_ref()
                .map_or(0, |source| source.bytes()),
        );
        let source = ReceiverSource { participant, track };
        self.charge(previous, bytes.saturating_add(source.bytes()))?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.execution_bytes = bytes;
            owned.receiver_source = Some(Box::new(source));
        }
        Ok(())
    }

    fn release_receiver_source(&mut self, reference: u64) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        let bytes = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .and_then(|owned| owned.receiver_source.as_ref())
            .map_or(0, |source| source.bytes());
        self.charge(bytes, 0)?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.receiver_source = None;
        }
        Ok(())
    }

    fn project_publication(
        &self,
        work: &Preparation,
        execution: &crate::participant::policy::PublicationExecution,
    ) -> Result<ProjectedExecution, wire::Failure> {
        let spec = self
            .preparation_spec(work)
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let Some((kind, label)) = publication_key(spec) else {
            return Err(failure(wire::FailureCode::InvalidConfiguration));
        };
        if super::track_kind(kind) != Some(execution.track.kind())
            || execution
                .track
                .meta()
                .track_id
                .is_none_or(|id| id.as_str() != label)
            || enabled(spec) != execution.enabled
        {
            return Err(failure(wire::FailureCode::InvalidConfiguration));
        }
        let live = wire::LiveResource {
            spec: Some(spec.clone()),
            participant: Some(wire::Participant {
                participant_id: execution.track.meta().origin.as_str().to_owned(),
                room_id: execution.track.meta().room.room.as_str().to_owned(),
            }),
            track: track_descriptor(&execution.track),
            execution: if execution.enabled {
                wire::ExecutionStatus::Installed
            } else {
                wire::ExecutionStatus::Disabled
            } as i32,
            execution_failure: None,
            activity: if matches!(execution.track, Track::Data(_)) {
                None
            } else {
                Some(if execution.active {
                    wire::MediaActivity::Active
                } else {
                    wire::MediaActivity::Idle
                } as i32)
            },
        };
        Ok(ProjectedExecution { work: *work, live })
    }

    fn project_receiver(
        &self,
        work: &Preparation,
        execution: &crate::participant::policy::ReceiverExecution,
    ) -> Result<ProjectedExecution, wire::Failure> {
        let (participant, track) = self
            .rows
            .get(&Key::Owned(work.reference))
            .and_then(Row::receiver_source)
            .filter(|(_, track)| track.publication_id == execution.source.as_str())
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let live = wire::LiveResource {
            spec: Some(
                self.preparation_spec(work)
                    .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?
                    .clone(),
            ),
            participant: Some(participant.clone()),
            track: Some(track.clone()),
            execution: Self::receiver_status(execution) as i32,
            execution_failure: None,
            activity: None,
        };
        Ok(ProjectedExecution { work: *work, live })
    }

    fn source_ended(&mut self, reference: u64) -> Result<(), OutputError> {
        let Some(owned) = self
            .rows
            .get_mut(&Key::Owned(reference))
            .and_then(|row| row.owned.as_mut())
        else {
            return Err(OutputError::InvalidObservation);
        };
        if !owned.retired {
            owned.retired = true;
            owned.cutoff_pending = true;
            owned.cutoff_reason = wire::AbsenceReason::SourceEnded;
        }
        self.sync_resource_cutoff(reference)
    }

    fn cutoff_complete(&mut self, reference: u64) -> Result<(), OutputError> {
        let Some(row) = self.rows.get_mut(&Key::Owned(reference)) else {
            return Ok(());
        };
        let Some(owned) = &mut row.owned else {
            return Ok(());
        };
        if !owned.retired {
            return Err(OutputError::InvalidObservation);
        }
        owned.cutoff_pending = false;
        let value = if owned.cutoff_reason == wire::AbsenceReason::PermissionRevoked {
            absence(
                row.value.evaluated_revision.max(owned.change.revision()),
                owned.cutoff_reason,
                Some(failure(wire::FailureCode::PermissionDenied)),
            )
        } else if owned.cutoff_reason != wire::AbsenceReason::Removed {
            absence(
                row.value.evaluated_revision,
                owned.cutoff_reason,
                row.value.rejection.clone(),
            )
        } else if row.value.evaluated_revision > owned.change.revision() {
            row.value.clone()
        } else {
            absence(owned.change.revision(), wire::AbsenceReason::Removed, None)
        };
        let key = Key::Owned(reference);
        self.put(key.clone(), value)?;
        self.release_label(reference);
        self.collect(&key)
    }

    fn release_label(&mut self, reference: u64) {
        let Some(owned) = self
            .rows
            .get(&Key::Owned(reference))
            .and_then(|row| row.owned.as_ref())
        else {
            return;
        };
        if owned.retired
            && let Some(label) = publication_key(&owned.declaration)
            && self.publications.get(&label) == Some(&reference)
        {
            self.publications.remove(&label);
        }
    }

    pub(crate) fn deadline(&self) -> Option<pulsebeam_runtime::time::Instant> {
        self.source_deadlines.first().map(|(deadline, _)| *deadline)
    }

    fn collect(&mut self, key: &Key) -> Result<(), OutputError> {
        let remove = self.rows.get(key).is_some_and(|row| {
            matches!(
                row.value.value,
                Some(wire::confirmed_state::Value::Absent(_))
            ) && row.owned.as_ref().is_none_or(|owned| {
                owned.retired
                    && !owned.cutoff_pending
                    && owned.active.is_none()
                    && owned.execution_bytes == 0
            })
        });
        if let Key::Owned(reference) = key {
            self.sync_resource_cutoff(*reference)?;
        }
        if remove && let Some(row) = self.rows.remove(key) {
            self.order.remove(&row.ordinal);
            let owned_bytes = row.owned.as_ref().map_or(0, |owned| {
                owned
                    .declaration
                    .encoded_len()
                    .saturating_add(owned.execution_bytes)
                    .saturating_add(
                        owned
                            .receiver_source
                            .as_ref()
                            .map_or(0, |source| source.bytes()),
                    )
            });
            let bytes = ROW_BYTES
                .saturating_add(confirmed_bytes(&row.value))
                .saturating_add(owned_bytes);
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
        }
        Ok(())
    }
}

const ROW_BYTES: usize =
    std::mem::size_of::<Row>() + 2 * std::mem::size_of::<Key>() + std::mem::size_of::<u64>();

fn active_execution(value: &wire::ConfirmedState) -> bool {
    matches!(&value.value, Some(wire::confirmed_state::Value::Owned(live))
        if matches!(live.execution(), wire::ExecutionStatus::Installed | wire::ExecutionStatus::WaitingForSource))
}

fn confirmed(value: wire::confirmed_state::Value) -> wire::ConfirmedState {
    wire::ConfirmedState {
        evaluated_revision: 0,
        rejection: None,
        value: Some(value),
    }
}

fn absence(
    revision: u64,
    reason: wire::AbsenceReason,
    rejection: Option<wire::Failure>,
) -> wire::ConfirmedState {
    wire::ConfirmedState {
        evaluated_revision: revision,
        rejection,
        value: Some(wire::confirmed_state::Value::Absent(wire::AbsentState {
            reason: reason as i32,
        })),
    }
}

pub(crate) fn track_descriptor(track: &crate::track::Track) -> Option<wire::Track> {
    use crate::track::Track;
    let kind = match track {
        Track::Audio(audio) => wire::track::Kind::Audio(wire::AudioTrack {
            format: Some(audio.format.clone()?),
        }),
        Track::Video(video) => wire::track::Kind::Video(wire::VideoTrack {
            format: Some(video.format.clone()?),
            av1_whole_source: video.av1_whole_source,
            guarantees_video_dd: video.guarantees_video_dd,
        }),
        Track::Data(data) => wire::track::Kind::Data(data.facts),
    };
    Some(wire::Track {
        publication_id: track.id().as_str(),
        participant_id: track.meta().origin.as_str().to_owned(),
        room_id: track.meta().room.room.as_str().to_owned(),
        track_id: track.meta().track_id?.to_string(),
        kind: Some(kind),
    })
}

fn confirmed_bytes(value: &wire::ConfirmedState) -> usize {
    if let Some(wire::confirmed_state::Value::SubscriptionSelector(state)) = &value.value {
        // A complete cut remains readable while the next bounded scan is in progress.
        const ADDRESS: usize = std::mem::size_of::<wire::LogicalSourceAddress>()
            + 3 * pulsebeam_core::identity::MAX_APPLICATION_NAME_BYTES;
        const CUTS: usize = 2 * validation::MAX_SELECTOR_MATCHES * ADDRESS;
        CUTS.saturating_add(state.spec.as_ref().map_or(0, Message::encoded_len))
    } else {
        value.encoded_len()
    }
}

fn selector_spec(spec: &wire::ResourceSpec) -> Option<&wire::SubscriptionSelectorSpec> {
    match spec.declaration.as_ref()? {
        wire::resource_spec::Declaration::SubscriptionSelector(selector) => Some(selector),
        _ => None,
    }
}

fn enabled(spec: &wire::ResourceSpec) -> bool {
    spec.settings.as_ref().and_then(|settings| settings.enabled) == Some(true)
}

fn publication_key(spec: &wire::ResourceSpec) -> Option<(i32, String)> {
    let wire::resource_spec::Declaration::Publication(publication) = spec.declaration.as_ref()?
    else {
        return None;
    };
    let kind = match publication.kind.as_ref()? {
        wire::publication_spec::Kind::Audio(_) => wire::TrackKind::Audio,
        wire::publication_spec::Kind::Video(_) => wire::TrackKind::Video,
        wire::publication_spec::Kind::Data(_) => wire::TrackKind::Data,
    };
    Some((kind as i32, publication.track_id.clone()))
}

#[cfg(test)]
mod tests;
