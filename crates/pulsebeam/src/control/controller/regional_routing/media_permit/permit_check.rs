//! Admission over decoded branch facts. The controller supplies roster/path
//! facts, the authenticated source, and the exact source-to-ACK comparison.

use vstd::prelude::*;

verus! {

pub struct PathHeader {
    _checked: (),
}

pub struct CheckedPath {
    _checked: (),
}

pub fn path_header(
    visited: usize,
    budget: u8,
    hops: u8,
    downstream_matches: bool,
) -> (result: Option<PathHeader>)
    ensures
        (result is Some) == (downstream_matches && visited > 0
            && visited as int + budget as int == hops as int + 1),
{
    let total = hops as usize + 1;
    match total.checked_sub(visited) {
        Some(left) if downstream_matches && visited > 0 && left == budget as usize =>
            Some(PathHeader { _checked: () }),
        _ => None,
    }
}

impl PathHeader {
    pub fn check(self, simple_toward_origin: bool) -> (result: Option<CheckedPath>)
        ensures (result is Some) == simple_toward_origin,
    {
        if simple_toward_origin {
            Some(CheckedPath { _checked: () })
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
pub struct LiveInterval {
    remaining_ms: u64,
}

impl LiveInterval {
    pub closed spec fn remaining_ms(self) -> u64 {
        self.remaining_ms
    }
}

pub fn live_interval(
    issued: u64,
    expires: u64,
    now: u64,
    cap: u64,
) -> (result: Option<LiveInterval>)
    ensures
        (result is Some) == (issued <= now < expires && expires as int - issued as int <= cap),
        result is Some ==> result->Some_0.remaining_ms() == expires as int - now as int,
{
    match (expires.checked_sub(issued), expires.checked_sub(now)) {
        (Some(span), Some(remaining_ms)) if issued <= now && span <= cap && remaining_ms > 0 =>
            Some(LiveInterval { remaining_ms }),
        _ => None,
    }
}

pub fn permit_check<S>(
    _path: CheckedPath,
    signed: Option<(S, LiveInterval, bool)>,
) -> (result: Option<(S, u64)>)
    ensures
        (result is Some) == (signed is Some && signed->Some_0.2),
        result is Some ==> result->Some_0.0 == signed->Some_0.0
            && result->Some_0.1 == signed->Some_0.1.remaining_ms(),
{
    match signed {
        Some((source, lifetime, true)) => Some((source, lifetime.remaining_ms)),
        _ => None,
    }
}

} // verus!
