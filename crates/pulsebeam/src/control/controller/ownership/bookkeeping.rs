use super::{
    Accepted, AttemptId, ConnectionId, EndpointKey, Error, Fresh, Incarnation, Instant, Ledger,
    Limits, MAX_RESULT_BYTES, PrincipalKey, RESULT_LIFETIME, RecordData, RequestBinding,
    RetirementCompletion, Selection, Ticket, Work, admission_credit,
    physical_index::{Edit, Effect, Indexes, Phase, Removal, Slot},
    result::{
        CachedResult, ResultBudget, ResultReservation,
        credit::{self, Change as Charge},
    },
    ticket_ledger::{Change, Outcome, retirement::PhysicalWork},
};

pub(super) struct Resources {
    result_reservation: Option<ResultReservation>,
    retiring_claim: Option<(EndpointKey, ConnectionId)>,
}

pub(super) type WorkData = PhysicalWork<Incarnation, Resources>;

#[cfg(test)]
impl WorkData {
    pub(super) fn has_reservation(&self) -> bool {
        self.resources.result_reservation.is_some()
    }
}

// The ticket ledger is read-only outside this adapter. In particular, no raw
// Cancel, replacement of a physical slot, or take of a cached result can bypass
// the checked physical and byte transitions.
pub(super) struct Bookkeeping {
    ledger: Ledger,
    indexes: Indexes<Ticket, Incarnation>,
    result_budget: ResultBudget,
    result_bytes: usize,
}

impl Bookkeeping {
    pub(super) fn new(result_limit: usize) -> Self {
        Self {
            ledger: Ledger::new(),
            indexes: Indexes::new(),
            result_budget: ResultBudget::new(result_limit),
            result_bytes: 0,
        }
    }

    pub(super) fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub(super) fn work(&self, ticket: &Ticket) -> Option<&Work> {
        self.ledger.record(&ticket.principal)?.work(&ticket.key)
    }

    fn apply(
        &mut self,
        ticket: &Ticket,
        change: Change<AttemptId, Fresh, RecordData, WorkData>,
    ) -> Outcome<WorkData> {
        self.ledger.apply(ticket.principal.clone(), change)
    }

    pub(super) fn remember(&mut self, principal: PrincipalKey, fresh: Fresh) -> bool {
        matches!(
            self.ledger
                .apply(principal, Change::Remember(fresh, RecordData::default())),
            Outcome::Applied
        )
    }

    pub(super) fn reserve_result(&self, limits: &Limits) -> Result<ResultReservation, Error> {
        self.admission_bytes(limits, self.result_budget.available_permits())?;
        self.result_budget.reserve()
    }

    fn admission_bytes(&self, limits: &Limits, permits: usize) -> Result<usize, Error> {
        admission_credit::admission_credit(
            self.result_bytes,
            limits.result_bytes,
            self.ledger.in_flight(),
            limits.in_flight,
            permits,
        )
        .ok_or(Error::Capacity)
    }

    pub(super) fn start(
        &mut self,
        ticket: &Ticket,
        limits: &Limits,
        reservation: ResultReservation,
    ) -> Result<(), Error> {
        let approved = self.admission_bytes(limits, reservation.capacity())?;
        if !self.ledger.reserve_work(&ticket.principal) {
            return Err(Error::Capacity);
        }
        self.indexes.try_reserve().map_err(|_| Error::Capacity)?;
        let before = self.ledger.in_flight();
        if !matches!(
            self.apply(
                ticket,
                Change::Start {
                    key: ticket.key,
                    data: WorkData {
                        slot: Slot::empty(),
                        resources: Resources {
                            result_reservation: Some(reservation),
                            retiring_claim: None,
                        },
                    },
                }
            ),
            Outcome::Applied
        ) {
            return Err(Error::Capacity);
        }
        self.reconcile(before, Charge::Start(approved));
        Ok(())
    }

    pub(super) fn commit(
        &mut self,
        ticket: &Ticket,
        binding: RequestBinding,
        image: super::Image,
        now: Instant,
    ) -> Result<(), Error> {
        let record = self
            .ledger
            .record(&ticket.principal)
            .ok_or(Error::Replaced)?;
        if !record.work(&ticket.key).is_some_and(|work| {
            work.pending()
                && work
                    .data
                    .physical()
                    .is_none_or(|physical| matches!(physical.phase, Phase::Live))
        }) {
            return Err(Error::InvalidTransition);
        }
        if record.pins() != 1 || record.data.accepted.is_some() {
            return Err(Error::QuiescencePending);
        }
        if image.as_ref().len() > super::MAX_IMAGE_BYTES {
            return Err(Error::ResultTooLarge);
        }
        let deadline = now.checked_add(RESULT_LIFETIME).ok_or(Error::Capacity)?;
        let reservation = self
            .ledger
            .work_data_mut(&ticket.principal, &ticket.key)
            .and_then(|work| work.resources.result_reservation.take())
            .ok_or(Error::InvalidTransition)?;
        let before = self.ledger.in_flight();
        if !matches!(
            self.apply(ticket, Change::Commit(ticket.key)),
            Outcome::Applied
        ) {
            pulsebeam_runtime::fatal!("ownership commit lost pending ledger work");
        }
        let bytes = reservation.finish(image);
        let size = bytes.charge();
        self.record_mut(&ticket.principal).accepted = Some(Accepted {
            key: ticket.key,
            binding,
            result: Some(CachedResult { bytes, deadline }),
            withdrawn: false,
        });
        self.reconcile(before, Charge::Commit(size));
        Ok(())
    }

    pub(super) fn ticket(&self, incarnation: &Incarnation) -> Option<&Ticket> {
        self.indexes.ticket(incarnation)
    }

    pub(super) fn bind(&mut self, ticket: &Ticket, incarnation: Incarnation) -> Result<(), Error> {
        if self.ticket(&incarnation).is_some()
            || !self
                .work(ticket)
                .is_some_and(|work| work.pending() && work.data.physical().is_none())
        {
            return Err(Error::InvalidTransition);
        }
        self.indexes.try_reserve().map_err(|_| Error::Capacity)?;
        if !self.edit_physical(ticket, Edit::Bind(incarnation)) {
            pulsebeam_runtime::fatal!("ownership bind changed without a transition");
        }
        Ok(())
    }

    pub(super) fn next_retirement(&self) -> Option<(Ticket, Incarnation)> {
        let ticket = self.indexes.next()?;
        let Some(physical) = self.work(ticket).and_then(|work| work.data.physical()) else {
            pulsebeam_runtime::fatal!("ownership retirement index lost its work");
        };
        Some((ticket.clone(), physical.incarnation))
    }

    pub(super) fn edit_physical(&mut self, ticket: &Ticket, edit: Edit<Incarnation>) -> bool {
        let Some(work) = self.ledger.work_data_mut(&ticket.principal, &ticket.key) else {
            return false;
        };
        match self.indexes.edit(ticket.clone(), &mut work.slot, edit) {
            Effect::Refused => false,
            Effect::Updated => true,
            Effect::Removed(removal) => {
                self.remove(removal);
                true
            }
        }
    }

    fn remove(&mut self, removal: Removal<Ticket>) {
        let ticket = removal.into_ticket();
        let before = self.ledger.in_flight();
        let Outcome::Removed(work) = self.apply(&ticket, Change::Cancel(ticket.key)) else {
            pulsebeam_runtime::fatal!("ownership physical removal lost its ledger work");
        };
        self.release_removed(&ticket, before, work);
    }

    pub(super) fn finish_retirement(
        &mut self,
        completion: &RetirementCompletion,
    ) -> Option<Incarnation> {
        let before = self.ledger.in_flight();
        let work = completion.finish_retirement(&mut self.ledger, &mut self.indexes)?;
        self.release_removed(&completion.ticket, before, work);
        Some(completion.incarnation)
    }

    fn release_removed(&mut self, ticket: &Ticket, before: usize, work: Work) {
        let record = self.record_mut(&ticket.principal);
        let cached = if record
            .accepted
            .as_ref()
            .is_some_and(|accepted| accepted.matches(ticket))
        {
            record
                .accepted
                .take()
                .and_then(|accepted| accepted.result)
                .map_or(0, |result| result.bytes.charge())
        } else {
            0
        };
        self.reconcile(
            before,
            Charge::Release {
                pending: work.pending(),
                cached,
            },
        );
    }

    pub(super) fn withdraw(
        &mut self,
        incarnation: Incarnation,
        claim: Option<(EndpointKey, ConnectionId)>,
    ) {
        let Some(ticket) = self.indexes.ticket(&incarnation) else {
            return;
        };
        if let Some(work) = self.ledger.work_data_mut(&ticket.principal, &ticket.key)
            && work
                .physical()
                .is_some_and(|physical| !matches!(physical.phase, Phase::Bound))
            && work.resources.retiring_claim.is_none()
        {
            work.resources.retiring_claim = claim;
        }
        if let Some(accepted) = self
            .ledger
            .record_data_mut(&ticket.principal)
            .and_then(|record| record.accepted.as_mut())
            && accepted.matches(ticket)
        {
            accepted.withdrawn = true;
        }
    }

    pub(super) fn retiring_claims(&self) -> impl Iterator<Item = (EndpointKey, ConnectionId)> + '_ {
        self.indexes
            .tickets()
            .filter_map(|ticket| self.work(ticket)?.data.resources.retiring_claim)
    }

    pub(super) fn expire_fresh(
        &mut self,
        principal: &PrincipalKey,
        keep: [bool; super::ticket_ledger::FRESH_PER_PRINCIPAL],
    ) {
        self.ledger.apply(principal.clone(), Change::Expire(keep));
    }

    pub(super) fn expire_cache(&mut self, principal: &PrincipalKey, now: Instant) {
        if let Some(accepted) = self.record_mut(principal).accepted.as_mut()
            && accepted
                .result
                .as_ref()
                .is_some_and(|result| result.deadline <= now)
            && let Some(result) = accepted.result.take()
        {
            let before = self.ledger.in_flight();
            self.reconcile(
                before,
                Charge::Release {
                    pending: false,
                    cached: result.bytes.charge(),
                },
            );
        }
    }

    pub(super) fn remove_empty(&mut self, principal: &PrincipalKey) {
        if self.record_mut(principal).accepted.is_some()
            || !matches!(
                self.ledger.apply(principal.clone(), Change::RemoveEmpty),
                Outcome::Applied,
            )
        {
            pulsebeam_runtime::fatal!("ownership expiry could not remove its empty ledger record");
        }
    }

    fn record_mut(&mut self, principal: &PrincipalKey) -> &mut RecordData {
        let Some(record) = self.ledger.record_data_mut(principal) else {
            pulsebeam_runtime::fatal!("ownership transition lost its ledger record");
        };
        record
    }

    pub(super) fn selection_mut(&mut self, principal: &PrincipalKey) -> Option<&mut Selection> {
        self.ledger.record_data_mut(principal)?.selection.as_mut()
    }

    pub(super) fn expire_selection(&mut self, principal: &PrincipalKey, now: Instant) -> bool {
        let record = self.record_mut(principal);
        if record
            .selection
            .as_ref()
            .and_then(|selection| selection.idle)
            .is_some_and(|deadline| deadline <= now)
        {
            record.selection = None;
        }
        record.selection.is_none()
    }

    pub(super) fn select(
        &mut self,
        principal: &PrincipalKey,
        generation: u64,
        selection: Selection,
    ) {
        let record = self.record_mut(principal);
        record.generation = generation;
        record.selection = Some(selection);
    }

    pub(super) fn set_deadline(&mut self, principal: &PrincipalKey, next: Option<Instant>) {
        self.record_mut(principal).deadline = next;
    }

    fn reconcile(&mut self, before: usize, change: Charge) {
        let Some(bytes) = credit::reconcile(
            self.result_bytes,
            MAX_RESULT_BYTES,
            before,
            self.ledger.in_flight(),
            change,
        ) else {
            pulsebeam_runtime::fatal!(
                "ownership result charge disagrees with the ticket transition"
            );
        };
        self.result_bytes = bytes;
    }

    #[cfg(test)]
    pub(super) fn result_credit(&self) -> (usize, usize) {
        (self.result_bytes, self.result_budget.available_permits())
    }

    #[cfg(test)]
    pub(super) fn indices(
        &self,
    ) -> (
        &std::collections::HashMap<Incarnation, Ticket>,
        &std::collections::BTreeSet<Ticket>,
    ) {
        self.indexes.views()
    }
}
