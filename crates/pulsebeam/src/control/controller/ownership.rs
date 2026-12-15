use std::{cmp::Ordering, collections::BTreeSet, fmt, time::Duration};

use pulsebeam_core::auth::VerifiedAuthorization;
use pulsebeam_runtime::time::Instant;
use sha3::{Digest, Sha3_256};

mod admission_credit;
mod bookkeeping;
pub(super) mod install;
pub(crate) mod observations;
mod physical_index;
pub(super) mod receipt;
mod result;
#[cfg(feature = "sim")]
pub(crate) mod sim;
pub(crate) mod ticket_ledger;
use ticket_ledger::retirement;
pub(crate) mod wire;

use crate::control::api::creation::Image;
use crate::{
    SocketBinding,
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectId, RoomId},
};
pub(crate) use admission_credit::MAX_RESULT_BYTES;
use result::CachedResult;
pub(in crate::control) use result::MAX_IMAGE_BYTES;
pub(crate) use result::ResultBytes;

use bookkeeping::{Bookkeeping, WorkData};
use physical_index::{Edit, Phase};
const FRESH_LIFETIME: Duration = Duration::from_secs(60);
const RESULT_LIFETIME: Duration = Duration::from_secs(60);
const IDLE_LIFETIME: Duration = Duration::from_secs(300);

/// Ordering of current joined claims for the same authenticated endpoint.
/// Physical connection IDs only break ties within the same lineage position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ClaimRank {
    root: ConnectionId,
    position: u64,
    connection: ConnectionId,
}

impl ClaimRank {
    pub(super) fn from_persisted(
        lineage: ConnectionId,
        position: u64,
        connection: ConnectionId,
    ) -> Option<Self> {
        (position != 0 || lineage == connection).then_some(Self {
            root: lineage,
            position,
            connection,
        })
    }

    pub(super) fn position(self) -> u64 {
        self.position
    }

    pub(in crate::control) fn root(connection: ConnectionId) -> Self {
        Self {
            root: connection,
            position: 0,
            connection,
        }
    }

    pub(in crate::control) fn connection(self) -> ConnectionId {
        self.connection
    }

    pub(super) fn lineage(self) -> ConnectionId {
        self.root
    }

    pub(in crate::control) fn successor(self, connection: ConnectionId) -> Option<Self> {
        (connection != self.connection).then_some(())?;
        Some(Self {
            root: self.root,
            position: self.position.checked_add(1)?,
            connection,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PrincipalKey {
    project: ProjectId,
    participant: ParticipantId,
    room: Option<RoomId>,
    roomless_attempt: Option<AttemptId>,
}

impl PrincipalKey {
    pub(crate) fn from_verified(authorization: &VerifiedAuthorization) -> Self {
        Self {
            project: authorization.project_id,
            participant: authorization.participant_id,
            room: authorization.room_id,
            roomless_attempt: None,
        }
    }

    pub(super) fn scoped(mut self, key: AttemptId) -> Self {
        // Roomless requests share neither presence nor replacement rights.
        if self.room.is_none() {
            self.roomless_attempt = Some(key);
        }
        self
    }
}

impl Ord for PrincipalKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.project
            .cmp(&other.project)
            .then_with(|| self.participant.as_str().cmp(other.participant.as_str()))
            .then_with(|| self.room.cmp(&other.room))
            .then_with(|| self.roomless_attempt.cmp(&other.roomless_attempt))
    }
}

impl PartialOrd for PrincipalKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Debug for PrincipalKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PrincipalKey([redacted])")
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct AttemptId(pub(super) uuid::Uuid);

impl fmt::Debug for AttemptId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AttemptId([redacted])")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestBinding([u8; 32]);

impl RequestBinding {
    fn check(self, retained: Self) -> Result<(), Error> {
        if self == retained {
            Ok(())
        } else {
            Err(Error::ChangedAttempt)
        }
    }

    pub(crate) fn for_native(body: &[u8], credential: &str) -> Result<Self, Error> {
        let mut digest = Sha3_256::new();
        digest.update(b"pulsebeam.admission.native-request.v1");
        for part in [body, credential.as_bytes()] {
            let length = u64::try_from(part.len()).map_err(|_| Error::Capacity)?;
            digest.update(length.to_be_bytes());
            digest.update(part);
        }
        Ok(Self(digest.finalize().into()))
    }
}

impl fmt::Debug for RequestBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RequestBinding([redacted])")
    }
}

pub(crate) type Ticket = retirement::Ticket<PrincipalKey, AttemptId>;
pub(super) type RetirementCompletion = retirement::Completion<PrincipalKey, AttemptId, Incarnation>;

impl Ticket {
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.principal.participant.as_str().len())
    }
}

#[derive(Debug)]
pub(super) struct PreparedStart {
    ticket: Ticket,
    binding: RequestBinding,
    base: u64,
    reservation: result::ResultReservation,
    deadline: Option<Instant>,
}

#[derive(Debug)]
pub(super) enum Admission {
    Start(PreparedStart),
    Pending,
    Replay(Ticket),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidReceipt,
    Replaced,
    ChangedAttempt,
    Capacity,
    ReplayUnavailable,
    QuiescencePending,
    ResultTooLarge,
    InvalidTransition,
}

pub(crate) struct Limits {
    records: usize,
    fresh: usize,
    in_flight: usize,
    result_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            records: 4096,
            fresh: 1024,
            in_flight: 64,
            result_bytes: 64 * MAX_RESULT_BYTES,
        }
    }
}

struct Fresh {
    key: AttemptId,
    binding: RequestBinding,
    base: u64,
    deadline: Instant,
}

struct Selection {
    key: AttemptId,
    binding: RequestBinding,
    retryable_materialization: bool,
    idle: Option<Instant>,
}

struct Accepted {
    key: AttemptId,
    binding: RequestBinding,
    result: Option<CachedResult>,
    withdrawn: bool,
}

impl Accepted {
    fn matches(&self, ticket: &Ticket) -> bool {
        self.key == ticket.key
    }
}

#[derive(Default)]
struct RecordData {
    generation: u64,
    selection: Option<Selection>,
    accepted: Option<Accepted>,
    deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Incarnation {
    pub participant: ParticipantId,
    pub connection: ConnectionId,
    pub transport: SocketBinding,
}

type Work = ticket_ledger::Work<WorkData>;
type Ledger = ticket_ledger::Ledger<PrincipalKey, AttemptId, Fresh, RecordData, WorkData>;

pub(crate) struct Authority {
    limits: Limits,
    book: Bookkeeping,
    deadlines: BTreeSet<(Instant, PrincipalKey)>,
}

impl Default for Authority {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl Authority {
    fn new(limits: Limits) -> Self {
        Self {
            book: Bookkeeping::new(limits.result_bytes),
            limits,
            deadlines: BTreeSet::new(),
        }
    }

    fn ledger(&self) -> &Ledger {
        self.book.ledger()
    }

    pub(super) fn decide(
        &mut self,
        principal: &PrincipalKey,
        key: AttemptId,
        binding: RequestBinding,
        now: Instant,
    ) -> Result<Admission, Error> {
        let ticket = Ticket {
            principal: principal.clone(),
            key,
        };
        self.expire_principal(principal, now);
        let record = self.ledger().record(principal);
        let base = record.map_or(0, |record| record.data.generation);
        let deadline = if let Some(accepted) = self.accepted(&ticket) {
            binding.check(accepted.binding)?;
            if !self.is_current(&ticket) {
                return Err(Error::Replaced);
            }
            return accepted
                .result
                .as_ref()
                .map(|_| Admission::Replay(ticket))
                .ok_or(Error::ReplayUnavailable);
        } else if let Some(selected) = record
            .and_then(|record| record.data.selection.as_ref())
            .filter(|selected| selected.key == key)
        {
            binding.check(selected.binding)?;
            if !selected.retryable_materialization {
                return if self.work(&ticket).is_some_and(Work::pending) {
                    Ok(Admission::Pending)
                } else {
                    Err(Error::ReplayUnavailable)
                };
            }
            if self.work(&ticket).is_some() {
                return Err(Error::QuiescencePending);
            }
            selected.idle
        } else if let Some(fresh) = record.and_then(|record| {
            record
                .fresh_slots()
                .iter()
                .flatten()
                .find(|entry| entry.key == key)
        }) {
            binding.check(fresh.binding)?;
            if fresh.base != base {
                return Err(Error::Replaced);
            }
            Some(fresh.deadline)
        } else {
            if self.work(&ticket).is_some() {
                return Err(Error::Replaced);
            }
            if self.ledger().fresh() >= self.limits.fresh
                || record.is_none() && self.ledger().records().len() >= self.limits.records
            {
                return Err(Error::Capacity);
            }
            let deadline = now.checked_add(FRESH_LIFETIME).ok_or(Error::Capacity)?;
            if !self.book.remember(
                principal.clone(),
                Fresh {
                    key,
                    binding,
                    base,
                    deadline,
                },
            ) {
                return Err(Error::Capacity);
            }
            self.reschedule(principal);
            Some(deadline)
        };
        Ok(Admission::Start(PreparedStart {
            reservation: self.book.reserve_result(&self.limits)?,
            ticket,
            binding,
            base,
            deadline,
        }))
    }

    fn work(&self, ticket: &Ticket) -> Option<&Work> {
        self.book.work(ticket)
    }

    pub(super) fn start(&mut self, prepared: PreparedStart, now: Instant) -> Result<Ticket, Error> {
        let PreparedStart {
            reservation,
            ticket,
            binding,
            base,
            deadline,
        } = prepared;
        if deadline.is_some_and(|deadline| deadline <= now)
            || self
                .ledger()
                .record(&ticket.principal)
                .is_none_or(|record| record.data.generation != base)
        {
            return Err(Error::Replaced);
        }
        let generation = base.checked_add(1).ok_or(Error::Capacity)?;
        self.book.start(&ticket, &self.limits, reservation)?;
        self.book.select(
            &ticket.principal,
            generation,
            Selection {
                key: ticket.key,
                binding,
                retryable_materialization: false,
                idle: None,
            },
        );
        self.reschedule(&ticket.principal);
        Ok(ticket)
    }

    pub(crate) fn retry_failed_materialization(&mut self, ticket: &Ticket) {
        if !self.work(ticket).is_some_and(Work::pending) {
            return;
        }
        if let Some(selection) = self.book.selection_mut(&ticket.principal)
            && selection.key == ticket.key
        {
            selection.retryable_materialization = true;
        }
    }

    fn install_cut(
        &self,
        ticket: &Ticket,
        incarnation: Incarnation,
    ) -> install::InstallCut<AttemptId, Incarnation> {
        let record = self.ledger().record(&ticket.principal);
        let selected = record
            .and_then(|record| record.data.selection.as_ref())
            .map(|selection| selection.key);
        retirement::install_cut(record, self.book.ticket(&incarnation), ticket, selected)
    }

    pub(super) fn select_install<E>(
        &self,
        ticket: &Ticket,
        receipt: install::Applied<Incarnation>,
        superseded: E,
    ) -> Result<Option<install::Applied<Incarnation>>, E> {
        self.install_cut(ticket, receipt.target())
            .for_attempt(ticket.key, receipt, superseded)
    }

    fn can_commit_install(&self, ticket: &Ticket, incarnation: Incarnation) -> bool {
        self.install_cut(ticket, incarnation)
            .ready(ticket.key, incarnation)
    }

    pub(super) fn commit_install(
        &mut self,
        ticket: &Ticket,
        incarnation: Incarnation,
        bytes: Image,
        now: Instant,
    ) -> Result<(), Error> {
        if !self.can_commit_install(ticket, incarnation) {
            return Err(Error::InvalidTransition);
        }
        self.commit_result(ticket, bytes, now)
    }

    #[cfg(test)]
    pub(crate) fn commit(
        &mut self,
        ticket: &Ticket,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<(), Error> {
        self.commit_result(ticket, Image::fixture(bytes), now)
    }

    fn commit_result(&mut self, ticket: &Ticket, bytes: Image, now: Instant) -> Result<(), Error> {
        self.expire_principal(&ticket.principal, now);
        let binding = self.selection(ticket)?.binding;
        self.book.commit(ticket, binding, bytes, now)?;
        self.reschedule(&ticket.principal);
        Ok(())
    }

    pub(crate) fn result(&mut self, ticket: &Ticket, now: Instant) -> Result<ResultBytes, Error> {
        self.expire_principal(&ticket.principal, now);
        let Some(accepted) = self.accepted(ticket) else {
            self.selection(ticket)?;
            return Err(Error::ReplayUnavailable);
        };
        if !self.is_current(ticket) {
            return Err(Error::Replaced);
        }
        accepted
            .result
            .as_ref()
            .map(|result| result.bytes.clone())
            .ok_or(Error::ReplayUnavailable)
    }

    pub(crate) fn is_current(&self, ticket: &Ticket) -> bool {
        self.accepted(ticket)
            .is_some_and(|accepted| !accepted.withdrawn)
            && self.work(ticket).is_some_and(|work| {
                !work.pending()
                    && work
                        .data
                        .physical()
                        .is_none_or(|physical| matches!(physical.phase, Phase::Live))
            })
    }

    fn accepted(&self, ticket: &Ticket) -> Option<&Accepted> {
        self.ledger()
            .record(&ticket.principal)?
            .data
            .accepted
            .as_ref()
            .filter(|accepted| accepted.matches(ticket))
    }

    pub(crate) fn bind(
        &mut self,
        ticket: &Ticket,
        authorization: &VerifiedAuthorization,
        incarnation: Incarnation,
    ) -> Result<(), Error> {
        self.selection(ticket)?;
        let principal = PrincipalKey::from_verified(authorization).scoped(ticket.key);
        if ticket.principal != principal || incarnation.participant != authorization.participant_id
        {
            return Err(Error::InvalidTransition);
        }
        self.book.bind(ticket, incarnation)
    }

    pub(super) fn accepted_incarnation(&self, incarnation: Incarnation) -> bool {
        self.book
            .ticket(&incarnation)
            .is_some_and(|ticket| self.is_current(ticket))
    }

    pub(super) fn live_predecessor(&self, ticket: &Ticket) -> Option<Incarnation> {
        let accepted = self
            .ledger()
            .record(&ticket.principal)?
            .data
            .accepted
            .as_ref()?;
        let prior = Ticket {
            principal: ticket.principal.clone(),
            key: accepted.key,
        };
        if prior == *ticket || !self.is_current(&prior) {
            return None;
        }
        Some(self.work(&prior)?.data.physical()?.incarnation)
    }

    pub(super) fn withdraw_incarnation(
        &mut self,
        incarnation: Incarnation,
        claim: Option<(EndpointKey, ClaimRank)>,
    ) {
        self.book.withdraw(incarnation, claim);
    }

    pub(super) fn retiring_claims(&self) -> impl Iterator<Item = (EndpointKey, ClaimRank)> + '_ {
        self.book.retiring_claims()
    }

    pub(super) fn selected(&self, ticket: &Ticket) -> bool {
        self.selection(ticket).is_ok()
    }

    pub(super) fn predecessors_retired(&self, ticket: &Ticket) -> bool {
        self.ledger()
            .record(&ticket.principal)
            .is_some_and(|record| record.pins() == 1)
    }

    pub(crate) fn predecessors(&self, ticket: &Ticket) -> Vec<Incarnation> {
        self.ledger()
            .record(&ticket.principal)
            .into_iter()
            .flat_map(ticket_ledger::Record::works)
            .filter(|(older, _)| **older != ticket.key)
            .filter_map(|(_, work)| Some(work.data.physical()?.incarnation))
            .collect()
    }

    pub(crate) fn retry_retirement(&mut self, incarnation: Incarnation) {
        self.edit_incarnation(incarnation, Edit::Retry);
    }

    pub(crate) fn has_incarnation(&self, incarnation: Incarnation) -> bool {
        self.book.ticket(&incarnation).is_some()
    }

    pub(super) fn submit_bound(
        &mut self,
        ticket: &Ticket,
        incarnation: Incarnation,
    ) -> Result<(), Error> {
        if self.book.ticket(&incarnation) != Some(ticket) {
            return Err(Error::InvalidTransition);
        }
        self.selection(ticket)?;
        let pins = self
            .ledger()
            .record(&ticket.principal)
            .ok_or(Error::Replaced)?
            .pins();
        let permitted = if self.live_predecessor(ticket).is_some() {
            2
        } else {
            1
        };
        if pins != permitted {
            return Err(Error::QuiescencePending);
        }
        if !self.work(ticket).is_some_and(Work::pending)
            || !self.book.edit_physical(ticket, Edit::Submit)
        {
            return Err(Error::InvalidTransition);
        }
        Ok(())
    }

    pub(super) fn cancel_bound(&mut self, ticket: &Ticket, incarnation: Incarnation, now: Instant) {
        if self.book.ticket(&incarnation) == Some(ticket)
            && self
                .book
                .edit_physical(ticket, Edit::CancelUnsubmitted(incarnation))
        {
            self.after_removal(&ticket.principal, now);
        }
    }

    #[cfg(test)]
    pub(super) fn submit(&mut self, incarnation: Incarnation) -> Result<(), Error> {
        let ticket = self.book.ticket(&incarnation).unwrap().clone();
        self.submit_bound(&ticket, incarnation)
    }

    #[cfg(test)]
    fn cancel_unsubmitted(&mut self, incarnation: Incarnation, now: Instant) {
        let ticket = self.book.ticket(&incarnation).unwrap().clone();
        self.cancel_bound(&ticket, incarnation, now);
    }

    // Call only after the last command is consumed and final cleanup is published.
    pub(crate) fn queue_retirement(&mut self, incarnation: Incarnation) {
        self.edit_incarnation(incarnation, Edit::Queue);
    }

    pub(crate) fn next_retirement(&self) -> Option<(Ticket, Incarnation)> {
        self.book.next_retirement()
    }

    pub(crate) fn start_retirement(&mut self, ticket: &Ticket) {
        if !self.book.edit_physical(ticket, Edit::Start) {
            pulsebeam_runtime::fatal!("ownership retirement was not queued");
        }
    }

    pub(super) fn apply_retirement(
        &mut self,
        completion: RetirementCompletion,
        now: Instant,
    ) -> Option<Incarnation> {
        let removed = self.book.finish_retirement(&completion)?;
        self.after_removal(&completion.ticket.principal, now);
        Some(removed)
    }

    #[cfg(test)]
    pub(crate) fn finish_retirement(
        &mut self,
        ticket: &Ticket,
        incarnation: Incarnation,
        success: bool,
        now: Instant,
    ) -> bool {
        self.apply_retirement(
            RetirementCompletion::new(ticket.clone(), incarnation, 1, success),
            now,
        )
        .is_some()
    }

    // Synchronous rollback before bind. Bound work is addressed by incarnation,
    // and submitted work requires a positive, exact applied receipt.
    pub(crate) fn retire(&mut self, ticket: &Ticket, now: Instant) {
        if self.book.edit_physical(ticket, Edit::CancelUnbound) {
            self.after_removal(&ticket.principal, now);
        }
    }

    fn edit_incarnation(&mut self, incarnation: Incarnation, edit: Edit<Incarnation>) {
        if let Some(ticket) = self.book.ticket(&incarnation).cloned() {
            self.book.edit_physical(&ticket, edit);
        }
    }

    fn after_removal(&mut self, principal: &PrincipalKey, now: Instant) {
        self.expire_principal(principal, now);
        if self
            .ledger()
            .record(principal)
            .is_some_and(|record| record.pins() == 0)
            && let Some(selection) = self.book.selection_mut(principal)
        {
            selection.idle = Some(now.checked_add(IDLE_LIFETIME).unwrap_or(now));
            self.reschedule(principal);
        }
    }

    // The index only chooses which principal to visit. Each visit preserves
    // accounting independently, including when the budget leaves entries due.
    pub(crate) fn expire(&mut self, now: Instant, budget: usize) -> usize {
        for spent in 0..budget {
            let Some((deadline, principal)) = self.deadlines.first() else {
                return spent;
            };
            if *deadline > now {
                return spent;
            }
            let principal = principal.clone();
            self.expire_principal(&principal, now);
        }
        budget
    }

    fn selection(&self, ticket: &Ticket) -> Result<&Selection, Error> {
        let selection = self
            .ledger()
            .record(&ticket.principal)
            .and_then(|record| record.data.selection.as_ref())
            .ok_or(Error::Replaced)?;
        if selection.key != ticket.key {
            return Err(Error::Replaced);
        }
        Ok(selection)
    }

    fn expire_principal(&mut self, principal: &PrincipalKey, now: Instant) {
        let Some(record) = self.ledger().record(principal) else {
            return;
        };
        let deadline = record.data.deadline;
        let no_work = record.pins() == 0;
        let keep = std::array::from_fn(|index| {
            record
                .fresh_slots()
                .get(index)
                .and_then(Option::as_ref)
                .is_none_or(|fresh| fresh.deadline > now)
        });
        let no_fresh = record
            .fresh_slots()
            .iter()
            .zip(keep)
            .all(|(slot, keep)| slot.is_none() || !keep);
        if keep.contains(&false) {
            self.book.expire_fresh(principal, keep);
        }
        self.book.expire_cache(principal, now);
        if no_work && self.book.expire_selection(principal, now) && no_fresh {
            self.book.remove_empty(principal);
            if let Some(deadline) = deadline {
                self.deadlines.remove(&(deadline, principal.clone()));
            }
        } else {
            self.reschedule(principal);
        }
    }

    fn reschedule(&mut self, principal: &PrincipalKey) {
        let Some(record) = self.ledger().record(principal) else {
            return;
        };
        let next =
            record
                .fresh_slots()
                .iter()
                .flatten()
                .map(|fresh| fresh.deadline)
                .chain(
                    record
                        .data
                        .selection
                        .iter()
                        .filter_map(|selection| selection.idle),
                )
                .chain(
                    record.data.accepted.iter().filter_map(|accepted| {
                        accepted.result.as_ref().map(|result| result.deadline)
                    }),
                )
                .min();
        if record.data.deadline == next {
            return;
        }
        if let Some(deadline) = record.data.deadline {
            self.deadlines.remove(&(deadline, principal.clone()));
        }
        if let Some(deadline) = next {
            self.deadlines.insert((deadline, principal.clone()));
        }
        self.book.set_deadline(principal, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtc_binding(value: u8) -> RequestBinding {
        RequestBinding([value; 32])
    }

    fn principal(name: &str) -> PrincipalKey {
        PrincipalKey {
            project: ProjectId::new(),
            participant: ParticipantId::new(name).unwrap(),
            room: Some(RoomId::new("main").unwrap()),
            roomless_attempt: None,
        }
    }

    fn id(value: u128) -> AttemptId {
        AttemptId(uuid::Uuid::from_u128(value))
    }

    fn prepare(
        authority: &mut Authority,
        principal: &PrincipalKey,
        key: AttemptId,
        now: Instant,
    ) -> PreparedStart {
        let Admission::Start(prepared) = authority
            .decide(principal, key, rtc_binding(1), now)
            .unwrap()
        else {
            panic!("expected eligible attempt");
        };
        prepared
    }

    fn start(
        authority: &mut Authority,
        principal: &PrincipalKey,
        key: AttemptId,
        now: Instant,
    ) -> Ticket {
        let prepared = prepare(authority, principal, key, now);
        authority.start(prepared, now).unwrap()
    }

    #[test]
    fn superseded_keys_keep_their_original_binding_until_expiry() {
        let now = Instant::now();
        let principal = principal("alice");
        let mut authority = Authority::default();
        let rival = prepare(&mut authority, &principal, id(3), now);
        let first = start(&mut authority, &principal, id(1), now);
        assert_eq!(authority.start(rival, now), Err(Error::Replaced));
        start(&mut authority, &principal, id(2), now);
        authority.retire(&first, now);
        assert!(matches!(
            authority.decide(&principal, id(1), rtc_binding(2), now),
            Err(Error::ChangedAttempt)
        ));
        for key in [id(1), id(3)] {
            assert!(matches!(
                authority.decide(&principal, key, rtc_binding(1), now),
                Err(Error::Replaced)
            ));
        }
        let stale = prepare(&mut authority, &principal, id(4), now);
        let expired = now + FRESH_LIFETIME;
        assert_eq!(authority.start(stale, expired), Err(Error::Replaced));
        assert!(matches!(
            authority.decide(&principal, id(1), rtc_binding(2), expired),
            Ok(Admission::Start(_))
        ));
        check(&authority);
    }

    #[test]
    fn equal_keys_do_not_cross_rooms_and_roomless_keys_are_independent() {
        let mut authority = Authority::default();
        let stage = principal("alice");
        let workshop = PrincipalKey {
            room: Some(RoomId::new("workshop").unwrap()),
            ..stage.clone()
        };
        let roomless = PrincipalKey {
            room: None,
            ..stage.clone()
        };
        let now = Instant::now();
        let first = start(&mut authority, &stage, id(1), now);
        assert_eq!(
            authority.bind(&first, &authorization(&workshop), incarnation(&workshop, 1)),
            Err(Error::InvalidTransition)
        );
        for (scope, key) in [
            (workshop, id(1)),
            (roomless.clone(), id(1)),
            (roomless, id(2)),
        ] {
            let scoped = scope.scoped(key);
            let ticket = start(&mut authority, &scoped, key, now);
            assert!(authority.selected(&ticket));
        }
        assert!(authority.selected(&first));
        assert_eq!(authority.ledger().records().len(), 4);
        check(&authority);
    }

    #[test]
    fn claim_order_keeps_the_root_rank_and_breaks_sibling_ties_by_connection() {
        let connection_id = |sequence| {
            ConnectionId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, sequence])
        };

        let root = ClaimRank::root(connection_id(2));
        let successor = root.successor(connection_id(4)).unwrap();
        let sibling = root.successor(connection_id(5)).unwrap();
        let later = successor.successor(connection_id(3)).unwrap();
        assert!(root < successor && successor < sibling && sibling < later);
        assert!(later < ClaimRank::root(connection_id(3)));
        assert!(ClaimRank::root(connection_id(1)) < root);
        assert!(root.successor(connection_id(2)).is_none());
        let exhausted = ClaimRank {
            position: u64::MAX,
            ..root
        };
        assert!(exhausted.successor(connection_id(4)).is_none());
    }

    fn check(authority: &Authority) {
        let ledger = authority.ledger();
        let records = ledger.records();
        let mut incarnations = std::collections::HashMap::new();
        let mut queued = BTreeSet::new();
        let mut deadlines = BTreeSet::new();
        let mut reserved = 0;
        let mut cached = 0;
        for (principal, record) in records {
            if let Some(deadline) = record.data.deadline {
                deadlines.insert((deadline, principal.clone()));
            }
            if let Some(accepted) = &record.data.accepted {
                assert!(
                    record
                        .work(&accepted.key)
                        .is_some_and(|work| !work.pending())
                );
                cached += accepted
                    .result
                    .as_ref()
                    .map_or(0, |result| result.bytes.charge());
            }
            for (&key, work) in record.works() {
                let ticket = Ticket {
                    principal: principal.clone(),
                    key,
                };
                assert_eq!(work.pending(), work.data.has_reservation());
                assert_eq!(
                    !work.pending(),
                    record
                        .data
                        .accepted
                        .as_ref()
                        .is_some_and(|accepted| accepted.matches(&ticket))
                );
                if work.pending() {
                    reserved += MAX_RESULT_BYTES;
                }
                if let Some(physical) = work.data.physical() {
                    assert!(
                        incarnations
                            .insert(physical.incarnation, ticket.clone())
                            .is_none()
                    );
                    if matches!(physical.phase, Phase::Queued) {
                        queued.insert(ticket);
                    }
                }
            }
        }
        assert_eq!(authority.book.indices(), (&incarnations, &queued));
        assert_eq!(authority.deadlines, deadlines);
        assert!(records.len() <= authority.limits.records);
        assert!(ledger.in_flight() <= authority.limits.in_flight);
        assert_eq!(reserved, ledger.in_flight() * MAX_RESULT_BYTES);
        assert_eq!(
            ledger.fresh(),
            records
                .values()
                .flat_map(|record| record.fresh_slots().iter().flatten())
                .count()
        );
        let (bytes, available) = authority.book.result_credit();
        assert_eq!(bytes, cached + reserved);
        assert!(bytes <= authority.limits.result_bytes);
        assert!(available <= authority.limits.result_bytes - bytes);
    }

    fn authorization(principal: &PrincipalKey) -> VerifiedAuthorization {
        VerifiedAuthorization {
            token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            grants: pulsebeam_core::auth::grants::GrantSet::default(),
            project_id: principal.project,
            participant_id: principal.participant,
            room_id: principal.room,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(10_000),
        }
    }

    fn incarnation(principal: &PrincipalKey, slot: u32) -> Incarnation {
        let connection = ConnectionId::from_bytes([
            0,
            0,
            0,
            0,
            0,
            0,
            0x70,
            0,
            0x80,
            0,
            0,
            0,
            0,
            0,
            0,
            u8::try_from(slot).unwrap(),
        ]);
        Incarnation {
            participant: principal.participant,
            connection,
            transport: SocketBinding::new(crate::SocketId::new(0), u64::from(slot)),
        }
    }

    #[test]
    fn expired_key_cannot_overwrite_pinned_physical_work() {
        let mut authority = Authority::default();
        let alice = principal("alice");
        let now = Instant::now();
        let first = start(&mut authority, &alice, id(1), now);
        let second = start(&mut authority, &alice, id(2), now);
        let third = start(&mut authority, &alice, id(3), now);
        assert_eq!(authority.ledger().in_flight(), 3);
        authority.retry_failed_materialization(&third);
        assert!(matches!(
            authority.decide(&alice, id(3), rtc_binding(1), now),
            Err(Error::QuiescencePending)
        ));
        authority.retire(&third, now);
        authority.retire(&third, now);
        let later = now + FRESH_LIFETIME;
        assert_eq!(authority.expire(later, 0), 0);
        assert_eq!(authority.ledger().fresh(), 3);
        assert_eq!(authority.expire(later, 1), 1);
        assert_eq!(authority.ledger().fresh(), 0);
        assert!(matches!(
            authority.decide(&alice, id(1), rtc_binding(1), later),
            Err(Error::Replaced)
        ));
        assert_eq!(authority.ledger().record(&alice).unwrap().pins(), 2);
        assert_eq!(authority.ledger().in_flight(), 2);
        assert!(authority.work(&first).is_some() && authority.work(&second).is_some());
        check(&authority);
    }

    #[test]
    fn conditional_claim_replay_and_quiescence_survive_lost_replacement_notice() {
        let mut authority = Authority::default();
        let principal = principal("alice");
        let now = Instant::now();
        let a = id(1);
        let old = start(&mut authority, &principal, a, now);
        assert!(matches!(
            authority.decide(&principal, a, rtc_binding(1), now),
            Ok(Admission::Pending)
        ));
        assert!(matches!(
            authority.decide(&principal, a, rtc_binding(9), now),
            Err(Error::ChangedAttempt)
        ));
        authority
            .commit(&old, b"first answer".to_vec(), now)
            .unwrap();
        assert_eq!(
            authority.result(&old, now).unwrap().as_ref(),
            b"first answer"
        );
        assert!(
            matches!(authority.decide(&principal, a, rtc_binding(1), now), Ok(Admission::Replay(replayed)) if replayed == old)
        );
        let b = id(2);
        prepare(&mut authority, &principal, b, now);
        assert!(
            authority.is_current(&old),
            "preparing a replacement cannot displace"
        );
        let new = start(&mut authority, &principal, b, now);
        assert!(authority.is_current(&old));
        assert!(
            matches!(authority.decide(&principal, a, rtc_binding(1), now), Ok(Admission::Replay(replayed)) if replayed == old)
        );
        authority.retry_failed_materialization(&new);
        authority.retire(&new, now);
        assert!(authority.is_current(&old));
        assert_eq!(
            authority.result(&old, now).unwrap().as_ref(),
            b"first answer"
        );
        let new = start(&mut authority, &principal, b, now);
        assert_eq!(
            authority.commit(&new, vec![], now),
            Err(Error::QuiescencePending)
        );
        authority.retire(&old, now);
        authority.commit(&new, b"new answer".to_vec(), now).unwrap();
        assert!(authority.is_current(&new));
        assert!(matches!(
            authority.decide(&principal, a, rtc_binding(1), now),
            Err(Error::Replaced)
        ));
        authority.retire(&old, now);
        assert!(
            authority.is_current(&new),
            "stale cleanup cannot retire the new owner"
        );
        check(&authority);
    }

    #[test]
    fn failed_materialization_retries_exact_request_only_after_retirement() {
        let mut authority = Authority::default();
        let principal = principal("alice");
        let now = Instant::now();
        let key = id(1);
        let ticket = start(&mut authority, &principal, key, now);
        let old = incarnation(&principal, 1);
        let attach = |authority: &mut Authority, incarnation| {
            authority
                .bind(&ticket, &authorization(&principal), incarnation)
                .unwrap();
            check(authority);
            authority.submit(incarnation).unwrap();
            check(authority);
        };
        attach(&mut authority, old);
        let endpoint = EndpointKey {
            room: crate::entity::ProjectRoomKey::fixture(RoomId::new("retiring").unwrap()),
            participant: old.participant,
        };
        let claim = ClaimRank::root(old.connection);
        assert!(authority.retiring_claims().next().is_none());
        authority.withdraw_incarnation(old, Some((endpoint, claim)));
        authority.retry_failed_materialization(&ticket);
        authority.queue_retirement(old);
        assert_eq!(authority.next_retirement(), Some((ticket.clone(), old)));
        check(&authority);
        authority.retire(&ticket, now);
        assert!(matches!(
            authority.decide(&principal, key, rtc_binding(1), now),
            Err(Error::QuiescencePending)
        ));
        authority.start_retirement(&ticket);
        assert!(!authority.finish_retirement(&ticket, old, false, now));
        assert!(authority.has_incarnation(old));
        assert_eq!(authority.next_retirement(), None);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        check(&authority);
        assert_eq!(
            authority.retiring_claims().collect::<Vec<_>>(),
            vec![(endpoint, claim)]
        );
        assert!(!authority.finish_retirement(&ticket, old, true, now));
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        authority.retry_retirement(old);
        assert_eq!(authority.next_retirement(), Some((ticket.clone(), old)));
        check(&authority);
        authority.start_retirement(&ticket);
        assert!(authority.finish_retirement(&ticket, old, true, now));
        assert!(!authority.has_incarnation(old));
        check_result_credit(&authority, 0, 0);
        check(&authority);
        assert!(authority.retiring_claims().next().is_none());
        assert!(matches!(
            authority.decide(&principal, key, rtc_binding(2), now),
            Err(Error::ChangedAttempt)
        ));
        assert_eq!(start(&mut authority, &principal, key, now), ticket);
        let current = incarnation(&principal, 2);
        attach(&mut authority, current);
        check(&authority);
        authority.commit(&ticket, b"answer".to_vec(), now).unwrap();
        assert!(
            matches!(authority.decide(&principal, key, rtc_binding(1), now), Ok(Admission::Replay(replayed)) if replayed == ticket)
        );
        authority.retry_failed_materialization(&ticket);
        authority.queue_retirement(current);
        authority.start_retirement(&ticket);
        let due = now + RESULT_LIFETIME;
        assert!(!authority.finish_retirement(&ticket, old, true, due));
        assert!(
            authority.has_incarnation(current),
            "old cutoff cannot retire the retried incarnation"
        );
        check_result_credit(&authority, charge(b"answer"), charge(b"answer"));
        check(&authority);
        assert!(authority.finish_retirement(&ticket, current, true, due));
        check_result_credit(&authority, 0, 0);
        assert!(matches!(
            authority.decide(&principal, key, rtc_binding(1), due),
            Err(Error::ReplayUnavailable)
        ));
        check(&authority);
    }

    #[test]
    fn failed_submit_can_cancel_unsubmitted_and_retry_without_losing_the_replacement_reservation() {
        let mut authority = Authority::default();
        let alice = principal("alice");
        let authorization = authorization(&alice);
        let now = Instant::now();
        let key = id(1);
        let old = start(&mut authority, &alice, key, now);
        let old_incarnation = incarnation(&alice, 1);
        authority
            .bind(&old, &authorization, old_incarnation)
            .unwrap();
        authority.submit(old_incarnation).unwrap();
        let next = start(&mut authority, &alice, id(2), now);
        let rejected = incarnation(&alice, 2);
        assert_eq!(
            authority.bind(&next, &authorization, old_incarnation),
            Err(Error::InvalidTransition)
        );
        authority.bind(&next, &authorization, rejected).unwrap();
        assert_eq!(authority.submit(rejected), Err(Error::QuiescencePending));
        authority.queue_retirement(rejected);
        assert_eq!(authority.next_retirement(), None);
        check_result_credit(&authority, 2 * MAX_RESULT_BYTES, 2 * MAX_RESULT_BYTES);
        check(&authority);

        authority.retry_failed_materialization(&next);
        authority.cancel_unsubmitted(rejected, now);
        assert!(!authority.has_incarnation(rejected));
        assert!(authority.has_incarnation(old_incarnation));
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        check(&authority);
        assert_eq!(start(&mut authority, &alice, id(2), now), next);
        // Retrying on the same socket must not reuse the previous binding.
        let replacement = Incarnation {
            transport: SocketBinding::new(rejected.transport.socket, rejected.transport.serial + 1),
            ..rejected
        };
        authority.bind(&next, &authorization, replacement).unwrap();
        assert_eq!(
            authority.submit_bound(&old, replacement),
            Err(Error::InvalidTransition)
        );
        assert_eq!(
            authority.submit_bound(&next, rejected),
            Err(Error::InvalidTransition)
        );
        authority.cancel_bound(&old, replacement, now);
        authority.cancel_bound(&next, rejected, now);
        assert!(authority.has_incarnation(replacement));
        assert!(!authority.can_commit_install(&next, replacement));
        authority.queue_retirement(old_incarnation);
        authority.start_retirement(&old);
        assert!(authority.finish_retirement(&old, old_incarnation, true, now));
        authority.submit_bound(&next, replacement).unwrap();
        assert_eq!(
            authority.submit_bound(&next, replacement),
            Err(Error::InvalidTransition)
        );
        assert!(authority.can_commit_install(&next, replacement));
        assert_eq!(
            authority.commit_install(&next, rejected, Image::fixture(Vec::new()), now),
            Err(Error::InvalidTransition)
        );
        assert!(authority.can_commit_install(&next, replacement));
        authority.cancel_unsubmitted(replacement, now);
        authority.queue_retirement(replacement);
        authority.start_retirement(&next);
        authority.queue_retirement(replacement);
        assert_eq!(authority.next_retirement(), None);
        assert!(!authority.finish_retirement(&next, rejected, true, now));
        assert!(!authority.finish_retirement(&old, old_incarnation, true, now));
        assert!(authority.has_incarnation(replacement));
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        check(&authority);
        assert!(authority.finish_retirement(&next, replacement, true, now));
        assert!(!authority.has_incarnation(replacement));
        check_result_credit(&authority, 0, 0);
        check(&authority);
    }

    #[test]
    fn bounded_expiry_releases_only_visited_cache_lengths_and_frames_a_failed_retirement() {
        let mut authority = Authority::default();
        let now = Instant::now();
        for (name, at, payload) in [
            ("alice", now, b"first".as_slice()),
            (
                "bob",
                now + Duration::from_secs(1),
                b"second image".as_slice(),
            ),
        ] {
            let principal = principal(name);
            let key = id(1);
            let ticket = start(&mut authority, &principal, key, at);
            authority.commit(&ticket, payload.to_vec(), at).unwrap();
            check(&authority);
        }
        let roomless = PrincipalKey {
            room: None,
            ..principal("carol")
        };
        let key = id(1);
        let principal = roomless.scoped(key);
        let pinned_at = now + Duration::from_secs(2);
        let ticket = start(&mut authority, &principal, key, pinned_at);
        let incarnation = incarnation(&principal, 3);
        authority
            .bind(&ticket, &authorization(&principal), incarnation)
            .unwrap();
        authority.submit(incarnation).unwrap();
        authority.queue_retirement(incarnation);
        authority.start_retirement(&ticket);
        assert!(!authority.finish_retirement(&ticket, incarnation, false, pinned_at));
        let due = pinned_at + FRESH_LIFETIME;
        let all = MAX_RESULT_BYTES + charge(b"first") + charge(b"second image");
        assert_eq!(authority.expire(due, 0), 0);
        check_result_credit(&authority, all, all);
        assert_eq!(authority.expire(due, 1), 1);
        let remaining = MAX_RESULT_BYTES + charge(b"second image");
        check_result_credit(&authority, remaining, remaining);
        assert!(matches!(
            authority
                .work(&ticket)
                .unwrap()
                .data
                .physical()
                .unwrap()
                .phase,
            Phase::Failed
        ));
        check(&authority);
        assert_eq!(authority.expire(due, 1), 1);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert_eq!(authority.ledger().fresh(), 1);
        assert_eq!(authority.expire(due, 1), 1);
        assert_eq!(authority.ledger().fresh(), 0);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert_eq!(authority.expire(due, 1), 0);
        check(&authority);
        authority.retry_retirement(incarnation);
        authority.start_retirement(&ticket);
        assert!(authority.finish_retirement(&ticket, incarnation, true, due));
        check_result_credit(&authority, 0, 0);
        check(&authority);
    }

    #[test]
    fn high_water_pins_late_installs_and_survives_result_expiry_and_history_loss() {
        let mut authority = Authority::default();
        let principal = principal("alice");
        let now = Instant::now();
        let key = id(1);
        let old = start(&mut authority, &principal, key, now);
        let current = start(&mut authority, &principal, id(2), now);
        assert_eq!(authority.commit(&old, vec![], now), Err(Error::Replaced));
        assert_eq!(
            authority.commit(&current, vec![], now),
            Err(Error::QuiescencePending)
        );
        authority.retire(&old, now);
        assert_eq!(
            authority.commit(&current, vec![0; MAX_IMAGE_BYTES + 1], now),
            Err(Error::ResultTooLarge)
        );
        check(&authority);
        authority.commit(&current, b"answer".to_vec(), now).unwrap();
        let later = now + RESULT_LIFETIME;
        assert_eq!(authority.expire(later, 1), 1);
        assert!(authority.is_current(&current));
        assert!(matches!(
            authority.decide(&principal, id(2), rtc_binding(1), later),
            Err(Error::ReplayUnavailable)
        ));
        authority.retire(&current, later);
        let gone = later + IDLE_LIFETIME;
        assert_eq!(authority.expire(gone, 1), 1);
        assert!(authority.ledger().records().is_empty());
        let mut restarted = Authority::default();
        for state in [&mut authority, &mut restarted] {
            assert!(!state.is_current(&current));
            assert_eq!(state.commit(&current, vec![], gone), Err(Error::Replaced));
            assert!(!state.can_commit_install(&current, incarnation(&principal, 1)));
        }
        check(&authority);
    }

    fn charge(body: &[u8]) -> usize {
        result::FIXED_BYTES + body.len()
    }

    fn check_result_credit(
        authority: &Authority,
        pending_and_cached: usize,
        pending_and_live: usize,
    ) {
        let (used, available) = authority.book.result_credit();
        assert_eq!(used, pending_and_cached);
        assert_eq!(
            available,
            authority.limits.result_bytes - pending_and_live,
            "allocation credit counts each live allocation once"
        );
    }

    #[test]
    fn oversized_result_preserves_the_reservation_for_an_exact_fill() {
        let mut authority = Authority::new(Limits {
            result_bytes: MAX_RESULT_BYTES,
            ..Limits::default()
        });
        let alice = principal("alice");
        let now = Instant::now();
        let key = id(1);
        check_result_credit(&authority, 0, 0);
        let ticket = start(&mut authority, &alice, key, now);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert_eq!(
            authority.commit(&ticket, vec![0; MAX_IMAGE_BYTES + 1], now),
            Err(Error::ResultTooLarge)
        );
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert!(authority.work(&ticket).unwrap().data.has_reservation());

        authority
            .commit(&ticket, vec![0; MAX_IMAGE_BYTES], now)
            .unwrap();
        assert!(!authority.work(&ticket).unwrap().data.has_reservation());
        assert_eq!(
            authority.result(&ticket, now).unwrap().charge(),
            MAX_RESULT_BYTES
        );
        // One byte of undercharging at this boundary is not an underflow.
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert_eq!(
            authority.commit(&ticket, vec![], now),
            Err(Error::InvalidTransition)
        );
        authority.retire(&ticket, now);
        check_result_credit(&authority, 0, 0);
        check(&authority);
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn budgets_expiry_and_principal_binding_do_not_reset_authority() {
        use futures_lite::StreamExt;

        let mut authority = Authority::new(Limits {
            records: 2,
            fresh: 2,
            in_flight: 1,
            result_bytes: MAX_RESULT_BYTES,
        });
        let alice = principal("alice");
        let bob = PrincipalKey {
            project: alice.project,
            participant: ParticipantId::new("bob").unwrap(),
            room: alice.room,
            roomless_attempt: None,
        };
        let now = Instant::now();
        let a = id(1);
        let old = start(&mut authority, &alice, a, now);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        let b = id(1);
        assert!(matches!(
            authority.decide(&bob, b, rtc_binding(1), now),
            Err(Error::Capacity)
        ));
        assert_eq!(authority.ledger().records()[&bob].data.generation, 0);
        let mut oversized_allocation = Vec::with_capacity(2 * MAX_RESULT_BYTES);
        oversized_allocation.extend_from_slice(b"answer");
        authority.commit(&old, oversized_allocation, now).unwrap();
        let mut delivery =
            axum::body::Body::from(authority.result(&old, now).unwrap().into_bytes())
                .into_data_stream();
        let frame = delivery.next().await.unwrap().unwrap();
        let last_frame = frame.clone();
        drop(delivery);
        check_result_credit(&authority, charge(b"answer"), charge(b"answer"));
        assert!(
            matches!(
                authority.decide(&bob, b, rtc_binding(1), now),
                Err(Error::Capacity)
            ),
            "cached bytes also count"
        );
        let next = id(2);
        assert!(matches!(
            authority.decide(&alice, next, rtc_binding(1), now),
            Err(Error::Capacity)
        ));
        assert!(
            authority.is_current(&old),
            "delivery pressure cannot displace the incumbent"
        );
        drop(frame);
        assert!(matches!(
            authority.decide(&alice, next, rtc_binding(1), now),
            Err(Error::Capacity)
        ));
        drop(last_frame);
        assert!(
            matches!(
                authority.decide(&alice, next, rtc_binding(1), now),
                Err(Error::Capacity)
            ),
            "an admitted replay image is not evicted to fund its contender"
        );
        let now = now + RESULT_LIFETIME;
        let new = start(&mut authority, &alice, next, now);
        assert_eq!(
            authority.commit(&new, vec![], now),
            Err(Error::QuiescencePending)
        );
        authority.retire(&old, now);
        authority
            .commit(&new, b"final answer".to_vec(), now)
            .unwrap();
        let held_result = authority.result(&new, now).unwrap();
        let mut delivery =
            axum::body::Body::from(held_result.clone().into_bytes()).into_data_stream();
        let held_frame = delivery.next().await.unwrap().unwrap();
        drop(delivery);
        check_result_credit(&authority, charge(b"final answer"), charge(b"final answer"));
        let later = now + FRESH_LIFETIME;
        assert_eq!(authority.expire(later, 0), 0);
        assert_eq!(authority.expire(later, 2), 2);
        assert!(authority.ledger().record(&bob).is_none());
        assert_eq!(authority.deadlines.len(), 0);
        assert!(authority.is_current(&new));
        assert_eq!(
            authority.result(&new, later).unwrap_err(),
            Error::ReplayUnavailable
        );
        check_result_credit(&authority, 0, charge(b"final answer"));
        drop(held_result);
        check_result_credit(&authority, 0, charge(b"final answer"));
        assert_eq!(held_frame.as_ref(), b"final answer");
        let fresh_b = id(1);
        assert!(
            matches!(
                authority.decide(&bob, fresh_b, rtc_binding(1), later),
                Err(Error::Capacity)
            ),
            "cache expiry cannot reclaim a delivered frame's allocation"
        );
        assert_eq!(authority.ledger().records()[&bob].data.generation, 0);
        drop(held_frame);
        check_result_credit(&authority, 0, 0);
        let other = start(&mut authority, &bob, fresh_b, later);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        authority.retire(&other, later);
        check_result_credit(&authority, 0, 0);
        check(&authority);
    }

    #[test]
    fn request_digests_are_framed_and_debug_does_not_disclose_secrets() {
        let mut authority = Authority::default();
        let principal = principal("private-external-name");
        let now = Instant::now();
        for room in ["main", "breakout"] {
            let room_id = crate::entity::RoomId::new(room).unwrap();
            let authorization = VerifiedAuthorization {
                token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                grants: pulsebeam_core::auth::grants::GrantSet::default(),
                project_id: principal.project,
                participant_id: principal.participant,
                room_id: Some(room_id),
                expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(10_000),
            };
            let scoped = PrincipalKey::from_verified(&authorization);
            assert_eq!(scoped == principal, room == "main");
        }
        let key = id(42);
        let diagnostic = format!("{principal:?} {key:?} {:?}", rtc_binding(42));
        assert!(!diagnostic.contains(&key.0.to_string()));
        assert!(!diagnostic.contains("private-external-name"));
        assert!(!diagnostic.contains("42"));
        let binding = RequestBinding::for_native(b"offer", "secret").unwrap();
        for (body, token) in [
            ("offer", "other"),
            ("changed", "secret"),
            ("offers", "ecret"),
        ] {
            assert_ne!(
                RequestBinding::for_native(body.as_bytes(), token),
                Ok(binding)
            );
        }
        for n in 0..ticket_ledger::FRESH_PER_PRINCIPAL {
            prepare(&mut authority, &principal, id(n as u128), now);
        }
        assert!(matches!(
            authority.decide(&principal, key, binding, now),
            Err(Error::Capacity)
        ));
        check(&authority);
        let mut full = Authority::new(Limits {
            records: 1,
            ..Limits::default()
        });
        prepare(&mut full, &principal, key, now);
        assert!(matches!(
            full.decide(&self::principal("other"), key, binding, now),
            Err(Error::Capacity)
        ));
        check(&full);
    }
}
