// Start at a typed, consumed cutoff batch, not at a second model of ACK
// accounting. Read the same ledger and reverse index as the publication cut.
fn replacement_retirement_refines_step<P, F, S, A, R, I, D>(
    ledger: &mut Ledger<P, (F, S), A, R, PhysicalWork<I, D>>,
    indexes: &mut Indexes<Ticket<P, F, S>, I>,
    completion: Completion<P, F, S, I>, predecessor: &Ticket<P, F, S>, prior: I,
    candidate: &Ticket<P, F, S>, target: I, selected: Option<(F, S)>,
    Ghost(d): Ghost<Domain>, Ghost(history): Ghost<State>,
) -> (cut_ready: bool)
    where P: Clone + Eq + Hash, F: Copy + Eq + Hash, S: Copy + Eq + Hash,
        I: Copy + Eq + Hash, Ticket<P, F, S>: Ord,
    requires
        lawful::<P>(), lawful::<(F, S)>(), lawful::<I>(),
        vstd::laws_cmp::obeys_cmp::<Ticket<P, F, S>>(),
        vstd::laws_cmp::obeys_cmp_concrete_eq::<Ticket<P, F, S>>(),
        vstd::pervasive::obeys_clone_eq::<P>(),
        old(ledger).valid(), old(indexes).valid(),
        candidate.principal == predecessor.principal,
        completion.ticket.principal == predecessor.principal,
        (candidate.proof, candidate.sequence) != (predecessor.proof, predecessor.sequence),
        target != prior,
        {
            let p = predecessor.principal;
            let before = old(ledger).image();
            let record = before[p];
            let candidate_key = (candidate.proof, candidate.sequence);
            let predecessor_key = (predecessor.proof, predecessor.sequence);
            let completed_key = (completion.ticket.proof, completion.ticket.sequence);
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
            let candidate_key = (candidate.proof, candidate.sequence);
            let predecessor_key = (predecessor.proof, predecessor.sequence);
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
    let key = candidate.key();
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
        let predecessor_key = (predecessor.proof, predecessor.sequence);
        let completed_key = (completion.ticket.proof, completion.ticket.sequence);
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
