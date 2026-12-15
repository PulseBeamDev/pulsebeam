// A single selected local replacement. The history argument carries identities and the
// labelled peer/ACK history, not the values of the publication guards.
spec fn alpha_before<K, I, E>(
    history: State, p: Selection, cut: InstallCut<K, I>, ticket: K, target: I,
    validation: Result<(), E>,
) -> State {
    let reserved = cut.indexed == Some(ticket) && match cut.pending {
        Some(slot) => slot.incarnation == target,
        None => false,
    };
    let retirement = if cut.pins == 1 { history.retirement } else { None };
    State {
        reserved: if reserved { Some(selected(history, p)) } else { None },
        authority_current: cut.selected == Some(ticket) && validation.is_ok(),
        retirement,
        live: if retirement.is_some() { Set::empty() } else { Set::empty().insert(history.current) },
        ..history
    }
}

spec fn alpha_after<I, E>(
    before: State, next: Result<Option<Published<I>>, E>, owner_of: spec_fn(I) -> nat,
) -> State {
    match next {
        Ok(Some(Published(target))) => {
            let owner = owner_of(target);
            clear(State {
                current: owner,
                live: before.live.insert(owner),
                installed: Some(Installation {
                    reservation: before.reserved.unwrap(), retirement: before.retirement.unwrap(),
                }),
                retirement: None,
                ..before
            })
        },
        _ => before,
    }
}

// Call the same executable observation, exact-ticket selection, and dispatch as the
// controller. The selected result is fallible: an installed but stale candidate does
// not enter the retry branch in place of an installation failure.
fn replacement_publish_refines_step<K: Copy + Eq, I: Copy + Eq, E>(
    Ghost(d): Ghost<Domain>, Ghost(history): Ghost<State>, Ghost(p): Ghost<Selection>,
    Ghost(owner_of): Ghost<spec_fn(I) -> nat>, cut: InstallCut<K, I>, ticket: K, target: I,
    observation: InstallObservation<I>, validation: Result<(), E>, superseded: E,
    placement_applied: Result<(), E>,
) -> (next: Result<Option<Published<I>>, E>)
    requires
        vstd::laws_eq::obeys_concrete_eq::<K>(), vstd::laws_eq::obeys_concrete_eq::<I>(),
        replacement_safe(d, history), history.pending == Some(p),
        history.fresh == d.peers, history.revisions == p.pin,
        history.retirement.is_some(), owner_of(target) == p.candidate,
    ensures
        match next {
            Ok(Some(published)) => published.0 == target && ready(cut, ticket, target)
                && validation.is_ok() && observes_install(observation, target) && placement_applied.is_ok(),
            Ok(None) => validation.is_ok() && !observes_install(observation, target),
            Err(_) => !validation.is_ok()
                || (observes_install(observation, target)
                    && (!ready(cut, ticket, target) || !placement_applied.is_ok())),
        },
        {
            let before = alpha_before(history, p, cut, ticket, target, validation);
            let after = alpha_after(before, next, owner_of);
            if let Ok(Some(_)) = next {
                Some(after) == abstract_step(d, before, Action::Commit)
            } else { after == before }
        },
{
    let receipt = observation.applied(target);
    let chosen = match receipt {
        Some(applied) => cut.for_attempt(ticket, applied, superseded),
        None => Ok(None),
    };
    let next = match finish(chosen, validation) {
        Finish::Publish(publication) => match publication.record(placement_applied) {
            Ok((published, ())) => Ok(Some(published)),
            Err(error) => Err(error),
        },
        Finish::Retry => Ok(None),
        Finish::Reject(error) => Err(error),
    };
    proof {
        reveal(submitted_slot);
        if let Ok(Some(_)) = next {
            let before = alpha_before(history, p, cut, ticket, target, validation);
            assert(complete(d, before, before.retirement.unwrap()));
        }
    }
    next
}

spec fn slot_after<I>(prior: Option<Physical<I>>, next: Step<I>) -> Option<Physical<I>> {
    match next {
        Step::Refused => prior,
        Step::Set(slot) => Some(slot),
        Step::Remove => None,
    }
}

// These are the slot edits used by Indexes::edit, not separate spec-only phases
// invented to stand for transport submission or retirement.
proof fn physical_lifecycle<I>(i: I, received: I, occupied: bool, applied: bool)
    ensures
        occupied ==> decide(None, Edit::Bind(i), occupied) is Refused,
        !occupied ==> slot_after(None, decide(None, Edit::Bind(i), occupied))
            == Some(Physical { incarnation: i, phase: Phase::Bound }),
        !submitted_slot(Some(Physical { incarnation: i, phase: Phase::Bound }), i),
        slot_after(Some(Physical { incarnation: i, phase: Phase::Bound }),
            decide(Some(Physical { incarnation: i, phase: Phase::Bound }), Edit::Submit, false))
            == Some(Physical { incarnation: i, phase: Phase::Live }),
        decide(Some(Physical { incarnation: i, phase: Phase::Live }), Edit::Submit, false) is Refused,
        decide::<I>(None, Edit::CancelUnbound, false) is Remove,
        (decide(Some(Physical { incarnation: i, phase: Phase::Bound }),
            Edit::CancelUnsubmitted(received), false) is Remove) == (i == received),
        decide(Some(Physical { incarnation: i, phase: Phase::Live }),
            Edit::CancelUnsubmitted(received), false) is Refused,
        decide(Some(Physical { incarnation: i, phase: Phase::Live }), Edit::Queue, false)
            == Step::Set(Physical { incarnation: i, phase: Phase::Queued }),
        decide(Some(Physical { incarnation: i, phase: Phase::Queued }), Edit::Start, false)
            == Step::Set(Physical { incarnation: i, phase: Phase::InFlight }),
        (decide(Some(Physical { incarnation: i, phase: Phase::InFlight }),
            Edit::Finish(received, applied), false) is Remove) == (i == received && applied),
        i != received ==> decide(Some(Physical { incarnation: i, phase: Phase::InFlight }),
            Edit::Finish(received, applied), false) is Refused,
        decide(Some(Physical { incarnation: i, phase: Phase::InFlight }), Edit::Finish(i, false), false)
            == Step::Set(Physical { incarnation: i, phase: Phase::Failed }),
        decide(Some(Physical { incarnation: i, phase: Phase::Failed }), Edit::Retry, false)
            == Step::Set(Physical { incarnation: i, phase: Phase::Queued }),
        decide(Some(Physical { incarnation: i, phase: Phase::Failed }), Edit::Finish(i, true), false)
            is Refused,
{
    reveal(submitted_slot);
}

// One candidate work and at most one predecessor work, no unrelated pins. The
// candidate is selected; its reverse index is populated exactly on bind.
spec fn local_cut<K, I>(
    ticket: K, candidate: Option<Physical<I>>, predecessor: Option<Physical<I>>,
) -> InstallCut<K, I> {
    InstallCut {
        selected: Some(ticket),
        indexed: if candidate.is_some() { Some(ticket) } else { None },
        pins: if predecessor.is_some() { 2 } else { 1 },
        pending: candidate,
    }
}

proof fn bind_reserves_and_submit_stutters<K, I>(
    d: Domain, history: State, p: Selection, ticket: K, target: I,
    predecessor: Option<Physical<I>>, occupied: bool,
)
    requires
        history.pending == Some(p), p.predecessor == history.current,
        history.fresh == d.peers, history.revisions == p.pin,
    ensures
        {
            let before = alpha_before(history, p, local_cut(ticket, None, predecessor), ticket, target, Ok::<(), ()>(()));
            let bound = slot_after(None, decide(None, Edit::Bind(target), occupied));
            let after = alpha_before(history, p, local_cut(ticket, bound, predecessor), ticket, target, Ok::<(), ()>(()));
            let submitted = slot_after(bound, decide(bound, Edit::Submit, false));
            &&& (if occupied { after == before } else { abstract_step(d, before, Action::Reserve) == Some(after) })
            &&& alpha_before(history, p, local_cut(ticket, submitted, predecessor), ticket, target, Ok::<(), ()>(())) == after
        },
{
}

// A successful applied cutoff changes this cut from two pins to one. A failed
// or inexact receipt leaves the predecessor pin, even if retirement was issued.
proof fn exact_retirement_clears_predecessor<K, I>(
    d: Domain, history: State, p: Selection, batch: Batch, ticket: K, target: I,
    predecessor: I, receipt: I, acknowledged: bool,
)
    requires
        replacement_safe(d, history), history.pending == Some(p), history.batch == Some(batch),
        history.retirement.is_none(), !batch.retired, batch.failed == Set::empty(), accounted(d, batch),
    ensures
        {
            let slot = Some(Physical { incarnation: predecessor, phase: Phase::InFlight });
            let candidate = Some(Physical { incarnation: target, phase: Phase::Live });
            let before = local_cut(ticket, candidate, slot);
            let edited = slot_after(slot, decide(slot, Edit::Finish(receipt, acknowledged), false));
            let after = local_cut(ticket, candidate, edited);
            let accepted = edited.is_none();
            let next_history = if accepted { State {
                batch: Some(Batch { retired: true, ..batch }),
                retirement: Some(Retirement { stamp: batch.stamp, observed: batch.observed }),
                ..history
            } } else { history };
            let abstract_before = alpha_before(history, p, before, ticket, target, Ok::<(), ()>(()));
            let abstract_after = alpha_before(next_history, p, after, ticket, target, Ok::<(), ()>(()));
            &&& !ready(before, ticket, target)
            &&& ready(after, ticket, target) == (receipt == predecessor && acknowledged)
            &&& (if accepted {
                abstract_step(d, abstract_before, Action::RetirePredecessor) == Some(abstract_after)
            } else { abstract_after == abstract_before })
        },
{
    reveal(submitted_slot);
    assert(batch.stamp.predecessor == history.current);
    assert(Set::<nat>::empty().insert(history.current).remove(batch.stamp.predecessor) =~= Set::empty());
}

// Cancellation has an abstract Abort only when revalidation has ceased to hold.
// Physical cancellation itself never changes the incumbent or its applied history.
proof fn revoked_candidate_cancel<K, I>(
    d: Domain, history: State, p: Selection, ticket: K, target: I,
    predecessor: Option<Physical<I>>,
)
    requires history.pending == Some(p),
    ensures
        {
            let bound = Some(Physical { incarnation: target, phase: Phase::Bound });
            let validation = Err::<(), ()>(());
            let before = alpha_before(history, p, local_cut(ticket, bound, predecessor), ticket, target, validation);
            let cancelled = slot_after(bound, decide(bound, Edit::CancelUnsubmitted(target), false));
            let after = alpha_before(history, p, local_cut(ticket, cancelled, predecessor), ticket, target, validation);
            &&& cancelled.is_none()
            &&& abstract_step(d, before, Action::Abort) == Some(clear(after))
        },
{
}
