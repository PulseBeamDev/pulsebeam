use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
    num::NonZeroU64,
    time::Duration,
};

use super::AuthorizationLease;
use pulsebeam_agent_quic::data_bindings::FabricOffer;

use pulsebeam_core::auth::VerifiedAuthorization;
#[cfg(test)]
use pulsebeam_core::auth::VerifiedPrincipal;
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

#[cfg(test)]
use super::SignalingProtocol;
use crate::{
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectId, RoomId},
    route::NodeTransportAddress,
};
pub(crate) use admission_credit::MAX_RESULT_BYTES;
use result::CachedResult;
pub(crate) use result::ResultBytes;

use bookkeeping::{Bookkeeping, WorkData};
use physical_index::{Edit, Phase};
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
    #[cfg(test)]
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
pub(crate) enum Proof {
    #[cfg(test)]
    Issued([u8; 32]),
    Http(uuid::Uuid),
}

impl Proof {
    pub(super) fn http_key(self) -> Option<uuid::Uuid> {
        match self {
            Self::Http(key) => Some(key),
            #[cfg(test)]
            Self::Issued(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn encode(self) -> String {
        match self {
            Self::Issued(bytes) => base32::encode(base32::Alphabet::Crockford, &bytes),
            Self::Http(_) => pulsebeam_runtime::fatal!("an HTTP attempt key is not a bearer proof"),
        }
    }

    #[cfg(test)]
    pub(crate) fn parse(encoded: &str) -> Result<Self, Error> {
        if encoded.len() != 52 {
            return Err(Error::InvalidProof);
        }
        let bytes = base32::decode(base32::Alphabet::Crockford, encoded)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(Error::InvalidProof)?;
        let proof = Self::Issued(bytes);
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

    pub(crate) fn for_quic_http(body: &[u8], credential: &str) -> Result<Self, Error> {
        Self::hash(
            Carrier::Quic,
            b"pulsebeam.admission.quic-http.v1",
            [body, credential.as_bytes()],
        )
    }

    #[cfg(test)]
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

pub(crate) type Ticket = retirement::Ticket<PrincipalKey, Proof, NonZeroU64>;
pub(super) type RetirementCompletion =
    retirement::Completion<PrincipalKey, Proof, NonZeroU64, Incarnation>;

impl Ticket {
    pub(super) fn sequence(&self) -> NonZeroU64 {
        self.sequence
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

#[derive(Clone)]
struct Fresh {
    proof: Proof,
    carrier: Carrier,
    http_binding: Option<RequestBinding>,
    base: Option<Proof>,
    deadline: Instant,
    bootstrap: Option<Box<QuicBootstrap>>,
}

pub(crate) type InitialCid = [u8; pulsebeam_proto::NATIVE_QUIC_INITIAL_CID_BYTES];

#[derive(Clone)]
struct QuicBootstrap {
    facts: QuicBootstrapFacts,
    phase: BootstrapPhase,
    response: ResultBytes,
}

impl QuicBootstrap {
    fn pending_at(&self, now: Instant) -> bool {
        self.phase == BootstrapPhase::Pending && self.facts.deadline > now
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BootstrapPhase {
    Pending,
    Claimed,
    Cancelled,
}

#[derive(Clone)]
pub(super) struct QuicBootstrapFacts {
    pub initial: InitialCid,
    pub connection: ConnectionId,
    pub deadline: Instant,
    pub lease: AuthorizationLease,
    pub fabric: FabricOffer,
    pub successor: Option<Vec<u8>>,
    pub secret_hash: [u8; 32],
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

impl Accepted {
    fn matches(&self, ticket: &Ticket) -> bool {
        self.proof == ticket.proof && self.sequence == ticket.sequence
    }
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

type AttemptId = (Proof, NonZeroU64);
type Work = ticket_ledger::Work<WorkData>;
type Ledger = ticket_ledger::Ledger<PrincipalKey, AttemptId, Fresh, RecordData, WorkData>;

pub(crate) struct Authority {
    limits: Limits,
    book: Bookkeeping,
    deadlines: BTreeSet<(Instant, PrincipalKey)>,
    quic_by_initial: BTreeMap<InitialCid, Ticket>,
    quic_by_resource: BTreeMap<ConnectionId, Ticket>,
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
            quic_by_initial: BTreeMap::new(),
            quic_by_resource: BTreeMap::new(),
        }
    }

    fn ledger(&self) -> &Ledger {
        self.book.ledger()
    }

    // The caller supplies runtime OS-seeded entropy, never request-derived randomness.
    #[cfg(test)]
    pub(crate) fn issue(
        &mut self,
        principal: PrincipalKey,
        now: Instant,
        entropy: &mut impl rand::CryptoRng,
    ) -> Result<Proof, Error> {
        self.issue_for(principal, Carrier::Rtc, now, entropy)
    }

    #[cfg(test)]
    pub(super) fn issue_for(
        &mut self,
        principal: PrincipalKey,
        carrier: Carrier,
        now: Instant,
        entropy: &mut impl rand::CryptoRng,
    ) -> Result<Proof, Error> {
        self.expire_principal(&principal, now);
        let record = self.ledger().record(&principal);
        if self.ledger().fresh() >= self.limits.fresh
            || record.is_some_and(|record| record.fresh_slots().iter().all(Option::is_some))
            || record.is_none() && self.ledger().records().len() >= self.limits.records
        {
            return Err(Error::Capacity);
        }
        let deadline = now.checked_add(FRESH_LIFETIME).ok_or(Error::Capacity)?;
        let proof = (0..4)
            .find_map(|_| {
                let mut bytes = [0; 32];
                entropy.fill_bytes(&mut bytes);
                let proof = Proof::Issued(bytes);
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
                http_binding: None,
                bootstrap: None,
                base,
                deadline,
            },
        )
    }

    #[cfg(test)]
    pub(super) fn issue_roomless(
        &mut self,
        principal: PrincipalKey,
        carrier: Carrier,
        now: Instant,
        entropy: &mut impl rand::CryptoRng,
    ) -> Result<Proof, Error> {
        if self.ledger().fresh() >= self.limits.fresh
            || self.ledger().records().len() >= self.limits.records
        {
            return Err(Error::Capacity);
        }
        let deadline = now.checked_add(FRESH_LIFETIME).ok_or(Error::Capacity)?;
        for _ in 0..4 {
            let mut bytes = [0; 32];
            entropy.fill_bytes(&mut bytes);
            let proof = Proof::Issued(bytes);
            let key = principal.clone().roomless(proof);
            if self.ledger().record(&key).is_some() {
                continue;
            }
            return self.issue_fresh(
                key,
                Fresh {
                    proof,
                    carrier,
                    http_binding: None,
                    bootstrap: None,
                    base: None,
                    deadline,
                },
            );
        }
        Err(Error::Capacity)
    }

    // Roomless requests do not share a presence or a replacement domain.
    pub(super) fn http_attempt(
        &mut self,
        principal: PrincipalKey,
        key: uuid::Uuid,
        binding: RequestBinding,
        now: Instant,
    ) -> Result<Ticket, Error> {
        let proof = Proof::Http(key);
        let principal = if principal.room.is_none() {
            principal.roomless(proof)
        } else {
            principal
        };
        self.expire_principal(&principal, now);
        let ticket = Ticket {
            principal: principal.clone(),
            proof,
            sequence: NonZeroU64::MIN,
        };
        let record = self.ledger().record(&principal);
        if let Some(record) = record {
            let retained = record
                .data
                .accepted
                .as_ref()
                .filter(|accepted| accepted.matches(&ticket))
                .map(|accepted| accepted.binding)
                .or_else(|| {
                    record
                        .data
                        .family
                        .as_ref()
                        .filter(|family| family.proof == proof)
                        .map(|family| family.binding)
                })
                .or_else(|| {
                    record
                        .fresh_slots()
                        .iter()
                        .flatten()
                        .find(|entry| entry.proof == proof)
                        .and_then(|entry| entry.http_binding)
                });
            if let Some(retained) = retained {
                return if retained == binding {
                    Ok(ticket)
                } else {
                    Err(Error::ChangedAttempt)
                };
            }
            if record.work(&ticket.key()).is_some() {
                return Err(Error::Replaced);
            }
        }
        if self.ledger().fresh() >= self.limits.fresh
            || record.is_some_and(|record| record.fresh_slots().iter().all(Option::is_some))
            || record.is_none() && self.ledger().records().len() >= self.limits.records
        {
            return Err(Error::Capacity);
        }
        let deadline = now.checked_add(FRESH_LIFETIME).ok_or(Error::Capacity)?;
        self.issue_fresh(
            principal,
            Fresh {
                proof,
                carrier: binding.1,
                http_binding: Some(binding),
                bootstrap: None,
                base: record.and_then(|record| record.data.generation),
                deadline,
            },
        )?;
        Ok(ticket)
    }

    fn issue_fresh(&mut self, principal: PrincipalKey, fresh: Fresh) -> Result<Proof, Error> {
        let proof = fresh.proof;
        if !self.book.issue(principal.clone(), fresh) {
            return Err(Error::Capacity);
        }
        self.reschedule(&principal);
        Ok(proof)
    }

    fn fresh_entry(&self, ticket: &Ticket) -> Option<(usize, &Fresh)> {
        self.ledger()
            .record(&ticket.principal)?
            .fresh_slots()
            .iter()
            .enumerate()
            .find_map(|(index, slot)| {
                slot.as_ref()
                    .filter(|fresh| fresh.proof == ticket.proof)
                    .map(|fresh| (index, fresh))
            })
    }

    pub(super) fn bootstrap_response(
        &self,
        ticket: &Ticket,
        now: Instant,
    ) -> Result<Option<ResultBytes>, Error> {
        let Some((_, fresh)) = self.fresh_entry(ticket) else {
            return Err(Error::ReplayUnavailable);
        };
        let Some(bootstrap) = &fresh.bootstrap else {
            return Ok(None);
        };
        match bootstrap.phase {
            BootstrapPhase::Cancelled => return Err(Error::ReplayUnavailable),
            BootstrapPhase::Pending => {
                if bootstrap.facts.deadline <= now {
                    return Err(Error::ReplayUnavailable);
                }
                let record = self
                    .ledger()
                    .record(&ticket.principal)
                    .ok_or(Error::UnknownProof)?;
                if fresh.base != record.data.generation {
                    return Err(Error::Replaced);
                }
            }
            BootstrapPhase::Claimed => {
                let work = self.work(ticket).ok_or(Error::ReplayUnavailable)?;
                if !(self.is_current(ticket) || work.pending() && self.selected(ticket)) {
                    return Err(Error::Replaced);
                }
            }
        }
        Ok(Some(bootstrap.response.clone()))
    }

    pub(super) fn store_bootstrap(
        &mut self,
        ticket: &Ticket,
        facts: QuicBootstrapFacts,
        bytes: Vec<u8>,
    ) -> Result<ResultBytes, Error> {
        if bytes.len() > MAX_RESULT_BYTES {
            return Err(Error::ResultTooLarge);
        }
        if self.quic_by_initial.contains_key(&facts.initial)
            || self.quic_by_resource.contains_key(&facts.connection)
        {
            return Err(Error::Capacity);
        }
        let (index, fresh) = self.fresh_entry(ticket).ok_or(Error::UnknownProof)?;
        if fresh.carrier != Carrier::Quic
            || fresh.bootstrap.is_some()
            || facts.deadline > fresh.deadline
        {
            return Err(Error::InvalidTransition);
        }
        let mut fresh = fresh.clone();
        let response = self.book.reserve_replay()?.finish(bytes);
        self.quic_by_initial.insert(facts.initial, ticket.clone());
        self.quic_by_resource
            .insert(facts.connection, ticket.clone());
        fresh.bootstrap = Some(Box::new(QuicBootstrap {
            facts,
            phase: BootstrapPhase::Pending,
            response: response.clone(),
        }));
        self.book.replace_fresh(ticket, index, fresh);
        Ok(response)
    }

    pub(super) fn pending_bootstrap_lease(
        &self,
        connection: ConnectionId,
        now: Instant,
    ) -> Option<&AuthorizationLease> {
        let ticket = self.quic_by_resource.get(&connection)?;
        let bootstrap = self.fresh_entry(ticket)?.1.bootstrap.as_ref()?;
        bootstrap.pending_at(now).then_some(&bootstrap.facts.lease)
    }

    pub(super) fn cancel_bootstrap(&mut self, connection: ConnectionId, now: Instant) -> bool {
        if self.pending_bootstrap_lease(connection, now).is_none() {
            return false;
        }
        let Some(ticket) = self.quic_by_resource.get(&connection).cloned() else {
            return false;
        };
        self.set_bootstrap_phase(&ticket, BootstrapPhase::Cancelled)
    }

    pub(super) fn bootstrap_deadline(&self, initial: InitialCid, now: Instant) -> Option<Instant> {
        let ticket = self.quic_by_initial.get(&initial)?;
        let bootstrap = self.fresh_entry(ticket)?.1.bootstrap.as_ref()?;
        bootstrap
            .pending_at(now)
            .then_some(bootstrap.facts.deadline)
    }

    pub(super) fn authenticate_bootstrap(
        &self,
        initial: InitialCid,
        secret_hash: [u8; 32],
        now: Instant,
    ) -> Result<(Ticket, RequestBinding, QuicBootstrapFacts), Error> {
        let ticket = self
            .quic_by_initial
            .get(&initial)
            .ok_or(Error::UnknownProof)?;
        let (_, fresh) = self.fresh_entry(ticket).ok_or(Error::UnknownProof)?;
        let bootstrap = fresh.bootstrap.as_ref().ok_or(Error::UnknownProof)?;
        if !bootstrap.pending_at(now)
            || !pulsebeam_agent_quic::transport::equal_ticket_digest(
                &secret_hash,
                &bootstrap.facts.secret_hash,
            )
        {
            return Err(Error::InvalidProof);
        }
        Ok((
            ticket.clone(),
            fresh.http_binding.ok_or(Error::InvalidTransition)?,
            bootstrap.facts.clone(),
        ))
    }

    pub(super) fn claim_bootstrap(&mut self, ticket: &Ticket) {
        if !self.set_bootstrap_phase(ticket, BootstrapPhase::Claimed) {
            pulsebeam_runtime::fatal!("materialization lost its bootstrap ticket");
        }
    }

    fn set_bootstrap_phase(&mut self, ticket: &Ticket, phase: BootstrapPhase) -> bool {
        let Some((index, fresh)) = self.fresh_entry(ticket) else {
            return false;
        };
        let mut fresh = fresh.clone();
        let Some(bootstrap) = &mut fresh.bootstrap else {
            return false;
        };
        if bootstrap.phase != BootstrapPhase::Pending {
            return false;
        }
        bootstrap.phase = phase;
        self.book.replace_fresh(ticket, index, fresh);
        true
    }

    fn work(&self, ticket: &Ticket) -> Option<&Work> {
        self.book.work(ticket)
    }

    #[cfg(test)]
    pub(super) fn can_continue(
        &mut self,
        principal: &PrincipalKey,
        proof: Proof,
        carrier: Carrier,
        now: Instant,
    ) -> bool {
        self.expire_principal(principal, now);
        self.ledger().record(principal).is_some_and(|record| {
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
        let record = self.ledger().record(principal).ok_or(Error::UnknownProof)?;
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
                    if let Some(_work) = self.work(&ticket).filter(|work| work.pending()) {
                        if family.retryable_materialization {
                            return Err(Error::QuiescencePending);
                        }
                        #[cfg(test)]
                        if matches!(proof, Proof::Issued(_)) && _work.waiters() >= MAX_WAITERS {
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
        } else {
            let fresh = record
                .fresh_slots()
                .iter()
                .flatten()
                .find(|fresh| fresh.proof == proof && fresh.base == record.data.generation);
            if fresh.is_some_and(|fresh| fresh.http_binding.is_some_and(|value| value != binding)) {
                return Err(Error::ChangedAttempt);
            }
            if fresh.is_none_or(|fresh| fresh.carrier != binding.1)
                || matches!(proof, Proof::Http(_)) && record.data.generation == Some(proof)
            {
                return Err(if record.data.generation.is_some() {
                    Error::Replaced
                } else {
                    Error::UnknownProof
                });
            }
        }
        if self.work(&ticket).is_some() {
            return Err(Error::QuiescencePending);
        }
        self.book.admission_bytes(&self.limits)?;
        Ok(Admission::Start(ticket))
    }

    pub(crate) fn reserve_binding(&mut self, principal: &PrincipalKey) -> Result<(), Error> {
        self.book.reserve_binding(principal)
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
                && !self.book.attach_waiter(ticket, MAX_WAITERS)
            {
                return Err(Error::Capacity);
            }
            return Ok(admission);
        };
        let record = self.ledger().record(principal).ok_or(Error::UnknownProof)?;
        let continuation = record
            .data
            .family
            .as_ref()
            .is_some_and(|family| family.proof == proof && !family.expired);
        let keep_fresh = std::array::from_fn(|index| {
            continuation
                || record
                    .fresh_slots()
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_some_and(|fresh| {
                        // Preserve the HTTP binding for the full request lifetime even
                        // if another attempt supersedes this key before it commits.
                        fresh.http_binding.is_some()
                    })
        });
        self.book.start(&ticket, keep_fresh, &self.limits)?;
        self.book.select(
            principal,
            (!continuation).then_some(proof),
            Family {
                proof,
                sequence,
                binding,
                retryable_materialization: false,
                idle: None,
                expired: false,
            },
        );
        self.reschedule(principal);
        Ok(Admission::Start(ticket))
    }

    pub(crate) fn retry_failed_materialization(&mut self, ticket: &Ticket) {
        if !self.work(ticket).is_some_and(Work::pending) {
            return;
        }
        if let Some(family) = self.book.family_mut(&ticket.principal)
            && family.proof == ticket.proof
            && family.sequence == ticket.sequence
        {
            family.retryable_materialization = true;
        }
    }

    pub(crate) fn detach_waiter(&mut self, ticket: &Ticket) {
        self.book.detach_waiter(ticket);
    }

    fn install_cut(
        &self,
        ticket: &Ticket,
        incarnation: Incarnation,
    ) -> install::InstallCut<AttemptId, Incarnation> {
        let record = self.ledger().record(&ticket.principal);
        let selected = record
            .and_then(|record| record.data.family.as_ref())
            .filter(|family| !family.expired)
            .map(|family| (family.proof, family.sequence));
        retirement::install_cut(record, self.book.ticket(&incarnation), ticket, selected)
    }

    pub(super) fn select_install<E>(
        &self,
        ticket: &Ticket,
        receipt: install::Applied<Incarnation>,
        superseded: E,
    ) -> Result<Option<install::Applied<Incarnation>>, E> {
        self.install_cut(ticket, receipt.target())
            .for_attempt(ticket.key(), receipt, superseded)
    }

    fn can_commit_install(&self, ticket: &Ticket, incarnation: Incarnation) -> bool {
        self.install_cut(ticket, incarnation)
            .ready(ticket.key(), incarnation)
    }

    pub(super) fn commit_install(
        &mut self,
        ticket: &Ticket,
        incarnation: Incarnation,
        bytes: Vec<u8>,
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
        self.commit_result(ticket, bytes, now)
    }

    fn commit_result(
        &mut self,
        ticket: &Ticket,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<(), Error> {
        self.expire_principal(&ticket.principal, now);
        let binding = self.family(ticket)?.binding;
        self.book.commit(ticket, binding, bytes, now)?;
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
        self.family(ticket)?;
        let principal = PrincipalKey::from_verified(authorization);
        let principal = if authorization.room_id.is_none() {
            principal.roomless(ticket.proof)
        } else {
            principal
        };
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
            proof: accepted.proof,
            sequence: accepted.sequence,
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
        self.family(ticket).is_ok()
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
            .filter(|(older, _)| **older != ticket.key())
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
        self.family(ticket)?;
        let pins = self
            .ledger()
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
            && let Some(family) = self.book.family_mut(principal)
        {
            family.idle = Some(now.checked_add(IDLE_LIFETIME).unwrap_or(now));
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

    fn family(&self, ticket: &Ticket) -> Result<&Family, Error> {
        let family = self
            .ledger()
            .record(&ticket.principal)
            .and_then(|record| record.data.family.as_ref())
            .ok_or(Error::UnknownProof)?;
        if family.proof != ticket.proof || family.sequence != ticket.sequence || family.expired {
            return Err(Error::Replaced);
        }
        Ok(family)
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
        let expired = record.fresh_slots().each_ref().map(|slot| {
            slot.as_ref()
                .filter(|fresh| fresh.deadline <= now)?
                .bootstrap
                .as_ref()
                .map(|bootstrap| (bootstrap.facts.initial, bootstrap.facts.connection))
        });
        for (initial, connection) in expired.into_iter().flatten() {
            self.quic_by_initial.remove(&initial);
            self.quic_by_resource.remove(&connection);
        }
        if keep.contains(&false) {
            self.book.expire_fresh(principal, keep);
        }
        self.book.expire_cache(principal, now);
        let family_expired = no_work
            && self.book.family_mut(principal).is_none_or(|family| {
                if family.idle.is_some_and(|deadline| deadline <= now) {
                    family.expired = true;
                    family.idle = None;
                }
                family.expired
            });
        if no_fresh && family_expired {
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
        self.book.set_deadline(principal, next);
    }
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
    fn superseded_http_keys_keep_their_original_binding_until_expiry() {
        let now = Instant::now();
        let principal = principal("alice");
        let binding = RequestBinding::for_native(b"original", "token").unwrap();
        let changed = RequestBinding::for_native(b"changed", "token").unwrap();
        let first_key = uuid::Uuid::from_u128(1);
        let second_key = uuid::Uuid::from_u128(2);
        let mut authority = Authority::default();
        let first = authority
            .http_attempt(principal.clone(), first_key, binding, now)
            .unwrap();
        assert_eq!(
            authority.begin(&principal, first.proof, first.sequence, binding, now),
            Ok(Admission::Start(first.clone())),
        );
        let second = authority
            .http_attempt(principal.clone(), second_key, binding, now)
            .unwrap();
        assert_eq!(
            authority.begin(&principal, second.proof, second.sequence, binding, now),
            Ok(Admission::Start(second)),
        );
        authority.retire(&first, now);
        assert_eq!(
            authority.http_attempt(principal.clone(), first_key, changed, now),
            Err(Error::ChangedAttempt),
        );
        assert_eq!(
            authority.preview(&principal, first.proof, first.sequence, binding, now),
            Err(Error::Replaced),
        );
        let expired = now + FRESH_LIFETIME;
        assert_eq!(
            authority.http_attempt(principal.clone(), first_key, changed, expired),
            Ok(first.clone()),
        );
        assert_eq!(
            authority.preview(&principal, first.proof, first.sequence, changed, expired),
            Ok(Admission::Start(first)),
        );
        check(&authority);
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
                        .work(&(accepted.proof, accepted.sequence))
                        .is_some_and(|work| !work.pending())
                );
                cached += accepted
                    .result
                    .as_ref()
                    .map_or(0, |result| result.bytes.len());
            }
            for (&(proof, sequence), work) in record.works() {
                let ticket = Ticket {
                    principal: principal.clone(),
                    proof,
                    sequence,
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
            transport: NodeTransportAddress::new(
                crate::route::TransportRoute::new(crate::id::ShardId::new(0), slot),
                1,
            ),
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
        assert_eq!(authority.ledger().in_flight(), 3);
        assert_eq!(authority.ledger().record(&alice).unwrap().pins(), 3);
        assert_eq!(authority.ledger().record(&bob).unwrap().pins(), 0);
        check(&authority);

        authority.retry_failed_materialization(&third);
        assert_eq!(
            authority.begin(&alice, next, sequence(1), rtc_binding(1), now),
            Err(Error::QuiescencePending)
        );
        authority.detach_waiter(&third);
        authority.retire(&third, now);
        authority.retire(&third, now);
        assert_eq!(authority.ledger().record(&alice).unwrap().pins(), 2);
        assert!(authority.work(&first).is_some() && authority.work(&second).is_some());
        check(&authority);

        let later = now + FRESH_LIFETIME;
        assert_eq!(authority.expire(later, 0), 0);
        assert_eq!(authority.ledger().fresh(), 1);
        assert_eq!(authority.expire(later, 1), 1);
        assert_eq!(authority.ledger().fresh(), 0);
        assert_eq!(
            authority.begin(&bob, fresh_b, sequence(1), rtc_binding(1), later),
            Err(Error::UnknownProof)
        );
        assert_eq!(authority.ledger().record(&alice).unwrap().pins(), 2);
        assert_eq!(authority.ledger().in_flight(), 2);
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
        let old = incarnation(&principal, 1);
        let attach = |authority: &mut Authority, incarnation| {
            authority.reserve_binding(&principal).unwrap();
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
        assert_eq!(
            authority.preview(&principal, proof, sequence(1), rtc_binding(1), now),
            Err(Error::QuiescencePending)
        );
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
        assert_eq!(
            authority.begin(&principal, proof, sequence(1), rtc_binding(2), now),
            Err(Error::ChangedAttempt)
        );
        assert_eq!(start(&mut authority, &principal, proof, 1, now), ticket);
        let current = incarnation(&principal, 2);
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
        let due = now + RESULT_LIFETIME;
        assert!(!authority.finish_retirement(&ticket, old, true, due));
        assert!(
            authority.has_incarnation(current),
            "old cutoff cannot retire the retried incarnation"
        );
        check_result_credit(&authority, b"answer".len(), b"answer".len());
        check(&authority);
        assert!(authority.finish_retirement(&ticket, current, true, due));
        check_result_credit(&authority, 0, 0);
        assert_eq!(
            authority.begin(&principal, proof, sequence(1), rtc_binding(1), due),
            Err(Error::ReplayUnavailable)
        );
        check(&authority);
    }

    #[test]
    fn failed_submit_can_cancel_unsubmitted_and_retry_without_losing_the_replacement_reservation() {
        let mut authority = Authority::default();
        let mut entropy = StdRng::seed_from_u64(43);
        let alice = principal("alice");
        let authorization = authorization(&alice);
        let now = Instant::now();
        let proof = authority.issue(alice.clone(), now, &mut entropy).unwrap();
        let old = start(&mut authority, &alice, proof, 1, now);
        let old_incarnation = incarnation(&alice, 1);
        authority
            .bind(&old, &authorization, old_incarnation)
            .unwrap();
        authority.submit(old_incarnation).unwrap();
        let next = start(&mut authority, &alice, proof, 2, now);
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
        assert_eq!(start(&mut authority, &alice, proof, 2, now), next);
        // Change only the transport epoch. Neither the ticket nor the route
        // alone can distinguish a late cutoff from this retried binding.
        let replacement = Incarnation {
            transport: NodeTransportAddress::new(
                crate::route::TransportRoute::new(crate::id::ShardId::new(0), 2),
                2,
            ),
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
            authority.commit_install(&next, rejected, Vec::new(), now),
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
        let mut entropy = StdRng::seed_from_u64(44);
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
            let proof = authority
                .issue(principal.clone(), at, &mut entropy)
                .unwrap();
            let ticket = start(&mut authority, &principal, proof, 1, at);
            authority.commit(&ticket, payload.to_vec(), at).unwrap();
            check(&authority);
        }
        let roomless = PrincipalKey {
            room: None,
            ..principal("carol")
        };
        let proof = authority
            .issue_roomless(roomless.clone(), Carrier::Rtc, now, &mut entropy)
            .unwrap();
        let principal = roomless.roomless(proof);
        let ticket = start(&mut authority, &principal, proof, 1, now);
        assert!(authority.can_continue(&principal, proof, Carrier::Rtc, now));
        assert!(!authority.can_continue(&principal, proof, Carrier::Quic, now));
        let incarnation = incarnation(&principal, 3);
        authority
            .bind(&ticket, &authorization(&principal), incarnation)
            .unwrap();
        authority.submit(incarnation).unwrap();
        authority.queue_retirement(incarnation);
        authority.start_retirement(&ticket);
        assert!(!authority.finish_retirement(&ticket, incarnation, false, now));
        let due = now + RESULT_LIFETIME + Duration::from_secs(1);
        let all = MAX_RESULT_BYTES + b"first".len() + b"second image".len();
        assert_eq!(authority.expire(due, 0), 0);
        check_result_credit(&authority, all, all);
        assert_eq!(authority.expire(due, 1), 1);
        let remaining = MAX_RESULT_BYTES + b"second image".len();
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
        assert!(authority.ledger().records().is_empty());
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
        let (used, available) = authority.book.result_credit();
        assert_eq!(used, pending_and_cached);
        assert_eq!(
            available,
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
        assert!(authority.work(&ticket).unwrap().data.has_reservation());

        authority
            .commit(&ticket, vec![0; MAX_RESULT_BYTES], now)
            .unwrap();
        assert!(!authority.work(&ticket).unwrap().data.has_reservation());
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
        assert_eq!(authority.ledger().records().len(), 1);
        let old = start(&mut authority, &alice, a, 1, now);
        check_result_credit(&authority, MAX_RESULT_BYTES, MAX_RESULT_BYTES);
        let b = authority.issue(bob.clone(), now, &mut entropy).unwrap();
        assert_eq!(
            authority.begin(&bob, b, sequence(1), rtc_binding(1), now),
            Err(Error::Capacity)
        );
        assert_eq!(authority.ledger().records()[&bob].data.generation, None);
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
        assert_eq!(authority.ledger().records()[&bob].data.generation, None);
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
