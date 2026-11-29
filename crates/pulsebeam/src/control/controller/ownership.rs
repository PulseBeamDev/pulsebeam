use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    fmt,
    num::NonZeroU64,
    time::Duration,
};

use pulsebeam_core::auth::{VerifiedAuthorization, VerifiedPrincipal};
use pulsebeam_runtime::{rand::RngCore, time::Instant};
use sha3::{Digest, Sha3_256};

mod admission_credit;
pub(crate) mod observations;
pub(super) mod receipt;
mod result;
#[cfg(feature = "sim")]
pub(crate) mod sim;
pub(crate) mod ticket_ledger;
pub(crate) mod wire;

#[cfg(test)]
use super::SignalingProtocol;
use crate::{
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectId, RoomId},
    route::NodeTransportAddress,
};
pub(crate) use admission_credit::MAX_RESULT_BYTES;
pub(crate) use result::ResultBytes;
use result::{CachedResult, ResultBudget, ResultReservation};

use ticket_ledger::{Change, Outcome};
const FRESH_LIFETIME: Duration = Duration::from_secs(60);
const RESULT_LIFETIME: Duration = Duration::from_secs(60);
const IDLE_LIFETIME: Duration = Duration::from_secs(300);
pub(super) const MAX_WAITERS: usize = 4;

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
    roomless_attempt: Option<Proof>,
}

impl PrincipalKey {
    pub(crate) fn from_principal(principal: &VerifiedPrincipal, room: Option<RoomId>) -> Self {
        Self {
            project: principal.project_id(),
            participant: *principal.participant_id(),
            room,
            roomless_attempt: None,
        }
    }

    pub(crate) fn from_verified(authorization: &VerifiedAuthorization) -> Self {
        Self {
            project: authorization.project_id,
            participant: authorization.participant_id,
            room: authorization.room_id,
            roomless_attempt: None,
        }
    }

    pub(super) fn roomless(mut self, proof: Proof) -> Self {
        self.roomless_attempt = Some(proof);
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
pub(crate) struct Proof([u8; 32]);

impl Proof {
    pub(crate) fn encode(self) -> String {
        base32::encode(base32::Alphabet::Crockford, &self.0)
    }

    pub(crate) fn parse(encoded: &str) -> Result<Self, Error> {
        if encoded.len() != 52 {
            return Err(Error::InvalidProof);
        }
        let bytes = base32::decode(base32::Alphabet::Crockford, encoded)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(Error::InvalidProof)?;
        let proof = Self(bytes);
        if proof.encode() != encoded {
            return Err(Error::InvalidProof);
        }
        Ok(proof)
    }
}

impl fmt::Debug for Proof {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Proof([redacted])")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestBinding([u8; 32], Carrier);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Carrier {
    Rtc,
    Quic,
}

impl RequestBinding {
    pub(crate) fn for_native(body: &[u8], credential: &str) -> Result<Self, Error> {
        Self::hash(
            Carrier::Rtc,
            b"pulsebeam.admission.native-request.v1",
            [body, credential.as_bytes()],
        )
    }

    pub(super) fn for_quic(body: &[u8]) -> Result<Self, Error> {
        Self::hash(
            Carrier::Quic,
            b"pulsebeam.admission.quic-request.v1",
            [body],
        )
    }

    #[cfg(test)]
    pub(crate) fn for_request<'a>(
        protocol: SignalingProtocol,
        room: impl Into<Option<&'a RoomId>>,
        offer: &str,
        credential: &str,
    ) -> Result<Self, Error> {
        let protocol = [match protocol {
            SignalingProtocol::State => 1,
            SignalingProtocol::Whip => 2,
            SignalingProtocol::Whep => 3,
        }];
        Self::hash(
            Carrier::Rtc,
            b"pulsebeam.admission.fixture-request.v1",
            [
                protocol.as_slice(),
                room.into().map_or(&[][..], |room| room.as_str().as_bytes()),
                offer.as_bytes(),
                credential.as_bytes(),
            ],
        )
    }

    fn hash<'a>(
        carrier: Carrier,
        domain: &[u8],
        parts: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, Error> {
        let mut digest = Sha3_256::new();
        digest.update(domain);
        for part in parts {
            let length = u64::try_from(part.len()).map_err(|_| Error::Capacity)?;
            digest.update(length.to_be_bytes());
            digest.update(part);
        }
        Ok(Self(digest.finalize().into(), carrier))
    }
}

impl fmt::Debug for RequestBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RequestBinding([redacted])")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Ticket {
    principal: PrincipalKey,
    proof: Proof,
    sequence: NonZeroU64,
}

impl Ticket {
    fn key(&self) -> AttemptId {
        (self.proof, self.sequence)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.principal.participant.as_str().len())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Start(Ticket),
    Pending(Ticket),
    Replay(Ticket),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidProof,
    UnknownProof,
    Replaced,
    StaleAttempt,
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

#[derive(Clone, Copy)]
struct Fresh {
    proof: Proof,
    carrier: Carrier,
    base: Option<Proof>,
    deadline: Instant,
}

struct Family {
    proof: Proof,
    sequence: NonZeroU64,
    binding: RequestBinding,
    retryable_materialization: bool,
    idle: Option<Instant>,
    expired: bool,
}

struct Accepted {
    proof: Proof,
    sequence: NonZeroU64,
    binding: RequestBinding,
    result: Option<CachedResult>,
    withdrawn: bool,
}

#[derive(Default)]
struct RecordData {
    generation: Option<Proof>,
    family: Option<Family>,
    accepted: Option<Accepted>,
    deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Incarnation {
    pub participant: ParticipantId,
    pub connection: ConnectionId,
    pub transport: NodeTransportAddress,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retirement {
    Live,
    Queued,
    InFlight,
    Failed,
    Applied,
}

struct Physical {
    incarnation: Incarnation,
    submitted: bool,
    retirement: Retirement,
    retiring_claim: Option<(EndpointKey, ClaimRank)>,
}

struct WorkData {
    physical: Option<Physical>,
    result_reservation: Option<ResultReservation>,
}

type AttemptId = (Proof, NonZeroU64);
type Work = ticket_ledger::Work<WorkData>;
type Ledger = ticket_ledger::Ledger<PrincipalKey, AttemptId, Fresh, RecordData, WorkData>;
type LedgerChange = Change<AttemptId, Fresh, RecordData, WorkData>;

pub(crate) struct Authority {
    limits: Limits,
    ledger: Ledger,
    deadlines: BTreeSet<(Instant, PrincipalKey)>,
    incarnations: HashMap<Incarnation, Ticket>,
    retirements: BTreeSet<Ticket>,
    result_bytes: usize,
    result_budget: ResultBudget,
}

impl Default for Authority {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl Authority {
    fn new(limits: Limits) -> Self {
        let result_budget = ResultBudget::new(limits.result_bytes);
        Self {
            limits,
            ledger: Ledger::new(),
            deadlines: BTreeSet::new(),
            incarnations: HashMap::new(),
            retirements: BTreeSet::new(),
            result_bytes: 0,
            result_budget,
        }
    }

    // The caller supplies runtime OS-seeded entropy, never request-derived randomness.
    pub(crate) fn issue(
        &mut self,
        principal: PrincipalKey,
        now: Instant,
        entropy: &mut (impl RngCore + rand::CryptoRng),
    ) -> Result<Proof, Error> {
        self.issue_for(principal, Carrier::Rtc, now, entropy)
    }

    pub(super) fn issue_for(
        &mut self,
        principal: PrincipalKey,
        carrier: Carrier,
        now: Instant,
        entropy: &mut (impl RngCore + rand::CryptoRng),
    ) -> Result<Proof, Error> {
        self.expire_principal(&principal, now);
        let record = self.ledger.record(&principal);
        if self.ledger.fresh() >= self.limits.fresh
            || record.is_some_and(|record| record.fresh_slots().iter().all(Option::is_some))
            || record.is_none() && self.ledger.records().len() >= self.limits.records
        {
            return Err(Error::Capacity);
        }
        let deadline = now.checked_add(FRESH_LIFETIME).ok_or(Error::Capacity)?;
        let proof = (0..4)
            .find_map(|_| {
                let mut bytes = [0; 32];
                entropy.fill_bytes(&mut bytes);
                let proof = Proof(bytes);
                record
                    .is_none_or(|record| {
                        record.data.generation != Some(proof)
                            && !record
                                .fresh_slots()
                                .iter()
                                .flatten()
                                .any(|fresh| fresh.proof == proof)
                            && !record
                                .works()
                                .keys()
                                .any(|(work_proof, _)| *work_proof == proof)
                    })
                    .then_some(proof)
            })
            .ok_or(Error::Capacity)?;
        let base = record.and_then(|record| record.data.generation);
        self.issue_fresh(
            principal,
            Fresh {
                proof,
                carrier,
                base,
                deadline,
            },
        )
    }

    pub(super) fn issue_roomless(
        &mut self,
        principal: PrincipalKey,
        carrier: Carrier,
        now: Instant,
        entropy: &mut (impl RngCore + rand::CryptoRng),
    ) -> Result<Proof, Error> {
        if self.ledger.fresh() >= self.limits.fresh
            || self.ledger.records().len() >= self.limits.records
        {
            return Err(Error::Capacity);
        }
        let deadline = now.checked_add(FRESH_LIFETIME).ok_or(Error::Capacity)?;
        for _ in 0..4 {
            let mut bytes = [0; 32];
            entropy.fill_bytes(&mut bytes);
            let proof = Proof(bytes);
            let key = principal.clone().roomless(proof);
            if self.ledger.record(&key).is_some() {
                continue;
            }
            return self.issue_fresh(
                key,
                Fresh {
                    proof,
                    carrier,
                    base: None,
                    deadline,
                },
            );
        }
        Err(Error::Capacity)
    }

    fn issue_fresh(&mut self, principal: PrincipalKey, fresh: Fresh) -> Result<Proof, Error> {
        if !matches!(
            self.ledger.apply(
                principal.clone(),
                Change::Issue(fresh, RecordData::default())
            ),
            Outcome::Applied
        ) {
            return Err(Error::Capacity);
        }
        self.reschedule(&principal);
        Ok(fresh.proof)
    }

    fn work(&self, ticket: &Ticket) -> Option<&Work> {
        self.ledger.record(&ticket.principal)?.work(&ticket.key())
    }

    fn change_ticket(
        &mut self,
        ticket: &Ticket,
        change: impl FnOnce(AttemptId) -> LedgerChange,
    ) -> Outcome<WorkData> {
        self.ledger
            .apply(ticket.principal.clone(), change(ticket.key()))
    }

    pub(super) fn can_continue(
        &mut self,
        principal: &PrincipalKey,
        proof: Proof,
        carrier: Carrier,
        now: Instant,
    ) -> bool {
        self.expire_principal(principal, now);
        self.ledger.record(principal).is_some_and(|record| {
            record.data.generation == Some(proof)
                && record.data.family.as_ref().is_some_and(|family| {
                    family.proof == proof && family.binding.1 == carrier && !family.expired
                })
        })
    }

    pub(crate) fn preview(
        &mut self,
        principal: &PrincipalKey,
        proof: Proof,
        sequence: NonZeroU64,
        binding: RequestBinding,
        now: Instant,
    ) -> Result<Admission, Error> {
        self.expire_principal(principal, now);
        let record = self.ledger.record(principal).ok_or(Error::UnknownProof)?;
        let ticket = Ticket {
            principal: principal.clone(),
            proof,
            sequence,
        };
        if let Some(accepted) = self.accepted(&ticket) {
            if !self.is_current(&ticket) {
                return Err(Error::Replaced);
            }
            if accepted.binding != binding {
                return Err(Error::ChangedAttempt);
            }
            return accepted
                .result
                .as_ref()
                .map(|_| Admission::Replay(ticket))
                .ok_or(Error::ReplayUnavailable);
        }
        let continuation = record
            .data
            .family
            .as_ref()
            .is_some_and(|family| family.proof == proof && !family.expired);
        if continuation {
            let family = record
                .data
                .family
                .as_ref()
                .ok_or(Error::InvalidTransition)?;
            if family.binding.1 != binding.1 {
                return Err(Error::InvalidProof);
            }
            match sequence.cmp(&family.sequence) {
                Ordering::Less => return Err(Error::StaleAttempt),
                Ordering::Equal => {
                    if family.binding != binding {
                        return Err(Error::ChangedAttempt);
                    }
                    if let Some(work) = self.work(&ticket).filter(|work| work.pending()) {
                        if family.retryable_materialization {
                            return Err(Error::QuiescencePending);
                        }
                        if work.waiters() >= MAX_WAITERS {
                            return Err(Error::Capacity);
                        }
                        return Ok(Admission::Pending(ticket));
                    }
                    if !family.retryable_materialization {
                        return Err(Error::ReplayUnavailable);
                    }
                    // Only an uncommitted materialization failure can repeat this request.
                    // Physical retirement must clear pending before allocation is retried.
                }
                Ordering::Greater => {}
            }
        } else if !record.fresh_slots().iter().flatten().any(|fresh| {
            fresh.proof == proof
                && fresh.carrier == binding.1
                && fresh.base == record.data.generation
        }) {
            return Err(if record.data.generation.is_some() {
                Error::Replaced
            } else {
                Error::UnknownProof
            });
        }
        if self.work(&ticket).is_some() {
            return Err(Error::QuiescencePending);
        }
        self.admission_bytes()?;
        Ok(Admission::Start(ticket))
    }

    fn admission_bytes(&self) -> Result<usize, Error> {
        admission_credit::admission_credit(
            self.result_bytes,
            self.limits.result_bytes,
            self.ledger.in_flight(),
            self.limits.in_flight,
            self.result_budget.available_permits(),
        )
        .ok_or(Error::Capacity)
    }

    pub(crate) fn reserve_binding(&mut self, principal: &PrincipalKey) -> Result<(), Error> {
        if !self.ledger.reserve_work(principal) {
            return Err(Error::Capacity);
        }
        self.incarnations
            .try_reserve(1)
            .map_err(|_| Error::Capacity)
    }

    pub(crate) fn begin(
        &mut self,
        principal: &PrincipalKey,
        proof: Proof,
        sequence: NonZeroU64,
        binding: RequestBinding,
        now: Instant,
    ) -> Result<Admission, Error> {
        let admission = self.preview(principal, proof, sequence, binding, now)?;
        let Admission::Start(ticket) = admission else {
            if let Admission::Pending(ref ticket) = admission
                && !matches!(
                    self.change_ticket(ticket, |key| Change::Attach(key, MAX_WAITERS)),
                    Outcome::Applied
                )
            {
                return Err(Error::Capacity);
            }
            return Ok(admission);
        };
        let record = self.ledger.record(principal).ok_or(Error::UnknownProof)?;
        let bytes = self.admission_bytes()?;
        let continuation = record
            .data
            .family
            .as_ref()
            .is_some_and(|family| family.proof == proof && !family.expired);
        if !self.ledger.reserve_work(principal) {
            return Err(Error::Capacity);
        }
        let reservation = self.result_budget.reserve()?;
        if !matches!(
            self.change_ticket(&ticket, |key| Change::Start {
                key,
                data: WorkData {
                    physical: None,
                    result_reservation: Some(reservation),
                },
                consume_fresh: !continuation,
            }),
            Outcome::Applied
        ) {
            return Err(Error::Capacity);
        }
        let Some(record) = self.ledger.record_data_mut(principal) else {
            pulsebeam_runtime::fatal!("ownership start lost its ledger record");
        };
        if !continuation {
            record.generation = Some(proof);
        }
        record.family = Some(Family {
            proof,
            sequence,
            binding,
            retryable_materialization: false,
            idle: None,
            expired: false,
        });
        self.result_bytes = bytes;
        self.reschedule(principal);
        Ok(Admission::Start(ticket))
    }

    pub(crate) fn retry_failed_materialization(&mut self, ticket: &Ticket) {
        if !self.work(ticket).is_some_and(Work::pending) {
            return;
        }
        if let Some(family) = self
            .ledger
            .record_data_mut(&ticket.principal)
            .and_then(|record| record.family.as_mut())
            && family.proof == ticket.proof
            && family.sequence == ticket.sequence
        {
            family.retryable_materialization = true;
        }
    }

    pub(crate) fn detach_waiter(&mut self, ticket: &Ticket) {
        self.change_ticket(ticket, Change::Detach);
    }

    pub(crate) fn commit(
        &mut self,
        ticket: &Ticket,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<(), Error> {
        self.expire_principal(&ticket.principal, now);
        let binding = self.family(ticket)?.binding;
        let record = self
            .ledger
            .record(&ticket.principal)
            .ok_or(Error::UnknownProof)?;
        if !self.work(ticket).is_some_and(|work| {
            work.pending()
                && work.data.physical.as_ref().is_none_or(|physical| {
                    physical.submitted && physical.retirement == Retirement::Live
                })
        }) {
            return Err(Error::InvalidTransition);
        }
        if record.pins() != 1 || record.data.accepted.is_some() {
            return Err(Error::QuiescencePending);
        }
        if bytes.len() > MAX_RESULT_BYTES {
            return Err(Error::ResultTooLarge);
        }
        let deadline = now.checked_add(RESULT_LIFETIME).ok_or(Error::Capacity)?;
        let reservation = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .and_then(|work| work.result_reservation.take())
            .ok_or(Error::InvalidTransition)?;
        if !matches!(self.change_ticket(ticket, Change::Commit), Outcome::Applied) {
            pulsebeam_runtime::fatal!("ownership commit lost pending ledger work");
        }
        let bytes = reservation.finish(bytes);
        let Some(result_bytes) =
            result::credit::consume_reservation(self.result_bytes, MAX_RESULT_BYTES, bytes.len())
        else {
            pulsebeam_runtime::fatal!("ownership result commit lost its reserved byte charge");
        };
        let Some(record) = self.ledger.record_data_mut(&ticket.principal) else {
            pulsebeam_runtime::fatal!("ownership commit lost its ledger record");
        };
        record.accepted = Some(Accepted {
            proof: ticket.proof,
            sequence: ticket.sequence,
            binding,
            result: Some(CachedResult { bytes, deadline }),
            withdrawn: false,
        });
        self.result_bytes = result_bytes;
        self.reschedule(&ticket.principal);
        Ok(())
    }

    pub(crate) fn result(&mut self, ticket: &Ticket, now: Instant) -> Result<ResultBytes, Error> {
        self.expire_principal(&ticket.principal, now);
        let Some(accepted) = self.accepted(ticket) else {
            self.family(ticket)?;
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
                        .physical
                        .as_ref()
                        .is_none_or(|physical| physical.retirement == Retirement::Live)
            })
    }

    fn accepted(&self, ticket: &Ticket) -> Option<&Accepted> {
        self.ledger
            .record(&ticket.principal)?
            .data
            .accepted
            .as_ref()
            .filter(|accepted| {
                accepted.proof == ticket.proof && accepted.sequence == ticket.sequence
            })
    }

    pub(crate) fn bind(
        &mut self,
        ticket: &Ticket,
        authorization: &VerifiedAuthorization,
        incarnation: Incarnation,
    ) -> Result<(), Error> {
        self.family(ticket)?;
        let principal = PrincipalKey::from_verified(authorization);
        let principal = if authorization.room_id.is_none() {
            principal.roomless(ticket.proof)
        } else {
            principal
        };
        if ticket.principal != principal
            || incarnation.participant != authorization.participant_id
            || self.incarnations.contains_key(&incarnation)
            || !self
                .work(ticket)
                .is_some_and(|work| work.pending() && work.data.physical.is_none())
        {
            return Err(Error::InvalidTransition);
        }
        self.incarnations
            .try_reserve(1)
            .map_err(|_| Error::Capacity)?;
        self.ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .ok_or(Error::InvalidTransition)?
            .physical = Some(Physical {
            incarnation,
            submitted: false,
            retirement: Retirement::Live,
            retiring_claim: None,
        });
        self.incarnations.insert(incarnation, ticket.clone());
        Ok(())
    }

    pub(super) fn accepted_incarnation(&self, incarnation: Incarnation) -> bool {
        self.incarnations
            .get(&incarnation)
            .is_some_and(|ticket| self.is_current(ticket))
    }

    pub(super) fn live_predecessor(&self, ticket: &Ticket) -> Option<Incarnation> {
        let accepted = self
            .ledger
            .record(&ticket.principal)?
            .data
            .accepted
            .as_ref()?;
        let prior = Ticket {
            principal: ticket.principal.clone(),
            proof: accepted.proof,
            sequence: accepted.sequence,
        };
        if prior == *ticket || !self.is_current(&prior) {
            return None;
        }
        Some(self.work(&prior)?.data.physical.as_ref()?.incarnation)
    }

    pub(super) fn withdraw_incarnation(
        &mut self,
        incarnation: Incarnation,
        claim: Option<(EndpointKey, ClaimRank)>,
    ) {
        let Some(ticket) = self.incarnations.get(&incarnation) else {
            return;
        };
        if let Some(physical) = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .and_then(|work| work.physical.as_mut())
            && physical.submitted
            && physical.retiring_claim.is_none()
        {
            physical.retiring_claim = claim;
        }
        if let Some(accepted) = self
            .ledger
            .record_data_mut(&ticket.principal)
            .and_then(|record| record.accepted.as_mut())
            && accepted.proof == ticket.proof
            && accepted.sequence == ticket.sequence
        {
            accepted.withdrawn = true;
        }
    }

    pub(super) fn retiring_claims(&self) -> impl Iterator<Item = (EndpointKey, ClaimRank)> + '_ {
        // Incarnation entries already index every work item that could have a claim.
        self.incarnations
            .values()
            .filter_map(|ticket| self.work(ticket)?.data.physical.as_ref()?.retiring_claim)
    }

    pub(super) fn selected(&self, ticket: &Ticket) -> bool {
        self.family(ticket).is_ok()
    }

    pub(super) fn predecessors_retired(&self, ticket: &Ticket) -> bool {
        self.ledger
            .record(&ticket.principal)
            .is_some_and(|record| record.pins() == 1)
    }

    pub(crate) fn predecessors(&self, ticket: &Ticket) -> Vec<Incarnation> {
        self.ledger
            .record(&ticket.principal)
            .into_iter()
            .flat_map(ticket_ledger::Record::works)
            .filter(|(older, _)| **older != ticket.key())
            .filter_map(|(_, work)| Some(work.data.physical.as_ref()?.incarnation))
            .collect()
    }

    pub(crate) fn retry_retirement(&mut self, incarnation: Incarnation) {
        let failed = self
            .incarnations
            .get(&incarnation)
            .and_then(|ticket| self.work(ticket))
            .and_then(|work| work.data.physical.as_ref())
            .is_some_and(|physical| physical.retirement == Retirement::Failed);
        if failed {
            self.queue_retirement(incarnation);
        }
    }

    pub(crate) fn has_incarnation(&self, incarnation: Incarnation) -> bool {
        self.incarnations.contains_key(&incarnation)
    }

    pub(crate) fn submit(&mut self, incarnation: Incarnation) -> Result<(), Error> {
        let Some(ticket) = self.incarnations.get(&incarnation) else {
            return Ok(());
        };
        self.family(ticket)?;
        let pins = self
            .ledger
            .record(&ticket.principal)
            .ok_or(Error::UnknownProof)?
            .pins();
        let permitted = if self.live_predecessor(ticket).is_some() {
            2
        } else {
            1
        };
        if pins != permitted {
            return Err(Error::QuiescencePending);
        }
        if !self.work(ticket).is_some_and(Work::pending) {
            return Err(Error::InvalidTransition);
        }
        let physical = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .and_then(|work| work.physical.as_mut())
            .ok_or(Error::InvalidTransition)?;
        if physical.submitted || physical.retirement != Retirement::Live {
            return Err(Error::InvalidTransition);
        }
        physical.submitted = true;
        Ok(())
    }

    pub(crate) fn cancel_unsubmitted(&mut self, incarnation: Incarnation, now: Instant) {
        let Some(ticket) = self.incarnations.get(&incarnation).cloned() else {
            return;
        };
        if self
            .work(&ticket)
            .and_then(|work| work.data.physical.as_ref())
            .is_some_and(|physical| !physical.submitted)
        {
            self.retire(&ticket, now);
        }
    }

    // Call only after the last command is consumed and final cleanup is published.
    pub(crate) fn queue_retirement(&mut self, incarnation: Incarnation) {
        let Some(ticket) = self.incarnations.get(&incarnation) else {
            return;
        };
        let Some(physical) = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .and_then(|work| work.physical.as_mut())
        else {
            pulsebeam_runtime::fatal!("ownership incarnation index lost its work");
        };
        if physical.submitted
            && matches!(physical.retirement, Retirement::Live | Retirement::Failed)
        {
            physical.retirement = Retirement::Queued;
            self.retirements.insert(ticket.clone());
        }
    }

    pub(crate) fn next_retirement(&self) -> Option<(Ticket, Incarnation)> {
        let ticket = self.retirements.first()?;
        let physical = self.work(ticket)?.data.physical.as_ref()?;
        Some((ticket.clone(), physical.incarnation))
    }

    pub(crate) fn start_retirement(&mut self, ticket: &Ticket) {
        if !self.retirements.remove(ticket) {
            pulsebeam_runtime::fatal!("ownership retirement was not queued");
        }
        let Some(physical) = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .and_then(|work| work.physical.as_mut())
        else {
            pulsebeam_runtime::fatal!("ownership retirement lost its incarnation");
        };
        if physical.retirement != Retirement::Queued {
            pulsebeam_runtime::fatal!("ownership retirement was started twice");
        }
        physical.retirement = Retirement::InFlight;
    }

    pub(crate) fn finish_retirement(
        &mut self,
        ticket: &Ticket,
        incarnation: Incarnation,
        success: bool,
        now: Instant,
    ) -> bool {
        let Some(physical) = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key())
            .and_then(|work| work.physical.as_mut())
        else {
            return false;
        };
        if physical.incarnation != incarnation || physical.retirement != Retirement::InFlight {
            return false;
        }
        physical.retirement = if success {
            Retirement::Applied
        } else {
            Retirement::Failed
        };
        if success {
            self.retire(ticket, now);
        }
        success
    }

    // Submitted bindings require a positive applied receipt, even after registry removal.
    pub(crate) fn retire(&mut self, ticket: &Ticket, now: Instant) {
        self.expire_principal(&ticket.principal, now);
        if self
            .work(ticket)
            .and_then(|work| work.data.physical.as_ref())
            .is_some_and(|physical| {
                physical.submitted && physical.retirement != Retirement::Applied
            })
        {
            return;
        }
        let Outcome::Removed(work) = self.change_ticket(ticket, Change::Cancel) else {
            return;
        };
        if work.pending() {
            release_credit(&mut self.result_bytes, MAX_RESULT_BYTES);
        }
        if let Some(physical) = work.data.physical {
            if self.incarnations.remove(&physical.incarnation).as_ref() != Some(ticket) {
                pulsebeam_runtime::fatal!("ownership incarnation index changed its ticket");
            }
            self.retirements.remove(ticket);
        }
        let no_work = self
            .ledger
            .record(&ticket.principal)
            .is_some_and(|record| record.pins() == 0);
        if let Some(record) = self.ledger.record_data_mut(&ticket.principal) {
            if record.accepted.as_ref().is_some_and(|accepted| {
                accepted.proof == ticket.proof && accepted.sequence == ticket.sequence
            }) && let Some(result) = record.accepted.take().and_then(|accepted| accepted.result)
            {
                release_credit(&mut self.result_bytes, result.bytes.len());
            }
            if no_work && let Some(family) = record.family.as_mut() {
                family.idle = Some(now.checked_add(IDLE_LIFETIME).unwrap_or(now));
            }
        }
        self.reschedule(&ticket.principal);
    }

    // The index only chooses which principal to visit. Each visit preserves
    // accounting independently, including when the budget leaves entries due.
    pub(crate) fn expire(&mut self, now: Instant, budget: usize) -> usize {
        let mut spent = 0;
        while spent < budget {
            let Some((deadline, principal)) = self.deadlines.first() else {
                break;
            };
            if *deadline > now {
                break;
            }
            let principal = principal.clone();
            self.expire_principal(&principal, now);
            add_credit(&mut spent, 1);
        }
        spent
    }

    fn family(&self, ticket: &Ticket) -> Result<&Family, Error> {
        let family = self
            .ledger
            .record(&ticket.principal)
            .and_then(|record| record.data.family.as_ref())
            .ok_or(Error::UnknownProof)?;
        if family.proof != ticket.proof || family.sequence != ticket.sequence || family.expired {
            return Err(Error::Replaced);
        }
        Ok(family)
    }

    fn expire_principal(&mut self, principal: &PrincipalKey, now: Instant) {
        let Some(record) = self.ledger.record(principal) else {
            return;
        };
        let no_work = record.pins() == 0;
        let keep = record
            .fresh_slots()
            .map(|slot| slot.is_none_or(|fresh| fresh.deadline > now));
        let no_fresh = record
            .fresh_slots()
            .iter()
            .zip(keep)
            .all(|(slot, keep)| slot.is_none() || !keep);
        if keep.contains(&false) {
            self.ledger.apply(principal.clone(), Change::Expire(keep));
        }
        let Some(record) = self.ledger.record_data_mut(principal) else {
            pulsebeam_runtime::fatal!("ownership expiry lost its ledger record");
        };
        if let Some(accepted) = record.accepted.as_mut()
            && accepted
                .result
                .as_ref()
                .is_some_and(|result| result.deadline <= now)
            && let Some(result) = accepted.result.take()
        {
            release_credit(&mut self.result_bytes, result.bytes.len());
        }
        if no_work
            && let Some(family) = record.family.as_mut()
            && family.idle.is_some_and(|deadline| deadline <= now)
        {
            family.expired = true;
            family.idle = None;
        }
        if no_work && no_fresh && record.family.as_ref().is_none_or(|family| family.expired) {
            let deadline = record.deadline;
            if !matches!(
                self.ledger.apply(principal.clone(), Change::RemoveEmpty),
                Outcome::Applied
            ) {
                pulsebeam_runtime::fatal!(
                    "ownership expiry could not remove its empty ledger record"
                );
            }
            if let Some(deadline) = deadline {
                self.deadlines.remove(&(deadline, principal.clone()));
            }
        } else {
            self.reschedule(principal);
        }
    }

    fn reschedule(&mut self, principal: &PrincipalKey) {
        let Some(record) = self.ledger.record(principal) else {
            return;
        };
        let next =
            record
                .fresh_slots()
                .iter()
                .flatten()
                .map(|fresh| fresh.deadline)
                .chain(record.data.family.iter().filter_map(|family| family.idle))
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
        if let Some(record) = self.ledger.record_data_mut(principal) {
            record.deadline = next;
        }
    }
}

// Broken accounting must stop admission, not silently free authority budget.
fn add_credit(counter: &mut usize, amount: usize) {
    *counter = counter
        .checked_add(amount)
        .unwrap_or_else(|| pulsebeam_runtime::fatal!("ownership accounting overflow"));
}

fn release_credit(counter: &mut usize, amount: usize) {
    *counter = counter
        .checked_sub(amount)
        .unwrap_or_else(|| pulsebeam_runtime::fatal!("ownership accounting released twice"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    fn rtc_binding(value: u8) -> RequestBinding {
        RequestBinding([value; 32], Carrier::Rtc)
    }

    fn principal(name: &str) -> PrincipalKey {
        PrincipalKey {
            project: ProjectId::new(),
            participant: ParticipantId::new(name).unwrap(),
            room: Some(RoomId::new("main").unwrap()),
            roomless_attempt: None,
        }
    }

    #[test]
    fn a_quic_proof_is_not_redeemable_with_the_rtc_request_binding() {
        let now = Instant::now();
        let principal = principal("alice");
        let mut authority = Authority::default();
        let mut entropy = pulsebeam_runtime::rand::seeded_rng(2);
        let proof = authority
            .issue_for(principal.clone(), Carrier::Quic, now, &mut entropy)
            .unwrap();
        let rtc = RequestBinding::for_native(b"admit", "token").unwrap();
        let quic = RequestBinding::for_quic(b"admit").unwrap();
        assert_ne!(rtc, quic);
        assert!(matches!(
            authority.preview(&principal, proof, sequence(1), rtc, now),
            Err(Error::UnknownProof)
        ));
        assert!(matches!(
            authority.begin(&principal, proof, sequence(1), quic, now),
            Ok(Admission::Start(_))
        ));
        assert!(matches!(
            authority.preview(&principal, proof, sequence(2), rtc, now),
            Err(Error::InvalidProof)
        ));
    }

    #[test]
    fn joined_tickets_cannot_cross_rooms_or_fence_another_room() {
        let mut authority = Authority::default();
        let mut entropy = StdRng::seed_from_u64(41);
        let stage = principal("alice");
        let workshop = PrincipalKey {
            room: Some(RoomId::new("workshop").unwrap()),
            ..stage.clone()
        };
        let now = Instant::now();
        let proof = authority.issue(stage.clone(), now, &mut entropy).unwrap();
        let binding = rtc_binding(1);
        assert_eq!(
            authority.begin(&workshop, proof, sequence(1), binding, now),
            Err(Error::UnknownProof)
        );
        let first = start(&mut authority, &stage, proof, 1, now);
        let second_proof = authority
            .issue(workshop.clone(), now, &mut entropy)
            .unwrap();
        let second = start(&mut authority, &workshop, second_proof, 1, now);
        assert_eq!(
            authority.preview(&stage, proof, sequence(1), binding, now),
            Ok(Admission::Pending(first))
        );
        assert_eq!(
            authority.preview(&workshop, second_proof, sequence(1), binding, now),
            Ok(Admission::Pending(second))
        );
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

    fn sequence(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn start(
        authority: &mut Authority,
        principal: &PrincipalKey,
        proof: Proof,
        value: u64,
        now: Instant,
    ) -> Ticket {
        let Admission::Start(ticket) = authority
            .begin(
                principal,
                proof,
                sequence(value),
                rtc_binding(u8::try_from(value).unwrap()),
                now,
            )
            .unwrap()
        else {
            panic!("expected a new fenced attempt");
        };
        ticket
    }

    fn check(authority: &Authority) {
        let ledger = &authority.ledger;
        let records = ledger.records();
        let work = || records.values().flat_map(|record| record.works().values());
        assert!(records.len() <= authority.limits.records);
        assert!(authority.deadlines.len() <= records.len());
        assert!(ledger.in_flight() <= authority.limits.in_flight);
        assert_eq!(
            ledger.in_flight(),
            work().filter(|work| work.pending()).count()
        );
        assert_eq!(
            ledger.fresh(),
            records
                .values()
                .flat_map(|record| record.fresh_slots().iter().flatten())
                .count()
        );
        let cached = records
            .values()
            .filter_map(|record| record.data.accepted.as_ref())
            .filter_map(|accepted| accepted.result.as_ref())
            .map(|result| result.bytes.len())
            .sum::<usize>();
        assert_eq!(
            authority.result_bytes,
            cached + ledger.in_flight() * MAX_RESULT_BYTES
        );
        assert!(authority.result_bytes <= authority.limits.result_bytes);
        assert_eq!(
            authority.incarnations.len(),
            work().filter(|work| work.data.physical.is_some()).count()
        );
        assert_eq!(
            authority.retirements.len(),
            work()
                .filter(|work| work
                    .data
                    .physical
                    .as_ref()
                    .is_some_and(|physical| physical.retirement == Retirement::Queued))
                .count()
        );
        for (incarnation, ticket) in &authority.incarnations {
            assert!(
                authority
                    .work(ticket)
                    .and_then(|work| work.data.physical.as_ref())
                    .is_some_and(|physical| physical.incarnation == *incarnation)
            );
        }
    }

    #[test]
    fn reissuing_an_older_pinned_proof_cannot_overwrite_work() {
        let mut authority = Authority::default();
        let alice = principal("alice");
        let bob = principal("bob");
        let now = Instant::now();
        let mut first_entropy = StdRng::seed_from_u64(31);
        let first_proof = authority
            .issue(alice.clone(), now, &mut first_entropy)
            .unwrap();
        let first = start(&mut authority, &alice, first_proof, 1, now);
        let second_proof = authority
            .issue(alice.clone(), now, &mut first_entropy)
            .unwrap();
        let second = start(&mut authority, &alice, second_proof, 1, now);

        let mut repeated_entropy = StdRng::seed_from_u64(31);
        let next = authority
            .issue(alice.clone(), now, &mut repeated_entropy)
            .unwrap();
        assert_ne!(next, first_proof);
        assert_ne!(next, second_proof);
        let third = start(&mut authority, &alice, next, 1, now);
        let fresh_b = authority
            .issue(bob.clone(), now, &mut repeated_entropy)
            .unwrap();
        assert_eq!(authority.ledger.in_flight(), 3);
        assert_eq!(authority.ledger.record(&alice).unwrap().pins(), 3);
        assert_eq!(authority.ledger.record(&bob).unwrap().pins(), 0);
        check(&authority);

        authority.retry_failed_materialization(&third);
        assert_eq!(
            authority.begin(&alice, next, sequence(1), rtc_binding(1), now),
            Err(Error::QuiescencePending)
        );
        authority.detach_waiter(&third);
        authority.retire(&third, now);
        authority.retire(&third, now);
        assert_eq!(authority.ledger.record(&alice).unwrap().pins(), 2);
        assert!(authority.work(&first).is_some() && authority.work(&second).is_some());
        check(&authority);

        let later = now + FRESH_LIFETIME;
        assert_eq!(authority.expire(later, 0), 0);
        assert_eq!(authority.ledger.fresh(), 1);
        assert_eq!(authority.expire(later, 1), 1);
        assert_eq!(authority.ledger.fresh(), 0);
        assert_eq!(
            authority.begin(&bob, fresh_b, sequence(1), rtc_binding(1), later),
            Err(Error::UnknownProof)
        );
        assert_eq!(authority.ledger.record(&alice).unwrap().pins(), 2);
        assert_eq!(authority.ledger.in_flight(), 2);
        check(&authority);
    }

    #[test]
    fn conditional_claim_replay_and_quiescence_survive_lost_replacement_notice() {
        let mut authority = Authority::default();
        let mut entropy = StdRng::seed_from_u64(1);
        let principal = principal("alice");
        let now = Instant::now();
        let a = authority
            .issue(principal.clone(), now, &mut entropy)
            .unwrap();
        let rival = authority
            .issue(principal.clone(), now, &mut entropy)
            .unwrap();
        assert_ne!(a, rival);
        let old = start(&mut authority, &principal, a, 1, now);
        assert_eq!(
            authority.begin(&principal, rival, sequence(1), rtc_binding(1), now),
            Err(Error::Replaced)
        );
        for _ in 1..MAX_WAITERS {
            assert_eq!(
                authority.begin(&principal, a, sequence(1), rtc_binding(1), now),
                Ok(Admission::Pending(old.clone()))
            );
        }
        assert_eq!(
            authority.begin(&principal, a, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity)
        );
        authority.detach_waiter(&old);
        assert_eq!(
            authority.begin(&principal, a, sequence(1), rtc_binding(1), now),
            Ok(Admission::Pending(old.clone()))
        );
        assert_eq!(
            authority.begin(&principal, a, sequence(1), rtc_binding(9), now),
            Err(Error::ChangedAttempt)
        );
        authority
            .commit(&old, b"first answer".to_vec(), now)
            .unwrap();
        assert_eq!(
            authority.result(&old, now).unwrap().as_ref(),
            b"first answer"
        );
        assert_eq!(
            authority.begin(&principal, a, sequence(1), rtc_binding(1), now),
            Ok(Admission::Replay(old.clone()))
        );
        let b = authority
            .issue(principal.clone(), now, &mut entropy)
            .unwrap();
        assert!(
            authority.is_current(&old),
            "issuing a capability cannot displace"
        );
        let new = start(&mut authority, &principal, b, 1, now);
        assert!(authority.is_current(&old));
        assert_eq!(
            authority.begin(&principal, a, sequence(1), rtc_binding(1), now),
            Ok(Admission::Replay(old.clone()))
        );
        authority.retry_failed_materialization(&new);
        authority.retire(&new, now);
        assert!(authority.is_current(&old));
        assert_eq!(
            authority.result(&old, now).unwrap().as_ref(),
            b"first answer"
        );
        let new = start(&mut authority, &principal, b, 1, now);
        assert_eq!(
            authority.commit(&new, vec![], now),
            Err(Error::QuiescencePending)
        );
        authority.retire(&old, now);
        authority.commit(&new, b"new answer".to_vec(), now).unwrap();
        assert!(authority.is_current(&new));
        assert_eq!(
            authority.begin(&principal, a, sequence(2), rtc_binding(2), now),
            Err(Error::Replaced)
        );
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
        let mut entropy = StdRng::seed_from_u64(17);
        let principal = principal("alice");
        let now = Instant::now();
        let proof = authority
            .issue(principal.clone(), now, &mut entropy)
            .unwrap();
        let ticket = start(&mut authority, &principal, proof, 1, now);
        let old = Incarnation {
            participant: crate::entity::fixture_participant_id(),
            connection: ConnectionId::new(),
            transport: NodeTransportAddress::new(
                crate::route::TransportRoute::new(crate::id::ShardId::new(0), 1),
                1,
            ),
        };
        let attach = |authority: &mut Authority, incarnation| {
            let work = authority
                .ledger
                .work_data_mut(&ticket.principal, &ticket.key())
                .unwrap();
            assert!(work.physical.is_none());
            work.physical = Some(Physical {
                incarnation,
                submitted: true,
                retirement: Retirement::Live,
                retiring_claim: None,
            });
            assert!(
                authority
                    .incarnations
                    .insert(incarnation, ticket.clone())
                    .is_none()
            );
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
        authority.retire(&ticket, now);
        assert_eq!(
            authority.preview(&principal, proof, sequence(1), rtc_binding(1), now),
            Err(Error::QuiescencePending)
        );
        authority.start_retirement(&ticket);
        authority.finish_retirement(&ticket, old, false, now);
        assert_eq!(
            authority.retiring_claims().collect::<Vec<_>>(),
            vec![(endpoint, claim)]
        );
        authority.retry_retirement(old);
        authority.start_retirement(&ticket);
        authority.finish_retirement(&ticket, old, true, now);
        assert!(authority.retiring_claims().next().is_none());
        assert_eq!(
            authority.begin(&principal, proof, sequence(1), rtc_binding(2), now),
            Err(Error::ChangedAttempt)
        );
        assert_eq!(start(&mut authority, &principal, proof, 1, now), ticket);
        let current = Incarnation {
            connection: ConnectionId::new(),
            ..old
        };
        attach(&mut authority, current);
        check(&authority);
        authority.commit(&ticket, b"answer".to_vec(), now).unwrap();
        assert_eq!(
            authority.begin(&principal, proof, sequence(1), rtc_binding(1), now),
            Ok(Admission::Replay(ticket.clone()))
        );
        authority.retry_failed_materialization(&ticket);
        authority.queue_retirement(current);
        authority.start_retirement(&ticket);
        authority.finish_retirement(&ticket, old, true, now);
        assert!(
            authority.has_incarnation(current),
            "old cutoff cannot retire the retried incarnation"
        );
        authority.finish_retirement(&ticket, current, true, now);
        assert_eq!(
            authority.begin(&principal, proof, sequence(1), rtc_binding(1), now),
            Err(Error::ReplayUnavailable)
        );
        check(&authority);
    }

    #[test]
    fn high_water_pins_late_installs_and_survives_result_expiry_and_history_loss() {
        let mut authority = Authority::default();
        let mut entropy = StdRng::seed_from_u64(2);
        let principal = principal("alice");
        let now = Instant::now();
        let proof = authority
            .issue(principal.clone(), now, &mut entropy)
            .unwrap();
        let old = start(&mut authority, &principal, proof, 1, now);
        let current = start(&mut authority, &principal, proof, 2, now);
        assert_eq!(authority.commit(&old, vec![], now), Err(Error::Replaced));
        assert_eq!(
            authority.commit(&current, vec![], now),
            Err(Error::QuiescencePending)
        );
        authority.retire(&old, now);
        assert_eq!(
            authority.commit(&current, vec![0; MAX_RESULT_BYTES + 1], now),
            Err(Error::ResultTooLarge)
        );
        check(&authority);
        authority.commit(&current, b"answer".to_vec(), now).unwrap();
        let later = now + RESULT_LIFETIME;
        assert_eq!(authority.expire(later, 1), 1);
        assert!(authority.is_current(&current));
        assert_eq!(
            authority.begin(&principal, proof, sequence(2), rtc_binding(2), later),
            Err(Error::ReplayUnavailable)
        );
        assert_eq!(
            authority.begin(&principal, proof, sequence(1), rtc_binding(1), later),
            Err(Error::StaleAttempt)
        );
        authority.retire(&current, later);
        let gone = later + IDLE_LIFETIME;
        assert_eq!(authority.expire(gone, 1), 1);
        assert!(authority.ledger.records().is_empty());
        assert_eq!(
            authority.begin(&principal, proof, sequence(3), rtc_binding(3), gone),
            Err(Error::UnknownProof)
        );
        let replacement = authority
            .issue(principal.clone(), gone, &mut entropy)
            .unwrap();
        assert_ne!(proof, replacement);
        assert_eq!(
            authority.begin(&principal, proof, sequence(3), rtc_binding(3), gone),
            Err(Error::UnknownProof)
        );
        let mut restarted = Authority::default();
        assert_eq!(
            restarted.begin(&principal, replacement, sequence(1), rtc_binding(1), gone),
            Err(Error::UnknownProof)
        );
        check(&authority);
    }

    fn check_result_credit(
        authority: &Authority,
        pending_and_cached: usize,
        pending_and_live: usize,
    ) {
        assert_eq!(authority.result_bytes, pending_and_cached);
        assert_eq!(
            authority.result_budget.available_permits(),
            authority.limits.result_bytes - pending_and_live,
            "payload credit counts each live allocation once"
        );
    }

    #[test]
    fn oversized_result_preserves_the_reservation_for_an_exact_fill() {
        let mut authority = Authority::new(Limits {
            result_bytes: MAX_RESULT_BYTES,
            ..Limits::default()
        });
        let mut entropy = StdRng::seed_from_u64(5);
        let alice = principal("alice");
        let now = Instant::now();
        let proof = authority.issue(alice.clone(), now, &mut entropy).unwrap();
        check_result_credit(&authority, 0, 0);
        let ticket = start(&mut authority, &alice, proof, 1, now);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert_eq!(
            authority.commit(&ticket, vec![0; MAX_RESULT_BYTES + 1], now),
            Err(Error::ResultTooLarge)
        );
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        assert!(
            authority
                .work(&ticket)
                .unwrap()
                .data
                .result_reservation
                .is_some()
        );

        authority
            .commit(&ticket, vec![0; MAX_RESULT_BYTES], now)
            .unwrap();
        assert!(
            authority
                .work(&ticket)
                .unwrap()
                .data
                .result_reservation
                .is_none()
        );
        assert_eq!(
            authority.result(&ticket, now).unwrap().len(),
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
        let mut entropy = StdRng::seed_from_u64(3);
        let alice = principal("alice");
        let bob = PrincipalKey {
            project: alice.project,
            participant: ParticipantId::new("bob").unwrap(),
            room: alice.room,
            roomless_attempt: None,
        };
        let now = Instant::now();
        let a = authority.issue(alice.clone(), now, &mut entropy).unwrap();
        assert_eq!(
            authority.begin(&bob, a, sequence(1), rtc_binding(1), now),
            Err(Error::UnknownProof)
        );
        assert_eq!(authority.ledger.records().len(), 1);
        let old = start(&mut authority, &alice, a, 1, now);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        let b = authority.issue(bob.clone(), now, &mut entropy).unwrap();
        assert_eq!(
            authority.begin(&bob, b, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity)
        );
        assert_eq!(authority.ledger.records()[&bob].data.generation, None);
        let mut oversized_allocation = Vec::with_capacity(2 * MAX_RESULT_BYTES);
        oversized_allocation.extend_from_slice(b"answer");
        authority.commit(&old, oversized_allocation, now).unwrap();
        let mut delivery =
            axum::body::Body::from(authority.result(&old, now).unwrap().into_bytes())
                .into_data_stream();
        let frame = delivery.next().await.unwrap().unwrap();
        let last_frame = frame.clone();
        drop(delivery);
        check_result_credit(&authority, b"answer".len(), b"answer".len());
        assert_eq!(
            authority.begin(&bob, b, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity),
            "cached bytes also count"
        );
        let next = authority.issue(alice.clone(), now, &mut entropy).unwrap();
        assert_eq!(
            authority.issue(alice.clone(), now, &mut entropy),
            Err(Error::Capacity)
        );
        assert_eq!(
            authority.begin(&alice, next, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity)
        );
        assert!(
            authority.is_current(&old),
            "delivery pressure cannot displace the incumbent"
        );
        drop(frame);
        assert_eq!(
            authority.begin(&alice, next, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity)
        );
        drop(last_frame);
        assert_eq!(
            authority.begin(&alice, next, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity),
            "an admitted replay image is not evicted to fund its contender"
        );
        let now = now + RESULT_LIFETIME;
        let next = authority.issue(alice.clone(), now, &mut entropy).unwrap();
        let new = start(&mut authority, &alice, next, 1, now);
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
        check_result_credit(&authority, b"final answer".len(), b"final answer".len());
        let later = now + FRESH_LIFETIME;
        assert_eq!(authority.expire(later, 0), 0);
        assert_eq!(authority.expire(later, 2), 2);
        assert_eq!(
            authority.begin(&bob, b, sequence(1), rtc_binding(1), later),
            Err(Error::UnknownProof)
        );
        assert_eq!(authority.deadlines.len(), 0);
        assert!(authority.is_current(&new));
        assert_eq!(
            authority.result(&new, later).unwrap_err(),
            Error::ReplayUnavailable
        );
        check_result_credit(&authority, 0, b"final answer".len());
        drop(held_result);
        check_result_credit(&authority, 0, b"final answer".len());
        assert_eq!(held_frame.as_ref(), b"final answer");
        let fresh_b = authority.issue(bob.clone(), later, &mut entropy).unwrap();
        assert_eq!(
            authority.begin(&bob, fresh_b, sequence(1), rtc_binding(1), later),
            Err(Error::Capacity),
            "cache expiry cannot reclaim a delivered frame's allocation"
        );
        assert_eq!(authority.ledger.records()[&bob].data.generation, None);
        drop(held_frame);
        check_result_credit(&authority, 0, 0);
        let other = start(&mut authority, &bob, fresh_b, 1, later);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        authority.retire(&other, later);
        check_result_credit(&authority, 0, 0);
        check(&authority);
    }

    #[test]
    fn proof_wire_format_and_debug_do_not_disclose_secrets() {
        let mut authority = Authority::default();
        let mut entropy = StdRng::seed_from_u64(4);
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
        let proof = authority
            .issue(principal.clone(), now, &mut entropy)
            .unwrap();
        let encoded = proof.encode();
        assert_eq!(encoded.len(), 52);
        assert_eq!(Proof::parse(&encoded), Ok(proof));
        for invalid in [
            String::new(),
            "A".repeat(53),
            "!".repeat(52),
            encoded.to_lowercase(),
        ] {
            assert_eq!(Proof::parse(&invalid), Err(Error::InvalidProof));
        }
        let diagnostic = format!("{principal:?} {proof:?} {:?}", rtc_binding(42));
        assert!(!diagnostic.contains(&encoded));
        assert!(!diagnostic.contains("private-external-name"));
        assert!(!diagnostic.contains("42"));
        let main = RoomId::new("main").unwrap();
        let binding =
            RequestBinding::for_request(SignalingProtocol::State, &main, "offer", "secret")
                .unwrap();
        assert_eq!(
            RequestBinding::for_request(SignalingProtocol::State, &main, "offer", "secret"),
            Ok(binding)
        );
        for (protocol, room, offer, credential) in [
            (SignalingProtocol::Whip, "main", "offer", "secret"),
            (SignalingProtocol::Whep, "main", "offer", "secret"),
            (SignalingProtocol::State, "breakout", "offer", "secret"),
            (SignalingProtocol::State, "main", "other", "secret"),
            (SignalingProtocol::State, "main", "offer", "new-secret"),
        ] {
            assert_ne!(
                RequestBinding::for_request(
                    protocol,
                    &RoomId::new(room).unwrap(),
                    offer,
                    credential
                ),
                Ok(binding)
            );
        }
        assert_ne!(
            RequestBinding::for_request(
                SignalingProtocol::State,
                &RoomId::new("ab").unwrap(),
                "c",
                "secret"
            ),
            RequestBinding::for_request(
                SignalingProtocol::State,
                &RoomId::new("a").unwrap(),
                "bc",
                "secret"
            ),
        );
        for _ in 1..ticket_ledger::FRESH_PER_PRINCIPAL {
            authority
                .issue(principal.clone(), now, &mut entropy)
                .unwrap();
        }
        assert_eq!(
            authority.issue(principal.clone(), now, &mut entropy),
            Err(Error::Capacity)
        );
        check(&authority);
        let mut full = Authority::new(Limits {
            records: 1,
            ..Limits::default()
        });
        full.issue(principal, now, &mut entropy).unwrap();
        assert_eq!(
            full.issue(self::principal("other"), now, &mut entropy),
            Err(Error::Capacity)
        );
        check(&full);
    }
}
