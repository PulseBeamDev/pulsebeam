//! Physical ownership projected from the slots of the ticket ledger. A receipt
//! can remove a slot (and earn the right to cancel its ticket) only while the
//! exact incarnation named by that receipt is in flight.

use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;
use vstd::prelude::*;

verus! {

broadcast use {
    vstd::map::group_map_lemmas,
    vstd::set::group_set_lemmas,
    vstd::std_specs::hash::group_hash_axioms,
};

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Bound,
    Live,
    Queued,
    InFlight,
    Failed,
}

#[derive(Clone, Copy)]
pub(crate) struct Physical<I> {
    pub incarnation: I,
    pub phase: Phase,
}

pub(crate) struct Slot<I> {
    physical: Option<Physical<I>>,
}

impl<I> Slot<I> {
    pub(crate) closed spec fn state(&self) -> Option<Physical<I>> { self.physical }

    pub(crate) fn empty() -> (slot: Self)
        ensures slot.state() is None,
    {
        Self { physical: None }
    }

    pub(crate) fn from_state(physical: Option<Physical<I>>) -> (slot: Self)
        ensures slot.state() == physical,
    {
        Self { physical }
    }

    pub(crate) fn physical(&self) -> (physical: Option<Physical<I>>) where I: Copy
        ensures physical == self.state(),
    {
        self.physical
    }
}

pub enum Edit<I> {
    Bind(I),
    Submit,
    Queue,
    Retry,
    Start,
    Finish(I, bool),
    CancelUnbound,
    CancelUnsubmitted(I),
}

pub enum Effect<T> {
    Refused,
    Updated,
    Removed(Removal<T>),
}

// No ticket can be removed from the logical ledger without first consuming
// this right. In particular a retried request can reuse the *same* Ticket.
pub struct Removal<T>(T);

impl<T> Removal<T> {
    pub(crate) closed spec fn key(&self) -> T { self.0 }

    pub(crate) fn into_ticket(self) -> (ticket: T)
        ensures ticket == self.key(),
    {
        self.0
    }
}

enum Step<I> {
    Refused,
    Set(Physical<I>),
    Remove,
}

spec fn decide<I>(prior: Option<Physical<I>>, edit: Edit<I>, occupied: bool) -> Step<I> {
    match (prior, edit) {
        (None, Edit::Bind(i)) if !occupied => Step::Set(Physical { incarnation: i, phase: Phase::Bound }),
        (None, Edit::CancelUnbound) => Step::Remove,
        (Some(p), Edit::Submit) if p.phase is Bound => Step::Set(Physical { phase: Phase::Live, ..p }),
        (Some(p), Edit::Queue) if p.phase is Live || p.phase is Failed =>
            Step::Set(Physical { phase: Phase::Queued, ..p }),
        (Some(p), Edit::Retry) if p.phase is Failed => Step::Set(Physical { phase: Phase::Queued, ..p }),
        (Some(p), Edit::Start) if p.phase is Queued => Step::Set(Physical { phase: Phase::InFlight, ..p }),
        (Some(p), Edit::Finish(i, success)) if p.incarnation == i && p.phase is InFlight =>
            if success { Step::Remove } else { Step::Set(Physical { phase: Phase::Failed, ..p }) },
        (Some(p), Edit::CancelUnsubmitted(i)) if p.incarnation == i && p.phase is Bound => Step::Remove,
        _ => Step::Refused,
    }
}

fn step<I: Copy + Eq>(prior: Option<Physical<I>>, edit: Edit<I>, occupied: bool) -> (next: Step<I>)
    requires vstd::laws_eq::obeys_concrete_eq::<I>(),
    ensures
        next == decide(prior, edit, occupied),
        edit is Finish && prior is Some && edit->Finish_0 != prior->Some_0.incarnation ==> next is Refused,
{
    proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
    match (prior, edit) {
        (None, Edit::Bind(incarnation)) if !occupied => Step::Set(Physical { incarnation, phase: Phase::Bound }),
        (None, Edit::CancelUnbound) => Step::Remove,
        (Some(p @ Physical { phase: Phase::Bound, .. }), Edit::Submit) => Step::Set(Physical { phase: Phase::Live, ..p }),
        (Some(p @ Physical { phase: Phase::Live, .. }), Edit::Queue)
        | (Some(p @ Physical { phase: Phase::Failed, .. }), Edit::Queue | Edit::Retry) =>
            Step::Set(Physical { phase: Phase::Queued, ..p }),
        (Some(p @ Physical { phase: Phase::Queued, .. }), Edit::Start) => Step::Set(Physical { phase: Phase::InFlight, ..p }),
        (Some(p @ Physical { phase: Phase::InFlight, .. }), Edit::Finish(incarnation, success)) if p.incarnation == incarnation => {
            if success { Step::Remove } else { Step::Set(Physical { phase: Phase::Failed, ..p }) }
        },
        (Some(p @ Physical { phase: Phase::Bound, .. }), Edit::CancelUnsubmitted(incarnation)) if p.incarnation == incarnation => Step::Remove,
        _ => Step::Refused,
    }
}

pub(crate) struct Indexes<T, I> {
    reverse: HashMap<I, T>,
    queued: BTreeSet<T>,
    image: Ghost<Map<T, Physical<I>>>,
}

spec fn agrees<T, I>(physical: Map<T, Physical<I>>, reverse: Map<I, T>, queued: Set<T>) -> bool {
    &&& forall|t: T| #[trigger] physical.contains_key(t) ==>
        reverse.contains_key(physical[t].incarnation) && reverse[physical[t].incarnation] == t
    &&& forall|i: I| #[trigger] reverse.contains_key(i) ==>
        physical.contains_key(reverse[i]) && physical[reverse[i]].incarnation == i
    &&& forall|t: T| #[trigger] queued.contains(t) <==>
        (physical.contains_key(t) && physical[t].phase is Queued)
}

impl<T: Ord, I: Copy + Eq + Hash> Indexes<T, I> {
    pub(crate) closed spec fn physicals(&self) -> Map<T, Physical<I>> { self.image@ }

    pub(crate) closed spec fn owners(&self) -> Map<I, T> { self.reverse@ }

    pub(crate) closed spec fn valid(&self) -> bool {
        &&& vstd::std_specs::hash::hash_map_inv(&self.reverse)
        &&& vstd::std_specs::btree::btree_set_inv(&self.queued)
        &&& agrees(self.image@, self.reverse@, self.queued@)
    }

    pub(crate) fn new() -> (indexes: Self)
        ensures indexes.valid(), indexes.physicals() == Map::<T, Physical<I>>::empty(),
    {
        // Stable erasure uses a zero-sized witness with a never-called fallback.
        #[allow(clippy::unreachable)]
        let image = Ghost(Map::empty());
        Self { reverse: HashMap::new(), queued: BTreeSet::new(), image }
    }

    pub(crate) fn ticket(&self, incarnation: &I) -> (ticket: Option<&T>)
        requires self.valid(), vstd::std_specs::hash::obeys_key_model::<I>(), vstd::laws_eq::obeys_concrete_eq::<I>(),
        ensures
            ticket is Some == self.owners().contains_key(*incarnation),
            ticket is Some ==> *ticket->Some_0 == self.owners()[*incarnation],
    {
        let ticket = self.reverse.get(incarnation);
        proof { vstd::std_specs::hash::lemma_hash_map_get_ensures_if_obeys_concrete_eq(&self.reverse, incarnation, ticket); }
        ticket
    }

    #[verifier::external]
    pub(crate) fn try_reserve(&mut self) -> Result<(), std::collections::TryReserveError> {
        self.reverse.try_reserve(1)
    }

    #[verifier::external]
    pub(crate) fn next(&self) -> Option<&T> {
        self.queued.first()
    }

    #[verifier::external]
    pub(crate) fn tickets(&self) -> impl Iterator<Item = &T> {
        self.reverse.values()
    }

    #[verifier::external]
    #[cfg(test)]
    pub(crate) fn views(&self) -> (&HashMap<I, T>, &BTreeSet<T>) {
        (&self.reverse, &self.queued)
    }

    pub(crate) fn edit(&mut self, ticket: T, slot: &mut Slot<I>, edit: Edit<I>) -> (effect: Effect<T>)
        requires
            old(self).valid(),
            vstd::std_specs::hash::obeys_key_model::<I>(), vstd::laws_eq::obeys_concrete_eq::<I>(),
            vstd::laws_cmp::obeys_cmp::<T>(), vstd::laws_cmp::obeys_cmp_concrete_eq::<T>(),
            old(slot).state() is Some == old(self).physicals().contains_key(ticket),
            old(slot).state() is Some ==> old(slot).state()->Some_0 == old(self).physicals()[ticket],
        ensures
            final(self).valid(),
            final(self).physicals() == match final(slot).state() {
                Some(p) => old(self).physicals().insert(ticket, p),
                None => old(self).physicals().remove(ticket),
            },
            effect is Refused ==> *final(self) == *old(self) && *final(slot) == *old(slot),
            effect is Removed ==> effect->Removed_0.key() == ticket && final(slot).state() is None,
            edit is Finish ==> (effect is Removed <==> edit->Finish_1
                && old(slot).state() is Some && old(slot).state()->Some_0.phase is InFlight
                && edit->Finish_0 == old(slot).state()->Some_0.incarnation),
            edit is Finish ==> {
                let prior = old(slot).state();
                let exact = prior is Some && prior->Some_0.phase is InFlight
                    && edit->Finish_0 == prior->Some_0.incarnation;
                &&& (effect is Refused <==> !exact)
                &&& (effect is Updated <==> exact && !edit->Finish_1)
                &&& effect is Updated ==> final(slot).state() == Some(Physical {
                    incarnation: edit->Finish_0, phase: Phase::Failed,
                }) && final(self).owners() == old(self).owners()
                &&& effect is Removed ==> final(self).owners() == old(self).owners().remove(edit->Finish_0)
            },
    {
        let ghost before = *self;
        let ghost key = ticket;
        let prior = slot.physical;
        let mut occupied = false;
        if let Edit::Bind(incarnation) = edit {
            occupied = self.ticket(&incarnation).is_some();
        }
        let next = step(prior, edit, occupied);
        let effect = match next {
            Step::Refused => Effect::Refused,
            Step::Set(p) => {
                match prior {
                    None => {
                        let ghost old = self.reverse;
                        let _previous = self.reverse.insert(p.incarnation, ticket);
                        proof { vstd::std_specs::hash::lemma_hash_map_insert_ensures_if_obeys_concrete_eq(&old, &self.reverse, p.incarnation, key, _previous); };
                    },
                    Some(prior) => {
                        if let Phase::Queued = prior.phase {
                            let ghost old = self.queued;
                            let _removed = self.queued.remove(&ticket);
                            proof { vstd::std_specs::btree::lemma_btree_set_remove_ensures_if_obeys_cmp_concrete_eq(&old, &self.queued, &key, _removed); };
                        } else if let Phase::Queued = p.phase {
                            let ghost old = self.queued;
                            let _inserted = self.queued.insert(ticket);
                            proof { vstd::std_specs::btree::lemma_btree_set_insert_ensures_if_obeys_cmp_concrete_eq(&old, &self.queued, key, _inserted); };
                        }
                    },
                }
                slot.physical = Some(p);
                Effect::Updated
            },
            Step::Remove => {
                if let Some(prior) = prior {
                    let ghost old = self.reverse;
                    let _removed = self.reverse.remove(&prior.incarnation);
                    proof { vstd::std_specs::hash::lemma_hash_map_remove_ensures_if_obeys_concrete_eq(&old, &self.reverse, &prior.incarnation, _removed); };
                }
                slot.physical = None;
                Effect::Removed(Removal(ticket))
            },
        };
        // Only the proof witness is assigned here; the real slot was edited above.
        #[allow(clippy::unreachable)]
        let image = Ghost(match slot.physical {
            Some(p) => before.image@.insert(key, p),
            None => before.image@.remove(key),
        });
        self.image = image;
        proof {
            assert(agrees(self.image@, self.reverse@, self.queued@)) by {
                assert forall|t: T| #[trigger] self.image@.contains_key(t) implies
                    self.reverse@.contains_key(self.image@[t].incarnation) && self.reverse@[self.image@[t].incarnation] == t by {
                    if t != key { assert(before.image@.contains_key(t)); }
                }
                assert forall|i: I| #[trigger] self.reverse@.contains_key(i) implies
                    self.image@.contains_key(self.reverse@[i]) && self.image@[self.reverse@[i]].incarnation == i by {
                    if before.reverse@.contains_key(i) { assert(before.image@.contains_key(before.reverse@[i])); }
                }
                assert forall|t: T| #[trigger] self.queued@.contains(t) <==>
                    (self.image@.contains_key(t) && self.image@[t].phase is Queued) by {
                    if t != key {
                        assert(before.queued@.contains(t) == self.queued@.contains(t));
                    }
                }
            }
            if effect is Refused {
                match prior {
                    Some(p) => assert(before.image@ =~= before.image@.insert(key, p)),
                    None => assert(before.image@ =~= before.image@.remove(key)),
                }
            }
        }
        effect
    }
}

}
