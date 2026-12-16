// Without these specifications Verus sets the derived comparison laws to
// false, making the retirement proof's ordering precondition impossible.
impl<P: PartialEq, F: PartialEq> vstd::std_specs::cmp::PartialEqSpecImpl for Ticket<P, F> {
    closed spec fn obeys_eq_spec() -> bool {
        <(P, F) as vstd::std_specs::cmp::PartialEqSpec>::obeys_eq_spec()
    }

    closed spec fn eq_spec(&self, other: &Self) -> bool {
        vstd::std_specs::cmp::PartialEqSpec::eq_spec(
            &(self.principal, self.key), &(other.principal, other.key),
        )
    }
}

impl<P: PartialOrd, F: PartialOrd> vstd::std_specs::cmp::PartialOrdSpecImpl for Ticket<P, F> {
    closed spec fn obeys_partial_cmp_spec() -> bool {
        <(P, F) as vstd::std_specs::cmp::PartialOrdSpec>::obeys_partial_cmp_spec()
    }

    closed spec fn partial_cmp_spec(&self, other: &Self) -> Option<core::cmp::Ordering> {
        vstd::std_specs::cmp::PartialOrdSpec::partial_cmp_spec(
            &(self.principal, self.key), &(other.principal, other.key),
        )
    }
}

impl<P: Ord, F: Ord> vstd::std_specs::cmp::OrdSpecImpl for Ticket<P, F> {
    closed spec fn obeys_cmp_spec() -> bool {
        <(P, F) as vstd::std_specs::cmp::OrdSpec>::obeys_cmp_spec()
    }

    closed spec fn cmp_spec(&self, other: &Self) -> core::cmp::Ordering {
        vstd::std_specs::cmp::OrdSpec::cmp_spec(
            &(self.principal, self.key), &(other.principal, other.key),
        )
    }
}

// Start at a typed, consumed cutoff batch, not at a second model of ACK
// accounting. Read the same ledger and reverse index as the publication cut.
fn replacement_retirement_refines_step<P, F, A, R, I, D>(
    ledger: &mut Ledger<P, F, A, R, PhysicalWork<I, D>>,
    indexes: &mut Indexes<Ticket<P, F>, I>,
    completion: Completion<P, F, I>, predecessor: &Ticket<P, F>, prior: I,
    candidate: &Ticket<P, F>, target: I, selected: Option<F>,
    Ghost(d): Ghost<Domain>, Ghost(history): Ghost<State>,
) -> (cut_ready: bool)
    where P: Clone + Eq + Hash, F: Copy + Eq + Hash,
        I: Copy + Eq + Hash, Ticket<P, F>: Ord,
    requires
        lawful::<P>(), lawful::<F>(), lawful::<I>(),
        vstd::laws_cmp::obeys_cmp::<Ticket<P, F>>(),
        vstd::laws_cmp::obeys_cmp_concrete_eq::<Ticket<P, F>>(),
        vstd::pervasive::obeys_clone_eq::<P>(),
        old(ledger).valid(), old(indexes).valid(),
        candidate.principal == predecessor.principal,
        completion.ticket.principal == predecessor.principal,
        candidate.key != predecessor.key,
        target != prior,
        {
            let p = predecessor.principal;
            let before = old(ledger).image();
            let record = before[p];
            let candidate_key = candidate.key;
            let predecessor_key = predecessor.key;
            let completed_key = completion.ticket.key;
            &&& before.contains_key(p)
            &&& record.work_image().dom() == Set::empty().insert(predecessor_key).insert(candidate_key)
            &&& record.work_image()[candidate_key].pending
            &&& work_slot(record, candidate_key) == Some(Physical { incarnation: target, phase: Phase::Live })
            &&& old(indexes).owners().get(target) == Some(*candidate)
            &&& work_slot(record, predecessor_key) is Some
            &&& work_slot(record, predecessor_key)->Some_0.incarnation == prior
            &&& work_slot(record, completed_key) == old(indexes).physicals().get(completion.ticket)
        },
        replacement_safe(d, history), history.retirement is None,
        (completion.success && completion.ticket == *predecessor && completion.incarnation == prior) ==> {
            let batch = history.batch->Some_0;
            &&& history.batch is Some && !batch.retired
            &&& batch.stamp.generation == completion.generation as nat
            &&& batch.failed == Set::empty() && accounted(d, batch)
        },
    ensures
        {
            let p = predecessor.principal;
            let before = old(ledger).image()[p].work_image();
            let after = final(ledger).image()[p].work_image();
            let candidate_key = candidate.key;
            let predecessor_key = predecessor.key;
            let released = completion.success && completion.ticket == *predecessor
                && completion.incarnation == prior && before[predecessor_key].data.slot.state()->Some_0.phase is InFlight;
            &&& cut_ready == (released && selected == Some(candidate_key))
            &&& after[candidate_key] == before[candidate_key]
            &&& after.contains_key(candidate_key)
            &&& after.len() == (if released { 1nat } else { 2nat })
            &&& after.contains_key(predecessor_key) == !released
            &&& final(indexes).owners().get(target) == Some(*candidate)
            &&& if released {
                let batch = history.batch->Some_0;
                abstract_step(d, history, Action::RetirePredecessor) == Some(State {
                    live: history.live.remove(batch.stamp.predecessor),
                    batch: Some(Batch { retired: true, ..batch }),
                    retirement: Some(Retirement { stamp: batch.stamp, observed: batch.observed }),
                    ..history
                })
            } else {
                final(indexes).owners() == old(indexes).owners()
            }
        },
{
    let ghost pre = *ledger;
    let ghost pre_indexes = *indexes;
    let key = candidate.key;
    let before = install_cut(ledger.record(&candidate.principal), indexes.ticket(&target), candidate, selected);
    let was_ready = before.ready(key, target);
    proof { assert(!was_ready); }
    let removed = completion.finish_retirement(ledger, indexes);
    let after = install_cut(ledger.record(&candidate.principal), indexes.ticket(&target), candidate, selected);
    let cut_ready = after.ready(key, target);
    proof {
        reveal(submitted_slot);
        let p = candidate.principal;
        let prior_record = pre.image()[p];
        let before = prior_record.work_image();
        let after = ledger.image()[p].work_image();
        let predecessor_key = predecessor.key;
        let completed_key = completion.ticket.key;
        let prior_slot = work_slot(prior_record, completed_key);
        assert(before.dom().len() == 2);
        assert(before.contains_key(completed_key) == (completed_key == key || completed_key == predecessor_key));
        assert(!exact_finish(work_slot(prior_record, key), completion.incarnation));
        if exact_finish(prior_slot, completion.incarnation) {
            assert(completed_key == predecessor_key);
            assert(completion.incarnation == prior);
            assert(completion.ticket == *predecessor);
        }
        let released = completion.success && completion.ticket == *predecessor
            && completion.incarnation == prior && before[predecessor_key].data.slot.state()->Some_0.phase is InFlight;
        assert(removed.is_some() == released);
        if released {
            assert(after == before.remove(predecessor_key));
            assert(after.len() == 1);
            assert(!after.contains_key(predecessor_key));
            assert(indexes.owners() == pre_indexes.owners().remove(prior));
        } else {
            if exact_finish(prior_slot, completion.incarnation) {
                assert(after.dom() == before.dom());
                assert(after.remove(predecessor_key) == before.remove(predecessor_key));
                assert(after.remove(predecessor_key)[key] == after[key]);
                assert(before.remove(predecessor_key)[key] == before[key]);
            } else {
                assert(after == before);
            }
            assert(after.len() == 2);
            assert(after.contains_key(predecessor_key));
        }
        assert(after.contains_key(key));
        assert(after[key] == before[key]);
        assert(indexes.owners().get(target) == Some(*candidate));
        assert(cut_ready == (released && selected == Some(key)));
    }
    cut_ready
}
