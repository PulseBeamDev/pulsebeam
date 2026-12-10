use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};

use pulsebeam_proto::prelude::Message;
use pulsebeam_proto::state::{self as wire, codec, validation};

use crate::entity::{ConnectionId, ProjectId, PublicationKey};
use crate::media::ChannelId;
use crate::participant::signaling::{SignalingOutput, SignalingProgress};
use crate::track::Track;

use super::{ExecutionDisposition, ResourceExecution, ResourcePermissions};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Session,
    Owned(u64),
    Participant((String, String)),
    Publication(String),
}

impl Key {
    fn wire(&self) -> wire::ResourceKey {
        use wire::resource_key::Key as Value;
        wire::ResourceKey {
            key: Some(match self {
                Self::Session => Value::Session(true),
                Self::Owned(value) => Value::Owned(*value),
                Self::Participant((room_id, participant_id)) => {
                    Value::Participant(wire::Participant {
                        room_id: room_id.clone(),
                        participant_id: participant_id.clone(),
                    })
                }
                Self::Publication(value) => Value::Publication(value.clone()),
            }),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum InputError {
    #[error("invalid ClientStateBatch message: {0:?}")]
    Decode(codec::DecodeError),
    #[error("invalid connection revision order")]
    Revision,
    #[error("retained control work exhausted")]
    Capacity,
    #[error("resource request refused: {0:?}")]
    Resource(wire::resource::Refusal),
    #[error("native execution command failed: {0}")]
    Output(#[from] OutputError),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OutputError {
    #[error("unrepresentable ServerStateBatch value: {0:?}")]
    Encode(codec::EncodeError),
    #[error("required source or execution facts are unavailable")]
    InvalidObservation,
    #[error("retained control work exhausted")]
    Capacity,
    #[error("control output made no required progress")]
    ProgressExpired,
    #[error("current grant has expired")]
    AuthorizationExpired,
}

#[derive(Default)]
pub(crate) struct NativeInput {
    pub(crate) cutoffs: Vec<u64>,
    pub(crate) executions: Vec<(u64, wire::ExecutionReport)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LookupInterestChange {
    pub(crate) reference: u64,
    pub(crate) address: wire::LogicalSourceAddress,
    pub(crate) active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Preparation {
    pub(crate) reference: u64,
    pub(crate) revision: u64,
    logical_owner: Option<std::num::NonZeroU64>,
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

    pub(crate) fn owned(self) -> u64 {
        self.logical_owner
            .map_or(self.reference, std::num::NonZeroU64::get)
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
    FailReceiver(crate::participant::policy::ExecutionScope),
}

impl ExecutionCommand {
    pub(crate) fn into_action(self) -> ExecutionAction {
        self.action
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
    receiver_failure: Option<Box<wire::Failure>>,
    logical_binding: Option<Box<logical::Binding>>,
    declaration: wire::ResourceSpec,
    target: wire::DesiredState,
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
    dirty: bool,
    ticket: Option<u64>,
    unavailable: bool,
    represented: bool,
    selector_offset: usize,
    discovered_tracks: usize,
    self_context: bool,
}

mod catalog;
mod datagram;
mod discovery;
mod incident;
mod logical;
mod revocation;
mod selectors;
mod source_wait;
use revocation::PermissionSweep;
use source_wait::SourceWait;

struct Pending {
    output: Option<SignalingOutput>,
    sequence: u64,
    cid: ChannelId,
    selected: Vec<SelectedRow>,
    initial_cursor: u64,
    initial_complete: bool,
    selected_at: pulsebeam_runtime::time::Instant,
    deadline: pulsebeam_runtime::time::Instant,
}

struct SelectedRow {
    key: Key,
    version: u64,
    next_selector_offset: Option<usize>,
}

// Shared storage budget for retained control work and standalone lifetime history.
const STATE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PUBLICATIONS: usize = 64;
const SELECT_WORK: usize = 32;

/// One local controller namespace for DATA branch incarnations. The publisher
/// observes branches across subscriber sessions, so session-local counters alias.
#[derive(Default)]
pub(crate) struct DataBranchIds(std::cell::Cell<u64>);

impl DataBranchIds {
    fn allocate(&self) -> Result<u64, OutputError> {
        let next = self.0.get().checked_add(1).ok_or(OutputError::Capacity)?;
        self.0.set(next);
        Ok(next)
    }
}

#[derive(Default)]
pub(crate) struct NativeSession {
    binding_profile: validation::BindingProfile,
    pub(crate) cid: Option<ChannelId>,
    connection_identity: Option<(ProjectId, ConnectionId)>,
    selectors: selectors::Selectors,
    pub(crate) catalog: catalog::CatalogSession,
    catalog_first: bool,
    rows: BTreeMap<Key, Row>,
    order: BTreeMap<u64, Key>,
    publications: BTreeMap<(i32, String), u64>,
    dirty: BTreeMap<u64, Key>,
    resource_wire: Option<wire::resource::Reducer>,
    reserves_web_resource_keys: bool,
    preparations: VecDeque<u64>,
    logical_bindings: BTreeMap<u64, u64>,
    logical_retirements: VecDeque<u64>,
    source_waits: BTreeMap<u64, SourceWait>,
    source_deadlines: BTreeSet<(pulsebeam_runtime::time::Instant, u64)>,
    source_scan: bool,
    source_rescan: bool,
    source_cursor: Option<u64>,
    pending: Option<Pending>,
    output_sequence: u64,
    execution_sequence: u64,
    last_revision: u64,
    version: u64,
    ordinal: u64,
    initial_end: Option<u64>,
    initial_cursor: u64,
    initial_complete: bool,
    lookup_cursor: u64,
    lookup_refresh_pending: bool,
    lookup_refresh_again: bool,
    lookup_interests: BTreeMap<u64, wire::LogicalSourceAddress>,
    lookup_changes: VecDeque<LookupInterestChange>,
    closed_lookup_pending: bool,
    grant_revision: u64,
    permissions: ResourcePermissions,
    permission_sweep: Option<PermissionSweep>,
    discovery_reconciling: bool,
    closed: bool,
    retained_bytes: usize,
    unavailable: usize,
    initial_deadline: Option<pulsebeam_runtime::time::Instant>,
}

impl NativeSession {
    pub(super) fn with_binding_profile(binding_profile: validation::BindingProfile) -> Self {
        Self {
            binding_profile,
            ..Self::default()
        }
    }

    pub(in crate::control) fn uses_rtc(&self) -> bool {
        self.binding_profile == validation::BindingProfile::Rtc
    }

    fn encode_batch(&self, batch: &wire::ServerStateBatch) -> Result<Vec<u8>, codec::EncodeError> {
        match self.binding_profile {
            validation::BindingProfile::Rtc => codec::encode_server(batch),
            validation::BindingProfile::Quic => codec::encode_quic_server(batch),
        }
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
        // A standalone resource ID is independent of its revision. Its row is
        // internal execution state, never a legacy ClientStateBatch lifetime.
        let standalone =
            matches!(key, Key::Owned(reference) if self.control_revision(reference).is_some());
        if !standalone {
            let (record, _) = Self::state_record(&key, &value, u64::MAX, 0)?;
            self.encode_batch(&wire::ServerStateBatch {
                records: vec![record],
                initial_complete: false,
                ..Default::default()
            })
            .map_err(OutputError::Encode)?;
        }
        if self.rows.get(&key).is_some_and(|row| row.value == value) {
            return Ok(());
        }
        if matches!(
            &key,
            Key::Publication(_) | Key::Participant(_) | Key::Session
        ) {
            self.source_wait_changed();
        }
        let previous = self
            .rows
            .get(&key)
            .map_or(0, |row| confirmed_bytes(&row.value));
        let overhead = if self.rows.contains_key(&key) {
            0
        } else {
            key_cost(&key)
        };
        self.charge(previous, confirmed_bytes(&value).saturating_add(overhead))?;
        let version = self.next_version()?;
        if let Some(row) = self.rows.get_mut(&key) {
            if let (Some(context), Key::Owned(owned)) = (self.connection_identity, &key) {
                incident::subscription_changed(context, *owned, Some(&row.value), &value);
            }
            row.value = value;
            row.version = version;
            row.selector_offset = 0;
            if row.unavailable {
                row.unavailable = false;
                self.unavailable = self.unavailable.saturating_sub(1);
            }
            row.dirty = !standalone;
            if row.dirty && row.ticket.is_none() {
                row.ticket = Some(version);
                self.dirty.insert(version, key);
            }
            return Ok(());
        }
        self.ordinal = self.ordinal.checked_add(1).ok_or(OutputError::Capacity)?;
        if let (Some(context), Key::Owned(owned)) = (self.connection_identity, &key) {
            incident::subscription_changed(context, *owned, None, &value);
        }
        self.order.insert(self.ordinal, key.clone());
        self.rows.insert(
            key.clone(),
            Row {
                value,
                owned: None,
                ordinal: self.ordinal,
                version,
                dirty: !standalone,
                ticket: (!standalone).then_some(version),
                unavailable: false,
                represented: standalone,
                selector_offset: 0,
                discovered_tracks: 0,
                self_context: false,
            },
        );
        if !standalone {
            self.dirty.insert(version, key);
        }
        Ok(())
    }

    fn state_record(
        key: &Key,
        value: &wire::ConfirmedState,
        version: u64,
        offset: usize,
    ) -> Result<(wire::ServerStateRecord, Option<usize>), OutputError> {
        let (confirmed, next) = selectors::slice(value, version, offset)?;
        Ok((
            wire::ServerStateRecord {
                key: Some(key.wire()),
                confirmed: Some(confirmed),
            },
            next,
        ))
    }

    pub(crate) fn set_cid(&mut self, cid: ChannelId, at: pulsebeam_runtime::time::Instant) {
        self.cid = Some(cid);
        self.initial_end.get_or_insert(self.ordinal);
        self.initial_deadline
            .get_or_insert_with(|| progress_deadline(at));
    }

    pub(crate) fn observe_execution_result(
        &mut self,
        reference: u64,
        execution: wire::ExecutionStatus,
        failure: Option<wire::Failure>,
    ) -> Result<(), OutputError> {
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
        live.execution = execution as i32;
        live.execution_failure = failure;
        self.put(key, value)
    }

    fn observe_receiver_failure(
        &mut self,
        reference: u64,
        error: Option<wire::Failure>,
    ) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        let Some(row) = self.rows.get(&key) else {
            return Ok(());
        };
        if row.owned.as_ref().is_none_or(|owned| owned.retired)
            || self.receiver_failure(reference).is_some()
        {
            return Ok(());
        }
        let error = error.unwrap_or_else(|| failure(wire::FailureCode::InvalidConfiguration));
        if matches!(
            row.value.value,
            Some(wire::confirmed_state::Value::Owned(_))
        ) {
            return self.observe_execution_result(
                reference,
                wire::ExecutionStatus::Failed,
                Some(error),
            );
        }
        self.charge(0, receiver_failure_bytes(&error))?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.receiver_failure = Some(Box::new(error));
        }
        Ok(())
    }

    fn receiver_failure(&self, reference: u64) -> Option<&wire::Failure> {
        let row = self.rows.get(&Key::Owned(reference))?;
        row.owned
            .as_ref()?
            .receiver_failure
            .as_deref()
            .or(match &row.value.value {
                Some(wire::confirmed_state::Value::Owned(live)) => live.execution_failure.as_ref(),
                _ => None,
            })
    }

    fn receiver_result(
        &self,
        reference: u64,
        execution: &crate::participant::policy::ReceiverExecution,
    ) -> Result<(wire::ExecutionStatus, Option<wire::Failure>), OutputError> {
        let error = if execution.failed {
            Some(
                self.receiver_failure(reference)
                    .ok_or(OutputError::InvalidObservation)?
                    .clone(),
            )
        } else {
            None
        };
        let status = if execution.failed {
            wire::ExecutionStatus::Failed
        } else if !execution.enabled {
            wire::ExecutionStatus::Disabled
        } else if execution.ready {
            wire::ExecutionStatus::Installed
        } else {
            wire::ExecutionStatus::WaitingForSource
        };
        Ok((status, error))
    }

    fn observe_receiver_execution(
        &mut self,
        reference: u64,
        execution: &crate::participant::policy::ReceiverExecution,
    ) -> Result<(), OutputError> {
        if self
            .rows
            .get(&Key::Owned(reference))
            .and_then(|row| row.owned.as_ref())
            .is_none_or(|owned| owned.retired)
        {
            return Ok(());
        }
        let (status, error) = self.receiver_result(reference, execution)?;
        self.observe_execution_result(reference, status, error)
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
        if let Some(&reference) = self.logical_bindings.get(&binding) {
            self.observe_logical_resource(reference, observation)?;
            return Ok(None);
        }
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
                if self.control_revision(binding).is_some()
                    && self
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
            self.discovery_reconciling = self.grant_revision != 0
                || matches!(
                    permissions,
                    ResourcePermissions::Grants { .. } | ResourcePermissions::Denied
                );
            self.permissions = permissions;
            self.permissions_changed();
            self.reset_selector_scans()?;
        }
        self.grant_revision = revision;
        self.cancel_unsent(changed)?;
        self.catalog.invalidate();
        let successor_receipt = self
            .session_state()
            .and_then(|session| session.successor_receipt.clone());
        self.put(
            Key::Session,
            confirmed(wire::confirmed_state::Value::Session(wire::SessionState {
                authorization: Some(wire::Authorization {
                    expires_at_unix_seconds: expires,
                    revision,
                }),
                closed: None,
                diagnostic: String::new(),
                successor_receipt,
            })),
        )?;
        Ok(changed)
    }

    fn session_state(&self) -> Option<&wire::SessionState> {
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
        self.session_state()?
            .successor_receipt
            .as_ref()
            .filter(|receipt| unix_now < receipt.expires_at_unix_seconds)
    }

    pub(crate) fn successor_receipt(
        &mut self,
        receipt: wire::SuccessorReceipt,
    ) -> Result<(), OutputError> {
        let Some(mut session) = self.session_state().cloned().filter(|_| !self.closed) else {
            return Err(OutputError::InvalidObservation);
        };
        session.successor_receipt = Some(receipt);
        self.put(
            Key::Session,
            confirmed(wire::confirmed_state::Value::Session(session)),
        )
    }

    pub(crate) fn close(&mut self, reason: wire::CloseReason) -> Result<(), OutputError> {
        self.closed = true;
        self.cancel_unsent_catalog()?;
        self.catalog.close();
        self.lookup_cursor = 0;
        self.closed_lookup_pending = true;
        let Some(row) = self.rows.get(&Key::Session) else {
            return Ok(());
        };
        let Some(wire::confirmed_state::Value::Session(mut session)) = row.value.value.clone()
        else {
            return Err(OutputError::InvalidObservation);
        };
        session.closed = Some(reason as i32);
        session.successor_receipt = None;
        self.put(
            Key::Session,
            confirmed(wire::confirmed_state::Value::Session(session)),
        )
    }

    pub(crate) fn terminal_sent(&self) -> bool {
        self.closed
            && !self.closed_lookup_pending
            && self.rows.get(&Key::Session).is_some_and(|row| !row.dirty)
    }

    pub(crate) fn finish_closed_lookups(&mut self, budget: usize) -> Result<(), OutputError> {
        if !self.closed_lookup_pending {
            return Ok(());
        }
        for _ in 0..budget {
            let next = self
                .order
                .range((Excluded(self.lookup_cursor), Unbounded))
                .next()
                .map(|(&ordinal, key)| (ordinal, key.clone()));
            let Some((ordinal, key)) = next else {
                self.closed_lookup_pending = false;
                return Ok(());
            };
            self.lookup_cursor = ordinal;
            if let Key::Owned(reference) = key
                && self
                    .rows
                    .get(&Key::Owned(reference))
                    .and_then(|row| row.owned.as_ref())
                    .is_some_and(|owned| !owned.retired && is_observed_intent(&owned.declaration))
            {
                self.finish_source_lookup(reference, wire::AbsenceReason::Removed)?;
            }
        }
        Ok(())
    }

    pub(crate) fn receive_input(
        &mut self,
        bytes: &[u8],
        unix_now: u64,
    ) -> Result<Vec<ExecutionCommand>, InputError> {
        let input = self.apply_input(bytes)?;
        let mut commands =
            Vec::with_capacity(input.cutoffs.len().saturating_add(input.executions.len()));
        for reference in input.cutoffs {
            commands.push(self.retirement_command(reference)?);
        }
        for (reference, report) in input.executions {
            use wire::execution_report::Outcome;
            let failure = match report.outcome {
                Some(Outcome::LogicalReceiver(outcome)) => {
                    self.report_logical_receiver(reference, report.revision, outcome, unix_now)?;
                    continue;
                }
                Some(Outcome::Failure(failure)) => failure,
                None => continue,
            };
            if !self.authorization_current(unix_now) || self.receiver_failure(reference).is_some() {
                continue;
            }
            let eligible = self.rows.get(&Key::Owned(reference)).is_some_and(|row| {
                let Some(owned) = &row.owned else {
                    return false;
                };
                let Some(wire::resource_spec::Declaration::Subscription(subscription)) =
                    &owned.declaration.declaration
                else {
                    return false;
                };
                !owned.retired
                    && matches!(
                        row.value.value,
                        Some(wire::confirmed_state::Value::Owned(_))
                    )
                    && matches!(
                        subscription
                            .binding
                            .as_ref()
                            .and_then(|binding| binding.transport.as_ref()),
                        Some(wire::track_binding::Transport::Rtp(_))
                    )
            });
            if !eligible {
                continue;
            }
            self.observe_receiver_failure(reference, Some(failure))?;
            commands.push(ExecutionCommand::restrictive(
                ExecutionAction::FailReceiver(self.execution_scope(reference)?),
            ));
        }
        Ok(commands)
    }

    fn cancel_unsent_catalog(&mut self) -> Result<(), OutputError> {
        self.cancel_unsent(false)
    }

    fn cancel_unsent(&mut self, invalidate_projection: bool) -> Result<(), OutputError> {
        let Some(output) = self
            .pending
            .as_ref()
            .and_then(|pending| pending.output.as_ref())
        else {
            return Ok(());
        };
        let batch = match self.binding_profile {
            validation::BindingProfile::Rtc => codec::decode_server(&output.bytes),
            validation::BindingProfile::Quic => codec::decode_quic_server(&output.bytes),
        }
        .map_err(|_| OutputError::InvalidObservation)?;
        if invalidate_projection || !batch.catalog_records.is_empty() {
            // Discard only locally owned output. An already handed-off batch keeps
            // its original deadline and must finish before a replacement can drain.
            if let Some(pending) = self.pending.take() {
                for selected in pending.selected {
                    self.requeue(&selected.key);
                }
            }
            self.catalog.restore_unsent(batch.catalog_records)?;
        }
        Ok(())
    }

    pub(crate) fn replace_catalog(
        &mut self,
        id: u64,
        revision: u64,
        records: Vec<wire::CatalogPageRecord>,
    ) -> Result<(), OutputError> {
        self.cancel_unsent_catalog()?;
        self.catalog.replace(id, revision, records)
    }

    pub(crate) fn fail_catalog(
        &mut self,
        id: u64,
        code: wire::FailureCode,
    ) -> Result<(), OutputError> {
        self.cancel_unsent_catalog()?;
        self.catalog.fail(id, code)
    }

    pub(crate) fn apply_input(&mut self, bytes: &[u8]) -> Result<NativeInput, InputError> {
        self.source_wait_changed();
        let batch = match self.binding_profile {
            validation::BindingProfile::Rtc => codec::decode_client(bytes),
            validation::BindingProfile::Quic => codec::decode_quic_client(bytes),
        }
        .map_err(InputError::Decode)?;
        let mut effects = NativeInput::default();
        if !self.closed {
            if !batch.catalog_records.is_empty() {
                self.cancel_unsent_catalog()
                    .map_err(|_| InputError::Capacity)?;
            }
            for record in batch.catalog_records {
                self.catalog.input(record)?;
            }
        }
        for record in batch.records {
            let reference = record.owned;
            let revision = record
                .desired
                .as_ref()
                .map(|desired| desired.revision)
                .or_else(|| record.execution.as_ref().map(|report| report.revision))
                .ok_or(InputError::Revision)?;
            if self.closed
                || revision <= self.last_revision
                || (self.reserves_web_resource_keys
                    && reference >= wire::datagram::WEB_RESOURCE_KEY_BIT)
            {
                return Err(InputError::Revision);
            }
            self.last_revision = revision;
            if let Some(report) = record.execution {
                effects.executions.push((reference, report));
                continue;
            }
            let target = record.desired.ok_or(InputError::Revision)?;
            if self.apply_desired(reference, target, DesiredInput::Batch)? {
                effects.cutoffs.push(reference);
            }
        }
        Ok(effects)
    }

    fn apply_desired(
        &mut self,
        reference: u64,
        target: wire::DesiredState,
        input: DesiredInput,
    ) -> Result<bool, InputError> {
        let key = Key::Owned(reference);
        if matches!(target.value, Some(wire::desired_state::Value::Absent(true))) {
            if self
                .rows
                .get(&key)
                .and_then(|row| row.owned.as_ref())
                .is_some_and(|owned| is_observed_intent(&owned.declaration))
            {
                let previous = self
                    .rows
                    .get(&key)
                    .and_then(|row| row.owned.as_ref())
                    .map_or(0, |owned| owned.target.encoded_len());
                self.charge(previous, target.encoded_len())
                    .map_err(|_| InputError::Capacity)?;
                let owned = self
                    .rows
                    .get_mut(&key)
                    .and_then(|row| row.owned.as_mut())
                    .ok_or(InputError::Capacity)?;
                owned.target = target;
                self.finish_source_lookup(reference, wire::AbsenceReason::Removed)?;
                return Ok(false);
            }
            let previous = self
                .rows
                .get(&key)
                .and_then(|row| row.owned.as_ref())
                .map_or(0, |owned| owned.target.encoded_len());
            if previous != 0 {
                self.charge(previous, target.encoded_len())
                    .map_err(|_| InputError::Capacity)?;
            }
            if let Some(row) = self.rows.get_mut(&key)
                && let Some(owned) = &mut row.owned
            {
                owned.target = target;
                owned.retired = true;
                owned.cutoff_pending = true;
                owned.cutoff_reason = wire::AbsenceReason::Removed;
                return Ok(true);
            } else {
                self.put(
                    key,
                    absence(target.revision, wire::AbsenceReason::Gone, None),
                )
                .map_err(|_| InputError::Capacity)?;
            }
            return Ok(false);
        }
        let Some(wire::desired_state::Value::Present(spec)) = target.value.as_ref() else {
            return Err(InputError::Revision);
        };
        if input == DesiredInput::Batch
            && self.rows.get(&key).is_some_and(|row| {
                row.owned.as_ref().is_some_and(|owned| {
                    !owned.retired && row.value.evaluated_revision < owned.target.revision
                })
            })
        {
            return Err(InputError::Revision);
        }
        let existing = self.rows.get(&key).and_then(|row| row.owned.as_ref());
        if input == DesiredInput::Batch
            && reference < target.revision
            && existing.is_none_or(|owned| owned.retired)
        {
            self.put(
                key,
                absence(
                    target.revision,
                    wire::AbsenceReason::Gone,
                    Some(failure(wire::FailureCode::ResourceGone)),
                ),
            )
            .map_err(|_| InputError::Capacity)?;
            return Ok(false);
        }
        let ordered_web_media = self.reserves_web_resource_keys
            && input == DesiredInput::Batch
            && match spec.declaration.as_ref() {
                Some(wire::resource_spec::Declaration::Publication(publication)) => matches!(
                    &publication.kind,
                    Some(
                        wire::publication_spec::Kind::Audio(_)
                            | wire::publication_spec::Kind::Video(_)
                    )
                ),
                Some(wire::resource_spec::Declaration::Subscription(subscription)) => matches!(
                    subscription.kind(),
                    wire::TrackKind::Audio | wire::TrackKind::Video
                ),
                _ => false,
            };
        let invalid = ordered_web_media
            || validation::validate_spec_for(spec, self.binding_profile).is_err()
            || matches!(
                spec.declaration.as_ref(),
                Some(wire::resource_spec::Declaration::Subscription(subscription))
                    if crate::entity::RoomId::new(&subscription.source_room).is_err()
            )
            || existing.is_some_and(|owned| {
                !validation::declarations_equivalent(&owned.declaration, spec)
            });
        if invalid {
            self.reject_desired(
                reference,
                target,
                input,
                wire::FailureCode::InvalidConfiguration,
            )?;
            return Ok(false);
        }
        if !self.permits_owned_intent(spec) {
            if existing.is_some() {
                let previous = existing.map_or(0, |owned| owned.target.encoded_len());
                let lookup = existing.is_some_and(|owned| is_observed_intent(&owned.declaration));
                self.charge(previous, target.encoded_len())
                    .map_err(|_| InputError::Capacity)?;
                self.rows
                    .get_mut(&key)
                    .and_then(|row| row.owned.as_mut())
                    .ok_or(InputError::Capacity)?
                    .target = target;
                let reason = self.permission_denial_reason(reference);
                if lookup {
                    self.finish_source_lookup(reference, reason)?;
                } else {
                    self.revoke(reference, reason)?;
                    return Ok(true);
                }
            } else {
                self.reject_desired(
                    reference,
                    target,
                    input,
                    wire::FailureCode::PermissionDenied,
                )?;
            }
            return Ok(false);
        }
        let is_new = existing.is_none();
        if let Some(label) = publication_key(spec)
            && self
                .publications
                .get(&label)
                .is_some_and(|owner| *owner != reference)
        {
            self.reject_desired(
                reference,
                target,
                input,
                wire::FailureCode::InvalidConfiguration,
            )?;
            return Ok(false);
        }
        if !live_fits(spec)
            || (selector_spec(spec).is_some() && is_new && self.selectors.full())
            || (publication_key(spec).is_some()
                && is_new
                && self.publications.len() >= MAX_PUBLICATIONS)
        {
            self.reject_desired(
                reference,
                target,
                input,
                wire::FailureCode::CapacityExceeded,
            )?;
            return Ok(false);
        }
        let accepted_revision = target.revision;
        let observes_source = is_observed_intent(spec);
        let previous = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .map_or(0, |owned| owned.target.encoded_len());
        let next = target
            .encoded_len()
            .saturating_add(if is_new { spec.encoded_len() } else { 0 });
        self.charge(previous, next)
            .map_err(|_| InputError::Capacity)?;
        let (publication, declaration) = if is_new {
            (publication_key(spec), Some(spec.as_ref().clone()))
        } else {
            (None, None)
        };
        if let Some(row) = self.rows.get_mut(&key)
            && let Some(owned) = &mut row.owned
        {
            owned.target = target;
        } else {
            // The pending creation exists before preparation and owns its immutable declaration.
            self.put(key.clone(), absence(0, wire::AbsenceReason::Gone, None))
                .map_err(|_| InputError::Capacity)?;
            if let Some(label) = publication {
                self.publications.insert(label, reference);
            }
            let declaration = declaration.ok_or(InputError::Capacity)?;
            let row = self.rows.get_mut(&key).ok_or(InputError::Capacity)?;
            row.owned = Some(Owned {
                receiver_source: None,
                receiver_binding: None,
                receiver_failure: None,
                logical_binding: None,
                declaration,
                target,
                active: None,
                queued: false,
                retired: false,
                cutoff_pending: false,
                cutoff_reason: wire::AbsenceReason::Removed,
                execution_bytes: 0,
                storage_sequence: 0,
            });
            // Pending entries have no authoritative absence to send.
            row.dirty = false;
        }
        if observes_source {
            self.project_observed_intent(reference, accepted_revision)?;
        } else {
            self.queue_preparation(reference);
        }
        Ok(false)
    }

    fn finish_source_lookup(
        &mut self,
        reference: u64,
        reason: wire::AbsenceReason,
    ) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        self.selectors.remove(reference);
        let (revision, target_bytes) = {
            let row = self.rows.get(&key).ok_or(OutputError::InvalidObservation)?;
            let owned = row.owned.as_ref().ok_or(OutputError::InvalidObservation)?;
            (owned.target.revision, owned.target.encoded_len())
        };
        let next_target = wire::DesiredState {
            revision,
            value: Some(wire::desired_state::Value::Absent(true)),
        };
        self.charge(target_bytes, next_target.encoded_len())?;
        let owned = self
            .rows
            .get_mut(&key)
            .and_then(|row| row.owned.as_mut())
            .ok_or(OutputError::InvalidObservation)?;
        owned.retired = true;
        owned.target = next_target;
        if !self.closed && self.request_logical_retirement(reference) {
            self.revoke(reference, reason)?;
        } else {
            let owned = self
                .rows
                .get_mut(&key)
                .and_then(|row| row.owned.as_mut())
                .ok_or(OutputError::InvalidObservation)?;
            owned.cutoff_pending = false;
            self.put(key, absence(revision, reason, None))?;
        }
        self.sync_lookup_interest(reference)
    }

    fn lookup_interest_bytes(address: &wire::LogicalSourceAddress) -> usize {
        std::mem::size_of::<(u64, wire::LogicalSourceAddress)>()
            .saturating_add(address.room.len())
            .saturating_add(address.participant_id.len())
            .saturating_add(address.track_id.len())
    }

    fn sync_lookup_interest(&mut self, reference: u64) -> Result<(), OutputError> {
        let next = self.rows.get(&Key::Owned(reference)).and_then(|row| {
            let owned = row.owned.as_ref()?;
            let spec = observed_spec(row.value.value.as_ref()?)?;
            if owned.retired || !enabled(spec) || !self.permissions.permits_intent(spec) {
                return None;
            }
            observed_address(spec).cloned()
        });
        let previous = self.lookup_interests.get(&reference).cloned();
        if previous == next {
            return Ok(());
        }
        let previous_bytes = previous.as_ref().map_or(0, Self::lookup_interest_bytes);
        let next_bytes = next.as_ref().map_or(0, Self::lookup_interest_bytes);
        let queued_bytes = previous_bytes.saturating_add(next_bytes);
        self.charge(previous_bytes, next_bytes.saturating_add(queued_bytes))?;
        if let Some(address) = previous {
            self.lookup_interests.remove(&reference);
            self.lookup_changes.push_back(LookupInterestChange {
                reference,
                address,
                active: false,
            });
        }
        if let Some(address) = next {
            self.lookup_interests.insert(reference, address.clone());
            self.lookup_changes.push_back(LookupInterestChange {
                reference,
                address,
                active: true,
            });
        }
        Ok(())
    }

    pub(in crate::control) fn wants_media(&self, reference: u64) -> bool {
        self.rows.get(&Key::Owned(reference)).is_some_and(|row| {
            matches!(
                row.value.value.as_ref(),
                Some(
                    wire::confirmed_state::Value::LogicalSubscription(_)
                        | wire::confirmed_state::Value::SubscriptionSelector(_)
                )
            )
        })
    }

    pub(crate) fn take_lookup_changes(&mut self) -> Vec<LookupInterestChange> {
        let changes = self.lookup_changes.drain(..).collect::<Vec<_>>();
        let bytes = changes.iter().fold(0usize, |total, change| {
            total.saturating_add(Self::lookup_interest_bytes(&change.address))
        });
        let _ = self.charge(bytes, 0);
        changes
    }

    fn project_observed_intent(
        &mut self,
        reference: u64,
        evaluated_revision: u64,
    ) -> Result<(), InputError> {
        let key = Key::Owned(reference);
        let owned = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .ok_or(InputError::Capacity)?;
        let spec = owned
            .target
            .value
            .as_ref()
            .and_then(|target| match target {
                wire::desired_state::Value::Present(spec) => Some(spec.as_ref().clone()),
                wire::desired_state::Value::Absent(_) => None,
            })
            .ok_or(InputError::Capacity)?;
        use wire::{confirmed_state::Value, resource_spec::Declaration};
        let is_enabled = enabled(&spec);
        let row = self.rows.get_mut(&key).ok_or(InputError::Capacity)?;
        let current = row.value.value.as_ref();
        if is_enabled
            && let Some(binding) = row
                .owned
                .as_mut()
                .and_then(|owned| owned.logical_binding.as_mut())
            && !binding.retiring
            && (binding.needs_preparation()
                || current
                    .and_then(observed_spec)
                    .is_some_and(|previous| previous.settings != spec.settings))
        {
            // Keep the installed policy authoritative until its replacement is evaluated.
            binding.wanted_revision = evaluated_revision;
            self.queue_preparation(reference);
            return Ok(());
        }
        let projected = match spec.declaration.as_ref() {
            Some(Declaration::LogicalSubscription(_)) => {
                let mut next = match current {
                    Some(Value::LogicalSubscription(previous)) => previous.as_ref().clone(),
                    _ => wire::LogicalSubscriptionState::default(),
                };
                if !is_enabled {
                    self.request_logical_retirement(reference);
                    set_logical_source(&mut next, None, None).map_err(|_| InputError::Capacity)?;
                }
                next.spec = Some(spec);
                Value::LogicalSubscription(Box::new(next))
            }
            Some(Declaration::SubscriptionSelector(_)) => {
                let previous = match current {
                    Some(Value::SubscriptionSelector(previous)) => Some(previous.as_ref()),
                    _ => None,
                };
                Value::SubscriptionSelector(Box::new(
                    self.selectors.project(reference, spec, previous),
                ))
            }
            _ => return Err(InputError::Capacity),
        };
        let mut value = confirmed(projected);
        value.evaluated_revision = evaluated_revision;
        self.put(key, value).map_err(|_| InputError::Capacity)?;
        self.sync_lookup_interest(reference)
            .map_err(|_| InputError::Capacity)
    }

    fn reject_desired(
        &mut self,
        reference: u64,
        target: wire::DesiredState,
        input: DesiredInput,
        code: wire::FailureCode,
    ) -> Result<(), InputError> {
        if input == DesiredInput::Datagram {
            // Keep any earlier owned execution available for cutoff or a corrected
            // intent. Only the new proposal, not that execution, was rejected.
            return self.reject_control(reference, code);
        }
        let rejection = failure(code);
        let key = Key::Owned(reference);
        let previous = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .map_or(0, |owned| owned.target.encoded_len());
        if previous != 0 {
            self.charge(previous, target.encoded_len())
                .map_err(|_| InputError::Capacity)?;
        }
        if let Some(row) = self.rows.get_mut(&key)
            && let Some(owned) = &mut row.owned
        {
            owned.target = target.clone();
            let mut value = row.value.clone();
            if !matches!(
                value.value,
                Some(
                    wire::confirmed_state::Value::Owned(_)
                        | wire::confirmed_state::Value::LogicalSubscription(_)
                        | wire::confirmed_state::Value::SubscriptionSelector(_)
                )
            ) {
                owned.retired = true;
                value.value = Some(wire::confirmed_state::Value::Absent(wire::AbsentState {
                    reason: wire::AbsenceReason::CreateRejected as i32,
                }));
            }
            value.evaluated_revision = target.revision;
            value.rejection = Some(rejection);
            self.put(key, value).map_err(|_| InputError::Capacity)?;
            self.release_label(reference);
            Ok(())
        } else {
            self.put(
                key,
                absence(
                    target.revision,
                    wire::AbsenceReason::CreateRejected,
                    Some(rejection),
                ),
            )
            .map_err(|_| InputError::Capacity)
        }
    }

    fn queue_preparation(&mut self, reference: u64) {
        let revision = self.control_revision(reference);
        if let Some(row) = self.rows.get_mut(&Key::Owned(reference))
            && let Some(owned) = &mut row.owned
            && revision.is_none_or(|revision| owned.target.revision == revision)
            && !owned.retired
            && owned.active.is_none()
            && !owned.queued
            && (owned
                .logical_binding
                .as_ref()
                .is_some_and(|binding| binding.needs_preparation())
                || row.value.evaluated_revision < owned.target.revision)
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
        self.source_scan || (!self.preparations.is_empty() && self.authorization_current(unix_now))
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
            let (physical, revision, logical_owner) =
                if let Some(binding) = &mut owned.logical_binding {
                    if !binding.needs_preparation() {
                        continue;
                    }
                    if binding.wanted_revision != binding.id {
                        let Some(wire::desired_state::Value::Present(spec)) =
                            owned.target.value.as_ref()
                        else {
                            return Err(OutputError::InvalidObservation);
                        };
                        binding.exact.settings.clone_from(&spec.settings);
                    }
                    (
                        binding.id,
                        binding.wanted_revision,
                        std::num::NonZeroU64::new(reference),
                    )
                } else {
                    if row.value.evaluated_revision >= owned.target.revision
                        || self
                            .resource_wire
                            .as_ref()
                            .and_then(|reducer| reducer.revision(reference))
                            .is_some_and(|revision| revision != owned.target.revision)
                        || !matches!(
                            owned.target.value,
                            Some(wire::desired_state::Value::Present(_))
                        )
                    {
                        continue;
                    }
                    (reference, owned.target.revision, None)
                };
            let sequence = self.next_execution_sequence()?;
            let work = Preparation {
                reference: physical,
                revision,
                logical_owner,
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
        let key = Key::Owned(work.owned());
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
        self.queue_preparation(work.owned());
        self.collect(&key)?;
        Ok(())
    }

    pub(in crate::control) fn refresh_source_lookups<'a>(
        &mut self,
        budget: usize,
        unix_now: u64,
        branches: &DataBranchIds,
        mut source: impl FnMut(&wire::LogicalSourceAddress) -> Option<super::ResolvedSource<'a>>,
    ) -> Result<(), OutputError> {
        for _ in 0..budget {
            let next = self
                .order
                .range((Excluded(self.lookup_cursor), Unbounded))
                .next()
                .map(|(&ordinal, key)| (ordinal, key.clone()));
            let Some((ordinal, key)) = next else {
                self.lookup_cursor = 0;
                self.lookup_refresh_pending = std::mem::take(&mut self.lookup_refresh_again);
                return Ok(());
            };
            self.lookup_cursor = ordinal;
            let Key::Owned(reference) = key else {
                continue;
            };
            let Some(row) = self.rows.get(&Key::Owned(reference)) else {
                continue;
            };
            let Some(owned) = row.owned.as_ref() else {
                continue;
            };
            if owned.retired {
                continue;
            }
            let Some(spec) = row.value.value.as_ref().and_then(observed_spec) else {
                continue;
            };
            let resolved = if enabled(spec)
                && self.authorization_current(unix_now)
                && self.permissions.permits_intent(spec)
            {
                let address = observed_address(spec).ok_or(OutputError::InvalidObservation)?;
                source(address).and_then(|source| {
                    let fabric_source = source.track.fabric_data_source();
                    let track = track_descriptor(source.track)?;
                    if matches!(
                        &spec.declaration,
                        Some(wire::resource_spec::Declaration::LogicalSubscription(_))
                    ) && (address.kind == wire::TrackKind::Data as i32)
                        != fabric_source.is_some()
                    {
                        return None;
                    }
                    validation::matches_source_address(&track, address)
                        .then_some((track, fabric_source))
                })
            } else {
                None
            };
            let mut value = row.value.clone();
            let Some(wire::confirmed_state::Value::LogicalSubscription(subscription)) =
                &mut value.value
            else {
                return Err(OutputError::InvalidObservation);
            };
            self.reconcile_logical_source(reference, subscription, resolved, branches)?;
            self.put(Key::Owned(reference), value)?;
        }
        self.lookup_refresh_pending = self
            .order
            .range((Excluded(self.lookup_cursor), Unbounded))
            .next()
            .is_some();
        if !self.lookup_refresh_pending {
            self.lookup_cursor = 0;
            self.lookup_refresh_pending = self.lookup_refresh_again;
            self.lookup_refresh_again = false;
        }
        Ok(())
    }

    pub(crate) fn lookup_refresh_pending(&self) -> bool {
        self.lookup_refresh_pending
    }

    pub(crate) fn source_lookup_changed(&mut self) {
        if self.lookup_refresh_pending {
            self.lookup_refresh_again = true;
        } else {
            self.lookup_cursor = 0;
            self.lookup_refresh_pending = true;
        }
    }

    pub(crate) fn preparation_spec(&self, work: &Preparation) -> Option<&wire::ResourceSpec> {
        let owned = self.rows.get(&Key::Owned(work.owned()))?.owned.as_ref()?;
        if work.logical_owner.is_some() {
            let binding = owned.logical_binding.as_ref()?;
            return (!self.closed
                && !owned.retired
                && !binding.retiring
                && binding.id == work.reference
                && owned.active == Some(work.stamp())
                && self.grant_revision == work.grant_revision)
                .then_some(&binding.exact);
        }
        if self.closed
            || owned.retired
            || owned.active != Some(work.stamp())
            || owned.target.revision != work.revision
            || self
                .control_revision(work.owned())
                .is_some_and(|revision| revision != work.revision)
            || self.grant_revision != work.grant_revision
        {
            return None;
        }
        let wire::desired_state::Value::Present(spec) = owned.target.value.as_ref()? else {
            return None;
        };
        Some(spec)
    }

    #[cfg(test)]
    pub(crate) fn prepare_execution<'a>(
        &mut self,
        work: &Preparation,
        unix_now: u64,
        capabilities: Option<&wire::RtpCapabilities>,
        source: impl FnOnce(PublicationKey) -> Option<super::ResolvedSource<'a>>,
    ) -> Result<Option<ExecutionCommand>, OutputError> {
        self.prepare_execution_in_room(
            work,
            unix_now,
            capabilities.map(crate::control::rtp::Admission::fixture),
            |_, track| source(track),
        )
    }

    pub(crate) fn prepare_execution_in_room<'a>(
        &mut self,
        work: &Preparation,
        unix_now: u64,
        rtp: Option<crate::control::rtp::Admission<'_>>,
        source: impl FnOnce(&str, PublicationKey) -> Option<super::ResolvedSource<'a>>,
    ) -> Result<Option<ExecutionCommand>, OutputError> {
        match self.compile_execution_in_room(work, rtp, source) {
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
                            Some(subscription.source_room.clone())
                        }
                        _ => None,
                    })
                    .ok_or(OutputError::InvalidObservation)?;
                self.retain_source_wait(work, source, source_room)?;
                Ok(None)
            }
            Ok(command) => Ok(Some(command)),
            Err(error) => {
                if work.logical_owner.is_some() {
                    self.complete_logical(*work, Err(error), unix_now)?;
                    return Ok(None);
                }
                if error.code == wire::FailureCode::PermissionDenied as i32 {
                    let reason = self.permission_denial_reason(work.reference);
                    self.revoke(work.reference, reason)?;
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
        source: impl FnOnce(PublicationKey) -> Option<super::ResolvedSource<'a>>,
    ) -> Result<ExecutionCommand, wire::Failure> {
        self.compile_execution_in_room(
            work,
            capabilities.map(crate::control::rtp::Admission::fixture),
            |_, track| source(track),
        )
    }

    fn compile_execution_in_room<'a>(
        &mut self,
        work: &Preparation,
        rtp: Option<crate::control::rtp::Admission<'_>>,
        source: impl FnOnce(&str, PublicationKey) -> Option<super::ResolvedSource<'a>>,
    ) -> Result<ExecutionCommand, wire::Failure> {
        use crate::control::native::PreparedResource;
        self.preparation_spec(work)
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let prior_storage = self
            .rows
            .get(&Key::Owned(work.owned()))
            .and_then(|row| row.owned.as_ref())
            .map(|owned| owned.storage_sequence)
            .filter(|&sequence| sequence != 0);
        if !self.owned_may_continue(work.owned()) {
            return Err(failure(wire::FailureCode::PermissionDenied));
        }
        let resource = if let Some(publication) = self.prepare_publication(work, rtp)? {
            PreparedResource::Publication(publication)
        } else {
            PreparedResource::Receiver(self.prepare_receiver(work, rtp, source)?)
        };
        if let Some(owned) = self
            .rows
            .get_mut(&Key::Owned(work.owned()))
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
            .get(&Key::Owned(work.owned()))
            .and_then(|row| row.owned.as_ref())
            .is_some_and(|owned| owned.execution_bytes != 0);
        if !reserved {
            self.reserve_execution(work.owned(), bytes)
                .map_err(|_| failure(wire::FailureCode::CapacityExceeded))?;
        }
        Ok(Some(plan))
    }

    fn prepare_receiver<'a>(
        &mut self,
        work: &Preparation,
        rtp: Option<crate::control::rtp::Admission<'_>>,
        source: impl FnOnce(&str, PublicationKey) -> Option<super::ResolvedSource<'a>>,
    ) -> Result<crate::control::native::ReceiverPreparation, wire::Failure> {
        use crate::control::native::{ReceiveTransport, Receiver, ReceiverPreparation};
        let spec = self
            .preparation_spec(work)
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let target = crate::control::native::receiver_target(spec).map_err(failure)?;
        if let Some(binding) = self
            .rows
            .get(&Key::Owned(work.owned()))
            .and_then(|row| row.owned.as_ref())
            .and_then(|owned| owned.receiver_binding)
        {
            if !binding.available {
                return Err(failure(wire::FailureCode::Incompatible));
            }
            let policy =
                crate::control::native::receiver_policy(spec, binding.rtp).map_err(failure)?;
            let preview = crate::participant::policy::ReceiverExecution {
                source: target.source,
                enabled: policy.enabled,
                ready: false,
                failed: false,
            };
            self.project_receiver(work, &preview)?;
            return Ok(ReceiverPreparation::Policy(policy));
        }
        let source = source(&target.source_room, target.source);
        if source
            .as_ref()
            .is_some_and(|source| source.track.id() != target.source)
        {
            return Err(failure(wire::FailureCode::Incompatible));
        }
        let Some(source) = source.filter(super::ResolvedSource::is_available) else {
            if work.logical_owner.is_some() || !target.wait_for_source {
                return Err(failure(wire::FailureCode::ResourceGone));
            }
            let source = target.source;
            self.reserve_execution(work.owned(), 4096)
                .map_err(|_| failure(wire::FailureCode::CapacityExceeded))?;
            return Ok(ReceiverPreparation::Waiting(source));
        };
        let track = track_descriptor(source.track)
            .ok_or_else(|| failure(wire::FailureCode::Incompatible))?;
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
        let data_v1_offer = work
            .logical_owner
            .and_then(|owner| self.rows.get(&Key::Owned(owner.get())))
            .and_then(|row| row.owned.as_ref()?.logical_binding.as_ref())
            .filter(|binding| binding.id == work.reference && !binding.retiring)
            .and_then(|binding| binding.data_v1_offer.as_ref());
        let (transport, policy) =
            crate::control::native::receiver(spec, source.track, &track, rtp, data_v1_offer)
                .map_err(|code| wire::Failure {
                    diagnostic: "native receiver transport preparation failed".to_owned(),
                    ..failure(code)
                })?;
        let plan = Receiver {
            source_room: source.track.meta().room,
            source: source.track.clone(),
            source_id: track.publication_id.clone(),
            transport,
            policy,
        };
        let bytes = crate::participant::Connection::native_receiver_execution_bytes(
            &track.track_id,
            &plan.source_id,
            match &plan.transport {
                ReceiveTransport::Rtp(rtp) => Some(rtp.kind),
                ReceiveTransport::FabricData(_)
                | ReceiveTransport::QuicData(_)
                | ReceiveTransport::QuicRtp(_) => None,
            },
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
                .get(&Key::Owned(work.owned()))
                .and_then(|row| row.owned.as_ref())
                .is_some_and(|owned| {
                    owned.active == Some(work.stamp())
                        || owned.storage_sequence == work.scope().sequence
                })
        {
            self.reserve_execution(work.owned(), 0)?;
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
            && self.owned_may_continue(work.owned())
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
                .get_mut(&Key::Owned(deferral.work.owned()))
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
        if work.logical_owner.is_some() {
            let result = result
                .map_err(super::execution_failure)
                .and_then(|execution| match execution {
                    ResourceExecution::Receiver(receiver) => Ok(receiver),
                    ResourceExecution::Publication(_) => {
                        Err(failure(wire::FailureCode::InternalFailure))
                    }
                });
            self.complete_logical(work, result, unix_now)?;
            return Ok(ExecutionDisposition::Accepted);
        }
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
        let key = Key::Owned(work.owned());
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
        let Some(row) = self.rows.get_mut(&key) else {
            return Ok(false);
        };
        let Some(owned) = &mut row.owned else {
            return Ok(false);
        };
        let value = match result {
            Ok(live) => wire::ConfirmedState {
                evaluated_revision: work.revision,
                rejection: None,
                value: Some(wire::confirmed_state::Value::Owned(Box::new(live))),
            },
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
        self.release_receiver_source(work.owned())?;
        self.release_receiver_failure(work.owned())?;
        self.release_label(work.owned());
        if self.control_revision(work.owned()).is_some() {
            self.collect(&Key::Owned(work.owned()))?;
        }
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
        let failure_bytes = if bytes == 0 {
            owned
                .receiver_failure
                .as_deref()
                .map_or(0, receiver_failure_bytes)
        } else {
            0
        };
        let previous = owned
            .execution_bytes
            .saturating_add(source_bytes)
            .saturating_add(failure_bytes);
        self.charge(previous, bytes)?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.execution_bytes = bytes;
            if bytes == 0 {
                owned.storage_sequence = 0;
                owned.receiver_source = None;
                owned.receiver_binding = None;
                owned.receiver_failure = None;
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
        let preview = wire::LiveResource {
            data_v1_source: None,
            spec: Some(
                self.preparation_spec(work)
                    .ok_or(OutputError::InvalidObservation)?
                    .clone(),
            ),
            participant: Some(participant.clone()),
            track: Some(track.clone()),
            ..Default::default()
        };
        if !execution_fits(&preview) {
            return Err(OutputError::Capacity);
        }
        let key = Key::Owned(work.owned());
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

    fn release_receiver_failure(&mut self, reference: u64) -> Result<(), OutputError> {
        let key = Key::Owned(reference);
        let bytes = self
            .rows
            .get(&key)
            .and_then(|row| row.owned.as_ref())
            .and_then(|owned| owned.receiver_failure.as_deref())
            .map_or(0, receiver_failure_bytes);
        self.charge(bytes, 0)?;
        if let Some(owned) = self.rows.get_mut(&key).and_then(|row| row.owned.as_mut()) {
            owned.receiver_failure = None;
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
        if !matches!(
            spec.declaration,
            Some(wire::resource_spec::Declaration::Publication(_))
        ) {
            return Err(failure(wire::FailureCode::InvalidConfiguration));
        }
        let live = wire::LiveResource {
            data_v1_source: execution.data_v1_source.map(std::num::NonZeroU64::get),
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
            .get(&Key::Owned(work.owned()))
            .and_then(|row| {
                row.owned
                    .as_ref()
                    .and_then(|owned| owned.receiver_source.as_ref())
                    .map(|source| (&source.participant, &source.track))
                    .or_else(|| match &row.value.value {
                        Some(wire::confirmed_state::Value::Owned(live)) => {
                            live.participant.as_ref().zip(live.track.as_ref())
                        }
                        _ => None,
                    })
            })
            .filter(|(_, track)| track.publication_id == execution.source.as_str())
            .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?;
        let (status, execution_failure) = self
            .receiver_result(work.owned(), execution)
            .map_err(|_| failure(wire::FailureCode::InternalFailure))?;
        let live = wire::LiveResource {
            data_v1_source: None,
            spec: Some(
                self.preparation_spec(work)
                    .ok_or_else(|| failure(wire::FailureCode::ResourceGone))?
                    .clone(),
            ),
            participant: Some(participant.clone()),
            track: Some(track.clone()),
            execution: status as i32,
            execution_failure,
            activity: None,
        };
        if !execution_fits(&live) {
            return Err(failure(wire::FailureCode::CapacityExceeded));
        }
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
        Ok(())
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
        let value = if matches!(
            owned.cutoff_reason,
            wire::AbsenceReason::PermissionRevoked | wire::AbsenceReason::CreateRejected
        ) {
            absence(
                row.value.evaluated_revision.max(owned.target.revision),
                owned.cutoff_reason,
                Some(failure(wire::FailureCode::PermissionDenied)),
            )
        } else if owned.cutoff_reason != wire::AbsenceReason::Removed {
            absence(
                row.value.evaluated_revision,
                owned.cutoff_reason,
                row.value.rejection.clone(),
            )
        } else if row.value.evaluated_revision > owned.target.revision {
            row.value.clone()
        } else {
            absence(owned.target.revision, wire::AbsenceReason::Removed, None)
        };
        let key = Key::Owned(reference);
        self.put(key.clone(), value)?;
        self.release_label(reference);
        if self.control_revision(reference).is_some() {
            self.collect(&key)?;
        }
        Ok(())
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

    pub(crate) fn needs_poll(&self) -> bool {
        self.cid.is_some()
            && self.grant_revision != 0
            && self.pending.as_ref().map_or_else(
                || !self.dirty.is_empty() || !self.initial_complete || self.catalog.pending(),
                |pending| {
                    pending.output.is_some()
                        || self.deadline().is_some_and(|deadline| {
                            pulsebeam_runtime::time::Instant::now() >= deadline
                        })
                },
            )
    }

    #[cfg(test)]
    fn enumeration_progress(&self) -> u64 {
        self.initial_cursor
    }

    pub(crate) fn deadline(&self) -> Option<pulsebeam_runtime::time::Instant> {
        self.progress_deadline()
            .into_iter()
            .chain(self.source_deadlines.first().map(|(deadline, _)| *deadline))
            .min()
    }

    fn progress_deadline(&self) -> Option<pulsebeam_runtime::time::Instant> {
        self.pending
            .as_ref()
            .map(|pending| pending.deadline)
            .into_iter()
            .chain(self.initial_deadline)
            .min()
    }

    pub(crate) fn poll(&mut self) -> Result<Option<&SignalingOutput>, OutputError> {
        if self
            .progress_deadline()
            .is_some_and(|deadline| pulsebeam_runtime::time::Instant::now() >= deadline)
        {
            return Err(OutputError::ProgressExpired);
        }
        if self.pending.is_some() {
            return Ok(self
                .pending
                .as_ref()
                .and_then(|pending| pending.output.as_ref()));
        }
        let Some(cid) = self.cid else { return Ok(None) };
        if self.grant_revision == 0 {
            return Ok(None);
        }
        let session_dirty = self.rows.get(&Key::Session).is_some_and(|row| row.dirty);
        if self.unavailable != 0 && !session_dirty && !self.discovery_reconciling {
            return Err(OutputError::InvalidObservation);
        }
        let mut keys = Vec::new();
        let mut seen = BTreeSet::new();
        if self.rows.get(&Key::Session).is_some_and(|row| row.dirty) {
            keys.push(Key::Session);
            seen.insert(Key::Session);
        }
        // Reserve initial-key progress even under continuous live churn.
        let end = self.initial_end.unwrap_or(0);
        let mut cursor = self.initial_cursor;
        if !self.initial_complete && self.unavailable == 0 {
            for (ordinal, key) in self
                .order
                .range((
                    std::ops::Bound::Excluded(cursor),
                    std::ops::Bound::Included(end),
                ))
                .take(SELECT_WORK / 2)
            {
                cursor = *ordinal;
                if self.rows.get(key).is_some_and(|row| !row.represented)
                    && seen.insert(key.clone())
                {
                    keys.push(key.clone());
                }
            }
        }
        for _ in 0..if self.unavailable == 0 {
            SELECT_WORK / 2
        } else {
            0
        } {
            let Some((ticket, key)) = self.dirty.pop_first() else {
                break;
            };
            if let Some(row) = self.rows.get_mut(&key) {
                if row.ticket != Some(ticket) {
                    continue;
                }
                row.ticket = None;
                if row.dirty && seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
        }
        let mut batch = wire::ServerStateBatch::default();
        if self.catalog_first && !session_dirty {
            self.catalog.append(&mut batch);
        }
        let mut selected = Vec::new();
        let mut selected_cursor = cursor;
        for key in keys {
            if batch
                .records
                .len()
                .saturating_add(batch.catalog_records.len())
                == codec::MAX_RECORDS
            {
                self.requeue(&key);
                continue;
            }
            let Some(row) = self.rows.get(&key) else {
                continue;
            };
            if self.discovery_reconciling
                && matches!(key, Key::Participant(_) | Key::Publication(_))
                || row.owned.as_ref().is_some_and(|owned| {
                    owned.cutoff_pending
                        || !owned.retired
                            && (row.value.evaluated_revision == 0
                                || matches!(key, Key::Owned(reference)
                                    if self.permission_sweep.is_some()
                                        && !self.owned_may_continue(reference)))
                })
            {
                self.requeue(&key);
                continue;
            }
            let (record, next_offset) =
                Self::state_record(&key, &row.value, row.version, row.selector_offset)?;
            let candidate_len = batch
                .encoded_len()
                .saturating_add(record.encoded_len())
                .saturating_add(3);
            if candidate_len > codec::MAX_FRAME_SIZE {
                self.requeue(&key);
                continue;
            }
            if row.ordinal <= cursor && row.ordinal <= end {
                selected_cursor = selected_cursor.max(row.ordinal);
            }
            selected.push(SelectedRow {
                key,
                version: row.version,
                next_selector_offset: next_offset,
            });
            batch.records.push(record);
        }
        if !self.catalog_first || session_dirty {
            self.catalog.append(&mut batch);
        }
        // Do not pass an initial key that did not fit the selected batch.
        let remaining = self
            .order
            .range((
                std::ops::Bound::Excluded(self.initial_cursor),
                std::ops::Bound::Included(end),
            ))
            .take(SELECT_WORK)
            .find(|(_, key)| {
                self.rows.get(*key).is_some_and(|row| !row.represented)
                    && !selected.iter().any(|selected| {
                        &selected.key == *key && selected.next_selector_offset.is_none()
                    })
            });
        if let Some((first, _)) = remaining {
            selected_cursor = selected_cursor.min(first.saturating_sub(1));
        } else {
            selected_cursor = cursor;
        }
        if self
            .order
            .range((
                std::ops::Bound::Excluded(selected_cursor),
                std::ops::Bound::Included(end),
            ))
            .next()
            .is_none()
        {
            selected_cursor = end;
        }
        batch.initial_complete = self.unavailable == 0
            && !self.discovery_reconciling
            && !self.initial_complete
            && selected_cursor == end;
        if batch.encoded_len() > codec::MAX_FRAME_SIZE {
            batch.initial_complete = false;
        }
        if batch.records.is_empty() && batch.catalog_records.is_empty() && !batch.initial_complete {
            self.initial_cursor = selected_cursor;
            return Ok(None);
        }
        let bytes = self.encode_batch(&batch).map_err(OutputError::Encode)?;
        self.catalog_first = !self.catalog_first;
        let sequence = self
            .output_sequence
            .checked_add(1)
            .ok_or(OutputError::Capacity)?;
        let selected_at = pulsebeam_runtime::time::Instant::now();
        let deadline = progress_deadline(selected_at);
        let deadline = self
            .initial_deadline
            .map_or(deadline, |initial| initial.min(deadline));
        self.output_sequence = sequence;
        self.pending = Some(Pending {
            output: Some(SignalingOutput {
                sequence,
                cid,
                bytes,
                deadline,
            }),
            sequence,
            cid,
            selected,
            initial_cursor: selected_cursor,
            initial_complete: batch.initial_complete,
            selected_at,
            deadline,
        });
        Ok(self
            .pending
            .as_ref()
            .and_then(|pending| pending.output.as_ref()))
    }

    fn requeue(&mut self, key: &Key) {
        if let Some(row) = self.rows.get_mut(key)
            && row.ticket.is_none()
        {
            row.ticket = Some(row.version);
            self.dirty.insert(row.version, key.clone());
        }
    }

    pub(crate) fn take_output(&mut self) -> Option<SignalingOutput> {
        self.pending.as_mut()?.output.take()
    }

    pub(crate) fn restore_output(&mut self, output: SignalingOutput) -> Result<(), OutputError> {
        let Some(pending) = self.pending.as_mut() else {
            return Err(OutputError::InvalidObservation);
        };
        if pending.sequence != output.sequence
            || pending.cid != output.cid
            || pending.deadline != output.deadline
            || pending.output.is_some()
        {
            return Err(OutputError::InvalidObservation);
        }
        pending.output = Some(output);
        Ok(())
    }

    pub(crate) fn commit_sent(&mut self, progress: SignalingProgress) -> Result<bool, OutputError> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(false);
        };
        if pending.sequence != progress.sequence
            || pending.cid != progress.cid
            || pending.output.is_some()
        {
            return Ok(false);
        }
        if progress.at >= pending.deadline {
            return Err(OutputError::ProgressExpired);
        }
        let Some(pending) = self.pending.take() else {
            return Ok(false);
        };
        metrics::histogram!("native_signaling_output_admission_us").record(
            progress
                .at
                .saturating_duration_since(pending.selected_at)
                .as_micros() as f64,
        );
        self.initial_cursor = pending.initial_cursor;
        self.initial_complete |= pending.initial_complete;
        if self.initial_complete {
            self.initial_deadline = None;
        }
        let mut initial_progress = false;
        for SelectedRow {
            key,
            version,
            next_selector_offset,
        } in pending.selected
        {
            if let Some(next_offset) = next_selector_offset {
                if let Some(row) = self.rows.get_mut(&key)
                    && row.version == version
                {
                    initial_progress |=
                        !row.represented && self.initial_end.is_some_and(|end| row.ordinal <= end);
                    row.selector_offset = next_offset;
                    self.requeue(&key);
                }
                continue;
            }
            if let Some(row) = self.rows.get_mut(&key) {
                initial_progress |=
                    !row.represented && self.initial_end.is_some_and(|end| row.ordinal <= end);
                row.represented = true;
                if row.version == version {
                    row.dirty = false;
                    if let Some(ticket) = row.ticket.take() {
                        self.dirty.remove(&ticket);
                    }
                }
            }
            self.collect(&key)?;
        }
        if initial_progress && !self.initial_complete {
            self.initial_deadline = Some(progress_deadline(progress.at));
        }
        Ok(true)
    }

    fn collect(&mut self, key: &Key) -> Result<(), OutputError> {
        let remove = self.rows.get(key).is_some_and(|row| {
            !row.dirty
                && row.discovered_tracks == 0
                && matches!(
                    row.value.value,
                    Some(wire::confirmed_state::Value::Absent(_))
                )
                && row.owned.as_ref().is_none_or(|owned| {
                    owned.retired
                        && !owned.cutoff_pending
                        && owned.active.is_none()
                        && owned.execution_bytes == 0
                })
        });
        if remove && let Key::Owned(reference) = key {
            self.sync_resource_cutoff(*reference)?;
        }
        if remove && let Some(row) = self.rows.remove(key) {
            self.order.remove(&row.ordinal);
            if let Some(ticket) = row.ticket {
                self.dirty.remove(&ticket);
            }
            let owned_bytes = row.owned.as_ref().map_or(0, |owned| {
                owned
                    .declaration
                    .encoded_len()
                    .saturating_add(owned.target.encoded_len())
                    .saturating_add(owned.execution_bytes)
                    .saturating_add(
                        owned
                            .receiver_source
                            .as_ref()
                            .map_or(0, |source| source.bytes()),
                    )
            });
            let bytes = key_cost(key)
                .saturating_add(confirmed_bytes(&row.value))
                .saturating_add(owned_bytes);
            self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DesiredInput {
    Batch,
    Datagram,
}

fn progress_deadline(at: pulsebeam_runtime::time::Instant) -> pulsebeam_runtime::time::Instant {
    at.checked_add(std::time::Duration::from_secs(30))
        .unwrap_or(at)
}

fn key_cost(key: &Key) -> usize {
    let text = match key {
        Key::Participant((room, participant)) => room.len().saturating_add(participant.len()),
        Key::Publication(id) => id.len(),
        _ => 0,
    };
    // Track observations fund the indexed native source runtime and its bounded work queue.
    let source = if matches!(key, Key::Publication(_)) {
        4096
    } else {
        0
    };
    std::mem::size_of::<Row>()
        .saturating_add(
            std::mem::size_of::<Key>()
                .saturating_add(text)
                .saturating_mul(4),
        )
        .saturating_add(source)
}

fn live_fits(spec: &wire::ResourceSpec) -> bool {
    // Sizing only: never published or used as transport/source facts. Reserve both failure fields.
    let identity = "x".repeat(128);
    let diagnostic = "x".repeat(256);
    let participant = wire::Participant {
        participant_id: "x".repeat(36),
        room_id: "x".repeat(36),
    };
    let format = wire::CodecFormat::from(wire::codec_format::Codec::Opus(wire::OpusParameters {
        stereo: Some(true),
        source_stereo: Some(true),
        in_band_fec: Some(true),
        dtx: Some(true),
        constant_bitrate: Some(true),
        max_average_bitrate_bps: Some(510000),
        max_playback_rate_hz: Some(48000),
        max_capture_rate_hz: Some(48000),
        min_packet_time_ms: Some(120),
    }));
    let track = wire::Track {
        publication_id: identity,
        participant_id: participant.participant_id.clone(),
        room_id: participant.room_id.clone(),
        track_id: diagnostic.clone(),
        kind: Some(wire::track::Kind::Audio(wire::AudioTrack {
            format: Some(format),
        })),
    };
    let failure = wire::Failure {
        code: wire::FailureCode::InternalFailure as i32,
        diagnostic,
    };
    let record = wire::ServerStateRecord {
        key: Some(Key::Owned(u64::MAX).wire()),
        confirmed: Some(wire::ConfirmedState {
            evaluated_revision: u64::MAX,
            rejection: Some(failure.clone()),
            value: Some(wire::confirmed_state::Value::Owned(Box::new(
                wire::LiveResource {
                    data_v1_source: None,
                    spec: Some(spec.clone()),
                    participant: Some(participant),
                    track: Some(track),
                    execution: wire::ExecutionStatus::Failed as i32,
                    execution_failure: Some(failure),
                    activity: Some(wire::MediaActivity::Active as i32),
                },
            ))),
        }),
    };
    wire::ServerStateBatch {
        records: vec![record],
        initial_complete: true,
        ..Default::default()
    }
    .encoded_len()
        <= codec::MAX_FRAME_SIZE
}

pub(super) fn execution_fits(live: &wire::LiveResource) -> bool {
    let failure = wire::Failure {
        code: wire::FailureCode::InternalFailure as i32,
        diagnostic: "e".repeat(256),
    };
    let mut live = live.clone();
    live.execution = wire::ExecutionStatus::Failed as i32;
    live.execution_failure = Some(failure.clone());
    wire::ServerStateBatch {
        initial_complete: true,
        records: vec![wire::ServerStateRecord {
            key: Some(Key::Owned(u64::MAX).wire()),
            confirmed: Some(wire::ConfirmedState {
                evaluated_revision: u64::MAX,
                rejection: Some(failure),
                value: Some(wire::confirmed_state::Value::Owned(Box::new(live))),
            }),
        }],
        ..Default::default()
    }
    .encoded_len()
        <= codec::MAX_FRAME_SIZE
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
    use crate::track::{DataLane, Track};
    let kind = match track {
        Track::Audio(audio) => wire::track::Kind::Audio(wire::AudioTrack {
            format: Some(audio.format.clone()?),
        }),
        Track::Video(video) => wire::track::Kind::Video(wire::VideoTrack {
            format: Some(video.format.clone()?),
            av1_whole_source: video.av1_whole_source,
            guarantees_video_dd: video.guarantees_video_dd,
        }),
        Track::Data(data) => wire::track::Kind::Data(wire::DataTrack {
            capture_clock: data.capture_clock.clone(),
            record_dd: data.record_dd,
            byte_record: data.byte_record,
            delivery: match data.lane {
                DataLane::Latest => wire::DataDelivery::Latest,
                DataLane::Lossy => wire::DataDelivery::Lossy,
                DataLane::Ordered => wire::DataDelivery::Ordered,
            } as i32,
        }),
    };
    Some(wire::Track {
        publication_id: track.id().as_str(),
        participant_id: track.meta().origin.as_str().to_owned(),
        room_id: track.meta().room.room.as_str().to_owned(),
        track_id: track.meta().track_id?.to_string(),
        kind: Some(kind),
    })
}

fn receiver_failure_bytes(error: &wire::Failure) -> usize {
    std::mem::size_of::<wire::Failure>().saturating_add(error.encoded_len())
}

pub(crate) fn failure(code: wire::FailureCode) -> wire::Failure {
    wire::Failure {
        code: code as i32,
        diagnostic: String::new(),
    }
}

fn confirmed_bytes(value: &wire::ConfirmedState) -> usize {
    if matches!(
        value.value,
        Some(
            wire::confirmed_state::Value::LogicalSubscription(_)
                | wire::confirmed_state::Value::SubscriptionSelector(_)
        )
    ) {
        // Pay for a full confirmation on admission, not when a source appears.
        codec::MAX_FRAME_SIZE
    } else {
        value.encoded_len()
    }
}

fn observed_spec(value: &wire::confirmed_state::Value) -> Option<&wire::ResourceSpec> {
    match value {
        wire::confirmed_state::Value::LogicalSubscription(subscription) => {
            subscription.spec.as_ref()
        }
        _ => None,
    }
}

fn observed_address(spec: &wire::ResourceSpec) -> Option<&wire::LogicalSourceAddress> {
    use wire::resource_spec::Declaration;
    match spec.declaration.as_ref()? {
        Declaration::LogicalSubscription(subscription) => subscription.source.as_ref(),
        _ => None,
    }
}

fn selector_spec(spec: &wire::ResourceSpec) -> Option<&wire::SubscriptionSelectorSpec> {
    match spec.declaration.as_ref()? {
        wire::resource_spec::Declaration::SubscriptionSelector(selector) => Some(selector),
        _ => None,
    }
}

fn is_observed_intent(spec: &wire::ResourceSpec) -> bool {
    observed_address(spec).is_some() || selector_spec(spec).is_some()
}

fn enabled(spec: &wire::ResourceSpec) -> bool {
    spec.settings.as_ref().and_then(|settings| settings.enabled) == Some(true)
}

fn set_logical_source(
    subscription: &mut wire::LogicalSubscriptionState,
    source: Option<wire::Track>,
    data_v1: Option<wire::DataV1ReceiverOffer>,
) -> Result<(), OutputError> {
    if subscription
        .source
        .as_ref()
        .map(|track| &track.publication_id)
        != source.as_ref().map(|track| &track.publication_id)
        || subscription.data_v1 != data_v1
    {
        subscription.source_revision = subscription
            .source_revision
            .checked_add(1)
            .ok_or(OutputError::Capacity)?;
        subscription.execution = None;
    }
    subscription.source = source;
    subscription.data_v1 = data_v1;
    Ok(())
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
