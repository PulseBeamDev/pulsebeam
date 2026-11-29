// Physical preparation and submission do not publish a logical owner. They reuse the
// same slot edits as Bookkeeping, and only the exact Live slot can authorize commit.
proof fn bind_submit_slot<I>(incarnation: I, other: I, occupied: bool)
    ensures
        occupied ==> decide(None, Edit::Bind(incarnation), occupied) is Refused,
        !occupied ==> decide(None, Edit::Bind(incarnation), occupied) == Step::Set(Physical {
            incarnation, phase: Phase::Bound,
        }),
        !submitted_slot(Some(Physical { incarnation, phase: Phase::Bound }), incarnation),
        decide(Some(Physical { incarnation, phase: Phase::Bound }), Edit::Submit, false)
            == Step::Set(Physical { incarnation, phase: Phase::Live }),
        submitted_slot(Some(Physical { incarnation, phase: Phase::Live }), other)
            == (incarnation == other),
        decide(Some(Physical { incarnation, phase: Phase::Live }), Edit::Submit, false) is Refused,
        (decide(Some(Physical { incarnation, phase: Phase::Bound }), Edit::CancelUnsubmitted(other), false)
            is Remove) == (incarnation == other),
        decide(Some(Physical { incarnation, phase: Phase::Live }), Edit::CancelUnsubmitted(other), false)
            is Refused,
{
    reveal(submitted_slot);
}

// The caller projects its selected and revalidated reservation and applied cutoff separately.
// They do not imply that the selected transport was submitted or that the shard installed it.
proof fn replacement_install_refines_step<I>(
    d: Domain, s: State, p: Selection, ticket: Reservation,
    physical: Option<Physical<I>>, target: I, observation: InstallObservation<I>,
    rechecked: bool, retired: bool,
)
    requires
        replacement_safe(d, s),
        s.pending == Some(p),
        rechecked == (revalidated(d, s, p) && s.reserved == Some(selected(s, p))),
        retired == s.retirement.is_some(),
    ensures
        (rechecked && retired && ticket == selected(s, p)
            && submitted_slot(physical, target) && observes_install(observation, target))
            == (step(d, s, Action::Commit).is_some() && ticket == selected(s, p)
                && submitted_slot(physical, target) && observes_install(observation, target)),
        rechecked && retired && ticket == selected(s, p)
            && submitted_slot(physical, target) && observes_install(observation, target) ==> {
                let post = step(d, s, Action::Commit).unwrap();
                &&& post.live == Set::empty().insert(p.candidate)
                &&& post.current == p.candidate
                &&& post.installed == Some(Installation { reservation: ticket, retirement: s.retirement.unwrap() })
                &&& post.issued == s.issued
                &&& post.revisions == s.revisions
                &&& post.generation == s.generation
            },
{
    if let Some(retirement) = s.retirement {
        assert(complete(d, s, retirement));
    }
}
