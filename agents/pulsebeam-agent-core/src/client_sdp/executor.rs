use alloc::{collections::VecDeque, string::String, vec::Vec};

use super::{Allocation, ApplyOutcome, Bindings, Candidate, CandidateId, Context, Error};
use crate::OperationId;

const MAX_PENDING: usize = 32;
const MAX_RETAINED_BYTES: usize = 2 * super::MAX_SDP_BYTES;

enum Request {
    Allocate(Vec<Allocation>),
    Retire(Vec<String>),
}

struct Work {
    operation: OperationId,
    request: Request,
    bytes: usize,
}

impl Request {
    fn retained_bytes(&self) -> Result<usize, Error> {
        let backing = match self {
            Self::Allocate(allocations) => allocations
                .capacity()
                .saturating_mul(size_of::<Allocation>()),
            Self::Retire(mids) => mids.capacity().saturating_mul(size_of::<String>()),
        };
        let mut bytes = size_of::<Work>().saturating_add(backing);
        if bytes > MAX_RETAINED_BYTES {
            return Err(Error::Capacity);
        }
        match self {
            Self::Allocate(allocations) => {
                for allocation in allocations {
                    if let crate::MediaSlot::LocalAudio(name) | crate::MediaSlot::LocalVideo(name) =
                        &allocation.slot
                    {
                        bytes = bytes.saturating_add(name.capacity());
                    }
                    if let Some(format) = &allocation.format {
                        bytes =
                            bytes
                                .saturating_add(format.mime_type.capacity())
                                .saturating_add(format.parameters.capacity().saturating_mul(
                                    size_of::<pulsebeam_proto::state::CodecParameter>(),
                                ));
                        for parameter in &format.parameters {
                            bytes = bytes
                                .saturating_add(parameter.name.capacity())
                                .saturating_add(parameter.value.capacity());
                        }
                    }
                }
            }
            Self::Retire(mids) => {
                for mid in mids {
                    bytes = bytes.saturating_add(mid.capacity());
                }
            }
        }
        if bytes > MAX_RETAINED_BYTES {
            return Err(Error::Capacity);
        }
        Ok(bytes)
    }

    fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Retire(mids) => {
                if mids.is_empty()
                    || mids.iter().any(|mid| !super::sdp::token(mid))
                    || mids.iter().collect::<super::BTreeSet<_>>().len() != mids.len()
                {
                    return Err(Error::Identifier);
                }
            }
            Self::Allocate(allocations) => {
                if allocations.is_empty()
                    || allocations
                        .iter()
                        .map(|allocation| &allocation.slot)
                        .collect::<super::BTreeSet<_>>()
                        .len()
                        != allocations.len()
                {
                    return Err(Error::Identifier);
                }
                for allocation in allocations {
                    allocation.validate()?;
                }
            }
        }
        Ok(())
    }
}

struct Running {
    work: Work,
    candidate: Option<CandidateId>,
    cancelled: bool,
}

/// Per-peer execution bookkeeping, not resource or signaling policy.
/// Hosts supply actual descriptions and report actual platform application.
pub struct Executor {
    context: Context,
    pending: VecDeque<Work>,
    running: Option<Running>,
    latest: Option<OperationId>,
    retained_bytes: usize,
}

impl Executor {
    pub fn new(context: Context) -> Self {
        Self {
            context,
            pending: VecDeque::new(),
            running: None,
            latest: None,
            retained_bytes: 0,
        }
    }

    pub fn context_mut(&mut self) -> &mut Context {
        &mut self.context
    }

    pub fn enqueue_retirement(
        &mut self,
        operation: OperationId,
        mids: Vec<String>,
    ) -> Result<(), Error> {
        self.enqueue_work(operation, Request::Retire(mids))
    }

    pub fn enqueue_allocation(
        &mut self,
        operation: OperationId,
        allocations: Vec<Allocation>,
    ) -> Result<(), Error> {
        self.enqueue_work(operation, Request::Allocate(allocations))
    }

    fn enqueue_work(&mut self, operation: OperationId, request: Request) -> Result<(), Error> {
        let bytes = request.retained_bytes();
        if bytes.is_ok() {
            request.validate()?;
        }
        if self.latest.is_some_and(|latest| operation <= latest) {
            return Err(Error::CandidateState);
        }
        self.latest = Some(operation);
        if self
            .pending
            .len()
            .saturating_add(usize::from(self.running.is_some()))
            >= MAX_PENDING
        {
            return Err(Error::Capacity);
        }
        // Keep operation ordering even when backing admission fails.
        let bytes = bytes?;
        if bytes > MAX_RETAINED_BYTES.saturating_sub(self.retained_bytes) {
            return Err(Error::Capacity);
        }
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        self.pending.push_back(Work {
            operation,
            request,
            bytes,
        });
        Ok(())
    }

    pub fn retirement_targets(&self, operation: OperationId) -> Result<&[String], Error> {
        let running = self
            .running
            .as_ref()
            .filter(|running| running.work.operation == operation && !running.cancelled)
            .ok_or(Error::CandidateState)?;
        match &running.work.request {
            Request::Allocate(_) => Ok(&[]),
            Request::Retire(mids) => {
                self.context.validate_retirements(mids)?;
                Ok(mids)
            }
        }
    }

    pub fn allocation_targets(&self, operation: OperationId) -> Result<&[Allocation], Error> {
        let running = self
            .running
            .as_ref()
            .filter(|running| running.work.operation == operation && !running.cancelled)
            .ok_or(Error::CandidateState)?;
        match &running.work.request {
            Request::Allocate(allocations) => {
                self.context.validate_allocations(allocations)?;
                Ok(allocations)
            }
            Request::Retire(_) => Ok(&[]),
        }
    }

    pub fn ready(&self) -> bool {
        self.running.is_none() && !self.pending.is_empty()
    }

    pub fn operation(&self) -> Option<OperationId> {
        self.running.as_ref().map(|running| running.work.operation)
    }

    pub fn start(&mut self) -> Option<OperationId> {
        if self.running.is_some() {
            return None;
        }
        let work = self.pending.pop_front()?;
        let operation = work.operation;
        self.running = Some(Running {
            work,
            candidate: None,
            cancelled: false,
        });
        Some(operation)
    }

    /// True means a queued operation was removed and can complete immediately.
    /// An in-flight operation instead waits for its real platform outcome.
    pub fn cancel(&mut self, operation: OperationId) -> bool {
        if let Some(running) = &mut self.running
            && running.work.operation == operation
        {
            running.cancelled = true;
            return false;
        }
        if let Some(index) = self
            .pending
            .iter()
            .position(|work| work.operation == operation)
            && let Some(work) = self.pending.remove(index)
        {
            self.retained_bytes = self.retained_bytes.saturating_sub(work.bytes);
            return true;
        }
        false
    }

    /// Establish sender identities in the offer before the host applies it.
    /// Declaration still requires the normal applied prepare/finish boundary.
    pub fn prepare_local_offer(
        &mut self,
        operation: OperationId,
        offer: &str,
    ) -> Result<String, Error> {
        if !self.running.as_ref().is_some_and(|running| {
            running.work.operation == operation && running.candidate.is_none()
        }) {
            return Err(Error::CandidateState);
        }
        self.context.prepare_local_offer(offer)
    }

    pub fn answer(
        &mut self,
        operation: OperationId,
        offer: &str,
        slots: &[crate::SlotBinding],
        abandoned: Option<&[String]>,
        mut sender_modes: impl FnMut(&str) -> Result<Vec<Option<String>>, Error>,
    ) -> Result<String, Error> {
        if let Some(stopped) = abandoned {
            return self
                .prepare_abandoned_allocation(operation, offer, stopped)
                .map(Candidate::into_answer);
        }
        let mut candidate = self.prepare(operation, offer, slots)?;
        for index in 0..candidate.bindings().publications.len() {
            let mid = candidate
                .bindings()
                .publications
                .get(index)
                .ok_or(Error::CandidateState)?
                .mid
                .clone();
            let modes = sender_modes(&mid)?;
            self.context
                .prepare_sender_modes(&mut candidate, &mid, &modes)?;
        }
        Ok(candidate.into_answer())
    }

    pub(super) fn prepare(
        &mut self,
        operation: OperationId,
        offer: &str,
        slots: &[crate::SlotBinding],
    ) -> Result<Candidate, Error> {
        let running = self
            .running
            .as_mut()
            .filter(|running| running.work.operation == operation && running.candidate.is_none())
            .ok_or(Error::CandidateState)?;
        let candidate = match &running.work.request {
            Request::Allocate(allocations) => {
                self.context.prepare_allocation(offer, allocations, slots)?
            }
            Request::Retire(mids) if slots.is_empty() => {
                self.context.prepare_retirement(offer, mids)?
            }
            Request::Retire(_) => return Err(Error::CandidateState),
        };
        running.candidate = Some(candidate.id());
        Ok(candidate)
    }

    pub(super) fn prepare_abandoned_allocation(
        &mut self,
        operation: OperationId,
        actual_offer: &str,
        stopped_mids: &[String],
    ) -> Result<Candidate, Error> {
        let running = self
            .running
            .as_mut()
            .filter(|running| running.work.operation == operation)
            .ok_or(Error::CandidateState)?;
        if !matches!(&running.work.request, Request::Allocate(_)) {
            return Err(Error::CandidateState);
        }
        if let Some(candidate) = running.candidate.take() {
            self.context.finish(candidate, ApplyOutcome::NotApplied)?;
        }
        running.cancelled = true;
        let candidate = self
            .context
            .prepare_abandoned_allocation(actual_offer, stopped_mids)?;
        running.candidate = Some(candidate.id());
        Ok(candidate)
    }

    /// Commit the physical outcome before releasing stopped host objects.
    /// A cleanup failure cannot roll back an applied description.
    pub fn complete(
        &mut self,
        operation: OperationId,
        applied: bool,
        cleanup: impl FnOnce(&Context) -> Result<(), Error>,
    ) -> (ApplyOutcome, Result<Bindings, Error>) {
        let finished = self.finish(operation, applied);
        let outcome = match &finished {
            Ok(outcome) => *outcome,
            Err(_) if applied => ApplyOutcome::AppliedButCancelled,
            Err(_) => ApplyOutcome::NotApplied,
        };
        let cleaned = cleanup(&self.context);
        let preparation = finished.and_then(|outcome| {
            cleaned?;
            if outcome != ApplyOutcome::Applied {
                return Err(Error::CandidateState);
            }
            self.context
                .bindings()
                .filter(|bindings| bindings.publications.iter().all(super::Binding::complete))
                .cloned()
                .ok_or(Error::CandidateState)
        });
        (outcome, preparation)
    }

    pub(super) fn finish(
        &mut self,
        operation: OperationId,
        applied: bool,
    ) -> Result<ApplyOutcome, Error> {
        let running = self
            .running
            .as_ref()
            .filter(|running| running.work.operation == operation)
            .ok_or(Error::CandidateState)?;
        let outcome = match (applied, running.cancelled) {
            (false, _) => ApplyOutcome::NotApplied,
            (true, false) => ApplyOutcome::Applied,
            (true, true) => ApplyOutcome::AppliedButCancelled,
        };
        if let Some(candidate) = running.candidate {
            self.context.finish(candidate, outcome)?;
        } else if applied {
            return Err(Error::CandidateState);
        }
        self.retained_bytes = self.retained_bytes.saturating_sub(running.work.bytes);
        self.running = None;
        Ok(outcome)
    }
}
