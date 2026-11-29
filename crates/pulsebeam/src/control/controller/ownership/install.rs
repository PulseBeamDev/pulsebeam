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

impl<I: Eq> InstallObservation<I> {
    pub(crate) fn installed(self, expected: I) -> (installed: bool)
        requires vstd::laws_eq::obeys_concrete_eq::<I>(),
        ensures installed == observes_install(self, expected),
    {
        proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
        match self {
            Self::Command(installed) => installed,
            Self::Rtc { prepared, applied } => match applied {
                Some(actual) => prepared && actual == expected,
                None => false,
            },
        }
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
