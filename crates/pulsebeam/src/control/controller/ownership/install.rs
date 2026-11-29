use vstd::prelude::*;

use super::physical_index::{Phase, Physical};

verus! {

pub enum InstallObservation<I> {
    Command(bool),
    Rtc { prepared: bool, applied: Option<I> },
}

pub open spec fn observes_install<I>(observation: InstallObservation<I>, expected: I) -> bool {
    match observation {
        InstallObservation::Command(installed) => installed,
        InstallObservation::Rtc { prepared, applied } => prepared && applied == Some(expected),
    }
}

// The command branch is scoped by its receiver. RTC has two observations:
// preparation may succeed before the shard applies the exact installation.
pub(crate) struct Applied<I>(I);

impl<I: Copy> Applied<I> {
    pub(crate) fn target(&self) -> (target: I)
        ensures target == self.0,
    {
        self.0
    }
}

impl<I: Copy + Eq> InstallObservation<I> {
    pub(crate) fn applied(self, expected: I) -> (receipt: Option<Applied<I>>)
        requires vstd::laws_eq::obeys_concrete_eq::<I>(),
        ensures
            receipt.is_some() == observes_install(self, expected),
            receipt.is_some() ==> receipt.unwrap().0 == expected,
    {
        proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
        match self {
            Self::Command(true) => Some(Applied(expected)),
            Self::Rtc { prepared: true, applied: Some(actual) } if actual == expected => {
                Some(Applied(actual))
            },
            _ => None,
        }
    }
}

// Raw ledger observations from one principal record. Pins include the candidate;
// an exact pending slot must survive even when every other pin is gone.
pub(crate) struct InstallCut<K, I> {
    pub selected: Option<K>,
    pub indexed: Option<K>,
    pub pins: usize,
    pub pending: Option<Physical<I>>,
}

spec fn selected_receipt<K, I, E>(
    cut: InstallCut<K, I>, request: K, receipt: Option<Applied<I>>, superseded: E,
) -> Result<Option<Applied<I>>, E> {
    match receipt {
        Some(Applied(target)) if !ready(cut, request, target) => Err(superseded),
        _ => Ok(receipt),
    }
}

spec fn ready<K, I>(cut: InstallCut<K, I>, request: K, target: I) -> bool {
    cut.selected == Some(request) && cut.indexed == Some(request)
        && cut.pins == 1 && submitted_slot(cut.pending, target)
}

impl<K: Copy + Eq, I: Copy + Eq> InstallCut<K, I> {
    pub(crate) fn for_attempt<E>(self, request: K, receipt: Applied<I>, superseded: E)
        -> (selected: Result<Option<Applied<I>>, E>)
        requires vstd::laws_eq::obeys_concrete_eq::<K>(), vstd::laws_eq::obeys_concrete_eq::<I>(),
        ensures selected == selected_receipt(self, request, Some(receipt), superseded),
    {
        if self.ready(request, receipt.0) { Ok(Some(receipt)) } else { Err(superseded) }
    }

    pub(crate) fn ready(self, request: K, target: I) -> (allowed: bool)
        requires vstd::laws_eq::obeys_concrete_eq::<K>(), vstd::laws_eq::obeys_concrete_eq::<I>(),
        ensures allowed == ready(self, request, target),
    {
        proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
        match (self.selected, self.indexed) {
            (Some(selected), Some(indexed)) => selected == request && indexed == request
                && self.pins == 1 && matches_submitted(self.pending, target),
            _ => false,
        }
    }
}

pub(crate) fn confirm_rank<R: Eq, E>(actual: R, expected: R, changed: E) -> (result: Result<(), E>)
    requires vstd::laws_eq::obeys_concrete_eq::<R>(),
    ensures result == (if actual == expected { Ok(()) } else { Err(changed) }),
{
    proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
    if actual == expected { Ok(()) } else { Err(changed) }
}

pub struct Publication<I>(I);
pub(crate) struct Published<I>(I);

impl<I: Copy> Publication<I> {
    pub(crate) fn target(&self) -> (target: I)
        ensures target == self.0,
    {
        self.0
    }
}

impl<I> Publication<I> {
    pub(crate) fn record<A, E>(self, applied: Result<A, E>) -> (result: Result<(Published<I>, A), E>)
        ensures result == publication_result(self, applied),
    {
        match applied {
            Ok(answer) => Ok((Published(self.0), answer)),
            Err(error) => Err(error),
        }
    }
}

impl<I> Published<I> {
    pub(crate) fn into_target(self) -> (target: I)
        ensures target == self.0,
    {
        self.0
    }
}

spec fn publication_result<I, A, E>(
    publication: Publication<I>, applied: Result<A, E>,
) -> Result<(Published<I>, A), E> {
    match applied {
        Ok(answer) => Ok((Published(publication.0), answer)),
        Err(error) => Err(error),
    }
}

// Only this transition turns shard installation evidence into a publication.
// A failed installation can be retried only when revalidation succeeds.
pub enum Finish<I, E> {
    Publish(Publication<I>),
    Retry,
    Reject(E),
}

spec fn finish_view<I, E>(
    receipt: Result<Option<Applied<I>>, E>, validation: Result<(), E>,
) -> Finish<I, E> {
    match (validation, receipt) {
        (Ok(()), Ok(Some(Applied(target)))) => Finish::Publish(Publication(target)),
        (Ok(()), Ok(None)) => Finish::Retry,
        (Err(error), _) | (_, Err(error)) => Finish::Reject(error),
    }
}

pub(crate) fn finish<I, E>(receipt: Result<Option<Applied<I>>, E>, validation: Result<(), E>)
    -> (next: Finish<I, E>)
    ensures next == finish_view(receipt, validation),
{
    match (validation, receipt) {
        (Ok(()), Ok(Some(Applied(target)))) => Finish::Publish(Publication(target)),
        (Ok(()), Ok(None)) => Finish::Retry,
        (Err(error), _) | (_, Err(error)) => Finish::Reject(error),
    }
}

pub(crate) closed spec fn submitted_slot<I>(physical: Option<Physical<I>>, expected: I) -> bool {
    match physical {
        Some(p) => p.phase is Live && p.incarnation == expected,
        None => false,
    }
}

pub(crate) fn matches_submitted<I: Eq>(physical: Option<Physical<I>>, expected: I) -> (matches: bool)
    requires vstd::laws_eq::obeys_concrete_eq::<I>(),
    ensures matches == submitted_slot(physical, expected),
{
    proof {
        reveal(vstd::laws_eq::obeys_concrete_eq);
        reveal(submitted_slot);
    }
    match physical {
        Some(Physical { phase: Phase::Live, incarnation }) => incarnation == expected,
        _ => false,
    }
}

} // verus!
