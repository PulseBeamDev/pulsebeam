use super::super::install::InstallCut;
#[allow(
    unused_imports,
    reason = "physical phases are used in the erased contract"
)]
use super::super::physical_index::Phase;
use super::super::physical_index::{Edit, Effect, Indexes, Physical, Slot};
use super::*;

verus! {

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Ticket<P, F, S> {
    pub principal: P,
    pub proof: F,
    pub sequence: S,
}

impl<P, F: Copy, S: Copy> Ticket<P, F, S> {
    pub(crate) fn key(&self) -> (key: (F, S))
        ensures key == (self.proof, self.sequence),
    {
        (self.proof, self.sequence)
    }
}

pub(crate) struct PhysicalWork<I, D> {
    pub(crate) slot: Slot<I>,
    pub(crate) resources: D,
}

impl<I: Copy, D> PhysicalWork<I, D> {
    pub(crate) fn physical(&self) -> (state: Option<Physical<I>>)
        ensures state == self.slot.state(),
    {
        self.slot.physical()
    }
}

#[derive(Debug)]
pub(crate) struct Completion<P, F, S, I> {
    pub(crate) ticket: Ticket<P, F, S>,
    pub(crate) incarnation: I,
    pub(crate) generation: u64,
    success: bool,
}

impl<P, F, S, I> Completion<P, F, S, I> {
    pub(crate) fn new(ticket: Ticket<P, F, S>, incarnation: I, generation: u64, success: bool) -> (completion: Self)
        ensures completion.ticket == ticket, completion.incarnation == incarnation,
            completion.generation == generation, completion.success == success,
    {
        Self { ticket, incarnation, generation, success }
    }
}

spec fn work_slot<K: Eq + Hash + Copy, F, R, I, D>(record: Record<K, F, R, PhysicalWork<I, D>>, key: K) -> Option<Physical<I>> {
    if record.work_image().contains_key(key) { record.work_image()[key].data.slot.state() } else { None }
}

type InstallRecord<F, S, A, R, I, D> = Record<(F, S), A, R, PhysicalWork<I, D>>;

pub(crate) fn install_cut<P, F, S, A, R, I, D>(
    record: Option<&InstallRecord<F, S, A, R, I, D>>,
    indexed: Option<&Ticket<P, F, S>>,
    ticket: &Ticket<P, F, S>,
    selected: Option<(F, S)>,
) -> (cut: InstallCut<(F, S), I>)
    where P: Eq, F: Eq + Hash + Copy, S: Eq + Hash + Copy, I: Copy,
    requires lawful::<(F, S)>(), vstd::laws_eq::obeys_concrete_eq::<P>(),
        record is Some ==> record->Some_0.wf(),
    ensures
        cut.selected == selected,
        cut.indexed == match indexed {
            Some(t) if t.principal == ticket.principal => Some((t.proof, t.sequence)),
            _ => None,
        },
        cut.pins == if record is Some { record->Some_0.work_image().len() } else { 0 },
        cut.pending == {
            let key = (ticket.proof, ticket.sequence);
            if record is Some && record->Some_0.work_image().contains_key(key)
                && record->Some_0.work_image()[key].pending {
                work_slot(*record->Some_0, key)
            } else { None }
        },
{
    proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
    let indexed = match indexed {
        Some(t) if t.principal == ticket.principal => Some(t.key()),
        _ => None,
    };
    let Some(record) = record else {
        return InstallCut { selected, indexed, pins: 0, pending: None };
    };
    let pending = match record.work(&ticket.key()) {
        Some(work) if work.pending() => work.data.physical(),
        _ => None,
    };
    InstallCut { selected, indexed, pins: record.pins(), pending }
}

spec fn exact_finish<I>(slot: Option<Physical<I>>, incarnation: I) -> bool {
    slot is Some && slot->Some_0.phase is InFlight && slot->Some_0.incarnation == incarnation
}

impl<P, F, S, I> Completion<P, F, S, I> {
    pub(crate) fn finish_retirement<A, R, D>(
        &self,
        ledger: &mut Ledger<P, (F, S), A, R, PhysicalWork<I, D>>,
        indexes: &mut Indexes<Ticket<P, F, S>, I>,
    ) -> (removed: Option<Work<PhysicalWork<I, D>>>)
        where P: Eq + Hash + Clone, F: Eq + Hash + Copy, S: Eq + Hash + Copy,
            Ticket<P, F, S>: Ord, I: Eq + Hash + Copy,
        requires
            lawful::<P>(), lawful::<(F, S)>(), lawful::<I>(),
            vstd::laws_cmp::obeys_cmp::<Ticket<P, F, S>>(),
            vstd::laws_cmp::obeys_cmp_concrete_eq::<Ticket<P, F, S>>(),
            vstd::pervasive::obeys_clone_eq::<P>(),
            old(ledger).valid(), old(indexes).valid(),
            {
                let prior = old(ledger).image();
                let principal = self.ticket.principal;
                let key = (self.ticket.proof, self.ticket.sequence);
                let slot = if prior.contains_key(principal) { work_slot(prior[principal], key) } else { None };
                slot == old(indexes).physicals().get(self.ticket)
            },
        ensures
            final(ledger).valid(), final(indexes).valid(),
            final(ledger).fresh_credit() == old(ledger).fresh_credit(),
            final(ledger).image().remove(self.ticket.principal) == old(ledger).image().remove(self.ticket.principal),
            {
                let p = self.ticket.principal;
                let key = (self.ticket.proof, self.ticket.sequence);
                let before = old(ledger).image();
                let after = final(ledger).image();
                let prior = if before.contains_key(p) { work_slot(before[p], key) } else { None };
                let exact = exact_finish(prior, self.incarnation);
                &&& removed.is_some() == (exact && self.success)
                &&& before.contains_key(p) == after.contains_key(p)
                &&& if removed is Some {
                    &&& removed->Some_0 == before[p].work_image()[key]
                    &&& after[p].work_image() == before[p].work_image().remove(key)
                    &&& after[p].work_image().len() + 1 == before[p].work_image().len()
                    &&& after[p].record_data() == before[p].record_data()
                    &&& final(ledger).pending_credit() as int == old(ledger).pending_credit() as int
                        - Record::<(F, S), A, R, PhysicalWork<I, D>>::weight(removed->Some_0)
                    &&& final(indexes).owners() == old(indexes).owners().remove(self.incarnation)
                    &&& final(indexes).physicals() == old(indexes).physicals().remove(self.ticket)
                } else {
                    &&& final(ledger).pending_credit() == old(ledger).pending_credit()
                    &&& final(indexes).owners() == old(indexes).owners()
                    &&& if exact && !self.success {
                        let old_work = before[p].work_image()[key];
                        let new_work = after[p].work_image()[key];
                        let failed = Physical { incarnation: self.incarnation, phase: Phase::Failed };
                        &&& before[p].work_image().dom() == after[p].work_image().dom()
                        &&& after[p].work_image().remove(key) == before[p].work_image().remove(key)
                        &&& new_work.data.slot.state() == Some(failed)
                        &&& new_work.data.resources == old_work.data.resources
                        &&& new_work.pending == old_work.pending && new_work.waiters == old_work.waiters
                        &&& after[p].record_data() == before[p].record_data()
                        &&& final(indexes).physicals() == old(indexes).physicals().insert(self.ticket, failed)
                    } else {
                        &&& after == before
                        &&& *final(indexes) == *old(indexes)
                    }
                }
            },
    {
        let principal = &self.ticket.principal;
        let key = self.ticket.key();
        let record = ledger.record(principal)?;
        let work = record.work(&key)?;
        // A successful edit consumes the ledger work. Only the failed phase
        // is written back to the surviving work.
        let mut slot = Slot::from_state(work.data.physical());
        let indexed = Ticket { principal: principal.clone(), proof: self.ticket.proof, sequence: self.ticket.sequence };
        proof {
            assert(cloned(*principal, indexed.principal));
            assert(indexed == self.ticket);
            assert(slot.state() == indexes.physicals().get(self.ticket));
            assert(slot.state() is Some == indexes.physicals().contains_key(self.ticket));
        }
        match indexes.edit(indexed, &mut slot, Edit::Finish(self.incarnation, self.success)) {
            Effect::Refused => None,
            Effect::Updated => {
                let owned = principal.clone();
                proof {
                    assert(cloned(*principal, owned));
                    assert(owned == *principal);
                }
                ledger.store_failed(owned, key, slot);
                None
            },
            Effect::Removed(removal) => {
                let ticket = removal.into_ticket();
                let key = ticket.key();
                match ledger.apply(ticket.principal, Change::Cancel(key)) {
                    Outcome::Removed(work) => Some(work),
                    _ => None,
                }
            },
        }
    }
}

impl<P: Eq + Hash, K: Eq + Hash + Copy, F, R, I, D> Ledger<P, K, F, R, PhysicalWork<I, D>> {
    fn store_failed(&mut self, principal: P, key: K, slot: Slot<I>)
        requires lawful::<P>(), lawful::<K>(), old(self).valid(),
            old(self).image().contains_key(principal),
            old(self).image()[principal].work_image().contains_key(key),
        ensures
            final(self).valid(), final(self).fresh_credit() == old(self).fresh_credit(),
            final(self).pending_credit() == old(self).pending_credit(),
            final(self).image().contains_key(principal),
            final(self).image().remove(principal) == old(self).image().remove(principal),
            {
                let before = old(self).image()[principal];
                let after = final(self).image()[principal];
                let prior = before.work_image()[key];
                &&& after.record_data() == before.record_data()
                &&& after.work_image() == before.work_image().insert(key, Work {
                    data: PhysicalWork { slot, resources: prior.data.resources }, ..prior
                })
                &&& after.work_image().dom() == before.work_image().dom()
            },
    {
        let ghost pre = *self;
        #[allow(clippy::unreachable)]
        let snapshot = Ghost(pre);
        proof {
            total_bounds(pre.records@, principal, |r: Record<K, F, R, PhysicalWork<I, D>>| fresh_count(r.fresh));
            total_bounds(pre.records@, principal, |r: Record<K, F, R, PhysicalWork<I, D>>| r.pending as int);
        }
        let Some(mut record) = remove(&mut self.records, &principal) else { return; };
        let before = Some((count(&record.fresh), record.pending));
        let ghost old_work = record.work@;
        let Some(mut work) = remove(&mut record.work, &key) else { return; };
        work.data.slot = slot;
        insert(&mut record.work, key, work);
        proof {
            assert(record.work@ =~= old_work.insert(key, work));
            assert(record.work@.dom() =~= old_work.dom());
            assert(record.work@.remove(key) =~= old_work.remove(key));
            total_edit(old_work, record.work@, key, |w: Work<PhysicalWork<I, D>>| Record::<K, F, R, PhysicalWork<I, D>>::weight(w));
        }
        self.replace(principal, before, Some(record), snapshot);
    }
}

}
